//! Issue #80: the universal `provides` / `consumes` boundary linker
//! (`sace_engine::bridges`) links SQL tables, HTTP routes, environment variables and custom
//! `.sace/bridges.toml` events across Rust, Python, TypeScript, SQL and config symbols, at import
//! AND incrementally on commit, so `callers` on a provider finds every consumer language.
//!
//! One `SqliteStore` (real closure slices) + one in-process `SgpServer` + a `RouterAdapter` over
//! stand-in children. The Rust / Python / SQL / config stand-ins emit exactly the boundary lines
//! the real adapters append to their contract surfaces (pinned by each adapter's unit tests:
//! `consumes env:<NAME>`, `consumes sql:table:<t>`, `provides http:<VERB>:<path>`,
//! `provides sql:table:<t>`, `provides env:<NAME>`); TypeScript facts come from the engine's
//! built-in rules, its SQL-literal scanner and the `cross_lang::http` client scanner.

use sace_engine::cross_lang;
use sace_engine::{CompatClass, LanguageAdapter, RouterAdapter, SoundnessMode};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolVersion,
};
use sace_sgp::{SgpServer, ToolRequest};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Quoted string values following each occurrence of `prefix` (which ends with the quote).
fn quoted_after<'a>(body: &'a str, prefix: &str) -> Vec<&'a str> {
    body.match_indices(prefix)
        .filter_map(|(at, _)| {
            let rest = &body[at + prefix.len()..];
            rest.find('"').map(|end| &rest[..end])
        })
        .collect()
}

/// The boundary lines the real adapter of `language` appends to `body`'s contract surface.
fn boundary_lines(language: &str, body: &str) -> Vec<String> {
    let mut out = BTreeSet::new();
    match language {
        "rust" => {
            for name in quoted_after(body, "env::var(\"") {
                out.insert(format!("consumes env:{name}"));
            }
            for path in quoted_after(body, ".route(\"") {
                out.insert(format!("provides http:GET:{path}"));
            }
        }
        "python" => {
            for prefix in ["os.environ[\"", "os.getenv(\""] {
                for name in quoted_after(body, prefix) {
                    out.insert(format!("consumes env:{name}"));
                }
            }
            for path in quoted_after(body, "@app.get(\"") {
                out.insert(format!("provides http:GET:{path}"));
            }
        }
        "sql" => {
            if let Some(rest) = body.strip_prefix("CREATE TABLE ") {
                let table = rest.split_whitespace().next().unwrap_or_default();
                out.insert(format!("provides sql:table:{table}"));
            }
        }
        "config" => {
            if let Some((key, _)) = body.split_once('=')
                && !key.contains(char::is_whitespace)
            {
                out.insert(format!("provides env:{key}"));
            }
        }
        _ => {}
    }
    if matches!(language, "rust" | "python") {
        for k in sace_engine::bridges::sql_tables_in_text(body) {
            out.insert(format!("consumes {k}"));
        }
    }
    out.into_iter().collect()
}

fn surface_of(language: &str, body: &str) -> String {
    let native = body.lines().next().unwrap_or_default().to_string();
    let lines = boundary_lines(language, body);
    if lines.is_empty() {
        native
    } else {
        format!("{native}\n{}", lines.join("\n"))
    }
}

/// Stand-in child: contract = first body line + the real adapter's boundary lines; refs kept.
#[derive(Debug)]
struct StandIn(&'static str);

impl LanguageAdapter for StandIn {
    fn language(&self) -> &str {
        self.0
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::DynamicPartial
    }
    fn compute_derived_writes(
        &self,
        _: &Snapshot,
        _: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }
    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.contract_hash == new.contract_hash {
            CompatClass::Identical
        } else {
            CompatClass::Breaking
        }
    }
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        snapshot
            .live_symbols()
            .filter(|(_, sv)| sv.resolved_deps().contains(target))
            .map(|(id, _)| id.clone())
            .collect()
    }
    fn validate_scoped(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let foreign: Vec<Diagnostic> = to_check
            .iter()
            .filter_map(|s| snapshot.symbols.get(s))
            .filter(|sv| sv.language != self.0)
            .map(|sv| Diagnostic {
                symbol_id: sv.symbol_id.clone(),
                line: 1,
                message: "foreign language leaked into child".into(),
                suggestion: None,
            })
            .collect();
        if foreign.is_empty() {
            Ok(())
        } else {
            Err(foreign)
        }
    }
    fn project_container(
        &self,
        _: &Snapshot,
        _: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("not needed".into())
    }
    fn analyze_symbol(
        &self,
        _overlay: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        Ok((
            symbol.refs.clone(),
            Contract::new(self.0, surface_of(self.0, &symbol.body)),
        ))
    }
}

struct Sgp<'a> {
    server: SgpServer,
    store: SqliteStore,
    adapter: &'a RouterAdapter,
}

impl Sgp<'_> {
    fn tool(&mut self, agent: &str, tool: &str, params: Value) -> (bool, Value) {
        let resp = self.server.handle(
            &mut self.store,
            self.adapter,
            &ToolRequest {
                session_id: agent.into(),
                tool: tool.into(),
                params,
            },
        );
        (resp.ok, resp.result)
    }
    fn ok(&mut self, agent: &str, tool: &str, params: Value) -> Value {
        let (ok, result) = self.tool(agent, tool, params);
        assert!(ok, "`{tool}` failed: {result}");
        result
    }
    fn begin(&mut self, agent: &str) -> u64 {
        self.ok(agent, "begin_tx", json!({}))["tx_id"]
            .as_u64()
            .unwrap()
    }
    fn write(&mut self, agent: &str, tx: u64, sid: &str, body: &str) -> BTreeSet<SymbolId> {
        let staged = self.ok(
            agent,
            "write_symbol",
            json!({ "tx_id": tx, "symbol_id": sid, "body": body, "include_refs": true }),
        );
        let refs: Vec<DependencyEdge> = serde_json::from_value(staged["refs"].clone()).unwrap();
        refs.into_iter()
            .filter(|e| e.kind == EdgeKind::CrossLangContract)
            .map(|e| e.to)
            .collect()
    }
    fn callers(&mut self, sid: &str) -> BTreeSet<String> {
        let res = self.ok("reader", "callers", json!({ "symbol_id": sid }));
        res["callers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["symbol_id"].as_str().unwrap().to_string())
            .collect()
    }
}

fn sym(id: &str, language: &str, container: &str, body: &str) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: language.into(),
        kind: "function".into(),
        display_name: id.into(),
        namespace: "value".into(),
        container_id: container.into(),
        parent_id: None,
        visibility: "public".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new(language, surface_of(language, body)),
        refs: BTreeSet::new(),
        order_rank: 1024,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    };
    sv.rehash();
    sv
}

fn ids(list: &[&str]) -> BTreeSet<String> {
    list.iter().map(|s| (*s).to_string()).collect()
}

const RULES: &str = "# Custom event bus: TypeScript publishes, Python subscribes.\n[[rule]]\nname = \"bus-publish\"\nlanguages = [\"typescript\"]\nrole = \"consumes\"\nkind = \"event\"\nprefix = \"eventBus.publish(\"\n\n[[rule]]\nname = \"bus-subscribe\"\nlanguages = [\"python\"]\nrole = \"provides\"\nkind = \"event\"\nprefix = \"@bus.subscribe(\"\n";

#[test]
fn boundary_keys_link_sql_http_env_and_custom_events_across_languages_through_sgp() {
    // (symbol, language, container, container path, body)
    let fixture: Vec<(&str, &str, &str, &str, &str)> = vec![
        (
            "sql_orders",
            "sql",
            "c_schema",
            "db/schema.sql",
            "CREATE TABLE orders (id bigint primary key, total numeric);",
        ),
        (
            "cfg_stripe_key",
            "config",
            "c_env",
            ".env.example",
            "STRIPE_KEY=sk_test_123\n",
        ),
        (
            "cfg_rules",
            "config",
            "c_rules",
            ".sace/bridges.toml",
            RULES,
        ),
        (
            "rs_list_orders",
            "rust",
            "c_rs_db",
            "src/db.rs",
            "pub fn list_orders(c: &Conn) -> Vec<Order> {\n    c.query(\"SELECT id, total FROM orders ORDER BY id\")\n}",
        ),
        (
            "rs_stripe",
            "rust",
            "c_rs_pay",
            "src/pay.rs",
            "pub fn stripe_key() -> String {\n    std::env::var(\"STRIPE_KEY\").unwrap_or_default()\n}",
        ),
        (
            "rs_router",
            "rust",
            "c_rs_api",
            "src/api.rs",
            "pub fn router() -> Router {\n    Router::new().route(\"/api/carts/:id\", get(cart))\n}",
        ),
        (
            "rs_placeholder",
            "rust",
            "c_rs_misc",
            "src/misc.rs",
            "pub fn nothing() {}",
        ),
        (
            "py_report",
            "python",
            "c_py_report",
            "report.py",
            "def report(db):\n    return db.execute(\"SELECT count(*) FROM orders\")",
        ),
        (
            "py_charge",
            "python",
            "c_py_pay",
            "pay.py",
            "def charge(amount):\n    return stripe.charge(os.environ[\"STRIPE_KEY\"], amount)",
        ),
        (
            "py_get_order",
            "python",
            "c_py_api",
            "api.py",
            "@app.get(\"/api/orders/{order_id}\")\ndef get_order(order_id: int):\n    return load(order_id)",
        ),
        (
            "py_on_created",
            "python",
            "c_py_events",
            "events.py",
            "@bus.subscribe(\"order.created\")\ndef on_created(event):\n    notify(event)",
        ),
        (
            "ts_orders_query",
            "typescript",
            "c_ts_repo",
            "src/repo.ts",
            "export async function recentOrders(db: Db) {\n  return db.query(`SELECT id FROM orders WHERE created_at > now() - interval '1 day'`);\n}",
        ),
        (
            "ts_stripe",
            "typescript",
            "c_ts_cfg",
            "src/config.ts",
            "export const stripeKey = (): string => process.env.STRIPE_KEY ?? '';",
        ),
        (
            "ts_fetch_order",
            "typescript",
            "c_ts_api",
            "src/api.ts",
            "export const fetchOrder = (id: number) => fetch(`/api/orders/${id}`).then((r) => r.json());",
        ),
        (
            "ts_express",
            "typescript",
            "c_ts_server",
            "server/routes.ts",
            "app.post('/api/orders', requireAuth, createOrder);",
        ),
        (
            "ts_create_order",
            "typescript",
            "c_ts_ui",
            "src/ui.ts",
            "export const submitOrder = (o: Order) => axios.post('/api/orders', o);",
        ),
        (
            "ts_load_cart",
            "typescript",
            "c_ts_cart",
            "src/cart.ts",
            "export async function loadCart(id: string) {\n  return (await fetch(`/api/carts/${id}`)).json();\n}",
        ),
        (
            "ts_publish",
            "typescript",
            "c_ts_checkout",
            "src/checkout.ts",
            "export function checkout(o: Order) {\n  eventBus.publish(\"order.created\", o);\n}",
        ),
        (
            "ts_placeholder",
            "typescript",
            "c_ts_billing",
            "src/billing.ts",
            "export function billing(): void {}",
        ),
    ];
    let mut containers: BTreeMap<ContainerId, Container> = BTreeMap::new();
    let mut symbols: BTreeMap<SymbolId, SymbolVersion> = BTreeMap::new();
    for (id, lang, cid, path, body) in &fixture {
        let c = containers.entry((*cid).to_string()).or_insert_with(|| {
            let mut c = Container::new(*cid, *lang, "module", *path, false);
            c.members.clear();
            c
        });
        c.members.push((*id).to_string());
        symbols.insert((*id).to_string(), sym(id, lang, cid, body));
    }
    for c in containers.values_mut() {
        c.rehash();
    }
    let mut root = Snapshot::from_maps(symbols, containers);
    cross_lang::link_all_contract_edges(&mut root);
    root.compute_id();

    let router = ["rust", "python", "typescript", "sql", "config"]
        .into_iter()
        .fold(RouterAdapter::new(), |r, lang| {
            r.with(lang, Box::new(StandIn(lang)))
        });
    let all: BTreeSet<SymbolId> = root.live_symbols().map(|(id, _)| id.clone()).collect();
    router
        .validate_scoped(&root, &all)
        .expect("fixture is valid");
    let mut store = SqliteStore::open_in_memory(0).unwrap(); // no LRU: real closure slices
    store.ensure_root(root, "main").unwrap();
    let mut sgp = Sgp {
        server: SgpServer::new(2, 10),
        store,
        adapter: &router,
    };

    // ── 1. `callers` on `CREATE TABLE orders` finds the Rust, Python and TypeScript queries ──
    assert_eq!(
        sgp.callers("sql_orders"),
        ids(&["py_report", "rs_list_orders", "ts_orders_query"])
    );

    // ── 2. `callers` on FastAPI / Axum / Express routes finds the TS fetch / axios clients ──
    assert_eq!(sgp.callers("py_get_order"), ids(&["ts_fetch_order"]));
    assert_eq!(sgp.callers("rs_router"), ids(&["ts_load_cart"]));
    assert_eq!(sgp.callers("ts_express"), ids(&["ts_create_order"]));

    // ── 3. `callers` on `.env` `STRIPE_KEY` finds the Rust, Python and TypeScript readers ──
    assert_eq!(
        sgp.callers("cfg_stripe_key"),
        ids(&["py_charge", "rs_stripe", "ts_stripe"])
    );

    // ── 4. A `.sace/bridges.toml` event-bus rule links the TS publisher to the Python
    //    subscriber; `callers` on the rule lists every symbol it binds ──
    assert_eq!(sgp.callers("py_on_created"), ids(&["ts_publish"]));
    assert_eq!(
        sgp.callers("cfg_rules"),
        ids(&["py_on_created", "ts_publish"])
    );

    // ── Incremental: brand-new consumers in containers with NO stored path to their providers
    //    are linked at stage time (seeds pull the `.env` / schema / route files into the slice) ──
    let tx = sgp.begin("agent-ts");
    let ts_links = sgp.write(
        "agent-ts",
        tx,
        "ts_placeholder",
        "export async function billing(db: Db) {\n  const key = process.env.STRIPE_KEY;\n  await db.query('INSERT INTO orders (total) VALUES ($1)', [1]);\n  return fetch(`/api/orders/${1}`, { headers: { key } });\n}",
    );
    assert_eq!(
        ts_links,
        ids(&["cfg_stripe_key", "py_get_order", "sql_orders"]),
        "TS env + SQL + HTTP consumer linked at stage time"
    );
    sgp.ok("agent-ts", "commit", json!({ "tx_id": tx }));
    let tx = sgp.begin("agent-rs");
    let rs_links = sgp.write(
        "agent-rs",
        tx,
        "rs_placeholder",
        "pub fn nothing() {\n    let _ = std::env::var(\"STRIPE_KEY\");\n}",
    );
    assert_eq!(
        rs_links,
        ids(&["cfg_stripe_key"]),
        "adapter `consumes` lines of the FRESH contract link at stage time"
    );
    sgp.ok("agent-rs", "commit", json!({ "tx_id": tx }));
    assert_eq!(
        sgp.callers("cfg_stripe_key"),
        ids(&[
            "py_charge",
            "rs_placeholder",
            "rs_stripe",
            "ts_placeholder",
            "ts_stripe"
        ])
    );
    assert!(sgp.callers("sql_orders").contains("ts_placeholder"));

    // ── Incremental: re-staging the publisher keeps its repo-rule edges (its rule edge puts
    //    `.sace/bridges.toml` in its closure slice) ──
    let tx = sgp.begin("agent-ts");
    let pub_links = sgp.write(
        "agent-ts",
        tx,
        "ts_publish",
        "export function checkout(o: Order) {\n  audit(o);\n  eventBus.publish(\"order.created\", o);\n}",
    );
    assert_eq!(pub_links, ids(&["cfg_rules", "py_on_created"]));
    sgp.ok("agent-ts", "commit", json!({ "tx_id": tx }));
    assert_eq!(sgp.callers("py_on_created"), ids(&["ts_publish"]));

    // ── A malformed rules file is refused with a diagnostic on the rule symbol ──
    let tx = sgp.begin("agent-cfg");
    sgp.write(
        "agent-cfg",
        tx,
        "cfg_rules",
        &RULES.replace(
            "kind = \"event\"\nprefix = \"eventBus",
            "kind = \"queue\"\nprefix = \"eventBus",
        ),
    );
    let (ok, refused) = sgp.tool("agent-cfg", "commit", json!({ "tx_id": tx }));
    assert!(!ok, "a malformed rules file must be refused: {refused}");
    let diags: Vec<Diagnostic> =
        serde_json::from_value(refused["diagnostics"].clone()).unwrap_or_default();
    assert!(
        diags.iter().any(|d| d.symbol_id == "cfg_rules"
            && d.message.contains(".sace/bridges.toml")
            && d.message.contains("unknown kind `queue`")),
        "{diags:?}"
    );
    let _ = sgp.tool("agent-cfg", "abort", json!({ "tx_id": tx }));
}

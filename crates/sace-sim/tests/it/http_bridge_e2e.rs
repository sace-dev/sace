//! Issue #63: a TypeScript client request and the Laravel route serving it are linked across the
//! language boundary (`http:GET:/api/projects/*/assets`, see `sace_engine::cross_lang::http`), at
//! import AND incrementally on commit, so `callers` of the route (and the transitive callers of
//! its controller, action and policy) reach the TypeScript function.
//!
//! One `SqliteStore` + one in-process `SgpServer` + a `RouterAdapter` over stand-in children: the
//! PHP stand-in emits the route table exactly as the real PHP adapter does (`Routes::surface`:
//! `<VERB> /api/<uri> -> <Controller>@<method>`); the TypeScript stand-in keeps bodies as faces.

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

#[test]
fn http_route_bridge_links_ts_clients_to_laravel_routes_through_sgp() {
    /// Stand-in child: `php` bodies of `Route::<verb>('<uri>', [<C>::class, '<m>'])` statements
    /// (a `routes/api.php`) get the real adapter's route-table contract; every other body is its
    /// own face. Refs are kept as staged.
    #[derive(Debug)]
    struct StandIn(&'static str);

    fn laravel_surface(body: &str) -> Option<String> {
        let mut lines = Vec::new();
        for verb in ["get", "post", "put", "patch", "delete"] {
            let needle = format!("Route::{verb}('");
            let mut from = 0;
            while let Some(at) = body[from..].find(&needle) {
                let start = from + at + needle.len();
                let len = body[start..].find('\'')?;
                let uri = body[start..start + len].trim_matches('/');
                let action = body[start + len..]
                    .split_once('[')
                    .and_then(|(_, r)| r.split_once("::class, '"))
                    .and_then(|(c, r)| r.split_once('\'').map(|(m, _)| (c.trim(), m)))
                    .map_or_else(
                        || "Closure".to_string(),
                        |(c, m)| format!("App\\Http\\Controllers\\{c}@{m}"),
                    );
                lines.push(format!("{} /api/{uri} -> {action}", verb.to_uppercase()));
                from = start + len;
            }
        }
        lines.sort();
        (!lines.is_empty()).then(|| lines.join("\n"))
    }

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
            // The router must never hand a child a foreign-language symbol.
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
            let surface = (self.0 == "php")
                .then(|| laravel_surface(&symbol.body))
                .flatten()
                .unwrap_or_else(|| symbol.body.clone());
            Ok((symbol.refs.clone(), Contract::new(self.0, surface)))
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
        fn write(&mut self, agent: &str, tx: u64, sid: &str, body: &str) -> Value {
            self.ok(
                agent,
                "write_symbol",
                json!({ "tx_id": tx, "symbol_id": sid, "body": body, "include_refs": true }),
            )
        }
        fn head(&self) -> Snapshot {
            self.store.head_snapshot("main").unwrap().1
        }
        fn links(&self, sid: &str) -> BTreeSet<SymbolId> {
            self.head().symbols[sid]
                .refs
                .iter()
                .filter(|e| e.kind == EdgeKind::CrossLangContract)
                .map(|e| e.to.clone())
                .collect()
        }
        /// `callers` of `sid`: caller id -> its `edge_kinds`.
        fn callers(&mut self, sid: &str) -> BTreeMap<String, Value> {
            let res = self.ok("reader", "callers", json!({ "symbol_id": sid }));
            res["callers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| {
                    (
                        c["symbol_id"].as_str().unwrap().to_string(),
                        c["edge_kinds"].clone(),
                    )
                })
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
            visibility: "exported".into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new(language, body),
            refs: BTreeSet::new(),
            order_rank: 0,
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

    fn calling(mut sv: SymbolVersion, to: &str) -> SymbolVersion {
        sv.refs.insert(DependencyEdge {
            to: to.into(),
            kind: EdgeKind::Calls,
        });
        sv.rehash();
        sv
    }

    fn ids(list: &[&str]) -> BTreeSet<SymbolId> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    const ROUTE: &str = "Route::get('/projects/{project}/assets', [ProjectAssetController::class, 'index'])->middleware('auth:sanctum');";
    // The real PHP adapter's `Routes::surface` line for ROUTE in `routes/api.php` (format as
    // stored for `adapters/php/tests/fixtures/laravel-app/routes/api.php`).
    const ROUTE_SURFACE: &str = "GET /api/projects/{project}/assets -> App\\Http\\Controllers\\ProjectAssetController@index";
    const FETCH_ASSETS: &str = "export async function fetchProjectAssets(projectId: number): Promise<ProjectAsset[]> {\n  const res = await fetch(`/api/projects/${encodeURIComponent(projectId)}/assets?include=meta`, {\n    headers: { Accept: 'application/json' },\n  });\n  return res.json();\n}";
    const PANEL: &str = "export async function loadAssetsPanel(projectId: number): Promise<void> {\n  const assets = await apiClient.get<ProjectAsset[]>(`/projects/${projectId}/assets`);\n  render(assets.data);\n}";
    assert_eq!(laravel_surface(ROUTE).as_deref(), Some(ROUTE_SURFACE));

    // ── Fixture: route -> controller -> action -> policy (Calls), plus TS clients ──
    let mut route = calling(
        sym("php_route_assets", "php", "php_routes_api", ROUTE),
        "php_ctrl_index",
    );
    route.contract = Contract::new("php", ROUTE_SURFACE);
    route.rehash();
    let syms = vec![
        route,
        calling(
            sym(
                "php_ctrl_index",
                "php",
                "php_controller",
                "public function index(Project $project, ListProjectAssets $list): JsonResponse\n{\n    return response()->json($list($project));\n}",
            ),
            "php_action_invoke",
        ),
        calling(
            sym(
                "php_action_invoke",
                "php",
                "php_action",
                "public function __invoke(Project $project): Collection\n{\n    Gate::authorize('viewAny', [ProjectAsset::class, $project]);\n    return $project->assets;\n}",
            ),
            "php_policy_view_any",
        ),
        sym(
            "php_policy_view_any",
            "php",
            "php_policy",
            "public function viewAny(User $user, Project $project): bool\n{\n    return $user->can('view', $project);\n}",
        ),
        sym("ts_fetch_assets", "typescript", "ts_api", FETCH_ASSETS),
        sym(
            "ts_github_stars",
            "typescript",
            "ts_api",
            "export function githubStars(repo: string) {\n  return fetch(`https://api.github.com/repos/${repo}`);\n}",
        ),
        sym(
            "ts_assets_panel",
            "typescript",
            "ts_ui",
            "export function loadAssetsPanel(): void {}",
        ),
        sym(
            "ts_format_bytes",
            "typescript",
            "ts_ui",
            "export function formatBytes(n: number): string {\n  return `${n} B`;\n}",
        ),
    ];
    let mut containers: BTreeMap<ContainerId, Container> = BTreeMap::new();
    for sv in &syms {
        containers
            .entry(sv.container_id.clone())
            .or_insert_with(|| {
                let mut c = Container::new(
                    sv.container_id.clone(),
                    sv.language.clone(),
                    "module",
                    format!("{}.src", sv.container_id),
                    false,
                );
                c.members.clear();
                c
            })
            .members
            .push(sv.symbol_id.clone());
    }
    for c in containers.values_mut() {
        c.rehash();
    }
    let symbols = syms.into_iter().map(|s| (s.symbol_id.clone(), s)).collect();
    let mut root = Snapshot::from_maps(symbols, containers);
    cross_lang::link_all_contract_edges(&mut root);
    root.compute_id();

    let router = RouterAdapter::new()
        .with("php", Box::new(StandIn("php")))
        .with("typescript", Box::new(StandIn("typescript")));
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

    // ── Linked at import (commit 0); the external call links nothing ──
    assert_eq!(sgp.links("ts_fetch_assets"), ids(&["php_route_assets"]));
    assert!(sgp.links("ts_github_stars").is_empty());

    // ── `callers` on the Laravel route returns the TypeScript client ──
    let callers = sgp.callers("php_route_assets");
    assert_eq!(
        callers.keys().collect::<Vec<_>>(),
        vec!["ts_fetch_assets"],
        "{callers:?}"
    );
    assert_eq!(callers["ts_fetch_assets"], json!(["CrossLangContract"]));

    // ── Transitive callers from the policy reach the TS client: TS <-> PHP in one slice ──
    let mut chain = vec!["php_policy_view_any".to_string()];
    while let Some(next) = sgp.callers(chain.last().unwrap()).into_keys().next() {
        chain.push(next);
    }
    assert_eq!(
        chain,
        [
            "php_policy_view_any",
            "php_action_invoke",
            "php_ctrl_index",
            "php_route_assets",
            "ts_fetch_assets"
        ],
    );

    // ── Incremental: a base-relative client written into a file with NO stored path to the
    //    routes is linked at stage time (route seeds pull the routes file into its slice) ──
    let tx = sgp.begin("agent-ui");
    let staged = sgp.write("agent-ui", tx, "ts_assets_panel", PANEL);
    let refs: Vec<DependencyEdge> = serde_json::from_value(staged["refs"].clone()).unwrap();
    assert!(
        refs.iter()
            .any(|e| e.kind == EdgeKind::CrossLangContract && e.to == "php_route_assets"),
        "base-relative client linked at stage time: {refs:?}"
    );
    sgp.ok("agent-ui", "commit", json!({ "tx_id": tx }));
    assert_eq!(
        sgp.callers("php_route_assets")
            .into_keys()
            .collect::<Vec<_>>(),
        vec!["ts_assets_panel", "ts_fetch_assets"]
    );

    // ── Unmatched / external calls commit with no diagnostics and no edges ──
    let tx = sgp.begin("agent-ui");
    sgp.write(
        "agent-ui",
        tx,
        "ts_github_stars",
        "export function githubStars(repo: string) {\n  void axios.post('/api/unknown/endpoint', { repo });\n  return fetch(`https://api.github.com/repos/${repo}`);\n}",
    );
    sgp.ok("agent-ui", "commit", json!({ "tx_id": tx }));
    assert!(sgp.links("ts_github_stars").is_empty());

    // ── Concurrency (pinned): a client staged against a route that another agent edits and
    //    commits first. The route seeds make the route a contract peer of the client tx ──
    let tx_client = sgp.begin("agent-ui");
    sgp.write(
        "agent-ui",
        tx_client,
        "ts_format_bytes",
        "export async function formatBytes(projectId: number): Promise<string> {\n  const r = await fetch(`/api/projects/${projectId}/assets`, { method: 'HEAD' });\n  return `${r.headers.get('content-length')} B`;\n}",
    );
    let tx_route = sgp.begin("agent-api");
    sgp.write(
        "agent-api",
        tx_route,
        "php_route_assets",
        &ROUTE.replace("auth:sanctum", "auth:api"),
    );
    sgp.ok("agent-api", "commit", json!({ "tx_id": tx_route }));
    let (landed, outcome) = sgp.tool("agent-ui", "commit", json!({ "tx_id": tx_client }));
    eprintln!("[HTTP-BRIDGE] client commit after a concurrent route edit: {outcome}");
    // Pinned: the peer's route edit keeps the endpoint, so the client still lands (no spurious
    // staleness from the shared route seeds) and is linked to the edited route.
    assert!(
        landed,
        "client commit after a concurrent route edit: {outcome}"
    );
    assert_eq!(sgp.links("ts_format_bytes"), ids(&["php_route_assets"]));

    // ── Provider side (pinned): deleting a route a client still calls is refused ──
    let tx = sgp.begin("agent-api");
    sgp.ok(
        "agent-api",
        "delete_symbol",
        json!({ "tx_id": tx, "symbol_id": "php_route_assets" }),
    );
    let (ok, refused) = sgp.tool("agent-api", "commit", json!({ "tx_id": tx }));
    assert!(!ok, "deleting a called route must be refused: {refused}");
    let diags: Vec<Diagnostic> =
        serde_json::from_value(refused["diagnostics"].clone()).unwrap_or_default();
    for client in ["ts_fetch_assets", "ts_assets_panel", "ts_format_bytes"] {
        assert!(
            diags
                .iter()
                .any(|d| d.symbol_id == client && d.message.contains("php_route_assets")),
            "{client}: {diags:?}"
        );
    }
    let _ = sgp.tool("agent-api", "abort", json!({ "tx_id": tx }));

    // ── Provider side (pinned): moving a route's path commits cleanly; clients keep their edge
    //    until they are re-staged, and re-staging re-derives it from the new route table ──
    let tx = sgp.begin("agent-api");
    sgp.write(
        "agent-api",
        tx,
        "php_route_assets",
        &ROUTE.replace("/assets'", "/files'"),
    );
    sgp.ok("agent-api", "commit", json!({ "tx_id": tx }));
    assert!(
        sgp.head().symbols["php_route_assets"]
            .contract
            .surface
            .contains("GET /api/projects/{project}/files -> ")
    );
    assert_eq!(sgp.links("ts_fetch_assets"), ids(&["php_route_assets"]));
    let tx = sgp.begin("agent-ui");
    sgp.write(
        "agent-ui",
        tx,
        "ts_assets_panel",
        "export function loadAssetsPanel(): void {}",
    );
    sgp.write(
        "agent-ui",
        tx,
        "ts_format_bytes",
        "export function formatBytes(n: number): string {\n  return `${n} B`;\n}",
    );
    sgp.write(
        "agent-ui",
        tx,
        "ts_fetch_assets",
        &FETCH_ASSETS.replace("/assets?", "/files?"),
    );
    sgp.ok("agent-ui", "commit", json!({ "tx_id": tx }));
    assert_eq!(
        sgp.callers("php_route_assets")
            .into_keys()
            .collect::<Vec<_>>(),
        vec!["ts_fetch_assets"]
    );
}

//! Live 5-agent concurrent swarm end-to-end tests (SACE v3 Workstream 4).
//!
//! Every scenario drives the real stack: persistent `SqliteStore` (WAL, on disk) + in-process
//! `SgpServer` (spoken to through the MCP JSON-RPC 2.0 `tools/call` envelope, one session id per
//! agent) + the real TypeScript 7 `tsgo` adapter sidecar (`StdioAdapter`).
//!
//! Scenarios:
//! 1. Five agents editing concurrently from the same `main` HEAD: same-file parallel edits,
//!    a breaking signature change with caller updates, a piggybacked stale-contract warning
//!    followed by `rebase_tx`, and a stale call site rejected by `tsgo`.
//! 2. Four agents on four branches, then one causal N-way merge (N = 4 branch tips) including an
//!    orthogonal body edit + container move of the same symbol, exported to disk and compiled.
//! 3. Twenty overlapping swarm commits with `cache_cap = 4`: bounded RAM, O(k) deduplicated
//!    storage, and exact GC that keeps an open pinned transaction alive.
//!
//! Requires `adapters/ts` to be built (`npm ci && npm run build` inside `adapters/ts`).

use sace_adapter_stdio::StdioAdapter;
use sace_engine::{LanguageAdapter, SoundnessMode};
use sace_model::SymbolId;
use sace_sgp::SgpServer;
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

// ─────────────────────────────────────────────────────────────────────────────────────────────
// Harness
// ─────────────────────────────────────────────────────────────────────────────────────────────

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn unique_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace_swarm_{label}_{}", crate::unique_suffix()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn spawn_tsgo_adapter() -> StdioAdapter {
    let script = workspace_root().join("adapters/ts/dist/index.js");
    assert!(
        script.exists(),
        "build adapters/ts first (npm ci && npm run build): missing {}",
        script.display()
    );
    StdioAdapter::spawn(
        "typescript",
        SoundnessMode::StaticSound,
        "env",
        &["SACE_TS_ENGINE=tsgo", "node", script.to_str().unwrap()],
    )
    .expect("spawn tsgo adapter sidecar")
}

/// One persistent `SQLite` WAL store + one MCP server + one real `tsgo` adapter, shared by many
/// agent sessions. Each agent is a distinct MCP `session_id` with its own warning cursor.
struct Swarm {
    server: SgpServer,
    store: SqliteStore,
    adapter: StdioAdapter,
    next_rpc_id: u64,
}

impl Swarm {
    fn boot(base: &Path, cache_cap: usize) -> Self {
        let repo_dir = base.join("repo");
        write_fixture_repo(&repo_dir);
        let adapter = spawn_tsgo_adapter();
        let snapshot = adapter
            .import_repo(repo_dir.to_str().unwrap())
            .expect("import fixture");
        assert_eq!(
            snapshot.containers.len(),
            8,
            "fixture has 8 TypeScript modules"
        );

        let mut store =
            SqliteStore::open(base.join("swarm.sace.db"), cache_cap).expect("open WAL db");
        store.ensure_root(snapshot, "main").expect("init main");
        Self {
            // 2 Phase-1 re-check retries (same as the `sace-sgp` binary) so a stale commit is
            // re-validated against HEAD by `tsgo` instead of failing with RetriesExhausted.
            server: SgpServer::new(2, 10),
            store,
            adapter,
            next_rpc_id: 1,
        }
    }

    /// Full MCP JSON-RPC 2.0 `tools/call` round trip; returns the decoded `ToolResponse`.
    fn call(&mut self, session: &str, tool: &str, arguments: &Value) -> Value {
        let id = self.next_rpc_id;
        self.next_rpc_id += 1;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments }
        });
        let reply = self
            .server
            .handle_jsonrpc(&mut self.store, &self.adapter, session, &msg)
            .expect("tools/call must reply");
        assert_eq!(reply["jsonrpc"], "2.0");
        assert_eq!(reply["id"], json!(id));
        assert!(reply.get("error").is_none(), "jsonrpc error: {reply}");
        let text = reply["result"]["content"][0]["text"]
            .as_str()
            .expect("text content");
        let resp: Value = serde_json::from_str(text).expect("ToolResponse JSON");
        assert_eq!(
            reply["result"]["isError"].as_bool().unwrap(),
            !resp["ok"].as_bool().unwrap()
        );
        resp
    }

    /// Call a tool that must succeed; returns its `result` payload.
    fn ok(&mut self, session: &str, tool: &str, arguments: &Value) -> Value {
        let resp = self.call(session, tool, arguments);
        assert!(
            resp["ok"].as_bool().unwrap(),
            "[{session}] {tool}({arguments}) failed: {resp}"
        );
        resp["result"].clone()
    }

    fn head(&mut self, session: &str, ref_name: &str) -> (String, String) {
        let h = self.ok(session, "head", &json!({ "ref": ref_name }));
        (
            h["commit_id"].as_str().unwrap().to_string(),
            h["snapshot_id"].as_str().unwrap().to_string(),
        )
    }

    /// Resolve a live value-namespace symbol by exact display name via `search_symbols`.
    fn symbol_id(&mut self, session: &str, name: &str) -> SymbolId {
        let res = self.ok(session, "search_symbols", &json!({ "query": name }));
        let hits: Vec<&Value> = res["matches"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["name"] == name && m["namespace"] == "value")
            .collect();
        assert_eq!(hits.len(), 1, "expected exactly one `{name}`, got {res}");
        hits[0]["symbol_id"].as_str().unwrap().to_string()
    }

    fn container_ids(&mut self, session: &str) -> BTreeMap<String, String> {
        let res = self.ok(session, "list_containers", &json!({}));
        res["containers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["path"].as_str().unwrap().to_string(),
                    c["container_id"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    fn begin_tx(&mut self, session: &str, ref_name: &str) -> u64 {
        self.ok(session, "begin_tx", &json!({ "ref": ref_name }))["tx_id"]
            .as_u64()
            .unwrap()
    }

    /// Stage a full body replacement and assert `tsgo` reports zero advisory diagnostics.
    fn write_clean(&mut self, session: &str, tx: u64, sid: &str, body: &str) {
        let res = self.ok(
            session,
            "write_symbol",
            &json!({ "tx_id": tx, "symbol_id": sid, "body": body }),
        );
        assert_eq!(
            res["advisory_diagnostics"].as_array().unwrap().len(),
            0,
            "[{session}] unexpected tsgo advisory diagnostics: {res}"
        );
    }

    /// Exact-unique replacement inside one symbol; asserts zero advisory diagnostics.
    fn replace_clean(&mut self, session: &str, tx: u64, sid: &str, old: &str, new: &str) {
        let res = self.ok(
            session,
            "replace_in_symbol",
            &json!({ "tx_id": tx, "symbol_id": sid, "old": old, "new": new }),
        );
        assert_eq!(
            res["advisory_diagnostics"].as_array().unwrap().len(),
            0,
            "[{session}] unexpected tsgo advisory diagnostics: {res}"
        );
    }

    fn commit(&mut self, session: &str, tx: u64) -> String {
        let res = self.ok(session, "commit", &json!({ "tx_id": tx }));
        res["commit_id"].as_str().unwrap().to_string()
    }

    fn body(&mut self, session: &str, sid: &str) -> String {
        let res = self.ok(session, "read_symbol", &json!({ "symbol_id": sid }));
        res["symbol"]["body"].as_str().unwrap().to_string()
    }

    /// Full-repository `tsgo` check over every live symbol at `ref_name` HEAD.
    fn assert_ref_sound(&self, ref_name: &str) {
        let (_, snap) = self.store.head_snapshot(ref_name).unwrap();
        let all: BTreeSet<SymbolId> = snap.live_symbols().map(|(id, _)| id.clone()).collect();
        if let Err(diags) = self.adapter.validate_scoped(&snap, &all) {
            panic!("`{ref_name}` HEAD is NOT sound under tsgo: {diags:?}");
        }
    }
}

fn warned_symbols(resp: &Value) -> BTreeSet<String> {
    resp.get("warnings")
        .and_then(|w| w.get("shown"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|w| w["symbol_id"].as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn diag_anchors(diags: &Value) -> Vec<(String, u64, String)> {
    diags
        .as_array()
        .unwrap()
        .iter()
        .map(|d| {
            (
                d["symbol_id"].as_str().unwrap().to_string(),
                d["line"].as_u64().unwrap(),
                d["message"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// Compile a directory of exported TypeScript with real `tsgo` (standalone strict `NodeNext`
/// options, mirroring the adapter's own scoped-check config). Returns (exit ok, output).
fn tsgo_compile_dir(dir: &Path) -> (bool, String) {
    fs::write(
        dir.join("tsconfig.json"),
        serde_json::to_string_pretty(&json!({
            "compilerOptions": {
                "target": "ES2022",
                "module": "NodeNext",
                "moduleResolution": "NodeNext",
                "strict": true,
                "noEmit": true,
                "skipLibCheck": true
            },
            "include": ["src/**/*.ts"]
        }))
        .unwrap(),
    )
    .unwrap();
    let out = crate::tsgo_command()
        .args(["--noEmit", "--pretty", "false", "-p", "tsconfig.json"])
        .current_dir(dir)
        .output()
        .expect("run tsgo on exported dir");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

// ─────────────────────────────────────────────────────────────────────────────────────────────
// Fixture: an 8-module checkout service (types, util, pricing, tax, inventory, discounts,
// orders, checkout). No `console`/node globals so the plain strict lib type-checks it.
// ─────────────────────────────────────────────────────────────────────────────────────────────

fn write_fixture_repo(dir: &Path) {
    let files: [(&str, &str); 8] = [
        (
            "src/types.ts",
            r#"export interface Money {
  cents: number;
  currency: "USD";
}

export interface LineItem {
  sku: string;
  qty: number;
  unitCents: number;
}

export interface Order {
  id: string;
  items: LineItem[];
  loyaltyTier: number;
}
"#,
        ),
        (
            "src/util.ts",
            r"export function clamp(value: number, lo: number, hi: number): number {
  return Math.min(hi, Math.max(lo, value));
}
",
        ),
        (
            "src/pricing.ts",
            r#"import type { LineItem, Money } from "./types.js";

export function roundCents(value: number): number {
  return Math.round(value);
}

export function lineTotal(item: LineItem): number {
  return roundCents(item.qty * item.unitCents);
}

export function subtotal(items: LineItem[]): Money {
  let cents = 0;
  for (const item of items) {
    cents += lineTotal(item);
  }
  return { cents, currency: "USD" };
}

export function formatCents(cents: number): string {
  return `$${(cents / 100).toFixed(2)}`;
}
"#,
        ),
        (
            "src/tax.ts",
            r#"import type { Money } from "./types.js";

export function calculateTax(amount: Money, rate: number): number {
  return Math.round(amount.cents * rate);
}
"#,
        ),
        (
            "src/inventory.ts",
            r#"import type { LineItem } from "./types.js";

export function available(sku: string): number {
  return sku.startsWith("sku-") ? 10 : 0;
}

export function canFulfil(item: LineItem): boolean {
  return available(item.sku) >= item.qty;
}
"#,
        ),
        (
            "src/discounts.ts",
            r#"import type { Money } from "./types.js";
import { clamp } from "./util.js";
import { roundCents } from "./pricing.js";

export function applyDiscount(price: Money, pct: number): Money {
  const p = clamp(pct, 0, 1);
  return { cents: roundCents(price.cents * (1 - p)), currency: price.currency };
}

export function loyaltyPct(tier: number): number {
  return clamp(tier * 0.05, 0, 0.25);
}
"#,
        ),
        (
            "src/orders.ts",
            r#"import type { Order } from "./types.js";
import { subtotal } from "./pricing.js";
import { calculateTax } from "./tax.js";
import { canFulfil } from "./inventory.js";

export function orderTaxCents(order: Order): number {
  return calculateTax(subtotal(order.items), 0.08);
}

export function describeTax(order: Order): string {
  const tax = calculateTax(subtotal(order.items), 0.08);
  return `tax=${JSON.stringify(tax)}`;
}

export function isFulfillable(order: Order): boolean {
  return order.items.every((item) => canFulfil(item));
}
"#,
        ),
        (
            "src/checkout.ts",
            r#"import type { Money, Order } from "./types.js";
import { formatCents, subtotal } from "./pricing.js";
import { calculateTax } from "./tax.js";
import { applyDiscount, loyaltyPct } from "./discounts.js";

export function checkoutTotal(order: Order): Money {
  const sub = applyDiscount(subtotal(order.items), loyaltyPct(order.loyaltyTier));
  const tax = calculateTax(sub, 0.08);
  return { cents: sub.cents + tax, currency: sub.currency };
}

export function taxSnapshot(order: Order): unknown {
  return calculateTax(subtotal(order.items), 0.08);
}

export function receipt(order: Order): string {
  return `total ${formatCents(checkoutTotal(order).cents)}`;
}
"#,
        ),
    ];
    for (rel, content) in files {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
}

// ─────────────────────────────────────────────────────────────────────────────────────────────
// Scenario 1 — 5 concurrent agents from one HEAD
// ─────────────────────────────────────────────────────────────────────────────────────────────

#[test]
fn swarm_five_concurrent_agents_same_file_edits_rebase_and_stale_rejection() {
    let base = unique_temp_dir("s1");
    let mut sw = Swarm::boot(&base, 8);

    let line_total = sw.symbol_id("agent-1", "lineTotal");
    let subtotal = sw.symbol_id("agent-2", "subtotal");
    let calc_tax = sw.symbol_id("agent-3", "calculateTax");
    let order_tax = sw.symbol_id("agent-3", "orderTaxCents");
    let checkout_total = sw.symbol_id("agent-3", "checkoutTotal");
    let describe_tax = sw.symbol_id("agent-4", "describeTax");
    let tax_snapshot = sw.symbol_id("agent-5", "taxSnapshot");

    // agent-1 and agent-2 target two different functions in the SAME file (src/pricing.ts).
    let r1 = sw.ok(
        "agent-1",
        "read_symbol",
        &json!({ "symbol_id": line_total }),
    );
    let r2 = sw.ok("agent-2", "read_symbol", &json!({ "symbol_id": subtotal }));
    assert_eq!(r1["symbol"]["container_id"], r2["symbol"]["container_id"]);
    let _ = sw.ok("agent-3", "read_symbol", &json!({ "symbol_id": calc_tax }));
    // agent-4 / agent-5 read callers of calculateTax: its contract lands in their read sets.
    let r4 = sw.ok(
        "agent-4",
        "read_symbol",
        &json!({ "symbol_id": describe_tax, "include_deps": true }),
    );
    let r5 = sw.ok(
        "agent-5",
        "read_symbol",
        &json!({ "symbol_id": tax_snapshot, "include_deps": true }),
    );
    for r in [&r4, &r5] {
        assert!(
            r["dependency_contracts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["symbol_id"] == calc_tax.as_str()),
            "calculateTax must be in the dependency contracts: {r}"
        );
    }

    // All five sessions open transactions pinned to the same `main` HEAD.
    let (root_commit, root_snap) = sw.head("agent-1", "main");
    let agents = ["agent-1", "agent-2", "agent-3", "agent-4", "agent-5"];
    let txs: Vec<u64> = agents.iter().map(|a| sw.begin_tx(a, "main")).collect();
    let (t1, t2, t3, t4, t5) = (txs[0], txs[1], txs[2], txs[3], txs[4]);
    assert_eq!(txs.iter().collect::<BTreeSet<_>>().len(), 5);
    assert_eq!(
        sw.store.stats().active_pins,
        5,
        "every open tx holds a GC pin"
    );

    // ── Everyone stages concurrently against the same base ──
    sw.replace_clean(
        "agent-1",
        t1,
        &line_total,
        "roundCents(item.qty * item.unitCents)",
        "roundCents(Math.max(0, item.qty) * item.unitCents)",
    );
    sw.replace_clean(
        "agent-2",
        t2,
        &subtotal,
        "cents += lineTotal(item);",
        "cents += item.qty > 0 ? lineTotal(item) : 0;",
    );

    // agent-3: breaking signature change `calculateTax(..): number` -> `: Money` + known callers.
    let old_surface = r4["dependency_contracts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["symbol_id"] == calc_tax.as_str())
        .unwrap()["contract"]
        .as_str()
        .unwrap()
        .to_string();
    let new_surface = old_surface.replace("=> number", "=> Money");
    assert_ne!(
        old_surface, new_surface,
        "unexpected contract surface: {old_surface}"
    );
    let res = sw.ok(
        "agent-3",
        "write_symbol",
        &json!({
            "tx_id": t3,
            "symbol_id": calc_tax,
            "body": "export function calculateTax(amount: Money, rate: number): Money {\n  return { cents: Math.round(amount.cents * rate), currency: amount.currency };\n}",
            "contract_surface": new_surface,
        }),
    );
    assert_eq!(
        res["advisory_diagnostics"].as_array().unwrap().len(),
        0,
        "{res}"
    );
    let callers = sw.ok("agent-3", "callers", &json!({ "symbol_id": calc_tax }));
    let caller_ids: BTreeSet<String> = callers["callers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["symbol_id"].as_str().unwrap().to_string())
        .collect();
    let expected_callers: BTreeSet<String> =
        [&order_tax, &describe_tax, &checkout_total, &tax_snapshot]
            .into_iter()
            .cloned()
            .collect();
    assert_eq!(caller_ids, expected_callers);
    sw.replace_clean("agent-3", t3, &order_tax, "0.08);", "0.08).cents;");
    sw.replace_clean(
        "agent-3",
        t3,
        &checkout_total,
        "sub.cents + tax,",
        "sub.cents + tax.cents,",
    );

    // agent-4: a caller edit that is valid ONLY under the old `number` signature.
    sw.write_clean(
        "agent-4",
        t4,
        &describe_tax,
        "export function describeTax(order: Order): string {\n  const tax = calculateTax(subtotal(order.items), 0.08);\n  return `tax=${tax.toFixed(2)}`;\n}",
    );
    // agent-5: a stale call site that assumes `calculateTax` still returns `number`.
    let stale_body = "export function taxSnapshot(order: Order): unknown {\n  const tax: number = calculateTax(subtotal(order.items), 0.08);\n  return tax * 2;\n}";
    sw.write_clean("agent-5", t5, &tax_snapshot, stale_body);

    // ── Commits land in swarm order ──
    let c1 = sw.commit("agent-1", t1);
    let c2 = sw.commit("agent-2", t2); // same file, different function: lands cleanly
    let c3 = sw.commit("agent-3", t3); // breaking change + callers: lands cleanly
    assert_eq!(
        [&c1, &c2, &c3].into_iter().collect::<BTreeSet<_>>().len(),
        3
    );
    assert_ne!(c1, root_commit);
    let pricing_now = sw.body("agent-1", &line_total);
    assert!(pricing_now.contains("Math.max(0, item.qty)"));
    let subtotal_now = sw.body("agent-2", &subtotal);
    assert!(
        subtotal_now.contains("item.qty > 0 ?"),
        "agent-1's commit must not clobber agent-2's edit"
    );

    // agent-4 calls an unrelated tool and gets the piggybacked stale-contract warning.
    let probe = sw.call("agent-4", "list_containers", &json!({}));
    assert!(probe["ok"].as_bool().unwrap());
    let warned = warned_symbols(&probe);
    assert!(
        warned.contains(&calc_tax),
        "agent-4 must be warned that calculateTax changed: {probe}"
    );
    let item = probe["warnings"]["shown"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["symbol_id"] == calc_tax.as_str())
        .unwrap();
    assert_ne!(item["previous_version"], item["current_version"]);
    // Warnings are delivered once per (symbol, version): a second call is quiet for calculateTax.
    let again = sw.call("agent-4", "head", &json!({}));
    assert!(!warned_symbols(&again).contains(&calc_tax));

    // agent-4 rebases: its staged body is kept, and tsgo flags it against the new signature.
    let rebase = sw.ok("agent-4", "rebase_tx", &json!({ "tx_id": t4 }));
    assert_eq!(rebase["new_base_commit"].as_str().unwrap(), c3);
    assert_eq!(rebase["conflicting_symbols"].as_array().unwrap().len(), 0);
    let anchors = diag_anchors(&rebase["advisory_diagnostics"]);
    assert!(
        anchors
            .iter()
            .any(|(sid, line, msg)| sid == &describe_tax && *line == 3 && msg.contains("toFixed")),
        "expected describeTax:3 toFixed diagnostic after rebase, got {anchors:?}"
    );
    // ...updates the staged body to the new contract and commits cleanly.
    sw.write_clean(
        "agent-4",
        t4,
        &describe_tax,
        "export function describeTax(order: Order): string {\n  const tax = calculateTax(subtotal(order.items), 0.08);\n  return `tax=${tax.cents.toFixed(2)}`;\n}",
    );
    let c4 = sw.commit("agent-4", t4);

    // agent-5 ignores its warning and commits the stale call site -> rejected by real tsgo.
    let rejected = sw.call("agent-5", "commit", &json!({ "tx_id": t5 }));
    assert!(
        !rejected["ok"].as_bool().unwrap(),
        "stale call site must be rejected: {rejected}"
    );
    let err = rejected["result"]["error"].as_str().unwrap();
    assert!(
        err.contains("validation failed"),
        "expected tsgo ValidationFailed, got: {err}"
    );
    assert!(
        warned_symbols(&rejected).contains(&calc_tax),
        "agent-5 was told calculateTax changed and committed anyway: {rejected}"
    );
    // Tx survival: the rejected tx stays open (staged writes + pin) until agent-5 aborts it.
    assert_eq!(rejected["result"]["tx_alive"], true, "{rejected}");
    assert_eq!(rejected["result"]["tx_id"], t5, "{rejected}");
    let aborted = sw.call("agent-5", "abort", &json!({ "tx_id": t5 }));
    assert!(aborted["ok"].as_bool().unwrap(), "{aborted}");

    // `main` is untouched by the rejected commit and 100% sound under a full tsgo check.
    let (head_commit, _) = sw.head("observer", "main");
    assert_eq!(head_commit, c4, "rejected commit must not move main");
    sw.assert_ref_sound("main");
    assert_ne!(sw.head("observer", "main").1, root_snap);
    assert_eq!(
        sw.store.stats().active_pins,
        0,
        "all 5 txs released their pins"
    );

    // The commit error only carries a diagnostic count over MCP, so recover the exact tsgo
    // `symbol_id:line` by staging the same stale body on the new HEAD (advisory check).
    let probe_tx = sw.begin_tx("agent-5", "main");
    let res = sw.ok(
        "agent-5",
        "write_symbol",
        &json!({ "tx_id": probe_tx, "symbol_id": tax_snapshot, "body": stale_body }),
    );
    let anchors = diag_anchors(&res["advisory_diagnostics"]);
    assert!(
        anchors
            .iter()
            .any(|(sid, line, msg)| sid == &tax_snapshot && *line == 2 && msg.contains("TS2322")),
        "expected exact taxSnapshot:2 TS2322 diagnostic from tsgo, got {anchors:?}"
    );
    eprintln!("[swarm s1] agent-5 rejected with tsgo diagnostics: {anchors:?}");
    sw.ok("agent-5", "abort", &json!({ "tx_id": probe_tx }));

    let _ = fs::remove_dir_all(&base);
}

// ─────────────────────────────────────────────────────────────────────────────────────────────
// Scenario 2 — 4-way parallel branch swarm + causal N-way merge + export + compile
// ─────────────────────────────────────────────────────────────────────────────────────────────

#[test]
fn swarm_four_branch_parallel_work_and_causal_four_way_merge_exports_compiling_typescript() {
    let base = unique_temp_dir("s2");
    let mut sw = Swarm::boot(&base, 8);

    let (fork_commit, _) = sw.head("lead", "main");
    let branches = [
        "feat/tax",
        "feat/discount",
        "feat/inventory",
        "feat/rename-helper",
    ];
    for b in branches {
        // No MCP tool creates refs: the harness forks each branch from `main` HEAD directly.
        sace_engine::ObjectStore::cas_ref(&mut sw.store, b, None, fork_commit.clone()).unwrap();
    }

    let calc_tax = sw.symbol_id("lead", "calculateTax");
    let round_cents = sw.symbol_id("lead", "roundCents");
    let apply_discount = sw.symbol_id("lead", "applyDiscount");
    let available = sw.symbol_id("lead", "available");
    let format_cents = sw.symbol_id("lead", "formatCents");
    let receipt = sw.symbol_id("lead", "receipt");
    let ctrs = sw.container_ids("lead");
    let pricing_ctr = ctrs["src/pricing.ts"].clone();
    let util_ctr = ctrs["src/util.ts"].clone();

    // 4 agents open transactions on 4 branches at once.
    let tx_tax = sw.begin_tx("agent-tax", "feat/tax");
    let tx_disc = sw.begin_tx("agent-discount", "feat/discount");
    let tx_inv = sw.begin_tx("agent-inventory", "feat/inventory");
    let tx_ren = sw.begin_tx("agent-rename", "feat/rename-helper");

    // feat/tax: body edits of calculateTax AND roundCents (roundCents is moved on another branch).
    sw.replace_clean(
        "agent-tax",
        tx_tax,
        &calc_tax,
        "Math.round(amount.cents * rate)",
        "Math.ceil(amount.cents * rate)",
    );
    sw.replace_clean(
        "agent-tax",
        tx_tax,
        &round_cents,
        "Math.round(value)",
        "Math.round(value + Number.EPSILON)",
    );

    // feat/discount: body edit of applyDiscount.
    sw.replace_clean(
        "agent-discount",
        tx_disc,
        &apply_discount,
        "clamp(pct, 0, 1)",
        "clamp(pct, 0, 0.9)",
    );

    // feat/inventory: body edit of available.
    sw.replace_clean(
        "agent-inventory",
        tx_inv,
        &available,
        "? 10 : 0",
        "? 25 : 0",
    );

    // feat/rename-helper: metadata-only MOVE of roundCents (pricing.ts -> util.ts, body untouched)
    // plus a real rename formatCents -> formatMoney (name, declaration, contract, caller).
    let mv = sw.ok(
        "agent-rename",
        "move_symbol",
        &json!({ "tx_id": tx_ren, "symbol_id": round_cents, "container_id": util_ctr }),
    );
    assert_eq!(
        mv["advisory_diagnostics"].as_array().unwrap().len(),
        0,
        "{mv}"
    );
    let rn = sw.ok(
        "agent-rename",
        "rename_symbol",
        // Legacy metadata-only rename: this branch rewrites the declaration and caller by hand.
        &json!({ "tx_id": tx_ren, "symbol_id": format_cents, "new_name": "formatMoney", "update_references": false }),
    );
    assert!(rn["staged"].as_bool().unwrap());
    let fc_read = sw.ok(
        "agent-rename",
        "read_symbol",
        &json!({ "symbol_id": format_cents }),
    );
    let fc_surface = fc_read["symbol"]["contract"]["surface"]
        .as_str()
        .unwrap()
        .replace("formatCents", "formatMoney");
    let res = sw.ok(
        "agent-rename",
        "write_symbol",
        &json!({
            "tx_id": tx_ren,
            "symbol_id": format_cents,
            "body": "export function formatMoney(cents: number): string {\n  return `$${(cents / 100).toFixed(2)}`;\n}",
            "contract_surface": fc_surface,
        }),
    );
    assert_eq!(
        res["advisory_diagnostics"].as_array().unwrap().len(),
        0,
        "{res}"
    );
    sw.replace_clean(
        "agent-rename",
        tx_ren,
        &receipt,
        "formatCents(",
        "formatMoney(",
    );

    let tips: Vec<String> = vec![
        sw.commit("agent-tax", tx_tax),
        sw.commit("agent-discount", tx_disc),
        sw.commit("agent-inventory", tx_inv),
        sw.commit("agent-rename", tx_ren),
    ];
    for (b, tip) in branches.iter().zip(&tips) {
        assert_eq!(&sw.head("lead", b).0, tip);
        sw.assert_ref_sound(b);
    }
    assert_eq!(
        sw.head("lead", "main").0,
        fork_commit,
        "branch work never touches main"
    );

    // Dry run first: N = 4 branch tips merge cleanly (tsgo-validated) without moving any ref.
    let preview = sw.ok("lead", "preview_merge", &json!({ "commits": tips }));
    assert_eq!(
        preview["ok"], true,
        "preview_merge reported conflicts: {preview}"
    );
    assert_eq!(sw.head("lead", "main").0, fork_commit);

    let merged = sw.ok(
        "lead",
        "merge_branches",
        &json!({ "commits": tips, "target_ref": "main" }),
    );
    assert!(
        merged.get("conflicts").is_none(),
        "merge conflicts: {merged}"
    );
    let merge_commit = merged["commit_id"].as_str().unwrap().to_string();
    let parents: BTreeSet<String> = merged["parents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_str().unwrap().to_string())
        .collect();
    // One merge commit joins all 4 branch tips. `merge_into_ref` also records the target's
    // pre-merge HEAD as a parent (git-octopus style), which here is the shared fork point.
    let mut expected_parents: BTreeSet<String> = tips.iter().cloned().collect();
    assert_eq!(expected_parents.len(), 4);
    expected_parents.insert(fork_commit.clone());
    assert_eq!(parents, expected_parents);
    assert_eq!(sw.head("lead", "main").0, merge_commit);

    // Full tsgo check across every live symbol of the merged HEAD.
    sw.assert_ref_sound("main");

    // Orthogonal body edit (feat/tax) + container move (feat/rename-helper) of roundCents combine.
    let rc = sw.ok("lead", "read_symbol", &json!({ "symbol_id": round_cents }));
    assert_eq!(rc["symbol"]["container_id"].as_str().unwrap(), util_ctr);
    assert!(
        rc["symbol"]["body"]
            .as_str()
            .unwrap()
            .contains("Number.EPSILON")
    );
    assert!(sw.body("lead", &calc_tax).contains("Math.ceil"));
    assert!(
        sw.body("lead", &apply_discount)
            .contains("clamp(pct, 0, 0.9)")
    );
    assert!(sw.body("lead", &available).contains("? 25 : 0"));
    let fm = sw.ok("lead", "read_symbol", &json!({ "symbol_id": format_cents }));
    assert_eq!(fm["symbol"]["display_name"], "formatMoney");
    assert_eq!(fm["symbol"]["container_id"].as_str().unwrap(), pricing_ctr);

    // Export the merged HEAD to disk and compile it with tsgo: zero errors.
    let export_dir = base.join("export");
    let exp = sw.ok(
        "lead",
        "export_git",
        &json!({ "out_dir": export_dir.to_str().unwrap() }),
    );
    let written: BTreeSet<&str> = exp["files_written"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap())
        .collect();
    for module in [
        "types",
        "util",
        "pricing",
        "tax",
        "inventory",
        "discounts",
        "orders",
        "checkout",
    ] {
        let path = format!("src/{module}.ts");
        assert!(
            written.contains(path.as_str()),
            "export_git must write {path}: {exp}"
        );
    }
    let util_src = fs::read_to_string(export_dir.join("src/util.ts")).unwrap();
    assert!(util_src.contains("export function roundCents(value: number): number"));
    assert!(util_src.contains("Number.EPSILON"));
    let pricing_src = fs::read_to_string(export_dir.join("src/pricing.ts")).unwrap();
    assert!(!pricing_src.contains("function roundCents"));
    assert!(pricing_src.contains("import { roundCents } from \"./util.js\";"));
    let checkout_src = fs::read_to_string(export_dir.join("src/checkout.ts")).unwrap();
    assert!(checkout_src.contains("formatMoney(checkoutTotal(order).cents)"));
    let (compiled, output) = tsgo_compile_dir(&export_dir);
    assert!(
        compiled,
        "exported TypeScript must compile with zero tsgo errors:\n{output}"
    );

    let _ = fs::remove_dir_all(&base);
}

// ─────────────────────────────────────────────────────────────────────────────────────────────
// Scenario 3 — bounded RAM, deduplicated storage, exact GC under swarm load
// ─────────────────────────────────────────────────────────────────────────────────────────────

#[test]
fn swarm_twenty_overlapping_commits_bounded_ram_dedup_storage_and_exact_gc() {
    const CACHE_CAP: usize = 4;
    const ROUNDS: usize = 4;
    let base = unique_temp_dir("s3");
    let mut sw = Swarm::boot(&base, CACHE_CAP);

    // Each agent owns one symbol and revises it once per round (5 agents x 4 rounds = 20 commits).
    let owned = [
        "clamp",
        "roundCents",
        "available",
        "loyaltyPct",
        "isFulfillable",
    ];
    let agents = ["agent-1", "agent-2", "agent-3", "agent-4", "agent-5"];
    let sym_ids: Vec<SymbolId> = owned.iter().map(|n| sw.symbol_id("agent-1", n)).collect();
    let originals: Vec<String> = sym_ids.iter().map(|s| sw.body("agent-1", s)).collect();
    let subtotal = sw.symbol_id("pinned-agent", "subtotal");

    let initial = sw.store.stats();
    assert_eq!(initial.disk_snapshots, 1);
    let n0 = initial.disk_symbol_blobs;
    assert!(n0 >= 18, "fixture should import >= 18 symbols, got {n0}");

    let mut commits_done = 0usize;
    let mut max_cache_seen = 0usize;
    let mut pinned: Option<(u64, String)> = None;

    for round in 0..ROUNDS {
        // Overlap: all 5 agents begin from the same HEAD and stage before anyone commits.
        let txs: Vec<u64> = agents.iter().map(|a| sw.begin_tx(a, "main")).collect();
        for (i, agent) in agents.iter().enumerate() {
            let first_nl = originals[i].find('\n').unwrap();
            let body = format!(
                "{}\n  // swarm revision r{round} by {agent}{}",
                &originals[i][..first_nl],
                &originals[i][first_nl..]
            );
            sw.write_clean(agent, txs[i], &sym_ids[i], &body);
        }
        for (i, agent) in agents.iter().enumerate() {
            if i > 0 {
                // Later committers rebase onto the moved HEAD first (loads snapshots via cache).
                let rb = sw.ok(agent, "rebase_tx", &json!({ "tx_id": txs[i] }));
                assert_eq!(rb["conflicting_symbols"].as_array().unwrap().len(), 0);
                assert_eq!(rb["advisory_diagnostics"].as_array().unwrap().len(), 0);
            }
            let before = sw.store.stats();
            sw.commit(agent, txs[i]);
            commits_done += 1;
            let after = sw.store.stats();
            max_cache_seen = max_cache_seen.max(after.ram_cache_entries);
            assert!(
                after.ram_cache_entries <= CACHE_CAP,
                "RAM snapshot cache exceeded cap after commit {commits_done}: {after:?}"
            );
            // O(k) deduplicated storage: one changed symbol -> exactly 1 new blob + 1 delta snapshot.
            assert_eq!(
                after.disk_symbol_blobs,
                before.disk_symbol_blobs + 1,
                "{after:?}"
            );
            assert_eq!(after.disk_snapshots, before.disk_snapshots + 1, "{after:?}");
        }
        if round == 0 {
            // A long-lived transaction pinned to HEAD after commit #5 stays open across GC.
            let tx = sw.begin_tx("pinned-agent", "main");
            let (_, snap) = sw.head("pinned-agent", "main");
            sw.replace_clean(
                "pinned-agent",
                tx,
                &subtotal,
                "let cents = 0;",
                "let cents = 0; // pinned edit",
            );
            pinned = Some((tx, snap));
        }
    }
    assert_eq!(commits_done, 20);
    assert!(
        max_cache_seen > 0,
        "cache was never exercised; the RAM bound check would be vacuous"
    );
    let (pinned_tx, pinned_snap) = pinned.unwrap();

    let pre_gc = sw.store.stats();
    assert_eq!(pre_gc.disk_snapshots, 1 + 20);
    assert_eq!(pre_gc.disk_symbol_blobs, n0 + 20);
    assert_eq!(
        pre_gc.active_pins, 1,
        "only the pinned tx holds a pin: {pre_gc:?}"
    );

    // GC #1 via MCP while the pinned tx is open.
    // keep = HEAD (compacted) + pinned snapshot + its delta chain back to the root (commits 0..5).
    let gc1 = sw.ok("gc-operator", "gc_sweep", &json!({}));
    assert_eq!(gc1["active_txs"], 1);
    assert_eq!(gc1["staged_writes"], 1);
    let pinned_after_commit = 5usize;
    let expected_reclaimed = (1 + 20) - (1 + (pinned_after_commit + 1));
    assert_eq!(
        usize::try_from(gc1["reclaimed_snapshots"].as_u64().unwrap()).unwrap(),
        expected_reclaimed
    );
    let post_gc = sw.store.stats();
    assert_eq!(post_gc.disk_snapshots, 1 + pinned_after_commit + 1);
    // Live blobs: root manifest (n0) + round-1 deltas (5) + HEAD's round-4 versions (5).
    // Round-2 and round-3 versions (10 blobs) are dead and reclaimed.
    assert_eq!(post_gc.disk_symbol_blobs, n0 + 5 + 5, "{post_gc:?}");
    assert_eq!(post_gc.active_pins, 1);
    assert!(post_gc.ram_cache_entries <= CACHE_CAP);
    assert!(sace_engine::ObjectStore::has_snapshot(
        &sw.store,
        &pinned_snap
    ));

    // The pinned transaction is still fully usable: it commits on top of the 20-commit HEAD.
    let pinned_commit = sw.commit("pinned-agent", pinned_tx);
    assert_eq!(sw.head("pinned-agent", "main").0, pinned_commit);
    assert!(
        sw.body("pinned-agent", &subtotal)
            .contains("// pinned edit")
    );
    sw.assert_ref_sound("main");

    // GC #2 with no open txs: exactly one standalone snapshot + one blob per live symbol remain.
    let gc2 = sw.ok("gc-operator", "gc_sweep", &json!({}));
    assert_eq!(gc2["active_txs"], 0);
    assert_eq!(
        usize::try_from(gc2["reclaimed_snapshots"].as_u64().unwrap()).unwrap(),
        1 + pinned_after_commit + 1
    );
    let final_stats = sw.store.stats();
    assert_eq!(final_stats.disk_snapshots, 1);
    assert_eq!(final_stats.disk_symbol_blobs, n0);
    assert_eq!(final_stats.active_pins, 0);
    assert!(final_stats.ram_cache_entries <= CACHE_CAP);
    eprintln!(
        "[swarm s3] 21 commits, cache max {max_cache_seen}/{CACHE_CAP}, gc1 reclaimed {} snapshots + 10 blobs, final {final_stats:?}",
        gc1["reclaimed_snapshots"]
    );

    // Everything still reads back after GC (HEAD symbols all resolvable on disk).
    for (i, sid) in sym_ids.iter().enumerate() {
        assert!(sw.body("agent-1", sid).contains(&format!(
            "swarm revision r{} by {}",
            ROUNDS - 1,
            agents[i]
        )));
    }

    let _ = fs::remove_dir_all(&base);
}

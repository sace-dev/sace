//! Regression tests for #69 (compact MCP JSON, empty-warnings omission, `list_containers` compact),
//! #70 (slim `read_symbol` + opt-in context pack + read-set preservation), #71 (deduplicated batch
//! `read_symbols` for snapshot and open-tx reads), slim `stage_batch` replies, and `grep_graph` `path_prefix`.
//! Also #72: the response token budget on the unbounded read tools (structural truncation).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers abort on setup failure by design"
)]

use sace_engine::{CompatClass, LanguageAdapter, MemoryStore, SoundnessMode};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolVersion,
};
use sace_sgp::{SgpServer, ToolRequest, ToolResponse, token_budget::TokenBudget};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug)]
struct SimpleAdapter;

impl LanguageAdapter for SimpleAdapter {
    fn language(&self) -> &'static str {
        "mock"
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }
    fn compute_derived_writes(
        &self,
        _snapshot: &Snapshot,
        _writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }
    fn analyze_symbol(
        &self,
        _snapshot: &Snapshot,
        sv: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        let sig = sv
            .body
            .split('{')
            .next()
            .unwrap_or(&sv.body)
            .trim()
            .to_string();
        Ok((sv.refs.clone(), Contract::new("mock", sig)))
    }
    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.contract_hash == new.contract_hash {
            CompatClass::Identical
        } else {
            CompatClass::Breaking
        }
    }
    fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }
    fn validate_scoped(
        &self,
        _snapshot: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
    fn project_container(
        &self,
        _snapshot: &Snapshot,
        _container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("not needed".into())
    }
}

fn sym(id: &str, ctr_id: &str, name: &str, body: &str, order: u32, deps: &[&str]) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "mock".into(),
        kind: "function".into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: ctr_id.into(),
        parent_id: None,
        visibility: "exported".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("mock", body.split('{').next().unwrap_or(body).trim()),
        refs: deps
            .iter()
            .map(|d| DependencyEdge {
                kind: EdgeKind::Calls,
                to: (*d).into(),
            })
            .collect(),
        order_rank: u64::from(order),
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: Some(order * 10 + 1),
    };
    sv.rehash();
    sv
}

fn seeded() -> (SgpServer, MemoryStore) {
    let mut c1 = Container::new("ctr_a", "mock", "module", "pkg/a/mod.mock", false);
    c1.external_imports = vec!["import std".into()];
    c1.members = vec!["sym_1".into(), "sym_2".into(), "sym_3".into()];
    c1.rehash();

    let mut c2 = Container::new("ctr_b", "mock", "module", "pkg/b/helper.mock", false);
    c2.external_imports = vec!["import io".into()];
    c2.members = vec!["sym_dep".into()];
    c2.rehash();

    let snap = Snapshot::from_maps(
        BTreeMap::from([
            (
                "sym_1".into(),
                sym(
                    "sym_1",
                    "ctr_a",
                    "one",
                    "fn one() { needle(); dep(); }",
                    0,
                    &["sym_dep"],
                ),
            ),
            (
                "sym_2".into(),
                sym(
                    "sym_2",
                    "ctr_a",
                    "two",
                    "fn two() { dep(); }",
                    1,
                    &["sym_dep"],
                ),
            ),
            (
                "sym_3".into(),
                sym("sym_3", "ctr_a", "three", "fn three() {}", 2, &[]),
            ),
            (
                "sym_dep".into(),
                sym("sym_dep", "ctr_b", "dep", "fn dep() { needle(); }", 0, &[]),
            ),
        ]),
        BTreeMap::from([("ctr_a".into(), c1), ("ctr_b".into(), c2)]),
    );
    let (store, _root) = MemoryStore::init_with_root(snap, "main");
    (SgpServer::new(2, 10), store)
}

fn call(
    server: &mut SgpServer,
    store: &mut MemoryStore,
    sess: &str,
    tool: &str,
    params: Value,
) -> ToolResponse {
    server.handle(
        store,
        &SimpleAdapter,
        &ToolRequest {
            session_id: sess.into(),
            tool: tool.into(),
            params,
        },
    )
}

#[test]
fn compact_json_omits_pretty_whitespace_and_empty_warnings() {
    let (mut server, mut store) = seeded();
    let msg = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": "list_containers", "arguments": {} }
    });
    let reply = server
        .handle_jsonrpc(&mut store, &SimpleAdapter, "s1", &msg)
        .unwrap();
    let text = reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(!text.contains("\n  "), "expected compact JSON, got: {text}");
    let parsed: Value = serde_json::from_str(text).unwrap();
    assert!(
        parsed.get("warnings").is_none(),
        "empty warnings should be omitted: {text}"
    );
    assert_eq!(parsed["ok"], json!(true));
}

#[test]
fn list_containers_compact_and_paths_only_modes() {
    let (mut server, mut store) = seeded();
    let full = call(&mut server, &mut store, "s1", "list_containers", json!({}));
    let compact = call(
        &mut server,
        &mut store,
        "s1",
        "list_containers",
        json!({ "compact": true }),
    );
    let paths_only = call(
        &mut server,
        &mut store,
        "s1",
        "list_containers",
        json!({ "paths_only": true }),
    );
    assert!(full.ok && compact.ok && paths_only.ok);
    assert_eq!(
        compact.result["containers"],
        json!(["pkg/a/mod.mock (ctr_a, 3)", "pkg/b/helper.mock (ctr_b, 1)"])
    );
    assert_eq!(
        paths_only.result["containers"],
        json!(["pkg/a/mod.mock", "pkg/b/helper.mock"])
    );
    assert!(
        serde_json::to_string(&compact.result).unwrap().len()
            < serde_json::to_string(&full.result).unwrap().len()
    );
}

#[test]
fn read_symbol_slim_by_default_opt_in_context_and_preserves_stale_warnings() {
    let (mut server, mut store) = seeded();
    let slim = call(
        &mut server,
        &mut store,
        "reader",
        "read_symbol",
        json!({ "symbol_id": "sym_1" }),
    );
    assert!(slim.ok, "{}", slim.result);
    assert!(slim.result.get("container_outline").is_none());
    assert!(slim.result.get("dependency_contracts").is_none());
    assert!(slim.result.get("container_imports").is_none());
    assert!(slim.result["symbol"].get("body_hash").is_none());
    assert!(slim.result["symbol"].get("refs").is_none());
    assert_eq!(
        slim.result["symbol"]["body"],
        json!("fn one() { needle(); dep(); }")
    );

    let full = call(
        &mut server,
        &mut store,
        "reader2",
        "read_symbol",
        json!({
            "symbol_id": "sym_1",
            "include_outline": true,
            "include_deps": true,
            "include_imports": true,
            "include_metadata": true,
        }),
    );
    assert!(full.ok, "{}", full.result);
    assert_eq!(
        full.result["container_outline"].as_array().unwrap().len(),
        2
    );
    assert_eq!(
        full.result["dependency_contracts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(full.result["container_imports"], json!(["import std"]));
    assert!(full.result["symbol"].get("body_hash").is_some());
    assert!(
        serde_json::to_string(&slim.result).unwrap().len() * 2
            < serde_json::to_string(&full.result).unwrap().len()
    );

    // Even though `reader` omitted dependency_contracts, `sym_dep` must still be tracked in its
    // warning cursor when another agent changes `sym_dep`'s contract.
    let tx = call(&mut server, &mut store, "writer", "begin_tx", json!({})).result["tx_id"]
        .as_u64()
        .unwrap();
    assert!(
        call(
            &mut server,
            &mut store,
            "writer",
            "write_symbol",
            json!({ "tx_id": tx, "symbol_id": "sym_dep", "body": "fn dep(x: i32) { needle(); }" }),
        )
        .ok
    );
    assert!(
        call(
            &mut server,
            &mut store,
            "writer",
            "commit",
            json!({ "tx_id": tx, "message": "change dep sig" }),
        )
        .ok
    );
    let probe = call(&mut server, &mut store, "reader", "head", json!({}));
    assert!(
        probe
            .warnings
            .shown
            .iter()
            .any(|w| w.symbol_id == "sym_dep"),
        "expected stale warning for sym_dep even with include_deps=false: {:?}",
        probe.warnings
    );
}

#[test]
fn read_symbols_deduplicates_containers_outlines_deps_and_supports_tx_overlay() {
    let (mut server, mut store) = seeded();
    let batch = call(
        &mut server,
        &mut store,
        "s1",
        "read_symbols",
        json!({
            "symbol_ids": ["sym_1", "sym_2", "missing_id"],
            "include_outline": true,
            "include_deps": true,
            "include_imports": true,
        }),
    );
    assert!(batch.ok, "{}", batch.result);
    let syms = batch.result["symbols"].as_array().unwrap();
    assert_eq!(syms.len(), 3);
    assert_eq!(syms[0]["symbol"]["symbol_id"], json!("sym_1"));
    assert_eq!(syms[1]["symbol"]["symbol_id"], json!("sym_2"));
    assert!(syms[2]["error"].as_str().unwrap().contains("missing_id"));

    // ctr_a emitted once, outline omits sym_1 and sym_2 (leaving only sym_3).
    let ctrs = batch.result["containers"].as_object().unwrap();
    assert_eq!(ctrs.len(), 1);
    let outline = ctrs["ctr_a"]["outline"].as_array().unwrap();
    assert_eq!(outline.len(), 1);
    assert_eq!(outline[0]["symbol_id"], json!("sym_3"));
    assert_eq!(ctrs["ctr_a"]["imports"], json!(["import std"]));

    // sym_dep is depended on by both sym_1 and sym_2, emitted once in dependency_contracts.
    let deps = batch.result["dependency_contracts"].as_array().unwrap();
    assert_eq!(deps.len(), 1);
    assert_eq!(deps[0]["symbol_id"], json!("sym_dep"));

    // Open-tx overlay visibility in read_symbols(tx_id) + slim stage_batch reply.
    let tx = call(&mut server, &mut store, "s1", "begin_tx", json!({})).result["tx_id"]
        .as_u64()
        .unwrap();
    let staged = call(
        &mut server,
        &mut store,
        "s1",
        "stage_batch",
        json!({
            "tx_id": tx,
            "ops": [
                { "op": "replace_in_symbol", "symbol_id": "sym_1", "old": "needle()", "new": "updated()" }
            ]
        }),
    );
    assert!(staged.ok, "{}", staged.result);
    let op_res = &staged.result["results"][0]["result"];
    assert_eq!(op_res["staged"], json!(true));
    assert!(
        op_res.get("symbol").is_none(),
        "stage_batch must not echo full symbol: {op_res}"
    );

    let tx_batch = call(
        &mut server,
        &mut store,
        "s1",
        "read_symbols",
        json!({ "tx_id": tx, "symbol_ids": ["sym_1", "sym_2"] }),
    );
    assert!(tx_batch.ok, "{}", tx_batch.result);
    assert_eq!(tx_batch.result["symbols"][0]["staged"], json!(true));
    assert_eq!(
        tx_batch.result["symbols"][0]["symbol"]["body"],
        json!("fn one() { updated(); dep(); }")
    );
    assert_eq!(tx_batch.result["symbols"][1]["staged"], json!(false));
}

#[test]
fn grep_graph_path_prefix_scopes_results() {
    let (mut server, mut store) = seeded();
    let all = call(
        &mut server,
        &mut store,
        "s1",
        "grep_graph",
        json!({ "pattern": "needle" }),
    );
    let scoped = call(
        &mut server,
        &mut store,
        "s1",
        "grep_graph",
        json!({ "pattern": "needle", "path_prefix": "pkg/a/" }),
    );
    assert_eq!(all.result["hits"].as_array().unwrap().len(), 2);
    let hits = scoped.result["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["path"], json!("pkg/a/mod.mock"));
}

/// A store whose one container holds `n` members, every body containing `needle`, served by a
/// server pinned to the default response budget (independent of the environment).
fn wide(n: usize) -> (SgpServer, MemoryStore) {
    let ids: Vec<String> = (0..n).map(|i| format!("sym_w{i:05}")).collect();
    let mut ctr = Container::new("ctr_wide", "mock", "module", "pkg/wide/mod.mock", false);
    ctr.members = ids.iter().map(|id| id.as_str().into()).collect();
    ctr.rehash();
    let symbols: BTreeMap<SymbolId, SymbolVersion> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            let name = format!("wide_{i:05}");
            let body = format!("fn {name}(input: &str) -> usize {{ needle(input); input.len() }}");
            let order = u32::try_from(i).unwrap();
            (
                id.as_str().into(),
                sym(id, "ctr_wide", &name, &body, order, &[]),
            )
        })
        .collect();
    let snap = Snapshot::from_maps(symbols, BTreeMap::from([("ctr_wide".into(), ctr)]));
    let (store, _root) = MemoryStore::init_with_root(snap, "main");
    let server = SgpServer::new(2, 10).with_response_budget(Some(TokenBudget::default()));
    (server, store)
}

#[test]
fn response_budget_truncates_huge_read_replies_into_valid_marked_json() {
    let (mut server, mut store) = wide(1_000);
    let cases = [
        (
            "grep_graph",
            json!({ "pattern": "needle", "limit": 5_000 }),
            "/hits",
        ),
        (
            "search_symbols",
            json!({ "query": "wide_", "limit": 5_000 }),
            "/matches",
        ),
        (
            "read_container",
            json!({ "container_id": "ctr_wide" }),
            "/outline",
        ),
    ];
    for (tool, params, list) in cases {
        let resp = call(&mut server, &mut store, "s1", tool, params);
        assert!(resp.ok, "{tool}: {}", resp.result);
        let text = serde_json::to_string(&resp.result).unwrap();
        assert!(text.len() <= 100_000, "{tool}: {} bytes", text.len());
        // Always valid structured JSON, never a cut-off string.
        let parsed: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["truncated"], json!(true), "{tool}");
        let kept = parsed
            .pointer(list)
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        assert!(kept > 0 && kept < 1_000, "{tool}: kept {kept}");
        assert_eq!(parsed["omitted_items"], json!(1_000 - kept), "{tool}");
        assert!(parsed["total_bytes"].as_u64().unwrap() > 100_000, "{tool}");
        let hint = parsed["continuation_hint"].as_str().unwrap();
        assert!(hint.contains(tool), "{tool}: {hint}");
        assert_eq!(
            parsed["truncation"]["sites"][0]["pointer"],
            json!(list),
            "{tool}"
        );
    }
}

#[test]
fn per_call_max_bytes_and_max_tokens_override_the_server_budget() {
    let (mut server, mut store) = wide(1_000);
    let grep = |extra: Value| {
        let mut params = json!({ "pattern": "needle", "limit": 5_000 });
        if let (Value::Object(params), Value::Object(extra)) = (&mut params, extra) {
            params.extend(extra);
        }
        params
    };
    let size = |resp: &ToolResponse| serde_json::to_string(&resp.result).unwrap().len();

    let open = call(
        &mut server,
        &mut store,
        "s1",
        "grep_graph",
        grep(json!({ "max_bytes": 10_000_000 })),
    );
    assert!(open.ok, "{}", open.result);
    assert!(open.result.get("truncated").is_none());
    assert_eq!(open.result["hits"].as_array().unwrap().len(), 1_000);

    let by_tokens = call(
        &mut server,
        &mut store,
        "s1",
        "grep_graph",
        grep(json!({ "max_tokens": 1_000 })),
    );
    assert_eq!(by_tokens.result["truncated"], json!(true));
    assert!(size(&by_tokens) <= 4_000, "{}", size(&by_tokens));

    // Both given: the tighter one wins.
    let tighter = call(
        &mut server,
        &mut store,
        "s1",
        "grep_graph",
        grep(json!({ "max_bytes": 2_000, "max_tokens": 1_000_000 })),
    );
    assert_eq!(tighter.result["truncated"], json!(true));
    assert!(size(&tighter) <= 2_000, "{}", size(&tighter));

    // A per-call budget below the floor is raised to it (1 KiB), never below.
    let floor = call(
        &mut server,
        &mut store,
        "s1",
        "grep_graph",
        grep(json!({ "max_bytes": 1 })),
    );
    assert_eq!(floor.result["truncated"], json!(true));
    assert!(size(&floor) <= 1_024, "{}", size(&floor));

    // Server-wide guard off: replies pass whole unless the call asks for a budget.
    let mut server = server.with_response_budget(None);
    assert_eq!(server.response_budget(), None);
    let whole = call(&mut server, &mut store, "s1", "grep_graph", grep(json!({})));
    assert!(whole.result.get("truncated").is_none());
    assert_eq!(whole.result["hits"].as_array().unwrap().len(), 1_000);
    let asked = call(
        &mut server,
        &mut store,
        "s1",
        "grep_graph",
        grep(json!({ "max_bytes": 5_000 })),
    );
    assert_eq!(asked.result["truncated"], json!(true));
    assert!(size(&asked) <= 5_000, "{}", size(&asked));
}

#[test]
fn response_budget_never_touches_small_replies_failures_or_diagnostic_tools() {
    // Default budget: small replies are identical to an unbudgeted server's.
    let (budgeted, mut store) = seeded();
    let mut budgeted = budgeted.with_response_budget(Some(TokenBudget::default()));
    let mut unbudgeted = SgpServer::new(2, 10).with_response_budget(None);
    let reads = [
        ("list_containers", json!({})),
        ("search_symbols", json!({ "query": "o" })),
        ("grep_graph", json!({ "pattern": "needle" })),
        ("read_container", json!({ "container_id": "ctr_a" })),
    ];
    for (tool, params) in reads {
        let with = call(&mut budgeted, &mut store, "s1", tool, params.clone());
        let without = call(&mut unbudgeted, &mut store, "s2", tool, params);
        assert!(with.ok, "{tool}: {}", with.result);
        assert_eq!(with.result, without.result, "{tool}");
        assert!(with.result.get("truncated").is_none(), "{tool}");
    }

    // A tiny server budget still cuts a budgeted read down to valid JSON...
    let mut tiny =
        SgpServer::new(2, 10).with_response_budget(TokenBudget::with_hard_bytes(64).ok());
    let grep = call(
        &mut tiny,
        &mut store,
        "t",
        "grep_graph",
        json!({ "pattern": "needle" }),
    );
    assert!(grep.ok, "{}", grep.result);
    assert_eq!(grep.result["truncated"], json!(true));
    let text = serde_json::to_string(&grep.result).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), grep.result);

    // ...but never another tool's reply, nor any failure. (`diff_tx` carries its own
    // `truncated: false` field, so look for the budget marker's own keys.)
    let untouched = |resp: &ToolResponse| {
        assert_ne!(
            resp.result.get("truncated"),
            Some(&json!(true)),
            "{}",
            resp.result
        );
        for key in ["omitted_items", "total_bytes", "truncation"] {
            assert!(resp.result.get(key).is_none(), "{key}: {}", resp.result);
        }
        assert!(serde_json::to_string(&resp.result).unwrap().len() > 64);
    };
    let read = call(
        &mut tiny,
        &mut store,
        "t",
        "read_symbol",
        json!({ "symbol_id": "sym_1" }),
    );
    assert!(read.ok, "{}", read.result);
    untouched(&read);
    assert_eq!(
        read.result["symbol"]["body"],
        json!("fn one() { needle(); dep(); }")
    );
    let missing = call(
        &mut tiny,
        &mut store,
        "t",
        "read_container",
        json!({ "container_id": "no_such_container_and_a_name_long_enough_to_bust_the_budget" }),
    );
    assert!(!missing.ok);
    untouched(&missing);
    assert!(
        missing.result["error"]
            .as_str()
            .unwrap()
            .contains("no_such_container")
    );

    let empty_tx = call(&mut tiny, &mut store, "t", "begin_tx", json!({})).result["tx_id"]
        .as_u64()
        .unwrap();
    let refused = call(
        &mut tiny,
        &mut store,
        "t",
        "commit",
        json!({ "tx_id": empty_tx }),
    );
    assert!(!refused.ok, "{}", refused.result);
    untouched(&refused);

    let tx = call(&mut tiny, &mut store, "t", "begin_tx", json!({})).result["tx_id"]
        .as_u64()
        .unwrap();
    let staged = call(
        &mut tiny,
        &mut store,
        "t",
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": "sym_3", "body": "fn three() { needle(); }" }),
    );
    assert!(staged.ok, "{}", staged.result);
    untouched(&staged);
    for tool in ["preview_tx", "diff_tx"] {
        let resp = call(&mut tiny, &mut store, "t", tool, json!({ "tx_id": tx }));
        untouched(&resp);
    }
}

#[test]
fn budgeted_tools_advertise_max_bytes() {
    let schemas = SgpServer::tool_schemas();
    for tool in schemas.as_array().unwrap() {
        let name = tool["name"].as_str().unwrap();
        let props = &tool["inputSchema"]["properties"];
        let budgeted = matches!(
            name,
            "list_containers" | "search_symbols" | "grep_graph" | "read_container" | "diff_refs"
        );
        assert_eq!(props.get("max_bytes").is_some(), budgeted, "{name}");
    }
}

#[test]
fn neighborhood_deduplicates_resolved_contracts_and_tracks_the_read_set() {
    let (mut server, mut store) = seeded();
    let (batch, reads) = server.handle_detached_read(
        &mut store,
        &SimpleAdapter,
        "read_neighborhood",
        &json!({ "symbol_ids": ["sym_1", "sym_2", "sym_1", "missing"] }),
    );
    assert!(batch.ok, "{}", batch.result);
    let targets = batch.result["targets"].as_array().unwrap();
    assert_eq!(targets.len(), 3);
    assert!(targets.iter().any(|target| target.get("error").is_some()));
    let neighbors = batch.result["neighbors"].as_array().unwrap();
    assert_eq!(neighbors.len(), 1);
    assert_eq!(neighbors[0]["symbol_id"], "sym_dep");
    assert_eq!(neighbors[0]["contract"], "fn dep()");
    assert_eq!(neighbors[0]["dependency_hop"], 1);
    assert!(neighbors[0].get("body").is_none());
    assert_eq!(
        reads,
        BTreeSet::from(["sym_1".into(), "sym_2".into(), "sym_dep".into()])
    );

    let (reverse, reads) = server.handle_detached_read(
        &mut store,
        &SimpleAdapter,
        "read_neighborhood",
        &json!({
            "symbol_ids": ["sym_dep"], "caller_depth": 2, "dep_depth": 0, "include_bodies": "all"
        }),
    );
    assert!(reverse.ok, "{}", reverse.result);
    let callers = reverse.result["neighbors"].as_array().unwrap();
    assert_eq!(callers.len(), 2);
    assert!(callers.iter().all(|caller| caller["caller_hop"] == 1));
    assert!(callers.iter().all(|caller| caller["body"].is_string()));
    assert_eq!(
        reads,
        BTreeSet::from(["sym_1".into(), "sym_2".into(), "sym_dep".into()])
    );
}

#[test]
fn neighborhood_reads_the_transaction_overlay_and_validates_depth() {
    let (mut server, mut store) = seeded();
    let tx = call(&mut server, &mut store, "s", "begin_tx", json!({})).result["tx_id"]
        .as_u64()
        .unwrap();
    let edit = call(
        &mut server,
        &mut store,
        "s",
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": "sym_dep", "body": "fn dep() { staged(); }" }),
    );
    assert!(edit.ok, "{}", edit.result);
    let args = json!({ "tx_id": tx, "symbol_ids": ["sym_1"], "include_bodies": "all" });
    let read = call(
        &mut server,
        &mut store,
        "s",
        "read_neighborhood",
        args.clone(),
    );
    assert!(read.ok, "{}", read.result);
    assert_eq!(read.result["tx_id"], tx);
    assert_eq!(
        read.result["neighbors"][0]["body"],
        "fn dep() { staged(); }"
    );
    let committed = call(
        &mut server,
        &mut store,
        "s",
        "read_neighborhood",
        json!({ "symbol_ids": ["sym_1"], "include_bodies": "all" }),
    );
    assert_eq!(
        committed.result["neighbors"][0]["body"],
        "fn dep() { needle(); }"
    );

    for invalid in [
        json!({ "symbol_ids": ["sym_1"], "dep_depth": 6 }),
        json!({ "symbol_ids": ["sym_1"], "caller_depth": -1 }),
        json!({ "symbol_ids": ["sym_1"], "include_bodies": true }),
        json!({ "symbol_ids": [], "caller_depth": 0 }),
        json!({ "symbol_ids": ["sym_1"], "tx_id": tx, "ref": "main" }),
    ] {
        let response = call(&mut server, &mut store, "s", "read_neighborhood", invalid);
        assert!(!response.ok, "{}", response.result);
    }
}

#[test]
fn neighborhood_walks_both_directions_through_a_cycle() {
    let mut container = Container::new("cycle", "mock", "module", "cycle.mock", false);
    container.members = ["a", "b", "c"].into_iter().map(str::to_owned).collect();
    container.rehash();
    let snapshot = Snapshot::from_maps(
        BTreeMap::from([
            (
                "a".into(),
                sym("a", "cycle", "a", "fn a() { b(); }", 0, &["b"]),
            ),
            (
                "b".into(),
                sym("b", "cycle", "b", "fn b() { c(); }", 1, &["c"]),
            ),
            (
                "c".into(),
                sym("c", "cycle", "c", "fn c() { a(); }", 2, &["a"]),
            ),
        ]),
        BTreeMap::from([("cycle".into(), container)]),
    );
    let (mut store, _) = MemoryStore::init_with_root(snapshot, "main");
    let mut server = SgpServer::new(2, 10);
    let read = call(
        &mut server,
        &mut store,
        "s",
        "read_neighborhood",
        json!({ "symbol_ids": ["a"], "dep_depth": 5, "caller_depth": 5 }),
    );
    assert!(read.ok, "{}", read.result);
    let neighbors = read.result["neighbors"].as_array().unwrap();
    assert_eq!(neighbors.len(), 2);
    assert_eq!(neighbors[0]["symbol_id"], "b");
    assert_eq!(neighbors[0]["dependency_hop"], 1);
    assert_eq!(neighbors[0]["caller_hop"], 2);
    assert_eq!(neighbors[1]["symbol_id"], "c");
    assert_eq!(neighbors[1]["dependency_hop"], 2);
    assert_eq!(neighbors[1]["caller_hop"], 1);
    assert_eq!(read.result["truncated"], false);
}

mod discovery_batch_tests {
    use super::{Value, call, seeded};
    use serde_json::json;

    #[test]
    fn discovery_batches_preserve_order_and_compact_repeated_hits() {
        let (mut server, mut store) = seeded();
        let grep = call(
            &mut server,
            &mut store,
            "s1",
            "grep_graph",
            json!({
                "patterns": ["needle", "dep", "missing", "needle"],
                "path_prefix": "./pkg/a/",
                "max_matches_per_pattern": 1,
                "limit": 2,
            }),
        );
        assert!(grep.ok, "{}", grep.result);
        let groups = grep.result["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 3);
        for (group, pattern) in groups.iter().zip(["needle", "dep"]) {
            assert_eq!(group["pattern"], pattern);
            assert_eq!(group["hits"].as_array().unwrap().len(), 1);
            let hit = &group["hits"][0];
            assert_eq!(hit["symbol_id"], "sym_1");
            assert_eq!(hit["lines"][0]["file_line"], 1);
            assert!(hit.get("container_id").is_none());
            assert!(hit.get("path").is_none());
        }
        assert_eq!(groups[2]["hits"], json!([]));
        assert_eq!(
            grep.result["symbols"],
            json!({ "sym_1": { "name": "one", "path": "pkg/a/mod.mock", "source_line": 1 } })
        );

        let search = call(
            &mut server,
            &mut store,
            "s1",
            "search_symbols",
            json!({
                "queries": ["three", "thre", "one", "two"],
                "path_prefix": "pkg/a/",
                "kind": "function",
                "limit": 2,
            }),
        );
        assert!(search.ok, "{}", search.result);
        let hits = search.result["matches"].as_array().unwrap();
        let ids: Vec<&Value> = hits.iter().map(|hit| &hit["symbol_id"]).collect();
        assert_eq!(ids, vec![&json!("sym_3"), &json!("sym_1")]);
        assert!(hits[0].get("doc").is_none());
        assert!(hits[0].get("container_id").is_none());
    }

    #[test]
    fn container_batches_include_target_errors_and_staged_outlines() {
        let (mut server, mut store) = seeded();
        let paths = call(
            &mut server,
            &mut store,
            "s1",
            "read_container",
            json!({ "paths": ["pkg/b/helper.mock", "missing", "./pkg/a/mod.mock"] }),
        );
        assert!(paths.ok, "{}", paths.result);
        let containers = paths.result["containers"].as_array().unwrap();
        assert_eq!(containers.len(), 3);
        assert_eq!(containers[0]["container_id"], "ctr_b");
        assert_eq!(containers[1]["path"], "missing");
        assert!(containers[1]["error"].is_string());
        assert_eq!(containers[2]["outline"].as_array().unwrap().len(), 3);

        let tx = call(&mut server, &mut store, "s1", "begin_tx", json!({})).result["tx_id"]
            .as_u64()
            .unwrap();
        let staged = call(
            &mut server,
            &mut store,
            "s1",
            "replace_in_symbol",
            json!({ "tx_id": tx, "symbol_id": "sym_1", "old": "needle()", "new": "updated()" }),
        );
        assert!(staged.ok, "{}", staged.result);
        let ids = call(
            &mut server,
            &mut store,
            "s1",
            "read_container",
            json!({ "tx_id": tx, "container_ids": ["ctr_a", "ctr_b"] }),
        );
        assert!(ids.ok, "{}", ids.result);
        assert_eq!(ids.result["tx_id"], tx);
        assert_eq!(
            ids.result["containers"][0]["staged_symbols"],
            json!(["sym_1"])
        );
        assert_eq!(ids.result["containers"][1]["staged"], false);
    }

    #[test]
    fn discovery_batches_reject_invalid_targets() {
        let (mut server, mut store) = seeded();
        for (tool, args) in [
            (
                "grep_graph",
                json!({ "pattern": "needle", "patterns": ["dep"] }),
            ),
            ("grep_graph", json!({ "patterns": [] })),
            ("grep_graph", json!({ "patterns": [false] })),
            (
                "search_symbols",
                json!({ "query": "one", "queries": ["two"] }),
            ),
            ("search_symbols", json!({ "queries": [""] })),
            (
                "read_container",
                json!({ "paths": ["pkg"], "container_ids": ["ctr_a"] }),
            ),
            (
                "read_container",
                json!({ "container_id": "ctr_a", "paths": ["pkg"] }),
            ),
        ] {
            let response = call(&mut server, &mut store, "s1", tool, args);
            assert!(!response.ok, "{tool}: {}", response.result);
        }
    }
}

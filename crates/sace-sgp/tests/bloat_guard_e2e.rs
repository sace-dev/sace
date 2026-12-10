//! End-to-end integration tests for opt-in symbol-graph bloat prevention (issue #311):
//! - `sace.toml` `[policy]` (`enforcement = "warn" | "error"`, `duplicate_helpers`,
//!   `orphan_symbols`, `max_container_lines`, `max_symbol_lines`)
//! - Whole-repo duplicate-helper detection across containers
//! - Call-graph orphan / dead-symbol detection (plus `@sace-calls` & observed runtime edges)
//! - Container & symbol growth ratchets (growing fails/warns, shrinking always passes)
//! - SGP `audit_bloat` op, `commit` advisory & fail-closed gate, `diff_refs --seam-signals`,
//!   and automatic `consolidation` + `bloat_signals` attachment on `slice_pr`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test helpers abort on setup failure by design"
)]

use sace_engine::{
    CompatClass, LanguageAdapter, MemoryStore, ObjectStore, SoundnessMode, SymbolAnalysis,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    RuntimeEdge, Snapshot, SymbolId, SymbolVersion,
};
use sace_sgp::{SgpServer, ToolRequest};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Language-agnostic test adapter that extracts simple `call:<sym_id>` edges from symbol bodies
/// so tests exercise real commit/validation/projection/slicing paths with zero language coupling.
struct BloatTestAdapter;

impl LanguageAdapter for BloatTestAdapter {
    fn language(&self) -> &'static str {
        "generic"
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

    fn classify_compat(&self, _old: &Contract, _new: &Contract) -> CompatClass {
        CompatClass::Compatible
    }

    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        snapshot
            .live_symbols()
            .filter(|(_, sv)| sv.refs.iter().any(|edge| edge.to == *target))
            .map(|(sid, _)| sid.clone())
            .collect()
    }

    fn validate_scoped(
        &self,
        _overlay_snapshot: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let container = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("missing container {container_id}"))?;
        let mut text = String::new();
        for imp in &container.external_imports {
            text.push_str(imp);
            text.push('\n');
        }
        for sid in &container.members {
            if let Some(sv) = snapshot.symbols.get(sid)
                && sv.alive
            {
                text.push_str(&sv.body);
                if !text.ends_with('\n') {
                    text.push('\n');
                }
            }
        }
        let mut files = BTreeMap::new();
        files.insert(container.path_meta.clone(), text);
        Ok(ProjectedContainer {
            files,
            maps: BTreeMap::new(),
        })
    }

    fn analyze_symbol_with_doc(
        &self,
        _snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        let mut refs = symbol.refs.clone();
        for token in symbol.body.split_whitespace() {
            if let Some(target) = token.strip_prefix("call:") {
                let target = target.trim_end_matches([';', ',', ')']);
                if !target.is_empty() {
                    refs.insert(DependencyEdge {
                        to: target.into(),
                        kind: EdgeKind::Calls,
                    });
                }
            }
        }
        if symbol.body.contains("// no-calls") {
            refs.retain(|edge| edge.kind != EdgeKind::Calls);
        }
        Ok(SymbolAnalysis {
            refs,
            contract: Contract::new("generic", &symbol.display_name),
            doc: None,
        })
    }
}

fn make_container(id: &str, language: &str, path: &str, members: &[&str]) -> Container {
    let mut c = Container::new(id, language, "module", path, false);
    c.members = members.iter().map(|s| (*s).to_owned()).collect();
    c.rehash();
    c
}

#[expect(
    clippy::too_many_arguments,
    reason = "concise test fixture helper for constructing SymbolVersion records"
)]
fn make_symbol(
    id: &str,
    container_id: &str,
    language: &str,
    kind: &str,
    display_name: &str,
    visibility: &str,
    body: &str,
    refs: &[(&str, EdgeKind)],
) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: language.into(),
        kind: kind.into(),
        display_name: display_name.into(),
        namespace: "value".into(),
        container_id: container_id.into(),
        parent_id: None,
        visibility: visibility.into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new(language, display_name),
        refs: refs
            .iter()
            .map(|(to, kind)| DependencyEdge {
                to: (*to).into(),
                kind: kind.clone(),
            })
            .collect(),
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

fn sace_toml_entries(toml_body: &str) -> (Container, SymbolVersion) {
    let container = make_container("ctr_sace_toml", "text", "sace.toml", &["sym_sace_toml"]);
    let sym = make_symbol(
        "sym_sace_toml",
        "ctr_sace_toml",
        "text",
        "config",
        "sace.toml",
        "public",
        toml_body,
        &[],
    );
    (container, sym)
}

fn init_store(
    containers: Vec<Container>,
    symbols: Vec<SymbolVersion>,
) -> (MemoryStore, String, SgpServer) {
    let container_map = containers
        .into_iter()
        .map(|c| (c.container_id.clone(), c))
        .collect();
    let symbol_map = symbols
        .into_iter()
        .map(|s| (s.symbol_id.clone(), s))
        .collect();
    let snapshot = Snapshot::from_maps(symbol_map, container_map);
    let (store, root_commit) = MemoryStore::init_with_root(snapshot, "main");
    let server = SgpServer::new(1, 32);
    (store, root_commit, server)
}

fn call_tool(
    server: &mut SgpServer,
    store: &mut dyn ObjectStore,
    session: &str,
    tool: &str,
    params: Value,
) -> (bool, Value) {
    let resp = server.handle(
        store,
        &BloatTestAdapter,
        &ToolRequest {
            session_id: session.into(),
            tool: tool.into(),
            params,
        },
    );
    (resp.ok, resp.result)
}

#[test]
fn duplicate_helper_detection_across_containers_and_sgp_audit() {
    let (cfg_c, cfg_s) = sace_toml_entries(
        r#"
[policy]
enforcement = "warn"
duplicate_helpers = true
orphan_symbols = false
"#,
    );
    let host_c = make_container(
        "ctr_host",
        "generic",
        "crates/sace-host/src/scratch",
        &["sym_scratch_dir"],
    );
    let host_s = make_symbol(
        "sym_scratch_dir",
        "ctr_host",
        "generic",
        "fn",
        "sace_host::ScratchDir",
        "public",
        "fn ScratchDir() { return resolve_temp_path(config, prefix); }",
        &[],
    );
    let util_c = make_container("ctr_util", "generic", "crates/app/src/util", &[]);

    let (memory, root, mut server) = init_store(vec![cfg_c, host_c, util_c], vec![cfg_s, host_s]);
    let snapshot = memory
        .get_snapshot(&memory.get_commit(&root).unwrap().snapshot_id)
        .unwrap();
    let mut store = SqliteStore::open_in_memory(0).unwrap();
    let root_commit = store.ensure_root(snapshot, "main").unwrap();

    let (ok, begin) = call_tool(
        &mut server,
        &mut store,
        "agent-a",
        "begin_tx",
        json!({ "ref": "main", "agent_id": "agent-a" }),
    );
    assert!(ok, "{begin}");
    let tx_id = begin["tx_id"].as_u64().unwrap();

    let (ok, created1) = call_tool(
        &mut server,
        &mut store,
        "agent-a",
        "create_symbol",
        json!({
            "tx_id": tx_id,
            "container_id": "ctr_util",
            "display_name": "scratch_dir",
            "kind": "fn",
            "visibility": "private",
            "body": "fn scratch_dir() { return resolve_temp_path(config, prefix); }"
        }),
    );
    assert!(ok, "{created1}");

    let (ok, created2) = call_tool(
        &mut server,
        &mut store,
        "agent-a",
        "create_symbol",
        json!({
            "tx_id": tx_id,
            "container_id": "ctr_util",
            "display_name": "make_scratch_dir",
            "kind": "fn",
            "visibility": "private",
            "body": "fn make_scratch_dir() { return resolve_temp_path(config, prefix); }"
        }),
    );
    assert!(ok, "{created2}");

    // Pre-commit SGP `audit_bloat` inspects the open tx automatically.
    let (ok, sgp_pre) = call_tool(
        &mut server,
        &mut store,
        "agent-a",
        "sgp",
        json!({
            "tx": { "tx_id": tx_id },
            "steps": [{ "op": "audit_bloat" }]
        }),
    );
    assert!(ok, "{sgp_pre}");
    let pre_audit = &sgp_pre["steps"][0]["result"];
    assert_eq!(pre_audit["enforcement"], "warn");
    assert_eq!(pre_audit["blocked"], false);
    assert_eq!(pre_audit["counts"]["duplicate_helpers"], 2);

    // Under `enforcement = "warn"`, commit succeeds and attaches advisory `bloat_signals`.
    let (ok, committed) = call_tool(
        &mut server,
        &mut store,
        "agent-a",
        "commit",
        json!({ "tx_id": tx_id, "message": "add helpers" }),
    );
    assert!(ok, "{committed}");
    assert_eq!(committed["bloat_signals"]["counts"]["duplicate_helpers"], 2);
    let head_commit = committed["commit_id"].as_str().unwrap().to_owned();
    let head_snapshot = store.get_commit(&head_commit).unwrap().snapshot_id;
    let base_snapshot = store.get_commit(&root_commit).unwrap().snapshot_id;
    let changed = store
        .changed_containers_between(&base_snapshot, &head_snapshot)
        .unwrap();
    assert_eq!(changed, Some(BTreeSet::from(["ctr_util".into()])));

    // The configured policy and matching helper both live outside the changed container.
    let (ok, diff) = call_tool(
        &mut server,
        &mut store,
        "agent-a",
        "diff_refs",
        json!({
            "from": root_commit,
            "to": head_commit,
            "seam_signals": true
        }),
    );
    assert!(ok, "{diff}");
    assert_eq!(diff["needs_consolidation"], true);
    assert_eq!(diff["bloat_signals"]["counts"]["duplicate_helpers"], 2);
    assert!(
        diff["bloat_signals"]["signals"][0]["summary"]
            .as_str()
            .unwrap()
            .contains("sace_host::ScratchDir")
    );
}

#[test]
fn orphan_symbol_detection_respects_directives_runtime_edges_and_cleanup() {
    let (cfg_c, cfg_s) = sace_toml_entries(
        r#"
[policy]
enforcement = "warn"
duplicate_helpers = false
orphan_symbols = true
"#,
    );
    let app_c = make_container(
        "ctr_app",
        "generic",
        "src/app",
        &[
            "sym_main",
            "sym_helper_a",
            "sym_legacy_dead",
            "sym_dynamic_cb",
            "sym_traced_cb",
        ],
    );
    let sym_main = make_symbol(
        "sym_main",
        "ctr_app",
        "generic",
        "fn",
        "main",
        "public",
        "// @sace-calls dynamic_cb\nfn main() { call:sym_helper_a; }",
        &[("sym_helper_a", EdgeKind::Calls)],
    );
    let sym_helper_a = make_symbol(
        "sym_helper_a",
        "ctr_app",
        "generic",
        "fn",
        "helper_a",
        "private",
        "fn helper_a() {}",
        &[],
    );
    let sym_legacy_dead = make_symbol(
        "sym_legacy_dead",
        "ctr_app",
        "generic",
        "fn",
        "legacy_dead",
        "private",
        "fn legacy_dead() {}",
        &[],
    );
    let sym_dynamic_cb = make_symbol(
        "sym_dynamic_cb",
        "ctr_app",
        "generic",
        "fn",
        "dynamic_cb",
        "private",
        "fn dynamic_cb() {}",
        &[],
    );
    let sym_traced_cb = make_symbol(
        "sym_traced_cb",
        "ctr_app",
        "generic",
        "fn",
        "traced_cb",
        "private",
        "fn traced_cb() {}",
        &[],
    );

    let (mut store, root_commit, mut server) = init_store(
        vec![cfg_c, app_c],
        vec![
            cfg_s,
            sym_main,
            sym_helper_a,
            sym_legacy_dead,
            sym_dynamic_cb,
            sym_traced_cb,
        ],
    );
    store
        .record_runtime_edges(&[RuntimeEdge {
            from: "sym_main".into(),
            to: "sym_traced_cb".into(),
            observed_by: "test".into(),
            commit_id: root_commit.clone(),
        }])
        .unwrap();

    let (ok, begin) = call_tool(
        &mut server,
        &mut store,
        "agent-b",
        "begin_tx",
        json!({ "ref": "main", "agent_id": "agent-b" }),
    );
    assert!(ok, "{begin}");
    let tx_id = begin["tx_id"].as_u64().unwrap();

    let (ok, _) = call_tool(
        &mut server,
        &mut store,
        "agent-b",
        "write_symbol",
        json!({
            "tx_id": tx_id,
            "symbol_id": "sym_main",
            "body": "// @sace-calls dynamic_cb\n// no-calls\nfn main() {}"
        }),
    );
    assert!(ok);
    let (ok, new_dead_resp) = call_tool(
        &mut server,
        &mut store,
        "agent-b",
        "create_symbol",
        json!({
            "tx_id": tx_id,
            "container_id": "ctr_app",
            "display_name": "newly_unused_helper",
            "kind": "fn",
            "visibility": "private",
            "body": "fn newly_unused_helper() {}"
        }),
    );
    assert!(ok, "{new_dead_resp}");
    let new_dead_id = new_dead_resp["symbol_id"].as_str().unwrap().to_owned();

    let (ok, pub_resp) = call_tool(
        &mut server,
        &mut store,
        "agent-b",
        "create_symbol",
        json!({
            "tx_id": tx_id,
            "container_id": "ctr_app",
            "display_name": "exported_entry",
            "kind": "fn",
            "visibility": "public",
            "body": "pub fn exported_entry() {}"
        }),
    );
    assert!(ok, "{pub_resp}");
    let pub_id = pub_resp["symbol_id"].as_str().unwrap().to_owned();

    let (ok, committed) = call_tool(
        &mut server,
        &mut store,
        "agent-b",
        "commit",
        json!({ "tx_id": tx_id, "message": "refactor main" }),
    );
    assert!(ok, "{committed}");
    let refactor_commit = committed["commit_id"].as_str().unwrap().to_owned();

    let (ok, audit) = call_tool(
        &mut server,
        &mut store,
        "agent-b",
        "sgp",
        json!({
            "steps": [{
                "op": "audit_bloat",
                "from": root_commit,
                "to": refactor_commit
            }]
        }),
    );
    assert!(ok, "{audit}");
    let flagged: BTreeSet<String> = audit["steps"][0]["result"]["signals"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["symbol_ids"].as_array().unwrap())
        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
        .collect();
    assert_eq!(
        flagged,
        BTreeSet::from(["sym_helper_a".to_owned(), new_dead_id.clone()])
    );

    let (ok, audit_pub) = call_tool(
        &mut server,
        &mut store,
        "agent-b",
        "audit_bloat",
        json!({
            "from": root_commit,
            "to": refactor_commit,
            "include_exported_orphans": true
        }),
    );
    assert!(ok, "{audit_pub}");
    let flagged_pub: BTreeSet<String> = audit_pub["signals"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|s| s["symbol_ids"].as_array().unwrap())
        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
        .collect();
    assert!(flagged_pub.contains(&pub_id), "{flagged_pub:?}");

    let (ok, begin2) = call_tool(
        &mut server,
        &mut store,
        "agent-b",
        "begin_tx",
        json!({ "ref": "main", "agent_id": "agent-b" }),
    );
    assert!(ok);
    let tx2 = begin2["tx_id"].as_u64().unwrap();
    for sid in ["sym_helper_a", new_dead_id.as_str()] {
        let (ok, resp) = call_tool(
            &mut server,
            &mut store,
            "agent-b",
            "delete_symbol",
            json!({ "tx_id": tx2, "symbol_id": sid }),
        );
        assert!(ok, "{resp}");
    }
    let (ok, cleanup_commit) = call_tool(
        &mut server,
        &mut store,
        "agent-b",
        "commit",
        json!({ "tx_id": tx2, "message": "delete dead helpers" }),
    );
    assert!(ok, "{cleanup_commit}");
    assert!(cleanup_commit.get("bloat_signals").is_none());
}

#[test]
fn growth_ratchet_enforces_error_mode_and_allows_shrinking() {
    let (cfg_c, cfg_s) = sace_toml_entries(
        r#"
[policy]
enforcement = "error"
duplicate_helpers = false
orphan_symbols = false
max_container_lines = 8
max_symbol_lines = 8
"#,
    );
    let big_body = (0..12)
        .map(|i| format!("let v{i} = {i};"))
        .collect::<Vec<_>>()
        .join("\n");
    let bigger_body = (0..15)
        .map(|i| format!("let v{i} = {i};"))
        .collect::<Vec<_>>()
        .join("\n");
    let smaller_body = (0..10)
        .map(|i| format!("let v{i} = {i};"))
        .collect::<Vec<_>>()
        .join("\n");

    let mono_c = make_container("ctr_mono", "generic", "src/monolith", &["sym_big"]);
    let mono_s = make_symbol(
        "sym_big",
        "ctr_mono",
        "generic",
        "fn",
        "process_all",
        "public",
        &big_body,
        &[],
    );

    let (mut store, _root, mut server) = init_store(vec![cfg_c, mono_c], vec![cfg_s, mono_s]);

    let (ok, begin) = call_tool(
        &mut server,
        &mut store,
        "agent-c",
        "begin_tx",
        json!({ "ref": "main", "agent_id": "agent-c" }),
    );
    assert!(ok);
    let tx_id = begin["tx_id"].as_u64().unwrap();

    let (ok, _) = call_tool(
        &mut server,
        &mut store,
        "agent-c",
        "write_symbol",
        json!({
            "tx_id": tx_id,
            "symbol_id": "sym_big",
            "body": bigger_body
        }),
    );
    assert!(ok);

    let (ok, refused) = call_tool(
        &mut server,
        &mut store,
        "agent-c",
        "commit",
        json!({ "tx_id": tx_id, "message": "grow monolith" }),
    );
    assert!(!ok, "expected fail-closed policy denial: {refused}");
    assert_eq!(refused["error_code"], "POLICY_DENIED");
    assert_eq!(refused["tx_alive"], true);
    assert_eq!(refused["policy_violation"]["code"], "max_container_lines");

    let (ok, _) = call_tool(
        &mut server,
        &mut store,
        "agent-c",
        "write_symbol",
        json!({
            "tx_id": tx_id,
            "symbol_id": "sym_big",
            "body": smaller_body
        }),
    );
    assert!(ok);

    let (ok, landed) = call_tool(
        &mut server,
        &mut store,
        "agent-c",
        "commit",
        json!({ "tx_id": tx_id, "message": "shrink monolith" }),
    );
    assert!(ok, "shrinking must pass ratchet: {landed}");
    assert!(landed.get("bloat_signals").is_none());
}

#[test]
fn slice_pr_attaches_seam_signals_and_bloat_signals_automatically() {
    let (cfg_c, cfg_s) = sace_toml_entries(
        r#"
[policy]
enforcement = "warn"
duplicate_helpers = true
orphan_symbols = false
"#,
    );
    let host_c = make_container(
        "ctr_host",
        "generic",
        "crates/sace-host/src/scratch",
        &["sym_scratch_struct"],
    );
    let host_s = make_symbol(
        "sym_scratch_struct",
        "ctr_host",
        "generic",
        "fn",
        "ScratchDir",
        "public",
        "fn ScratchDir() { return resolve_temp_path(config, prefix); }",
        &[],
    );
    let shared_c = make_container(
        "ctr_shared",
        "generic",
        "src/shared",
        &["sym_alpha", "sym_beta"],
    );
    let sym_alpha = make_symbol(
        "sym_alpha",
        "ctr_shared",
        "generic",
        "fn",
        "alpha",
        "public",
        "pub fn alpha() { 1 }",
        &[],
    );
    let sym_beta = make_symbol(
        "sym_beta",
        "ctr_shared",
        "generic",
        "fn",
        "beta",
        "public",
        "pub fn beta() { 2 }",
        &[],
    );

    let (mut store, base_commit, mut server) = init_store(
        vec![cfg_c, host_c, shared_c],
        vec![cfg_s, host_s, sym_alpha, sym_beta],
    );

    let (ok, b1) = call_tool(
        &mut server,
        &mut store,
        "agent-1",
        "begin_tx",
        json!({ "ref": "main", "agent_id": "agent-1" }),
    );
    assert!(ok);
    let tx1 = b1["tx_id"].as_u64().unwrap();
    assert!(
        call_tool(
            &mut server,
            &mut store,
            "agent-1",
            "write_symbol",
            json!({ "tx_id": tx1, "symbol_id": "sym_alpha", "body": "pub fn alpha() { 10 }" })
        )
        .0
    );
    let (ok, c1) = call_tool(
        &mut server,
        &mut store,
        "agent-1",
        "commit",
        json!({ "tx_id": tx1, "message": "agent 1 change" }),
    );
    assert!(ok, "{c1}");

    let (ok, b2) = call_tool(
        &mut server,
        &mut store,
        "agent-2",
        "begin_tx",
        json!({ "ref": "main", "agent_id": "agent-2" }),
    );
    assert!(ok);
    let tx2 = b2["tx_id"].as_u64().unwrap();
    assert!(
        call_tool(
            &mut server,
            &mut store,
            "agent-2",
            "write_symbol",
            json!({ "tx_id": tx2, "symbol_id": "sym_beta", "body": "pub fn beta() { 20 }" })
        )
        .0
    );
    assert!(
        call_tool(
            &mut server,
            &mut store,
            "agent-2",
            "create_symbol",
            json!({
                "tx_id": tx2,
                "container_id": "ctr_shared",
                "display_name": "scratch_dir",
                "kind": "fn",
                "visibility": "private",
                "body": "fn scratch_dir() { return resolve_temp_path(config, prefix); }"
            })
        )
        .0
    );
    let (ok, c2) = call_tool(
        &mut server,
        &mut store,
        "agent-2",
        "commit",
        json!({ "tx_id": tx2, "message": "agent 2 change" }),
    );
    assert!(ok, "{c2}");
    let target_commit = c2["commit_id"].as_str().unwrap().to_owned();

    let (ok, sliced) = call_tool(
        &mut server,
        &mut store,
        "coordinator",
        "slice_pr",
        json!({
            "base_commit": base_commit,
            "target_commit": target_commit
        }),
    );
    assert!(ok, "{sliced}");
    assert_eq!(sliced["consolidation"]["needs_consolidation"], true);
    let seam_kinds: BTreeSet<&str> = sliced["consolidation"]["seam_signals"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s["kind"].as_str())
        .collect();
    assert!(
        seam_kinds.contains("multi_agent_container"),
        "{seam_kinds:?}"
    );
    assert_eq!(sliced["bloat_signals"]["counts"]["duplicate_helpers"], 1);
}

#[test]
fn opt_in_default_emits_no_unsolicited_bloat_signals_without_policy() {
    let host_c = make_container(
        "ctr_host",
        "generic",
        "crates/sace-host/src/scratch",
        &["sym_scratch_struct"],
    );
    let host_s = make_symbol(
        "sym_scratch_struct",
        "ctr_host",
        "generic",
        "fn",
        "ScratchDir",
        "public",
        "fn ScratchDir() { return resolve_temp_path(config, prefix); }",
        &[],
    );
    let util_c = make_container("ctr_util", "generic", "src/util", &[]);

    let (mut store, root_commit, mut server) = init_store(vec![host_c, util_c], vec![host_s]);

    let (ok, begin) = call_tool(
        &mut server,
        &mut store,
        "agent-opt",
        "begin_tx",
        json!({ "ref": "main", "agent_id": "agent-opt" }),
    );
    assert!(ok);
    let tx_id = begin["tx_id"].as_u64().unwrap();
    assert!(
        call_tool(
            &mut server,
            &mut store,
            "agent-opt",
            "create_symbol",
            json!({
                "tx_id": tx_id,
                "container_id": "ctr_util",
                "display_name": "scratch_dir",
                "kind": "fn",
                "visibility": "private",
                "body": "fn scratch_dir() { return resolve_temp_path(config, prefix); }"
            })
        )
        .0
    );
    let (ok, committed) = call_tool(
        &mut server,
        &mut store,
        "agent-opt",
        "commit",
        json!({ "tx_id": tx_id, "message": "opt-in default" }),
    );
    assert!(ok, "{committed}");
    assert!(committed.get("bloat_signals").is_none());
    let head = committed["commit_id"].as_str().unwrap().to_owned();

    let (ok, diff_default) = call_tool(
        &mut server,
        &mut store,
        "agent-opt",
        "diff_refs",
        json!({ "from": root_commit, "to": head, "seam_signals": true }),
    );
    assert!(ok, "{diff_default}");
    assert!(diff_default.get("bloat_signals").is_none());

    let (ok, diff_explicit) = call_tool(
        &mut server,
        &mut store,
        "agent-opt",
        "diff_refs",
        json!({ "from": root_commit, "to": head, "bloat_signals": true }),
    );
    assert!(ok, "{diff_explicit}");
    assert_eq!(
        diff_explicit["bloat_signals"]["counts"]["duplicate_helpers"],
        1
    );
    assert_eq!(
        diff_explicit["bloat_signals"]["counts"]["orphan_symbols"],
        1
    );
}

#[test]
fn error_mode_blocks_micro_spillover_and_allows_balanced_split() {
    let (cfg_c, cfg_s) = sace_toml_entries(
        r#"
[policy]
enforcement = "error"
duplicate_helpers = false
orphan_symbols = false
max_container_lines = 20
min_spillover_lines = 8
"#,
    );
    let lines = |n: usize| {
        (0..n)
            .map(|i| format!("let v{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let big_c = make_container("ctr_big", "generic", "src/gen/big.rs", &["sym_big"]);
    let big_s = make_symbol(
        "sym_big",
        "ctr_big",
        "generic",
        "fn",
        "big_fn",
        "public",
        &lines(18),
        &[],
    );

    let (mut store, _root, mut server) = init_store(vec![cfg_c, big_c], vec![cfg_s, big_s]);

    let (ok, begin) = call_tool(
        &mut server,
        &mut store,
        "agent-spill",
        "begin_tx",
        json!({ "ref": "main", "agent_id": "agent-spill" }),
    );
    assert!(ok);
    let tx_id = begin["tx_id"].as_u64().unwrap();

    assert!(
        call_tool(
            &mut server,
            &mut store,
            "agent-spill",
            "create_container",
            json!({
                "tx_id": tx_id,
                "container_id": "ctr_spill",
                "language": "generic",
                "path": "src/gen/spill.rs"
            })
        )
        .0
    );
    assert!(
        call_tool(
            &mut server,
            &mut store,
            "agent-spill",
            "create_symbol",
            json!({
                "tx_id": tx_id,
                "container_id": "ctr_spill",
                "display_name": "tiny_helper",
                "kind": "fn",
                "visibility": "public",
                "body": lines(3)
            })
        )
        .0
    );

    let (ok, refused) = call_tool(
        &mut server,
        &mut store,
        "agent-spill",
        "commit",
        json!({ "tx_id": tx_id, "message": "tiny spillover" }),
    );
    assert!(!ok, "expected micro-spillover denial: {refused}");
    assert_eq!(refused["error_code"], "POLICY_DENIED");
    assert_eq!(refused["policy_violation"]["code"], "min_spillover_lines");

    // Re-balance the split: shrink big.rs to 10 lines and give spill.rs 9 lines.
    assert!(
        call_tool(
            &mut server,
            &mut store,
            "agent-spill",
            "write_symbol",
            json!({
                "tx_id": tx_id,
                "symbol_id": "sym_big",
                "body": lines(10)
            })
        )
        .0
    );
    let (ok, created) = call_tool(
        &mut server,
        &mut store,
        "agent-spill",
        "create_symbol",
        json!({
            "tx_id": tx_id,
            "container_id": "ctr_spill",
            "display_name": "balanced_half",
            "kind": "fn",
            "visibility": "public",
            "body": lines(9)
        }),
    );
    assert!(ok, "{created}");

    let (ok, landed) = call_tool(
        &mut server,
        &mut store,
        "agent-spill",
        "commit",
        json!({ "tx_id": tx_id, "message": "balanced split" }),
    );
    assert!(ok, "expected balanced split to commit: {landed}");
}

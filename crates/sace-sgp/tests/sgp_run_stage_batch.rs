//! `sgp run` pipelines accept a `stage_batch` step: several container / symbol writes staged in
//! ONE round-trip, with `target` / `path::Name` / `@sN` selectors resolved inside every op.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test helpers abort on setup failure by design"
)]

use sace_adapter_rs::RustAdapter;
use sace_engine::{LanguageAdapter, MemoryStore, ObjectStore};
use sace_model::Commit;
use sace_sgp::{SgpServer, ToolRequest, ToolResponse};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

fn seed_batch_store(files: &[(&str, &str)]) -> (SgpServer, MemoryStore, RustAdapter) {
    let adapter = RustAdapter::default();
    let mut store = MemoryStore::new();
    let mut containers = BTreeMap::new();
    let mut symbols = BTreeMap::new();
    for (path, content) in files {
        let partial = adapter
            .parse_in_memory(path, content)
            .expect("parse_in_memory");
        containers.extend(partial.containers);
        symbols.extend(partial.symbols);
    }
    let mut snap = sace_model::Snapshot {
        snapshot_id: String::new(),
        containers,
        symbols,
    };
    snap.compute_id();
    let snap_id = store.put_snapshot(snap).expect("put_snapshot");
    let commit = Commit::new(vec![], snap_id, "seed", 0, BTreeSet::new());
    store.put_commit(commit.clone()).expect("put_commit");
    store
        .cas_ref("main", None, commit.commit_id)
        .expect("cas_ref");
    (SgpServer::new(4, 16), store, adapter)
}

fn run_pipeline(
    server: &mut SgpServer,
    store: &mut MemoryStore,
    adapter: &RustAdapter,
    steps: &Value,
) -> ToolResponse {
    server.handle(
        store,
        adapter,
        &ToolRequest {
            session_id: "sgp-run-stage-batch".into(),
            tool: "sgp".into(),
            params: json!({ "steps": steps }),
        },
    )
}

const LIB: &str = "pub fn alpha() -> i32 {\n    1\n}\n\npub fn beta() -> i32 {\n    2\n}\n";

#[test]
fn sgp_run_stages_a_batch_with_resolved_selectors_in_one_step() {
    let (mut server, mut store, adapter) = seed_batch_store(&[("src/lib.rs", LIB)]);

    let reply = run_pipeline(
        &mut server,
        &mut store,
        &adapter,
        &json!([
            { "id": "beta", "op": "read", "target": "src/lib.rs::beta" },
            { "op": "stage_batch", "ops": [
                { "op": "write_symbol", "target": "src/lib.rs::alpha",
                  "body": "pub fn alpha() -> i32 {\n    10\n}" },
                { "op": "replace_in_symbol", "symbol_id": "src/lib.rs::beta",
                  "old": "    2\n", "new": "    20\n" },
                { "op": "create_symbol", "path": "src/lib.rs",
                  "body": "pub fn gamma() -> i32 {\n    alpha() + beta()\n}" }
            ] },
            { "op": "grep", "pattern": "10|20|gamma" }
        ]),
    );
    assert!(reply.ok, "{}", reply.result);
    let batch = &reply.result["steps"][1]["result"];
    let receipts = batch["results"].as_array().expect("per-op receipts");
    assert_eq!(receipts.len(), 3, "{batch}");
    assert!(
        receipts
            .iter()
            .all(|receipt| receipt["result"]["staged"] == true),
        "{batch}"
    );
    let staged_names: BTreeSet<&str> = reply.result["steps"][2]["result"]["hits"]
        .as_array()
        .expect("hits")
        .iter()
        .filter_map(|hit| hit["name"].as_str())
        .collect();
    assert_eq!(
        staged_names,
        BTreeSet::from(["alpha", "beta", "gamma"]),
        "{}",
        reply.result
    );
    assert!(reply.result["tx_id"].as_u64().is_some(), "{}", reply.result);
}

#[test]
fn sgp_run_stage_batch_rejects_bad_ops_before_staging_anything() {
    let (mut server, mut store, adapter) = seed_batch_store(&[("src/lib.rs", LIB)]);

    let unsupported = run_pipeline(
        &mut server,
        &mut store,
        &adapter,
        &json!([{ "op": "stage_batch", "ops": [
            { "op": "write_symbol", "target": "src/lib.rs::alpha",
              "body": "pub fn alpha() -> i32 {\n    3\n}" },
            { "op": "write_file", "path": "src/other.rs", "content": "" }
        ] }]),
    );
    assert!(!unsupported.ok, "{}", unsupported.result);
    let reason = unsupported.result["error"]["reason"]
        .as_str()
        .unwrap_or_default();
    assert!(
        reason.contains("stage_batch") && reason.contains("ops"),
        "{reason}"
    );

    let missing = run_pipeline(
        &mut server,
        &mut store,
        &adapter,
        &json!([{ "op": "stage_batch", "ops": [
            { "op": "write_symbol", "target": "src/lib.rs::missing_fn", "body": "pub fn missing_fn() {}" }
        ] }]),
    );
    assert!(!missing.ok, "{}", missing.result);
    assert_eq!(
        missing.result["error"]["op"], "stage_batch",
        "{}",
        missing.result
    );

    let scoped = run_pipeline(
        &mut server,
        &mut store,
        &adapter,
        &json!([{ "op": "stage_batch", "ops": [
            { "op": "delete_symbol", "target": "src/lib.rs::beta", "tx_id": 99 }
        ] }]),
    );
    assert!(!scoped.ok, "{}", scoped.result);
    assert_eq!(
        scoped.result["error"]["code"], "invalid_arguments",
        "{}",
        scoped.result
    );
}

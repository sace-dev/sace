//! `grep_graph` / `sgp grep` search container headers (`use` / import / attribute lines kept in
//! `Container::external_imports`) as well as symbol bodies: `sgp grep "crate::jit"` must find
//! `use crate::jit::...;` at the top of a file.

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

fn seed_header_store(files: &[(&str, &str)]) -> (SgpServer, MemoryStore, RustAdapter) {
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

fn grep_call(
    server: &mut SgpServer,
    store: &mut MemoryStore,
    adapter: &RustAdapter,
    tool: &str,
    params: Value,
) -> ToolResponse {
    server.handle(
        store,
        adapter,
        &ToolRequest {
            session_id: "grep-headers".into(),
            tool: tool.into(),
            params,
        },
    )
}

fn header_fixture() -> (SgpServer, MemoryStore, RustAdapter) {
    seed_header_store(&[
        ("src/lib.rs", "pub mod jit;\npub mod user;\n"),
        ("src/jit.rs", "pub fn compile() -> i32 {\n    1\n}\n"),
        (
            "src/user.rs",
            "use crate::jit::compile;\n\npub fn run() -> i32 {\n    crate::jit::compile() + compile()\n}\n",
        ),
    ])
}

#[test]
fn grep_finds_use_lines_in_container_headers_and_symbol_bodies() {
    let (mut server, mut store, adapter) = header_fixture();

    let found = grep_call(
        &mut server,
        &mut store,
        &adapter,
        "grep_graph",
        json!({ "pattern": "crate::jit" }),
    );
    assert!(found.ok, "{}", found.result);
    let hits = found.result["hits"].as_array().expect("hits");
    assert_eq!(hits.len(), 2, "{hits:?}");
    let body = hits
        .iter()
        .find(|hit| hit["name"] == "run")
        .expect("symbol body hit");
    assert!(body["symbol_id"].is_string(), "{body}");
    let header = hits
        .iter()
        .find(|hit| hit["header"] == true)
        .expect("header hit");
    assert_eq!(header["name"], "<header>");
    assert_eq!(header["path"], "src/user.rs");
    assert!(header.get("symbol_id").is_none(), "{header}");
    assert_eq!(header["lines"][0]["text"], "use crate::jit::compile;");
    assert_eq!(header["lines"][0]["file_line"], 1);
    assert_eq!(header["source_line"], 1);

    let scoped = grep_call(
        &mut server,
        &mut store,
        &adapter,
        "grep_graph",
        json!({ "pattern": "crate::jit", "path_prefix": "src/jit" }),
    );
    assert!(scoped.ok, "{}", scoped.result);
    assert_eq!(scoped.result["hits"], json!([]));

    let batch = grep_call(
        &mut server,
        &mut store,
        &adapter,
        "grep_graph",
        json!({ "patterns": ["use crate::jit"] }),
    );
    assert!(batch.ok, "{}", batch.result);
    let group = &batch.result["groups"][0]["hits"];
    assert_eq!(group.as_array().map(Vec::len), Some(1), "{group}");
    assert_eq!(group[0]["header"], true);
    assert_eq!(group[0]["path"], "src/user.rs");
}

#[test]
fn sgp_grep_counts_header_hits_and_overlays_staged_imports() {
    let (mut server, mut store, adapter) = header_fixture();

    let piped = grep_call(
        &mut server,
        &mut store,
        &adapter,
        "sgp",
        json!({ "steps": [{ "op": "grep", "pattern": "crate::jit" }] }),
    );
    assert!(piped.ok, "{}", piped.result);
    let result = &piped.result["steps"][0]["result"];
    assert_eq!(result["total"], 2, "{result}");
    assert_eq!(result["returned"], 2, "{result}");
    assert!(
        result["paths"]
            .as_array()
            .expect("paths")
            .contains(&json!("src/user.rs")),
        "{result}"
    );

    let staged = grep_call(
        &mut server,
        &mut store,
        &adapter,
        "sgp",
        json!({ "steps": [
            { "op": "imports", "path": "src/jit.rs", "add": ["use crate::user::run as staged_alias;"] },
            { "op": "grep", "pattern": "staged_alias" }
        ] }),
    );
    assert!(staged.ok, "{}", staged.result);
    let staged_hits = staged.result["steps"][1]["result"]["hits"]
        .as_array()
        .expect("staged hits");
    assert_eq!(staged_hits.len(), 1, "{staged_hits:?}");
    assert_eq!(staged_hits[0]["path"], "src/jit.rs");
    assert_eq!(staged_hits[0]["header"], true);

    let committed = grep_call(
        &mut server,
        &mut store,
        &adapter,
        "grep_graph",
        json!({ "pattern": "staged_alias" }),
    );
    assert!(committed.ok, "{}", committed.result);
    assert_eq!(committed.result["hits"], json!([]));
}

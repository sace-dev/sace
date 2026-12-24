//! Issue #321 regression tests:
//! 1. CRLF vs LF normalization in `edit` (`replace_in_symbol`, `write_symbol`, `sgp edit`).
//! 2. Rust `imports` grouping (`std` / external / `crate`/`super`) in `update_container_imports`.
//! 3. `grep_graph` / `sgp grep` staged `tx_id` overlay, `|`/`(...)` alternation, and loud errors
//!    on unsupported regex metasyntax.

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

fn seed_rust_store(files: &[(&str, &str)]) -> (SgpServer, MemoryStore, RustAdapter) {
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

fn call(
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
            session_id: "issue-321".into(),
            tool: tool.into(),
            params,
        },
    )
}

fn assert_pure_crlf(text: &str) {
    let crlf = text.matches("\r\n").count();
    let lf = text.matches('\n').count();
    assert!(crlf > 0, "expected CRLF line endings: {text:?}");
    assert_eq!(crlf, lf, "found mixed LF/CRLF line endings: {text:?}");
}

/// The white space at the ends of a stored text is the layout of its file, and many tools trim it.
#[test]
fn a_symbol_written_back_trimmed_keeps_the_white_space_at_its_ends() {
    let source = "pub fn alpha() -> i32 {\n    1\n}\n";
    let (mut server, mut store, adapter) = seed_rust_store(&[("src/lib.rs", source)]);
    let sid = store
        .get_snapshot(
            &store
                .get_commit(&store.get_ref("main").unwrap())
                .unwrap()
                .snapshot_id,
        )
        .unwrap()
        .symbols
        .into_keys()
        .next()
        .expect("alpha");
    let tx = call(&mut server, &mut store, &adapter, "begin_tx", json!({}));
    let tx_id = tx.result["tx_id"].as_u64().expect("tx_id");
    let mut write = |body: &str| {
        let params = json!({ "tx_id": tx_id, "symbol_id": sid, "body": body });
        let reply = call(&mut server, &mut store, &adapter, "write_symbol", params);
        assert!(reply.ok, "{}", reply.result);
        let tx = server.commit_engine().active_tx(tx_id).expect("tx");
        tx.writes[&sid].body.clone()
    };
    let indented = "  pub fn alpha() -> i32 {\n      1\n  }  \n";
    assert_eq!(write(indented), indented);
    let changed = indented.replace('1', "2");
    assert_eq!(write(changed.trim()), changed);
    assert_eq!(write(&format!("{}\n", changed.trim())), changed);
    // Indented anew as a whole.
    assert_eq!(write(source), source);
}

#[test]
fn crlf_edits_normalize_lf_payloads_and_preserve_crlf() {
    let source = concat!(
        "use std::fmt;\r\n",
        "\r\n",
        "pub fn alpha() -> i32 {\r\n",
        "    let a = 1;\r\n",
        "    let b = 2;\r\n",
        "    a + b\r\n",
        "}\r\n",
        "\r\n",
        "pub fn single() -> i32 { 1 }\r\n",
    );
    let (mut server, mut store, adapter) = seed_rust_store(&[("src/lib.rs", source)]);

    // 1. `sgp` file-scoped edit with LF `--old`/`--new` matches CRLF symbol and preserves CRLF.
    let sgp_reply = call(
        &mut server,
        &mut store,
        &adapter,
        "sgp",
        json!({
            "steps": [
                {
                    "op": "edit",
                    "path": "src/lib.rs",
                    "old": "let a = 1;\n    let b = 2;",
                    "new": "let a = 10;\n    let b = 20;"
                },
                { "op": "read", "target": "src/lib.rs::alpha" }
            ]
        }),
    );
    assert!(sgp_reply.ok, "{}", sgp_reply.result);
    let tx_id = sgp_reply.result["tx_id"].as_u64().expect("tx_id");
    let alpha_sym = &sgp_reply.result["steps"][1]["result"]["symbols"][0]["symbol"];
    let alpha_id = alpha_sym["symbol_id"]
        .as_str()
        .expect("alpha symbol_id")
        .to_owned();
    let alpha_body = alpha_sym["body"].as_str().expect("alpha body");
    assert!(
        alpha_body.contains("let a = 10;\r\n    let b = 20;"),
        "{alpha_body:?}"
    );
    assert_pure_crlf(alpha_body);

    // 2. Single-line symbol edited to multi-line LF inherits the container's CRLF style.
    let single_id = call(
        &mut server,
        &mut store,
        &adapter,
        "read_container",
        json!({ "path": "src/lib.rs", "tx_id": tx_id }),
    )
    .result["outline"]
        .as_array()
        .expect("outline")
        .iter()
        .find(|entry| entry["name"] == "single")
        .and_then(|entry| entry["symbol_id"].as_str())
        .expect("single id")
        .to_owned();
    let rep = call(
        &mut server,
        &mut store,
        &adapter,
        "replace_in_symbol",
        json!({
            "tx_id": tx_id,
            "symbol_id": single_id,
            "old": "{ 1 }",
            "new": "{\n    42\n}",
        }),
    );
    assert!(rep.ok, "{}", rep.result);
    let single_body = call(
        &mut server,
        &mut store,
        &adapter,
        "read_symbol",
        json!({ "symbol_id": single_id, "tx_id": tx_id }),
    )
    .result["symbol"]["body"]
        .as_str()
        .expect("single body")
        .to_owned();
    assert_eq!(single_body, "pub fn single() -> i32 {\r\n    42\r\n}");

    // 3. Full-body `write_symbol` with LF also preserves CRLF.
    let write = call(
        &mut server,
        &mut store,
        &adapter,
        "write_symbol",
        json!({
            "tx_id": tx_id,
            "symbol_id": alpha_id,
            "body": "pub fn alpha() -> i32 {\n    let sum = 30;\n    sum\n}",
        }),
    );
    assert!(write.ok, "{}", write.result);
    let alpha_after = call(
        &mut server,
        &mut store,
        &adapter,
        "read_symbol",
        json!({ "symbol_id": alpha_id, "tx_id": tx_id }),
    )
    .result["symbol"]["body"]
        .as_str()
        .expect("alpha body after write")
        .to_owned();
    assert_eq!(
        alpha_after,
        "pub fn alpha() -> i32 {\r\n    let sum = 30;\r\n    sum\r\n}"
    );

    // 4. Projected Rust file preserves pure CRLF throughout.
    let overlay = server
        .commit_engine()
        .tx_overlay_closure(&store, tx_id, &BTreeSet::from(["ctr_src_lib".to_owned()]))
        .expect("overlay");
    let projected = adapter
        .project_container(&overlay, &"ctr_src_lib".to_owned())
        .expect("project");
    let text = projected.files.get("src/lib.rs").expect("projected file");
    assert_pure_crlf(text);
}

#[test]
fn rust_imports_insert_std_external_and_local_into_matching_groups() {
    let source = concat!(
        "use std::fmt;\n",
        "\n",
        "use serde::Serialize;\n",
        "\n",
        "use crate::local;\n",
        "\n",
        "pub fn f() {}\n",
    );
    let (mut server, mut store, adapter) = seed_rust_store(&[("src/lib.rs", source)]);
    let reply = call(
        &mut server,
        &mut store,
        &adapter,
        "sgp",
        json!({
            "steps": [
                {
                    "op": "imports",
                    "target": "src/lib.rs",
                    "add": [
                        "use std::collections::BTreeMap;",
                        "use std::io;",
                        "use anyhow::Result;",
                        "use tokio::runtime;",
                        "use crate::alpha;",
                        "use super::zeta;"
                    ]
                }
            ]
        }),
    );
    assert!(reply.ok, "{}", reply.result);
    let tx_id = reply.result["tx_id"].as_u64().expect("tx_id");
    let overlay = server
        .commit_engine()
        .tx_overlay_closure(&store, tx_id, &BTreeSet::from(["ctr_src_lib".to_owned()]))
        .expect("overlay");
    let projected = adapter
        .project_container(&overlay, &"ctr_src_lib".to_owned())
        .expect("project");
    let text = projected.files.get("src/lib.rs").expect("projected file");
    assert_eq!(
        text,
        concat!(
            "use std::collections::BTreeMap;\n",
            "use std::fmt;\n",
            "use std::io;\n",
            "\n",
            "use anyhow::Result;\n",
            "use serde::Serialize;\n",
            "use tokio::runtime;\n",
            "\n",
            "use crate::alpha;\n",
            "use crate::local;\n",
            "use super::zeta;\n",
            "\n",
            "pub fn f() {}\n",
        )
    );
}

#[test]
fn grep_overlays_staged_tx_and_supports_alternation_with_loud_regex_errors() {
    let source = concat!(
        "pub fn alpha() -> &'static str {\n",
        "    let _a = \"committed_only\";\n",
        "    \"foo_branch\"\n",
        "}\n",
        "\n",
        "pub fn beta() -> &'static str {\n",
        "    \"bar_branch\"\n",
        "}\n",
        "\n",
        "pub fn gamma() -> &'static str {\n",
        "    \"to_delete_token\"\n",
        "}\n",
    );
    let (mut server, mut store, adapter) = seed_rust_store(&[("src/lib.rs", source)]);

    // Committed alternation `foo_branch|bar_branch` matches both branches.
    let alt = call(
        &mut server,
        &mut store,
        &adapter,
        "grep_graph",
        json!({ "pattern": "foo_branch|bar_branch" }),
    );
    assert!(alt.ok, "{}", alt.result);
    let names: Vec<&str> = alt.result["hits"]
        .as_array()
        .expect("hits")
        .iter()
        .filter_map(|h| h["name"].as_str())
        .collect();
    assert_eq!(names, vec!["alpha", "beta"]);

    // Open a tx, edit `alpha`, delete `gamma`, and create `delta`.
    let staged = call(
        &mut server,
        &mut store,
        &adapter,
        "sgp",
        json!({
            "steps": [
                {
                    "op": "edit",
                    "target": "src/lib.rs::alpha",
                    "old": "committed_only",
                    "new": "staged_fresh_token"
                },
                {
                    "op": "delete",
                    "target": "src/lib.rs::gamma"
                },
                {
                    "op": "create",
                    "path": "src/lib.rs",
                    "body": "pub fn delta() -> &'static str {\n    \"newly_created_token\"\n}"
                },
                {
                    "op": "grep",
                    "pattern": "(staged_fresh|newly_created)_token"
                },
                {
                    "op": "grep",
                    "pattern": "committed_only|to_delete_token"
                }
            ]
        }),
    );
    assert!(staged.ok, "{}", staged.result);
    let tx_id = staged.result["tx_id"].as_u64().expect("tx_id");

    // Staged `sgp grep` with grouped alternation finds BOTH staged edit and newly created symbol.
    let found_names: Vec<&str> = staged.result["steps"][3]["result"]["hits"]
        .as_array()
        .expect("staged hits")
        .iter()
        .filter_map(|h| h["name"].as_str())
        .collect();
    assert_eq!(found_names, vec!["alpha", "delta"]);

    // Staged `sgp grep` hides overwritten text AND deleted symbols.
    let hidden_hits = staged.result["steps"][4]["result"]["hits"]
        .as_array()
        .expect("hidden hits");
    assert!(hidden_hits.is_empty(), "{hidden_hits:?}");

    // Committed `main` grep (no `tx_id`) still sees the committed state untouched.
    let committed = call(
        &mut server,
        &mut store,
        &adapter,
        "grep_graph",
        json!({ "pattern": "committed_only|to_delete_token" }),
    );
    assert!(committed.ok, "{}", committed.result);
    let committed_names: Vec<&str> = committed.result["hits"]
        .as_array()
        .expect("committed hits")
        .iter()
        .filter_map(|h| h["name"].as_str())
        .collect();
    assert_eq!(committed_names, vec!["alpha", "gamma"]);

    // Passing both `tx_id` and `ref` fails cleanly.
    let conflict = call(
        &mut server,
        &mut store,
        &adapter,
        "grep_graph",
        json!({ "tx_id": tx_id, "ref": "main", "pattern": "foo_branch" }),
    );
    assert!(!conflict.ok, "{}", conflict.result);

    // Unsupported regex metasyntax fails loudly instead of silently returning empty hits.
    for bad in ["foo.*bar", "^pub fn ", "\\d+", "[a-z]", "foo|"] {
        let resp = call(
            &mut server,
            &mut store,
            &adapter,
            "grep_graph",
            json!({ "pattern": bad, "tx_id": tx_id }),
        );
        assert!(!resp.ok, "expected error for `{bad}`: {}", resp.result);
        assert!(
            resp.result["error"]
                .as_str()
                .is_some_and(|e| e.contains("grep_graph:")),
            "{bad}: {}",
            resp.result
        );
    }
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "hostile-input DoS regression test bounds wall-clock parse time"
)]
fn grep_rejects_deeply_nested_hostile_alternation_patterns_without_crashing() {
    use std::time::{Duration, Instant};

    let (mut server, mut store, adapter) = seed_rust_store(&[("src/lib.rs", "pub fn a() {}\n")]);

    let over_depth = format!("{}a|b{}", "(".repeat(33), ")".repeat(33));
    let depth_resp = call(
        &mut server,
        &mut store,
        &adapter,
        "grep_graph",
        json!({ "pattern": over_depth }),
    );
    assert!(!depth_resp.ok, "{}", depth_resp.result);
    assert!(
        depth_resp.result["error"]
            .as_str()
            .is_some_and(|e| e.contains("grep pattern nesting depth exceeds maximum of 32")),
        "{}",
        depth_resp.result
    );

    let hostile = format!("{}a|b{}", "(".repeat(10_000), ")".repeat(10_000));
    let start = Instant::now();
    let sgp_resp = call(
        &mut server,
        &mut store,
        &adapter,
        "sgp",
        json!({
            "steps": [
                { "op": "grep", "pattern": hostile }
            ]
        }),
    );
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "hostile grep took {:?}",
        start.elapsed()
    );
    assert!(!sgp_resp.ok, "{}", sgp_resp.result);
    let err_text = sgp_resp.result.to_string();
    assert!(err_text.contains("grep_graph:"), "{err_text}");
}

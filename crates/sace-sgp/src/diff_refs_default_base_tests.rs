//! `diff_refs` / `audit_bloat` default base when the caller omits `from`: `origin-main` on
//! Git-synced repos, else the target's first parent on SACE-native repos (no `origin-main`).

use super::DEFAULT_BASE_REF;
use crate::{SgpServer, ToolRequest, ToolResponse};
use sace_adapter_text::TextAdapter;
use sace_engine::{MemoryStore, ObjectStore};
use sace_model::{Container, Contract, Snapshot, SymbolVersion};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

fn call(
    server: &mut SgpServer,
    store: &mut MemoryStore,
    tool: &str,
    params: Value,
) -> ToolResponse {
    server.handle(
        store,
        &TextAdapter::new(),
        &ToolRequest {
            session_id: "default-base-test".into(),
            tool: tool.into(),
            params,
        },
    )
}

fn ok(reply: ToolResponse) -> Value {
    assert!(reply.ok, "{}", reply.result);
    reply.result
}

fn document(id: &str, container: &str) -> SymbolVersion {
    let mut symbol = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "text".into(),
        kind: "document".into(),
        display_name: "notes".into(),
        namespace: "value".into(),
        container_id: container.into(),
        parent_id: None,
        visibility: "public".into(),
        body: "first\n".into(),
        doc: String::new(),
        contract: Contract::new("text", "text: document"),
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
    symbol.rehash();
    symbol
}

/// A SACE-native `main` with a root commit plus two commits on top and no `origin-main`.
/// Returns `[root, first, head]`.
fn native_repo() -> (SgpServer, MemoryStore, [String; 3]) {
    let mut container = Container::new("ctr_notes", "text", "file", "notes.txt", false);
    container.members.push("sym_notes".into());
    container.rehash();
    let snapshot = Snapshot::from_maps(
        BTreeMap::from([("sym_notes".into(), document("sym_notes", "ctr_notes"))]),
        BTreeMap::from([("ctr_notes".into(), container)]),
    );
    let (mut store, root) = MemoryStore::init_with_root(snapshot, "main");
    let mut server = SgpServer::new(2, 10);
    let mut land = |body: &str| {
        let reply = ok(call(
            &mut server,
            &mut store,
            "sgp",
            json!({"steps": [
                {"op": "edit", "target": "sym_notes", "body": body},
                {"op": "commit", "message": "edit notes"},
            ]}),
        ));
        reply["steps"][1]["result"]["commit_id"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_default()
    };
    let first = land("second\n");
    let head = land("third\n");
    assert!(!first.is_empty() && !head.is_empty());
    assert!(store.get_ref(DEFAULT_BASE_REF).is_err());
    (server, store, [root, first, head])
}

#[test]
fn origin_main_stays_the_default_base_when_the_repo_tracks_it() {
    let (mut server, mut store, [root, _, head]) = native_repo();
    assert!(store.cas_ref(DEFAULT_BASE_REF, None, root.clone()).is_ok());

    let diff = ok(call(&mut server, &mut store, "diff_refs", json!({})));
    assert_eq!(diff["from"], json!(root), "{diff}");
    assert_eq!(diff["to"], json!(head), "{diff}");

    let audit = ok(call(
        &mut server,
        &mut store,
        "audit_bloat",
        json!({"to": "main", "orphan_symbols": true}),
    ));
    assert_eq!(audit["from"], json!(root), "{audit}");
}

#[test]
fn without_origin_main_diff_defaults_to_the_first_parent_of_to() {
    let (mut server, mut store, [root, first, head]) = native_repo();

    let diff = ok(call(&mut server, &mut store, "diff_refs", json!({})));
    assert_eq!(diff["from"], json!(first), "{diff}");
    assert_eq!(diff["to"], json!(head), "{diff}");
    assert_eq!(diff["symbols"].as_array().map(Vec::len), Some(1), "{diff}");

    let diff = ok(call(
        &mut server,
        &mut store,
        "diff_refs",
        json!({"to": head}),
    ));
    assert_eq!(diff["from"], json!(first), "{diff}");

    let diff = ok(call(
        &mut server,
        &mut store,
        "diff_refs",
        json!({"to": first}),
    ));
    assert_eq!(diff["from"], json!(root), "{diff}");
    assert_eq!(diff["to"], json!(first), "{diff}");

    // A root commit has no parent: it diffs against itself, an empty diff.
    let diff = ok(call(
        &mut server,
        &mut store,
        "diff_refs",
        json!({"to": root}),
    ));
    assert_eq!(diff["from"], json!(root), "{diff}");
    assert_eq!(diff["symbols"], json!([]), "{diff}");

    // The `sgp diff` step outside a transaction routes to `diff_refs` with no `from`.
    let sgp = ok(call(
        &mut server,
        &mut store,
        "sgp",
        json!({"steps": [{"op": "diff"}]}),
    ));
    assert_eq!(sgp["steps"][0]["result"]["from"], json!(first), "{sgp}");
}

#[test]
fn an_explicit_missing_from_ref_still_fails() {
    let (mut server, mut store, _) = native_repo();
    for tool in ["diff_refs", "audit_bloat"] {
        let reply = call(
            &mut server,
            &mut store,
            tool,
            json!({"from": DEFAULT_BASE_REF, "to": "main"}),
        );
        assert!(!reply.ok, "{tool}: {}", reply.result);
        assert!(
            reply
                .result
                .to_string()
                .contains("ref not found: origin-main"),
            "{tool}: {}",
            reply.result
        );
    }
}

#[test]
fn audit_bloat_orphans_without_origin_main_uses_the_first_parent() {
    let (mut server, mut store, [_, first, head]) = native_repo();
    for params in [
        json!({"to": "main", "orphan_symbols": true}),
        json!({"orphan_symbols": true}),
    ] {
        let audit = ok(call(&mut server, &mut store, "audit_bloat", params));
        assert_eq!(audit["from"], json!(first), "{audit}");
        assert_eq!(audit["to"], json!(head), "{audit}");
    }
    let sgp = ok(call(
        &mut server,
        &mut store,
        "sgp",
        json!({"steps": [{"op": "analyze", "mode": "orphans", "to": "main"}]}),
    ));
    assert_eq!(sgp["steps"][0]["result"]["from"], json!(first), "{sgp}");
}

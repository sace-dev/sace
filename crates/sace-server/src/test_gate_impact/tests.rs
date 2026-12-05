use super::*;
use sace_engine::{CommitEngine, MemoryStore};
use sace_model::{Commit, Contract};

fn make_symbol(id: &str, container: &str, name: &str, body: &str, rank: u64) -> SymbolVersion {
    SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "rust".into(),
        kind: "function".into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: container.into(),
        parent_id: None,
        visibility: "public".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("rust", ""),
        refs: BTreeSet::new(),
        order_rank: rank,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 1,
        source_line: None,
    }
}

fn make_container(id: &str, path: &str, language: &str, members: Vec<&str>) -> Container {
    let mut container = Container::new(id, language, "file", path, false);
    container.members = members.into_iter().map(str::to_owned).collect();
    container.rehash();
    container
}

fn capture_on_snapshot(mut snap: Snapshot, touched_container: &str) -> Option<TestedImpact> {
    let mut store = MemoryStore::new();
    snap.snapshot_id = "test-snap".into();
    let snap_id = store.put_snapshot(snap).expect("put snapshot");
    let commit = Commit::new(vec![], snap_id, "test", 0, BTreeSet::new());
    store.put_commit(commit.clone()).expect("put commit");
    store
        .cas_ref("main", None, commit.commit_id)
        .expect("cas ref");
    let mut engine = CommitEngine::new(2);
    let tx_id = engine
        .begin_tx(&mut store, "agent", "main")
        .expect("begin tx");
    let mut tx = engine.active_tx(tx_id).expect("tx").clone();
    tx.order_touched.insert(touched_container.into());
    TestedImpact::capture(&store, &tx)
}

#[test]
fn external_imports_with_std_fs_fail_closed() {
    let mut snap = Snapshot::default();
    let mut c = make_container("ctr_a", "a/src/lib.rs", "rust", vec!["sym_a"]);
    c.external_imports
        .push("use std::fs::read_to_string;".into());
    snap.containers.insert("ctr_a".into(), c);
    snap.symbols.insert(
        "sym_a".into(),
        make_symbol(
            "sym_a",
            "ctr_a",
            "t",
            "fn t() { let _ = read_to_string(\"../b/src/lib.rs\"); }",
            1,
        ),
    );
    assert!(capture_on_snapshot(snap, "ctr_a").is_none());
}

#[test]
fn bracket_include_str_macro_fails_closed() {
    let mut snap = Snapshot::default();
    snap.containers.insert(
        "ctr_a".into(),
        make_container("ctr_a", "a/src/lib.rs", "rust", vec!["sym_a"]),
    );
    snap.symbols.insert(
        "sym_a".into(),
        make_symbol(
            "sym_a",
            "ctr_a",
            "S",
            "const S: &str = include_str![\"../b/src/lib.rs\"];",
            1,
        ),
    );
    assert!(capture_on_snapshot(snap, "ctr_a").is_none());
}

#[test]
fn cargo_patch_and_custom_build_script_fail_closed() {
    let mut snap = Snapshot::default();
    snap.containers.insert(
        "ctr_root".into(),
        make_container("ctr_root", "Cargo.toml", "toml", vec!["sym_root"]),
    );
    snap.symbols.insert(
        "sym_root".into(),
        make_symbol(
            "sym_root",
            "ctr_root",
            "[workspace]",
            "[workspace]\nmembers = [\"a\", \"b\"]\n[patch.crates-io]\nb = { path = \"b\" }",
            1,
        ),
    );
    snap.containers.insert(
        "ctr_a".into(),
        make_container("ctr_a", "a/src/lib.rs", "rust", vec!["sym_a"]),
    );
    snap.symbols.insert(
        "sym_a".into(),
        make_symbol("sym_a", "ctr_a", "f", "pub fn f() {}", 1),
    );
    assert!(capture_on_snapshot(snap, "ctr_a").is_none());

    let mut custom_build = Snapshot::default();
    custom_build.containers.insert(
        "ctr_m".into(),
        make_container("ctr_m", "a/Cargo.toml", "toml", vec!["sym_m"]),
    );
    custom_build.symbols.insert(
        "sym_m".into(),
        make_symbol(
            "sym_m",
            "ctr_m",
            "[package]",
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\nbuild = \"custom_build.rs\"",
            1,
        ),
    );
    custom_build.containers.insert(
        "ctr_a".into(),
        make_container("ctr_a", "a/src/lib.rs", "rust", vec!["sym_a"]),
    );
    custom_build.symbols.insert(
        "sym_a".into(),
        make_symbol("sym_a", "ctr_a", "f", "pub fn f() {}", 1),
    );
    assert!(capture_on_snapshot(custom_build, "ctr_a").is_none());
}

#[test]
fn cargo_manifest_members_are_sorted_by_order_rank_before_parsing() {
    let mut snap = Snapshot::default();
    // Deliberately store members out of order in `container.members`:
    snap.containers.insert(
        "ctr_a_toml".into(),
        make_container(
            "ctr_a_toml",
            "a/Cargo.toml",
            "toml",
            vec!["sym_deps", "sym_pkg"],
        ),
    );
    snap.symbols.insert(
        "sym_pkg".into(),
        make_symbol(
            "sym_pkg",
            "ctr_a_toml",
            "[package]",
            "[package]\nname = \"a\"",
            1,
        ),
    );
    snap.symbols.insert(
        "sym_deps".into(),
        make_symbol(
            "sym_deps",
            "ctr_a_toml",
            "[dependencies]",
            "[dependencies]\nb = { path = \"../b\" }",
            2,
        ),
    );
    snap.containers.insert(
        "ctr_b_toml".into(),
        make_container("ctr_b_toml", "b/Cargo.toml", "toml", vec!["sym_b_pkg"]),
    );
    snap.symbols.insert(
        "sym_b_pkg".into(),
        make_symbol(
            "sym_b_pkg",
            "ctr_b_toml",
            "[package]",
            "[package]\nname = \"b\"",
            1,
        ),
    );
    snap.containers.insert(
        "ctr_a".into(),
        make_container("ctr_a", "a/src/lib.rs", "rust", vec!["sym_a"]),
    );
    snap.symbols.insert(
        "sym_a".into(),
        make_symbol("sym_a", "ctr_a", "f", "pub fn f() {}", 1),
    );
    snap.containers.insert(
        "ctr_b".into(),
        make_container("ctr_b", "b/src/lib.rs", "rust", vec!["sym_b"]),
    );
    snap.symbols.insert(
        "sym_b".into(),
        make_symbol("sym_b", "ctr_b", "g", "pub fn g() {}", 1),
    );
    let impact = capture_on_snapshot(snap, "ctr_a").expect("capture");
    assert!(impact.roots.contains("a"));
    assert!(impact.roots.contains("b"));
}

#[test]
fn js_cross_package_side_effect_and_bare_workspace_imports_fail_closed() {
    let make_js_snap = |import_line: &str| {
        let mut snap = Snapshot::default();
        snap.containers.insert(
            "ctr_pkg_a".into(),
            make_container("ctr_pkg_a", "pkg-a/package.json", "json", vec![]),
        );
        snap.containers.insert(
            "ctr_pkg_b".into(),
            make_container("ctr_pkg_b", "pkg-b/package.json", "json", vec![]),
        );
        snap.containers.insert(
            "ctr_test".into(),
            make_container("ctr_test", "pkg-a/test.mjs", "typescript", vec!["sym_imp"]),
        );
        snap.symbols.insert(
            "sym_imp".into(),
            make_symbol("sym_imp", "ctr_test", "imp", import_line, 1),
        );
        snap.containers.insert(
            "ctr_b".into(),
            make_container("ctr_b", "pkg-b/setup.mjs", "typescript", vec!["sym_b"]),
        );
        snap.symbols.insert(
            "sym_b".into(),
            make_symbol("sym_b", "ctr_b", "setup", "globalThis.FLAG = 1;", 1),
        );
        snap
    };

    // Side-effect import crossing package boundary must fail closed.
    assert!(
        capture_on_snapshot(make_js_snap("import '../pkg-b/setup.mjs';"), "ctr_test").is_none()
    );
    // Bare workspace package import must fail closed.
    assert!(
        capture_on_snapshot(make_js_snap("import { value } from '@org/b';"), "ctr_test").is_none()
    );
    // Re-export crossing package boundary must fail closed.
    assert!(
        capture_on_snapshot(
            make_js_snap("export * from '../pkg-b/setup.mjs';"),
            "ctr_test"
        )
        .is_none()
    );
    // Node fs import must fail closed.
    assert!(capture_on_snapshot(make_js_snap("import fs from 'node:fs';"), "ctr_test").is_none());
    // Safe intra-package relative + node:test/assert imports succeed.
    let safe = make_js_snap(
        "import test from 'node:test';\nimport assert from 'node:assert/strict';\nimport { add } from './math.mjs';",
    );
    let impact = capture_on_snapshot(safe, "ctr_test").expect("safe js capture");
    assert!(impact.roots.contains("pkg-a"));
    assert!(!impact.roots.contains("pkg-b"));
}

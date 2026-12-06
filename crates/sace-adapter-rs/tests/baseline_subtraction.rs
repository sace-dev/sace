//! Multi-crate Rust workspace regression tests for #317:
//! baseline-diagnostic subtraction in commit validation.

#![allow(
    clippy::expect_used,
    reason = "integration-test helpers: a failed setup step IS a test failure"
)]

use sace_adapter_rs::RustAdapter;
use sace_engine::{
    CommitEngine, CommitError, CommitMeta, LanguageAdapter, MemoryStore, ObjectStore,
    PREEXISTING_BASE_DIAGNOSTIC_CODE,
};
use sace_model::{Commit, Snapshot, SymbolVersion};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn write_file(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, text).expect("write fixture file");
}

fn temp_workspace(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sace_rs_317_{name}_{}_{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp workspace");
    dir
}

fn init_store(adapter: &RustAdapter, root: &Path) -> (MemoryStore, Snapshot) {
    let snap = adapter
        .import_repo(&root.to_string_lossy())
        .expect("import workspace");
    let mut store = MemoryStore::default();
    let snap_id = store.put_snapshot(snap.clone()).expect("put snapshot");
    let commit = Commit::new(vec![], snap_id, "init", 1, BTreeSet::new());
    let cid = store.put_commit(commit).expect("put commit");
    store.cas_ref("main", None, cid).expect("cas main");
    (store, snap)
}

fn find_sym(snap: &Snapshot, path: &str, name: &str) -> SymbolVersion {
    snap.live_symbols()
        .find(|(_, sv)| {
            sv.display_name == name
                && snap
                    .containers
                    .get(&sv.container_id)
                    .is_some_and(|c| c.path_meta == path)
        })
        .map(|(_, sv)| sv.clone())
        .expect("find symbol")
}

/// Exact #317 repro:
/// - Workspace has upstream crate `a`, downstream crate `b` (depends on `a`) with a pre-existing
///   compile error in `crates/b/tests/broken.rs`, and clean downstream crate `c` (depends on `a`).
/// - Editing a private fn + adding a test in `a` (which widens Cargo check to `b` and `c` with
///   `--all-targets`) commits cleanly with the pre-existing `b` error returned as a warning.
/// - Breaking `a`'s public signature used by `b` and `c` STILL fails commit!
/// - Introducing an error in `a` itself STILL fails commit!
#[test]
fn preexisting_downstream_test_error_subtracted_while_real_breakage_still_fails() {
    let dir = temp_workspace("downstream_test");
    write_file(
        &dir,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
    );
    write_file(
        &dir,
        "crates/a/Cargo.toml",
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &dir,
        "crates/a/src/lib.rs",
        "pub fn api() -> u32 {\n    helper()\n}\n\nfn helper() -> u32 {\n    1\n}\n\n#[test]\nfn a_unit_test() {\n    assert_eq!(api(), 1);\n}\n",
    );
    write_file(
        &dir,
        "crates/b/Cargo.toml",
        "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\na = { path = \"../a\" }\n",
    );
    write_file(
        &dir,
        "crates/b/src/lib.rs",
        "pub fn use_a() -> u32 {\n    a::api() + 1\n}\n",
    );
    write_file(
        &dir,
        "crates/b/tests/broken.rs",
        "#[test]\nfn preexisting_broken_test() {\n    let x: u32 = \"not_a_number\";\n    let _ = x;\n}\n",
    );
    write_file(
        &dir,
        "crates/c/Cargo.toml",
        "[package]\nname = \"c\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\na = { path = \"../a\" }\n",
    );
    write_file(
        &dir,
        "crates/c/src/lib.rs",
        "pub fn c_uses_a() -> u32 {\n    a::api() + 2\n}\n",
    );

    let scratch = dir.join(".sace-scratch");
    let target = dir.join(".sace-target");
    let adapter = RustAdapter::new(Some(&dir), Some(scratch), Some(target));
    let (mut store, snap) = init_store(&adapter, &dir);
    let mut engine = CommitEngine::new(2);

    // 1. Edit private `helper` signature, `api`, and `a_unit_test` in crate `a`.
    //    Changing `helper`'s signature + touching `#[test]` forces Cargo to validate reverse
    //    dependents `b` and `c` with `--all-targets`, hitting `crates/b/tests/broken.rs`.
    let tx1 = engine
        .begin_tx(&mut store, "agent-1", "main")
        .expect("begin tx1");
    let mut helper = find_sym(&snap, "crates/a/src/lib.rs", "helper");
    helper.body = "fn helper(delta: u32) -> u32 {\n    delta + 1\n}".into();
    let mut api = find_sym(&snap, "crates/a/src/lib.rs", "api");
    api.body = "pub fn api() -> u32 {\n    helper(2)\n}".into();
    let mut unit_test = find_sym(&snap, "crates/a/src/lib.rs", "a_unit_test");
    unit_test.body = "#[test]\nfn a_unit_test() {\n    assert_eq!(api(), 3);\n}".into();

    let stage = engine.begin_deferred(tx1).expect("deferred");
    engine
        .stage_write(&store, &adapter, tx1, helper, BTreeSet::new())
        .expect("stage helper");
    engine
        .stage_write(&store, &adapter, tx1, api, BTreeSet::new())
        .expect("stage api");
    engine
        .stage_write(&store, &adapter, tx1, unit_test, BTreeSet::new())
        .expect("stage unit_test");
    engine
        .finish_deferred(&store, &adapter, stage, false)
        .expect("finish deferred");

    let (_commit1, warnings) = engine
        .commit_with_meta_and_warnings(&mut store, &adapter, tx1, &CommitMeta::default())
        .expect("clean edit in upstream crate A must commit despite pre-existing error in B");
    assert!(
        warnings
            .iter()
            .any(|w| w.code == PREEXISTING_BASE_DIAGNOSTIC_CODE
                && w.container_path == "crates/b/tests/broken.rs"
                && w.message.contains("E0308")),
        "pre-existing base error in crates/b/tests/broken.rs must surface as structured warning: {warnings:?}"
    );

    // 2. Break `a::api`'s public signature used by `b` and `c`: commit MUST still fail!
    let head_cid = store.get_ref("main").expect("head ref");
    let head_snap = store
        .get_snapshot(
            &store
                .get_commit(&head_cid)
                .expect("head commit")
                .snapshot_id,
        )
        .expect("head snap");
    let tx2 = engine
        .begin_tx(&mut store, "agent-2", "main")
        .expect("begin tx2");
    let mut broken_api = find_sym(&head_snap, "crates/a/src/lib.rs", "api");
    broken_api.body = "pub fn api(arg: u32) -> u32 {\n    helper(arg)\n}".into();
    let mut broken_test = find_sym(&head_snap, "crates/a/src/lib.rs", "a_unit_test");
    broken_test.body = "#[test]\nfn a_unit_test() {\n    assert_eq!(api(2), 3);\n}".into();

    let stage2 = engine.begin_deferred(tx2).expect("deferred 2");
    engine
        .stage_write(&store, &adapter, tx2, broken_api, BTreeSet::new())
        .expect("stage broken api");
    engine
        .stage_write(&store, &adapter, tx2, broken_test, BTreeSet::new())
        .expect("stage test");
    engine
        .finish_deferred(&store, &adapter, stage2, false)
        .expect("finish deferred 2");

    let err = engine
        .commit_with_meta_and_warnings(&mut store, &adapter, tx2, &CommitMeta::default())
        .expect_err("breaking public signature of A used by B/C MUST fail commit");
    let CommitError::ValidationFailed(diags) = err else {
        panic!("expected ValidationFailed, got {err:?}");
    };
    assert!(
        diags.iter().any(|d| d.message.contains("E0061")),
        "expected new E0061 error in downstream caller: {diags:?}"
    );
    assert!(
        diags
            .iter()
            .all(|d| !d.message.contains("crates/b/tests/broken.rs")),
        "pre-existing error in crates/b/tests/broken.rs should not pollute blocking errors: {diags:?}"
    );
    engine.abort(&mut store, tx2).expect("abort tx2");

    // 3. Introducing a compile error in crate `a` itself MUST fail commit!
    let tx3 = engine
        .begin_tx(&mut store, "agent-3", "main")
        .expect("begin tx3");
    let mut bad_helper = find_sym(&head_snap, "crates/a/src/lib.rs", "helper");
    bad_helper.body = "fn helper(delta: u32) -> u32 {\n    \"bad\"\n}".into();
    let _ = engine
        .stage_write(&store, &adapter, tx3, bad_helper, BTreeSet::new())
        .expect("stage bad helper");
    let err3 = engine
        .commit_with_meta_and_warnings(&mut store, &adapter, tx3, &CommitMeta::default())
        .expect_err("error in edited crate A must fail commit");
    assert!(
        matches!(err3, CommitError::ValidationFailed(ref d) if d.iter().any(|x| x.message.contains("E0308"))),
        "expected E0308 in crate A: {err3:?}"
    );
    engine.abort(&mut store, tx3).expect("abort tx3");

    let _ = fs::remove_dir_all(&dir);
}

/// Pre-existing error in `crates/b/src/lib.rs` (a lib target, not just a test target) while
/// `crates/c/src/lib.rs` also depends on `a`:
/// - Clean edit in `a` commits cleanly with `b`'s pre-existing lib error as a warning.
/// - Breaking `a::api` still catches the new `E0061` error in `c` (and in `b::use_a`) thanks to
///   `cargo check --keep-going` + baseline subtraction.
#[test]
fn preexisting_downstream_lib_error_preserves_soundness_for_sibling_dependents() {
    let dir = temp_workspace("downstream_lib");
    write_file(
        &dir,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\nresolver = \"2\"\n",
    );
    write_file(
        &dir,
        "crates/a/Cargo.toml",
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &dir,
        "crates/a/src/lib.rs",
        "pub fn api() -> u32 {\n    helper()\n}\n\nfn helper() -> u32 {\n    1\n}\n",
    );
    write_file(
        &dir,
        "crates/b/Cargo.toml",
        "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\na = { path = \"../a\" }\n",
    );
    write_file(
        &dir,
        "crates/b/src/lib.rs",
        "pub fn use_a() -> u32 {\n    a::api() + 1\n}\n\nfn preexisting_broken() -> u32 {\n    \"already_broken\"\n}\n",
    );
    write_file(
        &dir,
        "crates/c/Cargo.toml",
        "[package]\nname = \"c\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\na = { path = \"../a\" }\n",
    );
    write_file(
        &dir,
        "crates/c/src/lib.rs",
        "pub fn c_uses_a() -> u32 {\n    a::api() + 2\n}\n",
    );

    let scratch = dir.join(".sace-scratch");
    let target = dir.join(".sace-target");
    let adapter = RustAdapter::new(Some(&dir), Some(scratch), Some(target));
    let (mut store, snap) = init_store(&adapter, &dir);
    let mut engine = CommitEngine::new(2);

    // 1. Clean edit changing private fn signature in `a` commits with warning for `b::preexisting_broken`.
    let tx1 = engine
        .begin_tx(&mut store, "agent-1", "main")
        .expect("begin tx1");
    let mut helper = find_sym(&snap, "crates/a/src/lib.rs", "helper");
    helper.body = "fn helper(v: u32) -> u32 {\n    v\n}".into();
    let mut api = find_sym(&snap, "crates/a/src/lib.rs", "api");
    api.body = "pub fn api() -> u32 {\n    helper(42)\n}".into();
    let stage1 = engine.begin_deferred(tx1).expect("deferred 1");
    engine
        .stage_write(&store, &adapter, tx1, helper, BTreeSet::new())
        .expect("stage helper");
    engine
        .stage_write(&store, &adapter, tx1, api, BTreeSet::new())
        .expect("stage api");
    engine
        .finish_deferred(&store, &adapter, stage1, false)
        .expect("finish 1");

    let (_c1, warnings) = engine
        .commit_with_meta_and_warnings(&mut store, &adapter, tx1, &CommitMeta::default())
        .expect("clean edit in A should commit despite pre-existing error in B lib");
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0].code, PREEXISTING_BASE_DIAGNOSTIC_CODE);
    assert_eq!(warnings[0].container_path, "crates/b/src/lib.rs");
    assert!(warnings[0].message.contains("E0308"), "{:?}", warnings[0]);

    // 2. Breaking `a::api` must STILL fail and report E0061 in BOTH `b` and `c`!
    let head_cid = store.get_ref("main").expect("head ref");
    let head_snap = store
        .get_snapshot(
            &store
                .get_commit(&head_cid)
                .expect("head commit")
                .snapshot_id,
        )
        .expect("head snap");
    let tx2 = engine
        .begin_tx(&mut store, "agent-2", "main")
        .expect("begin tx2");
    let mut breaking_api = find_sym(&head_snap, "crates/a/src/lib.rs", "api");
    breaking_api.body = "pub fn api(extra: u32) -> u32 {\n    helper(extra)\n}".into();
    let _ = engine
        .stage_write(&store, &adapter, tx2, breaking_api, BTreeSet::new())
        .expect("stage breaking api");
    let err = engine
        .commit_with_meta_and_warnings(&mut store, &adapter, tx2, &CommitMeta::default())
        .expect_err("breaking A must fail commit even when B had a pre-existing lib error");
    let CommitError::ValidationFailed(diags) = err else {
        panic!("expected ValidationFailed, got {err:?}");
    };
    assert!(
        diags
            .iter()
            .any(|d| d.message.contains("crates/b/src/lib.rs") && d.message.contains("E0061")),
        "must catch new breakage in B: {diags:?}"
    );
    assert!(
        diags
            .iter()
            .any(|d| d.message.contains("crates/c/src/lib.rs") && d.message.contains("E0061")),
        "must catch new breakage in sibling crate C: {diags:?}"
    );
    engine.abort(&mut store, tx2).expect("abort tx2");

    let _ = fs::remove_dir_all(&dir);
}

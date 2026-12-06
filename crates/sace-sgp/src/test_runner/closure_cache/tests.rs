use super::{ClosureDigest, ClosureDigestCache, TestRunSpec};
use sace_model::{Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};

fn make_spec(cmd: &str, args: &[&str]) -> TestRunSpec {
    TestRunSpec::new(
        cmd.to_string(),
        args.iter().map(|s| (*s).to_string()).collect(),
        None,
        None,
    )
}

fn make_symbol(
    id: &str,
    container_id: &str,
    body: &str,
    refs: Vec<DependencyEdge>,
) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "rust".into(),
        kind: "function".into(),
        display_name: id.into(),
        namespace: "value".into(),
        container_id: container_id.into(),
        parent_id: None,
        visibility: "pub".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("rust", format!("fn {id}()")),
        refs: refs.into_iter().collect(),
        order_rank: 1,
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

fn add_file(
    syms: &mut BTreeMap<String, SymbolVersion>,
    ctrs: &mut BTreeMap<String, Container>,
    path: &str,
    body: &str,
    refs: Vec<DependencyEdge>,
) {
    let cid = format!("ctr_{path}");
    let sid = format!("sym_{path}");
    let sv = make_symbol(&sid, &cid, body, refs);
    let mut ctr = Container::new(&cid, "rust", "module", path, false);
    ctr.members.push(sid.clone());
    ctr.rehash();
    syms.insert(sid, sv);
    ctrs.insert(cid, ctr);
}

fn workspace_snapshot(b_body: &str) -> Snapshot {
    let mut syms = BTreeMap::new();
    let mut ctrs = BTreeMap::new();
    add_file(
        &mut syms,
        &mut ctrs,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\n",
        vec![],
    );
    add_file(
        &mut syms,
        &mut ctrs,
        "crates/a/Cargo.toml",
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\n[dependencies]\nb = { path = \"../b\" }\n",
        vec![],
    );
    add_file(
        &mut syms,
        &mut ctrs,
        "crates/a/src/lib.rs",
        "pub fn a() { b::b(); }",
        vec![],
    );
    add_file(
        &mut syms,
        &mut ctrs,
        "crates/b/Cargo.toml",
        "[package]\nname = \"b\"\nversion = \"0.1.0\"\n",
        vec![],
    );
    add_file(&mut syms, &mut ctrs, "crates/b/src/lib.rs", b_body, vec![]);
    add_file(
        &mut syms,
        &mut ctrs,
        "tests/test_py.py",
        "def test_ok(): pass",
        vec![DependencyEdge {
            to: "sym_crates/b/src/lib.rs".to_string(),
            kind: EdgeKind::Calls,
        }],
    );
    Snapshot::from_maps(syms, ctrs)
}

fn unique_temp_dir(label: &str) -> std::path::PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "sace_closure_cache_{label}_{}_{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn cached_digest_matches_uncached_bit_for_bit() {
    let snap = workspace_snapshot("pub fn b() -> u32 { 1 }");
    let cache = ClosureDigestCache::new();
    let cases = [
        (make_spec("cargo", &["test", "-p", "a"]), false, false),
        (make_spec("cargo", &["test", "-p", "b"]), false, false),
        (make_spec("pytest", &["tests/test_py.py"]), false, false),
        (make_spec("pytest", &["tests/test_py.py"]), false, true),
        (make_spec("cargo", &["test", "--workspace"]), false, false),
        (make_spec("cargo", &["test", "-p", "a"]), true, false),
    ];
    for (spec, is_batch, has_rt) in cases {
        let uncached =
            ClosureDigest::compute_with_head(&snap, has_rt, None, Some("head1"), &spec, is_batch);
        let first = cache.compute_with_head(&snap, has_rt, None, Some("head1"), &spec, is_batch);
        let second = cache.compute_with_head(&snap, has_rt, None, Some("head1"), &spec, is_batch);
        assert_eq!(first, uncached);
        assert_eq!(second, uncached);
    }
    assert!(cache.stats().hits >= 6);
}

#[test]
fn canonical_cargo_scope_shares_cache_entry_across_test_filters() {
    let snap = workspace_snapshot("pub fn b() -> u32 { 2 }");
    let cache = ClosureDigestCache::new();
    let spec_one = make_spec("cargo", &["test", "-p", "a", "test_alpha"]);
    let spec_two = make_spec(
        "cargo",
        &["test", "-p", "a", "test_beta", "--", "--nocapture"],
    );

    let d1 = cache.compute_with_head(&snap, false, None, Some("head1"), &spec_one, false);
    let d2 = cache.compute_with_head(&snap, false, None, Some("head1"), &spec_two, false);
    assert_eq!(d1, d2);
    let stats = cache.stats();
    assert_eq!(stats.misses, 1);
    assert_eq!(stats.hits, 1);
    assert_eq!(stats.len, 1);
}

#[test]
fn invalidates_on_new_snapshot_id_and_reflects_untracked_disk_root_edits() {
    let dir = unique_temp_dir("disk_roots");
    std::fs::write(
        dir.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.96\"\n",
    )
    .unwrap();
    let snap1 = workspace_snapshot("pub fn b() -> u32 { 1 }");
    let snap2 = workspace_snapshot("pub fn b() -> u32 { 2 }");
    assert_ne!(snap1.snapshot_id, snap2.snapshot_id);

    let cache = ClosureDigestCache::new();
    let spec = make_spec("cargo", &["test", "-p", "a"]);

    let d1 = cache.compute_with_head(&snap1, false, Some(&dir), Some("h1"), &spec, false);
    let d2 = cache.compute_with_head(&snap2, false, Some(&dir), Some("h1"), &spec, false);
    assert_ne!(d1, d2);
    assert_eq!(cache.stats().misses, 2);

    std::fs::write(
        dir.join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.97\"\n",
    )
    .unwrap();
    let d1_after_edit =
        cache.compute_with_head(&snap1, false, Some(&dir), Some("h1"), &spec, false);
    let expected_after_edit =
        ClosureDigest::compute_with_head(&snap1, false, Some(&dir), Some("h1"), &spec, false);
    assert_eq!(d1_after_edit, expected_after_edit);
    assert_ne!(d1_after_edit, d1);
    assert_eq!(cache.stats().hits, 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bounded_capacity_evicts_oldest_entries_fifo() {
    let cache = ClosureDigestCache::with_capacity(2);
    let spec = make_spec("cargo", &["test", "-p", "a"]);
    let s1 = workspace_snapshot("pub fn b() -> u32 { 1 }");
    let s2 = workspace_snapshot("pub fn b() -> u32 { 2 }");
    let s3 = workspace_snapshot("pub fn b() -> u32 { 3 }");

    let _ = cache.compute_with_head(&s1, false, None, None, &spec, false);
    let _ = cache.compute_with_head(&s2, false, None, None, &spec, false);
    assert_eq!(cache.len(), 2);
    assert_eq!(cache.stats().evictions, 0);

    let _ = cache.compute_with_head(&s3, false, None, None, &spec, false);
    assert_eq!(cache.len(), 2);
    assert_eq!(cache.stats().evictions, 1);

    let _ = cache.compute_with_head(&s2, false, None, None, &spec, false);
    let _ = cache.compute_with_head(&s3, false, None, None, &spec, false);
    assert_eq!(cache.stats().hits, 2);
    assert_eq!(cache.stats().misses, 3);

    let _ = cache.compute_with_head(&s1, false, None, None, &spec, false);
    assert_eq!(cache.stats().misses, 4);
    assert_eq!(cache.stats().evictions, 2);
    assert_eq!(cache.len(), 2);
}

#[test]
fn zero_capacity_acts_as_passthrough() {
    let cache = ClosureDigestCache::with_capacity(0);
    let snap = workspace_snapshot("pub fn b() -> u32 { 9 }");
    let spec = make_spec("cargo", &["test", "-p", "a"]);
    let expected = ClosureDigest::compute_with_head(&snap, false, None, None, &spec, false);
    assert_eq!(
        cache.compute_with_head(&snap, false, None, None, &spec, false),
        expected
    );
    assert_eq!(
        cache.compute_with_head(&snap, false, None, None, &spec, false),
        expected
    );
    assert!(cache.is_empty());
    assert_eq!(cache.stats().hits, 0);
    assert_eq!(cache.stats().misses, 2);
}

#[test]
fn refs_mutation_with_same_snapshot_id_invalidates_closure_cache() {
    use sace_model::{DependencyEdge, EdgeKind};

    let snap_resolved = workspace_snapshot("pub fn helper() -> i32 { 1 }\n");
    let mut snap_unresolved = snap_resolved.clone();
    let sym = snap_unresolved
        .symbols
        .get_mut("sym_crates/b/src/lib.rs")
        .expect("b symbol exists");
    sym.refs.insert(DependencyEdge {
        to: "unresolved::dynamic_plugin".into(),
        kind: EdgeKind::Unresolved,
    });
    sym.rehash();
    snap_unresolved.compute_id();
    // Precondition: SymbolVersion::rehash omits refs, so snapshot_id is identical.
    assert_eq!(snap_resolved.snapshot_id, snap_unresolved.snapshot_id);

    let cache = ClosureDigestCache::new();
    let spec = make_spec("pytest", &["crates/b/src/lib.rs"]);

    let d1 = cache.compute(&snap_resolved, false, None, &spec, false);
    assert!(matches!(d1, ClosureDigest::Scoped { .. }));
    assert_eq!(
        d1,
        ClosureDigest::compute(&snap_resolved, false, None, &spec, false)
    );

    let d2 = cache.compute(&snap_unresolved, false, None, &spec, false);
    assert!(
        matches!(d2, ClosureDigest::FullSnapshot { .. }),
        "adding an Unresolved edge with the same snapshot_id must miss and fall back to FullSnapshot: {d2:?}"
    );
    assert_eq!(
        d2,
        ClosureDigest::compute(&snap_unresolved, false, None, &spec, false)
    );
    assert_eq!(cache.stats().misses, 2);
}

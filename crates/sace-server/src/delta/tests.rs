use super::*;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt as _;
use sace_engine::MemoryStore;
use sace_engine::{CompatClass, SoundnessMode};
use sace_model::{
    Commit, CommitId, Container, Contract, DependencyEdge, Diagnostic, EdgeKind,
    ProjectedContainer, RefName, Snapshot, SnapshotId,
};
use std::fmt::Write as _;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt as _;

/// Projects a container as `// <path>`, one `// uses <path>::<name>` line per cross-container
/// reference of its members (like import lines), then its live member bodies in
/// `(order_rank, id)` order, recording every container it is asked to project.
#[derive(Debug, Default)]
struct RecordingAdapter {
    projected: Mutex<Vec<ContainerId>>,
}

impl RecordingAdapter {
    fn projected(&self) -> BTreeSet<ContainerId> {
        self.projected.lock().unwrap().iter().cloned().collect()
    }
}

impl LanguageAdapter for RecordingAdapter {
    #[expect(
        clippy::unnecessary_literal_bound,
        reason = "signature fixed by LanguageAdapter"
    )]
    fn language(&self) -> &str {
        "plain"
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
        CompatClass::Identical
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
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        self.projected.lock().unwrap().push(container_id.clone());
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("no container {container_id}"))?;
        let mut members: Vec<&SymbolVersion> = snapshot
            .symbols
            .values()
            .filter(|sv| sv.alive && &sv.container_id == container_id)
            .collect();
        members.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
        let mut text = format!("// {}\n", ctr.path_meta);
        for sv in &members {
            for edge in &sv.refs {
                let Some(target) = snapshot.symbols.get(&edge.to) else {
                    continue;
                };
                if &target.container_id != container_id {
                    let tpath = snapshot
                        .containers
                        .get(&target.container_id)
                        .map_or("<gone>", |c| c.path_meta.as_str());
                    writeln!(text, "// uses {tpath}::{}", target.display_name).unwrap();
                }
            }
        }
        for sv in members {
            text.push_str(&sv.body);
            text.push('\n');
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::from([(ctr.path_meta.clone(), Vec::new())]),
        })
    }
}

/// `MemoryStore` that answers `changed_containers_between` like `SqliteStore` (a configurable
/// superset), serves real `O(k)` closures, and counts full-snapshot loads.
#[derive(Debug)]
struct ChainStore {
    inner: MemoryStore,
    changed: Option<BTreeSet<ContainerId>>,
    full_loads: AtomicUsize,
    closure_seeds: Mutex<Vec<BTreeSet<ContainerId>>>,
}

impl ChainStore {
    fn new(inner: MemoryStore, changed: Option<BTreeSet<ContainerId>>) -> Self {
        Self {
            inner,
            changed,
            full_loads: AtomicUsize::new(0),
            closure_seeds: Mutex::new(Vec::new()),
        }
    }
}

impl ObjectStore for ChainStore {
    fn put_snapshot(&mut self, snapshot: Snapshot) -> Result<SnapshotId, StoreError> {
        self.inner.put_snapshot(snapshot)
    }
    fn get_snapshot(&self, id: &str) -> Result<Snapshot, StoreError> {
        self.full_loads.fetch_add(1, Ordering::SeqCst);
        self.inner.get_snapshot(id)
    }
    fn has_snapshot(&self, id: &str) -> bool {
        self.inner.has_snapshot(id)
    }
    fn put_commit(&mut self, commit: Commit) -> Result<CommitId, StoreError> {
        self.inner.put_commit(commit)
    }
    fn get_commit(&self, id: &str) -> Result<Commit, StoreError> {
        self.inner.get_commit(id)
    }
    fn get_ref(&self, name: &str) -> Result<CommitId, StoreError> {
        self.inner.get_ref(name)
    }
    fn list_refs(&self) -> BTreeMap<RefName, CommitId> {
        self.inner.list_refs()
    }
    fn cas_ref(
        &mut self,
        name: &str,
        expected: Option<&str>,
        new_commit: CommitId,
    ) -> Result<(), StoreError> {
        self.inner.cas_ref(name, expected, new_commit)
    }
    fn ancestors(&self, commit_id: &str) -> Result<BTreeSet<CommitId>, StoreError> {
        self.inner.ancestors(commit_id)
    }
    fn pin_snapshot(&mut self, pin_id: &str, snapshot_id: SnapshotId) -> Result<(), StoreError> {
        self.inner.pin_snapshot(pin_id, snapshot_id)
    }
    fn narrow_pin(&mut self, pin_id: &str, keep_snapshot: SnapshotId) -> Result<(), StoreError> {
        self.inner.narrow_pin(pin_id, keep_snapshot)
    }
    fn unpin(&mut self, pin_id: &str) {
        self.inner.unpin(pin_id);
    }
    fn gc_sweep(&mut self) -> usize {
        self.inner.gc_sweep()
    }
    fn get_symbols_in_snapshot(
        &self,
        snapshot_id: &str,
        symbol_ids: &BTreeSet<SymbolId>,
    ) -> Result<BTreeMap<SymbolId, SymbolVersion>, StoreError> {
        self.inner.get_symbols_in_snapshot(snapshot_id, symbol_ids)
    }
    fn get_containers_in_snapshot(
        &self,
        snapshot_id: &str,
        container_ids: &BTreeSet<ContainerId>,
    ) -> Result<BTreeMap<ContainerId, Container>, StoreError> {
        self.inner
            .get_containers_in_snapshot(snapshot_id, container_ids)
    }
    fn reverse_callers_in_snapshot(
        &self,
        snapshot_id: &str,
        target_id: &str,
    ) -> Result<BTreeSet<SymbolId>, StoreError> {
        self.inner
            .reverse_callers_in_snapshot(snapshot_id, target_id)
    }
    fn changed_containers_between(
        &self,
        _base_snapshot_id: &str,
        _target_snapshot_id: &str,
    ) -> Result<Option<BTreeSet<ContainerId>>, StoreError> {
        Ok(self.changed.clone())
    }
    fn get_closure_snapshot(
        &self,
        snapshot_id: &str,
        seed_containers: &BTreeSet<ContainerId>,
    ) -> Result<Snapshot, StoreError> {
        self.closure_seeds
            .lock()
            .unwrap()
            .push(seed_containers.clone());
        let full = self.inner.get_snapshot(snapshot_id)?;
        let containers = full
            .containers
            .into_iter()
            .filter(|(cid, _)| seed_containers.contains(cid))
            .collect();
        let symbols = full
            .symbols
            .into_iter()
            .filter(|(_, sv)| seed_containers.contains(&sv.container_id))
            .collect();
        Ok(Snapshot::from_maps(symbols, containers))
    }
}

fn sym(id: &str, container: &str, rank: u64, body: &str) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.to_string(),
        alive: true,
        language: "plain".to_string(),
        kind: "function".to_string(),
        display_name: id.to_string(),
        namespace: "value".to_string(),
        container_id: container.to_string(),
        parent_id: None,
        visibility: "pub".to_string(),
        body: body.to_string(),
        doc: String::new(),
        contract: Contract::new("plain", body),
        refs: BTreeSet::new(),
        order_rank: rank,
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

type Fixture<'a> = &'a [(&'a str, &'a str, &'a [(&'a str, &'a str)])];

/// `(container_id, path, [(symbol_id, body)])` → snapshot.
fn snapshot(files: Fixture<'_>) -> Snapshot {
    let mut symbols = BTreeMap::new();
    let mut containers = BTreeMap::new();
    for (cid, path, members) in files {
        let mut ctr = Container::new(*cid, "plain", "file", *path, false);
        for (rank, (sid, body)) in members.iter().enumerate() {
            let rank = u64::try_from(rank).unwrap();
            symbols.insert((*sid).to_string(), sym(sid, cid, rank, body));
            ctr.members.push((*sid).to_string());
        }
        ctr.rehash();
        containers.insert((*cid).to_string(), ctr);
    }
    Snapshot::from_maps(symbols, containers)
}

const BASE: Fixture<'static> = &[
    ("a", "src/a.rs", &[("a1", "fn a() {}")]),
    ("b", "src/b.rs", &[("b1", "fn b() {}")]),
    ("c", "src/c.rs", &[("c1", "fn c() {}")]),
    (
        "d",
        "src/d/mod.rs",
        &[("d1", "fn d1() {}"), ("d2", "fn d2() {}")],
    ),
    ("g", "src/g.rs", &[("g1", "fn g() {}")]),
];

const TARGET: Fixture<'static> = &[
    ("a", "src/a.rs", &[("a1", "fn a() {}")]),
    ("b", "src/b.rs", &[("b1", "fn b() { 2 }")]),
    (
        "d",
        "src/d/mod.rs",
        &[("d1", "fn d1() {}"), ("d2", "fn d2() {}")],
    ),
    ("e", "src/e/new.rs", &[("e1", "fn e() {}")]),
    ("g", "src/g.rs", &[("g1", "fn g() {}")]),
];

fn ids(items: &[&str]) -> BTreeSet<ContainerId> {
    items.iter().map(|s| (*s).to_string()).collect()
}

/// Store holding `BASE` and `TARGET`; returns `(store, base_id, target_id)`.
fn two_snapshot_store(changed: Option<BTreeSet<ContainerId>>) -> (ChainStore, String, String) {
    let mut inner = MemoryStore::new();
    let base = inner.put_snapshot(snapshot(BASE)).unwrap();
    let target = inner.put_snapshot(snapshot(TARGET)).unwrap();
    (ChainStore::new(inner, changed), base, target)
}

fn file(path: &str, content: &str) -> DeltaFile {
    DeltaFile {
        path: path.to_string(),
        sha256: sha256_hex(content.as_bytes()),
        content: content.to_string(),
    }
}

fn expected_snapshot_files() -> (Vec<DeltaFile>, Vec<String>) {
    (
        vec![
            file("src/b.rs", "// src/b.rs\nfn b() { 2 }\n"),
            file("src/e/new.rs", "// src/e/new.rs\nfn e() {}\n"),
        ],
        vec!["src/c.rs".to_string()],
    )
}

#[test]
fn snapshot_delta_is_o_k_and_ships_only_changed_files_with_exact_digests() {
    // `a` is superset noise from the delta chain: it must be re-checked and dropped.
    let (store, base, target) = two_snapshot_store(Some(ids(&["a", "b", "c", "e"])));
    let adapter = RecordingAdapter::default();
    let bundle = compute_snapshot_delta(&store, &adapter, &base, &target).unwrap();

    let (written, deleted) = expected_snapshot_files();
    assert_eq!(bundle.files_written, written);
    assert_eq!(bundle.files_deleted, deleted);
    for f in &bundle.files_written {
        assert_eq!(f.sha256, sha256_hex(f.content.as_bytes()));
    }
    assert_eq!(bundle.base_snapshot_id, base);
    assert_eq!(bundle.target_snapshot_id, target);
    assert_eq!(bundle.etag, bundle.compute_etag());
    // O(k): no full snapshot load, closures seeded ONLY by the chain's candidates, and only
    // the genuinely changed containers projected (never `a`, `d` or `g`).
    assert_eq!(store.full_loads.load(Ordering::SeqCst), 0);
    assert_eq!(
        *store.closure_seeds.lock().unwrap(),
        vec![ids(&["a", "b", "c", "e"]), ids(&["a", "b", "c", "e"])]
    );
    assert_eq!(adapter.projected(), ids(&["b", "c", "e"]));
    // Deterministic: same inputs, same bundle and etag.
    let again = compute_snapshot_delta(&store, &adapter, &base, &target).unwrap();
    assert_eq!(again, bundle);
}

#[test]
fn snapshot_delta_falls_back_to_full_diff_when_the_store_cannot_bound_it() {
    let (store, base, target) = two_snapshot_store(None);
    let adapter = RecordingAdapter::default();
    let bundle = compute_snapshot_delta(&store, &adapter, &base, &target).unwrap();
    let (written, deleted) = expected_snapshot_files();
    assert_eq!(bundle.files_written, written);
    assert_eq!(bundle.files_deleted, deleted);
    assert_eq!(store.full_loads.load(Ordering::SeqCst), 2);
    assert_eq!(adapter.projected(), ids(&["b", "c", "e"]));
}

#[test]
fn identical_and_missing_snapshots() {
    let (store, base, _target) = two_snapshot_store(None);
    let adapter = RecordingAdapter::default();
    let same = compute_snapshot_delta(&store, &adapter, &base, &base).unwrap();
    assert!(same.is_empty());
    assert_eq!(same.etag, same.compute_etag());
    assert_eq!(
        compute_snapshot_delta(&store, &adapter, &base, "nope"),
        Err(DeltaError::SnapshotNotFound("nope".to_string()))
    );
    assert!(adapter.projected().is_empty());
}

#[test]
fn moved_container_deletes_its_old_path_unless_another_container_now_writes_it() {
    let mut inner = MemoryStore::new();
    let base = inner
        .put_snapshot(snapshot(&[
            ("a", "src/a.rs", &[("a1", "fn a() {}")]),
            ("b", "src/b.rs", &[("b1", "fn b() {}")]),
        ]))
        .unwrap();
    // `a` moves to `src/a2.rs` and new container `n` takes over `src/a.rs` (rewritten, NOT
    // deleted); `b` moves to `src/b2.rs` and nothing reuses `src/b.rs` (deleted).
    let target = inner
        .put_snapshot(snapshot(&[
            ("a", "src/a2.rs", &[("a1", "fn a() {}")]),
            ("b", "src/b2.rs", &[("b1", "fn b() {}")]),
            ("n", "src/a.rs", &[("n1", "fn n() {}")]),
        ]))
        .unwrap();
    let store = ChainStore::new(inner, Some(ids(&["a", "b", "n"])));
    let bundle =
        compute_snapshot_delta(&store, &RecordingAdapter::default(), &base, &target).unwrap();
    let written: Vec<&str> = bundle
        .files_written
        .iter()
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(written, vec!["src/a.rs", "src/a2.rs", "src/b2.rs"]);
    assert_eq!(bundle.files_deleted, vec!["src/b.rs".to_string()]);
}

#[test]
fn tx_delta_returns_only_files_the_transaction_touches() {
    let mut inner = MemoryStore::new();
    let base = inner.put_snapshot(snapshot(BASE)).unwrap();
    let store = ChainStore::new(inner, None);
    let adapter = RecordingAdapter::default();

    let base_snap = store.inner.get_snapshot(&base).unwrap();
    let mut writes = BTreeMap::new();
    // Edit `b1`; move `d2` from `d` into `a` (its base container `d` must be re-projected);
    // create `f1` in a new container `f`; delete container `c`.
    writes.insert("b1".to_string(), sym("b1", "b", 0, "fn b() { tx }"));
    let mut moved = base_snap.symbols["d2"].moved("a");
    moved.order_rank = 5;
    moved.rehash();
    writes.insert("d2".to_string(), moved);
    writes.insert("f1".to_string(), sym("f1", "f", 0, "fn f() {}"));
    let container_writes = BTreeMap::from([(
        "f".to_string(),
        Container::new("f", "plain", "file", "src/f.rs", false),
    )]);
    let deleted = ids(&["c"]);
    let ops = ContainerOps {
        writes: &container_writes,
        deleted: &deleted,
    };

    let bundle = compute_tx_delta(&store, &adapter, &base, &writes, ops).unwrap();
    assert_eq!(
        bundle.files_written,
        vec![
            file("src/a.rs", "// src/a.rs\nfn a() {}\nfn d2() {}\n"),
            file("src/b.rs", "// src/b.rs\nfn b() { tx }\n"),
            file("src/d/mod.rs", "// src/d/mod.rs\nfn d1() {}\n"),
            file("src/f.rs", "// src/f.rs\nfn f() {}\n"),
        ]
    );
    assert_eq!(bundle.files_deleted, vec!["src/c.rs".to_string()]);
    assert_eq!(bundle.base_snapshot_id, base);
    assert!(bundle.target_snapshot_id.starts_with("tx-overlay:"));
    assert_eq!(store.full_loads.load(Ordering::SeqCst), 0);
    assert_eq!(
        *store.closure_seeds.lock().unwrap(),
        vec![ids(&["a", "b", "c", "d", "f"])]
    );
    assert!(!adapter.projected().contains("g"));
    // Same staged state → same bundle; empty staged state → empty bundle.
    let ops = ContainerOps {
        writes: &container_writes,
        deleted: &deleted,
    };
    assert_eq!(
        compute_tx_delta(&store, &adapter, &base, &writes, ops).unwrap(),
        bundle
    );
    let empty = compute_tx_delta(
        &store,
        &adapter,
        &base,
        &BTreeMap::new(),
        ContainerOps::none(),
    )
    .unwrap();
    assert!(empty.is_empty());
}

#[test]
fn tx_delta_reprojects_containers_whose_references_the_transaction_changes() {
    // `u1` (in `u`) calls `b1`; `v1` (in `v`) calls `c1`; `z` is unrelated.
    let mut base_snap = snapshot(&[
        ("b", "src/b.rs", &[("b1", "fn b() {}")]),
        ("c", "src/c.rs", &[("c1", "fn c() {}")]),
        ("u", "src/u.rs", &[("u1", "fn u() { b() }")]),
        ("v", "src/v.rs", &[("v1", "fn v() { c() }")]),
        ("z", "src/z.rs", &[("z1", "fn z() {}")]),
    ]);
    for (caller, callee) in [("u1", "b1"), ("v1", "c1")] {
        let mut sv = base_snap.symbols[caller].clone();
        sv.refs.insert(DependencyEdge {
            to: callee.to_string(),
            kind: EdgeKind::Calls,
        });
        sv.rehash();
        base_snap.symbols.insert(caller.to_string(), sv);
    }
    base_snap.compute_id();
    let mut inner = MemoryStore::new();
    let base = inner.put_snapshot(base_snap.clone()).unwrap();
    let store = ChainStore::new(inner, None);
    let adapter = RecordingAdapter::default();

    // Rename `b1` (its own file's text is unchanged, so `src/b.rs` is NOT shipped) and delete
    // container `c`: neither `u` nor `v` is written, yet both files change.
    let writes = BTreeMap::from([("b1".to_string(), base_snap.symbols["b1"].renamed("b_new"))]);
    let deleted = ids(&["c"]);
    let no_writes = BTreeMap::new();
    let ops = ContainerOps {
        writes: &no_writes,
        deleted: &deleted,
    };
    let bundle = compute_tx_delta(&store, &adapter, &base, &writes, ops).unwrap();
    assert_eq!(
        bundle.files_written,
        vec![
            file(
                "src/u.rs",
                "// src/u.rs\n// uses src/b.rs::b_new\nfn u() { b() }\n"
            ),
            file(
                "src/v.rs",
                "// src/v.rs\n// uses <gone>::c1\nfn v() { c() }\n"
            ),
        ]
    );
    assert_eq!(bundle.files_deleted, vec!["src/c.rs".to_string()]);
    assert!(!adapter.projected().contains("z"));
    assert_eq!(store.full_loads.load(Ordering::SeqCst), 0);
    assert_eq!(
        *store.closure_seeds.lock().unwrap(),
        vec![ids(&["b", "c", "u", "v"])]
    );
}

static TEMP_SEQ: AtomicUsize = AtomicUsize::new(0);

/// Fresh directory under the OS temp dir, removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "sace-delta-{tag}-{}-{}",
            std::process::id(),
            TEMP_SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn put(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn read(root: &Path, rel: &str) -> String {
    fs::read_to_string(root.join(rel)).unwrap()
}

#[test]
fn apply_writes_fresh_files_removes_deleted_ones_and_is_idempotent() {
    let dir = TempDir::new("apply");
    put(&dir.0, "src/b.rs", "// old b\n");
    put(&dir.0, "src/c.rs", "// doomed\n");
    put(&dir.0, "src/keep.rs", "// untouched\n");
    let (written, deleted) = expected_snapshot_files();
    let bundle = DeltaBundle::new("base", "target", written, deleted);

    let report = apply_delta_to_dir(&bundle, &dir.0).unwrap();
    assert_eq!(report.etag, bundle.etag);
    assert_eq!(report.files_written, 2);
    assert_eq!(report.files_deleted, 1);
    assert_eq!(report.files_already_absent, 0);
    assert_eq!(
        report.bytes_written,
        u64::try_from(
            bundle
                .files_written
                .iter()
                .map(|f| f.content.len())
                .sum::<usize>()
        )
        .unwrap()
    );
    assert_eq!(read(&dir.0, "src/b.rs"), "// src/b.rs\nfn b() { 2 }\n");
    assert_eq!(read(&dir.0, "src/e/new.rs"), "// src/e/new.rs\nfn e() {}\n");
    assert_eq!(read(&dir.0, "src/keep.rs"), "// untouched\n");
    assert!(!dir.0.join("src/c.rs").exists());
    // No temp files left behind.
    let leftovers: Vec<String> = fs::read_dir(dir.0.join("src"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".sace-delta.tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    let again = apply_delta_to_dir(&bundle, &dir.0).unwrap();
    assert_eq!(again.files_written, 2);
    assert_eq!(again.files_deleted, 0);
    assert_eq!(again.files_already_absent, 1);
    assert_eq!(read(&dir.0, "src/b.rs"), "// src/b.rs\nfn b() { 2 }\n");
}

#[test]
fn apply_breaks_hardlinks_so_base_files_are_never_mutated() {
    let base = TempDir::new("base");
    let vm = TempDir::new("vm");
    put(&base.0, "src/b.rs", "// base b\n");
    fs::create_dir_all(vm.0.join("src")).unwrap();
    fs::hard_link(base.0.join("src/b.rs"), vm.0.join("src/b.rs")).unwrap();
    let bundle = DeltaBundle::new(
        "base",
        "target",
        vec![file("src/b.rs", "// new b\n")],
        vec![],
    );

    apply_delta_to_dir(&bundle, &vm.0).unwrap();
    assert_eq!(read(&vm.0, "src/b.rs"), "// new b\n");
    assert_eq!(read(&base.0, "src/b.rs"), "// base b\n");
}

#[test]
fn apply_rejects_path_traversal_before_touching_disk() {
    let outer = TempDir::new("outer");
    let vm = outer.0.join("vm");
    fs::create_dir_all(&vm).unwrap();
    let cases: Vec<(Vec<DeltaFile>, Vec<String>)> = vec![
        (
            vec![file("src/ok.rs", "ok"), file("../evil.rs", "evil")],
            vec![],
        ),
        (
            vec![file("src/ok.rs", "ok"), file("src/../../evil.rs", "evil")],
            vec![],
        ),
        (
            vec![file("src/ok.rs", "ok"), file("/tmp/evil.rs", "evil")],
            vec![],
        ),
        (
            vec![file("src/ok.rs", "ok"), file("src\\..\\evil.rs", "evil")],
            vec![],
        ),
        (
            vec![file("src/ok.rs", "ok"), file("./evil.rs", "evil")],
            vec![],
        ),
        (vec![file("src/ok.rs", "ok"), file("", "evil")], vec![]),
        (
            vec![file("src/ok.rs", "ok")],
            vec!["../evil.rs".to_string()],
        ),
    ];
    for (written, deleted) in cases {
        let bundle = DeltaBundle::new("b", "t", written, deleted);
        let err = apply_delta_to_dir(&bundle, &vm).unwrap_err();
        assert!(matches!(err, DeltaError::UnsafePath { .. }), "{err:?}");
        assert_eq!(err.status(), StatusCode::BAD_REQUEST);
        assert!(
            !vm.join("src").exists(),
            "nothing may be written before rejection"
        );
        assert!(!outer.0.join("evil.rs").exists());
    }
}

#[test]
fn apply_rejects_tampered_digests_etags_and_duplicates() {
    let vm = TempDir::new("tamper");
    let mut bundle = DeltaBundle::new("b", "t", vec![file("src/a.rs", "real")], vec![]);
    bundle.files_written[0].content = "tampered".to_string();
    assert!(matches!(
        apply_delta_to_dir(&bundle, &vm.0),
        Err(DeltaError::DigestMismatch { .. })
    ));

    let mut bundle = DeltaBundle::new("b", "t", vec![file("src/a.rs", "real")], vec![]);
    bundle.files_deleted.push("src/x.rs".to_string());
    assert!(matches!(
        apply_delta_to_dir(&bundle, &vm.0),
        Err(DeltaError::EtagMismatch { .. })
    ));

    let bundle = DeltaBundle::new(
        "b",
        "t",
        vec![file("src/a.rs", "real")],
        vec!["src/a.rs".to_string()],
    );
    assert_eq!(
        apply_delta_to_dir(&bundle, &vm.0),
        Err(DeltaError::DuplicatePath("src/a.rs".to_string()))
    );
    assert!(!vm.0.join("src").exists());
}

#[cfg(unix)]
#[test]
fn apply_refuses_to_write_through_a_symlinked_directory() {
    let base = TempDir::new("symbase");
    let vm = TempDir::new("symvm");
    put(&base.0, "src/b.rs", "// base b\n");
    sace_host::link_any(&base.0.join("src"), &vm.0.join("src")).unwrap();
    let bundle = DeltaBundle::new("b", "t", vec![file("src/b.rs", "// new b\n")], vec![]);
    assert!(matches!(
        apply_delta_to_dir(&bundle, &vm.0),
        Err(DeltaError::UnsafePath { .. })
    ));
    assert_eq!(read(&base.0, "src/b.rs"), "// base b\n");
}

/// Staged state of one open test transaction.
#[derive(Debug)]
struct StagedTx {
    base: String,
    writes: BTreeMap<SymbolId, SymbolVersion>,
    container_writes: BTreeMap<ContainerId, Container>,
    deleted: BTreeSet<ContainerId>,
}

/// In-memory [`DeltaBackend`] over one repository `demo`.
#[derive(Debug)]
struct TestBackend {
    store: ChainStore,
    adapter: RecordingAdapter,
    txs: BTreeMap<String, StagedTx>,
}

impl DeltaBackend for TestBackend {
    fn snapshot_delta(
        &self,
        _claims: &AgentClaims,
        repo_id: &str,
        base_snapshot_id: &str,
        target_snapshot_id: &str,
    ) -> Result<DeltaBundle, DeltaError> {
        if repo_id != "demo" {
            return Err(DeltaError::RepoNotFound(repo_id.to_string()));
        }
        compute_snapshot_delta(
            &self.store,
            &self.adapter,
            base_snapshot_id,
            target_snapshot_id,
        )
    }
    fn tx_delta(
        &self,
        _claims: &AgentClaims,
        repo_id: &str,
        tx_id: &str,
    ) -> Result<DeltaBundle, DeltaError> {
        if repo_id != "demo" {
            return Err(DeltaError::RepoNotFound(repo_id.to_string()));
        }
        let tx = self
            .txs
            .get(tx_id)
            .ok_or_else(|| DeltaError::TxNotFound(tx_id.to_string()))?;
        compute_tx_delta(
            &self.store,
            &self.adapter,
            &tx.base,
            &tx.writes,
            ContainerOps {
                writes: &tx.container_writes,
                deleted: &tx.deleted,
            },
        )
    }
}

/// Backend + a real `auth::TokenStore` with minted bearer tokens.
#[derive(Debug)]
struct Harness {
    backend: Arc<TestBackend>,
    auth: Arc<TokenStore>,
    base: String,
    target: String,
    reader: String,
    admin: String,
    outsider: String,
    revoked: String,
}

fn harness() -> Harness {
    let (store, base, target) = two_snapshot_store(Some(ids(&["a", "b", "c", "e"])));
    let tx = StagedTx {
        base: base.clone(),
        writes: BTreeMap::from([("b1".to_string(), sym("b1", "b", 0, "fn b() { tx }"))]),
        container_writes: BTreeMap::new(),
        deleted: ids(&["c"]),
    };
    let backend = TestBackend {
        store,
        adapter: RecordingAdapter::default(),
        txs: BTreeMap::from([("7".to_string(), tx)]),
    };
    let auth = TokenStore::new();
    let mint = |agent: &str, role: Role, repo: &str| {
        auth.mint_token(agent, role, vec![repo.to_string()])
            .unwrap()
    };
    let reader = mint("vm-1", Role::Read, "demo").token;
    let admin = mint("ops", Role::Admin, "*").token;
    let outsider = mint("vm-2", Role::Commit, "other").token;
    let gone = mint("vm-3", Role::Read, "demo");
    assert!(auth.revoke_token(&gone.token_id).unwrap());
    Harness {
        backend: Arc::new(backend),
        auth: Arc::new(auth),
        base,
        target,
        reader,
        admin,
        outsider,
        revoked: gone.token,
    }
}

async fn get_req(
    h: &Harness,
    uri: &str,
    token: Option<&str>,
    if_none_match: Option<&str>,
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let backend: Arc<dyn DeltaBackend> = h.backend.clone();
    let app: Router = routes_with(backend).with_state(Arc::clone(&h.auth));
    let mut req = Request::builder().uri(uri);
    if let Some(t) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    if let Some(e) = if_none_match {
        req = req.header(header::IF_NONE_MATCH, e);
    }
    let resp = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, headers, body)
}

fn json(body: &[u8]) -> serde_json::Value {
    serde_json::from_slice(body).unwrap()
}

#[tokio::test]
async fn snapshot_route_enforces_auth_and_returns_the_exact_bundle_json() {
    let h = harness();
    let (base, target) = (&h.base, &h.target);
    let uri = format!("/v1/repos/demo/snapshots/{target}/delta?base={base}");
    let expected =
        compute_snapshot_delta(&h.backend.store, &h.backend.adapter, base, target).unwrap();
    assert_eq!(expected.files_written, expected_snapshot_files().0);

    for token in [&h.reader, &h.admin] {
        let (status, headers, body) = get_req(&h, &uri, Some(token), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json(&body), serde_json::to_value(&expected).unwrap());
        assert_eq!(
            serde_json::from_slice::<DeltaBundle>(&body).unwrap(),
            expected
        );
        assert_eq!(headers[header::ETAG], format!("\"{}\"", expected.etag));
        assert!(
            headers[header::CACHE_CONTROL]
                .to_str()
                .unwrap()
                .contains("immutable")
        );
    }

    let etag = format!("\"{}\"", expected.etag);
    let (status, headers, body) = get_req(&h, &uri, Some(&h.reader), Some(&etag)).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert_eq!(headers[header::ETAG], etag);
    assert!(body.is_empty());

    let (status, headers, body) = get_req(&h, &uri, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(headers.contains_key(header::WWW_AUTHENTICATE));
    assert_eq!(json(&body)["error"], "unauthorized");

    for bad in ["sace_tok_forged", h.revoked.as_str()] {
        let (status, _, _) = get_req(&h, &uri, Some(bad), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{bad}");
    }

    let (status, _, body) = get_req(&h, &uri, Some(&h.outsider), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(json(&body)["error"], "forbidden");

    let no_base = format!("/v1/repos/demo/snapshots/{target}/delta");
    let (status, _, body) = get_req(&h, &no_base, Some(&h.reader), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(json(&body)["error"]["code"], "bad_request");

    let missing = format!("/v1/repos/demo/snapshots/deadbeef/delta?base={base}");
    let (status, _, body) = get_req(&h, &missing, Some(&h.reader), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json(&body)["error"]["code"], "snapshot_not_found");

    // The repo ACL is checked before the backend runs: a reader of `demo` gets 403 for `nope`,
    // while a `*` admin reaches the backend's 404.
    let other_repo = format!("/v1/repos/nope/snapshots/{target}/delta?base={base}");
    let (status, _, _) = get_req(&h, &other_repo, Some(&h.reader), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, body) = get_req(&h, &other_repo, Some(&h.admin), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json(&body)["error"]["code"], "repo_not_found");
}

#[tokio::test]
async fn tx_route_enforces_auth_and_returns_the_exact_bundle_json() {
    let h = harness();
    let tx = &h.backend.txs["7"];
    let expected = compute_tx_delta(
        &h.backend.store,
        &h.backend.adapter,
        &tx.base,
        &tx.writes,
        ContainerOps {
            writes: &tx.container_writes,
            deleted: &tx.deleted,
        },
    )
    .unwrap();
    assert_eq!(
        expected.files_written,
        vec![file("src/b.rs", "// src/b.rs\nfn b() { tx }\n")]
    );
    assert_eq!(expected.files_deleted, vec!["src/c.rs".to_string()]);

    let uri = "/v1/repos/demo/tx/7/delta";
    let (status, headers, body) = get_req(&h, uri, Some(&h.reader), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json(&body), serde_json::to_value(&expected).unwrap());
    assert_eq!(headers[header::ETAG], format!("\"{}\"", expected.etag));
    assert_eq!(headers[header::CACHE_CONTROL], "private, no-cache");

    let (status, _, _) = get_req(&h, uri, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = get_req(&h, uri, Some(&h.revoked), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = get_req(&h, uri, Some(&h.outsider), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, body) = get_req(&h, "/v1/repos/demo/tx/99/delta", Some(&h.reader), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(json(&body)["error"]["code"], "tx_not_found");
}

//! Regression suite for #220 M8: an incremental `sync_from_git` must not load whole repo
//! snapshots it does not need.
//!
//! - A sync that re-imports nothing (an empty Git diff, or only files no adapter imports) and
//!   deletes nothing is a no-op and must answer from the HEAD commit record alone: ZERO full
//!   snapshot loads.
//! - Linking a landed SACE export (#56) used to load two FULL snapshots (fork base + tip) for every
//!   candidate ref descending from the export. When the store bounds the delta
//!   (`ObjectStore::changed_containers_between`, as `SqliteStore` does) only the touched
//!   containers and their live members are read, so a one-file sync of a multi-hundred-file repo
//!   loads exactly ONE full snapshot (the HEAD the adapter links against), whatever the number of
//!   stacked refs.
//!
//! Every assertion compares against a control run on a store that cannot bound deltas (the
//! original full-snapshot comparison): same commit id, parents, snapshot and report.
//!
//! Hermetic: a test-local `WholeFileAdapter` (one whole-file symbol per `.txt` file) and a
//! `CountingStore` wrapping `MemoryStore` that counts only direct `get_snapshot` calls; its
//! targeted queries forward to the inner store, as `SqliteStore` answers them from indexes.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design"
)]

use sace_engine::{
    CompatClass, ExportProvenance, LanguageAdapter, MemoryStore, ObjectStore, ParsedSymbol,
    SoundnessMode, StoreError, apply_overlay,
};
use sace_git::{SyncReport, export_receipts, sync_from_git};
use sace_model::{
    Commit, CommitId, Container, ContainerId, Contract, DependencyEdge, Diagnostic,
    ProjectedContainer, RefName, RuntimeEdge, Snapshot, SnapshotId, SymbolId, SymbolMapEntry,
    SymbolVersion, VersionHash,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

const FILES: usize = 300;
const EXPORTED: &str = "src/f007.txt";

/// A second file the export also changes (a Git push may carry only part of an export).
const EXPORTED_TOO: &str = "src/f008.txt";

static SEQ: AtomicU64 = AtomicU64::new(0);

fn scratch(tag: &str) -> PathBuf {
    let pid = std::process::id();
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sace-git-220-m8-{tag}-{pid}-{n}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap_or_else(|e| panic!("create {}: {e}", dir.display()));
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=sace-test",
            "-c",
            "user.email=sace-test@example.invalid",
        ])
        .args(["-c", "commit.gpgsign=false", "-c", "core.autocrlf=false"])
        .args(args)
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .output()
        .unwrap_or_else(|e| panic!("spawn git {args:?}: {e}"));
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn file_path(i: usize) -> String {
    format!("src/f{i:03}.txt")
}

fn file_text(i: usize) -> String {
    format!("file {i:03}\nunchanged body\n")
}

/// Minimal hermetic stand-in for the built-in text adapter: every `.txt` file is ONE container
/// holding ONE whole-file symbol whose body is the file's exact text (byte-exact projection).
#[derive(Debug)]
struct WholeFileAdapter;

impl WholeFileAdapter {
    const LANGUAGE: &'static str = "wholefile";

    fn contract() -> Contract {
        Contract::new(Self::LANGUAGE, "text: document")
    }

    /// Snapshot of `files` (repo-relative path, exact text); ids derive from the path only.
    fn build(files: &[(String, String)]) -> Snapshot {
        let mut snap = Snapshot::default();
        for (rel, text) in files {
            let slug: String = rel
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_lowercase()
                    } else {
                        '_'
                    }
                })
                .collect();
            let cid = format!("ctr_wf_{slug}");
            let mut sv = SymbolVersion {
                symbol_id: format!("sym_wf_{slug}"),
                alive: true,
                language: Self::LANGUAGE.into(),
                kind: "document".into(),
                display_name: "document".into(),
                namespace: "value".into(),
                container_id: cid.clone(),
                parent_id: None,
                visibility: "public".into(),
                doc: String::new(),
                body: text.clone(),
                contract: Self::contract(),
                refs: BTreeSet::new(),
                order_rank: 1024,
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
                source_line: Some(1),
            };
            sv.rehash();
            let mut ctr = Container::new(cid, Self::LANGUAGE, Self::LANGUAGE, rel, true);
            ctr.members = vec![sv.symbol_id.clone()];
            ctr.rehash();
            snap.symbols.insert(sv.symbol_id.clone(), sv);
            snap.containers.insert(ctr.container_id.clone(), ctr);
        }
        snap.compute_id();
        snap
    }
}

impl LanguageAdapter for WholeFileAdapter {
    fn language(&self) -> &str {
        Self::LANGUAGE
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
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("container `{container_id}` not found"))?;
        let mut text = String::new();
        let mut map = Vec::new();
        for sv in ctr
            .members
            .iter()
            .filter_map(|id| snapshot.symbols.get(id))
            .filter(|sv| sv.alive)
        {
            let start = text.len();
            text.push_str(&sv.body);
            map.push(SymbolMapEntry {
                start_byte: start,
                end_byte: text.len(),
                symbol_id: Some(sv.symbol_id.clone()),
                line_offset: 1,
            });
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::from([(ctr.path_meta.clone(), map)]),
        })
    }

    fn analyze_symbol(
        &self,
        _overlay: &Snapshot,
        _symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        Ok((BTreeSet::new(), Self::contract()))
    }

    fn parse_symbol(&self, _body: &str) -> Result<ParsedSymbol, String> {
        Ok(ParsedSymbol {
            ok: true,
            kind: Some("document".into()),
            namespace: Some("value".into()),
            display_name: Some("document".into()),
            visibility: Some("public".into()),
            contract: Some(Self::contract()),
            ..ParsedSymbol::default()
        })
    }

    /// Every readable (UTF-8) path; anything else is skipped like an unsupported file.
    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        let files = rel_paths
            .iter()
            .filter_map(|path| {
                fs::read_to_string(Path::new(repo_root).join(path))
                    .ok()
                    .map(|text| (path.clone(), text))
            })
            .collect::<Vec<_>>();
        Ok(Self::build(&files))
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        Path::new(path)
            .extension()
            .is_some_and(|ext| ext == "txt")
            .then(|| Self::LANGUAGE.to_owned())
    }
}

/// `MemoryStore` that counts direct full-snapshot loads (`get_snapshot`) and targeted reads.
/// With `bound_deltas` it answers `changed_containers_between` like `SqliteStore` (every
/// container whose record differs, plus both containers of every symbol whose record differs);
/// without it, it returns `None` like `MemoryStore`, which forces the full-snapshot comparison.
#[derive(Debug, Default)]
struct CountingStore {
    inner: MemoryStore,
    bound_deltas: bool,
    full_loads: AtomicUsize,
    targeted_reads: AtomicUsize,
}

impl CountingStore {
    fn new(bound_deltas: bool) -> Self {
        Self {
            bound_deltas,
            ..Self::default()
        }
    }

    fn reset(&self) {
        self.full_loads.store(0, Ordering::SeqCst);
        self.targeted_reads.store(0, Ordering::SeqCst);
    }

    fn full_loads(&self) -> usize {
        self.full_loads.load(Ordering::SeqCst)
    }

    fn targeted_reads(&self) -> usize {
        self.targeted_reads.load(Ordering::SeqCst)
    }

    fn targeted(&self) {
        self.targeted_reads.fetch_add(1, Ordering::SeqCst);
    }
}

impl ObjectStore for CountingStore {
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

    fn delete_ref(&mut self, name: &str) -> Result<CommitId, StoreError> {
        self.inner.delete_ref(name)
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
        self.targeted();
        self.inner.get_symbols_in_snapshot(snapshot_id, symbol_ids)
    }

    fn container_members_in_snapshot(
        &self,
        snapshot_id: &str,
        container_id: &str,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        self.targeted();
        self.inner
            .container_members_in_snapshot(snapshot_id, container_id)
    }

    fn get_containers_in_snapshot(
        &self,
        snapshot_id: &str,
        container_ids: &BTreeSet<ContainerId>,
    ) -> Result<BTreeMap<ContainerId, Container>, StoreError> {
        self.targeted();
        self.inner
            .get_containers_in_snapshot(snapshot_id, container_ids)
    }

    fn changed_containers_between(
        &self,
        base_snapshot_id: &str,
        target_snapshot_id: &str,
    ) -> Result<Option<BTreeSet<ContainerId>>, StoreError> {
        if !self.bound_deltas {
            return Ok(None);
        }
        self.targeted();
        let base = self.inner.get_snapshot(base_snapshot_id)?;
        let target = self.inner.get_snapshot(target_snapshot_id)?;
        let mut out: BTreeSet<ContainerId> = base
            .containers
            .keys()
            .chain(target.containers.keys())
            .filter(|id| base.containers.get(*id) != target.containers.get(*id))
            .cloned()
            .collect();
        for id in base.symbols.keys().chain(target.symbols.keys()) {
            let (old, new) = (base.symbols.get(id), target.symbols.get(id));
            if old != new {
                out.extend(old.into_iter().chain(new).map(|sv| sv.container_id.clone()));
            }
        }
        Ok(Some(out))
    }

    fn record_runtime_edges(&mut self, edges: &[RuntimeEdge]) -> Result<usize, StoreError> {
        self.inner.record_runtime_edges(edges)
    }

    fn runtime_edges_to(&self, target_id: &str) -> Result<Vec<RuntimeEdge>, StoreError> {
        self.inner.runtime_edges_to(target_id)
    }

    fn runtime_edge_count(&self) -> Result<usize, StoreError> {
        self.inner.runtime_edge_count()
    }

    fn record_git_sha(&mut self, git_sha: &str, commit_id: &str) -> Result<(), StoreError> {
        self.inner.record_git_sha(git_sha, commit_id)
    }

    fn resolve_git_sha(&self, sha_or_prefix: &str) -> Result<Option<CommitId>, StoreError> {
        self.inner.resolve_git_sha(sha_or_prefix)
    }

    fn record_git_ref_cursor(
        &mut self,
        ref_name: &str,
        git_sha: &str,
        commit_id: &str,
    ) -> Result<(), StoreError> {
        self.inner
            .record_git_ref_cursor(ref_name, git_sha, commit_id)
    }

    fn get_git_ref_cursor(&self, ref_name: &str) -> Result<Option<(String, CommitId)>, StoreError> {
        self.inner.get_git_ref_cursor(ref_name)
    }

    fn record_export_provenance(
        &mut self,
        receipts: &[(SymbolId, VersionHash, ExportProvenance)],
    ) -> Result<(), StoreError> {
        self.inner.record_export_provenance(receipts)
    }

    fn lookup_export_provenance(
        &self,
        symbol_id: &str,
        version_hash: &str,
    ) -> Result<Option<ExportProvenance>, StoreError> {
        self.inner.lookup_export_provenance(symbol_id, version_hash)
    }
}

/// A Git checkout of `FILES` committed text files (commit `g0`) and a SACE store whose `main`
/// is the import of exactly that tree.
struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    g0: String,
    store: CountingStore,
}

impl Fixture {
    fn new(tag: &str, bound_deltas: bool) -> Self {
        let root = scratch(tag);
        let repo = root.join("repo");
        fs::create_dir_all(repo.join("src")).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "core.autocrlf", "false"]);
        let files: Vec<(String, String)> =
            (0..FILES).map(|i| (file_path(i), file_text(i))).collect();
        for (rel, text) in &files {
            fs::write(repo.join(rel), text).unwrap();
        }
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "g0"]);
        let g0 = git(&repo, &["rev-parse", "HEAD"]);
        let mut store = CountingStore::new(bound_deltas);
        let snapshot_id = store.put_snapshot(WholeFileAdapter::build(&files)).unwrap();
        let commit = Commit::new(vec![], snapshot_id, "seed", 0, BTreeSet::new());
        let commit_id = store.put_commit(commit).unwrap();
        store.cas_ref("main", None, commit_id).unwrap();
        Self {
            root,
            repo,
            g0,
            store,
        }
    }

    /// One SACE commit on `ref_name` (forked from `fork_from` when it does not exist yet)
    /// rewriting `edits`, stamped with its own commit id like a real `CommitEngine` commit.
    fn sace_commit(&mut self, ref_name: &str, fork_from: &str, edits: &[(&str, &str)]) -> Snapshot {
        if self.store.get_ref(ref_name).is_err() {
            let fork = self.store.get_ref(fork_from).unwrap();
            self.store.cas_ref(ref_name, None, fork).unwrap();
        }
        let head = self
            .store
            .get_commit(&self.store.get_ref(ref_name).unwrap())
            .unwrap();
        let base = self.store.inner.get_snapshot(&head.snapshot_id).unwrap();
        let files: Vec<(String, String)> = edits
            .iter()
            .map(|(rel, text)| ((*rel).to_owned(), (*text).to_owned()))
            .collect();
        let writes = WholeFileAdapter::build(&files).symbols;
        let (empty, touched) = (BTreeMap::new(), BTreeSet::new());
        let seq = head.seq + 1;
        let provisional = apply_overlay(&base, &writes, &empty, &touched, seq, None);
        let commit = Commit::new(
            vec![head.commit_id.clone()],
            provisional.snapshot_id,
            "agent",
            seq,
            writes.keys().cloned().collect(),
        );
        let snap = apply_overlay(
            &base,
            &writes,
            &empty,
            &touched,
            seq,
            Some(commit.commit_id.as_str()),
        );
        assert_eq!(snap.snapshot_id, commit.snapshot_id);
        self.store.put_snapshot(snap.clone()).unwrap();
        let commit_id = self.store.put_commit(commit).unwrap();
        self.store
            .cas_ref(ref_name, Some(&head.commit_id), commit_id)
            .unwrap();
        snap
    }

    /// Commit `edits` to the Git checkout; returns the new SHA.
    fn git_commit(&self, edits: &[(&str, &str)]) -> String {
        for (rel, text) in edits {
            fs::write(self.repo.join(rel), text).unwrap();
        }
        git(&self.repo, &["add", "-A"]);
        git(&self.repo, &["commit", "-q", "-m", "push"]);
        git(&self.repo, &["rev-parse", "HEAD"])
    }

    fn sync(
        &mut self,
        from: &str,
        to: Option<&str>,
        target: &str,
        parent: Option<&str>,
    ) -> SyncReport {
        self.store.reset();
        sync_from_git(
            &mut self.store,
            &WholeFileAdapter,
            &self.repo,
            from,
            to,
            target,
            parent,
        )
        .unwrap()
    }

    fn head(&self, ref_name: &str) -> (Commit, Snapshot) {
        let commit = self
            .store
            .get_commit(&self.store.get_ref(ref_name).unwrap())
            .unwrap();
        let snap = self.store.inner.get_snapshot(&commit.snapshot_id).unwrap();
        (commit, snap)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn empty_git_diff_syncs_without_loading_any_snapshot() {
    let mut fx = Fixture::new("empty-diff", true);
    let (before, _) = fx.head("main");
    let g0 = fx.g0.clone();

    let report = fx.sync(&g0, Some(&g0), "main", None);
    assert_eq!(fx.store.full_loads(), 0, "an empty diff must not load HEAD");
    assert!(report.commit.is_none());
    assert!(report.reimported_files.is_empty());
    assert_eq!(report.snapshot_id, before.snapshot_id);
    assert_eq!(fx.head("main").0, before);

    // Forking a missing target ref from its parent is still a no-op sync with zero loads.
    let report = fx.sync(&g0, None, "feature", Some("main"));
    assert_eq!(fx.store.full_loads(), 0, "a no-op fork must not load HEAD");
    assert!(report.commit.is_none());
    assert_eq!(report.snapshot_id, before.snapshot_id);
    assert_eq!(fx.store.get_ref("feature").unwrap(), before.commit_id);
}

#[test]
fn diff_of_only_unimportable_files_syncs_without_loading_any_snapshot() {
    let mut fx = Fixture::new("unimportable", true);
    let (before, _) = fx.head("main");
    let g0 = fx.g0.clone();
    // Invalid UTF-8: the adapter skips it, like a file no adapter supports.
    fs::write(fx.repo.join("blob.txt"), [0xff, 0xfe, 0x00]).unwrap();
    let g1 = fx.git_commit(&[]);

    let report = fx.sync(&g0, Some(&g1), "main", None);
    assert_eq!(
        fx.store.full_loads(),
        0,
        "nothing imported or deleted: no load"
    );
    assert_eq!(report.reimported_files, ["blob.txt"]);
    assert_eq!(report.changes.added, ["blob.txt"]);
    assert!(report.commit.is_none());
    assert!(report.symbols_written.is_empty());
    assert_eq!(report.snapshot_id, before.snapshot_id);
    assert_eq!(fx.head("main").0, before);
}

/// Seeds the landed-export scenario: an export commit on `export` rewriting `EXPORTED` and
/// `EXPORTED_TOO` (with its export receipts recorded), `stacked` refs of further work on top of
/// it, and `unrelated` refs forked from `main`. Then Git receives `pushed` and is synced.
fn landed_export_scenario(
    tag: &str,
    bound_deltas: bool,
    stacked: usize,
    unrelated: usize,
    pushed: &[&str],
) -> (SyncReport, Fixture) {
    let mut fx = Fixture::new(tag, bound_deltas);
    let edits = [
        (EXPORTED, "file 007\nEXPORTED from SACE\n"),
        (EXPORTED_TOO, "file 008\nEXPORTED from SACE\n"),
    ];
    let exported = fx.sace_commit("export", "main", &edits);
    let written: Vec<String> = edits.iter().map(|(rel, _)| (*rel).to_owned()).collect();
    fx.store
        .record_export_provenance(&export_receipts(&exported, &written))
        .unwrap();
    for i in 0..stacked {
        let rel = file_path(100 + i);
        fx.sace_commit(
            &format!("wip-{i}"),
            "export",
            &[(rel.as_str(), "stacked work\n")],
        );
    }
    for i in 0..unrelated {
        let rel = file_path(200 + i);
        fx.sace_commit(
            &format!("other-{i}"),
            "main",
            &[(rel.as_str(), "unrelated work\n")],
        );
    }
    let git_edits: Vec<(&str, &str)> = edits
        .iter()
        .filter(|(rel, _)| pushed.contains(rel))
        .copied()
        .collect();
    let g1 = fx.git_commit(&git_edits);
    let g0 = fx.g0.clone();
    let report = fx.sync(&g0, Some(&g1), "main", None);
    (report, fx)
}

/// Same scenario on a store that bounds deltas and on one that cannot (the original
/// full-snapshot path): identical report, commit (id and parents) and synced snapshot. Git
/// dates are pinned, so both fixtures' Git SHAs, and with them the sync agents, are identical.
fn assert_same_outcome(bounded: (&SyncReport, &Fixture), control: (&SyncReport, &Fixture)) {
    let (report, fx) = bounded;
    let (control_report, control_fx) = control;
    assert_eq!(report, control_report, "sync reports differ");
    let (commit, snap) = fx.head("main");
    let (control_commit, control_snap) = control_fx.head("main");
    assert_eq!(commit, control_commit, "sync commits differ");
    assert_eq!(snap, control_snap, "synced snapshots differ");
}

#[test]
fn landed_export_links_without_loading_full_snapshots_per_candidate_ref() {
    const STACKED: usize = 5;
    let pushed = [EXPORTED, EXPORTED_TOO];
    let (report, fx) = landed_export_scenario("landed", true, STACKED, 3, &pushed);
    let full_loads = fx.store.full_loads();
    let (commit, _) = fx.head("main");
    let export = fx.store.get_ref("export").unwrap();
    assert_eq!(report.symbols_written.len(), 2);
    assert_eq!(report.provenance_restored.len(), 2);
    assert!(
        commit.parents.contains(&export),
        "the fully landed export must be linked as a parent: {:?}",
        commit.parents
    );
    assert_eq!(
        full_loads, 1,
        "only the HEAD the adapter links against may be loaded in full ({STACKED} stacked refs)"
    );
    assert!(
        fx.store.targeted_reads() > 0,
        "the bounded path must be taken"
    );

    let (control_report, control_fx) =
        landed_export_scenario("landed-control", false, STACKED, 3, &pushed);
    assert_eq!(
        control_fx.store.full_loads(),
        1 + 2 * (1 + STACKED),
        "control: the unbounded store compares fork + tip snapshots per candidate"
    );
    assert_same_outcome((&report, &fx), (&control_report, &control_fx));
}

#[test]
fn partially_pushed_export_is_not_linked_on_the_bounded_path() {
    let pushed = [EXPORTED];
    let (report, fx) = landed_export_scenario("partial", true, 2, 1, &pushed);
    let (commit, _) = fx.head("main");
    let export = fx.store.get_ref("export").unwrap();
    assert_eq!(report.provenance_restored.len(), 1);
    assert!(
        !commit.parents.contains(&export),
        "an export missing `{EXPORTED_TOO}` in Git must not be marked merged"
    );
    assert_eq!(commit.parents.len(), 1);
    assert_eq!(fx.store.full_loads(), 1);

    let (control_report, control_fx) =
        landed_export_scenario("partial-control", false, 2, 1, &pushed);
    assert_same_outcome((&report, &fx), (&control_report, &control_fx));
}

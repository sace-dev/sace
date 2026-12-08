//! End-to-end 4-slice `export_pr` fast-path verification (Speed Tracks S1 + S2 + S3).
//!
//! Exercises a real `SqliteStore`-backed repository with a clean Git checkout and proves that
//! `export_pr` on a 4-slice stack:
//! 1. Hits `ObjectStore::load_diff_snapshots` with zero full snapshot loads (S1).
//! 2. Skips intermediate SHA-256 `snapshot_id` computation (`compute_snapshot_ids: false`) (S1/S2).
//! 3. Passes `base_git_sha: Some(base_sha)` and `untracked_verified: true` on all 4 slices
//!    when `checkout_matches_commit` proved a clean checkout (S3).
//! 4. Produces bit-for-bit identical exported Git trees, branches, symbols, and file lists as the
//!    full-snapshot control path (`load_diff_snapshots` returning `Ok(None)`).
//! 5. Falls back safely to full snapshots when an adapter rejects the scoped view.

use sace_adapter_py::PyAdapter;
use sace_engine::{
    CommitEngine, ExportProvenance, LanguageAdapter, ObjectStore, StoreError, ValidationHints,
};
use sace_git::pr::{ExportPrReport, ExportPrRequest, GitTarget, export_pr};
use sace_model::{Commit, ContainerId, Diagnostic, Snapshot, SymbolId, VersionHash};
use sace_store_sqlite::SqliteStore;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const TOTAL_MODULES: usize = 20;
const SLICE_COUNT: usize = 4;

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=sace-test",
            "-c",
            "user.email=sace-test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn refuse_write(method: &str) -> StoreError {
    StoreError::Backend(format!("unexpected write `{method}` during export_pr"))
}

struct CountingSqliteStore<'a> {
    inner: &'a mut SqliteStore,
    allow_diff_load: bool,
    full_loads: AtomicUsize,
    diff_loads: AtomicUsize,
    diff_hits: AtomicUsize,
}

impl<'a> CountingSqliteStore<'a> {
    fn new(inner: &'a mut SqliteStore, allow_diff_load: bool) -> Self {
        Self {
            inner,
            allow_diff_load,
            full_loads: AtomicUsize::new(0),
            diff_loads: AtomicUsize::new(0),
            diff_hits: AtomicUsize::new(0),
        }
    }

    fn full_loads(&self) -> usize {
        self.full_loads.load(Ordering::SeqCst)
    }

    fn diff_loads(&self) -> usize {
        self.diff_loads.load(Ordering::SeqCst)
    }

    fn diff_hits(&self) -> usize {
        self.diff_hits.load(Ordering::SeqCst)
    }
}

sace_engine::delegate_object_store! {
    impl ObjectStore for CountingSqliteStore<'_> => |this| &*this.inner;
    refuse_writes => refuse_write;

    fn get_snapshot(&self, id: &str) -> Result<Snapshot, StoreError> {
        self.full_loads.fetch_add(1, Ordering::SeqCst);
        self.inner.get_snapshot(id)
    }

    fn get_snapshot_shared(&self, id: &str) -> Result<Arc<Snapshot>, StoreError> {
        self.full_loads.fetch_add(1, Ordering::SeqCst);
        self.inner.get_snapshot_shared(id)
    }

    fn load_diff_snapshots(
        &self,
        base_snapshot_id: &str,
        target_snapshot_id: &str,
    ) -> Result<Option<(Snapshot, Snapshot)>, StoreError> {
        self.diff_loads.fetch_add(1, Ordering::SeqCst);
        if !self.allow_diff_load {
            return Ok(None);
        }
        let res = self
            .inner
            .load_diff_snapshots(base_snapshot_id, target_snapshot_id)?;
        if res.is_some() {
            self.diff_hits.fetch_add(1, Ordering::SeqCst);
        }
        Ok(res)
    }

    fn record_git_sha(&mut self, git_sha: &str, commit_id: &str) -> Result<(), StoreError> {
        self.inner.record_git_sha(git_sha, commit_id)
    }

    fn record_git_checkout_provenance(
        &mut self,
        commit_id: &str,
        git_sha: &str,
        subdir_prefix: &str,
    ) -> Result<(), StoreError> {
        self.inner
            .record_git_checkout_provenance(commit_id, git_sha, subdir_prefix)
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

    fn record_export_provenance(
        &mut self,
        entries: &[(SymbolId, VersionHash, ExportProvenance)],
    ) -> Result<(), StoreError> {
        self.inner.record_export_provenance(entries)
    }

    fn unpin(&mut self, pin_id: &str) {
        self.inner.unpin(pin_id);
    }

    fn gc_sweep(&mut self) -> usize {
        self.inner.gc_sweep()
    }
}

#[derive(Debug, Clone)]
struct ValidationCall {
    base_matches_checkout: bool,
    base_git_sha: Option<String>,
    untracked_verified: bool,
    changed_containers: Option<BTreeSet<ContainerId>>,
    snapshot_id: String,
    container_count: usize,
}

struct RecordingAdapter {
    inner: PyAdapter,
    calls: Mutex<Vec<ValidationCall>>,
    reject_scoped_once: AtomicBool,
}

impl RecordingAdapter {
    fn new(reject_scoped_once: bool) -> Self {
        Self {
            inner: PyAdapter::new(),
            calls: Mutex::new(Vec::new()),
            reject_scoped_once: AtomicBool::new(reject_scoped_once),
        }
    }

    fn take_calls(&self) -> Vec<ValidationCall> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

sace_engine::delegate_language_adapter! {
    impl LanguageAdapter for RecordingAdapter => |this| &this.inner;

    fn validate_scoped_with_hints(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
        hints: ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        self.calls.lock().unwrap().push(ValidationCall {
            base_matches_checkout: hints.base_matches_checkout,
            base_git_sha: hints.base_git_sha.clone(),
            untracked_verified: hints.untracked_verified,
            changed_containers: hints.changed_containers.clone(),
            snapshot_id: snapshot.snapshot_id.clone(),
            container_count: snapshot.containers.len(),
        });
        if snapshot.containers.len() < TOTAL_MODULES
            && self.reject_scoped_once.swap(false, Ordering::SeqCst)
        {
            return Err(vec![Diagnostic {
                symbol_id: to_check.iter().next().cloned().unwrap_or_default(),
                line: 1,
                message: "simulated scoped-stub fallback".into(),
                suggestion: None,
            }]);
        }
        self.inner
            .validate_scoped_with_hints(snapshot, to_check, hints)
    }
}

struct Fixture {
    _root: sace_host::ScratchDir,
    repo: PathBuf,
    store: SqliteStore,
    base_git_sha: String,
}

fn build_four_slice_fixture(tag: &str) -> Fixture {
    let root = sace_host::ScratchDir::new(&format!("pr-fast-{tag}")).unwrap();
    let remote = root.path().join("remote.git");
    let repo = root.path().join("repo");
    fs::create_dir_all(&remote).unwrap();
    run_git(&remote, &["init", "--bare", "-q", "-b", "main"]);
    fs::create_dir_all(&repo).unwrap();
    run_git(&repo, &["init", "-q", "-b", "main"]);
    run_git(&repo, &["config", "user.name", "sace-test"]);
    run_git(
        &repo,
        &["config", "user.email", "sace-test@example.invalid"],
    );
    run_git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );

    let mods = repo.join("mods");
    fs::create_dir_all(&mods).unwrap();
    for i in 0..TOTAL_MODULES {
        fs::write(
            mods.join(format!("m{i:02}.py")),
            format!("def f_{i}() -> int:\n    return {i}\n"),
        )
        .unwrap();
    }
    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-q", "-m", "seed 20 modules"]);
    run_git(&repo, &["push", "-q", "-u", "origin", "main"]);
    let base_git_sha = run_git(&repo, &["rev-parse", "HEAD"]);

    let db_path = root.path().join("sace.sqlite");
    let mut store = SqliteStore::open(&db_path, 0).unwrap();
    let adapter = PyAdapter::new();
    let rel_paths: Vec<String> = (0..TOTAL_MODULES)
        .map(|i| format!("mods/m{i:02}.py"))
        .collect();
    let base_snap = adapter
        .import_files(repo.to_str().unwrap(), &rel_paths)
        .unwrap();
    let base_snap_id = store.put_snapshot(base_snap).unwrap();
    let base_cid = store
        .put_commit(Commit::new(
            vec![],
            base_snap_id,
            "seed",
            0,
            BTreeSet::new(),
        ))
        .unwrap();
    store
        .cas_ref("origin-main", None, base_cid.clone())
        .unwrap();
    store.record_git_sha(&base_git_sha, &base_cid).unwrap();
    store
        .record_git_checkout_provenance(&base_cid, &base_git_sha, "")
        .unwrap();
    store
        .record_git_ref_cursor("origin-main", &base_git_sha, &base_cid)
        .unwrap();
    store.cas_ref("main", None, base_cid).unwrap();

    let mut engine = CommitEngine::new(1);
    for step in 0..SLICE_COUNT {
        let head_cid = store.get_ref("main").unwrap();
        let head_snap = store
            .get_snapshot(&store.get_commit(&head_cid).unwrap().snapshot_id)
            .unwrap();
        let tx = engine
            .begin_tx(&mut store, format!("agent-{step}"), "main")
            .unwrap();
        let target_path = format!("mods/m{step:02}.py");
        let cid = head_snap
            .containers
            .values()
            .find(|c| c.path_meta == target_path)
            .expect("module container")
            .container_id
            .clone();
        let mut sv = head_snap
            .symbols
            .values()
            .find(|s| s.alive && s.container_id == cid)
            .expect("module symbol")
            .clone();
        sv.body = format!("def f_{step}() -> int:\n    return {}\n", 100 + step);
        sv.rehash();
        engine
            .stage_write(&store, &adapter, tx, sv, BTreeSet::new())
            .unwrap();
        engine.commit(&mut store, &adapter, tx).unwrap();
    }

    Fixture {
        _root: root,
        repo,
        store,
        base_git_sha,
    }
}

fn export_four_slices(
    fixture: &mut Fixture,
    adapter: &RecordingAdapter,
    allow_diff_load: bool,
) -> (ExportPrReport, usize, usize, usize) {
    let req = ExportPrRequest {
        stack: true,
        branch_prefix: Some("sace/stack/fast-path-test".into()),
        title: Some("four slice stack".into()),
        dry_run: false,
        push: false,
        open_pr: false,
        ..ExportPrRequest::default()
    };
    let mut counting = CountingSqliteStore::new(&mut fixture.store, allow_diff_load);
    let report = export_pr(
        &mut counting,
        adapter,
        &fixture.repo,
        &req,
        &GitTarget::default(),
    )
    .expect("export_pr should succeed");
    (
        report,
        counting.full_loads(),
        counting.diff_loads(),
        counting.diff_hits(),
    )
}

#[test]
fn four_slice_export_pr_wires_diff_load_warm_base_sha_and_single_untracked_scan() {
    let mut fast = build_four_slice_fixture("fast");
    let fast_adapter = RecordingAdapter::new(false);
    let (fast_report, fast_full_loads, fast_diff_loads, fast_diff_hits) =
        export_four_slices(&mut fast, &fast_adapter, true);
    let fast_calls = fast_adapter.take_calls();

    // S1: SQLite delta diff load hit with ZERO full get_snapshot deserializations.
    assert_eq!(fast_diff_loads, 1, "expected one load_diff_snapshots call");
    assert_eq!(fast_diff_hits, 1, "expected load_diff_snapshots to hit");
    assert_eq!(
        fast_full_loads, 0,
        "fast path must avoid full get_snapshot deserialization"
    );
    assert_eq!(fast_report.slices.len(), SLICE_COUNT);
    assert_eq!(fast_report.base_git_sha, fast.base_git_sha);

    // S1/S2/S3: per-slice validation invariants across all 4 slices.
    assert_eq!(fast_calls.len(), SLICE_COUNT);
    for (idx, call) in fast_calls.iter().enumerate() {
        assert!(
            call.base_matches_checkout,
            "slice {idx} base_matches_checkout"
        );
        assert_eq!(
            call.base_git_sha.as_deref(),
            Some(fast.base_git_sha.as_str()),
            "slice {idx} must carry base_git_sha for warm LSP reuse"
        );
        assert!(
            call.changed_containers.is_some(),
            "slice {idx} must carry changed_containers delta hint"
        );
        assert!(
            call.untracked_verified,
            "slice {idx} untracked_verified should be true when checkout_matches_commit proved clean checkout"
        );
        assert_eq!(
            call.container_count, SLICE_COUNT,
            "slice {idx} should only carry the 4 changed containers, not all {TOTAL_MODULES}"
        );
        if idx + 1 < SLICE_COUNT {
            assert!(
                call.snapshot_id.is_empty(),
                "intermediate slice {idx} must skip SHA-256 compute_id()"
            );
        } else {
            assert!(
                !call.snapshot_id.is_empty(),
                "final slice reuses target snapshot_id"
            );
        }
    }

    // Control run: force full-snapshot loading and verify bit-for-bit identical exported Git trees.
    let mut full = build_four_slice_fixture("full");
    let full_adapter = RecordingAdapter::new(false);
    let (full_report, full_full_loads, full_diff_loads, full_diff_hits) =
        export_four_slices(&mut full, &full_adapter, false);
    let full_calls = full_adapter.take_calls();

    assert_eq!(full_diff_loads, 1);
    assert_eq!(full_diff_hits, 0);
    assert!(
        full_full_loads >= 2,
        "control run must deserialize full snapshots"
    );
    assert_eq!(full_calls.len(), SLICE_COUNT);
    assert_eq!(full_calls[0].container_count, TOTAL_MODULES);
    assert_eq!(fast_report.slices.len(), full_report.slices.len());

    for (idx, (a, b)) in fast_report
        .slices
        .iter()
        .zip(&full_report.slices)
        .enumerate()
    {
        assert_eq!(a.branch, b.branch, "slice {idx} branch mismatch");
        assert_eq!(
            a.base_branch, b.base_branch,
            "slice {idx} base_branch mismatch"
        );
        assert_eq!(a.symbols, b.symbols, "slice {idx} symbols mismatch");
        assert_eq!(
            a.files_written, b.files_written,
            "slice {idx} files_written mismatch"
        );
        assert_eq!(
            a.files_deleted, b.files_deleted,
            "slice {idx} files_deleted mismatch"
        );
        let fast_tree = run_git(
            &fast.repo,
            &["rev-parse", &format!("{}^{{tree}}", a.git_sha)],
        );
        let full_tree = run_git(
            &full.repo,
            &["rev-parse", &format!("{}^{{tree}}", b.git_sha)],
        );
        assert_eq!(
            fast_tree, full_tree,
            "slice {idx} exported Git tree must match full-snapshot path bit-for-bit"
        );
    }
}

#[test]
fn four_slice_export_pr_falls_back_to_full_snapshots_if_scoped_validation_fails() {
    let mut fixture = build_four_slice_fixture("fallback");
    let adapter = RecordingAdapter::new(true);
    let (report, full_loads, diff_loads, diff_hits) =
        export_four_slices(&mut fixture, &adapter, true);

    assert_eq!(diff_loads, 1);
    assert_eq!(diff_hits, 1);
    assert!(
        full_loads >= 2,
        "scoped validation failure must trigger full-snapshot fallback"
    );
    assert_eq!(report.slices.len(), SLICE_COUNT);
    let calls = adapter.take_calls();
    assert!(
        calls.iter().any(|c| c.container_count == SLICE_COUNT)
            && calls.iter().any(|c| c.container_count == TOTAL_MODULES),
        "expected initial scoped attempt followed by full-snapshot re-validation"
    );
}

struct NoValidateRouter<'a>(&'a sace_engine::RouterAdapter);

sace_engine::delegate_language_adapter! {
    impl LanguageAdapter for NoValidateRouter<'_> => |this| this.0;

    fn validate_scoped(
        &self,
        _snapshot: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }

    fn validate_scoped_with_hints(
        &self,
        _snapshot: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
        _hints: ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
}

fn seed_barrel_repo(repo: &Path, remote: &Path) -> String {
    fs::create_dir_all(remote).unwrap();
    run_git(remote, &["init", "--bare", "-q", "-b", "main"]);
    fs::create_dir_all(repo.join("src")).unwrap();
    run_git(repo, &["init", "-q", "-b", "main"]);
    run_git(repo, &["config", "user.name", "sace-test"]);
    run_git(repo, &["config", "user.email", "sace-test@example.invalid"]);
    run_git(repo, &["remote", "add", "origin", remote.to_str().unwrap()]);
    for (rel, body) in [
        (
            "tsconfig.json",
            r#"{"compilerOptions":{"strict":true,"target":"ES2022","module":"ESNext","moduleResolution":"Bundler","noEmit":true},"include":["src"]}"#,
        ),
        (
            "src/c.ts",
            "export function helper(x: number): number {\n    return x;\n}\n",
        ),
        ("src/b.ts", "export * from \"./c\";\n"),
        (
            "src/a.ts",
            "import { helper } from \"./b\";\nexport function caller(): number {\n    return helper(42);\n}\n",
        ),
        ("src/unused.ts", "export const unused = 1;\n"),
    ] {
        fs::write(repo.join(rel), body).unwrap();
    }
    run_git(repo, &["add", "."]);
    run_git(repo, &["commit", "-q", "-m", "seed barrel repo"]);
    run_git(repo, &["push", "-q", "-u", "origin", "main"]);
    run_git(repo, &["rev-parse", "HEAD"])
}

// @sace-calls seed_barrel_repo
#[test]
fn stubbed_barrel_scoped_base_does_not_falsely_excuse_introduced_ts_error() {
    let has_tsc = sace_host::command("tsc")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !has_tsc {
        eprintln!("skipping barrel-stub TS regression test: tsc is not installed");
        return;
    }

    let root = sace_host::ScratchDir::new("pr-barrel-stub-ts").unwrap();
    let remote = root.path().join("remote.git");
    let repo = root.path().join("repo");
    let base_git_sha = seed_barrel_repo(&repo, &remote);

    let mut router = sace_engine::RouterAdapter::new();
    router.register(
        "typescript",
        Box::new(
            sace_adapter_ts::TsAdapter::with_repo_root(repo.clone())
                .with_checker(sace_adapter_ts::Checker::Tsc),
        ),
    );
    router.register(
        "config",
        Box::new(sace_adapter_config::ConfigAdapter::new()),
    );

    let mut store = SqliteStore::open(root.path().join("sace.sqlite"), 0).unwrap();
    let rel_paths = [
        "tsconfig.json",
        "src/c.ts",
        "src/b.ts",
        "src/a.ts",
        "src/unused.ts",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect::<Vec<_>>();
    let base_snap = router
        .import_files(repo.to_str().unwrap(), &rel_paths)
        .unwrap();
    let base_snap_id = store.put_snapshot(base_snap).unwrap();
    let base_cid = store
        .put_commit(Commit::new(
            vec![],
            base_snap_id,
            "seed",
            0,
            BTreeSet::new(),
        ))
        .unwrap();
    store
        .cas_ref("origin-main", None, base_cid.clone())
        .unwrap();
    store.record_git_sha(&base_git_sha, &base_cid).unwrap();
    store
        .record_git_checkout_provenance(&base_cid, &base_git_sha, "")
        .unwrap();
    store
        .record_git_ref_cursor("origin-main", &base_git_sha, &base_cid)
        .unwrap();
    store.cas_ref("main", None, base_cid).unwrap();

    let seed_adapter = NoValidateRouter(&router);
    let mut engine = CommitEngine::new(1);
    let head_cid = store.get_ref("main").unwrap();
    let head_snap = store
        .get_snapshot(&store.get_commit(&head_cid).unwrap().snapshot_id)
        .unwrap();
    let tx = engine.begin_tx(&mut store, "agent-ts", "main").unwrap();
    let unused_ctr = head_snap
        .containers
        .values()
        .find(|c| c.path_meta == "src/unused.ts")
        .unwrap()
        .container_id
        .clone();
    for sv in head_snap
        .symbols
        .values()
        .filter(|s| s.alive && s.container_id == unused_ctr)
    {
        let mut dead = sv.clone();
        dead.alive = false;
        dead.rehash();
        engine
            .stage_write(&store, &seed_adapter, tx, dead, BTreeSet::new())
            .unwrap();
    }
    let mut caller = head_snap
        .symbols
        .values()
        .find(|s| s.alive && s.display_name == "caller")
        .unwrap()
        .clone();
    caller.body = caller.body.replace("helper(42)", "helper(\"wrong\")");
    caller.rehash();
    engine
        .stage_write(&store, &seed_adapter, tx, caller, BTreeSet::new())
        .unwrap();
    engine.commit(&mut store, &seed_adapter, tx).unwrap();

    let mut counting = CountingSqliteStore::new(&mut store, true);
    let req = ExportPrRequest {
        stack: true,
        dry_run: true,
        ..ExportPrRequest::default()
    };
    let err = export_pr(&mut counting, &router, &repo, &req, &GitTarget::default())
        .expect_err("introduced TS2345 must not be masked by stubbed barrel TS2307");
    assert!(
        err.to_string().contains("TS2345"),
        "expected TS2345, got: {err}"
    );
    assert_eq!(counting.diff_hits(), 1);
    assert!(
        counting.full_loads() >= 1,
        "stubbed scoped_base must fall back to full snapshots"
    );
}

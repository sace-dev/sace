//! Regression suite for excuse-before-retry in `crates/sace-git/src/pr/mod.rs`.
//!
//! Proves that when a scoped PR stack plan hits only inherited base diagnostics,
//! `excuse_inherited` clears them without triggering a full-snapshot reload or
//! second validation pass, while real errors, `CHECK_NOT_RUN` diagnostics, and
//! scoped-stub errors still fall back to full snapshots cleanly.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers abort on setup failure by design"
)]

use sace_adapter_py::PyAdapter;
use sace_engine::{
    CommitEngine, ExportProvenance, LanguageAdapter, MemoryStore, ObjectStore, StoreError,
    ValidationHints,
};
use sace_git::pr::{ExportPrRequest, GitTarget, export_pr};
use sace_host::{ScratchDir, program_command};
use sace_model::{CHECK_NOT_RUN, Commit, ContainerId, Diagnostic, Snapshot, SymbolId, VersionHash};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

const TOTAL_MODULES: usize = 6;
const SLICE_COUNT: usize = 2;

fn run_git(dir: &Path, args: &[&str]) -> String {
    let mut cmd = program_command("git", None);
    cmd.current_dir(dir).args(args);
    let out = cmd
        .output()
        .unwrap_or_else(|err| panic!("git {args:?} spawn: {err}"));
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn refuse_write(method: &str) -> StoreError {
    StoreError::Backend(format!("unexpected write `{method}`"))
}

#[derive(Debug)]
struct CountingDiffStore<'a> {
    inner: &'a mut MemoryStore,
    full_loads: AtomicUsize,
    diff_hits: AtomicUsize,
    include_stub: bool,
}

impl<'a> CountingDiffStore<'a> {
    fn new(inner: &'a mut MemoryStore) -> Self {
        Self {
            inner,
            full_loads: AtomicUsize::new(0),
            diff_hits: AtomicUsize::new(0),
            include_stub: false,
        }
    }

    fn full_loads(&self) -> usize {
        self.full_loads.load(Ordering::SeqCst)
    }

    fn diff_hits(&self) -> usize {
        self.diff_hits.load(Ordering::SeqCst)
    }
    fn with_stub(inner: &'a mut MemoryStore) -> Self {
        Self {
            inner,
            full_loads: AtomicUsize::new(0),
            diff_hits: AtomicUsize::new(0),
            include_stub: true,
        }
    }
}

fn scoped_pair(base: &Snapshot, target: &Snapshot) -> (Snapshot, Snapshot) {
    let members = |snap: &Snapshot, cid: &ContainerId| -> BTreeMap<SymbolId, VersionHash> {
        snap.live_symbols()
            .filter(|(_, sym)| &sym.container_id == cid)
            .map(|(sid, sym)| (sid.clone(), sym.version_hash.clone()))
            .collect()
    };
    let mut changed_ctrs: BTreeSet<ContainerId> = BTreeSet::new();
    for (cid, t_ctr) in &target.containers {
        let changed =
            base.containers.get(cid) != Some(t_ctr) || members(base, cid) != members(target, cid);
        if changed {
            changed_ctrs.insert(cid.clone());
        }
    }
    for cid in base.containers.keys() {
        if !target.containers.contains_key(cid) {
            changed_ctrs.insert(cid.clone());
        }
    }
    let filter = |snap: &Snapshot| -> Snapshot {
        let containers: BTreeMap<_, _> = snap
            .containers
            .iter()
            .filter(|(cid, _)| changed_ctrs.contains(*cid))
            .map(|(cid, ctr)| (cid.clone(), ctr.clone()))
            .collect();
        let symbols: BTreeMap<_, _> = snap
            .symbols
            .iter()
            .filter(|(_, sym)| sym.alive && changed_ctrs.contains(&sym.container_id))
            .map(|(sid, sym)| (sid.clone(), sym.clone()))
            .collect();
        Snapshot {
            snapshot_id: snap.snapshot_id.clone(),
            symbols,
            containers,
        }
    };
    (filter(base), filter(target))
}

sace_engine::delegate_object_store! {
    impl ObjectStore for CountingDiffStore<'_> => |this| &*this.inner;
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
        let base = self.inner.get_snapshot(base_snapshot_id)?;
        let target = self.inner.get_snapshot(target_snapshot_id)?;
        self.diff_hits.fetch_add(1, Ordering::SeqCst);
        let (mut scoped_base, mut scoped_target) = scoped_pair(&base, &target);
        if self.include_stub {
            let mut stub = base
                .containers
                .values()
                .find(|c| c.path_meta == "mods/m05.py")
                .expect("unchanged container")
                .clone();
            stub.dep_order.clear();
            stub.members.clear();
            stub.rehash();
            scoped_base
                .containers
                .insert(stub.container_id.clone(), stub.clone());
            scoped_target
                .containers
                .insert(stub.container_id.clone(), stub);
        }
        Ok(Some((scoped_base, scoped_target)))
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

#[derive(Debug, Clone, Copy)]
enum AdapterMode {
    InheritedOnly,
    RealError,
    TargetNotRun,
    BaseNotRun,
    ScopedStubThenInherited,
    SymmetricStubMasking,
}

#[derive(Debug)]
struct ExcuseTestAdapter {
    inner: PyAdapter,
    mode: AdapterMode,
    tracked_symbol: SymbolId,
    scoped_checks: AtomicUsize,
    base_excuse_checks: AtomicUsize,
}

impl ExcuseTestAdapter {
    fn new(mode: AdapterMode, tracked_symbol: SymbolId) -> Self {
        Self {
            inner: PyAdapter::new(),
            mode,
            tracked_symbol,
            scoped_checks: AtomicUsize::new(0),
            base_excuse_checks: AtomicUsize::new(0),
        }
    }

    fn scoped_checks(&self) -> usize {
        self.scoped_checks.load(Ordering::SeqCst)
    }

    fn base_excuse_checks(&self) -> usize {
        self.base_excuse_checks.load(Ordering::SeqCst)
    }

    fn diag(&self, line: u32, message: &str, suggestion: Option<&str>) -> Diagnostic {
        Diagnostic {
            symbol_id: self.tracked_symbol.clone(),
            line,
            message: message.to_owned(),
            suggestion: suggestion.map(str::to_owned),
        }
    }
}

sace_engine::delegate_language_adapter! {
    impl LanguageAdapter for ExcuseTestAdapter => |this| &this.inner;

    fn validate_scoped(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.base_excuse_checks.fetch_add(1, Ordering::SeqCst);
        if to_check.contains(&self.tracked_symbol) {
            match self.mode {
                AdapterMode::InheritedOnly | AdapterMode::ScopedStubThenInherited => {
                    return Err(vec![self.diag(1, "preexisting base lint", None)]);
                }
                AdapterMode::TargetNotRun => {
                    return Err(vec![self.diag(1, "skipped", Some(CHECK_NOT_RUN))]);
                }
                AdapterMode::BaseNotRun => {
                    return Err(vec![self.diag(1, "base skipped", Some(CHECK_NOT_RUN))]);
                }
                AdapterMode::SymmetricStubMasking => {
                    if snapshot.containers.values().any(|c| c.members.is_empty()) {
                        return Err(vec![self.diag(1, "TS2307: Cannot find module './b'", None)]);
                    }
                }
                AdapterMode::RealError => {}
            }
        }
        self.inner.validate_scoped(snapshot, to_check)
    }

    fn validate_scoped_with_hints(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
        hints: ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        self.scoped_checks.fetch_add(1, Ordering::SeqCst);
        if to_check.contains(&self.tracked_symbol) {
            match self.mode {
                AdapterMode::InheritedOnly | AdapterMode::BaseNotRun => {
                    return Err(vec![self.diag(1, "preexisting base lint", None)]);
                }
                AdapterMode::RealError => {
                    return Err(vec![self.diag(2, "newly introduced error", None)]);
                }
                AdapterMode::TargetNotRun => {
                    return Err(vec![self.diag(1, "skipped", Some(CHECK_NOT_RUN))]);
                }
                AdapterMode::ScopedStubThenInherited => {
                    if snapshot.containers.len() < TOTAL_MODULES {
                        return Err(vec![self.diag(1, "scoped stub missing symbol", None)]);
                    }
                    return Err(vec![self.diag(1, "preexisting base lint", None)]);
                }
                AdapterMode::SymmetricStubMasking => {
                    if snapshot.containers.values().any(|c| c.members.is_empty()) {
                        return Err(vec![self.diag(1, "TS2307: Cannot find module './b'", None)]);
                    }
                    return Err(vec![self.diag(
                        2,
                        "TS2345: Argument of type 'string' is not assignable to parameter of type 'number'",
                        None,
                    )]);
                }
            }
        }
        self.inner.validate_scoped_with_hints(snapshot, to_check, hints)
    }
}

struct Fixture {
    _root: ScratchDir,
    repo: PathBuf,
    store: MemoryStore,
    tracked_symbol: SymbolId,
}

fn build_fixture(tag: &str) -> Fixture {
    let root = ScratchDir::new(&format!("pr-excuse-{tag}")).unwrap();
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
    run_git(&repo, &["commit", "-q", "-m", "seed modules"]);
    run_git(&repo, &["push", "-q", "-u", "origin", "main"]);
    let base_git_sha = run_git(&repo, &["rev-parse", "HEAD"]);

    let mut store = MemoryStore::default();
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

    let mut tracked_symbol = None;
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
        if step == 0 {
            tracked_symbol = Some(sv.symbol_id.clone());
        }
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
        tracked_symbol: tracked_symbol.expect("slice 0 symbol"),
    }
}

fn stack_request() -> ExportPrRequest {
    ExportPrRequest {
        stack: true,
        dry_run: true,
        ..ExportPrRequest::default()
    }
}

#[test]
fn scoped_pr_stack_excuses_inherited_diagnostics_without_full_snapshot_retry() {
    let mut fixture = build_fixture("inherited-only");
    let mut counting = CountingDiffStore::new(&mut fixture.store);
    let adapter =
        ExcuseTestAdapter::new(AdapterMode::InheritedOnly, fixture.tracked_symbol.clone());

    let report = export_pr(
        &mut counting,
        &adapter,
        &fixture.repo,
        &stack_request(),
        &GitTarget::default(),
    )
    .expect("inherited base diagnostics should be excused on the scoped plan");

    assert_eq!(report.slices.len(), SLICE_COUNT);
    assert_eq!(counting.diff_hits(), 1);
    assert_eq!(
        counting.full_loads(),
        0,
        "inherited diagnostics must be excused before falling back to full snapshots"
    );
    assert_eq!(
        adapter.scoped_checks(),
        SLICE_COUNT,
        "each slice should be validated once on the scoped plan without re-planning"
    );
    assert_eq!(
        adapter.base_excuse_checks(),
        1,
        "excuse_inherited should run once on the single failing slice"
    );
}

#[test]
fn scoped_pr_stack_still_reloads_full_snapshots_on_real_error() {
    let mut fixture = build_fixture("real-error");
    let mut counting = CountingDiffStore::new(&mut fixture.store);
    let adapter = ExcuseTestAdapter::new(AdapterMode::RealError, fixture.tracked_symbol.clone());

    let err = export_pr(
        &mut counting,
        &adapter,
        &fixture.repo,
        &stack_request(),
        &GitTarget::default(),
    )
    .expect_err("real non-inherited error must fail export");

    assert!(
        err.to_string().contains("newly introduced error"),
        "unexpected error: {err}"
    );
    assert!(counting.full_loads() >= 1);
}

#[test]
fn scoped_pr_stack_still_reloads_full_snapshots_when_target_or_base_check_not_run() {
    for (tag, mode, expected_msg) in [
        ("target-not-run", AdapterMode::TargetNotRun, "skipped"),
        (
            "base-not-run",
            AdapterMode::BaseNotRun,
            "preexisting base lint",
        ),
    ] {
        let mut fixture = build_fixture(tag);
        let mut counting = CountingDiffStore::new(&mut fixture.store);
        let adapter = ExcuseTestAdapter::new(mode, fixture.tracked_symbol.clone());

        let err = export_pr(
            &mut counting,
            &adapter,
            &fixture.repo,
            &stack_request(),
            &GitTarget::default(),
        )
        .expect_err("CHECK_NOT_RUN must never be excused");

        assert!(
            err.to_string().contains(expected_msg),
            "{tag}: expected `{expected_msg}` in error, got: {err}"
        );
        assert!(
            counting.full_loads() >= 1,
            "{tag}: CHECK_NOT_RUN must keep !plan.all_valid() and fall back to full snapshots"
        );
    }
}

#[test]
fn scoped_pr_stack_falls_back_on_stub_error_then_excuses_inherited_on_full_snapshot() {
    let mut fixture = build_fixture("stub-then-inherited");
    let mut counting = CountingDiffStore::new(&mut fixture.store);
    let adapter = ExcuseTestAdapter::new(
        AdapterMode::ScopedStubThenInherited,
        fixture.tracked_symbol.clone(),
    );

    let report = export_pr(
        &mut counting,
        &adapter,
        &fixture.repo,
        &stack_request(),
        &GitTarget::default(),
    )
    .expect("full-snapshot fallback should resolve scoped stub and excuse inherited base lint");

    assert_eq!(report.slices.len(), SLICE_COUNT);
    assert!(
        counting.full_loads() >= 1,
        "non-inherited scoped stub error must trigger full-snapshot reload"
    );
    assert_eq!(
        adapter.base_excuse_checks(),
        2,
        "once on scoped plan (failed to excuse stub) and once on full plan (excused inherited)"
    );
}

#[test]
fn scoped_pr_stack_with_stubbed_base_container_never_excuses_before_full_retry() {
    let mut fixture = build_fixture("stub-masking");
    let mut counting = CountingDiffStore::with_stub(&mut fixture.store);
    let adapter = ExcuseTestAdapter::new(
        AdapterMode::SymmetricStubMasking,
        fixture.tracked_symbol.clone(),
    );

    let err = export_pr(
        &mut counting,
        &adapter,
        &fixture.repo,
        &stack_request(),
        &GitTarget::default(),
    )
    .expect_err("stubbed scoped_base must never excuse a masked real error");

    assert!(
        err.to_string().contains("TS2345"),
        "expected authoritative full-snapshot TS2345 error, got: {err}"
    );
    assert_eq!(counting.diff_hits(), 1);
    assert!(
        counting.full_loads() >= 1,
        "stubbed scoped_base failure must reload full snapshots"
    );
    assert_eq!(
        adapter.base_excuse_checks(),
        1,
        "excuse_inherited must run only on the full base snapshot, not the stubbed scoped_base"
    );
}

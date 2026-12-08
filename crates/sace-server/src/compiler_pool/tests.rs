use super::{
    CommitOutcome, CompilerPool, CompilerPoolConfig, CompilerPoolError, Phase2Path, RepoCommitter,
    SharedStore,
};
use axum::response::IntoResponse;
use sace_engine::{
    CommitError, CommitMeta, CompatClass, LanguageAdapter, MemoryStore, ObjectStore, SoundnessMode,
    TxHandle,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

/// Test adapter: a body line `expects <callee> <surface>` requires `callee`'s contract
/// surface to equal `<surface>`. Tracks concurrent `validate_scoped` calls; each call holds
/// its worker until `hold_until_peak` calls overlap (bounded), proving real parallelism.
#[derive(Debug, Default)]
struct TestAdapter {
    hold_until_peak: usize,
    in_flight: AtomicUsize,
    peak: AtomicUsize,
    validations: AtomicUsize,
    phase1_writer: std::sync::OnceLock<std::sync::Weak<Mutex<dyn ObjectStore>>>,
    phase1_checks: AtomicUsize,
    caller_gate: Option<mpsc::UnboundedSender<oneshot::Sender<()>>>,
}

impl TestAdapter {
    fn holding_until(peak: usize) -> Self {
        Self {
            hold_until_peak: peak,
            ..Self::default()
        }
    }
}

impl LanguageAdapter for TestAdapter {
    fn language(&self) -> &'static str {
        "test"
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
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        snapshot
            .live_symbols()
            .filter(|(_, sv)| sv.resolved_deps().contains(target))
            .map(|(id, _)| id.clone())
            .collect()
    }
    fn validate_scoped(
        &self,
        overlay: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(now, Ordering::SeqCst);
        self.validations.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = &self.caller_gate
            && to_check.contains("g")
        {
            let (resume, wait) = oneshot::channel();
            if gate.send(resume).is_ok() {
                let _ = wait.blocking_recv();
            }
        }
        for _ in 0..5_000 {
            if self.peak.load(Ordering::SeqCst) >= self.hold_until_peak {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let mut diags = Vec::new();
        for sid in to_check {
            let Some(sv) = overlay.symbols.get(sid).filter(|sv| sv.alive) else {
                continue;
            };
            for line in sv.body.lines() {
                let mut parts = line.splitn(3, ' ');
                if parts.next() != Some("expects") {
                    continue;
                }
                let (Some(callee), Some(want)) = (parts.next(), parts.next()) else {
                    continue;
                };
                let got = overlay
                    .symbols
                    .get(callee)
                    .filter(|c| c.alive)
                    .map(|c| c.contract.surface.clone());
                if got.as_deref() != Some(want) {
                    diags.push(Diagnostic {
                        symbol_id: sid.clone(),
                        line: 1,
                        message: format!("`{sid}` expects `{callee}: {want}`, got {got:?}"),
                        suggestion: None,
                    });
                }
            }
        }
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        if diags.is_empty() { Ok(()) } else { Err(diags) }
    }
    fn analysis_seed_patterns(&self, _: &SymbolVersion) -> Vec<String> {
        if let Some(writer) = self.phase1_writer.get() {
            // Both Phase 1 slice loads evaluate contract peers on the guard adapter.
            assert!(
                writer.upgrade().unwrap().try_lock().is_ok(),
                "Phase 1 closure load held the SGP writer mutex"
            );
            self.phase1_checks.fetch_add(1, Ordering::Relaxed);
        }
        Vec::new()
    }

    fn project_container(
        &self,
        _snapshot: &Snapshot,
        _container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("projection unsupported by the test adapter".into())
    }
}

fn sym(id: &str, ctr: &str, body: &str, surface: &str, deps: &[&str]) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "test".into(),
        kind: "function".into(),
        display_name: id.into(),
        namespace: "value".into(),
        container_id: ctr.into(),
        parent_id: None,
        visibility: "pub".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("test", surface),
        refs: deps
            .iter()
            .map(|d| DependencyEdge {
                to: (*d).to_string(),
                kind: EdgeKind::Calls,
            })
            .collect(),
        order_rank: 0,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        // Root symbols carry `sym_ver <= root seq (0)`; commits stamp `sym_ver = seq`.
        sym_ver: 0,
        source_line: None,
    };
    sv.rehash();
    sv
}

/// `MemoryStore` on `main` holding containers `ctrs` with `syms`.
fn repo(ctrs: &[&str], syms: Vec<SymbolVersion>) -> Arc<Mutex<MemoryStore>> {
    let mut containers = BTreeMap::new();
    for c in ctrs {
        let mut ctr = Container::new(*c, "test", "module", format!("{c}.test"), false);
        ctr.members = syms
            .iter()
            .filter(|sv| sv.container_id == *c)
            .map(|sv| sv.symbol_id.clone())
            .collect();
        ctr.rehash();
        containers.insert((*c).to_string(), ctr);
    }
    let symbols = syms
        .into_iter()
        .map(|sv| (sv.symbol_id.clone(), sv))
        .collect();
    let (store, _) = MemoryStore::init_with_root(Snapshot::from_maps(symbols, containers), "main");
    Arc::new(Mutex::new(store))
}

/// An open tx on `main`'s current HEAD staging `writes`.
fn tx_on_head<S: ObjectStore + ?Sized>(
    store: &Mutex<S>,
    tx_id: u64,
    writes: Vec<SymbolVersion>,
) -> TxHandle {
    let s = store.lock().unwrap();
    let base_commit = s.get_ref("main").unwrap();
    let base_snapshot_id = s.get_commit(&base_commit).unwrap().snapshot_id;
    TxHandle {
        tx_id,
        agent_id: format!("agent-{tx_id}"),
        target_ref: "main".into(),
        base_commit,
        base_snapshot_id,
        writes: writes
            .into_iter()
            .map(|sv| (sv.symbol_id.clone(), sv))
            .collect(),
        order_touched: BTreeSet::new(),
        contract_overrides: BTreeMap::new(),
        container_writes: BTreeMap::new(),
        deleted_containers: BTreeSet::new(),
        container_bases: BTreeMap::new(),
        staged_source_writes: BTreeMap::new(),
        unresolved_ratchet: sace_engine::UnresolvedRatchet::Off,
    }
}

fn committer(
    store: &Arc<Mutex<MemoryStore>>,
    adapter: &Arc<dyn LanguageAdapter>,
    max_workers: usize,
) -> RepoCommitter {
    let config = CompilerPoolConfig {
        max_workers,
        max_queue_depth: 64,
        retry_after_secs: 1,
    };
    let shared: SharedStore = store.clone();
    RepoCommitter::new(
        shared,
        CompilerPool::with_shared_adapter(config, adapter),
        Arc::clone(adapter),
    )
}

#[tokio::test]
async fn sgp_phase1_closure_reads_release_writer() {
    let dir = std::env::temp_dir().join(format!("sace-phase1-reader-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let clock: Arc<dyn sace_engine::Clock> = Arc::new(sace_engine::SimClock::new(1));
    let registry = crate::registry::RepoRegistry::open(
        crate::registry::RegistryConfig::new(&dir),
        Arc::clone(&clock),
    )
    .unwrap();
    let entry = registry.new_entry("reader", None, Vec::new()).unwrap();
    let seed = repo(&["c"], vec![sym("f", "c", "old", "fn()", &[])]);
    let mut sqlite = sace_store_sqlite::SqliteStore::open(&entry.db_path, 1).unwrap();
    sqlite.ensure_root(head_snapshot(&seed).1, "main").unwrap();
    drop(sqlite);

    let worker: Arc<dyn LanguageAdapter> = Arc::new(TestAdapter::default());
    let pool = CompilerPool::with_shared_adapter(CompilerPoolConfig::default(), &worker);
    let probe = Arc::new(TestAdapter::default());
    let guard: Arc<dyn LanguageAdapter> = probe.clone();
    let runtime =
        crate::repo_backend::SgpRuntime::open(&entry, &pool, &guard, &clock, 60_000, 100, 0)
            .unwrap();
    let committer = runtime.committer();
    probe
        .phase1_writer
        .set(Arc::downgrade(committer.store()))
        .unwrap();
    let tx = tx_on_head(
        committer.store(),
        1,
        vec![sym("f", "c", "new", "fn()", &[])],
    );
    let handle = tokio::runtime::Handle::current();
    let outcome = tokio::task::spawn_blocking(move || {
        runtime.committer().two_phase_commit_scoped(
            &handle,
            &tx,
            &CommitMeta::default(),
            (
                &sace_model::policy::CallerPolicyScope::unrestricted_admin(),
                &entry,
            ),
            &super::CommitPreconditions::default(),
        )
    })
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(outcome, CommitOutcome::Committed { .. }));
    assert_eq!(probe.phase1_checks.load(Ordering::Relaxed), 2);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn tested_snapshot_precondition_refuses_a_moved_tip_and_writes_nothing() {
    let dir = std::env::temp_dir().join(format!("sace-tested-precondition-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let clock: Arc<dyn sace_engine::Clock> = Arc::new(sace_engine::SimClock::new(1));
    let registry = crate::registry::RepoRegistry::open(
        crate::registry::RegistryConfig::new(&dir),
        Arc::clone(&clock),
    )
    .unwrap();
    let entry = registry
        .new_entry("precondition", None, Vec::new())
        .unwrap();
    let seed = repo(&["c"], vec![sym("f", "c", "old", "fn()", &[])]);
    let mut sqlite = sace_store_sqlite::SqliteStore::open(&entry.db_path, 1).unwrap();
    sqlite.ensure_root(head_snapshot(&seed).1, "main").unwrap();
    drop(sqlite);
    let worker: Arc<dyn LanguageAdapter> = Arc::new(TestAdapter::default());
    let pool = CompilerPool::with_shared_adapter(CompilerPoolConfig::default(), &worker);
    let guard: Arc<dyn LanguageAdapter> = Arc::new(TestAdapter::default());
    let runtime =
        crate::repo_backend::SgpRuntime::open(&entry, &pool, &guard, &clock, 60_000, 100, 0)
            .unwrap();
    let tx = tx_on_head(
        runtime.committer().store(),
        1,
        vec![sym("f", "c", "new", "fn()", &[])],
    );
    let tested = tx.base_snapshot_id.clone();
    let tip = tested.clone();
    let handle = tokio::runtime::Handle::current();
    let (moved, landed) = tokio::task::spawn_blocking(move || {
        let admin = sace_model::policy::CallerPolicyScope::unrestricted_admin();
        let commit = |required: &str| {
            runtime.committer().two_phase_commit_scoped(
                &handle,
                &tx,
                &CommitMeta::default(),
                (&admin, &entry),
                &super::CommitPreconditions {
                    required_tested_snapshot: Some(required.to_owned()),
                    ..super::CommitPreconditions::default()
                },
            )
        };
        // The test passed on another snapshot than the tip: refused, nothing written.
        (
            commit("snapshot-the-test-ran-on").unwrap(),
            commit(&tested).unwrap(),
        )
    })
    .await
    .unwrap();
    match moved {
        CommitOutcome::PreconditionFailed(super::PreconditionFailed::TestedSnapshotMoved {
            tested_snapshot,
            head_snapshot,
            ..
        }) => {
            assert_eq!(tested_snapshot, "snapshot-the-test-ran-on");
            assert_eq!(head_snapshot, tip);
        }
        other => panic!("expected a precondition refusal, got {other:?}"),
    }
    assert!(
        matches!(landed, CommitOutcome::Committed { .. }),
        "{landed:?}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn queued_test_disjoint_receipt_lands_on_the_intervening_commit() {
    let dir = std::env::temp_dir().join(format!("sace-disjoint-receipt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let clock: Arc<dyn sace_engine::Clock> = Arc::new(sace_engine::SimClock::new(1));
    let registry = crate::registry::RepoRegistry::open(
        crate::registry::RegistryConfig::new(&dir),
        Arc::clone(&clock),
    )
    .unwrap();
    let entry = registry.new_entry("disjoint", None, Vec::new()).unwrap();
    let seed = repo(
        &["a", "b"],
        vec![
            sym("fa", "a", "old", "fn()", &[]),
            sym("fb", "b", "old", "fn()", &[]),
        ],
    );
    let snapshot = head_snapshot(&seed).1;
    let mut containers = snapshot.containers;
    for pkg in ["a", "b"] {
        let code = containers.get_mut(pkg).unwrap();
        code.path_meta = format!("{pkg}/src/lib.rs");
        code.rehash();
        let manifest = format!("{pkg}-manifest");
        containers.insert(
            manifest.clone(),
            Container::new(manifest, "toml", "file", format!("{pkg}/Cargo.toml"), false),
        );
    }
    let mut sqlite = sace_store_sqlite::SqliteStore::open(&entry.db_path, 1).unwrap();
    sqlite
        .ensure_root(Snapshot::from_maps(snapshot.symbols, containers), "main")
        .unwrap();
    drop(sqlite);
    let adapter: Arc<dyn LanguageAdapter> = Arc::new(TestAdapter::default());
    let pool = CompilerPool::with_shared_adapter(CompilerPoolConfig::default(), &adapter);
    let runtime =
        crate::repo_backend::SgpRuntime::open(&entry, &pool, &adapter, &clock, 60_000, 100, 0)
            .unwrap();
    let handle = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let committer = runtime.committer();
        let tested = tx_on_head(
            committer.store(),
            1,
            vec![sym("fa", "a", "new", "fn()", &[])],
        );
        let foreign = tx_on_head(
            committer.store(),
            2,
            vec![sym("fb", "b", "new", "fn()", &[])],
        );
        let scope =
            crate::TestedImpact::capture(&*committer.store().lock().unwrap(), &tested).unwrap();
        let admin = sace_model::policy::CallerPolicyScope::unrestricted_admin();
        let pass = super::CommitPreconditions {
            required_tested_snapshot: Some(tested.base_snapshot_id.clone()),
            tested_impact: Some(scope),
            ..super::CommitPreconditions::default()
        };
        let commit = |tx, guard| {
            committer
                .two_phase_commit_scoped(
                    &handle,
                    tx,
                    &CommitMeta::default(),
                    (&admin, &entry),
                    guard,
                )
                .unwrap()
        };
        let untested = super::CommitPreconditions::default();
        let CommitOutcome::Committed { commit: other, .. } = commit(&foreign, &untested) else {
            panic!("foreign transaction did not commit");
        };
        let CommitOutcome::Committed { commit: landed, .. } = commit(&tested, &pass) else {
            panic!("gated transaction did not commit across the disjoint change");
        };
        assert_eq!(landed.parents, vec![other.commit_id]);
    })
    .await
    .unwrap();
    let _ = std::fs::remove_dir_all(dir);
}

fn head_snapshot(store: &Mutex<MemoryStore>) -> (u64, Snapshot) {
    let (commit, snap) = store.lock().unwrap().head_snapshot("main").unwrap();
    (commit.seq, snap)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eight_parallel_phase1_on_four_workers_all_orthogonal_commits_land() {
    let n = 8;
    let ctrs: Vec<String> = (0..n).map(|i| format!("c{i}")).collect();
    let ctr_refs: Vec<&str> = ctrs.iter().map(String::as_str).collect();
    let syms = (0..n)
        .map(|i| sym(&format!("s{i}"), &format!("c{i}"), "v1", "fn()", &[]))
        .collect();
    let store = repo(&ctr_refs, syms);
    let probe = Arc::new(TestAdapter::holding_until(4));
    let adapter: Arc<dyn LanguageAdapter> = probe.clone();
    let committer = Arc::new(committer(&store, &adapter, 4));

    // All 8 txs share the same base: 7 of them see a moved HEAD in Phase 2.
    let txs: Vec<TxHandle> = (0..n)
        .map(|i| {
            let id = u64::try_from(i).unwrap();
            tx_on_head(
                &store,
                id + 1,
                vec![sym(
                    &format!("s{i}"),
                    &format!("c{i}"),
                    &format!("v2 by tx{i}"),
                    "fn()",
                    &[],
                )],
            )
        })
        .collect();
    let handles: Vec<_> = txs
        .into_iter()
        .map(|tx| {
            let c = Arc::clone(&committer);
            tokio::spawn(async move { c.two_phase_commit(&tx, &CommitMeta::default()).await })
        })
        .collect();
    let mut paths = Vec::new();
    for h in handles {
        match h.await.unwrap().unwrap() {
            CommitOutcome::Committed {
                path, phase1_runs, ..
            } => {
                assert_eq!(
                    phase1_runs, 1,
                    "orthogonal commits never re-run the compiler"
                );
                paths.push(path);
            }
            other => panic!("orthogonal commit must land, got {other:?}"),
        }
    }
    assert_eq!(
        probe.peak.load(Ordering::SeqCst),
        4,
        "4 Phase 1 runs overlapped, never more"
    );
    assert_eq!(probe.validations.load(Ordering::SeqCst), n);
    assert_eq!(
        paths
            .iter()
            .filter(|p| **p == Phase2Path::FastForward)
            .count(),
        1
    );
    assert_eq!(
        paths
            .iter()
            .filter(|p| **p == Phase2Path::Orthogonal)
            .count(),
        n - 1
    );

    // Zero lost updates: 8 linear commits, every write present at HEAD.
    let (seq, head) = head_snapshot(&store);
    assert_eq!(seq, 8);
    for i in 0..n {
        assert_eq!(head.symbols[&format!("s{i}")].body, format!("v2 by tx{i}"));
    }
    assert_eq!(committer.pool().idle_workers(), 4);
    assert_eq!(committer.pool().queued(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queue_overflow_returns_overloaded_with_retry_after() {
    let adapter: Arc<dyn LanguageAdapter> = Arc::new(TestAdapter::default());
    let pool = CompilerPool::with_shared_adapter(
        CompilerPoolConfig {
            max_workers: 1,
            max_queue_depth: 1,
            retry_after_secs: 7,
        },
        &adapter,
    );
    let held = pool.acquire().await.unwrap();
    let waiter_pool = pool.clone();
    let waiter = tokio::spawn(async move { waiter_pool.acquire().await.map(|l| l.slot()) });
    while pool.queued() < 1 {
        tokio::task::yield_now().await;
    }

    let err = pool.acquire().await.unwrap_err();
    assert_eq!(
        err,
        CompilerPoolError::Overloaded {
            retry_after_secs: 7
        }
    );
    let resp = err.into_response();
    assert_eq!(resp.status(), http::StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(resp.headers()[http::header::RETRY_AFTER], "7");
    assert_eq!(
        pool.queued(),
        1,
        "a rejected request never occupies a queue slot"
    );

    drop(held);
    assert_eq!(waiter.await.unwrap().unwrap(), Some(0));
    assert_eq!(pool.queued(), 0);
    assert_eq!(pool.idle_workers(), 1);
    let mut lease = pool.acquire().await.unwrap();
    assert_eq!(
        lease.run(|a| a.language().to_string()).await.unwrap(),
        "test"
    );
}

/// `f: fn(i32)` in `lib`; tx A changes it to `fn(i64)`, tx B adds caller `g` (in `app`)
/// expecting `fn(i32)`. Both pass Phase 1 on the shared base.
fn sig_vs_caller() -> (Arc<Mutex<MemoryStore>>, TxHandle, TxHandle) {
    let store = repo(&["lib", "app"], vec![sym("f", "lib", "v1", "fn(i32)", &[])]);
    let sig_change = tx_on_head(&store, 1, vec![sym("f", "lib", "v2", "fn(i64)", &[])]);
    let caller_add = tx_on_head(
        &store,
        2,
        vec![sym("g", "app", "expects f fn(i32)", "fn()", &["f"])],
    );
    (store, sig_change, caller_add)
}

fn assert_rejected_by_revalidation(outcome: &CommitOutcome) {
    match outcome {
        CommitOutcome::Rejected(CommitError::ValidationFailed(diags)) => {
            assert!(diags.iter().any(|d| d.symbol_id == "g"), "{diags:?}");
        }
        other => panic!("conflicting commit must be rejected, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn phase2_cas_catches_signature_change_vs_concurrent_caller_add() {
    let meta = CommitMeta::default();

    // Signature change lands first: the caller-add is stale on its dependency face.
    let (store, sig_change, caller_add) = sig_vs_caller();
    let adapter: Arc<dyn LanguageAdapter> = Arc::new(TestAdapter::default());
    let c = committer(&store, &adapter, 4);
    assert!(matches!(
        c.two_phase_commit(&sig_change, &meta).await.unwrap(),
        CommitOutcome::Committed {
            path: Phase2Path::FastForward,
            ..
        }
    ));
    assert_rejected_by_revalidation(&c.two_phase_commit(&caller_add, &meta).await.unwrap());
    let (seq, head) = head_snapshot(&store);
    assert_eq!(seq, 1);
    assert!(!head.symbols.contains_key("g"));

    // Caller-add lands first: the signature change is stale on its new impacted caller.
    let (store, sig_change, caller_add) = sig_vs_caller();
    let c = committer(&store, &adapter, 4);
    assert!(matches!(
        c.two_phase_commit(&caller_add, &meta).await.unwrap(),
        CommitOutcome::Committed { .. }
    ));
    assert_rejected_by_revalidation(&c.two_phase_commit(&sig_change, &meta).await.unwrap());
    let (seq, head) = head_snapshot(&store);
    assert_eq!(seq, 1);
    assert_eq!(head.symbols["f"].contract.surface, "fn(i32)");

    // Without auto-rebase the overlap surfaces as NeedsRebase (tx left open).
    let (store, sig_change, caller_add) = sig_vs_caller();
    let c = committer(&store, &adapter, 4).with_max_auto_rebases(0);
    c.two_phase_commit(&sig_change, &meta).await.unwrap();
    assert!(matches!(
        c.two_phase_commit(&caller_add, &meta).await.unwrap(),
        CommitOutcome::NeedsRebase { .. }
    ));

    // With the locked fallback the same overlap is re-validated against HEAD under the
    // commit lock (guaranteed progress) instead of bouncing back as NeedsRebase.
    let (store, sig_change, caller_add) = sig_vs_caller();
    let c = committer(&store, &adapter, 4)
        .with_max_auto_rebases(0)
        .with_locked_fallback(true);
    c.two_phase_commit(&sig_change, &meta).await.unwrap();
    assert_rejected_by_revalidation(&c.two_phase_commit(&caller_add, &meta).await.unwrap());

    // Truly concurrent: exactly one lands and HEAD stays globally valid.
    let (store, sig_change, caller_add) = sig_vs_caller();
    let c = Arc::new(committer(&store, &adapter, 4));
    let (c1, c2) = (Arc::clone(&c), Arc::clone(&c));
    let a = tokio::spawn(async move {
        c1.two_phase_commit(&sig_change, &CommitMeta::default())
            .await
    });
    let b = tokio::spawn(async move {
        c2.two_phase_commit(&caller_add, &CommitMeta::default())
            .await
    });
    let outcomes = [a.await.unwrap().unwrap(), b.await.unwrap().unwrap()];
    let landed = outcomes
        .iter()
        .filter(|o| matches!(o, CommitOutcome::Committed { .. }))
        .count();
    assert_eq!(landed, 1, "{outcomes:?}");
    let (seq, head) = head_snapshot(&store);
    assert_eq!(seq, 1);
    let all: BTreeSet<SymbolId> = head.live_symbols().map(|(id, _)| id.clone()).collect();
    assert!(adapter.validate_scoped(&head, &all).is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn optimistic_retries_leave_the_commit_lock_free() {
    let (store, _, _) = sig_vs_caller();
    let (gate, mut entered) = mpsc::unbounded_channel();
    let adapter: Arc<dyn LanguageAdapter> = Arc::new(TestAdapter {
        caller_gate: Some(gate),
        ..TestAdapter::default()
    });
    let committer = Arc::new(committer(&store, &adapter, 2).with_max_auto_rebases(1));
    let caller = tx_on_head(&store, 1, vec![sym("g", "app", "caller", "fn()", &["f"])]);
    let slow_commit = {
        let committer = Arc::clone(&committer);
        tokio::spawn(async move {
            committer
                .two_phase_commit(&caller, &CommitMeta::default())
                .await
        })
    };
    let deadline = Duration::from_secs(10);
    for (id, surface) in [(2, "fn(i64)"), (3, "fn(i32)")] {
        let release = tokio::time::timeout(deadline, entered.recv())
            .await
            .expect("caller reached the validation gate")
            .unwrap();
        let change = tx_on_head(&store, id, vec![sym("f", "lib", surface, surface, &[])]);
        let outcome = tokio::time::timeout(
            deadline,
            committer.two_phase_commit(&change, &CommitMeta::default()),
        )
        .await
        .expect("another commit can land while validation is paused")
        .unwrap();
        assert!(matches!(outcome, CommitOutcome::Committed { .. }));
        release.send(()).unwrap();
    }

    let outcome = tokio::select! {
        result = slow_commit => result.unwrap().unwrap(),
        Some(_release) = entered.recv() => panic!("retry exhaustion started a third validation"),
        () = tokio::time::sleep(deadline) => panic!("stale commit did not return"),
    };
    assert!(matches!(outcome, CommitOutcome::NeedsRebase { .. }));
    let (seq, head) = head_snapshot(&store);
    assert_eq!(seq, 2);
    assert!(!head.symbols.contains_key("g"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_symbol_write_conflict_needs_rebase() {
    let store = repo(&["lib"], vec![sym("f", "lib", "v1", "fn()", &[])]);
    let adapter: Arc<dyn LanguageAdapter> = Arc::new(TestAdapter::default());
    let c = committer(&store, &adapter, 2);
    let a = tx_on_head(&store, 1, vec![sym("f", "lib", "v2 a", "fn()", &[])]);
    let b = tx_on_head(&store, 2, vec![sym("f", "lib", "v2 b", "fn()", &[])]);
    let meta = CommitMeta::default();
    assert!(matches!(
        c.two_phase_commit(&a, &meta).await.unwrap(),
        CommitOutcome::Committed { .. }
    ));
    match c.two_phase_commit(&b, &meta).await.unwrap() {
        CommitOutcome::NeedsRebase {
            conflicting_symbols,
            ..
        } => assert_eq!(conflicting_symbols, vec!["f".to_string()]),
        other => panic!("expected NeedsRebase, got {other:?}"),
    }
    assert_eq!(head_snapshot(&store).1.symbols["f"].body, "v2 a");
}

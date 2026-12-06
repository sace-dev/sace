//! Two-phase repository committer: lock-free Phase 1 validation + serialized Phase 2 CAS.

use super::{CompilerPool, CompilerPoolError};
use sace_engine::commit::{
    CheckedDeltaTx, CheckedTx, Phase2DeltaOutcome, Phase2Outcome, load_check_slice_delta,
    load_reanalysis_slice_delta, phase1_check_delta_on_slice, phase2_cas, phase2_cas_delta,
    reanalyze_tx,
};
use sace_engine::{
    CommitEngine, CommitError, CommitMeta, CommitPins, LanguageAdapter, ObjectStore, StoreError,
    TxHandle,
};
use sace_model::{Commit, CommitId, ContainerId, Snapshot, SymbolId};
use std::fmt;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Phase 2 retries after a transient `SQLITE_BUSY` before the store error is reported.
const MAX_TRANSIENT_STORE_RETRIES: u32 = 8;

/// `true` for lock-contention errors of a WAL `SQLite` store that a retry resolves.
fn is_transient_store_error(e: &StoreError) -> bool {
    is_sqlite_busy(e)
}

/// `true` when `e` reports `SQLite` lock contention (`SQLITE_BUSY` / `SQLITE_LOCKED`), which a
/// retry resolves.
pub(crate) fn is_sqlite_busy(e: &impl fmt::Display) -> bool {
    let message = e.to_string().to_ascii_lowercase();
    message.contains("database is locked")
        || message.contains("database table is locked")
        || message.contains("database is busy")
}

/// One repository's object store, shared by readers and the Phase 2 committer. Held only for
/// short synchronous store calls, never across an `.await` or a compiler job.
pub type SharedStore = Arc<Mutex<dyn ObjectStore>>;

/// How [`RepoCommitter::two_phase_commit`] landed a transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase2Path {
    /// `HEAD` was still `tx.base`: landed without re-running the compiler.
    FastForward,
    /// `HEAD` moved orthogonally (no written symbol, dependency target, impacted caller or
    /// touched container changed): the staged delta was applied onto `HEAD` directly.
    Orthogonal,
    /// `HEAD` overlapped; Phase 1 was re-run against `HEAD` outside the lock and passed.
    Revalidated,
}

/// Explicit conditions a two-phase commit must still satisfy at its Phase 2 CAS, checked under
/// the commit lock against the head it would land on (Model `test_gate.qnt`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitPreconditions {
    /// The base of the staged revision a queued test passed on.
    pub required_tested_snapshot: Option<String>,
    /// With a complete scope, a bounded disjoint ancestry suffix can also be accepted.
    pub tested_impact: Option<crate::TestedImpact>,
    /// GC pins the committing tx owns and the landed commit releases atomically (the engine
    /// tx's pin, #284): a refused commit keeps them.
    pub release_pins: Vec<String>,
    /// GC pins the committing tx owns that the host releases right after landing (its durable
    /// lease row's pin): never released by the commit, never worth a pinned read index.
    pub exclude_pins: Vec<String>,
}

/// Why [`CommitPreconditions`] refused a commit; nothing was written and the tx stays open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreconditionFailed {
    /// The branch moved after the passing test: landing would ship an untested merge.
    TestedSnapshotMoved {
        tested_snapshot: String,
        head_snapshot: String,
        head_commit: CommitId,
    },
}

impl CommitPreconditions {
    /// `Err` when `head_snapshot` (at `head_commit`) is not the snapshot these preconditions
    /// require the commit to land on.
    pub fn check(
        &self,
        head_commit: &CommitId,
        head_snapshot: &str,
    ) -> Result<(), PreconditionFailed> {
        match &self.required_tested_snapshot {
            Some(tested) if tested != head_snapshot => {
                Err(PreconditionFailed::TestedSnapshotMoved {
                    tested_snapshot: tested.clone(),
                    head_snapshot: head_snapshot.to_owned(),
                    head_commit: head_commit.clone(),
                })
            }
            _ => Ok(()),
        }
    }
}

/// Result of [`RepoCommitter::two_phase_commit`]. The caller's transaction stays open on every
/// outcome but `Committed` (where its owner closes it and releases its GC pin).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitOutcome {
    Committed {
        commit: Commit,
        path: Phase2Path,
        /// Phase 1 validations run (1 + auto-rebases).
        phase1_runs: u32,
        /// Non-blocking adapter advisories surfaced by `[[policy.adapter_rule]]` (`enforcement = "warn"`).
        adapter_advisory_warnings: Vec<sace_model::AdapterAdvisory>,
    },
    /// `HEAD` overlaps this tx beyond what auto-rebase may resolve: `rebase_tx` and retry.
    NeedsRebase {
        head_commit: CommitId,
        conflicting_symbols: Vec<SymbolId>,
        conflicting_containers: Vec<ContainerId>,
        reason: String,
    },
    /// The tx is invalid (on its base or after an auto-rebase onto `HEAD`).
    Rejected(CommitError),
    /// The merged post-commit `sace.toml` (#142) is invalid or names a path the result lacks,
    /// checked under the writer lock against the head the commit would land on. Nothing was
    /// written; the tx stays open.
    ConfigRefused(Vec<sace_sgp::repo_config::ConfigIssue>),
    /// The caller's [`CommitPreconditions`] do not hold at the head the commit would land on
    /// (checked under the commit lock). Nothing was written; the tx stays open.
    PreconditionFailed(PreconditionFailed),
    /// The base snapshot of a FULL-snapshot store exceeds [`RepoCommitter::with_max_symbols`]:
    /// nothing was validated or written; commit through the engine instead. Never returned by a
    /// delta store (`SqliteStore`), whose two-phase commit is `O(k)`.
    TooLarge { symbols: usize, max_symbols: usize },
}

/// What one Phase 1 run of [`RepoCommitter::two_phase_commit`] validates against.
enum CheckTarget {
    /// Full-snapshot store (`MemoryStore`): the whole snapshot.
    Full(Arc<Snapshot>),
    /// Delta store (`SqliteStore`): only the snapshot id; Phase 1 cuts its `O(k)` closure slice.
    Delta(String),
}

/// A passed Phase 1 run, matching its [`CheckTarget`].
enum Checked {
    Full(Box<CheckedTx>),
    Delta(Box<CheckedDeltaTx>),
}

/// Phase 2 outcome of either store kind ([`Phase2Outcome`] / [`Phase2DeltaOutcome`]).
enum Landing {
    ConfigRefused(Vec<sace_sgp::repo_config::ConfigIssue>),
    PreconditionFailed(PreconditionFailed),
    Landed {
        commit: Commit,
        fast_forward: bool,
        adapter_advisory_warnings: Vec<sace_model::AdapterAdvisory>,
    },
    /// Re-run Phase 1 against `next` (`HEAD`).
    Stale {
        head_commit: CommitId,
        next: CheckTarget,
    },
}

/// Per-repo 2-phase concurrent commit orchestrator.
///
/// - Phase 1 (parallel, lock-free on the DB): lease a compiler worker, re-extract staged bodies
///   and run scoped validation over `base + staged` — holding NO store or commit lock. On a
///   delta store (`SqliteStore`) [`load_reanalysis_slice_delta`] and [`load_check_slice_delta`]
///   cut `O(k)` closure slices. The SGP runtime uses independent WAL read snapshots for these
///   reads, leaving its writer available to other transactions. No full snapshot is
///   loaded for a tx on a ref with a synced `HEAD` index (e.g. `main`), whatever the repo size.
/// - Phase 2 (serialized by `commit_lock`, ~1 ms, compiler-free): [`phase2_cas_delta`] (an
///   `O(k)` delta commit; [`phase2_cas`] on a full-snapshot store) against the latest `HEAD`. Fast-forward when `HEAD == base`; orthogonal `HEAD` moves land directly;
///   overlapping moves release the lock and re-run Phase 1 on `HEAD` (up to
///   `max_auto_rebases`), then [`CommitOutcome::NeedsRebase`] — or, with
///   [`RepoCommitter::with_locked_fallback`], one final pessimistic attempt that holds the commit
///   lock across Phase 1 + Phase 2 so `HEAD` cannot move under it (guaranteed progress for
///   orthogonal work under heavy contention).
pub struct RepoCommitter {
    store: SharedStore,
    /// Shared with this repo's [`crate::group_commit::GroupCommitter`] (see
    /// [`Self::group_committer`]): only one of them moves a ref at a time.
    commit_lock: Arc<tokio::sync::Mutex<()>>,
    pool: CompilerPool,
    guard_adapter: Arc<dyn LanguageAdapter>,
    max_auto_rebases: u32,
    locked_fallback: bool,
    max_symbols: Option<usize>,
    transient_retries: std::sync::atomic::AtomicU64,
}

impl fmt::Debug for RepoCommitter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RepoCommitter")
            .field("pool", &self.pool)
            .field("max_auto_rebases", &self.max_auto_rebases)
            .finish_non_exhaustive()
    }
}

impl RepoCommitter {
    async fn lock_commit(&self) -> tokio::sync::MutexGuard<'_, ()> {
        let started = crate::request_log::now();
        let guard = self.commit_lock.lock().await;
        self.pool.log_wait("repo_commit_lock", started);
        guard
    }
    /// Auto-rebase + Phase 1 re-runs before [`CommitOutcome::NeedsRebase`].
    pub const DEFAULT_MAX_AUTO_REBASES: u32 = 2;

    /// `guard_adapter` answers Phase 2's cheap `impacted` queries; give it its own adapter
    /// instance so Phase 2 never waits behind a Phase 1 compile on a pooled worker.
    pub fn new(
        store: SharedStore,
        pool: CompilerPool,
        guard_adapter: Arc<dyn LanguageAdapter>,
    ) -> Self {
        Self {
            store,
            commit_lock: Arc::new(tokio::sync::Mutex::new(())),
            pool,
            guard_adapter,
            max_auto_rebases: Self::DEFAULT_MAX_AUTO_REBASES,
            locked_fallback: false,
            max_symbols: None,
            transient_retries: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// On a FULL-snapshot store only (`MemoryStore`), decline ([`CommitOutcome::TooLarge`]) txs
    /// whose base snapshot holds more than `max_symbols` symbols: there Phase 1 / Phase 2 cost
    /// O(n) per commit. Ignored on a delta store (`SqliteStore`), where every phase is O(k).
    pub fn with_max_symbols(mut self, max_symbols: Option<usize>) -> Self {
        self.max_symbols = max_symbols;
        self
    }

    /// Phase 2 attempts retried after a transient `SQLITE_BUSY` (lifetime total).
    pub fn transient_store_retries(&self) -> u64 {
        self.transient_retries.load(Ordering::Relaxed)
    }

    pub fn with_max_auto_rebases(mut self, max_auto_rebases: u32) -> Self {
        self.max_auto_rebases = max_auto_rebases;
        self
    }

    /// After `max_auto_rebases` optimistic re-runs, make ONE last attempt with Phase 1 + Phase 2
    /// both under the commit lock (instead of [`CommitOutcome::NeedsRebase`]). Optimistic
    /// Phase 1 can starve when `HEAD` keeps moving faster than a busy pool validates; the locked
    /// attempt always sees a `HEAD` no other committer of this repo can move.
    pub fn with_locked_fallback(mut self, enabled: bool) -> Self {
        self.locked_fallback = enabled;
        self
    }

    pub fn pool(&self) -> &CompilerPool {
        &self.pool
    }

    pub fn store(&self) -> &SharedStore {
        &self.store
    }

    /// A pre-commit bisecting group committer for this repo (`models/group_commit_bisect.qnt`):
    /// same store, validates on the same compiler pool, and shares this committer's commit lock
    /// so group batches and two-phase commits never move a ref concurrently.
    pub fn group_committer(
        &self,
        config: crate::group_commit::GroupCommitConfig,
    ) -> crate::group_commit::GroupCommitter {
        crate::group_commit::GroupCommitter::with_parts(
            Arc::clone(&self.store),
            Arc::clone(&self.guard_adapter),
            Some(self.pool.clone()),
            Arc::clone(&self.commit_lock),
            config,
        )
    }

    /// Run one short synchronous store call under the store mutex.
    fn with_store<T>(
        &self,
        f: impl FnOnce(&mut dyn ObjectStore) -> T,
    ) -> Result<T, CompilerPoolError> {
        let started = crate::request_log::now();
        let mut guard = self
            .store
            .lock()
            .map_err(|_| CompilerPoolError::StorePoisoned)?;
        self.pool.log_wait("repo_store_lock", started);
        Ok(f(&mut *guard))
    }

    fn head_of(&self, tx: &TxHandle) -> Result<CommitId, CompilerPoolError> {
        Ok(self
            .with_store(|s| s.get_ref(&tx.target_ref))?
            .map_err(CommitError::from)?)
    }

    /// Snapshot at `tx.target_ref`'s current `HEAD`.
    fn head_snapshot_of(&self, tx: &TxHandle) -> Result<Snapshot, CompilerPoolError> {
        Ok(self
            .with_store(|s| {
                let head = s.get_ref(&tx.target_ref)?;
                let commit = s.get_commit(&head)?;
                s.get_snapshot(&commit.snapshot_id)
            })?
            .map_err(CommitError::from)?)
    }

    /// Commit `tx` with the 2-phase concurrent protocol (see [`RepoCommitter`]). `tx` itself is
    /// never consumed: on anything but `Committed` it stays open for `rebase_tx` / retry.
    pub async fn two_phase_commit(
        &self,
        tx: &TxHandle,
        meta: &CommitMeta,
    ) -> Result<CommitOutcome, CompilerPoolError> {
        self.two_phase_commit_mode(tx, meta, false, None, &CommitPreconditions::default())
            .await
    }

    /// [`Self::two_phase_commit`] for a caller already on a blocking thread (the SGP backend
    /// runs inside `spawn_blocking`): drives the protocol with `runtime.block_on` and runs each
    /// Phase 1 job inline on the calling thread (still bounded by the pool's worker permits and
    /// `max_queue_depth`), and takes the commit lock without an executor hop.
    ///
    /// Must NOT be called from an async task (`block_on` would panic).
    pub fn two_phase_commit_blocking(
        &self,
        runtime: &tokio::runtime::Handle,
        tx: &TxHandle,
        meta: &CommitMeta,
    ) -> Result<CommitOutcome, CompilerPoolError> {
        runtime.block_on(self.two_phase_commit_mode(
            tx,
            meta,
            true,
            None,
            &CommitPreconditions::default(),
        ))
    }

    /// Evaluate the authenticated caller's policy and `preconditions` under the Phase 2 writer
    /// lock.
    pub(crate) fn two_phase_commit_scoped(
        &self,
        runtime: &tokio::runtime::Handle,
        tx: &TxHandle,
        meta: &CommitMeta,
        policy: (
            &sace_model::policy::CallerPolicyScope,
            &crate::registry::RepoEntry,
        ),
        preconditions: &CommitPreconditions,
    ) -> Result<CommitOutcome, CompilerPoolError> {
        runtime.block_on(self.two_phase_commit_mode(tx, meta, true, Some(policy), preconditions))
    }

    /// What a locked re-validation checks against: `HEAD`'s snapshot id on a delta store (Phase 1
    /// cuts its `O(k)` slice), else the full `HEAD` snapshot.
    fn head_check_target(
        &self,
        tx: &TxHandle,
        delta: bool,
    ) -> Result<CheckTarget, CompilerPoolError> {
        if delta {
            let snapshot_id = self
                .with_store(|s| {
                    let head = s.get_ref(&tx.target_ref)?;
                    s.get_commit(&head).map(|c| c.snapshot_id)
                })?
                .map_err(CommitError::from)?;
            Ok(CheckTarget::Delta(snapshot_id))
        } else {
            Ok(CheckTarget::Full(Arc::new(self.head_snapshot_of(tx)?)))
        }
    }

    /// Phase 2 of `checked` (the caller holds the commit lock): the `O(k)` [`phase2_cas_delta`]
    /// on a delta store, else the full-snapshot [`phase2_cas`] against `base`.
    #[expect(
        clippy::too_many_arguments,
        reason = "the phase-2 inputs plus the committing tx's own pins; a struct would only rename them"
    )]
    fn phase2(
        &self,
        store: &mut dyn ObjectStore,
        tx: &TxHandle,
        base: &Snapshot,
        checked: &Checked,
        meta: &CommitMeta,
        policy: Option<(
            &sace_model::policy::CallerPolicyScope,
            Option<&std::path::Path>,
        )>,
        pins: CommitPins<'_>,
        tested_parent: Option<&CommitId>,
    ) -> Result<Landing, CommitError> {
        let adapter = self.guard_adapter.as_ref();
        let phase2_delta = |store: &mut dyn ObjectStore, checked: &CheckedDeltaTx| {
            if let Some((caller, repo_root)) = policy {
                sace_engine::commit::phase2_cas_delta_with_advisories(
                    store,
                    adapter,
                    tx,
                    checked,
                    meta,
                    caller,
                    pins,
                    |store, snapshot_id, head_commit| {
                        if let Some(expected) = tested_parent
                            && expected != head_commit
                        {
                            return Err(StoreError::CasFailed {
                                ref_name: tx.target_ref.clone(),
                                expected: Some(expected.clone()),
                                actual: Some(head_commit.clone()),
                            }
                            .into());
                        }
                        sace_sgp::SgpServer::load_commit_policy_at_snapshot(
                            store,
                            &tx.target_ref,
                            snapshot_id,
                            repo_root,
                        )
                        .map(|policy| {
                            let classify: sace_engine::policy::TestClassifier =
                                sace_sgp::runner_impact::is_test;
                            (policy, classify)
                        })
                    },
                )
            } else {
                phase2_cas_delta(store, adapter, tx, checked, meta, pins)
                    .map(|outcome| (outcome, Vec::new()))
            }
        };
        let mut full_advisory_warnings = Vec::new();
        if let (Some((caller, repo_root)), Checked::Full(checked)) = (policy, checked) {
            let head = store.get_ref(&tx.target_ref)?;
            let snapshot_id = store.get_commit(&head)?.snapshot_id;
            let repo_policy = sace_sgp::SgpServer::load_commit_policy_at_snapshot(
                store,
                &tx.target_ref,
                &snapshot_id,
                repo_root,
            )?;
            if !repo_policy.adapter_rules.is_empty()
                && checked.check_snapshot.snapshot_id != snapshot_id
            {
                let head_snapshot = store.get_snapshot(&snapshot_id)?;
                return Ok(Landing::Stale {
                    head_commit: head,
                    next: CheckTarget::Full(Arc::new(head_snapshot)),
                });
            }
            CommitEngine::check_commit_policy_with_adapter(
                store,
                tx,
                &snapshot_id,
                &checked.derived_writes,
                &repo_policy,
                caller,
                sace_sgp::runner_impact::is_test,
                Some(adapter),
            )?;
            full_advisory_warnings = checked.check_adapter_advisories(&repo_policy, adapter)?;
        }
        Ok(match checked {
            Checked::Full(checked) => match phase2_cas(store, adapter, tx, base, checked, meta)? {
                Phase2Outcome::Landed {
                    commit,
                    fast_forward,
                } => Landing::Landed {
                    commit,
                    fast_forward,
                    adapter_advisory_warnings: full_advisory_warnings,
                },
                Phase2Outcome::Stale {
                    head_commit,
                    head_snapshot,
                } => Landing::Stale {
                    head_commit,
                    next: CheckTarget::Full(Arc::new(head_snapshot)),
                },
            },
            Checked::Delta(checked) => {
                let (outcome, adapter_advisory_warnings) = phase2_delta(store, checked)?;
                match outcome {
                    Phase2DeltaOutcome::Landed {
                        commit,
                        fast_forward,
                    } => Landing::Landed {
                        commit,
                        fast_forward,
                        adapter_advisory_warnings,
                    },
                    Phase2DeltaOutcome::Stale {
                        head_commit,
                        head_snapshot_id,
                    } => Landing::Stale {
                        head_commit,
                        next: CheckTarget::Delta(head_snapshot_id),
                    },
                }
            }
        })
    }

    async fn two_phase_commit_mode(
        &self,
        tx: &TxHandle,
        meta: &CommitMeta,
        inline: bool,
        policy: Option<(
            &sace_model::policy::CallerPolicyScope,
            &crate::registry::RepoEntry,
        )>,
        preconditions: &CommitPreconditions,
    ) -> Result<CommitOutcome, CompilerPoolError> {
        /// Run one slice load in a committed WAL view, then close it before compiler validation.
        fn read_phase1_snapshot<T>(
            committer: &RepoCommitter,
            db_path: Option<&std::path::Path>,
            read: impl FnOnce(&dyn ObjectStore) -> T,
        ) -> Result<T, CompilerPoolError> {
            if let Some(path) = db_path {
                let reader = sace_store_sqlite::SqliteStore::open_status_reader(path)
                    .map_err(CommitError::from)?;
                return Ok(read(&reader));
            }
            committer.with_store(|store| read(store))
        }

        if tx.staged_len() == 0 && tx.order_touched.is_empty() {
            return Ok(CommitOutcome::Rejected(CommitError::EmptyTransaction(
                tx.tx_id,
            )));
        }
        // Delta stores (`SqliteStore`) never materialize a full snapshot: `base` is the `O(k)`
        // closure slice staged bodies are re-extracted against, Phase 1 validates an `O(k)`
        // slice of the checked snapshot and Phase 2 lands an `O(k)` delta commit. Full-snapshot
        // stores (`MemoryStore`) keep the whole base (Phase 2's write-conflict yardstick).
        let db_path = policy.map(|(_, entry)| entry.db_path.as_path());
        let policy = policy.map(|(caller, entry)| (caller, entry.repo_root.as_deref()));
        let delta = db_path.is_some() || self.with_store(|s| s.supports_delta_commit())?;
        let (base, mut check) = if delta {
            let slice = read_phase1_snapshot(self, db_path, |s| {
                load_reanalysis_slice_delta(s, self.guard_adapter.as_ref(), tx)
            })??;
            (
                Arc::new(slice),
                CheckTarget::Delta(tx.base_snapshot_id.clone()),
            )
        } else {
            let base_id = tx.base_snapshot_id.clone();
            let base = Arc::new(
                self.with_store(|s| s.get_snapshot(&base_id))?
                    .map_err(CommitError::from)?,
            );
            if let Some(max_symbols) = self.max_symbols
                && base.symbols.len() > max_symbols
            {
                return Ok(CommitOutcome::TooLarge {
                    symbols: base.symbols.len(),
                    max_symbols,
                });
            }
            let check = CheckTarget::Full(Arc::clone(&base));
            (base, check)
        };
        let mut prepared: Option<Arc<TxHandle>> = None;
        let mut phase1_runs = 0u32;
        let mut rebases = 0u32;
        let mut locked = false;
        loop {
            // The final pessimistic attempt holds the commit lock from here through Phase 2
            // and validates against the HEAD nobody else can move meanwhile.
            let held = if locked {
                let guard = self.lock_commit().await;
                check = self.head_check_target(tx, delta)?;
                Some(guard)
            } else {
                None
            };
            // Phase 1: pooled worker, NO store lock (and, optimistically, no commit lock) held.
            let mut lease = self.pool.acquire().await?;
            let reanalyzed = if let Some(p) = &prepared {
                Arc::clone(p)
            } else {
                let (b, t) = (Arc::clone(&base), tx.clone());
                match lease
                    .run_mode(inline, move |a| reanalyze_tx(a, &b, &t))
                    .await?
                {
                    Ok(t) => Arc::clone(prepared.insert(Arc::new(t))),
                    Err(e) => return Ok(CommitOutcome::Rejected(e)),
                }
            };
            let checked = match &check {
                CheckTarget::Full(snapshot) => {
                    let (c, t) = (Arc::clone(snapshot), Arc::clone(&reanalyzed));
                    lease
                        .run_mode(inline, move |a| {
                            CommitEngine::phase1_check_full(
                                a,
                                &c,
                                &t.writes,
                                &t.order_touched,
                                t.container_ops(),
                            )
                        })
                        .await?
                        .map(|c| Checked::Full(Box::new(c)))
                }
                CheckTarget::Delta(check_snap_id) => {
                    // Close the read snapshot before validating the slice on the worker.
                    let slice = read_phase1_snapshot(self, db_path, |s| {
                        load_check_slice_delta(
                            s,
                            self.guard_adapter.as_ref(),
                            &reanalyzed,
                            check_snap_id,
                        )
                    })??;
                    let t = Arc::clone(&reanalyzed);
                    lease
                        .run_mode(inline, move |a| phase1_check_delta_on_slice(a, &t, slice))
                        .await?
                        .map(|c| Checked::Delta(Box::new(c)))
                }
            };
            drop(lease);
            phase1_runs += 1;
            let checked = match checked {
                Ok(c) => c,
                Err(e) => return Ok(CommitOutcome::Rejected(e)),
            };

            // Phase 2: serialized, compiler-free CAS against the latest HEAD. A transient
            // `SQLITE_BUSY` ("database is locked", another connection of the same WAL DB won a
            // write race) is retried in place: every write before the final ref CAS is
            // content-addressed and the CAS itself rolls back on failure, so a retry can never
            // land the tx twice.
            let mut held = held;
            let mut transient = 0u32;
            let landed = loop {
                let commit_guard = match held.take() {
                    Some(guard) => guard,
                    None => self.lock_commit().await,
                };
                let landed = self.with_store(|store| {
                    // `sace.toml` (#142) on the merged view at the head this lands on, under the
                    // same lock as the CAS: no commit can change the file in between.
                    if let Err(issues) =
                        sace_sgp::repo_config::snapshot::check_commit(&*store, &reanalyzed)
                    {
                        return Ok(Landing::ConfigRefused(issues));
                    }
                    // Explicit preconditions (a passing queued test's snapshot) against the head
                    // this lands on, under the same lock as the CAS: nothing can move it between.
                    let tested_parent = if preconditions.required_tested_snapshot.is_some() {
                        let landing = store.get_ref(&reanalyzed.target_ref)?;
                        let tip_commit = store.get_commit(&landing)?;
                        if let Err(failed) = preconditions.check_with_store(store, &tip_commit) {
                            return Ok(Landing::PreconditionFailed(failed));
                        }
                        Some(landing)
                    } else {
                        None
                    };
                    let pins = CommitPins {
                        release: &preconditions.release_pins,
                        exclude: &preconditions.exclude_pins,
                    };
                    self.phase2(
                        store,
                        &reanalyzed,
                        &base,
                        &checked,
                        meta,
                        policy,
                        pins,
                        tested_parent.as_ref(),
                    )
                })?;
                match &landed {
                    Err(CommitError::Store(e))
                        if transient < MAX_TRANSIENT_STORE_RETRIES
                            && is_transient_store_error(e) =>
                    {
                        transient += 1;
                        self.transient_retries.fetch_add(1, Ordering::Relaxed);
                        if locked {
                            held = Some(commit_guard);
                        } else {
                            drop(commit_guard);
                        }
                        tokio::time::sleep(Duration::from_millis(1 << transient.min(6))).await;
                    }
                    _ => break landed,
                }
            };
            match landed {
                Ok(Landing::ConfigRefused(issues)) => {
                    return Ok(CommitOutcome::ConfigRefused(issues));
                }
                Ok(Landing::PreconditionFailed(failed)) => {
                    return Ok(CommitOutcome::PreconditionFailed(failed));
                }
                Ok(Landing::Landed {
                    commit,
                    fast_forward,
                    adapter_advisory_warnings,
                }) => {
                    let path = if rebases > 0 {
                        Phase2Path::Revalidated
                    } else if fast_forward {
                        Phase2Path::FastForward
                    } else {
                        Phase2Path::Orthogonal
                    };
                    return Ok(CommitOutcome::Committed {
                        commit,
                        path,
                        phase1_runs,
                        adapter_advisory_warnings,
                    });
                }
                Ok(Landing::Stale { head_commit, next }) => {
                    if rebases >= self.max_auto_rebases {
                        if self.locked_fallback && !locked {
                            locked = true;
                            rebases += 1;
                            continue;
                        }
                        return Ok(CommitOutcome::NeedsRebase {
                            head_commit,
                            conflicting_symbols: Vec::new(),
                            conflicting_containers: Vec::new(),
                            reason: format!(
                                "HEAD changed a dependency, impacted caller or container of this tx ({rebases} auto-rebases tried)"
                            ),
                        });
                    }
                    rebases += 1;
                    check = next;
                }
                Err(CommitError::WriteConflict(ids)) => {
                    return Ok(CommitOutcome::NeedsRebase {
                        head_commit: self.head_of(tx)?,
                        conflicting_symbols: ids,
                        conflicting_containers: Vec::new(),
                        reason: "written symbols were concurrently modified on HEAD".into(),
                    });
                }
                Err(CommitError::ContainerConflict(ids)) => {
                    return Ok(CommitOutcome::NeedsRebase {
                        head_commit: self.head_of(tx)?,
                        conflicting_symbols: Vec::new(),
                        conflicting_containers: ids,
                        reason: "touched containers were concurrently changed on HEAD".into(),
                    });
                }
                Err(CommitError::Store(StoreError::CasFailed { .. })) => {
                    return Ok(CommitOutcome::NeedsRebase {
                        head_commit: self.head_of(tx)?,
                        conflicting_symbols: Vec::new(),
                        conflicting_containers: Vec::new(),
                        reason: "ref moved outside this repo's commit lock".into(),
                    });
                }
                Err(e @ CommitError::Store(_)) => return Err(CompilerPoolError::Commit(e)),
                Err(e) => return Ok(CommitOutcome::Rejected(e)),
            }
        }
    }
}

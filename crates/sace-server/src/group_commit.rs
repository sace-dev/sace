//! Pre-commit bisecting group commit (issues #98, #102).
//!
//! Implements `models/group_commit_bisect.qnt` (Model 28) and `proofs/SACE/GroupCommitBisect.lean`
//! with parallel wave bisection across compiler-pool worker slots and bounded failover retry on
//! transient worker crashes/timeouts:
//!
//! - `formBatch`: the MVCC pre-filter picks up to `max_batch_size` pending txs whose write sets are
//!   pairwise disjoint and none of which is stale (no symbol it writes moved on `HEAD` since its
//!   base: `phase2_cas` guard 1). A stale tx is answered `NeedsRebase`; a tx overlapping an earlier
//!   member waits for the next batch (and is then stale if that member landed), so two writes to
//!   one symbol are never merged and no update is ever lost.
//! - `process`: ONE validation pass ([`CommitEngine::phase1_check_full`], i.e. one scoped
//!   `validate_scoped` over the union of every touched symbol) runs on the EPHEMERAL snapshot
//!   `HEAD + batch`; `HEAD` does not move while it runs.
//!   - green: every tx gets its own commit record (its own agent, `CommitMeta`, seq and commit id,
//!     in one linear parent chain) and the ref moves ONCE, `HEAD -> tip` by CAS, so no unvalidated
//!     prefix of the batch is ever published (intermediate chain commits are validated as the
//!     union, exactly as Model 28 lands a batch atomically);
//!   - red, one tx: it is rejected with the pass's exact diagnostics;
//!   - red, `n >= 2`: bisect at `n / 2`; when a multi-worker [`CompilerPool`] is attached, sibling
//!     sub-batches in the bisection frontier validate concurrently against the current `HEAD`, and
//!     any green sibling whose peer moved `HEAD` is re-validated against the new `HEAD` before
//!     landing, catching hidden pairwise conflicts `(a, b)` split across halves;
//!   - transient worker crash/timeout/outage: retried on another worker slot up to a bounded retry
//!     limit (`max_worker_retries`); if retries are exhausted, fails closed with
//!     [`GroupTxOutcome::Unavailable`] without bisecting or corrupting repository state.
//!
//! A batch of `K` txs costs at most `2K - 1` deterministic passes (`bisect_passes`), and exactly
//! one when green. Group commit runs on both full-snapshot stores (`MemoryStore`) and delta
//! stores (`SqliteStore`, via `load_check_slice_delta` + `phase2_cas_delta`); Heavy commits
//! (manifests or >3 packages), container operations, and order changes are answered `Ineligible`
//! and keep using the `O(k)` two-phase path ([`crate::compiler_pool::RepoCommitter::two_phase_commit`]).

use crate::compiler_pool::{CompilerPool, CompilerPoolError, SharedStore};
use sace_engine::commit::apply_overlay_full;
use sace_engine::{CommitError, CommitMeta, LanguageAdapter, ObjectStore, StoreError, TxHandle};
use sace_model::{Commit, CommitId, Diagnostic, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write as _};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::oneshot;

mod bisect;
mod failover;

pub use failover::{TransientFaultKind, ValidationFault, classify_commit_error};

/// Default `--group-commit-window-ms`: `0` arms no batching timer, so a lone commit never waits
/// (zero light-load lag); submissions that queue up behind a running batch still group into the
/// next one.
pub const DEFAULT_GROUP_COMMIT_WINDOW_MS: u64 = 0;

/// Default `--group-commit-max-batch` (`K` of Model 28).
pub const DEFAULT_GROUP_COMMIT_MAX_BATCH: usize = 16;

/// Default bounded failover retry limit when a [`CompilerPool`] worker crashes, times out, or
/// reports [`VALIDATOR_UNAVAILABLE_SYMBOL_ID`].
pub const DEFAULT_GROUP_COMMIT_MAX_WORKER_RETRIES: usize = 2;

/// `Diagnostic::symbol_id` a validator reports when it could not run at all (e.g. every remote
/// compiler worker is unreachable). A failed pass made only of such diagnostics is an outage, not
/// a verdict: after bounded failover retries are exhausted, the group committer stops with
/// [`GroupTxOutcome::Unavailable`] instead of bisecting valid txs into rejections.
pub const VALIDATOR_UNAVAILABLE_SYMBOL_ID: &str = "sace:validator-unavailable";

/// `true` when `diagnostics` is a validator outage (see [`VALIDATOR_UNAVAILABLE_SYMBOL_ID`]).
#[must_use]
pub fn is_validator_unavailable(diagnostics: &[Diagnostic]) -> bool {
    !diagnostics.is_empty()
        && diagnostics
            .iter()
            .all(|d| d.symbol_id == VALIDATOR_UNAVAILABLE_SYMBOL_ID)
}

/// Group-commit tuning (`serve --group-commit-window-ms` / `--group-commit-max-batch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GroupCommitConfig {
    /// How long the drainer waits for more submissions before forming a batch (`0` = never).
    pub window_ms: u64,
    /// Maximum txs per batch (`K`; values below 1 behave as 1).
    pub max_batch_size: usize,
}

impl Default for GroupCommitConfig {
    fn default() -> Self {
        Self {
            window_ms: DEFAULT_GROUP_COMMIT_WINDOW_MS,
            max_batch_size: DEFAULT_GROUP_COMMIT_MAX_BATCH,
        }
    }
}

/// Lock-free group-commit counters (rendered by [`GroupCommitMetrics::render_prometheus`]).
#[derive(Debug, Default)]
pub struct GroupCommitMetrics {
    /// Batches formed by the MVCC pre-filter (`sace_group_commit_batches_total`).
    pub batches_total: AtomicU64,
    /// Failed passes over `>= 2` txs that were split (`sace_group_commit_bisects_total`).
    pub bisects_total: AtomicU64,
    /// Validation passes run (`sace_group_commit_validation_passes_total`).
    pub validation_passes_total: AtomicU64,
    /// Passes saved against validating every decided tx alone
    /// (`sace_group_commit_validation_passes_saved`).
    pub validation_passes_saved: AtomicU64,
    /// Txs landed by group commit (`sace_group_commit_committed_total`).
    pub committed_total: AtomicU64,
    /// Txs rejected by a validation pass (`sace_group_commit_rejected_total`).
    pub rejected_total: AtomicU64,
    /// Worker failover retries after transient crash/timeout/unavailable faults
    /// (`sace_group_commit_worker_retries_total`).
    pub worker_retries_total: AtomicU64,
    /// Failover runs that exhausted retries and failed closed
    /// (`sace_group_commit_worker_failovers_exhausted_total`).
    pub worker_failovers_exhausted_total: AtomicU64,
    /// Parallel bisection waves with `>= 2` concurrent sub-batch validations
    /// (`sace_group_commit_parallel_bisect_waves_total`).
    pub parallel_bisect_waves_total: AtomicU64,
}

impl GroupCommitMetrics {
    fn record(&self, report: &GroupCommitReport) {
        let add = |metric: &AtomicU64, n: u64| metric.fetch_add(n, Ordering::Relaxed);
        add(&self.batches_total, report.batches);
        add(&self.bisects_total, report.bisects);
        add(&self.validation_passes_total, report.validation_passes);
        add(
            &self.validation_passes_saved,
            report.validation_passes_saved(),
        );
        add(&self.worker_retries_total, report.worker_retries);
        add(
            &self.worker_failovers_exhausted_total,
            report.worker_failovers_exhausted,
        );
        add(
            &self.parallel_bisect_waves_total,
            report.parallel_bisect_waves,
        );
        let count = |pred: fn(&GroupTxOutcome) -> bool| {
            u64::try_from(report.outcomes.iter().filter(|(_, o)| pred(o)).count())
                .unwrap_or(u64::MAX)
        };
        add(
            &self.committed_total,
            count(|o| matches!(o, GroupTxOutcome::Committed { .. })),
        );
        add(
            &self.rejected_total,
            count(|o| matches!(o, GroupTxOutcome::Rejected(_))),
        );
    }

    /// Prometheus text exposition of every counter.
    #[must_use]
    pub fn render_prometheus(&self) -> String {
        let rows: [(&str, &str, &AtomicU64); 9] = [
            (
                "sace_group_commit_batches_total",
                "Group-commit batches formed by the MVCC pre-filter.",
                &self.batches_total,
            ),
            (
                "sace_group_commit_bisects_total",
                "Failed group-commit passes split in half.",
                &self.bisects_total,
            ),
            (
                "sace_group_commit_validation_passes_total",
                "Group-commit validation passes run.",
                &self.validation_passes_total,
            ),
            (
                "sace_group_commit_validation_passes_saved",
                "Validation passes saved against one pass per transaction.",
                &self.validation_passes_saved,
            ),
            (
                "sace_group_commit_committed_total",
                "Transactions landed by group commit.",
                &self.committed_total,
            ),
            (
                "sace_group_commit_rejected_total",
                "Transactions rejected by a group-commit validation pass.",
                &self.rejected_total,
            ),
            (
                "sace_group_commit_worker_retries_total",
                "Failover retries after transient worker crash, timeout, or outage.",
                &self.worker_retries_total,
            ),
            (
                "sace_group_commit_worker_failovers_exhausted_total",
                "Group-commit runs that exhausted worker retries and failed closed.",
                &self.worker_failovers_exhausted_total,
            ),
            (
                "sace_group_commit_parallel_bisect_waves_total",
                "Bisection waves validating two or more sub-batches concurrently.",
                &self.parallel_bisect_waves_total,
            ),
        ];
        let mut out = String::new();
        for (name, help, value) in rows {
            // Writing into a `String` never fails.
            let _ = writeln!(
                out,
                "# HELP {name} {help}\n# TYPE {name} counter\n{name} {}",
                value.load(Ordering::Relaxed)
            );
        }
        out
    }
}

/// One submitted transaction and the metadata its own commit record carries.
#[derive(Debug, Clone)]
pub struct PendingCommit {
    pub tx: TxHandle,
    pub meta: CommitMeta,
}

/// What group commit did with one transaction. Only `Committed` closes it; on every other outcome
/// the caller's tx stays open (`rebase_tx` / fix / retry, or the two-phase path).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupTxOutcome {
    /// Landed on the ref as its own commit record.
    Committed { commit: Commit },
    /// A validation pass over this tx alone (or its re-analysis) failed: the exact error.
    Rejected(CommitError),
    /// A symbol it writes moved on `HEAD` since its base (or the ref moved outside the commit
    /// lock): `rebase_tx` and resubmit. Never merged over the unseen write.
    NeedsRebase {
        head_commit: CommitId,
        conflicting_symbols: Vec<SymbolId>,
        reason: String,
    },
    /// Not group-committable (delta store, container operations, order changes): commit it
    /// through [`crate::compiler_pool::RepoCommitter::two_phase_commit`].
    Ineligible { reason: String },
    /// The validator could not run (see [`VALIDATOR_UNAVAILABLE_SYMBOL_ID`]); nothing changed,
    /// retry later.
    Unavailable { reason: String },
}

/// Result of one [`GroupCommitter::commit_batch`] or [`GroupCommitter::commit_batch_async`] run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupCommitReport {
    /// One `(tx_id, outcome)` per submitted tx, in submission order.
    pub outcomes: Vec<(u64, GroupTxOutcome)>,
    /// Batches formed by the pre-filter.
    pub batches: u64,
    /// Validation passes run (each is ONE `validate_scoped` over a whole (sub-)batch).
    pub validation_passes: u64,
    /// Failed passes over `>= 2` txs that were split in half.
    pub bisects: u64,
    /// Txs whose fate a validation pass decided (landed, or rejected as a singleton).
    pub validated_txs: u64,
    /// Every `HEAD` this run published, in order: ONE ref move per green (sub-)batch.
    pub published_heads: Vec<CommitId>,
    /// Failover retries executed after transient worker crash/timeout/unavailable faults.
    pub worker_retries: u64,
    /// Failover waves/runs where retries were exhausted and group commit failed closed.
    pub worker_failovers_exhausted: u64,
    /// Bisection waves that validated `>= 2` sub-batches concurrently across worker slots.
    pub parallel_bisect_waves: u64,
    /// Peak number of sub-batch validations dispatched concurrently in a single wave.
    pub max_concurrent_validations: u64,
}

impl GroupCommitReport {
    /// The outcome of `tx_id`, if it was part of this run.
    #[must_use]
    pub fn outcome(&self, tx_id: u64) -> Option<&GroupTxOutcome> {
        self.outcomes
            .iter()
            .find(|(id, _)| *id == tx_id)
            .map(|(_, o)| o)
    }

    /// Passes saved against validating every decided tx alone (`validated_txs - passes`).
    #[must_use]
    pub fn validation_passes_saved(&self) -> u64 {
        self.validated_txs.saturating_sub(self.validation_passes)
    }
}

/// A batch member after re-analysis against `HEAD`, with its submission index.
pub(super) struct Prepared {
    pub(super) index: usize,
    pub(super) tx: TxHandle,
    pub(super) meta: CommitMeta,
}

/// How landing a green (sub-)batch ended.
pub(super) enum Landing {
    /// The chain is stored and the ref moved `HEAD -> tip` (one commit per tx, in order).
    Published { commits: Vec<Commit>, tip: CommitId },
    /// Per-tx derived writes or batch pre-checks did not decompose cleanly: split and bisect.
    Undecomposable,
    /// Single-tx pre-check or Phase 2 deterministic failure.
    Rejected(CommitError),
    /// The ref moved outside the commit lock: nothing was published.
    RefMoved { head_commit: CommitId },
}

/// Mutable state of one group-commit run.
pub(super) struct RunState {
    outcomes: Vec<Option<GroupTxOutcome>>,
    pub(super) report: GroupCommitReport,
    /// Set once retries are exhausted on a validator outage: later batches are not validated.
    pub(super) validator_down: Option<String>,
    /// Worker pool slots that recently suffered a transient crash/timeout/outage in this run.
    pub(super) suspect_slots: BTreeSet<usize>,
}

impl RunState {
    pub(super) fn new(len: usize) -> Self {
        Self {
            outcomes: vec![None; len],
            report: GroupCommitReport::default(),
            validator_down: None,
            suspect_slots: BTreeSet::new(),
        }
    }

    pub(super) fn decide(&mut self, index: usize, outcome: GroupTxOutcome) {
        if let Some(slot) = self.outcomes.get_mut(index) {
            *slot = Some(outcome);
        }
    }

    // @sace-calls mark_validator_down
    pub(super) fn mark_validator_down(&mut self, reason: String) {
        if self.validator_down.is_none() {
            self.report.worker_failovers_exhausted += 1;
            self.validator_down = Some(reason);
        }
    }

    pub(super) fn finish(self, pending: Vec<PendingCommit>) -> GroupCommitReport {
        let mut report = self.report;
        report.outcomes = pending
            .into_iter()
            .zip(self.outcomes)
            .map(|(p, o)| {
                let outcome = o.unwrap_or_else(|| GroupTxOutcome::Unavailable {
                    reason: "not processed by this group-commit run".into(),
                });
                (p.tx.tx_id, outcome)
            })
            .collect();
        report
    }
}

/// Why `tx` cannot be group-committed (`None` = eligible).
pub(super) fn ineligible_reason(
    tx: &TxHandle,
    compile_class: crate::scheduler::CompileClass,
) -> Option<String> {
    if !tx.container_writes.is_empty() || !tx.deleted_containers.is_empty() {
        Some("container operations: commit through the two-phase path".into())
    } else if !tx.order_touched.is_empty() {
        Some("container order changes: commit through the two-phase path".into())
    } else if compile_class == crate::scheduler::CompileClass::Heavy {
        Some("heavy commit (manifests or >3 packages): commit isolated on two-phase path".into())
    } else {
        None
    }
}

/// `true` when the per-tx derived writes computed along the chain (`chain`: id -> contract hash)
/// are exactly the union pass's derived writes.
pub(super) fn derived_matches(
    chain: &BTreeMap<SymbolId, String>,
    union: &BTreeMap<SymbolId, SymbolVersion>,
) -> bool {
    chain.len() == union.len()
        && union
            .iter()
            .all(|(id, sv)| chain.get(id) == Some(&sv.contract.contract_hash))
}

/// One submission waiting for the drainer.
struct Waiter {
    pending: PendingCommit,
    reply: oneshot::Sender<Result<GroupTxOutcome, CompilerPoolError>>,
}

/// Submissions not yet picked up by the drainer, and whether a drainer task is running.
#[derive(Default)]
struct SubmitQueue {
    waiters: Vec<Waiter>,
    draining: bool,
}

/// Per-repo pre-commit bisecting group committer (see the module docs).
///
/// [`Self::commit_batch`] is the synchronous core (the caller serializes it per ref, e.g. under the
/// repo's commit lock); [`Self::commit_batch_async`] and [`Self::submit`] use the attached
/// [`CompilerPool`] for parallel wave bisection and automatic failover retry across worker slots.
pub struct GroupCommitter {
    store: SharedStore,
    /// Validator used when no compiler pool is attached (and for local re-analysis/derived checks).
    adapter: Arc<dyn LanguageAdapter>,
    pool: Option<CompilerPool>,
    /// Shared with the repo's [`crate::compiler_pool::RepoCommitter`] so the two never move a
    /// ref concurrently.
    commit_lock: Arc<tokio::sync::Mutex<()>>,
    config: GroupCommitConfig,
    /// Optional explicit override for failover retries; defaults to
    /// [`DEFAULT_GROUP_COMMIT_MAX_WORKER_RETRIES`] when pooled and `0` when unpooled.
    max_worker_retries: Option<usize>,
    /// Optional per-attempt timeout enforced on async validation passes.
    worker_timeout: Option<Duration>,
    /// Whether parallel bisection across multiple pool slots is enabled (default `true`).
    parallel_bisect: bool,
    metrics: Arc<GroupCommitMetrics>,
    queue: Mutex<SubmitQueue>,
}

impl fmt::Debug for GroupCommitter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GroupCommitter")
            .field("config", &self.config)
            .field("metrics", &self.metrics)
            .field("pooled", &self.pool.is_some())
            .field("max_worker_retries", &self.max_worker_retries())
            .field("worker_timeout", &self.worker_timeout)
            .field("parallel_bisect", &self.parallel_bisect_enabled())
            .finish_non_exhaustive()
    }
}

impl GroupCommitter {
    /// A standalone committer over `store` validating with `adapter` (own commit lock, no pool).
    pub fn new(
        store: SharedStore,
        adapter: Arc<dyn LanguageAdapter>,
        config: GroupCommitConfig,
    ) -> Self {
        Self::with_parts(
            store,
            adapter,
            None,
            Arc::new(tokio::sync::Mutex::new(())),
            config,
        )
    }

    /// A committer sharing `commit_lock` (and validating on `pool` when given) with an existing
    /// repo committer. `config.max_batch_size` is clamped to at least 1.
    pub fn with_parts(
        store: SharedStore,
        adapter: Arc<dyn LanguageAdapter>,
        pool: Option<CompilerPool>,
        commit_lock: Arc<tokio::sync::Mutex<()>>,
        config: GroupCommitConfig,
    ) -> Self {
        Self {
            store,
            adapter,
            pool,
            commit_lock,
            config: GroupCommitConfig {
                max_batch_size: config.max_batch_size.max(1),
                ..config
            },
            max_worker_retries: None,
            worker_timeout: None,
            parallel_bisect: true,
            metrics: Arc::new(GroupCommitMetrics::default()),
            queue: Mutex::new(SubmitQueue::default()),
        }
    }

    /// Override the maximum number of failover retries per validation pass on transient worker
    /// crash/timeout/unavailable errors.
    #[must_use]
    pub fn with_max_worker_retries(mut self, max_retries: usize) -> Self {
        self.max_worker_retries = Some(max_retries);
        self
    }

    /// Enforce a per-attempt timeout on async validation passes; timed-out attempts trigger
    /// failover retry on another worker slot.
    #[must_use]
    pub fn with_worker_timeout(mut self, timeout: Duration) -> Self {
        self.worker_timeout = Some(timeout);
        self
    }

    /// Enable or disable concurrent bisection across [`CompilerPool`] worker slots.
    #[must_use]
    pub fn with_parallel_bisect(mut self, enabled: bool) -> Self {
        self.parallel_bisect = enabled;
        self
    }

    #[must_use]
    pub fn config(&self) -> GroupCommitConfig {
        self.config
    }

    /// Effective bounded retry limit for transient worker failures.
    #[must_use]
    pub fn max_worker_retries(&self) -> usize {
        self.max_worker_retries.unwrap_or_else(|| {
            if self.pool.is_some() {
                DEFAULT_GROUP_COMMIT_MAX_WORKER_RETRIES
            } else {
                0
            }
        })
    }

    /// `true` when this committer will dispatch sibling bisection halves concurrently.
    #[must_use]
    pub fn parallel_bisect_enabled(&self) -> bool {
        self.parallel_slots() > 1
    }

    /// Maximum sub-batches validated concurrently in one bisection wave.
    // @sace-calls parallel_slots
    pub(super) fn parallel_slots(&self) -> usize {
        if !self.parallel_bisect {
            return 1;
        }
        self.pool
            .as_ref()
            .map_or(1, |pool| pool.max_workers().max(1))
    }

    #[must_use]
    pub fn metrics(&self) -> &Arc<GroupCommitMetrics> {
        &self.metrics
    }

    /// Run one short synchronous store call under the store mutex.
    pub(super) fn with_store<T>(
        &self,
        f: impl FnOnce(&mut dyn ObjectStore) -> T,
    ) -> Result<T, CompilerPoolError> {
        let mut guard = self
            .store
            .lock()
            .map_err(|_| CompilerPoolError::StorePoisoned)?;
        Ok(f(&mut *guard))
    }

    /// `HEAD` of `target_ref`: commit id, commit record and full snapshot.
    pub(super) fn load_head(
        &self,
        target_ref: &str,
    ) -> Result<(CommitId, Commit, Snapshot), CompilerPoolError> {
        Ok(self
            .with_store(|s| -> Result<_, StoreError> {
                let cid = s.get_ref(target_ref)?;
                let commit = s.get_commit(&cid)?;
                let snapshot = s.get_snapshot(&commit.snapshot_id)?;
                Ok((cid, commit, snapshot))
            })?
            .map_err(CommitError::from)?)
    }

    /// Symbols `tx` writes whose version on `head` differs from `tx.base` (`phase2_cas` guard 1,
    /// a concurrent create included): non-empty means stale.
    pub(super) fn stale_symbols(
        &self,
        tx: &TxHandle,
        head: &Snapshot,
    ) -> Result<Vec<SymbolId>, CompilerPoolError> {
        let ids: BTreeSet<SymbolId> = tx.writes.keys().cloned().collect();
        let base = self
            .with_store(|s| s.get_symbols_in_snapshot(&tx.base_snapshot_id, &ids))?
            .map_err(CommitError::from)?;
        Ok(ids
            .into_iter()
            .filter(|id| {
                let base_ver = base.get(id).map_or(0, |sv| sv.sym_ver);
                let head_ver = head.symbols.get(id).map_or(0, |sv| sv.sym_ver);
                base_ver != head_ver
            })
            .collect())
    }

    /// Group-commit `pending` (synchronous core; the caller serializes calls per ref): batches
    /// are formed per target ref by the MVCC pre-filter and each is validated in one pass, then
    /// landed or bisected (see the module docs). Every tx gets exactly one outcome.
    // @sace-calls land_chain
    // @sace-calls with_store
    // @sace-calls load_head
    // @sace-calls stale_symbols
    // @sace-calls ineligible_reason
    // @sace-calls decide
    // @sace-calls new
    // @sace-calls finish
    pub fn commit_batch(
        &self,
        adapter: &dyn LanguageAdapter,
        pending: Vec<PendingCommit>,
    ) -> Result<GroupCommitReport, CompilerPoolError> {
        let mut run = RunState::new(pending.len());
        let by_ref = self.partition_pending(&pending, &mut run)?;
        for (target_ref, indices) in by_ref {
            self.commit_ref(adapter, &target_ref, indices, &pending, &mut run)?;
        }
        let report = run.finish(pending);
        self.metrics.record(&report);
        Ok(report)
    }

    /// Group-commit `pending` asynchronously under the repo's shared commit lock, bisecting
    /// failing batches concurrently across [`CompilerPool`] slots and failing over transient
    /// worker crashes/timeouts up to [`Self::max_worker_retries`].
    pub async fn commit_batch_async(
        self: &Arc<Self>,
        pending: Vec<PendingCommit>,
    ) -> Result<GroupCommitReport, CompilerPoolError> {
        let _commit_guard = self.commit_lock.lock().await;
        self.commit_batch_with_pool(pending).await
    }

    /// Land a green `batch` validated against `head`: build one commit per tx on a linear chain
    /// (each exactly like `phase2_cas`'s landing block: provisional snapshot, commit, stamped
    /// snapshot; `new_ver = seq`; the tx's own agent and `CommitMeta`), then store the chain and
    /// move the ref ONCE `HEAD -> tip` by CAS, all under one store-lock hold.
    pub(super) fn land_chain(
        &self,
        adapter: &dyn LanguageAdapter,
        target_ref: &str,
        head: (&CommitId, &Commit, &Snapshot),
        batch: &[Prepared],
        union_derived: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> Result<Landing, CompilerPoolError> {
        let (head_cid, head_commit, head_snap) = head;
        let mut chain: Vec<(Snapshot, Commit)> = Vec::with_capacity(batch.len());
        let mut chain_derived: BTreeMap<SymbolId, String> = BTreeMap::new();
        let mut parent = head_cid.clone();
        let mut seq = head_commit.seq;
        for p in batch {
            let current = chain.last().map_or(head_snap, |(snap, _)| snap);
            let derived = adapter.compute_derived_writes(current, &p.tx.writes);
            chain_derived.extend(
                derived
                    .iter()
                    .map(|(id, sv)| (id.clone(), sv.contract.contract_hash.clone())),
            );
            seq += 1;
            let written: BTreeSet<SymbolId> =
                p.tx.writes.keys().chain(derived.keys()).cloned().collect();
            let provisional = apply_overlay_full(
                current,
                &p.tx.writes,
                &derived,
                p.tx.container_ops(),
                &p.tx.order_touched,
                seq,
                None,
            );
            let provisional_commit = Commit::new(
                vec![parent.clone()],
                provisional.snapshot_id.clone(),
                p.tx.agent_id.clone(),
                seq,
                written,
            )
            .with_meta(p.meta.message.clone(), p.meta.timestamp_ms);
            let stamped = apply_overlay_full(
                current,
                &p.tx.writes,
                &derived,
                p.tx.container_ops(),
                &p.tx.order_touched,
                seq,
                Some(provisional_commit.commit_id.as_str()),
            );
            let commit = Commit {
                snapshot_id: stamped.snapshot_id.clone(),
                ..provisional_commit
            };
            parent.clone_from(&commit.commit_id);
            chain.push((stamped, commit));
        }
        if !derived_matches(&chain_derived, union_derived) {
            return Ok(Landing::Undecomposable);
        }
        Ok(self
            .with_store(|s| -> Result<Landing, StoreError> {
                let mut commits = Vec::with_capacity(chain.len());
                for (snapshot, commit) in chain {
                    let snapshot_id = s.put_snapshot(snapshot)?;
                    let stored = Commit {
                        snapshot_id,
                        ..commit
                    };
                    let cid = s.put_commit(stored.clone())?;
                    if cid != stored.commit_id {
                        return Err(StoreError::Backend(format!(
                            "group commit chain broke: stored commit id {cid} != {}",
                            stored.commit_id
                        )));
                    }
                    commits.push(stored);
                }
                let Some(tip) = commits.last().map(|c| c.commit_id.clone()) else {
                    return Ok(Landing::Undecomposable);
                };
                match s.cas_ref(target_ref, Some(head_cid.as_str()), tip.clone()) {
                    Ok(()) => Ok(Landing::Published { commits, tip }),
                    Err(StoreError::CasFailed { actual, .. }) => Ok(Landing::RefMoved {
                        head_commit: actual.unwrap_or_default(),
                    }),
                    Err(e) => Err(e),
                }
            })?
            .map_err(CommitError::from)?)
    }

    /// Submit one tx for group commit and wait for its outcome. Concurrent submissions that
    /// arrive while a batch runs (or within `window_ms`) are grouped into the next batch. The
    /// batch runs on a spawned drainer task, so a cancelled submitter never strands its peers.
    pub async fn submit(
        self: &Arc<Self>,
        tx: TxHandle,
        meta: CommitMeta,
    ) -> Result<GroupTxOutcome, CompilerPoolError> {
        let (reply, outcome) = oneshot::channel();
        let spawn_drainer = {
            let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            queue.waiters.push(Waiter {
                pending: PendingCommit { tx, meta },
                reply,
            });
            !std::mem::replace(&mut queue.draining, true)
        };
        if spawn_drainer {
            tokio::spawn(Arc::clone(self).drain());
        }
        outcome.await.map_err(|_| {
            CompilerPoolError::WorkerFailed("group-commit drainer stopped before answering".into())
        })?
    }

    /// Drain the submit queue batch after batch until it is empty.
    async fn drain(self: Arc<Self>) {
        loop {
            if self.config.window_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.config.window_ms)).await;
            }
            let waiters = {
                let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
                if queue.waiters.is_empty() {
                    queue.draining = false;
                    return;
                }
                std::mem::take(&mut queue.waiters)
            };
            let (pending, replies): (Vec<PendingCommit>, Vec<_>) =
                waiters.into_iter().map(|w| (w.pending, w.reply)).unzip();
            match self.run_locked(pending).await {
                Ok(report) => {
                    for ((_, outcome), reply) in report.outcomes.into_iter().zip(replies) {
                        reply.send(Ok(outcome)).ok();
                    }
                }
                Err(e) => {
                    for reply in replies {
                        reply.send(Err(e.clone())).ok();
                    }
                }
            }
        }
    }

    /// Run [`Self::commit_batch_with_pool`] under the shared commit lock.
    async fn run_locked(
        self: &Arc<Self>,
        pending: Vec<PendingCommit>,
    ) -> Result<GroupCommitReport, CompilerPoolError> {
        self.commit_batch_async(pending).await
    }
    /// Dispatch a green validated sub-batch to either delta CAS chain or full-snapshot chain.
    // @sace-calls land_validated_batch
    pub(super) fn land_validated_batch(
        &self,
        adapter: &dyn LanguageAdapter,
        target_ref: &str,
        delta_store: bool,
        head: (&CommitId, &Commit, &Snapshot),
        batch: &[Prepared],
        union_derived: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> Result<Landing, CompilerPoolError> {
        if delta_store {
            GroupCommitter::land_chain_delta(
                self,
                adapter,
                target_ref,
                (head.0, head.1),
                head.2,
                batch,
                union_derived,
            )
        } else {
            self.land_chain(adapter, target_ref, head, batch, union_derived)
        }
    }
    /// `HEAD` metadata only (`O(1)`): commit id and commit record without loading full snapshot.
    // @sace-calls load_head_meta
    pub(super) fn load_head_meta(
        &self,
        target_ref: &str,
    ) -> Result<(CommitId, Commit), CompilerPoolError> {
        Ok(self
            .with_store(|s| -> Result<_, StoreError> {
                let cid = s.get_ref(target_ref)?;
                let commit = s.get_commit(&cid)?;
                Ok((cid, commit))
            })?
            .map_err(CommitError::from)?)
    }
    /// Symbols `tx` writes whose version on `head_snap_id` differs from `tx.base` (`O(k)`).
    // @sace-calls stale_symbols_in_snapshot
    pub(super) fn stale_symbols_in_snapshot(
        &self,
        tx: &TxHandle,
        head_snap_id: &str,
    ) -> Result<Vec<SymbolId>, CompilerPoolError> {
        let ids: BTreeSet<SymbolId> = tx.writes.keys().cloned().collect();
        let (base, head) = self
            .with_store(|s| -> Result<_, StoreError> {
                let base = s.get_symbols_in_snapshot(&tx.base_snapshot_id, &ids)?;
                let head = s.get_symbols_in_snapshot(head_snap_id, &ids)?;
                Ok((base, head))
            })?
            .map_err(CommitError::from)?;
        Ok(ids
            .into_iter()
            .filter(|id| {
                base.get(id).map_or(0, |sv| sv.sym_ver) != head.get(id).map_or(0, |sv| sv.sym_ver)
            })
            .collect())
    }
}

#[cfg(test)]
mod failover_tests;

#[cfg(test)]
mod test_harness;

#[cfg(test)]
mod tests;

mod delta;

//! Transient worker fault classification and bounded failover retry for group commit (#102).
//!
//! Distinguishes deterministic language/compiler validation failures (syntax/type/contract errors,
//! which isolate bad transactions via bisection and are NEVER retried) from transient worker
//! crashes, timeouts, overloads, and transport outages (which retry on another worker slot up to a
//! bounded retry limit and fail closed as [`super::GroupTxOutcome::Unavailable`] when exhausted).

use super::is_validator_unavailable;
use crate::compiler_pool::{CompilerPool, CompilerPoolError, WorkerLease};
use sace_engine::commit::ContainerOps;
use sace_engine::{CommitEngine, CommitError, LanguageAdapter};
use sace_model::{Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;

/// Category of a transient worker failure eligible for bounded failover retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransientFaultKind {
    /// Worker panicked or exited unexpectedly (`CompilerPoolError::WorkerFailed`).
    WorkerCrash,
    /// Validation exceeded the configured worker timeout or the worker reported a timeout.
    Timeout,
    /// Validator reported [`super::VALIDATOR_UNAVAILABLE_SYMBOL_ID`] (transport / worker outage).
    Unavailable,
    /// Compiler pool was transiently overloaded.
    Overloaded,
}

/// Classification of one validation failure for bisection vs. failover retry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationFault {
    /// Deterministic language/compiler validation failure. Never retried; triggers bisection or
    /// singleton rejection.
    Deterministic(CommitError),
    /// Transient worker crash, timeout, overload, or outage. Retried on another worker up to
    /// `max_worker_retries`, then fails closed without bisecting or corrupting repo state.
    Transient {
        kind: TransientFaultKind,
        reason: String,
    },
}

/// Classify a [`CommitError`] returned by [`CommitEngine::phase1_check_full`].
#[must_use]
pub fn classify_commit_error(err: CommitError) -> ValidationFault {
    if let CommitError::ValidationFailed(ref diags) = err
        && is_validator_unavailable(diags)
    {
        let reason = diags.first().map_or_else(
            || "validator unavailable".to_string(),
            |d| d.message.clone(),
        );
        let lower = reason.to_ascii_lowercase();
        let kind = if lower.contains("timed out") || lower.contains("timeout") {
            TransientFaultKind::Timeout
        } else {
            TransientFaultKind::Unavailable
        };
        return ValidationFault::Transient { kind, reason };
    }
    ValidationFault::Deterministic(err)
}

/// Classify a [`CompilerPoolError`] from acquiring or running a validation worker.
///
/// Transient worker crashes and overloads become `Ok(ValidationFault::Transient { .. })`; fatal
/// infrastructure errors (`Closed`, `StorePoisoned`, store errors) propagate as `Err`.
pub(crate) fn classify_pool_error(
    err: CompilerPoolError,
) -> Result<ValidationFault, CompilerPoolError> {
    match err {
        CompilerPoolError::WorkerFailed(reason) => Ok(ValidationFault::Transient {
            kind: TransientFaultKind::WorkerCrash,
            reason,
        }),
        CompilerPoolError::Overloaded { retry_after_secs } => Ok(ValidationFault::Transient {
            kind: TransientFaultKind::Overloaded,
            reason: format!("compiler pool overloaded (retry after {retry_after_secs}s)"),
        }),
        fatal => Err(fatal),
    }
}

/// Resolved validation verdict for one sub-batch after bounded failover retries.
pub(crate) enum ValidationOutcome {
    /// Validation succeeded with the union pass's derived writes.
    Green(BTreeMap<SymbolId, SymbolVersion>),
    /// Deterministic validation failure (syntax/type/contract error).
    DeterministicFailure(CommitError),
    /// Transient worker failures exhausted the retry budget; caller must fail closed.
    Exhausted { reason: String },
}

/// Result of one synchronous validation pass with optional bounded failover retries.
pub(crate) struct SyncValidationResult {
    pub(crate) outcome: ValidationOutcome,
    pub(crate) passes: u64,
    pub(crate) retries: u64,
}

/// Run [`CommitEngine::phase1_check_full`] synchronously on `adapter`, retrying transient
/// [`super::VALIDATOR_UNAVAILABLE_SYMBOL_ID`] failures up to `max_retries` times.
// @sace-calls validate_sync_with_failover
pub(crate) fn validate_sync_with_failover(
    adapter: &dyn LanguageAdapter,
    head_snap: &Snapshot,
    merged: &BTreeMap<SymbolId, SymbolVersion>,
    max_retries: usize,
) -> SyncValidationResult {
    let mut passes = 0u64;
    let mut retries = 0u64;
    for attempt in 0..=max_retries {
        passes += 1;
        if attempt > 0 {
            retries += 1;
        }
        match CommitEngine::phase1_check_full(
            adapter,
            head_snap,
            merged,
            &BTreeSet::new(),
            ContainerOps::none(),
        ) {
            Ok(checked) => {
                return SyncValidationResult {
                    outcome: ValidationOutcome::Green(checked.derived_writes),
                    passes,
                    retries,
                };
            }
            Err(err) => match classify_commit_error(err) {
                ValidationFault::Deterministic(e) => {
                    return SyncValidationResult {
                        outcome: ValidationOutcome::DeterministicFailure(e),
                        passes,
                        retries,
                    };
                }
                ValidationFault::Transient { reason, .. } => {
                    if attempt == max_retries {
                        return SyncValidationResult {
                            outcome: ValidationOutcome::Exhausted { reason },
                            passes,
                            retries,
                        };
                    }
                }
            },
        }
    }
    SyncValidationResult {
        outcome: ValidationOutcome::Exhausted {
            reason: "validation retries exhausted".into(),
        },
        passes,
        retries,
    }
}

/// Runtime inputs for validating one parallel bisection wave with worker failover.
pub(crate) struct WaveValidationConfig<'a> {
    pub(crate) pool: Option<&'a CompilerPool>,
    pub(crate) fallback_adapter: &'a Arc<dyn LanguageAdapter>,
    pub(crate) max_retries: usize,
    pub(crate) worker_timeout: Option<Duration>,
    pub(crate) quarantine_gate: &'a Arc<tokio::sync::Mutex<()>>,
}

/// Aggregated result of validating a wave of sub-batches against one `HEAD` snapshot.
pub(crate) struct WaveValidationOutput {
    pub(crate) outcomes: Vec<ValidationOutcome>,
    pub(crate) passes: u64,
    pub(crate) retries: u64,
}

/// Result of one worker attempt for one sub-batch.
enum SingleAttempt {
    Green {
        slot: Option<usize>,
        derived: BTreeMap<SymbolId, SymbolVersion>,
    },
    Deterministic {
        slot: Option<usize>,
        error: CommitError,
    },
    Transient {
        slot: Option<usize>,
        reason: String,
    },
}

/// Acquire a worker lease from `pool`, preferring a slot outside `avoid_slots` when other idle
/// slots exist.
///
/// Deadlock freedom: `quarantine_gate` serializes slot-skipping so at most one caller holds
/// quarantined leases (at most `max_workers - 1`), and it stops quarantining immediately once
/// `pool.idle_workers() == 0`. Running jobs never wait on `quarantine_gate`, so the wait-for graph
/// is strictly acyclic.
async fn acquire_preferred_worker(
    pool: &CompilerPool,
    avoid_slots: &BTreeSet<usize>,
    quarantine_gate: &tokio::sync::Mutex<()>,
) -> Result<WorkerLease, CompilerPoolError> {
    let max_quarantine = pool.max_workers().saturating_sub(1);
    if avoid_slots.is_empty() || max_quarantine == 0 {
        return pool.acquire().await;
    }
    let _gate = quarantine_gate.lock().await;
    let mut quarantined: Vec<WorkerLease> = Vec::new();
    let chosen = loop {
        let lease = pool.acquire().await?;
        let avoided = lease.slot().is_some_and(|slot| avoid_slots.contains(&slot));
        if !avoided || quarantined.len() >= max_quarantine || pool.idle_workers() == 0 {
            break lease;
        }
        quarantined.push(lease);
    };
    drop(quarantined);
    Ok(chosen)
}

/// Run one validation attempt on a pooled worker (avoiding `avoid_slots` when possible) or on the
/// fallback adapter, enforcing `worker_timeout` when configured.
// @sace-calls acquire_preferred_worker
// @sace-calls classify_pool_error
// @sace-calls interpret_attempt_result
async fn run_single_attempt(
    pool: Option<CompilerPool>,
    fallback_adapter: Arc<dyn LanguageAdapter>,
    snapshot: Arc<Snapshot>,
    writes: BTreeMap<SymbolId, SymbolVersion>,
    avoid_slots: BTreeSet<usize>,
    worker_timeout: Option<Duration>,
    quarantine_gate: Arc<tokio::sync::Mutex<()>>,
) -> Result<SingleAttempt, CompilerPoolError> {
    let fut = async move {
        if let Some(pool) = pool {
            let mut lease =
                match acquire_preferred_worker(&pool, &avoid_slots, &quarantine_gate).await {
                    Ok(lease) => lease,
                    Err(err) => {
                        return match classify_pool_error(err)? {
                            ValidationFault::Transient { reason, .. } => {
                                Ok(SingleAttempt::Transient { slot: None, reason })
                            }
                            ValidationFault::Deterministic(error) => {
                                Ok(SingleAttempt::Deterministic { slot: None, error })
                            }
                        };
                    }
                };
            let slot = lease.slot();
            let run_result = lease
                .run(move |adapter| {
                    CommitEngine::phase1_check_full(
                        adapter,
                        &snapshot,
                        &writes,
                        &BTreeSet::new(),
                        ContainerOps::none(),
                    )
                    .map(|checked| checked.derived_writes)
                })
                .await;
            interpret_attempt_result(slot, run_result)
        } else {
            let run_result = tokio::task::spawn_blocking(move || {
                CommitEngine::phase1_check_full(
                    fallback_adapter.as_ref(),
                    &snapshot,
                    &writes,
                    &BTreeSet::new(),
                    ContainerOps::none(),
                )
                .map(|checked| checked.derived_writes)
            })
            .await
            .map_err(|e| CompilerPoolError::WorkerFailed(e.to_string()));
            interpret_attempt_result(None, run_result)
        }
    };

    if let Some(timeout) = worker_timeout {
        match tokio::time::timeout(timeout, fut).await {
            Ok(res) => res,
            Err(_) => Ok(SingleAttempt::Transient {
                slot: None,
                reason: format!(
                    "validation worker timed out after {} ms",
                    timeout.as_millis()
                ),
            }),
        }
    } else {
        fut.await
    }
}

/// Convert the raw worker-run result into a classified [`SingleAttempt`].
fn interpret_attempt_result(
    slot: Option<usize>,
    run_result: Result<Result<BTreeMap<SymbolId, SymbolVersion>, CommitError>, CompilerPoolError>,
) -> Result<SingleAttempt, CompilerPoolError> {
    match run_result {
        Ok(Ok(derived)) => Ok(SingleAttempt::Green { slot, derived }),
        Ok(Err(commit_err)) => match classify_commit_error(commit_err) {
            ValidationFault::Deterministic(error) => {
                Ok(SingleAttempt::Deterministic { slot, error })
            }
            ValidationFault::Transient { reason, .. } => {
                Ok(SingleAttempt::Transient { slot, reason })
            }
        },
        Err(pool_err) => match classify_pool_error(pool_err)? {
            ValidationFault::Transient { reason, .. } => {
                Ok(SingleAttempt::Transient { slot, reason })
            }
            ValidationFault::Deterministic(error) => {
                Ok(SingleAttempt::Deterministic { slot, error })
            }
        },
    }
}

/// Build the slot-avoidance set for one attempt: avoid both slots this item already failed on and
/// run-wide suspect slots, unless avoiding both would cover the whole pool.
fn build_avoid_set(
    pool: Option<&CompilerPool>,
    tried: &BTreeSet<usize>,
    suspect_slots: &BTreeSet<usize>,
) -> BTreeSet<usize> {
    let max_workers = pool.map_or(1, CompilerPool::max_workers);
    let mut avoid: BTreeSet<usize> = tried.union(suspect_slots).copied().collect();
    if avoid.len() >= max_workers && tried.len() < max_workers {
        avoid.clone_from(tried);
    }
    avoid
}

/// Validate every sub-batch in `writes_list` concurrently against `head_snap`, automatically
/// failing over transient worker crashes/timeouts/outages onto other worker slots up to
/// `cfg.max_retries` times.
// @sace-calls validate_wave_with_failover
// @sace-calls dispatch_attempt_round
pub(crate) async fn validate_wave_with_failover(
    cfg: &WaveValidationConfig<'_>,
    head_snap: Arc<Snapshot>,
    writes_list: Vec<BTreeMap<SymbolId, SymbolVersion>>,
    suspect_slots: &mut BTreeSet<usize>,
) -> Result<WaveValidationOutput, CompilerPoolError> {
    let count = writes_list.len();
    let mut resolved: Vec<Option<ValidationOutcome>> = (0..count).map(|_| None).collect();
    let mut tried_slots: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); count];
    let mut pending_indices: Vec<usize> = (0..count).collect();
    let mut passes = 0u64;
    let mut retries = 0u64;

    for attempt in 0..=cfg.max_retries {
        if pending_indices.is_empty() {
            break;
        }
        let batch_len = u64::try_from(pending_indices.len()).unwrap_or(u64::MAX);
        passes += batch_len;
        if attempt > 0 {
            retries += batch_len;
        }

        let results = dispatch_attempt_round(
            cfg,
            &head_snap,
            &writes_list,
            &pending_indices,
            &tried_slots,
            suspect_slots,
        )
        .await?;

        let mut next_pending = Vec::new();
        for (idx, single) in results {
            match single {
                SingleAttempt::Green { slot, derived } => {
                    if let Some(s) = slot {
                        suspect_slots.remove(&s);
                    }
                    if let Some(entry) = resolved.get_mut(idx) {
                        *entry = Some(ValidationOutcome::Green(derived));
                    }
                }
                SingleAttempt::Deterministic { slot, error } => {
                    if let Some(s) = slot {
                        suspect_slots.remove(&s);
                    }
                    if let Some(entry) = resolved.get_mut(idx) {
                        *entry = Some(ValidationOutcome::DeterministicFailure(error));
                    }
                }
                SingleAttempt::Transient { slot, reason } => {
                    if let Some(s) = slot {
                        suspect_slots.insert(s);
                        if let Some(tried) = tried_slots.get_mut(idx) {
                            tried.insert(s);
                        }
                    }
                    if attempt == cfg.max_retries {
                        if let Some(entry) = resolved.get_mut(idx) {
                            *entry = Some(ValidationOutcome::Exhausted { reason });
                        }
                    } else {
                        next_pending.push(idx);
                    }
                }
            }
        }
        next_pending.sort_unstable();
        pending_indices = next_pending;
    }

    let outcomes = resolved
        .into_iter()
        .map(|slot| {
            slot.unwrap_or_else(|| ValidationOutcome::Exhausted {
                reason: "validation retries exhausted".into(),
            })
        })
        .collect();

    Ok(WaveValidationOutput {
        outcomes,
        passes,
        retries,
    })
}

/// Dispatch one round of validation attempts for `pending_indices` (inline for 1 item, concurrent
/// via [`JoinSet`] for 2+ items) and return results in deterministic index order.
// @sace-calls build_avoid_set
// @sace-calls run_single_attempt
async fn dispatch_attempt_round(
    cfg: &WaveValidationConfig<'_>,
    head_snap: &Arc<Snapshot>,
    writes_list: &[BTreeMap<SymbolId, SymbolVersion>],
    pending_indices: &[usize],
    tried_slots: &[BTreeSet<usize>],
    suspect_slots: &BTreeSet<usize>,
) -> Result<Vec<(usize, SingleAttempt)>, CompilerPoolError> {
    if pending_indices.len() == 1 {
        let Some(&idx) = pending_indices.first() else {
            return Ok(Vec::new());
        };
        let Some(writes) = writes_list.get(idx).cloned() else {
            return Ok(Vec::new());
        };
        let avoid = tried_slots.get(idx).map_or_else(BTreeSet::new, |t| {
            build_avoid_set(cfg.pool, t, suspect_slots)
        });
        let single = run_single_attempt(
            cfg.pool.cloned(),
            Arc::clone(cfg.fallback_adapter),
            Arc::clone(head_snap),
            writes,
            avoid,
            cfg.worker_timeout,
            Arc::clone(cfg.quarantine_gate),
        )
        .await?;
        return Ok(vec![(idx, single)]);
    }

    let mut join_set: JoinSet<(usize, Result<SingleAttempt, CompilerPoolError>)> = JoinSet::new();
    for &idx in pending_indices {
        let Some(writes) = writes_list.get(idx).cloned() else {
            continue;
        };
        let avoid = tried_slots.get(idx).map_or_else(BTreeSet::new, |t| {
            build_avoid_set(cfg.pool, t, suspect_slots)
        });
        let pool = cfg.pool.cloned();
        let fallback = Arc::clone(cfg.fallback_adapter);
        let snap = Arc::clone(head_snap);
        let timeout = cfg.worker_timeout;
        let gate = Arc::clone(cfg.quarantine_gate);
        join_set.spawn(async move {
            let res = run_single_attempt(pool, fallback, snap, writes, avoid, timeout, gate).await;
            (idx, res)
        });
    }

    let mut collected = Vec::with_capacity(pending_indices.len());
    while let Some(joined) = join_set.join_next().await {
        match joined {
            Ok((idx, Ok(single))) => collected.push((idx, single)),
            Ok((_idx, Err(fatal))) => {
                join_set.abort_all();
                return Err(fatal);
            }
            Err(join_err) => {
                return Err(CompilerPoolError::WorkerFailed(format!(
                    "parallel bisection task failed: {join_err}"
                )));
            }
        }
    }
    collected.sort_by_key(|(idx, _)| *idx);
    Ok(collected)
}

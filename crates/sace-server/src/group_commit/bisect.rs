//! Synchronous and parallel wave-based bisection for [`GroupCommitter`] (#98, #102).
//!
//! Both paths preserve every invariant of `models/group_commit_bisect.qnt` (Model 28):
//! - `invNeverCommitsInvalid`: a green sub-batch only lands against the exact `HEAD` it was
//!   validated against (checked by CAS); any sibling green sub-batch validated against the old
//!   `HEAD` in the same parallel wave is re-validated against the new `HEAD` before landing.
//! - `invNoReverts`: `HEAD` only advances forward via CAS.
//! - `invNoLostUpdates`: MVCC pre-filtering (`form_mvcc_batch`) rejects stale txs and keeps
//!   write sets pairwise disjoint within a batch.
//! - `invValidNotDroppedByBadPeer`: a singleton is rejected only when it failed deterministically
//!   against the current `HEAD` (never after an earlier wave peer moved `HEAD`, and never on a
//!   transient worker crash/timeout/outage).

use super::failover::{
    ValidationOutcome, WaveValidationConfig, validate_sync_with_failover,
    validate_wave_with_failover,
};
use super::{
    GroupCommitReport, GroupCommitter, GroupTxOutcome, Landing, PendingCommit, Prepared, RunState,
    ineligible_reason,
};
use crate::compiler_pool::CompilerPoolError;
use sace_engine::commit::reanalyze_tx;
use sace_engine::{CommitError, LanguageAdapter};
use sace_model::{Commit, CommitId, Diagnostic, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

/// Merge the write sets of every member of `batch` into one overlay write map.
fn merge_writes(batch: &[Prepared]) -> BTreeMap<SymbolId, SymbolVersion> {
    let mut merged: BTreeMap<SymbolId, SymbolVersion> = BTreeMap::new();
    for p in batch {
        merged.extend(p.tx.writes.iter().map(|(id, sv)| (id.clone(), sv.clone())));
    }
    merged
}

/// Diagnostic error used when a green union pass cannot decompose into per-tx commits.
fn undecomposable_error(merged: &BTreeMap<SymbolId, SymbolVersion>) -> CommitError {
    CommitError::ValidationFailed(
        merged
            .keys()
            .take(1)
            .map(|id| Diagnostic {
                symbol_id: id.clone(),
                line: 1,
                message: "derived writes of this tx depend on its batch peers".into(),
                suggestion: Some("commit it alone".into()),
            })
            .collect(),
    )
}

/// Push a sub-batch onto `next_frontier`, coalescing adjacent deferred-green sub-batches so they
/// re-validate together in one pass against the new `HEAD`.
fn push_next_frontier(
    next_frontier: &mut Vec<(Vec<Prepared>, bool)>,
    items: Vec<Prepared>,
    deferred_green: bool,
) {
    if items.is_empty() {
        return;
    }
    if deferred_green && let Some((prev, true)) = next_frontier.last_mut() {
        prev.extend(items);
        return;
    }
    next_frontier.push((items, deferred_green));
}

impl GroupCommitter {
    /// Filter out ineligible and empty transactions and group the remaining indices by target ref.
    // @sace-calls partition_pending
    pub(super) fn partition_pending(
        &self,
        pending: &[PendingCommit],
        run: &mut RunState,
    ) -> Result<BTreeMap<String, Vec<usize>>, CompilerPoolError> {
        let delta_store = self.with_store(|s| s.supports_delta_commit())?;
        let mut by_ref: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (index, p) in pending.iter().enumerate() {
            if let Some(reason) = ineligible_reason(&p.tx, delta_store) {
                run.decide(index, GroupTxOutcome::Ineligible { reason });
            } else if p.tx.writes.is_empty() {
                run.decide(
                    index,
                    GroupTxOutcome::Rejected(CommitError::EmptyTransaction(p.tx.tx_id)),
                );
            } else {
                by_ref
                    .entry(p.tx.target_ref.clone())
                    .or_default()
                    .push(index);
            }
        }
        Ok(by_ref)
    }

    /// Model 28 `formBatch` MVCC pre-filter: answer stale txs `NeedsRebase`, collect up to
    /// `max_batch_size` pairwise-disjoint txs, and defer overlapping or excess txs.
    fn form_mvcc_batch(
        &self,
        target_ref: &str,
        remaining: Vec<usize>,
        pending: &[PendingCommit],
        run: &mut RunState,
    ) -> Result<(Snapshot, Vec<usize>, Vec<usize>), CompilerPoolError> {
        let (head_cid, _, head_snap) = self.load_head(target_ref)?;
        let mut batch = Vec::new();
        let mut batch_writes: BTreeSet<SymbolId> = BTreeSet::new();
        let mut deferred = Vec::new();
        for index in remaining {
            let Some(p) = pending.get(index) else {
                continue;
            };
            let stale = self.stale_symbols(&p.tx, &head_snap)?;
            if !stale.is_empty() {
                run.decide(
                    index,
                    GroupTxOutcome::NeedsRebase {
                        head_commit: head_cid.clone(),
                        conflicting_symbols: stale,
                        reason: "written symbols were modified on HEAD after this tx's base".into(),
                    },
                );
            } else if batch.len() >= self.config.max_batch_size
                || p.tx.writes.keys().any(|id| batch_writes.contains(id))
            {
                deferred.push(index);
            } else {
                batch_writes.extend(p.tx.writes.keys().cloned());
                batch.push(index);
            }
        }
        Ok((head_snap, batch, deferred))
    }

    /// Model 28 `formBatch` + `process` for every eligible tx of one ref (synchronous path).
    // @sace-calls commit_ref
    // @sace-calls form_mvcc_batch
    // @sace-calls bisect_sync
    pub(super) fn commit_ref(
        &self,
        adapter: &dyn LanguageAdapter,
        target_ref: &str,
        mut remaining: Vec<usize>,
        pending: &[PendingCommit],
        run: &mut RunState,
    ) -> Result<(), CompilerPoolError> {
        while !remaining.is_empty() {
            if let Some(reason) = run.validator_down.clone() {
                for index in remaining.drain(..) {
                    run.decide(
                        index,
                        GroupTxOutcome::Unavailable {
                            reason: reason.clone(),
                        },
                    );
                }
                break;
            }
            let (head_snap, batch, deferred) =
                self.form_mvcc_batch(target_ref, remaining, pending, run)?;
            remaining = deferred;
            let mut prepared = Vec::with_capacity(batch.len());
            for index in batch {
                let Some(p) = pending.get(index) else {
                    continue;
                };
                match reanalyze_tx(adapter, &head_snap, &p.tx) {
                    Ok(tx) => prepared.push(Prepared {
                        index,
                        tx,
                        meta: p.meta.clone(),
                    }),
                    Err(e) => run.decide(index, GroupTxOutcome::Rejected(e)),
                }
            }
            if prepared.is_empty() {
                continue;
            }
            run.report.batches += 1;
            self.bisect_sync(adapter, target_ref, prepared, run)?;
        }
        Ok(())
    }

    /// ONE validation pass of `batch` against the CURRENT `HEAD` (with optional failover retry),
    /// then land / reject / split (`bisect` of `GroupCommitBisect.lean`).
    // @sace-calls merge_writes
    // @sace-calls undecomposable_error
    fn bisect_sync(
        &self,
        adapter: &dyn LanguageAdapter,
        target_ref: &str,
        mut batch: Vec<Prepared>,
        run: &mut RunState,
    ) -> Result<(), CompilerPoolError> {
        if batch.is_empty() {
            return Ok(());
        }
        if let Some(reason) = run.validator_down.clone() {
            for p in batch {
                run.decide(
                    p.index,
                    GroupTxOutcome::Unavailable {
                        reason: reason.clone(),
                    },
                );
            }
            return Ok(());
        }
        let (head_cid, head_commit, head_snap) = self.load_head(target_ref)?;
        let merged = merge_writes(&batch);
        run.report.max_concurrent_validations = run.report.max_concurrent_validations.max(1);
        let validated =
            validate_sync_with_failover(adapter, &head_snap, &merged, self.max_worker_retries());
        run.report.validation_passes += validated.passes;
        run.report.worker_retries += validated.retries;
        let failure = match validated.outcome {
            ValidationOutcome::Green(derived_writes) => {
                match self.land_chain(
                    adapter,
                    target_ref,
                    (&head_cid, &head_commit, &head_snap),
                    &batch,
                    &derived_writes,
                )? {
                    Landing::Published { commits, tip } => {
                        run.report.published_heads.push(tip);
                        run.report.validated_txs += u64::try_from(batch.len()).unwrap_or(u64::MAX);
                        for (p, commit) in batch.into_iter().zip(commits) {
                            run.decide(p.index, GroupTxOutcome::Committed { commit });
                        }
                        return Ok(());
                    }
                    Landing::RefMoved { head_commit } => {
                        for p in batch {
                            run.decide(
                                p.index,
                                GroupTxOutcome::NeedsRebase {
                                    head_commit: head_commit.clone(),
                                    conflicting_symbols: Vec::new(),
                                    reason: "ref moved outside this repo's commit lock".into(),
                                },
                            );
                        }
                        return Ok(());
                    }
                    Landing::Undecomposable => undecomposable_error(&merged),
                }
            }
            ValidationOutcome::DeterministicFailure(err) => err,
            ValidationOutcome::Exhausted { reason } => {
                run.mark_validator_down(reason.clone());
                for p in batch {
                    run.decide(
                        p.index,
                        GroupTxOutcome::Unavailable {
                            reason: reason.clone(),
                        },
                    );
                }
                return Ok(());
            }
        };
        if batch.len() == 1 {
            run.report.validated_txs += 1;
            for p in batch {
                run.decide(p.index, GroupTxOutcome::Rejected(failure.clone()));
            }
            return Ok(());
        }
        run.report.bisects += 1;
        let right = batch.split_off(batch.len() / 2);
        self.bisect_sync(adapter, target_ref, batch, run)?;
        self.bisect_sync(adapter, target_ref, right, run)
    }

    /// Async core of [`Self::commit_batch_async`] and [`Self::run_locked`]: validates batches
    /// across available [`crate::compiler_pool::CompilerPool`] worker slots with parallel
    /// bisection and bounded worker failover retry.
    // @sace-calls commit_batch_with_pool
    // @sace-calls commit_ref_async
    pub(super) async fn commit_batch_with_pool(
        &self,
        pending: Vec<PendingCommit>,
    ) -> Result<GroupCommitReport, CompilerPoolError> {
        let mut run = RunState::new(pending.len());
        let by_ref = self.partition_pending(&pending, &mut run)?;
        for (target_ref, indices) in by_ref {
            self.commit_ref_async(&target_ref, indices, &pending, &mut run)
                .await?;
        }
        let report = run.finish(pending);
        self.metrics.record(&report);
        Ok(report)
    }

    /// Async `formBatch` + parallel bisection for one target ref.
    // @sace-calls bisect_parallel
    async fn commit_ref_async(
        &self,
        target_ref: &str,
        mut remaining: Vec<usize>,
        pending: &[PendingCommit],
        run: &mut RunState,
    ) -> Result<(), CompilerPoolError> {
        while !remaining.is_empty() {
            if let Some(reason) = run.validator_down.clone() {
                for index in remaining.drain(..) {
                    run.decide(
                        index,
                        GroupTxOutcome::Unavailable {
                            reason: reason.clone(),
                        },
                    );
                }
                break;
            }
            let (head_snap, batch, deferred) =
                self.form_mvcc_batch(target_ref, remaining, pending, run)?;
            remaining = deferred;
            if batch.is_empty() {
                continue;
            }
            let to_reanalyze: Vec<(usize, PendingCommit)> = batch
                .into_iter()
                .filter_map(|index| pending.get(index).cloned().map(|p| (index, p)))
                .collect();
            let adapter = Arc::clone(&self.adapter);
            let analyzed = tokio::task::spawn_blocking(move || {
                to_reanalyze
                    .into_iter()
                    .map(|(index, p)| {
                        let res = reanalyze_tx(adapter.as_ref(), &head_snap, &p.tx);
                        (index, res, p.meta)
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .map_err(|e| CompilerPoolError::WorkerFailed(e.to_string()))?;

            let mut prepared = Vec::with_capacity(analyzed.len());
            for (index, res, meta) in analyzed {
                match res {
                    Ok(tx) => prepared.push(Prepared { index, tx, meta }),
                    Err(e) => run.decide(index, GroupTxOutcome::Rejected(e)),
                }
            }
            if prepared.is_empty() {
                continue;
            }
            run.report.batches += 1;
            self.bisect_parallel(target_ref, prepared, run).await?;
        }
        Ok(())
    }

    /// Wave-based parallel bisection with bounded worker failover retry.
    // @sace-calls resolve_wave
    async fn bisect_parallel(
        &self,
        target_ref: &str,
        batch: Vec<Prepared>,
        run: &mut RunState,
    ) -> Result<(), CompilerPoolError> {
        let mut frontier: VecDeque<Vec<Prepared>> = VecDeque::from([batch]);
        let max_wave = self.parallel_slots();
        let quarantine_gate = Arc::new(tokio::sync::Mutex::new(()));
        let wave_cfg = WaveValidationConfig {
            pool: self.pool.as_ref(),
            fallback_adapter: &self.adapter,
            max_retries: self.max_worker_retries(),
            worker_timeout: self.worker_timeout,
            quarantine_gate: &quarantine_gate,
        };

        while !frontier.is_empty() {
            if let Some(reason) = run.validator_down.clone() {
                for sub in frontier.drain(..) {
                    for p in sub {
                        run.decide(
                            p.index,
                            GroupTxOutcome::Unavailable {
                                reason: reason.clone(),
                            },
                        );
                    }
                }
                break;
            }

            let wave_len = max_wave.min(frontier.len());
            let mut wave = Vec::with_capacity(wave_len);
            for _ in 0..wave_len {
                if let Some(sub) = frontier.pop_front()
                    && !sub.is_empty()
                {
                    wave.push(sub);
                }
            }
            if wave.is_empty() {
                continue;
            }

            let (head_cid, head_commit, head_snap) = self.load_head(target_ref)?;
            let head_snap = Arc::new(head_snap);
            let writes_list: Vec<BTreeMap<SymbolId, SymbolVersion>> =
                wave.iter().map(|sub| merge_writes(sub)).collect();

            let dispatched = u64::try_from(wave.len()).unwrap_or(u64::MAX);
            run.report.max_concurrent_validations =
                run.report.max_concurrent_validations.max(dispatched);
            if wave.len() >= 2 {
                run.report.parallel_bisect_waves += 1;
            }

            let wave_out = validate_wave_with_failover(
                &wave_cfg,
                Arc::clone(&head_snap),
                writes_list,
                &mut run.suspect_slots,
            )
            .await?;
            run.report.validation_passes += wave_out.passes;
            run.report.worker_retries += wave_out.retries;

            let next_items = self.resolve_wave(
                target_ref,
                (&head_cid, &head_commit, head_snap.as_ref()),
                wave,
                wave_out.outcomes,
                run,
            )?;
            for item in next_items.into_iter().rev() {
                frontier.push_front(item);
            }
        }
        Ok(())
    }

    /// Deterministically resolve one wave's validation verdicts against `head`.
    // @sace-calls push_next_frontier
    fn resolve_wave(
        &self,
        target_ref: &str,
        head: (&CommitId, &Commit, &Snapshot),
        wave: Vec<Vec<Prepared>>,
        outcomes: Vec<ValidationOutcome>,
        run: &mut RunState,
    ) -> Result<Vec<Vec<Prepared>>, CompilerPoolError> {
        if let Some(reason) = outcomes.iter().find_map(|o| match o {
            ValidationOutcome::Exhausted { reason } => Some(reason.clone()),
            _ => None,
        }) {
            run.mark_validator_down(reason.clone());
            for sub in wave {
                for p in sub {
                    run.decide(
                        p.index,
                        GroupTxOutcome::Unavailable {
                            reason: reason.clone(),
                        },
                    );
                }
            }
            return Ok(Vec::new());
        }

        let mut head_moved = false;
        let mut next_frontier: Vec<(Vec<Prepared>, bool)> = Vec::new();
        for (mut sub, outcome) in wave.into_iter().zip(outcomes) {
            match outcome {
                ValidationOutcome::Green(derived_writes) => {
                    if head_moved {
                        push_next_frontier(&mut next_frontier, sub, true);
                    } else {
                        match self.land_chain(
                            self.adapter.as_ref(),
                            target_ref,
                            head,
                            &sub,
                            &derived_writes,
                        )? {
                            Landing::Published { commits, tip } => {
                                run.report.published_heads.push(tip);
                                run.report.validated_txs +=
                                    u64::try_from(sub.len()).unwrap_or(u64::MAX);
                                for (p, commit) in sub.into_iter().zip(commits) {
                                    run.decide(p.index, GroupTxOutcome::Committed { commit });
                                }
                                head_moved = true;
                            }
                            Landing::RefMoved { head_commit } => {
                                for p in sub {
                                    run.decide(
                                        p.index,
                                        GroupTxOutcome::NeedsRebase {
                                            head_commit: head_commit.clone(),
                                            conflicting_symbols: Vec::new(),
                                            reason: "ref moved outside this repo's commit lock"
                                                .into(),
                                        },
                                    );
                                }
                                head_moved = true;
                            }
                            Landing::Undecomposable => {
                                if sub.len() == 1 {
                                    let err = undecomposable_error(&merge_writes(&sub));
                                    run.report.validated_txs += 1;
                                    for p in sub {
                                        run.decide(p.index, GroupTxOutcome::Rejected(err.clone()));
                                    }
                                } else {
                                    run.report.bisects += 1;
                                    let right = sub.split_off(sub.len() / 2);
                                    push_next_frontier(&mut next_frontier, sub, false);
                                    push_next_frontier(&mut next_frontier, right, false);
                                }
                            }
                        }
                    }
                }
                ValidationOutcome::DeterministicFailure(failure) => {
                    if sub.len() == 1 {
                        if head_moved {
                            push_next_frontier(&mut next_frontier, sub, false);
                        } else {
                            run.report.validated_txs += 1;
                            for p in sub {
                                run.decide(p.index, GroupTxOutcome::Rejected(failure.clone()));
                            }
                        }
                    } else {
                        run.report.bisects += 1;
                        let right = sub.split_off(sub.len() / 2);
                        push_next_frontier(&mut next_frontier, sub, false);
                        push_next_frontier(&mut next_frontier, right, false);
                    }
                }
                ValidationOutcome::Exhausted { reason } => {
                    run.mark_validator_down(reason.clone());
                    for p in sub {
                        run.decide(
                            p.index,
                            GroupTxOutcome::Unavailable {
                                reason: reason.clone(),
                            },
                        );
                    }
                }
            }
        }
        Ok(next_frontier.into_iter().map(|(items, _)| items).collect())
    }
}

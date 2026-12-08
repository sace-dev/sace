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

use super::delta::{build_and_commit_delta_chain, compute_delta_chain_derived};
use super::failover::{
    ValidationOutcome, WaveValidationConfig, validate_sync_with_failover,
    validate_wave_with_failover,
};
use super::{
    GroupCommitReport, GroupCommitter, GroupTxOutcome, Landing, PendingCommit, Prepared, RunState,
    ineligible_reason,
};
use crate::compiler_pool::CompilerPoolError;
use sace_engine::commit::{
    load_check_slice_delta, load_reanalysis_slice_delta, phase1_check_delta_on_slice, reanalyze_tx,
};
use sace_engine::{CommitError, LanguageAdapter, TxHandle};
use sace_model::{Commit, CommitId, ContainerId, Diagnostic, Snapshot, SymbolId, SymbolVersion};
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

// @sace-calls validate_delta_sync_with_failover
fn validate_delta_sync_with_failover(
    adapter: &dyn LanguageAdapter,
    union_tx: &TxHandle,
    slice: &sace_engine::commit::DeltaCheckSlice,
    max_retries: usize,
) -> super::failover::SyncValidationResult {
    let attempts = max_retries.saturating_add(1);
    let mut passes = 0u64;
    let mut retries = 0u64;
    for attempt in 0..attempts {
        passes += 1;
        match phase1_check_delta_on_slice(adapter, union_tx, slice.clone()) {
            Ok(cd) => {
                return super::failover::SyncValidationResult {
                    outcome: ValidationOutcome::Green(cd.checked.derived_writes),
                    passes,
                    retries,
                };
            }
            Err(err) => match super::classify_commit_error(err) {
                super::ValidationFault::Deterministic(det) => {
                    return super::failover::SyncValidationResult {
                        outcome: ValidationOutcome::DeterministicFailure(det),
                        passes,
                        retries,
                    };
                }
                super::ValidationFault::Transient { reason, .. } => {
                    if attempt + 1 < attempts {
                        retries += 1;
                    } else {
                        return super::failover::SyncValidationResult {
                            outcome: ValidationOutcome::Exhausted { reason },
                            passes,
                            retries,
                        };
                    }
                }
            },
        }
    }
    super::failover::SyncValidationResult {
        outcome: ValidationOutcome::Exhausted {
            reason: "delta validation exhausted retries".into(),
        },
        passes,
        retries,
    }
}

// @sace-calls union_delta_tx
fn union_delta_tx(target_ref: &str, head: (&CommitId, &Commit), batch: &[Prepared]) -> TxHandle {
    TxHandle {
        tx_id: batch.first().map_or(0, |p| p.tx.tx_id),
        agent_id: batch
            .first()
            .map_or_else(String::new, |p| p.tx.agent_id.clone()),
        target_ref: target_ref.into(),
        base_commit: head.0.clone(),
        base_snapshot_id: head.1.snapshot_id.clone(),
        writes: merge_writes(batch),
        order_touched: BTreeSet::new(),
        contract_overrides: BTreeMap::new(),
        container_writes: BTreeMap::new(),
        deleted_containers: BTreeSet::new(),
        container_bases: BTreeMap::new(),
        staged_source_writes: batch
            .iter()
            .flat_map(|prepared| prepared.tx.staged_source_writes.clone())
            .collect(),
        unresolved_ratchet: sace_engine::UnresolvedRatchet::Off,
    }
}

// @sace-calls find_exclusive_culprit
fn find_exclusive_culprit(
    adapter: &dyn LanguageAdapter,
    batch: &[Prepared],
    check_snap: &Snapshot,
    failure: &CommitError,
) -> Option<usize> {
    if batch.len() < 2 {
        return None;
    }
    let CommitError::ValidationFailed(diags) = failure else {
        return None;
    };
    if diags.is_empty() || super::is_validator_unavailable(diags) {
        return None;
    }
    let mut container_owners: BTreeMap<&ContainerId, BTreeSet<usize>> = BTreeMap::new();
    let mut write_owner: BTreeMap<&SymbolId, usize> = BTreeMap::new();
    for (idx, p) in batch.iter().enumerate() {
        for (sid, sv) in &p.tx.writes {
            write_owner.insert(sid, idx);
            container_owners
                .entry(&sv.container_id)
                .or_default()
                .insert(idx);
            if let Some(old) = check_snap.symbols.get(sid) {
                container_owners
                    .entry(&old.container_id)
                    .or_default()
                    .insert(idx);
            }
        }
        for cid in
            p.tx.container_writes
                .keys()
                .chain(p.tx.deleted_containers.iter())
                .chain(p.tx.order_touched.iter())
        {
            container_owners.entry(cid).or_default().insert(idx);
        }
    }
    let mut culprit_idx: Option<usize> = None;
    for diag in diags {
        let &owner = write_owner.get(&diag.symbol_id)?;
        let cid = &batch[owner].tx.writes[&diag.symbol_id].container_id;
        if container_owners.get(cid).is_none_or(|s| s.len() != 1) {
            return None;
        }
        let idx = owner;
        if let Some(prev) = culprit_idx
            && prev != idx
        {
            return None;
        }
        culprit_idx = Some(idx);
    }
    let k = culprit_idx?;
    (!tx_has_peer_coupling(adapter, batch, k)).then_some(k)
}

// @sace-calls tx_has_peer_coupling
fn tx_has_peer_coupling(
    adapter: &dyn LanguageAdapter,
    batch: &[Prepared],
    culprit_idx: usize,
) -> bool {
    let k_tx = &batch[culprit_idx].tx;
    let k_ids: BTreeSet<&SymbolId> = k_tx.writes.keys().collect();
    let k_patterns: Vec<String> = k_tx
        .writes
        .values()
        .flat_map(|sv| adapter.analysis_seed_patterns(sv))
        .collect();
    batch
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != culprit_idx)
        .any(|(_, peer)| {
            let p_ids: BTreeSet<&SymbolId> = peer.tx.writes.keys().collect();
            let has_ref_edge = k_tx
                .writes
                .values()
                .any(|sv| sv.alive && sv.refs.iter().any(|e| p_ids.contains(&e.to)))
                || peer
                    .tx
                    .writes
                    .values()
                    .any(|sv| sv.alive && sv.refs.iter().any(|e| k_ids.contains(&e.to)));
            if has_ref_edge {
                return true;
            }
            let peer_hits_k = !k_patterns.is_empty()
                && peer
                    .tx
                    .writes
                    .values()
                    .any(|sv| sv.alive && k_patterns.iter().any(|pat| sv.body.contains(pat)));
            if peer_hits_k {
                return true;
            }
            let p_patterns: Vec<String> = peer
                .tx
                .writes
                .values()
                .flat_map(|sv| adapter.analysis_seed_patterns(sv))
                .collect();
            !p_patterns.is_empty()
                && k_tx
                    .writes
                    .values()
                    .any(|sv| sv.alive && p_patterns.iter().any(|pat| sv.body.contains(pat)))
        })
}

struct MvccBatch {
    head_snap: Option<Snapshot>,
    batch: Vec<usize>,
    deferred: Vec<usize>,
}

impl GroupCommitter {
    // @sace-calls partition_pending
    pub(super) fn partition_pending(
        &self,
        pending: &[PendingCommit],
        run: &mut RunState,
    ) -> Result<BTreeMap<String, Vec<usize>>, CompilerPoolError> {
        let aux = self.adapter.known_validation_auxiliary_files();
        let classes: Vec<crate::scheduler::CompileClass> = self.with_store(|s| {
            pending
                .iter()
                .map(|p| {
                    if p.tx.staged_len() == 0 && p.tx.order_touched.is_empty() {
                        return crate::scheduler::CompileClass::Express;
                    }
                    match crate::scheduler::tx_touched_paths(s, &p.tx) {
                        Ok(paths) if !paths.is_empty() => crate::scheduler::classify_compile_paths(
                            paths.iter().map(String::as_str),
                            &aux,
                        ),
                        Ok(_) | Err(_) => crate::scheduler::CompileClass::Heavy,
                    }
                })
                .collect()
        })?;
        let mut by_ref: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (index, (p, class)) in pending.iter().zip(classes).enumerate() {
            if let Some(reason) = ineligible_reason(&p.tx, class) {
                run.decide(index, GroupTxOutcome::Ineligible { reason });
            } else if p.tx.staged_len() == 0 {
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
        delta_store: bool,
        remaining: Vec<usize>,
        pending: &[PendingCommit],
        run: &mut RunState,
    ) -> Result<MvccBatch, CompilerPoolError> {
        let (head_cid, head_commit, head_snap) = if delta_store {
            let (cid, commit) = self.load_head_meta(target_ref)?;
            (cid, commit, None)
        } else {
            let (cid, commit, snap) = self.load_head(target_ref)?;
            (cid, commit, Some(snap))
        };
        let mut batch = Vec::new();
        let mut batch_writes: BTreeSet<SymbolId> = BTreeSet::new();
        let mut deferred = Vec::new();
        for index in remaining {
            let Some(p) = pending.get(index) else {
                continue;
            };
            let stale = match &head_snap {
                Some(snap) => self.stale_symbols(&p.tx, snap)?,
                None => self.stale_symbols_in_snapshot(&p.tx, &head_commit.snapshot_id)?,
            };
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
        Ok(MvccBatch {
            head_snap,
            batch,
            deferred,
        })
    }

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
        let delta_store = self.with_store(|s| s.supports_delta_commit())?;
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
            let MvccBatch {
                head_snap,
                batch,
                deferred,
            } = self.form_mvcc_batch(target_ref, delta_store, remaining, pending, run)?;
            remaining = deferred;
            if batch.is_empty() {
                continue;
            }
            let mut prepared = Vec::with_capacity(batch.len());
            for index in batch {
                let Some(p) = pending.get(index) else {
                    continue;
                };
                let analyzed = if let Some(snap) = &head_snap {
                    reanalyze_tx(adapter, snap, &p.tx)
                } else {
                    let slice =
                        self.with_store(|s| load_reanalysis_slice_delta(s, adapter, &p.tx))??;
                    reanalyze_tx(adapter, &slice, &p.tx)
                };
                match analyzed {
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

    // @sace-calls merge_writes
    // @sace-calls undecomposable_error
    fn bisect_sync(
        &self,
        adapter: &dyn LanguageAdapter,
        target_ref: &str,
        mut batch: Vec<Prepared>,
        run: &mut RunState,
    ) -> Result<(), CompilerPoolError> {
        let delta_store = self.with_store(|s| s.supports_delta_commit())?;
        let (head_cid, head_commit, head_snap, validation) = if delta_store {
            let (cid, commit) = self.load_head_meta(target_ref)?;
            let union_tx = union_delta_tx(target_ref, (&cid, &commit), &batch);
            let slice = self.with_store(|s| {
                load_check_slice_delta(s, adapter, &union_tx, &commit.snapshot_id)
            })??;
            let check_snap = slice.check_slice.clone();
            let val = validate_delta_sync_with_failover(
                adapter,
                &union_tx,
                &slice,
                self.max_worker_retries(),
            );
            (cid, commit, check_snap, val)
        } else {
            let (cid, commit, snap) = self.load_head(target_ref)?;
            let merged = merge_writes(&batch);
            let val =
                validate_sync_with_failover(adapter, &snap, &merged, self.max_worker_retries());
            (cid, commit, snap, val)
        };
        run.report.validation_passes += validation.passes;
        run.report.worker_retries += validation.retries;

        let failure = match validation.outcome {
            ValidationOutcome::Green(derived) => {
                match self.land_validated_batch(
                    adapter,
                    target_ref,
                    delta_store,
                    (&head_cid, &head_commit, &head_snap),
                    &batch,
                    &derived,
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
                    Landing::Rejected(err) => {
                        if batch.len() == 1 {
                            run.report.validated_txs += 1;
                            for p in batch {
                                run.decide(p.index, GroupTxOutcome::Rejected(err.clone()));
                            }
                            return Ok(());
                        }
                        run.report.bisects += 1;
                        let right = batch.split_off(batch.len() / 2);
                        self.bisect_sync(adapter, target_ref, batch, run)?;
                        return self.bisect_sync(adapter, target_ref, right, run);
                    }
                    Landing::Undecomposable => {
                        if batch.len() == 1 {
                            let err = undecomposable_error(&merge_writes(&batch));
                            run.report.validated_txs += 1;
                            for p in batch {
                                run.decide(p.index, GroupTxOutcome::Rejected(err.clone()));
                            }
                            return Ok(());
                        }
                        run.report.bisects += 1;
                        let right = batch.split_off(batch.len() / 2);
                        self.bisect_sync(adapter, target_ref, batch, run)?;
                        return self.bisect_sync(adapter, target_ref, right, run);
                    }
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
        if let Some(idx) = find_exclusive_culprit(adapter, &batch, &head_snap, &failure) {
            run.report.bisects += 1;
            let culprit = batch.remove(idx);
            // Mechanically enforce hSound: validate `[culprit]` alone on HEAD before any rejection.
            self.bisect_sync(adapter, target_ref, vec![culprit], run)?;
            return self.bisect_sync(adapter, target_ref, batch, run);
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

    // @sace-calls bisect_parallel
    async fn commit_ref_async(
        &self,
        target_ref: &str,
        mut remaining: Vec<usize>,
        pending: &[PendingCommit],
        run: &mut RunState,
    ) -> Result<(), CompilerPoolError> {
        let delta_store = self.with_store(|s| s.supports_delta_commit())?;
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
            let MvccBatch {
                head_snap,
                batch,
                deferred,
            } = self.form_mvcc_batch(target_ref, delta_store, remaining, pending, run)?;
            remaining = deferred;
            if batch.is_empty() {
                continue;
            }
            let to_reanalyze: Vec<(usize, PendingCommit, Snapshot)> = if let Some(snap) = head_snap
            {
                let snap = Arc::new(snap);
                batch
                    .into_iter()
                    .filter_map(|index| {
                        pending
                            .get(index)
                            .cloned()
                            .map(|p| (index, p, snap.as_ref().clone()))
                    })
                    .collect()
            } else {
                let adapter_ref = self.adapter.as_ref();
                self.with_store(|s| {
                    batch
                        .into_iter()
                        .filter_map(|index| pending.get(index).cloned().map(|p| (index, p)))
                        .map(|(index, p)| {
                            let slice = load_reanalysis_slice_delta(s, adapter_ref, &p.tx)?;
                            Ok((index, p, slice))
                        })
                        .collect::<Result<Vec<_>, CommitError>>()
                })??
            };
            let adapter = Arc::clone(&self.adapter);
            let analyzed = tokio::task::spawn_blocking(move || {
                to_reanalyze
                    .into_iter()
                    .map(|(index, p, snap)| {
                        let res = reanalyze_tx(adapter.as_ref(), &snap, &p.tx);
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
            self.bisect_parallel(target_ref, delta_store, prepared, run)
                .await?;
        }
        Ok(())
    }

    // @sace-calls resolve_wave
    async fn bisect_parallel(
        &self,
        target_ref: &str,
        delta_store: bool,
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

            let (head_cid, head_commit, check_snap) = if delta_store {
                self.load_wave_check_slice_delta(target_ref, &wave)?
            } else {
                let (cid, commit, snap) = self.load_head(target_ref)?;
                (cid, commit, Arc::new(snap))
            };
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
                Arc::clone(&check_snap),
                writes_list,
                &mut run.suspect_slots,
            )
            .await?;
            run.report.validation_passes += wave_out.passes;
            run.report.worker_retries += wave_out.retries;

            let next_items = self.resolve_wave(
                target_ref,
                delta_store,
                (&head_cid, &head_commit, check_snap.as_ref()),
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

    // @sace-calls push_next_frontier
    fn resolve_wave(
        &self,
        target_ref: &str,
        delta_store: bool,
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

        let (_, _, check_snap) = head;
        let mut head_moved = false;
        let mut next_frontier: Vec<(Vec<Prepared>, bool)> = Vec::new();
        for (mut sub, outcome) in wave.into_iter().zip(outcomes) {
            match outcome {
                ValidationOutcome::Green(derived_writes) => {
                    if head_moved {
                        push_next_frontier(&mut next_frontier, sub, true);
                    } else {
                        match self.land_validated_batch(
                            self.adapter.as_ref(),
                            target_ref,
                            delta_store,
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
                            Landing::Rejected(err) => {
                                if sub.len() == 1 {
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
                    } else if !head_moved
                        && let Some(idx) = find_exclusive_culprit(
                            self.adapter.as_ref(),
                            &sub,
                            check_snap,
                            &failure,
                        )
                    {
                        run.report.bisects += 1;
                        let culprit = sub.remove(idx);
                        // Mechanically enforce hSound: validate `[culprit]` and `sub` concurrently
                        // in the next wave (O(1) 2 waves on a 2+ worker pool).
                        push_next_frontier(&mut next_frontier, vec![culprit], false);
                        push_next_frontier(&mut next_frontier, sub, false);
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
    // @sace-calls load_wave_check_slice_delta
    fn load_wave_check_slice_delta(
        &self,
        target_ref: &str,
        wave: &[Vec<Prepared>],
    ) -> Result<(CommitId, Commit, Arc<Snapshot>), CompilerPoolError> {
        let (cid, commit) = self.load_head_meta(target_ref)?;
        let adapter_ref = self.adapter.as_ref();
        let snap = self.with_store(|s| -> Result<Snapshot, CommitError> {
            let mut combined: Option<Snapshot> = None;
            for sub in wave {
                let tx = union_delta_tx(target_ref, (&cid, &commit), sub);
                let slice = load_check_slice_delta(s, adapter_ref, &tx, &commit.snapshot_id)?;
                match &mut combined {
                    None => combined = Some(slice.check_slice),
                    Some(acc) => {
                        acc.symbols.extend(slice.check_slice.symbols);
                        acc.containers.extend(slice.check_slice.containers);
                    }
                }
            }
            Ok(combined.unwrap_or_else(|| Snapshot {
                snapshot_id: commit.snapshot_id.clone(),
                ..Snapshot::default()
            }))
        })??;
        Ok((cid, commit, Arc::new(snap)))
    }
    /// Land a green delta `batch` onto `SqliteStore` (`O(k)` per tx) as one linear parent chain
    /// via `phase2_cas_delta`, after pre-verifying union decomposition and zero conflicts/collisions.
    // @sace-calls land_chain_delta
    pub(super) fn land_chain_delta(
        &self,
        adapter: &dyn LanguageAdapter,
        target_ref: &str,
        head: (&CommitId, &Commit),
        check_slice: &Snapshot,
        batch: &[Prepared],
        union_derived: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> Result<Landing, CompilerPoolError> {
        let (head_cid, head_commit) = head;
        let Some(per_tx) = compute_delta_chain_derived(
            adapter,
            check_slice,
            batch,
            head_commit.seq,
            union_derived,
        ) else {
            return Ok(Landing::Undecomposable);
        };
        Ok(self
            .with_store(|s| {
                build_and_commit_delta_chain(
                    s,
                    adapter,
                    target_ref,
                    head_cid,
                    head_commit,
                    batch,
                    &per_tx,
                )
            })?
            .map_err(CommitError::from)?)
    }
}

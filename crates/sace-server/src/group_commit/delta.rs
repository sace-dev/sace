//!
//! Validates per-tx derived-write decomposition, sequential write conflicts, sequential scope
//! collisions (including derived writes and symbols not yet deleted at step `i`), and live
//! container existence before publication. WAL readers never observe an unvalidated
//! intermediate commit, and any lost CAS maps cleanly to [`Landing::RefMoved`].
//! Atomic `SQLite` delta-chain preparation and single-transaction publication for [`GroupCommitter`].

use super::{Landing, Prepared, derived_matches};
use sace_engine::commit::{apply_overlay_full, build_authored_delta_step};
use sace_engine::{
    CommitEngine, CommitError, CommitPins, DeltaCommit, LanguageAdapter, ObjectStore, StoreError,
};
use sace_model::{
    Commit, CommitId, Container, ContainerId, ScopeKey, Snapshot, SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct DeltaChainStep {
    pub(super) derived: BTreeMap<SymbolId, SymbolVersion>,
}

/// Verify per-tx derived writes along the sequential chain match the green union pass's derived
/// writes and never clobber a peer's explicit write.
// @sace-calls compute_delta_chain_derived
pub(super) fn compute_delta_chain_derived(
    adapter: &dyn LanguageAdapter,
    check_slice: &Snapshot,
    batch: &[Prepared],
    base_seq: u64,
    union_derived: &BTreeMap<SymbolId, SymbolVersion>,
) -> Option<Vec<DeltaChainStep>> {
    let mut overlay = check_slice.clone();
    let mut per_tx = Vec::with_capacity(batch.len());
    let mut chain_derived: BTreeMap<SymbolId, String> = BTreeMap::new();
    let all_tx_writes: BTreeSet<SymbolId> = batch
        .iter()
        .flat_map(|p| p.tx.writes.keys().cloned())
        .collect();
    for (idx, p) in batch.iter().enumerate() {
        let derived = adapter.compute_derived_writes(&overlay, &p.tx.writes);
        if derived
            .keys()
            .any(|id| all_tx_writes.contains(id) && !p.tx.writes.contains_key(id))
        {
            return None;
        }
        chain_derived.extend(
            derived
                .iter()
                .map(|(id, sv)| (id.clone(), sv.contract.contract_hash.clone())),
        );
        let seq = base_seq + u64::try_from(idx).unwrap_or(0) + 1;
        overlay = apply_overlay_full(
            &overlay,
            &p.tx.writes,
            &derived,
            p.tx.container_ops(),
            &p.tx.order_touched,
            seq,
            None,
        );
        per_tx.push(DeltaChainStep { derived });
    }
    derived_matches(&chain_derived, union_derived).then_some(per_tx)
}

/// Check sequential per-step write conflict, scope collision (explicit + derived), and live
/// container existence for step `p` against the evolving overlay `head_snap_id + steps 0..i`.
#[expect(
    clippy::too_many_arguments,
    reason = "sequential per-step Phase 2 guard inputs over the evolving batch overlay"
)]
fn check_step_guards(
    store: &dyn ObjectStore,
    head_snap_id: &str,
    p: &Prepared,
    step_effective: &BTreeMap<SymbolId, &SymbolVersion>,
    step_all_written: &BTreeSet<SymbolId>,
    overlay_syms: &BTreeMap<SymbolId, SymbolVersion>,
    overlay_ctrs: &BTreeMap<ContainerId, Container>,
    modified_ids: &BTreeSet<SymbolId>,
) -> Result<Option<CommitError>, StoreError> {
    let write_ids: BTreeSet<SymbolId> = p.tx.writes.keys().cloned().collect();
    let base_written = store.get_symbols_in_snapshot(&p.tx.base_snapshot_id, &write_ids)?;
    let mut conflicts = Vec::new();
    for (sid, sv) in &p.tx.writes {
        let base_ver = base_written.get(sid).map_or(0, |s| s.sym_ver);
        let cur_ver = overlay_syms.get(sid).map_or(0, |s| s.sym_ver);
        if base_ver != cur_ver {
            let absent_at_base = !base_written.contains_key(sid);
            if let Some(err) =
                CommitEngine::concurrent_create(sid, sv, absent_at_base, overlay_syms.get(sid))
            {
                return Ok(Some(err));
            }
            conflicts.push(sid.clone());
        }
    }
    if !conflicts.is_empty() {
        return Ok(Some(CommitError::WriteConflict(conflicts)));
    }

    let mut step_keys: BTreeMap<ScopeKey, SymbolId> = BTreeMap::new();
    let mut exclude: BTreeSet<SymbolId> = modified_ids.clone();
    exclude.extend(step_all_written.iter().cloned());
    for (sid, sv) in step_effective {
        if !sv.alive {
            continue;
        }
        let key = sv.scope_key();
        if let Some(existing) = step_keys.insert(key.clone(), sid.clone()) {
            return Ok(Some(CommitError::ScopeCollision {
                key: Box::new(key),
                existing,
            }));
        }
        if let Some(existing) = modified_ids.iter().find(|other_id| {
            !step_all_written.contains(*other_id)
                && overlay_syms
                    .get(*other_id)
                    .is_some_and(|other| other.alive && other.scope_key() == key)
        }) {
            return Ok(Some(CommitError::ScopeCollision {
                key: Box::new(key),
                existing: existing.clone(),
            }));
        }
        if let Some(existing) =
            store.find_scope_collision_in_snapshot(head_snap_id, &key, &exclude)?
        {
            return Ok(Some(CommitError::ScopeCollision {
                key: Box::new(key),
                existing,
            }));
        }
        if !overlay_ctrs.contains_key(&sv.container_id) {
            let cid = sv.container_id.clone();
            let existed_at_base = store
                .get_containers_in_snapshot(&p.tx.base_snapshot_id, &BTreeSet::from([cid.clone()]))?
                .contains_key(&cid);
            return Ok(Some(if existed_at_base {
                CommitError::ContainerConflict(vec![cid])
            } else {
                CommitError::ContainerNotFound(cid)
            }));
        }
    }
    Ok(None)
}

/// Verify each sequential Phase 2 guard before atomically publishing the delta chain.
// @sace-calls build_and_commit_delta_chain
pub(super) fn build_and_commit_delta_chain(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    target_ref: &str,
    head_cid: &CommitId,
    head_commit: &Commit,
    batch: &[Prepared],
    per_tx: &[DeltaChainStep],
) -> Result<Landing, StoreError> {
    if batch.is_empty() || batch.len() != per_tx.len() {
        return Ok(Landing::Undecomposable);
    }
    let actual_cid = store.get_ref(target_ref)?;
    if actual_cid != *head_cid {
        return Ok(Landing::RefMoved {
            head_commit: actual_cid,
        });
    }
    let source_backed = store.has_source_revision(head_cid)?;
    let head_snap_id = &head_commit.snapshot_id;
    let mut all_syms: BTreeSet<SymbolId> = BTreeSet::new();
    for (p, step) in batch.iter().zip(per_tx) {
        all_syms.extend(p.tx.writes.keys().cloned());
        all_syms.extend(step.derived.keys().cloned());
    }
    let mut overlay_syms = store.get_symbols_in_snapshot(head_snap_id, &all_syms)?;
    let mut all_ctrs: BTreeSet<ContainerId> = BTreeSet::new();
    for (p, step) in batch.iter().zip(per_tx) {
        for sv in p.tx.writes.values().chain(step.derived.values()) {
            all_ctrs.insert(sv.container_id.clone());
        }
    }
    for sv in overlay_syms.values() {
        all_ctrs.insert(sv.container_id.clone());
    }
    let mut overlay_ctrs = store.get_containers_in_snapshot(head_snap_id, &all_ctrs)?;

    let mut modified_ids: BTreeSet<SymbolId> = BTreeSet::new();
    let mut cur_cid = head_cid.clone();
    let mut cur_snap_id = head_snap_id.clone();
    let mut cur_seq = head_commit.seq;
    let mut owned_steps = Vec::with_capacity(batch.len());

    for (p, step) in batch.iter().zip(per_tx) {
        let mut step_effective: BTreeMap<SymbolId, &SymbolVersion> = BTreeMap::new();
        for (id, sv) in &step.derived {
            step_effective.insert(id.clone(), sv);
        }
        for (id, sv) in &p.tx.writes {
            step_effective.insert(id.clone(), sv);
        }
        let step_all_written: BTreeSet<SymbolId> = step_effective.keys().cloned().collect();
        if let Some(err) = check_step_guards(
            store,
            head_snap_id,
            p,
            &step_effective,
            &step_all_written,
            &overlay_syms,
            &overlay_ctrs,
            &modified_ids,
        )? {
            return Ok(if batch.len() == 1 {
                Landing::Rejected(err)
            } else {
                Landing::Undecomposable
            });
        }
        let prev_written: BTreeMap<SymbolId, SymbolVersion> = step_all_written
            .iter()
            .filter_map(|id| overlay_syms.get(id).map(|sv| (id.clone(), sv.clone())))
            .collect();
        let mut step_ctr_ids: BTreeSet<ContainerId> = BTreeSet::new();
        for (id, sv) in &step_effective {
            step_ctr_ids.insert(sv.container_id.clone());
            if let Some(prev) = prev_written.get(id) {
                step_ctr_ids.insert(prev.container_id.clone());
            }
        }
        let prev_ctrs: BTreeMap<ContainerId, Container> = step_ctr_ids
            .iter()
            .filter_map(|cid| overlay_ctrs.get(cid).map(|c| (cid.clone(), c.clone())))
            .collect();
        let owned = build_authored_delta_step(
            &p.tx,
            &step.derived,
            &p.meta,
            (&cur_cid, &cur_snap_id, cur_seq),
            &prev_written,
            &prev_ctrs,
            source_backed,
        );
        for (id, sv) in &owned.delta_symbols {
            overlay_syms.insert(id.clone(), sv.clone());
            modified_ids.insert(id.clone());
        }
        for (cid, ctr) in &owned.delta_containers {
            overlay_ctrs.insert(cid.clone(), ctr.clone());
        }
        cur_cid.clone_from(&owned.commit.commit_id);
        cur_snap_id.clone_from(&owned.new_snapshot_id);
        cur_seq = owned.commit.seq;
        owned_steps.push(owned);
    }

    let projected: Vec<(DeltaCommit<'_>, _)> = owned_steps
        .iter()
        .zip(batch)
        .map(|(step, prepared)| (step.as_delta_commit(CommitPins::NONE), &prepared.tx))
        .collect();
    match store.commit_projected_delta_chain(&projected, adapter) {
        Ok(tip) => {
            let commits = owned_steps.into_iter().map(|s| s.commit).collect();
            Ok(Landing::Published { commits, tip })
        }
        Err(StoreError::CasFailed { actual, .. }) => Ok(Landing::RefMoved {
            head_commit: actual.unwrap_or_default(),
        }),
        Err(e @ StoreError::SourceProjection { .. }) => Ok(Landing::Rejected(e.into())),
        Err(e) => Err(e),
    }
}

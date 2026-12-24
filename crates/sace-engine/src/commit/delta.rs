use super::analysis::{
    contract_peer_seeds, load_slice_with_drift, peer_patterns, reanalyze_tx, store_peer_versions,
};
use super::overlay::{
    StoreView, apply_container_writes, container_guards, reconcile_members_in_order,
};
use super::{CheckedTx, CommitEngine, CommitError, CommitMeta, TxHandle};
use crate::adapter::LanguageAdapter;
use crate::store::{CommitPins, DeltaCommit, ObjectStore};
use sace_model::{
    AdapterAdvisory, Commit, CommitId, Container, ContainerId, Snapshot, SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};

/// Store-only half of [`phase1_check_delta`] ([`load_check_slice_delta`]): everything Phase 1
/// reads from the store, so a caller can cut it under a short store lock and validate it on a
/// pooled compiler worker holding no lock ([`phase1_check_delta_on_slice`]).
#[derive(Debug, Clone)]
pub struct DeltaCheckSlice {
    /// Snapshot the slice was cut from (`tx.base`, or a later `HEAD` after a stale Phase 2).
    pub check_snap_id: String,
    /// Dependency-closed `O(k)` slice of `check_snap_id` (`SACE.Sync.slice_validation_equiv`).
    pub check_slice: Snapshot,
    /// Containers this tx reorders or whose metadata it rewrites: their live members are
    /// re-validated (Phase 1) and must be unchanged at `HEAD` (staleness guard (e)).
    pub member_guarded: BTreeSet<ContainerId>,
}

/// Result of [`phase1_check_delta`]: a Phase 1 validation over an `O(k)` closure slice, which
/// [`phase2_cas_delta`] checks for staleness against `HEAD` by `O(k)` point queries only.
#[derive(Debug, Clone)]
pub struct CheckedDeltaTx {
    /// Snapshot Phase 1 validated against (staleness guards are vacuous while `HEAD` is it).
    pub check_snap_id: String,
    /// The `O(k)` closure slice of `check_snap_id` Phase 1 validated.
    pub check_slice: Snapshot,
    /// Phase 1 outcome over `check_slice` (derived writes, checked set, overlay).
    pub checked: CheckedTx,
    /// See [`DeltaCheckSlice::member_guarded`].
    pub member_guarded: BTreeSet<ContainerId>,
}

/// Result of [`phase2_cas_delta`]: the serialized, compiler-free half of a split two-phase
/// commit on a delta store (`ObjectStore::supports_delta_commit`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase2DeltaOutcome {
    /// The tx landed on `HEAD` as an `O(k)` delta commit. `fast_forward` is `true` when `HEAD`
    /// was still `tx.base`.
    Landed { commit: Commit, fast_forward: bool },
    /// `HEAD` moved in a way that may invalidate the Phase 1 result: re-run Phase 1 against
    /// `head_snapshot_id` (OUTSIDE any lock) and call [`phase2_cas_delta`] again. Only the id:
    /// a full `Snapshot` is never materialized.
    Stale {
        head_commit: CommitId,
        head_snapshot_id: String,
    },
}

/// Store-only half of [`reanalyze_tx_delta`]: the `O(k)` closure slice (at `tx.base`) of the
/// containers `tx` touches, the containers of its written symbols' current outgoing
/// dependencies, and their contract peers. Never calls `get_snapshot`.
pub fn load_reanalysis_slice_delta(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
) -> Result<Snapshot, CommitError> {
    let mut seeds = CommitEngine::tx_seed_containers(tx, &[]);
    let mut dep_ids: BTreeSet<SymbolId> = BTreeSet::new();
    for sv in tx.writes.values() {
        dep_ids.extend(sv.resolved_deps());
    }
    dep_ids.retain(|d| !tx.writes.contains_key(d));
    for dep in store
        .get_symbols_in_snapshot(&tx.base_snapshot_id, &dep_ids)?
        .values()
    {
        seeds.insert(dep.container_id.clone());
    }
    seeds.extend(contract_peer_seeds(
        store,
        adapter,
        &tx.base_snapshot_id,
        tx.writes.values(),
    )?);
    Ok(store.get_closure_snapshot(&tx.base_snapshot_id, &seeds)?)
}

/// Delta-store counterpart of [`reanalyze_tx`]: `tx` with every staged body re-extracted (refs +
/// contract) against `base + staged` over ONLY the `O(k)` closure slice of
/// [`load_reanalysis_slice_delta`], exactly as [`CommitEngine::commit_with_meta`] does on a
/// delta store. Feed the result to [`phase1_check_delta`] and then [`phase2_cas_delta`].
pub fn reanalyze_tx_delta(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
) -> Result<TxHandle, CommitError> {
    let base_slice = load_reanalysis_slice_delta(store, adapter, tx)?;
    reanalyze_tx(adapter, &base_slice, tx)
}

/// Store-only half of [`phase1_check_delta`]: cut the dependency-closed `O(k)` slice of
/// `check_snap_id` that Phase 1 validates `tx` (already re-extracted by [`reanalyze_tx_delta`])
/// against. Seeds: every container `tx` writes, reorders or creates / edits / deletes, the
/// containers of the staged writes' outgoing dependencies, the old container and every reverse
/// caller of each face-changed write, contract peers, and `disk_drift_seeds`.
pub fn load_check_slice_delta(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    check_snap_id: &str,
) -> Result<DeltaCheckSlice, CommitError> {
    let write_ids: BTreeSet<SymbolId> = tx.writes.keys().cloned().collect();
    let chk_written = store.get_symbols_in_snapshot(check_snap_id, &write_ids)?;
    let mut seed_ctrs = CommitEngine::tx_seed_containers(tx, &[]);
    let mut impacted_ids: BTreeSet<SymbolId> = BTreeSet::new();
    // Containers of every (re-extracted) outgoing dependency of a staged write: a newly
    // added edge may point into a container no base member references yet.
    let mut write_dep_ids: BTreeSet<SymbolId> = BTreeSet::new();
    for sv in tx.writes.values() {
        if sv.alive {
            write_dep_ids.extend(sv.resolved_deps());
        }
    }
    write_dep_ids.retain(|d| !tx.writes.contains_key(d));
    if !write_dep_ids.is_empty() {
        for dep in store
            .get_symbols_in_snapshot(check_snap_id, &write_dep_ids)?
            .values()
        {
            seed_ctrs.insert(dep.container_id.clone());
        }
    }
    for (sym_id, sv) in &tx.writes {
        let old_face = chk_written.get(sym_id).map(SymbolVersion::face);
        let new_face = Some(sv.face());
        if old_face != new_face {
            if let Some(old_sv) = chk_written.get(sym_id) {
                seed_ctrs.insert(old_sv.container_id.clone());
            }
            impacted_ids.extend(store.reverse_callers_in_snapshot(check_snap_id, sym_id)?);
        }
    }
    if !impacted_ids.is_empty() {
        let imp_syms = store.get_symbols_in_snapshot(check_snap_id, &impacted_ids)?;
        for sv in imp_syms.values() {
            seed_ctrs.insert(sv.container_id.clone());
        }
    }
    seed_ctrs.extend(contract_peer_seeds(
        store,
        adapter,
        check_snap_id,
        tx.writes.values(),
    )?);
    // Plus every container where `HEAD` differs from the on-disk checkout (`disk_drift_seeds`)
    // and every declared auxiliary file; never silently drop unbounded drift (#137).
    let check_slice = load_slice_with_drift(store, adapter, tx, check_snap_id, &mut seed_ctrs)?;
    let mut member_guarded: BTreeSet<ContainerId> = tx.order_touched.clone();
    member_guarded.extend(tx.container_writes.keys().cloned());
    Ok(DeltaCheckSlice {
        check_snap_id: check_snap_id.to_string(),
        check_slice,
        member_guarded,
    })
}

/// Adapter-only half of [`phase1_check_delta`] (no store access, runnable on any worker with no
/// lock held): [`CommitEngine::phase1_check_full`] over `slice.check_slice`.
pub fn phase1_check_delta_on_slice(
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    slice: DeltaCheckSlice,
) -> Result<CheckedDeltaTx, CommitError> {
    let checked = CommitEngine::phase1_check_full(
        adapter,
        &slice.check_slice,
        &tx.writes,
        &tx.order_touched,
        tx.container_ops(),
    )?;
    Ok(CheckedDeltaTx {
        check_snap_id: slice.check_snap_id,
        check_slice: slice.check_slice,
        checked,
        member_guarded: slice.member_guarded,
    })
}

/// Phase 1 of a delta-native split commit (pure w.r.t. the store: reads only, runnable outside
/// every write / commit lock): scoped validation of `tx` (from [`reanalyze_tx_delta`]) over ONLY
/// the `O(k)` closure slice of `check_snap_id` plus `disk_drift_seeds`. Equals
/// [`load_check_slice_delta`] followed by [`phase1_check_delta_on_slice`].
pub fn phase1_check_delta(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    check_snap_id: &str,
) -> Result<CheckedDeltaTx, CommitError> {
    let slice = load_check_slice_delta(store, adapter, tx, check_snap_id)?;
    phase1_check_delta_on_slice(adapter, tx, slice)
}

/// Phase 2 staleness of a delta Phase 1 result against `HEAD` (`head_snap_id`, `!=` the checked
/// snapshot): every guard of `proofs/SACE/Commit.lean` via `O(k)` indexed point queries, with the
/// multi-dependency `deps(writes) ∪ deps(impacted)` CAS set of `proofs/SACE/NetworkTxServer.lean`.
fn delta_is_stale(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    cd: &CheckedDeltaTx,
    head_snap_id: &str,
    head_written: &BTreeMap<SymbolId, SymbolVersion>,
    all_written: &BTreeSet<SymbolId>,
) -> Result<bool, CommitError> {
    let checked = &cd.checked;
    let check_slice = &cd.check_slice;

    // (a) Derived write conflict against check_snapshot
    for sym_id in checked.derived_writes.keys() {
        let head_ver = head_written.get(sym_id).map_or(0, |s| s.sym_ver);
        let chk_ver = check_slice.symbols.get(sym_id).map_or(0, |s| s.sym_ver);
        if head_ver != chk_ver {
            return Ok(true);
        }
    }

    // (b) Order-sensitive container staleness; (b') external-imports staleness
    let mut ctrs_to_verify = tx.order_touched.clone();
    for sym_id in &checked.checked_set {
        if let Some(sv) = checked.overlay.symbols.get(sym_id)
            && sv.alive
        {
            ctrs_to_verify.insert(sv.container_id.clone());
        }
    }
    let head_ctrs = store.get_containers_in_snapshot(head_snap_id, &ctrs_to_verify)?;
    for cid in &ctrs_to_verify {
        let head_ctr = head_ctrs.get(cid);
        let chk_ctr = check_slice.containers.get(cid);
        let sensitive = head_ctr.is_some_and(|c| c.ordering_sensitive)
            || chk_ctr.is_some_and(|c| c.ordering_sensitive);
        if (sensitive && head_ctr != chk_ctr)
            || head_ctr.map(|c| &c.external_imports) != chk_ctr.map(|c| &c.external_imports)
        {
            return Ok(true);
        }
    }

    // (c) Outgoing dep face & order_rank staleness for ALL checked symbols (Lean 4 multi-dep guard!)
    let mut dep_ids: BTreeSet<SymbolId> = BTreeSet::new();
    for sym_id in &checked.checked_set {
        if let Some(sv) = checked.overlay.symbols.get(sym_id)
            && sv.alive
        {
            for d in sv.resolved_deps() {
                if !all_written.contains(&d) {
                    dep_ids.insert(d);
                }
            }
        }
    }
    let head_deps = store.get_symbols_in_snapshot(head_snap_id, &dep_ids)?;
    for dep_id in &dep_ids {
        let head_dep = head_deps.get(dep_id);
        let chk_dep = check_slice.symbols.get(dep_id);
        let face_eq = head_dep.map(SymbolVersion::face) == chk_dep.map(SymbolVersion::face);
        let rank_eq = head_dep.map(|d| d.order_rank) == chk_dep.map(|d| d.order_rank);
        if !face_eq || !rank_eq {
            return Ok(true);
        }
    }

    // (d) Incoming dependent staleness at HEAD for every symbol whose face changed
    for sym_id in all_written {
        let old_face_head = head_written.get(sym_id).map(SymbolVersion::face);
        let new_face_head = checked.overlay.symbols.get(sym_id).map(SymbolVersion::face);
        if old_face_head != new_face_head {
            let mut callers_head = store.reverse_callers_in_snapshot(head_snap_id, sym_id)?;
            callers_head.retain(|d| !all_written.contains(d));
            let head_caller_syms = store.get_symbols_in_snapshot(head_snap_id, &callers_head)?;
            for dep in &callers_head {
                let head_ver = head_caller_syms.get(dep).map_or(0, |s| s.sym_ver);
                let chk_ver = check_slice.symbols.get(dep).map_or(0, |s| s.sym_ver);
                if head_ver != chk_ver || !checked.checked_set.contains(dep) {
                    return Ok(true);
                }
            }
        }
    }

    // (e) Non-written symbols residing in `order_touched` containers, or in containers whose
    //     metadata this tx rewrites, at HEAD
    for cid in &cd.member_guarded {
        for sv in store.container_members_in_snapshot(head_snap_id, cid)? {
            if !all_written.contains(&sv.symbol_id) {
                let chk_ver = check_slice
                    .symbols
                    .get(&sv.symbol_id)
                    .map_or(0, |s| s.sym_ver);
                if sv.sym_ver != chk_ver {
                    return Ok(true);
                }
            }
        }
    }

    // (f) Contract-peer staleness: the live peers of every contract a write binds to (found by
    //     body grep, since they may share no edge with this tx) unchanged.
    let patterns = peer_patterns(adapter, tx.writes.values());
    Ok(!patterns.is_empty()
        && store_peer_versions(store, &cd.check_snap_id, &patterns, all_written)?
            != store_peer_versions(store, head_snap_id, &patterns, all_written)?)
}

/// Phase 2 ONLY of a delta-native split commit (no adapter validation, no compiler, `O(k)` RAM
/// and `O(k)` bytes written): the serialized CAS half whose Phase 1 (`checked_delta`, from
/// [`phase1_check_delta`] over [`reanalyze_tx_delta`]'s writes) ran outside every lock. The
/// caller MUST serialize calls per ref. Shared verbatim with [`CommitEngine::commit_with_meta`]'s
/// delta path, so the two can never drift.
///
/// - Write conflict vs `tx.base` (incl. a concurrent same-scope create) and scope collision at
///   `HEAD` (`find_scope_collision_in_snapshot`): `Err`.
/// - Container write / path / live-container / non-empty-delete guards: `Err`.
/// - Every staleness guard (a)-(f) via `O(k)` point queries against `HEAD` (vacuous while `HEAD`
///   is `checked_delta.check_snap_id`): [`Phase2DeltaOutcome::Stale`] (re-run Phase 1 on `HEAD`).
/// - Otherwise stamps `next_seq` and lands ONLY the `k` changed symbols / containers through
///   `ObjectStore::commit_delta_full` (a lost ref race is `Err(Store(CasFailed))`).
///
/// The tx's GC pins in `pins.release` ([`CommitPins`]) are released in the same atomic step as
/// a landed commit (and kept otherwise); any other pin of the tx is its owner's to release once
/// the tx is closed.
pub fn phase2_cas_delta(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    checked_delta: &CheckedDeltaTx,
    meta: &CommitMeta,
    pins: CommitPins<'_>,
) -> Result<Phase2DeltaOutcome, CommitError> {
    phase2_cas_delta_with_policy(
        store,
        adapter,
        tx,
        checked_delta,
        meta,
        &sace_model::CallerPolicyScope::unrestricted_admin(),
        pins,
        |_, _, _| {
            Ok((
                sace_model::RepoPolicy::default(),
                crate::policy::no_test_classification,
            ))
        },
    )
}

/// Lands a split commit with policy read from the same snapshot used for CAS.
///
/// `pins` are the committing tx's own GC pins ([`CommitPins`]): `release` ones are dropped in
/// the same atomic step as the landed commit and kept when it is refused or loses its CAS.
///
/// # Errors
/// Returns any commit error, including policy load failures and policy denials.
#[expect(
    clippy::too_many_arguments,
    reason = "the phase-2 inputs plus the committing tx's own pins; a struct would only rename them"
)]
pub fn phase2_cas_delta_with_policy(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    checked_delta: &CheckedDeltaTx,
    meta: &CommitMeta,
    caller: &sace_model::CallerPolicyScope,
    pins: CommitPins<'_>,
    load_policy: impl FnOnce(
        &dyn ObjectStore,
        &str,
        &CommitId,
    ) -> Result<
        (sace_model::RepoPolicy, crate::policy::TestClassifier),
        CommitError,
    >,
) -> Result<Phase2DeltaOutcome, CommitError> {
    phase2_cas_delta_with_advisories(
        store,
        adapter,
        tx,
        checked_delta,
        meta,
        caller,
        pins,
        load_policy,
    )
    .map(|(outcome, _)| outcome)
}

/// Land a split commit and return warnings from the policy at the CAS parent.
///
/// # Errors
/// Returns the same errors as [`phase2_cas_delta_with_policy`].
#[expect(
    clippy::too_many_arguments,
    reason = "the phase-2 inputs plus the committing tx's own pins; a struct would only rename them"
)]
pub fn phase2_cas_delta_with_advisories(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    checked_delta: &CheckedDeltaTx,
    meta: &CommitMeta,
    caller: &sace_model::CallerPolicyScope,
    pins: CommitPins<'_>,
    load_policy: impl FnOnce(
        &dyn ObjectStore,
        &str,
        &CommitId,
    ) -> Result<
        (sace_model::RepoPolicy, crate::policy::TestClassifier),
        CommitError,
    >,
) -> Result<(Phase2DeltaOutcome, Vec<AdapterAdvisory>), CommitError> {
    let checked = &checked_delta.checked;
    let write_ids: BTreeSet<SymbolId> = tx.writes.keys().cloned().collect();
    let base_written = store.get_symbols_in_snapshot(&tx.base_snapshot_id, &write_ids)?;

    let head_cid = store.get_ref(&tx.target_ref)?;
    let head_commit = store.get_commit(&head_cid)?;
    let head_snap_id = head_commit.snapshot_id.clone();
    let fast_forward = head_cid == tx.base_commit;

    let all_written: BTreeSet<SymbolId> = tx
        .writes
        .keys()
        .chain(checked.derived_writes.keys())
        .cloned()
        .collect();

    // Guard 1: Write conflict against `tx.base`
    let head_written = store.get_symbols_in_snapshot(&head_snap_id, &all_written)?;
    let mut conflicts = Vec::new();
    for (sym_id, sv) in &tx.writes {
        let base_ver = base_written.get(sym_id).map_or(0, |s| s.sym_ver);
        let head_ver = head_written.get(sym_id).map_or(0, |s| s.sym_ver);
        if base_ver != head_ver {
            let absent_at_base = !base_written.contains_key(sym_id);
            if let Some(err) = CommitEngine::concurrent_create(
                sym_id,
                sv,
                absent_at_base,
                head_written.get(sym_id),
            ) {
                return Err(err);
            }
            conflicts.push(sym_id.clone());
        }
    }
    if !conflicts.is_empty() {
        return Err(CommitError::WriteConflict(conflicts));
    }

    // Guard 2: O(1) indexed scope/namespace collision check at HEAD
    for sv in tx.writes.values() {
        if !sv.alive {
            continue;
        }
        let key = sv.scope_key();
        if let Some(existing) =
            store.find_scope_collision_in_snapshot(&head_snap_id, &key, &all_written)?
        {
            return Err(CommitError::ScopeCollision {
                key: Box::new(key),
                existing,
            });
        }
    }

    // Guard 2b: O(k) indexed container write / path / live-container / non-empty guards
    container_guards(
        tx,
        &StoreView {
            store: &*store,
            snapshot_id: &tx.base_snapshot_id,
        },
        &StoreView {
            store: &*store,
            snapshot_id: &head_snap_id,
        },
    )?;

    // Guard 3: O(k) staleness check (all Lean 4 guards; vacuous while HEAD is the checked snapshot)
    if head_snap_id != checked_delta.check_snap_id
        && delta_is_stale(
            &*store,
            adapter,
            tx,
            checked_delta,
            &head_snap_id,
            &head_written,
            &all_written,
        )?
    {
        return Ok((
            Phase2DeltaOutcome::Stale {
                head_commit: head_cid,
                head_snapshot_id: head_snap_id,
            },
            Vec::new(),
        ));
    }

    let (policy, classify) = load_policy(store, &head_snap_id, &head_cid)?;
    CommitEngine::check_commit_policy_with_adapter(
        store,
        tx,
        &head_snap_id,
        &checked.derived_writes,
        &policy,
        caller,
        classify,
        Some(adapter),
    )?;

    if !policy.adapter_rules.is_empty() && checked_delta.check_snap_id != head_snap_id {
        return Ok((
            Phase2DeltaOutcome::Stale {
                head_commit: head_cid,
                head_snapshot_id: head_snap_id,
            },
            Vec::new(),
        ));
    }
    let warnings = checked.check_adapter_advisories(&policy, adapter)?;

    let step = step_onto(&*store, tx, &checked.derived_writes, meta, &head_commit)?;
    store.commit_projected_delta(step.as_delta_commit(pins), adapter, tx)?;
    Ok((
        Phase2DeltaOutcome::Landed {
            commit: step.commit,
            fast_forward,
        },
        warnings,
    ))
}

/// The delta that lands `tx` on `head`: only containers touched by writes, derived writes and
/// container operations are loaded.
// @sace-calls build_authored_delta_step
fn step_onto(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    derived_writes: &BTreeMap<SymbolId, SymbolVersion>,
    meta: &CommitMeta,
    head: &Commit,
) -> Result<OwnedDeltaStep, CommitError> {
    let ops = tx.container_ops();
    let written: BTreeSet<SymbolId> = tx
        .writes
        .keys()
        .chain(derived_writes.keys())
        .cloned()
        .collect();
    let head_written = store.get_symbols_in_snapshot(&head.snapshot_id, &written)?;
    let mut ctr_ids: BTreeSet<ContainerId> = tx.order_touched.clone();
    ctr_ids.extend(ops.writes.keys().cloned());
    for (id, sv) in derived_writes.iter().chain(tx.writes.iter()) {
        ctr_ids.insert(sv.container_id.clone());
        if let Some(prev) = head_written.get(id) {
            ctr_ids.insert(prev.container_id.clone());
        }
    }
    for cid in ops.deleted {
        ctr_ids.remove(cid);
    }
    let head_ctrs = store.get_containers_in_snapshot(&head.snapshot_id, &ctr_ids)?;
    Ok(build_authored_delta_step(
        tx,
        derived_writes,
        meta,
        (&head.commit_id, &head.snapshot_id, head.seq),
        &head_written,
        &head_ctrs,
        store.has_source_revision(&head.commit_id)?,
    ))
}

/// Whether the store could write the files of `tx` on top of `head`, for a dry run: what
/// [`phase2_cas_delta`] does after its guards, without landing it.
///
/// # Errors
/// The refusal that the commit would get.
// @sace-calls step_onto
pub fn check_projected_files(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    checked: &CheckedDeltaTx,
    head: &Commit,
) -> Result<(), CommitError> {
    let derived = &checked.checked.derived_writes;
    let step = step_onto(store, tx, derived, &CommitMeta::default(), head)?;
    let delta = step.as_delta_commit(CommitPins::NONE);
    Ok(store.check_projected_delta(delta, adapter, tx)?)
}

/// Owned inputs for one step in a linear delta commit chain ([`ObjectStore::commit_delta_chain_cas`]).
#[derive(Debug, Clone)]
pub struct OwnedDeltaStep {
    pub ref_name: String,
    pub expected_parent_commit: CommitId,
    pub parent_snapshot_id: String,
    pub new_snapshot_id: String,
    pub commit: Commit,
    pub delta_symbols: BTreeMap<SymbolId, SymbolVersion>,
    pub delta_containers: BTreeMap<ContainerId, Container>,
    pub deleted_containers: BTreeSet<ContainerId>,
}

impl OwnedDeltaStep {
    /// Borrow this step as a [`DeltaCommit`] with caller-supplied GC `pins`.
    #[must_use]
    // @sace-calls as_delta_commit
    pub fn as_delta_commit<'a>(&'a self, pins: CommitPins<'a>) -> DeltaCommit<'a> {
        DeltaCommit {
            ref_name: &self.ref_name,
            expected_parent_commit: &self.expected_parent_commit,
            parent_snapshot_id: &self.parent_snapshot_id,
            new_snapshot_id: &self.new_snapshot_id,
            commit: &self.commit,
            delta_symbols: &self.delta_symbols,
            delta_containers: &self.delta_containers,
            deleted_containers: &self.deleted_containers,
            pins,
        }
    }
}

/// Build one provenance-stamped delta commit step onto `(parent_cid, parent_snap_id, parent_seq)`
/// using the exact snapshot-id and provenance encoding of [`phase2_cas_delta_with_advisories`].
#[expect(
    clippy::too_many_arguments,
    reason = "mirrors phase2_cas_delta_with_advisories delta-step inputs directly"
)]
// @sace-calls build_delta_step
pub fn build_delta_step(
    tx: &TxHandle,
    derived_writes: &BTreeMap<SymbolId, SymbolVersion>,
    meta: &CommitMeta,
    parent_cid: &CommitId,
    parent_snap_id: &str,
    parent_seq: u64,
    prev_written: &BTreeMap<SymbolId, SymbolVersion>,
    prev_ctrs: &BTreeMap<ContainerId, Container>,
) -> OwnedDeltaStep {
    build_authored_delta_step(
        tx,
        derived_writes,
        meta,
        (parent_cid, parent_snap_id, parent_seq),
        prev_written,
        prev_ctrs,
        false,
    )
}

#[doc(hidden)]
pub fn build_authored_delta_step(
    tx: &TxHandle,
    derived_writes: &BTreeMap<SymbolId, SymbolVersion>,
    meta: &CommitMeta,
    (parent_cid, parent_snap_id, parent_seq): (&CommitId, &str, u64),
    prev_written: &BTreeMap<SymbolId, SymbolVersion>,
    prev_ctrs: &BTreeMap<ContainerId, Container>,
    source_parent: bool,
) -> OwnedDeltaStep {
    let ops = tx.container_ops();
    let all_written: BTreeSet<SymbolId> = tx
        .writes
        .keys()
        .chain(derived_writes.keys())
        .cloned()
        .collect();
    let next_seq = parent_seq + 1;
    let mut delta_syms: BTreeMap<SymbolId, SymbolVersion> = BTreeMap::new();
    for (id, sv) in derived_writes {
        let mut copy = sv.clone();
        copy.sym_ver = next_seq;
        copy.rehash();
        delta_syms.insert(id.clone(), copy);
    }
    for (id, sv) in &tx.writes {
        let mut copy = sv.clone();
        copy.sym_ver = next_seq;
        copy.rehash();
        delta_syms.insert(id.clone(), copy);
    }
    let mut next_ctrs = prev_ctrs.clone();
    apply_container_writes(&mut next_ctrs, ops, &tx.order_touched, next_seq);
    for cid in &tx.order_touched {
        if let Some(ctr) = next_ctrs.get_mut(cid) {
            ctr.order_ver = next_seq;
            ctr.rehash();
        }
    }
    reconcile_members_in_order(
        &mut next_ctrs,
        prev_written,
        delta_syms.values(),
        &tx.order_touched,
    );
    let delta_ctrs: BTreeMap<ContainerId, Container> = next_ctrs
        .into_iter()
        .filter(|(cid, c)| {
            tx.order_touched.contains(cid)
                || prev_ctrs
                    .get(cid)
                    .is_none_or(|h| h.container_hash != c.container_hash)
        })
        .collect();
    let deleted_vec: Vec<&ContainerId> = ops.deleted.iter().collect();
    let source_roots: Vec<_> = tx
        .staged_source_writes
        .iter()
        .map(|(path, source)| (path, sace_model::sha256_hex(source.content.as_bytes())))
        .collect();
    let delta_snap_id = |sym_roots: &[(&String, &String)], ctr_roots: &[(&String, &String)]| {
        if source_parent || !source_roots.is_empty() {
            sace_model::content_hash(&(
                "source-delta",
                parent_cid,
                parent_snap_id,
                &tx.target_ref,
                &tx.agent_id,
                &meta.message,
                meta.timestamp_ms,
                sym_roots,
                ctr_roots,
                &deleted_vec,
                &source_roots,
            ))
        } else if deleted_vec.is_empty() {
            sace_model::content_hash(&("delta", parent_snap_id, sym_roots, ctr_roots))
        } else {
            sace_model::content_hash(&("delta", parent_snap_id, sym_roots, ctr_roots, &deleted_vec))
        }
    };
    let sym_roots: Vec<(&String, &String)> = delta_syms
        .iter()
        .map(|(id, sv)| (id, &sv.version_hash))
        .collect();
    let ctr_roots: Vec<(&String, &String)> = delta_ctrs
        .iter()
        .map(|(id, c)| (id, &c.container_hash))
        .collect();
    let prov_snap_id = delta_snap_id(&sym_roots, &ctr_roots);
    let prov_commit = Commit::new(
        vec![parent_cid.clone()],
        prov_snap_id,
        tx.agent_id.clone(),
        next_seq,
        all_written,
    )
    .with_meta(meta.message.clone(), meta.timestamp_ms);
    for (id, copy) in &mut delta_syms {
        let prev = prev_written.get(id);
        let body_changed =
            prev.is_none_or(|p| p.body_hash != copy.body_hash || p.contract != copy.contract);
        let meta_changed = prev.is_none_or(|p| {
            p.display_name != copy.display_name
                || p.namespace != copy.namespace
                || p.container_id != copy.container_id
                || p.parent_id != copy.parent_id
                || p.alive != copy.alive
                || p.visibility != copy.visibility
        });
        if body_changed {
            copy.body_commit.clone_from(&prov_commit.commit_id);
        }
        if meta_changed {
            copy.meta_commit.clone_from(&prov_commit.commit_id);
        }
        copy.last_commit.clone_from(&prov_commit.commit_id);
        copy.rehash();
    }
    let final_sym_roots: Vec<(&String, &String)> = delta_syms
        .iter()
        .map(|(id, sv)| (id, &sv.version_hash))
        .collect();
    let final_snap_id = delta_snap_id(&final_sym_roots, &ctr_roots);
    let commit = Commit {
        snapshot_id: final_snap_id.clone(),
        ..prov_commit
    };
    OwnedDeltaStep {
        ref_name: tx.target_ref.clone(),
        expected_parent_commit: parent_cid.clone(),
        parent_snapshot_id: parent_snap_id.to_owned(),
        new_snapshot_id: final_snap_id,
        commit,
        delta_symbols: delta_syms,
        delta_containers: delta_ctrs,
        deleted_containers: ops.deleted.clone(),
    }
}

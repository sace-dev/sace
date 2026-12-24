use super::analysis::{peer_patterns, reanalyze_writes, snapshot_peer_versions};
use super::baseline::{BaselineCheckContext, validate_with_baseline_subtraction};
use super::delta::{
    Phase2DeltaOutcome, phase1_check_delta, phase2_cas_delta_with_advisories, reanalyze_tx_delta,
};
use super::layout_imports::validate_sal_layout_imports;
use super::overlay::{FullView, container_guards};
use super::{
    CheckedTx, CommitEngine, CommitError, CommitMeta, ContainerOps, Phase2Outcome, TxHandle, TxId,
};
use crate::adapter::LanguageAdapter;
use crate::graph_audit::check_unresolved_ratchet;
use crate::store::{CommitPins, ObjectStore, StoreError};
use sace_model::{
    AdapterAdvisory, Commit, ContainerId, Diagnostic, ScopeKey, Snapshot, SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};

/// The symbols of `ids` whose public face differs between `before` and `after`.
fn face_changed(
    before: &Snapshot,
    after: &Snapshot,
    ids: &BTreeSet<SymbolId>,
) -> BTreeSet<SymbolId> {
    let face =
        |snapshot: &Snapshot, id: &SymbolId| snapshot.symbols.get(id).map(SymbolVersion::face);
    ids.iter()
        .filter(|id| face(before, id) != face(after, id))
        .cloned()
        .collect()
}

impl CommitEngine {
    /// Guard 1 refinement: a symbol this tx CREATES (absent at its base) that another agent
    /// concurrently created on `HEAD` with the same id and the same live scope is reported as
    /// the scope collision it is (importer-scheme ids are derived from path + name).
    pub fn concurrent_create(
        sym_id: &SymbolId,
        staged: &SymbolVersion,
        absent_at_base: bool,
        head: Option<&SymbolVersion>,
    ) -> Option<CommitError> {
        let head = head?;
        (absent_at_base && staged.alive && head.alive && head.scope_key() == staged.scope_key())
            .then(|| CommitError::ScopeCollision {
                key: Box::new(staged.scope_key()),
                existing: sym_id.clone(),
            })
    }

    /// Phase 1 (pure, runnable outside the write lock): scoped validation on `check_snapshot`.
    pub fn phase1_check(
        adapter: &dyn LanguageAdapter,
        check_snapshot: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
        order_touched: &BTreeSet<ContainerId>,
    ) -> Result<CheckedTx, CommitError> {
        Self::phase1_check_full(
            adapter,
            check_snapshot,
            writes,
            order_touched,
            ContainerOps::none(),
        )
    }

    /// [`Self::phase1_check`] including the tx's container operations: the overlay carries the
    /// created / updated / deleted containers, every live member of a container whose metadata
    /// the tx rewrites (e.g. its `external_imports`) joins the checked set, and every live written
    /// symbol must sit in a container that exists in the overlay.
    pub fn phase1_check_full(
        adapter: &dyn LanguageAdapter,
        check_snapshot: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
        order_touched: &BTreeSet<ContainerId>,
        ops: ContainerOps<'_>,
    ) -> Result<CheckedTx, CommitError> {
        Self::phase1_check_with(adapter, check_snapshot, writes, order_touched, ops, false)
    }

    /// [`Self::phase1_check_full`]; `advisory` marks a check whose failures are only reported
    /// ([`Self::validate_staged`]) and that `commit` repeats without it
    /// ([`ValidationHints::advisory`]). Every check that predicts or gates a commit (`commit`,
    /// [`phase1_check_delta`], so `preview_tx`'s `would_commit`) passes `false`: an advisory check
    /// may skip reverse dependents (e.g. of a crate-private edit) that the commit still checks.
    pub(super) fn phase1_check_with(
        adapter: &dyn LanguageAdapter,
        check_snapshot: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
        order_touched: &BTreeSet<ContainerId>,
        ops: ContainerOps<'_>,
        advisory: bool,
    ) -> Result<CheckedTx, CommitError> {
        let derived_writes = adapter.compute_derived_writes(check_snapshot, writes);
        let overlay = Self::overlay(
            check_snapshot,
            writes,
            &derived_writes,
            ops,
            order_touched,
            0,
            None,
        );

        // Compute exact scoped check set (NEVER the whole repo!):
        // 1. All written & derived symbols
        let mut checked_set: BTreeSet<SymbolId> = writes
            .keys()
            .chain(derived_writes.keys())
            .cloned()
            .collect();

        // 2. Every impacted dependent of any symbol whose public face changed
        let faces = face_changed(check_snapshot, &overlay, &checked_set);
        checked_set.extend(adapter.impacted_many(&overlay, &faces));

        // 3. Every live symbol residing in an `order_touched` container, or in a container whose
        //    metadata this tx rewrites (`update_container_imports` re-validates all its members)
        if !order_touched.is_empty() || !ops.writes.is_empty() {
            for (sym_id, sv) in overlay.live_symbols() {
                if order_touched.contains(&sv.container_id)
                    || ops.writes.contains_key(&sv.container_id)
                {
                    checked_set.insert(sym_id.clone());
                }
            }
        }

        // Index all live peers once. The checked set may include many dependents.
        let mut scope_members: BTreeMap<ScopeKey, Vec<&SymbolId>> = BTreeMap::new();
        if !checked_set.is_empty() {
            for (sym_id, symbol) in overlay.live_symbols() {
                scope_members
                    .entry(symbol.scope_key())
                    .or_default()
                    .push(sym_id);
            }
        }

        // Check container existence and layout directives, then references and scope.
        // @sace-calls validate_sal_layout_imports
        let mut core_diags = Vec::new();
        for (cid, ctr) in ops.writes {
            if let Err(diag) =
                validate_sal_layout_imports(cid, &ctr.path_meta, &ctr.external_imports)
            {
                core_diags.push(diag);
            }
        }
        for (sym_id, sv) in writes {
            if sv.alive && !overlay.containers.contains_key(&sv.container_id) {
                core_diags.push(Diagnostic {
                    symbol_id: sym_id.clone(),
                    line: 1,
                    message: format!("container `{}` does not exist", sv.container_id),
                    suggestion: Some("create_container first, or move the symbol".into()),
                });
            }
        }
        for sym_id in &checked_set {
            if let Some(sv) = overlay.symbols.get(sym_id)
                && sv.alive
            {
                for dep in sv.resolved_deps() {
                    let dep_alive = overlay.symbols.get(&dep).is_some_and(|d| d.alive);
                    if !dep_alive {
                        core_diags.push(Diagnostic {
                            symbol_id: sym_id.clone(),
                            line: 1,
                            message: format!("dangling resolved reference to `{dep}`"),
                            suggestion: Some(format!(
                                "remove reference to `{dep}` or create it in this tx"
                            )),
                        });
                    }
                }
                let key = sv.scope_key();
                let Some(peers) = scope_members.get(&key) else {
                    continue;
                };
                for &other_id in peers {
                    if other_id == sym_id {
                        continue;
                    }
                    core_diags.push(Diagnostic {
                        symbol_id: sym_id.clone(),
                        line: 1,
                        message: format!("scope collision on {key} with `{other_id}`"),
                        suggestion: Some("rename one of the symbols or change namespace".into()),
                    });
                }
            }
        }
        if !core_diags.is_empty() {
            return Err(CommitError::ValidationFailed(core_diags));
        }

        let direct_packages_only = ops.is_empty()
            && order_touched.is_empty()
            && !writes.is_empty()
            && derived_writes.is_empty()
            && checked_set.len() == writes.len()
            && writes.iter().all(|(sym_id, sv)| {
                checked_set.contains(sym_id)
                    && sv.alive
                    && check_snapshot.symbols.get(sym_id).is_some_and(|old| {
                        old.alive
                            && old.container_id == sv.container_id
                            && old.parent_id == sv.parent_id
                            && old.language == sv.language
                            && old.kind == sv.kind
                            && old.namespace == sv.namespace
                            && old.display_name == sv.display_name
                            && old.visibility == sv.visibility
                            && old.face() == sv.face()
                            && adapter.classify_compat(&old.contract, &sv.contract)
                                == crate::adapter::CompatClass::Identical
                    })
            });

        // @sace-calls validate_with_baseline_subtraction
        let preexisting_warnings = validate_with_baseline_subtraction(
            &BaselineCheckContext {
                adapter,
                check_snapshot,
                overlay: &overlay,
                writes,
                derived_writes: &derived_writes,
                order_touched,
                ops,
                checked_set: &checked_set,
                advisory,
            },
            direct_packages_only,
        )?;
        Ok(CheckedTx {
            check_snapshot: check_snapshot.clone(),
            derived_writes,
            checked_set,
            overlay,
            preexisting_warnings,
        })
    }

    /// Check whether `checked` is stale relative to current `head_snap` (Phase 2 inside lock).
    /// Implements EVERY guard proven in `proofs/SACE/Commit.lean`, plus the authoring guards:
    /// a checked symbol's container changed its `external_imports` (or existence), or the live
    /// members of a container this tx rewrites changed, between `check_snapshot` and `HEAD`.
    pub fn is_stale(
        adapter: &dyn LanguageAdapter,
        head_snap: &Snapshot,
        tx: &TxHandle,
        checked: &CheckedTx,
    ) -> bool {
        let ops = tx.container_ops();
        let all_written: BTreeSet<&SymbolId> = tx
            .writes
            .keys()
            .chain(checked.derived_writes.keys())
            .collect();

        // (a) Derived write conflict against check_snapshot
        for sym_id in checked.derived_writes.keys() {
            let head_ver = head_snap.symbols.get(sym_id).map_or(0, |s| s.sym_ver);
            let chk_ver = checked
                .check_snapshot
                .symbols
                .get(sym_id)
                .map_or(0, |s| s.sym_ver);
            if head_ver != chk_ver {
                return true;
            }
        }

        // (b) Order-sensitive container staleness:
        //     check `order_touched` AND every ordering-sensitive container of any Phase-1-checked symbol.
        //     (b') External-imports staleness: ANY checked symbol's container whose imports or
        //     existence changed is re-analysed against HEAD.
        let mut containers_to_verify = tx.order_touched.clone();
        for sym_id in &checked.checked_set {
            if let Some(sv) = checked.overlay.symbols.get(sym_id)
                && sv.alive
            {
                containers_to_verify.insert(sv.container_id.clone());
            }
        }
        for cid in &containers_to_verify {
            let head_ctr = head_snap.containers.get(cid);
            let chk_ctr = checked.check_snapshot.containers.get(cid);
            let sensitive = head_ctr.is_some_and(|c| c.ordering_sensitive)
                || chk_ctr.is_some_and(|c| c.ordering_sensitive);
            if sensitive && head_ctr != chk_ctr {
                return true;
            }
            if head_ctr.map(|c| &c.external_imports) != chk_ctr.map(|c| &c.external_imports) {
                return true;
            }
        }

        // (c) Outgoing dependency face & order_rank staleness for BOTH written symbols AND
        //     Phase-1-checked impacted dependents (Lean 4 multi-dependency interaction guard!)
        for sym_id in &checked.checked_set {
            if let Some(sv) = checked.overlay.symbols.get(sym_id)
                && sv.alive
            {
                for dep_id in sv.resolved_deps() {
                    if all_written.contains(&dep_id) {
                        continue;
                    }
                    let head_dep = head_snap.symbols.get(&dep_id);
                    let chk_dep = checked.check_snapshot.symbols.get(&dep_id);
                    let face_eq =
                        head_dep.map(SymbolVersion::face) == chk_dep.map(SymbolVersion::face);
                    let rank_eq = head_dep.map(|d| d.order_rank) == chk_dep.map(|d| d.order_rank);
                    if !face_eq || !rank_eq {
                        return true;
                    }
                }
            }
        }

        // (d) Incoming dependent staleness at HEAD for every symbol whose face changed
        let after_head = Self::overlay(
            head_snap,
            &tx.writes,
            &checked.derived_writes,
            ops,
            &tx.order_touched,
            0,
            None,
        );
        for sym_id in &all_written {
            let old_face_head = head_snap.symbols.get(*sym_id).map(SymbolVersion::face);
            let new_face_head = after_head.symbols.get(*sym_id).map(SymbolVersion::face);
            if old_face_head != new_face_head {
                let impacted_head = adapter.impacted(&after_head, sym_id);
                let impacted_chk = adapter.impacted(&checked.overlay, sym_id);
                for dep in impacted_head {
                    if all_written.contains(&dep) {
                        continue;
                    }
                    let head_ver = head_snap.symbols.get(&dep).map_or(0, |s| s.sym_ver);
                    let chk_ver = checked
                        .check_snapshot
                        .symbols
                        .get(&dep)
                        .map_or(0, |s| s.sym_ver);
                    if head_ver != chk_ver || !impacted_chk.contains(&dep) {
                        return true;
                    }
                }
            }
        }

        // (f) Contract-peer staleness (see `store_peer_versions`).
        let patterns = peer_patterns(adapter, tx.writes.values());
        if !patterns.is_empty()
            && snapshot_peer_versions(head_snap, &patterns, &all_written)
                != snapshot_peer_versions(&checked.check_snapshot, &patterns, &all_written)
        {
            return true;
        }

        // (e) Non-written symbols residing in an `order_touched` container, or in a container
        //     whose metadata this tx rewrites, at HEAD (covers members created concurrently)
        if !tx.order_touched.is_empty() || !ops.writes.is_empty() {
            for (sym_id, sv) in head_snap.live_symbols() {
                if !all_written.contains(sym_id)
                    && (tx.order_touched.contains(&sv.container_id)
                        || ops.writes.contains_key(&sv.container_id))
                {
                    let chk_ver = checked
                        .check_snapshot
                        .symbols
                        .get(sym_id)
                        .map_or(0, |s| s.sym_ver);
                    if sv.sym_ver != chk_ver {
                        return true;
                    }
                }
            }
        }

        false
    }

    /// Execute the full two-phase commit pipeline (§5.2) with bounded retries on staleness.
    /// Automatically uses the O(k) delta-commit path on `SqliteStore` (never materializing a
    /// full 300k-symbol snapshot in RAM!) while enforcing 100% of `proofs/SACE/Commit.lean`.
    ///
    /// A transaction with nothing staged is rejected with [`CommitError::EmptyTransaction`]
    /// (`HEAD` unchanged, the tx stays open). No message / timestamp: see
    /// [`Self::commit_with_meta`].
    ///
    /// Tx survival: EVERY rejection (validation, write conflict, scope collision, container
    /// guard, exhausted retries, store error, ...) leaves the tx open with all its staged
    /// writes, container ops and base-snapshot pin intact, so the agent can fix the failing
    /// symbol (or [`Self::rebase_tx`]) and retry without re-staging. Only a successful commit
    /// or [`Self::abort`] closes the tx and releases its pin.
    pub fn commit(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
    ) -> Result<Commit, CommitError> {
        self.commit_with_meta(store, adapter, tx_id, &CommitMeta::default())
    }

    /// [`Self::commit`] recording `meta` (`message`, caller-clock `timestamp_ms`) on the new
    /// commit; both are part of its content hash (see [`Commit::with_meta`]).
    ///
    /// Rejects a transaction with zero staged symbol writes, container creates / edits /
    /// deletes and order changes with [`CommitError::EmptyTransaction`] BEFORE touching the
    /// store: `HEAD` is unchanged and the tx stays open (stage something, or `abort`).
    pub fn commit_with_meta(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        meta: &CommitMeta,
    ) -> Result<Commit, CommitError> {
        self.commit_with_meta_and_warnings(store, adapter, tx_id, meta)
            .map(|(commit, _)| commit)
    }

    /// Commit and return advisory warnings from the policy in effect at publication.
    ///
    /// # Errors
    /// Returns the same errors as [`Self::commit_with_meta`].
    pub fn commit_with_meta_and_warnings(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        meta: &CommitMeta,
    ) -> Result<(Commit, Vec<AdapterAdvisory>), CommitError> {
        let empty = {
            let tx = self.tx(tx_id)?;
            tx.staged_len() == 0 && tx.order_touched.is_empty()
        };
        if empty {
            return Err(CommitError::EmptyTransaction(tx_id));
        }
        if store.supports_delta_commit() {
            return self.commit_delta_fast(store, adapter, tx_id, meta);
        }
        let mut tx = self.tx(tx_id)?.clone();
        let base_snapshot = store.get_snapshot(&tx.base_snapshot_id)?;
        // Final re-extraction of every staged body against `base + ALL staged writes`.
        tx.writes = reanalyze_writes(
            adapter,
            &base_snapshot,
            &tx.writes,
            tx.container_ops(),
            &tx.order_touched,
            &tx.contract_overrides,
        )?;
        check_unresolved_ratchet(tx.unresolved_ratchet, &base_snapshot, &tx.writes)
            .map_err(CommitError::ValidationFailed)?;
        let mut check_snapshot = base_snapshot.clone();
        let mut retries = 0u32;

        loop {
            // Phase 1: scoped validation outside the critical section
            let checked = Self::phase1_check_full(
                adapter,
                &check_snapshot,
                &tx.writes,
                &tx.order_touched,
                tx.container_ops(),
            )?;

            // Phase 2: atomic validation against current HEAD
            let head_cid = store.get_ref(&tx.target_ref)?;
            let head_commit = store.get_commit(&head_cid)?;
            let head_snap = store.get_snapshot(&head_commit.snapshot_id)?;

            // Guard 1: Write conflict against `tx.base`
            let mut conflicts = Vec::new();
            for (sym_id, sv) in &tx.writes {
                let base_ver = base_snapshot.symbols.get(sym_id).map_or(0, |s| s.sym_ver);
                let head_ver = head_snap.symbols.get(sym_id).map_or(0, |s| s.sym_ver);
                if base_ver != head_ver {
                    let absent_at_base = !base_snapshot.symbols.contains_key(sym_id);
                    if let Some(err) = Self::concurrent_create(
                        sym_id,
                        sv,
                        absent_at_base,
                        head_snap.symbols.get(sym_id),
                    ) {
                        return Err(err);
                    }
                    conflicts.push(sym_id.clone());
                }
            }
            if !conflicts.is_empty() {
                return Err(CommitError::WriteConflict(conflicts));
            }

            // Guard 2: Scope/namespace collision against live non-written symbols at HEAD
            for (sym_id, sv) in &tx.writes {
                if !sv.alive {
                    continue;
                }
                let key = sv.scope_key();
                for (other_id, other) in head_snap.live_symbols() {
                    if !tx.writes.contains_key(other_id)
                        && !checked.derived_writes.contains_key(other_id)
                        && other_id != sym_id
                        && other.scope_key() == key
                    {
                        let err = CommitError::ScopeCollision {
                            key: Box::new(key),
                            existing: other_id.clone(),
                        };
                        return Err(err);
                    }
                }
            }

            // Guard 2b: Container write / path / live-container / non-empty-delete guards
            container_guards(&tx, &FullView(&base_snapshot), &FullView(&head_snap))?;

            // Guard 3: Staleness check (all Lean 4 guards)
            if (!self.policy.adapter_rules.is_empty()
                && check_snapshot.snapshot_id != head_snap.snapshot_id)
                || Self::is_stale(adapter, &head_snap, &tx, &checked)
            {
                if retries >= self.max_retries {
                    let err = CommitError::RetriesExhausted { retries };
                    return Err(err);
                }
                retries += 1;
                check_snapshot = head_snap;
                continue;
            }

            Self::check_commit_policy_with_adapter(
                store,
                &tx,
                &head_snap.snapshot_id,
                &checked.derived_writes,
                &self.policy,
                &self.caller_policy_scope,
                self.test_classifier,
                Some(adapter),
            )?;

            let warnings = checked.check_adapter_advisories(&self.policy, adapter)?;

            // Commit! Stamp new seq, build new snapshot & commit, CAS ref, release pin.
            let next_seq = head_commit.seq + 1;
            let all_written: BTreeSet<SymbolId> = tx
                .writes
                .keys()
                .chain(checked.derived_writes.keys())
                .cloned()
                .collect();

            // Pre-compute deterministic commit ID with provisional snapshot, then stamp provenance cleanly.
            let provisional_snap = Self::overlay(
                &head_snap,
                &tx.writes,
                &checked.derived_writes,
                tx.container_ops(),
                &tx.order_touched,
                next_seq,
                None,
            );
            let provisional_commit = Commit::new(
                vec![head_cid.clone()],
                provisional_snap.snapshot_id.clone(),
                tx.agent_id.clone(),
                next_seq,
                all_written.clone(),
            )
            .with_meta(meta.message.clone(), meta.timestamp_ms);
            let mut final_snap = Self::overlay(
                &head_snap,
                &tx.writes,
                &checked.derived_writes,
                tx.container_ops(),
                &tx.order_touched,
                next_seq,
                Some(&provisional_commit.commit_id),
            );
            // `Snapshot::compute_id` hashes content only (never `sym_ver` / provenance stamps), so a
            // commit that reverts `HEAD` to an earlier content (A -> B -> A) would otherwise be
            // deduplicated onto the OLD snapshot and silently resurrect its stale `sym_ver` and
            // `last_commit` stamps (an ABA hole in the write-conflict guard and merge provenance).
            // Bind the stamped snapshot to this commit, as the delta path chains on `HEAD`.
            final_snap.snapshot_id = sace_model::content_hash(&(
                "commit",
                &final_snap.snapshot_id,
                &provisional_commit.commit_id,
            ));
            let final_snap_id = store.put_snapshot(final_snap)?;
            let final_commit = Commit {
                snapshot_id: final_snap_id,
                ..provisional_commit
            };
            let final_cid = store.put_commit(final_commit.clone())?;
            store.cas_ref(&tx.target_ref, Some(&head_cid), final_cid)?;

            self.txs.remove(&tx_id);
            store.unpin(&self.pin_key(tx_id));
            return Ok((final_commit, warnings));
        }
    }

    /// True O(k) RAM / O(k) disk two-phase commit against an indexed delta `ObjectStore` (`SqliteStore`).
    /// Never calls `get_snapshot()` or `put_snapshot()` across the whole repository!
    ///
    /// A bounded retry loop over the public split API ([`reanalyze_tx_delta`],
    /// [`phase1_check_delta`], [`super::phase2_cas_delta`]) that `sace-server`'s pooled committer drives
    /// with Phase 1 outside its commit lock: one implementation, so the two paths never drift.
    fn commit_delta_fast(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        meta: &CommitMeta,
    ) -> Result<(Commit, Vec<AdapterAdvisory>), CommitError> {
        // Final re-extraction of every staged body against `base + ALL staged writes`, over the
        // closure slice of the written containers and their current dependencies.
        let tx = reanalyze_tx_delta(store, adapter, self.tx(tx_id)?)?;
        let mut check_snap_id = tx.base_snapshot_id.clone();
        let mut retries = 0u32;
        // The tx's own GC pin is released inside the landing commit (#284): a store keeping
        // pinned read indexes never builds one for a base only this closing tx still pins.
        let own_pin = [self.pin_key(tx_id)];
        loop {
            // Phase 1 (O(k) closure slice, outside write lock)
            let checked = phase1_check_delta(store, adapter, &tx, &check_snap_id)?;
            // Phase 2: O(k) atomic validation against current HEAD + O(k) delta commit
            match phase2_cas_delta_with_advisories(
                store,
                adapter,
                &tx,
                &checked,
                meta,
                &self.caller_policy_scope,
                CommitPins::releasing(&own_pin),
                |_, _, _| Ok((self.policy.clone(), self.test_classifier)),
            ) {
                Ok((Phase2DeltaOutcome::Landed { commit, .. }, warnings)) => {
                    self.txs.remove(&tx_id);
                    store.unpin(&self.pin_key(tx_id));
                    return Ok((commit, warnings));
                }
                Ok((
                    Phase2DeltaOutcome::Stale {
                        head_snapshot_id, ..
                    },
                    _,
                )) => {
                    if retries >= self.max_retries {
                        return Err(CommitError::RetriesExhausted { retries });
                    }
                    retries += 1;
                    check_snap_id = head_snapshot_id;
                }
                Err(CommitError::Store(StoreError::CasFailed { .. }))
                    if retries < self.max_retries =>
                {
                    retries += 1;
                    check_snap_id = store
                        .get_ref(&tx.target_ref)
                        .and_then(|c| store.get_commit(&c))
                        .map(|c| c.snapshot_id)?;
                }
                Err(CommitError::Store(StoreError::CasFailed { .. })) => {
                    return Err(CommitError::RetriesExhausted { retries });
                }
                Err(e) => return Err(e),
            }
        }
    }
}

/// Phase 2 ONLY (no adapter validation, no compiler): the serialized CAS half of a split
/// two-phase commit whose Phase 1 (`checked`, from [`CommitEngine::phase1_check_full`] over
/// [`super::reanalyze_tx`]'s writes) ran outside every lock. The caller MUST serialize calls per ref.
///
/// - `HEAD == checked.check_snapshot`: every staleness guard is vacuous, so the tx lands at once.
/// - otherwise the exact guards of [`CommitEngine::commit_with_meta`] run against `HEAD`: write
///   conflict vs `tx.base` and scope collision (`Err`), container guards (`Err`), and every
///   `proofs/SACE/Commit.lean` staleness guard via [`CommitEngine::is_stale`]
///   ([`Phase2Outcome::Stale`]: re-run Phase 1 on `HEAD`). Orthogonal txs land onto `HEAD`.
///
/// The tx's GC pin is NOT released here; its owner releases it once the tx is closed.
pub fn phase2_cas(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    base_snapshot: &Snapshot,
    checked: &CheckedTx,
    meta: &CommitMeta,
) -> Result<Phase2Outcome, CommitError> {
    let head_cid = store.get_ref(&tx.target_ref)?;
    let head_commit = store.get_commit(&head_cid)?;
    let fast_forward = head_cid == tx.base_commit;
    let head_snap = if head_commit.snapshot_id == checked.check_snapshot.snapshot_id {
        checked.check_snapshot.clone()
    } else if head_commit.snapshot_id == base_snapshot.snapshot_id {
        base_snapshot.clone()
    } else {
        store.get_snapshot(&head_commit.snapshot_id)?
    };

    // Guard 1: write conflict against `tx.base`.
    let mut conflicts = Vec::new();
    for (sym_id, sv) in &tx.writes {
        let base_ver = base_snapshot.symbols.get(sym_id).map_or(0, |s| s.sym_ver);
        let head_ver = head_snap.symbols.get(sym_id).map_or(0, |s| s.sym_ver);
        if base_ver != head_ver {
            let absent_at_base = !base_snapshot.symbols.contains_key(sym_id);
            if let Some(err) = CommitEngine::concurrent_create(
                sym_id,
                sv,
                absent_at_base,
                head_snap.symbols.get(sym_id),
            ) {
                return Err(err);
            }
            conflicts.push(sym_id.clone());
        }
    }
    if !conflicts.is_empty() {
        return Err(CommitError::WriteConflict(conflicts));
    }

    // Guard 2: scope / namespace collision against live non-written symbols at HEAD.
    for (sym_id, sv) in &tx.writes {
        if !sv.alive {
            continue;
        }
        let key = sv.scope_key();
        for (other_id, other) in head_snap.live_symbols() {
            if !tx.writes.contains_key(other_id)
                && !checked.derived_writes.contains_key(other_id)
                && other_id != sym_id
                && other.scope_key() == key
            {
                return Err(CommitError::ScopeCollision {
                    key: Box::new(key),
                    existing: other_id.clone(),
                });
            }
        }
    }

    // Guard 2b: container write / path / live-container / non-empty-delete guards.
    container_guards(tx, &FullView(base_snapshot), &FullView(&head_snap))?;

    // Guard 3: staleness (vacuous when HEAD is exactly the snapshot Phase 1 checked).
    if head_snap.snapshot_id != checked.check_snapshot.snapshot_id
        && CommitEngine::is_stale(adapter, &head_snap, tx, checked)
    {
        return Ok(Phase2Outcome::Stale {
            head_commit: head_cid,
            head_snapshot: head_snap,
        });
    }

    // Land: stamp seq, build the provenance-stamped snapshot + commit, CAS the ref.
    let next_seq = head_commit.seq + 1;
    let all_written: BTreeSet<SymbolId> = tx
        .writes
        .keys()
        .chain(checked.derived_writes.keys())
        .cloned()
        .collect();
    let provisional_snap = CommitEngine::overlay(
        &head_snap,
        &tx.writes,
        &checked.derived_writes,
        tx.container_ops(),
        &tx.order_touched,
        next_seq,
        None,
    );
    let provisional_commit = Commit::new(
        vec![head_cid.clone()],
        provisional_snap.snapshot_id.clone(),
        tx.agent_id.clone(),
        next_seq,
        all_written,
    )
    .with_meta(meta.message.clone(), meta.timestamp_ms);
    let final_snap = CommitEngine::overlay(
        &head_snap,
        &tx.writes,
        &checked.derived_writes,
        tx.container_ops(),
        &tx.order_touched,
        next_seq,
        Some(&provisional_commit.commit_id),
    );
    let final_snap_id = store.put_snapshot(final_snap)?;
    let final_commit = Commit {
        snapshot_id: final_snap_id,
        ..provisional_commit
    };
    let final_cid = store.put_commit(final_commit.clone())?;
    store.cas_ref(&tx.target_ref, Some(&head_cid), final_cid)?;
    Ok(Phase2Outcome::Landed {
        commit: final_commit,
        fast_forward,
    })
}

use super::analysis::{contract_peer_seeds, load_slice_with_drift, reanalyze_writes};
use super::overlay::{merge_imports, same_container_meta, with_imports};
use super::{CommitEngine, CommitError, RebaseReport, TxId};
use crate::adapter::{LanguageAdapter, ValidationHints};
use crate::store::ObjectStore;
use sace_model::{Contract, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

impl CommitEngine {
    /// Interactive `rebase_tx` (§4.2, §5.3):
    /// Advances `tx.base` to current `HEAD` using safe two-step pinning (pin new -> unpin old),
    /// keeps all staged writes AND container operations, reports container conflicts,
    /// re-analyses staged writes against the new base, and returns fresh advisory diagnostics.
    ///
    /// Issue #63: a staged rank-only re-rank (a sibling a mid-container `create_symbol` only
    /// shifted) carries `HEAD`'s latest record forward. A symbol both this tx and `HEAD` changed
    /// since the tx base fails the rebase closed with [`CommitError::WriteConflict`], leaving the
    /// tx (base, pin and staged writes) exactly as it was.
    ///
    /// `O(k)`: the old base and `HEAD` are read only through point queries (the staged symbols
    /// and containers) plus ONE closure slice of `HEAD` around everything the tx touches
    /// (`ObjectStore::get_closure_snapshot`, the same slice `commit` validates against), so a
    /// rebase never materializes a 39k-container snapshot (two full `get_snapshot` loads took
    /// 6.5 s on the Worth field-trial DB).
    pub fn rebase_tx(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
    ) -> Result<RebaseReport, CommitError> {
        let mut tx = self.tx(tx_id)?.clone();

        let head_cid = store.get_ref(&tx.target_ref)?;
        let head_commit = store.get_commit(&head_cid)?;
        let head_snap_id = head_commit.snapshot_id;

        // Two-step safe GC rebase: pin new snapshot BEFORE dropping old pin (`proofs/SACE/GC.lean`)!
        let pin = self.pin_key(tx_id);
        store.pin_snapshot(&pin, head_snap_id.clone())?;

        let write_ids: BTreeSet<SymbolId> = tx.writes.keys().cloned().collect();
        let old_syms = store.get_symbols_in_snapshot(&tx.base_snapshot_id, &write_ids)?;
        let head_syms = store.get_symbols_in_snapshot(&head_snap_id, &write_ids)?;
        // Issue #63: a sibling this tx only re-ranked (a mid-container `create_symbol` staged a
        // rank-only clone of it) carries HEAD's record forward, so a stale pre-rebase clone never
        // reverts a concurrent edit or resurrects a concurrent delete. Applied to the local copy
        // only: nothing reaches the engine unless the whole rebase succeeds.
        let reconciled = carry_head_through_rank_only_writes(
            &mut tx.writes,
            &tx.contract_overrides,
            &old_syms,
            &head_syms,
        );
        // A symbol this tx genuinely wrote that HEAD ALSO changed since the tx base is a real
        // double edit. Advancing the base past it would let `commit` overwrite HEAD's change
        // (guard 1 compares against the new base), so the rebase fails closed: the pin goes back
        // to the old base and the tx stays exactly as it was (its `commit` keeps failing with the
        // same `WriteConflict`; abort and redo the edit on top of HEAD).
        let conflicting_symbols: Vec<SymbolId> = write_ids
            .iter()
            .filter(|sid| !reconciled.contains(*sid))
            .filter(|sid| {
                old_syms.get(*sid).map_or(0, |s| s.sym_ver)
                    != head_syms.get(*sid).map_or(0, |s| s.sym_ver)
            })
            .cloned()
            .collect();
        if !conflicting_symbols.is_empty() {
            store.narrow_pin(&pin, tx.base_snapshot_id.clone())?;
            return Err(CommitError::WriteConflict(conflicting_symbols));
        }
        // Container ops: an op whose staged-against record still matches HEAD stays valid. A
        // concurrent `external_imports`-only edit of a container this tx also re-imports is 3-way
        // merged (HEAD's list, minus this tx's removals, plus its additions) and acknowledged;
        // every other concurrent change stays a conflict that `commit` rejects.
        let touched = tx.container_ops().touched();
        let old_ctrs = store.get_containers_in_snapshot(&tx.base_snapshot_id, &touched)?;
        let head_ctrs = store.get_containers_in_snapshot(&head_snap_id, &touched)?;
        let mut conflicting_containers = Vec::new();
        let mut merged_containers = Vec::new();
        for cid in touched {
            let expected = tx
                .container_bases
                .get(&cid)
                .cloned()
                .unwrap_or_else(|| old_ctrs.get(&cid).cloned());
            let head_c = head_ctrs.get(&cid);
            let mut path_taken = false;
            if expected.is_none()
                && let Some(c) = tx.container_writes.get(&cid)
            {
                path_taken = store
                    .find_container_by_path_in_snapshot(&head_snap_id, &c.path_meta)?
                    .is_some_and(|owner| owner != cid);
            }
            if path_taken {
                conflicting_containers.push(cid);
                continue;
            }
            if same_container_meta(expected.as_ref(), head_c) {
                continue;
            }
            match (expected.as_ref(), head_c, tx.container_writes.get(&cid)) {
                (Some(exp), Some(head), Some(staged))
                    if same_container_meta(
                        Some(&with_imports(exp, &head.external_imports)),
                        Some(head),
                    ) && same_container_meta(
                        Some(&with_imports(exp, &staged.external_imports)),
                        Some(staged),
                    ) =>
                {
                    if let Some(merged) = merge_imports(
                        &exp.external_imports,
                        &staged.external_imports,
                        &head.external_imports,
                    ) {
                        let next = with_imports(head, &merged);
                        tx.container_bases.insert(cid.clone(), Some(head.clone()));
                        tx.container_writes.insert(cid.clone(), next);
                        merged_containers.push(cid);
                    } else {
                        conflicting_containers.push(cid);
                    }
                }
                _ => conflicting_containers.push(cid),
            }
        }
        let ops = tx.container_ops();

        // The closure slice of HEAD every later step reads: the tx's own containers (staged, at
        // the old base AND at HEAD, so a concurrent move is covered), the containers of the
        // staged writes' current dependencies, and their cross-language contract peers.
        let mut seeds = Self::tx_seed_containers(&tx, &[]);
        seeds.extend(tx.container_bases.keys().cloned());
        seeds.extend(old_syms.values().map(|sv| sv.container_id.clone()));
        seeds.extend(head_syms.values().map(|sv| sv.container_id.clone()));
        let mut dep_ids: BTreeSet<SymbolId> = BTreeSet::new();
        for sv in tx.writes.values() {
            dep_ids.extend(sv.resolved_deps());
        }
        dep_ids.retain(|d| !tx.writes.contains_key(d));
        for dep in store
            .get_symbols_in_snapshot(&head_snap_id, &dep_ids)?
            .values()
        {
            seeds.insert(dep.container_id.clone());
        }
        seeds.extend(contract_peer_seeds(
            store,
            adapter,
            &head_snap_id,
            tx.writes.values(),
        )?);
        let head_slice = load_slice_with_drift(store, adapter, &tx, &head_snap_id, &mut seeds)?;

        // Re-resolve every staged body against the NEW base (its bindings may have changed).
        let staged_writes = reanalyze_writes(
            adapter,
            &head_slice,
            &tx.writes,
            ops,
            &tx.order_touched,
            &tx.contract_overrides,
        )?;
        let derived = adapter.compute_derived_writes(&head_slice, &staged_writes);
        if crate::policy::is_active(&self.policy, &self.caller_policy_scope) {
            let mut next = tx.clone();
            next.writes.clone_from(&staged_writes);
            if let Err(error) = Self::check_commit_policy_with_adapter(
                store,
                &next,
                &head_snap_id,
                &derived,
                &self.policy,
                &self.caller_policy_scope,
                self.test_classifier,
                Some(adapter),
            ) {
                store.narrow_pin(&pin, tx.base_snapshot_id.clone())?;
                return Err(error);
            }
        }
        let overlay = Self::overlay(
            &head_slice,
            &staged_writes,
            &derived,
            ops,
            &tx.order_touched,
            0,
            None,
        );
        let mut check_set: BTreeSet<SymbolId> = staged_writes.keys().cloned().collect();
        for (sid, sv) in overlay.live_symbols() {
            if ops.writes.contains_key(&sv.container_id) {
                check_set.insert(sid.clone());
            }
        }
        let adapter_advisory_warnings = if self.policy.adapter_rules.is_empty() {
            Vec::new()
        } else {
            match crate::policy::check_adapter_advisories(
                &self.policy,
                adapter,
                &overlay,
                &check_set,
            ) {
                Ok(warnings) => warnings,
                Err(violation) => {
                    store.narrow_pin(&pin, tx.base_snapshot_id.clone())?;
                    return Err(CommitError::PolicyDenied(violation));
                }
            }
        };
        if let Some(t) = self.txs.get_mut(&tx_id) {
            t.base_commit.clone_from(&head_cid);
            t.base_snapshot_id.clone_from(&head_snap_id);
            t.writes.clone_from(&staged_writes);
            t.container_writes.clone_from(&tx.container_writes);
            t.container_bases.clone_from(&tx.container_bases);
        }
        store.narrow_pin(&pin, head_snap_id.clone())?;

        let advisory_diagnostics = match adapter.validate_scoped_with_hints(
            &overlay,
            &check_set,
            ValidationHints::ADVISORY,
        ) {
            Ok(()) => Vec::new(),
            Err(d) => d,
        };

        Ok(RebaseReport {
            tx_id,
            new_base_commit: head_cid,
            new_base_snapshot: head_snap_id,
            conflicting_symbols,
            advisory_diagnostics,
            adapter_advisory_warnings,
            conflicting_containers,
            merged_containers,
        })
    }

    /// Abort a transaction and release its GC pin: with a successful commit, the ONLY way a
    /// tx closes (a rejected commit keeps it open for a fix-and-retry).
    pub fn abort(&mut self, store: &mut dyn ObjectStore, tx_id: TxId) -> Result<(), CommitError> {
        self.txs
            .remove(&tx_id)
            .ok_or(CommitError::TxNotFound(tx_id))?;
        store.unpin(&self.pin_key(tx_id));
        Ok(())
    }
}

/// Reconcile changes that are rank-only (or analysis-only) on either side before a rebase
/// (issue #63). Returns the ids it reconciled; they are never conflicts.
///
/// [`CommitEngine::stage_create_symbol_placed`] re-ranks the followers of a mid-container
/// insertion by staging full clones of their records with only `order_rank` changed. A record is
/// "the same but for rank" as another when [`same_record_but_rank`] holds.
///
/// - **This tx only re-ranked it** (no explicit contract override, staged record the same as the
///   old base's but for rank): re-staging the stale clone would silently revert a concurrent
///   `HEAD` edit (or resurrect a concurrent delete / move). The write is replaced by `HEAD`'s
///   record, or dropped when `HEAD` no longer has it live in the same container.
/// - **`HEAD` only re-ranked or re-analysed it** (`HEAD`'s record is the old base's but for rank,
///   refs and hashes, with the same contract: a concurrent mid-container insert, or a concurrent
///   `update_container_imports` re-staging its refs) while this tx really edited it: the tx's
///   edit is kept (its refs are re-resolved against the new base by the caller).
///
/// The rank in both cases is [`merged_rank`]. Anything else that changed on both sides is left
/// for the caller to report as a conflict.
fn carry_head_through_rank_only_writes(
    writes: &mut BTreeMap<SymbolId, SymbolVersion>,
    overrides: &BTreeMap<SymbolId, Contract>,
    old_syms: &BTreeMap<SymbolId, SymbolVersion>,
    head_syms: &BTreeMap<SymbolId, SymbolVersion>,
) -> BTreeSet<SymbolId> {
    let mut reconciled = BTreeSet::new();
    let ids: Vec<SymbolId> = writes.keys().cloned().collect();
    for sid in ids {
        let (Some(old), Some(staged)) = (old_syms.get(&sid), writes.get(&sid)) else {
            continue;
        };
        let head = head_syms.get(&sid);
        if !overrides.contains_key(&sid) && same_record_but_rank(staged, old) {
            match head {
                Some(head) if head.alive && head.container_id == old.container_id => {
                    let mut next = head.clone();
                    next.order_rank =
                        merged_rank(old.order_rank, staged.order_rank, head.order_rank);
                    next.rehash();
                    writes.insert(sid.clone(), next);
                }
                _ => {
                    writes.remove(&sid);
                }
            }
            reconciled.insert(sid);
        } else if let Some(head) = head
            && head.contract == old.contract
            && same_record_but_rank(head, old)
        {
            let mut next = staged.clone();
            next.order_rank = merged_rank(old.order_rank, staged.order_rank, head.order_rank);
            next.rehash();
            writes.insert(sid.clone(), next);
            reconciled.insert(sid);
        }
    }
    reconciled
}

/// `a` and `b` agree on everything but `order_rank` and analysis output (refs, contract, hashes,
/// provenance): `alive`, `body`, `doc`, `language`, `kind`, `display_name`, `namespace`,
/// `container_id`, `parent_id` and `visibility` (issue #63 rank-only detection).
pub(crate) fn same_record_but_rank(a: &SymbolVersion, b: &SymbolVersion) -> bool {
    a.alive == b.alive
        && a.body == b.body
        && a.doc == b.doc
        && a.language == b.language
        && a.kind == b.kind
        && a.display_name == b.display_name
        && a.namespace == b.namespace
        && a.container_id == b.container_id
        && a.parent_id == b.parent_id
        && a.visibility == b.visibility
}

/// 3-way merge of one symbol's `order_rank` (issue #63): the side that moved it wins, and when
/// both moved it the later position (`max`) wins, matching [`super::placement_ranks`]' grow-only bumps.
fn merged_rank(old: u64, staged: u64, head: u64) -> u64 {
    if head == old {
        staged
    } else if staged == old {
        head
    } else {
        staged.max(head)
    }
}

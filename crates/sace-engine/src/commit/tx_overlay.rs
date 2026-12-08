use super::analysis::{contract_peer_seeds, load_slice_with_drift};
use super::overlay::{SnapView, StoreView};
use super::{CommitEngine, CommitError, ContainerOps, PROTECTED_REF, TxHandle, TxId};
use crate::adapter::LanguageAdapter;
use crate::store::{ObjectStore, StoreError};
use sace_model::{
    AgentId, CommitId, Container, ContainerId, Diagnostic, RefName, Snapshot, SymbolId,
    SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};

impl CommitEngine {
    pub(super) fn tx(&self, tx_id: TxId) -> Result<&TxHandle, CommitError> {
        self.txs.get(&tx_id).ok_or(CommitError::TxNotFound(tx_id))
    }

    pub(super) fn check_stage_limit(&self, tx: &TxHandle, extra: usize) -> Result<(), CommitError> {
        if tx.staged_len() + extra > self.max_staged_per_tx {
            return Err(CommitError::StageLimitExceeded {
                tx_id: tx.tx_id,
                limit: self.max_staged_per_tx,
            });
        }
        Ok(())
    }

    /// Container `cid` at `tx.base + staged` (`None` when absent or deleted in this tx).
    pub(super) fn staged_container(
        store: &dyn ObjectStore,
        tx: &TxHandle,
        cid: &str,
    ) -> Result<Option<Container>, CommitError> {
        if tx.deleted_containers.contains(cid) {
            return Ok(None);
        }
        if let Some(c) = tx.container_writes.get(cid) {
            return Ok(Some(c.clone()));
        }
        StoreView {
            store,
            snapshot_id: &tx.base_snapshot_id,
        }
        .container(cid)
    }

    /// Live symbols of container `cid` at `tx.base + staged writes`.
    pub(super) fn staged_live_members(
        store: &dyn ObjectStore,
        tx: &TxHandle,
        cid: &str,
    ) -> Result<BTreeMap<SymbolId, SymbolVersion>, CommitError> {
        let mut out: BTreeMap<SymbolId, SymbolVersion> = store
            .container_members_in_snapshot(&tx.base_snapshot_id, cid)?
            .into_iter()
            .filter(|sv| !tx.writes.contains_key(&sv.symbol_id))
            .map(|sv| (sv.symbol_id.clone(), sv))
            .collect();
        for (sid, sv) in &tx.writes {
            if sv.alive && sv.container_id == cid {
                out.insert(sid.clone(), sv.clone());
            }
        }
        Ok(out)
    }

    /// Seed containers of a tx-scoped closure slice: order-touched, container ops, written
    /// symbols' containers, plus `extra`.
    pub(super) fn tx_seed_containers(tx: &TxHandle, extra: &[&str]) -> BTreeSet<ContainerId> {
        let mut seeds: BTreeSet<ContainerId> = tx.order_touched.clone();
        seeds.extend(tx.container_ops().touched());
        for sv in tx.writes.values() {
            seeds.insert(sv.container_id.clone());
        }
        seeds.extend(
            tx.staged_source_writes
                .values()
                .map(|write| write.container_id.clone()),
        );
        seeds.extend(extra.iter().map(|s| (*s).to_string()));
        seeds
    }

    pub(super) fn advisory_base(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx: &TxHandle,
        mut seeds: BTreeSet<ContainerId>,
        pending: Option<&SymbolVersion>,
    ) -> Result<Snapshot, CommitError> {
        let writes = tx.writes.values().chain(pending);
        let probe = pending.or_else(|| tx.writes.values().next());
        if let Some(sv) = probe
            && let Some(container) = Self::staged_container(store, tx, &sv.container_id)?
            && adapter.local_analysis(sv, &container).is_some()
            && let Some(snapshot) = Self::local_advisory_base(store, adapter, tx, &seeds, pending)?
        {
            return Ok(snapshot);
        }
        seeds.extend(contract_peer_seeds(
            store,
            adapter,
            &tx.base_snapshot_id,
            writes,
        )?);
        load_slice_with_drift(store, adapter, tx, &tx.base_snapshot_id, &mut seeds)
    }

    fn local_advisory_base(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx: &TxHandle,
        seeds: &BTreeSet<ContainerId>,
        pending: Option<&SymbolVersion>,
    ) -> Result<Option<Snapshot>, CommitError> {
        // Deletion can derive writes in other files. Leave it on the dependency-closure path.
        if !tx.deleted_containers.is_empty()
            || tx.writes.values().chain(pending).any(|sv| !sv.alive)
        {
            return Ok(None);
        }
        let id = &tx.base_snapshot_id;
        let mut base = store.get_container_slice(id, seeds)?;
        if pending.is_none() {
            // Advisory batch validation checks existing callers of changed faces as well.
            let mut callers = BTreeSet::new();
            for (sid, next) in &tx.writes {
                if base
                    .symbols
                    .get(sid)
                    .is_none_or(|old| old.face() != next.face())
                {
                    callers.extend(store.reverse_callers_in_snapshot(id, sid)?);
                }
            }
            let mut caller_containers: BTreeSet<_> = store
                .get_symbols_in_snapshot(id, &callers)?
                .into_values()
                .map(|sv| sv.container_id)
                .collect();
            caller_containers.retain(|cid| !seeds.contains(cid));
            let callers = store.get_container_slice(id, &caller_containers)?;
            base.containers.extend(callers.containers);
            base.symbols.extend(callers.symbols);
        }
        let mut names = BTreeSet::new();
        let mut paths = BTreeSet::new();
        let mut deps = BTreeSet::new();
        for sv in base
            .symbols
            .values()
            .chain(tx.writes.values())
            .chain(pending)
        {
            let c = tx
                .container_writes
                .get(&sv.container_id)
                .or_else(|| base.containers.get(&sv.container_id));
            let Some(inputs) = c.and_then(|c| adapter.local_analysis(sv, c)) else {
                return Ok(None);
            };
            names.extend(inputs.names);
            paths.extend(inputs.paths);
            deps.extend(sv.resolved_deps());
        }
        deps.retain(|sid| !base.symbols.contains_key(sid));
        base.symbols
            .extend(store.get_symbols_in_snapshot(id, &deps)?);
        let mut extra = BTreeSet::new();
        for path in paths {
            if path.is_empty() {
                continue;
            }
            if let Some(cid) = store.find_container_by_path_in_snapshot(id, &path)? {
                extra.insert(cid);
            } else if let Some(cid) =
                store.find_container_by_path_prefix(id, &format!("{path}/"))?
            {
                // A directory only needs one descendant's path as an existence witness.
                base.containers
                    .extend(store.get_containers_in_snapshot(id, &BTreeSet::from([cid]))?);
            }
        }
        extra.retain(|cid| !seeds.contains(cid));
        let targets = store.get_container_slice(id, &extra)?;
        base.containers.extend(targets.containers);
        base.symbols.extend(targets.symbols);

        let candidates = store.symbols_named_in_snapshot(id, &names)?;
        let parents = candidates
            .values()
            .filter_map(|sv| sv.parent_id.clone())
            .collect();
        base.symbols.extend(candidates);
        base.symbols
            .extend(store.get_symbols_in_snapshot(id, &parents)?);
        Ok(Some(base))
    }

    /// The `order_rank` a symbol appended to `container_id` should get (one past the highest
    /// live member at `tx.base + staged`).
    pub fn next_order_rank(
        &self,
        store: &dyn ObjectStore,
        tx_id: TxId,
        container_id: &str,
    ) -> Result<u64, CommitError> {
        let tx = self.tx(tx_id)?;
        Ok(Self::staged_live_members(store, tx, container_id)?
            .values()
            .map(|sv| sv.order_rank + 1)
            .max()
            .unwrap_or(0))
    }

    /// Materialize the exact `Snapshot` `tx_id` would produce on its base (`base + writes +
    /// container_writes - deleted_containers`, with reconciled `members`). Pure: used by
    /// `run_tests` to project a staged tx before it is committed.
    pub fn tx_overlay_snapshot(
        &self,
        store: &dyn ObjectStore,
        tx_id: TxId,
    ) -> Result<Snapshot, CommitError> {
        let tx = self.tx(tx_id)?;
        let base = store.get_snapshot(&tx.base_snapshot_id)?;
        Ok(Self::overlay(
            &base,
            &tx.writes,
            &BTreeMap::new(),
            tx.container_ops(),
            &tx.order_touched,
            0,
            None,
        ))
    }

    /// The staged view of selected containers for reads and language-local refactorings.
    /// Transitive dependencies are intentionally excluded.
    pub fn tx_overlay_containers(
        store: &dyn ObjectStore,
        tx: &TxHandle,
        container_ids: &BTreeSet<ContainerId>,
    ) -> Result<Snapshot, CommitError> {
        let base = store.get_container_slice(&tx.base_snapshot_id, container_ids)?;
        let writes: BTreeMap<SymbolId, SymbolVersion> = tx
            .writes
            .iter()
            .filter(|(sid, sv)| {
                container_ids.contains(&sv.container_id) || base.symbols.contains_key(*sid)
            })
            .map(|(sid, sv)| (sid.clone(), sv.clone()))
            .collect();
        let containers = tx
            .container_writes
            .iter()
            .filter(|(cid, _)| container_ids.contains(*cid))
            .map(|(cid, c)| (cid.clone(), c.clone()))
            .collect();
        let deleted = tx
            .deleted_containers
            .intersection(container_ids)
            .cloned()
            .collect();
        let order_touched = tx
            .order_touched
            .intersection(container_ids)
            .cloned()
            .collect();
        // The slice is overlaid IN PLACE (#281): a bulk move over a large language slice never
        // holds the base and the overlaid copy at once.
        let mut snapshot = Self::overlay_into(
            base,
            writes,
            ContainerOps {
                writes: &containers,
                deleted: &deleted,
            },
            &order_touched,
        );
        snapshot
            .symbols
            .retain(|_, sv| snapshot.containers.contains_key(&sv.container_id));
        Ok(snapshot)
    }

    /// Like [`Self::tx_overlay_snapshot`], but over the `O(k)` closure of the containers the tx
    /// touches plus `extra_seeds` (`ObjectStore::get_closure_snapshot`): a staged `run_tests` in
    /// a 61k-file repository never materializes the unchanged containers.
    pub fn tx_overlay_closure(
        &self,
        store: &dyn ObjectStore,
        tx_id: TxId,
        extra_seeds: &BTreeSet<ContainerId>,
    ) -> Result<Snapshot, CommitError> {
        let tx = self.tx(tx_id)?;
        Self::tx_overlay_closure_on(store, tx, &tx.base_snapshot_id, extra_seeds)
    }

    /// [`Self::tx_overlay_closure`] of `tx` over `snapshot_id` instead of `tx.base`: the same
    /// overlay (staged writes, container operations, `members` reconciliation) every commit path
    /// lands, so over the current `HEAD` it is what the touched containers hold once `tx` lands
    /// there now. A post-commit check run under the writer lock reads the merged result here.
    pub fn tx_overlay_closure_on(
        store: &dyn ObjectStore,
        tx: &TxHandle,
        snapshot_id: &str,
        extra_seeds: &BTreeSet<ContainerId>,
    ) -> Result<Snapshot, CommitError> {
        let mut seeds = Self::tx_seed_containers(tx, &[]);
        seeds.extend(tx.container_bases.keys().cloned());
        seeds.extend(extra_seeds.iter().cloned());
        let base = store.get_closure_snapshot(snapshot_id, &seeds)?;
        Ok(Self::overlay(
            &base,
            &tx.writes,
            &BTreeMap::new(),
            tx.container_ops(),
            &tx.order_touched,
            0,
            None,
        ))
    }

    /// Every container an open tx touches: order-touched, created / updated / deleted, and the
    /// containers of staged symbols at BOTH `tx.base` (a move leaves its old container) and the
    /// staged record.
    pub fn tx_touched_containers(
        &self,
        store: &dyn ObjectStore,
        tx_id: TxId,
    ) -> Result<BTreeSet<ContainerId>, CommitError> {
        let tx = self.tx(tx_id)?;
        let mut out = Self::tx_seed_containers(tx, &[]);
        out.extend(tx.container_bases.keys().cloned());
        let ids: BTreeSet<SymbolId> = tx.writes.keys().cloned().collect();
        for sv in store
            .get_symbols_in_snapshot(&tx.base_snapshot_id, &ids)?
            .values()
        {
            out.insert(sv.container_id.clone());
        }
        Ok(out)
    }

    /// Advisory validation of all changes in `tx_id` at `tx.base + staged`. Adapters with
    /// local inputs can avoid the transitive closure. Multi-step tools report these diagnostics
    /// for the complete edit, since per-step diagnostics see half-applied changes.
    pub fn validate_staged(
        &self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
    ) -> Result<Vec<Diagnostic>, CommitError> {
        let tx = self.tx(tx_id)?;
        let mut seeds = Self::tx_seed_containers(tx, &[]);
        seeds.extend(tx.container_bases.keys().cloned());
        let base = Self::advisory_base(store, adapter, tx, seeds, None)?;
        match Self::phase1_check_with(
            adapter,
            &base,
            &tx.writes,
            &tx.order_touched,
            tx.container_ops(),
            true,
        ) {
            Ok(_) => Ok(Vec::new()),
            Err(CommitError::ValidationFailed(diags)) => Ok(diags),
            Err(e) => Err(e),
        }
    }

    /// The per-tx staged-write bound (`StageLimitExceeded` beyond it).
    pub fn max_staged_per_tx(&self) -> usize {
        self.max_staged_per_tx
    }

    /// A copy of open tx `tx_id` to [`Self::restore_tx`] if a multi-step tool call (e.g. a
    /// refactoring `rename_symbol`) fails half-way: such calls are all-or-nothing.
    pub fn checkpoint_tx(&self, tx_id: TxId) -> Result<TxHandle, CommitError> {
        self.tx(tx_id).cloned()
    }

    /// Restore a [`Self::checkpoint_tx`] copy of a STILL OPEN tx (its GC pin is untouched:
    /// staging never moves pins).
    pub fn restore_tx(&mut self, checkpoint: TxHandle) -> Result<(), CommitError> {
        let slot = self
            .txs
            .get_mut(&checkpoint.tx_id)
            .ok_or(CommitError::TxNotFound(checkpoint.tx_id))?;
        if slot.base_snapshot_id != checkpoint.base_snapshot_id {
            return Err(CommitError::TxNotFound(checkpoint.tx_id));
        }
        *slot = checkpoint;
        Ok(())
    }

    /// Hold a DETACHED copy of a tx another engine owns (and pins), e.g. so a host can run a
    /// tx-scoped tool call on a scratch engine outside the owner's lock. No pin is taken: the
    /// owning engine's pin keeps the base snapshot alive. Returns the copy it replaced, if any.
    /// Hand the result back with [`Self::release_detached_tx`] + the owner's
    /// [`Self::restore_tx`]; never `commit` / `abort` a detached copy.
    pub fn adopt_detached_tx(&mut self, tx: TxHandle) -> Option<TxHandle> {
        self.txs.insert(tx.tx_id, tx)
    }

    /// Remove a [`Self::adopt_detached_tx`] copy WITHOUT touching any pin.
    pub fn release_detached_tx(&mut self, tx_id: TxId) -> Option<TxHandle> {
        self.txs.remove(&tx_id)
    }

    /// Ids of the open transactions targeting `ref_name` (ascending). `delete_branch` refuses a
    /// ref while any exists, so no open tx is left pinned to a ref that no longer exists.
    pub fn open_txs_on_ref(&self, ref_name: &str) -> Vec<TxId> {
        self.txs
            .values()
            .filter(|tx| tx.target_ref == ref_name)
            .map(|tx| tx.tx_id)
            .collect()
    }

    /// Guarded ref deletion (issue #256), the ONLY way a host deletes a branch: refuses
    /// [`PROTECTED_REF`] (`mainExists`) and any ref an open transaction of this engine targets
    /// (`openTxTargetRefExists`), then drops the ref so `gc_sweep` may reclaim snapshots only it
    /// reached (`proofs/SACE/GC.lean`). Returns the deleted ref's head commit.
    ///
    /// # Errors
    /// [`CommitError::ProtectedRef`], [`CommitError::RefInUse`], or the store's error
    /// (`RefNotFound` for a missing ref).
    pub fn delete_ref(
        &self,
        store: &mut dyn ObjectStore,
        ref_name: &str,
    ) -> Result<CommitId, CommitError> {
        if ref_name == PROTECTED_REF {
            return Err(CommitError::ProtectedRef(ref_name.to_string()));
        }
        let tx_ids = self.open_txs_on_ref(ref_name);
        if !tx_ids.is_empty() {
            return Err(CommitError::RefInUse {
                ref_name: ref_name.to_string(),
                tx_ids,
            });
        }
        Ok(store.delete_ref(ref_name)?)
    }
}

/// Host-supplied transaction ids and crash recovery (Model 25, `models/durable_tx_restart.qnt`,
/// `proofs/SACE/DurableTxRestart.lean`): a host that keeps its own crash-durable, monotonic
/// `tx_id` sequence and a durable copy of every open tx makes this engine issue exactly those ids
/// ([`Self::begin_tx_with_id`]) and re-open its txs after a restart ([`Self::hydrate_tx`]). An
/// id that is still open is never handed out twice.
impl CommitEngine {
    /// The id the next [`Self::begin_tx`] tries first (ids still open are skipped).
    pub fn next_tx_id(&self) -> TxId {
        self.next_tx_id
    }

    /// Make the next [`Self::begin_tx`] try exactly `tx_id` first (e.g. an id a host allocated
    /// from its crash-durable sequence and is about to hand to a tool-level `begin_tx`). An id
    /// that is still open is still skipped, so the caller must compare the id it got.
    pub fn reserve_next_tx_id(&mut self, tx_id: TxId) {
        self.next_tx_id = tx_id;
    }

    /// [`Self::begin_tx`] under the explicitly supplied `tx_id` (e.g. allocated from a host's
    /// crash-durable sequence). Refused, with nothing changed, when `tx_id` is still open. On
    /// success the internal counter ends past both its old value and `tx_id`.
    pub fn begin_tx_with_id(
        &mut self,
        store: &mut dyn ObjectStore,
        tx_id: TxId,
        agent_id: impl Into<AgentId>,
        target_ref: impl Into<RefName>,
    ) -> Result<TxId, CommitError> {
        if self.txs.contains_key(&tx_id) {
            return Err(Self::id_in_use(tx_id));
        }
        let saved = self.next_tx_id;
        self.next_tx_id = tx_id;
        match self.begin_tx(store, agent_id, target_ref) {
            Ok(id) => {
                self.next_tx_id = saved.max(id.saturating_add(1));
                Ok(id)
            }
            Err(e) => {
                self.next_tx_id = saved;
                Err(e)
            }
        }
    }

    /// Re-open `tx` under its own `tx_id` (a durable copy written while it was open, read back
    /// after a crash): its base snapshot is pinned BEFORE the tx becomes visible (GC safety, as
    /// in [`Self::begin_tx`]), an id that is already open is refused, and the counter moves past
    /// the id so no later [`Self::begin_tx`] can reuse it.
    pub fn hydrate_tx(
        &mut self,
        store: &mut dyn ObjectStore,
        tx: TxHandle,
    ) -> Result<TxId, CommitError> {
        let tx_id = tx.tx_id;
        if self.txs.contains_key(&tx_id) {
            return Err(Self::id_in_use(tx_id));
        }
        store.pin_snapshot(&self.pin_key(tx_id), tx.base_snapshot_id.clone())?;
        self.next_tx_id = self.next_tx_id.max(tx_id.saturating_add(1));
        self.txs.insert(tx_id, tx);
        Ok(tx_id)
    }

    fn id_in_use(tx_id: TxId) -> CommitError {
        CommitError::Store(StoreError::Backend(format!(
            "transaction id {tx_id} is already open"
        )))
    }
}

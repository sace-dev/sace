use super::analysis::{analysis_probe, analyze_one, load_slice_with_drift, needs_analysis};
use super::overlay::{
    SnapView, StoreView, identifier_tokens, import_line_names, import_target_seeds,
    validate_container_path,
};
use super::{CommitEngine, CommitError, StageMode, TxHandle, TxId};
use crate::adapter::{LanguageAdapter, ValidationHints};
use crate::store::ObjectStore;
use sace_model::{
    AgentId, Container, ContainerId, Contract, Diagnostic, RefName, Snapshot, SymbolId,
    SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};

impl CommitEngine {
    /// Begin a handle-only transaction pinned to current `HEAD` of `target_ref` (O(1) RAM).
    pub fn begin_tx(
        &mut self,
        store: &mut dyn ObjectStore,
        agent_id: impl Into<AgentId>,
        target_ref: impl Into<RefName>,
    ) -> Result<TxId, CommitError> {
        let target_ref = target_ref.into();
        let base_commit_id = store.get_ref(&target_ref)?;
        let commit = store.get_commit(&base_commit_id)?;
        // Never hand out an id that is still open (e.g. a hydrated tx or a host-reserved id).
        while self.txs.contains_key(&self.next_tx_id) {
            self.next_tx_id += 1;
        }
        let tx_id = self.next_tx_id;
        self.next_tx_id += 1;

        // Pin base snapshot BEFORE returning tx handle (GC safety invariant).
        store.pin_snapshot(&self.pin_key(tx_id), commit.snapshot_id.clone())?;

        self.txs.insert(
            tx_id,
            TxHandle {
                tx_id,
                agent_id: agent_id.into(),
                target_ref,
                base_commit: base_commit_id,
                base_snapshot_id: commit.snapshot_id,
                writes: BTreeMap::new(),
                order_touched: BTreeSet::new(),
                contract_overrides: BTreeMap::new(),
                container_writes: BTreeMap::new(),
                deleted_containers: BTreeSet::new(),
                container_bases: BTreeMap::new(),
                unresolved_ratchet: self.unresolved_ratchet,
            },
        );
        Ok(tx_id)
    }

    /// Stage a symbol write (enforcing `max_staged_per_tx` RAM bound) and return
    /// advisory diagnostics against `tx.base + tx.writes` (never rejects a staged write).
    ///
    /// Every staged body edit is re-analysed by the adapter first: `refs` and `contract` are
    /// recomputed from the new body before rehashing (see [`Self::stage_write_with_contract`]).
    pub fn stage_write(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        symbol: SymbolVersion,
        touched_containers: BTreeSet<ContainerId>,
    ) -> Result<Vec<Diagnostic>, CommitError> {
        self.stage_write_with_contract(store, adapter, tx_id, symbol, touched_containers, None)
    }

    /// [`Self::stage_write`] with an optional explicit contract override.
    ///
    /// Soundness (`proofs/SACE/Extract.lean`, `models/extract.qnt`): Phase 2's outgoing-dependency
    /// guard and every reverse-impact query read the STORED `refs` / `contract`. If a body edit kept
    /// the previous ones, a newly added call would be invisible to the staleness guards and a changed
    /// signature would not change the face, so a broken commit could land. Therefore, whenever the
    /// body of a live symbol differs from its version at `tx.base` (or the symbol is new), this calls
    /// [`LanguageAdapter::analyze_symbol`] on `base + staged writes` and stores the returned refs and
    /// contract. `contract_override` (an explicit `contract_surface`) replaces only the contract; refs
    /// are always re-extracted. Analysis errors fail the write (fail closed).
    ///
    /// A live symbol must target a container that exists at `tx.base + staged`
    /// (`ContainerNotFound` otherwise, e.g. `move_symbol` into a deleted container).
    pub fn stage_write_with_contract(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        symbol: SymbolVersion,
        touched_containers: BTreeSet<ContainerId>,
        contract_override: Option<Contract>,
    ) -> Result<Vec<Diagnostic>, CommitError> {
        // Policy admits the staged overlay BEFORE the advisory (possibly compiler-backed)
        // `validate_scoped`, so a denied write fails fast without running the checker (#259).
        // Validation only reads the overlay: staged state and diagnostics are unchanged.
        let (overlay, check_set) =
            self.stage_with_policy(store, Some(adapter), tx_id, |engine| {
                engine.stage_write_with_contract_inner(
                    store,
                    adapter,
                    tx_id,
                    symbol,
                    touched_containers,
                    contract_override,
                )
            })?;
        Ok(self.advisory_check(adapter, &overlay, &check_set))
    }

    /// The per-step advisory validation of `to_check` on `overlay`, or nothing in
    /// [`StageMode::Deferred`] (the unit validates the finished tx once).
    fn advisory_check(
        &self,
        adapter: &dyn LanguageAdapter,
        overlay: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Vec<Diagnostic> {
        if self.stage_mode == StageMode::Deferred {
            return Vec::new();
        }
        adapter
            .validate_scoped_with_hints(overlay, to_check, ValidationHints::ADVISORY)
            .err()
            .unwrap_or_default()
    }

    fn stage_write_with_contract_inner(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        mut symbol: SymbolVersion,
        touched_containers: BTreeSet<ContainerId>,
        contract_override: Option<Contract>,
    ) -> Result<(Snapshot, BTreeSet<SymbolId>), CommitError> {
        let tx = self.tx(tx_id)?;
        let sym_id = symbol.symbol_id.clone();
        if !tx.writes.contains_key(&sym_id) {
            self.check_stage_limit(tx, 1)?;
        }
        if symbol.alive && Self::staged_container(store, tx, &symbol.container_id)?.is_none() {
            return Err(CommitError::ContainerNotFound(symbol.container_id.clone()));
        }

        let seed_ctrs = Self::tx_seed_containers(tx, &[symbol.container_id.as_str()]);
        let mut seed_ctrs = seed_ctrs;
        seed_ctrs.extend(touched_containers.iter().cloned());
        let base_snapshot = Self::advisory_base(store, adapter, tx, seed_ctrs, Some(&symbol))?;
        let ops = tx.container_ops();

        // Analyse when the body (or a previously re-extracted cache, e.g. an edit then a revert in
        // the same tx) differs from the base version. A later write never inherits stale refs.
        if needs_analysis(&symbol, base_snapshot.symbols.get(&sym_id)) {
            let probe_sym = analysis_probe(&symbol, base_snapshot.symbols.get(&sym_id));
            let mut probe_writes = tx.writes.clone();
            probe_writes.insert(sym_id.clone(), probe_sym.clone());
            let mut probe_touched = tx.order_touched.clone();
            probe_touched.extend(touched_containers.iter().cloned());
            let probe = Self::overlay(
                &base_snapshot,
                &probe_writes,
                &BTreeMap::new(),
                ops,
                &probe_touched,
                0,
                None,
            );
            symbol = analyze_one(adapter, &probe, &probe_sym, contract_override.as_ref())?;
        } else if let Some(contract) = &contract_override {
            symbol.contract = adapter.finalize_contract(&symbol, contract);
        }

        symbol.rehash();
        let tx = self
            .txs
            .get_mut(&tx_id)
            .ok_or(CommitError::TxNotFound(tx_id))?;
        match contract_override {
            Some(c) => {
                tx.contract_overrides.insert(sym_id.clone(), c);
            }
            None => {
                tx.contract_overrides.remove(&sym_id);
            }
        }
        tx.writes.insert(sym_id.clone(), symbol);
        tx.order_touched.extend(touched_containers);

        let derived = adapter.compute_derived_writes(&base_snapshot, &tx.writes);
        let overlay = Self::overlay(
            &base_snapshot,
            &tx.writes,
            &derived,
            tx.container_ops(),
            &tx.order_touched,
            0,
            None,
        );
        Ok((overlay, BTreeSet::from([sym_id])))
    }

    /// Stage a brand-new symbol (`create_symbol`).
    ///
    /// Validates that the target container is alive at `tx.base + staged`, that `symbol_id` is
    /// unused (`SymbolExists`) and that no live symbol at `tx.base + staged` owns the same
    /// `(container_id, parent_id, namespace, display_name)` (`ScopeCollision`), then stages it exactly like
    /// [`Self::stage_write_with_contract`] (refs + contract auto-extracted by `analyze_symbol`) and
    /// returns advisory diagnostics. Phase 2 re-checks scope uniqueness and the live container
    /// against `HEAD`, so a concurrent same-name create or container delete is still rejected.
    pub fn stage_create_symbol(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        mut symbol: SymbolVersion,
        contract_override: Option<Contract>,
    ) -> Result<Vec<Diagnostic>, CommitError> {
        let tx = self.tx(tx_id)?;
        let sid = symbol.symbol_id.clone();
        if sid.trim().is_empty() {
            return Err(CommitError::SymbolExists(sid));
        }
        if Self::staged_container(store, tx, &symbol.container_id)?.is_none() {
            return Err(CommitError::ContainerNotFound(symbol.container_id.clone()));
        }
        symbol.alive = true;
        let key = symbol.scope_key();
        if let Some((existing, _)) = tx
            .writes
            .iter()
            .find(|(_, sv)| sv.alive && sv.scope_key() == key)
        {
            return Err(CommitError::ScopeCollision {
                key: Box::new(key),
                existing: existing.clone(),
            });
        }
        let exclude: BTreeSet<SymbolId> = tx.writes.keys().cloned().collect();
        if let Some(existing) =
            store.find_scope_collision_in_snapshot(&tx.base_snapshot_id, &key, &exclude)?
        {
            return Err(CommitError::ScopeCollision {
                key: Box::new(key),
                existing,
            });
        }
        if tx.writes.contains_key(&sid)
            || store
                .get_symbol_in_snapshot(&tx.base_snapshot_id, &sid)?
                .is_some()
        {
            return Err(CommitError::SymbolExists(sid));
        }
        symbol.rehash();
        self.stage_write_with_contract(
            store,
            adapter,
            tx_id,
            symbol,
            BTreeSet::new(),
            contract_override,
        )
    }

    /// Stage a new container (`create_container`). `path_meta` must be a safe relative path and
    /// neither its `container_id` nor its `path_meta` may exist at `tx.base + staged`.
    pub fn stage_create_container(
        &mut self,
        store: &dyn ObjectStore,
        tx_id: TxId,
        container: Container,
    ) -> Result<(), CommitError> {
        self.stage_with_policy(store, None, tx_id, |engine| {
            engine.stage_create_container_inner(store, tx_id, container)
        })
    }

    fn stage_create_container_inner(
        &mut self,
        store: &dyn ObjectStore,
        tx_id: TxId,
        mut container: Container,
    ) -> Result<(), CommitError> {
        let tx = self.tx(tx_id)?;
        validate_container_path(&container.path_meta)?;
        self.check_path_policy(&container.path_meta)?;
        let cid = container.container_id.clone();
        if cid.trim().is_empty() || cid.contains('\0') {
            return Err(CommitError::InvalidPath(format!(
                "invalid container_id `{cid}`"
            )));
        }
        self.check_stage_limit(tx, 1)?;
        let base_view = StoreView {
            store,
            snapshot_id: &tx.base_snapshot_id,
        };
        if tx.container_writes.contains_key(&cid)
            || tx.deleted_containers.contains(&cid)
            || base_view.container(&cid)?.is_some()
        {
            return Err(CommitError::ContainerConflict(vec![cid]));
        }
        if let Some(other) = tx
            .container_writes
            .values()
            .find(|c| c.path_meta == container.path_meta)
        {
            return Err(CommitError::ContainerConflict(vec![
                other.container_id.clone(),
                cid,
            ]));
        }
        if let Some(owner) = base_view.container_by_path(&container.path_meta)?
            && !tx.deleted_containers.contains(&owner)
        {
            return Err(CommitError::ContainerConflict(vec![owner, cid]));
        }
        container.members.clear();
        container.order_ver = 0;
        container.rehash();
        let tx = self
            .txs
            .get_mut(&tx_id)
            .ok_or(CommitError::TxNotFound(tx_id))?;
        tx.container_bases.entry(cid.clone()).or_insert(None);
        tx.container_writes.insert(cid, container);
        Ok(())
    }

    /// Stage a container deletion (`delete_container`).
    ///
    /// With `cascade_symbols`, every live symbol of the container at `tx.base + staged` is staged
    /// as a tombstone; without it, any live symbol fails the call with `ContainerNotEmpty`. A
    /// container created earlier in this tx is simply un-staged. Returns advisory diagnostics for
    /// every live caller of a tombstoned symbol (outside the deleted set), plus the adapter's
    /// scoped validation of those callers on the overlay.
    pub fn stage_delete_container(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        container_id: ContainerId,
        cascade_symbols: bool,
    ) -> Result<Vec<Diagnostic>, CommitError> {
        self.stage_with_policy(store, Some(adapter), tx_id, |engine| {
            engine.stage_delete_container_inner(
                store,
                adapter,
                tx_id,
                container_id,
                cascade_symbols,
            )
        })
    }

    fn stage_delete_container_inner(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        container_id: ContainerId,
        cascade_symbols: bool,
    ) -> Result<Vec<Diagnostic>, CommitError> {
        let tx = self.tx(tx_id)?;
        let Some(container) = Self::staged_container(store, tx, &container_id)? else {
            return Err(CommitError::ContainerNotFound(container_id));
        };
        self.check_path_policy(&container.path_meta)?;
        let live = Self::staged_live_members(store, tx, &container_id)?;
        if !live.is_empty() && !cascade_symbols {
            return Err(CommitError::ContainerNotEmpty {
                container_id,
                live_symbols: live.into_keys().collect(),
            });
        }
        let base_record = StoreView {
            store,
            snapshot_id: &tx.base_snapshot_id,
        }
        .container(&container_id)?;
        let created_here = tx.container_writes.contains_key(&container_id)
            && tx.container_bases.get(&container_id) == Some(&None);
        let new_items = live.keys().filter(|s| !tx.writes.contains_key(*s)).count()
            + usize::from(!created_here && !tx.container_writes.contains_key(&container_id));
        self.check_stage_limit(tx, new_items)?;

        // Callers of every tombstoned symbol that survive this tx (advisory only).
        let mut callers: BTreeSet<SymbolId> = BTreeSet::new();
        for sid in live.keys() {
            callers.extend(store.reverse_callers_in_snapshot(&tx.base_snapshot_id, sid)?);
            for (other, sv) in &tx.writes {
                if sv.alive && sv.resolved_deps().contains(sid) {
                    callers.insert(other.clone());
                }
            }
        }
        callers.retain(|c| !live.contains_key(c));
        let caller_syms = store.get_symbols_in_snapshot(&tx.base_snapshot_id, &callers)?;
        let mut diags = Vec::new();
        for caller in &callers {
            let current = tx.writes.get(caller).or_else(|| caller_syms.get(caller));
            let Some(csv) = current.filter(|c| c.alive) else {
                continue;
            };
            for dep in csv
                .resolved_deps()
                .intersection(&live.keys().cloned().collect())
            {
                diags.push(Diagnostic {
                    symbol_id: caller.clone(),
                    line: 1,
                    message: format!(
                        "references `{dep}`, which is tombstoned by delete_container(`{container_id}`)"
                    ),
                    suggestion: Some(format!(
                        "update or delete `{caller}` in this tx before committing"
                    )),
                });
            }
        }

        let caller_ctrs: Vec<String> = caller_syms
            .values()
            .map(|sv| sv.container_id.clone())
            .collect();
        let extra: Vec<&str> = caller_ctrs.iter().map(String::as_str).collect();
        let mut seeds = Self::tx_seed_containers(tx, &extra);
        let base_slice =
            load_slice_with_drift(store, adapter, tx, &tx.base_snapshot_id, &mut seeds)?;

        let tx = self
            .txs
            .get_mut(&tx_id)
            .ok_or(CommitError::TxNotFound(tx_id))?;
        for (sid, sv) in live {
            tx.contract_overrides.remove(&sid);
            tx.writes.insert(sid, sv.deleted());
        }
        tx.container_writes.remove(&container_id);
        if created_here {
            tx.container_bases.remove(&container_id);
        } else {
            tx.container_bases
                .entry(container_id.clone())
                .or_insert(base_record);
            tx.deleted_containers.insert(container_id);
        }

        let alive_callers: BTreeSet<SymbolId> = diags.iter().map(|d| d.symbol_id.clone()).collect();
        if !alive_callers.is_empty() && self.stage_mode == StageMode::Validate {
            let overlay = Self::overlay(
                &base_slice,
                &tx.writes,
                &BTreeMap::new(),
                tx.container_ops(),
                &tx.order_touched,
                0,
                None,
            );
            diags.extend(self.advisory_check(adapter, &overlay, &alive_callers));
        }
        Ok(diags)
    }

    /// Stage new `external_imports` for a container (`update_container_imports`), then re-analyse
    /// and validate every live member of that container at `tx.base + staged` under the new
    /// imports. A member whose re-extracted `refs` changed is re-staged with them (so the stored
    /// edges match the bindings being committed). Returns advisory diagnostics.
    pub fn stage_update_container_imports(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        container_id: ContainerId,
        external_imports: Vec<String>,
    ) -> Result<Vec<Diagnostic>, CommitError> {
        self.stage_with_policy(store, Some(adapter), tx_id, |engine| {
            engine.stage_update_container_imports_inner(
                store,
                adapter,
                tx_id,
                container_id,
                external_imports,
            )
        })
    }

    fn stage_update_container_imports_inner(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        container_id: ContainerId,
        external_imports: Vec<String>,
    ) -> Result<Vec<Diagnostic>, CommitError> {
        let tx = self.tx(tx_id)?;
        let Some(mut next) = Self::staged_container(store, tx, &container_id)? else {
            return Err(CommitError::ContainerNotFound(container_id));
        };
        self.check_path_policy(&next.path_meta)?;
        if !tx.container_writes.contains_key(&container_id) {
            self.check_stage_limit(tx, 1)?;
        }
        let changed_lines: Vec<String> = next
            .external_imports
            .iter()
            .filter(|l| !external_imports.contains(l))
            .chain(
                external_imports
                    .iter()
                    .filter(|l| !next.external_imports.contains(l)),
            )
            .cloned()
            .collect();
        next.external_imports = external_imports;
        next.rehash();
        let base_record = StoreView {
            store,
            snapshot_id: &tx.base_snapshot_id,
        }
        .container(&container_id)?;
        let live = Self::staged_live_members(store, tx, &container_id)?;
        let (names, wildcard) = import_line_names(adapter, &next.language, &changed_lines);
        let mut seeds = Self::tx_seed_containers(tx, &[container_id.as_str()]);
        // The closure follows only EXISTING edges and `dep_order`, so a target an added line
        // newly binds is not in it yet: seed it explicitly, or re-analysis cannot bind to it.
        seeds.extend(import_target_seeds(
            store,
            &tx.base_snapshot_id,
            &names,
            wildcard,
            live.values(),
        )?);
        let base_slice =
            load_slice_with_drift(store, adapter, tx, &tx.base_snapshot_id, &mut seeds)?;

        let tx = self
            .txs
            .get_mut(&tx_id)
            .ok_or(CommitError::TxNotFound(tx_id))?;
        tx.container_bases
            .entry(container_id.clone())
            .or_insert(base_record);
        tx.container_writes.insert(container_id, next);

        let overlay = Self::overlay(
            &base_slice,
            &tx.writes,
            &BTreeMap::new(),
            tx.container_ops(),
            &tx.order_touched,
            0,
            None,
        );
        let mut restaged: Vec<SymbolVersion> = Vec::new();
        for sv in live.values() {
            let current = overlay.symbols.get(&sv.symbol_id).unwrap_or(sv);
            // Only a member mentioning a name bound by an added / removed line can rebind
            // (every member when a changed line is a wildcard / glob import).
            if !wildcard && identifier_tokens(&current.body).is_disjoint(&names) {
                continue;
            }
            let analyzed = analyze_one(
                adapter,
                &overlay,
                current,
                tx.contract_overrides.get(&sv.symbol_id),
            )?;
            if analyzed.refs != current.refs || analyzed.contract != current.contract {
                restaged.push(analyzed);
            }
        }
        let limit = self.max_staged_per_tx;
        let tx = self
            .txs
            .get_mut(&tx_id)
            .ok_or(CommitError::TxNotFound(tx_id))?;
        for sv in restaged {
            if !tx.writes.contains_key(&sv.symbol_id) && tx.staged_len() >= limit {
                return Err(CommitError::StageLimitExceeded { tx_id, limit });
            }
            tx.writes.insert(sv.symbol_id.clone(), sv);
        }
        let derived = adapter.compute_derived_writes(&base_slice, &tx.writes);
        let overlay = Self::overlay(
            &base_slice,
            &tx.writes,
            &derived,
            tx.container_ops(),
            &tx.order_touched,
            0,
            None,
        );
        let check: BTreeSet<SymbolId> = live.into_keys().collect();
        if check.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self.advisory_check(adapter, &overlay, &check))
    }
}

use super::analysis::{analyze_one, load_slice_with_drift, needs_analysis};
use super::layout_imports::validate_sal_layout_imports;
use super::overlay::{
    SnapView, StoreView, identifier_tokens, import_line_names, import_target_seeds,
    validate_container_path,
};
use super::staging_batch::{
    analyze_batch_writes, build_probe_overlay_in_place, commit_batch_to_tx,
    load_batch_advisory_base, mutate_overlay_in_place, prepare_import_updates,
    reanalyse_container_members, restore_probe_undo, validate_batch_writes_and_deletes,
};
use super::{CommitEngine, CommitError, StageMode, TxHandle, TxId};
use crate::adapter::{LanguageAdapter, ValidationHints};
use crate::store::{ObjectStore, StoreError};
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
                staged_source_writes: BTreeMap::new(),
                unresolved_ratchet: self.unresolved_ratchet,
            },
        );
        Ok(tx_id)
    }

    /// Bind the original file input to the staged projection that it produced.
    pub fn stage_source_write(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        path: &str,
        container_id: &ContainerId,
        content: String,
    ) -> Result<bool, CommitError> {
        let tx = self.txs.get(&tx_id).ok_or(CommitError::TxNotFound(tx_id))?;
        if !store.has_source_revision(&tx.base_commit)? {
            return Ok(false);
        }
        if store.source_text_matches(&tx.base_commit, path, &content)? {
            self.txs
                .get_mut(&tx_id)
                .ok_or(CommitError::TxNotFound(tx_id))?
                .staged_source_writes
                .remove(path);
            return Ok(false);
        }
        let added = usize::from(!tx.staged_source_writes.contains_key(path));
        self.check_stage_limit(tx, added)?;
        let seed = BTreeSet::from([container_id.clone()]);
        let overlay = self.tx_overlay_closure(store, tx_id, &seed)?;
        let projected = crate::slice::MemberIndex::new(&overlay)
            .project(adapter, container_id)
            .map_err(StoreError::Backend)?;
        let text = projected
            .files
            .get(path)
            .filter(|_| projected.files.len() == 1)
            .ok_or_else(|| {
                CommitError::Store(StoreError::Backend(format!(
                    "adapter did not project one file at {path:?}"
                )))
            })?;
        let write = super::StagedSourceWrite {
            container_id: container_id.clone(),
            base_commit: tx.base_commit.clone(),
            content,
            projection_hash: sace_model::sha256_hex(text.as_bytes()),
            projection: Some(projected),
        };
        self.txs
            .get_mut(&tx_id)
            .ok_or(CommitError::TxNotFound(tx_id))?
            .staged_source_writes
            .insert(path.to_owned(), write);
        Ok(true)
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

    /// [`Self::stage_write`] with an optional explicit contract override (delegates to
    /// [`Self::stage_writes_with_contract`]).
    pub fn stage_write_with_contract(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        symbol: SymbolVersion,
        touched_containers: BTreeSet<ContainerId>,
        contract_override: Option<Contract>,
    ) -> Result<Vec<Diagnostic>, CommitError> {
        self.stage_writes_with_contract(
            store,
            adapter,
            tx_id,
            vec![(symbol, touched_containers, contract_override)],
        )
    }

    /// The per-step advisory validation of `to_check` on `overlay`, or nothing in
    /// [`StageMode::Deferred`] (the unit validates the finished tx once).
    fn advisory_check(
        &self,
        adapter: &dyn LanguageAdapter,
        overlay: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Vec<Diagnostic> {
        if self.stage_mode == StageMode::Deferred || to_check.is_empty() {
            return Vec::new();
        }
        adapter
            .validate_scoped_with_hints(overlay, to_check, ValidationHints::ADVISORY)
            .err()
            .unwrap_or_default()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "unified staging path for single write, batch writes, and move plans"
    )]
    fn stage_writes_batch_inner(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        writes: Vec<(SymbolVersion, BTreeSet<ContainerId>, Option<Contract>)>,
        import_updates: Vec<(ContainerId, Vec<String>)>,
        delete_containers: Vec<ContainerId>,
        reanalyse_containers: &BTreeSet<ContainerId>,
    ) -> Result<(Snapshot, BTreeSet<SymbolId>, Vec<SymbolId>), CommitError> {
        let tx = self.tx(tx_id)?;
        if writes.is_empty()
            && import_updates.is_empty()
            && delete_containers.is_empty()
            && reanalyse_containers.is_empty()
        {
            return Ok((Snapshot::default(), BTreeSet::new(), Vec::new()));
        }
        let imports = prepare_import_updates(self, store, adapter, tx, import_updates)?;
        let mut cached_containers = BTreeMap::new();
        let deletes = validate_batch_writes_and_deletes(
            self,
            store,
            tx,
            &writes,
            &imports,
            delete_containers,
            &mut cached_containers,
        )?;
        let mut seen = BTreeSet::new();
        let has_duplicates = writes
            .iter()
            .any(|(s, _, _)| !seen.insert(s.symbol_id.clone()));
        let mut snap = load_batch_advisory_base(
            store,
            adapter,
            tx,
            &writes,
            &imports,
            &deletes,
            reanalyse_containers,
            &cached_containers,
        )?;
        let mut base_syms: BTreeMap<SymbolId, Option<SymbolVersion>> = BTreeMap::new();
        for sid in tx
            .writes
            .keys()
            .chain(writes.iter().map(|(s, _, _)| &s.symbol_id))
        {
            base_syms
                .entry(sid.clone())
                .or_insert_with(|| snap.symbols.get(sid).cloned());
        }
        let need_any_analysis = writes.iter().any(|(sym, _, _)| {
            needs_analysis(sym, base_syms.get(&sym.symbol_id).and_then(Option::as_ref))
        });
        let mutate_for_probe = need_any_analysis || !reanalyse_containers.is_empty();
        let mut undo = mutate_for_probe.then(|| {
            build_probe_overlay_in_place(
                adapter,
                &mut snap,
                tx,
                &writes,
                &imports,
                &deletes,
                &base_syms,
                self.stage_mode == StageMode::Validate,
            )
        });
        let (analyzed_writes, analyzed_ids, any_contract_changed) = if mutate_for_probe {
            analyze_batch_writes(adapter, &mut snap, writes, &base_syms, has_duplicates)?
        } else {
            let mut out = Vec::with_capacity(writes.len());
            for (mut sv, touched, ov) in writes {
                if let Some(c) = &ov {
                    sv.contract = adapter.finalize_contract(&sv, c);
                }
                sv.rehash();
                out.push((sv, touched, ov));
            }
            (out, BTreeSet::new(), false)
        };
        let (reanalysed_writes, reanalysed_ids) = reanalyse_container_members(
            adapter,
            &mut snap,
            reanalyse_containers,
            &analyzed_ids,
            any_contract_changed,
            undo.as_mut(),
        )?;
        let check_set = commit_batch_to_tx(
            self,
            tx_id,
            imports,
            analyzed_writes,
            reanalysed_writes,
            deletes,
        )?;
        if self.stage_mode == StageMode::Deferred {
            return Ok((Snapshot::default(), BTreeSet::new(), reanalysed_ids));
        }
        if let Some(u) = undo {
            restore_probe_undo(&mut snap, u);
        }
        let tx = self.tx(tx_id)?;
        record_derived_write_pass();
        let derived = adapter.compute_derived_writes(&snap, &tx.writes);
        let mut prev: BTreeMap<SymbolId, SymbolVersion> = BTreeMap::new();
        for sid in derived.keys().chain(tx.writes.keys()) {
            if !prev.contains_key(sid)
                && let Some(sv) = snap.symbols.get(sid)
            {
                prev.insert(sid.clone(), sv.clone());
            }
        }
        for (sid, sv) in derived.iter().chain(tx.writes.iter()) {
            let mut copy = sv.clone();
            copy.sym_ver = 0;
            copy.rehash();
            snap.symbols.insert(sid.clone(), copy);
        }
        mutate_overlay_in_place(
            &mut snap,
            &prev,
            tx.writes.keys().chain(derived.keys()).cloned(),
            tx.container_ops(),
            &tx.order_touched,
        );
        snap.compute_id();
        Ok((snap, check_set, reanalysed_ids))
    }

    /// Stage a brand-new symbol (`create_symbol`).
    ///
    /// Validates that the target container is alive at `tx.base + staged`, that `symbol_id` is
    /// unused (`SymbolExists`) and that no live symbol at `tx.base + staged` owns the same
    /// `(container_id, parent_id, namespace, display_name)` (`ScopeCollision`), then stages it
    /// exactly like [`Self::stage_write_with_contract`] (refs + contract auto-extracted by
    /// `analyze_symbol`) and returns advisory diagnostics. Phase 2 re-checks scope uniqueness and
    /// the live container against `HEAD`, so a concurrent same-name create or container delete is
    /// still rejected.
    pub fn stage_create_symbol(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        mut symbol: SymbolVersion,
        contract_override: Option<Contract>,
    ) -> Result<Vec<Diagnostic>, CommitError> {
        // @sace-calls check_create
        let staged = self.tx(tx_id)?.writes.iter().collect();
        self.check_create(store, tx_id, &staged, &mut symbol)?;
        self.stage_write_with_contract(
            store,
            adapter,
            tx_id,
            symbol,
            BTreeSet::new(),
            contract_override,
        )
    }

    /// Mark `symbol` alive and check that it can be created next to `staged`, the symbol writes
    /// that shadow the base: a live container, an unused id and an unused scope key.
    fn check_create(
        &self,
        store: &dyn ObjectStore,
        tx_id: TxId,
        staged: &BTreeMap<&SymbolId, &SymbolVersion>,
        symbol: &mut SymbolVersion,
    ) -> Result<(), CommitError> {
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
        let in_tx = staged
            .iter()
            .find(|(_, sv)| sv.alive && sv.scope_key() == key)
            .map(|(existing, _)| (*existing).clone());
        let existing = if in_tx.is_some() {
            in_tx
        } else {
            let exclude: BTreeSet<SymbolId> = staged.keys().map(|id| (*id).clone()).collect();
            store.find_scope_collision_in_snapshot(&tx.base_snapshot_id, &key, &exclude)?
        };
        if let Some(existing) = existing {
            return Err(CommitError::ScopeCollision {
                key: Box::new(key),
                existing,
            });
        }
        if staged.contains_key(&sid)
            || store
                .get_symbol_in_snapshot(&tx.base_snapshot_id, &sid)?
                .is_some()
        {
            return Err(CommitError::SymbolExists(sid));
        }
        symbol.rehash();
        Ok(())
    }

    /// Stage every symbol change of one file as ONE batch: `changes` (rewrites and tombstones,
    /// with the containers they reorder), then `creates`, each checked as by
    /// [`Self::stage_create_symbol`]. A symbol is analysed with the whole file in place, so a
    /// parent whose text is only valid around its members can arrive together with them.
    pub fn stage_file_symbols(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        changes: Vec<(SymbolVersion, BTreeSet<ContainerId>)>,
        mut creates: Vec<SymbolVersion>,
    ) -> Result<Vec<Diagnostic>, CommitError> {
        // @sace-calls check_create
        let mut staged: BTreeMap<&SymbolId, &SymbolVersion> =
            self.tx(tx_id)?.writes.iter().collect();
        staged.extend(changes.iter().map(|(sv, _)| (&sv.symbol_id, sv)));
        for symbol in &mut creates {
            self.check_create(store, tx_id, &staged, symbol)?;
            staged.insert(&symbol.symbol_id, symbol);
        }
        drop(staged);
        let mut writes = changes;
        writes.extend(creates.into_iter().map(|sv| (sv, BTreeSet::new())));
        self.stage_writes(store, adapter, tx_id, writes)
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
        if let Err(diag) = validate_sal_layout_imports(
            &container.container_id,
            &container.path_meta,
            &container.external_imports,
        ) {
            return Err(CommitError::ValidationFailed(vec![diag]));
        }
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
        let alive_callers: BTreeSet<SymbolId> = diags.iter().map(|d| d.symbol_id.clone()).collect();
        let base_slice = if !alive_callers.is_empty() && self.stage_mode == StageMode::Validate {
            let caller_ctrs: Vec<String> = caller_syms
                .values()
                .map(|sv| sv.container_id.clone())
                .collect();
            let extra: Vec<&str> = caller_ctrs.iter().map(String::as_str).collect();
            let mut seeds = Self::tx_seed_containers(tx, &extra);
            record_db_closure_load();
            Some(load_slice_with_drift(
                store,
                adapter,
                tx,
                &tx.base_snapshot_id,
                &mut seeds,
            )?)
        } else {
            None
        };
        let tx = self
            .txs
            .get_mut(&tx_id)
            .ok_or(CommitError::TxNotFound(tx_id))?;
        for (sid, sv) in live {
            tx.contract_overrides.remove(&sid);
            tx.writes.insert(sid, sv.deleted());
        }
        tx.container_writes.remove(&container_id);
        tx.staged_source_writes
            .retain(|_, write| write.container_id != container_id);
        if created_here {
            tx.container_bases.remove(&container_id);
        } else {
            tx.container_bases
                .entry(container_id.clone())
                .or_insert(base_record);
            tx.deleted_containers.insert(container_id);
        }
        if let Some(base_slice) = base_slice {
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
        if let Err(diag) =
            validate_sal_layout_imports(&container_id, &next.path_meta, &external_imports)
        {
            return Err(CommitError::ValidationFailed(vec![diag]));
        }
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
        seeds.extend(import_target_seeds(
            store,
            &tx.base_snapshot_id,
            &names,
            wildcard,
            live.values(),
        )?);
        record_db_closure_load();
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
        let check: BTreeSet<SymbolId> = live.into_keys().collect();
        if check.is_empty() || self.stage_mode == StageMode::Deferred {
            return Ok(Vec::new());
        }
        record_derived_write_pass();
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
        Ok(self.advisory_check(adapter, &overlay, &check))
    }

    /// Number of DB closure / advisory-base loads recorded on this thread by staging.
    #[must_use]
    pub fn stage_db_closure_loads() -> usize {
        STAGE_DB_CLOSURE_LOADS.with(|c| c.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Number of `compute_derived_writes` passes recorded on this thread by staging.
    #[must_use]
    pub fn stage_derived_write_passes() -> usize {
        STAGE_DERIVED_WRITE_PASSES.with(|c| c.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Reset the per-thread staging instrumentation counters.
    pub fn reset_stage_metrics() {
        STAGE_DB_CLOSURE_LOADS.with(|c| c.store(0, std::sync::atomic::Ordering::Relaxed));
        STAGE_DERIVED_WRITE_PASSES.with(|c| c.store(0, std::sync::atomic::Ordering::Relaxed));
    }

    /// Stage a batch of symbol writes in ONE closure load, ONE mutable overlay, and ONE
    /// `compute_derived_writes` pass (see [`Self::stage_writes_with_contract`]).
    pub fn stage_writes(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        writes: Vec<(SymbolVersion, BTreeSet<ContainerId>)>,
    ) -> Result<Vec<Diagnostic>, CommitError> {
        let batch = writes
            .into_iter()
            .map(|(sv, touched)| (sv, touched, None))
            .collect();
        self.stage_writes_with_contract(store, adapter, tx_id, batch)
    }

    /// Stage a batch of symbol writes with optional explicit contract overrides in ONE closure
    /// load, ONE mutable overlay, and ONE `compute_derived_writes` pass.
    pub fn stage_writes_with_contract(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        writes: Vec<(SymbolVersion, BTreeSet<ContainerId>, Option<Contract>)>,
    ) -> Result<Vec<Diagnostic>, CommitError> {
        let _ = self.tx(tx_id)?;
        if writes.is_empty() {
            return Ok(Vec::new());
        }
        let (overlay, check_set, _) =
            self.stage_with_policy(store, Some(adapter), tx_id, |engine| {
                engine.stage_writes_batch_inner(
                    store,
                    adapter,
                    tx_id,
                    writes,
                    Vec::new(),
                    Vec::new(),
                    &BTreeSet::new(),
                )
            })?;
        Ok(self.advisory_check(adapter, &overlay, &check_set))
    }

    /// Stage an atomic container move/rewrite batch (`writes`, `import_updates`,
    /// `delete_containers`, and `reanalyse_containers`) in ONE closure load and ONE mutable
    /// overlay.
    #[expect(
        clippy::too_many_arguments,
        reason = "batches writes, import updates, deletes, and reanalyses into one overlay"
    )]
    pub fn stage_move_batch(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: TxId,
        writes: Vec<(SymbolVersion, BTreeSet<ContainerId>)>,
        import_updates: Vec<(ContainerId, Vec<String>)>,
        delete_containers: Vec<ContainerId>,
        reanalyse_containers: &BTreeSet<ContainerId>,
    ) -> Result<(Vec<Diagnostic>, Vec<SymbolId>), CommitError> {
        let _ = self.tx(tx_id)?;
        if writes.is_empty()
            && import_updates.is_empty()
            && delete_containers.is_empty()
            && reanalyse_containers.is_empty()
        {
            return Ok((Vec::new(), Vec::new()));
        }
        let batch = writes
            .into_iter()
            .map(|(sv, touched)| (sv, touched, None))
            .collect();
        let (overlay, check_set, reanalysed) =
            self.stage_with_policy(store, Some(adapter), tx_id, |engine| {
                engine.stage_writes_batch_inner(
                    store,
                    adapter,
                    tx_id,
                    batch,
                    import_updates,
                    delete_containers,
                    reanalyse_containers,
                )
            })?;
        Ok((
            self.advisory_check(adapter, &overlay, &check_set),
            reanalysed,
        ))
    }
}

std::thread_local! {
    static STAGE_DB_CLOSURE_LOADS: std::sync::atomic::AtomicUsize =
        const { std::sync::atomic::AtomicUsize::new(0) };
    static STAGE_DERIVED_WRITE_PASSES: std::sync::atomic::AtomicUsize =
        const { std::sync::atomic::AtomicUsize::new(0) };
}

pub(super) fn record_db_closure_load() {
    STAGE_DB_CLOSURE_LOADS.with(|c| {
        c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    });
}

fn record_derived_write_pass() {
    STAGE_DERIVED_WRITE_PASSES.with(|c| {
        c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    });
}

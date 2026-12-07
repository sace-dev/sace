use super::analysis::{analysis_probe, analyze_one, load_slice_with_drift, needs_analysis};
use super::overlay::{SnapView, StoreView, import_line_names, import_target_seeds};
use super::staging::record_db_closure_load;
use super::{CommitEngine, CommitError, TxHandle, TxId};
use crate::adapter::LanguageAdapter;
use crate::store::ObjectStore;
use sace_model::{Container, ContainerId, Contract, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct PreparedImportUpdate {
    cid: ContainerId,
    next: Container,
    base_record: Option<Container>,
    seeds: BTreeSet<ContainerId>,
    live_ids: BTreeSet<SymbolId>,
}

pub(super) struct PreparedDeleteContainer {
    cid: ContainerId,
    base_record: Option<Container>,
    created_here: bool,
}

pub(super) struct ProbeUndo {
    snapshot_id: String,
    syms: BTreeMap<SymbolId, Option<SymbolVersion>>,
    ctrs: BTreeMap<ContainerId, Option<Container>>,
}

pub(super) type AnalyzedBatch = (
    Vec<(SymbolVersion, BTreeSet<ContainerId>, Option<Contract>)>,
    BTreeSet<SymbolId>,
    bool,
);

pub(super) fn prepare_import_updates(
    engine: &CommitEngine,
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    import_updates: Vec<(ContainerId, Vec<String>)>,
) -> Result<Vec<PreparedImportUpdate>, CommitError> {
    let mut prepared = Vec::with_capacity(import_updates.len());
    for (cid, external_imports) in import_updates {
        let Some(mut next) = CommitEngine::staged_container(store, tx, &cid)? else {
            return Err(CommitError::ContainerNotFound(cid));
        };
        engine.check_path_policy(&next.path_meta)?;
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
        .container(&cid)?;
        let live = CommitEngine::staged_live_members(store, tx, &cid)?;
        let (names, wildcard) = import_line_names(adapter, &next.language, &changed_lines);
        let seeds =
            import_target_seeds(store, &tx.base_snapshot_id, &names, wildcard, live.values())?;
        prepared.push(PreparedImportUpdate {
            cid,
            next,
            base_record,
            seeds,
            live_ids: live.into_keys().collect(),
        });
    }
    Ok(prepared)
}

pub(super) fn validate_batch_writes_and_deletes(
    engine: &CommitEngine,
    store: &dyn ObjectStore,
    tx: &TxHandle,
    writes: &[(SymbolVersion, BTreeSet<ContainerId>, Option<Contract>)],
    imports: &[PreparedImportUpdate],
    delete_containers: Vec<ContainerId>,
    cached_containers: &mut BTreeMap<ContainerId, Option<Container>>,
) -> Result<Vec<PreparedDeleteContainer>, CommitError> {
    let mut new_sym_ids = BTreeSet::new();
    for (sym, _, _) in writes {
        if !tx.writes.contains_key(&sym.symbol_id) {
            new_sym_ids.insert(sym.symbol_id.clone());
        }
        if !sym.alive {
            continue;
        }
        if !cached_containers.contains_key(&sym.container_id) {
            cached_containers.insert(
                sym.container_id.clone(),
                CommitEngine::staged_container(store, tx, &sym.container_id)?,
            );
        }
        if cached_containers
            .get(&sym.container_id)
            .is_none_or(Option::is_none)
        {
            return Err(CommitError::ContainerNotFound(sym.container_id.clone()));
        }
    }
    let import_cids: BTreeSet<&str> = imports.iter().map(|u| u.cid.as_str()).collect();
    let latest_writes: BTreeMap<&str, &SymbolVersion> = writes
        .iter()
        .map(|(sv, _, _)| (sv.symbol_id.as_str(), sv))
        .collect();
    let mut prepared_deletes = Vec::with_capacity(delete_containers.len());
    let mut delete_new_items = 0usize;
    for cid in delete_containers {
        let Some(container) = CommitEngine::staged_container(store, tx, &cid)? else {
            return Err(CommitError::ContainerNotFound(cid));
        };
        engine.check_path_policy(&container.path_meta)?;
        let mut live = CommitEngine::staged_live_members(store, tx, &cid)?;
        for (sid, sv) in &latest_writes {
            if !sv.alive || sv.container_id != cid {
                live.remove(*sid);
            } else {
                live.insert((*sid).to_string(), (*sv).clone());
            }
        }
        if !live.is_empty() {
            return Err(CommitError::ContainerNotEmpty {
                container_id: cid,
                live_symbols: live.into_keys().collect(),
            });
        }
        let base_record = StoreView {
            store,
            snapshot_id: &tx.base_snapshot_id,
        }
        .container(&cid)?;
        let created_here =
            tx.container_writes.contains_key(&cid) && tx.container_bases.get(&cid) == Some(&None);
        if !created_here
            && !tx.container_writes.contains_key(&cid)
            && !import_cids.contains(cid.as_str())
        {
            delete_new_items += 1;
        }
        prepared_deletes.push(PreparedDeleteContainer {
            cid,
            base_record,
            created_here,
        });
    }
    let import_new = imports
        .iter()
        .filter(|u| !tx.container_writes.contains_key(&u.cid))
        .count();
    engine.check_stage_limit(tx, new_sym_ids.len() + import_new + delete_new_items)?;
    Ok(prepared_deletes)
}

#[expect(
    clippy::too_many_arguments,
    reason = "loads the unified advisory base across all batch inputs"
)]
pub(super) fn load_batch_advisory_base(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    writes: &[(SymbolVersion, BTreeSet<ContainerId>, Option<Contract>)],
    imports: &[PreparedImportUpdate],
    deletes: &[PreparedDeleteContainer],
    reanalyse_containers: &BTreeSet<ContainerId>,
    cached_containers: &BTreeMap<ContainerId, Option<Container>>,
) -> Result<Snapshot, CommitError> {
    let mut seed_ctrs = CommitEngine::tx_seed_containers(tx, &[]);
    for u in imports {
        seed_ctrs.insert(u.cid.clone());
        seed_ctrs.extend(u.seeds.iter().cloned());
    }
    for (sym, touched, _) in writes {
        seed_ctrs.insert(sym.container_id.clone());
        seed_ctrs.extend(touched.iter().cloned());
    }
    for d in deletes {
        seed_ctrs.insert(d.cid.clone());
    }
    seed_ctrs.extend(reanalyse_containers.iter().cloned());
    if writes.len() == 1
        && imports.is_empty()
        && deletes.is_empty()
        && reanalyse_containers.is_empty()
    {
        let sv = &writes[0].0;
        let is_local = sv.alive
            && tx.deleted_containers.is_empty()
            && tx.writes.values().all(|w| w.alive)
            && cached_containers
                .get(&sv.container_id)
                .and_then(Option::as_ref)
                .is_some_and(|c| adapter.local_analysis(sv, c).is_some());
        if !is_local {
            record_db_closure_load();
        }
        return CommitEngine::advisory_base(store, adapter, tx, seed_ctrs, Some(sv));
    }
    let can_try_local = deletes.is_empty()
        && tx.deleted_containers.is_empty()
        && tx.writes.values().all(|w| w.alive)
        && writes.iter().all(|(sv, _, _)| sv.alive);
    let all_local = can_try_local
        && !writes.is_empty()
        && writes.iter().all(|(sv, _, _)| {
            imports
                .iter()
                .find(|u| u.cid == sv.container_id)
                .map(|u| &u.next)
                .or_else(|| {
                    cached_containers
                        .get(&sv.container_id)
                        .and_then(Option::as_ref)
                })
                .is_some_and(|c| adapter.local_analysis(sv, c).is_some())
        });
    if all_local {
        let mut probe_tx = tx.clone();
        for u in imports {
            probe_tx
                .container_bases
                .entry(u.cid.clone())
                .or_insert_with(|| u.base_record.clone());
            probe_tx
                .container_writes
                .insert(u.cid.clone(), u.next.clone());
        }
        for (sv, touched, _) in writes {
            probe_tx.writes.insert(sv.symbol_id.clone(), sv.clone());
            probe_tx.order_touched.extend(touched.iter().cloned());
        }
        return CommitEngine::advisory_base(store, adapter, &probe_tx, seed_ctrs, None);
    }
    seed_ctrs.extend(super::analysis::contract_peer_seeds(
        store,
        adapter,
        &tx.base_snapshot_id,
        tx.writes.values().chain(writes.iter().map(|(sv, _, _)| sv)),
    )?);
    record_db_closure_load();
    load_slice_with_drift(store, adapter, tx, &tx.base_snapshot_id, &mut seed_ctrs)
}

pub(super) fn mutate_overlay_in_place(
    snap: &mut Snapshot,
    prev_syms: &BTreeMap<SymbolId, SymbolVersion>,
    changed_ids: impl Iterator<Item = SymbolId>,
    ops: super::ContainerOps<'_>,
    order_touched: &BTreeSet<ContainerId>,
) {
    for cid in order_touched {
        if let Some(ctr) = snap.containers.get_mut(cid) {
            ctr.order_ver = 0;
            ctr.rehash();
        }
    }
    super::overlay::apply_container_writes(&mut snap.containers, ops, order_touched, 0);
    let changed: Vec<&SymbolVersion> = changed_ids
        .filter_map(|sid| snap.symbols.get(&sid))
        .collect();
    super::overlay::reconcile_members(&mut snap.containers, prev_syms, changed);
}

#[expect(
    clippy::too_many_arguments,
    reason = "in-place overlay mutation takes tx state plus batch inputs"
)]
pub(super) fn build_probe_overlay_in_place(
    adapter: &dyn LanguageAdapter,
    snap: &mut Snapshot,
    tx: &TxHandle,
    writes: &[(SymbolVersion, BTreeSet<ContainerId>, Option<Contract>)],
    imports: &[PreparedImportUpdate],
    deletes: &[PreparedDeleteContainer],
    base_syms: &BTreeMap<SymbolId, Option<SymbolVersion>>,
    need_restore: bool,
) -> ProbeUndo {
    let undo = if need_restore {
        let mut dirty_ctrs = BTreeSet::new();
        dirty_ctrs.extend(tx.container_writes.keys().cloned());
        dirty_ctrs.extend(tx.deleted_containers.iter().cloned());
        dirty_ctrs.extend(tx.order_touched.iter().cloned());
        dirty_ctrs.extend(imports.iter().map(|u| u.cid.clone()));
        dirty_ctrs.extend(deletes.iter().map(|d| d.cid.clone()));
        dirty_ctrs.extend(base_syms.values().flatten().map(|s| s.container_id.clone()));
        dirty_ctrs.extend(tx.writes.values().map(|s| s.container_id.clone()));
        for (sv, touched, _) in writes {
            dirty_ctrs.insert(sv.container_id.clone());
            dirty_ctrs.extend(touched.iter().cloned());
        }
        ProbeUndo {
            snapshot_id: snap.snapshot_id.clone(),
            syms: base_syms.clone(),
            ctrs: dirty_ctrs
                .iter()
                .map(|cid| (cid.clone(), snap.containers.get(cid).cloned()))
                .collect(),
        }
    } else {
        ProbeUndo {
            snapshot_id: String::new(),
            syms: BTreeMap::new(),
            ctrs: BTreeMap::new(),
        }
    };
    for (sid, sv) in &tx.writes {
        let mut copy = sv.clone();
        copy.sym_ver = 0;
        copy.rehash();
        snap.symbols.insert(sid.clone(), copy);
    }
    for (sv, _, contract_override) in writes {
        let base_sym = base_syms.get(&sv.symbol_id).and_then(Option::as_ref);
        let mut probe_sym = if needs_analysis(sv, base_sym) {
            analysis_probe(sv, base_sym)
        } else {
            let mut copy = sv.clone();
            if let Some(c) = contract_override {
                copy.contract = adapter.finalize_contract(&copy, c);
            }
            copy
        };
        probe_sym.sym_ver = 0;
        probe_sym.rehash();
        snap.symbols.insert(sv.symbol_id.clone(), probe_sym);
    }
    let mut probe_touched = tx.order_touched.clone();
    for (_, touched, _) in writes {
        probe_touched.extend(touched.iter().cloned());
    }
    let mut ctr_writes = tx.container_writes.clone();
    for u in imports {
        ctr_writes.insert(u.cid.clone(), u.next.clone());
    }
    for d in deletes {
        ctr_writes.remove(&d.cid);
    }
    let mut ctr_deleted = tx.deleted_containers.clone();
    for d in deletes {
        if !d.created_here {
            ctr_deleted.insert(d.cid.clone());
        }
    }
    let prev_syms: BTreeMap<SymbolId, SymbolVersion> = base_syms
        .iter()
        .filter_map(|(sid, sv)| sv.as_ref().map(|v| (sid.clone(), v.clone())))
        .collect();
    mutate_overlay_in_place(
        snap,
        &prev_syms,
        base_syms.keys().cloned(),
        super::ContainerOps {
            writes: &ctr_writes,
            deleted: &ctr_deleted,
        },
        &probe_touched,
    );
    undo
}

pub(super) fn analyze_batch_writes(
    adapter: &dyn LanguageAdapter,
    snap: &mut Snapshot,
    writes: Vec<(SymbolVersion, BTreeSet<ContainerId>, Option<Contract>)>,
    base_syms: &BTreeMap<SymbolId, Option<SymbolVersion>>,
    has_duplicates: bool,
) -> Result<AnalyzedBatch, CommitError> {
    let mut analyzed = Vec::with_capacity(writes.len());
    let mut analyzed_ids = BTreeSet::new();
    let mut any_contract_changed = false;
    for (mut symbol, touched, contract_override) in writes {
        let sym_id = symbol.symbol_id.clone();
        let base_sym = base_syms.get(&sym_id).and_then(Option::as_ref);
        if needs_analysis(&symbol, base_sym) {
            let probe_sym = analysis_probe(&symbol, base_sym);
            if has_duplicates {
                let mut in_snap = probe_sym.clone();
                in_snap.sym_ver = 0;
                in_snap.rehash();
                snap.symbols.insert(sym_id.clone(), in_snap);
            }
            let prev_contract = symbol.contract.clone();
            symbol = analyze_one(adapter, snap, &probe_sym, contract_override.as_ref())?;
            if symbol.contract != prev_contract {
                any_contract_changed = true;
            }
            let mut in_snap = symbol.clone();
            in_snap.sym_ver = 0;
            in_snap.rehash();
            snap.symbols.insert(sym_id.clone(), in_snap);
            analyzed_ids.insert(sym_id);
        } else if let Some(contract) = &contract_override {
            let prev_contract = symbol.contract.clone();
            symbol.contract = adapter.finalize_contract(&symbol, contract);
            if symbol.contract != prev_contract {
                any_contract_changed = true;
            }
            let mut in_snap = symbol.clone();
            in_snap.sym_ver = 0;
            in_snap.rehash();
            snap.symbols.insert(sym_id.clone(), in_snap);
            analyzed_ids.insert(sym_id);
        }
        symbol.rehash();
        analyzed.push((symbol, touched, contract_override));
    }
    Ok((analyzed, analyzed_ids, any_contract_changed))
}

pub(super) fn reanalyse_container_members(
    adapter: &dyn LanguageAdapter,
    snap: &mut Snapshot,
    reanalyse_containers: &BTreeSet<ContainerId>,
    analyzed_ids: &BTreeSet<SymbolId>,
    any_contract_changed: bool,
    mut undo: Option<&mut ProbeUndo>,
) -> Result<(Vec<SymbolVersion>, Vec<SymbolId>), CommitError> {
    if reanalyse_containers.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let candidates: Vec<SymbolVersion> = snap
        .symbols
        .values()
        .filter(|sv| {
            sv.alive
                && reanalyse_containers.contains(&sv.container_id)
                && (any_contract_changed || !analyzed_ids.contains(&sv.symbol_id))
        })
        .cloned()
        .collect();
    let mut out_writes = Vec::new();
    let mut out_ids = Vec::new();
    for sv in candidates {
        let (refs, contract) =
            adapter
                .analyze_symbol(snap, &sv)
                .map_err(|message| CommitError::AnalysisFailed {
                    symbol_id: sv.symbol_id.clone(),
                    message,
                })?;
        if refs == sv.refs && contract == sv.contract {
            continue;
        }
        if let Some(undo_ref) = undo.as_deref_mut() {
            undo_ref
                .syms
                .entry(sv.symbol_id.clone())
                .or_insert_with(|| snap.symbols.get(&sv.symbol_id).cloned());
        }
        let mut next = sv;
        next.refs = refs;
        next.contract = contract;
        next.rehash();
        let mut in_snap = next.clone();
        in_snap.sym_ver = 0;
        in_snap.rehash();
        snap.symbols.insert(next.symbol_id.clone(), in_snap);
        out_ids.push(next.symbol_id.clone());
        out_writes.push(next);
    }
    Ok((out_writes, out_ids))
}

pub(super) fn restore_probe_undo(snap: &mut Snapshot, undo: ProbeUndo) {
    snap.snapshot_id = undo.snapshot_id;
    for (sid, prev) in undo.syms {
        match prev {
            Some(sv) => {
                snap.symbols.insert(sid, sv);
            }
            None => {
                snap.symbols.remove(&sid);
            }
        }
    }
    for (cid, prev) in undo.ctrs {
        match prev {
            Some(ctr) => {
                snap.containers.insert(cid, ctr);
            }
            None => {
                snap.containers.remove(&cid);
            }
        }
    }
}

pub(super) fn commit_batch_to_tx(
    engine: &mut CommitEngine,
    tx_id: TxId,
    imports: Vec<PreparedImportUpdate>,
    analyzed_writes: Vec<(SymbolVersion, BTreeSet<ContainerId>, Option<Contract>)>,
    reanalysed_writes: Vec<SymbolVersion>,
    deletes: Vec<PreparedDeleteContainer>,
) -> Result<BTreeSet<SymbolId>, CommitError> {
    let tx = engine.tx(tx_id)?;
    let mut new_syms = BTreeSet::new();
    for (sv, _, _) in &analyzed_writes {
        if !tx.writes.contains_key(&sv.symbol_id) {
            new_syms.insert(sv.symbol_id.clone());
        }
    }
    for sv in &reanalysed_writes {
        if !tx.writes.contains_key(&sv.symbol_id) {
            new_syms.insert(sv.symbol_id.clone());
        }
    }
    let import_cids: BTreeSet<&str> = imports.iter().map(|u| u.cid.as_str()).collect();
    let new_imports = imports
        .iter()
        .filter(|u| !tx.container_writes.contains_key(&u.cid))
        .count();
    let new_deletes = deletes
        .iter()
        .filter(|d| {
            !d.created_here
                && !tx.container_writes.contains_key(&d.cid)
                && !import_cids.contains(d.cid.as_str())
        })
        .count();
    engine.check_stage_limit(tx, new_syms.len() + new_imports + new_deletes)?;
    let tx = engine
        .txs
        .get_mut(&tx_id)
        .ok_or(CommitError::TxNotFound(tx_id))?;
    let mut check_set = BTreeSet::new();
    for u in imports {
        check_set.extend(u.live_ids);
        tx.container_bases
            .entry(u.cid.clone())
            .or_insert(u.base_record);
        tx.container_writes.insert(u.cid, u.next);
    }
    for (sv, touched, contract_override) in analyzed_writes {
        let sym_id = sv.symbol_id.clone();
        check_set.insert(sym_id.clone());
        match contract_override {
            Some(c) => {
                tx.contract_overrides.insert(sym_id.clone(), c);
            }
            None => {
                tx.contract_overrides.remove(&sym_id);
            }
        }
        tx.writes.insert(sym_id, sv);
        tx.order_touched.extend(touched);
    }
    for sv in reanalysed_writes {
        check_set.insert(sv.symbol_id.clone());
        tx.writes.insert(sv.symbol_id.clone(), sv);
    }
    for d in deletes {
        tx.container_writes.remove(&d.cid);
        if d.created_here {
            tx.container_bases.remove(&d.cid);
        } else {
            tx.container_bases
                .entry(d.cid.clone())
                .or_insert(d.base_record);
            tx.deleted_containers.insert(d.cid);
        }
    }
    Ok(check_set)
}

#[cfg(test)]
mod batch_stage_tests {
    use super::CommitEngine;
    use crate::adapter::test_support::{VocabAdapter, symbol};
    use crate::store::{MemoryStore, StoreError};
    use sace_model::{Container, Contract, Snapshot, SymbolVersion};
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct SpyStore<'a> {
        inner: &'a MemoryStore,
        closure_loads: AtomicUsize,
    }

    fn refuse_write(method: &str) -> StoreError {
        StoreError::Backend(format!("read-only test store: {method}"))
    }

    crate::delegate_object_store! {
        impl ObjectStore for SpyStore<'_> => |this| this.inner;
        refuse_writes => refuse_write;
        fn get_closure_snapshot(&self, id: &str, seeds: &BTreeSet<String>) -> Result<Snapshot, StoreError> {
            self.closure_loads.fetch_add(1, Ordering::Relaxed);
            self.inner.get_closure_snapshot(id, seeds)
        }
        fn unpin(&mut self, _pin_id: &str) {}
        fn gc_sweep(&mut self) -> usize { 0 }
    }

    #[test]
    fn stage_writes_batches_50_rewrites_across_20_files_in_one_load_and_one_derived_pass() {
        let mut syms = BTreeMap::new();
        let mut ctrs = BTreeMap::new();
        for f in 0_u64..20 {
            let cid = format!("ctr_{f}");
            let mut ctr = Container::new(&cid, "toy", "module", format!("src/f_{f}.toy"), false);
            for k in 0_u64..3 {
                let sid = format!("sym_{f}_{k}");
                let mut sv = symbol("pub", &format!("fn {sid}() {{}}"));
                sv.symbol_id = sid.clone();
                sv.display_name = sid.clone();
                sv.container_id = cid.clone();
                sv.contract = Contract::new("toy", &sid);
                sv.order_rank = k + 1;
                sv.rehash();
                ctr.members.push(sid.clone());
                syms.insert(sid, sv);
            }
            ctr.rehash();
            ctrs.insert(cid, ctr);
        }
        let (mut mem, _) =
            MemoryStore::init_with_root(Snapshot::from_maps(syms.clone(), ctrs), "main");
        let adapter = VocabAdapter::default();
        let mut engine = CommitEngine::with_limits(3, 128);
        let tx_id = engine.begin_tx(&mut mem, "agent", "main").expect("tx");
        let spy = SpyStore {
            inner: &mem,
            closure_loads: AtomicUsize::new(0),
        };

        let mut batch: Vec<(SymbolVersion, BTreeSet<String>)> = Vec::new();
        for i in 0..50 {
            let f = i % 20;
            let k = i / 20;
            let sid = format!("sym_{f}_{k}");
            let mut sv = syms[&sid].clone();
            sv.body = format!("fn {sid}() {{ {i} }}");
            sv.rehash();
            batch.push((sv, BTreeSet::from([format!("ctr_{f}")])));
        }
        CommitEngine::reset_stage_metrics();
        let diags = engine
            .stage_writes(&spy, &adapter, tx_id, batch)
            .expect("stage_writes");
        assert!(diags.is_empty());
        assert_eq!(
            spy.closure_loads.load(Ordering::Relaxed),
            1,
            "exactly 1 DB closure load"
        );
        assert_eq!(CommitEngine::stage_db_closure_loads(), 1);
        assert_eq!(CommitEngine::stage_derived_write_passes(), 1);
        assert_eq!(engine.active_tx(tx_id).expect("tx").writes.len(), 50);
    }
}

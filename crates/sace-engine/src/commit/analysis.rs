use super::{CommitEngine, CommitError, ContainerOps, TxHandle};
use crate::adapter::{LanguageAdapter, SymbolAnalysis};
use crate::graph_audit::check_unresolved_ratchet;
use crate::store::{ObjectStore, StoreError};
use sace_model::{ContainerId, Contract, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// Whether a staged write must be (re-)analysed: it is live and its body, refs, contract or doc
/// differ from its version at the base (or it is new). A doc-only difference re-analyses too, so an
/// edit-then-revert of a doc comment within one tx never keeps the edited `doc`. Renames, moves and deletes of an untouched body skip.
pub(super) fn needs_analysis(sv: &SymbolVersion, base: Option<&SymbolVersion>) -> bool {
    sv.alive
        && base.is_none_or(|b| {
            b.body != sv.body
                || b.language != sv.language
                || b.refs != sv.refs
                || b.contract != sv.contract
                || b.doc != sv.doc
        })
}

/// The version of a staged write handed to the adapter for analysis: its refs are widened with the
/// base version's refs, so every name its container imported at the base stays bound in the
/// projected overlay (e.g. a call dropped and then restored within one tx). The extracted refs
/// come solely from the body, so the widening never leaks into the result.
pub(super) fn analysis_probe(sv: &SymbolVersion, base: Option<&SymbolVersion>) -> SymbolVersion {
    let mut probe = sv.clone();
    if let Some(b) = base {
        probe.refs.extend(b.refs.iter().cloned());
    }
    probe
}

/// Containers holding the contract peers of `syms` (see
/// [`LanguageAdapter::analysis_seed_patterns`]): resolved through the store's body grep so a
/// brand-new cross-language consumer's producer (which no stored edge leads to yet) is part of
/// the closure slice it is analysed and validated against. Seeds only; never `order_touched`.
pub(super) fn contract_peer_seeds<'a>(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    snapshot_id: &str,
    syms: impl IntoIterator<Item = &'a SymbolVersion>,
) -> Result<BTreeSet<ContainerId>, StoreError> {
    let patterns = peer_patterns(adapter, syms);
    let mut out = BTreeSet::new();
    for pattern in patterns {
        // No truncating limit: a prefix-sharing contract name must never crowd out the producer.
        for hit in store.grep_in_snapshot(snapshot_id, &pattern, usize::MAX)? {
            out.insert(hit.container_id);
        }
    }
    Ok(out)
}

/// Containers where `target_ref`'s `HEAD` may differ from the on-disk checkout a language adapter
/// mirrors its UNPROJECTED files from: every container changed since the ref's root (import) or
/// last `git-sync:` commit, via `ObjectStore::changed_containers_between` (`O(k)` on `SqliteStore`).
///
/// Why: a closure slice projects only the tx's containers and their dependency closure, and the
/// adapter fills in every other file from disk. A sibling module committed to `main` but never
/// exported (a new `pub mod extra;` and its `extra.rs`, a caller in another file, a deleted
/// file's parent `mod` line) would then be type-checked against its stale on-disk copy, and a
/// valid commit rejected (or a broken one accepted). Seeding every drifted container makes the
/// projected slice agree with `HEAD` wherever `HEAD` differs from the imported checkout.
///
/// Returns `Ok(Some(drift))` when the exact drift superset is bounded, or `Ok(None)` when the
/// store cannot bound the delta cheaply (e.g. a container path change, a `gc_sweep` that compacted
/// `HEAD` into a standalone base, a missing ancestor commit, or a history past the store's
/// delta-chain walk). Callers MUST fall back to loading the full snapshot on `None` — never
/// silently dropping drift (#137).
pub(super) fn disk_drift_seeds(
    store: &dyn ObjectStore,
    target_ref: &str,
) -> Result<Option<BTreeSet<ContainerId>>, CommitError> {
    if !store.supports_delta_commit() {
        return Ok(Some(BTreeSet::new()));
    }
    let head_cid = match store.get_ref(target_ref) {
        Ok(cid) => cid,
        Err(StoreError::RefNotFound(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let head = match store.get_commit(&head_cid) {
        Ok(c) => c,
        Err(StoreError::CommitNotFound(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut visited = BTreeSet::new();
    let mut cur = head.clone();
    let root_snapshot = loop {
        if !visited.insert(cur.commit_id.clone()) {
            return Ok(None);
        }
        // `sync_from_git` writes a snapshot that matches the on-disk checkout, so
        // disk drift since the last sync starts here rather than at the original import root.
        if cur.agent_id.starts_with("git-sync:") {
            break cur.snapshot_id;
        }
        match cur.parents.first() {
            None => break cur.snapshot_id,
            Some(parent) => match store.get_commit(parent) {
                Ok(c) => cur = c,
                Err(StoreError::CommitNotFound(_)) => return Ok(None),
                Err(e) => return Err(e.into()),
            },
        }
    };
    Ok(store.changed_containers_between(&root_snapshot, &head.snapshot_id)?)
}

/// Load the validation / analysis slice of `snapshot_id` seeded with `seeds`, every container
/// drifted from the on-disk checkout since `tx.target_ref`'s import or last `git-sync:` commit
/// ([`disk_drift_seeds`]), and every container matching `adapter.validation_auxiliary_files()`.
///
/// Never silently drops snapshot-vs-disk drift (#137): when [`disk_drift_seeds`] cannot bound
/// the delta (`None`, e.g. a container rename, GC compaction into a standalone base, a missing
/// ancestor commit, or a history longer than the store's delta-chain walk) or when `tx` itself
/// touches a declared validation auxiliary file (e.g. `Cargo.toml`, `tsconfig.json`,
/// `pyproject.toml`), this loads the full snapshot so tracked sources and configs always come
/// from SACE rather than from a drifted on-disk checkout.
pub(super) fn load_slice_with_drift(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    snapshot_id: &str,
    seeds: &mut BTreeSet<ContainerId>,
) -> Result<Snapshot, CommitError> {
    let auxiliary = adapter.validation_auxiliary_files();
    if !auxiliary.is_empty() {
        let staged_auxiliary = tx.container_writes.values().any(|ctr| {
            crate::adapter::matches_validation_auxiliary_file(&ctr.path_meta, &auxiliary)
        });
        if staged_auxiliary {
            return Ok(store.get_snapshot(snapshot_id)?);
        }
        if !seeds.is_empty()
            && store
                .get_containers_in_snapshot(snapshot_id, seeds)?
                .values()
                .any(|ctr| {
                    crate::adapter::matches_validation_auxiliary_file(&ctr.path_meta, &auxiliary)
                })
        {
            return Ok(store.get_snapshot(snapshot_id)?);
        }
    }
    let Some(drift) = disk_drift_seeds(store, &tx.target_ref)? else {
        return Ok(store.get_snapshot(snapshot_id)?);
    };
    seeds.extend(drift);
    if !auxiliary.is_empty() {
        for path in store.container_paths_in_snapshot(snapshot_id)? {
            if crate::adapter::matches_validation_auxiliary_file(&path, &auxiliary) {
                seeds.extend(store.find_container_by_path_in_snapshot(snapshot_id, &path)?);
            }
        }
    }
    Ok(store.get_closure_snapshot(snapshot_id, seeds)?)
}

/// Body patterns locating the contract peers of every live symbol in `syms`.
pub(super) fn peer_patterns<'a>(
    adapter: &dyn LanguageAdapter,
    syms: impl IntoIterator<Item = &'a SymbolVersion>,
) -> BTreeSet<String> {
    let mut patterns = BTreeSet::new();
    for sv in syms {
        if sv.alive {
            patterns.extend(adapter.analysis_seed_patterns(sv));
        }
    }
    patterns
}

/// `symbol_id -> sym_ver` of every live contract peer (store hit of `patterns`) in `snapshot_id`,
/// excluding `exclude`. Phase 2 guard (f): a peer created, deleted or edited between the check
/// snapshot and HEAD (e.g. a concurrent second producer of the same contract name, which shares
/// no edge with this tx) makes the tx stale.
pub(super) fn store_peer_versions(
    store: &dyn ObjectStore,
    snapshot_id: &str,
    patterns: &BTreeSet<String>,
    exclude: &BTreeSet<SymbolId>,
) -> Result<BTreeMap<SymbolId, u64>, StoreError> {
    let mut out = BTreeMap::new();
    for pattern in patterns {
        for hit in store.grep_in_snapshot(snapshot_id, pattern, usize::MAX)? {
            if !exclude.contains(&hit.symbol_id) {
                out.insert(hit.symbol_id, hit.sym_ver);
            }
        }
    }
    Ok(out)
}

/// [`store_peer_versions`] over an in-memory snapshot (the full-snapshot commit path).
pub(super) fn snapshot_peer_versions(
    snapshot: &Snapshot,
    patterns: &BTreeSet<String>,
    exclude: &BTreeSet<&SymbolId>,
) -> BTreeMap<SymbolId, u64> {
    snapshot
        .live_symbols()
        .filter(|(id, sv)| {
            !exclude.contains(id) && patterns.iter().any(|p| sv.body.contains(p.as_str()))
        })
        .map(|(id, sv)| (id.clone(), sv.sym_ver))
        .collect()
}

/// Re-extract `refs` + `contract` (+ `doc`, when the adapter reports it) of one staged write
/// against `overlay` (fail closed).
///
/// The fresh `doc` is applied BEFORE the contract override is finalized and before `rehash()`, so
/// `version_hash`, the cross-language directive scan and the BM25 doc column all see the doc
/// comment the new body actually carries (a removed doc comment clears it).
pub(super) fn analyze_one(
    adapter: &dyn LanguageAdapter,
    overlay: &Snapshot,
    sv: &SymbolVersion,
    contract_override: Option<&Contract>,
) -> Result<SymbolVersion, CommitError> {
    let analysis = adapter.analyze_symbol_with_doc(overlay, sv);
    apply_analysis(adapter, sv, analysis, contract_override)
}

/// The adapter's one-pass analysis of `symbols` against one `overlay`, or `None` when it analyses
/// one symbol at a time. A reply of the wrong length is discarded, never zipped short.
pub(super) fn analyze_batch(
    adapter: &dyn LanguageAdapter,
    overlay: &Snapshot,
    symbols: &[&SymbolVersion],
) -> Option<Vec<Result<SymbolAnalysis, String>>> {
    if symbols.len() < 2 {
        return None;
    }
    adapter
        .analyze_symbols_with_doc(overlay, symbols)
        .filter(|out| out.len() == symbols.len())
}

/// `sv` carrying an adapter's `analysis` of it (see [`analyze_one`]).
pub(super) fn apply_analysis(
    adapter: &dyn LanguageAdapter,
    sv: &SymbolVersion,
    analysis: Result<SymbolAnalysis, String>,
    contract_override: Option<&Contract>,
) -> Result<SymbolVersion, CommitError> {
    let analysis = analysis.map_err(|message| CommitError::AnalysisFailed {
        symbol_id: sv.symbol_id.clone(),
        message,
    })?;
    let mut next = sv.clone();
    next.refs = analysis.refs;
    if let Some(doc) = analysis.doc {
        next.doc = doc;
    }
    // An explicit override replaces the adapter's contract, but the adapter still finalizes it
    // (e.g. the polyglot router re-attaches the cross-language schema the face must carry).
    next.contract = match contract_override {
        Some(c) => adapter.finalize_contract(&next, c),
        None => analysis.contract,
    };
    next.rehash();
    Ok(next)
}

/// Re-analyse every staged write that needs it against `base + writes + ops`, so edges and
/// contracts reflect the bindings in force NOW (a later write in the tx, e.g. `move_symbol`, a
/// created container, or a rebase can change what a name in an earlier-staged body resolves to).
pub(super) fn reanalyze_writes(
    adapter: &dyn LanguageAdapter,
    base: &Snapshot,
    writes: &BTreeMap<SymbolId, SymbolVersion>,
    ops: ContainerOps<'_>,
    order_touched: &BTreeSet<ContainerId>,
    overrides: &BTreeMap<SymbolId, Contract>,
) -> Result<BTreeMap<SymbolId, SymbolVersion>, CommitError> {
    if !writes
        .values()
        .any(|sv| needs_analysis(sv, base.symbols.get(&sv.symbol_id)))
    {
        return Ok(writes.clone());
    }
    let probes: BTreeMap<SymbolId, SymbolVersion> = writes
        .iter()
        .map(|(sid, sv)| {
            let base_sv = base.symbols.get(sid);
            let p = if needs_analysis(sv, base_sv) {
                analysis_probe(sv, base_sv)
            } else {
                sv.clone()
            };
            (sid.clone(), p)
        })
        .collect();
    let overlay =
        CommitEngine::overlay(base, &probes, &BTreeMap::new(), ops, order_touched, 0, None);
    let pending: Vec<&SymbolId> = writes
        .iter()
        .filter(|(sid, sv)| needs_analysis(sv, base.symbols.get(*sid)))
        .map(|(sid, _)| sid)
        .collect();
    let symbols: Vec<&SymbolVersion> = pending.iter().map(|sid| &probes[*sid]).collect();
    let mut batch = analyze_batch(adapter, &overlay, &symbols).map(Vec::into_iter);
    let mut out = writes.clone();
    for (sid, probe) in pending.into_iter().zip(symbols) {
        let analysis = batch
            .as_mut()
            .and_then(Iterator::next)
            .unwrap_or_else(|| adapter.analyze_symbol_with_doc(&overlay, probe));
        out.insert(
            sid.clone(),
            apply_analysis(adapter, probe, analysis, overrides.get(sid))?,
        );
    }
    Ok(out)
}

/// Phase 1 prelude of a split commit, runnable WITHOUT any store or commit lock: `tx` with every
/// staged body re-extracted (refs + contract) against `base_snapshot + staged`, exactly as
/// [`CommitEngine::commit_with_meta`] does before its own Phase 1. Feed the result to
/// [`CommitEngine::phase1_check_full`] and then [`super::phase2_cas`].
pub fn reanalyze_tx(
    adapter: &dyn LanguageAdapter,
    base_snapshot: &Snapshot,
    tx: &TxHandle,
) -> Result<TxHandle, CommitError> {
    let writes = reanalyze_writes(
        adapter,
        base_snapshot,
        &tx.writes,
        tx.container_ops(),
        &tx.order_touched,
        &tx.contract_overrides,
    )?;
    check_unresolved_ratchet(tx.unresolved_ratchet, base_snapshot, &writes)
        .map_err(CommitError::ValidationFailed)?;
    Ok(TxHandle {
        writes,
        ..tx.clone()
    })
}

//! Transaction-overlay exact and semantic symbol search helpers.

use sace_engine::search::{SearchFilter, bm25_rank_snapshot};
use sace_engine::{ObjectStore, TxHandle};
use sace_model::{Container, ContainerId, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn tx_search_base_filter(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    filter: &SearchFilter,
) -> Result<SearchFilter, String> {
    let mut hidden: BTreeSet<ContainerId> = tx.deleted_containers.clone();
    for (cid, ctr) in &tx.container_writes {
        if tx
            .container_bases
            .get(cid)
            .and_then(Option::as_ref)
            .is_some_and(|b| b.path_meta != ctr.path_meta)
        {
            hidden.insert(cid.clone());
        }
    }
    let mut hidden_syms: usize = 0;
    if !hidden.is_empty() {
        let ctrs = store
            .get_containers_in_snapshot(&tx.base_snapshot_id, &hidden)
            .map_err(|e| e.to_string())?;
        for cid in &hidden {
            let mut n = ctrs.get(cid).map_or(0, |c| c.members.len());
            if n == 0 {
                n = store
                    .container_members_in_snapshot(&tx.base_snapshot_id, cid)
                    .map_err(|e| e.to_string())?
                    .len();
            }
            hidden_syms = hidden_syms.saturating_add(n);
        }
    }
    Ok(SearchFilter {
        path_prefix: filter.path_prefix.clone(),
        kind: filter.kind.clone(),
        limit: filter
            .limit
            .saturating_add(tx.writes.len())
            .saturating_add(hidden_syms),
    })
}

fn tx_search_containers(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    cids: impl IntoIterator<Item = ContainerId>,
) -> Result<BTreeMap<ContainerId, Container>, String> {
    let mut containers = BTreeMap::new();
    let mut needed = BTreeSet::new();
    for cid in cids {
        if let Some(ctr) = tx.container_writes.get(&cid) {
            containers.insert(cid, ctr.clone());
        } else {
            needed.insert(cid);
        }
    }
    if !needed.is_empty() {
        containers.extend(
            store
                .get_containers_in_snapshot(&tx.base_snapshot_id, &needed)
                .map_err(|e| e.to_string())?,
        );
    }
    Ok(containers)
}

/// Exact (case-insensitive substring) search over `snap_id` or an open `tx` overlay.
pub(super) fn exact_search_with_tx(
    store: &dyn ObjectStore,
    snap_id: &str,
    tx: Option<&TxHandle>,
    q: &str,
    filter: &SearchFilter,
) -> Result<Vec<SymbolVersion>, String> {
    // @sace-calls tx_search_base_filter
    // @sace-calls tx_search_containers
    let Some(tx) = tx else {
        return store
            .search_symbols_filtered_in_snapshot(snap_id, q, filter)
            .map_err(|e| e.to_string());
    };
    if filter.limit == 0 {
        return Ok(Vec::new());
    }
    let base_filter = tx_search_base_filter(store, tx, filter)?;
    let base_hits = store
        .search_symbols_filtered_in_snapshot(&tx.base_snapshot_id, q, &base_filter)
        .map_err(|e| e.to_string())?;
    let mut by_id: BTreeMap<SymbolId, SymbolVersion> = BTreeMap::new();
    for sv in base_hits {
        if tx.writes.contains_key(&sv.symbol_id) || tx.deleted_containers.contains(&sv.container_id)
        {
            continue;
        }
        if let Some(staged_ctr) = tx.container_writes.get(&sv.container_id)
            && let Some(prefix) = filter.path_prefix.as_deref()
            && !staged_ctr.path_meta.starts_with(prefix)
        {
            continue;
        }
        by_id.insert(sv.symbol_id.clone(), sv);
    }

    let q_lower = q.to_lowercase();
    let matches_query = |sv: &SymbolVersion| {
        sv.alive
            && sv.display_name.to_lowercase().contains(&q_lower)
            && filter.kind.as_deref().is_none_or(|k| sv.kind == k)
    };
    if let Some(prefix) = filter.path_prefix.as_deref() {
        for (cid, staged_ctr) in &tx.container_writes {
            if tx.deleted_containers.contains(cid) || !staged_ctr.path_meta.starts_with(prefix) {
                continue;
            }
            let moved_in = tx
                .container_bases
                .get(cid)
                .and_then(Option::as_ref)
                .is_some_and(|base| !base.path_meta.starts_with(prefix));
            if moved_in {
                for sv in store
                    .container_members_in_snapshot(&tx.base_snapshot_id, cid)
                    .map_err(|e| e.to_string())?
                {
                    if !tx.writes.contains_key(&sv.symbol_id) && matches_query(&sv) {
                        by_id.insert(sv.symbol_id.clone(), sv);
                    }
                }
            }
        }
    }

    let staged_matches: Vec<&SymbolVersion> = tx
        .writes
        .values()
        .filter(|sv| !tx.deleted_containers.contains(&sv.container_id) && matches_query(sv))
        .collect();
    let ctrs = if filter.path_prefix.is_some() {
        tx_search_containers(
            store,
            tx,
            staged_matches.iter().map(|sv| sv.container_id.clone()),
        )?
    } else {
        BTreeMap::new()
    };
    for sv in staged_matches {
        let path_ok = filter.path_prefix.as_deref().is_none_or(|prefix| {
            ctrs.get(&sv.container_id)
                .is_some_and(|ctr| ctr.path_meta.starts_with(prefix))
        });
        if path_ok {
            by_id.insert(sv.symbol_id.clone(), sv.clone());
        }
    }
    Ok(by_id.into_values().take(filter.limit).collect())
}

/// Semantic BM25 search over `snap_id` or an open `tx` overlay.
pub(super) fn semantic_search_with_tx(
    store: &dyn ObjectStore,
    snap_id: &str,
    tx: Option<&TxHandle>,
    q: &str,
    filter: &SearchFilter,
) -> Result<Vec<sace_engine::search::ScoredSymbol>, String> {
    // @sace-calls tx_search_base_filter
    // @sace-calls tx_search_containers
    let Some(tx) = tx else {
        return store
            .search_symbols_bm25_in_snapshot(snap_id, q, filter)
            .map_err(|e| e.to_string());
    };
    if filter.limit == 0 {
        return Ok(Vec::new());
    }
    let base_filter = tx_search_base_filter(store, tx, filter)?;
    let base_hits = store
        .search_symbols_bm25_in_snapshot(&tx.base_snapshot_id, q, &base_filter)
        .map_err(|e| e.to_string())?;
    let mut symbols: BTreeMap<SymbolId, SymbolVersion> = base_hits
        .into_iter()
        .map(|h| h.symbol)
        .filter(|sv| {
            !tx.writes.contains_key(&sv.symbol_id)
                && !tx.deleted_containers.contains(&sv.container_id)
        })
        .map(|sv| (sv.symbol_id.clone(), sv))
        .collect();
    for (cid, staged_ctr) in &tx.container_writes {
        if tx.deleted_containers.contains(cid) {
            continue;
        }
        let path_changed = tx
            .container_bases
            .get(cid)
            .and_then(Option::as_ref)
            .is_some_and(|base| base.path_meta != staged_ctr.path_meta);
        if path_changed {
            for sv in store
                .container_members_in_snapshot(&tx.base_snapshot_id, cid)
                .map_err(|e| e.to_string())?
            {
                if sv.alive && !tx.writes.contains_key(&sv.symbol_id) {
                    symbols.insert(sv.symbol_id.clone(), sv);
                }
            }
        }
    }
    for sv in tx.writes.values() {
        if sv.alive && !tx.deleted_containers.contains(&sv.container_id) {
            symbols.insert(sv.symbol_id.clone(), sv.clone());
        }
    }
    let containers = tx_search_containers(
        store,
        tx,
        symbols.values().map(|sv| sv.container_id.clone()),
    )?;
    let snap = Snapshot::from_maps(symbols, containers);
    Ok(bm25_rank_snapshot(&snap, q, filter))
}

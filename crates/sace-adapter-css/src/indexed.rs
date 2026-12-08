use crate::{CssAdapter, Dialect, LANGUAGE, is_stylesheet_path, resolve::Index};
use sace_engine::cross_lang::contract_with_schema;
use sace_engine::{IndexedImport, IndexedImportResult};
use sace_model::{DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};
use std::mem::size_of;

pub(crate) fn reconcile(
    input: &IndexedImport<'_>,
    partial: &mut Snapshot,
) -> Result<Option<IndexedImportResult>, String> {
    if partial.containers.is_empty()
        && !input
            .changed_paths
            .iter()
            .chain(input.removed_paths)
            .any(|path| is_stylesheet_path(path))
    {
        return Ok(Some(IndexedImportResult::default()));
    }

    // Reserve space for one stylesheet read, its edges and the staged rewrites.
    let fits = |pending: u64, index: &Index| {
        pending.saturating_add(index.retained_bytes)
            <= sace_host::sync_memory::batch_limit_bytes() / 3
    };
    let mut pending = partial.symbols.values().map(record_bytes).sum();
    let mut index = Index::new(partial);
    if !fits(pending, &index) {
        return Ok(None);
    }
    let paths = input
        .store
        .container_paths_in_snapshot(input.base_snapshot)
        .map_err(|error| error.to_string())?
        .into_iter()
        .filter(|path| is_stylesheet_path(path))
        .collect();
    let ids: BTreeSet<_> = input
        .store
        .container_ids_for_paths_in_snapshot(input.base_snapshot, &paths)
        .map_err(|error| error.to_string())?
        .into_values()
        .flatten()
        .filter(|id| !input.replaced_container_ids.contains(id))
        .collect();
    let mut files = Vec::new();
    // The resolver only retains precedence facts, never the stylesheet declarations' bodies.
    for id in ids {
        let ids = BTreeSet::from([id]);
        let view = input
            .store
            .get_container_slice(input.base_snapshot, &ids)
            .map_err(|error| error.to_string())?;
        for (id, container) in &view.containers {
            if container.language != LANGUAGE {
                continue;
            }
            index.add_container(
                container,
                container
                    .members
                    .iter()
                    .filter_map(|id| view.symbols.get(id)),
                id,
            );
            files.push((id.clone(), CssAdapter::dialect_of(&view, id)));
            let members: BTreeSet<_> = container.members.iter().collect();
            for id in members {
                if let Some(symbol) = view.symbols.get(id)
                    && symbol.alive
                    && symbol.language == LANGUAGE
                {
                    index.add_symbol(id, symbol);
                }
            }
        }
        if !fits(
            pending.saturating_add(view.symbols.values().map(record_bytes).sum()),
            &index,
        ) {
            return Ok(None);
        }
    }

    // A missing Sass import or global selector may gain a target without a prior reverse edge.
    // Recheck every consumer against the compact index and save only records whose links change.
    let mut relinked = BTreeMap::new();
    for (id, dialect) in files {
        let symbols = input
            .store
            .container_members_in_snapshot(input.base_snapshot, &id)
            .map_err(|error| error.to_string())?;
        for mut symbol in symbols {
            if !symbol.alive || symbol.language != LANGUAGE {
                continue;
            }
            let mut analysis = CssAdapter::analyze_dialect(&index, &symbol, dialect);
            analysis.refs.extend(
                symbol
                    .refs
                    .iter()
                    .filter(|edge| edge.kind == EdgeKind::CrossLangContract)
                    .cloned(),
            );
            analysis.contract = contract_with_schema(&symbol, &analysis.contract);
            if CssAdapter::apply_analysis(&mut symbol, analysis) {
                pending = pending.saturating_add(record_bytes(&symbol));
                if !fits(pending, &index) {
                    return Ok(None);
                }
                relinked.insert(symbol.symbol_id.clone(), symbol);
            }
        }
    }
    for symbol in partial.symbols.values_mut() {
        let dialect = partial.containers.get(&symbol.container_id).map_or_else(
            || Dialect::guess(&symbol.body),
            |container| Dialect::from_path(&container.path_meta).unwrap_or_default(),
        );
        let analysis = CssAdapter::analyze_dialect(&index, symbol, dialect);
        CssAdapter::apply_analysis(symbol, analysis);
    }
    partial.symbols.extend(relinked);
    partial.compute_id();
    Ok(Some(IndexedImportResult::default()))
}

fn record_bytes(symbol: &SymbolVersion) -> u64 {
    let inline = 2 * size_of::<SymbolVersion>();
    let strings = [
        &symbol.body,
        &symbol.doc,
        &symbol.contract.surface,
        &symbol.symbol_id,
        &symbol.display_name,
        &symbol.container_id,
        &symbol.namespace,
    ]
    .into_iter()
    .map(String::capacity)
    .sum::<usize>();
    let edges = symbol
        .refs
        .iter()
        .map(|edge| 2 * size_of::<DependencyEdge>() + edge.to.capacity())
        .sum::<usize>();
    (inline + strings + edges) as u64
}

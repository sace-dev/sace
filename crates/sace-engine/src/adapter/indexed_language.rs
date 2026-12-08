//! Indexed reconciliation for adapters whose links are confined to one language.

use super::{IndexedImport, IndexedImportResult};
use crate::cross_lang::contract_with_schema;
use sace_model::{Container, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};
use std::mem::size_of;

impl IndexedImport<'_> {
    /// Load only this language's unchanged indexed containers and link the language view as a
    /// unit. Use this when the native resolver has global precedence rules within its language.
    /// The caller supplies the current sync memory budget while the index is read.
    ///
    /// # Errors
    /// Returns an error if an indexed read fails. Returns `None` if the untouched language
    /// context would hydrate the full graph or exceed the memory budget.
    pub fn relink_indexed_language(
        &self,
        partial: &mut Snapshot,
        language: &str,
        owns_path: impl Fn(&str) -> bool,
        budget_bytes: impl Fn() -> u64,
        relink: impl FnOnce(&mut Snapshot),
    ) -> Result<Option<IndexedImportResult>, String> {
        if partial.containers.is_empty()
            && !self
                .changed_paths
                .iter()
                .chain(self.removed_paths)
                .any(|path| owns_path(path))
        {
            return Ok(Some(IndexedImportResult::default()));
        }

        let mut paths = self
            .store
            .container_paths_in_snapshot(self.base_snapshot)
            .map_err(|error| error.to_string())?;
        let count = paths.len();
        paths.retain(|path| owns_path(path));
        let ids: Vec<_> = self
            .store
            .container_ids_for_paths_in_snapshot(self.base_snapshot, &paths)
            .map_err(|error| error.to_string())?
            .into_values()
            .flatten()
            .filter(|id| !self.replaced_container_ids.contains(id))
            .collect();
        if !ids.is_empty() && count == paths.len() {
            return Ok(None);
        }
        let mut before = BTreeMap::new();
        let mut view = Snapshot::default();
        let mut used = record_bytes(partial);
        // The resolver also needs an index and an output set of references. Leave room for both.
        let fits = |used: u64| used <= budget_bytes() / 3;
        if !fits(used) {
            return Ok(None);
        }
        for batch in ids.chunks(32) {
            let ids = batch.iter().cloned().collect();
            let mut slice = self
                .store
                .get_container_slice(self.base_snapshot, &ids)
                .map_err(|error| error.to_string())?;
            slice
                .containers
                .retain(|_, container| container.language == language);
            slice
                .symbols
                .retain(|_, symbol| slice.containers.contains_key(&symbol.container_id));
            used = used.saturating_add(record_bytes(&slice));
            if !fits(used) {
                return Ok(None);
            }
            view.containers.append(&mut slice.containers);
            view.symbols.append(&mut slice.symbols);
        }
        let mut changed = std::mem::take(partial);
        for (id, symbol) in &view.symbols {
            before.insert(
                id.clone(),
                (symbol.version_hash.clone(), symbol.refs.clone()),
            );
        }
        let source_containers: BTreeSet<_> = changed.containers.keys().cloned().collect();
        view.containers.append(&mut changed.containers);
        let source_ids: BTreeSet<_> = changed.symbols.keys().cloned().collect();
        view.symbols.append(&mut changed.symbols);
        relink(&mut view);

        partial.containers = view.containers;
        // Keep container records only for actual source imports. Relinking an unchanged
        // stylesheet or document can update its edges, but never changes membership.
        partial
            .containers
            .retain(|id, _| source_containers.contains(id));
        for (id, mut symbol) in view.symbols {
            if let Some((version_hash, previous_edges)) = before.remove(&id) {
                symbol.refs.extend(
                    previous_edges
                        .iter()
                        .filter(|edge| edge.kind == EdgeKind::CrossLangContract)
                        .cloned(),
                );
                let contract = contract_with_schema(&symbol, &symbol.contract);
                if symbol.contract != contract {
                    symbol.contract = contract;
                    symbol.rehash();
                }
                if symbol.version_hash != version_hash || symbol.refs != previous_edges {
                    partial.symbols.insert(id, symbol);
                }
            } else if source_ids.contains(&id) {
                partial.symbols.insert(id, symbol);
            }
        }
        partial.compute_id();
        Ok(Some(IndexedImportResult::default()))
    }
}

fn record_bytes(snapshot: &Snapshot) -> u64 {
    fn strings<'a>(values: impl IntoIterator<Item = &'a String>) -> u64 {
        values.into_iter().map(|text| text.capacity() as u64).sum()
    }
    let symbols = snapshot.symbols.iter().map(|(id, symbol)| {
        (size_of::<SymbolVersion>() as u64) * 2
            + strings([
                id,
                &symbol.symbol_id,
                &symbol.language,
                &symbol.kind,
                &symbol.display_name,
                &symbol.namespace,
                &symbol.container_id,
                &symbol.visibility,
                &symbol.body,
                &symbol.doc,
                &symbol.contract.language,
                &symbol.contract.surface,
                &symbol.contract.contract_hash,
                &symbol.body_hash,
                &symbol.version_hash,
                &symbol.body_commit,
                &symbol.meta_commit,
                &symbol.last_commit,
            ])
            + strings(symbol.parent_id.as_ref())
            + symbol
                .refs
                .iter()
                .map(|edge| (size_of::<DependencyEdge>() as u64) * 2 + edge.to.capacity() as u64)
                .sum::<u64>()
    });
    let containers = snapshot.containers.iter().map(|(id, container)| {
        (size_of::<Container>() as u64) * 2
            + strings([
                id,
                &container.container_id,
                &container.language,
                &container.kind,
                &container.path_meta,
                &container.container_hash,
            ])
            + strings(container.members.iter().chain(&container.external_imports))
            + (size_of::<String>() as u64)
                * (container.members.capacity() + container.external_imports.capacity()) as u64
            + container
                .dep_order
                .iter()
                .map(|entry| size_of_val(entry) as u64 + entry.container_id.capacity() as u64)
                .sum::<u64>()
    });
    symbols.chain(containers).fold(0, u64::saturating_add)
}

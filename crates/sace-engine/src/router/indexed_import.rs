use super::RouterAdapter;
use crate::{IndexedImport, IndexedImportResult, cross_lang};
use sace_model::Snapshot;

impl RouterAdapter {
    pub(super) fn reconcile_indexed_routes(
        &self,
        input: &IndexedImport<'_>,
        partial: &mut Snapshot,
    ) -> Result<Option<IndexedImportResult>, String> {
        let replaced = input
            .store
            .get_containers_in_snapshot(input.base_snapshot, input.replaced_container_ids)
            .map_err(|error| error.to_string())?;
        let mut linked = Snapshot::default();
        let mut result = IndexedImportResult::default();
        for (language, route) in &self.routes {
            let mut part = Self::language_view(partial, language).into_owned();
            let affected = !part.containers.is_empty()
                || !part.symbols.is_empty()
                || replaced.values().any(|c| c.language == *language)
                || input
                    .changed_paths
                    .iter()
                    .chain(input.removed_paths)
                    .any(|path| route.adapter.is_import_resolution_input(path));
            if route.adapter.import_links_are_file_local() {
                // import_files already produced all native links for these files.
            } else if let Some(reconciled) = route
                .adapter
                .reconcile_indexed_import(input, &mut part)
                .map_err(|error| format!("`{language}` indexed reconciliation failed: {error}"))?
            {
                result.semantics.extend(reconciled.semantics);
            } else if affected {
                return Ok(None);
            }
            linked.containers.extend(part.containers);
            linked.symbols.extend(part.symbols);
        }
        if partial
            .containers
            .keys()
            .any(|id| !linked.containers.contains_key(id))
            || partial
                .symbols
                .keys()
                .any(|id| !linked.symbols.contains_key(id))
        {
            return Ok(None);
        }
        let Some(bridge) = cross_lang::relink_indexed(input, &mut linked)? else {
            return Ok(None);
        };
        result.semantics.extend(bridge);
        *partial = linked;
        Ok(Some(result))
    }
}

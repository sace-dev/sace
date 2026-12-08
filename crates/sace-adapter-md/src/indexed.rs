//! Relink Markdown from extracted link inputs and indexed code declarations.

use crate::model::{Ctx, LANGUAGE, LinkTargets, refs_with_baseline};
use sace_engine::adapter::{IndexedImport, IndexedImportSemantics};
use sace_engine::store::symbol_name_keys;
use sace_model::{Container, ContainerId, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

mod facts;

const GROUP_SIZE: usize = 32;

fn candidate_name(keys: &BTreeSet<String>, name: &str) -> bool {
    symbol_name_keys(name).any(|key| keys.contains(key))
}

fn compact_name(mut symbol: SymbolVersion) -> SymbolVersion {
    symbol.body = String::new();
    symbol.doc = String::new();
    symbol.contract.surface = String::new();
    symbol.refs.clear();
    symbol
}

fn code_index(
    input: &IndexedImport<'_>,
    partial: &Snapshot,
    catalog: &BTreeMap<ContainerId, Container>,
    names: &BTreeSet<String>,
) -> Result<BTreeMap<SymbolId, SymbolVersion>, String> {
    if names.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut candidates = BTreeSet::new();
    input
        .store
        .visit_matching_symbol_names(input.base_snapshot, names, &mut |id, _, container| {
            if !input.replaced_container_ids.contains(container)
                && !partial.symbols.contains_key(id)
                && catalog
                    .get(container)
                    .is_some_and(|owner| owner.language != LANGUAGE)
            {
                candidates.insert(id.to_owned());
            }
        })
        .map_err(|error| error.to_string())?;
    if let Some(trace) = input.trace {
        trace(&format!(
            "markdown-name-index keys={} candidates={}",
            names.len(),
            candidates.len()
        ));
    }

    let mut records = BTreeMap::new();
    for group in candidates
        .into_iter()
        .collect::<Vec<_>>()
        .chunks(GROUP_SIZE)
    {
        let rows = input
            .store
            .get_symbols_in_snapshot(input.base_snapshot, &group.iter().cloned().collect())
            .map_err(|error| error.to_string())?;
        records.extend(
            rows.into_iter()
                .filter(|(_, symbol)| symbol.alive && symbol.language != LANGUAGE)
                .map(|(id, symbol)| (id, compact_name(symbol))),
        );
    }
    records.extend(
        partial
            .live_symbols()
            .filter(|(_, symbol)| {
                symbol.language != LANGUAGE && candidate_name(names, &symbol.display_name)
            })
            .map(|(id, symbol)| (id.clone(), compact_name(symbol.clone()))),
    );
    if let Some(trace) = input.trace {
        trace(&format!("markdown-declarations records={}", records.len()));
    }
    let missing_parents: BTreeSet<_> = records
        .values()
        .filter_map(|symbol| {
            symbol
                .parent_id
                .as_ref()
                .filter(|parent| !records.contains_key(*parent))
                .cloned()
        })
        .collect();
    for group in missing_parents
        .into_iter()
        .collect::<Vec<_>>()
        .chunks(GROUP_SIZE)
    {
        let old_parents = input
            .store
            .get_symbols_in_snapshot(
                input.base_snapshot,
                &group
                    .iter()
                    .filter(|id| !partial.symbols.contains_key(*id))
                    .cloned()
                    .collect(),
            )
            .map_err(|error| error.to_string())?;
        records.extend(
            old_parents
                .into_iter()
                .filter(|(_, symbol)| {
                    symbol.alive
                        && catalog.contains_key(&symbol.container_id)
                        && !input.replaced_container_ids.contains(&symbol.container_id)
                })
                .map(|(id, symbol)| (id, compact_name(symbol))),
        );
        records.extend(group.iter().filter_map(|id| {
            partial
                .symbols
                .get(id)
                .map(|symbol| (id.clone(), compact_name(symbol.clone())))
        }));
    }
    Ok(records)
}

fn code_path_targets(
    input: &IndexedImport<'_>,
    partial: &Snapshot,
    catalog: &BTreeMap<ContainerId, Container>,
    paths: &BTreeSet<String>,
    targets: &mut LinkTargets,
) -> Result<(), String> {
    // As in Ctx, the last container ID wins if more than one container owns a path.
    let by_path: BTreeMap<_, _> = catalog
        .values()
        .map(|c| (c.path_meta.as_str(), c))
        .collect();
    let requested: BTreeSet<_> = paths
        .iter()
        .filter_map(|path| {
            by_path
                .get(path.as_str())
                .filter(|container| container.language != LANGUAGE)
                .map(|container| container.container_id.clone())
        })
        .collect();
    let requested: Vec<_> = requested.into_iter().collect();
    for group in requested.chunks(GROUP_SIZE) {
        let retained = group
            .iter()
            .filter(|id| !input.replaced_container_ids.contains(*id))
            .filter(|id| {
                catalog[*id]
                    .members
                    .iter()
                    .any(|member| !partial.symbols.contains_key(member))
            })
            .cloned()
            .collect();
        let rows = input
            .store
            .get_container_slice(input.base_snapshot, &retained)
            .map_err(|error| error.to_string())?;
        for id in group {
            let container = &catalog[id];
            let first = container
                .members
                .iter()
                .filter_map(|member| {
                    partial
                        .symbols
                        .get(member)
                        .or_else(|| rows.symbols.get(member))
                })
                .filter(|symbol| symbol.alive && symbol.container_id == *id)
                .min_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
            if let Some(first) = first {
                targets
                    .first_members
                    .insert(id.clone(), first.symbol_id.clone());
            }
        }
    }
    Ok(())
}

pub(crate) fn reconcile(
    input: &IndexedImport<'_>,
    partial: &mut Snapshot,
) -> Result<Vec<IndexedImportSemantics>, String> {
    let mut previous = BTreeMap::new();
    let mut catalog = BTreeMap::new();
    for container in input
        .store
        .list_containers_in_snapshot(input.base_snapshot, "")
        .map_err(|error| error.to_string())?
    {
        let replaced = input
            .replaced_container_ids
            .contains(&container.container_id);
        if replaced || container.language == LANGUAGE {
            previous.insert(container.container_id.clone(), container.clone());
        }
        if !replaced && !input.removed_paths.contains(&container.path_meta) {
            catalog.insert(container.container_id.clone(), container);
        }
    }
    catalog.extend(partial.containers.clone());
    let mut docs = facts::ReconcileDocuments::load(input, &previous, partial, &catalog)?;
    if let Some(trace) = input.trace {
        trace(&format!(
            "markdown-inputs cached={} documents={} rechecked={}",
            docs.cache_hit,
            docs.documents.len(),
            docs.affected.len()
        ));
    }
    if docs.affected.is_empty() {
        return docs.finish(input);
    }

    // A changed document can point at any existing Markdown heading, including a document
    // whose own outgoing links do not need to be checked again.
    let mut targets = LinkTargets::default();
    let mut paths = BTreeSet::new();
    let mut names = BTreeSet::new();
    for (id, document) in &docs.documents {
        targets.anchors.insert(id.clone(), document.anchors.clone());
        if let Some(first) = &document.first {
            targets.first_members.insert(id.clone(), first.clone());
        }
        if docs.affected.contains(id) {
            paths.extend(document.paths.iter().cloned());
            names.extend(document.names.iter().cloned());
        }
    }
    code_path_targets(input, partial, &catalog, &paths, &mut targets)?;
    if let Some(trace) = input.trace {
        trace(&format!("markdown-path-targets paths={}", paths.len()));
    }
    let declarations = code_index(input, partial, &catalog, &names)?;
    if let Some(trace) = input.trace {
        trace("markdown-targets");
    }
    let view = Snapshot {
        containers: catalog,
        symbols: declarations,
        ..Snapshot::default()
    };
    let ctx = Ctx::for_indexed_import(
        &view,
        input.target_root,
        &targets,
        input.target_path_exists.as_ref(),
    );
    let prior = BTreeSet::new();
    let mut updates = BTreeMap::new();
    let mut updated_documents = BTreeSet::new();
    for doc_id in &docs.affected {
        if let Some(document) = docs.documents.get_mut(doc_id) {
            for (id, section) in &mut document.sections {
                // Full imports do not inherit old code targets for newly ambiguous names.
                let report = ctx.link_inputs(doc_id, id, &prior, &section.links, &section.spans);
                let refs = refs_with_baseline(&report, None);
                if refs == section.previous {
                    continue;
                }
                section.previous.clone_from(&refs);
                updated_documents.insert(doc_id.clone());
                if let Some(symbol) = partial.symbols.get_mut(id) {
                    symbol.refs = refs;
                    symbol.rehash();
                } else {
                    updates.insert(id.clone(), refs);
                }
            }
        }
    }
    for id in updated_documents {
        docs.note_updated(&id);
    }
    let ids: Vec<_> = updates.keys().cloned().collect();
    for group in ids.chunks(GROUP_SIZE) {
        let rows = input
            .store
            .get_symbols_in_snapshot(input.base_snapshot, &group.iter().cloned().collect())
            .map_err(|error| error.to_string())?;
        for (id, mut symbol) in rows {
            if let Some(refs) = updates.remove(&id) {
                symbol.refs = refs;
                symbol.rehash();
                partial.symbols.insert(id, symbol);
            }
        }
    }
    if !updates.is_empty() {
        return Err("Markdown section disappeared from the pinned sync baseline".to_owned());
    }
    partial.compute_id();
    if let Some(trace) = input.trace {
        trace("markdown-links");
    }
    docs.finish(input)
}

#[cfg(test)]
mod tests {
    use super::reconcile;
    use crate::MarkdownAdapter;
    use sace_engine::adapter::IndexedImport;
    use sace_engine::{LanguageAdapter, MemoryStore, StoreError};
    use sace_host::ScratchDir;
    use sace_model::{Container, ContainerId, EdgeKind, Snapshot};
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Mutex;

    struct CachedReadStore<'a> {
        inner: &'a MemoryStore,
        entries: BTreeMap<String, Vec<u8>>,
        document_ids: BTreeSet<ContainerId>,
        looked_up: Mutex<BTreeSet<String>>,
    }

    fn refuse_write(operation: &str) -> StoreError {
        StoreError::Backend(format!("fixture cannot {operation}"))
    }

    sace_engine::delegate_object_store! {
        impl ObjectStore for CachedReadStore<'_> => |this| this.inner;
        refuse_writes => refuse_write;
        fn get_container_slice(&self, snapshot_id: &str, ids: &BTreeSet<ContainerId>) -> Result<Snapshot, StoreError> {
            assert!(ids.is_disjoint(&self.document_ids), "warm Markdown reloaded old bodies");
            self.inner.get_container_slice(snapshot_id, ids)
        }
        fn visit_matching_symbol_names(&self, snapshot_id: &str, keys: &BTreeSet<String>, visit: &mut dyn FnMut(&str, &str, &str)) -> Result<(), StoreError> {
            self.looked_up.lock().unwrap().extend(keys.iter().cloned());
            self.inner.visit_matching_symbol_names(snapshot_id, keys, visit)
        }
        fn load_incremental_semantics(&self, _source: &str, _adapter: &str) -> Result<Option<BTreeMap<String, Vec<u8>>>, StoreError> {
            Ok(Some(self.entries.clone()))
        }
        fn unpin(&mut self, _pin_id: &str) {}
        fn gc_sweep(&mut self) -> usize { 0 }
    }

    fn add_code(snapshot: &mut Snapshot, file: &str, symbol: &str, name: &str) {
        let mut donor = MarkdownAdapter::import_in_memory("donor.md", "declaration\n").unwrap();
        let mut record = donor.symbols.pop_first().unwrap().1;
        let id = format!("container-{symbol}");
        let mut container = Container::new(&id, "typescript", "module", file, false);
        record.container_id = id.clone();
        record.symbol_id = symbol.to_owned();
        record.display_name = name.to_owned();
        record.language = "typescript".to_owned();
        record.rehash();
        container.members.push(symbol.to_owned());
        container.rehash();
        snapshot.symbols.insert(symbol.to_owned(), record);
        snapshot.containers.insert(id, container);
        snapshot.compute_id();
    }

    #[test]
    fn indexed_links_match_a_fresh_import_when_old_docs_gain_and_lose_targets() {
        let scratch = ScratchDir::new("indexed-markdown").unwrap();
        let root = scratch.path();
        let root_text = root.to_str().unwrap();
        let md = MarkdownAdapter::new();
        let readme = "# Guide\n\n`OnlyOne` and `Api.run`.\n\n[code](lib/file.ts#L5) and [future](later.md#target).\n\n[tracked](tracked.svg), [local](local.svg) and [root](/).\n";
        std::fs::write(root.join("README.md"), readme).unwrap();
        std::fs::write(
            root.join("code-mentions.md"),
            "# Code mentions\n\n`OnlyOne` and `AppearsLater`.\n",
        )
        .unwrap();
        std::fs::write(
            root.join("independent.md"),
            "# Independent\n\n`NeverChanged`.\n",
        )
        .unwrap();
        std::fs::write(root.join("tracked.svg"), "<svg/>").unwrap();
        let mut base = md.import_repo(root_text).unwrap();
        add_code(&mut base, "lib/old.ts", "code-only", "OnlyOne");
        add_code(&mut base, "lib/api.ts", "code-run", "Api::run");
        add_code(&mut base, "lib/file.ts", "code-file", "Other");
        md.relink(&mut base, None, Some(root));
        let before = base
            .live_symbols()
            .find(|(_, symbol)| base.containers[&symbol.container_id].path_meta == "README.md")
            .unwrap()
            .1;
        assert!(before.refs.iter().any(|edge| edge.to == "code-only"));
        assert!(
            before
                .refs
                .iter()
                .any(|edge| edge.kind == EdgeKind::Unresolved)
        );
        let (store, _) = MemoryStore::init_with_root(base.clone(), "main");

        std::fs::write(root.join("local.svg"), "<svg/>").unwrap();
        std::fs::write(root.join("later.md"), "# Target\n\nLinked to `Api.run`.\n").unwrap();
        let mut partial = md
            .import_files(root_text, &["later.md".to_owned()])
            .unwrap();
        add_code(&mut partial, "lib/new.ts", "code-duplicate", "OnlyOne");
        add_code(&mut partial, "lib/sole.ts", "code-later", "AppearsLater");
        // The indexed code scope updates no Markdown bodies outside the changed file.
        let target_path_exists: sace_engine::PinnedSourceLookup =
            std::sync::Arc::new(|path| path == "tracked.svg");
        let input = IndexedImport {
            store: &store,
            base_snapshot: &base.snapshot_id,
            baseline: &|| Err("Markdown uses its pinned graph baseline".to_owned()),
            target_root: root,
            target_path_exists: &target_path_exists,
            before_source: "base",
            target_source: "target",
            changed_paths: &BTreeSet::from(["later.md".to_owned(), "lib/new.ts".to_owned()]),
            removed_paths: &BTreeSet::new(),
            replaced_container_ids: &BTreeSet::new(),
            excluded_bridge_languages: &BTreeSet::new(),
            trace: None,
            aliases: &BTreeMap::new(),
        };
        let mut warm_partial = partial.clone();
        let semantics = reconcile(&input, &mut partial).unwrap();
        let baseline_cache = semantics
            .into_iter()
            .find(|cache| cache.source.as_deref() == Some("base"))
            .unwrap();
        let warm_store = CachedReadStore {
            inner: &store,
            entries: baseline_cache
                .entries
                .into_iter()
                .map(|(id, bytes)| (id, bytes.unwrap()))
                .collect(),
            document_ids: base
                .containers
                .values()
                .filter(|c| c.language == crate::LANGUAGE)
                .map(|c| c.container_id.clone())
                .collect(),
            looked_up: Mutex::new(BTreeSet::new()),
        };
        let warm_input = IndexedImport {
            store: &warm_store,
            ..input
        };
        reconcile(&warm_input, &mut warm_partial).unwrap();
        assert_eq!(warm_partial, partial);
        assert!(warm_store.looked_up.lock().unwrap().contains("OnlyOne"));
        assert!(
            !warm_store
                .looked_up
                .lock()
                .unwrap()
                .contains("NeverChanged")
        );

        std::fs::remove_file(root.join("local.svg")).unwrap();
        let mut fresh = md.import_repo(root_text).unwrap();
        add_code(&mut fresh, "lib/old.ts", "code-only", "OnlyOne");
        add_code(&mut fresh, "lib/api.ts", "code-run", "Api::run");
        add_code(&mut fresh, "lib/file.ts", "code-file", "Other");
        add_code(&mut fresh, "lib/new.ts", "code-duplicate", "OnlyOne");
        add_code(&mut fresh, "lib/sole.ts", "code-later", "AppearsLater");
        md.relink(&mut fresh, None, Some(root));
        let readme_id = &before.symbol_id;
        let refs = &partial.symbols[readme_id].refs;
        assert_eq!(refs, &fresh.symbols[readme_id].refs);
        assert!(refs.iter().any(|edge| edge.to == "code-run"));
        assert!(!refs.iter().any(|edge| edge.to == "code-only"));
        assert!(
            refs.iter().any(|edge| edge.to == "code-file"),
            "explicit file link stays"
        );
        let broken: Vec<_> = refs
            .iter()
            .filter(|edge| edge.kind == EdgeKind::Unresolved)
            .map(|edge| edge.to.as_str())
            .collect();
        assert_eq!(broken, ["md-broken-link:local.svg"]);
        assert!(
            !partial.containers.contains_key(&before.container_id),
            "edge-only relink is a sparse symbol write"
        );
        let mentions = base
            .containers
            .values()
            .find(|c| c.path_meta == "code-mentions.md")
            .unwrap();
        let old_mentions = &base.symbols[&mentions.members[0]];
        let new_mentions = &warm_partial.symbols[&old_mentions.symbol_id];
        assert!(old_mentions.refs.iter().any(|edge| edge.to == "code-only"));
        assert!(!new_mentions.refs.iter().any(|edge| edge.to == "code-only"));
        assert!(new_mentions.refs.iter().any(|edge| edge.to == "code-later"));
        for (id, expected) in fresh
            .live_symbols()
            .filter(|(_, symbol)| symbol.language == crate::LANGUAGE)
        {
            let found = partial
                .symbols
                .get(id)
                .or_else(|| base.symbols.get(id))
                .unwrap();
            assert_eq!(found.refs, expected.refs, "links for {id}");
        }
    }
}

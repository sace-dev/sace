//! Relink Markdown from extracted link inputs and indexed code declarations.

use crate::links::{self, CodeSpan, Link, Target};
use crate::model::{Anchors, Ctx, LANGUAGE, LinkTargets, members, refs_with_baseline};
use crate::parse::PartKind;
use sace_engine::adapter::IndexedImport;
use sace_model::{Container, ContainerId, DependencyEdge, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

const GROUP_SIZE: usize = 32;

#[derive(Default)]
struct Documents {
    sections: BTreeMap<SymbolId, Section>,
    paths: BTreeSet<String>,
    names: BTreeSet<String>,
    targets: LinkTargets,
}

struct Section {
    container_id: ContainerId,
    previous: BTreeSet<DependencyEdge>,
    links: Vec<Link>,
    spans: Vec<CodeSpan>,
}

impl Documents {
    fn collect(&mut self, snapshot: &Snapshot, container: &Container) {
        let sections = members(snapshot, &container.container_id);
        let id = &container.container_id;
        self.targets
            .anchors
            .insert(id.clone(), Anchors::build(&sections));
        if let Some(first) = sections.first() {
            self.targets
                .first_members
                .insert(id.clone(), first.symbol_id.clone());
        }
        for symbol in sections {
            if symbol.kind == PartKind::Frontmatter.as_str() {
                continue;
            }
            let (found, spans) = links::scan(&symbol.body);
            for link in &found {
                add_path(&mut self.paths, &link.target, &container.path_meta);
            }
            for span in &spans {
                let text = span.text.trim();
                if text.contains('/') && !text.contains(char::is_whitespace) {
                    self.paths
                        .insert(links::normalize(text.trim_start_matches("./")));
                    add_path(&mut self.paths, text, &container.path_meta);
                } else if let Some(segments) = links::identifier_path(text)
                    && let Some(last) = segments.last()
                    && (segments.len() > 1 || last.chars().count() >= 3)
                {
                    self.names.insert(last.clone());
                    if segments.len() > 1 {
                        self.names.insert(segments.join("::"));
                        self.names.insert(segments.join("."));
                    }
                }
            }
            self.sections.insert(
                symbol.symbol_id.clone(),
                Section {
                    container_id: id.clone(),
                    previous: symbol.refs.clone(),
                    links: found,
                    spans,
                },
            );
        }
    }
}

fn add_path(paths: &mut BTreeSet<String>, target: &str, from: &str) {
    if let Target::Path { path, .. } = links::classify(target, from) {
        paths.insert(path);
    }
}

fn candidate_name(keys: &BTreeSet<String>, name: &str) -> bool {
    keys.contains(name)
        || ["::", "."].iter().any(|separator| {
            name.rsplit_once(separator)
                .is_some_and(|(_, last)| keys.contains(last))
        })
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
        .visit_live_symbol_names(input.base_snapshot, &mut |id, name, container| {
            if !input.replaced_container_ids.contains(container)
                && !partial.symbols.contains_key(id)
                && catalog
                    .get(container)
                    .is_some_and(|owner| owner.language != LANGUAGE)
                && candidate_name(names, name)
            {
                candidates.insert(id.to_owned());
            }
        })
        .map_err(|error| error.to_string())?;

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

fn document_inputs(
    input: &IndexedImport<'_>,
    partial: &Snapshot,
    containers: &BTreeMap<ContainerId, Container>,
) -> Result<Documents, String> {
    let mut docs = Documents::default();
    let retained: Vec<_> = containers
        .values()
        .filter_map(|container| {
            (container.language == LANGUAGE
                && !partial.containers.contains_key(&container.container_id))
            .then_some(&container.container_id)
        })
        .collect();
    for group in retained.chunks(GROUP_SIZE) {
        let rows = input
            .store
            .get_container_slice(
                input.base_snapshot,
                &group.iter().map(|id| (*id).clone()).collect(),
            )
            .map_err(|error| error.to_string())?;
        for container in rows.containers.values() {
            docs.collect(&rows, container);
        }
    }
    for container in partial
        .containers
        .values()
        .filter(|c| c.language == LANGUAGE)
    {
        docs.collect(partial, container);
    }
    Ok(docs)
}

fn code_path_targets(
    input: &IndexedImport<'_>,
    partial: &Snapshot,
    catalog: &BTreeMap<ContainerId, Container>,
    docs: &mut Documents,
) -> Result<(), String> {
    // As in Ctx, the last container ID wins if more than one container owns a path.
    let by_path: BTreeMap<_, _> = catalog
        .values()
        .map(|c| (c.path_meta.as_str(), c))
        .collect();
    let requested: BTreeSet<_> = docs
        .paths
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
                docs.targets
                    .first_members
                    .insert(id.clone(), first.symbol_id.clone());
            }
        }
    }
    Ok(())
}

pub(crate) fn reconcile(input: &IndexedImport<'_>, partial: &mut Snapshot) -> Result<(), String> {
    let mut catalog: BTreeMap<_, _> = input
        .store
        .list_containers_in_snapshot(input.base_snapshot, "")
        .map_err(|error| error.to_string())?
        .into_iter()
        .filter(|container| {
            !input
                .replaced_container_ids
                .contains(&container.container_id)
                && !input.removed_paths.contains(&container.path_meta)
        })
        .map(|container| (container.container_id.clone(), container))
        .collect();
    catalog.extend(partial.containers.clone());
    let mut docs = document_inputs(input, partial, &catalog)?;
    if let Some(trace) = input.trace {
        trace("markdown-inputs");
    }
    if docs.sections.is_empty() {
        return Ok(());
    }
    code_path_targets(input, partial, &catalog, &mut docs)?;
    let declarations = code_index(input, partial, &catalog, &docs.names)?;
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
        &docs.targets,
        input.target_path_exists.as_ref(),
    );
    let prior = BTreeSet::new();
    let mut updates = BTreeMap::new();
    for (id, section) in &docs.sections {
        // A full import starts with a Markdown-only graph, so an ambiguous code name
        // cannot inherit a prior code target from an earlier revision.
        let report = ctx.link_inputs(
            &section.container_id,
            id,
            &prior,
            &section.links,
            &section.spans,
        );
        let refs = refs_with_baseline(&report, None);
        if refs == section.previous {
            continue;
        }
        if let Some(symbol) = partial.symbols.get_mut(id) {
            symbol.refs = refs;
            symbol.rehash();
        } else {
            updates.insert(id.clone(), refs);
        }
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
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::reconcile;
    use crate::MarkdownAdapter;
    use sace_engine::adapter::IndexedImport;
    use sace_engine::{LanguageAdapter, MemoryStore};
    use sace_host::ScratchDir;
    use sace_model::{Container, EdgeKind, Snapshot};
    use std::collections::{BTreeMap, BTreeSet};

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
        std::fs::write(root.join("tracked.svg"), "<svg/>").unwrap();
        let mut base = md.import_repo(root_text).unwrap();
        add_code(&mut base, "lib/old.ts", "code-only", "OnlyOne");
        add_code(&mut base, "lib/api.ts", "code-run", "Api::run");
        add_code(&mut base, "lib/file.ts", "code-file", "Other");
        md.relink(&mut base, None, Some(root));
        let before = base
            .live_symbols()
            .find(|(_, symbol)| symbol.language == crate::LANGUAGE)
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
        add_code(&mut partial, "lib/sole.ts", "code-later", "Later");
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
        reconcile(&input, &mut partial).unwrap();

        std::fs::remove_file(root.join("local.svg")).unwrap();
        let mut fresh = md.import_repo(root_text).unwrap();
        add_code(&mut fresh, "lib/old.ts", "code-only", "OnlyOne");
        add_code(&mut fresh, "lib/api.ts", "code-run", "Api::run");
        add_code(&mut fresh, "lib/file.ts", "code-file", "Other");
        add_code(&mut fresh, "lib/new.ts", "code-duplicate", "OnlyOne");
        add_code(&mut fresh, "lib/sole.ts", "code-later", "Later");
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

//! Per-document link inputs and their reverse lookup keys for incremental import.

use crate::links::{self, CodeSpan, Link, Target};
use crate::model::{Anchors, LANGUAGE, members};
use crate::parse::PartKind;
use sace_engine::adapter::{
    IncrementalSemanticsPublication, IndexedImport, IndexedImportSemantics,
};
use sace_engine::store::symbol_name_keys;
use sace_model::{Container, ContainerId, DependencyEdge, Snapshot, SymbolId};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const CACHE_KEY: &str = "markdown-document-links/1";

#[derive(Deserialize, Serialize)]
pub(super) struct Document {
    path: String,
    pub(super) anchors: Anchors,
    pub(super) first: Option<SymbolId>,
    pub(super) sections: BTreeMap<SymbolId, Section>,
    pub(super) paths: BTreeSet<String>,
    pub(super) names: BTreeSet<String>,
    qualifiers: BTreeSet<String>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Section {
    pub(super) previous: BTreeSet<DependencyEdge>,
    pub(super) links: Vec<Link>,
    pub(super) spans: Vec<CodeSpan>,
}

impl Document {
    fn collect(snapshot: &Snapshot, container: &Container) -> Self {
        let members = members(snapshot, &container.container_id);
        let mut document = Self {
            path: container.path_meta.clone(),
            anchors: Anchors::build(&members),
            first: members.first().map(|symbol| symbol.symbol_id.clone()),
            sections: BTreeMap::new(),
            paths: BTreeSet::new(),
            names: BTreeSet::new(),
            qualifiers: BTreeSet::new(),
        };
        for symbol in members {
            if symbol.kind == PartKind::Frontmatter.as_str() {
                continue;
            }
            let (links, spans) = links::scan(&symbol.body);
            for link in &links {
                document.add_path(&link.target);
            }
            for span in &spans {
                document.add_span(&span.text);
            }
            document.sections.insert(
                symbol.symbol_id.clone(),
                Section {
                    previous: symbol.refs.clone(),
                    links,
                    spans,
                },
            );
        }
        document
    }

    fn add_path(&mut self, target: &str) {
        if let Target::Path { path, .. } = links::classify(target, &self.path) {
            self.paths.insert(path);
        }
    }

    fn add_span(&mut self, text: &str) {
        let text = text.trim();
        if text.contains('/') && !text.contains(char::is_whitespace) {
            self.paths
                .insert(links::normalize(text.trim_start_matches("./")));
            self.add_path(text);
        } else if let Some(segments) = links::identifier_path(text)
            && let Some(last) = segments.last()
            && (segments.len() > 1 || last.chars().count() >= 3)
        {
            self.names.insert(last.clone());
            if segments.len() > 1 {
                self.names.insert(segments.join("::"));
                self.names.insert(segments.join("."));
                self.qualifiers.insert(segments[segments.len() - 2].clone());
            }
        }
    }
}

type Documents = BTreeMap<ContainerId, Document>;

pub(super) struct ReconcileDocuments {
    pub(super) documents: Documents,
    pub(super) affected: BTreeSet<ContainerId>,
    pub(super) cache_hit: bool,
    changed: BTreeSet<ContainerId>,
    removed: BTreeSet<ContainerId>,
    semantics: Vec<IndexedImportSemantics>,
}

impl ReconcileDocuments {
    pub(super) fn load(
        input: &IndexedImport<'_>,
        previous: &BTreeMap<ContainerId, Container>,
        partial: &Snapshot,
        catalog: &BTreeMap<ContainerId, Container>,
    ) -> Result<Self, String> {
        let cached = read_cached(input).filter(|documents| matches_catalog(documents, previous));
        let warm = cached.is_some();
        let mut documents = match cached {
            Some(documents) => documents,
            None => from_snapshot(input, previous)?,
        };
        let mut semantics = Vec::new();
        if !warm && input.before_source != input.target_source {
            semantics.push(publication(
                Some(input.before_source.to_owned()),
                None,
                serialize_entries(&documents, documents.keys())?,
            ));
        }
        let removed: BTreeSet<_> = documents
            .keys()
            .filter(|id| !catalog.contains_key(*id))
            .cloned()
            .collect();
        for id in &removed {
            documents.remove(id);
        }

        let mut changed = BTreeSet::new();
        for container in partial
            .containers
            .values()
            .filter(|c| c.language == LANGUAGE)
        {
            changed.insert(container.container_id.clone());
            documents.insert(
                container.container_id.clone(),
                Document::collect(partial, container),
            );
        }
        let affected = if warm {
            select_affected(input, previous, partial, catalog, &documents, &changed)?
        } else {
            documents.keys().cloned().collect()
        };
        Ok(Self {
            documents,
            affected,
            cache_hit: warm,
            changed,
            removed,
            semantics,
        })
    }

    pub(super) fn note_updated(&mut self, id: &str) {
        self.changed.insert(id.to_owned());
    }

    pub(super) fn finish(
        mut self,
        input: &IndexedImport<'_>,
    ) -> Result<Vec<IndexedImportSemantics>, String> {
        let root = input.before_source == input.target_source;
        let mut entries = if root {
            serialize_entries(&self.documents, self.documents.keys())?
        } else {
            serialize_entries(&self.documents, self.changed.iter())?
        };
        entries.extend(self.removed.into_iter().map(|id| (id, None)));
        self.semantics.push(publication(
            None,
            (!root).then(|| input.before_source.to_owned()),
            entries,
        ));
        Ok(self.semantics)
    }
}

fn publication(
    source: Option<String>,
    parent_source: Option<String>,
    entries: BTreeMap<String, Option<Vec<u8>>>,
) -> IndexedImportSemantics {
    let publication = if parent_source.is_some() {
        IncrementalSemanticsPublication::KeepExisting
    } else {
        IncrementalSemanticsPublication::RequireIdentical
    };
    IndexedImportSemantics {
        source,
        adapter: CACHE_KEY.to_owned(),
        parent_source,
        entries,
        publication,
    }
}

fn serialize_entries<'a>(
    documents: &'a Documents,
    ids: impl Iterator<Item = &'a ContainerId>,
) -> Result<BTreeMap<String, Option<Vec<u8>>>, String> {
    ids.map(|id| {
        serde_json::to_vec(&documents[id])
            .map(|bytes| (id.clone(), Some(bytes)))
            .map_err(|error| error.to_string())
    })
    .collect()
}

fn read_cached(input: &IndexedImport<'_>) -> Option<Documents> {
    input
        .store
        .load_incremental_semantics(input.before_source, CACHE_KEY)
        .ok()??
        .into_iter()
        .map(|(id, bytes)| serde_json::from_slice(&bytes).ok().map(|doc| (id, doc)))
        .collect()
}

fn matches_catalog(documents: &Documents, previous: &BTreeMap<ContainerId, Container>) -> bool {
    let mut markdown = previous
        .iter()
        .filter(|(_, container)| container.language == LANGUAGE);
    documents.iter().all(|(id, document)| {
        markdown
            .by_ref()
            .next()
            .is_some_and(|(key, container)| id == key && document.path == container.path_meta)
    }) && markdown.next().is_none()
}

fn from_snapshot(
    input: &IndexedImport<'_>,
    previous: &BTreeMap<ContainerId, Container>,
) -> Result<Documents, String> {
    let ids: Vec<_> = previous
        .values()
        .filter(|container| container.language == LANGUAGE)
        .map(|container| &container.container_id)
        .collect();
    let mut documents = BTreeMap::new();
    for group in ids.chunks(super::GROUP_SIZE) {
        let rows = input
            .store
            .get_container_slice(
                input.base_snapshot,
                &group.iter().map(|id| (*id).clone()).collect(),
            )
            .map_err(|error| error.to_string())?;
        for container in rows.containers.values() {
            documents.insert(
                container.container_id.clone(),
                Document::collect(&rows, container),
            );
        }
    }
    Ok(documents)
}

fn select_affected(
    input: &IndexedImport<'_>,
    previous: &BTreeMap<ContainerId, Container>,
    partial: &Snapshot,
    catalog: &BTreeMap<ContainerId, Container>,
    documents: &Documents,
    changed: &BTreeSet<ContainerId>,
) -> Result<BTreeSet<ContainerId>, String> {
    let mut changed_names = BTreeSet::new();
    let replaced_code = input
        .replaced_container_ids
        .iter()
        .filter(|id| previous.get(*id).is_some_and(|c| c.language != LANGUAGE))
        .cloned()
        .collect();
    input
        .store
        .visit_container_symbol_names(input.base_snapshot, &replaced_code, &mut |_, name, _| {
            changed_names.extend(symbol_name_keys(name).map(str::to_owned));
        })
        .map_err(|error| error.to_string())?;
    for symbol in partial
        .symbols
        .values()
        .filter(|symbol| symbol.language != LANGUAGE)
    {
        changed_names.extend(symbol_name_keys(&symbol.display_name).map(str::to_owned));
    }

    let mut changed_paths = BTreeSet::new();
    for path in input
        .changed_paths
        .iter()
        .chain(input.removed_paths)
        .map(String::as_str)
        .chain(input.replaced_container_ids.iter().filter_map(|id| {
            previous
                .get(id)
                .map(|container| container.path_meta.as_str())
        }))
        .chain(
            partial
                .containers
                .values()
                .map(|container| container.path_meta.as_str()),
        )
    {
        changed_paths.insert(path);
        // Adding/removing a child can affect links to the directory itself.
        changed_paths.extend(path.match_indices('/').map(|(offset, _)| &path[..offset]));
    }
    let catalogue_paths: BTreeSet<_> = catalog
        .values()
        .map(|container| container.path_meta.as_str())
        .collect();
    let mut paths = BTreeMap::<&str, BTreeSet<&str>>::new();
    let mut names = BTreeMap::<&str, BTreeSet<&str>>::new();
    for (id, document) in documents {
        for path in &document.paths {
            paths.entry(path).or_default().insert(id);
        }
        for name in document.names.iter().chain(&document.qualifiers) {
            names.entry(name).or_default().insert(id);
        }
    }
    // The lookup keys include unresolved and ambiguous links. Off-graph paths may follow
    // tracked aliases; a raw source change outside the visible path can then affect them.
    let mut affected = changed.clone();
    for (path, users) in paths {
        if changed_paths.contains(path) || !catalogue_paths.contains(path) {
            affected.extend(users.into_iter().map(str::to_owned));
        }
    }
    for (name, users) in names {
        if changed_names.contains(name) {
            affected.extend(users.into_iter().map(str::to_owned));
        }
    }
    Ok(affected)
}

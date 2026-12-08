//! Selectively replay callers when the pinned resolver inputs still certify the previous hierarchy.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use sace_engine::IndexedImport;
use sace_model::{EdgeKind, Snapshot, SymbolId};

use super::super::files::{GraphFiles, ResolutionInputs};
use super::super::semantic::{Module, Usage};
use super::{Cached, CachedModule, Member, ResolverState, TypeHierarchy};

impl CachedModule {
    fn same_resolution_surface(&self, other: &Self) -> bool {
        self.members == other.members
            && self.syntax.exports == other.syntax.exports
            && self.syntax.stars == other.syntax.stars
    }

    fn same_hierarchy_surface(&self, other: &Self) -> bool {
        self.syntax.relations == other.syntax.relations
            && heritage(&self.syntax).eq(heritage(&other.syntax))
            && (self.hierarchy_independent() && other.hierarchy_independent()
                || self.members == other.members)
    }

    fn hierarchy_independent(&self) -> bool {
        self.syntax.relations.classes.is_empty()
            && self.syntax.relations.interfaces.is_empty()
            && self.syntax.relations.aliases.is_empty()
            && self
                .members
                .iter()
                .all(|member| !matches!(member.kind.as_str(), "class" | "interface" | "type"))
            && heritage(&self.syntax).next().is_none()
    }
}

pub(super) struct RelinkScope {
    pub(super) files: BTreeSet<String>,
    pub(super) hierarchy_change: Option<HierarchyChange>,
}

/// Source declarations that can affect dispatch even if the resolved hierarchy is unchanged.
pub(super) struct HierarchyChange {
    members: BTreeSet<SymbolId>,
    previous_paths: BTreeMap<SymbolId, String>,
}

impl HierarchyChange {
    fn new(previous: &Cached, updated: &Cached, removed: &BTreeSet<String>) -> Self {
        fn members(module: Option<&CachedModule>) -> BTreeMap<&SymbolId, &Member> {
            module
                .into_iter()
                .flat_map(|module| module.members.iter().map(|member| (&member.id, member)))
                .collect()
        }

        let mut change = Self {
            members: BTreeSet::new(),
            previous_paths: BTreeMap::new(),
        };
        for path in updated.keys().chain(removed) {
            let before = members(previous.get(path));
            let after = members(updated.get(path));
            for (id, member) in &before {
                change.previous_paths.insert((*id).clone(), path.clone());
                if after.get(id) != Some(member) {
                    change.note_member(member);
                }
            }
            for (id, member) in &after {
                if before.get(id) != Some(member) {
                    change.note_member(member);
                }
            }
        }
        change
    }

    fn note_member(&mut self, member: &Member) {
        self.members.insert(member.id.clone());
        self.members.extend(member.parent.iter().cloned());
    }

    /// Every member lookup starts from a local or imported declaration. Include both sides of
    /// the old and new type relationships, then follow the reverse import and re-export routes.
    pub(super) fn expand(
        &self,
        before: &TypeHierarchy,
        after: &TypeHierarchy,
        shape: &Snapshot,
        facts: &Cached,
        files: &mut BTreeSet<String>,
    ) -> Option<()> {
        for id in after.affected_types(before, self.members.clone()) {
            let current = shape
                .symbols
                .get(&id)
                .and_then(|symbol| shape.containers.get(&symbol.container_id));
            let previous = self.previous_paths.get(&id);
            if let Some(current) = current {
                files.insert(current.path_meta.clone());
            }
            if let Some(previous) = previous {
                files.insert(previous.clone());
            }
            if current.is_none() && previous.is_none() {
                // An unrepresented type cannot certify a bounded dispatch scope.
                return None;
            }
        }
        include_importers(facts, files);
        Some(())
    }
}

fn heritage(module: &Module) -> impl Iterator<Item = (&SymbolId, &Usage)> {
    module.uses.iter().flat_map(|(owner, uses)| {
        uses.iter()
            .filter(|usage| usage.kind == EdgeKind::Extends)
            .map(move |usage| (owner, usage))
    })
}

fn directories<'a>(paths: impl Iterator<Item = &'a str>) -> BTreeSet<&'a str> {
    let mut done = BTreeSet::new();
    for path in paths {
        let mut path = path;
        while let Some((parent, _)) = path.rsplit_once('/') {
            if !done.insert(parent) {
                break;
            }
            path = parent;
        }
    }
    done
}

fn resolution_paths_changed(
    input: &IndexedImport<'_>,
    observed: Option<&ResolutionInputs>,
    previous: &Cached,
    added: &BTreeSet<&str>,
    removed: &BTreeSet<String>,
) -> bool {
    let changed_disk_inputs = input
        .changed_paths
        .iter()
        .chain(input.removed_paths)
        .any(|path| {
            let relative = Path::new(path);
            GraphFiles::is_disk_resolution_input(relative)
                && (relative
                    .components()
                    .any(|part| part.as_os_str() == "node_modules")
                    || observed.is_none_or(|observed| {
                        observed.reads.contains(path) || observed.probes.contains(path)
                    }))
        });
    if changed_disk_inputs || added.is_empty() && removed.is_empty() {
        return changed_disk_inputs;
    }
    let Some(observed) = observed else {
        return true;
    };
    let mut path_changes = added
        .iter()
        .copied()
        .chain(removed.iter().map(String::as_str));
    if path_changes.any(|path| observed.probes.contains(path) || observed.reads.contains(path)) {
        return true;
    }
    let before = directories(previous.keys().map(String::as_str));
    let after = directories(
        previous
            .keys()
            .filter(|path| !removed.contains(*path))
            .map(String::as_str)
            .chain(added.iter().copied()),
    );
    before
        .symmetric_difference(&after)
        .any(|path| observed.probes.contains(*path))
}

pub(super) fn relink_scope(
    input: &IndexedImport<'_>,
    state: &ResolverState,
    aliases_hash: &str,
    previous: &Cached,
    updated: &Cached,
    removed: &BTreeSet<String>,
) -> Option<RelinkScope> {
    let replay_all = |reason| {
        if let Some(trace) = input.trace {
            trace(reason);
        }
        None
    };
    if state.aliases_hash != aliases_hash {
        return replay_all("TypeScript compact replay uses all modules after symlink changes");
    }
    let added = updated
        .keys()
        .filter(|path| !previous.contains_key(*path))
        .map(String::as_str)
        .collect();
    if resolution_paths_changed(input, state.inputs.as_ref(), previous, &added, removed) {
        return replay_all(
            "TypeScript compact replay uses all modules after resolver path changes",
        );
    }
    let mut impacted = BTreeSet::new();
    let mut rebuild_hierarchy = false;
    for (path, current) in updated {
        if let Some(old) = previous.get(path) {
            let hierarchy_changed = !old.same_hierarchy_surface(current);
            rebuild_hierarchy |= hierarchy_changed;
            if !hierarchy_changed && old.same_resolution_surface(current) {
                continue;
            }
        } else if !current.hierarchy_independent() {
            rebuild_hierarchy = true;
        }
        impacted.insert(path.clone());
    }
    for path in removed {
        rebuild_hierarchy |= !previous.get(path)?.hierarchy_independent();
        impacted.insert(path.clone());
    }
    if !impacted.is_empty() {
        let hierarchy_inputs = state.hierarchy_inputs.as_ref()?;
        rebuild_hierarchy |= !impacted.is_disjoint(hierarchy_inputs);
        if rebuild_hierarchy && state.inputs.is_none() {
            return replay_all(
                "TypeScript compact replay uses all modules without complete resolver observations",
            );
        }
        include_importers(previous, &mut impacted);
    }
    impacted.extend(updated.keys().cloned());
    Some(RelinkScope {
        files: impacted,
        hierarchy_change: rebuild_hierarchy
            .then(|| HierarchyChange::new(previous, updated, removed)),
    })
}

fn include_importers(facts: &Cached, affected: &mut BTreeSet<String>) {
    let mut importers = BTreeMap::<&str, Vec<&str>>::new();
    for (path, module) in facts {
        for provider in &module.imports {
            importers.entry(provider.as_str()).or_default().push(path);
        }
    }
    let mut queue: VecDeque<_> = affected.iter().cloned().collect();
    while let Some(provider) = queue.pop_front() {
        for &importer in importers.get(provider.as_str()).into_iter().flatten() {
            if affected.insert(importer.to_owned()) {
                queue.push_back(importer.to_owned());
            }
        }
    }
}

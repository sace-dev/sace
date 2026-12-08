//! Re-linking of unchanged importers after a Git sync retires symbols.
//!
//! A sync re-imports only the files Git changed. When upstream moves or deletes a declaration,
//! its old `SymbolId` is tombstoned, but an untouched importer still stores a resolved edge to
//! it, which the next `export_pr` / merge rejects as a cross-branch dangling ref. The importers'
//! containers are therefore linked together with the re-imported ones, and only the stale
//! symbols' edges are rewritten.

use crate::GitBridgeError;
use sace_engine::LanguageAdapter;
use sace_engine::slice::{container_meta_eq, same_record};
use sace_model::{
    Container, ContainerId, DependencyEdge, EdgeKind, Snapshot, SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Live symbols outside the replaced containers whose resolved edges target a symbol this sync
/// retires, or one that is already a tombstone (left behind by an earlier sync).
#[derive(Debug, Default)]
pub(super) struct Importers {
    stale: BTreeSet<SymbolId>,
    containers: BTreeSet<ContainerId>,
}

impl Importers {
    /// One borrowed pass over the already loaded `head`: no store queries and no clones.
    pub(super) fn find(
        head: &Snapshot,
        replaced: &BTreeSet<ContainerId>,
        retired: &BTreeSet<SymbolId>,
    ) -> Self {
        // @sace-calls is_dead_target
        let mut found = Self::default();
        for (id, symbol) in head.live_symbols() {
            if !replaced.contains(&symbol.container_id)
                && symbol
                    .refs
                    .iter()
                    .any(|edge| edge.kind.is_resolved() && is_dead_target(head, retired, &edge.to))
            {
                found.stale.insert(id.clone());
                found.containers.insert(symbol.container_id.clone());
            }
        }
        found
    }

    pub(super) fn is_empty(&self) -> bool {
        self.stale.is_empty()
    }

    /// A restored target may never have had an edge in this graph. Recheck all surviving
    /// members so the adapter can resolve references against the newly visible source.
    pub(super) fn include_all_live(&mut self, head: &Snapshot, replaced: &BTreeSet<ContainerId>) {
        for container in head
            .containers
            .values()
            .filter(|container| !replaced.contains(&container.container_id))
        {
            self.include_container(container);
        }
    }

    /// Side-effect imports can depend on a removed file without a symbol-to-symbol reference.
    pub(super) fn include_dep_order_users(
        &mut self,
        head: &Snapshot,
        removed: &BTreeSet<ContainerId>,
    ) {
        for container in head.containers.values().filter(|container| {
            !removed.contains(&container.container_id)
                && container
                    .dep_order
                    .iter()
                    .any(|dep| removed.contains(&dep.container_id))
        }) {
            self.include_container(container);
        }
    }

    fn include_container(&mut self, container: &Container) {
        self.stale.extend(container.members.iter().cloned());
        self.containers.insert(container.container_id.clone());
    }

    /// Preserve linker changes to borrowed containers, and remove stale dependency order entries
    /// even when an adapter left the imported metadata alone.
    pub(super) fn linked_containers(
        &self,
        head: &Snapshot,
        partial: &Snapshot,
    ) -> BTreeMap<ContainerId, Container> {
        self.containers
            .iter()
            .filter_map(|id| {
                let before = head.containers.get(id)?;
                let linked = partial.containers.get(id)?;
                (!container_meta_eq(before, linked)).then(|| (id.clone(), linked.clone()))
            })
            .collect()
    }

    /// Lend the importers' containers to `partial`, so the adapter links them exactly as it
    /// links re-imported files.
    pub(super) fn lend(&self, head: &Snapshot, partial: &mut Snapshot) {
        for id in &self.containers {
            let Some(container) = head.containers.get(id) else {
                continue;
            };
            for member in &container.members {
                if let Some(symbol) = head.symbols.get(member).filter(|symbol| symbol.alive) {
                    partial.symbols.insert(member.clone(), symbol.clone());
                }
            }
            partial.containers.insert(id.clone(), container.clone());
        }
    }

    /// Take the lent containers back out of `partial` and return the stale symbols with their
    /// re-resolved edges. An edge the adapter could not re-resolve (or does not link at all)
    /// becomes `Unresolved`, never a dangling id.
    pub(super) fn reclaim(
        self,
        head: &Snapshot,
        partial: &mut Snapshot,
        retired: &BTreeSet<SymbolId>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        // @sace-calls is_dead_target
        let mut relinked = BTreeMap::new();
        for id in self.stale {
            let Some(before) = head.symbols.get(&id) else {
                continue;
            };
            let mut after = before.clone();
            if let Some(linked) = partial.symbols.get(&id) {
                after.refs.clone_from(&linked.refs);
                after.contract.clone_from(&linked.contract);
            }
            after.refs = std::mem::take(&mut after.refs)
                .into_iter()
                .map(|edge| {
                    let revived = partial.symbols.get(&edge.to).is_some_and(|sv| sv.alive);
                    if revived
                        || !edge.kind.is_resolved()
                        || !is_dead_target(head, retired, &edge.to)
                    {
                        return edge;
                    }
                    let name = head.symbols.get(&edge.to).map(|sv| sv.display_name.clone());
                    DependencyEdge {
                        to: name.unwrap_or(edge.to),
                        kind: EdgeKind::Unresolved,
                    }
                })
                .collect();
            after.rehash();
            if !same_record(before, &after) {
                relinked.insert(id, after);
            }
        }
        partial
            .containers
            .retain(|id, _| !self.containers.contains(id));
        partial
            .symbols
            .retain(|_, symbol| !self.containers.contains(&symbol.container_id));
        relinked
    }
}

fn is_dead_target(head: &Snapshot, retired: &BTreeSet<SymbolId>, id: &SymbolId) -> bool {
    retired.contains(id) || head.symbols.get(id).is_some_and(|symbol| !symbol.alive)
}

/// Link `partial` against `head` without the Git-deleted files, so moves resolve to their new
/// home. The hidden records are moved aside and put back instead of cloning the whole snapshot.
pub(super) fn link_without_deleted(
    adapter: &dyn LanguageAdapter,
    head: &mut Snapshot,
    deleted: &[String],
    partial: &mut Snapshot,
    import_root: &Path,
) -> Result<(), GitBridgeError> {
    let mut containers = Vec::new();
    let mut symbols = Vec::new();
    if !deleted.is_empty() {
        let deleted: BTreeSet<&str> = deleted.iter().map(String::as_str).collect();
        let hidden: Vec<ContainerId> = head
            .containers
            .iter()
            .filter(|(_, container)| deleted.contains(container.path_meta.as_str()))
            .map(|(id, _)| id.clone())
            .collect();
        containers.extend(
            hidden
                .iter()
                .filter_map(|id| head.containers.remove_entry(id)),
        );
        let orphaned: Vec<SymbolId> = head
            .symbols
            .iter()
            .filter(|(_, symbol)| !head.containers.contains_key(&symbol.container_id))
            .map(|(id, _)| id.clone())
            .collect();
        symbols.extend(
            orphaned
                .iter()
                .filter_map(|id| head.symbols.remove_entry(id)),
        );
    }
    let linked = adapter.link_partial_import_at(head, partial, Some(import_root));
    head.containers.extend(containers);
    head.symbols.extend(symbols);
    linked.map_err(GitBridgeError::Adapter)
}

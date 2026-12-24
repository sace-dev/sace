//! Writes held in memory over a read-only view of another store, for dry runs.
//!
//! A [`ScratchStore`] borrows its base SHARED, and every [`ObjectStore`] write takes `&mut self`,
//! so nothing it does can change the base: no ref, cursor, snapshot, commit or receipt
//! (`models/pr_dry_run.qnt`, `proofs/SACE/PrDryRun.lean`).

use super::{GitSyncLanding, MemoryStore, ObjectStore, StoreError};
use sace_model::{Commit, CommitId, RefName};
use std::collections::{BTreeMap, BTreeSet};

/// The objects one dry run created. Keep it across the phases of the run.
#[derive(Debug, Default)]
pub struct Scratch {
    /// Snapshots and Git metadata only; commits and refs are kept beside it because they
    /// continue the base store's history.
    objects: MemoryStore,
    commits: BTreeMap<CommitId, Commit>,
    refs: BTreeMap<RefName, CommitId>,
}

/// `base` as it reads, with all writes going to a [`Scratch`].
pub struct ScratchStore<'a> {
    base: &'a dyn ObjectStore,
    scratch: &'a mut Scratch,
}

impl std::fmt::Debug for ScratchStore<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScratchStore")
            .field("scratch", &self.scratch)
            .finish_non_exhaustive()
    }
}

impl<'a> ScratchStore<'a> {
    #[must_use]
    pub fn new(base: &'a dyn ObjectStore, scratch: &'a mut Scratch) -> Self {
        Self { base, scratch }
    }

    /// The store that holds `snapshot_id`.
    fn holding(&self, snapshot_id: &str) -> &dyn ObjectStore {
        if self.scratch.objects.has_snapshot(snapshot_id) {
            &self.scratch.objects
        } else {
            self.base
        }
    }

    /// Whether either snapshot is scratch's, where the base store cannot diff them.
    fn either_is_scratch(&self, one: &str, other: &str) -> bool {
        self.scratch.objects.has_snapshot(one) || self.scratch.objects.has_snapshot(other)
    }

    fn commit_in_view(&self, id: &str) -> Result<Commit, StoreError> {
        match self.scratch.commits.get(id) {
            Some(commit) => Ok(commit.clone()),
            None => self.base.get_commit(id),
        }
    }

    fn ref_in_view(&self, name: &str) -> Result<CommitId, StoreError> {
        match self.scratch.refs.get(name) {
            Some(commit) => Ok(commit.clone()),
            None => self.base.get_ref(name),
        }
    }

    fn refs_in_view(&self) -> BTreeMap<RefName, CommitId> {
        let mut refs = self.base.list_refs();
        refs.extend(self.scratch.refs.clone());
        refs
    }

    /// History continues from scratch commits into the base store's.
    fn ancestors_in_view(&self, commit_id: &str) -> Result<BTreeSet<CommitId>, StoreError> {
        let mut pending = vec![commit_id.to_owned()];
        let mut seen = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if let Some(commit) = self.scratch.commits.get(&id) {
                pending.extend(
                    commit
                        .parents
                        .iter()
                        .filter(|p| !seen.contains(*p))
                        .cloned(),
                );
                seen.insert(id);
            } else if !seen.contains(&id) {
                seen.extend(self.base.ancestors(&id)?);
            }
        }
        Ok(seen)
    }

    fn prefix_in_view(&self, prefix: &str, limit: usize) -> Result<Vec<CommitId>, StoreError> {
        let mut ids: BTreeSet<CommitId> = self
            .base
            .commits_with_prefix(prefix, limit)?
            .into_iter()
            .collect();
        let landed = self.scratch.commits.keys();
        ids.extend(landed.filter(|id| id.starts_with(prefix)).cloned());
        Ok(ids.into_iter().take(limit).collect())
    }

    fn shas_in_view(&self, commit_id: &str) -> Result<Vec<String>, StoreError> {
        let mut shas = self.base.git_shas_for_commit(commit_id)?;
        shas.extend(self.scratch.objects.git_shas_for_commit(commit_id)?);
        shas.sort();
        shas.dedup();
        Ok(shas)
    }

    fn keep_commit(&mut self, commit: Commit) -> CommitId {
        let id = commit.commit_id.clone();
        self.scratch.commits.entry(id.clone()).or_insert(commit);
        id
    }

    /// `cas_ref` against the view, landing in scratch.
    fn swap_ref(
        &mut self,
        name: &str,
        expected: Option<&str>,
        new_commit: CommitId,
    ) -> Result<(), StoreError> {
        let current = match self.ref_in_view(name) {
            Ok(commit) => Some(commit),
            Err(StoreError::RefNotFound(_)) => None,
            Err(error) => return Err(error),
        };
        if current.as_deref() != expected {
            return Err(StoreError::CasFailed {
                ref_name: name.to_owned(),
                expected: expected.map(str::to_owned),
                actual: current,
            });
        }
        self.scratch.refs.insert(name.to_owned(), new_commit);
        Ok(())
    }

    /// `supports_delta_commit` is false, so the commit and snapshot are already in scratch.
    fn land_git_sync(
        &mut self,
        landing: GitSyncLanding<'_>,
        git_sha: &str,
        checkout_prefix: Option<&str>,
    ) -> Result<CommitId, StoreError> {
        let GitSyncLanding::Ref {
            ref_name,
            expected,
            commit_id,
        } = landing
        else {
            return Err(refused("commit_delta_full"));
        };
        let sha = crate::store::normalized_git_sha(git_sha)?;
        let binding = if let Some(prefix) = checkout_prefix {
            super::needs_checkout_binding(self, commit_id, &sha, prefix)?.then_some(prefix)
        } else {
            None
        };
        self.swap_ref(ref_name, expected, commit_id.to_owned())?;
        self.record_git_sha(&sha, commit_id)?;
        self.record_git_ref_cursor(ref_name, &sha, commit_id)?;
        if let Some(prefix) = binding {
            self.record_git_checkout_provenance(commit_id, &sha, prefix)?;
        }
        Ok(commit_id.to_owned())
    }
}

fn refused(method: &str) -> StoreError {
    // The delegating impl below calls these; the call graph does not see inside a macro.
    // @sace-calls refused
    // @sace-calls holding
    // @sace-calls either_is_scratch
    // @sace-calls commit_in_view
    // @sace-calls ref_in_view
    // @sace-calls refs_in_view
    // @sace-calls ancestors_in_view
    // @sace-calls shas_in_view
    // @sace-calls keep_commit
    // @sace-calls swap_ref
    // @sace-calls land_git_sync
    StoreError::Backend(format!("a dry run cannot {method}"))
}

// One method per three lines, to stay one reviewable block: the logic is in `ScratchStore`.
// Nothing a dry run creates outlives it, so there is nothing to pin or sweep.
crate::delegate_object_store! {
    impl ObjectStore for ScratchStore<'_> => |this| this.base;
    refuse_writes => refused;
    fn get_snapshot(&self, id: &str) -> Result<Snapshot, StoreError> {
        self.holding(id).get_snapshot(id)
    }
    fn get_snapshot_shared(&self, id: &str) -> Result<Arc<Snapshot>, StoreError> {
        self.holding(id).get_snapshot_shared(id)
    }
    fn snapshot_id_with_delta(&self, id: &str, delta: &SnapshotDelta) -> Result<SnapshotId, StoreError> {
        self.holding(id).snapshot_id_with_delta(id, delta)
    }
    fn has_snapshot(&self, id: &str) -> bool {
        self.holding(id).has_snapshot(id)
    }
    fn get_commit(&self, id: &str) -> Result<Commit, StoreError> {
        self.commit_in_view(id)
    }
    fn get_ref(&self, name: &str) -> Result<CommitId, StoreError> {
        self.ref_in_view(name)
    }
    fn list_refs(&self) -> BTreeMap<RefName, CommitId> {
        self.refs_in_view()
    }
    fn ancestors(&self, commit_id: &str) -> Result<BTreeSet<CommitId>, StoreError> {
        self.ancestors_in_view(commit_id)
    }
    fn get_symbol_in_snapshot(&self, snapshot_id: &str, symbol_id: &str) -> Result<Option<SymbolVersion>, StoreError> {
        self.holding(snapshot_id).get_symbol_in_snapshot(snapshot_id, symbol_id)
    }
    fn get_symbols_in_snapshot(&self, snapshot_id: &str, symbol_ids: &BTreeSet<SymbolId>) -> Result<BTreeMap<SymbolId, SymbolVersion>, StoreError> {
        self.holding(snapshot_id).get_symbols_in_snapshot(snapshot_id, symbol_ids)
    }
    fn symbol_versions_in_snapshot(&self, snapshot_id: &str, symbol_ids: &BTreeSet<SymbolId>) -> Result<BTreeMap<SymbolId, VersionHash>, StoreError> {
        self.holding(snapshot_id).symbol_versions_in_snapshot(snapshot_id, symbol_ids)
    }
    fn search_symbols_in_snapshot(&self, snapshot_id: &str, query: &str, limit: usize) -> Result<Vec<SymbolVersion>, StoreError> {
        self.holding(snapshot_id).search_symbols_in_snapshot(snapshot_id, query, limit)
    }
    fn list_containers_in_snapshot(&self, snapshot_id: &str, prefix: &str) -> Result<Vec<Container>, StoreError> {
        self.holding(snapshot_id).list_containers_in_snapshot(snapshot_id, prefix)
    }
    fn container_members_in_snapshot(&self, snapshot_id: &str, container_id: &str) -> Result<Vec<SymbolVersion>, StoreError> {
        self.holding(snapshot_id).container_members_in_snapshot(snapshot_id, container_id)
    }
    fn visit_live_snapshot_symbols(&self, snapshot_id: &str, visit: &mut dyn FnMut(SymbolVersion)) -> Result<(), StoreError> {
        self.holding(snapshot_id).visit_live_snapshot_symbols(snapshot_id, visit)
    }
    fn visit_live_symbol_names(&self, snapshot_id: &str, visit: &mut dyn FnMut(&str, &str, &str)) -> Result<(), StoreError> {
        self.holding(snapshot_id).visit_live_symbol_names(snapshot_id, visit)
    }
    fn visit_matching_symbol_names(&self, snapshot_id: &str, keys: &BTreeSet<String>, visit: &mut dyn FnMut(&str, &str, &str)) -> Result<(), StoreError> {
        self.holding(snapshot_id).visit_matching_symbol_names(snapshot_id, keys, visit)
    }
    fn visit_container_symbol_names(&self, snapshot_id: &str, containers: &BTreeSet<ContainerId>, visit: &mut dyn FnMut(&str, &str, &str)) -> Result<(), StoreError> {
        self.holding(snapshot_id).visit_container_symbol_names(snapshot_id, containers, visit)
    }
    fn load_incremental_semantics(&self, source: &str, adapter: &str) -> Result<Option<BTreeMap<String, Vec<u8>>>, StoreError> {
        self.base.load_incremental_semantics(source, adapter)
    }
    fn container_paths_in_snapshot(&self, snapshot_id: &str) -> Result<BTreeSet<String>, StoreError> {
        self.holding(snapshot_id).container_paths_in_snapshot(snapshot_id)
    }
    fn container_count_in_snapshot(&self, snapshot_id: &str) -> Result<usize, StoreError> {
        self.holding(snapshot_id).container_count_in_snapshot(snapshot_id)
    }
    fn get_closure_snapshot(&self, snapshot_id: &str, seed_containers: &BTreeSet<ContainerId>) -> Result<Snapshot, StoreError> {
        self.holding(snapshot_id).get_closure_snapshot(snapshot_id, seed_containers)
    }
    fn get_container_slice(&self, snapshot_id: &str, container_ids: &BTreeSet<ContainerId>) -> Result<Snapshot, StoreError> {
        self.holding(snapshot_id).get_container_slice(snapshot_id, container_ids)
    }
    fn get_containers_in_snapshot(&self, snapshot_id: &str, container_ids: &BTreeSet<ContainerId>) -> Result<BTreeMap<ContainerId, Container>, StoreError> {
        self.holding(snapshot_id).get_containers_in_snapshot(snapshot_id, container_ids)
    }
    fn reverse_callers_in_snapshot(&self, snapshot_id: &str, target_id: &str) -> Result<BTreeSet<SymbolId>, StoreError> {
        self.holding(snapshot_id).reverse_callers_in_snapshot(snapshot_id, target_id)
    }
    fn reverse_calling_containers_in_snapshot(&self, snapshot_id: &str, target_ids: &BTreeSet<SymbolId>) -> Result<BTreeSet<ContainerId>, StoreError> {
        self.holding(snapshot_id).reverse_calling_containers_in_snapshot(snapshot_id, target_ids)
    }
    fn container_ids_for_paths_in_snapshot(&self, snapshot_id: &str, paths: &BTreeSet<String>) -> Result<BTreeMap<String, BTreeSet<ContainerId>>, StoreError> {
        self.holding(snapshot_id).container_ids_for_paths_in_snapshot(snapshot_id, paths)
    }
    fn find_scope_collision_in_snapshot(&self, snapshot_id: &str, key: &ScopeKey, exclude: &BTreeSet<SymbolId>) -> Result<Option<SymbolId>, StoreError> {
        self.holding(snapshot_id).find_scope_collision_in_snapshot(snapshot_id, key, exclude)
    }
    fn find_container_by_path_in_snapshot(&self, snapshot_id: &str, path: &str) -> Result<Option<ContainerId>, StoreError> {
        self.holding(snapshot_id).find_container_by_path_in_snapshot(snapshot_id, path)
    }
    fn find_container_by_path_prefix(&self, snapshot_id: &str, prefix: &str) -> Result<Option<ContainerId>, StoreError> {
        self.holding(snapshot_id).find_container_by_path_prefix(snapshot_id, prefix)
    }
    fn symbols_named_in_snapshot(&self, snapshot_id: &str, names: &BTreeSet<String>) -> Result<BTreeMap<SymbolId, SymbolVersion>, StoreError> {
        self.holding(snapshot_id).symbols_named_in_snapshot(snapshot_id, names)
    }
    fn grep_in_snapshot(&self, snapshot_id: &str, pattern: &str, limit: usize) -> Result<Vec<SymbolVersion>, StoreError> {
        self.holding(snapshot_id).grep_in_snapshot(snapshot_id, pattern, limit)
    }
    fn grep_filtered_in_snapshot(&self, snapshot_id: &str, pattern: &str, path_prefix: &str, limit: usize) -> Result<Vec<SymbolVersion>, StoreError> {
        self.holding(snapshot_id).grep_filtered_in_snapshot(snapshot_id, pattern, path_prefix, limit)
    }
    fn search_symbols_bm25_in_snapshot(&self, snapshot_id: &str, query: &str, filter: &crate::search::SearchFilter) -> Result<Vec<crate::search::ScoredSymbol>, StoreError> {
        self.holding(snapshot_id).search_symbols_bm25_in_snapshot(snapshot_id, query, filter)
    }
    fn search_symbols_filtered_in_snapshot(&self, snapshot_id: &str, query: &str, filter: &crate::search::SearchFilter) -> Result<Vec<SymbolVersion>, StoreError> {
        self.holding(snapshot_id).search_symbols_filtered_in_snapshot(snapshot_id, query, filter)
    }
    fn unresolved_edge_stats_in_snapshot(&self, snapshot_id: &str, target_name: &str) -> Result<(usize, usize), StoreError> {
        self.holding(snapshot_id).unresolved_edge_stats_in_snapshot(snapshot_id, target_name)
    }
    fn caller_directives_in_snapshot(&self, snapshot_id: &str) -> Result<crate::graph_audit::CallerDirectives, StoreError> {
        self.holding(snapshot_id).caller_directives_in_snapshot(snapshot_id)
    }
    fn edge_tallies_in_snapshot(&self, snapshot_id: &str) -> Result<Vec<ContainerTally>, StoreError> {
        self.holding(snapshot_id).edge_tallies_in_snapshot(snapshot_id)
    }
    fn unresolved_edges_in_snapshot(&self, snapshot_id: &str, path_prefix: &str) -> Result<Vec<UnresolvedEdge>, StoreError> {
        self.holding(snapshot_id).unresolved_edges_in_snapshot(snapshot_id, path_prefix)
    }
    fn changed_containers_between(&self, base_snapshot_id: &str, target_snapshot_id: &str) -> Result<Option<BTreeSet<ContainerId>>, StoreError> {
        if self.either_is_scratch(base_snapshot_id, target_snapshot_id) { Ok(None) } else { self.base.changed_containers_between(base_snapshot_id, target_snapshot_id) }
    }
    fn load_diff_snapshots(&self, base_snapshot_id: &str, target_snapshot_id: &str) -> Result<Option<(Snapshot, Snapshot)>, StoreError> {
        if self.either_is_scratch(base_snapshot_id, target_snapshot_id) { Ok(None) } else { self.base.load_diff_snapshots(base_snapshot_id, target_snapshot_id) }
    }
    fn resolve_git_sha(&self, sha_or_prefix: &str) -> Result<Option<CommitId>, StoreError> {
        self.scratch.objects.resolve_git_sha(sha_or_prefix)?.map_or_else(|| self.base.resolve_git_sha(sha_or_prefix), |commit| Ok(Some(commit)))
    }
    // @sace-calls prefix_in_view
    fn git_shas_for_commit(&self, commit_id: &str) -> Result<Vec<String>, StoreError> { self.shas_in_view(commit_id) }
    fn commits_with_prefix(&self, prefix: &str, limit: usize) -> Result<Vec<CommitId>, StoreError> { self.prefix_in_view(prefix, limit) }
    fn get_git_ref_cursor(&self, ref_name: &str) -> Result<Option<(String, CommitId)>, StoreError> {
        self.scratch.objects.get_git_ref_cursor(ref_name)?.map_or_else(|| self.base.get_git_ref_cursor(ref_name), |cursor| Ok(Some(cursor)))
    }
    fn git_checkout_provenance(&self, commit_id: &str) -> Result<Option<(String, String)>, StoreError> {
        self.scratch.objects.git_checkout_provenance(commit_id)?.map_or_else(|| self.base.git_checkout_provenance(commit_id), |found| Ok(Some(found)))
    }
    fn supports_delta_commit(&self) -> bool {
        false
    }
    fn put_snapshot(&mut self, snapshot: Snapshot) -> Result<SnapshotId, StoreError> {
        self.scratch.objects.put_snapshot(snapshot)
    }
    fn put_commit(&mut self, commit: Commit) -> Result<CommitId, StoreError> {
        Ok(self.keep_commit(commit))
    }
    fn cas_ref(&mut self, name: &str, expected: Option<&str>, new_commit: CommitId) -> Result<(), StoreError> {
        self.swap_ref(name, expected, new_commit)
    }
    fn record_incremental_semantics(&mut self, _source: &str, _adapter: &str, _entries: &BTreeMap<String, Vec<u8>>) -> Result<(), StoreError> {
        Ok(())
    }
    fn record_incremental_semantics_delta(&mut self, _source: &str, _parent_source: &str, _adapter: &str, _entries: &BTreeMap<String, Option<Vec<u8>>>) -> Result<(), StoreError> {
        Ok(())
    }
    fn inherit_incremental_semantics(&mut self, _source: &str, _parent_source: &str) -> Result<(), StoreError> {
        Ok(())
    }
    fn record_git_sha(&mut self, git_sha: &str, commit_id: &str) -> Result<(), StoreError> {
        self.scratch.objects.record_git_sha(git_sha, commit_id)
    }
    fn record_git_checkout_provenance(&mut self, commit_id: &str, git_sha: &str, prefix: &str) -> Result<(), StoreError> {
        self.scratch.objects.record_git_checkout_provenance(commit_id, git_sha, prefix)
    }
    fn record_git_ref_cursor(&mut self, ref_name: &str, git_sha: &str, commit_id: &str) -> Result<(), StoreError> {
        self.scratch.objects.record_git_ref_cursor(ref_name, git_sha, commit_id)
    }
    fn commit_git_sync(&mut self, landing: GitSyncLanding<'_>, git_sha: &str) -> Result<CommitId, StoreError> {
        self.land_git_sync(landing, git_sha, None)
    }
    fn commit_git_sync_with_checkout(&mut self, landing: GitSyncLanding<'_>, git_sha: &str, checkout_prefix: Option<&str>) -> Result<CommitId, StoreError> {
        self.land_git_sync(landing, git_sha, checkout_prefix)
    }
    fn pin_snapshot(&mut self, _pin_id: &str, _snapshot_id: SnapshotId) -> Result<(), StoreError> {
        Ok(())
    }
    fn narrow_pin(&mut self, _pin_id: &str, _keep_snapshot: SnapshotId) -> Result<(), StoreError> {
        Ok(())
    }
    fn unpin(&mut self, _pin_id: &str) {}
    fn gc_sweep(&mut self) -> usize {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::{Scratch, ScratchStore};
    use crate::store::{GitSyncLanding, MemoryStore, ObjectStore, StoreError};
    use sace_model::{Commit, Snapshot, SymbolVersion};
    use std::collections::{BTreeMap, BTreeSet};

    #[test]
    fn git_checkout_binding_stays_in_scratch() {
        let sha = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a";
        let (base, root) = MemoryStore::init_with_root(Snapshot::default(), "main");
        let mut scratch = Scratch::default();
        let mut store = ScratchStore::new(&base, &mut scratch);
        let landing = GitSyncLanding::Ref {
            ref_name: "main",
            expected: Some(&root),
            commit_id: &root,
        };
        store
            .commit_git_sync_with_checkout(landing, sha, Some("packages/app/"))
            .unwrap();
        assert_eq!(
            store.git_checkout_provenance(&root).unwrap(),
            Some((sha.into(), "packages/app/".into()))
        );
        assert!(
            store
                .commit_git_sync_with_checkout(landing, sha, Some("packages/other/"))
                .is_err()
        );
        assert_eq!(base.git_checkout_provenance(&root).unwrap(), None);
    }

    #[test]
    fn writes_stay_in_the_scratch_and_read_back_over_the_base() {
        let (base, root) = MemoryStore::init_with_root(Snapshot::default(), "main");
        let mut scratch = Scratch::default();
        let mut store = ScratchStore::new(&base, &mut scratch);

        let next = Snapshot::from_maps(
            BTreeMap::from([("s".to_string(), symbol("s"))]),
            BTreeMap::new(),
        );
        let snapshot_id = store.put_snapshot(next).expect("snapshot");
        let commit = Commit::new(
            vec![root.clone()],
            snapshot_id.clone(),
            "a",
            1,
            BTreeSet::new(),
        );
        let id = store.put_commit(commit).expect("commit");
        store.cas_ref("main", Some(&root), id.clone()).expect("cas");
        assert!(matches!(
            store.cas_ref("main", Some(&root), id.clone()),
            Err(StoreError::CasFailed { .. })
        ));
        store.record_git_sha(&"a".repeat(40), &id).expect("sha");
        store
            .record_git_ref_cursor("main", &"a".repeat(40), &id)
            .expect("cursor");

        assert_eq!(store.get_ref("main").expect("ref"), id);
        assert_eq!(store.list_refs().get("main"), Some(&id));
        assert_eq!(
            store.ancestors(&id).expect("ancestors"),
            BTreeSet::from([id.clone(), root.clone()])
        );
        assert!(
            store
                .get_symbol_in_snapshot(&snapshot_id, "s")
                .expect("symbol")
                .is_some()
        );
        assert!(store.record_export_provenance(&[]).is_err());

        assert_eq!(base.get_ref("main").expect("base ref"), root);
        assert!(!base.has_snapshot(&snapshot_id));
        assert!(base.get_commit(&id).is_err());
        assert_eq!(base.get_git_ref_cursor("main").expect("cursor"), None);
        assert_eq!(base.resolve_git_sha(&"a".repeat(40)).expect("sha"), None);
    }

    fn symbol(id: &str) -> SymbolVersion {
        let mut symbol = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "mock".into(),
            kind: "function".into(),
            display_name: id.into(),
            namespace: "value".into(),
            container_id: "c".into(),
            parent_id: None,
            visibility: "public".into(),
            body: String::new(),
            doc: String::new(),
            contract: sace_model::Contract::new("mock", ""),
            refs: BTreeSet::new(),
            order_rank: 1,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        symbol.rehash();
        symbol
    }
}

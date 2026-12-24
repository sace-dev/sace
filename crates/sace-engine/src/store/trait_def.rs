use super::{
    CachedTestResult, DeltaCommit, ExportProvenance, GitSyncLanding, SnapshotDelta, StoreError,
    check_cacheable_test_result, needs_checkout_binding, normalized_git_sha,
};
use crate::graph_audit::{ContainerTally, UnresolvedEdge};
use crate::{LanguageAdapter, TxHandle};
use sace_model::{
    Commit, CommitId, Container, ContainerId, RefName, RuntimeEdge, ScopeKey, Snapshot, SnapshotId,
    SymbolId, SymbolVersion, VersionHash,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Every [`ObjectStore`] method, written ONCE (#296). The trait below and
/// [`delegate_object_store!`](crate::delegate_object_store) both expand this list, so a wrapper
/// store built with that macro forwards (or refuses) a method added here at COMPILE time; a
/// hand-written wrapper would silently answer with the new method's default instead (e.g. an
/// empty `runtime_edges_to`), never its inner store's indexed answer.
///
/// `$callback` receives `{ $args }` and five groups: `reads` (`&self`) and `writes`
/// (`&mut self`, returning `Result<_, StoreError>`), each `required` (ending in `;`) or `provided`
/// (with a default body), plus `infallible_writes` (`&mut self` without a `Result`), which are
/// always required so every wrapper must decide them by hand. Signature types resolve against
/// [`delegate_prelude`] at a delegation site, so keep them in it.
#[doc(hidden)]
#[macro_export]
macro_rules! __object_store_methods {
    ($callback:ident { $($args:tt)* }) => {
        $crate::$callback! {
            { $($args)* }
            reads {
                required {
                    fn get_snapshot(&self, id: &str) -> Result<Snapshot, StoreError>;

                    fn has_snapshot(&self, id: &str) -> bool;

                    fn get_commit(&self, id: &str) -> Result<Commit, StoreError>;

                    fn get_ref(&self, name: &str) -> Result<CommitId, StoreError>;

                    fn list_refs(&self) -> BTreeMap<RefName, CommitId>;

                    /// Compute reflexive-transitive ancestor set of `commit_id` in the commit DAG.
                    fn ancestors(&self, commit_id: &str) -> Result<BTreeSet<CommitId>, StoreError>;
                }
                provided {
                    /// Whether an immutable byte revision is attached to the commit.
                    fn has_source_revision(&self, _commit_id: &str) -> Result<bool, StoreError> {
                        Ok(false)
                    }

                    /// Whether this authored text already encodes to the exact recorded bytes.
                    fn source_text_matches(
                        &self, _commit_id: &str, _path: &str, _text: &str,
                    ) -> Result<bool, StoreError> {
                        Ok(false)
                    }

                    /// Read an immutable snapshot, sharing its backing allocation when the store caches it.
                    fn get_snapshot_shared(&self, id: &str) -> Result<Arc<Snapshot>, StoreError> {
                        self.get_snapshot(id).map(Arc::new)
                    }

                    /// Compute the canonical content address after applying these records.
                    /// This reads a snapshot and does not modify it, create an object, or move a ref.
                    fn snapshot_id_with_delta(
                        &self,
                        snapshot_id: &str,
                        delta: &SnapshotDelta,
                    ) -> Result<SnapshotId, StoreError> {
                        let mut snapshot = self.get_snapshot(snapshot_id)?;
                        for container_id in &delta.deleted_containers {
                            snapshot.containers.remove(container_id);
                        }
                        snapshot.containers.extend(delta.containers.clone());
                        snapshot.symbols.extend(delta.symbols.clone());
                        snapshot.compute_id();
                        Ok(snapshot.snapshot_id)
                    }

                    fn get_symbol_in_snapshot(
                        &self,
                        snapshot_id: &str,
                        symbol_id: &str,
                    ) -> Result<Option<SymbolVersion>, StoreError> {
                        let snap = self.get_snapshot(snapshot_id)?;
                        Ok(snap.symbols.get(symbol_id).cloned())
                    }

                    fn get_symbols_in_snapshot(
                        &self,
                        snapshot_id: &str,
                        symbol_ids: &BTreeSet<SymbolId>,
                    ) -> Result<BTreeMap<SymbolId, SymbolVersion>, StoreError> {
                        if symbol_ids.is_empty() {
                            return Ok(BTreeMap::new());
                        }
                        let snap = self.get_snapshot(snapshot_id)?;
                        Ok(symbol_ids
                            .iter()
                            .filter_map(|id| snap.symbols.get(id).map(|sv| (id.clone(), sv.clone())))
                            .collect())
                    }

                    fn symbol_versions_in_snapshot(
                        &self,
                        snapshot_id: &str,
                        symbol_ids: &BTreeSet<SymbolId>,
                    ) -> Result<BTreeMap<SymbolId, VersionHash>, StoreError> {
                        if symbol_ids.is_empty() {
                            return Ok(BTreeMap::new());
                        }
                        let snap = self.get_snapshot(snapshot_id)?;
                        Ok(symbol_ids
                            .iter()
                            .filter_map(|id| {
                                snap.symbols.get(id).map(|sv| (id.clone(), sv.version_hash.clone()))
                            })
                            .collect())
                    }

                    fn search_symbols_in_snapshot(
                        &self,
                        snapshot_id: &str,
                        query: &str,
                        limit: usize,
                    ) -> Result<Vec<SymbolVersion>, StoreError> {
                        let snap = self.get_snapshot(snapshot_id)?;
                        let q = query.to_lowercase();
                        Ok(snap
                            .live_symbols()
                            .filter(|(_, sv)| sv.display_name.to_lowercase().contains(&q))
                            .take(limit)
                            .map(|(_, sv)| sv.clone())
                            .collect())
                    }

                    fn list_containers_in_snapshot(
                        &self,
                        snapshot_id: &str,
                        prefix: &str,
                    ) -> Result<Vec<Container>, StoreError> {
                        let snap = self.get_snapshot(snapshot_id)?;
                        Ok(snap
                            .containers
                            .values()
                            .filter(|c| c.path_meta.starts_with(prefix))
                            .cloned()
                            .collect())
                    }

                    fn container_members_in_snapshot(
                        &self,
                        snapshot_id: &str,
                        container_id: &str,
                    ) -> Result<Vec<SymbolVersion>, StoreError> {
                        let snap = self.get_snapshot(snapshot_id)?;
                        Ok(snap
                            .live_symbols()
                            .filter(|(_, sv)| sv.container_id == container_id)
                            .map(|(_, sv)| sv.clone())
                            .collect())
                    }

                    /// Visit each live symbol in the snapshot. The callback must not call into this
                    /// store, and iteration order is backend-specific.
                    fn visit_live_snapshot_symbols(
                        &self,
                        snapshot_id: &str,
                        visit: &mut dyn FnMut(SymbolVersion),
                    ) -> Result<(), StoreError> {
                        for container in self.list_containers_in_snapshot(snapshot_id, "")? {
                            for symbol in self.container_members_in_snapshot(snapshot_id, &container.container_id)? {
                                visit(symbol);
                            }
                        }
                        Ok(())
                    }

                    /// Visit live symbol ID, display name, and container ID without requiring
                    /// source payloads on indexed stores. The visitor must not reenter this store.
                    fn visit_live_symbol_names(
                        &self,
                        snapshot_id: &str,
                        visit: &mut dyn FnMut(&str, &str, &str),
                    ) -> Result<(), StoreError> {
                        self.visit_live_snapshot_symbols(snapshot_id, &mut |symbol| {
                            visit(&symbol.symbol_id, &symbol.display_name, &symbol.container_id);
                        })
                    }

                    /// Visit names matching an exact or qualified suffix key.
                    fn visit_matching_symbol_names(&self, snapshot_id: &str, keys: &BTreeSet<String>, visit: &mut dyn FnMut(&str, &str, &str)) -> Result<(), StoreError> {
                        $crate::store::visit_matching_symbol_names(self, snapshot_id, keys, visit)
                    }

                    /// Visit names of live members in the selected containers.
                    fn visit_container_symbol_names(&self, snapshot_id: &str, containers: &BTreeSet<ContainerId>, visit: &mut dyn FnMut(&str, &str, &str)) -> Result<(), StoreError> {
                        $crate::store::visit_container_symbol_names(self, snapshot_id, containers, visit)
                    }

                    /// Complete opaque per-path analysis facts for an immutable source identity and
                    /// versioned adapter key. A missing cache is distinct from an empty repository.
                    fn load_incremental_semantics(
                        &self,
                        _source: &str,
                        _adapter: &str,
                    ) -> Result<Option<BTreeMap<String, Vec<u8>>>, StoreError> {
                        Ok(None)
                    }

                    /// Every container `path_meta` of `snapshot_id` (`SqliteStore`: one indexed column scan on a
                    /// synced HEAD, no blob decoding).
                    fn container_paths_in_snapshot(
                        &self,
                        snapshot_id: &str,
                    ) -> Result<BTreeSet<String>, StoreError> {
                        Ok(self
                            .list_containers_in_snapshot(snapshot_id, "")?
                            .into_iter()
                            .map(|c| c.path_meta)
                            .collect())
                    }

                    /// Number of containers in `snapshot_id` (`SqliteStore`: one `COUNT(*)` on a synced HEAD).
                    fn container_count_in_snapshot(&self, snapshot_id: &str) -> Result<usize, StoreError> {
                        Ok(self.list_containers_in_snapshot(snapshot_id, "")?.len())
                    }

                    /// Load ONLY `seed_containers` plus their transitive dependency closure (`refs` + `dep_order`)
                    /// so Phase-1 advisory validation never loads an entire 100k-symbol monorepo into RAM.
                    fn get_closure_snapshot(
                        &self,
                        snapshot_id: &str,
                        _seed_containers: &BTreeSet<ContainerId>,
                    ) -> Result<Snapshot, StoreError> {
                        self.get_snapshot(snapshot_id)
                    }

                    /// Load these containers and their live members, without following dependency edges.
                    fn get_container_slice(
                        &self,
                        snapshot_id: &str,
                        container_ids: &BTreeSet<ContainerId>,
                    ) -> Result<Snapshot, StoreError> {
                        let containers = self.get_containers_in_snapshot(snapshot_id, container_ids)?;
                        let mut symbols = BTreeMap::new();
                        for cid in containers.keys() {
                            for symbol in self.container_members_in_snapshot(snapshot_id, cid)? {
                                symbols.insert(symbol.symbol_id.clone(), symbol);
                            }
                        }
                        Ok(Snapshot {
                            snapshot_id: snapshot_id.to_string(),
                            containers,
                            symbols,
                        })
                    }

                    /// Fetch specific containers by id from `snapshot_id` (O(k) RAM).
                    fn get_containers_in_snapshot(
                        &self,
                        snapshot_id: &str,
                        container_ids: &BTreeSet<ContainerId>,
                    ) -> Result<BTreeMap<ContainerId, Container>, StoreError> {
                        if container_ids.is_empty() {
                            return Ok(BTreeMap::new());
                        }
                        let snap = self.get_snapshot(snapshot_id)?;
                        Ok(container_ids
                            .iter()
                            .filter_map(|id| snap.containers.get(id).map(|c| (id.clone(), c.clone())))
                            .collect())
                    }

                    /// Reverse-dependency lookup: all live `symbol_id`s referencing `target_id` (or with
                    /// `parent_id == Some(target_id)`) in `snapshot_id`. Uses `head_edges` B-tree index in
                    /// `SqliteStore` for O(deg) sub-millisecond lookups even on 300k+ symbol repos!
                    fn reverse_callers_in_snapshot(
                        &self,
                        snapshot_id: &str,
                        target_id: &str,
                    ) -> Result<BTreeSet<SymbolId>, StoreError> {
                        let snap = self.get_snapshot(snapshot_id)?;
                        Ok(snap
                            .live_symbols()
                            .filter(|(_, sv)| {
                                sv.parent_id.as_deref() == Some(target_id)
                                    || sv.refs.iter().any(|e| {
                                        e.to == target_id
                                            && e.kind != sace_model::EdgeKind::Unresolved
                                    })
                            })
                            .map(|(id, _)| id.clone())
                            .collect())
                    }

                    /// Live caller containers from the reverse-edge index, including structural parents.
                    fn reverse_calling_containers_in_snapshot(
                        &self,
                        snapshot_id: &str,
                        target_ids: &BTreeSet<SymbolId>,
                    ) -> Result<BTreeSet<ContainerId>, StoreError> {
                        let mut containers = BTreeSet::new();
                        if target_ids.is_empty() {
                            return Ok(containers);
                        }
                        self.visit_live_snapshot_symbols(snapshot_id, &mut |symbol| {
                            if symbol.parent_id.as_ref().is_some_and(|id| target_ids.contains(id))
                                || symbol.refs.iter().any(|edge| {
                                    edge.kind != sace_model::EdgeKind::Unresolved && target_ids.contains(&edge.to)
                                })
                            {
                                containers.insert(symbol.container_id);
                            }
                        })?;
                        Ok(containers)
                    }

                    /// O(1) namespace-aware scope collision check against live symbols in `snapshot_id`.
                    /// Returns any live `symbol_id` matching `(container_id, parent_id, namespace, display_name)` other than `exclude`.
                    fn find_scope_collision_in_snapshot(
                        &self,
                        snapshot_id: &str,
                        key: &ScopeKey,
                        exclude: &BTreeSet<SymbolId>,
                    ) -> Result<Option<SymbolId>, StoreError> {
                        let snap = self.get_snapshot(snapshot_id)?;
                        for (other_id, other) in snap.live_symbols() {
                            if !exclude.contains(other_id) && &other.scope_key() == key {
                                return Ok(Some(other_id.clone()));
                            }
                        }
                        Ok(None)
                    }

                    /// The live container owning `path` (`path_meta`) in `snapshot_id`, if any. `SqliteStore`
                    /// answers from the `(snapshot, path_meta)` index in O(1) even on 60k-file repos.
                    fn find_container_by_path_in_snapshot(
                        &self,
                        snapshot_id: &str,
                        path: &str,
                    ) -> Result<Option<ContainerId>, StoreError> {
                        Ok(self
                            .list_containers_in_snapshot(snapshot_id, path)?
                            .into_iter()
                            .find(|c| c.path_meta == path)
                            .map(|c| c.container_id))
                    }

                    /// All live container IDs at the given exact paths. One file can own more
                    /// than one container (for example an embedded language block).
                    fn container_ids_for_paths_in_snapshot(
                        &self,
                        snapshot_id: &str,
                        paths: &BTreeSet<String>,
                    ) -> Result<BTreeMap<String, BTreeSet<ContainerId>>, StoreError> {
                        let mut containers = BTreeMap::<String, BTreeSet<ContainerId>>::new();
                        for path in paths {
                            for container in self.list_containers_in_snapshot(snapshot_id, path)? {
                                if container.path_meta == *path {
                                    containers.entry(path.clone()).or_default().insert(container.container_id);
                                }
                            }
                        }
                        Ok(containers)
                    }

                    /// One container under a path prefix, used to check directory existence.
                    fn find_container_by_path_prefix(
                        &self,
                        snapshot_id: &str,
                        prefix: &str,
                    ) -> Result<Option<ContainerId>, StoreError> {
                        Ok(self
                            .list_containers_in_snapshot(snapshot_id, prefix)?
                            .into_iter()
                            .next()
                            .map(|c| c.container_id))
                    }

                    /// Live symbols with one of these exact names, including qualified names ending in it.
                    fn symbols_named_in_snapshot(
                        &self,
                        snapshot_id: &str,
                        names: &BTreeSet<String>,
                    ) -> Result<BTreeMap<SymbolId, SymbolVersion>, StoreError> {
                        let mut out = BTreeMap::new();
                        for name in names {
                            for sv in self.search_symbols_in_snapshot(snapshot_id, name, usize::MAX)? {
                                if sv.display_name == *name
                                    || ["::", "."].iter().any(|sep| {
                                        sv.display_name
                                            .rsplit_once(sep)
                                            .is_some_and(|(_, tail)| tail == name)
                                    })
                                {
                                    out.insert(sv.symbol_id.clone(), sv);
                                }
                            }
                        }
                        Ok(out)
                    }

                    /// Substring grep across live symbol bodies without materializing a full snapshot in RAM.
                    fn grep_in_snapshot(
                        &self,
                        snapshot_id: &str,
                        pattern: &str,
                        limit: usize,
                    ) -> Result<Vec<SymbolVersion>, StoreError> {
                        let snap = self.get_snapshot(snapshot_id)?;
                        Ok(snap
                            .live_symbols()
                            .filter(|(_, sv)| sv.body.contains(pattern))
                            .take(limit)
                            .map(|(_, sv)| sv.clone())
                            .collect())
                    }

                    /// Grep within a path prefix, applying the prefix before the result limit.
                    fn grep_filtered_in_snapshot(
                        &self,
                        snapshot_id: &str,
                        pattern: &str,
                        path_prefix: &str,
                        limit: usize,
                    ) -> Result<Vec<SymbolVersion>, StoreError> {
                        if path_prefix.is_empty() {
                            return self.grep_in_snapshot(snapshot_id, pattern, limit);
                        }
                        let mut hits = BTreeMap::new();
                        for c in self.list_containers_in_snapshot(snapshot_id, path_prefix)? {
                            for sv in self.container_members_in_snapshot(snapshot_id, &c.container_id)? {
                                if sv.body.contains(pattern) {
                                    hits.insert(sv.symbol_id.clone(), sv);
                                }
                            }
                        }
                        Ok(hits.into_values().take(limit).collect())
                    }

                    /// A SUPERSET of the containers whose projected text can differ between
                    /// `base_snapshot_id` and `target_snapshot_id`, computed WITHOUT loading either snapshot, or
                    /// `None` when the store cannot bound it cheaply (callers then diff full snapshots with
                    /// `slice::text_changed_containers`). A superset is harmless (every candidate is re-checked);
                    /// a subset would silently drop a file, so implementations return `None` when unsure.
                    ///
                    /// `SqliteStore` answers in `O(k)` by walking the delta chain from `target` back to `base`.
                    fn changed_containers_between(
                        &self,
                        _base_snapshot_id: &str,
                        _target_snapshot_id: &str,
                    ) -> Result<Option<BTreeSet<ContainerId>>, StoreError> {
                        Ok(None)
                    }

                    /// Matched scoped snapshots `(base, target)` holding only changed symbols,
                    /// container siblings, 1-hop reverse callers, forward-ref targets, and
                    /// lightweight container stubs (`None` falls back to full `get_snapshot`).
                    fn load_diff_snapshots(
                        &self,
                        _base_snapshot_id: &str,
                        _target_snapshot_id: &str,
                    ) -> Result<Option<(Snapshot, Snapshot)>, StoreError> {
                        Ok(None)
                    }

                    /// Ranked natural-language (BM25) search over split symbol names, container paths, contract
                    /// surfaces and docs (`$crate::search`). Best hit first; ties broken by `symbol_id`.
                    /// `SqliteStore` answers from its `head_search_fts` FTS5 index in `O(k)`; this default ranks
                    /// an in-memory snapshot.
                    fn search_symbols_bm25_in_snapshot(
                        &self,
                        snapshot_id: &str,
                        query: &str,
                        filter: &$crate::search::SearchFilter,
                    ) -> Result<Vec<$crate::search::ScoredSymbol>, StoreError> {
                        let snap = self.get_snapshot(snapshot_id)?;
                        Ok($crate::search::bm25_rank_snapshot(&snap, query, filter))
                    }

                    /// Case-insensitive display-name substring search (the `search_symbols` exact mode) with
                    /// optional `kind` / container-path-prefix filters applied BEFORE `limit`.
                    fn search_symbols_filtered_in_snapshot(
                        &self,
                        snapshot_id: &str,
                        query: &str,
                        filter: &$crate::search::SearchFilter,
                    ) -> Result<Vec<SymbolVersion>, StoreError> {
                        if filter.kind.is_none() && filter.path_prefix.is_none() {
                            return self.search_symbols_in_snapshot(snapshot_id, query, filter.limit);
                        }
                        let snap = self.get_snapshot(snapshot_id)?;
                        let q = query.to_lowercase();
                        Ok(snap
                            .live_symbols()
                            .map(|(_, sv)| sv)
                            .filter(|sv| sv.display_name.to_lowercase().contains(&q))
                            .filter(|sv| {
                                let path = snap
                                    .containers
                                    .get(&sv.container_id)
                                    .map_or("", |c| c.path_meta.as_str());
                                filter.accepts(sv, path)
                            })
                            .take(filter.limit)
                            .cloned()
                            .collect())
                    }

                    /// Every caller directive declared by a live symbol's comments or doc.
                    fn caller_directives_in_snapshot(
                        &self,
                        snapshot_id: &str,
                    ) -> Result<$crate::graph_audit::CallerDirectives, StoreError> {
                        let snapshot = self.get_snapshot_shared(snapshot_id)?;
                        Ok($crate::graph_audit::collect_caller_directives(snapshot.symbols.values()))
                    }

                    /// Number of `Unresolved` dependency edges among live symbols of `snapshot_id`, and how many
                    /// of those name `target_name` (an unresolved edge's `to` holds the unresolved identifier /
                    /// import specifier). Lets `callers` report when reverse-lookup coverage is incomplete.
                    fn unresolved_edge_stats_in_snapshot(
                        &self,
                        snapshot_id: &str,
                        target_name: &str,
                    ) -> Result<(usize, usize), StoreError> {
                        let snap = self.get_snapshot(snapshot_id)?;
                        let mut total = 0usize;
                        let mut matching = 0usize;
                        for (_, sv) in snap.live_symbols() {
                            for e in &sv.refs {
                                if e.kind == sace_model::EdgeKind::Unresolved {
                                    total += 1;
                                    if $crate::search::unresolved_names_target(&e.to, target_name) {
                                        matching += 1;
                                    }
                                }
                            }
                        }
                        Ok((total, matching))
                    }

                    /// Every recorded runtime edge INTO `target_id` (any snapshot; callers filter liveness).
                    fn runtime_edges_to(&self, _target_id: &str) -> Result<Vec<RuntimeEdge>, StoreError> {
                        Ok(Vec::new())
                    }

                    /// Number of recorded runtime edges.
                    fn runtime_edge_count(&self) -> Result<usize, StoreError> {
                        Ok(0)
                    }

                    /// Per-container resolved / unresolved / marker edge counts of `snapshot_id` (`graph_health`).
                    /// `SqliteStore` answers from its materialized HEAD indexes; this default scans the snapshot.
                    fn edge_tallies_in_snapshot(
                        &self,
                        snapshot_id: &str,
                    ) -> Result<Vec<ContainerTally>, StoreError> {
                        Ok($crate::graph_audit::snapshot_tallies(
                            &self.get_snapshot(snapshot_id)?,
                        ))
                    }

                    /// Every non-marker unresolved edge of a live symbol in a container under `path_prefix`,
                    /// sorted by `(path, from_id, to_name)` (`list_unresolved`).
                    fn unresolved_edges_in_snapshot(
                        &self,
                        snapshot_id: &str,
                        path_prefix: &str,
                    ) -> Result<Vec<UnresolvedEdge>, StoreError> {
                        Ok($crate::graph_audit::snapshot_unresolved(
                            &self.get_snapshot(snapshot_id)?,
                            path_prefix,
                        ))
                    }

                    /// The SACE commit recorded for a Git SHA or an unambiguous hex prefix of one (callers pass
                    /// at least 7 hex chars). `Ok(None)` when nothing matches; `Err(StoreError::Backend)` naming
                    /// the candidates when the prefix is ambiguous. Default: nothing recorded.
                    fn resolve_git_sha(&self, _sha_or_prefix: &str) -> Result<Option<CommitId>, StoreError> { Ok(None) }
                    /// Ids of the commits starting with `prefix`, sorted, at most `limit`. Default: those a ref reaches.
                    fn commits_with_prefix(&self, prefix: &str, limit: usize) -> Result<Vec<CommitId>, StoreError> { $crate::store::reachable_with_prefix(self.list_refs().values(), |id| self.ancestors(id), prefix, limit) }

                    /// All Git commit SHAs recorded for `commit_id` in `git_commits` (sorted).
                    /// Used by fail-closed surgical export (#307) to verify `HEAD` matches `base_ref`.
                    fn git_shas_for_commit(&self, _commit_id: &str) -> Result<Vec<String>, StoreError> {
                        Ok(Vec::new())
                    }

                    /// The `(git_sha, commit_id)` cursor last recorded for `ref_name`.
                    fn get_git_ref_cursor(&self, _ref_name: &str) -> Result<Option<(String, CommitId)>, StoreError> { Ok(None) }
                    /// Exact `(git_sha, subdir_prefix)` recorded for `commit_id` (#334).
                    fn git_checkout_provenance(&self, _commit_id: &str) -> Result<Option<(String, String)>, StoreError> { Ok(None) }
                    /// The export receipt for `(symbol_id, version_hash)`, if recorded.
                    fn lookup_export_provenance(&self, _symbol_id: &str, _version_hash: &str) -> Result<Option<ExportProvenance>, StoreError> { Ok(None) }
                    /// Whether this store supports true O(k) atomic delta commits (`commit_delta`).
                    fn supports_delta_commit(&self) -> bool { false }
                    fn get_cached_test_result(&self, _cache_key: &str) -> Result<Option<CachedTestResult>, StoreError> { Ok(None) }
                    fn get_cached_test_result_at(&self, cache_key: &str, _now_ms: u64) -> Result<Option<CachedTestResult>, StoreError> { self.get_cached_test_result(cache_key) }
                }
            }
            writes {
                required {
                    fn put_snapshot(&mut self, snapshot: Snapshot) -> Result<SnapshotId, StoreError>;

                    fn put_commit(&mut self, commit: Commit) -> Result<CommitId, StoreError>;

                    fn cas_ref(
                        &mut self,
                        name: &str,
                        expected: Option<&str>,
                        new_commit: CommitId,
                    ) -> Result<(), StoreError>;

                    /// Register a GC pin on `snapshot_id` under `pin_id` (may hold multiple snapshots during rebase).
                    ///
                    /// Fallible on purpose: a pin that silently failed to persist would let `gc_sweep` reclaim a
                    /// snapshot an open transaction still reads (the GC-safety invariant of `models/gc.qnt`).
                    fn pin_snapshot(&mut self, pin_id: &str, snapshot_id: SnapshotId) -> Result<(), StoreError>;

                    /// Replace `pin_id`'s pinned set with solely `keep_snapshot` (step 2 of `rebase_tx`).
                    /// On error the previous pin set is left intact (still GC-safe).
                    fn narrow_pin(&mut self, pin_id: &str, keep_snapshot: SnapshotId) -> Result<(), StoreError>;
                }
                provided {
                    /// Atomically remove ref `name`, returning the commit it pointed at (`RefNotFound` when
                    /// absent). Its commits / snapshots stay until `gc_sweep` finds them unreachable from
                    /// `refs ∪ gc_pins`. Default: unsupported (backends that never delete refs).
                    fn delete_ref(&mut self, name: &str) -> Result<CommitId, StoreError> {
                        Err(StoreError::Backend(format!(
                            "delete_ref({name}) is not supported by this store"
                        )))
                    }

                    /// Persist observed-runtime call edges (`run_tests(record_runtime_edges: true)`) BESIDE the
                    /// static graph: symbol versions, hashes and snapshots are untouched. Re-recording an edge with
                    /// the same `(from, to, observed_by)` re-points its `commit_id`. Returns the number of edges
                    /// written. Default: unsupported (`Backend` error).
                    fn record_runtime_edges(&mut self, _edges: &[RuntimeEdge]) -> Result<usize, StoreError> {
                        Err(StoreError::Backend(
                            "this store does not persist observed runtime edges".into(),
                        ))
                    }

                    /// Publish derived analysis facts as an immutable complete image. This cache
                    /// does not publish a Git cursor, graph commit, or branch ref.
                    fn record_incremental_semantics(
                        &mut self,
                        _source: &str,
                        _adapter: &str,
                        _entries: &BTreeMap<String, Vec<u8>>,
                    ) -> Result<(), StoreError> {
                        Ok(())
                    }

                    /// Publish changed analysis facts over a complete cached parent. A null value
                    /// removes that path. The effective child facts must be immutable.
                    fn record_incremental_semantics_delta(
                        &mut self,
                        _source: &str,
                        _parent_source: &str,
                        _adapter: &str,
                        _entries: &BTreeMap<String, Option<Vec<u8>>>,
                    ) -> Result<(), StoreError> {
                        Ok(())
                    }

                    /// Publish an overlay that has multiple byte encodings for the same facts.
                    /// If that source already has facts, keep its original representation.
                    fn record_incremental_semantics_delta_if_missing(
                        &mut self,
                        source: &str,
                        parent_source: &str,
                        adapter: &str,
                        entries: &BTreeMap<String, Option<Vec<u8>>>,
                    ) -> Result<(), StoreError> {
                        self.record_incremental_semantics_delta(source, parent_source, adapter, entries)
                    }

                    /// Share existing analysis facts with a source whose adapter has certified
                    /// that every resolution input is unchanged.
                    fn inherit_incremental_semantics(
                        &mut self,
                        _source: &str,
                        _parent_source: &str,
                    ) -> Result<(), StoreError> {
                        Ok(())
                    }

                    /// Record that Git commit `git_sha` (full lowercase hex SHA) is the source of SACE commit
                    /// `commit_id` (`--import`, `sync_from_git`), so every `ref` parameter also accepts the Git
                    /// SHA. Re-recording a SHA re-points it. Default: not persisted (no-op).
                    fn record_git_sha(&mut self, _git_sha: &str, _commit_id: &str) -> Result<(), StoreError> {
                        Ok(())
                    }

                    /// Record that `commit_id` represents the exact Git tree at `(git_sha, prefix)`
                    /// with no intervening SACE-only commits or clobbered divergence (#334).
                    fn record_git_checkout_provenance(
                        &mut self,
                        _commit_id: &str,
                        _git_sha: &str,
                        _prefix: &str,
                    ) -> Result<(), StoreError> {
                        Ok(())
                    }

                    /// Record that tracking ref `ref_name` was last synced from Git commit `git_sha` (full hex
                    /// SHA) and that SACE commit `commit_id` holds that sync (#55). `pull_from_git` and
                    /// `sync_from_git` resume from this cursor when no explicit `from` is given. Re-recording a
                    /// ref moves its cursor. Default: not persisted (no-op).
                    fn record_git_ref_cursor(
                        &mut self,
                        _ref_name: &str,
                        _git_sha: &str,
                        _commit_id: &str,
                    ) -> Result<(), StoreError> {
                        Ok(())
                    }

                    /// Record export receipts (#56): `(symbol_id, version_hash, provenance)` of every symbol
                    /// version written to Git by an export. Re-recording a key re-points it. Side table only:
                    /// snapshots, hashes and refs are untouched. Default: not persisted (no-op), which is
                    /// fail-closed (`sync_from_git` then stamps fresh provenance as before).
                    fn record_export_provenance(
                        &mut self,
                        _receipts: &[(SymbolId, VersionHash, ExportProvenance)],
                    ) -> Result<(), StoreError> {
                        Ok(())
                    }

                    /// Atomically persist a delta snapshot (`parent_snapshot_id` + ONLY `k` changed symbols/containers),
                    /// update materialized HEAD indexes (`head_symbols`, `head_containers`, `head_edges`, FTS5),
                    /// persist `commit`, and CAS `ref_name` from `expected_parent_commit` -> `commit.commit_id` —
                    /// all inside a single atomic transaction (O(k) RAM, O(k) disk, < 5 ms on 300k+ symbols!).
                    #[expect(
                        clippy::too_many_arguments,
                        reason = "O(k) delta commit takes the full provenance tuple; mirrors `models/delta.qnt` commitDelta"
                    )]
                    fn commit_delta(
                        &mut self,
                        _ref_name: &str,
                        _expected_parent_commit: &str,
                        _parent_snapshot_id: &str,
                        _new_snapshot_id: SnapshotId,
                        _commit: Commit,
                        _delta_symbols: &BTreeMap<SymbolId, SymbolVersion>,
                        _delta_containers: &BTreeMap<ContainerId, Container>,
                    ) -> Result<CommitId, StoreError> {
                        Err(StoreError::SnapshotNotFound(
                            "delta commit unsupported on this store".into(),
                        ))
                    }

                    /// [`Self::commit_delta`] with container deletion and atomic own-pin release.
                    fn commit_delta_full(&mut self, delta: DeltaCommit<'_>) -> Result<CommitId, StoreError> {
                        if !delta.deleted_containers.is_empty() {
                            return Err(StoreError::Backend("container deletion is unsupported by this store's commit_delta".into()));
                        }
                        let cid = self.commit_delta(
                            delta.ref_name, delta.expected_parent_commit, delta.parent_snapshot_id,
                            delta.new_snapshot_id.to_string(), delta.commit.clone(),
                            delta.delta_symbols, delta.delta_containers,
                        )?;
                        for pin in delta.pins.release { self.unpin(pin); }
                        Ok(cid)
                    }

                    /// Land an authored delta, including exact source changes on stores that
                    /// retain bytes for the CAS parent. Graph-only stores use ordinary landing.
                    fn commit_projected_delta(
                        &mut self,
                        delta: DeltaCommit<'_>,
                        _adapter: &dyn LanguageAdapter,
                        _tx: &TxHandle,
                    ) -> Result<CommitId, StoreError> {
                        self.commit_delta_full(delta)
                    }

                    /// Publish an authored chain atomically, including exact source for each
                    /// step when the store retains bytes for the first parent.
                    fn commit_projected_delta_chain(
                        &mut self,
                        steps: &[(DeltaCommit<'_>, &TxHandle)],
                        _adapter: &dyn LanguageAdapter,
                    ) -> Result<CommitId, StoreError> {
                        let deltas: Vec<_> = steps.iter().map(|(delta, _)| *delta).collect();
                        self.commit_delta_chain_cas(&deltas)
                    }

                    /// Atomically commit a linear delta chain and advance `refs/<ref>` `head -> tip` (#102).
                    fn commit_delta_chain_cas(&mut self, deltas: &[DeltaCommit<'_>]) -> Result<CommitId, StoreError> {
                        match deltas {
                            [] => Err(StoreError::Backend("empty delta commit chain".into())),
                            [single] => self.commit_delta_full(*single),
                            _ => Err(StoreError::Backend("atomic delta chain commit unsupported on this store".into())),
                        }
                    }

                    /// Land a Git sync (#246) atomically (`SqliteStore`: one `BEGIN IMMEDIATE` tx):
                    /// commit/CAS `landing`, then record `git_sha` and ref cursor (`GitExportSafety.lean`).
                    fn commit_git_sync(
                        &mut self,
                        landing: GitSyncLanding<'_>,
                        git_sha: &str,
                    ) -> Result<CommitId, StoreError> {
                        let sha = normalized_git_sha(git_sha)?;
                        let commit_id = match landing {
                            GitSyncLanding::Delta(delta) => self.commit_delta_full(delta)?,
                            GitSyncLanding::Ref {
                                ref_name,
                                expected,
                                commit_id,
                            } => {
                                self.cas_ref(ref_name, expected, commit_id.to_owned())?;
                                commit_id.to_owned()
                            }
                        };
                        self.record_git_sha(&sha, &commit_id)?;
                        self.record_git_ref_cursor(landing.ref_name(), &sha, &commit_id)?;
                        Ok(commit_id)
                    }

                    /// Land a Git sync and optionally bind its commit to the exact checkout prefix.
                    /// Durable stores include the binding in the same transaction as the ref and cursor.
                    /// A commit with an existing binding may only be re-landed at that same source.
                    fn commit_git_sync_with_checkout(
                        &mut self,
                        landing: GitSyncLanding<'_>,
                        git_sha: &str,
                        checkout_prefix: Option<&str>,
                    ) -> Result<CommitId, StoreError> {
                        let Some(prefix) = checkout_prefix else {
                            return self.commit_git_sync(landing, git_sha);
                        };
                        let sha = normalized_git_sha(git_sha)?;
                        let bind = needs_checkout_binding(self, landing.commit_id(), &sha, prefix)?;
                        let commit_id = self.commit_git_sync(landing, &sha)?;
                        if bind {
                            self.record_git_checkout_provenance(&commit_id, &sha, prefix)?;
                        }
                        Ok(commit_id)
                    }

                    /// Persist a passing test result (`models/test_cache.qnt` `NoCachedFailure`).
                    fn put_cached_test_result(&mut self, _cache_key: &str, entry: &CachedTestResult) -> Result<(), StoreError> {
                        check_cacheable_test_result(entry)
                    }
                }
            }
            infallible_writes {
                    /// Release all pins held by `pin_id` (on commit or abort).
                    ///
                    /// Best-effort and infallible by design: it runs on error paths where the original error
                    /// must win, and a failed unpin only LEAKS a pin (retains storage), never breaks GC safety.
                    fn unpin(&mut self, pin_id: &str);

                    /// Offline mark-and-sweep GC: remove all snapshots not reachable from active refs or GC pins.
                    /// Returns the number of reclaimed snapshots.
                    fn gc_sweep(&mut self) -> usize;
            }
        }
    };
}

/// Emits the [`__object_store_methods!`] list verbatim as the trait's items.
#[doc(hidden)]
#[macro_export]
macro_rules! __object_store_trait_items {
    (
        {}
        reads { required { $($read_required:tt)* } provided { $($read_provided:tt)* } }
        writes { required { $($write_required:tt)* } provided { $($write_provided:tt)* } }
        infallible_writes { $($infallible:tt)* }
    ) => {
        $($read_required)*
        $($write_required)*
        $($infallible)*
        $($read_provided)*
        $($write_provided)*
    };
}

/// Abstract deterministic object & ref store (backed by `MemoryStore` for DST, `SQLite` WAL in prod).
///
/// The methods are declared through [`__object_store_methods!`](crate::__object_store_methods)
/// (see its docs). Default query bodies delegate to `get_snapshot` for tiny in-memory DST
/// stores; `SqliteStore` overrides every one to query its WAL indexes directly. A wrapper store
/// implements this trait with [`delegate_object_store!`](crate::delegate_object_store), never by
/// hand.
pub trait ObjectStore: Send + Sync {
    crate::__object_store_methods!(__object_store_trait_items {});
}

/// Implement [`ObjectStore`] for a READ-ONLY wrapper store: every `&self` read is forwarded to
/// an inner store, every fallible write returns `Err(refuse("<method name>"))`, and the
/// methods written out after the header replace their generated bodies. The
/// `infallible_writes` (`unpin`, `gc_sweep`) have no error to return, so the wrapper MUST write
/// them out (the trait declares them without a default):
///
/// ```ignore
/// sace_engine::delegate_object_store! {
///     impl ObjectStore for ReadOnly<'_> => |this| this.0;
///     refuse_writes => refused;
///     fn unpin(&mut self, _pin_id: &str) {}
///     fn gc_sweep(&mut self) -> usize {
///         0
///     }
/// }
/// ```
///
/// The bodies are generated from the trait's single method list, so a method added to
/// [`ObjectStore`] is forwarded (or refused) by every wrapper without touching it.
///
/// Invoke it at module level: the impl lives in a child module that sees the wrapper type, its
/// fields and the caller's imports through `use super::*`.
#[macro_export]
macro_rules! delegate_object_store {
    (
        impl ObjectStore for $ty:ty => |$this:ident| $inner:expr;
        refuse_writes => $refuse:path;
        $( $(#[$attr:meta])* fn $name:ident $args:tt $(-> $ret:ty)? $body:block )*
    ) => {
        $crate::__object_store_methods!(__delegate_object_store {
            $ty, $this, $inner, $refuse, [$($name)*],
            { $( $(#[$attr])* fn $name $args $(-> $ret)? $body )* }
        });
    };
}

/// [`delegate_object_store!`] over the method list (see [`__object_store_methods!`]).
#[doc(hidden)]
#[macro_export]
macro_rules! __delegate_object_store {
    (
        { $ty:ty, $this:ident, $inner:expr, $refuse:path, $overridden:tt, { $($overrides:tt)* } }
        reads {
            required { $(
                $(#[$rrmeta:meta])*
                fn $rrname:ident(&self $(, $rrarg:ident: $rrty:ty)* $(,)?) $(-> $rrret:ty)?;
            )* }
            provided { $(
                $(#[$rpmeta:meta])*
                fn $rpname:ident(&self $(, $rparg:ident: $rpty:ty)* $(,)?) $(-> $rpret:ty)? $rpbody:block
            )* }
        }
        writes {
            required { $(
                $(#[$wrmeta:meta])*
                fn $wrname:ident(&mut self $(, $wrarg:ident: $wrty:ty)* $(,)?) -> $wrret:ty;
            )* }
            provided { $(
                $(#[$wpmeta:meta])*
                fn $wpname:ident(&mut self $(, $wparg:ident: $wpty:ty)* $(,)?) -> $wpret:ty $wpbody:block
            )* }
        }
        infallible_writes { $($infallible:tt)* }
    ) => {
        // A child module sees the caller's names through `use super::*` (so overrides and `$ty`
        // resolve exactly as at the call site, and the caller's imports count as used) plus the
        // trait's signature types; the anonymous const keeps the module name unique.
        const _: () = {
            mod __sace_delegated {
                use super::*;
                use $crate::store::delegate_prelude::*;
                $crate::__delegate_unless_overridden!($overridden);
                impl $crate::ObjectStore for $ty {
                    $($overrides)*
                    $( __sace_unless_overridden! { $rrname
                        fn $rrname(&self $(, $rrarg: $rrty)*) $(-> $rrret)? {
                            let $this = self;
                            ($inner).$rrname($($rrarg),*)
                        }
                    } )*
                    $( __sace_unless_overridden! { $rpname
                        fn $rpname(&self $(, $rparg: $rpty)*) $(-> $rpret)? {
                            let $this = self;
                            ($inner).$rpname($($rparg),*)
                        }
                    } )*
                    $( __sace_unless_overridden! { $wrname
                        fn $wrname(&mut self $(, _: $wrty)*) -> $wrret {
                            Err($refuse(stringify!($wrname)))
                        }
                    } )*
                    $( __sace_unless_overridden! { $wpname
                        fn $wpname(&mut self $(, _: $wpty)*) -> $wpret {
                            Err($refuse(stringify!($wpname)))
                        }
                    } )*
                }
            }
        };
    };
}

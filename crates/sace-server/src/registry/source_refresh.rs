//! Explicit refresh of a disk-backed source inventory and its native graph.

use super::adapters::{check_imported_config, effective_adapters, spawn_adapters_with_layout};
use super::import::{builtin_import_limit, sources::NativeSourceImport};
use super::{RegistryError, RepoRegistry, open_store};
use crate::events::RepoEvent;
use crate::repo_layout::RepoLayout;
use sace_engine::slice::{container_meta_eq, same_record};
use sace_engine::store::SnapshotDelta;
use sace_engine::{ObjectStore, StoreError, apply_overlay, check_branch_protection};
use sace_model::{BranchAction, Commit, CommitId, Snapshot};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

impl RepoRegistry {
    /// Import the registered folder's current sources as a child of the pinned native revision.
    pub(crate) fn refresh_native_sources(
        &self,
        repo_id: &str,
        ref_name: &str,
        agent_id: &str,
    ) -> Result<Option<CommitId>, RegistryError> {
        let entry = self
            .get_entry(repo_id)
            .ok_or_else(|| RegistryError::NotFound(repo_id.to_owned()))?;
        let store_error = |error: StoreError| RegistryError::Store {
            repo_id: repo_id.to_owned(),
            message: error.to_string(),
        };
        let root = entry.repo_root.as_deref().ok_or_else(|| {
            RegistryError::Adapter("repository has no local source folder".into())
        })?;
        if sace_git::git_show_prefix(root).is_some() {
            return Err(RegistryError::Adapter(
                "refresh expects a native source folder; use the Git sync command here".into(),
            ));
        }
        let mut store = open_store(&entry, self.config.store_cache_cap)?;
        let current = store.get_ref(ref_name).map_err(store_error)?;
        let parent = store.get_commit(&current).map_err(store_error)?;
        if !store.has_source_revision(&current).map_err(store_error)? {
            return Err(RegistryError::Adapter(format!(
                "revision {current} has no captured source baseline"
            )));
        }

        let expected_main = (ref_name != "main")
            .then(|| store.get_ref("main"))
            .transpose()
            .map_err(store_error)?;
        let rules_at = |snapshot: &str| {
            sace_sgp::SgpServer::load_repo_policy_at_snapshot(&store, snapshot, None)
                .map(|policy| policy.branch_protections)
                .map_err(RegistryError::Adapter)
        };
        let mut protections = rules_at(&parent.snapshot_id)?;
        if let Some(main_id) = &expected_main {
            let main = store.get_commit(main_id).map_err(store_error)?;
            protections.extend(rules_at(&main.snapshot_id)?);
        }
        check_branch_protection(&protections, ref_name, BranchAction::DirectWrite)
            .map_err(|error| RegistryError::Adapter(error.to_string()))?;
        let seq = parent
            .seq
            .checked_add(1)
            .ok_or_else(|| RegistryError::Adapter("source commit sequence exhausted".into()))?;
        let (imported, sources) = import_disk(root, effective_adapters(&entry, &self.config))?;
        let prior = store
            .get_snapshot_shared(&parent.snapshot_id)
            .map_err(store_error)?;
        let rewrite = NativeRewrite::compare(&prior, imported);
        drop(prior);
        let changed_symbols = rewrite.graph.symbols.keys().cloned().collect::<Vec<_>>();
        let commit_id = store
            .commit_source_census(
                ref_name,
                &parent,
                expected_main.as_deref(),
                sources.inputs(),
                |digest| rewrite.build(&parent, ref_name, seq, agent_id, digest),
            )
            .map_err(store_error)?;
        if let Some(id) = &commit_id {
            self.events
                .publish(repo_id, RepoEvent::commit(id, agent_id, changed_symbols));
        }
        Ok(commit_id)
    }
}

fn import_disk(
    root: &Path,
    adapters: &[(String, Vec<String>)],
) -> Result<(Snapshot, NativeSourceImport), RegistryError> {
    let mut sources = NativeSourceImport::capture(root).map_err(RegistryError::Adapter)?;
    let layout = RepoLayout::for_import(root).map_err(RegistryError::Adapter)?;
    let adapter = spawn_adapters_with_layout(adapters, Some(root), &layout)?;
    let links = sources.aliases().into_links();
    let imported = adapter
        .import_with_source_aliases(&root.to_string_lossy(), None, &links)
        .map_err(RegistryError::Adapter)?;
    check_imported_config(&layout, &imported)?;
    sources.verify_unchanged().map_err(RegistryError::Adapter)?;
    sources.classify(&imported, |path| {
        builtin_import_limit(&*adapter, adapters, path)
    });
    Ok((imported, sources))
}

struct NativeRewrite {
    graph: SnapshotDelta,
    prior: Snapshot,
}

impl NativeRewrite {
    fn compare(prior: &Snapshot, imported: Snapshot) -> Self {
        let graph = SnapshotDelta {
            deleted_containers: prior
                .containers
                .keys()
                .filter(|key| !imported.containers.contains_key(*key))
                .cloned()
                .collect(),
            containers: imported
                .containers
                .into_iter()
                .filter(|(id, after)| {
                    prior.containers.get(id).is_none_or(|before| {
                        before.members != after.members || !container_meta_eq(before, after)
                    })
                })
                .collect(),
            symbols: prior
                .live_symbols()
                .filter(|(id, _)| !imported.symbols.contains_key(*id))
                .map(|(id, before)| (id.clone(), before.deleted()))
                .chain(imported.symbols.iter().filter_map(|(id, after)| {
                    let before = prior.symbols.get(id);
                    if before.is_some_and(|before| {
                        same_record(before, after) && before.source_line == after.source_line
                    }) {
                        return None;
                    }
                    let mut incoming = after.clone();
                    if let Some(before) = before {
                        incoming.body_commit.clone_from(&before.body_commit);
                        incoming.meta_commit.clone_from(&before.meta_commit);
                    }
                    Some((id.clone(), incoming))
                }))
                .collect(),
        };
        let prior_symbols = graph
            .symbols
            .keys()
            .filter_map(|id| {
                prior
                    .symbols
                    .get(id)
                    .map(|before| (id.clone(), before.clone()))
            })
            .collect();
        Self {
            prior: Snapshot {
                symbols: prior_symbols,
                ..Snapshot::default()
            },
            graph,
        }
    }

    fn build(
        mut self,
        parent: &Commit,
        ref_name: &str,
        seq: u64,
        agent: &str,
        source_delta: Option<&str>,
    ) -> Option<(Commit, SnapshotDelta)> {
        if source_delta.is_none()
            && self.graph.symbols.is_empty()
            && self.graph.containers.is_empty()
            && self.graph.deleted_containers.is_empty()
        {
            return None;
        }
        let snapshot_id = sace_model::content_hash(&(
            "sace-native-source-refresh-v1",
            &parent.snapshot_id,
            ref_name,
            source_delta,
            &self.graph.symbols,
            &self.graph.containers,
            &self.graph.deleted_containers,
        ));
        let commit = Commit::new(
            vec![parent.commit_id.clone()],
            snapshot_id,
            agent,
            seq,
            self.graph.symbols.keys().cloned().collect(),
        )
        .with_meta(Some("refresh local source inventory".into()), None);
        self.prior.containers = self.graph.containers;
        let order_changes = self
            .prior
            .containers
            .keys()
            .cloned()
            .collect::<BTreeSet<_>>();
        let stamped = apply_overlay(
            &self.prior,
            &self.graph.symbols,
            &BTreeMap::new(),
            &order_changes,
            seq,
            Some(&commit.commit_id),
        );
        let Snapshot {
            symbols,
            containers,
            ..
        } = stamped;
        Some((
            commit,
            SnapshotDelta {
                symbols,
                containers,
                deleted_containers: self.graph.deleted_containers,
            },
        ))
    }
}

#[cfg(test)]
mod tests;

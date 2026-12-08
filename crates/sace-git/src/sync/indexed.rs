//! Reconciliation from pinned source facts and affected graph records.
use super::{
    GitChanges, Rewrite, SyncReport, changed_records, check_container_owners, commit_rewrite,
    detached_import_source, replaced_containers, restorable_provenance, retired_symbols,
    source_revision,
};
use crate::{GitBridgeError, GitRev, GitSourceInventory, TempWorktree, git_source_aliases};
use sace_engine::{
    IncrementalSemanticsPublication, IndexedImport, IndexedImportBaseline, IndexedImportSemantics,
    LanguageAdapter, ObjectStore,
};
use sace_model::{Commit, Snapshot};
use std::cell::{Cell, OnceCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy)]
pub(super) struct IndexedSync<'a> {
    pub repo: &'a Path,
    pub target_root: &'a Path,
    pub expected: &'a Commit,
    pub prefix: &'a str,
    pub graph_changes: &'a GitChanges,
}

fn source_key(sha: &str, prefix: &str) -> String {
    sace_model::content_hash(&("git-indexed-import/2", sha, prefix))
}

pub(super) fn inherit_semantics(
    store: &mut dyn ObjectStore,
    target: &str,
    before: &str,
    prefix: &str,
) {
    let result = store
        .inherit_incremental_semantics(&source_key(target, prefix), &source_key(before, prefix));
    if result.is_err() && crate::plumbing::phase_start().is_some() {
        eprintln!("[sace-indexed-sync] resolver cache inheritance failed");
    }
}

fn write_semantics(
    store: &mut dyn ObjectStore,
    target_source: &str,
    cache: IndexedImportSemantics,
) -> Result<(), sace_engine::StoreError> {
    let source = cache.source.as_deref().unwrap_or(target_source);
    if let Some(parent) = cache.parent_source {
        match cache.publication {
            IncrementalSemanticsPublication::RequireIdentical => store
                .record_incremental_semantics_delta(
                    source,
                    &parent,
                    &cache.adapter,
                    &cache.entries,
                ),
            IncrementalSemanticsPublication::KeepExisting => store
                .record_incremental_semantics_delta_if_missing(
                    source,
                    &parent,
                    &cache.adapter,
                    &cache.entries,
                ),
        }
    } else {
        let entries = cache
            .entries
            .into_iter()
            .filter_map(|(path, bytes)| bytes.map(|bytes| (path, bytes)))
            .collect();
        store.record_incremental_semantics(source, &cache.adapter, &entries)
    }
}

pub(super) fn source_policy_changed(changes: &GitChanges) -> bool {
    changes
        .added
        .iter()
        .chain(&changes.modified)
        .chain(&changes.deleted)
        .any(|path| {
            matches!(path.as_str(), ".saceignore" | "sace.toml")
                || Path::new(path)
                    .file_name()
                    .is_some_and(|name| name == ".gitattributes")
        })
}

pub(super) fn reconcile(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    request: IndexedSync<'_>,
    mut partial: Snapshot,
    mut report: SyncReport,
    target_inventory: Option<GitSourceInventory>,
) -> Result<Option<SyncReport>, GitBridgeError> {
    if source_policy_changed(request.graph_changes) {
        return Ok(None);
    }
    let expected = request.expected;
    let base = expected.snapshot_id.as_str();
    let deleted_paths: BTreeSet<_> = request.graph_changes.deleted.iter().cloned().collect();
    let mut replaced_paths = deleted_paths.clone();
    replaced_paths.extend(partial.containers.values().map(|c| c.path_meta.clone()));
    let mut replaced_ids: BTreeSet<_> = store
        .container_ids_for_paths_in_snapshot(base, &replaced_paths)?
        .into_values()
        .flatten()
        .collect();
    replaced_ids.extend(partial.containers.keys().cloned());
    let mut previous = store.get_container_slice(base, &replaced_ids)?;
    check_container_owners(&previous, &partial, request.graph_changes)?;
    let (replaced, removed) = replaced_containers(&previous, &partial, request.graph_changes);
    let retired = retired_symbols(&previous, &replaced, &partial);

    let before_source = source_key(&report.git_from, request.prefix);
    let target_source = source_key(&report.git_to, request.prefix);
    let baseline_checkout = OnceCell::<(PathBuf, TempWorktree)>::new();
    let baseline = || -> Result<IndexedImportBaseline, String> {
        if baseline_checkout.get().is_none() {
            let checkout = detached_import_source(request.repo, &report.git_from)
                .map_err(|error| error.to_string())?;
            let _ = baseline_checkout.set(checkout);
        }
        let (root, _) = baseline_checkout
            .get()
            .ok_or("baseline checkout did not open")?;
        let aliases = git_source_aliases(request.repo, &report.git_from, root)
            .map_err(|error| error.to_string())?
            .into_links();
        Ok(IndexedImportBaseline {
            root: root.clone(),
            aliases,
        })
    };
    let target = match target_inventory {
        Some(inventory) => inventory,
        None => GitSourceInventory::read(request.repo, &GitRev::new(&report.git_to)?)?,
    };
    let aliases =
        crate::source_inventory::inventory_aliases(&target, request.repo, request.target_root)?
            .into_links();
    let target_path_exists = target.path_lookup(request.repo)?;
    let changed_paths = report.reimported_files.iter().cloned().collect();
    let last_phase = Cell::new(crate::plumbing::phase_start());
    let trace = |message: &str| {
        if let Some(previous) = last_phase.replace(crate::plumbing::phase_start()) {
            eprintln!(
                "[sace-indexed-sync] {message} elapsed={}ms",
                previous.elapsed().as_millis()
            );
        }
    };
    let input = IndexedImport {
        store,
        base_snapshot: base,
        baseline: &baseline,
        target_root: request.target_root,
        target_path_exists: &target_path_exists,
        before_source: &before_source,
        target_source: &target_source,
        changed_paths: &changed_paths,
        removed_paths: &deleted_paths,
        replaced_container_ids: &replaced,
        aliases: &aliases,
        excluded_bridge_languages: &BTreeSet::new(),
        trace: last_phase.get().map::<&dyn Fn(&str), _>(|_| &trace),
    };
    let physical_symbols: BTreeSet<_> = partial.symbols.keys().cloned().collect();
    let Some(reconciled) = adapter
        .reconcile_indexed_import(&input, &mut partial)
        .map_err(GitBridgeError::Adapter)?
    else {
        return Ok(None);
    };
    trace("adapters reconciled");

    let extra_symbols = partial
        .symbols
        .keys()
        .filter(|id| !previous.symbols.contains_key(*id))
        .cloned()
        .collect();
    let extra_containers = partial
        .containers
        .keys()
        .filter(|id| !previous.containers.contains_key(*id))
        .cloned()
        .collect();
    previous
        .symbols
        .extend(store.get_symbols_in_snapshot(base, &extra_symbols)?);
    previous
        .containers
        .extend(store.get_containers_in_snapshot(base, &extra_containers)?);
    let (writes, containers) = changed_records(&previous, &partial, &retired);
    drop(partial);

    report.containers_written = containers.keys().cloned().collect();
    report.containers_removed.clone_from(&removed);
    report.symbols_written = writes.keys().cloned().collect();
    if writes.is_empty() && containers.is_empty() && removed.is_empty() {
        report.commit = source_revision::commit_source_revision(
            store,
            expected,
            &report.target_ref,
            &report.git_from,
            Some(&report.git_to),
            Some(request.prefix),
        )?;
    } else {
        let candidates: BTreeMap<_, _> = writes
            .iter()
            .filter(|(id, sv)| {
                physical_symbols.contains(*id)
                    && previous
                        .symbols
                        .get(*id)
                        .is_none_or(|old| old.version_hash != sv.version_hash)
            })
            .map(|(id, sv)| (id.clone(), sv.clone()))
            .collect();
        let restored = restorable_provenance(store, &candidates)?;
        let agent = format!("git-sync:{}", report.git_to);
        let commit = commit_rewrite(
            store,
            &Rewrite {
                target_ref: &report.target_ref,
                expected,
                previous: &previous,
                full_previous: false,
                writes: &writes,
                containers: &containers,
                removed_containers: &removed,
                restored: &restored,
                agent: &agent,
                message: None,
                git_sha: Some(&report.git_to),
                git_prefix: Some(request.prefix),
            },
        )?;
        report.provenance_restored = restored.into_keys().collect();
        report.commit = Some(commit);
    }
    if let Some(commit) = &report.commit {
        report.snapshot_id.clone_from(&commit.snapshot_id);
        report.head_commit_id.clone_from(&commit.commit_id);
    }
    trace("graph and Git cursor published");
    let mut cache_failed = false;
    for cache in reconciled.semantics {
        cache_failed |= write_semantics(store, &target_source, cache).is_err();
    }
    trace(if cache_failed {
        "resolver cache persistence failed"
    } else {
        "resolver cache persisted"
    });
    report.indexed_reconciliation = true;
    Ok(Some(report))
}

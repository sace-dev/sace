//! Reconcile a clean detached Git revision when the adapter cannot bound resolver impact.
//! Parse the target once and compare it against the prior graph in bounded record slices.

use super::{SyncReport, commit_rewrite, fresh_delta, restorable_provenance, source_revision};
use crate::{GitBridgeError, GitRev, GitSourceInventory};
use sace_engine::{LanguageAdapter, ObjectStore};
use sace_model::{Commit, Snapshot};
use std::path::Path;

pub(super) fn reconcile(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    (repo, import_root): (&Path, &Path),
    expected: &Commit,
    prefix: &str,
    mut report: SyncReport,
) -> Result<SyncReport, GitBridgeError> {
    let inventory = GitSourceInventory::read(repo, &GitRev::new(&report.git_to)?)?;
    let fresh = if inventory.entries.is_empty() {
        // Git does not materialize a registered directory with no tracked entries.
        Snapshot::default()
    } else {
        let aliases =
            crate::source_inventory::inventory_aliases(&inventory, repo, import_root)?.into_links();
        let paths = inventory.path_lookup(repo)?;
        sace_host::with_pinned_source_paths(paths, || {
            adapter.import_with_source_aliases(&import_root.to_string_lossy(), None, &aliases)
        })
        .map_err(GitBridgeError::Adapter)?
    };
    let fresh_delta::FreshDelta {
        previous,
        writes,
        containers,
        removed,
    } = fresh_delta::compare_fresh(store, &expected.snapshot_id, &fresh)?;
    drop(fresh);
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
            Some(prefix),
        )?;
        if let Some(commit) = &report.commit {
            report.head_commit_id.clone_from(&commit.commit_id);
        }
        return Ok(report);
    }
    let candidates = writes
        .iter()
        .filter(|(id, symbol)| {
            previous
                .symbols
                .get(*id)
                .is_none_or(|old| old.version_hash != symbol.version_hash)
        })
        .map(|(id, symbol)| (id.clone(), symbol.clone()))
        .collect();
    let restored = restorable_provenance(store, &candidates)?;
    let agent = format!("git-sync:{}", report.git_to);
    let commit = commit_rewrite(
        store,
        &super::Rewrite {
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
            git_prefix: Some(prefix),
        },
    )?;
    report.provenance_restored = restored.into_keys().collect();
    report.snapshot_id.clone_from(&commit.snapshot_id);
    report.head_commit_id.clone_from(&commit.commit_id);
    report.commit = Some(commit);
    Ok(report)
}

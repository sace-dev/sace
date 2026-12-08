//! Publish an imported graph rewrite without cloning the unchanged graph.

use crate::GitBridgeError;
use sace_engine::slice::{container_meta_eq, same_record};
use sace_engine::store::SnapshotDelta;
use sace_engine::{
    CommitPins, DeltaCommit, ExportProvenance, GitSyncLanding, ObjectStore, StoreError,
    apply_overlay,
};
use sace_model::{
    Commit, CommitId, Container, ContainerId, Snapshot, SnapshotId, SymbolId, SymbolVersion,
    content_hash,
};
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct Rewrite<'a> {
    pub target_ref: &'a str,
    pub expected: &'a Commit,
    /// Old records already available to the planner. Other rewritten IDs are read as needed.
    pub previous: &'a Snapshot,
    pub full_previous: bool,
    pub writes: &'a BTreeMap<SymbolId, SymbolVersion>,
    pub containers: &'a BTreeMap<ContainerId, Container>,
    pub removed_containers: &'a BTreeSet<ContainerId>,
    pub restored: &'a BTreeMap<SymbolId, ExportProvenance>,
    pub agent: &'a str,
    pub message: Option<String>,
    pub git_sha: Option<&'a str>,
    pub git_prefix: Option<&'a str>,
}

pub(super) fn commit_rewrite(
    store: &mut dyn ObjectStore,
    rewrite: &Rewrite<'_>,
) -> Result<Commit, GitBridgeError> {
    match publish_rewrite(store, rewrite, true) {
        Err(StoreError::SnapshotAddressConflict(_)) => publish_rewrite(store, rewrite, false),
        result => result,
    }
    .map_err(Into::into)
}

fn publish_rewrite(
    store: &mut dyn ObjectStore,
    rewrite: &Rewrite<'_>,
    allow_canonical_address: bool,
) -> Result<Commit, StoreError> {
    let mut parents = vec![rewrite.expected.commit_id.clone()];
    let mut next_seq = rewrite.expected.seq + 1;
    if rewrite.git_sha.is_some() {
        for parent in landed_export_commits(store, rewrite)? {
            next_seq = next_seq.max(parent.seq + 1);
            parents.push(parent.commit_id);
        }
    }
    let base = previous_records(store, rewrite)?;
    let touched = rewrite.containers.keys().cloned().collect();
    let provisional = overlay(rewrite, &base, &touched, next_seq, None);
    let empty = provisional.symbols.is_empty()
        && provisional.containers.is_empty()
        && provisional.deleted_containers.is_empty();
    let (snapshot_id, may_share) = if empty {
        (rewrite.expected.snapshot_id.clone(), true)
    } else if allow_canonical_address
        && rewrite.git_sha.is_some()
        && roots_changed(&provisional, &base, rewrite.previous)
        && let Some(id) = unused_canonical_address(store, rewrite, &provisional)?
    {
        (id, false)
    } else {
        // The legacy hash excludes refs, source positions and provenance. Allocate a payload
        // address when the rewrite keeps all canonical roots or that address already exists.
        (addressed_delta(rewrite, &parents, &provisional), true)
    };
    let commit = Commit::new(
        parents,
        snapshot_id,
        rewrite.agent,
        next_seq,
        rewrite.writes.keys().cloned().collect(),
    )
    .with_meta(rewrite.message.clone(), None);

    if may_share && store.has_snapshot(&commit.snapshot_id) {
        store.put_commit(commit.clone())?;
        move_ref(store, rewrite, &commit)?;
        return Ok(commit);
    }

    drop(provisional);
    let mut delta = overlay(rewrite, &base, &touched, next_seq, Some(&commit.commit_id));
    for (id, prov) in rewrite.restored {
        if let Some(symbol) = delta.symbols.get_mut(id) {
            symbol.body_commit.clone_from(&prov.body_commit);
            symbol.meta_commit.clone_from(&prov.meta_commit);
            symbol.last_commit.clone_from(&prov.last_commit);
        }
    }
    persist_rewrite(store, rewrite, &commit, delta)?;
    Ok(commit)
}

fn previous_records(
    store: &dyn ObjectStore,
    rewrite: &Rewrite<'_>,
) -> Result<Snapshot, StoreError> {
    let mut symbols: BTreeMap<_, _> = rewrite
        .writes
        .keys()
        .filter_map(|id| rewrite.previous.symbols.get_key_value(id))
        .map(|(id, symbol)| (id.clone(), symbol.clone()))
        .collect();
    if !rewrite.full_previous {
        let missing = rewrite
            .writes
            .keys()
            .filter(|id| !symbols.contains_key(*id))
            .cloned()
            .collect::<BTreeSet<_>>();
        if !missing.is_empty() {
            symbols.extend(store.get_symbols_in_snapshot(&rewrite.expected.snapshot_id, &missing)?);
        }
    }
    Ok(Snapshot {
        symbols,
        containers: rewrite.containers.clone(),
        ..Snapshot::default()
    })
}

fn unused_canonical_address(
    store: &dyn ObjectStore,
    rewrite: &Rewrite<'_>,
    delta: &SnapshotDelta,
) -> Result<Option<SnapshotId>, StoreError> {
    let id = if !store.supports_delta_commit() && rewrite.full_previous {
        let mut full = full_rewrite(store, rewrite, delta.clone())?;
        full.compute_id();
        full.snapshot_id
    } else {
        store.snapshot_id_with_delta(&rewrite.expected.snapshot_id, delta)?
    };
    Ok((!store.has_snapshot(&id)).then_some(id))
}

fn full_rewrite(
    store: &dyn ObjectStore,
    rewrite: &Rewrite<'_>,
    delta: SnapshotDelta,
) -> Result<Snapshot, StoreError> {
    let mut snapshot = if rewrite.full_previous {
        rewrite.previous.clone()
    } else {
        store.get_snapshot(&rewrite.expected.snapshot_id)?
    };
    snapshot.symbols.extend(delta.symbols);
    snapshot.containers.extend(delta.containers);
    for id in delta.deleted_containers {
        snapshot.containers.remove(&id);
    }
    Ok(snapshot)
}

fn persist_rewrite(
    store: &mut dyn ObjectStore,
    rewrite: &Rewrite<'_>,
    commit: &Commit,
    delta: SnapshotDelta,
) -> Result<(), StoreError> {
    if store.supports_delta_commit() {
        let landing = DeltaCommit {
            ref_name: rewrite.target_ref,
            expected_parent_commit: &rewrite.expected.commit_id,
            parent_snapshot_id: &rewrite.expected.snapshot_id,
            new_snapshot_id: &commit.snapshot_id,
            commit,
            delta_symbols: &delta.symbols,
            delta_containers: &delta.containers,
            deleted_containers: &delta.deleted_containers,
            pins: CommitPins::NONE,
        };
        if let Some(sha) = rewrite.git_sha {
            if let Some(prefix) = rewrite.git_prefix {
                store.commit_git_sync_with_checkout(
                    GitSyncLanding::Delta(landing),
                    sha,
                    Some(prefix),
                )?;
            } else {
                store.commit_git_sync(GitSyncLanding::Delta(landing), sha)?;
            }
        } else {
            store.commit_delta_full(landing)?;
        }
    } else {
        let mut snapshot = full_rewrite(store, rewrite, delta)?;
        snapshot.snapshot_id.clone_from(&commit.snapshot_id);
        store.put_snapshot(snapshot)?;
        store.put_commit(commit.clone())?;
        move_ref(store, rewrite, commit)?;
    }
    Ok(())
}

fn overlay(
    rewrite: &Rewrite<'_>,
    base: &Snapshot,
    touched: &BTreeSet<ContainerId>,
    seq: u64,
    stamp: Option<&str>,
) -> SnapshotDelta {
    let mut snapshot = apply_overlay(base, rewrite.writes, &BTreeMap::new(), touched, seq, stamp);
    if let Some(stamp) = stamp {
        for (id, symbol) in &mut snapshot.symbols {
            if let Some(previous) = base.symbols.get(id) {
                // An imported record has no lineage. Keep the old stamps for fields
                // that apply_overlay did not assign to this commit.
                if symbol.body_commit != stamp {
                    symbol.body_commit.clone_from(&previous.body_commit);
                }
                if symbol.meta_commit != stamp {
                    symbol.meta_commit.clone_from(&previous.meta_commit);
                }
            }
        }
    }
    SnapshotDelta {
        symbols: snapshot.symbols,
        containers: snapshot.containers,
        deleted_containers: rewrite.removed_containers.clone(),
    }
}

fn roots_changed(delta: &SnapshotDelta, previous_symbols: &Snapshot, previous: &Snapshot) -> bool {
    !delta.deleted_containers.is_empty()
        || delta.symbols.iter().any(|(id, sv)| {
            previous_symbols
                .symbols
                .get(id)
                .is_none_or(|old| old.version_hash != sv.version_hash)
        })
        || delta.containers.iter().any(|(id, ctr)| {
            previous
                .containers
                .get(id)
                .is_none_or(|old| old.container_hash != ctr.container_hash)
        })
}

fn addressed_delta(rewrite: &Rewrite<'_>, parents: &[CommitId], delta: &SnapshotDelta) -> String {
    let records = delta
        .symbols
        .iter()
        .map(|(id, symbol)| (id, content_hash(symbol)))
        .collect::<Vec<_>>();
    content_hash(&(
        "git-rewrite-snapshot-v1",
        parents,
        &rewrite.expected.snapshot_id,
        rewrite.agent,
        &rewrite.message,
        records,
        &delta.containers,
        &delta.deleted_containers,
        rewrite.restored,
    ))
}

fn move_ref(
    store: &mut dyn ObjectStore,
    rewrite: &Rewrite<'_>,
    commit: &Commit,
) -> Result<(), StoreError> {
    if let Some(sha) = rewrite.git_sha {
        let landing = GitSyncLanding::Ref {
            ref_name: rewrite.target_ref,
            expected: Some(&rewrite.expected.commit_id),
            commit_id: &commit.commit_id,
        };
        if let Some(prefix) = rewrite.git_prefix {
            store.commit_git_sync_with_checkout(landing, sha, Some(prefix))?;
        } else {
            store.commit_git_sync(landing, sha)?;
        }
    } else {
        store.cas_ref(
            rewrite.target_ref,
            Some(&rewrite.expected.commit_id),
            commit.commit_id.clone(),
        )?;
    }
    Ok(())
}
/// Compare projected records, ignoring version counters and provenance. A dead symbol and
/// an absent symbol both project as an absence.
fn export_delta_is_present(
    store: &dyn ObjectStore,
    rewrite: &Rewrite<'_>,
    base: &Snapshot,
    exported: &Snapshot,
) -> Result<bool, StoreError> {
    fn same_symbol(a: Option<&SymbolVersion>, b: Option<&SymbolVersion>) -> bool {
        match (a.filter(|sv| sv.alive), b.filter(|sv| sv.alive)) {
            (Some(a), Some(b)) => same_record(a, b),
            (None, None) => true,
            _ => false,
        }
    }

    fn same_container(a: Option<&Container>, b: Option<&Container>) -> bool {
        match (a, b) {
            (Some(a), Some(b)) => a.members == b.members && container_meta_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }

    let changed_symbols: BTreeSet<_> = base
        .symbols
        .keys()
        .chain(exported.symbols.keys())
        .filter(|id| !same_symbol(base.symbols.get(*id), exported.symbols.get(*id)))
        .collect();
    let changed_containers: BTreeSet<_> = base
        .containers
        .keys()
        .chain(exported.containers.keys())
        .filter(|id| !same_container(base.containers.get(*id), exported.containers.get(*id)))
        .collect();
    let mut extra_symbols = BTreeMap::new();
    let mut extra_containers = BTreeMap::new();
    if !rewrite.full_previous {
        let symbols = changed_symbols
            .iter()
            .filter(|id| {
                !rewrite.writes.contains_key(**id) && !rewrite.previous.symbols.contains_key(**id)
            })
            .map(|&id| id.clone())
            .collect::<BTreeSet<_>>();
        let containers = changed_containers
            .iter()
            .filter(|id| {
                !rewrite.containers.contains_key(**id)
                    && !rewrite.removed_containers.contains(**id)
                    && !rewrite.previous.containers.contains_key(**id)
            })
            .map(|&id| id.clone())
            .collect::<BTreeSet<_>>();
        if !symbols.is_empty() {
            extra_symbols =
                store.get_symbols_in_snapshot(&rewrite.expected.snapshot_id, &symbols)?;
        }
        if !containers.is_empty() {
            extra_containers =
                store.get_containers_in_snapshot(&rewrite.expected.snapshot_id, &containers)?;
        }
    }

    Ok(changed_symbols.into_iter().all(|id| {
        let result = rewrite.writes.get(id).map(|sv| {
            let mut canonical = sv.clone();
            canonical.rehash();
            canonical
        });
        let incoming = result
            .as_ref()
            .or_else(|| rewrite.previous.symbols.get(id))
            .or_else(|| extra_symbols.get(id));
        same_symbol(incoming, exported.symbols.get(id))
    }) && changed_containers.into_iter().all(|id| {
        let incoming = if rewrite.removed_containers.contains(id) {
            None
        } else {
            rewrite
                .containers
                .get(id)
                .or_else(|| rewrite.previous.containers.get(id))
                .or_else(|| extra_containers.get(id))
        };
        same_container(incoming, exported.containers.get(id))
    }))
}

/// A matching symbol receipt identifies a possible export, including older exports without
/// branch metadata. Link a commit only if the incoming snapshot covers its full delta from
/// the fork, so a selected export or a reviewer edit cannot mark missing work as merged.
///
/// When the store bounds the fork -> tip delta ([`ObjectStore::changed_containers_between`]),
/// only those containers and their live members are read from both ends, never two full
/// snapshots per candidate tip (#220 M8). This relies on the bound covering the container of
/// every symbol or container RECORD that differs between fork and tip (refs included), as
/// `SqliteStore`'s delta-chain walk does: records outside it are then identical at both ends
/// and pass [`export_delta_is_present`] trivially. Stores that cannot bound the delta keep the
/// full-snapshot comparison.
fn landed_export_commits(
    store: &dyn ObjectStore,
    rewrite: &Rewrite<'_>,
) -> Result<Vec<Commit>, StoreError> {
    if rewrite.restored.is_empty() {
        return Ok(Vec::new());
    }
    let existing = store.ancestors(&rewrite.expected.commit_id)?;
    let origins: BTreeSet<CommitId> = rewrite
        .restored
        .values()
        .map(|prov| &prov.last_commit)
        .filter(|id| !existing.contains(*id))
        .cloned()
        .collect();
    if origins.is_empty() {
        return Ok(Vec::new());
    }

    let mut candidates = origins.clone();
    candidates.extend(store.list_refs().into_values());
    let mut landed = BTreeMap::new();
    for id in candidates.difference(&existing) {
        let ancestry = store.ancestors(id)?;
        if ancestry.is_disjoint(&origins) {
            continue;
        }
        let tip = store.get_commit(id)?;
        let base = ancestry
            .intersection(&existing)
            .map(|cid| store.get_commit(cid))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .max_by(|a, b| (a.seq, &a.commit_id).cmp(&(b.seq, &b.commit_id)));
        let Some(base) = base else {
            continue;
        };
        let missing_is_none = |loaded: Result<Snapshot, StoreError>| match loaded {
            Ok(snap) => Ok(Some(snap)),
            Err(StoreError::SnapshotNotFound(_)) => Ok(None),
            Err(err) => Err(err),
        };
        let pair = match store.changed_containers_between(&base.snapshot_id, &tip.snapshot_id)? {
            Some(changed) => (
                missing_is_none(store.get_container_slice(&base.snapshot_id, &changed))?,
                missing_is_none(store.get_container_slice(&tip.snapshot_id, &changed))?,
            ),
            None => (
                missing_is_none(store.get_snapshot(&base.snapshot_id))?,
                missing_is_none(store.get_snapshot(&tip.snapshot_id))?,
            ),
        };
        let (Some(base), Some(exported)) = pair else {
            continue;
        };
        if export_delta_is_present(store, rewrite, &base, &exported)? {
            landed.insert(id.clone(), (tip, ancestry));
        }
    }
    Ok(landed
        .iter()
        .filter(|(id, _)| {
            !landed
                .iter()
                .any(|(other, (_, ancestry))| other != *id && ancestry.contains(*id))
        })
        .map(|(_, (tip, _))| tip.clone())
        .collect())
}

#[cfg(test)]
mod tests;

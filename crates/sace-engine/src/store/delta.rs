use super::{CommitPins, DeltaCommit, GitSyncLanding, ObjectStore, StoreError};
use sace_model::{Commit, Container, ContainerId, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// The exact record-level difference `base -> next` of two full snapshots, in the shape
/// [`ObjectStore::commit_delta_full`] lands (see [`snapshot_delta`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotDelta {
    /// Every symbol of `next` that is new or whose record differs (whole-record `!=`, so fields
    /// outside `version_hash` such as `source_line` count too).
    pub symbols: BTreeMap<SymbolId, SymbolVersion>,
    /// Every container of `next` that is new or whose record differs.
    pub containers: BTreeMap<ContainerId, Container>,
    /// Containers of `base` absent from `next`.
    pub deleted_containers: BTreeSet<ContainerId>,
}

/// The [`SnapshotDelta`] turning `base` into `next`, or `None` when `next` drops a symbol record
/// of `base` outright (a delta can only upsert symbols; deletion is an `alive = false` record).
pub fn snapshot_delta(base: &Snapshot, next: &Snapshot) -> Option<SnapshotDelta> {
    if base
        .symbols
        .keys()
        .any(|sid| !next.symbols.contains_key(sid))
    {
        return None;
    }
    let symbols = next
        .symbols
        .iter()
        .filter(|(sid, sv)| base.symbols.get(*sid) != Some(*sv))
        .map(|(sid, sv)| (sid.clone(), sv.clone()))
        .collect();
    let containers = next
        .containers
        .iter()
        .filter(|(cid, c)| base.containers.get(*cid) != Some(*c))
        .map(|(cid, c)| (cid.clone(), c.clone()))
        .collect();
    let deleted_containers = base
        .containers
        .keys()
        .filter(|cid| !next.containers.contains_key(*cid))
        .cloned()
        .collect();
    Some(SnapshotDelta {
        symbols,
        containers,
        deleted_containers,
    })
}

/// Persist the full snapshot `next` as the snapshot of `commit` and advance `ref_name` from
/// `head` (`(commit, its snapshot)`; `None` = the ref must not exist yet) to `commit`.
///
/// On a store with O(k) delta commits this lands ONLY [`snapshot_delta`]`(head_snap, next)`
/// through [`ObjectStore::commit_delta_full`], so the materialized HEAD indexes advance in
/// `O(k)` instead of being rebuilt over every symbol by a full-snapshot `cas_ref`. The snapshot
/// keeps `next`'s content-hash id, so the stored snapshot, the commit (and its id) and every
/// HEAD query are identical to the legacy `put_snapshot` + `put_commit` + `cas_ref` path. That
/// path is still taken when the store has no delta commits, there is no head, `next` already
/// exists (e.g. a fast-forward merge onto an indexed branch snapshot, which `cas_ref` shares in
/// `O(1)`), or `next` drops a symbol record. Returns the persisted commit.
///
/// # Errors
/// Any store error; a lost ref race is `StoreError::CasFailed` and moves no ref.
pub fn commit_snapshot_onto(
    store: &mut dyn ObjectStore,
    ref_name: &str,
    head: Option<(&Commit, &Snapshot)>,
    next: Snapshot,
    commit: Commit,
) -> Result<Commit, StoreError> {
    commit_snapshot_onto_recording_git(store, ref_name, head, next, commit, None)
}

/// [`commit_snapshot_onto`] that, given `git_sha`, lands through
/// [`ObjectStore::commit_git_sync`]: the ref move, `git_sha -> commit` and the Git cursor of
/// `ref_name` become visible together (#246), never through a separate recovery record.
///
/// # Errors
///
/// Exactly those of [`commit_snapshot_onto`] and [`ObjectStore::commit_git_sync`].
pub fn commit_snapshot_onto_recording_git(
    store: &mut dyn ObjectStore,
    ref_name: &str,
    head: Option<(&Commit, &Snapshot)>,
    next: Snapshot,
    commit: Commit,
    git_sha: Option<&str>,
) -> Result<Commit, StoreError> {
    if let Some((head_commit, head_snap)) = head
        && store.supports_delta_commit()
        && !next.snapshot_id.is_empty()
        && head_snap.snapshot_id == head_commit.snapshot_id
        && !store.has_snapshot(&next.snapshot_id)
        && let Some(delta) = snapshot_delta(head_snap, &next)
    {
        let commit = Commit {
            snapshot_id: next.snapshot_id.clone(),
            ..commit
        };
        let delta_commit = DeltaCommit {
            ref_name,
            expected_parent_commit: &head_commit.commit_id,
            parent_snapshot_id: &head_snap.snapshot_id,
            new_snapshot_id: &next.snapshot_id,
            commit: &commit,
            delta_symbols: &delta.symbols,
            delta_containers: &delta.containers,
            deleted_containers: &delta.deleted_containers,
            pins: CommitPins::NONE,
        };
        match git_sha {
            Some(sha) => store.commit_git_sync(GitSyncLanding::Delta(delta_commit), sha)?,
            None => store.commit_delta_full(delta_commit)?,
        };
        return Ok(commit);
    }
    let snapshot_id = store.put_snapshot(next)?;
    let commit = Commit {
        snapshot_id,
        ..commit
    };
    let cid = store.put_commit(commit.clone())?;
    let expected = head.map(|(c, _)| c.commit_id.as_str());
    match git_sha {
        Some(sha) => {
            store.commit_git_sync(
                GitSyncLanding::Ref {
                    ref_name,
                    expected,
                    commit_id: &cid,
                },
                sha,
            )?;
        }
        None => store.cas_ref(ref_name, expected, cid)?,
    }
    Ok(commit)
}

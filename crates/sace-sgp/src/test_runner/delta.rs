//! Projection mode and delta-materialization planner for `run_tests`.

use super::{FULL_PROJECTION_MAX_CONTAINERS, LoadSet};
use sace_engine::ObjectStore;
use sace_engine::slice::text_changed_containers;
use sace_host::SOURCE_ENCODINGS_PATH;
use sace_model::{ContainerId, Snapshot};
use std::collections::BTreeSet;

/// How much of the snapshot to project (`run_tests` `projection` parameter).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectionMode {
    /// `full` up to [`FULL_PROJECTION_MAX_CONTAINERS`] containers, else `delta`.
    Auto,
    /// Project every container of the snapshot.
    Full,
    /// Project only containers that differ from the imported root snapshot (plus a staged tx's
    /// touched containers and their callers); everything else comes from `repo_root`.
    Delta,
}

impl ProjectionMode {
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw {
            None | Some("auto") => Ok(Self::Auto),
            Some("full") => Ok(Self::Full),
            Some("delta") => Ok(Self::Delta),
            Some(other) => Err(format!(
                "unknown projection `{other}` (expected auto | full | delta)"
            )),
        }
    }
}

/// What to project into the workspace.
#[derive(Debug, Clone)]
pub struct Materialization {
    /// Snapshot (full, or an `O(k)` closure) holding every container to project.
    pub snapshot: Snapshot,
    /// Containers to project (`None`: every container of `snapshot`).
    pub project: Option<BTreeSet<ContainerId>>,
    /// Relative files of `repo_root` the snapshot deleted (left out of the overlay).
    pub deleted_paths: BTreeSet<String>,
    /// Every source file path of the snapshot: their directories are mirrored (never symlinked)
    /// and their untouched files hard-linked.
    pub source_paths: BTreeSet<String>,
    /// What the command loads, which a delta workspace holds as real files too.
    pub load: LoadSet,
    pub delta: bool,
    /// Why the planner picked this mode when it differs from the request (e.g. `delta`
    /// requested but the imported root snapshot was garbage-collected).
    pub note: Option<String>,
}

impl Materialization {
    /// Every container of `snapshot` (`full` mode); `reference_paths` absent from it were deleted.
    pub fn full(snapshot: Snapshot, reference_paths: &BTreeSet<String>) -> Self {
        let live: BTreeSet<String> = snapshot
            .containers
            .values()
            .map(|c| c.path_meta.clone())
            .collect();
        Self {
            deleted_paths: reference_paths.difference(&live).cloned().collect(),
            source_paths: live,
            snapshot,
            project: None,
            load: LoadSet::default(),
            delta: false,
            note: None,
        }
    }
}

/// Whether a run over `snapshot_id` uses delta projection.
pub fn use_delta(
    store: &dyn ObjectStore,
    snapshot_id: &str,
    mode: ProjectionMode,
    has_repo_root: bool,
) -> Result<bool, String> {
    Ok(match mode {
        _ if !has_repo_root => false,
        ProjectionMode::Full => false,
        ProjectionMode::Delta => true,
        ProjectionMode::Auto => {
            store
                .container_count_in_snapshot(snapshot_id)
                .map_err(|e| e.to_string())?
                > FULL_PROJECTION_MAX_CONTAINERS
        }
    })
}

/// Snapshot of the root (imported) ancestor of `commit_id`: what `repo_root` holds on disk.
pub fn root_snapshot_of(store: &dyn ObjectStore, commit_id: &str) -> Option<String> {
    let ancestors = store.ancestors(commit_id).ok()?;
    ancestors.iter().find_map(|a| {
        store
            .get_commit(a)
            .ok()
            .filter(|c| c.parents.is_empty())
            .map(|c| c.snapshot_id)
    })
}

/// Delta plan: containers differing between `disk_snapshot` (what `repo_root` holds) and
/// `snapshot_id` (O(k) via `ObjectStore::changed_containers_between`, else a full-snapshot diff),
/// plus `extra`; `load` materializes the projected snapshot for that seed set. `Ok(None)` when
/// the disk reference snapshot no longer exists (e.g. reclaimed by `gc_sweep`): callers then
/// fall back to a full projection.
pub fn plan_delta(
    store: &dyn ObjectStore,
    disk_snapshot: &str,
    snapshot_id: &str,
    extra: BTreeSet<ContainerId>,
    load: &dyn Fn(&BTreeSet<ContainerId>) -> Result<Snapshot, String>,
) -> Result<Option<Materialization>, String> {
    if !store.has_snapshot(disk_snapshot) {
        return Ok(None);
    }
    let changed = store
        .changed_containers_between(disk_snapshot, snapshot_id)
        .map_err(|e| e.to_string())?;
    let mut seeds = if let Some(changed) = changed {
        changed
    } else {
        let disk = store
            .get_snapshot(disk_snapshot)
            .map_err(|e| e.to_string())?;
        let now = store.get_snapshot(snapshot_id).map_err(|e| e.to_string())?;
        text_changed_containers(&disk, &now)
    };
    seeds.extend(extra);
    if let Some(config) = store
        .find_container_by_path_in_snapshot(snapshot_id, SOURCE_ENCODINGS_PATH)
        .map_err(|error| error.to_string())?
    {
        seeds.insert(config);
    }
    let snapshot = load(&seeds)?;
    let project: BTreeSet<ContainerId> = seeds
        .iter()
        .filter(|c| snapshot.containers.contains_key(*c))
        .cloned()
        .collect();
    let projected_paths: BTreeSet<&str> = project
        .iter()
        .filter_map(|c| snapshot.containers.get(c))
        .map(|c| c.path_meta.as_str())
        .collect();
    let mut deleted_paths = BTreeSet::new();
    for (cid, disk_ctr) in store
        .get_containers_in_snapshot(disk_snapshot, &seeds)
        .map_err(|e| e.to_string())?
    {
        let moved_or_gone = snapshot
            .containers
            .get(&cid)
            .is_none_or(|now| now.path_meta != disk_ctr.path_meta);
        if moved_or_gone && !projected_paths.contains(disk_ctr.path_meta.as_str()) {
            deleted_paths.insert(disk_ctr.path_meta);
        }
    }
    let mut source_paths = store
        .container_paths_in_snapshot(snapshot_id)
        .map_err(|e| e.to_string())?;
    source_paths.extend(projected_paths.iter().map(|p| (*p).to_string()));
    Ok(Some(Materialization {
        snapshot,
        project: Some(project),
        deleted_paths,
        source_paths,
        load: LoadSet::default(),
        delta: true,
        note: None,
    }))
}

/// Note attached to a full-projection fallback of a requested / automatic delta run.
pub const DELTA_FALLBACK_NOTE: &str = "delta projection unavailable: the imported root snapshot (what repo_root holds) was garbage-collected; projected every container instead";

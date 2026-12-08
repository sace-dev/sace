//! Closure slices of snapshots too large to load whole: every path is known from the start,
//! but only the containers a closure walk reaches are read from the store.

use super::ClosureDigest;
use super::ModuleScans;
use sace_engine::ObjectStore;
use sace_model::{Container, ContainerId, Snapshot};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Container id prefix of a path whose contents have not been loaded.
const UNLOADED_PREFIX: &str = "unloaded:";

/// Whether `id` stands for a path whose contents the store could not load.
pub(crate) fn is_unloaded(id: &str) -> bool {
    id.starts_with(UNLOADED_PREFIX)
}

/// Whether `path` is a TypeScript config, whose `paths` aliases steer module resolution from
/// anywhere in the repository.
pub(super) fn is_tsconfig(path: &str) -> bool {
    let name = path.rsplit_once('/').map_or(path, |(_, name)| name);
    name.starts_with("tsconfig")
        && Path::new(name)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

/// Grow `slice` until it holds every TypeScript config and `members` (a closure walk) reaches no
/// unloaded path: `load` reads the containers at the given paths with what they reference.
pub(crate) fn load_closure_slice(
    mut slice: Snapshot,
    paths: &BTreeSet<String>,
    load: &dyn Fn(&BTreeSet<String>) -> Result<Snapshot, String>,
    mut members: impl FnMut(&Snapshot) -> BTreeSet<ContainerId>,
) -> Result<Snapshot, String> {
    let loaded: BTreeSet<String> = slice
        .containers
        .values()
        .map(|c| c.path_meta.clone())
        .collect();
    for path in paths.difference(&loaded) {
        let id = format!("{UNLOADED_PREFIX}{path}");
        let stub = Container::new(id.clone(), "unloaded", "file", path.clone(), false);
        slice.containers.insert(id, stub);
    }
    let mut wanted: BTreeSet<String> = paths
        .difference(&loaded)
        .filter(|path| is_tsconfig(path))
        .cloned()
        .collect();
    loop {
        if wanted.is_empty() {
            wanted = members(&slice)
                .iter()
                .filter_map(|id| id.strip_prefix(UNLOADED_PREFIX))
                .map(str::to_owned)
                .collect();
        }
        if wanted.is_empty() {
            return Ok(slice);
        }
        let part = load(&std::mem::take(&mut wanted))?;
        let mut progressed = false;
        for (id, container) in part.containers {
            let stub = format!("{UNLOADED_PREFIX}{}", container.path_meta);
            progressed |= slice.containers.remove(&stub).is_some();
            slice.containers.insert(id, container);
        }
        slice.symbols.extend(part.symbols);
        // A path the store cannot load stays a stub, which `is_fully_loaded` rejects.
        if !progressed {
            return Ok(slice);
        }
    }
}

/// The containers at `paths` in `snapshot_id`.
pub(crate) fn container_ids_at(
    store: &dyn ObjectStore,
    snapshot_id: &str,
    paths: &BTreeSet<String>,
) -> Result<BTreeSet<ContainerId>, String> {
    let mut ids = BTreeSet::new();
    for path in paths {
        ids.extend(
            store
                .find_container_by_path_in_snapshot(snapshot_id, path)
                .map_err(|e| e.to_string())?,
        );
    }
    Ok(ids)
}

/// The containers at `paths` in `snapshot_id`, with everything they reference.
pub(crate) fn load_paths(
    store: &dyn ObjectStore,
    snapshot_id: &str,
    paths: &BTreeSet<String>,
) -> Result<Snapshot, String> {
    let ids = container_ids_at(store, snapshot_id, paths)?;
    store
        .get_closure_snapshot(snapshot_id, &ids)
        .map_err(|e| e.to_string())
}

/// The slice of a committed snapshot holding the closure of a scoped Vitest command; `None`
/// for any other command.
// @sace-calls scoped_vitest_members
pub(crate) fn vitest_slice(
    store: &dyn ObjectStore,
    snapshot_id: &str,
    repo_root: Option<&Path>,
    command: &str,
    args: &[String],
) -> Result<Option<Snapshot>, String> {
    if !matches!(
        ClosureDigest::parse_scoped_path_cache_key(command, args),
        Some(("vitest", ..))
    ) {
        return Ok(None);
    }
    let paths = store
        .container_paths_in_snapshot(snapshot_id)
        .map_err(|e| e.to_string())?;
    let empty = Snapshot {
        snapshot_id: snapshot_id.to_string(),
        containers: BTreeMap::new(),
        symbols: BTreeMap::new(),
    };
    let mut scans = ModuleScans::default();
    load_closure_slice(
        empty,
        &paths,
        &|wanted| load_paths(store, snapshot_id, wanted),
        |slice| {
            ClosureDigest::scoped_vitest_members(slice, repo_root, command, args, &mut scans)
                .unwrap_or_default()
        },
    )
    .map(Some)
}

/// Whether `digest` hashes only loaded containers.
pub(crate) fn is_fully_loaded(digest: &ClosureDigest) -> bool {
    match digest {
        ClosureDigest::FullSnapshot { .. } => true,
        ClosureDigest::Scoped { containers, .. } => !containers
            .iter()
            .any(|c| c.container_id.starts_with(UNLOADED_PREFIX)),
    }
}

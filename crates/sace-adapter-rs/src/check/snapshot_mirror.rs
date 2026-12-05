use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::model::sha256_hex;
use crate::project::Projection;

use super::engines::manifest_cache_key;
use super::manifest::PackageScope;
use super::mirror::{mirror_base_files, mirror_file, walk_tree, write_if_changed};
use super::state::CheckState;

pub(super) struct SnapshotMirror {
    pub(super) root: PathBuf,
    pub(super) _lock: fs::File,
}

pub(super) struct SnapshotMirrorFiles {
    pub(super) source_root: PathBuf,
    pub(super) build_inputs_key: String,
    pub(super) manifest_dirs: BTreeSet<String>,
    pub(super) projected_pkg_dirs: BTreeSet<String>,
    pub(super) overlays: BTreeMap<String, Option<String>>,
}

pub(super) fn is_cargo_manifest(path: &str) -> bool {
    path.rsplit('/').next() == Some("Cargo.toml")
}

/// Repo-relative package directory of a `Cargo.toml` path (`""` for the repo root).
pub(super) fn manifest_parent_dir(path: &str) -> String {
    path.rsplit_once('/')
        .map_or_else(String::new, |(dir, _)| dir.to_string())
}

/// Deepest directory in `manifest_dirs` containing `path`.
pub(super) fn enclosing_manifest_dir<'a>(
    path: &str,
    manifest_dirs: &'a BTreeSet<String>,
) -> Option<&'a str> {
    manifest_dirs
        .iter()
        .filter(|dir| {
            dir.is_empty()
                || path
                    .strip_prefix(dir.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
        .max_by_key(|dir| dir.len())
        .map(String::as_str)
}

/// Partition the live snapshot overlay into `(manifest_dirs, projected_pkg_dirs)`: every
/// package manifest directory present in the snapshot, and the subset that already has at least
/// one projected `.rs` source in the snapshot.
pub(super) fn snapshot_package_scope(
    overlay: &BTreeMap<String, Option<String>>,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let manifest_dirs: BTreeSet<String> = overlay
        .iter()
        .filter(|(path, hash)| hash.is_some() && is_cargo_manifest(path))
        .map(|(path, _)| manifest_parent_dir(path))
        .collect();
    let projected_pkg_dirs: BTreeSet<String> = overlay
        .iter()
        .filter(|(path, hash)| {
            hash.is_some()
                && Path::new(path)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
        })
        .filter_map(|(path, _)| enclosing_manifest_dir(path, &manifest_dirs))
        .map(str::to_owned)
        .collect();
    (manifest_dirs, projected_pkg_dirs)
}

/// Whether `path` on disk belongs to the snapshot-owned tracked surface and must NEVER be copied
/// from `repo_root` into a snapshot mirror (#137): Cargo manifests always come from the snapshot,
/// and `.rs` sources (except a package-root `build.rs` that may sit outside an `O(k)` slice)
/// inside any snapshot-projected package come strictly from the snapshot so untracked broken
/// `.rs` files (`src/bin/broken.rs`, `tests/broken.rs`, stale deleted files) never pollute Cargo.
pub(super) fn is_snapshot_owned_source(
    path: &str,
    manifest_dirs: &BTreeSet<String>,
    projected_pkg_dirs: &BTreeSet<String>,
) -> bool {
    if is_cargo_manifest(path) {
        return true;
    }
    if !Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("rs"))
        || path.rsplit('/').next() == Some("build.rs")
    {
        return false;
    }
    enclosing_manifest_dir(path, manifest_dirs).is_some_and(|dir| projected_pkg_dirs.contains(dir))
}

pub(super) fn remove_mirror_file(path: &Path) -> Result<(), String> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("remove {}: {e}", path.display())),
    }
}

pub(super) fn sync_snapshot_base(
    source: &Path,
    mirror: &Path,
    overlay: &BTreeMap<String, Option<String>>,
    manifest_dirs: &BTreeSet<String>,
    projected_pkg_dirs: &BTreeSet<String>,
    watermark: SystemTime,
) -> Result<(), String> {
    let base: BTreeSet<String> = mirror_base_files(source)
        .into_iter()
        .filter(|p| !is_snapshot_owned_source(p, manifest_dirs, projected_pkg_dirs))
        .collect();
    for path in &base {
        if !overlay.contains_key(path) {
            mirror_file(&source.join(path), &mirror.join(path), watermark)?;
        }
    }
    let mut existing = Vec::new();
    walk_tree(mirror, &mut existing);
    for path in existing {
        if !base.contains(&path) && !overlay.contains_key(&path) {
            remove_mirror_file(&mirror.join(path))?;
        }
    }
    Ok(())
}

/// A repository-layout mirror whose Cargo manifests and projected package sources all come from
/// the graph (#137). A worker keeps its files and Cargo target warm between checks, even when
/// validating another ref.
pub(super) fn sync_snapshot_mirror(
    state: &mut CheckState,
    source_root: &Path,
    projections: &BTreeMap<String, Projection>,
    deleted: &BTreeSet<String>,
) -> Result<SnapshotMirror, String> {
    let key = manifest_cache_key(source_root);
    let explicit = state.explicit_scratch();
    let cache = state.scratch_root();
    let parent = if explicit {
        cache.join(format!("{key}-snapshot"))
    } else {
        cache.join(format!("{key}-snapshot-p{}", std::process::id()))
    };
    fs::create_dir_all(&parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    let parent =
        sace_host::canonical_plain(&parent).map_err(|e| format!("canonicalize mirror: {e}"))?;
    if !explicit {
        state.owned_scratches.insert(parent.clone());
    }
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(parent.join(".sace.lock"))
        .map_err(|e| format!("open snapshot mirror lock: {e}"))?;
    lock.lock()
        .map_err(|e| format!("lock snapshot mirror: {e}"))?;
    let root = parent.join("repo");
    fs::create_dir_all(&root).map_err(|e| format!("mkdir {}: {e}", root.display()))?;
    let watermark = state.mirror_mtime_floor(&root);
    // Forget the previous state until sync succeeds. A partial sync retries from the base.
    let previous = state.snapshot_mirrors.remove(&root);
    state.meta.mirror_keys.remove(&root);
    let mut next = BTreeMap::new();
    for (path, file) in projections {
        if path
            .split('/')
            .any(|p| matches!(p, "" | "." | "..") || p.contains(':'))
        {
            return Err(format!("unsafe path in Cargo snapshot: {path}"));
        }
        next.insert(path.clone(), Some(sha256_hex(file.text.as_bytes())));
    }
    for path in deleted {
        next.entry(path.clone()).or_insert(None);
    }
    let (manifest_dirs, projected_pkg_dirs) = snapshot_package_scope(&next);
    let scope_changed = previous.as_ref().is_some_and(|prev| {
        prev.manifest_dirs != manifest_dirs || prev.projected_pkg_dirs != projected_pkg_dirs
    });
    if let Some(previous) = previous.as_ref().filter(|_| !scope_changed) {
        for path in previous.overlays.keys().filter(|p| !next.contains_key(*p)) {
            let source = source_root.join(path);
            if !is_snapshot_owned_source(path, &manifest_dirs, &projected_pkg_dirs)
                && source.is_file()
            {
                mirror_file(&source, &root.join(path), watermark)?;
            } else {
                remove_mirror_file(&root.join(path))?;
            }
        }
    } else {
        sync_snapshot_base(
            source_root,
            &root,
            &next,
            &manifest_dirs,
            &projected_pkg_dirs,
            watermark,
        )?;
    }
    for (path, hash) in &next {
        if previous.as_ref().and_then(|p| p.overlays.get(path)) == Some(hash)
            && path.rsplit('/').next() != Some("Cargo.lock")
        {
            continue;
        }
        let dest = root.join(path);
        if let Some(file) = projections.get(path) {
            write_if_changed(&dest, file.text.as_bytes(), watermark)?;
        } else {
            remove_mirror_file(&dest)?;
        }
    }
    let mut build_inputs = String::new();
    for (path, hash) in next
        .iter()
        .filter(|(path, _)| PackageScope::is_build_config(path))
    {
        _ = writeln!(
            build_inputs,
            "{path}|{}",
            hash.as_deref().unwrap_or("deleted")
        );
    }
    let build_inputs_key = sha256_hex(build_inputs.as_bytes());
    state
        .meta
        .mirror_keys
        .insert(root.clone(), build_inputs_key.clone());
    state.snapshot_mirrors.insert(
        root.clone(),
        SnapshotMirrorFiles {
            source_root: source_root.to_path_buf(),
            build_inputs_key,
            manifest_dirs,
            projected_pkg_dirs,
            overlays: next,
        },
    );
    Ok(SnapshotMirror { root, _lock: lock })
}

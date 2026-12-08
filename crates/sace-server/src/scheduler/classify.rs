//! Compile-class and touched-path classification for the 3-lane scheduler (issue #102).

use super::{CompileClass, MAX_EXPRESS_PACKAGES};
use sace_engine::{ObjectStore, StoreError, TxHandle};
use std::collections::BTreeSet;

// @sace-calls is_heavy_manifest_path
pub(super) fn is_doc_only_tx_paths<'a>(
    paths: impl IntoIterator<Item = &'a str>,
    aux_files: &[String],
) -> bool {
    let mut saw_any = false;
    for path in paths {
        saw_any = true;
        if is_heavy_manifest_path(path, aux_files) {
            return false;
        }
        let file = path.rsplit(['/', '\\']).next().unwrap_or_default();
        let Some((stem, ext)) = file.rsplit_once('.') else {
            return false;
        };
        if stem.is_empty() || !(ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("txt")) {
            return false;
        }
    }
    saw_any
}

// @sace-calls is_heavy_manifest_path
// @sace-calls package_root
pub(super) fn classify_compile_paths<'a>(
    paths: impl IntoIterator<Item = &'a str>,
    aux_files: &[String],
) -> CompileClass {
    let mut packages = BTreeSet::new();
    for path in paths {
        if is_heavy_manifest_path(path, aux_files) || {
            packages.insert(package_root(path));
            packages.len() > MAX_EXPRESS_PACKAGES
        } {
            return CompileClass::Heavy;
        }
    }
    CompileClass::Express
}

fn is_heavy_manifest_path(path: &str, aux_files: &[String]) -> bool {
    const NAMES: &[&str] = &[
        "cargo.toml",
        "cargo.lock",
        "rust-toolchain",
        "rust-toolchain.toml",
        "tsconfig.json",
        "jsconfig.json",
        "package.json",
        "package-lock.json",
        "pnpm-lock.yaml",
        "pnpm-workspace.yaml",
        "yarn.lock",
        "bun.lock",
        "bun.lockb",
        "pyproject.toml",
        "setup.py",
        "setup.cfg",
        "mypy.ini",
        "pyrightconfig.json",
        "ty.toml",
        "requirements.txt",
        "constraints.txt",
        "poetry.lock",
        "uv.lock",
        "go.mod",
        "go.sum",
        "go.work",
        "package.swift",
        "build.gradle",
        "build.gradle.kts",
        "settings.gradle",
        "settings.gradle.kts",
        "pom.xml",
        "cmakelists.txt",
        "makefile",
        "gnumakefile",
        "sace.toml",
        ".sace.toml",
    ];
    if !aux_files.is_empty()
        && sace_engine::adapter::matches_validation_auxiliary_file(path, aux_files)
    {
        return true;
    }
    let (mut prev, mut last) = ("", "");
    for part in path
        .split(['/', '\\'])
        .filter(|s| !s.is_empty() && *s != ".")
    {
        (prev, last) = (last, part);
    }
    if last.is_empty() {
        return false;
    }
    let lower = last.to_ascii_lowercase();
    let is_ts = (lower.starts_with("tsconfig.") || lower.starts_with("jsconfig."))
        && std::path::Path::new(last)
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    (prev.eq_ignore_ascii_case(".cargo") && matches!(lower.as_str(), "config" | "config.toml"))
        || is_ts
        || NAMES.contains(&lower.as_str())
}

fn package_root(path: &str) -> &str {
    let mut trimmed = path;
    while let Some(rest) = trimmed
        .strip_prefix("./")
        .or_else(|| trimmed.strip_prefix(".\\"))
        .or_else(|| trimmed.strip_prefix('/'))
        .or_else(|| trimmed.strip_prefix('\\'))
    {
        trimmed = rest;
    }
    let Some((first, rest)) = trimmed.split_once(['/', '\\']) else {
        return ".";
    };
    let is_ws = matches!(
        first.to_ascii_lowercase().as_str(),
        "crates" | "packages" | "apps" | "libs" | "services" | "modules" | "adapters"
    );
    if is_ws && let Some((second, _)) = rest.split_once(['/', '\\']) {
        return &trimmed[..first.len() + 1 + second.len()];
    }
    first
}

/// Collect every container path touched by `tx` using `O(k)` delta lookups.
///
/// Includes BOTH target containers AND prior base containers of moved symbols / renamed
/// containers (so moving a symbol out of a code container or renaming a manifest into a doc
/// container cannot masquerade as doc-only), and fails closed (`Err`) whenever any referenced
/// container is missing from `base_snapshot_id` or has an empty `path_meta`.
pub(super) fn tx_touched_paths(
    store: &dyn ObjectStore,
    tx: &TxHandle,
) -> Result<Vec<String>, StoreError> {
    let mut paths: Vec<String> = tx.staged_source_writes.keys().cloned().collect();
    for ctr in tx
        .container_writes
        .values()
        .chain(tx.container_bases.values().flatten())
    {
        if ctr.path_meta.trim().is_empty() {
            return Err(StoreError::Backend(format!(
                "container `{}` has empty path_meta",
                ctr.container_id
            )));
        }
        paths.push(ctr.path_meta.clone());
    }
    let mut needed: BTreeSet<String> = tx
        .writes
        .values()
        .map(|sv| sv.container_id.clone())
        .chain(tx.deleted_containers.iter().cloned())
        .chain(tx.order_touched.iter().cloned())
        .chain(tx.container_bases.keys().cloned())
        .collect();
    if !tx.writes.is_empty() {
        let write_ids: BTreeSet<String> = tx.writes.keys().cloned().collect();
        for prev in store
            .get_symbols_in_snapshot(&tx.base_snapshot_id, &write_ids)?
            .values()
        {
            needed.insert(prev.container_id.clone());
        }
    }
    let missing: BTreeSet<String> = needed
        .into_iter()
        .filter(|cid| !tx.container_writes.contains_key(cid.as_str()))
        .collect();
    if !missing.is_empty() {
        let found = store.get_containers_in_snapshot(&tx.base_snapshot_id, &missing)?;
        if found.len() != missing.len() {
            return Err(StoreError::SnapshotNotFound(format!(
                "unresolved touched container(s) in snapshot `{}`",
                tx.base_snapshot_id
            )));
        }
        for (cid, ctr) in found {
            if ctr.path_meta.trim().is_empty() {
                return Err(StoreError::Backend(format!(
                    "container `{cid}` has empty path_meta"
                )));
            }
            paths.push(ctr.path_meta);
        }
    }
    Ok(paths)
}

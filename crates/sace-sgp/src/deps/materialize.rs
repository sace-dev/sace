//! Workspace materialization, manifest projection, diffing, and snapshot commit helpers.

use super::{
    DEPS_FILES, DepsAction, DepsError, DepsErrorCode, InstallPackagesRequest, PROJECTED_LIST,
    PackageManager, RanInstall, SKIP_DIRS, WORK_DIR_ENV, WORKSPACE_DIR, edit_requirements,
    workspace,
};
use crate::test_runner::FULL_PROJECTION_MAX_CONTAINERS;
use sace_adapter_rs::cargo_layout::CARGO_PACKAGE_ENTRY_POINTS;
use sace_engine::slice::{MemberIndex, container_meta_eq, same_record, strip_banner};
use sace_engine::store::commit_snapshot_onto;
use sace_engine::{
    LanguageAdapter, ObjectStore, StoreError, apply_overlay, validate_container_path,
};
use sace_model::{Commit, Container, ContainerId, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// [`WORK_DIR_ENV`] when set, else `<tmp>/sace-deps/<repo-root slug>`: outside the repo, so the
/// workspaces and their caches never pollute the checkout.
pub fn default_work_dir(repo_root: Option<&Path>) -> PathBuf {
    if let Some(dir) = std::env::var_os(WORK_DIR_ENV).filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    let key = repo_root.map_or_else(
        || "default".to_string(),
        |root| slug(&root.to_string_lossy()),
    );
    std::env::temp_dir().join("sace-deps").join(key)
}

/// The persistent workspace of `branch` under `work_dir` (`node_modules/`, `target/`, `.venv/`
/// survive between runs and are refreshed in place).
pub fn workspace_dir(work_dir: &Path, branch: &str) -> PathBuf {
    let workspace = work_dir.join(WORKSPACE_DIR).join(slug(branch));
    if cfg!(windows) {
        sace_host::plain_path(&workspace)
    } else {
        workspace
    }
}

/// Filesystem-safe, collision-resistant name for `text` (sanitized prefix + FNV-1a hash).
pub(super) fn slug(text: &str) -> String {
    let mut clean: String = text
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    clean.truncate(64);
    let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{}-{hash:016x}", clean.trim_matches('-'))
}

/// Workspaces with a run in flight in this process (two runs never share one workspace).
static BUSY: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// Holds a workspace in [`BUSY`] until dropped.
#[derive(Debug)]
pub(super) struct WorkspaceGuard(PathBuf);

impl WorkspaceGuard {
    /// Claim `ws`; a run already holding it is a `conflict`.
    pub(super) fn acquire(ws: &Path) -> Result<Self, DepsError> {
        let mut busy = BUSY.lock().map_err(|_| {
            DepsError::new(
                DepsErrorCode::Workspace,
                "dependency workspace registry poisoned",
            )
        })?;
        if !busy.insert(ws.to_path_buf()) {
            return Err(DepsError::new(
                DepsErrorCode::Conflict,
                format!(
                    "conflict: another install_packages run is using `{}`; retry",
                    ws.display()
                ),
            ));
        }
        Ok(Self(ws.to_path_buf()))
    }
}

impl Drop for WorkspaceGuard {
    fn drop(&mut self) {
        if let Ok(mut busy) = BUSY.lock() {
            busy.remove(&self.0);
        }
    }
}

/// File name of a `/`-separated relative path.
fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Whether `path` names one of [`DEPS_FILES`].
pub(super) fn is_deps_file(path: &str) -> bool {
    DEPS_FILES.contains(&file_name(path))
}

/// Whether `path` lies under one of [`SKIP_DIRS`].
fn in_skipped_dir(path: &str) -> bool {
    path.rsplit_once('/')
        .is_some_and(|(dirs, _)| dirs.split('/').any(|d| SKIP_DIRS.contains(&d)))
}

/// A [`DepsErrorCode::Workspace`] error about `path`.
pub(super) fn workspace_error(path: &Path, e: &io::Error) -> DepsError {
    DepsError::new(
        DepsErrorCode::Workspace,
        format!("dependency workspace `{}`: {e}", path.display()),
    )
}

/// A store failure; a lost ref race is a retryable `conflict`.
pub(super) fn store_error(e: &StoreError) -> DepsError {
    if matches!(e, StoreError::CasFailed { .. }) {
        DepsError::new(
            DepsErrorCode::Conflict,
            format!("conflict: the branch moved during install_packages ({e}); retry"),
        )
    } else {
        DepsError::new(DepsErrorCode::Store, format!("storage error: {e}"))
    }
}

/// Remove `path` (a file or symlink); a missing one is fine.
fn remove_file_if_present(path: &Path) -> Result<(), DepsError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(workspace_error(path, &e)),
    }
}

/// Text of every file to materialize: each manifest / lockfile ([`DEPS_FILES`]) outside the
/// dependency caches, plus every other container when the snapshot is small (at most
/// [`FULL_PROJECTION_MAX_CONTAINERS`]: workspace members, Cargo targets and local path
/// dependencies resolve) or, on a large snapshot, each crate's `src/lib.rs` / `src/main.rs` /
/// `build.rs` so Cargo can infer its targets. A manifest that fails to project is an error;
/// any other file is skipped.
pub(super) fn project_files(
    snap: &Snapshot,
    adapter: &dyn LanguageAdapter,
) -> Result<BTreeMap<String, String>, DepsError> {
    let full = snap.containers.len() <= FULL_PROJECTION_MAX_CONTAINERS;
    let crate_roots: BTreeSet<String> = if full {
        BTreeSet::new()
    } else {
        snap.containers
            .values()
            .filter_map(|c| c.path_meta.strip_suffix("Cargo.toml"))
            .filter(|dir| dir.is_empty() || dir.ends_with('/'))
            .flat_map(|dir| CARGO_PACKAGE_ENTRY_POINTS.map(|entry| format!("{dir}{entry}")))
            .collect()
    };
    let index = MemberIndex::new(snap);
    let mut files = BTreeMap::new();
    for ctr in snap.containers.values() {
        let path = ctr.path_meta.as_str();
        let manifest = is_deps_file(path) || workspace::is_yarn_berry_support_file(path);
        if in_skipped_dir(path) || !(full || manifest || crate_roots.contains(path)) {
            continue;
        }
        match index.project(adapter, &ctr.container_id) {
            Ok(projected) => {
                for (file, text) in projected.files {
                    if validate_container_path(&file).is_ok() && !in_skipped_dir(&file) {
                        files.insert(file, strip_banner(&text));
                    }
                }
            }
            Err(e) if manifest => {
                return Err(DepsError::new(
                    DepsErrorCode::Import,
                    format!("cannot project `{path}`: {e}"),
                ));
            }
            Err(_) => {}
        }
    }
    Ok(files)
}

/// Workspace-relative paths (`/`-separated) of every [`DEPS_FILES`] entry under `ws`, never
/// descending into [`SKIP_DIRS`] or following symlinks.
fn walk_deps_files(ws: &Path) -> Result<BTreeSet<String>, DepsError> {
    let mut found = BTreeSet::new();
    let mut stack = vec![(ws.to_path_buf(), String::new())];
    while let Some((dir, rel)) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(workspace_error(&dir, &e)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| workspace_error(&dir, &e))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let file_type = entry
                .file_type()
                .map_err(|e| workspace_error(&entry.path(), &e))?;
            let child = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if file_type.is_dir() {
                if !SKIP_DIRS.contains(&name.as_str()) {
                    stack.push((entry.path(), child));
                }
            } else if file_type.is_file() && DEPS_FILES.contains(&name.as_str()) {
                found.insert(child);
            }
        }
    }
    Ok(found)
}

/// Whether the repo's adapters import `rel` from `ws`: a generated lockfile the adapters skip
/// (the built-in config adapter never imports `package-lock.json`) yields no container. An
/// import error counts as importable (such a stale file must not linger either).
fn adapter_imports(adapter: &dyn LanguageAdapter, ws: &Path, rel: &str) -> bool {
    match adapter.import_files(&ws.to_string_lossy(), &[rel.to_string()]) {
        Ok(snap) => snap.containers.values().any(|c| c.path_meta == rel),
        Err(_) => true,
    }
}

/// Bring `ws` to `files`: rewrite only files whose bytes differ (caches keyed on mtimes stay
/// warm), never write through a symlink, drop files a previous run projected that the snapshot
/// no longer has, and drop manifests / lockfiles the repo's adapters import that nobody
/// projected (left behind by a failed run), so the post-run diff is exactly this run's.
/// Lockfiles the adapters never import (`package-lock.json`) stay: they are the package
/// manager's resolution state between runs.
pub(super) fn materialize(
    ws: &Path,
    files: &BTreeMap<String, String>,
    adapter: &dyn LanguageAdapter,
) -> Result<(), DepsError> {
    let previous = fs::read_to_string(ws.join(PROJECTED_LIST)).unwrap_or_default();
    let mut drop: BTreeSet<String> = previous
        .lines()
        .filter(|p| !files.contains_key(*p))
        .map(str::to_string)
        .collect();
    drop.extend(
        walk_deps_files(ws)?
            .into_iter()
            .filter(|p| !files.contains_key(p) && adapter_imports(adapter, ws, p)),
    );
    for rel in &drop {
        if validate_container_path(rel).is_ok() {
            remove_file_if_present(&ws.join(rel))?;
        }
    }
    for (rel, text) in files {
        let dst = ws.join(rel);
        let is_link = fs::symlink_metadata(&dst).is_ok_and(|m| m.file_type().is_symlink());
        if !is_link && fs::read(&dst).is_ok_and(|bytes| bytes == text.as_bytes()) {
            continue;
        }
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).map_err(|e| workspace_error(parent, &e))?;
        }
        remove_file_if_present(&dst)?;
        fs::write(&dst, text).map_err(|e| workspace_error(&dst, &e))?;
    }
    let mut list = String::new();
    for rel in files.keys() {
        list.push_str(rel);
        list.push('\n');
    }
    let list_path = ws.join(PROJECTED_LIST);
    fs::write(&list_path, list).map_err(|e| workspace_error(&list_path, &e))
}

/// What the workspace holds before the run: the projected files plus every manifest / lockfile
/// kept from earlier runs (those the adapters never import, e.g. `package-lock.json`), so only
/// THIS run's edits count as changes.
pub(super) fn baseline_texts(
    ws: &Path,
    projected: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, DepsError> {
    let mut baseline = projected.clone();
    for rel in walk_deps_files(ws)? {
        if !baseline.contains_key(&rel)
            && let Ok(text) = fs::read_to_string(ws.join(&rel))
        {
            baseline.insert(rel, text);
        }
    }
    Ok(baseline)
}

/// pip has no `add` / `remove`: SACE edits the root `requirements.txt` itself (creating it for
/// `add` when the branch has neither it nor a `pyproject.toml`).
pub(super) fn prepare_pip(
    ws: &Path,
    request: &InstallPackagesRequest,
    files: &BTreeMap<String, String>,
) -> Result<(), DepsError> {
    if request.action == DepsAction::Sync {
        return Ok(());
    }
    let req_rel = request.dir.as_deref().map_or_else(
        || "requirements.txt".to_owned(),
        |d| format!("{d}/requirements.txt"),
    );
    let pyproj_rel = request.dir.as_deref().map_or_else(
        || "pyproject.toml".to_owned(),
        |d| format!("{d}/pyproject.toml"),
    );
    let existing = files.get(&req_rel);
    if existing.is_none()
        && (files.contains_key(&pyproj_rel) || request.action == DepsAction::Remove)
    {
        return Err(DepsError::new(
            DepsErrorCode::InvalidRequest,
            "pip only edits `requirements.txt` and this branch has none (install uv for \
             `pyproject.toml` projects)",
        ));
    }
    let text = edit_requirements(
        existing.map_or("", String::as_str),
        request.action,
        &request.packages,
    );
    let path = ws.join(&req_rel);
    fs::write(&path, text).map_err(|e| workspace_error(&path, &e))
}

/// Manifests / lockfiles the run touched, against the pre-run `baseline`: `changed` = rewritten
/// files plus NEW files this manager owns ([`PackageManager::tracked_files`]); `deleted` =
/// baseline files that vanished. Non-UTF-8 files (`bun.lockb`) are never committed.
pub(super) fn diff_workspace(
    ws: &Path,
    baseline: &BTreeMap<String, String>,
    manager: PackageManager,
) -> Result<(Vec<String>, Vec<String>), DepsError> {
    let present = walk_deps_files(ws)?;
    let mut changed = Vec::new();
    for rel in &present {
        let known = baseline.get(rel);
        if known.is_none() && !manager.tracked_files().contains(&file_name(rel)) {
            continue;
        }
        if validate_container_path(rel).is_err() {
            continue;
        }
        let Ok(text) = fs::read_to_string(ws.join(rel)) else {
            continue;
        };
        if known != Some(&text) {
            changed.push(rel.clone());
        }
    }
    let deleted = baseline
        .keys()
        .filter(|rel| is_deps_file(rel.as_str()) && !present.contains(rel.as_str()))
        .cloned()
        .collect();
    Ok((changed, deleted))
}

/// Everything [`commit_updates`] lands.
#[derive(Debug)]
pub(super) struct UpdatePlan<'a> {
    pub(super) branch: &'a str,
    pub(super) head: &'a Commit,
    pub(super) head_snap: &'a Snapshot,
    pub(super) workspace: &'a Path,
    pub(super) changed: &'a [String],
    pub(super) deleted: &'a [String],
    pub(super) agent_id: &'a str,
    pub(super) message: String,
    pub(super) timestamp_ms: Option<u64>,
    pub(super) caller: &'a sace_model::policy::CallerPolicyScope,
    pub(super) repo_root: Option<&'a Path>,
}

/// Re-import `plan.changed` through `adapter`, tombstone what vanished, and land ONE commit on
/// `plan.branch` with the same provenance stamping and `sym_ver` bump as a regular commit (open
/// transactions on the branch see a write conflict). The ref moves by CAS from `plan.head`, so
/// a branch that moved meanwhile is a `conflict` and nothing lands. `None`: the re-import
/// matches the head. Also returns the touched paths no adapter imports and the head never held
/// (untracked, e.g. `package-lock.json`).
pub(super) fn commit_updates(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    plan: &UpdatePlan<'_>,
) -> Result<(Option<Commit>, BTreeSet<String>), DepsError> {
    let head_snap = plan.head_snap;
    let partial = if plan.changed.is_empty() {
        Snapshot::default()
    } else {
        let root = plan.workspace.to_string_lossy();
        let mut partial = adapter.import_files(&root, plan.changed).map_err(|e| {
            DepsError::new(
                DepsErrorCode::Import,
                format!("cannot re-import {}: {e}", plan.changed.join(", ")),
            )
        })?;
        adapter
            .link_partial_import_at(head_snap, &mut partial, Some(plan.workspace))
            .map_err(|e| {
                DepsError::new(
                    DepsErrorCode::Import,
                    format!("cannot link the re-imported manifests: {e}"),
                )
            })?;
        partial
    };
    let path_to_ctr: BTreeMap<&str, &ContainerId> = head_snap
        .containers
        .values()
        .map(|c| (c.path_meta.as_str(), &c.container_id))
        .collect();
    let imported: BTreeSet<&str> = partial
        .containers
        .values()
        .map(|c| c.path_meta.as_str())
        .collect();
    let untracked: BTreeSet<String> = plan
        .changed
        .iter()
        .chain(plan.deleted)
        .filter(|p| !imported.contains(p.as_str()) && !path_to_ctr.contains_key(p.as_str()))
        .cloned()
        .collect();
    let mut old_ctrs: BTreeSet<ContainerId> = BTreeSet::new();
    let mut removed: BTreeSet<ContainerId> = BTreeSet::new();
    for path in plan.changed.iter().chain(plan.deleted) {
        if let Some(cid) = path_to_ctr.get(path.as_str()) {
            old_ctrs.insert((*cid).clone());
            if !partial.containers.contains_key(*cid) {
                removed.insert((*cid).clone());
            }
        }
    }
    let mut writes: BTreeMap<SymbolId, SymbolVersion> = head_snap
        .symbols
        .values()
        .filter(|sv| {
            sv.alive
                && old_ctrs.contains(&sv.container_id)
                && !partial.symbols.contains_key(&sv.symbol_id)
        })
        .map(|sv| (sv.symbol_id.clone(), sv.deleted()))
        .collect();
    for (sid, sv) in &partial.symbols {
        if head_snap
            .symbols
            .get(sid)
            .is_none_or(|existing| !same_record(existing, sv))
        {
            writes.insert(sid.clone(), sv.clone());
        }
    }
    let containers: BTreeMap<ContainerId, Container> = partial
        .containers
        .iter()
        .filter(|(cid, c)| {
            head_snap
                .containers
                .get(*cid)
                .is_none_or(|h| h.members != c.members || !container_meta_eq(h, c))
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    if writes.is_empty() && containers.is_empty() && removed.is_empty() {
        return Ok((None, untracked));
    }
    let delta = RanInstall::policy_checked_delta(store, plan, writes, containers, removed)?;
    let sace_engine::TxHandle {
        writes,
        container_writes: containers,
        deleted_containers: removed,
        ..
    } = delta;
    let next_seq = plan.head.seq + 1;
    let mut base = head_snap.clone();
    for cid in &removed {
        base.containers.remove(cid);
    }
    base.containers.extend(containers.clone());
    let touched: BTreeSet<ContainerId> = containers.into_keys().collect();
    let derived = BTreeMap::new();
    let provisional = apply_overlay(&base, &writes, &derived, &touched, next_seq, None);
    let commit = Commit::new(
        vec![plan.head.commit_id.clone()],
        provisional.snapshot_id.clone(),
        plan.agent_id,
        next_seq,
        writes.keys().cloned().collect(),
    )
    .with_meta(Some(plan.message.clone()), plan.timestamp_ms);
    let next = apply_overlay(
        &base,
        &writes,
        &derived,
        &touched,
        next_seq,
        Some(&commit.commit_id),
    );
    let landed = commit_snapshot_onto(
        store,
        plan.branch,
        Some((plan.head, head_snap)),
        next,
        commit,
    )
    .map_err(|e| store_error(&e))?;
    Ok((Some(landed), untracked))
}

/// Commit message used when the request has none.
pub(super) fn default_message(
    manager: PackageManager,
    action: DepsAction,
    packages: &[String],
) -> String {
    match action {
        DepsAction::Sync => format!("deps: sync {manager} lockfile"),
        DepsAction::Add | DepsAction::Remove => {
            format!(
                "deps: {} {} ({manager})",
                action.as_str(),
                packages.join(" ")
            )
        }
    }
}

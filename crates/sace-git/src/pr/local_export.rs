//! Offline, cross-platform local directory export for sliced PRs off SACE `main`.
//!
//! Projects validated PR slices directly from the SACE object store into a local directory
//! (single slice at `<export_dir>` or stacked slices at `<export_dir>/slice-01`, `slice-02`, …)
//! alongside a deterministic `sace-pr.json` manifest — with zero `git` CLI invocations and zero
//! remote credentials.

use super::stack::{PrReceipt, excuse_inherited, pr_target, stack_plan};
use super::{ExportPrReport, ExportPrRequest, ExportedPr, GitTarget, PrExportHost, PrExportRange};
use crate::names::is_plain_git_name;
use crate::{GitBridgeError, ensure_plan_valid, export_receipts, source_export_snapshots};
use sace_engine::slice::{
    ExportPlan, MemberIndex, PrSelection, SlicePlan, plan_single_pr_with_hints, select_pr_snapshot,
    strip_banner,
};
use sace_engine::{LanguageAdapter, ObjectStore, StoreError, ValidationHints};
use sace_model::{ContainerId, Snapshot, SymbolId};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MANIFEST_FILE: &str = "sace-pr.json";
const MANIFEST_KIND: &str = "sace-pr-export";
const MANIFEST_SCHEMA_VERSION: u32 = 1;

static NEXT_STAGE_ID: AtomicU64 = AtomicU64::new(0);

/// Machine-readable manifest written as `<export_dir>/sace-pr.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalPrManifest {
    pub kind: String,
    pub schema_version: u32,
    pub target_ref: String,
    pub base_commit_id: String,
    pub target_commit_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base_git_sha: String,
    pub title: String,
    pub draft: bool,
    pub stacked: bool,
    pub slices: Vec<LocalPrManifestSlice>,
}

/// One slice entry recorded inside [`LocalPrManifest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalPrManifestSlice {
    pub index: usize,
    pub name: String,
    pub dir: String,
    pub snapshot_id: String,
    pub symbols: Vec<SymbolId>,
    pub symbol_names: Vec<String>,
    pub paths: Vec<String>,
    pub files_written: Vec<String>,
    pub files_deleted: Vec<String>,
}

/// Validate a container-relative path for safe projection on Windows, Linux, and macOS.
///
/// # Errors
///
/// Returns [`GitBridgeError::Invalid`] if the path is empty, absolute, contains NUL/control/
/// Windows-illegal characters, uses `.` or `..`, touches `.git`, ends a segment with `.` or `' '`,
/// or uses a Windows reserved device name.
pub fn validate_export_rel_path(relative: &str) -> Result<Vec<&str>, GitBridgeError> {
    if relative.is_empty() || relative.contains('\0') {
        return Err(GitBridgeError::Invalid(format!(
            "invalid export path `{relative}`: empty or contains NUL"
        )));
    }
    if relative.starts_with('/') || relative.starts_with('\\') || relative.contains('\\') {
        return Err(GitBridgeError::Invalid(format!(
            "invalid export path `{relative}`: absolute or backslash path"
        )));
    }
    let bytes = relative.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(GitBridgeError::Invalid(format!(
            "invalid export path `{relative}`: Windows drive prefix"
        )));
    }
    let mut segments = Vec::new();
    for segment in relative.split('/') {
        // @sace-calls validate_segment
        validate_segment(relative, segment)?;
        segments.push(segment);
    }
    Ok(segments)
}

fn validate_segment(relative: &str, segment: &str) -> Result<(), GitBridgeError> {
    if segment.is_empty() || segment == "." || segment == ".." {
        return Err(GitBridgeError::Invalid(format!(
            "invalid export path `{relative}`: empty or dot segment"
        )));
    }
    if segment.eq_ignore_ascii_case(".git") {
        return Err(GitBridgeError::Invalid(format!(
            "Git metadata cannot be exported: `{relative}`"
        )));
    }
    if segment.ends_with('.') || segment.ends_with(' ') {
        return Err(GitBridgeError::Invalid(format!(
            "invalid export path `{relative}`: segment `{segment}` ends with dot or space"
        )));
    }
    if segment
        .bytes()
        .any(|b| b < 0x20 || matches!(b, b'<' | b'>' | b':' | b'"' | b'|' | b'?' | b'*'))
    {
        return Err(GitBridgeError::Invalid(format!(
            "invalid export path `{relative}`: segment `{segment}` contains illegal characters"
        )));
    }
    let stem = segment.split('.').next().unwrap_or(segment);
    // @sace-calls is_windows_reserved_name
    if is_windows_reserved_name(stem) {
        return Err(GitBridgeError::Invalid(format!(
            "invalid export path `{relative}`: `{segment}` uses a reserved Windows device name"
        )));
    }
    Ok(())
}

fn is_windows_reserved_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

struct StagingDir {
    path: PathBuf,
    armed: bool,
}

impl StagingDir {
    fn create_sibling(parent: &Path, tag: &str) -> Result<Self, GitBridgeError> {
        fs::create_dir_all(parent)?;
        loop {
            let id = NEXT_STAGE_ID.fetch_add(1, Ordering::Relaxed);
            let candidate = parent.join(format!(".sace-{tag}-{}-{id}", std::process::id()));
            match fs::create_dir(&candidate) {
                Ok(()) => {
                    return Ok(Self {
                        path: candidate,
                        armed: true,
                    });
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err.into()),
            }
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagingDir {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn validate_local_request<'a>(
    request: &'a ExportPrRequest,
    git_target: &GitTarget,
) -> Result<(&'a str, &'a str, Option<PrSelection<'a>>), GitBridgeError> {
    if request.push || request.open_pr {
        return Err(GitBridgeError::Invalid(
            "export_dir is local-only and cannot be combined with push or open_pr".into(),
        ));
    }
    if request.groups.is_some() && !request.stack {
        return Err(GitBridgeError::Invalid("groups require stack".into()));
    }
    let raw_dir = request
        .export_dir
        .as_deref()
        .ok_or_else(|| GitBridgeError::Invalid("missing export_dir".into()))?;
    if raw_dir.trim().is_empty() || raw_dir.contains('\0') {
        return Err(GitBridgeError::Invalid(
            "export_dir must be a non-empty path without NUL bytes".into(),
        ));
    }
    let target_ref = request.target_ref.as_deref().unwrap_or("main");
    if !is_plain_git_name(&git_target.tracking_ref) || git_target.tracking_ref == "main" {
        return Err(GitBridgeError::Invalid(format!(
            "invalid tracking_ref `{}`",
            git_target.tracking_ref
        )));
    }
    if git_target.tracking_ref == target_ref {
        return Err(GitBridgeError::Invalid(format!(
            "tracking_ref `{target_ref}` is the ref being exported"
        )));
    }
    let selection = match (&request.commits, &request.agent) {
        (Some(ids), None) => Some(PrSelection::Commits(ids)),
        (None, Some(agent)) => Some(PrSelection::Agent(agent)),
        (None, None) => None,
        (Some(_), Some(_)) => {
            return Err(GitBridgeError::Invalid(
                "commits and agent are mutually exclusive".into(),
            ));
        }
    };
    Ok((raw_dir, target_ref, selection))
}

fn is_managed_export_dir(dir: &Path) -> Result<bool, GitBridgeError> {
    let manifest = dir.join(MANIFEST_FILE);
    match fs::symlink_metadata(&manifest) {
        Ok(meta) if meta.is_file() => {
            let bytes = fs::read(&manifest)?;
            let parsed: Result<serde_json::Value, _> = serde_json::from_slice(&bytes);
            Ok(parsed.is_ok_and(|value| {
                value.get("kind").and_then(serde_json::Value::as_str) == Some(MANIFEST_KIND)
                    && value
                        .get("schema_version")
                        .and_then(serde_json::Value::as_u64)
                        == Some(u64::from(MANIFEST_SCHEMA_VERSION))
            }))
        }
        Ok(_) => Ok(false),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn validate_dest_dir(
    raw_dir: &str,
    repo: Option<&Path>,
) -> Result<(PathBuf, bool), GitBridgeError> {
    sace_host::validate_lexical_path(Path::new(raw_dir))
        .map_err(|err| GitBridgeError::Invalid(format!("invalid export_dir `{raw_dir}`: {err}")))?;
    let dest = std::path::absolute(Path::new(raw_dir))?;
    if dest.parent().is_none() {
        return Err(GitBridgeError::Invalid(
            "export_dir cannot be a filesystem root".into(),
        ));
    }
    // @sace-calls is_reparse_point
    let existing = match fs::symlink_metadata(&dest) {
        Ok(meta) if is_reparse_point(&meta) => {
            return Err(GitBridgeError::Invalid(
                "export_dir cannot be a symlink".into(),
            ));
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(GitBridgeError::Invalid(
                "export_dir already exists and is not a directory".into(),
            ));
        }
        Ok(_) => true,
        Err(err) if err.kind() == ErrorKind::NotFound => false,
        Err(err) => return Err(err.into()),
    };
    // @sace-calls resolve_canonical_target
    let resolved_dest = resolve_canonical_target(&dest);
    if let Some(repo_root) = repo {
        let canonical_repo =
            sace_host::canonical_plain(repo_root).or_else(|_| std::path::absolute(repo_root))?;
        if resolved_dest == canonical_repo
            || canonical_repo.starts_with(&resolved_dest)
            || resolved_dest.starts_with(&canonical_repo)
        {
            return Err(GitBridgeError::Invalid(
                "export_dir cannot be the repository root, inside it, or an ancestor of it".into(),
            ));
        }
    }
    if existing {
        let empty = fs::read_dir(&dest)?.next().is_none();
        // @sace-calls is_managed_export_dir
        if !empty && !is_managed_export_dir(&dest)? {
            return Err(GitBridgeError::Invalid(format!(
                "export_dir `{}` already exists and is neither empty nor a previous SACE export",
                dest.display()
            )));
        }
    }
    Ok((dest, existing))
}

fn resolve_offline_base(
    store: &dyn ObjectStore,
    target_ref: &str,
    target_commit_id: &str,
    git_target: &GitTarget,
) -> Result<(String, String), GitBridgeError> {
    let (base_commit_id, mut base_git_sha) = match store.get_ref(&git_target.tracking_ref) {
        Ok(commit_id) => {
            let sha = store
                .get_git_ref_cursor(&git_target.tracking_ref)?
                .filter(|(_, cid)| cid == &commit_id)
                .map(|(sha, _)| sha)
                .unwrap_or_default();
            (commit_id, sha)
        }
        Err(StoreError::RefNotFound(_)) => {
            if let Some((sha, commit_id)) = store.get_git_ref_cursor(&git_target.tracking_ref)? {
                (commit_id, sha)
            } else {
                let mut current = target_commit_id.to_owned();
                let mut visited = BTreeSet::new();
                while visited.insert(current.clone()) {
                    let commit = store.get_commit(&current)?;
                    let Some(parent) = commit.parents.first() else {
                        break;
                    };
                    current.clone_from(parent);
                }
                (current, String::new())
            }
        }
        Err(err) => return Err(err.into()),
    };
    if base_git_sha.is_empty()
        && let Some((sha, _)) = store.git_checkout_provenance(&base_commit_id)?
    {
        base_git_sha = sha;
    }
    if base_commit_id == target_commit_id {
        return Err(GitBridgeError::Invalid(format!(
            "no changes to export: `{target_ref}` is already at base commit `{base_commit_id}`"
        )));
    }
    Ok((base_commit_id, base_git_sha))
}

pub(super) fn load_and_plan_offline(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    target_ref: &str,
    target_commit_id: &str,
    request: &ExportPrRequest,
    git_target: &GitTarget,
    selection: Option<PrSelection<'_>>,
) -> Result<(String, String, Snapshot, Snapshot, SlicePlan), GitBridgeError> {
    // @sace-calls resolve_offline_base
    let (base_commit_id, base_git_sha) =
        resolve_offline_base(store, target_ref, target_commit_id, git_target)?;
    let base_snap_id = store.get_commit(&base_commit_id)?.snapshot_id;
    let mut base = store.get_snapshot(&base_snap_id)?;
    let target = pr_target(store, adapter, &base_commit_id, target_commit_id, &base)?;
    let mut target = match selection {
        Some(sel) => select_pr_snapshot(
            store,
            &base_commit_id,
            target_commit_id,
            &base,
            &target,
            sel,
        )?,
        None => target,
    };
    source_export_snapshots(
        store,
        (&base_commit_id, target_commit_id),
        &mut base,
        &mut target,
    )?;
    let hints = ValidationHints::default();
    let mut plan = if request.stack {
        stack_plan(
            store,
            adapter,
            (&base_commit_id, target_commit_id),
            &base,
            &target,
            request.groups.as_deref(),
            (
                &hints,
                ExportPlan {
                    projection_only: true,
                    ..ExportPlan::default()
                },
            ),
        )?
    } else {
        plan_single_pr_with_hints(adapter, &base, &target, &hints)
    };
    excuse_inherited(adapter, &base, &mut plan);
    ensure_plan_valid(&plan)?;
    if plan.slices.is_empty() {
        return Err(GitBridgeError::Invalid("no changes to export".into()));
    }
    Ok((base_commit_id, base_git_sha, base, target, plan))
}

struct ProjectedSlice {
    files: BTreeMap<String, String>,
    files_written: Vec<String>,
    files_deleted: Vec<String>,
}

/// Carries full-tree projections across stacked slices when each `PrSlice::snapshot` is a slim
/// projection view (holding only changed/watched containers''' symbols, not unchanged files).
struct TreeProjectionCache<'a> {
    base: MemberIndex<'a>,
    by_ctr: BTreeMap<ContainerId, Vec<(String, String)>>,
}

fn project_container_files(
    adapter: &dyn LanguageAdapter,
    idx: &MemberIndex<'_>,
    cid: &ContainerId,
    stacked: bool,
) -> Result<Vec<(String, String)>, GitBridgeError> {
    let proj = idx.project(adapter, cid).map_err(GitBridgeError::Adapter)?;
    let mut entries = Vec::with_capacity(proj.files.len());
    for (rel, text) in proj.files {
        // @sace-calls validate_export_rel_path
        validate_export_rel_path(&rel)?;
        if !stacked && rel.eq_ignore_ascii_case(MANIFEST_FILE) {
            return Err(GitBridgeError::Invalid(format!(
                "exported path `{rel}` collides with `{MANIFEST_FILE}`"
            )));
        }
        entries.push((rel, strip_banner(&text)));
    }
    Ok(entries)
}

fn project_slice(
    adapter: &dyn LanguageAdapter,
    prev_snap: &Snapshot,
    slice: &sace_engine::PrSlice,
    stacked: bool,
    mut tree_cache: Option<&mut TreeProjectionCache<'_>>,
) -> Result<ProjectedSlice, GitBridgeError> {
    let idx = MemberIndex::new(&slice.snapshot);
    let mut files = BTreeMap::new();
    let mut written = BTreeSet::new();
    let mut current_paths = BTreeSet::new();
    if let Some(cache) = tree_cache.as_deref_mut() {
        cache
            .by_ctr
            .retain(|cid, _| slice.snapshot.containers.contains_key(cid));
    }

    for (cid, ctr) in &slice.snapshot.containers {
        // @sace-calls validate_export_rel_path
        validate_export_rel_path(&ctr.path_meta)?;
        if !stacked && ctr.path_meta.eq_ignore_ascii_case(MANIFEST_FILE) {
            return Err(GitBridgeError::Invalid(format!(
                "exported path `{}` collides with `{MANIFEST_FILE}`",
                ctr.path_meta
            )));
        }
        current_paths.insert(ctr.path_meta.clone());
        if slice.containers.contains(cid) {
            // @sace-calls project_container_files
            let entries = project_container_files(adapter, &idx, cid, stacked)?;
            for (rel, _) in &entries {
                written.insert(rel.clone());
            }
            if let Some(cache) = tree_cache.as_deref_mut() {
                for (rel, text) in &entries {
                    files.insert(rel.clone(), text.clone());
                }
                cache.by_ctr.insert(cid.clone(), entries);
            }
        } else if let Some(cache) = tree_cache.as_deref_mut() {
            let entries = if let Some(cached) = cache.by_ctr.get(cid) {
                cached
            } else {
                let source = if cache.base.snapshot.containers.contains_key(cid) {
                    &cache.base
                } else {
                    &idx
                };
                // @sace-calls project_container_files
                let projected = project_container_files(adapter, source, cid, stacked)?;
                cache.by_ctr.entry(cid.clone()).or_insert(projected)
            };
            for (rel, text) in entries {
                files.insert(rel.clone(), text.clone());
            }
        }
    }

    let mut deleted = BTreeSet::new();
    for (cid, ctr) in &prev_snap.containers {
        if !slice.snapshot.containers.contains_key(cid)
            || !current_paths.contains(ctr.path_meta.as_str())
        {
            deleted.insert(ctr.path_meta.clone());
        }
    }

    Ok(ProjectedSlice {
        files,
        files_written: written.into_iter().collect(),
        files_deleted: deleted.into_iter().collect(),
    })
}

fn write_projected_files(
    root: &Path,
    files: &BTreeMap<String, String>,
) -> Result<(), GitBridgeError> {
    fs::create_dir_all(root)?;
    for (rel, content) in files {
        // @sace-calls validate_export_rel_path
        let segments = validate_export_rel_path(rel)?;
        let mut dest = root.to_path_buf();
        for seg in segments {
            dest.push(seg);
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&dest, content)?;
    }
    Ok(())
}

fn swap_staged_dir(
    mut staged: StagingDir,
    dest: &Path,
    existing: bool,
) -> Result<(), GitBridgeError> {
    if !existing {
        fs::rename(&staged.path, dest)?;
        // @sace-calls disarm
        staged.disarm();
        return Ok(());
    }
    let parent = dest
        .parent()
        .ok_or_else(|| GitBridgeError::Invalid("export_dir has no parent directory".into()))?;
    let backup = loop {
        let id = NEXT_STAGE_ID.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".sace-export-old-{}-{id}", std::process::id()));
        if !candidate.exists() {
            break candidate;
        }
    };
    fs::rename(dest, &backup)?;
    if let Err(err) = fs::rename(&staged.path, dest) {
        let _ = fs::rename(&backup, dest);
        return Err(err.into());
    }
    staged.disarm();
    let _ = fs::remove_dir_all(&backup);
    Ok(())
}

struct RenderedSlices {
    exported: Vec<ExportedPr>,
    manifest: Vec<LocalPrManifestSlice>,
    receipts: Vec<PrReceipt>,
}

struct MaterializeCtx<'a> {
    request: &'a ExportPrRequest,
    git_target: &'a GitTarget,
    target_ref: &'a str,
    dest: &'a Path,
    stage_root: Option<&'a Path>,
}

fn materialize_local_slices(
    adapter: &dyn LanguageAdapter,
    base: &Snapshot,
    plan: &SlicePlan,
    ctx: &MaterializeCtx<'_>,
) -> Result<RenderedSlices, GitBridgeError> {
    let stacked = ctx.request.stack || plan.slices.len() > 1;
    let dest_display = ctx.dest.to_string_lossy().into_owned();
    let manifest_display = ctx.dest.join(MANIFEST_FILE).to_string_lossy().into_owned();

    let mut prev_snap = base;
    let mut tree_cache = ctx.stage_root.is_some().then(|| TreeProjectionCache {
        base: MemberIndex::new(base),
        by_ctr: BTreeMap::new(),
    });
    let mut base_branch = ctx.git_target.branch.clone();
    let mut exported = Vec::with_capacity(plan.slices.len());
    let mut manifest = Vec::with_capacity(plan.slices.len());
    let mut receipts = Vec::new();

    for (idx, slice) in plan.slices.iter().enumerate() {
        let name = if stacked {
            format!("slice-{:02}", idx + 1)
        } else {
            ctx.request
                .branch_prefix
                .clone()
                .unwrap_or_else(|| ctx.target_ref.to_owned())
        };
        let rel_dir = if stacked { name.clone() } else { ".".into() };
        // @sace-calls project_slice
        let projected = project_slice(adapter, prev_snap, slice, stacked, tree_cache.as_mut())?;
        if let Some(root) = ctx.stage_root {
            let slice_stage_dir = if stacked {
                root.join(&name)
            } else {
                root.to_path_buf()
            };
            // @sace-calls write_projected_files
            write_projected_files(&slice_stage_dir, &projected.files)?;
            receipts.extend(export_receipts(&slice.snapshot, &projected.files_written));
        }
        let instructions = if ctx.request.dry_run {
            format!("Dry run. Rerun without dry_run to write local PR export to {dest_display}.")
        } else if stacked {
            format!(
                "Local PR slice exported to {} (manifest: {manifest_display}).",
                ctx.dest.join(&name).display()
            )
        } else {
            format!("Local PR exported to {dest_display} (manifest: {manifest_display}).")
        };
        let symbols: Vec<SymbolId> = slice.symbols.iter().cloned().collect();
        manifest.push(LocalPrManifestSlice {
            index: idx,
            name: name.clone(),
            dir: rel_dir,
            snapshot_id: slice.snapshot.snapshot_id.clone(),
            symbols: symbols.clone(),
            symbol_names: slice.symbol_names.clone(),
            paths: slice.paths.clone(),
            files_written: projected.files_written.clone(),
            files_deleted: projected.files_deleted.clone(),
        });
        exported.push(ExportedPr {
            branch: name.clone(),
            base_branch,
            git_sha: String::new(),
            symbols,
            files_written: projected.files_written,
            files_deleted: projected.files_deleted,
            compare_url: None,
            pr_url: None,
            instructions: Some(instructions),
        });
        base_branch = name;
        prev_snap = &slice.snapshot;
    }

    Ok(RenderedSlices {
        exported,
        manifest,
        receipts,
    })
}

/// Export a validated PR or stack directly from the SACE store into a local directory.
pub(super) fn export_pr_to_dir<T>(
    host: &mut impl PrExportHost,
    adapter: &dyn LanguageAdapter,
    repo: Option<&Path>,
    request: &ExportPrRequest,
    git_target: &GitTarget,
    prepare_metadata: impl FnOnce(
        &dyn ObjectStore,
        PrExportRange<'_>,
    ) -> Result<(T, Option<String>), GitBridgeError>,
) -> Result<(ExportPrReport, T), GitBridgeError> {
    // @sace-calls validate_local_request
    let (raw_dir, target_ref, selection) = validate_local_request(request, git_target)?;
    // @sace-calls validate_dest_dir
    let (dest, existing) = validate_dest_dir(raw_dir, repo)?;
    let target_commit_id = host.with_store(|store| store.get_ref(target_ref))?;
    // @sace-calls load_and_plan_offline
    let (base_commit_id, base_git_sha, base, target, plan) = host.with_store(|store| {
        load_and_plan_offline(
            store,
            adapter,
            target_ref,
            &target_commit_id,
            request,
            git_target,
            selection,
        )
    })?;

    let range = PrExportRange {
        base_commit: &base_commit_id,
        head_commit: &target_commit_id,
        base: &base,
        head: &target,
    };
    let (metadata, _body_section) = host.with_store(|store| prepare_metadata(store, range))?;

    let stacked = request.stack || plan.slices.len() > 1;
    let title = request.title.as_deref().unwrap_or(target_ref);
    let dest_display = dest.to_string_lossy().into_owned();
    let manifest_display = dest.join(MANIFEST_FILE).to_string_lossy().into_owned();

    // @sace-calls create_sibling
    let mut staged = if request.dry_run {
        None
    } else {
        let parent = dest
            .parent()
            .ok_or_else(|| GitBridgeError::Invalid("export_dir has no parent directory".into()))?;
        Some(StagingDir::create_sibling(parent, "export")?)
    };

    let ctx = MaterializeCtx {
        request,
        git_target,
        target_ref,
        dest: &dest,
        stage_root: staged.as_ref().map(|s| s.path.as_path()),
    };
    // @sace-calls materialize_local_slices
    let rendered = materialize_local_slices(adapter, &base, &plan, &ctx)?;

    let mut receipts_recorded = 0;
    if let Some(stage) = staged.take() {
        let manifest = LocalPrManifest {
            kind: MANIFEST_KIND.into(),
            schema_version: MANIFEST_SCHEMA_VERSION,
            target_ref: target_ref.to_owned(),
            base_commit_id: base_commit_id.clone(),
            target_commit_id: target_commit_id.clone(),
            base_git_sha: base_git_sha.clone(),
            title: title.to_owned(),
            draft: request.draft,
            stacked,
            slices: rendered.manifest,
        };
        let mut manifest_bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|err| GitBridgeError::Invalid(format!("serialize manifest: {err}")))?;
        manifest_bytes.push(b'\n');
        fs::write(stage.path.join(MANIFEST_FILE), manifest_bytes)?;
        // @sace-calls swap_staged_dir
        swap_staged_dir(stage, &dest, existing)?;
        host.with_store(|store| store.record_export_provenance(&rendered.receipts))?;
        receipts_recorded = rendered.receipts.len();
    }

    Ok((
        ExportPrReport {
            base_git_sha,
            base_commit_id,
            target_commit_id,
            dry_run: request.dry_run,
            pushed: false,
            receipts_recorded,
            slices: rendered.exported,
            export_dir: Some(dest_display),
            manifest_path: (!request.dry_run).then_some(manifest_display),
        },
        metadata,
    ))
}

fn is_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

fn resolve_canonical_target(dest: &Path) -> PathBuf {
    if let Ok(canonical) = sace_host::canonical_plain(dest) {
        return canonical;
    }
    let mut tail = Vec::new();
    let mut current = dest;
    while let Some(parent) = current.parent() {
        if let Some(name) = current.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(mut canonical) = sace_host::canonical_plain(parent) {
            for part in tail.into_iter().rev() {
                canonical.push(part);
            }
            return canonical;
        }
        current = parent;
    }
    dest.to_path_buf()
}

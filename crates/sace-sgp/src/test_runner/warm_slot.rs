//! Warm workspace slot delta-sync, manifest tracking, tracked build-input copies, and dead-slot
//! target reaping.

mod build_inputs;
mod manifest;

#[cfg(all(test, unix))]
mod tests;

#[cfg(test)]
pub(super) use build_inputs::slot_target_base_for;
pub(super) use build_inputs::{
    copy_tracked_build_inputs, is_preserved_slot_child, reap_dead_slot_targets_for,
    tracked_build_inputs,
};
use manifest::placed_state;
pub(super) use manifest::{FileStamp, SlotManifest, SlotRecorder, SlotWant, applied_at};

use super::overlay::{GhostCandidate, WalkScope, walk_overlay};
use super::{
    BUILD_OUTPUT_DIRS, COPY_MAX_BYTES, Materialization, Overlay, PACKAGE_MANIFESTS, SKIP_DIRS,
    SLOT_STAGING_PREFIX, ScaffoldCaps, ScratchDir, SlotSync, WarmSlot, manifest_root, package_root,
    path_error, target_dir_outside_repo,
};
use sace_engine::LanguageAdapter;
use sace_host::{SOURCE_ENCODINGS_PATH, SourceEncoding, SourceEncodings};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Mirror package paths with existing build outputs so the sandbox never exposes those
/// outputs through a package symlink. Only packages with no projected or deleted files
/// anywhere beneath them are eligible to reuse the output.
pub(super) fn prebuilt_package_roots(
    root: &Path,
    sources: &BTreeSet<String>,
    owned: &BTreeSet<&str>,
    touched: &mut BTreeSet<String>,
) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut prebuilt = BTreeSet::new();
    for source in sources {
        for dir in Path::new(source).ancestors().skip(1) {
            if !seen.insert(dir) {
                break;
            }
            let package = root.join(dir);
            if !PACKAGE_MANIFESTS.iter().any(|m| package.join(m).is_file())
                || !BUILD_OUTPUT_DIRS.iter().any(|name| {
                    fs::symlink_metadata(package.join(name))
                        .is_ok_and(|meta| meta.is_dir() || meta.file_type().is_symlink())
                })
            {
                continue;
            }
            touched.extend(
                dir.ancestors()
                    .take_while(|dir| !dir.as_os_str().is_empty())
                    .map(|dir| dir.to_string_lossy().replace('\\', "/")),
            );
            if !owned.iter().any(|path| Path::new(path).starts_with(dir)) {
                prebuilt.insert(dir.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    prebuilt
}

/// Projected snapshot inputs passed to [`materialize_with_adapter`].
pub(super) struct Projection<'a> {
    pub(super) plan: &'a Materialization,
    pub(super) files: &'a BTreeMap<String, String>,
    pub(super) deleted: &'a BTreeSet<&'a str>,
    /// Active language adapter used to prune tracked source files deleted in earlier commits.
    /// `None` disables ghost-file pruning.
    pub(super) adapter: Option<&'a dyn LanguageAdapter>,
}

/// Maximum file size built-in adapters import (`sace-adapter-config`, `text`, `ts`).
/// Disk files larger than this were never imported into a snapshot and must never be pruned
/// as deleted tracked sources.
pub(super) const GHOST_MAX_FILE_BYTES: u64 = sace_adapter_config::ConfigAdapter::MAX_FILE_BYTES;

/// Whether any parent directory component of repo-relative `rel` is hidden (starts with `.`),
/// such as `.claude/settings.json` or `.vscode/settings.json`.
fn has_hidden_dir_component(rel: &str) -> bool {
    let mut parts = rel.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_some() && part.starts_with('.') {
            return true;
        }
    }
    false
}

/// Language reported by `adapter` for `rel` when `adapter` imports it (excluding config-routed
/// non-config files such as lockfiles where `Format::for_path` is `None`).
fn classified_language(adapter: &dyn LanguageAdapter, rel: &str) -> Option<String> {
    let lang = adapter.language_for_path(rel)?;
    if lang == sace_adapter_config::LANGUAGE && sace_adapter_config::Format::for_path(rel).is_none()
    {
        return None;
    }
    Some(lang)
}

/// Whether `rel` is a code file whose package root's source directories should be mirrored so a
/// realpath-resolving module loader never escapes into `repo_root`.
fn is_mirrored_code_file(adapter: Option<&dyn LanguageAdapter>, rel: &str) -> bool {
    if super::exec::is_non_code_path(rel) {
        return false;
    }
    let Some(lang) = adapter.and_then(|a| a.language_for_path(rel)) else {
        return true;
    };
    !matches!(
        lang.as_str(),
        sace_adapter_md::LANGUAGE
            | sace_adapter_text::LANGUAGE
            | sace_adapter_hcl::LANGUAGE
            | sace_adapter_config::LANGUAGE
    )
}

/// Fast O(1) pre-filter for regular disk files that *may* be deleted tracked sources.
///
/// Never flags:
/// - runs without an adapter or with empty `plan.source_paths` (`Snapshot::default()` in tests),
/// - live snapshot containers (`plan.source_paths`) or projected `files`,
/// - files larger than `max_file_bytes` (never imported by adapters),
/// - files under hidden dot-directories (e.g. `.claude/settings.json`),
/// - files skipped by `ConfigAdapter`'s own [`sace_adapter_config::Format::for_path`] (such as
///   generated lockfiles) even when a router's extension table routes `.json` to `config`.
fn is_ghost_candidate(
    adapter: Option<&dyn LanguageAdapter>,
    plan: &Materialization,
    files: &BTreeMap<String, String>,
    rel: &str,
    len: u64,
    max_file_bytes: u64,
) -> bool {
    let Some(adapter) = adapter else {
        return false;
    };
    if plan.source_paths.is_empty()
        || len > max_file_bytes
        || plan.source_paths.contains(rel)
        || files.contains_key(rel)
        || has_hidden_dir_component(rel)
    {
        return false;
    }
    classified_language(adapter, rel).is_some()
}

/// Resolve ghost candidates in ONE batched [`sace_host::WorkspaceDiscovery::check`]:
/// candidates that discovery would NOT import (gitignored files, nested repos, skipped or
/// hidden dirs, files behind symlinked ancestors) are legitimate scaffold files and get
/// placed via [`Overlay::place_file`]; candidates discovery WOULD import are pruned.
fn place_non_ghost_candidates(
    root: &Path,
    candidates: Vec<GhostCandidate>,
    overlay: &mut Overlay,
) -> Result<(), String> {
    if candidates.is_empty() {
        return Ok(());
    }
    let paths: Vec<String> = candidates.iter().map(|c| c.rel.clone()).collect();
    let importable: BTreeSet<String> = sace_host::WorkspaceDiscovery::new(root)
        .skip_dirs(SKIP_DIRS)
        .skip_hidden_dirs(true)
        .root_gitignore(true)
        .check(&paths)
        .paths
        .into_iter()
        .collect();
    for cand in candidates {
        if !importable.contains(&cand.rel) {
            overlay.place_file(&cand.src, &cand.dst, &cand.meta, false)?;
        }
    }
    Ok(())
}

/// Materialize a run with `overlay` (its caps, and the [`SlotRecorder`] of a workspace slot)
/// into `ws` without adapter-based ghost-file pruning (test helper wrapper around
/// [`materialize_with_adapter`]).
#[cfg(test)]
pub(super) fn materialize(
    repo_root: Option<&Path>,
    plan: &Materialization,
    files: &BTreeMap<String, String>,
    deleted: &BTreeSet<&str>,
    ws: &Path,
    keep_real: &BTreeSet<String>,
    overlay: Overlay,
) -> Result<Overlay, String> {
    materialize_with_adapter(
        repo_root,
        &Projection {
            plan,
            files,
            deleted,
            adapter: None,
        },
        ws,
        keep_real,
        overlay,
    )
}

/// Materialize `projection` with `overlay` (its caps, and the [`SlotRecorder`] of a workspace
/// slot) into `ws`: an empty dir, or a warm slot's workspace applied in place. When
/// `projection.adapter` is `Some` and `plan.source_paths` is non-empty, tracked source files on
/// disk in `repo_root` absent from `plan.source_paths` are skipped just like `deleted`.
pub(super) fn materialize_with_adapter(
    repo_root: Option<&Path>,
    projection: &Projection<'_>,
    ws: &Path,
    keep_real: &BTreeSet<String>,
    mut overlay: Overlay,
) -> Result<Overlay, String> {
    let Projection {
        plan,
        files,
        deleted,
        adapter,
    } = *projection;
    if let Some(root) = repo_root {
        // Package roots of every projected / deleted file: their source dirs are mirrored so a
        // realpath-resolving module loader never escapes into repo_root.
        // Narrower project boundaries are safe only when what the command loads is known.
        let bound = if plan.load.anchors.is_empty() || plan.load.unproven.is_some() {
            manifest_root
        } else {
            package_root
        };
        let mut roots: BTreeSet<String> = files
            .keys()
            .map(String::as_str)
            .chain(deleted.iter().copied())
            .filter(|rel| is_mirrored_code_file(adapter, rel))
            .filter_map(|rel| bound(root, rel))
            .collect();
        // The packages the command names, and every module they import, are real files too.
        roots.extend(
            plan.load
                .anchors
                .iter()
                .filter_map(|rel| package_root(root, rel))
                .filter(|package| !package.is_empty()),
        );
        // @sace-calls real_sources
        let mirrored = real_sources(root, adapter, plan, &roots, bound);
        let mut touched: BTreeSet<String> = keep_real.clone();
        touched.insert(String::new());
        for rel in files
            .keys()
            .map(String::as_str)
            .chain(deleted.iter().copied())
            .chain(mirrored.iter().copied())
        {
            let mut acc = String::new();
            for seg in rel
                .split('/')
                .collect::<Vec<_>>()
                .iter()
                .rev()
                .skip(1)
                .rev()
            {
                if !acc.is_empty() {
                    acc.push('/');
                }
                acc.push_str(seg);
                touched.insert(acc.clone());
            }
        }
        let owned: BTreeSet<&str> = files
            .keys()
            .map(String::as_str)
            .chain(deleted.iter().copied())
            .collect();
        if plan.delta {
            overlay.prebuilt_packages =
                prebuilt_package_roots(root, &plan.source_paths, &owned, &mut touched);
        }
        let tracked_inputs = tracked_build_inputs(root);
        for input in &tracked_inputs {
            overlay.tracked_build_dirs.insert(input.output_dir.clone());
            touched.extend(
                input
                    .output_dir
                    .match_indices('/')
                    .map(|(end, _)| input.output_dir[..end].to_owned()),
            );
        }
        for path in overlay
            .isolated_paths
            .iter()
            .chain(overlay.reuse_paths.iter())
        {
            touched.extend(
                path.match_indices('/')
                    .map(|(end, _)| path[..end].to_owned()),
            );
        }
        if overlay.final_ws.is_none() {
            overlay.final_ws = Some(ws.to_path_buf());
        }
        let mut ghost_candidates = Vec::new();
        let is_ghost_candidate = |rel: &str, len: u64| {
            is_ghost_candidate(adapter, plan, files, rel, len, GHOST_MAX_FILE_BYTES)
        };
        walk_overlay(
            &mut overlay,
            root,
            "",
            ws,
            &WalkScope {
                touched: &touched,
                owned: &owned,
                sources: &mirrored,
                is_ghost_candidate: &is_ghost_candidate,
            },
            &mut ghost_candidates,
        )?;
        place_non_ghost_candidates(root, ghost_candidates, &mut overlay)?;
        copy_tracked_build_inputs(root, ws, &tracked_inputs, &owned, &mut overlay)?;
        overlay.copy_prebuilt_dirs()?;
    } else if let Some(deps_ws) = overlay.deps_workspace.clone() {
        if overlay.final_ws.is_none() {
            overlay.final_ws = Some(ws.to_path_buf());
        }
        for dep_name in ["node_modules", ".venv", "venv"] {
            let dep_src = deps_ws.join(dep_name);
            if fs::symlink_metadata(&dep_src).is_ok_and(|m| m.is_dir()) {
                overlay.link_or_mirror_dep_dir(
                    &deps_ws,
                    dep_name,
                    dep_name,
                    &dep_src,
                    &ws.join(dep_name),
                    ws,
                )?;
            }
        }
    }
    let encodings = if let Some(text) = files.get(SOURCE_ENCODINGS_PATH) {
        SourceEncodings::from_bytes(text.as_bytes())?
    } else if deleted.contains(SOURCE_ENCODINGS_PATH) {
        SourceEncodings::default()
    } else {
        repo_root
            .map(SourceEncodings::load)
            .transpose()?
            .unwrap_or_default()
    };
    for (rel, text) in files {
        match encodings.for_path(rel) {
            SourceEncoding::Utf8 => overlay.write_projected(ws, rel, text.as_bytes())?,
            encoding @ SourceEncoding::Latin1 => {
                let bytes = encoding
                    .encode(text.clone())
                    .map_err(|error| format!("cannot encode {rel:?}: {error}"))?;
                overlay.write_projected(ws, rel, &bytes)?;
            }
        }
    }
    overlay.apply_deferred_links()?;
    overlay.sweep_warm_slot(ws)?;
    Ok(overlay)
}

/// A Cargo test slot's stable workspace, delta-synced for one run ([`materialize_slot`]).
pub(super) struct SlotWorkspace {
    pub(super) overlay: Overlay,
    /// The canonical workspace path the command runs in.
    pub(super) workspace: PathBuf,
    pub(super) sync: SlotSync,
}

/// Materialize a run into the STABLE workspace `slot` (issue #93), so every absolute path a build
/// sees (the workspace itself, its path dependencies) is identical across runs and Cargo keeps
/// its incremental fingerprints.
///
/// **Cold** (no recorded `warm` manifest): the run is staged exactly like an ephemeral one
/// ([`materialize_with_adapter`]) in a sibling dir of `slot` (same filesystem), then delta-synced into it
/// ([`SlotSync::sync_dir`]):
///
/// - a file byte-identical to the slot's copy is left alone (same inode, same mtime);
/// - a new or changed file becomes a NEW inode with a fresh mtime ([`place_fresh`]), so Cargo
///   always rebuilds what changed, even when its `repo_root` source is older than the last build;
/// - everything else in the slot (files of earlier runs, whatever the last command created) is
///   removed, never following links;
/// - a directory that is already real in the slot stays real (it is mirrored again instead of
///   becoming one symlink into `repo_root`), so reverting a file there to its `repo_root` version
///   is a rewrite with a fresh mtime, never an old-mtime file behind a symlink.
///
/// **Warm** (`warm` holds the manifest of the slot's last successful run, issue #216): the run is
/// applied IN PLACE ([`SlotRecorder`]) with the same outcome, but without staging a second copy
/// of the overlay or reading any file's bytes. An entry whose source is unchanged (a `repo_root`
/// file's stamp, a projected file's hash, a link's target) AND that is still exactly as the last
/// run left it (its stamp, its link target) is kept as it is: no copy, no `mklink /J`. Whatever
/// the last command changed, created or deleted is restored fresh or removed, and every dir the
/// last run mirrored stays real. The manifest is taken before the slot is touched and recorded
/// again only once the run is fully applied, so a run that fails part-way leaves the next cold.
///
/// `repo_root` is never written: replaced entries are unlinked first, never written through. The
/// caller must hold `slot` (and `warm`) exclusively for the whole run.
pub(super) fn materialize_slot(
    slot: &Path,
    repo_root: Option<&Path>,
    plan: &Materialization,
    files: &BTreeMap<String, String>,
    deleted: &BTreeSet<&str>,
    opts: OverlayOpts<'_>,
    warm: Option<&WarmSlot>,
) -> Result<SlotWorkspace, String> {
    let caps = opts.caps;
    let sandbox = opts.sandbox;
    let deps_workspace = opts.deps_workspace.map(Path::to_path_buf);
    if !target_dir_outside_repo(slot, repo_root) {
        return Err(format!(
            "workspace slot {} must be absolute and outside repo_root",
            slot.display()
        ));
    }
    fs::create_dir_all(slot).map_err(|e| path_error("mkdir", slot, &e))?;
    let workspace = sace_host::canonical_plain(slot)
        .map_err(|e| format!("canonicalize {}: {e}", slot.display()))?;
    let (Some(parent), Some(name)) = (workspace.parent(), workspace.file_name()) else {
        return Err(format!(
            "workspace slot {} has no parent dir",
            workspace.display()
        ));
    };
    if let Some(prev) = warm.and_then(WarmSlot::take) {
        let keep_real: BTreeSet<String> = prev
            .entries
            .iter()
            .filter(|(rel, entry)| entry.want == SlotWant::Dir(true) && !rel.as_os_str().is_empty())
            .map(|(rel, _)| rel.to_string_lossy().replace('\\', "/"))
            .collect();
        let recorder = SlotRecorder {
            ws: workspace.clone(),
            prev: Some(prev.entries),
            racy_from: prev.racy_from,
            ..SlotRecorder::default()
        };
        let overlay = Overlay {
            caps,
            slot: Some(recorder),
            final_ws: Some(workspace.clone()),
            deps_workspace: deps_workspace.clone(),
            ..Overlay::default()
        }
        .with_sandbox(sandbox);
        let projection = Projection {
            plan,
            files,
            deleted,
            adapter: opts.adapter,
        };
        let mut overlay =
            materialize_with_adapter(repo_root, &projection, &workspace, &keep_real, overlay)?;
        let recorder = overlay.slot.take().unwrap_or_default();
        if let Some(handle) = warm {
            handle.store(SlotManifest {
                entries: recorder.next,
                racy_from: applied_at(parent, name),
            });
        }
        let sync = SlotSync {
            state: "warm",
            reused_files: overlay.reused_files,
            reused_bytes: overlay.reused_bytes,
            reused_links: overlay.reused_links,
            ..recorder.sync
        };
        return Ok(SlotWorkspace {
            overlay,
            workspace,
            sync,
        });
    }
    // Cold slot init: reap stale `sace-t/*-p<dead_pid>` dirs belonging to dead PIDs (#301).
    reap_dead_slot_targets_for(&workspace);
    // A compact sibling (`.st-<pid>-<seq>`), never `.<slot name>.staging-<pid>-<seq>`: the
    // staging copy holds the whole projection, so every char of its name counts against
    // Windows' `MAX_PATH` on deep repositories (issue #282).
    let staging = ScratchDir::create_in(parent, SLOT_STAGING_PREFIX)?;
    let mut keep_real = BTreeSet::new();
    slot_real_dirs(&workspace, "", &mut keep_real);
    let overlay = Overlay {
        caps,
        slot: warm.map(|_| SlotRecorder {
            ws: staging.path().to_path_buf(),
            ..SlotRecorder::default()
        }),
        final_ws: Some(workspace.clone()),
        deps_workspace,
        ..Overlay::default()
    }
    .with_sandbox(sandbox);
    let projection = Projection {
        plan,
        files,
        deleted,
        adapter: opts.adapter,
    };
    let mut overlay =
        materialize_with_adapter(repo_root, &projection, staging.path(), &keep_real, overlay)?;
    let mut sync = SlotSync {
        state: "cold",
        ..SlotSync::default()
    };
    sync.sync_dir(staging.path(), &workspace)?;
    drop(staging);
    if let (Some(handle), Some(recorder)) = (warm, overlay.slot.take()) {
        // Stamp what the sync left in the slot: the next run on it is warm.
        let manifest = recorder
            .next
            .into_iter()
            .map(|(rel, mut entry)| {
                entry.placed = placed_state(&workspace.join(&rel));
                (rel, entry)
            })
            .collect();
        handle.store(SlotManifest {
            entries: manifest,
            racy_from: applied_at(parent, name),
        });
    }
    Ok(SlotWorkspace {
        overlay,
        workspace,
        sync,
    })
}

/// Collect (relative to `root`) every REAL directory under `root/rel`, never descending through a
/// link; [`SKIP_DIRS`] and [`BUILD_OUTPUT_DIRS`] are left out (they are never mirrored from
/// `repo_root`).
pub(super) fn slot_real_dirs(root: &Path, rel: &str, out: &mut BTreeSet<String>) {
    let Ok(entries) = fs::read_dir(root.join(rel)) else {
        return;
    };
    for ent in entries.flatten() {
        let name = ent.file_name().to_string_lossy().to_string();
        if SKIP_DIRS.contains(&name.as_str()) || BUILD_OUTPUT_DIRS.contains(&name.as_str()) {
            continue;
        }
        if fs::symlink_metadata(ent.path()).is_ok_and(|meta| meta.is_dir()) {
            let child = if rel.is_empty() {
                name
            } else {
                format!("{rel}/{name}")
            };
            slot_real_dirs(root, &child, out);
            out.insert(child);
        }
    }
}

/// Place the staged file `src` (`meta`) at the free path `dst` as a NEW inode whose mtime is now
/// (a plain byte copy, never a clone, which could carry `repo_root`'s older mtime), so Cargo
/// re-fingerprints it. A file above [`COPY_MAX_BYTES`] (possibly hard-linked to `repo_root`, see
/// [`Overlay::place_file`]) is moved as it is instead and never written.
pub(super) fn place_fresh(src: &Path, dst: &Path, meta: &fs::Metadata) -> Result<(), String> {
    if meta.len() > COPY_MAX_BYTES {
        return fs::rename(src, dst).map_err(|e| format!("rename {}: {e}", dst.display()));
    }
    copy_fresh(src, dst, meta)
}

/// Remove `path` WITHOUT following links: a real directory with its whole tree, anything else
/// (a file, a symlink, a junction) as the entry itself.
pub(super) fn remove_entry(path: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    let removed = if meta.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path).or_else(|_| fs::remove_dir(path))
    };
    removed.map_err(|e| format!("remove {}: {e}", path.display()))
}

/// Whether the regular files `left` (`left_meta`) and `right` (`right_meta`) hold the same bytes
/// with the same permissions (the same inode trivially does). Any read error counts as a
/// difference, so the caller rewrites the file.
pub(super) fn same_file_bytes(
    left: &Path,
    left_meta: &fs::Metadata,
    right: &Path,
    right_meta: &fs::Metadata,
) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if (left_meta.dev(), left_meta.ino()) == (right_meta.dev(), right_meta.ino()) {
            return true;
        }
    }
    if left_meta.len() != right_meta.len() || left_meta.permissions() != right_meta.permissions() {
        return false;
    }
    let (Ok(mut left_file), Ok(mut right_file)) = (fs::File::open(left), fs::File::open(right))
    else {
        return false;
    };
    let mut left_buf = vec![0_u8; 64 * 1024];
    let mut right_buf = vec![0_u8; 64 * 1024];
    loop {
        let (Ok(left_len), Ok(right_len)) = (
            read_full(&mut left_file, &mut left_buf),
            read_full(&mut right_file, &mut right_buf),
        ) else {
            return false;
        };
        if left_len != right_len || left_buf.get(..left_len) != right_buf.get(..right_len) {
            return false;
        }
        if left_len == 0 {
            return true;
        }
    }
}

/// Fill `buf` from `file` as far as it goes; returns the bytes read (`< buf.len()` only at EOF).
pub(super) fn read_full(file: &mut fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while let Some(rest) = buf.get_mut(filled..) {
        if rest.is_empty() {
            break;
        }
        match file.read(rest)? {
            0 => break,
            n => filled += n,
        }
    }
    Ok(filled)
}

/// Copy `src` (`meta`) to the free path `dst` as a NEW inode whose mtime is now (a plain byte
/// copy, never a clone, which could carry the source's older mtime) with `src`'s permissions, so
/// Cargo re-fingerprints it.
pub(super) fn copy_fresh(src: &Path, dst: &Path, meta: &fs::Metadata) -> Result<(), String> {
    let mut from = fs::File::open(src).map_err(|e| format!("read {}: {e}", src.display()))?;
    let mut to = fs::File::create_new(dst).map_err(|e| format!("write {}: {e}", dst.display()))?;
    std::io::copy(&mut from, &mut to).map_err(|e| format!("write {}: {e}", dst.display()))?;
    drop(to);
    fs::set_permissions(dst, meta.permissions())
        .map_err(|e| format!("chmod {}: {e}", dst.display()))
}

/// Overlay policy knobs shared by ephemeral and slotted materialization.
#[derive(Clone, Copy)]
pub(super) struct OverlayOpts<'a> {
    pub(super) caps: ScaffoldCaps,
    pub(super) sandbox: &'a crate::repo_config::SandboxSection,
    pub(super) deps_workspace: Option<&'a Path>,
    /// Active language adapter used to prune tracked source files deleted in earlier commits.
    pub(super) adapter: Option<&'a dyn LanguageAdapter>,
}

/// The sources the workspace holds as real files: those of the mirrored package `roots` and of
/// the load set. An incomplete load set may reach any module, and one run from a linked
/// directory imports the checkout's copy of an edited file, so then every code source is real.
// @sace-calls mirrored_sources
fn real_sources<'a>(
    root: &Path,
    adapter: Option<&dyn LanguageAdapter>,
    plan: &'a Materialization,
    roots: &BTreeSet<String>,
    bound: fn(&Path, &str) -> Option<String>,
) -> BTreeSet<&'a str> {
    let mut real = mirrored_sources(root, adapter, &plan.source_paths, roots, bound);
    real.extend(plan.load.files.iter().map(String::as_str));
    if plan.load.unproven.is_some() {
        real.extend(
            plan.source_paths
                .iter()
                .map(String::as_str)
                .filter(|rel| is_mirrored_code_file(adapter, rel)),
        );
    }
    real
}

/// Source paths beneath each touched package root that must be mirrored as real files.
/// When the repository root itself is a package (`""`), only root-owned code files are
/// mirrored so nested subpackages (`libs/*`, `apps/*`, ...) remain symlinked.
fn mirrored_sources<'a>(
    root: &Path,
    adapter: Option<&dyn LanguageAdapter>,
    source_paths: &'a BTreeSet<String>,
    roots: &BTreeSet<String>,
    bound: fn(&Path, &str) -> Option<String>,
) -> BTreeSet<&'a str> {
    let has_root_pkg = roots.contains("");
    let mut dir_pkg_roots: BTreeMap<&str, Option<String>> = BTreeMap::new();
    source_paths
        .iter()
        .map(String::as_str)
        .filter(|p| {
            roots.iter().any(|r| {
                !r.is_empty()
                    && p.strip_prefix(r.as_str())
                        .is_some_and(|t| t.starts_with('/'))
            }) || (has_root_pkg && is_mirrored_code_file(adapter, p) && {
                let parent = p.rsplit_once('/').map_or("", |(dir, _)| dir);
                dir_pkg_roots
                    .entry(parent)
                    .or_insert_with(|| bound(root, p))
                    .as_deref()
                    == Some("")
            })
        })
        .collect()
}

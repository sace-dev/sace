//! Sparse overlay materialization and symlink/copy/junction helpers for [`super::execute`].

use super::warm_slot::{FileStamp, remove_entry, same_file_bytes};
use super::{
    COPY_MAX_BYTES, LARGE_COPY_BUDGET_BYTES, SKIP_DIRS, ScaffoldCaps, SlotRecorder, SlotWant,
};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Limit directory traversal and metadata for optional prebuilt output copies.
pub(super) const PREBUILT_ARTIFACT_MAX_ENTRIES: usize = 4_096;

/// Copy a complete small artifact tree. Count entries and bytes before copying so a large
/// tree is omitted whole. Only real directories and independent regular files are installed.
pub(super) fn copy_prebuilt_tree(
    src: &Path,
    dst: &Path,
    entries_left: &mut usize,
    max_bytes: u64,
) -> Result<Option<(usize, u64)>, String> {
    *entries_left -= 1;
    let mut dirs = vec![PathBuf::new()];
    let mut index = 0;
    let mut files = Vec::new();
    let mut bytes = 0_u64;
    while let Some(rel) = dirs.get(index).cloned() {
        index += 1;
        let dir = src.join(&rel);
        let children = fs::read_dir(&dir).map_err(|e| format!("readdir {}: {e}", dir.display()))?;
        for entry in children {
            if *entries_left == 0 {
                return Ok(None);
            }
            *entries_left -= 1;
            let entry = entry.map_err(|e| format!("readdir {}: {e}", dir.display()))?;
            let path = entry.path();
            let meta =
                fs::symlink_metadata(&path).map_err(|e| format!("stat {}: {e}", path.display()))?;
            if meta.is_dir() {
                dirs.push(rel.join(entry.file_name()));
            } else if meta.is_file() {
                bytes = bytes.saturating_add(meta.len());
                if bytes > max_bytes {
                    return Ok(None);
                }
                files.push(rel.join(entry.file_name()));
            }
        }
    }
    for dir in dirs {
        let path = dst.join(dir);
        fs::create_dir(&path).map_err(|e| format!("mkdir {}: {e}", path.display()))?;
    }
    for rel in &files {
        let path = src.join(rel);
        fs::copy(&path, dst.join(rel)).map_err(|e| format!("copy {}: {e}", path.display()))?;
    }
    Ok(Some((files.len(), bytes)))
}

/// Disk file in a touched directory that looks like a deleted adapter-owned source file
/// pending a batched [`sace_host::WorkspaceDiscovery::check`] verification.
pub(super) struct GhostCandidate {
    pub(super) rel: String,
    pub(super) src: PathBuf,
    pub(super) dst: PathBuf,
    pub(super) meta: fs::Metadata,
}

/// Path-classification inputs for [`walk_overlay`].
pub(super) struct WalkScope<'a> {
    pub(super) touched: &'a BTreeSet<String>,
    pub(super) owned: &'a BTreeSet<&'a str>,
    pub(super) sources: &'a BTreeSet<&'a str>,
    /// Fast pre-filter for regular files `(rel, byte_len)` that may be deleted tracked sources.
    /// Matching files are collected into `ghost_candidates` for ONE batched discovery check so
    /// gitignored files, nested repos, and non-importable paths are never falsely pruned.
    pub(super) is_ghost_candidate: &'a dyn Fn(&str, u64) -> bool,
}

/// Mirror `root/rel` into `ws/rel` using `scope`: touched subdirs recurse, untouched subdirs
/// become ONE symlink, build outputs are queued for safe copying or omitted, untouched files
/// are copied as independent inodes ([`Overlay::place_file`]), `owned` paths are skipped, and
/// regular files matching `scope.is_ghost_candidate` are collected into `ghost_candidates`
/// (symlinks are never treated as ghost sources because discovery never imports symlinks).
pub(super) fn walk_overlay(
    overlay: &mut Overlay,
    root: &Path,
    rel: &str,
    ws: &Path,
    scope: &WalkScope<'_>,
    ghost_candidates: &mut Vec<GhostCandidate>,
) -> Result<(), String> {
    let dir = root.join(rel);
    let Ok(entries) = fs::read_dir(&dir) else {
        // A touched dir that only exists in the snapshot (new package): nothing to mirror.
        return Ok(());
    };
    let dst_dir = ws.join(rel);
    overlay.real_dir(&dst_dir, true)?;
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(fs::DirEntry::file_name);
    let is_composer_pkg = dir.join("composer.json").is_file();
    let mut seen_names = BTreeSet::new();
    for ent in entries {
        let name = ent.file_name().to_string_lossy().to_string();
        seen_names.insert(name.clone());
        let child = if rel.is_empty() {
            name.clone()
        } else {
            format!("{rel}/{name}")
        };
        let src = ent.path();
        let dst = ws.join(&child);
        let meta =
            fs::symlink_metadata(&src).map_err(|e| format!("stat {}: {e}", src.display()))?;
        if meta.is_dir() {
            if SKIP_DIRS.contains(&name.as_str()) {
                continue;
            }
            if overlay.tracked_build_dirs.contains(&child) {
                overlay.isolated_build_dirs += 1;
                continue;
            }
            let has_owned = scope.owned.iter().any(|p| {
                *p == child.as_str()
                    || p.strip_prefix(child.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            });
            let dep_override = matches!(name.as_str(), "node_modules" | ".venv" | "venv")
                .then(|| overlay.deps_workspace.as_ref().map(|d| d.join(&child)))
                .flatten()
                .filter(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()));
            if let Some(dep_src) = dep_override
                && !has_owned
            {
                overlay.link_or_mirror_dep_dir(root, &child, &name, &dep_src, &dst, ws)?;
            } else if !has_owned && overlay.is_reused(&child, &name) {
                overlay.link_or_mirror_dep_dir(root, &child, &name, &src, &dst, ws)?;
            } else if scope.touched.contains(&child) || (is_composer_pkg && name == "bin") {
                walk_overlay(overlay, root, &child, ws, scope, ghost_candidates)?;
            } else if overlay.is_isolated(&child, &name) {
                overlay.isolated_build_dirs += 1;
                if overlay.prebuilt_packages.contains(rel) {
                    overlay.prebuilt_dirs.push((src, dst));
                }
            } else {
                overlay.link_or_mirror_dep_dir(root, &child, &name, &src, &dst, ws)?;
            }
        } else if meta.file_type().is_symlink() {
            if scope.owned.contains(child.as_str()) {
                continue;
            }
            if overlay.is_isolated(&child, &name) {
                // A linked build-output dir (`dist -> ../shared/dist`) would let the command
                // write outside the sandbox: omit it too.
                overlay.isolated_build_dirs += 1;
            } else if !scope.touched.contains(&child)
                && let Ok(target) = fs::read_link(&src)
            {
                overlay.link_entry(&dst, SlotWant::Link(target.clone()), || {
                    link_any(&target, &dst)
                })?;
            }
        } else if meta.is_file() {
            if scope.owned.contains(child.as_str()) || is_store_file(&name) {
                continue;
            }
            if (scope.is_ghost_candidate)(child.as_str(), meta.len()) {
                ghost_candidates.push(GhostCandidate {
                    rel: child,
                    src,
                    dst,
                    meta,
                });
                continue;
            }
            overlay.place_file(&src, &dst, &meta, scope.sources.contains(child.as_str()))?;
        }
    }
    // #222 H2: link branch-installed `node_modules` / `.venv` from `deps-workspace/<branch>`
    // even when `repo_root` itself has no installed copy yet.
    if let Some(deps_ws) = overlay.deps_workspace.clone() {
        for dep_name in ["node_modules", ".venv", "venv"] {
            if seen_names.contains(dep_name) {
                continue;
            }
            let child = if rel.is_empty() {
                dep_name.to_owned()
            } else {
                format!("{rel}/{dep_name}")
            };
            let has_owned = scope.owned.iter().any(|p| {
                *p == child.as_str()
                    || p.strip_prefix(child.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            });
            if has_owned {
                continue;
            }
            let dep_src = deps_ws.join(&child);
            if fs::symlink_metadata(&dep_src).is_ok_and(|m| m.is_dir()) {
                overlay.link_or_mirror_dep_dir(
                    root,
                    &child,
                    dep_name,
                    &dep_src,
                    &ws.join(&child),
                    ws,
                )?;
            }
        }
    }
    Ok(())
}

/// Sparse overlay builder statistics.
#[derive(Debug, Default)]
pub(super) struct Overlay {
    pub(super) copied_files: usize,
    pub(super) copied_bytes: u64,
    pub(super) cloned_files: usize,
    pub(super) cloned_bytes: u64,
    /// Bytes of files above [`COPY_MAX_BYTES`] copied so far (against the large-copy budget).
    pub(super) large_copied_bytes: u64,
    pub(super) hardlinked_files: usize,
    pub(super) linked_dirs: usize,
    pub(super) isolated_build_dirs: usize,
    /// Untouched files a warm slot already held unchanged: kept, not copied this run.
    pub(super) reused_files: usize,
    pub(super) reused_bytes: u64,
    /// Links (untouched dirs, `repo_root` symlinks) a warm slot already held: not relinked.
    pub(super) reused_links: usize,
    /// Workspace-slot bookkeeping ([`SlotRecorder`]); `None` for an ephemeral workspace.
    pub(super) slot: Option<SlotRecorder>,
    /// Scaffold caps this run enforces ([`Overlay::admit`]).
    pub(super) caps: ScaffoldCaps,
    /// Unchanged packages with disk build outputs (delta projection only).
    pub(super) prebuilt_packages: BTreeSet<String>,
    /// Output trees eligible for a bounded, independent copy after the ordinary overlay.
    pub(super) prebuilt_dirs: Vec<(PathBuf, PathBuf)>,
    /// Build trees seeded exclusively from tracked Git inputs.
    pub(super) tracked_build_dirs: BTreeSet<String>,
    /// Repo-relative directory paths from `[sandbox] reuse`.
    pub(super) reuse_paths: BTreeSet<String>,
    /// Single-segment directory names from `[sandbox] reuse`.
    pub(super) reuse_names: BTreeSet<String>,
    /// Repo-relative directory paths from `[sandbox] isolate`.
    pub(super) isolated_paths: BTreeSet<String>,
    /// Single-segment directory names from `[sandbox] isolate`.
    pub(super) isolated_names: BTreeSet<String>,
    /// Workspace symlinks deferred until all workspace dirs and projected files exist.
    pub(super) deferred_links: Vec<(PathBuf, PathBuf)>,
    /// Final workspace root (differs from `ws` during cold-slot staging).
    pub(super) final_ws: Option<PathBuf>,
    /// Per-branch `install_packages` dependency workspace (`deps-workspace/<branch>`, #222 H2).
    pub(super) deps_workspace: Option<PathBuf>,
}

pub(super) fn is_store_file(name: &str) -> bool {
    name.contains(".sace.db") || name.ends_with(".db-wal") || name.ends_with(".db-shm")
}

impl Overlay {
    /// Mirror `root/rel` into `ws/rel`: touched subdirs recurse, untouched subdirs become ONE
    /// symlink, and build outputs are queued for safe copying or omitted,
    /// untouched files are copied as independent inodes ([`Overlay::place_file`]), and `owned`
    /// paths (projected or deleted by the snapshot) are left for the caller.
    #[cfg(test)]
    pub(super) fn walk(
        &mut self,
        root: &Path,
        rel: &str,
        ws: &Path,
        touched: &BTreeSet<String>,
        owned: &BTreeSet<&str>,
        sources: &BTreeSet<&str>,
    ) -> Result<(), String> {
        let mut candidates = Vec::new();
        walk_overlay(
            self,
            root,
            rel,
            ws,
            &WalkScope {
                touched,
                owned,
                sources,
                is_ghost_candidate: &|_, _| false,
            },
            &mut candidates,
        )
    }

    /// Copy complete small output trees after ordinary scaffold files have used their budget. A
    /// warm slot re-copies them every run (they are small), replacing whatever is there.
    pub(super) fn copy_prebuilt_dirs(&mut self) -> Result<(), String> {
        let scaffold_files =
            self.copied_files + self.cloned_files + self.hardlinked_files + self.reused_files;
        let mut entries_left = self
            .caps
            .max_files
            .saturating_sub(scaffold_files)
            .min(PREBUILT_ARTIFACT_MAX_ENTRIES);
        let mut bytes_left = self
            .caps
            .max_bytes
            .saturating_sub(self.copied_bytes + self.cloned_bytes + self.reused_bytes)
            .min(COPY_MAX_BYTES);
        for (src, dst) in std::mem::take(&mut self.prebuilt_dirs) {
            if entries_left == 0 {
                break;
            }
            if self.warm() && fs::symlink_metadata(&dst).is_ok() {
                remove_entry(&dst)?;
            }
            if let Some((files, bytes)) =
                copy_prebuilt_tree(&src, &dst, &mut entries_left, bytes_left)?
            {
                bytes_left -= bytes;
                self.copied_files += files;
                self.copied_bytes += bytes;
                self.isolated_build_dirs -= 1;
                self.record_slot_entry(&dst, SlotWant::Prebuilt);
            }
        }
        Ok(())
    }

    /// Refuse one more scaffold file of `len` bytes (`0` for a hard link) when placing it would
    /// exceed the run's [`ScaffoldCaps`]: more than `max_files` files, or more than `max_bytes`
    /// copied bytes. The error names the knob that raises the cap.
    pub(super) fn admit(&self, len: u64) -> Result<(), String> {
        let files =
            self.copied_files + self.cloned_files + self.hardlinked_files + self.reused_files;
        if files >= self.caps.max_files {
            return Err(format!(
                "run_tests scaffold cap exceeded: more than {} untouched repo_root files would be \
                 placed into the workspace (raise SACE_RUN_TESTS_MAX_SCAFFOLD_FILES, or run from \
                 a narrower package)",
                self.caps.max_files
            ));
        }
        let bytes = self
            .copied_bytes
            .saturating_add(self.cloned_bytes)
            .saturating_add(self.reused_bytes);
        if bytes.saturating_add(len) > self.caps.max_bytes {
            return Err(format!(
                "run_tests scaffold cap exceeded: more than {} bytes of untouched repo_root files \
                 would be copied into the workspace (raise SACE_RUN_TESTS_MAX_SCAFFOLD_BYTES)",
                self.caps.max_bytes
            ));
        }
        Ok(())
    }

    /// Place the untouched file `src` (`meta`) of a touched dir at `dst` as an INDEPENDENT
    /// inode: `std::fs::copy` (a copy-on-write clone on APFS / reflink filesystems, so writes by
    /// the test command never reach `repo_root`). Small non-source files count as `copied`,
    /// sources and budgeted large files as `cloned`; only a file above [`COPY_MAX_BYTES`] past
    /// [`LARGE_COPY_BUDGET_BYTES`] is hard-linked (a symlink across devices). A warm slot keeps
    /// the copy (or link) it already holds of an unchanged source as it is (`reused_files`).
    pub(super) fn place_file(
        &mut self,
        src: &Path,
        dst: &Path,
        meta: &fs::Metadata,
        source: bool,
    ) -> Result<(), String> {
        let len = meta.len();
        let large = len > COPY_MAX_BYTES;
        let link = large && self.large_copied_bytes.saturating_add(len) > LARGE_COPY_BUDGET_BYTES;
        self.admit(if link { 0 } else { len })?;
        let want = SlotWant::Scaffold(FileStamp::of(meta), link);
        let same_bytes =
            || fs::symlink_metadata(dst).is_ok_and(|now| same_file_bytes(src, meta, dst, &now));
        if self.reuse_slot_entry(dst, &want, same_bytes)? {
            if link {
                self.hardlinked_files += 1;
            } else {
                if large {
                    self.large_copied_bytes += len;
                }
                self.reused_files += 1;
                self.reused_bytes += len;
            }
            return Ok(());
        }
        if link {
            if fs::hard_link(src, dst).is_err() {
                // Cross-device (or no hard-link support): a symlink, still 0 bytes.
                link_dir(src, dst)?;
            }
            self.hardlinked_files += 1;
            // Linking changed the source's ctime: stamp it as it is now, or no later warm run
            // could reuse the link.
            let linked = fs::symlink_metadata(src)
                .map_or(want, |now| SlotWant::Scaffold(FileStamp::of(&now), true));
            self.record_slot_entry(dst, linked);
            return Ok(());
        }
        self.copy_file(src, dst, meta)?;
        if large {
            self.large_copied_bytes += len;
        }
        if source || large {
            self.cloned_files += 1;
            self.cloned_bytes += len;
        } else {
            self.copied_files += 1;
            self.copied_bytes += len;
        }
        self.record_slot_entry(dst, want);
        Ok(())
    }

    /// Materialize a Composer `vendor/` directory inside the sandbox so `__DIR__` inside
    /// `vendor/composer/autoload_*.php` resolves to the sandbox root instead of `repo_root`, while
    /// symlinking every vendor package directory (`vendor/<org>`, `vendor/bin`, ...).
    pub(super) fn mirror_composer_vendor(&mut self, src: &Path, dst: &Path) -> Result<(), String> {
        self.real_dir(dst, false)?;
        let entries = fs::read_dir(src).map_err(|e| format!("readdir {}: {e}", src.display()))?;
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(fs::DirEntry::file_name);
        for ent in entries {
            let name = ent.file_name().to_string_lossy().to_string();
            let child_src = ent.path();
            let child_dst = dst.join(&name);
            let meta = fs::symlink_metadata(&child_src)
                .map_err(|e| format!("stat {}: {e}", child_src.display()))?;
            if meta.is_dir() && name == "composer" {
                self.copy_dir_tree(&child_src, &child_dst)?;
            } else if meta.is_dir() {
                if self.link_entry(&child_dst, SlotWant::DirLink(child_src.clone()), || {
                    link_dir(&child_src, &child_dst)
                })? {
                    self.linked_dirs += 1;
                }
            } else if meta.file_type().is_symlink() {
                if let Ok(target) = fs::read_link(&child_src) {
                    self.link_entry(&child_dst, SlotWant::Link(target.clone()), || {
                        link_any(&target, &child_dst)
                    })?;
                }
            } else if meta.is_file() {
                self.copy_scaffold(&child_src, &child_dst, &meta)?;
            }
        }
        Ok(())
    }

    /// Recursively copy a small metadata directory (e.g. `vendor/composer/`) into the sandbox.
    pub(super) fn copy_dir_tree(&mut self, src: &Path, dst: &Path) -> Result<(), String> {
        self.real_dir(dst, false)?;
        let entries = fs::read_dir(src).map_err(|e| format!("readdir {}: {e}", src.display()))?;
        let mut entries: Vec<_> = entries.flatten().collect();
        entries.sort_by_key(fs::DirEntry::file_name);
        for ent in entries {
            let child_src = ent.path();
            let child_dst = dst.join(ent.file_name());
            let meta = fs::symlink_metadata(&child_src)
                .map_err(|e| format!("stat {}: {e}", child_src.display()))?;
            if meta.is_dir() {
                self.copy_dir_tree(&child_src, &child_dst)?;
            } else if meta.is_file() {
                self.copy_scaffold(&child_src, &child_dst, &meta)?;
            } else if meta.file_type().is_symlink()
                && let Ok(target) = fs::read_link(&child_src)
            {
                self.link_entry(&child_dst, SlotWant::Link(target.clone()), || {
                    link_any(&target, &child_dst)
                })?;
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
pub(super) fn link_any(target: &Path, dst: &Path) -> Result<(), String> {
    sace_host::link_any(target, dst).map_err(|e| format!("link {}: {e}", dst.display()))
}

#[cfg(windows)]
pub(super) fn link_any(target: &Path, dst: &Path) -> Result<(), String> {
    sace_host::link_any(target, dst).map_err(|e| format!("link {}: {e}", dst.display()))
}

#[cfg(all(test, windows))]
pub(super) fn junction(target: &Path, dst: &Path) -> Result<(), String> {
    sace_host::junction(target, dst).map_err(|e| e.to_string())
}

#[cfg(not(any(unix, windows)))]
pub(super) fn link_any(target: &Path, dst: &Path) -> Result<(), String> {
    Err(format!(
        "cannot link {} -> {}: this platform has no symlink support in run_tests",
        dst.display(),
        target.display()
    ))
}

pub(super) fn link_dir(src: &Path, dst: &Path) -> Result<(), String> {
    let abs = sace_host::canonical_plain(src)
        .map_err(|e| format!("canonicalize {}: {e}", src.display()))?;
    link_any(&abs, dst)
}

/// Normalize a canonical path before passing it as a child working directory.
#[cfg(all(test, windows))]
pub(super) fn plain_path(path: PathBuf) -> PathBuf {
    if cfg!(windows) {
        sace_host::plain_path(&path)
    } else {
        path
    }
}

#[cfg(all(test, windows))]
pub(super) fn strip_verbatim_drive(path: &str) -> Option<&str> {
    sace_host::strip_verbatim_drive(path)
}

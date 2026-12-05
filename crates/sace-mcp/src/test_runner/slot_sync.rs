//! Stable test-slot workspace sync metrics (`SlotSync`) and warm-slot state handle (`WarmSlot`).

use super::warm_slot::{self, place_fresh, same_file_bytes};
use super::{PreparedTestRun, path_error};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// What delta-syncing a staged run into a stable test-slot workspace did
/// ([`materialize_slot`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SlotSync {
    /// Files byte-identical to the slot's copy, left untouched (same inode, same mtime).
    pub unchanged_files: usize,
    /// New or changed files placed as fresh inodes (mtime: now).
    pub written_files: usize,
    /// Symlinks (re)created because they were new or pointed elsewhere.
    pub relinked: usize,
    /// Stale entries removed: left by an earlier run, or created by its command.
    pub removed_entries: usize,
    /// `warm` when only this run's delta was applied IN PLACE over the slot's last successful
    /// run (issue #216), keeping every untouched file and link the slot still held unchanged;
    /// `cold` when the whole overlay was staged and synced into the slot.
    pub state: &'static str,
    /// Untouched `repo_root` files of touched dirs a warm slot already held unchanged: kept,
    /// NOT copied (not in the report's `copied_files` / `cloned_files`).
    pub reused_files: usize,
    pub reused_bytes: u64,
    /// Untouched directories (and `repo_root` symlinks) a warm slot already held as links:
    /// kept, NOT relinked (not in the report's `linked_dirs`; on Windows, no `mklink /J`).
    pub reused_links: usize,
}

impl SlotSync {
    /// Make the real directory `to` hold exactly what the staged directory `from` holds, never
    /// following a link on either side: stale entries of `to` are removed, byte-identical files
    /// are kept as they are (inode and mtime), every other file is placed as a fresh inode
    /// ([`place_fresh`]), links are recreated verbatim and real subdirectories recurse. Entries
    /// moved out of `from` are gone from it afterwards.
    pub(super) fn sync_dir(&mut self, from: &Path, to: &Path) -> Result<(), String> {
        let mut wanted: BTreeMap<std::ffi::OsString, fs::Metadata> = BTreeMap::new();
        for ent in fs::read_dir(from).map_err(|e| format!("readdir {}: {e}", from.display()))? {
            let ent = ent.map_err(|e| format!("readdir {}: {e}", from.display()))?;
            let path = ent.path();
            let meta =
                fs::symlink_metadata(&path).map_err(|e| format!("stat {}: {e}", path.display()))?;
            wanted.insert(ent.file_name(), meta);
        }
        for ent in fs::read_dir(to).map_err(|e| format!("readdir {}: {e}", to.display()))? {
            let ent = ent.map_err(|e| format!("readdir {}: {e}", to.display()))?;
            if !wanted.contains_key(&ent.file_name()) {
                warm_slot::remove_entry(&ent.path())?;
                self.removed_entries += 1;
            }
        }
        for (name, meta) in &wanted {
            let (src, dst) = (from.join(name), to.join(name));
            let have = fs::symlink_metadata(&dst).ok();
            if meta.is_dir() {
                if !have.as_ref().is_some_and(fs::Metadata::is_dir) {
                    if have.is_some() {
                        warm_slot::remove_entry(&dst)?;
                        self.removed_entries += 1;
                    }
                    fs::create_dir(&dst).map_err(|e| path_error("mkdir", &dst, &e))?;
                }
                self.sync_dir(&src, &dst)?;
            } else if meta.file_type().is_symlink() {
                let target =
                    fs::read_link(&src).map_err(|e| format!("readlink {}: {e}", src.display()))?;
                let same = have.as_ref().is_some_and(|h| h.file_type().is_symlink())
                    && fs::read_link(&dst).is_ok_and(|t| t == target);
                if !same {
                    if have.is_some() {
                        warm_slot::remove_entry(&dst)?;
                    }
                    fs::rename(&src, &dst).map_err(|e| path_error("rename", &dst, &e))?;
                    self.relinked += 1;
                }
            } else if meta.is_file() {
                let unchanged = have.as_ref().is_some_and(|h| {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt as _;
                        if ((h.permissions().mode() ^ meta.permissions().mode()) & 0o111) != 0 {
                            return false;
                        }
                    }
                    h.is_file() && same_file_bytes(&src, meta, &dst, h)
                });
                if unchanged {
                    self.unchanged_files += 1;
                } else {
                    if have.is_some() {
                        warm_slot::remove_entry(&dst)?;
                    }
                    place_fresh(&src, &dst, meta)?;
                    self.written_files += 1;
                }
            }
        }
        Ok(())
    }
}

/// Warm state of ONE stable workspace slot (issue #216): the manifest of what the slot's last
/// successful materialization placed (keyed by path relative to the workspace), so the next run
/// on the slot applies only its delta IN PLACE ([`materialize_slot`]) instead of re-staging the
/// whole overlay and byte-comparing it. A cheap shared handle: the slot's owner keeps one per
/// workspace directory and, like the directory itself, hands it to one run at a time.
#[derive(Debug, Clone, Default)]
pub struct WarmSlot(std::sync::Arc<std::sync::Mutex<Option<warm_slot::SlotManifest>>>);

impl WarmSlot {
    /// Whether the next run on this slot applies only its delta (a manifest is recorded).
    pub fn is_warm(&self) -> bool {
        self.manifest().is_some()
    }

    fn manifest(&self) -> std::sync::MutexGuard<'_, Option<warm_slot::SlotManifest>> {
        // The manifest is only ever replaced whole: a panicked holder leaves a consistent one.
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Take the manifest out (`None`: no successful run yet, or the last one failed part-way).
    pub(super) fn take(&self) -> Option<warm_slot::SlotManifest> {
        self.manifest().take()
    }

    pub(super) fn store(&self, manifest: warm_slot::SlotManifest) {
        *self.manifest() = Some(manifest);
    }
}

/// [`PreparedTestRun`] seen through its warm-slot builder (issue #216).
type PreparedWarmRun = PreparedTestRun;

impl PreparedWarmRun {
    /// [`Self::with_workspace_slot`] with the slot's [`WarmSlot`] state (issue #216): once a run
    /// on `dir` succeeded, the next one applies only its delta in place, keeping every untouched
    /// file and link the slot still holds unchanged, instead of re-staging the whole overlay
    /// ([`materialize_slot`]). `warm` must be `dir`'s own state, held exclusively with it.
    #[must_use]
    pub fn with_warm_workspace_slot(mut self, dir: &Path, warm: &WarmSlot) -> Self {
        self.workspace_slot = Some(dir.to_path_buf());
        self.warm_slot = Some(warm.clone());
        self
    }
}

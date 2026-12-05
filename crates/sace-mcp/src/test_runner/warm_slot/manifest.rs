//! Warm-slot file stamps, manifest tracking, and in-place entry reuse (`SlotRecorder`).

use super::{copy_fresh, remove_entry, same_file_bytes};
use crate::test_runner::{Overlay, SlotSync, write_new_file};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// What `symlink_metadata` says about a file, enough to tell that it was rewritten, replaced or
/// truncated since it was recorded: length and mtime everywhere, plus inode and ctime on unix
/// (which no unprivileged process can set back). A same-length rewrite within one timestamp tick
/// of the stamp keeps every field equal: [`SlotManifest::racy_from`] re-checks such entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::test_runner) struct FileStamp {
    pub(in crate::test_runner) len: u64,
    pub(in crate::test_runner) modified: Option<std::time::SystemTime>,
    pub(in crate::test_runner) inode: u64,
    pub(in crate::test_runner) changed: (i64, i64),
}

impl FileStamp {
    pub(in crate::test_runner) fn of(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        let (inode, changed) = {
            use std::os::unix::fs::MetadataExt as _;
            (meta.ino(), (meta.ctime(), meta.ctime_nsec()))
        };
        #[cfg(not(unix))]
        let (inode, changed) = (0, (0, 0));
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            inode,
            changed,
        }
    }
}

/// What a workspace-slot entry is on disk, never following links.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::test_runner) enum Placed {
    Dir,
    /// A link (a symlink, or an NTFS junction) and its target as read back.
    Link(PathBuf),
    File(FileStamp),
    /// Anything that cannot be read back (an unreadable link, a socket): never reused.
    Unknown,
}

/// The [`Placed`] state of `path` (`None`: nothing is there).
pub(in crate::test_runner) fn placed_state(path: &Path) -> Option<Placed> {
    let meta = fs::symlink_metadata(path).ok()?;
    Some(if meta.file_type().is_symlink() {
        fs::read_link(path).map_or(Placed::Unknown, Placed::Link)
    } else if meta.is_dir() {
        Placed::Dir
    } else if meta.is_file() {
        Placed::File(FileStamp::of(&meta))
    } else {
        Placed::Unknown
    })
}

/// What the overlay placed at a workspace-slot path, and from what. An entry of the previous run
/// is reused only when this run wants exactly the same thing AND the entry is still as placed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::test_runner) enum SlotWant {
    /// A real directory; `true`: mirrored from `repo_root` by the walk (it stays real next run).
    Dir(bool),
    /// ONE link to the untouched `repo_root` directory at this source path.
    DirLink(PathBuf),
    /// A `repo_root` symlink, recreated with this verbatim target.
    Link(PathBuf),
    /// An untouched `repo_root` file with this source stamp; `true`: hard-linked to it.
    Scaffold(FileStamp, bool),
    /// A projected file with this sha256 of its text.
    Projected(String),
    /// A Git build input identified by blob object ID and executable mode.
    BuildInput(String, bool),
    /// A small prebuilt output tree copied whole: re-copied every run, never swept into.
    Prebuilt,
}

/// One entry of a warm slot's manifest ([`WarmSlot`]): what was wanted there and how it was left
/// once placed (`None`: nothing, e.g. a link to a dangling target that was skipped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::test_runner) struct SlotEntry {
    pub(in crate::test_runner) want: SlotWant,
    pub(in crate::test_runner) placed: Option<Placed>,
}

/// What an [`Overlay`] places into a workspace slot ([`WarmSlot`]). With the previous run's
/// manifest (`prev`, a WARM run) it applies the run IN PLACE: an entry is kept when this run wants
/// exactly what was placed there and it is still as placed; anything else at its path is removed
/// (never followed) and placed fresh; and [`SlotRecorder::sweep`] then removes every entry this
/// run did not place. Without one (a cold run into a fresh staging dir) it only records.
#[derive(Debug, Default)]
pub(in crate::test_runner) struct SlotRecorder {
    /// The directory the overlay is written into.
    pub(in crate::test_runner) ws: PathBuf,
    pub(in crate::test_runner) prev: Option<BTreeMap<PathBuf, SlotEntry>>,
    /// `prev`'s [`SlotManifest::racy_from`].
    pub(in crate::test_runner) racy_from: Option<std::time::SystemTime>,
    /// This run's manifest, keyed by path relative to `ws`.
    pub(in crate::test_runner) next: BTreeMap<PathBuf, SlotEntry>,
    /// What applying the run in place did (warm runs only).
    pub(in crate::test_runner) sync: SlotSync,
}

impl SlotRecorder {
    pub(in crate::test_runner) fn rel(&self, path: &Path) -> PathBuf {
        path.strip_prefix(&self.ws).unwrap_or(path).to_path_buf()
    }

    pub(in crate::test_runner) fn warm(&self) -> bool {
        self.prev.is_some()
    }

    /// Warm runs: `true` when the previous run placed exactly `want` at `dst` and it is still as
    /// placed (it joins this run's manifest as it is); otherwise whatever is at `dst` is removed,
    /// never followed, so the caller places it fresh. A file stamped no earlier than the last
    /// apply finished is racy (a same-length rewrite in that tick leaves its stamp equal): it is
    /// reused only when `same_bytes` confirms its content. Cold runs: always `false`.
    pub(in crate::test_runner) fn reuse(
        &mut self,
        dst: &Path,
        want: &SlotWant,
        same_bytes: impl FnOnce() -> bool,
    ) -> Result<bool, String> {
        let rel = self.rel(dst);
        let racy_from = self.racy_from;
        let Some(prev) = self.prev.as_mut() else {
            return Ok(false);
        };
        let now = placed_state(dst);
        if let Some(entry) = prev.remove(&rel)
            && entry.want == *want
            && entry.placed == now
            && now != Some(Placed::Unknown)
            && !matches!(&entry.placed, Some(Placed::File(stamp)) if racy_from
                .is_none_or(|from| stamp.modified.is_none_or(|at| at >= from)) && !same_bytes())
        {
            if matches!(
                want,
                SlotWant::Scaffold(..) | SlotWant::Projected(_) | SlotWant::BuildInput(..)
            ) {
                self.sync.unchanged_files += 1;
            }
            self.next.insert(rel, entry);
            return Ok(true);
        }
        if now.is_some() {
            remove_entry(dst)?;
        }
        Ok(false)
    }

    /// Record that `want` was just placed at `dst`: stamped now on a warm run, after the sync
    /// into the slot on a cold one.
    pub(in crate::test_runner) fn placed(&mut self, dst: &Path, want: SlotWant) {
        let rel = self.rel(dst);
        let placed = if self.warm() {
            match want {
                SlotWant::Link(_) | SlotWant::DirLink(_) => self.sync.relinked += 1,
                SlotWant::Scaffold(..) | SlotWant::Projected(_) | SlotWant::BuildInput(..) => {
                    self.sync.written_files += 1;
                }
                SlotWant::Dir(_) | SlotWant::Prebuilt => {}
            }
            placed_state(dst)
        } else {
            None
        };
        self.next.insert(rel, SlotEntry { want, placed });
    }

    /// Warm runs: remove, never following links, every entry under `dir` this run did not place:
    /// whatever the previous command created, and whatever this run no longer wants (files of
    /// deleted containers, dirs that became links, stale build outputs).
    pub(in crate::test_runner) fn sweep(&mut self, dir: &Path) -> Result<(), String> {
        let entries = fs::read_dir(dir)
            .map_err(|e| format!("readdir {}: {e}", dir.display()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("readdir {}: {e}", dir.display()))?;
        for ent in entries {
            let path = ent.path();
            let placed_dir = self
                .next
                .get(&self.rel(&path))
                .map(|entry| matches!(entry.want, SlotWant::Dir(_)));
            match placed_dir {
                Some(true) => {
                    if ent.file_type().is_ok_and(|kind| kind.is_dir()) {
                        self.sweep(&path)?;
                    }
                }
                Some(false) => {}
                None => {
                    remove_entry(&path)?;
                    self.sync.removed_entries += 1;
                }
            }
        }
        Ok(())
    }
}

/// [`Overlay`] seen through its workspace-slot placement methods (issue #216).
pub(in crate::test_runner) type SlotPlacement = Overlay;

/// Workspace-slot placement ([`SlotRecorder`]): every entry the overlay places goes through these,
/// so a warm slot keeps what it already holds and an ephemeral workspace is built as before.
impl SlotPlacement {
    pub(in crate::test_runner) fn warm(&self) -> bool {
        self.slot.as_ref().is_some_and(SlotRecorder::warm)
    }

    /// [`SlotRecorder::reuse`]; `same_bytes` confirms a racy entry's content.
    pub(in crate::test_runner) fn reuse_slot_entry(
        &mut self,
        dst: &Path,
        want: &SlotWant,
        same_bytes: impl FnOnce() -> bool,
    ) -> Result<bool, String> {
        match self.slot.as_mut() {
            Some(slot) => slot.reuse(dst, want, same_bytes),
            None => Ok(false),
        }
    }

    pub(in crate::test_runner) fn record_slot_entry(&mut self, dst: &Path, want: SlotWant) {
        if let Some(slot) = self.slot.as_mut() {
            slot.placed(dst, want);
        }
    }

    /// Make `dst` a REAL directory (`mirrored`: one the walk mirrors from `repo_root`). A warm
    /// slot keeps a real directory already there and removes anything else first, never
    /// following it (a link a test left there must not redirect writes into `repo_root`); a
    /// fresh workspace creates it with its parents.
    pub(in crate::test_runner) fn real_dir(
        &mut self,
        dst: &Path,
        mirrored: bool,
    ) -> Result<(), String> {
        if self.warm() {
            let found = fs::symlink_metadata(dst);
            if !found.as_ref().is_ok_and(fs::Metadata::is_dir) {
                if found.is_ok() {
                    remove_entry(dst)?;
                }
                fs::create_dir(dst).map_err(|e| format!("mkdir {}: {e}", dst.display()))?;
            }
        } else {
            fs::create_dir_all(dst).map_err(|e| format!("mkdir {}: {e}", dst.display()))?;
        }
        if let Some(slot) = self.slot.as_mut() {
            let rel = slot.rel(dst);
            let mirrored = mirrored
                || slot
                    .next
                    .get(&rel)
                    .is_some_and(|entry| entry.want == SlotWant::Dir(true));
            let entry = SlotEntry {
                want: SlotWant::Dir(mirrored),
                placed: Some(Placed::Dir),
            };
            slot.next.insert(rel, entry);
        }
        Ok(())
    }

    /// Place the link `want` at `dst` with `make` unless a warm slot already holds it; `true`
    /// when a link was created (`false`: kept, counted in `reused_links`).
    pub(in crate::test_runner) fn link_entry(
        &mut self,
        dst: &Path,
        want: SlotWant,
        make: impl FnOnce() -> Result<(), String>,
    ) -> Result<bool, String> {
        // A link is only ever reused with the exact target it was read back with.
        if self.reuse_slot_entry(dst, &want, || true)? {
            self.reused_links += 1;
            return Ok(false);
        }
        make()?;
        self.record_slot_entry(dst, want);
        Ok(true)
    }

    /// Copy `src` to the free path `dst`: `fs::copy` (a clone where supported) into a fresh
    /// workspace, a fresh-mtime byte copy ([`copy_fresh`]) into a warm slot, so Cargo
    /// re-fingerprints a file restored after a test changed it.
    pub(in crate::test_runner) fn copy_file(
        &self,
        src: &Path,
        dst: &Path,
        meta: &fs::Metadata,
    ) -> Result<(), String> {
        if self.warm() {
            copy_fresh(src, dst, meta)
        } else {
            fs::copy(src, dst)
                .map(drop)
                .map_err(|e| format!("copy {}: {e}", src.display()))
        }
    }

    /// Place a small untouched metadata file (Composer's `vendor/autoload.php` and
    /// `vendor/composer/`) as a `copied` file, or keep a warm slot's unchanged copy.
    pub(in crate::test_runner) fn copy_scaffold(
        &mut self,
        src: &Path,
        dst: &Path,
        meta: &fs::Metadata,
    ) -> Result<(), String> {
        let len = meta.len();
        self.admit(len)?;
        let want = SlotWant::Scaffold(FileStamp::of(meta), false);
        let same_bytes =
            || fs::symlink_metadata(dst).is_ok_and(|now| same_file_bytes(src, meta, dst, &now));
        if self.reuse_slot_entry(dst, &want, same_bytes)? {
            self.reused_files += 1;
            self.reused_bytes += len;
            return Ok(());
        }
        self.copy_file(src, dst, meta)?;
        self.copied_files += 1;
        self.copied_bytes += len;
        self.record_slot_entry(dst, want);
        Ok(())
    }

    /// Write the projected `text` at `ws/rel` as a brand-new file ([`write_new_file`]). A warm
    /// slot first makes every parent a real directory, and keeps its copy of a byte-identical
    /// file as it is (inode and mtime: Cargo sees no change).
    pub(in crate::test_runner) fn write_projected(
        &mut self,
        ws: &Path,
        rel: &str,
        text: &str,
    ) -> Result<(), String> {
        if self.slot.is_none() {
            return write_new_file(ws, rel, text);
        }
        if self.warm() {
            let parents: Vec<&Path> = Path::new(rel)
                .ancestors()
                .skip(1)
                .filter(|dir| !dir.as_os_str().is_empty())
                .collect();
            for dir in parents.into_iter().rev() {
                let known = self.slot.as_ref().is_some_and(|slot| {
                    slot.next
                        .get(dir)
                        .is_some_and(|entry| matches!(entry.want, SlotWant::Dir(_)))
                });
                if !known {
                    self.real_dir(&ws.join(dir), false)?;
                }
            }
        }
        let dst = ws.join(rel);
        let hash = sace_model::sha256_hex(text.as_bytes());
        let same_bytes =
            || fs::read(&dst).is_ok_and(|bytes| sace_model::sha256_hex(&bytes) == hash);
        let want = SlotWant::Projected(hash.clone());
        if self.reuse_slot_entry(&dst, &want, same_bytes)? {
            return Ok(());
        }
        write_new_file(ws, rel, text)?;
        self.record_slot_entry(&dst, want);
        Ok(())
    }

    /// Warm slot only: remove every entry of the workspace `ws` this run did not place
    /// ([`SlotRecorder::sweep`]).
    pub(in crate::test_runner) fn sweep_warm_slot(&mut self, ws: &Path) -> Result<(), String> {
        match self.slot.as_mut() {
            Some(slot) if slot.warm() => slot.sweep(ws),
            _ => Ok(()),
        }
    }
}

/// What a warm slot's last successful run placed ([`WarmSlot`]), and the filesystem time its
/// apply finished ([`applied_at`]). An entry stamped at or after `racy_from` may have been
/// rewritten within the same timestamp tick, leaving every stamp field equal (like git's "racy"
/// index entries), so its bytes are compared before it is reused.
#[derive(Debug, Clone, Default)]
pub(in crate::test_runner) struct SlotManifest {
    pub(in crate::test_runner) entries: BTreeMap<PathBuf, SlotEntry>,
    pub(in crate::test_runner) racy_from: Option<std::time::SystemTime>,
}

/// The filesystem's "now" once a slot run is fully applied: the mtime of a fresh marker file next
/// to the slot `parent/name` (`None` when it cannot be written: every file then counts as racy).
pub(in crate::test_runner) fn applied_at(
    parent: &Path,
    name: &std::ffi::OsStr,
) -> Option<std::time::SystemTime> {
    let marker = parent.join(format!(".{}.applied", name.to_string_lossy()));
    fs::remove_file(&marker).ok();
    fs::File::create_new(&marker)
        .and_then(|file| file.metadata())
        .and_then(|meta| meta.modified())
        .ok()
}

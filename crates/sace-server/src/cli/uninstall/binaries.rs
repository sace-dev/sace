//! Binary and sticky-session sweeping for `sace uninstall`.

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde_json::Value;

use super::super::Result;
use super::safety::build_windows_self_delete_args;
use super::{ActionItem, DeferredSelfDelete};

/// Known SACE executable stems eligible for deletion in `--bin-dir`.
const SACE_BIN_STEMS: &[&str] = &[
    "sace",
    "sgp",
    "sace-server",
    "sace-hammer",
    "sace-adapter-rs",
    "sace-mcp",
];

/// Rollback staging directory managed by SACE installers in `--bin-dir`.
/// This is the ONLY directory name eligible for recursive removal in `--bin-dir`.
const SACE_ROLLBACK_DIR: &str = ".sace-rollback";

/// Install-metadata files/directories managed by SACE installers in `--bin-dir`.
const SACE_BIN_EXTRAS: &[&str] = &[".sace-install.json", SACE_ROLLBACK_DIR];

/// Sticky-session directory name under `SACE_HOME` / `--data-dir`.
const SESSIONS_DIR: &str = "sgp-sessions";

/// A single known SACE entry discovered in `--bin-dir`.
#[derive(Debug, Clone)]
pub(super) struct PlannedBinEntry {
    pub(super) path: PathBuf,
    pub(super) is_dir: bool,
    pub(super) is_current_exe: bool,
}

fn is_sace_rollback_dir(name: &str) -> bool {
    if cfg!(windows) {
        name.eq_ignore_ascii_case(SACE_ROLLBACK_DIR)
    } else {
        name == SACE_ROLLBACK_DIR
    }
}

fn strip_tail_variant(name: &str) -> &str {
    for suffix in [
        ".pdb", ".d", ".new", ".old", ".bak", ".PDB", ".NEW", ".OLD", ".BAK",
    ] {
        if let Some(stem) = name.strip_suffix(suffix) {
            return stem;
        }
    }
    if let Some((stem, stamp)) = name.rsplit_once(".old-")
        && !stamp.is_empty()
        && stamp
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return stem;
    }
    name
}

// @sace-calls strip_tail_variant
fn strip_bin_suffixes(name: &str) -> &str {
    let without_tail = strip_tail_variant(name);
    without_tail
        .strip_suffix(".exe")
        .or_else(|| without_tail.strip_suffix(".EXE"))
        .unwrap_or(without_tail)
}

/// Returns `true` only for known SACE binaries, their platform/backup variants, and installer
/// metadata in `--bin-dir`. Never matches unrelated user executables.
// @sace-calls strip_bin_suffixes
pub(super) fn is_sace_bin_entry(name: &str) -> bool {
    let candidate = if cfg!(windows) {
        name.to_ascii_lowercase()
    } else {
        name.to_owned()
    };
    if SACE_BIN_EXTRAS.contains(&candidate.as_str()) {
        return true;
    }
    let stem = strip_bin_suffixes(&candidate);
    SACE_BIN_STEMS.contains(&stem)
}

/// Discover all known SACE binary entries inside `bin_dir` in deterministic sorted order.
///
/// Only `.sace-rollback` is eligible for directory removal; unrelated user directories that
/// happen to share a SACE binary or metadata name (e.g. `<bin-dir>/sace/`) are skipped.
// @sace-calls is_sace_bin_entry
// @sace-calls is_sace_rollback_dir
pub(super) fn plan_bin_sweep(
    bin_dir: &Path,
    current_exe: Option<&Path>,
) -> Result<Vec<PlannedBinEntry>> {
    let meta = match fs::symlink_metadata(bin_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(format!("cannot inspect {}: {err}", bin_dir.display()).into()),
    };
    if !meta.is_dir() && !bin_dir.is_dir() {
        return Err(format!("--bin-dir is not a directory: {}", bin_dir.display()).into());
    }
    let current_canon = current_exe
        .map(|exe| sace_host::canonical_plain(exe).unwrap_or_else(|_| sace_host::plain_path(exe)));
    let mut entries = Vec::new();
    for entry in fs::read_dir(bin_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !is_sace_bin_entry(name_str) {
            continue;
        }
        let path = entry.path();
        let entry_meta = fs::symlink_metadata(&path)?;
        let is_dir = entry_meta.is_dir() && !entry_meta.file_type().is_symlink();
        if is_dir && !is_sace_rollback_dir(name_str) {
            continue;
        }
        let is_current_exe = !is_dir
            && current_canon.as_ref().is_some_and(|cur| {
                let path_canon = sace_host::canonical_plain(&path)
                    .unwrap_or_else(|_| sace_host::plain_path(&path));
                &path_canon == cur
            });
        entries.push(PlannedBinEntry {
            path,
            is_dir,
            is_current_exe,
        });
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(entries)
}

/// Remove (or preview removing) the planned SACE binaries. On Windows, the running executable is
/// deferred to a detached `cmd.exe` helper rather than unlinked in place.
// @sace-calls build_windows_self_delete_args
// @sace-calls is_sace_rollback_dir
pub(super) fn remove_bin_entries(
    entries: &[PlannedBinEntry],
    dry_run: bool,
) -> Result<(Vec<ActionItem>, Option<DeferredSelfDelete>)> {
    let mut actions = Vec::with_capacity(entries.len());
    let mut deferred = None;
    for entry in entries {
        if entry.is_current_exe && cfg!(windows) {
            let args = build_windows_self_delete_args(&entry.path)?;
            deferred = Some(DeferredSelfDelete {
                path: entry.path.clone(),
                command: "cmd.exe".to_owned(),
                args,
                scheduled: !dry_run,
            });
            actions.push(ActionItem {
                target: entry.path.display().to_string(),
                action: "defer_self_delete".to_owned(),
                applied: !dry_run,
            });
            continue;
        }
        let action = if entry.is_dir {
            if !entry
                .path
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(is_sace_rollback_dir)
            {
                continue;
            }
            if !dry_run {
                fs::remove_dir_all(&entry.path)?;
            }
            "remove_dir"
        } else {
            if !dry_run {
                fs::remove_file(&entry.path)?;
            }
            "remove_file"
        };
        actions.push(ActionItem {
            target: entry.path.display().to_string(),
            action: action.to_owned(),
            applied: !dry_run,
        });
    }
    Ok((actions, deferred))
}

fn normalize_origin(origin: &str) -> &str {
    origin.trim().trim_end_matches('/')
}

// @sace-calls normalize_origin
fn session_matches_origin(path: &Path, expected_origin: &str) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    value
        .get("origin")
        .and_then(Value::as_str)
        .is_some_and(|origin| normalize_origin(origin) == expected_origin)
}

/// Discover sticky session JSON files in `<data_dir>/sgp-sessions/`, optionally filtered to one
/// `--origin <url>`.
// @sace-calls normalize_origin
// @sace-calls session_matches_origin
pub(super) fn plan_session_sweep(
    data_dir: &Path,
    origin_filter: Option<&str>,
) -> Result<Vec<PathBuf>> {
    let sessions_dir = data_dir.join(SESSIONS_DIR);
    let meta = match fs::symlink_metadata(&sessions_dir) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(format!("cannot inspect {}: {err}", sessions_dir.display()).into()),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Ok(Vec::new());
    }
    let normalized_filter = origin_filter.map(normalize_origin);
    let mut matched = Vec::new();
    for entry in fs::read_dir(&sessions_dir)? {
        let entry = entry?;
        let path = entry.path();
        let entry_meta = fs::symlink_metadata(&path)?;
        if entry_meta.file_type().is_symlink() || !entry_meta.is_file() {
            continue;
        }
        if path.extension().and_then(std::ffi::OsStr::to_str) != Some("json") {
            continue;
        }
        if let Some(expected) = normalized_filter
            && !session_matches_origin(&path, expected)
        {
            continue;
        }
        matched.push(path);
    }
    matched.sort();
    Ok(matched)
}

/// Remove (or preview removing) the selected sticky session files and prune the empty directory.
pub(super) fn remove_sessions(
    data_dir: &Path,
    paths: &[PathBuf],
    dry_run: bool,
) -> Result<Vec<ActionItem>> {
    let mut actions = Vec::with_capacity(paths.len());
    for path in paths {
        if !dry_run {
            fs::remove_file(path)?;
        }
        actions.push(ActionItem {
            target: path.display().to_string(),
            action: "remove_session".to_owned(),
            applied: !dry_run,
        });
    }
    if !dry_run && !paths.is_empty() {
        let _ = fs::remove_dir(data_dir.join(SESSIONS_DIR));
    }
    Ok(actions)
}

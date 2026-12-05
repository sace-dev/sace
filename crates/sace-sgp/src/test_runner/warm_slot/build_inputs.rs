//! Committed Git build-input streaming and dead-slot target reaping.

use super::SlotWant;
use crate::test_runner::{BUILD_OUTPUT_DIRS, Overlay, SKIP_DIRS, is_store_file};
use sace_engine::validate_container_path;
use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::process::Command;

/// A committed Git artifact below an otherwise isolated build-output directory.
pub(in crate::test_runner) struct TrackedBuildInput {
    pub(in crate::test_runner) path: String,
    pub(in crate::test_runner) output_dir: String,
    pub(in crate::test_runner) oid: String,
    pub(in crate::test_runner) executable: bool,
}

/// Read the backing checkout's committed tree and objects without inheriting a client Git override.
pub(in crate::test_runner) fn build_input_git(root: &Path) -> Command {
    let mut git = sace_host::command("git");
    git.arg("-C").arg(root);
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        git.env_remove(key);
    }
    git.env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1");
    git
}

/// Find regular assets committed below build-output paths. Read HEAD, rather than the index
/// or checkout, so staged and local generated artifacts do not become test inputs.
pub(in crate::test_runner) fn tracked_build_inputs(root: &Path) -> Vec<TrackedBuildInput> {
    let Ok(output) = build_input_git(root)
        .args(["ls-tree", "-rz", "HEAD", "--", "."])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    output
        .stdout
        .split(|byte| *byte == 0)
        .filter_map(|entry| {
            let (meta, path) = std::str::from_utf8(entry).ok()?.split_once('\t')?;
            if validate_container_path(path).is_err()
                || path.split('/').any(|name| SKIP_DIRS.contains(&name))
                || path.rsplit('/').next().is_some_and(is_store_file)
            {
                return None;
            }
            let mut fields = meta.split_ascii_whitespace();
            let (mode, kind, oid) = (fields.next()?, fields.next()?, fields.next()?);
            if !matches!(mode, "100644" | "100755")
                || kind != "blob"
                || !matches!(oid.len(), 40 | 64)
                || !oid.bytes().all(|byte| byte.is_ascii_hexdigit())
            {
                return None;
            }
            let output_dir = Path::new(path)
                .ancestors()
                .skip(1)
                .filter(|dir| {
                    dir.file_name()
                        .and_then(std::ffi::OsStr::to_str)
                        .is_some_and(|name| BUILD_OUTPUT_DIRS.contains(&name))
                })
                .last()?;
            Some(TrackedBuildInput {
                path: path.to_owned(),
                output_dir: output_dir.to_str()?.to_owned(),
                oid: oid.to_owned(),
                executable: mode == "100755",
            })
        })
        .collect()
}

/// Record committed inputs in the slot manifest and stream only the blobs that need copying.
/// Every copy is independent of the checkout and consumes the normal scaffold budget.
pub(in crate::test_runner) fn copy_tracked_build_inputs(
    root: &Path,
    ws: &Path,
    inputs: &[TrackedBuildInput],
    owned: &BTreeSet<&str>,
    overlay: &mut Overlay,
) -> Result<(), String> {
    use std::io::{BufRead, BufReader, Read as _};
    use std::process::Stdio;

    let mut missing = Vec::new();
    for input in inputs
        .iter()
        .filter(|input| !owned.contains(input.path.as_str()))
    {
        let parents: Vec<&Path> = Path::new(&input.path)
            .ancestors()
            .skip(1)
            .filter(|dir| !dir.as_os_str().is_empty())
            .collect();
        for dir in parents.into_iter().rev() {
            let known = overlay.slot.as_ref().is_some_and(|slot| {
                slot.next
                    .get(dir)
                    .is_some_and(|entry| matches!(entry.want, SlotWant::Dir(_)))
            });
            if !known {
                overlay.real_dir(&ws.join(dir), false)?;
            }
        }
        let dest = ws.join(&input.path);
        let want = SlotWant::BuildInput(input.oid.clone(), input.executable);
        // A timestamp-racy copy is refreshed from the blob instead of trusting its stamp.
        if overlay.reuse_slot_entry(&dest, &want, || false)? {
            let len = fs::symlink_metadata(&dest)
                .map_err(|e| format!("stat tracked build input {}: {e}", input.path))?
                .len();
            overlay.admit(len)?;
            overlay.reused_files += 1;
            overlay.reused_bytes += len;
        } else {
            missing.push((input, dest, want));
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let mut git = build_input_git(root)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("read tracked build inputs: {e}"))?;
    let mut input_pipe = git.stdin.take().ok_or("missing Git input pipe")?;
    let mut output = BufReader::new(git.stdout.take().ok_or("missing Git output pipe")?);
    let result: Result<(), String> = (|| {
        for (input, dest, want) in missing {
            let copy = || -> Result<(), String> {
                writeln!(input_pipe, "{}", input.oid).map_err(|e| e.to_string())?;
                let mut header = String::new();
                output.read_line(&mut header).map_err(|e| e.to_string())?;
                let mut fields = header.split_ascii_whitespace();
                if fields.next() != Some(input.oid.as_str()) || fields.next() != Some("blob") {
                    return Err("Git did not return the committed blob".into());
                }
                let len = fields
                    .next()
                    .and_then(|field| field.parse::<u64>().ok())
                    .ok_or("Git did not return a valid blob size")?;
                overlay.admit(len)?;

                let mut file = fs::File::create_new(&dest).map_err(|e| e.to_string())?;
                let copied = std::io::copy(&mut output.by_ref().take(len), &mut file)
                    .map_err(|e| e.to_string())?;
                let mut separator = [0];
                if copied != len
                    || output.read_exact(&mut separator).is_err()
                    || separator != [b'\n']
                {
                    return Err("Git returned an incomplete blob".into());
                }
                #[cfg(unix)]
                if input.executable {
                    use std::os::unix::fs::PermissionsExt as _;
                    file.set_permissions(fs::Permissions::from_mode(0o755))
                        .map_err(|e| e.to_string())?;
                }
                overlay.copied_files += 1;
                overlay.copied_bytes += len;
                overlay.record_slot_entry(&dest, want);
                Ok(())
            };
            copy().map_err(|e| format!("copy tracked build input {}: {e}", input.path))?;
        }
        Ok(())
    })();
    drop(input_pipe);
    if result.is_err() {
        let _ = git.kill();
    }
    let status = git
        .wait()
        .map_err(|e| format!("wait for Git build inputs: {e}"));
    result?;
    if !status?.success() {
        return Err("Git failed while reading tracked build inputs".into());
    }
    Ok(())
}

/// Children of a target directory that belong to SACE slot workspaces/staging or sibling slots
/// and must never be counted toward or removed by a single slot's artifact prune.
pub(in crate::test_runner) fn is_preserved_slot_child(name: &str) -> bool {
    crate::scratch_gc::parse_slot_workspace_pid(name).is_some()
        || crate::scratch_gc::parse_slot_staging_pid(name).is_some()
        || name.starts_with("slot-")
}

/// If `path` lives inside a SACE `sace-t/<hash>-p<pid>` (or legacy `sace-test-target/...`)
/// directory tree, return the scratch base directory above `sace-t` so dead sibling PID target
/// directories can be reaped on cold slot init (issue #301).
pub(in crate::test_runner) fn slot_target_base_for(path: &Path) -> Option<&Path> {
    let mut cur = path.parent();
    for _ in 0..3 {
        let dir = cur?;
        if dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| crate::scratch_gc::TARGET_ROOTS.contains(&name))
        {
            return dir.parent();
        }
        cur = dir.parent();
    }
    None
}

/// Reap dead-PID `sace-t/*-p<dead_pid>` orphan target directories in the scratch base owning
/// `slot_path`, delegating to [`crate::scratch_gc::reap_dead_targets_in`].
pub(in crate::test_runner) fn reap_dead_slot_targets_for(slot_path: &Path) {
    if let Some(base) = slot_target_base_for(slot_path) {
        let _ = crate::scratch_gc::reap_dead_targets_in(base);
    }
}

//! Command execution, process-group timeout management, and child environment sandboxing.

use super::warm_slot::{OverlayOpts, Projection, materialize_with_adapter};
use super::{
    CommandBatch, CommandRunReport, Materialization, Overlay, PACKAGE_MANIFESTS, READER_GRACE,
    RustcWrapper, ScratchDir, TestRunReport, TestRunSpec, WarmSlot, cargo_target_dir,
    child_path_var, fast_rust_flags, is_owned_slot_target_dir, isolated_go_dir,
    isolated_swift_scratch_dir, materialize_slot, path_error, program_resolves,
    prune_target_dir_if_over_budget, safe_rustc_wrapper, wall_clock_now,
};
use crate::runner_port::{exe_name, flag_value, with_local_runner};
use sace_engine::slice::{MemberIndex, strip_banner};
use sace_engine::{LanguageAdapter, ObjectStore, validate_container_path};
use sace_model::{Commit, ContainerId};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// Container paths a committed snapshot may have deleted relative to the files in `repo_root`:
/// those of its immediate parents and of the oldest surviving ancestor snapshots (root commits
/// when intact, or the earliest surviving snapshots whose parents were reclaimed by GC).
pub(crate) fn committed_reference_paths(
    store: &dyn ObjectStore,
    commit: &Commit,
) -> BTreeSet<String> {
    let mut snaps: BTreeSet<String> = BTreeSet::new();
    for p in &commit.parents {
        if let Ok(c) = store.get_commit(p)
            && store.has_snapshot(&c.snapshot_id)
        {
            snaps.insert(c.snapshot_id);
        }
    }
    if let Ok(ancestors) = store.ancestors(&commit.commit_id) {
        let mut commits: BTreeMap<String, Commit> = BTreeMap::new();
        let mut alive: BTreeMap<String, bool> = BTreeMap::new();
        for a in ancestors {
            if let Ok(c) = store.get_commit(&a) {
                let has = store.has_snapshot(&c.snapshot_id);
                alive.insert(a.clone(), has);
                commits.insert(a, c);
            }
        }
        for (cid, c) in &commits {
            if !alive.get(cid).copied().unwrap_or(false) {
                continue;
            }
            let is_frontier = c.parents.is_empty()
                || c.parents
                    .iter()
                    .any(|p| !alive.get(p).copied().unwrap_or(false));
            if is_frontier {
                snaps.insert(c.snapshot_id.clone());
            }
        }
    }
    let mut out = BTreeSet::new();
    for sid in snaps {
        if let Ok(paths) = store.container_paths_in_snapshot(&sid) {
            out.extend(paths);
        }
    }
    out
}

pub(super) fn execute(
    adapter: &dyn LanguageAdapter,
    repo_root: Option<&Path>,
    plan: &Materialization,
    spec: &TestRunSpec,
    tx_id: Option<u64>,
    workspace_slot: Option<(&Path, Option<&WarmSlot>)>,
    batch: Option<&CommandBatch>,
) -> Result<TestRunReport, String> {
    let started = wall_clock_now();

    // 1. Project the planned containers (banner stripped) through a one-pass member index.
    let idx = MemberIndex::new(&plan.snapshot);
    let all: BTreeSet<ContainerId>;
    let project = if let Some(p) = &plan.project {
        p
    } else {
        all = plan.snapshot.containers.keys().cloned().collect();
        &all
    };
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    for cid in project {
        let proj = idx
            .project(adapter, cid)
            .map_err(|e| format!("project_container({cid}) failed: {e}"))?;
        for (rel, text) in proj.files {
            validate_container_path(&rel).map_err(|e| e.to_string())?;
            files.insert(rel, strip_banner(&text));
        }
    }
    let deleted: BTreeSet<&str> = plan
        .deleted_paths
        .iter()
        .map(String::as_str)
        .filter(|p| !files.contains_key(*p))
        .collect();

    // 2. Sparse overlay of `repo_root` (never written to), then the projected files: into a
    //    test slot's STABLE workspace (applied in place over a warm slot, issue #216, else
    //    staged, then delta-synced, so absolute paths and unchanged files' mtimes survive and
    //    Cargo stays incremental, issue #93), else into a fresh ephemeral scratch dir (also the
    //    fallback when the slot cannot be used).
    let caps = spec.config.scaffold;
    let opts = OverlayOpts {
        caps,
        sandbox: &spec.sandbox,
        deps_workspace: spec.deps_workspace.as_deref(),
        adapter: Some(adapter),
    };
    let slotted = workspace_slot
        .map(|(slot, warm)| materialize_slot(slot, repo_root, plan, &files, &deleted, opts, warm));
    let (overlay, ws, scratch, workspace_sync, slot_note) = match slotted {
        Some(Ok(slot)) => (slot.overlay, slot.workspace, None, Some(slot.sync), None),
        other => {
            let slot_note = other.and_then(Result::err).map(|e| {
                format!("workspace slot unavailable ({e}): ran in an ephemeral workspace")
            });
            let scratch = ScratchDir::create()?;
            let ws = scratch.path().to_path_buf();
            let projection = Projection {
                plan,
                files: &files,
                deleted: &deleted,
                adapter: Some(adapter),
            };
            let overlay = materialize_with_adapter(
                repo_root,
                &projection,
                &ws,
                &BTreeSet::new(),
                Overlay {
                    caps,
                    deps_workspace: spec.deps_workspace.clone(),
                    ..Overlay::default()
                }
                .with_sandbox(&spec.sandbox),
            )?;
            (overlay, ws, Some(scratch), None, slot_note)
        }
    };
    let projection_note = match (plan.note.clone(), slot_note) {
        (Some(planned), Some(slot)) => Some(format!("{planned}; {slot}")),
        (planned, slot) => planned.or(slot),
    };
    let materialize_ms = elapsed_ms(started);

    // Only prune an exclusively-owned per-process SACE Cargo slot target dir (`<per_process>/slot-*`),
    // never a cross-process shared `SACE_CARGO_TARGET_DIR`, user-supplied `CARGO_TARGET_DIR`, or
    // non-Cargo test run (#301).
    if workspace_slot.is_some() {
        let target_dir = cargo_target_dir(spec, repo_root);
        if is_owned_slot_target_dir(&target_dir, repo_root) {
            let _ = prune_target_dir_if_over_budget(&target_dir, spec.config.slot_target_max_bytes);
        }
    }

    let run_dir = working_directory(&ws, spec.cwd.as_deref())?;
    let (outcome, commands) = match batch {
        Some(batch) => {
            let (summary, commands) = execute_batch(batch, spec, &run_dir, repo_root)?;
            (summary, Some(commands))
        }
        None => (
            spawn_and_wait(spec, &run_dir, repo_root)?.noting_timeout(spec),
            None,
        ),
    };
    let report = TestRunReport {
        commands,
        passed: !outcome.timed_out && outcome.success,
        exit_code: outcome.exit_code,
        timed_out: outcome.timed_out,
        duration_ms: outcome.duration_ms,
        snapshot_id: plan.snapshot.snapshot_id.clone(),
        tx_id,
        stdout: outcome.stdout,
        stderr: outcome.stderr,
        truncated: outcome.truncated,
        workspace: ws.display().to_string(),
        workspace_sync,
        projection_mode: if plan.delta { "delta" } else { "full" }.to_string(),
        files_projected: files.len(),
        scaffold_files: overlay.copied_files
            + overlay.cloned_files
            + overlay.hardlinked_files
            + overlay.reused_files,
        copied_files: overlay.copied_files,
        copied_bytes: overlay.copied_bytes,
        cloned_files: overlay.cloned_files,
        cloned_bytes: overlay.cloned_bytes,
        hardlinked_files: overlay.hardlinked_files,
        linked_dirs: overlay.linked_dirs,
        isolated_build_dirs: overlay.isolated_build_dirs,
        deleted_files: deleted.len(),
        materialize_ms,
        projection_note,
        impacted_tests: None,
        impact_note: None,
        impact_selection: None,
        cached: false,
        original_duration_ms: None,
        cache_miss_reason: None,
    };
    drop(scratch);
    Ok(report)
}

pub(super) fn working_directory(workspace: &Path, cwd: Option<&str>) -> Result<PathBuf, String> {
    let Some(cwd) = cwd else {
        return Ok(workspace.to_path_buf());
    };
    let dir = workspace.join(cwd);
    if !dir.is_dir() {
        return Err(format!(
            "run_tests: working directory `{cwd}` does not exist in the workspace"
        ));
    }
    Ok(dir)
}

pub(super) fn execute_batch(
    batch: &CommandBatch,
    spec: &TestRunSpec,
    run_dir: &Path,
    repo_root: Option<&Path>,
) -> Result<(Outcome, Vec<CommandRunReport>), String> {
    let mut reports = Vec::with_capacity(batch.commands.len());
    for (command, args) in &batch.commands {
        let mut command_spec = spec.clone();
        command_spec.command.clone_from(command);
        command_spec.args.clone_from(args);
        let actual_spec = with_local_runner(command_spec, repo_root);
        let started = wall_clock_now();
        let outcome = spawn_and_wait(&actual_spec, run_dir, repo_root).map_or_else(
            |mut error| {
                let truncated = error.len() > actual_spec.max_output_bytes;
                error.truncate(error.floor_char_boundary(actual_spec.max_output_bytes));
                Outcome {
                    success: false,
                    exit_code: None,
                    timed_out: false,
                    duration_ms: elapsed_ms(started),
                    stdout: String::new(),
                    stderr: error,
                    truncated,
                }
            },
            |outcome| outcome.noting_timeout(&actual_spec),
        );
        let passed = outcome.success && !outcome.timed_out;
        reports.push(CommandRunReport {
            command: command.clone(),
            args: args.clone(),
            passed,
            exit_code: outcome.exit_code,
            timed_out: outcome.timed_out,
            duration_ms: outcome.duration_ms,
            stdout: outcome.stdout,
            stderr: outcome.stderr,
            truncated: outcome.truncated,
        });
        if !passed && batch.fail_fast {
            break;
        }
    }

    let summary = reports
        .iter()
        .find(|report| !report.passed)
        .or_else(|| reports.last())
        .ok_or("run_tests: no commands ran")?;
    Ok((
        Outcome {
            success: summary.passed,
            exit_code: summary.exit_code,
            timed_out: reports.iter().any(|report| report.timed_out),
            duration_ms: reports.iter().map(|report| report.duration_ms).sum(),
            stdout: summary.stdout.clone(),
            stderr: summary.stderr.clone(),
            truncated: reports.iter().any(|report| report.truncated),
        },
        reports,
    ))
}

/// Whether `rel` is a non-code doc, config, or asset path that must never trigger mirroring of
/// the repository root (`""`).
pub(super) fn is_non_code_path(rel: &str) -> bool {
    if sace_adapter_md::is_markdown_path(rel)
        || sace_adapter_hcl::model::is_hcl_path(rel)
        || sace_adapter_config::Format::for_path(rel).is_some()
    {
        return true;
    }
    let ext = Path::new(rel)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    matches!(
        ext.as_deref(),
        Some(
            "txt"
                | "rst"
                | "adoc"
                | "hcl"
                | "lock"
                | "png"
                | "jpg"
                | "jpeg"
                | "gif"
                | "svg"
                | "webp"
                | "ico"
                | "pdf"
        )
    )
}

/// Config files that mark a JS project below the repository root (Nx projects often have no
/// `package.json` of their own).
const PROJECT_MARKERS: &[&str] = &[
    "project.json",
    "vitest.config.ts",
    "vitest.config.mts",
    "vitest.config.js",
    "vitest.config.mjs",
    "vite.config.ts",
    "vite.config.mts",
    "vite.config.js",
    "vite.config.mjs",
    "jest.config.ts",
    "jest.config.js",
    "jest.config.cjs",
];

/// Nearest ancestor directory of `rel` (relative to `root`) that bounds a package or project:
/// below the repository root a directory with a package manifest or a project config
/// (`PROJECT_MARKERS`), failing both the nearest one with a `tsconfig.json`.
///
/// Project boundaries hide nothing only when what the command loads is known
/// ([`super::LoadSet`]); otherwise use [`manifest_root`].
pub(super) fn package_root(root: &Path, rel: &str) -> Option<String> {
    nearest_package(root, rel, true)
}

/// Nearest ancestor directory of `rel` holding a package manifest.
pub(super) fn manifest_root(root: &Path, rel: &str) -> Option<String> {
    nearest_package(root, rel, false)
}

/// `Some("libs/...")` for a package below `root`, `Some("")` ONLY when none exists below it,
/// `root` itself contains a package manifest and `rel` is an importable code file (not a loose
/// doc/config/asset), or `None` otherwise.
fn nearest_package(root: &Path, rel: &str, projects: bool) -> Option<String> {
    let holds = |dir: &Path, names: &[&str]| names.iter().any(|name| dir.join(name).is_file());
    let mut typescript = None;
    let mut dir = Path::new(rel).parent();
    while let Some(d) = dir.filter(|d| !d.as_os_str().is_empty()) {
        let candidate = root.join(d);
        let name = || d.to_string_lossy().replace('\\', "/");
        if holds(&candidate, PACKAGE_MANIFESTS) || (projects && holds(&candidate, PROJECT_MARKERS))
        {
            return Some(name());
        }
        if projects && typescript.is_none() && holds(&candidate, &["tsconfig.json"]) {
            typescript = Some(name());
        }
        dir = d.parent();
    }
    typescript
        .or_else(|| (!is_non_code_path(rel) && holds(root, PACKAGE_MANIFESTS)).then(String::new))
}

pub(super) fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Write `text` to `ws/rel` as a BRAND-NEW file: any pre-existing entry (which can only be a
/// link if a caller ever broke the overlay invariant) is unlinked first, never written through.
pub(super) fn write_new_file(ws: &Path, rel: &str, bytes: &[u8]) -> Result<(), String> {
    let dest = ws.join(rel);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| path_error("mkdir", parent, &e))?;
    }
    if fs::symlink_metadata(&dest).is_ok() {
        fs::remove_file(&dest).map_err(|e| format!("unlink {}: {e}", dest.display()))?;
    }
    let mut f = fs::File::create_new(&dest).map_err(|e| path_error("write", &dest, &e))?;
    f.write_all(bytes)
        .map_err(|e| format!("write {}: {e}", dest.display()))
}

pub(super) struct Outcome {
    pub(super) success: bool,
    pub(super) exit_code: Option<i32>,
    pub(super) timed_out: bool,
    pub(super) duration_ms: u64,
    pub(super) stdout: String,
    pub(super) stderr: String,
    pub(super) truncated: bool,
}

/// Drain `r` on a named thread into at most `cap` bytes (the rest is read and discarded so the
/// child never blocks on a full pipe). The result arrives on the returned channel at EOF.
pub(super) fn spawn_reader<R: Read + Send + 'static>(
    mut r: R,
    cap: usize,
    name: &str,
) -> Result<mpsc::Receiver<(Vec<u8>, bool)>, String> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name(format!("sace-run-tests-{name}"))
        .spawn(move || {
            let mut buf = Vec::new();
            let mut truncated = false;
            let mut chunk = [0u8; 8192];
            loop {
                match r.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let room = cap.saturating_sub(buf.len());
                        if n > room {
                            truncated = true;
                        }
                        buf.extend_from_slice(&chunk[..n.min(room)]);
                    }
                }
            }
            let _ = tx.send((buf, truncated));
        })
        .map_err(|e| format!("failed to spawn {name} reader thread: {e}"))?;
    Ok(rx)
}

/// `kill` arguments sending SIGKILL to process group `pid`: the POSIX `-s KILL` form, then `--`
/// so the negative group id is never parsed as an option. Ubuntu's `procps-ng` 4.x `kill` does
/// not signal the group for `-KILL -<pid>`, which let timed-out grandchildren survive.
#[cfg(unix)]
pub(super) fn kill_group_args(pid: u32) -> [String; 4] {
    [
        "-s".to_string(),
        "KILL".to_string(),
        "--".to_string(),
        format!("-{pid}"),
    ]
}

/// Kill the child's whole process group (it is its own group leader), then the child itself.
/// Windows has no process groups here: a still-running child's tree is ended with
/// `taskkill /T /F`, so a timed-out `cargo` never leaves its `rustc` / test grandchildren behind.
pub(super) fn kill_tree(child: &mut Child) {
    #[cfg(unix)]
    {
        let _ = sace_host::command("kill")
            .args(kill_group_args(child.id()))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(windows)]
    {
        // An exited child's tree can no longer be walked from its pid; skip the spawn then.
        if matches!(child.try_wait(), Ok(None)) {
            let _ = sace_host::command("taskkill")
                .args(["/T", "/F", "/PID", &child.id().to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
    let _ = child.kill();
}

pub(super) fn spawn_and_wait(
    spec: &TestRunSpec,
    ws: &Path,
    repo_root: Option<&Path>,
) -> Result<Outcome, String> {
    // Low CPU priority (`SACE_BUILD_NICE`), so concurrent agents' test builds never starve the
    // interactive machine; `nice` execs in place, so exit codes, output and the process group
    // `kill_tree` signals are unchanged.
    let nice_bin = sace_host::resolve_program(NICE_BIN, None);
    let mut cmd = child_command(
        &spec.command,
        build_niceness(std::env::var("SACE_BUILD_NICE").ok().as_deref()),
        nice_bin.as_deref(),
        ws,
        child_path_var(spec).as_deref(),
    );
    // Never hand the server's own credentials (`SACE_TOKEN` and every other `SACE_*`) or
    // well-known host secrets to a command a `Commit`-role agent chose (#97). Removed before
    // `spec.env` is applied, and a key the caller passed explicitly is kept.
    for key in secret_env_to_scrub(
        std::env::vars_os().map(|(k, _)| k.to_string_lossy().into_owned()),
        spec,
    ) {
        cmd.env_remove(key);
    }
    // Scratch commands can invoke Cargo indirectly. Remove inherited build metadata before
    // applying explicit overrides, while preserving Cargo's network and registry settings.
    let cargo_build_env_is_internal = |key: &str| {
        let key = key.to_ascii_uppercase();
        matches!(
            key.as_str(),
            "CARGO_BIN_NAME"
                | "CARGO_BUILD_BUILD_DIR"
                | "CARGO_BUILD_JOBS"
                | "CARGO_BUILD_RUSTC_WRAPPER"
                | "CARGO_BUILD_TARGET_DIR"
                | "CARGO_CRATE_NAME"
                | "CARGO_ENCODED_RUSTFLAGS"
                | "CARGO_MAKEFLAGS"
                | "CARGO_MANIFEST_DIR"
                | "CARGO_MANIFEST_PATH"
                | "CARGO_PRIMARY_PACKAGE"
                | "CARGO_TARGET_DIR"
        ) || [
            "CARGO_BIN_EXE_",
            "CARGO_CFG_",
            "CARGO_FEATURE_",
            "CARGO_PKG_",
        ]
        .iter()
        .any(|prefix| key.starts_with(prefix))
    };
    for (key, _) in std::env::vars_os() {
        if cargo_build_env_is_internal(&key.to_string_lossy()) {
            cmd.env_remove(key);
        }
    }
    cmd.args(child_args(spec, repo_root))
        .current_dir(ws)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Keep Python from writing `__pycache__` into symlinked untouched repo directories.
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .envs(spec.env.iter().map(|(k, v)| (k, v)));
    cmd.env("CARGO_TARGET_DIR", cargo_target_dir(spec, repo_root));
    // Bounded cargo parallelism (applied after the scrub, which also drops an inherited value).
    cmd.env(
        "CARGO_BUILD_JOBS",
        cargo_build_jobs(
            spec_env_value(spec, "CARGO_BUILD_JOBS"),
            std::env::var("CARGO_BUILD_JOBS").ok().as_deref(),
            std::env::var("SACE_CARGO_JOBS").ok().as_deref(),
            thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get),
        ),
    );
    // Disable DWARF debuginfo for scratch dev/test builds unless the caller opted in (#301).
    for (key, value) in cargo_profile_debug_defaults(spec, &|k| std::env::var_os(k)) {
        cmd.env(key, value);
    }
    // Opt-in fast Rust dev builds (`SACE_RS_FAST_LINK`, `SACE_RS_CODEGEN_BACKEND`).
    if let Some(flags) = fast_rust_flags(
        std::env::var("SACE_RS_FAST_LINK").ok().as_deref(),
        std::env::var("SACE_RS_CODEGEN_BACKEND").ok().as_deref(),
        std::env::var("RUSTFLAGS").ok().as_deref(),
    ) {
        cmd.env("RUSTFLAGS", flags);
    }
    // Opt-in compiler cache (`SACE_RUSTC_WRAPPER`, e.g. `sccache`), else the server's own
    // `RUSTC_WRAPPER` / `CARGO_BUILD_RUSTC_WRAPPER` passes through (the build-environment scrub
    // drops the latter, so it is re-exported). Never resolved against the workspace (absolute or PATH only).
    match rustc_wrapper_action(
        &spec.config.rustc_wrapper,
        spec_env_value(spec, "RUSTC_WRAPPER"),
        std::env::var("RUSTC_WRAPPER").ok().as_deref(),
        std::env::var("CARGO_BUILD_RUSTC_WRAPPER").ok().as_deref(),
    ) {
        WrapperAction::Keep => {}
        WrapperAction::Set(wrapper) => {
            cmd.env("RUSTC_WRAPPER", wrapper);
        }
        WrapperAction::Remove => {
            cmd.env_remove("RUSTC_WRAPPER");
        }
    }
    // Go's GOPATH / module cache / build cache: inherited locations are kept, but never one
    // inside repo_root (redirected to a per-repo dir outside it).
    for (key, dir) in go_env_overrides(spec, repo_root, &|k| std::env::var_os(k)) {
        cmd.env(key, dir);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }

    let started = wall_clock_now();
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn `{}`: {e}", spec.command))?;
    let readers = match (child.stdout.take(), child.stderr.take()) {
        (Some(out), Some(err)) => spawn_reader(out, spec.max_output_bytes, "stdout")
            .and_then(|o| spawn_reader(err, spec.max_output_bytes, "stderr").map(|e| (o, e))),
        _ => Err("child stdio pipes unavailable".to_string()),
    };
    let (out_rx, err_rx) = match readers {
        Ok(r) => r,
        Err(e) => {
            kill_tree(&mut child);
            let _ = child.wait();
            return Err(e);
        }
    };

    let timeout = Duration::from_millis(spec.timeout_ms);
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(e) => {
                kill_tree(&mut child);
                let _ = child.wait();
                return Err(format!("failed to wait for `{}`: {e}", spec.command));
            }
        }
        if started.elapsed() >= timeout {
            timed_out = true;
            kill_tree(&mut child);
            break child.wait().ok();
        }
        thread::sleep(Duration::from_millis(5));
    };
    // Reap any background grandchildren still holding the pipes, then collect bounded output.
    kill_tree(&mut child);
    let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let (stdout, out_trunc) = out_rx
        .recv_timeout(READER_GRACE)
        .unwrap_or_else(|_| (Vec::new(), true));
    let (stderr, err_trunc) = err_rx
        .recv_timeout(READER_GRACE)
        .unwrap_or_else(|_| (Vec::new(), true));
    Ok(Outcome {
        success: status.is_some_and(|s| s.success()),
        exit_code: if timed_out {
            None
        } else {
            status.and_then(|s| s.code())
        },
        timed_out,
        duration_ms,
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        truncated: out_trunc || err_trunc,
    })
}

/// The `inherited` variable names to remove from a `run_tests` child: every secret
/// ([`is_secret_env_key`]) that `spec.env` does not set explicitly.
pub(super) fn secret_env_to_scrub(
    inherited: impl IntoIterator<Item = String>,
    spec: &TestRunSpec,
) -> Vec<String> {
    inherited
        .into_iter()
        .filter(|key| is_secret_env_key(key) && !spec.env.iter().any(|(k, _)| k == key))
        .collect()
}

/// Whether an inherited variable named `key` is a secret a `run_tests` child must not see:
/// any `SACE_*` (`SACE_TOKEN`, `SACE_ADMIN_TOKEN`, `SACE_SESSION_KEY`, operator knobs) or one of
/// [`SECRET_ENV_KEYS`]. Case-insensitive, as Windows environment names are.
pub(super) fn is_secret_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    upper.starts_with("SACE_")
        || upper == "CARGO_REGISTRY_TOKEN"
        || (upper.starts_with("CARGO_REGISTRIES_") && upper.ends_with("_TOKEN"))
        || SECRET_ENV_KEYS.contains(&upper.as_str())
}

/// Well-known host credentials a `run_tests` child never inherits (besides every `SACE_*`).
pub(super) const SECRET_ENV_KEYS: &[&str] = &[
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "OPENAI_API_KEY",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
];

/// The arguments a `run_tests` child of `spec` runs with: `spec.args`, except that a `SwiftPM`
/// build (`swift build` / `swift test` / `swift run`, or `swift-build` / `swift-test` /
/// `swift-run`) without the caller's own `--scratch-path` / `--build-path` gets
/// `--scratch-path <`[`isolated_swift_scratch_dir`]`>` right after its subcommand, so it never
/// reads or writes `repo_root`'s `.build/` (which the sandbox omits, see [`BUILD_OUTPUT_DIRS`]).
pub(super) fn child_args(spec: &TestRunSpec, repo_root: Option<&Path>) -> Vec<String> {
    let mut args = spec.args.clone();
    let at = match exe_name(&spec.command) {
        "swift"
            if args
                .first()
                .is_some_and(|a| matches!(a.as_str(), "build" | "test" | "run")) =>
        {
            1
        }
        "swift-build" | "swift-test" | "swift-run" => 0,
        _ => return args,
    };
    let explicit = args.iter().any(|a| {
        matches!(a.as_str(), "--scratch-path" | "--build-path")
            || a.starts_with("--scratch-path=")
            || a.starts_with("--build-path=")
    });
    if explicit {
        return args;
    }
    let package = (0..args.len())
        .find_map(|i| flag_value(&args, i, &["--package-path"]))
        .map_or("", |(path, _)| path);
    let dir = isolated_swift_scratch_dir(repo_root, package);
    args.insert(at, dir.to_string_lossy().into_owned());
    args.insert(at, "--scratch-path".to_string());
    args
}

/// Go's writable directories (`GOPATH` incl. `pkg/mod`, the module cache, the build cache).
pub(super) const GO_CACHE_VARS: [&str; 3] = ["GOPATH", "GOMODCACHE", "GOCACHE"];

/// Whether `path` lies inside `root`: lexically, or after resolving symlinks of its nearest
/// existing ancestor. A relative path counts as inside (it would resolve against the sandbox,
/// whose untouched directories are symlinks into `root`).
pub(super) fn path_inside(path: &Path, root: &Path) -> bool {
    if path.is_relative() || path.starts_with(root) {
        return true;
    }
    let Ok(real_root) = sace_host::canonical_plain(root) else {
        return false;
    };
    path.ancestors()
        .find_map(|a| sace_host::canonical_plain(a).ok())
        .is_some_and(|real| real.starts_with(&real_root))
}

/// `GOPATH` / `GOMODCACHE` / `GOCACHE` overrides for a `run_tests` child of `spec` (applied to
/// EVERY command, since `sh -c`, `make` and scripts spawn `go` too). A variable the spec sets
/// itself is never touched; an inherited (`inherited`) location OUTSIDE `repo_root` is preserved
/// as is (no override), so the user's module and build caches stay shared and warm. Only a
/// location Go would write INSIDE `repo_root` (an explicit value, or the default derived from
/// `HOME` / `XDG_CACHE_HOME` / `GOPATH` when unset) is redirected to [`isolated_go_dir`].
pub(super) fn go_env_overrides(
    spec: &TestRunSpec,
    repo_root: Option<&Path>,
    inherited: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<(&'static str, PathBuf)> {
    let Some(root) = repo_root else {
        return Vec::new();
    };
    let value = |key: &str| {
        spec_env_value(spec, key)
            .map(std::ffi::OsString::from)
            .or_else(|| inherited(key).filter(|v| !v.is_empty()))
    };
    let mut overrides = Vec::new();
    for key in GO_CACHE_VARS {
        if spec_env_value(spec, key).is_some() {
            continue;
        }
        let dirs: Vec<PathBuf> = match value(key) {
            Some(v) if key == "GOCACHE" && v == "off" => Vec::new(),
            Some(v) => std::env::split_paths(&v).collect(),
            None => {
                let default_base = match key {
                    "GOCACHE" => value("XDG_CACHE_HOME").or_else(|| value("HOME")),
                    "GOMODCACHE" => value("GOPATH").or_else(|| value("HOME")),
                    _ => value("HOME"),
                };
                default_base
                    .and_then(|v| std::env::split_paths(&v).next())
                    .into_iter()
                    .collect()
            }
        };
        if dirs.iter().any(|d| path_inside(d, root)) {
            overrides.push((key, isolated_go_dir(Some(root), key)));
        }
    }
    overrides
}

/// The last non-empty value `spec.env` sets for `key`.
pub(super) fn spec_env_value<'a>(spec: &'a TestRunSpec, key: &str) -> Option<&'a str> {
    spec.env
        .iter()
        .rev()
        .find(|(k, v)| k == key && !v.trim().is_empty())
        .map(|(_, v)| v.as_str())
}

/// `CARGO_BUILD_JOBS` for a `run_tests` child: the spec's own value, else the server's inherited
/// one (both kept verbatim: an explicit caller choice is never overridden), else a positive
/// `SACE_CARGO_JOBS`, else a third of the cores clamped to `2..=6`, so several agents' concurrent
/// cargo builds do not each spawn one `rustc` per core.
pub(super) fn cargo_build_jobs(
    from_spec: Option<&str>,
    inherited: Option<&str>,
    sace_jobs: Option<&str>,
    cores: usize,
) -> String {
    let set = |v: &&str| !v.trim().is_empty();
    if let Some(explicit) = from_spec.filter(set).or(inherited.filter(set)) {
        return explicit.to_string();
    }
    sace_jobs
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or_else(|| (cores / 3).clamp(2, 6))
        .to_string()
}

/// The `nice` binary `run_tests` children are started through.
pub(super) const NICE_BIN: &str = "nice";

/// Niceness of `run_tests` children from `SACE_BUILD_NICE`: unset, empty or unparsable means 10,
/// `0` (or negative) disables it, larger values are capped at 19. Only `nice`: never a quality-of-service
/// / background policy, so Apple Silicon keeps the work on performance cores.
pub(super) fn build_niceness(raw: Option<&str>) -> Option<u8> {
    let n = raw
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(10);
    u8::try_from(n.clamp(0, 19)).ok().filter(|n| *n > 0)
}

/// The child `Command` for `program`: through `nice -n <niceness>` when a niceness is given,
/// `nice_bin` was found on the host PATH and `program` resolves. A missing command still
/// fails to spawn with its own error.
pub(super) fn child_command(
    program: &str,
    niceness: Option<u8>,
    nice_bin: Option<&Path>,
    cwd: &Path,
    path_var: Option<&std::ffi::OsStr>,
) -> Command {
    let nice_bin = nice_bin.and_then(|path| std::path::absolute(path).ok());
    match (niceness, nice_bin) {
        (Some(n), Some(nice_bin)) if cfg!(unix) && program_resolves(program, cwd, path_var) => {
            let mut cmd = sace_host::command(nice_bin);
            cmd.arg("-n").arg(n.to_string()).arg(program);
            cmd
        }
        #[cfg(windows)]
        _ => sace_host::command(
            pathext_program(
                program,
                cwd,
                path_var,
                std::env::var("PATHEXT").ok().as_deref(),
            )
            .unwrap_or_else(|| PathBuf::from(program)),
        ),
        #[cfg(not(windows))]
        _ => sace_host::command(program),
    }
}

/// Resolve a Windows command on the child PATH, or against its cwd for explicit paths.
#[cfg(windows)]
pub(super) fn pathext_program(
    program: &str,
    cwd: &Path,
    path_var: Option<&std::ffi::OsStr>,
    pathext: Option<&str>,
) -> Option<PathBuf> {
    let project = program
        .contains(['/', '\\'])
        .then(|| sace_host::ProjectBins::only(cwd));
    sace_host::find_program(program, project, path_var, pathext, true, Path::is_file)
        .map(|path| sace_host::plain_path(&path))
}

/// What [`spawn_and_wait`] does to a child's `RUSTC_WRAPPER` ([`rustc_wrapper_action`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum WrapperAction {
    /// Leave the child's environment as is (inherited or spec-provided value passes through).
    Keep,
    /// Set `RUSTC_WRAPPER` to this program.
    Set(String),
    /// Remove any inherited `RUSTC_WRAPPER`.
    Remove,
}

/// `RUSTC_WRAPPER` for a `run_tests` child: the spec's own value always wins (already applied);
/// else the configured policy ([`RustcWrapper::Set`] / [`RustcWrapper::Disable`]); else
/// ([`RustcWrapper::Inherit`]) an inherited `RUSTC_WRAPPER` passes through untouched and an
/// inherited `CARGO_BUILD_RUSTC_WRAPPER` (dropped by the `CARGO_*` scrub) is re-exported as
/// `RUSTC_WRAPPER` when [`safe_rustc_wrapper`] accepts it.
pub(super) fn rustc_wrapper_action(
    config: &RustcWrapper,
    from_spec: Option<&str>,
    inherited: Option<&str>,
    inherited_build: Option<&str>,
) -> WrapperAction {
    if from_spec.is_some_and(|v| !v.trim().is_empty()) {
        return WrapperAction::Keep;
    }
    match config {
        RustcWrapper::Set(w) => WrapperAction::Set(w.clone()),
        RustcWrapper::Disable => WrapperAction::Remove,
        RustcWrapper::Inherit => {
            if inherited.is_some_and(|v| !v.trim().is_empty()) {
                return WrapperAction::Keep;
            }
            inherited_build
                .map(str::trim)
                .filter(|v| safe_rustc_wrapper(v))
                .map_or(WrapperAction::Keep, |v| WrapperAction::Set(v.to_string()))
        }
    }
}

/// Cargo debuginfo env vars defaulted to `"0"` for scratch `run_tests` runs so test slots do not
/// accumulate multi-gigabyte DWARF objects unless the caller explicitly opted into debuginfo
/// (issue #301).
pub(super) const CARGO_PROFILE_DEBUG_ENV_KEYS: [&str; 2] =
    ["CARGO_PROFILE_DEV_DEBUG", "CARGO_PROFILE_TEST_DEBUG"];

/// Cargo debuginfo defaults (`"0"`) to inject when neither the run's `spec.env` nor the server's
/// inherited environment already sets the variable.
pub(super) fn cargo_profile_debug_defaults(
    spec: &TestRunSpec,
    inherited: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Vec<(&'static str, &'static str)> {
    CARGO_PROFILE_DEBUG_ENV_KEYS
        .into_iter()
        .filter(|key| {
            spec_env_value(spec, key).is_none()
                && inherited(key).is_none_or(|v| v.to_string_lossy().trim().is_empty())
        })
        .map(|key| (key, "0"))
        .collect()
}

impl Outcome {
    /// Append [`timeout_message`] to stderr when the run hit its deadline, so a killed run never
    /// reads as silently empty output.
    pub(super) fn noting_timeout(mut self, spec: &TestRunSpec) -> Self {
        // @sace-calls timeout_message
        if self.timed_out {
            let command = std::iter::once(spec.command.as_str())
                .chain(spec.args.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(" ");
            if !self.stderr.is_empty() && !self.stderr.ends_with('\n') {
                self.stderr.push('\n');
            }
            self.stderr.push_str(&timeout_message(
                &command,
                spec.timeout_ms,
                spec.config.max_timeout_ms,
            ));
            self.stderr.push('\n');
        }
        self
    }
}

/// The line a timed-out `run_tests` command gets on stderr: it was killed at the deadline (so its
/// output may be cut short or empty), and how a slow suite opts into a longer limit.
pub(super) fn timeout_message(command: &str, timeout_ms: u64, max_timeout_ms: u64) -> String {
    let shown = |ms: u64| {
        if ms.is_multiple_of(1_000) {
            format!("{}s", ms / 1_000)
        } else {
            format!("{ms}ms")
        }
    };
    format!(
        "sace: TIMED OUT after {}: `{command}` was killed (its output may be incomplete or \
         empty). A slow suite can set `timeout_secs = <n>` in its sace.toml `[tests.<name>]` \
         table (server ceiling {}).",
        shown(timeout_ms),
        shown(max_timeout_ms)
    )
}

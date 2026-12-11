//! Sandboxed `run_tests`: project a snapshot (an open staged tx, or a committed ref) into an
//! ephemeral scratch workspace and run ONE explicit command in it, with a hard timeout and
//! bounded output.
//!
//! **Sparse overlay materialization** (works on 61k-file / multi-GB monorepos): only the
//! directories that are ancestors of a projected or deleted file, or of any snapshot source file
//! in the same PACKAGE as one (nearest ancestor holding a manifest such as `package.json` or
//! `Cargo.toml`; the whole repo when there is none) (`touched dirs`) are real directories in the
//! scratch workspace. Every other
//! directory of `repo_root` (`node_modules`, `cdk.out`, `.venv`, docs, assets) is ONE symlink.
//! Untouched files in touched dirs are COPIED with `std::fs::copy`, which is a copy-on-write
//! clone where the filesystem supports it (`fclonefileat` on APFS; `copy_file_range`, which
//! reflinks on btrfs / XFS, on Linux) and a plain byte copy elsewhere; module resolvers that
//! follow `realpath` (Node, `tsgo`) therefore never escape into `repo_root`. Only files above
//! [`COPY_MAX_BYTES`] past the per-run [`LARGE_COPY_BUDGET_BYTES`] are still hard-linked
//! (`hardlinked_files`; a symlink across devices). Projected files are written as brand-new files
//! (never through a link); deleted containers' files are simply absent. A small snapshot projects every container (`full` mode, so the
//! workspace always reflects the snapshot even when `repo_root` is stale); above
//! [`FULL_PROJECTION_MAX_CONTAINERS`] containers only the containers that differ from the
//! imported root snapshot, the tx's touched containers and their callers are projected
//! (`delta` mode) from an `O(k)` closure snapshot.
//!
//! Delta mode assumes `repo_root` holds the imported root snapshot (what `--import` read). When
//! `gc_sweep` has reclaimed that snapshot, runs fall back to `full` (with `projection_note`),
//! and tracked source files on disk absent from the snapshot's live `source_paths` are pruned
//! via the active [`LanguageAdapter`].
//!
//! Safety properties:
//! - **No shell**: `command` + `args` are passed straight to `execve` (no interpolation).
//! - **`repo_root` is never written by SACE**: nothing is ever written through a link.
//! - **Write isolation of touched dirs**: every file in a touched directory (the edited files'
//!   siblings, the whole package of an edited file, the repo root) is an independent inode, so a
//!   test command that overwrites, truncates, appends to, renames or deletes it never changes
//!   `repo_root`. The residual write paths are exactly (a) writes INTO a symlinked untouched
//!   directory (the price of an `O(touched dirs)` workspace: dependency trees, docs, other
//!   packages), (b) in-place rewrites of a hard-linked over-budget large file
//!   (`hardlinked_files`, 0 unless touched dirs hold more than [`LARGE_COPY_BUDGET_BYTES`] of
//!   files above [`COPY_MAX_BYTES`]) and (c) writes through a symlink that `repo_root` itself
//!   keeps in a touched dir: it is recreated verbatim, so a relative target resolves inside the
//!   sandbox but an absolute one (or one climbing out via `..`) still names the real file.
//!   `.git` / caches are skipped, untouched build-output and
//!   tool-cache dirs ([`BUILD_OUTPUT_DIRS`]) are recreated in the sandbox, and
//!   `PYTHONDONTWRITEBYTECODE=1` is set to keep common tools from writing through (a).
//! - **Build outputs stay in the sandbox**: in every touched directory (the repo root and each
//!   package holding a projected / deleted file) untouched [`BUILD_OUTPUT_DIRS`] (`target`,
//!   `dist`, `build`, `.next`, `coverage`, ...) are omitted instead of symlinked, so `tsc` /
//!   `cargo` / bundlers create fresh ones inside the workspace; and EVERY command (also
//!   `sh -c "cargo test"`) gets `CARGO_TARGET_DIR` = [`isolated_cargo_target_dir`], outside
//!   `repo_root`.
//! - **Zero leaked temp dirs**: the scratch dir is removed by a RAII guard on every exit path
//!   (success, error, timeout, panic unwind); removal never follows links.
//! - **GC pin safety**: a committed-ref run pins its snapshot (`test:<pid>:<seq>`) before reading
//!   it and unpins in a RAII guard. A staged-tx run reads only the tx's own pinned base.
//! - **Bounded resources**: the child runs in its own process group and the whole group is
//!   killed on timeout; stdout / stderr are drained on bounded reader threads that are never
//!   joined unboundedly.

#[cfg(test)]
use crate::runner_port::quint_test_call;
use crate::runner_port::with_local_runner;
pub use crate::runner_port::{
    apply_impact_plan, apply_impact_plan_in, apply_in_suite, cargo_package_of, scope_to_packages,
    test_runner_kind,
};
pub(crate) use exec::committed_reference_paths;
pub use remote_cache::{
    DEFAULT_REMOTE_CACHE_TIMEOUT_MS, MAX_REMOTE_CACHE_TIMEOUT_MS, MAX_REMOTE_RESPONSE_BYTES,
    MIN_REMOTE_CACHE_TIMEOUT_MS, RemoteTestCacheClient, RemoteTestCacheConfig, is_valid_cache_key,
};
use sace_engine::{LanguageAdapter, ObjectStore};
use sace_model::{Commit, Snapshot};
use serde::Serialize;
pub use split::{TargetSplitPlan, merge_split_outputs, split_cached_targets};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub mod cache;
pub mod closure_cache;
pub mod coalesce;
mod config;
mod delta;
mod exec;
mod linked_packages;
mod overlay;
mod realize;
pub mod remote_cache;
mod server;
mod slot_sync;
pub mod split;

#[cfg(test)]
mod nx_scope_tests;

#[cfg(all(test, unix))]
mod nx_slot_tests;

#[cfg(test)]
mod tests;

mod warm_slot;

pub(crate) use cache::with_js_bin_path;
pub use cache::{ClosureDigest, ExecContext, TestCacheCodec, ToolchainVersionCache};
pub use closure_cache::{
    ClosureCacheKey, ClosureCacheStats, ClosureDigestCache, ClosureScopeKey,
    DEFAULT_CLOSURE_CACHE_CAPACITY,
};
pub use coalesce::{
    CoalesceRole, CoalesceStats, CoalescedOutcome, InFlightFollower, InFlightLeader,
    InFlightTestCoalescer,
};
pub(crate) use config::is_owned_slot_target_dir;
pub use config::{
    BUILD_OUTPUT_DIRS, DEFAULT_MAX_SCAFFOLD_BYTES, DEFAULT_MAX_SCAFFOLD_FILES,
    DEFAULT_TEST_SLOT_MAX_BYTES, HARD_MAX_SCAFFOLD_BYTES, HARD_MAX_SCAFFOLD_FILES,
    HARD_MAX_TIMEOUT_MS, ImpactRun, RustcWrapper, SLOT_STAGING_PREFIX, ScaffoldCaps,
    TARGET_HASH_LEN, TargetPruneAction, TestRunConfig, cargo_target_dir, fast_rust_flags,
    isolated_cargo_target_dir, isolated_go_dir, isolated_swift_scratch_dir, per_process_target_dir,
    per_process_target_dir_in, prune_target_dir_if_over_budget, safe_rustc_wrapper,
    target_artifact_bytes, target_dir_outside_repo, warm_cargo_target_dir,
};
pub(super) use config::{child_path_var, program_resolves};
pub use delta::{
    DELTA_FALLBACK_NOTE, Materialization, ProjectionMode, plan_delta, root_snapshot_of, use_delta,
};
pub use realize::LoadSet;
pub use server::RunTestsCall;
pub use slot_sync::{SlotSync, WarmSlot};

#[cfg(all(test, unix))]
use exec::kill_group_args;
#[cfg(all(test, windows))]
use exec::pathext_program;
#[cfg(test)]
use exec::{
    NICE_BIN, Outcome, WrapperAction, build_niceness, cargo_build_jobs,
    cargo_profile_debug_defaults, child_args, child_command, go_env_overrides, is_secret_env_key,
    rustc_wrapper_action, secret_env_to_scrub, spawn_and_wait,
};
use exec::{elapsed_ms, execute, manifest_root, package_root, write_new_file};
#[cfg(all(test, windows))]
use overlay::strip_verbatim_drive;
use overlay::{Overlay, is_store_file};
#[cfg(all(test, windows))]
use sace_host::{junction, link_any, plain_path};
use warm_slot::{SlotRecorder, SlotWant, materialize_slot};
#[cfg(test)]
use warm_slot::{SlotWorkspace, materialize, slot_target_base_for};

pub const DEFAULT_TIMEOUT_MS: u64 = 60_000;
pub const MIN_TIMEOUT_MS: u64 = 1_000;
pub const MAX_TIMEOUT_MS: u64 = 300_000;
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 65_536;
pub const MIN_MAX_OUTPUT_BYTES: usize = 1_024;
pub const MAX_MAX_OUTPUT_BYTES: usize = 262_144;

/// `auto` projection mode projects every container up to this many, else only the delta.
pub const FULL_PROJECTION_MAX_CONTAINERS: usize = 2_048;

/// Untouched files of touched dirs up to this size are always copied (a copy-on-write clone
/// where the filesystem supports it); larger ones draw on [`LARGE_COPY_BUDGET_BYTES`].
pub const COPY_MAX_BYTES: u64 = 8 * 1024 * 1024;

/// Per-run byte budget for copying untouched files above [`COPY_MAX_BYTES`] into touched dirs
/// (free on APFS / reflink filesystems, a real copy on ext4): past it a large file is hard-linked
/// (`hardlinked_files`), the only file-level write path back into `repo_root`.
pub const LARGE_COPY_BUDGET_BYTES: u64 = 64 * 1024 * 1024;

/// Directories never linked or copied into the scratch workspace (VCS metadata, lint caches).
/// Build-output directories are handled separately by [`BUILD_OUTPUT_DIRS`].
const SKIP_DIRS: &[&str] = &[".git", ".hg", ".svn", ".mypy_cache", ".ruff_cache"];

/// Files marking a package / project root: source dirs of a package holding a projected file
/// are mirrored, other packages are symlinked whole.
const PACKAGE_MANIFESTS: &[&str] = &[
    "Package.swift",
    "lakefile.lean",
    "lakefile.toml",
    "package.json",
    "deno.json",
    "Cargo.toml",
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "go.mod",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "Gemfile",
    "composer.json",
];

/// How long reader threads may take to hit EOF after the child (group) is gone.
const READER_GRACE: Duration = Duration::from_secs(2);

static NEXT_RUN: AtomicU64 = AtomicU64::new(0);

/// What to run and how long / how much output to allow (all bounds clamped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestRunSpec {
    pub command: String,
    pub args: Vec<String>,
    pub timeout_ms: u64,
    pub max_output_bytes: usize,
    /// Extra environment for the command (e.g. the `record_runtime_edges` tracer hook).
    pub env: Vec<(String, String)>,
    /// Working directory relative to the workspace root (`sace.toml` `[tests.<name>].cwd`,
    /// #142); `None` runs at the workspace root.
    pub cwd: Option<String>,
    /// Operator knobs (scaffold caps, timeout ceiling, `RUSTC_WRAPPER`) this run honours.
    pub config: TestRunConfig,
    /// `[sandbox]` reuse / isolate overrides from `sace.toml` (#222 M5/M7).
    pub sandbox: crate::repo_config::SandboxSection,
    /// Per-branch `install_packages` dependency workspace (`deps-workspace/<branch>`, #222 H2).
    pub deps_workspace: Option<PathBuf>,
}

impl TestRunSpec {
    /// Build a spec under the environment's [`TestRunConfig::from_env`]: `timeout_ms` is
    /// clamped to `1_000..=300_000` (default `60_000`, or `SACE_RUN_TESTS_DEFAULT_TIMEOUT_MS`)
    /// unless `SACE_RUN_TESTS_MAX_TIMEOUT_MS` raises the ceiling, and `max_output_bytes` to `1_024..=262_144` (default `65_536`).
    pub fn new(
        command: impl Into<String>,
        args: Vec<String>,
        timeout_ms: Option<u64>,
        max_output_bytes: Option<u64>,
    ) -> Self {
        Self::configured(
            TestRunConfig::from_env(),
            command,
            args,
            timeout_ms,
            max_output_bytes,
        )
    }

    /// Build a spec under an explicit `config`: `timeout_ms` is clamped to
    /// `1_000..=config.max_timeout_ms` (itself bounded by [`HARD_MAX_TIMEOUT_MS`]; default
    /// `60_000`, never above the ceiling) and `max_output_bytes` to `1_024..=262_144`.
    #[must_use]
    pub fn configured(
        config: TestRunConfig,
        command: impl Into<String>,
        args: Vec<String>,
        timeout_ms: Option<u64>,
        max_output_bytes: Option<u64>,
    ) -> Self {
        let max_out = max_output_bytes
            .map_or(DEFAULT_MAX_OUTPUT_BYTES, |n| {
                usize::try_from(n).unwrap_or(usize::MAX)
            })
            .clamp(MIN_MAX_OUTPUT_BYTES, MAX_MAX_OUTPUT_BYTES);
        let ceiling = config
            .max_timeout_ms
            .clamp(MIN_TIMEOUT_MS, HARD_MAX_TIMEOUT_MS);
        Self {
            command: command.into(),
            args,
            timeout_ms: timeout_ms
                .unwrap_or(config.default_timeout_ms)
                .clamp(MIN_TIMEOUT_MS, ceiling),
            max_output_bytes: max_out,
            env: Vec::new(),
            cwd: None,
            config,
            sandbox: crate::repo_config::SandboxSection::default(),
            deps_workspace: None,
        }
    }

    /// Build into `dir` (`CARGO_TARGET_DIR`, e.g. a `sace-server` test slot's private target
    /// dir) unless `env` already names a `CARGO_TARGET_DIR` of the caller's own.
    #[must_use]
    pub fn with_default_cargo_target_dir(mut self, dir: &Path) -> Self {
        if !self.env.iter().any(|(key, _)| {
            key == "CARGO_TARGET_DIR"
                || (cfg!(windows) && key.eq_ignore_ascii_case("CARGO_TARGET_DIR"))
        }) {
            self.env.push((
                "CARGO_TARGET_DIR".to_string(),
                dir.to_string_lossy().into_owned(),
            ));
        }
        self
    }
}

/// Which snapshot to test.
#[derive(Debug, Clone)]
pub enum RunTarget {
    /// An open transaction's overlay, already planned by the caller (it owns the tx).
    Staged { tx_id: u64, plan: Materialization },
    /// A committed snapshot (resolved from a ref or commit id); pinned for the whole run.
    Committed {
        commit: Commit,
        mode: ProjectionMode,
    },
}

/// `run_tests` result (serialized verbatim as the tool result).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "JSON wire schema exposes passed, timed_out, truncated, and cached as independent booleans"
)]
pub struct TestRunReport {
    /// Ordered results for the commands that ran in a compound request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commands: Option<Vec<CommandRunReport>>,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub snapshot_id: String,
    pub tx_id: Option<u64>,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    /// The workspace the command ran in: an ephemeral scratch dir (already removed), or a Cargo
    /// test slot's stable workspace (kept, and delta-synced again by the slot's next run).
    pub workspace: String,
    /// Stable-workspace runs only ([`PreparedTestRun::with_workspace_slot`]): what syncing the
    /// staged run into the slot's workspace kept, rewrote and removed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_sync: Option<SlotSync>,
    /// `full` (every container projected) or `delta` (only changed containers).
    pub projection_mode: String,
    pub files_projected: usize,
    /// Untouched `repo_root` files placed in touched dirs (copied + cloned + hard-linked).
    pub scaffold_files: usize,
    /// Small (<= [`COPY_MAX_BYTES`]) untouched non-source files copied into touched dirs.
    pub copied_files: usize,
    pub copied_bytes: u64,
    /// Untouched SOURCE files and budgeted large files of touched dirs copied as independent
    /// inodes (a copy-on-write clone where the filesystem supports it), never linked.
    pub cloned_files: usize,
    pub cloned_bytes: u64,
    /// Over-budget large files hard-linked to `repo_root` (writes to them are NOT isolated).
    pub hardlinked_files: usize,
    /// Untouched directories materialized as ONE symlink each.
    pub linked_dirs: usize,
    /// Untouched build-output dirs ([`BUILD_OUTPUT_DIRS`]) of touched dirs left out of the
    /// workspace (never linked to `repo_root`) so builds write only inside the sandbox.
    pub isolated_build_dirs: usize,
    /// Files of deleted containers left out of the workspace.
    pub deleted_files: usize,
    /// Time spent materializing the workspace (projection + overlay), excluding the command.
    pub materialize_ms: u64,
    /// Why the projection mode differs from the requested one, if it does.
    pub projection_note: Option<String>,
    /// `impacted_only`: the impacted test names the appended filters selected (absent: the
    /// full command ran).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub impacted_tests: Option<Vec<String>>,
    /// `impacted_only`: how the run was narrowed, or why it ran in full.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub impact_note: Option<String>,
    /// Selection outcome when impact filtering was requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub impact_selection: Option<&'static str>,
    /// `true` when served from SACE's content-addressed test result cache without running.
    pub cached: bool,
    /// Original execution duration in milliseconds when `cached == true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub original_duration_ms: Option<u64>,
    /// Why the test result cache was missed or bypassed when `cached == false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_miss_reason: Option<String>,
}

/// Result of a single command in a compound test run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommandRunReport {
    pub command: String,
    pub args: Vec<String>,
    pub passed: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
}

/// RAII scratch directory: thin wrapper over [`sace_host::ScratchDir`] honoring
/// [`scratch_base_dir`] and formatting errors with [`path_error`].
#[derive(Debug)]
pub(crate) struct ScratchDir(sace_host::ScratchDir);

impl ScratchDir {
    pub(crate) fn path(&self) -> &Path {
        self.0.path()
    }

    pub(crate) fn create() -> Result<Self, String> {
        Self::create_in(&scratch_base_dir(), "sace-run-tests")
    }

    /// A fresh, uniquely named directory `<base>/<prefix>-<pid>-<seq>` (canonicalized), removed
    /// with everything in it (never following links) when the guard drops.
    pub(crate) fn create_in(base: &Path, prefix: &str) -> Result<Self, String> {
        sace_host::ScratchDir::create_in(base, prefix)
            .map(Self)
            .map_err(|e| path_error("create scratch dir", base, &e))
    }
}

/// Environment variables naming the scratch root every `run_tests` projection, per-process
/// Cargo target dir and test-slot workspace lives under (issue #282), in priority order: the
/// first non-empty ABSOLUTE value wins. Point it at a short path (e.g. `C:\.sace\t`) on Windows
/// so deep repository paths stay under the 260-char `MAX_PATH`.
pub const SCRATCH_ROOT_ENV_VARS: [&str; 2] = ["SACE_SCRATCH_ROOT", "SACE_SCRATCH_DIR"];

/// The scratch root pinned for this process by `sace-server serve --scratch-root`.
static SCRATCH_ROOT_OVERRIDE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Pin this process's scratch root (`sace-server serve --scratch-root <dir>`): `root` must be
/// absolute and is created if missing. It wins over [`SCRATCH_ROOT_ENV_VARS`]. Pinning the same
/// root twice is a no-op; pinning a different one once a root is pinned is an error.
pub fn set_scratch_root(root: PathBuf) -> Result<(), String> {
    if !root.is_absolute() {
        return Err(format!(
            "--scratch-root {} must be an absolute path",
            root.display()
        ));
    }
    fs::create_dir_all(&root).map_err(|e| path_error("create scratch root", &root, &e))?;
    match SCRATCH_ROOT_OVERRIDE.set(root) {
        Ok(()) => Ok(()),
        Err(root) if SCRATCH_ROOT_OVERRIDE.get() == Some(&root) => Ok(()),
        Err(root) => Err(format!(
            "scratch root already pinned; cannot repin it to {}",
            root.display()
        )),
    }
}

/// The directory `run_tests` stages its scratch projections (`sace-run-tests-<pid>-<seq>`) and
/// per-process Cargo target dirs (`sace-t/<hash>-p<pid>`, test-slot workspaces inside) under:
/// - the `--scratch-root` pinned by [`set_scratch_root`], else
/// - the first absolute [`SCRATCH_ROOT_ENV_VARS`] value (created if missing), else
/// - on Windows, the short per-user `<drive>:\.sace\<user>\t` (#296) when it can be created
///   and written (issue #282:
///   `C:\Users\<user>\AppData\Local\Temp\...` alone eats ~40 of the 260 `MAX_PATH` chars), else
/// - [`std::env::temp_dir`].
#[must_use]
pub fn scratch_base_dir() -> PathBuf {
    if let Some(root) = SCRATCH_ROOT_OVERRIDE.get() {
        return root.clone();
    }
    if let Some(root) = configured_scratch_root(|key| std::env::var_os(key))
        && fs::create_dir_all(&root).is_ok()
    {
        return root;
    }
    default_scratch_base_dir()
}

/// [`scratch_base_dir`] as this process would resolve it, WITHOUT creating or probing anything
/// (for reports such as `sace-server doctor`): the pinned root, else the first absolute
/// [`SCRATCH_ROOT_ENV_VARS`] value, else (on Windows) the short per-user
/// `<drive>:\.sace\<user>\t` when it already exists, else [`std::env::temp_dir`].
#[must_use]
pub fn scratch_base_dir_for_report() -> PathBuf {
    if let Some(root) = SCRATCH_ROOT_OVERRIDE.get() {
        return root.clone();
    }
    if let Some(root) = configured_scratch_root(|key| std::env::var_os(key)) {
        return root;
    }
    #[cfg(windows)]
    {
        let system_drive = std::env::var_os("SystemDrive");
        let temp_dir = std::env::temp_dir().to_string_lossy().into_owned();
        if let Some(root) = short_scratch_root_candidate(
            &temp_dir,
            system_drive
                .as_deref()
                .map(|d| d.to_string_lossy())
                .as_deref(),
            &scratch_user_identity(|key| std::env::var_os(key), &temp_dir),
        )
        .filter(|root| root.is_dir())
        {
            return root;
        }
    }
    std::env::temp_dir()
}

/// The first non-empty absolute [`SCRATCH_ROOT_ENV_VARS`] value `get` returns.
#[must_use]
pub fn configured_scratch_root(
    get: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<PathBuf> {
    SCRATCH_ROOT_ENV_VARS
        .iter()
        .filter_map(|key| get(key))
        .filter(|raw| !raw.is_empty())
        .map(PathBuf::from)
        .find(|root| root.is_absolute())
}

/// [`scratch_base_dir`] without an explicit root: the probed Windows short root, else the temp
/// dir.
fn default_scratch_base_dir() -> PathBuf {
    #[cfg(windows)]
    {
        static SHORT_ROOT: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
        let short = SHORT_ROOT.get_or_init(|| {
            let system_drive = std::env::var_os("SystemDrive");
            let temp_dir = std::env::temp_dir().to_string_lossy().into_owned();
            short_scratch_root_candidate(
                &temp_dir,
                system_drive
                    .as_deref()
                    .map(|d| d.to_string_lossy())
                    .as_deref(),
                &scratch_user_identity(|key| std::env::var_os(key), &temp_dir),
            )
            .filter(|root| is_writable_dir(root))
        });
        if let Some(root) = short {
            return root.clone();
        }
    }
    std::env::temp_dir()
}

/// The short, per-user Windows scratch root `<drive>:\.sace\<user>\t` on the drive of
/// `temp_dir` (a `C:\...` or `\\?\C:\...` path), else of `system_drive` (`%SystemDrive%`, e.g.
/// `C:`); `None` when neither names a drive letter (e.g. a UNC temp dir). `<user>` is the first
/// 8 hex digits of the SHA-256 of the lowercased `user` identity ([`scratch_user_identity`]), so
/// two accounts on one machine never share, or pre-create for each other, one drive-root
/// scratch tree (#296; the old shared `<drive>:\.sace\t` was).
#[cfg(any(windows, test))]
fn short_scratch_root_candidate(
    temp_dir: &str,
    system_drive: Option<&str>,
    user: &str,
) -> Option<PathBuf> {
    let drive_of = |raw: &str| {
        let raw = raw.strip_prefix(r"\\?\").unwrap_or(raw);
        let mut chars = raw.chars();
        match (chars.next(), chars.next()) {
            (Some(letter), Some(':')) if letter.is_ascii_alphabetic() => {
                Some(letter.to_ascii_uppercase())
            }
            _ => None,
        }
    };
    let drive = drive_of(temp_dir).or_else(|| system_drive.and_then(drive_of))?;
    let user = sace_model::sha256_hex(user.to_lowercase().as_bytes());
    let user = user.get(..8).unwrap_or(user.as_str());
    Some(PathBuf::from(format!(r"{drive}:\.sace\{user}\t")))
}

/// Who this process runs as, for the per-user [`short_scratch_root_candidate`] (#296): the
/// account's profile dir (`%USERPROFILE%`), else `%USERDOMAIN%\%USERNAME%`, else the per-user
/// `temp_dir`.
#[cfg(any(windows, test))]
fn scratch_user_identity(
    get: impl Fn(&str) -> Option<std::ffi::OsString>,
    temp_dir: &str,
) -> String {
    let var = |key: &str| {
        get(key)
            .map(|value| value.to_string_lossy().into_owned())
            .filter(|value| !value.is_empty())
    };
    var("USERPROFILE")
        .or_else(|| {
            var("USERNAME").map(|name| match var("USERDOMAIN") {
                Some(domain) => format!(r"{domain}\{name}"),
                None => name,
            })
        })
        .unwrap_or_else(|| temp_dir.to_owned())
}

/// Whether `root` exists (created if missing) and a file can be created in it.
#[cfg(windows)]
fn is_writable_dir(root: &Path) -> bool {
    if fs::create_dir_all(root).is_err() {
        return false;
    }
    let probe = root.join(format!(".probe-{}", std::process::id()));
    let created = fs::File::create(&probe).is_ok();
    let _ = fs::remove_file(&probe);
    created
}

/// Windows' classic `MAX_PATH` (260 UTF-16 units including the terminating NUL).
pub const WINDOWS_MAX_PATH: usize = 260;

/// A Windows path this long (or longer) is within reach of `MAX_PATH`: `CreateDirectory` refuses
/// anything over 248 chars even before the file name is appended.
pub const WINDOWS_MAX_PATH_HINT_LEN: usize = 248;

/// The actionable hint for a filesystem failure on a `path_len`-char path with OS error code
/// `raw_os_error`, when it looks like Windows' `MAX_PATH` limit (issue #282): a path of at least
/// [`WINDOWS_MAX_PATH_HINT_LEN`] chars, or `ERROR_FILENAME_EXCED_RANGE` (206). `None` elsewhere
/// (and never off Windows, where `PATH_MAX` is far larger).
#[must_use]
pub fn max_path_hint(
    path_len: usize,
    raw_os_error: Option<i32>,
    is_windows: bool,
) -> Option<String> {
    const ERROR_FILENAME_EXCED_RANGE: i32 = 206;
    let suspicious =
        path_len >= WINDOWS_MAX_PATH_HINT_LEN || raw_os_error == Some(ERROR_FILENAME_EXCED_RANGE);
    (is_windows && suspicious).then(|| {
        format!(
            "the path is {path_len} chars, near or over Windows' {WINDOWS_MAX_PATH}-char \
             MAX_PATH: set SACE_SCRATCH_ROOT (or `sace-server serve --scratch-root`) to a short \
             directory such as C:\\.sace\\t, or enable long paths (registry \
             HKLM\\SYSTEM\\CurrentControlSet\\Control\\FileSystem LongPathsEnabled=1); \
             `sace-server doctor --runtime` reports the headroom (path_headroom)"
        )
    })
}

/// `"<action> <path>: <error>"`, plus the [`max_path_hint`] when the failure looks like Windows'
/// `MAX_PATH`.
pub(crate) fn path_error(action: &str, path: &Path, error: &std::io::Error) -> String {
    let message = format!("{action} {}: {error}", path.display());
    match max_path_hint(path.as_os_str().len(), error.raw_os_error(), cfg!(windows)) {
        Some(hint) => format!("{message} (hint: {hint})"),
        None => message,
    }
}

/// RAII GC pin on a committed snapshot for the duration of a run.
struct PinGuard<'a> {
    store: &'a mut dyn ObjectStore,
    pin_id: String,
}

impl Drop for PinGuard<'_> {
    fn drop(&mut self) {
        self.store.unpin(&self.pin_id);
    }
}

impl<'a> PinGuard<'a> {
    fn acquire(store: &'a mut dyn ObjectStore, snapshot_id: &str) -> Result<Self, String> {
        let pin_id = format!(
            "test:{}:{}",
            std::process::id(),
            NEXT_RUN.fetch_add(1, Ordering::Relaxed)
        );
        store
            .pin_snapshot(&pin_id, snapshot_id.to_string())
            .map_err(|e| format!("failed to pin snapshot {snapshot_id}: {e}"))?;
        Ok(Self { store, pin_id })
    }

    fn store(&self) -> &dyn ObjectStore {
        &*self.store
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "wall-clock read used ONLY for the run_tests timeout and duration telemetry; never \
              feeds engine state, hashes or snapshot ids"
)]
fn wall_clock_now() -> Instant {
    Instant::now()
}

/// A `run_tests` call planned by [`prepare_tests`] (Phase A, under the caller's store / server
/// locks). It owns everything the command needs (the planned snapshot is already read, and a
/// committed snapshot already unpinned), so [`PreparedTestRun::run`] projects, materializes and
/// runs it with NO `ObjectStore` and no lock: `sace-server` drops both repo mutexes in between.
#[derive(Debug, Clone)]
pub struct PreparedTestRun {
    plan: Materialization,
    spec: TestRunSpec,
    batch: Option<CommandBatch>,
    tx_id: Option<u64>,
    repo_root: Option<PathBuf>,
    impact: ImpactRun,
    /// Stable workspace to delta-sync into instead of a fresh ephemeral scratch dir
    /// ([`PreparedTestRun::with_workspace_slot`]).
    workspace_slot: Option<PathBuf>,
    /// `workspace_slot`'s warm state ([`PreparedTestRun::with_warm_workspace_slot`]).
    warm_slot: Option<WarmSlot>,
    /// Content-addressed test cache key when this run is eligible to store on pass.
    cache_key: Option<String>,
    /// Pre-resolved passing report when Phase A hit `test_result_cache`.
    cached_hit: Option<TestRunReport>,
    /// Single-flight coalescer for concurrent identical cacheable misses (#361).
    coalescer: Option<InFlightTestCoalescer>,
    /// Optional L2 shared remote HTTP test cache client for off-lock GET/PUT (#361).
    remote_cache: Option<std::sync::Arc<RemoteTestCacheClient>>,
    /// Cache miss or bypass reason computed in Phase A (`server.rs`).
    cache_miss_reason: Option<String>,
}

#[derive(Debug, Clone)]
struct CommandBatch {
    commands: Vec<(String, Vec<String>)>,
    fail_fast: bool,
    pub cacheable: bool,
    /// Longest `timeout_secs` of the suites batched by a default run (#298), else `None`.
    timeout_secs: Option<u64>,
}

impl PreparedTestRun {
    /// Record an `impacted_only` plan's outcome ([`apply_impact_plan`]) on the final report.
    #[must_use]
    pub fn with_impact(mut self, impact: ImpactRun) -> Self {
        self.impact = impact;
        self
    }

    /// Build into `dir` unless the spec names its own `CARGO_TARGET_DIR`
    /// ([`TestRunSpec::with_default_cargo_target_dir`]).
    #[must_use]
    pub fn with_cargo_target_dir(mut self, dir: &Path) -> Self {
        self.spec = self.spec.with_default_cargo_target_dir(dir);
        self
    }

    /// Run in the STABLE workspace `dir` (created if missing) instead of a fresh ephemeral
    /// scratch dir: the run is staged as usual, then delta-synced into `dir`
    /// ([`materialize_slot`]), so absolute paths and unchanged files' mtimes survive across runs
    /// and Cargo's incremental fingerprints stay valid. `dir` must be held exclusively by this
    /// run (`sace-server` keys it by its Cargo test slot) and lie outside `repo_root`.
    #[must_use]
    pub fn with_workspace_slot(mut self, dir: &Path) -> Self {
        self.workspace_slot = Some(dir.to_path_buf());
        self
    }

    /// Build a Phase A cache hit carrying the resolved command metadata without planning an overlay.
    fn cached_hit(
        spec: TestRunSpec,
        batch: Option<CommandBatch>,
        tx_id: Option<u64>,
        repo_root: Option<&Path>,
        impact: ImpactRun,
        report: TestRunReport,
    ) -> Self {
        Self {
            plan: Materialization::full(Snapshot::default(), &BTreeSet::new()),
            spec,
            batch,
            tx_id,
            repo_root: repo_root.map(Path::to_path_buf),
            impact,
            workspace_slot: None,
            warm_slot: None,
            cache_key: None,
            cached_hit: Some(report),
            coalescer: None,
            remote_cache: None,
            cache_miss_reason: None,
        }
    }

    /// `true` when Phase A resolved a passing entry from `test_result_cache`.
    #[must_use]
    pub fn is_cache_hit(&self) -> bool {
        self.cached_hit.is_some()
    }

    /// Content-addressed cache key eligible to store on pass (`None` when uncacheable or already hit).
    #[must_use]
    pub fn cache_key(&self) -> Option<&str> {
        self.cache_key.as_deref()
    }

    /// Attach the cache key computed in Phase A for post-run persistence on pass.
    #[must_use]
    pub fn with_cache_key(mut self, cache_key: Option<String>) -> Self {
        self.cache_key = cache_key;
        self
    }

    /// Attach the cache miss or bypass reason computed in Phase A.
    #[must_use]
    pub fn with_cache_miss_reason(mut self, reason: Option<String>) -> Self {
        self.cache_miss_reason = reason;
        self
    }

    /// Attach a single-flight coalescer for concurrent identical cacheable misses (#361).
    #[must_use]
    pub fn with_coalescer(mut self, coalescer: Option<InFlightTestCoalescer>) -> Self {
        self.coalescer = coalescer;
        self
    }

    /// Phase B: project the plan through `adapter`, materialize the workspace, run the command
    /// (hard timeout, process-group kill) and remove an ephemeral workspace on every exit path.
    pub fn run(self, adapter: &dyn LanguageAdapter) -> Result<TestRunReport, String> {
        if let Some(hit) = self.cached_hit {
            return Ok(self.impact.finish(hit));
        }
        let leader = if let Some(coalescer) = self.coalescer.as_ref() {
            match coalescer.acquire_if_eligible(self.cache_key.is_some(), self.cache_key.as_deref())
            {
                Some(CoalesceRole::Leader(leader)) => Some(leader),
                Some(CoalesceRole::Follower(follower)) => {
                    let wait_started = wall_clock_now();
                    if let CoalescedOutcome::Hit(entry) = follower.wait() {
                        let wait_ms = elapsed_ms(wait_started);
                        let report = TestCacheCodec::report_from_entry(
                            &entry,
                            self.plan.snapshot.snapshot_id.clone(),
                            self.tx_id,
                            wait_ms,
                        );
                        return Ok(self.impact.finish(report));
                    }
                    None
                }
                None => None,
            }
        } else {
            None
        };
        if let (Some(key), Some(remote)) = (self.cache_key.as_deref(), self.remote_cache.as_ref()) {
            let l2_started = wall_clock_now();
            if let Some(entry) = remote.get(key)
                && sace_engine::check_cacheable_test_result(&entry).is_ok()
            {
                let lookup_ms = elapsed_ms(l2_started);
                if let Some(leader) = leader {
                    leader.complete_pass(entry.clone());
                }
                let report = TestCacheCodec::report_from_remote_entry(
                    &entry,
                    self.plan.snapshot.snapshot_id.clone(),
                    self.tx_id,
                    lookup_ms,
                );
                return Ok(self.impact.finish(report));
            }
        }
        let mut report = execute(
            adapter,
            self.repo_root.as_deref(),
            &self.plan,
            &self.spec,
            self.tx_id,
            self.workspace_slot
                .as_deref()
                .map(|dir| (dir, self.warm_slot.as_ref())),
            self.batch.as_ref(),
        )?;
        if report.cache_miss_reason.is_none() {
            report.cache_miss_reason = self.cache_miss_reason;
        }
        let cacheable_pass =
            report.passed && !report.timed_out && !report.cached && report.exit_code == Some(0);
        if cacheable_pass {
            let entry = sace_engine::CachedTestResult {
                exit_code: 0,
                stdout_tail: report.stdout.clone(),
                stderr_tail: report.stderr.clone(),
                duration_ms: report.duration_ms,
                created_at: 0,
                last_used_at: 0,
            };
            if let Some(leader) = leader {
                leader.complete_pass(entry.clone());
            }
            if let (Some(key), Some(remote)) =
                (self.cache_key.as_deref(), self.remote_cache.as_ref())
                && !remote.is_read_only()
            {
                let _ = remote.put(key, &entry);
            }
        } else if let Some(leader) = leader {
            leader.complete_non_cacheable();
        }
        Ok(self.impact.finish(report))
    }
    /// Attach an optional L2 shared remote HTTP test cache client for off-lock GET/PUT (#361).
    #[must_use]
    pub fn with_remote_cache(
        mut self,
        client: Option<std::sync::Arc<RemoteTestCacheClient>>,
    ) -> Self {
        self.remote_cache = client;
        self
    }
}

/// Phase A of `run_tests`: validate `spec` and plan `target` against `store`. A committed
/// snapshot is pinned only while it is read here; the result borrows nothing, so the caller can
/// release every repo lock before [`PreparedTestRun::run`].
// @sace-calls with_js_bin_path
pub fn prepare_tests(
    store: &mut dyn ObjectStore,
    repo_root: Option<&Path>,
    target: RunTarget,
    spec: TestRunSpec,
) -> Result<PreparedTestRun, String> {
    let spec = with_local_runner(spec, repo_root);
    let spec = with_js_bin_path(spec, repo_root);
    if spec.command.trim().is_empty() {
        return Err("run_tests requires a non-empty `command`".into());
    }
    let (plan, tx_id) = match target {
        RunTarget::Staged { tx_id, plan } => (plan, Some(tx_id)),
        RunTarget::Committed { commit, mode } => {
            let pin = PinGuard::acquire(store, &commit.snapshot_id)?;
            let st = pin.store();
            let wants_delta = use_delta(st, &commit.snapshot_id, mode, repo_root.is_some())?;
            let delta = match root_snapshot_of(st, &commit.commit_id) {
                Some(disk) if wants_delta => {
                    plan_delta(st, &disk, &commit.snapshot_id, BTreeSet::new(), &|seeds| {
                        st.get_closure_snapshot(&commit.snapshot_id, seeds)
                            .map_err(|e| e.to_string())
                    })?
                }
                _ => None,
            };
            let plan = if let Some(plan) = delta {
                plan
            } else {
                let snapshot = st
                    .get_snapshot(&commit.snapshot_id)
                    .map_err(|e| e.to_string())?;
                let mut plan =
                    Materialization::full(snapshot, &committed_reference_paths(st, &commit));
                if wants_delta {
                    plan.note = Some(DELTA_FALLBACK_NOTE.to_string());
                }
                plan
            };
            let mut plan = plan;
            realize::plan_load_set(&mut plan, repo_root, &spec, &|paths| {
                cache::load_paths(st, &commit.snapshot_id, paths)
            })?;
            // Every byte the run needs is now owned by `plan`: unpin before the command runs.
            drop(pin);
            (plan, None)
        }
    };
    Ok(PreparedTestRun {
        plan,
        spec,
        batch: None,
        tx_id,
        repo_root: repo_root.map(Path::to_path_buf),
        impact: ImpactRun::default(),
        workspace_slot: None,
        warm_slot: None,
        cache_key: None,
        cached_hit: None,
        coalescer: None,
        remote_cache: None,
        cache_miss_reason: None,
    })
}

/// Run `spec` against `target`, projecting through `adapter` and overlaying the rest of
/// `repo_root` (if any): [`prepare_tests`] then [`PreparedTestRun::run`] in one call.
pub fn run_tests(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    repo_root: Option<&Path>,
    target: RunTarget,
    spec: &TestRunSpec,
) -> Result<TestRunReport, String> {
    prepare_tests(store, repo_root, target, spec.clone())?.run(adapter)
}

#[cfg(test)]
mod timeout_tests;

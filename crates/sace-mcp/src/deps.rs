//! SACE-native dependency management (#160): `install_packages` adds, removes or syncs packages
//! with the repo's own package manager in a persistent per-branch dependency workspace, then
//! re-imports every manifest / lockfile the command changed and commits them onto the branch as
//! ONE SACE commit.
//!
//! - [`detect_package_manager`]: lockfile-first detection from the snapshot's root paths.
//! - [`validate_package_spec`]: strict spec validation (no option injection, no shell
//!   metacharacters, no paths, URLs or Git shorthands). Commands are argv vectors, never `sh -c`.
//! - [`build_manager_command`]: `(program, args)` for every manager and action.
//! - [`run_install_packages`]: materialize the branch's manifests into
//!   `<work_dir>/deps-workspace/<branch>` (where `node_modules/`, `target/` and `.venv/` persist
//!   across runs), run the command with a bounded timeout through a pluggable [`DepsRunner`],
//!   diff, re-import through the repo's `LanguageAdapter` and commit.

use crate::McpServer;
use crate::test_runner::FULL_PROJECTION_MAX_CONTAINERS;
use sace_adapter_rs::cargo_layout::CARGO_PACKAGE_ENTRY_POINTS;
use sace_engine::slice::{MemberIndex, container_meta_eq, same_record, strip_banner};
use sace_engine::store::commit_snapshot_onto;
use sace_engine::{
    LanguageAdapter, ObjectStore, StoreError, apply_overlay, validate_container_path,
};
use sace_model::{Commit, Container, ContainerId, Snapshot, SymbolId, SymbolVersion};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::Duration;

/// Default bound on one package-manager run (`install_packages` never waits longer).
pub const DEFAULT_DEPS_TIMEOUT: Duration = Duration::from_mins(3);

/// Longest accepted package spec (npm's package-name limit).
pub const MAX_PACKAGE_SPEC_LEN: usize = 214;

/// Most packages one `install_packages` call may add or remove.
pub const MAX_PACKAGES: usize = 64;

/// Longest accepted `branch` name.
const MAX_BRANCH_LEN: usize = 255;

/// Longest accepted commit `message`.
const MAX_MESSAGE_LEN: usize = 4096;

/// Whitespace-separated argv prefix (no shell) that replaces the package-manager program: the
/// manager program and its arguments are appended, e.g. `node /opt/fake-npm.js` runs
/// `node /opt/fake-npm.js npm install ...`. Keeps tests and air-gapped hosts offline.
pub const COMMAND_OVERRIDE_ENV: &str = "SACE_DEPS_COMMAND_OVERRIDE";

/// Base directory of the persistent dependency workspaces (see [`default_work_dir`]).
pub const WORK_DIR_ENV: &str = "SACE_DEPS_WORK_DIR";

/// Subdirectory of the work dir holding one workspace per branch.
pub const WORKSPACE_DIR: &str = "deps-workspace";

/// Bytes of stdout / stderr kept (the tail) per run.
const OUTPUT_TAIL_BYTES: usize = 8192;

/// Bytes of stderr quoted in a failure message.
const ERROR_TAIL_BYTES: usize = 2048;

/// How often a running package manager is polled for exit.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// How long the output readers may lag behind the exited process.
const READER_GRACE: Duration = Duration::from_secs(5);

/// Workspace-relative list of the files the last run projected (stale ones are removed).
const PROJECTED_LIST: &str = ".sace-deps-projected";

/// Directories never walked for manifests: the dependency caches and build output persist here.
const SKIP_DIRS: &[&str] = &[
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    ".git",
    ".pnpm-store",
];

/// Every manifest / lockfile `install_packages` projects, watches and commits.
pub const DEPS_FILES: &[&str] = &[
    "package.json",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
    "yarn.lock",
    ".yarnrc.yml",
    "bun.lock",
    "Cargo.toml",
    "Cargo.lock",
    "pyproject.toml",
    "uv.lock",
    "poetry.lock",
    "pdm.lock",
    "requirements.txt",
];

/// A supported package manager.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PackageManager {
    Npm,
    Pnpm,
    Yarn,
    Bun,
    Cargo,
    Uv,
    Poetry,
    Pdm,
    Hatch,
    Pip,
}

impl PackageManager {
    /// Every manager, in detection-priority order.
    pub const ALL: [Self; 10] = [
        Self::Pnpm,
        Self::Yarn,
        Self::Bun,
        Self::Npm,
        Self::Cargo,
        Self::Uv,
        Self::Poetry,
        Self::Pdm,
        Self::Hatch,
        Self::Pip,
    ];

    /// Wire name (`npm`, `pnpm`, ...).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Npm => "npm",
            Self::Pnpm => "pnpm",
            Self::Yarn => "yarn",
            Self::Bun => "bun",
            Self::Cargo => "cargo",
            Self::Uv => "uv",
            Self::Poetry => "poetry",
            Self::Pdm => "pdm",
            Self::Hatch => "hatch",
            Self::Pip => "pip",
        }
    }

    /// Executable run for this manager (`pip` runs as an interpreter module).
    pub fn program(self) -> &'static str {
        match self {
            Self::Pip if cfg!(windows) => {
                if !program_on_path("python") && program_on_path("py") {
                    "py"
                } else {
                    "python"
                }
            }
            Self::Pip => "python",
            other => other.as_str(),
        }
    }

    /// Manifests / lockfiles this manager may create or rewrite: the only NEW files a run
    /// commits (a rewritten file that was already projected is always committed).
    pub fn tracked_files(self) -> &'static [&'static str] {
        match self {
            Self::Npm => &["package.json", "package-lock.json", "npm-shrinkwrap.json"],
            Self::Pnpm => &["package.json", "pnpm-lock.yaml", "pnpm-workspace.yaml"],
            Self::Yarn => &["package.json", "yarn.lock", ".yarnrc.yml"],
            Self::Bun => &["package.json", "bun.lock"],
            Self::Cargo => &["Cargo.toml", "Cargo.lock"],
            Self::Uv => &["pyproject.toml", "uv.lock"],
            Self::Poetry => &["pyproject.toml", "poetry.lock"],
            Self::Pdm => &["pyproject.toml", "pdm.lock"],
            Self::Hatch => &["pyproject.toml"],
            Self::Pip => &["requirements.txt"],
        }
    }
}

impl fmt::Display for PackageManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What `install_packages` does.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DepsAction {
    /// Add (or upgrade) `packages`.
    Add,
    /// Remove `packages`.
    Remove,
    /// Re-resolve the lockfile from the manifest and refresh the dependency cache.
    #[default]
    Sync,
}

impl DepsAction {
    /// Wire name (`add`, `remove`, `sync`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Remove => "remove",
            Self::Sync => "sync",
        }
    }
}

/// `install_packages` parameters (MCP arguments / `POST /v1/repos/{repo}/deps` body). Every
/// field is optional: `action` defaults to `sync` and `branch` to `main`; unknown fields are
/// rejected.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct InstallPackagesRequest {
    pub action: DepsAction,
    /// Package specs (`@scope/pkg@^1.2.3`, `serde@1.0`, `fastapi>=0.110`, `uvicorn[standard]`).
    pub packages: Vec<String>,
    /// Add / remove as a development dependency.
    pub dev: bool,
    /// Explicit manager (default: detected from the branch's root manifests / lockfiles).
    pub manager: Option<PackageManager>,
    /// SACE branch to commit onto (default `main`).
    pub branch: Option<String>,
    /// Commit message (default: generated from the action).
    pub message: Option<String>,
    /// Target workspace package name (`--filter` / `-w` / `-p` / `--package`, #222 H3).
    pub package: Option<String>,
    /// Repo-relative subdirectory holding the package manifest (`frontend`, `packages/web`, #222 H3).
    pub dir: Option<String>,
}

/// Outcome of one `install_packages` call.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct InstallPackagesResult {
    pub manager: PackageManager,
    pub action: DepsAction,
    pub packages: Vec<String>,
    pub branch: String,
    /// New SACE commit on `branch` (`None`: no manifest or lockfile changed).
    pub commit_id: Option<String>,
    /// Workspace-relative manifests / lockfiles added, rewritten or removed (sorted).
    pub updated_files: Vec<String>,
    /// Manifests / lockfiles the run changed that the repo's adapters never import (e.g.
    /// `package-lock.json`, which the built-in config adapter treats as generated): kept in the
    /// persistent workspace for the next run, never committed.
    #[serde(default)]
    pub untracked_files: Vec<String>,
    /// Exact argv that ran (program first).
    pub command: Vec<String>,
    pub stdout_tail: String,
    pub stderr_tail: String,
}

/// Machine-readable [`DepsError`] category.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DepsErrorCode {
    /// Malformed request (missing packages, bad branch name, unknown field, ...).
    InvalidRequest,
    /// A package spec failed [`validate_package_spec`].
    InvalidPackage,
    /// No supported manifest at the branch root and no explicit `manager`.
    NoManifest,
    /// The target branch does not exist.
    BranchNotFound,
    /// The dependency workspace could not be prepared or read.
    Workspace,
    /// The package manager could not start or exited unsuccessfully.
    CommandFailed,
    /// The package manager exceeded its timeout and was killed.
    TimedOut,
    /// The adapter could not project or re-import a manifest.
    Import,
    /// The branch moved, or another run holds the workspace: retry.
    Conflict,
    /// The object store failed.
    Store,
    /// The caller's write scope or repository policy forbids the change.
    PolicyDenied,
}

impl DepsErrorCode {
    /// Wire name (`invalid_package`, `no_manifest`, ...).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::InvalidPackage => "invalid_package",
            Self::NoManifest => "no_manifest",
            Self::BranchNotFound => "branch_not_found",
            Self::Workspace => "workspace",
            Self::CommandFailed => "command_failed",
            Self::TimedOut => "timed_out",
            Self::Import => "import",
            Self::Conflict => "conflict",
            Self::Store => "store",
            Self::PolicyDenied => "POLICY_DENIED",
        }
    }
}

/// Structured `install_packages` failure. Its messages carry the keywords the REST layer maps
/// to statuses: `not found` (unknown branch, `404`), `conflict` (branch moved / workspace busy,
/// `409`), `storage error` (`500`); anything else is `400`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DepsError {
    pub code: DepsErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_violation: Option<Box<sace_model::policy::PolicyViolation>>,
}

impl DepsError {
    pub fn new(code: DepsErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            policy_violation: None,
        }
    }

    fn from_policy_error(error: sace_engine::CommitError) -> Self {
        match error {
            sace_engine::CommitError::PolicyDenied(violation) => Self {
                code: DepsErrorCode::PolicyDenied,
                message: violation.to_string(),
                policy_violation: Some(violation),
            },
            error => Self::new(DepsErrorCode::Store, error.to_string()),
        }
    }
}

impl fmt::Display for DepsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "install_packages {}: {}",
            self.code.as_str(),
            self.message
        )
    }
}

impl std::error::Error for DepsError {}

/// Strictly validate ONE package spec before it reaches a package manager's argv.
///
/// Accepted: registry specs of every supported ecosystem (`left-pad`, `@scope/pkg@^1.2.3`,
/// `serde@1.0`, `fastapi>=0.110`, `uvicorn[standard]`, `django>=4,<5`). Rejected: empty or over
/// [`MAX_PACKAGE_SPEC_LEN`] bytes; a first character other than an ASCII letter, digit or `@`
/// (so never `-x`: no option injection, and never `./`, `/` or `<`); whitespace, control
/// characters, quotes and every shell metacharacter (`;`, `&`, `|`, `` ` ``, `$`, `(`, `)`, `\`,
/// `#`, ...); `..`; URLs and `file:` / `git+` / `npm:` prefixes (no `:` at all); and `/` outside
/// one npm `@scope/name`, so a `user/repo` Git shorthand never resolves. `<` and `>` only occur
/// inside a version comparator after the name, and no shell ever sees the argv.
pub fn validate_package_spec(spec: &str) -> Result<(), DepsError> {
    let reject = |why: &str| {
        Err(DepsError::new(
            DepsErrorCode::InvalidPackage,
            format!("package spec `{}` rejected: {why}", spec.escape_debug()),
        ))
    };
    if spec.is_empty() {
        return reject("empty");
    }
    if spec.len() > MAX_PACKAGE_SPEC_LEN {
        return reject("longer than 214 bytes");
    }
    if spec.starts_with('-') {
        return reject("starts with `-` (option injection)");
    }
    if !spec.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '@') {
        return reject("must start with an ASCII letter, digit or `@`");
    }
    if let Some(bad) = spec.chars().find(|c| !is_spec_char(*c)) {
        return reject(&format!("forbidden character `{}`", bad.escape_debug()));
    }
    if spec.contains("..") {
        return reject("contains `..`");
    }
    let slashes = spec.matches('/').count();
    if slashes > 1 || (slashes == 1 && !spec.starts_with('@')) {
        return reject("`/` is only allowed in one npm `@scope/name`");
    }
    if spec.starts_with('@') && (slashes == 0 || spec.starts_with("@/")) {
        return reject("a leading `@` must start an npm `@scope/name`");
    }
    Ok(())
}

/// Characters a package spec may contain (see [`validate_package_spec`]).
fn is_spec_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "@/._-^~=<>!*+,[]".contains(c)
}

/// Validate a whole request: `add` / `remove` need 1..=[`MAX_PACKAGES`] valid specs, `sync`
/// takes none; `branch` must be a plain ref name and `message` is bounded.
pub fn validate_request(request: &InstallPackagesRequest) -> Result<(), DepsError> {
    let invalid = |message: String| Err(DepsError::new(DepsErrorCode::InvalidRequest, message));
    match request.action {
        DepsAction::Add | DepsAction::Remove if request.packages.is_empty() => {
            return invalid(format!(
                "`{}` needs at least one package",
                request.action.as_str()
            ));
        }
        DepsAction::Sync if !request.packages.is_empty() => {
            return invalid("`sync` takes no packages".to_string());
        }
        _ => {}
    }
    if request.packages.len() > MAX_PACKAGES {
        return invalid(format!("at most {MAX_PACKAGES} packages per call"));
    }
    for spec in &request.packages {
        validate_package_spec(spec)?;
    }
    if let Some(branch) = &request.branch {
        validate_branch(branch)?;
    }
    if request
        .message
        .as_ref()
        .is_some_and(|m| m.len() > MAX_MESSAGE_LEN)
    {
        return invalid(format!("`message` is longer than {MAX_MESSAGE_LEN} bytes"));
    }
    if let Some(package) = &request.package {
        workspace::validate_workspace_package(package)?;
    }
    if let Some(dir) = &request.dir {
        workspace::validate_workspace_dir(dir)?;
    }
    Ok(())
}

/// A plain ref name: non-blank, bounded, no whitespace / control characters / `..`, and never
/// option-like (`-x`).
fn validate_branch(branch: &str) -> Result<(), DepsError> {
    if branch.trim().is_empty()
        || branch.len() > MAX_BRANCH_LEN
        || branch.starts_with('-')
        || branch.contains("..")
        || branch.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(DepsError::new(
            DepsErrorCode::InvalidRequest,
            format!(
                "`branch` must be a ref name of at most {MAX_BRANCH_LEN} bytes without whitespace, \
                 control characters or `..` that does not start with `-`"
            ),
        ));
    }
    Ok(())
}

/// Detect the package manager from a snapshot's container paths. Root lockfiles and manifests
/// take priority; when no root manifest exists, falls back to unambiguous subdirectory manifests
/// (#222 H3).
pub fn detect_package_manager<'a>(
    paths: impl IntoIterator<Item = &'a str>,
    uv_available: bool,
) -> Result<PackageManager, DepsError> {
    let collected: Vec<&str> = paths.into_iter().collect();
    workspace::detect_in_paths(&collected, uv_available)
}

/// Whether the host can resolve a package-manager executable, including Windows shims.
pub fn program_on_path(program: &str) -> bool {
    sace_host::resolve_program(program, None).is_some()
}

/// `(program, args)` for `manager` doing `action` on `packages`: an argv vector, never a shell
/// string, and every spec is re-validated here (defense in depth). npm and pnpm run with
/// `--ignore-scripts` (no dependency lifecycle scripts on the SACE host). pip has no `add` /
/// `remove`: [`edit_requirements`] edits `requirements.txt` first and this command only
/// resolves it (`pip install --dry-run`), so nothing is installed into the host interpreter.
pub fn build_manager_command(
    manager: PackageManager,
    action: DepsAction,
    packages: &[String],
    dev: bool,
) -> Result<(String, Vec<String>), DepsError> {
    build_manager_command_for_request(
        manager,
        &InstallPackagesRequest {
            action,
            packages: packages.to_vec(),
            dev,
            manager: Some(manager),
            branch: None,
            message: None,
            package: None,
            dir: None,
        },
        false,
    )
}

/// The development-dependency flag of `manager` for `action` (`None`: not needed).
fn dev_flag(
    manager: PackageManager,
    action: DepsAction,
) -> Result<Option<&'static str>, DepsError> {
    match (manager, action) {
        (_, DepsAction::Sync)
        | (
            PackageManager::Npm | PackageManager::Pnpm | PackageManager::Yarn | PackageManager::Bun,
            DepsAction::Remove,
        ) => Ok(None),
        (PackageManager::Pip, DepsAction::Add | DepsAction::Remove) => Err(DepsError::new(
            DepsErrorCode::InvalidRequest,
            "pip has no development dependency group; use uv (`pyproject.toml`)",
        )),
        (PackageManager::Hatch, DepsAction::Add | DepsAction::Remove) => Err(DepsError::new(
            DepsErrorCode::InvalidRequest,
            "hatch manages dependencies in `pyproject.toml`; use `action = \"sync\"`",
        )),
        (PackageManager::Npm | PackageManager::Pnpm, DepsAction::Add) => Ok(Some("--save-dev")),
        (
            PackageManager::Yarn
            | PackageManager::Bun
            | PackageManager::Cargo
            | PackageManager::Uv
            | PackageManager::Pdm,
            DepsAction::Add,
        )
        | (PackageManager::Cargo | PackageManager::Uv | PackageManager::Pdm, DepsAction::Remove) => {
            Ok(Some("--dev"))
        }
        (PackageManager::Poetry, DepsAction::Add | DepsAction::Remove) => Ok(Some("--group=dev")),
    }
}

/// Normalized distribution name of one `requirements.txt` line (PEP 503: lowercase, runs of
/// `-`, `_`, `.` folded to `-`); `None` for blanks, comments and option lines (`-r`, `-e`).
fn requirement_name(line: &str) -> Option<String> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') || line.starts_with('-') {
        return None;
    }
    let end = line
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')))
        .unwrap_or(line.len());
    let name = line.get(..end).unwrap_or_default();
    if name.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if matches!(c, '-' | '_' | '.') {
            if !out.ends_with('-') {
                out.push('-');
            }
        } else {
            out.push(c.to_ascii_lowercase());
        }
    }
    Some(out)
}

/// Apply `add` / `remove` of `packages` to `requirements.txt` text: an added spec replaces the
/// line of the same distribution (else it is appended), a removed one drops every such line.
/// Comments, options and every other line stay byte-for-byte.
pub fn edit_requirements(text: &str, action: DepsAction, packages: &[String]) -> String {
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    match action {
        DepsAction::Sync => {}
        DepsAction::Remove => {
            let names: BTreeSet<String> = packages
                .iter()
                .map(String::as_str)
                .filter_map(requirement_name)
                .collect();
            lines.retain(|line| requirement_name(line).is_none_or(|n| !names.contains(&n)));
        }
        DepsAction::Add => {
            for spec in packages {
                let name = requirement_name(spec);
                let existing = lines
                    .iter_mut()
                    .find(|line| name.is_some() && requirement_name(line) == name);
                if let Some(line) = existing {
                    spec.clone_into(line);
                } else {
                    lines.push(spec.clone());
                }
            }
        }
    }
    let mut out = lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

/// One package-manager invocation handed to a [`DepsRunner`].
#[derive(Clone, Copy, Debug)]
pub struct DepsInvocation<'a> {
    pub manager: PackageManager,
    pub action: DepsAction,
    pub program: &'a str,
    pub args: &'a [String],
    /// Persistent dependency workspace the command runs in (its working directory).
    pub workspace: &'a Path,
    pub timeout: Duration,
}

/// What a [`DepsRunner`] observed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DepsRunOutput {
    pub success: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Executes package-manager commands. [`ProcessRunner`] spawns real processes; tests plug in a
/// deterministic, fully offline fake that edits the workspace itself.
pub trait DepsRunner: fmt::Debug + Send + Sync {
    /// Run `invocation` to completion (or its timeout).
    ///
    /// # Errors
    /// The command could not be started or awaited.
    fn run(&self, invocation: &DepsInvocation<'_>) -> Result<DepsRunOutput, String>;
}

/// Spawns the package manager directly (argv, never a shell) in the workspace: stdin closed,
/// `SACE_*` variables scrubbed, `CI=1` (non-interactive), its own process group on Unix so a
/// timeout kills the whole tree, and stdout / stderr tails bounded to 8192 bytes each.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcessRunner {
    override_argv: Vec<String>,
}

impl ProcessRunner {
    /// Runner honoring [`COMMAND_OVERRIDE_ENV`] (whitespace-split, no shell).
    pub fn from_env() -> Self {
        let raw = std::env::var(COMMAND_OVERRIDE_ENV).unwrap_or_default();
        Self::with_override(raw.split_whitespace().map(str::to_string).collect())
    }

    /// Runner that prefixes every command with `argv` (empty: run the manager itself).
    pub fn with_override(argv: Vec<String>) -> Self {
        Self {
            override_argv: argv,
        }
    }

    /// The argv actually spawned for `program args`.
    pub fn argv(&self, program: &str, args: &[String]) -> Vec<String> {
        let mut spawned = self.override_argv.clone();
        spawned.push(program.to_string());
        spawned.extend(args.iter().cloned());
        if cfg!(windows)
            && let Some(executable) = spawned.first_mut()
            && let Some(resolved) = sace_host::resolve_program(executable, None)
            && let Some(path) = resolved.to_str()
        {
            path.clone_into(executable);
        }
        spawned
    }
}

impl DepsRunner for ProcessRunner {
    fn run(&self, invocation: &DepsInvocation<'_>) -> Result<DepsRunOutput, String> {
        let spawned = self.argv(invocation.program, invocation.args);
        let Some((program, rest)) = spawned.split_first() else {
            return Err("empty command".to_string());
        };
        let resolved = sace_host::resolve_program(program, None);
        let mut command =
            sace_host::command(resolved.as_deref().unwrap_or_else(|| Path::new(program)));
        command
            .args(rest)
            .current_dir(invocation.workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if invocation.manager == PackageManager::Yarn {
            // Yarn Berry treats `CI=1` as `--immutable` and fails lockfile/cache updates (#222 M10).
            command
                .env_remove("CI")
                .env("YARN_ENABLE_IMMUTABLE_INSTALLS", "false")
                .env("YARN_ENABLE_IMMUTABLE_CACHE", "false");
        } else {
            command.env("CI", "1");
        }
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("SACE_") {
                command.env_remove(&key);
            }
        }
        own_process_group(&mut command);
        let mut child = command
            .spawn()
            .map_err(|e| format!("cannot start `{program}`: {e}"))?;
        let stdout = child.stdout.take().map(spawn_tail_reader).transpose();
        let stderr = child.stderr.take().map(spawn_tail_reader).transpose();
        let (stdout, stderr) = match (stdout, stderr) {
            (Ok(out), Ok(err)) => (out, err),
            (Err(e), _) | (_, Err(e)) => {
                kill_tree(&mut child);
                let _ = child.wait();
                return Err(e);
            }
        };
        let (status, timed_out) = wait_bounded(&mut child, invocation.timeout)?;
        let collect = |rx: Option<mpsc::Receiver<Vec<u8>>>| {
            rx.and_then(|rx| rx.recv_timeout(READER_GRACE).ok())
                .map_or_else(String::new, |bytes| tail_text(&bytes, OUTPUT_TAIL_BYTES))
        };
        Ok(DepsRunOutput {
            success: status.success() && !timed_out,
            exit_code: status.code(),
            timed_out,
            stdout: collect(stdout),
            stderr: collect(stderr),
        })
    }
}

/// Make the child lead its own process group on Unix, so [`kill_tree`] reaches its whole tree
/// (elsewhere only the direct child is killed).
fn own_process_group(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    #[cfg(not(unix))]
    let _ = command;
}

/// Wait for `child`, polling every [`POLL_INTERVAL`]; past `timeout` (measured by the polls
/// themselves, so no clock is read) the whole process tree is killed. `true` = timed out.
fn wait_bounded(child: &mut Child, timeout: Duration) -> Result<(ExitStatus, bool), String> {
    let mut waited = Duration::ZERO;
    loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|e| format!("cannot poll the package manager: {e}"))?
        {
            return Ok((status, false));
        }
        if waited >= timeout {
            kill_tree(child);
            let status = child
                .wait()
                .map_err(|e| format!("cannot reap the package manager: {e}"))?;
            return Ok((status, true));
        }
        thread::sleep(POLL_INTERVAL);
        waited += POLL_INTERVAL;
    }
}

/// Kill the package manager and its subprocesses using the host process-tree rules.
fn kill_tree(child: &mut Child) {
    sace_host::kill_tree(child);
}

/// Drain `reader` on its own thread, keeping only the last [`OUTPUT_TAIL_BYTES`] bytes.
fn spawn_tail_reader<R: Read + Send + 'static>(
    mut reader: R,
) -> Result<mpsc::Receiver<Vec<u8>>, String> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("sace-deps-output".into())
        .spawn(move || {
            let mut tail = Vec::new();
            let mut buf = [0_u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        tail.extend_from_slice(buf.get(..n).unwrap_or_default());
                        if tail.len() > 2 * OUTPUT_TAIL_BYTES {
                            tail.drain(..tail.len() - OUTPUT_TAIL_BYTES);
                        }
                    }
                }
            }
            let _ = tx.send(tail);
        })
        .map_err(|e| format!("cannot start an output reader: {e}"))?;
    Ok(rx)
}

/// Last `max` bytes of `bytes` as lossy UTF-8.
fn tail_text(bytes: &[u8], max: usize) -> String {
    let start = bytes.len().saturating_sub(max);
    String::from_utf8_lossy(bytes.get(start..).unwrap_or_default()).into_owned()
}

/// Last (at most) `max` bytes of `text`, cut on a character boundary.
fn tail_str(text: &str, max: usize) -> &str {
    let mut start = text.len().saturating_sub(max);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text.get(start..).unwrap_or_default()
}

/// Host-side inputs of [`run_install_packages`].
#[derive(Clone, Copy, Debug)]
pub struct DepsContext<'a> {
    /// Commit author.
    pub agent_id: &'a str,
    /// Base directory: workspaces live in `<work_dir>/deps-workspace/<branch>`.
    pub work_dir: &'a Path,
    /// Bound on the package-manager run (see [`DEFAULT_DEPS_TIMEOUT`]).
    pub timeout: Duration,
    /// Commit `timestamp_ms` from the host's injected clock.
    pub timestamp_ms: Option<u64>,
    /// Whether `uv` is installed (detection of `pyproject.toml` projects).
    pub uv_available: bool,
    pub runner: &'a dyn DepsRunner,
}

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
fn slug(text: &str) -> String {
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
struct WorkspaceGuard(PathBuf);

impl WorkspaceGuard {
    /// Claim `ws`; a run already holding it is a `conflict`.
    fn acquire(ws: &Path) -> Result<Self, DepsError> {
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
fn is_deps_file(path: &str) -> bool {
    DEPS_FILES.contains(&file_name(path))
}

/// Whether `path` lies under one of [`SKIP_DIRS`].
fn in_skipped_dir(path: &str) -> bool {
    path.rsplit_once('/')
        .is_some_and(|(dirs, _)| dirs.split('/').any(|d| SKIP_DIRS.contains(&d)))
}

/// A [`DepsErrorCode::Workspace`] error about `path`.
fn workspace_error(path: &Path, e: &io::Error) -> DepsError {
    DepsError::new(
        DepsErrorCode::Workspace,
        format!("dependency workspace `{}`: {e}", path.display()),
    )
}

/// A store failure; a lost ref race is a retryable `conflict`.
fn store_error(e: &StoreError) -> DepsError {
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
fn project_files(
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
fn materialize(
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
fn baseline_texts(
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
fn prepare_pip(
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
fn diff_workspace(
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
struct UpdatePlan<'a> {
    branch: &'a str,
    head: &'a Commit,
    head_snap: &'a Snapshot,
    workspace: &'a Path,
    changed: &'a [String],
    deleted: &'a [String],
    agent_id: &'a str,
    message: String,
    timestamp_ms: Option<u64>,
    caller: &'a sace_model::policy::CallerPolicyScope,
    repo_root: Option<&'a Path>,
}

/// Re-import `plan.changed` through `adapter`, tombstone what vanished, and land ONE commit on
/// `plan.branch` with the same provenance stamping and `sym_ver` bump as a regular commit (open
/// transactions on the branch see a write conflict). The ref moves by CAS from `plan.head`, so
/// a branch that moved meanwhile is a `conflict` and nothing lands. `None`: the re-import
/// matches the head. Also returns the touched paths no adapter imports and the head never held
/// (untracked, e.g. `package-lock.json`).
fn commit_updates(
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
fn default_message(manager: PackageManager, action: DepsAction, packages: &[String]) -> String {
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

/// Phase 1 of `install_packages` (store reads only, no lock needed): validate, resolve `branch`
/// (default `main`) and the manager, claim the branch's persistent workspace, materialize its
/// manifests and record what it held before the run.
#[derive(Debug)]
pub struct PreparedInstall {
    request: InstallPackagesRequest,
    branch: String,
    head: Commit,
    head_snap: Snapshot,
    manager: PackageManager,
    program: String,
    args: Vec<String>,
    workspace: PathBuf,
    run_dir: PathBuf,
    baseline: BTreeMap<String, String>,
    _guard: WorkspaceGuard,
}

/// Phase 2 output: a successful run and the manifests / lockfiles it touched, ready to commit.
#[derive(Debug)]
pub struct RanInstall {
    prepared: PreparedInstall,
    output: DepsRunOutput,
    changed: Vec<String>,
    deleted: Vec<String>,
}

/// Phase 1 (see [`PreparedInstall`]).
pub fn prepare_install(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    request: &InstallPackagesRequest,
    ctx: &DepsContext<'_>,
) -> Result<PreparedInstall, DepsError> {
    validate_request(request)?;
    let normalized_dir = request
        .dir
        .as_deref()
        .map(workspace::validate_workspace_dir)
        .transpose()?;
    let branch = request.branch.as_deref().unwrap_or("main");
    let head_id = store.get_ref(branch).map_err(|e| {
        DepsError::new(
            DepsErrorCode::BranchNotFound,
            format!("SACE ref `{branch}` not found: {e}"),
        )
    })?;
    let head = store.get_commit(&head_id).map_err(|e| store_error(&e))?;
    let head_snap = store
        .get_snapshot(&head.snapshot_id)
        .map_err(|e| store_error(&e))?;
    let projected = project_files(&head_snap, adapter)?;
    let manager = if let Some(manager) = request.manager {
        manager
    } else {
        workspace::detect_package_manager_with_manifests(
            &projected,
            normalized_dir.as_deref(),
            ctx.uv_available,
        )?
    };
    let pnpm_workspace_root =
        normalized_dir.is_none() && projected.contains_key("pnpm-workspace.yaml");
    let mut normalized_request = request.clone();
    normalized_request.dir.clone_from(&normalized_dir);
    let (program, args) =
        build_manager_command_for_request(manager, &normalized_request, pnpm_workspace_root)?;
    let workspace = workspace_dir(ctx.work_dir, branch);
    fs::create_dir_all(&workspace).map_err(|e| workspace_error(&workspace, &e))?;
    let guard = WorkspaceGuard::acquire(&workspace)?;
    materialize(&workspace, &projected, adapter)?;
    let run_dir = match &normalized_dir {
        Some(sub) => {
            let candidate = workspace.join(sub);
            if !candidate.is_dir() {
                return Err(DepsError::new(
                    DepsErrorCode::NoManifest,
                    format!("workspace `dir` `{sub}` does not exist in branch `{branch}`"),
                ));
            }
            candidate
        }
        None => workspace.clone(),
    };
    let baseline = baseline_texts(&workspace, &projected)?;
    if manager == PackageManager::Pip {
        prepare_pip(&workspace, &normalized_request, &projected)?;
    }
    Ok(PreparedInstall {
        request: normalized_request,
        branch: branch.to_string(),
        head,
        head_snap,
        manager,
        program,
        args,
        workspace,
        run_dir,
        baseline,
        _guard: guard,
    })
}

impl PreparedInstall {
    /// The resolved package manager.
    pub fn manager(&self) -> PackageManager {
        self.manager
    }

    /// The target branch.
    pub fn branch(&self) -> &str {
        &self.branch
    }

    /// Exact argv that runs (program first).
    pub fn command(&self) -> Vec<String> {
        let mut command = vec![self.program.clone()];
        command.extend(self.args.iter().cloned());
        command
    }

    /// Phase 2 (no store access, so no lock may be held): run the package manager with
    /// `ctx.timeout` and diff the workspace. A failed or timed-out run is an error and never
    /// commits.
    pub fn run(self, ctx: &DepsContext<'_>) -> Result<RanInstall, DepsError> {
        let output = ctx
            .runner
            .run(&DepsInvocation {
                manager: self.manager,
                action: self.request.action,
                program: &self.program,
                args: &self.args,
                workspace: &self.run_dir,
                timeout: ctx.timeout,
            })
            .map_err(|e| DepsError::new(DepsErrorCode::CommandFailed, e))?;
        if output.timed_out {
            return Err(DepsError::new(
                DepsErrorCode::TimedOut,
                format!(
                    "`{}` exceeded {}s and was killed; stderr tail: {}",
                    self.command().join(" "),
                    ctx.timeout.as_secs(),
                    tail_str(&output.stderr, ERROR_TAIL_BYTES)
                ),
            ));
        }
        if !output.success {
            return Err(DepsError::new(
                DepsErrorCode::CommandFailed,
                format!(
                    "`{}` failed (exit code {}); stderr tail: {}",
                    self.command().join(" "),
                    output
                        .exit_code
                        .map_or_else(|| "none".to_string(), |c| c.to_string()),
                    tail_str(&output.stderr, ERROR_TAIL_BYTES)
                ),
            ));
        }
        let (changed, deleted) = diff_workspace(&self.workspace, &self.baseline, self.manager)?;
        Ok(RanInstall {
            prepared: self,
            output,
            changed,
            deleted,
        })
    }
}

impl RanInstall {
    fn policy_checked_delta(
        store: &dyn ObjectStore,
        plan: &UpdatePlan<'_>,
        writes: BTreeMap<SymbolId, SymbolVersion>,
        containers: BTreeMap<ContainerId, Container>,
        removed: BTreeSet<ContainerId>,
    ) -> Result<sace_engine::TxHandle, DepsError> {
        let head_snap = plan.head_snap;
        let policy =
            McpServer::load_repo_policy_at_snapshot(store, &head_snap.snapshot_id, plan.repo_root)
                .map_err(sace_engine::CommitError::PolicyUnavailable)
                .map_err(DepsError::from_policy_error)?;
        let delta = sace_engine::TxHandle {
            tx_id: 0,
            agent_id: plan.agent_id.to_owned(),
            target_ref: plan.branch.to_owned(),
            base_commit: plan.head.commit_id.clone(),
            base_snapshot_id: head_snap.snapshot_id.clone(),
            writes,
            order_touched: BTreeSet::new(),
            contract_overrides: BTreeMap::new(),
            container_writes: containers,
            deleted_containers: removed,
            container_bases: BTreeMap::new(),
            unresolved_ratchet: sace_engine::graph_audit::UnresolvedRatchet::Off,
        };
        let derived = BTreeMap::new();
        sace_engine::CommitEngine::check_commit_policy_with_derived(
            store,
            &delta,
            &head_snap.snapshot_id,
            &derived,
            &policy,
            plan.caller,
            crate::runner_impact::is_test,
        )
        .map_err(DepsError::from_policy_error)?;
        Ok(delta)
    }

    /// Phase 3, the only store write (run it on the repo's writer connection): re-import every
    /// manifest / lockfile the run added, rewrote or removed and commit them onto the branch as
    /// ONE commit. When the branch moved during the run without touching any of those files the
    /// commit lands on the new head; otherwise it is a `conflict` and nothing lands. A run that
    /// changed nothing (typically `sync`) returns `commit_id: None`. Changed lockfiles the
    /// repo's adapters never import are reported as `untracked_files` and stay in the
    /// workspace.
    pub fn commit(
        self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        ctx: &DepsContext<'_>,
    ) -> Result<InstallPackagesResult, DepsError> {
        self.commit_scoped(
            store,
            adapter,
            ctx,
            &sace_model::policy::CallerPolicyScope::unrestricted_admin(),
            None,
        )
    }

    /// Commit the actual imported writes under the verified caller's policy and the current head.
    pub fn commit_scoped(
        self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        ctx: &DepsContext<'_>,
        caller: &sace_model::policy::CallerPolicyScope,
        repo_root: Option<&Path>,
    ) -> Result<InstallPackagesResult, DepsError> {
        let Self {
            prepared,
            output,
            changed,
            deleted,
        } = self;
        let (commit, untracked) = if changed.is_empty() && deleted.is_empty() {
            (None, BTreeSet::new())
        } else {
            let touched: Vec<&String> = changed.iter().chain(&deleted).collect();
            let moved = moved_head(&*store, &prepared, &touched)?;
            let (head, head_snap) = moved
                .as_ref()
                .map_or((&prepared.head, &prepared.head_snap), |(c, s)| (c, s));
            let request = &prepared.request;
            let message = request
                .message
                .clone()
                .filter(|m| !m.trim().is_empty())
                .unwrap_or_else(|| {
                    default_message(prepared.manager, request.action, &request.packages)
                });
            commit_updates(
                store,
                adapter,
                &UpdatePlan {
                    branch: &prepared.branch,
                    head,
                    head_snap,
                    workspace: &prepared.workspace,
                    changed: &changed,
                    deleted: &deleted,
                    agent_id: ctx.agent_id,
                    message,
                    timestamp_ms: ctx.timestamp_ms,
                    caller,
                    repo_root,
                },
            )?
        };
        let mut updated_files: Vec<String> = if commit.is_some() {
            changed
                .iter()
                .chain(&deleted)
                .filter(|p| !untracked.contains(*p))
                .cloned()
                .collect()
        } else {
            Vec::new()
        };
        updated_files.sort();
        let command = prepared.command();
        Ok(InstallPackagesResult {
            manager: prepared.manager,
            action: prepared.request.action,
            packages: prepared.request.packages.clone(),
            branch: prepared.branch.clone(),
            commit_id: commit.map(|c| c.commit_id),
            updated_files,
            untracked_files: untracked.into_iter().collect(),
            command,
            stdout_tail: output.stdout,
            stderr_tail: output.stderr,
        })
    }
}

/// The branch head to commit onto when it moved since [`prepare_install`] (`None`: it did
/// not). A move that changed any of the `touched` manifests is a `conflict`.
fn moved_head(
    store: &dyn ObjectStore,
    prepared: &PreparedInstall,
    touched: &[&String],
) -> Result<Option<(Commit, Snapshot)>, DepsError> {
    let head_id = store
        .get_ref(&prepared.branch)
        .map_err(|e| store_error(&e))?;
    if head_id == prepared.head.commit_id {
        return Ok(None);
    }
    let head = store.get_commit(&head_id).map_err(|e| store_error(&e))?;
    let head_snap = store
        .get_snapshot(&head.snapshot_id)
        .map_err(|e| store_error(&e))?;
    if let Some(path) = touched
        .iter()
        .find(|path| !same_at_path(&prepared.head_snap, &head_snap, path))
    {
        return Err(DepsError::new(
            DepsErrorCode::Conflict,
            format!(
                "conflict: `{path}` changed on `{}` while install_packages ran; retry",
                prepared.branch
            ),
        ));
    }
    Ok(Some((head, head_snap)))
}

/// Whether `a` and `b` hold the same container and member records at `path`.
fn same_at_path(a: &Snapshot, b: &Snapshot, path: &str) -> bool {
    let left = a.containers.values().find(|c| c.path_meta == path);
    let right = b.containers.values().find(|c| c.path_meta == path);
    left == right
        && left.is_none_or(|c| {
            c.members
                .iter()
                .all(|sid| a.symbols.get(sid) == b.symbols.get(sid))
        })
}

/// `install_packages` in one call: [`prepare_install`], [`PreparedInstall::run`] and
/// [`RanInstall::commit`] on the same store. Hosts that serialize writers should run the
/// phases separately and hold their writer lock only for the commit.
pub fn run_install_packages(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    request: &InstallPackagesRequest,
    ctx: &DepsContext<'_>,
) -> Result<InstallPackagesResult, DepsError> {
    prepare_install(&*store, adapter, request, ctx)?
        .run(ctx)?
        .commit(store, adapter, ctx)
}

/// Decode MCP `install_packages` arguments (a JSON object; `null` = all defaults) and validate
/// them.
pub fn parse_install_packages_params(params: &Value) -> Result<InstallPackagesRequest, DepsError> {
    let request = if params.is_null() {
        InstallPackagesRequest::default()
    } else if !params.is_object() {
        return Err(DepsError::new(
            DepsErrorCode::InvalidRequest,
            "install_packages arguments must be a JSON object",
        ));
    } else {
        serde_json::from_value::<InstallPackagesRequest>(params.clone()).map_err(|e| {
            DepsError::new(
                DepsErrorCode::InvalidRequest,
                format!("invalid install_packages arguments: {e}"),
            )
        })?
    };
    validate_request(&request)?;
    Ok(request)
}

/// The `install_packages` MCP tool for `McpServer::handle`: parse `params`, run, serialize the
/// [`InstallPackagesResult`]. Errors are the [`DepsError`] display text.
pub fn install_packages_tool(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    params: &Value,
    ctx: &DepsContext<'_>,
) -> Result<Value, String> {
    let request = parse_install_packages_params(params).map_err(|e| e.to_string())?;
    let result = run_install_packages(store, adapter, &request, ctx).map_err(|e| e.to_string())?;
    serde_json::to_value(result).map_err(|e| format!("cannot encode install_packages result: {e}"))
}

/// `tools/list` entry of `install_packages`, ready for `McpServer::tool_schemas`.
pub fn install_packages_tool_schema() -> Value {
    json!({
        "name": "install_packages",
        "description": "Add / remove / sync deps with the branch's package manager in a warm per-branch workspace, then commit changed manifests + lockfiles as ONE commit (commit_id null if none). Argv only, validated specs, 180 s timeout",
        "inputSchema": {
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": { "type": "string", "enum": ["add", "remove", "sync"] },
                "packages": { "type": "array", "items": { "type": "string" }, "description": "add / remove specs, e.g. pkg@^1.2, serde@1.0, fastapi>=0.110" },
                "dev": { "type": "boolean" },
                "manager": { "type": "string", "enum": ["npm", "pnpm", "yarn", "bun", "cargo", "uv", "poetry", "pdm", "hatch", "pip"] },
                "branch": { "type": "string", "description": "Default main" },
                "message": { "type": "string" },
                "package": { "type": "string", "description": "Workspace package target (--filter / -w / -p / --package)" },
                "dir": { "type": "string", "description": "Repo-relative subdirectory holding the target manifest (e.g. frontend, packages/web)" }
            }
        }
    })
}

impl McpServer {
    /// The `install_packages` tool: the server's repo root keys the dependency work dir
    /// ([`default_work_dir`]), the session's author signs the commit and the injected clock
    /// stamps it.
    pub(crate) fn deps_tool(
        &self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        session_id: &str,
        params: &Value,
    ) -> Result<Value, DepsError> {
        let runner = ProcessRunner::from_env();
        let work_dir = default_work_dir(self.repo_root());
        let agent_id = self.author_for(session_id);
        let ctx = DepsContext {
            agent_id: &agent_id,
            work_dir: &work_dir,
            timeout: DEFAULT_DEPS_TIMEOUT,
            timestamp_ms: Some(self.clock.0.now_ms()),
            uv_available: program_on_path("uv"),
            runner: &runner,
        };
        let request = parse_install_packages_params(params)?;
        let result = prepare_install(store, adapter, &request, &ctx)?
            .run(&ctx)?
            .commit_scoped(
                store,
                adapter,
                &ctx,
                self.commit_engine.caller_policy_scope(),
                self.repo_root(),
            )?;
        serde_json::to_value(result).map_err(|error| {
            DepsError::new(
                DepsErrorCode::Store,
                format!("cannot encode install_packages result: {error}"),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_runner::ScratchDir;
    use sace_adapter_config::ConfigAdapter;
    use sace_adapter_text::TextAdapter;
    use sace_engine::RouterAdapter;
    use sace_store_sqlite::SqliteStore;
    use std::fmt::Write as _;

    /// `(manager, action, packages, dev, expected argv)`.
    type CommandCase<'a> = (
        PackageManager,
        DepsAction,
        &'a [&'a str],
        bool,
        Vec<&'a str>,
    );

    const SEED_MANIFEST: &str =
        "{\n  \"name\": \"demo\",\n  \"version\": \"1.0.0\",\n  \"dependencies\": {}\n}\n";

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(ToString::to_string).collect()
    }

    fn argv(
        manager: PackageManager,
        action: DepsAction,
        packages: &[&str],
        dev: bool,
    ) -> Vec<String> {
        let (program, rest) =
            build_manager_command(manager, action, &strings(packages), dev).unwrap();
        let mut full = vec![program];
        full.extend(rest);
        full
    }

    fn router() -> RouterAdapter {
        RouterAdapter::new()
            .with("config", Box::new(ConfigAdapter::new()))
            .with_fallback("text", Box::new(TextAdapter::new()))
    }

    /// `main` = one commit importing `package.json` (no lockfile yet) and a README.
    fn seeded_store(adapter: &RouterAdapter) -> SqliteStore {
        let src = ScratchDir::create().unwrap();
        fs::write(src.path().join("package.json"), SEED_MANIFEST).unwrap();
        fs::write(src.path().join("README.md"), "# demo\n").unwrap();
        let snap = adapter.import_repo(&src.path().to_string_lossy()).unwrap();
        let mut store = SqliteStore::open_in_memory(8).unwrap();
        let commit = Commit::new(
            Vec::new(),
            snap.snapshot_id.clone(),
            "seed",
            1,
            BTreeSet::new(),
        );
        commit_snapshot_onto(&mut store, "main", None, snap, commit).unwrap();
        store
    }

    fn file_at(store: &SqliteStore, adapter: &RouterAdapter, path: &str) -> Option<String> {
        let commit = store.get_commit(&store.get_ref("main").unwrap()).unwrap();
        let snap = store.get_snapshot(&commit.snapshot_id).unwrap();
        let ctr = snap.containers.values().find(|c| c.path_meta == path)?;
        let projected = MemberIndex::new(&snap)
            .project(adapter, &ctr.container_id)
            .unwrap();
        projected.files.get(path).map(|text| strip_banner(text))
    }

    fn ctx<'a>(work: &'a Path, runner: &'a dyn DepsRunner) -> DepsContext<'a> {
        DepsContext {
            agent_id: "deps-agent",
            work_dir: work,
            timeout: Duration::from_secs(5),
            timestamp_ms: Some(1_700_000_000_000),
            uv_available: false,
            runner,
        }
    }

    fn request(action: DepsAction, packages: &[&str]) -> InstallPackagesRequest {
        InstallPackagesRequest {
            action,
            packages: strings(packages),
            ..InstallPackagesRequest::default()
        }
    }

    /// Lockfile name and text `manager` (npm or pnpm) writes for `deps`.
    fn lockfile(
        manager: PackageManager,
        deps: &serde_json::Map<String, Value>,
    ) -> (&'static str, String) {
        if manager == PackageManager::Pnpm {
            let mut yaml =
                String::from("lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n");
            for (name, version) in deps {
                let version = version.as_str().unwrap();
                writeln!(yaml, "      '{name}': '{version}'").unwrap();
            }
            ("pnpm-lock.yaml", yaml)
        } else {
            let lock = json!({
                "name": "demo",
                "lockfileVersion": 3,
                "packages": { "": { "dependencies": deps } }
            });
            let text = format!("{}\n", serde_json::to_string_pretty(&lock).unwrap());
            ("package-lock.json", text)
        }
    }

    /// Offline npm / pnpm: rewrites `package.json` and the manager's lockfile like `npm install`
    /// / `pnpm add` would, and fills `node_modules/` (the cache that must persist).
    #[derive(Debug, Default)]
    struct FakeJs {
        calls: Mutex<Vec<Vec<String>>>,
        fail: bool,
    }

    impl FakeJs {
        fn calls(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }

    impl DepsRunner for FakeJs {
        fn run(&self, inv: &DepsInvocation<'_>) -> Result<DepsRunOutput, String> {
            let mut call = vec![inv.program.to_string()];
            call.extend(inv.args.iter().cloned());
            self.calls.lock().unwrap().push(call);
            if self.fail {
                return Ok(DepsRunOutput {
                    exit_code: Some(1),
                    stderr: "npm ERR! 404 Not Found - left-pad".to_string(),
                    ..DepsRunOutput::default()
                });
            }
            fs::create_dir_all(inv.workspace.join("node_modules/.cache")).unwrap();
            fs::write(inv.workspace.join("node_modules/package.json"), "{}").unwrap();
            if inv.action == DepsAction::Sync {
                return Ok(DepsRunOutput {
                    success: true,
                    exit_code: Some(0),
                    stdout: "up to date".to_string(),
                    ..DepsRunOutput::default()
                });
            }
            let manifest_path = inv.workspace.join("package.json");
            let mut manifest: Value =
                serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
            let specs: Vec<&String> = inv
                .args
                .iter()
                .filter(|a| !a.starts_with('-'))
                .skip(1)
                .collect();
            let deps = manifest["dependencies"].as_object_mut().unwrap();
            for spec in &specs {
                let (name, version) = spec
                    .rsplit_once('@')
                    .filter(|(name, _)| !name.is_empty())
                    .unwrap_or((spec.as_str(), "*"));
                if inv.action == DepsAction::Add {
                    deps.insert(name.to_string(), json!(version));
                } else {
                    deps.remove(name);
                }
            }
            let (lock_name, lock_text) = lockfile(inv.manager, deps);
            fs::write(inv.workspace.join(lock_name), lock_text).unwrap();
            let pretty = format!("{}\n", serde_json::to_string_pretty(&manifest).unwrap());
            fs::write(&manifest_path, pretty).unwrap();
            Ok(DepsRunOutput {
                success: true,
                exit_code: Some(0),
                stdout: format!("changed {} packages", specs.len()),
                ..DepsRunOutput::default()
            })
        }
    }

    #[test]
    fn detection_prefers_root_lockfiles_then_manifests() {
        let cases: [(&[&str], bool, PackageManager); 13] = [
            (
                &["pnpm-lock.yaml", "yarn.lock", "package.json"],
                false,
                PackageManager::Pnpm,
            ),
            (&["yarn.lock", "package.json"], false, PackageManager::Yarn),
            (&["bun.lockb", "package.json"], false, PackageManager::Bun),
            (&["bun.lock"], false, PackageManager::Bun),
            (
                &["package-lock.json", "package.json"],
                false,
                PackageManager::Npm,
            ),
            (&["package.json", "Cargo.toml"], false, PackageManager::Npm),
            (
                &["web/pnpm-lock.yaml", "package.json"],
                false,
                PackageManager::Npm,
            ),
            (
                &["Cargo.toml", "Cargo.lock", "crates/a/Cargo.toml"],
                false,
                PackageManager::Cargo,
            ),
            (&["uv.lock", "pyproject.toml"], false, PackageManager::Uv),
            (&["pyproject.toml"], true, PackageManager::Uv),
            (&["pyproject.toml"], false, PackageManager::Pip),
            (&["requirements.txt"], true, PackageManager::Pip),
            (
                &["requirements.txt", "README.md"],
                false,
                PackageManager::Pip,
            ),
        ];
        for (paths, uv, expected) in cases {
            let got = detect_package_manager(paths.iter().copied(), uv).unwrap();
            assert_eq!(got, expected, "{paths:?} uv={uv}");
        }
        assert_eq!(
            detect_package_manager(["web/package.json", "README.md"], true).unwrap(),
            PackageManager::Npm
        );
        for paths in [
            &[][..],
            &["README.md"][..],
            &["web/package.json", "api/pyproject.toml"][..],
        ] {
            let err = detect_package_manager(paths.iter().copied(), true).unwrap_err();
            assert_eq!(err.code, DepsErrorCode::NoManifest, "{paths:?}");
            assert!(err.to_string().contains("explicitly"));
        }
    }

    #[test]
    fn package_specs_accept_every_ecosystem_and_reject_injection() {
        let longest = "a".repeat(MAX_PACKAGE_SPEC_LEN);
        for spec in [
            "left-pad",
            "a",
            "react@18.3.1",
            "@types/node",
            "@scope/pkg@^1.2.3",
            "lodash@~4.17",
            "pkg@*",
            "serde@1.0",
            "tokio@1",
            "fastapi>=0.110",
            "django>=4,<5",
            "uvicorn[standard]",
            "requests==2.32.3",
            "numpy!=1.26.0",
            "Flask_Cors~=4.0",
            longest.as_str(),
        ] {
            assert_eq!(validate_package_spec(spec), Ok(()), "{spec}");
        }
        let too_long = "a".repeat(MAX_PACKAGE_SPEC_LEN + 1);
        for spec in [
            "",
            "-D",
            "--registry=https://evil.example",
            "-rf",
            "foo; rm -rf /",
            "foo&&id",
            "foo|sh",
            "foo`id`",
            "$(id)",
            "foo$HOME",
            "foo bar",
            "foo\nbar",
            "foo\tbar",
            "foo\0",
            "foo\u{1b}[2J",
            "a\\b",
            "'quoted'",
            "\"quoted\"",
            "../../etc/passwd",
            "pkg/../x",
            "./local",
            "/abs/path",
            "file:../x",
            "git+https://github.com/x/y",
            "https://evil.example/x.tgz",
            "npm:alias@1",
            "user/repo",
            "@scope/a/b",
            "@/x",
            "@scope",
            "pkg#main",
            "foo(1)",
            "<1.0",
            ">1.0",
            "pkg>out;x",
            too_long.as_str(),
        ] {
            let err = validate_package_spec(spec).unwrap_err();
            assert_eq!(err.code, DepsErrorCode::InvalidPackage, "{spec:?}");
        }
    }

    #[test]
    fn requests_need_packages_except_sync_and_a_plain_branch() {
        assert_eq!(validate_request(&request(DepsAction::Sync, &[])), Ok(()));
        assert_eq!(
            validate_request(&request(DepsAction::Add, &["left-pad"])),
            Ok(())
        );
        for bad in [
            request(DepsAction::Add, &[]),
            request(DepsAction::Remove, &[]),
            request(DepsAction::Sync, &["left-pad"]),
            InstallPackagesRequest {
                branch: Some("-x".to_string()),
                ..request(DepsAction::Sync, &[])
            },
            InstallPackagesRequest {
                branch: Some("feat/a b".to_string()),
                ..request(DepsAction::Sync, &[])
            },
            InstallPackagesRequest {
                message: Some("m".repeat(MAX_MESSAGE_LEN + 1)),
                ..request(DepsAction::Sync, &[])
            },
        ] {
            assert_eq!(
                validate_request(&bad).unwrap_err().code,
                DepsErrorCode::InvalidRequest,
                "{bad:?}"
            );
        }
        let many: Vec<String> = (0..=MAX_PACKAGES).map(|i| format!("pkg{i}")).collect();
        let too_many = InstallPackagesRequest {
            packages: many,
            ..request(DepsAction::Add, &[])
        };
        assert_eq!(
            validate_request(&too_many).unwrap_err().code,
            DepsErrorCode::InvalidRequest
        );
    }

    #[test]
    fn commands_are_argv_vectors_for_all_seven_managers() {
        use DepsAction::{Add, Remove, Sync};
        use PackageManager::{Bun, Cargo, Npm, Pip, Pnpm, Uv, Yarn};
        let npm_flags = ["--no-audit", "--no-fund", "--ignore-scripts"];
        let cases: Vec<CommandCase<'_>> = vec![
            (
                Npm,
                Add,
                &["left-pad@^1.3.0"],
                false,
                [&["npm", "install"][..], &npm_flags, &["left-pad@^1.3.0"]].concat(),
            ),
            (
                Npm,
                Add,
                &["vitest"],
                true,
                [
                    &["npm", "install"][..],
                    &npm_flags,
                    &["--save-dev", "vitest"],
                ]
                .concat(),
            ),
            (
                Npm,
                Remove,
                &["left-pad"],
                true,
                [&["npm", "uninstall"][..], &npm_flags, &["left-pad"]].concat(),
            ),
            (
                Npm,
                Sync,
                &[],
                false,
                [&["npm", "install"][..], &npm_flags].concat(),
            ),
            (
                Pnpm,
                Add,
                &["@scope/pkg@^1.2.3"],
                true,
                vec![
                    "pnpm",
                    "add",
                    "--ignore-scripts",
                    "--save-dev",
                    "@scope/pkg@^1.2.3",
                ],
            ),
            (
                Pnpm,
                Remove,
                &["@scope/pkg"],
                false,
                vec!["pnpm", "remove", "@scope/pkg"],
            ),
            (
                Pnpm,
                Sync,
                &[],
                false,
                vec!["pnpm", "install", "--ignore-scripts"],
            ),
            (
                Yarn,
                Add,
                &["react@18"],
                true,
                vec!["yarn", "add", "--dev", "react@18"],
            ),
            (
                Yarn,
                Remove,
                &["react"],
                true,
                vec!["yarn", "remove", "react"],
            ),
            (Yarn, Sync, &[], false, vec!["yarn", "install"]),
            (Bun, Add, &["zod"], false, vec!["bun", "add", "zod"]),
            (Bun, Remove, &["zod"], false, vec!["bun", "remove", "zod"]),
            (Bun, Sync, &[], true, vec!["bun", "install"]),
            (
                Cargo,
                Add,
                &["serde@1.0", "tokio@1"],
                false,
                vec!["cargo", "add", "serde@1.0", "tokio@1"],
            ),
            (
                Cargo,
                Add,
                &["proptest"],
                true,
                vec!["cargo", "add", "--dev", "proptest"],
            ),
            (
                Cargo,
                Remove,
                &["proptest"],
                true,
                vec!["cargo", "remove", "--dev", "proptest"],
            ),
            (Cargo, Sync, &[], false, vec!["cargo", "fetch"]),
            (
                Uv,
                Add,
                &["fastapi>=0.110", "uvicorn[standard]"],
                false,
                vec!["uv", "add", "fastapi>=0.110", "uvicorn[standard]"],
            ),
            (
                Uv,
                Remove,
                &["pytest"],
                true,
                vec!["uv", "remove", "--dev", "pytest"],
            ),
            (Uv, Sync, &[], false, vec!["uv", "sync"]),
        ];
        for (manager, action, packages, dev, expected) in cases {
            assert_eq!(
                argv(manager, action, packages, dev),
                strings(&expected),
                "{manager} {action:?}"
            );
        }
        let resolved_python =
            sace_host::resolve_python(None).map(|path| path.to_string_lossy().into_owned());
        let expected_pip_program = resolved_python
            .clone()
            .unwrap_or_else(|| Pip.program().to_string());
        let mut pip = vec![expected_pip_program.as_str()];
        if resolved_python.is_none() && expected_pip_program == "py" {
            pip.push("-3");
        }
        pip.extend([
            "-m",
            "pip",
            "install",
            "--dry-run",
            "--disable-pip-version-check",
            "--quiet",
            "-r",
            "requirements.txt",
        ]);
        assert_eq!(argv(Pip, Add, &["fastapi>=0.110"], false), strings(&pip));
        assert_eq!(argv(Pip, Remove, &["fastapi"], false), strings(&pip));
        assert_eq!(argv(Pip, Sync, &[], false), strings(&pip));
        let dev_pip = build_manager_command(Pip, Add, &strings(&["pytest"]), true).unwrap_err();
        assert_eq!(dev_pip.code, DepsErrorCode::InvalidRequest);
        for manager in PackageManager::ALL {
            let hostile = build_manager_command(
                manager,
                Add,
                &strings(&["--registry=https://evil.example"]),
                false,
            );
            assert_eq!(
                hostile.unwrap_err().code,
                DepsErrorCode::InvalidPackage,
                "{manager}"
            );
            let (program, args) = build_manager_command(manager, Sync, &[], false).unwrap();
            let expected_program = if manager == Pip {
                expected_pip_program.as_str()
            } else {
                manager.program()
            };
            assert_eq!(program, expected_program);
            assert!(
                !args.iter().any(|a| a == "-c" || a == "sh"),
                "{manager}: {args:?}"
            );
        }
    }

    #[test]
    fn requirements_are_edited_natively_for_pip() {
        assert_eq!(
            requirement_name("Foo_Bar.baz>=1").as_deref(),
            Some("foo-bar-baz")
        );
        assert_eq!(requirement_name("# comment"), None);
        assert_eq!(requirement_name("-r base.txt"), None);
        let text = "# deps\nfastapi==0.100\nUvicorn[standard]>=0.20\n-r base.txt\n";
        assert_eq!(
            edit_requirements(
                text,
                DepsAction::Add,
                &strings(&["FastAPI>=0.110", "httpx"])
            ),
            "# deps\nFastAPI>=0.110\nUvicorn[standard]>=0.20\n-r base.txt\nhttpx\n"
        );
        assert_eq!(
            edit_requirements(text, DepsAction::Remove, &strings(&["uvicorn"])),
            "# deps\nfastapi==0.100\n-r base.txt\n"
        );
        assert_eq!(
            edit_requirements("", DepsAction::Add, &strings(&["httpx"])),
            "httpx\n"
        );
        assert_eq!(edit_requirements(text, DepsAction::Sync, &[]), text);
    }

    #[test]
    fn windows_lookup_finds_package_manager_shims() {
        let bin = Path::new("tools");
        let resolve = |program: &str, names: &[&str]| {
            sace_host::find_program(
                program,
                None,
                Some(bin.as_os_str()),
                Some(".EXE;.BAT;.CMD"),
                true,
                |candidate| names.iter().any(|name| candidate == bin.join(name)),
            )
        };
        for (program, file) in [
            ("npm", "npm.cmd"),
            ("pnpm", "pnpm.cmd"),
            ("yarn", "yarn.bat"),
            ("uv", "uv.exe"),
        ] {
            assert_eq!(resolve(program, &[file]), Some(bin.join(file)));
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_pip_uses_python_or_the_launcher_on_the_host_path() {
        const MARKER: &str = "SACE_TEST_WINDOWS_PIP_CHILD";
        if let Some(bin) = std::env::var_os(MARKER) {
            assert!(program_on_path("npm"));
            let argv = ProcessRunner::default().argv("npm", &[]);
            assert_eq!(Path::new(&argv[0]), Path::new(&bin).join("npm.cmd"));
            assert_eq!(PackageManager::Pip.program(), "py");
            fs::write(Path::new(&bin).join("python.exe"), "").unwrap();
            assert_eq!(PackageManager::Pip.program(), "python");
            return;
        }

        let bin = ScratchDir::create().unwrap();
        fs::write(bin.path().join("npm.cmd"), "").unwrap();
        fs::write(bin.path().join("py.exe"), "").unwrap();
        let child = sace_host::command(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "deps::tests::windows_pip_uses_python_or_the_launcher_on_the_host_path",
            ])
            .env(MARKER, bin.path())
            .env("PATH", bin.path())
            .env("PATHEXT", ".EXE;.CMD")
            .output()
            .unwrap();
        let report = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && report.contains("1 passed"),
            "{report}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn process_runner_spawns_argv_bounds_time_and_honors_the_override() {
        let ws = ScratchDir::create().unwrap();
        let run = |runner: &ProcessRunner, program: &str, args: &[&str], timeout: Duration| {
            let args = strings(args);
            runner.run(&DepsInvocation {
                manager: PackageManager::Npm,
                action: DepsAction::Sync,
                program,
                args: &args,
                workspace: ws.path(),
                timeout,
            })
        };
        let plain = ProcessRunner::default();
        let echoed = run(&plain, "echo", &["hi; id"], Duration::from_secs(10)).unwrap();
        assert!(echoed.success && !echoed.timed_out);
        assert_eq!(echoed.exit_code, Some(0));
        assert_eq!(echoed.stdout, "hi; id\n", "argv is never shell-interpreted");
        let failed = run(&plain, "false", &[], Duration::from_secs(10)).unwrap();
        assert!(!failed.success);
        assert_eq!(failed.exit_code, Some(1));
        let slow = run(&plain, "sleep", &["5"], Duration::from_millis(100)).unwrap();
        assert!(slow.timed_out && !slow.success);
        let tree = run(
            &plain,
            "sh",
            &[
                "-c",
                "(sleep 1; echo survived > orphan-marker) & echo started; wait",
            ],
            Duration::from_millis(500),
        )
        .unwrap();
        assert!(tree.timed_out && !tree.success);
        assert_eq!(tree.stdout, "started\n");
        thread::sleep(Duration::from_millis(600));
        assert!(!ws.path().join("orphan-marker").exists());
        assert!(run(&plain, "sace-no-such-program", &[], Duration::from_secs(1)).is_err());
        let overridden = ProcessRunner::with_override(strings(&["echo", "via-override"]));
        assert_eq!(
            overridden.argv("npm", &strings(&["install"])),
            strings(&["echo", "via-override", "npm", "install"])
        );
        let out = run(
            &overridden,
            "npm",
            &["install", "left-pad"],
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(out.stdout, "via-override npm install left-pad\n");
    }

    #[test]
    fn add_remove_sync_commit_manifests_and_keep_the_dependency_cache() {
        let adapter = router();
        let mut store = seeded_store(&adapter);
        let work = ScratchDir::create().unwrap();
        let runner = FakeJs::default();
        let seed = store.get_ref("main").unwrap();

        let add = request(DepsAction::Add, &["left-pad@^1.3.0", "@types/node@20"]);
        let added =
            run_install_packages(&mut store, &adapter, &add, &ctx(work.path(), &runner)).unwrap();
        assert_eq!(
            added.manager,
            PackageManager::Npm,
            "detected from package.json"
        );
        assert_eq!(added.branch, "main");
        assert_eq!(added.updated_files, strings(&["package.json"]));
        assert_eq!(added.untracked_files, strings(&["package-lock.json"]));
        assert_eq!(
            added.command,
            strings(&[
                "npm",
                "install",
                "--no-audit",
                "--no-fund",
                "--ignore-scripts",
                "left-pad@^1.3.0",
                "@types/node@20"
            ])
        );
        assert_eq!(added.stdout_tail, "changed 2 packages");
        let added_id = added.commit_id.clone().unwrap();
        assert_eq!(store.get_ref("main").unwrap(), added_id);
        let commit = store.get_commit(&added_id).unwrap();
        assert_eq!(commit.parents, vec![seed]);
        assert_eq!(commit.agent_id, "deps-agent");
        assert_eq!(commit.timestamp_ms, Some(1_700_000_000_000));
        assert_eq!(
            commit.message.as_deref(),
            Some("deps: add left-pad@^1.3.0 @types/node@20 (npm)")
        );
        let manifest = file_at(&store, &adapter, "package.json").unwrap();
        assert!(manifest.contains("\"left-pad\": \"^1.3.0\""), "{manifest}");
        assert_eq!(
            file_at(&store, &adapter, "package-lock.json"),
            None,
            "the config adapter never imports package-lock.json"
        );
        assert_eq!(
            file_at(&store, &adapter, "node_modules/package.json"),
            None,
            "caches are never imported"
        );
        let ws = workspace_dir(work.path(), "main");
        assert!(ws.join("node_modules/.cache").is_dir());

        let remove = InstallPackagesRequest {
            message: Some("chore: drop left-pad".to_string()),
            ..request(DepsAction::Remove, &["left-pad"])
        };
        let removed =
            run_install_packages(&mut store, &adapter, &remove, &ctx(work.path(), &runner))
                .unwrap();
        assert_eq!(removed.updated_files, strings(&["package.json"]));
        assert_eq!(removed.untracked_files, strings(&["package-lock.json"]));
        let removed_id = removed.commit_id.clone().unwrap();
        let commit = store.get_commit(&removed_id).unwrap();
        assert_eq!(commit.parents, vec![added_id]);
        assert_eq!(commit.message.as_deref(), Some("chore: drop left-pad"));
        let manifest = file_at(&store, &adapter, "package.json").unwrap();
        assert!(
            !manifest.contains("left-pad") && manifest.contains("@types/node"),
            "{manifest}"
        );
        let lock = fs::read_to_string(ws.join("package-lock.json")).unwrap();
        assert!(
            lock.contains("@types/node") && !lock.contains("left-pad"),
            "the workspace keeps the lockfile between runs: {lock}"
        );
        assert!(
            ws.join("node_modules/.cache").is_dir(),
            "the dependency cache persists across runs"
        );

        let synced = run_install_packages(
            &mut store,
            &adapter,
            &request(DepsAction::Sync, &[]),
            &ctx(work.path(), &runner),
        )
        .unwrap();
        assert_eq!(synced.commit_id, None);
        assert!(synced.updated_files.is_empty() && synced.untracked_files.is_empty());
        assert_eq!(store.get_ref("main").unwrap(), removed_id);
        assert_eq!(runner.calls(), 3);
    }

    #[test]
    fn pnpm_lockfile_is_committed_with_the_manifest() {
        let adapter = router();
        let mut store = seeded_store(&adapter);
        let work = ScratchDir::create().unwrap();
        let runner = FakeJs::default();
        let add = InstallPackagesRequest {
            manager: Some(PackageManager::Pnpm),
            dev: true,
            ..request(DepsAction::Add, &["@scope/pkg@^1.2.3"])
        };
        let added =
            run_install_packages(&mut store, &adapter, &add, &ctx(work.path(), &runner)).unwrap();
        assert_eq!(
            added.command,
            strings(&[
                "pnpm",
                "add",
                "--ignore-scripts",
                "--save-dev",
                "@scope/pkg@^1.2.3"
            ])
        );
        assert_eq!(
            added.updated_files,
            strings(&["package.json", "pnpm-lock.yaml"])
        );
        assert!(added.untracked_files.is_empty());
        let commit = store.get_commit(&added.commit_id.unwrap()).unwrap();
        assert_eq!(
            commit.message.as_deref(),
            Some("deps: add @scope/pkg@^1.2.3 (pnpm)")
        );
        let lock = file_at(&store, &adapter, "pnpm-lock.yaml").unwrap();
        assert!(lock.contains("'@scope/pkg': '^1.2.3'"), "{lock}");
        let manifest = file_at(&store, &adapter, "package.json").unwrap();
        assert!(manifest.contains("@scope/pkg"), "{manifest}");
    }

    /// Land `files` on `main` as one commit by another agent (re-imported paths replace the
    /// head's container and members). Returns the new head.
    fn advance_main(
        store: &mut SqliteStore,
        adapter: &RouterAdapter,
        files: &[(&str, &str)],
    ) -> String {
        let src = ScratchDir::create().unwrap();
        for (path, text) in files {
            let dst = src.path().join(path);
            fs::create_dir_all(dst.parent().unwrap()).unwrap();
            fs::write(dst, text).unwrap();
        }
        let rels: Vec<String> = files.iter().map(|(path, _)| (*path).to_string()).collect();
        let partial = adapter
            .import_files(&src.path().to_string_lossy(), &rels)
            .unwrap();
        let head = store.get_commit(&store.get_ref("main").unwrap()).unwrap();
        let snap = store.get_snapshot(&head.snapshot_id).unwrap();
        let mut symbols = snap.symbols.clone();
        let mut containers = snap.containers.clone();
        for ctr in partial.containers.values() {
            if let Some(old) = snap
                .containers
                .values()
                .find(|c| c.path_meta == ctr.path_meta)
            {
                for sid in &old.members {
                    symbols.remove(sid);
                }
                containers.remove(&old.container_id);
            }
        }
        symbols.extend(partial.symbols);
        containers.extend(partial.containers);
        let next = Snapshot::from_maps(symbols, containers);
        let commit = Commit::new(
            vec![head.commit_id.clone()],
            next.snapshot_id.clone(),
            "other-agent",
            head.seq + 1,
            BTreeSet::new(),
        );
        commit_snapshot_onto(store, "main", Some((&head, &snap)), next, commit)
            .unwrap()
            .commit_id
    }

    #[test]
    fn a_branch_that_moved_during_the_run_is_rebased_onto_unless_a_manifest_changed() {
        let adapter = router();
        let mut store = seeded_store(&adapter);
        let work = ScratchDir::create().unwrap();
        let runner = FakeJs::default();
        let cx = ctx(work.path(), &runner);

        let add = request(DepsAction::Add, &["left-pad@^1.3.0"]);
        let prepared = prepare_install(&store, &adapter, &add, &cx).unwrap();
        assert_eq!(prepared.manager(), PackageManager::Npm);
        assert_eq!(prepared.branch(), "main");
        let ran = prepared.run(&cx).unwrap();
        let moved = advance_main(
            &mut store,
            &adapter,
            &[("config/app.json", "{\"debug\": true}\n")],
        );
        let result = ran.commit(&mut store, &adapter, &cx).unwrap();
        let commit = store.get_commit(&result.commit_id.unwrap()).unwrap();
        assert_eq!(commit.parents, vec![moved], "rebased onto the moved head");
        assert!(
            file_at(&store, &adapter, "package.json")
                .unwrap()
                .contains("left-pad")
        );
        assert!(
            file_at(&store, &adapter, "config/app.json").is_some(),
            "the concurrent commit is kept"
        );

        let zod = request(DepsAction::Add, &["zod@3"]);
        let ran = prepare_install(&store, &adapter, &zod, &cx)
            .unwrap()
            .run(&cx)
            .unwrap();
        let head = advance_main(&mut store, &adapter, &[("package.json", SEED_MANIFEST)]);
        let err = ran.commit(&mut store, &adapter, &cx).unwrap_err();
        assert_eq!(err.code, DepsErrorCode::Conflict);
        assert!(err.to_string().contains("conflict"), "{err}");
        assert_eq!(store.get_ref("main").unwrap(), head, "nothing landed");
    }

    #[test]
    fn failed_hostile_or_stale_runs_commit_nothing() {
        let adapter = router();
        let mut store = seeded_store(&adapter);
        let work = ScratchDir::create().unwrap();
        let head = store.get_ref("main").unwrap();
        let add = request(DepsAction::Add, &["left-pad"]);

        let failing = FakeJs {
            fail: true,
            ..FakeJs::default()
        };
        let err = run_install_packages(&mut store, &adapter, &add, &ctx(work.path(), &failing))
            .unwrap_err();
        assert_eq!(err.code, DepsErrorCode::CommandFailed);
        assert!(
            err.message.contains("exit code 1") && err.message.contains("npm ERR! 404"),
            "{err}"
        );
        assert_eq!(store.get_ref("main").unwrap(), head);

        let runner = FakeJs::default();
        let hostile = request(DepsAction::Add, &["--registry=https://evil.example"]);
        let err = run_install_packages(&mut store, &adapter, &hostile, &ctx(work.path(), &runner))
            .unwrap_err();
        assert_eq!(err.code, DepsErrorCode::InvalidPackage);
        let missing = InstallPackagesRequest {
            branch: Some("no-such-branch".to_string()),
            ..request(DepsAction::Sync, &[])
        };
        let err = run_install_packages(&mut store, &adapter, &missing, &ctx(work.path(), &runner))
            .unwrap_err();
        assert_eq!(err.code, DepsErrorCode::BranchNotFound);
        assert!(err.to_string().contains("not found"), "{err}");
        assert_eq!(runner.calls(), 0, "rejected before running anything");

        // Lockfiles left behind by an earlier run: an importable one nobody projected is
        // dropped, one the adapters never import stays as the manager's resolution state.
        let ws = workspace_dir(work.path(), "main");
        fs::write(ws.join("pnpm-lock.yaml"), "stale: true\n").unwrap();
        fs::write(ws.join("package-lock.json"), "{\"stale\": true}\n").unwrap();
        let synced = install_packages_tool(
            &mut store,
            &adapter,
            &json!({ "action": "sync" }),
            &ctx(work.path(), &runner),
        )
        .unwrap();
        assert_eq!(synced["commit_id"], Value::Null);
        assert_eq!(synced["updated_files"], json!([]));
        assert_eq!(synced["untracked_files"], json!([]));
        assert_eq!(synced["manager"], "npm");
        assert!(!ws.join("pnpm-lock.yaml").exists());
        assert!(ws.join("package-lock.json").exists());
        assert_eq!(store.get_ref("main").unwrap(), head);

        let busy = WorkspaceGuard::acquire(&ws).unwrap();
        let err = run_install_packages(
            &mut store,
            &adapter,
            &request(DepsAction::Sync, &[]),
            &ctx(work.path(), &runner),
        )
        .unwrap_err();
        assert_eq!(err.code, DepsErrorCode::Conflict);
        drop(busy);
    }

    #[test]
    fn tool_schema_and_params_round_trip() {
        let schema = install_packages_tool_schema();
        assert_eq!(schema["name"], "install_packages");
        let managers = schema["inputSchema"]["properties"]["manager"]["enum"]
            .as_array()
            .unwrap();
        assert_eq!(managers.len(), PackageManager::ALL.len());
        for manager in PackageManager::ALL {
            assert!(managers.contains(&json!(manager.as_str())));
            assert_eq!(
                serde_json::to_value(manager).unwrap(),
                json!(manager.as_str())
            );
        }
        let parsed = parse_install_packages_params(&json!({
            "action": "add",
            "packages": ["serde@1.0"],
            "dev": true,
            "manager": "cargo",
            "branch": "feat/x",
            "message": "deps: serde"
        }))
        .unwrap();
        assert_eq!(parsed.action, DepsAction::Add);
        assert_eq!(parsed.manager, Some(PackageManager::Cargo));
        assert_eq!(parsed.branch.as_deref(), Some("feat/x"));
        assert!(parsed.dev);
        let back = serde_json::to_value(&parsed).unwrap();
        assert_eq!(parse_install_packages_params(&back).unwrap(), parsed);
        assert_eq!(
            parse_install_packages_params(&Value::Null).unwrap().action,
            DepsAction::Sync
        );
        for bad in [
            json!({ "action": "add" }),
            json!({ "action": "sync", "shell": "sh -c id" }),
            json!({ "action": "upgrade" }),
            json!({ "action": "sync", "manager": "gem" }),
            json!([]),
            json!("sync"),
        ] {
            assert_eq!(
                parse_install_packages_params(&bad).unwrap_err().code,
                DepsErrorCode::InvalidRequest,
                "{bad}"
            );
        }
    }

    #[test]
    fn workspaces_are_per_branch_and_outside_names_are_sanitized() {
        let base = Path::new("/work");
        let main = workspace_dir(base, "main");
        assert!(main.starts_with("/work/deps-workspace"));
        assert_ne!(workspace_dir(base, "feat/x"), workspace_dir(base, "feat-x"));
        let name = slug("../../etc");
        assert!(!name.contains('/') && !name.contains(".."), "{name}");
        assert_eq!(tail_str("héllo", 4), "llo");
        assert_eq!(tail_text(b"abcdef", 3), "def");
    }
}

mod workspace;

/// `(program, args)` for `manager` executing `request`, including workspace targeting flags
/// (`-w`, `--filter`, `-p`, `--package`, `workspace`) (#222 H3 + H7).
pub fn build_manager_command_for_request(
    manager: PackageManager,
    request: &InstallPackagesRequest,
    pnpm_workspace_root: bool,
) -> Result<(String, Vec<String>), DepsError> {
    validate_request(request)?;
    let action = request.action;
    let mut words: Vec<&str> = match (manager, action) {
        (PackageManager::Npm, DepsAction::Add | DepsAction::Sync) => {
            vec!["install", "--no-audit", "--no-fund", "--ignore-scripts"]
        }
        (PackageManager::Npm, DepsAction::Remove) => {
            vec!["uninstall", "--no-audit", "--no-fund", "--ignore-scripts"]
        }
        (PackageManager::Pnpm, DepsAction::Add) => vec!["add", "--ignore-scripts"],
        (PackageManager::Pnpm, DepsAction::Sync) => vec!["install", "--ignore-scripts"],
        (
            PackageManager::Yarn
            | PackageManager::Bun
            | PackageManager::Cargo
            | PackageManager::Uv
            | PackageManager::Pdm,
            DepsAction::Add,
        ) => vec!["add"],
        (PackageManager::Poetry, DepsAction::Add) => vec!["add", "--no-interaction"],
        (
            PackageManager::Pnpm
            | PackageManager::Yarn
            | PackageManager::Bun
            | PackageManager::Cargo
            | PackageManager::Uv
            | PackageManager::Pdm,
            DepsAction::Remove,
        ) => vec!["remove"],
        (PackageManager::Poetry, DepsAction::Remove) => vec!["remove", "--no-interaction"],
        (PackageManager::Yarn | PackageManager::Bun | PackageManager::Pdm, DepsAction::Sync) => {
            vec!["install"]
        }
        (PackageManager::Poetry, DepsAction::Sync) => vec!["install", "--no-interaction"],
        (PackageManager::Hatch, DepsAction::Sync) => vec!["env", "create"],
        (PackageManager::Hatch, DepsAction::Add | DepsAction::Remove) => {
            return Err(DepsError::new(
                DepsErrorCode::InvalidRequest,
                "hatch manages dependencies in `pyproject.toml`; use `action = \"sync\"`",
            ));
        }
        (PackageManager::Cargo, DepsAction::Sync) => vec!["fetch"],
        (PackageManager::Uv, DepsAction::Sync) => vec!["sync"],
        (PackageManager::Pip, _) => vec![
            "-m",
            "pip",
            "install",
            "--dry-run",
            "--disable-pip-version-check",
            "--quiet",
            "-r",
            "requirements.txt",
        ],
    };
    if request.dev
        && let Some(flag) = dev_flag(manager, action)?
    {
        words.push(flag);
    }
    let mut arguments: Vec<String> = words.into_iter().map(str::to_string).collect();
    if manager != PackageManager::Pip {
        arguments.extend(request.packages.iter().cloned());
    }
    workspace::apply_workspace_targeting(
        manager,
        action,
        request.package.as_deref(),
        pnpm_workspace_root,
        &mut arguments,
    )?;
    if manager == PackageManager::Pip
        && let Some(python) = sace_host::resolve_python(None)
    {
        return Ok((python.to_string_lossy().into_owned(), arguments));
    }
    let program = manager.program();
    if manager == PackageManager::Pip && program == "py" {
        arguments.insert(0, "-3".to_string());
    }
    Ok((program.to_string(), arguments))
}

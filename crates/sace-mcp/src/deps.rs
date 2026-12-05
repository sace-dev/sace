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

mod install;
mod materialize;
mod runner;
#[cfg(test)]
mod tests;
mod workspace;

pub use install::{
    DepsContext, PreparedInstall, RanInstall, prepare_install, run_install_packages,
};
pub use materialize::{default_work_dir, workspace_dir};
pub use runner::{DepsInvocation, DepsRunOutput, DepsRunner, ProcessRunner};

use crate::McpServer;
use sace_engine::{LanguageAdapter, ObjectStore};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fmt;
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

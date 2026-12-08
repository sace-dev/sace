//! Formally proven content-addressed test result cache (`models/test_cache.qnt`,
//! `proofs/SACE/TestCache.lean`).
//!
//! Enforces every soundness theorem from `SACE.TestCache`:
//! 1. **Exact execution context (`ExecContext`):** hashes `(suite_name, cmd, argv, batch,
//!    cwd, normalized_env_fp, toolchain_version_digest)`. Missing toolchain version fails closed.
//! 2. **Exact `effective_closure` (`ClosureDigest` in `closure.rs`):** always includes
//!    `GLOBAL_ROOTS`, computes transitive Cargo crate closure or SACE dependency-graph closure,
//!    and fails closed to `FullSnapshot` on unknown crates/deps, `EdgeKind::Unresolved`, or
//!    unscoped/shell/batch commands. A Vitest closure also follows every module specifier
//!    (`modules.rs`), which is what lets it ignore member calls on unknown receivers.
//! 3. **Cacheability gates (`failed_dirty_or_nocache_never_cached_or_hit`):**
//!    `no_cache`, `suite.cacheable == false`, dirty/non-Git checkout, or failed/timed-out runs
//!    bypass lookup and/or store.

mod cargo_closure;
mod closure;
mod modules;
mod sparse;
mod vitest;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod vitest_tests;

pub use closure::{ClosureDigest, ClosureOutcome};
pub(crate) use modules::{ModuleScans, is_unindexed_module, join_repo_path};
pub(crate) use sparse::{
    container_ids_at, is_fully_loaded, is_unloaded, load_closure_slice, load_paths, vitest_slice,
};
pub(crate) use vitest::{is_js_ts_command, with_js_bin_path};

use super::exec::secret_env_to_scrub;
use super::{TestRunReport, TestRunSpec, child_path_var, wall_clock_now};
use sace_engine::{CachedTestResult, ObjectStore};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

const CACHE_KEY_SCHEMA_VERSION: u32 = 2;

/// Short bounded TTL for cached toolchain probes so proxy binaries (e.g. `rustup`) pick up
/// out-of-band toolchain updates without re-spawning on every rapid test call.
const TOOLCHAIN_PROBE_TTL: Duration = Duration::from_secs(30);

/// Canonical root files hashed from `repo_root` on disk ONLY when absent from the snapshot.
pub(super) const DISK_ROOT_CANDIDATES: &[&str] = &[
    "sace.toml",
    sace_host::SOURCE_ENCODINGS_PATH,
    ".sace/config.toml",
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain",
    "rust-toolchain.toml",
    ".cargo/config.toml",
    ".cargo/config",
    "package.json",
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "pyproject.toml",
    "poetry.lock",
    "uv.lock",
    "go.mod",
    "go.sum",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContainerDigest {
    pub(super) container_id: String,
    pub(super) path_meta: String,
    pub(super) container_hash: String,
    pub(super) symbols: Vec<(String, String)>,
}

type ProbeCacheEntry = (Instant, Option<String>);

/// Server-instance-scoped cache of probed toolchain version strings.
#[derive(Debug, Default, Clone)]
pub struct ToolchainVersionCache {
    entries: Arc<Mutex<BTreeMap<String, ProbeCacheEntry>>>,
}

impl ToolchainVersionCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Probe and cache the version digest of the toolchain(s) invoked by `spec` (and `batch`).
    /// Returns `None` (fail closed -> uncacheable) if any invoked command is not a known
    /// version-probable toolchain or its version probe fails.
    // @sace-calls probe_program
    // @sace-calls probe_cached
    // @sace-calls effective_rustup_toolchain
    // @sace-calls rust_toolchain_file_digest
    // @sace-calls resolve_bin
    // @sace-calls resolve_in_path
    // @sace-calls resolve_python
    // @sace-calls run_version_probe
    // @sace-calls program_basename
    pub fn probe_for_spec(
        &self,
        spec: &TestRunSpec,
        batch: Option<&[(String, Vec<String>)]>,
        repo_root: Option<&Path>,
    ) -> Option<String> {
        let effective_path = child_path_var(spec);
        let rustup_toolchain = Self::effective_rustup_toolchain(spec);
        let toolchain_files = Self::rust_toolchain_file_digest(repo_root);
        let mut digests = Vec::new();
        if let Some(commands) = batch {
            for (program, _) in commands {
                digests.push(self.probe_program(
                    program,
                    effective_path.as_deref(),
                    repo_root,
                    rustup_toolchain.as_deref(),
                    &toolchain_files,
                )?);
            }
        } else {
            digests.push(self.probe_program(
                &spec.command,
                effective_path.as_deref(),
                repo_root,
                rustup_toolchain.as_deref(),
                &toolchain_files,
            )?);
        }
        Some(sace_model::content_hash(&digests))
    }

    fn probe_program(
        &self,
        program: &str,
        effective_path: Option<&OsStr>,
        repo_root: Option<&Path>,
        rustup_toolchain: Option<&str>,
        toolchain_files: &str,
    ) -> Option<String> {
        let name = Self::program_basename(program);
        let mut parts: Vec<String> = Vec::new();
        let probe = |bin: &Path, args: &[&str]| {
            self.probe_cached(bin, args, repo_root, rustup_toolchain, toolchain_files)
        };
        if matches!(name.as_str(), "cargo" | "rustc" | "rustup") || name.starts_with("cargo-") {
            let cargo_bin = Self::resolve_bin(program, "cargo", effective_path)?;
            let rustc_bin = Self::resolve_in_path("rustc", effective_path)?;
            parts.push(probe(&cargo_bin, &["-V"])?);
            parts.push(probe(&rustc_bin, &["-V"])?);
        } else if matches!(
            name.as_str(),
            "node"
                | "npm"
                | "npx"
                | "pnpm"
                | "yarn"
                | "vitest"
                | "jest"
                | "tsx"
                | "tsc"
                | "tsgo"
                | "mocha"
        ) {
            let node_bin = if name == "node" {
                Self::resolve_bin(program, "node", effective_path)?
            } else {
                Self::resolve_in_path("node", effective_path)?
            };
            parts.push(probe(&node_bin, &["-v"])?);
            if matches!(name.as_str(), "npm" | "pnpm" | "yarn") {
                let pm_bin = Self::resolve_bin(program, &name, effective_path)?;
                parts.push(probe(&pm_bin, &["--version"])?);
            }
        } else if matches!(name.as_str(), "bun" | "deno") {
            let bin = Self::resolve_bin(program, &name, effective_path)?;
            parts.push(probe(&bin, &["--version"])?);
        } else if name == "python"
            || name == "python3"
            || name.starts_with("python3.")
            || matches!(name.as_str(), "pytest" | "uv" | "poetry" | "tox")
        {
            if matches!(name.as_str(), "pytest" | "uv" | "poetry" | "tox") {
                let tool_bin = Self::resolve_bin(program, &name, effective_path)?;
                parts.push(probe(&tool_bin, &["--version"])?);
                let py_bin = Self::resolve_python(effective_path)?;
                parts.push(probe(&py_bin, &["--version"])?);
            } else {
                let py_bin = Self::resolve_in_path(program, effective_path)
                    .or_else(|| Self::resolve_python(effective_path))?;
                parts.push(probe(&py_bin, &["--version"])?);
            }
        } else if name == "go" {
            let go_bin = Self::resolve_bin(program, "go", effective_path)?;
            parts.push(probe(&go_bin, &["version"])?);
        } else if name == "swift" {
            let swift_bin = Self::resolve_bin(program, "swift", effective_path)?;
            parts.push(probe(&swift_bin, &["--version"])?);
        } else if matches!(name.as_str(), "lake" | "lean") {
            let lean_bin = Self::resolve_in_path("lean", effective_path)?;
            parts.push(probe(&lean_bin, &["--version"])?);
        } else if name == "quint" {
            let quint_bin = Self::resolve_bin(program, "quint", effective_path)?;
            parts.push(probe(&quint_bin, &["--version"])?);
        } else {
            return None;
        }
        Some(sace_model::content_hash(&parts))
    }

    fn probe_cached(
        &self,
        bin: &Path,
        args: &[&str],
        repo_root: Option<&Path>,
        rustup_toolchain: Option<&str>,
        toolchain_files: &str,
    ) -> Option<String> {
        let meta = std::fs::metadata(bin).ok()?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        let root_str = repo_root.map_or_else(String::new, |p| p.display().to_string());
        let cache_key = format!(
            "{}|{}|{}|{}|{}|{}|{}",
            bin.display(),
            meta.len(),
            mtime,
            args.join(" "),
            root_str,
            toolchain_files,
            rustup_toolchain.unwrap_or(""),
        );
        let now = wall_clock_now();
        {
            let guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((probed_at, cached)) = guard.get(&cache_key)
                && now.saturating_duration_since(*probed_at) < TOOLCHAIN_PROBE_TTL
            {
                return cached.clone();
            }
        }
        let probed = Self::run_version_probe(bin, args, repo_root, rustup_toolchain);
        let mut guard = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        guard.insert(cache_key, (wall_clock_now(), probed.clone()));
        probed
    }

    fn effective_rustup_toolchain(spec: &TestRunSpec) -> Option<String> {
        spec.env
            .iter()
            .rev()
            .find(|(k, _)| k == "RUSTUP_TOOLCHAIN")
            .map(|(_, v)| v.clone())
            .or_else(|| std::env::var("RUSTUP_TOOLCHAIN").ok())
    }

    fn rust_toolchain_file_digest(repo_root: Option<&Path>) -> String {
        let Some(root) = repo_root else {
            return String::new();
        };
        let mut files: Vec<(&str, String)> = Vec::new();
        for rel in ["rust-toolchain", "rust-toolchain.toml"] {
            let path = root.join(rel);
            if path.is_file()
                && let Ok(bytes) = std::fs::read(&path)
            {
                files.push((rel, sace_model::sha256_hex(&bytes)));
            }
        }
        if files.is_empty() {
            String::new()
        } else {
            sace_model::content_hash(&files)
        }
    }

    fn resolve_in_path(name: &str, effective_path: Option<&OsStr>) -> Option<PathBuf> {
        sace_host::find_program(
            name,
            None,
            effective_path,
            std::env::var("PATHEXT").ok().as_deref(),
            cfg!(windows),
            Path::is_file,
        )
    }

    fn resolve_bin(
        program: &str,
        fallback_name: &str,
        effective_path: Option<&OsStr>,
    ) -> Option<PathBuf> {
        Self::resolve_in_path(program, effective_path)
            .or_else(|| Self::resolve_in_path(fallback_name, effective_path))
    }

    fn resolve_python(effective_path: Option<&OsStr>) -> Option<PathBuf> {
        let candidates = ["python3", "python"];
        if let Some(path) = effective_path {
            for name in candidates {
                if let Some(found) = Self::resolve_in_path(name, Some(path)) {
                    return Some(found);
                }
            }
        }
        sace_host::resolve_python(None)
    }

    fn run_version_probe(
        bin: &Path,
        args: &[&str],
        repo_root: Option<&Path>,
        rustup_toolchain: Option<&str>,
    ) -> Option<String> {
        let mut cmd = sace_host::command(bin);
        cmd.args(args);
        if let Some(root) = repo_root
            && root.is_dir()
        {
            cmd.current_dir(root);
        }
        if let Some(tc) = rustup_toolchain {
            cmd.env("RUSTUP_TOOLCHAIN", tc);
        }
        let output = cmd.output().ok()?;
        if !output.status.success() {
            return None;
        }
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        match (stdout.is_empty(), stderr.is_empty()) {
            (false, true) => Some(stdout),
            (true, false) => Some(stderr),
            (false, false) => Some(format!("{stdout}\n{stderr}")),
            (true, true) => None,
        }
    }

    pub(super) fn program_basename(program: &str) -> String {
        let file = program.rsplit(['/', '\\']).next().unwrap_or(program);
        let lower = file.to_ascii_lowercase();
        lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
    }
}

/// Canonical execution context hashed into every test cache key (`SACE.TestCache.ExecContext`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ExecContext {
    pub suite_name: Option<String>,
    pub command: String,
    pub args: Vec<String>,
    pub batch: Option<Vec<(String, Vec<String>)>>,
    pub fail_fast: Option<bool>,
    pub cwd: Option<String>,
    pub env_fp: String,
    pub toolchain_version_digest: String,
}

#[derive(Serialize)]
struct CacheKeyPayload<'a> {
    schema_version: u32,
    ctx: &'a ExecContext,
    closure: &'a ClosureDigest,
}

impl ExecContext {
    /// Build an [`ExecContext`] for `(suite_name, spec, batch, toolchain_version_digest)` from
    /// the current process environment overlaid with `spec.env`.
    #[must_use]
    #[allow(
        clippy::type_complexity,
        reason = "batch slice plus fail_fast flag matches prepared compound command representation"
    )]
    pub fn from_spec(
        suite_name: Option<String>,
        spec: &TestRunSpec,
        batch: Option<(&[(String, Vec<String>)], bool)>,
        toolchain_version_digest: String,
    ) -> Self {
        let host_env = std::env::vars_os().map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        });
        Self {
            suite_name,
            command: spec.command.clone(),
            args: spec.args.clone(),
            batch: batch.map(|(cmds, _)| cmds.to_vec()),
            fail_fast: batch.map(|(_, ff)| ff),
            cwd: spec.cwd.clone(),
            env_fp: Self::env_fingerprint(host_env, spec),
            toolchain_version_digest,
        }
    }

    /// Compute the deterministic SHA-256 content-addressed cache key from `self` and `closure`.
    #[must_use]
    pub fn cache_key(&self, closure: &ClosureDigest) -> String {
        sace_model::content_hash(&CacheKeyPayload {
            schema_version: CACHE_KEY_SCHEMA_VERSION,
            ctx: self,
            closure,
        })
    }

    /// Normalized fingerprint of the effective child environment (host env minus scrubbed/ephemeral
    /// keys, overlaid with explicit `spec.env`).
    // @sace-calls keep_inherited_sace_knob
    // @sace-calls is_slot_path_env_key
    // @sace-calls is_ephemeral_env_key
    #[must_use]
    pub fn env_fingerprint<I>(host_env: I, spec: &TestRunSpec) -> String
    where
        I: IntoIterator<Item = (String, String)>,
    {
        let host_vec: Vec<(String, String)> = host_env.into_iter().collect();
        let scrubbed: BTreeSet<String> =
            secret_env_to_scrub(host_vec.iter().map(|(k, _)| k.clone()), spec)
                .into_iter()
                .collect();
        let mut effective: BTreeMap<String, String> = BTreeMap::new();
        for (key, value) in host_vec {
            if Self::keep_inherited_sace_knob(&key) {
                effective.insert(key, value);
                continue;
            }
            if scrubbed.contains(&key) || Self::is_ephemeral_env_key(&key) {
                continue;
            }
            effective.insert(key, value);
        }
        for (key, value) in &spec.env {
            if Self::is_slot_path_env_key(key) {
                continue;
            }
            effective.insert(key.clone(), value.clone());
        }
        sace_model::content_hash(&effective)
    }

    /// Resolve the current Git `HEAD` commit SHA for `root`, or `None` if unavailable.
    #[must_use]
    pub fn git_head(root: &Path) -> Option<String> {
        let output = sace_host::command("git")
            .arg("-C")
            .arg(root)
            .args(["rev-parse", "--verify", "HEAD"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let head = String::from_utf8_lossy(&output.stdout).trim().to_string();
        (!head.is_empty()).then_some(head)
    }

    /// Verify that `repo_root` (when present) is inside a clean Git work tree with a valid `HEAD`.
    ///
    /// Returns:
    /// - `Some(None)` when `repo_root` is `None` (no on-disk backing checkout),
    /// - `Some(Some(head_sha))` when `repo_root` is inside a clean Git work tree (including Git
    ///   subdirectories and worktrees) with a valid `HEAD`,
    /// - `None` (fail closed) when `repo_root` is not inside a Git work tree, has uncommitted or
    ///   untracked changes, or lacks a valid `HEAD`.
    // @sace-calls verified_checkout_head_with_reason
    #[must_use]
    pub fn verified_checkout_head(repo_root: Option<&Path>) -> Option<Option<String>> {
        Self::verified_checkout_head_with_reason(repo_root).ok()
    }

    /// Verify that `repo_root` (when present) is inside a clean Git work tree with a valid `HEAD`,
    /// ignoring SACE's own generated hook and agent instruction files (`sace up`).
    // @sace-calls is_ignored_sace_hook_path
    // @sace-calls parse_git_porcelain_z_dirty_sample
    // @sace-calls git_head
    pub fn verified_checkout_head_with_reason(
        repo_root: Option<&Path>,
    ) -> Result<Option<String>, String> {
        let Some(root) = repo_root else {
            return Ok(None);
        };
        let inside = sace_host::command("git")
            .arg("-C")
            .arg(root)
            .args(["rev-parse", "--is-inside-work-tree"])
            .output()
            .map_err(|_| "dirty_working_tree:not_a_git_repo".to_string())?;
        if !inside.status.success() || String::from_utf8_lossy(&inside.stdout).trim() != "true" {
            return Err("dirty_working_tree:not_a_git_repo".to_string());
        }
        let status = sace_host::command("git")
            .arg("-C")
            .arg(root)
            .args(["status", "--porcelain", "-z", "--untracked-files=all"])
            .output()
            .map_err(|_| "dirty_working_tree:git_status_failed".to_string())?;
        if !status.status.success() {
            return Err("dirty_working_tree:git_status_failed".to_string());
        }
        if let Some(sample) = Self::parse_git_porcelain_z_dirty_sample(&status.stdout) {
            return Err(format!("dirty_working_tree:{sample}"));
        }
        let Some(head) = Self::git_head(root) else {
            return Err("dirty_working_tree:no_head_commit".to_string());
        };
        Ok(Some(head))
    }

    fn parse_git_porcelain_z_dirty_sample(bytes: &[u8]) -> Option<String> {
        let mut parts = bytes.split(|&b| b == 0).filter(|p| !p.is_empty());
        while let Some(entry) = parts.next() {
            let raw_str = String::from_utf8_lossy(entry);
            let path = raw_str.get(3..).unwrap_or(raw_str.as_ref());
            let status_xy = raw_str.get(..2).unwrap_or("");
            let is_rename_or_copy = status_xy.contains('R') || status_xy.contains('C');
            if !Self::is_ignored_sace_hook_path(path) {
                return Some(path.to_string());
            }
            if is_rename_or_copy && let Some(orig) = parts.next() {
                let orig_str = String::from_utf8_lossy(orig);
                if !Self::is_ignored_sace_hook_path(&orig_str) {
                    return Some(orig_str.into_owned());
                }
            }
        }
        None
    }

    fn is_ignored_sace_hook_path(raw: &str) -> bool {
        let path = raw.trim_start_matches("./");
        path == ".agents"
            || path.starts_with(".agents/")
            || matches!(
                path,
                ".claude/settings.json"
                    | ".claude/settings.local.json"
                    | ".cursor/hooks.json"
                    | ".cursor/rules/sace.mdc"
                    | "AGENTS.md"
                    | "CLAUDE.md"
                    | "GEMINI.md"
                    | ".github/copilot-instructions.md"
            )
    }

    /// Whether the backing checkout is verified clean (`checkout_clean` in `SACE.TestCache`).
    /// Non-Git `repo_root` directories, dirty Git work trees (including subdirectories and
    /// worktrees), and repos without a valid `HEAD` all fail closed (`false`).
    #[must_use]
    pub fn is_checkout_clean(repo_root: Option<&Path>) -> bool {
        Self::verified_checkout_head(repo_root).is_some()
    }

    fn keep_inherited_sace_knob(key: &str) -> bool {
        matches!(
            key,
            "SACE_RS_FAST_LINK"
                | "SACE_RS_CODEGEN_BACKEND"
                | "SACE_RUSTC_WRAPPER"
                | "SACE_CARGO_JOBS"
        )
    }

    fn is_slot_path_env_key(key: &str) -> bool {
        let upper = key.to_ascii_uppercase();
        matches!(
            upper.as_str(),
            "CARGO_TARGET_DIR" | "CARGO_BUILD_TARGET_DIR" | "SACE_CARGO_TARGET_DIR"
        )
    }

    fn is_ephemeral_env_key(key: &str) -> bool {
        let upper = key.to_ascii_uppercase();
        matches!(
            upper.as_str(),
            "PWD"
                | "OLDPWD"
                | "SHLVL"
                | "_"
                | "TMPDIR"
                | "TEMP"
                | "TMP"
                | "CARGO_BIN_NAME"
                | "CARGO_BUILD_BUILD_DIR"
                | "CARGO_BUILD_TARGET_DIR"
                | "CARGO_CRATE_NAME"
                | "CARGO_ENCODED_RUSTFLAGS"
                | "CARGO_MAKEFLAGS"
                | "CARGO_MANIFEST_DIR"
                | "CARGO_MANIFEST_PATH"
                | "CARGO_PRIMARY_PACKAGE"
                | "CARGO_TARGET_DIR"
                | "GOPATH"
                | "GOMODCACHE"
                | "GOCACHE"
                | "CLAUDE_SESSION_ID"
                | "SSH_AUTH_SOCK"
                | "SSH_CLIENT"
                | "SSH_CONNECTION"
                | "SSH_TTY"
        ) || [
            "CARGO_BIN_EXE_",
            "CARGO_CFG_",
            "CARGO_FEATURE_",
            "CARGO_PKG_",
            "SACE_",
            "T3_",
        ]
        .iter()
        .any(|prefix| upper.starts_with(prefix))
    }
}

/// Conversions and store persistence helpers for [`CachedTestResult`].
#[derive(Debug)]
pub struct TestCacheCodec;

impl TestCacheCodec {
    /// Build the honest [`TestRunReport`] returned on a cache hit (`cached: true`).
    #[must_use]
    pub fn report_from_entry(
        entry: &CachedTestResult,
        snapshot_id: String,
        tx_id: Option<u64>,
        lookup_ms: u64,
    ) -> TestRunReport {
        TestRunReport {
            commands: None,
            passed: true,
            exit_code: Some(0),
            timed_out: false,
            duration_ms: lookup_ms,
            snapshot_id,
            tx_id,
            stdout: entry.stdout_tail.clone(),
            stderr: entry.stderr_tail.clone(),
            truncated: false,
            workspace: String::new(),
            workspace_sync: None,
            projection_mode: "cached".to_string(),
            files_projected: 0,
            scaffold_files: 0,
            copied_files: 0,
            copied_bytes: 0,
            cloned_files: 0,
            cloned_bytes: 0,
            hardlinked_files: 0,
            linked_dirs: 0,
            isolated_build_dirs: 0,
            deleted_files: 0,
            materialize_ms: 0,
            projection_note: None,
            impacted_tests: None,
            impact_note: None,
            impact_selection: None,
            cached: true,
            original_duration_ms: Some(entry.duration_ms),
            cache_miss_reason: None,
        }
    }

    /// Persist a passing, non-timed-out [`TestRunReport`] into `store`.
    ///
    /// Stores fresh local passes (`!report.cached`) and backfills L2 remote cache hits
    /// (`report.cached && report.projection_mode == "remote_cached"`), while skipping
    /// Phase A L1 hits.
    pub fn store_report(
        store: &mut dyn ObjectStore,
        cache_key: &str,
        report: &TestRunReport,
        now_ms: u64,
    ) {
        let is_remote_backfill = report.cached && report.projection_mode == "remote_cached";
        if !report.passed
            || report.timed_out
            || (report.cached && !is_remote_backfill)
            || report.exit_code != Some(0)
        {
            return;
        }
        let duration_ms = if is_remote_backfill {
            report.original_duration_ms.unwrap_or(report.duration_ms)
        } else {
            report.duration_ms
        };
        let entry = CachedTestResult {
            exit_code: 0,
            stdout_tail: report.stdout.clone(),
            stderr_tail: report.stderr.clone(),
            duration_ms,
            created_at: now_ms,
            last_used_at: now_ms,
        };
        let _ = store.put_cached_test_result(cache_key, &entry);
    }

    /// Persist a passing, non-timed-out JSON `run_tests` result into `store`.
    ///
    /// Stores fresh local passes (`cached != true`) and backfills L2 remote cache hits
    /// (`cached == true && projection_mode == "remote_cached"`), while skipping Phase A L1 hits.
    pub fn store_json_result(
        store: &mut dyn ObjectStore,
        cache_key: &str,
        result: &serde_json::Value,
        now_ms: u64,
    ) {
        let is_cached = result["cached"] == true;
        let is_remote_backfill =
            is_cached && result["projection_mode"].as_str() == Some("remote_cached");
        if result["passed"] != true
            || result["timed_out"] == true
            || (is_cached && !is_remote_backfill)
            || result["exit_code"].as_i64() != Some(0)
        {
            return;
        }
        let duration_ms = if is_remote_backfill {
            result["original_duration_ms"]
                .as_u64()
                .or_else(|| result["duration_ms"].as_u64())
                .unwrap_or(0)
        } else {
            result["duration_ms"].as_u64().unwrap_or(0)
        };
        let entry = CachedTestResult {
            exit_code: 0,
            stdout_tail: result["stdout"].as_str().unwrap_or_default().to_string(),
            stderr_tail: result["stderr"].as_str().unwrap_or_default().to_string(),
            duration_ms,
            created_at: now_ms,
            last_used_at: now_ms,
        };
        let _ = store.put_cached_test_result(cache_key, &entry);
    }
    /// Build the honest [`TestRunReport`] returned on an L2 remote cache hit (`cached: true`).
    ///
    /// Marks `projection_mode` as `"remote_cached"` so Phase C (`store_report` / `store_json_result`)
    /// backfills L1 `SQLite` with `original_duration_ms` while continuing to skip Phase A L1 hits.
    #[must_use]
    pub fn report_from_remote_entry(
        entry: &CachedTestResult,
        snapshot_id: String,
        tx_id: Option<u64>,
        lookup_ms: u64,
    ) -> TestRunReport {
        let mut report = Self::report_from_entry(entry, snapshot_id, tx_id, lookup_ms);
        report.projection_mode = "remote_cached".to_string();
        report
    }
}

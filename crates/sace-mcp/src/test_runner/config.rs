//! Build-output isolation, operator configuration knobs (`TestRunConfig`), and per-slot Cargo
//! target-directory budget pruning.

use super::{
    DEFAULT_TIMEOUT_MS, MAX_TIMEOUT_MS, MIN_TIMEOUT_MS, TestRunReport, TestRunSpec, exec,
    scratch_base_dir, warm_slot,
};
use std::fs;
use std::path::{Path, PathBuf};

/// Mutable build-output / tool-cache directory names (`cargo`, `tsc`, bundlers, Next / Nuxt,
/// Turborepo, Parcel, coverage reporters, `CPython`, `pytest`, the Nx cache, Gradle's project
/// cache, `SwiftPM` / Xcode build products, test-result reporters). In a mirrored directory,
/// a build-output tree is isolated from `repo_root`. Committed regular inputs below these
/// directories are copied from Git. Delta mode can also seed a small independent copy of an
/// output tree in an unchanged package when that tree has no committed inputs.
pub const BUILD_OUTPUT_DIRS: &[&str] = &[
    "target",
    "dist",
    "build",
    "out",
    ".next",
    ".nuxt",
    ".turbo",
    ".parcel-cache",
    "coverage",
    "__pycache__",
    ".pytest_cache",
    ".nx",
    ".gradle",
    ".build",
    ".lake",
    "DerivedData",
    "test-results",
];

/// Persistent `CARGO_TARGET_DIR` every `run_tests` command builds into (unless its spec names a
/// safe one of its own): never inside `repo_root` (nor the ephemeral workspace, so repeated runs
/// stay incremental).
///
/// - `SACE_CARGO_TARGET_DIR` (opt-in WARM dir, shared verbatim across processes and restarts;
///   Cargo's own build-directory lock serializes concurrent builds into it), then the legacy
///   `SACE_TEST_TARGET_DIR`, each used only when [`warm_cargo_target_dir`] accepts it (absolute,
///   no `..`, outside `repo_root`);
/// - else the per-repo, per-process default [`per_process_target_dir`] under the system temp dir,
///   scoped by PID so concurrent `sace-mcp` processes never overwrite each other's test binaries.
#[must_use]
pub fn isolated_cargo_target_dir(repo_root: Option<&Path>) -> PathBuf {
    warm_cargo_target_dir(
        std::env::var_os("SACE_CARGO_TARGET_DIR").as_deref(),
        repo_root,
    )
    .or_else(|| {
        warm_cargo_target_dir(
            std::env::var_os("SACE_TEST_TARGET_DIR").as_deref(),
            repo_root,
        )
    })
    .unwrap_or_else(|| per_process_target_dir(repo_root, std::process::id()))
}

/// The `CARGO_TARGET_DIR` a run of `spec` builds into: the spec's own (its last non-empty
/// `CARGO_TARGET_DIR` env entry, e.g. a `sace-server` test slot's private dir) when it names one
/// that [`target_dir_outside_repo`] accepts, else [`isolated_cargo_target_dir`] (the warm
/// `SACE_CARGO_TARGET_DIR` when configured). A spec dir inside `repo_root` (or relative, or with
/// `..`) is ignored, so no `run_tests` build ever writes into the real repository.
#[must_use]
pub fn cargo_target_dir(spec: &TestRunSpec, repo_root: Option<&Path>) -> PathBuf {
    spec.env
        .iter()
        .rev()
        .find(|(key, value)| {
            !value.is_empty()
                && (key == "CARGO_TARGET_DIR"
                    || (cfg!(windows) && key.eq_ignore_ascii_case("CARGO_TARGET_DIR")))
        })
        .map(|(_, v)| PathBuf::from(v))
        .filter(|dir| target_dir_outside_repo(dir, repo_root))
        .unwrap_or_else(|| isolated_cargo_target_dir(repo_root))
}

/// Persistent per-repo, per-package, per-process `SwiftPM` scratch directory (the `.build/`
/// replacement, `--scratch-path`) every `run_tests` `swift build` / `swift test` / `swift run`
/// builds into: under the system temp dir, never inside `repo_root` (nor the ephemeral workspace,
/// so repeated runs stay incremental) and scoped like [`isolated_cargo_target_dir`] by repo and
/// PID, plus the `--package-path` it builds (`""`: the workspace root).
#[must_use]
pub fn isolated_swift_scratch_dir(repo_root: Option<&Path>, package_path: &str) -> PathBuf {
    let repo = repo_root.map_or_else(
        || "no-repo-root".to_string(),
        |r| r.to_string_lossy().to_string(),
    );
    let hash = sace_model::sha256_hex(format!("{repo}\0{package_path}").as_bytes());
    std::env::temp_dir().join("sace-test-swift").join(format!(
        "{}-p{}",
        &hash[..16],
        std::process::id()
    ))
}

/// Persistent per-repo directory a `run_tests` child uses for Go variable `key` (one of
/// [`GO_CACHE_VARS`]) when the inherited location lies inside `repo_root`: under the system temp
/// dir, shared across processes (Go's caches are safe for concurrent use), so repeated runs stay
/// incremental and no `go` command ever writes into the real repository.
#[must_use]
pub fn isolated_go_dir(repo_root: Option<&Path>, key: &str) -> PathBuf {
    let repo = repo_root.map_or_else(
        || "no-repo-root".to_string(),
        |r| r.to_string_lossy().to_string(),
    );
    let hash = sace_model::sha256_hex(repo.as_bytes());
    std::env::temp_dir()
        .join("sace-test-go")
        .join(&hash[..16])
        .join(key.to_ascii_lowercase())
}

/// The `PATH` the child resolves its command with: the spec's own, else the server's.
pub(crate) fn child_path_var(spec: &TestRunSpec) -> Option<std::ffi::OsString> {
    exec::spec_env_value(spec, "PATH")
        .map(std::ffi::OsString::from)
        .or_else(|| std::env::var_os("PATH"))
}

/// Whether `program` names an existing file: a path (relative ones against `cwd`), or a bare
/// name found in one of `path_var`'s directories (with Windows `PATHEXT` resolution, #222 L1).
pub(crate) fn program_resolves(
    program: &str,
    cwd: &Path,
    path_var: Option<&std::ffi::OsStr>,
) -> bool {
    let project = program
        .contains(['/', '\\'])
        .then(|| sace_host::ProjectBins::only(cwd));
    sace_host::find_program(
        program,
        project,
        path_var,
        std::env::var("PATHEXT").ok().as_deref(),
        cfg!(windows),
        Path::is_file,
    )
    .is_some()
}

/// Outcome of planning `run_tests(impacted_only: true)`: copied into the
/// [`TestRunReport`] (`impacted_tests`, `impact_note`) by [`ImpactRun::finish`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImpactRun {
    /// Impacted test names the appended filters select (`None`: the full command ran).
    pub tests: Option<Vec<String>>,
    /// Why the run was narrowed, or why it was NOT (fallback, unknown runner, no tests).
    pub note: Option<String>,
}

impl ImpactRun {
    /// Record this plan's outcome on `report`.
    pub fn finish(self, mut report: TestRunReport) -> TestRunReport {
        report.impact_selection = self.note.as_ref().map(|_| {
            if self.tests.is_some() {
                "narrowed"
            } else {
                "full_run"
            }
        });
        report.impacted_tests = self.tests;
        report.impact_note = self.note;
        report
    }
}

/// `RUSTFLAGS` for opt-in fast Rust dev builds in `run_tests`, or `None` (leave the environment
/// untouched) when neither knob is set. OFF by default, so stable toolchains never break.
///
/// Set on the SERVER process (every `run_tests` command, also `sh -c "cargo test"`, inherits
/// the result; `existing` is the server's own `RUSTFLAGS`, kept first):
/// - `SACE_RS_FAST_LINK=lld | mold | wild`: link with that linker (`-C link-arg=-fuse-ld=lld` /
///   `-fuse-ld=mold`, `-C link-arg=--ld-path=wild`). The linker must be installed (`lld` on
///   macOS: `brew install lld`, providing `ld64.lld`). Other values are ignored.
/// - `SACE_RS_CODEGEN_BACKEND=cranelift`: `-Zcodegen-backend=cranelift` (NIGHTLY only: needs
///   `rustup component add rustc-codegen-cranelift-preview --toolchain nightly` and a nightly
///   `cargo +nightly test` command). Other values are ignored.
///
/// A non-empty `RUSTFLAGS` overrides `[build] rustflags` from `.cargo/config.toml` (this repo
/// sets none), and changing it rebuilds the per-process `CARGO_TARGET_DIR` once.
pub fn fast_rust_flags(
    fast_link: Option<&str>,
    codegen_backend: Option<&str>,
    existing: Option<&str>,
) -> Option<String> {
    let mut flags: Vec<&str> = Vec::new();
    match fast_link.map(str::trim) {
        Some("lld") => flags.push("-C link-arg=-fuse-ld=lld"),
        Some("mold") => flags.push("-C link-arg=-fuse-ld=mold"),
        Some("wild") => flags.push("-C link-arg=--ld-path=wild"),
        _ => {}
    }
    if codegen_backend.map(str::trim) == Some("cranelift") {
        flags.push("-Zcodegen-backend=cranelift");
    }
    if flags.is_empty() {
        return None;
    }
    let mut out: Vec<&str> = existing
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .into_iter()
        .collect();
    out.extend(flags);
    Some(out.join(" "))
}

/// Upper bound of the opt-in `run_tests` timeout ceiling (`SACE_RUN_TESTS_MAX_TIMEOUT_MS`): the
/// default ceiling stays [`MAX_TIMEOUT_MS`].
pub const HARD_MAX_TIMEOUT_MS: u64 = 3_600_000;

/// Default cap on untouched `repo_root` files one run places into its touched dirs (copied,
/// cloned and hard-linked); raise it with `SACE_RUN_TESTS_MAX_SCAFFOLD_FILES`.
pub const DEFAULT_MAX_SCAFFOLD_FILES: usize = 50_000;

/// Default cap on bytes one run copies into its touched dirs (copied + cloned, 512 MiB); raise it
/// with `SACE_RUN_TESTS_MAX_SCAFFOLD_BYTES`.
pub const DEFAULT_MAX_SCAFFOLD_BYTES: u64 = 512 * 1024 * 1024;

/// Upper bound of an opt-in `SACE_RUN_TESTS_MAX_SCAFFOLD_FILES`.
pub const HARD_MAX_SCAFFOLD_FILES: usize = 5_000_000;

/// Upper bound of an opt-in `SACE_RUN_TESTS_MAX_SCAFFOLD_BYTES` (64 GiB).
pub const HARD_MAX_SCAFFOLD_BYTES: u64 = 64 * 1024 * 1024 * 1024;

/// Per-run caps on the sparse overlay's scaffold: untouched `repo_root` files placed into touched
/// dirs. A run that would exceed either cap is refused (the scratch dir is removed) instead of
/// copying an unbounded slice of a monorepo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScaffoldCaps {
    /// Max files placed (copied + cloned + hard-linked).
    pub max_files: usize,
    /// Max bytes copied (copied + cloned; hard links cost no bytes).
    pub max_bytes: u64,
}

impl Default for ScaffoldCaps {
    fn default() -> Self {
        Self {
            max_files: DEFAULT_MAX_SCAFFOLD_FILES,
            max_bytes: DEFAULT_MAX_SCAFFOLD_BYTES,
        }
    }
}

/// `RUSTC_WRAPPER` policy for `run_tests` children (`SACE_RUSTC_WRAPPER`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum RustcWrapper {
    /// Pass the server's own `RUSTC_WRAPPER` through unchanged (and re-export a
    /// `CARGO_BUILD_RUSTC_WRAPPER` the `CARGO_*` scrub would otherwise drop).
    #[default]
    Inherit,
    /// Build through this wrapper (e.g. `sccache`): a bare program name or an absolute path.
    Set(String),
    /// Build without any wrapper, even one the server inherited.
    Disable,
}

impl RustcWrapper {
    /// Parse `SACE_RUSTC_WRAPPER`: unset / empty inherits, `off` / `none` / `0` / `false`
    /// disables, a safe program ([`safe_rustc_wrapper`]) is used verbatim, anything else (a
    /// relative path, whitespace, control characters) is ignored and inherits.
    #[must_use]
    pub fn parse(raw: Option<&str>) -> Self {
        let Some(value) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
            return Self::Inherit;
        };
        if matches!(
            value.to_ascii_lowercase().as_str(),
            "off" | "none" | "0" | "false"
        ) {
            Self::Disable
        } else if safe_rustc_wrapper(value) {
            Self::Set(value.to_string())
        } else {
            Self::Inherit
        }
    }
}

/// Operator knobs every `run_tests` run honours, read from the environment
/// ([`TestRunConfig::from_env`]); the defaults are the conservative built-in bounds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestRunConfig {
    /// Scaffold caps (`SACE_RUN_TESTS_MAX_SCAFFOLD_FILES` / `SACE_RUN_TESTS_MAX_SCAFFOLD_BYTES`).
    pub scaffold: ScaffoldCaps,
    /// Ceiling for a requested `timeout_ms` (`SACE_RUN_TESTS_MAX_TIMEOUT_MS`, clamped to
    /// `MIN_TIMEOUT_MS..=HARD_MAX_TIMEOUT_MS`; default [`MAX_TIMEOUT_MS`]).
    pub max_timeout_ms: u64,
    /// Timeout applied when a caller omits `timeout_ms` (`SACE_RUN_TESTS_DEFAULT_TIMEOUT_MS`;
    /// default [`DEFAULT_TIMEOUT_MS`]); a spec always clamps it to `MIN_TIMEOUT_MS..=` the
    /// ceiling, so it can never exceed `max_timeout_ms`.
    pub default_timeout_ms: u64,
    /// `RUSTC_WRAPPER` policy (`SACE_RUSTC_WRAPPER`).
    pub rustc_wrapper: RustcWrapper,
    /// Per-slot Cargo target-directory disk cap in bytes (`SACE_TEST_SLOT_MAX_BYTES`; default
    /// [`DEFAULT_TEST_SLOT_MAX_BYTES`]).
    pub slot_target_max_bytes: u64,
}

impl Default for TestRunConfig {
    fn default() -> Self {
        Self {
            scaffold: ScaffoldCaps::default(),
            max_timeout_ms: MAX_TIMEOUT_MS,
            default_timeout_ms: DEFAULT_TIMEOUT_MS,
            rustc_wrapper: RustcWrapper::Inherit,
            slot_target_max_bytes: DEFAULT_TEST_SLOT_MAX_BYTES,
        }
    }
}

impl TestRunConfig {
    /// Read the knobs from the process environment (see [`TestRunConfig::from_lookup`]).
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Read the knobs through `get`: unset, empty, zero or unparsable values keep the
    /// conservative default; numbers may use `_` separators and are clamped to the hard bounds
    /// ([`HARD_MAX_SCAFFOLD_FILES`], [`HARD_MAX_SCAFFOLD_BYTES`], [`HARD_MAX_TIMEOUT_MS`]).
    #[must_use]
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let defaults = Self::default();
        let num = |key: &str| {
            get(key)
                .and_then(|v| v.trim().replace('_', "").parse::<u64>().ok())
                .filter(|n| *n > 0)
        };
        let max_files =
            num("SACE_RUN_TESTS_MAX_SCAFFOLD_FILES").map_or(defaults.scaffold.max_files, |n| {
                usize::try_from(n)
                    .unwrap_or(usize::MAX)
                    .min(HARD_MAX_SCAFFOLD_FILES)
            });
        let max_bytes = num("SACE_RUN_TESTS_MAX_SCAFFOLD_BYTES")
            .map_or(defaults.scaffold.max_bytes, |n| {
                n.min(HARD_MAX_SCAFFOLD_BYTES)
            });
        let max_timeout_ms = num("SACE_RUN_TESTS_MAX_TIMEOUT_MS")
            .map_or(defaults.max_timeout_ms, |n| {
                n.clamp(MIN_TIMEOUT_MS, HARD_MAX_TIMEOUT_MS)
            });
        // Honoured when a caller omits `timeout_ms`, so a raised ceiling is actually usable
        // without every agent passing `timeout_ms` (#97); never above the ceiling.
        let default_timeout_ms = num("SACE_RUN_TESTS_DEFAULT_TIMEOUT_MS")
            .map_or(defaults.default_timeout_ms, |n| {
                n.clamp(MIN_TIMEOUT_MS, max_timeout_ms)
            });
        Self {
            scaffold: ScaffoldCaps {
                max_files,
                max_bytes,
            },
            max_timeout_ms,
            default_timeout_ms,
            rustc_wrapper: RustcWrapper::parse(get("SACE_RUSTC_WRAPPER").as_deref()),
            slot_target_max_bytes: num("SACE_TEST_SLOT_MAX_BYTES")
                .unwrap_or(defaults.slot_target_max_bytes),
        }
    }
}

/// The default isolated target dir of `repo_root` for process `pid`:
/// `<scratch>/sace-t/<sha256(repo_root)[..8]>-p<pid>` under [`scratch_base_dir`]. Compact
/// (issue #282: it prefixes every test-slot workspace, so it counts against Windows' `MAX_PATH`);
/// [`crate::scratch_gc`] also still reaps the legacy `sace-test-target/<16 hex>-p<pid>` dirs.
#[must_use]
pub fn per_process_target_dir(repo_root: Option<&Path>, pid: u32) -> PathBuf {
    per_process_target_dir_in(&scratch_base_dir(), repo_root, pid)
}

/// [`per_process_target_dir`] under an explicit scratch `base`.
#[must_use]
pub fn per_process_target_dir_in(base: &Path, repo_root: Option<&Path>, pid: u32) -> PathBuf {
    let key = repo_root.map_or_else(
        || "no-repo-root".to_string(),
        |r| r.to_string_lossy().to_string(),
    );
    let hash = sace_model::sha256_hex(key.as_bytes());
    let short = hash.get(..TARGET_HASH_LEN).unwrap_or(hash.as_str());
    base.join(crate::scratch_gc::TARGET_ROOT)
        .join(format!("{short}-p{pid}"))
}

/// Hex digits of the repo hash in a [`per_process_target_dir`] name.
pub const TARGET_HASH_LEN: usize = 8;

/// Prefix of a cold test slot's staging sibling (`<slot parent>/.st-<pid>-<seq>`).
pub const SLOT_STAGING_PREFIX: &str = ".st";

/// A configured warm `CARGO_TARGET_DIR` (`raw`, e.g. `SACE_CARGO_TARGET_DIR`) when it is safe to
/// build into: non-empty and [`target_dir_outside_repo`]. `None` (fall back to the isolated
/// default) otherwise, so a misconfigured value can never point builds into `repo_root`.
#[must_use]
pub fn warm_cargo_target_dir(
    raw: Option<&std::ffi::OsStr>,
    repo_root: Option<&Path>,
) -> Option<PathBuf> {
    let dir = PathBuf::from(raw.filter(|d| !d.is_empty())?);
    target_dir_outside_repo(&dir, repo_root).then_some(dir)
}

/// `true` when `dir` is absolute, has no `..` component and lies outside `repo_root`, both
/// lexically and after resolving symlinks (its nearest existing ancestor is canonicalized, so an
/// alias that resolves into `repo_root` is refused too). Always `true` without a `repo_root`
/// for an absolute, `..`-free `dir`.
#[must_use]
pub fn target_dir_outside_repo(dir: &Path, repo_root: Option<&Path>) -> bool {
    if !dir.is_absolute()
        || dir
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return false;
    }
    let Some(root) = repo_root else {
        return true;
    };
    if dir.starts_with(root) {
        return false;
    }
    let root_real = sace_host::canonical_plain(root).unwrap_or_else(|_| root.to_path_buf());
    let dir_real = dir
        .ancestors()
        .find_map(|a| {
            let rest = dir.strip_prefix(a).ok()?;
            sace_host::canonical_plain(a)
                .ok()
                .map(|real| real.join(rest))
        })
        .unwrap_or_else(|| dir.to_path_buf());
    !dir_real.starts_with(&root_real)
}

/// `true` when `value` is a safe `RUSTC_WRAPPER`: one program (no whitespace, control characters
/// or leading `-`) that is either a bare name resolved through `PATH` (`sccache`) or an absolute,
/// `..`-free path. A relative path is refused: it would resolve inside the scratch workspace,
/// i.e. against snapshot content.
#[must_use]
pub fn safe_rustc_wrapper(value: &str) -> bool {
    if value.is_empty()
        || value.starts_with('-')
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }
    let path = Path::new(value);
    if !value.contains(['/', '\\']) {
        return true;
    }
    path.is_absolute()
        && !path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
}

/// Default per-slot Cargo target-directory disk cap (4 GiB, issue #301). When a test slot's
/// target directory exceeds this budget between runs, SACE prunes `debug/deps` (and resets the
/// slot's target directory if it is still over budget) so long-running daemons cannot fill `/tmp`
/// with stale incremental artifacts. Override with `SACE_TEST_SLOT_MAX_BYTES`.
pub const DEFAULT_TEST_SLOT_MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Result of enforcing [`TestRunConfig::slot_target_max_bytes`] on a Cargo target directory
/// between runs (issue #301).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetPruneAction {
    /// Target directory does not exist (or is not a real directory).
    NotPresent,
    /// Target directory is within the configured byte budget.
    UnderBudget { bytes: u64 },
    /// Pruned `<target_dir>/debug/deps` to bring the directory back within budget.
    PrunedDeps { before_bytes: u64, after_bytes: u64 },
    /// Reset the target directory's Cargo artifacts because pruning `debug/deps` alone was not
    /// enough to get back within budget.
    ResetTargetDir { before_bytes: u64, after_bytes: u64 },
}

/// Apparent size in bytes of Cargo build artifacts directly inside `target_dir`, excluding SACE
/// slot workspace/staging/nested-slot directories and never following symlinks.
#[must_use]
pub fn target_artifact_bytes(target_dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(target_dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| !warm_slot::is_preserved_slot_child(&entry.file_name().to_string_lossy()))
        .map(|entry| crate::scratch_gc::tree_size(&entry.path()))
        .fold(0_u64, u64::saturating_add)
}

/// Enforce `max_bytes` on a Cargo `target_dir` between runs (issue #301): if its Cargo artifacts
/// exceed `max_bytes`, first prune `debug/deps`, and if it is still over budget, clear the
/// remaining Cargo artifact entries in `target_dir` (never following symlinks and preserving any
/// sibling SACE slot workspace/staging directories).
/// True iff `target_dir` is a direct `slot-*` child of this process's own isolated target root
/// (`per_process_target_dir(repo_root, std::process::id())`), guaranteeing no other process or
/// user-configured external `CARGO_TARGET_DIR` can be pruned concurrently.
#[must_use]
pub(crate) fn is_owned_slot_target_dir(target_dir: &Path, repo_root: Option<&Path>) -> bool {
    let expected_parent = per_process_target_dir(repo_root, std::process::id());
    target_dir.parent() == Some(expected_parent.as_path())
        && target_dir
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("slot-"))
}

pub fn prune_target_dir_if_over_budget(target_dir: &Path, max_bytes: u64) -> TargetPruneAction {
    if !fs::symlink_metadata(target_dir).is_ok_and(|m| m.is_dir()) {
        return TargetPruneAction::NotPresent;
    }
    let before_bytes = target_artifact_bytes(target_dir);
    if before_bytes <= max_bytes {
        return TargetPruneAction::UnderBudget {
            bytes: before_bytes,
        };
    }
    let deps = target_dir.join("debug").join("deps");
    if fs::symlink_metadata(&deps).is_ok_and(|m| m.is_dir()) {
        let _ = crate::scratch_gc::remove_dir_all_forced(&deps);
    }
    let after_deps = target_artifact_bytes(target_dir);
    if after_deps <= max_bytes {
        return TargetPruneAction::PrunedDeps {
            before_bytes,
            after_bytes: after_deps,
        };
    }
    if let Ok(entries) = fs::read_dir(target_dir) {
        for entry in entries.flatten() {
            if warm_slot::is_preserved_slot_child(&entry.file_name().to_string_lossy()) {
                continue;
            }
            let path = entry.path();
            if fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                let _ = crate::scratch_gc::remove_dir_all_forced(&path);
            } else {
                let _ = warm_slot::remove_entry(&path);
            }
        }
    }
    let after_bytes = target_artifact_bytes(target_dir);
    TargetPruneAction::ResetTargetDir {
        before_bytes,
        after_bytes,
    }
}

use crate::compiler_pool::CompilerPoolConfig;
use crate::events::{BROADCAST_CAPACITY, RING_CAPACITY};
use crate::reload::WatchState;
use sace_adapter_stdio::StdioAdapter;
use sace_sgp::adapter_catalog;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use super::handle::RepoHandle;
use super::{PendingOpen, RepoEntry};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
/// Outcome of a [`RepoRegistry`] reload.
pub struct RegistryReload {
    /// Repos newly registered on disk (served immediately).
    pub added: Vec<String>,
    /// Repos unregistered on disk (their idle handles were closed).
    pub removed: Vec<String>,
    /// Repos unregistered on disk but still in use: kept until a later reload.
    pub deferred: Vec<String>,
    /// Repos whose root / adapters changed (applied the next time their handle opens).
    pub changed: Vec<String>,
    /// Registered repos after the reload.
    pub repo_count: usize,
}

/// Name of the registry metadata file inside `data_dir`.
pub const REGISTRY_FILE: &str = "registry.json";

/// SACE ref `--import` seeds to mirror the Git remote's default branch (`pull_from_git`'s
/// default `tracking_ref`, #55).
pub const TRACKING_REF: &str = "origin-main";

/// Current on-disk format version of [`REGISTRY_FILE`].
pub const REGISTRY_FORMAT_VERSION: u32 = 1;

/// Longest accepted `repo_id` (keeps `{repo_id}.sace.db` far below every filesystem name limit).
pub const MAX_REPO_ID_LEN: usize = 128;

/// Validate a `repo_id`: 1..=[`MAX_REPO_ID_LEN`] chars of `[A-Za-z0-9._-]`, not starting with `.`
/// (so `.`, `..` and hidden files are impossible). No `/`, `\`, NUL or non-ASCII can appear, so the
/// id can never escape `data_dir` when it becomes the file name `{repo_id}.sace.db`.
pub fn validate_repo_id(repo_id: &str) -> Result<(), RegistryError> {
    let well_formed = !repo_id.is_empty()
        && repo_id.len() <= MAX_REPO_ID_LEN
        && !repo_id.starts_with('.')
        && repo_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if well_formed {
        Ok(())
    } else {
        Err(RegistryError::InvalidRepoId(repo_id.to_string()))
    }
}

/// Program of an in-process adapter route (`<lang>=builtin`, e.g. `markdown=builtin`).
pub const BUILTIN_ADAPTER: &str = adapter_catalog::BUILTIN_COMMAND;

/// Parse one adapter route in the exact `--adapter` syntax shared by `sace-server repo register`
/// and `POST /v1/repos` (`adapters`), so the two can never drift:
///
/// * `<lang>=builtin`: in-process adapter (`markdown`, `css`, `html`, `config`, `sql`, ...);
/// * `<lang>=<program>[,<arg>...]`: stdio sidecar argv split on `,`;
/// * `<lang>=["<program>","<arg>",...]`: stdio sidecar JSON argv (arguments containing `,`).
///
/// Returns the persisted `(language, [program, args...])` form. Whether a `builtin` language is
/// implemented is checked when the adapters are spawned (import / first open), exactly as for the
/// CLI.
pub fn parse_adapter_spec(spec: &str) -> Result<(String, Vec<String>), RegistryError> {
    let invalid = |reason: String| RegistryError::InvalidAdapterSpec {
        spec: spec.to_string(),
        reason,
    };
    let (language, command) = spec
        .split_once('=')
        .ok_or_else(|| invalid("missing `=`".to_string()))?;
    let language = language.trim();
    if language.is_empty() {
        return Err(invalid("empty language name".to_string()));
    }
    let command = command.trim();
    let argv: Vec<String> = if command.starts_with('[') {
        serde_json::from_str(command)
            .map_err(|e| invalid(format!("invalid JSON argv array: {e}")))?
    } else {
        command.split(',').map(str::to_string).collect()
    };
    if argv.first().is_none_or(|program| program.trim().is_empty()) {
        return Err(invalid("empty command".to_string()));
    }
    Ok((language.to_string(), argv))
}

/// [`parse_adapter_spec`] over every spec, in order; a language routed twice is refused (the
/// router would silently keep only one of them).
pub fn parse_adapter_specs<S: AsRef<str>>(
    specs: &[S],
) -> Result<Vec<(String, Vec<String>)>, RegistryError> {
    let mut seen = BTreeSet::new();
    specs
        .iter()
        .map(|spec| {
            let (language, argv) = parse_adapter_spec(spec.as_ref())?;
            if !seen.insert(language.clone()) {
                return Err(RegistryError::InvalidAdapterSpec {
                    spec: spec.as_ref().to_string(),
                    reason: format!("language `{language}` is routed more than once"),
                });
            }
            Ok((language, argv))
        })
        .collect()
}

/// `true` for an in-process route (`<lang>=builtin`); `false` for a stdio sidecar command, which
/// runs a program on the server host.
pub fn is_builtin_adapter(command: &[String]) -> bool {
    matches!(command, [program] if program == BUILTIN_ADAPTER)
}

/// Every failure the registry can report.
#[derive(Debug, Clone, thiserror::Error)]
pub enum RegistryError {
    #[error(
        "invalid repo_id `{0}`: expected 1..=128 chars of [A-Za-z0-9._-] not starting with `.`"
    )]
    InvalidRepoId(String),
    #[error("repo `{0}` is not registered")]
    NotFound(String),
    #[error("repo `{0}` is already registered")]
    AlreadyRegistered(String),
    #[error("repo `{0}` is in use (active transactions or outstanding handles)")]
    Busy(String),
    #[error("registry is at capacity: {max_open} repos open and none is idle")]
    Saturated { max_open: usize },
    #[error("db_path of repo `{repo_id}` must be `{}`", expected.display())]
    DbPathMismatch { repo_id: String, expected: PathBuf },
    #[error("repo `{0}` has no language adapters configured for import")]
    NoAdapters(String),
    #[error("repo `{0}` database already has a `main` ref; register it instead of importing")]
    AlreadyImported(String),
    #[error(
        "invalid adapter spec `{spec}`: {reason} (expected <lang>=builtin, <lang>=<program>[,<arg>...] or <lang>=[\"<program>\",\"<arg>\",...])"
    )]
    InvalidAdapterSpec { spec: String, reason: String },
    #[error("language adapter error: {0}")]
    Adapter(String),
    #[error("store error for repo `{repo_id}`: {message}")]
    Store { repo_id: String, message: String },
    #[error("i/o error on `{}`: {source}", path.display())]
    Io {
        path: PathBuf,
        source: Arc<std::io::Error>,
    },
    #[error("invalid registry metadata `{}`: {message}", path.display())]
    Metadata { path: PathBuf, message: String },
    #[error("opening repo `{0}` was interrupted; retry")]
    OpenInterrupted(String),
    /// A handle was opened from an adapter set that changed meanwhile (retried internally).
    #[error("repo `{0}` changed its adapter set while opening; retry")]
    Stale(String),
    /// Copying an adapter bundle into the data dir failed (issue #139).
    #[error("adapter pinning failed: {0}")]
    Pin(String),
}

/// Registry tuning knobs.
#[derive(Debug, Clone)]
pub struct RegistryConfig {
    pub data_dir: PathBuf,
    /// Upper bound on simultaneously open repo handles (values below 1 behave as 1).
    pub max_open_repos: usize,
    /// Snapshot cache capacity of each repo's `SqliteStore`.
    pub store_cache_cap: usize,
    pub default_lease_ms: u64,
    pub compiler: CompilerPoolConfig,
    /// Idle sidecar lifetime in seconds. Zero disables idle reaping.
    pub adapter_idle_secs: u64,
    /// Replay ring size of each repo's [`EventBus`].
    pub event_ring_capacity: usize,
    /// Live broadcast depth of each repo's [`EventBus`].
    pub event_broadcast_capacity: usize,
    /// Adapters used by [`RepoRegistry::import_repo`].
    pub default_adapters: Vec<(String, Vec<String>)>,
    /// Route MCP `commit` through the pooled two-phase committer (lock-free parallel Phase 1,
    /// serialized Phase 2); `0` uses the engine's single-lock O(k) delta commit instead (for
    /// debugging). On a repo's `SqliteStore` every two-phase step is `O(k)` (closure slices +
    /// [`sace_engine::commit::phase2_cas_delta`]), so the symbol count only caps full-snapshot
    /// stores. Default [`DEFAULT_TWO_PHASE_MAX_SYMBOLS`] (unlimited).
    pub two_phase_max_symbols: usize,
    /// Soft tx-size advisory threshold of every repo's MCP server (`serve --tx-warn-threshold`,
    /// `0` = off): staging calls on a tx holding at least this many staged items carry a
    /// non-blocking `result.warnings` advisory. Default
    /// [`sace_sgp::stage_batch::DEFAULT_TX_WARN_THRESHOLD`].
    pub tx_warn_threshold: usize,
    /// Concurrent Cargo `run_tests` slots per repo (`serve --test-slots`, values below 1 behave
    /// as 1): slot `i` builds into its own warm `CARGO_TARGET_DIR`
    /// (`<isolated_cargo_target_dir>/slot-<i>`), so up to this many Cargo runs of one repo
    /// overlap without ever sharing a target dir; non-Cargo runs never take one. Default
    /// [`crate::default_test_slots`].
    pub test_slots_per_repo: usize,
    /// Process-wide 3-lane admission controller (issue #101) shared by every repo's MCP
    /// runtime: `run_tests` is the `Test` lane, `commit` / `preview_tx` the `Compile` lane, every
    /// other tool `FastAst`. Default [`crate::scheduler::LaneScheduler::unbounded`] (never
    /// binds); `serve` installs a `--memory-budget-mb` one driven by the pressure loop.
    pub scheduler: Arc<crate::scheduler::LaneScheduler>,
    /// Group-commit batching window in ms (`serve --group-commit-window-ms`); default
    /// [`crate::group_commit::DEFAULT_GROUP_COMMIT_WINDOW_MS`] (`0`: no timer, zero light-load
    /// lag). See [`RegistryConfig::group_commit_config`].
    pub group_commit_window_ms: u64,
    /// Maximum txs per group-commit batch (`serve --group-commit-max-batch`); default
    /// [`crate::group_commit::DEFAULT_GROUP_COMMIT_MAX_BATCH`].
    pub group_commit_max_batch: usize,
    /// Stateless remote compiler workers (`serve --remote-workers`): when set, every compiler-pool
    /// slot runs its Phase 1 `validate_scoped` on them
    /// ([`crate::remote_worker::RemoteCompilerAdapter`]), failing closed; `None` validates locally.
    pub remote_workers: Option<Arc<crate::remote_worker::RemoteWorkerPool>>,
    /// Pin stdio adapter bundles into `{data_dir}/adapters/` when a repo is registered,
    /// imported or gains adapters (issue #139, see [`crate::adapter_pin`]). Off for library and
    /// test registries; `sace-server serve` and `repo register|add-adapter` turn it on unless
    /// `--no-pin` is given.
    pub pin_adapters: bool,
    /// Shutdown admission gate of every repo's test target directories, shared with the
    /// server's [`crate::scratch_maintenance::ScratchMaintenance`] (a fresh open gate by default).
    pub test_targets: Arc<crate::scratch_maintenance::TestTargetGate>,
    /// Opt every repo's MCP servers in to sweeping orphaned scratch dirs on `gc_sweep`
    /// (`sace-server serve`); `None` (the default) for library and test registries.
    pub scratch_gc: Option<sace_sgp::scratch_gc::ScratchGcConfig>,
}

/// Default idle sidecar lifetime in seconds.
pub const DEFAULT_ADAPTER_IDLE_SECS: u64 = 600;

/// Default [`RegistryConfig::two_phase_max_symbols`]: unlimited (the two-phase commit is `O(k)`
/// on `SqliteStore`; `0` still disables it).
pub const DEFAULT_TWO_PHASE_MAX_SYMBOLS: usize = usize::MAX;

impl RegistryConfig {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
            max_open_repos: 64,
            store_cache_cap: 32,
            default_lease_ms: 15 * 60 * 1000,
            compiler: CompilerPoolConfig::default(),
            adapter_idle_secs: DEFAULT_ADAPTER_IDLE_SECS,
            event_ring_capacity: RING_CAPACITY,
            event_broadcast_capacity: BROADCAST_CAPACITY,
            default_adapters: Vec::new(),
            two_phase_max_symbols: DEFAULT_TWO_PHASE_MAX_SYMBOLS,
            tx_warn_threshold: sace_sgp::stage_batch::DEFAULT_TX_WARN_THRESHOLD,
            test_slots_per_repo: crate::default_test_slots(),
            scheduler: Arc::new(crate::scheduler::LaneScheduler::unbounded()),
            group_commit_window_ms: crate::group_commit::DEFAULT_GROUP_COMMIT_WINDOW_MS,
            group_commit_max_batch: crate::group_commit::DEFAULT_GROUP_COMMIT_MAX_BATCH,
            remote_workers: None,
            pin_adapters: false,
            test_targets: Arc::new(crate::scratch_maintenance::TestTargetGate::new()),
            scratch_gc: None,
        }
    }

    /// The [`crate::group_commit::GroupCommitConfig`] every repo's group committer
    /// ([`crate::compiler_pool::RepoCommitter::group_committer`]) is built with.
    pub fn group_commit_config(&self) -> crate::group_commit::GroupCommitConfig {
        crate::group_commit::GroupCommitConfig {
            window_ms: self.group_commit_window_ms,
            max_batch_size: self.group_commit_max_batch.max(1),
        }
    }
}

/// Result of a successful [`RepoRegistry::import_repo`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportOutcome {
    pub entry: RepoEntry,
    /// Root commit now at the repo's `main` ref.
    pub commit_id: String,
}

pub(super) type AdapterWorkers = BTreeMap<String, Vec<Arc<StdioAdapter>>>;

#[derive(Debug)]
/// One open handle plus its LRU stamp.
pub(super) struct OpenRepo {
    pub(super) handle: Arc<RepoHandle>,
    pub(super) last_used: u64,
}

impl OpenRepo {
    /// Idle = no handle held outside the registry, no in-flight tx and no durable leased tx
    /// (a tx-store read error counts as busy).
    pub(super) fn is_idle(&self) -> bool {
        Arc::strong_count(&self.handle) == 1
            && self.handle.active_txs() == 0
            && self
                .handle
                .tx_store
                .list_active(None)
                .is_ok_and(|txs| txs.is_empty())
    }
}

#[derive(Debug, Default)]
pub(super) struct RegistryState {
    pub(super) entries: BTreeMap<String, RepoEntry>,
    pub(super) open: BTreeMap<String, OpenRepo>,
    pub(super) in_flight: BTreeMap<String, Arc<PendingOpen>>,
    /// Repo ids reserved by an in-flight import.
    pub(super) importing: BTreeSet<String>,
    /// Repo ids reserved by an in-flight adapter promotion.
    pub(super) promoting: BTreeSet<String>,
    /// Monotonic LRU counter (deterministic; no wall clock).
    pub(super) tick: u64,
    /// `registry.json` version last applied / attempted (live reload).
    pub(super) watch: WatchState,
}

impl RegistryState {
    pub(super) fn next_tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }
}

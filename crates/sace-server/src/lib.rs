//! `sace-server` — multi-repo HTTPS/SGP network server for 1,000+ concurrent VM agents.

pub mod adapter_pin;
pub mod auth;
pub(crate) mod branch_stats;
pub(crate) mod commit_impact;
pub mod compiler_pool;
pub mod delta;
pub mod doctor;
pub mod events;
pub(crate) mod folder_upload;
pub mod git_client;
pub mod git_clone;
pub(crate) mod git_resolve;
pub mod group_commit;
pub mod heavy_lane;
pub(crate) mod history_api;
pub mod hot_swap;
pub mod http_client;
pub mod import_manifest;
pub mod in_process;
pub mod metrics;
pub mod pressure;
pub mod project_new;
pub mod promote;
pub mod registry;
pub mod reload;
pub mod remote_worker;
pub mod repo_layout;
mod request_log;
pub mod rest;
pub mod scheduler;
pub mod service;
pub mod session_token;
pub mod sgp_http;
mod status_ui;
pub mod telemetry;
pub mod tls;
pub mod tx_store;

#[cfg(feature = "experimental-ui")]
pub(crate) mod ui_v3;

pub mod upgrade;

use axum::Router;
use std::path::PathBuf;
use std::sync::Arc;

/// Top-level server configuration.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub bind_addr: String,
    pub data_dir: PathBuf,
    pub default_lease_ms: u64,
    pub compiler_workers_per_repo: usize,
    /// See [`registry::RegistryConfig::adapter_idle_secs`] (`0` disables idle reaping).
    pub adapter_idle_secs: u64,
    pub max_compile_queue: usize,
    pub rate_limit_per_sec: u32,
    /// See [`registry::RegistryConfig::two_phase_max_symbols`] (`0` disables two-phase commits).
    pub two_phase_max_symbols: usize,
    /// See [`registry::RegistryConfig::tx_warn_threshold`] (`0` disables the soft advisory).
    pub tx_warn_threshold: usize,
    /// See [`registry::RegistryConfig::test_slots_per_repo`] (`serve --test-slots`).
    pub test_slots_per_repo: usize,
    /// `serve --memory-budget-mb` (else `$SACE_MEMORY_BUDGET_MB`): static `MemoryBudget` of the
    /// `Compile` / `Test` lanes in MiB (`None` = auto-detect,
    /// [`pressure::detect_static_budget_mb`]).
    pub memory_budget_mb: Option<u64>,
    /// Per-class `run_tests` reservations (`$SACE_TEST_WEIGHT_{CARGO,JVM,LIGHT}_MB`).
    pub test_weights: scheduler::TestWeights,
    /// See [`registry::RegistryConfig::group_commit_window_ms`] (`serve --group-commit-window-ms`).
    pub group_commit_window_ms: u64,
    /// See [`registry::RegistryConfig::group_commit_max_batch`] (`serve --group-commit-max-batch`).
    pub group_commit_max_batch: usize,
    /// See [`registry::RegistryConfig::remote_workers`] (`serve --remote-workers`).
    pub remote_workers: Option<Arc<remote_worker::RemoteWorkerPool>>,
    /// Content-addressed blob store for large / binary uploads (`serve --blob-store`, #177).
    /// `None` = zero-daemon local disk under `{data_dir}/blobs`.
    pub blob_store: Option<blob_store::BlobStoreConfig>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:8443".to_string(),
            data_dir: PathBuf::from("./sace-data"),
            default_lease_ms: 15 * 60 * 1000,
            compiler_workers_per_repo: default_compiler_workers(),
            adapter_idle_secs: registry::DEFAULT_ADAPTER_IDLE_SECS,
            max_compile_queue: 256,
            rate_limit_per_sec: 120,
            two_phase_max_symbols: registry::DEFAULT_TWO_PHASE_MAX_SYMBOLS,
            tx_warn_threshold: sace_sgp::stage_batch::DEFAULT_TX_WARN_THRESHOLD,
            test_slots_per_repo: default_test_slots(),
            memory_budget_mb: None,
            test_weights: scheduler::TestWeights::default(),
            group_commit_window_ms: group_commit::DEFAULT_GROUP_COMMIT_WINDOW_MS,
            group_commit_max_batch: group_commit::DEFAULT_GROUP_COMMIT_MAX_BATCH,
            remote_workers: None,
            blob_store: None,
        }
    }
}

/// Default `--workers` (compiler pool workers per repo) on THIS host:
/// [`compiler_workers_for_cores`] of [`std::thread::available_parallelism`] (1 core when the
/// host cannot report it).
pub fn default_compiler_workers() -> usize {
    compiler_workers_for_cores(std::thread::available_parallelism().map_or(1, usize::from))
}

/// Compiler pool workers per repo for a host with `cores` logical cores: `cores / 2`, clamped to
/// `4..=16`. Every worker owns its own adapter sidecar set (one `rustc` / `tsc` / ... process
/// tree per language), and each Phase 1 type check is itself multi-threaded, so half the cores
/// keeps a busy repo from oversubscribing the host; the floor of 4 is the historical default
/// (small hosts never shrink), the cap of 16 bounds sidecar memory per repo on big iron.
/// `--workers <n>` overrides it verbatim.
pub const fn compiler_workers_for_cores(cores: usize) -> usize {
    let half = cores / 2;
    if half < 4 {
        4
    } else if half > 16 {
        16
    } else {
        half
    }
}

/// Default `--test-slots` (concurrent Cargo `run_tests` slots per repo) on THIS host:
/// [`test_slots_for_cores`] of [`std::thread::available_parallelism`] (1 core when the host
/// cannot report it).
pub fn default_test_slots() -> usize {
    test_slots_for_cores(std::thread::available_parallelism().map_or(1, usize::from))
}

/// Cargo `run_tests` slots per repo for a host with `cores` logical cores: `cores / 4`, clamped
/// to `2..=4`. Every slot is one concurrent `cargo build` / `cargo test` (itself using every
/// core) with its own warm target dir on disk, so a quarter of the cores bounds CPU and disk
/// oversubscription; the floor of 2 lets one long Cargo gate never block a second one, the cap of
/// 4 bounds per-repo target-dir disk use. `--test-slots <n>` overrides it verbatim.
pub const fn test_slots_for_cores(cores: usize) -> usize {
    let quarter = cores / 4;
    if quarter < 2 {
        2
    } else if quarter > 4 {
        4
    } else {
        quarter
    }
}

/// Shared application state passed to all Axum handlers. Build it with [`AppState::new`].
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<ServerConfig>,
    pub auth: Arc<auth::TokenStore>,
    pub registry: Arc<registry::RepoRegistry>,
    pub metrics: Arc<metrics::ServerMetrics>,
    pub(crate) telemetry: Option<Arc<telemetry::TelemetryLogger>>,
    pub(crate) status: Arc<status_ui::StatusRuntime>,
    /// Per-repo SSE event buses (commit / contract-staleness fan-out to subscribed VMs). Always
    /// the registry's own hub ([`registry::RepoRegistry::event_hub`]), so one publish reaches
    /// `/v1/repos/{repo}/events` and [`registry::RepoHandle::events`].
    pub events: Arc<events::EventHub>,
    /// Injected clock (the registry's): request-duration metrics, never the wall clock directly.
    pub clock: Arc<dyn sace_engine::Clock>,
    /// Status of `POST /v1/repos` initial imports (`GET /v1/repos/{repo}/import-status`).
    pub imports: Arc<repo_backend::ImportTracker>,
    /// Signs and verifies session tokens. The key is ephemeral unless
    /// [`AppState::with_session_key_dir`] loaded the persisted `{data_dir}/session.key`.
    pub session_signer: session_token::SessionSigner,
    /// Content-addressed blob store backing large / binary uploads (#177). [`AppState::new`]
    /// builds it from [`ServerConfig::blob_store`]; `serve` replaces it with a store it has
    /// already checked via [`AppState::with_blob_store`].
    pub blobs: Arc<blob_store::AnyBlobStore>,
    /// Coordinates blob GC sweeps with uploads that create blob references
    /// ([`blob_store::gc::BlobGcGate`]); survives [`AppState::with_blob_store`].
    pub blob_gc: blob_store::gc::BlobGcGate,
    /// Shared SGP session & tx-ownership table so REST handoff/abort stays synchronized with
    /// `POST /v1/repos/{repo}/sgp`.
    pub sgp_sessions: Arc<sgp_http::SgpSessionTable>,
}

impl AppState {
    /// Wire the shared state: the event hub and clock are taken FROM the registry, so the HTTP
    /// layers and every [`registry::RepoHandle`] share one hub. The session token signer uses an ephemeral key until [`Self::with_session_key_dir`].
    ///
    /// Infallible: the blob store comes from [`ServerConfig::blob_store`], falling back to local
    /// disk under `{data_dir}/blobs` when it is unset or cannot be built. Callers that must fail
    /// fast on a bad blob store (like `serve`) build and check it themselves and pass it to
    /// [`Self::with_blob_store`].
    pub fn new(
        config: ServerConfig,
        auth: Arc<auth::TokenStore>,
        registry: Arc<registry::RepoRegistry>,
        metrics: Arc<metrics::ServerMetrics>,
    ) -> Self {
        let blobs = config
            .blob_store
            .as_ref()
            .and_then(|cfg| blob_store::AnyBlobStore::from_config(cfg).ok())
            .unwrap_or_else(|| blob_store::AnyBlobStore::default_local(&config.data_dir));
        Self {
            blobs: Arc::new(blobs),
            blob_gc: blob_store::gc::BlobGcGate::new(),
            telemetry: telemetry::TelemetryLogger::from_env(&config.data_dir).map(Arc::new),
            config: Arc::new(config),
            events: Arc::clone(registry.event_hub()),
            clock: Arc::clone(registry.clock()),
            imports: Arc::new(repo_backend::ImportTracker::new(Arc::clone(
                registry.clock(),
            ))),
            auth,
            registry,
            metrics,
            status: Arc::new(status_ui::StatusRuntime::new()),
            session_signer: session_token::SessionSigner::ephemeral(),
            sgp_sessions: Arc::new(sgp_http::SgpSessionTable::new()),
        }
    }

    /// Load or create the owner-only signing key in `{dir}/session.key`.
    /// A corrupt key file fails startup so existing signatures stay valid.
    pub fn with_session_key_dir(
        mut self,
        dir: &std::path::Path,
    ) -> Result<Self, session_token::SessionKeyError> {
        self.session_signer = session_token::SessionSigner::load_or_create(dir)?;
        Ok(self)
    }

    /// Replace the blob store (e.g. one `serve` already checked with `ensure_ready`).
    #[must_use]
    pub fn with_blob_store(mut self, blobs: Arc<blob_store::AnyBlobStore>) -> Self {
        self.blobs = blobs;
        self
    }

    /// Admin reload: force re-read `tokens.json` (when the token store is file-backed) and
    /// `registry.json`, swapping both in without a restart. Corrupt files are reported and the
    /// live state is kept.
    pub fn reload_admin_files(&self) -> AdminReload {
        let tokens = match self.auth.source_path() {
            Some(path) => self.auth.reload_from_path(path).map_err(|e| e.to_string()),
            None => Ok(false),
        };
        let repos = self.registry.reload_from_disk().map_err(|e| e.to_string());
        AdminReload {
            tokens,
            token_count: self.auth.token_count(),
            repos,
        }
    }

    /// Periodic (non-forced) reload: only re-parses files whose fingerprint changed.
    pub fn reload_changed_admin_files(&self) -> Result<(), String> {
        let tokens = self.auth.reload_if_changed().map_err(|e| e.to_string());
        let repos = self.registry.reload_if_changed().map_err(|e| e.to_string());
        match (tokens, repos) {
            (Ok(_), Ok(_)) => Ok(()),
            (Err(t), Ok(_)) => Err(format!("tokens.json: {t}")),
            (Ok(_), Err(r)) => Err(format!("registry.json: {r}")),
            (Err(t), Err(r)) => Err(format!("tokens.json: {t}; registry.json: {r}")),
        }
    }
}

/// Outcome of [`AppState::reload_admin_files`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminReload {
    /// `Ok(true)` = a new token set was swapped in.
    pub tokens: Result<bool, String>,
    pub token_count: usize,
    pub repos: Result<registry::RegistryReload, String>,
}

impl std::fmt::Debug for AppState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppState")
            .field("config", &self.config)
            .field("auth", &self.auth)
            .field("registry", &self.registry)
            .field("metrics", &self.metrics)
            .field("events", &self.events)
            .field("blob_store_kind", &self.blobs.kind())
            .finish_non_exhaustive()
    }
}

/// Build the full Axum HTTP router for SGP, REST, SSE, and delta routes.
pub fn build_router(state: AppState) -> Router {
    let delta_backend: Arc<dyn delta::DeltaBackend> = Arc::new(state.clone());
    let rate = state.config.rate_limit_per_sec;
    let limiter = if rate > 0 {
        Some(Arc::new(metrics::AgentRateLimiter::per_second(rate, rate)))
    } else {
        None
    };
    let mw_state = RequestLayerState {
        app: state.clone(),
        limiter,
        clock: Arc::new(sace_sgp::SystemClock),
    };
    Router::new()
        .merge(rest::routes())
        .merge(sgp_http::router_with_table::<AppState>(Arc::clone(
            &state.sgp_sessions,
        )))
        .merge(delta::routes())
        .merge(delta::routes_with::<AppState>(delta_backend))
        .merge(events::routes())
        .merge(metrics::routes())
        .merge(status_ui::routes())
        .layer(axum::middleware::from_fn_with_state(
            mw_state,
            count_and_rate_limit,
        ))
        .layer(axum::middleware::from_fn(request_log::http_request))
        .with_state(state)
}

pub mod repo_backend;

/// Totals of one [`maintenance_tick`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MaintenanceReport {
    /// Open repo handles visited.
    pub repos: usize,
    /// Expired durable leases reaped (added to `sace_leases_reaped_total`).
    pub leases_reaped: usize,
    /// In-memory SGP engine txs aborted because their lease row is gone.
    pub sgp_txs_aborted: usize,
    /// Durable leased txs still open (`sace_active_txs`).
    pub live_leases: usize,
    /// Compiler-pool waiters across open repos (`sace_compiler_queue_depth`).
    pub compiler_queued: usize,
}

/// One background maintenance pass, run by `serve` every few seconds: for every currently OPEN
/// repo handle (closed repos are reaped when next opened; this never opens one), run
/// adapter idle reaping and [`registry::RepoHandle::reaper_tick`] on the blocking pool.
/// Expired durable leases are
/// deleted and unpinned, and the SGP engine tx of every lease whose row is gone is aborted and
/// unpinned — then refresh `sace_leases_reaped_total` and `sace_active_txs`.
/// Uses the registry's non-LRU-touching snapshot, so ticks never
/// disturb eviction order. A failing repo is logged and retried next tick.
pub async fn maintenance_tick(state: &AppState) -> MaintenanceReport {
    let mut report = MaintenanceReport::default();
    for handle in state.registry.open_repo_handles_snapshot() {
        report.repos += 1;
        let repo_id = handle.repo_id().to_string();
        report.compiler_queued = report
            .compiler_queued
            .saturating_add(handle.compiler_pool().queued());
        match tokio::task::spawn_blocking(move || {
            handle.reap_idle_adapters();
            handle.reaper_tick()
        })
        .await
        {
            Ok(Ok(tick)) => {
                report.leases_reaped += tick.leases_reaped;
                report.sgp_txs_aborted += tick.sgp_txs_aborted;
                report.live_leases += tick.live_leases;
            }
            Ok(Err(e)) => eprintln!("sace-server: lease reaper pass failed for `{repo_id}`: {e}"),
            Err(e) => eprintln!("sace-server: lease reaper task failed for `{repo_id}`: {e}"),
        }
    }
    let as_u64 = |n: usize| u64::try_from(n).unwrap_or(u64::MAX);
    state.metrics.leases_reaped_total.fetch_add(
        as_u64(report.leases_reaped),
        std::sync::atomic::Ordering::Relaxed,
    );
    metrics::ServerMetrics::set(&state.metrics.active_txs_gauge, as_u64(report.live_leases));
    report
}

#[derive(Clone)]
struct RequestLayerState {
    app: AppState,
    limiter: Option<Arc<metrics::AgentRateLimiter>>,
    clock: Arc<dyn sace_engine::Clock>,
}

/// Count every HTTP request (`sace_requests_total`) and enforce the per-agent token bucket
/// when `ServerConfig::rate_limit_per_sec > 0`.
async fn count_and_rate_limit(
    axum::extract::State(layer): axum::extract::State<RequestLayerState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    metrics::ServerMetrics::inc(&layer.app.metrics.requests_total);
    let tracked_repo = tracked_client_repo(request.method(), request.uri().path());
    let claims = if layer.limiter.is_some() || tracked_repo.is_some() {
        request
            .headers()
            .get(http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|raw| raw.strip_prefix("Bearer ").map(str::trim))
            .and_then(|token| layer.app.auth.verify_bearer(token).ok())
    } else {
        None
    };
    if let Some(limiter) = &layer.limiter
        && let Some(claims) = &claims
        && let Err(retry_after) = limiter.check_allow(&claims.agent_id, layer.clock.now_ms())
    {
        metrics::ServerMetrics::inc(&layer.app.metrics.rate_limited_total);
        return metrics::rate_limit_response(retry_after);
    }
    if let Some(repo_id) = tracked_repo
        && let Some(claims) = &claims
        && claims.can_access(repo_id, auth::Role::Read)
    {
        let host = request
            .headers()
            .get(git_clone::CLIENT_HOST_HEADER)
            .and_then(|v| v.to_str().ok())
            .and_then(git_clone::sanitize_host);
        let ip = request
            .extensions()
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map(|info| git_clone::peer_label(info.0.ip()));
        layer.app.status.record_client(
            &claims.agent_id,
            repo_id,
            host,
            ip,
            layer.app.clock.now_ms(),
        );
    }
    next.run(request).await
}

/// The repo of an agent's write-side call (`POST` / `PUT` / `PATCH` / `DELETE` under
/// `/v1/repos/{repo}/...`, e.g. SGP, transactions, Git pull) whose caller machine the
/// status dashboard shows. Reads and the dashboard's own polls and streams are not tracked.
fn tracked_client_repo<'a>(method: &http::Method, path: &'a str) -> Option<&'a str> {
    if !matches!(
        *method,
        http::Method::POST | http::Method::PUT | http::Method::PATCH | http::Method::DELETE
    ) {
        return None;
    }
    let rest = path.strip_prefix("/v1/repos/")?;
    let (repo_id, tail) = rest.split_once('/')?;
    // `/v1/repos/uploads/...` is the streaming upload API, not a repo.
    (!repo_id.is_empty()
        && repo_id != "uploads"
        && !tail.is_empty()
        && registry::validate_repo_id(repo_id).is_ok())
    .then_some(repo_id)
}

#[cfg(feature = "hammer")]
pub mod hammer;

/// Background Git synchronization for registered repositories.
pub mod auto_sync;

pub mod cli;
mod test_gate_impact;
mod tls_pin;

pub use test_gate_impact::TestedImpact;

/// Content-addressed blob store for large / binary uploads (#177): local disk or S3.
pub mod blob_store;

/// Startup, periodic and shutdown cleanup for server scratch directories.
pub mod scratch_maintenance;

pub mod server_cli;

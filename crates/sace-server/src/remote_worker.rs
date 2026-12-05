//! Horizontal stateless compiler / test worker protocol (issue #102).
//!
//! A `sace-server serve --worker-mode` process is a STATELESS validator: it holds no repo, no
//! store and no transaction, only a warm [`LanguageAdapter`] and a bearer token. The coordinator
//! ships every Phase 1 validation as one versioned JSON request carrying the overlay snapshot
//! slice to check (`Snapshot`), the symbols to check, the touched containers, the soundness mode,
//! the toolchain `generation` and a `dispatch_id`:
//!
//! - `POST /v1/worker/validate` ([`ValidateWorkerRequest`] -> [`ValidateWorkerResponse`]);
//! - `GET /v1/worker/health` ([`WorkerHealthResponse`]).
//!
//! [`RemoteWorkerPool`] is the coordinator's HTTP/1.1 client (workspace `hyper`) and
//! [`RemoteCompilerAdapter`] plugs it into a compiler-pool slot: every `validate_scoped` goes to a
//! worker, everything else stays on the local adapter. The pool ALWAYS FAILS CLOSED: a connection
//! error, timeout, non-200 status, malformed body, protocol-version / dispatch-id / generation
//! mismatch yields a [`crate::group_commit::VALIDATOR_UNAVAILABLE_SYMBOL_ID`] diagnostic, never a
//! green verdict (and the group committer answers it `Unavailable` instead of bisecting).

use crate::group_commit::VALIDATOR_UNAVAILABLE_SYMBOL_ID;
use crate::registry::RegistryError;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use http::{HeaderMap, Method, StatusCode, header};
use http_body_util::{BodyExt, Full};
use sace_engine::{
    CompatClass, ContainerMoveRequest, LanguageAdapter, MovePlan, ParsedSymbol, SoundnessMode,
    SplicePolicy, SymbolAnalysis,
};
use sace_model::{
    AdapterAdvisory, ContainerId, Contract, DependencyEdge, Diagnostic, ProjectedContainer,
    Snapshot, SymbolId, SymbolVersion,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

/// Wire protocol version; a request or response of any other version is refused.
pub const WORKER_PROTOCOL_VERSION: u32 = 1;

/// `POST`: validate one overlay snapshot slice.
pub const VALIDATE_PATH: &str = "/v1/worker/validate";

/// `GET`: worker readiness, language, soundness mode and generation.
pub const HEALTH_PATH: &str = "/v1/worker/health";

/// Largest accepted validate body (a snapshot slice; axum's 2 MiB default is far too small).
pub const MAX_VALIDATE_BODY_BYTES: usize = 512 * 1024 * 1024;

/// Default per-dispatch timeout of [`RemoteWorkerPool`] (a cold type check can be slow).
pub const DEFAULT_REMOTE_WORKER_TIMEOUT_MS: u64 = 300_000;

/// One validation dispatched to a stateless worker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidateWorkerRequest {
    pub version: u32,
    /// Echoed by the response, so a reply can never be matched to the wrong request.
    pub dispatch_id: String,
    /// Toolchain / adapter generation the coordinator expects the worker to run.
    pub generation: u64,
    pub soundness_mode: SoundnessMode,
    /// Containers of the checked symbols (the closure the slice was cut for).
    pub touched_containers: BTreeSet<ContainerId>,
    /// Symbols `validate_scoped` must check.
    pub to_check: BTreeSet<SymbolId>,
    /// The overlay snapshot (slice) to validate against.
    pub snapshot: Snapshot,
}

/// A worker's verdict on one [`ValidateWorkerRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidateWorkerResponse {
    pub version: u32,
    pub dispatch_id: String,
    /// The generation the worker actually ran.
    pub generation: u64,
    /// `true` iff `validate_scoped` passed (then `diagnostics` is empty).
    pub ok: bool,
    #[serde(default)]
    pub diagnostics: Vec<Diagnostic>,
}

/// `GET /v1/worker/health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerHealthResponse {
    pub version: u32,
    pub generation: u64,
    pub language: String,
    pub soundness_mode: SoundnessMode,
    pub ready: bool,
}

/// Errors configuring a [`RemoteWorkerPool`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RemoteWorkerError {
    #[error("invalid remote worker url `{url}`: {reason}")]
    InvalidUrl { url: String, reason: String },
    #[error("no remote workers configured")]
    NoWorkers,
    #[error("remote worker bearer token must not be empty")]
    EmptyToken,
    #[error("remote worker client runtime: {0}")]
    Runtime(String),
}

/// The fail-closed verdict: one [`VALIDATOR_UNAVAILABLE_SYMBOL_ID`] diagnostic.
fn unavailable(reason: &str) -> Vec<Diagnostic> {
    vec![Diagnostic {
        symbol_id: VALIDATOR_UNAVAILABLE_SYMBOL_ID.into(),
        line: 0,
        message: format!("remote compiler worker unavailable: {reason}"),
        suggestion: Some("retry once a remote worker is healthy".into()),
    }]
}

/// Constant-time token comparison (no early exit on the first differing byte).
fn token_matches(expected: &str, presented: &str) -> bool {
    let (a, b) = (expected.as_bytes(), presented.as_bytes());
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(x ^ y);
    }
    !expected.is_empty() && diff == 0
}

/// `host:port` of an `http://host:port` worker URL. `https://` is refused: the worker client
/// speaks plain HTTP/1.1 (terminate TLS in front of the worker on an untrusted network).
fn parse_endpoint(url: &str) -> Result<String, RemoteWorkerError> {
    let invalid = |reason: &str| RemoteWorkerError::InvalidUrl {
        url: url.to_string(),
        reason: reason.to_string(),
    };
    let trimmed = url.trim().trim_end_matches('/');
    let Some(authority) = trimmed.strip_prefix("http://") else {
        return Err(invalid("expected http://host:port"));
    };
    if authority.is_empty() || authority.contains('/') || !authority.contains(':') {
        return Err(invalid("expected http://host:port"));
    }
    Ok(authority.to_string())
}

/// One HTTP/1.1 exchange with a worker (`Connection: close`: workers are stateless).
async fn exchange(
    authority: String,
    method: Method,
    path: &'static str,
    token: String,
    body: Vec<u8>,
) -> Result<(StatusCode, Bytes), String> {
    let stream = tokio::net::TcpStream::connect(authority.as_str())
        .await
        .map_err(|e| format!("connect: {e}"))?;
    let mut sender = crate::http_client::handshake_http1(stream)
        .await
        .map_err(|e| format!("handshake: {e}"))?;
    let request = http::Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, authority.as_str())
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONNECTION, "close")
        .body(Full::new(Bytes::from(body)))
        .map_err(|e| format!("request: {e}"))?;
    let response = sender
        .send_request(request)
        .await
        .map_err(|e| format!("send: {e}"))?;
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .map_err(|e| format!("read body: {e}"))?
        .to_bytes();
    Ok((status, bytes))
}

/// The coordinator's client for a set of stateless workers (round-robin, fail-closed).
///
/// It owns a small dedicated Tokio runtime, so [`Self::validate`] may be called from ANY thread
/// (a pooled `spawn_blocking` worker, an inline `run_inline` job under `block_on`, or a plain
/// thread): the exchange is spawned onto that runtime and awaited through a std channel with a
/// hard timeout, never with a nested `block_on`.
pub struct RemoteWorkerPool {
    endpoints: Vec<String>,
    token: String,
    generation: u64,
    timeout: Duration,
    next: AtomicUsize,
    dispatches: AtomicU64,
    runtime: Option<tokio::runtime::Runtime>,
}

impl fmt::Debug for RemoteWorkerPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteWorkerPool")
            .field("endpoints", &self.endpoints)
            .field("generation", &self.generation)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl Drop for RemoteWorkerPool {
    /// Never blocks: dropping a runtime inside an async context would panic.
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

impl RemoteWorkerPool {
    /// A pool over `urls` (`http://host:port`, at least one) authenticating with `token`, expecting
    /// workers at toolchain `generation`, failing closed after `timeout` per dispatch.
    pub fn new(
        urls: &[String],
        token: impl Into<String>,
        generation: u64,
        timeout: Duration,
    ) -> Result<Self, RemoteWorkerError> {
        let endpoints = urls
            .iter()
            .map(|u| parse_endpoint(u))
            .collect::<Result<Vec<_>, _>>()?;
        if endpoints.is_empty() {
            return Err(RemoteWorkerError::NoWorkers);
        }
        let token = token.into();
        if token.is_empty() {
            return Err(RemoteWorkerError::EmptyToken);
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(32)
            .thread_name("sace-remote-worker-client")
            .enable_all()
            .build()
            .map_err(|e| RemoteWorkerError::Runtime(e.to_string()))?;
        Ok(Self {
            endpoints,
            token,
            generation,
            timeout,
            next: AtomicUsize::new(0),
            dispatches: AtomicU64::new(0),
            runtime: Some(runtime),
        })
    }

    /// `host:port` of every configured worker.
    pub fn endpoints(&self) -> &[String] {
        &self.endpoints
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// One blocking exchange with the next worker (round-robin), bounded by the timeout.
    fn call(
        &self,
        method: Method,
        path: &'static str,
        body: Vec<u8>,
    ) -> Result<(StatusCode, Bytes), String> {
        let runtime = self
            .runtime
            .as_ref()
            .ok_or_else(|| "client runtime is shut down".to_string())?;
        let index = self.next.fetch_add(1, Ordering::Relaxed) % self.endpoints.len().max(1);
        let endpoint = self
            .endpoints
            .get(index)
            .cloned()
            .ok_or_else(|| "no remote workers configured".to_string())?;
        let timeout = self.timeout;
        let exchange = exchange(endpoint.clone(), method, path, self.token.clone(), body);
        let (reply, outcome) = std::sync::mpsc::sync_channel(1);
        runtime.spawn(async move {
            let result = match tokio::time::timeout(timeout, exchange).await {
                Ok(result) => result,
                Err(_) => Err(format!("timed out after {} ms", timeout.as_millis())),
            };
            reply.send(result).ok();
        });
        match outcome.recv_timeout(timeout.saturating_add(Duration::from_secs(1))) {
            Ok(result) => result.map_err(|e| format!("{endpoint}: {e}")),
            Err(_) => Err(format!(
                "{endpoint}: no answer within {} ms",
                timeout.as_millis()
            )),
        }
    }

    /// `GET /v1/worker/health` of the next worker; any mismatch is an error.
    pub fn health(&self) -> Result<WorkerHealthResponse, String> {
        let (status, bytes) = self.call(Method::GET, HEALTH_PATH, Vec::new())?;
        if status != StatusCode::OK {
            return Err(format!("health returned {status}"));
        }
        let health: WorkerHealthResponse =
            serde_json::from_slice(&bytes).map_err(|e| format!("malformed health: {e}"))?;
        if health.version != WORKER_PROTOCOL_VERSION || health.generation != self.generation {
            return Err(format!(
                "worker speaks protocol {} at generation {}, expected {WORKER_PROTOCOL_VERSION} at {}",
                health.version, health.generation, self.generation
            ));
        }
        Ok(health)
    }

    /// Remote `validate_scoped` of `to_check` over `snapshot`. FAILS CLOSED: anything but a
    /// well-formed 200 reply to THIS dispatch at THIS generation is an unavailable verdict.
    pub fn validate(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
        soundness_mode: SoundnessMode,
    ) -> Result<(), Vec<Diagnostic>> {
        let dispatch_id = format!(
            "dispatch-{}-{}",
            self.generation,
            self.dispatches.fetch_add(1, Ordering::Relaxed)
        );
        let request = ValidateWorkerRequest {
            version: WORKER_PROTOCOL_VERSION,
            dispatch_id: dispatch_id.clone(),
            generation: self.generation,
            soundness_mode,
            touched_containers: to_check
                .iter()
                .filter_map(|id| snapshot.symbols.get(id).map(|sv| sv.container_id.clone()))
                .collect(),
            to_check: to_check.clone(),
            snapshot: snapshot.clone(),
        };
        let body = serde_json::to_vec(&request)
            .map_err(|e| unavailable(&format!("encode request: {e}")))?;
        let (status, bytes) = self
            .call(Method::POST, VALIDATE_PATH, body)
            .map_err(|e| unavailable(&e))?;
        if status != StatusCode::OK {
            let detail = String::from_utf8_lossy(&bytes);
            return Err(unavailable(&format!("worker returned {status}: {detail}")));
        }
        let reply: ValidateWorkerResponse = serde_json::from_slice(&bytes)
            .map_err(|e| unavailable(&format!("malformed reply: {e}")))?;
        if reply.version != WORKER_PROTOCOL_VERSION
            || reply.dispatch_id != dispatch_id
            || reply.generation != self.generation
        {
            return Err(unavailable(&format!(
                "reply (protocol {}, dispatch {}, generation {}) does not answer dispatch {dispatch_id} at generation {}",
                reply.version, reply.dispatch_id, reply.generation, self.generation
            )));
        }
        match (reply.ok, reply.diagnostics.is_empty()) {
            (true, true) => Ok(()),
            (false, false) => Err(reply.diagnostics),
            _ => Err(unavailable("inconsistent verdict (ok flag vs diagnostics)")),
        }
    }
}

/// A compiler-pool slot whose `validate_scoped` runs on a remote stateless worker; every other
/// adapter call (analysis, projection, impact, parsing, ...) stays on the local adapter.
pub struct RemoteCompilerAdapter {
    local: Arc<dyn LanguageAdapter>,
    pool: Arc<RemoteWorkerPool>,
}

impl RemoteCompilerAdapter {
    pub fn new(local: Arc<dyn LanguageAdapter>, pool: Arc<RemoteWorkerPool>) -> Self {
        Self { local, pool }
    }
}

impl fmt::Debug for RemoteCompilerAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteCompilerAdapter")
            .field("language", &self.local.language())
            .field("pool", &self.pool)
            .finish()
    }
}

impl LanguageAdapter for RemoteCompilerAdapter {
    fn is_wildcard_import_line(&self, language: &str, line: &str) -> bool {
        self.local.is_wildcard_import_line(language, line)
    }

    fn language(&self) -> &str {
        self.local.language()
    }
    fn soundness_mode(&self) -> SoundnessMode {
        self.local.soundness_mode()
    }
    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        self.local.compute_derived_writes(snapshot, writes)
    }
    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        self.local.classify_compat(old, new)
    }
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        self.local.impacted(snapshot, target)
    }
    fn validation_auxiliary_files(&self) -> Vec<String> {
        self.local.validation_auxiliary_files()
    }
    fn known_validation_auxiliary_files(&self) -> Vec<String> {
        self.local.known_validation_auxiliary_files()
    }
    fn validation_referenced_paths(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> BTreeSet<String> {
        self.local.validation_referenced_paths(snapshot, to_check)
    }
    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.pool
            .validate(overlay_snapshot, to_check, self.local.soundness_mode())
    }
    /// The remote validation protocol carries no hints, so a hinted check runs the full remote
    /// validation: hints only ever narrow a check, and ignoring them is fail-closed.
    fn validate_scoped_with_hints(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
        _hints: sace_engine::ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        self.validate_scoped(overlay_snapshot, to_check)
    }
    fn advisories_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Vec<AdapterAdvisory> {
        self.local.advisories_scoped(overlay_snapshot, to_check)
    }
    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        self.local.project_container(snapshot, container_id)
    }
    fn splice_policy(&self, language: &str) -> SplicePolicy {
        self.local.splice_policy(language)
    }
    fn analyze_symbol(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        self.local.analyze_symbol(overlay_snapshot, symbol)
    }
    fn analyze_symbol_with_doc(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        self.local.analyze_symbol_with_doc(overlay_snapshot, symbol)
    }
    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        self.local.parse_symbol(body)
    }
    fn parse_symbol_in_language(&self, language: &str, body: &str) -> Result<ParsedSymbol, String> {
        self.local.parse_symbol_in_language(language, body)
    }
    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        self.local.import_repo(repo_root)
    }
    fn language_for_path(&self, path: &str) -> Option<String> {
        self.local.language_for_path(path)
    }
    fn finalize_contract(&self, symbol: &SymbolVersion, contract: &Contract) -> Contract {
        self.local.finalize_contract(symbol, contract)
    }
    fn analysis_seed_patterns(&self, symbol: &SymbolVersion) -> Vec<String> {
        self.local.analysis_seed_patterns(symbol)
    }
    fn local_analysis(
        &self,
        symbol: &SymbolVersion,
        container: &sace_model::Container,
    ) -> Option<sace_engine::LocalAnalysis> {
        self.local.local_analysis(symbol, container)
    }
    fn module_requests(&self, symbol: &SymbolVersion) -> Vec<String> {
        self.local.module_requests(symbol)
    }
    fn link_partial_import(
        &self,
        context: &Snapshot,
        partial: &mut Snapshot,
    ) -> Result<(), String> {
        self.local.link_partial_import(context, partial)
    }

    fn link_partial_import_at(
        &self,
        context: &Snapshot,
        partial: &mut Snapshot,
        repo_root: Option<&Path>,
    ) -> Result<(), String> {
        self.local
            .link_partial_import_at(context, partial, repo_root)
    }
    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        self.local.import_files(repo_root, rel_paths)
    }
    fn plan_move_containers(
        &self,
        snapshot: &Snapshot,
        moves: &[ContainerMoveRequest],
    ) -> Result<MovePlan, String> {
        self.local.plan_move_containers(snapshot, moves)
    }
    fn rename_symbol_body(
        &self,
        language: &str,
        body: &str,
        old_name: &str,
        new_name: &str,
        is_definition: bool,
    ) -> Result<(String, usize), String> {
        self.local
            .rename_symbol_body(language, body, old_name, new_name, is_definition)
    }

    // Parsing and source conventions are pure local work: like every other non-validation call
    // they stay on the warm local adapter, so the remote-worker RPC needs no new method.
    fn parse_in_memory(
        &self,
        path: &str,
        content: &str,
    ) -> Result<Snapshot, sace_engine::InMemoryParseError> {
        self.local.parse_in_memory(path, content)
    }

    fn is_public(&self, symbol: &SymbolVersion) -> bool {
        self.local.is_public(symbol)
    }

    fn is_test(&self, symbol: &SymbolVersion) -> bool {
        self.local.is_test(symbol)
    }

    fn skipped_test_markers(&self, symbol: &SymbolVersion) -> usize {
        self.local.skipped_test_markers(symbol)
    }

    fn has_skipped_test(&self, symbol: &SymbolVersion) -> bool {
        self.local.has_skipped_test(symbol)
    }

    fn test_probe_markers(&self) -> Vec<String> {
        self.local.test_probe_markers()
    }
}

/// State of a `--worker-mode` process: its warm adapter, bearer token and generation.
#[derive(Clone)]
pub struct WorkerState {
    adapter: Arc<dyn LanguageAdapter>,
    token: Arc<str>,
    generation: u64,
}

impl fmt::Debug for WorkerState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerState")
            .field("language", &self.adapter.language())
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl WorkerState {
    /// A worker validating with `adapter`, accepting only `Bearer <token>` (an empty token
    /// accepts nothing) and only requests for `generation`.
    pub fn new(adapter: Arc<dyn LanguageAdapter>, token: &str, generation: u64) -> Self {
        Self {
            adapter,
            token: Arc::from(token),
            generation,
        }
    }

    fn authorized(&self, headers: &HeaderMap) -> bool {
        headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|raw| raw.strip_prefix("Bearer "))
            .is_some_and(|presented| token_matches(&self.token, presented.trim()))
    }
}

fn error_response(status: StatusCode, message: &str) -> Response {
    (
        status,
        axum::Json(serde_json::json!({ "ok": false, "error": message })),
    )
        .into_response()
}

/// `POST /v1/worker/validate`: 401 without the bearer token, 400 on a malformed / wrong-version
/// request, 409 on a generation or soundness-mode mismatch, else 200 with the verdict.
async fn validate_handler(
    State(state): State<WorkerState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !state.authorized(&headers) {
        return error_response(StatusCode::UNAUTHORIZED, "missing or invalid bearer token");
    }
    let request: ValidateWorkerRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(e) => {
            return error_response(StatusCode::BAD_REQUEST, &format!("malformed request: {e}"));
        }
    };
    if request.version != WORKER_PROTOCOL_VERSION {
        return error_response(StatusCode::BAD_REQUEST, "unsupported protocol version");
    }
    if request.generation != state.generation {
        return error_response(
            StatusCode::CONFLICT,
            &format!(
                "stale generation: worker runs {}, request expects {}",
                state.generation, request.generation
            ),
        );
    }
    if request.soundness_mode != state.adapter.soundness_mode() {
        return error_response(StatusCode::CONFLICT, "soundness mode mismatch");
    }
    let adapter = Arc::clone(&state.adapter);
    let dispatch_id = request.dispatch_id.clone();
    let verdict = tokio::task::spawn_blocking(move || {
        adapter.validate_scoped(&request.snapshot, &request.to_check)
    })
    .await;
    let (ok, diagnostics) = match verdict {
        Ok(Ok(())) => (true, Vec::new()),
        Ok(Err(diagnostics)) => (false, diagnostics),
        Err(e) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("validator failed: {e}"),
            );
        }
    };
    axum::Json(ValidateWorkerResponse {
        version: WORKER_PROTOCOL_VERSION,
        dispatch_id,
        generation: state.generation,
        ok,
        diagnostics,
    })
    .into_response()
}

/// `GET /v1/worker/health` (bearer-authenticated).
async fn health_handler(State(state): State<WorkerState>, headers: HeaderMap) -> Response {
    if !state.authorized(&headers) {
        return error_response(StatusCode::UNAUTHORIZED, "missing or invalid bearer token");
    }
    axum::Json(WorkerHealthResponse {
        version: WORKER_PROTOCOL_VERSION,
        generation: state.generation,
        language: state.adapter.language().to_string(),
        soundness_mode: state.adapter.soundness_mode(),
        ready: true,
    })
    .into_response()
}

/// The worker's whole HTTP surface (`serve --worker-mode`).
pub fn routes(state: WorkerState) -> Router {
    Router::new()
        .route(VALIDATE_PATH, post(validate_handler))
        .route(HEALTH_PATH, get(health_handler))
        .layer(DefaultBodyLimit::max(MAX_VALIDATE_BODY_BYTES))
        .with_state(state)
}

/// The warm adapter a `--worker-mode` process validates with: the same polyglot router the
/// registry spawns for a repo, every stdio sidecar probed before the worker reports ready.
pub fn spawn_worker_adapter(
    adapters: &[(String, Vec<String>)],
    repo_root: Option<&Path>,
) -> Result<Arc<dyn LanguageAdapter>, RegistryError> {
    Ok(Arc::from(crate::registry::spawn_adapters_checked(
        adapters, repo_root, true,
    )?))
}

#[cfg(test)]
mod tests {
    use super::{
        RemoteCompilerAdapter, RemoteWorkerError, RemoteWorkerPool, WorkerState, routes,
        token_matches,
    };
    use crate::group_commit::is_validator_unavailable;
    use sace_engine::{CompatClass, LanguageAdapter, SoundnessMode};
    use sace_model::{
        Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
        SymbolVersion,
    };
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// A body `BAD` fails validation; counts the validations it ran.
    #[derive(Debug, Default)]
    struct Probe {
        validations: AtomicUsize,
    }

    impl LanguageAdapter for Probe {
        fn language(&self) -> &'static str {
            "test"
        }
        fn soundness_mode(&self) -> SoundnessMode {
            SoundnessMode::StaticSound
        }
        fn compute_derived_writes(
            &self,
            _snapshot: &Snapshot,
            _writes: &BTreeMap<SymbolId, SymbolVersion>,
        ) -> BTreeMap<SymbolId, SymbolVersion> {
            BTreeMap::new()
        }
        fn classify_compat(&self, _old: &Contract, _new: &Contract) -> CompatClass {
            CompatClass::Identical
        }
        fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
            BTreeSet::new()
        }
        fn validate_scoped(
            &self,
            overlay: &Snapshot,
            to_check: &BTreeSet<SymbolId>,
        ) -> Result<(), Vec<Diagnostic>> {
            self.validations.fetch_add(1, Ordering::SeqCst);
            let diags: Vec<Diagnostic> = to_check
                .iter()
                .filter(|id| overlay.symbols.get(*id).is_some_and(|sv| sv.body == "BAD"))
                .map(|id| Diagnostic {
                    symbol_id: id.clone(),
                    line: 1,
                    message: "syntax error".into(),
                    suggestion: None,
                })
                .collect();
            if diags.is_empty() { Ok(()) } else { Err(diags) }
        }
        fn project_container(
            &self,
            _snapshot: &Snapshot,
            _container_id: &ContainerId,
        ) -> Result<ProjectedContainer, String> {
            Err("unsupported".into())
        }
    }

    fn snapshot(body: &str) -> Snapshot {
        let mut sv = SymbolVersion {
            symbol_id: "f".into(),
            alive: true,
            language: "test".into(),
            kind: "function".into(),
            display_name: "f".into(),
            namespace: "value".into(),
            container_id: "lib".into(),
            parent_id: None,
            visibility: "pub".into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new("test", "fn()"),
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        let mut ctr = Container::new("lib", "test", "module", "lib.test", false);
        ctr.members = vec!["f".into()];
        ctr.rehash();
        Snapshot::from_maps(
            BTreeMap::from([("f".to_string(), sv)]),
            BTreeMap::from([("lib".to_string(), ctr)]),
        )
    }

    fn check_set() -> BTreeSet<SymbolId> {
        BTreeSet::from(["f".to_string()])
    }

    /// Run a blocking remote validation off the async runtime.
    async fn remote_validate(
        adapter: Arc<RemoteCompilerAdapter>,
        snap: Snapshot,
    ) -> Result<(), Vec<Diagnostic>> {
        tokio::task::spawn_blocking(move || adapter.validate_scoped(&snap, &check_set()))
            .await
            .unwrap()
    }

    fn pool(addr: &str, token: &str, generation: u64) -> Arc<RemoteWorkerPool> {
        Arc::new(
            RemoteWorkerPool::new(
                &[format!("http://{addr}")],
                token,
                generation,
                Duration::from_secs(5),
            )
            .unwrap(),
        )
    }

    #[test]
    fn worker_urls_tokens_and_pools_are_validated() {
        assert!(token_matches("secret", "secret"));
        assert!(!token_matches("secret", "secreT"));
        assert!(!token_matches("secret", "secret-longer"));
        assert!(!token_matches("", ""));
        let https = RemoteWorkerPool::new(
            &["https://worker:9000".to_string()],
            "t",
            1,
            Duration::from_secs(1),
        );
        assert!(matches!(https, Err(RemoteWorkerError::InvalidUrl { .. })));
        let none = RemoteWorkerPool::new(&[], "t", 1, Duration::from_secs(1));
        assert_eq!(none.unwrap_err(), RemoteWorkerError::NoWorkers);
        let empty = RemoteWorkerPool::new(
            &["http://127.0.0.1:1".to_string()],
            "",
            1,
            Duration::from_secs(1),
        );
        assert_eq!(empty.unwrap_err(), RemoteWorkerError::EmptyToken);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn remote_worker_routes_validate_over_http_and_fail_closed_on_shutdown() {
        let probe = Arc::new(Probe::default());
        let worker_adapter: Arc<dyn LanguageAdapter> = probe.clone();
        let app = routes(WorkerState::new(worker_adapter, "s3cret", 7));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(crate::tls::serve_http(listener, app, async move {
            stopped.await.ok();
        }));

        let local: Arc<dyn LanguageAdapter> = Arc::new(Probe::default());
        let good_pool = pool(&addr, "s3cret", 7);
        let remote = Arc::new(RemoteCompilerAdapter::new(
            Arc::clone(&local),
            Arc::clone(&good_pool),
        ));

        // Health: authenticated, right protocol and generation.
        let p = Arc::clone(&good_pool);
        let health = tokio::task::spawn_blocking(move || p.health())
            .await
            .unwrap()
            .unwrap();
        assert!(health.ready);
        assert_eq!(health.generation, 7);
        assert_eq!(health.language, "test");

        // Valid snapshot passes, invalid one fails with the worker's exact diagnostics.
        assert_eq!(
            remote_validate(Arc::clone(&remote), snapshot("ok")).await,
            Ok(())
        );
        let diags = remote_validate(Arc::clone(&remote), snapshot("BAD"))
            .await
            .unwrap_err();
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].symbol_id, "f");
        assert_eq!(diags[0].message, "syntax error");
        assert!(!is_validator_unavailable(&diags));
        assert_eq!(
            probe.validations.load(Ordering::SeqCst),
            2,
            "ran on the worker"
        );
        assert_eq!(remote.language(), "test", "non-validation calls stay local");

        // Wrong token (401) and stale generation (409) fail closed, never green.
        for bad_pool in [pool(&addr, "wrong", 7), pool(&addr, "s3cret", 6)] {
            let adapter = Arc::new(RemoteCompilerAdapter::new(Arc::clone(&local), bad_pool));
            let diags = remote_validate(adapter, snapshot("ok")).await.unwrap_err();
            assert!(is_validator_unavailable(&diags), "{diags:?}");
        }
        assert_eq!(
            probe.validations.load(Ordering::SeqCst),
            2,
            "refused before validating"
        );

        // Worker shut down: connection refused -> fail closed.
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let diags = remote_validate(Arc::clone(&remote), snapshot("ok"))
            .await
            .unwrap_err();
        assert!(is_validator_unavailable(&diags), "{diags:?}");
        assert!(diags[0].message.contains("unavailable"), "{diags:?}");
    }
}

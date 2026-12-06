//! Direct HTTP SGP transport (`POST /v1/sgp` and `POST /v1/repos/{repo}/sgp`).
//!
//! Accepts SGP pipeline JSON directly over HTTP with `Authorization: Bearer <token>`, optional
//! `Idempotency-Key` (exact-once replay, crash-durable when backed by `SQLite`), optional
//! `X-Sace-Session` / `session_id` (for persistent `@sN` handle tables and `tx_id` ownership
//! scoped to `(repo_id, agent_id, session_id)`), and returns clean JSON with structured
//! error/backpressure payloads (`retry_after_ms`, `pressure_level`, `tx_alive`).
//!
//! Clients can start with a pipeline request and carry the `X-Sace-Session` header.

use crate::AppState;
use crate::auth::{AgentClaims, Role};
use crate::events::RepoEvent;
use crate::http_client::{
    IDEMPOTENCY_KEY_HEADER, SGP_CLIENT_HEADER, SGP_SERVER_VERSION_HEADER, SGP_SESSION_HEADER,
};
use crate::request_log::{self, RequestLog, RestErrorCode, log_wait};
use crate::telemetry::{MetricEvent, TelemetryLogger};
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::header::{AUTHORIZATION, RETRY_AFTER, WWW_AUTHENTICATE};
use axum::http::{HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json, Router, routing::post};
use sace_sgp::tool_registry::{ToolDescriptor, ToolRole};
use serde_json::{Map, Value, json};
use std::sync::Arc;

const MAX_IDEMPOTENCY_KEY_LEN: usize = 256;
const MAX_SESSION_KEY_LEN: usize = 128;
const DEFAULT_SESSION_KEY: &str = "default";

/// Canonical server-side session key scoping `(repo_id, agent_id, client_session_key)` so
/// `POST /v1/repos/{repo}/sgp` and REST `POST /v1/repos/{repo}/tx/{tx_id}/adopt` agree on the
/// exact session binding stored in `sgp_txs` and [`SgpSessionTable`].
#[must_use]
pub fn scoped_session_id(repo_id: &str, agent_id: &str, client_session_key: &str) -> String {
    format!("sgp:{repo_id}:{agent_id}:{client_session_key}")
}

/// Validate a client-provided session key (`1..=128` visible ASCII bytes).
pub fn validate_session_key(raw: &str) -> Result<String, String> {
    if raw.is_empty()
        || raw.len() > MAX_SESSION_KEY_LEN
        || !raw.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(format!(
            "session_id must be 1..={MAX_SESSION_KEY_LEN} visible ASCII bytes"
        ));
    }
    Ok(raw.to_owned())
}

/// Role needed to run internal SGP step `tool`.
#[must_use]
pub fn required_role(tool: &str) -> Role {
    match ToolDescriptor::of(tool).required_role {
        ToolRole::Read => Role::Read,
        ToolRole::Commit => Role::Commit,
        ToolRole::Admin => Role::Admin,
    }
}

/// Exactly-once retry header for SGP requests.
pub const IDEMPOTENCY_HEADER: &str = "idempotency-key";

/// Generation of SACE's direct SGP wire contract.
pub const SACE_PROTOCOL_VERSION: u64 = 1;

/// Transport/backend error codes used across SGP HTTP, REST, and scheduler admission.
pub mod rpc_code {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    pub const UNAUTHORIZED: i64 = -32001;
    pub const SESSION_NOT_FOUND: i64 = -32002;
    pub const FORBIDDEN: i64 = -32003;
    pub const REPO_NOT_FOUND: i64 = -32004;
    pub const IDEMPOTENCY_CONFLICT: i64 = -32009;
    /// The tx's durable lease expired (or was reaped / aborted): HTTP `410 Gone`.
    pub const LEASE_EXPIRED: i64 = -32010;
    /// The tx is mid-commit; retry once that commit finishes: HTTP `409 Conflict`.
    pub const TX_BUSY: i64 = -32011;
    /// The repo's compiler pool queue is full: HTTP `429` + `Retry-After`.
    pub const OVERLOADED: i64 = -32029;
    /// The authenticated caller or repository policy forbids the write.
    pub const POLICY_DENIED: i64 = -32030;
}

/// Internal structured error envelope produced by backend guards and scheduler admission.
pub(crate) fn rpc_error(id: Value, code: i64, message: impl Into<String>) -> Value {
    let mut msg = Map::new();
    msg.insert("jsonrpc".to_string(), Value::from("2.0"));
    msg.insert("id".to_string(), id);
    msg.insert(
        "error".to_string(),
        json!({ "code": code, "message": message.into() }),
    );
    Value::Object(msg)
}

/// Extract the `ToolResponse` (`{ok, warnings, result}`) from a backend tool reply.
pub(crate) fn tool_response(reply: &Value) -> Option<Value> {
    let text = reply
        .get("result")?
        .get("content")?
        .get(0)?
        .get("text")?
        .as_str()?;
    serde_json::from_str(text).ok()
}

/// Lifecycle state of a durable transaction binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxBindingState {
    /// Open or committing (caller may still use or retry it).
    Open,
    /// Committed or explicitly aborted.
    Closed,
    /// Lease expired / reaped: caller receives HTTP `410 Gone`.
    Expired,
}

/// Durable `(agent, session)` binding of transaction `tx_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxBinding {
    pub agent_id: String,
    pub session_id: String,
    pub ref_name: String,
    pub state: TxBindingState,
}

/// Outcome of claiming an `Idempotency-Key` for a new request.
#[derive(Debug)]
pub enum IdempotencyClaim {
    /// First use: execute, then record the reply.
    Fresh,
    /// Already executed with the same request: replay this reply.
    Replay(Value),
    /// The same key is executing right now (or crashed mid-flight).
    InFlight,
    /// The key was used for a different request.
    Mismatch,
    /// The durable log could not be read or written (the request is not executed).
    Unavailable(String),
}

/// A crash-durable `Idempotency-Key` log: a recorded reply survives a server restart, so a
/// retried `commit` is answered from it instead of executing twice.
pub trait IdempotencyLog: Send + Sync {
    /// Claim `key` of `agent_id` for a request with `fingerprint`.
    fn claim(&self, agent_id: &str, key: &str, fingerprint: &str) -> IdempotencyClaim;
    /// Record the final reply of a claimed key.
    fn finish(&self, agent_id: &str, key: &str, fingerprint: &str, reply: &Value);
    /// Drop a claim whose request produced no reply (so a retry executes).
    fn abandon(&self, agent_id: &str, key: &str, fingerprint: &str);
}

/// Executes SGP steps and canonical repository operations against ONE repository, e.g. a
/// registry `RepoHandle` wrapping its `SgpServer`, `ObjectStore`, and adapter.
pub trait SgpBackend: Send + Sync {
    /// Handle one operation request for warning-cursor session `session_key`.
    fn handle_jsonrpc(&self, session_key: &str, msg: &Value) -> Option<Value>;

    /// Dispatch with caller identity and grants supplied by the authenticated transport.
    fn handle_authenticated_jsonrpc(
        &self,
        session_key: &str,
        msg: &Value,
        _claims: &AgentClaims,
    ) -> Option<Value> {
        self.handle_jsonrpc(session_key, msg)
    }

    /// Durable `(agent, session)` binding of tx `tx_id`, consulted when the transport's RAM
    /// ownership cache misses (e.g. after a restart).
    fn tx_binding(&self, _tx_id: u64) -> Option<TxBinding> {
        None
    }

    /// Open txs durably bound to `session_id`.
    fn session_txs(&self, _session_id: &str) -> Vec<u64> {
        Vec::new()
    }

    /// The backend's crash-durable `Idempotency-Key` log.
    fn idempotency_log(&self) -> Option<&dyn IdempotencyLog> {
        None
    }

    /// Hosted dispatch may retain an owned backend for an admitted deferred test.
    fn handle_hosted_jsonrpc(
        self: Arc<Self>,
        session_key: &str,
        msg: &Value,
        claims: &AgentClaims,
    ) -> Option<Value> {
        self.handle_authenticated_jsonrpc(session_key, msg, claims)
    }
}

/// Activity of one verified SGP session, handed to [`SgpEnv::record_sgp_session`] for live-agent
/// display. Carries only the non-secret [`crate::session_token::session_tag`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SgpSessionSeen<'a> {
    pub repo_id: &'a str,
    /// Bearer-token identity.
    pub agent_id: &'a str,
    /// 12-hex SHA-256 prefix of the scoped session id.
    pub session_tag: &'a str,
    /// Sanitized `X-Sace-Client` label, when provided.
    pub client_name: Option<&'a str>,
    /// Validated `begin_tx` `agent_id` label naming this session; `None` for an ordinary call.
    pub tx_label: Option<&'a str>,
    pub now_ms: u64,
}

/// Environment needed by the direct SGP HTTP transport.
pub trait SgpEnv: Clone + Send + Sync + 'static {
    /// Claims of a valid, unrevoked Bearer token (`None` = 401).
    fn authenticate(&self, bearer_token: &str) -> Option<AgentClaims>;

    /// The repo's backend (`None` = 404). Called only after the repo ACL check passed.
    fn repo_backend(&self, repo_id: &str) -> Option<Arc<dyn SgpBackend>>;

    /// Same-branch presence for a transaction already authorized by the transport.
    fn active_tx_siblings(&self, _repo_id: &str, _tx_id: u64) -> Vec<Value> {
        Vec::new()
    }

    /// Fan a landed commit out to the repo's event subscribers.
    fn publish_commit(
        &self,
        _repo_id: &str,
        _commit_id: &str,
        _agent_id: &str,
        _changed_symbols: Vec<String>,
    ) -> bool {
        false
    }

    /// Clock for request-duration metrics (default: 0).
    fn now_ms(&self) -> u64 {
        0
    }

    /// Record one executed step/tool (`response` = its `ToolResponse`, if any) for metrics.
    fn record_tool(&self, _tool: &str, _response: Option<&Value>, _elapsed_ms: u64) {}

    /// A verified SGP session made a request (`tx_label: None`) or named itself through
    /// `begin_tx` (`tx_label: Some`): display-only live-agent tracking.
    fn record_sgp_session(&self, _seen: &SgpSessionSeen<'_>) {}

    /// Optional local workflow log for completed SGP calls.
    fn telemetry(&self) -> Option<&TelemetryLogger> {
        None
    }

    /// Default repository id for `POST /v1/sgp` when the caller omits `"repo"` / `?repo=`.
    /// Returns `Some(id)` only when unambiguous (e.g. a single registered repository).
    fn default_repo_id(&self) -> Option<String> {
        None
    }
}

impl SgpEnv for AppState {
    fn authenticate(&self, bearer_token: &str) -> Option<AgentClaims> {
        self.auth.verify_bearer(bearer_token).ok()
    }

    fn repo_backend(&self, repo_id: &str) -> Option<Arc<dyn SgpBackend>> {
        let handle: Arc<dyn SgpBackend> = self.registry.open_or_get(repo_id).ok()?;
        Some(handle)
    }

    fn active_tx_siblings(&self, repo_id: &str, tx_id: u64) -> Vec<Value> {
        self.registry
            .open_or_get(repo_id)
            .map(|handle| handle.active_tx_siblings(tx_id))
            .unwrap_or_default()
    }

    fn publish_commit(
        &self,
        repo_id: &str,
        commit_id: &str,
        agent_id: &str,
        changed_symbols: Vec<String>,
    ) -> bool {
        crate::metrics::ServerMetrics::inc(&self.metrics.commits_total);
        let host = self.status.client_machine(agent_id, repo_id);
        self.events.publish(
            repo_id,
            RepoEvent::commit(commit_id, agent_id, changed_symbols).with_host(host),
        );
        true
    }

    fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    fn record_tool(&self, tool: &str, response: Option<&Value>, elapsed_ms: u64) {
        use crate::metrics::ServerMetrics;
        let Some(response) = response else {
            return;
        };
        let ok = response.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let metrics = &self.metrics;
        if tool == "commit" {
            metrics.commit_duration_ms.observe_ms(elapsed_ms);
            if !ok {
                ServerMetrics::inc(&metrics.commits_failed_total);
                let result = response.get("result");
                let conflict = result
                    .and_then(|r| r.get("conflict"))
                    .and_then(Value::as_bool)
                    .unwrap_or_else(|| {
                        result
                            .and_then(|r| r.get("error"))
                            .and_then(Value::as_str)
                            .is_some_and(|e| e.to_ascii_lowercase().contains("conflict"))
                    });
                if conflict {
                    ServerMetrics::inc(&metrics.conflicts_total);
                }
            }
        } else if required_role(tool) == Role::Read {
            ServerMetrics::inc(&metrics.reads_total);
            metrics.read_duration_ms.observe_ms(elapsed_ms);
        } else if ok && ToolDescriptor::of(tool).is_tx_stage_tool {
            ServerMetrics::inc(&metrics.writes_total);
        }
    }

    fn record_sgp_session(&self, seen: &SgpSessionSeen<'_>) {
        self.status.record_session_client(seen);
    }

    fn telemetry(&self) -> Option<&TelemetryLogger> {
        self.telemetry.as_deref()
    }

    fn default_repo_id(&self) -> Option<String> {
        let repos = self.registry.list();
        (repos.len() == 1).then(|| repos[0].repo_id.clone())
    }
}

mod pipeline;
mod session;

#[cfg(test)]
mod tests;

pub use session::SgpSessionTable;

use pipeline::{
    SgpCallCtx, classify_sgp_response, execute_sgp_pipeline, prepare_sgp_request, session_seen,
};
use session::idempotency_fingerprint;
#[cfg(test)]
use session::{ClaimGuard, IdempotencyScope};

/// Mount `POST /v1/sgp` and `POST /v1/repos/{repo}/sgp` onto [`AppState`].
pub fn routes() -> Router<AppState> {
    router::<AppState>()
}

/// Generic router for any [`SgpEnv`] (production [`AppState`] or unit-test fakes).
pub fn router<E: SgpEnv>() -> Router<E> {
    router_with_table::<E>(Arc::new(SgpSessionTable::new()))
}

/// Generic router backed by an explicit [`SgpSessionTable`].
pub fn router_with_table<E: SgpEnv>(table: Arc<SgpSessionTable>) -> Router<E> {
    Router::new()
        .route("/v1/sgp", post(post_sgp_root::<E>))
        .route("/v1/repos/{repo}/sgp", post(post_sgp_repo::<E>))
        .layer(Extension(table))
}

async fn post_sgp_root<E: SgpEnv>(
    State(env): State<E>,
    Extension(table): Extension<Arc<SgpSessionTable>>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    handle_sgp(env, table, None, headers, uri, body).await
}

async fn post_sgp_repo<E: SgpEnv>(
    State(env): State<E>,
    Extension(table): Extension<Arc<SgpSessionTable>>,
    Path(repo_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    handle_sgp(env, table, Some(repo_id), headers, uri, body).await
}

fn sgp_error_response(
    status: StatusCode,
    code: &'static str,
    message: impl Into<String>,
    extra: Option<Map<String, Value>>,
) -> Response {
    let mut err = Map::new();
    err.insert("code".into(), json!(code));
    err.insert("message".into(), json!(message.into()));
    let mut retry_after_secs: Option<u64> = None;
    if let Some(fields) = extra {
        retry_after_secs = fields
            .get("retry_after_secs")
            .and_then(Value::as_u64)
            .or_else(|| {
                fields
                    .get("retry_after_ms")
                    .and_then(Value::as_u64)
                    .map(|ms| ms.div_ceil(1_000).max(1))
            });
        for (k, v) in fields {
            err.entry(k).or_insert(v);
        }
    }
    let body = json!({
        "ok": false,
        "error": Value::Object(err),
    });
    let mut resp = (status, Json(body)).into_response();
    resp.extensions_mut().insert(RestErrorCode(code));
    if status == StatusCode::UNAUTHORIZED {
        resp.headers_mut().insert(
            WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"sace\""),
        );
    }
    if matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
    ) && let Some(secs) = retry_after_secs
        && let Ok(val) = HeaderValue::from_str(&secs.to_string())
    {
        resp.headers_mut().insert(RETRY_AFTER, val);
    }
    if let Ok(ver) = HeaderValue::from_str(env!("CARGO_PKG_VERSION")) {
        resp.headers_mut().insert(SGP_SERVER_VERSION_HEADER, ver);
    }
    resp
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let token = raw.strip_prefix("Bearer ")?.trim();
    (!token.is_empty()).then_some(token)
}

fn parse_idempotency_key(headers: &HeaderMap) -> Result<Option<String>, Box<Response>> {
    let Some(raw) = headers.get(IDEMPOTENCY_KEY_HEADER) else {
        return Ok(None);
    };
    match raw.to_str() {
        Ok(key)
            if !key.is_empty()
                && key.len() <= MAX_IDEMPOTENCY_KEY_LEN
                && key.bytes().all(|b| b.is_ascii_graphic()) =>
        {
            Ok(Some(key.to_owned()))
        }
        _ => Err(Box::new(sgp_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("`Idempotency-Key` must be 1..={MAX_IDEMPOTENCY_KEY_LEN} visible ASCII bytes"),
            None,
        ))),
    }
}

fn parse_session_key(
    headers: &HeaderMap,
    body_session: Option<&str>,
) -> Result<String, Box<Response>> {
    let raw = match headers.get(SGP_SESSION_HEADER) {
        Some(value) => match value.to_str() {
            Ok(s) => Some(s),
            Err(_) => {
                return Err(Box::new(sgp_error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    format!(
                        "`{SGP_SESSION_HEADER}` must be 1..={MAX_SESSION_KEY_LEN} visible ASCII bytes"
                    ),
                    None,
                )));
            }
        },
        None => body_session,
    };
    let Some(key) = raw else {
        return Ok(DEFAULT_SESSION_KEY.to_owned());
    };
    validate_session_key(key).map_err(|msg| {
        Box::new(sgp_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            msg,
            None,
        ))
    })
}

fn query_repo(query: Option<&str>) -> Option<String> {
    query?.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == "repo" && !v.is_empty()).then(|| v.to_owned())
    })
}

async fn authorize<E: SgpEnv>(
    env: &E,
    headers: &HeaderMap,
    repo_id: &str,
) -> Result<(AgentClaims, Arc<dyn SgpBackend>), Box<Response>> {
    let Some(token) = bearer_token(headers) else {
        return Err(Box::new(sgp_error_response(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing `Authorization: Bearer <token>`",
            None,
        )));
    };
    let Some(claims) = env.authenticate(token) else {
        return Err(Box::new(sgp_error_response(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "invalid or revoked Bearer token",
            None,
        )));
    };
    if !claims.can_access(repo_id, Role::Read) {
        return Err(Box::new(sgp_error_response(
            StatusCode::FORBIDDEN,
            "forbidden",
            format!(
                "agent `{}` is not allowed on repo `{repo_id}`",
                claims.agent_id
            ),
            None,
        )));
    }
    let backend = {
        let env = env.clone();
        let started = request_log::now();
        let lookup_repo_id = repo_id.to_owned();
        let result = tokio::task::spawn_blocking(move || env.repo_backend(&lookup_repo_id)).await;
        log_wait(repo_id, "repo_open", started);
        result.map_err(|e| {
            Box::new(sgp_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                format!("repo open task failed: {e}"),
                None,
            ))
        })?
    };
    let Some(backend) = backend else {
        return Err(Box::new(sgp_error_response(
            StatusCode::NOT_FOUND,
            "repo_not_found",
            format!("unknown repo `{repo_id}`"),
            None,
        )));
    };
    Ok((claims, backend))
}

async fn handle_sgp<E: SgpEnv>(
    env: E,
    table: Arc<SgpSessionTable>,
    path_repo: Option<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let started = request_log::now();
    let request_bytes = body.len();
    let mut parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return sgp_error_response(
                StatusCode::BAD_REQUEST,
                "parse_error",
                format!("invalid JSON body: {e}"),
                None,
            );
        }
    };
    let Some(obj) = parsed.as_object_mut() else {
        return sgp_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "SGP request body must be a JSON object",
            None,
        );
    };

    let body_repo = match obj.remove("repo") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.is_empty() => Some(s),
        Some(_) => {
            return sgp_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "`repo` must be a non-empty string",
                None,
            );
        }
    };
    let body_session = match obj.remove("session_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s),
        Some(_) => {
            return sgp_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "`session_id` must be a string",
                None,
            );
        }
    };
    let body_client = match obj.remove("client_name") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s),
        Some(_) => {
            return sgp_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "`client_name` must be a string",
                None,
            );
        }
    };

    let repo_id = match path_repo {
        Some(repo) => {
            if let Some(ref b) = body_repo
                && b != &repo
            {
                return sgp_error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "`repo` in request body does not match URL path",
                    None,
                );
            }
            repo
        }
        None => match body_repo
            .or_else(|| query_repo(uri.query()))
            .or_else(|| env.default_repo_id())
        {
            Some(repo) => repo,
            None => {
                return sgp_error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    "specify `repo` in the request body, `?repo=<id>`, or call `POST /v1/repos/{repo}/sgp`",
                    None,
                );
            }
        },
    };

    let (claims, backend) = match authorize(&env, &headers, &repo_id).await {
        Ok(ok) => ok,
        Err(resp) => return *resp,
    };
    let idempotency_key = match parse_idempotency_key(&headers) {
        Ok(key) => key,
        Err(resp) => return *resp,
    };
    let client_session_key = match parse_session_key(&headers, body_session.as_deref()) {
        Ok(key) => key,
        Err(resp) => return *resp,
    };
    let client_name = headers
        .get(SGP_CLIENT_HEADER)
        .and_then(|v| v.to_str().ok())
        .or(body_client.as_deref())
        .and_then(crate::session_token::sanitize_client_name);

    let scoped_session_id = scoped_session_id(&repo_id, &claims.agent_id, &client_session_key);
    let session_tag = crate::session_token::session_tag(&scoped_session_id);

    let ctx = SgpCallCtx {
        env,
        claims,
        repo_id,
        client_session_key,
        scoped_session_id,
        session_tag,
        client_name,
        backend,
        table,
    };
    let mut initial_seen = session_seen(&ctx, None);
    initial_seen.now_ms = ctx.env.now_ms();
    ctx.env.record_sgp_session(&initial_seen);

    let fingerprint = idempotency_fingerprint(&ctx.claims, &body);
    let pipeline = parsed;

    let prep_ctx = ctx.clone();
    let prep_pipeline = pipeline.clone();
    let prep_key = idempotency_key.clone();
    let prep_fp = fingerprint.clone();
    let prepared = tokio::task::spawn_blocking(move || {
        prepare_sgp_request(&prep_ctx, &prep_pipeline, prep_key.as_deref(), &prep_fp)
    })
    .await;

    let claim = match prepared {
        Ok(Ok(claim)) => claim,
        Ok(Err(early)) => {
            log_sgp(&ctx.repo_id, early.status(), false, started);
            return with_sgp_headers(*early, &ctx.client_session_key, ctx.claims.role);
        }
        Err(e) => {
            let resp = sgp_error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                format!("sgp prepare task failed: {e}"),
                None,
            );
            log_sgp(&ctx.repo_id, resp.status(), false, started);
            return with_sgp_headers(resp, &ctx.client_session_key, ctx.claims.role);
        }
    };

    let metric = ctx.env.telemetry().map(|_| {
        let mut event = MetricEvent::start(
            ctx.env.now_ms(),
            &ctx.repo_id,
            &ctx.scoped_session_id,
            &ctx.claims.agent_id,
            &json!({ "name": "sgp", "arguments": pipeline }),
            request_bytes,
        );
        event.client_name.clone_from(&ctx.client_name);
        event.tool_profile = Some("sgp".to_owned());
        event
    });
    let started_ms = ctx.env.now_ms();

    let run_ctx = ctx.clone();
    let outcome = tokio::spawn(async move {
        let exec_ctx = run_ctx.clone();
        let exec_pipeline = pipeline.clone();
        let response =
            tokio::task::spawn_blocking(move || execute_sgp_pipeline(&exec_ctx, &exec_pipeline))
                .await;

        let (status, body_val, retry_after_secs, tool_error, is_transient) = match response {
            Ok(resp) => classify_sgp_response(&run_ctx, &pipeline, &resp),
            Err(e) => {
                let err = json!({
                    "ok": false,
                    "error": {
                        "code": "internal_error",
                        "message": format!("sgp execution task failed: {e}"),
                    }
                });
                (StatusCode::INTERNAL_SERVER_ERROR, err, None, true, true)
            }
        };

        let elapsed_ms = run_ctx.env.now_ms().saturating_sub(started_ms);
        run_ctx.env.record_tool("sgp", Some(&body_val), elapsed_ms);
        if let Some(event) = metric
            && let Some(logger) = run_ctx.env.telemetry()
        {
            record_sgp_telemetry(logger, event, &body_val, run_ctx.env.now_ms());
        }

        if let Some(claim) = claim {
            let settle_body = body_val.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if is_transient {
                    claim.abandon();
                } else {
                    claim.finish(status, &settle_body);
                }
            })
            .await;
        }

        (status, body_val, retry_after_secs, tool_error)
    })
    .await;

    let (status, body_val, retry_after_secs, tool_error) = match outcome {
        Ok(res) => res,
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            json!({
                "ok": false,
                "error": {
                    "code": "internal_error",
                    "message": format!("sgp worker failed: {e}"),
                }
            }),
            None,
            true,
        ),
    };

    log_sgp(&ctx.repo_id, status, tool_error, started);
    let mut resp = (status, Json(body_val)).into_response();
    if matches!(
        status,
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
    ) && let Some(secs) = retry_after_secs
        && let Ok(val) = HeaderValue::from_str(&secs.to_string())
    {
        resp.headers_mut().insert(RETRY_AFTER, val);
    }
    with_sgp_headers(resp, &ctx.client_session_key, ctx.claims.role)
}

fn with_sgp_headers(mut resp: Response, client_session_key: &str, role: Role) -> Response {
    if let Ok(val) = HeaderValue::from_str(client_session_key) {
        resp.headers_mut().insert(SGP_SESSION_HEADER, val);
    }
    let role_str = match role {
        Role::Read => "read",
        Role::Commit => "commit",
        Role::Admin => "admin",
    };
    resp.headers_mut().insert(
        crate::http_client::SGP_ROLE_HEADER,
        HeaderValue::from_static(role_str),
    );
    if let Ok(ver) = HeaderValue::from_str(env!("CARGO_PKG_VERSION")) {
        resp.headers_mut().insert(SGP_SERVER_VERSION_HEADER, ver);
    }
    resp
}

fn log_sgp(repo_id: &str, status: StatusCode, tool_error: bool, started: std::time::Instant) {
    RequestLog {
        transport: "sgp",
        method: "POST",
        tool: Some("sgp"),
        repo: Some(repo_id),
        status,
        error: None,
        rest_error: None,
        tool_error,
    }
    .finish(started);
}

fn record_sgp_telemetry(
    logger: &TelemetryLogger,
    event: MetricEvent,
    response: &Value,
    now_ms: u64,
) {
    logger.record(event.finish(response, Some(response), now_ms));
}

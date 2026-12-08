use crate::auth::AgentClaims;
use crate::git_clone::GitToken;
use crate::registry::{AddAdaptersOutcome, AddAdaptersRequest};
use crate::repo_backend::{AdoptedTxResult, ImportSummary, ImportTracker, TxInspect, TxSummary};
use crate::tx_store::DurableTxMeta;
use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

use super::git::{GitPullParams, GitStatus};
use super::handlers::import_unsupported;

/// Structured REST failure rendered as `{ "ok": false, "error": { "code", "message" } }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestError {
    pub status: StatusCode,
    pub code: &'static str,
    pub message: String,
    /// Extra structured fields merged into the `error` object (e.g. `path` / `reason` of a
    /// `422 promotion_failed`).
    pub detail: Option<serde_json::Map<String, Value>>,
}

impl RestError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            detail: None,
        }
    }

    /// Attach structured fields to the `error` object.
    pub fn with_detail(mut self, detail: serde_json::Map<String, Value>) -> Self {
        self.detail = Some(detail);
        self
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", message)
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    pub(super) fn policy_denied(error: &Value) -> Option<Self> {
        (error.get("code")?.as_i64()? == crate::sgp_http::rpc_code::POLICY_DENIED).then(|| {
            let message = error["message"]
                .as_str()
                .unwrap_or("write denied by policy");
            let mut refusal = Self::new(StatusCode::FORBIDDEN, "POLICY_DENIED", message);
            if let Some(details) = error["data"].as_object() {
                refusal = refusal.with_detail(details.clone());
            }
            refusal
        })
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "conflict", message)
    }

    /// `410 Gone`: the transaction lease expired and the tx was (or will be) reaped.
    pub fn lease_expired(message: impl Into<String>) -> Self {
        Self::new(StatusCode::GONE, "lease_expired", message)
    }

    pub fn rate_limited(message: impl Into<String>) -> Self {
        Self::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", message)
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "unavailable", message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", message)
    }

    /// Map a numeric status reported by a peer module (e.g. `TxStoreError::http_status`).
    pub fn from_status(status: u16, message: impl Into<String>) -> Self {
        match status {
            400 => Self::bad_request(message),
            401 => Self::unauthorized(message),
            403 => Self::forbidden(message),
            404 => Self::not_found(message),
            409 => Self::conflict(message),
            410 => Self::lease_expired(message),
            422 => Self::new(StatusCode::UNPROCESSABLE_ENTITY, "unprocessable", message),
            429 => Self::rate_limited(message),
            503 => Self::unavailable(message),
            _ => Self::internal(message),
        }
    }

    /// Map a SACE SGP tool error string onto the closest HTTP status.
    pub fn from_tool_error(message: &str) -> Self {
        let lower = message.to_ascii_lowercase();
        if lower.contains("storage error") {
            Self::internal(message)
        } else if lower.contains("not found") {
            Self::not_found(message)
        } else if lower.contains("conflict") || lower.contains("collision") {
            Self::conflict(message)
        } else if lower.contains("expired") {
            Self::lease_expired(message)
        } else {
            Self::new(StatusCode::BAD_REQUEST, "tool_error", message)
        }
    }
}

impl IntoResponse for RestError {
    fn into_response(self) -> Response {
        let mut error = serde_json::Map::new();
        if let Some(detail) = self.detail {
            error.extend(detail);
        }
        error.insert("code".into(), Value::from(self.code));
        error.insert("message".into(), Value::String(self.message));
        let body = json!({ "ok": false, "error": error });
        let mut response = (self.status, Json(body)).into_response();
        response
            .extensions_mut()
            .insert(crate::request_log::RestErrorCode(self.code));
        if self.status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

pub(super) type RestResult = Result<Response, RestError>;

/// Health counters reported by `GET /readyz`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Readiness {
    pub repo_count: usize,
    pub token_count: usize,
}

/// One registered repository as exposed over REST.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepoSummary {
    pub repo_id: String,
    pub db_path: String,
    pub repo_root: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_sync: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub import_manifest: Option<crate::import_manifest::ImportManifest>,
}

/// `POST /v1/repos` body.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisterRepoRequest {
    pub repo_id: String,
    pub db_path: Option<PathBuf>,
    pub repo_root: Option<PathBuf>,
    /// Optional interval (seconds) to pull origin/main after a clean Git import.
    pub auto_sync_secs: Option<u64>,
    /// Adapter routes in the CLI `--adapter` syntax (`markdown=builtin`,
    /// `python=python3,-B,sace_adapter_py.py`, `go=["sace-go","--stdio"]`), parsed by
    /// [`crate::registry::parse_adapter_specs`] and persisted in `registry.json`. Empty = the
    /// server's default adapters.
    #[serde(default)]
    pub adapters: Vec<String>,
    /// Whether to add `text=builtin:**` when no explicit text route is configured. Defaults
    /// to true when omitted.
    pub default_text_fallback: Option<bool>,
    /// Import `repo_root` as the root `main` commit before registering (fail closed: the repo is
    /// registered only once the import succeeded).
    #[serde(default)]
    pub import: bool,
    /// With `import` (implies it): answer `202 Accepted` at once and run the import in the
    /// background; poll `GET /v1/repos/{repo}/import-status`.
    #[serde(default)]
    pub async_import: bool,
    /// Clone this Git URL (`https://`, LAN `http://`, `ssh://`, `git@host:org/repo` or
    /// `file:///abs`) into `<data_dir>/checkouts/<repo_id>` and import it (implies `import`;
    /// mutually exclusive with `repo_root`).
    pub git_url: Option<String>,
    /// Access token for a private `https://` `git_url`. Used only as an ephemeral HTTP header
    /// for the clone: never logged, never written to `.git/config` or `registry.json`.
    pub git_token: Option<GitToken>,
}

/// `POST /v1/repos/{repo}/tx` body (an empty body means all defaults).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BeginTxRequest {
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
    pub lease_ms: Option<u64>,
}

/// Request body of `POST /v1/repos/{repo}/tx/{tx_id}/adopt`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdoptTxRequest {
    /// Override active-lease protection for a genuinely abandoned transaction.
    #[serde(default)]
    pub force: bool,
    /// Client session key to bind the adopted transaction to (else `X-Sace-Session` or `default`).
    pub session_id: Option<String>,
}

/// `POST /v1/repos/{repo}/branches` body.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateBranchRequest {
    pub name: String,
    /// Ref name, SACE commit id or Git SHA to fork from (default `main`).
    pub from_ref: Option<String>,
    /// Optional typed justification (`experiment`, `breaking_migration`, `release`, `quarantine`).
    pub reason: Option<String>,
}

/// `POST /v1/repos/{repo}/adapters` body: `adapters` (array of specs) OR `adapter` (one spec),
/// plus `promote` (default `true`) and an optional commit author `agent_id`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddAdaptersBody {
    pub adapters: Option<Vec<String>>,
    pub adapter: Option<String>,
    pub promote: Option<bool>,
    pub agent_id: Option<String>,
}

/// Longest accepted `agent_id` override of `POST /v1/repos/{repo}/adapters`.
pub const MAX_AGENT_ID_LEN: usize = 128;

/// Everything the REST layer needs from the server, so handlers stay testable with a fake.
///
/// Methods are synchronous (`SQLite`-backed); handlers run tool and tx calls on the blocking pool.
/// Cross-session transaction inspection, export, and admin ownership handoff (#318).
pub trait TxAdminBackend: Send + Sync + 'static {
    /// List open or committing transactions in `repo_id` (admin inspection).
    fn list_txs(&self, _repo_id: &str) -> Result<Vec<TxSummary>, RestError> {
        Err(RestError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            "tx listing is not supported by this backend",
        ))
    }

    /// Rich inspection view of one transaction, or `None` to fall back to [`RestBackend::get_tx`].
    fn inspect_tx_detail(
        &self,
        _repo_id: &str,
        _tx_id: &str,
    ) -> Result<Option<TxInspect>, RestError> {
        Ok(None)
    }

    /// Admin-only ownership transfer of an open transaction (`POST /v1/repos/{repo}/tx/{tx_id}/adopt`).
    fn adopt_tx(
        &self,
        _repo_id: &str,
        _claims: &AgentClaims,
        _tx_id: &str,
        _scoped_session_id: &str,
        _force: bool,
    ) -> Result<AdoptedTxResult, RestError> {
        Err(RestError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            "tx adoption is not supported by this backend",
        ))
    }

    /// Read-only recovery export bundle of an open transaction (`GET /v1/repos/{repo}/tx/{tx_id}/export`).
    fn export_tx(
        &self,
        _repo_id: &str,
        _claims: &AgentClaims,
        _tx_id: &str,
    ) -> Result<Value, RestError> {
        Err(RestError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            "tx export is not supported by this backend",
        ))
    }
}

pub trait RestBackend: TxAdminBackend + Clone + Send + Sync + 'static {
    /// Verify a raw Bearer secret; `None` when unknown, revoked or expired.
    fn authenticate(&self, bearer_token: &str) -> Option<AgentClaims>;

    /// Per-agent admission control (rate limiting); `Err` is usually `429`.
    fn admit(&self, _claims: &AgentClaims) -> Result<(), RestError> {
        Ok(())
    }

    /// Registry and auth store health for `GET /readyz`.
    fn readiness(&self) -> Result<Readiness, RestError>;

    /// Every registered repository (the REST layer filters by ACL).
    fn list_repos(&self) -> Vec<RepoSummary>;

    /// Register a repository; a duplicate `repo_id` must be `409`.
    fn register_repo(&self, request: &RegisterRepoRequest) -> Result<RepoSummary, RestError>;

    /// Status table of initial imports; `None` (default) = `import: true` is unsupported (`501`).
    fn import_tracker(&self) -> Option<Arc<ImportTracker>> {
        None
    }

    /// Import `request.repo_root` into the fresh DB of `request.repo_id` and register the repo
    /// ONLY on success (fail closed: a failed import leaves no registered repo and removes a DB
    /// file it created). Synchronous; the REST layer runs it on the blocking pool.
    fn import_repo(
        &self,
        _request: &RegisterRepoRequest,
        _agent_id: &str,
    ) -> Result<ImportSummary, RestError> {
        Err(import_unsupported())
    }

    /// Scaffold `request` as a new project and import it as a fresh repo (`POST /v1/repos/new`,
    /// #160); RBAC, the request and id uniqueness were already checked. Fail closed: a failed
    /// import registers nothing and removes the project directory. Synchronous; the REST layer
    /// runs it on the blocking pool. Default: unsupported (`501`).
    fn create_project(
        &self,
        _request: &crate::project_new::NewProjectRequest,
        _agent_id: &str,
    ) -> Result<crate::project_new::NewProjectSummary, RestError> {
        Err(RestError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            "project creation is not supported by this backend",
        ))
    }

    /// Clone `git_url` into `repo_id`'s server-managed checkout and return its canonical path
    /// (default: unsupported, `501`). Synchronous; the REST layer runs it on the blocking pool.
    fn clone_git_repo(
        &self,
        _repo_id: &str,
        _git_url: &str,
        _git_token: Option<&GitToken>,
    ) -> Result<PathBuf, RestError> {
        Err(RestError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            "cloning a git_url is not supported by this backend",
        ))
    }

    /// Run one read-only SACE SGP tool (`head`, `search_symbols`, ...) against `repo_id`.
    fn call_tool(
        &self,
        repo_id: &str,
        claims: &AgentClaims,
        tool: &str,
        params: &Value,
    ) -> Result<Value, RestError>;

    /// Run a tx-scoped SGP dry run (`diff_tx` / `preview_tx`) on the SGP engine tx linked to
    /// durable transaction `tx_id` (ownership already checked). Default: unsupported.
    fn call_tx_tool(
        &self,
        _repo_id: &str,
        _claims: &AgentClaims,
        _tx_id: &str,
        _tool: &str,
        _params: &Value,
    ) -> Result<Value, RestError> {
        Err(RestError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            "tx dry runs are not supported by this backend",
        ))
    }

    /// Begin a durable, leased transaction pinned to HEAD of `request.git_ref`.
    fn begin_tx(
        &self,
        repo_id: &str,
        claims: &AgentClaims,
        request: &BeginTxRequest,
    ) -> Result<DurableTxMeta, RestError>;

    /// Transaction metadata; an expired lease must be `410`.
    fn get_tx(&self, repo_id: &str, tx_id: &str) -> Result<DurableTxMeta, RestError>;

    /// Extend the lease; an expired lease must be `410`.
    fn heartbeat_tx(&self, repo_id: &str, tx_id: &str) -> Result<DurableTxMeta, RestError>;

    /// Abort the transaction and release its GC pin (re-verifying `claims` ownership).
    fn abort_tx(
        &self,
        repo_id: &str,
        claims: &AgentClaims,
        tx_id: &str,
    ) -> Result<DurableTxMeta, RestError>;

    /// Git sync status of `target_ref` against the mirror `tracking_ref`
    /// (`GET /v1/repos/{repo}/git/status`). A missing `target_ref` must be `404`; a missing
    /// `tracking_ref` or Git cursor is reported as `null` fields. Default: unsupported.
    fn git_status(
        &self,
        _repo_id: &str,
        _target_ref: &str,
        _tracking_ref: &str,
    ) -> Result<GitStatus, RestError> {
        Err(RestError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            "git status is not supported by this backend",
        ))
    }

    /// The repo's `[bridges.git]` defaults (#142: `main`'s `sace.toml` overlaid by its
    /// `local.toml`) for `git/status` and `git/pull` fields the request omits. Default: none
    /// (the built-in `origin` / `main` / `origin-main`).
    fn git_defaults(
        &self,
        _repo_id: &str,
    ) -> Result<(sace_sgp::repo_config::GitBridge, Option<PathBuf>), RestError> {
        Ok((sace_sgp::repo_config::GitBridge::default(), None))
    }

    /// Run `sace_git::pull_from_git` as `claims.agent_id` (`POST /v1/repos/{repo}/git/pull`) and
    /// return the serialized `PullReport` (`fetched`, `sync`, `merged`, `merge_commit`,
    /// `conflicts`). A symbol-level conflict is NOT an error: it is a report with
    /// `merged == false` and non-empty `conflicts`, which the handler answers with `409`.
    /// Default: unsupported.
    fn git_pull(
        &self,
        _repo_id: &str,
        _claims: &AgentClaims,
        _params: &GitPullParams,
    ) -> Result<Value, RestError> {
        Err(RestError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            "git pull is not supported by this backend",
        ))
    }

    /// Export one PR or a stack from the registered Git checkout. Default: unsupported.
    fn git_pr(
        &self,
        _repo_id: &str,
        _request: &sace_git::pr::ExportPrRequest,
    ) -> Result<sace_git::pr::ExportPrReport, RestError> {
        Err(RestError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            "PR export is not supported by this backend",
        ))
    }

    /// Live adapter promotion (`POST /v1/repos/{repo}/adapters`); RBAC and spec syntax were
    /// already checked. Default: unsupported.
    fn add_adapters(
        &self,
        _repo_id: &str,
        _claims: &AgentClaims,
        _request: AddAdaptersRequest,
    ) -> Result<AddAdaptersOutcome, RestError> {
        Err(RestError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            "adapter promotion is not supported by this backend",
        ))
    }

    /// Force-reload `tokens.json` + `registry.json` (admin, zero downtime). A rejected file
    /// keeps the live state and is reported as an error.
    fn reload(&self) -> Result<Value, RestError> {
        Err(RestError::new(
            StatusCode::NOT_IMPLEMENTED,
            "not_implemented",
            "live reload is not supported by this backend",
        ))
    }
}

/// Largest lease a client may request when beginning a transaction (24 hours).
pub const MAX_LEASE_MS: u64 = 24 * 60 * 60 * 1000;

pub(super) const SEARCH_DEFAULT_LIMIT: u64 = 20;
pub(super) const SEARCH_MAX_LIMIT: u64 = 200;
pub(super) const GREP_DEFAULT_LIMIT: u64 = 50;
pub(super) const GREP_MAX_LIMIT: u64 = 500;
pub(super) const COMMITS_DEFAULT_LIMIT: u64 = 20;
pub(super) const COMMITS_MAX_LIMIT: u64 = 500;
pub(super) const MAX_REPO_ID_LEN: usize = 128;

/// `?ref=...`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefQuery {
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
}

/// `?q=...&mode=hybrid&limit=20&path_prefix=...&kind=...&ref=...`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchQuery {
    #[serde(alias = "query")]
    pub q: Option<String>,
    pub mode: Option<String>,
    pub limit: Option<u64>,
    pub path_prefix: Option<String>,
    pub kind: Option<String>,
    /// Also search the read-only, lockfile-keyed external dependency index.
    pub include_deps: Option<bool>,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
}

/// `?ref=...&depth=1` (`GET /v1/repos/{repo}/callers/{symbol_id}`; `depth` 1..=5)
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CallersQuery {
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
    pub depth: Option<u64>,
}

/// `?pattern=...&limit=50&ref=...`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrepQuery {
    pub pattern: Option<String>,
    pub limit: Option<u64>,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
}

/// `?limit=20&ref=...`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitsQuery {
    pub limit: Option<u64>,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
}

/// `?top=10&ref=...`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GraphHealthQuery {
    pub top: Option<u64>,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
}

/// `?path_prefix=...&language=...&category=...&limit=50&include_deps=false&ref=...`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnresolvedQuery {
    pub path_prefix: Option<String>,
    pub language: Option<String>,
    pub category: Option<String>,
    pub limit: Option<u64>,
    pub include_deps: Option<bool>,
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
}

/// `?ref=...&tx_id=...`
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SymbolQuery {
    #[serde(rename = "ref")]
    pub git_ref: Option<String>,
    pub tx_id: Option<String>,
}

/// Committed diff query for `GET /v1/repos/{repo}/diff`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DiffQuery {
    pub(super) commit: Option<String>,
    pub(super) from: Option<String>,
    pub(super) to: Option<String>,
    pub(super) path_prefix: Option<String>,
    pub(super) max_bytes: Option<u64>,
}

/// `?path=...&symbol_id=...&context_lines=3` (`GET /v1/repos/{repo}/tx/{tx_id}/diff`)
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TxDiffQuery {
    pub path: Option<String>,
    pub symbol_id: Option<String>,
    pub context_lines: Option<u64>,
}

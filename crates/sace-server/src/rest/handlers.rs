use crate::AppState;
use crate::auth::{AgentClaims, Role};
use crate::repo_backend::{ImportPhase, ImportRunning, ImportState, ImportSummary};
use crate::tx_store::DurableTxMeta;
use axum::Json;
use axum::body::Bytes;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use sace_engine::ObjectStore;
use serde_json::{Value, json};
use std::path::PathBuf;

use super::app_backend::{registry_error, repo_handle};
use super::types::{
    COMMITS_DEFAULT_LIMIT, COMMITS_MAX_LIMIT, CallersQuery, CommitsQuery, DiffQuery,
    GREP_DEFAULT_LIMIT, GREP_MAX_LIMIT, GraphHealthQuery, GrepQuery, MAX_REPO_ID_LEN, RefQuery,
    RegisterRepoRequest, RepoSummary, RestBackend, RestError, RestResult, SEARCH_DEFAULT_LIMIT,
    SEARCH_MAX_LIMIT, SearchQuery, SymbolQuery, UnresolvedQuery,
};

pub(super) fn ok_json(status: StatusCode, body: Value) -> Response {
    (status, Json(body)).into_response()
}

pub(super) fn path_error(rejection: &PathRejection) -> RestError {
    RestError::bad_request(format!("invalid path: {rejection}"))
}

pub(super) fn query_error(rejection: &QueryRejection) -> RestError {
    RestError::bad_request(format!("invalid query: {rejection}"))
}

/// Whether `claims` may touch `repo_id` (`"*"` grants every repository).
pub fn can_access(claims: &AgentClaims, repo_id: &str) -> bool {
    claims.can_access(repo_id, Role::Read)
}

/// Extract the raw secret of an `Authorization: Bearer <token>` header.
pub(super) fn bearer_token(headers: &HeaderMap) -> Result<&str, RestError> {
    let value = headers
        .get(header::AUTHORIZATION)
        .ok_or_else(|| RestError::unauthorized("missing Authorization: Bearer token"))?
        .to_str()
        .map_err(|_| RestError::unauthorized("Authorization header is not valid ASCII"))?;
    let (scheme, token) = value
        .split_once(' ')
        .ok_or_else(|| RestError::unauthorized("expected Authorization: Bearer <token>"))?;
    let token = token.trim();
    if !scheme.eq_ignore_ascii_case("bearer") || token.is_empty() {
        return Err(RestError::unauthorized(
            "expected Authorization: Bearer <token>",
        ));
    }
    Ok(token)
}

/// Authenticate, rate-limit, then check `min_role` and (when given) the repo ACL.
pub(crate) fn authorize<B: RestBackend>(
    backend: &B,
    headers: &HeaderMap,
    min_role: Role,
    repo_id: Option<&str>,
) -> Result<AgentClaims, RestError> {
    let token = bearer_token(headers)?;
    let claims = backend
        .authenticate(token)
        .ok_or_else(|| RestError::unauthorized("invalid, expired or revoked token"))?;
    backend.admit(&claims)?;
    if claims.role < min_role {
        return Err(RestError::forbidden(format!(
            "role {:?} required, token has {:?}",
            min_role, claims.role
        )));
    }
    if let Some(repo_id) = repo_id
        && !can_access(&claims, repo_id)
    {
        return Err(RestError::forbidden(format!(
            "token is not allowed to access repo `{repo_id}`"
        )));
    }
    Ok(claims)
}

/// Only the owning agent or an admin may inspect or drive a transaction.
pub(super) fn ensure_tx_owner(claims: &AgentClaims, tx: &DurableTxMeta) -> Result<(), RestError> {
    if claims.role == Role::Admin || claims.agent_id == tx.agent_id {
        Ok(())
    } else {
        Err(RestError::forbidden(format!(
            "transaction `{}` is owned by another agent",
            tx.tx_id
        )))
    }
}

/// `[A-Za-z0-9._-]{1,128}`, not starting with `.` (safe as a directory name), and not one of the
/// reserved upload route names `upload` / `uploads`.
pub(super) fn validate_repo_id(repo_id: &str) -> Result<(), RestError> {
    let well_formed = !repo_id.is_empty()
        && repo_id.len() <= MAX_REPO_ID_LEN
        && !repo_id.starts_with('.')
        && repo_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !well_formed {
        return Err(RestError::bad_request(
            "repo_id must match [A-Za-z0-9._-]{1,128} and not start with `.`",
        ));
    }
    // `/v1/repos/uploads/...` is a static route that would shadow a repo's own
    // `/v1/repos/{repo}/...` routes; `upload` stays reserved so the removed legacy
    // `POST /v1/repos/upload` URL can never be claimed by (and resolve to) a repo.
    if matches!(repo_id, "upload" | "uploads") {
        return Err(RestError::bad_request(format!(
            "repo_id `{repo_id}` is reserved for the upload API"
        )));
    }
    Ok(())
}

/// `limit` defaulted, rejected when zero, clamped to `max`.
pub(super) fn bounded_limit(limit: Option<u64>, default: u64, max: u64) -> Result<u64, RestError> {
    match limit {
        None => Ok(default),
        Some(0) => Err(RestError::bad_request("limit must be at least 1")),
        Some(n) => Ok(n.min(max)),
    }
}

/// A required, non-blank query parameter.
pub(super) fn required(value: Option<String>, name: &str) -> Result<String, RestError> {
    value
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| RestError::bad_request(format!("query parameter `{name}` is required")))
}

/// Build SGP tool params, dropping absent (`None`) entries.
pub(super) fn tool_params(entries: Vec<(&str, Option<Value>)>) -> Value {
    let map: serde_json::Map<String, Value> = entries
        .into_iter()
        .filter_map(|(k, v)| v.map(|v| (k.to_string(), v)))
        .collect();
    Value::Object(map)
}

/// Parse an optional JSON request body (empty body = `T::default()` when `allow_empty`).
pub(super) fn parse_body<T: serde::de::DeserializeOwned + Default>(
    body: &Bytes,
    allow_empty: bool,
) -> Result<T, RestError> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return if allow_empty {
            Ok(T::default())
        } else {
            Err(RestError::bad_request("request body must be a JSON object"))
        };
    }
    serde_json::from_slice(body)
        .map_err(|e| RestError::bad_request(format!("invalid JSON body: {e}")))
}

/// Run a synchronous backend call on the blocking pool (keeps `SQLite` off the async workers).
pub(super) async fn blocking<B, T, F>(backend: B, call: F) -> Result<T, RestError>
where
    B: RestBackend,
    T: Send + 'static,
    F: FnOnce(&B) -> Result<T, RestError> + Send + 'static,
{
    tokio::task::spawn_blocking(move || call(&backend))
        .await
        .map_err(|e| RestError::internal(format!("backend task failed: {e}")))?
}

/// [`blocking`] for calls that build whole-repository snapshots ([`crate::heavy_lane`]).
pub(super) async fn blocking_heavy<B, T, F>(backend: B, call: F) -> Result<T, RestError>
where
    B: RestBackend,
    T: Send + 'static,
    F: FnOnce(&B) -> Result<T, RestError> + Send + 'static,
{
    crate::heavy_lane::blocking(true, move || call(&backend))
        .await
        .map_err(|e| RestError::internal(format!("backend task failed: {e}")))?
}

/// Run one read-only SGP tool for an already-authorized caller.
pub(super) async fn run_read_tool<B: RestBackend>(
    backend: B,
    claims: AgentClaims,
    repo_id: String,
    tool: &'static str,
    params: Value,
) -> RestResult {
    let response_repo = repo_id.clone();
    let result = blocking(backend, move |b| {
        b.call_tool(&repo_id, &claims, tool, &params)
    })
    .await?;
    Ok(ok_json(
        StatusCode::OK,
        json!({ "ok": true, "repo_id": response_repo, "result": result }),
    ))
}

pub(super) async fn readyz<B: RestBackend>(State(backend): State<B>) -> RestResult {
    let ready = backend.readiness()?;
    Ok(ok_json(
        StatusCode::OK,
        json!({
            "ok": true,
            "service": "sace-server",
            "repo_count": ready.repo_count,
            "token_count": ready.token_count,
        }),
    ))
}

pub(super) async fn list_repos<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
) -> RestResult {
    let claims = authorize(&backend, &headers, Role::Read, None)?;
    let repos: Vec<RepoSummary> = backend
        .list_repos()
        .into_iter()
        .filter(|r| can_access(&claims, &r.repo_id))
        .collect();
    Ok(ok_json(
        StatusCode::OK,
        json!({ "ok": true, "count": repos.len(), "repos": repos }),
    ))
}

/// Validate a client-supplied `repo_root` before resolving it to an existing directory.
/// The canonical path is what gets registered.
pub(super) fn canonical_repo_root(repo_root: &std::path::Path) -> Result<PathBuf, RestError> {
    let raw = repo_root.as_os_str();
    if raw.is_empty() {
        return Err(RestError::bad_request("repo_root must not be empty"));
    }
    sace_host::validate_lexical_path(repo_root)
        .map_err(|error| RestError::bad_request(format!("repo_root {error}")))?;
    if !repo_root.is_absolute() {
        return Err(RestError::bad_request(format!(
            "repo_root `{}` must be an absolute path",
            repo_root.display()
        )));
    }
    let canonical = sace_host::canonical_plain(repo_root).map_err(|e| {
        RestError::bad_request(format!(
            "repo_root `{}` cannot be resolved: {e}",
            repo_root.display()
        ))
    })?;
    if !canonical.is_dir() {
        return Err(RestError::bad_request(format!(
            "repo_root `{}` is not a directory",
            canonical.display()
        )));
    }
    Ok(canonical)
}

/// `409` when `repo_id` equals a registered repo ignoring ASCII case: `Alpha` and `alpha` would
/// share one `SQLite` file on case-insensitive filesystems. The existing id is not echoed (the
/// caller's ACL may not cover it). The backend still enforces exact-id uniqueness atomically.
pub(super) fn ensure_unique_repo_id<B: RestBackend>(
    backend: &B,
    repo_id: &str,
) -> Result<(), RestError> {
    if backend
        .list_repos()
        .iter()
        .any(|r| r.repo_id.eq_ignore_ascii_case(repo_id))
    {
        Err(RestError::conflict(format!(
            "repo `{repo_id}` is already registered (repo ids are unique ignoring ASCII case)"
        )))
    } else {
        Ok(())
    }
}

/// `POST /v1/repos` (`Admin` + ACL on the new `repo_id`): `201` with the registered repo.
///
/// Fail-closed order: `401` (no / bad token) and `403` (`Read` / `Commit` token, or an admin
/// whose ACL grants neither `*` nor `repo_id`) are decided BEFORE the body is parsed, so weaker
/// tokens get no validation oracle. Then `400` for a malformed body, unknown fields, a bad
/// `repo_id`, a bad `adapters` spec (the `repo register --adapter` syntax) or an unusable
/// `repo_root`; `403` for a stdio command adapter (anything but `<lang>=builtin`: it runs a
/// program on the server host) unless the admin token is granted on every repo (`*`); `409`
/// when `repo_id` collides with a registered repo (ignoring ASCII case) or with a running
/// initial import. `import: true` / `async_import: true` run [`start_import`].
pub(super) async fn register_repo<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    body: Bytes,
) -> RestResult {
    let claims = authorize(&backend, &headers, Role::Admin, None)?;
    let request: RegisterRepoRequest = serde_json::from_slice(&body)
        .map_err(|e| RestError::bad_request(format!("invalid JSON body: {e}")))?;
    validate_repo_id(&request.repo_id)?;
    if !claims.can_access(&request.repo_id, Role::Admin) {
        return Err(RestError::forbidden(format!(
            "token is not allowed to register repo `{}`",
            request.repo_id
        )));
    }
    // Malformed adapter routes are a 400 before any uniqueness check, import or registration.
    let adapters =
        crate::registry::parse_adapter_specs(&request.adapters).map_err(|e| registry_error(&e))?;
    // A stdio route spawns a program on the server host: only a global (`*`) admin may set one.
    if adapters
        .iter()
        .any(|(_, command)| !crate::registry::is_builtin_adapter(command))
        && !claims.repos.iter().any(|r| r == crate::auth::ALL_REPOS)
    {
        return Err(RestError::forbidden(
            "stdio adapter commands run programs on the server host and require an admin token \
             granted on every repo (`*`); `<lang>=builtin` adapters need no such grant",
        ));
    }
    if request
        .auto_sync_secs
        .is_some_and(|seconds| !(1..=86400).contains(&seconds))
    {
        return Err(RestError::bad_request(
            "auto_sync_secs must be between 1 and 86400",
        ));
    }
    validate_git_source(&request)?;
    let imports = request.import || request.async_import || request.git_url.is_some();
    if request.auto_sync_secs.is_some() && !imports {
        return Err(RestError::bad_request(
            "auto_sync_secs requires a Git import",
        ));
    }
    if imports {
        return start_import(backend, claims.agent_id, request).await;
    }
    let repo = blocking(backend, move |b| {
        let request = RegisterRepoRequest {
            repo_root: request
                .repo_root
                .as_deref()
                .map(canonical_repo_root)
                .transpose()?,
            ..request
        };
        ensure_unique_repo_id(b, &request.repo_id)?;
        if b.import_tracker()
            .is_some_and(|t| t.is_running(&request.repo_id))
        {
            return Err(import_running(&request.repo_id));
        }
        b.register_repo(&request)
    })
    .await?;
    Ok(ok_json(
        StatusCode::CREATED,
        json!({ "ok": true, "repo": repo }),
    ))
}

/// `git_url` / `git_token` checks of `POST /v1/repos` (400 on any violation).
pub(super) fn validate_git_source(request: &RegisterRepoRequest) -> Result<(), RestError> {
    let Some(url) = &request.git_url else {
        if request.git_token.is_some() {
            return Err(RestError::bad_request("`git_token` requires `git_url`"));
        }
        return Ok(());
    };
    let kind = crate::git_clone::validate_git_url(url).map_err(RestError::bad_request)?;
    if request.repo_root.is_some() {
        return Err(RestError::bad_request(
            "give either `git_url` (clone on the server) or `repo_root` (existing folder), not both",
        ));
    }
    if let Some(token) = &request.git_token {
        crate::git_clone::validate_git_token(token.expose(), kind)
            .map_err(RestError::bad_request)?;
    }
    Ok(())
}

pub(super) fn import_running(repo_id: &str) -> RestError {
    RestError::conflict(format!(
        "an initial import of repo `{repo_id}` is already running"
    ))
}

pub(super) fn import_unsupported() -> RestError {
    RestError::new(
        StatusCode::NOT_IMPLEMENTED,
        "not_implemented",
        "initial import is not supported by this backend",
    )
}

/// `POST /v1/repos` with `import: true`: validate `repo_root` (required, canonicalized) and the
/// id's uniqueness, claim the repo's import ticket (one import per repo), then run the import on
/// the blocking pool, never an async worker, so RPCs on every other repo keep flowing.
/// Synchronous: `201` with `{ imported: true, symbols, containers, commit_id }`.
/// `async_import`: `202 Accepted` at once with the `status_url` to poll.
pub(super) async fn start_import<B: RestBackend>(
    backend: B,
    agent_id: String,
    request: RegisterRepoRequest,
) -> RestResult {
    let tracker = backend.import_tracker().ok_or_else(import_unsupported)?;
    let request = blocking(backend.clone(), move |b| {
        // A `git_url` import clones into the server-managed checkout once the ticket is held.
        let request = if request.git_url.is_some() {
            request
        } else {
            let repo_root = request
                .repo_root
                .as_deref()
                .ok_or_else(|| RestError::bad_request("`import: true` requires `repo_root`"))?;
            RegisterRepoRequest {
                repo_root: Some(canonical_repo_root(repo_root)?),
                ..request
            }
        };
        ensure_unique_repo_id(b, &request.repo_id)?;
        Ok(request)
    })
    .await?;
    let repo_id = request.repo_id.clone();
    let ticket = tracker
        .begin(&repo_id)
        .map_err(|ImportRunning| import_running(&repo_id))?;
    let status_url = format!("/v1/repos/{repo_id}/import-status");
    let background = request.async_import;
    let run = move |b: &B| {
        let result = run_import(b, &ticket, request, &agent_id);
        ticket.finish(result.clone().map_err(|e| e.message));
        result
    };
    if background {
        let task_backend = backend.clone();
        drop(tokio::task::spawn_blocking(move || run(&task_backend)));
        return Ok(ok_json(
            StatusCode::ACCEPTED,
            json!({
                "ok": true,
                "repo_id": repo_id,
                "imported": false,
                "state": ImportState::Running,
                "status_url": status_url,
            }),
        ));
    }
    let summary = blocking(backend, run).await?;
    let mut reply = json!({
        "ok": true,
        "repo_id": repo_id,
        "imported": true,
        "symbols": summary.symbols,
        "containers": summary.containers,
        "commit_id": summary.commit_id,
        "status_url": status_url,
    });
    if let Some(manifest) = summary.import_manifest {
        reply["import_manifest"] = json!(manifest);
    }
    Ok(ok_json(StatusCode::CREATED, reply))
}

/// One initial import on the blocking pool: for a `git_url`, clone first (phase `cloning`), then
/// import the fresh checkout (phase `importing`); a failed import removes that checkout again.
pub(super) fn run_import<B: RestBackend>(
    backend: &B,
    ticket: &crate::repo_backend::ImportTicket,
    mut request: RegisterRepoRequest,
    agent_id: &str,
) -> Result<ImportSummary, RestError> {
    let Some(url) = request.git_url.take() else {
        return backend.import_repo(&request, agent_id);
    };
    ticket.set_phase(ImportPhase::Cloning);
    let token = request.git_token.take();
    let checkout = backend.clone_git_repo(&request.repo_id, &url, token.as_ref())?;
    drop(token);
    ticket.set_phase(ImportPhase::Importing);
    request.repo_root = Some(checkout.clone());
    let result = backend.import_repo(&request, agent_id);
    if result.is_err() {
        crate::git_clone::discard_checkout(&checkout);
    }
    result
}

/// `GET /v1/repos/{repo}/import-status` (`Read` + ACL): the repo's latest tracked initial
/// import (`running` / `succeeded` with counts / `failed` with the error), `404` if none.
pub(super) async fn import_status<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let tracker = backend.import_tracker().ok_or_else(import_unsupported)?;
    let status = tracker.status(&repo_id).ok_or_else(|| {
        RestError::not_found(format!("no initial import of repo `{repo_id}` is tracked"))
    })?;
    Ok(ok_json(
        StatusCode::OK,
        json!({ "ok": true, "repo_id": repo_id, "import": status }),
    ))
}

pub(super) async fn head<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<RefQuery>, QueryRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    let params = tool_params(vec![("ref", query.git_ref.map(Value::String))]);
    run_read_tool(backend, claims, repo_id, "head", params).await
}

pub(super) async fn search<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<SearchQuery>, QueryRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    let q = required(query.q, "q")?;
    let mode = query.mode.unwrap_or_else(|| "hybrid".to_string());
    if !matches!(mode.as_str(), "exact" | "semantic" | "hybrid") {
        return Err(RestError::bad_request(
            "mode must be one of exact, semantic, hybrid",
        ));
    }
    let limit = bounded_limit(query.limit, SEARCH_DEFAULT_LIMIT, SEARCH_MAX_LIMIT)?;
    let params = tool_params(vec![
        ("query", Some(Value::String(q))),
        ("mode", Some(Value::String(mode))),
        ("limit", Some(json!(limit))),
        ("path_prefix", query.path_prefix.map(Value::String)),
        ("kind", query.kind.map(Value::String)),
        ("include_deps", query.include_deps.map(Value::Bool)),
        ("ref", query.git_ref.map(Value::String)),
    ]);
    run_read_tool(backend, claims, repo_id, "search_symbols", params).await
}

pub(super) async fn grep<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<GrepQuery>, QueryRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    let pattern = required(query.pattern, "pattern")?;
    let limit = bounded_limit(query.limit, GREP_DEFAULT_LIMIT, GREP_MAX_LIMIT)?;
    let params = tool_params(vec![
        ("pattern", Some(Value::String(pattern))),
        ("limit", Some(json!(limit))),
        ("ref", query.git_ref.map(Value::String)),
    ]);
    run_read_tool(backend, claims, repo_id, "grep_graph", params).await
}

pub(super) async fn callers<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
    query: Result<Query<CallersQuery>, QueryRejection>,
) -> RestResult {
    let Path((repo_id, symbol_id)) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    let params = tool_params(vec![
        ("symbol_id", Some(Value::String(symbol_id))),
        ("ref", query.git_ref.map(Value::String)),
        ("depth", query.depth.map(|d| json!(d))),
    ]);
    run_read_tool(backend, claims, repo_id, "callers", params).await
}

pub(super) async fn graph_health<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<GraphHealthQuery>, QueryRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    let top = bounded_limit(query.top, 10, 100)?;
    let params = tool_params(vec![
        ("top", Some(json!(top))),
        ("ref", query.git_ref.map(Value::String)),
    ]);
    run_read_tool(backend, claims, repo_id, "graph_health", params).await
}

pub(super) async fn list_unresolved<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<UnresolvedQuery>, QueryRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    let limit = bounded_limit(query.limit, 50, 1000)?;
    let params = tool_params(vec![
        ("limit", Some(json!(limit))),
        ("path_prefix", query.path_prefix.map(Value::String)),
        ("language", query.language.map(Value::String)),
        ("category", query.category.map(Value::String)),
        ("include_deps", query.include_deps.map(Value::Bool)),
        ("ref", query.git_ref.map(Value::String)),
    ]);
    run_read_tool(backend, claims, repo_id, "list_unresolved", params).await
}

/// Legacy `GET /v1/repos/{repo}/commits` (`log_commits` forwarding); the v4 full-DAG view
/// ([`crate::history_api::repo_commits`]) delegates here when no v4 query key is present.
pub(crate) async fn commits<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<CommitsQuery>, QueryRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    let limit = bounded_limit(query.limit, COMMITS_DEFAULT_LIMIT, COMMITS_MAX_LIMIT)?;
    let params = tool_params(vec![
        ("limit", Some(json!(limit))),
        ("ref", query.git_ref.map(Value::String)),
    ]);
    run_read_tool(backend, claims, repo_id, "log_commits", params).await
}

pub(super) async fn commit_info<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> RestResult {
    let Path((repo_id, commit_id)) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let params = tool_params(vec![("commit_id", Some(Value::String(commit_id)))]);
    run_read_tool(backend, claims, repo_id, "commit_info", params).await
}

pub(super) async fn diff<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<DiffQuery>, QueryRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    if query.commit.is_some() && (query.from.is_some() || query.to.is_some()) {
        return Err(RestError::bad_request(
            "commit cannot be combined with from or to",
        ));
    }
    let params = json!({
        "commit_id": query.commit,
        "from": query.from,
        "to": query.to,
        "path_prefix": query.path_prefix,
        "max_bytes": query.max_bytes,
    });
    run_read_tool(backend, claims, repo_id, "diff_refs", params).await
}

pub(super) async fn commit_diff(
    State(state): State<AppState>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> RestResult {
    let Path((repo_id, commit_id)) = path.map_err(|error| path_error(&error))?;
    let claims = authorize(&state, &headers, Role::Read, Some(&repo_id))?;
    let diff = blocking(state, move |state| {
        let params = json!({ "commit_id": commit_id });
        let mut diff = state.call_tool(&repo_id, &claims, "diff_refs", &params)?;
        let target = diff["to"]
            .as_str()
            .ok_or_else(|| RestError::internal("commit diff did not identify its target"))?;
        let handle = repo_handle(state, &repo_id)?;
        let store = handle.store();
        let commit = store
            .get_commit(target)
            .map_err(|error| RestError::internal(format!("cannot read diff target: {error}")))?;
        let changes = diff["symbols"]
            .as_array_mut()
            .ok_or_else(|| RestError::internal("commit diff did not include symbol changes"))?;
        // Analyze every written symbol, not only the visible rows: `diff_refs` bounds its patch
        // size and omits metadata-only changes (moves, renames, scope moves, reorders).
        let changed_ids: Vec<String> = changes
            .iter()
            .filter_map(|change| change["symbol_id"].as_str().map(str::to_owned))
            .chain(commit.written_symbols.iter().cloned())
            .collect();
        let mut impact =
            crate::commit_impact::analyze_commit_impact(store.as_ref(), &commit, &changed_ids);
        let merge = |mut row: Value, meta: crate::commit_impact::SymbolImpactMeta| {
            let category = meta.category;
            if let (Some(fields), Value::Object(extra)) = (row.as_object_mut(), json!(meta)) {
                fields.extend(extra);
            }
            (category, row)
        };
        let mut sorted = Vec::with_capacity(changes.len());
        for change in std::mem::take(changes) {
            let meta = change["symbol_id"]
                .as_str()
                .and_then(|id| impact.symbols.remove(id))
                .unwrap_or_else(|| {
                    crate::commit_impact::SymbolImpactMeta::fallback(
                        change["name"].as_str().unwrap_or_default(),
                        change["kind"].as_str().unwrap_or_default(),
                        change["path"].as_str().unwrap_or_default(),
                        change["status"].as_str().unwrap_or_default(),
                        change["contract_changed"].as_bool().unwrap_or_default(),
                    )
                });
            sorted.push(merge(change, meta));
        }
        // Metadata-only changes (no body or contract edit) that `diff_refs` left out.
        for (symbol_id, mut meta) in std::mem::take(&mut impact.symbols) {
            let Some(entry) = meta.entry.take() else {
                continue;
            };
            let row = json!({
                "symbol_id": symbol_id,
                "name": entry.name,
                "kind": entry.kind,
                "path": entry.path,
                "status": "modified",
                "contract_changed": false,
                "diff": "",
            });
            sorted.push(merge(row, meta));
        }
        sorted.sort_by_key(|(category, _)| *category);
        changes.extend(sorted.into_iter().map(|(_, change)| change));
        diff["changes"] = json!(changes);
        diff["impact_summary"] = json!(impact.summary);
        diff["refactors"] = json!(impact.refactors);
        Ok(diff)
    })
    .await?;
    Ok(ok_json(StatusCode::OK, diff))
}

pub(super) async fn symbol<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
    query: Result<Query<SymbolQuery>, QueryRejection>,
) -> RestResult {
    let Path((repo_id, symbol_id)) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    let params = tool_params(vec![
        ("symbol_id", Some(Value::String(symbol_id))),
        ("ref", query.git_ref.map(Value::String)),
        ("tx_id", query.tx_id.map(Value::String)),
    ]);
    run_read_tool(backend, claims, repo_id, "read_symbol", params).await
}

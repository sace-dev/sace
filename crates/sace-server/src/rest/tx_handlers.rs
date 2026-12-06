use crate::AppState;
use crate::auth::{AgentClaims, Role};
use crate::promote::{self, PromotionError};
use crate::registry::AddAdaptersRequest;
use crate::tx_store::DurableTxMeta;
use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::routing::{get, post};
use serde_json::{Value, json};

use super::deps;
use super::git;
use super::handlers::{
    authorize, blocking, callers, commit_info, diff, ensure_tx_owner, graph_health, grep, head,
    import_status, list_repos, list_unresolved, ok_json, parse_body, path_error, query_error,
    readyz, register_repo, search, symbol, tool_params, validate_repo_id,
};
use super::healthz;
use super::new_project;
use super::types::{
    AddAdaptersBody, AdoptTxRequest, BeginTxRequest, CreateBranchRequest, MAX_AGENT_ID_LEN,
    MAX_LEASE_MS, RestBackend, RestError, RestResult, TxDiffQuery,
};

pub(super) fn tx_body(repo_id: &str, tx: &DurableTxMeta) -> Value {
    json!({ "ok": true, "repo_id": repo_id, "tx": tx })
}

pub(super) async fn begin_tx<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    body: Bytes,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Commit, Some(&repo_id))?;
    let request: BeginTxRequest = parse_body(&body, true)?;
    if let Some(lease_ms) = request.lease_ms
        && !(1..=MAX_LEASE_MS).contains(&lease_ms)
    {
        return Err(RestError::bad_request(format!(
            "lease_ms must be between 1 and {MAX_LEASE_MS}"
        )));
    }
    let repo = repo_id.clone();
    let tx = blocking(backend, move |b| b.begin_tx(&repo, &claims, &request)).await?;
    let location = format!("/v1/repos/{repo_id}/tx/{}", tx.tx_id);
    let mut response = ok_json(StatusCode::CREATED, tx_body(&repo_id, &tx));
    if let Ok(value) = HeaderValue::from_str(&location) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    Ok(response)
}

/// Authorize `Role::Commit` + ACL, load the tx and check ownership.
pub(super) async fn owned_tx<B: RestBackend>(
    backend: &B,
    headers: &HeaderMap,
    repo_id: &str,
    tx_id: &str,
) -> Result<DurableTxMeta, RestError> {
    let claims = authorize(backend, headers, Role::Commit, Some(repo_id))?;
    let (repo, tx_key) = (repo_id.to_string(), tx_id.to_string());
    let tx = blocking(backend.clone(), move |b| b.get_tx(&repo, &tx_key)).await?;
    ensure_tx_owner(&claims, &tx)?;
    Ok(tx)
}

/// `GET /v1/repos/{repo}/tx` (`Admin`): list open transactions across sessions.
pub(super) async fn list_txs<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let _claims = authorize(&backend, &headers, Role::Admin, Some(&repo_id))?;
    let repo = repo_id.clone();
    let txs = blocking(backend, move |b| b.list_txs(&repo)).await?;
    Ok(ok_json(
        StatusCode::OK,
        json!({ "ok": true, "repo_id": repo_id, "count": txs.len(), "txs": txs }),
    ))
}

pub(super) async fn get_tx<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> RestResult {
    let Path((repo_id, tx_id)) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Commit, Some(&repo_id))?;
    let (repo, tx_key) = (repo_id.clone(), tx_id.clone());
    let detail = blocking(backend.clone(), move |b| {
        b.inspect_tx_detail(&repo, &tx_key)
    })
    .await?;
    if let Some(inspect) = detail {
        ensure_tx_owner(&claims, &inspect.meta)?;
        return Ok(ok_json(
            StatusCode::OK,
            json!({ "ok": true, "repo_id": repo_id, "tx": inspect }),
        ));
    }
    let tx = owned_tx(&backend, &headers, &repo_id, &tx_id).await?;
    Ok(ok_json(StatusCode::OK, tx_body(&repo_id, &tx)))
}

/// `POST /v1/repos/{repo}/tx/{tx_id}/adopt` (`Admin`): transfer ownership of an orphaned or idle
/// open transaction to the calling admin agent and session.
pub(super) async fn adopt_tx<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
    body: Bytes,
) -> RestResult {
    let Path((repo_id, tx_id)) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Admin, Some(&repo_id))?;
    let request: AdoptTxRequest = parse_body(&body, true)?;
    let raw_session = match request.session_id.as_deref() {
        Some(s) => Some(s),
        None => match headers.get(crate::http_client::SGP_SESSION_HEADER) {
            Some(val) => Some(val.to_str().map_err(|_| {
                RestError::bad_request(format!(
                    "`{}` must be valid visible ASCII",
                    crate::http_client::SGP_SESSION_HEADER
                ))
            })?),
            None => None,
        },
    };
    let client_session_key = match raw_session {
        Some(raw) => crate::sgp_http::validate_session_key(raw).map_err(RestError::bad_request)?,
        None => "default".to_owned(),
    };
    let scoped =
        crate::sgp_http::scoped_session_id(&repo_id, &claims.agent_id, &client_session_key);
    let repo = repo_id.clone();
    let force = request.force;
    let outcome = blocking(backend, move |b| {
        b.adopt_tx(&repo, &claims, &tx_id, &scoped, force)
    })
    .await?;
    Ok(ok_json(
        StatusCode::OK,
        json!({
            "ok": true,
            "repo_id": repo_id,
            "adopted": true,
            "client_session_key": client_session_key,
            "previous_owner": outcome.previous_owner,
            "tx": outcome.tx,
        }),
    ))
}

/// `GET /v1/repos/{repo}/tx/{tx_id}/export`: read-only recovery export bundle (unified patch
/// and projected file contents) for the owning agent or an admin.
pub(super) async fn tx_export<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> RestResult {
    let Path((repo_id, tx_id)) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Commit, Some(&repo_id))?;
    let (repo, tx_key) = (repo_id.clone(), tx_id.clone());
    let tx = blocking(backend.clone(), move |b| b.get_tx(&repo, &tx_key)).await?;
    ensure_tx_owner(&claims, &tx)?;
    let (repo, tx_key) = (repo_id.clone(), tx_id.clone());
    let export = blocking(backend, move |b| b.export_tx(&repo, &claims, &tx_key)).await?;
    Ok(ok_json(
        StatusCode::OK,
        json!({ "ok": true, "repo_id": repo_id, "tx_id": tx_id, "export": export }),
    ))
}

pub(super) async fn heartbeat_tx<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> RestResult {
    let Path((repo_id, tx_id)) = path.map_err(|e| path_error(&e))?;
    owned_tx(&backend, &headers, &repo_id, &tx_id).await?;
    let repo = repo_id.clone();
    let tx = blocking(backend, move |b| b.heartbeat_tx(&repo, &tx_id)).await?;
    Ok(ok_json(StatusCode::OK, tx_body(&repo_id, &tx)))
}

pub(super) async fn abort_tx<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> RestResult {
    let Path((repo_id, tx_id)) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Commit, Some(&repo_id))?;
    let (repo, tx_key) = (repo_id.clone(), tx_id.clone());
    let tx = blocking(backend.clone(), move |b| b.get_tx(&repo, &tx_key)).await?;
    ensure_tx_owner(&claims, &tx)?;
    let repo = repo_id.clone();
    let tx = blocking(backend, move |b| b.abort_tx(&repo, &claims, &tx_id)).await?;
    let mut body = tx_body(&repo_id, &tx);
    body["aborted"] = Value::Bool(true);
    Ok(ok_json(StatusCode::OK, body))
}

/// Authorize `Role::Commit` + ACL + tx ownership, then run tx dry run `tool` (`diff_tx` /
/// `preview_tx`) on the caller's own open transaction (`tx_id` = its durable id).
pub(super) async fn run_tx_tool<B: RestBackend>(
    backend: B,
    headers: &HeaderMap,
    repo_id: String,
    tx_id: String,
    tool: &'static str,
    params: Value,
) -> RestResult {
    let claims = authorize(&backend, headers, Role::Commit, Some(&repo_id))?;
    let (repo, tx_key) = (repo_id.clone(), tx_id.clone());
    let tx = blocking(backend.clone(), move |b| b.get_tx(&repo, &tx_key)).await?;
    ensure_tx_owner(&claims, &tx)?;
    let (repo, tx_key) = (repo_id.clone(), tx_id.clone());
    let result = blocking(backend, move |b| {
        b.call_tx_tool(&repo, &claims, &tx_key, tool, &params)
    })
    .await?;
    Ok(ok_json(
        StatusCode::OK,
        json!({ "ok": true, "repo_id": repo_id, "tx_id": tx_id, "result": result }),
    ))
}

/// `GET /v1/repos/{repo}/tx/{tx_id}/diff`: read-only unified diff of the caller's open tx.
pub(super) async fn tx_diff<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
    query: Result<Query<TxDiffQuery>, QueryRejection>,
) -> RestResult {
    let Path((repo_id, tx_id)) = path.map_err(|e| path_error(&e))?;
    let Query(query) = query.map_err(|e| query_error(&e))?;
    let params = tool_params(vec![
        ("path", query.path.map(Value::String)),
        ("symbol_id", query.symbol_id.map(Value::String)),
        ("context_lines", query.context_lines.map(|n| json!(n))),
    ]);
    run_tx_tool(backend, &headers, repo_id, tx_id, "diff_tx", params).await
}

/// `GET` / `POST /v1/repos/{repo}/tx/{tx_id}/preview`: pre-commit validation dry run of the
/// caller's open tx (never commits or closes it).
pub(super) async fn tx_preview<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> RestResult {
    let Path((repo_id, tx_id)) = path.map_err(|e| path_error(&e))?;
    run_tx_tool(backend, &headers, repo_id, tx_id, "preview_tx", json!({})).await
}

/// Run one branch tool (`create_branch` / `list_branches` / `delete_branch`) for an
/// already-authorized caller and answer with `status`.
pub(super) async fn run_branch_tool<B: RestBackend>(
    backend: B,
    claims: AgentClaims,
    repo_id: String,
    tool: &'static str,
    params: Value,
    status: StatusCode,
) -> RestResult {
    let response_repo = repo_id.clone();
    let result = blocking(backend, move |b| {
        b.call_tool(&repo_id, &claims, tool, &params)
    })
    .await
    .map_err(|mut err| {
        if err.code == "POLICY_DENIED"
            || err.detail.as_ref().is_some_and(|detail| {
                detail.contains_key("policy_violation") || detail.contains_key("rule_id")
            })
        {
            err.status = StatusCode::FORBIDDEN;
            err.code = "policy_denied";
        }
        err
    })?;
    Ok(ok_json(
        status,
        json!({ "ok": true, "repo_id": response_repo, "result": result }),
    ))
}

/// `GET /v1/repos/{repo}/branches` (`Read`): every ref sorted by name.
pub(super) async fn list_branches<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    run_branch_tool(
        backend,
        claims,
        repo_id,
        "list_branches",
        json!({}),
        StatusCode::OK,
    )
    .await
}

/// `POST /v1/repos/{repo}/branches` (`Commit` subject to `[policy.branches]`), body
/// `{ "name", "from_ref"?, "reason"? }`: `201` with the new branch, `403` when denied by
/// `policy.main_first`, `409` when it already exists.
pub(super) async fn create_branch<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    body: Bytes,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Commit, Some(&repo_id))?;
    let request: CreateBranchRequest = parse_body(&body, false)?;
    let params = tool_params(vec![
        ("name", Some(Value::String(request.name))),
        ("from_ref", request.from_ref.map(Value::String)),
        ("reason", request.reason.map(Value::String)),
    ]);
    run_branch_tool(
        backend,
        claims,
        repo_id,
        "create_branch",
        params,
        StatusCode::CREATED,
    )
    .await
}

/// `DELETE /v1/repos/{repo}/branches/{*name}` (`Commit`). The catch-all segment keeps slashes,
/// so `DELETE /v1/repos/sace/branches/proto/experiment` deletes `proto/experiment` (a
/// percent-encoded `proto%2Fexperiment` works too). `main` and refs with an open transaction
/// are refused.
pub(super) async fn delete_branch<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> RestResult {
    let Path((repo_id, name)) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Commit, Some(&repo_id))?;
    run_branch_tool(
        backend,
        claims,
        repo_id,
        "delete_branch",
        json!({ "name": name }),
        StatusCode::OK,
    )
    .await
}

// The static diff route also handles DELETE for the branch named `diff`.
pub(super) async fn delete_diff_branch(
    state: State<AppState>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
) -> RestResult {
    let path = path.map(|Path(repo_id)| Path((repo_id, "diff".to_owned())));
    delete_branch(state, headers, path).await
}

/// `POST /v1/admin/reload`: admin with a global (`*`) grant only, since it swaps the token set
/// and the repo registry of the whole server.
pub(super) async fn admin_reload<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
) -> RestResult {
    let claims = authorize(&backend, &headers, Role::Admin, None)?;
    if !claims.repos.iter().any(|r| r == crate::auth::ALL_REPOS) {
        return Err(RestError::forbidden(
            "admin reload requires a token granted on every repo (`*`)",
        ));
    }
    let report = blocking(backend, B::reload).await?;
    Ok(ok_json(StatusCode::OK, report))
}

/// REST rendering of a [`PromotionError`] (`422 promotion_failed` carries `path` + `reason`).
pub fn promotion_error(err: &PromotionError) -> RestError {
    let status =
        StatusCode::from_u16(err.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let rest = RestError::new(status, err.code(), err.to_string());
    match err {
        PromotionError::Failed { path, reason } => {
            let mut detail = serde_json::Map::new();
            detail.insert("path".into(), Value::String(path.clone()));
            detail.insert("reason".into(), Value::String(reason.clone()));
            rest.with_detail(detail)
        }
        _ => rest,
    }
}

/// `POST /v1/repos/{repo}/adapters`: atomic live adapter promotion.
///
/// RBAC runs BEFORE the body is read: `401` without a valid token, `403` unless the token is
/// Admin on `{repo}`. A spec that runs an external program (any non-`builtin` adapter)
/// additionally needs an Admin token granted on every repo (`*`), since it executes on the
/// server host. Then `400` (malformed / empty / duplicate specs, bad body), `404` (unknown
/// repo), `409` (language already registered, promotion in progress, `main` conflict),
/// `422 promotion_failed` (spawn / import / diagnostic / byte-exact gate; nothing mutated).
pub(super) async fn add_adapters<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    body: Bytes,
) -> RestResult {
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&backend, &headers, Role::Admin, Some(&repo_id))?;
    validate_repo_id(&repo_id)?;
    let body: AddAdaptersBody = parse_body(&body, false)?;
    let raw = match (body.adapters, body.adapter) {
        (Some(list), None) => list,
        (None, Some(one)) => vec![one],
        (Some(_), Some(_)) => {
            return Err(RestError::bad_request(
                "give either `adapters` (array) or `adapter` (string), not both",
            ));
        }
        (None, None) => {
            return Err(RestError::bad_request(
                "`adapters` (array of specs) or `adapter` (one spec) is required",
            ));
        }
    };
    let specs = promote::parse_adapter_specs(&raw).map_err(|e| promotion_error(&e))?;
    if let Some((language, _)) = specs.iter().find(|s| promote::is_command_adapter(s))
        && !claims.repos.iter().any(|r| r == crate::auth::ALL_REPOS)
    {
        return Err(RestError::forbidden(format!(
            "adapter `{language}` runs an external program on the server: it requires an admin \
             token granted on every repo (`*`)"
        )));
    }
    let agent_id = match body.agent_id {
        None => claims.agent_id.clone(),
        Some(agent) => {
            let agent = agent.trim().to_string();
            if agent.is_empty()
                || agent.len() > MAX_AGENT_ID_LEN
                || agent.chars().any(char::is_control)
            {
                return Err(RestError::bad_request(format!(
                    "agent_id must be 1..={MAX_AGENT_ID_LEN} printable characters"
                )));
            }
            agent
        }
    };
    let request = AddAdaptersRequest {
        adapters: specs,
        promote: body.promote.unwrap_or(true),
        agent_id,
    };
    let outcome = blocking(backend, move |b| b.add_adapters(&repo_id, &claims, request)).await?;
    Ok(ok_json(
        StatusCode::OK,
        json!({
            "ok": true,
            "repo_id": outcome.repo_id,
            "adapters_added": promote::specs_json(&outcome.adapters_added),
            "adapters": promote::specs_json(&outcome.adapters),
            "promoted_containers": outcome.promoted_containers,
            "symbols_created": outcome.symbols_created,
            "commit_id": outcome.commit_id,
        }),
    ))
}

/// REST routes over any [`RestBackend`] (tests mount it on a fake backend).
pub fn router<B: RestBackend>() -> Router<B> {
    // @sace-calls list_txs @sace-calls adopt_tx @sace-calls tx_export
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz::<B>))
        .route("/v1/repos", get(list_repos::<B>).post(register_repo::<B>))
        .route("/v1/repos/new", post(new_project::create_new_project::<B>))
        .route("/v1/repos/{repo}/head", get(head::<B>))
        .route("/v1/repos/{repo}/import-status", get(import_status::<B>))
        .route("/v1/repos/{repo}/search", get(search::<B>))
        .route("/v1/repos/{repo}/grep", get(grep::<B>))
        .route("/v1/repos/{repo}/callers/{symbol_id}", get(callers::<B>))
        .route("/v1/repos/{repo}/graph_health", get(graph_health::<B>))
        .route("/v1/repos/{repo}/unresolved", get(list_unresolved::<B>))
        .route("/v1/repos/{repo}/diff", get(diff::<B>))
        .route(
            "/v1/repos/{repo}/commits",
            get(crate::history_api::repo_commits::<B>),
        )
        .route(
            "/v1/repos/{repo}/commits/{commit_id}",
            get(commit_info::<B>),
        )
        .route("/v1/repos/{repo}/symbols/{symbol_id}", get(symbol::<B>))
        .route(
            "/v1/repos/{repo}/branches",
            get(list_branches::<B>).post(create_branch::<B>),
        )
        .route(
            "/v1/repos/{repo}/branches/{*name}",
            axum::routing::delete(delete_branch::<B>),
        )
        .route("/v1/repos/{repo}/adapters", post(add_adapters::<B>))
        .route(
            "/v1/repos/{repo}/tx",
            get(list_txs::<B>).post(begin_tx::<B>),
        )
        .route(
            "/v1/repos/{repo}/tx/{tx_id}",
            get(get_tx::<B>).delete(abort_tx::<B>),
        )
        .route(
            "/v1/repos/{repo}/tx/{tx_id}/heartbeat",
            post(heartbeat_tx::<B>),
        )
        .route("/v1/repos/{repo}/tx/{tx_id}/adopt", post(adopt_tx::<B>))
        .route("/v1/repos/{repo}/tx/{tx_id}/diff", get(tx_diff::<B>))
        .route("/v1/repos/{repo}/tx/{tx_id}/export", get(tx_export::<B>))
        .route(
            "/v1/repos/{repo}/tx/{tx_id}/preview",
            get(tx_preview::<B>).post(tx_preview::<B>),
        )
        .route("/v1/repos/{repo}/git/status", get(git::git_status::<B>))
        .route("/v1/repos/{repo}/git/pull", post(git::git_pull::<B>))
        .route("/v1/repos/{repo}/git/pr", post(git::git_pr::<B>))
        .route("/v1/repos/{repo}/deps", post(deps::manage_deps::<B>))
        .route(
            "/v1/repos/{repo}/git/commits",
            get(crate::history_api::repo_git_commits::<B>),
        )
        .route(
            "/v1/repos/{repo}/git/commits/{sha}/diff",
            get(crate::history_api::repo_git_commit_diff::<B>),
        )
        .route("/v1/admin/reload", post(admin_reload::<B>))
}

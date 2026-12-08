//! Request preparation, transaction-ownership validation, and pipeline execution for `POST /v1/sgp`.

use super::session::{ClaimGuard, IdempotencyScope, RamIdempotencyClaim, SgpSessionTable};
use super::{
    IdempotencyClaim, SgpBackend, SgpEnv, SgpSessionSeen, TxBindingState, required_role, rpc_code,
    sgp_error_response, tool_response,
};
use crate::auth::{AgentClaims, Role};
use crate::heavy_lane::blocking;
use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};
use std::sync::{Arc, PoisonError};

#[derive(Clone)]
pub(super) struct SgpCallCtx<E> {
    pub(super) env: E,
    pub(super) claims: AgentClaims,
    pub(super) repo_id: String,
    pub(super) client_session_key: String,
    pub(super) scoped_session_id: String,
    pub(super) session_tag: String,
    pub(super) client_name: Option<String>,
    pub(super) backend: Arc<dyn SgpBackend>,
    pub(super) table: Arc<SgpSessionTable>,
}

enum TxAccess {
    Owned,
    Expired,
    Refused,
}

pub(super) fn session_seen<'a, E>(
    ctx: &'a SgpCallCtx<E>,
    tx_label: Option<&'a str>,
) -> SgpSessionSeen<'a> {
    SgpSessionSeen {
        repo_id: &ctx.repo_id,
        agent_id: &ctx.claims.agent_id,
        session_tag: &ctx.session_tag,
        client_name: ctx.client_name.as_deref(),
        tx_label,
        now_ms: 0,
    }
}

pub(super) fn prepare_sgp_request<E: SgpEnv>(
    ctx: &SgpCallCtx<E>,
    pipeline: &Value,
    idempotency_key: Option<&str>,
    fingerprint: &str,
) -> Result<Option<ClaimGuard>, Box<Response>> {
    // Reject foreign-session / foreign-agent access to any known tx_id BEFORE consulting
    // the idempotency log (Model 20 invNoCrossSessionAliasing): a sibling session sharing the
    // same Bearer token must never replay or probe another session's recorded commit reply.
    if let Some(tx) = pipeline.pointer("/tx/tx_id")
        && !tx.is_null()
    {
        let Some(tx_id) = tx.as_u64() else {
            return Err(Box::new(sgp_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_params",
                "`tx.tx_id` must be a non-negative integer",
                None,
            )));
        };
        let is_foreign = if let Some(owner) = ctx.table.tx_owner(&ctx.repo_id, tx_id) {
            owner.agent_id != ctx.claims.agent_id || owner.session_id != ctx.scoped_session_id
        } else if let Some(binding) = ctx.backend.tx_binding(tx_id) {
            binding.agent_id != ctx.claims.agent_id || binding.session_id != ctx.scoped_session_id
        } else {
            false
        };
        if is_foreign {
            return Err(Box::new(sgp_error_response(
                StatusCode::FORBIDDEN,
                "forbidden",
                // @sace-calls tx_ownership_error
                tx_ownership_error(ctx, tx_id),
                None,
            )));
        }
    }

    let scope = idempotency_key.map(|key| IdempotencyScope {
        repo_id: ctx.repo_id.clone(),
        agent_id: ctx.claims.agent_id.clone(),
        session_id: ctx.scoped_session_id.clone(),
        key: key.to_owned(),
    });
    if let Some(scope) = &scope {
        if let Some(log) = ctx.backend.idempotency_log() {
            let durable_key = scope.durable_key();
            match log.claim(&scope.agent_id, &durable_key, fingerprint) {
                IdempotencyClaim::Fresh => {}
                IdempotencyClaim::Replay(stored) => {
                    return Err(Box::new(replay_stored_response(stored)));
                }
                IdempotencyClaim::InFlight => {
                    return Err(Box::new(sgp_error_response(
                        StatusCode::CONFLICT,
                        "idempotency_in_flight",
                        "a request with this `Idempotency-Key` is still executing",
                        None,
                    )));
                }
                IdempotencyClaim::Mismatch => {
                    return Err(Box::new(sgp_error_response(
                        StatusCode::CONFLICT,
                        "idempotency_conflict",
                        "`Idempotency-Key` was already used for a different request",
                        None,
                    )));
                }
                IdempotencyClaim::Unavailable(err) => {
                    return Err(Box::new(sgp_error_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "idempotency_unavailable",
                        format!("idempotency log unavailable: {err}"),
                        None,
                    )));
                }
            }
        } else {
            match ctx.table.claim_idempotent(scope, fingerprint) {
                RamIdempotencyClaim::Fresh => {}
                RamIdempotencyClaim::Replay(status, body) => {
                    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
                    return Err(Box::new((status, Json(body)).into_response()));
                }
                RamIdempotencyClaim::InFlight => {
                    return Err(Box::new(sgp_error_response(
                        StatusCode::CONFLICT,
                        "idempotency_in_flight",
                        "a request with this `Idempotency-Key` is still executing",
                        None,
                    )));
                }
                RamIdempotencyClaim::Conflict => {
                    return Err(Box::new(sgp_error_response(
                        StatusCode::CONFLICT,
                        "idempotency_conflict",
                        "`Idempotency-Key` was already used for a different request",
                        None,
                    )));
                }
            }
        }
    }

    let claim = scope.map(|scope| {
        ClaimGuard::new(
            Arc::clone(&ctx.backend),
            Arc::clone(&ctx.table),
            scope,
            fingerprint.to_owned(),
        )
    });

    if let Some(tx) = pipeline.pointer("/tx/tx_id")
        && !tx.is_null()
        && let Some(tx_id) = tx.as_u64()
    {
        let refusal = match tx_access(ctx, tx_id) {
            TxAccess::Owned => None,
            TxAccess::Expired => {
                ctx.table.release_tx(&ctx.repo_id, tx_id);
                let mut extra = Map::new();
                extra.insert("tx_id".into(), json!(tx_id));
                extra.insert("tx_alive".into(), json!(false));
                Some(sgp_error_response(
                    StatusCode::GONE,
                    "lease_expired",
                    format!(
                        "tx {tx_id} lease expired: the transaction is gone; start a new transaction"
                    ),
                    Some(extra),
                ))
            }
            TxAccess::Refused => Some(sgp_error_response(
                StatusCode::FORBIDDEN,
                "forbidden",
                // @sace-calls tx_ownership_error
                tx_ownership_error(ctx, tx_id),
                None,
            )),
        };
        if let Some(refusal) = refusal {
            if let Some(claim) = claim {
                claim.abandon();
            }
            return Err(Box::new(refusal));
        }
    }

    Ok(claim)
}

fn replay_stored_response(stored: Value) -> Response {
    if let (Some(status), Some(body)) = (
        stored
            .get("status")
            .and_then(Value::as_u64)
            .and_then(|s| u16::try_from(s).ok()),
        stored.get("body"),
    ) {
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
        return (status, Json(body.clone())).into_response();
    }
    (StatusCode::OK, Json(stored)).into_response()
}

fn tx_ownership_error<E>(ctx: &SgpCallCtx<E>, tx_id: u64) -> String {
    let base = format!(
        "tx {tx_id} is not an open transaction of this session (agent `{}`)",
        ctx.claims.agent_id
    );
    if ctx.claims.role != Role::Admin {
        return base;
    }
    let owner_agent = ctx
        .table
        .tx_owner(&ctx.repo_id, tx_id)
        .map(|owner| owner.agent_id)
        .or_else(|| {
            ctx.backend
                .tx_binding(tx_id)
                .filter(|binding| binding.state == TxBindingState::Open)
                .map(|binding| binding.agent_id)
        });
    if let Some(owner) = owner_agent {
        format!(
            "{base}; owned by agent `{owner}` in another session — inspect with `sgp tx show \
             {tx_id}` / `sgp tx diff {tx_id}`, adopt ownership with `sgp tx adopt {tx_id}` (add \
             `--force` if its lease is still active), export with `sgp tx export {tx_id}`, or \
             abort with `sgp tx abort {tx_id}`"
        )
    } else {
        format!(
            "{base}; run `sgp tx list` to view open transactions or `sgp tx adopt {tx_id}` to \
             take over an orphaned transaction"
        )
    }
}

fn tx_access<E>(ctx: &SgpCallCtx<E>, tx_id: u64) -> TxAccess {
    let agent = ctx.claims.agent_id.as_str();
    let session = ctx.scoped_session_id.as_str();
    if let Some(owner) = ctx.table.tx_owner(&ctx.repo_id, tx_id) {
        return if owner.agent_id == agent && owner.session_id == session {
            TxAccess::Owned
        } else {
            TxAccess::Refused
        };
    }
    match ctx.backend.tx_binding(tx_id) {
        Some(b) if b.agent_id == agent && b.session_id == session => match b.state {
            TxBindingState::Open => {
                ctx.table
                    .record_tx(&ctx.repo_id, tx_id, agent, session, Some(&b.ref_name));
                TxAccess::Owned
            }
            TxBindingState::Expired => TxAccess::Expired,
            TxBindingState::Closed => TxAccess::Refused,
        },
        _ => TxAccess::Refused,
    }
}

/// Whether an SGP pipeline has a step that exports or synchronizes a repository.
fn is_heavy_pipeline(pipeline: &Value) -> bool {
    pipeline["steps"].as_array().is_some_and(|steps| {
        steps.iter().any(|step| {
            step["op"].as_str().is_some_and(|op| {
                matches!(op, "pr" | "export_git") || crate::scheduler::git_tool_may_sync_sources(op)
            })
        })
    })
}

/// Run [`execute_sgp_pipeline`] off the async workers, using the heavy-work thread for Git jobs.
pub(super) async fn spawn_sgp_pipeline<E: SgpEnv>(
    ctx: SgpCallCtx<E>,
    pipeline: Value,
) -> Result<sace_sgp::ToolResponse, String> {
    let heavy = is_heavy_pipeline(&pipeline);
    blocking(heavy, move || execute_sgp_pipeline(&ctx, &pipeline)).await
}

pub(super) fn execute_sgp_pipeline<E: SgpEnv>(
    ctx: &SgpCallCtx<E>,
    pipeline: &Value,
) -> sace_sgp::ToolResponse {
    let requested_ref = pipeline.pointer("/tx/ref").and_then(Value::as_str);
    let tx_id = pipeline.pointer("/tx/tx_id").and_then(Value::as_u64);
    let tx_ref = tx_id
        .and_then(|id| ctx.table.tx_owner(&ctx.repo_id, id))
        .and_then(|owner| owner.ref_name);
    let siblings = tx_id.map_or_else(Vec::new, |id| ctx.env.active_tx_siblings(&ctx.repo_id, id));
    let session_state =
        ctx.table
            .session_state(&ctx.scoped_session_id, &ctx.repo_id, &ctx.claims.agent_id);
    let mut local_state = session_state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    let mut response = sace_sgp::sgp::run_hosted(pipeline, &mut local_state, |tool, args| {
        run_sgp_step(ctx, tool, &args)
    });
    let ref_name = tx_ref
        .as_deref()
        .or(requested_ref)
        .or_else(|| local_state.active_ref())
        .unwrap_or("main")
        .to_owned();
    {
        let mut guard = session_state.lock().unwrap_or_else(PoisonError::into_inner);
        *guard = local_state;
    }
    if !siblings.is_empty() {
        response.result["active_siblings"] = json!(siblings);
    }
    if response.ok
        && let Some(context) = branch_context(ctx, &ref_name)
    {
        response.result["branch_context"] = context;
    }
    response
}

pub(super) fn classify_sgp_response<E: SgpEnv>(
    ctx: &SgpCallCtx<E>,
    pipeline: &Value,
    response: &sace_sgp::ToolResponse,
) -> (StatusCode, Value, Option<u64>, bool, bool) {
    let body = serde_json::to_value(response).unwrap_or_else(|e| {
        json!({
            "ok": false,
            "error": { "code": "internal_error", "message": e.to_string() },
        })
    });
    if response.ok {
        return (StatusCode::OK, body, None, false, false);
    }
    let err = response.result.get("error");
    let code = err
        .and_then(|e| e.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let detail_code = err
        .and_then(|e| e.pointer("/detail/code"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let retry_after_ms = err
        .and_then(|e| e.get("retry_after_ms"))
        .and_then(Value::as_u64);
    if retry_after_ms.is_some()
        || matches!(
            code,
            "budget_full"
                | "pressure_red"
                | "sqlite_busy"
                | "transient_backpressure"
                | "overloaded"
        )
        || matches!(
            detail_code,
            "budget_full"
                | "pressure_red"
                | "sqlite_busy"
                | "transient_backpressure"
                | "overloaded"
        )
    {
        let secs = retry_after_ms.map_or(1, |ms| ms.div_ceil(1_000).max(1));
        return (StatusCode::TOO_MANY_REQUESTS, body, Some(secs), true, true);
    }
    if code == "lease_expired" || detail_code == "lease_expired" {
        if let Some(tx_id) = pipeline.pointer("/tx/tx_id").and_then(Value::as_u64) {
            ctx.table.release_tx(&ctx.repo_id, tx_id);
        }
        return (StatusCode::GONE, body, None, true, false);
    }
    if code == "tx_busy" || detail_code == "tx_busy" {
        return (StatusCode::CONFLICT, body, None, true, true);
    }
    if matches!(code, "forbidden" | "policy_denied")
        || matches!(detail_code, "forbidden" | "policy_denied")
    {
        return (StatusCode::FORBIDDEN, body, None, true, false);
    }
    (StatusCode::OK, body, None, true, false)
}

fn run_sgp_step<E: SgpEnv>(
    ctx: &SgpCallCtx<E>,
    tool: &str,
    raw_args: &Value,
) -> sace_sgp::ToolResponse {
    let mut args = match raw_args {
        Value::Null => Map::new(),
        Value::Object(map) => map.clone(),
        _ => {
            return step_error(
                "invalid_params",
                "step arguments must be a JSON object",
                None,
            );
        }
    };
    let needed = if tool == "export_pr" && args.get("export_dir").is_some_and(|v| !v.is_null()) {
        Role::Admin
    } else {
        required_role(tool)
    };
    if ctx.claims.role < needed {
        return step_error(
            "forbidden",
            format!(
                "tool `{tool}` requires role {needed:?}; agent `{}` has {:?}",
                ctx.claims.agent_id, ctx.claims.role
            ),
            None,
        );
    }
    args.remove("display_sub_agent");
    if tool == "begin_tx" {
        if let Some(sub_agent) = args
            .get("agent_id")
            .and_then(Value::as_str)
            .or(ctx.client_name.as_deref())
            && crate::status_ui::StatusRuntime::valid_sub_agent(&ctx.claims.agent_id, sub_agent)
        {
            args.insert("display_sub_agent".to_owned(), Value::from(sub_agent));
        }
        args.insert(
            "agent_id".to_owned(),
            Value::String(ctx.claims.agent_id.clone()),
        );
    }
    if let Some(tx) = args.get("tx_id")
        && !tx.is_null()
    {
        match tx.as_u64() {
            None => {
                return step_error(
                    "invalid_params",
                    "`tx_id` must be a non-negative integer",
                    None,
                );
            }
            Some(tx_id) => match tx_access(ctx, tx_id) {
                TxAccess::Owned => {}
                TxAccess::Expired => {
                    ctx.table.release_tx(&ctx.repo_id, tx_id);
                    return step_error(
                        "lease_expired",
                        format!("tx {tx_id} lease expired: the transaction is gone"),
                        None,
                    );
                }
                TxAccess::Refused => {
                    return step_error(
                        "forbidden",
                        // @sace-calls tx_ownership_error
                        tx_ownership_error(ctx, tx_id),
                        None,
                    );
                }
            },
        }
    }

    let msg = json!({
        "jsonrpc": "2.0",
        "id": null,
        "method": "tools/call",
        "params": { "name": tool, "arguments": Value::Object(args.clone()) },
    });
    let started_ms = ctx.env.now_ms();
    let reply =
        Arc::clone(&ctx.backend).handle_hosted_jsonrpc(&ctx.scoped_session_id, &msg, &ctx.claims);
    let elapsed_ms = ctx.env.now_ms().saturating_sub(started_ms);
    let Some(reply) = reply else {
        return step_error(
            "internal_error",
            format!("tool `{tool}` returned no response"),
            None,
        );
    };

    if let Some(resp_val) = tool_response(&reply) {
        ctx.env.record_tool(tool, Some(&resp_val), elapsed_ms);
        after_step(ctx, tool, &args, &resp_val);
        if let Ok(parsed) = serde_json::from_value::<sace_sgp::ToolResponse>(resp_val) {
            return parsed;
        }
    }

    let error = &reply["error"];
    let rpc = error["code"].as_i64();
    if rpc == Some(rpc_code::LEASE_EXPIRED)
        && let Some(tx_id) = args.get("tx_id").and_then(Value::as_u64)
    {
        ctx.table.release_tx(&ctx.repo_id, tx_id);
    }
    let code = match rpc {
        Some(rpc_code::FORBIDDEN) => "forbidden",
        Some(rpc_code::POLICY_DENIED) => "policy_denied",
        Some(rpc_code::LEASE_EXPIRED) => "lease_expired",
        Some(rpc_code::TX_BUSY) => "tx_busy",
        Some(rpc_code::OVERLOADED) => error
            .pointer("/data/reason")
            .and_then(Value::as_str)
            .unwrap_or("overloaded"),
        _ => "backend_error",
    };
    let mut err_obj = Map::new();
    err_obj.insert("code".into(), error["code"].clone());
    err_obj.insert(
        "message".into(),
        Value::String(
            error["message"]
                .as_str()
                .unwrap_or("tool returned an error")
                .to_owned(),
        ),
    );
    if !error["data"].is_null() {
        err_obj.insert("data".into(), error["data"].clone());
    }
    sace_sgp::ToolResponse {
        ok: false,
        warnings: sace_engine::WarningDelivery::default(),
        result: json!({
            "code": code,
            "error": Value::Object(err_obj),
        }),
    }
}

fn step_error(
    code: &'static str,
    message: impl Into<String>,
    data: Option<Value>,
) -> sace_sgp::ToolResponse {
    let mut err_obj = Map::new();
    err_obj.insert("code".into(), json!(code));
    err_obj.insert("message".into(), json!(message.into()));
    if let Some(data) = data {
        err_obj.insert("data".into(), data);
    }
    sace_sgp::ToolResponse {
        ok: false,
        warnings: sace_engine::WarningDelivery::default(),
        result: json!({
            "code": code,
            "error": Value::Object(err_obj),
        }),
    }
}

fn after_step<E: SgpEnv>(
    ctx: &SgpCallCtx<E>,
    tool: &str,
    args: &Map<String, Value>,
    response: &Value,
) {
    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        return;
    }
    let result = response.get("result").unwrap_or(&Value::Null);
    match tool {
        "begin_tx" => {
            if let Some(tx_id) = result.get("tx_id").and_then(Value::as_u64) {
                ctx.table.record_tx(
                    &ctx.repo_id,
                    tx_id,
                    &ctx.claims.agent_id,
                    &ctx.scoped_session_id,
                    Some(args.get("ref").and_then(Value::as_str).unwrap_or("main")),
                );
            }
            if let Some(label) = args.get("display_sub_agent").and_then(Value::as_str) {
                let mut seen = session_seen(ctx, Some(label));
                seen.now_ms = ctx.env.now_ms();
                ctx.env.record_sgp_session(&seen);
            }
        }
        "commit" | "abort" => {
            if let Some(tx_id) = args.get("tx_id").and_then(Value::as_u64) {
                ctx.table.release_tx(&ctx.repo_id, tx_id);
            }
        }
        _ => {}
    }
    if matches!(tool, "commit" | "merge_branches" | "approve_merge")
        && let Some(commit_id) = result.get("commit_id").and_then(Value::as_str)
    {
        let changed: Vec<String> = result
            .get("written_symbols")
            .and_then(Value::as_array)
            .map(|ids| {
                ids.iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let _ = ctx
            .env
            .publish_commit(&ctx.repo_id, commit_id, &ctx.claims.agent_id, changed);
    }
}

fn branch_context<E: SgpEnv>(ctx: &SgpCallCtx<E>, ref_name: &str) -> Option<Value> {
    if ctx
        .table
        .lock()
        .sessions
        .get(&ctx.scoped_session_id)?
        .branches
        .get(ref_name)
        == Some(&true)
    {
        return None;
    }
    let read = |tool: &str, arguments: Value| {
        let query = json!({
            "jsonrpc": "2.0", "id": null, "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        });
        let reply = ctx.backend.handle_authenticated_jsonrpc(
            &ctx.scoped_session_id,
            &query,
            &ctx.claims,
        )?;
        tool_response(&reply)
    };
    let resolved = read("head", json!({ "ref": ref_name }))?;
    if resolved.pointer("/result/resolved_from")?.as_str()? != "ref" {
        return None;
    }
    let head = resolved.pointer("/result/commit_id")?.as_str()?;
    let history = read("log_commits", json!({ "ref": head, "limit": 3 }));
    let recent: Vec<_> = history
        .as_ref()
        .and_then(|h| h.pointer("/result/commits")?.as_array())
        .into_iter()
        .flatten()
        .take(3)
        .filter_map(|commit| {
            let id = commit["commit_id"].as_str()?;
            let message = commit["message"].as_str().unwrap_or_default();
            let message: String = message
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(80)
                .collect();
            let mut summary = json!({ "commit_id": id });
            if !message.is_empty() {
                summary["message"] = json!(message);
            }
            Some(summary)
        })
        .collect();

    let siblings = {
        let mut table = ctx.table.lock();
        let session = table.sessions.get_mut(&ctx.scoped_session_id)?;
        let delivered = session.branches.entry(ref_name.to_owned()).or_default();
        if std::mem::replace(delivered, true) {
            return None;
        }
        table
            .sessions
            .iter()
            .filter(|(id, session)| {
                *id != &ctx.scoped_session_id
                    && session.repo_id == ctx.repo_id
                    && session.branches.contains_key(ref_name)
            })
            .count()
    };
    let mut context = json!({ "ref": ref_name, "head_commit": head });
    if !recent.is_empty() {
        context["recent_commits"] = json!(recent);
    }
    if siblings > 0 {
        context["active_sibling_sessions"] = json!(siblings);
    }
    Some(context)
}

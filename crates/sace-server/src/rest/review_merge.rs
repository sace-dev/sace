//! REST endpoints for the bound `ReviewPacket` merge workflow (issue #25):
//!
//! - `POST /v1/repos/{repo}/merge/propose` (`Role::Commit`): dry-run merge preview + canonical
//!   `ReviewPacket` + immutable proposal stored on the repo's SGP runtime (never mutates target ref).
//! - `POST /v1/repos/{repo}/merge/approve` (`Role::Admin`): verifies exact `packet_digest`
//!   (`409 StaleReview` on drift) and `expected_head` CAS (`409 HeadMoved`), then atomically
//!   commits the merge onto the target ref and publishes a commit event.

use super::app_backend::repo_handle;
use super::handlers::{authorize, blocking, ok_json, parse_body, path_error};
use super::types::{RestError, RestResult};
use crate::AppState;
use crate::auth::{AgentClaims, Role};
use crate::registry::RepoHandle;
use crate::sgp_http::{SgpBackend, SgpEnv};
use axum::body::Bytes;
use axum::extract::rejection::PathRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use sace_model::review_packet::BranchProtection;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

#[cfg(test)]
mod tests;

/// `POST /v1/repos/{repo}/merge/propose` request body.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProposeMergeRequest {
    source_ref: Option<String>,
    commits: Option<Vec<String>>,
    target_ref: Option<String>,
    resolutions: Option<Value>,
    #[serde(default)]
    verification_digests: BTreeMap<String, String>,
    #[serde(default)]
    protection_rules: Vec<BranchProtection>,
}

/// `POST /v1/repos/{repo}/merge/approve` request body.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApproveMergeRequest {
    proposal_id: String,
    packet_digest: String,
    expected_head: String,
}

fn propose_tool_params(request: &ProposeMergeRequest) -> Value {
    let mut map = Map::new();
    if let Some(source_ref) = &request.source_ref {
        map.insert("source_ref".into(), json!(source_ref));
    }
    if let Some(commits) = &request.commits {
        map.insert("commits".into(), json!(commits));
    }
    if let Some(target_ref) = &request.target_ref {
        map.insert("target_ref".into(), json!(target_ref));
    }
    if let Some(resolutions) = &request.resolutions {
        map.insert("resolutions".into(), resolutions.clone());
    }
    if !request.verification_digests.is_empty() {
        map.insert(
            "verification_digests".into(),
            json!(request.verification_digests),
        );
    }
    if !request.protection_rules.is_empty() {
        map.insert("protection_rules".into(), json!(request.protection_rules));
    }
    Value::Object(map)
}

fn review_tool_error(result: &Value) -> RestError {
    let message = result
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("review merge tool failed");
    let code = result
        .get("error_code")
        .and_then(Value::as_str)
        .or_else(|| result.get("code").and_then(Value::as_str))
        .unwrap_or("");
    let detail: Map<String, Value> = result
        .as_object()
        .map(|obj| {
            obj.iter()
                .filter(|(k, _)| !matches!(k.as_str(), "error" | "code" | "error_code"))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect()
        })
        .unwrap_or_default();
    let with_detail = |err: RestError| {
        if detail.is_empty() {
            err
        } else {
            err.with_detail(detail)
        }
    };
    match code {
        "StaleReview" | "stale_review" => {
            with_detail(RestError::new(StatusCode::CONFLICT, "StaleReview", message))
        }
        "HeadMoved" | "head_moved" => {
            with_detail(RestError::new(StatusCode::CONFLICT, "HeadMoved", message))
        }
        "ProposalNotFound" | "proposal_not_found" => with_detail(RestError::new(
            StatusCode::NOT_FOUND,
            "proposal_not_found",
            message,
        )),
        "UnauthorizedApprover" | "forbidden" => with_detail(RestError::new(
            StatusCode::FORBIDDEN,
            "UnauthorizedApprover",
            message,
        )),
        "ProtectedRefViolation" | "protected_ref_violation" => with_detail(RestError::new(
            StatusCode::FORBIDDEN,
            "ProtectedRefViolation",
            message,
        )),
        "POLICY_DENIED" | "policy_denied" => with_detail(RestError::new(
            StatusCode::FORBIDDEN,
            "POLICY_DENIED",
            message,
        )),
        "MergeConflict" | "merge_conflict" => with_detail(RestError::new(
            StatusCode::CONFLICT,
            "merge_conflict",
            message,
        )),
        _ => RestError::from_tool_error(message),
    }
}

fn call_review_tool_on_runtime(
    handle: &RepoHandle,
    claims: &AgentClaims,
    tool: &str,
    params: &Value,
) -> Result<Value, RestError> {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": params },
    });
    let reply = handle
        .handle_authenticated_jsonrpc(&format!("rest:{}", claims.agent_id), &msg, claims)
        .ok_or_else(|| RestError::internal(format!("`{tool}` produced no reply")))?;
    if let Some(error) = reply.get("error") {
        if let Some(refusal) = RestError::policy_denied(error) {
            return Err(refusal);
        }
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("tool call failed");
        return Err(RestError::from_tool_error(message));
    }
    let text = reply
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .ok_or_else(|| RestError::internal(format!("`{tool}` reply has no content")))?;
    let response: Value = serde_json::from_str(text)
        .map_err(|e| RestError::internal(format!("`{tool}` reply is not JSON: {e}")))?;
    let result = response.get("result").cloned().unwrap_or(Value::Null);
    if response.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(result)
    } else {
        Err(review_tool_error(&result))
    }
}

fn rest_envelope(repo_id: &str, result: Value) -> Value {
    let mut body = Map::new();
    body.insert("ok".into(), Value::Bool(true));
    body.insert("repo_id".into(), Value::String(repo_id.to_owned()));
    if let Value::Object(fields) = result {
        body.extend(fields);
    } else {
        body.insert("result".into(), result);
    }
    Value::Object(body)
}

/// `POST /v1/repos/{repo}/merge/propose` (`Role::Commit`).
pub(super) async fn propose_merge(
    State(state): State<AppState>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    body: Bytes,
) -> RestResult {
    // @sace-calls propose_merge
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&state, &headers, Role::Commit, Some(&repo_id))?;
    let request: ProposeMergeRequest = parse_body(&body, false)?;
    let params = propose_tool_params(&request);
    let response_repo = repo_id.clone();
    let result = blocking(state, move |state| {
        let handle = repo_handle(state, &repo_id)?;
        call_review_tool_on_runtime(&handle, &claims, "propose_merge", &params)
    })
    .await?;
    Ok(ok_json(
        StatusCode::CREATED,
        rest_envelope(&response_repo, result),
    ))
}

/// `POST /v1/repos/{repo}/merge/approve` (`Role::Admin`).
pub(super) async fn approve_merge(
    State(state): State<AppState>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    body: Bytes,
) -> RestResult {
    // @sace-calls approve_merge
    let Path(repo_id) = path.map_err(|e| path_error(&e))?;
    let claims = authorize(&state, &headers, Role::Admin, Some(&repo_id))?;
    let request: ApproveMergeRequest = parse_body(&body, false)?;
    let params = json!({
        "proposal_id": request.proposal_id,
        "packet_digest": request.packet_digest,
        "expected_head": request.expected_head,
    });
    let response_repo = repo_id.clone();
    let result = blocking(state, move |state| {
        let handle = repo_handle(state, &repo_id)?;
        let result = call_review_tool_on_runtime(&handle, &claims, "approve_merge", &params)?;
        if let Some(commit_id) = result.get("commit_id").and_then(Value::as_str) {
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
            let _ = SgpEnv::publish_commit(state, &repo_id, commit_id, &claims.agent_id, changed);
        }
        Ok(result)
    })
    .await?;
    Ok(ok_json(
        StatusCode::OK,
        rest_envelope(&response_repo, result),
    ))
}

//! Tool call parsing and structured reply helpers for [`super::SgpRuntime`].

use super::{
    LeaseLink, SGP_MAX_RETRIES, SGP_MAX_SESSIONS, SGP_MAX_STAGED_PER_TX, SGP_MAX_WARNINGS,
    descriptor,
};
use crate::auth::AgentClaims;
use crate::compiler_pool::{CompilerPoolError, Phase2Path};
use crate::sgp_http::{rpc_code, rpc_error, tool_response};
use sace_engine::{Clock, CommitError};
use sace_sgp::{SgpServer, SharedDepCache, ToolResponse};
use serde_json::{Map, Value, json};
use std::sync::Arc;

/// A fresh [`SgpServer`] with this server's limits: the stateful one of [`SgpRuntime::open`]
/// and every pooled reader, all sharing `dep_cache`.
pub(super) fn sgp_server(
    clock: &Arc<dyn Clock>,
    repo_root: Option<&std::path::PathBuf>,
    tx_warn_threshold: usize,
    dep_cache: &SharedDepCache,
    branch_audit: &sace_sgp::branches::SharedBranchAudit,
) -> SgpServer {
    let server = SgpServer::with_limits(
        SGP_MAX_RETRIES,
        SGP_MAX_WARNINGS,
        SGP_MAX_SESSIONS,
        SGP_MAX_STAGED_PER_TX,
    )
    .with_stable_pin_prefix("sgp-server")
    .with_clock(Arc::clone(clock))
    .with_tx_warn_threshold(tx_warn_threshold)
    .with_shared_dep_cache(dep_cache.clone())
    .with_shared_branch_audit(branch_audit.clone());
    match repo_root {
        Some(root) => server.with_repo_root(root.clone()),
        None => server,
    }
}

/// A parsed `tools/call` request.
pub(super) struct ToolCall<'a> {
    pub(super) id: Value,
    pub(super) tool: &'a str,
    pub(super) args: &'a Value,
    pub(super) tx_id: Option<u64>,
    pub(super) claims: Option<&'a AgentClaims>,
}

impl<'a> ToolCall<'a> {
    pub(super) fn policy_scope(&self) -> sace_model::policy::CallerPolicyScope {
        self.claims.map_or_else(
            sace_model::policy::CallerPolicyScope::unrestricted_admin,
            AgentClaims::policy_scope,
        )
    }

    pub(super) fn parse(msg: &'a Value) -> Option<Self> {
        if msg.get("method").and_then(Value::as_str) != Some("tools/call") {
            return None;
        }
        let id = msg.get("id")?.clone();
        let params = msg.get("params")?;
        let tool = params.get("name").and_then(Value::as_str)?;
        let args = params.get("arguments").unwrap_or(&Value::Null);
        Some(Self {
            id,
            tool,
            args,
            tx_id: args.get("tx_id").and_then(Value::as_u64),
            claims: None,
        })
    }
}

/// `true` when `warnings` is the empty `WarningDelivery` (`shown: []`, `overflow_count: 0`, no
/// sibling advisories).
pub(super) fn is_empty_warnings(warnings: &Value) -> bool {
    let shown_empty = warnings
        .get("shown")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty);
    let overflow_zero = warnings
        .get("overflow_count")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        == 0;
    let siblings_empty = warnings
        .get("sibling_additions")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    let branch_empty = warnings
        .get("branch_additions")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    let reused_empty = warnings
        .get("sibling_additions_reused")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        == 0;
    let overlaps_empty = warnings
        .get("in_flight_overlap")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty);
    shown_empty && overflow_zero && siblings_empty && branch_empty && reused_empty && overlaps_empty
}

/// A `tools/call` reply envelope (`ToolResponse` JSON as the single text content item).
pub(super) fn tool_reply(id: Value, ok: bool, warnings: Value, result: Value) -> Value {
    let mut response = Map::new();
    response.insert("ok".into(), Value::Bool(ok));
    if !is_empty_warnings(&warnings) {
        response.insert("warnings".into(), warnings);
    }
    response.insert("result".into(), result);
    let text = serde_json::to_string(&Value::Object(response)).unwrap_or_default();
    let mut envelope = Map::new();
    envelope.insert("jsonrpc".into(), Value::from("2.0"));
    envelope.insert("id".into(), id);
    envelope.insert(
        "result".into(),
        json!({ "isError": !ok, "content": [{ "type": "text", "text": text }] }),
    );
    Value::Object(envelope)
}

/// Empty `WarningDelivery`.
pub(super) fn no_warnings() -> Value {
    json!({ "shown": [], "overflow_count": 0 })
}

/// Merge `extra` into the `result` object of a successful tool reply.
pub(super) fn with_result_fields(reply: Value, extra: Map<String, Value>) -> Value {
    let Some(mut response) = tool_response(&reply) else {
        return reply;
    };
    if let Some(Value::Object(result)) = response.get_mut("result") {
        result.extend(extra);
    }
    let ok = response.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let id = reply.get("id").cloned().unwrap_or(Value::Null);
    let warnings = response
        .get("warnings")
        .cloned()
        .unwrap_or_else(no_warnings);
    let result = response.get("result").cloned().unwrap_or(Value::Null);
    tool_reply(id, ok, warnings, result)
}

/// `true` when `reply` is a successful tool call.
pub(super) fn tool_ok(reply: &Value) -> bool {
    tool_response(reply)
        .and_then(|r| r.get("ok").and_then(Value::as_bool))
        .unwrap_or(false)
}

/// Error result of a refused commit whose tx stays open (mirrors `sace-sgp`'s shape).
pub(super) fn commit_failure(
    tx_id: u64,
    message: &str,
    conflict: bool,
    extra: Map<String, Value>,
) -> Value {
    let mut result = Map::new();
    result.insert("error".into(), Value::from(message));
    result.insert("tx_id".into(), json!(tx_id));
    result.insert("tx_alive".into(), Value::Bool(true));
    result.insert("conflict".into(), Value::Bool(conflict));
    result.extend(extra);
    Value::Object(result)
}

pub(super) fn is_conflict(e: &CommitError) -> bool {
    matches!(
        e,
        CommitError::WriteConflict(_)
            | CommitError::ContainerConflict(_)
            | CommitError::ScopeCollision { .. }
            | CommitError::RetriesExhausted { .. }
    )
}

pub(super) fn phase2_path_name(path: Phase2Path) -> &'static str {
    match path {
        Phase2Path::FastForward => "fast_forward",
        Phase2Path::Orthogonal => "orthogonal",
        Phase2Path::Revalidated => "revalidated",
    }
}

pub(super) fn tx_busy_error(id: Value, tx_id: u64) -> Value {
    rpc_error(
        id,
        rpc_code::TX_BUSY,
        format!(
            "tx {tx_id} is committing (or has a staging call in flight); retry once that call \
             finishes"
        ),
    )
}

/// The compiler pool's `429` backpressure refusal of a call on `tx_id` (the tx stays open).
pub(super) fn overloaded_error(id: Value, tx_id: u64, retry_after_secs: u64) -> Value {
    let mut err = rpc_error(
        id,
        rpc_code::OVERLOADED,
        format!("compiler pool overloaded: retry after {retry_after_secs}s"),
    );
    if let Some(obj) = err.get_mut("error").and_then(Value::as_object_mut) {
        obj.insert(
            "data".into(),
            json!({
                "retry_after_secs": retry_after_secs,
                "tx_id": tx_id,
                "tx_alive": true,
                "http_status": 429,
            }),
        );
    }
    err
}

/// The reply to a tx call the compiler pool refused or failed (`Overloaded` -> `429`).
pub(super) fn pool_error_reply(id: Value, tx_id: u64, e: &CompilerPoolError) -> Value {
    match e {
        CompilerPoolError::Overloaded { retry_after_secs } => {
            overloaded_error(id, tx_id, *retry_after_secs)
        }
        other => tool_reply(
            id,
            false,
            no_warnings(),
            json!({ "error": other.to_string(), "tx_id": tx_id }),
        ),
    }
}

/// Tool arguments, defaulting to an empty object when omitted.
pub(super) fn call_arguments(msg: &Value) -> Value {
    msg.pointer("/params/arguments")
        .cloned()
        .unwrap_or_else(|| json!({}))
}

pub(super) fn lease_expired_error(
    id: Value,
    tx_id: u64,
    link: &LeaseLink,
    expired_at: Option<u64>,
) -> Value {
    let mut err = rpc_error(
        id,
        rpc_code::LEASE_EXPIRED,
        format!(
            "tx {tx_id} lease expired (durable tx {}): the transaction is gone; begin_tx again",
            link.durable_tx_id
        ),
    );
    if let Some(obj) = err.get_mut("error").and_then(Value::as_object_mut) {
        obj.insert(
            "data".into(),
            json!({
                "tx_id": tx_id,
                "durable_tx_id": link.durable_tx_id,
                "lease_expires_at_ms": expired_at,
                "http_status": 410,
            }),
        );
    }
    err
}

/// `true` when `call` takes the pooled read path: a [`ToolDescriptor::pooled_read`] call whose `tx_id` is
/// absent or `null`. Any other `tx_id` (even a malformed one) stays on the stateful path, which
/// owns tx-scoped reads and their errors.
pub(super) fn is_pooled_read(call: &ToolCall<'_>) -> bool {
    descriptor(call.tool).pooled_read() && call.args.get("tx_id").is_none_or(Value::is_null)
}

/// Wrap a tool response for the HTTP host, preserving the order of its serialized fields.
pub(super) fn detached_reply(id: &Value, response: &ToolResponse) -> Value {
    let text = serde_json::to_string(response).unwrap_or_default();
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": { "isError": !response.ok, "content": [{ "type": "text", "text": text }] },
    })
}

pub(super) fn authenticated_tool_reply(reply: Value) -> Value {
    let Some(response) = tool_response(&reply) else {
        return reply;
    };
    // A successful reply is not a denial, even when it reports violations (`preview_tx`).
    if response["ok"] == true {
        return reply;
    }
    let result = &response["result"];
    let mut denied = result;
    while let Some(nested) = denied.get("op_error") {
        denied = nested;
    }
    let Some(mut details) = denied["policy_violation"].as_object().cloned() else {
        return reply;
    };
    for key in ["tx_id", "tx_alive", "op_index"] {
        if let Some(value) = result.get(key) {
            details.insert(key.to_owned(), value.clone());
        }
    }
    let message = denied["error"].as_str().unwrap_or("write denied by policy");
    let mut refusal = rpc_error(reply["id"].clone(), rpc_code::POLICY_DENIED, message);
    refusal["error"]["data"] = Value::Object(details);
    refusal
}

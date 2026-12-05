//! Response token budget (#72): successful replies of the potentially unbounded read tools
//! (`list_containers`, `search_symbols`, `grep_graph`, `read_container`, `diff_refs`) are checked
//! against a [`TokenBudget`]. Replies over its hard ceiling are cut down into valid JSON with
//! `truncated: true`, `omitted_items`, `total_bytes` and a narrowing `continuation_hint`.
//!
//! The server-wide budget comes from `SACE_MCP_MAX_RESPONSE_BYTES` (default 25k tokens / 100 KB,
//! `0` = off) or [`SgpServer::with_response_budget`]; a call may pass `max_bytes` (advertised) or
//! `max_tokens` (accepted, not advertised, to keep `tools/list` within its byte budget) to
//! tighten or widen it. Failed calls and every other tool (`commit`, `preview_tx`, `stage_batch`,
//! `diff_tx`, `run_tests`, ...) are never touched, so the diagnostics an agent needs to fix broken
//! code always arrive whole.

use crate::token_budget::{DEFAULT_BYTES_PER_TOKEN, TokenBudget};
use crate::{SgpServer, usize_param};
use serde_json::{Value, json};

/// Tools whose successful replies are budgeted, each with the narrowing hint its marker carries
/// (naming only parameters that tool accepts).
const BUDGETED_TOOLS: [(&str, &str); 5] = [
    (
        "list_containers",
        "reply truncated to fit the response budget: re-run list_containers with a narrower \
         prefix, compact=true or paths_only=true, or pass a larger max_bytes",
    ),
    (
        "search_symbols",
        "reply truncated to fit the response budget: re-run search_symbols with a smaller limit, \
         a path_prefix or a kind filter, or pass a larger max_bytes",
    ),
    (
        "grep_graph",
        "reply truncated to fit the response budget: re-run grep_graph with a more specific \
         pattern, a path_prefix or a smaller limit, or pass a larger max_bytes",
    ),
    (
        "read_container",
        "reply truncated to fit the response budget: re-run read_container without bodies=true \
         for the outline, read single symbols with read_symbol / read_symbols, or pass a larger \
         max_bytes",
    ),
    (
        "diff_refs",
        "Narrow path_prefix, select a commit_id, or raise max_bytes",
    ),
];

/// Smallest per-call `max_bytes` honoured (smaller values are raised to it), so a call always
/// leaves room for the marker plus a useful prefix of the reply.
const MIN_CALL_MAX_BYTES: usize = 1024;

/// The narrowing hint of a budgeted tool (`None`: the tool is never budgeted).
fn budget_hint(tool: &str) -> Option<&'static str> {
    BUDGETED_TOOLS
        .iter()
        .find(|(name, _)| *name == tool)
        .map(|(_, hint)| *hint)
}

/// Per-call hard ceiling in bytes from `max_bytes` and / or `max_tokens` (the tighter wins),
/// raised to [`MIN_CALL_MAX_BYTES`]; `None` when the call passes neither.
fn call_max_bytes(params: &Value) -> Option<usize> {
    let bytes = params
        .get("max_bytes")
        .and_then(Value::as_u64)
        .map(usize_param);
    let tokens = params
        .get("max_tokens")
        .and_then(Value::as_u64)
        .map(|tokens| usize_param(tokens).saturating_mul(DEFAULT_BYTES_PER_TOKEN));
    let tightest = match (bytes, tokens) {
        (Some(bytes), Some(tokens)) => Some(bytes.min(tokens)),
        (bytes, tokens) => bytes.or(tokens),
    };
    tightest.map(|bytes| bytes.max(MIN_CALL_MAX_BYTES))
}

impl SgpServer {
    /// Replace the server-wide response budget (`None` turns the guard off; a call's own
    /// `max_bytes` / `max_tokens` still apply). Defaults to `SACE_MCP_MAX_RESPONSE_BYTES`, else
    /// [`TokenBudget::default`] (25k tokens / 100 KB).
    #[must_use]
    pub fn with_response_budget(mut self, budget: Option<TokenBudget>) -> Self {
        self.response_budget = budget;
        self
    }

    /// The server-wide response budget (`None`: off).
    pub fn response_budget(&self) -> Option<TokenBudget> {
        self.response_budget
    }

    /// `result` of a `tool` call, cut down to the response budget when the call succeeded (`ok`)
    /// and `tool` is budgeted; returned untouched otherwise (errors, staging, commit, preview and
    /// diff diagnostics, test output, ...).
    pub(crate) fn enforce_response_budget(
        &self,
        tool: &str,
        params: &Value,
        ok: bool,
        result: Value,
    ) -> Value {
        let Some(hint) = budget_hint(tool).filter(|_| ok) else {
            return result;
        };
        let budget = match call_max_bytes(params) {
            Some(bytes) => TokenBudget::with_hard_bytes(bytes).ok(),
            None => self.response_budget,
        };
        match budget {
            Some(budget) => budget.enforce(result, hint).value,
            None => result,
        }
    }

    /// Advertise `max_bytes` on every budgeted tool's input schema, tersely: `tools/list` has its
    /// own byte budget (`tool_profiles.rs`), and `max_tokens` stays accepted without being listed.
    pub(crate) fn extend_response_budget_schemas(tools: &mut Value) {
        let Value::Array(all) = tools else {
            return;
        };
        for tool in all {
            let budgeted = tool
                .get("name")
                .and_then(Value::as_str)
                .and_then(budget_hint)
                .is_some();
            if !budgeted {
                continue;
            }
            if let Some(Value::Object(props)) = tool.pointer_mut("/inputSchema/properties") {
                props.insert(
                    "max_bytes".to_owned(),
                    json!({ "type": "integer", "description": "Reply byte cap (default 100000)" }),
                );
            }
        }
    }
}

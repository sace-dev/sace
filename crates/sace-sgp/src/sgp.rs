//! Declarative orchestration over SACE tools.

mod pipeline;
mod schema;
mod targets;

#[cfg(test)]
mod tests;

pub use schema::cargo_suite_fallback;
pub(crate) use schema::{add_inventory_stats, resolve_caller_name};

use crate::sgp_session::SgpSessionState;
use crate::{SgpServer, ToolRequest, ToolResponse};
use pipeline::{Pipeline, begin_pipeline_tx, pause_for_test, resolve_refs};
use sace_engine::{DeferredStage, LanguageAdapter, ObjectStore, StageMode, WarningDelivery};
use schema::{classify_transient_backpressure, extract_retry_after_ms, preflight_step_layout};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors independent boolean SGP transaction flags"
)]
pub(super) struct TxOptions {
    #[serde(rename = "ref")]
    pub(super) ref_name: Option<String>,
    pub(super) tx_id: Option<u64>,
    pub(super) intent: Option<String>,
    pub(super) lease_ms: Option<u64>,
    pub(super) auto_rebase: bool,
    pub(super) auto_abort_on_error: bool,
    pub(super) keep_tx_on_error: bool,
    pub(super) validate: bool,
}

impl Default for TxOptions {
    fn default() -> Self {
        Self {
            ref_name: None,
            tx_id: None,
            intent: None,
            lease_ms: None,
            auto_rebase: true,
            auto_abort_on_error: true,
            keep_tx_on_error: false,
            validate: false,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    #[serde(default)]
    tx: TxOptions,
    #[serde(default)]
    pub(super) validate: bool,
    steps: Vec<Value>,
}

#[derive(Deserialize)]
pub(super) struct Step {
    pub(super) id: Option<String>,
    pub(super) op: Op,
    #[serde(flatten)]
    pub(super) args: Map<String, Value>,
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Op {
    Head,
    Branch,
    List,
    Search,
    Grep,
    Callers,
    Read,
    DepRead,
    Neighborhood,
    Diff,
    Edit,
    Create,
    Delete,
    Rename,
    Imports,
    Test,
    TestStatus,
    Rebase,
    Commit,
    Abort,
    WriteFile,
    Pr,
    Merge,
    Gc,
    Move,
    Preview,
    Impacted,
    ExportGit,
    AuditBloat,
    Split,
    Cleanup,
    CleanupRetire,
    CleanupCancel,
    Replace,
    ProposeMerge,
    ApproveMerge,
    StageBatch,
}

impl Op {
    pub(crate) const NAMES: &[&str] = &[
        "list",
        "head",
        "branch",
        "search",
        "grep",
        "callers",
        "read",
        "dep_read",
        "neighborhood",
        "diff",
        "edit",
        "create",
        "delete",
        "rename",
        "imports",
        "test",
        "test_status",
        "rebase",
        "commit",
        "abort",
        "write_file",
        "pr",
        "merge",
        "gc",
        "move",
        "preview",
        "impacted",
        "export_git",
        "audit_bloat",
        "split",
        "cleanup",
        "cleanup_retire",
        "cleanup_cancel",
        "replace",
        "propose_merge",
        "approve_merge",
        "stage_batch",
    ];

    /// Cleanup tools use step `id` as their selector. Their optional result binding is `step_id`.
    pub(super) const fn binding_key(self) -> &'static str {
        // @sace-calls binding_key
        match self {
            Self::Cleanup | Self::CleanupRetire | Self::CleanupCancel => "step_id",
            _ => "id",
        }
    }

    pub(super) fn needs_tx(self) -> bool {
        matches!(
            self,
            Self::Edit
                | Self::Create
                | Self::Delete
                | Self::Rename
                | Self::Imports
                | Self::Rebase
                | Self::Commit
                | Self::Abort
                | Self::WriteFile
                | Self::Move
                | Self::Replace
                | Self::Preview
                | Self::StageBatch
        )
    }

    pub(super) fn tool(
        self,
        container: bool,
        args: &Map<String, Value>,
        in_tx: bool,
    ) -> &'static str {
        match self {
            Self::Head => "head",
            Self::Branch if args.get("action").and_then(Value::as_str) == Some("create") => {
                "create_branch"
            }
            Self::Branch => "list_branches",
            Self::List => "list_containers",
            Self::Search => "search_symbols",
            Self::Grep => "grep_graph",
            Self::Callers => "callers",
            Self::Read if container => "read_container",
            Self::Read => "read_symbols",
            Self::DepRead => "read_dependency",
            Self::Neighborhood => "read_neighborhood",
            Self::Diff
                if in_tx
                    && !["from", "to", "commit_id"]
                        .iter()
                        .any(|key| args.contains_key(*key)) =>
            {
                "diff_tx"
            }
            Self::Diff => "diff_refs",
            Self::Edit if args.contains_key("old") || args.contains_key("new") => {
                "replace_in_symbol"
            }
            Self::Edit => "write_symbol",
            Self::Create if container => "create_container",
            Self::Create => "create_symbol",
            Self::Delete if container => "delete_container",
            Self::Delete => "delete_symbol",
            Self::Rename => "rename_symbol",
            Self::Imports => "update_container_imports",
            Self::Test => "run_tests",
            Self::TestStatus => "test_status",
            Self::Rebase => "rebase_tx",
            Self::Commit => "commit",
            Self::Abort => "abort",
            Self::WriteFile => "write_file",
            Self::Pr => "export_pr",
            Self::Merge if args.get("dry_run").and_then(Value::as_bool) == Some(true) => {
                "preview_merge"
            }
            Self::Merge => "merge_branches",
            Self::Gc => "gc_sweep",
            Self::Move if args.contains_key("symbol_id") && args.contains_key("container_id") => {
                "move_symbol"
            }
            Self::Move if args.get("dry_run").and_then(Value::as_bool) == Some(true) => {
                "plan_move_containers"
            }
            Self::Move => "move_containers",
            Self::Preview => "preview_tx",
            Self::Impacted => "find_impacted_tests",
            Self::ExportGit => "export_git",
            Self::AuditBloat => "audit_bloat",
            Self::Split => "suggest_split",
            Self::Cleanup => "cleanup_status",
            Self::CleanupRetire => "cleanup_retire",
            Self::CleanupCancel => "cleanup_cancel",
            Self::Replace => "replace_in_graph",
            Self::ProposeMerge => "propose_merge",
            Self::ApproveMerge => "approve_merge",
            Self::StageBatch => "stage_batch",
        }
    }
}

pub(super) struct Failure {
    pub(super) code: &'static str,
    pub(super) reason: String,
    pub(super) fix_hint: String,
    pub(super) detail: Option<Box<Value>>,
    pub(super) retry_after_ms: Option<u64>,
}

impl Failure {
    pub(super) fn new(
        code: &'static str,
        reason: impl Into<String>,
        fix_hint: impl Into<String>,
    ) -> Self {
        Self {
            code,
            reason: reason.into(),
            fix_hint: fix_hint.into(),
            detail: None,
            retry_after_ms: None,
        }
    }

    pub(super) fn input(reason: impl Into<String>) -> Self {
        Self::new(
            "invalid_arguments",
            reason,
            "Follow the sgp operation's argument shape and set ref or tx_id under tx.",
        )
    }

    pub(super) fn from_tool(tool: &str, detail: Value) -> Self {
        let reason = detail["error"]
            .as_str()
            .or_else(|| detail.pointer("/error/message").and_then(Value::as_str))
            .unwrap_or("the operation returned an unsuccessful result");
        let (code, hint, retry_after_ms, formatted_reason) = match detail["code"].as_str() {
            _ if detail.get("hot_symbol").is_some() => (
                "conflict",
                "Repeated write conflicts on a hot symbol: inspect detail.hot_symbol.head_diff_preview, land a smaller slice, or split the hot symbol before retrying.",
                None,
                None,
            ),
            _ if has_conflicts(&detail) => (
                "conflict",
                "Inspect the conflicting symbols or containers in detail before retrying.",
                None,
                None,
            ),
            _ if clean_base_drift(&detail) => (
                "needs_rebase",
                "Refresh the transaction base and retry commit.",
                None,
                None,
            ),
            _ if detail["code"] == "policy_denied"
                || detail["error_code"] == "POLICY_DENIED"
                || detail.get("policy_violation").is_some() =>
            {
                (
                    "policy_denied",
                    detail
                        .pointer("/policy_violation/fix_hint")
                        .and_then(Value::as_str)
                        .or_else(|| {
                            detail
                                .pointer("/error/data/fix_hint")
                                .and_then(Value::as_str)
                        })
                        .or_else(|| detail["fix_hint"].as_str())
                        .unwrap_or("Inspect policy_violation in detail for remediation."),
                    None,
                    None,
                )
            }
            Some("test_queue_full") => (
                "test_queue_full",
                "Retry the test later in the retained transaction.",
                extract_retry_after_ms(&detail),
                None,
            ),
            Some(code) if known_tool_error(code).is_some() => {
                // @sace-calls known_tool_error
                let (mapped, hint) = known_tool_error(code).unwrap_or(("step_failed", ""));
                (mapped, hint, None, None)
            }
            _ if detail["code"] == "multi_item_body"
                || reason.contains("must contain exactly one") =>
            {
                (
                    "multi_item_body",
                    detail["fix_hint"]
                        .as_str()
                        .unwrap_or_else(|| SgpServer::multi_item_fix_hint(reason)),
                    None,
                    None,
                )
            }
            Some("write_conflict" | "stale_read_conflict") => (
                "conflict",
                "Read the fresh symbols in detail, resolve the conflicting changes and retry.",
                None,
                None,
            ),
            _ if tool == "run_tests" && reason.starts_with("no test suite `") => (
                "unknown_test_suite",
                "Use a configured suite name or supply command: cargo with args: [test, -p, crate].",
                None,
                None,
            ),
            _ if tool == "run_tests" && detail["passed"] == false => (
                "test_failed",
                "Inspect the test output, fix the staged code, then rerun the pipeline.",
                None,
                None,
            ),
            _ if classify_transient_backpressure(&detail, reason).is_some() => {
                let (code, ms) = classify_transient_backpressure(&detail, reason)
                    .unwrap_or(("transient_backpressure", 1_000));
                (
                    code,
                    "Transient backpressure: staged transaction kept alive (tx_alive: true). Wait retry_after_ms and retry using the returned tx_id.",
                    Some(ms),
                    Some(format!(
                        "transient backpressure ({code}): {reason}; staged transaction kept alive, retry after {ms}ms"
                    )),
                )
            }
            _ if reason.contains("whole-file projection changed") => (
                "stale_whole_file_write",
                "A sibling commit changed this file after your full-file write_file was staged, so its exact bytes can no longer publish. If the tx is still alive (tx_alive: true), abort it or restage the file; then re-read the file and apply only your change with symbol-targeted edits (sgp `edit` with target path::Name, `replace_in_symbol`, `write_symbol`, or `create` for new symbols): those compose with sibling commits.",
                None,
                None,
            ),
            _ if tool == "begin_tx" || reason.contains("ref not found") => (
                "invalid_ref",
                "Check tx.ref and use an existing branch for a new transaction.",
                None,
                None,
            ),
            _ => (
                "step_failed",
                "Inspect detail for the canonical tool's error and correct the step.",
                None,
                None,
            ),
        };
        Self {
            code,
            reason: formatted_reason.unwrap_or_else(|| reason.to_owned()),
            fix_hint: hint.to_owned(),
            detail: Some(Box::new(detail)),
            retry_after_ms,
        }
    }
}

/// Whether a commit/rebase failure payload carries symbol or container conflicts.
#[must_use]
pub fn has_conflicts(result: &Value) -> bool {
    ["conflicting_symbols", "conflicting_containers"]
        .iter()
        .any(|key| {
            result
                .get(key)
                .is_some_and(|value| value.as_array().is_none_or(|items| !items.is_empty()))
        })
}

/// Whether a commit refusal is pure orthogonal base drift that can safely auto-rebase.
#[must_use]
pub fn clean_base_drift(result: &Value) -> bool {
    (result["needs_rebase"] == true || result["code"] == "needs_rebase")
        && result["tx_alive"] != false
        && !has_conflicts(result)
}

pub(super) fn check_reply(tool: &str, reply: ToolResponse) -> Result<Value, Failure> {
    let queued = matches!(reply.result["status"].as_str(), Some("queued" | "running"))
        && reply.result["job_id"].is_string();
    if !reply.ok || tool == "run_tests" && reply.result["passed"] != true && !queued {
        return Err(Failure::from_tool(tool, reply.result));
    }
    for key in ["symbols", "containers", "targets"] {
        if let Some(error) = reply.result[key]
            .as_array()
            .into_iter()
            .flatten()
            .find(|item| item.get("error").is_some())
        {
            return Err(Failure::from_tool(tool, error.clone()));
        }
    }
    Ok(reply.result)
}

/// Execute a pipeline with fresh session state.
#[must_use]
pub fn run(params: &Value, dispatch: impl FnMut(&str, Value) -> ToolResponse) -> ToolResponse {
    run_with_session(params, &mut SgpSessionState::default(), dispatch)
}

pub(crate) fn host_dispatch_required() -> ToolResponse {
    ToolResponse {
        ok: false,
        warnings: WarningDelivery::default(),
        result: json!({
            "error": {
                "code": "host_dispatch_required",
                "step_index": 0,
                "op": "pipeline",
                "reason": "this host does not provide authorized dispatch for SGP",
                "fix_hint": "Use this host's individual canonical tools.",
                "valid_ops": Op::NAMES,
            },
            "tx_alive": false,
        }),
    }
}

/// Execute the pipeline with a host's canonical dispatcher for every operation, including
/// internal reads, transaction lifecycle, and cleanup. The callback must authorize each call
/// and enforce transaction ownership exactly as it does for a direct tool invocation.
#[must_use]
pub fn run_with_session(
    params: &Value,
    session: &mut SgpSessionState,
    dispatch: impl FnMut(&str, Value) -> ToolResponse,
) -> ToolResponse {
    run_pipeline(params, session, false, dispatch)
}

/// Execute an SGP pipeline with the hosted test queue available for staged transactions.
///
/// The host must authorize canonical calls and enforce transaction ownership before dispatch.
#[must_use]
pub fn run_hosted(
    params: &Value,
    session: &mut SgpSessionState,
    dispatch: impl FnMut(&str, Value) -> ToolResponse,
) -> ToolResponse {
    run_pipeline(params, session, true, dispatch)
}

fn run_pipeline(
    params: &Value,
    session: &mut SgpSessionState,
    hosted_test_queue: bool,
    dispatch: impl FnMut(&str, Value) -> ToolResponse,
) -> ToolResponse {
    let active_ref = session.active_ref().unwrap_or("main").to_owned();
    let mut pipeline = Pipeline {
        dispatch,
        hosted_test_queue,
        tx: TxOptions::default(),
        warnings: WarningDelivery::default(),
        active_siblings: None,
        lease: None,
        session,
        active_ref,
        created_branch: false,
        staged_since_validation: false,
        unstaged_own_tx: None,
        unknown_op_step: None,
        prior: BTreeMap::new(),
        schemas: SgpServer::tool_schemas(),
        results: Vec::new(),
    };
    let mut request = match serde_json::from_value::<Request>(params.clone()) {
        Ok(request) if !request.steps.is_empty() => request,
        Ok(_) => {
            return pipeline.finish(Some((
                0,
                "pipeline",
                Failure::input("steps must be non-empty"),
            )));
        }
        Err(error) => {
            return pipeline.finish(Some((0, "pipeline", Failure::input(error.to_string()))));
        }
    };
    // @sace-calls normalize_consolidated_steps
    if let Err((index, op, failure)) = normalize_consolidated_steps(&mut request.steps) {
        pipeline.tx.auto_abort_on_error = false;
        return pipeline.finish(Some((index, op, failure)));
    }
    let validate_pipeline = request.validate || request.tx.validate;
    pipeline.tx = request.tx;
    if let Err((index, op, failure)) = preflight_step_layout(&request.steps) {
        pipeline.tx.auto_abort_on_error = false;
        return pipeline.finish(Some((index, op, failure)));
    }
    if let Some(ref_name) = &pipeline.tx.ref_name {
        pipeline.active_ref.clone_from(ref_name);
    }
    let mut open_tx = pipeline.tx.tx_id.is_none()
        && request.steps.iter().any(|step| {
            serde_json::from_value::<Op>(step["op"].clone()).is_ok_and(|op| {
                op.needs_tx()
                    && !(op == Op::Replace
                        && step.get("dry_run").and_then(Value::as_bool) == Some(true))
            })
        });
    let step_count = request.steps.len();
    let mut barrier = None;
    for (index, mut raw) in request.steps.into_iter().enumerate() {
        let op = raw["op"].as_str().unwrap_or("").to_owned();
        let outcome = (|| {
            let step = parse_step(&mut raw, &pipeline.prior, &pipeline.results)?;
            if open_tx && !matches!(step.op, Op::Head | Op::Branch) {
                begin_pipeline_tx(&mut pipeline)?;
                open_tx = false;
            }
            let id = step.id.clone();
            let result = pipeline.execute(step)?;
            if let Some(id) = &id {
                pipeline.prior.insert(id.clone(), index);
            }
            Ok(json!({ "id": id, "op": op, "result": result }))
        })();
        match outcome {
            Ok(result) => {
                barrier = pause_for_test(&op, &result["result"], step_count - index - 1);
                pipeline.results.push(result);
                if barrier.is_some() {
                    break;
                }
            }
            Err(failure) => {
                // A step whose op names no operation was refused before it dispatched anything.
                if serde_json::from_value::<Op>(json!(op)).is_err() {
                    pipeline.unknown_op_step = Some(index);
                }
                return pipeline.finish(Some((index, &op, failure)));
            }
        }
    }
    if !pipeline.created_branch
        && let Some(ref_name) = pipeline.tx.ref_name.take()
    {
        pipeline.session.set_active_ref(ref_name);
    }
    let validated_preview = if barrier.is_none() {
        match finish_deferred_validation(&mut pipeline, validate_pipeline) {
            Ok(preview) => preview,
            Err(failure) => return pipeline.finish(Some((step_count, "validate", failure))),
        }
    } else {
        None
    };
    let mut response = pipeline.finish(None);
    if let Some(preview) = validated_preview {
        response.result["validated"] = json!(true);
        response.result["would_commit"] = preview["would_commit"].clone();
        response.result["advisory_diagnostics"] = preview["diagnostics"].clone();
        if preview
            .get("head_diagnostics")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
        {
            response.result["head_diagnostics"] = preview["head_diagnostics"].clone();
        }
        if preview.get("base_stale") == Some(&json!(true)) {
            response.result["base_stale"] = json!(true);
        }
    }
    if let Some(barrier) = barrier {
        response.result["test_barrier"] = barrier;
    }
    response
}

fn parse_step(
    raw: &mut Value,
    prior: &BTreeMap<String, usize>,
    results: &[Value],
) -> Result<Step, Failure> {
    // @sace-calls parse_step
    let op: Op = serde_json::from_value(raw["op"].clone())
        .map_err(|error| Failure::input(error.to_string()))?;
    let fields = raw
        .as_object_mut()
        .ok_or_else(|| Failure::input("step must be an object"))?;
    let binding_key = op.binding_key();
    let id = fields.remove(binding_key);
    for (key, value) in fields {
        if key != "op" {
            resolve_refs(value, prior, results)?;
        }
    }
    let mut step: Step = serde_json::from_value(std::mem::take(raw))
        .map_err(|error| Failure::input(error.to_string()))?;
    if binding_key == "step_id" {
        // Step's serde envelope consumes `id`; put the cleanup selector back into its args.
        if let Some(selector) = step.id.take() {
            step.args.insert("id".into(), json!(selector));
        }
    }
    step.id = serde_json::from_value(id.unwrap_or(Value::Null))
        .map_err(|error| Failure::input(error.to_string()))?;
    Ok(step)
}

/// Canonical single-step staging tools whose compiler-backed advisory validation
/// (`validate_scoped`) is deferred via [`StageMode::Deferred`] under SGP pipelines unless
/// the step explicitly sets `"validate": true` (#313).
pub(crate) const DEFERRED_STAGE_TOOLS: &[&str] = &[
    "write_symbol",
    "replace_in_symbol",
    "create_symbol",
    "delete_symbol",
    "move_symbol",
    "rename_symbol",
    "delete_container",
    "update_container_imports",
];

/// Whether `tool` supports deferred advisory validation via [`StageMode::Deferred`] (#313).
#[must_use]
pub(crate) fn is_deferred_stage_tool(tool: &str) -> bool {
    DEFERRED_STAGE_TOOLS.contains(&tool)
}

/// RAII drop guard restoring [`StageMode`] and rolling back the per-step checkpoint when a
/// deferred staging call fails, returns early, or panics (#313).
struct DeferredSgpStage<'a> {
    server: &'a mut SgpServer,
    stage: Option<DeferredStage>,
}

impl Drop for DeferredSgpStage<'_> {
    fn drop(&mut self) {
        if let Some(stage) = self.stage.take() {
            let _ = self.server.commit_engine.abandon_deferred(stage);
        }
    }
}

impl SgpServer {
    /// Execute a standalone `sgp` pipeline request on this server (#313).
    pub(crate) fn handle_sgp(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        req: &ToolRequest,
    ) -> ToolResponse {
        if !self.standalone_sgp {
            return host_dispatch_required();
        }
        // Standalone sessions keep their `@sN` handles and active ref across calls (#240)
        // on the session's bounded cursor (`max_sessions`, oldest session evicted first).
        let mut state = std::mem::take(&mut self.session_cursor(&req.session_id).sgp);
        let response = run_with_session(&req.params, &mut state, |tool, params| {
            self.handle(
                store,
                adapter,
                &ToolRequest {
                    session_id: req.session_id.clone(),
                    tool: tool.into(),
                    params,
                },
            )
        });
        self.session_cursor(&req.session_id).sgp = state;
        response
    }

    /// Execute one staging tool call with `validate: false` inside [`StageMode::Deferred`] via
    /// `begin_deferred` / `finish_deferred(..., false)` with RAII drop restoration (#313).
    ///
    /// AST/parse/ref/contract extraction (`analyze_symbol`) and repository policy admission
    /// (`check_staged_policy`) still run immediately and fail fast on denial, while
    /// compiler-backed `validate_scoped` is skipped.
    pub(crate) fn handle_deferred_stage_tool(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        req: &ToolRequest,
    ) -> ToolResponse {
        let tx_id = crate::tx_param(&req.params);
        if self.commit_engine.active_tx(tx_id).is_none() {
            return self.handle_canonical_deferred_bypass(store, adapter, req);
        }
        let stage = match self.commit_engine.begin_deferred(tx_id) {
            Ok(stage) => stage,
            Err(error) => {
                return ToolResponse {
                    ok: false,
                    warnings: WarningDelivery::default(),
                    result: json!({ "error": error.to_string() }),
                };
            }
        };
        debug_assert_eq!(self.commit_engine.stage_mode(), StageMode::Deferred);
        let mut guard = DeferredSgpStage {
            server: self,
            stage: Some(stage),
        };
        let mut response = guard.server.handle(store, adapter, req);
        if !response.ok {
            return response;
        }
        let Some(stage) = guard.stage.take() else {
            return response;
        };
        if let Err(error) = guard
            .server
            .commit_engine
            .finish_deferred(store, adapter, stage, false)
        {
            let mut detail = None;
            let msg = Self::policy_tool_error(&mut detail, &error);
            let mut result = json!({ "error": msg });
            if let (Some(Value::Object(extra)), Value::Object(obj)) = (detail, &mut result) {
                obj.extend(extra);
            }
            response.ok = false;
            response.result = result;
        }
        response
    }

    fn handle_canonical_deferred_bypass(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        req: &ToolRequest,
    ) -> ToolResponse {
        let mut stripped = req.clone();
        if let Some(obj) = stripped.params.as_object_mut() {
            obj.remove("validate");
        }
        self.handle(store, adapter, &stripped)
    }
}

/// Run ONE end-of-pipeline validation (`preview_tx`) when `validate: true` was requested and
/// deferred staging steps ran without a subsequent `preview` or `commit` (#313).
fn finish_deferred_validation<D: FnMut(&str, Value) -> ToolResponse>(
    pipeline: &mut Pipeline<'_, D>,
    validate_pipeline: bool,
) -> Result<Option<Value>, Failure> {
    if !validate_pipeline || !pipeline.staged_since_validation {
        return Ok(None);
    }
    let Some(tx_id) = pipeline.tx.tx_id else {
        return Ok(None);
    };
    let reply = pipeline.invoke("preview_tx", json!({ "tx_id": tx_id }));
    let preview = check_reply("preview_tx", reply)?;
    pipeline.staged_since_validation = false;
    Ok(Some(preview))
}

fn known_tool_error(code: &str) -> Option<(&'static str, &'static str)> {
    match code {
        "test_pending" => Some((
            "test_pending",
            "Poll the queued test with test_status before committing this transaction.",
        )),
        "test_gate_failed" => Some((
            "test_gate_failed",
            "Fix the failure and run tests again in the retained transaction.",
        )),
        "test_stale" => Some((
            "test_stale",
            "Rebase the retained transaction and rerun tests before committing.",
        )),
        "test_job_not_found" => Some((
            "test_job_not_found",
            "Run tests again in the retained transaction if this job cannot be resumed.",
        )),
        "forbidden" => Some((
            "forbidden",
            "Use credentials with the required role and a transaction owned by your session.",
        )),
        "stale_review" => Some((
            "stale_review",
            "ReviewPacket drifted; re-run propose_merge and approve using the fresh packet_digest.",
        )),
        "head_moved" => Some((
            "head_moved",
            "Target ref HEAD moved; re-run propose_merge against the current target HEAD.",
        )),
        "proposal_not_found" => Some((
            "proposal_not_found",
            "Check proposal_id or call propose_merge first.",
        )),
        "protected_ref_violation" => Some((
            "protected_ref_violation",
            "Use propose_merge followed by admin approve_merge for protected refs.",
        )),
        "lease_expired" => Some((
            "lease_expired",
            "Open a new transaction and retry the operation.",
        )),
        _ => None,
    }
}

/// Rewrite consolidated wire op aliases (`diff` + `validate`, `test` + `plan` +
/// `impacted_only`, `analyze`, `pr` + `export_only`, `delete_file`) onto their canonical `Op`
/// names while preserving all 35 existing `Op` wire names unchanged.
fn normalize_consolidated_steps(steps: &mut [Value]) -> Result<(), (usize, &'static str, Failure)> {
    // @sace-calls normalize_consolidated_steps
    for (index, step) in steps.iter_mut().enumerate() {
        let Some(obj) = step.as_object_mut() else {
            continue;
        };
        let Some(op_name) = obj.get("op").and_then(Value::as_str).map(str::to_owned) else {
            continue;
        };
        match op_name.as_str() {
            "diff" if obj.get("validate").and_then(Value::as_bool) == Some(true) => {
                if ["from", "to", "commit_id", "seam_signals"]
                    .iter()
                    .any(|key| obj.contains_key(*key))
                {
                    return Err((
                        index,
                        "diff",
                        Failure::input(
                            "diff with validate=true previews the open transaction and cannot be combined with from, to, commit_id, or seam_signals",
                        ),
                    ));
                }
                obj.remove("validate");
                obj.remove("path");
                obj.remove("path_prefix");
                obj.insert("op".into(), json!("preview"));
            }
            "test" if obj.get("plan").and_then(Value::as_bool) == Some(true) => {
                if obj.get("impacted_only").and_then(Value::as_bool) != Some(true) {
                    return Err((
                        index,
                        "test",
                        Failure::input("test with plan=true requires impacted_only=true"),
                    ));
                }
                obj.remove("plan");
                obj.remove("impacted_only");
                obj.insert("op".into(), json!("impacted"));
            }
            "pr" if obj.get("export_only").and_then(Value::as_bool) == Some(true) => {
                obj.remove("export_only");
                if !obj.contains_key("out_dir")
                    && let Some(out) = obj.remove("out")
                {
                    obj.insert("out_dir".into(), out);
                }
                obj.insert("op".into(), json!("export_git"));
            }
            "analyze" => {
                let mode = ["kind", "mode", "action", "analysis"]
                    .into_iter()
                    .find_map(|key| obj.get(key).and_then(Value::as_str).map(str::to_owned));
                for key in ["kind", "mode", "action", "analysis"] {
                    obj.remove(key);
                }
                match mode.as_deref() {
                    Some("split") => {
                        obj.insert("op".into(), json!("split"));
                    }
                    Some("orphans") => {
                        obj.insert("op".into(), json!("audit_bloat"));
                        obj.entry("orphan_symbols").or_insert(json!(true));
                    }
                    Some("audit_bloat" | "bloat") => {
                        obj.insert("op".into(), json!("audit_bloat"));
                    }
                    _ => {
                        return Err((
                            index,
                            "analyze",
                            Failure::input(
                                "analyze requires kind/mode/action of \"split\" or \"orphans\"",
                            ),
                        ));
                    }
                }
            }
            "delete_file" => {
                // Whole-file delete: tombstone every symbol, then the (possibly empty) container.
                if !obj.contains_key("path") && !obj.contains_key("container_id") {
                    let Some(target) = obj.remove("target") else {
                        return Err((
                            index,
                            "delete_file",
                            Failure::input("delete_file requires path (the file to delete)"),
                        ));
                    };
                    obj.insert("path".into(), target);
                }
                obj.insert("scope".into(), json!("file"));
                obj.entry("cascade_symbols").or_insert(json!(true));
                obj.insert("op".into(), json!("delete"));
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod consolidated_alias_tests {
    use super::{Op, normalize_consolidated_steps};
    use serde_json::{Value, json};

    #[test]
    fn all_35_existing_op_names_remain_intact() {
        assert_eq!(Op::NAMES.len(), 37);
        assert!(Op::NAMES.contains(&"stage_batch"));
        for name in Op::NAMES {
            let parsed: Result<Op, _> = serde_json::from_value(Value::String((*name).to_string()));
            assert!(parsed.is_ok(), "existing op `{name}` must still parse");
        }
    }

    #[test]
    fn consolidated_wire_aliases_rewrite_to_canonical_ops() {
        let mut steps = vec![
            json!({"op": "diff", "validate": true}),
            json!({"op": "test", "plan": true, "impacted_only": true, "target": "sym_1"}),
            json!({"op": "analyze", "kind": "split", "target": "src/lib.rs"}),
            json!({"op": "analyze", "mode": "orphans", "path_prefix": "src/"}),
            json!({"op": "pr", "export_only": true, "out": "/tmp/out", "surgical": true}),
        ];
        assert!(normalize_consolidated_steps(&mut steps).is_ok());
        assert_eq!(steps[0], json!({"op": "preview"}));
        assert_eq!(steps[1], json!({"op": "impacted", "target": "sym_1"}));
        assert_eq!(steps[2], json!({"op": "split", "target": "src/lib.rs"}));
        assert_eq!(
            steps[3],
            json!({"op": "audit_bloat", "orphan_symbols": true, "path_prefix": "src/"})
        );
        assert_eq!(
            steps[4],
            json!({"op": "export_git", "out_dir": "/tmp/out", "surgical": true})
        );

        for mut bad in [
            vec![json!({"op": "diff", "validate": true, "from": "a"})],
            vec![json!({"op": "test", "plan": true})],
            vec![json!({"op": "analyze", "kind": "unknown"})],
        ] {
            assert!(normalize_consolidated_steps(&mut bad).is_err(), "{bad:?}");
        }
    }
}

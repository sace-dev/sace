//! Pipeline state machine, step execution, ref resolution, and hosted test polling.

use super::schema::{
    canonical_schema, keeps_tx_alive, limit_list_reply, normalize_test_args, normalize_test_cmd,
    take_list_limit, test_status_params, update_returned_count, validate_args,
};
use super::targets::{
    looks_like_container_path, normalize_batch_targets, normalize_targets, prepare_file_edit,
    resolve_outline_selector,
};
use super::{
    Failure, Op, Step, TxOptions, check_reply, clean_base_drift, has_conflicts,
    is_deferred_stage_tool,
};
use crate::sgp_session::{EvictedHandle, HandleLookup, SgpSessionState};
use crate::{ToolResponse, stage_batch::merge_warnings};
use sace_engine::WarningDelivery;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn resolve_refs(
    value: &mut Value,
    prior: &BTreeMap<String, usize>,
    results: &[Value],
) -> Result<(), Failure> {
    match value {
        Value::String(text) if text.starts_with('$') => {
            let Some((id, field)) = text[1..].split_once('.') else {
                return Ok(());
            };
            if !valid_id(id) || !valid_id(field) {
                return Ok(());
            }
            *value = prior
                .get(id)
                .and_then(|index| results[*index]["result"].get(field))
                .cloned()
                .ok_or_else(|| {
                    Failure::new(
                        "bad_step_reference",
                        format!("unknown result field: {text}"),
                        "Use $step_id.field to reference a field from an earlier named step.",
                    )
                })?;
        }
        Value::Object(fields) => {
            for item in fields.values_mut() {
                resolve_refs(item, prior, results)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                resolve_refs(item, prior, results)?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(super) struct Pipeline<'session, D> {
    pub(super) dispatch: D,
    pub(super) hosted_test_queue: bool,
    pub(super) tx: TxOptions,
    pub(super) warnings: WarningDelivery,
    pub(super) active_siblings: Option<Value>,
    pub(super) lease: Option<Value>,
    pub(super) session: &'session mut SgpSessionState,
    pub(super) active_ref: String,
    pub(super) staged_since_validation: bool,
    /// The tx this pipeline opened itself, while no step has staged into it yet.
    pub(super) unstaged_own_tx: Option<u64>,
    /// Index of the step the step loop refused because its `op` named no known operation (so it
    /// dispatched nothing). Synthetic failure labels (`"validate"`, `"pipeline"`) never set it,
    /// so an unparsed label alone never spares the tx.
    pub(super) unknown_op_step: Option<usize>,
    pub(super) prior: BTreeMap<String, usize>,
    pub(super) schemas: Value,
    pub(super) results: Vec<Value>,
}

impl<D: FnMut(&str, Value) -> ToolResponse> Pipeline<'_, D> {
    pub(super) fn invoke(&mut self, tool: &str, params: Value) -> ToolResponse {
        let mut reply = (self.dispatch)(tool, params);
        merge_warnings(&mut self.warnings, std::mem::take(&mut reply.warnings));
        reply
    }

    pub(super) fn resolve_symbol(&mut self, selector: &str) -> Result<String, Failure> {
        if selector.starts_with("@s") {
            return match self.session.get_handle(selector) {
                HandleLookup::Found(id) => Ok(id),
                HandleLookup::Evicted(evicted) => Err(stale_handle_failure(selector, evicted)),
                HandleLookup::Unknown => Err(Failure::new(
                    "unknown_handle",
                    format!("unknown symbol handle: {selector}"),
                    "Handles belong to one session: one from a --no-tx read, another --session or before a server restart is unknown here. Re-read the file in this session, or use path::Name.",
                )),
            };
        }
        let Some((path, selector_name)) = selector.split_once("::") else {
            return Ok(selector.to_owned());
        };
        resolve_outline_selector(self, path, selector_name)
    }

    fn prepare(
        &mut self,
        op: Op,
        mut args: Map<String, Value>,
    ) -> Result<(&'static str, Value), Failure> {
        // @sace-calls normalize_batch_targets
        if op == Op::Test {
            normalize_test_cmd(&mut args)?;
            normalize_test_args(&mut args)?;
        }
        let container = match args.remove("scope") {
            None => {
                matches!(op, Op::Imports)
                    || matches!(op, Op::Read | Op::Delete)
                        && ["path", "paths", "container_id", "container_ids"]
                            .iter()
                            .any(|k| args.contains_key(*k))
                    || op == Op::Create && args.contains_key("path") && !args.contains_key("body")
            }
            Some(Value::String(scope)) if matches!(op, Op::Read | Op::Create | Op::Delete) => {
                match scope.as_str() {
                    "container" | "file" => true,
                    "symbol" => false,
                    _ => return Err(Failure::input("scope must be symbol, container or file")),
                }
            }
            Some(_) => {
                return Err(Failure::input(
                    "scope is valid only for read, create and delete",
                ));
            }
        };
        let tx_id = self.tx.tx_id;
        let deletes_branch =
            op == Op::Branch && args.get("action").and_then(Value::as_str) == Some("delete");
        let tool = if deletes_branch {
            "delete_branch"
        } else {
            op.tool(container, &args, tx_id.is_some())
        };
        if tool == "merge_branches"
            && crate::branches::validate_branch_name(&self.active_ref).is_ok()
        {
            args.entry("target_ref".to_owned())
                .or_insert_with(|| json!(self.active_ref));
        }
        if tool == "preview_merge" {
            args.remove("dry_run");
        }
        if tool == "plan_move_containers" {
            // The dry-run tool has no `dry_run` field: it is implied by the routing above.
            // Nor `validate`: a plan stages nothing to check.
            args.remove("dry_run");
            args.remove("validate");
        }
        if op == Op::Branch {
            match args.remove("action").as_ref().and_then(Value::as_str) {
                Some("list" | "delete") => {}
                Some("create") if args.contains_key("from_ref") => {}
                Some("create") => return Err(Failure::input("branch create requires from_ref")),
                _ => {
                    return Err(Failure::input(
                        "branch action must be list, create or delete",
                    ));
                }
            }
        }
        if args.contains_key("tx_id") || args.contains_key("ref") {
            return Err(Failure::input("set tx_id and ref under tx, not on a step"));
        }
        match tool {
            "search_symbols" | "grep_graph" => {
                if let Some(prefix) = args.remove("prefix")
                    && args.insert("path_prefix".into(), prefix).is_some()
                {
                    return Err(Failure::input("use prefix or path_prefix"));
                }
            }
            "replace_in_graph" => {
                if let Some(prefix) = args.remove("path_prefix")
                    && args.insert("prefix".into(), prefix).is_some()
                {
                    return Err(Failure::input("use prefix or path_prefix"));
                }
                if let Some(Value::String(glob)) = args.get("exclude") {
                    args.insert("exclude".into(), json!([glob]));
                }
            }
            "create_container" if args.contains_key("body") => {
                return Err(Failure::new(
                    "invalid_arguments",
                    "a container has no body",
                    "Create the container first. Then create one symbol per declaration with scope: symbol, the same path, display_name, kind and body.",
                ));
            }
            _ => {}
        }
        normalize_targets(self, op, tool, &mut args)?;
        if op == Op::StageBatch {
            normalize_batch_targets(self, &mut args)?;
        }
        let schema = canonical_schema(&self.schemas, tool)?;
        let explicit_range = ["from", "to", "commit_id"]
            .iter()
            .any(|key| args.contains_key(*key));
        let tx_scoped = (op.needs_tx()
            && !(op == Op::Replace && args.get("dry_run").and_then(Value::as_bool) == Some(true)))
            || tool == "diff_tx"
            || (tx_id.is_some()
                && schema["properties"].get("tx_id").is_some()
                && !(tool == "audit_bloat" && explicit_range));
        if tx_scoped {
            let id =
                tx_id.ok_or_else(|| Failure::input("this step requires an open transaction"))?;
            args.insert("tx_id".into(), json!(id));
        } else if schema["properties"].get("ref").is_some() {
            args.insert("ref".into(), json!(self.active_ref));
        } else if tool == "diff_refs" && !args.contains_key("commit_id") {
            args.entry("to".to_owned())
                .or_insert_with(|| json!(self.active_ref));
        }
        validate_args(tool, schema, &args)?;
        if is_deferred_stage_tool(tool) && !args.contains_key("validate") {
            args.insert("validate".into(), json!(false));
        }
        Ok((tool, Value::Object(args)))
    }

    pub(super) fn execute(&mut self, mut step: Step) -> Result<Value, Failure> {
        let op = step.op;
        if op == Op::TestStatus {
            return poll_hosted_test(self, step.args);
        }
        let list_limit = take_list_limit(op, &mut step.args)?;
        let mut routed = op == Op::Edit
            && step.args.contains_key("path")
            && !step.args.contains_key("target")
            && !step.args.contains_key("symbol_id");
        if !routed
            && op == Op::Edit
            && !step.args.contains_key("path")
            && !step.args.contains_key("symbol_id")
            && step.args.contains_key("old")
            && step.args.contains_key("new")
            && step
                .args
                .get("target")
                .and_then(Value::as_str)
                .is_some_and(looks_like_container_path)
            && let Some(target) = step.args.remove("target")
        {
            step.args.insert("path".into(), target);
            routed = true;
        }
        let (tool, mut params) = if routed {
            prepare_file_edit(self, &step.args)?
        } else {
            self.prepare(op, step.args)?
        };
        if op == Op::List {
            const DEFAULT_LIST_LIMIT: usize = 500;
            params["inventory"] = json!(true);
            if params["paths_only"] != true && params["compact"] != true {
                let has_prefix = params["prefix"]
                    .as_str()
                    .is_some_and(|prefix| !prefix.is_empty());
                if let Some(limit) = list_limit {
                    params["limit"] = json!(limit);
                } else if !has_prefix {
                    params["limit"] = json!(DEFAULT_LIST_LIMIT);
                }
            }
        }
        if matches!(op, Op::Search | Op::Grep) {
            params["count_results"] = json!(true);
        }
        if op == Op::Test && params.get("suite").is_some() {
            params["sgp_cargo_suite_fallback"] = json!(true);
        }
        if op == Op::Test && self.hosted_test_queue && self.tx.tx_id.is_some() {
            params["queue_on_busy"] = json!(true);
        }
        let routed_id = routed
            .then(|| params["symbol_id"].as_str().map(str::to_owned))
            .flatten();
        let deleted_branch = (tool == "delete_branch")
            .then(|| params["name"].as_str().map(str::to_owned))
            .flatten();
        let write_path = (op == Op::WriteFile)
            .then(|| params["path"].as_str().map(str::to_owned))
            .flatten();
        let omit_bodies = tool == "read_symbols" && params["bodies"] == false;
        let paths_only = op == Op::List && params["paths_only"] == true;
        if tool == "read_symbols"
            && let Some(args) = params.as_object_mut()
        {
            args.remove("bodies");
        }
        let step_validated = params.get("validate").and_then(Value::as_bool) == Some(true);
        let mut result = if op == Op::Commit {
            self.commit(&params)?
        } else {
            let reply = self.invoke(tool, params);
            check_reply(tool, reply)?
        };
        if matches!(op, Op::Preview | Op::Commit | Op::Abort) {
            self.staged_since_validation = false;
        } else if !step_validated
            && (matches!(
                op,
                Op::Edit | Op::Create | Op::Delete | Op::Rename | Op::Imports | Op::WriteFile
            ) || (op == Op::Move && tool == "move_containers")
                || (op == Op::Replace && result["staged"] == true))
        {
            self.staged_since_validation = true;
        }
        if op.needs_tx() && op != Op::Preview {
            self.unstaged_own_tx = None;
        }
        match op {
            Op::List => limit_list_reply(&mut result, list_limit),
            Op::Search => update_returned_count(&mut result, "matches"),
            Op::Grep => update_returned_count(&mut result, "hits"),
            _ => {}
        }
        if let Some(id) = routed_id {
            result["handle"] = json!(self.session.insert_handle(&id));
            result["routed_symbol_id"] = json!(id);
        }
        if let Some(name) = deleted_branch {
            // @sace-calls forget_deleted_branch
            self.forget_deleted_branch(&name);
        }
        if matches!(op, Op::Commit | Op::Abort) {
            self.tx.tx_id = None;
        }
        if omit_bodies && let Some(entries) = result["symbols"].as_array_mut() {
            for entry in entries {
                if let Some(symbol) = entry["symbol"].as_object_mut() {
                    symbol.remove("body");
                }
            }
        }
        if matches!(
            op,
            Op::List
                | Op::Search
                | Op::Grep
                | Op::Callers
                | Op::Read
                | Op::Neighborhood
                | Op::Create
                | Op::WriteFile
                | Op::Replace
                | Op::Impacted
                | Op::StageBatch
        ) {
            let mut ids = BTreeSet::new();
            let mut paths = BTreeSet::new();
            let items = if op == Op::Callers {
                &mut result["callers"]
            } else {
                &mut result
            };
            annotate_result(self.session, items, &mut ids, &mut paths);
            paths.extend(write_path);
            if paths_only && let Some(entries) = result["containers"].as_array() {
                paths.extend(entries.iter().filter_map(Value::as_str).map(str::to_owned));
            }
            if let Some(fields) = result.as_object_mut() {
                fields.insert("symbol_ids".into(), json!(ids));
                fields.insert("paths".into(), json!(paths));
            }
        }
        Ok(result)
    }

    /// Fall back to `main` when the followed branch was deleted. Creating a branch does not
    /// switch to it: only `tx.ref` selects one.
    fn forget_deleted_branch(&mut self, name: &str) {
        if self.tx.ref_name.as_deref() == Some(name) {
            self.tx.ref_name = None;
        }
        if self.session.active_ref() == Some(name) {
            self.session.set_active_ref(crate::branches::MAIN_REF);
        }
        if self.active_ref == name {
            crate::branches::MAIN_REF.clone_into(&mut self.active_ref);
        }
    }

    fn commit(&mut self, params: &Value) -> Result<Value, Failure> {
        let mut reply = self.invoke("commit", params.clone());
        let mut retries = 0;
        if self.tx.auto_rebase {
            for _ in 0..3 {
                let write_conflict = !reply.ok && rebasable_write_conflict(&reply.result);
                if reply.ok || !(write_conflict || clean_base_drift(&reply.result)) {
                    break;
                }
                let rebased = self.invoke("rebase_tx", json!({ "tx_id": self.tx.tx_id }));
                if !rebased.ok || has_conflicts(&rebased.result) {
                    // `rebase_tx` fails closed (the tx is unchanged): a real write conflict is
                    // reported as the commit's own refusal, with its fresh symbols.
                    if write_conflict {
                        break;
                    }
                    return Err(Failure::from_tool("rebase_tx", rebased.result));
                }
                retries += 1;
                reply = self.invoke("commit", params.clone());
            }
        }
        if retries > 0
            && let Some(result) = reply.result.as_object_mut()
        {
            result.insert("auto_rebase_retries".into(), json!(retries));
        }
        // @sace-calls list_commit_problems
        list_commit_problems(self, &mut reply);
        check_reply("commit", reply)
    }

    pub(super) fn finish(mut self, error: Option<(usize, &str, Failure)>) -> ToolResponse {
        let ok = error.is_none();
        let mut result = json!({ "steps": std::mem::take(&mut self.results) });
        if let Some((index, op, failure)) = error {
            let keeps_tx = keeps_tx_alive(failure.code, failure.retry_after_ms)
                || (self.unstaged_own_tx.is_none()
                    && failure_spares_staged_tx(op, &failure, self.unknown_op_step == Some(index)));
            let mut err_obj = json!({
                "code": failure.code, "step_index": index, "op": op,
                "reason": failure.reason, "fix_hint": failure.fix_hint,
                "valid_ops": Op::NAMES, "detail": failure.detail,
            });
            if let Some(retry_after_ms) = failure.retry_after_ms {
                err_obj["retryable"] = json!(true);
                err_obj["retry_after_ms"] = json!(retry_after_ms);
            }
            result["error"] = err_obj;
            if self.tx.auto_abort_on_error
                && op != "test_status"
                && !self.tx.keep_tx_on_error
                && !keeps_tx
                && let Some(id) = self.tx.tx_id
            {
                let reply = self.invoke("abort", json!({ "tx_id": id }));
                if reply.ok {
                    self.tx.tx_id = None;
                } else {
                    result["cleanup_error"] = reply.result;
                }
            }
        }
        if let Some(siblings) = self.active_siblings {
            result["active_siblings"] = siblings;
        }
        if let Some(lease) = self.lease {
            result["lease"] = lease;
        }
        result["tx_alive"] = json!(self.tx.tx_id.is_some());
        if let Some(id) = self.tx.tx_id {
            result["tx_id"] = json!(id);
        }
        ToolResponse {
            ok,
            warnings: self.warnings,
            result,
        }
    }
}

/// A commit refused on a live tx with symbol write conflicts only (in-process `WriteConflict`,
/// or the hosted `needs_rebase` refusal naming `conflicting_symbols`). `rebase_tx` resolves the
/// ones this tx only re-ranked (a mid-file insert, for example a whole-file `write_file` that
/// adds a symbol, re-ranks every later sibling) by carrying `HEAD`'s record forward (issue #63),
/// and fails closed, leaving the tx unchanged, when both sides really changed a symbol.
fn rebasable_write_conflict(result: &Value) -> bool {
    let code = result.get("code").and_then(Value::as_str);
    let non_empty = |key: &str| {
        result
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty())
    };
    (code == Some("WriteConflict") || code.is_none() && result["needs_rebase"] == true)
        && result["tx_alive"] != false
        && non_empty("conflicting_symbols")
        && !non_empty("conflicting_containers")
        && result.get("hot_symbol").is_none()
}

/// Whether a failed step leaves an open tx's staged work intact even under
/// `auto_abort_on_error`: the step never wrote to the tx, so aborting would only force the agent
/// to restage. Covers read-only probes (bad selector, unknown argument, read error), steps whose
/// op never parsed (`step_op_unknown`, set only by the step loop), a test step that could not
/// run (unknown suite, bad arguments) and a test run that TIMED OUT (transient; rerun it). A test
/// run that genuinely failed, every failure of a step that stages, commits or rebases, and every
/// pipeline-level failure (`"validate"`, `"pipeline"`, or any other label that is not a step's
/// own unknown op) still aborts as requested: an unrecognized op label fails closed.
fn failure_spares_staged_tx(op: &str, failure: &Failure, step_op_unknown: bool) -> bool {
    let Ok(op) = serde_json::from_value::<Op>(json!(op)) else {
        return step_op_unknown;
    };
    if op == Op::Test {
        let timed_out = failure
            .detail
            .as_deref()
            .is_some_and(|detail| detail["timed_out"] == true);
        return failure.code != "test_failed" || timed_out;
    }
    op == Op::Preview || !op.needs_tx()
}

/// Name the symbol an evicted handle pointed at, so the agent can re-address it directly.
fn stale_handle_failure(handle: &str, evicted: Option<EvictedHandle>) -> Failure {
    let Some(EvictedHandle {
        symbol_id,
        selector,
    }) = evicted
    else {
        return Failure::new(
            "stale_handle",
            format!("evicted symbol handle: {handle}"),
            "This handle was evicted from the session cache long ago and its symbol is no \
             longer remembered; re-read or re-search the symbol to get a fresh handle, or \
             address it as path::Name.",
        );
    };
    let (was, address) = selector.map_or_else(
        || (format!("symbol `{symbol_id}`"), format!("`{symbol_id}`")),
        |selector| {
            (
                format!("`{selector}`, symbol `{symbol_id}`"),
                format!("`{selector}` (or symbol id `{symbol_id}`)"),
            )
        },
    );
    Failure::new(
        "stale_handle",
        format!("evicted symbol handle: {handle} (was {was})"),
        format!(
            "Handle {handle} was evicted from the session cache; handle numbers are not \
             reissued, so re-read or re-search the symbol to get a fresh handle, or address \
             it as {address}."
        ),
    )
}

fn annotate_result(
    session: &mut SgpSessionState,
    result: &mut Value,
    ids: &mut BTreeSet<String>,
    paths: &mut BTreeSet<String>,
) {
    match result {
        Value::Object(fields) => {
            if let Some(id) = fields.get("symbol_id").and_then(Value::as_str) {
                ids.insert(id.to_owned());
                let selector = match (
                    fields.get("path").and_then(Value::as_str),
                    fields.get("name").and_then(Value::as_str),
                ) {
                    (Some(path), Some(name)) if !path.is_empty() && !name.is_empty() => {
                        Some(format!("{path}::{name}"))
                    }
                    _ => None,
                };
                let handle = session.insert_handle_with_selector(id, selector.as_deref());
                fields.insert("handle".into(), json!(handle));
            }
            if let Some(path) = fields.get("path").and_then(Value::as_str) {
                paths.insert(path.to_owned());
            }
            for value in fields.values_mut() {
                annotate_result(session, value, ids, paths);
            }
        }
        Value::Array(items) => {
            for value in items {
                annotate_result(session, value, ids, paths);
            }
        }
        _ => {}
    }
}

pub(super) fn begin_pipeline_tx<D: FnMut(&str, Value) -> ToolResponse>(
    pipeline: &mut Pipeline<'_, D>,
) -> Result<(), Failure> {
    let mut begin = json!({ "ref": pipeline.active_ref });
    if let Some(intent) = &pipeline.tx.intent {
        begin["intent"] = json!(intent);
    }
    if let Some(lease_ms) = pipeline.tx.lease_ms {
        begin["lease_ms"] = json!(lease_ms);
    }
    let reply = pipeline.invoke("begin_tx", begin);
    if !reply.ok {
        return Err(Failure::from_tool("begin_tx", reply.result));
    }
    pipeline.tx.tx_id = reply.result["tx_id"].as_u64();
    if pipeline.tx.tx_id.is_none() {
        return Err(Failure::from_tool("begin_tx", reply.result));
    }
    pipeline.unstaged_own_tx = pipeline.tx.tx_id;
    pipeline.active_siblings = reply.result.get("active_siblings").cloned();
    pipeline.lease = reply.result.get("lease").cloned();
    Ok(())
}

pub(super) fn pause_for_test(op: &str, result: &Value, remaining_steps: usize) -> Option<Value> {
    let status = result["status"].as_str();
    let in_progress = matches!(status, Some("queued" | "running"));
    if !(op == "test" && in_progress || op == "test_status" && status != Some("passed")) {
        return None;
    }
    let hint = if in_progress {
        "Poll test_status with job_id. Resume deferred steps once it passes."
    } else {
        "Inspect the test result and rerun the test before committing."
    };
    Some(json!({
        "job_id": result["job_id"],
        "status": status,
        "remaining_steps": remaining_steps,
        "hint": hint,
    }))
}

fn poll_hosted_test<D: FnMut(&str, Value) -> ToolResponse>(
    pipeline: &mut Pipeline<'_, D>,
    args: Map<String, Value>,
) -> Result<Value, Failure> {
    if !pipeline.hosted_test_queue {
        return Err(Failure::input(
            "test_status is available on hosted SGP sessions",
        ));
    }
    let params = test_status_params(args)?;
    let result = check_reply("test_status", pipeline.invoke("test_status", params))?;
    if let Some(id) = pipeline.tx.tx_id
        && result["tx_id"].as_u64() != Some(id)
    {
        return Err(Failure::new(
            "test_stale",
            "the test job belongs to a different transaction",
            "Poll with the transaction returned in the queued test response.",
        ));
    }
    Ok(result)
}

/// A commit stops at the first check that refuses it. When the tx lives on, dry-run all of them
/// and attach the full list as `problems`, so one round trip names everything to fix.
fn list_commit_problems<D: FnMut(&str, Value) -> ToolResponse>(
    pipeline: &mut Pipeline<'_, D>,
    reply: &mut ToolResponse,
) {
    // A hosted server reports a policy violation as `code: policy_denied`.
    let refused = !reply.ok
        && reply.result["tx_alive"] != false
        && reply.result.pointer("/error/data/tx_alive") != Some(&json!(false))
        && (reply.result["code"] == "policy_denied"
            || ["diagnostics", "policy_violation", "config_issues"]
                .iter()
                .any(|key| reply.result.get(*key).is_some_and(|value| !value.is_null())));
    if !refused {
        return;
    }
    let tx_id = pipeline.tx.tx_id;
    let preview = pipeline.invoke("preview_tx", json!({ "tx_id": tx_id }));
    if preview.ok
        && let Some(problems) = preview.result["problems"]
            .as_array()
            .filter(|problems| !problems.is_empty())
        && let Some(result) = reply.result.as_object_mut()
    {
        result.insert("problems".into(), json!(problems));
    }
}

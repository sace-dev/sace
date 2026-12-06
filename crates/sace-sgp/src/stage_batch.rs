//! `stage_batch` (issue #40): several staging ops in ONE all-or-nothing tool call, plus the soft
//! transaction-size advisory that every staging tool attaches once a tx grows large.

use crate::{SgpServer, ToolRequest, ToolResponse};
use sace_engine::{LanguageAdapter, ObjectStore, WarningDelivery};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Default `--tx-warn-threshold`: the number of staged items (symbol writes plus container
/// creates / edits / deletes) at which every staging call starts attaching the soft tx-size
/// advisory to `result.warnings`. `0` disables the advisory.
pub const DEFAULT_TX_WARN_THRESHOLD: usize = 20;

/// Tools that stage into an open tx, and so carry the soft tx-size advisory.
pub const STAGING_TOOLS: [&str; 12] = [
    "write_symbol",
    "replace_in_symbol",
    "replace_in_graph",
    "rename_symbol",
    "move_symbol",
    "create_symbol",
    "delete_symbol",
    "create_container",
    "delete_container",
    "update_container_imports",
    "stage_batch",
    "write_file",
];

/// Op kinds `stage_batch` accepts. Each op takes exactly the arguments of the tool of that name,
/// minus `tx_id` (every op stages into the batch's own tx).
pub const STAGE_BATCH_OPS: [&str; 9] = [
    "write_symbol",
    "replace_in_symbol",
    "create_symbol",
    "delete_symbol",
    "create_container",
    "update_container_imports",
    "rename_symbol",
    "move_symbol",
    "delete_container",
];

impl SgpServer {
    /// Set the soft tx-size advisory threshold (`--tx-warn-threshold`; `0` disables it).
    #[must_use]
    pub fn with_tx_warn_threshold(mut self, threshold: usize) -> Self {
        self.tx_warn_threshold = threshold;
        self
    }

    /// The soft tx-size advisory threshold (`0` = disabled).
    #[must_use]
    pub fn tx_warn_threshold(&self) -> usize {
        self.tx_warn_threshold
    }

    /// The advisory for open tx `tx_id` once it holds at least `tx_warn_threshold` staged items.
    pub(crate) fn tx_size_advisory(&self, tx_id: u64) -> Option<String> {
        let threshold = self.tx_warn_threshold;
        let staged = self.commit_engine.active_tx(tx_id)?.staged_len();
        (threshold > 0 && staged >= threshold).then(|| {
            format!(
                "tx {tx_id} has {staged} staged items (advisory threshold {threshold}): commit a \
                 small compiling slice now, or move the remaining work to its own branch with \
                 `create_branch`, to reduce rebase and conflict risk. Advisory only: commit is \
                 not blocked"
            )
        })
    }

    /// Append the soft tx-size advisory of a staging tool's tx to its `result.warnings` array.
    /// Non-blocking: `ok` and every other result field stay exactly as the tool returned them.
    pub(crate) fn attach_tx_size_advisory(&self, tool: &str, params: &Value, result: &mut Value) {
        if !STAGING_TOOLS.contains(&tool) {
            return;
        }
        let Some(advisory) = params
            .get("tx_id")
            .and_then(Value::as_u64)
            .and_then(|tx_id| self.tx_size_advisory(tx_id))
        else {
            return;
        };
        if let Value::Object(obj) = result {
            if let Some(Value::Array(list)) = obj.get_mut("warnings") {
                list.push(Value::String(advisory));
            } else {
                obj.insert("warnings".to_string(), json!([advisory]));
            }
        }
    }

    /// `stage_batch` schema for `tools/list`.
    pub(crate) fn stage_batch_tool_schema() -> Value {
        json!({
            "name": "stage_batch",
            "description": "Stage ops into ONE open tx, in order, all-or-nothing. If op #k fails, ops 0..k-1 roll back (tx unchanged, tx_alive: true; error has op_index). Returns per-op receipts + advisory_diagnostics",
            "inputSchema": {
                "type": "object",
                "required": ["tx_id", "ops"],
                "properties": {
                    "tx_id": { "type": "integer" },
                    "ops": {
                        "type": "array",
                        "description": "Each: `op` + that tool's arguments (no tx_id)",
                        "items": {
                            "type": "object",
                            "required": ["op"],
                            "properties": { "op": { "type": "string", "enum": STAGE_BATCH_OPS } }
                        }
                    }
                }
            }
        })
    }

    /// `stage_batch`: every op runs through the ordinary per-tool path inside ONE deferred
    /// staging unit of the tx (#296): no op runs its own policy check or (compiler-backed)
    /// validation; the finished batch is admitted by the repository policy once and validated
    /// once. The unit's checkpoint is restored on the first failure or a policy denial
    /// (all-or-nothing). Stale-contract warnings the per-op calls deliver are merged into this
    /// reply's `warnings`.
    pub(crate) fn stage_batch(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        req: &ToolRequest,
    ) -> ToolResponse {
        let mut warnings = WarningDelivery::default();
        let (ok, mut result) = match self.stage_batch_ops(store, adapter, req, &mut warnings) {
            Ok(result) => (true, result),
            Err(result) => (false, result),
        };
        self.attach_tx_size_advisory("stage_batch", &req.params, &mut result);
        let ref_name = req
            .params
            .get("ref")
            .and_then(Value::as_str)
            .unwrap_or("main");
        if let Ok(snap_id) = Self::head_snapshot_id(store, ref_name) {
            let tail = self
                .session_cursor(&req.session_id)
                .on_tool_call_store_for_ref(store, adapter, ref_name, &snap_id, &BTreeSet::new());
            merge_warnings(&mut warnings, tail);
        }
        self.session_cursor(&req.session_id)
            .cap_sibling_additions(&mut warnings);
        ToolResponse {
            ok,
            warnings,
            result,
        }
    }

    /// Validate every op, then stage them in order; `Err` is the complete error `result`.
    fn stage_batch_ops(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        req: &ToolRequest,
        warnings: &mut WarningDelivery,
    ) -> Result<Value, Value> {
        let Some(tx_id) = req.params.get("tx_id").and_then(Value::as_u64) else {
            return Err(json!({ "error": "stage_batch: `tx_id` (integer) is required" }));
        };
        let Some(Value::Array(ops)) = req.params.get("ops") else {
            return Err(json!({
                "error": "stage_batch: `ops` must be an array of {\"op\": ..., ...} objects",
                "tx_alive": self.commit_engine.active_tx(tx_id).is_some(),
            }));
        };
        // Nothing is staged unless EVERY op is well-formed.
        let mut calls = Vec::with_capacity(ops.len());
        for (op_index, op) in ops.iter().enumerate() {
            match Self::batch_op_request(req, tx_id, op) {
                Ok(call) => calls.push(call),
                Err(msg) => {
                    return Err(json!({
                        "error": format!("stage_batch op #{op_index} is invalid: {msg}; nothing was staged"),
                        "op_index": op_index,
                        "rolled_back_ops": 0,
                        "tx_alive": self.commit_engine.active_tx(tx_id).is_some(),
                    }));
                }
            }
        }
        let stage = self
            .commit_engine
            .begin_deferred(tx_id)
            .map_err(|e| json!({ "error": e.to_string(), "tx_alive": false }))?;
        let mut results = Vec::with_capacity(calls.len());
        // Which op last staged each symbol: names the op behind a batch-level policy denial.
        let mut staged_by: BTreeMap<String, usize> = BTreeMap::new();
        let mut calls = calls.iter().enumerate();
        let failed = loop {
            let Some((op_index, call)) = calls.next() else {
                break None;
            };
            let before = self.staged_versions(tx_id);
            let resp = self.handle(store, adapter, call);
            for (sid, version) in self.staged_versions(tx_id) {
                if before.get(&sid) != Some(&version) {
                    staged_by.insert(sid, op_index);
                }
            }
            merge_warnings(warnings, resp.warnings);
            let mut op_result = resp.result;
            // The batch reports the tx-size advisory once, for the whole batch.
            if let Value::Object(obj) = &mut op_result {
                obj.remove("warnings");
            }
            if !resp.ok {
                break Some((op_index, call, op_result));
            }
            let mut slim = Map::new();
            slim.insert("staged".into(), json!(true));
            for key in [
                "symbol_id",
                "container_id",
                "display_name",
                "path",
                "parent_id",
            ] {
                if let Some(v) = op_result.get(key) {
                    slim.insert(key.into(), v.clone());
                } else if let Some(v) = op_result.get("symbol").and_then(|s| s.get(key)) {
                    slim.insert(key.into(), v.clone());
                }
            }
            results.push(
                json!({ "op_index": op_index, "op": call.tool, "result": Value::Object(slim) }),
            );
        };
        if let Some((op_index, call, op_result)) = failed {
            let restored = self.commit_engine.abandon_deferred(stage).is_ok();
            let msg = op_result
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("op failed")
                .to_string();
            let mut failure = json!({
                "error": format!(
                    "stage_batch op #{op_index} ({}) failed: {msg}; rolled back the {op_index} earlier op(s), the tx is exactly as before this call",
                    call.tool
                ),
                "op_index": op_index,
                "op": call.tool,
                "op_error": op_result,
                "rolled_back_ops": op_index,
                "tx_alive": restored && self.commit_engine.active_tx(tx_id).is_some(),
            });
            if let Value::Object(out) = &mut failure {
                for key in ["code", "fix_hint"] {
                    if let Some(value) = out["op_error"].get(key).cloned() {
                        out.insert(key.into(), value);
                    }
                }
            }
            return Err(failure);
        }
        // The batch as a whole: policy once (it restores the tx on a denial), then one check.
        let diagnostics = match self
            .commit_engine
            .finish_deferred(store, adapter, stage, true)
        {
            Ok(diagnostics) => diagnostics.unwrap_or_default(),
            Err(error) => {
                let mut detail = None;
                let msg = Self::policy_tool_error(&mut detail, &error);
                let mut failure = json!({
                    "error": format!(
                        "stage_batch failed: {msg}; rolled back all {} op(s), the tx is exactly as before this call",
                        results.len()
                    ),
                    "rolled_back_ops": results.len(),
                    "tx_alive": self.commit_engine.active_tx(tx_id).is_some(),
                });
                if let (Value::Object(out), Some(Value::Object(detail))) = (&mut failure, detail) {
                    // Name the op that staged what the policy denied, like a per-op failure.
                    if let Some(op) = denied_op(&results, &staged_by, &detail) {
                        let mut op_error = detail.clone();
                        op_error.insert("error".into(), json!(msg));
                        out.insert("op_index".into(), op["op_index"].clone());
                        out.insert("op".into(), op["op"].clone());
                        out.insert("op_error".into(), Value::Object(op_error));
                    }
                    out.extend(detail);
                }
                return Err(failure);
            }
        };
        Ok(json!({
            "staged": true,
            "tx_id": tx_id,
            "op_count": results.len(),
            "results": results,
            "advisory_diagnostics": diagnostics,
        }))
    }

    /// `symbol_id -> version_hash` of every write staged in `tx_id` (empty for an unknown tx).
    fn staged_versions(&self, tx_id: u64) -> BTreeMap<String, String> {
        self.commit_engine
            .active_tx(tx_id)
            .map(|tx| {
                tx.writes
                    .iter()
                    .map(|(sid, sv)| (sid.clone(), sv.version_hash.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The per-tool request for one batch op: its own arguments plus the batch's `tx_id`.
    fn batch_op_request(req: &ToolRequest, tx_id: u64, op: &Value) -> Result<ToolRequest, String> {
        let Value::Object(fields) = op else {
            return Err("each op must be an object".to_string());
        };
        let tool = fields
            .get("op")
            .and_then(Value::as_str)
            .ok_or("missing string field `op`")?;
        if !STAGE_BATCH_OPS.contains(&tool) {
            return Err(format!(
                "unsupported op `{tool}` (expected one of: {})",
                STAGE_BATCH_OPS.join(", ")
            ));
        }
        if let Some(own) = fields.get("tx_id")
            && own.as_u64() != Some(tx_id)
        {
            return Err(format!(
                "op tx_id {own} differs from the batch tx_id {tx_id}; omit tx_id inside ops"
            ));
        }
        let mut params = fields.clone();
        params.remove("op");
        params.insert("tx_id".to_string(), json!(tx_id));
        Ok(ToolRequest {
            session_id: req.session_id.clone(),
            tool: tool.to_string(),
            params: Value::Object(params),
        })
    }
}

/// The batch op that last staged the symbol a policy denial `detail` names, i.e. the op that
/// left it in the denied state.
fn denied_op<'a>(
    results: &'a [Value],
    staged_by: &BTreeMap<String, usize>,
    detail: &Map<String, Value>,
) -> Option<&'a Value> {
    let symbol = detail.get("policy_violation")?.get("symbol_id")?.as_str()?;
    results.get(*staged_by.get(symbol)?)
}

/// Fold the stale-contract warnings (and sibling / branch additions) one per-op call delivered into
/// the batch's reply.
pub(crate) fn merge_warnings(into: &mut WarningDelivery, more: WarningDelivery) {
    for item in more.shown {
        if !into.shown.contains(&item) {
            into.shown.push(item);
        }
    }
    into.overflow_count = into.overflow_count.max(more.overflow_count);
    into.add_sibling_additions(more.sibling_additions);
    into.add_branch_additions(more.branch_additions);
    if let Some(reused) = more.sibling_additions_reused {
        let total = into
            .sibling_additions_reused
            .unwrap_or(0)
            .saturating_add(reused);
        if total > 0 {
            into.sibling_additions_reused = Some(total);
        }
    }
    for item in more.in_flight_overlap {
        if into.in_flight_overlap.len() >= 5 {
            break;
        }
        if !into.in_flight_overlap.contains(&item) {
            into.in_flight_overlap.push(item);
        }
    }
}

#[cfg(test)]
mod escape_fidelity_tests;

#[cfg(test)]
mod deferred_validation_tests;

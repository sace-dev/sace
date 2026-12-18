//! Opt-in symbol-graph bloat audit tool (`audit_bloat`) and advisory attachments for
//! `commit`, `diff_refs`, `export_pr`, and `slice_pr` (issue #311).

use crate::{SgpServer, str_param, to_json, usize_param};
use sace_engine::bloat_guard::{
    BloatPolicyOptions, analyze_diff_with_store, analyze_snapshots_with_store,
};
use sace_engine::{LanguageAdapter, ObjectStore, apply_overlay_full};
use sace_model::{Commit, PolicyEnforcement, Snapshot};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;

/// Registers `audit_bloat` in `tools/list` and adds optional `bloat_signals` to `slice_pr`.
pub(crate) fn extend_bloat_audit_schemas(tools: &mut Value) {
    let Value::Array(all) = tools else { return };
    for tool in all.iter_mut() {
        if tool.get("name").and_then(Value::as_str) == Some("slice_pr")
            && let Some(props) = tool
                .pointer_mut("/inputSchema/properties")
                .and_then(Value::as_object_mut)
        {
            props.insert("bloat_signals".into(), json!({ "type": "boolean" }));
        }
    }
    all.push(json!({
        "name": "audit_bloat",
        "description": "Audit duplicate helpers, orphan callables, and growth ratchets.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "tx_id": { "type": "integer" },
                "commit_id": { "type": "string" },
                "from": { "type": "string" },
                "to": { "type": "string" },
                "ref": { "type": "string" },
                "path_prefix": { "type": "string" },
                "duplicate_helpers": { "type": "boolean" },
                "orphan_symbols": { "type": "boolean" },
                "include_exported_orphans": { "type": "boolean" },
                "max_container_lines": { "type": "integer", "minimum": 1 },
                "max_symbol_lines": { "type": "integer", "minimum": 1 },
                "min_spillover_lines": { "type": "integer", "minimum": 1 },
                "enforcement": { "type": "string", "enum": ["warn", "error"] }
            }
        }
    }));
}

/// `audit_bloat` SGP tool handler.
pub(crate) fn audit_bloat_tool(
    server: &SgpServer,
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    params: &Value,
    ref_name: &str,
) -> Result<Value, String> {
    let tx_id = params.get("tx_id").and_then(Value::as_u64);
    let commit_id = str_param(params, "commit_id");
    let from = str_param(params, "from");
    let to = str_param(params, "to");

    if tx_id.is_some() && (commit_id.is_some() || from.is_some() || to.is_some()) {
        return Err("tx_id cannot be combined with commit_id, from, or to".into());
    }
    if commit_id.is_some() && (from.is_some() || to.is_some()) {
        return Err("commit_id cannot be combined with from or to".into());
    }

    let (from_label, to_label, before, after, policy_snapshot_id) = if let Some(tx_id) = tx_id {
        let tx = server
            .commit_engine
            .active_tx(tx_id)
            .ok_or_else(|| format!("tx not found: {tx_id}"))?;
        let before = store
            .get_snapshot(&tx.base_snapshot_id)
            .map_err(|e| e.to_string())?;
        let after = apply_overlay_full(
            &before,
            &tx.writes,
            &BTreeMap::new(),
            tx.container_ops(),
            &tx.order_touched,
            0,
            None,
        );
        (
            Some(tx.base_commit.clone()),
            format!("tx:{tx_id}"),
            before,
            after,
            tx.base_snapshot_id.clone(),
        )
    } else if let Some(commit_id) = commit_id {
        let target = SgpServer::resolve_commit(store, commit_id)?;
        let base = target
            .parents
            .first()
            .map(|id| store.get_commit(id))
            .transpose()
            .map_err(|e| e.to_string())?;
        let (before, after) = crate::diff_refs::diff_snapshots(store, base.as_ref(), &target)?;
        (
            base.map(|c| c.commit_id),
            target.commit_id,
            before,
            after,
            target.snapshot_id,
        )
    } else if from.is_some() || to.is_some() {
        let target = SgpServer::resolve_commit(store, to.unwrap_or(ref_name))?;
        let base = match from {
            Some(from) => SgpServer::resolve_commit(store, from)?,
            None => crate::diff_refs::default_base(store, &target)?,
        };
        let (before, after) = crate::diff_refs::diff_snapshots(store, Some(&base), &target)?;
        (
            Some(base.commit_id),
            target.commit_id,
            before,
            after,
            target.snapshot_id,
        )
    } else {
        let target = SgpServer::resolve_commit(store, ref_name)?;
        let base = target
            .parents
            .first()
            .map(|id| store.get_commit(id))
            .transpose()
            .map_err(|e| e.to_string())?;
        let (before, after) = crate::diff_refs::diff_snapshots(store, base.as_ref(), &target)?;
        (
            base.map(|c| c.commit_id),
            target.commit_id,
            before,
            after,
            target.snapshot_id,
        )
    };

    let policy = SgpServer::load_repo_policy_at_snapshot(
        store,
        &policy_snapshot_id,
        server.repo_root.as_deref(),
    )?;
    let mut options = BloatPolicyOptions::audit_default(&policy);
    apply_param_overrides(&mut options, params)?;

    let report = if tx_id.is_some() {
        analyze_snapshots_with_store(Some(store), &before, &after, Some(adapter), &options)
    } else {
        analyze_diff_with_store(store, &before, &after, Some(adapter), &options)
            .map_err(|e| e.to_string())?
    };
    let mut out = to_json(report)?;
    if let Value::Object(obj) = &mut out {
        obj.insert("from".into(), json!(from_label));
        obj.insert("to".into(), json!(to_label));
        obj.insert("snapshot_id".into(), json!(after.snapshot_id));
    }
    Ok(out)
}

/// Advisory `bloat_signals` attached to a landed `commit` reply when `[policy]` enables bloat
/// checks and at least one signal fires. Returns `None` when disabled, clean, or unavailable.
pub(crate) fn commit_bloat_advisory(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    repo_root: Option<&Path>,
    commit: &Commit,
) -> Option<Value> {
    let policy =
        SgpServer::load_repo_policy_at_snapshot(store, &commit.snapshot_id, repo_root).ok()?;
    if !policy.has_active_bloat_checks() {
        return None;
    }
    let base = commit
        .parents
        .first()
        .and_then(|id| store.get_commit(id).ok());
    let (before, after) = crate::diff_refs::diff_snapshots(store, base.as_ref(), commit).ok()?;
    let options = BloatPolicyOptions::from_repo_policy(&policy);
    let report = analyze_diff_with_store(store, &before, &after, Some(adapter), &options).ok()?;
    if report.signals.is_empty() {
        return None;
    }
    serde_json::to_value(report).ok()
}

/// Advisory `bloat_signals` for `diff_refs`, `export_pr`, and `slice_pr`.
///
/// - `requested == Some(false)` -> always `Ok(None)`
/// - `requested == Some(true)` -> runs with [`BloatPolicyOptions::audit_default`]
/// - `requested == None` -> runs only when the target snapshot's `sace.toml` `[policy]` opts in
pub(crate) fn diff_bloat_advisory(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    repo_root: Option<&Path>,
    before: &Snapshot,
    after: &Snapshot,
    path_prefix: &str,
    requested: Option<bool>,
) -> Result<Option<Value>, String> {
    if requested == Some(false) {
        return Ok(None);
    }
    let policy = SgpServer::load_repo_policy_at_snapshot(store, &after.snapshot_id, repo_root)?;
    let mut options = if requested == Some(true) {
        BloatPolicyOptions::audit_default(&policy)
    } else if policy.has_active_bloat_checks() {
        BloatPolicyOptions::from_repo_policy(&policy)
    } else {
        return Ok(None);
    };
    path_prefix
        .trim_start_matches("./")
        .clone_into(&mut options.path_prefix);
    let report = analyze_diff_with_store(store, before, after, Some(adapter), &options)
        .map_err(|e| e.to_string())?;
    let value = serde_json::to_value(report).map_err(|e| e.to_string())?;
    Ok(Some(value))
}

fn apply_param_overrides(options: &mut BloatPolicyOptions, params: &Value) -> Result<(), String> {
    if let Some(prefix) = str_param(params, "path_prefix") {
        prefix
            .trim_start_matches("./")
            .clone_into(&mut options.path_prefix);
    }
    if let Some(v) = params.get("duplicate_helpers").and_then(Value::as_bool) {
        options.duplicate_helpers = v;
    }
    if let Some(v) = params.get("orphan_symbols").and_then(Value::as_bool) {
        options.orphan_symbols = v;
    }
    if let Some(v) = params
        .get("include_exported_orphans")
        .and_then(Value::as_bool)
    {
        options.include_exported_orphans = v;
    }
    if let Some(limit) = params.get("max_container_lines").and_then(Value::as_u64) {
        if limit == 0 {
            return Err("max_container_lines must be at least 1".into());
        }
        options.max_container_lines = Some(usize_param(limit));
    }
    if let Some(limit) = params.get("max_symbol_lines").and_then(Value::as_u64) {
        if limit == 0 {
            return Err("max_symbol_lines must be at least 1".into());
        }
        options.max_symbol_lines = Some(usize_param(limit));
    }
    if let Some(limit) = params.get("min_spillover_lines").and_then(Value::as_u64) {
        if limit == 0 {
            return Err("min_spillover_lines must be at least 1".into());
        }
        options.min_spillover_lines = Some(usize_param(limit));
    }
    if let Some(mode) = str_param(params, "enforcement") {
        options.enforcement = match mode {
            "warn" => PolicyEnforcement::Warn,
            "error" => PolicyEnforcement::Error,
            other => {
                return Err(format!(
                    "invalid enforcement `{other}` (expected warn or error)"
                ));
            }
        };
    }
    Ok(())
}

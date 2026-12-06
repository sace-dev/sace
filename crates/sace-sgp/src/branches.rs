//! Prototype branch refs (issue #7): `create_branch`, `list_branches`, `delete_branch`.
//!
//! A branch is a plain SACE ref. `create_branch` forks it with `cas_ref(name, None, commit)`, so
//! a concurrent create of the same name fails cleanly; `delete_branch` refuses `main` and any
//! ref an open transaction targets, then drops the ref so `gc_sweep` can reclaim snapshots
//! only it reached (`refs ∪ gc_pins` roots, `proofs/SACE/GC.lean`).

use crate::SgpServer;
use sace_engine::{CommitError, ObjectStore, StoreError};
use serde_json::{Value, json};

/// The protected default ref: `delete_branch` never removes it ([`sace_engine::PROTECTED_REF`]).
pub const MAIN_REF: &str = sace_engine::PROTECTED_REF;

/// Tools served by this module (`SgpServer::handle` routes them here).
pub const BRANCH_TOOLS: [&str; 3] = ["create_branch", "list_branches", "delete_branch"];

/// Longest accepted branch name, in bytes.
pub const MAX_BRANCH_NAME_LEN: usize = 200;

/// Validate a new branch name: non-empty, at most [`MAX_BRANCH_NAME_LEN`] bytes, only
/// `[A-Za-z0-9._/-]` (so no whitespace, NUL or control characters), no `..`, no leading or
/// trailing `/` and no empty `//` path segment.
///
/// # Errors
///
/// A message starting with `invalid branch name` naming the violated rule.
pub fn validate_branch_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("invalid branch name: must be non-empty".to_string());
    }
    if name.len() > MAX_BRANCH_NAME_LEN {
        return Err(format!(
            "invalid branch name: longer than {MAX_BRANCH_NAME_LEN} bytes"
        ));
    }
    if let Some(bad) = name
        .chars()
        .find(|c| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-')))
    {
        return Err(format!(
            "invalid branch name `{}`: character {bad:?} is not in [A-Za-z0-9._/-]",
            name.escape_debug()
        ));
    }
    if name.contains("..") {
        return Err(format!(
            "invalid branch name `{name}`: must not contain `..`"
        ));
    }
    if name.starts_with('/') || name.ends_with('/') {
        return Err(format!(
            "invalid branch name `{name}`: must not start or end with `/`"
        ));
    }
    if name.contains("//") {
        return Err(format!(
            "invalid branch name `{name}`: empty `//` path segment"
        ));
    }
    Ok(())
}

impl SgpServer {
    /// `tools/list` schemas of [`BRANCH_TOOLS`].
    pub(crate) fn branch_tool_schemas() -> Value {
        json!([
            { "name": "create_branch", "description": "Atomically create branch `name` (e.g. proto/x) from from_ref; refused if it exists. Names: [A-Za-z0-9._/-], no `..`, no leading / trailing / double `/`. Use begin_tx(ref) / run_tests(ref); land with merge_branches", "inputSchema": { "type": "object", "required": ["name"], "properties": { "name": { "type": "string" }, "from_ref": { "type": "string", "description": crate::REF_PARAM_DESC } } } },
            { "name": "list_branches", "description": "Every ref by name, with HEAD commit_id and snapshot_id", "inputSchema": { "type": "object", "properties": {} } },
            { "name": "delete_branch", "description": "Delete branch `name`. Refuses main and any ref an open tx targets (commit or abort it first); snapshots only it reached become gc_sweep-able", "inputSchema": { "type": "object", "required": ["name"], "properties": { "name": { "type": "string" } } } }
        ])
    }

    /// Run branch tool `tool` (one of [`BRANCH_TOOLS`]).
    ///
    /// # Errors
    ///
    /// Invalid / missing parameters, an unknown `from_ref`, an existing target (`create_branch`),
    /// a protected, missing or in-use ref (`delete_branch`), or a store failure.
    pub(crate) fn branch_tool(
        &self,
        store: &mut dyn ObjectStore,
        tool: &str,
        params: &Value,
        failure_detail: &mut Option<Value>,
    ) -> Result<Value, String> {
        let name = || {
            params
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{tool}: `name` is required"))
        };
        match tool {
            "create_branch" => {
                let name = name()?;
                validate_branch_name(name)?;
                let from_ref = params
                    .get("from_ref")
                    .and_then(Value::as_str)
                    .unwrap_or(MAIN_REF);
                let from = Self::resolve_commit(store, from_ref)?;
                store
                    .cas_ref(name, None, from.commit_id.clone())
                    .map_err(|e| match e {
                        StoreError::CasFailed { actual, .. } => format!(
                            "branch `{name}` already exists at {} (conflict: create_branch never moves an existing ref)",
                            actual.unwrap_or_default()
                        ),
                        other => other.to_string(),
                    })?;
                Ok(json!({
                    "name": name,
                    "commit_id": from.commit_id,
                    "snapshot_id": from.snapshot_id,
                    "from_ref": from_ref,
                }))
            }
            "list_branches" => {
                let branches: Vec<Value> = store
                    .list_refs()
                    .into_iter()
                    .map(|(name, commit_id)| {
                        let snapshot_id = store
                            .get_commit(&commit_id)
                            .map_or(Value::Null, |c| Value::String(c.snapshot_id));
                        json!({ "name": name, "commit_id": commit_id, "snapshot_id": snapshot_id })
                    })
                    .collect();
                Ok(json!({ "branches": branches }))
            }
            "delete_branch" => {
                let name = name()?;
                let protections = Self::load_effective_branch_protections(
                    store,
                    name,
                    self.repo_root.as_deref(),
                )?;
                if let Err(err) = sace_engine::review_packet::check_branch_protection(
                    &protections,
                    name,
                    sace_model::BranchAction::Delete,
                ) {
                    return crate::review_merge::record_review_error(failure_detail, &err);
                }
                // The guard (protected `main`, no open tx on the ref) lives in the engine
                // (issue #256): `CommitEngine::delete_ref` is the only way to delete a branch.
                let previous_snapshot_id = store
                    .get_ref(name)
                    .and_then(|head| store.get_commit(&head))
                    .map_or(Value::Null, |c| Value::String(c.snapshot_id));
                let deleted = self
                    .commit_engine
                    .delete_ref(store, name)
                    .map_err(|e| match e {
                        CommitError::Store(StoreError::RefNotFound(_)) => {
                            format!("branch not found: {name}")
                        }
                        other => other.to_string(),
                    })?;
                Ok(json!({
                    "deleted": name,
                    "previous_commit_id": deleted,
                    "previous_snapshot_id": previous_snapshot_id,
                }))
            }
            other => Err(format!("unknown branch tool: {other}")),
        }
    }
}

//! Prototype branch refs (issue #7, #367): `create_branch`, `list_branches`, `delete_branch`.
//!
//! A branch is a plain SACE ref. SACE is main-first (#367): `create_branch` evaluates
//! `[policy.branches]` via [`sace_engine::policy::evaluate_branch_create`] before forking with
//! `cas_ref(name, None, commit)`, so non-admin (`Role::Commit`) callers are denied by default
//! unless `[policy.branches] allow_agent_create = true` is configured and a typed `reason` is
//! supplied. `delete_branch` refuses `main` and any ref an open transaction targets, then drops
//! the ref so `gc_sweep` can reclaim snapshots only it reached (`refs ∪ gc_pins` roots,
//! `proofs/SACE/GC.lean`).

use crate::SgpServer;
use sace_engine::{CommitError, ObjectStore, StoreError};
use sace_model::{BranchAuditRecord, BranchReason};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

/// Shared in-memory branch audit table for a stateful `SgpServer` and its pooled readers (#367).
pub type SharedBranchAudit = Arc<Mutex<BTreeMap<String, BranchAuditRecord>>>;

/// Allocate an empty [`SharedBranchAudit`] table.
#[must_use]
pub fn new_shared_branch_audit() -> SharedBranchAudit {
    Arc::new(Mutex::new(BTreeMap::new()))
}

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

fn parse_branch_reason(params: &Value) -> Result<Option<BranchReason>, String> {
    match params.get("reason") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) if raw.trim().is_empty() => Ok(None),
        Some(Value::String(raw)) => BranchReason::parse(raw).map(Some).ok_or_else(|| {
            format!(
                "create_branch: invalid `reason` `{raw}`; expected one of: experiment, breaking_migration, release, quarantine"
            )
        }),
        Some(_) => Err(
            "create_branch: `reason` must be a string (experiment, breaking_migration, release, quarantine)"
                .to_owned(),
        ),
    }
}

impl SgpServer {
    /// Share a single [`SharedBranchAudit`] table across the stateful server and pooled readers.
    #[must_use]
    pub fn with_shared_branch_audit(mut self, audit: SharedBranchAudit) -> Self {
        self.branch_audit = audit;
        self
    }

    /// Snapshot of recorded audit metadata for branches created through this server instance.
    #[must_use]
    pub fn branch_audit_records(&self) -> BTreeMap<String, BranchAuditRecord> {
        self.branch_audit
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// `tools/list` schemas of [`BRANCH_TOOLS`].
    pub(crate) fn branch_tool_schemas() -> Value {
        json!([
            {
                "name": "create_branch",
                "description": "Main-first default-deny: non-admin (Role::Commit) callers cannot create branches by default — work directly on `main` and cut PRs with `sgp pr` / `slice_pr`. Requires Role::Admin, or `[policy.branches] allow_agent_create = true` in `sace.toml` with a typed `reason` (experiment | breaking_migration | release | quarantine). Atomically creates branch `name` from `from_ref`; refused if it exists. Names: [A-Za-z0-9._/-], no `..`, no leading / trailing / double `/`.",
                "inputSchema": {
                    "type": "object",
                    "required": ["name"],
                    "properties": {
                        "name": { "type": "string" },
                        "from_ref": { "type": "string", "description": crate::REF_PARAM_DESC },
                        "reason": {
                            "type": "string",
                            "enum": ["experiment", "breaking_migration", "release", "quarantine"],
                            "description": "Typed justification for creating a non-main branch (experiment | breaking_migration | release | quarantine)."
                        }
                    }
                }
            },
            {
                "name": "list_branches",
                "description": "Every ref by name, with HEAD commit_id, snapshot_id, and recorded branch audit metadata (`reason`, `created_by`) when available",
                "inputSchema": { "type": "object", "properties": {} }
            },
            {
                "name": "delete_branch",
                "description": "Delete branch `name`. Refuses main and any ref an open tx targets (commit or abort it first); snapshots only it reached become gc_sweep-able",
                "inputSchema": { "type": "object", "required": ["name"], "properties": { "name": { "type": "string" } } }
            }
        ])
    }

    /// Run branch tool `tool` (one of [`BRANCH_TOOLS`]).
    ///
    /// # Errors
    ///
    /// Invalid / missing parameters, policy denial (`policy.main_first`), an unknown `from_ref`,
    /// an existing target (`create_branch`), a protected, missing or in-use ref (`delete_branch`),
    /// or a store failure.
    pub(crate) fn branch_tool(
        &mut self,
        store: &mut dyn ObjectStore,
        req: &crate::ToolRequest,
        failure_detail: &mut Option<Value>,
    ) -> Result<Value, String> {
        // @sace-calls create_branch_tool
        // @sace-calls list_branches_tool
        // @sace-calls delete_branch_tool
        match req.tool.as_str() {
            "create_branch" => {
                self.create_branch_tool(store, &req.session_id, &req.params, failure_detail)
            }
            "list_branches" => Ok(self.list_branches_tool(store)),
            "delete_branch" => self.delete_branch_tool(store, &req.params, failure_detail),
            other => Err(format!("unknown branch tool: {other}")),
        }
    }

    fn create_branch_tool(
        &mut self,
        store: &mut dyn ObjectStore,
        session_id: &str,
        params: &Value,
        failure_detail: &mut Option<Value>,
    ) -> Result<Value, String> {
        // @sace-calls parse_branch_reason
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "create_branch: `name` is required".to_owned())?;
        validate_branch_name(name)?;
        let requested_reason = parse_branch_reason(params)?;
        let from_ref = params
            .get("from_ref")
            .and_then(Value::as_str)
            .unwrap_or(MAIN_REF);
        let from = Self::resolve_commit(store, from_ref)?;
        let repo_policy =
            Self::load_effective_repo_policy(store, from_ref, self.repo_root.as_deref())?;
        let recorded_reason = match sace_engine::policy::evaluate_branch_create(
            &repo_policy.branches,
            self.commit_engine.caller_policy_scope(),
            name,
            requested_reason,
        ) {
            Ok(reason) => reason,
            Err(violation) => {
                let fix_hint = violation.fix_hint.clone();
                let message =
                    Self::policy_tool_error(failure_detail, &CommitError::PolicyDenied(violation));
                if let Some(Value::Object(obj)) = failure_detail.as_mut() {
                    obj.insert("fix_hint".to_owned(), Value::String(fix_hint));
                }
                return Err(message);
            }
        };
        store
            .cas_ref(name, None, from.commit_id.clone())
            .map_err(|e| match e {
                StoreError::CasFailed { actual, .. } => format!(
                    "branch `{name}` already exists at {} (conflict: create_branch never moves an existing ref)",
                    actual.unwrap_or_default()
                ),
                other => other.to_string(),
            })?;
        let created_by = self.author_for(session_id);
        let created_at_ms = i64::try_from(self.clock.0.now_ms()).unwrap_or(i64::MAX);
        self.branch_audit
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                name.to_owned(),
                BranchAuditRecord {
                    branch: name.to_owned(),
                    reason: recorded_reason,
                    created_by: created_by.clone(),
                    from_ref: from_ref.to_owned(),
                    created_at_ms,
                },
            );
        let mut reply = json!({
            "name": name,
            "commit_id": from.commit_id,
            "snapshot_id": from.snapshot_id,
            "from_ref": from_ref,
            "created_by": created_by,
        });
        if let (Some(reason), Value::Object(obj)) = (recorded_reason, &mut reply) {
            obj.insert("reason".to_owned(), json!(reason));
        }
        Ok(reply)
    }

    fn list_branches_tool(&self, store: &dyn ObjectStore) -> Value {
        let audit = self.branch_audit_records();
        let branches: Vec<Value> = store
            .list_refs()
            .into_iter()
            .map(|(name, commit_id)| {
                let snapshot_id = store
                    .get_commit(&commit_id)
                    .map_or(Value::Null, |c| Value::String(c.snapshot_id));
                let mut entry = json!({
                    "name": name,
                    "commit_id": commit_id,
                    "snapshot_id": snapshot_id,
                });
                if let (Some(record), Value::Object(obj)) = (audit.get(&name), &mut entry) {
                    obj.insert("created_by".to_owned(), json!(record.created_by));
                    if let Some(reason) = record.reason {
                        obj.insert("reason".to_owned(), json!(reason));
                    }
                }
                entry
            })
            .collect();
        json!({ "branches": branches })
    }

    fn delete_branch_tool(
        &mut self,
        store: &mut dyn ObjectStore,
        params: &Value,
        failure_detail: &mut Option<Value>,
    ) -> Result<Value, String> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| "delete_branch: `name` is required".to_owned())?;
        let protections =
            Self::load_effective_branch_protections(store, name, self.repo_root.as_deref())?;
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
        self.branch_audit
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(name);
        Ok(json!({
            "deleted": name,
            "previous_commit_id": deleted,
            "previous_snapshot_id": previous_snapshot_id,
        }))
    }
}

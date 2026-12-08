use crate::AppState;
use crate::auth::AgentClaims;
use crate::git_clone::GitToken;
use crate::registry::{
    AddAdaptersOutcome, AddAdaptersRequest, RegistryError, RepoEntry, RepoHandle,
};
use crate::repo_backend::{
    AdoptedTxResult, ImportSummary, ImportTracker, TxHandoffError, TxInspect, TxSummary,
};
use crate::tx_store::{DurableTxMeta, TxStoreError};
use axum::http::StatusCode;
use sace_engine::ObjectStore;
use sace_sgp::{SgpServer, ToolRequest};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;

use super::deps;
use super::git::{self, GitPullParams, GitStatus};
use super::handlers::canonical_repo_root;
use super::new_project;
use super::tx_handlers::promotion_error;
use super::types::{
    BeginTxRequest, Readiness, RegisterRepoRequest, RepoSummary, RestBackend, RestError,
    TxAdminBackend,
};

/// Production binding over the shared [`AppState`].
///
/// Bearer tokens: [`crate::auth::TokenStore::verify_bearer`]. Repos: [`crate::registry`].
/// Read tools run a fresh [`SgpServer`] on a dedicated read connection to the repo's `SQLite`
/// WAL DB (the registry's shared store is `&`-only, `SgpServer::handle` needs `&mut`).
/// Transactions: the repo's [`crate::tx_store::DurableTxStore`]; the REST layer has already
/// checked ownership, so the owner's `agent_id` is passed through.
impl RestBackend for AppState {
    fn authenticate(&self, bearer_token: &str) -> Option<AgentClaims> {
        self.auth.verify_bearer(bearer_token).ok()
    }

    fn readiness(&self) -> Result<Readiness, RestError> {
        Ok(Readiness {
            repo_count: self.registry.list().len(),
            token_count: self.auth.token_count(),
        })
    }

    fn list_repos(&self) -> Vec<RepoSummary> {
        self.registry.list().into_iter().map(repo_summary).collect()
    }

    fn register_repo(&self, request: &RegisterRepoRequest) -> Result<RepoSummary, RestError> {
        let adapters = crate::registry::registration_adapters(
            crate::registry::parse_adapter_specs(&request.adapters)
                .map_err(|e| registry_error(&e))?,
            &self.registry.config().default_adapters,
            request.default_text_fallback.unwrap_or(true),
        );
        let entry = self
            .registry
            .new_entry(&request.repo_id, request.repo_root.clone(), adapters)
            .map_err(|e| registry_error(&e))?;
        if let Some(db_path) = &request.db_path
            && *db_path != entry.db_path
        {
            return Err(RestError::bad_request(format!(
                "db_path must be `{}` (derived from data_dir and repo_id)",
                entry.db_path.display()
            )));
        }
        self.registry
            .register_repo(entry.clone())
            .map_err(|e| registry_error(&e))?;
        Ok(repo_summary(entry))
    }

    fn import_tracker(&self) -> Option<Arc<ImportTracker>> {
        Some(Arc::clone(&self.imports))
    }

    fn import_repo(
        &self,
        request: &RegisterRepoRequest,
        agent_id: &str,
    ) -> Result<ImportSummary, RestError> {
        let repo_root = request
            .repo_root
            .as_deref()
            .ok_or_else(|| RestError::bad_request("`import: true` requires `repo_root`"))?;
        let expected = self
            .registry
            .db_path_for(&request.repo_id)
            .map_err(|e| registry_error(&e))?;
        if let Some(db_path) = &request.db_path
            && *db_path != expected
        {
            return Err(RestError::bad_request(format!(
                "db_path must be `{}` (derived from data_dir and repo_id)",
                expected.display()
            )));
        }
        let adapters = crate::registry::registration_adapters(
            crate::registry::parse_adapter_specs(&request.adapters)
                .map_err(|e| registry_error(&e))?,
            &self.registry.config().default_adapters,
            request.default_text_fallback.unwrap_or(true),
        );
        if request.auto_sync_secs.is_some() && sace_git::clean_head_sha(repo_root).is_none() {
            return Err(RestError::bad_request(
                "auto_sync_secs requires a clean initial Git checkout",
            ));
        }
        let mut entry = self
            .registry
            .new_entry(&request.repo_id, Some(repo_root.into()), adapters)
            .map_err(|e| registry_error(&e))?;
        entry.auto_sync_secs = request.auto_sync_secs;
        crate::repo_backend::import_fail_closed_with(&self.registry, &request.repo_id, || {
            self.registry
                .import_configured_repo(entry, repo_root, agent_id)
        })
        .map_err(|e| registry_error(&e))
    }

    fn create_project(
        &self,
        request: &crate::project_new::NewProjectRequest,
        agent_id: &str,
    ) -> Result<crate::project_new::NewProjectSummary, RestError> {
        new_project::create_project_on_state(self, request, agent_id)
    }

    fn clone_git_repo(
        &self,
        repo_id: &str,
        git_url: &str,
        git_token: Option<&GitToken>,
    ) -> Result<PathBuf, RestError> {
        crate::registry::validate_repo_id(repo_id).map_err(|e| registry_error(&e))?;
        let dest = crate::git_clone::checkout_dir(&self.registry.config().data_dir, repo_id);
        crate::git_clone::clone_checkout(
            git_url,
            git_token.map(GitToken::expose),
            &dest,
            self.clock.as_ref(),
        )
        .map_err(|e| match e {
            crate::git_clone::CloneError::Exists(message) => RestError::conflict(message),
            crate::git_clone::CloneError::Failed(message) => {
                RestError::new(StatusCode::BAD_GATEWAY, "git_clone_failed", message)
            }
        })?;
        canonical_repo_root(&dest).inspect_err(|_| crate::git_clone::discard_checkout(&dest))
    }

    fn call_tool(
        &self,
        repo_id: &str,
        claims: &AgentClaims,
        tool: &str,
        params: &Value,
    ) -> Result<Value, RestError> {
        if params.get("tx_id").is_some() {
            return Err(RestError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "tx_id overlay reads are only available over SGP",
            ));
        }
        let handle = repo_handle(self, repo_id)?;
        if tool == deps::INSTALL_PACKAGES_TOOL {
            // Writes: its commit runs on the runtime's ONE writer connection, not this read one.
            return deps::install_packages_on_runtime(self, &handle, claims, params);
        }
        if sace_sgp::branches::BRANCH_TOOLS.contains(&tool) {
            return branch_tool_on_runtime(&handle, claims, tool, params);
        }
        let mut store = SqliteStore::open(&handle.entry().db_path, READ_STORE_CACHE_CAP)
            .map_err(|e| RestError::unavailable(format!("cannot open repo `{repo_id}`: {e}")))?;
        let mut server =
            SgpServer::new(1, MAX_TOOL_WARNINGS).with_agent_id(claims.agent_id.as_str());
        // `include_deps` / `read_dependency` read the repo's lockfiles (never written).
        if let Some(root) = &handle.entry().repo_root {
            server = server.with_repo_root(root.clone());
        }
        let request = ToolRequest {
            session_id: claims.agent_id.clone(),
            tool: tool.to_string(),
            params: params.clone(),
        };
        let started_ms = self.clock.now_ms();
        let response = server.handle(&mut store, handle.adapter().as_ref(), &request);
        crate::metrics::ServerMetrics::inc(&self.metrics.reads_total);
        self.metrics
            .read_duration_ms
            .observe_ms(self.clock.now_ms().saturating_sub(started_ms));
        if response.ok {
            Ok(response.result)
        } else {
            let message = response
                .result
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("tool call failed");
            Err(RestError::from_tool_error(message))
        }
    }

    fn call_tx_tool(
        &self,
        repo_id: &str,
        claims: &AgentClaims,
        tx_id: &str,
        tool: &str,
        params: &Value,
    ) -> Result<Value, RestError> {
        let handle = repo_handle(self, repo_id)?;
        if tool == "diff_tx" {
            return handle
                .diff_tx_readonly(tx_id, params)
                .map_err(|e| tx_handoff_error(&e));
        }
        let parsed_engine = tx_id.parse::<u64>().ok();
        let engine_tx = handle
            .sgp()
            .leases_snapshot()
            .into_iter()
            .find(|(id, link)| parsed_engine == Some(*id) || link.durable_tx_id == tx_id)
            .map(|(engine_tx, _)| engine_tx)
            .ok_or_else(|| {
                RestError::conflict(format!(
                    "transaction `{tx_id}` has no staged SGP transaction: REST `POST /tx` only \
                     opens a lease; stage edits over SGP (`begin_tx`, `write_symbol`, ...) and \
                     use the durable id it returns (`lease.durable_tx_id`)"
                ))
            })?;
        let mut arguments = params.clone();
        if let Some(obj) = arguments.as_object_mut() {
            obj.insert("tx_id".into(), json!(engine_tx));
        }
        let msg = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        });
        let session = format!("rest:{}", claims.agent_id);
        let reply = crate::sgp_http::SgpBackend::handle_authenticated_jsonrpc(
            handle.as_ref(),
            &session,
            &msg,
            claims,
        )
        .ok_or_else(|| RestError::internal(format!("`{tool}` produced no reply")))?;
        if let Some(error) = reply.get("error") {
            if let Some(refusal) = RestError::policy_denied(error) {
                return Err(refusal);
            }
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("tool call failed");
            let status = match error.get("code").and_then(Value::as_i64) {
                Some(crate::sgp_http::rpc_code::LEASE_EXPIRED) => 410,
                Some(crate::sgp_http::rpc_code::TX_BUSY) => 409,
                Some(crate::sgp_http::rpc_code::OVERLOADED) => 429,
                _ => 500,
            };
            return Err(RestError::from_status(status, message));
        }
        let response = crate::sgp_http::tool_response(&reply)
            .ok_or_else(|| RestError::internal(format!("`{tool}` reply has no tool result")))?;
        if response.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(response.get("result").cloned().unwrap_or(Value::Null))
        } else {
            let message = response
                .pointer("/result/error")
                .and_then(Value::as_str)
                .unwrap_or("tool call failed");
            Err(RestError::from_tool_error(message))
        }
    }

    fn begin_tx(
        &self,
        repo_id: &str,
        claims: &AgentClaims,
        request: &BeginTxRequest,
    ) -> Result<DurableTxMeta, RestError> {
        let handle = repo_handle(self, repo_id)?;
        let base = resolve_snapshot(handle.store(), request.git_ref.as_deref().unwrap_or("main"))?;
        let tx_store = handle.tx_store();
        let lease_ms = request
            .lease_ms
            .unwrap_or_else(|| tx_store.default_lease_ms());
        tx_store
            .begin_tx(&claims.agent_id, &base, lease_ms)
            .map_err(|e| tx_store_error(&e))
    }

    fn get_tx(&self, repo_id: &str, tx_id: &str) -> Result<DurableTxMeta, RestError> {
        let handle = repo_handle(self, repo_id)?;
        handle
            .inspect_tx(tx_id)
            .map(|inspect| inspect.meta)
            .map_err(|e| tx_handoff_error(&e))
    }

    fn heartbeat_tx(&self, repo_id: &str, tx_id: &str) -> Result<DurableTxMeta, RestError> {
        let handle = repo_handle(self, repo_id)?;
        let meta = handle
            .inspect_tx(tx_id)
            .map(|inspect| inspect.meta)
            .map_err(|e| tx_handoff_error(&e))?;
        let tx_store = handle.tx_store();
        tx_store
            .heartbeat(&meta.tx_id, &meta.agent_id, tx_store.default_lease_ms())
            .map_err(|e| tx_store_error(&e))
    }

    fn abort_tx(
        &self,
        repo_id: &str,
        claims: &AgentClaims,
        tx_id: &str,
    ) -> Result<DurableTxMeta, RestError> {
        let handle = repo_handle(self, repo_id)?;
        handle
            .abort_tx_full(
                tx_id,
                &claims.agent_id,
                claims.role == crate::auth::Role::Admin,
                &self.sgp_sessions,
            )
            .map_err(|e| tx_handoff_error(&e))
    }

    fn git_defaults(
        &self,
        repo_id: &str,
    ) -> Result<(sace_sgp::repo_config::GitBridge, Option<PathBuf>), RestError> {
        let handle = repo_handle(self, repo_id)?;
        let bridge = handle
            .sgp()
            .git_bridge_strict(handle.store().as_ref())
            .map_err(RestError::conflict)?;
        Ok((bridge, handle.entry().repo_root))
    }

    fn git_status(
        &self,
        repo_id: &str,
        target_ref: &str,
        tracking_ref: &str,
    ) -> Result<GitStatus, RestError> {
        let handle = repo_handle(self, repo_id)?;
        git::status_from_store(handle.store().as_ref(), target_ref, tracking_ref)
    }

    fn git_pull(
        &self,
        repo_id: &str,
        claims: &AgentClaims,
        params: &GitPullParams,
    ) -> Result<Value, RestError> {
        git::pull_on_runtime(self, repo_id, claims, params)
    }

    fn git_pr(
        &self,
        repo_id: &str,
        request: &sace_git::pr::ExportPrRequest,
    ) -> Result<sace_git::pr::ExportPrReport, RestError> {
        git::export_pr_on_runtime(self, repo_id, request)
    }

    fn add_adapters(
        &self,
        repo_id: &str,
        _claims: &AgentClaims,
        request: AddAdaptersRequest,
    ) -> Result<AddAdaptersOutcome, RestError> {
        self.registry
            .add_adapters(repo_id, request)
            .map_err(|e| promotion_error(&e))
    }

    fn reload(&self) -> Result<Value, RestError> {
        let outcome = self.reload_admin_files();
        let tokens = match &outcome.tokens {
            Ok(reloaded) => json!({ "reloaded": reloaded, "count": outcome.token_count }),
            Err(e) => json!({ "error": e, "count": outcome.token_count }),
        };
        let repos = match &outcome.repos {
            Ok(report) => json!(report),
            Err(e) => json!({ "error": e }),
        };
        if outcome.tokens.is_err() || outcome.repos.is_err() {
            return Err(RestError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "reload_rejected",
                format!("live state kept; tokens: {tokens}; repos: {repos}"),
            ));
        }
        Ok(json!({ "ok": true, "tokens": tokens, "repos": repos }))
    }
}

/// Entry cache of the per-call read connection [`AppState`] opens for REST tool calls.
pub(super) const READ_STORE_CACHE_CAP: usize = 4;

/// Piggybacked stale-contract warnings kept per REST tool call.
pub(super) const MAX_TOOL_WARNINGS: usize = 32;

pub(super) fn repo_summary(entry: RepoEntry) -> RepoSummary {
    RepoSummary {
        auto_sync: crate::auto_sync::status(&entry),
        import_manifest: entry.import_manifest.as_deref().cloned(),
        repo_id: entry.repo_id,
        db_path: entry.db_path.display().to_string(),
        repo_root: entry.repo_root.map(|p| p.display().to_string()),
    }
}

pub(super) fn registry_error(err: &RegistryError) -> RestError {
    let message = err.to_string();
    match err {
        RegistryError::InvalidRepoId(_)
        | RegistryError::DbPathMismatch { .. }
        | RegistryError::NoAdapters(_)
        | RegistryError::InvalidAdapterSpec { .. } => RestError::bad_request(message),
        RegistryError::NotFound(_) => RestError::not_found(message),
        RegistryError::AlreadyRegistered(_)
        | RegistryError::AlreadyImported(_)
        | RegistryError::Busy(_) => RestError::conflict(message),
        RegistryError::Adapter(_) => {
            RestError::new(StatusCode::UNPROCESSABLE_ENTITY, "import_failed", message)
        }
        RegistryError::Pin(_) => RestError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "adapter_pin_failed",
            message,
        ),
        RegistryError::Saturated { .. } => RestError::unavailable(message),
        _ => RestError::internal(message),
    }
}

pub(super) fn tx_store_error(err: &TxStoreError) -> RestError {
    RestError::from_status(err.http_status(), err.to_string())
}

pub(super) fn repo_handle(state: &AppState, repo_id: &str) -> Result<Arc<RepoHandle>, RestError> {
    state
        .registry
        .open_or_get(repo_id)
        .map_err(|e| registry_error(&e))
}

/// Run a branch tool on the repo's shared SGP runtime (its ONE writer connection and the
/// `CommitEngine` holding every open SGP tx), so `delete_branch` sees in-flight transactions
/// and no second writer races the WAL. The session key is REST-scoped (`rest:<agent>`) so it
/// never consumes the agent's SGP session warnings.
pub(super) fn branch_tool_on_runtime(
    handle: &RepoHandle,
    claims: &AgentClaims,
    tool: &str,
    params: &Value,
) -> Result<Value, RestError> {
    use crate::sgp_http::SgpBackend as _;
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
        let message = result
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("tool call failed");
        let code = result
            .get("error_code")
            .and_then(Value::as_str)
            .or_else(|| result.get("code").and_then(Value::as_str))
            .unwrap_or("");
        if matches!(code, "POLICY_DENIED" | "policy_denied")
            || result.get("policy_violation").is_some()
        {
            let detail = result
                .get("policy_violation")
                .and_then(Value::as_object)
                .cloned()
                .or_else(|| {
                    result.as_object().map(|obj| {
                        obj.iter()
                            .filter(|(k, _)| !matches!(k.as_str(), "error" | "code" | "error_code"))
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect()
                    })
                })
                .unwrap_or_default();
            let err = RestError::new(StatusCode::FORBIDDEN, "policy_denied", message);
            return Err(if detail.is_empty() {
                err
            } else {
                err.with_detail(detail)
            });
        }
        if matches!(code, "ProtectedRefViolation" | "protected_ref_violation") {
            let detail: serde_json::Map<String, Value> = result
                .as_object()
                .map(|obj| {
                    obj.iter()
                        .filter(|(k, _)| !matches!(k.as_str(), "error" | "code" | "error_code"))
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect()
                })
                .unwrap_or_default();
            let err = RestError::new(StatusCode::FORBIDDEN, "ProtectedRefViolation", message);
            return Err(if detail.is_empty() {
                err
            } else {
                err.with_detail(detail)
            });
        }
        Err(RestError::from_tool_error(message))
    }
}

/// Snapshot id at a ref name (or a commit id).
pub(super) fn resolve_snapshot(store: &SqliteStore, git_ref: &str) -> Result<String, RestError> {
    let commit = match store.get_ref(git_ref) {
        Ok(commit_id) => store.get_commit(&commit_id),
        Err(_) => store.get_commit(git_ref),
    }
    .map_err(|e| RestError::not_found(format!("cannot resolve ref `{git_ref}`: {e}")))?;
    Ok(commit.snapshot_id)
}

impl TxAdminBackend for AppState {
    fn list_txs(&self, repo_id: &str) -> Result<Vec<TxSummary>, RestError> {
        let handle = repo_handle(self, repo_id)?;
        handle.list_open_txs().map_err(|e| tx_handoff_error(&e))
    }

    fn inspect_tx_detail(
        &self,
        repo_id: &str,
        tx_id: &str,
    ) -> Result<Option<TxInspect>, RestError> {
        let handle = repo_handle(self, repo_id)?;
        handle
            .inspect_tx(tx_id)
            .map(Some)
            .map_err(|e| tx_handoff_error(&e))
    }

    fn adopt_tx(
        &self,
        repo_id: &str,
        claims: &AgentClaims,
        tx_id: &str,
        scoped_session_id: &str,
        force: bool,
    ) -> Result<AdoptedTxResult, RestError> {
        let handle = repo_handle(self, repo_id)?;
        handle
            .adopt_tx(
                tx_id,
                &claims.agent_id,
                scoped_session_id,
                force,
                &self.sgp_sessions,
            )
            .map_err(|e| tx_handoff_error(&e))
    }

    fn export_tx(
        &self,
        repo_id: &str,
        _claims: &AgentClaims,
        tx_id: &str,
    ) -> Result<Value, RestError> {
        let handle = repo_handle(self, repo_id)?;
        handle
            .export_tx_readonly(tx_id)
            .map_err(|e| tx_handoff_error(&e))
    }
}

pub(super) fn tx_handoff_error(err: &TxHandoffError) -> RestError {
    match err {
        TxHandoffError::NotFound(msg) => RestError::not_found(msg),
        TxHandoffError::LeaseExpired(msg) => RestError::lease_expired(msg),
        TxHandoffError::Busy(msg) => RestError::new(StatusCode::CONFLICT, "tx_busy", msg),
        TxHandoffError::ActiveLease {
            message,
            agent_id,
            lease_expires_at_ms,
            remaining_ms,
            idle_ms,
        } => {
            let mut detail = serde_json::Map::new();
            detail.insert("agent_id".into(), Value::String(agent_id.clone()));
            detail.insert("lease_expires_at_ms".into(), json!(lease_expires_at_ms));
            detail.insert("remaining_ms".into(), json!(remaining_ms));
            detail.insert("idle_ms".into(), json!(idle_ms));
            RestError::new(StatusCode::CONFLICT, "active_lease", message).with_detail(detail)
        }
        TxHandoffError::Forbidden(msg) => RestError::forbidden(msg),
        TxHandoffError::Conflict(msg) => RestError::conflict(msg),
        TxHandoffError::Internal(msg) => RestError::internal(msg),
    }
}

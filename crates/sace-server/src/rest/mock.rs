//! Shared [`RestBackend`] test double used across `rest`, `rest::deps`, and `rest::git` unit tests.

use super::{
    AddAdaptersOutcome, AddAdaptersRequest, BeginTxRequest, GitPullParams, GitStatus,
    ImportSummary, ImportTracker, Readiness, RegisterRepoRequest, RepoSummary, RestBackend,
    RestError, import_unsupported,
};
use crate::auth::{AgentClaims, Role};
use crate::tx_store::DurableTxMeta;
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

pub(crate) type CallToolHook = Arc<
    dyn Fn(&MockRestBackend, &str, &AgentClaims, &str, &Value) -> Result<Value, RestError>
        + Send
        + Sync,
>;

pub(crate) type AddAdaptersHook = Arc<
    dyn Fn(
            &MockRestBackend,
            &str,
            &AgentClaims,
            AddAdaptersRequest,
        ) -> Result<AddAdaptersOutcome, RestError>
        + Send
        + Sync,
>;

pub(crate) type ImportRepoHook = Arc<
    dyn Fn(&MockRestBackend, &RegisterRepoRequest, &str) -> Result<ImportSummary, RestError>
        + Send
        + Sync,
>;

pub(crate) type GitStatusHook =
    Arc<dyn Fn(&str, &str, &str) -> Result<GitStatus, RestError> + Send + Sync>;

pub(crate) type GitPullHook =
    Arc<dyn Fn(&str, &AgentClaims, &GitPullParams) -> Result<Value, RestError> + Send + Sync>;

pub(crate) type GitPrHook = Arc<
    dyn Fn(&str, &sace_git::pr::ExportPrRequest) -> Result<sace_git::pr::ExportPrReport, RestError>
        + Send
        + Sync,
>;

#[derive(Default)]
pub(crate) struct MockRestState {
    pub(crate) tokens: BTreeMap<String, AgentClaims>,
    pub(crate) repos: Vec<RepoSummary>,
    pub(crate) txs: BTreeMap<String, DurableTxMeta>,
    pub(crate) expired: BTreeSet<String>,
    pub(crate) calls: Vec<(String, String, Value)>,
    pub(crate) rate_limited: BTreeSet<String>,
    pub(crate) unhealthy: bool,
    pub(crate) now_ms: u64,
    pub(crate) next_tx: u64,
    pub(crate) import_tracker: Option<Arc<ImportTracker>>,
    pub(crate) on_call_tool: Option<CallToolHook>,
    pub(crate) on_add_adapters: Option<AddAdaptersHook>,
    pub(crate) on_import_repo: Option<ImportRepoHook>,
    pub(crate) on_git_status: Option<GitStatusHook>,
    pub(crate) on_git_pull: Option<GitPullHook>,
    pub(crate) on_git_pr: Option<GitPrHook>,
}

/// Configurable [`RestBackend`] test double shared by REST route unit test suites.
#[derive(Clone, Default)]
pub(crate) struct MockRestBackend(Arc<Mutex<MockRestState>>);

impl MockRestBackend {
    pub(crate) fn with<R>(&self, f: impl FnOnce(&mut MockRestState) -> R) -> R {
        f(&mut self.0.lock().unwrap())
    }

    pub(crate) fn last_call(&self) -> (String, String, Value) {
        self.with(|s| s.calls.last().cloned().unwrap())
    }

    pub(crate) fn registered(&self, repo_id: &str) -> bool {
        self.with(|s| s.repos.iter().any(|r| r.repo_id == repo_id))
    }

    pub(crate) fn claims(agent_id: &str, role: Role, repos: &[&str]) -> AgentClaims {
        AgentClaims {
            agent_id: agent_id.to_string(),
            role,
            repos: repos.iter().map(ToString::to_string).collect(),
            allow_paths: Vec::new(),
            deny_paths: Vec::new(),
            allow_protected: false,
        }
    }
}

impl RestBackend for MockRestBackend {
    fn authenticate(&self, bearer_token: &str) -> Option<AgentClaims> {
        self.with(|s| s.tokens.get(bearer_token).cloned())
    }

    fn admit(&self, claims: &AgentClaims) -> Result<(), RestError> {
        if self.with(|s| s.rate_limited.contains(&claims.agent_id)) {
            Err(RestError::rate_limited("slow down"))
        } else {
            Ok(())
        }
    }

    fn readiness(&self) -> Result<Readiness, RestError> {
        self.with(|s| {
            if s.unhealthy {
                Err(RestError::unavailable("registry unhealthy"))
            } else {
                Ok(Readiness {
                    repo_count: s.repos.len(),
                    token_count: s.tokens.len(),
                })
            }
        })
    }

    fn list_repos(&self) -> Vec<RepoSummary> {
        self.with(|s| s.repos.clone())
    }

    fn register_repo(&self, request: &RegisterRepoRequest) -> Result<RepoSummary, RestError> {
        self.with(|s| {
            if s.repos.iter().any(|r| r.repo_id == request.repo_id) {
                return Err(RestError::conflict("repo already registered"));
            }
            let repo = RepoSummary {
                auto_sync: None,
                import_manifest: None,
                repo_id: request.repo_id.clone(),
                db_path: request.db_path.as_ref().map_or_else(
                    || format!("{}.sace.db", request.repo_id),
                    |p| p.display().to_string(),
                ),
                repo_root: request.repo_root.as_ref().map(|p| p.display().to_string()),
            };
            s.repos.push(repo.clone());
            Ok(repo)
        })
    }

    fn import_tracker(&self) -> Option<Arc<ImportTracker>> {
        self.with(|s| s.import_tracker.clone())
    }

    fn import_repo(
        &self,
        request: &RegisterRepoRequest,
        agent_id: &str,
    ) -> Result<ImportSummary, RestError> {
        let hook = self.with(|s| s.on_import_repo.clone());
        match hook {
            Some(f) => f(self, request, agent_id),
            None => Err(import_unsupported()),
        }
    }

    fn call_tool(
        &self,
        repo_id: &str,
        claims: &AgentClaims,
        tool: &str,
        params: &Value,
    ) -> Result<Value, RestError> {
        let hook = self.with(|s| s.on_call_tool.clone());
        if let Some(f) = hook {
            return f(self, repo_id, claims, tool, params);
        }
        self.with(|s| {
            if !s.repos.iter().any(|r| r.repo_id == repo_id) {
                return Err(RestError::not_found(format!("unknown repo `{repo_id}`")));
            }
            s.calls
                .push((repo_id.to_string(), tool.to_string(), params.clone()));
            if params.get("symbol_id").and_then(Value::as_str) == Some("sym_missing") {
                return Err(RestError::from_tool_error("symbol not found: sym_missing"));
            }
            Ok(json!({ "tool": tool, "echo": params }))
        })
    }

    fn begin_tx(
        &self,
        _repo_id: &str,
        claims: &AgentClaims,
        request: &BeginTxRequest,
    ) -> Result<DurableTxMeta, RestError> {
        self.with(|s| {
            s.next_tx += 1;
            let tx = DurableTxMeta {
                tx_id: format!("tx-{}", s.next_tx),
                agent_id: claims.agent_id.clone(),
                base_snapshot_id: "snap0".to_string(),
                tx_version: 0,
                lease_expires_at_ms: s.now_ms + request.lease_ms.unwrap_or(1000),
            };
            s.txs.insert(tx.tx_id.clone(), tx.clone());
            Ok(tx)
        })
    }

    fn get_tx(&self, _repo_id: &str, tx_id: &str) -> Result<DurableTxMeta, RestError> {
        self.with(|s| {
            if s.expired.contains(tx_id) {
                return Err(RestError::lease_expired(format!(
                    "lease of {tx_id} expired"
                )));
            }
            s.txs
                .get(tx_id)
                .cloned()
                .ok_or_else(|| RestError::not_found(format!("transaction not found: {tx_id}")))
        })
    }

    fn heartbeat_tx(&self, repo_id: &str, tx_id: &str) -> Result<DurableTxMeta, RestError> {
        self.get_tx(repo_id, tx_id)?;
        self.with(|s| {
            let now = s.now_ms;
            let tx = s.txs.get_mut(tx_id).unwrap();
            tx.tx_version += 1;
            tx.lease_expires_at_ms = now + 5000;
            Ok(tx.clone())
        })
    }

    fn abort_tx(
        &self,
        repo_id: &str,
        claims: &AgentClaims,
        tx_id: &str,
    ) -> Result<DurableTxMeta, RestError> {
        let tx = self.get_tx(repo_id, tx_id)?;
        super::handlers::ensure_tx_owner(claims, &tx)?;
        self.with(|s| Ok(s.txs.remove(tx_id).unwrap()))
    }

    fn git_status(
        &self,
        repo_id: &str,
        target_ref: &str,
        tracking_ref: &str,
    ) -> Result<GitStatus, RestError> {
        let hook = self.with(|s| s.on_git_status.clone());
        match hook {
            Some(f) => f(repo_id, target_ref, tracking_ref),
            None => Err(RestError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "git status is not supported by this backend",
            )),
        }
    }

    fn git_pull(
        &self,
        repo_id: &str,
        claims: &AgentClaims,
        params: &GitPullParams,
    ) -> Result<Value, RestError> {
        let hook = self.with(|s| s.on_git_pull.clone());
        match hook {
            Some(f) => f(repo_id, claims, params),
            None => Err(RestError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "git pull is not supported by this backend",
            )),
        }
    }

    fn git_pr(
        &self,
        repo_id: &str,
        request: &sace_git::pr::ExportPrRequest,
    ) -> Result<sace_git::pr::ExportPrReport, RestError> {
        let hook = self.with(|s| s.on_git_pr.clone());
        match hook {
            Some(f) => f(repo_id, request),
            None => Err(RestError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "git pr export is not supported by this backend",
            )),
        }
    }

    fn add_adapters(
        &self,
        repo_id: &str,
        claims: &AgentClaims,
        request: AddAdaptersRequest,
    ) -> Result<AddAdaptersOutcome, RestError> {
        let hook = self.with(|s| s.on_add_adapters.clone());
        match hook {
            Some(f) => f(self, repo_id, claims, request),
            None => Err(RestError::new(
                StatusCode::NOT_IMPLEMENTED,
                "not_implemented",
                "runtime adapter promotion is not supported by this backend",
            )),
        }
    }
}

impl super::types::TxAdminBackend for MockRestBackend {
    fn list_txs(&self, _repo_id: &str) -> Result<Vec<crate::repo_backend::TxSummary>, RestError> {
        self.with(|s| {
            let now = s.now_ms;
            Ok(s.txs
                .values()
                .map(|tx| crate::repo_backend::TxSummary {
                    tx_id: tx.tx_id.clone(),
                    engine_tx_id: None,
                    agent_id: tx.agent_id.clone(),
                    session_id: None,
                    ref_name: Some("main".to_owned()),
                    base_commit: None,
                    base_snapshot_id: tx.base_snapshot_id.clone(),
                    state: "open".to_owned(),
                    tx_version: tx.tx_version,
                    lease_ms: Some(1_000),
                    lease_expires_at_ms: tx.lease_expires_at_ms,
                    lease_remaining_ms: tx.lease_expires_at_ms.saturating_sub(now),
                    lease_expired: s.expired.contains(&tx.tx_id) || tx.lease_expires_at_ms <= now,
                    idle_ms: 0,
                    created_at_ms: 0,
                    updated_at_ms: 0,
                    staged_symbols_count: 0,
                    staged_containers_count: 0,
                })
                .collect())
        })
    }

    fn adopt_tx(
        &self,
        repo_id: &str,
        claims: &AgentClaims,
        tx_id: &str,
        scoped_session_id: &str,
        force: bool,
    ) -> Result<crate::repo_backend::AdoptedTxResult, RestError> {
        let current = self.get_tx(repo_id, tx_id)?;
        self.with(|s| {
            let now = s.now_ms;
            let remaining = current.lease_expires_at_ms.saturating_sub(now);
            if current.agent_id != claims.agent_id && !force && remaining > 500 {
                return Err(RestError::new(
                    StatusCode::CONFLICT,
                    "active_lease",
                    format!("transaction `{tx_id}` still has an active lease"),
                ));
            }
            let tx = s
                .txs
                .get_mut(tx_id)
                .ok_or_else(|| RestError::not_found(format!("transaction not found: {tx_id}")))?;
            let previous_agent_id = tx.agent_id.clone();
            tx.agent_id = claims.agent_id.clone();
            tx.lease_expires_at_ms = now + 5_000;
            let meta = tx.clone();
            Ok(crate::repo_backend::AdoptedTxResult {
                previous_owner: crate::repo_backend::TxPreviousOwner {
                    agent_id: previous_agent_id,
                    session_id: None,
                },
                tx: crate::repo_backend::TxInspect {
                    meta,
                    engine_tx_id: None,
                    session_id: Some(scoped_session_id.to_owned()),
                    ref_name: Some("main".to_owned()),
                    base_commit: None,
                    state: "open".to_owned(),
                    lease_ms: Some(5_000),
                    lease_remaining_ms: 5_000,
                    idle_ms: 0,
                    created_at_ms: Some(0),
                    updated_at_ms: Some(now),
                    staged_symbols: Vec::new(),
                    staged_containers: Vec::new(),
                },
            })
        })
    }

    fn export_tx(
        &self,
        repo_id: &str,
        _claims: &AgentClaims,
        tx_id: &str,
    ) -> Result<Value, RestError> {
        let tx = self.get_tx(repo_id, tx_id)?;
        Ok(json!({
            "durable_tx_id": tx.tx_id,
            "agent_id": tx.agent_id,
            "base_snapshot_id": tx.base_snapshot_id,
            "unified_diff": "",
            "files": [],
        }))
    }
}

//! `SgpBackend`, `IdempotencyLog`, `DeltaBackend`, and lease-reaper bridges for [`RepoHandle`] and [`AppState`].

use super::{INTERNAL_SESSION, LeaseLink, ReaperTick, authenticated_tool_reply, tool_ok};
use crate::AppState;
use crate::auth::AgentClaims;
use crate::delta::{self, DeltaBackend, DeltaBundle, DeltaError};
use crate::registry::{RegistryError, RepoHandle};
use crate::sgp_http::{IdempotencyClaim, IdempotencyLog, SgpBackend, TxBinding, TxBindingState};
use crate::tx_store::TxStoreError;
use sace_store_sqlite::durable_tx::McpTxState;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::Arc;

impl RepoHandle {
    /// The durable lease of open MCP tx `tx_id`, if any.
    pub fn mcp_lease(&self, tx_id: u64) -> Option<LeaseLink> {
        self.mcp().lease_of(tx_id)
    }

    /// One lease-reaper pass over this repo: reap expired durable leases (releasing their pins,
    /// pruning stale idempotency records) AND abort + unpin the in-memory MCP engine tx of every
    /// lease whose row is gone — reaped now, by an earlier pass / `spawn_reaper_task`, or deleted
    /// over REST. Txs mid-commit are left to their commit and retried next tick.
    pub fn reaper_tick(&self) -> Result<ReaperTick, TxStoreError> {
        // Links first: a link is only ever inserted AFTER its row exists, so every link in this
        // snapshot whose row is missing from the listing below really lost its lease.
        let links = self.mcp().leases_snapshot();
        let reaped = self.tx_store().maintenance_pass_ids()?;
        let live: BTreeSet<String> = self
            .tx_store()
            .list_active(None)?
            .into_iter()
            .map(|meta| meta.tx_id)
            .collect();
        let mut tick = ReaperTick {
            leases_reaped: reaped.len(),
            mcp_txs_aborted: 0,
            live_leases: live.len(),
        };
        for (tx_id, link) in links {
            if live.contains(&link.durable_tx_id) {
                continue;
            }
            let abort = json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "tools/call",
                "params": { "name": "abort", "arguments": { "tx_id": tx_id } },
            });
            // Busy = mid-commit: left to that commit, retried next tick. A detached staging
            // call in flight does not hold it back: that call then lands nothing.
            if let Ok(counted) = self.mcp().handle_abort_jsonrpc(
                self.adapter().as_ref(),
                INTERNAL_SESSION,
                &abort,
                tx_id,
            ) {
                let reply = self.apply_counts(counted);
                self.mcp().unlink_lease(tx_id);
                self.close_binding(tx_id, McpTxState::Expired);
                if reply.as_ref().is_some_and(tool_ok) {
                    tick.mcp_txs_aborted += 1;
                }
            }
        }
        Ok(tick)
    }
}

impl SgpBackend for RepoHandle {
    fn handle_jsonrpc(&self, session_key: &str, msg: &Value) -> Option<Value> {
        Self::dispatch_jsonrpc(self, session_key, msg, None, None)
    }

    fn handle_authenticated_jsonrpc(
        &self,
        session_key: &str,
        msg: &Value,
        claims: &AgentClaims,
    ) -> Option<Value> {
        Self::dispatch_jsonrpc(self, session_key, msg, Some(claims), None)
            .map(authenticated_tool_reply)
    }

    fn tx_binding(&self, tx_id: u64) -> Option<TxBinding> {
        let row = Self::mcp_tx_binding(self, tx_id)?;
        let state = match row.state {
            McpTxState::Open | McpTxState::Committing => TxBindingState::Open,
            McpTxState::Committed | McpTxState::Aborted => TxBindingState::Closed,
            McpTxState::Expired => TxBindingState::Expired,
        };
        Some(TxBinding {
            agent_id: row.agent_id,
            session_id: row.session_id,
            ref_name: row.ref_name,
            state,
        })
    }

    fn session_txs(&self, session_id: &str) -> Vec<u64> {
        Self::mcp_session_txs(self, session_id)
    }

    fn idempotency_log(&self) -> Option<&dyn IdempotencyLog> {
        Some(self)
    }

    fn handle_hosted_jsonrpc(
        self: Arc<Self>,
        session_key: &str,
        msg: &Value,
        claims: &AgentClaims,
    ) -> Option<Value> {
        Self::dispatch_jsonrpc(&self, session_key, msg, Some(claims), Some(&self))
            .map(authenticated_tool_reply)
    }
}

/// MCP `Idempotency-Key`s in the repo DB's `idempotency_keys` (Model 20 `idemLog`): a reply
/// recorded before a crash replays after it, and a reservation left pending by a crash keeps
/// answering "in flight" (never re-executed) until the retention prune.
impl IdempotencyLog for RepoHandle {
    fn claim(&self, agent_id: &str, key: &str, fingerprint: &str) -> IdempotencyClaim {
        let now = self.tx_store().now_ms();
        // A briefly busy WAL must not refuse the call outright (503, #296): the reservation
        // gets the same bounded `SQLITE_BUSY` retry as `finish` / `abandon`. The MCP transport
        // claims on a blocking thread, so the backoff never stalls a Tokio worker.
        match retry_busy(|| {
            self.tx_store()
                .store()
                .reserve_idempotency(agent_id, key, fingerprint, now)
        }) {
            Ok(None) => IdempotencyClaim::Fresh,
            Ok(Some(record)) if record.request_hash != fingerprint => IdempotencyClaim::Mismatch,
            Ok(Some(record)) if record.is_pending() => IdempotencyClaim::InFlight,
            Ok(Some(record)) => match serde_json::from_str(&record.response_json) {
                Ok(reply) => IdempotencyClaim::Replay(reply),
                Err(e) => IdempotencyClaim::Unavailable(format!("stored reply unreadable: {e}")),
            },
            Err(e) => IdempotencyClaim::Unavailable(e.to_string()),
        }
    }

    fn finish(&self, agent_id: &str, key: &str, fingerprint: &str, reply: &Value) {
        let reply = reply.to_string();
        if let Err(e) = retry_busy(|| {
            self.tx_store()
                .store_idempotency(agent_id, key, fingerprint, 200, &reply)
        }) {
            // The reservation stays pending: retries answer "in flight", never re-execute.
            eprintln!(
                "sace-server: repo `{}`: recording an idempotent reply failed: {e}",
                self.repo_id()
            );
        }
    }

    fn abandon(&self, agent_id: &str, key: &str, fingerprint: &str) {
        if let Err(e) = retry_busy(|| {
            self.tx_store()
                .store()
                .release_idempotency(agent_id, key, fingerprint)
        }) {
            // A leaked reservation answers "in flight" until the prune.
            eprintln!(
                "sace-server: repo `{}`: releasing an idempotency reservation failed: {e}",
                self.repo_id()
            );
        }
    }
}

/// Attempts of an idempotency-log settlement that keeps hitting `SQLITE_BUSY` (#284).
pub(super) const IDEMPOTENCY_SETTLE_ATTEMPTS: u32 = 6;

/// Run `op`, retrying a transient `SQLITE_BUSY` with a short bounded backoff (10..160 ms, about
/// 0.3 s in all; #284): a briefly busy WAL must not leave a key `InFlight` (a 409 for every
/// retry) until the retention prune. Any other error, or the last attempt's, is returned.
pub(super) fn retry_busy<T, E: std::fmt::Display>(
    mut op: impl FnMut() -> Result<T, E>,
) -> Result<T, E> {
    let mut attempt = 1;
    loop {
        match op() {
            Err(e)
                if attempt < IDEMPOTENCY_SETTLE_ATTEMPTS
                    && crate::compiler_pool::is_sqlite_busy(&e) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(5 << attempt));
                attempt += 1;
            }
            outcome => return outcome,
        }
    }
}

/// Open `repo_id`'s handle, mapping registry failures onto delta HTTP errors.
fn open_handle(state: &AppState, repo_id: &str) -> Result<Arc<RepoHandle>, DeltaError> {
    state.registry.open_or_get(repo_id).map_err(|e| match e {
        RegistryError::NotFound(_) | RegistryError::InvalidRepoId(_) => {
            DeltaError::RepoNotFound(repo_id.to_string())
        }
        other => DeltaError::Internal(other.to_string()),
    })
}

impl DeltaBackend for AppState {
    fn snapshot_delta(
        &self,
        _claims: &AgentClaims,
        repo_id: &str,
        base_snapshot_id: &str,
        target_snapshot_id: &str,
    ) -> Result<DeltaBundle, DeltaError> {
        let handle = open_handle(self, repo_id)?;
        delta::compute_snapshot_delta(
            handle.store().as_ref(),
            handle.adapter().as_ref(),
            base_snapshot_id,
            target_snapshot_id,
        )
    }

    fn tx_delta(
        &self,
        claims: &AgentClaims,
        repo_id: &str,
        tx_id: &str,
    ) -> Result<DeltaBundle, DeltaError> {
        let id: u64 = tx_id
            .parse()
            .map_err(|_| DeltaError::TxNotFound(tx_id.to_string()))?;
        let handle = open_handle(self, repo_id)?;
        handle
            .mcp()
            .tx_delta(handle.adapter().as_ref(), &claims.agent_id, id)
    }
}

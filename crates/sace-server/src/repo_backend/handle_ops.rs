//! Private [`RepoHandle`] MCP dispatch, transaction lifecycle, two-phase commit, and test-run
//! operations.

use super::{
    Counted, LeaseLink, ToolCall, TxBusy, commit_failure, is_conflict, lease_expired_error,
    no_warnings, overloaded_error, phase2_path_name, presence, queued_tests, tool_ok, tool_reply,
    tx_busy_error, with_result_fields,
};
use crate::compiler_pool::{
    CommitOutcome, CommitPreconditions, CompilerPoolError, PreconditionFailed,
};
use crate::registry::RepoHandle;
use crate::sgp_http::{rpc_code, rpc_error, tool_response};
use crate::tx_store::{MAX_LEASE_MS, TxStoreError};
use sace_engine::{CommitError, CommitMeta, TxHandle};
use sace_store_sqlite::durable_tx::McpTxState;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;

impl RepoHandle {
    /// Run `counted` and move this handle's in-flight tx count by the engine's open-tx delta:
    /// open MCP txs pin the handle against LRU eviction until they commit or abort.
    pub(super) fn apply_counts(&self, (reply, before, after): Counted) -> Option<Value> {
        for _ in before..after {
            self.tx_opened();
        }
        for _ in after..before {
            self.tx_closed();
        }
        reply
    }

    pub(super) fn raw_jsonrpc(&self, session_key: &str, msg: &Value) -> Option<Value> {
        let counted = self
            .mcp()
            .dispatch_runtime_rpc(self.adapter().as_ref(), session_key, msg);
        self.apply_counts(counted)
    }

    /// Close engine tx `tx_id` (drop it, release its GC pin) through the counted path.
    pub(super) fn engine_abort(&self, session_key: &str, tx_id: u64) -> Option<Value> {
        let abort = json!({
            "jsonrpc": "2.0",
            "id": 0,
            "method": "tools/call",
            "params": { "name": "abort", "arguments": { "tx_id": tx_id } },
        });
        self.raw_jsonrpc(session_key, &abort)
    }

    /// Check `tx_id`'s durable lease and renew it on activity (`Err` = the JSON-RPC refusal).
    /// Unlinked txs pass. While more than half of the lease remains (by the injected clock and
    /// the last known deadline) nothing is written; past half-life one atomic `SQLite` heartbeat
    /// both re-checks liveness and extends it. That bounds lease writes to ~2 per lease period
    /// per tx instead of one per tool call (1,000+ agents share each repo's WAL writer).
    /// A row deleted out of band (REST `DELETE`) is noticed at the next renewal, and the
    /// reaper tears its engine tx down within one tick.
    pub(super) fn lease_check(&self, id: &Value, tx_id: u64) -> Result<(), Value> {
        let Some((link, deadline)) = self.mcp().lease_entry(tx_id) else {
            return Ok(());
        };
        let now = self.mcp().clock.now_ms();
        if deadline > now && deadline - now > link.lease_ms / 2 {
            return Ok(());
        }
        match self
            .tx_store()
            .heartbeat(&link.durable_tx_id, &link.agent_id, link.lease_ms)
        {
            Ok(meta) => {
                self.mcp().renewed_lease(tx_id, meta.lease_expires_at_ms);
                Ok(())
            }
            Err(TxStoreError::LeaseExpired {
                lease_expires_at_ms,
                ..
            }) => {
                // Durable tombstone: the tx answers 410 even after a restart.
                self.close_binding(tx_id, McpTxState::Expired);
                Err(lease_expired_error(
                    id.clone(),
                    tx_id,
                    &link,
                    Some(lease_expires_at_ms),
                ))
            }
            // Reaped, or aborted over REST: the tx is gone even if the reaper has not yet
            // torn down the engine side.
            Err(TxStoreError::NotFound(_)) => {
                self.close_binding(tx_id, McpTxState::Expired);
                Err(lease_expired_error(id.clone(), tx_id, &link, None))
            }
            Err(e) => Err(rpc_error(
                id.clone(),
                rpc_code::INTERNAL_ERROR,
                format!("lease check for tx {tx_id} failed: {e}"),
            )),
        }
    }

    /// `begin_tx`: open the engine tx, then its durable lease (fail closed: no lease, no tx).
    pub(super) fn sgp_begin_tx(
        &self,
        session_key: &str,
        msg: &Value,
        call: &ToolCall<'_>,
    ) -> Option<Value> {
        let lease_ms = match call.args.get("lease_ms") {
            None | Some(Value::Null) => self.mcp().default_lease_ms,
            Some(v) => match v.as_u64() {
                Some(ms) if (1..=MAX_LEASE_MS).contains(&ms) => ms,
                _ => {
                    return Some(rpc_error(
                        call.id.clone(),
                        rpc_code::INVALID_PARAMS,
                        format!("`lease_ms` must be an integer in 1..={MAX_LEASE_MS}"),
                    ));
                }
            },
        };
        // Model 20 `invNoTxIdReuse`: the id comes from the repo's crash-durable SQLite sequence
        // (never reset by a restart) and the engine opens exactly that id.
        let reserved = match self.tx_store().store().allocate_mcp_tx_id() {
            Ok(id) => id,
            Err(e) => {
                return Some(rpc_error(
                    call.id.clone(),
                    rpc_code::INTERNAL_ERROR,
                    format!("could not allocate a durable tx id: {e}"),
                ));
            }
        };
        let counted = self.mcp().begin_with_id(
            self.adapter().as_ref(),
            session_key,
            msg,
            reserved,
            call.policy_scope(),
        );
        let reply = self.apply_counts(counted)?;
        let Some(tx_id) = tool_response(&reply)
            .filter(|r| r.get("ok").and_then(Value::as_bool) == Some(true))
            .and_then(|r| r.get("result")?.get("tx_id")?.as_u64())
        else {
            return Some(reply);
        };
        if tx_id != reserved {
            let _closed = self.engine_abort(session_key, tx_id);
            return Some(rpc_error(
                call.id.clone(),
                rpc_code::INTERNAL_ERROR,
                format!("engine opened tx {tx_id} instead of durable id {reserved}"),
            ));
        }
        let Some(tx) = self.mcp().tx_snapshot(tx_id) else {
            return Some(reply);
        };
        let tx_store = self.tx_store();
        let meta = match tx_store.begin_tx(&tx.agent_id, &tx.base_snapshot_id, lease_ms) {
            Ok(meta) => meta,
            Err(e) => {
                let _closed = self.engine_abort(session_key, tx_id);
                return Some(rpc_error(
                    call.id.clone(),
                    rpc_code::INTERNAL_ERROR,
                    format!("could not open a durable lease for tx {tx_id}: {e}"),
                ));
            }
        };
        // Durable tx metadata for operators / crash forensics (best effort: the lease itself
        // is already durable and pinned).
        let _saved = tx_store.save_staged(
            &meta.tx_id,
            meta.tx_version,
            &json!({
                "kind": "mcp",
                "repo_id": self.repo_id(),
                "engine_tx_id": tx_id,
                "base_commit": tx.base_commit,
                "target_ref": tx.target_ref,
                "display_sub_agent": call.args.get("display_sub_agent").and_then(Value::as_str),
            }),
        );
        // Bind the id to (agent, session) with its staged state BEFORE acknowledging it.
        if let Err(e) = self.bind_mcp_tx(&tx, session_key, &meta.tx_id, lease_ms) {
            let _closed = self.engine_abort(session_key, tx_id);
            let _released = tx_store.abort_tx(&meta.tx_id, &tx.agent_id);
            return Some(rpc_error(
                call.id.clone(),
                rpc_code::INTERNAL_ERROR,
                format!("could not persist tx {tx_id}: {e}"),
            ));
        }
        self.mcp().link_lease(
            tx_id,
            LeaseLink {
                durable_tx_id: meta.tx_id.clone(),
                agent_id: tx.agent_id.clone(),
                lease_ms,
            },
            meta.lease_expires_at_ms,
        );
        let mut extra = Map::new();
        extra.insert(
            "lease".into(),
            json!({
                "durable_tx_id": meta.tx_id,
                "lease_ms": lease_ms,
                "lease_expires_at_ms": meta.lease_expires_at_ms,
            }),
        );
        let presence = presence::tx_presence(
            &tx,
            session_key,
            call.args.get("intent").and_then(Value::as_str),
            BTreeSet::new(),
        );
        let siblings = {
            let mut inner = self.mcp().lock();
            if inner.server.commit_engine().active_tx(tx_id).is_some() {
                inner.presence.insert(tx_id, presence);
            }
            presence::active_sibling_summaries(&inner, tx_id)
        };
        if !siblings.is_empty() {
            extra.insert("active_siblings".into(), json!(siblings));
        }
        Some(with_result_fields(reply, extra))
    }

    /// `abort`: close the engine tx, then delete its durable lease row (and pin).
    pub(super) fn sgp_abort(
        &self,
        session_key: &str,
        msg: &Value,
        call: &ToolCall<'_>,
        tx_id: u64,
    ) -> Option<Value> {
        let reply =
            match self
                .mcp()
                .handle_abort_jsonrpc(self.adapter().as_ref(), session_key, msg, tx_id)
            {
                Ok(counted) => self.apply_counts(counted),
                Err(TxBusy) => return Some(tx_busy_error(call.id.clone(), tx_id)),
            };
        if let Some(link) = self.mcp().unlink_lease(tx_id) {
            match self
                .tx_store()
                .abort_tx(&link.durable_tx_id, &link.agent_id)
            {
                Ok(_) | Err(TxStoreError::NotFound(_)) => {}
                Err(e) => eprintln!(
                    "sace-server: repo `{}`: releasing lease {} of aborted tx {tx_id} failed \
                     (the reaper will retry): {e}",
                    self.repo_id(),
                    link.durable_tx_id
                ),
            }
        }
        if reply.as_ref().is_some_and(tool_ok) {
            self.close_binding(tx_id, McpTxState::Aborted);
        }
        reply
    }

    /// `commit`: lease check, then the two-phase commit (legacy in-lock commit outside a Tokio
    /// runtime). On success both the engine tx and the durable lease are closed and unpinned.
    pub(super) fn sgp_commit(
        &self,
        session_key: &str,
        msg: &Value,
        call: &ToolCall<'_>,
        tx_id: u64,
    ) -> Option<Value> {
        let (guard, tx) = match self.mcp().begin_commit(tx_id) {
            Ok(started) => started,
            Err(TxBusy) => return Some(tx_busy_error(call.id.clone(), tx_id)),
        };
        if let Err(refusal) = self.lease_check(&call.id, tx_id) {
            return Some(refusal);
        }
        let queued_test = match tx
            .as_ref()
            .map(|tx| {
                self.test_queue().commit_gate(
                    tx_id,
                    &sace_model::content_hash(tx),
                    &tx.base_snapshot_id,
                )
            })
            .transpose()
        {
            Ok(pass) => pass.flatten(),
            Err(refusal) => {
                return Some(tool_reply(call.id.clone(), false, no_warnings(), refusal));
            }
        };
        // Durable commit intent: a crash from here on leaves the tx `Committing`, which recovery
        // never re-opens (the commit may have landed): at most one commit per tx.
        let marked = match self
            .tx_store()
            .store()
            .mark_mcp_tx_committing(tx_id, self.durable_now_ms())
        {
            Ok(marked) => marked,
            Err(e) => {
                return Some(rpc_error(
                    call.id.clone(),
                    rpc_code::INTERNAL_ERROR,
                    format!("could not record the commit intent of tx {tx_id}: {e}"),
                ));
            }
        };
        let mcp = self.mcp();
        let runtime = tokio::runtime::Handle::try_current().ok().filter(|_| {
            queued_test.is_some()
                || (mcp.two_phase_max_symbols > 0 && !mcp.large_repo.load(Ordering::Relaxed))
        });
        let pooled = match (runtime, &tx) {
            (Some(runtime), Some(tx)) => {
                self.two_phase_commit(&runtime, session_key, call, tx, queued_test.as_ref())
            }
            _ => None,
        };
        let reply = if let Some(reply) = pooled {
            Some(reply)
        } else if let Some(queued_tests::GatePass { job_id, .. }) = queued_test {
            Some(tool_reply(
                call.id.clone(),
                false,
                no_warnings(),
                json!({
                    "code":"test_gate_failed", "job_id":job_id, "tx_id":tx_id, "tx_alive":true,
                    "error":"This server cannot atomically guard the tested snapshot for this commit."
                }),
            ))
        } else {
            // Not an open tx (the engine reports it), a repo above `two_phase_max_symbols`, or
            // no runtime to drive the pool: the engine's own single-lock O(k) delta commit
            // (still atomic, still `tx_alive` on failure).
            let counted = {
                let mut inner = mcp.lock();
                mcp.run_locked_guarded(
                    &mut inner,
                    self.admitted_guard_adapter(),
                    session_key,
                    msg,
                    call.policy_scope(),
                )
            };
            self.apply_counts(counted)
        };
        if reply.as_ref().is_some_and(tool_ok) {
            self.close_binding(tx_id, McpTxState::Committed);
        } else if marked
            && let Err(e) = self
                .tx_store()
                .store()
                .reopen_mcp_tx(tx_id, self.durable_now_ms())
        {
            eprintln!(
                "sace-server: repo `{}`: re-opening the durable binding of tx {tx_id} after a \
                 refused commit failed: {e}",
                self.repo_id()
            );
        }
        if reply.as_ref().is_some_and(tool_ok)
            && let Some(link) = self.mcp().unlink_lease(tx_id)
        {
            match self.tx_store().finish_committed_tx(&link.durable_tx_id) {
                Ok(_) | Err(TxStoreError::NotFound(_)) => {}
                Err(e) => eprintln!(
                    "sace-server: repo `{}`: releasing lease {} of committed tx {tx_id} failed \
                     (the reaper will retry): {e}",
                    self.repo_id(),
                    link.durable_tx_id
                ),
            }
        }
        drop(guard);
        reply
    }

    pub(super) fn two_phase_commit(
        &self,
        runtime: &tokio::runtime::Handle,
        session_key: &str,
        call: &ToolCall<'_>,
        tx: &TxHandle,
        queued_test: Option<&queued_tests::GatePass>,
    ) -> Option<Value> {
        let tx_id = tx.tx_id;
        let meta = CommitMeta {
            message: call
                .args
                .get("message")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            timestamp_ms: Some(self.mcp().clock.now_ms()),
        };
        let id = call.id.clone();
        let committer = self.mcp().committer();
        // The tx's own GC pins (#284): the landed commit releases the engine pin atomically, and
        // the durable lease pin (released by `finish_committed_tx` right after) never keeps a
        // pinned read index of the base alive.
        let preconditions = CommitPreconditions {
            required_tested_snapshot: queued_test.map(|pass| pass.tested_snapshot.clone()),
            tested_impact: queued_test.and_then(|pass| pass.tested_impact.clone()),
            release_pins: vec![self.mcp().tx_pin_key(tx_id)],
            exclude_pins: self
                .mcp()
                .lease_of(tx_id)
                .map(|link| link.durable_tx_id)
                .into_iter()
                .collect(),
        };
        let outcome = committer.two_phase_commit_scoped(
            runtime,
            tx,
            &meta,
            (&call.policy_scope(), &self.entry()),
            &preconditions,
        );
        Some(match outcome {
            Ok(CommitOutcome::TooLarge { .. }) => {
                self.mcp().large_repo.store(true, Ordering::Relaxed);
                return None;
            }
            Ok(CommitOutcome::Committed {
                commit,
                path,
                phase1_runs,
                adapter_advisory_warnings,
            }) => {
                // Close the engine tx (drops it, releases its GC pin) through `SgpServer`; its
                // reply carries this session's piggybacked stale-contract warnings.
                // `sibling_additions` (#184) never report this session's own new symbols.
                let store: &dyn sace_engine::ObjectStore = self.store().as_ref();
                self.mcp()
                    .cursor_slot(session_key)
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .note_own_writes(store, &commit.snapshot_id, &commit.written_symbols);
                let closed = self.engine_abort(session_key, tx_id);
                let warnings = closed
                    .as_ref()
                    .and_then(tool_response)
                    .and_then(|r| r.get("warnings").cloned())
                    .unwrap_or_else(no_warnings);
                let mut result = serde_json::to_value(&commit).unwrap_or(Value::Null);
                if let Some(obj) = result.as_object_mut() {
                    obj.insert(
                        "two_phase".into(),
                        json!({ "path": phase2_path_name(path), "phase1_runs": phase1_runs }),
                    );
                    if !adapter_advisory_warnings.is_empty() {
                        obj.insert(
                            "adapter_advisory_warnings".into(),
                            json!(adapter_advisory_warnings),
                        );
                    }
                }
                tool_reply(id, true, warnings, result)
            }
            Ok(CommitOutcome::PreconditionFailed(PreconditionFailed::TestedSnapshotMoved {
                tested_snapshot,
                head_snapshot,
                head_commit,
            })) => {
                // The branch moved and the guard could not certify a disjoint linear history.
                let mut extra = Map::new();
                extra.insert("code".into(), Value::from("test_stale"));
                if let Some(pass) = queued_test {
                    extra.insert("job_id".into(), Value::from(pass.job_id.as_str()));
                }
                extra.insert("tested_snapshot".into(), Value::from(tested_snapshot));
                extra.insert("head_snapshot".into(), Value::from(head_snapshot));
                extra.insert("head_commit".into(), Value::from(head_commit));
                extra.insert("needs_rebase".into(), Value::Bool(true));
                tool_reply(
                    id,
                    false,
                    no_warnings(),
                    commit_failure(
                        tx_id,
                        "the branch moved since the passing queued test; rebase_tx, re-run the \
                         test and retry commit",
                        true,
                        extra,
                    ),
                )
            }
            Ok(CommitOutcome::ConfigRefused(issues)) => {
                // Checked under the writer lock (#142): nothing landed, the tx stays open.
                let mut extra = Map::new();
                extra.insert("config_issues".into(), json!(issues));
                let message = sace_sgp::repo_config::commit_refusal(&issues);
                tool_reply(
                    id,
                    false,
                    no_warnings(),
                    commit_failure(tx_id, &message, false, extra),
                )
            }
            Ok(CommitOutcome::Rejected(CommitError::PolicyDenied(violation))) => tool_reply(
                id,
                false,
                no_warnings(),
                json!({
                    "error": violation.to_string(),
                    "policy_violation": violation,
                    "tx_alive": true,
                    "tx_id": tx_id,
                }),
            ),
            Ok(CommitOutcome::Rejected(e)) => {
                let mut extra = Map::new();
                if let CommitError::ValidationFailed(diags) = &e {
                    extra.insert("diagnostics".into(), json!(diags));
                }
                if let CommitError::WriteConflict(symbols) = &e
                    && let Some(hot) = self.record_hot_symbol_conflicts(
                        session_key,
                        &tx.target_ref,
                        &tx.base_snapshot_id,
                        symbols,
                    )
                {
                    extra.insert("hot_symbol".into(), hot);
                }
                let failure = commit_failure(tx_id, &e.to_string(), is_conflict(&e), extra);
                tool_reply(id, false, no_warnings(), failure)
            }
            Ok(CommitOutcome::NeedsRebase {
                head_commit,
                conflicting_symbols,
                conflicting_containers,
                reason,
            }) => {
                let mut extra = Map::new();
                if !conflicting_symbols.is_empty()
                    && let Some(hot) = self.record_hot_symbol_conflicts(
                        session_key,
                        &tx.target_ref,
                        &tx.base_snapshot_id,
                        &conflicting_symbols,
                    )
                {
                    extra.insert("hot_symbol".into(), hot);
                }
                if let Some(pass) = queued_test {
                    extra.insert("code".into(), Value::from("test_stale"));
                    extra.insert("job_id".into(), Value::from(pass.job_id.as_str()));
                }
                extra.insert("needs_rebase".into(), Value::Bool(true));
                extra.insert("head_commit".into(), Value::from(head_commit));
                extra.insert("conflicting_symbols".into(), json!(conflicting_symbols));
                extra.insert(
                    "conflicting_containers".into(),
                    json!(conflicting_containers),
                );
                let message = format!("commit conflict: {reason}; rebase_tx and retry commit");
                tool_reply(
                    id,
                    false,
                    no_warnings(),
                    commit_failure(tx_id, &message, true, extra),
                )
            }
            Err(CompilerPoolError::Overloaded { retry_after_secs }) => {
                overloaded_error(id, tx_id, retry_after_secs)
            }
            Err(e) => tool_reply(
                id,
                false,
                no_warnings(),
                commit_failure(tx_id, &e.to_string(), false, Map::new()),
            ),
        })
    }
}

mod dispatch;

pub(super) use dispatch::finish_warm_test;

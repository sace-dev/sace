//! Private [`RepoHandle`] MCP dispatch, transaction lifecycle, two-phase commit, and test-run
//! operations.

use super::{
    Counted, LeaseLink, ToolCall, TxBusy, WarmTestSlot, call_arguments, commit_failure, descriptor,
    detached_reply, is_cargo_run, is_conflict, is_pooled_read, lease_expired_error, no_warnings,
    overloaded_error, phase2_path_name, planned_run_is_cargo, pool_error_reply, pooled_reads,
    presence, queued_tests, tool_ok, tool_reply, tx_busy_error, with_result_fields,
};
use crate::auth::AgentClaims;
use crate::compiler_pool::{
    CommitOutcome, CommitPreconditions, CompilerPoolError, PreconditionFailed,
};
use crate::registry::RepoHandle;
use crate::sgp_http::{rpc_code, rpc_error, tool_response};
use crate::tx_store::{MAX_LEASE_MS, TxStoreError};
use sace_engine::{CommitError, CommitMeta, LanguageAdapter, TxHandle};
use sace_mcp::test_runner::RunTestsCall;
use sace_mcp::{McpServer, ToolResponse};
use sace_store_sqlite::durable_tx::McpTxState;
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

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
    pub(super) fn mcp_begin_tx(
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
    pub(super) fn mcp_abort(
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
    pub(super) fn mcp_commit(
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
                // Close the engine tx (drops it, releases its GC pin) through `McpServer`; its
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
                let message = sace_mcp::repo_config::commit_refusal(&issues);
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

impl RepoHandle {
    /// Resolve and plan `run_tests` under the runtime's locks, then take a warm workspace slot
    /// and execute with the server and store locks released.
    pub(super) fn mcp_run_tests(&self, session_key: &str, call: &ToolCall<'_>) -> Value {
        let Some(_target_reservation) = self.mcp().reserve_test_target() else {
            return tool_reply(
                call.id.clone(),
                false,
                no_warnings(),
                json!({ "error": "server is shutting down" }),
            );
        };
        let pending = match self.mcp().begin_run_tests(
            self.adapter().as_ref(),
            session_key,
            call.args,
            call.tx_id,
        ) {
            Ok(pending) => pending,
            Err(TxBusy) => return tx_busy_error(call.id.clone(), call.tx_id.unwrap_or_default()),
        };
        let is_cargo = planned_run_is_cargo(&pending);
        let slot = self.mcp().test_slot(self.repo_id(), is_cargo);
        if let Some(tx_id) = call.tx_id
            && let Err(refusal) = self.lease_check(&call.id, tx_id)
        {
            return refusal;
        }

        let response = finish_warm_test(self, pending, &slot);
        let warnings = serde_json::to_value(&response.warnings).unwrap_or_else(|_| no_warnings());
        tool_reply(call.id.clone(), response.ok, warnings, response.result)
    }

    /// `preview_tx`: lease check, then [`sace_mcp::tx_preview::preview_tx_report`] on a CLONE of
    /// the engine tx, run on a compiler-pool worker ([`CompilerPool::run_preview_blocking`],
    /// with the commit's queue backpressure: `OVERLOADED` / HTTP `429` beyond
    /// `max_queue_depth`) over the repo's pooled read connections, holding NO server or writer
    /// store lock: its Phase 1 may type-check for seconds, like a commit's pooled Phase 1.
    /// Outside a Tokio runtime it runs on the guard adapter instead. A tx that is not open is
    /// answered by the engine (its usual `tx not found` error).
    pub(super) fn mcp_preview_tx(
        &self,
        session_key: &str,
        msg: &Value,
        call: &ToolCall<'_>,
        tx_id: u64,
    ) -> Option<Value> {
        if let Err(refusal) = self.lease_check(&call.id, tx_id) {
            return Some(refusal);
        }
        let Some(tx) = self.mcp().tx_snapshot(tx_id) else {
            return self.locked_tx_call(session_key, msg, call, tx_id);
        };
        let store: &dyn sace_engine::ObjectStore = self.store().as_ref();
        let caller = call.policy_scope();
        let entry = self.entry();
        let repo_root = entry.repo_root.as_deref();
        let report = match tokio::runtime::Handle::try_current() {
            Ok(runtime) => match self
                .compiler_pool()
                .run_preview_blocking(&runtime, store, &tx, repo_root, &caller)
            {
                Ok(report) => report,
                Err(e) => return Some(pool_error_reply(call.id.clone(), tx_id, &e)),
            },
            Err(_) => sace_mcp::tx_preview::preview_tx_with_context(
                store,
                self.admitted_guard_adapter(),
                &tx,
                repo_root,
                &caller,
            ),
        };
        Some(tool_reply(call.id.clone(), true, no_warnings(), report))
    }

    /// A tx-scoped call on the stateful path: the whole call under the server lock and the
    /// writer connection, refused ([`TxBusy`]) while the tx commits or stages.
    pub(super) fn locked_tx_call(
        &self,
        session_key: &str,
        msg: &Value,
        call: &ToolCall<'_>,
        tx_id: u64,
    ) -> Option<Value> {
        let adapter = self.adapter().as_ref();
        let ran = if descriptor(call.tool).tx_detached_read() {
            self.mcp()
                .handle_tx_jsonrpc(adapter, session_key, msg, tx_id)
        } else {
            // A call that may stage: its result is persisted before it is acknowledged.
            self.mcp().handle_tx_jsonrpc_durable(
                adapter,
                session_key,
                msg,
                tx_id,
                call.policy_scope(),
                &|tx| self.persist_staged(tx),
            )
        };
        match ran {
            Ok(counted) => self.apply_counts(counted),
            Err(TxBusy) => Some(tx_busy_error(call.id.clone(), tx_id)),
        }
    }

    /// Run `tool` on a pooled reader holding a detached COPY of open tx `tx`, over the repo's
    /// pooled read connections (`PooledReads`: writes refused), with no runtime lock and no
    /// writer connection held. Returns the response (no warnings yet), the symbols it returned
    /// and the tx copy as the call left it. The reader gives the copy back before it is
    /// pooled again (a panicking call drops the reader instead).
    pub(super) fn run_on_tx_copy(
        &self,
        adapter: &dyn LanguageAdapter,
        tool: &str,
        args: &Value,
        tx: TxHandle,
        scope: sace_model::policy::CallerPolicyScope,
    ) -> (
        ToolResponse,
        BTreeSet<String>,
        Option<TxHandle>,
        Option<sace_mcp::sgp_session::SessionCursor>,
    ) {
        let tx_id = tx.tx_id;
        let mcp = self.mcp();
        let mut reader = mcp.checkout_reader();
        reader.set_caller_policy_scope(scope);
        reader.adopt_detached_tx(tx);
        let store: &dyn sace_engine::ObjectStore = self.store().as_ref();
        let (response, reads, observed) = reader.handle_detached_read_with_observations(
            &mut pooled_reads::PooledReads(store),
            adapter,
            tool,
            args,
        );
        let copy = reader.release_detached_tx(tx_id);
        mcp.return_reader(reader);
        (response, reads, copy, observed)
    }

    /// Attach `session_key`'s piggybacked stale-contract warnings to `response` (only this step
    /// locks the session's cursor slot) and build the `tools/call` reply.
    pub(super) fn reply_with_session_warnings(
        &self,
        session_key: &str,
        call: &ToolCall<'_>,
        args: &Value,
        mut response: ToolResponse,
        reads: &BTreeSet<String>,
        observed: Option<sace_mcp::sgp_session::SessionCursor>,
    ) -> Value {
        let store: &dyn sace_engine::ObjectStore = self.store().as_ref();
        let slot = self.mcp().cursor_slot(session_key);
        let mut cursor = slot.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(observed) = observed {
            cursor.merge_observations(&observed);
        }
        let mut warnings =
            McpServer::piggyback_warnings(store, self.adapter().as_ref(), &mut cursor, args, reads);
        warnings.in_flight_overlap = response.warnings.in_flight_overlap;
        response.warnings = warnings;
        drop(cursor);
        detached_reply(&call.id, &response)
    }

    /// A [`ToolDescriptor::tx_detached_read`] call with a `tx_id`: clone the tx under a microsecond server lock
    /// (refused while it commits), then read on a pooled reader holding that copy
    /// ([`Self::run_on_tx_copy`]). It never waits for `begin_tx`, `abort`, another agent's
    /// staging call or a commit's Phase 1. A tx that is not open is answered by the engine.
    pub(super) fn mcp_tx_read(
        &self,
        session_key: &str,
        msg: &Value,
        call: &ToolCall<'_>,
        tx_id: u64,
    ) -> Option<Value> {
        let tx = match self.mcp().detach_tx(tx_id, false) {
            Ok(Some((tx, _))) => tx,
            Ok(None) => return self.locked_tx_call(session_key, msg, call, tx_id),
            Err(TxBusy) => return Some(tx_busy_error(call.id.clone(), tx_id)),
        };
        let args = call_arguments(msg);
        let (response, reads, _, observed) = self.run_on_tx_copy(
            self.adapter().as_ref(),
            call.tool,
            &args,
            tx,
            call.policy_scope(),
        );
        Some(self.reply_with_session_warnings(session_key, call, &args, response, &reads, observed))
    }

    /// A [`ToolDescriptor::tx_detached_stage`] call with a `tx_id`, in three phases (issue #64):
    ///
    /// 1. microsecond server lock: refuse the tx if it commits or already stages ([`TxBusy`]),
    ///    mark it mutating and clone it;
    /// 2. NO runtime lock, NO writer connection: run the call on a pooled reader holding the
    ///    copy, with the parse / analysis on the repo's dedicated fast AST staging adapter
    ///    ([`RepoHandle::fast_adapter`], issue #100), never on a compiler-pool worker: AST staging
    ///    is never queued behind (or refused `OVERLOADED` because of) slow validations;
    /// 3. microsecond server lock: install the staged copy over the STILL OPEN tx and clear the
    ///    mark together ([`StageGuard::land`]). A tx aborted or reaped meanwhile stages nothing
    ///    and the call reports `tx not found`.
    ///
    /// Different txs therefore stage in parallel, and `begin_tx`, `abort` and reads never wait
    /// for another agent's slow adapter call; the same tx is staged by one call at a time.
    pub(super) fn mcp_tx_stage(
        &self,
        session_key: &str,
        msg: &Value,
        call: &ToolCall<'_>,
        tx_id: u64,
    ) -> Option<Value> {
        let (tx, guard) = match self.mcp().detach_tx(tx_id, true) {
            Ok(Some((tx, Some(guard)))) => (tx, guard),
            Ok(_) => return self.locked_tx_call(session_key, msg, call, tx_id),
            Err(TxBusy) => return Some(tx_busy_error(call.id.clone(), tx_id)),
        };
        let args = call_arguments(msg);
        // Parse and analysis stay on the dedicated fast adapter. Tools such as write_file
        // that also validate reserve compiler budget only at the adapter's validation boundary.
        let (mut response, reads, staged, observed) = self.run_on_tx_copy(
            self.fast_adapter().as_ref(),
            call.tool,
            &args,
            tx,
            call.policy_scope(),
        );
        // Persist BEFORE landing, while the tx is still marked mutating (no other staging call
        // or commit can interleave): an acknowledged stage is always durable.
        if response.ok
            && let Some(copy) = &staged
            && let Err(e) = self.persist_staged(copy)
        {
            drop(guard);
            let refused = ToolResponse {
                ok: false,
                warnings: sace_engine::WarningDelivery::default(),
                result: json!({
                    "error": format!(
                        "tx {tx_id}: the staged change could not be persisted, so it was not \
                         applied: {e}"
                    ),
                }),
            };
            return Some(self.reply_with_session_warnings(
                session_key,
                call,
                &args,
                refused,
                &reads,
                observed,
            ));
        }
        let containers = staged
            .as_ref()
            .filter(|_| response.ok)
            .map(|tx| presence::staged_container_paths(self.store().as_ref(), tx));
        let requested = presence::staged_symbol_arguments(call.tool, &args);
        match guard.land(staged, containers, &requested) {
            Ok(overlaps) => response.warnings.in_flight_overlap = overlaps,
            Err(gone) => {
                response = ToolResponse {
                    ok: false,
                    warnings: sace_engine::WarningDelivery::default(),
                    result: json!({ "error": gone }),
                };
            }
        }
        Some(self.reply_with_session_warnings(session_key, call, &args, response, &reads, observed))
    }
}

impl RepoHandle {
    pub(super) fn dispatch_jsonrpc(
        &self,
        session_key: &str,
        msg: &Value,
        claims: Option<&AgentClaims>,
        owned: Option<&Arc<Self>>,
    ) -> Option<Value> {
        let Some(mut call) = ToolCall::parse(msg) else {
            return self.raw_jsonrpc(session_key, msg);
        };
        call.claims = claims;
        if call.tool == "test_status" {
            return Some(queued_tests::status(self, session_key, &call));
        }
        let queue_tx = call.tx_id.filter(|_| {
            owned.is_some() && call.tool == "run_tests" && call.args["queue_on_busy"] == true
        });
        // Lane admission (issue #101, Model 27), held until this call returns: the reservation
        // is released on success, error, timeout, cancellation and an unwinding panic alike. A
        // heavy call on a tx renews its lease first, so an agent backing off on a `429` keeps
        // its tx; a refusal reserves nothing (`OVERLOADED` / HTTP `429` + `Retry-After`).
        let lane = crate::scheduler::tool_lane(call.tool, call.tx_id.is_some());
        if lane != crate::scheduler::JobLane::FastAst
            && let Some(tx_id) = call.tx_id
            && let Err(refusal) = self.lease_check(&call.id, tx_id)
        {
            return Some(refusal);
        }
        let class = crate::scheduler::run_tests_class(call.args, is_cargo_run(call.args));
        if call.tool == "commit"
            && let Some(tx_id) = call.tx_id
        {
            let queue = self.test_queue();
            let runtime = self.mcp();
            let inner = runtime.lock();
            if let Some(tx) = inner.server.commit_engine().active_tx(tx_id)
                && let Err(refusal) =
                    queue.commit_gate(tx_id, &sace_model::content_hash(tx), &tx.base_snapshot_id)
            {
                return Some(tool_reply(call.id.clone(), false, no_warnings(), refusal));
            }
        }
        if let Some(tx_id) = queue_tx {
            return Some(queued_tests::schedule(owned?, session_key, &call, tx_id));
        }
        let _permit = match self.mcp().admit_lane(lane, class) {
            Ok(permit) => permit,
            Err(refused) => {
                return Some(crate::scheduler::admission_rejected_reply(
                    call.id.clone(),
                    call.tx_id,
                    &refused,
                ));
            }
        };
        match (call.tool, call.tx_id) {
            ("begin_tx", _) => self.mcp_begin_tx(session_key, msg, &call),
            ("abort", Some(tx_id)) => self.mcp_abort(session_key, msg, &call, tx_id),
            ("commit", Some(tx_id)) => self.mcp_commit(session_key, msg, &call, tx_id),
            ("run_tests", None) if sace_mcp::runtime_trace::wants_runtime_edges(call.args) => {
                Some(self.mcp_run_tests_traced(&call))
            }
            ("run_tests", _) => Some(self.mcp_run_tests(session_key, &call)),
            _ if is_pooled_read(&call) => Some(self.mcp_pooled_read(session_key, msg, &call)),
            ("export_git", _) if call.args.get("tx_id").is_none_or(Value::is_null) => {
                Some(self.mcp_export_git(session_key, msg, &call))
            }
            ("export_pr" | "pull_from_git", None) => {
                let execute = || {
                    let entry = self.entry();
                    let bridge = self.mcp().git_bridge_strict(self.store().as_ref())?;
                    let mut host = crate::cli::git::RepoGitHost(self);
                    let agent = call.claims.map(|claims| claims.agent_id.as_str());
                    if call.tool == "pull_from_git" {
                        return sace_mcp::repo_config::run_hosted_pull(
                            &bridge,
                            &mut host,
                            self.adapter().as_ref(),
                            entry.repo_root.as_deref(),
                            call.args,
                            agent.unwrap_or("git-pull"),
                        );
                    }
                    let root = entry
                        .repo_root
                        .as_deref()
                        .ok_or("export_pr requires a configured repo root")?;
                    let params = call
                        .args
                        .as_object()
                        .cloned()
                        .ok_or("export_pr arguments must be an object")?;
                    McpServer::hosted_export_pr(
                        &mut host,
                        self.adapter().as_ref(),
                        root,
                        &bridge.export_target(),
                        params,
                        agent,
                    )
                };
                let response = match execute() {
                    Ok(result) => ToolResponse {
                        ok: true,
                        result,
                        warnings: sace_engine::WarningDelivery::default(),
                    },
                    Err(error) => ToolResponse {
                        ok: false,
                        result: json!({ "error": error }),
                        warnings: sace_engine::WarningDelivery::default(),
                    },
                };
                Some(self.reply_with_session_warnings(
                    session_key,
                    &call,
                    call.args,
                    response,
                    &BTreeSet::new(),
                    None,
                ))
            }
            ("preview_tx", Some(tx_id)) => self.mcp_preview_tx(session_key, msg, &call, tx_id),
            (tool, Some(tx_id)) => {
                if let Err(refusal) = self.lease_check(&call.id, tx_id) {
                    return Some(refusal);
                }
                if descriptor(tool).tx_detached_read() {
                    self.mcp_tx_read(session_key, msg, &call, tx_id)
                } else if descriptor(tool).tx_detached_stage() {
                    self.mcp_tx_stage(session_key, msg, &call, tx_id)
                } else {
                    self.locked_tx_call(session_key, msg, &call, tx_id)
                }
            }
            _ => {
                let mcp = self.mcp();
                let counted = mcp.run_locked_guarded(
                    &mut mcp.lock(),
                    self.adapter().as_ref(),
                    session_key,
                    msg,
                    call.policy_scope(),
                );
                self.apply_counts(counted)
            }
        }
    }

    pub(super) fn mcp_pooled_read(
        &self,
        session_key: &str,
        msg: &Value,
        call: &ToolCall<'_>,
    ) -> Value {
        self.mcp_pooled_read_then(session_key, msg, call, |_, _| {})
    }

    pub(super) fn mcp_pooled_read_then(
        &self,
        session_key: &str,
        msg: &Value,
        call: &ToolCall<'_>,
        after: impl FnOnce(&mut McpServer, &mut ToolResponse),
    ) -> Value {
        let args = call_arguments(msg);
        let store: &dyn sace_engine::ObjectStore = self.store().as_ref();
        let mcp = self.mcp();
        let mut reader = mcp.checkout_reader();
        reader.set_caller_policy_scope(call.policy_scope());
        let (mut response, reads, observed) = reader.handle_detached_read_with_observations(
            &mut pooled_reads::PooledReads(store),
            self.adapter().as_ref(),
            call.tool,
            &args,
        );
        after(&mut reader, &mut response);
        mcp.return_reader(reader);
        self.reply_with_session_warnings(session_key, call, &args, response, &reads, observed)
    }

    /// `export_git` (Admin) without a `tx_id`: store READS plus an adapter projection of a whole
    /// snapshot (or a surgical diff) and file writes under `out_dir`, the slowest adapter-bound
    /// call of all. It runs on the pooled read path, so no other MCP call of the repo waits for
    /// it, and only other exports of the repo queue behind it (`export_slot`).
    ///
    /// The pooled store refuses writes, so the export's receipts (#56) are drained from the
    /// reader and recorded on the writer afterwards (one short insert batch under the store
    /// mutex): a later `sync_from_git` of the merged PR then keeps their export provenance.
    pub(super) fn mcp_export_git(
        &self,
        session_key: &str,
        msg: &Value,
        call: &ToolCall<'_>,
    ) -> Value {
        let _slot = self.mcp().export_slot();
        self.mcp_pooled_read_then(session_key, msg, call, |reader, response| {
            let pending = reader.take_pending_export_receipts();
            if pending.is_empty() {
                return;
            }
            let n = pending.len();
            let recorded = sace_engine::ObjectStore::record_export_provenance(
                &mut *self.mcp().store_lock(),
                &pending,
            );
            let summary = match recorded {
                Ok(()) => json!({ "recorded": n }),
                Err(e) => json!({ "recorded": 0, "error": e.to_string() }),
            };
            if let Some(o) = response.result.as_object_mut() {
                o.insert("export_receipts".into(), summary);
            }
        })
    }
}

impl RepoHandle {
    /// `run_tests(record_runtime_edges: true)`: like [`Self::mcp_run_tests`] (same test slots and
    /// per-slot Cargo target dirs), the command runs holding NO server or store lock; only
    /// planning and the final edge recording take them.
    pub(super) fn mcp_run_tests_traced(&self, call: &ToolCall<'_>) -> Value {
        let Some(_target_reservation) = self.mcp().reserve_test_target() else {
            return tool_reply(
                call.id.clone(),
                false,
                no_warnings(),
                json!({ "error": "server is shutting down" }),
            );
        };
        let is_cargo = is_cargo_run(call.args);
        let slot = self.mcp().test_slot(self.repo_id(), is_cargo);
        let adapter = self.adapter();
        let result = self
            .mcp()
            .prepare_traced_run(call.args)
            .map(|run| run.with_warm_workspace_slot(&slot.workspace, &slot.state))
            .map(|run| match &slot.cargo_target {
                Some(dir) => run.with_cargo_target_dir(dir),
                None => run,
            })
            .and_then(|run| run.execute(adapter.as_ref()))
            .and_then(|outcome| self.mcp().record_traced_run(outcome, adapter.as_ref()));
        match result {
            Ok(value) => tool_reply(call.id.clone(), true, no_warnings(), value),
            Err(msg) => tool_reply(
                call.id.clone(),
                false,
                no_warnings(),
                json!({ "error": msg }),
            ),
        }
    }
}

pub(super) fn finish_warm_test(
    handle: &RepoHandle,
    pending: RunTestsCall,
    slot: &WarmTestSlot<'_>,
) -> ToolResponse {
    let pending = pending.with_warm_workspace_slot(&slot.workspace, &slot.state);
    let pending = match &slot.cargo_target {
        Some(dir) => pending.with_cargo_target_dir(dir),
        None => pending,
    };
    // Per-job memory caps (issue #101) unless the server's own environment overrides them.
    let pending = crate::scheduler::default_child_env(|key| std::env::var_os(key).is_some())
        .into_iter()
        .fold(pending, |run, (key, value)| {
            run.with_default_env(key, value)
        });
    pending.finish(handle.adapter().as_ref())
}

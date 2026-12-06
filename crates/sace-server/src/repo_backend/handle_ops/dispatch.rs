//! [`RepoHandle`] SGP dispatch, pooled reads, detached tx staging, and `run_tests` execution.

use super::super::{
    ToolCall, TxBusy, WarmTestSlot, call_arguments, descriptor, detached_reply, is_cargo_run,
    is_pooled_read, no_warnings, planned_run_is_cargo, pool_error_reply, pooled_reads, presence,
    queued_tests, tool_reply, tx_busy_error,
};
use crate::auth::AgentClaims;
use crate::registry::RepoHandle;
use sace_engine::{LanguageAdapter, TxHandle};
use sace_sgp::test_runner::RunTestsCall;
use sace_sgp::{SgpServer, ToolResponse};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::{Arc, PoisonError};

impl RepoHandle {
    /// Resolve and plan `run_tests` under the runtime's locks, then take a warm workspace slot
    /// and execute with the server and store locks released.
    pub(in crate::repo_backend) fn sgp_run_tests(
        &self,
        session_key: &str,
        call: &ToolCall<'_>,
    ) -> Value {
        let Some(_target_reservation) = self.sgp().reserve_test_target() else {
            return tool_reply(
                call.id.clone(),
                false,
                no_warnings(),
                json!({ "error": "server is shutting down" }),
            );
        };
        let pending = match self.sgp().begin_run_tests(
            self.adapter().as_ref(),
            session_key,
            call.args,
            call.tx_id,
        ) {
            Ok(pending) => pending,
            Err(TxBusy) => return tx_busy_error(call.id.clone(), call.tx_id.unwrap_or_default()),
        };
        if pending.is_cache_hit() {
            if let Some(tx_id) = call.tx_id
                && let Err(refusal) = self.lease_check(&call.id, tx_id)
            {
                return refusal;
            }
            let response = pending.finish(self.adapter().as_ref());
            let warnings =
                serde_json::to_value(&response.warnings).unwrap_or_else(|_| no_warnings());
            return tool_reply(call.id.clone(), response.ok, warnings, response.result);
        }
        let cache_key = pending.cache_key().map(str::to_owned);
        let is_cargo = planned_run_is_cargo(&pending);
        let slot = self.sgp().test_slot(self.repo_id(), is_cargo);
        if let Some(tx_id) = call.tx_id
            && let Err(refusal) = self.lease_check(&call.id, tx_id)
        {
            return refusal;
        }

        let response = finish_warm_test(self, pending, &slot);
        if response.ok
            && let Some(key) = cache_key
        {
            sace_sgp::test_runner::TestCacheCodec::store_json_result(
                &mut *self.sgp().store_lock(),
                &key,
                &response.result,
                sace_engine::Clock::now_ms(&sace_sgp::SystemClock),
            );
        }
        let warnings = serde_json::to_value(&response.warnings).unwrap_or_else(|_| no_warnings());
        tool_reply(call.id.clone(), response.ok, warnings, response.result)
    }

    /// `preview_tx`: lease check, then [`sace_sgp::tx_preview::preview_tx_report`] on a CLONE of
    /// the engine tx, run on a compiler-pool worker ([`CompilerPool::run_preview_blocking`],
    /// with the commit's queue backpressure: `OVERLOADED` / HTTP `429` beyond
    /// `max_queue_depth`) over the repo's pooled read connections, holding NO server or writer
    /// store lock: its Phase 1 may type-check for seconds, like a commit's pooled Phase 1.
    /// Outside a Tokio runtime it runs on the guard adapter instead. A tx that is not open is
    /// answered by the engine (its usual `tx not found` error).
    pub(in crate::repo_backend) fn sgp_preview_tx(
        &self,
        session_key: &str,
        msg: &Value,
        call: &ToolCall<'_>,
        tx_id: u64,
    ) -> Option<Value> {
        if let Err(refusal) = self.lease_check(&call.id, tx_id) {
            return Some(refusal);
        }
        let Some(tx) = self.sgp().tx_snapshot(tx_id) else {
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
            Err(_) => sace_sgp::tx_preview::preview_tx_with_context(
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
    pub(in crate::repo_backend) fn locked_tx_call(
        &self,
        session_key: &str,
        msg: &Value,
        call: &ToolCall<'_>,
        tx_id: u64,
    ) -> Option<Value> {
        let adapter = self.adapter().as_ref();
        let ran = if descriptor(call.tool).tx_detached_read() {
            self.sgp()
                .handle_tx_jsonrpc(adapter, session_key, msg, tx_id)
        } else {
            // A call that may stage: its result is persisted before it is acknowledged.
            self.sgp().handle_tx_jsonrpc_durable(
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
    pub(in crate::repo_backend) fn run_on_tx_copy(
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
        Option<sace_sgp::sgp_session::SessionCursor>,
    ) {
        let tx_id = tx.tx_id;
        let sgp = self.sgp();
        let mut reader = sgp.checkout_reader();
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
        sgp.return_reader(reader);
        (response, reads, copy, observed)
    }

    /// Attach `session_key`'s piggybacked stale-contract warnings to `response` (only this step
    /// locks the session's cursor slot) and build the `tools/call` reply.
    pub(in crate::repo_backend) fn reply_with_session_warnings(
        &self,
        session_key: &str,
        call: &ToolCall<'_>,
        args: &Value,
        mut response: ToolResponse,
        reads: &BTreeSet<String>,
        observed: Option<sace_sgp::sgp_session::SessionCursor>,
    ) -> Value {
        let store: &dyn sace_engine::ObjectStore = self.store().as_ref();
        let slot = self.sgp().cursor_slot(session_key);
        let mut cursor = slot.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(observed) = observed {
            cursor.merge_observations(&observed);
        }
        let mut warnings =
            SgpServer::piggyback_warnings(store, self.adapter().as_ref(), &mut cursor, args, reads);
        warnings.in_flight_overlap = response.warnings.in_flight_overlap;
        response.warnings = warnings;
        drop(cursor);
        detached_reply(&call.id, &response)
    }

    /// A [`ToolDescriptor::tx_detached_read`] call with a `tx_id`: clone the tx under a microsecond server lock
    /// (refused while it commits), then read on a pooled reader holding that copy
    /// ([`Self::run_on_tx_copy`]). It never waits for `begin_tx`, `abort`, another agent's
    /// staging call or a commit's Phase 1. A tx that is not open is answered by the engine.
    pub(in crate::repo_backend) fn sgp_tx_read(
        &self,
        session_key: &str,
        msg: &Value,
        call: &ToolCall<'_>,
        tx_id: u64,
    ) -> Option<Value> {
        let tx = match self.sgp().detach_tx(tx_id, false) {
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
    pub(in crate::repo_backend) fn sgp_tx_stage(
        &self,
        session_key: &str,
        msg: &Value,
        call: &ToolCall<'_>,
        tx_id: u64,
    ) -> Option<Value> {
        let (tx, guard) = match self.sgp().detach_tx(tx_id, true) {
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
    pub(in crate::repo_backend) fn dispatch_jsonrpc(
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
            let runtime = self.sgp();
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
        let _permit = match self.sgp().admit_lane(lane, class) {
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
            ("begin_tx", _) => self.sgp_begin_tx(session_key, msg, &call),
            ("abort", Some(tx_id)) => self.sgp_abort(session_key, msg, &call, tx_id),
            ("commit", Some(tx_id)) => self.sgp_commit(session_key, msg, &call, tx_id),
            ("run_tests", None) if sace_sgp::runtime_trace::wants_runtime_edges(call.args) => {
                Some(self.sgp_run_tests_traced(&call))
            }
            ("run_tests", _) => Some(self.sgp_run_tests(session_key, &call)),
            _ if is_pooled_read(&call) => Some(self.sgp_pooled_read(session_key, msg, &call)),
            ("export_git", _) if call.args.get("tx_id").is_none_or(Value::is_null) => {
                Some(self.sgp_export_git(session_key, msg, &call))
            }
            ("export_pr" | "pull_from_git", None) => {
                // @sace-calls execute_hosted_git_op
                let response = match self.execute_hosted_git_op(&call) {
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
            ("preview_tx", Some(tx_id)) => self.sgp_preview_tx(session_key, msg, &call, tx_id),
            (tool, Some(tx_id)) => {
                if let Err(refusal) = self.lease_check(&call.id, tx_id) {
                    return Some(refusal);
                }
                if descriptor(tool).tx_detached_read() {
                    self.sgp_tx_read(session_key, msg, &call, tx_id)
                } else if descriptor(tool).tx_detached_stage() {
                    self.sgp_tx_stage(session_key, msg, &call, tx_id)
                } else {
                    self.locked_tx_call(session_key, msg, &call, tx_id)
                }
            }
            _ => {
                let sgp = self.sgp();
                let counted = sgp.run_locked_guarded(
                    &mut sgp.lock(),
                    self.adapter().as_ref(),
                    session_key,
                    msg,
                    call.policy_scope(),
                );
                self.apply_counts(counted)
            }
        }
    }

    pub(in crate::repo_backend) fn sgp_pooled_read(
        &self,
        session_key: &str,
        msg: &Value,
        call: &ToolCall<'_>,
    ) -> Value {
        self.sgp_pooled_read_then(session_key, msg, call, |_, _| {})
    }

    pub(in crate::repo_backend) fn sgp_pooled_read_then(
        &self,
        session_key: &str,
        msg: &Value,
        call: &ToolCall<'_>,
        after: impl FnOnce(&mut SgpServer, &mut ToolResponse),
    ) -> Value {
        let args = call_arguments(msg);
        let store: &dyn sace_engine::ObjectStore = self.store().as_ref();
        let sgp = self.sgp();
        let mut reader = sgp.checkout_reader();
        reader.set_caller_policy_scope(call.policy_scope());
        let (mut response, reads, observed) = reader.handle_detached_read_with_observations(
            &mut pooled_reads::PooledReads(store),
            self.adapter().as_ref(),
            call.tool,
            &args,
        );
        after(&mut reader, &mut response);
        sgp.return_reader(reader);
        self.reply_with_session_warnings(session_key, call, &args, response, &reads, observed)
    }

    /// `export_git` (Admin) without a `tx_id`: store READS plus an adapter projection of a whole
    /// snapshot (or a surgical diff) and file writes under `out_dir`, the slowest adapter-bound
    /// call of all. It runs on the pooled read path, so no other SGP call of the repo waits for
    /// it, and only other exports of the repo queue behind it (`export_slot`).
    ///
    /// The pooled store refuses writes, so the export's receipts (#56) are drained from the
    /// reader and recorded on the writer afterwards (one short insert batch under the store
    /// mutex): a later `sync_from_git` of the merged PR then keeps their export provenance.
    pub(in crate::repo_backend) fn sgp_export_git(
        &self,
        session_key: &str,
        msg: &Value,
        call: &ToolCall<'_>,
    ) -> Value {
        let _slot = self.sgp().export_slot();
        self.sgp_pooled_read_then(session_key, msg, call, |reader, response| {
            let pending = reader.take_pending_export_receipts();
            if pending.is_empty() {
                return;
            }
            let n = pending.len();
            let recorded = sace_engine::ObjectStore::record_export_provenance(
                &mut *self.sgp().store_lock(),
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
    fn execute_hosted_git_op(&self, call: &ToolCall<'_>) -> Result<Value, String> {
        let entry = self.entry();
        let bridge = self.sgp().git_bridge_strict(self.store().as_ref())?;
        let mut host = crate::cli::git::RepoGitHost(self);
        let agent = call.claims.map(|claims| claims.agent_id.as_str());
        if call.tool == "pull_from_git" {
            return sace_sgp::repo_config::run_hosted_pull(
                &bridge,
                &mut host,
                self.adapter().as_ref(),
                entry.repo_root.as_deref(),
                call.args,
                agent.unwrap_or("git-pull"),
            );
        }
        let has_export_dir = call
            .args
            .get("export_dir")
            .is_some_and(|value| !value.is_null());
        if has_export_dir
            && call
                .claims
                .is_some_and(|claims| claims.role != crate::auth::Role::Admin)
        {
            return Err(
                "export_dir writes to the server filesystem and requires Admin role".into(),
            );
        }
        let (root, target) = match entry.repo_root.as_deref() {
            Some(root) => (root, bridge.export_target_for_repo(root)),
            None if has_export_dir => (std::path::Path::new(""), bridge.export_target()),
            None => return Err("export_pr requires a configured repo root".into()),
        };
        let params = call
            .args
            .as_object()
            .cloned()
            .ok_or("export_pr arguments must be an object")?;
        SgpServer::hosted_export_pr(
            &mut host,
            self.adapter().as_ref(),
            root,
            &target,
            params,
            agent,
        )
    }
}

impl RepoHandle {
    /// `run_tests(record_runtime_edges: true)`: like [`Self::sgp_run_tests`] (same test slots and
    /// per-slot Cargo target dirs), the command runs holding NO server or store lock; only
    /// planning and the final edge recording take them.
    pub(in crate::repo_backend) fn sgp_run_tests_traced(&self, call: &ToolCall<'_>) -> Value {
        let Some(_target_reservation) = self.sgp().reserve_test_target() else {
            return tool_reply(
                call.id.clone(),
                false,
                no_warnings(),
                json!({ "error": "server is shutting down" }),
            );
        };
        let is_cargo = is_cargo_run(call.args);
        let slot = self.sgp().test_slot(self.repo_id(), is_cargo);
        let adapter = self.adapter();
        let result = self
            .sgp()
            .prepare_traced_run(call.args)
            .map(|run| run.with_warm_workspace_slot(&slot.workspace, &slot.state))
            .map(|run| match &slot.cargo_target {
                Some(dir) => run.with_cargo_target_dir(dir),
                None => run,
            })
            .and_then(|run| run.execute(adapter.as_ref()))
            .and_then(|outcome| self.sgp().record_traced_run(outcome, adapter.as_ref()));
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

pub(in crate::repo_backend) fn finish_warm_test(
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

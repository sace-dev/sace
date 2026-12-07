//! Glue binding each registry [`RepoHandle`] to the HTTP seams: the hosted SGP backend
//! ([`SgpBackend`]) and VM delta bundles ([`DeltaBackend`]).
//!
//! Transaction-id model: SGP `begin_tx` returns the commit engine's `u64` tx id (owned by the SGP
//! session that opened it and authored by its Bearer agent); `GET /v1/repos/{repo}/tx/{tx_id}/delta`
//! addresses that same id. The id is allocated from the repo's crash-durable `SQLite` sequence
//! (`sgp_tx_seq`, never reset) and bound to its `(agent_id, session_id)` in `sgp_txs` together with
//! its staged state, which is persisted before every acknowledged staging call; a restarted (or
//! reopened) handle re-opens every live tx under its own id (Model 20,
//! `models/durable_tx_restart.qnt`).
//!
//! Durable leases: every SGP tx is ALSO a leased row of the repo's [`DurableTxStore`]
//! (`active_txs`, `tx_<hex>` id) linked to the engine tx id ([`LeaseLink`]). Every later tool
//! call carrying that `tx_id` first renews the lease atomically ([`DurableTxStore::heartbeat`]);
//! an expired (or reaped / REST-aborted) lease is refused with [`rpc_code::LEASE_EXPIRED`]
//! (HTTP `410`) even before the reaper runs. `commit` / `abort` close both sides, and
//! [`RepoHandle::reaper_tick`] aborts the engine tx of every lease whose row is gone, so an
//! abandoned SGP session can never keep a snapshot pinned or a repo handle busy forever.
//!
//! Commits: unless `RegistryConfig::two_phase_max_symbols` is `0`, SGP `commit` runs
//! [`RepoCommitter::two_phase_commit_blocking`] — Phase 1 on a pooled compiler worker holding
//! neither the runtime's server lock nor its store mutex (bounded by `max_queue_depth`, beyond
//! which the call is refused with [`rpc_code::OVERLOADED`] / HTTP `429`), so reads and other
//! sessions' edits proceed while a slow validator runs; Phase 2 is serialized under the repo's
//! commit lock and takes the runtime's (single, shared) writer connection only for the CAS.
//! The engine tx is then closed (and unpinned) through the regular `abort` path so `SgpServer`
//! state stays authoritative. On this `SqliteStore` every phase is `O(k)` (closure slices and
//! a delta commit, never a full snapshot), so the two-phase path has no repo-size cap.

use crate::compiler_pool::{CompilerPool, RepoCommitter, SharedStore};
use crate::delta::{self, DeltaBundle, DeltaError};
use crate::registry::{RegistryError, RepoEntry, RepoHandle};
use crate::request_log::{self, log_wait};
use crate::scheduler::CapacitySignal;
use crate::sgp_http::rpc_code;
use sace_engine::{Clock, ContainerOps, LanguageAdapter, TxHandle};
use sace_sgp::test_runner::RunTestsCall;
use sace_sgp::tool_registry::ToolDescriptor;
use sace_sgp::{SgpServer, SharedDepCache};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

mod handle_ops;
mod hot_symbol;
mod import;
mod presence;
pub(crate) mod queued_tests;
mod rpc_helpers;
mod sgp_bridge;
mod slot_pool;
mod test_slots;
mod traced_runs;
mod tx_handoff;

pub use tx_handoff::{
    AdoptedTxResult, StagedContainerInfo, StagedSymbolInfo, TxHandoffError, TxInspect,
    TxPreviousOwner, TxSummary,
};

#[cfg(test)]
mod tests;

#[cfg(test)]
mod toctou_tests;

use handle_ops::finish_warm_test;
use rpc_helpers::{
    ToolCall, authenticated_tool_reply, call_arguments, commit_failure, detached_reply,
    is_conflict, is_pooled_read, lease_expired_error, no_warnings, overloaded_error,
    phase2_path_name, pool_error_reply, sgp_server, tool_ok, tool_reply, tx_busy_error,
    with_result_fields,
};
use test_slots::{is_cargo_run, planned_run_is_cargo};

/// Commit retries the engine performs on a Phase 2 CAS race before reporting a conflict (also
/// the two-phase committer's auto-rebase budget).
const SGP_MAX_RETRIES: u32 = 3;

/// Stale-contract warnings delivered per tool response.
const SGP_MAX_WARNINGS: usize = 20;

/// Warning-cursor sessions kept per repo (matches the HTTP transport's session cap).
const SGP_MAX_SESSIONS: usize = 4096;

/// Staged symbol writes allowed in one transaction.
const SGP_MAX_STAGED_PER_TX: usize = 512;

/// Snapshot cache capacity of the SGP runtime's dedicated store connection.
const SGP_STORE_CACHE_CAP: usize = 32;

/// Warning-cursor key of server-internal tool calls (reaper teardown).
const INTERNAL_SESSION: &str = "sace-server-internal";

/// Idle reader servers kept per repo for pooled reads and detached tx calls (more concurrent
/// calls build extra ones on demand and drop them afterwards). Readers are cheap: they share
/// the runtime's ONE dependency-index cache ([`SharedDepCache`]) and hold no tx between calls.
pub const SGP_MAX_IDLE_READERS: usize = 16;

/// Off-lock routing of SGP tools comes from the single tool registry
/// ([`sace_sgp::tool_registry`], issue #215), never from per-host name tables:
///
/// - [`ToolDescriptor::pooled_read`]: read-only tools that run WITHOUT a `tx_id` on the
///   lock-free pooled read path ([`RepoHandle::sgp_pooled_read`]): reader servers over the
///   repo's pooled read-only WAL connections, never the runtime's server lock or writer
///   connection. A write attempted through the read path is refused (`PooledReads`), so a
///   writer registered as a pooled read fails closed, never racing the writer connection.
/// - [`ToolDescriptor::tx_detached_read`]: read-only tools that, WITH a `tx_id`, run detached
///   ([`RepoHandle::sgp_tx_read`]): the open tx is cloned under a microsecond server lock, then
///   the read runs on a pooled reader holding that copy (issue #64).
/// - [`ToolDescriptor::tx_detached_stage`]: staging tools that, WITH a `tx_id`, run detached
///   ([`RepoHandle::sgp_tx_stage`]): Phase 1 marks the tx busy and clones it under a microsecond
///   server lock; Phase 2 stages on a pooled reader holding that copy, holding NO runtime lock
///   and NO writer connection (`run_codegen` runs its generator subprocess here); Phase 3
///   installs the staged copy over the still-open tx and clears the mark in ONE microsecond
///   critical section. Every one of them only READS the store (a write through the detached
///   path is refused by `PooledReads`, failing closed).
fn descriptor(tool: &str) -> ToolDescriptor {
    ToolDescriptor::of(tool)
}

/// Registered tools whose descriptor satisfies `pred`, in registry order.
#[cfg(test)]
fn registered_tools(pred: fn(ToolDescriptor) -> bool) -> Vec<&'static str> {
    sace_sgp::tool_registry::SgpTool::ALL
        .iter()
        .filter(|tool| pred(tool.descriptor()))
        .map(|tool| tool.name())
        .collect()
}

pub use import::{
    ImportPhase, ImportRunning, ImportState, ImportStatus, ImportSummary, ImportTicket,
    ImportTracker, MAX_TRACKED_IMPORTS, import_fail_closed_with, import_repo_fail_closed,
};
pub use slot_pool::{
    TestSlot, TestSlotPool, slot_target_dir, slot_workspace_dir, slot_workspace_dir_in,
};

#[cfg(test)]
use import::sqlite_files;
#[cfg(test)]
use sgp_bridge::{IDEMPOTENCY_SETTLE_ATTEMPTS, retry_busy};
use slot_pool::{SGP_MAX_NON_CARGO_RUNS, WarmTestSlot, warm_test_slot};
use traced_runs::pooled_reads;

#[derive(Debug, Clone, PartialEq, Eq)]
/// The durable lease backing one open SGP transaction.
pub struct LeaseLink {
    /// `tx_<hex>` row id in the repo's `active_txs`.
    pub durable_tx_id: String,
    /// Owner (the Bearer agent that ran `begin_tx`).
    pub agent_id: String,
    /// Lease length granted on `begin_tx` and on every heartbeat.
    pub lease_ms: u64,
}

/// Outcome of one [`RepoHandle::reaper_tick`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReaperTick {
    /// Expired durable leases deleted (and unpinned) by this pass.
    pub leases_reaped: usize,
    /// In-memory SGP engine txs aborted (and unpinned) because their lease row is gone.
    pub sgp_txs_aborted: usize,
    /// Durable leased txs still open after the pass.
    pub live_leases: usize,
}

/// Per-repo SGP runtime: one stateful [`SgpServer`] (open txs) plus a dedicated writer
/// connection to the repo DB, because the engine needs `&mut dyn ObjectStore`. Stateful calls
/// serialize on one mutex, mirroring the single-threaded `sace-sgp` model, except a commit's
/// Phase 1 / Phase 2 and a `run_tests` command (planned under the lock, run without it, in a
/// [`TestSlotPool`] slot).
/// Tx-free reads ([`ToolDescriptor::pooled_read`]) take neither: they run in parallel on idle reader
/// servers over the repo's pooled read-only WAL connections.
pub struct SgpRuntime {
    repo_id: String,
    inner: Mutex<SgpInner>,
    /// The runtime's ONE writer connection, shared by tool calls and the committer's Phase 2:
    /// a second writer connection to the same WAL DB races deferred-transaction upgrades
    /// (`SQLITE_BUSY` "database is locked") under swarm load.
    store: Arc<Mutex<SqliteStore>>,
    /// Slots of Cargo `run_tests` ([`is_cargo_run`]), each held for a whole run (plan +
    /// command), and ONLY by `run_tests`: up to `test_slots_per_repo` Cargo runs overlap, slot
    /// `i` building into its own warm `CARGO_TARGET_DIR` ([`slot_target_dir`]), so concurrent
    /// `cargo test`s of different workspaces never share a target dir (where they would execute
    /// each other's test binaries). Reads, edits and commits never take one.
    cargo_slots: TestSlotPool,
    /// Slots of every other `run_tests` (at most [`SGP_MAX_NON_CARGO_RUNS`] at once): they keep
    /// the default target dir and never wait for a Cargo slot.
    other_slots: TestSlotPool,
    /// Engine tx id -> (durable lease, last known `lease_expires_at_ms`).
    leases: Mutex<BTreeMap<u64, (LeaseLink, u64)>>,
    /// Session key -> that session's stale-contract warning cursor (at most
    /// `SGP_MAX_SESSIONS`, oldest key evicted first). Owned HERE, not by the stateful server,
    /// so pooled reads (no `inner` lock) and stateful calls advance ONE cursor per session:
    /// a stateful call holds its session's slot for the whole call, a pooled read only for its
    /// warnings step. Lock order: `inner` -> `store` -> one slot; the map lock is never held
    /// while a slot is locked.
    cursors: Mutex<BTreeMap<String, Arc<Mutex<sace_sgp::sgp_session::SessionCursor>>>>,
    /// Idle reader servers for pooled reads and detached tx calls (at most
    /// [`SGP_MAX_IDLE_READERS`]; none holds a tx while idle).
    readers: Mutex<Vec<SgpServer>>,
    /// ONE read-only dependency-index cache shared by the stateful server and every reader.
    dep_cache: SharedDepCache,
    /// Branch creation audit metadata shared by the stateful server and every pooled reader (#367).
    branch_audit: sace_sgp::branches::SharedBranchAudit,
    /// Held for a whole off-lock `export_git`, and ONLY by it: exports of this repo never
    /// interleave their file writes (they used to serialize on `inner`), while every other
    /// call proceeds.
    export_slot: Mutex<()>,
    /// `run_tests` scaffold root, also given to every reader server.
    repo_root: Option<std::path::PathBuf>,
    /// Soft tx-size advisory threshold, also given to every reader server.
    tx_warn_threshold: usize,
    /// Opt-in `gc_sweep` scratch sweep, also given to every reader server.
    scratch_gc: Option<sace_sgp::scratch_gc::ScratchGcConfig>,
    /// Shutdown admission gate of the test target dirs (shared with the server's
    /// `ScratchMaintenance`): every `run_tests` holds a reservation while it may write one.
    test_targets: Arc<crate::scratch_maintenance::TestTargetGate>,
    /// Two-phase committer: Phase 1 on the pool with no runtime / store lock, Phase 2 under its
    /// commit lock + the store mutex only (never the `inner` server lock).
    committer: RepoCommitter,
    clock: Arc<dyn Clock>,
    default_lease_ms: u64,
    /// `commit` via [`RepoCommitter`] unless `0` (debugging). The symbol cap never applies to
    /// this `SqliteStore`: its two-phase commit is `O(k)` end to end.
    two_phase_max_symbols: usize,
    /// Set once a commit saw the repo above `two_phase_max_symbols`: later commits go straight
    /// to the engine's O(k) delta commit (no wasted full-snapshot load).
    large_repo: AtomicBool,
    /// Process-wide lane scheduler (issue #101): every `run_tests` / `commit` / `preview_tx`
    /// holds one of its permits for the whole call (`SgpRuntime::with_scheduler`).
    pub(crate) scheduler: Arc<crate::scheduler::LaneScheduler>,
    /// Bounded sliding-window tracker for repeated concurrent write conflicts (#197).
    hot_symbols: Mutex<hot_symbol::HotSymbolTracker>,
}

/// State guarded by [`SgpRuntime`]'s mutex.
struct SgpInner {
    server: SgpServer,
    presence: BTreeMap<u64, TxPresence>,
    /// Engine txs whose commit is in flight: every other call on them is refused until it ends,
    /// so a staged write can never race (and be lost by) a landing commit.
    committing: BTreeSet<u64>,
    /// Engine txs with a detached staging call in flight ([`RepoHandle::sgp_tx_stage`]): a
    /// commit, another staging call or any other mutating call on the SAME tx is refused
    /// ([`TxBusy`]) until it lands, so no staged write is ever lost. `abort` (and the reaper)
    /// still close the tx; the in-flight call then reports `tx not found` and stages nothing.
    mutating: BTreeSet<u64>,
}

impl std::fmt::Debug for SgpRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SgpRuntime")
            .field("committer", &self.committer)
            .field("default_lease_ms", &self.default_lease_ms)
            .finish_non_exhaustive()
    }
}

/// A tx-scoped call refused because the tx is mid-commit (or, for mutating calls, mid-stage).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxBusy;

/// Marks one engine tx as committing; clears the mark on drop (every exit path).
struct CommitGuard<'a> {
    runtime: &'a SgpRuntime,
    tx_id: u64,
}

impl Drop for CommitGuard<'_> {
    fn drop(&mut self) {
        self.runtime.lock().committing.remove(&self.tx_id);
    }
}

/// Marks one engine tx as having a detached staging call in flight ([`SgpInner::mutating`]).
/// [`Self::land`] clears it together with installing the staged copy; on any other exit
/// (pool overload, panic) the drop clears it. Never dropped while `inner` is held.
struct StageGuard<'a> {
    runtime: &'a SgpRuntime,
    tx_id: u64,
    armed: bool,
}

impl StageGuard<'_> {
    /// Install `staged` (the detached copy as the staging call left it) over the still-open tx
    /// and clear the busy mark in ONE critical section. `Err` (`tx not found`) when the tx was
    /// aborted or reaped meanwhile: nothing is staged then.
    fn land(
        mut self,
        staged: Option<TxHandle>,
        containers: Option<BTreeSet<String>>,
        requested: &BTreeSet<&str>,
    ) -> Result<Vec<sace_engine::warnings::InFlightOverlap>, String> {
        let tx_id = self.tx_id;
        let mut inner = self.runtime.lock();
        inner.mutating.remove(&tx_id);
        self.armed = false;
        let gone = || format!("tx not found: {tx_id}");
        let tx = staged.ok_or_else(gone)?;
        let previous = inner
            .server
            .commit_engine()
            .active_tx(tx_id)
            .ok_or_else(gone)?;
        let mut changed = BTreeSet::new();
        let mut symbol_ids = BTreeSet::new();
        if containers.is_some() {
            for (id, version) in &tx.writes {
                symbol_ids.insert(id.clone());
                if requested.contains(id.as_str()) || previous.writes.get(id) != Some(version) {
                    changed.insert(id.clone());
                }
            }
        }
        inner.server.restore_detached_tx(tx).map_err(|_| gone())?;
        if let Some(containers) = containers
            && let Some(presence) = inner.presence.get_mut(&tx_id)
        {
            presence.symbol_ids = symbol_ids;
            presence.containers = containers;
        }
        Ok(presence::in_flight_overlaps(&inner, tx_id, &changed))
    }
}

impl Drop for StageGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.runtime.lock().mutating.remove(&self.tx_id);
        }
    }
}

/// `(reply, open txs before, open txs after)` of one runtime call.
type Counted = (Option<Value>, usize, usize);

impl SgpRuntime {
    /// Open the runtime for `entry`: its own `SqliteStore` connection and a fresh `SgpServer`,
    /// plus a two-phase committer (own writer connection) over the repo's `compiler_pool`.
    /// `tx_warn_threshold` is the server's soft tx-size advisory threshold (`0` = off).
    pub fn open(
        entry: &RepoEntry,
        compiler_pool: &CompilerPool,
        guard_adapter: &Arc<dyn LanguageAdapter>,
        clock: &Arc<dyn Clock>,
        default_lease_ms: u64,
        two_phase_max_symbols: usize,
        tx_warn_threshold: usize,
    ) -> Result<Self, RegistryError> {
        let open = |cap: usize| {
            let store =
                SqliteStore::open(&entry.db_path, cap).map_err(|e| RegistryError::Store {
                    repo_id: entry.repo_id.clone(),
                    message: e.to_string(),
                })?;
            let free = sace_host::available_disk_bytes(&entry.db_path);
            store.set_test_cache_config(sace_store_sqlite::test_cache_config_from_env(free));
            Ok(store)
        };
        let store = Arc::new(Mutex::new(open(SGP_STORE_CACHE_CAP)?));
        let commit_store: SharedStore = store.clone();
        let dep_cache = SharedDepCache::new();
        let branch_audit = sace_sgp::branches::new_shared_branch_audit();
        let server = sgp_server(
            clock,
            entry.repo_root.as_ref(),
            tx_warn_threshold,
            &dep_cache,
            &branch_audit,
        );
        let committer = RepoCommitter::new(
            commit_store,
            compiler_pool.clone(),
            Arc::clone(guard_adapter),
        )
        .with_max_auto_rebases(SGP_MAX_RETRIES)
        .with_max_symbols(Some(two_phase_max_symbols));
        Ok(Self {
            repo_id: entry.repo_id.clone(),
            inner: Mutex::new(SgpInner {
                server,
                presence: BTreeMap::new(),
                committing: BTreeSet::new(),
                mutating: BTreeSet::new(),
            }),
            store,
            cargo_slots: TestSlotPool::new(crate::default_test_slots()),
            other_slots: TestSlotPool::new(SGP_MAX_NON_CARGO_RUNS),
            leases: Mutex::new(BTreeMap::new()),
            cursors: Mutex::new(BTreeMap::new()),
            readers: Mutex::new(Vec::new()),
            dep_cache,
            branch_audit,
            export_slot: Mutex::new(()),
            repo_root: entry.repo_root.clone(),
            tx_warn_threshold,
            scratch_gc: None,
            test_targets: Arc::new(crate::scratch_maintenance::TestTargetGate::new()),
            committer,
            clock: Arc::clone(clock),
            default_lease_ms,
            two_phase_max_symbols,
            large_repo: AtomicBool::new(false),
            scheduler: Arc::new(crate::scheduler::LaneScheduler::unbounded()),
            hot_symbols: Mutex::new(hot_symbol::HotSymbolTracker::default()),
        })
    }

    /// Guard this repo's test target dirs with `gate` (the registry's shutdown gate).
    #[must_use]
    pub fn with_test_targets(
        mut self,
        gate: Arc<crate::scratch_maintenance::TestTargetGate>,
    ) -> Self {
        self.test_targets = gate;
        self
    }

    /// Opt this repo's SGP servers (the stateful one and every reader) in to the `gc_sweep`
    /// scratch sweep; `None` keeps it off.
    #[must_use]
    pub fn with_scratch_gc(
        mut self,
        config: Option<sace_sgp::scratch_gc::ScratchGcConfig>,
    ) -> Self {
        self.inner
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .server
            .set_scratch_gc(config.clone());
        self.scratch_gc = config;
        self
    }

    /// Raise `signal` whenever one of this repo's test slots comes back (the lane scheduler's
    /// [`CapacitySignal`], so queued tests of every repo wake on any released capacity).
    pub(crate) fn attach_capacity_signal(&mut self, signal: &Arc<CapacitySignal>) {
        for pool in [&mut self.cargo_slots, &mut self.other_slots] {
            pool.released = Arc::clone(signal);
        }
    }

    /// Keep shutdown cleanup out of the test target dirs while a test may write them; `None`
    /// once the server is shutting down.
    pub(crate) fn reserve_test_target(
        &self,
    ) -> Option<crate::scratch_maintenance::TestTargetReservation<'_>> {
        self.test_targets.reserve()
    }

    /// Read the repo's per-machine `local.toml` (#142) from `path` on every `run_tests(suite)`.
    #[must_use]
    pub fn with_local_config_path(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.inner
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .server
            .set_local_config_path(path);
        self
    }

    /// The repo's resolved `[bridges.git]` through the one strict resolver (#193,
    /// [`sace_sgp::repo_config::resolve_git_bridge`]): `main`'s `sace.toml` of `store` overlaid by
    /// this repo's `local.toml`.
    pub fn git_bridge_strict(
        &self,
        store: &dyn sace_engine::ObjectStore,
    ) -> Result<sace_sgp::repo_config::GitBridge, String> {
        self.lock().server.git_bridge_strict(store)
    }

    /// The repo's `local.toml` (#142), read now.
    pub fn local_config(&self) -> Result<Option<sace_sgp::repo_config::LocalConfig>, String> {
        self.lock().server.local_config()
    }

    fn lock(&self) -> MutexGuard<'_, SgpInner> {
        // Every critical section is a whole `handle_jsonrpc` call; the server stays consistent.
        let started = request_log::now();
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        log_wait(&self.repo_id, "repo_runtime_lock", started);
        guard
    }

    fn store_lock(&self) -> MutexGuard<'_, SqliteStore> {
        // Store calls leave the connection consistent (each write is its own SQL transaction).
        let started = request_log::now();
        let guard = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        log_wait(&self.repo_id, "repo_store_lock", started);
        guard
    }

    fn lease_table(&self) -> MutexGuard<'_, BTreeMap<u64, (LeaseLink, u64)>> {
        self.leases.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Handle one JSON-RPC message; also returns the open-tx count before and after it.
    pub fn dispatch_runtime_rpc(
        &self,
        adapter: &dyn LanguageAdapter,
        session_key: &str,
        msg: &Value,
    ) -> Counted {
        let mut inner = self.lock();
        self.run_locked(&mut inner, adapter, session_key, msg)
    }

    /// Run one message with the server lock held (`inner`) and the store mutex taken inside it
    /// (lock order: `inner` -> `store`; Phase 2 takes only `store`).
    fn run_locked(
        &self,
        inner: &mut SgpInner,
        adapter: &dyn LanguageAdapter,
        session_key: &str,
        msg: &Value,
    ) -> Counted {
        self.run_locked_guarded(
            inner,
            adapter,
            session_key,
            msg,
            sace_model::policy::CallerPolicyScope::unrestricted_admin(),
        )
    }

    fn run_locked_guarded(
        &self,
        inner: &mut SgpInner,
        adapter: &dyn LanguageAdapter,
        session_key: &str,
        msg: &Value,
        scope: sace_model::policy::CallerPolicyScope,
    ) -> Counted {
        let server = &mut inner.server;
        let mut store = self.store_lock();
        let before = server.commit_engine().active_tx_count();
        server.set_caller_policy_scope(scope);
        let reply = self.with_session_cursor(server, session_key, |server| {
            let id = msg.get("id")?;
            let method = msg
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if method != "tools/call" {
                return Some(crate::sgp_http::rpc_error(
                    id.clone(),
                    rpc_code::METHOD_NOT_FOUND,
                    format!("method not found: {method}"),
                ));
            }
            let response = server.handle(
                &mut *store,
                adapter,
                &sace_sgp::ToolRequest {
                    session_id: session_key.to_owned(),
                    tool: msg
                        .pointer("/params/name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    params: call_arguments(msg),
                },
            );
            Some(detached_reply(id, &response))
        });
        let after = server.commit_engine().active_tx_count();
        (reply, before, after)
    }

    /// [`Self::handle_jsonrpc`] for a call scoped to `tx_id`, refused while that tx commits or
    /// has a detached staging call in flight (the call may mutate the tx).
    fn handle_tx_jsonrpc(
        &self,
        adapter: &dyn LanguageAdapter,
        session_key: &str,
        msg: &Value,
        tx_id: u64,
    ) -> Result<Counted, TxBusy> {
        let mut inner = self.lock();
        if inner.committing.contains(&tx_id) || inner.mutating.contains(&tx_id) {
            return Err(TxBusy);
        }
        Ok(self.run_locked(&mut inner, adapter, session_key, msg))
    }

    /// [`Self::handle_jsonrpc`] for `abort` of `tx_id`: refused only while that tx commits. An
    /// abort during a detached staging call closes the tx; that call then lands nothing and
    /// reports `tx not found` ([`StageGuard::land`]).
    fn handle_abort_jsonrpc(
        &self,
        adapter: &dyn LanguageAdapter,
        session_key: &str,
        msg: &Value,
        tx_id: u64,
    ) -> Result<Counted, TxBusy> {
        let mut inner = self.lock();
        if inner.committing.contains(&tx_id) {
            return Err(TxBusy);
        }
        Ok(self.run_locked(&mut inner, adapter, session_key, msg))
    }

    /// Phase 1 of a detached tx call: under a microsecond server lock, refuse a busy tx and
    /// clone it (`Ok(None)`: not an open tx). With `stage`, the tx is also marked mutating
    /// until the returned guard lands or drops; a second staging call on it is refused.
    fn detach_tx(
        &self,
        tx_id: u64,
        stage: bool,
    ) -> Result<Option<(TxHandle, Option<StageGuard<'_>>)>, TxBusy> {
        let mut inner = self.lock();
        if inner.committing.contains(&tx_id) || (stage && inner.mutating.contains(&tx_id)) {
            return Err(TxBusy);
        }
        let Some(tx) = inner.server.commit_engine().active_tx(tx_id).cloned() else {
            return Ok(None);
        };
        if stage {
            inner.mutating.insert(tx_id);
        }
        drop(inner);
        // Built only after `inner` is released: its drop locks `inner`.
        let guard = stage.then_some(StageGuard {
            runtime: self,
            tx_id,
            armed: true,
        });
        Ok(Some((tx, guard)))
    }

    /// Mark `tx_id` as committing and snapshot its handle (`Ok(None)`: not an open tx).
    /// Refused while it commits already or has a detached staging call in flight.
    fn begin_commit(&self, tx_id: u64) -> Result<(CommitGuard<'_>, Option<TxHandle>), TxBusy> {
        let mut inner = self.lock();
        if inner.mutating.contains(&tx_id) || !inner.committing.insert(tx_id) {
            return Err(TxBusy);
        }
        let tx = inner.server.commit_engine().active_tx(tx_id).cloned();
        drop(inner);
        Ok((
            CommitGuard {
                runtime: self,
                tx_id,
            },
            tx,
        ))
    }

    /// Clone of open engine tx `tx_id`.
    pub fn tx_snapshot(&self, tx_id: u64) -> Option<TxHandle> {
        self.lock().server.commit_engine().active_tx(tx_id).cloned()
    }

    /// The engine's GC pin key of tx `tx_id`.
    pub fn tx_pin_key(&self, tx_id: u64) -> String {
        self.lock().server.tx_pin_key(tx_id)
    }

    /// Open engine txs right now.
    pub fn open_tx_count(&self) -> usize {
        self.lock().server.commit_engine().active_tx_count()
    }

    /// The durable lease linked to engine tx `tx_id`.
    pub fn lease_of(&self, tx_id: u64) -> Option<LeaseLink> {
        self.lease_table().get(&tx_id).map(|(link, _)| link.clone())
    }

    /// Every `(engine tx id, lease)` link.
    pub fn leases_snapshot(&self) -> Vec<(u64, LeaseLink)> {
        self.lease_table()
            .iter()
            .map(|(id, (link, _))| (*id, link.clone()))
            .collect()
    }

    fn lease_entry(&self, tx_id: u64) -> Option<(LeaseLink, u64)> {
        self.lease_table().get(&tx_id).cloned()
    }

    fn link_lease(&self, tx_id: u64, link: LeaseLink, expires_at_ms: u64) {
        self.lease_table().insert(tx_id, (link, expires_at_ms));
    }

    fn renewed_lease(&self, tx_id: u64, expires_at_ms: u64) {
        if let Some((_, deadline)) = self.lease_table().get_mut(&tx_id) {
            *deadline = expires_at_ms;
        }
    }

    fn unlink_lease(&self, tx_id: u64) -> Option<LeaseLink> {
        self.lease_table().remove(&tx_id).map(|(link, _)| link)
    }

    /// The two-phase committer (Phase 1 pool + serialized Phase 2).
    pub fn committer(&self) -> &RepoCommitter {
        &self.committer
    }

    /// Delta bundle of open SGP transaction `tx_id`, which `agent_id` must own.
    pub fn tx_delta(
        &self,
        adapter: &dyn LanguageAdapter,
        agent_id: &str,
        tx_id: u64,
    ) -> Result<DeltaBundle, DeltaError> {
        let inner = self.lock();
        let tx = inner
            .server
            .commit_engine()
            .active_tx(tx_id)
            .ok_or_else(|| DeltaError::TxNotFound(tx_id.to_string()))?;
        if tx.agent_id != agent_id {
            return Err(DeltaError::Forbidden(format!(
                "tx {tx_id} is not an open transaction of agent `{agent_id}`"
            )));
        }
        let store = self.store_lock();
        delta::compute_tx_delta(
            &*store,
            adapter,
            &tx.base_snapshot_id,
            &tx.writes,
            ContainerOps {
                writes: &tx.container_writes,
                deleted: &tx.deleted_containers,
            },
        )
    }
}

impl SgpRuntime {
    fn admit_lane(
        &self,
        lane: crate::scheduler::JobLane,
        class: crate::scheduler::TestClass,
    ) -> Result<crate::scheduler::BudgetPermit, crate::scheduler::AdmissionRejected> {
        let started = request_log::now();
        let permit = self.scheduler().admit_lane(lane, class);
        log_wait(&self.repo_id, "scheduler_lane", started);
        permit
    }

    /// Allow `slots` concurrent Cargo `run_tests` on this repo (`0` behaves as `1`;
    /// `RegistryConfig::test_slots_per_repo`). Call it before the runtime serves any call.
    pub fn with_test_slots(mut self, slots: usize) -> Self {
        let signal = Arc::clone(&self.cargo_slots.released);
        self.cargo_slots = TestSlotPool::new(slots).with_release_signal(signal);
        self
    }

    /// Acquire an exclusive warm workspace. Cargo calls also get the slot's private target.
    fn test_slot(&self, repo_id: &str, is_cargo: bool) -> WarmTestSlot<'_> {
        let pool = if is_cargo {
            &self.cargo_slots
        } else {
            &self.other_slots
        };
        let started = request_log::now();
        let slot = pool.acquire();
        log_wait(repo_id, "test_workspace", started);
        warm_test_slot(self.repo_root.as_deref(), repo_id, is_cargo, slot)
    }

    /// Phase A of a lock-free `run_tests`: validate and plan the run under the server lock and
    /// the store mutex (lock order `inner` -> `store`, as in [`Self::run_locked`]), and return
    /// with BOTH released. The test command therefore never blocks reads, edits or commits of
    /// other sessions on this repo. Refused while `tx_id` is committing.
    fn begin_run_tests(
        &self,
        adapter: &dyn LanguageAdapter,
        session_key: &str,
        args: &Value,
        tx_id: Option<u64>,
    ) -> Result<RunTestsCall, TxBusy> {
        let mut inner = self.lock();
        if tx_id.is_some_and(|id| inner.committing.contains(&id)) {
            return Err(TxBusy);
        }
        let mut store = self.store_lock();
        Ok(
            self.with_session_cursor(&mut inner.server, session_key, |server| {
                server.begin_run_tests(&mut *store, adapter, session_key, args)
            }),
        )
    }
}

impl SgpRuntime {
    /// `session_key`'s warning-cursor slot, created (evicting the oldest key at
    /// `SGP_MAX_SESSIONS`, like `SgpServer`'s own session table) on first use.
    fn cursor_slot(&self, session_key: &str) -> Arc<Mutex<sace_sgp::sgp_session::SessionCursor>> {
        let mut slots = self.cursors.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = slots.get(session_key) {
            return Arc::clone(slot);
        }
        if slots.len() >= SGP_MAX_SESSIONS
            && let Some(oldest) = slots.keys().next().cloned()
        {
            slots.remove(&oldest);
        }
        let slot = Arc::new(Mutex::new(sace_sgp::sgp_session::SessionCursor::new(
            SGP_MAX_WARNINGS,
        )));
        slots.insert(session_key.to_string(), Arc::clone(&slot));
        slot
    }

    /// Run `call` on `server` with `session_key`'s cursor attached (and detached again after),
    /// holding that session's slot throughout: the stateful half of the shared-cursor protocol.
    fn with_session_cursor<R>(
        &self,
        server: &mut SgpServer,
        session_key: &str,
        call: impl FnOnce(&mut SgpServer) -> R,
    ) -> R {
        let slot = self.cursor_slot(session_key);
        // A panicked holder left the cursor whole (it was only being read or replaced).
        let mut cursor = slot.lock().unwrap_or_else(PoisonError::into_inner);
        let attached = std::mem::replace(
            &mut *cursor,
            sace_sgp::sgp_session::SessionCursor::new(SGP_MAX_WARNINGS),
        );
        server.put_warning_cursor(session_key, attached);
        let out = call(server);
        if let Some(detached) = server.take_warning_cursor(session_key) {
            *cursor = detached;
        }
        out
    }

    /// An idle reader server for one pooled read (a new one when every reader is busy).
    fn checkout_reader(&self) -> SgpServer {
        let idle = self
            .readers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop();
        idle.unwrap_or_else(|| {
            sgp_server(
                &self.clock,
                self.repo_root.as_ref(),
                self.tx_warn_threshold,
                &self.dep_cache,
                &self.branch_audit,
            )
            .with_scratch_gc(self.scratch_gc.clone())
        })
    }

    /// Idle reader servers right now (never above [`SGP_MAX_IDLE_READERS`]).
    pub fn idle_readers(&self) -> usize {
        self.readers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// The dependency-index cache shared by this runtime's stateful server and every reader.
    pub fn dep_cache(&self) -> &SharedDepCache {
        &self.dep_cache
    }

    /// `true` when every idle reader AND the stateful server share [`Self::dep_cache`].
    pub fn readers_share_dep_cache(&self) -> bool {
        let shared = |server: &SgpServer| server.dep_cache().ptr_eq(&self.dep_cache);
        shared(&self.lock().server)
            && self
                .readers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .all(shared)
    }

    /// The repo's `export_git` slot (one export at a time per repo; see `export_slot`).
    fn export_slot(&self) -> MutexGuard<'_, ()> {
        // Guards no data: a panicked holder leaves nothing inconsistent.
        self.export_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Snapshot of recorded branch audit metadata (`create_branch`, #367).
    /// Acquires only the dedicated `branch_audit` map mutex so `/status` never contends with the
    /// runtime lock.
    pub fn branch_audit_snapshot(&self) -> BTreeMap<String, sace_model::BranchAuditRecord> {
        self.branch_audit
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Return `reader` to the idle pool (dropped beyond `SGP_MAX_IDLE_READERS`).
    fn return_reader(&self, reader: SgpServer) {
        let mut idle = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        if idle.len() < SGP_MAX_IDLE_READERS {
            idle.push(reader);
        }
    }
}

/// Advisory-only state, published after a durable begin or stage has succeeded.
struct TxPresence {
    session_tag: String,
    branch: String,
    intent: Option<String>,
    symbol_ids: BTreeSet<String>,
    containers: BTreeSet<String>,
}

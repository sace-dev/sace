//! Hosted `run_tests { queue_on_busy: true }` (Model `test_gate.qnt`): a staged tx's test
//! waits in this repo's FIFO instead of failing on a busy lane, and its commit is gated on a
//! passing result for exactly the staged revision and base snapshot.
//!
//! - The queue is owned by the [`crate::registry::RepoHandle`] (no process-global map) and
//!   dropped with it.
//! - The fail-closed gate is a row of the repo DB's `tx_test_gates`, written before the job
//!   is acknowledged and deleted in the same `SQLite` transaction that closes the tx: a
//!   restart loses the in-memory result but never the gate.
//! - ONE dispatcher thread per busy repo starts waiting jobs in FIFO order as capacity
//!   frees up. It sleeps on the lane scheduler's [`crate::scheduler::CapacitySignal`]
//!   (raised by every released test slot, budget permit, pressure change and enqueue), never
//!   on a polling timer, and runs each admitted job on a scoped thread that holds its slot.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use sace_engine::{Clock, ObjectStore};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};

/// Jobs of one repo waiting for capacity at once; more get `test_queue_full`.
const MAX_WAITING: usize = 64;

const MAX_PENDING_AGE: Duration = Duration::from_mins(15);
const MAX_RESULT_AGE: Duration = Duration::from_mins(15);
const MAX_WAIT_MS: u64 = 20_000;

#[expect(
    clippy::disallowed_methods,
    reason = "operational test-queue timeouts only; never used for engine decisions or snapshot IDs"
)]
fn monotonic_now() -> Instant {
    Instant::now()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Status {
    Queued,
    Running,
    Passed,
    Failed,
    Stale,
    Expired,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Stale => "stale",
            Self::Expired => "expired",
        }
    }

    fn pending(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }
}

#[derive(Clone, Debug)]
pub(super) struct JobKey {
    pub(super) id: String,
    pub(super) tx_id: u64,
    pub(super) revision: String,
    pub(super) owner: String,
    pub(super) request: String,
    created: Instant,
}

#[derive(Debug)]
struct Job {
    key: JobKey,
    status: Status,
    test: Option<Value>,
    updated: Instant,
}

impl Job {
    fn expired(&self) -> bool {
        self.expired_at(monotonic_now())
    }

    fn expired_at(&self, now: Instant) -> bool {
        match self.status {
            Status::Queued => now.saturating_duration_since(self.key.created) >= MAX_PENDING_AGE,
            Status::Running => false,
            _ => now.saturating_duration_since(self.updated) >= MAX_RESULT_AGE,
        }
    }

    fn result(&self) -> Value {
        let mut result = json!({
            "status": self.status.name(),
            "job_id": self.key.id,
            "tx_id": self.key.tx_id,
        });
        if let Some(test) = &self.test {
            if let Some(snapshot) = test.get("snapshot_id") {
                result["snapshot_id"] = snapshot.clone();
            }
            result["test"] = test.clone();
        }
        result
    }
}

/// A registered job waiting in the FIFO for a test slot and an admission permit.
#[derive(Debug)]
struct Waiting {
    key: JobKey,
    args: Value,
    class: crate::scheduler::TestClass,
    is_cargo: bool,
    queued_at: Instant,
}

#[derive(Debug, Default)]
struct State {
    next_id: u64,
    jobs_by_tx: BTreeMap<u64, Job>,
    /// FIFO of registered jobs not yet started.
    waiting: VecDeque<Waiting>,
    /// A dispatcher thread is alive and will look at `waiting` again.
    dispatching: bool,
    /// The latest pass/fail of each suite / command per tx (the per-check commit gate).
    outcomes: outcomes::Outcomes,
}

/// A passing queued test a commit may rely on: the job and the snapshot it tested, which
/// becomes the commit's [`crate::compiler_pool::CommitPreconditions`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GatePass {
    pub(crate) job_id: String,
    pub(crate) tested_snapshot: String,
    pub(crate) tested_impact: Option<crate::TestedImpact>,
}

/// One repo's queued test jobs plus its durable gates (`tx_test_gates` in the repo DB).
#[derive(Debug)]
pub(crate) struct Queue {
    state: Mutex<State>,
    changed: Condvar,
    gates: Arc<SqliteStore>,
}

impl Queue {
    /// A queue whose gates live in `gates` (the repo DB's durable-tx connection).
    pub(crate) fn new(gates: Arc<SqliteStore>) -> Self {
        Self {
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
            gates,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `true` while `tx_id` holds a durable gate. An unreadable gate table counts as gated
    /// (fail closed): the commit then needs a fresh passing test.
    pub(super) fn has_gate(&self, tx_id: u64) -> bool {
        self.gates
            .get_tx_test_gate(tx_id)
            .map_or(true, |gate| gate.is_some())
    }

    pub(super) fn existing(
        &self,
        tx_id: u64,
        owner: &str,
        revision: &str,
        request: &str,
    ) -> Option<Value> {
        let state = self.lock();
        let job = state.jobs_by_tx.get(&tx_id)?;
        (job.key.owner == owner
            && job.key.revision == revision
            && job.key.request == request
            && job.status.pending()
            && !job.expired())
        .then(|| job.result())
    }

    /// Register a job for `tx_id`'s staged `revision` on `base_snapshot`. The durable gate
    /// is written BEFORE the job is acknowledged: a process restart loses its in-flight
    /// work, but a recovered durable tx can never land it untested.
    pub(super) fn register(
        &self,
        tx_id: u64,
        owner: &str,
        revision: String,
        base_snapshot: &str,
        request: String,
        tested_impact: Option<&crate::TestedImpact>,
    ) -> Result<JobKey, sace_engine::StoreError> {
        let mut state = self.lock();
        let scope = tested_impact
            .map(serde_json::to_string)
            .transpose()
            .map_err(|error| sace_engine::StoreError::Backend(error.to_string()))?;
        self.gates
            .set_scoped_tx_test_gate(tx_id, base_snapshot, scope.as_deref())?;
        state.jobs_by_tx.retain(|_, job| !job.expired());
        state.next_id += 1;
        let id = sace_model::content_hash(&(
            tx_id,
            owner,
            state.next_id,
            sace_sgp::SystemClock.now_ms(),
        ));
        let key = JobKey {
            id,
            tx_id,
            revision,
            owner: owner.to_owned(),
            request,
            created: monotonic_now(),
        };
        state.waiting.retain(|waiting| waiting.key.tx_id != tx_id);
        state.jobs_by_tx.insert(
            tx_id,
            Job {
                key: key.clone(),
                status: Status::Queued,
                test: None,
                updated: monotonic_now(),
            },
        );
        self.changed.notify_all();
        Ok(key)
    }

    pub(super) fn update(&self, key: &JobKey, status: Status, result: Option<Value>) {
        let mut state = self.lock();
        if let Some(job) = state.jobs_by_tx.get_mut(&key.tx_id)
            && job.key.id == key.id
        {
            job.status = status;
            job.test = result;
            job.updated = monotonic_now();
            self.changed.notify_all();
        }
    }

    fn start(&self, key: &JobKey) -> bool {
        let mut state = self.lock();
        let Some(job) = state.jobs_by_tx.get_mut(&key.tx_id) else {
            return false;
        };
        if job.key.id != key.id || job.status != Status::Queued {
            return false;
        }
        let expired = job.expired();
        job.status = if expired {
            Status::Expired
        } else {
            Status::Running
        };
        job.updated = monotonic_now();
        self.changed.notify_all();
        !expired
    }

    pub(super) fn is_current(&self, key: &JobKey) -> bool {
        Self::current(&self.lock(), key)
    }

    fn current(state: &State, key: &JobKey) -> bool {
        state
            .jobs_by_tx
            .get(&key.tx_id)
            .is_some_and(|job| job.key.id == key.id && job.status.pending() && !job.expired())
    }

    pub(super) fn status(&self, owner: &str, id: &str, wait_ms: u64) -> Option<Value> {
        let deadline = monotonic_now() + Duration::from_millis(wait_ms.min(MAX_WAIT_MS));
        let mut state = self.lock();
        loop {
            let job = state
                .jobs_by_tx
                .values()
                .find(|job| job.key.id == id && job.key.owner == owner)?;
            let now = monotonic_now();
            if job.expired() {
                return Some(json!({"status":"expired", "job_id":id, "tx_id":job.key.tx_id}));
            }
            if !job.status.pending() || now >= deadline {
                return Some(job.result());
            }
            state = self
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// May `tx_id` (staged `revision` on `base_snapshot`) commit? `Ok(None)`: ungated.
    /// `Ok(Some(pass))`: gated and its passing test covers exactly this revision and base;
    /// Phase 2 checks the tested base and any certified disjoint ancestry under the commit lock.
    /// `Err`: a `test_pending` / `test_stale` / `test_gate_failed` refusal, the latter also
    /// whenever the latest run of ANY suite / command on `revision` failed (ungated or not).
    pub(super) fn commit_gate(
        &self,
        tx_id: u64,
        revision: &str,
        base_snapshot: &str,
    ) -> Result<Option<GatePass>, Value> {
        let state = self.lock();
        // @sace-calls check
        state.outcomes.check(tx_id, revision)?;
        let gate = self.gates.get_scoped_tx_test_gate(tx_id).map_err(|error| {
            json!({
                "code":"test_gate_failed", "tx_id":tx_id, "tx_alive":true,
                "error":format!("Could not read the test gate: {error}")
            })
        })?;
        let job = match (state.jobs_by_tx.get(&tx_id), &gate) {
            (Some(job), _) => job,
            (None, Some(_)) => {
                return Err(json!({
                    "code":"test_stale", "tx_id":tx_id, "tx_alive":true,
                    "error":"The queued test result expired or the server restarted. Re-run the test before committing."
                }));
            }
            (None, None) => return Ok(None),
        };
        let code = if job.key.revision != revision || job.expired() {
            "test_stale"
        } else if job.status.pending() {
            "test_pending"
        } else if job.status == Status::Passed {
            match gate {
                Some((tested_snapshot, scope)) if tested_snapshot == base_snapshot => {
                    return Ok(Some(GatePass {
                        job_id: job.key.id.clone(),
                        tested_snapshot,
                        tested_impact: scope
                            .as_deref()
                            .and_then(|scope| serde_json::from_str(scope).ok()),
                    }));
                }
                // A gate for another base (or none left): fail closed.
                _ => "test_stale",
            }
        } else if job.status == Status::Stale || job.status == Status::Expired {
            "test_stale"
        } else {
            "test_gate_failed"
        };
        Err(json!({
            "code": code, "job_id":job.key.id, "tx_id":tx_id, "tx_alive":true,
            "error":"The staged transaction needs a passing test result for its current revision."
        }))
    }

    /// `tx_id` ended (commit, abort, expiry): forget its job and clear its gate.
    pub(super) fn close(&self, tx_id: u64) {
        let mut state = self.lock();
        state.jobs_by_tx.remove(&tx_id);
        // @sace-calls forget
        state.outcomes.forget(tx_id);
        state.waiting.retain(|waiting| waiting.key.tx_id != tx_id);
        if let Err(error) = self.gates.clear_tx_test_gate(tx_id) {
            // Fail closed: a leftover gate only ever refuses a commit, and the tx row's
            // close (or the next repo open) prunes it.
            eprintln!("sace-server: clearing the test gate of tx {tx_id} failed: {error}");
        }
        self.changed.notify_all();
    }

    /// `false` once [`MAX_WAITING`] jobs wait for capacity.
    fn has_room(&self) -> bool {
        self.lock().waiting.len() < MAX_WAITING
    }

    /// Append `waiting` to the FIFO; `None` when [`MAX_WAITING`] jobs already wait.
    /// `Some(true)` when the caller must start a dispatcher (none is alive).
    fn enqueue(&self, waiting: Waiting) -> Option<bool> {
        let mut state = self.lock();
        if state.waiting.len() >= MAX_WAITING {
            return None;
        }
        state.waiting.push_back(waiting);
        let start = !state.dispatching;
        state.dispatching = true;
        Some(start)
    }

    /// Drop waiting jobs that no longer cover their tx (expired, superseded, closed),
    /// marking expired ones. Returns the FIFO's jobs in order, or `None` (and retires the
    /// dispatcher) once nothing waits and nothing runs.
    fn plan(&self, running: usize) -> Option<Vec<(JobKey, bool, crate::scheduler::TestClass)>> {
        let mut guard = self.lock();
        let state = &mut *guard;
        let mut expired = Vec::new();
        let jobs = &mut state.jobs_by_tx;
        state.waiting.retain(|waiting| {
            let Some(job) = jobs.get_mut(&waiting.key.tx_id) else {
                return false;
            };
            if job.key.id != waiting.key.id || job.status != Status::Queued {
                return false;
            }
            if job.expired() {
                job.status = Status::Expired;
                job.updated = monotonic_now();
                expired.push(waiting.key.id.clone());
                return false;
            }
            true
        });
        if !expired.is_empty() {
            self.changed.notify_all();
        }
        if state.waiting.is_empty() && running == 0 {
            state.dispatching = false;
            return None;
        }
        Some(
            state
                .waiting
                .iter()
                .map(|waiting| (waiting.key.clone(), waiting.is_cargo, waiting.class))
                .collect(),
        )
    }

    /// Remove job `key` from the FIFO for starting; `None` when it is no longer waiting.
    fn take_waiting(&self, key: &JobKey) -> Option<Waiting> {
        let mut state = self.lock();
        let index = state
            .waiting
            .iter()
            .position(|waiting| waiting.key.id == key.id)?;
        state.waiting.remove(index)
    }

    /// Expire every waiting job (the server is shutting down).
    fn expire_waiting(&self) {
        let mut state = self.lock();
        let keys: Vec<JobKey> = state.waiting.drain(..).map(|w| w.key).collect();
        for key in keys {
            if let Some(job) = state.jobs_by_tx.get_mut(&key.tx_id)
                && job.key.id == key.id
            {
                job.status = Status::Expired;
                job.updated = monotonic_now();
            }
        }
        self.changed.notify_all();
    }

    /// How long the dispatcher may sleep without a capacity event: until the oldest
    /// waiting job would expire (so it is reported `expired` on time).
    fn idle_timeout(&self) -> Duration {
        let now = monotonic_now();
        self.lock()
            .waiting
            .iter()
            .map(|waiting| (waiting.key.created + MAX_PENDING_AGE).saturating_duration_since(now))
            .min()
            .unwrap_or(MAX_PENDING_AGE)
            .max(Duration::from_millis(1))
    }
}

/// A free slot of the lane `is_cargo` selects, when one is free right now.
fn try_test_slot(
    handle: &crate::registry::RepoHandle,
    is_cargo: bool,
) -> Option<super::WarmTestSlot<'_>> {
    let runtime = handle.sgp();
    let pool = if is_cargo {
        &runtime.cargo_slots
    } else {
        &runtime.other_slots
    };
    let index = pool.free_slots().pop_first()?;
    let lease = super::TestSlot { pool, index };
    Some(super::warm_test_slot(
        runtime.repo_root.as_deref(),
        handle.repo_id(),
        is_cargo,
        lease,
    ))
}

/// The dispatcher of `handle`'s FIFO: starts every waiting job capacity admits, in order,
/// then sleeps on the capacity signal until something is released (or the oldest waiting
/// job is due to expire). Exits once nothing waits and nothing runs.
fn dispatch(handle: &crate::registry::RepoHandle) {
    let queue = handle.test_queue();
    let runtime = handle.sgp();
    let signal = Arc::clone(runtime.scheduler().capacity_signal());
    let running = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        loop {
            // Read the generation BEFORE probing: a release in between is never lost.
            let seen = signal.generation();
            let Some(fifo) = queue.plan(running.load(Ordering::Acquire)) else {
                return;
            };
            for (key, is_cargo, class) in fifo {
                let Some(reservation) = runtime.reserve_test_target() else {
                    queue.expire_waiting();
                    break;
                };
                let pool = if is_cargo {
                    &runtime.cargo_slots
                } else {
                    &runtime.other_slots
                };
                // Probe without side effects first, so a lane that cannot run never takes
                // (and re-releases, re-signalling) the other resource.
                if pool.available() == 0 {
                    continue;
                }
                let Some(permit) =
                    crate::scheduler::try_admit_queued_test(runtime.scheduler(), class)
                else {
                    continue;
                };
                let Some(slot) = try_test_slot(handle, is_cargo) else {
                    continue;
                };
                let Some(waiting) = queue.take_waiting(&key) else {
                    continue;
                };
                super::log_wait(handle.repo_id(), "test_lane_queue", waiting.queued_at);
                let args = waiting.args;
                running.fetch_add(1, Ordering::AcqRel);
                let (running, signal, failed_key) = (&running, &signal, key.clone());
                let spawned = std::thread::Builder::new()
                    .name("sace-test-run".into())
                    .spawn_scoped(scope, move || {
                        let _reservation = reservation;
                        let _permit = permit;
                        let _ = run(handle, queue, &args, &key, slot);
                        running.fetch_sub(1, Ordering::AcqRel);
                        signal.notify();
                    });
                if spawned.is_err() {
                    running.fetch_sub(1, Ordering::AcqRel);
                    queue.update(&failed_key, Status::Expired, None);
                }
            }
            signal.wait_past(seen, queue.idle_timeout());
        }
    });
}

/// Hand `waiting` to the FIFO, starting a dispatcher when none is alive.
fn enqueue(handle: &Arc<crate::registry::RepoHandle>, waiting: Waiting) -> Result<(), JobKey> {
    let queue = handle.test_queue();
    let key = waiting.key.clone();
    match queue.enqueue(waiting) {
        None => return Err(key),
        Some(false) => {}
        Some(true) => {
            let retained = Arc::clone(handle);
            let spawned = std::thread::Builder::new()
                .name("sace-test-queue".into())
                .spawn(move || dispatch(&retained));
            if spawned.is_err() {
                queue.lock().dispatching = false;
                queue.take_waiting(&key);
                return Err(key);
            }
        }
    }
    // Wake a sleeping dispatcher: the new job may fit capacity that is already free.
    handle.sgp().scheduler().capacity_signal().notify();
    Ok(())
}

fn run(
    handle: &crate::registry::RepoHandle,
    queue: &Queue,
    args: &Value,
    key: &JobKey,
    slot: super::WarmTestSlot<'_>,
) -> sace_sgp::ToolResponse {
    let runtime = handle.sgp();
    if !queue.start(key) {
        return sace_sgp::ToolResponse {
            ok: false,
            warnings: sace_engine::WarningDelivery::default(),
            result: json!({
                "code":"test_stale", "job_id":key.id, "tx_id":key.tx_id, "tx_alive":true,
                "error":"This test job no longer covers the staged transaction."
            }),
        };
    }
    // This worker may start after a short lease expired. Check it before locking
    // the runtime or store to prepare the command.
    if let Err(refused) = handle.lease_check(&Value::Null, key.tx_id) {
        let code = if refused["error"]["code"].as_i64() == Some(super::rpc_code::LEASE_EXPIRED) {
            "lease_expired"
        } else {
            "test_gate_failed"
        };
        let result = json!({
            "code": code,
            "job_id": key.id,
            "tx_id": key.tx_id,
            "error": refused["error"]["message"].as_str().unwrap_or("Could not verify the test transaction lease."),
        });
        queue.update(key, Status::Expired, Some(result.clone()));
        return sace_sgp::ToolResponse {
            ok: false,
            warnings: sace_engine::WarningDelivery::default(),
            result,
        };
    }
    let pending = {
        let mut inner = runtime.lock();
        let mut store = runtime.store_lock();
        let tx = inner.server.commit_engine().active_tx(key.tx_id);
        if !queue.is_current(key)
            || inner.committing.contains(&key.tx_id)
            || inner.mutating.contains(&key.tx_id)
            || tx.is_none_or(|tx| {
                sace_model::content_hash(tx) != key.revision
                    || store.get_ref(&tx.target_ref).ok().as_ref() != Some(&tx.base_commit)
            })
        {
            queue.update(key, Status::Stale, None);
            return sace_sgp::ToolResponse {
                ok: false,
                warnings: sace_engine::WarningDelivery::default(),
                result: json!({
                    "code":"test_stale", "job_id":key.id, "tx_id":key.tx_id, "tx_alive":true,
                    "error":"The transaction or its branch changed before testing; rebase and re-run the test."
                }),
            };
        }
        runtime.with_session_cursor(&mut inner.server, &key.owner, |server| {
            server.begin_run_tests(&mut *store, handle.adapter().as_ref(), &key.owner, args)
        })
    };
    let cache_key = pending.cache_key().map(str::to_owned);
    let response = if pending.is_cache_hit() {
        pending.finish(handle.adapter().as_ref())
    } else {
        super::finish_warm_test(handle, pending, &slot)
    };
    drop(slot);
    if response.ok
        && let Some(cache_key) = cache_key
    {
        sace_sgp::test_runner::TestCacheCodec::store_json_result(
            &mut *runtime.store_lock(),
            &cache_key,
            &response.result,
            sace_sgp::SystemClock.now_ms(),
        );
    }
    let status = if response.ok && response.result["passed"] == true {
        Status::Passed
    } else {
        Status::Failed
    };
    // @sace-calls record_outcome
    queue.record_outcome(key.tx_id, &key.revision, args, status == Status::Passed);
    queue.update(key, status, Some(response.result.clone()));
    response
}

fn finish_and_cache_immediate(
    handle: &crate::registry::RepoHandle,
    call: &super::ToolCall<'_>,
    tx_id: u64,
    revision: &str,
    pending: sace_sgp::test_runner::RunTestsCall,
    slot: Option<&super::WarmTestSlot<'_>>,
) -> Value {
    if let Err(refusal) = handle.lease_check(&call.id, tx_id) {
        return refusal;
    }
    let cache_key = pending.cache_key().map(str::to_owned);
    let response = match slot {
        Some(slot) if !pending.is_cache_hit() => super::finish_warm_test(handle, pending, slot),
        _ => pending.finish(handle.adapter().as_ref()),
    };
    handle.test_queue().record_outcome(
        tx_id,
        revision,
        call.args,
        response.ok && response.result["passed"] == true,
    );
    if response.ok
        && let Some(key) = cache_key
    {
        sace_sgp::test_runner::TestCacheCodec::store_json_result(
            &mut *handle.sgp().store_lock(),
            &key,
            &response.result,
            sace_sgp::SystemClock.now_ms(),
        );
    }
    reply(call, response)
}

// @sace-calls finish_and_cache_immediate
pub(super) fn schedule(
    handle: &Arc<crate::registry::RepoHandle>,
    session: &str,
    call: &super::ToolCall<'_>,
    tx_id: u64,
) -> Value {
    let runtime = handle.sgp();
    let Some(target_reservation) = runtime.reserve_test_target() else {
        return super::tool_reply(
            call.id.clone(),
            false,
            super::no_warnings(),
            json!({ "error": "server is shutting down" }),
        );
    };
    let queue = handle.test_queue();
    let request = sace_model::content_hash(call.args);
    let (key, immediate, class, is_cargo) = {
        // Keep planning, the staged revision, and gate registration on the same
        // transaction view. Pending jobs only retain their arguments and revision.
        let mut inner = runtime.lock();
        if inner.committing.contains(&tx_id) || inner.mutating.contains(&tx_id) {
            return super::tx_busy_error(call.id.clone(), tx_id);
        }
        let Some(tx) = inner.server.commit_engine().active_tx(tx_id) else {
            return super::tool_reply(
                call.id.clone(),
                false,
                super::no_warnings(),
                json!({"code":"test_stale", "error":"The staged transaction is no longer open."}),
            );
        };
        let tx = tx.clone();
        let revision = sace_model::content_hash(&tx);
        let base_snapshot = tx.base_snapshot_id.clone();
        if let Some(job) = queue.existing(tx_id, session, &revision, &request) {
            return super::tool_reply(call.id.clone(), true, super::no_warnings(), job);
        }
        let has_gate = queue.has_gate(tx_id);
        let (pending, immediate, class, is_cargo, cache_hit) = {
            let mut store = runtime.store_lock();
            runtime.with_session_cursor(&mut inner.server, session, |server| {
                let cursor = server.take_warning_cursor(session);
                if let Some(cursor) = &cursor {
                    server.put_warning_cursor(session, cursor.clone());
                }
                let pending = server.begin_run_tests(
                    &mut *store,
                    handle.adapter().as_ref(),
                    session,
                    call.args,
                );
                let cache_hit = pending.is_cache_hit();
                let is_cargo = super::planned_run_is_cargo(&pending);
                let class = runtime.scheduler().run_tests_class(call.args, is_cargo);
                let immediate = (!cache_hit)
                    .then(|| crate::scheduler::try_admit_queued_test(runtime.scheduler(), class))
                    .flatten()
                    .and_then(|permit| Some((permit, try_test_slot(handle, is_cargo)?)));
                if !cache_hit
                    && (has_gate || immediate.is_none())
                    && let Some(cursor) = cursor
                {
                    server.put_warning_cursor(session, cursor);
                }
                (pending, immediate, class, is_cargo, cache_hit)
            })
        };
        if !has_gate && (cache_hit || immediate.is_some()) {
            drop(inner);
            let slot = immediate.as_ref().map(|(_, s)| s);
            return finish_and_cache_immediate(handle, call, tx_id, &revision, pending, slot);
        }
        if !cache_hit && immediate.is_none() && !queue.has_room() {
            return queue_full(call, tx_id);
        }
        let tested_impact = {
            let store = runtime.store_lock();
            let words: Vec<_> = pending.command_words().collect();
            let explicit_command = call.args.get("command").is_some()
                && call.args.get("commands").is_none()
                && call.args.get("suite").is_none();
            explicit_command
                .then(|| crate::TestedImpact::capture(&*store, &tx))
                .flatten()
                .filter(|impact| impact.covers_command(&*store, &base_snapshot, &words))
        };
        let key = match queue.register(
            tx_id,
            session,
            revision,
            &base_snapshot,
            request,
            tested_impact.as_ref(),
        ) {
            Ok(key) => key,
            Err(error) => {
                return super::tool_reply(
                    call.id.clone(),
                    false,
                    super::no_warnings(),
                    json!({
                        "code":"test_gate_failed", "tx_id":tx_id, "tx_alive":true,
                        "error":format!("Could not record the test gate: {error}")
                    }),
                );
            }
        };
        if cache_hit {
            drop(inner);
            if let Err(refusal) = handle.lease_check(&call.id, tx_id) {
                return refusal;
            }
            let response = pending.finish(handle.adapter().as_ref());
            queue.record_outcome(tx_id, &key.revision, call.args, true);
            queue.update(&key, Status::Passed, Some(response.result.clone()));
            return reply(call, response);
        }
        (key, immediate, class, is_cargo)
    };
    if let Some((_permit, slot)) = immediate {
        return reply(call, run(handle, queue, call.args, &key, slot));
    }
    drop(target_reservation);
    let job_id = key.id.clone();
    let waiting = Waiting {
        key,
        args: call.args.clone(),
        class,
        is_cargo,
        queued_at: monotonic_now(),
    };
    if let Err(key) = enqueue(handle, waiting) {
        queue.update(&key, Status::Expired, None);
        return queue_full(call, tx_id);
    }
    super::tool_reply(
        call.id.clone(),
        true,
        super::no_warnings(),
        json!({"status":"queued", "job_id":job_id, "tx_id":tx_id}),
    )
}

fn reply(call: &super::ToolCall<'_>, response: sace_sgp::ToolResponse) -> Value {
    let warnings =
        serde_json::to_value(&response.warnings).unwrap_or_else(|_| super::no_warnings());
    super::tool_reply(call.id.clone(), response.ok, warnings, response.result)
}

fn queue_full(call: &super::ToolCall<'_>, tx_id: u64) -> Value {
    super::tool_reply(
        call.id.clone(),
        false,
        super::no_warnings(),
        json!({
            "code":"test_queue_full", "tx_id":tx_id, "tx_alive":true, "retry_after_ms":1000,
            "error":"The server's pending test queue is full; the staged transaction is retained."
        }),
    )
}

pub(super) fn status(
    handle: &crate::registry::RepoHandle,
    session: &str,
    call: &super::ToolCall<'_>,
) -> Value {
    let id = call.args["job_id"].as_str().unwrap_or_default();
    let wait_ms = call.args["wait_ms"].as_u64().unwrap_or_default();
    let queue = handle.test_queue();
    match queue.status(session, id, wait_ms) {
        Some(status) => super::tool_reply(call.id.clone(), true, super::no_warnings(), status),
        None => super::tool_reply(
            call.id.clone(),
            false,
            super::no_warnings(),
            json!({
                "code":"test_job_not_found", "error":"No queued test with that ID belongs to this SGP session."
            }),
        ),
    }
}

mod outcomes;

#[cfg(test)]
mod tests;

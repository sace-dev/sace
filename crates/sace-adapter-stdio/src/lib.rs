//! Generic language-agnostic stdio JSON-RPC `LanguageAdapter` client (SACE v3 §3).
//!
//! Spawns any external language adapter sidecar (TypeScript, Go, Python, Java, Rust, etc.)
//! over stdin/stdout so `sace-engine` stays 100% language-agnostic.
//!
//! The sidecar is SUPERVISED (issue #100, `models/remote_worker_pool.qnt`,
//! `proofs/SACE/RemoteWorkerPool.lean`): a broken pipe, unexpected EOF, read error or garbled
//! reply retires the child (reaped), and a fresh one is spawned from the same command line at
//! `generation + 1` with a bounded exponential backoff, so the slot never wedges on `Broken pipe`.
//! Replies are only ever read from the CURRENT generation's pipe (generation fence). Pure,
//! idempotent AST calls are retried once on the fresh generation; `validate_scoped` never is: it
//! fails closed with an `Error` diagnostic naming the crash.
//!
//! Each child's stdout is drained by a dedicated reader thread into a channel, so a bounded
//! call (the startup `validation_auxiliary_files` probe, issue #167) can give up after a
//! deadline: a sidecar that stalls with its stdout open is killed and reaped instead of wedging
//! repository startup forever.

mod adapter;
pub mod conventions;
mod process;

use self::process::{
    CallError, ProcessPipe, RESPAWN_ATTEMPTS, RpcRequest, RpcResponse, SpawnConfig, Supervised,
    respawn_backoff, retry_safe,
};
use sace_engine::SoundnessMode;
#[cfg(all(test, unix))]
use sace_engine::{InMemoryParseError, LanguageAdapter};
use sace_model::{ContainerId, Snapshot, SymbolId, SymbolVersion};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

/// Last state observed by a stdio supervisor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum StdioHealthState {
    Sleeping,
    Healthy,
    Respawning,
    Unavailable,
}

impl StdioHealthState {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Sleeping => "sleeping",
            Self::Healthy => "healthy",
            Self::Respawning => "respawning",
            Self::Unavailable => "unavailable",
        }
    }
}

/// A nonblocking view of one stdio adapter's last observed supervisor state.
#[derive(Clone, Debug)]
pub struct StdioHealth(std::sync::Arc<std::sync::atomic::AtomicU8>);

impl StdioHealth {
    fn new() -> Self {
        Self(std::sync::Arc::new(std::sync::atomic::AtomicU8::new(
            StdioHealthState::Sleeping as u8,
        )))
    }

    fn set(&self, state: StdioHealthState) {
        self.0.store(state as u8, Ordering::Release);
    }

    /// Read health without locking or sending an RPC to a busy worker.
    pub fn status(&self) -> StdioHealthState {
        match self.0.load(Ordering::Acquire) {
            value if value == StdioHealthState::Sleeping as u8 => StdioHealthState::Sleeping,
            value if value == StdioHealthState::Healthy as u8 => StdioHealthState::Healthy,
            value if value == StdioHealthState::Respawning as u8 => StdioHealthState::Respawning,
            _ => StdioHealthState::Unavailable,
        }
    }
}

/// Default deadline of the startup `validation_auxiliary_files` probe (issue #167): long enough
/// for a cold sidecar to answer, short enough that a stalled one never wedges repository startup.
/// Override per adapter with [`StdioAdapter::with_probe_timeout`].
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Environment variable bounding every [`RpcTimeoutClass::Fast`] sidecar RPC (AST and query
/// work), in milliseconds (#281, #296); `0` disables the bound. Unset or unparsable means
/// [`DEFAULT_RPC_TIMEOUT`]. A value explicitly set above [`DEFAULT_LONG_RPC_TIMEOUT`] also
/// raises the [`RpcTimeoutClass::Long`] bound when [`LONG_RPC_TIMEOUT_ENV`] is unset.
pub const RPC_TIMEOUT_ENV: &str = "SACE_ADAPTER_RPC_TIMEOUT_MS";

/// Default bound of a [`RpcTimeoutClass::Fast`] sidecar RPC (#281, #296): a hung sidecar used
/// to wedge its worker slot, and every request queued behind it, forever. A call that misses it
/// kills and reaps the worker and fails closed; the NEXT call respawns a fresh one.
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_mins(1);

/// Environment variable bounding every [`RpcTimeoutClass::Long`] sidecar RPC (whole-repo
/// imports, scoped validation, move planning), in milliseconds (#296); `0` disables the bound.
/// Unset or unparsable means [`DEFAULT_LONG_RPC_TIMEOUT`], or a larger explicit
/// [`RPC_TIMEOUT_ENV`] (whose `0` leaves these unbounded too).
pub const LONG_RPC_TIMEOUT_ENV: &str = "SACE_ADAPTER_LONG_RPC_TIMEOUT_MS";

/// Default bound of a [`RpcTimeoutClass::Long`] sidecar RPC (#296): a cold `import_repo` or a
/// cold-build `validate_scoped` on a large monorepo legitimately runs for minutes, and the
/// fast-RPC bound used to kill it mid-build.
pub const DEFAULT_LONG_RPC_TIMEOUT: Duration = Duration::from_mins(10);

/// Which deadline bounds a sidecar RPC (#296). Startup probes keep their own, shorter bound
/// ([`DEFAULT_PROBE_TIMEOUT`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcTimeoutClass {
    /// AST and query work on a few symbols or files (`analyze_symbol`, `project_container`,
    /// `parse_in_memory`, `parse_symbol`, `impacted`, …): [`RPC_TIMEOUT_ENV`].
    Fast,
    /// Whole-repo or build-backed work that can legitimately take minutes (`import_repo`,
    /// `import_files`, `validate_scoped`, `plan_move_containers`): [`LONG_RPC_TIMEOUT_ENV`].
    Long,
}

impl RpcTimeoutClass {
    /// The class of sidecar method `method`; anything not known to be long is fast.
    pub fn of(method: &str) -> Self {
        match method {
            "import_repo" | "import_files" | "validate_scoped" | "plan_move_containers" => {
                Self::Long
            }
            _ => Self::Fast,
        }
    }
}

/// The [`RpcTimeoutClass::Fast`] bound for a raw [`RPC_TIMEOUT_ENV`] value (`None` = unbounded).
fn parse_rpc_timeout(raw: Option<&str>) -> Option<Duration> {
    match raw.map(str::trim).filter(|raw| !raw.is_empty()) {
        None => Some(DEFAULT_RPC_TIMEOUT),
        Some(raw) => match raw.parse::<u64>() {
            Ok(0) => None,
            Ok(ms) => Some(Duration::from_millis(ms)),
            Err(_) => Some(DEFAULT_RPC_TIMEOUT),
        },
    }
}

/// The [`RpcTimeoutClass::Long`] bound (`None` = unbounded) for raw [`LONG_RPC_TIMEOUT_ENV`]
/// (`long`) and [`RPC_TIMEOUT_ENV`] (`fast`) values. An explicit long value wins (`0` disables
/// it). Otherwise an explicit fast value never SHORTENS long calls: a larger one raises them,
/// `0` leaves them unbounded too, and anything else keeps [`DEFAULT_LONG_RPC_TIMEOUT`].
fn parse_long_rpc_timeout(long: Option<&str>, fast: Option<&str>) -> Option<Duration> {
    let explicit_ms = |raw: Option<&str>| {
        raw.map(str::trim)
            .filter(|raw| !raw.is_empty())
            .and_then(|raw| raw.parse::<u64>().ok())
    };
    match (explicit_ms(long), explicit_ms(fast)) {
        (Some(0), _) | (None, Some(0)) => None,
        (Some(ms), _) => Some(Duration::from_millis(ms)),
        (None, Some(ms)) => Some(Duration::from_millis(ms).max(DEFAULT_LONG_RPC_TIMEOUT)),
        (None, None) => Some(DEFAULT_LONG_RPC_TIMEOUT),
    }
}

/// Supervised subprocess JSON-RPC client implementing [`LanguageAdapter`] for any external
/// sidecar (see the crate docs for the respawn / generation-fence protocol).
pub struct StdioAdapter {
    language: String,
    mode: SoundnessMode,
    auxiliary_files: std::sync::Arc<std::sync::OnceLock<Vec<String>>>,
    declared_auxiliary_files: Vec<String>,
    /// Set once the sidecar answers `validation_referenced_paths` with `ok: false` (a sidecar
    /// without the method): it is never asked again.
    referenced_paths_unsupported: std::sync::atomic::AtomicBool,
    /// Set once the sidecar answers `parse_in_memory` as an unknown method (an older or other
    /// sidecar): it is never asked again and callers take the scratch-root `import_files` path.
    in_memory_parse_unsupported: std::sync::atomic::AtomicBool,
    config: SpawnConfig,
    state: Mutex<Supervised>,
    /// Lock-free mirror of `Supervised::generation` (readable while a call is in flight).
    generation: AtomicU64,
    /// Lock-free mirror of the live child's pid (`0` = no live child).
    child_pid: AtomicU32,
    /// Last use in process-local monotonic milliseconds, plus one (`0` = never started).
    last_used_ms: AtomicU64,
    health: StdioHealth,
    /// Deadline of the startup `validation_auxiliary_files` probe (issue #167).
    probe_timeout: Duration,
    /// Deadline of a [`RpcTimeoutClass::Fast`] RPC (#281; `None` = unbounded), from
    /// [`RPC_TIMEOUT_ENV`].
    rpc_timeout: Option<Duration>,
    /// Deadline of a [`RpcTimeoutClass::Long`] RPC (#296; `None` = unbounded), from
    /// [`LONG_RPC_TIMEOUT_ENV`].
    long_rpc_timeout: Option<Duration>,
}

impl std::fmt::Debug for StdioAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StdioAdapter")
            .field("language", &self.language)
            .field("mode", &self.mode)
            .field("generation", &self.generation())
            .field("child_pid", &self.child_pid())
            .finish_non_exhaustive()
    }
}

impl StdioAdapter {
    /// Spawn a language adapter sidecar command (e.g. `("node", &["adapters/ts/dist/index.js"])`).
    pub fn spawn(
        language: impl Into<String>,
        mode: SoundnessMode,
        program: &str,
        args: &[&str],
    ) -> Result<Self, String> {
        Self::spawn_with_env(language, mode, program, args, &[])
    }

    /// Spawn a language adapter sidecar command with additional environment variables. The
    /// command line is kept: every respawn starts an identical child.
    pub fn spawn_with_env(
        language: impl Into<String>,
        mode: SoundnessMode,
        program: &str,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> Result<Self, String> {
        let mut adapter = Self::lazy_with_env(language, mode, program, args, envs);
        let pipe = adapter.config.spawn_child(0)?;
        let pid = pipe.child.id();
        adapter.state = Mutex::new(Supervised {
            pipe: Some(pipe),
            generation: 0,
            started: true,
            crash_streak: 0,
        });
        adapter.child_pid.store(pid, Ordering::Release);
        adapter.record_use();
        adapter.health.set(StdioHealthState::Healthy);
        Ok(adapter)
    }

    /// Configure a sidecar without spawning it. The slot mutex serializes the first RPC and
    /// any later wake-up, so callers of a cold slot share one child.
    pub fn lazy_with_env(
        language: impl Into<String>,
        mode: SoundnessMode,
        program: &str,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> Self {
        let config = SpawnConfig {
            program: program.to_owned(),
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            envs: envs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        };
        let fast = std::env::var(RPC_TIMEOUT_ENV).ok();
        Self {
            language: language.into(),
            mode,
            auxiliary_files: std::sync::Arc::default(),
            declared_auxiliary_files: Vec::new(),
            referenced_paths_unsupported: std::sync::atomic::AtomicBool::new(false),
            in_memory_parse_unsupported: std::sync::atomic::AtomicBool::new(false),
            config,
            state: Mutex::new(Supervised {
                pipe: None,
                generation: 0,
                started: false,
                crash_streak: 0,
            }),
            generation: AtomicU64::new(0),
            child_pid: AtomicU32::new(0),
            last_used_ms: AtomicU64::new(0),
            health: StdioHealth::new(),
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
            rpc_timeout: parse_rpc_timeout(fast.as_deref()),
            long_rpc_timeout: parse_long_rpc_timeout(
                std::env::var(LONG_RPC_TIMEOUT_ENV).ok().as_deref(),
                fast.as_deref(),
            ),
        }
    }

    /// Reap an idle child using the same EOF grace period as normal shutdown. A busy slot
    /// is skipped. The next caller waits for reaping to finish before it can start a child.
    pub fn reap_idle(&self, ttl: Duration) -> bool {
        if ttl.is_zero() {
            return false;
        }
        let Ok(mut state) = self.state.try_lock() else {
            return false;
        };
        if state
            .pipe
            .as_ref()
            .is_none_or(|pipe| pipe.last_used.elapsed() < ttl)
        {
            return false;
        }
        drop(state.pipe.take());
        self.child_pid.store(0, Ordering::Release);
        self.health.set(StdioHealthState::Sleeping);
        true
    }

    /// Supply known inputs for a standard sidecar before its first RPC. Other slots for
    /// the same command can reuse the first slot's negotiated input list.
    #[must_use]
    pub fn with_auxiliary_discovery(mut self, declared: &[&str], first: Option<&Self>) -> Self {
        self.declared_auxiliary_files = declared.iter().map(ToString::to_string).collect();
        if let Some(first) = first {
            self.auxiliary_files = first.auxiliary_files.clone();
        }
        self
    }

    /// Bound the startup `validation_auxiliary_files` probe by `timeout` instead of
    /// [`DEFAULT_PROBE_TIMEOUT`] (issue #167): a sidecar that does not answer in time is killed
    /// and reaped, and the probe fails open to no auxiliary files.
    pub fn with_probe_timeout(mut self, timeout: Duration) -> Self {
        self.probe_timeout = timeout;
        self
    }

    /// Bound every [`RpcTimeoutClass::Fast`] RPC by `timeout` (`None` = unbounded) instead of the
    /// [`RPC_TIMEOUT_ENV`] / [`DEFAULT_RPC_TIMEOUT`] bound (#281, #296).
    #[must_use]
    pub fn with_rpc_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.rpc_timeout = timeout;
        self
    }

    /// Bound every [`RpcTimeoutClass::Long`] RPC by `timeout` (`None` = unbounded) instead of the
    /// [`LONG_RPC_TIMEOUT_ENV`] / [`DEFAULT_LONG_RPC_TIMEOUT`] bound (#296).
    #[must_use]
    pub fn with_long_rpc_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.long_rpc_timeout = timeout;
        self
    }

    /// Supervisor generation of the slot: `0` for the first child, `+1` per respawn. Never
    /// decreases; readable (lock-free) while a call is in flight.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Pid of the live child, `None` while the slot is dead (between a crash and its respawn).
    pub fn child_pid(&self) -> Option<u32> {
        let pid = self.child_pid.load(Ordering::Acquire);
        (pid != 0).then_some(pid)
    }

    /// Last use in process-local monotonic milliseconds, without taking the slot lock.
    pub fn last_used_ms(&self) -> Option<u64> {
        self.last_used_ms.load(Ordering::Acquire).checked_sub(1)
    }

    fn record_use(&self) {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        let elapsed = START.get_or_init(ProcessPipe::now).elapsed().as_millis();
        let millis = u64::try_from(elapsed).unwrap_or(u64::MAX);
        self.last_used_ms
            .store(millis.saturating_add(1), Ordering::Release);
    }

    /// Health observed by the supervisor, without running a probe.
    pub fn health(&self) -> StdioHealth {
        self.health.clone()
    }

    /// Lock the supervisor. A panic while the lock was held may have left a half-read reply on
    /// the pipe, so a poisoned lock retires its child (the next call respawns) instead of
    /// wedging the slot forever.
    fn lock_state(&self) -> MutexGuard<'_, Supervised> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                self.health.set(StdioHealthState::Unavailable);
                drop(guard.pipe.take());
                self.child_pid.store(0, Ordering::Release);
                self.state.clear_poison();
                guard
            }
        }
    }

    /// Reap the current child (if any) and spawn a fresh one at `generation + 1`, after the
    /// bounded backoff of the current crash streak. On failure the slot stays dead and the NEXT
    /// call tries again (no permanent wedge).
    fn respawn(&self, st: &mut Supervised) -> Result<(), String> {
        self.health.set(StdioHealthState::Respawning);
        // `ProcessPipe::drop` closes stdin, waits briefly, then kills and reaps the child.
        drop(st.pipe.take());
        self.child_pid.store(0, Ordering::Release);
        st.crash_streak = st.crash_streak.saturating_add(1);
        let mut last_error = String::new();
        for attempt in 0..RESPAWN_ATTEMPTS {
            let delay = respawn_backoff(st.crash_streak.saturating_sub(1).saturating_add(attempt));
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
            let generation = st.generation.saturating_add(u64::from(st.started));
            match self.config.spawn_child(generation) {
                Ok(pipe) => {
                    self.child_pid.store(pipe.child.id(), Ordering::Release);
                    st.pipe = Some(pipe);
                    st.generation = generation;
                    st.started = true;
                    self.generation.store(generation, Ordering::Release);
                    self.record_use();
                    self.health.set(StdioHealthState::Healthy);
                    return Ok(());
                }
                Err(e) => last_error = e,
            }
        }
        self.health.set(StdioHealthState::Unavailable);
        Err(last_error)
    }

    /// One JSON-RPC round trip on the CURRENT generation's pipe. `params` is serialized straight
    /// into the request line (never through an intermediate `serde_json::Value` tree, which
    /// re-allocated every body of a multi-megabyte snapshot) and written with a single
    /// `write_all`. Any failure after bytes may have reached the pipe is [`CallError::Crashed`]:
    /// the pipe can no longer be trusted to answer the NEXT request with its own reply. With a
    /// `deadline`, a missing reply is [`CallError::TimedOut`] instead of blocking forever.
    fn round_trip<P: Serialize>(
        st: &mut Supervised,
        method: &str,
        params: &P,
        deadline: Option<Duration>,
    ) -> Result<Value, CallError> {
        let current = st.generation;
        let pipe = st
            .pipe
            .as_mut()
            .ok_or_else(|| CallError::Crashed("adapter has no live child".into()))?;
        if pipe.generation != current {
            // Generation fence: never read a reply off a retired generation's pipe.
            return Err(CallError::Crashed(format!(
                "stale adapter generation {} (current {current})",
                pipe.generation
            )));
        }
        let id = pipe.next_id;
        pipe.next_id = pipe.next_id.wrapping_add(1);

        let req = RpcRequest { id, method, params };
        let mut line = serde_json::to_vec(&req).map_err(|e| CallError::Adapter(e.to_string()))?;
        line.push(b'\n');
        let stdin = pipe
            .stdin
            .as_mut()
            .ok_or_else(|| CallError::Crashed("adapter stdin is closed".into()))?;
        stdin
            .write_all(&line)
            .map_err(|e| CallError::Crashed(format!("adapter write error: {e}")))?;
        stdin
            .flush()
            .map_err(|e| CallError::Crashed(format!("adapter flush error: {e}")))?;

        let received = match deadline {
            None => pipe
                .replies
                .recv()
                .map_err(|_| RecvTimeoutError::Disconnected),
            Some(limit) => pipe.replies.recv_timeout(limit),
        };
        let resp_line = match received {
            Ok(Ok(line)) => line,
            Ok(Err(e)) => return Err(CallError::Crashed(format!("adapter read error: {e}"))),
            Err(RecvTimeoutError::Disconnected) => {
                return Err(CallError::Crashed(format!(
                    "adapter EOF while calling `{method}`"
                )));
            }
            Err(RecvTimeoutError::Timeout) => {
                return Err(CallError::TimedOut(format!(
                    "no reply to `{method}` within {:?}",
                    deadline.unwrap_or_default()
                )));
            }
        };

        let resp: RpcResponse = serde_json::from_str(&resp_line).map_err(|e| {
            CallError::Crashed(format!(
                "invalid adapter JSON response: {e}; raw={resp_line}"
            ))
        })?;
        if !resp.ok {
            return Err(CallError::Adapter(
                resp.error.unwrap_or_else(|| "unknown adapter error".into()),
            ));
        }
        Ok(resp.result.unwrap_or(Value::Null))
    }

    /// Supervised call: respawn a dead slot first, run the round trip, and on a crash reap the
    /// child and respawn it at `generation + 1`. [`retry_safe`] methods are then retried ONCE on
    /// the fresh generation; everything else (notably `validate_scoped`) reports the crash so
    /// the caller fails closed, while the slot is already healthy for the next request.
    fn call<P: Serialize>(&self, method: &str, params: P) -> Result<Value, String> {
        self.supervised_call(method, &params, None)
            .map_err(CallError::into_message)
    }

    /// [`Self::call`] with every round trip bounded by `timeout` (issue #167). A sidecar that does
    /// not answer in time is killed and reaped (see [`Self::retire_stalled`]) and the call fails
    /// with [`CallError::TimedOut`] WITHOUT a retry, so a stalled worker costs one `timeout`.
    fn call_with_timeout<P: Serialize>(
        &self,
        method: &str,
        params: &P,
        timeout: Duration,
    ) -> Result<Value, CallError> {
        self.supervised_call(method, params, Some(timeout))
    }

    /// The supervision loop behind [`Self::call`] / [`Self::call_with_timeout`].
    fn supervised_call<P: Serialize>(
        &self,
        method: &str,
        params: &P,
        deadline: Option<Duration>,
    ) -> Result<Value, CallError> {
        // Probes pass their own (shorter) deadline; everything else is bounded by its timeout
        // class (#281, #296): a cold whole-repo import or build must not die at the fast bound.
        let deadline = deadline.or_else(|| self.rpc_deadline(method));
        let max_retries = u32::from(retry_safe(method));
        let mut st = self.lock_state();
        let mut attempts_left = max_retries;
        loop {
            if st.pipe.is_none() {
                self.respawn(&mut st).map_err(|e| {
                    CallError::Crashed(format!(
                        "adapter `{}` is down (generation {}) and could not be respawned: {e}",
                        self.language, st.generation
                    ))
                })?;
            }
            let reply = Self::round_trip(&mut st, method, params, deadline);
            if let Some(pipe) = &mut st.pipe {
                pipe.last_used = ProcessPipe::now();
                self.record_use();
            }
            match reply {
                Ok(val) => {
                    st.crash_streak = 0;
                    return Ok(val);
                }
                Err(CallError::Adapter(msg)) => {
                    st.crash_streak = 0;
                    return Err(CallError::Adapter(msg));
                }
                Err(CallError::TimedOut(cause)) => {
                    let dead = st.generation;
                    self.retire_stalled(&mut st);
                    return Err(CallError::TimedOut(format!(
                        "adapter `{}` worker timed out during `{method}` (generation {dead}): {cause}; worker killed and reaped",
                        self.language
                    )));
                }
                Err(CallError::Crashed(cause)) => {
                    let dead = st.generation;
                    let recovered = self.respawn(&mut st);
                    if recovered.is_ok() && attempts_left > 0 {
                        attempts_left -= 1;
                        continue;
                    }
                    let note = match recovered {
                        Ok(()) => format!("respawned as generation {}", st.generation),
                        Err(e) => format!("respawn failed: {e}"),
                    };
                    return Err(CallError::Crashed(format!(
                        "adapter `{}` worker crashed during `{method}` (generation {dead}): {cause}; {note}",
                        self.language
                    )));
                }
            }
        }
    }

    /// The deadline of a non-probe `method` call: its [`RpcTimeoutClass`] bound (#296).
    fn rpc_deadline(&self, method: &str) -> Option<Duration> {
        match RpcTimeoutClass::of(method) {
            RpcTimeoutClass::Fast => self.rpc_timeout,
            RpcTimeoutClass::Long => self.long_rpc_timeout,
        }
    }

    /// Kill and reap a child that missed its deadline (no EOF grace period: it is stalled) and
    /// leave the slot dead and `Unavailable`, so it never wedges or leaks a child. The NEXT call
    /// respawns it; a stalled probe itself is never retried.
    fn retire_stalled(&self, st: &mut Supervised) {
        self.health.set(StdioHealthState::Unavailable);
        if let Some(mut pipe) = st.pipe.take() {
            let _ = pipe.child.kill();
            // `ProcessPipe::drop` reaps the child and joins (or detaches) its stdout reader.
            drop(pipe);
        }
        self.child_pid.store(0, Ordering::Release);
    }

    /// Extract a minimal self-contained sub-snapshot covering `seed_containers` plus their
    /// transitive dependency closure (`refs` + `dep_order`). Avoids serializing 10k+ unrelated
    /// containers over stdio JSON-RPC on large monorepos!
    ///
    /// Borrowed (zero-copy) when nothing would be dropped: small snapshots, and the common case
    /// of a snapshot that already IS a closure slice (the engine hands adapters
    /// `ObjectStore::get_closure_snapshot` slices), so its bodies are never deep-cloned.
    fn slice_closure<'a>(
        snapshot: &'a Snapshot,
        seed_containers: &BTreeSet<ContainerId>,
    ) -> std::borrow::Cow<'a, Snapshot> {
        if snapshot.containers.len() <= 64 {
            return std::borrow::Cow::Borrowed(snapshot);
        }
        let mut wanted_ctrs: BTreeSet<ContainerId> = seed_containers.clone();
        let mut frontier: Vec<ContainerId> = seed_containers.iter().cloned().collect();

        while let Some(cid) = frontier.pop() {
            if let Some(ctr) = snapshot.containers.get(&cid) {
                for dep in &ctr.dep_order {
                    if wanted_ctrs.insert(dep.container_id.clone()) {
                        frontier.push(dep.container_id.clone());
                    }
                }
                for sid in &ctr.members {
                    if let Some(sv) = snapshot.symbols.get(sid) {
                        for edge in &sv.refs {
                            if let Some(target) = snapshot.symbols.get(&edge.to)
                                && wanted_ctrs.insert(target.container_id.clone())
                            {
                                frontier.push(target.container_id.clone());
                            }
                        }
                    }
                }
            }
        }

        if snapshot.containers.keys().all(|c| wanted_ctrs.contains(c))
            && snapshot
                .symbols
                .values()
                .all(|sv| wanted_ctrs.contains(&sv.container_id))
        {
            return std::borrow::Cow::Borrowed(snapshot);
        }

        let mut containers = BTreeMap::new();
        let mut symbols = BTreeMap::new();
        for cid in &wanted_ctrs {
            if let Some(ctr) = snapshot.containers.get(cid) {
                containers.insert(cid.clone(), ctr.clone());
                for sid in &ctr.members {
                    if let Some(sv) = snapshot.symbols.get(sid) {
                        symbols.insert(sid.clone(), sv.clone());
                    }
                }
            }
        }
        // Also include any live symbols belonging to wanted_ctrs that were newly staged into a container
        for (sid, sv) in &snapshot.symbols {
            if wanted_ctrs.contains(&sv.container_id) {
                symbols.entry(sid.clone()).or_insert_with(|| sv.clone());
            }
        }

        std::borrow::Cow::Owned(Snapshot {
            snapshot_id: snapshot.snapshot_id.clone(),
            symbols,
            containers,
        })
    }

    /// Closure seeds of a validation call: the containers of `to_check`; every container drifted
    /// from the on-disk import checkout (`sym_ver > 0`, or a newly created empty container),
    /// which `CommitEngine` already seeded via `disk_drift_seeds`; declared auxiliary files; and
    /// every container of ANOTHER language: build inputs and the compile-time inputs (e.g.
    /// `include_str!` targets) the router materialized from `validation_referenced_paths`.
    ///
    /// Without them, re-slicing a >64-container snapshot would drop files that have no symbol
    /// edge from `to_check`, and the sidecar would compile committed code against stale or
    /// missing on-disk copies.
    fn validation_seeds(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> BTreeSet<ContainerId> {
        let mut seeds: BTreeSet<ContainerId> = to_check
            .iter()
            .filter_map(|sid| overlay_snapshot.symbols.get(sid))
            .map(|sv| sv.container_id.clone())
            .collect();
        for sv in overlay_snapshot.symbols.values() {
            if sv.sym_ver > 0 {
                seeds.insert(sv.container_id.clone());
            }
        }
        let auxiliary = self.auxiliary_files.get().map_or(&[][..], Vec::as_slice);
        for (cid, ctr) in &overlay_snapshot.containers {
            if ctr.members.is_empty()
                || ctr.language != self.language
                || sace_engine::adapter::matches_validation_auxiliary_file(
                    &ctr.path_meta,
                    auxiliary,
                )
            {
                seeds.insert(cid.clone());
            }
        }
        seeds
    }

    /// Minimal slice for projecting one container: only that container + 1-hop referenced symbols/containers.
    fn slice_for_project(snapshot: &Snapshot, container_id: &ContainerId) -> Snapshot {
        if snapshot.containers.len() <= 64 {
            return snapshot.clone();
        }
        let mut containers = BTreeMap::new();
        let mut symbols = BTreeMap::new();
        if let Some(ctr) = snapshot.containers.get(container_id) {
            containers.insert(container_id.clone(), ctr.clone());
            for dep in &ctr.dep_order {
                if let Some(dctr) = snapshot.containers.get(&dep.container_id) {
                    containers.insert(dep.container_id.clone(), dctr.clone());
                }
            }
        }
        for (sid, sv) in &snapshot.symbols {
            if &sv.container_id == container_id {
                symbols.insert(sid.clone(), sv.clone());
                for edge in &sv.refs {
                    if let Some(target) = snapshot.symbols.get(&edge.to) {
                        symbols.insert(target.symbol_id.clone(), target.clone());
                        if let Some(tctr) = snapshot.containers.get(&target.container_id) {
                            containers.insert(target.container_id.clone(), tctr.clone());
                        }
                    }
                }
            }
        }
        Snapshot {
            snapshot_id: snapshot.snapshot_id.clone(),
            symbols,
            containers,
        }
    }

    /// Call any sidecar JSON-RPC method directly (methods outside the [`LanguageAdapter`] trait,
    /// e.g. `rename_symbol_body`). Returns the raw `result` value. Supervised like every call,
    /// but never retried unless the method is a known pure one.
    pub fn call_raw(&self, method: &str, params: Value) -> Result<Value, String> {
        self.call(method, params)
    }

    /// Language-aware rename of `old_name` -> `new_name` inside one symbol body (or import line)
    /// via the sidecar's `rename_symbol_body` RPC: only genuine identifier tokens change (never
    /// strings, comments or longer identifiers). Returns `(rewritten body, replacement count)`.
    pub fn rename_symbol_body(
        &self,
        body: &str,
        old_name: &str,
        new_name: &str,
        is_definition: bool,
    ) -> Result<(String, u64), String> {
        let val = self.call(
            "rename_symbol_body",
            json!({
                "body": body,
                "old_name": old_name,
                "new_name": new_name,
                "is_definition": is_definition,
            }),
        )?;
        let new_body = val
            .get("body")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                format!(
                    "adapter `{}` returned an invalid rename_symbol_body reply: {val}",
                    self.language
                )
            })?
            .to_string();
        let replacements = val.get("replacements").and_then(Value::as_u64).unwrap_or(0);
        Ok((new_body, replacements))
    }

    /// The source conventions of `symbol`'s language, else of this sidecar's language
    /// ([`conventions::for_language`]).
    fn conventions_for(&self, symbol: &SymbolVersion) -> &'static conventions::Conventions {
        let own = conventions::for_language(&symbol.language);
        if *own == conventions::LEGACY {
            conventions::for_language(&self.language)
        } else {
            own
        }
    }

    /// One-time import of an existing repository on disk into a SACE `Snapshot`.
    ///
    /// The host supplies the canonical file set. Older sidecars can still answer the
    /// same RPC, but any additional containers they return are outside the graph boundary.
    pub fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        let files = sace_host::WorkspaceDiscovery::new(repo_root)
            .discover()?
            .paths;
        let value = self.call(
            "import_repo",
            json!({ "repo_root": repo_root, "files": files }),
        )?;
        Self::decode_import(value, &files)
    }

    fn import_paths(&self, repo_root: &str, requested: &[String]) -> Result<Snapshot, String> {
        let discovery = sace_host::WorkspaceDiscovery::new(repo_root);
        let files = discovery.try_check(requested)?.paths;
        if files.is_empty() {
            let mut snapshot = Snapshot::default();
            snapshot.compute_id();
            return Ok(snapshot);
        }
        // These sidecars resolve imports against other source files when importing a subset.
        // Give them the same context as a full import so excluded files cannot re-enter via linking.
        let mut params = json!({ "repo_root": repo_root, "files": files });
        if matches!(
            self.language.as_str(),
            "go" | "php" | "python" | "swift" | "typescript"
        ) {
            params["workspace_files"] = json!(discovery.discover()?.paths);
        }
        let value = self.call("import_files", params)?;
        Self::decode_import(value, &files)
    }

    fn decode_import(value: Value, allowed: &[String]) -> Result<Snapshot, String> {
        let mut snapshot: Snapshot = serde_json::from_value(value)
            .map_err(|error| format!("failed to decode imported snapshot: {error}"))?;
        let allowed: BTreeSet<&str> = allowed.iter().map(String::as_str).collect();
        let dropped: BTreeSet<_> = snapshot
            .containers
            .iter()
            .filter(|(_, container)| !allowed.contains(container.path_meta.as_str()))
            .map(|(id, _)| id.clone())
            .collect();
        if !dropped.is_empty() {
            let removed_symbols: BTreeSet<_> = snapshot
                .symbols
                .iter()
                .filter(|(_, symbol)| dropped.contains(&symbol.container_id))
                .map(|(id, _)| id.clone())
                .collect();
            snapshot
                .symbols
                .retain(|id, _| !removed_symbols.contains(id));
            snapshot.containers.retain(|id, _| !dropped.contains(id));
            for symbol in snapshot.symbols.values_mut() {
                let previous = symbol.refs.len();
                symbol
                    .refs
                    .retain(|edge| !removed_symbols.contains(&edge.to));
                if symbol.refs.len() != previous {
                    symbol.rehash();
                }
            }
            for container in snapshot.containers.values_mut() {
                let previous = container.dep_order.len();
                container
                    .dep_order
                    .retain(|dependency| !dropped.contains(&dependency.container_id));
                if container.dep_order.len() != previous {
                    container.rehash();
                }
            }
            snapshot.compute_id();
        }
        Ok(snapshot)
    }
}

/// Issue #167: the startup `validation_auxiliary_files` probe is bounded. Hostile scripted `sh`
/// sidecars prove a stalled (or crashed) adapter fails the probe open promptly and is killed and
/// reaped, instead of wedging repository startup in an unbounded `read_line`.
#[cfg(all(test, unix))]
mod tests;

#[cfg(all(test, windows))]
mod windows_tests;

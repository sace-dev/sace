use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{self, BufRead, BufReader};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;
use std::time::Duration;

#[derive(Debug, Serialize)]
pub(crate) struct RpcRequest<'a, P: Serialize> {
    pub(crate) id: u64,
    pub(crate) method: &'a str,
    pub(crate) params: P,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RpcResponse {
    #[expect(
        dead_code,
        reason = "JSON-RPC wire field: deserialized for protocol fidelity, responses are matched in order"
    )]
    id: u64,
    pub(crate) ok: bool,
    pub(crate) result: Option<Value>,
    pub(crate) error: Option<String>,
}

pub(crate) struct ProcessPipe {
    pub(crate) child: Child,
    /// `None` once closed: `Drop` closes stdin first so the sidecar sees EOF.
    pub(crate) stdin: Option<ChildStdin>,
    /// Reply lines drained from the child's stdout by `reader` (disconnected on EOF), so a
    /// bounded call can `recv_timeout` instead of blocking forever in `read_line`.
    pub(crate) replies: Receiver<io::Result<String>>,
    /// The stdout reader thread: joined on drop, or detached if a grandchild that inherited the
    /// stdout pipe keeps it open after the child is reaped.
    pub(crate) reader: Option<JoinHandle<()>>,
    pub(crate) next_id: u64,
    /// Supervisor generation this child was spawned as (its replies are only read while it is
    /// the slot's current generation).
    pub(crate) generation: u64,
    /// End of the last round trip, or child start if no request has finished yet.
    pub(crate) last_used: std::time::Instant,
}

/// Grace period for a sidecar to exit on stdin EOF: `EXIT_POLLS` x `EXIT_POLL_INTERVAL` (150 ms).
const EXIT_POLLS: u32 = 15;

const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

impl Drop for ProcessPipe {
    /// Close stdin first and give the sidecar a short, bounded grace period to see EOF and run its
    /// own cleanup (the TS adapter deletes its `sace-tsgo-*` overlay dir), then fall back to SIGKILL.
    /// The stdout reader is joined only once it has finished (bounded), never blocking on a pipe a
    /// grandchild still holds open.
    fn drop(&mut self) {
        drop(self.stdin.take());
        if !self.exited_within_grace() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        self.join_reader();
    }
}

impl ProcessPipe {
    // Idle time is local to the operating-system child and never enters graph state.
    #[expect(
        clippy::disallowed_methods,
        reason = "sidecar idle time uses a process-local monotonic clock"
    )]
    pub(crate) fn now() -> std::time::Instant {
        std::time::Instant::now()
    }

    /// Poll for the child's exit for at most `EXIT_POLLS` x `EXIT_POLL_INTERVAL`; `true` once it
    /// has been reaped.
    fn exited_within_grace(&mut self) -> bool {
        for _ in 0..EXIT_POLLS {
            match self.child.try_wait() {
                Ok(Some(_)) => return true,
                Ok(None) => std::thread::sleep(EXIT_POLL_INTERVAL),
                Err(_) => return false,
            }
        }
        false
    }

    /// Join the stdout reader if it finishes within the grace period. Otherwise a grandchild still
    /// holds the stdout pipe open: detach the thread (it exits once that last writer closes the
    /// pipe, or on its next line since the receiver is gone) rather than hang the caller.
    fn join_reader(&mut self) {
        let Some(reader) = self.reader.take() else {
            return;
        };
        for _ in 0..EXIT_POLLS {
            if reader.is_finished() {
                let _ = reader.join();
                return;
            }
            std::thread::sleep(EXIT_POLL_INTERVAL);
        }
    }
}

/// Forward every reply line of a child's `stdout` to `tx` until EOF, a read error, or the
/// receiving [`ProcessPipe`] is gone. EOF is signalled by dropping `tx` (the receiver then sees
/// `Disconnected`).
fn pump_stdout(stdout: ChildStdout, tx: &mpsc::Sender<io::Result<String>>) {
    let mut reader = BufReader::new(stdout);
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => return,
            Ok(_) => {
                if tx.send(Ok(line)).is_err() {
                    return;
                }
            }
            Err(e) => {
                let _ = tx.send(Err(e));
                return;
            }
        }
    }
}

/// Spawn attempts per respawn before the slot reports the failure (the NEXT call retries again,
/// so a slot is never permanently wedged).
pub(crate) const RESPAWN_ATTEMPTS: u32 = 4;

/// First backoff step of a crash loop (doubled per consecutive crash, see [`respawn_backoff`]).
const RESPAWN_BACKOFF_BASE: Duration = Duration::from_millis(10);

/// Cap of the backoff doubling: at most `RESPAWN_BACKOFF_BASE << 6` (640 ms) between spawns.
const MAX_BACKOFF_SHIFT: u32 = 6;

/// Delay before a respawn: none for the first crash after a healthy call (immediate recovery),
/// then `10 ms, 20 ms, 40 ms, ...` capped at `RESPAWN_BACKOFF_BASE << MAX_BACKOFF_SHIFT`.
pub(crate) fn respawn_backoff(streak: u32) -> Duration {
    if streak == 0 {
        return Duration::ZERO;
    }
    RESPAWN_BACKOFF_BASE.saturating_mul(1_u32 << (streak - 1).min(MAX_BACKOFF_SHIFT))
}

/// Pure, idempotent sidecar methods: a call that lost its child is transparently retried ONCE on
/// the respawned generation. `validate_scoped` (soundness critical) and unknown raw methods are
/// never retried: they fail closed instead.
pub(crate) fn retry_safe(method: &str) -> bool {
    matches!(
        method,
        "parse_symbol"
            | "analyze_symbol"
            | "project_container"
            | "impacted"
            | "plan_move_containers"
            | "compute_derived_writes"
            | "classify_compat"
            | "rename_symbol_body"
            | "import_repo"
            | "import_files"
            | "parse_in_memory"
            | "validation_auxiliary_files"
            | "validation_referenced_paths"
    )
}

/// Whether an `ok: false` reply says the sidecar has no such method (every bundled sidecar
/// answers `unknown method: <name>`; JSON-RPC style servers say `method not found` / `-32601`).
pub(crate) fn is_unknown_method(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    [
        "unknown method",
        "unsupported method",
        "method not found",
        "-32601",
    ]
    .iter()
    .any(|marker| message.contains(marker))
}

/// The command line a slot respawns from (identical for every generation).
#[derive(Debug, Clone)]
pub(crate) struct SpawnConfig {
    pub(crate) program: String,
    pub(crate) args: Vec<String>,
    pub(crate) envs: Vec<(String, String)>,
}

impl SpawnConfig {
    /// Start one child as `generation`, with a dedicated thread draining its stdout.
    pub(crate) fn spawn_child(&self, generation: u64) -> Result<ProcessPipe, String> {
        let program = if cfg!(windows) {
            if let Some((_, path)) = self
                .envs
                .iter()
                .rev()
                .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
            {
                sace_host::find_program(
                    &self.program,
                    None,
                    Some(std::ffi::OsStr::new(path)),
                    self.envs
                        .iter()
                        .rev()
                        .find(|(key, _)| key.eq_ignore_ascii_case("PATHEXT"))
                        .map(|(_, value)| value.clone())
                        .or_else(|| std::env::var("PATHEXT").ok())
                        .as_deref(),
                    true,
                    std::path::Path::is_file,
                )
            } else {
                sace_host::resolve_program(&self.program, None)
            }
        } else {
            None
        };
        let mut cmd = sace_host::command(
            program
                .as_deref()
                .unwrap_or_else(|| std::path::Path::new(&self.program)),
        );
        cmd.args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (k, v) in &self.envs {
            cmd.env(k, v);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn adapter `{}`: {e}", self.program))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "failed to open the pipes of adapter `{}`",
                self.program
            ));
        };
        let (tx, replies) = mpsc::channel();
        let reader = match std::thread::Builder::new()
            .name(format!("sace-adapter-stdout-{}", child.id()))
            .spawn(move || pump_stdout(stdout, &tx))
        {
            Ok(handle) => handle,
            Err(e) => {
                drop(stdin);
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "failed to start the stdout reader of adapter `{}`: {e}",
                    self.program
                ));
            }
        };
        Ok(ProcessPipe {
            child,
            stdin: Some(stdin),
            replies,
            reader: Some(reader),
            next_id: 1,
            generation,
            last_used: ProcessPipe::now(),
        })
    }
}

/// Supervisor state of one sidecar slot (guarded by the adapter's mutex).
pub(crate) struct Supervised {
    /// The live child, if the slot has started and has not been reaped or retired.
    pub(crate) pipe: Option<ProcessPipe>,
    /// Generation of the current (or last) child. The first child is generation zero.
    pub(crate) generation: u64,
    pub(crate) started: bool,
    /// Consecutive crashes without a healthy round trip in between (drives the backoff).
    pub(crate) crash_streak: u32,
}

/// Why one round trip (or supervised call) failed.
pub(crate) enum CallError {
    /// The sidecar answered `ok: false` (or nothing was written): the pipe is still in sync.
    Adapter(String),
    /// Broken pipe, EOF, read error or a garbled reply: the child is dead or desynchronised and
    /// must be retired (its pipe may still hold a stale reply).
    Crashed(String),
    /// No reply within a bounded call's deadline: the child is stalled (or its late reply would
    /// desynchronise the pipe), so it is killed and reaped, never retried on the same call.
    TimedOut(String),
}

impl CallError {
    pub(crate) fn into_message(self) -> String {
        match self {
            Self::Adapter(msg) | Self::Crashed(msg) | Self::TimedOut(msg) => msg,
        }
    }
}

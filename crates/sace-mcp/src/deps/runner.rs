//! Subprocess execution and bounded output capture for dependency managers.

use super::{
    COMMAND_OVERRIDE_ENV, DepsAction, OUTPUT_TAIL_BYTES, POLL_INTERVAL, PackageManager,
    READER_GRACE,
};
use std::fmt;
use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// One package-manager invocation handed to a [`DepsRunner`].
#[derive(Clone, Copy, Debug)]
pub struct DepsInvocation<'a> {
    pub manager: PackageManager,
    pub action: DepsAction,
    pub program: &'a str,
    pub args: &'a [String],
    /// Persistent dependency workspace the command runs in (its working directory).
    pub workspace: &'a Path,
    pub timeout: Duration,
}

/// What a [`DepsRunner`] observed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DepsRunOutput {
    pub success: bool,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Executes package-manager commands. [`ProcessRunner`] spawns real processes; tests plug in a
/// deterministic, fully offline fake that edits the workspace itself.
pub trait DepsRunner: fmt::Debug + Send + Sync {
    /// Run `invocation` to completion (or its timeout).
    ///
    /// # Errors
    /// The command could not be started or awaited.
    fn run(&self, invocation: &DepsInvocation<'_>) -> Result<DepsRunOutput, String>;
}

/// Spawns the package manager directly (argv, never a shell) in the workspace: stdin closed,
/// `SACE_*` variables scrubbed, `CI=1` (non-interactive), its own process group on Unix so a
/// timeout kills the whole tree, and stdout / stderr tails bounded to 8192 bytes each.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProcessRunner {
    override_argv: Vec<String>,
}

impl ProcessRunner {
    /// Runner honoring [`COMMAND_OVERRIDE_ENV`] (whitespace-split, no shell).
    pub fn from_env() -> Self {
        let raw = std::env::var(COMMAND_OVERRIDE_ENV).unwrap_or_default();
        Self::with_override(raw.split_whitespace().map(str::to_string).collect())
    }

    /// Runner that prefixes every command with `argv` (empty: run the manager itself).
    pub fn with_override(argv: Vec<String>) -> Self {
        Self {
            override_argv: argv,
        }
    }

    /// The argv actually spawned for `program args`.
    pub fn argv(&self, program: &str, args: &[String]) -> Vec<String> {
        let mut spawned = self.override_argv.clone();
        spawned.push(program.to_string());
        spawned.extend(args.iter().cloned());
        if cfg!(windows)
            && let Some(executable) = spawned.first_mut()
            && let Some(resolved) = sace_host::resolve_program(executable, None)
            && let Some(path) = resolved.to_str()
        {
            path.clone_into(executable);
        }
        spawned
    }
}

impl DepsRunner for ProcessRunner {
    fn run(&self, invocation: &DepsInvocation<'_>) -> Result<DepsRunOutput, String> {
        let spawned = self.argv(invocation.program, invocation.args);
        let Some((program, rest)) = spawned.split_first() else {
            return Err("empty command".to_string());
        };
        let resolved = sace_host::resolve_program(program, None);
        let mut command =
            sace_host::command(resolved.as_deref().unwrap_or_else(|| Path::new(program)));
        command
            .args(rest)
            .current_dir(invocation.workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if invocation.manager == PackageManager::Yarn {
            // Yarn Berry treats `CI=1` as `--immutable` and fails lockfile/cache updates (#222 M10).
            command
                .env_remove("CI")
                .env("YARN_ENABLE_IMMUTABLE_INSTALLS", "false")
                .env("YARN_ENABLE_IMMUTABLE_CACHE", "false");
        } else {
            command.env("CI", "1");
        }
        for (key, _) in std::env::vars_os() {
            if key.to_string_lossy().starts_with("SACE_") {
                command.env_remove(&key);
            }
        }
        own_process_group(&mut command);
        let mut child = command
            .spawn()
            .map_err(|e| format!("cannot start `{program}`: {e}"))?;
        let stdout = child.stdout.take().map(spawn_tail_reader).transpose();
        let stderr = child.stderr.take().map(spawn_tail_reader).transpose();
        let (stdout, stderr) = match (stdout, stderr) {
            (Ok(out), Ok(err)) => (out, err),
            (Err(e), _) | (_, Err(e)) => {
                kill_tree(&mut child);
                let _ = child.wait();
                return Err(e);
            }
        };
        let (status, timed_out) = wait_bounded(&mut child, invocation.timeout)?;
        let collect = |rx: Option<mpsc::Receiver<Vec<u8>>>| {
            rx.and_then(|rx| rx.recv_timeout(READER_GRACE).ok())
                .map_or_else(String::new, |bytes| tail_text(&bytes, OUTPUT_TAIL_BYTES))
        };
        Ok(DepsRunOutput {
            success: status.success() && !timed_out,
            exit_code: status.code(),
            timed_out,
            stdout: collect(stdout),
            stderr: collect(stderr),
        })
    }
}

/// Make the child lead its own process group on Unix, so [`kill_tree`] reaches its whole tree
/// (elsewhere only the direct child is killed).
fn own_process_group(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    #[cfg(not(unix))]
    let _ = command;
}

/// Wait for `child`, polling every [`POLL_INTERVAL`]; past `timeout` (measured by the polls
/// themselves, so no clock is read) the whole process tree is killed. `true` = timed out.
fn wait_bounded(child: &mut Child, timeout: Duration) -> Result<(ExitStatus, bool), String> {
    let mut waited = Duration::ZERO;
    loop {
        if let Some(status) = child
            .try_wait()
            .map_err(|e| format!("cannot poll the package manager: {e}"))?
        {
            return Ok((status, false));
        }
        if waited >= timeout {
            kill_tree(child);
            let status = child
                .wait()
                .map_err(|e| format!("cannot reap the package manager: {e}"))?;
            return Ok((status, true));
        }
        thread::sleep(POLL_INTERVAL);
        waited += POLL_INTERVAL;
    }
}

/// Kill the package manager and its subprocesses using the host process-tree rules.
fn kill_tree(child: &mut Child) {
    sace_host::kill_tree(child);
}

/// Drain `reader` on its own thread, keeping only the last [`OUTPUT_TAIL_BYTES`] bytes.
fn spawn_tail_reader<R: Read + Send + 'static>(
    mut reader: R,
) -> Result<mpsc::Receiver<Vec<u8>>, String> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("sace-deps-output".into())
        .spawn(move || {
            let mut tail = Vec::new();
            let mut buf = [0_u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        tail.extend_from_slice(buf.get(..n).unwrap_or_default());
                        if tail.len() > 2 * OUTPUT_TAIL_BYTES {
                            tail.drain(..tail.len() - OUTPUT_TAIL_BYTES);
                        }
                    }
                }
            }
            let _ = tx.send(tail);
        })
        .map_err(|e| format!("cannot start an output reader: {e}"))?;
    Ok(rx)
}

/// Last `max` bytes of `bytes` as lossy UTF-8.
pub(super) fn tail_text(bytes: &[u8], max: usize) -> String {
    let start = bytes.len().saturating_sub(max);
    String::from_utf8_lossy(bytes.get(start..).unwrap_or_default()).into_owned()
}

/// Last (at most) `max` bytes of `text`, cut on a character boundary.
pub(super) fn tail_str(text: &str, max: usize) -> &str {
    let mut start = text.len().saturating_sub(max);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text.get(start..).unwrap_or_default()
}

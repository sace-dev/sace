//! `sace-server upgrade --from <new binary>` (issue #140): upgrade a running server in one
//! command on Windows, macOS and Linux, rolling back the binary AND the data files when the new
//! server does not come up healthy. The unified CLI runs it as `sace server upgrade`.
//!
//! # Order
//!
//! 1. **Preflight** (nothing changes yet): take `<data-dir>/upgrade.lock`; the new binary runs
//!    and prints the same usage (`sace-server` or `sace`) as the installed one and differs from
//!    it; the binary's directory and `<data-dir>/backups` are writable; the stop / restart method
//!    is known; the running server passes the doctor's `server` check (`--force` skips
//!    the health gate).
//! 2. **Stop** the running server. A server run by `sace service` is stopped through its service
//!    manager, so `launchd` / `systemd` / Task Scheduler never respawn it or lose track of it;
//!    `--stop-command` does it for any other supervisor (a server under one is never stopped
//!    behind its back). Otherwise write the stop file `serve` recorded (`$SACE_MANAGED_STOP`,
//!    which `sace down` also writes, or `<data-dir>/serve.stop`); after `--stop-timeout-ms` the
//!    process tree is force-killed (`taskkill /T /F`, `kill -TERM` then `-KILL`), which servers
//!    without the stop file need.
//! 3. **Back up** every repo DB (`*.sace.db` + `-wal` / `-shm` / `-journal`), `registry.json`,
//!    `tokens.json`, `session.key` and promotion journals into a private
//!    `<data-dir>/backups/upgrade-<UTC stamp>/`. The server is stopped, so the copy is
//!    consistent without the `SQLite` backup API.
//! 4. **Swap** the binary: rename the installed file to `<binary>.old-<stamp>` (Windows allows
//!    renaming a running executable but not overwriting it; running proxies keep their image),
//!    copy the new one beside it and rename it into place.
//! 5. **Restart** through the service manager, `--restart-command`, or the argv, working
//!    directory and environment `serve` recorded in `<data-dir>/serve.json`, detached from this
//!    process.
//! 6. **Wait** until `serve.json` names a new pid running the NEW binary's SHA-256 and
//!    `/healthz` answers.
//! 7. **Smoke test**: the doctor's `server`, `sgp`, `token`, `adapters` and `run_tests` checks
//!    (#141) through a fresh proxy of the new binary. Repo sync state (`git`, `repo_root`) is
//!    not the binary's health and never triggers a rollback.
//! 8. **Proxies**: list stdio proxies (`sace-server proxy`, `sace server proxy`)
//!    still running the old binary; `--stop-stale-proxies` ends them so their clients
//!    reconnect through the new one.
//!
//! A failure in steps 4–7 stops the new server, restores the old binary and the backup, and
//! restarts the old server the same way. Nothing is restored while the new server may still
//! run.

use crate::doctor::{Check, CheckStatus, DoctorConfig};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// Runtime record `serve` writes into its data dir after binding (removed on clean exit).
pub const SERVE_STATE_FILE: &str = "serve.json";

/// Lock record `serve` writes into `<data-dir>/server.lock.json` while running
/// (removed on clean exit). Checked before auto-spawning `:8442`.
pub const SERVER_LOCK_FILE: &str = "server.lock.json";

/// The stop file of a `serve` started without `$SACE_MANAGED_STOP`: it drains and exits once
/// this file exists.
pub const SERVE_STOP_FILE: &str = "serve.stop";

/// Where `upgrade` appends the restarted server's stdout / stderr (direct restarts only).
pub const UPGRADE_LOG_FILE: &str = "serve-upgrade.log";

/// Locked for the whole upgrade, so two upgrades of one data dir never interleave.
pub const UPGRADE_LOCK_FILE: &str = "upgrade.lock";

/// What a running `serve` records about itself (`<data-dir>/serve.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServeState {
    pub pid: u32,
    pub exe: PathBuf,
    pub exe_sha256: String,
    /// The full argument list after the program (`["serve", "--bind", ...]`, or
    /// `["server", "serve", ...]` for the unified `sace` CLI).
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub bind: String,
    pub version: String,
    /// The file whose creation stops this server ([`serve_stop_file`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_file: Option<PathBuf>,
    /// [`crate::service::supervisor`] at startup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supervisor: Option<String>,
    /// The server's environment, so a restart starts it the same way (`SACE_MANAGED_STOP`,
    /// `SACE_WORKER_TOKEN`, `SACE_TOOL_PROFILE`, ...).
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

/// What a running `sace-server serve` records in `<data-dir>/server.lock.json` so local CLI
/// invocations do not auto-spawn a stray `:8442` daemon against an active data directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerLock {
    pub pid: u32,
    pub bind: String,
    pub scheme: String,
    pub data_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Record `state` (atomic `0600` replace: the argv and environment may carry tokens).
pub fn write_serve_state(data_dir: &Path, state: &ServeState) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
    crate::registry::write_atomic(&data_dir.join(SERVE_STATE_FILE), &bytes)
        .map_err(|e| e.to_string())
}

/// The recorded `serve.json`, if any (a corrupt file reads as absent).
pub fn read_serve_state(data_dir: &Path) -> Option<ServeState> {
    let bytes = fs::read(data_dir.join(SERVE_STATE_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Remove `serve.json` on a clean exit, only when it still belongs to `pid`.
pub fn clear_serve_state(data_dir: &Path, pid: u32) {
    if read_serve_state(data_dir).is_some_and(|s| s.pid == pid) {
        let _ = fs::remove_file(data_dir.join(SERVE_STATE_FILE));
    }
}

/// Record `<data-dir>/server.lock.json` (atomic `0600` replace).
pub fn write_server_lock(data_dir: &Path, lock: &ServerLock) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(lock).map_err(|e| e.to_string())?;
    crate::registry::write_atomic(&data_dir.join(SERVER_LOCK_FILE), &bytes)
        .map_err(|e| e.to_string())
}

/// The file whose creation stops this `serve`: `$SACE_MANAGED_STOP` (set by `sace up`, written
/// by `sace down`), or else `<data-dir>/serve.stop`, from which a stale request is cleared first.
pub fn serve_stop_file(data_dir: &Path) -> PathBuf {
    if let Some(path) = std::env::var_os("SACE_MANAGED_STOP").filter(|p| !p.is_empty()) {
        return std::path::absolute(&path).unwrap_or_else(|_| PathBuf::from(path));
    }
    let path = data_dir.join(SERVE_STOP_FILE);
    let _ = fs::remove_file(&path);
    path
}

/// Resolves once `path` exists.
pub async fn wait_for_stop_file(path: &Path) {
    while !matches!(tokio::fs::try_exists(path).await, Ok(true)) {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Ask the server whose stop file is `stop_file` to drain and exit.
pub fn request_stop(stop_file: &Path) -> Result<(), String> {
    crate::registry::write_atomic(stop_file, b"stop")
        .map_err(|e| format!("{}: {e}", stop_file.display()))
}

/// This process's environment (variables that are not UTF-8 are skipped).
pub fn current_env() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

/// SHA-256 (hex) of a file, streamed.
pub fn file_sha256(path: &Path) -> std::io::Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(buf.get(..n).unwrap_or_default());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// `YYYYMMDDTHHMMSSZ` for a Unix time in milliseconds (UTC, proleptic Gregorian).
pub fn utc_stamp(unix_ms: u64) -> String {
    let secs = unix_ms / 1000;
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rem = secs % 86_400;
    // Howard Hinnant's civil-from-days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rem / 3600,
        (rem / 60) % 60,
        rem % 60
    )
}

/// Wall-clock Unix time in ms through the codebase's injectable clock (`sace_sgp::SystemClock`).
pub fn wall_clock_ms() -> u64 {
    sace_engine::Clock::now_ms(&sace_sgp::SystemClock)
}

/// How the server is started again (a server run by `sace service` is always restarted through
/// the service manager).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Restart {
    /// The installed binary with the argv, working directory and environment recorded in
    /// `serve.json`.
    Recorded,
    /// An operator command (e.g. the script that launches the server with its environment).
    Command(Vec<String>),
}

/// Inputs of [`run_upgrade`].
#[derive(Debug, Clone)]
pub struct UpgradeConfig {
    /// The new `sace-server` (or `sace`) binary.
    pub from: PathBuf,
    /// The installed binary being replaced (what `serve` and the stdio proxies run).
    pub binary: PathBuf,
    pub data_dir: PathBuf,
    /// Doctor settings for the health gate and the smoke test (`proxy_exe` is overridden with
    /// [`Self::binary`]).
    pub doctor: DoctorConfig,
    pub restart: Restart,
    /// An operator command that stops the server through its supervisor (requires
    /// [`Restart::Command`]).
    pub stop_command: Option<Vec<String>>,
    /// The running server's pid when `serve.json` does not record it (older servers).
    pub pid: Option<u32>,
    pub stop_timeout: Duration,
    pub start_timeout: Duration,
    pub stop_stale_proxies: bool,
    /// Upgrade even when the running server is unhealthy or not running.
    pub force: bool,
    /// Unix time (ms) for the backup stamp and proxy ages; [`wall_clock_ms`] in production.
    pub now_ms: fn() -> u64,
}

/// One step of the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Step {
    pub step: &'static str,
    pub status: CheckStatus,
    pub detail: String,
}

/// Outcome of [`run_upgrade`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpgradeReport {
    /// `true` only when the new binary serves and passed the smoke test.
    pub upgraded: bool,
    /// `true` when a failure after the stop was rolled back to the old binary and data AND the
    /// old server answers again.
    pub rolled_back: bool,
    pub steps: Vec<Step>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backup_dir: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub previous_binary: Option<PathBuf>,
    /// Smoke-test checks of the new server (or of the restored one after a rollback).
    pub smoke: Vec<Check>,
    pub stale_proxies: Vec<ProxyProcess>,
}

impl UpgradeReport {
    pub fn to_json(&self) -> Value {
        json!(self)
    }

    pub fn render_text(&self) -> String {
        let mut lines: Vec<String> = self
            .steps
            .iter()
            .map(|s| format!("{} {:<8} {}", label(s.status), s.step, s.detail))
            .collect();
        for proxy in &self.stale_proxies {
            lines.push(format!(
                "     proxy    pid {} still runs the old binary{}",
                proxy.pid,
                if proxy.stopped { " (stopped)" } else { "" }
            ));
        }
        lines.push(if self.upgraded {
            "upgrade: done".to_string()
        } else if self.rolled_back {
            "upgrade: FAILED, rolled back to the previous binary and data".to_string()
        } else {
            "upgrade: FAILED".to_string()
        });
        lines.join("\n") + "\n"
    }
}

fn label(status: CheckStatus) -> &'static str {
    match status {
        CheckStatus::Ok => "ok  ",
        CheckStatus::Warn => "warn",
        CheckStatus::Fail => "FAIL",
        CheckStatus::Skip => "skip",
    }
}

/// A stdio proxy process found on this host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProxyProcess {
    pub pid: u32,
    pub command: String,
    pub stopped: bool,
}

/// The side effects of an upgrade, behind a seam so the order and the rollback decisions of
/// [`orchestrate`] are tested without real processes; [`RealHost`] is the implementation.
trait UpgradeHost {
    /// Validate the new binary and the restart method; `Err` aborts before any change.
    fn preflight(&mut self) -> Result<String, String>;
    /// The doctor's `server` check against the running server.
    async fn healthy_before(&mut self) -> Result<String, String>;
    fn stop_old(&mut self) -> Result<String, String>;
    fn backup(&mut self) -> Result<PathBuf, String>;
    fn swap(&mut self) -> Result<PathBuf, String>;
    fn start(&mut self) -> Result<String, String>;
    /// Wait for the restarted server running the expected binary (`new`: the new binary).
    async fn wait_started(&mut self, new: bool) -> Result<String, String>;
    async fn smoke(&mut self) -> Vec<Check>;
    /// Stop whatever the upgrade started; `Err` when it may still be running.
    fn stop_new(&mut self) -> Result<String, String>;
    fn restore_binary(&mut self) -> Result<String, String>;
    fn restore_backup(&mut self) -> Result<String, String>;
    fn stale_proxies(&mut self, stop: bool) -> Vec<ProxyProcess>;
}

/// Checks of the smoke test that decide a rollback.
const SMOKE_CHECKS: &[&str] = &["server", "sgp", "token", "adapters", "run_tests"];

fn smoke_failed(checks: &[Check]) -> Option<String> {
    let failed: Vec<String> = checks
        .iter()
        .filter(|c| SMOKE_CHECKS.contains(&c.name) && c.status == CheckStatus::Fail)
        .map(|c| format!("{}: {}", c.name, c.detail))
        .collect();
    (!failed.is_empty()).then(|| failed.join("; "))
}

async fn orchestrate<H: UpgradeHost>(
    host: &mut H,
    force: bool,
    stop_proxies: bool,
) -> UpgradeReport {
    let mut report = UpgradeReport {
        upgraded: false,
        rolled_back: false,
        steps: Vec::new(),
        backup_dir: None,
        previous_binary: None,
        smoke: Vec::new(),
        stale_proxies: Vec::new(),
    };
    let push = |report: &mut UpgradeReport, step, result: Result<String, String>| -> bool {
        let ok = result.is_ok();
        let (status, detail) = match result {
            Ok(detail) => (CheckStatus::Ok, detail),
            Err(detail) => (CheckStatus::Fail, detail),
        };
        report.steps.push(Step {
            step,
            status,
            detail,
        });
        ok
    };
    if !push(&mut report, "preflight", host.preflight()) {
        return report;
    }
    match host.healthy_before().await {
        Ok(detail) => {
            push(&mut report, "health", Ok(detail));
        }
        Err(detail) if force => report.steps.push(Step {
            step: "health",
            status: CheckStatus::Warn,
            detail: format!("{detail} (continuing: --force)"),
        }),
        Err(detail) => {
            push(
                &mut report,
                "health",
                Err(format!(
                    "{detail}; fix the running server first, or pass --force"
                )),
            );
            return report;
        }
    }
    if !push(&mut report, "stop", host.stop_old()) {
        return report;
    }
    match host.backup() {
        Ok(dir) => {
            push(&mut report, "backup", Ok(dir.display().to_string()));
            report.backup_dir = Some(dir);
        }
        Err(e) => {
            push(&mut report, "backup", Err(e));
            // Nothing was swapped: bring the old server back as it was.
            let back = match host.start() {
                Ok(_) => host.wait_started(false).await,
                Err(e) => Err(e),
            };
            push(&mut report, "restart", back);
            return report;
        }
    }
    let failure = match host.swap() {
        Err(e) => {
            push(&mut report, "swap", Err(e));
            Some(())
        }
        Ok(previous) => {
            push(
                &mut report,
                "swap",
                Ok(format!("previous binary kept as {}", previous.display())),
            );
            report.previous_binary = Some(previous);
            let started = host.start();
            if push(&mut report, "start", started) {
                let up = host.wait_started(true).await;
                if push(&mut report, "wait", up) {
                    report.smoke = host.smoke().await;
                    match smoke_failed(&report.smoke) {
                        None => {
                            push(
                                &mut report,
                                "smoke",
                                Ok("server, sgp, token, adapters, run_tests pass".to_string()),
                            );
                            None
                        }
                        Some(why) => {
                            push(&mut report, "smoke", Err(why));
                            Some(())
                        }
                    }
                } else {
                    Some(())
                }
            } else {
                Some(())
            }
        }
    };
    if failure.is_none() {
        report.stale_proxies = host.stale_proxies(stop_proxies);
        let n = report.stale_proxies.len();
        report.steps.push(Step {
            step: "proxies",
            status: if n == 0 || stop_proxies { CheckStatus::Ok } else { CheckStatus::Warn },
            detail: match (n, stop_proxies) {
                (0, _) => "no proxy runs the old binary".to_string(),
                (n, true) => format!("stopped {n} proxy process(es) using the old binary"),
                (n, false) => format!("{n} proxy process(es) still run the old binary. Reconnect their clients or rerun with --stop-stale-proxies"),
            },
        });
        report.upgraded = true;
        return report;
    }
    // Roll back: new server down, old binary and data back, old server up. Restoring the data
    // under a server that still runs would corrupt it, so a failed stop ends the rollback.
    if !push(&mut report, "rollback", host.stop_new()) {
        let backup = report
            .backup_dir
            .as_deref()
            .map_or_else(|| "the backup".to_string(), |d| d.display().to_string());
        push(
            &mut report,
            "rollback",
            Err(format!(
                "the new server may still be running, so the binary and data were left as they \
                 are; stop it, then restore {backup} by hand"
            )),
        );
        return report;
    }
    let binary_restored = push(&mut report, "rollback", host.restore_binary());
    let data_restored = push(&mut report, "rollback", host.restore_backup());
    if binary_restored && data_restored {
        let restarted = host.start();
        if push(&mut report, "restart", restarted) {
            let up = host.wait_started(false).await;
            if push(&mut report, "restart", up) {
                report.smoke = host.smoke().await;
                report.rolled_back = true;
            }
        }
    }
    report
}

/// Run the upgrade (see the module docs).
pub async fn run_upgrade(cfg: UpgradeConfig) -> UpgradeReport {
    let force = cfg.force;
    let stop_proxies = cfg.stop_stale_proxies;
    let mut host = RealHost::new(cfg);
    orchestrate(&mut host, force, stop_proxies).await
}

/// How the running server is stopped and started.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Control {
    /// Its stop file, a forced stop after `--stop-timeout-ms`, then [`Restart`].
    Direct,
    /// `sace service stop` / `start`.
    Service,
    /// `--stop-command`, then `--restart-command`.
    Commands(Vec<String>),
}

/// Decide [`Control`] from the operator's commands and the supervisor `serve` recorded.
fn control_for(
    stop_command: Option<&[String]>,
    restart: &Restart,
    supervisor: Option<&str>,
) -> Result<Control, String> {
    if let Some(stop) = stop_command {
        return match restart {
            Restart::Command(_) => Ok(Control::Commands(stop.to_vec())),
            Restart::Recorded => Err("--stop-command needs --restart-command".to_string()),
        };
    }
    match (supervisor, restart) {
        (None, _) => Ok(Control::Direct),
        (Some(crate::service::SACE_SERVICE), Restart::Recorded) => Ok(Control::Service),
        (Some(crate::service::SACE_SERVICE), Restart::Command(_)) => Err(
            "the server runs under `sace service`, which upgrade stops and starts itself: drop \
             --restart-command, or pass --stop-command too"
                .to_string(),
        ),
        (Some(other), _) => Err(format!(
            "the server runs under {other}, which would restart it or lose track of it if it \
             were stopped directly: pass --stop-command and --restart-command that go through \
             {other}"
        )),
    }
}

/// Which CLI a `--help` output belongs to: `Some(true)` for the unified `sace` CLI,
/// `Some(false)` for `sace-server`, `None` for neither.
fn usage_kind(usage: &str) -> Option<bool> {
    if usage.contains("sace-server <command>") {
        Some(false)
    } else if usage.contains("sace <command>") {
        Some(true)
    } else {
        None
    }
}

fn cli_kind(binary: &Path) -> Result<bool, String> {
    let out = sace_host::command(binary)
        .arg("--help")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run `{}`: {e}", binary.display()))?;
    let usage = String::from_utf8_lossy(&out.stdout);
    match usage_kind(&usage) {
        Some(kind) if out.status.success() => Ok(kind),
        _ => Err(format!(
            "`{}` is not a sace-server or sace binary (`--help` failed)",
            binary.display()
        )),
    }
}

/// Create and remove a probe file in `dir` (created if missing).
fn check_writable(dir: &Path) -> Result<(), String> {
    let probe = dir.join(format!(".sace-upgrade-probe-{}", std::process::id()));
    fs::create_dir_all(dir)
        .and_then(|()| fs::write(&probe, b""))
        .and_then(|()| fs::remove_file(&probe))
        .map_err(|e| format!("`{}` is not writable: {e}", dir.display()))
}

mod process;
mod real_host;

#[cfg(test)]
mod tests;

/// The recorded `server.lock.json`, if any (a corrupt file reads as absent).
pub fn read_server_lock(data_dir: &Path) -> Option<ServerLock> {
    let bytes = fs::read(data_dir.join(SERVER_LOCK_FILE)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// The recorded `server.lock.json` if its owning process is still running.
pub fn active_server_lock(data_dir: &Path) -> Option<ServerLock> {
    // @sace-calls read_server_lock
    // @sace-calls process_alive
    read_server_lock(data_dir).filter(|lock| lock.pid != 0 && process_alive(lock.pid))
}

/// Remove `server.lock.json` on exit, only when it still belongs to `pid`.
pub fn clear_server_lock(data_dir: &Path, pid: u32) {
    // @sace-calls read_server_lock
    if read_server_lock(data_dir).is_some_and(|lock| lock.pid == pid) {
        let _ = fs::remove_file(data_dir.join(SERVER_LOCK_FILE));
    }
}

/// RAII guard for `<data-dir>/server.lock.json` held by a running `sace-server serve`.
#[derive(Debug)]
pub struct ServerLockGuard {
    data_dir: PathBuf,
    pid: u32,
}

impl ServerLockGuard {
    /// Check for another live `sace-server` holding `<data-dir>/server.lock.json` and claim it.
    pub fn acquire(data_dir: &Path, bind: &str, scheme: &str) -> Result<Self, String> {
        let pid = std::process::id();
        if let Some(existing) = active_server_lock(data_dir)
            && existing.pid != pid
        {
            return Err(format!(
                "another sace-server (pid {}, {}://{}: data-dir {}) is already running",
                existing.pid,
                existing.scheme,
                existing.bind,
                existing.data_dir.display(),
            ));
        }
        let guard = Self {
            data_dir: data_dir.to_path_buf(),
            pid,
        };
        guard.update(bind, scheme)?;
        Ok(guard)
    }

    /// Update `<data-dir>/server.lock.json` with the bound address and scheme.
    pub fn update(&self, bind: &str, scheme: &str) -> Result<(), String> {
        let lock = ServerLock {
            pid: self.pid,
            bind: bind.to_string(),
            scheme: scheme.to_string(),
            data_dir: self.data_dir.clone(),
            started_at_ms: Some(wall_clock_ms()),
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
        };
        write_server_lock(&self.data_dir, &lock)
    }
}

impl Drop for ServerLockGuard {
    fn drop(&mut self) {
        clear_server_lock(&self.data_dir, self.pid);
    }
}

pub use process::process_alive;

#[cfg(test)]
use process::{
    ascii_json, is_proxy_command, parse_etime, ps_program, split_ps_row, windows_command_line,
};
use real_host::RealHost;
#[cfg(test)]
use real_host::backup_files;

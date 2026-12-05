//! Production [`UpgradeHost`] implementation: filesystem backups, binary swap, and process control.

use super::process::{
    force_kill, list_stale_proxies, process_alive, spawn_detached, terminate, wait_exit,
};
use super::{
    Control, ProxyProcess, Restart, SERVE_STATE_FILE, SERVE_STOP_FILE, SMOKE_CHECKS, ServeState,
    UPGRADE_LOCK_FILE, UPGRADE_LOG_FILE, UpgradeConfig, UpgradeHost, check_writable, cli_kind,
    control_for, current_env, file_sha256, read_serve_state, request_stop, utc_stamp,
};
use crate::doctor::{Check, CheckStatus, DoctorConfig, run_runtime_checks};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// The real host: files, processes and the doctor.
pub(super) struct RealHost {
    cfg: UpgradeConfig,
    state: Option<ServeState>,
    control: Control,
    old_pid: Option<u32>,
    old_sha: String,
    new_sha: String,
    stamp: String,
    backup_dir: Option<PathBuf>,
    previous: Option<PathBuf>,
    /// The pid the expected server must NOT have (the one we last stopped).
    stopped_pid: Option<u32>,
    /// The process the last direct [`UpgradeHost::start`] spawned (the server on Unix, its
    /// `cmd.exe` wrapper on Windows), stopped even if it never recorded itself.
    spawned_pid: Option<u32>,
    swap_ms: u64,
    /// [`UPGRADE_LOCK_FILE`], held until the upgrade ends.
    lock: Option<fs::File>,
}

impl RealHost {
    pub(super) fn new(cfg: UpgradeConfig) -> Self {
        let state = read_serve_state(&cfg.data_dir);
        let old_pid = cfg.pid.or_else(|| state.as_ref().map(|s| s.pid));
        let stamp = utc_stamp((cfg.now_ms)());
        Self {
            cfg,
            state,
            control: Control::Direct,
            old_pid,
            old_sha: String::new(),
            new_sha: String::new(),
            stamp,
            backup_dir: None,
            previous: None,
            stopped_pid: None,
            spawned_pid: None,
            swap_ms: 0,
            lock: None,
        }
    }

    fn doctor_config(&self) -> DoctorConfig {
        self.cfg.doctor.clone()
    }

    fn take_lock(&mut self) -> Result<(), String> {
        let path = self.cfg.data_dir.join(UPGRADE_LOCK_FILE);
        let file = fs::File::options()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        match file.try_lock() {
            Ok(()) => {
                self.lock = Some(file);
                Ok(())
            }
            Err(fs::TryLockError::WouldBlock) => Err(format!(
                "another upgrade of `{}` is running",
                self.cfg.data_dir.display()
            )),
            Err(fs::TryLockError::Error(e)) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// The stop file of the server `state` describes (`serve.stop` for older records).
    fn stop_file_of(&self, state: Option<&ServeState>) -> PathBuf {
        state
            .and_then(|s| s.stop_file.clone())
            .unwrap_or_else(|| self.cfg.data_dir.join(SERVE_STOP_FILE))
    }

    /// Stop `pid` through `stop_file`, force-killing it after `--stop-timeout-ms`. The stop file
    /// is removed once it is gone, so the next server it watches (a restart keeps
    /// `$SACE_MANAGED_STOP`) does not exit at once.
    fn stop_pid(&self, pid: u32, stop_file: &Path) -> Result<String, String> {
        if !process_alive(pid) {
            return Ok(format!("pid {pid} was not running"));
        }
        request_stop(stop_file)?;
        let graceful = wait_exit(pid, self.cfg.stop_timeout);
        if !graceful {
            force_kill(pid);
        }
        let gone = graceful || wait_exit(pid, Duration::from_secs(10));
        let _ = fs::remove_file(stop_file);
        match (graceful, gone) {
            (true, _) => Ok(format!("pid {pid} stopped gracefully")),
            (false, true) => Ok(format!(
                "pid {pid} force-stopped after {:?} (servers without upgrade support ignore the stop file)",
                self.cfg.stop_timeout
            )),
            (false, false) => Err(format!("pid {pid} is still running after a forced stop")),
        }
    }

    /// Stop through the supervisor (`sace service` or `--stop-command`), then wait for `pid`.
    fn stop_supervised(&self, pid: Option<u32>) -> Result<String, String> {
        let how = match &self.control {
            Control::Service => {
                crate::service::control(false).map_err(|e| format!("sace service stop: {e}"))?;
                "sace service stop".to_string()
            }
            Control::Commands(command) => {
                run_to_completion(command)?;
                format!("`{}`", command.join(" "))
            }
            Control::Direct => return Err("not a supervised server".to_string()),
        };
        match pid {
            Some(pid) if !wait_exit(pid, self.cfg.stop_timeout) => Err(format!(
                "pid {pid} is still running {:?} after {how}",
                self.cfg.stop_timeout
            )),
            Some(pid) => Ok(format!("pid {pid} stopped by {how}")),
            None => Ok(format!("stopped by {how}")),
        }
    }

    /// Wait until `/healthz` answers (for a server that writes no `serve.json`).
    async fn wait_healthy(&self) -> Result<String, String> {
        let ticks = self.cfg.start_timeout.as_millis() / 250;
        for _ in 0..=ticks {
            if probe_health(&self.cfg.doctor).await {
                return Ok(format!(
                    "{} answers /healthz (the old server records no serve.json)",
                    self.cfg.doctor.url
                ));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Err(format!(
            "the old server did not answer /healthz within {:?}",
            self.cfg.start_timeout
        ))
    }
}

impl UpgradeHost for RealHost {
    fn preflight(&mut self) -> Result<String, String> {
        self.take_lock()?;
        let from = self.cfg.from.clone();
        let unified = cli_kind(&from)?;
        if cli_kind(&self.cfg.binary).map_err(|e| format!("installed binary: {e}"))? != unified {
            return Err(format!(
                "`{}` and `{}` are different CLIs (`sace` vs `sace-server`): install the new \
                 build of the same one",
                from.display(),
                self.cfg.binary.display()
            ));
        }
        self.new_sha = file_sha256(&from).map_err(|e| format!("{}: {e}", from.display()))?;
        self.old_sha = file_sha256(&self.cfg.binary)
            .map_err(|e| format!("installed binary `{}`: {e}", self.cfg.binary.display()))?;
        if self.new_sha == self.old_sha {
            return Err(format!(
                "`{}` is already installed at `{}` (same SHA-256)",
                from.display(),
                self.cfg.binary.display()
            ));
        }
        self.control = control_for(
            self.cfg.stop_command.as_deref(),
            &self.cfg.restart,
            self.state.as_ref().and_then(|s| s.supervisor.as_deref()),
        )?;
        if self.control == Control::Service {
            let managed =
                crate::service::installed_data_dir().map_err(|e| format!("sace service: {e}"))?;
            if !managed.is_some_and(|dir| same_file(&dir, &self.cfg.data_dir)) {
                return Err(format!(
                    "the server says it runs under `sace service`, but no installed service \
                     serves `{}`",
                    self.cfg.data_dir.display()
                ));
            }
        }
        match (&self.control, &self.cfg.restart, &self.state) {
            (Control::Direct, Restart::Recorded, None) => {
                return Err(format!(
                    "no {SERVE_STATE_FILE} in `{}` (the server predates upgrade support): pass \
                     --restart-command <the command that starts it> and --pid <its pid>",
                    self.cfg.data_dir.display()
                ));
            }
            (Control::Direct | Control::Service, Restart::Recorded, Some(state))
                if !same_file(&state.exe, &self.cfg.binary) =>
            {
                return Err(format!(
                    "the server runs `{}`, not `{}`: pass --binary {}",
                    state.exe.display(),
                    self.cfg.binary.display(),
                    state.exe.display()
                ));
            }
            _ => {}
        }
        if self.old_pid.is_none() && !self.cfg.force {
            return Err("no pid to stop: pass --pid, or --force when no server runs".to_string());
        }
        let bin_dir = self
            .cfg
            .binary
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        check_writable(bin_dir)?;
        check_writable(&self.cfg.data_dir.join("backups"))?;
        Ok(format!(
            "new binary {} ({}) replaces {} ({})",
            from.display(),
            short(&self.new_sha),
            self.cfg.binary.display(),
            short(&self.old_sha)
        ))
    }

    async fn healthy_before(&mut self) -> Result<String, String> {
        let mut doctor = self.doctor_config();
        doctor.test_command = None;
        doctor.data_dir = None;
        let report = run_runtime_checks(&doctor).await;
        let failed: Vec<String> = report
            .checks
            .iter()
            .filter(|c| matches!(c.name, "server" | "mcp") && c.status != CheckStatus::Ok)
            .map(|c| format!("{}: {}", c.name, c.detail))
            .collect();
        if failed.is_empty() {
            Ok("running server passes server + mcp".to_string())
        } else {
            Err(failed.join("; "))
        }
    }

    fn stop_old(&mut self) -> Result<String, String> {
        self.stopped_pid = self.old_pid;
        if self.control != Control::Direct {
            return self.stop_supervised(self.old_pid);
        }
        let Some(pid) = self.old_pid else {
            return Ok("no server running (--force)".to_string());
        };
        self.stop_pid(pid, &self.stop_file_of(self.state.as_ref()))
    }

    fn backup(&mut self) -> Result<PathBuf, String> {
        let dir = self
            .cfg
            .data_dir
            .join("backups")
            .join(format!("upgrade-{}", self.stamp));
        // Private: the backup holds `session.key` and `tokens.json`.
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder
            .create(&dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        let mut copied = 0;
        for file in backup_files(&self.cfg.data_dir)? {
            let Some(name) = file.file_name() else {
                continue;
            };
            fs::copy(&file, dir.join(name)).map_err(|e| format!("{}: {e}", file.display()))?;
            copied += 1;
        }
        if copied == 0 {
            return Err(format!(
                "nothing to back up in `{}`",
                self.cfg.data_dir.display()
            ));
        }
        self.backup_dir = Some(dir.clone());
        Ok(dir)
    }

    fn swap(&mut self) -> Result<PathBuf, String> {
        let binary = &self.cfg.binary;
        let mut old_name = binary
            .file_name()
            .map(ToOwned::to_owned)
            .unwrap_or_default();
        old_name.push(format!(".old-{}", self.stamp));
        let previous = binary.with_file_name(old_name);
        let mut tmp_name = binary
            .file_name()
            .map(ToOwned::to_owned)
            .unwrap_or_default();
        tmp_name.push(format!(".new-{}", self.stamp));
        let staged = binary.with_file_name(tmp_name);
        fs::copy(&self.cfg.from, &staged)
            .map_err(|e| format!("staging {}: {e}", staged.display()))?;
        if let Err(e) = rename_with_retry(binary, &previous) {
            let _ = fs::remove_file(&staged);
            return Err(format!("renaming the installed binary: {e}"));
        }
        if let Err(e) = rename_with_retry(&staged, binary) {
            // Put the old binary back where it was.
            let _ = rename_with_retry(&previous, binary);
            let _ = fs::remove_file(&staged);
            return Err(format!("installing the new binary: {e}"));
        }
        self.swap_ms = (self.cfg.now_ms)();
        self.previous = Some(previous.clone());
        Ok(previous)
    }

    fn start(&mut self) -> Result<String, String> {
        if self.control == Control::Service {
            crate::service::control(true).map_err(|e| format!("sace service start: {e}"))?;
            return Ok("started through sace service".to_string());
        }
        let (program, args, cwd, env) = match &self.cfg.restart {
            Restart::Recorded => {
                let state = self.state.as_ref().ok_or("no recorded serve command")?;
                let env = if state.env.is_empty() {
                    current_env()
                } else {
                    state.env.clone()
                };
                (
                    self.cfg.binary.clone(),
                    state.args.clone(),
                    Some(state.cwd.clone()),
                    env,
                )
            }
            Restart::Command(command) => {
                let (program, rest) = command.split_first().ok_or("empty --restart-command")?;
                (PathBuf::from(program), rest.to_vec(), None, current_env())
            }
        };
        let log_path = self.cfg.data_dir.join(UPGRADE_LOG_FILE);
        let cwd = cwd
            .filter(|c| c.is_dir())
            .unwrap_or_else(|| self.cfg.data_dir.clone());
        let pid = spawn_detached(&program, &args, &cwd, &log_path, &env)
            .map_err(|e| format!("cannot start `{}`: {e}", program.display()))?;
        self.spawned_pid = Some(pid);
        Ok(format!(
            "started `{}` (pid {pid}), output appended to {}",
            program.display(),
            log_path.display()
        ))
    }

    async fn wait_started(&mut self, new: bool) -> Result<String, String> {
        if !new && self.state.is_none() {
            // An old server that predates `serve.json` never writes one.
            return self.wait_healthy().await;
        }
        let want = if new {
            self.new_sha.clone()
        } else {
            self.old_sha.clone()
        };
        let ticks = self.cfg.start_timeout.as_millis() / 250;
        let mut last = String::from("no serve.json yet");
        for _ in 0..=ticks {
            if let Some(state) = read_serve_state(&self.cfg.data_dir) {
                if Some(state.pid) == self.stopped_pid {
                    last = format!("serve.json still names the stopped pid {}", state.pid);
                } else if state.exe_sha256 != want {
                    last = format!(
                        "pid {} runs binary {} instead of {}",
                        state.pid,
                        short(&state.exe_sha256),
                        short(&want)
                    );
                } else if probe_health(&self.cfg.doctor).await {
                    self.old_pid = Some(state.pid);
                    return Ok(format!(
                        "pid {} serves binary {} on {}",
                        state.pid,
                        short(&want),
                        state.bind
                    ));
                } else {
                    last = format!("pid {} has not answered /healthz yet", state.pid);
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Err(format!(
            "the server did not come up within {:?}: {last} (see {})",
            self.cfg.start_timeout,
            self.cfg.data_dir.join(UPGRADE_LOG_FILE).display()
        ))
    }

    async fn smoke(&mut self) -> Vec<Check> {
        run_runtime_checks(&self.doctor_config())
            .await
            .checks
            .into_iter()
            .filter(|c| SMOKE_CHECKS.contains(&c.name))
            .collect()
    }

    fn stop_new(&mut self) -> Result<String, String> {
        let recorded = read_serve_state(&self.cfg.data_dir)
            .filter(|s| Some(s.pid) != self.stopped_pid && process_alive(s.pid));
        if self.control != Control::Direct {
            let pid = recorded.as_ref().map(|s| s.pid);
            self.stopped_pid = pid.or(self.stopped_pid);
            return self.stop_supervised(pid);
        }
        let mut done = Vec::new();
        if let Some(state) = &recorded {
            self.stopped_pid = Some(state.pid);
            done.push(self.stop_pid(state.pid, &self.stop_file_of(Some(state)))?);
        }
        // A server that hangs before writing serve.json (or the wrapper that started it).
        if let Some(pid) = self.spawned_pid.take().filter(|pid| process_alive(*pid)) {
            if !wait_exit(pid, Duration::from_secs(2)) {
                force_kill(pid);
                if !wait_exit(pid, Duration::from_secs(10)) {
                    return Err(format!(
                        "started pid {pid} is still running after a forced stop"
                    ));
                }
            }
            done.push(format!("started pid {pid} stopped"));
        }
        Ok(if done.is_empty() {
            "the new server is not running".to_string()
        } else {
            done.join("; ")
        })
    }

    fn restore_binary(&mut self) -> Result<String, String> {
        let Some(previous) = self.previous.clone() else {
            return Ok("binary was not swapped".to_string());
        };
        let binary = &self.cfg.binary;
        if binary.exists() {
            let mut failed_name = binary
                .file_name()
                .map(ToOwned::to_owned)
                .unwrap_or_default();
            failed_name.push(format!(".failed-{}", self.stamp));
            rename_with_retry(binary, &binary.with_file_name(failed_name))
                .map_err(|e| format!("moving the new binary aside: {e}"))?;
        }
        rename_with_retry(&previous, binary)
            .map_err(|e| format!("restoring the old binary: {e}"))?;
        Ok(format!("restored {}", binary.display()))
    }

    fn restore_backup(&mut self) -> Result<String, String> {
        let Some(dir) = self.backup_dir.clone() else {
            return Ok("no backup taken".to_string());
        };
        // SQLite side files the new server created must not be replayed onto the old DB.
        for current in backup_files(&self.cfg.data_dir)? {
            let name = current
                .file_name()
                .map(ToOwned::to_owned)
                .unwrap_or_default();
            if !dir.join(&name).exists() {
                fs::remove_file(&current).map_err(|e| format!("{}: {e}", current.display()))?;
            }
        }
        let mut restored = 0;
        for entry in fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))? {
            let path = entry.map_err(|e| e.to_string())?.path();
            let Some(name) = path.file_name() else {
                continue;
            };
            fs::copy(&path, self.cfg.data_dir.join(name))
                .map_err(|e| format!("{}: {e}", path.display()))?;
            restored += 1;
        }
        Ok(format!(
            "restored {restored} data file(s) from {}",
            dir.display()
        ))
    }

    fn stale_proxies(&mut self, stop: bool) -> Vec<ProxyProcess> {
        let Some(previous) = self.previous.clone() else {
            return Vec::new();
        };
        let since_swap_ms = (self.cfg.now_ms)().saturating_sub(self.swap_ms);
        let mut found = list_stale_proxies(&self.cfg.binary, &previous, since_swap_ms);
        if stop {
            for proxy in &mut found {
                proxy.stopped = terminate(proxy.pid);
            }
        }
        found
    }
}

fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

pub(super) fn same_file(a: &Path, b: &Path) -> bool {
    match (sace_host::canonical_plain(a), sace_host::canonical_plain(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// Run an operator command (`--stop-command`) to completion; `Err` unless it exits 0.
fn run_to_completion(command: &[String]) -> Result<(), String> {
    let (program, args) = command.split_first().ok_or("empty --stop-command")?;
    let out = sace_host::command(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run `{program}`: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "`{}` failed ({}): {}",
            command.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// `/healthz` answers 2xx.
async fn probe_health(doctor: &DoctorConfig) -> bool {
    let cfg = crate::http_client::HttpClientConfig {
        endpoint_url: doctor.url.clone(),
        bearer_token: doctor.token.clone(),
        ca_pem: doctor.ca_pem.clone(),
        max_retries: 0,
    };
    let Ok(client) = crate::http_client::HttpClient::new(&cfg) else {
        return false;
    };
    let url = format!("{}/healthz", doctor.url.trim_end_matches('/'));
    matches!(
        tokio::time::timeout(Duration::from_secs(5), client.request_json(&url, None)).await,
        Ok(Ok((status, _))) if status.is_success()
    )
}

/// The data files an upgrade backs up and restores (top level of the data dir only).
pub(super) fn backup_files(data_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    for entry in fs::read_dir(data_dir).map_err(|e| format!("{}: {e}", data_dir.display()))? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if !path.is_file() {
            continue;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let wanted = [
            ".sace.db",
            ".sace.db-wal",
            ".sace.db-shm",
            ".sace.db-journal",
        ]
        .iter()
        .any(|suffix| name.ends_with(suffix))
            || name.ends_with(".promotion.json")
            || matches!(
                name.as_str(),
                crate::registry::REGISTRY_FILE | "tokens.json" | "session.key"
            );
        if wanted {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

/// Rename, retrying briefly while Windows (antivirus, indexer, a just-exited image) holds the
/// file.
fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut attempt = 0u64;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && attempt < 20 => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => return Err(e),
        }
    }
}

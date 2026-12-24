//! Per-user background service management for `sace server serve`.

use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

mod path_env;

#[derive(Clone, Copy, Debug)]
enum Action {
    Install,
    Uninstall,
    Start,
    Stop,
    Restart,
    Status,
    Logs,
}

/// Run a per-user service management command for the current platform.
pub fn run(args: &[String]) -> io::Result<()> {
    const USAGE: &str = "Usage: sace service <install|uninstall|start|stop|restart|status|logs>";
    let action = match args {
        [] => {
            println!("{USAGE}");
            return Ok(());
        }
        [command] => match command.as_str() {
            "install" => Action::Install,
            "uninstall" => Action::Uninstall,
            "start" => Action::Start,
            "stop" => Action::Stop,
            "restart" => Action::Restart,
            "status" => Action::Status,
            "logs" => Action::Logs,
            "-h" | "--help" | "help" => {
                println!("{USAGE}");
                return Ok(());
            }
            _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE)),
        },
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE)),
    };

    let (home, sace) = service_home()?;
    // Only the Unix unit files carry a `PATH`; the Windows task inherits the user's own.
    let unix_path = || path_env::service_path(std::env::var_os("PATH").as_deref(), &home, &sace);
    let data = sace.join("data");
    let logs = sace.join("logs");
    let executable = std::env::current_exe()?;
    let executable = path_text(&executable)?;
    let command_argv = [
        executable,
        "server",
        "serve",
        "--insecure-http",
        "--data-dir",
        path_text(&data)?,
    ];

    match std::env::consts::OS {
        "linux" => linux::run(action, &home, &command_argv, &unix_path()),
        "macos" => macos::run(action, &home, &logs, &command_argv, &unix_path()),
        "windows" => windows::run(action, &sace, &logs, &command_argv),
        _ => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "sace service supports Linux, macOS, and Windows",
        )),
    }
}

fn path_text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .filter(|text| !text.chars().any(char::is_control))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "service paths must be UTF-8 without control characters: {}",
                    path.display()
                ),
            )
        })
}

fn install_file(path: &Path, contents: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    match OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(mut file) => {
            if let Err(error) = file.write_all(contents.as_bytes()) {
                drop(file);
                let _ = fs::remove_file(path);
                return Err(error);
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            if fs::read_to_string(path)? == contents {
                return Ok(());
            }
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} already exists with different settings", path.display()),
            ))
        }
        Err(error) => Err(error),
    }
}

fn require_managed(path: &Path) -> io::Result<bool> {
    match fs::read_to_string(path) {
        Ok(contents) if contents.contains("Managed by sace service.") => Ok(true),
        Ok(_) => Err(io::Error::other(format!(
            "{} is not managed by sace service",
            path.display()
        ))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn checked(command: &mut Command) -> io::Result<Output> {
    let output = command.output()?;
    if output.status.success() {
        Ok(output)
    } else {
        Err(command_error(command, &output))
    }
}

fn command_error(command: &Command, output: &Output) -> io::Error {
    let error = String::from_utf8_lossy(&output.stderr);
    io::Error::other(format!(
        "{} failed ({}): {}",
        command.get_program().to_string_lossy(),
        output.status,
        error.trim()
    ))
}

fn print_output(output: &Output) -> io::Result<()> {
    io::stdout().write_all(&output.stdout)
}

fn print_logs(paths: &[PathBuf]) -> io::Result<()> {
    for path in paths {
        let file = match fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let mut tail = std::collections::VecDeque::with_capacity(100);
        for line in BufReader::new(file).split(b'\n') {
            if tail.len() == 100 {
                tail.pop_front();
            }
            tail.push_back(line?);
        }
        let mut out = io::stdout().lock();
        writeln!(out, "{}", path.display())?;
        for line in tail {
            out.write_all(&line)?;
            out.write_all(b"\n")?;
        }
    }
    Ok(())
}

/// The supervisor of the server `sace service` installs.
pub const SACE_SERVICE: &str = "sace-service";

/// What supervises this process, as `serve` records it for `upgrade`: [`SACE_SERVICE`] for the
/// server `sace service` runs, the supervisor's name for any other one (which would restart or
/// lose a server stopped behind its back), `None` for a server started by a shell, a script or
/// `sace up`. `serve` reads it first thing, while the parent is most likely still the process
/// that started it.
pub fn supervisor() -> Option<String> {
    match std::env::consts::OS {
        "windows" => std::env::var_os("SACE_SERVICE_SHUTDOWN_FILE").map(|_| SACE_SERVICE.into()),
        "macos" => supervisor_from(
            parent_pid(),
            None,
            std::env::var("XPC_SERVICE_NAME").ok().as_deref(),
            "",
        ),
        "linux" => {
            let ppid = parent_pid();
            let parent = ppid.and_then(|pid| fs::read_to_string(format!("/proc/{pid}/comm")).ok());
            let cgroup = fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
            supervisor_from(ppid, parent.as_deref().map(str::trim), None, &cgroup)
        }
        _ => None,
    }
}

#[cfg(unix)]
#[expect(
    clippy::unnecessary_wraps,
    reason = "same signature as the non-Unix version, which has no parent pid"
)]
fn parent_pid() -> Option<u32> {
    Some(std::os::unix::process::parent_id())
}

#[cfg(not(unix))]
fn parent_pid() -> Option<u32> {
    None
}

/// [`supervisor`] from its inputs: the parent pid, the parent's name (Linux), the launchd job
/// label (macOS) and `/proc/self/cgroup` (Linux).
///
/// A process whose launcher exited is reparented to pid 1 or `systemd --user` too, so the parent
/// alone proves nothing: on Linux a supervised process also sits in a `*.service` cgroup (an
/// orphan stays in its session's `*.scope`); on macOS it carries a real job label, not the
/// `0` / `application.*` label a terminal hands down.
fn supervisor_from(
    ppid: Option<u32>,
    parent: Option<&str>,
    launchd_label: Option<&str>,
    cgroup: &str,
) -> Option<String> {
    let init_child = ppid == Some(1);
    if let Some(label) = launchd_label.filter(|label| {
        init_child && !label.is_empty() && *label != "0" && !label.starts_with("application.")
    }) {
        return Some(if label == macos::LABEL {
            SACE_SERVICE.into()
        } else {
            "launchd".into()
        });
    }
    if !(init_child || parent == Some("systemd")) {
        return None;
    }
    let unit = cgroup
        .lines()
        .filter_map(|line| line.rsplit('/').next())
        .find(|leaf| leaf.ends_with(".service"))?;
    Some(if unit == linux::NAME {
        SACE_SERVICE.into()
    } else {
        parent.unwrap_or("init").to_string()
    })
}

/// The data dir of the installed `sace service` server, `None` when it is not installed.
pub fn installed_data_dir() -> io::Result<Option<PathBuf>> {
    let (home, sace) = service_home()?;
    let definition = match std::env::consts::OS {
        "linux" => linux::unit_path(&home),
        "macos" => macos::plist_path(&home),
        "windows" => sace.join("service.ps1"),
        _ => return Ok(None),
    };
    Ok(require_managed(&definition)?.then(|| sace.join("data")))
}

/// Start or stop the installed `sace service` server through its service manager.
pub fn control(start: bool) -> io::Result<()> {
    run(&[if start { "start" } else { "stop" }.to_string()])
}

fn service_home() -> io::Result<(PathBuf, PathBuf)> {
    let home = std::env::home_dir()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::other("could not locate the current user's home directory"))?;
    let sace = std::env::var_os("SACE_HOME")
        .map(std::path::absolute)
        .transpose()?
        .unwrap_or_else(|| home.join(".sace"));
    Ok((home, sace))
}

/// Wait for a stop request from the Windows Task Scheduler launcher.
pub async fn wait_for_shutdown() {
    if std::env::consts::OS == "windows"
        && let Some(path) = std::env::var_os("SACE_SERVICE_SHUTDOWN_FILE")
        && Path::new(&path).is_absolute()
    {
        loop {
            if matches!(tokio::fs::try_exists(&path).await, Ok(true)) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }
    std::future::pending::<()>().await;
}

mod linux {
    use super::{Action, checked, command_error, install_file, print_output, require_managed};
    use std::fs;
    use std::io;
    use std::path::Path;

    pub(super) const NAME: &str = "sace.service";

    pub(super) fn unit_path(home: &Path) -> std::path::PathBuf {
        let config_home = std::env::var_os("XDG_CONFIG_HOME")
            .map(std::path::PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| home.join(".config"));
        config_home.join("systemd/user").join(NAME)
    }

    pub(super) fn run(action: Action, home: &Path, argv: &[&str], path: &str) -> io::Result<()> {
        let unit = unit_path(home);
        match action {
            Action::Install => {
                install_file(&unit, &render(argv, path))?;
                systemctl(&["daemon-reload"])?;
                systemctl(&["enable", "--now", NAME])?;
            }
            Action::Uninstall => {
                if require_managed(&unit)? {
                    systemctl(&["disable", "--now", NAME])?;
                    fs::remove_file(unit)?;
                    systemctl(&["daemon-reload"])?;
                }
            }
            Action::Start => systemctl(&["start", NAME])?,
            Action::Stop => systemctl(&["stop", NAME])?,
            Action::Restart => systemctl(&["restart", NAME])?,
            Action::Status => {
                let mut command = sace_host::command("systemctl");
                command.args([
                    "--user",
                    "show",
                    "--property=LoadState",
                    "--property=ActiveState",
                    NAME,
                ]);
                let output = command.output()?;
                let stdout = String::from_utf8_lossy(&output.stdout);
                let state = parse_status(&stdout);
                match state {
                    Some("not installed") => println!("not installed"),
                    Some(state) if output.status.success() => println!("{state}"),
                    _ => return Err(command_error(&command, &output)),
                }
            }
            Action::Logs => {
                let output = checked(sace_host::command("journalctl").args([
                    "--user",
                    "--user-unit=sace.service",
                    "--lines=100",
                    "--no-pager",
                ]))?;
                print_output(&output)?;
            }
        }
        Ok(())
    }

    /// Append `value` for a double-quoted systemd value: `\\` and `"` escaped, `%` doubled.
    fn push_escaped(unit: &mut String, value: &str) {
        for ch in value.chars() {
            match ch {
                '\\' | '"' => {
                    unit.push('\\');
                    unit.push(ch);
                }
                '%' => unit.push_str("%%"),
                _ => unit.push(ch),
            }
        }
    }

    fn systemctl(args: &[&str]) -> io::Result<()> {
        checked(sace_host::command("systemctl").arg("--user").args(args))?;
        Ok(())
    }

    pub(super) fn render(argv: &[&str], path: &str) -> String {
        let mut unit = String::from(
            "# Managed by sace service.\n[Unit]\nDescription=SACE server\n\n\
             [Service]\nType=exec\nEnvironment=\"PATH=",
        );
        push_escaped(&mut unit, path);
        unit.push_str("\"\nExecStart=");
        for (index, arg) in argv.iter().enumerate() {
            if index > 0 {
                unit.push(' ');
            }
            unit.push('"');
            if index == 0 {
                unit.push(':');
            }
            push_escaped(&mut unit, arg);
            unit.push('"');
        }
        unit.push_str("\nRestart=on-failure\nRestartSec=2\n\n[Install]\nWantedBy=default.target\n");
        unit
    }

    pub(super) fn parse_status(text: &str) -> Option<&str> {
        if text.lines().any(|line| line == "LoadState=not-found") {
            return Some("not installed");
        }
        text.lines().find_map(|line| {
            line.strip_prefix("ActiveState=").map(|state| match state {
                "active" => "running",
                "inactive" => "stopped",
                "activating" => "starting",
                "deactivating" => "stopping",
                _ => state,
            })
        })
    }
}

mod macos {
    use super::{
        Action, checked, command_error, install_file, path_text, print_logs, require_managed,
    };
    use std::fmt::Write as _;
    use std::fs;
    use std::io;
    use std::path::Path;

    pub(super) const LABEL: &str = "com.sace.server";

    pub(super) fn plist_path(home: &Path) -> std::path::PathBuf {
        home.join("Library/LaunchAgents")
            .join(format!("{LABEL}.plist"))
    }

    pub(super) fn run(
        action: Action,
        home: &Path,
        logs: &Path,
        argv: &[&str],
        path: &str,
    ) -> io::Result<()> {
        let stdout = logs.join("server.out.log");
        let stderr = logs.join("server.err.log");
        if matches!(action, Action::Logs) {
            return print_logs(&[stdout, stderr]);
        }

        let plist = plist_path(home);
        let uid = checked(sace_host::command("/usr/bin/id").arg("-u"))?;
        let uid = String::from_utf8_lossy(&uid.stdout).trim().to_string();
        // An Aqua login has `gui/<uid>`; an SSH-only or headless session does not, and the agent
        // lives in `user/<uid>` there. Status and stop search both, so an agent bootstrapped
        // over SSH is still found (and never loaded twice) from a later GUI login.
        let gui = domain_exists(&format!("gui/{uid}"))?;
        let domains = launchd_domains(&uid, gui);

        match action {
            Action::Install => {
                fs::create_dir_all(logs)?;
                install_file(
                    &plist,
                    &render(argv, path_text(&stdout)?, path_text(&stderr)?, path),
                )?;
                start(&domains, &plist)?;
            }
            Action::Uninstall => {
                if require_managed(&plist)? {
                    stop(&domains)?;
                    fs::remove_file(plist)?;
                }
            }
            Action::Start => start(&domains, &plist)?,
            Action::Stop => {
                if require_managed(&plist)? {
                    stop(&domains)?;
                }
            }
            Action::Restart => {
                if require_managed(&plist)? {
                    stop(&domains)?;
                }
                start(&domains, &plist)?;
            }
            Action::Status => {
                if let Some(output) = loaded(&domains)? {
                    let raw = String::from_utf8_lossy(&output.stdout);
                    let state = parse_status(&raw).ok_or_else(|| {
                        io::Error::other("launchctl did not report a service state")
                    })?;
                    println!("{state}");
                } else if plist.try_exists()? {
                    println!("stopped");
                } else {
                    println!("not installed");
                }
            }
            Action::Logs => {}
        }
        Ok(())
    }

    /// The launchd domains that may hold the agent, the one a new agent is bootstrapped into
    /// first: `gui/<uid>` when that domain exists, then `user/<uid>`.
    pub(super) fn launchd_domains(uid: &str, gui_exists: bool) -> Vec<String> {
        let user = format!("user/{uid}");
        if gui_exists {
            vec![format!("gui/{uid}"), user]
        } else {
            vec![user]
        }
    }

    /// `launchctl print <domain>` succeeds (it exits `112` for a domain that does not exist).
    fn domain_exists(domain: &str) -> io::Result<bool> {
        let output = sace_host::command("/bin/launchctl")
            .args(["print", domain])
            .output()?;
        Ok(output.status.success())
    }

    fn start(domains: &[String], plist: &Path) -> io::Result<()> {
        if !require_managed(plist)? {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "run sace service install first",
            ));
        }
        if loaded(domains)?.is_none()
            && let Some(domain) = domains.first()
        {
            checked(
                sace_host::command("/bin/launchctl")
                    .args(["bootstrap", domain])
                    .arg(plist),
            )?;
        }
        Ok(())
    }

    fn stop(domains: &[String]) -> io::Result<()> {
        for domain in domains {
            let target = format!("{domain}/{LABEL}");
            if status(&target)?.is_some() {
                checked(sace_host::command("/bin/launchctl").args(["bootout", &target]))?;
            }
        }
        Ok(())
    }

    /// `launchctl print` of the agent in the first of `domains` that holds it.
    fn loaded(domains: &[String]) -> io::Result<Option<std::process::Output>> {
        for domain in domains {
            if let Some(output) = status(&format!("{domain}/{LABEL}"))? {
                return Ok(Some(output));
            }
        }
        Ok(None)
    }

    fn status(target: &str) -> io::Result<Option<std::process::Output>> {
        let mut command = sace_host::command("/bin/launchctl");
        command.args(["print", target]);
        let output = command.output()?;
        if output.status.success() {
            Ok(Some(output))
        } else if is_missing(
            output.status.code(),
            &String::from_utf8_lossy(&output.stderr),
        ) {
            Ok(None)
        } else {
            Err(command_error(&command, &output))
        }
    }

    /// A failed `launchctl print` that means "not loaded": exit `113` (no such service) or `112`
    /// (no such domain, e.g. `gui/<uid>` over SSH), or older releases' stderr saying so.
    pub(super) fn is_missing(code: Option<i32>, stderr: &str) -> bool {
        let stderr = stderr.to_ascii_lowercase();
        matches!(code, Some(112 | 113))
            || stderr.contains("could not find service")
            || stderr.contains("could not find domain")
    }

    pub(super) fn render(argv: &[&str], stdout: &str, stderr: &str, path: &str) -> String {
        let mut plist = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
             \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <!-- Managed by sace service. -->\n\
             <plist version=\"1.0\"><dict>\n\
             <key>Label</key><string>{LABEL}</string>\n\
             <key>RunAtLoad</key><true/>\n\
             <key>KeepAlive</key><true/>\n\
             <key>EnvironmentVariables</key><dict>\n\
             <key>PATH</key><string>{}</string>\n\
             </dict>\n\
             <key>ProgramArguments</key><array>\n",
            escape_xml(path)
        );
        for arg in argv {
            let _ = writeln!(plist, "<string>{}</string>", escape_xml(arg));
        }
        let _ = writeln!(
            plist,
            "</array>\n<key>StandardOutPath</key><string>{}</string>\n\
             <key>StandardErrorPath</key><string>{}</string>\n</dict></plist>",
            escape_xml(stdout),
            escape_xml(stderr)
        );
        plist
    }

    fn escape_xml(value: &str) -> String {
        value
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&apos;")
    }

    pub(super) fn parse_status(text: &str) -> Option<&str> {
        text.lines().find_map(|line| {
            line.trim()
                .strip_prefix("state = ")
                .map(|state| match state {
                    "not running" => "stopped",
                    "spawn scheduled" => "starting",
                    _ => state,
                })
        })
    }
}

mod windows {
    use super::{
        Action, checked, install_file, path_text, print_logs, print_output, require_managed,
    };
    use std::fs;
    use std::io;
    use std::path::Path;

    const MANAGE_TASK: &str = r"
$ErrorActionPreference = 'Stop'
$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
$name = 'SACE server ' + $sid
$task = Get-ScheduledTask -TaskName $name -ErrorAction SilentlyContinue
function Stop-SaceTask {
    if ($task.State -eq 'Running') {
        for ($i = 0; $i -lt 150; $i++) {
            if ((Get-ScheduledTask -TaskName $name).State -ne 'Running') { return }
            [IO.File]::WriteAllText($env:SACE_SERVICE_SHUTDOWN_FILE, 'stop')
            Start-Sleep -Milliseconds 200
        }
        throw 'Timed out waiting for the SACE scheduled task to stop.'
    }
}
switch ($env:SACE_SERVICE_ACTION) {
    'install' {
        if (-not $task) {
            $commandLine = '-NoProfile -NonInteractive -ExecutionPolicy RemoteSigned -File ' +
                [char]34 + $env:SACE_SERVICE_SCRIPT + [char]34
            $run = New-ScheduledTaskAction -Execute ($PSHOME + '\powershell.exe') -Argument $commandLine
            $trigger = New-ScheduledTaskTrigger -AtLogOn -User $sid
            $principal = New-ScheduledTaskPrincipal -UserId $sid -LogonType Interactive -RunLevel Limited
            $options = @{
                ExecutionTimeLimit = [TimeSpan]::Zero
                AllowStartIfOnBatteries = $true
                DontStopIfGoingOnBatteries = $true
                MultipleInstances = 'IgnoreNew'
            }
            $settings = New-ScheduledTaskSettingsSet @options
            $registration = @{
                TaskName = $name
                Action = $run
                Trigger = $trigger
                Principal = $principal
                Settings = $settings
            }
            Register-ScheduledTask @registration | Out-Null
        }
        Start-ScheduledTask -TaskName $name
    }
    'uninstall' {
        if ($task) {
            Stop-SaceTask
            Unregister-ScheduledTask -InputObject $task -Confirm:$false
        }
    }
    'start' { Start-ScheduledTask -TaskName $name }
    'stop' { Stop-SaceTask }
    'restart' {
        Stop-SaceTask
        Start-ScheduledTask -TaskName $name
    }
    'status' {
        if ($task) {
            switch ($task.State.ToString()) {
                'Ready' { 'stopped' }
                default { $task.State.ToString().ToLowerInvariant() }
            }
        } else { 'not installed' }
    }
}
";

    pub(super) fn run(
        action: Action,
        sace: &Path,
        logs: &Path,
        argv: &[&str; 6],
    ) -> io::Result<()> {
        let script = sace.join("service.ps1");
        let shutdown = sace.join("service.stop");
        let stdout = logs.join("server.out.log");
        let stderr = logs.join("server.err.log");
        let operation = match action {
            Action::Install => {
                fs::create_dir_all(logs)?;
                install_file(
                    &script,
                    &render(
                        argv,
                        path_text(&stdout)?,
                        path_text(&stderr)?,
                        path_text(&shutdown)?,
                    ),
                )?;
                "install"
            }
            Action::Uninstall => {
                if !require_managed(&script)? {
                    return Ok(());
                }
                "uninstall"
            }
            Action::Start => "start",
            Action::Stop => "stop",
            Action::Restart => "restart",
            Action::Status => "status",
            Action::Logs => return print_logs(&[stdout, stderr]),
        };
        let output = checked(
            sace_host::command("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", MANAGE_TASK])
                .env("SACE_SERVICE_ACTION", operation)
                .env("SACE_SERVICE_SCRIPT", &script)
                .env("SACE_SERVICE_SHUTDOWN_FILE", &shutdown),
        )?;
        if matches!(action, Action::Uninstall) {
            fs::remove_file(script)?;
        }
        print_output(&output)
    }

    pub(super) fn render(argv: &[&str; 6], stdout: &str, stderr: &str, shutdown: &str) -> String {
        let [program, tail @ ..] = argv;
        let arguments = tail
            .iter()
            .map(|arg| format!("\"{arg}\""))
            .collect::<Vec<_>>()
            .join(" ");
        format!(
            "\u{feff}# Managed by sace service.\r\n\
             $ErrorActionPreference = 'Stop'\r\n\
             $env:SACE_SERVICE_SHUTDOWN_FILE = {}\r\n\
             [IO.File]::Delete($env:SACE_SERVICE_SHUTDOWN_FILE)\r\n\
             try {{\r\n\
                 $server = Start-Process -FilePath {} -ArgumentList {} -NoNewWindow -Wait -PassThru \
                 -RedirectStandardOutput {} -RedirectStandardError {}\r\n\
                 exit $server.ExitCode\r\n\
             }} finally {{\r\n\
                 [IO.File]::Delete($env:SACE_SERVICE_SHUTDOWN_FILE)\r\n\
             }}\r\n",
            ps_literal(shutdown),
            ps_literal(program),
            ps_literal(&arguments),
            ps_literal(stdout),
            ps_literal(stderr),
        )
    }

    fn ps_literal(value: &str) -> String {
        format!("'{}'", value.replace('\'', "''"))
    }
}

#[cfg(test)]
mod tests {
    use super::{SACE_SERVICE, linux, macos, supervisor_from, windows};

    #[test]
    fn supervisor_names_the_sace_service_another_supervisor_or_none() {
        let user_unit = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/sace.service\n";
        let shell = "0::/user.slice/user-1000.slice/session-2.scope\n";
        let other = "0::/system.slice/other.service\n";
        assert_eq!(
            supervisor_from(Some(812), Some("systemd"), None, user_unit).as_deref(),
            Some(SACE_SERVICE)
        );
        assert_eq!(
            supervisor_from(Some(1), Some("systemd"), None, other).as_deref(),
            Some("systemd")
        );
        assert_eq!(supervisor_from(Some(4242), Some("bash"), None, shell), None);
        assert_eq!(
            supervisor_from(Some(1), None, Some("com.sace.server"), "").as_deref(),
            Some(SACE_SERVICE)
        );
        assert_eq!(
            supervisor_from(Some(1), None, Some("com.example.agent"), "").as_deref(),
            Some("launchd")
        );
        assert_eq!(
            supervisor_from(Some(530), None, Some("application.com.apple.Terminal"), ""),
            None,
            "a terminal's launchd label is inherited, not a supervisor"
        );
        // Orphans of a launcher that exited are reparented, but are not supervised.
        assert_eq!(
            supervisor_from(Some(812), Some("systemd"), None, shell),
            None,
            "a `nohup ... &` server adopted by systemd --user stays in its session scope"
        );
        assert_eq!(supervisor_from(Some(1), None, None, "0::/\n"), None);
        assert_eq!(
            supervisor_from(
                Some(1),
                None,
                Some("application.com.googlecode.iterm2.1"),
                ""
            ),
            None
        );
        assert_eq!(supervisor_from(Some(1), None, Some("0"), ""), None);
    }

    #[test]
    fn systemd_unit_escapes_each_argument_and_disables_environment_expansion() {
        let binary = "/home/Names & Spaces/sace";
        let data = "/home/Names & Spaces/\"quoted\"\\$HOME%h";
        let unit = linux::render(
            &[binary, "server", "serve", "--data-dir", data],
            "/home/u/.cargo/bin:/odd \"dir\"%p:/usr/bin",
        );

        assert!(unit.contains(concat!(
            "ExecStart=\":/home/Names & Spaces/sace\" \"server\" \"serve\" \"--data-dir\" ",
            "\"/home/Names & Spaces/\\\"quoted\\\"\\\\$HOME%%h\"\n"
        )));
        assert!(unit.contains("WantedBy=default.target\n"));
        assert!(
            unit.contains("Environment=\"PATH=/home/u/.cargo/bin:/odd \\\"dir\\\"%%p:/usr/bin\"\n")
        );
    }

    #[test]
    fn launchd_plist_keeps_paths_as_separate_escaped_xml_values() {
        let plist = macos::render(
            &["/Users/A & B/sace", "serve", "<\"it's a path\">"],
            "/a & b/stdout",
            "/a & b/stderr",
            "/Users/A & B/.cargo/bin:/usr/bin",
        );
        assert!(plist.contains("<key>Label</key><string>com.sace.server</string>"));
        assert!(plist.contains(concat!(
            "<string>/Users/A &amp; B/sace</string>\n",
            "<string>serve</string>\n",
            "<string>&lt;&quot;it&apos;s a path&quot;&gt;</string>\n"
        )));
        assert!(plist.contains("<string>/a &amp; b/stdout</string>"));
        assert!(plist.contains("<string>/a &amp; b/stderr</string>"));
        assert!(plist.contains(concat!(
            "<key>EnvironmentVariables</key><dict>\n",
            "<key>PATH</key><string>/Users/A &amp; B/.cargo/bin:/usr/bin</string>\n"
        )));
    }

    #[test]
    fn task_script_quotes_windows_paths_with_spaces_and_apostrophes() {
        let script = windows::render(
            &[
                r"C:\Users\A & B's\sace.exe",
                "server",
                "serve",
                "--insecure-http",
                "--data-dir",
                r"C:\Users\A & B's\.sace\data",
            ],
            r"C:\Users\A & B's\stdout.log",
            r"C:\Users\A & B's\stderr.log",
            r"C:\Users\A & B's\service.stop",
        );
        assert!(script.starts_with('\u{feff}'));
        assert!(script.contains(r"-FilePath 'C:\Users\A & B''s\sace.exe'"));
        assert!(script.contains(r#""--data-dir" "C:\Users\A & B''s\.sace\data"'"#));
        assert!(script.contains(r"-RedirectStandardError 'C:\Users\A & B''s\stderr.log'"));
    }

    #[test]
    fn status_distinguishes_running_stopped_and_missing_services() {
        assert_eq!(
            linux::parse_status("LoadState=loaded\nActiveState=active\n"),
            Some("running")
        );
        assert_eq!(
            linux::parse_status("LoadState=loaded\nActiveState=inactive\n"),
            Some("stopped")
        );
        assert_eq!(
            linux::parse_status("LoadState=not-found\nActiveState=inactive\n"),
            Some("not installed")
        );
        assert_eq!(linux::parse_status("Failed to connect to bus"), None);
        assert_eq!(
            macos::parse_status("gui/501/com.sace.server = {\n\tstate = running\n}"),
            Some("running")
        );
        assert_eq!(
            macos::parse_status("\tstate = not running"),
            Some("stopped")
        );
        assert_eq!(macos::parse_status("Could not find service"), None);
    }

    /// #221: an SSH or headless session has no `gui/<uid>` domain, so the agent goes to
    /// `user/<uid>`; `launchctl print` reports a missing service or domain by exit status.
    #[test]
    fn launchd_falls_back_to_the_user_domain_and_reads_missing_from_exit_codes() {
        assert_eq!(macos::launchd_domains("501", true), ["gui/501", "user/501"]);
        assert_eq!(macos::launchd_domains("501", false), ["user/501"]);
        assert!(macos::is_missing(Some(113), ""));
        assert!(macos::is_missing(
            Some(112),
            "Bad request.\nCould not find domain for user gui: 501"
        ));
        assert!(macos::is_missing(
            Some(1),
            "Could not find service \"com.sace.server\" in domain for uid: 501"
        ));
        assert!(!macos::is_missing(
            Some(1),
            "Could not print domain: 1: Operation not permitted"
        ));
        assert!(!macos::is_missing(None, ""));
    }
}

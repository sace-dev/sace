//! Process spawning, termination, and stale-proxy discovery for `sace-server upgrade`.

use super::ProxyProcess;
use super::real_host::same_file;
use serde_json::Value;
use std::collections::BTreeMap;
#[cfg(not(windows))]
use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

/// Start `program args` in `cwd` with exactly the environment `env` so it outlives this
/// process, appending its stdout and stderr to `log`. Returns the started process's pid.
///
/// On Windows a plain `CreateProcess` child inherits EVERY inheritable handle of this process,
/// including a stdout pipe that whoever runs `upgrade` (a script, an agent's tool) is reading
/// to EOF: they would hang until the restarted server exits. So the server is created through
/// WMI (`Win32_Process.Create`) instead: no inherited handles, outside this process tree and its
/// job object, with `env` passed as its `Win32_ProcessStartup.EnvironmentVariables`. WMI cannot
/// redirect output, so `cmd /c ... >> log 2>&1` does (see [`windows_command_line`]). The
/// request travels to PowerShell as ASCII JSON on stdin, never through a command line.
#[cfg(windows)]
pub(super) fn spawn_detached(
    program: &Path,
    args: &[String],
    cwd: &Path,
    log: &Path,
    env: &BTreeMap<String, String>,
) -> Result<u32, String> {
    use std::io::Write as _;
    const SCRIPT: &str = "$ErrorActionPreference = 'Stop'; \
        $d = [Console]::In.ReadToEnd() | ConvertFrom-Json; \
        $startup = New-CimInstance -ClassName Win32_ProcessStartup -ClientOnly \
            -Property @{ EnvironmentVariables = [string[]]$d.env }; \
        $r = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{ \
            CommandLine = $d.line; CurrentDirectory = $d.cwd; ProcessStartupInformation = $startup }; \
        if ($r.ReturnValue -ne 0) { [Console]::Error.WriteLine(\"Win32_Process.Create returned $($r.ReturnValue)\"); exit 1 }; \
        $r.ProcessId";
    let request = serde_json::json!({
        "line": windows_command_line(program, args, log)?,
        "cwd": cwd.to_string_lossy(),
        "env": env.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>(),
    });
    let mut child = sace_host::command("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run powershell: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(ascii_json(&request).as_bytes())
            .map_err(|e| format!("powershell stdin: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| format!("powershell: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .parse()
        .map_err(|_| {
            format!(
                "unexpected Win32_Process.Create output: {}",
                String::from_utf8_lossy(&out.stdout).trim()
            )
        })
}

/// JSON with every non-ASCII character `\u`-escaped, so no console code page can mangle it.
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "Windows-only upgrade staging helper")
)]
pub(super) fn ascii_json(value: &Value) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    for c in value.to_string().chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            let mut units = [0u16; 2];
            for unit in c.encode_utf16(&mut units) {
                let _ = write!(out, "\\u{unit:04x}");
            }
        }
    }
    out
}

/// `cmd.exe /d /s /c ""<program>" "<arg>" ... >> "<log>" 2>&1"`: `/s` strips exactly the outer
/// quotes, so every quoted word may contain spaces and `& | < > ^`. cmd.exe tracks quotes
/// without escapes and expands `%VAR%` even inside them, so a word with `"`, `%`, a line break
/// or NUL is refused. A trailing `\` is doubled so the program's argv parser does not read it as
/// escaping the closing quote.
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "Windows-only upgrade staging helper")
)]
pub(super) fn windows_command_line(
    program: &Path,
    args: &[String],
    log: &Path,
) -> Result<String, String> {
    let program = program.to_string_lossy();
    let log = log.to_string_lossy();
    let words = std::iter::once(program.as_ref())
        .chain(args.iter().map(String::as_str))
        .chain(std::iter::once(log.as_ref()));
    for word in words {
        if let Some(bad) = word
            .chars()
            .find(|c| matches!(c, '"' | '%' | '\r' | '\n' | '\0'))
        {
            return Err(format!(
                "cannot pass `{}` through cmd.exe (it contains {:?})",
                word.escape_debug(),
                bad
            ));
        }
    }
    let quote = |word: &str| {
        let trailing = word.len() - word.trim_end_matches('\\').len();
        format!("\"{word}{}\"", "\\".repeat(trailing))
    };
    let inner = std::iter::once(program.as_ref())
        .chain(args.iter().map(String::as_str))
        .map(quote)
        .collect::<Vec<_>>()
        .join(" ");
    Ok(format!("cmd.exe /d /s /c \"{inner} >> \"{log}\" 2>&1\""))
}

/// Start `program args` in `cwd` with exactly the environment `env`, in its own process group
/// so it outlives this process, with stdout and stderr appended to `log` (Unix descriptors are
/// close-on-exec, so nothing else leaks into it). Returns the pid.
#[cfg(unix)]
pub(super) fn spawn_detached(
    program: &Path,
    args: &[String],
    cwd: &Path,
    log: &Path,
    env: &BTreeMap<String, String>,
) -> Result<u32, String> {
    use std::os::unix::process::CommandExt;
    let out = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .map_err(|e| format!("{}: {e}", log.display()))?;
    let err = out.try_clone().map_err(|e| e.to_string())?;
    let child = sace_host::command(program)
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err))
        .process_group(0)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok(reap_in_background(child))
}

/// Wait for `child` on a background thread, so a server this process starts and later stops
/// (a rollback) is reaped instead of lingering as a zombie that still looks alive.
#[cfg(unix)]
fn reap_in_background(mut child: std::process::Child) -> u32 {
    let pid = child.id();
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    pid
}

/// `true` while `pid` is running (or a not-yet-reaped zombie): the ONE portable probe,
/// [`sace_host::pid_alive`].
pub fn process_alive(pid: u32) -> bool {
    sace_host::pid_alive(pid)
}

pub(super) fn wait_exit(pid: u32, timeout: Duration) -> bool {
    let ticks = timeout.as_millis() / 200;
    for _ in 0..=ticks {
        if !process_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    false
}

/// End `pid` and its children (the `kill_tree` pattern of `sace-mcp`'s test runner): `taskkill
/// /T /F` on Windows; `SIGTERM` (which `serve` drains on), then `SIGKILL` elsewhere.
pub(super) fn force_kill(pid: u32) {
    #[cfg(windows)]
    {
        let _ = sace_host::command("taskkill")
            .args(["/T", "/F", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        for signal in ["-TERM", "-KILL"] {
            let _ = sace_host::command("kill")
                .args([signal, &pid.to_string()])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            if wait_exit(pid, Duration::from_secs(5)) {
                return;
            }
        }
    }
}

/// Stop one proxy (it has no children); `true` when it is gone.
pub(super) fn terminate(pid: u32) -> bool {
    #[cfg(windows)]
    let _ = sace_host::command("taskkill")
        .args(["/F", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    #[cfg(unix)]
    let _ = sace_host::command("kill")
        .args(["-TERM", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    wait_exit(pid, Duration::from_secs(5))
}

/// Stdio proxies still running the binary that `binary` replaced: those whose image is the
/// renamed `previous` file (Linux reads the exact image from `/proc`), or, where the image is
/// not exact (Windows, macOS), those started more than `since_swap_ms` ago.
pub(super) fn list_stale_proxies(
    binary: &Path,
    previous: &Path,
    since_swap_ms: u64,
) -> Vec<ProxyProcess> {
    host_processes()
        .into_iter()
        .filter(|p| is_proxy_command(&p.command))
        .filter(|p| {
            let image = p.exe.as_deref().map(Path::new);
            let ours = image.is_none_or(|exe| same_file(exe, binary) || same_file(exe, previous));
            let old_image = image.is_some_and(|exe| same_file(exe, previous));
            let started_before_swap = p.age_ms.is_some_and(|age| age > since_swap_ms);
            ours && (old_image || (!p.exact_image && started_before_swap))
        })
        .map(|p| ProxyProcess {
            pid: p.pid,
            command: p.command,
            stopped: false,
        })
        .collect()
}

/// `true` for a stdio MCP proxy command line: `sace-server[.exe] proxy ...`,
/// `sace[.exe] server proxy ...` or `sace[.exe] mcp ...` (Windows or Unix paths on any host).
pub(super) fn is_proxy_command(command: &str) -> bool {
    let words = split_command(command);
    let Some((program, rest)) = words.split_first() else {
        return false;
    };
    let name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let name = name.strip_suffix(".exe").unwrap_or(&name);
    let rest: Vec<&str> = rest.iter().map(String::as_str).collect();
    match name {
        "sace" => matches!(rest.as_slice(), ["mcp", ..] | ["server", "proxy", ..]),
        _ if name.starts_with("sace-server") => {
            matches!(rest.as_slice(), ["proxy", ..] | ["server", "proxy", ..])
        }
        _ => false,
    }
}

/// Whitespace split that keeps `"quoted paths with spaces"` together (Windows command lines).
fn split_command(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for c in command.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// One process of [`host_processes`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct HostProcess {
    pid: u32,
    exe: Option<String>,
    command: String,
    /// Upper bound of the process's age.
    age_ms: Option<u64>,
    /// `exe` is the running image itself (it follows the rename of the old binary), so the image
    /// alone tells old from new.
    exact_image: bool,
}

#[cfg(windows)]
fn host_processes() -> Vec<HostProcess> {
    let script = "Get-CimInstance Win32_Process -Filter \"Name like 'sace-server%' or Name = 'sace.exe'\" | \
                  ForEach-Object { [pscustomobject]@{ pid = $_.ProcessId; exe = $_.ExecutablePath; \
                  command = $_.CommandLine; age_ms = [int64]((Get-Date) - $_.CreationDate).TotalMilliseconds } } | \
                  ConvertTo-Json -Compress";
    let Ok(out) = sace_host::command("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_slice::<Value>(&out.stdout) else {
        return Vec::new();
    };
    let rows = match value {
        Value::Array(rows) => rows,
        row @ Value::Object(_) => vec![row],
        _ => Vec::new(),
    };
    rows.iter()
        .filter_map(|row| {
            Some(HostProcess {
                pid: u32::try_from(row.get("pid")?.as_u64()?).ok()?,
                exe: row
                    .get("exe")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
                command: row.get("command").and_then(Value::as_str)?.to_string(),
                age_ms: row.get("age_ms").and_then(Value::as_u64),
                exact_image: false,
            })
        })
        .collect()
}

#[cfg(unix)]
fn host_processes() -> Vec<HostProcess> {
    // POSIX `-A` first. A BusyBox `ps` lists every process without it, may print headers and may
    // not know `etime` (the age is then unknown; Linux still names the exact image), so retry
    // with plainer forms while one fails or yields no rows.
    let Some((text, with_etime)) = [
        (&["-A", "-o", "pid=,etime=,args="][..], true),
        (&["-o", "pid,etime,args"][..], true),
        (&["-o", "pid,args"][..], false),
    ]
    .into_iter()
    .find_map(|(args, with_etime)| {
        let out = sace_host::command("ps")
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        (out.status.success()
            && text
                .lines()
                .any(|line| split_ps_row(line, with_etime).is_some()))
        .then_some((text, with_etime))
    }) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let (pid, etime, args) = split_ps_row(line, with_etime)?;
            // `etime` truncates to whole seconds: the process may be up to 999 ms older.
            let age_ms = parse_etime(etime).map(|s| s * 1000 + 999);
            // Linux names the running image, renamed or not. Elsewhere the absolute program at
            // the front of the command line (an install path may hold spaces) names the binary
            // (other installations are left alone); a bare `sace-server` found on PATH cannot be
            // told apart and counts as ours.
            let image = fs::read_link(format!("/proc/{pid}/exe")).ok().map(|path| {
                let path = path.to_string_lossy().into_owned();
                path.strip_suffix(" (deleted)")
                    .map(str::to_owned)
                    .unwrap_or(path)
            });
            let exact_image = image.is_some();
            let (program, command) = ps_program(args, Path::is_file);
            Some(HostProcess {
                pid,
                exe: image.or(program),
                command,
                age_ms,
                exact_image,
            })
        })
        .collect()
}

/// `ps` elapsed time `[[dd-]hh:]mm:ss` in seconds.
#[cfg_attr(
    not(unix),
    allow(dead_code, reason = "Unix-only process lifecycle helper")
)]
pub(super) fn parse_etime(etime: &str) -> Option<u64> {
    let (days, clock) = match etime.split_once('-') {
        Some((d, rest)) => (d.parse::<u64>().ok()?, rest),
        None => (0, etime),
    };
    let fields: Vec<u64> = clock
        .split(':')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    let (h, m, s) = match fields.as_slice() {
        [m, s] => (0, *m, *s),
        [h, m, s] => (*h, *m, *s),
        _ => return None,
    };
    Some(((days * 24 + h) * 60 + m) * 60 + s)
}

/// One `ps -o pid,etime,args` row (`with_etime`) or `ps -o pid,args` row as `(pid, etime, args)`,
/// `args` verbatim so an install path with spaces survives and `etime` empty without that
/// column; `None` for a header or malformed row.
#[cfg_attr(
    not(unix),
    allow(dead_code, reason = "Unix-only process lifecycle helper")
)]
pub(super) fn split_ps_row(line: &str, with_etime: bool) -> Option<(u32, &str, &str)> {
    let (pid, rest) = line.trim_start().split_once(char::is_whitespace)?;
    let pid = pid.parse().ok()?;
    let rest = rest.trim_start();
    let (etime, args) = if with_etime {
        rest.split_once(char::is_whitespace).unwrap_or((rest, ""))
    } else {
        ("", rest)
    };
    Some((pid, etime, args.trim()))
}

/// The absolute program an unquoted Unix `args` line starts with, and the line with that program
/// double-quoted when it holds spaces (so [`split_command`] keeps it one word): the shortest
/// space-separated prefix `is_file` accepts (`/Users/A B/sace-server proxy` ->
/// `/Users/A B/sace-server`), else the first word. No program for a relative one.
#[cfg_attr(
    not(unix),
    allow(dead_code, reason = "Unix-only process lifecycle helper")
)]
pub(super) fn ps_program(args: &str, is_file: impl Fn(&Path) -> bool) -> (Option<String>, String) {
    if !args.starts_with('/') {
        return (None, args.to_string());
    }
    let program = args
        .match_indices(' ')
        .map(|(end, _)| &args[..end])
        .chain(std::iter::once(args))
        .find(|prefix| is_file(Path::new(prefix)))
        .unwrap_or_else(|| args.split(' ').next().unwrap_or(args));
    let command = if program.contains(' ') && !program.contains('"') {
        format!("\"{program}\"{}", &args[program.len()..])
    } else {
        args.to_string()
    };
    (Some(program.to_string()), command)
}

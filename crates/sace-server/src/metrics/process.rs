//! Process-tree RSS and CPU sampler (Linux `/proc`, Unix `ps`, Windows CIM/WMI).

use std::collections::BTreeMap;

/// Minimum spacing between two process samples, so scrape bursts cannot fork-storm `ps`.
pub const PROCESS_SAMPLE_MIN_INTERVAL_MS: u64 = 1_000;

/// Linux reports `/proc/<pid>/stat` CPU times in `USER_HZ` ticks, fixed at 100 by the ABI.
#[cfg(any(not(windows), test))]
const PROC_STAT_TICKS_PER_SEC: u64 = 100;

/// One reading of the server process tree's resident memory and cumulative CPU time.
///
/// `rss_bytes` stays the whole-tree total (server plus every live descendant), so the
/// `sace_process_rss_bytes` gauge keeps its meaning; the split fields explain where it goes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessSample {
    /// Resident set size of the server and all live descendants in bytes.
    pub rss_bytes: u64,
    /// User + system CPU time of the server and all live descendants in microseconds.
    pub cpu_micros: u64,
    /// Resident set size of the `sace-server` process alone in bytes.
    pub server_rss_bytes: u64,
    /// Summed resident set size of every live descendant (adapter) process in bytes.
    pub adapters_rss_bytes: u64,
    /// Number of live descendant processes found under the server.
    pub adapter_process_count: u64,
    /// Descendants grouped by readable process label, largest RSS first.
    pub adapter_groups: Vec<ProcessGroupUsage>,
}

/// Live descendant processes sharing one readable label (e.g. `node (adapters/ts)`).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ProcessGroupUsage {
    /// Readable label: binary basename, or `interpreter (adapters/<dir>)` for scripts.
    pub name: String,
    /// Live processes carrying this label.
    pub count: usize,
    /// Summed resident set size of those processes in bytes.
    pub rss_bytes: u64,
}

/// Distinct descendant labels reported before the smallest groups fold into `other`.
pub(super) const MAX_PROCESS_GROUPS: usize = 24;

/// Interpreters whose readable label also names the adapter directory or script they run.
const INTERPRETER_NAMES: [&str; 10] = [
    "node", "nodejs", "bun", "deno", "python", "pypy", "ruby", "java", "php", "tsx",
];

/// Accumulates one process-tree walk: the server's own usage plus each live descendant.
pub(super) struct ProcessTreeTotals {
    sample: ProcessSample,
    groups: BTreeMap<String, (usize, u64)>,
}

impl ProcessTreeTotals {
    pub(super) fn new(server_rss_bytes: u64, server_cpu_micros: u64) -> Self {
        Self {
            sample: ProcessSample {
                rss_bytes: server_rss_bytes,
                cpu_micros: server_cpu_micros,
                server_rss_bytes,
                ..ProcessSample::default()
            },
            groups: BTreeMap::new(),
        }
    }

    pub(super) fn add_descendant(&mut self, label: String, rss_bytes: u64, cpu_micros: u64) {
        let sample = &mut self.sample;
        sample.rss_bytes = sample.rss_bytes.saturating_add(rss_bytes);
        sample.cpu_micros = sample.cpu_micros.saturating_add(cpu_micros);
        sample.adapters_rss_bytes = sample.adapters_rss_bytes.saturating_add(rss_bytes);
        sample.adapter_process_count = sample.adapter_process_count.saturating_add(1);
        let (count, rss) = self.groups.entry(label).or_default();
        *count = count.saturating_add(1);
        *rss = rss.saturating_add(rss_bytes);
    }

    /// Groups sorted by RSS (then count, then name); past [`MAX_PROCESS_GROUPS`] the
    /// smallest fold into one `other` group so the status payload stays bounded.
    pub(super) fn finish(self) -> ProcessSample {
        let by_rss = |left: &ProcessGroupUsage, right: &ProcessGroupUsage| {
            right
                .rss_bytes
                .cmp(&left.rss_bytes)
                .then_with(|| right.count.cmp(&left.count))
                .then_with(|| left.name.cmp(&right.name))
        };
        let mut groups: Vec<ProcessGroupUsage> = self
            .groups
            .into_iter()
            .map(|(name, (count, rss_bytes))| ProcessGroupUsage {
                name,
                count,
                rss_bytes,
            })
            .collect();
        groups.sort_by(by_rss);
        if groups.len() > MAX_PROCESS_GROUPS {
            let other = groups
                .split_off(MAX_PROCESS_GROUPS.saturating_sub(1))
                .into_iter()
                .fold(
                    ProcessGroupUsage {
                        name: "other".to_owned(),
                        ..ProcessGroupUsage::default()
                    },
                    |mut other, group| {
                        other.count = other.count.saturating_add(group.count);
                        other.rss_bytes = other.rss_bytes.saturating_add(group.rss_bytes);
                        other
                    },
                );
            groups.push(other);
            groups.sort_by(by_rss);
        }
        ProcessSample {
            adapter_groups: groups,
            ..self.sample
        }
    }
}

/// Readable group label for one process command line (`argv`): `sace-adapter-rs`,
/// `node (adapters/ts)`, `python3 (adapters/py)`, `python3 (worker.py)`, or the binary
/// basename for anything that is not a known interpreter.
pub(super) fn process_group_label(args: &[&str]) -> String {
    let Some((program, rest)) = args.split_first() else {
        return "unknown".to_owned();
    };
    let exe = path_basename(program);
    if exe.is_empty() {
        return "unknown".to_owned();
    }
    let is_interpreter = INTERPRETER_NAMES.iter().any(|name| {
        exe.strip_prefix(name).is_some_and(|version| {
            version
                .bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'.')
        })
    });
    if !is_interpreter {
        return exe.to_owned();
    }
    if let Some(adapter) = rest.iter().find_map(|arg| adapter_dir(arg)) {
        return format!("{exe} (adapters/{adapter})");
    }
    match rest
        .iter()
        .find(|arg| !arg.starts_with('-'))
        .map(|script| path_basename(script))
    {
        Some(script) if !script.is_empty() => format!("{exe} ({script})"),
        _ => exe.to_owned(),
    }
}

/// File name of a path (either separator), without a Windows `.exe` suffix.
fn path_basename(path: &str) -> &str {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    name.strip_suffix(".exe").unwrap_or(name)
}

/// `<dir>` of the first `adapters/<dir>` path segment in one command-line argument.
fn adapter_dir(arg: &str) -> Option<&str> {
    let mut parts = arg.split(['/', '\\']);
    parts.find(|part| *part == "adapters")?;
    parts.next().filter(|dir| !dir.is_empty())
}

/// Group label of a live Linux process from `/proc/<pid>/cmdline`, falling back to the
/// `comm` field of its already-read `stat` line (kernel threads, zombies, hidden argv).
#[cfg(not(windows))]
fn proc_process_label(pid: u32, stat: &str) -> String {
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let cmdline = String::from_utf8_lossy(&cmdline);
    let mut args: Vec<&str> = cmdline.split('\0').filter(|arg| !arg.is_empty()).collect();
    // A process that rewrote its title exposes one space-separated string.
    if args.len() == 1
        && let Some(single) = args.first().copied()
        && single.contains(' ')
    {
        args = single.split_whitespace().collect();
    }
    if args.is_empty() {
        return stat
            .split_once('(')
            .and_then(|(_, rest)| rest.rsplit_once(')'))
            .map_or_else(|| "unknown".to_owned(), |(comm, _)| comm.to_owned());
    }
    process_group_label(&args)
}

/// Sample server and descendant RSS, plus CPU time where available, without unsafe FFI.
pub fn sample_process() -> Option<ProcessSample> {
    #[cfg(windows)]
    {
        let (stdout, sampler_pid) = query_processes(&[])?;
        aggregate_process_rows(
            parse_windows_process_rows(&stdout),
            std::process::id(),
            sampler_pid,
            windows_process_label,
        )
    }
    #[cfg(not(windows))]
    {
        sample_from_procfs().or_else(|| {
            let (stdout, sampler_pid) = query_processes()?;
            aggregate_process_rows(
                stdout.lines().filter_map(parse_ps_line),
                std::process::id(),
                sampler_pid,
                |command| process_group_label(&command.split_whitespace().collect::<Vec<_>>()),
            )
        })
    }
}

#[cfg(not(windows))]
fn sample_from_procfs() -> Option<ProcessSample> {
    let root = std::process::id();
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // Some Linux kernels omit task children. Fall back to ps in that case.
    std::fs::metadata(format!("/proc/self/task/{root}/children")).ok()?;
    let mut tree = ProcessTreeTotals::new(
        parse_proc_status_rss_bytes(&status)?,
        parse_proc_stat_cpu_micros(&stat)?,
    );
    let mut seen = std::collections::BTreeSet::from([root]);
    let mut pending = vec![root];
    while let Some(pid) = pending.pop() {
        // A child may be forked by any thread in the process.
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for task in tasks.flatten() {
            let Ok(children) = std::fs::read_to_string(task.path().join("children")) else {
                continue;
            };
            for child in children.split_whitespace().filter_map(|id| id.parse().ok()) {
                if !seen.insert(child) {
                    continue;
                }
                // A child that exited since `children` was read is no longer live.
                let Ok(stat) = std::fs::read_to_string(format!("/proc/{child}/stat")) else {
                    continue;
                };
                let cpu_micros = parse_proc_stat_cpu_micros(&stat).unwrap_or(0);
                let rss_bytes = std::fs::read_to_string(format!("/proc/{child}/status"))
                    .ok()
                    .and_then(|status| parse_proc_status_rss_bytes(&status))
                    .unwrap_or(0);
                tree.add_descendant(proc_process_label(child, &stat), rss_bytes, cpu_micros);
                pending.push(child);
            }
        }
    }
    Some(tree.finish())
}

/// Read the native process listing and return the sampler PID for exclusion.
fn query_processes(#[cfg(windows)] pids: &[u32]) -> Option<(String, u32)> {
    #[cfg(windows)]
    {
        use std::process::Stdio;
        use std::time::Duration;

        let filter = pids
            .iter()
            .map(|pid| format!("ProcessId = {pid}"))
            .collect::<Vec<_>>()
            .join(" OR ");
        let filter = if filter.is_empty() {
            String::new()
        } else {
            format!(" -Filter '{filter}'")
        };
        let fields =
            "ProcessId,ParentProcessId,WorkingSetSize,CommandLine,KernelModeTime,UserModeTime";
        let script = format!(
            "$ErrorActionPreference = 'Stop'; \
             [Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
             Get-CimInstance -ClassName Win32_Process{filter} -Property {fields} | \
             Select-Object {fields} | \
             ConvertTo-Json -Compress"
        );
        let mut command = sace_host::command("powershell.exe");
        command
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = sace_host::spawn_in_group(&mut command).ok()?;
        let sampler_pid = child.id();
        let stdout = child.stdout.take()?;
        // Drain the pipe concurrently so a large process listing cannot block PowerShell.
        let reader = std::thread::Builder::new().spawn(move || std::io::read_to_string(stdout));
        // CIM can take several seconds to enumerate a busy Windows host. The narrower
        // adapter-residency lookup only asks about a handful of known processes.
        let timeout = Duration::from_secs(if pids.is_empty() { 20 } else { 3 });
        let exit = sace_host::wait_bounded(&mut child, timeout).ok()?;
        if !exit.success() {
            return None;
        }
        let output = reader.ok()?.join().ok()?.ok()?;
        Some((output, sampler_pid))
    }
    #[cfg(not(windows))]
    {
        let mut command = sace_host::command("ps");
        command.arg("-A");
        if cfg!(target_os = "linux") {
            command.arg("--cumulative");
        } else if !cfg!(target_os = "macos") {
            command.arg("-S");
        }
        // macOS ps can report live descendants, but its CPU column omits reaped children.
        // `-ww` keeps the trailing command column untruncated for the group labels.
        let child = command
            .args(["-ww", "-o", "pid=,ppid=,rss=,cputime=,command="])
            .env("LC_ALL", "C")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        let sampler_pid = child.id();
        let output = child.wait_with_output().ok()?;
        if !output.status.success() {
            return None;
        }
        Some((
            String::from_utf8_lossy(&output.stdout).into_owned(),
            sampler_pid,
        ))
    }
}

/// One process from a host process listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ProcessRow<T> {
    pub(super) pid: u32,
    pub(super) parent: u32,
    pub(super) rss_bytes: u64,
    pub(super) cpu_micros: u64,
    pub(super) command: T,
}

/// Roll up the server and live descendants, excluding the sampler and its subtree.
pub(super) fn aggregate_process_rows<T: AsRef<str>>(
    rows: impl IntoIterator<Item = ProcessRow<T>>,
    root: u32,
    skip_pid: u32,
    label: impl Fn(&str) -> String,
) -> Option<ProcessSample> {
    let mut root_usage = None;
    let mut children: BTreeMap<u32, Vec<ProcessRow<T>>> = BTreeMap::new();
    for row in rows {
        if row.pid == skip_pid {
            continue;
        }
        if row.pid == root {
            root_usage = Some((row.rss_bytes, row.cpu_micros));
        } else {
            children.entry(row.parent).or_default().push(row);
        }
    }
    let (rss_bytes, cpu_micros) = root_usage?;
    let mut tree = ProcessTreeTotals::new(rss_bytes, cpu_micros);
    let mut pending = vec![root];
    while let Some(pid) = pending.pop() {
        for row in children.remove(&pid).into_iter().flatten() {
            tree.add_descendant(label(row.command.as_ref()), row.rss_bytes, row.cpu_micros);
            pending.push(row.pid);
        }
    }
    Some(tree.finish())
}

/// Parse one `ps -o pid=,ppid=,rss=,cputime=,command=` row; the command may contain spaces.
#[cfg(any(not(windows), test))]
pub(super) fn parse_ps_line(line: &str) -> Option<ProcessRow<&str>> {
    fn split_field(field: &str) -> Option<(&str, &str)> {
        let field = field.trim_start();
        let end = field.find(char::is_whitespace).unwrap_or(field.len());
        (end > 0).then(|| field.split_at(end))
    }

    let (pid, rest) = split_field(line)?;
    let (parent, rest) = split_field(rest)?;
    let (rss_kib, rest) = split_field(rest)?;
    let (cputime, command) = split_field(rest)?;
    let rss_kib = rss_kib.parse::<u64>().ok()?;
    Some(ProcessRow {
        pid: pid.parse().ok()?,
        parent: parent.parse().ok()?,
        rss_bytes: rss_kib.checked_mul(1024)?,
        cpu_micros: parse_cputime_micros(cputime)?,
        command: command.trim(),
    })
}

/// Preserve quoted paths containing spaces. The shared labeler accepts backslashes.
#[cfg(any(windows, test))]
pub(super) fn windows_process_label(command: &str) -> String {
    let mut args = Vec::new();
    for (index, part) in command.split('"').enumerate() {
        if index % 2 == 0 {
            args.extend(part.split_whitespace());
        } else if !part.is_empty() {
            args.push(part);
        }
    }
    process_group_label(&args)
}

/// Resident bytes of the given direct sidecar processes. Vanished processes contribute zero.
pub(crate) fn adapter_rss_bytes(pids: &[u32]) -> u64 {
    #[cfg(target_os = "linux")]
    {
        pids.iter()
            .filter_map(|pid| std::fs::read_to_string(format!("/proc/{pid}/status")).ok())
            .filter_map(|status| parse_proc_status_rss_bytes(&status))
            .sum()
    }
    #[cfg(windows)]
    {
        if pids.is_empty() {
            return 0;
        }
        query_processes(pids).map_or(0, |(stdout, _)| {
            parse_windows_process_rows(&stdout)
                .into_iter()
                .filter(|row| pids.contains(&row.pid))
                .fold(0_u64, |total, row| total.saturating_add(row.rss_bytes))
        })
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        if pids.is_empty() {
            return 0;
        }
        let ids = pids
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        sace_host::command("ps")
            .args(["-o", "rss=", "-p", &ids])
            .output()
            .ok()
            .map_or(0, |output| {
                String::from_utf8_lossy(&output.stdout)
                    .split_whitespace()
                    .filter_map(|rss| rss.parse::<u64>().ok())
                    .sum::<u64>()
                    .saturating_mul(1024)
            })
    }
}

/// `VmRSS:  1234 kB` from `/proc/self/status`, in bytes. Read instead of `statm` resident
/// pages because std has no safe page-size query, and pages are 16 or 64 KiB on some kernels.
#[cfg(any(not(windows), test))]
pub(super) fn parse_proc_status_rss_bytes(status: &str) -> Option<u64> {
    let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:"))?;
    let mut parts = line.split_whitespace();
    let kib: u64 = parts.next()?.parse().ok()?;
    match parts.next() {
        Some("kB") | None => kib.checked_mul(1024),
        Some(_) => None,
    }
}

/// CPU ticks for the process and its waited-for children (fields 14 through 17).
/// Count fields after the last `)` because `comm` may contain parentheses.
#[cfg(any(not(windows), test))]
pub(super) fn parse_proc_stat_cpu_micros(stat: &str) -> Option<u64> {
    let (_, after_comm) = stat.rsplit_once(')')?;
    let mut fields = after_comm.split_whitespace().skip(11);
    let ticks = (0..4).try_fold(0_u64, |total, _| {
        total.checked_add(fields.next()?.parse().ok()?)
    })?;
    ticks.checked_mul(1_000_000 / PROC_STAT_TICKS_PER_SEC)
}

/// ConvertTo-Json emits a bare object when the process query has exactly one result.
#[cfg(any(windows, test))]
pub(super) fn parse_windows_process_rows(stdout: &str) -> Vec<ProcessRow<String>> {
    use serde_json::Value;

    let Ok(document) = serde_json::from_str::<Value>(stdout.trim_start_matches('\u{feff}')) else {
        return Vec::new();
    };
    let rows = match &document {
        Value::Array(rows) => rows.as_slice(),
        Value::Object(_) => std::slice::from_ref(&document),
        _ => return Vec::new(),
    };
    rows.iter()
        .filter_map(|row| {
            let pid = u32::try_from(row.get("ProcessId")?.as_u64()?).ok()?;
            let parent = u32::try_from(row.get("ParentProcessId")?.as_u64()?).ok()?;
            let unsigned = |field: &str| {
                row.get(field)
                    .and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok()))
                    .unwrap_or_default()
            };
            let rss_bytes = unsigned("WorkingSetSize");
            let kernel_ticks = u128::from(unsigned("KernelModeTime"));
            let user_ticks = u128::from(unsigned("UserModeTime"));
            // Divide the sum of the 100 ns ticks before narrowing to preserve precision.
            let cpu_micros = u64::try_from((kernel_ticks + user_ticks) / 10).ok()?;
            let command = row
                .get("CommandLine")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            Some(ProcessRow {
                pid,
                parent,
                rss_bytes,
                cpu_micros,
                command,
            })
        })
        .collect()
}

/// `[DD-][[HH:]MM:]SS[.frac]` to microseconds. macOS lets minutes run past 59 (`125:07.50`);
/// Linux procps prints `[DD-]HH:MM:SS`. Fractions beyond microseconds are truncated.
#[cfg(any(not(windows), test))]
pub(super) fn parse_cputime_micros(text: &str) -> Option<u64> {
    let (days, clock) = match text.split_once('-') {
        Some((days, clock)) => (days.parse::<u64>().ok()?, clock),
        None => (0, text),
    };
    let (whole, frac) = clock.split_once('.').unwrap_or((clock, ""));
    let mut secs: u64 = 0;
    for part in whole.split(':') {
        secs = secs.checked_mul(60)?.checked_add(part.parse().ok()?)?;
    }
    if !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let frac = frac.get(..6).unwrap_or(frac);
    let mut frac_micros: u64 = if frac.is_empty() {
        0
    } else {
        frac.parse().ok()?
    };
    for _ in frac.len()..6 {
        frac_micros *= 10;
    }
    days.checked_mul(86_400)?
        .checked_add(secs)?
        .checked_mul(1_000_000)?
        .checked_add(frac_micros)
}

//! Local, metadata-only MCP workflow telemetry.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Mutex, OnceLock};

const FILE_NAME: &str = "agent-metrics.jsonl";
const ROTATE_BYTES: u64 = 20 * 1024 * 1024;
const QUEUE_CAPACITY: usize = 1024;

static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// A bounded queue for best-effort logging off the MCP request path.
#[derive(Debug)]
pub struct TelemetryLogger {
    pending: SyncSender<MetricEvent>,
}

impl TelemetryLogger {
    pub(crate) fn from_env(data_dir: &Path) -> Option<Self> {
        if std::env::var("SACE_TELEMETRY").is_ok_and(|value| {
            ["0", "false", "off"]
                .iter()
                .any(|off| value.trim().eq_ignore_ascii_case(off))
        }) {
            return None;
        }
        let path = log_path(data_dir);
        let (pending, events) = sync_channel(QUEUE_CAPACITY);
        std::thread::Builder::new()
            .name("sace-telemetry".into())
            .spawn(move || {
                for event in events {
                    let _ = append_event(&path, &event, ROTATE_BYTES);
                }
            })
            .ok()?;
        Some(Self { pending })
    }

    pub(crate) fn record(&self, event: MetricEvent) {
        let _ = self.pending.try_send(event);
    }
}

pub(crate) fn log_path(data_dir: &Path) -> PathBuf {
    std::env::var_os("SACE_TELEMETRY_PATH")
        .filter(|path| !path.is_empty())
        .map_or_else(|| data_dir.join(FILE_NAME), PathBuf::from)
}

fn rotated_path(path: &Path) -> PathBuf {
    let mut rotated = path.as_os_str().to_os_string();
    rotated.push(".1");
    PathBuf::from(rotated)
}

fn open_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        options.mode(0o600);
        let file = options.open(path)?;
        let mode = file.metadata()?.permissions().mode();
        if mode & 0o777 != 0o600 {
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    options.open(path)
}

fn append_event(path: &Path, event: &MetricEvent, rotate_bytes: u64) -> io::Result<()> {
    let mut line = serde_json::to_vec(event)?;
    line.push(b'\n');

    // Different AppState instances may share an override path. Only writer threads take this lock.
    let _guard = WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    let mut file = open_private(path)?;
    let size = file.metadata()?.len();
    let line_bytes = u64::try_from(line.len()).unwrap_or(u64::MAX);
    if size > 0 && size.saturating_add(line_bytes) > rotate_bytes {
        drop(file);
        fs::rename(path, rotated_path(path))?;
        file = open_private(path)?;
    }
    file.write_all(&line)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct MetricEvent {
    pub ts_ms: u64,
    pub repo: String,
    /// Non-secret [`crate::session_token::session_tag`] of the MCP session (12 hex chars; older
    /// logs hold the full SHA-256 hex). Empty when absent, so lines that predate the field parse.
    #[serde(default)]
    pub session_id: String,
    pub agent_id: String,
    /// Sanitized MCP `clientInfo.name` of the session (e.g. `claude-code`), when it sent one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    pub tool: String,
    pub ok: bool,
    pub duration_ms: u64,
    pub request_bytes: usize,
    pub response_bytes: usize,
    pub truncated: bool,
    pub error_code: Option<String>,
    pub branch: Option<String>,
    pub staged_symbols: Option<usize>,
    pub test_command: Option<String>,
    pub test_passed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written_symbols: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sgp_steps: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_rebase_retries: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebase_outcome: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub two_phase_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sibling_additions_shown: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sibling_additions_reused: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_flight_overlap_warnings: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seam_signals_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_consolidation: Option<bool>,
}

impl MetricEvent {
    pub(crate) fn start(
        ts_ms: u64,
        repo: &str,
        session: &str,
        agent: &str,
        params: &Value,
        request_bytes: usize,
    ) -> Self {
        let tool = tool_name(&params["name"]);
        let args = &params["arguments"];
        Self {
            ts_ms,
            repo: redact_id(repo),
            // A stable, non-secret grouping key: never the signed session token itself.
            session_id: crate::session_token::session_tag(session),
            agent_id: redact_id(agent),
            client_name: None,
            tool: tool.to_owned(),
            ok: false,
            duration_ms: 0,
            request_bytes,
            response_bytes: 0,
            truncated: false,
            error_code: None,
            branch: if tool == "sgp" {
                branch(tool, &args["tx"])
            } else {
                branch(tool, args)
            },
            staged_symbols: (tool == "stage_batch")
                .then(|| args["ops"].as_array().map(Vec::len))
                .flatten(),
            test_command: match tool {
                "run_tests" => request_test_program(args),
                "sgp" => args["steps"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|step| step["op"] == "test")
                    .find_map(request_test_program),
                _ => None,
            },
            test_passed: None,
            tool_profile: None,
            committed: None,
            written_symbols: None,
            sgp_steps: None,
            auto_rebase_retries: None,
            rebase_outcome: None,
            two_phase_path: None,
            sibling_additions_shown: None,
            sibling_additions_reused: None,
            in_flight_overlap_warnings: None,
            seam_signals_count: None,
            needs_consolidation: None,
        }
    }

    // Legacy rows stored the full session hash. Its prefix is the current session tag.
    fn session_key(&self) -> &str {
        let id = self.session_id.as_str();
        if id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return id
                .get(..crate::session_token::SESSION_TAG_LEN)
                .unwrap_or(id);
        }
        id
    }

    pub(crate) fn finish(mut self, reply: &Value, response: Option<&Value>, now_ms: u64) -> Self {
        self.duration_ms = now_ms.saturating_sub(self.ts_ms);
        self.response_bytes = json_bytes(reply);
        let response = response.unwrap_or(&Value::Null);
        let result = &response["result"];
        self.ok = response["ok"].as_bool().unwrap_or(false);
        self.truncated = result["truncated"] == true;
        if !self.ok {
            self.error_code = Some(error_code(reply, result));
        }
        if let Some(target) = branch(&self.tool, result) {
            self.branch = Some(target);
        }
        if matches!(self.tool.as_str(), "stage_batch" | "apply_edits" | "commit") {
            self.staged_symbols = result["op_count"]
                .as_u64()
                .and_then(|count| usize::try_from(count).ok())
                .or_else(|| result["written_symbols"].as_array().map(Vec::len))
                .or(self.staged_symbols);
        }
        match self.tool.as_str() {
            "sgp" => self.finish_sgp(result),
            "run_tests" => self.test_passed = result["passed"].as_bool(),
            "rebase_tx" => self.rebase_outcome = rebase_outcome(result, self.ok),
            "diff_refs" => self.record_seams(result),
            "export_pr" => self.record_seams(&result["consolidation"]),
            tool if is_commit(tool) => self.record_commit(result, self.ok),
            _ => {}
        }
        let warnings = &response["warnings"];
        self.sibling_additions_shown = sum_counts(
            count(&warnings["sibling_additions"]),
            count(&warnings["branch_additions"]),
        );
        self.sibling_additions_reused = count(&warnings["sibling_additions_reused"])
            .or_else(|| count(&result["sibling_additions_reused"]));
        self.in_flight_overlap_warnings = count(&warnings["in_flight_overlap"]);
        self
    }

    fn record_commit(&mut self, result: &Value, committed: bool) {
        self.committed = Some(committed);
        self.auto_rebase_retries = count(&result["auto_rebase_retries"]);
        if committed {
            self.written_symbols = count(&result["written_symbols"])
                .or_else(|| count(&result["written_symbols_count"]));
            self.two_phase_path = result
                .pointer("/two_phase/path")
                .or_else(|| result.get("two_phase_path"))
                .and_then(Value::as_str)
                .filter(|path| matches!(*path, "fast_forward" | "orthogonal" | "revalidated"))
                .map(ToOwned::to_owned);
        }
    }

    fn record_seams(&mut self, result: &Value) {
        self.seam_signals_count =
            count(&result["signal_count"]).or_else(|| count(&result["seam_signals"]));
        self.needs_consolidation = result["needs_consolidation"].as_bool();
    }

    fn finish_sgp(&mut self, result: &Value) {
        self.committed = Some(false);
        let failure = &result["error"];
        let detail = &failure["detail"];
        if failure["op"] == "commit" && is_coordination_conflict(detail) {
            self.error_code = Some("WriteConflict".to_owned());
        }
        let failed_step_executed = detail.is_object()
            && !matches!(
                failure["code"].as_str(),
                Some("invalid_ref" | "ambiguous_target")
            );
        self.sgp_steps = result["steps"]
            .as_array()
            .map(|steps| steps.len() + usize::from(failed_step_executed));
        for step in result["steps"].as_array().into_iter().flatten() {
            let outcome = &step["result"];
            self.truncated |= outcome["truncated"] == true;
            match step["op"].as_str() {
                Some("commit") => self.record_commit(outcome, true),
                Some("test") => {
                    if let Some(passed) = outcome["passed"].as_bool() {
                        self.test_passed = Some(self.test_passed.unwrap_or(true) && passed);
                    }
                }
                Some("diff") if outcome["needs_consolidation"].is_boolean() => {
                    self.record_seams(outcome);
                }
                _ => {}
            }
        }
        if failure["op"] == "test" {
            self.truncated |= detail["truncated"] == true;
            if let Some(passed) = detail["passed"].as_bool() {
                self.test_passed = Some(self.test_passed.unwrap_or(true) && passed);
            }
        }
        self.auto_rebase_retries = count(&result["auto_rebase_retries"])
            .or_else(|| count(&detail["auto_rebase_retries"]))
            .or(self.auto_rebase_retries);
    }
}

fn tool_name(name: &Value) -> &str {
    static NAMES: OnceLock<BTreeSet<String>> = OnceLock::new();
    let Some(name) = name.as_str() else {
        return "invalid_tool";
    };
    let names = NAMES.get_or_init(|| {
        sace_sgp::SgpServer::tool_schemas()
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| tool["name"].as_str().map(ToOwned::to_owned))
            .collect()
    });
    if matches!(name, "initialize" | "sgp") || names.contains(name) {
        name
    } else {
        "unknown_tool"
    }
}

fn redact_id(value: &str) -> String {
    if value.contains(crate::auth::TOKEN_PREFIX) {
        "redacted".to_owned()
    } else {
        value.to_owned()
    }
}

fn label(value: &str) -> Option<&str> {
    (!value.is_empty()
        && value.len() <= 160
        && !value.contains(crate::auth::TOKEN_PREFIX)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-/@".contains(&byte)))
    .then_some(value)
}

fn branch(tool: &str, value: &Value) -> Option<String> {
    if matches!(tool, "unknown_tool" | "invalid_tool") {
        return None;
    }
    let field = if matches!(tool, "create_branch" | "delete_branch") {
        "name"
    } else {
        "branch"
    };
    ["target_ref", "ref", field].into_iter().find_map(|key| {
        let branch = value[key].as_str().and_then(label)?;
        (!branch.starts_with('/') && !branch.contains("..")).then(|| branch.to_owned())
    })
}

fn test_program(command: &Value) -> Option<String> {
    let executable = command.as_str()?;
    if executable.bytes().any(|byte| byte.is_ascii_whitespace()) {
        return None;
    }
    let basename = executable.rsplit(['/', '\\']).next()?;
    label(basename).map(ToOwned::to_owned)
}

fn error_code(reply: &Value, result: &Value) -> String {
    if let Some(code) = result["code"]
        .as_str()
        .or_else(|| result["error_code"].as_str())
        .or_else(|| result["error"]["code"].as_str())
        .or_else(|| reply.pointer("/error/data/code").and_then(Value::as_str))
        .filter(|code| {
            code.len() <= 48
                && label(code).is_some()
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        })
    {
        return code.to_owned();
    }
    if let Some(code) = reply.pointer("/error/code").and_then(Value::as_i64) {
        return format!("RPC{code}");
    }
    let message = result["error"].as_str().unwrap_or_default();
    if result["conflict"] == true || message.starts_with("write conflict") {
        "WriteConflict"
    } else if message.starts_with("stale read") {
        "StaleRead"
    } else if result["diagnostics"].is_array() || message.starts_with("validation failed") {
        "ValidationFailed"
    } else {
        "ToolError"
    }
    .to_owned()
}

#[derive(Default)]
struct ByteCount(usize);

impl Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn json_bytes(value: &Value) -> usize {
    let mut count = ByteCount::default();
    let _ = serde_json::to_writer(&mut count, value);
    count.0
}

#[derive(Clone, Copy, Default)]
pub(crate) struct StatsFilter<'a> {
    pub since_ms: Option<u64>,
    pub repo: Option<&'a str>,
    pub agent: Option<&'a str>,
}

impl StatsFilter<'_> {
    fn matches(&self, event: &MetricEvent) -> bool {
        self.since_ms.is_none_or(|since| event.ts_ms >= since)
            && self.repo.is_none_or(|repo| event.repo == repo)
            && self.agent.is_none_or(|agent| event.agent_id == agent)
    }
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct StatsReport {
    pub total_calls: usize,
    pub ok_calls: usize,
    pub failed_calls: usize,
    pub total_commits: usize,
    /// `None` (JSON `null`) without commits: a ratio over nothing is undefined, not 0.
    pub calls_per_commit: Option<f64>,
    pub total_response_bytes: usize,
    pub avg_response_bytes: Option<f64>,
    pub truncated_calls: usize,
    pub overall_p50_ms: Option<u64>,
    pub overall_p95_ms: Option<u64>,
    pub total_duration_ms: u64,
    pub tools: BTreeMap<String, ToolStats>,
    pub error_codes: BTreeMap<String, usize>,
    pub friction_hints: Vec<String>,
    pub coordination: CoordinationScorecard,
}

#[derive(Debug, Serialize)]
pub(crate) struct ToolStats {
    pub calls: usize,
    pub failures: usize,
    pub p50_ms: Option<u64>,
    pub p95_ms: Option<u64>,
    pub total_ms: u64,
    pub avg_response_bytes: Option<f64>,
}

#[derive(Default)]
struct ToolSamples {
    durations: Vec<u64>,
    failures: usize,
    bytes: usize,
    total_ms: u64,
}

impl ToolSamples {
    fn record(&mut self, event: &MetricEvent) {
        self.durations.push(event.duration_ms);
        self.failures += usize::from(!event.ok);
        self.bytes = self.bytes.saturating_add(event.response_bytes);
        self.total_ms = self.total_ms.saturating_add(event.duration_ms);
    }

    fn summarize(mut self) -> ToolStats {
        self.durations.sort_unstable();
        let calls = self.durations.len();
        ToolStats {
            calls,
            failures: self.failures,
            p50_ms: percentile(&self.durations, 50),
            p95_ms: percentile(&self.durations, 95),
            total_ms: self.total_ms,
            avg_response_bytes: ratio(self.bytes, calls),
        }
    }
}

/// Nearest-rank percentile of sorted samples; `None` when there are no samples (a percentile
/// of nothing is undefined, not 0).
pub(crate) fn percentile(sorted: &[u64], percent: usize) -> Option<u64> {
    let rank = sorted.len().saturating_mul(percent).div_ceil(100);
    sorted.get(rank.saturating_sub(1)).copied()
}

/// `numerator / denominator`; `None` for a zero denominator (undefined, never a fake 0), so
/// `sace stats --json` emits `null` and the human report `n/a`.
#[expect(
    clippy::cast_precision_loss,
    reason = "scorecard averages are approximate"
)]
pub(crate) fn ratio(numerator: usize, denominator: usize) -> Option<f64> {
    (denominator != 0).then(|| numerator as f64 / denominator as f64)
}

/// A rendered optional statistic: `n/a` when it is undefined.
struct Shown<T>(Option<T>, fn(T) -> String);

impl<T: Copy> std::fmt::Display for Shown<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = self.0.map_or_else(|| "n/a".to_owned(), self.1);
        f.pad(&text)
    }
}

fn na_ms(value: Option<u64>) -> Shown<u64> {
    Shown(value, |value| format!("{value} ms"))
}

fn na_count(value: Option<u64>) -> Shown<u64> {
    Shown(value, |value| value.to_string())
}

fn na_decimal(value: Option<f64>, places: usize) -> Shown<f64> {
    match places {
        0 => Shown(value, |value| format!("{value:.0}")),
        _ => Shown(value, |value| format!("{value:.1}")),
    }
}

fn na_percent(value: Option<f64>) -> Shown<f64> {
    Shown(value, |value| format!("{:.1}%", value * 100.0))
}

fn is_commit(tool: &str) -> bool {
    matches!(tool, "commit" | "apply_edits" | "merge_branches")
}

pub(crate) fn summarize(events: &[MetricEvent], filter: StatsFilter<'_>) -> StatsReport {
    let events: Vec<_> = events
        .iter()
        .filter(|event| filter.matches(event))
        .collect();
    let mut report = StatsReport {
        total_calls: events.len(),
        ..StatsReport::default()
    };
    let mut totals = ToolSamples::default();
    let mut tools = BTreeMap::<&str, ToolSamples>::new();
    for event in &events {
        totals.record(event);
        tools.entry(&event.tool).or_default().record(event);
        report.total_commits += usize::from(coordination::committed(event));
        report.truncated_calls += usize::from(event.truncated);
        if let Some(code) = &event.error_code {
            *report.error_codes.entry(code.clone()).or_default() += 1;
        }
    }
    report.total_response_bytes = totals.bytes;
    let overall = totals.summarize();
    report.avg_response_bytes = overall.avg_response_bytes;
    report.total_duration_ms = overall.total_ms;
    report.overall_p50_ms = overall.p50_ms;
    report.overall_p95_ms = overall.p95_ms;
    report.failed_calls = overall.failures;
    report.ok_calls = report.total_calls - report.failed_calls;
    report.calls_per_commit = ratio(report.total_calls, report.total_commits);
    report.tools = tools
        .into_iter()
        .map(|(tool, samples)| (tool.to_owned(), samples.summarize()))
        .collect();
    report.coordination = coordination::build_coordination(&events);
    report.friction_hints = friction_hints(&events, &report);
    report
}

#[derive(Default)]
struct SessionWorkflow {
    read_streak: usize,
    manual: ManualWorkflow,
    uses_compound_edits: bool,
    initialized: bool,
    committed: bool,
}

fn friction_hints(events: &[&MetricEvent], report: &StatsReport) -> Vec<String> {
    let mut hints = Vec::new();
    let mut sessions = BTreeMap::<(&str, &str), SessionWorkflow>::new();
    let mut read_bursts = 0;
    let mut commit_attempts = 0_usize;
    let mut conflicts = 0;
    let mut oversized = 0;
    for event in events {
        let session = sessions
            .entry((&event.repo, event.session_key()))
            .or_default();
        session.uses_compound_edits |= matches!(event.tool.as_str(), "sgp" | "apply_edits")
            || event.tool_profile.as_deref() == Some("sgp");
        session.initialized |= event.tool == "initialize" && event.ok;
        session.committed |= coordination::committed(event);
        if event.tool == "read_symbol" {
            session.read_streak += 1;
            read_bursts += usize::from(session.read_streak == 3);
        } else {
            session.read_streak = 0;
        }
        session.manual = match (session.manual, event.tool.as_str(), event.ok) {
            (ManualWorkflow::None, "begin_tx", true) => ManualWorkflow::Began,
            (ManualWorkflow::Began, "commit", _) => ManualWorkflow::Committed,
            (state, _, _) => state,
        };
        let conflict = coordination::coordination_conflict(event);
        let landed = coordination::committed(event);
        commit_attempts +=
            usize::from(is_commit(&event.tool) || event.tool == "sgp" && (landed || conflict));
        conflicts += usize::from(conflict && event.tool != "rebase_tx");
        oversized += usize::from(
            landed
                && event
                    .written_symbols
                    .or(event.staged_symbols)
                    .is_some_and(|n| n > 20),
        );
    }
    if read_bursts > 0 {
        hints.push(format!(
            "Sequential read_symbol bursts ({read_bursts}). Try read_symbols or read_neighborhood."
        ));
    }
    if let Some(tests) = report.tools.get("run_tests")
        && tests.total_ms > report.total_duration_ms / 2
    {
        let percent = u128::from(tests.total_ms) * 100 / u128::from(report.total_duration_ms);
        let slowest = events
            .iter()
            .filter(|event| event.tool == "run_tests")
            .max_by_key(|event| event.duration_ms)
            .and_then(|event| event.test_command.as_deref())
            .unwrap_or("unknown");
        hints.push(format!(
            "run_tests took {percent}% of tool time. Slowest test program was {slowest}."
        ));
    }
    if report.total_calls >= 5 && report.truncated_calls > report.total_calls / 10 {
        hints.push(format!(
            "{}/{} replies were truncated. Try narrower filters, compact=true, or read_neighborhood.",
            report.truncated_calls, report.total_calls
        ));
    }
    if sessions.values().any(|session| {
        matches!(session.manual, ManualWorkflow::Committed) && !session.uses_compound_edits
    }) {
        hints.push("Try apply_edits to stage and commit in one call.".to_owned());
    }
    if commit_attempts > 0 && conflicts >= commit_attempts.saturating_mul(15).div_ceil(100) {
        hints.push(format!(
            "Possible hot-spot contention. {conflicts}/{commit_attempts} commit attempts hit conflicts or stale reads. Try smaller slices or disjoint symbol assignments."
        ));
    }
    if oversized > 0 {
        hints.push(format!(
            "Commits writing more than 20 symbols ({oversized}). Try smaller compiling slices."
        ));
    }
    let idle = sessions
        .values()
        .filter(|session| session.initialized && !session.committed)
        .count();
    if idle > 0 {
        hints.push(format!("Initialized sessions with zero commits ({idle})."));
    }
    hints
}

pub(crate) fn parse_duration_ms(input: &str) -> Option<u64> {
    let (amount, unit) = input.split_at_checked(input.len().checked_sub(1)?)?;
    let multiplier = match unit {
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return None,
    };
    if amount.is_empty() || !amount.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    amount.parse::<u64>().ok()?.checked_mul(multiplier)
}

pub(crate) fn read_events(path: &Path) -> io::Result<Vec<MetricEvent>> {
    let mut events = Vec::new();
    for path in [rotated_path(path).as_path(), path] {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        while reader.read_until(b'\n', &mut line)? > 0 {
            // A crash or a concurrent append can leave an incomplete final line.
            if let Ok(event) = serde_json::from_slice(&line) {
                events.push(event);
            }
            line.clear();
        }
    }
    Ok(events)
}

pub(crate) fn format_report(report: &StatsReport) -> String {
    use std::fmt::Write as _;

    let mut out = String::from("SACE workflow stats\n");
    let _ = writeln!(
        out,
        "Calls      {} ({} ok, {} failed, {} truncated)\n\
         Commits    {} ({} calls per commit)\n\
         Responses  {} bytes ({} average)\n\
         Latency    {} ms total · p50 {} · p95 {}",
        report.total_calls,
        report.ok_calls,
        report.failed_calls,
        report.truncated_calls,
        report.total_commits,
        na_decimal(report.calls_per_commit, 1),
        report.total_response_bytes,
        na_decimal(report.avg_response_bytes, 0),
        report.total_duration_ms,
        na_ms(report.overall_p50_ms),
        na_ms(report.overall_p95_ms),
    );
    coordination::format_coordination(&mut out, &report.coordination);
    if !report.tools.is_empty() {
        let _ = writeln!(
            out,
            "\n{:<23} {:>7} {:>7} {:>8} {:>8} {:>9} {:>9}",
            "Tool", "Calls", "Failed", "p50 ms", "p95 ms", "Total ms", "Avg bytes"
        );
        for (tool, stats) in &report.tools {
            let _ = writeln!(
                out,
                "{tool:<23} {:>7} {:>7} {:>8} {:>8} {:>9} {:>9}",
                stats.calls,
                stats.failures,
                na_count(stats.p50_ms),
                na_count(stats.p95_ms),
                stats.total_ms,
                na_decimal(stats.avg_response_bytes, 0),
            );
        }
    }
    if !report.error_codes.is_empty() {
        out.push_str("\nErrors\n");
        for (code, count) in &report.error_codes {
            let _ = writeln!(out, "- {code} ({count})");
        }
    }
    if !report.friction_hints.is_empty() {
        out.push_str("\nFriction hints\n");
        for hint in &report.friction_hints {
            let _ = writeln!(out, "- {hint}");
        }
    }
    out
}

fn request_test_program(args: &Value) -> Option<String> {
    test_program(&args["command"]).or_else(|| {
        let program = args["commands"].as_array()?.first()?.as_array()?.first()?;
        test_program(program)
    })
}

fn count(value: &Value) -> Option<usize> {
    value
        .as_u64()
        .and_then(|count| usize::try_from(count).ok())
        .or_else(|| value.as_array().map(Vec::len))
}

fn sum_counts(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    (a.is_some() || b.is_some()).then(|| a.unwrap_or(0).saturating_add(b.unwrap_or(0)))
}

fn rebase_outcome(result: &Value, ok: bool) -> Option<String> {
    let outcome = if is_coordination_conflict(result) {
        "conflict"
    } else if !ok {
        return None;
    } else if result["base_changed"] == false || result["noop"] == true {
        "noop"
    } else {
        "clean"
    };
    Some(outcome.to_owned())
}

fn is_coordination_conflict(result: &Value) -> bool {
    let has_conflicting_items = ["conflicting_symbols", "conflicting_containers"]
        .iter()
        .any(|key| {
            result[*key]
                .as_array()
                .is_some_and(|items| !items.is_empty())
        });
    has_conflicting_items
        || result["conflict"] == true && result["needs_rebase"] != true
        || matches!(
            result["code"].as_str(),
            Some("WriteConflict" | "StaleRead" | "write_conflict" | "stale_read_conflict")
        )
        || result["error"].as_str().is_some_and(|message| {
            message.starts_with("write conflict") || message.starts_with("container conflict")
        })
}

/// Coordination metrics shared by the CLI and the status API.
#[derive(Debug, Default, Serialize)]
pub(crate) struct CoordinationScorecard {
    pub unique_sessions: usize,
    pub peak_concurrent_sessions: usize,
    /// Undefined (`None`, JSON `null`) without a session that committed.
    pub ttfc_p50_ms: Option<u64>,
    pub ttfc_p95_ms: Option<u64>,
    pub sessions_with_commits: usize,
    pub clean_rebases: usize,
    pub conflict_aborts: usize,
    /// Undefined without any rebase outcome (clean or conflicting).
    pub clean_rebase_rate: Option<f64>,
    pub mvcc_paths: coordination::MvccPaths,
    pub sibling_additions_shown: usize,
    pub sibling_additions_reused: usize,
    /// Undefined when no sibling addition was shown.
    pub sibling_reuse_rate: Option<f64>,
    pub in_flight_overlap_warnings: usize,
    pub written_symbols_p50: Option<u64>,
    pub written_symbols_p95: Option<u64>,
    pub commits_per_session: Option<f64>,
    pub sgp_calls: usize,
    pub sgp_avg_steps: Option<f64>,
    pub sgp_first_try_valid_rate: Option<f64>,
    pub auto_rebase_saves: usize,
    pub seam_waves_checked: usize,
    pub seam_waves_needing_consolidation: usize,
    pub seam_smell_rate: Option<f64>,
    pub seam_avg_signals: Option<f64>,
}

mod coordination;

#[derive(Clone, Copy, Default)]
enum ManualWorkflow {
    #[default]
    None,
    Began,
    Committed,
}

#[cfg(test)]
mod tests;

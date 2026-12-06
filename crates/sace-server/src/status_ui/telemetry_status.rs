use crate::telemetry;
use crate::telemetry::{MetricEvent, StatsFilter};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

const RECENT_TOKEN_WINDOW_MS: u64 = 300_000;
const RECENT_VELOCITY_WINDOW_MS: u64 = 60_000;
const MAX_TELEMETRY_TOOLS: usize = 8;

/// `?window=` telemetry spans for `GET /v1/status`; `all` (no cutoff) is the default.
const TELEMETRY_WINDOWS: [(&str, Option<u64>); 5] = [
    ("15m", Some(900_000)),
    ("1h", Some(3_600_000)),
    ("24h", Some(86_400_000)),
    ("7d", Some(604_800_000)),
    ("all", None),
];

/// Idle time after which one agent's next call starts a new telemetry session.
const SESSION_IDLE_GAP_MS: u64 = 900_000;

/// Per-agent telemetry rows reported (busiest first).
const MAX_TELEMETRY_AGENTS: usize = 16;

/// Equal-width time buckets in the telemetry activity histogram.
const TELEMETRY_BUCKETS: u64 = 16;

#[derive(Clone, Serialize)]
pub(super) struct TelemetryToolStatus {
    pub(super) tool: String,
    pub(super) calls: usize,
    failures: usize,
    p50_ms: Option<u64>,
    p95_ms: Option<u64>,
    avg_response_bytes: Option<f64>,
    response_bytes: usize,
    estimated_tokens: usize,
}

#[derive(Clone, Default, Serialize)]
pub(super) struct TelemetryStatus {
    pub(super) calls: usize,
    pub(super) ok: usize,
    pub(super) failed: usize,
    pub(super) truncated: usize,
    pub(super) commits: usize,
    /// `null` without commits (and the other ratios / percentiles without samples).
    pub(super) calls_per_commit: Option<f64>,
    pub(super) response_bytes: usize,
    avg_response_bytes: Option<f64>,
    pub(super) estimated_tokens: usize,
    pub(super) p50_ms: Option<u64>,
    pub(super) p95_ms: Option<u64>,
    pub(super) avg_ms: f64,
    pub(super) recent_calls_per_min: usize,
    pub(super) recent_tokens: usize,
    pub(super) tools: Vec<TelemetryToolStatus>,
    #[serde(skip)]
    pub(super) coordination: CoordinationStatus,
    /// Selected `?window=`: `15m`, `1h`, `24h`, `7d` or `all`; every field above is scoped to it.
    pub(super) window: &'static str,
    /// Earliest / latest matching call in the window.
    pub(super) since_ms: Option<u64>,
    pub(super) until_ms: Option<u64>,
    /// Earliest call and call count across the whole (repo-scoped) telemetry log.
    pub(super) all_time_since_ms: Option<u64>,
    pub(super) all_time_calls: usize,
    /// Working sessions: per-agent session (or repo) streams split on a 15-minute idle gap.
    pub(super) session_count: usize,
    /// Distinct running agent instances: one per `(token, SGP session tag)`, or per token for
    /// legacy events without a session id (8 subagents sharing one token count as 8).
    pub(super) agent_count: usize,
    /// Distinct Bearer-token identities (`agent_id`) behind those instances.
    pub(super) identity_count: usize,
    pub(super) avg_calls_per_session: Option<f64>,
    pub(super) avg_tokens_per_session: usize,
    pub(super) agents: Vec<TelemetryAgentStatus>,
    /// Width of each `buckets` entry in milliseconds (`0` when there are no buckets).
    pub(super) bucket_ms: u64,
    pub(super) buckets: Vec<TelemetryBucket>,
}

/// One agent's activity inside the selected telemetry window.
#[derive(Clone, Serialize)]
pub(super) struct TelemetryAgentStatus {
    pub(super) agent: String,
    pub(super) calls: usize,
    pub(super) sessions: usize,
    pub(super) avg_calls_per_session: Option<f64>,
    pub(super) estimated_tokens: usize,
    pub(super) p50_ms: Option<u64>,
    pub(super) last_seen_ms: u64,
}

/// Calls and estimated response tokens starting at `ts_ms` (one histogram bucket).
#[derive(Clone, Serialize)]
pub(super) struct TelemetryBucket {
    pub(super) ts_ms: u64,
    pub(super) calls: usize,
    pub(super) estimated_tokens: usize,
}

pub(super) fn summarize_telemetry(
    events: &[MetricEvent],
    now_ms: u64,
    window: Option<&str>,
    allowed: &dyn Fn(&str) -> bool,
) -> TelemetryStatus {
    let (window, window_ms) = telemetry_window(window);
    let cutoff = window_ms.map(|span| now_ms.saturating_sub(span));
    let in_scope = |event: &MetricEvent| allowed(&event.repo);
    let in_window =
        |event: &MetricEvent| in_scope(event) && cutoff.is_none_or(|cutoff| event.ts_ms >= cutoff);
    let scoped: Vec<MetricEvent>;
    let matching: &[MetricEvent] = if events.iter().all(in_window) {
        events
    } else {
        scoped = events
            .iter()
            .filter(|event| in_window(event))
            .cloned()
            .collect();
        &scoped
    };
    let report = telemetry::summarize(matching, StatsFilter::default());
    let coordination = coordination_status(matching, &report);
    let cutoff_1m = now_ms.saturating_sub(RECENT_VELOCITY_WINDOW_MS);
    let cutoff_5m = now_ms.saturating_sub(RECENT_TOKEN_WINDOW_MS);
    let mut recent_calls_per_min = 0usize;
    let mut recent_bytes_5m = 0usize;
    let mut tool_bytes = BTreeMap::<&str, usize>::new();
    for event in matching {
        if event.ts_ms >= cutoff_1m {
            recent_calls_per_min = recent_calls_per_min.saturating_add(1);
        }
        if event.ts_ms >= cutoff_5m {
            recent_bytes_5m = recent_bytes_5m.saturating_add(event.response_bytes);
        }
        let entry = tool_bytes.entry(event.tool.as_str()).or_default();
        *entry = entry.saturating_add(event.response_bytes);
    }
    let mut tools: Vec<TelemetryToolStatus> = report
        .tools
        .into_iter()
        .map(|(tool, stats)| {
            let response_bytes = tool_bytes.get(tool.as_str()).copied().unwrap_or(0);
            TelemetryToolStatus {
                tool,
                calls: stats.calls,
                failures: stats.failures,
                p50_ms: stats.p50_ms,
                p95_ms: stats.p95_ms,
                avg_response_bytes: stats.avg_response_bytes,
                response_bytes,
                estimated_tokens: response_bytes / 4,
            }
        })
        .collect();
    tools.sort_by(|left, right| {
        right
            .calls
            .cmp(&left.calls)
            .then_with(|| right.response_bytes.cmp(&left.response_bytes))
            .then_with(|| left.tool.cmp(&right.tool))
    });
    tools.truncate(MAX_TELEMETRY_TOOLS);
    let mut status = TelemetryStatus {
        calls: report.total_calls,
        ok: report.ok_calls,
        failed: report.failed_calls,
        truncated: report.truncated_calls,
        commits: report.total_commits,
        calls_per_commit: report.calls_per_commit,
        response_bytes: report.total_response_bytes,
        avg_response_bytes: report.avg_response_bytes,
        estimated_tokens: report.total_response_bytes / 4,
        p50_ms: report.overall_p50_ms,
        p95_ms: report.overall_p95_ms,
        avg_ms: avg_ms(report.total_duration_ms, report.total_calls),
        recent_calls_per_min,
        recent_tokens: recent_bytes_5m / 4,
        tools,
        coordination,
        window,
        all_time_calls: events.iter().filter(|event| in_scope(event)).count(),
        all_time_since_ms: events
            .iter()
            .filter(|event| in_scope(event))
            .map(|event| event.ts_ms)
            .min(),
        ..TelemetryStatus::default()
    };
    let range = window_ms.map(|span| (now_ms.saturating_sub(span), now_ms));
    record_telemetry_activity(&mut status, matching, range);
    status
}

/// Parse `?window=` (`15m`, `1h`, `24h`, `7d`, `all`; trimmed, case-insensitive) into its
/// canonical name and span. Anything else falls back to `all` so callers never break.
fn telemetry_window(raw: Option<&str>) -> (&'static str, Option<u64>) {
    raw.map(str::trim)
        .and_then(|raw| {
            TELEMETRY_WINDOWS
                .iter()
                .find(|(name, _)| raw.eq_ignore_ascii_case(name))
        })
        .copied()
        .unwrap_or(("all", None))
}

/// Fill the window-scoped activity fields: observed span, idle-gap sessions, per-agent
/// rollups and the call / token histogram. `range` is the fixed window (`None` = `all`,
/// which spans the first through the last matching event).
fn record_telemetry_activity(
    status: &mut TelemetryStatus,
    events: &[MetricEvent],
    range: Option<(u64, u64)>,
) {
    status.since_ms = events.iter().map(|event| event.ts_ms).min();
    status.until_ms = events.iter().map(|event| event.ts_ms).max();
    let sessions = telemetry_sessions(events);
    status.session_count = sessions
        .values()
        .fold(0_usize, |total, count| total.saturating_add(*count));
    (status.agent_count, status.identity_count) = telemetry_instance_counts(events);
    status.avg_calls_per_session = telemetry::ratio(status.calls, status.session_count);
    status.avg_tokens_per_session = status
        .estimated_tokens
        .checked_div(status.session_count)
        .unwrap_or(0);
    status.agents = telemetry_agents(events, &sessions);
    let range = range.or(status.since_ms.zip(status.until_ms));
    (status.bucket_ms, status.buckets) = telemetry_buckets(events, range);
}

/// The 12-hex session tag of a telemetry `session_id`. Older logs hold the full SHA-256 hex of
/// the same token, whose prefix IS the tag, so a session spanning the upgrade counts once.
fn telemetry_session_key(session_id: &str) -> &str {
    session_id
        .get(..crate::session_token::SESSION_TAG_LEN)
        .unwrap_or(session_id)
}

/// `(agent instances, token identities)`. An instance is a distinct `(agent_id, session tag)`;
/// legacy events without a session id fall back to one instance per `agent_id`.
fn telemetry_instance_counts(events: &[MetricEvent]) -> (usize, usize) {
    let mut instances = BTreeSet::<(&str, &str)>::new();
    let mut identities = BTreeSet::<&str>::new();
    for event in events {
        identities.insert(event.agent_id.as_str());
        instances.insert((
            event.agent_id.as_str(),
            telemetry_session_key(&event.session_id),
        ));
    }
    (instances.len(), identities.len())
}

/// Working sessions per agent. Each `(agent, session id)` stream, or `(agent, repo)` for
/// events without a session id, splits wherever it idles longer than
/// [`SESSION_IDLE_GAP_MS`], so one long-lived SGP connection reused across days still
/// counts as separate working sessions.
fn telemetry_sessions(events: &[MetricEvent]) -> BTreeMap<&str, usize> {
    let mut streams = BTreeMap::<(&str, bool, &str), Vec<u64>>::new();
    for event in events {
        let has_session = !event.session_id.is_empty();
        let scope = if has_session {
            telemetry_session_key(&event.session_id)
        } else {
            event.repo.as_str()
        };
        streams
            .entry((event.agent_id.as_str(), has_session, scope))
            .or_default()
            .push(event.ts_ms);
    }
    let mut sessions = BTreeMap::<&str, usize>::new();
    for ((agent, _, _), mut stamps) in streams {
        stamps.sort_unstable();
        let splits = stamps
            .windows(2)
            .filter(|pair| pair[1].saturating_sub(pair[0]) > SESSION_IDLE_GAP_MS)
            .count();
        let count = sessions.entry(agent).or_default();
        *count = count.saturating_add(splits.saturating_add(1));
    }
    sessions
}

/// Per-agent rollups, busiest first, capped at [`MAX_TELEMETRY_AGENTS`].
fn telemetry_agents(
    events: &[MetricEvent],
    sessions: &BTreeMap<&str, usize>,
) -> Vec<TelemetryAgentStatus> {
    let mut samples = BTreeMap::<&str, (Vec<u64>, usize, u64)>::new();
    for event in events {
        let (durations, bytes, last_seen_ms) = samples.entry(event.agent_id.as_str()).or_default();
        durations.push(event.duration_ms);
        *bytes = bytes.saturating_add(event.response_bytes);
        *last_seen_ms = (*last_seen_ms).max(event.ts_ms);
    }
    let mut agents: Vec<TelemetryAgentStatus> = samples
        .into_iter()
        .map(|(agent, (mut durations, bytes, last_seen_ms))| {
            durations.sort_unstable();
            let calls = durations.len();
            let agent_sessions = sessions.get(agent).copied().unwrap_or(0);
            TelemetryAgentStatus {
                agent: agent.to_owned(),
                calls,
                sessions: agent_sessions,
                avg_calls_per_session: telemetry::ratio(calls, agent_sessions),
                estimated_tokens: bytes / 4,
                p50_ms: telemetry::percentile(&durations, 50),
                last_seen_ms,
            }
        })
        .collect();
    agents.sort_by(|left, right| {
        right
            .calls
            .cmp(&left.calls)
            .then_with(|| right.last_seen_ms.cmp(&left.last_seen_ms))
            .then_with(|| left.agent.cmp(&right.agent))
    });
    agents.truncate(MAX_TELEMETRY_AGENTS);
    agents
}

/// [`TELEMETRY_BUCKETS`] equal-width call / token buckets tiling the inclusive `range`,
/// with the bucket width in ms. No buckets without a range (no events under `all`).
fn telemetry_buckets(
    events: &[MetricEvent],
    range: Option<(u64, u64)>,
) -> (u64, Vec<TelemetryBucket>) {
    let Some((start, end)) = range else {
        return (0, Vec::new());
    };
    let span = end.saturating_sub(start).saturating_add(1);
    let width = span.div_ceil(TELEMETRY_BUCKETS).max(1);
    let mut buckets: Vec<TelemetryBucket> = (0..TELEMETRY_BUCKETS)
        .map(|index| TelemetryBucket {
            ts_ms: start.saturating_add(index.saturating_mul(width)),
            calls: 0,
            estimated_tokens: 0,
        })
        .collect();
    let mut bytes = vec![0_usize; buckets.len()];
    let last = buckets.len().saturating_sub(1);
    for event in events {
        let offset = event.ts_ms.saturating_sub(start) / width;
        let index = usize::try_from(offset).map_or(last, |index| index.min(last));
        if let (Some(bucket), Some(total)) = (buckets.get_mut(index), bytes.get_mut(index)) {
            bucket.calls = bucket.calls.saturating_add(1);
            *total = total.saturating_add(event.response_bytes);
        }
    }
    for (bucket, total) in buckets.iter_mut().zip(bytes) {
        bucket.estimated_tokens = total / 4;
    }
    (width, buckets)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "telemetry average latency is approximate display observability"
)]
fn avg_ms(total_duration_ms: u64, total_calls: usize) -> f64 {
    if total_calls == 0 {
        0.0
    } else {
        total_duration_ms as f64 / total_calls as f64
    }
}

#[derive(Clone, Default, Serialize)]
pub(super) struct CoordinationStatus {
    unique_sessions: usize,
    ttfc_p50_ms: Option<u64>,
    clean_rebase_rate: Option<f64>,
    sibling_reuse_rate: Option<f64>,
    written_symbols_p50: Option<u64>,
    sgp_calls: usize,
    sgp_first_try_valid_rate: Option<f64>,
    auto_rebase_saves: Option<usize>,
    seam_smell_rate: Option<f64>,
    in_flight_overlap_warnings: Option<usize>,
}

fn coordination_status(
    events: &[MetricEvent],
    report: &telemetry::StatsReport,
) -> CoordinationStatus {
    let score = &report.coordination;
    let unique_sessions = if score.unique_sessions > 0 {
        score.unique_sessions
    } else {
        events
            .iter()
            .filter(|event| !event.session_id.is_empty())
            .map(|event| telemetry_session_key(&event.session_id))
            .collect::<BTreeSet<_>>()
            .len()
    };
    CoordinationStatus {
        unique_sessions,
        ttfc_p50_ms: score.ttfc_p50_ms,
        clean_rebase_rate: score.clean_rebase_rate,
        sibling_reuse_rate: score.sibling_reuse_rate,
        written_symbols_p50: score.written_symbols_p50,
        sgp_calls: score.sgp_calls,
        sgp_first_try_valid_rate: score.sgp_first_try_valid_rate,
        auto_rebase_saves: (score.auto_rebase_saves > 0
            || score.sgp_calls > 0
            || score.clean_rebases > 0)
            .then_some(score.auto_rebase_saves),
        seam_smell_rate: score.seam_smell_rate,
        in_flight_overlap_warnings: (score.in_flight_overlap_warnings > 0
            || score.sessions_with_commits > 0
            || score.sgp_calls > 0)
            .then_some(score.in_flight_overlap_warnings),
    }
}

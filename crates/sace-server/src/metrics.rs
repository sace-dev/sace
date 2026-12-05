//! Lock-free atomic Prometheus `/metrics` exporter and per-agent token-bucket rate limiter.

use crate::AppState;
use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, TryLockError};

/// Server-wide lock-free telemetry: monotonic counters, up/down gauges and latency
/// histograms, rendered in Prometheus text exposition format at `GET /metrics`.
///
/// Every request-path field is a plain atomic, so recording a sample never takes a lock;
/// only the process sampler and its per-label breakdown use mutexes.
#[derive(Debug, Default)]
pub struct ServerMetrics {
    pub requests_total: AtomicU64,
    pub reads_total: AtomicU64,
    pub writes_total: AtomicU64,
    pub commits_total: AtomicU64,
    pub commits_failed_total: AtomicU64,
    pub conflicts_total: AtomicU64,
    pub rate_limited_total: AtomicU64,
    pub idempotency_hits_total: AtomicU64,
    pub leases_reaped_total: AtomicU64,
    pub active_txs_gauge: AtomicU64,
    pub compiler_queue_depth_gauge: AtomicU64,
    pub sse_subscribers_gauge: AtomicU64,
    /// Resident set size of this process in bytes, refreshed on `GET /metrics` scrapes.
    pub process_rss_bytes_gauge: AtomicU64,
    /// Cumulative user + system CPU time of this process in microseconds, refreshed on
    /// `GET /metrics` scrapes and never moved backwards.
    pub process_cpu_micros_total: AtomicU64,
    /// Resident set size of the `sace-server` process alone (no descendants) in bytes.
    pub server_rss_bytes_gauge: AtomicU64,
    /// Summed resident set size of every live descendant (adapter) process in bytes.
    pub adapters_rss_bytes_gauge: AtomicU64,
    /// Number of live descendant processes found by the last process sample.
    pub adapter_process_count_gauge: AtomicU64,
    /// Descendants grouped by readable label, largest RSS first (last process sample).
    adapter_groups: Mutex<Vec<ProcessGroupUsage>>,
    /// Start of the last process sample. Scrapes use a nonblocking lock so only one can
    /// sample the host at a time even if the query spans several refresh intervals.
    process_sampled_at_ms: Mutex<Option<u64>>,
    pub read_duration_ms: LatencyHistogram,
    pub commit_duration_ms: LatencyHistogram,
}

impl ServerMetrics {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one to a counter or gauge.
    pub fn inc(metric: &AtomicU64) {
        metric.fetch_add(1, Ordering::Relaxed);
    }

    /// Subtract one from a gauge, saturating at zero so an unmatched decrement can never
    /// wrap the gauge around to `u64::MAX`.
    pub fn dec(gauge: &AtomicU64) {
        // `Err` only means the gauge was already zero, which is exactly the saturation we want.
        let _ = gauge.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_sub(1));
    }

    /// Overwrite a gauge with a freshly sampled value (e.g. a queue depth).
    pub fn set(gauge: &AtomicU64, value: u64) {
        gauge.store(value, Ordering::Relaxed);
    }

    /// Refresh process-tree RSS and CPU at most once per sampling interval.
    /// Status and Prometheus scrapes run this on a blocking thread. A failed
    /// sample retains the last values. Returns whether a sample was recorded.
    pub fn refresh_process_sample(&self, now_ms: u64) -> bool {
        let mut last_sample = match self.process_sampled_at_ms.try_lock() {
            Ok(last_sample) => last_sample,
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
            Err(TryLockError::WouldBlock) => return false,
        };
        if last_sample.is_some_and(|last| now_ms.abs_diff(last) < PROCESS_SAMPLE_MIN_INTERVAL_MS) {
            return false;
        }
        *last_sample = Some(now_ms);
        let Some(sample) = sample_process() else {
            return false;
        };
        Self::set(&self.process_rss_bytes_gauge, sample.rss_bytes);
        Self::set(&self.server_rss_bytes_gauge, sample.server_rss_bytes);
        Self::set(&self.adapters_rss_bytes_gauge, sample.adapters_rss_bytes);
        Self::set(
            &self.adapter_process_count_gauge,
            sample.adapter_process_count,
        );
        self.process_cpu_micros_total
            .fetch_max(sample.cpu_micros, Ordering::Relaxed);
        *self
            .adapter_groups
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = sample.adapter_groups;
        true
    }

    /// Descendant processes of the last process sample grouped by readable label (e.g.
    /// `node (adapters/ts)`), largest RSS first; empty until the first sample.
    #[must_use]
    pub fn adapter_groups(&self) -> Vec<ProcessGroupUsage> {
        self.adapter_groups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Render every metric in Prometheus text exposition format (`version=0.0.4`).
    pub fn render_prometheus(&self) -> String {
        let counters: [(&str, &str, &AtomicU64); 9] = [
            (
                "sace_requests_total",
                "HTTP/MCP requests received.",
                &self.requests_total,
            ),
            (
                "sace_reads_total",
                "Read operations served.",
                &self.reads_total,
            ),
            (
                "sace_writes_total",
                "Write operations staged.",
                &self.writes_total,
            ),
            (
                "sace_commits_total",
                "Transactions committed.",
                &self.commits_total,
            ),
            (
                "sace_commits_failed_total",
                "Commit attempts that failed validation or storage.",
                &self.commits_failed_total,
            ),
            (
                "sace_conflicts_total",
                "Commit conflicts detected.",
                &self.conflicts_total,
            ),
            (
                "sace_rate_limited_total",
                "Requests rejected with 429 by the per-agent rate limiter.",
                &self.rate_limited_total,
            ),
            (
                "sace_idempotency_hits_total",
                "Requests answered from the idempotency cache.",
                &self.idempotency_hits_total,
            ),
            (
                "sace_leases_reaped_total",
                "Expired transaction leases reaped.",
                &self.leases_reaped_total,
            ),
        ];
        let gauges: [(&str, &str, &AtomicU64); 4] = [
            (
                "sace_active_txs",
                "Currently open transactions.",
                &self.active_txs_gauge,
            ),
            (
                "sace_compiler_queue_depth",
                "Jobs waiting in the compiler queue.",
                &self.compiler_queue_depth_gauge,
            ),
            (
                "sace_sse_subscribers",
                "Connected SSE subscribers.",
                &self.sse_subscribers_gauge,
            ),
            (
                "sace_process_rss_bytes",
                "Resident set size of the server process in bytes.",
                &self.process_rss_bytes_gauge,
            ),
        ];
        let mut out = String::with_capacity(4096);
        // `fmt::Write` for `String` is infallible, so the discarded results can never be `Err`.
        for (kind, family) in [("counter", &counters[..]), ("gauge", &gauges[..])] {
            for &(name, help, value) in family {
                let _ = writeln!(out, "# HELP {name} {help}");
                let _ = writeln!(out, "# TYPE {name} {kind}");
                let _ = writeln!(out, "{name} {}", value.load(Ordering::Relaxed));
            }
        }
        // Integer microseconds rendered as `<secs>.<micros>`: exact, no float rounding.
        let cpu_micros = self.process_cpu_micros_total.load(Ordering::Relaxed);
        let _ = writeln!(
            out,
            "# HELP sace_process_cpu_seconds_total User + system CPU time of the server process in seconds."
        );
        let _ = writeln!(out, "# TYPE sace_process_cpu_seconds_total counter");
        let _ = writeln!(
            out,
            "sace_process_cpu_seconds_total {}.{:06}",
            cpu_micros / 1_000_000,
            cpu_micros % 1_000_000
        );
        self.read_duration_ms.render_prometheus(
            &mut out,
            "sace_read_duration_ms",
            "Read request latency in milliseconds.",
        );
        self.commit_duration_ms.render_prometheus(
            &mut out,
            "sace_commit_duration_ms",
            "Commit latency in milliseconds.",
        );
        out
    }
}

async fn metrics_handler(State(state): State<AppState>) -> Response {
    let metrics = Arc::clone(&state.metrics);
    let now_ms = state.clock.now_ms();
    // Sampling may spawn `ps`, so keep it off the async workers. A failed join only loses
    // this refresh; the last cached process values are still served.
    let _ = tokio::task::spawn_blocking(move || metrics.refresh_process_sample(now_ms)).await;
    // The reaper can be waiting for a busy repo. Sample only open pools and read the
    // queue/permit counters directly so a scrape never waits for repo maintenance.
    let mut queued = 0usize;
    let mut active = 0usize;
    for handle in state.registry.open_repo_handles_snapshot() {
        let pool = handle.compiler_pool();
        queued = queued.saturating_add(pool.queued());
        active = active.saturating_add(pool.active_workers());
    }
    ServerMetrics::set(
        &state.metrics.compiler_queue_depth_gauge,
        u64::try_from(queued).unwrap_or(u64::MAX),
    );
    // Lane scheduler gauges / 429 counters (issue #101) follow the server counters.
    let mut body = state.metrics.render_prometheus();
    let _ = writeln!(
        body,
        "# HELP sace_compiler_active_workers Leased compiler workers and validations on dedicated adapters.\n\
         # TYPE sace_compiler_active_workers gauge\n\
         sace_compiler_active_workers {active}"
    );
    state
        .registry
        .config()
        .scheduler
        .render_prometheus(&mut body);
    ([(header::CONTENT_TYPE, PROMETHEUS_CONTENT_TYPE)], body).into_response()
}

/// Mount Prometheus `/metrics`.
pub fn routes() -> Router<AppState> {
    Router::new().route("/metrics", get(metrics_handler))
}

/// Inclusive upper bounds (milliseconds) of the finite latency buckets; a final `+Inf`
/// bucket catches everything slower.
pub const LATENCY_BUCKET_BOUNDS_MS: [u64; 6] = [1, 5, 20, 50, 200, 1000];

/// Content type of the Prometheus text exposition format served at `GET /metrics`.
pub const PROMETHEUS_CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";

/// Fixed-bucket, lock-free latency histogram in milliseconds.
///
/// Slot `i` counts observations in `(bound[i-1], bound[i]]` (Prometheus `le` is inclusive);
/// the last slot is the `+Inf` overflow. Rendering accumulates the slots into Prometheus'
/// cumulative buckets.
#[derive(Debug, Default)]
pub struct LatencyHistogram {
    buckets: [AtomicU64; LATENCY_BUCKET_BOUNDS_MS.len() + 1],
    sum_ms: AtomicU64,
    count: AtomicU64,
}

impl LatencyHistogram {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one observation of `ms` milliseconds.
    pub fn observe_ms(&self, ms: u64) {
        let slot = LATENCY_BUCKET_BOUNDS_MS
            .iter()
            .position(|&bound| ms <= bound)
            .unwrap_or(LATENCY_BUCKET_BOUNDS_MS.len());
        if let Some(bucket) = self.buckets.get(slot) {
            bucket.fetch_add(1, Ordering::Relaxed);
        }
        self.sum_ms.fetch_add(ms, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
    }

    /// Number of observations recorded.
    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    /// Sum of all observed milliseconds.
    pub fn sum_ms(&self) -> u64 {
        self.sum_ms.load(Ordering::Relaxed)
    }

    /// Append this histogram to `out` in Prometheus text format.
    ///
    /// `_count` is emitted as the cumulative `+Inf` bucket, so the exposition invariant
    /// `le="+Inf" == _count` holds even while other threads are recording.
    pub fn render_prometheus(&self, out: &mut String, name: &str, help: &str) {
        // `fmt::Write` for `String` is infallible, so the discarded results can never be `Err`.
        let _ = writeln!(out, "# HELP {name} {help}");
        let _ = writeln!(out, "# TYPE {name} histogram");
        let mut cumulative: u64 = 0;
        for (slot, bucket) in self.buckets.iter().enumerate() {
            cumulative = cumulative.wrapping_add(bucket.load(Ordering::Relaxed));
            match LATENCY_BUCKET_BOUNDS_MS.get(slot) {
                Some(bound) => {
                    let _ = writeln!(out, "{name}_bucket{{le=\"{bound}\"}} {cumulative}");
                }
                None => {
                    let _ = writeln!(out, "{name}_bucket{{le=\"+Inf\"}} {cumulative}");
                }
            }
        }
        let _ = writeln!(out, "{name}_sum {}", self.sum_ms());
        let _ = writeln!(out, "{name}_count {cumulative}");
    }
}

/// Build the `GET /metrics` response: Prometheus text with its versioned content type.
pub fn prometheus_response(metrics: &ServerMetrics) -> Response {
    (
        [(header::CONTENT_TYPE, PROMETHEUS_CONTENT_TYPE)],
        metrics.render_prometheus(),
    )
        .into_response()
}

/// One agent's token bucket in fixed-point units: one token is `units_per_token` units and
/// each elapsed millisecond adds `refill_units_per_ms` units, so refill is exact integer math.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Bucket {
    units: u64,
    last_ms: u64,
}

/// Mutable limiter state guarded by the [`AgentRateLimiter`] mutex.
#[derive(Debug, Default)]
struct LimiterState {
    buckets: BTreeMap<String, Bucket>,
    next_sweep_ms: u64,
}

/// Per-agent token-bucket rate limiter with an injected clock (`now_ms`), so behaviour is
/// fully deterministic under test and replay.
///
/// Each agent gets `burst` tokens, refilled at `tokens_per_window` tokens every `window_ms`.
/// Idle buckets are evicted once they would have refilled to capacity; that eviction is
/// lossless (a returning agent gets a fresh, full bucket, exactly what it would have had), so
/// memory is bounded by the agents active within roughly two full-refill periods and 10,000
/// ephemeral agent ids cannot leak.
#[derive(Debug)]
pub struct AgentRateLimiter {
    capacity_units: u64,
    units_per_token: u64,
    refill_units_per_ms: u64,
    full_refill_ms: u64,
    state: Mutex<LimiterState>,
}

impl AgentRateLimiter {
    /// `burst` tokens of capacity, refilled at `tokens_per_window` tokens per `window_ms`.
    /// Zero arguments are clamped to 1 so a misconfiguration can never wedge the limiter shut.
    pub fn new(burst: u32, tokens_per_window: u32, window_ms: u64) -> Self {
        let units_per_token = window_ms.max(1);
        let refill_units_per_ms = u64::from(tokens_per_window.max(1));
        let capacity_units = u64::from(burst.max(1)).saturating_mul(units_per_token);
        Self {
            capacity_units,
            units_per_token,
            refill_units_per_ms,
            full_refill_ms: capacity_units.div_ceil(refill_units_per_ms),
            state: Mutex::new(LimiterState::default()),
        }
    }

    /// `rate_per_sec` sustained requests per second with bursts of up to `burst`.
    pub fn per_second(rate_per_sec: u32, burst: u32) -> Self {
        Self::new(burst, rate_per_sec, 1000)
    }

    /// Spend one token for `agent_id` at `now_ms`, or return `Err(retry_after_secs)`: the
    /// whole seconds (at least 1, rounded up) until the next token is available.
    pub fn check_allow(&self, agent_id: &str, now_ms: u64) -> Result<(), u64> {
        let mut guard = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let state = &mut *guard;
        if now_ms >= state.next_sweep_ms {
            state
                .buckets
                .retain(|_, bucket| self.refilled_units(bucket, now_ms) < self.capacity_units);
            state.next_sweep_ms = now_ms.saturating_add(self.full_refill_ms);
        }
        if let Some(bucket) = state.buckets.get_mut(agent_id) {
            return self.take_token(bucket, now_ms);
        }
        let mut bucket = Bucket {
            units: self.capacity_units,
            last_ms: now_ms,
        };
        let verdict = self.take_token(&mut bucket, now_ms);
        state.buckets.insert(agent_id.to_owned(), bucket);
        verdict
    }

    /// Number of agents currently holding a bucket (for tests and diagnostics).
    pub fn tracked_agents(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .buckets
            .len()
    }

    /// Units `bucket` holds at `now_ms`; a clock that went backwards mints nothing.
    fn refilled_units(&self, bucket: &Bucket, now_ms: u64) -> u64 {
        let elapsed_ms = now_ms.saturating_sub(bucket.last_ms);
        bucket
            .units
            .saturating_add(elapsed_ms.saturating_mul(self.refill_units_per_ms))
            .min(self.capacity_units)
    }

    fn take_token(&self, bucket: &mut Bucket, now_ms: u64) -> Result<(), u64> {
        bucket.units = self.refilled_units(bucket, now_ms);
        bucket.last_ms = bucket.last_ms.max(now_ms);
        if let Some(rest) = bucket.units.checked_sub(self.units_per_token) {
            bucket.units = rest;
            return Ok(());
        }
        let deficit_units = self.units_per_token - bucket.units;
        let wait_ms = deficit_units.div_ceil(self.refill_units_per_ms);
        Err(wait_ms.div_ceil(1000).max(1))
    }
}

/// HTTP `429 Too Many Requests` with a `Retry-After` header (whole seconds, at least 1) and a
/// JSON error body.
pub fn rate_limit_response(retry_after_secs: u64) -> Response {
    let retry_after_secs = retry_after_secs.max(1);
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, retry_after_secs.to_string())],
        Json(json!({
            "ok": false,
            "error": {
                "code": "rate_limited",
                "message": format!(
                    "agent exceeded its request budget; retry after {retry_after_secs}s"
                ),
                "retry_after_secs": retry_after_secs,
            },
        })),
    )
        .into_response()
}

mod process;
#[cfg(test)]
mod tests;

pub(crate) use process::adapter_rss_bytes;
pub use process::{
    PROCESS_SAMPLE_MIN_INTERVAL_MS, ProcessGroupUsage, ProcessSample, sample_process,
};

#[cfg(test)]
use process::{
    MAX_PROCESS_GROUPS, ProcessRow, ProcessTreeTotals, aggregate_process_rows,
    parse_cputime_micros, parse_proc_stat_cpu_micros, parse_proc_status_rss_bytes, parse_ps_line,
    parse_windows_process_rows, process_group_label, windows_process_label,
};

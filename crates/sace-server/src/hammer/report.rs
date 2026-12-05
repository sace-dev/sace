use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::config::{HammerConfig, HammerLang, HammerMode};
use super::metrics::{Lane, LaneStats, Recorder, lock, per_second};
use super::resources::ResourceUsage;

/// One configured regression threshold and how the run measured against it.
#[derive(Debug, Clone, PartialEq)]
pub struct ThresholdCheck {
    /// The flag that set it (`--max-commit-p95-ms`, `--max-rss-mb`, `--max-disk-kb-per-commit`).
    pub flag: &'static str,
    /// The configured ceiling, in the flag's unit.
    pub limit: f64,
    /// The measured value in the flag's unit (`None` = not measured, which fails).
    pub observed: Option<f64>,
}

impl ThresholdCheck {
    /// Measured and within the limit.
    pub fn passed(&self) -> bool {
        self.observed.is_some_and(|observed| observed <= self.limit)
    }

    /// `ok`, `BREACH` or `FAIL (not measured)`.
    pub fn result(&self) -> &'static str {
        match (self.observed, self.passed()) {
            (None, _) => "FAIL (not measured)",
            (Some(_), true) => "ok",
            (Some(_), false) => "BREACH",
        }
    }
}

/// The regression thresholds of `cfg`, measured against a finished run.
pub(super) fn threshold_checks(
    cfg: &HammerConfig,
    commit: Option<&LaneStats>,
    resources: &ResourceUsage,
    commits_landed: u64,
) -> Vec<ThresholdCheck> {
    let measured = [
        (
            "--max-commit-p95-ms",
            cfg.max_commit_p95_ms,
            commit
                .filter(|stats| stats.count > 0)
                .map(|stats| stats.p95_ms),
        ),
        (
            "--max-rss-mb",
            cfg.max_rss_mb,
            resources
                .peak_rss_bytes
                .map(|bytes| bytes_to_unit(bytes, MIB)),
        ),
        (
            "--max-disk-kb-per-commit",
            cfg.max_disk_kb_per_commit,
            disk_per_commit(resources, commits_landed).map(|bytes| bytes / 1024.0),
        ),
    ];
    measured
        .into_iter()
        .filter_map(|(flag, limit, observed)| {
            limit.map(|limit| ThresholdCheck {
                flag,
                limit,
                observed,
            })
        })
        .collect()
}

/// Bytes per MiB.
pub(super) const MIB: u64 = 1024 * 1024;

#[expect(
    clippy::cast_precision_loss,
    reason = "report sizes are approximate by design"
)]
pub(super) fn bytes_to_unit(bytes: u64, unit: u64) -> f64 {
    bytes as f64 / unit.max(1) as f64
}

/// Disk bytes written per landed commit (`None` when unmeasured or nothing landed).
pub(super) fn disk_per_commit(resources: &ResourceUsage, commits_landed: u64) -> Option<f64> {
    let written = resources.disk_bytes_written?;
    (commits_landed > 0).then(|| bytes_to_unit(written, commits_landed))
}

/// `value` with `decimals` fraction digits, or `n/a`.
pub(super) fn fmt_opt(value: Option<f64>, decimals: usize) -> String {
    value.map_or_else(|| "n/a".to_string(), |value| format!("{value:.decimals$}"))
}

/// Outcome of one hammer run: invariant checkers, throughput, latency and HTTP statistics.
#[derive(Debug, Clone)]
pub struct HammerReport {
    pub run_id: String,
    pub mode: HammerMode,
    pub lang: HammerLang,
    pub agents: usize,
    pub branch: String,
    pub elapsed: Duration,
    /// Set when the run could not start (bad endpoint, unreachable server, refused setup).
    pub setup_error: Option<String>,
    // Invariants: every one of these must stay 0.
    /// A `tx_id` handed to two live agents, or another agent's symbol in a `preview_tx` /
    /// `diff_tx` of this agent's tx.
    pub tx_aliasing_violations: u64,
    /// A deliberately broken edit that committed.
    pub poison_commit_accepted: u64,
    /// An `Idempotency-Key` replay that committed again.
    pub idempotency_violations: u64,
    /// `Broken pipe` / `adapter write error` answers.
    pub broken_pipe_errors: u64,
    /// Landed writes (a function's last value or a mid-file helper) missing on the post-run
    /// read-back.
    pub lost_writes: u64,
    // Restart tracking.
    pub sessions_initialized: u64,
    pub sessions_survived_restart: u64,
    pub sessions_lost_on_restart: u64,
    pub transport_errors: u64,
    // Throughput.
    pub requests: u64,
    pub fast_ops: u64,
    pub commits_attempted: u64,
    pub commits_landed: u64,
    pub commits_rejected: u64,
    pub conflicts: u64,
    pub conflicts_recovered: u64,
    pub stage_rejected: u64,
    pub poison_attempts: u64,
    pub poison_rejected: u64,
    pub idempotency_replays: u64,
    pub idempotency_replay_errors: u64,
    pub tests_run: u64,
    pub tests_failed: u64,
    pub rate_limited: u64,
    pub agents_failed: u64,
    pub cycle_errors: u64,
    pub lines_committed: u64,
    /// Mid-file `create_symbol` helpers that landed.
    pub helpers_created: u64,
    /// Agents whose landed writes the post-run read-back checked.
    pub readback_checked: u64,
    /// Why the post-run read-back could not run (fails the verdict).
    pub readback_error: Option<String>,
    /// Server peak RSS and disk bytes written.
    pub resources: ResourceUsage,
    /// Configured regression thresholds and how the run measured against them.
    pub thresholds: Vec<ThresholdCheck>,
    /// Latency per lane (`fast_ast`, `compile`, `commit`, `test`, `readback`).
    pub lanes: BTreeMap<String, LaneStats>,
    /// Answers per HTTP status (plus `transport_error` / `timeout`).
    pub http_status: BTreeMap<String, u64>,
    /// Messages of the first invariant violations.
    pub violations: Vec<String>,
    /// Messages of the first failed iterations (not violations).
    pub error_samples: Vec<String>,
}

impl HammerReport {
    pub(super) fn from_run(
        cfg: &HammerConfig,
        run_id: &str,
        rec: &Recorder,
        elapsed: Duration,
        setup_error: Option<String>,
    ) -> Self {
        let c = &rec.c;
        let get = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let lanes: BTreeMap<String, LaneStats> = lock(&rec.lanes)
            .iter()
            .map(|(lane, samples)| (lane.name().to_string(), samples.stats()))
            .collect();
        let resources = lock(&rec.resources).clone();
        let commits_landed = get(&c.commits_landed);
        let thresholds = threshold_checks(
            cfg,
            lanes.get(Lane::Commit.name()),
            &resources,
            commits_landed,
        );
        Self {
            run_id: run_id.to_string(),
            mode: cfg.mode,
            lang: cfg.lang,
            agents: cfg.agents,
            branch: cfg.branch.clone(),
            elapsed,
            setup_error,
            tx_aliasing_violations: get(&c.tx_aliasing_violations),
            poison_commit_accepted: get(&c.poison_commit_accepted),
            idempotency_violations: get(&c.idempotency_violations),
            broken_pipe_errors: get(&c.broken_pipe_errors),
            lost_writes: get(&c.lost_writes),
            sessions_initialized: get(&c.sessions_initialized),
            sessions_survived_restart: get(&c.sessions_survived_restart),
            sessions_lost_on_restart: get(&c.sessions_lost_on_restart),
            transport_errors: get(&c.transport_errors),
            requests: get(&c.requests),
            fast_ops: get(&c.fast_ops),
            commits_attempted: get(&c.commits_attempted),
            commits_landed,
            commits_rejected: get(&c.commits_rejected),
            conflicts: get(&c.conflicts),
            conflicts_recovered: get(&c.conflicts_recovered),
            stage_rejected: get(&c.stage_rejected),
            poison_attempts: get(&c.poison_attempts),
            poison_rejected: get(&c.poison_rejected),
            idempotency_replays: get(&c.idempotency_replays),
            idempotency_replay_errors: get(&c.idempotency_replay_errors),
            tests_run: get(&c.tests_run),
            tests_failed: get(&c.tests_failed),
            rate_limited: get(&c.rate_limited),
            agents_failed: get(&c.agents_failed),
            cycle_errors: get(&c.cycle_errors),
            lines_committed: get(&c.lines_committed),
            helpers_created: get(&c.helpers_created),
            readback_checked: get(&c.readback_checked),
            readback_error: lock(&rec.readback_error).clone(),
            resources,
            thresholds,
            lanes,
            http_status: lock(&rec.http_status).clone(),
            violations: lock(&rec.violations).clone(),
            error_samples: lock(&rec.errors).clone(),
        }
    }

    /// Every invariant counter (each must stay 0).
    fn invariant_rows(&self) -> [(&'static str, u64); 5] {
        [
            ("tx_aliasing_violations", self.tx_aliasing_violations),
            ("poison_commit_accepted", self.poison_commit_accepted),
            ("idempotency_violations", self.idempotency_violations),
            ("broken_pipe_errors", self.broken_pipe_errors),
            ("lost_writes", self.lost_writes),
        ]
    }

    /// Sum of every invariant counter (must be 0).
    pub fn invariant_violations(&self) -> u64 {
        self.invariant_rows()
            .iter()
            .fold(0, |sum, (_, count)| sum.saturating_add(*count))
    }

    /// Every configured regression threshold was measured and held.
    pub fn thresholds_passed(&self) -> bool {
        self.thresholds.iter().all(ThresholdCheck::passed)
    }

    /// `PASS`: setup succeeded, every agent started, no invariant was violated, the read-back
    /// ran, every regression threshold held and the mode's workload actually ran (commits
    /// landed, reads or tests ran, poison was attempted).
    pub fn passed(&self) -> bool {
        let workload_ran = match self.mode {
            HammerMode::Mixed | HammerMode::CommitStorm | HammerMode::RestartCheck => {
                self.commits_landed > 0
            }
            HammerMode::FastOnly => self.fast_ops > 0,
            HammerMode::TestStorm => self.tests_run > 0,
            HammerMode::PoisonCommits => self.poison_attempts > 0,
        };
        self.setup_error.is_none()
            && self.readback_error.is_none()
            && self.agents_failed == 0
            && self.invariant_violations() == 0
            && self.thresholds_passed()
            && workload_ran
    }

    pub fn verdict(&self) -> &'static str {
        if self.passed() { "PASS" } else { "FAIL" }
    }

    /// Latency of the isolated `commit` lane (first attempts and post-rebase retries).
    pub fn commit_latency(&self) -> Option<&LaneStats> {
        self.lanes.get(Lane::Commit.name())
    }

    /// Server disk bytes written per landed commit.
    pub fn disk_bytes_per_commit(&self) -> Option<f64> {
        disk_per_commit(&self.resources, self.commits_landed)
    }

    pub fn commits_per_minute(&self) -> f64 {
        per_second(self.commits_landed, self.elapsed) * 60.0
    }

    /// Committed body lines extrapolated to one hour.
    pub fn estimated_lines_per_hour(&self) -> f64 {
        per_second(self.lines_committed, self.elapsed) * 3600.0
    }

    /// The `--json` report.
    pub fn to_json(&self) -> Value {
        let lanes: Map<String, Value> = self
            .lanes
            .iter()
            .map(|(name, s)| {
                let stats = json!({ "count": s.count, "p50_ms": s.p50_ms, "p95_ms": s.p95_ms,
                                    "p99_ms": s.p99_ms, "max_ms": s.max_ms });
                (name.clone(), stats)
            })
            .collect();
        let invariants: Map<String, Value> = self
            .invariant_rows()
            .iter()
            .map(|(name, count)| ((*name).to_string(), json!(count)))
            .collect();
        let restart = json!({
            "sessions_initialized": self.sessions_initialized,
            "sessions_survived_restart": self.sessions_survived_restart,
            "sessions_lost_on_restart": self.sessions_lost_on_restart,
            "transport_errors": self.transport_errors,
        });
        let mut throughput = Map::new();
        for (name, value) in self.throughput_rows() {
            throughput.insert(name.to_string(), json!(value));
        }
        throughput.insert(
            "commits_per_minute".to_string(),
            json!(self.commits_per_minute()),
        );
        throughput.insert(
            "estimated_lines_per_hour".to_string(),
            json!(self.estimated_lines_per_hour()),
        );
        let commit = self.commit_latency();
        let soak = json!({
            "commit_count": commit.map(|s| s.count),
            "commit_p50_ms": commit.map(|s| s.p50_ms),
            "commit_p95_ms": commit.map(|s| s.p95_ms),
            "commit_p99_ms": commit.map(|s| s.p99_ms),
            "readback_checked": self.readback_checked,
            "readback_error": self.readback_error,
            "helpers_created": self.helpers_created,
            "peak_rss_bytes": self.resources.peak_rss_bytes,
            "peak_rss_source": self.resources.peak_rss_source,
            "metrics_rss_max_bytes": self.resources.metrics_rss_max_bytes,
            "disk_bytes_written": self.resources.disk_bytes_written,
            "disk_source": self.resources.disk_source,
            "disk_bytes_per_commit": self.disk_bytes_per_commit(),
        });
        let thresholds: Vec<Value> = self
            .thresholds
            .iter()
            .map(|t| {
                json!({ "flag": t.flag, "limit": t.limit, "observed": t.observed,
                        "passed": t.passed(), "result": t.result() })
            })
            .collect();
        json!({
            "verdict": self.verdict(),
            "run_id": self.run_id,
            "mode": self.mode.as_str(),
            "lang": self.lang.as_str(),
            "agents": self.agents,
            "branch": self.branch,
            "elapsed_secs": self.elapsed.as_secs_f64(),
            "setup_error": self.setup_error,
            "invariants": invariants,
            "restart": restart,
            "throughput": throughput,
            "soak": soak,
            "thresholds": thresholds,
            "latency_ms": lanes,
            "http_status": self.http_status,
            "violations": self.violations,
            "error_samples": self.error_samples,
        })
    }

    fn throughput_rows(&self) -> [(&'static str, u64); 21] {
        [
            ("requests", self.requests),
            ("fast_ops", self.fast_ops),
            ("commits_attempted", self.commits_attempted),
            ("commits_landed", self.commits_landed),
            ("commits_rejected", self.commits_rejected),
            ("conflicts", self.conflicts),
            ("conflicts_recovered", self.conflicts_recovered),
            ("stage_rejected", self.stage_rejected),
            ("poison_attempts", self.poison_attempts),
            ("poison_rejected", self.poison_rejected),
            ("idempotency_replays", self.idempotency_replays),
            ("idempotency_replay_errors", self.idempotency_replay_errors),
            ("tests_run", self.tests_run),
            ("tests_failed", self.tests_failed),
            ("rate_limited", self.rate_limited),
            ("agents_failed", self.agents_failed),
            ("cycle_errors", self.cycle_errors),
            ("lines_committed", self.lines_committed),
            ("helpers_created", self.helpers_created),
            ("readback_checked", self.readback_checked),
            ("transport_errors", self.transport_errors),
        ]
    }

    /// Soak rows shared by both scorecards: `(name, value, source)`.
    fn soak_rows(&self) -> [(&'static str, String, &str); 6] {
        let commit = self.commit_latency();
        let res = &self.resources;
        let rss_source = res.peak_rss_source.as_deref().unwrap_or("");
        let disk_source = res.disk_source.as_deref().unwrap_or("");
        [
            ("commit_p50_ms", fmt_opt(commit.map(|s| s.p50_ms), 1), ""),
            ("commit_p95_ms", fmt_opt(commit.map(|s| s.p95_ms), 1), ""),
            ("commit_p99_ms", fmt_opt(commit.map(|s| s.p99_ms), 1), ""),
            (
                "peak_rss_mib",
                fmt_opt(res.peak_rss_bytes.map(|b| bytes_to_unit(b, MIB)), 1),
                rss_source,
            ),
            (
                "disk_kib_written",
                fmt_opt(res.disk_bytes_written.map(|b| bytes_to_unit(b, 1024)), 1),
                disk_source,
            ),
            (
                "disk_kib_per_commit",
                fmt_opt(self.disk_bytes_per_commit().map(|b| b / 1024.0), 2),
                disk_source,
            ),
        ]
    }

    /// The human scorecard.
    pub fn render_scorecard(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "sace-hammer run {} | mode {} | lang {} | {} agents | branch {} | {:.1}s",
            self.run_id,
            self.mode.as_str(),
            self.lang.as_str(),
            self.agents,
            self.branch,
            self.elapsed.as_secs_f64()
        );
        let _ = writeln!(out, "VERDICT: {}", self.verdict());
        if let Some(error) = &self.setup_error {
            let _ = writeln!(out, "setup error: {error}");
        }
        if let Some(error) = &self.readback_error {
            let _ = writeln!(out, "{error}");
        }
        let _ = writeln!(out, "\ninvariants (all must be 0)");
        for (name, value) in self.invariant_rows() {
            let _ = writeln!(out, "  {name:<28}{value:>12}");
        }
        let _ = writeln!(out, "\nrestart tracking");
        let restart = [
            ("sessions_initialized", self.sessions_initialized),
            ("sessions_survived_restart", self.sessions_survived_restart),
            ("sessions_lost_on_restart", self.sessions_lost_on_restart),
        ];
        for (name, value) in restart {
            let _ = writeln!(out, "  {name:<28}{value:>12}");
        }
        let _ = writeln!(out, "\nthroughput");
        for (name, value) in self.throughput_rows() {
            let _ = writeln!(out, "  {name:<28}{value:>12}");
        }
        let _ = writeln!(
            out,
            "  {:<28}{:>12.1}",
            "commits_per_minute",
            self.commits_per_minute()
        );
        let _ = writeln!(
            out,
            "  {:<28}{:>12.0}",
            "estimated_lines_per_hour",
            self.estimated_lines_per_hour()
        );
        let _ = writeln!(
            out,
            "\nlatency (ms)   {:>10} {:>10} {:>10} {:>10} {:>10}",
            "count", "p50", "p95", "p99", "max"
        );
        for (name, s) in &self.lanes {
            let _ = writeln!(
                out,
                "  {name:<12} {:>10} {:>10.1} {:>10.1} {:>10.1} {:>10.1}",
                s.count, s.p50_ms, s.p95_ms, s.p99_ms, s.max_ms
            );
        }
        let _ = writeln!(out, "\nsoak");
        for (name, value, source) in self.soak_rows() {
            let row = format!("  {name:<28}{value:>12}  {source}");
            let _ = writeln!(out, "{}", row.trim_end());
        }
        if !self.thresholds.is_empty() {
            let _ = writeln!(out, "\nregression thresholds");
            for t in &self.thresholds {
                let _ = writeln!(
                    out,
                    "  {:<28}{:>12} <= {:<10} {}",
                    t.flag,
                    fmt_opt(t.observed, 2),
                    t.limit,
                    t.result()
                );
            }
        }
        let statuses: Vec<String> = self
            .http_status
            .iter()
            .map(|(status, n)| format!("{status}={n}"))
            .collect();
        let _ = writeln!(out, "\nhttp status: {}", statuses.join(" "));
        for violation in &self.violations {
            let _ = writeln!(out, "VIOLATION: {violation}");
        }
        for error in &self.error_samples {
            let _ = writeln!(out, "error: {error}");
        }
        out
    }

    /// The `--markdown` scorecard (paste-ready for a PR or issue comment).
    pub fn render_markdown(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "# sace-hammer scorecard: {}\n", self.verdict());
        let _ = writeln!(
            out,
            "| run | mode | lang | agents | branch | elapsed |\n|---|---|---|---:|---|---:|\n\
             | `{}` | {} | {} | {} | `{}` | {:.1} s |\n",
            self.run_id,
            self.mode.as_str(),
            self.lang.as_str(),
            self.agents,
            self.branch,
            self.elapsed.as_secs_f64()
        );
        for error in self.setup_error.iter().chain(&self.readback_error) {
            let _ = writeln!(out, "**Error:** {error}\n");
        }
        let _ = writeln!(
            out,
            "## Invariants (all must be 0)\n\n| invariant | count |\n|---|---:|"
        );
        for (name, value) in self.invariant_rows() {
            let _ = writeln!(out, "| {name} | {value} |");
        }
        let _ = writeln!(
            out,
            "\n## Soak\n\n| metric | value | source |\n|---|---:|---|"
        );
        for (name, value, source) in self.soak_rows() {
            let _ = writeln!(out, "| {name} | {value} | {source} |");
        }
        let _ = writeln!(out, "| readback_checked | {} | |", self.readback_checked);
        if !self.thresholds.is_empty() {
            let _ = writeln!(
                out,
                "\n## Regression thresholds\n\n| flag | limit | observed | result |\n|---|---:|---:|---|"
            );
            for t in &self.thresholds {
                let _ = writeln!(
                    out,
                    "| `{}` | {} | {} | {} |",
                    t.flag,
                    t.limit,
                    fmt_opt(t.observed, 2),
                    t.result()
                );
            }
        }
        let _ = writeln!(
            out,
            "\n## Latency (ms)\n\n| lane | count | p50 | p95 | p99 | max |\n|---|---:|---:|---:|---:|---:|"
        );
        for (name, s) in &self.lanes {
            let _ = writeln!(
                out,
                "| {name} | {} | {:.1} | {:.1} | {:.1} | {:.1} |",
                s.count, s.p50_ms, s.p95_ms, s.p99_ms, s.max_ms
            );
        }
        let _ = writeln!(out, "\n## Throughput\n\n| counter | value |\n|---|---:|");
        for (name, value) in self.throughput_rows() {
            let _ = writeln!(out, "| {name} | {value} |");
        }
        let _ = writeln!(
            out,
            "| commits_per_minute | {:.1} |\n| estimated_lines_per_hour | {:.0} |",
            self.commits_per_minute(),
            self.estimated_lines_per_hour()
        );
        let statuses: Vec<String> = self
            .http_status
            .iter()
            .map(|(status, n)| format!("`{status}`={n}"))
            .collect();
        let _ = writeln!(out, "\nHTTP status: {}", statuses.join(" "));
        for (title, list) in [
            ("Violations", &self.violations),
            ("Error samples", &self.error_samples),
        ] {
            if !list.is_empty() {
                let _ = writeln!(out, "\n## {title}\n");
                for item in list {
                    let _ = writeln!(out, "- {}", item.replace('\n', " "));
                }
            }
        }
        out
    }
}

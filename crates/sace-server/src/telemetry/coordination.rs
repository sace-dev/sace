use super::{
    CoordinationScorecard, MetricEvent, is_commit, na_count, na_decimal, na_ms, na_percent,
    percentile, ratio,
};
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Default, Serialize)]
pub(crate) struct MvccPaths {
    pub fast_forward: usize,
    pub orthogonal: usize,
    pub revalidated: usize,
    pub write_conflict: usize,
}

struct ObservedSession<'a> {
    first_seen: u64,
    last_seen: u64,
    initialized: Option<u64>,
    first_commit: Option<u64>,
    commits: usize,
    branches: BTreeMap<&'a str, (u64, u64)>,
}

impl<'a> ObservedSession<'a> {
    fn new(event: &MetricEvent) -> Self {
        Self {
            first_seen: event.ts_ms,
            last_seen: event.ts_ms,
            initialized: None,
            first_commit: None,
            commits: 0,
            branches: BTreeMap::new(),
        }
    }

    fn record(&mut self, event: &'a MetricEvent) {
        let finished = event.ts_ms.saturating_add(event.duration_ms);
        self.first_seen = self.first_seen.min(event.ts_ms);
        self.last_seen = self.last_seen.max(finished);
        if event.tool == "initialize" && event.ok {
            self.initialized = Some(
                self.initialized
                    .map_or(event.ts_ms, |ts| ts.min(event.ts_ms)),
            );
        }
        if committed(event) {
            self.first_commit = Some(self.first_commit.map_or(finished, |ts| ts.min(finished)));
            self.commits += 1;
        }
        if let Some(branch) = event.branch.as_deref() {
            let span = self
                .branches
                .entry(branch)
                .or_insert((event.ts_ms, finished));
            span.0 = span.0.min(event.ts_ms);
            span.1 = span.1.max(finished);
        }
    }

    fn time_to_first_commit(&self) -> Option<u64> {
        Some(
            self.first_commit?
                .saturating_sub(self.initialized.unwrap_or(self.first_seen)),
        )
    }
}

#[derive(Default)]
struct CoordinationSamples<'a> {
    score: CoordinationScorecard,
    sessions: BTreeMap<(&'a str, &'a str), ObservedSession<'a>>,
    writes: Vec<u64>,
    sgp_steps: usize,
    sgp_valid: usize,
    sgp_validation_outcomes: usize,
    clean_retries: usize,
    seam_signals: usize,
    seam_signal_samples: usize,
}

impl<'a> CoordinationSamples<'a> {
    fn record(&mut self, event: &'a MetricEvent) {
        if !event.session_id.is_empty() {
            self.sessions
                .entry((&event.repo, event.session_key()))
                .or_insert_with(|| ObservedSession::new(event))
                .record(event);
        }
        let retries = event.auto_rebase_retries.unwrap_or(0);
        self.clean_retries = self.clean_retries.saturating_add(retries);
        if committed(event) {
            if let Some(count) = event.written_symbols.or(event.staged_symbols) {
                self.writes.push(u64::try_from(count).unwrap_or(u64::MAX));
            }
            self.score.auto_rebase_saves = self.score.auto_rebase_saves.saturating_add(retries);
        }
        self.score.clean_rebases += usize::from(event.rebase_outcome.as_deref() == Some("clean"));
        self.score.conflict_aborts += usize::from(coordination_conflict(event));
        let paths = &mut self.score.mvcc_paths;
        match event.two_phase_path.as_deref() {
            Some("fast_forward") => paths.fast_forward += 1,
            Some("orthogonal") => paths.orthogonal += 1,
            Some("revalidated") => paths.revalidated += 1,
            _ if write_conflict(event) => paths.write_conflict += 1,
            _ => {}
        }
        self.score.sibling_additions_shown = self
            .score
            .sibling_additions_shown
            .saturating_add(event.sibling_additions_shown.unwrap_or(0));
        self.score.sibling_additions_reused = self
            .score
            .sibling_additions_reused
            .saturating_add(event.sibling_additions_reused.unwrap_or(0));
        self.score.in_flight_overlap_warnings = self
            .score
            .in_flight_overlap_warnings
            .saturating_add(event.in_flight_overlap_warnings.unwrap_or(0));
        if event.tool == "sgp" {
            self.score.sgp_calls += 1;
            self.sgp_steps = self.sgp_steps.saturating_add(event.sgp_steps.unwrap_or(0));
            if let Some(valid) = sgp_validity(event) {
                self.sgp_validation_outcomes += 1;
                self.sgp_valid += usize::from(valid);
            }
        }
        if let Some(needs_consolidation) = event.needs_consolidation {
            self.score.seam_waves_checked += 1;
            self.score.seam_waves_needing_consolidation += usize::from(needs_consolidation);
            if let Some(signals) = event.seam_signals_count {
                self.seam_signals = self.seam_signals.saturating_add(signals);
                self.seam_signal_samples += 1;
            }
        }
    }

    fn finish(mut self) -> CoordinationScorecard {
        let score = &mut self.score;
        score.unique_sessions = self.sessions.len();
        score.peak_concurrent_sessions = peak_concurrent_sessions(&self.sessions);
        let mut ttfc: Vec<_> = self
            .sessions
            .values()
            .filter_map(ObservedSession::time_to_first_commit)
            .collect();
        ttfc.sort_unstable();
        score.sessions_with_commits = ttfc.len();
        score.ttfc_p50_ms = percentile(&ttfc, 50);
        score.ttfc_p95_ms = percentile(&ttfc, 95);
        let commits = self.sessions.values().map(|session| session.commits).sum();
        score.commits_per_session = ratio(commits, score.unique_sessions);

        self.writes.sort_unstable();
        score.written_symbols_p50 = percentile(&self.writes, 50);
        score.written_symbols_p95 = percentile(&self.writes, 95);
        let clean = score.clean_rebases.saturating_add(self.clean_retries);
        score.clean_rebase_rate = ratio(clean, clean.saturating_add(score.conflict_aborts));
        score.sibling_reuse_rate = ratio(
            score.sibling_additions_reused,
            score.sibling_additions_shown,
        );
        score.sgp_avg_steps = ratio(self.sgp_steps, score.sgp_calls);
        score.sgp_first_try_valid_rate = ratio(self.sgp_valid, self.sgp_validation_outcomes);
        score.seam_smell_rate = ratio(
            score.seam_waves_needing_consolidation,
            score.seam_waves_checked,
        );
        score.seam_avg_signals = ratio(self.seam_signals, self.seam_signal_samples);
        self.score
    }
}

pub(super) fn build_coordination(events: &[&MetricEvent]) -> CoordinationScorecard {
    let mut samples = CoordinationSamples::default();
    for event in events {
        samples.record(event);
    }
    samples.finish()
}

pub(super) fn committed(event: &MetricEvent) -> bool {
    event
        .committed
        .unwrap_or_else(|| event.ok && is_commit(&event.tool))
}

fn write_conflict(event: &MetricEvent) -> bool {
    matches!(
        event.error_code.as_deref(),
        Some("WriteConflict" | "write_conflict" | "conflict")
    )
}

pub(super) fn coordination_conflict(event: &MetricEvent) -> bool {
    event.rebase_outcome.as_deref() == Some("conflict")
        || (is_commit(&event.tool) || event.tool == "sgp")
            && (write_conflict(event)
                || matches!(
                    event.error_code.as_deref(),
                    Some("StaleRead" | "stale_read_conflict")
                ))
}

fn sgp_validity(event: &MetricEvent) -> Option<bool> {
    match event.error_code.as_deref() {
        Some(
            "invalid_arguments" | "invalid_op" | "invalid_ref" | "bad_step_reference"
            | "unknown_handle" | "incomplete_target" | "target_not_found" | "ambiguous_target"
            | "RPC-32602",
        ) => Some(false),
        Some("test_failed" | "conflict" | "needs_rebase") => Some(true),
        _ => (event.ok || event.sgp_steps.is_some_and(|steps| steps > 0)).then_some(true),
    }
}

// A session is observable from its first event through the completion of its last event.
// Compute the peak on any one repository and branch. Branchless calls extend a session's
// span when exactly one branch is known (or when all calls use the default branch).
fn peak_concurrent_sessions(sessions: &BTreeMap<(&str, &str), ObservedSession<'_>>) -> usize {
    let mut branches = BTreeMap::<(&str, &str), BTreeMap<u64, (usize, usize)>>::new();
    for (&(repo, _), session) in sessions {
        if session.branches.len() <= 1 {
            let branch = session.branches.keys().next().copied().unwrap_or("main");
            let times = branches.entry((repo, branch)).or_default();
            times.entry(session.first_seen).or_default().0 += 1;
            times.entry(session.last_seen).or_default().1 += 1;
        } else {
            for (&branch, &(start, end)) in &session.branches {
                let times = branches.entry((repo, branch)).or_default();
                times.entry(start).or_default().0 += 1;
                times.entry(end).or_default().1 += 1;
            }
        }
    }
    let mut peak = 0;
    for timeline in branches.values() {
        let mut active = 0;
        for &(starts, ends) in timeline.values() {
            active += starts;
            peak = peak.max(active);
            active -= ends;
        }
    }
    peak
}

pub(super) fn format_coordination(out: &mut String, score: &CoordinationScorecard) {
    use std::fmt::Write as _;

    let _ = writeln!(
        out,
        "\nCoordination scorecard\n\
         Sessions     {} observed · {} peak on one branch · {} with commits\n\
         First commit p50 {} · p95 {}\n\
         Rebases      {} clean · {} conflict aborts · {} clean incl. automatic retries\n\
         MVCC paths   {} fast-forward · {} orthogonal · {} revalidated · {} write conflicts\n\
         Sibling reuse {}/{} additions ({}) · {} in-flight overlap warnings\n\
         Commit size  p50 {} symbols · p95 {} symbols · {} commits per session\n\
         SGP          {} calls · {} steps/call · {} valid on first try · {} auto-rebase saves\n\
         Seam checks  {}/{} need consolidation ({}) · {} signals per wave",
        score.unique_sessions,
        score.peak_concurrent_sessions,
        score.sessions_with_commits,
        na_ms(score.ttfc_p50_ms),
        na_ms(score.ttfc_p95_ms),
        score.clean_rebases,
        score.conflict_aborts,
        na_percent(score.clean_rebase_rate),
        score.mvcc_paths.fast_forward,
        score.mvcc_paths.orthogonal,
        score.mvcc_paths.revalidated,
        score.mvcc_paths.write_conflict,
        score.sibling_additions_reused,
        score.sibling_additions_shown,
        na_percent(score.sibling_reuse_rate),
        score.in_flight_overlap_warnings,
        na_count(score.written_symbols_p50),
        na_count(score.written_symbols_p95),
        na_decimal(score.commits_per_session, 1),
        score.sgp_calls,
        na_decimal(score.sgp_avg_steps, 1),
        na_percent(score.sgp_first_try_valid_rate),
        score.auto_rebase_saves,
        score.seam_waves_needing_consolidation,
        score.seam_waves_checked,
        na_percent(score.seam_smell_rate),
        na_decimal(score.seam_avg_signals, 1),
    );
}

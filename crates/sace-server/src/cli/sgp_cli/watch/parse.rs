use super::{
    ANSI_RESET, AgentPhase, AgentRow, EtaEstimate, PhaseCounts, StallAlert, SwarmProgressView,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

pub(super) fn parse_swarm_progress(swarm: &Value) -> SwarmProgressView {
    // @sace-calls parse_swarm_alerts @sace-calls parse_agent_row @sace-calls sort_rank
    // @sace-calls phase_label @sace-calls parse_phase_counts @sace-calls parse_completion_percent
    // @sace-calls parse_watch_eta @sace-calls watch_u64
    let mut alerts = parse_swarm_alerts(swarm);
    let mut alerted: BTreeMap<String, String> = BTreeMap::new();
    for a in &alerts {
        alerted
            .entry(a.agent_id.clone())
            .or_insert_with(|| a.kind.clone());
    }
    let mut agents = Vec::new();
    for raw in swarm["agents"].as_array().into_iter().flatten() {
        let mut row = parse_agent_row(raw);
        if let Some(kind) = alerted.get(&row.agent_id) {
            row.stalled = true;
            if row.stall_kind.is_none() {
                row.stall_kind = Some(kind.clone());
            }
        }
        if row.stalled && !alerted.contains_key(&row.agent_id) {
            let kind = row.stall_kind.clone().unwrap_or_else(|| "STALL".to_owned());
            let reason = row
                .stall_reason
                .clone()
                .unwrap_or_else(|| format!("stalled in {} phase", row.phase.phase_label()));
            alerted.insert(row.agent_id.clone(), kind.clone());
            alerts.push(StallAlert {
                agent_id: row.agent_id.clone(),
                kind,
                reason,
                elapsed_secs: row.elapsed_secs,
            });
        }
        agents.push(row);
    }
    agents.sort_by(|a, b| {
        b.stalled
            .cmp(&a.stalled)
            .then_with(|| a.phase.sort_rank().cmp(&b.phase.sort_rank()))
            .then_with(|| a.agent_id.cmp(&b.agent_id))
    });
    let phase_counts = parse_phase_counts(swarm, &agents);
    let (slices_done, slices_total) = match (
        watch_u64(swarm, &["slices_done", "completed_slices", "landed_slices"]),
        watch_u64(swarm, &["slices_total", "total_slices"]),
    ) {
        (None, None) => {
            let (mut d, mut t, mut any) = (0_u64, 0_u64, false);
            for a in &agents {
                if let Some(at) = a.slices_total {
                    any = true;
                    t = t.saturating_add(at);
                    d = d.saturating_add(a.slices_done.unwrap_or(0));
                }
            }
            if any {
                (Some(d), Some(t))
            } else {
                (None, None)
            }
        }
        pair => pair,
    };
    let percent =
        parse_completion_percent(swarm, slices_done, slices_total, &phase_counts, &agents);
    SwarmProgressView {
        percent,
        slices_done,
        slices_total,
        phase_counts,
        eta: parse_watch_eta(swarm),
        agents,
        alerts,
    }
}

fn parse_agent_row(raw: &Value) -> AgentRow {
    // @sace-calls watch_str @sace-calls watch_u64 @sace-calls watch_duration_secs
    // @sace-calls from_raw @sace-calls normalize_alert_kind
    let agent_id = watch_str(raw, &["agent_id", "id", "agent", "name", "label"])
        .unwrap_or("unknown")
        .to_owned();
    let phase = AgentPhase::from_raw(watch_str(raw, &["phase", "state", "status"]));
    let diagnostics = watch_u64(
        raw,
        &["diagnostic_count", "diagnostics_count", "error_count"],
    )
    .or_else(|| {
        raw.get("diagnostics").and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_array().and_then(|a| u64::try_from(a.len()).ok()))
        })
    });
    let elapsed_secs = watch_duration_secs(
        raw,
        &[
            "phase_duration_secs",
            "phase_elapsed_secs",
            "in_phase_secs",
            "elapsed_secs",
            "idle_secs",
        ],
        &[
            "phase_duration_ms",
            "phase_elapsed_ms",
            "in_phase_ms",
            "elapsed_ms",
            "idle_ms",
        ],
    );
    let stall_reason = watch_str(
        raw,
        &["stall_reason", "loop_reason", "alert_reason", "alert"],
    )
    .map(str::to_owned);
    let has_loop = watch_u64(
        raw,
        &[
            "loop_count",
            "repeated_diagnostic_count",
            "consecutive_hits",
        ],
    )
    .is_some_and(|n| n >= 3)
        || raw["repeated_diagnostic"].is_string()
        || raw["looping"].as_bool().unwrap_or(false);
    let stalled = raw["stalled"].as_bool().unwrap_or(false)
        || raw["is_stalled"].as_bool().unwrap_or(false)
        || stall_reason.is_some()
        || has_loop;
    let stall_kind = watch_str(raw, &["stall_kind", "alert_kind"])
        .map(normalize_alert_kind)
        .or_else(|| {
            if has_loop {
                Some("LOOP".to_owned())
            } else if stalled {
                Some("STALL".to_owned())
            } else {
                None
            }
        });
    AgentRow {
        agent_id,
        phase,
        repo_id: watch_str(raw, &["repo_id", "repo"]).map(str::to_owned),
        tx_id: watch_u64(raw, &["tx_id", "active_tx"]),
        slices_done: watch_u64(raw, &["slices_done", "completed_slices", "landed_slices"]),
        slices_total: watch_u64(raw, &["slices_total", "total_slices"]),
        commits_landed: watch_u64(raw, &["commits_landed", "landed_commits", "commits"]),
        diagnostics,
        elapsed_secs,
        stalled,
        stall_kind,
        stall_reason: stall_reason.or_else(|| {
            raw["repeated_diagnostic"]
                .as_str()
                .map(|d| format!("repeated diagnostic: {d}"))
        }),
    }
}

fn parse_swarm_alerts(swarm: &Value) -> Vec<StallAlert> {
    // @sace-calls watch_str @sace-calls watch_u64 @sace-calls watch_duration_secs @sace-calls normalize_alert_kind
    let mut alerts = Vec::new();
    let mut seen = BTreeSet::new();
    for key in ["alerts", "stalls", "stall_alerts"] {
        for entry in swarm[key].as_array().into_iter().flatten() {
            if let Some(text) = entry.as_str() {
                if seen.insert(("swarm".to_owned(), text.to_owned())) {
                    alerts.push(StallAlert {
                        agent_id: "swarm".to_owned(),
                        kind: "ALERT".to_owned(),
                        reason: text.to_owned(),
                        elapsed_secs: None,
                    });
                }
                continue;
            }
            let agent_id = watch_str(entry, &["agent_id", "agent", "id"])
                .unwrap_or("swarm")
                .to_owned();
            let kind = watch_str(entry, &["kind", "alert_kind", "type"])
                .map_or_else(|| "STALL".to_owned(), normalize_alert_kind);
            let base = watch_str(entry, &["reason", "message", "detail", "diagnostic"])
                .unwrap_or("agent stalled");
            let suffix = watch_u64(entry, &["repeat_count", "consecutive_hits", "count"])
                .filter(|&n| n > 1 && !base.contains('x'))
                .map_or_else(String::new, |n| format!(" ({n}x)"));
            let reason = format!("{base}{suffix}");
            if seen.insert((agent_id.clone(), reason.clone())) {
                alerts.push(StallAlert {
                    agent_id,
                    kind,
                    reason,
                    elapsed_secs: watch_duration_secs(
                        entry,
                        &["elapsed_secs", "duration_secs", "stalled_secs"],
                        &["elapsed_ms", "duration_ms", "stalled_ms"],
                    ),
                });
            }
        }
    }
    alerts
}

fn normalize_alert_kind(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.contains("loop") {
        "LOOP".to_owned()
    } else if lower.contains("stall") || lower.is_empty() {
        "STALL".to_owned()
    } else {
        raw.trim().to_ascii_uppercase()
    }
}

fn parse_phase_counts(swarm: &Value, agents: &[AgentRow]) -> PhaseCounts {
    // @sace-calls watch_u64
    if let Some(obj) = swarm
        .get("phase_counts")
        .or_else(|| swarm.get("phases"))
        .filter(|v| v.is_object())
    {
        return PhaseCounts {
            exploring: watch_u64(obj, &["exploring", "Exploring"]).unwrap_or(0),
            editing: watch_u64(obj, &["editing", "Editing"]).unwrap_or(0),
            verifying: watch_u64(obj, &["verifying", "Verifying"]).unwrap_or(0),
            landed: watch_u64(obj, &["landed", "Landed"]).unwrap_or(0),
        };
    }
    let mut counts = PhaseCounts::default();
    for agent in agents {
        match agent.phase {
            AgentPhase::Exploring => counts.exploring = counts.exploring.saturating_add(1),
            AgentPhase::Editing => counts.editing = counts.editing.saturating_add(1),
            AgentPhase::Verifying => counts.verifying = counts.verifying.saturating_add(1),
            AgentPhase::Landed => counts.landed = counts.landed.saturating_add(1),
            AgentPhase::Other(_) => {}
        }
    }
    counts
}

fn parse_completion_percent(
    swarm: &Value,
    slices_done: Option<u64>,
    slices_total: Option<u64>,
    phase_counts: &PhaseCounts,
    agents: &[AgentRow],
) -> u8 {
    for key in [
        "completion_pct",
        "progress_pct",
        "percent_complete",
        "progress_percent",
    ] {
        if let Some(val) = swarm.get(key) {
            if let Some(n) = val.as_u64() {
                return u8::try_from(n.min(100)).unwrap_or(100);
            }
            if let Some(f) = val.as_f64().filter(|f| f.is_finite()) {
                let rounded = f.clamp(0.0, 100.0).round();
                if let Some(p) = (0_u8..=100).find(|&c| (f64::from(c) - rounded).abs() < 0.5) {
                    return p;
                }
            }
        }
    }
    let ratio = |done: u64, total: u64| {
        u8::try_from((done.min(total).saturating_mul(100) / total).min(100)).unwrap_or(100)
    };
    if let (Some(done), Some(total)) = (slices_done, slices_total)
        && total > 0
    {
        return ratio(done, total);
    }
    let total_agents = u64::try_from(agents.len()).unwrap_or(0);
    if total_agents > 0 {
        ratio(phase_counts.landed, total_agents)
    } else {
        0
    }
}

pub(super) fn parse_watch_eta(swarm: &Value) -> Option<EtaEstimate> {
    // @sace-calls watch_str @sace-calls watch_duration_secs
    if let Some(eta) = swarm.get("eta").filter(|v| v.is_object()) {
        if let Some(label) = watch_str(eta, &["display", "formatted", "summary"]) {
            return Some(EtaEstimate::Label(label.to_owned()));
        }
        let low = watch_duration_secs(
            eta,
            &["low_secs", "min_secs", "p25_secs", "lower_secs"],
            &["low_ms", "min_ms", "p25_ms", "lower_ms"],
        );
        let high = watch_duration_secs(
            eta,
            &["high_secs", "max_secs", "p75_secs", "upper_secs"],
            &["high_ms", "max_ms", "p75_ms", "upper_ms"],
        );
        if let (Some(l), Some(h)) = (low, high) {
            return Some(EtaEstimate::Range {
                low_secs: l.min(h),
                high_secs: l.max(h),
            });
        }
        if let Some(pt) = watch_duration_secs(
            eta,
            &["median_secs", "secs", "seconds", "eta_secs"],
            &["median_ms", "ms", "eta_ms"],
        ) {
            return Some(EtaEstimate::Point(pt));
        }
    }
    if let Some(label) = watch_str(swarm, &["eta_display", "eta_summary", "eta"]) {
        return Some(EtaEstimate::Label(label.to_owned()));
    }
    let low = watch_duration_secs(
        swarm,
        &["eta_low_secs", "eta_min_secs"],
        &["eta_low_ms", "eta_min_ms"],
    );
    let high = watch_duration_secs(
        swarm,
        &["eta_high_secs", "eta_max_secs"],
        &["eta_high_ms", "eta_max_ms"],
    );
    if let (Some(l), Some(h)) = (low, high) {
        return Some(EtaEstimate::Range {
            low_secs: l.min(h),
            high_secs: l.max(h),
        });
    }
    watch_duration_secs(swarm, &["eta_secs"], &["eta_ms"]).map(EtaEstimate::Point)
}

pub(super) fn format_watch_eta(view: &SwarmProgressView) -> Option<String> {
    // @sace-calls format_watch_duration
    if view.percent >= 100 && (!view.agents.is_empty() || view.slices_total.is_some_and(|t| t > 0))
    {
        return Some("ETA done".to_owned());
    }
    match &view.eta {
        Some(EtaEstimate::Range {
            low_secs,
            high_secs,
        }) if low_secs == high_secs => Some(format!("ETA {}", format_watch_duration(*low_secs))),
        Some(EtaEstimate::Range {
            low_secs,
            high_secs,
        }) => Some(format!(
            "ETA {}–{}",
            format_watch_duration(*low_secs),
            format_watch_duration(*high_secs)
        )),
        Some(EtaEstimate::Point(s)) => Some(format!("ETA {}", format_watch_duration(*s))),
        Some(EtaEstimate::Label(label)) => Some(format!("ETA {label}")),
        None if !view.agents.is_empty() => Some("ETA estimating".to_owned()),
        None => None,
    }
}

pub(super) fn format_watch_duration(total_secs: u64) -> String {
    if total_secs == 0 {
        return "<1s".to_owned();
    }
    if total_secs < 60 {
        return format!("{total_secs}s");
    }
    let (h, m, s) = (total_secs / 3600, (total_secs % 3600) / 60, total_secs % 60);
    if h > 0 {
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h{m}m")
        }
    } else if s == 0 {
        format!("{m}m")
    } else {
        format!("{m}m{s}s")
    }
}

pub(super) fn format_watch_interval(interval: Duration) -> String {
    if interval.as_millis().is_multiple_of(1000) {
        format!("{}s", interval.as_secs())
    } else {
        format!("{:.1}s", interval.as_secs_f64())
    }
}

pub(super) fn watch_str<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| value.get(*k).and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(super) fn watch_u64(value: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|k| value.get(*k).and_then(Value::as_u64))
}

pub(super) fn watch_duration_secs(
    value: &Value,
    sec_keys: &[&str],
    ms_keys: &[&str],
) -> Option<u64> {
    // @sace-calls watch_u64
    watch_u64(value, sec_keys).or_else(|| watch_u64(value, ms_keys).map(|ms| ms / 1000))
}

pub(super) fn watch_paint(color: bool, code: &str, text: &str) -> String {
    if color {
        format!("{code}{text}{ANSI_RESET}")
    } else {
        text.to_owned()
    }
}

use super::{
    MetricEvent, StatsFilter, append_event, format_report, parse_duration_ms, percentile,
    read_events, rotated_path, summarize,
};
use serde_json::json;
use std::fs;
use std::io;
use std::path::PathBuf;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn event(tool: &str, duration_ms: u64) -> MetricEvent {
    MetricEvent {
        ts_ms: 100,
        repo: "alpha".into(),
        session_id: "session-a".into(),
        agent_id: "agent-a".into(),
        client_name: None,
        tool: tool.into(),
        ok: true,
        duration_ms,
        request_bytes: 10,
        response_bytes: 20,
        truncated: false,
        error_code: None,
        branch: None,
        staged_symbols: None,
        test_command: None,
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

#[test]
fn appends_private_lines_and_retains_one_rotation() -> io::Result<()> {
    let dir = std::env::temp_dir().join(format!("sace-telemetry-{}", std::process::id()));
    fs::create_dir(&dir)?;
    let tmp = TempDir(dir);
    let path = tmp.0.join("logs/agent-metrics.jsonl");
    assert!(read_events(&path)?.is_empty());
    let first = event("head", 1);
    let second = event("head", 2);
    append_event(&path, &first, u64::MAX)?;
    append_event(&path, &second, u64::MAX)?;
    assert_eq!(fs::read_to_string(&path)?.lines().count(), 2);
    let limit = fs::metadata(&path)?.len();
    append_event(&path, &event("head", 3), limit)?;
    assert_eq!(fs::read_to_string(rotated_path(&path))?.lines().count(), 2);
    assert_eq!(fs::read_to_string(&path)?.lines().count(), 1);
    let durations: Vec<_> = read_events(&path)?
        .into_iter()
        .map(|event| event.duration_ms)
        .collect();
    assert_eq!(durations, [1, 2, 3]);
    append_event(&path, &event("head", 4), 1)?;
    assert_eq!(read_events(&path)?.len(), 2);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        for file in [&path, &rotated_path(&path)] {
            assert_eq!(fs::metadata(file)?.permissions().mode() & 0o777, 0o600);
        }
    }
    Ok(())
}

#[test]
fn parses_duration_units_and_rejects_invalid_values() {
    assert_eq!(parse_duration_ms("30m"), Some(1_800_000));
    assert_eq!(parse_duration_ms("24h"), Some(86_400_000));
    assert_eq!(parse_duration_ms("7d"), Some(604_800_000));
    for invalid in [
        "",
        "h",
        "-1h",
        "+1h",
        "1.5h",
        "1w",
        "2é",
        "18446744073709551615d",
    ] {
        assert_eq!(parse_duration_ms(invalid), None);
    }
}

#[test]
fn uses_nearest_rank_percentiles() {
    let sorted: Vec<_> = (1..=20).collect();
    assert_eq!(percentile(&[], 95), None);
    assert_eq!(percentile(&[12], 95), Some(12));
    assert_eq!(percentile(&sorted, 50), Some(10));
    assert_eq!(percentile(&sorted, 95), Some(19));
}

#[test]
fn combines_filters_and_reports_per_tool_totals() {
    let mut events = [
        event("head", 1),
        event("head", 3),
        event("head", 4),
        event("head", 8),
        event("commit", 7),
    ];
    events[0].ts_ms = 99;
    events[1].repo = "beta".into();
    events[2].agent_id = "agent-b".into();
    events[3].ok = false;
    events[3].truncated = true;
    events[3].error_code = Some("ToolError".into());
    let report = summarize(
        &events,
        StatsFilter {
            since_ms: Some(100),
            repo: Some("alpha"),
            agent: Some("agent-a"),
        },
    );
    assert_eq!(report.total_calls, 2);
    assert_eq!(report.ok_calls, 1);
    assert_eq!(report.failed_calls, 1);
    assert_eq!(report.total_commits, 1);
    assert!(
        report
            .calls_per_commit
            .is_some_and(|ratio| (ratio - 2.0).abs() < f64::EPSILON)
    );
    assert_eq!(report.total_response_bytes, 40);
    assert_eq!(report.truncated_calls, 1);
    assert_eq!(report.total_duration_ms, 15);
    assert_eq!(report.overall_p50_ms, Some(7));
    assert_eq!(report.overall_p95_ms, Some(8));
    assert_eq!(report.error_codes["ToolError"], 1);
    assert_eq!(report.tools["head"].failures, 1);
    assert!(format_report(&report).contains("ToolError"));
    assert!(report.friction_hints.is_empty());
}

#[test]
fn stats_json_includes_coordination_scorecard() -> serde_json::Result<()> {
    let report = summarize(&[event("commit", 7)], StatsFilter::default());
    let json = serde_json::to_value(&report)?;
    assert_eq!(json["coordination"]["sessions_with_commits"], 1);
    assert!(format_report(&report).contains("Coordination scorecard"));
    Ok(())
}

#[test]
fn summarizes_coordination_with_legacy_session_fallback() {
    let mut init = event("initialize", 1);
    init.ts_ms = 10;
    init.tool_profile = Some("sgp".into());
    let mut sgp = event("sgp", 20);
    sgp.ts_ms = 70;
    sgp.committed = Some(true);
    sgp.written_symbols = Some(3);
    sgp.sgp_steps = Some(4);
    sgp.auto_rebase_retries = Some(2);
    sgp.two_phase_path = Some("orthogonal".into());
    sgp.sibling_additions_shown = Some(4);
    sgp.sibling_additions_reused = Some(1);
    sgp.in_flight_overlap_warnings = Some(1);
    sgp.branch = Some("feature".into());
    let mut legacy_read = event("head", 1);
    legacy_read.ts_ms = 60;
    legacy_read.session_id = "a".repeat(64);
    legacy_read.branch = Some("feature".into());
    let mut legacy_commit = legacy_read.clone();
    legacy_commit.session_id = "a".repeat(crate::session_token::SESSION_TAG_LEN);
    legacy_commit.tool = "commit".into();
    legacy_commit.ts_ms = 200;
    legacy_commit.staged_symbols = Some(21);
    let mut other_branch = legacy_read.clone();
    other_branch.session_id = "session-c".into();
    other_branch.branch = Some("other".into());
    let mut clean = event("rebase_tx", 1);
    clean.rebase_outcome = Some("clean".into());
    let mut noop = clean.clone();
    noop.rebase_outcome = Some("noop".into());
    let mut conflict = event("sgp", 1);
    conflict.ok = false;
    conflict.committed = Some(false);
    conflict.sgp_steps = Some(2);
    conflict.error_code = Some("conflict".into());
    let mut invalid = conflict.clone();
    invalid.sgp_steps = Some(0);
    invalid.error_code = Some("invalid_op".into());
    let mut seam = event("diff_refs", 1);
    seam.needs_consolidation = Some(true);
    seam.seam_signals_count = Some(6);
    let mut clean_seam = seam.clone();
    clean_seam.needs_consolidation = Some(false);
    clean_seam.seam_signals_count = Some(0);
    let report = summarize(
        &[
            sgp,
            legacy_read,
            legacy_commit,
            other_branch,
            init,
            clean,
            noop,
            conflict,
            invalid,
            seam,
            clean_seam,
        ],
        StatsFilter::default(),
    );
    assert_eq!(report.total_commits, 2);
    let score = report.coordination;
    assert_eq!(score.unique_sessions, 3);
    assert_eq!(score.peak_concurrent_sessions, 2);
    assert_eq!(score.sessions_with_commits, 2);
    assert_eq!(
        (score.ttfc_p50_ms, score.ttfc_p95_ms),
        (Some(80), Some(141))
    );
    assert_eq!((score.clean_rebases, score.conflict_aborts), (1, 1));
    assert!(close(score.clean_rebase_rate, 0.75));
    assert_eq!(score.mvcc_paths.orthogonal, 1);
    assert_eq!(score.mvcc_paths.write_conflict, 1);
    assert_eq!(score.sibling_additions_shown, 4);
    assert_eq!(score.sibling_additions_reused, 1);
    assert!(close(score.sibling_reuse_rate, 0.25));
    assert_eq!(score.in_flight_overlap_warnings, 1);
    assert_eq!(
        (score.written_symbols_p50, score.written_symbols_p95),
        (Some(3), Some(21))
    );
    assert!(close(score.commits_per_session, 2.0 / 3.0));
    assert_eq!(score.sgp_calls, 3);
    assert!(close(score.sgp_avg_steps, 2.0));
    assert!(close(score.sgp_first_try_valid_rate, 2.0 / 3.0));
    assert_eq!(score.auto_rebase_saves, 2);
    assert_eq!(score.seam_waves_checked, 2);
    assert_eq!(score.seam_waves_needing_consolidation, 1);
    assert!(close(score.seam_smell_rate, 0.5));
    assert!(close(score.seam_avg_signals, 3.0));
}

fn close(value: Option<f64>, expected: f64) -> bool {
    value.is_some_and(|value| (value - expected).abs() < f64::EPSILON)
}

/// #264 / #253: a ratio or percentile over an empty denominator is undefined: `--json`
/// emits `null` (never a fake `0` / `0.0` a consumer has to scrub) and the human report
/// `n/a`, while every defined value stays a number.
#[test]
fn zero_denominator_ratios_are_null_in_json_and_na_for_humans() -> serde_json::Result<()> {
    let empty = summarize(&[], StatsFilter::default());
    let json = serde_json::to_value(&empty)?;
    for key in [
        "calls_per_commit",
        "avg_response_bytes",
        "overall_p50_ms",
        "overall_p95_ms",
    ] {
        assert_eq!(json[key], serde_json::Value::Null, "{key}");
    }
    let lookups = [
        "ttfc_p50_ms",
        "ttfc_p95_ms",
        "clean_rebase_rate",
        "sibling_reuse_rate",
        "written_symbols_p50",
        "written_symbols_p95",
        "commits_per_session",
        "sgp_avg_steps",
        "sgp_first_try_valid_rate",
        "seam_smell_rate",
        "seam_avg_signals",
    ];
    for key in lookups {
        assert_eq!(json["coordination"][key], serde_json::Value::Null, "{key}");
    }
    assert_eq!(json["total_commits"], json!(0));
    let human = format_report(&empty);
    assert!(
        human.contains("Commits    0 (n/a calls per commit)"),
        "{human}"
    );
    assert!(human.contains("First commit p50 n/a · p95 n/a"), "{human}");
    assert!(human.contains("conflict aborts · n/a clean"), "{human}");
    assert!(!human.contains("0.0%"), "{human}");

    // One session that read but never committed: calls are defined, commit ratios are not.
    let report = summarize(&[event("head", 4)], StatsFilter::default());
    let json = serde_json::to_value(&report)?;
    assert_eq!(json["calls_per_commit"], serde_json::Value::Null);
    assert_eq!(json["overall_p50_ms"], json!(4));
    assert_eq!(json["coordination"]["ttfc_p50_ms"], serde_json::Value::Null);
    assert_eq!(
        json["coordination"]["clean_rebase_rate"],
        serde_json::Value::Null
    );
    assert_eq!(json["coordination"]["commits_per_session"], json!(0.0));
    assert_eq!(json["tools"]["head"]["p50_ms"], json!(4));
    let human = format_report(&report);
    assert!(human.contains("p50 4 ms · p95 4 ms"), "{human}");
    assert!(human.contains("(n/a calls per commit)"), "{human}");
    Ok(())
}

#[test]
fn friction_hints_use_session_profile_and_actual_commit_size() {
    let mut init = event("initialize", 1);
    init.tool_profile = Some("sgp".into());
    let begin = event("begin_tx", 1);
    let mut commit = event("commit", 1);
    commit.staged_symbols = Some(25);
    commit.written_symbols = Some(20);
    let mut oversized = event("sgp", 1);
    oversized.committed = Some(true);
    oversized.written_symbols = Some(21);
    let mut idle = init.clone();
    idle.session_id = "session-idle".into();
    let hints = summarize(
        &[init, begin, commit, oversized, idle],
        StatsFilter::default(),
    )
    .friction_hints;
    assert_eq!(hints.len(), 2);
    assert!(hints[0].contains("more than 20 symbols (1)"));
    assert!(hints[1].contains("zero commits"));
}

#[test]
fn detects_all_friction_patterns_and_respects_thresholds() {
    let mut events = vec![
        event("read_symbol", 1),
        event("head", 1),
        event("read_symbol", 1),
        event("read_symbol", 1),
        event("begin_tx", 1),
        event("commit", 1),
        event("run_tests", 20),
        event("run_tests", 2),
    ];
    events[1].session_id = "session-b".into();
    events[3].truncated = true;
    events[5].ok = false;
    events[5].error_code = Some("StaleRead".into());
    events[6].test_command = Some("cargo".into());
    events[7].test_command = Some("node".into());
    let report = summarize(&events, StatsFilter::default());
    let hints = report.friction_hints;
    assert_eq!(hints.len(), 5);
    assert!(hints[0].contains("read_symbols"));
    assert!(hints[1].contains("78%") && hints[1].contains("cargo"));
    assert!(hints[2].contains("compact=true"));
    assert!(hints[3].contains("apply_edits"));
    assert!(hints[4].contains("disjoint symbol assignments"));

    events[1].session_id = "session-a".into();
    events.extend([event("apply_edits", 1), event("commit", 30)]);
    events.extend((0..4).map(|_| event("commit", 1)));
    assert!(
        summarize(&events, StatsFilter::default())
            .friction_hints
            .is_empty()
    );
}

#[test]
fn extracts_only_metadata_from_requests_and_replies() -> serde_json::Result<()> {
    let params = json!({
        "name": "run_tests",
        "arguments": {
            "command": "/private/toolchain/cargo",
            "args": ["test", "secret-argument"],
            "ref": "feature/test",
        },
    });
    let response = json!({
        "ok": true,
        "result": {"passed": false, "truncated": true, "stdout": "secret-output"},
    });
    let reply = json!({"result": {"content": [{"text": response.to_string()}]}});
    let event = MetricEvent::start(50, "alpha", "signed-secret", "agent-a", &params, 200).finish(
        &reply,
        Some(&response),
        75,
    );
    assert_eq!(event.duration_ms, 25);
    assert_eq!(event.branch.as_deref(), Some("feature/test"));
    assert_eq!(event.test_command.as_deref(), Some("cargo"));
    assert_eq!(event.test_passed, Some(false));
    assert!(event.truncated);
    let serialized = serde_json::to_string(&event)?;
    assert!(!serialized.contains("secret"));
    assert!(!serialized.contains("/private/"));

    let params = json!({"name": "stage_batch", "arguments": {"ops": [{}, {}]}});
    let response = json!({
        "ok": false,
        "result": {"code": "WriteConflict", "error": "secret-body"},
    });
    let event = MetricEvent::start(50, "alpha", "signed-secret", "agent-a", &params, 200).finish(
        &json!({}),
        Some(&response),
        51,
    );
    assert_eq!(event.error_code.as_deref(), Some("WriteConflict"));
    assert_eq!(event.staged_symbols, Some(2));
    // The session is keyed by its non-secret 12-hex tag, never the signed token.
    assert_eq!(
        event.session_id,
        crate::session_token::session_tag("signed-secret")
    );
    assert_eq!(event.session_id.len(), 12);
    assert!(!serde_json::to_string(&event)?.contains("signed-secret"));
    Ok(())
}

#[test]
fn extracts_sgp_commit_and_test_receipts() -> serde_json::Result<()> {
    let params = json!({
        "name": "sgp",
        "arguments": {
            "tx": {"ref": "feature/coordination", "auto_rebase": true},
            "steps": [
                {"op": "edit", "target": "secret-symbol", "body": "secret-body"},
                {"op": "test", "commands": [["/private/bin/cargo", "secret-argument"]]},
                {"op": "commit"},
            ],
        },
    });
    let response = json!({
        "ok": true,
        "warnings": {
            "sibling_additions": [{"symbol_id": "secret-sibling"}],
            "branch_additions": [{"symbol_id": "secret-branch-symbol"}],
            "in_flight_overlap": [{"symbol_id": "secret-overlap"}],
            "sibling_additions_reused": 1,
        },
        "result": {
            "steps": [
                {"op": "edit", "result": {"staged": true}},
                {"op": "test", "result": {"passed": true, "stdout": "secret-output"}},
                {"op": "commit", "result": {
                    "written_symbols": ["secret-symbol", "secret-sibling"],
                    "auto_rebase_retries": 2,
                    "two_phase": {"path": "revalidated"},
                }},
            ],
        },
    });
    let event = MetricEvent::start(100, "alpha", "signed-token", "agent-a", &params, 20).finish(
        &json!({}),
        Some(&response),
        125,
    );
    assert_eq!(event.tool, "sgp");
    assert_eq!(event.branch.as_deref(), Some("feature/coordination"));
    assert_eq!(event.committed, Some(true));
    assert_eq!(event.written_symbols, Some(2));
    assert_eq!(event.sgp_steps, Some(3));
    assert_eq!(event.auto_rebase_retries, Some(2));
    assert_eq!(event.two_phase_path.as_deref(), Some("revalidated"));
    assert_eq!(event.test_command.as_deref(), Some("cargo"));
    assert_eq!(event.test_passed, Some(true));
    assert_eq!(event.sibling_additions_shown, Some(2));
    assert_eq!(event.sibling_additions_reused, Some(1));
    assert_eq!(event.in_flight_overlap_warnings, Some(1));
    let encoded = serde_json::to_string(&event)?;
    assert!(!encoded.contains("secret"));
    assert!(!encoded.contains("/private/"));

    let response = json!({
        "ok": false,
        "result": {
            "steps": [{"op": "edit", "result": {"staged": true}}],
            "error": {"op": "test", "code": "test_failed", "detail": {"passed": false}},
        },
    });
    let event = MetricEvent::start(100, "alpha", "signed-token", "agent-a", &params, 20).finish(
        &json!({}),
        Some(&response),
        125,
    );
    assert_eq!(event.sgp_steps, Some(2));
    assert_eq!(event.committed, Some(false));
    assert_eq!(event.test_passed, Some(false));
    assert_eq!(event.written_symbols, None);
    Ok(())
}

#[test]
fn extracts_compound_tests_rebases_and_seams() {
    let measured = |tool, args, ok, result| {
        MetricEvent::start(
            100,
            "alpha",
            "signed-token",
            "agent-a",
            &json!({"name": tool, "arguments": args}),
            20,
        )
        .finish(&json!({}), Some(&json!({"ok": ok, "result": result})), 125)
    };
    let test = measured(
        "run_tests",
        json!({"commands": [["/private/bin/cargo", "test"], ["node", "test.mjs"]]}),
        true,
        json!({"passed": false}),
    );
    assert_eq!(test.test_command.as_deref(), Some("cargo"));
    assert_eq!(test.test_passed, Some(false));
    for (expected, ok, result) in [
        ("clean", true, json!({"base_changed": true})),
        ("noop", true, json!({"base_changed": false})),
        (
            "conflict",
            true,
            json!({"conflicting_containers": ["private-container"]}),
        ),
        (
            "conflict",
            false,
            json!({"error": "write conflict on private symbol"}),
        ),
    ] {
        assert_eq!(
            measured("rebase_tx", json!({}), ok, result)
                .rebase_outcome
                .as_deref(),
            Some(expected),
        );
    }
    let diff = measured(
        "diff_refs",
        json!({"seam_signals": true}),
        true,
        json!({"seam_signals": [{"symbol_id": "secret"}], "needs_consolidation": true}),
    );
    assert_eq!(diff.seam_signals_count, Some(1));
    assert_eq!(diff.needs_consolidation, Some(true));
    let export = measured(
        "export_pr",
        json!({}),
        true,
        json!({"consolidation": {"seam_signals": [], "signal_count": 12, "needs_consolidation": true}}),
    );
    assert_eq!(export.seam_signals_count, Some(12));
}

#[test]
fn legacy_lines_without_session_or_client_name_still_parse() -> io::Result<()> {
    let dir = std::env::temp_dir().join(format!("sace-telemetry-legacy-{}", std::process::id()));
    fs::create_dir_all(&dir)?;
    let tmp = TempDir(dir);
    let path = tmp.0.join("agent-metrics.jsonl");
    let legacy_no_session = r#"{"ts_ms":1,"repo":"alpha","agent_id":"old","tool":"head","ok":true,"duration_ms":2,"request_bytes":3,"response_bytes":4,"truncated":false,"error_code":null,"branch":null,"staged_symbols":null,"test_command":null,"test_passed":null}"#;
    let legacy_full_hash = format!(
        r#"{{"ts_ms":2,"repo":"alpha","session_id":"{}","agent_id":"old","tool":"head","ok":true,"duration_ms":2,"request_bytes":3,"response_bytes":4,"truncated":false,"error_code":null,"branch":null,"staged_symbols":null,"test_command":null,"test_passed":null}}"#,
        "a".repeat(64)
    );
    fs::write(&path, format!("{legacy_no_session}\n{legacy_full_hash}\n"))?;
    let mut current = event("head", 5);
    current.client_name = Some("claude-code".into());
    append_event(&path, &current, u64::MAX)?;
    let events = read_events(&path)?;
    assert_eq!(events.len(), 3, "every legacy line still parses");
    assert_eq!(events[0].session_id, "");
    assert_eq!(events[0].client_name, None);
    assert_eq!(events[1].session_id.len(), 64);
    assert_eq!(events[2].client_name.as_deref(), Some("claude-code"));
    // An absent client name is omitted, keeping lines byte-compatible with older readers.
    let bare = serde_json::to_string(&event("head", 1))?;
    for field in [
        "client_name",
        "tool_profile",
        "committed",
        "written_symbols",
        "sgp_steps",
        "auto_rebase_retries",
        "rebase_outcome",
        "two_phase_path",
        "sibling_additions_shown",
        "sibling_additions_reused",
        "in_flight_overlap_warnings",
        "seam_signals_count",
        "needs_consolidation",
    ] {
        assert!(!bare.contains(field), "{field} should be omitted");
    }
    assert_eq!(events[0].committed, None);
    assert_eq!(events[1].sgp_steps, None);
    Ok(())
}

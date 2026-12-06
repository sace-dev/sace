#[cfg(feature = "experimental-ui")]
use super::FAVICON_SVG;
use super::graph::{collect_branches, collect_recent_commits};
use super::repo::{LIVE_AGENT_WINDOW_MS, merge_active_agents, sync_state};
use super::runtime::{MAX_RECENT_CLIENTS, StatusRuntime};
use super::telemetry_status::summarize_telemetry;
use super::{Role, TARGET_REF, is_loopback_bind, routes};
use crate::AppState;
use crate::telemetry::MetricEvent;
#[cfg(feature = "experimental-ui")]
use crate::ui_v3::{csp_header, rendered_html, script_body};
use axum::Router;
use axum::http::header;
use sace_engine::ObjectStore;
use sace_model::{Commit, Snapshot};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
#[cfg(feature = "experimental-ui")]
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

#[cfg(feature = "experimental-ui")]
fn base64_std(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(TABLE[((triple >> 18) & 0x3f) as usize]));
        out.push(char::from(TABLE[((triple >> 12) & 0x3f) as usize]));
        if chunk.len() > 1 {
            out.push(char::from(TABLE[((triple >> 6) & 0x3f) as usize]));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(TABLE[(triple & 0x3f) as usize]));
        } else {
            out.push('=');
        }
    }
    out
}

fn metric(
    ts_ms: u64,
    repo: &str,
    tool: &str,
    ok: bool,
    duration_ms: u64,
    response_bytes: usize,
    truncated: bool,
) -> MetricEvent {
    MetricEvent {
        ts_ms,
        repo: repo.to_owned(),
        session_id: "sess-1".to_owned(),
        agent_id: "antigravity".to_owned(),
        client_name: None,
        tool: tool.to_owned(),
        ok,
        duration_ms,
        request_bytes: 120,
        response_bytes,
        truncated,
        error_code: (!ok).then(|| "conflict".to_owned()),
        branch: Some("main".to_owned()),
        staged_symbols: None,
        test_command: None,
        test_passed: None,
        ..MetricEvent::default()
    }
}

#[test]
fn live_lease_labels_distinguish_workers_sharing_an_owner() {
    assert_eq!(StatusRuntime::lease_display_agent("shared", &[]), "shared");
    let mut labels = Vec::new();
    for label in ["sol-01", "sol_02.dev", "shared", "../other", ""] {
        let metadata = serde_json::to_vec(&serde_json::json!({
            "kind": "sgp",
            "display_sub_agent": label,
        }))
        .unwrap();
        labels.push(StatusRuntime::lease_display_agent("shared", &metadata));
    }
    assert_eq!(
        merge_active_agents(&labels, &[]),
        ["shared/sol-01", "shared/sol_02.dev", "shared"]
    );
    assert!(!StatusRuntime::valid_sub_agent("shared", &"a".repeat(49)));
}

#[cfg(feature = "experimental-ui")]
#[test]
fn dashboard_csp_matches_inline_script_sha256() {
    let rendered = rendered_html();
    assert_eq!(rendered.matches("<script>").count(), 1);
    let (_, after_start) = rendered
        .split_once("<script>")
        .expect("rendered dashboard must contain <script>");
    let (script, _) = after_start
        .split_once("</script>")
        .expect("rendered dashboard must close </script>");
    assert_eq!(script, script_body());
    let digest = Sha256::digest(script.as_bytes());
    let expected = format!("script-src 'sha256-{}'", base64_std(&digest));
    let csp = csp_header();
    assert!(
        csp.contains(&expected),
        "CSP must contain {expected}, got: {csp}"
    );
    assert!(
        csp.contains("img-src 'self'"),
        "CSP must permit self-hosted /favicon.svg"
    );
}

#[cfg(feature = "experimental-ui")]
#[test]
fn dashboard_template_has_no_raw_hex_colors() {
    let tokens = include_str!("../../../../assets/design-tokens/tokens.css");
    let (before, after) = rendered_html()
        .split_once(tokens)
        .expect("canonical tokens");
    let template = [before, after].concat();
    let bytes = template.as_bytes();
    let mut i = 0;
    let mut found = Vec::new();
    while i < bytes.len() {
        if bytes[i] == b'#' {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
                end += 1;
            }
            let hex_len = end - start;
            let followed_by_word = end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-');
            if matches!(hex_len, 3 | 4 | 6 | 8) && !followed_by_word {
                found.push(&template[i..end]);
            }
            i = end;
        } else {
            i += 1;
        }
    }
    assert!(
        found.is_empty(),
        "Dashboard assets must use canonical --sace-* tokens instead of raw hex literals: {found:?}"
    );
}

#[cfg(feature = "experimental-ui")]
#[test]
fn dashboard_renders_canonical_tokens_favicon_and_hash_login() {
    let rendered = rendered_html();
    assert!(!rendered.contains("/* __SACE_TOKENS_CSS__ */"));
    let (style, _) = rendered
        .split_once("</style>")
        .expect("dashboard must close </style>");
    assert!(style.contains(".branches-drawer"));
    assert!(rendered.contains("--sace-bg-canvas: #171B20"));
    assert!(rendered.contains("--sace-fg-primary: #F4EBD9"));
    assert!(rendered.contains("/favicon.svg"));
    assert!(rendered.contains("URLSearchParams(window.location.hash.slice(1)).get(\"token\")"));
    assert!(rendered.contains("window.history.replaceState"));
    assert!(FAVICON_SVG.trim_start().starts_with("<svg"));
    assert!(FAVICON_SVG.contains("#D86036"));
}

#[test]
fn recent_clients_track_machines_per_agent_and_repo_bounded_and_scoped() {
    let runtime = StatusRuntime::new();
    runtime.record_client(
        "codex",
        "alpha",
        Some("mac-studio".into()),
        Some("localhost".into()),
        10,
    );
    runtime.record_client("codex", "alpha", None, Some("10.77.0.40".into()), 30);
    runtime.record_client("claude", "beta", None, Some("10.77.0.41".into()), 20);
    assert_eq!(
        runtime.client_machine("codex", "alpha").as_deref(),
        Some("mac-studio"),
        "a declared host survives later calls without the header"
    );
    assert_eq!(
        runtime.client_machine("claude", "beta").as_deref(),
        Some("10.77.0.41"),
        "the peer address is the fallback"
    );
    assert_eq!(runtime.client_machine("claude", "alpha"), None);
    let all = runtime.recent_clients(|_| true);
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].agent_id, "codex");
    assert_eq!(all[0].calls, 2);
    assert_eq!(all[0].last_seen_ms, 30);
    assert_eq!(all[0].ip.as_deref(), Some("10.77.0.40"));
    let scoped = runtime.recent_clients(|repo| repo == "beta");
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].repo_id, "beta");
    for i in 0..(MAX_RECENT_CLIENTS as u64 + 5) {
        runtime.record_client(&format!("agent-{i}"), "alpha", None, None, 100 + i);
    }
    let bounded = runtime.recent_clients(|_| true);
    assert_eq!(bounded.len(), MAX_RECENT_CLIENTS);
    assert!(
        bounded.iter().all(|c| c.agent_id != "claude"),
        "oldest callers are evicted"
    );
}

#[cfg(feature = "experimental-ui")]
#[test]
fn dashboard_ships_two_tab_onboarding_machines_and_live_travelers() {
    for needle in [
        "id=\"add-tab-git\"",
        "From Git / GitHub",
        "Upload Local Folder",
        "id=\"add-url\"",
        "id=\"add-git-token\"",
        "Every 30 seconds",
        "Off (manual)",
        "Converts this Git repo into a SACE database on the server.",
        "Cloning from Git…",
        "Importing into SACE symbol graph…",
        "Connected machines &amp; agents",
        "recent_clients",
        "agent_hosts",
        "getPointAtLength",
        "requestAnimationFrame(frame)",
        "r: 7.5",
        "body.auth-locked .topbar",
        "--lane-0: var(--sace-terracotta-600)",
    ] {
        assert!(
            rendered_html().contains(needle),
            "dashboard is missing {needle}"
        );
    }
    for gone in [
        "id=\"add-import\"",
        "id=\"diff-modal\"",
        "id=\"tab-observatory\"",
    ] {
        assert!(
            !rendered_html().contains(gone),
            "dashboard still has {gone}"
        );
    }
}

#[test]
fn only_explicit_loopback_ip_binds_allow_anonymous_status() {
    assert!(is_loopback_bind("127.0.0.1:8443"));
    assert!(is_loopback_bind("[::1]:8443"));
    assert!(!is_loopback_bind("0.0.0.0:8443"));
    assert!(!is_loopback_bind("[::]:8443"));
    assert!(!is_loopback_bind("example.test:8443"));
}

#[test]
fn git_status_requires_a_recorded_conflict() {
    assert_eq!(sync_state(None, None, None), "untracked");
    assert_eq!(sync_state(Some(0), Some(0), None), "up_to_date");
    assert_eq!(sync_state(Some(2), Some(0), Some(1)), "ahead");
    assert_eq!(sync_state(Some(0), Some(2), None), "behind");
    assert_eq!(sync_state(Some(1), Some(2), None), "diverged");
    assert_eq!(sync_state(Some(1), Some(2), Some(1)), "conflict");
}

#[test]
fn summarize_telemetry_computes_tokens_percentiles_and_repo_scope() {
    let now_ms = 1_000_000;
    let events = vec![
        metric(
            now_ms - 10_000,
            "allowed",
            "search_symbols",
            true,
            5,
            400,
            false,
        ),
        metric(
            now_ms - 20_000,
            "allowed",
            "read_symbols",
            true,
            15,
            1600,
            true,
        ),
        metric(now_ms - 90_000, "allowed", "commit", true, 40, 800, false),
        metric(now_ms - 500_000, "allowed", "commit", false, 80, 400, false),
        metric(
            now_ms - 5_000,
            "private",
            "read_symbols",
            true,
            999,
            99999,
            false,
        ),
    ];

    let scoped = summarize_telemetry(&events, now_ms, None, &|repo| repo == "allowed");
    assert_eq!(scoped.window, "all");
    assert_eq!(scoped.all_time_calls, 4);
    assert_eq!(scoped.calls, 4);
    assert_eq!(scoped.ok, 3);
    assert_eq!(scoped.failed, 1);
    assert_eq!(scoped.truncated, 1);
    assert_eq!(scoped.commits, 1);
    assert_eq!(scoped.response_bytes, 3200);
    assert_eq!(scoped.estimated_tokens, 800);
    assert_eq!(scoped.recent_calls_per_min, 2);
    assert_eq!(scoped.recent_tokens, (400 + 1600 + 800) / 4);
    assert!(scoped.p50_ms <= scoped.p95_ms);
    assert!(scoped.avg_ms > 0.0);
    assert_eq!(scoped.tools.len(), 3);
    assert_eq!(scoped.tools[0].tool, "commit");
    assert_eq!(scoped.tools[0].calls, 2);
}

#[test]
fn telemetry_counts_agent_instances_per_session_under_one_token() {
    let now_ms = 10 * 3_600_000;
    let mut events = Vec::new();
    for (index, session) in (0_u64..).zip([
        "a1b2c3d4e5f6",
        "0123456789ab",
        "ffeeddccbbaa",
        "5a5a5a5a5a5a",
    ]) {
        for call in 0..3_u64 {
            events.push(MetricEvent {
                agent_id: "mac-t3".to_owned(),
                session_id: session.to_owned(),
                client_name: Some("claude-code".to_owned()),
                ..metric(
                    now_ms - 60_000 + call + index,
                    "r",
                    "read_symbols",
                    true,
                    1,
                    10,
                    false,
                )
            });
        }
    }
    let status = summarize_telemetry(&events, now_ms, Some("1h"), &|_| true);
    assert_eq!(status.agent_count, 4, "four subagents on one token");
    assert_eq!(status.identity_count, 1);
    assert_eq!(status.session_count, 4);
    assert_eq!(
        status.agents.len(),
        1,
        "per-agent rollup stays per identity"
    );

    // Legacy lines (no session id) still count: one instance per identity.
    let legacy: Vec<MetricEvent> = ["codex", "codex", "gemini"]
        .into_iter()
        .map(|agent| MetricEvent {
            agent_id: agent.to_owned(),
            session_id: String::new(),
            ..metric(now_ms - 1_000, "r", "head", true, 1, 10, false)
        })
        .collect();
    let status = summarize_telemetry(&legacy, now_ms, None, &|_| true);
    assert_eq!((status.agent_count, status.identity_count), (2, 2));
    let mut mixed = events;
    mixed.extend(legacy);
    let status = summarize_telemetry(&mixed, now_ms, None, &|_| true);
    assert_eq!((status.agent_count, status.identity_count), (6, 3));
    let json = serde_json::to_value(&status).unwrap();
    assert_eq!(json["agent_count"], 6);
    assert_eq!(json["identity_count"], 3);
}

#[test]
fn telemetry_windows_segment_sessions_and_bucket_activity() {
    let minute = 60_000;
    let day = 86_400_000;
    let now_ms = 30 * day;
    let at = |ago: u64, agent: &str, session: &str, bytes: usize, ms: u64| MetricEvent {
        agent_id: agent.to_owned(),
        session_id: session.to_owned(),
        ..metric(
            now_ms - ago,
            "allowed",
            "read_symbols",
            true,
            ms,
            bytes,
            false,
        )
    };
    let events = vec![
        // One claude connection with two bursts 43 minutes apart: two sessions.
        at(50 * minute, "claude", "s1", 400, 10),
        at(48 * minute, "claude", "s1", 400, 20),
        at(5 * minute, "claude", "s1", 800, 30),
        // No session id: codex is segmented per (agent, repo) by the idle gap.
        at(10 * minute, "codex", "", 4_000, 5),
        at(9 * minute, "codex", "", 4_000, 7),
        // Inside `7d` / `all` only.
        at(3 * day, "gemini", "s9", 1_200, 50),
        // Inside `all` only.
        at(20 * day, "claude", "s0", 400, 1),
        // A repo the viewer cannot read never leaks into any window or all-time total.
        MetricEvent {
            repo: "private".to_owned(),
            ..at(minute, "spy", "x", 99_999, 1)
        },
    ];
    let allowed = |repo: &str| repo == "allowed";
    let close = |left: f64, right: f64| (left - right).abs() < 1e-9;

    let hour = summarize_telemetry(&events, now_ms, Some("1h"), &allowed);
    assert_eq!(hour.window, "1h");
    assert_eq!(hour.calls, 5);
    assert_eq!(hour.all_time_calls, 7);
    assert_eq!(hour.all_time_since_ms, Some(now_ms - 20 * day));
    assert_eq!(hour.since_ms, Some(now_ms - 50 * minute));
    assert_eq!(hour.until_ms, Some(now_ms - 5 * minute));
    assert_eq!(hour.agent_count, 2);
    assert_eq!(hour.session_count, 3, "claude 2 + codex 1");
    assert!(
        hour.avg_calls_per_session
            .is_some_and(|avg| close(avg, 5.0 / 3.0))
    );
    assert_eq!(hour.estimated_tokens, 9_600 / 4);
    assert_eq!(hour.avg_tokens_per_session, 2_400 / 3);
    assert_eq!(hour.agents.len(), 2);
    let claude = &hour.agents[0];
    assert_eq!(claude.agent, "claude");
    assert_eq!(claude.calls, 3);
    assert_eq!(claude.sessions, 2);
    assert!(
        claude
            .avg_calls_per_session
            .is_some_and(|avg| close(avg, 1.5))
    );
    assert_eq!(claude.estimated_tokens, 1_600 / 4);
    assert_eq!(claude.p50_ms, Some(20));
    assert_eq!(claude.last_seen_ms, now_ms - 5 * minute);
    let codex = &hour.agents[1];
    assert_eq!(
        (codex.agent.as_str(), codex.calls, codex.sessions),
        ("codex", 2, 1)
    );
    // Sixteen buckets tile the whole hour ending now and hold every call in it.
    assert_eq!(hour.buckets.len(), 16);
    assert_eq!(hour.buckets[0].ts_ms, now_ms - 60 * minute);
    assert_eq!(hour.bucket_ms, (60 * minute + 1).div_ceil(16));
    assert!(
        hour.buckets
            .windows(2)
            .all(|pair| pair[1].ts_ms - pair[0].ts_ms == hour.bucket_ms)
    );
    assert_eq!(hour.buckets.iter().map(|b| b.calls).sum::<usize>(), 5);
    assert_eq!(
        hour.buckets
            .iter()
            .map(|b| b.estimated_tokens)
            .sum::<usize>(),
        2_400
    );

    let quarter = summarize_telemetry(&events, now_ms, Some("15m"), &allowed);
    assert_eq!(quarter.window, "15m");
    assert_eq!(
        (quarter.calls, quarter.session_count, quarter.agent_count),
        (3, 2, 2)
    );

    let day_window = summarize_telemetry(&events, now_ms, Some(" 24H "), &allowed);
    assert_eq!(day_window.window, "24h", "trimmed and case-insensitive");
    assert_eq!(day_window.calls, 5);

    let week = summarize_telemetry(&events, now_ms, Some("7d"), &allowed);
    assert_eq!(
        (week.calls, week.session_count, week.agent_count),
        (6, 4, 3)
    );

    let all = summarize_telemetry(&events, now_ms, Some("all"), &allowed);
    assert_eq!(all.window, "all");
    // claude's `s0` and `s1` are two agent instances of one identity.
    assert_eq!((all.calls, all.session_count, all.agent_count), (7, 5, 4));
    assert_eq!(all.identity_count, 3);
    assert_eq!(hour.identity_count, 2);
    assert_eq!(all.agents[0].agent, "claude");
    assert_eq!(all.agents[0].sessions, 3, "s0 plus two s1 bursts");
    // `all` buckets span the first through the last matching call.
    assert_eq!(all.buckets.len(), 16);
    assert_eq!(all.buckets[0].ts_ms, now_ms - 20 * day);
    assert_eq!(all.buckets.iter().map(|b| b.calls).sum::<usize>(), 7);
    assert_eq!(
        all.buckets[15].calls, 5,
        "the last hour lands in the final bucket"
    );

    for bogus in [Some("bogus"), Some(""), Some("30m"), None] {
        let fallback = summarize_telemetry(&events, now_ms, bogus, &allowed);
        assert_eq!((fallback.window, fallback.calls), ("all", 7), "{bogus:?}");
    }

    // Exactly 15 idle minutes continue a session; one more millisecond splits it.
    let gap = vec![
        at(40 * minute, "a", "s", 4, 1),
        at(25 * minute, "a", "s", 4, 1),
        at(10 * minute - 1, "a", "s", 4, 1),
    ];
    assert_eq!(
        summarize_telemetry(&gap, now_ms, None, &|_| true).session_count,
        2
    );

    // No activity: `all` has no span to tile, fixed windows report empty buckets.
    let empty = summarize_telemetry(&[], now_ms, None, &allowed);
    assert!(empty.buckets.is_empty());
    assert_eq!(
        (empty.session_count, empty.agent_count, empty.bucket_ms),
        (0, 0, 0)
    );
    assert_eq!(
        empty.avg_calls_per_session, None,
        "no sessions: undefined, not 0"
    );
    assert_eq!((empty.calls_per_commit, empty.p50_ms), (None, None));
    assert_eq!(empty.avg_tokens_per_session, 0);
    let empty_hour = summarize_telemetry(&[], now_ms, Some("1h"), &allowed);
    assert_eq!(empty_hour.buckets.len(), 16);
    assert!(empty_hour.buckets.iter().all(|bucket| bucket.calls == 0));
}

#[test]
fn recent_commit_window_is_one_hundred_and_flags_merges() {
    assert_eq!(super::graph::MAX_RECENT_COMMITS, 100);
    let mut store = SqliteStore::open_in_memory(16).expect("in-memory sqlite");
    let snap = store
        .put_snapshot(Snapshot::from_maps(BTreeMap::new(), BTreeMap::new()))
        .expect("snapshot");
    let root = Commit::new(Vec::new(), snap.clone(), "setup", 0, BTreeSet::new());
    let root_id = store.put_commit(root).expect("root");
    let mut tip = root_id.clone();
    for i in 1..=120_u64 {
        let commit = Commit::new(vec![tip], snap.clone(), "codex", i, BTreeSet::new());
        tip = store.put_commit(commit).expect("commit");
    }
    let side = Commit::new(vec![root_id], snap.clone(), "claude", 121, BTreeSet::new());
    let side_id = store.put_commit(side).expect("side");
    let merge = Commit::new(vec![tip, side_id], snap, "codex", 122, BTreeSet::new());
    let merge_id = store.put_commit(merge).expect("merge");
    store.cas_ref("main", None, merge_id.clone()).expect("main");
    let recent = collect_recent_commits(&store, &store.list_refs());
    assert_eq!(recent.len(), 100);
    assert_eq!(recent[0].commit_id, merge_id);
    assert!(recent[0].is_merge);
    assert_eq!(recent.iter().filter(|commit| commit.is_merge).count(), 1);
}

#[test]
fn collect_branches_and_recent_commits_orders_merges_and_refs() {
    let mut store = SqliteStore::open_in_memory(16).expect("in-memory sqlite");
    let snap = store
        .put_snapshot(Snapshot::from_maps(BTreeMap::new(), BTreeMap::new()))
        .expect("snapshot");

    let root = Commit::new(Vec::new(), snap.clone(), "setup", 0, BTreeSet::new())
        .with_meta(Some("root".to_owned()), Some(1000));
    let root_id = store.put_commit(root).expect("root commit");

    let feat = Commit::new(
        vec![root_id.clone()],
        snap.clone(),
        "claude",
        1,
        BTreeSet::from(["sym_a".to_owned(), "sym_b".to_owned()]),
    )
    .with_meta(Some("feat work".to_owned()), Some(2000));
    let feat_id = store.put_commit(feat).expect("feat commit");

    let upstream = Commit::new(
        vec![root_id.clone()],
        snap.clone(),
        "git-sync:abc",
        2,
        BTreeSet::from(["sym_c".to_owned()]),
    )
    .with_meta(Some("upstream".to_owned()), Some(2500));
    let upstream_id = store.put_commit(upstream).expect("upstream commit");

    let merged = Commit::new(
        vec![upstream_id.clone(), feat_id.clone()],
        snap,
        "antigravity",
        3,
        BTreeSet::from(["sym_a".to_owned(), "sym_b".to_owned(), "sym_c".to_owned()]),
    )
    .with_meta(Some("merge feat into main".to_owned()), Some(3000));
    let merged_id = store.put_commit(merged).expect("merge commit");

    store
        .cas_ref("origin-main", None, upstream_id.clone())
        .expect("origin-main ref");
    store
        .cas_ref("feat/demo", None, feat_id.clone())
        .expect("feat ref");
    store
        .cas_ref("main", None, merged_id.clone())
        .expect("main ref");

    let refs = store.list_refs();
    let branches = collect_branches(&refs, "origin-main");
    assert_eq!(branches.len(), 3);
    assert_eq!(branches[0].name, "main");
    assert!(branches[0].is_default);
    assert_eq!(branches[1].name, "origin-main");
    assert!(branches[1].is_tracking);
    assert_eq!(branches[2].name, "feat/demo");
    assert!(!branches[2].is_default && !branches[2].is_tracking);

    let recent = collect_recent_commits(&store, &refs);
    assert_eq!(recent.len(), 4);
    assert_eq!(recent[0].commit_id, merged_id);
    assert!(recent[0].is_merge);
    assert_eq!(recent[0].parents.len(), 2);
    assert_eq!(recent[0].changed_symbols, 3);
    assert_eq!(recent[3].commit_id, root_id);
    assert!(!recent[3].is_merge);

    let merged_agents = merge_active_agents(
        &["codex".to_owned(), "git-sync:abc".to_owned()],
        &[
            "antigravity".to_owned(),
            "codex".to_owned(),
            "git-sync:def".to_owned(),
        ],
    );
    assert_eq!(merged_agents, vec!["codex", "antigravity"]);
}

#[test]
fn active_agents_are_only_open_leases_and_recently_seen_clients() {
    let now_ms = 10 * LIVE_AGENT_WINDOW_MS;
    let runtime = StatusRuntime::new();
    // Live within the window (the boundary itself still counts).
    runtime.record_client("codex", "alpha", None, None, now_ms - 1_000);
    runtime.record_client("claude", "alpha", None, None, now_ms - LIVE_AGENT_WINDOW_MS);
    // Stale: one millisecond past the window.
    runtime.record_client(
        "gemini",
        "alpha",
        None,
        None,
        now_ms - LIVE_AGENT_WINDOW_MS - 1,
    );
    // Git imports and other repos never count.
    runtime.record_client("git-sync:abc123", "alpha", None, None, now_ms);
    runtime.record_client("spy", "beta", None, None, now_ms);
    // The `shared` token is already represented by its `shared/sol-01` lease.
    runtime.record_client("shared", "alpha", None, None, now_ms - 2_000);
    let live = runtime.live_clients("alpha", now_ms);
    assert_eq!(live, ["codex", "shared", "claude"]);

    let leases = ["shared/sol-01".to_owned(), "git-sync:abc123".to_owned()];
    assert_eq!(
        merge_active_agents(&leases, &live),
        ["shared/sol-01", "codex", "claude"]
    );

    // An idle server: old committers and git-sync imports are history, not activity.
    let idle = StatusRuntime::new();
    idle.record_client("codex", "alpha", None, None, 0);
    assert!(idle.live_clients("alpha", now_ms).is_empty());
    assert!(merge_active_agents(&[], &idle.live_clients("alpha", now_ms)).is_empty());
}

#[test]
fn main_tip_older_than_the_recent_window_is_kept_as_the_trunk_anchor() {
    let mut store = SqliteStore::open_in_memory(16).expect("in-memory sqlite");
    let snap = store
        .put_snapshot(Snapshot::from_maps(BTreeMap::new(), BTreeMap::new()))
        .expect("snapshot");
    let root = Commit::new(Vec::new(), snap.clone(), "setup", 0, BTreeSet::new())
        .with_meta(Some("root".to_owned()), Some(1000));
    let main_id = store.put_commit(root).expect("root commit");
    store
        .cas_ref("main", None, main_id.clone())
        .expect("main ref");
    let mut parent = main_id.clone();
    for i in 1..=(super::graph::MAX_RECENT_COMMITS as u64 + 6) {
        let commit = Commit::new(vec![parent], snap.clone(), "codex", i, BTreeSet::new())
            .with_meta(Some(format!("feat {i}")), Some(1000 + i * 10));
        parent = store.put_commit(commit).expect("feature commit");
    }
    store.cas_ref("feat/long", None, parent).expect("feat ref");
    let refs = store.list_refs();
    let mut recent = collect_recent_commits(&store, &refs);
    assert_eq!(recent.len(), super::graph::MAX_RECENT_COMMITS);
    assert!(!recent.iter().any(|c| c.commit_id == main_id));
    super::graph::append_trunk_anchor(&store, &refs, &mut recent);
    assert_eq!(recent.len(), super::graph::MAX_RECENT_COMMITS + 1);
    assert_eq!(
        recent.last().map(|c| c.commit_id.as_str()),
        Some(main_id.as_str())
    );
    super::graph::append_trunk_anchor(&store, &refs, &mut recent);
    assert_eq!(
        recent.len(),
        super::graph::MAX_RECENT_COMMITS + 1,
        "the anchor is idempotent"
    );
}

#[test]
fn recent_commits_use_sequence_before_timestamp() -> Result<(), Box<dyn std::error::Error>> {
    let mut store = SqliteStore::open_in_memory(16)?;
    let snapshot = store.put_snapshot(Snapshot::from_maps(BTreeMap::new(), BTreeMap::new()))?;
    let local = Commit::new(Vec::new(), snapshot.clone(), "local", 0, BTreeSet::new())
        .with_meta(None, Some(1_000));
    let local_id = store.put_commit(local)?;
    let upstream = Commit::new(
        vec![local_id.clone()],
        snapshot,
        "git-sync",
        1,
        BTreeSet::new(),
    );
    let upstream_id = store.put_commit(upstream)?;
    let refs = BTreeMap::from([
        (TARGET_REF.to_owned(), local_id),
        ("origin-main".to_owned(), upstream_id.clone()),
    ]);

    let commits = collect_recent_commits(&store, &refs);
    assert_eq!(
        commits.first().map(|commit| commit.commit_id.as_str()),
        Some(upstream_id.as_str())
    );
    Ok(())
}

#[tokio::test]
async fn status_policy_and_auth_are_scoped_and_secret_free()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::ServerConfig;
    use crate::auth::{ALL_REPOS, TokenStore};
    use crate::metrics::ServerMetrics;
    use crate::registry::{RegistryConfig, RepoRegistry};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt as _;
    use sace_adapter_text::TextAdapter;
    use sace_model::Snapshot;
    use sace_sgp::SystemClock;
    use std::sync::Arc;
    use tower::ServiceExt as _;

    async fn get_status(
        router: &Router,
        token: Option<&str>,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        let mut request = Request::builder().uri("/v1/status");
        if let Some(token) = token {
            request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = router.clone().oneshot(request.body(Body::empty())?).await?;
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await?.to_bytes();
        Ok(serde_json::from_slice(&body)?)
    }

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let data_dir =
        std::env::temp_dir().join(format!("sace-status-policy-auth-{}", std::process::id()));
    std::fs::create_dir(&data_dir)?;
    let scratch = Scratch(data_dir);
    let registry = RepoRegistry::open(
        RegistryConfig::new(scratch.0.clone()),
        Arc::new(SystemClock),
    )?;
    let config = r#"
[policy]
protected_paths = ["infra/**"]
deny_delete_symbol_kinds = ["function"]
deny_test_weakening = true

[[policy.forbid_imports]]
id = "ui-boundary"
from = ["ui/**"]
to = ["server/private"]

[[policy.forbid_patterns]]
id = "no-debug"
paths = ["src/**"]
exclude = ["src/test/**"]
patterns = ["debug!"]
"#;
    for (repo, config) in [
        ("absent", None),
        ("invalid", Some("[policy")),
        ("policy", Some(config)),
    ] {
        let entry = registry.new_entry(repo, None, Vec::new())?;
        let snapshot = match config {
            None => Snapshot::from_maps(BTreeMap::new(), BTreeMap::new()),
            Some(config) => {
                let (container, symbols) =
                    TextAdapter::build_file("sace.toml", config, "sace_toml");
                Snapshot::from_maps(
                    symbols
                        .into_iter()
                        .map(|symbol| (symbol.symbol_id.clone(), symbol))
                        .collect(),
                    BTreeMap::from([(container.container_id.clone(), container)]),
                )
            }
        };
        SqliteStore::open(&entry.db_path, 16)?.ensure_root(snapshot, TARGET_REF)?;
        registry.register_repo(entry)?;
    }

    let auth = Arc::new(TokenStore::new());
    let admin = auth.mint_token("admin", Role::Admin, vec![ALL_REPOS.to_owned()])?;
    let reader = auth.mint_token("shared", Role::Read, vec!["policy".to_owned()])?;
    let writer = auth.mint_scoped_token(
        "shared",
        Role::Commit,
        vec!["invalid".to_owned()],
        vec!["src/**".to_owned()],
        vec!["src/private/**".to_owned()],
        false,
    )?;
    let retired = auth.mint_token("retired", Role::Read, vec![ALL_REPOS.to_owned()])?;
    auth.revoke_token(&retired.token_id)?;
    let router = routes().with_state(AppState::new(
        ServerConfig {
            bind_addr: "127.0.0.1:8080".to_owned(),
            data_dir: scratch.0.clone(),
            ..ServerConfig::default()
        },
        Arc::clone(&auth),
        Arc::new(registry),
        Arc::new(ServerMetrics::new()),
    ));

    let admin_status = get_status(&router, Some(&admin.token)).await?;
    assert_eq!(admin_status["repos"][0]["repo_id"], "absent");
    assert_eq!(admin_status["repos"][0].get("policy"), Some(&Value::Null));
    assert_eq!(admin_status["repos"][1]["repo_id"], "invalid");
    assert_eq!(admin_status["repos"][1].get("policy"), Some(&Value::Null));
    assert_eq!(admin_status["repos"][2]["repo_id"], "policy");
    assert_eq!(
        admin_status["repos"][2]["policy"],
        json!({
            "has_policy": true,
            "protected_paths": ["infra/**"],
            "deny_delete_symbol_kinds": ["function"],
            "deny_test_weakening": true,
            "rules": [
                {"id": "ui-boundary", "kind": "forbid_import", "from": ["ui/**"], "to": ["server/private"]},
                {"id": "no-debug", "kind": "forbid_pattern", "paths": ["src/**"], "exclude": ["src/test/**"], "patterns": ["debug!"]},
            ],
        })
    );

    let admin_summary = &admin_status["auth_summary"];
    assert_eq!(admin_summary["caller_agent_id"], "admin");
    assert_eq!(admin_summary["caller_role"], "admin");
    assert_eq!(admin_summary["active_tokens_count"], 3);
    let mut tokens = admin_summary["tokens"].as_array().unwrap().clone();
    tokens.sort_by_key(|entry| entry["role"].as_str().unwrap_or_default().to_owned());
    let reader_metadata = json!({
        "agent_id": "shared",
        "role": "read",
        "repos": ["policy"],
        "allowed_paths": [],
        "denied_paths": [],
    });
    assert_eq!(
        tokens,
        [
            json!({"agent_id": "admin", "role": "admin", "repos": ["*"], "allowed_paths": [], "denied_paths": []}),
            json!({"agent_id": "shared", "role": "commit", "repos": ["invalid"], "allowed_paths": ["src/**"], "denied_paths": ["src/private/**"]}),
            reader_metadata.clone(),
        ]
    );

    let serialized = admin_summary.to_string();
    for minted in [&admin, &reader, &writer, &retired] {
        assert!(!serialized.contains(&minted.token));
        assert!(!serialized.contains(&minted.token_id));
    }
    for record in auth.list_tokens() {
        assert!(!serialized.contains(&record.sha256));
    }

    let reader_status = get_status(&router, Some(&reader.token)).await?;
    assert_eq!(reader_status["repos"].as_array().map(Vec::len), Some(1));
    assert_eq!(reader_status["repos"][0]["repo_id"], "policy");
    assert_eq!(
        reader_status["auth_summary"],
        json!({
            "caller_agent_id": "shared",
            "caller_role": "read",
            "active_tokens_count": 3,
            "tokens": [reader_metadata],
        })
    );
    assert_eq!(
        get_status(&router, None).await?.get("auth_summary"),
        Some(&Value::Null)
    );
    Ok(())
}

#[cfg(test)]
mod render_tests {
    use super::super::*;
    use serde_json::json;

    #[test]
    fn renders_active_swarm_progress_bar_phases_table_and_eta() {
        let diag = json!({
            "ok": true, "status": "healthy",
            "memory": { "pressure_level": "green", "budget_used_mb": 256, "budget_effective_mb": 2048 },
            "queues": { "active_txs": 3 },
            "swarm_progress": {
                "completion_pct": 75.4, "slices_done": 9, "slices_total": 12,
                "eta": { "low_secs": 120, "high_secs": 240 },
                "agents": [
                    { "agent_id": "swarm-04", "phase": "Landed", "repo_id": "sace", "slices_done": 3, "slices_total": 3, "diagnostic_count": 0 },
                    { "agent_id": "swarm-01", "phase": "Verifying", "repo_id": "sace", "tx_id": 42, "slices_done": 2, "slices_total": 3, "diagnostic_count": 2, "phase_duration_secs": 75 },
                    { "agent_id": "swarm-02", "phase": "Editing", "repo_id": "sace", "tx_id": 43, "slices_done": 1, "slices_total": 3, "diagnostic_count": 0, "phase_duration_secs": 40 },
                    { "agent_id": "swarm-03", "phase": "Exploring", "repo_id": "sace", "slices_done": 0, "slices_total": 3, "phase_duration_secs": 12 }
                ],
                "alerts": []
            }
        });
        let rendered = render_watch_frame(&diag, false);
        for tok in [
            "SACE Swarm Watch",
            "healthy · pressure green · 256/2048 MB · 3 active tx",
            "75% complete · 9/12 slices · ETA 2m–4m",
            "Phases: Exploring 1 · Editing 1 · Verifying 1 · Landed 1",
            "swarm-01",
            "Verifying",
            "#42",
            "1m15s",
            "swarm-02",
            "Editing",
            "swarm-03",
            "Exploring",
            "swarm-04",
            "Landed",
        ] {
            assert!(rendered.contains(tok), "missing `{tok}` in:\n{rendered}");
        }
        assert!(!rendered.contains("ALERTS"));
        let (p1, p2, p3, p4) = (
            rendered.find("swarm-01").unwrap(),
            rendered.find("swarm-02").unwrap(),
            rendered.find("swarm-03").unwrap(),
            rendered.find("swarm-04").unwrap(),
        );
        assert!(p1 < p2 && p2 < p3 && p3 < p4);
    }

    #[test]
    fn renders_stalled_and_looping_agents_with_highlighted_alerts() {
        let diag = json!({
            "ok": true, "status": "degraded",
            "memory": { "pressure_level": "yellow", "budget_used_mb": 1200, "budget_effective_mb": 2048 },
            "queues": { "active_txs": 2 },
            "swarm_progress": {
                "slices_done": 2, "slices_total": 4, "eta_low_ms": 60_000, "eta_high_ms": 180_000,
                "agents": [
                    { "agent_id": "swarm-loop", "phase": "verifying", "repo_id": "sace", "tx_id": 11, "diagnostic_count": 3, "phase_duration_secs": 210, "stalled": true, "stall_kind": "diagnostic_loop", "stall_reason": "same diagnostic E0425 hit 3x" },
                    { "agent_id": "swarm-stuck", "phase": "editing", "repo_id": "sace", "tx_id": 12, "phase_duration_secs": 360, "stalled": true, "stall_reason": "no state transition for 6m" },
                    { "agent_id": "swarm-ok", "phase": "landed", "repo_id": "sace", "commits_landed": 2 }
                ],
                "alerts": [{ "agent_id": "swarm-loop", "kind": "diagnostic_loop", "reason": "same diagnostic E0425 hit 3x", "elapsed_secs": 210 }]
            }
        });
        let plain = render_watch_frame(&diag, false);
        assert!(plain.contains("50% complete · 2/4 slices · ETA 1m–3m"));
        assert!(plain.contains("STALL / LOOP ALERTS (2):"));
        assert!(plain.contains("! [LOOP] swarm-loop: same diagnostic E0425 hit 3x (3m30s)"));
        assert!(plain.contains("! [STALL] swarm-stuck: no state transition for 6m (6m)"));
        assert_eq!(plain.matches("! [LOOP] swarm-loop:").count(), 1);
        let colored = render_watch_frame(&diag, true);
        assert!(colored.contains(ANSI_CRIMSON_BOLD) && colored.contains(ANSI_TERRACOTTA));
    }

    #[test]
    fn renders_empty_swarm_and_missing_swarm_progress_fallback() {
        let empty = json!({
            "ok": true, "status": "healthy",
            "memory": { "pressure_level": "green", "budget_used_mb": 32, "budget_effective_mb": 1024 },
            "queues": { "active_txs": 0 },
            "swarm_progress": { "agents": [], "alerts": [] }
        });
        let out = render_watch_frame(&empty, false);
        assert!(
            out.contains("0% complete · no active swarm agents")
                && out.contains("Phases: Exploring 0 · Editing 0 · Verifying 0 · Landed 0")
        );
        assert!(out.contains("No active agents reported. Waiting for swarm activity..."));

        let legacy = json!({
            "ok": true, "status": "degraded",
            "memory": { "pressure_level": "green", "budget_used_mb": 128, "budget_effective_mb": 2048 },
            "queues": { "compile_queue_depth": 1, "compile_active_workers": 2, "compile_worker_capacity": 4, "free_compile_slots": 2, "active_txs": 1 },
            "repos": {
                "total": 2, "healthy": 1, "degraded": 1,
                "degraded_adapters": [{ "repo_id": "web", "language": "typescript", "health": "restarting" }],
                "failed_syncs": [{ "repo_id": "web", "error": "remote unreachable" }],
                "items": [
                    { "repo_id": "sace", "db_health": "healthy", "active_txs": 1, "degraded_adapters": [], "sync_failed": false, "sync_error": null },
                    { "repo_id": "web", "db_health": "healthy", "active_txs": 0, "degraded_adapters": [{ "language": "typescript", "health": "restarting" }], "sync_failed": true, "sync_error": "remote unreachable" }
                ]
            }
        });
        let fallback = render_watch_frame(&legacy, false);
        for tok in [
            "SACE Watch",
            "Swarm progress: unavailable",
            "compile workers 2/4 (queue 1) · free slots 2 · active txs 1",
            "Repos: 1/2 healthy (1 degraded)",
            "! [ADAPTER] web (typescript): restarting",
            "! [SYNC] web: remote unreachable",
        ] {
            assert!(fallback.contains(tok), "missing `{tok}` in:\n{fallback}");
        }
    }

    #[test]
    fn formats_durations_and_eta_variants() {
        assert_eq!(format_watch_duration(0), "<1s");
        assert_eq!(format_watch_duration(45), "45s");
        assert_eq!(format_watch_duration(120), "2m");
        assert_eq!(format_watch_duration(155), "2m35s");
        assert_eq!(format_watch_duration(3600), "1h");
        assert_eq!(format_watch_duration(4500), "1h15m");
        assert_eq!(format_watch_interval(Duration::from_secs(2)), "2s");
        assert_eq!(format_watch_interval(Duration::from_millis(500)), "0.5s");
        assert_eq!(
            parse_watch_eta(&json!({ "eta": { "display": "2-4m" } })),
            Some(EtaEstimate::Label("2-4m".to_owned()))
        );
        assert_eq!(
            parse_watch_eta(&json!({ "eta": { "median_secs": 90 } })),
            Some(EtaEstimate::Point(90))
        );
    }
}

#[cfg(test)]
mod loop_tests {
    use super::super::*;
    use crate::cli::sgp_cli::args::{Global, USAGE, parse};
    use axum::{Json, Router, http::HeaderMap, routing::get};
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    type TestResult = std::result::Result<(), Box<dyn std::error::Error + Send + Sync>>;

    #[test]
    fn watch_arg_parsing_handles_flags_intervals_and_rejections() -> TestResult {
        let mk = |args: &[&str]| args.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        assert!(USAGE.contains("watch [--once] [--interval <secs>]"));
        let p = parse(&mk(&["watch"]))?;
        let cfg = WatchConfig::from_parsed(&p, &Global::from_parsed(&p)?)?;
        assert!(!cfg.once && !cfg.json && cfg.interval == Duration::from_secs(2));

        let p = parse(&mk(&["watch", "--once", "--interval", "0.5", "--json"]))?;
        let cfg = WatchConfig::from_parsed(&p, &Global::from_parsed(&p)?)?;
        assert!(cfg.once && cfg.json && cfg.interval == Duration::from_millis(500));

        let p = parse(&mk(&["--json", "watch", "-i", "5"]))?;
        let cfg = WatchConfig::from_parsed(&p, &Global::from_parsed(&p)?)?;
        assert!(!cfg.once && cfg.json && cfg.interval == Duration::from_secs(5));

        for bad in ["0", "-2", "0.05", "9999", "abc", "nan", "inf"] {
            let p = parse(&mk(&["watch", "--interval", bad]))?;
            assert!(
                WatchConfig::from_parsed(&p, &Global::from_parsed(&p)?).is_err(),
                "{bad}"
            );
        }
        assert!(parse(&mk(&["watch", "extra-arg"])).is_err());
        assert!(parse(&mk(&["watch", "--unknown-flag"])).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn watch_once_and_json_modes_query_authenticated_diagnostics_endpoint() -> TestResult {
        let payload = json!({
            "ok": true, "status": "healthy",
            "memory": { "pressure_level": "green", "budget_used_mb": 64, "budget_effective_mb": 1024 },
            "queues": { "active_txs": 1 },
            "swarm_progress": {
                "completion_pct": 100, "slices_done": 4, "slices_total": 4,
                "agents": [{ "agent_id": "swarm-09", "phase": "Landed", "repo_id": "sace", "slices_done": 4, "slices_total": 4 }],
                "alerts": []
            }
        });
        let expected = payload.clone();
        let app = Router::new().route(
            DIAGNOSTICS_PATH,
            get(move |headers: HeaderMap| {
                let body = payload.clone();
                async move {
                    if headers.get("authorization").and_then(|v| v.to_str().ok())
                        == Some("Bearer test-watch-token")
                    {
                        (http::StatusCode::OK, Json(body))
                    } else {
                        (
                            http::StatusCode::UNAUTHORIZED,
                            Json(json!({ "error": "unauthorized" })),
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client =
            LocalDaemonClient::remote(&format!("http://{addr}"), "test-watch-token", None)?;

        let (mut plain_out, mut json_out) = (String::new(), String::new());
        let cfg = WatchConfig {
            once: true,
            interval: Duration::from_secs(1),
            json: false,
        };
        assert!(
            watch_loop(
                &cfg,
                false,
                false,
                || client.get(DIAGNOSTICS_PATH),
                |c| plain_out.push_str(c),
                |_| {},
                std::future::pending::<()>()
            )
            .await?
        );
        assert!(
            plain_out.contains("100% complete · 4/4 slices · ETA done")
                && plain_out.contains("swarm-09")
        );

        let json_cfg = WatchConfig { json: true, ..cfg };
        assert!(
            watch_loop(
                &json_cfg,
                false,
                false,
                || client.get(DIAGNOSTICS_PATH),
                |c| json_out.push_str(c),
                |_| {},
                std::future::pending::<()>()
            )
            .await?
        );
        assert_eq!(serde_json::from_str::<Value>(json_out.trim())?, expected);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn watch_loop_recovers_from_transient_poll_error_and_stops_on_shutdown() -> TestResult {
        let calls = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let tx = Arc::new(tokio::sync::Mutex::new(Some(tx)));
        let (mut frames, mut errors) = (Vec::new(), Vec::new());
        let cfg = WatchConfig {
            once: false,
            interval: Duration::from_millis(20),
            json: false,
        };
        let ok = watch_loop(
            &cfg, false, false,
            || {
                let (n, tx) = (calls.fetch_add(1, Ordering::SeqCst), Arc::clone(&tx));
                async move {
                    if n == 1 { return Err("temporary timeout".into()); }
                    if n >= 2 && let Some(sender) = tx.lock().await.take() { let _ = sender.send(()); }
                    Ok(json!({ "ok": true, "status": "healthy", "swarm_progress": { "agents": [], "alerts": [] } }))
                }
            },
            |c| frames.push(c.to_owned()),
            |e| errors.push(e.to_owned()),
            async move { let _ = rx.await; },
        ).await?;
        assert!(ok && errors == vec!["temporary timeout"]);
        assert!(
            frames
                .iter()
                .filter(|f| f.contains("SACE Swarm Watch"))
                .count()
                >= 2
        );
        Ok(())
    }
}

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test assertions"
)]

use super::agent::{foreign_agent, helper_name};
use super::metrics::{ExpectedWrites, percentile};
use super::report::threshold_checks;
use super::resources::{is_sqlite_file, metrics_rss, proc_field, returned_value};
use super::sgp_client::parse_sgp_reply;
use super::transport::{Endpoint, HammerError, retry_delay};
use super::{
    HammerConfig, HammerLang, HammerMode, LaneStats, ResourceUsage, ThresholdCheck, parse_args,
    run_hammer,
};
use crate::{AppState, ServerConfig, auth, build_router, metrics, registry};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_string()).collect()
}

#[test]
fn hammer_parse_args_reads_every_flag_and_falls_back_to_the_env_token() {
    let cfg = parse_args(
        args(&[
            "--url",
            "https://sace.example:8443",
            "--repo",
            "sace",
            "--agents=2000",
            "--duration-secs",
            "90",
            "--branch",
            "bench/x",
            "--create-branch",
            "--base-ref",
            "origin-main",
            "--mode",
            "commit-storm",
            "--poison-pct",
            "20",
            "--conflict-pct=5",
            "--test-cmd",
            "cargo test -p sace-model",
            "--json",
            "--lang",
            "ts",
            "--server-pid",
            "4242",
            "--data-dir",
            "/var/lib/sace",
            "--max-commit-p95-ms",
            "250.5",
            "--max-rss-mb=512",
            "--max-disk-kb-per-commit",
            "64",
        ]),
        Some("t1, t2,".to_string()),
    )
    .unwrap();
    assert_eq!(cfg.tokens, ["t1", "t2"]);
    assert_eq!(cfg.agents, 2000);
    assert_eq!(cfg.duration, Duration::from_secs(90));
    assert_eq!(cfg.branch, "bench/x");
    assert!(cfg.create_branch && cfg.json);
    assert_eq!(cfg.base_ref, "origin-main");
    assert_eq!(cfg.mode, HammerMode::CommitStorm);
    assert_eq!((cfg.poison_pct, cfg.conflict_pct), (20, 5));
    assert_eq!(cfg.test_cmd.unwrap().join(" "), "cargo test -p sace-model");
    assert_eq!(cfg.lang, HammerLang::TypeScript);
    assert_eq!(cfg.server_pid, Some(4242));
    assert_eq!(cfg.data_dir.unwrap().display().to_string(), "/var/lib/sace");
    let limits = [
        cfg.max_commit_p95_ms,
        cfg.max_rss_mb,
        cfg.max_disk_kb_per_commit,
    ];
    assert_eq!(
        limits.map(|l| l.map(|v| v.to_string())),
        [
            Some("250.5".to_string()),
            Some("512".to_string()),
            Some("64".to_string())
        ]
    );
    let explicit = parse_args(
        args(&["--repo", "r", "--token", "secret-cli", "--markdown"]),
        Some("env".to_string()),
    )
    .unwrap();
    assert!(explicit.markdown && !explicit.json);
    assert_eq!(explicit.lang, HammerLang::Python);
    assert!(explicit.max_commit_p95_ms.is_none() && explicit.server_pid.is_none());
    assert_eq!(explicit.tokens, ["secret-cli"]);
    assert_eq!(explicit.branch, "hammer-bench");
    assert_eq!((explicit.poison_pct, explicit.conflict_pct), (15, 10));
    assert!(
        !format!("{explicit:?}").contains("secret-cli"),
        "tokens are redacted"
    );
}

#[test]
fn hammer_parse_args_rejects_bad_input() {
    assert!(
        parse_args(args(&["--repo", "r"]), None)
            .unwrap_err()
            .contains("--token")
    );
    assert!(
        parse_args(args(&["--token", "t"]), None)
            .unwrap_err()
            .contains("--repo")
    );
    let bad: [&[&str]; 13] = [
        &["--lang", "cobol"],
        &["--max-rss-mb", "-1"],
        &["--max-commit-p95-ms", "NaN"],
        &["--max-disk-kb-per-commit", "inf"],
        &["--json", "--markdown"],
        &["--poison-pct", "101"],
        &["--mode", "test-storm"],
        &["--mode", "chaos"],
        &["--agents", "0"],
        &["--agents", "many"],
        &["--bogus"],
        &["--url", "ftp://x"],
        &["--branch"],
    ];
    for extra in bad {
        let mut list = args(&["--repo", "r", "--token", "t"]);
        list.extend(args(extra));
        assert!(parse_args(list, None).is_err(), "{extra:?} must be refused");
    }
}

#[test]
fn hammer_endpoint_parse_appends_the_repo_sgp_path() {
    let e = Endpoint::parse("https://sace.example:8443", "sace").unwrap();
    assert!(e.tls);
    assert_eq!((e.host.as_str(), e.port), ("sace.example", 8443));
    assert_eq!(e.authority, "sace.example:8443");
    assert_eq!(e.sgp_path, "/v1/repos/sace/sgp");
    assert_eq!(e.metrics_path, "/metrics");
    let e = Endpoint::parse("http://127.0.0.1:9000/v1/repos/other/sgp/", "ignored").unwrap();
    assert!(!e.tls);
    assert_eq!(e.sgp_path, "/v1/repos/other/sgp");
    assert_eq!(e.metrics_path, "/metrics");
    let e = Endpoint::parse("http://proxy:8080/sace/", "r").unwrap();
    assert_eq!(e.sgp_path, "/sace/v1/repos/r/sgp");
    assert_eq!(e.metrics_path, "/sace/metrics");
    // An explicit query string is kept verbatim.
    let e = Endpoint::parse("http://h:1/v1/repos/x/sgp?foo=bar", "r").unwrap();
    assert_eq!(e.sgp_path, "/v1/repos/x/sgp?foo=bar");
    assert_eq!(e.metrics_path, "/metrics");
    let e = Endpoint::parse("http://h:1?repo=r", "r").unwrap();
    assert_eq!(e.authority, "h:1");
    assert_eq!(e.sgp_path, "/v1/repos/r/sgp?repo=r");
    let e = Endpoint::parse("http://[::1]", "r").unwrap();
    assert_eq!((e.host.as_str(), e.port), ("::1", 80));
    assert_eq!(e.sgp_path, "/v1/repos/r/sgp");
    assert!(Endpoint::parse("http://host:notaport", "r").is_err());
}

#[test]
fn hammer_sgp_poison_and_aliasing_helpers() {
    let ok_reply = json!({
        "ok": true,
        "result": {
            "steps": [{ "id": null, "op": "preview", "result": { "tx_id": 7 } }],
            "tx_alive": true,
            "tx_id": 7,
        },
    });
    let parsed = parse_sgp_reply(&ok_reply).unwrap();
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["result"]["tx_id"], 7);
    let poison_refusal = json!({
        "ok": false,
        "result": {
            "steps": [],
            "tx_alive": false,
            "error": { "code": "step_failed", "reason": "syntax error" },
        },
    });
    let parsed = parse_sgp_reply(&poison_refusal).unwrap();
    assert_eq!(parsed["ok"], false);
    assert!(parse_sgp_reply(&json!({ "unexpected": 1 })).is_err());
    assert_eq!(
        foreign_agent("sym_hammer_agent_0003_py__hammer_a0003", 3),
        None
    );
    assert_eq!(foreign_agent("hammer_a0003 then hammer_a0012", 3), Some(12));
    assert_eq!(foreign_agent("hammer_shared hammer_a12", 3), None);
    for lang in [HammerLang::Python, HammerLang::Rust, HammerLang::TypeScript] {
        for roll in 0..3 {
            let body = lang.poison("hammer_a0001", roll);
            assert!(body.contains("hammer_a0001"), "{body}");
            assert_ne!(body, lang.function("hammer_a0001", 1, ""), "{body}");
        }
        let body = lang.function("hammer_a0001", 42, "last writer: agent 7");
        assert_eq!(returned_value(&body), Some(42), "{body}");
        assert!(body.contains("last writer: agent 7"), "{body}");
        assert_eq!(foreign_agent(&body, 1), None, "{body}");
    }
    assert_eq!(returned_value("def f():\n    pass\n"), None);
    let helper = helper_name("hammer_a0003", "1a2b3c4d5e6f", 5);
    assert_eq!(helper, "hammer_a0003_r1a2b3c4d_i5");
    assert_eq!(foreign_agent(&helper, 3), None);
    assert_eq!(foreign_agent(&helper, 4), Some(3));
    let sorted: Vec<u64> = (1..=100).collect();
    assert_eq!((percentile(&sorted, 50), percentile(&sorted, 99)), (50, 99));
    assert_eq!(percentile(&[], 50), 0);
}

/// The repo's real Python adapter sidecar (`adapters/py`).
fn python_adapters() -> Vec<(String, Vec<String>)> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters/py/sace_adapter_py.py");
    vec![(
        "python".to_string(),
        vec![
            sace_host::resolve_python(None)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            "-B".to_string(),
            script.display().to_string(),
        ],
    )]
}

fn scratch_dir() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sace-hammer-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

/// A real in-process `sace-server` (registry + Python adapter + full router) on an ephemeral
/// port, hammered over real HTTP by 16 virtual agents in `mixed` mode (valid edits, poison
/// edits, shared-symbol conflicts, idempotent replays), then re-read by a read-only swarm.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn hammer_sixteen_agents_mixed_mode_pass_against_a_real_in_process_server() {
    let dir = scratch_dir();
    let root = dir.join("src").join("hammer");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("app.py"), "def seed():\n    return 1\n").unwrap();
    let (addr, writer, reader) = serve_repo(&dir, "hammer", python_adapters()).await;

    let report = run_hammer(HammerConfig {
        url: format!("http://{addr}"),
        repo: "hammer".to_string(),
        tokens: vec![writer.clone()],
        agents: 16,
        duration: Duration::from_mins(4),
        max_iterations: Some(3),
        create_branch: true,
        mode: HammerMode::Mixed,
        poison_pct: 25,
        conflict_pct: 25,
        replay_every: 1,
        request_timeout: Duration::from_mins(2),
        // The server runs in this process: its VmHWM / write_bytes are ours.
        server_pid: Some(std::process::id()),
        data_dir: Some(dir.join("data")),
        max_commit_p95_ms: Some(120_000.0),
        max_rss_mb: cfg!(target_os = "linux").then_some(1_048_576.0),
        max_disk_kb_per_commit: Some(1_048_576.0),
        ..HammerConfig::default()
    })
    .await;
    let scorecard = report.render_scorecard();
    println!("{scorecard}");
    assert!(report.passed(), "{scorecard}");
    assert_eq!(report.invariant_violations(), 0, "{scorecard}");
    assert_eq!(report.agents_failed, 0, "{scorecard}");
    assert!(report.commits_landed >= 1, "{scorecard}");
    assert!(
        report.poison_attempts >= 1 && report.poison_rejected >= 1,
        "{scorecard}"
    );
    assert_eq!(report.poison_commit_accepted, 0, "{scorecard}");
    assert!(report.idempotency_replays >= 1, "{scorecard}");
    assert_eq!(report.idempotency_violations, 0, "{scorecard}");
    assert_eq!(report.tx_aliasing_violations, 0, "{scorecard}");
    assert!(report.fast_ops >= 16, "{scorecard}");
    assert!(report.lanes.contains_key("fast_ast") && report.lanes.contains_key("compile"));
    // Soak measurements: isolated commit lane, zero lost writes, footprint and thresholds.
    assert_eq!(report.lost_writes, 0, "{scorecard}");
    assert!(report.readback_error.is_none(), "{scorecard}");
    assert!(report.readback_checked >= 1, "{scorecard}");
    assert!(report.helpers_created >= 1, "{scorecard}");
    let commit = report.commit_latency().expect("commit lane");
    assert!(commit.count >= report.commits_landed, "{scorecard}");
    assert!(report.lanes.contains_key("readback"), "{scorecard}");
    assert!(report.thresholds.len() >= 2, "{scorecard}");
    assert!(report.thresholds_passed(), "{scorecard}");
    assert!(report.resources.disk_bytes_written.is_some(), "{scorecard}");
    if cfg!(target_os = "linux") {
        assert_eq!(
            report.resources.peak_rss_source.as_deref(),
            Some("vmhwm"),
            "{scorecard}"
        );
    }
    let json = report.to_json();
    assert_eq!(json["verdict"], "PASS");
    assert_eq!(json["invariants"]["lost_writes"], 0);
    assert!(json["soak"]["commit_p95_ms"].is_number(), "{json}");
    let markdown = report.render_markdown();
    assert!(
        markdown.starts_with("# sace-hammer scorecard: PASS"),
        "{markdown}"
    );
    assert!(markdown.contains("| lost_writes | 0 |"), "{markdown}");

    // A read-only swarm on the same branch: the shared symbol the run seeded is live.
    let readers = run_hammer(HammerConfig {
        url: format!("http://{addr}"),
        repo: "hammer".to_string(),
        tokens: vec![reader],
        agents: 4,
        duration: Duration::ZERO,
        max_iterations: Some(1),
        mode: HammerMode::FastOnly,
        ..HammerConfig::default()
    })
    .await;
    assert!(readers.passed(), "{}", readers.render_scorecard());
    assert!(readers.fast_ops >= 12, "{}", readers.render_scorecard());

    // The same commit workload with an impossible commit-latency budget FAILs on the
    // regression threshold alone.
    let breach = run_hammer(HammerConfig {
        url: format!("http://{addr}"),
        repo: "hammer".to_string(),
        tokens: vec![writer],
        agents: 2,
        duration: Duration::ZERO,
        max_iterations: Some(1),
        mode: HammerMode::CommitStorm,
        conflict_pct: 0,
        request_timeout: Duration::from_mins(2),
        max_commit_p95_ms: Some(0.0),
        ..HammerConfig::default()
    })
    .await;
    let card = breach.render_scorecard();
    assert!(breach.commits_landed >= 1, "{card}");
    assert_eq!(breach.invariant_violations(), 0, "{card}");
    assert!(!breach.thresholds_passed() && !breach.passed(), "{card}");
    assert!(card.contains("BREACH"), "{card}");
    assert_eq!(breach.to_json()["verdict"], "FAIL");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A real in-process `sace-server` (registry + `adapters` + full router) serving `repo`,
/// imported from `<dir>/src/hammer`, on an ephemeral port: `(address, admin, reader)`.
async fn serve_repo(
    dir: &Path,
    repo: &str,
    adapters: Vec<(String, Vec<String>)>,
) -> (std::net::SocketAddr, String, String) {
    let root = dir.join("src").join("hammer");
    let mut config = registry::RegistryConfig::new(dir.join("data"));
    config.compiler.max_workers = 2;
    let registry = registry::RepoRegistry::open(config, Arc::new(sace_sgp::SystemClock)).unwrap();
    registry
        .import_repo_with_adapters(repo, &root, "seed", adapters)
        .unwrap();
    let state = AppState::new(
        ServerConfig {
            data_dir: dir.join("data"),
            ..ServerConfig::default()
        },
        Arc::new(auth::TokenStore::new()),
        Arc::new(registry),
        Arc::new(metrics::ServerMetrics::new()),
    );
    let mint = |agent: &str, role: auth::Role| {
        state
            .auth
            .mint_token(agent, role, vec![repo.to_string()])
            .unwrap()
            .token
    };
    let writer = mint("hammer-swarm", auth::Role::Admin);
    let reader = mint("hammer-reader", auth::Role::Read);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(state.clone());
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, writer, reader)
}

/// The soak loop on TypeScript agent files (built-in Oxc adapter): mid-file creates,
/// poison, conflicts and the read-back all hold for a second language.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hammer_typescript_agents_pass_with_zero_lost_writes() {
    let has_checker = ["tsgo", "tsc"]
        .into_iter()
        .any(|bin| sace_host::resolve_program(bin, None).is_some());
    let shared_node_modules =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters/ts/node_modules");
    if !has_checker && !shared_node_modules.is_dir() {
        eprintln!(
            "skipping hammer_typescript_agents_pass_with_zero_lost_writes: neither tsgo/tsc on PATH nor {}",
            shared_node_modules.display()
        );
        return;
    }
    let dir = scratch_dir();
    let root = dir.join("src").join("hammer");
    std::fs::create_dir_all(&root).unwrap();
    if !has_checker && shared_node_modules.is_dir() {
        sace_host::link_any(&shared_node_modules, &root.join("node_modules")).unwrap();
    }
    std::fs::write(
        root.join("app.ts"),
        "export function seed(): number {\n  return 1;\n}\n",
    )
    .unwrap();
    let adapters = registry::parse_adapter_specs(&["typescript=builtin"]).unwrap();
    let (addr, writer, _reader) = serve_repo(&dir, "hammer-ts", adapters).await;
    let report = run_hammer(HammerConfig {
        url: format!("http://{addr}"),
        repo: "hammer-ts".to_string(),
        tokens: vec![writer],
        agents: 4,
        duration: Duration::from_mins(4),
        max_iterations: Some(3),
        create_branch: true,
        mode: HammerMode::Mixed,
        lang: HammerLang::TypeScript,
        poison_pct: 25,
        conflict_pct: 25,
        replay_every: 1,
        request_timeout: Duration::from_mins(2),
        ..HammerConfig::default()
    })
    .await;
    let scorecard = report.render_scorecard();
    println!("{scorecard}");
    assert!(report.passed(), "{scorecard}");
    assert!(report.commits_landed >= 1, "{scorecard}");
    assert_eq!(report.lost_writes, 0, "{scorecard}");
    assert!(report.readback_checked >= 1, "{scorecard}");
    assert_eq!(report.poison_commit_accepted, 0, "{scorecard}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn hammer_soak_measurement_helpers() {
    let status =
        "Name:\tsace-server\nVmPeak:\t  20000 kB\nVmHWM:\t  12345 kB\nVmRSS:\t   1000 kB\n";
    assert_eq!(proc_field(status, "VmHWM:"), Some(12345));
    let io = "rchar: 10\nwchar: 20\nwrite_bytes: 8192\ncancelled_write_bytes: 4096\n";
    assert_eq!(proc_field(io, "write_bytes:"), Some(8192));
    assert_eq!(proc_field(io, "missing:"), None);
    let metrics = "# HELP sace_process_rss_bytes Resident set size.\n\
                   # TYPE sace_process_rss_bytes gauge\n\
                   sace_process_rss_bytes 73400320\n";
    assert_eq!(metrics_rss(metrics), Some(73_400_320));
    assert_eq!(metrics_rss("sace_active_txs 3\n"), None);

    // A full compile lane answers an SGP backpressure error carrying retry_after_ms: retried.
    let busy = json!({
        "ok": false,
        "result": {
            "steps": [],
            "tx_alive": true,
            "error": {
                "code": "budget_full",
                "reason": "compile lane over its memory budget",
                "retry_after_ms": 2000,
            }
        }
    });
    let error = parse_sgp_reply(&busy).unwrap_err();
    assert!(
        matches!(error, HammerError::Http { status: 429, retry_after: Some(d), .. } if d.as_secs() == 2),
        "{error}"
    );
    assert_eq!(retry_delay(&error, 1).map(|d| d.as_secs()), Some(2));
    let plain = json!({
        "ok": false,
        "error": { "code": "invalid_params", "message": "bad" }
    });
    let error = parse_sgp_reply(&plain).unwrap_err();
    assert!(matches!(error, HammerError::Protocol(_)), "{error}");
    assert_eq!(retry_delay(&error, 1), None);
    for name in [
        "r.sace.db",
        "r.sace.db-wal",
        "r.sace.db-shm",
        "deps-a.sace-deps.db",
    ] {
        assert!(is_sqlite_file(Path::new(name)), "{name}");
    }
    for name in ["tokens.json", "blob.zst", "db"] {
        assert!(!is_sqlite_file(Path::new(name)), "{name}");
    }

    let mut want = ExpectedWrites::new("hammer/agent_0001.py", "hammer_a0001");
    assert!(want.accepts(None), "nothing landed: nothing to check");
    want.confirmed = Some(4);
    want.pending.insert(6);
    assert!(want.accepts(Some(4)));
    assert!(
        want.accepts(Some(6)),
        "a newer write whose answer was lost may have landed"
    );
    assert!(!want.accepts(Some(3)), "an older value is a lost write");
    assert!(!want.accepts(Some(5)), "a value never written");
    assert!(!want.accepts(None), "a vanished body is a lost write");

    let commit = LaneStats {
        count: 10,
        p50_ms: 4.0,
        p95_ms: 40.0,
        p99_ms: 90.0,
        max_ms: 120.0,
    };
    let resources = ResourceUsage {
        peak_rss_bytes: Some(300 * 1024 * 1024),
        disk_bytes_written: Some(400 * 1024),
        ..ResourceUsage::default()
    };
    let cfg = HammerConfig {
        max_commit_p95_ms: Some(50.0),
        max_rss_mb: Some(256.0),
        max_disk_kb_per_commit: Some(40.0),
        ..HammerConfig::default()
    };
    let checks = threshold_checks(&cfg, Some(&commit), &resources, 10);
    let results: Vec<(&str, &str)> = checks.iter().map(|t| (t.flag, t.result())).collect();
    assert_eq!(
        results,
        [
            ("--max-commit-p95-ms", "ok"),
            ("--max-rss-mb", "BREACH"),
            ("--max-disk-kb-per-commit", "ok"),
        ]
    );
    let unmeasured = threshold_checks(&cfg, None, &ResourceUsage::default(), 0);
    assert_eq!(unmeasured.len(), 3);
    assert!(
        unmeasured
            .iter()
            .all(|t| !t.passed() && t.result() == "FAIL (not measured)")
    );
    assert!(threshold_checks(&HammerConfig::default(), None, &resources, 1).is_empty());
    let edge = ThresholdCheck {
        flag: "--max-rss-mb",
        limit: 1.0,
        observed: Some(1.0),
    };
    assert!(edge.passed(), "the limit itself passes");
}

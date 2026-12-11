use super::*;
use crate::adapter_pin::PinReport;

fn report(language: &str, state: PinState, hint: Option<&str>) -> PinReport {
    PinReport {
        language: language.to_string(),
        command: vec![],
        state,
        hash: None,
        source: None,
        bundle: None,
        source_hash: None,
        hint: hint.map(ToString::to_string),
    }
}

fn status(tracking: Option<&str>, synced: &str, ancestor: Option<bool>) -> Value {
    json!({
        "target_ref": "main",
        "tracking_commit_id": tracking,
        "last_synced_git_sha": synced,
        "tracking_is_ancestor_of_target": ancestor,
        "target_ahead_commits": 2,
    })
}

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const OTHER: &str = "fedcba9876543210fedcba9876543210fedcba98";

#[test]
fn git_check_fails_when_main_lost_origin_main_and_warns_when_the_remote_moved() {
    let st = Ok(status(Some("c1"), SHA, Some(true)));
    let in_step = evaluate_git(
        &st,
        Some(&Ok(Some(SHA.to_string()))),
        "origin-main",
        "main",
        "r",
    );
    assert_eq!(in_step.status, CheckStatus::Ok, "{in_step:?}");
    let moved = evaluate_git(
        &st,
        Some(&Ok(Some(OTHER.to_string()))),
        "origin-main",
        "main",
        "r",
    );
    assert_eq!(moved.status, CheckStatus::Warn);
    assert!(moved.hint.unwrap().contains("git pull"));
    let unreachable = evaluate_git(&st, Some(&Err("dns".into())), "origin-main", "main", "r");
    assert_eq!(unreachable.status, CheckStatus::Warn);
    assert_eq!(
        evaluate_git(&st, None, "origin-main", "main", "r").status,
        CheckStatus::Ok
    );

    let diverged = evaluate_git(
        &Ok(status(Some("c1"), SHA, Some(false))),
        None,
        "origin-main",
        "main",
        "r",
    );
    assert_eq!(diverged.status, CheckStatus::Fail);
    assert!(diverged.hint.unwrap().contains("merge_branches"));
    let never_synced = Ok(status(None, "", None));
    assert_eq!(
        evaluate_git(&never_synced, Some(&Ok(None)), "origin-main", "main", "r").status,
        CheckStatus::Fail,
        "a Git checkout that was never pulled"
    );
    assert_eq!(
        evaluate_git(&never_synced, None, "origin-main", "main", "r").status,
        CheckStatus::Skip,
        "a repo not bridged to Git"
    );
    let refused = evaluate_git(&Err("404".into()), None, "origin-main", "main", "r");
    assert_eq!(refused.status, CheckStatus::Fail);
}

#[test]
fn repo_root_check_requires_the_last_pulled_commit_and_flags_host_edits() {
    let at = |head: &str, dirty: &[&str]| RepoRootState::Checkout {
        head: head.to_string(),
        dirty: dirty.iter().map(ToString::to_string).collect(),
    };
    assert_eq!(
        evaluate_repo_root(&at(SHA, &[]), Some(SHA), "r").status,
        CheckStatus::Ok
    );
    let stale = evaluate_repo_root(&at(OTHER, &[]), Some(SHA), "r");
    assert_eq!(stale.status, CheckStatus::Fail);
    assert!(stale.hint.unwrap().contains("git pull"));
    assert_eq!(
        evaluate_repo_root(&at(SHA, &["M src/a.rs"]), Some(SHA), "r").status,
        CheckStatus::Warn
    );
    assert_eq!(
        evaluate_repo_root(&RepoRootState::Missing("/x".into()), Some(SHA), "r").status,
        CheckStatus::Fail
    );
    assert_eq!(
        evaluate_repo_root(&at(SHA, &[]), None, "r").status,
        CheckStatus::Warn
    );
}

#[test]
fn adapters_check_fails_on_a_broken_pin_or_probe_and_warns_on_drift() {
    let healthy = [
        report("sql", PinState::Builtin, None),
        report("ts", PinState::Pinned, None),
    ];
    assert_eq!(evaluate_adapters(&healthy, Ok(())).status, CheckStatus::Ok);
    let drift = [report(
        "ts",
        PinState::SourceChanged,
        Some("promote with repo pin"),
    )];
    let warn = evaluate_adapters(&drift, Ok(()));
    assert_eq!(warn.status, CheckStatus::Warn);
    assert_eq!(warn.hint.as_deref(), Some("promote with repo pin"));
    let unpinned = [report("ts", PinState::Unpinned, Some("pin it"))];
    assert_eq!(
        evaluate_adapters(&unpinned, Ok(())).status,
        CheckStatus::Warn
    );
    let missing = [report("ts", PinState::PinMissing, Some("re-pin"))];
    assert_eq!(
        evaluate_adapters(&missing, Ok(())).status,
        CheckStatus::Fail
    );
    let dead = evaluate_adapters(&healthy, Err("failed its startup probe".into()));
    assert_eq!(dead.status, CheckStatus::Fail);
    assert!(dead.detail.contains("startup probe"));
}

#[test]
fn evaluate_role_enforces_minimum_role() {
    assert_eq!(
        evaluate_role(Role::Commit, Role::Commit, "r").status,
        CheckStatus::Ok
    );
    let low = evaluate_role(Role::Read, Role::Commit, "r");
    assert_eq!(low.status, CheckStatus::Fail);
    assert!(low.hint.unwrap().contains("--role commit"));
}

#[test]
fn path_headroom_fails_warns_or_passes_on_windows_without_long_paths() {
    // Issue #282: a ~273-char projected path failed with false missing-file errors.
    let prefix = Path::new(
        r"C:\Users\someone\AppData\Local\Temp\sace-test-target\0123456789abcdef-p12345\workspace-worth-pool-1-p12345-slot-0",
    );
    let prefix_len = prefix.to_string_lossy().chars().count();
    let rel_for = |headroom: usize| {
        let len = 260 - headroom - prefix_len - 1;
        ("x".repeat(len), len)
    };
    for (headroom, long_paths, want) in [
        (0, Some(false), CheckStatus::Fail),
        (15, None, CheckStatus::Fail),
        (16, Some(false), CheckStatus::Warn),
        (39, Some(false), CheckStatus::Warn),
        (40, Some(false), CheckStatus::Ok),
        (0, Some(true), CheckStatus::Ok),
    ] {
        let (rel, len) = rel_for(headroom);
        let check = evaluate_path_headroom(prefix, Some((&rel, len)), long_paths, true);
        assert_eq!(check.name, "path_headroom");
        assert_eq!(check.status, want, "headroom {headroom}: {check:?}");
        if want == CheckStatus::Ok {
            assert!(check.hint.is_none(), "{check:?}");
        } else {
            let hint = check.hint.unwrap();
            assert!(hint.contains("SACE_SCRATCH_ROOT"), "{hint}");
            assert!(hint.contains("LongPathsEnabled"), "{hint}");
        }
    }
    // Over the limit outright.
    let check = evaluate_path_headroom(prefix, Some(("a/b.py", 300)), Some(false), true);
    assert_eq!(check.status, CheckStatus::Fail);
    assert!(check.detail.contains("only 0 of 260"), "{}", check.detail);
    // A short scratch root restores the headroom for the same repo path.
    let (rel, len) = rel_for(10);
    let short = Path::new(r"C:\.sace\t\sace-t\01234567-p12345\w-89abcdef-p12345-s0");
    let check = evaluate_path_headroom(short, Some((&rel, len)), Some(false), true);
    assert_eq!(check.status, CheckStatus::Ok, "{check:?}");
}

#[test]
fn path_headroom_only_reports_off_windows_and_without_files() {
    let prefix = Path::new("/tmp/sace-t/01234567-p1/w-89abcdef-p1-s0");
    let long = "d/".repeat(200);
    let check = evaluate_path_headroom(prefix, Some((&long, 400)), None, false);
    assert_eq!(check.status, CheckStatus::Ok);
    assert!(
        check.detail.contains("no 260-char MAX_PATH limit"),
        "{}",
        check.detail
    );
    let check = evaluate_path_headroom(prefix, None, None, true);
    assert_eq!(check.status, CheckStatus::Ok, "{check:?}");
    assert!(check.detail.contains("no repo file could be listed"));
}

#[test]
fn long_paths_registry_value_is_parsed() {
    let on = "\r\nHKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Control\\FileSystem\r\n    LongPathsEnabled    REG_DWORD    0x1\r\n\r\n";
    assert_eq!(parse_long_paths_enabled(on), Some(true));
    let off = "    LongPathsEnabled    REG_DWORD    0x0\n";
    assert_eq!(parse_long_paths_enabled(off), Some(false));
    assert_eq!(parse_long_paths_enabled("ERROR: not found"), None);
    assert_eq!(
        parse_long_paths_enabled("LongPathsEnabled REG_DWORD zz"),
        None
    );
}

#[test]
fn projected_scratch_prefix_is_the_compact_slot_workspace_outside_the_repo() {
    let root = Path::new("/work/some/deep/repo");
    let prefix = projected_scratch_prefix(root, "repo-with-a-long-identifier");
    assert!(!prefix.starts_with(root), "{}", prefix.display());
    let name = prefix.file_name().and_then(|n| n.to_str()).unwrap();
    assert_eq!(
        sace_sgp::scratch_gc::parse_slot_workspace_pid(name),
        Some(std::process::id()),
        "{name}"
    );
    assert!(!name.contains("repo-with"), "{name}");
}

#[test]
fn report_fails_only_on_a_failed_check_and_renders_one_line_per_check_with_hints() {
    let mut report = DoctorReport {
        repo: "r".to_string(),
        checks: vec![
            Check::ok("server", "up"),
            Check::warn("git", "remote moved").hint("pull"),
            Check::skip("run_tests", "disabled"),
        ],
    };
    assert!(report.ok());
    assert_eq!(report.to_json()["ok"], json!(true));
    report
        .checks
        .push(Check::fail("repo_root", "stale").hint("git pull"));
    assert!(!report.ok());
    let json = report.to_json();
    assert_eq!(json["ok"], json!(false));
    assert_eq!(json["checks"][3]["status"], json!("fail"));
    assert_eq!(json["checks"][3]["hint"], json!("git pull"));
    assert!(json["checks"][0].get("hint").is_none());
    let text = report.render_text();
    assert!(text.lines().next().unwrap().starts_with("ok   server"));
    assert!(text.contains("FAIL repo_root"));
    assert!(text.contains("fix: git pull"));
    assert!(text.trim_end().ends_with("1 check(s) failed for `r`"));
}

#[test]
fn test_suites_check_lists_suites_and_warns_on_missing_runners_or_none() {
    let suite = |name: &str, command: &[&str]| sace_sgp::repo_config::ResolvedSuite {
        name: name.to_owned(),
        matches: Vec::new(),
        runner: None,
        narrow: None,
        command: command.iter().map(|word| (*word).to_owned()).collect(),
        cwd: None,
        env: Vec::new(),
        cacheable: true,
        timeout_secs: None,
    };
    let none = evaluate_test_suites(&[], false);
    assert_eq!(none.status, CheckStatus::Warn);
    assert!(none.detail.contains("no test runner detected"), "{none:?}");

    let rust = suite("rust", &["cargo", "nextest", "run", "--workspace"]);
    let vitest = suite("vitest", &["pnpm", "exec", "vitest", "run"]);
    let all = evaluate_test_suites(&[(rust.clone(), true), (vitest.clone(), true)], false);
    assert_eq!(all.status, CheckStatus::Ok, "{all:?}");
    assert!(
        all.detail.starts_with(
            "2 suite(s) auto-detected: rust (`cargo nextest run --workspace`), vitest"
        ),
        "{all:?}"
    );

    let declared = evaluate_test_suites(&[(rust.clone(), true)], true);
    assert!(
        declared.detail.contains("declared in sace.toml"),
        "{declared:?}"
    );

    let missing = evaluate_test_suites(&[(rust, true), (vitest, false)], false);
    assert_eq!(missing.status, CheckStatus::Warn);
    assert!(
        missing
            .detail
            .ends_with("not installed: vitest needs `pnpm`"),
        "{missing:?}"
    );
    assert!(missing.hint.is_some());
}

#[test]
fn the_repos_own_declared_suites_win_over_detection() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .unwrap();
    let config = sace_sgp::repo_config::RepoConfig::parse(
        &std::fs::read_to_string(root.join("sace.toml")).unwrap(),
    )
    .unwrap();
    let suites = sace_sgp::runner_impact::discover_test_suites(root, Some(&config));
    assert_eq!(
        suites.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
        config.tests.keys().map(String::as_str).collect::<Vec<_>>(),
        "explicit [tests.*] win over detection"
    );
}

#[test]
fn run_with_timeout_kills_a_hung_command() {
    let (program, args): (&str, &[&str]) = if cfg!(windows) {
        (
            "powershell",
            &["-NoProfile", "-Command", "Start-Sleep -Seconds 30"],
        )
    } else {
        ("sleep", &["30"])
    };
    let mut cmd = sace_host::command(program);
    cmd.args(args);
    let err = run_with_timeout(cmd, Duration::from_millis(300)).unwrap_err();
    assert!(err.contains("timed out"), "{err}");
}

#[test]
fn diagnostics_check_summarizes_healthy_and_warns_on_degraded() {
    let healthy = evaluate_diagnostics(&Ok(json!({
        "ok": true,
        "status": "healthy",
        "process": { "rss_mb": 48 },
        "memory": {
            "host_available_mb": 4096,
            "cgroup_working_set_mb": 512,
            "pressure_level": "green",
            "budget_used_mb": 128,
            "budget_effective_mb": 2048,
        },
        "queues": { "compile_queue_depth": 0, "active_txs": 2 },
        "repos": {
            "total": 1,
            "healthy": 1,
            "degraded": 0,
            "degraded_adapters": [],
            "failed_syncs": [],
        },
    })));
    assert_eq!(healthy.name, "diagnostics");
    assert_eq!(healthy.status, CheckStatus::Ok);
    assert!(healthy.detail.contains("rss 48 MiB"), "{}", healthy.detail);
    assert!(
        healthy.detail.contains("cgroup ws 512 MiB"),
        "{}",
        healthy.detail
    );
    assert!(
        healthy.detail.contains("pressure green"),
        "{}",
        healthy.detail
    );
    assert!(
        healthy.detail.contains("active txs 2"),
        "{}",
        healthy.detail
    );

    let degraded = evaluate_diagnostics(&Ok(json!({
        "ok": true,
        "status": "degraded",
        "process": { "rss_mb": null },
        "memory": {
            "host_available_mb": 512,
            "pressure_level": "red",
            "budget_used_mb": 0,
            "budget_effective_mb": 0,
        },
        "queues": { "compile_queue_depth": 3, "active_txs": 1 },
        "repos": {
            "total": 1,
            "healthy": 0,
            "degraded": 1,
            "degraded_adapters": [{"repo_id": "a", "language": "ts", "health": "restarting"}],
            "failed_syncs": [{"repo_id": "a", "error": "timeout"}],
        },
    })));
    assert_eq!(degraded.status, CheckStatus::Warn);
    assert!(
        degraded.detail.contains("1 degraded adapter(s)"),
        "{}",
        degraded.detail
    );
    assert!(
        degraded.detail.contains("1 failed sync(s)"),
        "{}",
        degraded.detail
    );
    assert!(degraded.hint.is_some());

    let err = evaluate_diagnostics(&Err("404 not found".to_owned()));
    assert_eq!(err.status, CheckStatus::Warn);
    assert!(err.hint.is_some());
}

#[tokio::test]
async fn check_server_reports_tls13_and_pq_kx_group_over_https() {
    use axum::{Router, routing::get};
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;

    let ca_key = KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);

    let leaf_key = KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let leaf_cert = CertificateParams::new(vec!["localhost".to_owned()])
        .unwrap()
        .signed_by(&leaf_key, &issuer)
        .unwrap();

    let scratch = sace_host::ScratchDir::new("sace-doctor-tls").unwrap();
    let ca_pem = scratch.path().join("ca.pem");
    let cert_pem = scratch.path().join("server.pem");
    let key_pem = scratch.path().join("server.key");
    std::fs::write(&ca_pem, ca_cert.pem()).unwrap();
    std::fs::write(&cert_pem, leaf_cert.pem()).unwrap();
    std::fs::write(&key_pem, leaf_key.serialize_pem()).unwrap();

    let server_tls = crate::tls::load_server_config(&crate::tls::TlsConfig {
        cert_pem,
        key_pem,
        client_ca_pem: None,
        require_pq: false,
    })
    .unwrap();
    let app = Router::new()
        .route("/healthz", get(|| async { r#"{"ok":true}"# }))
        .route(
            "/readyz",
            get(|| async { r#"{"ok":true,"repo_count":1,"token_count":2}"# }),
        );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = oneshot::channel::<()>();
    let handle = tokio::spawn(crate::tls::serve_https(listener, server_tls, app, async {
        let _ = rx.await;
    }));

    let http = HttpClientConfig {
        endpoint_url: format!("https://localhost:{port}"),
        bearer_token: "sace_test_token".to_owned(),
        ca_pem: Some(ca_pem),
        max_retries: 0,
    };
    let check = check_server(&http, Duration::from_secs(5)).await;
    assert_eq!(check.status, CheckStatus::Ok, "{check:?}");
    assert!(
        check.detail.contains("TLSv1.3 / X25519MLKEM768"),
        "doctor server check must report negotiated TLS 1.3 + X25519MLKEM768: {}",
        check.detail
    );
    assert!(
        check.detail.contains("1 repo(s), 2 token(s)"),
        "{}",
        check.detail
    );

    let _ = tx.send(());
    handle.await.unwrap().unwrap();
}

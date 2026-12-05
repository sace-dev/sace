//! `sace-server doctor --runtime` (#141) against a real running server: the real binary spawns a
//! fresh real `sace-server proxy`, and its exit code and `--json` report are the contract agents
//! gate on.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test helper"
)]

use sace_server::{AppState, ServerConfig, auth, build_router, metrics, registry, tls};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace-doctor-e2e-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(root: &Path, args: &[&str]) {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(root)
        .args([
            "-c",
            "user.name=doctor",
            "-c",
            "user.email=doctor@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// A clean one-commit Git checkout.
fn git_checkout(root: &Path) {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(root.join("notes.txt"), "hello\n").unwrap();
    git(root, &["init", "-q"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "seed"]);
}

struct Server {
    url: String,
    data: PathBuf,
    root: PathBuf,
    state: AppState,
}

/// Boot the full router over plain HTTP with repo `live` imported from a Git checkout (so the
/// import seeds `origin-main` and the Git cursor exactly like `repo register --import`).
async fn boot(tag: &str) -> Server {
    let dir = scratch_dir(tag);
    let data = dir.join("data");
    let root = dir.join("checkout");
    git_checkout(&root);
    let mut config = registry::RegistryConfig::new(&data);
    config.compiler.max_workers = 1;
    let registry = registry::RepoRegistry::open(config, Arc::new(sace_mcp::SystemClock)).unwrap();
    registry
        .import_repo_with_adapters(
            "live",
            &root,
            "seed",
            vec![("text".to_string(), vec!["builtin".to_string()])],
        )
        .unwrap();
    let state = AppState::new(
        ServerConfig {
            data_dir: data.clone(),
            ..ServerConfig::default()
        },
        Arc::new(auth::TokenStore::new()),
        Arc::new(registry),
        Arc::new(metrics::ServerMetrics::new()),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(state.clone());
    tokio::spawn(async move {
        tls::serve_http(listener, app, std::future::pending::<()>())
            .await
            .unwrap();
    });
    Server {
        url: format!("http://{addr}"),
        data,
        root,
        state,
    }
}

impl Server {
    fn token(&self, role: auth::Role) -> String {
        self.state
            .auth
            .mint_token("doctor", role, vec!["live".to_string()])
            .unwrap()
            .token
    }
}

/// Run the real binary's `doctor --runtime --json`; returns (exit code, report).
async fn doctor(url: &str, token: &str, extra: &[&str]) -> (i32, Value) {
    let mut args: Vec<String> = [
        "doctor",
        "--runtime",
        "--json",
        "--repo",
        "live",
        "--url",
        url,
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    args.extend(extra.iter().map(ToString::to_string));
    let token = token.to_string();
    let out = tokio::task::spawn_blocking(move || {
        sace_host::command(env!("CARGO_BIN_EXE_sace-server"))
            .args(&args)
            .env("SACE_TOKEN", token)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not JSON ({e}): {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status.code().unwrap_or(-1), report)
}

fn status_of<'a>(report: &'a Value, name: &str) -> &'a str {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .and_then(|c| c["status"].as_str())
        .unwrap_or_else(|| panic!("no `{name}` check in {report}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn healthy_server_passes_every_runtime_check_through_a_fresh_proxy() {
    let server = boot("healthy").await;
    let token = server.token(auth::Role::Commit);
    let data = server.data.display().to_string();
    let (code, report) = doctor(
        &server.url,
        &token,
        &["--data-dir", &data, "--min-role", "commit"],
    )
    .await;
    assert_eq!(code, 0, "{report:#}");
    assert_eq!(report["ok"], Value::Bool(true));
    let names: Vec<&str> = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "server",
            "sgp",
            "token",
            "git",
            "repo_root",
            "adapters",
            "repo_config",
            "path_headroom",
            "test_suites",
            "diagnostics",
            "run_tests"
        ]
    );
    // No sace.toml in the repo: `repo_config` is `ok` (auto-detection).
    for name in [
        "server",
        "sgp",
        "token",
        "repo_root",
        "adapters",
        "repo_config",
        "path_headroom",
        "diagnostics",
        "run_tests",
    ] {
        assert_eq!(status_of(&report, name), "ok", "{name}: {report:#}");
    }
    // Issue #282: the headroom check reports the projected test-slot prefix and the repo's
    // longest path (`notes.txt` here), never a failure for a shallow repo.
    let headroom = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "path_headroom")
        .and_then(|c| c["detail"].as_str())
        .unwrap();
    assert!(headroom.contains("scratch prefix"), "{headroom}");
    assert!(headroom.contains("notes.txt"), "{headroom}");
    // The checkout has no `origin` remote to compare against: a warning, never a failure.
    assert_eq!(status_of(&report, "git"), "warn", "{report:#}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_repo_root_and_a_low_role_fail_with_a_non_zero_exit() {
    let server = boot("stale").await;
    let data = server.data.display().to_string();
    // The host checkout moves past the last pulled commit.
    std::fs::write(server.root.join("notes.txt"), "moved\n").unwrap();
    git(&server.root, &["commit", "-q", "-am", "local move"]);
    let reader = server.token(auth::Role::Read);
    let (code, report) = doctor(
        &server.url,
        &reader,
        &["--data-dir", &data, "--min-role", "commit"],
    )
    .await;
    assert_eq!(code, 1, "{report:#}");
    assert_eq!(report["ok"], Value::Bool(false));
    assert_eq!(status_of(&report, "repo_root"), "fail");
    assert_eq!(status_of(&report, "token"), "fail");
    assert_eq!(
        status_of(&report, "run_tests"),
        "skip",
        "a read token cannot run tests"
    );
    let hints: Vec<&str> = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["status"] == "fail")
        .map(|c| c["hint"].as_str().unwrap_or(""))
        .collect();
    assert!(
        hints.iter().all(|h| !h.is_empty()),
        "every failure carries a fix hint: {report:#}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unreachable_server_or_revoked_token_fails_fast() {
    let server = boot("down").await;
    let token = server.token(auth::Role::Commit);
    // Bind-then-drop: a port nothing listens on.
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    let (code, report) = doctor(&dead, &token, &["--timeout-ms", "5000"]).await;
    assert_eq!(code, 1, "{report:#}");
    assert_eq!(status_of(&report, "server"), "fail");
    assert_eq!(status_of(&report, "sgp"), "skip");

    // The server refuses these before it can attribute the request (`"id": null` replies):
    // the doctor reports the refusal itself, never a timeout waiting for a reply.
    let other_repo = server
        .state
        .auth
        .mint_token("elsewhere", auth::Role::Commit, vec!["other".to_string()])
        .unwrap()
        .token;
    for bad_token in ["not-a-token", other_repo.as_str()] {
        let (code, report) = doctor(&server.url, bad_token, &["--timeout-ms", "20000"]).await;
        assert_eq!(code, 1, "{report:#}");
        assert_eq!(status_of(&report, "server"), "ok");
        assert_eq!(status_of(&report, "sgp"), "fail", "{report:#}");
        let detail = report["checks"][1]["detail"].as_str().unwrap();
        assert!(
            !detail.contains("no reply"),
            "refusal, not timeout: {detail}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_tests_timeout_flag_is_accepted_and_rejects_zero() {
    let server = boot("run-tests-timeout").await;
    let token = server.token(auth::Role::Commit);

    // Explicit positive --run-tests-timeout-ms passes through cleanly.
    let (code, report) = doctor(&server.url, &token, &["--run-tests-timeout-ms", "60000"]).await;
    assert_eq!(code, 0, "{report:#}");
    assert_eq!(status_of(&report, "run_tests"), "ok", "{report:#}");

    // Zero is rejected at CLI validation before any network call.
    let url = server.url.clone();
    let out = tokio::task::spawn_blocking(move || {
        sace_host::command(env!("CARGO_BIN_EXE_sace-server"))
            .args([
                "doctor",
                "--runtime",
                "--repo",
                "live",
                "--url",
                &url,
                "--run-tests-timeout-ms",
                "0",
            ])
            .env("SACE_TOKEN", token)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--run-tests-timeout-ms must be greater than zero"),
        "{stderr}"
    );
}

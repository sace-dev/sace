use serde_json::Value;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicU64, Ordering};

type TestResult<T> = Result<T, Box<dyn std::error::Error>>;

struct Fixture {
    root: PathBuf,
    bind: String,
    share_port: String,
}

impl Fixture {
    fn new() -> TestResult<Self> {
        static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);
        let id = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("sace-cli-{}-{id}", std::process::id()));
        let local = TcpListener::bind("127.0.0.1:0")?;
        let shared = TcpListener::bind("127.0.0.1:0")?;
        let bind = local.local_addr()?.to_string();
        let share_port = shared.local_addr()?.port().to_string();
        fs::create_dir_all(&root)?;
        Ok(Self {
            root,
            bind,
            share_port,
        })
    }

    fn cli_output(&self, root: &Path, home: &str, args: &[&str]) -> TestResult<Output> {
        // File-backed capture lets us wait for the CLI without waiting for pipe EOF
        // from a background process that outlives it.
        let stdout_path = self.root.join("cli.stdout");
        let stderr_path = self.root.join("cli.stderr");
        let mut command = sace_host::command(env!("CARGO_BIN_EXE_sace"));
        command
            .current_dir(root)
            .env("SACE_HOME", self.root.join(home))
            .env("SACE_LOCAL_BIND", &self.bind)
            .env("SACE_SHARE_PORT", &self.share_port)
            .env_remove("SACE_TELEMETRY")
            .env_remove("SACE_TELEMETRY_PATH")
            .args(args)
            .stdout(fs::File::create(&stdout_path)?)
            .stderr(fs::File::create(&stderr_path)?);
        let exit = sace_host::spawn_bounded(&mut command, std::time::Duration::from_mins(2))?;
        if exit.timed_out {
            let subcommand = args.first().copied().unwrap_or_default();
            return Err(format!("sace {subcommand} timed out").into());
        }
        Ok(Output {
            status: exit.status,
            stdout: fs::read(stdout_path)?,
            stderr: fs::read(stderr_path)?,
        })
    }

    fn cli(&self, root: &Path, home: &str, args: &[&str]) -> TestResult<String> {
        checked(self.cli_output(root, home, args)?)
    }

    fn repo(&self, name: &str) -> TestResult<PathBuf> {
        let path = self.root.join(name);
        fs::create_dir_all(&path)?;
        git(&path, &["init", "-b", "main"])?;
        fs::write(path.join("README.md"), "# Original readme\n")?;
        git(&path, &["add", "--all"])?;
        git(
            &path,
            &[
                "-c",
                "user.name=SACE Test",
                "-c",
                "user.email=sace@example.invalid",
                "commit",
                "-m",
                "fixture",
            ],
        )?;
        Ok(path)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        use sace_server::upgrade::SERVE_STATE_FILE;
        use std::time::Duration;

        let owner = self.root.join("owner");
        let state = owner.join("data").join(SERVE_STATE_FILE);
        if state.is_file() {
            let _ = self.cli(&self.root, "owner", &["down"]);
            if state.is_file() {
                // The daemon also watches this file when its HTTP endpoint is unresponsive.
                let _ = fs::write(owner.join("stop"), b"stop");
                for _ in 0..50 {
                    if !state.is_file() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
        if state.is_file() {
            eprintln!("SACE test daemon did not shut down in {}", owner.display());
        } else {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

fn checked(output: Output) -> TestResult<String> {
    if output.status.success() {
        Ok(String::from_utf8(output.stdout)?)
    } else {
        Err(format!(
            "command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into())
    }
}

fn git(root: &Path, args: &[&str]) -> TestResult<String> {
    checked(
        sace_host::command("git")
            .current_dir(root)
            .args(args)
            .output()?,
    )
}

#[test]
fn up_adds_a_second_repo_live_and_wires_the_project() -> TestResult<()> {
    let fixture = Fixture::new()?;
    let alpha = fixture.repo("alpha")?;
    let beta = fixture.repo("beta")?;
    fs::write(alpha.join("AGENTS.md"), "# Existing project rules\n")?;
    let onboarded = fixture.cli(&alpha, "owner", &["init", "--json"])?;
    assert_eq!(
        serde_json::from_str::<Value>(&onboarded)?["repo_id"],
        "alpha"
    );
    fixture.cli(&alpha, "owner", &["connect"])?;
    assert!(alpha.join("AGENTS.md").is_file());
    let status = fixture.cli(&alpha, "owner", &["status", "--json"])?;
    assert_eq!(serde_json::from_str::<Value>(&status)?["count"], 1);
    let remote = beta
        .to_string_lossy()
        .replace('\\', "/")
        .replace('%', "%25")
        .replace(' ', "%20");
    let beta_url = if remote.starts_with('/') {
        format!("file://{remote}")
    } else {
        format!("file:///{remote}")
    };
    fixture.cli(&alpha, "owner", &["up", &beta_url])?;
    fixture.cli(&alpha, "owner", &["up"])?;
    let status = fixture.cli(&alpha, "owner", &["status"])?;
    assert_eq!(serde_json::from_str::<Value>(&status)?["count"], 2);
    let export = fixture.cli(&alpha, "owner", &["pr", "--repo", "beta", "--dry-run"])?;
    let export: Value = serde_json::from_str(&export)?;
    assert_eq!(export["report"]["dry_run"], true);
    assert_eq!(export["report"]["pushed"], false);
    let log = fs::read_to_string(fixture.root.join("owner/daemon.log"))?;
    assert_eq!(log.matches("listening on").count(), 1);
    assert!(alpha.join("CLAUDE.md").is_file());
    let rules = fs::read_to_string(alpha.join("AGENTS.md"))?;
    assert!(rules.contains("Existing project rules"));
    assert_eq!(rules.matches("<!-- sace:begin -->").count(), 1);
    Ok(())
}

#[test]
fn share_join_verifies_the_server_and_writes_a_project_connection() -> TestResult<()> {
    let fixture = Fixture::new()?;
    let workspace = fixture.repo("alpha")?;
    let invitee = fixture.root.join("invitee");
    fs::create_dir_all(&invitee)?;
    fixture.cli(&workspace, "owner", &["up"])?;
    let reply = fixture.cli(&workspace, "owner", &["share", "--host", "127.0.0.1"])?;
    let invite = reply
        .trim()
        .strip_prefix("sace join \"")
        .and_then(|value| value.strip_suffix('"'))
        .ok_or("share did not print one join command")?;
    let (uri, _) = invite
        .rsplit_once("fp=")
        .ok_or("invite missing fingerprint")?;
    let wrong = format!("{uri}{}", "0".repeat(64));
    assert!(fixture.cli(&invitee, "peer", &["join", &wrong]).is_err());
    assert!(!fixture.root.join("peer/remotes.toml").exists());
    fixture.cli(&invitee, "peer", &["join", invite])?;
    if TcpListener::bind("[::1]:0").is_ok() {
        let ipv6 = fixture.cli(&workspace, "owner", &["share", "--host", "::1"])?;
        let ipv6_invite = ipv6
            .trim()
            .strip_prefix("sace join \"")
            .and_then(|value| value.strip_suffix('"'))
            .ok_or("share did not print an IPv6 join command")?;
        fixture.cli(&invitee, "peer", &["join", ipv6_invite])?;
    }
    let stored = fixture.root.join("peer/remotes.toml");
    assert!(stored.is_file());
    assert!(invitee.join("AGENTS.md").is_file());
    assert!(!fs::read_to_string(invitee.join("AGENTS.md"))?.contains("sace_tok_"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&stored)?.permissions().mode() & 0o777, 0o600);
    }
    Ok(())
}

#[test]
fn doctor_detects_language_and_project_manifest() -> TestResult<()> {
    let fixture = Fixture::new()?;
    let checkout = fixture.repo("polyglot")?;
    fs::create_dir_all(checkout.join("packages/site"))?;
    fs::write(checkout.join("packages/site/package.json"), "{}")?;
    fs::write(
        checkout.join("packages/site/index.ts"),
        "export const answer = 42;",
    )?;
    git(&checkout, &["add", "--all"])?;
    let result = fixture.cli(&checkout, "owner", &["doctor", "--json"])?;
    let result: Value = serde_json::from_str(&result)?;
    assert_eq!(
        result["project"]["project_roots"],
        serde_json::json!(["packages/site"])
    );
    let adapters = result["project"]["adapters"]
        .as_array()
        .expect("project adapters array");
    assert!(
        adapters.iter().any(|entry| entry == "typescript=builtin"),
        "expected typescript=builtin in adapters: {result}"
    );
    assert_eq!(
        result["project"]["missing_adapters"],
        serde_json::json!([]),
        "expected no missing adapters for built-in TypeScript: {result}"
    );
    assert_eq!(result["daemon_live"], false);
    Ok(())
}

#[tokio::test]
async fn stats_summarizes_private_sgp_telemetry() -> TestResult<()> {
    use sace_server::http_client::{HttpClient, HttpClientConfig};
    use serde_json::json;
    use std::time::Duration;

    let fixture = Fixture::new()?;
    let repo = fixture.repo("alpha")?;
    let empty = fixture.cli(&repo, "owner", &["stats", "--json"])?;
    assert_eq!(serde_json::from_str::<Value>(&empty)?["total_calls"], 0);

    fixture.cli(&repo, "owner", &["up"])?;
    let token = fs::read_to_string(fixture.root.join("owner/local-admin.token"))?;
    let client = HttpClient::new(&HttpClientConfig {
        endpoint_url: format!("http://{}/v1/repos/alpha/sgp", fixture.bind),
        bearer_token: token.clone(),
        ca_pem: None,
        max_retries: 0,
    })?;
    let session = "telemetry-test-session";
    let source = "# Original readme";
    let (_s1, _h1, reply1) = client
        .post_sgp(
            &json!({
                "tx": { "ref": "main" },
                "steps": [{ "op": "read", "scope": "file", "path": "README.md", "bodies": true }]
            }),
            Some(session),
            None,
            Some("telemetry-test"),
        )
        .await?;
    assert!(reply1.to_string().contains(source));
    let (_s2, _h2, reply2) = client
        .post_sgp(
            &json!({
                "tx": { "ref": &token },
                "steps": [{ "op": "read", "target": &token }]
            }),
            Some(session),
            None,
            Some("telemetry-test"),
        )
        .await?;
    assert_eq!(reply2["ok"], false);

    let path = fixture.root.join("owner/data/agent-metrics.jsonl");
    let log = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(log) = fs::read_to_string(&path)
                && log.lines().count() == 2
                && log.ends_with('\n')
            {
                break log;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    assert!(!log.contains(token.trim()));
    assert!(!log.contains(session));
    assert!(!log.contains(source));
    let events: Vec<Value> = log
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<_>>()?;
    assert_eq!(events[0]["tool"], "sgp");
    assert_eq!(events[0]["agent_id"], "sace-local");
    assert_eq!(events[0]["branch"], "main");
    assert_eq!(events[0]["ok"], true);
    assert_eq!(events[1]["tool"], "sgp");
    assert_eq!(events[1]["ok"], false);
    assert_eq!(events[0]["session_id"], events[1]["session_id"]);
    assert_ne!(events[0]["session_id"], "");
    let response_bytes = events
        .iter()
        .map(|event| event["response_bytes"].as_u64().unwrap_or_default())
        .sum::<u64>();
    assert!(response_bytes > 0);

    fixture.cli(&repo, "owner", &["down"])?;
    let report = fixture.cli(
        &repo,
        "owner",
        &[
            "stats",
            "--since",
            "24h",
            "--repo",
            "alpha",
            "--agent",
            "sace-local",
            "--json",
        ],
    )?;
    let report: Value = serde_json::from_str(&report)?;
    assert_eq!(report["total_calls"], 2);
    assert_eq!(report["ok_calls"], 1);
    assert_eq!(report["failed_calls"], 1);
    assert_eq!(report["total_response_bytes"], response_bytes);
    assert_eq!(report["tools"]["sgp"]["failures"], 1);
    Ok(())
}

#[cfg(feature = "experimental-ui")]
#[tokio::test]
async fn ui_command_mints_read_only_token_and_authenticates_status_only() -> TestResult<()> {
    use sace_server::http_client::{HttpClient, HttpClientConfig};
    use serde_json::json;

    let fixture = Fixture::new()?;
    let repo = fixture.repo("alpha")?;
    fixture.cli(&repo, "owner", &["up"])?;

    let raw = fixture.cli(&repo, "owner", &["ui", "--no-open", "--json"])?;
    let payload: Value = serde_json::from_str(&raw)?;
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["authenticated"], true);
    assert_eq!(payload["role"], "read");
    assert_eq!(payload["opened"], false);
    assert_eq!(payload["copied"], false);
    let token = payload["token"]
        .as_str()
        .ok_or("sace ui --json must return token")?
        .to_owned();
    let expected_prefix = format!("http://{}/ui#token=", fixture.bind);
    let url = payload["url"].as_str().ok_or("missing url")?;
    assert!(
        url.starts_with(&expected_prefix),
        "expected {expected_prefix}..., got {url}"
    );

    // Alias `sace dashboard` reuses the exact cached read-only token.
    let alias_raw = fixture.cli(&repo, "owner", &["dashboard", "--no-open", "--json"])?;
    let alias_payload: Value = serde_json::from_str(&alias_raw)?;
    assert_eq!(alias_payload["token"], token);
    assert_eq!(alias_payload["token_source"], "cached_read_token");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let cache = fixture.root.join("owner/ui-read.token");
        assert_eq!(fs::metadata(&cache)?.permissions().mode() & 0o777, 0o600);
    }

    // Minted token is NOT the local admin token.
    let admin = fs::read_to_string(fixture.root.join("owner/local-admin.token"))?;
    assert_ne!(token, admin.trim());

    // Live server accepts the minted Role::Read token on GET /v1/status (200 OK).
    let client = HttpClient::try_from(HttpClientConfig {
        endpoint_url: format!("http://{}/v1/status", fixture.bind),
        bearer_token: token.clone(),
        ca_pem: None,
        max_retries: 0,
    })?;
    let (status_code, status_body) = client.request_json("/v1/status", None).await?;
    assert_eq!(status_code, http::StatusCode::OK);
    assert_eq!(status_body["ok"], true);

    // Live server rejects the Role::Read token on write/admin endpoints (403 Forbidden).
    let (tx_code, _) = client
        .request_json("/v1/repos/alpha/tx", Some(&json!({})))
        .await?;
    assert_eq!(tx_code, http::StatusCode::FORBIDDEN);

    let (admin_code, _) = client
        .request_json(
            "/v1/repos",
            Some(&json!({ "repo_id": "denied", "import": false })),
        )
        .await?;
    assert_eq!(admin_code, http::StatusCode::FORBIDDEN);

    Ok(())
}

#[test]
fn status_when_disconnected_prints_friendly_error_and_exits_nonzero() -> TestResult<()> {
    let fixture = Fixture::new()?;
    let repo = fixture.repo("unconnected")?;

    // Before `sace up`: missing local-admin.token prints a friendly message, not os error 2.
    for args in [&["status"][..], &["status", "--json"][..]] {
        let output = fixture.cli_output(&repo, "owner", args)?;
        assert!(
            !output.status.success(),
            "expected non-zero exit for `sace {args:?}` when disconnected"
        );
        assert!(
            output.stdout.is_empty(),
            "expected empty stdout, got: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("not connected to SACE") && stderr.contains("sace up"),
            "expected friendly disconnected error, got: {stderr}"
        );
        assert!(
            !stderr.contains("os error 2") && !stderr.contains("No such file or directory"),
            "raw OS error leaked into stderr: {stderr}"
        );
    }

    // Start and stop the daemon so local-admin.token exists while the daemon is stopped.
    fixture.cli(&repo, "owner", &["up"])?;
    let connected = fixture.cli(&repo, "owner", &["status", "--json"])?;
    assert_eq!(serde_json::from_str::<Value>(&connected)?["count"], 1);
    fixture.cli(&repo, "owner", &["down"])?;

    let stopped = fixture.cli_output(&repo, "owner", &["status"])?;
    assert!(
        !stopped.status.success(),
        "expected non-zero exit for `sace status` after `sace down`"
    );
    let stderr = String::from_utf8_lossy(&stopped.stderr);
    assert!(
        stderr.contains("not connected to SACE") && stderr.contains("sace up"),
        "expected friendly stopped-daemon error, got: {stderr}"
    );
    assert!(
        !stderr.contains("transport:"),
        "raw transport error leaked into stderr: {stderr}"
    );
    Ok(())
}

/// Every daemon-backed subcommand that does not auto-start the daemon (#251).
const DAEMON_COMMANDS: [&[&str]; 10] = [
    &["status"],
    &["connect"],
    &["down"],
    &["pr", "--dry-run"],
    &["diff"],
    &["new", "demo"],
    &["deps", "add", "left-pad"],
    &["deps", "add", "left-pad", "--repo", "demo"],
    &["sgp", "--json", "{}"],
    &["sgp", "--json", "{}", "--repo", "demo"],
];

fn assert_friendly_failure(output: &Output, args: &[&str], expected: &[&str]) {
    assert!(!output.status.success(), "`sace {args:?}` succeeded");
    let stderr = String::from_utf8_lossy(&output.stderr);
    for text in expected {
        assert!(
            stderr.contains(text),
            "`sace {args:?}`: expected `{text}`, got: {stderr}"
        );
    }
    for raw in ["transport", "os error", "refused", "http 401"] {
        assert!(
            !stderr.contains(raw),
            "`sace {args:?}` leaked `{raw}`: {stderr}"
        );
    }
}

#[test]
fn daemon_commands_share_friendly_stopped_daemon_and_bad_token_errors() -> TestResult<()> {
    let fixture = Fixture::new()?;
    let repo = fixture.repo("routed")?;
    let token_path = fixture.root.join("owner/local-admin.token");

    // A saved token but no daemon listening on SACE_LOCAL_BIND: every subcommand goes through
    // the shared client and names the stopped daemon instead of `connection refused`.
    fs::create_dir_all(fixture.root.join("owner"))?;
    fs::write(&token_path, "sace_stale")?;
    let not_running = format!("local daemon is not running at {}", fixture.bind);
    for args in DAEMON_COMMANDS {
        let output = fixture.cli_output(&repo, "owner", args)?;
        assert_friendly_failure(
            &output,
            args,
            &["not connected to SACE", &not_running, "sace up"],
        );
    }

    // A live daemon that rejects the saved token: one consistent 401 message.
    fs::remove_file(&token_path)?;
    fixture.cli(&repo, "owner", &["up"])?;
    let token = fs::read_to_string(&token_path)?;
    fs::write(&token_path, format!("{}0", token.trim()))?;
    for args in [
        &["status"][..],
        &["pr", "--dry-run"],
        &["diff"],
        &["new", "demo"],
    ] {
        let output = fixture.cli_output(&repo, "owner", args)?;
        assert_friendly_failure(&output, args, &["rejected the token (401 Unauthorized)"]);
    }
    fs::write(&token_path, token)?;
    fixture.cli(&repo, "owner", &["status"])?;
    Ok(())
}

#[cfg(not(feature = "experimental-ui"))]
#[tokio::test]
async fn ui_command_explains_web_ui_is_deferred_to_v0_2() -> TestResult<()> {
    let fixture = Fixture::new()?;
    let repo = fixture.repo("alpha")?;
    for subcmd in ["ui", "dashboard"] {
        let out = fixture.cli(&repo, "owner", &[subcmd])?;
        assert!(out.contains("v0.2"), "{subcmd} output missing v0.2: {out}");
        assert!(
            out.contains("sace status") && out.contains("sgp"),
            "{subcmd} output missing CLI alternatives: {out}"
        );
        assert!(
            out.contains("--features experimental-ui"),
            "{subcmd} output missing feature hint: {out}"
        );
    }
    Ok(())
}

//! End-to-end: the native `sgp` binary against an in-process SACE server (#293).
//!
//! Drives real subcommands through the full HTTP router (Bearer auth, MCP sessions, the `sgp`
//! tool): `list` → `read` → `edit` (heredoc body) → `diff` → `commit`, checking the sticky
//! session file keeps `@sN` handles and the `tx_id` across separate processes, clears the
//! `tx_id` after `commit` / `tx abort`, and recovers from a stale `Mcp-Session-Id` (`-32002`).

use sace_server::auth::{Role, TokenStore};
use sace_server::metrics::ServerMetrics;
use sace_server::registry::{RegistryConfig, RepoRegistry, parse_adapter_specs};
use sace_server::{AppState, ServerConfig, build_router};
use serde_json::Value;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::Arc;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const REPO: &str = "sgpdemo";
const TODO: &str = "notes/todo.txt";

/// A SACE server on a loopback port, serving one text-adapter repository.
struct Server {
    _runtime: tokio::runtime::Runtime,
    url: String,
    token: String,
    dir: PathBuf,
}

impl Server {
    fn start(name: &str) -> TestResult<Self> {
        let dir = std::env::temp_dir().join(format!("sgp-cli-e2e-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("repo");
        std::fs::create_dir_all(root.join("notes"))?;
        std::fs::write(root.join(TODO), "first line\n")?;
        let mut config = RegistryConfig::new(dir.join("data"));
        config.compiler.max_workers = 1;
        let registry = RepoRegistry::open(config, Arc::new(sace_sgp::SystemClock))?;
        let specs = parse_adapter_specs(&["text=builtin:.txt"])?;
        registry.import_repo_with_adapters(REPO, &root, "seed", specs)?;
        let auth = Arc::new(TokenStore::new());
        let token = auth
            .mint_token("sgp-cli", Role::Admin, vec![REPO.to_string()])?
            .token;
        let state = AppState::new(
            ServerConfig {
                data_dir: dir.join("data"),
                ..ServerConfig::default()
            },
            auth,
            Arc::new(registry),
            Arc::new(ServerMetrics::new()),
        );
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let url = format!("http://{}", listener.local_addr()?);
        runtime.spawn(async move { axum::serve(listener, build_router(state)).await });
        Ok(Self {
            _runtime: runtime,
            url,
            token,
            dir,
        })
    }

    fn home(&self) -> PathBuf {
        self.dir.join("home")
    }

    /// Run `sgp --server <url> --repo <repo> <args>` with `stdin` piped in (closed when `None`).
    fn sgp(&self, stdin: Option<&str>, args: &[&str]) -> TestResult<Output> {
        let mut child = sace_host::command(env!("CARGO_BIN_EXE_sgp"))
            .env("SACE_HOME", self.home())
            .env("SACE_TOKEN", &self.token)
            .env_remove("SACE_SGP_SESSION")
            .env_remove("CLAUDE_SESSION_ID")
            .env_remove("SACE_TELEMETRY")
            .args(["--server", &self.url, "--repo", REPO])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut input) = child.stdin.take() {
            input.write_all(stdin.unwrap_or_default().as_bytes())?;
        }
        Ok(child.wait_with_output()?)
    }

    /// Like [`Self::sgp`], but the command must succeed; returns its stdout.
    fn ok(&self, stdin: Option<&str>, args: &[&str]) -> TestResult<String> {
        let output = self.sgp(stdin, args)?;
        if !output.status.success() {
            return Err(format!(
                "sgp {args:?} failed ({}):\nstdout: {}\nstderr: {}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(String::from_utf8(output.stdout)?)
    }

    /// The one sticky-session file under `<home>/sgp-sessions/`.
    fn session_file(&self) -> TestResult<PathBuf> {
        let files: Vec<PathBuf> = std::fs::read_dir(self.home().join("sgp-sessions"))?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        match files.as_slice() {
            [file] => Ok(file.clone()),
            other => Err(format!("expected one session file, found {other:?}").into()),
        }
    }

    fn session(&self) -> TestResult<Value> {
        Ok(serde_json::from_slice(&std::fs::read(
            self.session_file()?,
        )?)?)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The first `@sN` handle at the start of an output line.
fn first_handle(output: &str) -> TestResult<String> {
    output
        .lines()
        .find_map(|line| line.split_whitespace().find(|word| word.starts_with("@s")))
        .map(str::to_string)
        .ok_or_else(|| format!("no handle in {output:?}").into())
}

fn assert_private(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(path).map(|meta| meta.permissions().mode() & 0o777);
        assert_eq!(mode.ok(), Some(0o600), "{}", path.display());
    }
    #[cfg(not(unix))]
    assert!(path.is_file());
}

#[test]
fn sgp_cli_list_read_edit_diff_commit_keeps_a_sticky_session() -> TestResult {
    let server = Server::start("flow")?;

    let listing = server.ok(None, &["list"])?;
    assert!(listing.contains(TODO), "{listing}");
    let session = server.session()?;
    let session_id = session["session_id"]
        .as_str()
        .ok_or("no session id")?
        .to_string();
    assert_eq!(session["repo_id"], REPO);
    assert!(session["tx_id"].is_null(), "{session}");
    assert_private(&server.session_file()?);

    // The handle comes from one process and is used by the next ones: same MCP session.
    let outline = server.ok(None, &["read", TODO])?;
    let handle = first_handle(&outline)?;
    let staged = server.ok(Some("rewritten line\n"), &["edit", &handle])?;
    assert!(staged.contains(" open"), "{staged}");
    let session = server.session()?;
    assert_eq!(session["session_id"], session_id.as_str());
    let tx_id = session["tx_id"]
        .as_u64()
        .ok_or("edit did not record the tx")?;
    assert!(staged.contains(&format!("tx {tx_id} open")), "{staged}");

    let diff = server.ok(None, &["diff"])?;
    assert!(diff.contains("+rewritten line"), "{diff}");
    assert!(diff.contains("-first line"), "{diff}");

    let commit = server.ok(None, &["commit", "-m", "rewrite the todo"])?;
    assert!(!commit.trim().is_empty());
    assert!(
        server.session()?["tx_id"].is_null(),
        "commit must clear tx_id"
    );
    let body = server.ok(None, &["read", &handle])?;
    assert!(body.contains("rewritten line"), "{body}");
    assert!(server.ok(None, &["tx"])?.contains("no open transaction"));

    // A failed step keeps the sticky transaction; `tx abort` discards it.
    let failed = server.sgp(
        None,
        &["edit", &handle, "--old", "no such text", "--new", "x"],
    )?;
    assert!(!failed.status.success());
    assert!(String::from_utf8_lossy(&failed.stderr).contains("failed"));
    let kept = server.session()?["tx_id"].as_u64();
    assert!(kept.is_some(), "the failed edit's tx must stay open");
    assert!(server.ok(None, &["tx"])?.contains(" open"));
    server.ok(None, &["tx", "abort"])?;
    assert!(
        server.session()?["tx_id"].is_null(),
        "abort must clear tx_id"
    );

    // `--json` prints the raw tool reply.
    let raw: Value = serde_json::from_str(&server.ok(None, &["--json", "list", "--paths-only"])?)?;
    assert_eq!(raw["ok"], true);
    Ok(())
}

#[test]
fn sgp_cli_recovers_from_a_stale_session() -> TestResult {
    let server = Server::start("stale")?;
    server.ok(None, &["list"])?;
    let path = server.session_file()?;
    let mut session = server.session()?;
    session["tx_id"] = Value::from(999);
    std::fs::write(&path, serde_json::to_vec(&session)?)?;

    let output = server.sgp(None, &["list"])?;
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains(TODO));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("expired"), "{stderr}");
    let session = server.session()?;
    assert!(
        session["tx_id"].is_null(),
        "a stale tx is dropped on read recovery"
    );
    Ok(())
}

#[test]
fn sgp_cli_usage_errors_exit_2_without_a_server() -> TestResult {
    let output = sace_host::command(env!("CARGO_BIN_EXE_sgp"))
        .args(["edit", "@s1", "--old"])
        .output()?;
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--old needs a value"));
    let help = sace_host::command(env!("CARGO_BIN_EXE_sgp"))
        .arg("--help")
        .output()?;
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("sgp <command>"));
    Ok(())
}

#[test]
fn sgp_cli_repeated_invocations_do_not_replay_stale_idempotency_results() -> TestResult {
    let server = Server::start("no-stale-replay")?;
    let outline = server.ok(None, &["read", TODO])?;
    let handle = first_handle(&outline)?;
    let before = server.ok(None, &["read", &handle])?;
    assert!(before.contains("first line"), "{before}");

    // Stage first edit and diff.
    server.ok(
        Some("first line\nsecond line\n"),
        &["write-file", TODO, "--overwrite"],
    )?;
    let diff1 = server.ok(None, &["diff"])?;
    assert!(diff1.contains("second line"), "{diff1}");

    // Stage a second edit in the same sticky tx and run identical `sgp diff` again.
    server.ok(
        Some("first line\nsecond line\nthird line\n"),
        &["write-file", TODO, "--overwrite"],
    )?;
    let diff2 = server.ok(None, &["diff"])?;
    assert!(
        diff2.contains("third line"),
        "second `sgp diff` must not replay cached first diff: {diff2}"
    );

    // Commit and run identical `sgp read <handle>` again — must see committed change, not stale replay.
    server.ok(None, &["commit", "-m", "add lines two and three"])?;
    let after = server.ok(None, &["read", &handle])?;
    assert!(
        after.contains("third line"),
        "post-commit `sgp read` must not replay stale pre-commit file: {after}"
    );
    Ok(())
}

#[test]
fn sgp_cli_stale_session_fails_loudly_on_tx_dependent_commands() -> TestResult {
    let server = Server::start("stale-tx-fail")?;
    server.ok(None, &["list"])?;
    let path = server.session_file()?;
    let mut session = server.session()?;
    session["session_id"] = Value::from("stale-session-id");
    session["tx_id"] = Value::from(999);
    std::fs::write(&path, serde_json::to_vec(&session)?)?;

    // `sgp commit` must NOT open a phantom empty tx; it must fail loudly and clear tx_id.
    let commit = server.sgp(None, &["commit", "-m", "should fail"])?;
    assert!(!commit.status.success(), "{commit:?}");
    let stderr = String::from_utf8_lossy(&commit.stderr);
    assert!(stderr.contains("tx 999 was discarded"), "{stderr}");
    let saved = server.session()?;
    assert!(
        saved["tx_id"].is_null(),
        "stale tx_id must be cleared and no phantom tx saved: {saved}"
    );

    // Same for `sgp test`: must NOT silently run tests against unmodified main.
    let mut session2 = server.session()?;
    session2["session_id"] = Value::from("stale-session-id-2");
    session2["tx_id"] = Value::from(998);
    std::fs::write(&path, serde_json::to_vec(&session2)?)?;
    let test_out = server.sgp(None, &["test", "--", "true"])?;
    assert!(!test_out.status.success(), "{test_out:?}");
    let test_err = String::from_utf8_lossy(&test_out.stderr);
    assert!(test_err.contains("tx 998 was discarded"), "{test_err}");
    Ok(())
}

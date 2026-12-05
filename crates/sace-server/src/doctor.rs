//! `sace-server doctor --runtime` (issue #141): an end-to-end health check of a RUNNING server
//! that an agent can gate on before starting work. Each check yields one [`Check`] line with a
//! fix hint; the command exits non-zero when any check fails (warnings and skips do not fail).
//!
//! | check      | what it proves                                                                 |
//! |------------|--------------------------------------------------------------------------------|
//! | `server`   | `GET /healthz` + `/readyz` answer                                              |
//! | `mcp`      | a FRESH `sace-server proxy` child completes `initialize` + `list_branches`     |
//! | `token`    | the token authenticates for the repo and holds at least `--min-role`           |
//! | `git`      | `origin-main` exists, `main` contains it, and it matches the Git remote's head |
//! | `repo_root`| the host checkout is clean and at the last pulled commit (what `run_tests` sees)|
//! | `adapters` | every stdio adapter is pinned (#139), its bundle is intact and it starts       |
//! | `repo_config` | `main`'s `sace.toml` (#142) and the repo's `local.toml` are valid, no path is |
//! |            | stale, and every `requires_local` value and `sandbox.reuse` dir is present      |
//! | `path_headroom` | the longest repo path under the `run_tests` test-slot scratch prefix stays |
//! |            | under Windows' 260-char `MAX_PATH` (#282; `LongPathsEnabled` lifts it)          |
//! | `test_suites` | the suites a zero-argument `run_tests` runs (`sace.toml` `[tests.*]`, else |
//! |            | auto-detected, #298) and that each one's test runner is installed               |
//! | `run_tests`| a trivial command runs in the `run_tests` sandbox                              |
//!
//! `repo_root`, `adapters`, `repo_config`, `path_headroom` and `test_suites` read the server's `--data-dir` (the
//! doctor runs on the server host); without it they are skipped. The token role is read from `tools/list` with the `full`
//! profile, which lists exactly the tools the caller's role may call.

use crate::auth::Role;
use crate::http_client::{HttpClient, HttpClientConfig, HttpClientError};
use crate::registry::{RepoEntry, RepoRegistry};
use serde::Serialize;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Inputs of [`run_runtime_checks`].
#[derive(Debug, Clone)]
pub struct DoctorConfig {
    /// Server origin, e.g. `http://127.0.0.1:8443`.
    pub url: String,
    pub repo: String,
    pub token: String,
    pub ca_pem: Option<PathBuf>,
    /// The server's data dir (enables the `repo_root` and `adapters` checks).
    pub data_dir: Option<PathBuf>,
    /// Lowest token role that passes the `token` check.
    pub min_role: Role,
    pub target_ref: String,
    pub tracking_ref: String,
    /// Git remote of `repo_root` compared against `tracking_ref`.
    pub remote: String,
    /// `run_tests` command (`None` skips the check); default `git --version`.
    pub test_command: Option<Vec<String>>,
    /// Upper bound of every single network or subprocess step.
    pub step_timeout: Duration,
    /// How long the `run_tests` check waits for the server's reply. Longer than `step_timeout`
    /// because the first run after a restart builds the sandbox (a copy of the repo plus its
    /// dependency links) before the command starts, which takes minutes on a large repo.
    pub run_tests_timeout: Duration,
}

/// Outcome of one check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
    Skip,
}

impl CheckStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok  ",
            Self::Warn => "warn",
            Self::Fail => "FAIL",
            Self::Skip => "skip",
        }
    }
}

/// One line of the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub status: CheckStatus,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl Check {
    fn new(name: &'static str, status: CheckStatus, detail: impl Into<String>) -> Self {
        Self {
            name,
            status,
            detail: detail.into(),
            hint: None,
        }
    }

    fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    fn ok(name: &'static str, detail: impl Into<String>) -> Self {
        Self::new(name, CheckStatus::Ok, detail)
    }

    fn warn(name: &'static str, detail: impl Into<String>) -> Self {
        Self::new(name, CheckStatus::Warn, detail)
    }

    fn fail(name: &'static str, detail: impl Into<String>) -> Self {
        Self::new(name, CheckStatus::Fail, detail)
    }

    fn skip(name: &'static str, detail: impl Into<String>) -> Self {
        Self::new(name, CheckStatus::Skip, detail)
    }
}

/// Every check, in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoctorReport {
    pub repo: String,
    pub checks: Vec<Check>,
}

impl DoctorReport {
    /// `true` when no check failed (the exit-code contract).
    pub fn ok(&self) -> bool {
        self.checks.iter().all(|c| c.status != CheckStatus::Fail)
    }

    /// The `--json` document: `{ "ok", "repo", "checks": [{ name, status, detail, hint? }] }`.
    pub fn to_json(&self) -> Value {
        json!({ "ok": self.ok(), "repo": self.repo, "checks": self.checks })
    }

    /// One line per check (`ok  `, `warn`, `FAIL`, `skip`), the hint indented under it.
    pub fn render_text(&self) -> String {
        let mut lines: Vec<String> = Vec::new();
        for check in &self.checks {
            lines.push(format!(
                "{} {:<9} {}",
                check.status.label(),
                check.name,
                check.detail
            ));
            if let Some(hint) = &check.hint {
                lines.push(format!("               fix: {hint}"));
            }
        }
        let failed = self
            .checks
            .iter()
            .filter(|c| c.status == CheckStatus::Fail)
            .count();
        lines.push(if failed == 0 {
            format!("sace doctor --runtime: `{}` is healthy", self.repo)
        } else {
            format!(
                "sace doctor --runtime: {failed} check(s) failed for `{}`",
                self.repo
            )
        });
        lines.join("\n") + "\n"
    }
}

/// Run every runtime check against the server at `cfg.url`.
pub async fn run_runtime_checks(cfg: &DoctorConfig) -> DoctorReport {
    let mut checks = Vec::new();
    let http = HttpClientConfig {
        endpoint_url: cfg.url.clone(),
        bearer_token: cfg.token.clone(),
        ca_pem: cfg.ca_pem.clone(),
        max_retries: 0,
    };
    let server = check_server(&http, cfg.step_timeout).await;
    let server_up = server.status == CheckStatus::Ok;
    checks.push(server);
    let entry = cfg
        .data_dir
        .as_deref()
        .map(|dir| local_entry(dir, &cfg.repo));

    if server_up {
        let sgp = run_sgp_session(cfg).await;
        checks.extend(sgp);
        let git_status = fetch_git_status(&http, cfg).await;
        let repo_root = match &entry {
            Some(Ok(entry)) => entry.repo_root.clone(),
            _ => None,
        };
        let remote_head = repo_root
            .as_deref()
            .map(|root| remote_head(root, &cfg.remote, cfg.step_timeout));
        checks.push(evaluate_git(
            &git_status,
            remote_head.as_ref(),
            &cfg.tracking_ref,
            &cfg.target_ref,
            &cfg.repo,
        ));
        checks.push(match &entry {
            None => Check::skip("repo_root", "needs --data-dir <server data dir>"),
            Some(Err(e)) => Check::fail("repo_root", e.clone())
                .hint("pass the data dir the server runs with (`serve --data-dir`)"),
            Some(Ok(entry)) => match &entry.repo_root {
                None => Check::skip("repo_root", "repo has no repo_root"),
                Some(root) => evaluate_repo_root(
                    &repo_root_state(root, cfg.step_timeout),
                    git_status
                        .as_ref()
                        .ok()
                        .and_then(|s| s.get("last_synced_git_sha"))
                        .and_then(Value::as_str),
                    &cfg.repo,
                ),
            },
        });
    } else {
        for name in ["sgp", "token", "git", "repo_root", "run_tests"] {
            checks.push(Check::skip(name, "server is not reachable"));
        }
    }
    checks.push(match &entry {
        None => Check::skip("adapters", "needs --data-dir <server data dir>"),
        Some(Err(e)) => Check::fail("adapters", e.clone())
            .hint("pass the data dir the server runs with (`serve --data-dir`)"),
        Some(Ok(entry)) => check_adapters(entry),
    });
    checks.push(match (&entry, cfg.data_dir.as_deref()) {
        (Some(Ok(entry)), Some(data_dir)) => check_repo_config(data_dir, entry),
        (Some(Err(e)), _) => Check::fail("repo_config", e.clone())
            .hint("pass the data dir the server runs with (`serve --data-dir`)"),
        _ => Check::skip("repo_config", "needs --data-dir <server data dir>"),
    });
    checks.push(match &entry {
        None => Check::skip(PATH_HEADROOM, "needs --data-dir <server data dir>"),
        Some(Err(_)) => Check::skip(PATH_HEADROOM, "the repo entry could not be read"),
        Some(Ok(entry)) => check_path_headroom(entry, cfg.step_timeout),
    });
    checks.push(match &entry {
        None => Check::skip(TEST_SUITES, "needs --data-dir <server data dir>"),
        Some(Err(_)) => Check::skip(TEST_SUITES, "the repo entry could not be read"),
        Some(Ok(entry)) => check_test_suites(entry),
    });
    checks.push(if server_up {
        evaluate_diagnostics(&fetch_diagnostics(&http, cfg.step_timeout).await)
    } else {
        Check::skip(DIAGNOSTICS, "server is not reachable")
    });
    // Keep the documented order: run_tests last.
    if let Some(pos) = checks.iter().position(|c| c.name == "run_tests") {
        let run_tests = checks.remove(pos);
        checks.push(run_tests);
    }
    DoctorReport {
        repo: cfg.repo.clone(),
        checks,
    }
}

async fn check_server(http: &HttpClientConfig, timeout: Duration) -> Check {
    let client = match HttpClient::new(http) {
        Ok(client) => client,
        Err(e) => {
            return Check::fail("server", format!("cannot build an HTTP client: {e}"))
                .hint("check --url and --ca");
        }
    };
    let probe = async {
        let (hs, _, _) = crate::http_client::request_json_with_tls(
            &client,
            &join(&http.endpoint_url, "/healthz"),
            None,
        )
        .await?;
        let (rs, ready, negotiated_tls) = crate::http_client::request_json_with_tls(
            &client,
            &join(&http.endpoint_url, "/readyz"),
            None,
        )
        .await?;
        Ok::<_, HttpClientError>((hs, rs, ready, negotiated_tls))
    };
    match tokio::time::timeout(timeout, probe).await {
        Err(_) => Check::fail(
            "server",
            format!("no answer from {} within {timeout:?}", http.endpoint_url),
        )
        .hint("start the server (`sace-server serve`) or fix --url"),
        Ok(Err(e)) => Check::fail("server", format!("{}: {e}", http.endpoint_url))
            .hint("start the server (`sace-server serve`), or fix --url / --ca"),
        Ok(Ok((hs, rs, ready, negotiated_tls))) if hs.is_success() && rs.is_success() => {
            let repo_count = ready.get("repo_count").and_then(Value::as_u64).unwrap_or(0);
            let token_count = ready
                .get("token_count")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let detail = match negotiated_tls {
                Some(tls) => format!(
                    "{} healthy ({tls}; {repo_count} repo(s), {token_count} token(s))",
                    http.endpoint_url,
                ),
                None => format!(
                    "{} healthy ({repo_count} repo(s), {token_count} token(s))",
                    http.endpoint_url,
                ),
            };
            Check::ok("server", detail)
        }
        Ok(Ok((hs, rs, body, _))) => {
            Check::fail("server", format!("/healthz {hs}, /readyz {rs}: {body}")).hint(
                "read the server log; `/readyz` fails while the token store or registry is broken",
            )
        }
    }
}

fn join(base: &str, path: &str) -> String {
    format!("{}{path}", base.trim_end_matches('/'))
}

async fn fetch_git_status(http: &HttpClientConfig, cfg: &DoctorConfig) -> Result<Value, String> {
    let request = crate::git_client::GitStatusRequest {
        repo: cfg.repo.clone(),
        target_ref: cfg.target_ref.clone(),
        tracking_ref: Some(cfg.tracking_ref.clone()),
    };
    match tokio::time::timeout(
        cfg.step_timeout,
        crate::git_client::git_status(http, &request),
    )
    .await
    {
        Err(_) => Err(format!("git status timed out after {:?}", cfg.step_timeout)),
        Ok(result) => result.map_err(|e| e.to_string()),
    }
}

/// The `git` check from `GET /v1/repos/{repo}/git/status` and the remote head (`Some` only
/// when `repo_root` is known: `Ok(Some(sha))`, `Ok(None)` = no such remote, `Err` = unreachable).
pub fn evaluate_git(
    status: &Result<Value, String>,
    remote_head: Option<&Result<Option<String>, String>>,
    tracking_ref: &str,
    target_ref: &str,
    repo: &str,
) -> Check {
    let pull = format!("sace-server git pull --url <url> --repo {repo}");
    let status = match status {
        Ok(status) => status,
        Err(e) => {
            return Check::fail("git", format!("git status failed: {e}")).hint(format!(
                "does `{target_ref}` exist? check the token's repo access"
            ));
        }
    };
    let Some(tracking) = status.get("tracking_commit_id").and_then(Value::as_str) else {
        return if remote_head.is_some() {
            Check::fail(
                "git",
                format!("no `{tracking_ref}` tracking ref: the repo was never synced from Git"),
            )
            .hint(pull)
        } else {
            Check::skip(
                "git",
                format!("no `{tracking_ref}` tracking ref (repo not bridged to Git)"),
            )
        };
    };
    let synced = status
        .get("last_synced_git_sha")
        .and_then(Value::as_str)
        .unwrap_or("");
    if status
        .get("tracking_is_ancestor_of_target")
        .and_then(Value::as_bool)
        == Some(false)
    {
        return Check::fail(
            "git",
            format!("`{target_ref}` does not contain `{tracking_ref}` ({}): a pull did not merge", short(tracking)),
        )
        .hint(format!(
            "resolve the pull conflicts with `merge_branches` from `{tracking_ref}` into `{target_ref}`"
        ));
    }
    let ahead = status
        .get("target_ahead_commits")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let base = format!(
        "`{target_ref}` contains `{tracking_ref}` (git {}), {ahead} SACE commit(s) ahead",
        short(synced)
    );
    match remote_head {
        None => Check::ok(
            "git",
            format!("{base}; remote not compared (needs --data-dir)"),
        ),
        Some(Ok(None)) => Check::warn("git", format!("{base}; repo_root has no such remote"))
            .hint("pass --remote <name> for the remote `git pull` syncs from"),
        Some(Err(e)) => Check::warn("git", format!("{base}; remote unreachable: {e}"))
            .hint("check network / credentials for `git ls-remote` in repo_root"),
        Some(Ok(Some(head))) if head == synced => {
            Check::ok("git", format!("{base}; in step with the remote"))
        }
        Some(Ok(Some(head))) => Check::warn(
            "git",
            format!(
                "{base}; the remote moved to {} since the last pull",
                short(head)
            ),
        )
        .hint(format!("{pull} (or check the scheduled sync job)")),
    }
}

fn short(sha: &str) -> &str {
    sha.get(..12).unwrap_or(sha)
}

/// `git ls-remote --symref <remote> HEAD` in `repo_root`: the remote default branch's sha.
fn remote_head(root: &Path, remote: &str, timeout: Duration) -> Result<Option<String>, String> {
    let remotes = run_git(root, &["remote"], timeout)?;
    if !remotes.lines().any(|r| r.trim() == remote) {
        return Ok(None);
    }
    let out = run_git(root, &["ls-remote", remote, "HEAD"], timeout)?;
    Ok(out.split_whitespace().next().map(ToString::to_string))
}

/// Local state of `repo_root`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoRootState {
    Missing(String),
    NotGit(String),
    Checkout { head: String, dirty: Vec<String> },
}

fn repo_root_state(root: &Path, timeout: Duration) -> RepoRootState {
    if !root.is_dir() {
        return RepoRootState::Missing(root.display().to_string());
    }
    let head = match run_git(root, &["rev-parse", "HEAD"], timeout) {
        Ok(head) => head.trim().to_string(),
        Err(e) => return RepoRootState::NotGit(e),
    };
    let dirty = run_git(
        root,
        &["status", "--porcelain", "--untracked-files=no"],
        timeout,
    )
    .map(|s| {
        s.lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    })
    .unwrap_or_default();
    RepoRootState::Checkout { head, dirty }
}

/// The `repo_root` check: the host checkout must sit at the last pulled Git commit, clean,
/// because `run_tests` scaffolds unadapted files from it (#95).
pub fn evaluate_repo_root(state: &RepoRootState, last_synced: Option<&str>, repo: &str) -> Check {
    let pull = format!("sace-server git pull --url <url> --repo {repo}");
    match state {
        RepoRootState::Missing(path) => {
            Check::fail("repo_root", format!("`{path}` does not exist"))
                .hint("restore the checkout or re-register the repo with the right --root")
        }
        RepoRootState::NotGit(e) => Check::warn("repo_root", format!("not a Git checkout: {e}")),
        RepoRootState::Checkout { head, dirty } => {
            let Some(synced) = last_synced else {
                return Check::warn(
                    "repo_root",
                    format!("at {}; no pulled commit to compare", short(head)),
                )
                .hint(pull);
            };
            if head != synced {
                return Check::fail(
                    "repo_root",
                    format!(
                        "at {} but the last pull imported {}",
                        short(head),
                        short(synced)
                    ),
                )
                .hint(format!(
                    "{pull} fast-forwards a clean repo_root; or `git -C <repo_root> checkout {}`",
                    short(synced)
                ));
            }
            if dirty.is_empty() {
                Check::ok(
                    "repo_root",
                    format!("clean at the last pulled commit {}", short(head)),
                )
            } else {
                Check::warn(
                    "repo_root",
                    format!("at the last pulled commit but {} tracked file(s) modified", dirty.len()),
                )
                .hint("commit or discard host edits in repo_root; run_tests copies them into sandboxes")
            }
        }
    }
}

/// Run `git -C root args...` with `timeout`, never prompting for credentials.
fn run_git(root: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
    let mut cmd = sace_host::command("git");
    cmd.arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null());
    let out = run_with_timeout(cmd, timeout)?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Spawn `cmd` and wait at most `timeout`, killing it on expiry (polls; no clock reads).
fn run_with_timeout(mut cmd: Command, timeout: Duration) -> Result<std::process::Output, String> {
    const TICK: Duration = Duration::from_millis(25);
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {cmd:?}: {e}"))?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let ticks = timeout.as_millis() / TICK.as_millis();
    for _ in 0..=ticks {
        match child.try_wait() {
            Ok(Some(status)) => {
                return Ok(std::process::Output {
                    status,
                    stdout: stdout.join().unwrap_or_default(),
                    stderr: stderr.join().unwrap_or_default(),
                });
            }
            Ok(None) => std::thread::sleep(TICK),
            Err(e) => return Err(e.to_string()),
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    Err(format!("timed out after {timeout:?}"))
}

fn drain<R: std::io::Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    })
}

/// `data_dir`'s registry entry of `repo` (read-only; nothing is spawned or written).
fn local_entry(data_dir: &Path, repo: &str) -> Result<RepoEntry, String> {
    if !data_dir.join(crate::registry::REGISTRY_FILE).is_file() {
        return Err(format!("no registry.json in `{}`", data_dir.display()));
    }
    let registry = RepoRegistry::open_at(data_dir).map_err(|e| e.to_string())?;
    registry.get_entry(repo).ok_or_else(|| {
        format!(
            "repo `{repo}` is not registered in `{}`",
            data_dir.display()
        )
    })
}

/// The `repo_config` check (#142): `main`'s `sace.toml` read from the repo DB (never from the
/// checkout) plus `{data_dir}/{repo}.local.toml`.
fn check_repo_config(data_dir: &Path, entry: &RepoEntry) -> Check {
    let store = match sace_store_sqlite::SqliteStore::open(&entry.db_path, 64) {
        Ok(store) => store,
        Err(e) => return Check::fail("repo_config", format!("cannot open the repo DB: {e}")),
    };
    let (text, paths) = match crate::repo_layout::snapshot_config_text(&store, "main") {
        Ok(found) => found,
        Err(e) => return Check::fail("repo_config", format!("cannot read sace.toml: {e}")),
    };
    let local = match crate::repo_layout::read_local_text(data_dir, &entry.repo_id) {
        Ok(local) => local,
        Err(e) => return Check::fail("repo_config", e),
    };
    let report = crate::repo_layout::ConfigReport::build(
        text.as_deref(),
        Some(&paths),
        local.as_deref(),
        &entry.adapters,
        entry.repo_root.as_deref(),
    );
    evaluate_repo_config(&report)
}

/// The `repo_config` check from a [`crate::repo_layout::ConfigReport`].
pub fn evaluate_repo_config(report: &crate::repo_layout::ConfigReport) -> Check {
    if !report.ok() {
        return Check::fail("repo_config", report.errors.join("; ")).hint(
            "fix sace.toml in a SACE transaction (the commit check names each key) and \
             local.toml in the data dir; `sace-server repo config check <file>` validates a draft",
        );
    }
    if !report.warnings.is_empty() {
        return Check::warn("repo_config", report.warnings.join("; "));
    }
    match &report.config {
        None if report.local.is_none() => Check::ok("repo_config", "no sace.toml (auto-detection)"),
        None => Check::ok("repo_config", "no sace.toml; local.toml is valid"),
        Some(config) => Check::ok(
            "repo_config",
            format!(
                "sace.toml is valid: {} adapter layout(s), {} test suite(s)",
                config.adapters.len(),
                config.tests.len()
            ),
        ),
    }
}

/// Name of the `test_suites` check (issue #298).
const TEST_SUITES: &str = "test_suites";

/// The `test_suites` check of the repo `entry`: the suites `main`'s `sace.toml` declares (read
/// from the repo DB), else the ones zero-config discovery finds in the host checkout, and
/// whether each one's program can start on this host.
fn check_test_suites(entry: &RepoEntry) -> Check {
    let Some(root) = entry.repo_root.as_deref() else {
        return Check::skip(TEST_SUITES, "repo has no repo_root");
    };
    let store = match sace_store_sqlite::SqliteStore::open(&entry.db_path, 64) {
        Ok(store) => store,
        Err(e) => return Check::fail(TEST_SUITES, format!("cannot open the repo DB: {e}")),
    };
    let config = match crate::repo_layout::snapshot_config_text(&store, "main") {
        Ok((None, _)) => None,
        Ok((Some(text), _)) => match sace_sgp::repo_config::RepoConfig::parse(&text) {
            Ok(config) => Some(config),
            Err(_) => return Check::skip(TEST_SUITES, "sace.toml is invalid (see repo_config)"),
        },
        Err(e) => return Check::fail(TEST_SUITES, format!("cannot read sace.toml: {e}")),
    };
    let declared = config
        .as_ref()
        .is_some_and(|config| !config.tests.is_empty());
    let suites: Vec<_> = sace_sgp::runner_impact::discover_test_suites(root, config.as_ref())
        .into_iter()
        .map(|suite| {
            let available = sace_sgp::runner_impact::suite_program_available(root, &suite);
            (suite, available)
        })
        .collect();
    evaluate_test_suites(&suites, declared)
}

/// The `test_suites` check from the suites a zero-argument `run_tests` would run (`declared`:
/// from `sace.toml`, else auto-detected), each with whether its program is available.
pub fn evaluate_test_suites(
    suites: &[(sace_sgp::repo_config::ResolvedSuite, bool)],
    declared: bool,
) -> Check {
    if suites.is_empty() {
        return Check::warn(
            TEST_SUITES,
            "no test suites: none declared in sace.toml and no test runner detected",
        )
        .hint("declare [tests.<name>] in sace.toml, or pass run_tests an explicit command");
    }
    let source = if declared {
        "declared in sace.toml"
    } else {
        "auto-detected"
    };
    let listed = suites
        .iter()
        .map(|(suite, _)| format!("{} (`{}`)", suite.name, suite.command.join(" ")))
        .collect::<Vec<_>>()
        .join(", ");
    let missing: Vec<String> = suites
        .iter()
        .filter(|(_, available)| !available)
        .map(|(suite, _)| {
            format!(
                "{} needs `{}`",
                suite.name,
                suite.command.first().map_or("", String::as_str)
            )
        })
        .collect();
    let detail = format!("{} suite(s) {source}: {listed}", suites.len());
    if missing.is_empty() {
        return Check::ok(TEST_SUITES, detail);
    }
    Check::warn(
        TEST_SUITES,
        format!("{detail}; not installed: {}", missing.join(", ")),
    )
    .hint(
        "install the missing test runner(s) on the server host, or declare the suite's command \
         in sace.toml [tests.<name>]",
    )
}

/// Name of the `path_headroom` check (issue #282).
const PATH_HEADROOM: &str = "path_headroom";

/// Fail when a projected path leaves less than this many chars below `MAX_PATH`: build tools
/// append their own suffixes (`.pyc`, `__pycache__/`, `.o`, temp names) to repo paths.
pub const PATH_HEADROOM_FAIL_BELOW: usize = 16;

/// Warn when a projected path leaves less than this many chars below `MAX_PATH`.
pub const PATH_HEADROOM_WARN_BELOW: usize = 40;

/// The `path_headroom` check of the repo `entry`: the test-slot workspace prefix `run_tests`
/// projects it under (on this host, with this process's scratch settings), its longest tracked
/// or untracked-but-not-ignored path, and (on Windows) the `LongPathsEnabled` registry value.
fn check_path_headroom(entry: &RepoEntry, timeout: Duration) -> Check {
    let Some(root) = entry.repo_root.as_deref() else {
        return Check::skip(PATH_HEADROOM, "repo has no repo_root");
    };
    let prefix = projected_scratch_prefix(root, &entry.repo_id);
    let listing = sace_host::git_ls_files(
        root,
        &["--cached", "--others", "--exclude-standard"],
        timeout,
    );
    let longest = listing.as_ref().and_then(|listing| {
        listing
            .paths
            .iter()
            .map(|path| (path.as_str(), path.chars().count()))
            .max_by_key(|(_, len)| *len)
    });
    let long_paths = if cfg!(windows) {
        windows_long_paths_enabled(timeout)
    } else {
        None
    };
    evaluate_path_headroom(&prefix, longest, long_paths, cfg!(windows))
}

/// The deepest directory `run_tests` projects the repo `repo_id` at `root` into: a server test
/// slot's workspace ([`crate::repo_backend::slot_workspace_dir_in`]) under the warm
/// `SACE_CARGO_TARGET_DIR` / `SACE_TEST_TARGET_DIR` when set, else under the per-process target
/// dir of the scratch root ([`sace_sgp::test_runner::scratch_base_dir_for_report`]; nothing is
/// created). Its cold-sync staging sibling and the plain `sace-run-tests-<pid>-<seq>` scratch
/// dir are never longer.
pub fn projected_scratch_prefix(root: &Path, repo_id: &str) -> PathBuf {
    use sace_sgp::test_runner::{
        per_process_target_dir_in, scratch_base_dir_for_report, warm_cargo_target_dir,
    };
    let pid = std::process::id();
    let target = ["SACE_CARGO_TARGET_DIR", "SACE_TEST_TARGET_DIR"]
        .into_iter()
        .find_map(|key| warm_cargo_target_dir(std::env::var_os(key).as_deref(), Some(root)))
        .unwrap_or_else(|| {
            per_process_target_dir_in(&scratch_base_dir_for_report(), Some(root), pid)
        });
    crate::repo_backend::slot_workspace_dir_in(&target, &format!("{repo_id}-pool-0"), pid, 0)
}

/// `reg query` the Windows `LongPathsEnabled` value: `Some(true)` when set to 1, `Some(false)`
/// when 0 or absent, `None` when `reg` cannot run or its answer is unrecognized.
fn windows_long_paths_enabled(timeout: Duration) -> Option<bool> {
    let mut cmd = sace_host::command("reg");
    cmd.args([
        "query",
        r"HKLM\SYSTEM\CurrentControlSet\Control\FileSystem",
        "/v",
        "LongPathsEnabled",
    ])
    .stdin(Stdio::null());
    let out = run_with_timeout(cmd, timeout).ok()?;
    if !out.status.success() {
        // `reg` exits 1 when the value does not exist: long paths are off.
        return out.status.code().filter(|code| *code == 1).map(|_| false);
    }
    parse_long_paths_enabled(&String::from_utf8_lossy(&out.stdout))
}

/// Parse `reg query ... /v LongPathsEnabled` output (`LongPathsEnabled    REG_DWORD    0x1`).
pub fn parse_long_paths_enabled(stdout: &str) -> Option<bool> {
    let line = stdout
        .lines()
        .find(|line| line.trim_start().starts_with("LongPathsEnabled"))?;
    let value = line.split_whitespace().last()?;
    let digits = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))?;
    u32::from_str_radix(digits, 16).ok().map(|value| value != 0)
}

/// The `path_headroom` check (issue #282): the worst-case path `run_tests` projects is the
/// `scratch_prefix` (a test-slot workspace) + a separator + the repo's longest relative path
/// (`(path, chars)`; `None` when no file could be listed). On Windows without
/// `LongPathsEnabled`, `Fail` once that reaches 260 chars (or leaves less than
/// [`PATH_HEADROOM_FAIL_BELOW`] chars), `Warn` below [`PATH_HEADROOM_WARN_BELOW`]; elsewhere it
/// only reports the numbers.
pub fn evaluate_path_headroom(
    scratch_prefix: &Path,
    longest_rel_path: Option<(&str, usize)>,
    long_paths_enabled: Option<bool>,
    is_windows: bool,
) -> Check {
    let max_path = sace_sgp::test_runner::WINDOWS_MAX_PATH;
    let prefix_len = scratch_prefix.to_string_lossy().chars().count();
    let (rel, rel_len) = longest_rel_path.unwrap_or(("", 0));
    let worst = prefix_len + 1 + rel_len;
    let headroom = max_path.saturating_sub(worst);
    let longest = if rel.is_empty() {
        "no repo file could be listed".to_string()
    } else {
        format!("longest repo path `{rel}` ({rel_len} chars)")
    };
    let detail = format!(
        "worst-case projected path {worst} chars: {prefix_len}-char scratch prefix {} + {longest}",
        scratch_prefix.display()
    );
    if !is_windows {
        return Check::ok(
            PATH_HEADROOM,
            format!("{detail}; no {max_path}-char MAX_PATH limit on this OS"),
        );
    }
    if long_paths_enabled == Some(true) {
        return Check::ok(
            PATH_HEADROOM,
            format!("{detail}; Windows LongPathsEnabled=1 lifts the {max_path}-char MAX_PATH"),
        );
    }
    let fix = "set SACE_SCRATCH_ROOT (or `sace-server serve --scratch-root`) to a short directory \
               such as C:\\.sace\\t and restart the server, or enable Windows long paths \
               (HKLM\\SYSTEM\\CurrentControlSet\\Control\\FileSystem LongPathsEnabled=1)";
    let state = match long_paths_enabled {
        Some(false) => "LongPathsEnabled is off",
        _ => "LongPathsEnabled is unknown",
    };
    if worst >= max_path || headroom < PATH_HEADROOM_FAIL_BELOW {
        Check::fail(
            PATH_HEADROOM,
            format!(
                "{detail}; only {headroom} of {max_path} MAX_PATH chars left ({state}): tools \
                 run by run_tests will report false missing files"
            ),
        )
        .hint(fix)
    } else if headroom < PATH_HEADROOM_WARN_BELOW {
        Check::warn(
            PATH_HEADROOM,
            format!("{detail}; {headroom} of {max_path} MAX_PATH chars left ({state})"),
        )
        .hint(fix)
    } else {
        Check::ok(
            PATH_HEADROOM,
            format!("{detail}; {headroom} of {max_path} MAX_PATH chars left ({state})"),
        )
    }
}

mod probes;
#[cfg(test)]
mod tests;

pub use probes::{evaluate_adapters, evaluate_diagnostics, evaluate_role};

#[cfg(test)]
use crate::adapter_pin::PinState;
use probes::{DIAGNOSTICS, check_adapters, fetch_diagnostics, run_sgp_session};

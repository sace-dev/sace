use super::{status, sync_and_record};
use crate::auth::{Role, TokenStore};
use crate::metrics::ServerMetrics;
use crate::registry::{RegistryConfig, RepoEntry, RepoRegistry};
use crate::{AppState, ServerConfig};
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use sace_engine::Clock;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::watch;
use tower::ServiceExt as _;

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn git(path: &Path, args: &[&str]) -> Result<String, Box<dyn std::error::Error>> {
    let output = sace_host::command("git")
        .current_dir(path)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned().into());
    }
    Ok(String::from_utf8(output.stdout)?.trim_end().into())
}

fn commit_all(dir: &Path, message: &str) -> Result<String, Box<dyn std::error::Error>> {
    git(dir, &["add", "--all"])?;
    git(
        dir,
        &[
            "-c",
            "user.name=SACE Test",
            "-c",
            "user.email=sace@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            message,
        ],
    )?;
    git(dir, &["rev-parse", "HEAD"])
}

struct BareMasterFixture {
    _scratch: Scratch,
    bare: PathBuf,
    seed: PathBuf,
    checkout: PathBuf,
    baseline: String,
    state: AppState,
    entry: RepoEntry,
}

fn setup_bare_master_repo(
    tag: &str,
    sace_toml: Option<&str>,
) -> Result<BareMasterFixture, Box<dyn std::error::Error>> {
    let id = sace_sgp::SystemClock.now_ms();
    let scratch = Scratch(
        std::env::temp_dir().join(format!("sace-auto-sync-{tag}-{}-{id}", std::process::id())),
    );
    let bare = scratch.0.join("remote.git");
    fs::create_dir_all(&bare)?;
    git(&bare, &["init", "--bare", "-b", "master"])?;

    let seed = scratch.0.join("seed");
    fs::create_dir_all(&seed)?;
    git(&seed, &["init", "-b", "master"])?;
    fs::write(seed.join("README.md"), "# Master Initial\n")?;
    if let Some(toml_text) = sace_toml {
        fs::write(seed.join("sace.toml"), toml_text)?;
    }
    commit_all(&seed, "initial master")?;
    let bare_str = bare.to_str().ok_or("non-utf8 bare path")?;
    git(&seed, &["remote", "add", "origin", bare_str])?;
    git(&seed, &["push", "-u", "origin", "master"])?;

    let bare_refs = git(&bare, &["for-each-ref", "--format=%(refname)"])?;
    assert!(
        bare_refs.lines().any(|line| line == "refs/heads/master"),
        "{bare_refs}"
    );
    assert!(
        !bare_refs.lines().any(|line| line == "refs/heads/main"),
        "{bare_refs}"
    );

    git(&scratch.0, &["clone", bare_str, "local"])?;
    let checkout = scratch.0.join("local");
    let baseline = git(&checkout, &["rev-parse", "HEAD"])?;

    let config = RegistryConfig::new(scratch.0.join("data"));
    let registry = Arc::new(RepoRegistry::open(config, Arc::new(sace_sgp::SystemClock))?);
    let mut entry = registry.new_entry(
        "master-repo",
        Some(checkout.clone()),
        vec![
            ("config".into(), vec!["builtin".into()]),
            ("markdown".into(), vec!["builtin".into()]),
        ],
    )?;
    entry.auto_sync_secs = Some(1);
    registry.import_configured_repo(entry.clone(), &checkout, "test")?;

    let state = AppState::new(
        ServerConfig::default(),
        Arc::new(TokenStore::new()),
        registry,
        Arc::new(ServerMetrics::new()),
    );
    Ok(BareMasterFixture {
        _scratch: scratch,
        bare,
        seed,
        checkout,
        baseline,
        state,
        entry,
    })
}

async fn request_json(
    state: &AppState,
    method: Method,
    uri: &str,
    body: Option<&str>,
) -> Result<(StatusCode, serde_json::Value), Box<dyn std::error::Error>> {
    let token = state
        .auth
        .mint_token("test-admin", Role::Admin, vec!["*".into()])?
        .token;
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"));
    let payload = match body {
        Some(text) => {
            builder = builder.header("content-type", "application/json");
            Body::from(text.to_owned())
        }
        None => Body::empty(),
    };
    let response = crate::build_router(state.clone())
        .oneshot(builder.body(payload)?)
        .await?;
    let code = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
    Ok((code, serde_json::from_slice(&bytes)?))
}

/// #319: a real local bare Git remote whose default branch is `master` (no `main` branch at all)
/// and no `[bridges.git] branch` override: `auto_sync` resolves `master`, syncs cleanly with zero
/// errors, and `/v1/health/diagnostics` reports the repo healthy (not degraded).
#[tokio::test]
async fn worker_syncs_bare_master_remote_without_bridges_git_branch_and_stays_healthy()
-> Result<(), Box<dyn std::error::Error>> {
    let fx = setup_bare_master_repo("master-bare", None)?;

    fs::write(fx.seed.join("README.md"), "# Master Updated\n")?;
    let expected = commit_all(&fx.seed, "update master")?;
    git(&fx.seed, &["push", "origin", "master"])?;

    let (_stop, watch) = watch::channel(false);
    sync_and_record(&fx.state, &fx.entry, &watch);

    let synced = status(&fx.entry).ok_or("missing automatic sync status")?;
    assert_ne!(synced["last"]["outcome"], "error", "{synced}");
    assert_eq!(synced["last"]["git_sha"], expected.as_str(), "{synced}");
    assert_eq!(git(&fx.checkout, &["rev-parse", "HEAD"])?, fx.baseline);

    let (code, diag) = request_json(&fx.state, Method::GET, "/v1/health/diagnostics", None).await?;
    assert_eq!(code, StatusCode::OK, "{diag}");
    assert_eq!(diag["status"], "healthy", "{diag}");
    assert_eq!(diag["repos"]["degraded"], 0, "{diag}");
    assert_eq!(diag["repos"]["healthy"], 1, "{diag}");
    assert!(
        diag["repos"]["failed_syncs"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "{diag}"
    );

    // Fallback when `refs/remotes/origin/HEAD` is removed before the next sync.
    git(
        &fx.checkout,
        &["symbolic-ref", "-d", "refs/remotes/origin/HEAD"],
    )?;
    fs::write(fx.seed.join("README.md"), "# Master Updated Again\n")?;
    let expected_third = commit_all(&fx.seed, "update master without remote HEAD")?;
    git(&fx.seed, &["push", "origin", "master"])?;

    sync_and_record(&fx.state, &fx.entry, &watch);
    let synced_third = status(&fx.entry).ok_or("missing automatic sync status")?;
    assert_ne!(synced_third["last"]["outcome"], "error", "{synced_third}");
    assert_eq!(
        synced_third["last"]["git_sha"],
        expected_third.as_str(),
        "{synced_third}"
    );

    // Fallback via `git ls-remote --symref` when local refs only mention `main` while the bare
    // remote only has `master`.
    git(
        &fx.checkout,
        &["update-ref", "-d", "refs/remotes/origin/master"],
    )?;
    git(&fx.checkout, &["checkout", "-qb", "main"])?;
    fs::write(fx.seed.join("README.md"), "# Master Via LsRemote\n")?;
    let expected_fourth = commit_all(&fx.seed, "update master via ls-remote")?;
    git(&fx.seed, &["push", "origin", "master"])?;

    sync_and_record(&fx.state, &fx.entry, &watch);
    let synced_fourth = status(&fx.entry).ok_or("missing automatic sync status")?;
    assert_ne!(synced_fourth["last"]["outcome"], "error", "{synced_fourth}");
    assert_eq!(
        synced_fourth["last"]["git_sha"],
        expected_fourth.as_str(),
        "{synced_fourth}"
    );

    let bare_refs = git(&fx.bare, &["for-each-ref", "--format=%(refname)"])?;
    assert!(
        !bare_refs.lines().any(|line| line == "refs/heads/main"),
        "{bare_refs}"
    );
    Ok(())
}

/// #319: sibling REST callers (`git/status`, `git/pull`, `/v1/status`) resolve the bare `master`
/// remote's default branch consistently without `[bridges.git] branch`.
#[tokio::test]
async fn rest_git_status_pull_and_status_ui_resolve_master_default_branch()
-> Result<(), Box<dyn std::error::Error>> {
    let fx = setup_bare_master_repo("master-rest", None)?;

    fs::write(fx.seed.join("README.md"), "# Pulled Over Rest\n")?;
    let expected = commit_all(&fx.seed, "rest pull commit")?;
    git(&fx.seed, &["push", "origin", "master"])?;

    let (code, pulled) = request_json(
        &fx.state,
        Method::POST,
        "/v1/repos/master-repo/git/pull",
        Some("{}"),
    )
    .await?;
    assert_eq!(code, StatusCode::OK, "{pulled}");
    assert_eq!(
        pulled["report"]["sync"]["git_to"],
        expected.as_str(),
        "{pulled}"
    );

    let (code, git_st) = request_json(
        &fx.state,
        Method::GET,
        "/v1/repos/master-repo/git/status",
        None,
    )
    .await?;
    assert_eq!(code, StatusCode::OK, "{git_st}");
    assert_eq!(git_st["last_synced_git_sha"], expected.as_str(), "{git_st}");

    let (code, ui_status) = request_json(&fx.state, Method::GET, "/v1/status", None).await?;
    assert_eq!(code, StatusCode::OK, "{ui_status}");
    let repo_row = ui_status["repos"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["repo_id"] == "master-repo"))
        .ok_or("missing master-repo in /v1/status")?;
    assert_eq!(repo_row["git_sync"]["branch"], "master", "{repo_row}");
    assert_eq!(
        repo_row["git_sync"]["last_synced_git_sha"],
        expected.as_str(),
        "{repo_row}"
    );
    Ok(())
}

/// #319: when `[bridges.git] branch` IS explicitly configured, `auto_sync` honors it verbatim and
/// never silently substitutes the remote's default branch.
#[tokio::test]
async fn worker_honors_explicit_bridges_git_branch_verbatim()
-> Result<(), Box<dyn std::error::Error>> {
    let fx = setup_bare_master_repo(
        "explicit-branch",
        Some("[bridges.git]\nbranch = \"release\"\n"),
    )?;
    let (_stop, watch) = watch::channel(false);
    sync_and_record(&fx.state, &fx.entry, &watch);

    let failed = status(&fx.entry).ok_or("missing automatic sync status")?;
    assert_eq!(failed["last"]["outcome"], "error", "{failed}");
    assert_eq!(failed["last"]["stage"], "fetch", "{failed}");
    assert!(
        failed["last"]["error"]
            .as_str()
            .is_some_and(|detail| detail.contains("release")),
        "{failed}"
    );
    Ok(())
}

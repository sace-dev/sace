use crate::AppState;
use crate::registry::{RepoEntry, RepoRegistry};
use crate::sgp_http::SgpEnv;
use sace_engine::Clock;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::{sync::watch, task::JoinHandle};

#[cfg(test)]
mod default_branch_tests;

pub(crate) fn status_path(entry: &RepoEntry) -> PathBuf {
    entry
        .db_path
        .with_file_name(format!("{}.sync.json", entry.repo_id))
}

pub async fn run(state: AppState, mut stop: watch::Receiver<bool>) {
    let mut schedule = BTreeMap::<String, (u64, JoinHandle<()>)>::new();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            _ = tick.tick() => {}
        }
        let now = state.registry.clock().now_ms();
        let entries = state.registry.list();
        schedule.retain(|repo, (_, job)| {
            !job.is_finished()
                || entries
                    .iter()
                    .any(|entry| entry.repo_id == *repo && entry.auto_sync_secs.is_some())
        });
        for entry in entries {
            let Some(seconds) = entry
                .auto_sync_secs
                .filter(|seconds| (1..=86400).contains(seconds))
            else {
                continue;
            };
            if schedule
                .get(&entry.repo_id)
                .is_some_and(|(due, job)| *due > now || !job.is_finished())
            {
                continue;
            }
            let repo = entry.repo_id.clone();
            let state = state.clone();
            let cancel = stop.clone();
            let worker = tokio::spawn(async move {
                let job = move || sync_and_record(&state, &entry, &cancel);
                if let Err(error) = crate::heavy_lane::blocking(true, job).await {
                    eprintln!("sace-server: auto-sync task failed: {error}");
                }
            });
            schedule.insert(
                repo,
                (now.saturating_add(seconds.saturating_mul(1_000)), worker),
            );
        }
    }
    for (_, job) in schedule.into_values() {
        let _ = job.await;
    }
}

fn sync_and_record(state: &AppState, entry: &RepoEntry, cancel: &watch::Receiver<bool>) {
    let now = state.registry.clock().now_ms();
    let status = match sync_one(&state.registry, entry, cancel) {
        Ok(report) => {
            if let Some(commit) = &report.merge_commit {
                state.publish_commit(
                    &entry.repo_id,
                    &commit.commit_id,
                    "sace-auto-sync",
                    commit.written_symbols.iter().cloned().collect(),
                );
            }
            json!({
                "last_attempt_ms": now, "outcome": report.outcome, "git_sha": report.sync.git_to,
                "conflicts": report.conflicts,
            })
        }
        Err((step, error)) => {
            json!({ "last_attempt_ms": now, "outcome": "error", "stage": step, "error": error })
        }
    };
    if let Ok(bytes) = serde_json::to_vec(&status)
        && let Err(error) = crate::registry::write_atomic(&status_path(entry), &bytes)
    {
        eprintln!("sace-server: cannot record automatic Git sync status: {error}");
    }
}

fn sync_one(
    registry: &RepoRegistry,
    entry: &RepoEntry,
    cancel: &watch::Receiver<bool>,
) -> Result<sace_git::PullReport, (&'static str, String)> {
    let root = entry
        .repo_root
        .as_deref()
        .ok_or(("checkout", "registered checkout unavailable".into()))?;
    let handle = registry
        .open_or_get(&entry.repo_id)
        .map_err(|error| ("open repo", error.to_string()))?;
    let bridge = crate::repo_layout::git_bridge_strict(
        handle.store().as_ref(),
        &registry.config().data_dir,
        &entry.repo_id,
    )
    .map_err(|error| ("read [bridges.git]", error))?;
    let mut target = bridge.export_target();
    if bridge.remote.is_none() {
        // #219: as for `sace up`, an unset `[bridges.git] remote` means `origin`, else the
        // checkout's only remote. The tracking ref stays the default the import recorded its
        // Git cursor on.
        target.remote = crate::cli::git::upstream_remote(root, None)
            .map_err(|error| ("fetch", error.to_string()))?;
    }
    if bridge.branch.is_none()
        && let Some(branch) = sace_git::detect_default_branch(root, &target.remote)
    {
        // #319: resolve the repository's actual default branch when `[bridges.git] branch` is
        // unset, keeping `tracking_ref` on the ref the import recorded its Git cursor on.
        target.branch = branch;
    }
    let tip = fetch(
        root,
        &mut target,
        bridge.branch.is_none(),
        registry.clock().as_ref(),
        cancel,
    )
    .map_err(|error| ("fetch", error))?;
    let permit = registry
        .config()
        .scheduler
        .try_admit_source_sync()
        .map_err(|error| ("memory admission", error.to_string()))?;
    let _batch_scope = permit.source_sync_scope();
    let opts = sace_git::PullOptions {
        remote: &target.remote,
        remote_branch: &target.branch,
        tracking_ref: &target.tracking_ref,
        agent: "sace-auto-sync",
        ..sace_git::PullOptions::default()
    };
    sace_git::pr::apply_fetched_branch(
        &mut crate::cli::git::RepoGitHost(&handle),
        handle.adapter().as_ref(),
        root,
        &opts,
        &tip,
        None,
    )
    .map_err(|error| ("pull and merge", error.to_string()))
}

fn fetch(
    root: &Path,
    target: &mut sace_git::pr::GitTarget,
    allow_remote_fallback: bool,
    clock: &dyn Clock,
    cancel: &watch::Receiver<bool>,
) -> Result<String, String> {
    let url = crate::cli::git::origin_url(root, &target.remote)
        .map_err(|error| format!("unknown git remote `{}`: {error}", target.remote))?;
    let timeout = fetch_timeout_ms(
        std::env::var("SACE_AUTO_SYNC_FETCH_TIMEOUT_MS")
            .ok()
            .as_deref(),
    );
    let run_git = |args: &[&str], label: &str, capture_stdout: bool| -> Result<String, String> {
        let mut command = sace_host::command("git");
        command
            .current_dir(root)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_TERMINAL_PROMPT", "0")
            // Never a Git Credential Manager GUI prompt on a background fetch.
            .env("GCM_INTERACTIVE", "never")
            .args([
                "-c",
                "protocol.ext.allow=never",
                "-c",
                "core.hooksPath=/dev/null",
            ]);
        if std::env::var_os("GIT_SSH_COMMAND").is_none() {
            command.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
        }
        crate::cli::git::configure_daemon_git(url.trim_end(), &mut command)
            .map_err(|error| error.to_string())?;
        command
            .args(args)
            .stdout(if capture_stdout {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stderr(Stdio::piped());
        // Its own process group, so a timeout also ends `git-remote-https` / `ssh` children.
        let mut child = sace_host::spawn_in_group(&mut command)
            .map_err(|error| format!("start {label}: {error}"))?;
        let deadline = clock.now_ms().saturating_add(timeout);
        loop {
            if let Some(status) = child
                .try_wait()
                .map_err(|error| format!("wait for {label}: {error}"))?
            {
                if status.success() {
                    let stdout = child
                        .stdout
                        .take()
                        .map(|mut out| {
                            let mut buf = Vec::new();
                            let _ = std::io::Read::read_to_end(&mut out, &mut buf);
                            String::from_utf8_lossy(&buf).into_owned()
                        })
                        .unwrap_or_default();
                    return Ok(stdout);
                }
                let stderr = child
                    .stderr
                    .take()
                    .map(|mut err| {
                        let mut buf = Vec::new();
                        let _ = std::io::Read::read_to_end(&mut err, &mut buf);
                        String::from_utf8_lossy(&buf).trim().to_owned()
                    })
                    .unwrap_or_default();
                return Err(if stderr.is_empty() {
                    format!("{label} failed ({status})")
                } else {
                    format!("{label} failed ({status}): {stderr}")
                });
            }
            // `serve` awaits this worker on shutdown: a stop request (or a dropped sender) ends
            // the fetch now instead of after its deadline.
            let stopping = *cancel.borrow() || cancel.has_changed().is_err();
            if stopping || clock.now_ms() >= deadline {
                sace_host::kill_tree(&mut child);
                let _ = child.wait();
                return Err(if stopping {
                    format!("{label} cancelled: server stopping")
                } else {
                    format!("{label} timed out after {timeout} ms")
                });
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let fetch_ref = |branch: &str| -> Result<String, String> {
        let target_ref = format!("refs/sace/remotes/{}/{branch}", target.remote);
        let refspec = format!("+refs/heads/{branch}:{target_ref}");
        run_git(
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                "--refmap=",
                "--",
                &target.remote,
                &refspec,
            ],
            "git fetch",
            false,
        )?;
        Ok(target_ref)
    };
    let target_ref = match fetch_ref(&target.branch) {
        Ok(target_ref) => target_ref,
        Err(error) if allow_remote_fallback && sace_git::is_missing_remote_ref_error(&error) => {
            let remote = sace_git::GitRemote::new(&target.remote).map_err(|e| e.to_string())?;
            let detected = run_git(
                &["ls-remote", "--symref", "--", remote.as_str(), "HEAD"],
                "git ls-remote",
                true,
            )
            .ok()
            .and_then(|stdout| sace_git::parse_ls_remote_symref_head(&stdout));
            if let Some(branch) = detected.filter(|branch| *branch != target.branch) {
                target.branch = branch;
                fetch_ref(&target.branch)?
            } else {
                return Err(error);
            }
        }
        Err(error) => return Err(error),
    };
    let rev = sace_host::command("git")
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .args(["rev-parse", "--verify", &format!("{target_ref}^{{commit}}")])
        .output()
        .map_err(|error| format!("resolve fetched commit: {error}"))?;
    if !rev.status.success() {
        return Err(format!(
            "resolve fetched commit failed: {}",
            String::from_utf8_lossy(&rev.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&rev.stdout).trim().to_owned())
}

pub(crate) fn status(entry: &RepoEntry) -> Option<Value> {
    entry.auto_sync_secs.map(|seconds| {
        let last = std::fs::read(status_path(entry))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        json!({ "interval_secs": seconds, "last": last })
    })
}

/// Default deadline of one background `git fetch`: a large repository's first fetch over a slow
/// link needs minutes (a 30 s cap killed it every cycle, so it never completed).
const FETCH_TIMEOUT: Duration = Duration::from_mins(10);

/// The background fetch deadline in ms: `SACE_AUTO_SYNC_FETCH_TIMEOUT_MS` (a positive integer),
/// else [`FETCH_TIMEOUT`].
fn fetch_timeout_ms(raw: Option<&str>) -> u64 {
    u64::try_from(sace_host::timeout_from_value(raw, FETCH_TIMEOUT).as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::{fetch_timeout_ms, run, status_path};
    use crate::auth::TokenStore;
    use crate::metrics::ServerMetrics;
    use crate::registry::{RegistryConfig, RepoRegistry};
    use crate::{AppState, ServerConfig};
    use sace_engine::Clock;
    use std::fs;
    use std::path::{Path, PathBuf};

    use std::sync::Arc;
    use std::time::Duration;
    use tokio::sync::watch;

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

    /// #221: the background fetch deadline defaults to minutes, not 30 s, and is configurable.
    #[test]
    fn fetch_timeout_defaults_to_ten_minutes_and_takes_an_override() {
        assert_eq!(fetch_timeout_ms(None), 600_000);
        assert_eq!(fetch_timeout_ms(Some("1800000")), 1_800_000);
        assert_eq!(fetch_timeout_ms(Some("0")), 600_000);
        assert_eq!(fetch_timeout_ms(Some("soon")), 600_000);
    }

    /// #219: `[bridges.git] remote` is unset and the checkout's only remote is `upstream` (no
    /// `origin`): the worker fetches `upstream` onto the tracking ref the import recorded.
    #[tokio::test]
    async fn worker_syncs_the_only_remote_when_the_bridge_remote_is_unset()
    -> Result<(), Box<dyn std::error::Error>> {
        let id = sace_sgp::SystemClock.now_ms();
        let scratch = Scratch(
            std::env::temp_dir().join(format!("sace-auto-sync-only-{}-{id}", std::process::id())),
        );
        let remote = scratch.0.join("remote");
        fs::create_dir_all(&remote)?;
        git(&remote, &["init", "-b", "main"])?;
        fs::write(remote.join("README.md"), "# Initial\n")?;
        git(&remote, &["add", "--all"])?;
        let commit = |message| {
            git(
                &remote,
                &[
                    "-c",
                    "user.name=SACE Test",
                    "-c",
                    "user.email=sace@example.invalid",
                    "commit",
                    "-m",
                    message,
                ],
            )
        };
        commit("initial")?;
        git(
            &scratch.0,
            &["clone", "--origin", "upstream", "remote", "local"],
        )?;
        let checkout = scratch.0.join("local");
        let config = RegistryConfig::new(scratch.0.join("data"));
        let registry = Arc::new(RepoRegistry::open(config, Arc::new(sace_sgp::SystemClock))?);
        let mut entry = registry.new_entry(
            "only",
            Some(checkout.clone()),
            vec![
                ("config".into(), vec!["builtin".into()]),
                ("markdown".into(), vec!["builtin".into()]),
            ],
        )?;
        entry.auto_sync_secs = Some(1);
        registry.import_configured_repo(entry.clone(), &checkout, "test")?;
        fs::write(remote.join("README.md"), "# Updated\n")?;
        git(&remote, &["add", "--all"])?;
        commit("update")?;
        let expected = git(&remote, &["rev-parse", "HEAD"])?;
        let state = AppState::new(
            ServerConfig::default(),
            Arc::new(TokenStore::new()),
            registry,
            Arc::new(ServerMetrics::new()),
        );
        let (_stop, watch) = watch::channel(false);
        super::sync_and_record(&state, &entry, &watch);
        let synced = super::status(&entry).ok_or("missing automatic sync status")?;
        assert_eq!(synced["last"]["git_sha"], expected.as_str(), "{synced}");
        Ok(())
    }

    /// The checkout's only remote is `upstream` and `sace.toml` says so (`[bridges.git]`), and it
    /// excludes `vendor/**`: the worker fetches and pulls `upstream` and never imports the
    /// excluded Markdown file the update adds (the overlay takes the router's path scope).
    #[tokio::test]
    async fn worker_syncs_a_registered_repo_with_its_sace_toml_without_moving_its_checkout()
    -> Result<(), Box<dyn std::error::Error>> {
        let id = sace_sgp::SystemClock.now_ms();
        let scratch = Scratch(
            std::env::temp_dir().join(format!("sace-auto-sync-{}-{id}", std::process::id())),
        );
        let remote = scratch.0.join("remote");
        fs::create_dir_all(&remote)?;
        git(&remote, &["init", "-b", "main"])?;
        fs::write(remote.join("README.md"), "# Initial\n")?;
        fs::write(
            remote.join("sace.toml"),
            "[repo]\nexclude = [\"vendor/**\"]\n\n[bridges.git]\nremote = \"upstream\"\n",
        )?;
        git(&remote, &["add", "--all"])?;
        let commit = |message| {
            git(
                &remote,
                &[
                    "-c",
                    "user.name=SACE Test",
                    "-c",
                    "user.email=sace@example.invalid",
                    "commit",
                    "-m",
                    message,
                ],
            )
        };
        commit("initial")?;
        git(
            &scratch.0,
            &["clone", "--origin", "upstream", "remote", "local"],
        )?;
        let checkout = scratch.0.join("local");
        let baseline = git(&checkout, &["rev-parse", "HEAD"])?;
        let config = RegistryConfig::new(scratch.0.join("data"));
        let registry = RepoRegistry::open(config.clone(), Arc::new(sace_sgp::SystemClock))?;
        let mut entry = registry.new_entry(
            "test",
            Some(checkout.clone()),
            vec![
                ("config".into(), vec!["builtin".into()]),
                ("markdown".into(), vec!["builtin".into()]),
            ],
        )?;
        entry.auto_sync_secs = Some(1);
        registry.import_configured_repo(entry.clone(), &checkout, "test")?;
        {
            use sace_engine::ObjectStore as _;
            let store = sace_store_sqlite::SqliteStore::open(&entry.db_path, 16)?;
            let cursor = store.get_git_ref_cursor("upstream-main")?;
            assert_eq!(cursor.as_ref().map(|(sha, _)| sha), Some(&baseline));
        }
        let registry = Arc::new(RepoRegistry::open(config, Arc::new(sace_sgp::SystemClock))?);
        assert_eq!(
            registry
                .get_entry("test")
                .ok_or("saved repo missing")?
                .auto_sync_secs,
            Some(1)
        );
        fs::write(remote.join("README.md"), "# Updated\n")?;
        fs::create_dir_all(remote.join("vendor"))?;
        fs::write(remote.join("vendor").join("notes.md"), "# Vendored\n")?;
        git(&remote, &["add", "--all"])?;
        commit("update")?;
        let expected = git(&remote, &["rev-parse", "HEAD"])?;
        let state = AppState::new(
            ServerConfig::default(),
            Arc::new(TokenStore::new()),
            registry,
            Arc::new(ServerMetrics::new()),
        );
        let (stop, watch) = watch::channel(false);
        let task = tokio::spawn(run(state.clone(), watch));
        let updated = tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                let found = fs::read(status_path(&entry))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
                if found.as_ref().and_then(|value| value["git_sha"].as_str()) == Some(&expected) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await;
        stop.send_replace(true);
        task.await?;
        updated?;
        assert_eq!(git(&checkout, &["rev-parse", "HEAD"])?, baseline);
        let store = sace_store_sqlite::SqliteStore::open(&entry.db_path, 16)?;
        let (_, paths) = crate::repo_layout::snapshot_config_text(&store, "main")?;
        assert!(paths.contains("README.md"), "{paths:?}");
        assert!(
            !paths.contains("vendor/notes.md"),
            "an excluded path was imported: {paths:?}"
        );
        git(
            &checkout,
            &["remote", "set-url", "upstream", "./missing-origin"],
        )?;
        let (_stop2, watch2) = watch::channel(false);
        super::sync_and_record(&state, &entry, &watch2);
        let failed = super::status(&entry).ok_or("missing automatic sync error")?;
        assert_eq!(failed["last"]["stage"], "fetch");
        assert!(
            failed["last"]["error"]
                .as_str()
                .is_some_and(|detail| detail.contains("missing-origin")),
            "{failed}"
        );
        Ok(())
    }
}

use super::client::LocalDaemonClient;
use super::{Options, Result, daemon, detection, git, project, write_private};
use crate::auth::Role;
use crate::import_manifest::{IgnoreSuggestion, ImportManifest, PathsSummary};
use serde_json::{Value, json};
use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(super) fn project_token(home: &Path, repo: &str) -> Result<PathBuf> {
    crate::registry::validate_repo_id(repo)?;
    Ok(home.join("projects").join(format!("{repo}.token")))
}

async fn wait_import(api: &LocalDaemonClient, repo: &str) -> Result<Option<ImportManifest>> {
    let url = format!("/v1/repos/{repo}/import-status");
    tokio::time::timeout(Duration::from_mins(30), async {
        loop {
            let status = api.get(&url).await?;
            match status.pointer("/import/state").and_then(Value::as_str) {
                Some("succeeded") => {
                    return status
                        .pointer("/import/import_manifest")
                        .cloned()
                        .map(serde_json::from_value)
                        .transpose()
                        .map_err(Into::into);
                }
                Some("failed") => {
                    let message = status
                        .pointer("/import/error")
                        .and_then(Value::as_str)
                        .unwrap_or("import failed");
                    return Err(message.to_string().into());
                }
                Some("running") => tokio::time::sleep(Duration::from_millis(200)).await,
                _ => return Err("unexpected import status".into()),
            }
        }
    })
    .await?
}

pub(super) async fn up(home: &Path, args: &Options<'_>) -> Result<()> {
    let configure_options = project::ConfigureOptions {
        write_agent_md: !args.flag("no-agent-md"),
        red_team: args.flag("red-team"),
    };
    configure_options.validate()?;
    let _lock = daemon::lock(home)?;
    let target = args.positional.first().copied().unwrap_or(".");
    let repo = args.value("repo");
    let token = args.value("token").map(ToString::to_string);
    let token_env = args.value("token-env").map(std::env::var).transpose()?;
    let prompt = args.flag("prompt");
    if usize::from(token.is_some()) + usize::from(token_env.is_some()) + usize::from(prompt) > 1 {
        return Err("choose one of --token, --token-env, or --prompt".into());
    }
    let token = token.or(token_env);
    let data_dir = home.join("data");
    let (repo, root, bridge_remote) = if Path::new(target).exists() {
        let (repo, root) = git::checkout(target, repo, home)?;
        project::validate_project_root(&root)?;
        let bridge_remote = git::configured_remote(&root, &data_dir, &repo)?;
        if token.is_some() || prompt {
            let remote = git::upstream_remote(&root, bridge_remote.as_deref())?;
            git::save_credential(
                home,
                &git::origin_url(&root, &remote)?,
                token,
                prompt,
                args.value("username"),
            )?;
        }
        (repo, root, bridge_remote)
    } else {
        git::save_credential(home, target, token, prompt, args.value("username"))?;
        let (repo, root) = git::checkout(target, repo, home)?;
        let bridge_remote = git::configured_remote(&root, &data_dir, &repo)?;
        (repo, root, bridge_remote)
    };
    let api = daemon::start(home).await?;
    let count = api.get("/v1/repos").await?;
    let found = count["repos"].as_array().and_then(|rows| {
        rows.iter().find(|row| {
            row["repo_id"]
                .as_str()
                .is_some_and(|id| id.eq_ignore_ascii_case(&repo))
        })
    });
    let manifest = if let Some(found) = found {
        if found["repo_id"].as_str() != Some(&repo)
            || found["repo_root"].as_str().map(Path::new) != Some(root.as_path())
        {
            return Err(
                "that repository id is registered for another checkout. Choose --repo <id>".into(),
            );
        }
        found
            .get("import_manifest")
            .cloned()
            .map(serde_json::from_value)
            .transpose()?
    } else {
        offer_setup_ignores(&root, args.flag("add-suggested-ignores"), args.flag("json"))?;
        let report = detection::detect(&root, home)?;
        report.show_missing();
        let seconds = args
            .value("auto-sync-secs")
            .map_or(Ok(30), str::parse::<u64>)?;
        if seconds > 86400 {
            return Err("--auto-sync-secs must be between 0 and 86400".into());
        }
        let auto_sync_secs = (seconds > 0
            && git::upstream_remote(&root, bridge_remote.as_deref()).is_ok()
            && sace_git::clean_head_sha(&root).is_some())
        .then_some(seconds);
        let request = json!({
            "repo_id": repo,
            "repo_root": root,
            "adapters": report.adapters(),
            "import": true,
            "async_import": true,
            "auto_sync_secs": auto_sync_secs,
        });
        api.post("/v1/repos", &request).await?;
        wait_import(&api, &repo).await?
    };
    connect_with_options(home, &root, &repo, configure_options)?;
    if args.flag("json") {
        let mut reply = json!({ "repo_id": repo, "repo_root": root });
        if let Some(manifest) = manifest {
            reply["import_manifest"] = json!(manifest);
        }
        println!("{reply}");
    } else {
        if let Some(manifest) = &manifest {
            print_manifest(manifest);
        }
        #[cfg(feature = "experimental-ui")]
        println!(
            "SACE is serving {repo} from {} (run `sace ui` to open the dashboard)",
            root.display()
        );
        #[cfg(not(feature = "experimental-ui"))]
        println!(
            "SACE is serving {repo} from {} (run `sace status` to inspect the daemon)",
            root.display()
        );
    }
    Ok(())
}

fn print_manifest(manifest: &ImportManifest) {
    println!("Initial import indexed {} files", manifest.indexed_files);
    for (language, count) in &manifest.languages {
        println!(
            "  {language:<16} {:>7} files  {:>8} symbols",
            count.files, count.symbols
        );
    }
    print_paths("Git ignore", &manifest.gitignored);
    print_paths(".saceignore", &manifest.saceignored);
    print_paths("Structural exclusions", &manifest.structural);
    if manifest.tracked_inventory_available {
        print_paths(
            "Tracked paths without graph entries",
            &manifest.skipped_tracked,
        );
        print_paths(
            "  Binary or non-UTF-8 content",
            &manifest.binary_or_non_utf8_tracked,
        );
        print_paths("  Above adapter byte cap", &manifest.over_limit_tracked);
        print_paths(
            "  Rejected filesystem paths",
            &manifest.filesystem_rejected_tracked,
        );
        print_paths("  Other unindexed files", &manifest.other_unindexed_tracked);
        if manifest.non_utf8_tracked_names > 0 {
            println!(
                "  {} tracked paths have non-UTF-8 names",
                manifest.non_utf8_tracked_names
            );
        }
    }
    if let Some(error) = &manifest.discovery_error {
        eprintln!("sace: import coverage could not be fully measured: {error}");
    }
    if !manifest.suggested_ignores.is_empty() {
        print_suggestions(&manifest.suggested_ignores);
        eprintln!(
            "Add selected rules to .saceignore, preview with sace ignore sync, and apply with --apply."
        );
    }
}

fn print_paths(label: &str, summary: &PathsSummary) {
    println!("{label:<31} {:>7} paths", summary.count);
    if !summary.top_directories.is_empty() {
        let directories = summary
            .top_directories
            .iter()
            .map(|dir| format!("{:?} ({})", dir.path, dir.files))
            .collect::<Vec<_>>();
        println!("  Top directories {}", directories.join(", "));
    }
    if !summary.sample_paths.is_empty() {
        println!("  Sample paths {:?}", summary.sample_paths);
    }
}

fn print_suggestions(suggestions: &[IgnoreSuggestion]) {
    eprintln!("Review these tracked paths that may contain generated or vendored files:");
    for entry in suggestions {
        eprintln!(
            "  {}  ({} tracked files)",
            entry.pattern, entry.tracked_files
        );
    }
}

fn offer_setup_ignores(root: &Path, requested: bool, json: bool) -> Result<()> {
    let interactive = !json && std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    if !requested && !interactive {
        return Ok(());
    }
    let suggestions = crate::import_manifest::setup_suggestions(root)?;
    if suggestions.is_empty() {
        return Ok(());
    }
    print_suggestions(&suggestions);
    if !requested {
        eprint!("Add all listed rules to the repository's .saceignore before import? [y/N] ");
        std::io::stderr().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            return Ok(());
        }
    }
    append_suggested_ignores(root, &suggestions)
}

fn append_suggested_ignores(root: &Path, suggestions: &[IgnoreSuggestion]) -> Result<()> {
    let path = root.join(".saceignore");
    let mut existing = sace_git::read_ignore_policy(root)?.unwrap_or_default();
    if !existing.is_empty() && !existing.ends_with(b"\n") {
        existing.push(b'\n');
    }
    for entry in suggestions {
        existing.extend_from_slice(entry.pattern.as_bytes());
        existing.push(b'\n');
    }
    write_private(&path, &existing)
}

// @sace-calls connect_with_options
pub(super) async fn connect_registered(home: &Path, args: &[String]) -> Result<()> {
    let options = Options::parse(args, &["no-agent-md", "red-team"], &["repo"], 1)?;
    let configure_options = project::ConfigureOptions {
        write_agent_md: !options.flag("no-agent-md"),
        red_team: options.flag("red-team"),
    };
    configure_options.validate()?;
    let _lock = daemon::lock(home)?;
    let status = daemon::status(home).await?;
    let repo = super::select_repo(&status, options.value("repo"))?;
    let root = status["repos"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|row| row["repo_id"].as_str() == Some(repo))
        })
        .and_then(|row| row["repo_root"].as_str())
        .ok_or("registered repo has no checkout")?;
    connect_with_options(home, Path::new(root), repo, configure_options)
}

#[cfg(test)]
// @sace-calls connect_with_options
pub(super) fn connect(home: &Path, root: &Path, repo: &str, write_agent_md: bool) -> Result<()> {
    connect_with_options(
        home,
        root,
        repo,
        project::ConfigureOptions {
            write_agent_md,
            red_team: false,
        },
    )
}

pub(super) fn connect_with_options(
    home: &Path,
    root: &Path,
    repo: &str,
    options: project::ConfigureOptions,
) -> Result<()> {
    let path = project_token(home, repo)?;
    if !path.is_file() {
        let token = daemon::mint(home, "sace-local-agent", Role::Commit, repo)?;
        write_private(&path, token.as_bytes())?;
    }
    project::configure_with_options(root, options)
}

#[cfg(test)]
mod red_team_tests {
    use super::{Options, Result, connect_registered, project, up};
    use sace_host::ScratchDir;

    fn assert_conflict_error(err: &dyn std::fmt::Display) {
        let msg = err.to_string();
        assert!(
            msg.contains("--red-team") && msg.contains("--no-agent-md"),
            "expected flag conflict error, got: {msg}"
        );
    }

    #[tokio::test]
    async fn rejects_red_team_combined_with_no_agent_md_across_all_entrypoints() -> Result<()> {
        let root = ScratchDir::new("red-team-conflict-root")?;
        let conflicting = project::ConfigureOptions {
            write_agent_md: false,
            red_team: true,
        };
        let err = project::configure_with_options(root.path(), conflicting)
            .expect_err("configure_with_options must reject --red-team + --no-agent-md");
        assert_conflict_error(err.as_ref());
        for untouched in ["AGENTS.md", ".agents", ".claude", ".cursor"] {
            assert!(
                !root.path().join(untouched).exists(),
                "rejected configure_with_options must not create {untouched}"
            );
        }

        let home = ScratchDir::new("red-team-conflict-home")?;
        let connect_args: Vec<String> = ["--no-agent-md", "--red-team"]
            .into_iter()
            .map(ToString::to_string)
            .collect();
        let err = connect_registered(home.path(), &connect_args)
            .await
            .expect_err("sace connect must reject --red-team + --no-agent-md before daemon call");
        assert_conflict_error(err.as_ref());
        assert_eq!(std::fs::read_dir(home.path())?.count(), 0);

        let up_args: Vec<String> = ["--no-agent-md", "--red-team"]
            .into_iter()
            .map(ToString::to_string)
            .collect();
        let parsed = Options::parse(
            &up_args,
            &["prompt", "json", "no-agent-md", "red-team"],
            &["repo", "token", "token-env", "username", "auto-sync-secs"],
            1,
        )?;
        let err = up(home.path(), &parsed)
            .await
            .expect_err("sace up must reject --red-team + --no-agent-md before daemon start");
        assert_conflict_error(err.as_ref());
        assert_eq!(std::fs::read_dir(home.path())?.count(), 0);
        Ok(())
    }
}

use std::process::ExitCode;

mod detection;

use std::path::PathBuf;

mod client;
mod client_net;
#[cfg(test)]
mod client_net_tests;
mod daemon;
mod deps_cmd;
mod files;
mod hook_guard;
mod ignore;
mod impacted;
mod init_skills;
mod new_cmd;

use std::path::Path;

mod cache;
mod options;
mod uninstall;
mod up;

use options::Options;

pub(crate) mod git;
mod project;
pub mod sgp_cli;
mod sgp_cmd;
mod share;

#[cfg(feature = "experimental-ui")]
mod ui;

pub use share::serve_shared;

#[tokio::main]
pub async fn entry(args: &[String]) -> ExitCode {
    crate::tls::install_crypto_provider();
    let Some((command, args)) = args.split_first() else {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    };
    match command.as_str() {
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        "-V" | "--version" => {
            println!("sace {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        // Forwards the exit code of the test command it runs (`--run`).
        "impacted-tests" => return impacted::entry(args.to_vec()).await,
        "down" if args.is_empty() => {}
        "doctor" | "status" | "stats" | "up" | "init" | "connect" | "pr" | "diff" | "share"
        | "join" | "service" | "uninstall" | "cache" | "new" | "deps" | "ui" | "dashboard"
        | "sgp" | "agent" | "ignore" | "files" => {}
        _ => {
            eprintln!("sace: unknown command or arguments. See sace --help.");
            return ExitCode::from(2);
        }
    }
    if let Err(error) = run(command, args).await {
        eprintln!("sace: {error}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub fn home() -> std::result::Result<PathBuf, Box<dyn std::error::Error + Send + Sync>> {
    if let Some(path) = std::env::var_os("SACE_HOME") {
        return Ok(std::path::absolute(path)?);
    }
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .ok_or("cannot locate your home directory, set SACE_HOME")?;
    Ok(PathBuf::from(home).join(".sace"))
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::registry::write_atomic(path, bytes)?;
    Ok(())
}

const USAGE: &str = "\
sace <command> [options]\n\n\
  up [path-or-url] [--no-agent-md] [--red-team] [--add-suggested-ignores]\n\
                  Start the daemon and register a local workspace or Git remote\n\
  new <name> [--template empty|typescript|react|nextjs|angular|rust|python] [--description <text>]\n\
                  [--init-git] [--url <url>] [--token <tok>] [--json]  Create a zero-Git project\n\
  deps add|remove <pkg>... | deps sync [--dev] [--manager <pm>] [--repo <id>] [--branch <ref>]\n\
                  [--url <url>] [--token <tok>] [--json]  Manage dependencies as SACE commits\n\
  share [--repo <id>]  Print an invitation for another computer\n\
  join <invite>   Connect this project to a shared repository and install agent setup\n\
  connect [--repo <id>] [--no-agent-md] [--red-team]\n\
                  Install repo-scoped sgp hooks, agent rules, and onboarding skills\n\
                  --no-agent-md skips writing agent rule files; --red-team adds the opt-in Red-Team Gate.\n\
  agent list | agent template <worker|reviewer|fixer|verifier|consolidator> [--agent <id>] [--repo <id>]\n\
                  [--task <text>] [--scope <paths>] [--json]  Built-in agent prompt templates\n\
  sgp [--file <path> | --json <str>] [--server <url>] [--repo <id>] [--token-file <path>]\n\
                  Run an SGP pipeline (uses stdin by default)\n\
  pr              Export a pull request through the daemon\n\
  diff [commit | from..to]  Review committed symbol changes [--repo <id>] [--path-prefix <path>]\n\
  impacted-tests [path] [--base <ref>] [--suite <name>] [--json] [--run] [--rebuild]\n\
                  Narrow each sace.toml test suite to the tests the symbol graph says the\n\
                  changes since the merge base with --base (default origin/main) can reach\n\
  doctor [path] [--json] Detect project adapters and check the daemon\n\
  ignore sync [--apply] [--prune] [--repo <id>] [--json]\n\
                  Preview or commit .saceignore changes to the graph\n\
  ignore explain <path> [--root <dir>] [--json]\n\
                  Show the rule governing a workspace path\n\
  files list | files read <path> | files refresh [--ref <revision>] [--repo <id>]\n\
                  List, read, or refresh the source inventory\n\
  status [--json] List repositories on the local daemon\n\
  ui [--url <url>] [--data-dir <dir>] [--token <tok>] [--no-open] [--copy] [--json]\n\
                  Open the Swarm Observatory dashboard (alias: dashboard)\n\
  stats [--since <duration>] [--repo <id>] [--agent <id>] [--file <path>] [--json]\n\
                  Summarize local tool activity\n\
  cache <stats|clear|prune|export|import> [--repo <id>] [--db <path>] [--json]\n\
                  Inspect, prune, clear, export, or import the per-repo test cache\n\
  down            Stop the managed daemon\n\
  service         Manage the per-user server\n\
  uninstall       Remove SACE services, binaries, sessions, and optional data/project setup\n\
  server          Run the low-level server commands";

async fn run(command: &str, args: &[String]) -> Result<()> {
    if command == "agent" {
        return agent_templates::run(args);
    }
    let home = home()?;
    match command {
        "service" => crate::service::run(args)?,
        // @sace-calls run
        "uninstall" => uninstall::run(&home, args).await?,
        // @sace-calls run
        "cache" => cache::run(&home, args).await?,
        "ignore" => ignore::run(&home, args).await?,
        "files" => files::run(&home, args).await?,
        "up" | "init" => {
            let options = Options::parse(
                args,
                &[
                    "prompt",
                    "json",
                    "no-agent-md",
                    "red-team",
                    "add-suggested-ignores",
                ],
                &["repo", "token", "token-env", "username", "auto-sync-secs"],
                1,
            )?;
            up::up(&home, &options).await?;
        }
        "connect" => up::connect_registered(&home, args).await?,
        "new" => new_cmd::run(&home, args).await?,
        "deps" => deps_cmd::run(&home, args).await?,
        "sgp" => sgp_cmd::run(&home, args).await?,
        "pr" => pr(&home, args).await?,
        "diff" => diff(&home, args).await?,
        "ui" | "dashboard" => {
            #[cfg(feature = "experimental-ui")]
            {
                let options = Options::parse(
                    args,
                    &["no-open", "copy", "json"],
                    &["url", "data-dir", "token"],
                    0,
                )?;
                ui::ui(&home, &options).await?;
            }
            #[cfg(not(feature = "experimental-ui"))]
            {
                let _ = (&home, args);
                println!(
                    "The SACE Web UI is deferred to v0.2 and is not included in this build.\n\
                     Use `sace status` or `sgp` for CLI inspection, or rebuild with `--features experimental-ui`."
                );
            }
        }
        "stats" => stats(&home, args)?,
        "share" => {
            let options = Options::parse(args, &[], &["repo", "host"], 0)?;
            share::share(&home, &options).await?;
        }
        "join" => {
            let options = Options::parse(args, &[], &[], 1)?;
            let invite = options
                .positional
                .first()
                .ok_or("join needs an invitation URI")?;
            share::join(&home, invite).await?;
        }
        "status" => {
            Options::parse(args, &["json"], &[], 0)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&daemon::status(&home).await?)?
            );
        }
        "down" => daemon::down(&home).await?,
        "doctor" => {
            let options = Options::parse(args, &["json"], &[], 1)?;
            let root = options
                .positional
                .first()
                .map_or_else(std::env::current_dir, |path| Ok(PathBuf::from(*path)))?;
            let report = detection::detect(&root, &home)?;
            report.show_missing();
            let daemon_status = daemon::status(&home).await.ok();
            let live = daemon_status.is_some();
            let diagnostics = daemon_status
                .as_ref()
                .and_then(|status| status.get("diagnostics"))
                .cloned();
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "project": report,
                    "test_suites": detection::test_suites(&root),
                    "daemon_live": live,
                    "diagnostics": diagnostics,
                }))?
            );
        }
        _ => return Err("unknown command".into()),
    }
    Ok(())
}

fn stats(home: &Path, args: &[String]) -> Result<()> {
    use crate::telemetry::{self, StatsFilter};
    use sace_engine::Clock as _;

    let options = Options::parse(args, &["json"], &["since", "repo", "agent", "file"], 0)?;
    let since_ms = if let Some(duration) = options.value("since") {
        let elapsed = telemetry::parse_duration_ms(duration)
            .ok_or("invalid --since duration, expected minutes, hours, or days (e.g. 24h)")?;
        Some(sace_sgp::SystemClock.now_ms().saturating_sub(elapsed))
    } else {
        None
    };
    let path = options
        .value("file")
        .map_or_else(|| telemetry::log_path(&home.join("data")), PathBuf::from);
    let events = telemetry::read_events(&path)?;
    let report = telemetry::summarize(
        &events,
        StatsFilter {
            since_ms,
            repo: options.value("repo"),
            agent: options.value("agent"),
        },
    );
    if options.flag("json") {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", telemetry::format_report(&report));
    }
    Ok(())
}

pub(crate) fn select_repo<'a>(
    status: &'a serde_json::Value,
    explicit: Option<&str>,
) -> Result<&'a str> {
    let root = sace_host::canonical_plain(&std::env::current_dir()?)?;
    select_repo_in(status, explicit, &root, true)
}

async fn pr(home: &Path, args: &[String]) -> Result<()> {
    let options = Options::parse(
        args,
        &["stack", "draft", "dry-run", "no-push", "no-open-pr"],
        &[
            "repo",
            "ref",
            "commits",
            "agent",
            "groups",
            "branch-prefix",
            "title",
        ],
        0,
    )?;
    let api = client::LocalDaemonClient::local(home)?;
    let repo = api.repo(options.value("repo")).await?;
    let dry_run = options.flag("dry-run");
    let commits: Option<Vec<_>> = options
        .value("commits")
        .map(|items| items.split(',').collect());
    let groups: Option<Vec<Vec<String>>> = options
        .value("groups")
        .map(serde_json::from_str)
        .transpose()?;
    let request = serde_json::json!({
        "ref": options.value("ref"), "commits": commits, "agent": options.value("agent"),
        "stack": options.flag("stack"), "groups": groups, "branch_prefix": options.value("branch-prefix"),
        "title": options.value("title"), "draft": options.flag("draft"), "dry_run": dry_run,
        "push": !dry_run && !options.flag("no-push"),
        "open_pr": !dry_run && !options.flag("no-push") && !options.flag("no-open-pr"),
    });
    let path = format!("/v1/repos/{repo}/git/pr");
    // An older daemon without the route answers 404: export in-process instead.
    let report = match api.post_if_found(&path, &request).await? {
        Some(report) => report,
        None => local_pr(home, &repo, request).await?,
    };
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

async fn local_pr(
    home: &Path,
    repo: &str,
    request: serde_json::Value,
) -> Result<serde_json::Value> {
    let data = home.join("data");
    let repo = repo.to_string();
    tokio::task::spawn_blocking(move || {
        let registry = crate::registry::RepoRegistry::open(
            crate::registry::RegistryConfig::new(data),
            std::sync::Arc::new(sace_sgp::SystemClock),
        )?;
        let entry = registry
            .get_entry(&repo)
            .ok_or("registered repo not found")?;
        let root = entry
            .repo_root
            .as_deref()
            .ok_or("registered repo has no checkout")?;
        let mut store = sace_store_sqlite::SqliteStore::open(
            &entry.db_path,
            registry.config().store_cache_cap,
        )?;
        let request = serde_json::from_value(request)?;
        // `[bridges.git]` overlaid by local.toml; either file being invalid refuses the export.
        let defaults =
            crate::repo_layout::git_bridge_strict(&store, &registry.config().data_dir, &repo)?
                .export_target_for_pr(root, false)?;
        let adapter = crate::registry::spawn_adapters_checked(&entry.adapters, Some(root), false)?;
        let mut host: &mut dyn sace_engine::ObjectStore = &mut store;
        let (report, ()) = sace_sgp::SgpServer::export_pr_checked(
            &mut host,
            adapter.as_ref(),
            root,
            &request,
            &defaults,
            None,
            |_, _| Ok(((), None)),
        )?;
        Ok(serde_json::json!({ "ok": true, "repo": repo, "report": report }))
    })
    .await?
}

fn diff_query(target: Option<&str>, path_prefix: Option<&str>) -> Result<String> {
    use crate::git_client::encode_component;

    let mut params = Vec::new();
    if let Some(target) = target {
        if let Some((from, to)) = target.split_once("..") {
            if from.is_empty() || to.is_empty() || to.starts_with('.') || to.contains("..") {
                return Err("expected a range in the form from..to".into());
            }
            params.push(format!("from={}", encode_component(from)));
            params.push(format!("to={}", encode_component(to)));
        } else {
            params.push(format!("commit={}", encode_component(target)));
        }
    }
    if let Some(prefix) = path_prefix {
        params.push(format!("path_prefix={}", encode_component(prefix)));
    }
    Ok(params.join("&"))
}

async fn diff(home: &Path, args: &[String]) -> Result<()> {
    let options = Options::parse(args, &[], &["repo", "path-prefix"], 1)?;
    let query = diff_query(
        options.positional.first().copied(),
        options.value("path-prefix"),
    )?;
    let api = client::LocalDaemonClient::local(home)?;
    let repo = api.repo(options.value("repo")).await?;
    let path = if query.is_empty() {
        format!("/v1/repos/{repo}/diff")
    } else {
        format!("/v1/repos/{repo}/diff?{query}")
    };
    let response = api.get(&path).await?;
    print_diff(&response["result"])
}

fn print_diff(result: &serde_json::Value) -> Result<()> {
    let symbols = result["symbols"]
        .as_array()
        .ok_or("response has no symbol diffs")?;
    let imports = result["imports"]
        .as_array()
        .ok_or("response has no import diffs")?;
    let truncated = result["truncated"] == true;
    for entry in symbols.iter().chain(imports) {
        let path = entry["path"].as_str().unwrap_or("?");
        let name = entry["name"].as_str().unwrap_or("Imports");
        let status = entry["status"]
            .as_str()
            .map_or_else(String::new, |s| format!(" ({s})"));
        let badge = if entry["contract_changed"] == true {
            " [CONTRACT CHANGED]"
        } else {
            ""
        };
        println!("{path} · {name}{status}{badge}");
        if let Some(diff) = entry["diff"].as_str().filter(|diff| !diff.is_empty()) {
            print!("{diff}");
        }
        println!();
    }
    if truncated {
        eprintln!("Diff truncated. Narrow it with --path-prefix.");
    } else if symbols.is_empty() && imports.is_empty() {
        println!("No changes.");
    }
    Ok(())
}

/// The registered repository `explicit` names, else the one whose checkout most deeply
/// contains `root`, else (only when `only_fallback`) the sole registered repository.
pub(crate) fn select_repo_in<'a>(
    status: &'a serde_json::Value,
    explicit: Option<&str>,
    root: &Path,
    only_fallback: bool,
) -> Result<&'a str> {
    let rows = status["repos"]
        .as_array()
        .ok_or("could not read the daemon's repository list")?;
    let row = if let Some(repo) = explicit {
        crate::registry::validate_repo_id(repo)?;
        rows.iter()
            .find(|row| row["repo_id"].as_str() == Some(repo))
    } else {
        rows.iter()
            .filter_map(|row| row["repo_root"].as_str().map(|path| (Path::new(path), row)))
            .filter(|(path, _)| root.starts_with(path))
            .max_by_key(|(path, _)| path.components().count())
            .map(|(_, row)| row)
            .or_else(|| (only_fallback && rows.len() == 1).then(|| &rows[0]))
    };
    if let Some(repo) = row.and_then(|row| row["repo_id"].as_str()) {
        return Ok(repo);
    }
    Err(match explicit {
        _ if only_fallback => "choose a registered repository with --repo <id>".into(),
        Some(repo) => format!(
            "repository `{repo}` is not registered with SACE; run `sace up` in this repository \
             first"
        )
        .into(),
        None => format!(
            "no SACE repository is registered for {}; run `sace up` in this repository first \
             (or pass --repo <id>)",
            root.display()
        )
        .into(),
    })
}

pub mod agent_templates;

#[cfg(test)]
mod pr_tests {
    use super::{Result, local_pr};
    use crate::auth::{Role, TokenStore};
    use crate::registry::{RegistryConfig, RepoRegistry};
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use http_body_util::BodyExt;
    use sace_engine::LanguageAdapter;
    use serde_json::{Value, json};
    use std::sync::Arc;
    use tower::ServiceExt;

    #[tokio::test]
    async fn incomplete_cleanup_blocks_rest_and_local_pr_exports() -> Result<()> {
        let home = sace_host::ScratchDir::new("pr-cleanup")?;
        let registry = RepoRegistry::open(
            RegistryConfig::new(home.path().join("data")),
            Arc::new(sace_sgp::SystemClock),
        )?;
        let root = home.path().join("checkout");
        std::fs::create_dir(&root)?;
        let config = sace_adapter_config::ConfigAdapter::new()
            .parse_in_memory(
                "sace.toml",
                "[[cleanup]]\nid = 'replace-api'\nforbid = 'legacy'\n",
            )
            .expect("valid cleanup configuration");
        let mut snapshot = sace_adapter_md::MarkdownAdapter::new()
            .parse_in_memory("README.md", "# Current API\nlegacy\n")
            .expect("valid markdown fixture");
        snapshot.symbols.extend(config.symbols);
        snapshot.containers.extend(config.containers);
        let snapshot = sace_model::Snapshot::from_maps(snapshot.symbols, snapshot.containers);
        registry.import_snapshot(
            registry.new_entry("demo", Some(root), Vec::new())?,
            "test",
            snapshot,
        )?;

        let auth = Arc::new(TokenStore::new());
        let token = auth.mint_token("agent", Role::Commit, vec!["demo".into()])?;
        let state = crate::AppState::new(
            crate::ServerConfig::default(),
            auth,
            Arc::new(registry),
            Arc::new(crate::metrics::ServerMetrics::new()),
        );
        let request = json!({ "dry_run": true });
        let response = crate::rest::routes()
            .with_state(state)
            .oneshot(
                Request::post("/v1/repos/demo/git/pr")
                    .header(header::AUTHORIZATION, format!("Bearer {}", token.token))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(request.to_string()))?,
            )
            .await?;
        let status = response.status();
        let body: Value =
            serde_json::from_slice(&response.into_body().collect().await?.to_bytes())?;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"]["code"], "export_pr_rejected");
        assert!(
            body["error"]["message"]
                .to_string()
                .contains("replace-api (1 remaining)"),
            "{body}",
        );

        let error = local_pr(home.path(), "demo", request)
            .await
            .expect_err("the local fallback must enforce cleanup gates");
        assert!(
            error.to_string().contains("replace-api (1 remaining)"),
            "{error}"
        );
        Ok(())
    }
}

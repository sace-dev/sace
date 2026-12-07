//! Subcommands of `sace-server` (`token`, `repo`, `apply-delta`, `git`, `doctor`, `upgrade`).

use super::{Args, CliError, RESTART_NOTE, TOKENS_FILE, err, open_registry, print_json};
use crate::auth::{Role, TokenStore};
use crate::promote;
use crate::registry::{AddAdaptersRequest, RegistryConfig, RepoRegistry, parse_adapter_specs};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

pub(super) fn cmd_token(raw: &[String]) -> Result<(), CliError> {
    let Some((sub, rest)) = raw.split_first() else {
        return err("usage: sace-server token <create|list|revoke> ...");
    };
    let args = if sub == "create" {
        Args::parse(
            rest,
            &["allow-protected"],
            &[
                "data-dir",
                "agent",
                "role",
                "repo",
                "allow-path",
                "deny-path",
            ],
        )?
    } else {
        Args::parse(rest, &[], &["data-dir", "agent", "role", "repo"])?
    };
    let data_dir = args.data_dir();
    let path = data_dir.join(TOKENS_FILE);
    match sub.as_str() {
        "create" => {
            args.no_positional("token create")?;
            let agent = args.required("agent")?;
            let role: Role = args.required("role")?.parse()?;
            let repos: Vec<String> = args
                .all("repo")
                .iter()
                .flat_map(|r| r.split(','))
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(str::to_string)
                .collect();
            if repos.is_empty() {
                return err("missing required --repo <id|*> (repeatable or comma-separated)");
            }
            std::fs::create_dir_all(&data_dir)?;
            let store = TokenStore::load_from_file(&path)?;
            let minted = store.mint_scoped_token(
                agent,
                role,
                repos,
                args.all("allow-path"),
                args.all("deny-path"),
                args.flag("allow-protected"),
            )?;
            store.save_to_file(&path)?;
            eprintln!("{RESTART_NOTE}");
            eprintln!(
                "sace-server: token minted; the raw token is shown ONCE and is not recoverable"
            );
            print_json(&json!({
                "token_id": minted.token_id,
                "token": minted.token,
                "agent_id": minted.claims.agent_id,
                "role": minted.claims.role,
                "repos": minted.claims.repos,
                "allow_paths": minted.claims.allow_paths,
                "deny_paths": minted.claims.deny_paths,
                "allow_protected": minted.claims.can_access_protected(),
            }))
        }
        "list" => {
            args.no_positional("token list")?;
            let store = TokenStore::load_from_file(&path)?;
            let rows: Vec<_> = store
                .list_tokens()
                .into_iter()
                .map(|t| {
                    json!({
                        "token_id": t.token_id,
                        "agent_id": t.agent_id,
                        "role": t.role,
                        "repos": t.repos,
                        "allow_paths": t.allow_paths,
                        "deny_paths": t.deny_paths,
                        "allow_protected": t.allow_protected || t.role == Role::Admin,
                        "revoked": t.revoked,
                    })
                })
                .collect();
            print_json(&json!(rows))
        }
        "revoke" => {
            let [token_id] = args.positional.as_slice() else {
                return err("usage: sace-server token revoke --data-dir <dir> <token_id>");
            };
            let store = TokenStore::load_from_file(&path)?;
            let was_live = store.revoke_token(token_id)?;
            store.save_to_file(&path)?;
            eprintln!("{RESTART_NOTE}");
            print_json(&json!({ "token_id": token_id, "revoked": true, "was_live": was_live }))
        }
        other => err(format!(
            "unknown token subcommand `{other}` (expected create, list, revoke)"
        )),
    }
}

pub(super) fn cmd_repo(raw: &[String]) -> Result<(), CliError> {
    let Some((sub, rest)) = raw.split_first() else {
        return err("usage: sace-server repo <register|list> ...");
    };
    let args = Args::parse(
        rest,
        &[
            "import",
            "promote",
            "no-promote",
            "no-pin",
            "no-default-text",
        ],
        &["data-dir", "id", "root", "adapter", "agent", "language"],
    )?;
    args.no_positional("repo")?;
    if args.flag("no-pin") && !matches!(sub.as_str(), "register" | "add-adapter") {
        return err("--no-pin only applies to `repo register` and `repo add-adapter`");
    }
    if args.opt("language").is_some() && sub != "pin" {
        return err("--language only applies to `repo pin`");
    }
    if args.flag("no-default-text") && sub != "register" {
        return err("--no-default-text only applies to `repo register`");
    }
    match sub.as_str() {
        "add-adapter" => cmd_repo_add_adapter(&args),
        "show" => cmd_repo_show(&args),
        "pin" => cmd_repo_pin(&args),
        "register" => {
            if args.flag("promote") || args.flag("no-promote") {
                return err("--promote / --no-promote only apply to `repo add-adapter`");
            }
            let registry = cli_registry(&args, !args.flag("no-pin"), None)?;
            let id = args.required("id")?;
            let root = args
                .opt("root")
                .map(|r| {
                    sace_host::canonical_plain(Path::new(r))
                        .map_err(|e| CliError(format!("--root `{r}`: {e}")))
                })
                .transpose()?;
            // Same parser as `POST /v1/repos` `adapters`: the two can never drift.
            let adapters = crate::registry::registration_adapters(
                parse_adapter_specs(&args.all("adapter"))?,
                &registry.config().default_adapters,
                !args.flag("no-default-text"),
            );
            let (entry, commit_id) = if args.flag("import") {
                let Some(root) = root else {
                    return err("repo register --import requires --root <path>");
                };
                let agent = args.opt("agent").unwrap_or("sace-server");
                let outcome = registry.import_repo_with_adapters(id, &root, agent, adapters)?;
                (outcome.entry, Some(outcome.commit_id))
            } else {
                let entry = registry.new_entry(id, root, adapters)?;
                registry.register_repo(entry.clone())?;
                (entry, None)
            };
            eprintln!("{RESTART_NOTE_REPOS}");
            print_json(&json!({
                "repo_id": entry.repo_id,
                "db_path": entry.db_path,
                "repo_root": entry.repo_root,
                "adapters": entry.adapters,
                "pins": entry.pins,
                "imported_commit_id": commit_id,
                "registry": registry.registry_path(),
            }))
        }
        "list" => {
            let registry = open_registry(&args.data_dir())?;
            let rows: Vec<_> = registry
                .list()
                .into_iter()
                .map(|r| {
                    json!({
                        "repo_id": r.repo_id,
                        "db_path": r.db_path,
                        "repo_root": r.repo_root,
                    })
                })
                .collect();
            print_json(&json!(rows))
        }
        other => err(format!(
            "unknown repo subcommand `{other}` (expected register, add-adapter, list, show, pin)"
        )),
    }
}

/// `repo config check|show` (#142): validate a `sace.toml` / `local.toml` draft, or show what a
/// registered repo's `main` snapshot and local state hold. Nothing is written.
pub(super) fn cmd_repo_config(raw: &[String]) -> Result<ExitCode, CliError> {
    use crate::repo_layout::{ConfigReport, read_local_text, snapshot_config_text};
    let Some((sub, rest)) = raw.split_first() else {
        return err("usage: sace-server repo config <check|show> ...");
    };
    let args = Args::parse(rest, &["local"], &["data-dir", "id"])?;
    // The repo's snapshot, local state and registered adapters, when `--id` names one.
    let repo = match args.opt("id") {
        None => None,
        Some(id) => {
            let registry = open_registry(&args.data_dir())?;
            let Some(entry) = registry.get_entry(id) else {
                return err(format!("repo `{id}` is not registered"));
            };
            let store = sace_store_sqlite::SqliteStore::open(&entry.db_path, 64)
                .map_err(|e| CliError(format!("cannot open `{}`: {e}", entry.db_path.display())))?;
            let (text, paths) = snapshot_config_text(&store, "main").map_err(CliError)?;
            let local = read_local_text(&args.data_dir(), id).map_err(CliError)?;
            Some((entry, text, paths, local))
        }
    };
    let report = match sub.as_str() {
        "check" => {
            let [file] = args.positional.as_slice() else {
                return err(
                    "usage: sace-server repo config check <file> [--local] [--data-dir <dir> --id <repo>]",
                );
            };
            let draft = std::fs::read_to_string(file)
                .map_err(|e| CliError(format!("cannot read `{file}`: {e}")))?;
            match (&repo, args.flag("local")) {
                (None, false) => ConfigReport::build(Some(&draft), None, None, &[], None),
                (None, true) => ConfigReport::build(None, None, Some(&draft), &[], None),
                (Some((entry, _, paths, local)), false) => ConfigReport::build(
                    Some(&draft),
                    Some(paths),
                    local.as_deref(),
                    &entry.adapters,
                    entry.repo_root.as_deref(),
                ),
                (Some((entry, text, paths, _)), true) => ConfigReport::build(
                    text.as_deref(),
                    Some(paths),
                    Some(&draft),
                    &entry.adapters,
                    entry.repo_root.as_deref(),
                ),
            }
        }
        "show" => {
            args.no_positional("repo config show")?;
            let Some((entry, text, paths, local)) = &repo else {
                return err("repo config show needs --data-dir <dir> --id <repo>");
            };
            ConfigReport::build(
                text.as_deref(),
                Some(paths),
                local.as_deref(),
                &entry.adapters,
                entry.repo_root.as_deref(),
            )
        }
        other => {
            return err(format!(
                "unknown repo config subcommand `{other}` (expected check, show)"
            ));
        }
    };
    print_json(&serde_json::to_value(&report)?)?;
    Ok(if report.ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// A CLI registry over `--data-dir`: `pin` turns on adapter pinning (#139), `max_workers` caps
/// the compiler routers a one-shot command spawns.
fn cli_registry(
    args: &Args,
    pin: bool,
    max_workers: Option<usize>,
) -> Result<RepoRegistry, CliError> {
    let mut config = RegistryConfig::new(args.data_dir());
    config.pin_adapters = pin;
    if let Some(workers) = max_workers {
        config.compiler.max_workers = workers;
    }
    Ok(RepoRegistry::open(config, Arc::new(sace_sgp::SystemClock))?)
}

/// `repo show`: one repo's entry with the pin state of every adapter (hashes the pinned bundles
/// and their sources, so it runs on demand rather than per request).
fn cmd_repo_show(args: &Args) -> Result<(), CliError> {
    let registry = open_registry(&args.data_dir())?;
    let id = args.required("id")?;
    let Some(entry) = registry.get_entry(id) else {
        return err(format!("repo `{id}` is not registered"));
    };
    print_json(&json!({
        "repo_id": entry.repo_id,
        "db_path": entry.db_path,
        "repo_root": entry.repo_root,
        "adapters": crate::adapter_pin::entry_pin_reports(&entry),
        "registry": registry.registry_path(),
    }))
}

/// `repo pin`: [`RepoRegistry::repin_adapters`], the explicit promotion of rebuilt adapters.
fn cmd_repo_pin(args: &Args) -> Result<(), CliError> {
    let registry = open_registry(&args.data_dir())?;
    let id = args.required("id")?;
    let outcomes = registry.repin_adapters(id, &args.all("language"))?;
    if outcomes.iter().any(|o| o.changed) {
        eprintln!("{RESTART_NOTE_ADAPTERS}");
    } else {
        eprintln!("sace-server: every selected adapter already runs its current source build");
    }
    print_json(&json!({
        "repo_id": id,
        "adapters": outcomes,
        "registry": registry.registry_path(),
    }))
}

/// `repo add-adapter`: the same spec parser and promotion engine as
/// `POST /v1/repos/{repo}/adapters` ([`RepoRegistry::add_adapters`]), run against the data dir
/// directly. A running `serve` hot-swaps the repo's adapters when it sees `registry.json`
/// change (within seconds, or at once via `POST /v1/admin/reload`).
fn cmd_repo_add_adapter(args: &Args) -> Result<(), CliError> {
    if args.flag("import") || args.opt("root").is_some() {
        return err("--import / --root only apply to `repo register`");
    }
    if args.flag("promote") && args.flag("no-promote") {
        return err("--promote conflicts with --no-promote");
    }
    let id = args.required("id")?;
    let adapters = promote::parse_adapter_specs(&args.all("adapter"))?;
    // One-shot CLI: one worker router is enough to validate and hand over.
    let registry = cli_registry(args, !args.flag("no-pin"), Some(1))?;
    let outcome = registry.add_adapters(
        id,
        AddAdaptersRequest {
            adapters,
            promote: !args.flag("no-promote"),
            agent_id: args.opt("agent").unwrap_or("sace-server").to_string(),
        },
    )?;
    eprintln!("{RESTART_NOTE_ADAPTERS}");
    print_json(&json!({
        "repo_id": outcome.repo_id,
        "adapters_added": promote::specs_json(&outcome.adapters_added),
        "adapters": promote::specs_json(&outcome.adapters),
        "promoted_containers": outcome.promoted_containers,
        "symbols_created": outcome.symbols_created,
        "commit_id": outcome.commit_id,
        "registry": registry.registry_path(),
    }))
}

/// `repo add-adapter` persisted a new adapter set; a running `serve` hot-swaps it.
const RESTART_NOTE_ADAPTERS: &str = "sace-server: note: a running `serve` hot-swaps the repo's \
     adapters within a few seconds (or at once via `POST /v1/admin/reload`); no restart needed";

pub(super) async fn cmd_apply_delta(raw: &[String]) -> Result<(), CliError> {
    let args = Args::parse(raw, &[], &["url", "token", "out", "ca", "max-retries"])?;
    args.no_positional("apply-delta")?;
    let cfg = crate::http_client::HttpClientConfig {
        endpoint_url: args.required("url")?.to_string(),
        bearer_token: bearer_token_arg(&args)?,
        ca_pem: args.opt("ca").map(PathBuf::from),
        max_retries: args.parsed("max-retries", 3)?,
    };
    let out = PathBuf::from(args.required("out")?);
    let report = crate::http_client::fetch_and_apply_delta(&cfg, &cfg.endpoint_url, &out).await?;
    print_json(&serde_json::to_value(report)?)
}

/// Exit code of `git pull` when the server did not merge (`409` or `"merged": false`), distinct
/// from the generic failure code 1 so hooks and scripts can tell "resolve conflicts" apart.
const GIT_PULL_CONFLICT_EXIT: u8 = 2;

/// `git status|pull`: Git sync against a running `serve` (issue #58).
pub(super) async fn cmd_git(raw: &[String]) -> Result<ExitCode, CliError> {
    let Some((sub, rest)) = raw.split_first() else {
        return err("missing git subcommand (expected status, pull)");
    };
    match sub.as_str() {
        "status" => {
            let (cfg, request) = git_status_args(&Args::parse(rest, &[], GIT_STATUS_OPTS)?)?;
            let report = crate::git_client::git_status(&cfg, &request).await?;
            print_json(&report)?;
            Ok(ExitCode::SUCCESS)
        }
        "pull" => {
            let (cfg, request) = git_pull_args(&Args::parse(rest, &["no-fetch"], GIT_PULL_OPTS)?)?;
            let outcome = crate::git_client::git_pull(&cfg, &request).await?;
            print_json(&outcome.body)?;
            if outcome.merged {
                return Ok(ExitCode::SUCCESS);
            }
            eprintln!(
                "sace-server: git pull did NOT merge (HTTP {}): {} conflicting symbol(s) need manual resolution",
                outcome.status,
                outcome.conflicts.len()
            );
            for symbol_id in &outcome.conflicts {
                eprintln!("  conflict: {symbol_id}");
            }
            Ok(ExitCode::from(GIT_PULL_CONFLICT_EXIT))
        }
        other => err(format!(
            "unknown git subcommand `{other}` (expected status, pull)"
        )),
    }
}

/// Value options of `git status`.
pub(super) const GIT_STATUS_OPTS: &[&str] = &[
    "url",
    "repo",
    "token",
    "target-ref",
    "tracking-ref",
    "ca",
    "max-retries",
];

/// Value options of `git pull` (`--no-fetch` is its only flag).
pub(super) const GIT_PULL_OPTS: &[&str] = &[
    "url",
    "repo",
    "token",
    "remote",
    "branch",
    "tracking-ref",
    "target-ref",
    "from",
    "ca",
    "max-retries",
];

/// Shared `--url` / `--repo` / token / `--ca` / `--max-retries` of `git status|pull`.
fn git_common_args(
    args: &Args,
    cmd: &str,
    default_retries: u32,
) -> Result<(crate::http_client::HttpClientConfig, String), CliError> {
    args.no_positional(cmd)?;
    let url = args.required("url")?;
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return err(format!("--url `{url}` must start with http:// or https://"));
    }
    let repo = args.required("repo")?;
    if repo.trim().is_empty() {
        return err("--repo must not be empty");
    }
    let cfg = crate::http_client::HttpClientConfig {
        endpoint_url: url.to_string(),
        bearer_token: bearer_token_arg(args)?,
        ca_pem: args.opt("ca").map(PathBuf::from),
        max_retries: args.parsed("max-retries", default_retries)?,
    };
    Ok((cfg, repo.to_string()))
}

/// A non-empty ref-like option, else `default`.
fn ref_arg(args: &Args, name: &str, default: &str) -> Result<String, CliError> {
    match args.opt(name) {
        Some(value) if value.trim().is_empty() => err(format!("--{name} must not be empty")),
        Some(value) => Ok(value.to_string()),
        None => Ok(default.to_string()),
    }
}

pub(super) fn git_status_args(
    args: &Args,
) -> Result<
    (
        crate::http_client::HttpClientConfig,
        crate::git_client::GitStatusRequest,
    ),
    CliError,
> {
    use crate::git_client::{DEFAULT_TARGET_REF, GitStatusRequest};
    let (cfg, repo) = git_common_args(args, "git status", 3)?;
    let request = GitStatusRequest {
        repo,
        target_ref: ref_arg(args, "target-ref", DEFAULT_TARGET_REF)?,
        tracking_ref: given_ref_arg(args, "tracking-ref")?,
    };
    Ok((cfg, request))
}

/// `--<name>` validated like [`ref_arg`], or `None` when absent so the server applies the repo's
/// `[bridges.git]` (#142) or its built-in default.
fn given_ref_arg(args: &Args, name: &str) -> Result<Option<String>, CliError> {
    args.opt(name)
        .is_some()
        .then(|| ref_arg(args, name, ""))
        .transpose()
}

/// A pull is not idempotent once sent, so it defaults to zero retries (`--max-retries` opts in).
pub(super) fn git_pull_args(
    args: &Args,
) -> Result<
    (
        crate::http_client::HttpClientConfig,
        crate::git_client::GitPullRequest,
    ),
    CliError,
> {
    use crate::git_client::{DEFAULT_TARGET_REF, GitPullRequest};
    let (cfg, repo) = git_common_args(args, "git pull", 0)?;
    let from = match args.opt("from") {
        Some(sha) if sha.trim().is_empty() => return err("--from must not be empty"),
        other => other.map(ToString::to_string),
    };
    let request = GitPullRequest {
        repo,
        remote: given_ref_arg(args, "remote")?,
        branch: given_ref_arg(args, "branch")?,
        tracking_ref: given_ref_arg(args, "tracking-ref")?,
        target_ref: ref_arg(args, "target-ref", DEFAULT_TARGET_REF)?,
        from,
        fetch: !args.flag("no-fetch"),
    };
    Ok((cfg, request))
}

/// Value options of `doctor`.
const DOCTOR_OPTS: &[&str] = &[
    "url",
    "repo",
    "token",
    "ca",
    "data-dir",
    "min-role",
    "target-ref",
    "tracking-ref",
    "remote",
    "test-command",
    "test-arg",
    "timeout-ms",
    "run-tests-timeout-ms",
];

/// Value options of `upgrade` (its own plus the doctor's for the health gate and smoke test).
const UPGRADE_OPTS: &[&str] = &[
    "from",
    "binary",
    "restart-command",
    "restart-arg",
    "stop-command",
    "stop-arg",
    "pid",
    "stop-timeout-ms",
    "start-timeout-ms",
    "url",
    "repo",
    "token",
    "ca",
    "data-dir",
    "min-role",
    "target-ref",
    "tracking-ref",
    "remote",
    "test-command",
    "test-arg",
    "timeout-ms",
    "run-tests-timeout-ms",
];

/// `upgrade --from <binary>` (issue #140); see [`crate::upgrade`].
pub(super) async fn cmd_upgrade(raw: &[String]) -> Result<ExitCode, CliError> {
    let args = Args::parse(
        raw,
        &["json", "no-run-tests", "stop-stale-proxies", "force"],
        UPGRADE_OPTS,
    )?;
    let from = PathBuf::from(args.required("from")?);
    let data_dir = PathBuf::from(args.required("data-dir")?);
    let mut doctor = doctor_config_from(&args)?;
    doctor.data_dir = Some(data_dir.clone());
    let binary = match args.opt("binary") {
        Some(path) => PathBuf::from(path),
        None => std::env::current_exe()?,
    };
    let restart = match args.opt("restart-command") {
        Some(program) => {
            let mut command = vec![program.to_string()];
            command.extend(args.all("restart-arg"));
            crate::upgrade::Restart::Command(command)
        }
        None if args.opt("restart-arg").is_some() => {
            return err("--restart-arg needs --restart-command");
        }
        None => crate::upgrade::Restart::Recorded,
    };
    let stop_command = match args.opt("stop-command") {
        Some(_) if args.opt("restart-command").is_none() => {
            return err("--stop-command needs --restart-command");
        }
        Some(program) => {
            let mut command = vec![program.to_string()];
            command.extend(args.all("stop-arg"));
            Some(command)
        }
        None if args.opt("stop-arg").is_some() => {
            return err("--stop-arg needs --stop-command");
        }
        None => None,
    };
    let pid = args
        .opt("pid")
        .map(|raw| {
            raw.parse::<u32>()
                .map_err(|_| CliError(format!("invalid --pid `{raw}`")))
        })
        .transpose()?;
    let cfg = crate::upgrade::UpgradeConfig {
        from,
        binary,
        data_dir,
        doctor,
        restart,
        stop_command,
        pid,
        stop_timeout: Duration::from_millis(args.parsed("stop-timeout-ms", 20_000)?),
        start_timeout: Duration::from_millis(args.parsed("start-timeout-ms", 60_000)?),
        stop_stale_proxies: args.flag("stop-stale-proxies"),
        force: args.flag("force"),
        now_ms: crate::upgrade::wall_clock_ms,
    };
    let report = crate::upgrade::run_upgrade(cfg).await;
    if args.flag("json") {
        print_json(&report.to_json())?;
    } else {
        print!("{}", report.render_text());
    }
    Ok(if report.upgraded {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// `doctor --runtime` (issue #141). Setup-time detection (`doctor` without `--runtime`) is
/// #38's `sace doctor`; this binary only implements the runtime half.
pub(super) async fn cmd_doctor(raw: &[String]) -> Result<ExitCode, CliError> {
    let args = Args::parse(raw, &["runtime", "json", "no-run-tests"], DOCTOR_OPTS)?;
    let cfg = doctor_config(&args)?;
    let report = crate::doctor::run_runtime_checks(&cfg).await;
    if args.flag("json") {
        print_json(&report.to_json())?;
    } else {
        print!("{}", report.render_text());
    }
    Ok(if report.ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn doctor_config(args: &Args) -> Result<crate::doctor::DoctorConfig, CliError> {
    if !args.flag("runtime") {
        return err(
            "only `doctor --runtime` is implemented (setup-time checks are `sace doctor`, #38)",
        );
    }
    doctor_config_from(args)
}

/// The doctor settings shared by `doctor --runtime` and `upgrade`.
fn doctor_config_from(args: &Args) -> Result<crate::doctor::DoctorConfig, CliError> {
    use crate::git_client::{DEFAULT_REMOTE, DEFAULT_TARGET_REF, DEFAULT_TRACKING_REF};
    if args.flag("no-run-tests") && args.opt("test-command").is_some() {
        return err("--no-run-tests conflicts with --test-command");
    }
    let (proxy, repo) = git_common_args(args, "doctor / upgrade", 0)?;
    let min_role: Role = args.opt("min-role").unwrap_or("read").parse()?;
    let test_command = if args.flag("no-run-tests") {
        None
    } else {
        let program = args.opt("test-command").unwrap_or("git");
        let mut command = vec![program.to_string()];
        match args.opt("test-command") {
            Some(_) => command.extend(args.all("test-arg")),
            None if args.opt("test-arg").is_some() => {
                return err("--test-arg needs --test-command");
            }
            None => command.push("--version".to_string()),
        }
        Some(command)
    };
    let timeout_ms: u64 = args.parsed("timeout-ms", 30_000)?;
    if timeout_ms == 0 {
        return err("--timeout-ms must be greater than zero");
    }
    let run_tests_timeout_ms: u64 = args.parsed("run-tests-timeout-ms", 300_000)?;
    if run_tests_timeout_ms == 0 {
        return err("--run-tests-timeout-ms must be greater than zero");
    }
    Ok(crate::doctor::DoctorConfig {
        url: proxy.endpoint_url,
        repo,
        token: proxy.bearer_token,
        ca_pem: proxy.ca_pem,
        data_dir: args.opt("data-dir").map(PathBuf::from),
        min_role,
        target_ref: ref_arg(args, "target-ref", DEFAULT_TARGET_REF)?,
        tracking_ref: ref_arg(args, "tracking-ref", DEFAULT_TRACKING_REF)?,
        remote: ref_arg(args, "remote", DEFAULT_REMOTE)?,
        test_command,
        step_timeout: Duration::from_millis(timeout_ms),
        run_tests_timeout: Duration::from_millis(run_tests_timeout_ms),
    })
}

/// `--token`, else `$SACE_TOKEN` (keeps the secret out of `ps` and shell history).
fn bearer_token_arg(args: &Args) -> Result<String, CliError> {
    match args.opt("token") {
        Some(token) => Ok(token.to_string()),
        None => std::env::var("SACE_TOKEN")
            .or_else(|_| err("missing required --token (or set SACE_TOKEN)")),
    }
}

/// Registry mutations are persisted to disk; a running `serve` live-reloads `registry.json`.
const RESTART_NOTE_REPOS: &str = "sace-server: note: a running `serve` serves newly registered \
     repos on their first request (or at once via `POST /v1/admin/reload`)";

/// Parse `sace-server serve` CLI flags and reject unsupported group-commit options.
// @sace-calls parse_serve_args
pub(super) fn parse_serve_args(raw: &[String]) -> Result<Args, CliError> {
    let value_opts: Vec<&str> = [
        "bind",
        "data-dir",
        "cert",
        "key",
        "client-ca",
        "lease-ms",
        "workers",
        "adapter-idle-secs",
        "two-phase-max-symbols",
        "tx-warn-threshold",
        "test-slots",
        "scratch-root",
        "tool-profile",
        "memory-budget-mb",
        "group-commit-window-ms",
        "group-commit-max-batch",
        "remote-workers",
        "remote-worker-timeout-ms",
        "worker-token",
        "worker-ca",
        "worker-generation",
        "adapter",
        "root",
    ]
    .into_iter()
    .chain(super::BLOB_STORE_OPTS.iter().copied())
    .collect();
    let args = Args::parse(
        raw,
        &[
            "insecure-http",
            "require-pq",
            "worker-mode",
            "s3-create-bucket",
        ],
        &value_opts,
    )?;
    args.no_positional("serve")?;
    for flag in ["group-commit-window-ms", "group-commit-max-batch"] {
        if args.opt(flag).is_some() {
            return err(format!(
                "--{flag} is not yet supported: group commit live wiring is not yet enabled on `sace-server serve` (see issue #102)"
            ));
        }
    }
    Ok(args)
}

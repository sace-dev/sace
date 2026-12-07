//! Cross-platform `sace uninstall` command (Windows, macOS, Linux).

mod binaries;
mod project_clean;
mod safety;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod project_clean_tests;

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;

use super::client::LocalDaemonClient;
use super::{Options, Result, daemon};
use safety::{WipeRefusal, validate_service_name, validate_wipe_target};

const USAGE: &str = "\
sace uninstall [options]

  --dry-run           Plan and report every action without deleting or modifying anything
  --purge-all, --data Also delete the SACE data directory (DBs, blobs, tokens, registry, TLS)
                      (legacy aliases: --all, --wipe-data)
  --yes               Required with --purge-all / --data to confirm data deletion
  --bin-dir <dir>     Target install directory to sweep (default: directory of current exe)
  --data-dir <dir>    Target SACE data/home directory (default: SACE_HOME / ~/.sace)
  --service <name>    Specific service name to stop & disable instead of the default service
  --origin <url>      Only delete sticky sessions in sgp-sessions/ matching this origin URL
  --project <path>    Strip SACE-managed hooks, rule blocks, skills, and .sace/ from a repo
                      (repeatable; cleaned in addition to all registered projects)
  --keep-projects     Skip cleaning SACE-managed files from registered or explicit projects
  --json              Emit machine-readable JSON output";

/// Whether `sace uninstall` preserves or wipes `--data-dir`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DataAction {
    Preserve,
    Wipe { confirmed: bool },
}

/// Outcome of `--data-dir` handling in [`UninstallReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DataStatus {
    Preserved,
    WouldWipe,
    Wiped,
}

/// Configuration for a single `sace uninstall` invocation.
#[derive(Debug, Clone)]
pub(super) struct UninstallConfig {
    pub(super) bin_dir: PathBuf,
    pub(super) data_dir: PathBuf,
    pub(super) current_exe: Option<PathBuf>,
    pub(super) service: Option<String>,
    pub(super) origin: Option<String>,
    pub(super) projects: Vec<PathBuf>,
    pub(super) keep_projects: bool,
    pub(super) data_action: DataAction,
    pub(super) dry_run: bool,
    pub(super) manage_services: bool,
}

/// One planned or executed uninstall action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct ActionItem {
    pub(super) target: String,
    pub(super) action: String,
    pub(super) applied: bool,
}

/// Windows-only deferred deletion of the currently running executable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct DeferredSelfDelete {
    pub(super) path: PathBuf,
    pub(super) command: String,
    pub(super) args: Vec<String>,
    pub(super) scheduled: bool,
}

/// Summary of `--project` cleanup actions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct ProjectCleanupReport {
    pub(super) root: PathBuf,
    pub(super) hooks: Vec<ActionItem>,
    pub(super) rules: Vec<ActionItem>,
    pub(super) skills: Vec<ActionItem>,
    pub(super) metadata: Vec<ActionItem>,
}

/// Complete machine- and human-readable plan/result for `sace uninstall`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct UninstallReport {
    pub(super) dry_run: bool,
    pub(super) bin_dir: PathBuf,
    pub(super) data_dir: PathBuf,
    pub(super) data_status: DataStatus,
    pub(super) services: Vec<ActionItem>,
    pub(super) daemons: Vec<ActionItem>,
    pub(super) binaries: Vec<ActionItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) deferred_self_delete: Option<DeferredSelfDelete>,
    pub(super) sessions: Vec<ActionItem>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) projects: Vec<ProjectCleanupReport>,
    pub(super) warnings: Vec<String>,
}

fn render_section(out: &mut String, title: &str, items: &[ActionItem]) {
    if items.is_empty() {
        return;
    }
    let _ = writeln!(out, "{title}:");
    for item in items {
        let state = if item.applied { "done" } else { "planned" };
        let _ = writeln!(out, "  - [{}] {} {}", state, item.action, item.target);
    }
}

impl UninstallReport {
    // @sace-calls render_section
    pub(super) fn render_text(&self) -> String {
        let mut out = String::new();
        let heading = if self.dry_run {
            "[dry-run] SACE uninstall plan"
        } else {
            "SACE uninstall complete"
        };
        let _ = writeln!(out, "{heading}");
        render_section(&mut out, "Services", &self.services);
        render_section(&mut out, "Daemons", &self.daemons);
        render_section(&mut out, "Binaries", &self.binaries);
        if let Some(deferred) = &self.deferred_self_delete {
            let _ = writeln!(
                out,
                "Deferred self-delete: {} ({})",
                deferred.path.display(),
                deferred.command
            );
        }
        render_section(&mut out, "Sessions", &self.sessions);
        for project in &self.projects {
            let _ = writeln!(out, "Project ({}):", project.root.display());
            render_section(&mut out, "  Hooks", &project.hooks);
            render_section(&mut out, "  Rules", &project.rules);
            render_section(&mut out, "  Skills", &project.skills);
            render_section(&mut out, "  Metadata", &project.metadata);
        }
        match self.data_status {
            DataStatus::Wiped => {
                let _ = writeln!(out, "Data directory wiped: {}", self.data_dir.display());
            }
            DataStatus::WouldWipe => {
                let _ = writeln!(
                    out,
                    "Data directory would be wiped: {}",
                    self.data_dir.display()
                );
            }
            DataStatus::Preserved => {
                let _ = writeln!(
                    out,
                    "Data preserved at {} (pass --purge-all --yes or --data --yes to remove databases, registry, tokens, blobs, and TLS state)",
                    self.data_dir.display()
                );
            }
        }
        for warning in &self.warnings {
            let _ = writeln!(out, "Warning: {warning}");
        }
        out
    }
}

fn default_service_label() -> &'static str {
    match std::env::consts::OS {
        "linux" => "sace.service",
        "macos" => "com.sace.server",
        "windows" => "SACE Server",
        _ => "sace",
    }
}

fn same_path(left: &Path, right: &Path) -> bool {
    let norm = |path: &Path| {
        sace_host::canonical_plain(path)
            .or_else(|_| std::path::absolute(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    norm(left) == norm(right)
}

#[cfg(target_os = "macos")]
fn bootout_macos_label(label: &str, warnings: &mut Vec<String>) {
    let Ok(id_out) = sace_host::command("/usr/bin/id").arg("-u").output() else {
        warnings.push(format!(
            "could not determine uid to stop launchd label {label}"
        ));
        return;
    };
    let uid = String::from_utf8_lossy(&id_out.stdout).trim().to_owned();
    for domain in [format!("gui/{uid}/{label}"), format!("user/{uid}/{label}")] {
        let _ = sace_host::command("/bin/launchctl")
            .args(["bootout", &domain])
            .output();
    }
}

// @sace-calls bootout_macos_label
fn handle_explicit_service(
    unit: &str,
    dry_run: bool,
    warnings: &mut Vec<String>,
) -> Vec<ActionItem> {
    #[cfg(target_os = "linux")]
    {
        if !dry_run {
            match sace_host::command("systemctl")
                .args(["--user", "disable", "--now", unit])
                .output()
            {
                Ok(output) if output.status.success() => {}
                Ok(output) => {
                    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                    warnings.push(format!(
                        "systemctl --user disable --now {unit} failed: {stderr}"
                    ));
                }
                Err(err) => {
                    warnings.push(format!("systemctl unavailable for {unit}: {err}"));
                }
            }
            if matches!(unit, "sace" | "sace.service")
                && let Err(err) = crate::service::run(&["uninstall".to_owned()])
            {
                warnings.push(format!("failed to clean up managed {unit} unit: {err}"));
            }
        }
        vec![ActionItem {
            target: unit.to_owned(),
            action: "disable_service".to_owned(),
            applied: !dry_run,
        }]
    }
    #[cfg(target_os = "macos")]
    {
        if !dry_run {
            if matches!(unit, "sace" | "com.sace.server") {
                if let Err(err) = crate::service::run(&["uninstall".to_owned()]) {
                    warnings.push(format!("failed to uninstall launchd service {unit}: {err}"));
                }
            } else {
                bootout_macos_label(unit, warnings);
            }
        }
        vec![ActionItem {
            target: unit.to_owned(),
            action: "uninstall_service".to_owned(),
            applied: !dry_run,
        }]
    }
    #[cfg(windows)]
    {
        let is_managed =
            unit.eq_ignore_ascii_case("sace") || unit.eq_ignore_ascii_case("SACE Server");
        if !dry_run {
            if is_managed {
                if let Err(err) = crate::service::run(&["uninstall".to_owned()]) {
                    warnings.push(format!("failed to uninstall Windows service {unit}: {err}"));
                }
            } else {
                warnings.push(format!(
                    "custom Windows service `{unit}` is not managed by `sace service`; stop/remove it manually"
                ));
            }
        }
        vec![ActionItem {
            target: unit.to_owned(),
            action: "uninstall_service".to_owned(),
            applied: !dry_run && is_managed,
        }]
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = dry_run;
        warnings.push(format!(
            "service management is unsupported on this OS for `{unit}`"
        ));
        Vec::new()
    }
}

// @sace-calls handle_explicit_service
// @sace-calls same_path
// @sace-calls default_service_label
fn handle_services(config: &UninstallConfig, warnings: &mut Vec<String>) -> Vec<ActionItem> {
    if !config.manage_services {
        return Vec::new();
    }
    if let Some(unit) = &config.service {
        return handle_explicit_service(unit, config.dry_run, warnings);
    }
    let Ok(Some(installed_data)) = crate::service::installed_data_dir() else {
        return Vec::new();
    };
    let matches_default = same_path(&config.data_dir, &installed_data)
        || installed_data
            .parent()
            .is_some_and(|parent| same_path(&config.data_dir, parent));
    if !matches_default {
        return Vec::new();
    }
    if !config.dry_run
        && let Err(err) = crate::service::run(&["uninstall".to_owned()])
    {
        warnings.push(format!("failed to uninstall default SACE service: {err}"));
    }
    vec![ActionItem {
        target: default_service_label().to_owned(),
        action: "uninstall_service".to_owned(),
        applied: !config.dry_run,
    }]
}

async fn handle_daemons(config: &UninstallConfig, warnings: &mut Vec<String>) -> Vec<ActionItem> {
    if config.data_dir.join("local-admin.token").is_file()
        && let Ok(client) = LocalDaemonClient::local(&config.data_dir)
        && client.is_live(Duration::from_secs(2)).await
    {
        if !config.dry_run
            && let Err(err) = daemon::down(&config.data_dir).await
        {
            warnings.push(format!("failed to stop local daemon: {err}"));
        }
        return vec![ActionItem {
            target: config.data_dir.display().to_string(),
            action: "stop_daemon".to_owned(),
            applied: !config.dry_run,
        }];
    }
    let mut actions = Vec::new();
    for candidate in [config.data_dir.clone(), config.data_dir.join("data")] {
        if let Some(state) = crate::upgrade::read_serve_state(&candidate)
            && crate::upgrade::process_alive(state.pid)
        {
            if !config.dry_run {
                let stop_file = state
                    .stop_file
                    .unwrap_or_else(|| crate::upgrade::serve_stop_file(&candidate));
                if let Err(err) = crate::upgrade::request_stop(&stop_file) {
                    warnings.push(format!("failed to stop server pid {}: {err}", state.pid));
                } else {
                    for _ in 0..50 {
                        if !crate::upgrade::process_alive(state.pid) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
            actions.push(ActionItem {
                target: format!("pid {}", state.pid),
                action: "stop_server".to_owned(),
                applied: !config.dry_run,
            });
            break;
        }
    }
    actions
}

// @sace-calls validate_service_name
// @sace-calls validate_wipe_target
fn validate_config_and_wipe(
    config: &UninstallConfig,
    warnings: &mut Vec<String>,
) -> Result<Option<PathBuf>> {
    if let Some(service) = &config.service {
        validate_service_name(service)?;
    }
    match config.data_action {
        DataAction::Preserve => Ok(None),
        DataAction::Wipe { confirmed } => {
            if !confirmed && !config.dry_run {
                return Err(
                    "refusing to wipe SACE data without --yes; pass --purge-all --yes (or --data --yes) to confirm (or --dry-run to preview)"
                        .into(),
                );
            }
            if !confirmed && config.dry_run {
                warnings.push(
                    "--purge-all / --data requires --yes when executing without --dry-run"
                        .to_owned(),
                );
            }
            match validate_wipe_target(&config.data_dir) {
                Ok(canonical) => Ok(Some(canonical)),
                Err(WipeRefusal::Dangerous(msg)) => Err(msg.into()),
                Err(refusal @ (WipeRefusal::Missing(_) | WipeRefusal::NoSaceMarker(_))) => {
                    if config.dry_run {
                        warnings.push(format!("data wipe skipped: {refusal}"));
                        Ok(None)
                    } else {
                        Err(refusal.into())
                    }
                }
            }
        }
    }
}

fn apply_data_action(validated_wipe: Option<&Path>, dry_run: bool) -> Result<DataStatus> {
    match validated_wipe {
        Some(target) if !dry_run => {
            fs::remove_dir_all(target)?;
            Ok(DataStatus::Wiped)
        }
        Some(_) => Ok(DataStatus::WouldWipe),
        None => Ok(DataStatus::Preserved),
    }
}

/// Plan and (unless `config.dry_run`) execute a SACE uninstall.
// @sace-calls validate_config_and_wipe
// @sace-calls handle_services
// @sace-calls handle_daemons
// @sace-calls apply_data_action
// @sace-calls clean_project
// @sace-calls clean_discovered_projects
// @sace-calls plan_session_sweep
// @sace-calls remove_sessions
// @sace-calls plan_bin_sweep
// @sace-calls remove_bin_entries
pub(super) async fn execute(config: &UninstallConfig) -> Result<UninstallReport> {
    let mut warnings = Vec::new();
    let validated_wipe = validate_config_and_wipe(config, &mut warnings)?;

    let services = handle_services(config, &mut warnings);
    let daemons = handle_daemons(config, &mut warnings).await;
    let mut projects = Vec::new();
    if !config.keep_projects {
        let mut seen_roots = std::collections::BTreeSet::new();
        for explicit in &config.projects {
            let report =
                project_clean::clean_project(explicit, Some(&config.data_dir), config.dry_run)?;
            if seen_roots.insert(report.root.clone()) {
                projects.push(report);
            }
        }
        projects.extend(project_clean::clean_discovered_projects(
            &config.data_dir,
            &mut seen_roots,
            config.dry_run,
            &mut warnings,
        ));
    }
    let planned_sessions =
        binaries::plan_session_sweep(&config.data_dir, config.origin.as_deref())?;
    let sessions = binaries::remove_sessions(&config.data_dir, &planned_sessions, config.dry_run)?;

    let data_status = apply_data_action(validated_wipe.as_deref(), config.dry_run)?;

    let planned_bins = binaries::plan_bin_sweep(&config.bin_dir, config.current_exe.as_deref())?;
    let (binaries, deferred_self_delete) =
        binaries::remove_bin_entries(&planned_bins, config.dry_run)?;

    Ok(UninstallReport {
        dry_run: config.dry_run,
        bin_dir: config.bin_dir.clone(),
        data_dir: config.data_dir.clone(),
        data_status,
        services,
        daemons,
        binaries,
        deferred_self_delete,
        sessions,
        projects,
        warnings,
    })
}

/// CLI entrypoint for `sace uninstall`.
// @sace-calls execute
// @sace-calls render_text
// @sace-calls spawn_windows_self_delete
// @sace-calls parse_with_multi
// @sace-calls multi_values
pub(super) async fn run(default_home: &Path, args: &[String]) -> Result<()> {
    if args
        .iter()
        .any(|arg| matches!(arg.as_str(), "-h" | "--help"))
    {
        println!("{USAGE}");
        return Ok(());
    }
    let options = Options::parse_with_multi(
        args,
        &[
            "dry-run",
            "purge-all",
            "data",
            "all",
            "wipe-data",
            "yes",
            "json",
            "keep-projects",
        ],
        &["bin-dir", "data-dir", "service", "origin"],
        &["project"],
        0,
    )?;
    let current_exe = std::env::current_exe().ok();
    let bin_dir = match options.value("bin-dir") {
        Some(dir) => PathBuf::from(dir),
        None => current_exe
            .as_deref()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .ok_or("cannot determine install directory; pass --bin-dir <dir>")?,
    };
    let data_dir = options
        .value("data-dir")
        .map_or_else(|| default_home.to_path_buf(), PathBuf::from);
    let keep_projects = options.flag("keep-projects");
    let projects: Vec<PathBuf> = options
        .multi_values("project")
        .iter()
        .map(PathBuf::from)
        .collect();
    if keep_projects && !projects.is_empty() {
        return Err("cannot combine --keep-projects with --project".into());
    }
    let wipe = options.flag("purge-all")
        || options.flag("data")
        || options.flag("all")
        || options.flag("wipe-data");
    let data_action = if wipe {
        DataAction::Wipe {
            confirmed: options.flag("yes"),
        }
    } else {
        DataAction::Preserve
    };
    let config = UninstallConfig {
        bin_dir,
        data_dir,
        current_exe,
        service: options.value("service").map(ToOwned::to_owned),
        origin: options.value("origin").map(ToOwned::to_owned),
        projects,
        keep_projects,
        data_action,
        dry_run: options.flag("dry-run"),
        manage_services: true,
    };
    let report = execute(&config).await?;
    if options.flag("json") {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", report.render_text());
    }
    #[cfg(windows)]
    if !config.dry_run
        && let Some(deferred) = &report.deferred_self_delete
    {
        safety::spawn_windows_self_delete(&deferred.path)?;
    }
    Ok(())
}

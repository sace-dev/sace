//! `sgp watch`: live terminal swarm progress bar, per-agent phase table, ETA, and stall alerts (#323).

use super::super::Result;
use super::super::client::{self, LocalDaemonClient};
use super::args::{Global, Parsed, usage};
use super::session::split_server;
use serde_json::Value;
use std::fmt::Write as _;
use std::future::Future;
use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

const DIAGNOSTICS_PATH: &str = "/v1/health/diagnostics";
const DEFAULT_INTERVAL_SECS: u64 = 2;
const MIN_INTERVAL_SECS: f64 = 0.1;
const MAX_INTERVAL_SECS: f64 = 3600.0;
const PROGRESS_BAR_WIDTH: usize = 30;

// Canonical Apollo Design System CLI palette (assets/design-tokens/DESIGN_SYSTEM.md).
const ANSI_RESET: &str = "\x1b[0m";

const ANSI_DIM: &str = "\x1b[2m";
const ANSI_CREAM: &str = "\x1b[38;2;244;235;217m";
const ANSI_CREAM_BOLD: &str = "\x1b[1;38;2;244;235;217m";
const ANSI_TERRACOTTA: &str = "\x1b[38;2;216;96;54m";
const ANSI_OCHRE: &str = "\x1b[38;2;220;165;74m";
const ANSI_TEAL: &str = "\x1b[38;2;71;127;145m";
const ANSI_SAGE: &str = "\x1b[38;2;110;179;146m";
const ANSI_CRIMSON: &str = "\x1b[38;2;228;115;115m";
const ANSI_CRIMSON_BOLD: &str = "\x1b[1;38;2;228;115;115m";
const ANSI_CLEAR_HOME: &str = "\x1b[2J\x1b[H";

/// Parsed options for `sgp watch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WatchConfig {
    pub(super) once: bool,
    pub(super) interval: Duration,
    pub(super) json: bool,
}

impl WatchConfig {
    pub(super) fn from_parsed(parsed: &Parsed, global: &Global) -> Result<Self> {
        // @sace-calls parse_watch_interval
        let interval = match parsed.value("interval") {
            Some(raw) => parse_watch_interval(raw)?,
            None => Duration::from_secs(DEFAULT_INTERVAL_SECS),
        };
        Ok(Self {
            once: parsed.flag("once"),
            interval,
            json: global.json,
        })
    }
}

fn parse_watch_interval(raw: &str) -> Result<Duration> {
    let secs: f64 = raw.trim().parse().map_err(|_| {
        usage(format!(
            "--interval must be a positive number of seconds, not `{raw}`"
        ))
    })?;
    if !secs.is_finite() || !(MIN_INTERVAL_SECS..=MAX_INTERVAL_SECS).contains(&secs) {
        return Err(usage(format!(
            "--interval must be between {MIN_INTERVAL_SECS} and {MAX_INTERVAL_SECS} seconds, not `{raw}`"
        )));
    }
    Duration::try_from_secs_f64(secs)
        .map_err(|_| usage(format!("--interval `{raw}` is not a valid duration")))
}

/// Entry point dispatched from `sgp_cli::run`.
pub(super) async fn run(home: &Path, global: &Global, parsed: &Parsed) -> Result<bool> {
    // @sace-calls from_parsed @sace-calls resolve_watch_client @sace-calls watch_loop
    let config = WatchConfig::from_parsed(parsed, global)?;
    let client = resolve_watch_client(home, global).await?;
    let is_tty = std::io::stdout().is_terminal();
    let color = is_tty && std::env::var_os("NO_COLOR").is_none();
    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    watch_loop(
        &config,
        is_tty,
        color,
        || client.get(DIAGNOSTICS_PATH),
        |chunk| {
            let mut stdout = std::io::stdout().lock();
            let _ = stdout.write_all(chunk.as_bytes());
            let _ = stdout.flush();
        },
        |error| eprintln!("sgp watch: poll failed: {error}"),
        shutdown,
    )
    .await
}

async fn resolve_watch_client(home: &Path, global: &Global) -> Result<LocalDaemonClient> {
    // @sace-calls watch_explicit_token
    let token = watch_explicit_token(global)?;
    if let Some(server) = &global.server {
        let token = token
            .ok_or_else(|| usage("--server needs --token, --token-file or $SACE_TOKEN"))?
            .token;
        let (origin, url_repo) = split_server(server)?;
        if let (Some(url_repo), Some(repo)) = (&url_repo, &global.repo)
            && url_repo != repo
        {
            return Err(usage("--repo must match the repository in --server"));
        }
        let ca = std::env::var_os("SACE_CA_PEM").map(PathBuf::from);
        let mut client = LocalDaemonClient::remote(&origin, &token, ca)?;
        if global.token_file.is_some() {
            client = client.with_token_file_hint();
        }
        return Ok(client);
    }
    let api = super::super::daemon::ensure_local_started(home).await?;
    if let Some(resolved) = token {
        return Ok(LocalDaemonClient::local_with_token(&resolved.token, None)?
            .with_token_origin(home, &resolved));
    }
    Ok(api)
}

fn watch_explicit_token(global: &Global) -> Result<Option<client::ResolvedToken>> {
    super::session::explicit_token(global, |name| std::env::var(name).ok())
}

pub(super) async fn watch_loop<F, Fut, W, E, S>(
    config: &WatchConfig,
    is_tty: bool,
    color: bool,
    mut fetch: F,
    mut write_out: W,
    mut on_error: E,
    shutdown: S,
) -> Result<bool>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<Value>>,
    W: FnMut(&str),
    E: FnMut(&str),
    S: Future<Output = ()>,
{
    // @sace-calls render_watch_output @sace-calls format_watch_interval
    tokio::pin!(shutdown);
    let mut rendered_frames: u64 = 0;
    loop {
        match fetch().await {
            Ok(snapshot) => {
                let output = render_watch_output(&snapshot, config.json, color)?;
                if !config.once && !config.json {
                    if is_tty {
                        write_out(ANSI_CLEAR_HOME);
                    } else if rendered_frames > 0 {
                        write_out("\n");
                    }
                }
                write_out(&output);
                if !config.once && !config.json && is_tty {
                    let dim = if color { ANSI_DIM } else { "" };
                    let rst = if color { ANSI_RESET } else { "" };
                    let label = format_watch_interval(config.interval);
                    write_out(&format!(
                        "\n{dim}Refreshing every {label} · Ctrl+C to exit{rst}\n"
                    ));
                }
                rendered_frames = rendered_frames.saturating_add(1);
            }
            Err(error) => {
                if rendered_frames == 0 || config.once {
                    return Err(error);
                }
                on_error(&error.to_string());
            }
        }
        if config.once {
            return Ok(true);
        }
        tokio::select! {
            () = &mut shutdown => return Ok(true),
            () = tokio::time::sleep(config.interval) => {}
        }
    }
}

pub(super) fn render_watch_output(
    diagnostics: &Value,
    json_output: bool,
    color: bool,
) -> Result<String> {
    // @sace-calls render_watch_frame
    if json_output {
        let mut line = serde_json::to_string(diagnostics)?;
        line.push('\n');
        return Ok(line);
    }
    Ok(render_watch_frame(diagnostics, color))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AgentPhase {
    Exploring,
    Editing,
    Verifying,
    Landed,
    Other(String),
}

impl AgentPhase {
    fn from_raw(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            Some(s) if s.eq_ignore_ascii_case("exploring") => Self::Exploring,
            Some(s) if s.eq_ignore_ascii_case("editing") => Self::Editing,
            Some(s) if s.eq_ignore_ascii_case("verifying") => Self::Verifying,
            Some(s) if s.eq_ignore_ascii_case("landed") => Self::Landed,
            Some(s) if !s.is_empty() => Self::Other(s.to_owned()),
            _ => Self::Exploring,
        }
    }

    fn phase_label(&self) -> &str {
        match self {
            Self::Exploring => "Exploring",
            Self::Editing => "Editing",
            Self::Verifying => "Verifying",
            Self::Landed => "Landed",
            Self::Other(label) => label.as_str(),
        }
    }

    fn sort_rank(&self) -> u8 {
        match self {
            Self::Verifying => 0,
            Self::Editing => 1,
            Self::Exploring => 2,
            Self::Other(_) => 3,
            Self::Landed => 4,
        }
    }

    fn ansi_color(&self) -> &'static str {
        match self {
            Self::Exploring => ANSI_TEAL,
            Self::Editing => ANSI_OCHRE,
            Self::Verifying | Self::Landed => ANSI_SAGE,
            Self::Other(_) => ANSI_CREAM,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct PhaseCounts {
    exploring: u64,
    editing: u64,
    verifying: u64,
    landed: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AgentRow {
    agent_id: String,
    phase: AgentPhase,
    repo_id: Option<String>,
    tx_id: Option<u64>,
    slices_done: Option<u64>,
    slices_total: Option<u64>,
    commits_landed: Option<u64>,
    diagnostics: Option<u64>,
    elapsed_secs: Option<u64>,
    stalled: bool,
    stall_kind: Option<String>,
    stall_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StallAlert {
    agent_id: String,
    kind: String,
    reason: String,
    elapsed_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EtaEstimate {
    Range { low_secs: u64, high_secs: u64 },
    Point(u64),
    Label(String),
}

#[derive(Debug, Clone)]
struct SwarmProgressView {
    percent: u8,
    slices_done: Option<u64>,
    slices_total: Option<u64>,
    phase_counts: PhaseCounts,
    eta: Option<EtaEstimate>,
    agents: Vec<AgentRow>,
    alerts: Vec<StallAlert>,
}

/// Render `GET /v1/health/diagnostics` as a swarm dashboard or basic diagnostics fallback.
pub(super) fn render_watch_frame(diagnostics: &Value, color: bool) -> String {
    // @sace-calls watch_header_summary @sace-calls parse_swarm_progress @sace-calls render_swarm_view
    // @sace-calls render_basic_diagnostics @sace-calls watch_paint
    let mut out = String::new();
    let summary = watch_header_summary(diagnostics, color);
    if let Some(swarm) = diagnostics.get("swarm_progress").filter(|v| v.is_object()) {
        let view = parse_swarm_progress(swarm);
        let title = watch_paint(color, ANSI_CREAM_BOLD, "SACE Swarm Watch");
        let _ = writeln!(out, "{title}  [{summary}]");
        render_swarm_view(&mut out, &view, color);
    } else {
        let title = watch_paint(color, ANSI_CREAM_BOLD, "SACE Watch");
        let _ = writeln!(out, "{title}  [{summary}]");
        render_basic_diagnostics(&mut out, diagnostics, color);
    }
    out
}

fn watch_header_summary(diagnostics: &Value, color: bool) -> String {
    // @sace-calls watch_paint
    let mut parts = Vec::new();
    let status = diagnostics["status"].as_str().unwrap_or("unknown");
    let sc = match status {
        "healthy" => ANSI_SAGE,
        "degraded" => ANSI_CRIMSON,
        _ => ANSI_OCHRE,
    };
    parts.push(watch_paint(color, sc, status));
    if let Some(level) = diagnostics
        .pointer("/memory/pressure_level")
        .and_then(Value::as_str)
    {
        let lc = match level {
            "green" => ANSI_SAGE,
            "yellow" => ANSI_OCHRE,
            "red" => ANSI_CRIMSON,
            _ => ANSI_CREAM,
        };
        parts.push(format!("pressure {}", watch_paint(color, lc, level)));
    }
    if let (Some(used), Some(eff)) = (
        diagnostics
            .pointer("/memory/budget_used_mb")
            .and_then(Value::as_u64),
        diagnostics
            .pointer("/memory/budget_effective_mb")
            .and_then(Value::as_u64),
    ) {
        parts.push(format!("{used}/{eff} MB"));
    } else if let Some(rss) = diagnostics
        .pointer("/process/rss_mb")
        .and_then(Value::as_u64)
    {
        parts.push(format!("rss {rss} MB"));
    }
    if let Some(txs) = diagnostics
        .pointer("/queues/active_txs")
        .and_then(Value::as_u64)
    {
        parts.push(format!("{txs} active tx"));
    }
    parts.join(" · ")
}

fn render_swarm_view(out: &mut String, view: &SwarmProgressView, color: bool) {
    // @sace-calls format_watch_eta @sace-calls render_agent_table @sace-calls format_watch_duration @sace-calls watch_paint
    let filled = (usize::from(view.percent.min(100)) * PROGRESS_BAR_WIDTH + 50) / 100;
    let empty = PROGRESS_BAR_WIDTH.saturating_sub(filled);
    let bar = format!(
        "[{}{}]",
        watch_paint(
            color,
            if view.percent >= 100 {
                ANSI_SAGE
            } else {
                ANSI_TERRACOTTA
            },
            &"█".repeat(filled)
        ),
        watch_paint(color, ANSI_DIM, &"░".repeat(empty))
    );
    let mut summary = vec![format!("{:>3}% complete", view.percent)];
    match (view.slices_done, view.slices_total) {
        (Some(done), Some(total)) if total > 0 => summary.push(format!("{done}/{total} slices")),
        _ if !view.agents.is_empty() => {
            let total = u64::try_from(view.agents.len()).unwrap_or(u64::MAX);
            summary.push(format!("{}/{total} landed", view.phase_counts.landed));
        }
        _ => summary.push("no active swarm agents".to_owned()),
    }
    if let Some(eta_text) = format_watch_eta(view) {
        summary.push(eta_text);
    }
    let _ = writeln!(out, "{bar}  {}", summary.join(" · "));
    let _ = writeln!(
        out,
        "Phases: {} {} · {} {} · {} {} · {} {}",
        watch_paint(color, ANSI_TEAL, "Exploring"),
        view.phase_counts.exploring,
        watch_paint(color, ANSI_OCHRE, "Editing"),
        view.phase_counts.editing,
        watch_paint(color, ANSI_SAGE, "Verifying"),
        view.phase_counts.verifying,
        watch_paint(color, ANSI_SAGE, "Landed"),
        view.phase_counts.landed,
    );
    if view.agents.is_empty() {
        out.push_str("No active agents reported. Waiting for swarm activity...\n");
    } else {
        out.push('\n');
        render_agent_table(out, &view.agents, color);
    }
    if !view.alerts.is_empty() {
        out.push('\n');
        let heading = format!("STALL / LOOP ALERTS ({}):", view.alerts.len());
        let _ = writeln!(out, "{}", watch_paint(color, ANSI_CRIMSON_BOLD, &heading));
        for alert in &view.alerts {
            let tag = watch_paint(color, ANSI_CRIMSON_BOLD, &format!("[{}]", alert.kind));
            let agent = watch_paint(color, ANSI_CREAM, &alert.agent_id);
            let suffix = alert
                .elapsed_secs
                .map_or_else(String::new, |s| format!(" ({})", format_watch_duration(s)));
            let _ = writeln!(out, "  ! {tag} {agent}: {}{suffix}", alert.reason);
        }
    }
}

fn render_agent_table(out: &mut String, agents: &[AgentRow], color: bool) {
    // @sace-calls phase_label @sace-calls ansi_color @sace-calls format_watch_duration @sace-calls watch_paint
    let headers = [
        "AGENT", "PHASE", "REPO", "TX", "SLICES", "DIAGS", "ELAPSED", "STATUS",
    ];
    let mut widths = headers.map(str::len);
    let rows: Vec<(&AgentRow, [String; 8])> = agents
        .iter()
        .map(|a| {
            let slices = match (a.slices_done, a.slices_total) {
                (Some(d), Some(t)) if t > 0 => format!("{d}/{t}"),
                _ => a
                    .commits_landed
                    .filter(|&n| n > 0)
                    .map_or_else(|| "-".to_owned(), |n| format!("{n} landed")),
            };
            let cols = [
                a.agent_id.clone(),
                a.phase.phase_label().to_owned(),
                a.repo_id.clone().unwrap_or_else(|| "-".to_owned()),
                a.tx_id
                    .map_or_else(|| "-".to_owned(), |id| format!("#{id}")),
                slices,
                a.diagnostics
                    .map_or_else(|| "-".to_owned(), |n| n.to_string()),
                a.elapsed_secs
                    .map_or_else(|| "-".to_owned(), format_watch_duration),
                if a.stalled {
                    a.stall_kind
                        .as_deref()
                        .map_or_else(|| "STALLED".to_owned(), str::to_ascii_uppercase)
                } else {
                    "ok".to_owned()
                },
            ];
            for (i, c) in cols.iter().enumerate() {
                widths[i] = widths[i].max(c.len());
            }
            (a, cols)
        })
        .collect();
    let mut hline = String::new();
    for (i, h) in headers.iter().enumerate() {
        if i > 0 {
            hline.push_str("  ");
        }
        let _ = write!(hline, "{h:<w$}", w = widths[i]);
    }
    let _ = writeln!(out, "{}", watch_paint(color, ANSI_DIM, hline.trim_end()));
    for (agent, cols) in &rows {
        let mut line = String::new();
        for (i, col) in cols.iter().enumerate() {
            if i > 0 {
                line.push_str("  ");
            }
            let padded = format!("{col:<w$}", w = widths[i]);
            let styled = match i {
                1 => watch_paint(color, agent.phase.ansi_color(), &padded),
                5 if agent.diagnostics.is_some_and(|d| d > 0) => {
                    watch_paint(color, ANSI_OCHRE, &padded)
                }
                7 if agent.stalled => watch_paint(color, ANSI_CRIMSON_BOLD, &padded),
                7 => watch_paint(color, ANSI_SAGE, &padded),
                _ => padded,
            };
            line.push_str(&styled);
        }
        let _ = writeln!(out, "{}", line.trim_end());
    }
}

fn render_basic_diagnostics(out: &mut String, diagnostics: &Value, color: bool) {
    // @sace-calls watch_paint
    let note = watch_paint(
        color,
        ANSI_DIM,
        "Swarm progress: unavailable (server does not report swarm_progress)",
    );
    let _ = writeln!(out, "{note}");
    let q = &diagnostics["queues"];
    let _ = writeln!(
        out,
        "Queues: compile workers {}/{} (queue {}) · free slots {} · active txs {}",
        q["compile_active_workers"].as_u64().unwrap_or(0),
        q["compile_worker_capacity"].as_u64().unwrap_or(0),
        q["compile_queue_depth"].as_u64().unwrap_or(0),
        q["free_compile_slots"].as_u64().unwrap_or(0),
        q["active_txs"].as_u64().unwrap_or(0),
    );
    let repos = &diagnostics["repos"];
    let _ = writeln!(
        out,
        "Repos: {}/{} healthy ({} degraded)",
        repos["healthy"].as_u64().unwrap_or(0),
        repos["total"].as_u64().unwrap_or(0),
        repos["degraded"].as_u64().unwrap_or(0),
    );
    if let Some(items) = repos["items"].as_array().filter(|items| !items.is_empty()) {
        let headers = ["REPO", "DB", "TXS", "STATUS"];
        let mut w = headers.map(str::len);
        let rows: Vec<[String; 4]> = items
            .iter()
            .map(|item| {
                let db = item["db_health"].as_str().unwrap_or("unknown").to_owned();
                let status = if item["sync_failed"].as_bool().unwrap_or(false) {
                    format!(
                        "sync error: {}",
                        item["sync_error"].as_str().unwrap_or("sync failed")
                    )
                } else if item["degraded_adapters"]
                    .as_array()
                    .is_some_and(|l| !l.is_empty())
                {
                    "degraded adapters".to_owned()
                } else if db == "unavailable" {
                    "db unavailable".to_owned()
                } else {
                    "ok".to_owned()
                };
                let row = [
                    item["repo_id"].as_str().unwrap_or("-").to_owned(),
                    db,
                    item["active_txs"].as_u64().unwrap_or(0).to_string(),
                    status,
                ];
                for (i, cell) in row.iter().enumerate() {
                    w[i] = w[i].max(cell.len());
                }
                row
            })
            .collect();
        let _ = writeln!(
            out,
            "  {:<w0$}  {:<w1$}  {:<w2$}  {}",
            headers[0],
            headers[1],
            headers[2],
            headers[3],
            w0 = w[0],
            w1 = w[1],
            w2 = w[2]
        );
        for row in &rows {
            let styled = watch_paint(
                color,
                if row[3] == "ok" {
                    ANSI_SAGE
                } else {
                    ANSI_CRIMSON
                },
                &row[3],
            );
            let _ = writeln!(
                out,
                "  {:<w0$}  {:<w1$}  {:<w2$}  {styled}",
                row[0],
                row[1],
                row[2],
                w0 = w[0],
                w1 = w[1],
                w2 = w[2]
            );
        }
    }
    for e in repos["degraded_adapters"].as_array().into_iter().flatten() {
        let line = format!(
            "  ! [ADAPTER] {} ({}): {}",
            e["repo_id"].as_str().unwrap_or("-"),
            e["language"].as_str().unwrap_or("-"),
            e["health"].as_str().unwrap_or("degraded")
        );
        let _ = writeln!(out, "{}", watch_paint(color, ANSI_CRIMSON, &line));
    }
    for e in repos["failed_syncs"].as_array().into_iter().flatten() {
        let line = format!(
            "  ! [SYNC] {}: {}",
            e["repo_id"].as_str().unwrap_or("-"),
            e["error"].as_str().unwrap_or("sync failed")
        );
        let _ = writeln!(out, "{}", watch_paint(color, ANSI_CRIMSON, &line));
    }
}

mod parse;
#[cfg(test)]
use parse::parse_watch_eta;
use parse::{
    format_watch_duration, format_watch_eta, format_watch_interval, parse_swarm_progress,
    watch_paint,
};

#[cfg(test)]
mod tests;

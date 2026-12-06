use super::super::Result;
use super::args::{Parsed, usage};
use serde_json::{Map, Value, json};
use std::io::{IsTerminal as _, Read};

/// Read a body / file content: `--body` / `--json` inline, else `--file`, else piped stdin.
/// An interactive terminal on stdin fails fast instead of waiting for input forever.
pub(super) fn read_input(
    what: &str,
    inline: Option<&str>,
    file: Option<&str>,
    stdin_is_terminal: bool,
    stdin: &mut dyn Read,
) -> Result<String> {
    if let Some(inline) = inline {
        return Ok(inline.to_string());
    }
    if let Some(file) = file {
        return std::fs::read_to_string(file)
            .map_err(|error| format!("cannot read {file}: {error}").into());
    }
    if stdin_is_terminal {
        return Err(usage(format!(
            "{what}: stdin is a terminal; pass the content with --file <path> or pipe it in, \
             e.g. sgp {what} ... <<'EOF'"
        )));
    }
    let mut input = String::new();
    stdin.read_to_string(&mut input)?;
    Ok(input)
}

pub(super) fn read_stdin_input(
    what: &str,
    inline: Option<&str>,
    file: Option<&str>,
) -> Result<String> {
    let stdin = std::io::stdin();
    let terminal = stdin.is_terminal();
    read_input(what, inline, file, terminal, &mut stdin.lock())
}

/// Whether `target` names a file rather than a symbol (`@sN`, `path::Name`, `sym_…`).
pub(super) fn is_file_target(target: &str) -> bool {
    !(target.starts_with("@s") || target.starts_with("sym_") || target.contains("::"))
}

/// An absolute `out_dir` for `export_git` (the daemon resolves paths from its own cwd).
fn absolute(path: &str) -> Result<String> {
    Ok(std::path::absolute(path)?.to_string_lossy().into_owned())
}

/// What one plain-text command sends.
#[derive(Debug, PartialEq)]
pub(super) enum Plan {
    /// SGP steps under the sticky `tx` block.
    Steps(Vec<Value>),
    /// A raw pipeline (`sgp run`); a missing `tx` block gets the sticky one.
    Raw(Value),
    /// Print the saved session (`sgp tx status`); no server call.
    TxStatus,
}

/// Where a command's body or file content comes from: `(command, inline, file) -> content`.
type InputSource<'a> = dyn Fn(&str, Option<&str>, Option<&str>) -> Result<String> + 'a;

fn plan_cleanup(parsed: &Parsed) -> Result<Plan> {
    let (op, id) = match parsed.positional.as_slice() {
        [] => ("cleanup", parsed.value("id")),
        [action] if action == "retire" => ("cleanup_retire", None),
        [action, id] if action == "retire" => ("cleanup_retire", Some(id.as_str())),
        [action, id] if action == "cancel" => ("cleanup_cancel", Some(id.as_str())),
        [action] if action == "cancel" => {
            return Err(usage("`sgp cleanup cancel` needs a cleanup ID"));
        }
        [action, ..] => {
            return Err(usage(format!(
                "unknown cleanup action `{action}` (expected retire or cancel)"
            )));
        }
    };
    if op != "cleanup" && (parsed.value("id").is_some() || parsed.value("limit").is_some()) {
        return Err(usage("--id and --limit are only for cleanup status"));
    }
    if id.is_some_and(|id| id.trim().is_empty()) {
        return Err(usage("cleanup ID must not be empty"));
    }

    let mut step = Map::new();
    step.insert("op".into(), json!(op));
    if let Some(id) = id {
        step.insert("id".into(), json!(id));
    }
    let reason = parsed.value("reason");
    if op == "cleanup_cancel" {
        let reason = reason
            .filter(|reason| !reason.trim().is_empty())
            .ok_or_else(|| usage("`sgp cleanup cancel` needs a non-empty --reason"))?;
        step.insert("reason".into(), json!(reason));
    } else if reason.is_some() {
        return Err(usage("--reason is only for cleanup cancel"));
    }
    // @sace-calls plan_step
    plan_step(parsed, step)
}

/// Translate a parsed command into SGP steps. `input` supplies piped/heredoc content.
pub(super) fn plan(parsed: &Parsed, has_tx: bool, input: &InputSource<'_>) -> Result<Plan> {
    let pos = |index: usize| parsed.positional.get(index).map_or("", String::as_str);
    let mut step = Map::new();
    let mut put = |key: &str, value: Value| {
        step.insert(key.to_string(), value);
    };
    let prefix = parsed.value("prefix");
    match parsed.command {
        "grep" => {
            put("op", json!("grep"));
            put("pattern", json!(pos(0)));
            if let Some(prefix) = prefix {
                put("prefix", json!(prefix));
            }
        }
        "search" => {
            put("op", json!("search"));
            put("query", json!(pos(0)));
            if let Some(prefix) = prefix {
                put("prefix", json!(prefix));
            }
            if let Some(kind) = parsed.value("kind") {
                put("kind", json!(kind));
            }
        }
        "list" => {
            put("op", json!("list"));
            if let Some(prefix) = prefix {
                put("prefix", json!(prefix));
            }
            if parsed.flag("paths-only") {
                put("paths_only", json!(true));
            }
        }
        "callers" | "split" => {
            put("op", json!(parsed.command));
            put("target", json!(pos(0)));
        }
        // @sace-calls plan_cleanup
        "cleanup" => return plan_cleanup(parsed),
        // @sace-calls plan_replace
        "replace" => return super::replace::plan_replace(parsed),
        "read" => {
            let targets: Vec<&String> = parsed
                .positional
                .iter()
                .chain(parsed.values("target"))
                .collect();
            let Some(first) = targets.first() else {
                return Err(usage("`sgp read` needs a target"));
            };
            let scope = match parsed.value("scope") {
                Some(scope @ ("file" | "symbol")) => scope,
                Some(other) => {
                    return Err(usage(format!(
                        "--scope must be file or symbol, not `{other}`"
                    )));
                }
                None if targets.iter().all(|target| is_file_target(target)) => "file",
                None => "symbol",
            };
            put("op", json!("read"));
            put("scope", json!(scope));
            if targets.len() == 1 {
                put("target", json!(first));
            } else {
                put("targets", json!(targets));
            }
            if parsed.flag("no-bodies") {
                put("bodies", json!(false));
            } else if parsed.value("scope") == Some("file") {
                put("bodies", json!(true));
            }
        }
        "edit" => {
            let target = pos(0);
            put("op", json!("edit"));
            match (parsed.value("old"), parsed.value("new")) {
                (Some(old), Some(new)) => {
                    if parsed.value("body").is_some() || parsed.value("file").is_some() {
                        return Err(usage("--old/--new cannot be combined with a body"));
                    }
                    let key = if is_file_target(target) {
                        "path"
                    } else {
                        "target"
                    };
                    put(key, json!(target));
                    put("old", json!(old));
                    put("new", json!(new));
                }
                (None, None) => {
                    if is_file_target(target) {
                        return Err(usage(
                            "a file takes --old/--new; use `sgp write-file` to replace it whole",
                        ));
                    }
                    if parsed.value("body").is_some() && parsed.value("file").is_some() {
                        return Err(usage("choose one of --body and --file"));
                    }
                    let body = input("edit", parsed.value("body"), parsed.value("file"))?;
                    put("target", json!(target));
                    put("body", json!(body));
                }
                _ => return Err(usage("--old and --new go together")),
            }
            if parsed.flag("validate") {
                put("validate", json!(true));
            }
        }
        "write-file" => {
            let content = input("write-file", None, parsed.value("file"))?;
            put("op", json!("write_file"));
            put("path", json!(pos(0)));
            put("content", json!(content));
            if parsed.flag("overwrite") {
                put("overwrite", json!(true));
            }
            if parsed.flag("validate") {
                put("validate", json!(true));
            }
        }
        "rename" => {
            put("op", json!("rename"));
            put("target", json!(pos(0)));
            put("new_name", json!(pos(1)));
            put("update_references", json!(!parsed.flag("metadata-only")));
            if parsed.flag("validate") {
                put("validate", json!(true));
            }
        }
        "move" => {
            put("op", json!("move"));
            put("moves", json!([{"from_path": pos(0), "to_path": pos(1)}]));
            if parsed.flag("dry-run") {
                put("dry_run", json!(true));
            }
        }
        "diff" => {
            put("op", json!("diff"));
            let range = parsed.positional.first();
            match range.map(|range| range.split_once("..")) {
                Some(Some((from, to))) => {
                    if !from.is_empty() {
                        put("from", json!(from));
                    }
                    if !to.is_empty() {
                        put("to", json!(to));
                    }
                }
                Some(None) => put("commit_id", json!(pos(0))),
                None => {}
            }
            let tx_diff = range.is_none() && has_tx;
            if let Some(prefix) = prefix {
                put(if tx_diff { "path" } else { "path_prefix" }, json!(prefix));
            }
            if parsed.flag("seam-signals") {
                if tx_diff {
                    return Err(usage(
                        "--seam-signals needs a <from>..<to> range or a commit",
                    ));
                }
                put("seam_signals", json!(true));
            }
        }
        "preview" => {
            return Ok(Plan::Steps(vec![
                json!({"op": "diff"}),
                json!({"op": "preview"}),
            ]));
        }
        "test" => {
            put("op", json!("test"));
            match (parsed.value("suite"), &parsed.passthrough) {
                (Some(_), Some(_)) => return Err(usage("choose one of --suite and -- <cmd>")),
                (Some(suite), None) => put("suite", json!(suite)),
                (None, Some(argv)) if !argv.is_empty() => put("command", json!(argv)),
                _ => return Err(usage("`sgp test` needs --suite <s> or -- <cmd>...")),
            }
            if parsed.flag("impacted-only") {
                put("impacted_only", json!(true));
            }
        }
        "commit" => {
            if !has_tx {
                return Err("no open transaction to commit; stage an edit first".into());
            }
            put("op", json!("commit"));
            if let Some(message) = parsed.value("message") {
                put("message", json!(message));
            }
        }
        // @sace-calls plan_pr
        "pr" => return plan_pr(parsed),
        "export-git" => {
            let out = parsed
                .value("out")
                .ok_or_else(|| usage("`sgp export-git` needs --out <dir>"))?;
            put("op", json!("export_git"));
            put("out_dir", json!(absolute(out)?));
            if parsed.flag("surgical") {
                put("surgical", json!(true));
            }
        }
        "run" => {
            if parsed.value("file").is_some() && parsed.value("json").is_some() {
                return Err(usage("choose one of --file, --json and stdin"));
            }
            let text = input("run", parsed.value("json"), parsed.value("file"))?;
            let mut payload: Value = serde_json::from_str(&text)
                .map_err(|error| format!("the pipeline is not valid JSON: {error}"))?;
            let Some(obj) = payload.as_object_mut() else {
                return Err("the pipeline must be a JSON object".into());
            };
            if parsed.flag("validate") {
                obj.insert("validate".into(), json!(true));
            }
            return Ok(Plan::Raw(payload));
        }
        "tx" => match parsed.positional.first().map_or("status", String::as_str) {
            "status" => return Ok(Plan::TxStatus),
            action @ ("abort" | "rebase") => {
                if !has_tx {
                    return Err(format!("no open transaction to {action}").into());
                }
                put("op", json!(action));
            }
            other => {
                return Err(usage(format!(
                    "`sgp tx` takes status, list, show, diff, adopt, export, abort or rebase, not `{other}`"
                )));
            }
        },
        other => return Err(usage(format!("unknown command `{other}`"))),
    }
    plan_step(parsed, step)
}

pub(super) fn plan_step(parsed: &Parsed, mut step: Map<String, Value>) -> Result<Plan> {
    if let Some(limit) = parsed.value("limit") {
        let allow_zero = parsed.command == "cleanup";
        let limit: u64 = limit
            .parse()
            .ok()
            .filter(|limit| allow_zero || *limit > 0)
            .ok_or_else(|| {
                let kind = if allow_zero {
                    "non-negative"
                } else {
                    "positive"
                };
                usage(format!("--limit must be a {kind} integer, got `{limit}`"))
            })?;
        step.insert("limit".into(), json!(limit));
    }
    if parsed.command == "split" && parsed.flag("include-fragments") {
        step.insert("include_fragments".into(), json!(true));
    }
    if parsed.command == "test" && parsed.flag("no-cache") {
        step.insert("no_cache".into(), json!(true));
    }
    Ok(Plan::Steps(vec![Value::Object(step)]))
}

fn plan_pr(parsed: &Parsed) -> Result<Plan> {
    let mut step = Map::new();
    step.insert("op".into(), json!("pr"));
    for (flag, key) in [
        ("stack", "stack"),
        ("draft", "draft"),
        ("dry-run", "dry_run"),
    ] {
        if parsed.flag(flag) {
            step.insert(key.into(), json!(true));
        }
    }
    if let Some(title) = parsed.value("title") {
        step.insert("title".into(), json!(title));
    }
    if let Some(export_dir) = parsed.value("export-dir") {
        if export_dir.trim().is_empty() {
            return Err(usage("--export-dir must not be empty"));
        }
        // @sace-calls absolute
        step.insert("export_dir".into(), json!(absolute(export_dir)?));
    }
    if let Some(commits) = parsed.value("commits") {
        let ids: Vec<&str> = commits
            .split(',')
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .collect();
        if ids.is_empty() {
            return Err(usage("--commits needs at least one commit ID"));
        }
        step.insert("commits".into(), json!(ids));
    }
    if let Some(agent) = parsed.value("agent") {
        let agent = agent.trim();
        if agent.is_empty() {
            return Err(usage("--agent must not be empty"));
        }
        step.insert("agent".into(), json!(agent));
    }
    // @sace-calls plan_step
    plan_step(parsed, step)
}

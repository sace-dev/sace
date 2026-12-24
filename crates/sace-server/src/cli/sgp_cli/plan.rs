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
    /// Print the saved session (`sgp status` or `sgp tx status`); no server call.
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
        "dep" => {
            if pos(0) != "read" {
                return Err(usage("expected `sgp dep read <package>[::<symbol>]`"));
            }
            put("op", json!("dep_read"));
            put("package", json!(pos(1)));
            if let Some(language) = parsed.value("language") {
                put("language", json!(language));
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
        // @sace-calls plan_analyze
        "analyze" => return plan_analyze(parsed),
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
        "delete-file" => {
            let path = pos(0);
            if !is_file_target(path) {
                return Err(usage(
                    "`sgp delete-file` takes a file path; delete a symbol with a `delete` step via `sgp run`",
                ));
            }
            // The canonical `delete` + `path` + `cascade_symbols` step (the `delete_file`
            // wire alias's expansion), so older daemons accept it too.
            put("op", json!("delete"));
            put("path", json!(path));
            put("cascade_symbols", json!(true));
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
        // @sace-calls plan_branch
        "branch" => return plan_branch(parsed),
        // @sace-calls plan_move
        "move" => return plan_move(parsed),
        // @sace-calls plan_diff
        "diff" => return plan_diff(parsed, has_tx),
        // @sace-calls plan_preview
        "preview" => return Ok(plan_preview()),
        // @sace-calls plan_test
        "test" => return plan_test(parsed, has_tx),
        // @sace-calls plan_commit
        "commit" => return plan_commit(parsed, has_tx),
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
        // @sace-calls plan_run
        "run" => return plan_run(parsed, input),
        "status" | "tx" => match parsed.positional.first().map_or("status", String::as_str) {
            "status" => return Ok(Plan::TxStatus),
            action @ ("abort" | "rebase") => {
                if !has_tx {
                    return Err(format!("no open transaction to {action}").into());
                }
                put("op", json!(action));
            }
            other => {
                return Err(usage(super::suggest::unknown_tx_action(other)));
            }
        },
        other => return Err(usage(super::suggest::unknown_command(other))),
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
    if parsed.flag("export-only") {
        if parsed.flag("stack")
            || parsed.flag("draft")
            || parsed.flag("dry-run")
            || parsed.value("title").is_some()
            || parsed.value("export-dir").is_some()
            || parsed.value("commits").is_some()
            || parsed.value("agent").is_some()
        {
            return Err(usage(
                "`sgp pr --export-only` only accepts --out <dir>, --branch <b> and --surgical",
            ));
        }
        let out = parsed
            .value("out")
            .ok_or_else(|| usage("`sgp pr --export-only` needs --out <dir>"))?;
        let mut step = Map::new();
        step.insert("op".into(), json!("export_git"));
        // @sace-calls absolute
        step.insert("out_dir".into(), json!(absolute(out)?));
        if parsed.flag("surgical") {
            step.insert("surgical".into(), json!(true));
        }
        // @sace-calls plan_step
        return plan_step(parsed, step);
    }
    if parsed.value("out").is_some() || parsed.value("branch").is_some() || parsed.flag("surgical")
    {
        return Err(usage(
            "--out, --branch and --surgical require --export-only on `sgp pr`",
        ));
    }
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

fn plan_analyze(parsed: &Parsed) -> Result<Plan> {
    // @sace-calls plan_analyze
    let mut step = Map::new();
    match parsed.positional.as_slice() {
        [mode, file] if mode == "split" => {
            if parsed.value("prefix").is_some() {
                return Err(usage("--prefix is only for `sgp analyze orphans`"));
            }
            step.insert("op".into(), json!("split"));
            step.insert("target".into(), json!(file));
            if parsed.flag("include-fragments") {
                step.insert("include_fragments".into(), json!(true));
            }
        }
        [mode] if mode == "split" => {
            return Err(usage("`sgp analyze split` needs a <file> argument"));
        }
        [mode, rest @ ..] if mode == "orphans" => {
            if parsed.flag("include-fragments") {
                return Err(usage("--include-fragments is only for `sgp analyze split`"));
            }
            step.insert("op".into(), json!("audit_bloat"));
            step.insert("orphan_symbols".into(), json!(true));
            if let Some(range) = rest.first() {
                match range.split_once("..") {
                    Some((from, to)) => {
                        if !from.is_empty() {
                            step.insert("from".into(), json!(from));
                        }
                        if !to.is_empty() {
                            step.insert("to".into(), json!(to));
                        }
                    }
                    None => {
                        step.insert("commit_id".into(), json!(range));
                    }
                }
            }
            if let Some(prefix) = parsed.value("prefix") {
                step.insert("path_prefix".into(), json!(prefix));
            }
        }
        [other, ..] => {
            return Err(usage(format!(
                "unknown analyze mode `{other}` (expected split or orphans)"
            )));
        }
        [] => return Err(usage("`sgp analyze` needs `split` or `orphans`")),
    }
    // @sace-calls plan_step
    plan_step(parsed, step)
}

fn plan_diff(parsed: &Parsed, has_tx: bool) -> Result<Plan> {
    // @sace-calls plan_diff
    let range = parsed.positional.first();
    let prefix = parsed.value("prefix");
    if parsed.flag("validate") {
        if range.is_some() || parsed.flag("seam-signals") {
            return Err(usage(
                "--validate previews the open transaction and cannot be combined with a commit/range or --seam-signals",
            ));
        }
        let mut diff_step = Map::new();
        diff_step.insert("op".into(), json!("diff"));
        if let Some(prefix) = prefix {
            diff_step.insert("path".into(), json!(prefix));
        }
        return Ok(Plan::Steps(vec![
            Value::Object(diff_step),
            json!({"op": "preview"}),
        ]));
    }
    let mut step = Map::new();
    step.insert("op".into(), json!("diff"));
    match range.map(|range| range.split_once("..")) {
        Some(Some((from, to))) => {
            if !from.is_empty() {
                step.insert("from".into(), json!(from));
            }
            if !to.is_empty() {
                step.insert("to".into(), json!(to));
            }
        }
        Some(None) => {
            step.insert("commit_id".into(), json!(range.map_or("", String::as_str)));
        }
        None => {}
    }
    let tx_diff = range.is_none() && has_tx;
    if let Some(prefix) = prefix {
        step.insert(
            if tx_diff { "path" } else { "path_prefix" }.into(),
            json!(prefix),
        );
    }
    if parsed.flag("seam-signals") {
        if tx_diff {
            return Err(usage(
                "--seam-signals needs a <from>..<to> range or a commit",
            ));
        }
        step.insert("seam_signals".into(), json!(true));
    }
    // @sace-calls plan_step
    plan_step(parsed, step)
}

fn plan_test(parsed: &Parsed, has_tx: bool) -> Result<Plan> {
    // @sace-calls plan_test
    let mut step = Map::new();
    if parsed.flag("plan") {
        if parsed.value("suite").is_some() || parsed.passthrough.is_some() {
            return Err(usage(
                "`sgp test --plan` cannot be combined with --suite or -- <cmd>",
            ));
        }
        if !parsed.flag("impacted-only") {
            return Err(usage("`sgp test --plan` requires --impacted-only"));
        }
        let targets: Vec<&String> = parsed
            .positional
            .iter()
            .chain(parsed.values("target"))
            .collect();
        if targets.is_empty() && !has_tx {
            return Err(usage(
                "`sgp test --plan --impacted-only` needs an open transaction or target(s)",
            ));
        }
        step.insert("op".into(), json!("impacted"));
        if targets.len() == 1 {
            step.insert("target".into(), json!(targets[0]));
        } else if targets.len() > 1 {
            step.insert("targets".into(), json!(targets));
        }
    } else {
        if let Some(extra) = parsed.positional.first() {
            return Err(usage(format!(
                "unexpected argument `{extra}` for `sgp test`"
            )));
        }
        if !parsed.values("target").is_empty() {
            return Err(usage(
                "--target is only valid with `sgp test --plan --impacted-only`",
            ));
        }
        step.insert("op".into(), json!("test"));
        match (parsed.value("suite"), &parsed.passthrough) {
            (Some(_), Some(_)) => return Err(usage("choose one of --suite and -- <cmd>")),
            (Some(suite), None) => {
                step.insert("suite".into(), json!(suite));
            }
            (None, Some(argv)) if !argv.is_empty() => {
                step.insert("command".into(), json!(argv));
            }
            _ => return Err(usage("`sgp test` needs --suite <s> or -- <cmd>...")),
        }
        if parsed.flag("impacted-only") {
            step.insert("impacted_only".into(), json!(true));
        }
    }
    // @sace-calls plan_step
    plan_step(parsed, step)
}

fn plan_run(parsed: &Parsed, input: &InputSource<'_>) -> Result<Plan> {
    // @sace-calls plan_run
    let inline = match (parsed.value("pipeline"), parsed.value("json")) {
        (Some(_), Some(_)) => {
            return Err(usage("choose one of --file, --pipeline, --json and stdin"));
        }
        (Some(pipeline), None) => Some(pipeline),
        (None, Some(inline)) => Some(inline),
        (None, None) => None,
    };
    if parsed.value("file").is_some() && inline.is_some() {
        return Err(usage("choose one of --file, --pipeline, --json and stdin"));
    }
    let text = input("run", inline, parsed.value("file"))?;
    let mut payload: Value = serde_json::from_str(&text)
        .map_err(|error| format!("the pipeline is not valid JSON: {error}"))?;
    let Some(obj) = payload.as_object_mut() else {
        return Err("the pipeline must be a JSON object".into());
    };
    if parsed.flag("validate") {
        obj.insert("validate".into(), json!(true));
    }
    Ok(Plan::Raw(payload))
}

/// `sgp move <from1> <to1> [<from2> <to2> ...] [--dry-run] [--raw]`: one bulk `move` step.
/// `--raw` relocates the files verbatim in any language and rewrites no reference to them.
fn plan_move(parsed: &Parsed) -> Result<Plan> {
    if parsed.positional.len() < 2 || !parsed.positional.len().is_multiple_of(2) {
        return Err(usage(
            "`sgp move` takes pairs of paths: <from1> <to1> [<from2> <to2> ...]",
        ));
    }
    let moves: Vec<Value> = parsed
        .positional
        .chunks_exact(2)
        .map(|pair| json!({"from_path": pair[0], "to_path": pair[1]}))
        .collect();
    let mut step = Map::new();
    step.insert("op".into(), json!("move"));
    step.insert("moves".into(), json!(moves));
    if parsed.flag("dry-run") {
        step.insert("dry_run".into(), json!(true));
    }
    if parsed.flag("raw") {
        step.insert("raw".into(), json!(true));
    }
    plan_step(parsed, step)
}

/// `sgp commit`: the `commit` step, or with `--dry-run` the `preview` step, which runs the same
/// checks and lands nothing.
fn plan_commit(parsed: &Parsed, has_tx: bool) -> Result<Plan> {
    if !has_tx {
        return Err("no open transaction to commit; stage an edit first".into());
    }
    if parsed.flag("dry-run") {
        return Ok(Plan::Steps(vec![json!({"op": "preview"})]));
    }
    let mut step = json!({"op": "commit"});
    if let Some(message) = parsed.value("message") {
        step["message"] = json!(message);
    }
    Ok(Plan::Steps(vec![step]))
}

/// `sgp branch`: one `branch` step. A branch is created from `main` unless `--from` says otherwise.
fn plan_branch(parsed: &Parsed) -> Result<Plan> {
    let mut args = parsed.positional.iter().map(String::as_str);
    let mut step = match (args.next().unwrap_or("list"), args.next()) {
        ("list", None) => json!({"op": "branch", "action": "list"}),
        ("create", Some(name)) => json!({
            "op": "branch", "action": "create", "name": name,
            "from_ref": parsed.value("from").unwrap_or("main"),
        }),
        ("delete", Some(name)) => json!({"op": "branch", "action": "delete", "name": name}),
        _ => {
            return Err(usage(
                "use `sgp branch list`, `sgp branch create <name> [--from <ref|commit>] \
                 [--reason experiment|breaking_migration|release|quarantine]` or \
                 `sgp branch delete <name>`",
            ));
        }
    };
    if let Some(reason) = parsed.value("reason") {
        step["reason"] = json!(reason);
    }
    Ok(Plan::Steps(vec![step]))
}

/// `sgp preview`: the staged diff, then the impact of the transaction.
fn plan_preview() -> Plan {
    Plan::Steps(vec![json!({"op": "diff"}), json!({"op": "preview"})])
}

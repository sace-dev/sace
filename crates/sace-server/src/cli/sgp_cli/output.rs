use super::session::SessionState;
use serde_json::Value;
use std::fmt::Write as _;

/// Lines of test output shown after a pass/fail verdict.
const TEST_TAIL_LINES: usize = 40;

/// What a command prints and whether it succeeded.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Rendered {
    pub(super) stdout: String,
    pub(super) stderr: String,
    pub(super) ok: bool,
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

/// Collapse runs of whitespace (multi-line contracts) onto one line.
pub(super) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `path:line  @sN  name  detail`.
fn row(out: &mut String, item: &Value, line: Option<u64>, detail: &str) {
    let path = item["path"].as_str().unwrap_or("?");
    let handle = item["handle"].as_str().unwrap_or("-");
    let name = item["name"]
        .as_str()
        .or_else(|| item["display_name"].as_str())
        .unwrap_or_default();
    let line = line
        .or_else(|| item["source_line"].as_u64())
        .map_or_else(String::new, |line| format!(":{line}"));
    let _ = writeln!(out, "{path}{line}  {handle}  {name}  {}", one_line(detail));
}

fn render_grep(result: &Value, out: &mut String) {
    for hit in result["hits"].as_array().into_iter().flatten() {
        let lines: Vec<&Value> = hit["lines"].as_array().into_iter().flatten().collect();
        if lines.is_empty() {
            row(out, hit, None, "");
        }
        for line in lines {
            row(out, hit, line["file_line"].as_u64(), text(line, "text"));
        }
    }
}

fn render_search(result: &Value, out: &mut String) {
    for item in result["matches"].as_array().into_iter().flatten() {
        row(out, item, None, text(item, "contract"));
    }
}

fn render_callers(result: &Value, out: &mut String) {
    for item in result["callers"].as_array().into_iter().flatten() {
        let site = &item["call_site"];
        let detail = site["text"]
            .as_str()
            .unwrap_or_else(|| text(item, "contract"));
        row(out, item, site["file_line"].as_u64(), detail);
    }
}

fn render_split(result: &Value, out: &mut String) {
    let path = result["path"]
        .as_str()
        .or_else(|| result["container_id"].as_str())
        .unwrap_or("?");
    let total_lines = result["total_lines"].as_u64().unwrap_or_default();
    let _ = writeln!(out, "{path} ({total_lines} lines)");

    if let Some(tests) = result.get("test_cluster").filter(|v| v.is_object()) {
        let lines = tests["line_count"].as_u64().unwrap_or_default();
        let assoc_imports = tests["associated_imports"].as_array().map_or(0, Vec::len);
        let names: Vec<&str> = tests["symbols"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let imports_suffix = if assoc_imports > 0 {
            format!(", {assoc_imports} associated imports")
        } else {
            String::new()
        };
        let _ = writeln!(
            out,
            "tests ({lines} lines, {} symbols{imports_suffix}): {}",
            names.len(),
            names.join(", ")
        );
    }

    let clusters = result["clusters"].as_array();
    if let Some(clusters) = clusters.filter(|c| !c.is_empty()) {
        let _ = writeln!(out, "clusters ({}):", clusters.len());
        for cluster in clusters {
            let name = text(cluster, "suggested_name");
            let lines = cluster["line_count"].as_u64().unwrap_or_default();
            let internal_edges = cluster["internal_edges"].as_u64().unwrap_or_default();
            let external_callers = cluster["external_callers"].as_array().map_or(0, Vec::len);
            let assoc_imports = cluster["associated_imports"].as_array().map_or(0, Vec::len);
            let names: Vec<&str> = cluster["symbols"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let imports_suffix = if assoc_imports > 0 {
                format!(", {assoc_imports} associated imports")
            } else {
                String::new()
            };
            let _ = writeln!(
                out,
                "  {name} ({lines} lines, {} symbols, {internal_edges} internal edges, {external_callers} external callers{imports_suffix}): {}",
                names.len(),
                names.join(", ")
            );
        }
    } else if result.get("test_cluster").is_none_or(Value::is_null) {
        let _ = writeln!(out, "no live symbols");
    }

    if let Some(exports) = result["cross_cluster_exports"]
        .as_array()
        .filter(|e| !e.is_empty())
    {
        let _ = writeln!(
            out,
            "cross-cluster visibility boundaries ({}):",
            exports.len()
        );
        for export in exports {
            let name = text(export, "name");
            let from = text(export, "from_cluster");
            let refs: Vec<&str> = export["referenced_by_clusters"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let _ = writeln!(
                out,
                "  {name} (from {from} -> referenced by {})",
                refs.join(", ")
            );
        }
    }

    let shared_imports = result["shared_imports"].as_array().map_or(0, Vec::len);
    let omitted_fragments = result["omitted_fragments"].as_u64().unwrap_or_default();
    if shared_imports > 0 {
        let _ = writeln!(out, "Shared imports: {shared_imports}");
    }
    if omitted_fragments > 0 {
        let _ = writeln!(
            out,
            "Suppressed fragments: {omitted_fragments} (pass --include-fragments for raw view)"
        );
    }
}

fn render_cleanup(result: &Value, out: &mut String) {
    for action in ["retired", "cancelled"] {
        if let Some(ids) = result[action].as_array() {
            let ids: Vec<&str> = ids.iter().filter_map(Value::as_str).collect();
            if ids.is_empty() {
                let _ = writeln!(out, "no cleanups {action}");
            } else {
                let _ = writeln!(out, "{action} cleanup: {}", ids.join(", "));
                if let Some(commit) = commit_id(result) {
                    let _ = writeln!(out, "commit {commit}");
                }
            }
            return;
        }
    }

    let Some(cleanups) = result["cleanups"]
        .as_array()
        .filter(|items| !items.is_empty())
    else {
        out.push_str("no active cleanups\n");
        return;
    };
    let total = result["total_remaining"].as_u64().unwrap_or_default();
    let ready = result["ready_to_retire"].as_array();
    let _ = writeln!(
        out,
        "{total} remaining across {} cleanup(s)",
        cleanups.len()
    );
    for cleanup in cleanups {
        let id = text(cleanup, "id");
        let remaining = cleanup["remaining"].as_u64().unwrap_or_default();
        let status = if ready.is_some_and(|ids| ids.iter().any(|value| value.as_str() == Some(id)))
        {
            "ready to retire"
        } else if cleanup["complete"] == true {
            "complete"
        } else {
            "in progress"
        };
        let _ = writeln!(out, "{id}: {remaining} remaining ({status})");

        let mut dirs: Vec<(&str, u64)> = cleanup["by_directory"]
            .as_object()
            .into_iter()
            .flatten()
            .filter_map(|(dir, count)| Some((dir.as_str(), count.as_u64()?)))
            .collect();
        dirs.sort_unstable_by_key(|&(dir, count)| (std::cmp::Reverse(count), dir));
        if !dirs.is_empty() {
            let _ = writeln!(out, "  top directories:");
            for (dir, count) in dirs.into_iter().take(5) {
                let _ = writeln!(out, "    {dir}: {count}");
            }
        }

        if let Some(violations) = cleanup["violations"]
            .as_array()
            .filter(|items| !items.is_empty())
        {
            let _ = writeln!(out, "  sample violations:");
            for violation in violations {
                let _ = write!(out, "    {}", text(violation, "path"));
                let symbol = violation["symbol_name"]
                    .as_str()
                    .or_else(|| violation["symbol_id"].as_str());
                if let Some(symbol) = symbol {
                    let _ = write!(out, "::{symbol}");
                }
                if let Some(line) = violation["line"].as_u64() {
                    let location = if symbol.is_some() { "symbol" } else { "import" };
                    let _ = write!(out, " ({location} line {line})");
                }
                let _ = writeln!(
                    out,
                    "  {} ({})",
                    text(violation, "matched_term"),
                    text(violation, "scope")
                );
            }
        }
        if cleanup["truncated"] == true {
            let _ = writeln!(out, "  more violations available via --limit");
        }
    }
}

fn render_rename(last: &Value, result: &Value, out: &mut String, err: &mut String) {
    let metadata_only = last["update_references"] == false;
    let suffix = if metadata_only {
        " (metadata-only)"
    } else {
        ""
    };
    if let (Some(old), Some(new)) = (last["old_name"].as_str(), last["new_name"].as_str()) {
        let _ = writeln!(out, "renamed {old} -> {new}{suffix}");
    } else {
        let sym = last["renamed_symbol"].as_str().unwrap_or("symbol");
        let _ = writeln!(out, "renamed {sym}{suffix}");
    }
    if !metadata_only {
        if let Some(n) = last["definition_occurrences"].as_u64() {
            let _ = writeln!(out, "  definition: {n} occurrence(s)");
        }
        let callers: Vec<&Value> = last["updated_callers"]
            .as_array()
            .into_iter()
            .flatten()
            .collect();
        if callers.is_empty() {
            let _ = writeln!(out, "  updated callers: 0");
        } else {
            let _ = writeln!(out, "  updated callers ({}):", callers.len());
            for caller in callers {
                let name = caller["name"]
                    .as_str()
                    .or_else(|| caller["symbol_id"].as_str())
                    .unwrap_or("?");
                let n = caller["occurrences"].as_u64().unwrap_or_default();
                let _ = writeln!(out, "    {name} ({n} occurrence(s))");
            }
        }
        let imports: Vec<&Value> = last["updated_imports"]
            .as_array()
            .into_iter()
            .flatten()
            .collect();
        if imports.is_empty() {
            let _ = writeln!(out, "  updated imports: 0");
        } else {
            let _ = writeln!(out, "  updated imports ({}):", imports.len());
            for imp in imports {
                let path = imp["path"]
                    .as_str()
                    .or_else(|| imp["container_id"].as_str())
                    .unwrap_or("?");
                let _ = writeln!(out, "    {path}");
            }
        }
        let unchanged: Vec<&Value> = last["unchanged_callers"]
            .as_array()
            .into_iter()
            .flatten()
            .collect();
        if !unchanged.is_empty() {
            let _ = writeln!(out, "  unchanged callers ({}):", unchanged.len());
            for caller in unchanged {
                let name = caller["name"]
                    .as_str()
                    .or_else(|| caller["symbol_id"].as_str())
                    .unwrap_or("?");
                let reason = caller["reason"].as_str().unwrap_or("unchanged");
                let _ = writeln!(out, "    {name}: {reason}");
            }
        }
    }
    render_diagnostics(last, err);
    match result["tx_id"].as_u64() {
        Some(id) if result["tx_alive"] == true => {
            let _ = writeln!(out, "tx {id} open");
        }
        _ => {
            let _ = writeln!(out, "ok");
        }
    }
}

fn render_list(result: &Value, out: &mut String) {
    for item in result["containers"].as_array().into_iter().flatten() {
        if let Some(path) = item.as_str() {
            let _ = writeln!(out, "{path}");
        } else {
            let path = text(item, "path");
            let language = text(item, "language");
            if let (Some(declarations), Some(synthetic)) =
                (item["declarations"].as_u64(), item["synthetic"].as_u64())
            {
                let _ = write!(
                    out,
                    "{path}  {language}  {declarations} declarations, {synthetic} synthetic"
                );
                if let Some(lines) = item["physical_lines"].as_u64() {
                    let _ = write!(out, ", {lines} lines");
                }
                out.push('\n');
            } else {
                let members = item["member_count"].as_u64().unwrap_or_default();
                let _ = writeln!(out, "{path}  {language}  {members} entries");
            }
        }
    }
}

fn render_outline(container: &Value, out: &mut String) {
    if let Some(files) = container["files"].as_object() {
        for source in files.values().filter_map(Value::as_str) {
            out.push_str(source);
            if !source.ends_with('\n') {
                out.push('\n');
            }
        }
        return;
    }
    let path = text(container, "path");
    let _ = writeln!(out, "// {path}");
    let _ = writeln!(
        out,
        "// Body: sgp read '{path}::Symbol' | Full source: sgp read '{path}' --scope file"
    );
    for import in container["external_imports"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let _ = writeln!(out, "{}", import.as_str().unwrap_or_default());
    }
    for item in container["outline"].as_array().into_iter().flatten() {
        let _ = writeln!(
            out,
            "{}  {}  {}",
            item["handle"].as_str().unwrap_or("-"),
            text(item, "name"),
            one_line(text(item, "contract"))
        );
    }
}

fn render_read(result: &Value, out: &mut String) {
    if result.get("outline").is_some() || result.get("files").is_some() {
        render_outline(result, out);
        return;
    }
    if let Some(containers) = result["containers"].as_array() {
        for container in containers {
            render_outline(container, out);
        }
        return;
    }
    for (index, entry) in result["symbols"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let symbol = &entry["symbol"];
        if index > 0 {
            out.push('\n');
        }
        let _ = writeln!(
            out,
            "// {}:{}  {}  {}",
            text(entry, "path"),
            entry["source_line"].as_u64().unwrap_or_default(),
            symbol["handle"].as_str().unwrap_or("-"),
            text(symbol, "display_name")
        );
        if let Some(body) = symbol["body"].as_str() {
            out.push_str(body);
            if !body.ends_with('\n') {
                out.push('\n');
            }
        } else {
            let surface = symbol
                .pointer("/contract/surface")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let _ = writeln!(out, "{}", one_line(surface));
        }
    }
}

/// The unified diff of a `diff_tx` / `diff_refs` result; `None` when nothing changed.
fn render_diff(result: &Value, out: &mut String) -> bool {
    let start = out.len();
    if let Some(unified) = result["unified_diff"]
        .as_str()
        .filter(|diff| !diff.is_empty())
    {
        out.push_str(unified);
    } else {
        for key in ["symbols", "imports", "files"] {
            for entry in result[key].as_array().into_iter().flatten() {
                if let Some(diff) = entry["diff"].as_str().filter(|diff| !diff.is_empty()) {
                    out.push_str(diff);
                    if !diff.ends_with('\n') {
                        out.push('\n');
                    }
                }
            }
        }
    }
    if let Some(signals) = result
        .get("seam_signals")
        .or_else(|| result.pointer("/value/seam_signals"))
        .filter(|signals| !signals.is_null())
    {
        let _ = writeln!(
            out,
            "# seam signals\n{}",
            serde_json::to_string_pretty(signals).unwrap_or_default()
        );
    }
    out.len() > start
}

pub(super) fn render_diagnostics(result: &Value, err: &mut String) {
    for key in ["diagnostics", "head_diagnostics", "advisory_diagnostics"] {
        for item in result[key].as_array().into_iter().flatten() {
            let message = item["message"]
                .as_str()
                .map_or_else(|| item.to_string(), str::to_string);
            let severity = item["severity"].as_str().unwrap_or("diagnostic");
            let place = match (item["path"].as_str(), item["line"].as_u64()) {
                (Some(path), Some(line)) => format!("{path}:{line}: "),
                (Some(path), None) => format!("{path}: "),
                (None, line) => match (item["symbol_id"].as_str(), line) {
                    (Some(symbol), Some(line)) => format!("{symbol}:{line}: "),
                    (Some(symbol), None) => format!("{symbol}: "),
                    (None, _) => String::new(),
                },
            };
            let _ = writeln!(err, "{severity}: {place}{message}");
        }
    }
}

/// The last `lines` lines of `text`.
pub(super) fn tail(text: &str, lines: usize) -> &str {
    let body = text.trim_end_matches('\n');
    match body.rmatch_indices('\n').nth(lines.saturating_sub(1)) {
        Some((index, _)) => &text[index + 1..],
        None => text,
    }
}

/// `test passed` / `test failed` and the tail of each command's output.
fn render_test(result: &Value, out: &mut String) -> bool {
    if matches!(result["status"].as_str(), Some("queued" | "running")) {
        let _ = writeln!(
            out,
            "test {}: job {}",
            text(result, "status"),
            result["job_id"].as_str().unwrap_or("?")
        );
        return true;
    }
    let passed = result["passed"] == true;
    let commands: Vec<&Value> = match result["commands"].as_array() {
        Some(commands) => commands.iter().collect(),
        None => vec![result],
    };
    for command in commands {
        if let Some(argv) = command["argv"]
            .as_array()
            .or_else(|| command["command"].as_array())
        {
            let words: Vec<&str> = argv.iter().filter_map(Value::as_str).collect();
            let _ = writeln!(out, "$ {}", words.join(" "));
        }
        for stream in ["stdout", "stderr"] {
            let output = text(command, stream);
            if !output.trim().is_empty() {
                out.push_str(tail(output, TEST_TAIL_LINES));
                if !output.ends_with('\n') {
                    out.push('\n');
                }
            }
        }
    }
    let verdict = if passed {
        "passed"
    } else if result["timed_out"] == true {
        "failed (TIMED OUT)"
    } else {
        "failed"
    };
    if result["cached"] == true {
        if let Some(original_ms) = result["original_duration_ms"].as_u64() {
            let _ = writeln!(out, "test {verdict} [cached, original {original_ms}ms]");
        } else {
            let _ = writeln!(out, "test {verdict} [cached]");
        }
    } else {
        let _ = writeln!(out, "test {verdict}");
    }
    passed
}

/// The commit id a `commit` result names.
fn commit_id(result: &Value) -> Option<&str> {
    ["commit_id", "commit", "head", "new_head"]
        .iter()
        .find_map(|key| result[*key].as_str())
}

fn render_warnings(body: &Value, err: &mut String) {
    let warnings = &body["warnings"];
    let mut seen = std::collections::BTreeSet::new();
    for key in [
        "shown",
        "sibling_additions",
        "branch_additions",
        "in_flight_overlap",
    ] {
        for item in warnings[key].as_array().into_iter().flatten() {
            let line = item
                .as_str()
                .map_or_else(|| item.to_string(), str::to_string);
            if !seen.contains(&line) {
                let _ = writeln!(err, "warning: {line}");
                seen.insert(line);
            }
        }
    }
    if let Some(more) = warnings["overflow_count"].as_u64().filter(|more| *more > 0) {
        let _ = writeln!(err, "warning: {more} more not shown");
    }
}

/// Render one pipeline reply for `command`.
pub(super) fn render(command: &str, body: &Value, passed: bool, json_output: bool) -> Rendered {
    let mut rendered = Rendered {
        ok: passed,
        ..Rendered::default()
    };
    render_warnings(body, &mut rendered.stderr);
    if json_output {
        let mut owned = None;
        if command == "diff"
            && body.is_object()
            && body.get("seam_signals").is_none()
            && let Some(signals) = body
                .pointer("/result/steps")
                .and_then(Value::as_array)
                .and_then(|steps| {
                    steps.iter().rev().find_map(|step| {
                        let res = &step["result"];
                        res.get("seam_signals")
                            .or_else(|| res.pointer("/value/seam_signals"))
                            .filter(|signals| !signals.is_null())
                    })
                })
        {
            let mut top = body.clone();
            if let Some(map) = top.as_object_mut() {
                map.insert("seam_signals".into(), signals.clone());
            }
            owned = Some(top);
        }
        let printed = owned.as_ref().unwrap_or(body);
        rendered.stdout = format!("{printed}\n");
        if !passed {
            render_error(command, &body["result"], &mut rendered);
        }
        return rendered;
    }
    let result = &body["result"];
    if !passed {
        render_error(command, result, &mut rendered);
        return rendered;
    }
    let steps: Vec<&Value> = result["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|step| &step["result"])
        .collect();
    let last = steps.last().copied().unwrap_or(&Value::Null);
    let out = &mut rendered.stdout;
    match command {
        "grep" => render_grep(last, out),
        "search" => render_search(last, out),
        "callers" => render_callers(last, out),
        "split" => render_split(last, out),
        "analyze" if last.get("clusters").is_some() || last.get("total_lines").is_some() => {
            render_split(last, out);
        }
        // @sace-calls render_cleanup
        "cleanup" => render_cleanup(last, out),
        "list" => render_list(last, out),
        "read" => render_read(last, out),
        "rename" => render_rename(last, result, out, &mut rendered.stderr),
        // @sace-calls render_replace
        "replace" => super::replace::render_replace(last, result, out, &mut rendered.stderr),
        // @sace-calls render_preview
        "diff" | "commit" if last.get("would_commit").is_some() => {
            rendered.ok = render_preview(&steps, last, out, &mut rendered.stderr);
        }
        "diff" => {
            if !render_diff(last, out) {
                rendered.stderr.push_str("no changes\n");
            }
        }
        // @sace-calls render_preview
        "preview" => {
            rendered.ok = render_preview(&steps, last, out, &mut rendered.stderr);
        }
        // @sace-calls render_impacted
        "test"
            if last.get("tests").is_some()
                && last.get("passed").is_none()
                && last.get("status").is_none() =>
        {
            render_impacted(last, out);
        }
        "test" => rendered.ok = render_test(last, out),
        // @sace-calls render_impacted
        "impacted" => render_impacted(last, out),
        "commit" => {
            let _ = writeln!(out, "{}", commit_id(last).unwrap_or("committed"));
        }
        "edit" | "write-file" | "delete-file" | "move" | "tx" => {
            if command == "move" {
                // The move plan (new paths, rewritten callers, advisory warnings) is the review.
                let plan = serde_json::to_string_pretty(last).unwrap_or_default();
                let _ = writeln!(out, "{plan}");
            }
            render_diagnostics(last, &mut rendered.stderr);
            if let Some(handle) = last["handle"].as_str() {
                let _ = writeln!(out, "{handle}");
            }
            match result["tx_id"].as_u64() {
                Some(id) if result["tx_alive"] == true => {
                    let _ = writeln!(out, "tx {id} open");
                }
                _ => {
                    let _ = writeln!(out, "ok");
                }
            }
        }
        _ => {
            let _ = writeln!(
                out,
                "{}",
                serde_json::to_string_pretty(last).unwrap_or_default()
            );
        }
    }
    if matches!(command, "list" | "search" | "grep")
        && last["truncated"] == true
        && let Some(total) = last["total"].as_u64()
    {
        let returned = last["returned"].as_u64().or_else(|| {
            let key = match command {
                "list" => "containers",
                "search" => "matches",
                _ => "hits",
            };
            last[key]
                .as_array()
                .and_then(|items| u64::try_from(items.len()).ok())
        });
        if let Some(returned) = returned {
            let capped = last["total_capped"] == true;
            let plus = if capped { "+" } else { "" };
            let notice = if last.get("continuation_hint").is_some() {
                format!(
                    "... showing {returned} of {total}{plus} total (response budget; narrow with --prefix <dir>)
"
                )
            } else if capped {
                format!(
                    "... showing {returned} of {total}{plus} total (narrow with --prefix <dir>)
"
                )
            } else {
                format!(
                    "... showing {returned} of {total}{plus} total (pass --limit {total} or narrow with --prefix <dir>)
"
                )
            };
            out.push_str(&notice);
            if command == "list" {
                rendered.stderr.push_str(&notice);
            }
        }
    }
    rendered
}

/// `sgp: <op> failed (<code>): <reason>` + hint; a failed test also shows its output tail.
fn render_error(command: &str, result: &Value, rendered: &mut Rendered) {
    let error = &result["error"];
    let err = &mut rendered.stderr;
    if command == "test" && error["code"] == "test_failed" {
        let mut out = String::new();
        render_test(&error["detail"], &mut out);
        err.push_str(&out);
    }
    let _ = writeln!(
        err,
        "sgp: {} failed ({}): {}",
        error["op"].as_str().unwrap_or(command),
        error["code"].as_str().unwrap_or("error"),
        error["reason"].as_str().unwrap_or("the pipeline failed")
    );
    if let Some(retry_ms) = error["retry_after_ms"].as_u64() {
        let _ = writeln!(
            err,
            "retryable: wait {retry_ms}ms and retry (retry_after_ms={retry_ms})"
        );
    }
    if let Some(hint) = error["fix_hint"].as_str() {
        let _ = writeln!(err, "hint: {hint}");
    }
    // @sace-calls render_problems
    render_problems(&error["detail"], err);
    if error["code"] == "conflict" {
        let detail = error["detail"].to_string();
        let shown: String = detail.chars().take(2000).collect();
        let _ = writeln!(err, "detail: {shown}");
    }
    if let Some(id) = result["tx_id"]
        .as_u64()
        .filter(|_| result["tx_alive"] == true)
    {
        let _ = writeln!(err, "tx {id} is still open (sgp tx abort discards it)");
    }
}

pub(super) fn render_tx_status(state: Option<&SessionState>, key: &str) -> String {
    let Some(state) = state else {
        return format!("session {key}: not started\nno open transaction\n");
    };
    let mut out = format!(
        "session {key}: {} on {} ({})\n",
        state.session_id.as_deref().unwrap_or("-"),
        state.repo_id,
        state.origin
    );
    match state.tx_id {
        Some(id) => {
            let _ = writeln!(out, "tx {id} open");
        }
        None => out.push_str("no open transaction\n"),
    }
    if let Some(ref_name) = &state.ref_name {
        let _ = writeln!(out, "ref {ref_name}");
    }
    if let Some(lost) = &state.lost_ref {
        let _ = writeln!(
            out,
            "branch {lost} was deleted: name a branch with --ref before writing"
        );
    }
    out
}

fn render_preview(steps: &[&Value], last: &Value, out: &mut String, err: &mut String) -> bool {
    // @sace-calls render_preview
    if let Some(diff) = steps.first().filter(|_| steps.len() > 1) {
        // @sace-calls render_diff
        render_diff(diff, out);
    }
    // @sace-calls render_problems
    render_problems(last, err);
    let would_commit = last["would_commit"] == true;
    let _ = writeln!(out, "would_commit: {would_commit}");
    if last["base_stale"] == true {
        let _ = writeln!(out, "base_stale: true (sgp tx rebase)");
    }
    would_commit
}

fn render_impacted(result: &Value, out: &mut String) {
    // @sace-calls render_impacted
    let tests: Vec<&Value> = result["tests"].as_array().into_iter().flatten().collect();
    if result["fallback_to_full"] == true {
        let _ = writeln!(out, "fallback_to_full: true");
    }
    if tests.is_empty() {
        if result["fallback_to_full"] != true {
            out.push_str("no impacted tests\n");
        }
        return;
    }
    for item in tests {
        let filters: Vec<&str> = item["filters"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        // @sace-calls row
        row(out, item, None, &filters.join(", "));
    }
}

/// Everything a refused commit has to fix: the `problems` list, else the diagnostics (servers
/// without that list, and refusals of other steps).
fn render_problems(detail: &Value, err: &mut String) {
    let problems = detail["problems"].as_array().map_or(&[][..], Vec::as_slice);
    for problem in problems.iter().filter_map(Value::as_str) {
        let _ = writeln!(err, "problem: {problem}");
    }
    if problems.is_empty() {
        // @sace-calls render_diagnostics
        render_diagnostics(detail, err);
    }
}

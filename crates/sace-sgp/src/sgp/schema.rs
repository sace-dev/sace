//! Schema validation, argument normalization, backpressure classification, and lookup helpers.

use super::pipeline::valid_id;
use super::{Failure, Op, is_deferred_stage_tool};
use sace_engine::{LanguageAdapter, ObjectStore};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

pub(super) fn canonical_schema<'a>(schemas: &'a Value, tool: &str) -> Result<&'a Value, Failure> {
    schemas
        .as_array()
        .into_iter()
        .flatten()
        .find(|schema| schema["name"] == tool)
        .and_then(|tool| tool.get("inputSchema"))
        .ok_or_else(|| Failure::input(format!("tool schema unavailable: {tool}")))
}

pub(super) fn value_matches(value: &Value, schema: &Value) -> bool {
    let typed = match schema["type"].as_str() {
        Some("boolean") => value.is_boolean(),
        Some("string") => value.is_string(),
        Some("integer") => value.as_u64().is_some(),
        Some("array") => value.as_array().is_some_and(|items| {
            items.len()
                >= schema["minItems"]
                    .as_u64()
                    .map_or(0, |n| usize::try_from(n).unwrap_or(usize::MAX))
                && items
                    .iter()
                    .all(|item| value_matches(item, &schema["items"]))
        }),
        Some("object") => value.as_object().is_some_and(|fields| {
            let properties = schema["properties"].as_object();
            schema["required"]
                .as_array()
                .into_iter()
                .flatten()
                .all(|key| key.as_str().is_some_and(|key| fields.contains_key(key)))
                && fields.iter().all(|(key, item)| {
                    match properties.and_then(|properties| properties.get(key)) {
                        Some(rule) => value_matches(item, rule),
                        None => extra_property_matches(item, &schema["additionalProperties"]),
                    }
                })
        }),
        _ => true,
    };
    typed
        && schema["enum"]
            .as_array()
            .is_none_or(|choices| choices.contains(value))
}

/// Whether `item`, a field its object schema does not declare in `properties`, is allowed by
/// that schema's `additionalProperties`: `false` refuses it (a typoed optional key inside a
/// nested object fails validation instead of vanishing silently), a schema object must match,
/// and an absent (or `true`) rule keeps any shape (free-form maps, e.g. merge resolutions).
fn extra_property_matches(item: &Value, additional: &Value) -> bool {
    match additional {
        Value::Bool(allowed) => *allowed,
        Value::Object(_) => value_matches(item, additional),
        _ => true,
    }
}

pub(super) fn validate_args(
    tool: &str,
    schema: &Value,
    args: &Map<String, Value>,
) -> Result<(), Failure> {
    for (key, value) in args {
        if let Some(max) = schema["properties"][key]["maxItems"].as_u64()
            && value
                .as_array()
                .is_some_and(|items| items.len() as u64 > max)
        {
            return Err(Failure::input(format!(
                "{tool}: {key} accepts at most {max} items"
            )));
        }
        if tool == "read_symbols" && key == "bodies" {
            if !value.is_boolean() {
                return Err(Failure::input("bodies must be boolean"));
            }
        } else if is_deferred_stage_tool(tool) && key == "validate" {
            if !value.is_boolean() {
                return Err(Failure::input("validate must be boolean"));
            }
        } else if !schema["properties"]
            .get(key)
            .is_some_and(|rule| value_matches(value, rule))
        {
            return Err(Failure::input(format!(
                "{tool}: unknown or incorrectly typed field {key}"
            )));
        }
    }
    let required = |rule: &Value| {
        rule["required"]
            .as_array()
            .into_iter()
            .flatten()
            .all(|key| key.as_str().is_some_and(|key| args.contains_key(key)))
    };
    if !required(schema)
        || schema["oneOf"]
            .as_array()
            .is_some_and(|choices| choices.iter().filter(|choice| required(choice)).count() != 1)
    {
        return Err(Failure::input(format!(
            "{tool}: missing or mutually exclusive required fields"
        )));
    }
    if tool == "find_impacted_tests"
        && !args.contains_key("tx_id")
        && args
            .get("symbol_ids")
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
    {
        return Err(Failure::input(
            "impacted needs an open transaction or a non-empty target / targets",
        ));
    }
    Ok(())
}

pub(super) fn normalize_test_cmd(args: &mut Map<String, Value>) -> Result<(), Failure> {
    let Some(cmd) = args.remove("cmd") else {
        return Ok(());
    };
    let invalid_cmd = |reason| {
        Failure::new(
            "invalid_arguments",
            reason,
            "Use cmd for one executable, or use commands: [[\"program\", \"arg\"], [\"program2\"]].",
        )
    };
    if ["command", "args", "commands", "suite"]
        .iter()
        .any(|field| args.contains_key(*field))
    {
        return Err(invalid_cmd(
            "cmd cannot be combined with command, args, commands or suite",
        ));
    }
    let cmd = cmd
        .as_str()
        .ok_or_else(|| invalid_cmd("cmd must be a string"))?;
    let words = split_test_cmd(cmd).map_err(invalid_cmd)?;
    let Some((command, arguments)) = words.split_first() else {
        return Err(invalid_cmd("cmd must name an executable"));
    };
    if command.is_empty()
        || command.contains('\0')
        || arguments.iter().any(|arg| arg.contains('\0'))
    {
        return Err(invalid_cmd(
            "cmd has an empty executable or a NUL character",
        ));
    }
    args.insert("command".into(), json!(command));
    args.insert("args".into(), json!(arguments));
    Ok(())
}

fn split_test_cmd(cmd: &str) -> Result<Vec<String>, &'static str> {
    let mut input = cmd.chars().peekable();
    let mut argv = Vec::new();
    let mut word = None::<String>;
    let mut quote = None;
    while let Some(character) = input.next() {
        match (quote, character) {
            (Some(open), close) if open == close => quote = None,
            (None, '\'' | '"') => {
                quote = Some(character);
                word.get_or_insert_with(String::new);
            }
            (None | Some('"'), '\\') => {
                let escaped = input.next().ok_or("cmd ends with an unpaired backslash")?;
                if escaped != '\n' {
                    let word = word.get_or_insert_with(String::new);
                    if quote == Some('"') && !matches!(escaped, '$' | '"' | '\\' | '`') {
                        word.push('\\');
                    }
                    word.push(escaped);
                }
            }
            (None, '\n' | '\r' | '|' | ';' | '&' | '>' | '<' | '`') => {
                return Err("cmd contains an unquoted shell operator");
            }
            (None, '$') if input.peek() == Some(&'(') => {
                return Err("cmd contains an unquoted command substitution");
            }
            (None, ' ' | '\t') => {
                if let Some(word) = word.take() {
                    argv.push(word);
                }
            }
            _ => word.get_or_insert_with(String::new).push(character),
        }
    }
    if quote.is_some() {
        return Err("cmd contains an unterminated quote");
    }
    argv.extend(word);
    Ok(argv)
}

/// Convert the command shorthands accepted by SGP into the canonical argv forms.
pub(super) fn normalize_test_args(args: &mut Map<String, Value>) -> Result<(), Failure> {
    if let Some(Value::Array(words)) = args.get("command") {
        if args.contains_key("args") {
            return Err(Failure::input("use command argv or command plus args"));
        }
        let Some((program, operands)) = words.split_first() else {
            return Err(Failure::input("command argv must contain a program"));
        };
        if program.as_str().is_none_or(str::is_empty) || operands.iter().any(|arg| !arg.is_string())
        {
            return Err(Failure::input("command argv must contain strings"));
        }
        let operands = json!(operands);
        let program = program.clone();
        args.insert("command".into(), program);
        args.insert("args".into(), operands);
    } else if !args.contains_key("args")
        && let Some(command) = args.get("command").and_then(Value::as_str)
        && command.split_ascii_whitespace().next() == Some("cargo")
        && command.split_ascii_whitespace().count() > 1
    {
        // Preserve explicitly named executables, including paths containing spaces. Only
        // recognize an accidental Cargo command line when there is no explicit args field.
        let words = split_test_argv(command)?;
        let params = json!(words[1..]);
        args.insert("command".into(), json!("cargo"));
        args.insert("args".into(), params);
    }
    if let Some(Value::Array(commands)) = args.get_mut("commands") {
        for command in commands {
            if let Some(line) = command.as_str() {
                *command = json!(split_test_argv(line)?);
            }
        }
    }
    Ok(())
}

/// Split simple argv text. Quoted arguments and shell syntax require explicit argv arrays.
fn split_test_argv(line: &str) -> Result<Vec<&str>, Failure> {
    const SHELL_SYNTAX: &[u8] = b"|&;<>()$\x60\\\"'{}*?[]~#\n\r\0";
    let words: Vec<_> = line.split_ascii_whitespace().collect();
    if words.is_empty() || line.bytes().any(|b| SHELL_SYNTAX.contains(&b)) {
        return Err(Failure::new(
            "invalid_arguments",
            "test command must be an argv array when it contains quoting or shell syntax",
            "Use commands: [[\"cargo\", \"test\"]] or pass command and args separately. SGP does not invoke a shell.",
        ));
    }
    Ok(words)
}

/// SGP list supports a result limit even on hosts whose canonical list cannot take one.
pub(super) fn take_list_limit(
    op: Op,
    args: &mut Map<String, Value>,
) -> Result<Option<usize>, Failure> {
    if op != Op::List {
        return Ok(None);
    }
    args.remove("limit")
        .map(|limit| {
            limit
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| *n != 0)
                .ok_or_else(|| Failure::input("list limit must be a positive integer"))
        })
        .transpose()
}

pub(super) fn limit_list_reply(result: &mut Value, limit: Option<usize>) {
    let Some(containers) = result["containers"].as_array_mut() else {
        return;
    };
    let before_limit = containers.len();
    if let Some(limit) = limit {
        containers.truncate(limit);
    }
    let returned = containers.len();
    let total = result["total"]
        .as_u64()
        .or_else(|| {
            result["omitted_items"]
                .as_u64()
                .map(|omitted| before_limit as u64 + omitted)
        })
        .unwrap_or(before_limit as u64);
    if (returned as u64) < total || result.get("total").is_some() {
        result["returned"] = json!(returned);
        result["total"] = json!(total);
        result["truncated"] = json!((returned as u64) < total || result["truncated"] == true);
    }
}

/// Validate the static structure before opening a transaction or dispatching any step.
pub(super) fn preflight_step_layout(steps: &[Value]) -> Result<(), (usize, &str, Failure)> {
    let mut ids = BTreeSet::new();
    for (index, step) in steps.iter().enumerate() {
        let op = step["op"].as_str().unwrap_or("");
        let parsed = serde_json::from_value::<Op>(step["op"].clone()).map_err(|_| {
            (
                index,
                op,
                Failure::new(
                    "invalid_op",
                    format!("unknown SGP operation: {op:?}"),
                    "Choose an op from valid_ops.",
                ),
            )
        })?;
        if matches!(parsed, Op::Commit | Op::Abort) && index + 1 != steps.len() {
            return Err((
                index,
                op,
                Failure::input("commit and abort must be the last step"),
            ));
        }
        if let Some(id) = step.get(parsed.binding_key()).filter(|id| !id.is_null())
            && !id.as_str().is_some_and(|id| valid_id(id) && ids.insert(id))
        {
            return Err((
                index,
                op,
                Failure::input(
                    "step IDs must be unique and contain only letters, digits, underscores or hyphens",
                ),
            ));
        }
    }
    Ok(())
}

/// Interpret a missing SGP suite name as an obvious shell-free Cargo test command: the
/// `cargo test ...` argv it stands for (`None` unless it is one).
pub fn cargo_suite_fallback(name: &str) -> Option<Vec<&str>> {
    let argv = split_test_argv(name).ok()?;
    matches!(argv.as_slice(), ["cargo", "test", ..]).then_some(argv)
}

pub(super) fn test_status_params(args: Map<String, Value>) -> Result<Value, Failure> {
    if args
        .keys()
        .any(|key| !matches!(key.as_str(), "job_id" | "wait_ms"))
    {
        return Err(Failure::input("test_status takes only job_id and wait_ms"));
    }
    if args
        .get("job_id")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(Failure::input("test_status requires a non-empty job_id"));
    }
    if args.get("wait_ms").is_some_and(|wait| !wait.is_u64()) {
        return Err(Failure::input(
            "test_status wait_ms must be an unsigned integer",
        ));
    }
    Ok(Value::Object(args))
}

pub(super) fn extract_retry_after_ms(detail: &Value) -> Option<u64> {
    for ptr in [
        "/retry_after_ms",
        "/data/retry_after_ms",
        "/error/retry_after_ms",
        "/error/data/retry_after_ms",
    ] {
        if let Some(ms) = detail.pointer(ptr).and_then(Value::as_u64) {
            return Some(ms);
        }
    }
    for ptr in [
        "/retry_after_secs",
        "/data/retry_after_secs",
        "/error/retry_after_secs",
        "/error/data/retry_after_secs",
    ] {
        if let Some(secs) = detail.pointer(ptr).and_then(Value::as_u64) {
            return Some(secs.saturating_mul(1_000));
        }
    }
    None
}

pub(super) fn classify_transient_backpressure(
    detail: &Value,
    reason: &str,
) -> Option<(&'static str, u64)> {
    const DEFAULT_MS: u64 = 1_000;
    const PRESSURE_RED_MS: u64 = 5_000;
    let match_tag = |value: &str| -> Option<&'static str> {
        if value.eq_ignore_ascii_case("budget_full")
            || value.eq_ignore_ascii_case("no_free_compile_slot")
            || value.eq_ignore_ascii_case("test_shed_under_pressure")
        {
            Some("budget_full")
        } else if value.eq_ignore_ascii_case("pressure_red") {
            Some("pressure_red")
        } else if value.eq_ignore_ascii_case("sqlite_busy")
            || value.eq_ignore_ascii_case("sqlite_locked")
        {
            Some("sqlite_busy")
        } else if value.eq_ignore_ascii_case("overloaded")
            || value.eq_ignore_ascii_case("rate_limited")
            || value.eq_ignore_ascii_case("unavailable")
            || value.eq_ignore_ascii_case("service_unavailable")
            || value.eq_ignore_ascii_case("too_many_requests")
            || value.eq_ignore_ascii_case("transient_backpressure")
        {
            Some("transient_backpressure")
        } else {
            None
        }
    };
    let explicit_retry_ms = extract_retry_after_ms(detail);
    let structured_tag = [
        "/code",
        "/reason",
        "/data/reason",
        "/error/code",
        "/error/data/reason",
    ]
    .into_iter()
    .find_map(|ptr| {
        detail
            .pointer(ptr)
            .and_then(Value::as_str)
            .and_then(match_tag)
    });
    let reason_tag = || {
        let lower = reason.to_ascii_lowercase();
        if lower.contains("sqlite_busy")
            || lower.contains("sqlite_locked")
            || lower.contains("database is locked")
            || lower.contains("database table is locked")
            || lower.contains("database is busy")
        {
            Some("sqlite_busy")
        } else if lower.contains("pressure_red") {
            Some("pressure_red")
        } else if lower.contains("budget_full")
            || lower.contains("no_free_compile_slot")
            || lower.contains("test_shed_under_pressure")
        {
            Some("budget_full")
        } else if lower.contains("http 429")
            || lower.contains("status 429")
            || lower.contains("429 too many requests")
            || lower.contains("too many requests")
            || lower.contains("http 503")
            || lower.contains("status 503")
            || lower.contains("503 service unavailable")
            || lower.contains("service unavailable")
            || lower.contains("compiler pool overloaded")
        {
            Some("transient_backpressure")
        } else {
            None
        }
    };
    let http_transient = [
        "/http_status",
        "/status",
        "/data/http_status",
        "/error/http_status",
        "/error/data/http_status",
    ]
    .into_iter()
    .filter_map(|ptr| detail.pointer(ptr).and_then(Value::as_u64))
    .any(|status| matches!(status, 429 | 503));
    // JSON-RPC -32004 is SACE's canonical `rpc_code::OVERLOADED` admission rejection.
    let rpc_overloaded = detail.pointer("/error/code").and_then(Value::as_i64) == Some(-32004);
    // Real compiler/adapter validation errors carry `diagnostics` and may quote source code
    // mentioning backpressure tokens like `budget_full`; never match substrings on those.
    let has_diagnostics = detail.get("diagnostics").is_some_and(|v| !v.is_null());
    let tag = structured_tag.or_else(|| (!has_diagnostics).then(reason_tag).flatten());
    if tag.is_none() && !http_transient && !rpc_overloaded && explicit_retry_ms.is_none() {
        return None;
    }
    let code = tag.unwrap_or("transient_backpressure");
    let default_ms = if code == "pressure_red" {
        PRESSURE_RED_MS
    } else {
        DEFAULT_MS
    };
    Some((code, explicit_retry_ms.unwrap_or(default_ms)))
}

pub(super) fn keeps_tx_alive(code: &str, retry_after_ms: Option<u64>) -> bool {
    retry_after_ms.is_some()
        || matches!(
            code,
            "test_pending"
                | "test_gate_failed"
                | "test_stale"
                | "test_queue_full"
                | "budget_full"
                | "pressure_red"
                | "sqlite_busy"
                | "transient_backpressure"
        )
}

fn is_synthetic_entry(kind: &str) -> bool {
    matches!(kind, "import" | "reexport" | "trivia")
}

pub(crate) fn add_inventory_stats(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    snapshot: &str,
    container: &sace_model::Container,
    item: &mut Value,
) -> Result<(), String> {
    let members = store
        .container_members_in_snapshot(snapshot, &container.container_id)
        .map_err(|error| error.to_string())?;
    let entries = members.len();
    let synthetic = members
        .iter()
        .filter(|member| is_synthetic_entry(&member.kind))
        .count();
    item["entries"] = json!(entries);
    item["declarations"] = json!(entries - synthetic);
    item["synthetic"] = json!(synthetic);
    if let Ok(projected) =
        crate::tx_reads::project_members(store, adapter, snapshot, None, container, &members)
        && let Some(source) = projected.files.get(&container.path_meta)
    {
        item["physical_lines"] = json!(source.lines().count());
    }
    Ok(())
}

/// Hard ceiling on candidate symbols decoded while resolving a bare `callers` display name.
const MAX_CALLER_NAME_SCAN: usize = 256;

pub(crate) fn resolve_caller_name(
    store: &dyn ObjectStore,
    snapshot: &str,
    tx: Option<&sace_engine::TxHandle>,
    params: &Value,
) -> Result<String, String> {
    let name = params["symbol_id"].as_str().unwrap_or_default();
    if params["resolve_name"] != true {
        return Ok(name.to_owned());
    }
    let staged = tx.and_then(|tx| tx.writes.get(name));
    if staged.is_some()
        || store
            .get_symbol_in_snapshot(snapshot, name)
            .map_err(|error| error.to_string())?
            .is_some()
    {
        return Ok(name.to_owned());
    }
    let base = store
        .search_symbols_filtered_in_snapshot(
            snapshot,
            name,
            &sace_engine::search::SearchFilter {
                path_prefix: None,
                kind: None,
                limit: MAX_CALLER_NAME_SCAN,
            },
        )
        .map_err(|error| error.to_string())?;
    let scan_capped = base.len() >= MAX_CALLER_NAME_SCAN;
    let mut matches: Vec<_> = base
        .iter()
        .filter(|symbol| tx.is_none_or(|tx| !tx.writes.contains_key(&symbol.symbol_id)))
        .chain(tx.into_iter().flat_map(|tx| tx.writes.values()))
        .filter(|symbol| {
            symbol.alive
                && symbol.display_name == name
                && !is_synthetic_entry(&symbol.kind)
                && tx.is_none_or(|tx| !tx.deleted_containers.contains(&symbol.container_id))
        })
        .collect();
    match matches.as_slice() {
        [] | [_] if scan_capped => {
            return Err(format!(
                "too many symbols matching `{name}` to resolve uniquely; retry with path::{name} or a symbol ID"
            ));
        }
        [] => return Err(format!("no live declaration named `{name}`")),
        [symbol] => return Ok(symbol.symbol_id.clone()),
        _ => {}
    }
    matches.sort_unstable_by(|a, b| a.symbol_id.cmp(&b.symbol_id));
    let container_ids = matches
        .iter()
        .map(|symbol| symbol.container_id.clone())
        .collect();
    let containers = store
        .get_containers_in_snapshot(snapshot, &container_ids)
        .map_err(|error| error.to_string())?;
    let mut selectors = BTreeSet::new();
    for symbol in &matches {
        let path = tx
            .and_then(|tx| tx.container_writes.get(&symbol.container_id))
            .or_else(|| containers.get(&symbol.container_id))
            .map(|container| container.path_meta.as_str());
        let duplicates = matches
            .iter()
            .filter(|other| other.container_id == symbol.container_id);
        let selector = match path {
            Some(path) if duplicates.clone().count() == 1 => format!("{path}::{name}"),
            Some(path)
                if duplicates
                    .filter(|other| other.namespace == symbol.namespace)
                    .count()
                    == 1 =>
            {
                format!("{path}::{}::{name}", symbol.namespace)
            }
            _ => symbol.symbol_id.clone(),
        };
        selectors.insert(selector);
    }
    Err(format!(
        "multiple live declarations named `{name}`; retry with one of: {}",
        selectors.into_iter().collect::<Vec<_>>().join(", ")
    ))
}

pub(super) fn update_returned_count(result: &mut Value, field: &str) {
    if let Some(total) = result["total"].as_u64() {
        let returned = result[field].as_array().map_or(0, Vec::len);
        result["returned"] = json!(returned);
        if (returned as u64) < total || result["total_capped"] == true {
            result["truncated"] = json!(true);
        }
    }
}

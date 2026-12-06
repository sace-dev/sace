//! Harness-agnostic hook payload classification and path/cwd extraction for `sgp hook-guard`.

use super::{GuardEnv, canonical_best_effort, input_str, lexical, resolve};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Input object keys that carry a shell command string across agent harnesses.
pub(super) const COMMAND_KEYS: &[&str] =
    &["command", "CommandLine", "cmd", "shell_command", "script"];

/// Input object keys that carry a file or directory target path across agent harnesses.
pub(super) const PATH_KEYS: &[&str] = &[
    "file_path",
    "notebook_path",
    "path",
    "Path",
    "AbsolutePath",
    "target_file",
    "TargetFile",
    "file",
    "filename",
    "directory",
    "Directory",
    "SearchPath",
    "search_path",
    "SearchDirectory",
    "search_directory",
    "dir",
];

/// Input object keys whose presence signals a file write or edit payload shape.
const MUTATION_KEYS: &[&str] = &[
    "content",
    "Content",
    "contents",
    "new_string",
    "old_string",
    "Target",
    "Replacement",
    "ReplacementContent",
    "TargetContent",
    "edits",
    "patch",
    "diff",
    "new_source",
    "CodeContent",
    "ReplacementChunks",
    "Overwrite",
    "Append",
    "code_edit",
];

/// Input object keys whose presence signals a tree search or glob payload shape.
const SEARCH_KEYS: &[&str] = &[
    "pattern",
    "Pattern",
    "query",
    "Query",
    "glob",
    "Glob",
    "regex",
    "SearchPath",
    "search_path",
    "SearchDirectory",
    "search_directory",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActionKind {
    Mutation,
    Search,
    Read,
}

pub(super) fn extract_tool_name(payload: &Value) -> Result<Option<&str>, ()> {
    if let Some(call) = payload.get("toolCall") {
        return call.get("name").and_then(Value::as_str).map(Some).ok_or(());
    }
    if let Some(raw) = payload.get("tool_name") {
        return raw.as_str().map(Some).ok_or(());
    }
    Ok(input_str(payload, &["tool", "name", "hook_event_name"]))
}

pub(super) fn is_sace_tool(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower == "sgp" || lower == "sace" || lower.starts_with("sace_") || lower.starts_with("sace.")
}

pub(super) fn extract_input(payload: &Value) -> Option<&Value> {
    if let Some(call) = payload.get("toolCall") {
        return call.get("args").filter(|args| args.is_object());
    }
    for key in ["tool_input", "input", "arguments", "params"] {
        if let Some(value) = payload.get(key) {
            return value.is_object().then_some(value);
        }
    }
    payload.is_object().then_some(payload)
}

pub(super) fn extract_cwd(
    payload: &Value,
    input: &Value,
    env: &GuardEnv,
) -> Result<Option<PathBuf>, ()> {
    let explicit_empty_cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .is_some_and(str::is_empty);
    let payload_cwd = input_str(payload, &["cwd", "workspace_root"])
        .or_else(|| {
            payload
                .get("workspacePaths")
                .and_then(Value::as_array)
                .and_then(|paths| paths.first())
                .and_then(Value::as_str)
                .filter(|path| !path.is_empty())
        })
        .or_else(|| {
            payload
                .get("workspace_roots")
                .and_then(Value::as_array)
                .and_then(|roots| roots.iter().find_map(Value::as_str))
                .filter(|value| !value.is_empty())
        })
        .or_else(|| input_str(input, &["cwd", "Cwd", "working_directory", "workdir"]));
    if explicit_empty_cwd && payload_cwd.is_none() && env.cwd.is_none() {
        return Err(());
    }
    let resolved = match (payload_cwd, env.cwd.as_deref()) {
        (Some(cwd), base) => Some(resolve(base.unwrap_or(Path::new("")), cwd)),
        (None, Some(base)) => Some(canonical_best_effort(&lexical(base))),
        (None, None) => None,
    };
    Ok(resolved)
}

pub(super) fn input_paths(input: &Value) -> Vec<&str> {
    PATH_KEYS
        .iter()
        .filter_map(|key| input.get(key).and_then(Value::as_str))
        .filter(|value| !value.is_empty())
        .collect()
}

pub(super) fn classify_action(tool_name: Option<&str>, input: &Value) -> Option<ActionKind> {
    let has_any_key = |keys: &[&str]| {
        input
            .as_object()
            .is_some_and(|map| keys.iter().any(|key| map.contains_key(*key)))
    };
    if has_any_key(MUTATION_KEYS) {
        return Some(ActionKind::Mutation);
    }
    if let Some(name) = tool_name {
        let lower = name.to_ascii_lowercase();
        let is_read_prefix = lower.starts_with("read")
            || lower.starts_with("view")
            || lower.starts_with("get")
            || lower.starts_with("list")
            || lower.starts_with("search")
            || lower.starts_with("grep")
            || lower.starts_with("find")
            || lower.starts_with("glob");
        if !is_read_prefix
            && (matches!(
                lower.as_str(),
                "edit" | "write" | "multiedit" | "notebookedit" | "apply_patch"
            ) || lower.contains("write_file")
                || lower.contains("write_to_file")
                || lower.contains("edit_file")
                || lower.contains("replace_file")
                || lower.contains("multi_replace")
                || lower.contains("create_file")
                || lower.contains("delete_file")
                || lower.contains("remove_file")
                || lower.contains("rename_file")
                || lower.contains("patch_file"))
        {
            return Some(ActionKind::Mutation);
        }
        if matches!(
            lower.as_str(),
            "grep" | "glob" | "grep_search" | "find_by_name" | "ripgrep" | "file_search"
        ) || lower.contains("grep")
            || lower.contains("glob")
            || lower.contains("find_by_name")
            || lower.contains("find_files")
        {
            return Some(ActionKind::Search);
        }
    }
    if has_any_key(SEARCH_KEYS) {
        return Some(ActionKind::Search);
    }
    if input_str(input, PATH_KEYS).is_some()
        || tool_name.is_some_and(|name| {
            let lower = name.to_ascii_lowercase();
            matches!(
                lower.as_str(),
                "read"
                    | "read_file"
                    | "view_file"
                    | "view_file_outline"
                    | "view_code_item"
                    | "beforereadfile"
                    | "list_dir"
            )
        })
    {
        return Some(ActionKind::Read);
    }
    None
}

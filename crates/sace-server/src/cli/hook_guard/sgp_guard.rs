//! Main-first SACE branch guard (`sgp branch create`, `sgp run --json`, `sgp --ref`) and
//! cross-platform Windows/POSIX path normalization for `sgp hook-guard`.

use super::{Decision, canonical_best_effort, lexical};
use sace_adapter_config::toml;
use serde_json::Value;
use std::path::{Path, PathBuf};

const DEFAULT_ALLOWED_BRANCH_REASONS: &[&str] =
    &["experiment", "breaking_migration", "release", "quarantine"];

pub(super) const BRANCH_CREATE_HINT: &str = "Work directly on SACE `main` and cut PRs with `sgp pr` / `slice_pr` instead of creating routine SACE branches. Only branch for the 4 rare exceptions (`experiment`, `breaking_migration`, `release`, `quarantine`) when `[policy.branches] allow_agent_create = true` in `sace.toml` with `--reason <reason>` (or set SACE_ALLOW_BRANCH=1 / SACE_BYPASS_GUARD=1).";
pub(super) const NON_MAIN_MUTATION_HINT: &str = "Work directly on SACE `main` and cut PRs with `sgp pr` / `slice_pr` instead of mutating a non-`main` ref via `--ref`. To allow non-`main` mutations, enable `[policy.branches] allow_agent_create = true` in `sace.toml` or set SACE_ALLOW_BRANCH=1 (set SACE_BYPASS_GUARD=1 to bypass).";

/// `[policy.branches]` settings parsed from `<repo_root>/sace.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BranchPolicy {
    pub(super) allow_agent_create: bool,
    pub(super) allowed_reasons: Vec<String>,
}

impl Default for BranchPolicy {
    fn default() -> Self {
        Self {
            allow_agent_create: false,
            allowed_reasons: DEFAULT_ALLOWED_BRANCH_REASONS
                .iter()
                .map(|reason| (*reason).to_string())
                .collect(),
        }
    }
}

impl BranchPolicy {
    // @sace-calls parse
    pub(super) fn load(repo_root: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(repo_root.join("sace.toml")) else {
            return Self::default();
        };
        Self::parse(&text)
    }

    pub(super) fn parse(text: &str) -> Self {
        let Ok(table) = toml::parse_table(text) else {
            return Self::default();
        };
        let Some(toml::Value::Table(policy)) = table.get("policy") else {
            return Self::default();
        };
        let Some(toml::Value::Table(branches)) = policy.get("branches") else {
            return Self::default();
        };
        let allow_agent_create = matches!(
            branches.get("allow_agent_create"),
            Some(toml::Value::Bool(true))
        );
        let allowed_reasons = match branches.get("allowed_reasons") {
            Some(toml::Value::Array(items)) => items
                .iter()
                .filter_map(|item| match item {
                    toml::Value::String(s) => {
                        let trimmed = s.trim();
                        (!trimmed.is_empty()).then(|| trimmed.to_string())
                    }
                    _ => None,
                })
                .collect(),
            Some(_) => Vec::new(),
            None => Self::default().allowed_reasons,
        };
        Self {
            allow_agent_create,
            allowed_reasons,
        }
    }

    pub(super) fn allows_create(&self, reason: Option<&str>) -> bool {
        if !self.allow_agent_create {
            return false;
        }
        let Some(reason) = reason.map(str::trim).filter(|r| !r.is_empty()) else {
            return false;
        };
        self.allowed_reasons.iter().any(|allowed| allowed == reason)
    }
}

#[derive(Debug, Default)]
struct ParsedSgp<'a> {
    verb: Option<&'a str>,
    target_ref: Option<&'a str>,
    reason: Option<&'a str>,
    run_json: Option<&'a str>,
    run_file: Option<&'a str>,
    positionals: Vec<&'a str>,
}

/// Evaluates an `sgp` invocation inside a SACE repository against main-first branch policy.
// @sace-calls parse_sgp_args
// @sace-calls check_parsed_sgp
pub(super) fn check_sgp(
    repo_root: &Path,
    cwd: Option<&Path>,
    args: &[String],
    allow_branch: bool,
) -> Decision {
    if allow_branch {
        return Decision::Allow;
    }
    check_parsed_sgp(repo_root, cwd, &parse_sgp_args(args, None))
}

fn parse_sgp_args<'a>(args: &'a [String], initial_verb: Option<&'a str>) -> ParsedSgp<'a> {
    let mut parsed = ParsedSgp {
        verb: initial_verb,
        ..ParsedSgp::default()
    };
    let mut idx = 0;
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "--" {
            if parsed.verb.is_some() {
                parsed
                    .positionals
                    .extend(args[idx + 1..].iter().map(String::as_str));
            }
            break;
        }
        if arg == "--ref" || arg == "-r" {
            if let Some(val) = args.get(idx + 1) {
                parsed.target_ref = Some(val.as_str());
                idx += 2;
                continue;
            }
        } else if let Some(val) = arg.strip_prefix("--ref=") {
            parsed.target_ref = Some(val);
            idx += 1;
            continue;
        } else if let Some(rest) = arg.strip_prefix("-r")
            && !rest.is_empty()
            && !arg.starts_with("--")
        {
            parsed.target_ref = Some(rest.strip_prefix('=').unwrap_or(rest));
            idx += 1;
            continue;
        } else if arg == "--reason" {
            if let Some(val) = args.get(idx + 1) {
                parsed.reason = Some(val.as_str());
                idx += 2;
                continue;
            }
        } else if let Some(val) = arg.strip_prefix("--reason=") {
            parsed.reason = Some(val);
            idx += 1;
            continue;
        } else if let Some(val) = arg.strip_prefix("--json=") {
            parsed.run_json = Some(val);
            idx += 1;
            continue;
        } else if arg == "--json" && parsed.verb == Some("run") {
            if let Some(val) = args.get(idx + 1) {
                parsed.run_json = Some(val.as_str());
                idx += 2;
                continue;
            }
        } else if arg == "--file" || arg == "-f" {
            if let Some(val) = args.get(idx + 1) {
                parsed.run_file = Some(val.as_str());
                idx += 2;
                continue;
            }
        } else if let Some(val) = arg.strip_prefix("--file=") {
            parsed.run_file = Some(val);
            idx += 1;
            continue;
        } else if let Some(rest) = arg.strip_prefix("-f")
            && !rest.is_empty()
            && !arg.starts_with("--")
        {
            parsed.run_file = Some(rest.strip_prefix('=').unwrap_or(rest));
            idx += 1;
            continue;
        } else if sgp_value_flag(arg) {
            idx += 2;
            continue;
        } else if arg.starts_with('-') {
            idx += 1;
            continue;
        } else if parsed.verb.is_none() {
            parsed.verb = Some(arg);
            idx += 1;
            continue;
        } else {
            parsed.positionals.push(arg);
            idx += 1;
            continue;
        }
        idx += 1;
    }
    parsed
}

fn sgp_value_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--repo"
            | "--server"
            | "--token"
            | "--token-file"
            | "--session"
            | "--tx"
            | "-m"
            | "--message"
            | "--old"
            | "--new"
            | "--body"
            | "-f"
            | "--file"
            | "--from"
            | "--from-ref"
            | "--base"
            | "--name"
            | "--prefix"
            | "--exclude"
            | "--limit"
            | "--suite"
            | "--out"
            | "--title"
            | "--id"
            | "-i"
            | "--interval"
            | "--kind"
            | "--scope"
            | "--target"
    )
}

// @sace-calls is_mutating_sgp_step
// @sace-calls is_non_main_ref
// @sace-calls load
// @sace-calls allows_create
fn check_run_payload(payload: &Value, cli_ref: Option<&str>, repo_root: &Path) -> Decision {
    let default_ref = payload
        .pointer("/tx/ref")
        .and_then(Value::as_str)
        .or_else(|| payload.get("ref").and_then(Value::as_str))
        .or(cli_ref);
    let steps: Vec<&Value> = match payload.get("steps").and_then(Value::as_array) {
        Some(items) => items.iter().collect(),
        None if payload.is_object() => vec![payload],
        None => return Decision::Allow,
    };
    let mut policy: Option<BranchPolicy> = None;
    for step in steps {
        let is_branch_create = (step.get("op").and_then(Value::as_str) == Some("branch")
            && step.get("action").and_then(Value::as_str) == Some("create"))
            || step.get("tool").and_then(Value::as_str) == Some("create_branch");
        if is_branch_create {
            let reason = step.get("reason").and_then(Value::as_str).or_else(|| {
                step.get("arguments")
                    .and_then(|args| args.get("reason"))
                    .and_then(Value::as_str)
            });
            let loaded = policy.get_or_insert_with(|| BranchPolicy::load(repo_root));
            if !loaded.allows_create(reason) {
                return Decision::deny(BRANCH_CREATE_HINT);
            }
            continue;
        }
        let op = step
            .get("op")
            .and_then(Value::as_str)
            .or_else(|| step.get("tool").and_then(Value::as_str));
        let step_ref = step
            .get("ref")
            .and_then(Value::as_str)
            .or_else(|| {
                step.get("arguments")
                    .and_then(|args| args.get("ref"))
                    .and_then(Value::as_str)
            })
            .or(default_ref);
        if op.is_some_and(is_mutating_sgp_step) && step_ref.is_some_and(is_non_main_ref) {
            let loaded = policy.get_or_insert_with(|| BranchPolicy::load(repo_root));
            if !loaded.allow_agent_create {
                return Decision::deny(NON_MAIN_MUTATION_HINT);
            }
        }
    }
    Decision::Allow
}

fn is_non_main_ref(target_ref: &str) -> bool {
    let trimmed = target_ref.trim();
    !trimmed.is_empty() && trimmed != "main"
}

fn is_mutating_sgp_verb(verb: &str) -> bool {
    matches!(
        verb,
        "edit"
            | "create"
            | "delete"
            | "delete-file"
            | "write-file"
            | "rename"
            | "move"
            | "replace"
            | "imports"
            | "commit"
            | "preview"
            | "rebase"
    )
}

fn is_mutating_sgp_step(name: &str) -> bool {
    matches!(
        name,
        "edit"
            | "edit_symbol"
            | "create"
            | "create_symbol"
            | "delete"
            | "delete_symbol"
            | "delete_file"
            | "delete_container"
            | "write_file"
            | "write-file"
            | "rename"
            | "rename_symbol"
            | "move"
            | "move_symbol"
            | "replace"
            | "replace_in_repo"
            | "imports"
            | "commit"
            | "commit_tx"
            | "preview"
            | "rebase"
            | "rebase_tx"
            | "stage_batch"
            | "begin_tx"
    )
}

// @sace-calls has_drive_prefix
fn strip_verbatim_drive_any(raw: &str) -> &str {
    if let Some(rest) = sace_host::strip_verbatim_drive(raw) {
        return rest;
    }
    if let Some(rest) = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix("//?/"))
        && has_drive_prefix(rest)
    {
        return rest;
    }
    raw
}

fn has_drive_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

/// Whether `raw` is a Windows absolute drive path (`C:\...`, `c:/...`, `\\?\C:\...`).
// @sace-calls strip_verbatim_drive_any
// @sace-calls has_drive_prefix
pub(super) fn is_windows_drive_path(raw: &str) -> bool {
    has_drive_prefix(strip_verbatim_drive_any(raw))
}

/// Whether `raw` is absolute on the current host or is a Windows drive path.
// @sace-calls is_windows_drive_path
pub(super) fn is_absolute_any_os(raw: &str) -> bool {
    is_windows_drive_path(raw) || Path::new(raw).is_absolute()
}

/// Normalizes a Windows drive path (stripping verbatim prefixes, uppercasing the drive letter,
/// folding `.` / `..`, and using the platform separator) on all host OSes.
// @sace-calls strip_verbatim_drive_any
// @sace-calls has_drive_prefix
pub(super) fn normalize_windows_drive_path(raw: &str) -> Option<PathBuf> {
    let stripped = strip_verbatim_drive_any(raw);
    if !has_drive_prefix(stripped) {
        return None;
    }
    let drive = char::from(stripped.as_bytes()[0].to_ascii_uppercase());
    let tail = &stripped[3..];
    let mut parts: Vec<&str> = Vec::new();
    for segment in tail.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let sep = std::path::MAIN_SEPARATOR;
    let mut out = format!("{drive}:{sep}");
    for (idx, part) in parts.iter().enumerate() {
        if idx > 0 {
            out.push(sep);
        }
        out.push_str(part);
    }
    Some(PathBuf::from(out))
}

/// Normalizes a standalone path string across Windows drive paths and POSIX paths.
// @sace-calls normalize_windows_drive_path
pub(super) fn normalize_path_str(raw: &str) -> PathBuf {
    if let Some(normalized) = normalize_windows_drive_path(raw) {
        return canonical_best_effort(&normalized);
    }
    canonical_best_effort(&lexical(Path::new(raw)))
}

/// Resolves `raw` against an optional `base` across Windows drive/backslash paths and POSIX paths.
// @sace-calls normalize_windows_drive_path
// @sace-calls is_windows_drive_path
pub(super) fn resolve_cross_platform(base: Option<&Path>, raw: &str) -> Option<PathBuf> {
    if let Some(normalized) = normalize_windows_drive_path(raw) {
        return Some(canonical_best_effort(&normalized));
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return Some(canonical_best_effort(&lexical(path)));
    }
    let cwd = base?;
    if let Some(cwd_str) = cwd.to_str()
        && is_windows_drive_path(cwd_str)
    {
        let joined = format!("{cwd_str}/{}", raw.replace('\\', "/"));
        if let Some(normalized) = normalize_windows_drive_path(&joined) {
            return Some(canonical_best_effort(&normalized));
        }
    }
    let joined = if !cfg!(windows) && raw.contains('\\') && !cwd.join(path).exists() {
        cwd.join(raw.replace('\\', "/"))
    } else {
        cwd.join(path)
    };
    Some(canonical_best_effort(&lexical(&joined)))
}

const MAX_RUN_FILE_BYTES: u64 = 1024 * 1024;

/// Evaluates a `sace sgp ...` pipeline wrapper invocation against main-first branch policy.
// @sace-calls parse_sgp_args
// @sace-calls check_parsed_sgp
pub(super) fn check_sace_sgp(
    repo_root: &Path,
    cwd: Option<&Path>,
    args: &[String],
    allow_branch: bool,
) -> Decision {
    if allow_branch {
        return Decision::Allow;
    }
    check_parsed_sgp(repo_root, cwd, &parse_sgp_args(args, Some("run")))
}

// @sace-calls load_run_file_payload
// @sace-calls check_run_payload
// @sace-calls is_non_main_ref
// @sace-calls is_mutating_sgp_command
// @sace-calls load
// @sace-calls allows_create
fn check_parsed_sgp(repo_root: &Path, cwd: Option<&Path>, parsed: &ParsedSgp<'_>) -> Decision {
    match parsed.verb {
        Some("branch") => {
            if parsed.positionals.first().copied() == Some("create") {
                let policy = BranchPolicy::load(repo_root);
                if !policy.allows_create(parsed.reason) {
                    return Decision::deny(BRANCH_CREATE_HINT);
                }
            }
            Decision::Allow
        }
        Some("run") => {
            let payload = parsed
                .run_json
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .or_else(|| {
                    parsed
                        .run_file
                        .and_then(|file| load_run_file_payload(cwd, file))
                });
            if let Some(payload) = payload {
                return check_run_payload(&payload, parsed.target_ref, repo_root);
            }
            if parsed.target_ref.is_some_and(is_non_main_ref) {
                let policy = BranchPolicy::load(repo_root);
                if !policy.allow_agent_create {
                    return Decision::deny(NON_MAIN_MUTATION_HINT);
                }
            }
            Decision::Allow
        }
        Some(verb)
            if parsed.target_ref.is_some_and(is_non_main_ref)
                && is_mutating_sgp_command(verb, &parsed.positionals) =>
        {
            let policy = BranchPolicy::load(repo_root);
            if policy.allow_agent_create {
                Decision::Allow
            } else {
                Decision::deny(NON_MAIN_MUTATION_HINT)
            }
        }
        _ => Decision::Allow,
    }
}

// @sace-calls resolve_cross_platform
fn load_run_file_payload(cwd: Option<&Path>, raw_path: &str) -> Option<Value> {
    let path = resolve_cross_platform(cwd, raw_path)?;
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let file = std::fs::File::open(&path).ok()?;
    let mut limited = std::io::Read::take(file, MAX_RUN_FILE_BYTES);
    let mut text = String::new();
    std::io::Read::read_to_string(&mut limited, &mut text).ok()?;
    serde_json::from_str(&text).ok()
}

// @sace-calls is_mutating_sgp_verb
fn is_mutating_sgp_command(verb: &str, positionals: &[&str]) -> bool {
    is_mutating_sgp_verb(verb)
        || (verb == "tx" && matches!(positionals.first().copied(), Some("rebase" | "abort")))
}

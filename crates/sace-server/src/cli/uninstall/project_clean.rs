//! Repo-scoped SACE cleanup for `sace uninstall` (explicit `--project` and auto-discovered repos).
//!
//! Strips ONLY SACE-managed hooks, managed `<!-- sace:begin -->` .. `<!-- sace:end -->` rule
//! blocks, bundled `/sace-init` + `/sace-workflow` + `/sace-red-team` skill files, and `.sace/` project metadata,
//! preserving all user-authored hooks and non-SACE markdown content.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::super::{Result, project, write_private};
use super::{ActionItem, ProjectCleanupReport};

const BEGIN: &str = "<!-- sace:begin -->";
const END: &str = "<!-- sace:end -->";
const CURSOR_RULE: &str = ".cursor/rules/sace.mdc";
const CURSOR_RULE_HEADER: &str = "---\nalwaysApply: true\n---";

const HOOK_FILES: &[(&str, bool)] = &[
    (".agents/hooks.json", true),
    (".agents/hooks.local.json", true),
    (".agents/hooks/sace-guard.json", true),
    (".claude/settings.json", false),
    (".claude/settings.local.json", false),
    (".claude/hooks/sace-guard.json", true),
    (".claude/sace-guard.json", true),
    (".gemini/settings.json", false),
    (".gemini/settings.local.json", false),
    (".gemini/hooks/sace-guard.json", true),
    (".gemini/sace-guard.json", true),
    (".codex/hooks.json", true),
    (".codex/hooks/sace-guard.json", true),
    (".codex/sace-guard.json", true),
    (".cursor/hooks.json", true),
    (".cursor/hooks/sace-guard.json", true),
    (".cursor/sace-guard.json", true),
];

const AGENT_RULE_FILES: &[&str] = &[
    "AGENTS.md",
    "CLAUDE.md",
    "GEMINI.md",
    ".github/copilot-instructions.md",
    CURSOR_RULE,
];

const BUNDLED_SKILLS: &[&str] = &[
    ".agents/skills/sace-init/SKILL.md",
    ".agents/skills/sace-workflow/SKILL.md",
    ".agents/skills/sace-red-team/SKILL.md",
    ".claude/skills/sace-init/SKILL.md",
    ".claude/skills/sace-workflow/SKILL.md",
    ".claude/skills/sace-red-team/SKILL.md",
];

const PRUNE_DIRS: &[&str] = &[
    ".agents/hooks",
    ".agents/skills/sace-init",
    ".agents/skills/sace-workflow",
    ".agents/skills/sace-red-team",
    ".agents/skills",
    ".agents",
    ".claude/hooks",
    ".claude/skills/sace-init",
    ".claude/skills/sace-workflow",
    ".claude/skills/sace-red-team",
    ".claude/skills",
    ".claude",
    ".gemini/hooks",
    ".gemini",
    ".codex/hooks",
    ".codex",
    ".cursor/hooks",
    ".cursor/rules",
    ".cursor",
];

enum RuleUpdate {
    Rewrite(String),
    Delete,
}

fn shell_tokens(command: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            c if c.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            ';' => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
                tokens.push(";".to_owned());
            }
            '&' | '|' => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
                if chars.peek() == Some(&ch) {
                    chars.next();
                    tokens.push(format!("{ch}{ch}"));
                } else {
                    tokens.push(ch.to_string());
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

fn command_basename(token: &str) -> &str {
    token.rsplit(['/', '\\']).next().unwrap_or(token)
}

// @sace-calls command_basename
fn is_sgp_exe_token(token: &str) -> bool {
    let base = command_basename(token);
    base == "sgp" || base.eq_ignore_ascii_case("sgp.exe")
}

// @sace-calls command_basename
fn is_sace_exe_token(token: &str) -> bool {
    let base = command_basename(token);
    base == "sace" || base.eq_ignore_ascii_case("sace.exe")
}

// @sace-calls shell_tokens
// @sace-calls is_sgp_exe_token
// @sace-calls is_sace_exe_token
fn is_sace_hook_command(command: &str) -> bool {
    let tokens = shell_tokens(command);
    let mut at_cmd = true;
    for (idx, tok) in tokens.iter().enumerate() {
        if matches!(
            tok.as_str(),
            "&&" | "||" | ";" | "|" | "&" | "then" | "else" | "do"
        ) {
            at_cmd = true;
            continue;
        }
        if !at_cmd {
            continue;
        }
        if matches!(tok.as_str(), "env" | "exec") || (!tok.starts_with('-') && tok.contains('=')) {
            continue;
        }
        if is_sgp_exe_token(tok) && tokens.get(idx + 1).is_some_and(|next| next == "hook-guard") {
            return true;
        }
        if is_sace_exe_token(tok)
            && tokens.get(idx + 1).is_some_and(|next| next == "sgp")
            && tokens.get(idx + 2).is_some_and(|next| next == "hook-guard")
        {
            return true;
        }
        at_cmd = false;
    }
    false
}

// @sace-calls is_sace_hook_command
fn strip_entries(entries: &mut Vec<Value>) -> bool {
    let mut changed = false;
    let mut kept = Vec::with_capacity(entries.len());
    for mut entry in entries.drain(..) {
        if entry
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(is_sace_hook_command)
        {
            changed = true;
            continue;
        }
        if let Some(nested) = entry.get_mut("hooks").and_then(Value::as_array_mut) {
            let before = nested.len();
            nested.retain(|hook| {
                !hook
                    .get("command")
                    .and_then(Value::as_str)
                    .is_some_and(is_sace_hook_command)
            });
            if nested.len() < before {
                changed = true;
                if nested.is_empty() {
                    continue;
                }
            }
        }
        kept.push(entry);
    }
    *entries = kept;
    changed
}

// @sace-calls strip_entries
fn strip_hook_map(hooks: &mut Map<String, Value>) -> bool {
    let keys: Vec<String> = hooks
        .iter()
        .filter(|(_, v)| v.is_array())
        .map(|(k, _)| k.clone())
        .collect();
    let mut changed = false;
    let mut empty_keys = Vec::new();
    for key in keys {
        if let Some(Value::Array(entries)) = hooks.get_mut(&key)
            && strip_entries(entries)
        {
            changed = true;
            if entries.is_empty() {
                empty_keys.push(key);
            }
        }
    }
    for key in empty_keys {
        hooks.remove(&key);
    }
    changed
}

// @sace-calls strip_hook_map
fn strip_hooks_from_doc(doc: &mut Map<String, Value>) -> bool {
    let mut changed = false;
    for group_key in ["sace-guard", "hooks"] {
        if let Some(Value::Object(hooks)) = doc.get_mut(group_key)
            && strip_hook_map(hooks)
        {
            changed = true;
            if hooks.is_empty() {
                doc.remove(group_key);
            }
        }
    }
    if strip_hook_map(doc) {
        changed = true;
    }
    changed
}

// @sace-calls strip_hooks_from_doc
fn strip_hook_file(
    root: &Path,
    relative: &str,
    drop_if_only_version: bool,
    dry_run: bool,
) -> Result<Option<ActionItem>> {
    let path = project::reject_managed_symlink(root, Path::new(relative))?;
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Ok(None),
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let raw = fs::read_to_string(&path)?;
    let mut doc: Map<String, Value> = serde_json::from_str(&raw)
        .map_err(|err| format!("invalid JSON in {}: {err}", path.display()))?;
    if !strip_hooks_from_doc(&mut doc) {
        return Ok(None);
    }
    let empty_after = doc.is_empty()
        || (drop_if_only_version && doc.len() == 1 && doc.get("version") == Some(&json!(1)));
    let action = if empty_after {
        if !dry_run {
            fs::remove_file(&path)?;
        }
        "remove_hook_file"
    } else {
        if !dry_run {
            let mut bytes = serde_json::to_vec_pretty(&Value::Object(doc))?;
            bytes.push(b'\n');
            write_private(&path, &bytes)?;
        }
        "strip_hooks"
    };
    Ok(Some(ActionItem {
        target: path.display().to_string(),
        action: action.to_owned(),
        applied: !dry_run,
    }))
}

fn compute_rule_update(text: &str, is_cursor_rule: bool) -> Result<Option<RuleUpdate>> {
    match (text.find(BEGIN), text.find(END)) {
        (None, None) => Ok(None),
        (Some(start), Some(stop)) if stop >= start => {
            let before = text[..start].trim_end_matches(['\r', '\n']);
            let after = text[stop + END.len()..].trim_start_matches(['\r', '\n']);
            let mut remainder = match (before.is_empty(), after.is_empty()) {
                (true, true) => String::new(),
                (true, false) => after.to_owned(),
                (false, true) => format!("{before}\n"),
                (false, false) => format!("{before}\n\n{after}"),
            };
            if !remainder.is_empty() && !remainder.ends_with('\n') {
                remainder.push('\n');
            }
            let normalized = remainder.replace("\r\n", "\n");
            if normalized.trim().is_empty()
                || (is_cursor_rule && normalized.trim() == CURSOR_RULE_HEADER)
            {
                Ok(Some(RuleUpdate::Delete))
            } else {
                Ok(Some(RuleUpdate::Rewrite(remainder)))
            }
        }
        _ => Err(format!("unbalanced {BEGIN}/{END} markers in managed agent instructions").into()),
    }
}

// @sace-calls compute_rule_update
fn strip_rule_file(
    root: &Path,
    relative: &str,
    is_cursor_rule: bool,
    dry_run: bool,
) -> Result<Option<ActionItem>> {
    let path = project::reject_managed_symlink(root, Path::new(relative))?;
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Ok(None),
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    let text = fs::read_to_string(&path)?;
    let Some(update) = compute_rule_update(&text, is_cursor_rule)? else {
        return Ok(None);
    };
    let action = match update {
        RuleUpdate::Delete => {
            if !dry_run {
                fs::remove_file(&path)?;
            }
            "remove_rule_file"
        }
        RuleUpdate::Rewrite(updated) => {
            if !dry_run {
                write_private(&path, updated.as_bytes())?;
            }
            "strip_rule_block"
        }
    };
    Ok(Some(ActionItem {
        target: path.display().to_string(),
        action: action.to_owned(),
        applied: !dry_run,
    }))
}

fn remove_skill_file(root: &Path, relative: &str, dry_run: bool) -> Result<Option<ActionItem>> {
    let path = project::reject_managed_symlink(root, Path::new(relative))?;
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Ok(None),
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    if !dry_run {
        fs::remove_file(&path)?;
    }
    Ok(Some(ActionItem {
        target: path.display().to_string(),
        action: "remove_skill".to_owned(),
        applied: !dry_run,
    }))
}

// @sace-calls paths_overlap
fn remove_project_metadata(
    root: &Path,
    data_dir: Option<&Path>,
    dry_run: bool,
) -> Result<Option<ActionItem>> {
    let path = project::reject_managed_symlink(root, Path::new(".sace"))?;
    if data_dir.is_some_and(|dd| paths_overlap(&path, dd)) {
        return Err(format!(
            "refusing to remove project metadata overlapping SACE data directory: {}",
            path.display()
        )
        .into());
    }
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(None),
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    }
    if !dry_run {
        fs::remove_dir_all(&path)?;
    }
    Ok(Some(ActionItem {
        target: path.display().to_string(),
        action: "remove_project_metadata".to_owned(),
        applied: !dry_run,
    }))
}

fn prune_empty_dirs(root: &Path) {
    for rel in PRUNE_DIRS {
        let dir = root.join(rel);
        if let Ok(meta) = fs::symlink_metadata(&dir)
            && meta.is_dir()
            && !meta.file_type().is_symlink()
        {
            let _ = fs::remove_dir(&dir);
        }
    }
}

/// Strip SACE-managed hooks, rule blocks, bundled skills, and `.sace/` metadata from a project.
// @sace-calls validate_project_root_with_homes
// @sace-calls paths_overlap
// @sace-calls strip_hook_file
// @sace-calls strip_rule_file
// @sace-calls remove_skill_file
// @sace-calls remove_project_metadata
// @sace-calls prune_empty_dirs
pub(super) fn clean_project(
    project_root: &Path,
    data_dir: Option<&Path>,
    dry_run: bool,
) -> Result<ProjectCleanupReport> {
    let homes = super::safety::user_home_dirs();
    let root = validate_project_root_with_homes(project_root, false, &homes)?;
    if data_dir.is_some_and(|dd| paths_overlap(&root, dd) || paths_overlap(&root.join(".sace"), dd))
    {
        return Err(format!(
            "refusing to clean project overlapping SACE data directory: {}",
            root.display()
        )
        .into());
    }
    let mut hooks = Vec::new();
    for (rel, drop_version_only) in HOOK_FILES {
        if let Some(item) = strip_hook_file(&root, rel, *drop_version_only, dry_run)? {
            hooks.push(item);
        }
    }
    let mut rules = Vec::new();
    for rel in AGENT_RULE_FILES {
        if let Some(item) = strip_rule_file(&root, rel, *rel == CURSOR_RULE, dry_run)? {
            rules.push(item);
        }
    }
    let mut skills = Vec::new();
    for rel in BUNDLED_SKILLS {
        if let Some(item) = remove_skill_file(&root, rel, dry_run)? {
            skills.push(item);
        }
    }
    let mut metadata = Vec::new();
    if let Some(item) = remove_project_metadata(&root, data_dir, dry_run)? {
        metadata.push(item);
    }
    if !dry_run {
        prune_empty_dirs(&root);
    }
    Ok(ProjectCleanupReport {
        root,
        hooks,
        rules,
        skills,
        metadata,
    })
}

fn is_abs_path_key(key: &str) -> bool {
    if Path::new(key).is_absolute() {
        return true;
    }
    let bytes = key.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    let normalize = |path: &Path| {
        let stripped = super::safety::strip_trailing_separators(path);
        sace_host::canonical_plain(&stripped)
            .or_else(|_| std::path::absolute(&stripped))
            .unwrap_or(stripped)
    };
    let a = normalize(a);
    let b = normalize(b);
    a == b || a.starts_with(&b) || b.starts_with(&a)
}

// @sace-calls is_abs_path_key
fn discover_registry_roots(path: &Path, roots: &mut Vec<PathBuf>, warnings: &mut Vec<String>) {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {}
        Ok(_) => {
            warnings.push(format!("ignoring non-regular registry {}", path.display()));
            return;
        }
        Err(err) if err.kind() == ErrorKind::NotFound => return,
        Err(err) => {
            warnings.push(format!("ignoring unreadable {}: {err}", path.display()));
            return;
        }
    }
    let Ok(bytes) = fs::read(path) else {
        warnings.push(format!("ignoring unreadable {}", path.display()));
        return;
    };
    let Ok(doc) = serde_json::from_slice::<Value>(&bytes) else {
        warnings.push(format!("ignoring invalid JSON in {}", path.display()));
        return;
    };
    for entry in doc
        .get("repos")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(root) = entry.get("repo_root").and_then(Value::as_str)
            && !root.is_empty()
        {
            let candidate = Path::new(root);
            if !is_abs_path_key(root) || super::safety::has_parent_traversal(candidate) {
                warnings.push(format!(
                    "skipped unsafe registered project root `{root}` in {}",
                    path.display()
                ));
                continue;
            }
            roots.push(PathBuf::from(root));
        }
    }
}

// @sace-calls is_abs_path_key
fn discover_remote_roots(path: &Path, roots: &mut Vec<PathBuf>, warnings: &mut Vec<String>) {
    match fs::symlink_metadata(path) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {}
        Ok(_) => {
            warnings.push(format!(
                "ignoring non-regular remotes file {}",
                path.display()
            ));
            return;
        }
        Err(err) if err.kind() == ErrorKind::NotFound => return,
        Err(err) => {
            warnings.push(format!("ignoring unreadable {}: {err}", path.display()));
            return;
        }
    }
    let Ok(text) = fs::read_to_string(path) else {
        warnings.push(format!("ignoring unreadable {}", path.display()));
        return;
    };
    let Ok(remotes) = sace_adapter_config::toml::parse_table(&text) else {
        warnings.push(format!("ignoring invalid TOML in {}", path.display()));
        return;
    };
    for (key, value) in remotes {
        if is_abs_path_key(&key) && matches!(value, sace_adapter_config::toml::Value::String(_)) {
            if super::safety::has_parent_traversal(Path::new(&key)) {
                warnings.push(format!(
                    "skipped unsafe registered project root `{key}` in {}",
                    path.display()
                ));
                continue;
            }
            roots.push(PathBuf::from(key));
        }
    }
}

// @sace-calls discover_registry_roots
// @sace-calls discover_remote_roots
fn discover_registered_projects(data_dir: &Path, warnings: &mut Vec<String>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for candidate in [
        data_dir.join("registry.json"),
        data_dir.join("data").join("registry.json"),
    ] {
        discover_registry_roots(&candidate, &mut roots, warnings);
    }
    discover_remote_roots(&data_dir.join("remotes.toml"), &mut roots, warnings);
    roots
}

fn report_is_empty(report: &ProjectCleanupReport) -> bool {
    report.hooks.is_empty()
        && report.rules.is_empty()
        && report.skills.is_empty()
        && report.metadata.is_empty()
}

// @sace-calls validate_project_root_with_homes
// @sace-calls paths_overlap
// @sace-calls clean_project
// @sace-calls report_is_empty
fn clean_discovered_project(
    candidate: &Path,
    data_dir: &Path,
    dry_run: bool,
    seen_roots: &mut BTreeSet<PathBuf>,
    warnings: &mut Vec<String>,
) -> Option<ProjectCleanupReport> {
    let homes = super::safety::user_home_dirs();
    let canonical = match validate_project_root_with_homes(candidate, true, &homes) {
        Ok(path) => path,
        Err(err) => {
            warnings.push(format!(
                "skipped registered project {}: {err}",
                candidate.display()
            ));
            return None;
        }
    };
    if paths_overlap(&canonical, data_dir) || paths_overlap(&canonical.join(".sace"), data_dir) {
        warnings.push(format!(
            "skipped registered project {}: overlaps SACE data directory",
            canonical.display()
        ));
        return None;
    }
    if !seen_roots.insert(canonical.clone()) {
        return None;
    }
    match clean_project(&canonical, Some(data_dir), dry_run) {
        Ok(report) if !report_is_empty(&report) => Some(report),
        Ok(_) => None,
        Err(err) => {
            warnings.push(format!(
                "failed to clean registered project {}: {err}",
                canonical.display()
            ));
            None
        }
    }
}

/// Discover all registered repositories in `data_dir` and strip their SACE-managed files,
/// skipping any roots already cleaned via `seen_roots`.
// @sace-calls discover_registered_projects
// @sace-calls clean_discovered_project
pub(super) fn clean_discovered_projects(
    data_dir: &Path,
    seen_roots: &mut BTreeSet<PathBuf>,
    dry_run: bool,
    warnings: &mut Vec<String>,
) -> Vec<ProjectCleanupReport> {
    let mut reports = Vec::new();
    for candidate in discover_registered_projects(data_dir, warnings) {
        if let Some(report) =
            clean_discovered_project(&candidate, data_dir, dry_run, seen_roots, warnings)
        {
            reports.push(report);
        }
    }
    reports
}

// @sace-calls is_abs_path_key
pub(super) fn validate_project_root_with_homes(
    candidate: &Path,
    require_absolute: bool,
    homes: &[PathBuf],
) -> Result<PathBuf> {
    if candidate.as_os_str().is_empty() {
        return Err("refusing empty project path".into());
    }
    if require_absolute && !is_abs_path_key(&candidate.to_string_lossy()) {
        return Err(format!(
            "refusing non-absolute project path: {}",
            candidate.display()
        )
        .into());
    }
    if super::safety::has_parent_traversal(candidate) {
        return Err(format!(
            "refusing project path containing `..` traversal: {}",
            candidate.display()
        )
        .into());
    }
    if super::safety::is_filesystem_root(candidate) {
        return Err(format!(
            "refusing filesystem root as project path: {}",
            candidate.display()
        )
        .into());
    }
    if super::safety::matches_any_home_lexical(candidate, homes) {
        return Err(format!(
            "refusing user home directory as project path: {}",
            candidate.display()
        )
        .into());
    }
    let inspect_root = super::safety::strip_trailing_separators(candidate);
    let root_meta = fs::symlink_metadata(&inspect_root)
        .map_err(|err| format!("cannot inspect --project {}: {err}", candidate.display()))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(format!(
            "--project must be a real directory: {}",
            candidate.display()
        )
        .into());
    }
    let abs = std::path::absolute(&inspect_root)
        .map_err(|err| format!("cannot resolve project path {}: {err}", candidate.display()))?;
    let abs = super::safety::strip_trailing_separators(&abs);
    if super::safety::is_filesystem_root(&abs) {
        return Err(format!(
            "refusing filesystem root as project path: {}",
            abs.display()
        )
        .into());
    }
    let canonical = sace_host::canonical_plain(&inspect_root)?;
    if super::safety::is_filesystem_root(&canonical) {
        return Err(format!(
            "refusing filesystem root as project path: {}",
            canonical.display()
        )
        .into());
    }
    super::safety::reject_home_or_ancestor(&abs, &canonical, homes)
        .map_err(|err| format!("unsafe project root {}: {err}", candidate.display()))?;
    Ok(canonical)
}

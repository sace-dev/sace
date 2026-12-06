//! Repo-scoped SACE cleanup for `sace uninstall --project <path>`.
//!
//! Strips ONLY SACE-managed hooks, managed `<!-- sace:begin -->` .. `<!-- sace:end -->` rule
//! blocks, bundled `/sace-init` + `/sace-workflow` + `/sace-red-team` skill files, and `.sace/` project metadata,
//! preserving all user-authored hooks and non-SACE markdown content.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use serde_json::{Map, Value, json};

use super::super::{Result, project, write_private};
use super::{ActionItem, ProjectCleanupReport};

const BEGIN: &str = "<!-- sace:begin -->";
const END: &str = "<!-- sace:end -->";
const CURSOR_RULE: &str = ".cursor/rules/sace.mdc";
const CURSOR_RULE_HEADER: &str = "---\nalwaysApply: true\n---";
const SACE_HOOK_PREFIX: &str = "sgp hook-guard";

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
    ".agents/skills/sace-init",
    ".agents/skills/sace-workflow",
    ".agents/skills/sace-red-team",
    ".agents/skills",
    ".agents",
    ".claude/skills/sace-init",
    ".claude/skills/sace-workflow",
    ".claude/skills/sace-red-team",
    ".claude/skills",
    ".claude",
    ".cursor/rules",
    ".cursor",
];

enum RuleUpdate {
    Rewrite(String),
    Delete,
}

fn is_sace_hook_command(command: &str) -> bool {
    command == SACE_HOOK_PREFIX || command.starts_with("sgp hook-guard ")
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
fn strip_hooks_from_doc(
    doc: &mut Map<String, Value>,
    group_key: &str,
    events: Option<&[&str]>,
) -> bool {
    let Some(Value::Object(hooks)) = doc.get_mut(group_key) else {
        return false;
    };
    let keys: Vec<String> = match events {
        Some(list) => list.iter().map(|key| (*key).to_owned()).collect(),
        None => hooks.keys().cloned().collect(),
    };
    let mut changed = false;
    let mut empty_keys = Vec::new();
    for key in keys {
        if let Some(Value::Array(entries)) = hooks.get_mut(&key) {
            if strip_entries(entries) {
                changed = true;
            }
            if entries.is_empty() {
                empty_keys.push(key);
            }
        }
    }
    for key in empty_keys {
        hooks.remove(&key);
    }
    if hooks.is_empty() {
        doc.remove(group_key);
    }
    changed
}

// @sace-calls strip_hooks_from_doc
fn strip_hook_file(
    root: &Path,
    relative: &str,
    group_key: &str,
    events: Option<&[&str]>,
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
    if !strip_hooks_from_doc(&mut doc, group_key, events) {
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

fn remove_project_metadata(root: &Path, dry_run: bool) -> Result<Option<ActionItem>> {
    let path = project::reject_managed_symlink(root, Path::new(".sace"))?;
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
// @sace-calls strip_hook_file
// @sace-calls strip_rule_file
// @sace-calls remove_skill_file
// @sace-calls remove_project_metadata
// @sace-calls prune_empty_dirs
pub(super) fn clean_project(project_root: &Path, dry_run: bool) -> Result<ProjectCleanupReport> {
    let inspect_root = super::safety::strip_trailing_separators(project_root);
    let root_meta = fs::symlink_metadata(&inspect_root)
        .map_err(|err| format!("cannot inspect --project {}: {err}", project_root.display()))?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(format!(
            "--project must be a real directory: {}",
            project_root.display()
        )
        .into());
    }
    let root = sace_host::canonical_plain(&inspect_root)?;
    let mut hooks = Vec::new();
    for (rel, group_key, events, drop_version_only) in [
        (
            ".agents/hooks.json",
            "sace-guard",
            Some(&["PreToolUse"][..]),
            false,
        ),
        (
            ".claude/settings.json",
            "hooks",
            Some(&["PreToolUse"][..]),
            false,
        ),
        (".cursor/hooks.json", "hooks", None, true),
    ] {
        if let Some(item) =
            strip_hook_file(&root, rel, group_key, events, drop_version_only, dry_run)?
        {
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
    if let Some(item) = remove_project_metadata(&root, dry_run)? {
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

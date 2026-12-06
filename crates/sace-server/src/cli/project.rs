//! Project-level SACE setup: agent rules and harness hooks.

use std::fs;
use std::path::{Component, Path};

const BEGIN: &str = "<!-- sace:begin -->";
const END: &str = "<!-- sace:end -->";
const CURSOR_RULE: &str = ".cursor/rules/sace.mdc";
const CURSOR_RULE_HEADER: &str = "---\nalwaysApply: true\n---\n";

const AGENT_RULE_FILES: &[&str] = &[
    "AGENTS.md",
    "CLAUDE.md",
    "GEMINI.md",
    ".github/copilot-instructions.md",
    CURSOR_RULE,
];

const RED_TEAM_GATE_SECTION: &str = r"### Opt-in Red-Team Gate (Blind Reviewer -> SACE Fixer -> Fresh Round 2)

Before exporting non-trivial changes via `sgp pr` / `slice_pr` (or anytime via `/sace-red-team`), run this 3-stage SACE-native gate (max 2 rounds):
1. **Stage 1 (Blind Reviewer):** Spawn a fresh, read-only reviewer using `sace agent template reviewer` under a distinct `SACE_AGENT`/`SACE_SGP_SESSION`. It audits `sgp diff <base>..<head>` under a proof-of-harm burden (`APPROVE` or `BLOCK`) without knowing it may later fix findings.
2. **Stage 2 (SACE Fixer):** On `BLOCK`, send `sace agent template fixer` back to that same hot-context reviewer to fix every blocker at its root exclusively via `sgp` (fanning out parallel SACE sub-sessions when fixes span modules), add regression tests, and run affected `sgp test` checks.
3. **Stage 3 (Fresh Round 2 Verifier):** Spawn a new, read-only verifier under a distinct session using `sace agent template verifier`, scope-locked strictly to confirming every Round 1 blocker is fixed at root with no regressions (`APPROVE` or `BLOCK`).";

/// Options controlling repo-scoped SACE setup (`sace up` / `sace connect`).
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ConfigureOptions {
    pub(super) write_agent_md: bool,
    pub(super) red_team: bool,
}

impl ConfigureOptions {
    pub(super) fn validate(self) -> super::Result<()> {
        if self.red_team && !self.write_agent_md {
            return Err("cannot combine --red-team with --no-agent-md: the Red-Team Gate is written to managed agent rule files (the on-demand /sace-red-team skill is already installed by default)".into());
        }
        Ok(())
    }
}

// @sace-calls configure_with_options
pub(super) fn configure(root: &Path, write_agent_md: bool) -> super::Result<()> {
    let options = ConfigureOptions {
        write_agent_md,
        red_team: false,
    };
    configure_with_options(root, options)
}

// @sace-calls validate_project_root
// @sace-calls write_agent_docs
pub(super) fn configure_with_options(root: &Path, options: ConfigureOptions) -> super::Result<()> {
    options.validate()?;
    validate_project_root(root)?;
    if options.write_agent_md {
        write_agent_docs(root, options.red_team)?;
    }
    install_platform_hooks(root)?;
    super::init_skills::install_repo_skills(root)?;
    let msg = if options.red_team {
        "Connected (Red-Team Gate enabled). Run /sace-init to tailor sace.toml or /sace-red-team for an adversarial review."
    } else {
        "Connected. Run /sace-init in your agent to tailor sace.toml, policies, and test suites."
    };
    eprintln!("{msg}");
    Ok(())
}

// @sace-calls cursor_rule_parts
fn write_agent_docs(root: &Path, red_team: bool) -> super::Result<()> {
    let red_team_block = if red_team {
        format!("\n\n{RED_TEAM_GATE_SECTION}")
    } else {
        String::new()
    };
    let block = format!(
        r#"{BEGIN}
## STOP: Use `sgp` ONLY — Do NOT Read, Grep, or Edit Tracked Disk Files

This repository is managed by SACE (`sgp` (Symbol Graph Protocol)). **NEVER** use raw disk tools (`read_file`, `Read`, `grep`, `rg`, `edit`, `write`, `sed -i`, or shell redirects) on tracked repository files — local disk goes stale behind live SACE `main` and doubles LLM token usage.

```text
sgp list [--prefix <dir>]              # list tracked files
sgp grep <regex> [--prefix <dir>]      # search symbol bodies (returns @sN handles)
sgp read <path::Name | @sN>...         # read symbols (use --no-bodies for outlines)
sgp edit <target> --old <s> --new <s>  # stage symbol edits (or write-file <path>)
sgp test -- <cmd> && sgp commit -m ""  # run affected checks and land on SACE main
```

- Work directly on SACE `main` from the existing project workspace using `sgp` (`auto_rebase: true`). Never create a Git worktree, ask the harness for worktree isolation, or create routine feature branches.
- Assign parallel agents by role or goal straight on `main` (with distinct agent/session IDs). Do not partition by file or folder or pre-audit the work for collisions; symbol-level MVCC merges disjoint edits safely even inside the same file.
- Reuse existing symbols at HEAD and start with shared interfaces. Commit small compiling slices often (~3-10 symbols) so symbol-level MVCC and caller validation surface overlaps early.
- Only create a SACE branch off `main` for 4 rare cases: (1) throwaway experiments / A/B bake-offs, (2) multi-step breaking migrations, (3) shipped release maintenance (`release/v0.1`), or (4) quarantined / untrusted runs.
- After a parallel wave, run `sgp diff <from>..<to> --seam-signals` before `sgp pr` / `slice_pr`. If `needs_consolidation` is true, have one agent review and update the flagged symbols and their callers. Export to Git via `sgp pr` / `slice_pr` when opening a pull request.{red_team_block}
{END}"#
    );
    let paths = AGENT_RULE_FILES
        .iter()
        .map(|relative| reject_managed_symlink(root, Path::new(relative)))
        .collect::<super::Result<Vec<_>>>()?;
    for (relative, path) in AGENT_RULE_FILES.iter().zip(paths) {
        let text = read_text(&path)?;
        let (header, body) = if *relative == CURSOR_RULE {
            cursor_rule_parts(&text)?
        } else {
            ("", text.as_str())
        };
        let managed = replace_block(body, BEGIN, END, &block)?;
        let separator = if header.is_empty() || header.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        let updated = format!("{header}{separator}{managed}");
        if text != updated {
            super::write_private(&path, updated.as_bytes())?;
        }
    }
    Ok(())
}

fn cursor_rule_parts(text: &str) -> super::Result<(&str, &str)> {
    let mut lines = text.split_inclusive('\n');
    let Some(opening) = lines.next().filter(|line| line.trim_end() == "---") else {
        return Ok((CURSOR_RULE_HEADER, text));
    };
    let mut header_len = opening.len();
    for line in lines {
        header_len += line.len();
        if line.trim_end() == "---" {
            let (header, body) = text.split_at(header_len);
            return Ok((header, body));
        }
    }
    Err(format!("unclosed frontmatter in {CURSOR_RULE}").into())
}

fn read_text(path: &Path) -> super::Result<String> {
    reject_symlink(path)?;
    match fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(err) => Err(err.into()),
    }
}

fn replace_block(text: &str, begin: &str, end: &str, block: &str) -> super::Result<String> {
    let remainder = match (text.find(begin), text.find(end)) {
        (Some(start), Some(stop)) if stop >= start => {
            let before = text[..start].trim_end_matches('\n');
            let after = text[stop + end.len()..].trim_start_matches('\n');
            match (before.is_empty(), after.is_empty()) {
                (true, true) => String::new(),
                (true, false) => after.to_owned(),
                (false, true) => format!("{before}\n"),
                (false, false) => format!("{before}\n\n{after}"),
            }
        }
        (None, None) => text.trim_start_matches('\n').to_owned(),
        _ => {
            return Err(
                format!("unbalanced {begin}/{end} markers in managed agent instructions").into(),
            );
        }
    };
    let mut out = String::with_capacity(block.len() + remainder.len() + 3);
    out.push_str(block);
    if remainder.is_empty() {
        out.push('\n');
    } else {
        out.push_str("\n\n");
        out.push_str(&remainder);
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    Ok(out)
}

const ANTIGRAVITY_HOOK_GROUP: &str = "sace-guard";
const ANTIGRAVITY_HOOK_MATCHER: &str = "run_command|read_file|write_file|edit_file";
const ANTIGRAVITY_HOOK_COMMAND: &str = "sgp hook-guard --antigravity";
const CLAUDE_HOOK_MATCHER: &str = "Edit|Write|MultiEdit|NotebookEdit|Read|Grep|Glob|Bash";
const CLAUDE_HOOK_COMMAND: &str = "sgp hook-guard";
const CURSOR_HOOK_COMMAND: &str = "sgp hook-guard --exit-code";
const CURSOR_HOOK_EVENTS: &[&str] = &["beforeShellExecution", "beforeReadFile"];
const CURSOR_PRE_TOOL_MATCHER: &str = "Write|Edit|MultiEdit|Grep|Glob";

/// Rejects global locations before any project files are written.
pub(super) fn validate_project_root(root: &Path) -> super::Result<()> {
    let root = match sace_host::canonical_plain(root) {
        Ok(root) => root,
        // Setup can create a new project directory. Without parent traversal, a missing
        // path cannot turn into an existing home directory or filesystem root.
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && !root.components().any(|part| part == Component::ParentDir) =>
        {
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let is_home = ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(std::env::var_os)
        .filter(|path| !path.is_empty())
        .filter_map(|path| sace_host::canonical_plain(Path::new(&path)).ok())
        .any(|home| home == root);
    if root.parent().is_none() || is_home {
        return Err("run this command inside a repository directory with .git or sace.toml".into());
    }
    Ok(())
}

/// Installs zero-setup `sgp hook-guard` hooks for major agent platforms without clobbering
/// existing user settings or hooks.
// @sace-calls install_antigravity_hooks
// @sace-calls validate_project_root
pub(super) fn install_platform_hooks(root: &Path) -> super::Result<()> {
    validate_project_root(root)?;
    install_antigravity_hooks(root)?;
    install_claude_hooks(root)?;
    install_cursor_hooks(root)?;
    Ok(())
}

// @sace-calls install_pre_tool_use_hook
fn install_antigravity_hooks(root: &Path) -> super::Result<()> {
    let path = reject_managed_symlink(root, Path::new(".agents/hooks.json"))?;
    let mut doc = read_json_object(&path)?;
    let group = ensure_json_object(&mut doc, ANTIGRAVITY_HOOK_GROUP, &path)?;
    if install_pre_tool_use_hook(
        group,
        &path,
        ANTIGRAVITY_HOOK_MATCHER,
        ANTIGRAVITY_HOOK_COMMAND,
    )? {
        write_pretty_json(&path, &serde_json::Value::Object(doc))?;
    }
    Ok(())
}

fn install_claude_hooks(root: &Path) -> super::Result<()> {
    let path = reject_managed_symlink(root, Path::new(".claude/settings.json"))?;
    let mut doc = read_json_object(&path)?;
    let hooks = ensure_json_object(&mut doc, "hooks", &path)?;
    if install_pre_tool_use_hook(hooks, &path, CLAUDE_HOOK_MATCHER, CLAUDE_HOOK_COMMAND)? {
        write_pretty_json(&path, &serde_json::Value::Object(doc))?;
    }
    Ok(())
}

fn install_pre_tool_use_hook(
    group: &mut serde_json::Map<String, serde_json::Value>,
    path: &Path,
    matcher: &str,
    command: &str,
) -> super::Result<bool> {
    let entries = ensure_json_array(group, "PreToolUse", path)?;
    if entries
        .iter()
        .any(|entry| entry_runs_hook_guard(entry, command))
    {
        return Ok(false);
    }
    entries.push(serde_json::json!({
        "matcher": matcher,
        "hooks": [{"type": "command", "command": command}],
    }));
    Ok(true)
}

fn install_cursor_hooks(root: &Path) -> super::Result<()> {
    let path = reject_managed_symlink(root, Path::new(".cursor/hooks.json"))?;
    let existed = fs::symlink_metadata(&path).is_ok();
    let mut doc = read_json_object(&path)?;
    let mut changed = !existed;
    if !doc.contains_key("version") {
        doc.insert("version".to_owned(), serde_json::json!(1));
        changed = true;
    }
    let hooks = ensure_json_object(&mut doc, "hooks", &path)?;
    for event in CURSOR_HOOK_EVENTS {
        let entries = ensure_json_array(hooks, event, &path)?;
        if !entries
            .iter()
            .any(|entry| entry_runs_hook_guard(entry, CURSOR_HOOK_COMMAND))
        {
            entries.push(serde_json::json!({ "command": CURSOR_HOOK_COMMAND }));
            changed = true;
        }
    }
    let pre_tool = ensure_json_array(hooks, "preToolUse", &path)?;
    if !pre_tool
        .iter()
        .any(|entry| entry_runs_hook_guard(entry, CURSOR_HOOK_COMMAND))
    {
        pre_tool.push(serde_json::json!({
            "command": CURSOR_HOOK_COMMAND,
            "matcher": CURSOR_PRE_TOOL_MATCHER,
        }));
        changed = true;
    }
    if changed {
        write_pretty_json(&path, &serde_json::Value::Object(doc))?;
    }
    Ok(())
}

fn entry_runs_hook_guard(entry: &serde_json::Value, command: &str) -> bool {
    if entry
        .get("command")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|cmd| cmd == command)
    {
        return true;
    }
    entry
        .get("hooks")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|nested| {
            nested.iter().any(|hook| {
                hook.get("command")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|cmd| cmd == command)
            })
        })
}

fn read_json_object(path: &Path) -> super::Result<serde_json::Map<String, serde_json::Value>> {
    let text = read_text(path)?;
    if text.trim().is_empty() {
        return Ok(serde_json::Map::new());
    }
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|err| format!("cannot parse {} as JSON: {err}", path.display()))?;
    match value {
        serde_json::Value::Object(map) => Ok(map),
        _ => Err(format!("{} must contain a JSON object", path.display()).into()),
    }
}

fn ensure_json_object<'a>(
    map: &'a mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    path: &Path,
) -> super::Result<&'a mut serde_json::Map<String, serde_json::Value>> {
    let entry = map
        .entry(key.to_owned())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    entry
        .as_object_mut()
        .ok_or_else(|| format!("`{key}` in {} must be a JSON object", path.display()).into())
}

fn ensure_json_array<'a>(
    map: &'a mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    path: &Path,
) -> super::Result<&'a mut Vec<serde_json::Value>> {
    let entry = map
        .entry(key.to_owned())
        .or_insert_with(|| serde_json::Value::Array(Vec::new()));
    entry
        .as_array_mut()
        .ok_or_else(|| format!("`{key}` in {} must be a JSON array", path.display()).into())
}

fn write_pretty_json(path: &Path, value: &serde_json::Value) -> super::Result<()> {
    let mut rendered = serde_json::to_string_pretty(value)?;
    rendered.push('\n');
    super::write_private(path, rendered.as_bytes())
}

fn reject_symlink(path: &Path) -> super::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            Err(format!("refusing to follow symlink: {}", path.display()).into())
        }
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

/// Rejects symlinks on every path component below `root` (parent directories and target file)
/// before any read or write.
pub(super) fn reject_managed_symlink(
    root: &Path,
    relative: &Path,
) -> super::Result<std::path::PathBuf> {
    reject_symlink(root)?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(format!("invalid project setup path: {}", relative.display()).into());
        };
        current.push(name);
        reject_symlink(&current)?;
    }
    Ok(current)
}

#[cfg(test)]
use test_support::Scratch;

#[cfg(test)]
mod test_support {
    use crate::cli::Result;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub(super) struct Scratch(pub(super) PathBuf);

    impl Scratch {
        pub(super) fn new() -> Result<Self> {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("sace-cli-project-{}-{nonce}", std::process::id()));
            fs::create_dir(&path)?;
            Ok(Self(path))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AGENT_RULE_FILES, BEGIN, CURSOR_RULE, CURSOR_RULE_HEADER, END, Scratch, configure,
        replace_block,
    };
    use crate::cli::{Result, up};
    use std::fs;

    #[test]
    fn managed_docs_use_role_based_sgp_coordination() -> Result<()> {
        let root = Scratch::new()?;
        configure(&root.0, true)?;
        for file in AGENT_RULE_FILES {
            let text = fs::read_to_string(root.0.join(file))?;
            let header = if *file == CURSOR_RULE {
                CURSOR_RULE_HEADER
            } else {
                ""
            };
            assert!(text.starts_with(&format!("{header}{BEGIN}")));
            assert!(text.contains("read_file"));
            assert!(text.contains("Read"));
            assert!(text.contains("grep"));
            assert!(text.contains("rg"));
            assert!(text.contains("edit"));
            assert!(text.contains("write"));
            assert!(text.contains("stale behind live SACE `main`"));
            assert!(text.contains("doubles LLM token usage"));
            assert!(text.contains("sgp list"));
            assert!(text.contains("sgp grep"));
            assert!(text.contains("sgp read"));
            assert!(text.contains("sgp edit"));
            assert!(text.contains("sgp test"));
            assert!(text.contains("by role or goal"));
            assert!(text.contains("Do not partition by file or folder"));
            assert!(text.contains("small compiling slices"));
            assert!(text.contains("`sgp` (Symbol Graph Protocol)"));
            assert!(text.contains("Never create a Git worktree"));
            assert!(text.contains("Work directly on SACE `main`"));
            assert!(text.contains("slice_pr"));
            assert!(text.contains("release/v0.1"));
        }
        Ok(())
    }

    #[test]
    fn prepends_to_existing_agents_md_at_line_one_and_is_idempotent() -> Result<()> {
        let root = Scratch::new()?;
        let agent_doc = root.0.join("AGENTS.md");
        let original = "# My Project\n\nKeep custom team instructions intact.\n";
        fs::write(&agent_doc, original)?;

        configure(&root.0, true)?;
        let first = fs::read_to_string(&agent_doc)?;
        assert_eq!(first.lines().next(), Some(BEGIN));
        assert!(first.ends_with(&format!("\n\n{original}")));
        assert_eq!(first.matches(BEGIN).count(), 1);
        assert_eq!(first.matches(END).count(), 1);

        configure(&root.0, true)?;
        let second = fs::read_to_string(&agent_doc)?;
        assert_eq!(second, first, "re-running configure must be idempotent");
        assert_eq!(second.matches(BEGIN).count(), 1);
        assert_eq!(second.matches(END).count(), 1);
        Ok(())
    }

    #[test]
    fn connect_updates_agent_docs_and_respects_no_agent_md() -> Result<()> {
        let root = Scratch::new()?;
        let token_path = up::project_token(&root.0, "demo")?;
        crate::cli::write_private(&token_path, b"unused test token")?;
        let agent_doc = root.0.join("AGENTS.md");
        fs::write(
            &agent_doc,
            "# Project\n\n<!-- sace:begin -->\nold instructions\n<!-- sace:end -->\n\n## Local rules\n",
        )?;

        up::connect(&root.0, &root.0, "demo", true)?;
        let text = fs::read_to_string(&agent_doc)?;
        assert!(text.starts_with(BEGIN));
        assert!(text.contains("\n\n# Project\n\n## Local rules\n"));
        assert!(text.ends_with("\n\n## Local rules\n"));
        assert!(!text.contains("old instructions"));
        assert_eq!(text.matches(BEGIN).count(), 1);
        assert_eq!(text.matches(END).count(), 1);

        let root2 = Scratch::new()?;
        let token_path2 = up::project_token(&root2.0, "demo")?;
        crate::cli::write_private(&token_path2, b"unused test token")?;
        up::connect(&root2.0, &root2.0, "demo", false)?;
        for file in AGENT_RULE_FILES {
            assert!(!root2.0.join(file).exists());
        }
        Ok(())
    }

    #[test]
    fn managed_block_prepends_and_updates_idempotently() -> Result<()> {
        let text = replace_block("# Project\n", "BEGIN", "END", "BEGIN\nfirst\nEND")?;
        assert_eq!(text, "BEGIN\nfirst\nEND\n\n# Project\n");
        let updated = replace_block(&text, "BEGIN", "END", "BEGIN\nsecond\nEND")?;
        assert_eq!(updated, "BEGIN\nsecond\nEND\n\n# Project\n");
        let hoisted = replace_block(
            "# Project\n\nBEGIN\nold\nEND\n",
            "BEGIN",
            "END",
            "BEGIN\nnew\nEND",
        )?;
        assert_eq!(hoisted, "BEGIN\nnew\nEND\n\n# Project\n");
        assert!(replace_block("END\nBEGIN", "BEGIN", "END", "").is_err());
        Ok(())
    }

    #[test]
    fn install_platform_hooks_creates_and_merges_claude_and_cursor_configs() -> Result<()> {
        let root = Scratch::new()?;
        let claude_path = root.0.join(".claude/settings.json");
        let cursor_path = root.0.join(".cursor/hooks.json");

        fs::create_dir_all(root.0.join(".claude"))?;
        fs::write(
            &claude_path,
            serde_json::json!({
                "permissions": {"allow": ["Bash(cargo test*)"]},
                "hooks": {
                    "PreToolUse": [
                        {"matcher": "Bash", "hooks": [{"type": "command", "command": "my-custom-check"}]}
                    ],
                    "PostToolUse": [
                        {"matcher": "Edit", "hooks": [{"type": "command", "command": "my-formatter"}]}
                    ]
                }
            })
            .to_string(),
        )?;
        fs::create_dir_all(root.0.join(".cursor"))?;
        fs::write(
            &cursor_path,
            serde_json::json!({
                "version": 1,
                "hooks": {
                    "beforeShellExecution": [{"command": "my-cursor-audit"}],
                    "afterFileEdit": [{"command": "my-cursor-fmt"}]
                }
            })
            .to_string(),
        )?;

        configure(&root.0, false)?;

        let claude: serde_json::Value = serde_json::from_str(&fs::read_to_string(&claude_path)?)?;
        assert_eq!(claude["permissions"]["allow"][0], "Bash(cargo test*)");
        assert_eq!(
            claude["hooks"]["PostToolUse"][0]["hooks"][0]["command"],
            "my-formatter"
        );
        let pre = claude["hooks"]["PreToolUse"]
            .as_array()
            .ok_or("missing PreToolUse array")?;
        assert_eq!(pre.len(), 2);
        assert_eq!(pre[0]["hooks"][0]["command"], "my-custom-check");
        assert_eq!(pre[1]["hooks"][0]["command"], "sgp hook-guard");

        let cursor: serde_json::Value = serde_json::from_str(&fs::read_to_string(&cursor_path)?)?;
        assert_eq!(cursor["version"], 1);
        assert_eq!(
            cursor["hooks"]["afterFileEdit"][0]["command"],
            "my-cursor-fmt"
        );
        let shell_hooks = cursor["hooks"]["beforeShellExecution"]
            .as_array()
            .ok_or("missing beforeShellExecution")?;
        assert_eq!(shell_hooks.len(), 2);
        assert_eq!(shell_hooks[0]["command"], "my-cursor-audit");
        assert_eq!(shell_hooks[1]["command"], "sgp hook-guard --exit-code");
        let read_hooks = cursor["hooks"]["beforeReadFile"]
            .as_array()
            .ok_or("missing beforeReadFile")?;
        assert_eq!(read_hooks.len(), 1);
        assert_eq!(read_hooks[0]["command"], "sgp hook-guard --exit-code");
        let pre_tool = cursor["hooks"]["preToolUse"]
            .as_array()
            .ok_or("missing preToolUse")?;
        assert_eq!(pre_tool.len(), 1);
        assert_eq!(pre_tool[0]["matcher"], "Write|Edit|MultiEdit|Grep|Glob");
        assert_eq!(pre_tool[0]["command"], "sgp hook-guard --exit-code");

        let claude_before = fs::read_to_string(&claude_path)?;
        let cursor_before = fs::read_to_string(&cursor_path)?;
        configure(&root.0, false)?;
        assert_eq!(fs::read_to_string(&claude_path)?, claude_before);
        assert_eq!(fs::read_to_string(&cursor_path)?, cursor_before);
        Ok(())
    }

    #[test]
    fn install_platform_hooks_refuses_to_clobber_invalid_json() -> Result<()> {
        let root = Scratch::new()?;
        let claude_path = root.0.join(".claude/settings.json");
        fs::create_dir_all(root.0.join(".claude"))?;
        fs::write(&claude_path, "{ not valid json")?;
        assert!(configure(&root.0, false).is_err());
        assert_eq!(fs::read_to_string(&claude_path)?, "{ not valid json");
        Ok(())
    }

    #[test]
    fn rejects_symlinked_hook_parent_dirs_without_touching_outside() -> Result<()> {
        for (dir_name, file_name) in [
            (".agents", "hooks.json"),
            (".claude", "settings.json"),
            (".cursor", "hooks.json"),
        ] {
            let root = Scratch::new()?;
            let outside = Scratch::new()?;
            let outside_file = outside.0.join(file_name);
            fs::write(&outside_file, "{\"outside\": true}")?;
            let link = root.0.join(dir_name);
            sace_host::link_any(&outside.0, &link)?;
            if !fs::symlink_metadata(&link)?.file_type().is_symlink() {
                continue;
            }
            let err =
                configure(&root.0, false).expect_err("symlinked hook directory must be rejected");
            assert!(
                err.to_string().contains("symlink"),
                "{dir_name}: unexpected error {err}"
            );
            assert_eq!(fs::read_to_string(&outside_file)?, "{\"outside\": true}");
        }
        Ok(())
    }

    #[test]
    fn rejects_symlinked_hook_and_agent_doc_files_without_reading_or_writing_outside() -> Result<()>
    {
        let hook_cases = [
            (".agents", "hooks.json"),
            (".claude", "settings.json"),
            (".cursor", "hooks.json"),
        ];
        for (dir_name, file_name) in hook_cases {
            let sentinel = "{\"secret\": true}";
            let root = Scratch::new()?;
            let outside = Scratch::new()?;
            let outside_file = outside.0.join(file_name);
            fs::write(&outside_file, sentinel)?;
            fs::create_dir_all(root.0.join(dir_name))?;
            let link = root.0.join(dir_name).join(file_name);
            sace_host::link_any(&outside_file, &link)?;
            if !fs::symlink_metadata(&link)?.file_type().is_symlink() {
                continue;
            }
            let err = configure(&root.0, false).expect_err("symlinked hook file must be rejected");
            assert!(
                err.to_string().contains("symlink"),
                "{dir_name}/{file_name}: unexpected error {err}"
            );
            assert_eq!(fs::read_to_string(&outside_file)?, sentinel);
            assert!(fs::symlink_metadata(&link)?.file_type().is_symlink());
        }

        for doc_name in AGENT_RULE_FILES {
            let root = Scratch::new()?;
            let outside = Scratch::new()?;
            let outside_file = outside.0.join("rules.md");
            fs::write(&outside_file, "OUTSIDE_SECRET_CONTENT\n")?;
            let link = root.0.join(doc_name);
            fs::create_dir_all(link.parent().ok_or("rule has no parent directory")?)?;
            sace_host::link_any(&outside_file, &link)?;
            if !fs::symlink_metadata(&link)?.file_type().is_symlink() {
                continue;
            }
            let err = configure(&root.0, true).expect_err("symlinked agent doc must be rejected");
            assert!(
                err.to_string().contains("symlink"),
                "{doc_name}: unexpected error {err}"
            );
            assert_eq!(
                fs::read_to_string(&outside_file)?,
                "OUTSIDE_SECRET_CONTENT\n"
            );
            assert!(fs::symlink_metadata(&link)?.file_type().is_symlink());
        }

        // Dangling symlinks must also be rejected without creating targets outside the repo.
        #[cfg(unix)]
        {
            let root = Scratch::new()?;
            let outside = Scratch::new()?;
            let missing_outside = outside.0.join("dangling.md");
            let link = root.0.join("AGENTS.md");
            sace_host::link_any(&missing_outside, &link)?;
            let err = configure(&root.0, true).expect_err("dangling symlink must be rejected");
            assert!(err.to_string().contains("symlink"), "{err}");
            assert!(!missing_outside.exists());
        }
        Ok(())
    }
}

#[cfg(test)]
mod installation_tests {
    use super::{
        AGENT_RULE_FILES, BEGIN, CURSOR_RULE, CURSOR_RULE_HEADER, END, Scratch, configure,
    };
    use crate::cli::{Result, up};
    use std::fs;
    use std::path::{Path, PathBuf};

    #[test]
    fn configure_updates_all_rules_and_preserves_cursor_frontmatter() -> Result<()> {
        let root = Scratch::new()?;
        let cursor_header =
            "---\r\ndescription: Custom project rules\r\nalwaysApply: true\r\n---\r\n";
        let custom_rules = "## Local rules\n\nKeep these instructions.\n";
        for file in AGENT_RULE_FILES {
            let path = root.0.join(file);
            fs::create_dir_all(path.parent().ok_or("rule has no parent directory")?)?;
            let header = if *file == CURSOR_RULE {
                cursor_header
            } else {
                ""
            };
            fs::write(
                path,
                format!("{header}{BEGIN}\nold instructions\n{END}\n\n{custom_rules}"),
            )?;
        }
        configure(&root.0, true)?;
        let first = read_rules(&root.0)?;
        for text in &first {
            assert!(text.ends_with(custom_rules));
            assert!(!text.contains("old instructions"));
            assert_eq!(text.matches(BEGIN).count(), 1);
            assert_eq!(text.matches(END).count(), 1);
        }
        assert!(first.iter().any(|text| text.starts_with(cursor_header)));
        configure(&root.0, true)?;
        assert_eq!(read_rules(&root.0)?, first);
        Ok(())
    }

    fn read_rules(root: &Path) -> Result<Vec<String>> {
        AGENT_RULE_FILES
            .iter()
            .map(|file| fs::read_to_string(root.join(file)).map_err(Into::into))
            .collect()
    }

    #[test]
    fn connect_creates_only_the_three_harness_json_files_in_the_repository() -> Result<()> {
        let sandbox = Scratch::new()?;
        let root = sandbox.0.join("repo");
        let home = sandbox.0.join("home");
        let token = up::project_token(&home, "demo")?;
        crate::cli::write_private(&token, b"unused test token")?;

        up::connect(&home, &root, "demo", true)?;

        let mut created = Vec::new();
        json_files(&sandbox.0, &mut created)?;
        created.sort_unstable();
        assert_eq!(
            created,
            [
                root.join(".agents/hooks.json"),
                root.join(".claude/settings.json"),
                root.join(".cursor/hooks.json"),
            ]
        );
        assert!(fs::read_to_string(root.join(CURSOR_RULE))?.starts_with(CURSOR_RULE_HEADER));
        assert_eq!(fs::read_to_string(token)?, "unused test token");
        Ok(())
    }

    fn json_files(dir: &Path, paths: &mut Vec<PathBuf>) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                json_files(&path, paths)?;
            } else if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                paths.push(path);
            }
        }
        Ok(())
    }

    #[test]
    fn antigravity_named_hook_group_merges_and_is_idempotent() -> Result<()> {
        let root = Scratch::new()?;
        let path = root.0.join(".agents/hooks.json");
        let custom = serde_json::json!({
            "custom": { "PostToolUse": [{"matcher": "edit_file", "hooks": [{"command": "format"}]}] },
            "sace-guard": {
                "PreToolUse": [{"matcher": "run_command", "hooks": [{"command": "audit"}]}]
            }
        });
        crate::cli::write_private(&path, custom.to_string().as_bytes())?;

        configure(&root.0, false)?;
        let first = fs::read_to_string(&path)?;
        let result: serde_json::Value = serde_json::from_str(&first)?;
        let pre = result["sace-guard"]["PreToolUse"]
            .as_array()
            .ok_or("missing Antigravity PreToolUse array")?;
        assert_eq!(result["custom"], custom["custom"]);
        assert_eq!(pre.len(), 2);
        assert_eq!(pre[0], custom["sace-guard"]["PreToolUse"][0]);
        assert_eq!(
            pre[1]["matcher"],
            "run_command|read_file|write_file|edit_file"
        );
        assert_eq!(pre[1]["hooks"][0]["type"], "command");
        assert_eq!(
            pre[1]["hooks"][0]["command"],
            "sgp hook-guard --antigravity"
        );

        configure(&root.0, false)?;
        assert_eq!(fs::read_to_string(&path)?, first);
        Ok(())
    }
}

#[cfg(test)]
mod root_tests {
    use super::{Scratch, configure, install_platform_hooks};
    use crate::cli::Result;

    #[test]
    fn project_setup_refuses_to_install_hooks_at_home() -> Result<()> {
        const MOCK_HOME: &str = "SACE_TEST_PROJECT_SETUP_HOME";
        if let Some(root) = std::env::var_os(MOCK_HOME) {
            let root = std::path::PathBuf::from(root);
            let invite = format!(
                "sace://127.0.0.1:1/demo?tok={}{}&fp={}",
                crate::auth::TOKEN_PREFIX,
                "1".repeat(64),
                "a".repeat(64),
            );
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            for result in [
                configure(&root, true),
                install_platform_hooks(&root.join(".")),
                runtime.block_on(crate::cli::share::join(&root, &invite)),
            ] {
                let error = result.expect_err("home directory must be refused");
                assert!(
                    error.to_string().contains("repository directory"),
                    "{error}"
                );
            }
            return Ok(());
        }

        let home = Scratch::new()?;
        let output = sace_host::command(std::env::current_exe()?)
            .args([
                "--exact",
                "cli::project::root_tests::project_setup_refuses_to_install_hooks_at_home",
            ])
            .current_dir(&home.0)
            .env(MOCK_HOME, &home.0)
            .env("HOME", &home.0)
            .env("USERPROFILE", &home.0)
            .output()?;
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        for file in [
            ".claude/settings.json",
            ".agents/hooks.json",
            ".cursor/hooks.json",
        ] {
            assert!(!home.0.join(file).exists(), "{file}");
        }
        assert!(!home.0.join("AGENTS.md").exists());
        assert!(!home.0.join("remotes.toml").exists());
        Ok(())
    }
}

#[cfg(test)]
mod red_team_tests {
    use super::{
        AGENT_RULE_FILES, BEGIN, CURSOR_RULE, CURSOR_RULE_HEADER, ConfigureOptions, END, Scratch,
        configure, configure_with_options,
    };
    use crate::cli::{Result, up};
    use std::fs;

    #[test]
    fn red_team_gate_is_opt_in_idempotent_and_cleanly_removable() -> Result<()> {
        let root = Scratch::new()?;
        let agents_md = root.0.join("AGENTS.md");
        let user_rules = "# Team Notes

Keep custom team instructions intact.
";
        fs::write(&agents_md, user_rules)?;

        configure(&root.0, true)?;
        let default_text = fs::read_to_string(&agents_md)?;
        assert!(!default_text.contains("Opt-in Red-Team Gate"));
        for dir in [".agents", ".claude"] {
            assert!(
                root.0
                    .join(dir)
                    .join("skills/sace-red-team/SKILL.md")
                    .is_file()
            );
        }

        let opt_in = ConfigureOptions {
            write_agent_md: true,
            red_team: true,
        };
        configure_with_options(&root.0, opt_in)?;
        let first_rt = fs::read_to_string(&agents_md)?;
        for file in AGENT_RULE_FILES {
            let text = fs::read_to_string(root.0.join(file))?;
            if *file == CURSOR_RULE {
                assert!(text.starts_with(CURSOR_RULE_HEADER));
            }
            for needle in [
                "Opt-in Red-Team Gate",
                "sace agent template reviewer",
                "sace agent template fixer",
                "sace agent template verifier",
            ] {
                assert!(text.contains(needle), "{file} missing {needle}");
            }
            assert_eq!(text.matches(BEGIN).count(), 1);
            assert_eq!(text.matches(END).count(), 1);
        }
        assert!(first_rt.ends_with(&format!("\n\n{user_rules}")));
        configure_with_options(&root.0, opt_in)?;
        assert_eq!(fs::read_to_string(&agents_md)?, first_rt);

        let token = up::project_token(&root.0, "demo")?;
        crate::cli::write_private(&token, b"unused test token")?;
        let opt_out = ConfigureOptions {
            write_agent_md: true,
            red_team: false,
        };
        up::connect_with_options(&root.0, &root.0, "demo", opt_out)?;
        assert_eq!(fs::read_to_string(&agents_md)?, default_text);
        Ok(())
    }
}

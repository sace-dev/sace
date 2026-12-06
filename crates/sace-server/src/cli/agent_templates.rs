//! Built-in, harness-agnostic agent/worker prompt templates (#315).
//!
//! Exposed via `sace agent list [--json]` and
//! `sace agent template <worker|reviewer|consolidator> [--agent <id>] [--repo <id>] [--task <text>] [--scope <paths>] [--json]`.
//! Keeps orchestrators from hand-writing boilerplate or drifting from SACE's `sgp`-only,
//! `main`-first + `slice_pr` workflow.

use super::Result;
use super::options::Options;
use serde::Serialize;

/// Maximum character budget for every default built-in template so startup prompts stay tight.
pub const MAX_TEMPLATE_CHARS: usize = 3_000;

const DEFAULT_AGENT_PLACEHOLDER: &str = "<agent-id>";

const AGENT_USAGE: &str = "\
sace agent <subcommand> [options]\n\n\
  list [--json]\n\
                  List built-in agent roles with one-line descriptions\n\
  template <worker|reviewer|consolidator> [--agent <id>] [--repo <id>] [--task <text>]\n\
           [--scope <paths>] [--json]\n\
                  Print a harness-agnostic Markdown prompt template (or JSON payload)\n\n\
Roles:\n\
  worker          Strictly sgp-only coding worker on SACE main\n\
  reviewer        Read-only review of SACE diffs and affected symbols\n\
  consolidator    Post-wave seam cleanup driven by sgp diff --seam-signals";

/// Canonical built-in agent roles shipped by SACE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentRole {
    /// Strictly `sgp`-only coding worker operating directly on SACE `main`.
    Worker,
    /// Fresh-context, read-only reviewer of SACE diffs and affected symbols.
    Reviewer,
    /// Post-wave seam consolidator driven by `sgp diff --seam-signals`.
    Consolidator,
}

impl AgentRole {
    /// All built-in roles in canonical display order.
    pub const ALL: [Self; 3] = [Self::Worker, Self::Reviewer, Self::Consolidator];

    /// Parse a role name (case-insensitive, trimmed).
    ///
    /// # Errors
    ///
    /// Returns an actionable error listing all valid roles when `name` is unknown.
    pub fn parse(name: &str) -> Result<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "worker" => Ok(Self::Worker),
            "reviewer" => Ok(Self::Reviewer),
            "consolidator" => Ok(Self::Consolidator),
            _ => Err(format!(
                "unknown agent role `{name}`; valid roles: {}",
                Self::valid_names()
            )
            .into()),
        }
    }

    /// Canonical CLI identifier for this role.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Worker => "worker",
            Self::Reviewer => "reviewer",
            Self::Consolidator => "consolidator",
        }
    }

    /// Concise one-line description displayed by `sace agent list`.
    #[must_use]
    pub const fn summary(self) -> &'static str {
        match self {
            Self::Worker => {
                "Strictly sgp-only coding worker on SACE main (small slices, affected checks)"
            }
            Self::Reviewer => "Read-only review of SACE diffs, callers, and tests",
            Self::Consolidator => "Post-wave seam cleanup driven by sgp diff --seam-signals",
        }
    }

    /// Comma-separated list of valid role identifiers for error messages.
    #[must_use]
    pub const fn valid_names() -> &'static str {
        "worker, reviewer, consolidator"
    }
}

/// Optional parameterization injected into a rendered prompt template.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TemplateParams<'a> {
    /// Distinct agent/session identifier (`SACE_AGENT` / `SACE_SGP_SESSION`).
    pub agent: Option<&'a str>,
    /// Target SACE repository identifier (`--repo <id>`).
    pub repo: Option<&'a str>,
    /// Concise task or review summary.
    pub task: Option<&'a str>,
    /// Scoped file/module paths the agent should stay within.
    pub scope: Option<&'a str>,
}

/// Structured output emitted by `render` and `sace agent template ... --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RenderedTemplate {
    /// Canonical role name (`worker`, `reviewer`, or `consolidator`).
    pub role: &'static str,
    /// Rendered Markdown prompt template.
    pub template: String,
    /// Exact Unicode character count of `template`.
    pub char_count: usize,
}

#[derive(Debug, Serialize)]
struct RoleEntry {
    role: &'static str,
    description: &'static str,
}

#[derive(Debug, Serialize)]
struct RoleListPayload {
    roles: Vec<RoleEntry>,
}

/// Parsed `sace agent ...` invocation.
#[derive(Debug, PartialEq, Eq)]
pub enum AgentCommand<'a> {
    /// Print subcommand usage.
    Help,
    /// List available built-in roles.
    List {
        /// Emit structured JSON instead of aligned plain text.
        json: bool,
    },
    /// Render a single built-in role template.
    Template {
        /// Selected canonical role.
        role: AgentRole,
        /// Optional template parameterization.
        params: TemplateParams<'a>,
        /// Emit `{role, template, char_count}` JSON instead of raw Markdown.
        json: bool,
    },
}

fn clean_opt(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn push_context_block(
    out: &mut String,
    agent: &str,
    params: &TemplateParams<'_>,
    task_label: &str,
) {
    out.push_str("## Identity & Context\n");
    out.push_str("- **Agent identity:** `SACE_AGENT=");
    out.push_str(agent);
    out.push_str(" SACE_SGP_SESSION=");
    out.push_str(agent);
    out.push_str("` (set on every `sgp` call)\n");
    if let Some(repo) = clean_opt(params.repo) {
        out.push_str("- **Repository:** `");
        out.push_str(repo);
        out.push_str("` (pass `--repo ");
        out.push_str(repo);
        out.push_str("` on every `sgp` call)\n");
    }
    if let Some(task) = clean_opt(params.task) {
        out.push_str("- **");
        out.push_str(task_label);
        out.push_str(":** ");
        out.push_str(task);
        out.push('\n');
    }
    if let Some(scope) = clean_opt(params.scope) {
        out.push_str("- **Scope:** ");
        out.push_str(scope);
        out.push('\n');
    }
    out.push('\n');
}

fn render_worker(params: &TemplateParams<'_>) -> String {
    let agent = clean_opt(params.agent).unwrap_or(DEFAULT_AGENT_PLACEHOLDER);
    let mut out = String::with_capacity(1_200);
    out.push_str("# SACE Worker Agent\n\n");
    push_context_block(&mut out, agent, params, "Task");
    out.push_str(
        "## Workflow\n\
         1. Work directly on SACE `main`. Use a distinct agent and session for each worker. \
         Read, edit, and test only through `sgp`. Never read, edit, or build tracked files on local disk \
         or create Git worktrees.\n\
         2. Find files and symbols with `sgp list`, `sgp grep`, and `sgp search`. \
         Use `sgp read` to load the symbols you need and `sgp split` to plan module splits.\n\
         3. Stage changes with `sgp edit`, `sgp rename`, or `sgp move`. \
         Review the staged diff with `sgp diff`. If the base moved, use `sgp tx rebase` \
         and check the result before testing again.\n\
         4. Run `sgp test --impacted-only` or target a specific check with `sgp test -- <command>`. \
         Use `sgp commit` to land small compiling slices. Report commit IDs and check results.\n\
         5. When delivering changes, use `sgp pr` to cut a PR from the relevant slices \
         or `sgp export-git` when you need a Git export.\n",
    );
    out
}

fn render_reviewer(params: &TemplateParams<'_>) -> String {
    let agent = clean_opt(params.agent).unwrap_or(DEFAULT_AGENT_PLACEHOLDER);
    let mut out = String::with_capacity(1_200);
    out.push_str("# SACE Reviewer\n\n");
    push_context_block(&mut out, agent, params, "Review target");
    out.push_str(
        "## Read-only review\n\
         1. Start with fresh context and inspect the requested range using `sgp diff <base>..<head>`. \
         Use read-only `sgp` commands throughout the review.\n\
         2. Read changed symbols with `sgp read` and trace their callers with `sgp callers`. \
         Inspect nearby dependencies with `sgp run --json '{\"steps\":[{\"op\":\"neighborhood\",\"target\":\"<target>\"}]}'`. \
         Use `sgp split <file>` when you need to understand how a large file groups its symbols.\n\
         3. Check correctness, invariants, and regressions across affected paths. Read relevant tests \
         and check whether the available results cover the changed behavior and edge cases.\n\
         4. Report findings with the affected symbols and expected behavior. Include any gaps in coverage \
         or verification.\n",
    );
    out
}

fn render_consolidator(params: &TemplateParams<'_>) -> String {
    let agent = clean_opt(params.agent).unwrap_or(DEFAULT_AGENT_PLACEHOLDER);
    let mut out = String::with_capacity(1_200);
    out.push_str("# SACE Post-Wave Consolidator\n\n");
    push_context_block(&mut out, agent, params, "Wave / Task");
    out.push_str(
        "## Seam cleanup\n\
         1. Run `sgp diff <wave-start>..main --seam-signals --json`. If `needs_consolidation` is \
         `false`, report that no cleanup is needed and stop.\n\
         2. Use `sgp read` and `sgp callers` to inspect the flagged `symbol_ids` and \
         `container_paths`. Limit edits to those symbols and containers and their direct callers.\n\
         3. Reconcile mismatches such as signature drift, duplicate helpers, or missing wiring with \
         `sgp edit` on SACE `main`. Use `sgp tx rebase` if the base moved.\n\
         4. Run `sgp test --impacted-only` or a targeted check through `sgp test`. \
         Use `sgp commit` to land the cleanup and report the affected symbols, commit ID, and check results.\n",
    );
    out
}

/// Render a built-in prompt template for `role` with optional `params`.
#[must_use]
pub fn render(role: AgentRole, params: &TemplateParams<'_>) -> RenderedTemplate {
    let template = match role {
        AgentRole::Worker => render_worker(params),
        AgentRole::Reviewer => render_reviewer(params),
        AgentRole::Consolidator => render_consolidator(params),
    };
    let char_count = template.chars().count();
    RenderedTemplate {
        role: role.as_str(),
        template,
        char_count,
    }
}

/// Format the plain-text role table for `sace agent list`.
#[must_use]
pub fn list_text() -> String {
    let mut out = String::new();
    for role in AgentRole::ALL {
        let name = role.as_str();
        out.push_str(name);
        for _ in name.len()..14 {
            out.push(' ');
        }
        out.push_str(role.summary());
        out.push('\n');
    }
    out
}

/// Build the structured JSON payload for `sace agent list --json`.
fn list_payload() -> RoleListPayload {
    RoleListPayload {
        roles: AgentRole::ALL
            .into_iter()
            .map(|role| RoleEntry {
                role: role.as_str(),
                description: role.summary(),
            })
            .collect(),
    }
}

/// Parse `sace agent ...` CLI arguments into a typed [`AgentCommand`].
///
/// # Errors
///
/// Returns an error for unknown subcommands, unknown roles, missing role arguments,
/// or invalid/duplicate flags.
pub fn parse(args: &[String]) -> Result<AgentCommand<'_>> {
    let Some((subcommand, rest)) = args.split_first() else {
        return Ok(AgentCommand::Help);
    };
    match subcommand.as_str() {
        "-h" | "--help" | "help" => Ok(AgentCommand::Help),
        "list" => {
            if rest.first().is_some_and(|arg| arg == "-h" || arg == "--help") {
                return Ok(AgentCommand::Help);
            }
            let options = Options::parse(rest, &["json", "help"], &[], 0)?;
            if options.flag("help") {
                return Ok(AgentCommand::Help);
            }
            Ok(AgentCommand::List {
                json: options.flag("json"),
            })
        }
        "template" => {
            if rest.first().is_some_and(|arg| arg == "-h" || arg == "--help") {
                return Ok(AgentCommand::Help);
            }
            let options = Options::parse(
                rest,
                &["json", "help"],
                &["agent", "repo", "task", "scope"],
                1,
            )?;
            if options.flag("help") {
                return Ok(AgentCommand::Help);
            }
            let role_arg = options.positional.first().ok_or_else(|| {
                format!(
                    "missing agent role; valid roles: {}",
                    AgentRole::valid_names()
                )
            })?;
            let role = AgentRole::parse(role_arg)?;
            Ok(AgentCommand::Template {
                role,
                params: TemplateParams {
                    agent: options.value("agent"),
                    repo: options.value("repo"),
                    task: options.value("task"),
                    scope: options.value("scope"),
                },
                json: options.flag("json"),
            })
        }
        other => Err(format!(
            "unknown agent subcommand `{other}`; expected `list` or `template`. See `sace agent --help`."
        )
        .into()),
    }
}

/// Execute a parsed [`AgentCommand`] and return its stdout payload.
///
/// # Errors
///
/// Returns an error only if JSON serialization fails.
pub fn execute(command: &AgentCommand<'_>) -> Result<String> {
    match command {
        AgentCommand::Help => Ok(format!("{AGENT_USAGE}\n")),
        AgentCommand::List { json: false } => Ok(list_text()),
        AgentCommand::List { json: true } => Ok(format!(
            "{}\n",
            serde_json::to_string_pretty(&list_payload())?
        )),
        AgentCommand::Template {
            role,
            params,
            json: false,
        } => Ok(render(*role, params).template),
        AgentCommand::Template {
            role,
            params,
            json: true,
        } => {
            let rendered = render(*role, params);
            Ok(format!("{}\n", serde_json::to_string_pretty(&rendered)?))
        }
    }
}

/// Entry point invoked by `sace agent ...`.
pub(super) fn run(args: &[String]) -> Result<()> {
    let command = parse(args)?;
    let output = execute(&command)?;
    if output.ends_with('\n') {
        print!("{output}");
    } else {
        println!("{output}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        AgentCommand, AgentRole, MAX_TEMPLATE_CHARS, TemplateParams, execute, parse, render,
    };
    use serde_json::Value;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(ToString::to_string).collect()
    }

    fn assert_sace_only(text: &str) {
        let lower = text.to_ascii_lowercase();
        for obsolete in ["red-team", "proof-of-harm", "max 2 rounds"] {
            assert!(
                !lower.contains(obsolete),
                "unexpected {obsolete:?} in {text}"
            );
        }
    }

    #[test]
    fn all_three_roles_render_cleanly_in_markdown_and_json_within_budget() {
        for role in AgentRole::ALL {
            let rendered = render(role, &TemplateParams::default());
            assert_sace_only(&rendered.template);
            assert_eq!(rendered.role, role.as_str());
            assert_eq!(rendered.char_count, rendered.template.chars().count());
            assert!(
                rendered.template.contains("sgp read"),
                "{} template must explain how to read with SGP",
                role.as_str()
            );
            assert!(
                rendered.char_count <= MAX_TEMPLATE_CHARS,
                "{} template exceeded char budget: {} > {MAX_TEMPLATE_CHARS}",
                role.as_str(),
                rendered.char_count
            );

            // Verify CLI Markdown mode
            let md_raw = args(&["template", role.as_str()]);
            let md_cmd = parse(&md_raw).expect("parse markdown");
            let md_out = execute(&md_cmd).expect("execute markdown");
            assert_eq!(md_out, rendered.template);

            // Verify CLI JSON mode ({role, template, char_count})
            let json_raw = args(&["template", role.as_str(), "--json"]);
            let json_cmd = parse(&json_raw).expect("parse json");
            let json_out = execute(&json_cmd).expect("execute json");
            let payload: Value = serde_json::from_str(&json_out).expect("valid json");
            assert_eq!(payload["role"], role.as_str());
            assert_eq!(payload["template"], rendered.template);
            assert_eq!(
                payload["char_count"].as_u64(),
                Some(rendered.char_count as u64)
            );
        }
    }

    #[test]
    fn worker_template_describes_the_sgp_workflow_on_main() {
        let rendered = render(AgentRole::Worker, &TemplateParams::default());
        let text = &rendered.template;
        assert!(text.contains("SACE `main`"));
        assert!(text.contains("SACE_AGENT=<agent-id> SACE_SGP_SESSION=<agent-id>"));
        assert!(text.contains("distinct agent and session"));
        assert!(text.contains("Never read, edit, or build tracked files on local disk"));
        assert!(text.contains("or create Git worktrees"));
        assert!(text.contains("small compiling slices"));
        assert!(text.contains("sgp test --impacted-only"));
        assert!(text.contains("sgp tx rebase"));
        let commands = "list grep search read split edit rename move commit pr export-git";
        for command in commands.split_whitespace() {
            assert!(text.contains(&format!("sgp {command}")));
        }
    }

    #[test]
    fn reviewer_template_describes_read_only_symbol_review() {
        let rendered = render(AgentRole::Reviewer, &TemplateParams::default());
        let text = &rendered.template;
        assert!(text.contains("read-only `sgp` commands") && text.contains("fresh context"));
        assert!(text.contains("correctness, invariants, and regressions"));
        assert!(text.contains("relevant tests"));
        assert!(text.contains("sgp diff <base>..<head>"));
        assert!(text.contains("sgp run --json") && text.contains(r#""op":"neighborhood""#));
        for command in ["read", "callers", "split"] {
            assert!(text.contains(&format!("sgp {command}")));
        }
    }

    #[test]
    fn consolidator_template_limits_cleanup_to_flagged_seams_and_callers() {
        let rendered = render(AgentRole::Consolidator, &TemplateParams::default());
        let text = &rendered.template;
        assert!(text.contains("sgp diff <wave-start>..main --seam-signals --json"));
        assert!(text.contains("needs_consolidation") && text.contains("no cleanup is needed"));
        assert!(text.contains("flagged `symbol_ids` and `container_paths`"));
        assert!(
            text.contains("Limit edits to those symbols and containers and their direct callers")
        );
        assert!(text.contains("sgp callers") && text.contains("sgp test --impacted-only"));
    }

    #[test]
    fn parameterization_flags_inject_agent_repo_task_and_scope() {
        let raw = args(&[
            "template",
            "worker",
            "--agent",
            "wave3b-315",
            "--repo",
            "sace",
            "--task",
            "Ship built-in agent templates (#315)",
            "--scope",
            "crates/sace-server/src/cli/",
            "--json",
        ]);
        let cmd = parse(&raw).expect("parse parameterized command");
        assert_eq!(
            cmd,
            AgentCommand::Template {
                role: AgentRole::Worker,
                params: TemplateParams {
                    agent: Some("wave3b-315"),
                    repo: Some("sace"),
                    task: Some("Ship built-in agent templates (#315)"),
                    scope: Some("crates/sace-server/src/cli/"),
                },
                json: true,
            }
        );

        let out = execute(&cmd).expect("execute parameterized json");
        let payload: Value = serde_json::from_str(&out).expect("valid json");
        let body = payload["template"].as_str().expect("template string");
        assert!(body.contains("SACE_AGENT=wave3b-315 SACE_SGP_SESSION=wave3b-315"));
        assert!(body.contains("--repo sace"));
        assert!(body.contains("Ship built-in agent templates (#315)"));
        assert!(body.contains("crates/sace-server/src/cli/"));
        assert!(!body.contains("<agent-id>"));
        assert_eq!(
            payload["char_count"].as_u64(),
            Some(body.chars().count() as u64)
        );
    }

    #[test]
    fn unknown_role_returns_actionable_error_listing_valid_roles() {
        let raw = args(&["template", "wizard"]);
        let err = parse(&raw).expect_err("unknown role must fail");
        let msg = err.to_string();
        assert!(msg.contains("wizard"), "error should echo bad role: {msg}");
        for role in AgentRole::ALL {
            assert!(
                msg.contains(role.as_str()),
                "error should list {role:?}: {msg}"
            );
        }
    }

    #[test]
    fn missing_role_and_unknown_subcommand_return_actionable_errors() {
        let missing_raw = args(&["template"]);
        let missing = parse(&missing_raw).expect_err("missing role must fail");
        let missing_msg = missing.to_string();
        assert!(missing_msg.contains("worker"));
        assert!(missing_msg.contains("reviewer"));
        assert!(missing_msg.contains("consolidator"));

        let unknown_raw = args(&["bogus"]);
        let unknown_sub = parse(&unknown_raw).expect_err("unknown subcommand must fail");
        let sub_msg = unknown_sub.to_string();
        assert!(sub_msg.contains("list"));
        assert!(sub_msg.contains("template"));
    }

    #[test]
    fn list_outputs_all_roles_in_plain_text_and_json() {
        let text_raw = args(&["list"]);
        let text_cmd = parse(&text_raw).expect("parse list");
        let text_out = execute(&text_cmd).expect("execute list");
        assert_sace_only(&text_out);
        for role in AgentRole::ALL {
            assert!(text_out.contains(role.as_str()));
            assert!(text_out.contains(role.summary()));
        }

        let json_raw = args(&["list", "--json"]);
        let json_cmd = parse(&json_raw).expect("parse list --json");
        let json_out = execute(&json_cmd).expect("execute list --json");
        assert_sace_only(&json_out);
        let payload: Value = serde_json::from_str(&json_out).expect("valid list json");
        let roles = payload["roles"].as_array().expect("roles array");
        assert_eq!(roles.len(), AgentRole::ALL.len());
        for (entry, role) in roles.iter().zip(AgentRole::ALL) {
            assert_eq!(entry["role"], role.as_str());
            assert_eq!(entry["description"], role.summary());
        }
    }

    #[test]
    fn help_variants_succeed() {
        for raw_words in [
            &[][..],
            &["--help"][..],
            &["-h"][..],
            &["help"][..],
            &["list", "--help"][..],
            &["template", "--help"][..],
            &["template", "-h"][..],
        ] {
            let raw = args(raw_words);
            let cmd = parse(&raw).expect("help should parse");
            assert_eq!(cmd, AgentCommand::Help, "{raw_words:?}");
            let out = execute(&cmd).expect("help should render");
            assert_sace_only(&out);
            assert!(out.contains("sace agent"));
            assert!(out.contains("worker"));
            assert!(out.contains("reviewer"));
            assert!(out.contains("consolidator"));
        }
    }
}

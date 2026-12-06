//! `sgp hook-guard`: a `PreToolUse` guardrail for SACE repositories.
//!
//! The hook is a short-lived process. It reads one tool-call payload from stdin, decides from
//! files on disk only (no network, no daemon, no child processes), prints a decision and exits.
//! Outside a SACE-managed repository it allows every call. Inside one it steers raw file writes,
//! raw source reads and searches, `git worktree`, and Git history commands that would bypass an
//! open SACE transaction towards the matching `sgp` verb. Strict Git mode guards local Git
//! mutations even without an open transaction.
//!
//! Malformed or unexpected input fails open (allow plus a stderr warning), so a hook payload
//! change never wedges an agent session. `SACE_BYPASS_GUARD=1` disables the guard entirely.

use serde_json::{Value, json};
use sgp_guard::{check_sgp, is_absolute_any_os, normalize_path_str, resolve_cross_platform};
use shell::{
    MAX_WRAPPER_DEPTH, SEARCH_VALUE_FLAGS, Segment, extract_chdir_target, is_device,
    parse_tool_args, program_name, split_command, strip_command_prefixes, unwrap_shell_wrapper,
};
use std::cell::OnceCell;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "\
sgp hook-guard [--antigravity] [--exit-code] [--mutations-only] [--strict-git]\n\n\
  PreToolUse guardrail for Antigravity, Claude Code, Cursor, Codex, and generic JSON hooks.\n\
  Reads one tool-call JSON payload on stdin and guards raw file writes, source reads/searches,\n\
  and Git worktree commands inside SACE repositories. Git history commands are also guarded\n\
  while an sgp session holds an open SACE transaction.\n\n\
  --antigravity     Emit native Antigravity decision JSON (also inferred from toolCall)\n\
  --exit-code       Deny with status 2 and a stderr reason in hooks without native JSON\n\
  --mutations-only  Allow reads, searches, and shell readers (same as SACE_GUARD_READS=0)\n\
  --strict-git      Guard local Git mutations even without an open transaction\n\
                    (same as SACE_GUARD_STRICT_GIT=1)\n\n\
  SACE_BYPASS_GUARD=1 allows every call.";

/// Largest hook payload the guard reads; the rest of a bigger payload is ignored.
const MAX_PAYLOAD_BYTES: u64 = 16 * 1024 * 1024;

/// Directory names whose contents are never SACE-tracked source.
const EXEMPT_DIRS: &[&str] = &[".git", ".sace", ".agents", "target", "node_modules"];

/// File extensions that stay readable even inside a SACE repository.
const READABLE_EXTENSIONS: &[&str] = &["log"];

const MUTATION_HINT: &str = "Use `sgp edit` / `sgp write-file` instead of raw file writes in this SACE repo (set SACE_BYPASS_GUARD=1 to bypass).";
const SHELL_WRITE_HINT: &str = "Use `sgp edit` / `sgp write-file` instead of shell writes (`sed -i`, `tee`, `>` redirects) to SACE-tracked files in this SACE repo (set SACE_BYPASS_GUARD=1 to bypass).";
const READ_HINT: &str = "Use `sgp read` / `sgp grep` / `sgp list` instead of raw reads and searches of SACE-tracked source in this SACE repo (set SACE_GUARD_READS=0 or pass --mutations-only to allow reads, SACE_BYPASS_GUARD=1 to bypass).";
const WORKTREE_HINT: &str = "Work directly on SACE `main` (symbol-level MVCC lets parallel agents share `main` with distinct `--session` keys) and cut clean PRs with `sgp pr` / `slice_pr` instead of `git worktree` or routine feature branches (set SACE_BYPASS_GUARD=1 to bypass).";
const OPEN_TX_HINT: &str = "An `sgp` session holds an open SACE transaction for this repo: run `sgp commit -m \"...\"` and then `sgp export-git` / `sgp pr` before `git commit` / `git rebase` / `git push`, so staged SACE work is not bypassed or lost (set SACE_BYPASS_GUARD=1 to bypass).";
const STRICT_GIT_HINT: &str = "Use SACE for repository changes while strict Git mode is enabled: stage with sgp edit, commit with sgp commit, and publish with sgp pr (set SACE_BYPASS_GUARD=1 to bypass).";

/// Flags parsed from the hook command line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct GuardOptions {
    output: HookOutput,
    /// Only guard mutations; raw reads and searches are allowed.
    pub(crate) mutations_only: bool,
    /// Guard local Git mutations without checking for an open transaction.
    pub(crate) strict_git: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum HookOutput {
    #[default]
    Claude,
    ExitCode,
    Antigravity,
}

/// Everything the guard takes from the process environment, injected so tests stay hermetic.
#[derive(Debug, Clone, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors four independent SACE_* boolean environment flags"
)]
pub(crate) struct GuardEnv {
    /// `SACE_BYPASS_GUARD` is set: allow everything.
    pub(crate) bypass: bool,
    /// `SACE_ALLOW_BRANCH` is set: allow SACE branch creation and non-`main` ref mutations.
    pub(crate) allow_branch: bool,
    /// Raw reads and searches of tracked source are denied (`SACE_GUARD_READS`, default on).
    pub(crate) guard_reads: bool,
    /// Local Git mutations are denied without an open transaction (`SACE_GUARD_STRICT_GIT`).
    pub(crate) strict_git: bool,
    /// SACE home directories, in priority order.
    pub(crate) homes: Vec<PathBuf>,
    /// Working directory used when the payload carries no `cwd`.
    pub(crate) cwd: Option<PathBuf>,
}

impl GuardEnv {
    fn from_process() -> Self {
        let mut homes = Vec::new();
        if let Some(home) = std::env::var_os("SACE_HOME").filter(|home| !home.is_empty())
            && let Ok(path) = std::path::absolute(home)
        {
            homes.push(path);
        }
        let user_home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
        if let Some(home) = user_home.filter(|home| !home.is_empty()) {
            let path = PathBuf::from(home).join(".sace");
            if !homes.contains(&path) {
                homes.push(path);
            }
        }
        Self {
            bypass: env_flag("SACE_BYPASS_GUARD").unwrap_or(false),
            allow_branch: env_flag("SACE_ALLOW_BRANCH").unwrap_or(false),
            guard_reads: env_flag("SACE_GUARD_READS").unwrap_or(true),
            strict_git: env_flag("SACE_GUARD_STRICT_GIT").unwrap_or(false),
            homes,
            cwd: std::env::current_dir().ok(),
        }
    }
}

fn env_flag(name: &str) -> Option<bool> {
    parse_flag(&std::env::var(name).ok()?)
}

fn parse_flag(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// The guard's verdict for one tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Decision {
    Allow,
    /// Deny with the reason shown to the agent.
    Deny(String),
}

impl Decision {
    fn deny(reason: &str) -> Self {
        Self::Deny(reason.to_string())
    }
}

/// Runs `sgp hook-guard`. `args` are the arguments after `hook-guard`.
pub(crate) fn entry(args: &[String]) -> ExitCode {
    run_hook(
        args,
        &GuardEnv::from_process(),
        std::io::stdin().lock(),
        std::io::stdout().lock(),
        std::io::stderr().lock(),
    )
}

fn run_hook(
    args: &[String],
    env: &GuardEnv,
    input: impl Read,
    mut stdout: impl Write,
    mut stderr: impl Write,
) -> ExitCode {
    let mut options = GuardOptions::default();
    for arg in args {
        match arg.as_str() {
            "--antigravity" => options.output = HookOutput::Antigravity,
            "--exit-code" if options.output == HookOutput::Claude => {
                options.output = HookOutput::ExitCode;
            }
            "--exit-code" => {}
            "--mutations-only" => options.mutations_only = true,
            "--strict-git" => options.strict_git = true,
            "-h" | "--help" => {
                let _ = writeln!(stdout, "{USAGE}");
                return ExitCode::SUCCESS;
            }
            other => {
                let _ = writeln!(
                    stderr,
                    "sgp hook-guard: ignoring unknown argument `{other}`"
                );
            }
        }
    }
    let mut body = String::new();
    let payload = match input.take(MAX_PAYLOAD_BYTES).read_to_string(&mut body) {
        Ok(_) => parse_payload(&body),
        Err(error) => Err(format!("cannot read the hook payload ({error})")),
    };
    let (decision, output) = match payload {
        Ok(payload) => {
            let output = if payload.get("toolCall").is_some() {
                HookOutput::Antigravity
            } else {
                options.output
            };
            (evaluate_hook(&payload, options, env), output)
        }
        Err(reason) => {
            let _ = writeln!(stderr, "sgp hook-guard: {reason}; allowing");
            (Decision::Allow, options.output)
        }
    };

    let response = match (&decision, output) {
        (Decision::Allow, HookOutput::Antigravity) => Some(json!({"decision": "allow"})),
        (Decision::Deny(reason), HookOutput::Antigravity) => {
            Some(json!({"decision": "deny", "reason": reason}))
        }
        (Decision::Deny(reason), HookOutput::Claude) => Some(denial_json(reason)),
        (Decision::Allow, _) | (Decision::Deny(_), HookOutput::ExitCode) => None,
    };
    if let Some(response) = response
        && writeln!(stdout, "{response}").is_ok()
        && stdout.flush().is_ok()
    {
        return ExitCode::SUCCESS;
    }
    if let Decision::Deny(reason) = decision {
        // Status 2 blocks the call and feeds stderr to the agent.
        let _ = writeln!(stderr, "{reason}");
        return ExitCode::from(2);
    }
    ExitCode::SUCCESS
}

/// Parses a hook payload. Empty, non-JSON and non-object input is an error the caller allows.
pub(crate) fn parse_payload(input: &str) -> Result<Value, String> {
    if input.trim().is_empty() {
        return Err("empty hook payload".to_string());
    }
    let value: Value =
        serde_json::from_str(input).map_err(|error| format!("malformed hook payload ({error})"))?;
    if value.is_object() {
        Ok(value)
    } else {
        Err("hook payload is not a JSON object".to_string())
    }
}

/// The Claude Code `PreToolUse` deny output for `reason`.
pub(crate) fn denial_json(reason: &str) -> Value {
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        }
    })
}

/// Decides one tool-call hook payload by generic JSON shape using files on disk only.
///
/// Works across Claude Code (`tool_name` + `tool_input`), Cursor (`beforeShellExecution`,
/// `beforeReadFile`, `workspace_roots`), Codex (`tool`/`name` + `arguments`), and
/// Antigravity (`toolCall.name` + `toolCall.args`).
pub(crate) fn evaluate_hook(payload: &Value, options: GuardOptions, env: &GuardEnv) -> Decision {
    if env.bypass {
        return Decision::Allow;
    }
    let Ok(tool_name) = extract_tool_name(payload) else {
        return Decision::Allow;
    };
    if tool_name.is_some_and(is_sace_tool) {
        return Decision::Allow;
    }
    let Some(input) = extract_input(payload) else {
        return Decision::Allow;
    };
    let Ok(cwd) = extract_cwd(payload, input, env) else {
        return Decision::Allow;
    };
    let guard = Guard {
        env,
        cwd,
        reads: !options.mutations_only && env.guard_reads,
        strict_git: options.strict_git || env.strict_git,
        registry: OnceCell::new(),
    };

    if let Some(command) = input_str(input, COMMAND_KEYS) {
        return guard.bash(command);
    }

    let Some(action) = classify_action(tool_name, input) else {
        return Decision::Allow;
    };
    let paths = input_paths(input);
    match action {
        ActionKind::Mutation => {
            if paths.iter().any(|raw| {
                resolve_opt(guard.cwd.as_deref(), raw).is_some_and(|p| guard.is_tracked(&p))
            }) {
                Decision::deny(MUTATION_HINT)
            } else {
                Decision::Allow
            }
        }
        ActionKind::Read if guard.reads => {
            if paths.iter().any(|raw| {
                resolve_opt(guard.cwd.as_deref(), raw).is_some_and(|p| guard.is_tracked_source(&p))
            }) {
                Decision::deny(READ_HINT)
            } else {
                Decision::Allow
            }
        }
        ActionKind::Search if guard.reads => {
            if paths.is_empty() {
                if guard
                    .cwd
                    .as_deref()
                    .is_some_and(|dir| guard.is_tracked_source(dir))
                {
                    Decision::deny(READ_HINT)
                } else {
                    Decision::Allow
                }
            } else if paths.iter().any(|raw| {
                resolve_opt(guard.cwd.as_deref(), raw).is_some_and(|p| guard.is_tracked_source(&p))
            }) {
                Decision::deny(READ_HINT)
            } else {
                Decision::Allow
            }
        }
        ActionKind::Read | ActionKind::Search => Decision::Allow,
    }
}

fn input_str<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| input.get(key).and_then(Value::as_str))
        .filter(|value| !value.is_empty())
}

/// A SACE-managed repository found on disk.
#[derive(Debug, Clone)]
struct SaceRepo {
    root: PathBuf,
    /// Registry id, when the checkout is registered locally.
    repo_id: Option<String>,
}

#[derive(Debug)]
struct Guard<'a> {
    env: &'a GuardEnv,
    cwd: Option<PathBuf>,
    reads: bool,
    strict_git: bool,
    registry: OnceCell<Vec<SaceRepo>>,
}

impl Guard<'_> {
    /// Local registry and remote checkout roots, loaded once per hook run.
    // @sace-calls is_absolute_any_os
    // @sace-calls normalize_path_str
    fn registry(&self) -> &[SaceRepo] {
        self.registry.get_or_init(|| {
            let mut repos = Vec::new();
            for home in &self.env.homes {
                let path = home.join("data").join("registry.json");
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                let Ok(registry) = serde_json::from_str::<Value>(&text) else {
                    eprintln!("sgp hook-guard: ignoring unreadable {}", path.display());
                    continue;
                };
                let entries = registry.get("repos").and_then(Value::as_array);
                for entry in entries.into_iter().flatten() {
                    let Some(root) = entry.get("repo_root").and_then(Value::as_str) else {
                        continue;
                    };
                    repos.push(SaceRepo {
                        root: normalize_path_str(root),
                        repo_id: entry
                            .get("repo_id")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    });
                }
            }
            for home in &self.env.homes {
                let Ok(text) = std::fs::read_to_string(home.join("remotes.toml")) else {
                    continue;
                };
                let Ok(remotes) = toml::parse_table(&text) else {
                    continue;
                };
                for (key, value) in remotes {
                    // Legacy invite hashes have no checkout path and cannot scope the guard.
                    if is_absolute_any_os(&key) && matches!(value, toml::Value::String(_)) {
                        repos.push(SaceRepo {
                            root: normalize_path_str(&key),
                            repo_id: None,
                        });
                    }
                }
            }
            repos
        })
    }

    /// The nearest SACE checkout containing `path`.
    fn repo_for(&self, path: &Path) -> Option<SaceRepo> {
        path.ancestors().find_map(|root| {
            self.registry()
                .iter()
                .find(|repo| repo.root == root)
                .cloned()
                .or_else(|| {
                    root.join("sace.toml").is_file().then(|| SaceRepo {
                        root: root.to_path_buf(),
                        repo_id: None,
                    })
                })
        })
    }

    /// Whether `path` is SACE-tracked: inside a SACE repository, outside the exempt
    /// directories, and not matched by `.gitignore` / `.sace/ignore`.
    fn is_tracked(&self, path: &Path) -> bool {
        let Some(repo) = self.repo_for(path) else {
            return false;
        };
        let Ok(relative) = path.strip_prefix(&repo.root) else {
            return false;
        };
        let parts: Vec<String> = relative
            .components()
            .filter_map(|component| match component {
                Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect();
        if parts
            .iter()
            .any(|part| EXEMPT_DIRS.contains(&part.as_str()))
        {
            return false;
        }
        !IgnoreRules::load(&repo.root).matches(&parts)
    }

    /// [`Self::is_tracked`] minus files that stay readable, such as logs.
    fn is_tracked_source(&self, path: &Path) -> bool {
        let readable = path.extension().is_some_and(|extension| {
            READABLE_EXTENSIONS
                .iter()
                .any(|readable| extension.eq_ignore_ascii_case(readable))
        });
        !readable && self.is_tracked(path)
    }

    /// Whether an `sgp` sticky session holds an open transaction for `repo`.
    fn has_open_tx(&self, repo: &SaceRepo) -> bool {
        self.env.homes.iter().any(|home| {
            let Ok(entries) = std::fs::read_dir(home.join("sgp-sessions")) else {
                return false;
            };
            entries.flatten().any(|entry| {
                let path = entry.path();
                path.extension()
                    .is_some_and(|extension| extension == "json")
                    && session_has_open_tx(&path, repo)
            })
        })
    }

    // @sace-calls program_name
    // @sace-calls unwrap_shell_wrapper
    // @sace-calls extract_chdir_target
    // @sace-calls check_sgp
    // @sace-calls check_sace_sgp
    fn bash(&self, command: &str) -> Decision {
        fn eval_segments(
            guard: &Guard<'_>,
            segments: &[Segment],
            cwd: &mut Option<PathBuf>,
            depth: usize,
        ) -> Decision {
            for segment in segments {
                for target in &segment.redirects {
                    if !is_device(target)
                        && resolve_opt(cwd.as_deref(), target).is_some_and(|p| guard.is_tracked(&p))
                    {
                        return Decision::deny(SHELL_WRITE_HINT);
                    }
                }
                let words = strip_command_prefixes(&segment.words);
                let Some((program, args)) = words.split_first() else {
                    continue;
                };
                let prog = program_name(program);
                if depth < MAX_WRAPPER_DEPTH
                    && let Some(unwrapped) = unwrap_shell_wrapper(&prog, args)
                {
                    let mut inner_cwd = match unwrapped.chdir.as_deref() {
                        Some(dir) => resolve_opt(cwd.as_deref(), dir).or_else(|| cwd.clone()),
                        None => cwd.clone(),
                    };
                    let decision =
                        eval_segments(guard, &unwrapped.segments, &mut inner_cwd, depth + 1);
                    if decision != Decision::Allow {
                        return decision;
                    }
                    continue;
                }
                let decision = match prog.as_str() {
                    "cd" | "chdir" | "set-location" | "sl" => {
                        if let Some(dir) = extract_chdir_target(&prog, args)
                            && let Some(next) = resolve_opt(cwd.as_deref(), dir)
                        {
                            *cwd = Some(next);
                        }
                        Decision::Allow
                    }
                    "git" => guard.git(cwd.as_deref(), args),
                    "sgp" => cwd
                        .as_deref()
                        .and_then(|dir| guard.repo_for(dir))
                        .map_or(Decision::Allow, |repo| {
                            check_sgp(&repo.root, cwd.as_deref(), args, guard.env.allow_branch)
                        }),
                    "sace" if args.first().map(String::as_str) == Some("sgp") => cwd
                        .as_deref()
                        .and_then(|dir| guard.repo_for(dir))
                        .map_or(Decision::Allow, |repo| {
                            sgp_guard::check_sace_sgp(
                                &repo.root,
                                cwd.as_deref(),
                                &args[1..],
                                guard.env.allow_branch,
                            )
                        }),
                    "rg" | "ag" | "ack" if guard.reads => {
                        guard.search(cwd.as_deref(), args, segment.piped, true)
                    }
                    "grep" | "egrep" | "fgrep" if guard.reads => {
                        guard.search(cwd.as_deref(), args, segment.piped, false)
                    }
                    "cat" | "head" | "tail" | "nl" | "bat" if guard.reads => {
                        read_tracked_files(guard, cwd.as_deref(), &prog, args)
                    }
                    "sed" => guard.sed(cwd.as_deref(), args),
                    "tee" => guard.any_tracked(
                        cwd.as_deref(),
                        args.iter().filter(|arg| !arg.starts_with('-')),
                    ),
                    _ => Decision::Allow,
                };
                if decision != Decision::Allow {
                    return decision;
                }
            }
            Decision::Allow
        }

        let mut cwd = self.cwd.clone();
        eval_segments(self, &split_command(command), &mut cwd, 0)
    }

    fn any_tracked<'a>(
        &self,
        cwd: Option<&Path>,
        mut paths: impl Iterator<Item = &'a String>,
    ) -> Decision {
        if paths.any(|path| {
            !is_device(path) && resolve_opt(cwd, path).is_some_and(|p| self.is_tracked(&p))
        }) {
            Decision::deny(SHELL_WRITE_HINT)
        } else {
            Decision::Allow
        }
    }

    // @sace-calls git_add_is_dry_run
    fn git(&self, cwd: Option<&Path>, args: &[String]) -> Decision {
        let mut dir = cwd.map(Path::to_path_buf);
        let mut args = args.iter();
        let subcommand = loop {
            let Some(arg) = args.next() else {
                return Decision::Allow;
            };
            match arg.as_str() {
                "-C" => {
                    if let Some(path) = args.next()
                        && let Some(next) = resolve_opt(dir.as_deref(), path)
                    {
                        dir = Some(next);
                    }
                }
                "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--exec-path"
                | "--config-env" => {
                    args.next();
                }
                flag if flag.starts_with('-') => {}
                subcommand => break subcommand,
            }
        };
        let Some(repo) = dir.as_deref().and_then(|d| self.repo_for(d)) else {
            return Decision::Allow;
        };
        if subcommand == "worktree" {
            return Decision::deny(WORKTREE_HINT);
        }
        let rest = args.as_slice();
        if self.strict_git {
            let mutation = match subcommand {
                "add" => !git_add_is_dry_run(rest),
                "commit" | "rebase" | "push" | "cherry-pick" | "merge" => true,
                "checkout" | "switch" => {
                    let branch_flags = if subcommand == "checkout" {
                        ['b', 'B']
                    } else {
                        ['c', 'C']
                    };
                    rest.iter()
                        .take_while(|arg| arg.as_str() != "--")
                        .any(|arg| {
                            if arg.starts_with("--") {
                                let flag =
                                    arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag);
                                return subcommand == "switch"
                                    && matches!(flag, "--create" | "--force-create");
                            }
                            arg.strip_prefix('-')
                                .and_then(|flags| {
                                    flags.trim_start_matches(['q', 'f', 'm']).chars().next()
                                })
                                .is_some_and(|flag| branch_flags.contains(&flag))
                        })
                }
                _ => false,
            };
            if mutation {
                return Decision::deny(STRICT_GIT_HINT);
            }
        }
        let rewrites_history = match subcommand {
            "commit" | "rebase" | "push" => true,
            "merge" => rest.iter().any(|arg| arg == "--squash"),
            _ => false,
        };
        if rewrites_history && self.has_open_tx(&repo) {
            Decision::deny(OPEN_TX_HINT)
        } else {
            Decision::Allow
        }
    }

    /// `rg`/`grep`-style searches: the first positional is the pattern unless `-e`/`-f` gave it.
    fn search(
        &self,
        cwd: Option<&Path>,
        args: &[String],
        piped: bool,
        defaults_to_cwd: bool,
    ) -> Decision {
        let parsed = parse_tool_args(
            args,
            SEARCH_VALUE_FLAGS,
            &["-e", "-f", "--regexp", "--file"],
        );
        let operands = parsed.operands(parsed.pattern_from_flag);
        let mut paths: Vec<PathBuf> = operands
            .iter()
            .filter(|path| path.as_str() != "-")
            .filter_map(|path| resolve_opt(cwd, path))
            .collect();
        if operands.is_empty() {
            let recursive = args.iter().any(|arg| {
                arg == "--recursive"
                    || arg == "--dereference-recursive"
                    || (arg.starts_with('-')
                        && !arg.starts_with("--")
                        && (arg.contains('r') || arg.contains('R')))
            });
            // Without paths, piped input and non-recursive `grep` search stdin, not the tree.
            if piped || !(defaults_to_cwd || recursive) {
                return Decision::Allow;
            }
            if let Some(dir) = cwd {
                paths.push(dir.to_path_buf());
            }
        }
        if paths.iter().any(|path| self.is_tracked_source(path)) {
            Decision::deny(READ_HINT)
        } else {
            Decision::Allow
        }
    }

    /// `sed -i` writes its file operands; other `sed` runs only print.
    fn sed(&self, cwd: Option<&Path>, args: &[String]) -> Decision {
        let in_place = args.iter().any(|arg| {
            arg == "--in-place"
                || arg.starts_with("--in-place=")
                || (arg.starts_with('-') && !arg.starts_with("--") && arg.contains('i'))
        });
        if !in_place {
            return Decision::Allow;
        }
        let parsed = parse_tool_args(
            args,
            &["-e", "-f", "--expression", "--file", "-l", "--line-length"],
            &["-e", "-f", "--expression", "--file"],
        );
        self.any_tracked(
            cwd,
            parsed.operands(parsed.pattern_from_flag).iter().copied(),
        )
    }
}

/// Basic `.gitignore` / `.sace/ignore` rules: `*`, `?` and `**` globs, anchoring by `/`.
/// Negations are ignored, which only ever keeps a path guarded.
#[derive(Debug, Default)]
struct IgnoreRules {
    patterns: Vec<(String, bool)>,
}

impl IgnoreRules {
    fn load(root: &Path) -> Self {
        let mut rules = Self::default();
        for file in [root.join(".gitignore"), root.join(".sace").join("ignore")] {
            if let Ok(text) = std::fs::read_to_string(file) {
                rules.add(&text);
            }
        }
        rules
    }

    fn add(&mut self, text: &str) {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
                continue;
            }
            let line = line.trim_end_matches('/');
            let line = line.strip_prefix("**/").unwrap_or(line);
            let (pattern, anchored) = match line.strip_prefix('/') {
                Some(pattern) => (pattern, true),
                None => (line, line.contains('/')),
            };
            if !pattern.is_empty() {
                self.patterns.push((pattern.to_string(), anchored));
            }
        }
    }

    /// Whether the repo-relative path `parts` (or one of its parent directories) is ignored.
    fn matches(&self, parts: &[String]) -> bool {
        self.patterns.iter().any(|(pattern, anchored)| {
            if *anchored {
                (1..=parts.len()).any(|depth| {
                    glob_match(pattern.as_bytes(), parts[..depth].join("/").as_bytes())
                })
            } else {
                parts
                    .iter()
                    .any(|part| glob_match(pattern.as_bytes(), part.as_bytes()))
            }
        })
    }
}

/// Glob match where `*` and `?` stay within one path segment and `**` crosses segments.
fn glob_match(pattern: &[u8], text: &[u8]) -> bool {
    match pattern.split_first() {
        None => text.is_empty(),
        Some((b'*', rest)) => {
            let (crosses, rest) = match rest.split_first() {
                Some((b'*', rest)) => (true, rest),
                _ => (false, rest),
            };
            for start in 0..=text.len() {
                if glob_match(rest, &text[start..]) {
                    return true;
                }
                if !crosses && text.get(start) == Some(&b'/') {
                    return false;
                }
            }
            false
        }
        Some((b'?', rest)) => {
            matches!(text.split_first(), Some((first, tail)) if *first != b'/' && glob_match(rest, tail))
        }
        Some((expected, rest)) => {
            matches!(text.split_first(), Some((first, tail)) if first == expected && glob_match(rest, tail))
        }
    }
}

/// Whether the sticky `sgp` session file at `path` holds an open transaction for `repo`.
// @sace-calls normalize_path_str
fn session_has_open_tx(path: &Path, repo: &SaceRepo) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(session) = serde_json::from_str::<Value>(&text) else {
        return false;
    };
    if session.get("tx_id").is_none_or(Value::is_null) {
        return false;
    }
    let field = |keys: &[&str]| -> Vec<String> {
        keys.iter()
            .filter_map(|key| session.get(key).and_then(Value::as_str))
            .map(str::to_string)
            .collect()
    };
    let ids = field(&["repo_id", "repo"]);
    let roots = field(&["repo_root", "root", "cwd"]);
    if roots
        .iter()
        .any(|root| normalize_path_str(root).starts_with(&repo.root))
    {
        return true;
    }
    match &repo.repo_id {
        Some(id) => {
            ids.iter().any(|session_id| session_id == id) || (ids.is_empty() && roots.is_empty())
        }
        // Marker and remote-only checkouts may lack a local ID to compare.
        None => roots.is_empty(),
    }
}

/// `raw` resolved against `base`, normalized, and canonicalized as far as it exists.
// @sace-calls resolve_cross_platform
fn resolve(base: &Path, raw: &str) -> PathBuf {
    resolve_cross_platform(Some(base), raw)
        .unwrap_or_else(|| canonical_best_effort(&lexical(&base.join(raw))))
}

/// Folds `.` and `..` components without touching the file system.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                } else if !out.has_root() {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// Canonicalizes the longest existing ancestor of `path` and re-appends the rest, so paths
/// through a symlinked temp directory compare equal to registry entries.
fn canonical_best_effort(path: &Path) -> PathBuf {
    if let Ok(canonical) = sace_host::canonical_plain(path) {
        return canonical;
    }
    let mut missing = Vec::new();
    let mut current = path;
    while let Some(parent) = current.parent() {
        if let Some(name) = current.file_name() {
            missing.push(name);
        }
        if let Ok(mut canonical) = sace_host::canonical_plain(parent) {
            canonical.extend(missing.iter().rev());
            return canonical;
        }
        current = parent;
    }
    path.to_path_buf()
}

/// Only admit the dry-run form and flags that leave it in control of the operation.
fn git_add_is_dry_run(args: &[String]) -> bool {
    let mut dry_run = false;
    for arg in args.iter().take_while(|arg| arg.as_str() != "--") {
        match arg.as_str() {
            "-n" | "--dry-run" => dry_run = true,
            "-A" | "--all" | "-u" | "--update" | "-f" | "--force" | "-v" | "--verbose"
            | "--ignore-missing" | "--ignore-errors" => {}
            // Options such as --edit and --interactive take a different path in Git.
            // Reject unknown options and options that consume the next argument.
            option if option.starts_with('-') => return false,
            _ => {}
        }
    }
    dry_run
}

// @sace-calls resolve_cross_platform
fn resolve_opt(base: Option<&Path>, raw: &str) -> Option<PathBuf> {
    resolve_cross_platform(base, raw)
}

/// `cat`/`head`/`tail`/`nl`/`bat`: deny direct disk reads of SACE-tracked source files.
fn read_tracked_files(
    guard: &Guard<'_>,
    cwd: Option<&Path>,
    program: &str,
    args: &[String],
) -> Decision {
    let value_flags: &[&str] = match program {
        "head" | "tail" => &[
            "-n",
            "--lines",
            "-c",
            "--bytes",
            "-s",
            "--sleep-interval",
            "--pid",
        ],
        "nl" => &["-b", "-d", "-f", "-h", "-i", "-l", "-n", "-s", "-v", "-w"],
        "bat" => &[
            "-l",
            "--language",
            "-r",
            "--line-range",
            "-H",
            "--highlight-line",
            "--theme",
            "--style",
            "--color",
            "--paging",
        ],
        _ => &[],
    };
    let parsed = parse_tool_args(args, value_flags, &[]);
    let any_tracked = parsed
        .positionals
        .iter()
        .filter(|arg| arg.as_str() != "-")
        .any(|path| {
            !is_device(path) && resolve_opt(cwd, path).is_some_and(|p| guard.is_tracked_source(&p))
        });
    if any_tracked {
        Decision::deny(READ_HINT)
    } else {
        Decision::Allow
    }
}

mod payload;
mod shell;

#[cfg(test)]
mod tests;

mod sgp_guard;

#[cfg(test)]
mod main_first_tests;

use payload::{
    ActionKind, COMMAND_KEYS, classify_action, extract_cwd, extract_input, extract_tool_name,
    input_paths, is_sace_tool,
};
use sace_adapter_config::toml;

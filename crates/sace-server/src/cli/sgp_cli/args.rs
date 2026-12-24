use super::super::Result;
use super::suggest;
use std::collections::{BTreeMap, BTreeSet};

pub(super) const USAGE: &str = "\
sgp <command> [options]   Plain-text Symbol Graph Protocol client for a SACE daemon

Workflow (main-first + slice_pr):
  Work directly on SACE `main` (zero-config default; no Git worktrees or routine feature branches).
  Read only needed symbols, edit, run affected tests, commit small compiling slices to `main`,
  then cut clean, compiling PRs off `main` with `sgp pr` / `slice_pr`.
  Only branch (`--ref`) for 4 rare cases: (1) throwaway experiments / A/B bake-offs,
  (2) multi-step breaking migrations, (3) shipped release maintenance (`release/v0.1`), or
  (4) quarantined / untrusted runs.

Read:
  grep <pattern> [--prefix <p>] [--limit <n>]      Find text in symbol bodies and file headers
  search <query> [--prefix <p>] [--kind <k>] [--limit <n>]
  list|ls [<prefix> | --prefix <p>] [--paths-only] [--limit <n>]  List files
  callers <target>                                  Who references a symbol
  read <target>... [--no-bodies] [--scope file|symbol]
  dep read <package>[::<symbol>] [--language <name>]   Browse installed dependency declarations
  analyze split <file> [--include-fragments]        Plan a cohesive module split
  analyze orphans [<from>..<to> | <commit>] [--prefix <p>]  Audit orphan symbols & bloat
  cleanup [--id <id>] [--limit <n>] | retire [<id>] | cancel <id> --reason <text>
Write (staged in the sticky transaction on `main` by default):
  edit <target> [--old <s> --new <s> | --body <s> | --file <p> | stdin]
  write-file <path> [--file <p> | stdin] [--overwrite]
  delete-file <path>                                Delete a whole file (and all its symbols)
  rename <target> <new-name> [--metadata-only]      Rename a symbol and update callers/imports
  move <from1> <to1> [<from2> <to2> ...] [--dry-run] [--raw]
  replace <from> <to> [--preserve-case] [--prefix <p>] [--exclude <glob>] [--dry-run] [--limit <n>]
Review and land:
  log [--limit <n>]                                 Show recent commits (default 10)
  status                                            Show saved ref and open transaction (same as tx status)
  diff [<from>..<to> | <commit>] [--validate] [--seam-signals] [--prefix <p>]
  test [--suite <s> | -- <cmd>...] [--impacted-only] [--plan --impacted-only] [--no-cache]
       [--wait <secs>]   Wait out a busy test lane (budget_full); default 600s or
                         $SACE_SGP_TEST_WAIT_SECS, 0 fails fast
  commit [-m <msg>] [--dry-run]                     Land the transaction; --dry-run only runs every
                                                    commit check and lists all problems
  validate                                          Show the diff, then the same checks as --dry-run
  pr [--stack] [--draft] [--dry-run] [--title <t>] [--export-dir <dir>] [--commits <ids>] [--agent <a>]  Slice & export clean PRs off `main` (`slice_pr`)
  pr --export-only --out <dir> [--branch <b>] [--surgical]  Export a branch to Git
Other:
  branch [list | create <name> [--from <ref|commit>] [--reason <r>] | delete <name>]
                                                    Manage branches (create starts from `main`);
                                                    then target one with --ref <name>
  run [--file <p> | --pipeline <json> | --json <pipeline> | stdin]  Raw JSON SGP pipeline (incl. stage_batch)
  tx [status | list | show <id> | diff <id> | adopt <id> [--force] | export <id> [--out <dir>] | abort [<id>] | rebase]
  watch [--once] [--interval <secs>]                Live swarm progress, ETA & stall alerts
  hook-guard                                        PreToolUse guard (reads the hook on stdin)
Legacy aliases still accepted: preview, split, export-git.

Global options:
  --json              Print the raw JSON reply (hoists top-level `seam_signals` on `diff`)
  --ref <branch>      Target SACE ref (default: `main`; sticky; use only for the 4 rare branch cases).
                      When the followed branch is deleted, reads go back to `main` and writes are
                      refused until a command names a branch, `--ref main` included
  --tx <id>           Use this transaction for this command only (`tx adopt` switches)
  --no-tx             Read without a transaction; retain handles per session and ref
  --repo <id>         Repository (default: the one containing the current directory)
  --server <url>      Remote SACE server (origin or repository SGP URL)
  --token <t> | --token-file <p>   Bearer token (else $SACE_TOKEN, else the local admin token)
  --session <key>     Sticky-session key (else $SACE_SGP_SESSION, $CLAUDE_SESSION_ID, default)

Targets are @sN handles, path::Name selectors, symbol ids or file paths. Bodies and file content
can come from a heredoc: sgp edit @s1 <<'EOF' ... EOF";

/// One option a command accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Opt {
    long: &'static str,
    short: Option<char>,
    takes_value: bool,
    repeatable: bool,
}

impl Opt {
    const fn flag(long: &'static str) -> Self {
        Self {
            long,
            short: None,
            takes_value: false,
            repeatable: false,
        }
    }

    const fn value(long: &'static str) -> Self {
        Self {
            long,
            short: None,
            takes_value: true,
            repeatable: false,
        }
    }

    const fn short(mut self, short: char) -> Self {
        self.short = Some(short);
        self
    }

    const fn repeatable(mut self) -> Self {
        self.repeatable = true;
        self
    }
}

/// Options every command accepts (a command's own option of the same name wins).
const GLOBAL_OPTS: &[Opt] = &[
    Opt::flag("json"),
    Opt::flag("help").short('h'),
    Opt::flag("no-tx"),
    Opt::value("tx"),
    Opt::value("ref").short('r'),
    Opt::value("repo"),
    Opt::value("server"),
    Opt::value("token"),
    Opt::value("token-file"),
    Opt::value("session"),
];

/// One `sgp` subcommand: its options and positional arity.
#[derive(Debug)]
struct Command {
    name: &'static str,
    opts: &'static [Opt],
    min_positional: usize,
    max_positional: usize,
    /// Whether arguments after `--` are a passthrough argv (else they are positional).
    passthrough: bool,
}

const fn command(
    name: &'static str,
    opts: &'static [Opt],
    min_positional: usize,
    max_positional: usize,
) -> Command {
    Command {
        name,
        opts,
        min_positional,
        max_positional,
        passthrough: false,
    }
}

const PREFIX: Opt = Opt::value("prefix");
const NO_OPTS: &[Opt] = &[];
const GREP_OPTS: &[Opt] = &[PREFIX, Opt::value("limit").short('n')];
const SEARCH_OPTS: &[Opt] = &[PREFIX, Opt::value("kind"), Opt::value("limit").short('n')];

const LIST_OPTS: &[Opt] = &[
    PREFIX,
    Opt::flag("paths-only"),
    Opt::value("limit").short('n'),
];

const READ_OPTS: &[Opt] = &[
    Opt::flag("no-bodies"),
    Opt::value("scope"),
    Opt::value("target").repeatable(),
];

const EDIT_OPTS: &[Opt] = &[
    Opt::value("old"),
    Opt::value("new"),
    Opt::value("body"),
    Opt::value("file").short('f'),
    Opt::flag("validate"),
];

const WRITE_FILE_OPTS: &[Opt] = &[
    Opt::value("file").short('f'),
    Opt::flag("overwrite"),
    Opt::flag("validate"),
];

const MOVE_OPTS: &[Opt] = &[Opt::flag("dry-run"), Opt::flag("raw")];
const DELETE_FILE_OPTS: &[Opt] = &[Opt::flag("validate")];
const RENAME_OPTS: &[Opt] = &[Opt::flag("metadata-only"), Opt::flag("validate")];
const DIFF_OPTS: &[Opt] = &[Opt::flag("seam-signals"), PREFIX, Opt::flag("validate")];

const TEST_OPTS: &[Opt] = &[
    Opt::value("suite"),
    Opt::flag("impacted-only"),
    Opt::flag("plan"),
    Opt::flag("no-cache"),
    Opt::value("target").repeatable(),
    Opt::value("wait"),
];

const COMMIT_OPTS: &[Opt] = &[Opt::value("message").short('m'), Opt::flag("dry-run")];

const PR_OPTS: &[Opt] = &[
    Opt::flag("stack"),
    Opt::flag("draft"),
    Opt::flag("dry-run"),
    Opt::value("title"),
    Opt::value("export-dir"),
    Opt::value("commits"),
    Opt::value("agent"),
    Opt::flag("export-only"),
    Opt::value("out").short('o'),
    Opt::value("branch"),
    Opt::flag("surgical"),
];

const EXPORT_OPTS: &[Opt] = &[
    Opt::value("out").short('o'),
    Opt::value("branch"),
    Opt::flag("surgical"),
];

const RUN_OPTS: &[Opt] = &[
    Opt::value("file").short('f'),
    Opt::value("json"),
    Opt::value("pipeline"),
    Opt::flag("validate"),
];

const TX_OPTS: &[Opt] = &[Opt::flag("force"), Opt::value("out").short('o'), PREFIX];

const COMMANDS: &[Command] = &[
    command("grep", GREP_OPTS, 1, 1),
    command("search", SEARCH_OPTS, 1, 1),
    command("list", LIST_OPTS, 0, 1),
    command("log", &[Opt::value("limit").short('n')], 0, 0),
    command("callers", NO_OPTS, 1, 1),
    command("read", READ_OPTS, 0, usize::MAX),
    command("dep", &[Opt::value("language")], 2, 2),
    command("split", &[Opt::flag("include-fragments")], 1, 1),
    command("analyze", &[Opt::flag("include-fragments"), PREFIX], 1, 2),
    command(
        "cleanup",
        &[Opt::value("id"), Opt::value("limit"), Opt::value("reason")],
        0,
        2,
    ),
    command("edit", EDIT_OPTS, 1, 1),
    command("write-file", WRITE_FILE_OPTS, 1, 1),
    command("delete-file", DELETE_FILE_OPTS, 1, 1),
    command("rename", RENAME_OPTS, 2, 2),
    command("move", MOVE_OPTS, 2, usize::MAX),
    command("replace", REPLACE_OPTS, 2, 2),
    command("status", NO_OPTS, 0, 0),
    command("diff", DIFF_OPTS, 0, 1),
    command("preview", NO_OPTS, 0, 0),
    Command {
        name: "test",
        opts: TEST_OPTS,
        min_positional: 0,
        max_positional: usize::MAX,
        passthrough: true,
    },
    command("commit", COMMIT_OPTS, 0, 0),
    command("branch", BRANCH_OPTS, 0, 2),
    command("pr", PR_OPTS, 0, 0),
    command("export-git", EXPORT_OPTS, 0, 0),
    command("run", RUN_OPTS, 0, 0),
    command("tx", TX_OPTS, 0, 2),
    command(
        "watch",
        &[Opt::flag("once"), Opt::value("interval").short('i')],
        0,
        0,
    ),
];

/// A parsed command line.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Parsed {
    pub(super) command: &'static str,
    pub(super) positional: Vec<String>,
    values: BTreeMap<&'static str, Vec<String>>,
    flags: BTreeSet<&'static str>,
    /// The argv after `--`, for commands that run one (`sgp test -- cargo test`).
    pub(super) passthrough: Option<Vec<String>>,
}

impl Parsed {
    pub(super) fn flag(&self, name: &str) -> bool {
        self.flags.contains(name)
    }

    /// The value of a non-repeatable option (the parser rejects a repeat).
    pub(super) fn value(&self, name: &str) -> Option<&str> {
        self.values
            .get(name)
            .and_then(|values| values.last())
            .map(String::as_str)
    }

    /// Every value of a repeatable option, in order.
    pub(super) fn values(&self, name: &str) -> &[String] {
        self.values.get(name).map_or(&[], Vec::as_slice)
    }
}

/// A usage error: printed with a pointer to `sgp --help`, exit code 2.
#[derive(Debug)]
pub(super) struct UsageError(String);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} (see `sgp --help`)", self.0)
    }
}

impl std::error::Error for UsageError {}

pub(super) fn usage(message: impl Into<String>) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(UsageError(message.into()))
}

/// Every real subcommand name (`hook-guard` is dispatched before parsing).
pub(super) fn command_names() -> Vec<&'static str> {
    COMMANDS.iter().map(|command| command.name).collect()
}

/// The long options `command` accepts (its own, then the global ones); `None` is globals only.
pub(super) fn option_names(command: Option<&str>) -> Vec<&'static str> {
    let own = COMMANDS
        .iter()
        .find(|found| Some(found.name) == command)
        .map_or(NO_OPTS, |found| found.opts);
    let mut names: Vec<&'static str> = Vec::new();
    for opt in own.iter().chain(GLOBAL_OPTS) {
        if !names.contains(&opt.long) {
            names.push(opt.long);
        }
    }
    names
}

fn find_opt<'a>(command: Option<&'a Command>, long: &str) -> Option<&'a Opt> {
    command
        .into_iter()
        .flat_map(|command| command.opts)
        .chain(GLOBAL_OPTS)
        .find(|opt| opt.long == long)
}

fn find_short(command: Option<&Command>, short: char) -> Option<&Opt> {
    command
        .into_iter()
        .flat_map(|command| command.opts)
        .chain(GLOBAL_OPTS)
        .find(|opt| opt.short == Some(short))
}

/// The index of the subcommand word: the first argument that is neither an option nor the value
/// of a global option. `None` when there is none (e.g. `sgp --help`).
pub(super) fn command_index(raw: &[String]) -> Option<usize> {
    let mut index = 0;
    while index < raw.len() {
        let arg = raw[index].as_str();
        if arg == "--" {
            return None;
        }
        let takes_value = if let Some(long) = arg.strip_prefix("--") {
            !long.contains('=') && find_opt(None, long).is_some_and(|opt| opt.takes_value)
        } else if let Some(short) = arg.strip_prefix('-').filter(|rest| !rest.is_empty()) {
            let mut chars = short.chars();
            let first = chars.next();
            chars.as_str().is_empty()
                && first
                    .and_then(|short| find_short(None, short))
                    .is_some_and(|opt| opt.takes_value)
        } else {
            return Some(index);
        };
        index += if takes_value { 2 } else { 1 };
    }
    None
}

/// Parse `raw` (the arguments after the program name). `hook-guard` is not parsed here: its
/// arguments are forwarded verbatim (see [`sgp_entry`]).
pub(super) fn parse(raw: &[String]) -> Result<Parsed> {
    let command_at = command_index(raw);
    let command = match command_at {
        // `sgp help [<command>]` is `sgp --help`.
        Some(at) if raw[at] == "help" => {
            return Ok(Parsed {
                command: "help",
                ..Parsed::default()
            });
        }
        Some(at) => {
            let name = match raw[at].as_str() {
                "ls" => "list",
                "validate" => "preview",
                name => name,
            };
            let found = COMMANDS
                .iter()
                .find(|command| command.name == name)
                .ok_or_else(|| usage(suggest::unknown_command(name)))?;
            Some(found)
        }
        None => None,
    };
    let mut parsed = Parsed {
        command: command.map_or("help", |command| command.name),
        ..Parsed::default()
    };
    let mut args = raw
        .iter()
        .enumerate()
        .filter(|(index, _)| Some(*index) != command_at)
        .peekable();
    let context = command.map_or_else(|| "sgp".to_string(), |c| format!("sgp {}", c.name));
    while let Some((index, arg)) = args.next() {
        if arg == "--" {
            let rest: Vec<String> = args.by_ref().map(|(_, arg)| arg.clone()).collect();
            if command.is_some_and(|command| command.passthrough) {
                parsed.passthrough = Some(rest);
            } else {
                parsed.positional.extend(rest);
            }
            break;
        }
        let lookup_cmd = if command_at.is_some_and(|at| index < at) {
            None
        } else {
            command
        };
        let (opt, inline, spelled) = if let Some(long) = arg.strip_prefix("--") {
            let (name, inline) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value.to_string())),
                None => (long, None),
            };
            // Resolve `sgp run --json` as the global boolean output flag when it precedes another
            // option, repeats after `--json <pipeline>`, or has no following value.
            let run_global_json = lookup_cmd.is_some_and(|c| c.name == "run")
                && name == "json"
                && inline.is_none()
                && (parsed.values.contains_key("json")
                    || args.peek().is_none_or(|(_, next)| {
                        next.strip_prefix("--")
                            .and_then(|rest| {
                                rest.split_once('=').map_or(Some(rest), |(n, _)| Some(n))
                            })
                            .is_some_and(|opt_name| {
                                find_opt(None, opt_name).is_some()
                                    || find_opt(lookup_cmd, opt_name).is_some()
                            })
                            || (next.starts_with('-')
                                && !next.starts_with("--")
                                && next.chars().nth(1).is_some_and(|ch| {
                                    find_short(None, ch).is_some()
                                        || find_short(lookup_cmd, ch).is_some()
                                }))
                    }));
            let opt = if run_global_json {
                find_opt(None, "json")
            } else {
                find_opt(lookup_cmd, name)
            }
            .ok_or_else(|| {
                usage(suggest::unknown_long_option(
                    name,
                    lookup_cmd.map(|c| c.name),
                    &context,
                ))
            })?;
            (opt, inline, format!("--{name}"))
        } else if let Some(short) = arg.strip_prefix('-').filter(|rest| !rest.is_empty()) {
            let mut chars = short.chars();
            let letter = chars.next().unwrap_or('-');
            let opt = find_short(lookup_cmd, letter).ok_or_else(|| {
                usage(suggest::unknown_short_option(
                    letter,
                    lookup_cmd.map(|c| c.name),
                    &context,
                ))
            })?;
            let attached = chars.as_str();
            let inline = (!attached.is_empty())
                .then(|| attached.strip_prefix('=').unwrap_or(attached).to_string());
            (opt, inline, format!("-{letter}"))
        } else {
            parsed.positional.push(arg.clone());
            continue;
        };
        if opt.takes_value {
            // The next argument is the value even when it starts with a dash.
            let value = match inline {
                Some(value) => value,
                None => args
                    .next()
                    .map(|(_, value)| value.clone())
                    .ok_or_else(|| usage(format!("{spelled} needs a value")))?,
            };
            let values = parsed.values.entry(opt.long).or_default();
            if !values.is_empty() && !opt.repeatable {
                return Err(usage(format!("{spelled} given more than once")));
            }
            values.push(value);
        } else if inline.is_some() {
            return Err(usage(format!("{spelled} takes no value")));
        } else {
            parsed.flags.insert(opt.long);
        }
    }
    if let Some(command) = command {
        let count = parsed.positional.len();
        if count < command.min_positional {
            return Err(usage(format!("`{context}` is missing an argument")));
        }
        if count > command.max_positional {
            let extra = &parsed.positional[command.max_positional];
            return Err(usage(format!(
                "unexpected argument `{extra}` for `{context}`"
            )));
        }
    }
    if parsed.command == "list"
        && let Some(prefix) = parsed.positional.pop()
    {
        if parsed.value("prefix").is_some() {
            return Err(usage("use a positional prefix or --prefix, not both"));
        }
        parsed.values.insert("prefix", vec![prefix]);
    }
    Ok(parsed)
}

/// The global options of one invocation.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Global {
    pub(super) json: bool,
    pub(super) no_tx: bool,
    pub(super) tx: Option<u64>,
    pub(super) ref_name: Option<String>,
    pub(super) repo: Option<String>,
    pub(super) server: Option<String>,
    pub(super) token: Option<String>,
    pub(super) token_file: Option<String>,
    pub(super) session: Option<String>,
}

impl Global {
    pub(super) fn from_parsed(parsed: &Parsed) -> Result<Self> {
        let tx = parsed
            .value("tx")
            .map(|id| {
                id.parse::<u64>()
                    .map_err(|_| usage(format!("--tx must be a transaction number, not `{id}`")))
            })
            .transpose()?;
        if tx.is_some() && parsed.flag("no-tx") {
            return Err(usage("choose one of --tx and --no-tx"));
        }
        if parsed.value("token").is_some() && parsed.value("token-file").is_some() {
            return Err(usage("choose one of --token and --token-file"));
        }
        let owned = |name: &str| parsed.value(name).map(str::to_string);
        Ok(Self {
            // `sgp run --json <pipeline>` takes a value: raw output is implied there.
            json: parsed.flag("json") || parsed.command == "run",
            no_tx: parsed.flag("no-tx"),
            tx,
            ref_name: owned("ref"),
            repo: owned("repo"),
            server: owned("server"),
            token: owned("token"),
            token_file: owned("token-file"),
            session: owned("session"),
        })
    }
}

const REPLACE_OPTS: &[Opt] = &[
    Opt::flag("preserve-case"),
    PREFIX,
    Opt::value("exclude").repeatable(),
    Opt::flag("dry-run"),
    Opt::value("limit").short('n'),
    Opt::flag("validate"),
];

const BRANCH_OPTS: &[Opt] = &[Opt::value("from"), Opt::value("reason")];

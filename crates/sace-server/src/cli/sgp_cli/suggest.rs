//! "Did you mean" hints for unknown `sgp` commands, `sgp tx` actions and options.
//!
//! Agents coming from Git guess `sgp status`, `sgp log`, `sgp show` or `sgp diff --stat`. A static
//! alias table maps those Git habits to the real `sgp` command (every target is checked against
//! the parser's command table in tests), and a small Damerau-Levenshtein distance suggests the
//! closest real command or option for plain typos (`sgp raed` → `sgp read`).

use super::args::{command_names, option_names};

/// A Git-style word mapped to the real `sgp` way of doing it.
#[derive(Debug, Clone, Copy)]
pub(super) struct CommandAlias {
    /// The word typed after `sgp` (e.g. `status`).
    pub(super) from: &'static str,
    /// The real `sgp` invocation to suggest; `None` when only the note applies.
    pub(super) suggest: Option<&'static str>,
    /// Why, in a few words.
    pub(super) note: &'static str,
}

const fn alias(
    from: &'static str,
    suggest: Option<&'static str>,
    note: &'static str,
) -> CommandAlias {
    CommandAlias {
        from,
        suggest,
        note,
    }
}

/// Git habits and their real `sgp` equivalents.
pub(super) const COMMAND_ALIASES: &[CommandAlias] = &[
    alias(
        "status",
        Some("sgp diff"),
        "git-style `status`: `sgp diff` shows the staged changes, `sgp tx status` the open transaction",
    ),
    alias(
        "st",
        Some("sgp diff"),
        "git-style `status`: `sgp diff` shows the staged changes, `sgp tx status` the open transaction",
    ),
    alias(
        "show",
        Some("sgp read <target>"),
        "prints a file or symbol; `sgp diff <commit>` shows a landed commit",
    ),
    alias("cat", Some("sgp read <target>"), "prints a file or symbol"),
    alias("view", Some("sgp read <target>"), "prints a file or symbol"),
    alias(
        "log",
        None,
        "sgp has no commit log; `sgp diff <from>..<to>` or `sgp diff <commit>` shows landed changes",
    ),
    alias(
        "history",
        None,
        "sgp has no commit log; `sgp diff <from>..<to>` or `sgp diff <commit>` shows landed changes",
    ),
    alias(
        "add",
        Some("sgp diff"),
        "there is no add step: `sgp edit` / `sgp write-file` stage automatically; `sgp diff` reviews them",
    ),
    alias(
        "stage",
        Some("sgp diff"),
        "there is no add step: `sgp edit` / `sgp write-file` stage automatically; `sgp diff` reviews them",
    ),
    alias("mv", Some("sgp move <from> <to>"), "moves symbols or files"),
    alias(
        "rm",
        Some("sgp delete-file <path>"),
        "deletes a whole file; delete one symbol with a `delete` step through `sgp run`",
    ),
    alias("ls", Some("sgp list"), "lists files"),
    alias(
        "ls-files",
        Some("sgp list --paths-only"),
        "lists file paths",
    ),
    alias("find", Some("sgp search <query>"), "finds symbols by name"),
    alias(
        "refs",
        Some("sgp callers <target>"),
        "shows who references a symbol",
    ),
    alias(
        "references",
        Some("sgp callers <target>"),
        "shows who references a symbol",
    ),
    alias(
        "usages",
        Some("sgp callers <target>"),
        "shows who references a symbol",
    ),
    alias("push", Some("sgp pr"), "cuts clean PRs off `main`"),
    alias(
        "export",
        Some("sgp pr --export-only --out <dir>"),
        "exports a branch to Git",
    ),
    alias(
        "checkout",
        None,
        "the global `--ref <branch>` option targets another SACE ref, e.g. `sgp --ref <branch> diff`",
    ),
    alias(
        "switch",
        None,
        "the global `--ref <branch>` option targets another SACE ref, e.g. `sgp --ref <branch> diff`",
    ),
    alias(
        "branch",
        None,
        "the global `--ref <branch>` option targets another SACE ref, e.g. `sgp --ref <branch> diff`",
    ),
    alias(
        "reset",
        None,
        "there is no unstage; `sgp tx abort` discards the WHOLE staged transaction (irreversible)",
    ),
    alias(
        "restore",
        None,
        "there is no per-file restore; re-`sgp edit` the content, or `sgp tx abort` discards the WHOLE staged transaction",
    ),
    alias(
        "stash",
        None,
        "no stash needed: the staged transaction persists on the server; `sgp tx export <id> --out <dir>` saves a copy",
    ),
    alias(
        "abort",
        Some("sgp tx abort"),
        "discards the staged transaction",
    ),
    alias(
        "rebase",
        Some("sgp tx rebase"),
        "rebases the staged transaction",
    ),
    alias(
        "build",
        Some("sgp test -- <cmd>..."),
        "runs any build or check command against the staged transaction",
    ),
    alias(
        "check",
        Some("sgp test -- <cmd>..."),
        "runs any build or check command against the staged transaction",
    ),
];

/// Actions `sgp tx` accepts (handled in `plan` and `tx_admin`).
pub(super) const TX_ACTIONS: &[&str] = &[
    "status", "list", "show", "diff", "adopt", "export", "abort", "rebase",
];

/// Diff-only Git flags that have no `sgp diff` equivalent.
const DIFF_GIT_FLAGS: &[&str] = &["stat", "name-only", "name-status", "numstat", "shortstat"];

/// The optimal-string-alignment (restricted Damerau-Levenshtein) distance: insertions,
/// deletions, substitutions and adjacent transpositions each cost one.
pub(super) fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let width = b.len() + 1;
    let mut rows = vec![0usize; (a.len() + 1) * width];
    for (j, cell) in rows.iter_mut().enumerate().take(width) {
        *cell = j;
    }
    for i in 1..=a.len() {
        rows[i * width] = i;
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (rows[(i - 1) * width + j] + 1)
                .min(rows[i * width + j - 1] + 1)
                .min(rows[(i - 1) * width + j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(rows[(i - 2) * width + j - 2] + 1);
            }
            rows[i * width + j] = best;
        }
    }
    rows[a.len() * width + b.len()]
}

/// How many edits a typo of `word` may contain: none under three characters (so `ls` never
/// becomes `tx`), one up to five, two beyond.
fn max_distance(word: &str) -> usize {
    match word.chars().count() {
        0..=2 => 0,
        3..=5 => 1,
        _ => 2,
    }
}

/// The candidate closest to `word` within [`max_distance`], else the only candidate `word` is a
/// prefix of (at least three characters). Ties keep the first candidate.
pub(super) fn closest<'a>(word: &str, candidates: &[&'a str]) -> Option<&'a str> {
    let limit = max_distance(word);
    let nearest = candidates
        .iter()
        .map(|candidate| (edit_distance(word, candidate), *candidate))
        .filter(|(distance, _)| *distance <= limit)
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, candidate)| candidate);
    if nearest.is_some() || word.chars().count() < 3 {
        return nearest;
    }
    let mut prefixed = candidates
        .iter()
        .filter(|candidate| candidate.starts_with(word));
    match (prefixed.next(), prefixed.next()) {
        (Some(only), None) => Some(*only),
        _ => None,
    }
}

/// "unknown command" for `name`, plus the Git alias or closest real command when there is one.
pub(super) fn unknown_command(name: &str) -> String {
    if let Some(alias) = COMMAND_ALIASES.iter().find(|alias| alias.from == name) {
        return match alias.suggest {
            Some(target) => {
                format!(
                    "unknown command `{name}`. Did you mean `{target}`? ({})",
                    alias.note
                )
            }
            None => format!("unknown command `{name}`: {}", alias.note),
        };
    }
    let names = command_names();
    match closest(name, &names) {
        Some(found) => format!("unknown command `{name}`. Did you mean `sgp {found}`?"),
        None => format!("unknown command `{name}`"),
    }
}

/// `sgp tx <action>` with an unknown action, plus the closest real action.
pub(super) fn unknown_tx_action(action: &str) -> String {
    let base = format!(
        "`sgp tx` takes status, list, show, diff, adopt, export, abort or rebase, not `{action}`"
    );
    match closest(action, TX_ACTIONS) {
        Some(found) => format!("{base}. Did you mean `sgp tx {found}`?"),
        None => base,
    }
}

/// "unknown option" for `--name` in `context`, plus a Git-flag note or the closest real option of
/// `command` (`None` before the subcommand: global options only).
pub(super) fn unknown_long_option(name: &str, command: Option<&str>, context: &str) -> String {
    let base = format!("unknown option --{name} for `{context}`");
    let options = option_names(command);
    let listed = || {
        options
            .iter()
            .filter(|option| !matches!(**option, "help" | "json"))
            .map(|option| format!("--{option}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    match (command, name) {
        (Some("diff"), flag) if DIFF_GIT_FLAGS.contains(&flag) => {
            return format!(
                "{base}: `sgp diff` has no --{flag} summary; it prints the unified diff of the \
                 staged transaction and accepts {}",
                listed()
            );
        }
        (Some("diff"), "cached" | "staged") => {
            return format!("{base}: plain `sgp diff` already shows the staged transaction");
        }
        (Some("commit"), "all" | "amend") => {
            return format!(
                "{base}: edits are staged automatically; run `sgp commit -m <msg>` to land them"
            );
        }
        (Some(other), "branch") if !matches!(other, "pr" | "export-git") => {
            return format!("{base}. Did you mean `--ref <branch>`?");
        }
        _ => {}
    }
    match closest(name, &options) {
        Some(found) => format!("{base}. Did you mean `--{found}`?"),
        None => base,
    }
}

/// "unknown option" for `-x` in `context`, plus a Git-flag note where one applies.
pub(super) fn unknown_short_option(letter: char, command: Option<&str>, context: &str) -> String {
    let base = format!("unknown option -{letter} for `{context}`");
    match (command, letter) {
        (Some("commit"), 'a') => format!(
            "{base}: edits are staged automatically; run `sgp commit -m <msg>` to land them"
        ),
        _ => base,
    }
}

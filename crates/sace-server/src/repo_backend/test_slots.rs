//! Cargo / shell command classification for [`super::TestSlotPool`].

use sace_sgp::test_runner::RunTestsCall;
use serde_json::Value;

/// Shells whose `-c` / `/C` / `-Command` argument is a script of further commands.
const SHELL_PROGRAMS: [&str; 9] = [
    "sh",
    "bash",
    "dash",
    "zsh",
    "ksh",
    "fish",
    "cmd",
    "powershell",
    "pwsh",
];

/// Programs that run one of their own arguments as the next command (`env K=V cargo`,
/// `xargs -n1 cargo`, `timeout 60 cargo`, `command -v cargo`).
const COMMAND_WRAPPERS: [&str; 11] = [
    "env", "xargs", "nice", "nohup", "time", "timeout", "command", "exec", "stdbuf", "ionice",
    "sudo",
];

/// Shell keywords that may precede a command word.
const SHELL_KEYWORDS: [&str; 9] = [
    "if", "then", "else", "elif", "do", "while", "until", "!", "{",
];

/// A program word's file name without directory or `.exe` (`/usr/bin/cargo.exe` -> `cargo`).
fn program_name(word: &str) -> &str {
    let file = word.rsplit(['/', '\\']).next().unwrap_or(word);
    file.strip_suffix(".exe").unwrap_or(file)
}

/// `cargo`, `rustc`, `rustup` or a `cargo-<subcommand>` binary.
fn is_cargo_program(word: &str) -> bool {
    let name = program_name(word);
    matches!(name, "cargo" | "rustc" | "rustup") || name.starts_with("cargo-")
}

/// `NAME=value` shell assignment prefix.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

/// `true` when the command line `words` (program first) runs Cargo: the program itself, the
/// command a wrapper runs, or a command of a shell's `-c` script ([`shell_commands`]). Only
/// command positions count: a `cargo` argument of `pytest` or `echo` is not a Cargo run.
fn runs_cargo(words: &[&str]) -> bool {
    let start = words
        .iter()
        .position(|word| !is_assignment(word) && !SHELL_KEYWORDS.contains(word));
    let Some((program, rest)) = start.and_then(|i| words.get(i..)?.split_first()) else {
        return false;
    };
    let name = program_name(program);
    if is_cargo_program(name) {
        return true;
    }
    if SHELL_PROGRAMS.contains(&name.to_ascii_lowercase().as_str()) {
        return rest
            .iter()
            .skip_while(|word| {
                !matches!(
                    word.to_ascii_lowercase().as_str(),
                    "-c" | "-lc" | "-ec" | "-xc" | "/c" | "/k" | "-command"
                )
            })
            .nth(1)
            .is_some_and(|script| {
                shell_commands(script).iter().any(|command| {
                    let words: Vec<&str> = command.iter().map(String::as_str).collect();
                    runs_cargo(&words)
                })
            });
    }
    // A wrapper runs the command starting at one of its later arguments (after its own options
    // and their values): any such suffix that runs Cargo counts.
    COMMAND_WRAPPERS.contains(&name)
        && (0..rest.len()).any(|i| rest.get(i..).is_some_and(runs_cargo))
}

/// The simple commands of a shell script, each as its words (quotes removed). Commands end at
/// `;`, `&`, `|`, newlines, parentheses, braces, backticks and `$(`, so `cd x && cargo test`,
/// `(cargo build)|tail` and `X=$(cargo metadata)` each expose `cargo` in command position.
fn shell_commands(script: &str) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    let mut command: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut chars = script.chars().peekable();
    let end_word = |word: &mut String, command: &mut Vec<String>| {
        if !word.is_empty() {
            command.push(std::mem::take(word));
        }
    };
    while let Some(c) = chars.next() {
        if let Some(open) = quote {
            if c == open {
                quote = None;
            } else {
                word.push(c);
            }
            continue;
        }
        match c {
            '\'' | '"' => quote = Some(c),
            '$' if chars.peek() == Some(&'(') => {
                chars.next();
                end_word(&mut word, &mut command);
                commands.push(std::mem::take(&mut command));
            }
            ';' | '&' | '|' | '\n' | '(' | ')' | '{' | '}' | '`' => {
                end_word(&mut word, &mut command);
                commands.push(std::mem::take(&mut command));
            }
            c if c.is_whitespace() => end_word(&mut word, &mut command),
            c => word.push(c),
        }
    }
    end_word(&mut word, &mut command);
    commands.push(command);
    commands.retain(|command| !command.is_empty());
    commands
}

/// `true` when a `run_tests` call (its SGP `command` / `args`) is a Cargo / Rust build: the
/// command itself is `cargo` / `rustc` / `rustup`, or a word of any argument names one, which
/// covers shell wrappers (`sh -c "cd x && cargo test"`), `env K=V cargo ...` and `xargs cargo`.
/// Deliberately biased toward Cargo: a false positive only waits for a Cargo slot. Wrappers that
/// hide their cargo call (`make test`, `npm run test`) count as non-Cargo runs and keep the
/// shared default target dir.
pub(super) fn is_cargo_run(args: &Value) -> bool {
    fn strings(value: Option<&Value>) -> Vec<&str> {
        value
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect()
    }
    let mut single: Vec<&str> = args
        .get("command")
        .and_then(Value::as_str)
        .into_iter()
        .collect();
    single.extend(strings(args.get("args")));
    let compound = args
        .get("commands")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|command| runs_cargo(&strings(Some(command))));
    // `sgp`'s unresolved suite falls back to `cargo test ...` (`sgp::cargo_suite_fallback`).
    let cargo_suite = args.get("sgp_cargo_suite_fallback") == Some(&Value::Bool(true))
        && args
            .get("suite")
            .and_then(Value::as_str)
            .and_then(sace_sgp::sgp::cargo_suite_fallback)
            .is_some_and(|words| runs_cargo(&words));
    runs_cargo(&single) || compound || cargo_suite
}

/// [`runs_cargo`] over a planned run's command words (one command, or a compound batch).
pub(super) fn planned_run_is_cargo(pending: &RunTestsCall) -> bool {
    runs_cargo(&pending.command_words().collect::<Vec<_>>())
}

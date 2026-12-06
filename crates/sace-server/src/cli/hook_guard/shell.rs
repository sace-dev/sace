//! Shell command tokenizer, flag parser, and redirect/heredoc splitter for `sgp hook-guard`.

/// Maximum recursion depth when unwrapping nested shell wrappers (`sh -c`, `cmd /c`, `pwsh -c`).
pub(super) const MAX_WRAPPER_DEPTH: usize = 4;

/// Flags of `rg` / `grep` / `ag` that take a separate value argument.
pub(super) const SEARCH_VALUE_FLAGS: &[&str] = &[
    "-e",
    "-f",
    "-g",
    "-t",
    "-T",
    "-m",
    "-A",
    "-B",
    "-C",
    "-j",
    "-M",
    "--regexp",
    "--file",
    "--glob",
    "--iglob",
    "--type",
    "--type-not",
    "--max-count",
    "--context",
    "--after-context",
    "--before-context",
    "--max-depth",
    "--include",
    "--exclude",
    "--exclude-dir",
];

#[derive(Debug, Default)]
pub(super) struct ToolArgs<'a> {
    pub(super) positionals: Vec<&'a String>,
    pub(super) pattern_from_flag: bool,
}

impl<'a> ToolArgs<'a> {
    /// Path operands: every positional, or all but the leading pattern/script.
    pub(super) fn operands(&self, all: bool) -> &[&'a String] {
        if all {
            &self.positionals
        } else {
            self.positionals.get(1..).unwrap_or_default()
        }
    }
}

pub(super) fn parse_tool_args<'a>(
    args: &'a [String],
    value_flags: &[&str],
    pattern_flags: &[&str],
) -> ToolArgs<'a> {
    let mut parsed = ToolArgs::default();
    let mut args = args.iter();
    let mut options_done = false;
    while let Some(arg) = args.next() {
        if options_done || arg == "-" || !arg.starts_with('-') {
            parsed.positionals.push(arg);
            continue;
        }
        if arg == "--" {
            options_done = true;
            continue;
        }
        let name = arg.split_once('=').map_or(arg.as_str(), |(name, _)| name);
        let attached_short_value = !arg.starts_with("--") && arg.len() > 2;
        let flag = if attached_short_value {
            arg.get(..2).unwrap_or(arg)
        } else {
            name
        };
        if pattern_flags.contains(&flag) {
            parsed.pattern_from_flag = true;
        }
        if value_flags.contains(&flag) && !attached_short_value && !arg.contains('=') {
            args.next();
        }
    }
    parsed
}

/// Extracts the executable basename across POSIX (`/`) and Windows (`\`) paths, lowercases ASCII,
/// and strips common Windows executable extensions (`.exe`, `.cmd`, `.bat`, `.ps1`).
pub(super) fn program_name(word: &str) -> String {
    let base = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let lower = base.to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat", ".ps1"] {
        if let Some(stem) = lower.strip_suffix(ext)
            && !stem.is_empty()
        {
            return stem.to_string();
        }
    }
    lower
}

pub(super) fn is_device(path: &str) -> bool {
    path.starts_with("/dev/")
        || path.eq_ignore_ascii_case("nul")
        || path.eq_ignore_ascii_case(r"\\.\nul")
}

/// Drops leading `VAR=value` assignments, PowerShell's `&` call operator, and transparent
/// wrappers such as `env` or `sudo` (matched by normalized executable name).
// @sace-calls program_name
pub(super) fn strip_command_prefixes(words: &[String]) -> &[String] {
    let mut rest = words;
    while let Some((first, tail)) = rest.split_first() {
        let assignment = first
            .split_once('=')
            .is_some_and(|(name, _)| !name.is_empty() && !name.starts_with('-'));
        let call_operator = first == "&" && !tail.is_empty();
        let wrapper = matches!(
            program_name(first).as_str(),
            "env" | "sudo" | "time" | "nohup" | "command" | "exec" | "builtin" | "nice"
        );
        if assignment || call_operator || wrapper {
            rest = tail;
        } else {
            break;
        }
    }
    rest
}

/// Unwraps one layer of a shell wrapper invocation (`sh -c`, `bash -c`, `zsh -c`, `cmd /c`,
/// `cmd /k`, `powershell -Command`, `pwsh -c`, etc.) into inner segments and optional chdir.
// @sace-calls unwrap_posix_shell
// @sace-calls unwrap_cmd_shell
// @sace-calls unwrap_powershell
// @sace-calls split_command
pub(super) fn unwrap_shell_wrapper(prog: &str, args: &[String]) -> Option<UnwrappedShell> {
    match prog {
        "sh" | "bash" | "zsh" => unwrap_posix_shell(args).map(|cmd| UnwrappedShell {
            chdir: None,
            segments: split_command(cmd),
        }),
        "cmd" => unwrap_cmd_shell(args).map(|segments| UnwrappedShell {
            chdir: None,
            segments,
        }),
        "powershell" | "pwsh" => unwrap_powershell(args),
        _ => None,
    }
}

fn unwrap_posix_shell(args: &[String]) -> Option<&str> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-c" | "--command" => return iter.next().map(String::as_str),
            "-o" | "+o" => {
                iter.next();
            }
            "--" => return None,
            flag if flag.starts_with("--") => {}
            flag if flag.starts_with('-') && flag.len() > 1 => {
                let short = &flag[1..];
                if short.contains('c') && !short.contains('o') {
                    return iter.next().map(String::as_str);
                }
            }
            _ => return None,
        }
    }
    None
}

// @sace-calls segments_from_tail
// @sace-calls split_command
fn unwrap_cmd_shell(args: &[String]) -> Option<Vec<Segment>> {
    for (idx, arg) in args.iter().enumerate() {
        let lower = arg.to_ascii_lowercase();
        if lower == "/c" || lower == "/k" {
            return segments_from_tail(&args[idx + 1..]);
        }
        if let Some(rest) = arg.get(2..)
            && (lower.starts_with("/c") || lower.starts_with("/k"))
            && !rest.is_empty()
        {
            return Some(split_command(rest));
        }
        if !arg.starts_with('/') {
            return None;
        }
    }
    None
}

// @sace-calls segments_from_tail
// @sace-calls split_command
fn unwrap_powershell(args: &[String]) -> Option<UnwrappedShell> {
    let mut idx = 0;
    let mut chdir: Option<String> = None;
    while idx < args.len() {
        let arg = args[idx].as_str();
        let lower = arg.to_ascii_lowercase();
        let (flag, attached) = match arg.split_once([':', '=']) {
            Some((prefix, val)) => (prefix.to_ascii_lowercase(), Some(val)),
            None => (lower, None),
        };
        match flag.as_str() {
            "-c" | "-command" => {
                let segments = if let Some(inline) = attached {
                    (!inline.is_empty()).then(|| split_command(inline))?
                } else {
                    segments_from_tail(&args[idx + 1..])?
                };
                return Some(UnwrappedShell { chdir, segments });
            }
            "-workingdirectory" | "-wd" => {
                if let Some(inline) = attached {
                    if !inline.is_empty() {
                        chdir = Some(inline.to_string());
                    }
                    idx += 1;
                } else {
                    if let Some(dir) = args.get(idx + 1)
                        && !dir.is_empty()
                    {
                        chdir = Some(dir.clone());
                    }
                    idx += 2;
                }
            }
            "-executionpolicy" | "-ep" | "-windowstyle" | "-w" | "-inputformat" | "-if"
            | "-outputformat" | "-of" | "-configurationname" | "-settingsfile"
            | "-custompipename" | "-version" | "-v" => {
                idx += if attached.is_some() { 1 } else { 2 };
            }
            other if other.starts_with('-') => {
                idx += 1;
            }
            _ => return None,
        }
    }
    None
}

fn segments_from_tail(tail: &[String]) -> Option<Vec<Segment>> {
    match tail {
        [] => None,
        [single] => Some(split_command(single)),
        many => Some(vec![Segment {
            words: many.to_vec(),
            redirects: Vec::new(),
            piped: false,
        }]),
    }
}

/// Extracts the target directory from `cd`, `chdir`, `Set-Location`, or `sl`.
pub(super) fn extract_chdir_target<'a>(prog: &str, args: &'a [String]) -> Option<&'a str> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if matches!(prog, "set-location" | "sl") {
            let lower = arg.to_ascii_lowercase();
            if lower == "-path" || lower == "-literalpath" {
                return iter.next().map(String::as_str);
            }
            if let Some((_, val)) = arg.split_once([':', '='])
                && (lower.starts_with("-path") || lower.starts_with("-literalpath"))
            {
                return (!val.is_empty()).then_some(val);
            }
            if arg.starts_with('-') {
                continue;
            }
            return (arg != "-").then_some(arg.as_str());
        }
        if arg == "--" {
            return iter.next().map(String::as_str);
        }
        if arg.eq_ignore_ascii_case("/d") || arg == "-L" || arg == "-P" {
            continue;
        }
        return (arg != "-").then_some(arg.as_str());
    }
    None
}

/// One simple command of a shell line.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Segment {
    pub(super) words: Vec<String>,
    /// Output redirect targets (`>`, `>>`, `&>`).
    pub(super) redirects: Vec<String>,
    /// Standard input comes from a pipe.
    pub(super) piped: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WordRole {
    Argument,
    OutputTarget,
    InputSource,
}

#[derive(Debug, Default)]
struct Splitter {
    segments: Vec<Segment>,
    current: Segment,
    word: String,
    in_word: bool,
    role: Option<WordRole>,
    /// Here-document delimiters whose bodies start after the current line.
    heredocs: Vec<String>,
}

impl Splitter {
    fn finish_word(&mut self) {
        if !self.in_word {
            return;
        }
        let word = std::mem::take(&mut self.word);
        self.in_word = false;
        match self.role.take().unwrap_or(WordRole::Argument) {
            WordRole::Argument => self.current.words.push(word),
            WordRole::OutputTarget => self.current.redirects.push(word),
            WordRole::InputSource => {}
        }
    }

    fn finish_segment(&mut self, next_piped: bool) {
        self.finish_word();
        self.role = None;
        let segment = std::mem::take(&mut self.current);
        if !segment.words.is_empty() || !segment.redirects.is_empty() {
            self.segments.push(segment);
        }
        self.current.piped = next_piped;
    }
}

/// Splits a shell command line into simple commands with quote-aware words and redirects.
/// It is a heuristic for the guard, not a shell: expansions stay literal text.
// @sace-calls consume_heredocs
// @sace-calls consume_double_quoted
// @sace-calls consume_unquoted_backslash
// @sace-calls read_heredoc_delimiter
pub(super) fn split_command(command: &str) -> Vec<Segment> {
    let mut state = Splitter::default();
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\n' => {
                state.finish_segment(false);
                consume_heredocs(std::mem::take(&mut state.heredocs), &mut chars);
            }
            ';' => state.finish_segment(false),
            '|' => {
                let piped = !matches!(chars.peek(), Some('|'));
                if !piped {
                    chars.next();
                }
                state.finish_segment(piped);
            }
            '&' if chars.peek() == Some(&'>') => {
                chars.next();
                if chars.peek() == Some(&'>') {
                    chars.next();
                }
                state.finish_word();
                state.role = Some(WordRole::OutputTarget);
            }
            '&' if chars.peek() != Some(&'&')
                && !state.in_word
                && state.current.words.is_empty()
                && state.current.redirects.is_empty() =>
            {
                // PowerShell call operator (`& sgp.exe ...` or `& "C:\...\git.exe" ...`).
                state.current.words.push("&".to_string());
            }
            '&' => {
                if chars.peek() == Some(&'&') {
                    chars.next();
                }
                state.finish_segment(false);
            }
            '>' => {
                // A bare file-descriptor number before `>` is not an argument.
                if state.in_word && state.word.chars().all(|c| c.is_ascii_digit()) {
                    state.word.clear();
                    state.in_word = false;
                }
                state.finish_word();
                if matches!(chars.peek(), Some('>' | '|')) {
                    chars.next();
                }
                if chars.peek() == Some(&'&') {
                    // `>&2`: duplicates a descriptor, no file.
                    chars.next();
                    while chars
                        .peek()
                        .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '-')
                    {
                        chars.next();
                    }
                } else {
                    state.role = Some(WordRole::OutputTarget);
                }
            }
            '<' => {
                state.finish_word();
                state.role = Some(WordRole::InputSource);
                if chars.peek() == Some(&'<') {
                    chars.next();
                    if chars.peek() == Some(&'<') {
                        chars.next();
                    } else {
                        state.role = None;
                        if chars.peek() == Some(&'-') {
                            chars.next();
                        }
                        state.heredocs.push(read_heredoc_delimiter(&mut chars));
                    }
                }
            }
            '\'' => {
                state.in_word = true;
                for quoted in chars.by_ref() {
                    if quoted == '\'' {
                        break;
                    }
                    state.word.push(quoted);
                }
            }
            '"' => {
                state.in_word = true;
                consume_double_quoted(&mut state.word, &mut chars);
            }
            '\\' => consume_unquoted_backslash(&mut state, &mut chars),
            '#' if !state.in_word => {
                while chars.peek().is_some_and(|c| *c != '\n') {
                    chars.next();
                }
            }
            c if c.is_whitespace() => state.finish_word(),
            c => {
                state.in_word = true;
                state.word.push(c);
            }
        }
    }
    state.finish_segment(false);
    state.segments
}

/// Skips here-document bodies (often code piped to `sgp edit`), which are data rather than commands.
fn consume_heredocs(heredocs: Vec<String>, chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    for delimiter in heredocs {
        loop {
            let mut line = String::new();
            let mut ended = true;
            for c in chars.by_ref() {
                if c == '\n' {
                    ended = false;
                    break;
                }
                line.push(c);
            }
            if ended || line.trim() == delimiter {
                break;
            }
        }
    }
}

fn consume_double_quoted(word: &mut String, chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    let mut quote_start = true;
    while let Some(quoted) = chars.next() {
        match quoted {
            '"' => break,
            '\\' if quote_start && chars.peek() == Some(&'\\') => {
                chars.next();
                word.push_str(r"\\");
            }
            '\\' if matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) => {
                if let Some(escaped) = chars.next() {
                    word.push(escaped);
                }
            }
            other => word.push(other),
        }
        quote_start = false;
    }
}

fn consume_unquoted_backslash(
    state: &mut Splitter,
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
) {
    let at_word_start = !state.in_word;
    state.in_word = true;
    match chars.peek().copied() {
        Some('\n') => {
            chars.next();
        }
        Some('\\') if at_word_start => {
            // Preserve leading `\\` for Windows UNC and `\\?\` verbatim paths.
            chars.next();
            state.word.push_str(r"\\");
        }
        Some(c)
            if c.is_whitespace()
                || matches!(
                    c,
                    '\\' | '\'' | '"' | ';' | '|' | '&' | '<' | '>' | '(' | ')' | '$' | '`' | '#'
                ) =>
        {
            chars.next();
            state.word.push(c);
        }
        _ => state.word.push('\\'),
    }
}

/// Reads a here-document delimiter word, dropping its quotes.
fn read_heredoc_delimiter(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> String {
    while chars.peek().is_some_and(|c| *c == ' ' || *c == '\t') {
        chars.next();
    }
    let mut delimiter = String::new();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() || matches!(c, ';' | '|' | '&' | '<' | '>' | '(' | ')') {
            break;
        }
        chars.next();
        if !matches!(c, '\'' | '"' | '\\') {
            delimiter.push(c);
        }
    }
    delimiter
}

/// One unwrapped shell wrapper invocation (`sh -c`, `cmd /c`, `pwsh -WorkingDirectory ... -c`).
pub(super) struct UnwrappedShell {
    pub(super) chdir: Option<String>,
    pub(super) segments: Vec<Segment>,
}

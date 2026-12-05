//! Shell command tokenizer, flag parser, and redirect/heredoc splitter for `sgp hook-guard`.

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

pub(super) fn program_name(word: &str) -> &str {
    word.rsplit(['/', '\\']).next().unwrap_or(word)
}

pub(super) fn is_device(path: &str) -> bool {
    path.starts_with("/dev/") || path.eq_ignore_ascii_case("nul")
}

/// Drops leading `VAR=value` assignments and transparent wrappers such as `env` or `sudo`.
pub(super) fn strip_command_prefixes(words: &[String]) -> &[String] {
    let mut rest = words;
    while let Some((first, tail)) = rest.split_first() {
        let assignment = first
            .split_once('=')
            .is_some_and(|(name, _)| !name.is_empty() && !name.starts_with('-'));
        let wrapper = matches!(
            first.as_str(),
            "env" | "sudo" | "time" | "nohup" | "command" | "exec" | "builtin" | "nice"
        );
        if assignment || wrapper {
            rest = tail;
        } else {
            break;
        }
    }
    rest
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
pub(super) fn split_command(command: &str) -> Vec<Segment> {
    let mut state = Splitter::default();
    let mut chars = command.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\n' => {
                state.finish_segment(false);
                // Here-document bodies are data (often code piped to `sgp edit`), not commands.
                for delimiter in std::mem::take(&mut state.heredocs) {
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
                        // `<<<` here-string: the next word is the input.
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
                while let Some(quoted) = chars.next() {
                    match quoted {
                        '"' => break,
                        '\\' if matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) => {
                            if let Some(escaped) = chars.next() {
                                state.word.push(escaped);
                            }
                        }
                        other => state.word.push(other),
                    }
                }
            }
            '\\' => {
                state.in_word = true;
                if let Some(escaped) = chars.next()
                    && escaped != '\n'
                {
                    state.word.push(escaped);
                }
            }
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

//! Operational / infra files: `Dockerfile` (stages), `Makefile` (targets), shell scripts
//! (header + functions + top-level script chunks), `.env.example` (variables), `.gitignore`
//! (blank-line separated blocks) and `.editorconfig` (sections).
//!
//! Validation reports only real syntax errors of each tool (unknown Dockerfile instructions,
//! duplicate stage names, recipe lines indented with spaces, unterminated quotes / heredocs /
//! braces, malformed `KEY=VALUE` / `key = value` lines); it never invents style rules.
//!
//! [`script_calls`] finds the `npm` / `pnpm` / `yarn` package scripts a shell script (a GitHub
//! Actions `run:` step) invokes, tracking `cd`, `--prefix`, `-C` and `--cwd`.

use crate::part::{Issue, LineChunker, Part};
use std::collections::BTreeMap;

/// An operational / infra file format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Infra {
    Dockerfile,
    Makefile,
    Shell,
    Dotenv,
    Gitignore,
    Editorconfig,
}

/// Lexer context of a shell script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sh {
    /// `"..."`
    Double,
    /// `$( ... )` with its own parenthesis depth.
    Sub(u32),
    /// `${ ... }`
    Param,
    /// `` `...` ``
    Back,
    /// `$(( ... ))` / `(( ... ))` arithmetic with its own parenthesis depth (`<<` is a shift).
    Arith(u32),
}

impl Infra {
    /// Dockerfile instructions (case-insensitive).
    pub const DOCKER_INSTRUCTIONS: [&'static str; 18] = [
        "FROM",
        "RUN",
        "CMD",
        "LABEL",
        "MAINTAINER",
        "EXPOSE",
        "ENV",
        "ADD",
        "COPY",
        "ENTRYPOINT",
        "VOLUME",
        "USER",
        "WORKDIR",
        "ARG",
        "ONBUILD",
        "STOPSIGNAL",
        "HEALTHCHECK",
        "SHELL",
    ];

    /// Lossless partition plus every syntax issue of `text`.
    pub fn analyze(self, text: &str) -> (Vec<Part>, Vec<Issue>) {
        let mut chunker = LineChunker::new(text);
        let mut issues = Vec::new();
        let attach: fn(usize, &str) -> bool = match self {
            Self::Dockerfile => {
                Self::dockerfile(&mut chunker, &mut issues);
                |_, l| l.trim_start().starts_with('#')
            }
            Self::Makefile => {
                Self::makefile(&mut chunker, &mut issues);
                |_, l| l.trim_start().starts_with('#')
            }
            Self::Shell => {
                Self::shell(&mut chunker, &mut issues);
                |_, l| l.trim_start().starts_with('#') && !l.starts_with("#!")
            }
            Self::Dotenv => {
                Self::dotenv(&mut chunker, &mut issues);
                |_, l| l.trim_start().starts_with('#')
            }
            Self::Gitignore => {
                Self::gitignore(&mut chunker);
                |_, _| false
            }
            Self::Editorconfig => {
                Self::editorconfig(&mut chunker, &mut issues);
                |_, l| matches!(l.trim_start().as_bytes().first(), Some(b'#' | b';'))
            }
        };
        let mut parts = chunker.finish(attach);
        crate::part::dedupe_names(&mut parts);
        issues.sort_by_key(|i| i.offset);
        (parts, issues)
    }

    fn part(kind: &'static str, name: &str, value: &'static str) -> Part {
        Part::new(kind, name, value, 0, 0)
    }

    fn issue(
        c: &LineChunker<'_>,
        line: usize,
        col: usize,
        message: impl Into<String>,
        suggestion: &str,
    ) -> Issue {
        Issue::new(c.line_start(line) + col, message, suggestion)
    }

    /// Index of the last physical line of the logical line starting at `i` (`escape` + line
    /// break continues it; comment and blank lines inside a continuation are skipped).
    fn continued(lines: &LineChunker<'_>, i: usize, escape: char) -> usize {
        let mut k = i;
        while k + 1 < lines.line_count() && lines.line(k).trim_end().ends_with(escape) {
            k += 1;
            while k + 1 < lines.line_count()
                && (lines.line(k).trim().is_empty() || lines.line(k).trim_start().starts_with('#'))
            {
                k += 1;
            }
        }
        k
    }

    fn dockerfile(lines: &mut LineChunker<'_>, issues: &mut Vec<Issue>) {
        let mut escape = '\\';
        let mut i = 0;
        // Parser directives: leading `# key=value` comment lines.
        while i < lines.line_count() {
            let t = lines.line(i).trim();
            let Some(directive) = t.strip_prefix('#') else {
                break;
            };
            let Some((key, val)) = directive.split_once('=') else {
                break;
            };
            if key.trim().eq_ignore_ascii_case("escape") && val.trim() == "`" {
                escape = '`';
            }
            i += 1;
        }
        let mut stages: BTreeMap<String, usize> = BTreeMap::new();
        let mut index = 0usize;
        let mut seen_from = false;
        while i < lines.line_count() {
            let t = lines.line(i).trim_start();
            if t.is_empty() || t.starts_with('#') {
                i += 1;
                continue;
            }
            let col = lines.line(i).len() - t.len();
            let end = Self::continued(lines, i, escape);
            let word = t
                .split_whitespace()
                .next()
                .unwrap_or_default()
                .to_ascii_uppercase();
            if !Self::DOCKER_INSTRUCTIONS.contains(&word.as_str()) {
                issues.push(Self::issue(lines, i, col, format!("unknown Dockerfile instruction `{word}`"), "use FROM, RUN, COPY, ENV, ARG, ... (or continue the previous line with a trailing `\\`)"));
            } else if word == "FROM" {
                let args: Vec<&str> = t
                    .split_whitespace()
                    .skip(1)
                    .filter(|a| !a.starts_with("--"))
                    .collect();
                let name = match args.as_slice() {
                    [_image] => None,
                    [_image, kw, name] if kw.eq_ignore_ascii_case("as") => {
                        Some((*name).to_string())
                    }
                    _ => {
                        issues.push(Self::issue(
                            lines,
                            i,
                            col,
                            "invalid FROM: expected `FROM [--platform=...] image [AS name]`",
                            "fix the FROM line",
                        ));
                        None
                    }
                };
                let display = name.clone().unwrap_or_else(|| format!("stage{index}"));
                if let Some(n) = &name {
                    let key = n.to_ascii_lowercase();
                    if let Some(first) = stages.get(&key) {
                        issues.push(Issue::duplicate(
                            lines.line_start(i) + col,
                            *first,
                            format!("duplicate stage name `{n}`"),
                            "give every stage a unique `AS` name",
                        ));
                    } else {
                        stages.insert(key, lines.line_start(i) + col);
                    }
                }
                let mut p = Self::part("stage", &display, "stage");
                p.path = display;
                lines.anchor(i, p);
                seen_from = true;
                index += 1;
            } else if !seen_from && word != "ARG" {
                issues.push(Self::issue(
                    lines,
                    i,
                    col,
                    format!("`{word}` before the first FROM (only ARG may precede FROM)"),
                    "move it into a stage",
                ));
            }
            let logical: String = (i..=end)
                .map(|k| lines.line(k))
                .collect::<Vec<_>>()
                .join("\n");
            i = end + 1;
            if !matches!(word.as_str(), "RUN" | "COPY" | "ADD") {
                continue;
            }
            // Heredocs (`RUN <<EOF` ... `EOF`).
            for (word, strip) in Self::heredoc_tags(&logical) {
                let mut closed = false;
                while i < lines.line_count() {
                    let l = lines.line(i);
                    let l = if strip { l.trim_start_matches('\t') } else { l };
                    i += 1;
                    if l == word {
                        closed = true;
                        break;
                    }
                }
                if !closed {
                    issues.push(Self::issue(
                        lines,
                        end,
                        0,
                        format!("unterminated heredoc `<<{word}`"),
                        "end it with a line holding only the delimiter",
                    ));
                }
            }
        }
        if !seen_from
            && (0..lines.line_count()).any(|k| {
                !lines.line(k).trim().is_empty() && !lines.line(k).trim_start().starts_with('#')
            })
        {
            issues.push(Issue::new(
                0,
                "Dockerfile has no FROM instruction",
                "start a build stage with `FROM image`",
            ));
        }
    }

    /// `(delimiter, strip_tabs)` of every `<<WORD` / `<<-WORD` heredoc in `line` (not `<<<`).
    fn heredoc_tags(line: &str) -> Vec<(String, bool)> {
        let b = line.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        let mut quote: Option<u8> = None;
        while i + 1 < b.len() {
            match (quote, b[i]) {
                (Some(q), c) if c == q => quote = None,
                (None, b'\'' | b'"') => quote = Some(b[i]),
                (None, b'<')
                    if b[i + 1] == b'<'
                        && b.get(i + 2) != Some(&b'<')
                        && (i == 0 || b[i - 1] != b'<') =>
                {
                    let mut j = i + 2;
                    let strip = b.get(j) == Some(&b'-');
                    if strip {
                        j += 1;
                    }
                    while b.get(j) == Some(&b' ') {
                        j += 1;
                    }
                    let start = j;
                    while j < b.len()
                        && !matches!(b[j], b' ' | b'\t' | b';' | b'|' | b'&' | b'>' | b'<' | b')')
                    {
                        j += 1;
                    }
                    let word: String = line[start..j]
                        .chars()
                        .filter(|c| !matches!(c, '\'' | '"' | '\\'))
                        .collect();
                    if !word.is_empty()
                        && word.bytes().all(|c| {
                            c.is_ascii_alphanumeric() || c == b'_' || c == b'-' || c == b'.'
                        })
                    {
                        out.push((word, strip));
                    }
                    i = j;
                    continue;
                }
                _ => {}
            }
            i += 1;
        }
        out
    }

    fn makefile(lines: &mut LineChunker<'_>, issues: &mut Vec<Issue>) {
        let mut in_rule = false;
        let mut define_at: Option<usize> = None;
        let mut conds: Vec<usize> = Vec::new();
        let mut i = 0;
        while i < lines.line_count() {
            let raw = lines.line(i);
            let end = Self::continued(lines, i, '\\');
            if define_at.is_some() {
                if raw.trim_start().starts_with("endef") {
                    define_at = None;
                }
                i += 1;
                continue;
            }
            if raw.starts_with('\t') {
                if !in_rule && !raw.trim().is_empty() && !raw.trim_start().starts_with('#') {
                    issues.push(Self::issue(
                        lines,
                        i,
                        0,
                        "recipe commences before first target",
                        "put recipe lines (TAB-indented) under a `target:` line",
                    ));
                }
                i = end + 1;
                continue;
            }
            let t = raw.trim();
            if t.is_empty() || t.starts_with('#') {
                i += 1;
                continue;
            }
            let word = t.split_whitespace().next().unwrap_or_default();
            if word == "define" || t.starts_with("override define") {
                define_at = Some(i);
                i = end + 1;
                continue;
            }
            match word {
                "ifeq" | "ifneq" | "ifdef" | "ifndef" => {
                    conds.push(lines.line_start(i));
                    i = end + 1;
                    continue;
                }
                "endif" => {
                    if conds.pop().is_none() {
                        issues.push(Self::issue(
                            lines,
                            i,
                            0,
                            "`endif` without a matching `ifeq` / `ifdef`",
                            "remove it or add the conditional",
                        ));
                    }
                    i = end + 1;
                    continue;
                }
                "else" | "include" | "-include" | "sinclude" | "export" | "unexport" | "vpath"
                | "override" => {
                    i = end + 1;
                    continue;
                }
                _ => {}
            }
            // A top-level make function call (`$(error ...)`, `$(eval $(call ...))`).
            if t.starts_with("$(") || t.starts_with("${") {
                i = end + 1;
                continue;
            }
            let eq = t.find('=');
            let colon = t.find(':');
            let assignment = match (eq, colon) {
                (Some(_), None) => true,
                (Some(e), Some(k)) => {
                    e < k
                        || t[k..].starts_with(":=")
                        || t[k..].starts_with("::=")
                        || t[k..].starts_with(":::=")
                }
                _ => false,
            };
            if assignment {
                i = end + 1;
                continue;
            }
            if let Some(k) = colon {
                let targets = t[..k].trim().to_string();
                if conds.is_empty() {
                    let mut p = Self::part("target", &targets, "target");
                    p.path = targets;
                    lines.anchor(i, p);
                }
                in_rule = true;
                i = end + 1;
                continue;
            }
            let col = raw.len() - raw.trim_start().len();
            issues.push(Self::issue(
                lines,
                i,
                col,
                if raw.starts_with(' ') && in_rule {
                    "missing separator: recipe lines must start with a TAB, not spaces"
                } else {
                    "missing separator: expected `target: prerequisites`, `VAR = value` or a directive"
                },
                "indent recipe lines with one TAB character",
            ));
            i = end + 1;
        }
        if let Some(at) = define_at {
            issues.push(Self::issue(
                lines,
                at,
                0,
                "unterminated `define` (missing `endef`)",
                "close it with `endef`",
            ));
        }
        if let Some(at) = conds.first() {
            issues.push(Issue::new(
                *at,
                "unterminated conditional (missing `endif`)",
                "close it with `endif`",
            ));
        }
    }

    /// Name of the shell function a line defines (`name() {`, `name () {`, `function name {`).
    pub fn function_name(line: &str) -> Option<String> {
        let t = line.trim_start();
        let (rest, kw) = match t.strip_prefix("function") {
            Some(r) if r.starts_with([' ', '\t']) => (r.trim_start(), true),
            _ => (t, false),
        };
        let name_len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'.'))
            .count();
        if name_len == 0 || rest.as_bytes()[0].is_ascii_digit() {
            return None;
        }
        let name = &rest[..name_len];
        let after = rest[name_len..].trim_start();
        let after = match after.strip_prefix("()") {
            Some(a) => a.trim_start(),
            None if after.starts_with('(') => after
                .strip_prefix('(')?
                .trim_start()
                .strip_prefix(')')?
                .trim_start(),
            None if kw => after,
            None => return None,
        };
        (after.is_empty() || after.starts_with('{') || after.starts_with('#'))
            .then(|| name.to_string())
    }

    fn shell(lines: &mut LineChunker<'_>, issues: &mut Vec<Issue>) {
        let mut stack: Vec<(Sh, usize)> = Vec::new();
        let mut squote: Option<usize> = None;
        let mut depth: i64 = 0;
        let mut pending: Vec<(String, bool)> = Vec::new();
        let mut heredoc: Option<(String, bool, usize)> = None;
        let mut func: Option<(String, i64)> = None;
        let mut after_func = false;
        for i in 0..lines.line_count() {
            let line = lines.line(i);
            if let Some((word, strip, _)) = &heredoc {
                let l = if *strip {
                    line.trim_start_matches('\t')
                } else {
                    line
                };
                if l == word {
                    heredoc = None;
                }
                continue;
            }
            let top = stack.is_empty() && squote.is_none();
            if top && func.is_none() && depth == 0 {
                if let Some(name) = Self::function_name(line) {
                    let mut p = Self::part("function", &name, "function");
                    p.path.clone_from(&name);
                    lines.anchor(i, p);
                    func = Some((name, 0));
                    after_func = false;
                } else if after_func
                    && !line.trim().is_empty()
                    && !line.trim_start().starts_with('#')
                {
                    lines.anchor(i, Self::part("script", "(script)", "script"));
                    after_func = false;
                }
            }
            let b = line.as_bytes();
            let base = lines.line_start(i);
            let mut j = 0;
            while j < b.len() {
                let ch = b[j];
                if squote.is_some() {
                    if ch == b'\'' {
                        squote = None;
                    }
                    j += 1;
                    continue;
                }
                let ctx = stack.last().map(|(s, _)| *s);
                let word_start =
                    j == 0 || matches!(b[j - 1], b' ' | b'\t' | b';' | b'&' | b'|' | b'(');
                match (ctx, ch) {
                    (_, b'\\') => j += 1,
                    (Some(Sh::Arith(n)), b'(') => {
                        if let Some(top) = stack.last_mut() {
                            top.0 = Sh::Arith(n + 1);
                        }
                    }
                    (Some(Sh::Arith(0)), b')') => {
                        stack.pop();
                        if b.get(j + 1) == Some(&b')') {
                            j += 1;
                        }
                    }
                    (Some(Sh::Arith(n)), b')') => {
                        if let Some(top) = stack.last_mut() {
                            top.0 = Sh::Arith(n - 1);
                        }
                    }
                    (Some(Sh::Arith(_)), _) => {}
                    (_, b'$') if b.get(j + 1) == Some(&b'(') && b.get(j + 2) == Some(&b'(') => {
                        stack.push((Sh::Arith(0), base + j));
                        j += 2;
                    }
                    (None, b'(') if word_start && b.get(j + 1) == Some(&b'(') => {
                        stack.push((Sh::Arith(0), base + j));
                        j += 1;
                    }
                    (Some(Sh::Double), b'"') | (Some(Sh::Back), b'`') | (Some(Sh::Param), b'}') => {
                        stack.pop();
                    }
                    (_, b'$') if b.get(j + 1) == Some(&b'(') => {
                        stack.push((Sh::Sub(0), base + j));
                        j += 1;
                    }
                    (_, b'$') if b.get(j + 1) == Some(&b'{') => {
                        stack.push((Sh::Param, base + j));
                        j += 1;
                    }
                    (Some(Sh::Double), _) => {}
                    (_, b'`') => stack.push((Sh::Back, base + j)),
                    (Some(Sh::Back), _) => {}
                    (_, b'"') => stack.push((Sh::Double, base + j)),
                    (None | Some(Sh::Param | Sh::Sub(_)), b'\'') => squote = Some(base + j),
                    (None | Some(Sh::Sub(_)), b'#') if word_start => break,
                    (Some(Sh::Sub(n)), b'(') => {
                        if let Some(top) = stack.last_mut() {
                            top.0 = Sh::Sub(n + 1);
                        }
                    }
                    (Some(Sh::Sub(n)), b')') => {
                        if n == 0 {
                            stack.pop();
                        } else if let Some(top) = stack.last_mut() {
                            top.0 = Sh::Sub(n - 1);
                        }
                    }
                    (None | Some(Sh::Sub(_)), b'<') if b.get(j + 1) == Some(&b'<') => {
                        if b.get(j + 2) == Some(&b'<') {
                            j += 2;
                        } else {
                            pending.extend(Self::heredoc_tags(&line[j..]).into_iter().take(1));
                            j += 1;
                        }
                    }
                    (None, b'{')
                        if word_start && matches!(b.get(j + 1), None | Some(b' ' | b'\t')) =>
                    {
                        depth += 1;
                        if let Some(f) = func.as_mut() {
                            f.1 = 1;
                        }
                    }
                    (None, b'}')
                        if word_start
                            && matches!(
                                b.get(j + 1),
                                None | Some(b' ' | b'\t' | b';' | b')' | b'|' | b'&' | b'>' | b'<')
                            ) =>
                    {
                        depth -= 1;
                        if depth < 0 {
                            issues.push(Issue::new(
                                base + j,
                                "unmatched `}`",
                                "remove it or open the block with `{`",
                            ));
                            depth = 0;
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            if matches!(func, Some((_, 1))) && depth == 0 && stack.is_empty() && squote.is_none() {
                func = None;
                after_func = true;
            }
            if !pending.is_empty() {
                let (word, strip) = pending.remove(0);
                heredoc = Some((word, strip, i));
                pending.clear();
            }
        }
        if let Some((word, _, at)) = heredoc {
            issues.push(Self::issue(
                lines,
                at,
                0,
                format!("unterminated heredoc `<<{word}`"),
                "end it with a line holding only the delimiter",
            ));
        }
        if let Some(at) = squote {
            issues.push(Issue::new(
                at,
                "unterminated single quote",
                "close the string with `'`",
            ));
        }
        if let Some((kind, at)) = stack.first() {
            let what = match kind {
                Sh::Double => "double quote `\"`",
                Sh::Sub(_) => "command substitution `$(`",
                Sh::Param => "parameter expansion `${`",
                Sh::Back => "backtick command substitution",
                Sh::Arith(_) => "arithmetic expansion `$((`",
            };
            issues.push(Issue::new(*at, format!("unterminated {what}"), "close it"));
        }
        if depth > 0 {
            issues.push(Issue::new(
                lines.line_start(lines.line_count().saturating_sub(1)),
                "unclosed `{` block (missing `}`)",
                "close the function / group with `}`",
            ));
        }
    }

    fn dotenv(lines: &mut LineChunker<'_>, issues: &mut Vec<Issue>) {
        let mut i = 0;
        while i < lines.line_count() {
            let raw = lines.line(i);
            let t = raw.trim();
            if t.is_empty() || t.starts_with('#') {
                i += 1;
                continue;
            }
            let body = t.strip_prefix("export ").map_or(t, str::trim_start);
            let Some((key, value)) = body.split_once('=') else {
                issues.push(Self::issue(
                    lines,
                    i,
                    0,
                    "expected `KEY=value`",
                    "write one `KEY=value` assignment per line",
                ));
                i += 1;
                continue;
            };
            let key = key.trim_end();
            let valid = key
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.');
            if !valid {
                issues.push(Self::issue(
                    lines,
                    i,
                    0,
                    format!("invalid variable name `{key}`"),
                    "names use A-Z, a-z, 0-9 and `_`, and do not start with a digit",
                ));
            }
            let mut p = Self::part("key", key, "string");
            p.path = key.to_string();
            lines.anchor(i, p);
            let value = value.trim_start();
            let start = i;
            i += 1;
            if let Some(q @ ('"' | '\'')) = value.chars().next() {
                let closed_here = value[1..].contains(q);
                if !closed_here {
                    let mut closed = false;
                    while i < lines.line_count() {
                        let l = lines.line(i);
                        i += 1;
                        if l.contains(q) {
                            closed = true;
                            break;
                        }
                    }
                    if !closed {
                        issues.push(Self::issue(
                            lines,
                            start,
                            0,
                            format!("unterminated quoted value for `{key}`"),
                            "close the quote",
                        ));
                    }
                }
            }
        }
    }

    fn gitignore(lines: &mut LineChunker<'_>) {
        let mut prev_blank = true;
        for i in 0..lines.line_count() {
            let t = lines.line(i).trim();
            if t.is_empty() {
                prev_blank = true;
                continue;
            }
            if prev_blank {
                let name = t.strip_prefix('#').map_or(t, str::trim);
                let name = if name.is_empty() { "#" } else { name };
                lines.anchor(i, Self::part("section", name, "section"));
            }
            prev_blank = false;
        }
    }

    fn editorconfig(lines: &mut LineChunker<'_>, issues: &mut Vec<Issue>) {
        for i in 0..lines.line_count() {
            let t = lines.line(i).trim();
            if t.is_empty() || t.starts_with('#') || t.starts_with(';') {
                continue;
            }
            if t.starts_with('[') {
                if !t.ends_with(']') || t.len() < 3 {
                    issues.push(Self::issue(
                        lines,
                        i,
                        0,
                        "invalid section header (expected `[glob]`)",
                        "close the header with `]`",
                    ));
                }
                let mut p = Self::part("section", t, "section");
                p.path = t.to_string();
                lines.anchor(i, p);
                continue;
            }
            match t.split_once('=') {
                Some((k, _)) if !k.trim().is_empty() => {}
                _ => issues.push(Self::issue(
                    lines,
                    i,
                    0,
                    "expected `key = value` or a `[section]`",
                    "fix the line",
                )),
            }
        }
    }
}

/// One `npm` / `pnpm` / `yarn` package-script invocation in a shell script (`npm run build`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptCall {
    /// `npm`, `pnpm` or `yarn`.
    pub tool: &'static str,
    /// Script name (`npm test` -> `test`). For the `pnpm <name>` / `yarn <name>` shorthand it
    /// is only a script call when a `package.json` defines that script.
    pub script: String,
    /// Repository-relative directory the command runs in (`cd`, `--prefix`, `-C`, `--cwd`
    /// applied; `""` = root), or `None` when unknown (`cd "$DIR"`, `pnpm -r`, `--filter`).
    pub dir: Option<String>,
}

/// Every package-script invocation of shell `script` that starts in repository-relative
/// directory `start`, in order (`cd <dir>` between commands is tracked).
pub fn script_calls(script: &str, start: &str) -> Vec<ScriptCall> {
    let mut out = Vec::new();
    let mut cwd = join_dir("", start);
    for words in shell_commands(script) {
        let mut words = words.iter().map(String::as_str).skip_while(|w| {
            matches!(
                *w,
                "sudo" | "time" | "env" | "exec" | "command" | "then" | "do" | "else" | "!"
            ) || w.split_once('=').is_some_and(|(k, _)| {
                !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            })
        });
        let Some(tool) = words.next() else {
            continue;
        };
        let args: Vec<&str> = words.collect();
        let tool = match tool.rsplit('/').next().unwrap_or(tool) {
            "npm" => "npm",
            "pnpm" => "pnpm",
            "yarn" => "yarn",
            "cd" | "pushd" => {
                cwd = match (cwd, args.first()) {
                    (Some(base), Some(dir)) => join_dir(&base, dir),
                    _ => None,
                };
                continue;
            }
            _ => continue,
        };
        out.extend(package_call(tool, &args, cwd.as_deref()));
    }
    out
}

/// The package script that `tool args...` (run in `cwd`) invokes, if any.
fn package_call(tool: &'static str, args: &[&str], cwd: Option<&str>) -> Option<ScriptCall> {
    /// `pnpm` / `yarn` commands that are never a script shorthand.
    const BUILTINS: &str = "add audit autoclean bin cache check ci config constraints create \
        dedupe deploy dlx doctor env exec explain fetch generate-lock-entry global help i \
        import info init install install-test it licenses link list ln login logout ls node npm \
        outdated owner pack patch plugin policies prune publish rebuild remove rm root search \
        server set setup store tag unlink up update upgrade version why workspace";
    let mut dir = cwd.map(str::to_string);
    let mut positional: Vec<&str> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i];
        i += 1;
        if arg == "--" {
            break;
        }
        if !arg.starts_with('-') || arg == "-" {
            positional.push(arg);
            continue;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(f, v)| (f, Some(v)));
        let takes_value = matches!(
            (tool, flag),
            ("npm", "--prefix" | "-w" | "--workspace")
                | ("pnpm", "-C" | "--dir" | "--filter" | "-F")
                | ("yarn", "--cwd")
                | (_, "--loglevel" | "--registry" | "--cache" | "--userconfig")
        );
        let value = if takes_value && inline.is_none() {
            i += 1;
            args.get(i - 1).copied()
        } else {
            inline
        };
        match (tool, flag) {
            ("npm", "--prefix" | "-w" | "--workspace")
            | ("pnpm", "-C" | "--dir")
            | ("yarn", "--cwd") => {
                dir = match (dir, value) {
                    (Some(base), Some(v)) => join_dir(&base, v),
                    _ => None,
                };
            }
            ("pnpm", "-r" | "--recursive" | "--filter" | "-F")
            | ("npm", "--workspaces" | "-ws") => dir = None,
            _ => {}
        }
    }
    let (&sub, rest) = positional.split_first()?;
    let script = match (tool, sub) {
        (_, "run" | "run-script") | ("npm", "rum" | "urn") => *rest.first()?,
        ("npm" | "pnpm", "t" | "tst") => "test",
        (_, "test" | "start") | ("npm", "stop" | "restart") => sub,
        ("npm", _) => return None,
        (_, name) if BUILTINS.split_whitespace().any(|b| b == name) => return None,
        (_, name) => name,
    };
    (!script.contains(['$', '{', '}'])).then(|| ScriptCall {
        tool,
        script: script.to_string(),
        dir,
    })
}

/// Words of every simple command of shell `script`: split at line breaks, `;`, `&`, `|` and
/// parentheses outside quotes; quotes removed; comments and `\` line continuations dropped.
fn shell_commands(script: &str) -> Vec<Vec<String>> {
    let mut commands: Vec<Vec<String>> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word: Option<String> = None;
    let mut quote: Option<char> = None;
    let mut chars = script.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some('"'), '\\') => word.get_or_insert_default().extend(chars.next()),
            (Some(q), c) if c == q => quote = None,
            (None, '\\') => match chars.next() {
                Some('\n') | None => {}
                Some(n) => word.get_or_insert_default().push(n),
            },
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, '#') if word.is_none() => while chars.next_if(|n| *n != '\n').is_some() {},
            (None, ' ' | '\t' | '\r') => words.extend(word.take()),
            (None, '\n' | ';' | '&' | '|' | '(' | ')') => {
                words.extend(word.take());
                if !words.is_empty() {
                    commands.push(std::mem::take(&mut words));
                }
            }
            (_, c) => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    if !words.is_empty() {
        commands.push(words);
    }
    commands
}

/// Repository-relative directory `base` joined with `rel` and normalised (`a/./b/../c` ->
/// `a/c`, `""` = root); `None` when either is absolute, leaves the repository or holds a shell /
/// workflow expansion.
pub fn join_dir(base: &str, rel: &str) -> Option<String> {
    if [base, rel]
        .iter()
        .any(|p| p.starts_with(['/', '~']) || p.contains('$'))
    {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in base.split('/').chain(rel.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            part => parts.push(part),
        }
    }
    Some(parts.join("/"))
}

#[cfg(test)]
mod script_call_tests;

#[cfg(test)]
mod tests;

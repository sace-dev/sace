use super::MAX_NESTING;

/// Token kind of the HCL2 native-syntax lexer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokKind {
    Ident,
    Number,
    /// A complete quoted template `"..."` (its interpolations are lexed into [`Lexed::interps`]).
    Str,
    /// A complete heredoc `<<EOT ... EOT` (interpolations in [`Lexed::interps`]).
    Heredoc,
    Punct,
    Newline,
}

/// One token: `src[start..end]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tok {
    pub kind: TokKind,
    pub start: usize,
    pub end: usize,
}

/// A syntax error at byte offset `at`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxError {
    pub at: usize,
    pub message: String,
    pub suggestion: &'static str,
}

/// Lexer output: the top-level token stream, the token stream of every template interpolation /
/// directive (`${...}`, `%{...}`, nested ones included), and the first lexical error.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lexed {
    pub toks: Vec<Tok>,
    pub interps: Vec<Vec<Tok>>,
    pub errors: Vec<SyntaxError>,
}

struct Lexer<'a> {
    src: &'a str,
    b: &'a [u8],
    pos: usize,
    depth: usize,
    out: Lexed,
}

const PUNCT3: &[&str] = &["..."];
const PUNCT2: &[&str] = &["==", "!=", "<=", ">=", "&&", "||", "=>", "::"];
const PUNCT1: &[u8] = b"{}[]()=,.:?!+-*/%<>~";

impl Lexer<'_> {
    fn peek(&self, k: usize) -> Option<u8> {
        self.b.get(self.pos + k).copied()
    }

    fn fail(&mut self, at: usize, message: String, suggestion: &'static str) {
        if self.out.errors.is_empty() {
            self.out.errors.push(SyntaxError {
                at,
                message,
                suggestion,
            });
        }
    }

    fn failed(&self) -> bool {
        !self.out.errors.is_empty()
    }

    fn skip_line(&mut self) {
        while let Some(c) = self.peek(0) {
            if c == b'\n' {
                break;
            }
            self.pos += 1;
        }
    }

    fn block_comment(&mut self) {
        let start = self.pos;
        if let Some(i) = self.src.get(start + 2..).and_then(|rest| rest.find("*/")) {
            self.pos = start + 2 + i + 2;
        } else {
            self.pos = self.b.len();
            self.fail(
                start,
                "unterminated block comment: `/*` is never closed".into(),
                "close the comment with `*/`",
            );
        }
    }

    /// Lex tokens until `limit`, or (when `interp`) until the `}` closing the interpolation.
    /// Returns the tokens and whether the closing `}` was found.
    fn tokens(&mut self, interp: bool, limit: usize) -> (Vec<Tok>, bool) {
        let mut toks = Vec::new();
        let mut braces = 0usize;
        while self.pos < limit && !self.failed() {
            let s = self.pos;
            let Some(c) = self.peek(0) else { break };
            let push = |toks: &mut Vec<Tok>, kind, end| {
                toks.push(Tok {
                    kind,
                    start: s,
                    end,
                });
            };
            match c {
                b' ' | b'\t' | b'\r' => self.pos += 1,
                b'\n' => {
                    self.pos += 1;
                    push(&mut toks, TokKind::Newline, self.pos);
                }
                b'#' => self.skip_line(),
                b'/' if self.peek(1) == Some(b'/') => self.skip_line(),
                b'/' if self.peek(1) == Some(b'*') => self.block_comment(),
                b'"' => {
                    self.quoted();
                    push(&mut toks, TokKind::Str, self.pos);
                }
                b'<' if self.peek(1) == Some(b'<') => {
                    self.heredoc();
                    push(&mut toks, TokKind::Heredoc, self.pos);
                }
                b'{' => {
                    braces += 1;
                    self.pos += 1;
                    push(&mut toks, TokKind::Punct, self.pos);
                }
                b'}' if interp && braces == 0 => {
                    self.pos += 1;
                    return (toks, true);
                }
                b'}' => {
                    braces = braces.saturating_sub(1);
                    self.pos += 1;
                    push(&mut toks, TokKind::Punct, self.pos);
                }
                b'0'..=b'9' => {
                    self.number();
                    push(&mut toks, TokKind::Number, self.pos);
                }
                b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                    self.ident();
                    push(&mut toks, TokKind::Ident, self.pos);
                }
                _ if c >= 0x80 => {
                    let ch = self.src.get(s..).and_then(|r| r.chars().next());
                    match ch {
                        Some(ch) if ch.is_alphabetic() => {
                            self.ident();
                            push(&mut toks, TokKind::Ident, self.pos);
                        }
                        Some(ch) if ch.is_whitespace() => self.pos += ch.len_utf8(),
                        _ => {
                            self.fail(
                                s,
                                format!("unexpected character `{}`", ch.unwrap_or('?')),
                                "remove the character (HCL identifiers start with a letter or `_`)",
                            );
                        }
                    }
                }
                _ => {
                    if let Some(p) = self.punct() {
                        self.pos += p;
                        push(&mut toks, TokKind::Punct, self.pos);
                    } else {
                        let shown = self
                            .src
                            .get(s..)
                            .and_then(|r| r.chars().next())
                            .unwrap_or('?');
                        self.fail(
                            s,
                            format!("unexpected character `{shown}`"),
                            "remove it: HCL has no `;`, `@`, `$`, `&`, `|` or backtick tokens (use `&&` / `||`, and `${...}` only inside strings)",
                        );
                    }
                }
            }
        }
        (toks, false)
    }

    /// Length of the punctuation token at `pos`, if any.
    fn punct(&self) -> Option<usize> {
        let rest = self.src.get(self.pos..)?;
        if PUNCT3.iter().any(|p| rest.starts_with(p)) {
            return Some(3);
        }
        if PUNCT2.iter().any(|p| rest.starts_with(p)) {
            return Some(2);
        }
        self.peek(0).filter(|c| PUNCT1.contains(c)).map(|_| 1)
    }

    fn number(&mut self) {
        let digits = |lx: &mut Self| {
            while lx.peek(0).is_some_and(|c| c.is_ascii_digit()) {
                lx.pos += 1;
            }
        };
        digits(self);
        if self.peek(0) == Some(b'.') && self.peek(1).is_some_and(|c| c.is_ascii_digit()) {
            self.pos += 1;
            digits(self);
        }
        if matches!(self.peek(0), Some(b'e' | b'E')) {
            let sign = usize::from(matches!(self.peek(1), Some(b'+' | b'-')));
            if self.peek(1 + sign).is_some_and(|c| c.is_ascii_digit()) {
                self.pos += 1 + sign;
                digits(self);
            }
        }
    }

    fn ident(&mut self) {
        while let Some(ch) = self.src.get(self.pos..).and_then(|r| r.chars().next()) {
            if ch.is_alphanumeric() || ch == '_' || ch == '-' {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    /// Lex the interpolation / directive starting at `pos` (just after `${` / `%{`).
    fn interpolation(&mut self, opener_at: usize, limit: usize) {
        if self.depth >= MAX_NESTING {
            self.fail(
                opener_at,
                "template interpolations are nested too deeply".into(),
                "flatten the expression into locals",
            );
            return;
        }
        self.depth += 1;
        let (toks, closed) = self.tokens(true, limit);
        self.depth -= 1;
        self.out.interps.push(toks);
        if !closed {
            self.fail(
                opener_at,
                "template interpolation is never closed: missing `}`".into(),
                "close the `${...}` / `%{...}` sequence with `}`",
            );
        }
    }

    /// Scan template text from `pos` to `limit` (heredoc content), or to the closing `"` (quoted).
    fn template(&mut self, quoted: bool, limit: usize, start: usize) {
        while !self.failed() {
            let Some(c) = self.peek(0).filter(|_| self.pos < limit) else {
                if quoted {
                    self.fail(
                        start,
                        "unterminated string literal".into(),
                        "close the string with `\"` on the same line",
                    );
                }
                return;
            };
            match c {
                b'"' if quoted => {
                    self.pos += 1;
                    return;
                }
                b'\\' if quoted => self.pos += 2,
                b'\n' if quoted => {
                    self.fail(
                        start,
                        "unterminated string literal: a quoted string cannot span lines".into(),
                        "close the string with `\"` on the same line, or use a heredoc (`<<-EOT`)",
                    );
                    return;
                }
                b'$' | b'%' if self.peek(1) == Some(c) && self.peek(2) == Some(b'{') => {
                    self.pos += 3;
                }
                b'$' | b'%' if self.peek(1) == Some(b'{') => {
                    let at = self.pos;
                    self.pos += 2;
                    self.interpolation(at, limit);
                }
                _ => self.pos += 1,
            }
        }
    }

    fn quoted(&mut self) {
        let start = self.pos;
        self.pos += 1;
        self.template(true, self.b.len(), start);
    }

    fn heredoc(&mut self) {
        let start = self.pos;
        let mut p = start + 2;
        if self.b.get(p) == Some(&b'-') {
            p += 1;
        }
        let id_start = p;
        while self
            .b
            .get(p)
            .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'-')
        {
            p += 1;
        }
        let id = self.src.get(id_start..p).unwrap_or_default();
        if self.b.get(p) == Some(&b'\r') {
            p += 1;
        }
        if id.is_empty() || !id.as_bytes()[0].is_ascii_alphabetic() || self.b.get(p) != Some(&b'\n')
        {
            self.pos = p;
            self.fail(
                start,
                "malformed heredoc: expected `<<ID` or `<<-ID` followed by a newline".into(),
                "write the heredoc marker alone at the end of the line, e.g. `<<-EOT`",
            );
            return;
        }
        let content = p + 1;
        let mut line = content;
        let mut close = None;
        while line < self.b.len() {
            let end = self
                .src
                .get(line..)
                .and_then(|r| r.find('\n'))
                .map_or(self.b.len(), |i| line + i);
            if self.src.get(line..end).is_some_and(|l| l.trim() == id) {
                close = Some((line, end));
                break;
            }
            line = end + 1;
        }
        let Some((content_end, marker_end)) = close else {
            self.pos = self.b.len();
            self.fail(
                start,
                format!("heredoc `<<{id}` is never closed: no line holds only `{id}`"),
                "end the heredoc with a line containing only its marker",
            );
            return;
        };
        self.pos = content;
        self.template(false, content_end, start);
        self.pos = marker_end;
    }
}

/// Lex `src` (stops at the first lexical error).
pub fn lex(src: &str) -> Lexed {
    let mut lx = Lexer {
        src,
        b: src.as_bytes(),
        pos: 0,
        depth: 0,
        out: Lexed::default(),
    };
    let (toks, _) = lx.tokens(false, src.len());
    lx.out.toks = toks;
    lx.out
}

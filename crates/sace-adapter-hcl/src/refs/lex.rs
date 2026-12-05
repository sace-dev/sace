use super::{MAX_TEMPLATE_NESTING, is_ident_start};

// ─── Lexer ──────────────────────────────────────────────────────────────────────────────
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Tok {
    Ident(String),
    /// A quoted string without interpolations or directives (escapes `\"` / `\\` decoded).
    Lit(String),
    /// `(`, `[` or `{`.
    Open(u8),
    /// `)`, `]` or `}`.
    Close(u8),
    /// `${` or `%{`.
    InterpOpen,
    /// The `}` closing an interpolation or directive.
    InterpClose,
    Dot,
    Comma,
    /// `=` (not `==` or `=>`).
    Assign,
    Newline,
    /// Any other token (numbers, operators, template boundaries, ...).
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Token {
    pub(super) tok: Tok,
    pub(super) line: u32,
}

pub(super) fn lex(src: &str) -> Vec<Token> {
    let mut lexer = Lexer {
        src,
        bytes: src.as_bytes(),
        pos: 0,
        line: 1,
    };
    let mut out = Vec::new();
    lexer.expr(&mut out, false, 0);
    out
}

#[derive(Debug)]
struct Lexer<'s> {
    src: &'s str,
    bytes: &'s [u8],
    pos: usize,
    line: u32,
}

fn is_ident_continue(b: u8) -> bool {
    is_ident_start(b) || b.is_ascii_digit() || b == b'-'
}

impl Lexer<'_> {
    fn peek(&self, ahead: usize) -> Option<u8> {
        self.bytes.get(self.pos + ahead).copied()
    }

    fn push(&self, out: &mut Vec<Token>, tok: Tok) {
        out.push(Token {
            tok,
            line: self.line,
        });
    }

    fn newline(&mut self) {
        self.line = self.line.saturating_add(1);
    }

    /// Lexes expression tokens. With `interp`, stops before the unmatched `}` (or at `~}`)
    /// that closes the enclosing interpolation, leaving it for the caller.
    fn expr(&mut self, out: &mut Vec<Token>, interp: bool, nest: usize) {
        let mut depth = 0usize;
        while let Some(b) = self.peek(0) {
            match b {
                b'\n' => {
                    self.push(out, Tok::Newline);
                    self.newline();
                    self.pos += 1;
                }
                b' ' | b'\t' | b'\r' => self.pos += 1,
                b'#' => self.skip_line_comment(),
                b'/' if self.peek(1) == Some(b'/') => self.skip_line_comment(),
                b'/' if self.peek(1) == Some(b'*') => self.skip_block_comment(),
                b'"' => self.quoted(out, nest),
                b'<' if self.peek(1) == Some(b'<') && self.heredoc(out, nest) => {}
                b'{' | b'(' | b'[' => {
                    if b == b'{' {
                        depth += 1;
                    }
                    self.push(out, Tok::Open(b));
                    self.pos += 1;
                }
                b'}' if interp && depth == 0 => return,
                b'~' if interp && depth == 0 && self.peek(1) == Some(b'}') => {
                    self.pos += 1;
                    return;
                }
                b'}' | b')' | b']' => {
                    if b == b'}' {
                        depth = depth.saturating_sub(1);
                    }
                    self.push(out, Tok::Close(b));
                    self.pos += 1;
                }
                b'.' => {
                    if self.peek(1) == Some(b'.') && self.peek(2) == Some(b'.') {
                        self.push(out, Tok::Other);
                        self.pos += 3;
                    } else {
                        self.push(out, Tok::Dot);
                        self.pos += 1;
                    }
                }
                b',' => {
                    self.push(out, Tok::Comma);
                    self.pos += 1;
                }
                b'=' => {
                    if matches!(self.peek(1), Some(b'=' | b'>')) {
                        self.push(out, Tok::Other);
                        self.pos += 2;
                    } else {
                        self.push(out, Tok::Assign);
                        self.pos += 1;
                    }
                }
                b'!' | b'<' | b'>' if self.peek(1) == Some(b'=') => {
                    self.push(out, Tok::Other);
                    self.pos += 2;
                }
                _ if is_ident_start(b) => {
                    let start = self.pos;
                    while self.peek(0).is_some_and(is_ident_continue) {
                        self.pos += 1;
                    }
                    let text = self.src.get(start..self.pos).unwrap_or_default();
                    self.push(out, Tok::Ident(text.to_string()));
                }
                _ if b.is_ascii_digit() => {
                    self.number();
                    self.push(out, Tok::Other);
                }
                _ => {
                    self.push(out, Tok::Other);
                    self.pos += 1;
                }
            }
        }
    }

    fn number(&mut self) {
        while let Some(b) = self.peek(0) {
            let fraction = b == b'.' && self.peek(1).is_some_and(|n| n.is_ascii_digit());
            let exponent_sign = matches!(b, b'+' | b'-')
                && self.pos > 0
                && matches!(self.bytes.get(self.pos - 1), Some(b'e' | b'E'));
            if b.is_ascii_alphanumeric() || fraction || exponent_sign {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn skip_line_comment(&mut self) {
        while self.peek(0).is_some_and(|b| b != b'\n') {
            self.pos += 1;
        }
    }

    fn skip_block_comment(&mut self) {
        self.pos += 2;
        while let Some(b) = self.peek(0) {
            if b == b'*' && self.peek(1) == Some(b'/') {
                self.pos += 2;
                return;
            }
            if b == b'\n' {
                self.newline();
            }
            self.pos += 1;
        }
    }

    /// At `${` or `%{` (not escaped): lexes the interpolation / directive into `out`.
    fn interpolation(&mut self, out: &mut Vec<Token>, nest: usize) {
        self.push(out, Tok::InterpOpen);
        self.pos += 2;
        if self.peek(0) == Some(b'~') {
            self.pos += 1;
        }
        self.expr(out, true, nest + 1);
        if self.peek(0) == Some(b'}') {
            self.pos += 1;
        }
        self.push(out, Tok::InterpClose);
    }

    /// Whether the template text at the cursor starts an escape (`$${`, `%%{`) or an
    /// interpolation / directive (`${`, `%{`): `Some(true)` for an interpolation.
    fn template_marker(&self) -> Option<bool> {
        match (self.peek(0), self.peek(1), self.peek(2)) {
            (Some(b'$'), Some(b'$'), Some(b'{')) | (Some(b'%'), Some(b'%'), Some(b'{')) => {
                Some(false)
            }
            (Some(b'$' | b'%'), Some(b'{'), _) => Some(true),
            _ => None,
        }
    }

    /// At `"`: a plain string becomes one [`Tok::Lit`]; a template string becomes its
    /// interpolation tokens between two [`Tok::Other`] boundaries. Unterminated strings end
    /// at the line break.
    fn quoted(&mut self, out: &mut Vec<Token>, nest: usize) {
        let line = self.line;
        self.pos += 1;
        let mut text: Vec<u8> = Vec::new();
        let mut inner: Vec<Token> = Vec::new();
        while let Some(b) = self.peek(0) {
            match b {
                b'"' => {
                    self.pos += 1;
                    break;
                }
                b'\n' => break,
                b'\\' => {
                    if let Some(next) = self.peek(1).filter(|n| *n != b'\n') {
                        text.push(next);
                        self.pos += 2;
                    } else {
                        self.pos += 1;
                    }
                }
                _ => match self.template_marker() {
                    Some(true) if nest < MAX_TEMPLATE_NESTING => {
                        self.interpolation(&mut inner, nest);
                    }
                    Some(_) => {
                        text.extend_from_slice(
                            self.bytes
                                .get(self.pos + 1..self.pos + 3)
                                .unwrap_or_default(),
                        );
                        self.pos += 3;
                    }
                    None => {
                        text.push(b);
                        self.pos += 1;
                    }
                },
            }
        }
        if inner.is_empty() {
            out.push(Token {
                tok: Tok::Lit(String::from_utf8_lossy(&text).into_owned()),
                line,
            });
        } else {
            out.push(Token {
                tok: Tok::Other,
                line,
            });
            out.append(&mut inner);
            self.push(out, Tok::Other);
        }
    }

    /// At `<<`: lexes a heredoc (`<<EOT` / `<<-EOT`) template and returns `true`, or returns
    /// `false` (cursor unchanged) when no heredoc header follows.
    fn heredoc(&mut self, out: &mut Vec<Token>, nest: usize) -> bool {
        let mut cursor = self.pos + 2;
        if self.bytes.get(cursor) == Some(&b'-') {
            cursor += 1;
        }
        let marker_start = cursor;
        if !self.bytes.get(cursor).copied().is_some_and(is_ident_start) {
            return false;
        }
        while self
            .bytes
            .get(cursor)
            .copied()
            .is_some_and(is_ident_continue)
        {
            cursor += 1;
        }
        let marker = self
            .src
            .get(marker_start..cursor)
            .unwrap_or_default()
            .to_string();
        while self.bytes.get(cursor) == Some(&b'\r') {
            cursor += 1;
        }
        if self.bytes.get(cursor) != Some(&b'\n') {
            return false;
        }
        let line = self.line;
        out.push(Token {
            tok: Tok::Other,
            line,
        });
        self.pos = cursor + 1;
        self.newline();
        let mut line_start = true;
        while let Some(b) = self.peek(0) {
            if line_start {
                let rest = self.src.get(self.pos..).unwrap_or_default();
                let current = rest.split('\n').next().unwrap_or_default();
                if current.trim() == marker {
                    self.pos += current.len();
                    break;
                }
            }
            line_start = false;
            if b == b'\n' {
                self.newline();
                self.pos += 1;
                line_start = true;
                continue;
            }
            match self.template_marker() {
                Some(true) if nest < MAX_TEMPLATE_NESTING => self.interpolation(out, nest),
                Some(_) => self.pos += 3,
                None => self.pos += 1,
            }
        }
        self.push(out, Tok::Other);
        true
    }
}

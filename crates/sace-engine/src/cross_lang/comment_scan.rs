//! Lightweight, language-agnostic comment extractor used by `@sace-contract`, `@sace-calls`, and
//! `@sace-dynamic` directive scanners so directives are parsed strictly from comment tokens and
//! never from string literals, raw strings, char literals, template literals, or attributes.

use super::{ContractBinding, ContractRole, DIRECTIVE, MalformedDirective};
use std::collections::BTreeSet;

/// Nesting bound for template-literal `${...}` interpolations (hostile-input guard).
const MAX_TEMPLATE_DEPTH: usize = 32;

/// One comment token extracted from source code: its inner text (without opening/closing
/// comment delimiters) and its 1-based starting line number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CommentSpan<'a> {
    pub(crate) text: &'a str,
    pub(crate) start_line: u32,
}

/// Whether the character immediately before a `@sace-*` keyword inside a comment is a valid
/// directive boundary (start of comment, whitespace, or a repeated comment-delimiter char
/// such as `*`, `/`, `#`, `-`). Rejects inline-code backticks, quoted mentions, and word
/// suffixes inside prose comments.
pub(crate) fn valid_directive_prefix(before: Option<char>) -> bool {
    match before {
        None => true,
        Some(c) => c.is_whitespace() || matches!(c, '*' | '/' | '#' | '-'),
    }
}

/// Extract every comment span from `src`, skipping string literals (`"..."`, `'...'`,
/// `"""..."""`, `'''...'''`, Rust raw strings `r#"..."#` / `br#"..."#` / `cr#"..."#`, and
/// JS/TS backtick template literals), Rust lifetimes (`'a`), Rust/PHP attributes (`#[...]`,
/// `#![...]`), and Rust raw identifiers (`r#ident`).
pub(crate) fn extract_comment_spans(src: &str) -> Vec<CommentSpan<'_>> {
    let mut scanner = CommentScanner::new(src);
    let mut out = Vec::new();
    scanner.scan_all(&mut out);
    out
}

fn is_ident_byte(b: Option<u8>) -> bool {
    b.is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'$')
}

struct CommentScanner<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: u32,
    prev_byte: Option<u8>,
    prev_non_ws: Option<u8>,
}

impl<'a> CommentScanner<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            line: 1,
            prev_byte: None,
            prev_non_ws: None,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos.checked_add(offset)?).copied()
    }

    fn bump(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        self.prev_byte = Some(b);
        if b == b'\n' {
            self.line = self.line.saturating_add(1);
            self.prev_non_ws = None;
        } else if !matches!(b, b' ' | b'\t' | b'\r') {
            self.prev_non_ws = Some(b);
        }
        Some(b)
    }

    fn bump_n(&mut self, count: usize) {
        for _ in 0..count {
            if self.bump().is_none() {
                break;
            }
        }
    }

    fn count_hashes(&self, start_offset: usize) -> usize {
        let mut hashes = 0usize;
        while self.peek_at(start_offset + hashes) == Some(b'#') {
            hashes += 1;
        }
        hashes
    }

    fn scan_all(&mut self, out: &mut Vec<CommentSpan<'a>>) {
        while let Some(b) = self.peek() {
            match b {
                b'/' if self.peek_at(1) == Some(b'/') => {
                    self.bump_n(2);
                    self.read_line_comment(out);
                }
                b'/' if self.peek_at(1) == Some(b'*') => {
                    self.read_block_comment(out);
                }
                b'<' if self.peek_at(1) == Some(b'!')
                    && self.peek_at(2) == Some(b'-')
                    && self.peek_at(3) == Some(b'-') =>
                {
                    self.read_html_comment(out);
                }
                b'-' if self.peek_at(1) == Some(b'-') => {
                    if matches!(
                        self.prev_byte,
                        None | Some(b' ' | b'\t' | b'\r' | b'\n' | b';')
                    ) && matches!(
                        self.peek_at(2),
                        None | Some(b' ' | b'\t' | b'\r' | b'\n' | b'-')
                    ) {
                        self.bump_n(2);
                        self.read_line_comment(out);
                    } else {
                        self.bump_n(2);
                    }
                }
                b'#' => {
                    if self.peek_at(1) == Some(b'[') {
                        self.bump_n(2);
                    } else if self.peek_at(1) == Some(b'!') && self.peek_at(2) == Some(b'[') {
                        self.bump_n(3);
                    } else if self.prev_byte == Some(b'.') {
                        self.bump();
                    } else {
                        self.bump();
                        self.read_line_comment(out);
                    }
                }
                b'r' if !is_ident_byte(self.prev_byte) && self.try_skip_raw_or_ident(1) => {}
                b'b' | b'c'
                    if !is_ident_byte(self.prev_byte)
                        && self.peek_at(1) == Some(b'r')
                        && self.try_skip_raw_or_ident(2) => {}
                b'"' if self.peek_at(1) == Some(b'"') && self.peek_at(2) == Some(b'"') => {
                    self.skip_triple_quoted(b'"');
                }
                b'\'' if self.peek_at(1) == Some(b'\'') && self.peek_at(2) == Some(b'\'') => {
                    self.skip_triple_quoted(b'\'');
                }
                b'"' => self.skip_double_quoted(),
                b'\'' => self.skip_single_quoted_or_lifetime(),
                b'`' => self.skip_template(0),
                _ => {
                    self.bump();
                }
            }
        }
    }

    fn read_line_comment(&mut self, out: &mut Vec<CommentSpan<'a>>) {
        let start_line = self.line;
        let start = self.pos;
        while self.peek().is_some_and(|c| c != b'\n') {
            self.bump();
        }
        if let Some(text) = self.src.get(start..self.pos) {
            out.push(CommentSpan { text, start_line });
        }
    }

    fn read_block_comment(&mut self, out: &mut Vec<CommentSpan<'a>>) {
        self.bump_n(2);
        let start_line = self.line;
        let start = self.pos;
        let mut depth = 1usize;
        let mut end = self.bytes.len();
        while self.pos < self.bytes.len() {
            if self.peek() == Some(b'/') && self.peek_at(1) == Some(b'*') {
                depth += 1;
                self.bump_n(2);
            } else if self.peek() == Some(b'*') && self.peek_at(1) == Some(b'/') {
                depth -= 1;
                if depth == 0 {
                    end = self.pos;
                    self.bump_n(2);
                    break;
                }
                self.bump_n(2);
            } else {
                self.bump();
            }
        }
        if let Some(text) = self.src.get(start..end) {
            out.push(CommentSpan { text, start_line });
        }
    }

    fn read_html_comment(&mut self, out: &mut Vec<CommentSpan<'a>>) {
        self.bump_n(4);
        let start_line = self.line;
        let start = self.pos;
        let mut end = self.bytes.len();
        while self.pos < self.bytes.len() {
            if self.peek() == Some(b'-')
                && self.peek_at(1) == Some(b'-')
                && self.peek_at(2) == Some(b'>')
            {
                end = self.pos;
                self.bump_n(3);
                break;
            }
            self.bump();
        }
        if let Some(text) = self.src.get(start..end) {
            out.push(CommentSpan { text, start_line });
        }
    }

    /// Try to consume a Rust raw string (`r"..."`, `r#"..."#`, `br#"..."#`, `cr#"..."#`),
    /// a Python raw triple-quoted string (`r"""..."""`, `br"""..."""`), or a Rust raw
    /// identifier (`r#ident`). Returns `true` if consumed.
    fn try_skip_raw_or_ident(&mut self, prefix_len: usize) -> bool {
        let hashes = self.count_hashes(prefix_len);
        let after_hashes = prefix_len + hashes;
        match self.peek_at(after_hashes) {
            Some(b'"') => {
                if hashes == 0
                    && self.peek_at(after_hashes + 1) == Some(b'"')
                    && self.peek_at(after_hashes + 2) == Some(b'"')
                {
                    self.bump_n(prefix_len);
                    self.skip_triple_quoted(b'"');
                } else {
                    self.bump_n(after_hashes + 1);
                    self.skip_raw_string_body(hashes);
                }
                true
            }
            Some(c) if prefix_len == 1 && hashes == 1 && (c.is_ascii_alphabetic() || c == b'_') => {
                self.bump_n(2);
                true
            }
            _ => false,
        }
    }

    fn skip_raw_string_body(&mut self, hashes: usize) {
        while let Some(b) = self.bump() {
            if b == b'"' {
                let mut matched = 0usize;
                while matched < hashes && self.peek_at(matched) == Some(b'#') {
                    matched += 1;
                }
                if matched == hashes {
                    self.bump_n(hashes);
                    return;
                }
            }
        }
    }

    fn skip_triple_quoted(&mut self, quote: u8) {
        self.bump_n(3);
        while let Some(b) = self.peek() {
            if b == b'\\' {
                self.bump();
                self.bump();
            } else if b == quote && self.peek_at(1) == Some(quote) && self.peek_at(2) == Some(quote)
            {
                self.bump_n(3);
                return;
            } else {
                self.bump();
            }
        }
    }

    fn skip_double_quoted(&mut self) {
        self.bump();
        while let Some(b) = self.bump() {
            if b == b'\\' {
                let _ = self.bump();
            } else if b == b'"' {
                return;
            }
        }
    }

    fn is_rust_lifetime_or_label(&self) -> bool {
        let Some(first) = self.peek_at(1) else {
            return false;
        };
        if !(first.is_ascii_alphabetic() || first == b'_') {
            return false;
        }
        let mut off = 2usize;
        while self
            .peek_at(off)
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            off += 1;
        }
        let after = self.peek_at(off);
        if after == Some(b'\'') {
            return false;
        }
        if after == Some(b':')
            && matches!(self.prev_non_ws, None | Some(b'{' | b';' | b')'))
            && let Some(tail) = self.bytes.get(self.pos + off + 1..)
        {
            let trimmed = tail
                .iter()
                .position(|c| !matches!(c, b' ' | b'\t'))
                .map_or(&[][..], |idx| &tail[idx..]);
            if trimmed.starts_with(b"loop")
                || trimmed.starts_with(b"for")
                || trimmed.starts_with(b"while")
                || trimmed.starts_with(b"{")
            {
                return true;
            }
        }
        match self.prev_non_ws {
            Some(b'&') => true,
            Some(b'<') => matches!(after, Some(b'>' | b',' | b'+' | b':')),
            _ => false,
        }
    }

    fn skip_single_quoted_or_lifetime(&mut self) {
        if self.is_rust_lifetime_or_label() {
            self.bump();
            return;
        }
        let mut scan = self.pos + 1;
        let mut close_pos = None;
        while let Some(&b) = self.bytes.get(scan) {
            if b == b'\n' {
                break;
            }
            if b == b'\\' {
                if self.bytes.get(scan + 1).is_some_and(|&n| n != b'\n') {
                    scan += 2;
                    continue;
                }
                break;
            }
            if b == b'\'' {
                close_pos = Some(scan);
                break;
            }
            scan += 1;
        }
        if let Some(end) = close_pos {
            let next_after = self.bytes.get(end + 1).copied();
            if !next_after.is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_') {
                self.bump_n(end - self.pos + 1);
                return;
            }
        }
        self.bump();
    }

    fn skip_template(&mut self, depth: usize) {
        self.bump();
        while let Some(b) = self.peek() {
            if b == b'\\' {
                self.bump();
                self.bump();
            } else if b == b'`' {
                self.bump();
                return;
            } else if b == b'$' && self.peek_at(1) == Some(b'{') && depth < MAX_TEMPLATE_DEPTH {
                self.bump_n(2);
                self.skip_template_interpolation(depth + 1);
            } else {
                self.bump();
            }
        }
    }

    fn skip_template_interpolation(&mut self, depth: usize) {
        let mut braces = 1usize;
        while let Some(b) = self.peek() {
            match b {
                b'{' => {
                    braces += 1;
                    self.bump();
                }
                b'}' => {
                    braces -= 1;
                    self.bump();
                    if braces == 0 {
                        return;
                    }
                }
                b'"' => self.skip_double_quoted(),
                b'\'' => self.skip_single_quoted_or_lifetime(),
                b'`' if depth < MAX_TEMPLATE_DEPTH => self.skip_template(depth),
                b'/' if self.peek_at(1) == Some(b'/') => {
                    self.bump_n(2);
                    while self.peek().is_some_and(|c| c != b'\n') {
                        self.bump();
                    }
                }
                b'/' if self.peek_at(1) == Some(b'*') => {
                    self.bump_n(2);
                    let mut cdepth = 1usize;
                    while self.pos < self.bytes.len() {
                        if self.peek() == Some(b'/') && self.peek_at(1) == Some(b'*') {
                            cdepth += 1;
                            self.bump_n(2);
                        } else if self.peek() == Some(b'*') && self.peek_at(1) == Some(b'/') {
                            cdepth -= 1;
                            self.bump_n(2);
                            if cdepth == 0 {
                                break;
                            }
                        } else {
                            self.bump();
                        }
                    }
                }
                _ => {
                    self.bump();
                }
            }
        }
    }
}

// ─── Directive parsing ─────────────────────────────────────────────────────────────────────

fn valid_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '/' | '-')
}

fn parse_directive_tail(tail: &str) -> Result<(String, ContractRole), String> {
    let mut words = tail.split_whitespace();
    let Some(raw_name) = words.next() else {
        return Err(format!("`{DIRECTIVE}` is missing a contract name"));
    };
    let name = raw_name.strip_suffix("*/").unwrap_or(raw_name);
    if name.is_empty() || !name.chars().all(valid_name_char) {
        return Err(format!(
            "invalid contract name `{raw_name}` (allowed: [A-Za-z0-9_.:/-]+)"
        ));
    }
    let role = match words.next() {
        None => ContractRole::Producer,
        Some(w) if w.starts_with("*/") || w.starts_with("-->") => ContractRole::Producer,
        Some(w) => match w.strip_suffix("*/").unwrap_or(w) {
            "producer" => ContractRole::Producer,
            "consumer" => ContractRole::Consumer,
            other => {
                return Err(format!(
                    "unknown role `{other}` for contract `{name}` (expected `producer` or `consumer`)"
                ));
            }
        },
    };
    Ok((name.to_string(), role))
}

pub(super) fn scan_directives(
    text: &str,
    require_comment: bool,
    fixed_line: Option<u32>,
    bindings: &mut BTreeSet<ContractBinding>,
    malformed: &mut BTreeSet<MalformedDirective>,
) {
    fn scan_lines(
        comment: &str,
        start_line: u32,
        fixed_line: Option<u32>,
        bindings: &mut BTreeSet<ContractBinding>,
        malformed: &mut BTreeSet<MalformedDirective>,
    ) {
        for (i, line) in comment.lines().enumerate() {
            let mut from = 0;
            while let Some(pos) = line[from..].find(DIRECTIVE) {
                let at = from + pos;
                from = at + DIRECTIVE.len();
                if !valid_directive_prefix(line[..at].chars().next_back()) {
                    continue; // e.g. inline-code backticks or quoted mention inside prose
                }
                let tail = &line[from..];
                if tail.chars().next().is_some_and(|c| !c.is_whitespace()) {
                    continue; // `@sace-contractX` is another word
                }
                let line_no = fixed_line.unwrap_or_else(|| {
                    start_line.saturating_add(u32::try_from(i).unwrap_or(u32::MAX))
                });
                // Exactly one space before the name: the store-side peer lookup greps for the
                // literal keyword, one space and the name, so any other spacing would hide the
                // binding from it.
                let one_space = tail
                    .strip_prefix(' ')
                    .is_some_and(|r| r.chars().next().is_some_and(|c| !c.is_whitespace()));
                if !one_space {
                    malformed.insert(MalformedDirective {
                        line: line_no,
                        message: format!(
                            "`{DIRECTIVE}` must be followed by exactly one space and the contract name"
                        ),
                    });
                    continue;
                }
                match parse_directive_tail(tail) {
                    Ok((name, role)) => {
                        bindings.insert(ContractBinding {
                            name,
                            role,
                            line: line_no,
                        });
                    }
                    Err(message) => {
                        malformed.insert(MalformedDirective {
                            line: line_no,
                            message,
                        });
                    }
                }
            }
        }
    }

    if !require_comment {
        scan_lines(text, 1, fixed_line, bindings, malformed);
        return;
    }
    for span in extract_comment_spans(text) {
        if span.text.contains(DIRECTIVE) {
            scan_lines(span.text, span.start_line, fixed_line, bindings, malformed);
        }
    }
}

//! Cross-language contracts: a producer declaration in one language (a Rust `struct`, a Python
//! `@dataclass`, a TypeScript `interface`) and its consumers in other languages are bound by a
//! named contract, linked by [`EdgeKind::CrossLangContract`] edges, and checked structurally.
//!
//! 100% pure and deterministic (no I/O, `BTreeMap`/`BTreeSet` only); the router
//! ([`crate::router::RouterAdapter`]) calls it from `analyze_symbol`, `validate_scoped`,
//! `impacted` and the polyglot importers.
//!
//! # Binding directive
//!
//! A comment anywhere in a symbol's `body` (so every native compiler ignores it), with exactly
//! one space between the keyword and the name:
//!
//! ```text
//! // @sace-contract <Name> producer      (Rust / TypeScript; also inside /* ... */)
//! # @sace-contract <Name> consumer       (Python)
//! // @sace-contract <Name>               (role omitted = producer)
//! ```
//!
//! `<Name>` is case-sensitive, `[A-Za-z0-9_.:/-]+`. A directive with a bad name, other spacing,
//! an unknown role word, or placed in `doc` instead of the body is reported (fail closed), never
//! ignored. One symbol may carry several bindings.
//!
//! Placement: the Rust and Python importers keep the comment block directly above an item in its
//! body; the TypeScript importer keeps only the declaration text, so put the directive INSIDE the
//! braces there (`export interface QuoteResponse { // @sace-contract QuoteResponse consumer`).
//!
//! # Canonical schema
//!
//! Each tagged symbol must be a plain record type: a Rust struct with named fields (serde
//! `rename`, `rename_all`, `skip`, `default` honoured), a TypeScript `interface` / object-literal
//! `type` alias, or a Python annotated class (`@dataclass`, `TypedDict`, pydantic-style). Its fields
//! become `BTreeMap<String, CanonicalField>`; anything that cannot be read that way is a diagnostic.
//!
//! # Compatibility (producer type `P`, consumer type `C`)
//!
//! - identical scalars match; TypeScript `number` (`Number`) matches `Int`, `Float` and `Number`
//!   both ways; `Int` widens to a consumer `Float`;
//! - `Array(P') ~ Array(C')` and `Map(Pk, Pv) ~ Map(Ck, Cv)` recurse; `Named(a) ~ Named(b)` iff
//!   `a == b`; a consumer typed `any`/`unknown`/`Any`/`object` (`Unknown("any")`) accepts anything;
//!   any other `Unknown(t)` only matches the identical `Unknown(t)`;
//! - a field the consumer requires must exist in the producer, and must not be optional there.

use sace_model::{DependencyEdge, Diagnostic, EdgeKind, Snapshot, SymbolId, SymbolVersion};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// The binding directive keyword.
pub const DIRECTIVE: &str = "@sace-contract";

/// Role of a symbol in a cross-language contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ContractRole {
    Producer,
    Consumer,
}

impl fmt::Display for ContractRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Producer => "producer",
            Self::Consumer => "consumer",
        })
    }
}

/// One binding directive (the [`DIRECTIVE`] keyword, a contract name and a role) found on a
/// symbol.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ContractBinding {
    pub name: String,
    pub role: ContractRole,
    /// 1-based line within `body` (1 when the directive sits in `doc`).
    pub line: u32,
}

/// A directive that could not be parsed (reported as a diagnostic, never skipped silently).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct MalformedDirective {
    pub line: u32,
    pub message: String,
}

/// Canonical, language-neutral field type.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum CanonicalType {
    Int,
    Float,
    /// TypeScript `number`: compatible with `Int`, `Float` and `Number`.
    Number,
    String,
    Bool,
    Array(Box<CanonicalType>),
    Map(Box<CanonicalType>, Box<CanonicalType>),
    Named(String),
    /// A type the canonical model cannot express; `Unknown("any")` is the top type.
    Unknown(String),
}

impl fmt::Display for CanonicalType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int => f.write_str("Int"),
            Self::Float => f.write_str("Float"),
            Self::Number => f.write_str("Number"),
            Self::String => f.write_str("String"),
            Self::Bool => f.write_str("Bool"),
            Self::Array(t) => write!(f, "Array<{t}>"),
            Self::Map(k, v) => write!(f, "Map<{k}, {v}>"),
            Self::Named(n) => write!(f, "{n}"),
            Self::Unknown(t) => write!(f, "Unknown({t})"),
        }
    }
}

/// One field of a canonical record schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalField {
    pub ty: CanonicalType,
    /// `Option<T>`, `T | null | undefined`, `field?: T`, `Optional[T]`, `NotRequired[T]`,
    /// serde `#[serde(default)]`.
    pub optional: bool,
    /// 1-based line of the field's declaration within the symbol's `body`.
    pub line: u32,
}

/// Canonical record schema extracted from one tagged declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalSchema {
    pub type_name: String,
    pub fields: BTreeMap<String, CanonicalField>,
}

const ANY: &str = "any";

/// Structural compatibility of a producer field type with a consumer field type.
pub fn types_compatible(producer: &CanonicalType, consumer: &CanonicalType) -> bool {
    use CanonicalType as T;
    match (producer, consumer) {
        (_, T::Unknown(c)) if c == ANY => true,
        (T::Int | T::Number, T::Int | T::Float | T::Number)
        | (T::Float, T::Float | T::Number)
        | (T::String, T::String)
        | (T::Bool, T::Bool) => true,
        (T::Array(p), T::Array(c)) => types_compatible(p, c),
        (T::Map(pk, pv), T::Map(ck, cv)) => types_compatible(pk, ck) && types_compatible(pv, cv),
        (T::Named(p), T::Named(c)) | (T::Unknown(p), T::Unknown(c)) => p == c,
        _ => false,
    }
}

// ─── Directive parsing ─────────────────────────────────────────────────────────────────────

fn valid_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '/' | '-')
}

fn line_u32(index: usize) -> u32 {
    u32::try_from(index + 1).unwrap_or(u32::MAX)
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

/// Lightweight, language-agnostic comment extractor used by `@sace-contract`, `@sace-calls`, and
/// `@sace-dynamic` directive scanners so directives are parsed strictly from comment tokens and
/// never from string literals, raw strings, char literals, template literals, or attributes.
pub(crate) mod comment_scan {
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
                Some(c)
                    if prefix_len == 1 && hashes == 1 && (c.is_ascii_alphabetic() || c == b'_') =>
                {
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
                } else if b == quote
                    && self.peek_at(1) == Some(quote)
                    && self.peek_at(2) == Some(quote)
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
}

fn scan_directives(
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
                if !comment_scan::valid_directive_prefix(line[..at].chars().next_back()) {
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
    for span in comment_scan::extract_comment_spans(text) {
        if span.text.contains(DIRECTIVE) {
            scan_lines(span.text, span.start_line, fixed_line, bindings, malformed);
        }
    }
}

/// Every directive on `sv` (`doc` first, then `body`), split into valid bindings and malformed
/// directives. Deterministic and sorted.
pub fn parse_bindings(sv: &SymbolVersion) -> (Vec<ContractBinding>, Vec<MalformedDirective>) {
    let mut bindings = BTreeSet::new();
    let mut malformed = BTreeSet::new();
    if sv.doc.contains(DIRECTIVE) {
        // Bindings must live in the body: the store's body index (and every importer's round
        // trip) only sees bodies, so a `doc`-only binding would be invisible to peer lookups.
        let (mut doc_b, mut doc_m) = (BTreeSet::new(), BTreeSet::new());
        scan_directives(&sv.doc, false, Some(1), &mut doc_b, &mut doc_m);
        if !doc_b.is_empty() || !doc_m.is_empty() {
            malformed.insert(MalformedDirective {
                line: 1,
                message: format!(
                    "`{DIRECTIVE}` directives must be a comment in the declaration body, not in `doc`"
                ),
            });
        }
    }
    if sv.body.contains(DIRECTIVE) {
        scan_directives(&sv.body, true, None, &mut bindings, &mut malformed);
    }
    (
        bindings.into_iter().collect(),
        malformed.into_iter().collect(),
    )
}

/// The valid contract bindings of `sv`.
pub fn contract_bindings(sv: &SymbolVersion) -> Vec<ContractBinding> {
    parse_bindings(sv).0
}

/// Body substrings locating every potential contract peer of `sv` (the [`DIRECTIVE`] keyword, one
/// space and the contract name per binding, plus the route seeds of its HTTP calls, see
/// [`http::seed_patterns`]): the store hits of these patterns are pulled into analysis /
/// validation slices.
pub fn contract_peer_patterns(sv: &SymbolVersion) -> Vec<String> {
    let names: BTreeSet<String> = contract_bindings(sv).into_iter().map(|b| b.name).collect();
    let mut out: Vec<String> = names
        .into_iter()
        .map(|n| format!("{DIRECTIVE} {n}"))
        .collect();
    out.extend(http::seed_patterns(sv));
    out.extend(crate::bridges::seed_patterns(sv));
    out
}

// ─── Contract index over a snapshot ────────────────────────────────────────────────────────

#[derive(Debug, Default)]
struct ContractMembers {
    producers: BTreeSet<SymbolId>,
    consumers: BTreeSet<SymbolId>,
}

#[derive(Debug, Default)]
struct ContractIndex {
    by_name: BTreeMap<String, ContractMembers>,
    malformed: BTreeMap<SymbolId, Vec<MalformedDirective>>,
}

impl ContractIndex {
    fn build(snapshot: &Snapshot) -> Self {
        let mut idx = Self::default();
        for (sid, sv) in snapshot.live_symbols() {
            if !sv.body.contains(DIRECTIVE) && !sv.doc.contains(DIRECTIVE) {
                continue;
            }
            let (bindings, malformed) = parse_bindings(sv);
            if !malformed.is_empty() {
                idx.malformed.insert(sid.clone(), malformed);
            }
            for b in bindings {
                let m = idx.by_name.entry(b.name).or_default();
                match b.role {
                    ContractRole::Producer => m.producers.insert(sid.clone()),
                    ContractRole::Consumer => m.consumers.insert(sid.clone()),
                };
            }
        }
        idx
    }
}

/// Live producers of contract `name` in `snapshot`, excluding `except`.
fn live_producers(snapshot: &Snapshot, name: &str, except: &str) -> BTreeSet<SymbolId> {
    snapshot
        .live_symbols()
        .filter(|(sid, sv)| {
            sid.as_str() != except
                && (sv.body.contains(DIRECTIVE) || sv.doc.contains(DIRECTIVE))
                && contract_bindings(sv)
                    .iter()
                    .any(|b| b.name == name && b.role == ContractRole::Producer)
        })
        .map(|(sid, _)| sid.clone())
        .collect()
}

/// The `CrossLangContract` edges `symbol` should carry in `snapshot`: one to every live producer
/// of each contract `symbol` consumes (exactly one when the contract is well-formed; duplicates
/// are linked too so `callers` shows them and validation reports the ambiguity), plus one to every
/// live route one of its HTTP calls reaches (see [`http`]).
pub fn extract_contract_edges(
    snapshot: &Snapshot,
    symbol: &SymbolVersion,
) -> BTreeSet<DependencyEdge> {
    let mut out = BTreeSet::new();
    if !symbol.alive {
        return out;
    }
    for b in contract_bindings(symbol) {
        if b.role != ContractRole::Consumer {
            continue;
        }
        for to in live_producers(snapshot, &b.name, &symbol.symbol_id) {
            out.insert(DependencyEdge {
                to,
                kind: EdgeKind::CrossLangContract,
            });
        }
    }
    out.extend(crate::bridges::consumer_edges(snapshot, symbol));
    out.extend(assets::edges(snapshot, symbol));
    out.extend(angular::component_edges(snapshot, symbol));
    out
}

/// Replace `sv`'s `CrossLangContract` edges with `edges` (other refs untouched). Returns whether
/// anything changed.
pub fn set_contract_edges(sv: &mut SymbolVersion, edges: BTreeSet<DependencyEdge>) -> bool {
    let before = sv.refs.clone();
    sv.refs.retain(|e| e.kind != EdgeKind::CrossLangContract);
    sv.refs.extend(edges);
    before != sv.refs
}

/// Recompute the `CrossLangContract` edges of every live symbol in `snapshot` (used by the
/// polyglot importers, so the edges exist from commit 0), HTTP client → route edges included.
/// Does NOT recompute `snapshot_id`.
pub fn link_all_contract_edges(snapshot: &mut Snapshot) {
    let idx = ContractIndex::build(snapshot);
    let mut updates: BTreeMap<SymbolId, BTreeSet<DependencyEdge>> = BTreeMap::new();
    for members in idx.by_name.values() {
        for c in &members.consumers {
            let entry = updates.entry(c.clone()).or_default();
            for p in members.producers.iter().filter(|p| *p != c) {
                entry.insert(DependencyEdge {
                    to: p.clone(),
                    kind: EdgeKind::CrossLangContract,
                });
            }
        }
    }
    crate::bridges::link_all(snapshot, &mut updates);
    angular::link_all(snapshot, &mut updates);
    assets::link_all(snapshot, &mut updates);
    for (sid, sv) in &mut snapshot.symbols {
        let edges = updates.remove(sid).unwrap_or_default();
        let mut changed = set_contract_edges(sv, edges);
        let contract = contract_with_schema(sv, &sv.contract);
        if contract != sv.contract {
            sv.contract = contract;
            changed = true;
        }
        if changed {
            sv.rehash();
        }
    }
}

/// Every live symbol whose cross-language validity depends on `target`: holders of a
/// `CrossLangContract` edge to it, plus every other member of a contract `target` is bound to.
pub fn contract_impacted(snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
    let mut out: BTreeSet<SymbolId> = snapshot
        .live_symbols()
        .filter(|(_, sv)| {
            sv.refs
                .iter()
                .any(|e| e.kind == EdgeKind::CrossLangContract && &e.to == target)
        })
        .map(|(sid, _)| sid.clone())
        .collect();
    if let Some(t) = snapshot.symbols.get(target) {
        let names: BTreeSet<String> = contract_bindings(t).into_iter().map(|b| b.name).collect();
        if !names.is_empty() {
            for (sid, sv) in snapshot.live_symbols() {
                if (sv.body.contains(DIRECTIVE) || sv.doc.contains(DIRECTIVE))
                    && contract_bindings(sv)
                        .iter()
                        .any(|b| names.contains(&b.name))
                {
                    out.insert(sid.clone());
                }
            }
        }
    }
    out.remove(target);
    out
}

pub mod angular;
mod assets;
mod inline_template;

// ─── Schema-carrying contracts ───────────────────────────────────────────────────────────

/// Marker of the canonical-schema suffix the router appends to the contract of every
/// contract-tagged symbol (see [`contract_with_schema`]).
pub const SCHEMA_MARKER: &str = "@sace-contract-schema";

fn comment_prefix(language: &str) -> &'static str {
    match language {
        "python" | "ruby" | "shell" => "#",
        _ => "//",
    }
}

/// `contract` with the canonical schema (or the extraction error) of `sv`'s bindings appended
/// as a language comment, so ANY schema change of a producer changes its public face and the
/// engine's reverse-impact / Phase 2 guards re-check its cross-language consumers, even when
/// the native adapter's contract surface omits field types. Untagged symbols are unchanged.
pub fn contract_with_schema(
    sv: &SymbolVersion,
    contract: &sace_model::Contract,
) -> sace_model::Contract {
    let base = strip_schema_suffix(contract);
    let bindings = contract_bindings(sv);
    if bindings.is_empty() {
        return base;
    }
    let tags: Vec<String> = bindings
        .iter()
        .map(|b| format!("{}:{}", b.name, b.role))
        .collect();
    let schema = match extract_schema(sv) {
        Ok(s) => s
            .fields
            .iter()
            .map(|(k, f)| format!("{k}{}: {}", if f.optional { "?" } else { "" }, f.ty))
            .collect::<Vec<_>>()
            .join("; "),
        Err(e) => format!("<unreadable: {e}>"),
    };
    sace_model::Contract::new(
        base.language.clone(),
        format!(
            "{}\n{} {SCHEMA_MARKER} [{}] {{ {schema} }}",
            base.surface,
            comment_prefix(&sv.language),
            tags.join(", ")
        ),
    )
}

/// `contract` without the [`contract_with_schema`] suffix (the native adapter's own contract).
pub fn strip_schema_suffix(contract: &sace_model::Contract) -> sace_model::Contract {
    let Some(at) = contract.surface.find(SCHEMA_MARKER) else {
        return contract.clone();
    };
    let head = &contract.surface[..at];
    let cut = head.rfind('\n').unwrap_or(0);
    sace_model::Contract::new(contract.language.clone(), &contract.surface[..cut])
}

// ─── Validation ────────────────────────────────────────────────────────────────────────────

fn diag(symbol_id: &str, line: u32, message: String, suggestion: impl Into<String>) -> Diagnostic {
    Diagnostic {
        symbol_id: symbol_id.to_string(),
        line,
        message,
        suggestion: Some(suggestion.into()),
    }
}

fn binding_line(sv: &SymbolVersion, name: &str) -> u32 {
    contract_bindings(sv)
        .into_iter()
        .find(|b| b.name == name)
        .map_or(1, |b| b.line)
}

/// Check every cross-language contract that a symbol of `to_check` participates in, across the
/// whole polyglot `snapshot` (see the module docs for the rules). Diagnostics are anchored to the
/// consumer field (or directive) line they concern.
pub fn validate_cross_lang_contracts(
    snapshot: &Snapshot,
    to_check: &BTreeSet<SymbolId>,
) -> Result<(), Vec<Diagnostic>> {
    let idx = ContractIndex::build(snapshot);
    let mut diags: BTreeSet<(SymbolId, u32, String, Option<String>)> = BTreeSet::new();
    let mut push = |d: Diagnostic| {
        diags.insert((d.symbol_id, d.line, d.message, d.suggestion));
    };

    for (sid, bad) in &idx.malformed {
        if to_check.contains(sid) {
            for m in bad {
                push(diag(
                    sid,
                    m.line,
                    format!("malformed cross-language contract directive: {}", m.message),
                    format!("write `{DIRECTIVE} <Name> producer` or `{DIRECTIVE} <Name> consumer`"),
                ));
            }
        }
    }

    let mut schemas: BTreeMap<SymbolId, Result<CanonicalSchema, String>> = BTreeMap::new();
    let mut schema_of = |sid: &SymbolId| -> Result<CanonicalSchema, String> {
        schemas
            .entry(sid.clone())
            .or_insert_with(|| {
                snapshot
                    .symbols
                    .get(sid)
                    .map_or_else(|| Err(format!("symbol `{sid}` not found")), extract_schema)
            })
            .clone()
    };
    let lang = |sid: &SymbolId| {
        snapshot
            .symbols
            .get(sid)
            .map_or_else(|| "?".to_string(), |s| s.language.clone())
    };

    for (name, members) in &idx.by_name {
        let relevant = members
            .producers
            .iter()
            .chain(members.consumers.iter())
            .any(|s| to_check.contains(s));
        if !relevant {
            continue;
        }

        // Rule 5: duplicate producers.
        if members.producers.len() > 1 {
            let list: Vec<&str> = members.producers.iter().map(String::as_str).collect();
            let anchors: Vec<&SymbolId> = members
                .producers
                .iter()
                .chain(members.consumers.iter())
                .filter(|s| to_check.contains(*s))
                .collect();
            for a in anchors {
                let line = snapshot
                    .symbols
                    .get(a)
                    .map_or(1, |sv| binding_line(sv, name));
                push(diag(
                    a,
                    line,
                    format!(
                        "duplicate producers for cross-language contract `{name}`: {}",
                        list.join(", ")
                    ),
                    "keep exactly one `producer` directive per contract name",
                ));
            }
            continue;
        }

        // Rule 4: dangling consumers.
        let Some(producer) = members.producers.iter().next() else {
            for c in members.consumers.iter().filter(|c| to_check.contains(*c)) {
                let line = snapshot
                    .symbols
                    .get(c)
                    .map_or(1, |sv| binding_line(sv, name));
                push(diag(
                    c,
                    line,
                    format!(
                        "dangling cross-language contract `{name}`: no live producer declares `{DIRECTIVE} {name} producer`"
                    ),
                    "restore the producer, or update/remove this consumer in the same tx",
                ));
            }
            continue;
        };
        let p_lang = lang(producer);
        let producer_checked = to_check.contains(producer);

        // Rule 6 (producer side): its schema must be readable.
        let p_schema = match schema_of(producer) {
            Ok(s) => Some(s),
            Err(e) => {
                let anchors: Vec<&SymbolId> = if producer_checked {
                    vec![producer]
                } else {
                    members
                        .consumers
                        .iter()
                        .filter(|c| to_check.contains(*c))
                        .collect()
                };
                for a in anchors {
                    push(diag(
                        a,
                        1,
                        format!(
                            "cross-language contract `{name}`: cannot derive a canonical schema from producer `{producer}` ({p_lang}): {e}"
                        ),
                        "producers must be plain record types (struct / interface / annotated class)",
                    ));
                }
                None
            }
        };

        for consumer in &members.consumers {
            if consumer == producer || !(producer_checked || to_check.contains(consumer)) {
                continue;
            }
            let Some(csv) = snapshot.symbols.get(consumer) else {
                continue;
            };
            let c_lang = csv.language.clone();
            // The consumer must be linked by a live edge so `callers` and Phase 2 see it.
            let linked = csv
                .refs
                .iter()
                .any(|e| e.kind == EdgeKind::CrossLangContract && &e.to == producer);
            if !linked {
                push(diag(
                    consumer,
                    binding_line(csv, name),
                    format!(
                        "consumer of cross-language contract `{name}` is not linked to its producer `{producer}` (missing CrossLangContract edge)"
                    ),
                    "re-stage this symbol so its contract edges are re-extracted",
                ));
            }
            let c_schema = match schema_of(consumer) {
                Ok(s) => s,
                Err(e) => {
                    push(diag(
                        consumer,
                        binding_line(csv, name),
                        format!(
                            "cross-language contract `{name}`: cannot derive a canonical schema from consumer `{consumer}` ({c_lang}): {e}"
                        ),
                        "consumers must be plain record types (struct / interface / annotated class)",
                    ));
                    continue;
                }
            };
            let Some(p_schema) = &p_schema else { continue };
            for (field, cf) in &c_schema.fields {
                match p_schema.fields.get(field) {
                    None if cf.optional => {}
                    None => push(diag(
                        consumer,
                        cf.line,
                        format!(
                            "cross-language contract `{name}`: producer `{producer}` ({p_lang}) has no field `{field}`, but consumer `{consumer}` ({c_lang}) requires it"
                        ),
                        format!(
                            "rename/remove `{field}` here (or mark it optional), or restore it in the producer in the same tx"
                        ),
                    )),
                    Some(pf) => {
                        if !types_compatible(&pf.ty, &cf.ty) {
                            push(diag(
                                consumer,
                                cf.line,
                                format!(
                                    "cross-language contract `{name}`: field `{field}` type mismatch: producer `{producer}` ({p_lang}) has {}, consumer `{consumer}` ({c_lang}) expects {}",
                                    pf.ty, cf.ty
                                ),
                                format!("change `{field}` to a type compatible with {}", pf.ty),
                            ));
                        }
                        if pf.optional && !cf.optional {
                            push(diag(
                                consumer,
                                cf.line,
                                format!(
                                    "cross-language contract `{name}`: field `{field}` nullability mismatch: producer `{producer}` ({p_lang}) makes it optional, consumer `{consumer}` ({c_lang}) requires it"
                                ),
                                format!(
                                    "mark `{field}` optional/nullable here, or make it required in the producer"
                                ),
                            ));
                        }
                    }
                }
            }
        }
    }

    for d in crate::bridges::validate_rules(snapshot, to_check) {
        push(d);
    }

    if diags.is_empty() {
        Ok(())
    } else {
        Err(diags
            .into_iter()
            .map(|(symbol_id, line, message, suggestion)| Diagnostic {
                symbol_id,
                line,
                message,
                suggestion,
            })
            .collect())
    }
}

// ─── Schema extraction ─────────────────────────────────────────────────────────────────────

/// Extract the canonical record schema of a tagged declaration (dispatch on `sv.language`).
pub fn extract_schema(sv: &SymbolVersion) -> Result<CanonicalSchema, String> {
    match sv.language.as_str() {
        "rust" => rust::extract(&sv.body),
        "typescript" | "javascript" => ts::extract(&sv.body),
        "python" => py::extract(&sv.body),
        other => Err(format!("no canonical schema reader for language `{other}`")),
    }
}

/// Replace comments with spaces (newlines kept, string literals intact) so line numbers and the
/// structure survive. `hash_comments` selects Python (`#`) instead of C-style comments.
fn blank_comments(src: &str, hash_comments: bool) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let mut quote: Option<char> = None;
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if let Some(q) = quote {
            out.push(c);
            if c == '\\' {
                if let Some(n) = next {
                    out.push(n);
                    i += 1;
                }
            } else if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        let line_comment = if hash_comments {
            c == '#'
        } else {
            c == '/' && next == Some('/')
        };
        if line_comment {
            while i < chars.len() && chars[i] != '\n' {
                out.push(' ');
                i += 1;
            }
            continue;
        }
        if !hash_comments && c == '/' && next == Some('*') {
            i += 2;
            out.push_str("  ");
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                out.push(if chars[i] == '\n' { '\n' } else { ' ' });
                i += 1;
            }
            if i < chars.len() {
                out.push_str("  ");
                i += 2;
            }
            continue;
        }
        if c == '"' || c == '`' || (hash_comments && c == '\'') {
            quote = Some(c);
        }
        out.push(c);
        i += 1;
    }
    out
}

fn line_at(text: &str, byte: usize) -> u32 {
    let upto = text.get(..byte).unwrap_or(text);
    u32::try_from(upto.matches('\n').count() + 1).unwrap_or(u32::MAX)
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Byte offset of the first whole-word `word` in `text` at or after `from`.
fn find_word(text: &str, word: &str, from: usize) -> Option<usize> {
    let mut start = from;
    while let Some(rel) = text.get(start..)?.find(word) {
        let at = start + rel;
        let before = text[..at].chars().next_back();
        let after = text[at + word.len()..].chars().next();
        if !before.is_some_and(is_ident_char) && !after.is_some_and(is_ident_char) {
            return Some(at);
        }
        start = at + word.len();
    }
    None
}

/// Read an identifier starting at `from` (after whitespace). Returns `(ident, end_byte)`.
fn read_ident(text: &str, from: usize) -> Option<(String, usize)> {
    let rest = text.get(from..)?;
    let skip = rest.len() - rest.trim_start().len();
    let start = from + skip;
    let ident: String = text[start..]
        .chars()
        .take_while(|c| is_ident_char(*c))
        .collect();
    if ident.is_empty() {
        None
    } else {
        Some((ident.clone(), start + ident.len()))
    }
}

/// Index of the bracket closing the one at byte `open` (`(`/`[`/`{`/`<`), skipping strings.
fn matching_close(text: &str, open: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let (o, c) = match bytes.get(open)? {
        b'(' => (b'(', b')'),
        b'[' => (b'[', b']'),
        b'{' => (b'{', b'}'),
        b'<' => (b'<', b'>'),
        _ => return None,
    };
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    let mut i = open;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' {
                i += 1;
            } else if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'`' {
            quote = Some(b);
        } else if b == o {
            depth += 1;
        } else if b == c && !(c == b'>' && i > 0 && bytes[i - 1] == b'-') {
            depth -= 1;
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Split `text` at top-level occurrences of any byte in `seps` (depth over `()[]{}<>`, strings
/// skipped; `->`/`=>` never close a `<`). Returns `(segment, start_byte)` pairs. `'` opens a
/// string everywhere except in Rust (where it starts a lifetime): see [`split_top_level_rs`].
fn split_top_level<'a>(text: &'a str, seps: &[u8]) -> Vec<(&'a str, usize)> {
    split_impl(text, seps, true)
}

/// [`split_top_level`] for Rust source (`'a` is a lifetime, not a string).
fn split_top_level_rs<'a>(text: &'a str, seps: &[u8]) -> Vec<(&'a str, usize)> {
    split_impl(text, seps, false)
}

fn split_impl<'a>(text: &'a str, seps: &[u8], single_quotes: bool) -> Vec<(&'a str, usize)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut depth: i64 = 0;
    let mut quote: Option<u8> = None;
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' {
                i += 1;
            } else if b == q {
                quote = None;
            }
        } else {
            match b {
                b'"' | b'`' => quote = Some(b),
                b'\'' if single_quotes => quote = Some(b),
                b'(' | b'[' | b'{' | b'<' => depth += 1,
                b'>' if i > 0 && matches!(bytes[i - 1], b'-' | b'=') => {}
                b')' | b']' | b'}' | b'>' => depth -= 1,
                _ if depth == 0 && seps.contains(&b) => {
                    out.push((&text[start..i], start));
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }
    out.push((&text[start..], start));
    out
}

/// `Name<A, B>` → `("Name", ["A", "B"])`; anything else → `(text, [])`.
fn split_generic(text: &str) -> (String, Vec<String>) {
    let t = text.trim();
    if let Some(open) = t.find(['<', '['])
        && let Some(close) = matching_close(t, open)
        && t[close + 1..].trim().is_empty()
    {
        let head = t[..open].trim().to_string();
        let args = split_impl(&t[open + 1..close], b",", false)
            .into_iter()
            .map(|(s, _)| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        return (head, args);
    }
    (t.to_string(), Vec::new())
}

fn last_segment(path: &str) -> &str {
    path.rsplit(['.', ':']).next().unwrap_or(path).trim()
}

mod rust {
    use super::{
        CanonicalField, CanonicalSchema, CanonicalType, blank_comments, find_word, last_segment,
        line_at, matching_close, read_ident, split_generic, split_top_level_rs,
    };
    use std::collections::BTreeMap;

    /// `#[serde(...)]` options relevant to the wire shape.
    #[derive(Default)]
    struct SerdeOpts {
        rename: Option<String>,
        rename_all: Option<String>,
        skip: bool,
        default: bool,
        flatten: bool,
    }

    fn quoted_value(s: &str, key: &str) -> Option<String> {
        let at = find_word_raw(s, key)?;
        let rest = s[at + key.len()..]
            .trim_start()
            .strip_prefix('=')?
            .trim_start();
        let rest = rest.strip_prefix('"')?;
        Some(rest[..rest.find('"')?].to_string())
    }

    fn find_word_raw(s: &str, key: &str) -> Option<usize> {
        find_word(s, key, 0)
    }

    fn serde_opts(attrs: &str, opts: &mut SerdeOpts) {
        let mut from = 0;
        while let Some(at) = find_word(attrs, "serde", from) {
            from = at + 5;
            let Some(open) = attrs[from..].find('(').map(|p| from + p) else {
                break;
            };
            let Some(close) = matching_close(attrs, open) else {
                break;
            };
            let inner = &attrs[open + 1..close];
            for (item, _) in split_top_level_rs(inner, b",") {
                let item = item.trim();
                let key = item.split(['=', '(']).next().unwrap_or("").trim();
                match key {
                    "rename" => opts.rename = quoted_value(item, "rename"),
                    "rename_all" => opts.rename_all = quoted_value(item, "rename_all"),
                    "skip" | "skip_serializing" => opts.skip = true,
                    "default" => opts.default = true,
                    "flatten" => opts.flatten = true,
                    _ => {}
                }
            }
            from = close;
        }
    }

    fn words(field: &str) -> Vec<String> {
        field
            .split('_')
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect()
    }

    fn capitalize(w: &str) -> String {
        let mut c = w.chars();
        c.next().map_or_else(String::new, |f| {
            f.to_uppercase().collect::<String>() + c.as_str()
        })
    }

    fn apply_rename_all(rule: &str, field: &str) -> Result<String, String> {
        let w = words(field);
        Ok(match rule {
            "lowercase" => field.to_lowercase(),
            "UPPERCASE" => field.to_uppercase(),
            "snake_case" => w.join("_"),
            "SCREAMING_SNAKE_CASE" => w.join("_").to_uppercase(),
            "kebab-case" => w.join("-"),
            "SCREAMING-KEBAB-CASE" => w.join("-").to_uppercase(),
            "PascalCase" => w.iter().map(|x| capitalize(x)).collect(),
            "camelCase" => w
                .iter()
                .enumerate()
                .map(|(i, x)| if i == 0 { x.clone() } else { capitalize(x) })
                .collect(),
            other => return Err(format!("unsupported serde rename_all rule `{other}`")),
        })
    }

    /// Split leading `#[...]` attributes off a field segment: `(attrs, rest_offset)`.
    fn strip_attrs(seg: &str) -> Option<(String, usize)> {
        let mut attrs = String::new();
        let mut pos = 0;
        loop {
            let rest = &seg[pos..];
            let ws = rest.len() - rest.trim_start().len();
            pos += ws;
            if seg[pos..].starts_with("#[") {
                let close = matching_close(seg, pos + 1)?;
                attrs.push_str(&seg[pos..=close]);
                pos = close + 1;
            } else {
                return Some((attrs, pos));
            }
        }
    }

    pub(super) fn extract(body: &str) -> Result<CanonicalSchema, String> {
        let text = blank_comments(body, false);
        let kw = find_word(&text, "struct", 0).ok_or(
            "not a Rust `struct` (enums, unions and type aliases have no canonical record schema)",
        )?;
        let (name, mut pos) =
            read_ident(&text, kw + "struct".len()).ok_or("`struct` without a name")?;
        let mut container = SerdeOpts::default();
        serde_opts(&text[..kw], &mut container);
        let rest = &text[pos..];
        pos += rest.len() - rest.trim_start().len();
        if text[pos..].starts_with('<') {
            pos = matching_close(&text, pos).ok_or("unbalanced generics")? + 1;
        }
        let open = text[pos..]
            .find(['{', '(', ';'])
            .map(|p| pos + p)
            .ok_or("struct without a body")?;
        if text.as_bytes()[open] != b'{' {
            return Err(format!(
                "`{name}` is a tuple/unit struct: only structs with named fields have a canonical schema"
            ));
        }
        let close = matching_close(&text, open).ok_or("unbalanced struct braces")?;
        let inner = &text[open + 1..close];
        let mut fields = BTreeMap::new();
        for (seg, seg_start) in split_top_level_rs(inner, b",") {
            if seg.trim().is_empty() {
                continue;
            }
            let (attrs, off) = strip_attrs(seg).ok_or("unbalanced field attribute")?;
            let mut opts = SerdeOpts::default();
            serde_opts(&attrs, &mut opts);
            let decl = &seg[off..];
            let decl_trim = decl.trim_start();
            let mut after_vis = decl_trim;
            if let Some(r) = after_vis.strip_prefix("pub") {
                after_vis = r.trim_start();
                if after_vis.starts_with('(') {
                    let close = matching_close(after_vis, 0).ok_or("unbalanced pub(...)")?;
                    after_vis = after_vis[close + 1..].trim_start();
                }
            }
            let (fname, ty) = after_vis
                .split_once(':')
                .ok_or_else(|| format!("cannot read field declaration `{}`", decl.trim()))?;
            let fname = fname.trim().trim_start_matches("r#").to_string();
            if fname.is_empty() || !fname.chars().all(|c| c.is_alphanumeric() || c == '_') {
                return Err(format!("cannot read field name in `{}`", decl.trim()));
            }
            if opts.flatten {
                return Err(format!(
                    "field `{fname}` uses #[serde(flatten)], which has no canonical schema"
                ));
            }
            if opts.skip {
                continue;
            }
            let wire = match (&opts.rename, &container.rename_all) {
                (Some(r), _) => r.clone(),
                (None, Some(rule)) => apply_rename_all(rule, &fname)?,
                (None, None) => fname.clone(),
            };
            let name_at = open + 1 + seg_start + seg.find(fname.as_str()).unwrap_or(off);
            let (ty, optional) = parse_type(ty);
            fields.insert(
                wire,
                CanonicalField {
                    ty,
                    optional: optional || opts.default || container.default,
                    line: line_at(&text, name_at),
                },
            );
        }
        Ok(CanonicalSchema {
            type_name: name,
            fields,
        })
    }

    /// Rust type → `(canonical, optional)`.
    pub(super) fn parse_type(raw: &str) -> (CanonicalType, bool) {
        let mut t = raw.trim();
        // References, lifetimes and `mut`.
        while let Some(r) = t.strip_prefix('&') {
            t = r.trim_start();
            if t.starts_with('\'') {
                t = t
                    .split_once(char::is_whitespace)
                    .map_or("", |(_, r)| r)
                    .trim_start();
            }
            if let Some(r) = t.strip_prefix("mut ") {
                t = r.trim_start();
            }
        }
        if t.starts_with('[') {
            if let Some(close) = matching_close(t, 0) {
                let inner = &t[1..close];
                let elem = split_top_level_rs(inner, b";")
                    .first()
                    .map_or("", |(s, _)| *s)
                    .to_string();
                return (CanonicalType::Array(Box::new(parse_type(&elem).0)), false);
            }
            return (CanonicalType::Unknown(t.to_string()), false);
        }
        if t.starts_with('(')
            || t.starts_with("dyn ")
            || t.starts_with("impl ")
            || t.starts_with("fn(")
        {
            return (CanonicalType::Unknown(t.to_string()), false);
        }
        let (head, args) = split_generic(t);
        let args: Vec<String> = args.into_iter().filter(|a| !a.starts_with('\'')).collect();
        let arg = |i: usize| {
            args.get(i).map_or_else(
                || (CanonicalType::Unknown("?".into()), false),
                |a| parse_type(a),
            )
        };
        let ty = match last_segment(&head) {
            "i8" | "i16" | "i32" | "i64" | "i128" | "isize" | "u8" | "u16" | "u32" | "u64"
            | "u128" | "usize" | "NonZeroU32" | "NonZeroU64" | "NonZeroUsize" => CanonicalType::Int,
            "f32" | "f64" => CanonicalType::Float,
            "String" | "str" | "char" => CanonicalType::String,
            "bool" => CanonicalType::Bool,
            "Option" => return (arg(0).0, true),
            "Box" | "Rc" | "Arc" => return arg(0),
            "Cow" => return arg(args.len().saturating_sub(1)),
            "Vec" | "VecDeque" | "LinkedList" | "BTreeSet" | "HashSet" | "IndexSet"
            | "BinaryHeap" => CanonicalType::Array(Box::new(arg(0).0)),
            "BTreeMap" | "HashMap" | "IndexMap" => {
                CanonicalType::Map(Box::new(arg(0).0), Box::new(arg(1).0))
            }
            "Value" => CanonicalType::Unknown(super::ANY.into()),
            other => CanonicalType::Named(other.to_string()),
        };
        (ty, false)
    }
}

mod ts {
    use super::{
        CanonicalField, CanonicalSchema, CanonicalType, blank_comments, find_word, last_segment,
        line_at, matching_close, read_ident, split_generic, split_top_level,
    };
    use std::collections::BTreeMap;

    pub(super) fn extract(body: &str) -> Result<CanonicalSchema, String> {
        let text = blank_comments(body, false);
        let (name, open) = if let Some(kw) = find_word(&text, "interface", 0) {
            let (name, pos) =
                read_ident(&text, kw + "interface".len()).ok_or("`interface` without a name")?;
            let open = text[pos..]
                .find('{')
                .map(|p| pos + p)
                .ok_or("interface without a body")?;
            let between = &text[pos..open];
            if find_word(between, "extends", 0).is_some() {
                return Err(format!(
                    "interface `{name}` uses `extends`: inline the inherited fields so the schema is complete"
                ));
            }
            (name, open)
        } else if let Some(kw) = find_word(&text, "type", 0) {
            let (name, pos) =
                read_ident(&text, kw + "type".len()).ok_or("`type` without a name")?;
            let eq = text[pos..]
                .find('=')
                .map(|p| pos + p)
                .ok_or("type alias without `=`")?;
            let rhs = text[eq + 1..].trim_start();
            if !rhs.starts_with('{') {
                return Err(format!("type alias `{name}` is not an object literal type"));
            }
            (name, text.len() - rhs.len())
        } else {
            return Err("not a TypeScript `interface` or object-literal `type` alias".into());
        };
        let close = matching_close(&text, open).ok_or("unbalanced braces")?;
        let inner = &text[open + 1..close];
        let mut fields = BTreeMap::new();
        for (seg, seg_start) in members(inner) {
            let decl = seg.trim();
            if decl.is_empty() {
                continue;
            }
            let lead = seg.len() - seg.trim_start().len();
            let mut d = decl;
            if let Some(r) = d.strip_prefix("readonly ") {
                d = r.trim_start();
            }
            if d.starts_with('[') {
                return Err(format!(
                    "index signature `{decl}` in `{name}` has no fixed fields"
                ));
            }
            let colon = split_top_level(d, b":")
                .first()
                .map(|(s, _)| s.len())
                .filter(|l| *l < d.len())
                .ok_or_else(|| format!("cannot read member `{decl}` of `{name}`"))?;
            let mut key = d[..colon].trim();
            if key.contains('(') {
                return Err(format!(
                    "member `{decl}` of `{name}` is a method; contracts must be data-only"
                ));
            }
            let mut optional = false;
            if let Some(k) = key.strip_suffix('?') {
                key = k.trim_end();
                optional = true;
            }
            let key = key.trim_matches(|c| c == '"' || c == '\'').to_string();
            if key.is_empty() {
                return Err(format!("cannot read member name in `{decl}`"));
            }
            let (ty, nullable) = parse_type(&d[colon + 1..]);
            let at = open + 1 + seg_start + lead;
            fields.insert(
                key,
                CanonicalField {
                    ty,
                    optional: optional || nullable,
                    line: line_at(&text, at),
                },
            );
        }
        Ok(CanonicalSchema {
            type_name: name,
            fields,
        })
    }

    /// Whether `line` starts a new member (`[readonly] key[?]:`), as opposed to continuing a
    /// multi-line type of the previous one (`| "b"`).
    fn starts_member(line: &str) -> bool {
        let l = line.trim_start();
        let l = l.strip_prefix("readonly ").unwrap_or(l).trim_start();
        let key_len = if l.starts_with('"') || l.starts_with('\'') {
            l[1..]
                .find(l.chars().next().unwrap_or('"'))
                .map_or(0, |e| e + 2)
        } else {
            l.chars()
                .take_while(|c| super::is_ident_char(*c))
                .map(char::len_utf8)
                .sum()
        };
        key_len > 0 && {
            let rest = l[key_len..].trim_start();
            let rest = rest.strip_prefix('?').unwrap_or(rest).trim_start();
            rest.starts_with(':') || rest.starts_with('(')
        }
    }

    /// Member declarations of an object type body: split at top-level `;` / `,`, then at
    /// newlines that start a new member. Returns `(text, start_byte)` pairs.
    fn members(inner: &str) -> Vec<(&str, usize)> {
        let mut out: Vec<(usize, usize)> = Vec::new();
        for (piece, start) in split_top_level(inner, b";,") {
            for (line, off) in split_top_level(piece, b"\n") {
                let abs = start + off;
                if line.trim().is_empty() {
                    continue;
                }
                match out.last_mut() {
                    Some((s, e))
                        if !starts_member(line) && *e == abs.saturating_sub(1) && *s >= start =>
                    {
                        *e = abs + line.len();
                    }
                    _ => out.push((abs, abs + line.len())),
                }
            }
        }
        out.into_iter().map(|(s, e)| (&inner[s..e], s)).collect()
    }

    fn is_string_lit(s: &str) -> bool {
        (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
            || (s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2)
    }

    /// TypeScript type → `(canonical, nullable)`.
    pub(super) fn parse_type(raw: &str) -> (CanonicalType, bool) {
        let t = raw.trim().trim_start_matches('|').trim();
        let parts: Vec<String> = split_top_level(t, b"|")
            .into_iter()
            .map(|(s, _)| s.trim().to_string())
            .collect();
        if parts.len() > 1 {
            let nullable = parts.iter().any(|p| p == "null" || p == "undefined");
            let rest: Vec<&String> = parts
                .iter()
                .filter(|p| *p != "null" && *p != "undefined")
                .collect();
            let ty = match rest.as_slice() {
                [] => CanonicalType::Unknown("null".into()),
                [one] => parse_type(one).0,
                many if many.iter().all(|p| is_string_lit(p)) => CanonicalType::String,
                many if many.iter().all(|p| p.parse::<f64>().is_ok()) => CanonicalType::Number,
                many if many.iter().all(|p| *p == "true" || *p == "false") => CanonicalType::Bool,
                _ => CanonicalType::Unknown(t.to_string()),
            };
            return (ty, nullable);
        }
        let mut t = t.to_string();
        if let Some(r) = t.strip_prefix("readonly ") {
            t = r.trim().to_string();
        }
        if t.starts_with('(') && matching_close(&t, 0) == Some(t.len() - 1) {
            return parse_type(&t[1..t.len() - 1]);
        }
        if let Some(elem) = t.strip_suffix("[]") {
            return (CanonicalType::Array(Box::new(parse_type(elem).0)), false);
        }
        if is_string_lit(&t) {
            return (CanonicalType::String, false);
        }
        if t.starts_with('{') {
            return (CanonicalType::Unknown("object".into()), false);
        }
        let (head, args) = split_generic(&t);
        let arg = |i: usize| {
            args.get(i)
                .map_or(CanonicalType::Unknown("?".into()), |a| parse_type(a).0)
        };
        let ty = match last_segment(&head) {
            "number" => CanonicalType::Number,
            "bigint" => CanonicalType::Int,
            "string" => CanonicalType::String,
            "boolean" | "true" | "false" => CanonicalType::Bool,
            "any" | "unknown" => CanonicalType::Unknown(super::ANY.into()),
            "Array" | "ReadonlyArray" | "Set" | "ReadonlySet" => {
                CanonicalType::Array(Box::new(arg(0)))
            }
            "Record" | "Map" | "ReadonlyMap" => {
                CanonicalType::Map(Box::new(arg(0)), Box::new(arg(1)))
            }
            other if other.parse::<f64>().is_ok() => CanonicalType::Number,
            other => CanonicalType::Named(other.to_string()),
        };
        (ty, false)
    }
}

mod py {
    use super::{
        CanonicalField, CanonicalSchema, CanonicalType, blank_comments, last_segment, line_u32,
        split_generic, split_top_level,
    };
    use std::collections::BTreeMap;

    fn indent_of(line: &str) -> usize {
        line.len() - line.trim_start().len()
    }

    pub(super) fn extract(body: &str) -> Result<CanonicalSchema, String> {
        let text = blank_comments(body, true);
        let lines: Vec<&str> = text.lines().collect();
        let (class_idx, header) = lines
            .iter()
            .enumerate()
            .find(|(_, l)| l.trim_start().starts_with("class "))
            .ok_or("not a Python `class` (only annotated classes have a canonical schema)")?;
        let after = header.trim_start()["class ".len()..].trim_start();
        let name: String = after
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() {
            return Err("`class` without a name".into());
        }
        let total_false = header.replace(' ', "").contains("total=False");
        let class_indent = indent_of(header);
        let mut body_indent: Option<usize> = None;
        let mut fields = BTreeMap::new();
        let mut skip_deeper_than: Option<usize> = None;
        let mut in_docstring: Option<&str> = None;
        for (i, raw) in lines.iter().enumerate().skip(class_idx + 1) {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let ind = indent_of(raw);
            if ind <= class_indent {
                break;
            }
            if let Some(q) = in_docstring {
                if trimmed.contains(q) {
                    in_docstring = None;
                }
                continue;
            }
            if let Some(limit) = skip_deeper_than {
                if ind > limit {
                    continue;
                }
                skip_deeper_than = None;
            }
            let bi = *body_indent.get_or_insert(ind);
            if ind != bi {
                continue;
            }
            if let Some(q) = ["\"\"\"", "'''"]
                .into_iter()
                .find(|q| trimmed.starts_with(q))
            {
                if trimmed.len() < 6 || !trimmed[3..].contains(q) {
                    in_docstring = Some(q);
                }
                continue;
            }
            if trimmed.starts_with('@')
                || trimmed.starts_with("def ")
                || trimmed.starts_with("async def ")
                || trimmed.starts_with("class ")
            {
                skip_deeper_than = Some(bi);
                continue;
            }
            if trimmed == "pass" || trimmed == "..." || trimmed.starts_with("model_config") {
                continue;
            }
            let segs = split_top_level(trimmed, b":");
            if segs.len() < 2 {
                // Plain assignments (`x = 1`) are class attributes, not fields.
                continue;
            }
            let fname = segs[0].0.trim();
            if !fname.chars().all(|c| c.is_alphanumeric() || c == '_') || fname.is_empty() {
                return Err(format!(
                    "cannot read field declaration `{trimmed}` in `{name}`"
                ));
            }
            let ann_and_default = &trimmed[segs[0].0.len() + 1..];
            let ann = split_top_level(ann_and_default, b"=")
                .first()
                .map_or(ann_and_default, |(s, _)| s)
                .trim();
            if ann.starts_with("ClassVar") || ann.contains(".ClassVar") {
                continue;
            }
            let (ty, optional) = parse_type(ann);
            fields.insert(
                fname.to_string(),
                CanonicalField {
                    ty,
                    optional: optional || total_false,
                    line: line_u32(i),
                },
            );
        }
        if fields.is_empty() {
            return Err(format!("class `{name}` declares no annotated fields"));
        }
        Ok(CanonicalSchema {
            type_name: name,
            fields,
        })
    }

    /// Python annotation → `(canonical, optional)`.
    pub(super) fn parse_type(raw: &str) -> (CanonicalType, bool) {
        let t = raw.trim();
        let unq = t.trim_matches(|c| c == '"' || c == '\'');
        if unq.len() != t.len() {
            return parse_type(unq);
        }
        let parts: Vec<String> = split_top_level(t, b"|")
            .into_iter()
            .map(|(s, _)| s.trim().to_string())
            .collect();
        if parts.len() > 1 {
            return union(&parts, t);
        }
        let (head, args) = split_generic(t);
        let arg = |i: usize| {
            args.get(i)
                .map_or(CanonicalType::Unknown("?".into()), |a| parse_type(a).0)
        };
        let ty = match last_segment(&head) {
            "int" => CanonicalType::Int,
            "float" => CanonicalType::Float,
            "str" => CanonicalType::String,
            "bool" => CanonicalType::Bool,
            "Optional" => return (arg(0), true),
            "NotRequired" => return (parse_type(args.first().map_or("", String::as_str)).0, true),
            "Required" | "Annotated" | "Final" => {
                return parse_type(args.first().map_or("", String::as_str));
            }
            "Union" => return union(&args, t),
            "list" | "List" | "Sequence" | "set" | "Set" | "frozenset" | "FrozenSet"
            | "Iterable" => CanonicalType::Array(Box::new(arg(0))),
            "tuple" | "Tuple" if args.len() == 2 && args[1] == "..." => {
                CanonicalType::Array(Box::new(arg(0)))
            }
            "dict" | "Dict" | "Mapping" => CanonicalType::Map(Box::new(arg(0)), Box::new(arg(1))),
            "Literal" if !args.is_empty() => {
                if args
                    .iter()
                    .all(|a| a.starts_with('"') || a.starts_with('\''))
                {
                    CanonicalType::String
                } else if args.iter().all(|a| a.parse::<i64>().is_ok()) {
                    CanonicalType::Int
                } else {
                    CanonicalType::Unknown(t.to_string())
                }
            }
            "Any" | "object" => CanonicalType::Unknown(super::ANY.into()),
            "None" => CanonicalType::Unknown("null".into()),
            other => CanonicalType::Named(other.to_string()),
        };
        (ty, false)
    }

    fn union(parts: &[String], whole: &str) -> (CanonicalType, bool) {
        let nullable = parts.iter().any(|p| p == "None");
        let rest: Vec<&String> = parts.iter().filter(|p| *p != "None").collect();
        let ty = match rest.as_slice() {
            [] => CanonicalType::Unknown("null".into()),
            [one] => parse_type(one).0,
            _ => CanonicalType::Unknown(whole.to_string()),
        };
        (ty, nullable)
    }
}

/// HTTP endpoint bridge: links a client request in one language (a TypeScript / JavaScript
/// `fetch`, `axios` or Angular `HttpClient` call) to the server route that serves it in another
/// (a Laravel `Route::get(...)`, ...) through a canonical endpoint key such as
/// `http:GET:/api/projects/*/assets`, as an [`EdgeKind::CrossLangContract`] edge from the calling
/// symbol to the route symbol (so `callers` of a route lists its clients).
///
/// - **Providers** come from contract surfaces: every line `<VERB> /<uri> -> <action>` (the route
///   table the PHP adapter appends; `ANY` = every method, `GET|HEAD` lists expand). Any adapter
///   that emits the same lines for its framework's routes is bridged with no engine change.
/// - **Consumers** come from TypeScript / JavaScript bodies, read by a small comment- and
///   string-aware scanner: `fetch` / `$fetch` / `ofetch` / `ky` / `got` / `useFetch(url, { method })`,
///   `axios(url | config)`, any `<receiver>.get|post|put|patch|delete|head|options<T>(url, ...)`
///   and `<receiver>.request(...)`. The URL is a string, a template literal, a `+` concatenation
///   or a local `const` holding one; it must contain a literal path.
/// - **Keys**: the method is uppercased (`*` when unknown); the origin, a leading base-URL
///   interpolation (`${this.apiUrl}`), the query and the hash are dropped; `{p}`, `{p?}`, `:p`,
///   `${expr}` segments become `*`; empty segments (trailing `/`) vanish.
/// - **Matching**: segment by segment, a route `*` accepts any segment, a client `*` only a route
///   `*`, literals must be equal, and at least one literal must agree (so a catch-all `/{any}`
///   never matches). The most specific routes win. Only when no route matches the path as
///   written, the routes under an `/api` (`/api/v<N>`) mount are tried without it, for clients
///   whose base URL hides the mount (`apiClient.get('/projects')`).
/// - An edge exists only when a live provider matches, so a call to an external or unknown URL
///   never produces an edge or a diagnostic.
pub mod http {
    use super::SymbolVersion;
    use sace_model::{DependencyEdge, EdgeKind, Snapshot, SymbolId};
    use std::collections::{BTreeMap, BTreeSet};

    /// Methods a route or a call can name; anything else (`ANY`, a non-literal) is `*`.
    const METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];
    /// Member calls named after their HTTP method (`axios.get`, `this.http.post<T>`).
    const VERB_CALLS: &[&str] = &["get", "post", "put", "patch", "delete", "head", "options"];
    /// Plain calls with `fetch` semantics: `(url, { method })`, `GET` by default.
    const FETCH_CALLS: &[&str] = &["fetch", "$fetch", "ofetch", "useFetch", "ky", "got"];
    /// Languages whose bodies are scanned for client calls.
    const CONSUMER_LANGUAGES: &[&str] = &["typescript", "javascript"];
    /// Languages whose contract surfaces are prose or data, never a route table.
    const NON_CODE_LANGUAGES: &[&str] = &["markdown", "config", "html", "css", "sql"];
    /// Stand-in for one interpolated / parameter part of a URL while it is normalized.
    const PARAM: char = '\u{1}';
    /// Nesting bound of `${ `...` }` templates (deeper input is skipped flat, never recursed).
    const MAX_TEMPLATE_DEPTH: usize = 32;

    /// One HTTP endpoint: a route a provider serves or a request a consumer makes.
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
    pub struct Endpoint {
        /// Uppercase method, or `*` (any).
        pub method: String,
        /// Canonical path: `/`-joined segments, `*` for each parameter.
        pub path: String,
    }

    impl Endpoint {
        /// The canonical contract key, e.g. `http:GET:/api/projects/*/assets`.
        pub fn key(&self) -> String {
            format!("http:{}:{}", self.method, self.path)
        }
    }

    /// Uppercase HTTP method, `*` for `ANY` or anything unknown.
    pub fn normalize_method(raw: &str) -> String {
        let m = raw.trim().to_ascii_uppercase();
        if METHODS.contains(&m.as_str()) {
            m
        } else {
            "*".into()
        }
    }

    /// Replace every `${expr}` and `{param}` / `{param?}` with [`PARAM`].
    fn mark_params(raw: &str) -> String {
        let mut out = String::with_capacity(raw.len());
        let mut chars = raw.chars().peekable();
        while let Some(c) = chars.next() {
            let opens = c == '{' || (c == '$' && chars.peek() == Some(&'{'));
            if !opens {
                out.push(c);
                continue;
            }
            if c == '$' {
                chars.next();
            }
            let mut depth = 1usize;
            for n in chars.by_ref() {
                if n == '{' {
                    depth += 1;
                } else if n == '}' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
            }
            out.push(PARAM);
        }
        out
    }

    /// Canonical path of a URL or route template (see the module docs); `None` when only a
    /// base-URL interpolation is left (`${url}`).
    pub fn normalize_path(raw: &str) -> Option<String> {
        let marked = mark_params(raw);
        let mut rest = marked.trim();
        if let Some(r) = rest
            .strip_prefix("https://")
            .or_else(|| rest.strip_prefix("http://"))
            .or_else(|| rest.strip_prefix("//"))
        {
            rest = r.find('/').map_or("", |i| &r[i..]);
        }
        let had_base = rest.starts_with(PARAM);
        rest = rest.trim_start_matches(PARAM);
        let rest = &rest[..rest.find(['?', '#']).unwrap_or(rest.len())];
        if had_base && rest.is_empty() {
            return None;
        }
        let segments: Vec<&str> = rest
            .split('/')
            .filter(|s| !s.is_empty())
            .map(|s| {
                if s.contains(PARAM)
                    || (s.len() > 1 && s.starts_with(':'))
                    || (s.len() > 2 && s.starts_with('<') && s.ends_with('>'))
                {
                    "*"
                } else {
                    s
                }
            })
            .collect();
        Some(format!("/{}", segments.join("/")))
    }

    /// The canonical key of `method` + `url` (any client URL or server route template).
    pub fn canonical_key(method: &str, url: &str) -> Option<String> {
        normalize_path(url).map(|path| {
            Endpoint {
                method: normalize_method(method),
                path,
            }
            .key()
        })
    }

    /// `uri` plus one variant per trailing optional `{param?}` segment left out.
    fn optional_variants(uri: &str) -> Vec<String> {
        let mut out = vec![uri.to_string()];
        let mut cur = uri.trim_end_matches('/');
        while let Some((head, last)) = cur.rsplit_once('/') {
            if !(last.starts_with('{') && last.ends_with("?}")) {
                break;
            }
            cur = head;
            out.push(if cur.is_empty() {
                "/".into()
            } else {
                cur.into()
            });
        }
        out
    }

    /// The routes `sv` serves: one endpoint per `<VERB> /<uri> -> <action>` line of its contract
    /// surface (`GET|HEAD` lists and trailing optional `{param?}` segments expand), plus one per
    /// `provides http:<VERB>:<path>` boundary line (see [`crate::bridges`]).
    pub fn provider_endpoints(sv: &SymbolVersion) -> Vec<Endpoint> {
        let surface = &sv.contract.surface;
        if !sv.alive
            || NON_CODE_LANGUAGES.contains(&sv.language.as_str())
            || !(surface.contains(" -> ") || surface.contains("provides http:"))
        {
            return Vec::new();
        }
        let mut out = BTreeSet::new();
        for line in surface.lines() {
            if let Some(key) = line.trim().strip_prefix("provides ") {
                if let Some((method, path)) = crate::bridges::normalize_key(key)
                    .as_deref()
                    .and_then(|k| k.strip_prefix("http:"))
                    .and_then(|k| k.split_once(':'))
                {
                    out.insert(Endpoint {
                        method: method.to_string(),
                        path: path.to_string(),
                    });
                }
                continue;
            }
            let Some((head, _action)) = line.split_once(" -> ") else {
                continue;
            };
            let Some((verbs, uri)) = head.trim().split_once(' ') else {
                continue;
            };
            let uri = uri.trim();
            if !uri.starts_with('/')
                || uri.contains(char::is_whitespace)
                || !verbs.split('|').all(|v| v == "ANY" || METHODS.contains(&v))
            {
                continue;
            }
            for verb in verbs.split('|') {
                for variant in optional_variants(uri) {
                    if let Some(path) = normalize_path(&variant) {
                        out.insert(Endpoint {
                            method: normalize_method(verb),
                            path,
                        });
                    }
                }
            }
        }
        out.into_iter().collect()
    }

    // ─── Client-call scanner ───────────────────────────────────────────────────────────────

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Tok {
        Ident(String),
        /// A string or template literal (each `${...}` replaced by [`PARAM`]).
        Str(String),
        Punct(char),
    }

    fn is_ident(c: char) -> bool {
        c.is_alphanumeric() || c == '_' || c == '$'
    }

    /// Read a `'` / `"` string starting after its quote; returns `(text, index past it)`. An
    /// unterminated string ends at the line break.
    fn read_quoted(chars: &[char], mut i: usize, quote: char) -> (String, usize) {
        let mut s = String::new();
        while let Some(&c) = chars.get(i) {
            i += 1;
            if c == '\\' {
                if let Some(&n) = chars.get(i) {
                    s.push(n);
                    i += 1;
                }
            } else if c == quote || c == '\n' {
                break;
            } else {
                s.push(c);
            }
        }
        (s, i)
    }

    /// Read a template literal starting after its backtick.
    fn read_template(chars: &[char], mut i: usize, depth: usize) -> (String, usize) {
        let mut s = String::new();
        while let Some(&c) = chars.get(i) {
            i += 1;
            if c == '\\' {
                if let Some(&n) = chars.get(i) {
                    s.push(n);
                    i += 1;
                }
            } else if c == '`' {
                break;
            } else if c == '$' && chars.get(i) == Some(&'{') {
                i = skip_interpolation(chars, i + 1, depth + 1);
                s.push(PARAM);
            } else {
                s.push(c);
            }
        }
        (s, i)
    }

    /// Index just past the `}` closing the `${` expression whose body starts at `i`.
    fn skip_interpolation(chars: &[char], mut i: usize, depth: usize) -> usize {
        let mut braces = 1usize;
        while let Some(&c) = chars.get(i) {
            i += 1;
            match c {
                '{' => braces += 1,
                '}' => {
                    braces -= 1;
                    if braces == 0 {
                        break;
                    }
                }
                '\'' | '"' => i = read_quoted(chars, i, c).1,
                '`' if depth < MAX_TEMPLATE_DEPTH => i = read_template(chars, i, depth).1,
                _ => {}
            }
        }
        i
    }

    fn tokenize(body: &str) -> Vec<Tok> {
        let chars: Vec<char> = body.chars().collect();
        let mut out = Vec::new();
        let mut i = 0;
        while let Some(&c) = chars.get(i) {
            let next = chars.get(i + 1).copied();
            if c.is_whitespace() {
                i += 1;
            } else if c == '/' && next == Some('/') {
                while chars.get(i).is_some_and(|c| *c != '\n') {
                    i += 1;
                }
            } else if c == '/' && next == Some('*') {
                i += 2;
                while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                    i += 1;
                }
                i += 2;
            } else if c == '\'' || c == '"' {
                let (s, end) = read_quoted(&chars, i + 1, c);
                out.push(Tok::Str(s));
                i = end;
            } else if c == '`' {
                let (s, end) = read_template(&chars, i + 1, 0);
                out.push(Tok::Str(s));
                i = end;
            } else if is_ident(c) {
                let start = i;
                while chars.get(i).is_some_and(|c| is_ident(*c)) {
                    i += 1;
                }
                out.push(Tok::Ident(chars[start..i].iter().collect()));
            } else {
                out.push(Tok::Punct(c));
                i += 1;
            }
        }
        out
    }

    /// Index of the `(` opening a call whose callee ends just before `at` (an optional generic
    /// argument list `<T[]>` in between).
    fn call_open(toks: &[Tok], at: usize) -> Option<usize> {
        let mut i = at;
        if toks.get(i) == Some(&Tok::Punct('<')) {
            let mut depth = 0usize;
            loop {
                match toks.get(i)? {
                    Tok::Punct('<') => depth += 1,
                    Tok::Punct('>') => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    Tok::Punct(';' | '(' | ')' | '{' | '}') => return None,
                    _ => {}
                }
                i += 1;
            }
            i += 1;
        }
        (toks.get(i) == Some(&Tok::Punct('('))).then_some(i)
    }

    /// The top-level arguments of the call whose `(` is at `open`.
    fn call_args(toks: &[Tok], open: usize) -> Vec<&[Tok]> {
        let mut out = Vec::new();
        let mut depth = 0usize;
        let mut start = open + 1;
        for (i, t) in toks.iter().enumerate().skip(open) {
            match t {
                Tok::Punct('(' | '[' | '{') => depth += 1,
                Tok::Punct(')' | ']' | '}') => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        if let Some(arg) = toks.get(start..i).filter(|a| !a.is_empty()) {
                            out.push(arg);
                        }
                        return out;
                    }
                }
                Tok::Punct(',') if depth == 1 => {
                    out.push(toks.get(start..i).unwrap_or_default());
                    start = i + 1;
                }
                _ => {}
            }
        }
        out
    }

    /// Whether `url` (after a leading base interpolation) reads as an HTTP URL or path.
    fn looks_like_url(url: &str) -> bool {
        let t = url.trim_start_matches(PARAM);
        if t.starts_with('/') || t.starts_with("http://") || t.starts_with("https://") {
            return true;
        }
        t.contains('/')
            && !t.contains("://")
            && !t.contains(char::is_whitespace)
            && t.chars().next().is_some_and(char::is_alphanumeric)
    }

    /// The URL an argument spells: strings, templates, `+` concatenations and names of local
    /// string `consts`; any other operand is a parameter. `None` unless a literal part is a URL.
    fn url_of(arg: &[Tok], consts: &BTreeMap<String, String>) -> Option<String> {
        let mut url = String::new();
        let mut literal = false;
        for part in arg.split(|t| *t == Tok::Punct('+')) {
            match part {
                [] => return None,
                [Tok::Str(s)] => {
                    url.push_str(s);
                    literal = true;
                }
                [Tok::Ident(id)] => match consts.get(id) {
                    Some(v) => {
                        url.push_str(v);
                        literal = true;
                    }
                    None => url.push(PARAM),
                },
                _ => url.push(PARAM),
            }
        }
        (literal && looks_like_url(&url)).then_some(url)
    }

    /// The value tokens of property `key` of the object literal `obj` (`{ key: value, ... }`).
    fn prop<'a>(obj: &'a [Tok], key: &str) -> Option<&'a [Tok]> {
        let mut depth = 0usize;
        for (i, t) in obj.iter().enumerate() {
            match t {
                Tok::Punct('{' | '(' | '[') => depth += 1,
                Tok::Punct('}' | ')' | ']') => depth = depth.saturating_sub(1),
                Tok::Ident(k) | Tok::Str(k)
                    if depth == 1
                        && k == key
                        && obj.get(i + 1) == Some(&Tok::Punct(':'))
                        && matches!(
                            i.checked_sub(1).and_then(|p| obj.get(p)),
                            Some(Tok::Punct('{' | ','))
                        ) =>
                {
                    let start = i + 2;
                    let mut inner = 0usize;
                    let mut end = start;
                    while let Some(v) = obj.get(end) {
                        match v {
                            Tok::Punct('{' | '(' | '[') => inner += 1,
                            Tok::Punct('}' | ')' | ']' | ',') if inner == 0 => break,
                            Tok::Punct('}' | ')' | ']') => inner -= 1,
                            _ => {}
                        }
                        end += 1;
                    }
                    return obj.get(start..end);
                }
                _ => {}
            }
        }
        None
    }

    fn is_object(arg: &[Tok]) -> bool {
        arg.first() == Some(&Tok::Punct('{'))
    }

    /// The method an object-literal options argument sets: its literal `method`, `GET` when it
    /// sets none, `None` (unknown) when it is not an object literal, spreads other options or
    /// sets a non-literal method.
    fn option_method(arg: &[Tok]) -> Option<String> {
        if !is_object(arg) {
            return None;
        }
        match prop(arg, "method") {
            Some([Tok::Str(m)]) => Some(m.clone()),
            Some(_) => None,
            None => {
                let spread = arg
                    .windows(3)
                    .any(|w| w.iter().all(|t| *t == Tok::Punct('.')));
                let shorthand = arg.iter().any(|t| *t == Tok::Ident("method".into()));
                (!spread && !shorthand).then(|| "GET".into())
            }
        }
    }

    /// `(url, { method })` calls: `fetch` and friends, `axios(url, config)`.
    fn fetch_call(args: &[&[Tok]], consts: &BTreeMap<String, String>) -> Option<(String, String)> {
        let url = url_of(args.first()?, consts)?;
        let method = args.get(1).map_or_else(
            || "GET".to_string(),
            |init| option_method(init).unwrap_or_else(|| "*".into()),
        );
        Some((method, url))
    }

    /// A request-config object (`{ url, method }`, `GET` by default).
    fn config_call(config: &[Tok], consts: &BTreeMap<String, String>) -> Option<(String, String)> {
        let url = url_of(prop(config, "url")?, consts)?;
        Some((option_method(config).unwrap_or_else(|| "*".into()), url))
    }

    /// `.request('GET', url)` (Angular), `.request({ url, method })` (axios), `.request(url, init)`.
    fn request_call(
        args: &[&[Tok]],
        consts: &BTreeMap<String, String>,
    ) -> Option<(String, String)> {
        match args.first()? {
            [Tok::Str(m)] if METHODS.contains(&m.to_ascii_uppercase().as_str()) => {
                Some((m.clone(), url_of(args.get(1)?, consts)?))
            }
            first if is_object(first) => config_call(first, consts),
            first => Some((
                args.get(1)
                    .and_then(|init| option_method(init))
                    .unwrap_or_else(|| "*".into()),
                url_of(first, consts)?,
            )),
        }
    }

    /// `const|let|var <name> = <string expression>` declarations of `toks` (first one wins).
    fn string_consts(toks: &[Tok]) -> BTreeMap<String, String> {
        let none = BTreeMap::new();
        let mut out = BTreeMap::new();
        for (i, t) in toks.iter().enumerate() {
            if !matches!(t, Tok::Ident(k) if matches!(k.as_str(), "const" | "let" | "var")) {
                continue;
            }
            let Some(Tok::Ident(name)) = toks.get(i + 1) else {
                continue;
            };
            let Some(eq) = toks
                .iter()
                .enumerate()
                .skip(i + 2)
                .take(16)
                .take_while(|(_, t)| **t != Tok::Punct(';'))
                .find(|(_, t)| **t == Tok::Punct('='))
                .map(|(j, _)| j)
            else {
                continue;
            };
            let rest = toks.get(eq + 1..).unwrap_or_default();
            if rest.first() == Some(&Tok::Punct('>')) || rest.first() == Some(&Tok::Punct('=')) {
                continue;
            }
            let end = rest
                .iter()
                .position(|t| match t {
                    Tok::Punct(';' | ',' | ')' | '}') => true,
                    Tok::Ident(k) => matches!(
                        k.as_str(),
                        "const" | "let" | "var" | "return" | "await" | "if" | "for"
                    ),
                    _ => false,
                })
                .unwrap_or(rest.len());
            if let Some(url) = rest.get(..end).and_then(|value| url_of(value, &none)) {
                out.entry(name.clone()).or_insert(url);
            }
        }
        out
    }

    /// Normalize one scanned call (a trailing `${...}` glued to a literal is a query suffix).
    fn endpoint(method: &str, url: &str) -> Option<Endpoint> {
        let mut url = url;
        if let Some(head) = url.strip_suffix(PARAM)
            && !head.is_empty()
            && !head.ends_with('/')
            && !head.ends_with(PARAM)
        {
            url = head;
        }
        let path = normalize_path(url)?;
        if path.split('/').all(|s| s.is_empty() || s == "*") {
            return None;
        }
        Some(Endpoint {
            method: normalize_method(method),
            path,
        })
    }

    /// Every HTTP request a TypeScript / JavaScript body makes (see the module docs), sorted.
    pub fn calls_in_body(body: &str) -> Vec<Endpoint> {
        let toks = tokenize(body);
        let consts = string_consts(&toks);
        let mut out = BTreeSet::new();
        for (i, t) in toks.iter().enumerate() {
            let Tok::Ident(name) = t else {
                continue;
            };
            let member = i
                .checked_sub(1)
                .is_some_and(|p| toks.get(p) == Some(&Tok::Punct('.')));
            let Some(open) = call_open(&toks, i + 1) else {
                continue;
            };
            let args = call_args(&toks, open);
            let name = name.as_str();
            let call = if member && VERB_CALLS.contains(&name) {
                url_of(args.first().copied().unwrap_or_default(), &consts)
                    .map(|url| (name.to_string(), url))
            } else if member && name == "request" {
                request_call(&args, &consts)
            } else if !member && FETCH_CALLS.contains(&name) {
                fetch_call(&args, &consts)
            } else if !member && name == "axios" {
                match args.first() {
                    Some(first) if is_object(first) => config_call(first, &consts),
                    _ => fetch_call(&args, &consts),
                }
            } else {
                None
            };
            if let Some((method, url)) = call
                && let Some(ep) = endpoint(&method, &url)
            {
                out.insert(ep);
            }
        }
        out.into_iter().collect()
    }

    /// The HTTP requests `sv` makes ([`calls_in_body`] of a live TypeScript / JavaScript symbol).
    pub fn consumer_endpoints(sv: &SymbolVersion) -> Vec<Endpoint> {
        let body = &sv.body;
        if !sv.alive
            || !CONSUMER_LANGUAGES.contains(&sv.language.as_str())
            || !body.contains('(')
            || !body.contains('/')
            || !(body.contains('\'') || body.contains('"') || body.contains('`'))
        {
            return Vec::new();
        }
        calls_in_body(body)
    }

    // ─── Matching ──────────────────────────────────────────────────────────────────────────

    fn segments(path: &str) -> Vec<&str> {
        path.split('/').filter(|s| !s.is_empty()).collect()
    }

    /// Literal segments a route path and a client path agree on, `None` when the route cannot
    /// serve the path (or agrees on no literal at all).
    fn path_score(route: &[&str], client: &[&str]) -> Option<usize> {
        if route.len() != client.len() {
            return None;
        }
        let mut score = 0;
        for (r, c) in route.iter().zip(client) {
            if *r == "*" {
                continue;
            }
            if r != c {
                return None;
            }
            score += 1;
        }
        (score > 0).then_some(score)
    }

    fn methods_match(route: &str, client: &str) -> bool {
        route == "*" || client == "*" || route == client || (route == "GET" && client == "HEAD")
    }

    /// Lengths of the `/api` / `/api/v<N>` mounts `route` starts with.
    fn mounts(route: &[&str]) -> Vec<usize> {
        let mut out = Vec::new();
        if route.first() == Some(&"api") {
            out.push(1);
            if route.get(1).is_some_and(|v| {
                v.len() > 1 && v.starts_with('v') && v[1..].chars().all(|c| c.is_ascii_digit())
            }) {
                out.push(2);
            }
        }
        out
    }

    /// The most specific routes of `providers` serving `client` (see the module docs).
    pub fn resolve(providers: &[(SymbolId, Endpoint)], client: &Endpoint) -> BTreeSet<SymbolId> {
        let c = segments(&client.path);
        let best = |unmounted: bool| {
            let mut top = 0usize;
            let mut hits = BTreeSet::new();
            for (sid, route) in providers {
                if !methods_match(&route.method, &client.method) {
                    continue;
                }
                let r = segments(&route.path);
                let offsets = if unmounted { mounts(&r) } else { vec![0] };
                for off in offsets {
                    let Some(score) = r.get(off..).and_then(|rest| path_score(rest, &c)) else {
                        continue;
                    };
                    if score > top {
                        top = score;
                        hits.clear();
                    }
                    if score == top {
                        hits.insert(sid.clone());
                    }
                }
            }
            hits
        };
        let exact = best(false);
        if !exact.is_empty() || c.first() == Some(&"api") {
            return exact;
        }
        best(true)
    }

    /// Every route of every live symbol of `snapshot`, as `(provider, endpoint)` pairs.
    pub fn provider_index(snapshot: &Snapshot) -> Vec<(SymbolId, Endpoint)> {
        snapshot
            .live_symbols()
            .flat_map(|(sid, sv)| {
                provider_endpoints(sv)
                    .into_iter()
                    .map(move |e| (sid.clone(), e))
            })
            .collect()
    }

    fn edges_to(
        providers: &[(SymbolId, Endpoint)],
        consumer: &SymbolId,
        calls: &[Endpoint],
    ) -> BTreeSet<DependencyEdge> {
        calls
            .iter()
            .flat_map(|c| resolve(providers, c))
            .filter(|p| p != consumer)
            .map(|to| DependencyEdge {
                to,
                kind: EdgeKind::CrossLangContract,
            })
            .collect()
    }

    /// The `CrossLangContract` edges from `symbol` to every live route of `snapshot` one of its
    /// HTTP calls reaches.
    pub fn consumer_edges(snapshot: &Snapshot, symbol: &SymbolVersion) -> BTreeSet<DependencyEdge> {
        let calls = consumer_endpoints(symbol);
        if calls.is_empty() {
            return BTreeSet::new();
        }
        edges_to(&provider_index(snapshot), &symbol.symbol_id, &calls)
    }

    /// Add the HTTP edges of every live consumer of `snapshot` to `updates` (one provider index
    /// for the whole snapshot).
    pub fn link_all(
        snapshot: &Snapshot,
        updates: &mut BTreeMap<SymbolId, BTreeSet<DependencyEdge>>,
    ) {
        let providers = provider_index(snapshot);
        if providers.is_empty() {
            return;
        }
        for (sid, sv) in snapshot.live_symbols() {
            let calls = consumer_endpoints(sv);
            if calls.is_empty() {
                continue;
            }
            let edges = edges_to(&providers, sid, &calls);
            if !edges.is_empty() {
                updates.entry(sid.clone()).or_default().extend(edges);
            }
        }
    }

    /// Body substrings locating the routes `sv`'s calls may reach: the last literal segment of
    /// each call path as a route definition quotes it (`/assets'`, `'projects.assets'`,
    /// `'assets/{asset}'`, ...), so the store pulls a brand-new client's routes into its slice.
    pub fn seed_patterns(sv: &SymbolVersion) -> Vec<String> {
        let mut out = BTreeSet::new();
        for ep in consumer_endpoints(sv) {
            out.extend(path_seeds(&ep.path));
        }
        out.into_iter().collect()
    }

    /// Body substrings a route definition serving canonical `path` quotes: its last literal
    /// segment in every route-table spelling (`'/x'`, `"x/{id}"`, `/x/:id`, `/x/<id>`, ...).
    pub fn path_seeds(path: &str) -> Vec<String> {
        let mut out = Vec::new();
        let Some(last) = segments(path).into_iter().rev().find(|s| *s != "*") else {
            return out;
        };
        for q in ['\'', '"'] {
            out.push(format!("/{last}{q}"));
            out.push(format!(".{last}{q}"));
            out.push(format!("{q}{last}{q}"));
            out.push(format!("{q}{last}/"));
        }
        out.push(format!("/{last}/{{"));
        out.push(format!("/{last}/:"));
        out.push(format!("/{last}/<"));
        out
    }
}

#[cfg(test)]
mod http_tests {
    use super::http::{self, Endpoint};
    use super::{contract_impacted, contract_peer_patterns, link_all_contract_edges};
    use super::{extract_contract_edges, validate_cross_lang_contracts};
    use sace_model::{Container, Contract, EdgeKind, Snapshot, SymbolId, SymbolVersion};
    use std::collections::{BTreeMap, BTreeSet};

    fn sym(id: &str, language: &str, body: &str, surface: &str) -> SymbolVersion {
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: language.into(),
            kind: "function".into(),
            display_name: id.into(),
            namespace: "value".into(),
            container_id: format!("ctr_{language}"),
            parent_id: None,
            visibility: "exported".into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new(language, surface),
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        sv
    }

    fn ts(id: &str, body: &str) -> SymbolVersion {
        sym(id, "typescript", body, "")
    }

    /// A Laravel route statement exactly as the PHP adapter stores it (`Routes::surface`).
    fn route(id: &str, body: &str, surface: &str) -> SymbolVersion {
        sym(id, "php", body, surface)
    }

    fn snapshot(syms: Vec<SymbolVersion>) -> Snapshot {
        let mut containers = BTreeMap::new();
        let mut symbols = BTreeMap::new();
        for sv in syms {
            containers
                .entry(sv.container_id.clone())
                .or_insert_with(|| {
                    let mut c = Container::new(
                        sv.container_id.clone(),
                        sv.language.clone(),
                        "module",
                        format!("{}.src", sv.container_id),
                        false,
                    );
                    c.members.clear();
                    c
                })
                .members
                .push(sv.symbol_id.clone());
            symbols.insert(sv.symbol_id.clone(), sv);
        }
        let mut s = Snapshot::from_maps(symbols, containers);
        link_all_contract_edges(&mut s);
        s.compute_id();
        s
    }

    fn targets(snap: &Snapshot, id: &str) -> BTreeSet<SymbolId> {
        snap.symbols[id]
            .refs
            .iter()
            .filter(|e| e.kind == EdgeKind::CrossLangContract)
            .map(|e| e.to.clone())
            .collect()
    }

    fn ids(list: &[&str]) -> BTreeSet<SymbolId> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    fn keys(body: &str) -> Vec<String> {
        http::calls_in_body(body)
            .iter()
            .map(Endpoint::key)
            .collect()
    }

    const ASSETS: &str = "http:GET:/api/projects/*/assets";

    #[test]
    fn canonical_keys_normalize_methods_origins_params_query_and_slashes() {
        for (method, url) in [
            ("GET", "/api/projects/{project}/assets"),
            ("get", "/api/projects/{project?}/assets/"),
            ("Get", "/api/projects/:projectId/assets"),
            ("GET", "/api/projects/${projectId}/assets"),
            ("GET", "/api/projects/${encodeURIComponent(id)}/assets"),
            (
                "GET",
                "https://example.com/api/projects/${id}/assets?page=2#top",
            ),
            ("GET", "http://localhost:8000/api//projects/7x/../assets"),
            ("GET", "${baseUrl}/api/projects/${p.id}/assets"),
            (
                "GET",
                "${this.apiUrl}/api/projects/{project}/assets?include=meta",
            ),
            ("GET", "//cdn.example.com/api/projects/{p}/assets"),
        ] {
            let key = http::canonical_key(method, url);
            if url.contains("7x") {
                // Literal segments are kept as written (no `..` resolution, no guessing).
                assert_eq!(key.as_deref(), Some("http:GET:/api/projects/7x/../assets"));
            } else {
                assert_eq!(key.as_deref(), Some(ASSETS), "{method} {url}");
            }
        }
        assert_eq!(http::canonical_key("ANY", "/").as_deref(), Some("http:*:/"));
        assert_eq!(
            http::canonical_key("frob", "api/v1/me/").as_deref(),
            Some("http:*:/api/v1/me")
        );
        assert_eq!(
            http::canonical_key("delete", "/users/:id").as_deref(),
            Some("http:DELETE:/users/*")
        );
        assert_eq!(http::canonical_key("GET", "${url}"), None);
        assert_eq!(http::canonical_key("GET", "${base}?q=1"), None);
    }

    #[test]
    fn provider_endpoints_read_route_lines_of_any_code_contract() {
        let r = route(
            "stmt",
            "Route::apiResource('posts', PostController::class);",
            "DELETE /api/posts/{post} -> App\\Http\\Controllers\\PostController@destroy [posts.destroy]\n\
             GET /api/posts -> App\\Http\\Controllers\\PostController@index [posts.index]\n\
             GET|HEAD /api/posts/{post}/{slug?} -> Closure\n\
             ANY /fallback -> Closure\n\
             pub fn helper(x: u32) -> u32\n\
             GET relative -> Closure",
        );
        let got: Vec<String> = http::provider_endpoints(&r)
            .iter()
            .map(Endpoint::key)
            .collect();
        assert_eq!(
            got,
            vec![
                "http:*:/fallback",
                "http:DELETE:/api/posts/*",
                "http:GET:/api/posts",
                "http:GET:/api/posts/*",
                "http:GET:/api/posts/*/*",
                "http:HEAD:/api/posts/*",
                "http:HEAD:/api/posts/*/*",
            ]
        );
        // Prose / data surfaces are never route tables.
        let md = sym("doc", "markdown", "", "GET /api/posts -> list posts");
        assert!(http::provider_endpoints(&md).is_empty());
        let mut dead = r.clone();
        dead.alive = false;
        assert!(http::provider_endpoints(&dead).is_empty());
    }

    #[test]
    fn client_calls_fetch_axios_angular_request_and_concatenation() {
        assert_eq!(
            keys(
                "export async function fetchProjectAssets(projectId: number): Promise<Asset[]> {\n  \
                 const res = await fetch(`/api/projects/${projectId}/assets`);\n  return res.json();\n}"
            ),
            vec![ASSETS]
        );
        assert_eq!(
            keys("fetch('/api/projects', { method: 'POST', body: JSON.stringify(p) })"),
            vec!["http:POST:/api/projects"]
        );
        assert_eq!(
            keys("fetch(\"/api/projects\", { headers: { Accept: 'x' } })"),
            vec!["http:GET:/api/projects"]
        );
        // Non-literal or spread options: the method is unknown (`*`), never guessed.
        assert_eq!(keys("fetch('/api/a', opts)"), vec!["http:*:/api/a"]);
        assert_eq!(keys("fetch('/api/a', { ...opts })"), vec!["http:*:/api/a"]);
        assert_eq!(keys("fetch('/api/a', { method })"), vec!["http:*:/api/a"]);
        assert_eq!(
            keys("return axios.post('/api/projects/' + id + '/assets', data);"),
            vec!["http:POST:/api/projects/*/assets"]
        );
        assert_eq!(
            keys(
                "getAssets(id: number) { return this.http.get<Asset[]>(`${this.apiUrl}/projects/${id}/assets`); }"
            ),
            vec!["http:GET:/projects/*/assets"]
        );
        assert_eq!(
            keys("this.http.request<void>('PATCH', `/api/x/${id}`, { body })"),
            vec!["http:PATCH:/api/x/*"]
        );
        assert_eq!(
            keys("apiClient.request({ url: '/projects/1', method: 'delete' })"),
            vec!["http:DELETE:/projects/1"]
        );
        assert_eq!(
            keys("axios({ method: 'put', url: `/api/a/${id}` })"),
            vec!["http:PUT:/api/a/*"]
        );
        assert_eq!(keys("axios('/api/a')"), vec!["http:GET:/api/a"]);
        assert_eq!(
            keys("const url = `/api/projects/${id}/assets`;\nconst r = await fetch(url);"),
            vec![ASSETS]
        );
        assert_eq!(
            keys("const base = '/api';\nreturn api.delete(base + '/assets/' + id)"),
            vec!["http:DELETE:/api/assets/*"]
        );
        // Query strings and a glued query-suffix interpolation are dropped.
        assert_eq!(
            keys("fetch(`/api/assets?page=${p}`); ky.get(`/api/assets${qs}`)"),
            vec!["http:GET:/api/assets"]
        );
        // External URLs are scanned (unmatched later, so harmless).
        assert_eq!(
            keys("fetch('https://api.github.com/repos/a/b')"),
            vec!["http:GET:/repos/a/b"]
        );
    }

    #[test]
    fn scanner_ignores_comments_strings_non_urls_and_declarations() {
        for body in [
            "// fetch('/api/commented')\n/* axios.get('/api/block') */ return 1;",
            "const s = \"fetch('/api/in-string')\"; const t = 'axios.get(`/api/x`)';",
            "map.get('key'); cache.delete(\"token\"); params.get('a b/c');",
            "async fetch(url: string) { return url; }",
            "fetch(url); axios.get(this.endpoint); http.get(`${base}`);",
            "fetch(`${id}`); api.get('/' + id); api.get(`/${a}/${b}`);",
            "socket.get('ws://host/a'); x.get('./relative/file');",
        ] {
            assert!(
                http::calls_in_body(body).is_empty(),
                "{body}: {:?}",
                keys(body)
            );
        }
    }

    #[test]
    fn scanner_never_panics_on_hostile_input() {
        let deep = format!("fetch(`{}`)", "${`".repeat(5000));
        for body in [
            "fetch(",
            "fetch('/api/€ü/ñ",
            "axios.get<",
            "axios.get<<<<(",
            "`${{{{",
            "fetch(`/a/${'`'}/${\"}\"}`)",
            "/* unterminated",
            "a.get('/x', { method: 'post' ))))",
            "const = ; let x = = '/api/x'; var y =>",
            "é'\u{1}\u{1}/\u{1}(fetch('\u{1}/api/\u{1}'))",
            deep.as_str(),
        ] {
            let _ = http::calls_in_body(body);
            let _ = http::canonical_key("get", body);
        }
    }

    fn laravel() -> Vec<SymbolVersion> {
        vec![
            route(
                "php_assets",
                "Route::get('/projects/{project}/assets', [ProjectAssetController::class, 'index']);",
                "GET /api/projects/{project}/assets -> App\\Http\\Controllers\\ProjectAssetController@index [projects.assets.index]",
            ),
            route(
                "php_featured",
                "Route::get('/projects/featured', FeaturedProjects::class);",
                "GET /api/projects/featured -> App\\Http\\Controllers\\FeaturedProjects@__invoke",
            ),
            route(
                "php_project",
                "Route::get('/projects/{project}', [ProjectController::class, 'show']);",
                "GET /api/projects/{project} -> App\\Http\\Controllers\\ProjectController@show",
            ),
            route(
                "php_spa",
                "Route::get('/{any}', SpaController::class)->where('any', '.*');",
                "GET /{any} -> App\\Http\\Controllers\\SpaController@__invoke",
            ),
        ]
    }

    #[test]
    fn clients_link_to_the_most_specific_matching_route_only() {
        let mut syms = laravel();
        syms.extend([
            ts(
                "fetchProjectAssets",
                "fetch(`/api/projects/${projectId}/assets`)",
            ),
            ts(
                "angularAssets",
                "this.http.get<Asset[]>(`${this.apiUrl}/projects/${id}/assets`)",
            ),
            ts("featured", "fetch('/api/projects/featured')"),
            ts("byId", "fetch(`/api/projects/${id}`)"),
            ts("literalId", "fetch('/api/projects/42/assets?x=1')"),
            ts(
                "postAssets",
                "axios.post(`/api/projects/${id}/assets`, body)",
            ),
            ts("health", "fetch('/health')"),
            ts("external", "fetch('https://api.github.com/repos/a/b')"),
            ts("noCalls", "return 1 + 2;"),
        ]);
        let snap = snapshot(syms);
        assert_eq!(targets(&snap, "fetchProjectAssets"), ids(&["php_assets"]));
        assert_eq!(
            targets(&snap, "angularAssets"),
            ids(&["php_assets"]),
            "base-relative /api"
        );
        assert_eq!(targets(&snap, "featured"), ids(&["php_featured"]));
        assert_eq!(targets(&snap, "byId"), ids(&["php_project"]));
        assert_eq!(targets(&snap, "literalId"), ids(&["php_assets"]));
        // Method mismatch, catch-all `/{any}` and external URLs never link.
        for none in ["postAssets", "health", "external", "noCalls"] {
            assert!(
                targets(&snap, none).is_empty(),
                "{none}: {:?}",
                targets(&snap, none)
            );
        }
        // Providers never get edges; `callers` / impact of a route reach its clients.
        assert!(targets(&snap, "php_assets").is_empty());
        let impacted = contract_impacted(&snap, &"php_assets".to_string());
        assert!(impacted.contains("fetchProjectAssets") && impacted.contains("angularAssets"));
        // HTTP edges never turn into validation diagnostics, matched or not.
        let all: BTreeSet<SymbolId> = snap.symbols.keys().cloned().collect();
        assert_eq!(validate_cross_lang_contracts(&snap, &all), Ok(()));
        // The incremental path (`analyze_symbol`) re-derives exactly the import-time edges.
        for (sid, sv) in &snap.symbols {
            let fresh: BTreeSet<SymbolId> = extract_contract_edges(&snap, sv)
                .into_iter()
                .map(|e| e.to)
                .collect();
            assert_eq!(fresh, targets(&snap, sid), "{sid}");
        }
    }

    #[test]
    fn base_relative_fallback_needs_a_literal_beyond_the_mount() {
        let snap = snapshot(vec![
            route(
                "p_v1",
                "Route::get('me', Me::class);",
                "GET /api/v1/me -> Me@__invoke",
            ),
            route(
                "p_any",
                "Route::get('{slug}', Page::class);",
                "GET /api/{slug} -> Page@__invoke",
            ),
            route(
                "p_root",
                "Route::get('/me', Me::class);",
                "GET /me -> Me@__invoke",
            ),
            ts("me", "api.get('/me')"),
            ts("v1", "client.get('/v1/me')"),
            ts("slug", "client.get('/about')"),
        ]);
        // Exact path wins over the `/api` fallback.
        assert_eq!(targets(&snap, "me"), ids(&["p_root"]));
        assert_eq!(targets(&snap, "v1"), ids(&["p_v1"]));
        // `/api/{slug}` minus its mount is a bare `/*`: never a match.
        assert!(targets(&snap, "slug").is_empty());
        let only_api = snapshot(vec![
            route(
                "p_v1",
                "Route::get('me', Me::class);",
                "GET /api/v1/me -> Me@__invoke",
            ),
            ts("me", "api.get('/me')"),
        ]);
        assert_eq!(targets(&only_api, "me"), ids(&["p_v1"]), "/api/v<N> mount");
    }

    #[test]
    fn seed_patterns_find_route_definitions_by_their_last_literal_segment() {
        let client = ts("c", "fetch(`/api/projects/${id}/assets/${a}`)");
        let seeds = contract_peer_patterns(&client);
        for body in [
            "Route::get('/projects/{project}/assets/{asset}', [A::class, 'show']);",
            "Route::apiResource('projects.assets', A::class);",
            "Route::prefix('assets')->group(function () { Route::get('{asset}', A::class); });",
            "Route::get(\"assets/{asset}\", A::class);",
        ] {
            assert!(
                seeds.iter().any(|p| body.contains(p.as_str())),
                "{body}: {seeds:?}"
            );
        }
        assert!(contract_peer_patterns(&ts("n", "return 1;")).is_empty());
        let php = route("p", "fetch('/api/x')", "GET /api/x -> X@y");
        assert!(
            contract_peer_patterns(&php).is_empty(),
            "only JS/TS bodies are clients"
        );
    }

    #[test]
    fn provides_http_lines_serve_routes_with_angle_params() {
        let api = sym(
            "rs_api",
            "rust",
            "fn api() {}",
            "fn api()\nprovides http:GET:/api/orders/<int:id>\nprovides http:post:/api/orders\nconsumes env:X",
        );
        assert_eq!(
            http::provider_endpoints(&api),
            vec![
                Endpoint {
                    method: "GET".into(),
                    path: "/api/orders/*".into(),
                },
                Endpoint {
                    method: "POST".into(),
                    path: "/api/orders".into(),
                },
            ]
        );
        let snap = snapshot(vec![
            api,
            ts("one", "fetch(`/api/orders/${id}`)"),
            ts("add", "axios.post('/api/orders', o)"),
        ]);
        assert_eq!(targets(&snap, "one"), ids(&["rs_api"]));
        assert_eq!(targets(&snap, "add"), ids(&["rs_api"]));
        assert_eq!(
            http::normalize_path("/users/<id>/posts").as_deref(),
            Some("/users/*/posts")
        );
        for seed in ["/orders/:", "/orders/<", "/orders/{"] {
            assert!(
                http::path_seeds("/api/orders/*").iter().any(|s| s == seed),
                "{seed}"
            );
        }
    }
}

#[cfg(test)]
mod directive_scanner_tests {
    use super::{
        ContractBinding, ContractRole, DIRECTIVE, parse_bindings, validate_cross_lang_contracts,
    };
    use crate::graph_audit::{
        CALLS_DIRECTIVE, DYNAMIC_DIRECTIVE, declared_targets, symbol_declared_targets,
    };
    use sace_model::{Container, Contract, Snapshot, SymbolVersion};
    use std::collections::{BTreeMap, BTreeSet};

    /// Expand `@SC` / `@CALLS` / `@DYN` placeholders into the real directive keywords at runtime
    /// so test fixtures exercise the exact directive strings byte-for-byte.
    fn expand(template: &str) -> String {
        template
            .replace("@SC", DIRECTIVE)
            .replace("@CALLS", CALLS_DIRECTIVE)
            .replace("@DYN", DYNAMIC_DIRECTIVE)
    }

    fn make_sym(id: &str, language: &str, body: &str) -> SymbolVersion {
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: language.into(),
            kind: "function".into(),
            display_name: id.into(),
            namespace: "value".into(),
            container_id: format!("ctr_{language}"),
            parent_id: None,
            visibility: "pub".into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new(language, id),
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        sv
    }

    #[test]
    fn strings_and_fixtures_emit_zero_contract_or_audit_directives() {
        let cases: &[(&str, &str, &str)] = &[
            // Rust double-quoted strings (matching mcp_stdio_e2e.rs & polyglot_and_fts_e2e.rs)
            (
                "rs_double_quote_newline",
                "rust",
                r#"fn t() {
    let ts = "export interface ClickEvent {\n  // @SC ClickEvent producer\n  user_id: string;\n}\n";
    let py = "from typing import TypedDict\n# @SC ClickEvent consumer\nclass ClickEvent:\n    pass\n";
    let bad = "// @SC Q consmer\npub struct Q { pub a: i64 }";
    let spaced = "// @SC  Q producer\npub struct Q { pub a: i64 }";
    let fmt = format!("// @SC {contract} producer\npub struct {contract} {{}}");
    let url = "https://example.com // @SC UrlBad producer";
    let esc = "quote \" // @SC EscBad producer \" end";
    let calls = "call(dispatch) # @CALLS helper # @DYN on_event";
    let _ = (ts, py, bad, spaced, fmt, url, esc, calls);
}"#,
            ),
            // Rust raw strings (r"...", r#"..."#, r##"..."##, br#"..."#, cr#"..."#)
            (
                "rs_raw_strings",
                "rust",
                concat!(
                    "const BACKEND_LIB_RS: &str = r\"//! Pricing backend\n",
                    "// @SC QuoteResponse producer\n",
                    "pub struct QuoteResponse { pub quote_id: String }\n",
                    "\";\n",
                    "const WEB_API_TS: &str = r#\"export interface QuoteResponse {\n",
                    "  // @SC QuoteResponse consumer\n",
                    "  /* @SC BadRole oops */\n",
                    "  quote_id: string;\n",
                    "}\"#;\n",
                    "const ANALYTICS_PY: &str = r##\"# @SC QuoteResponse consumer\n",
                    "# @CALLS secret_fn\n",
                    "\"##;\n",
                    "const RAW_BYTES: &[u8] = br#\"// @SC BytesBad producer\n",
                    "// @DYN dyn_bytes\"#;\n",
                    "const RAW_CSTR: &std::ffi::CStr = cr#\"// @SC CStrBad producer\"#;\n",
                ),
            ),
            // Rust attributes, lifetimes, char literals, raw identifiers
            (
                "rs_attrs_lifetimes_and_raw_idents",
                "rust",
                r#"#[cfg(test)]
#![allow(dead_code)]
#[doc = "// @SC AttrDocBad producer"]
#[test]
fn with_lifetimes<'a, 'b>(x: &'a str, y: &'b str) {
    let r#type = "// @SC RawIdentBad producer";
    let q = '"';
    let s = "// @SC AfterCharBad producer";
    let _ = (x, y, r#type, q, s);
}"#,
            ),
            // TS/JS single, double, backtick templates, decrement ops, private fields
            (
                "ts_strings_and_templates",
                "typescript",
                concat!(
                    "function fixture(n: number) {\n",
                    "  const a = '// @SC SingleBad producer';\n",
                    "  const b = 'it\\'s // @SC EscSingleBad producer';\n",
                    "  const c = \"/* @SC DoubleBad consumer */\";\n",
                    "  const d = `header ${fn(\"}\")} // @SC TplBad producer\n",
                    "    # @CALLS tpl_call\n",
                    "    // @DYN tpl_dyn`;\n",
                    "  for (let i = n; i--; ) { const e = \"// @SC DecBad\"; }\n",
                    "  const f = --n + \"// @SC PreDecBad\";\n",
                    "  const g = this.#secret + \"// @SC PrivBad\";\n",
                    "  return [a, b, c, d, f, g];\n",
                    "}\n",
                ),
            ),
            // Python single, double, and triple-quoted strings
            (
                "py_strings_and_triple_quotes",
                "python",
                concat!(
                    "def fixture():\n",
                    "    a = '# @SC PySingleBad consumer'\n",
                    "    b = \"# @SC PyDoubleBad consumer\"\n",
                    "    c = \"\"\"\n",
                    "    # @SC PyTripleDoubleBad producer\n",
                    "    # @CALLS py_triple_call\n",
                    "    \"\"\"\n",
                    "    d = '''\n",
                    "    # @SC PyTripleSingleBad consumer\n",
                    "    # @DYN py_triple_dyn\n",
                    "    '''\n",
                    "    e = r\"\"\"# @SC PyRawTripleBad producer\"\"\"\n",
                    "    return (a, b, c, d, e)\n",
                ),
            ),
            // Prose comments mentioning directives in inline backticks (polyglot_and_fts_e2e.rs:834)
            (
                "prose_backticked_comment",
                "rust",
                concat!(
                    "fn doc_comment_prose() {\n",
                    "    // Spacing is strict (the store-side peer lookup greps the literal `@SC <Name>`),\n",
                    "    // `@CALLS helper` keeps `helper` reachable from `router`.\n",
                    "    // Mentioning \"@DYN dyn_target\" in quotes is prose.\n",
                    "}\n",
                ),
            ),
        ];

        let mut symbols = BTreeMap::new();
        let mut containers = BTreeMap::new();
        let mut ids = BTreeSet::new();
        for &(id, lang, template) in cases {
            let body = expand(template);
            let sv = make_sym(id, lang, &body);
            let (bindings, malformed) = parse_bindings(&sv);
            assert!(
                bindings.is_empty() && malformed.is_empty(),
                "{id}: unexpected bindings={bindings:?} malformed={malformed:?}"
            );
            let audit = symbol_declared_targets(&sv);
            assert!(audit.is_empty(), "{id}: unexpected audit targets={audit:?}");
            ids.insert(sv.symbol_id.clone());
            containers
                .entry(sv.container_id.clone())
                .or_insert_with(|| {
                    Container::new(
                        sv.container_id.clone(),
                        sv.language.clone(),
                        "module",
                        format!("{}.src", sv.container_id),
                        false,
                    )
                })
                .members
                .push(sv.symbol_id.clone());
            symbols.insert(sv.symbol_id.clone(), sv);
        }
        let snap = Snapshot::from_maps(symbols, containers);
        assert_eq!(validate_cross_lang_contracts(&snap, &ids), Ok(()));
    }

    #[test]
    fn real_comment_directives_parse_across_styles_and_tricky_neighbors() {
        // Line comment after Rust lifetimes, escaped-backslash string, char literal, and #[test]
        let rs_body = expand(concat!(
            "#[test]\n",
            "pub struct Order<'a> {\n",
            "    // @SC Order producer\n",
            "    pub label: &'a str,\n",
            "}\n",
            "fn after_tokens<'a, 'b>(x: &'a str, y: &'b str) {\n",
            "    let a = \"trailing\\\\\"; // @SC AfterEsc consumer\n",
            "    let c = '\"'; /* @SC AfterChar producer */\n",
            "    let d = '\\''; /* outer /* @SC Nested consumer */ end */\n",
            "    'outer: loop { break 'outer; } // @CALLS loop_helper\n",
            "}\n",
        ));
        let rs = make_sym("rs_real", "rust", &rs_body);
        let (bindings, malformed) = parse_bindings(&rs);
        assert!(malformed.is_empty(), "{malformed:?}");
        assert_eq!(
            bindings,
            vec![
                ContractBinding {
                    name: "AfterChar".into(),
                    role: ContractRole::Producer,
                    line: 8,
                },
                ContractBinding {
                    name: "AfterEsc".into(),
                    role: ContractRole::Consumer,
                    line: 7,
                },
                ContractBinding {
                    name: "Nested".into(),
                    role: ContractRole::Consumer,
                    line: 9,
                },
                ContractBinding {
                    name: "Order".into(),
                    role: ContractRole::Producer,
                    line: 3,
                },
            ]
        );
        assert_eq!(declared_targets(&rs.body), BTreeSet::from(["loop_helper"]));

        // Multi-line block comment, Python `#`, SQL `--`, HTML `<!-- -->`
        let multi_body = expand(concat!(
            "export interface Multi {\n",
            "  /*\n",
            "   * @SC MultiBlock consumer\n",
            "   */\n",
            "  # @SC PyHash consumer\n",
            "  -- @SC SqlDash producer\n",
            "  <!-- @SC HtmlComment -->\n",
            "}\n",
        ));
        let multi = make_sym("multi_real", "typescript", &multi_body);
        let (bindings, malformed) = parse_bindings(&multi);
        assert!(malformed.is_empty(), "{malformed:?}");
        assert_eq!(
            bindings,
            vec![
                ContractBinding {
                    name: "HtmlComment".into(),
                    role: ContractRole::Producer,
                    line: 7,
                },
                ContractBinding {
                    name: "MultiBlock".into(),
                    role: ContractRole::Consumer,
                    line: 3,
                },
                ContractBinding {
                    name: "PyHash".into(),
                    role: ContractRole::Consumer,
                    line: 5,
                },
                ContractBinding {
                    name: "SqlDash".into(),
                    role: ContractRole::Producer,
                    line: 6,
                },
            ]
        );

        // Audit directives in `sv.doc` still work, while backticked mentions in `sv.doc` do not.
        let mut with_doc = make_sym("doc_audit", "rust", "fn f() {}");
        with_doc.doc = expand("See `@CALLS ignored_prose`.\n@DYN real_doc_target");
        assert_eq!(
            symbol_declared_targets(&with_doc),
            BTreeSet::from(["real_doc_target"])
        );
    }

    #[test]
    fn directive_scanner_never_panics_on_hostile_input() {
        let deep = expand(&format!("`{}` // @SC Deep producer", "${`".repeat(2000)));
        for raw in [
            "/*/",
            "/* unterminated @SC A producer",
            "\"unterminated \\",
            "r###\"unterminated \"##",
            "\"\"\"unterminated \"\"",
            "'''unterminated ''",
            "'unterminated \\",
            "\"\\é\" // @SC Utf8 producer",
            "'é' // @CALLS utf8_target",
        ] {
            let body = expand(raw);
            let sv = make_sym("h", "rust", &body);
            let _ = parse_bindings(&sv);
            let _ = declared_targets(&body);
        }
        let sv = make_sym("h_deep", "rust", &deep);
        let _ = parse_bindings(&sv);
        let _ = declared_targets(&deep);
    }
}

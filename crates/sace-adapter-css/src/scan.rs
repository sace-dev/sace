//! Lossless, comment / string aware stylesheet scanner shared by extraction, validation and
//! projection, for the brace dialects (`.css`, `.scss`, `.less`) and indented Sass (`.sass`).
//!
//! [`parse`] builds a tree of [`Node`]s (statements and blocks) with exact byte spans and
//! normalized preludes. [`split`] partitions a whole file into contiguous top-level [`Item`]s
//! whose concatenation is exactly the input: every item owns its leading comments / blank lines
//! and the rest of its last line. Neither ever panics or drops a byte on broken input (unclosed
//! comments, strings, `url(`, brackets or blocks, stray `}`, hostile nesting depth): problems are
//! reported as [`ScanError`]s and the partition still covers the whole text.

mod sass;

use self::sass::{Sass, sass_region_end};

/// Stylesheet dialect, chosen from the file extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Dialect {
    /// Plain CSS (`.css`): only `/* */` comments.
    #[default]
    Css,
    /// SCSS (`.scss`): `//` comments, `$variables`, `@mixin`, `#{}` interpolation.
    Scss,
    /// Less (`.less`): `//` comments, `@variables`, `.mixin()` definitions and calls.
    Less,
    /// Indented Sass (`.sass`): no braces or semicolons, nesting by indentation.
    Sass,
}

impl Dialect {
    /// Dialect of a repo-relative `path` by extension (case-insensitive), `None` for anything
    /// that is not a stylesheet.
    pub fn from_path(path: &str) -> Option<Self> {
        let name = path.rsplit('/').next().unwrap_or(path);
        let (stem, ext) = name.rsplit_once('.')?;
        if stem.is_empty() {
            return None;
        }
        match ext.to_ascii_lowercase().as_str() {
            "css" => Some(Self::Css),
            "scss" => Some(Self::Scss),
            "less" => Some(Self::Less),
            "sass" => Some(Self::Sass),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Css => "css",
            Self::Scss => "scss",
            Self::Less => "less",
            Self::Sass => "sass",
        }
    }

    /// Whether `//` starts a line comment (SCSS, Less, Sass; never plain CSS).
    pub fn line_comments(self) -> bool {
        self != Self::Css
    }

    /// Whether `$name` is a variable and `@mixin` / `@include` / `@if` are directives.
    pub fn is_sassy(self) -> bool {
        matches!(self, Self::Scss | Self::Sass)
    }

    /// Best guess for a body without a path (`create_symbol` probes): indented Sass when the
    /// body has no `{`, `}` or `;` outside comments, strings and `#{}` / `@{}` interpolations;
    /// Less when it uses a Less-only form (`@name:` variable, `.mixin(` definition or call,
    /// `@{}` interpolation, `~"escape"`, `when` guard); SCSS (a superset of CSS) otherwise.
    pub fn guess(body: &str) -> Self {
        let b = body.as_bytes();
        let mut i = 0;
        let mut braces = false;
        let mut less = false;
        while i < b.len() {
            match atom(b, i, Self::Scss) {
                Atom::Comment(end) | Atom::Skip(end) | Atom::Bad(end, _) => {
                    i = end.max(i + 1);
                    continue;
                }
                Atom::None => {}
            }
            let c = b[i];
            let next = b.get(i + 1).copied();
            if (c == b'#' || c == b'@') && next == Some(b'{') {
                less |= c == b'@';
                i = find(b, i + 2, b"}").map_or(b.len(), |k| k + 1);
                continue;
            }
            let rest = b.get(i + 1..).unwrap_or_default();
            let name = rest.iter().take_while(|&&x| is_ident_byte(x)).count();
            let after = rest.get(name..).unwrap_or_default();
            less |= match c {
                b'@' => name > 0 && after.first() == Some(&b':'),
                b'.' | b'#' => {
                    name > 0
                        && after.first() == Some(&b'(')
                        && (i == 0 || b.get(i - 1).is_some_and(|&p| !is_ident_byte(p)))
                }
                b'~' => matches!(next, Some(b'"' | b'\'')),
                b'w' => rest.starts_with(b"hen (") && (i == 0 || b.get(i - 1) == Some(&b' ')),
                _ => false,
            };
            braces |= matches!(c, b'{' | b'}' | b';');
            i += 1;
        }
        if !braces {
            Self::Sass
        } else if less {
            Self::Less
        } else {
            Self::Scss
        }
    }
}

/// A syntax problem at byte `offset` of the scanned text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanError {
    pub offset: usize,
    pub message: String,
    pub suggestion: String,
    /// Only an error when more text follows: a final statement without `;` at the end of the
    /// file is valid (Sass, Less, and CSS closes it at EOF).
    pub trailing_ok: bool,
}

impl ScanError {
    fn new(offset: usize, message: impl Into<String>, suggestion: impl Into<String>) -> Self {
        Self {
            offset,
            message: message.into(),
            suggestion: suggestion.into(),
            trailing_ok: false,
        }
    }
}

/// One statement (`prop: value;`, `@import "x";`) or block (`prelude { children }`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Node {
    /// First byte of the prelude.
    pub start: usize,
    /// One past the terminating `;` / `}` (brace dialects) or the end of the last line (Sass).
    pub end: usize,
    /// Prelude without comments, whitespace runs collapsed to one space, strings verbatim.
    pub prelude: String,
    /// `Some` for a block (possibly empty), `None` for a statement.
    pub children: Option<Vec<Node>>,
}

/// [`parse`] result.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Parsed {
    pub nodes: Vec<Node>,
    pub errors: Vec<ScanError>,
}

/// One top-level symbol of a file: `text[start..end]` is its body, `head` its first
/// significant byte (`start..head` is leading comments / whitespace).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Item {
    pub start: usize,
    pub head: usize,
    pub end: usize,
    /// The top-level nodes of the item: one, several for an `@if` / `@else` chain, none for a
    /// comment-only file.
    pub nodes: Vec<Node>,
}

/// [`split`] result.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Split {
    pub items: Vec<Item>,
    pub errors: Vec<ScanError>,
}

/// Lexical atom at a byte position.
enum Atom {
    /// Not an atom: an ordinary byte.
    None,
    /// A comment ending at the given offset.
    Comment(usize),
    /// A string, escape or unquoted `url(...)` ending at the given offset.
    Skip(usize),
    /// A malformed atom (unclosed string / comment / `url(`), resynchronized at the offset.
    Bad(usize, ScanError),
}

fn is_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'-' || c == b'_' || c >= 0x80
}

fn find(b: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    b.get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| p + from)
}

fn line_end(b: &[u8], from: usize) -> usize {
    b.get(from..)
        .and_then(|rest| rest.iter().position(|&c| c == b'\n'))
        .map_or(b.len(), |p| p + from)
}

#[expect(
    clippy::many_single_char_names,
    reason = "byte-level lexer loop: b = bytes, i / j = cursors, c = current byte, d = dialect"
)]
fn atom(b: &[u8], i: usize, d: Dialect) -> Atom {
    let Some(&c) = b.get(i) else {
        return Atom::None;
    };
    let next = b.get(i + 1).copied();
    match c {
        b'/' if next == Some(b'*') => match find(b, i + 2, b"*/") {
            Some(k) => Atom::Comment(k + 2),
            None if d == Dialect::Sass => Atom::Comment(line_end(b, i)),
            None => Atom::Bad(
                b.len(),
                ScanError::new(
                    i,
                    "unclosed comment: `/*` is never closed",
                    "close the comment with `*/`",
                ),
            ),
        },
        b'/' if next == Some(b'/') && d.line_comments() => Atom::Comment(line_end(b, i)),
        b'"' | b'\'' => string_end(b, i, c),
        b'\\' => Atom::Skip((i + 2).min(b.len())),
        b'u' | b'U' => url_end(b, i),
        _ => Atom::None,
    }
}

fn string_end(b: &[u8], i: usize, quote: u8) -> Atom {
    let mut j = i + 1;
    while let Some(&c) = b.get(j) {
        if c == quote {
            return Atom::Skip(j + 1);
        }
        match c {
            b'\\' => j += 2,
            b'\n' => {
                return Atom::Bad(
                    j,
                    ScanError::new(
                        i,
                        format!(
                            "unclosed string: `{}` is not closed before the end of the line",
                            quote as char
                        ),
                        format!(
                            "close the string with `{}` (escape a line break as `\\A`)",
                            quote as char
                        ),
                    ),
                );
            }
            _ => j += 1,
        }
    }
    Atom::Bad(
        b.len(),
        ScanError::new(
            i,
            format!("unclosed string: `{}` is never closed", quote as char),
            format!("close the string with `{}`", quote as char),
        ),
    )
}

/// Unquoted `url(...)`: its contents (`//`, `;`, `{`) are opaque. A quoted `url("...")` is an
/// ordinary function call whose argument is a string atom.
fn url_end(b: &[u8], i: usize) -> Atom {
    let is_url = b
        .get(i..i + 4)
        .is_some_and(|w| w.eq_ignore_ascii_case(b"url("))
        && (i == 0 || b.get(i - 1).is_some_and(|&p| !is_ident_byte(p)));
    if !is_url {
        return Atom::None;
    }
    let mut j = i + 4;
    while b.get(j).is_some_and(|c| matches!(c, b' ' | b'\t')) {
        j += 1;
    }
    if matches!(b.get(j), Some(b'"' | b'\'')) {
        return Atom::None;
    }
    while let Some(&c) = b.get(j) {
        match c {
            b')' => return Atom::Skip(j + 1),
            b'\\' => j += 2,
            b'\n' => break,
            _ => j += 1,
        }
    }
    Atom::Bad(
        j.min(b.len()),
        ScanError::new(
            i,
            "unclosed `url(`: missing `)`",
            "close the url with `)` (quote URLs that contain spaces or parentheses)",
        ),
    )
}

fn closer_of(open: u8) -> u8 {
    match open {
        b'(' => b')',
        b'[' => b']',
        _ => b'}',
    }
}

fn unclosed(open: u8, at: usize) -> ScanError {
    let what = if open == b'#' {
        "interpolation `#{`".to_string()
    } else {
        format!("`{}`", open as char)
    };
    ScanError::new(
        at,
        format!("unclosed {what}: missing `{}`", closer_of(open) as char),
        format!("add the matching `{}`", closer_of(open) as char),
    )
}

/// 1-based line of byte `offset` in `text`.
pub fn line_of(text: &str, offset: usize) -> u32 {
    let end = boundary(text, offset);
    let n = text.get(..end).map_or(0, |t| t.matches('\n').count());
    u32::try_from(n + 1).unwrap_or(u32::MAX)
}

/// Move `i` forward to the next UTF-8 character boundary of `text`.
fn boundary(text: &str, mut i: usize) -> usize {
    i = i.min(text.len());
    while !text.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn slice(text: &str, start: usize, end: usize) -> &str {
    let (s, e) = (boundary(text, start), boundary(text, end));
    text.get(s..e.max(s)).unwrap_or_default()
}

/// `s` without comments, whitespace runs collapsed to one space, strings kept verbatim.
pub fn normalize(s: &str, d: Dialect) -> String {
    let b = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut run = 0;
    let mut i = 0;
    let mut space = false;
    let flush = |out: &mut String, from: usize, to: usize, space: &mut bool| {
        if from < to {
            if *space && !out.is_empty() {
                out.push(' ');
            }
            *space = false;
            out.push_str(slice(s, from, to));
        }
    };
    while i < b.len() {
        match atom(b, i, d) {
            Atom::Comment(end) => {
                flush(&mut out, run, i, &mut space);
                space = true;
                i = end.max(i + 1);
                run = i;
                continue;
            }
            Atom::Skip(end) | Atom::Bad(end, _) => {
                i = end.max(i + 1);
                continue;
            }
            Atom::None => {}
        }
        if b[i].is_ascii_whitespace() {
            flush(&mut out, run, i, &mut space);
            space = true;
            i += 1;
            run = i;
            continue;
        }
        i += 1;
    }
    flush(&mut out, run, b.len().min(i), &mut space);
    out
}

/// Parse `text` into a tree of nodes (iterative: nesting depth never touches the call stack).
pub fn parse(text: &str, d: Dialect) -> Parsed {
    if d == Dialect::Sass {
        Sass::parse(text)
    } else {
        Braces::parse(text, d)
    }
}

/// Deepest block / indentation nesting kept in the tree. Deeper (hostile) nesting is reported
/// once and flattened, so every recursive consumer (`Drop`, extraction) stays shallow.
pub const MAX_DEPTH: usize = 256;

fn too_deep(at: usize) -> ScanError {
    ScanError::new(
        at,
        format!("nesting deeper than {MAX_DEPTH} levels"),
        "flatten the stylesheet: no real rule needs this many nested blocks",
    )
}

/// A block whose `{` was seen but not yet its `}`.
struct OpenBlock {
    start: usize,
    brace: usize,
    nodes: Vec<Node>,
}

/// Brace-dialect parser state.
struct Braces<'a> {
    text: &'a str,
    d: Dialect,
    top: Vec<Node>,
    open: Vec<OpenBlock>,
    errors: Vec<ScanError>,
}

impl<'a> Braces<'a> {
    fn parse(text: &'a str, d: Dialect) -> Parsed {
        let mut p = Braces {
            text,
            d,
            top: Vec::new(),
            open: Vec::new(),
            errors: Vec::new(),
        };
        p.run();
        Parsed {
            nodes: p.top,
            errors: p.errors,
        }
    }

    fn push(&mut self, node: Node) {
        match self.open.last_mut() {
            Some(o) => o.nodes.push(node),
            None => self.top.push(node),
        }
    }

    fn node(
        &self,
        start: usize,
        prelude_end: usize,
        end: usize,
        children: Option<Vec<Node>>,
    ) -> Node {
        Node {
            start,
            end,
            prelude: normalize(slice(self.text, start, prelude_end), self.d),
            children,
        }
    }

    /// Whether `text[s..i]` is `--name:` (a custom property whose value may hold `{ }`).
    fn custom_property_value(&self, s: usize, i: usize) -> bool {
        let head = slice(self.text, s, i);
        head.starts_with("--") && head.contains(':')
    }

    /// One past the last non-whitespace byte of `[from, to)`.
    fn trim_end(&self, from: usize, to: usize) -> usize {
        let b = self.text.as_bytes();
        let mut e = to;
        while e > from && b.get(e - 1).is_some_and(u8::is_ascii_whitespace) {
            e -= 1;
        }
        e
    }

    #[expect(
        clippy::many_single_char_names,
        reason = "byte-level lexer loop: b = bytes, i / j = cursors, c = current byte, d = dialect"
    )]
    fn run(&mut self) {
        let b = self.text.as_bytes();
        let n = b.len();
        let mut stmt: Option<usize> = None;
        // Brackets / interpolations open inside the current statement or prelude.
        let mut inner: Vec<(u8, usize)> = Vec::new();
        // `{` beyond [`MAX_DEPTH`] still waiting for their `}` (no nodes are built for them).
        let mut flat = 0usize;
        let mut i = 0;
        while i < n {
            match atom(b, i, self.d) {
                Atom::Comment(end) => {
                    i = end.max(i + 1);
                    continue;
                }
                Atom::Skip(end) => {
                    stmt.get_or_insert(i);
                    i = end.max(i + 1);
                    continue;
                }
                Atom::Bad(end, e) => {
                    self.errors.push(e);
                    stmt.get_or_insert(i);
                    i = end.max(i + 1);
                    continue;
                }
                Atom::None => {}
            }
            let c = b[i];
            let interp = (c == b'#' || (c == b'@' && self.d == Dialect::Less))
                && b.get(i + 1) == Some(&b'{');
            if interp {
                stmt.get_or_insert(i);
                inner.push((b'#', i));
                i += 2;
                continue;
            }
            if !inner.is_empty() {
                match c {
                    b'(' | b'[' | b'{' => inner.push((c, i)),
                    b')' | b']' | b'}' => {
                        let matches = inner.last().is_some_and(|&(o, _)| closer_of(o) == c);
                        if matches {
                            inner.pop();
                        } else if c == b'}' && !inner.iter().any(|&(o, _)| closer_of(o) == b'}') {
                            // This `}` closes the enclosing block while `(` / `[` is still open.
                            if let Some(&(o, at)) = inner.last() {
                                self.errors.push(unclosed(o, at));
                            }
                            inner.clear();
                            continue;
                        } else {
                            self.errors.push(ScanError::new(
                                i,
                                format!("unexpected `{}`", c as char),
                                "balance the brackets: every `(` / `[` / `#{` needs its own closer",
                            ));
                            if let Some(pos) = inner.iter().rposition(|&(o, _)| closer_of(o) == c) {
                                inner.truncate(pos);
                            }
                        }
                    }
                    _ => {}
                }
                i += 1;
                continue;
            }
            match c {
                b'(' | b'[' => {
                    stmt.get_or_insert(i);
                    inner.push((c, i));
                }
                b')' | b']' => {
                    stmt.get_or_insert(i);
                    self.errors.push(ScanError::new(
                        i,
                        format!("unexpected `{}` without a matching opener", c as char),
                        "remove it or add the matching opener",
                    ));
                }
                b';' => {
                    if let Some(s) = stmt.take() {
                        let nd = self.node(s, i, i + 1, None);
                        self.push(nd);
                    }
                }
                b'{' if flat > 0 || self.open.len() >= MAX_DEPTH => {
                    if flat == 0 {
                        self.errors.push(too_deep(i));
                    }
                    flat += 1;
                    stmt = None;
                }
                b'}' if flat > 0 => {
                    flat -= 1;
                    stmt = None;
                }
                b'{' if stmt.is_some_and(|s| self.custom_property_value(s, i)) => {
                    // `--x: { ... }`: braces inside a custom property value are value tokens.
                    inner.push((c, i));
                }
                b'{' => {
                    let s = stmt.take().unwrap_or(i);
                    self.open.push(OpenBlock {
                        start: s,
                        brace: i,
                        nodes: Vec::new(),
                    });
                }
                b'}' => {
                    if let Some(s) = stmt.take() {
                        let e = self.trim_end(s, i);
                        let nd = self.node(s, e, e, None);
                        self.push(nd);
                    }
                    if let Some(o) = self.open.pop() {
                        let nd = self.node(o.start, o.brace, i + 1, Some(o.nodes));
                        self.push(nd);
                    } else {
                        self.errors.push(ScanError::new(
                            i,
                            "unexpected `}` without a matching `{`",
                            "remove the stray `}` or add the missing `{`",
                        ));
                        self.top.push(Node {
                            start: i,
                            end: i + 1,
                            prelude: "}".into(),
                            children: None,
                        });
                    }
                }
                c if c.is_ascii_whitespace() => {}
                _ => {
                    stmt.get_or_insert(i);
                }
            }
            i += 1;
        }
        if let Some(&(o, at)) = inner.last() {
            self.errors.push(unclosed(o, at));
        }
        if let Some(s) = stmt.take() {
            let e = self.trim_end(s, n);
            let nd = self.node(s, e, e, None);
            if self.open.is_empty() {
                let mut e = ScanError::new(
                    s,
                    format!(
                        "unterminated statement `{}`: expected `;` or a `{{ }}` block",
                        clip(&nd.prelude, 60)
                    ),
                    "end the statement with `;` (or give the rule a `{ }` block)",
                );
                e.trailing_ok = true;
                self.errors.push(e);
            }
            self.push(nd);
        }
        if let Some(o) = self.open.last() {
            let depth = self.open.len();
            let msg = if depth > 1 {
                format!("unclosed block: `{{` is never closed ({depth} blocks left open)")
            } else {
                "unclosed block: `{` is never closed".to_string()
            };
            self.errors
                .push(ScanError::new(o.brace, msg, "add the matching `}`"));
        }
        while let Some(o) = self.open.pop() {
            let e = self.trim_end(o.start, n);
            let nd = self.node(o.start, o.brace, e, Some(o.nodes));
            self.push(nd);
        }
    }
}

/// `s` cut to at most `max` characters (with `…`).
pub fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

/// End of the "rest of the line" after a top-level item ending at `end`: trailing blanks, an
/// optional comment closed on the same line, and the line break.
fn tail_end(text: &str, end: usize, d: Dialect) -> usize {
    let b = text.as_bytes();
    let mut i = end;
    let blanks = |i: &mut usize| {
        while b.get(*i).is_some_and(|c| matches!(c, b' ' | b'\t')) {
            *i += 1;
        }
    };
    blanks(&mut i);
    if let Atom::Comment(e) = atom(b, i, d) {
        let same_line = !b.get(i..e).unwrap_or_default().contains(&b'\n');
        if same_line {
            i = e;
            blanks(&mut i);
        }
    }
    if b.get(i) == Some(&b'\r') && b.get(i + 1) == Some(&b'\n') {
        return i + 2;
    }
    if b.get(i) == Some(&b'\n') {
        return i + 1;
    }
    // Something else follows on the same line: it starts the next item's trivia.
    if b.get(end..i)
        .is_some_and(|w| w.iter().all(|c| matches!(c, b' ' | b'\t')))
    {
        end
    } else {
        i
    }
}

fn chain_continues(prev: &Item, next: &Node, d: Dialect) -> bool {
    d.is_sassy()
        && next.prelude.starts_with("@else")
        && prev
            .nodes
            .last()
            .is_some_and(|n| n.prelude.starts_with("@if") || n.prelude.starts_with("@else"))
}

/// Partition `text` into contiguous top-level items covering every byte.
pub fn split(text: &str, d: Dialect) -> Split {
    let parsed = parse(text, d);
    let mut items: Vec<Item> = Vec::new();
    let heads: Vec<usize> = parsed.nodes.iter().map(|n| n.start).collect();
    let mut prev_end = 0;
    for (k, node) in parsed.nodes.into_iter().enumerate() {
        let next_head = heads.get(k + 1).copied().unwrap_or(text.len());
        let raw_end = if d == Dialect::Sass {
            sass_region_end(text, &node, next_head)
        } else {
            tail_end(text, node.end, d).min(next_head.max(node.end))
        };
        let end = boundary(text, raw_end.max(node.end).max(prev_end));
        if let Some(prev) = items.last_mut()
            && chain_continues(prev, &node, d)
        {
            prev.end = end;
            prev.nodes.push(node);
            prev_end = end;
            continue;
        }
        items.push(Item {
            start: prev_end,
            head: boundary(text, node.start.max(prev_end)),
            end,
            nodes: vec![node],
        });
        prev_end = end;
    }
    match items.last_mut() {
        Some(last) => last.end = text.len(),
        None if !text.is_empty() => items.push(Item {
            start: 0,
            head: 0,
            end: text.len(),
            nodes: Vec::new(),
        }),
        None => {}
    }
    Split {
        items,
        errors: parsed.errors,
    }
}

/// `(first_line, last_line)` (1-based, inclusive) of every item of `split` in `text`: the
/// exact source span of each symbol body.
pub fn item_lines(text: &str, split: &Split) -> Vec<(u32, u32)> {
    split
        .items
        .iter()
        .map(|it| {
            let last = if it.end > it.start {
                it.end - 1
            } else {
                it.start
            };
            (line_of(text, it.start), line_of(text, last))
        })
        .collect()
}

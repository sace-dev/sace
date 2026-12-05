//! Lossless pure-Rust HCL2 lexer and block / attribute parser for `.tf`, `.tfvars` and `.hcl`.
//!
//! - [`lex`] splits the input into [`Token`]s whose spans tile it exactly (every byte belongs to
//!   exactly one token). It handles `#` / `//` / `/* */` comments, quoted templates with nested
//!   `${...}` / `%{...}` sequences (including quotes and braces inside them, plus the `$${` and
//!   `%%{` escapes), `<<EOF` / `<<-EOF` heredocs, numbers, identifiers and punctuation. A string,
//!   heredoc or block comment that never closes runs to the end of its line or of the input and
//!   is flagged with [`Token::unclosed`].
//! - [`parse`] builds the body structure: top-level blocks (`terraform`, `provider`, `variable`,
//!   `locals`, `data`, `resource`, `module`, `output`, `moved`, `import`, ...) and attributes,
//!   with nested blocks, exact byte spans and 1-based line numbers. Attribute values are kept as
//!   raw byte spans: lists, maps, function calls and `for` expressions are bracket-balanced but
//!   not evaluated.
//! - The top-level [`Item::segment`]s plus [`Document::trailing`] partition the input exactly, so
//!   an adapter can store one symbol per top-level item and project the file byte for byte.
//! - Syntax errors come back as [`ParseError`]s with an exact 1-based line and column. Parsing
//!   never panics: block nesting is capped at [`MAX_NESTING`], bracket and template nesting use
//!   explicit heap stacks, and every slice is bounds-checked.
//!
//! Seam contract used by `lib.rs`, `model`, `refs` and `check`:
//! - [`partition`] splits a file into contiguous [`Chunk`]s whose concatenation is exactly the
//!   input. Each chunk holds its leading comments / blank lines, one top-level block or
//!   attribute and the rest of its closing line; trailing comments form one final chunk.
//! - [`first_error`] reports the first syntax error of one chunk body (1-based line).
//! - [`code_mask`] marks which bytes are code (not comment), for scanners in other modules.
//! - [`line_of`] maps a byte offset to its 1-based line.

mod lex;
mod parser;

pub use self::lex::lex;
use self::lex::line_end;
use self::parser::Parser;
use std::fmt;

/// One top-level chunk of an HCL file: the byte range `start..end` of the source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chunk {
    pub start: usize,
    pub end: usize,
}

/// A syntax error at an exact position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub message: String,
    /// Bytes the error points at (possibly empty, e.g. at the end of the input).
    pub span: Span,
    /// 1-based line of `span.start`.
    pub line: u32,
    /// 1-based column (in characters) of `span.start`.
    pub column: u32,
}

/// Which flavour of HCL file is being parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Mode {
    /// Terraform configuration (`.tf`): known top-level block types must carry the right number
    /// of labels.
    Terraform,
    /// Variable definitions (`.tfvars`): attributes only, blocks are errors.
    Vars,
    /// Any other HCL2 file (`.hcl`, `.pkr.hcl`, ...): no Terraform-specific checks.
    #[default]
    Generic,
}

/// Split `text` into contiguous top-level chunks (see the module docs). Never loses a byte:
/// `chunks[0].start == 0`, `chunks[k].end == chunks[k + 1].start`, last `end == text.len()`.
/// Each chunk is one top-level [`Item::segment`] of [`parse`], plus the non-empty trailing span.
pub fn partition(text: &str) -> Vec<Chunk> {
    parse(text, Mode::Generic)
        .segments()
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(|s| Chunk {
            start: s.start,
            end: s.end,
        })
        .collect()
}

/// First syntax error of one chunk `body` (anything [`parse`] reports), with its 1-based line
/// and column within `body`.
pub fn first_error(body: &str) -> Option<ParseError> {
    parse(body, Mode::Generic).errors.into_iter().next()
}

/// `mask[i]` is `true` when byte `i` of `text` is code or string content (not a comment).
pub fn code_mask(text: &str) -> Vec<bool> {
    let mut mask = vec![true; text.len()];
    for tok in lex(text) {
        if matches!(tok.kind, TokKind::LineComment | TokKind::BlockComment)
            && let Some(bytes) = mask.get_mut(tok.start..tok.end)
        {
            bytes.fill(false);
        }
    }
    mask
}

/// 1-based line of byte offset `at` in `text`.
pub fn line_of(text: &str, at: usize) -> u32 {
    let n = text
        .as_bytes()
        .iter()
        .take(at)
        .filter(|&&b| b == b'\n')
        .count();
    u32::try_from(n).unwrap_or(u32::MAX).saturating_add(1)
}

/// Deepest block nesting the parser descends into. Deeper blocks are reported once and skipped
/// (kept as bodiless blocks), which bounds recursion and the depth of the [`Item`] tree.
pub const MAX_NESTING: usize = 128;

/// Top-level block types of the Terraform language.
pub const TERRAFORM_BLOCK_TYPES: &[&str] = &[
    "terraform",
    "provider",
    "variable",
    "locals",
    "data",
    "resource",
    "module",
    "output",
    "moved",
    "import",
    "check",
    "removed",
];

/// Number of labels a known top-level Terraform block type requires.
pub fn terraform_label_count(block_type: &str) -> Option<usize> {
    match block_type {
        "terraform" | "locals" | "moved" | "import" | "removed" => Some(0),
        "provider" | "variable" | "module" | "output" | "check" => Some(1),
        "data" | "resource" => Some(2),
        _ => None,
    }
}

impl Mode {
    /// The mode for `path` by extension, or `None` when it is not an HCL file.
    pub fn for_path(path: &str) -> Option<Self> {
        let ext = std::path::Path::new(path).extension()?.to_str()?;
        if ext.eq_ignore_ascii_case("tfvars") {
            Some(Self::Vars)
        } else if ext.eq_ignore_ascii_case("tf") {
            Some(Self::Terraform)
        } else if ext.eq_ignore_ascii_case("hcl") {
            Some(Self::Generic)
        } else {
            None
        }
    }
}

/// Whether `path` is a file this parser handles (`.tf`, `.tfvars`, `.hcl`).
pub fn is_hcl_path(path: &str) -> bool {
    Mode::for_path(path).is_some()
}

/// Half-open byte range `[start, end)` of the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub fn new(start: usize, end: usize) -> Self {
        Self {
            start,
            end: end.max(start),
        }
    }

    pub fn len(self) -> usize {
        self.end.saturating_sub(self.start)
    }

    pub fn is_empty(self) -> bool {
        self.start == self.end
    }

    /// The covered text, or `""` when the span is out of range or not on char boundaries.
    pub fn text(self, text: &str) -> &str {
        text.get(self.start..self.end).unwrap_or("")
    }
}

/// Token class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokKind {
    /// Spaces, tabs, carriage returns (and a leading byte-order mark).
    Space,
    /// A single `\n`.
    Newline,
    /// `# ...` or `// ...` up to (not including) the newline.
    LineComment,
    /// `/* ... */`.
    BlockComment,
    /// Identifier or keyword (letters, digits, `_`, `-`; non-ASCII accepted).
    Ident,
    /// Numeric literal (`1`, `1.5`, `2e10`).
    Number,
    /// `"..."` quoted template, including any `${...}` sequences.
    Str,
    /// `<<EOF ... EOF` or `<<-EOF ... EOF`, from `<<` through the closing marker.
    Heredoc,
    /// `{`
    LBrace,
    /// `}`
    RBrace,
    /// `[`
    LBrack,
    /// `]`
    RBrack,
    /// `(`
    LParen,
    /// `)`
    RParen,
    /// A lone `=` (not `==` / `=>`).
    Equals,
    /// Any other operator or punctuation (`.`, `,`, `==`, `=>`, `&&`, `...`, `?`, `:`, ...).
    Punct,
    /// A character that is never valid HCL outside strings and comments (`'`, `;`, `@`, ...).
    Invalid,
}

/// One token: `text[start..end]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Token {
    pub kind: TokKind,
    pub start: usize,
    pub end: usize,
    /// The string, heredoc or block comment is never closed.
    pub unclosed: bool,
}

impl Token {
    pub fn span(self) -> Span {
        Span::new(self.start, self.end)
    }

    fn is_inline_trivia(self) -> bool {
        matches!(
            self.kind,
            TokKind::Space | TokKind::LineComment | TokKind::BlockComment
        )
    }

    fn is_trivia(self) -> bool {
        self.is_inline_trivia() || self.kind == TokKind::Newline
    }
}

/// Byte offset -> 1-based line / column lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineIndex {
    /// Byte offset of the first byte of every line.
    starts: Vec<usize>,
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
        let mut starts = vec![0];
        starts.extend(
            text.bytes()
                .enumerate()
                .filter(|(_, b)| *b == b'\n')
                .map(|(i, _)| i + 1),
        );
        Self { starts }
    }

    /// 1-based line of byte `offset` (offsets past the end map to the last line).
    pub fn line(&self, offset: usize) -> u32 {
        let idx = self.starts.partition_point(|s| *s <= offset);
        u32::try_from(idx.max(1)).unwrap_or(u32::MAX)
    }

    /// 1-based `(line, column)` of byte `offset`; the column counts characters.
    pub fn line_col(&self, text: &str, offset: usize) -> (u32, u32) {
        let line = self.line(offset);
        let line_start = usize::try_from(line)
            .ok()
            .and_then(|l| self.starts.get(l.saturating_sub(1)))
            .copied()
            .unwrap_or(0);
        let offset = offset.min(text.len());
        let chars = text
            .get(line_start..offset)
            .map_or_else(|| offset.saturating_sub(line_start), |s| s.chars().count());
        (line, u32::try_from(chars + 1).unwrap_or(u32::MAX))
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.line, self.column, self.message)
    }
}

impl std::error::Error for ParseError {}

/// Whether an [`Item`] is a block or an attribute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemKind {
    /// `type "label" ... { body }`
    Block,
    /// `name = expression`
    Attribute,
}

/// One block label: `"aws_instance"` or a bare identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    /// Decoded value (quotes removed, escapes resolved).
    pub value: String,
    /// Raw bytes of the label token, quotes included.
    pub span: Span,
}

/// A block or attribute of a body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub kind: ItemKind,
    /// Block type or attribute name.
    pub name: String,
    pub name_span: Span,
    /// Block labels (always empty for attributes).
    pub labels: Vec<Label>,
    /// From the first byte of the name to the closing `}` / end of the value.
    pub span: Span,
    /// Raw expression bytes of an attribute (`None` for blocks or a missing value).
    pub value: Option<Span>,
    /// Nested blocks and attributes of a block.
    pub body: Vec<Item>,
    /// 1-based line of `span.start`.
    pub start_line: u32,
    /// 1-based line of the last byte of `span`.
    pub end_line: u32,
    /// For top-level items: the lossless slice owning this item, i.e. any leading comments /
    /// blank lines since the previous item, the item itself, and the rest of its last line
    /// including the newline. Equal to `span` for nested items.
    pub segment: Span,
}

impl Item {
    pub fn is_block(&self) -> bool {
        self.kind == ItemKind::Block
    }

    /// `name` followed by every label, dot-joined (`resource.aws_instance.web`).
    pub fn address(&self) -> String {
        let mut out = self.name.clone();
        for label in &self.labels {
            out.push('.');
            out.push_str(&label.value);
        }
        out
    }

    /// The first direct child attribute called `name`.
    pub fn attribute(&self, name: &str) -> Option<&Item> {
        self.body
            .iter()
            .find(|i| i.kind == ItemKind::Attribute && i.name == name)
    }

    /// Direct child blocks of type `block_type`.
    pub fn blocks<'s>(&'s self, block_type: &'s str) -> impl Iterator<Item = &'s Item> + 's {
        self.body
            .iter()
            .filter(move |i| i.kind == ItemKind::Block && i.name == block_type)
    }
}

/// Result of [`parse`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    /// Top-level blocks and attributes in source order.
    pub items: Vec<Item>,
    /// Comments / blank lines after the last item (or the whole input when there is none).
    pub trailing: Span,
    /// Syntax errors in source order.
    pub errors: Vec<ParseError>,
}

impl Document {
    /// Top-level blocks of type `block_type`.
    pub fn blocks<'s>(&'s self, block_type: &'s str) -> impl Iterator<Item = &'s Item> + 's {
        self.items
            .iter()
            .filter(move |i| i.kind == ItemKind::Block && i.name == block_type)
    }

    /// Top-level segments followed by the trailing span: always an exact partition of the input.
    pub fn segments(&self) -> Vec<Span> {
        let mut out: Vec<Span> = self.items.iter().map(|i| i.segment).collect();
        out.push(self.trailing);
        out
    }
}

/// Parse `text` as HCL2 in `mode`. Never fails: problems are reported in [`Document::errors`].
pub fn parse(text: &str, mode: Mode) -> Document {
    let mut parser = Parser {
        text,
        toks: lex(text),
        pos: 0,
        lines: LineIndex::new(text),
        errors: Vec::new(),
        mode,
    };
    parser.lexical_errors();
    let (mut items, _) = parser.body(0);
    let trailing = assign_segments(text, &mut items);
    let mut errors = parser.errors;
    errors.sort_by_key(|e| (e.span.start, e.span.end));
    errors.dedup();
    Document {
        items,
        trailing,
        errors,
    }
}

/// Parse a `.tfvars` file.
pub fn parse_tfvars(text: &str) -> Document {
    parse(text, Mode::Vars)
}

/// Parse a `.tf` file.
pub fn parse_terraform(text: &str) -> Document {
    parse(text, Mode::Terraform)
}

/// Give every top-level item its lossless segment; returns the trailing span.
fn assign_segments(text: &str, items: &mut [Item]) -> Span {
    let b = text.as_bytes();
    let starts: Vec<usize> = items.iter().map(|i| i.span.start).collect();
    let mut prev = 0;
    for (idx, item) in items.iter_mut().enumerate() {
        let next_start = starts.get(idx + 1).copied().unwrap_or(b.len());
        let eol = line_end(b, item.span.end);
        let end = (eol + 1).min(b.len()).min(next_start).max(prev);
        item.segment = Span::new(prev, end);
        prev = end;
    }
    Span::new(prev, b.len())
}

/// Decode a quoted label token (`"..."`), returning `(value, has_interpolation)`.
fn decode_string(raw: &str) -> (String, bool) {
    let inner = raw.strip_prefix('"').unwrap_or(raw);
    let inner = inner.strip_suffix('"').unwrap_or(inner);
    let mut out = String::with_capacity(inner.len());
    let mut interp = false;
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(u @ ('u' | 'U')) => {
                    let width = if u == 'u' { 4 } else { 8 };
                    let hex: String = (0..width).filter_map(|_| chars.next()).collect();
                    if let Some(ch) = u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                        out.push(ch);
                    } else {
                        out.push('\\');
                        out.push(u);
                        out.push_str(&hex);
                    }
                }
                Some(other) => out.push(other),
                None => out.push('\\'),
            },
            '$' | '%' if chars.peek() == Some(&c) => {
                let mut ahead = chars.clone();
                ahead.next();
                if ahead.peek() == Some(&'{') {
                    chars.next();
                }
                out.push(c);
            }
            '$' | '%' if chars.peek() == Some(&'{') => {
                interp = true;
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    (out, interp)
}

/// Closing token kind for an opening bracket.
fn closer_of(kind: TokKind) -> Option<TokKind> {
    match kind {
        TokKind::LBrace => Some(TokKind::RBrace),
        TokKind::LBrack => Some(TokKind::RBrack),
        TokKind::LParen => Some(TokKind::RParen),
        _ => None,
    }
}

#[cfg(test)]
mod tests;

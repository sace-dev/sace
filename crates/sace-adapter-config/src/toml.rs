//! Strict TOML 1.0 parser, validator and section partitioner.
//!
//! Symbols: each top-level `key = value` before the first header, and each `[table]` /
//! `[[array.of.tables]]` header with everything up to the next one (so `[dependencies]` and
//! `[dev-dependencies]` are separate symbols). Comment lines directly above a statement belong to
//! it. Validation covers the whole TOML 1.0 grammar (strings, numbers, date-times, arrays,
//! inline tables) and the table-definition rules: duplicate keys, duplicate tables, tables
//! redefined across `[header]` / dotted-key / inline forms and arrays of tables.

use crate::part::Issue;

mod scalars;

use std::collections::BTreeMap;

/// One top-level TOML statement (a header, a `key = value` or a comment-only line).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    /// `key`, `table`, `array_table` or `comment` (a comment-only line).
    pub kind: &'static str,
    /// Normalised display (`name`, `[dependencies]`, `[[bin]]`, `[profile.dev.package."*"]`).
    pub display: String,
    /// Value kind of a `key` (`string`, `number`, `bool`, `datetime`, `array`, `table`).
    pub value: &'static str,
    /// Byte offset of the statement.
    pub at: usize,
}

/// Parse `text`: `Ok((statements, definition conflicts))` when the syntax is valid, otherwise
/// `Err(every issue)` (the syntax error, where parsing stopped, comes last).
pub fn parse(text: &str) -> Result<(Vec<Statement>, Vec<Issue>), Vec<Issue>> {
    let mut p = Parser::new(text);
    match p.run() {
        Ok(()) => Ok((p.statements, p.issues)),
        Err(e) => {
            p.issues.push(e);
            Err(p.issues)
        }
    }
}

/// The first syntax error (parsing stops there) plus every table / key definition conflict.
pub fn check(text: &str) -> Vec<Issue> {
    let mut out = match parse(text) {
        Ok((_, issues)) | Err(issues) => issues,
    };
    out.sort_by_key(|i| i.offset);
    out
}

/// Lossless partition of `text`, or `None` when it has a TOML syntax error.
pub fn partition(text: &str) -> Option<Vec<crate::part::Part>> {
    let (statements, _) = parse(text).ok()?;
    let mut chunker = crate::part::LineChunker::new(text);
    let mut comments = std::collections::BTreeSet::new();
    let mut in_root = true;
    for st in &statements {
        let line = chunker.line_at(st.at);
        match st.kind {
            "comment" => {
                comments.insert(line);
            }
            "key" if in_root => chunker.anchor(
                line,
                crate::part::Part::new("key", &st.display, st.value, 0, 0),
            ),
            "key" => {}
            kind => {
                in_root = false;
                let path = st
                    .display
                    .trim_matches(|c| c == '[' || c == ']')
                    .to_string();
                let value = if kind == "table" { "table" } else { "array" };
                let mut part = crate::part::Part::new(kind, &st.display, value, 0, 0);
                part.path = path;
                chunker.anchor(line, part);
            }
        }
    }
    let mut parts = chunker.finish(|idx, _| comments.contains(&idx));
    crate::part::dedupe_names(&mut parts);
    Some(parts)
}

/// What a key of the TOML document tree is, with the byte offset that defined it.
#[derive(Debug)]
enum Node {
    /// A plain value (also a static array), its kind, and its decoded value.
    Value(usize, &'static str, Value),
    /// A table only created as the prefix of a header (`[a.b]` creates `a`).
    Implicit(usize, BTreeMap<String, Node>),
    /// A table defined by a `[header]`.
    Header(usize, BTreeMap<String, Node>),
    /// A table defined by dotted keys (`a.b = 1` defines `a`).
    Dotted(usize, BTreeMap<String, Node>),
    /// An inline table `{ ... }` (closed for extension).
    Inline(usize, BTreeMap<String, Node>),
    /// An array of tables `[[a]]`.
    Array(usize, Vec<BTreeMap<String, Node>>),
}

/// Strict TOML 1.0 recursive-descent parser over bytes.
#[derive(Debug)]
struct Parser<'a> {
    src: &'a str,
    s: &'a [u8],
    i: usize,
    root: BTreeMap<String, Node>,
    /// Path of the table the following `key = value` lines go to (`None` after a bad header).
    current: Option<Vec<String>>,
    statements: Vec<Statement>,
    issues: Vec<Issue>,
}

impl<'a> Parser<'a> {
    const MAX_DEPTH: usize = 128;

    fn new(src: &'a str) -> Self {
        Self {
            src,
            s: src.as_bytes(),
            i: usize::from(src.starts_with('\u{feff}')) * 3,
            root: BTreeMap::new(),
            current: Some(Vec::new()),
            statements: Vec::new(),
            issues: Vec::new(),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn at(&self, k: usize) -> Option<u8> {
        self.s.get(self.i + k).copied()
    }

    fn found(&self) -> String {
        match self.src.get(self.i..).and_then(|r| r.chars().next()) {
            None => "end of file".into(),
            Some('\n') => "end of line".into(),
            Some(c) => format!("`{}`", c.escape_debug()),
        }
    }

    fn spaces(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.i += 1;
        }
    }

    /// Consume a comment starting at `#` (control characters are invalid in comments).
    fn comment(&mut self) -> Result<(), Issue> {
        while let Some(b) = self.peek() {
            if b == b'\n' || (b == b'\r' && self.at(1) == Some(b'\n')) {
                break;
            }
            if (b < 0x20 && b != b'\t') || b == 0x7f {
                return Err(Issue::new(
                    self.i,
                    "control character in comment",
                    "remove it",
                ));
            }
            self.i += 1;
        }
        Ok(())
    }

    /// Consume a line break; `false` at end of input.
    fn newline(&mut self) -> bool {
        match (self.peek(), self.at(1)) {
            (Some(b'\n'), _) => {
                self.i += 1;
                true
            }
            (Some(b'\r'), Some(b'\n')) => {
                self.i += 2;
                true
            }
            _ => false,
        }
    }

    /// Spaces, an optional comment, then a line break or the end of input.
    fn end_of_line(&mut self, what: &str) -> Result<(), Issue> {
        self.spaces();
        if self.peek() == Some(b'#') {
            self.comment()?;
        }
        if self.peek().is_none() || self.newline() {
            return Ok(());
        }
        Err(Issue::new(
            self.i,
            format!("expected a line break after {what}, found {}", self.found()),
            "put one statement per line (`key = value`, `[table]` or `[[array]]`)",
        ))
    }

    /// Parse the whole document.
    fn run(&mut self) -> Result<(), Issue> {
        loop {
            self.spaces();
            match self.peek() {
                None => return Ok(()),
                Some(b'#') => {
                    self.statements.push(Statement {
                        kind: "comment",
                        display: String::new(),
                        value: "text",
                        at: self.i,
                    });
                    self.comment()?;
                    if !self.newline() && self.peek().is_some() {
                        return Err(Issue::new(
                            self.i,
                            "stray carriage return",
                            "use `\\n` or `\\r\\n` line breaks",
                        ));
                    }
                }
                Some(b'\n' | b'\r') => {
                    if !self.newline() {
                        return Err(Issue::new(
                            self.i,
                            "stray carriage return",
                            "use `\\n` or `\\r\\n` line breaks",
                        ));
                    }
                }
                Some(b'[') => self.header()?,
                Some(_) => self.keyval_statement()?,
            }
        }
    }

    fn header(&mut self) -> Result<(), Issue> {
        let at = self.i;
        let array = self.at(1) == Some(b'[');
        self.i += if array { 2 } else { 1 };
        self.spaces();
        let key = self.key()?;
        self.spaces();
        let close: &[u8] = if array { b"]]" } else { b"]" };
        if !self.s[self.i..].starts_with(close) {
            return Err(Issue::new(
                self.i,
                format!(
                    "invalid table header: expected `{}`, found {}",
                    String::from_utf8_lossy(close),
                    self.found()
                ),
                "headers look like `[table]`, `[a.b]` or `[[array.of.tables]]`",
            ));
        }
        self.i += close.len();
        self.end_of_line("a table header")?;
        let name = Self::display_key(&key);
        let display = if array {
            format!("[[{name}]]")
        } else {
            format!("[{name}]")
        };
        self.statements.push(Statement {
            kind: if array { "array_table" } else { "table" },
            display: display.clone(),
            value: "table",
            at,
        });
        match Self::define_header(&mut self.root, &key, array, at, self.src) {
            Ok(()) => self.current = Some(key.into_iter().map(|(k, _)| k).collect()),
            Err(e) => {
                self.issues.push(e);
                self.current = None;
            }
        }
        Ok(())
    }

    fn keyval_statement(&mut self) -> Result<(), Issue> {
        let at = self.i;
        let (key, node) = self.keyval(0)?;
        self.end_of_line("a key/value pair")?;
        self.statements.push(Statement {
            kind: "key",
            display: Self::display_key(&key),
            value: match node {
                Node::Value(_, kind, _) => kind,
                _ => "table",
            },
            at,
        });
        if let Some(path) = self.current.clone()
            && let Some(table) = Self::table_at(&mut self.root, &path)
            && let Err(e) = Self::define_key(table, &key, node, self.src)
        {
            self.issues.push(e);
        }
        Ok(())
    }

    /// `key = value`; returns the key and the value's tree node.
    fn keyval(&mut self, depth: usize) -> Result<(Vec<(String, usize)>, Node), Issue> {
        let key = self.key()?;
        self.spaces();
        if self.peek() != Some(b'=') {
            return Err(Issue::new(
                self.i,
                format!("expected `=` after the key, found {}", self.found()),
                "write `key = value` (keys are bare `A-Za-z0-9_-`, \"quoted\" or 'literal')",
            ));
        }
        self.i += 1;
        self.spaces();
        let vat = self.i;
        let (kind, parsed) = self.value(depth)?;
        let node = match parsed {
            ParsedValue::Inline(table) => Node::Inline(vat, table),
            ParsedValue::Value(value) => Node::Value(vat, kind, value),
        };
        Ok((key, node))
    }

    /// A (possibly dotted) key; every part is returned decoded with its offset.
    fn key(&mut self) -> Result<Vec<(String, usize)>, Issue> {
        let mut parts = Vec::new();
        loop {
            let at = self.i;
            let part = match self.peek() {
                Some(b'"') if self.at(1) == Some(b'"') && self.at(2) == Some(b'"') => {
                    return Err(Issue::new(
                        at,
                        "multi-line strings cannot be keys",
                        "use a \"basic\" string key",
                    ));
                }
                Some(b'"') => self.basic_string()?,
                Some(b'\'') => self.literal_string()?,
                Some(b) if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' => {
                    let start = self.i;
                    while self
                        .peek()
                        .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                    {
                        self.i += 1;
                    }
                    self.src[start..self.i].to_string()
                }
                _ => {
                    return Err(Issue::new(
                        at,
                        format!(
                            "invalid key: expected a bare, \"quoted\" or 'literal' key, found {}",
                            self.found()
                        ),
                        "bare keys use only A-Za-z0-9_-; quote anything else",
                    ));
                }
            };
            parts.push((part, at));
            self.spaces();
            if self.peek() != Some(b'.') {
                return Ok(parts);
            }
            self.i += 1;
            self.spaces();
        }
    }

    /// One value; returns its kind and decoded representation.
    fn value(&mut self, depth: usize) -> Result<(&'static str, ParsedValue), Issue> {
        if depth > Self::MAX_DEPTH {
            return Err(Issue::new(
                self.i,
                format!("nesting deeper than {} levels", Self::MAX_DEPTH),
                "flatten the value",
            ));
        }
        let at = self.i;
        match self.peek() {
            Some(b'"') => {
                let text = if self.at(1) == Some(b'"') && self.at(2) == Some(b'"') {
                    self.multiline_string(b'"')?
                } else {
                    self.basic_string()?
                };
                Ok(("string", ParsedValue::Value(Value::String(text))))
            }
            Some(b'\'') => {
                let text = if self.at(1) == Some(b'\'') && self.at(2) == Some(b'\'') {
                    self.multiline_string(b'\'')?
                } else {
                    self.literal_string()?
                };
                Ok(("string", ParsedValue::Value(Value::String(text))))
            }
            Some(b'[') => self
                .array(depth)
                .map(|items| ("array", ParsedValue::Value(Value::Array(items)))),
            Some(b'{') => self
                .inline_table(depth)
                .map(|table| ("table", ParsedValue::Inline(table))),
            Some(b't' | b'f') => {
                for (word, val) in [("true", true), ("false", false)] {
                    if self.s[self.i..].starts_with(word.as_bytes())
                        && self.delimited(self.i + word.len())
                    {
                        self.i += word.len();
                        return Ok(("bool", ParsedValue::Value(Value::Bool(val))));
                    }
                }
                Err(self.invalid_value(at))
            }
            Some(b'+' | b'-' | b'0'..=b'9' | b'i' | b'n') => self.scalar(),
            None | Some(b'\n' | b'\r' | b'#') => Err(Issue::new(
                at,
                "missing value after `=`",
                "write a value: \"string\", 42, true, [..] or { .. }",
            )),
            Some(_) => Err(self.invalid_value(at)),
        }
    }

    fn invalid_value(&self, at: usize) -> Issue {
        Issue::new(
            at,
            format!("invalid value: found {}", self.found()),
            "strings need quotes; values are \"strings\", numbers, true/false, date-times, [arrays] or { inline = \"tables\" }",
        )
    }

    /// Whether the byte at `pos` ends a scalar token.
    fn delimited(&self, pos: usize) -> bool {
        matches!(
            self.s.get(pos),
            None | Some(b' ' | b'\t' | b'\n' | b'\r' | b',' | b']' | b'}' | b'#')
        )
    }

    /// Integers, floats, `inf` / `nan` and date-times.
    fn scalar(&mut self) -> Result<(&'static str, ParsedValue), Issue> {
        let at = self.i;
        let token_char =
            |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'+' | b'-' | b'.' | b':');
        while self.peek().is_some_and(token_char) {
            self.i += 1;
        }
        // `1979-05-27 07:32:00`: a space may separate the date and the time.
        if self.i - at == 10
            && self.peek() == Some(b' ')
            && self.at(1).is_some_and(|b| b.is_ascii_digit())
            && self.at(2).is_some_and(|b| b.is_ascii_digit())
            && self.at(3) == Some(b':')
        {
            self.i += 1;
            while self.peek().is_some_and(token_char) {
                self.i += 1;
            }
        }
        let tok = &self.src[at..self.i];
        if let Some(kind) = Self::classify_scalar(tok) {
            return Ok((kind, ParsedValue::Value(Value::Scalar(tok.to_string()))));
        }
        Err(Issue::new(
            at,
            format!("invalid number or date-time `{tok}`"),
            "numbers look like 42, -1_000, 0xff, 3.14, 1e9, inf; date-times like 1979-05-27T07:32:00Z (no leading zeros, `_` only between digits)",
        ))
    }

    /// Whitespace, line breaks and comments inside an array.
    fn array_gap(&mut self) -> Result<(), Issue> {
        loop {
            self.spaces();
            match self.peek() {
                Some(b'#') => self.comment()?,
                Some(b'\n' | b'\r') => {
                    if !self.newline() {
                        return Err(Issue::new(
                            self.i,
                            "stray carriage return",
                            "use `\\n` line breaks",
                        ));
                    }
                }
                _ => return Ok(()),
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<Vec<Value>, Issue> {
        let open = self.i;
        self.i += 1;
        let mut items = Vec::new();
        loop {
            self.array_gap()?;
            match self.peek() {
                Some(b']') => {
                    self.i += 1;
                    return Ok(items);
                }
                None => {
                    return Err(Issue::new(
                        open,
                        "unclosed array `[`",
                        "close the array with `]`",
                    ));
                }
                _ => {}
            }
            let (_, parsed) = self.value(depth + 1)?;
            items.push(match parsed {
                ParsedValue::Inline(table) => Value::Table(nodes_to_table(table)),
                ParsedValue::Value(value) => value,
            });
            self.array_gap()?;
            match self.peek() {
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    return Ok(items);
                }
                None => {
                    return Err(Issue::new(
                        open,
                        "unclosed array `[`",
                        "close the array with `]`",
                    ));
                }
                _ => {
                    return Err(Issue::new(
                        self.i,
                        format!("expected `,` or `]` in array, found {}", self.found()),
                        "separate array elements with commas",
                    ));
                }
            }
        }
    }

    fn inline_table(&mut self, depth: usize) -> Result<BTreeMap<String, Node>, Issue> {
        let open = self.i;
        self.i += 1;
        let mut table: BTreeMap<String, Node> = BTreeMap::new();
        self.spaces();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(table);
        }
        let unclosed = || {
            Issue::new(
                open,
                "unclosed inline table `{` (inline tables must close on the same line)",
                "close it with `}` on this line, or use a [table] section",
            )
        };
        loop {
            if matches!(self.peek(), None | Some(b'\n' | b'\r')) {
                return Err(unclosed());
            }
            let (key, node) = self.keyval(depth + 1)?;
            if let Err(e) = Self::define_key(&mut table, &key, node, self.src) {
                self.issues.push(e);
            }
            self.spaces();
            match self.peek() {
                Some(b',') => {
                    let comma = self.i;
                    self.i += 1;
                    self.spaces();
                    if self.peek() == Some(b'}') {
                        return Err(Issue::new(
                            comma,
                            "trailing comma in inline table",
                            "remove the comma before `}`",
                        ));
                    }
                }
                Some(b'}') => {
                    self.i += 1;
                    return Ok(table);
                }
                None | Some(b'\n' | b'\r') => return Err(unclosed()),
                _ => {
                    return Err(Issue::new(
                        self.i,
                        format!(
                            "expected `,` or `}}` in inline table, found {}",
                            self.found()
                        ),
                        "separate inline-table pairs with commas",
                    ));
                }
            }
        }
    }
}

/// A TOML table mapping decoded keys to values.
pub type Table = BTreeMap<String, Value>;

/// A decoded TOML 1.0 value produced by [`parse_table`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    String(String),
    Bool(bool),
    Scalar(String),
    Array(Vec<Self>),
    Table(Table),
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Self]> {
        match self {
            Self::Array(items) => Some(items.as_slice()),
            _ => None,
        }
    }

    pub fn as_table(&self) -> Option<&Table> {
        match self {
            Self::Table(table) => Some(table),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&Self> {
        self.as_table().and_then(|table| table.get(key))
    }
}

/// Parse a TOML 1.0 document into a decoded [`Table`], failing closed on any syntax or
/// key/table definition conflict.
pub fn parse_table(text: &str) -> Result<Table, String> {
    let mut p = Parser::new(text);
    if let Err(e) = p.run() {
        return Err(e.message);
    }
    if let Some(issue) = p.issues.first() {
        return Err(issue.message.clone());
    }
    Ok(nodes_to_table(p.root))
}

fn nodes_to_table(nodes: BTreeMap<String, Node>) -> Table {
    nodes
        .into_iter()
        .map(|(k, node)| (k, node_to_value(node)))
        .collect()
}

fn node_to_value(node: Node) -> Value {
    match node {
        Node::Value(_, _, value) => value,
        Node::Implicit(_, map)
        | Node::Header(_, map)
        | Node::Dotted(_, map)
        | Node::Inline(_, map) => Value::Table(nodes_to_table(map)),
        Node::Array(_, items) => Value::Array(
            items
                .into_iter()
                .map(|m| Value::Table(nodes_to_table(m)))
                .collect(),
        ),
    }
}

enum ParsedValue {
    Value(Value),
    Inline(BTreeMap<String, Node>),
}

#[cfg(test)]
mod tests;

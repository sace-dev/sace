//! The TOML value subset `sace.toml` and `local.toml` are written in: strings, booleans, arrays
//! and tables (headers, arrays of tables, dotted keys, inline tables). The full TOML 1.0 grammar
//! and its table-definition rules are checked first by the config adapter's strict validator
//! ([`sace_adapter_config::toml::check`]); this parser then reads the values. Numbers, date-times
//! and multi-line strings are valid TOML but never a repo fact here, so they are refused with the
//! line they are on.

use std::collections::BTreeMap;

/// One parsed value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    String(String),
    Bool(bool),
    Integer(u64),
    Array(Vec<Value>),
    Table(BTreeMap<String, Value>),
}

impl Value {
    /// Short type name for diagnostics.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::String(_) => "a string",
            Self::Bool(_) => "a boolean",
            Self::Integer(_) => "an integer",
            Self::Array(_) => "an array",
            Self::Table(_) => "a table",
        }
    }
}

/// A syntax error or an unsupported value, with its 1-based line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub line: u32,
    pub message: String,
}

/// Parse `text` into its root table.
pub fn parse(text: &str) -> Result<BTreeMap<String, Value>, ParseError> {
    if let Some(issue) = sace_adapter_config::toml::check(text).into_iter().next() {
        return Err(ParseError {
            line: sace_adapter_config::part::line_of(text, issue.offset),
            message: format!("invalid TOML: {}", issue.message),
        });
    }
    Parser {
        text,
        bytes: text.as_bytes(),
        at: 0,
    }
    .document()
}

struct Parser<'a> {
    text: &'a str,
    bytes: &'a [u8],
    at: usize,
}

const UNSUPPORTED: &str = "only strings, booleans, arrays and tables are allowed here (numbers, \
                           dates and multi-line strings are not repo facts)";

impl Parser<'_> {
    fn error(&self, message: impl Into<String>) -> ParseError {
        ParseError {
            line: sace_adapter_config::part::line_of(self.text, self.at),
            message: message.into(),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn starts_with(&self, s: &str) -> bool {
        self.bytes[self.at..].starts_with(s.as_bytes())
    }

    /// Spaces and tabs only.
    fn skip_blank(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t')) {
            self.at += 1;
        }
    }

    fn skip_comment(&mut self) {
        if self.peek() == Some(b'#') {
            while !matches!(self.peek(), None | Some(b'\n')) {
                self.at += 1;
            }
        }
    }

    /// Blanks, comments and newlines (between statements and inside arrays).
    fn skip_space(&mut self) {
        loop {
            self.skip_blank();
            self.skip_comment();
            match self.peek() {
                Some(b'\n' | b'\r') => self.at += 1,
                _ => return,
            }
        }
    }

    /// Rest of a statement line: blanks, an optional comment, then a newline or the end.
    fn end_of_line(&mut self) -> Result<(), ParseError> {
        self.skip_blank();
        self.skip_comment();
        match self.peek() {
            None => Ok(()),
            Some(b'\n') => {
                self.at += 1;
                Ok(())
            }
            Some(b'\r') if self.bytes.get(self.at + 1) == Some(&b'\n') => {
                self.at += 2;
                Ok(())
            }
            Some(_) => Err(self.error("expected the end of the line")),
        }
    }

    fn expect(&mut self, byte: u8) -> Result<(), ParseError> {
        if self.peek() == Some(byte) {
            self.at += 1;
            Ok(())
        } else {
            Err(self.error(format!("expected `{}`", char::from(byte))))
        }
    }

    fn document(mut self) -> Result<BTreeMap<String, Value>, ParseError> {
        let mut root = BTreeMap::new();
        let mut current: Vec<String> = Vec::new();
        loop {
            self.skip_space();
            let Some(byte) = self.peek() else {
                return Ok(root);
            };
            if byte == b'[' {
                let array = self.starts_with("[[");
                self.at += if array { 2 } else { 1 };
                self.skip_blank();
                let path = self.key_path()?;
                self.skip_blank();
                self.expect(b']')?;
                if array {
                    self.expect(b']')?;
                }
                self.end_of_line()?;
                if array {
                    let (last, parent) =
                        path.split_last().ok_or_else(|| self.error("empty key"))?;
                    let table = self.table_at(&mut root, parent)?;
                    match table
                        .entry(last.clone())
                        .or_insert_with(|| Value::Array(Vec::new()))
                    {
                        Value::Array(items) => items.push(Value::Table(BTreeMap::new())),
                        _ => return Err(self.error(format!("`{last}` is not an array of tables"))),
                    }
                } else {
                    self.table_at(&mut root, &path)?;
                }
                current = path;
            } else {
                let path = self.key_path()?;
                self.skip_blank();
                self.expect(b'=')?;
                self.skip_blank();
                let mut full = current.clone();
                full.extend(path);
                let value = if matches!(full.as_slice(), [section, _, key]
                    if section == "codegen" && key == "timeout_ms")
                {
                    let start = self.at;
                    if self.peek() == Some(b'+') {
                        self.at += 1;
                    }
                    while self.peek().is_some_and(|b| b.is_ascii_digit() || b == b'_') {
                        self.at += 1;
                    }
                    let millis = self.text[start..self.at]
                        .replace('_', "")
                        .parse::<u64>()
                        .map_err(|_| self.error("expected an unsigned decimal timeout_ms"))?;
                    // Keep this field's decimal digits in the parser's existing scalar format.
                    Value::String(millis.to_string())
                } else if (matches!(full.as_slice(), [section, key]
                    if section == "policy"
                        && matches!(key.as_str(), "max_container_lines" | "max_symbol_lines"
                            | "warn_container_lines" | "warn_symbol_lines"
                            | "min_spillover_lines"))
                    || matches!(full.as_slice(), [section, _, key]
                        if section == "tests" && key == "timeout_secs"))
                    && self
                        .peek()
                        .is_some_and(|b| b.is_ascii_digit() || b == b'+' || b == b'-')
                {
                    let start = self.at;
                    if self.peek() == Some(b'+') {
                        self.at += 1;
                    }
                    while self.peek().is_some_and(|b| b.is_ascii_digit() || b == b'_') {
                        self.at += 1;
                    }
                    let count = self.text[start..self.at]
                        .replace('_', "")
                        .parse::<u64>()
                        .map_err(|_| self.error("expected a positive unsigned integer"))?;
                    Value::Integer(count)
                } else {
                    self.value()?
                };
                self.end_of_line()?;
                self.insert(&mut root, &full, value)?;
            }
        }
    }

    /// The table at `path` below `root` (created when missing; an array of tables resolves to
    /// its last element, as TOML defines).
    fn table_at<'t>(
        &self,
        root: &'t mut BTreeMap<String, Value>,
        path: &[String],
    ) -> Result<&'t mut BTreeMap<String, Value>, ParseError> {
        let mut table = root;
        for key in path {
            let slot = table
                .entry(key.clone())
                .or_insert_with(|| Value::Table(BTreeMap::new()));
            table = match slot {
                Value::Table(t) => t,
                Value::Array(items) => match items.last_mut() {
                    Some(Value::Table(t)) => t,
                    _ => return Err(self.error(format!("`{key}` is not a table"))),
                },
                _ => return Err(self.error(format!("`{key}` is not a table"))),
            };
        }
        Ok(table)
    }

    fn insert(
        &self,
        root: &mut BTreeMap<String, Value>,
        path: &[String],
        value: Value,
    ) -> Result<(), ParseError> {
        let (last, parent) = path.split_last().ok_or_else(|| self.error("empty key"))?;
        let table = self.table_at(root, parent)?;
        if table.insert(last.clone(), value).is_some() {
            return Err(self.error(format!("duplicate key `{last}`")));
        }
        Ok(())
    }

    /// `a`, `a.b`, `"quoted".c` (blanks allowed around the dots).
    fn key_path(&mut self) -> Result<Vec<String>, ParseError> {
        let mut path = vec![self.key()?];
        loop {
            self.skip_blank();
            if self.peek() != Some(b'.') {
                return Ok(path);
            }
            self.at += 1;
            self.skip_blank();
            path.push(self.key()?);
        }
    }

    fn key(&mut self) -> Result<String, ParseError> {
        match self.peek() {
            Some(b'"') => self.basic_string(),
            Some(b'\'') => self.literal_string(),
            _ => {
                let start = self.at;
                while self
                    .peek()
                    .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                {
                    self.at += 1;
                }
                if start == self.at {
                    return Err(self.error("expected a key"));
                }
                Ok(self.text[start..self.at].to_string())
            }
        }
    }

    fn value(&mut self) -> Result<Value, ParseError> {
        match self.peek() {
            Some(b'"') if self.starts_with("\"\"\"") => Err(self.error(UNSUPPORTED)),
            Some(b'\'') if self.starts_with("'''") => Err(self.error(UNSUPPORTED)),
            Some(b'"') => self.basic_string().map(Value::String),
            Some(b'\'') => self.literal_string().map(Value::String),
            Some(b'[') => self.array(),
            Some(b'{') => self.inline_table(),
            Some(b't') if self.keyword("true") => Ok(Value::Bool(true)),
            Some(b'f') if self.keyword("false") => Ok(Value::Bool(false)),
            _ => Err(self.error(UNSUPPORTED)),
        }
    }

    fn keyword(&mut self, word: &str) -> bool {
        let end = self.at + word.len();
        let delimited = self
            .bytes
            .get(end)
            .is_none_or(|b| !(b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-'));
        if self.starts_with(word) && delimited {
            self.at = end;
            true
        } else {
            false
        }
    }

    fn array(&mut self) -> Result<Value, ParseError> {
        self.at += 1;
        let mut items = Vec::new();
        loop {
            self.skip_space();
            if self.peek() == Some(b']') {
                self.at += 1;
                return Ok(Value::Array(items));
            }
            items.push(self.value()?);
            self.skip_space();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b']') => {}
                _ => return Err(self.error("expected `,` or `]`")),
            }
        }
    }

    fn inline_table(&mut self) -> Result<Value, ParseError> {
        self.at += 1;
        let mut table = BTreeMap::new();
        self.skip_blank();
        if self.peek() == Some(b'}') {
            self.at += 1;
            return Ok(Value::Table(table));
        }
        loop {
            self.skip_blank();
            let path = self.key_path()?;
            self.skip_blank();
            self.expect(b'=')?;
            self.skip_blank();
            let value = self.value()?;
            self.insert(&mut table, &path, value)?;
            self.skip_blank();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b'}') => {
                    self.at += 1;
                    return Ok(Value::Table(table));
                }
                _ => return Err(self.error("expected `,` or `}`")),
            }
        }
    }

    fn literal_string(&mut self) -> Result<String, ParseError> {
        self.at += 1;
        let start = self.at;
        while !matches!(self.peek(), None | Some(b'\'' | b'\n')) {
            self.at += 1;
        }
        let out = self.text[start..self.at].to_string();
        self.expect(b'\'')?;
        Ok(out)
    }

    fn basic_string(&mut self) -> Result<String, ParseError> {
        self.at += 1;
        let mut out = String::new();
        loop {
            let rest = &self.text[self.at..];
            let Some(c) = rest.chars().next() else {
                return Err(self.error("unterminated string"));
            };
            self.at += c.len_utf8();
            match c {
                '"' => return Ok(out),
                '\n' => return Err(self.error("unterminated string")),
                '\\' => {
                    let esc = self
                        .peek()
                        .ok_or_else(|| self.error("unterminated string"))?;
                    self.at += 1;
                    match esc {
                        b'b' => out.push('\u{8}'),
                        b't' => out.push('\t'),
                        b'n' => out.push('\n'),
                        b'f' => out.push('\u{c}'),
                        b'r' => out.push('\r'),
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'u' => out.push(self.unicode(4)?),
                        b'U' => out.push(self.unicode(8)?),
                        _ => return Err(self.error("invalid escape")),
                    }
                }
                other => out.push(other),
            }
        }
    }

    fn unicode(&mut self, digits: usize) -> Result<char, ParseError> {
        let hex = self
            .text
            .get(self.at..self.at + digits)
            .ok_or_else(|| self.error("invalid unicode escape"))?;
        let code =
            u32::from_str_radix(hex, 16).map_err(|_| self.error("invalid unicode escape"))?;
        self.at += digits;
        char::from_u32(code).ok_or_else(|| self.error("invalid unicode escape"))
    }
}

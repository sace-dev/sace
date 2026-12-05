//! Statement classifier: symbol kind, name, contract surface, header errors and cross-symbol
//! name references of ONE SQL statement.

mod parse;
mod refs;
mod table;

pub use self::parse::{parse_create, parse_other};
pub use self::refs::{nested_refs, scan_refs};
pub use self::table::{
    alter_added_columns, is_constraint_element, parse_table_body, plain_columns, reference_columns,
    table_element,
};
use crate::lexer::{Dialect, TokKind, lex};

/// A code token (no whitespace / comments) of a statement; `start` is a byte offset into the
/// text handed to [`analyze`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tok<'a> {
    pub kind: TokKind,
    pub text: &'a str,
    pub start: usize,
}

/// Normalized (possibly schema-qualified) object name: unquoted parts lowercased, quoted parts
/// verbatim.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct QName(pub Vec<String>);

impl QName {
    /// Last part (the object's own name).
    pub fn last(&self) -> &str {
        self.0.last().map_or("", String::as_str)
    }

    /// Schema qualifier (`a.b` of `a.b.c`), `""` when unqualified.
    pub fn qualifier(&self) -> String {
        let n = self.0.len().saturating_sub(1);
        self.0[..n].join(".")
    }

    /// Dotted form.
    pub fn dotted(&self) -> String {
        self.0.join(".")
    }
}

/// How a statement uses a referenced name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RefRole {
    /// `REFERENCES t` (column / table `FOREIGN KEY` constraint). Validated.
    ForeignKey,
    /// `ON t` of `CREATE INDEX` / `TRIGGER` / `POLICY`. Validated.
    On,
    /// `FROM` / `JOIN` / `INHERITS` / `GRANT ... ON` relation reads.
    Read,
    /// `INSERT INTO` / `UPDATE` / `DELETE FROM` / `ALTER` / `DROP` / `TRUNCATE` targets.
    Write,
    /// `EXECUTE FUNCTION f` / `CALL p`.
    Exec,
}

/// One name reference at byte `offset` of the analysed text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameRef {
    pub role: RefRole,
    pub name: QName,
    pub offset: usize,
}

/// Columns of `table` that one statement names: the `(x, y)` list of `REFERENCES t (x, y)` (a
/// column or table `FOREIGN KEY` constraint, also inside `ALTER TABLE`) or the plain column items
/// of `CREATE INDEX ... ON t (...)` (expression items such as `(lower(email))` are skipped).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColRef {
    /// [`RefRole::ForeignKey`] or [`RefRole::On`] (`CREATE INDEX`).
    pub role: RefRole,
    pub table: QName,
    /// `(lowercased column name, byte offset)` of each named column.
    pub columns: Vec<(String, usize)>,
}

/// Everything extracted from one statement.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Stmt {
    /// `table`, `view`, `materialized_view`, `index`, `function`, `procedure`, `trigger`,
    /// `type`, `enum`, `domain`, `policy`, `sequence` or `statement`.
    pub kind: &'static str,
    /// Statement verb (`create_table`, `alter_table`, `insert`, `delimiter`, ...).
    pub verb: String,
    /// Defined object (DDL kinds) or target object (statements).
    pub name: Option<QName>,
    /// Display name before de-duplication (`users`, `insert users`).
    pub display: String,
    /// Schema qualifier of a defined object (`""` when unqualified / for statements).
    pub namespace: String,
    /// `CREATE OR REPLACE` / `CREATE ... IF NOT EXISTS` (re-definition is intended).
    pub soft_create: bool,
    /// The name was derived (unnamed `CREATE INDEX ON t (c)` -> `t_c_idx`), not written.
    pub synthesized_name: bool,
    pub refs: Vec<NameRef>,
    /// Contract surface (see the crate docs).
    pub contract: String,
    /// Malformed-header errors: `(byte offset, message)`.
    pub errors: Vec<(usize, String)>,
    /// Columns this statement names on a table (see [`ColRef`]).
    pub col_refs: Vec<ColRef>,
    /// Lowercased column names: of a `CREATE TABLE`, or those an `ALTER TABLE` adds / renames to.
    pub columns: Vec<String>,
    /// A `CREATE TABLE` that does not list every column (`AS <query>`, `LIKE`, `INHERITS`,
    /// `PARTITION OF`, `OF type`, `USING module(...)`): its columns are never validated.
    pub columns_open: bool,
}

/// Normalized identifier text of a `Word` / `QuotedIdent` token.
pub fn ident(t: &Tok<'_>) -> String {
    match t.kind {
        TokKind::QuotedIdent if !t.text.is_empty() => {
            let (q, rest) = t.text.split_at(1);
            let inner = rest.strip_suffix(q).unwrap_or(rest);
            inner.replace(&format!("{q}{q}"), q)
        }
        _ => t.text.to_ascii_lowercase(),
    }
}

/// Code tokens of `text` (comments and whitespace dropped).
pub fn code_tokens(text: &str, dialect: Dialect) -> Vec<Tok<'_>> {
    lex(text, dialect)
        .into_iter()
        .filter(|t| {
            !matches!(
                t.kind,
                TokKind::Space | TokKind::LineComment | TokKind::BlockComment
            )
        })
        .map(|t| Tok {
            kind: t.kind,
            text: &text[t.start..t.end],
            start: t.start,
        })
        .collect()
}

/// Deterministic normalized text of `toks`: words lowercased, single spaces between adjacent
/// words / literals, no spaces around punctuation.
pub fn normalize(toks: &[Tok<'_>]) -> String {
    let mut out = String::new();
    let mut prev_wordish = false;
    let mut prev_close = false;
    for t in toks {
        let wordish = matches!(
            t.kind,
            TokKind::Word
                | TokKind::QuotedIdent
                | TokKind::Number
                | TokKind::Str
                | TokKind::DollarStr
                | TokKind::Param
        );
        if wordish && (prev_wordish || prev_close) {
            out.push(' ');
        }
        prev_close = t.kind == TokKind::Punct && t.text == ")";
        match t.kind {
            TokKind::Word => out.push_str(&t.text.to_ascii_lowercase()),
            TokKind::QuotedIdent => out.push_str(&ident(t)),
            _ => out.push_str(t.text),
        }
        prev_wordish = wordish;
    }
    out
}

/// Canonical spelling of a column / parameter type (`INT4` -> `integer`, `character varying(9)`
/// -> `varchar(9)`, `timestamp with time zone` -> `timestamptz`).
pub fn normalize_type(toks: &[Tok<'_>]) -> String {
    let raw = normalize(toks);
    let split = raw.find(['(', '[']).unwrap_or(raw.len());
    let (base, suffix) = raw.split_at(split);
    let base = base.trim();
    let multi = [
        ("double precision", "double precision"),
        ("character varying", "varchar"),
        ("timestamp with time zone", "timestamptz"),
        ("timestamp without time zone", "timestamp"),
        ("time with time zone", "timetz"),
        ("time without time zone", "time"),
    ];
    if let Some((_, to)) = multi.iter().find(|(from, _)| base == *from) {
        return format!("{to}{suffix}");
    }
    let (first, rest) = base.split_once(' ').unwrap_or((base, ""));
    let mapped = match first {
        "int" | "int4" | "integer" => "integer",
        "int8" | "bigint" => "bigint",
        "int2" | "smallint" => "smallint",
        "bool" | "boolean" => "boolean",
        "float8" => "double precision",
        "float4" | "real" => "real",
        "varchar" => "varchar",
        "character" | "char" => "char",
        "decimal" | "numeric" => "numeric",
        "timestamptz" => "timestamptz",
        "serial4" => "serial",
        "serial8" => "bigserial",
        other => other,
    };
    if rest.is_empty() {
        format!("{mapped}{suffix}")
    } else {
        format!("{mapped} {rest}{suffix}")
    }
}

/// Plain text of the comments in `trivia` (a statement's leading lines): `--` / `/* */` markers
/// stripped, lines joined with single spaces.
pub fn doc_of(trivia: &str, dialect: Dialect) -> String {
    let mut words: Vec<String> = Vec::new();
    for t in lex(trivia, dialect) {
        let raw = &trivia[t.start..t.end];
        let text = match t.kind {
            TokKind::LineComment => raw.trim_start_matches(['-', '#']),
            TokKind::BlockComment => raw
                .trim_start_matches("/*")
                .trim_end_matches("*/")
                .trim_matches('*'),
            _ => continue,
        };
        for line in text.lines() {
            let line = line.trim().trim_start_matches('*').trim();
            if !line.is_empty() {
                words.push(line.to_string());
            }
        }
    }
    words.join(" ")
}

/// Keywords that never start an object name.
pub fn is_clause_word(w: &str) -> bool {
    const CLAUSE: &[&str] = &[
        "select",
        "from",
        "where",
        "join",
        "inner",
        "left",
        "right",
        "full",
        "cross",
        "natural",
        "on",
        "using",
        "group",
        "order",
        "limit",
        "having",
        "window",
        "union",
        "except",
        "intersect",
        "returning",
        "set",
        "values",
        "lateral",
        "offset",
        "fetch",
        "for",
        "with",
        "when",
        "then",
        "else",
        "end",
        "and",
        "or",
        "not",
        "as",
        "into",
        "to",
        "is",
        "in",
        "begin",
        "do",
        "default",
        "only",
        "if",
        "exists",
        "outer",
    ];
    CLAUSE.iter().any(|k| w.eq_ignore_ascii_case(k))
}

/// Whether `t` can be (part of) an object name.
pub fn is_name_token(t: &Tok<'_>) -> bool {
    t.kind == TokKind::QuotedIdent || (t.kind == TokKind::Word && !is_clause_word(t.text))
}

/// Parser cursor over the code tokens of one statement.
#[derive(Debug)]
pub struct Cursor<'t, 'a> {
    t: &'t [Tok<'a>],
    i: usize,
}

impl<'a> Cursor<'_, 'a> {
    pub fn get(&self, k: usize) -> Option<Tok<'a>> {
        self.t.get(k).copied()
    }

    pub fn peek(&self) -> Option<Tok<'a>> {
        self.get(self.i)
    }

    pub fn is_kw_at(&self, k: usize, w: &str) -> bool {
        self.get(k)
            .is_some_and(|t| t.kind == TokKind::Word && t.text.eq_ignore_ascii_case(w))
    }

    pub fn is_kw(&self, w: &str) -> bool {
        self.is_kw_at(self.i, w)
    }

    pub fn is_punct(&self, c: &str) -> bool {
        self.peek()
            .is_some_and(|t| t.kind == TokKind::Punct && t.text == c)
    }

    pub fn eat_kw(&mut self, w: &str) -> bool {
        let hit = self.is_kw(w);
        if hit {
            self.i += 1;
        }
        hit
    }

    /// `IF [NOT] EXISTS`.
    pub fn eat_if_exists(&mut self) -> bool {
        if self.is_kw("if")
            && (self.is_kw_at(self.i + 1, "exists")
                || (self.is_kw_at(self.i + 1, "not") && self.is_kw_at(self.i + 2, "exists")))
        {
            self.i += if self.is_kw_at(self.i + 1, "not") {
                3
            } else {
                2
            };
            return true;
        }
        false
    }

    /// Offset of the current token (or the end of the last one).
    pub fn offset(&self) -> usize {
        self.peek()
            .map(|t| t.start)
            .or_else(|| self.t.last().map(|t| t.start + t.text.len()))
            .unwrap_or(0)
    }

    /// Qualified name `a.b.c` (identifier parts only).
    pub fn qname(&mut self) -> Option<QName> {
        let first = self.peek()?;
        if !is_name_token(&first) {
            return None;
        }
        let mut parts = vec![ident(&first)];
        self.i += 1;
        while self.is_punct(".") && self.get(self.i + 1).is_some_and(|t| is_name_token(&t)) {
            if let Some(t) = self.get(self.i + 1) {
                parts.push(ident(&t));
            }
            self.i += 2;
        }
        Some(QName(parts))
    }

    /// Index of the `)` matching the `(` at `open` (or `t.len()` when unbalanced).
    pub fn close_of(&self, open: usize) -> usize {
        let mut depth = 0usize;
        for (k, t) in self.t.iter().enumerate().skip(open) {
            if t.kind == TokKind::Punct {
                match t.text {
                    "(" => depth += 1,
                    ")" => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            return k;
                        }
                    }
                    _ => {}
                }
            }
        }
        self.t.len()
    }

    /// Index of the first top-level keyword `w` at or after `from`.
    pub fn find_kw(&self, from: usize, w: &str) -> Option<usize> {
        let mut depth = 0usize;
        for (k, t) in self.t.iter().enumerate().skip(from) {
            match (t.kind, t.text) {
                (TokKind::Punct, "(") => depth += 1,
                (TokKind::Punct, ")") => depth = depth.saturating_sub(1),
                (TokKind::Word, x) if depth == 0 && x.eq_ignore_ascii_case(w) => return Some(k),
                _ => {}
            }
        }
        None
    }
}

/// Split `t[from..to]` at top-level commas.
pub fn split_commas<'t, 'a>(t: &'t [Tok<'a>], from: usize, to: usize) -> Vec<&'t [Tok<'a>]> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = from;
    let to = to.min(t.len());
    for k in from..to {
        match (t[k].kind, t[k].text) {
            (TokKind::Punct, "(" | "[") => depth += 1,
            (TokKind::Punct, ")" | "]") => depth = depth.saturating_sub(1),
            (TokKind::Punct, ",") if depth == 0 => {
                out.push(&t[start..k]);
                start = k + 1;
            }
            _ => {}
        }
    }
    if start < to || !out.is_empty() {
        out.push(&t[start.min(to)..to]);
    }
    out
}

/// Words that start a type name (to tell `name type` parameters from bare `type` ones).
pub fn is_type_word(w: &str) -> bool {
    const TYPES: &[&str] = &[
        "int",
        "integer",
        "bigint",
        "smallint",
        "tinyint",
        "mediumint",
        "int2",
        "int4",
        "int8",
        "serial",
        "bigserial",
        "smallserial",
        "text",
        "varchar",
        "char",
        "character",
        "nchar",
        "boolean",
        "bool",
        "numeric",
        "decimal",
        "real",
        "double",
        "float",
        "float4",
        "float8",
        "date",
        "time",
        "timestamp",
        "timestamptz",
        "timetz",
        "interval",
        "uuid",
        "json",
        "jsonb",
        "bytea",
        "money",
        "inet",
        "cidr",
        "macaddr",
        "xml",
        "setof",
        "record",
        "void",
        "trigger",
        "anyelement",
        "anyarray",
        "blob",
        "longtext",
        "mediumtext",
        "tinytext",
        "datetime",
        "year",
        "bit",
        "varbinary",
        "binary",
        "regclass",
        "oid",
        "name",
        "citext",
        "point",
        "geometry",
        "tsvector",
        "tsquery",
        "hstore",
        "enum",
        "unsigned",
    ];
    TYPES.iter().any(|k| w.eq_ignore_ascii_case(k))
}

/// Type of one function parameter (mode, name and default stripped).
pub fn param_type(toks: &[Tok<'_>]) -> String {
    let mut t = toks;
    if let Some(first) = t.first()
        && first.kind == TokKind::Word
        && ["in", "out", "inout", "variadic"]
            .iter()
            .any(|m| first.text.eq_ignore_ascii_case(m))
        && t.len() > 1
    {
        t = &t[1..];
    }
    let cut = t
        .iter()
        .position(|x| {
            (x.kind == TokKind::Word && x.text.eq_ignore_ascii_case("default"))
                || (x.kind == TokKind::Punct && x.text == "=")
        })
        .unwrap_or(t.len());
    t = &t[..cut];
    if t.len() >= 2 {
        let first = t[0];
        let second = t[1];
        let type_pair = first.kind == TokKind::Word
            && is_type_word(first.text)
            && ((second.kind == TokKind::Punct && (second.text == "(" || second.text == "["))
                || (second.kind == TokKind::Word
                    && [
                        "precision",
                        "varying",
                        "with",
                        "without",
                        "unsigned",
                        "signed",
                        "zerofill",
                    ]
                    .iter()
                    .any(|k| second.text.eq_ignore_ascii_case(k))));
        if !type_pair {
            t = &t[1..];
        }
    }
    normalize_type(t)
}

/// Output column name of one SELECT-list item.
pub fn select_item_name(item: &[Tok<'_>]) -> String {
    let n = item.len();
    let Some(last) = item.last() else {
        return String::new();
    };
    if is_name_token(last) {
        let prev = n.checked_sub(2).and_then(|k| item.get(k));
        match prev {
            None => return ident(last),
            Some(p) if p.kind == TokKind::Punct && p.text == "." => return ident(last),
            Some(p) if p.kind == TokKind::Word && p.text.eq_ignore_ascii_case("as") => {
                return ident(last);
            }
            Some(p)
                if matches!(
                    p.kind,
                    TokKind::Word | TokKind::QuotedIdent | TokKind::Number | TokKind::Str
                ) || (p.kind == TokKind::Punct && p.text == ")") =>
            {
                return ident(last);
            }
            Some(_) => {}
        }
    }
    normalize(item)
}

/// Output column names of the first top-level SELECT list at or after token `from`.
pub fn select_list(p: &Cursor<'_, '_>, from: usize) -> Vec<String> {
    let Some(sel) = p.find_kw(from, "select") else {
        return Vec::new();
    };
    let mut start = sel + 1;
    if p.is_kw_at(start, "distinct") {
        start += 1;
        if p.is_kw_at(start, "on") && p.get(start + 1).is_some_and(|t| t.text == "(") {
            start = p.close_of(start + 1) + 1;
        }
    } else if p.is_kw_at(start, "all") {
        start += 1;
    }
    let end = [
        "from",
        "where",
        "union",
        "except",
        "intersect",
        "group",
        "order",
        "limit",
    ]
    .iter()
    .filter_map(|w| p.find_kw(start, w))
    .min()
    .unwrap_or(p.t.len());
    split_commas(p.t, start, end)
        .iter()
        .filter(|c| !c.is_empty())
        .map(|c| select_item_name(c))
        .collect()
}

/// Analyse the statement whose code is `text[code.0..code.1]`.
pub fn analyze(text: &str, code: (usize, usize), dialect: Dialect) -> Stmt {
    let (s, e) = (code.0.min(text.len()), code.1.min(text.len()));
    let slice = &text[s..e];
    let mut toks = code_tokens(slice, dialect);
    for t in &mut toks {
        t.start += s;
    }
    // A terminator is not part of the statement's shape.
    while toks
        .last()
        .is_some_and(|t| t.kind == TokKind::Punct && t.text == ";")
    {
        toks.pop();
    }
    let mut st = Stmt {
        kind: "statement",
        ..Stmt::default()
    };
    let Some(first) = toks.first().copied() else {
        return st;
    };
    if first.kind == TokKind::Word && first.text.eq_ignore_ascii_case("delimiter") {
        let rest = slice
            .get(first.start - s + first.text.len()..)
            .unwrap_or("");
        let d = rest.trim();
        st.verb = "delimiter".into();
        st.display = format!("delimiter {d}");
        st.contract = st.display.clone();
        return st;
    }
    let mut p = Cursor { t: &toks, i: 1 };
    if first.kind == TokKind::Word && first.text.eq_ignore_ascii_case("create") {
        parse_create(&mut p, &mut st);
    } else {
        parse_other(&mut p, &mut st, first);
    }
    let routine = matches!(st.kind, "function" | "procedure" | "trigger") || st.verb == "do";
    scan_refs(&toks, routine, dialect, &mut st.refs);
    reference_columns(&toks, &mut st.col_refs);
    if st.kind == "statement" {
        if st.name.is_none()
            && let Some(r) = st
                .refs
                .iter()
                .find(|r| matches!(r.role, RefRole::Write | RefRole::Exec))
                .or_else(|| st.refs.iter().find(|r| r.role == RefRole::Read))
        {
            st.name = Some(r.name.clone());
        }
        st.display = match &st.name {
            Some(n) if !st.verb.is_empty() => format!("{} {}", st.verb, n.dotted()),
            _ => st.verb.clone(),
        };
        if st.contract.is_empty() {
            st.contract = normalize(&toks);
        }
    } else if let Some(n) = &st.name {
        st.namespace = n.qualifier();
        if st.display.is_empty() {
            st.display = n.last().to_string();
        }
    }
    st.refs.sort_by_key(|r| (r.offset, r.role));
    st.refs.dedup();
    st
}

//! Strict YAML 1.2 (block + flow) parser, validator and key partitioner.
//!
//! Symbols per document (`---` separated): an optional `separator` (the `---` line), one `key`
//! per top-level mapping entry and, under the top-level `jobs` / `services` keys, one `key` per
//! child entry (so two CI jobs or two compose services are separate symbols). A non-mapping
//! document is one `document` symbol. Comment lines directly above a key belong to it.
//!
//! Validation (fail-closed): tabs in indentation, bad indentation, `: ` inside plain scalars,
//! unclosed quotes / flow collections, invalid escapes and block-scalar headers, undefined
//! aliases, and duplicate mapping keys (block and flow, per mapping).
//!
//! GitHub Actions workflows (top-level `on` + `jobs`): [`workflows`] extracts each job's `needs`
//! (scalar, flow or block list) and `run:` steps, and validation also rejects unknown,
//! self-referencing and cyclic job `needs` at the offending entry.

use crate::part::{Issue, line_spans};

mod scalars;
mod workflow;

pub use self::workflow::{Job, RunStep, Workflow, workflows};
use self::workflow::{WorkflowSrc, workflow_issues};
use std::collections::{BTreeMap, BTreeSet};

/// One mapping entry (`key: value`) with the entries of its block-mapping value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub key: String,
    /// 0-based line of the key.
    pub line: usize,
    /// Value kind: `object`, `array`, `string`, `number`, `bool`, `null` or `alias`.
    pub value: &'static str,
    pub children: Vec<Entry>,
}

/// One YAML document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    /// 0-based line of its `---` marker.
    pub marker: Option<usize>,
    /// 0-based first content line.
    pub first: Option<usize>,
    /// Kind of the root node.
    pub root: &'static str,
    /// Root mapping entries (empty unless `root` is `object`).
    pub entries: Vec<Entry>,
    /// 0-based comment-only lines outside scalars.
    pub comments: BTreeSet<usize>,
}

/// Parse `text`: `Ok((documents, semantic issues))` when the syntax is valid (duplicate keys and
/// undefined aliases are semantic), otherwise `Err(every issue)` with the syntax error last.
pub fn parse(text: &str) -> Result<(Vec<Document>, Vec<Issue>), Vec<Issue>> {
    let mut p = Parser::new(text);
    match p.run() {
        Ok(docs) => Ok((docs, p.issues)),
        Err(e) => {
            p.issues.push(e);
            Err(p.issues)
        }
    }
}

/// Recursive-descent YAML parser over lines (positions are `(line, byte column)`).
#[derive(Debug)]
struct Parser<'a> {
    src: &'a str,
    /// `(start, end)` of every line, line break excluded.
    lines: Vec<(usize, usize)>,
    /// One past the last line of the current document.
    end: usize,
    /// Last line consumed by the node being parsed.
    last: usize,
    depth: usize,
    anchors: BTreeSet<String>,
    comments: BTreeSet<usize>,
    issues: Vec<Issue>,
}

impl<'a> Parser<'a> {
    const MAX_DEPTH: usize = 128;

    fn new(src: &'a str) -> Self {
        let lines = line_spans(src)
            .into_iter()
            .map(|(s, e)| {
                let line = &src[s..e];
                let trimmed = line.trim_end_matches('\n').trim_end_matches('\r');
                (s, s + trimmed.len())
            })
            .collect();
        Self {
            src,
            lines,
            end: 0,
            last: 0,
            depth: 0,
            anchors: BTreeSet::new(),
            comments: BTreeSet::new(),
            issues: Vec::new(),
        }
    }

    fn text(&self, li: usize) -> &'a str {
        self.lines.get(li).map_or("", |&(s, e)| &self.src[s..e])
    }

    fn off(&self, li: usize, col: usize) -> usize {
        self.lines.get(li).map_or(self.src.len(), |l| l.0 + col)
    }

    /// `(line, column)` of absolute byte `offset`.
    fn pos(&self, offset: usize) -> (usize, usize) {
        let li = self
            .lines
            .partition_point(|l| l.0 <= offset)
            .saturating_sub(1);
        (li, offset - self.lines.get(li).map_or(0, |l| l.0))
    }

    fn blank(t: &str) -> bool {
        t.bytes().all(|b| b == b' ' || b == b'\t')
    }

    fn comment_line(t: &str) -> bool {
        t.trim_start_matches([' ', '\t']).starts_with('#')
    }

    fn seq_item(s: &str) -> bool {
        s.starts_with('-') && matches!(s.as_bytes().get(1), None | Some(b' ' | b'\t'))
    }

    fn marker(t: &str, m: &str) -> bool {
        t.starts_with(m) && matches!(t.as_bytes().get(3), None | Some(b' ' | b'\t'))
    }

    /// Next non-blank, non-comment line in `from..self.end` (comment lines are recorded).
    fn next_content(&mut self, from: usize) -> Option<usize> {
        for li in from..self.end {
            let t = self.text(li);
            if Self::blank(t) {
                continue;
            }
            if Self::comment_line(t) {
                self.comments.insert(li);
                continue;
            }
            return Some(li);
        }
        None
    }

    /// Indentation (leading spaces) of content line `li`; a tab in it is an error.
    fn indent(&self, li: usize) -> Result<usize, Issue> {
        let t = self.text(li);
        let n = t.bytes().take_while(|b| *b == b' ').count();
        if t.as_bytes().get(n) == Some(&b'\t') {
            return Err(Issue::new(
                self.off(li, n),
                "tab character used for indentation (YAML indentation must be spaces)",
                "replace the tab with spaces",
            ));
        }
        Ok(n)
    }

    fn skip_ws(line: &str, mut i: usize) -> usize {
        while matches!(line.as_bytes().get(i), Some(b' ' | b'\t')) {
            i += 1;
        }
        i
    }

    fn rest_is_empty(line: &str, i: usize) -> bool {
        let i = Self::skip_ws(line, i);
        i >= line.len() || line.as_bytes()[i] == b'#'
    }

    /// Split the file into documents and parse each one.
    fn run(&mut self) -> Result<Vec<Document>, Issue> {
        let mut docs = Vec::new();
        let total = self.lines.len();
        let mut start = 0;
        let mut marker: Option<usize> = None;
        let mut li = 0;
        while li <= total {
            let t = self.text(li);
            let boundary = li == total || Self::marker(t, "---") || Self::marker(t, "...");
            if !boundary {
                li += 1;
                continue;
            }
            let has_content = (start..li).any(|k| {
                let t = self.text(k);
                !Self::blank(t) && !Self::comment_line(t) && !t.starts_with('%')
            });
            if marker.is_some() || has_content {
                docs.push(self.document(marker, start, li)?);
            } else if let Some(k) = (start..li).find(|k| self.text(*k).starts_with('%'))
                && !(li < total && Self::marker(t, "---"))
            {
                return Err(Issue::new(
                    self.off(k, 0),
                    "directive without a following `---` document marker",
                    "add `---` after the directives",
                ));
            }
            if li < total && Self::marker(t, "---") {
                marker = Some(li);
            } else {
                marker = None;
            }
            start = li + 1;
            li += 1;
        }
        Ok(docs)
    }

    fn document(
        &mut self,
        marker: Option<usize>,
        start: usize,
        end: usize,
    ) -> Result<Document, Issue> {
        self.end = end;
        self.anchors.clear();
        self.comments.clear();
        let mut root = "null";
        let mut entries = Vec::new();
        let mut first = None;
        let mut scan_from = start;
        if let Some(m) = marker {
            self.end = end.max(m + 1);
            let t = self.text(m);
            if !Self::rest_is_empty(t, 3) {
                let c = Self::skip_ws(t, 3);
                let (kind, _) = self.guarded(|p| p.inline_value(m, c, -1))?;
                root = kind;
                first = Some(m);
                scan_from = self.last + 1;
            }
            self.end = end;
        }
        if first.is_none() {
            let body = (start..end).find(|k| {
                let t = self.text(*k);
                !Self::blank(t) && !Self::comment_line(t)
            });
            for k in start..body.unwrap_or(end) {
                if Self::comment_line(self.text(k)) {
                    self.comments.insert(k);
                }
            }
            if let Some(li) = body {
                let ind = self.indent(li)?;
                let (kind, es) = self.guarded(|p| p.block_node(li, ind, -1))?;
                root = kind;
                entries = es;
                first = Some(li);
                scan_from = self.last + 1;
            }
        }
        if let Some(extra) = self.next_content(scan_from) {
            let col = self.text(extra).bytes().take_while(|b| *b == b' ').count();
            return Err(Issue::new(
                self.off(extra, col),
                "unexpected content after the document's root node (bad indentation?)",
                "align the line with its siblings, or start a new document with `---`",
            ));
        }
        Ok(Document {
            marker,
            first,
            root,
            entries,
            comments: std::mem::take(&mut self.comments),
        })
    }

    /// Run `f` one nesting level deeper (hostile deep nesting is rejected, never recursed into).
    fn guarded<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, Issue>) -> Result<T, Issue> {
        if self.depth >= Self::MAX_DEPTH {
            return Err(Issue::new(
                self.off(self.last, 0),
                format!("nesting deeper than {} levels", Self::MAX_DEPTH),
                "flatten the document",
            ));
        }
        self.depth += 1;
        let out = f(self);
        self.depth -= 1;
        out
    }

    /// A node starting at `(li, col)` whose parent is indented `parent`.
    fn block_node(
        &mut self,
        li: usize,
        col: usize,
        parent: isize,
    ) -> Result<(&'static str, Vec<Entry>), Issue> {
        let s = &self.text(li)[col..];
        if Self::seq_item(s) {
            self.guarded(|p| p.block_seq(li, col))?;
            return Ok(("array", Vec::new()));
        }
        if s.starts_with('?') && matches!(s.as_bytes().get(1), None | Some(b' ' | b'\t')) {
            return Err(Issue::new(
                self.off(li, col),
                "complex mapping keys (`? key`) are not supported",
                "use a plain or quoted key",
            ));
        }
        if self.find_key(li, col).is_some() {
            let entries = self.guarded(|p| p.block_map(li, col))?;
            return Ok(("object", entries));
        }
        self.guarded(|p| p.inline_value(li, col, parent))
    }

    /// `key: value` at `(li, col)`: `(decoded key, key offset, column after the `:`)`.
    fn find_key(&mut self, li: usize, col: usize) -> Option<(String, usize, usize)> {
        let line = self.text(li);
        let bytes = line.as_bytes();
        let mut i = col;
        let mut anchor = None;
        while matches!(bytes.get(i), Some(b'&' | b'!')) {
            let start = i;
            while bytes.get(i).is_some_and(|c| !matches!(c, b' ' | b'\t')) {
                i += 1;
            }
            if bytes[start] == b'&' {
                anchor = Some(line[start + 1..i].to_string());
            }
            i = Self::skip_ws(line, i);
        }
        let key_at = i;
        let found = match bytes.get(i) {
            Some(q @ (b'"' | b'\'')) => {
                let mut j = i + 1;
                let mut closed = None;
                while j < bytes.len() {
                    if bytes[j] == *q {
                        if *q == b'\'' && bytes.get(j + 1) == Some(&b'\'') {
                            j += 2;
                            continue;
                        }
                        closed = Some(j);
                        break;
                    }
                    j += if *q == b'"' && bytes[j] == b'\\' {
                        2
                    } else {
                        1
                    };
                }
                closed.and_then(|close| {
                    let k = Self::skip_ws(line, close + 1);
                    (bytes.get(k) == Some(&b':')
                        && matches!(bytes.get(k + 1), None | Some(b' ' | b'\t')))
                    .then(|| (Self::unquote(&line[i..=close]), k + 1))
                })
            }
            None
            | Some(
                b'[' | b'{' | b'*' | b'|' | b'>' | b'#' | b'@' | b'`' | b'%' | b',' | b']' | b'}',
            ) => None,
            Some(b'-' | b'?' | b':') if matches!(bytes.get(i + 1), None | Some(b' ' | b'\t')) => {
                None
            }
            Some(_) => {
                let mut j = i;
                let mut hit = None;
                while j < bytes.len() {
                    if bytes[j] == b'#' && matches!(bytes[j - 1], b' ' | b'\t') {
                        break;
                    }
                    if bytes[j] == b':' && matches!(bytes.get(j + 1), None | Some(b' ' | b'\t')) {
                        let key = line[i..j].trim_end();
                        hit = (!key.is_empty()).then(|| (key.to_string(), j + 1));
                        break;
                    }
                    j += 1;
                }
                hit
            }
        };
        found.map(|(key, vcol)| {
            if let Some(a) = anchor {
                self.anchors.insert(a);
            }
            (key, self.off(li, key_at), vcol)
        })
    }

    /// Canonical value of a quoted scalar (for duplicate-key detection).
    fn unquote(raw: &str) -> String {
        let inner = &raw[1..raw.len().saturating_sub(1).max(1)];
        if raw.starts_with('\'') {
            inner.replace("''", "'")
        } else {
            inner.replace("\\\"", "\"").replace("\\\\", "\\")
        }
    }

    /// A block mapping whose entries start at column `n` (the first one at `(li0, n)`).
    fn block_map(&mut self, li0: usize, n: usize) -> Result<Vec<Entry>, Issue> {
        let mut entries = Vec::new();
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        let mut li = li0;
        loop {
            let s = &self.text(li)[n..];
            if s.starts_with('?') && matches!(s.as_bytes().get(1), None | Some(b' ' | b'\t')) {
                return Err(Issue::new(
                    self.off(li, n),
                    "complex mapping keys (`? key`) are not supported",
                    "use a plain or quoted key",
                ));
            }
            let Some((key, koff, vcol)) = self.find_key(li, n) else {
                return Err(Issue::new(
                    self.off(li, n),
                    "expected a `key: value` mapping entry here (bad indentation or a missing `: `)",
                    "align the line with the other keys of this mapping, or add `: ` after the key",
                ));
            };
            if let Some(first) = seen.get(&key) {
                self.issues.push(Issue::duplicate(
                    koff,
                    *first,
                    format!(
                        "duplicate mapping key `{key}` (first defined on line {})",
                        crate::part::line_of(self.src, *first)
                    ),
                    "remove or rename one of the two keys",
                ));
            } else {
                seen.insert(key.clone(), koff);
            }
            self.last = li;
            let line = self.text(li);
            let (value, children) = if Self::rest_is_empty(line, vcol) {
                self.nested(li, Self::signed(n), true)?
            } else {
                let c = Self::skip_ws(line, vcol);
                self.guarded(|p| p.inline_value(li, c, Self::signed(n)))?
            };
            entries.push(Entry {
                key,
                line: li,
                value,
                children,
            });
            let Some(nl) = self.next_content(self.last + 1) else {
                break;
            };
            let ind = self.indent(nl)?;
            if ind < n {
                break;
            }
            if ind > n {
                return Err(Issue::new(
                    self.off(nl, ind),
                    "bad indentation: this line is indented deeper than the mapping it belongs to",
                    "align it with the other keys, or nest it under a key that ends with `:`",
                ));
            }
            if Self::seq_item(&self.text(nl)[n..]) {
                return Err(Issue::new(
                    self.off(nl, n),
                    "a `- ` sequence item cannot follow a mapping entry at the same indentation",
                    "indent the item under its key, or turn the key into a list",
                ));
            }
            li = nl;
        }
        Ok(entries)
    }

    /// The value of an entry / item on line `li` that has nothing after the indicator: a more
    /// indented block node on the following lines (or a same-indent `- ` list for a mapping key).
    fn nested(
        &mut self,
        li: usize,
        n: isize,
        same_indent_seq: bool,
    ) -> Result<(&'static str, Vec<Entry>), Issue> {
        self.last = li;
        let Some(nl) = self.next_content(li + 1) else {
            return Ok(("null", Vec::new()));
        };
        let ind = self.indent(nl)?;
        if Self::signed(ind) > n {
            return self.block_node(nl, ind, n);
        }
        if same_indent_seq && Self::signed(ind) == n && Self::seq_item(&self.text(nl)[ind..]) {
            self.guarded(|p| p.block_seq(nl, ind))?;
            return Ok(("array", Vec::new()));
        }
        Ok(("null", Vec::new()))
    }

    /// A block sequence whose `-` indicators sit at column `n` (the first one at `(li0, n)`).
    fn block_seq(&mut self, li0: usize, n: usize) -> Result<(), Issue> {
        let mut li = li0;
        loop {
            self.last = li;
            let line = self.text(li);
            let c = Self::skip_ws(line, n + 1);
            if Self::rest_is_empty(line, n + 1) {
                self.nested(li, Self::signed(n), false)?;
            } else if Self::seq_item(&line[c..]) {
                self.guarded(|p| p.block_seq(li, c))?;
            } else if self.find_key(li, c).is_some() {
                self.guarded(|p| p.block_map(li, c))?;
            } else {
                self.guarded(|p| p.inline_value(li, c, Self::signed(n)))?;
            }
            let Some(nl) = self.next_content(self.last + 1) else {
                break;
            };
            let ind = self.indent(nl)?;
            if ind < n || (ind == n && !Self::seq_item(&self.text(nl)[n..])) {
                break;
            }
            if ind > n {
                return Err(Issue::new(
                    self.off(nl, ind),
                    "bad indentation: this line is indented deeper than its sequence item",
                    "align it with the item's content, or start a new `- ` item",
                ));
            }
            li = nl;
        }
        Ok(())
    }

    /// A value starting mid-line at `(li, c)` (after `key: ` or `- `).
    fn inline_value(
        &mut self,
        li: usize,
        c: usize,
        parent: isize,
    ) -> Result<(&'static str, Vec<Entry>), Issue> {
        self.last = li;
        let line = self.text(li);
        let bytes = line.as_bytes();
        let mut i = c;
        while matches!(bytes.get(i), Some(b'&' | b'!')) {
            let start = i;
            if bytes[i] == b'!' && bytes.get(i + 1) == Some(&b'<') {
                match line[i..].find('>') {
                    Some(close) => i += close + 1,
                    None => {
                        return Err(Issue::new(
                            self.off(li, i),
                            "unclosed verbatim tag `!<`",
                            "close it with `>`",
                        ));
                    }
                }
            } else {
                while bytes
                    .get(i)
                    .is_some_and(|c| !matches!(c, b' ' | b'\t' | b',' | b'[' | b']' | b'{' | b'}'))
                {
                    i += 1;
                }
            }
            if bytes[start] == b'&' {
                let name = &line[start + 1..i];
                if name.is_empty() {
                    return Err(Issue::new(
                        self.off(li, start),
                        "anchor `&` without a name",
                        "write `&name`",
                    ));
                }
                self.anchors.insert(name.to_string());
            }
            i = Self::skip_ws(line, i);
        }
        if Self::rest_is_empty(line, i) {
            return self.nested(li, parent, false);
        }
        match bytes[i] {
            b'*' => {
                let start = i + 1;
                let mut j = start;
                while bytes.get(j).is_some_and(|c| !matches!(c, b' ' | b'\t')) {
                    j += 1;
                }
                let name = &line[start..j];
                if name.is_empty() {
                    return Err(Issue::new(
                        self.off(li, i),
                        "alias `*` without a name",
                        "write `*name`",
                    ));
                }
                if !self.anchors.contains(name) {
                    self.issues.push(Issue::new(self.off(li, i), format!("undefined alias `*{name}` (no `&{name}` anchor before it in this document)"), "define the anchor first, or fix the alias name"));
                }
                self.trailing(li, j, "an alias")?;
                Ok(("alias", Vec::new()))
            }
            b'|' | b'>' => {
                self.block_scalar(li, i, parent)?;
                Ok(("string", Vec::new()))
            }
            b'"' | b'\'' => {
                let (el, ec) = self.quoted(li, i)?;
                self.last = el;
                self.trailing(el, ec, "a quoted scalar")?;
                Ok(("string", Vec::new()))
            }
            b'[' | b'{' => {
                let mut p = self.off(li, i);
                let kind = self.flow_node(&mut p)?;
                let (el, ec) = self.pos(p);
                self.last = el;
                self.trailing(el, ec, "a flow collection")?;
                Ok((kind, Vec::new()))
            }
            _ => self.plain(li, i, parent).map(|k| (k, Vec::new())),
        }
    }

    /// Only spaces and a comment may follow position `(li, col)`.
    fn trailing(&self, li: usize, col: usize, what: &str) -> Result<(), Issue> {
        let line = self.text(li);
        if Self::rest_is_empty(line, col) {
            return Ok(());
        }
        let at = Self::skip_ws(line, col);
        if at == col && line.as_bytes().get(at) == Some(&b'#') {
            return Err(Issue::new(
                self.off(li, at),
                "a comment needs a space before `#`",
                "write ` # comment`",
            ));
        }
        Err(Issue::new(
            self.off(li, at),
            format!("unexpected text after {what}"),
            "quote the whole value, or move the text to its own line",
        ))
    }
}

/// Top-level keys whose block-mapping children are separate symbols (CI jobs, compose services).
pub const NESTED_KEYS: [&str; 2] = ["jobs", "services"];

/// The first syntax error (parsing stops there) plus every duplicate key / undefined alias and,
/// in a GitHub Actions workflow, every unknown, self-referencing or cyclic job `needs`.
pub fn check(text: &str) -> Vec<Issue> {
    let mut out = match parse(text) {
        Ok((docs, mut issues)) => {
            issues.extend(workflow_issues(&WorkflowSrc::new(text).workflows(&docs)));
            issues
        }
        Err(issues) => issues,
    };
    out.sort_by_key(|i| i.offset);
    out
}

/// Lossless partition of `text`, or `None` when it has a YAML syntax error.
pub fn partition(text: &str) -> Option<Vec<crate::part::Part>> {
    use crate::part::{DEFAULT_NAMESPACE, LineChunker, Part};
    let (docs, _) = parse(text).ok()?;
    let mut chunker = LineChunker::new(text);
    let mut comments = BTreeSet::new();
    for (k, doc) in docs.iter().enumerate() {
        comments.extend(doc.comments.iter().copied());
        let ns = if k == 0 {
            DEFAULT_NAMESPACE.to_string()
        } else {
            format!("doc{}", k + 1)
        };
        let scoped = |key: &str| {
            if k == 0 {
                key.to_string()
            } else {
                format!("{ns}.{key}")
            }
        };
        let part = |kind: &'static str,
                    name: &str,
                    value: &'static str,
                    namespace: String,
                    path: String| {
            let mut p = Part::new(kind, name, value, 0, 0);
            p.namespace = namespace;
            p.path = path;
            p
        };
        if let Some(m) = doc.marker {
            chunker.anchor(
                m,
                part("separator", "---", "text", ns.clone(), scoped("---")),
            );
        }
        if doc.root == "object" && !doc.entries.is_empty() {
            for e in &doc.entries {
                chunker.anchor(
                    e.line,
                    part("key", &e.key, e.value, ns.clone(), scoped(&e.key)),
                );
                if NESTED_KEYS.contains(&e.key.as_str()) {
                    for c in &e.children {
                        let path = format!("{}.{}", scoped(&e.key), c.key);
                        chunker.anchor(c.line, part("key", &c.key, c.value, scoped(&e.key), path));
                    }
                }
            }
        } else if let Some(first) = doc.first.filter(|f| Some(*f) != doc.marker) {
            chunker.anchor(
                first,
                part(
                    "document",
                    "(document)",
                    doc.root,
                    ns.clone(),
                    scoped("(document)"),
                ),
            );
        }
    }
    let mut parts = chunker.finish(|idx, _| comments.contains(&idx));
    crate::part::dedupe_names(&mut parts);
    Some(parts)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod workflow_tests;

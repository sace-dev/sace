use super::{Node, Parser};
use crate::part::{Issue, line_of};
use std::collections::BTreeMap;

impl Parser<'_> {
    /// A control character that is never allowed inside a string.
    pub(super) fn bad_control(b: u8) -> bool {
        (b < 0x20 && b != b'\t') || b == 0x7f
    }

    /// `"basic"` string; returns the decoded value.
    pub(super) fn basic_string(&mut self) -> Result<String, Issue> {
        let open = self.i;
        self.i += 1;
        let mut out = String::new();
        loop {
            match self.peek() {
                None | Some(b'\n') => {
                    return Err(Issue::new(
                        open,
                        "unterminated string",
                        "close the string with `\"` on the same line (or use \"\"\" for multi-line)",
                    ));
                }
                Some(b'"') => {
                    self.i += 1;
                    return Ok(out);
                }
                Some(b'\\') => self.escape(&mut out)?,
                Some(b) if Self::bad_control(b) => {
                    return Err(Issue::new(
                        self.i,
                        "control character in string",
                        "escape it (e.g. `\\t`)",
                    ));
                }
                Some(_) => {
                    let ch = self.src[self.i..].chars().next().unwrap_or('\u{fffd}');
                    out.push(ch);
                    self.i += ch.len_utf8();
                }
            }
        }
    }

    /// One escape sequence starting at `\`.
    fn escape(&mut self, out: &mut String) -> Result<(), Issue> {
        let at = self.i;
        self.i += 1;
        let simple = match self.peek() {
            Some(b'b') => Some('\u{8}'),
            Some(b't') => Some('\t'),
            Some(b'n') => Some('\n'),
            Some(b'f') => Some('\u{c}'),
            Some(b'r') => Some('\r'),
            Some(b'"') => Some('"'),
            Some(b'\\') => Some('\\'),
            _ => None,
        };
        if let Some(c) = simple {
            out.push(c);
            self.i += 1;
            return Ok(());
        }
        let width = match self.peek() {
            Some(b'u') => 4,
            Some(b'U') => 8,
            _ => {
                return Err(Issue::new(
                    at,
                    format!("invalid escape `\\{}`", self.found().trim_matches('`')),
                    "valid escapes: \\b \\t \\n \\f \\r \\\" \\\\ \\uXXXX \\UXXXXXXXX",
                ));
            }
        };
        self.i += 1;
        let hex = self
            .src
            .get(self.i..self.i + width)
            .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()));
        let Some(c) = hex
            .and_then(|h| u32::from_str_radix(h, 16).ok())
            .and_then(char::from_u32)
        else {
            return Err(Issue::new(
                at,
                "invalid unicode escape (needs exact hex digits of a Unicode scalar value)",
                "e.g. `\\u00e9` or `\\U0001F600`",
            ));
        };
        out.push(c);
        self.i += width;
        Ok(())
    }

    /// `'literal'` string.
    pub(super) fn literal_string(&mut self) -> Result<String, Issue> {
        let open = self.i;
        self.i += 1;
        let start = self.i;
        loop {
            match self.peek() {
                None | Some(b'\n') => {
                    return Err(Issue::new(
                        open,
                        "unterminated literal string",
                        "close the string with `'` on the same line",
                    ));
                }
                Some(b'\'') => {
                    let v = self.src[start..self.i].to_string();
                    self.i += 1;
                    return Ok(v);
                }
                Some(b) if Self::bad_control(b) => {
                    return Err(Issue::new(
                        self.i,
                        "control character in string",
                        "remove it",
                    ));
                }
                Some(_) => self.i += 1,
            }
        }
    }

    /// Multi-line basic (`"""..."""`) or multi-line literal (`'''...'''`) string.
    pub(super) fn multiline_string(&mut self, quote: u8) -> Result<String, Issue> {
        let open = self.i;
        self.i += 3;
        // TOML trims one immediate newline right after the opening delimiter.
        let _ = self.newline();
        let mut out = String::new();
        loop {
            match self.peek() {
                None => {
                    return Err(Issue::new(
                        open,
                        "unterminated multi-line string",
                        "close it with three quotes",
                    ));
                }
                Some(q) if q == quote => {
                    let mut run = 0;
                    while self.at(run) == Some(quote) {
                        run += 1;
                    }
                    if run >= 3 {
                        if run > 5 {
                            return Err(Issue::new(
                                self.i,
                                "too many quotes closing a multi-line string",
                                "escape the extra quotes",
                            ));
                        }
                        for _ in 0..(run - 3) {
                            out.push(char::from(quote));
                        }
                        self.i += run;
                        return Ok(out);
                    }
                    for _ in 0..run {
                        out.push(char::from(quote));
                    }
                    self.i += run;
                }
                Some(b'\\') if quote == b'"' => {
                    // Line-ending backslash: `\` + spaces + line break trims the following
                    // whitespace.
                    let mut j = self.i + 1;
                    while matches!(self.s.get(j), Some(b' ' | b'\t')) {
                        j += 1;
                    }
                    if matches!(self.s.get(j), Some(b'\n'))
                        || (self.s.get(j) == Some(&b'\r') && self.s.get(j + 1) == Some(&b'\n'))
                    {
                        self.i = j;
                        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
                            self.i += 1;
                        }
                    } else {
                        self.escape(&mut out)?;
                    }
                }
                Some(b'\r') if self.at(1) == Some(b'\n') => {
                    out.push_str("\r\n");
                    self.i += 2;
                }
                Some(b'\n') => {
                    out.push('\n');
                    self.i += 1;
                }
                Some(b) if Self::bad_control(b) => {
                    return Err(Issue::new(
                        self.i,
                        "control character in string",
                        "escape it",
                    ));
                }
                Some(_) => {
                    let ch = self.src[self.i..].chars().next().unwrap_or('\u{fffd}');
                    out.push(ch);
                    self.i += ch.len_utf8();
                }
            }
        }
    }

    /// Display form of a dotted key: bare parts as-is, others double-quoted.
    pub(super) fn display_key(key: &[(String, usize)]) -> String {
        key.iter()
            .map(|(k, _)| {
                if !k.is_empty()
                    && k.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                {
                    k.clone()
                } else {
                    format!("{k:?}")
                }
            })
            .collect::<Vec<_>>()
            .join(".")
    }

    fn defined_at(node: &Node) -> usize {
        match node {
            Node::Value(at, _, _)
            | Node::Inline(at, _)
            | Node::Implicit(at, _)
            | Node::Header(at, _)
            | Node::Dotted(at, _)
            | Node::Array(at, _) => *at,
        }
    }

    /// The table that `key = value` lines after header `path` go to.
    pub(super) fn table_at<'t>(
        root: &'t mut BTreeMap<String, Node>,
        path: &[String],
    ) -> Option<&'t mut BTreeMap<String, Node>> {
        let mut map = root;
        for name in path {
            map = match map.get_mut(name)? {
                Node::Implicit(_, c) | Node::Header(_, c) | Node::Dotted(_, c) => c,
                Node::Array(_, items) => items.last_mut()?,
                Node::Value(..) | Node::Inline(..) => return None,
            };
        }
        Some(map)
    }

    /// Descend from `map` into the table named `name` while walking a header or dotted key.
    fn descend<'t>(
        map: &'t mut BTreeMap<String, Node>,
        name: &str,
        at: usize,
        dotted: bool,
        src: &str,
    ) -> Result<&'t mut BTreeMap<String, Node>, Issue> {
        let node = map.entry(name.to_string()).or_insert_with(|| {
            if dotted {
                Node::Dotted(at, BTreeMap::new())
            } else {
                Node::Implicit(at, BTreeMap::new())
            }
        });
        let first = Self::defined_at(node);
        let line = line_of(src, first);
        match node {
            Node::Dotted(_, c) | Node::Implicit(_, c) => Ok(c),
            Node::Header(_, c) if !dotted => Ok(c),
            Node::Header(..) => Err(Issue::duplicate(
                at,
                first,
                format!(
                    "dotted key `{name}` would extend table `[{name}]` defined by a header on line {line}"
                ),
                "put the key under that [table] header instead",
            )),
            Node::Array(_, items) if !dotted => items
                .last_mut()
                .ok_or_else(|| Issue::new(at, "empty array of tables", "")),
            Node::Array(..) => Err(Issue::duplicate(
                at,
                first,
                format!(
                    "`{name}` is an array of tables (line {line}); dotted keys cannot extend it"
                ),
                "add the key under its [[header]]",
            )),
            Node::Inline(..) => Err(Issue::duplicate(
                at,
                first,
                format!("`{name}` is an inline table (line {line}) and cannot be extended"),
                "add the key inside the `{ ... }` value, or convert it to a [table]",
            )),
            Node::Value(..) => Err(Issue::duplicate(
                at,
                first,
                format!("`{name}` is already a value (line {line}), not a table"),
                "rename one of the keys",
            )),
        }
    }

    /// Define the `[key]` / `[[key]]` header at `at`.
    pub(super) fn define_header(
        root: &mut BTreeMap<String, Node>,
        key: &[(String, usize)],
        array: bool,
        at: usize,
        src: &str,
    ) -> Result<(), Issue> {
        let Some(((last, _), prefix)) = key.split_last() else {
            return Err(Issue::new(at, "empty table header", "name the table"));
        };
        let mut map = root;
        for (name, kat) in prefix {
            map = Self::descend(map, name, *kat, false, src)?;
        }
        let shown = Self::display_key(key);
        let Some(node) = map.get_mut(last) else {
            map.insert(
                last.clone(),
                if array {
                    Node::Array(at, vec![BTreeMap::new()])
                } else {
                    Node::Header(at, BTreeMap::new())
                },
            );
            return Ok(());
        };
        let first = Self::defined_at(node);
        let line = line_of(src, first);
        let conflict = |msg: String| {
            Err(Issue::duplicate(
                at,
                first,
                msg,
                "merge the two definitions into one",
            ))
        };
        match node {
            Node::Implicit(..) if !array => {
                if let Node::Implicit(_, children) =
                    std::mem::replace(node, Node::Inline(at, BTreeMap::new()))
                {
                    *node = Node::Header(at, children);
                }
                Ok(())
            }
            Node::Array(_, items) if array => {
                items.push(BTreeMap::new());
                Ok(())
            }
            Node::Header(..) if !array => conflict(format!(
                "duplicate table `[{shown}]` (first defined on line {line})"
            )),
            Node::Dotted(..) if !array => conflict(format!(
                "table `[{shown}]` was already defined by dotted keys on line {line}"
            )),
            Node::Array(..) => conflict(format!(
                "`[{shown}]` conflicts with the array of tables `[[{shown}]]` on line {line}"
            )),
            Node::Implicit(..) | Node::Header(..) | Node::Dotted(..) => conflict(format!(
                "`[[{shown}]]` conflicts with the table `{shown}` defined on line {line}"
            )),
            Node::Inline(..) => conflict(format!(
                "`{shown}` is an inline table (line {line}) and cannot be redefined"
            )),
            Node::Value(..) => conflict(format!(
                "`{shown}` is already a value (line {line}), not a table"
            )),
        }
    }

    /// Define `key = value` in `table`.
    pub(super) fn define_key(
        table: &mut BTreeMap<String, Node>,
        key: &[(String, usize)],
        node: Node,
        src: &str,
    ) -> Result<(), Issue> {
        let Some(((last, at), prefix)) = key.split_last() else {
            return Ok(());
        };
        let mut map = table;
        for (name, kat) in prefix {
            map = Self::descend(map, name, *kat, true, src)?;
        }
        if let Some(prev) = map.get(last) {
            let first = Self::defined_at(prev);
            return Err(Issue::duplicate(
                *at,
                first,
                format!(
                    "duplicate key `{}` (first defined on line {})",
                    Self::display_key(key),
                    line_of(src, first)
                ),
                "remove or rename one of the two keys",
            ));
        }
        map.insert(last.clone(), node);
        Ok(())
    }

    /// Kind of a number / date-time token, or `None` when it is not valid TOML.
    pub(super) fn classify_scalar(tok: &str) -> Option<&'static str> {
        fn digits(s: &str, ok: fn(u8) -> bool) -> bool {
            !s.is_empty()
                && !s.starts_with('_')
                && !s.ends_with('_')
                && !s.contains("__")
                && s.bytes().all(|b| b == b'_' || ok(b))
        }
        fn fixed(s: &str, n: usize, lo: u32, hi: u32) -> bool {
            s.len() == n
                && s.bytes().all(|b| b.is_ascii_digit())
                && s.parse::<u32>().is_ok_and(|v| (lo..=hi).contains(&v))
        }
        fn time(s: &str) -> bool {
            let (hms, frac) = s.split_once('.').map_or((s, None), |(a, b)| (a, Some(b)));
            let mut it = hms.split(':');
            let ok = matches!((it.next(), it.next(), it.next(), it.next()), (Some(h), Some(m), Some(sec), None)
                if fixed(h, 2, 0, 23) && fixed(m, 2, 0, 59) && fixed(sec, 2, 0, 60));
            ok && frac.is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
        }
        fn date(s: &str) -> bool {
            let mut it = s.split('-');
            matches!((it.next(), it.next(), it.next(), it.next()), (Some(y), Some(m), Some(d), None)
                if fixed(y, 4, 0, 9999) && fixed(m, 2, 1, 12) && fixed(d, 2, 1, 31))
        }
        let dec = |s: &str| digits(s, |b| b.is_ascii_digit()) && (s == "0" || !s.starts_with('0'));
        // Date-times.
        if tok.len() >= 10 && tok.as_bytes().get(4) == Some(&b'-') {
            let (d, rest) = tok.split_at(10);
            if !date(d) {
                return None;
            }
            if rest.is_empty() {
                return Some("datetime");
            }
            let rest = rest.strip_prefix(['T', 't', ' '])?;
            let (t, off) = if let Some(t) = rest.strip_suffix(['Z', 'z']) {
                (t, None)
            } else if rest.len() > 6 && matches!(rest.as_bytes()[rest.len() - 6], b'+' | b'-') {
                let (t, o) = rest.split_at(rest.len() - 6);
                (t, Some(&o[1..]))
            } else {
                (rest, None)
            };
            let off_ok = off.is_none_or(|o| matches!(o.split_once(':'), Some((h, m)) if fixed(h, 2, 0, 23) && fixed(m, 2, 0, 59)));
            return (time(t) && off_ok).then_some("datetime");
        }
        if tok.len() >= 8 && tok.as_bytes().get(2) == Some(&b':') {
            return time(tok).then_some("datetime");
        }
        let unsigned = tok.strip_prefix(['+', '-']).unwrap_or(tok);
        if matches!(unsigned, "inf" | "nan") {
            return Some("number");
        }
        for prefix in ["0x", "0o", "0b"] {
            if let Some(body) = tok.strip_prefix(prefix) {
                let ok = |b: u8| match prefix {
                    "0x" => b.is_ascii_hexdigit(),
                    "0o" => (b'0'..=b'7').contains(&b),
                    _ => matches!(b, b'0' | b'1'),
                };
                let shape = !body.is_empty()
                    && !body.starts_with('_')
                    && !body.ends_with('_')
                    && !body.contains("__");
                return (shape && body.bytes().all(|b| b == b'_' || ok(b))).then_some("number");
            }
        }
        let (mantissa, exp) = match unsigned.find(['e', 'E']) {
            Some(e) => (&unsigned[..e], Some(&unsigned[e + 1..])),
            None => (unsigned, None),
        };
        let (int, frac) = mantissa
            .split_once('.')
            .map_or((mantissa, None), |(a, b)| (a, Some(b)));
        let int_ok = dec(int);
        let frac_ok = frac.is_none_or(|f| digits(f, |b| b.is_ascii_digit()));
        let exp_ok = exp.is_none_or(|e| {
            digits(e.strip_prefix(['+', '-']).unwrap_or(e), |b| {
                b.is_ascii_digit()
            })
        });
        (int_ok && frac_ok && exp_ok).then_some("number")
    }
}

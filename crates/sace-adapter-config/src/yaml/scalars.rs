use super::Parser;
use crate::part::Issue;
use std::collections::BTreeMap;

impl Parser<'_> {
    /// A plain (unquoted) scalar, possibly continued on more-indented lines.
    pub(super) fn plain(
        &mut self,
        li: usize,
        i: usize,
        parent: isize,
    ) -> Result<&'static str, Issue> {
        let line = self.text(li);
        let bytes = line.as_bytes();
        match bytes[i] {
            b'@' | b'`' | b'%' | b',' | b']' | b'}' => {
                return Err(Issue::new(
                    self.off(li, i),
                    format!(
                        "a plain scalar cannot start with `{}`",
                        char::from(bytes[i])
                    ),
                    "quote the value",
                ));
            }
            b'-' | b'?' | b':' if matches!(bytes.get(i + 1), None | Some(b' ' | b'\t')) => {
                return Err(Issue::new(
                    self.off(li, i),
                    format!(
                        "block `{}` indicator is not allowed here (on the same line as a key)",
                        char::from(bytes[i])
                    ),
                    "move the nested list / key to the next line and indent it, or quote the value",
                ));
            }
            _ => {}
        }
        let end = self.plain_line(li, i)?;
        let value = line[i..end].trim_end();
        let mut multi = false;
        let mut k = li + 1;
        let mut stop_after_comment = Self::rest_is_empty(line, end) && end < line.len();
        while k < self.end && !stop_after_comment {
            let t = self.text(k);
            if Self::blank(t) {
                k += 1;
                continue;
            }
            if Self::comment_line(t) {
                break;
            }
            let ind = self.indent(k)?;
            if Self::signed(ind) <= parent {
                break;
            }
            let e = self.plain_line(k, ind)?;
            stop_after_comment = e < t.len();
            self.last = k;
            multi = true;
            k += 1;
        }
        Ok(if multi {
            "string"
        } else {
            Self::classify(value)
        })
    }

    /// End of the plain-scalar text on line `li` from column `i` (before a ` #` comment);
    /// rejects `: ` (a mapping indicator inside a plain scalar).
    fn plain_line(&self, li: usize, i: usize) -> Result<usize, Issue> {
        let line = self.text(li);
        let bytes = line.as_bytes();
        let mut j = i;
        while j < bytes.len() {
            if bytes[j] == b'#' && j > i && matches!(bytes[j - 1], b' ' | b'\t') {
                return Ok(j);
            }
            if bytes[j] == b':' && matches!(bytes.get(j + 1), None | Some(b' ' | b'\t')) {
                return Err(Issue::new(
                    self.off(li, j),
                    "mapping values are not allowed here (`: ` inside a plain scalar, or a key indented under a scalar)",
                    "quote the value, or fix the indentation",
                ));
            }
            j += 1;
        }
        Ok(bytes.len())
    }

    /// A `"double"` / `'single'` quoted scalar at `(li, i)`, possibly multi-line; returns the
    /// position just after the closing quote.
    pub(super) fn quoted(&self, li: usize, i: usize) -> Result<(usize, usize), Issue> {
        let open = self.off(li, i);
        let q = self.text(li).as_bytes()[i];
        let limit = self
            .lines
            .get(self.end.saturating_sub(1))
            .map_or(self.src.len(), |l| l.1);
        let s = self.src.as_bytes();
        let mut p = open + 1;
        while p < limit {
            match s[p] {
                b'\'' if q == b'\'' => {
                    if s.get(p + 1) == Some(&b'\'') {
                        p += 2;
                        continue;
                    }
                    return Ok(self.pos(p + 1));
                }
                b'"' if q == b'"' => return Ok(self.pos(p + 1)),
                b'\\' if q == b'"' => {
                    let width = match s.get(p + 1) {
                        Some(
                            b'0' | b'a' | b'b' | b't' | b'\t' | b'n' | b'v' | b'f' | b'r' | b'e'
                            | b' ' | b'"' | b'/' | b'\\' | b'N' | b'_' | b'L' | b'P' | b'\n'
                            | b'\r',
                        ) => 0,
                        Some(b'x') => 2,
                        Some(b'u') => 4,
                        Some(b'U') => 8,
                        _ => {
                            return Err(Issue::new(
                                p,
                                "invalid escape in double-quoted scalar",
                                "valid escapes: \\0 \\a \\b \\t \\n \\v \\f \\r \\e \\\" \\/ \\\\ \\N \\_ \\L \\P \\xXX \\uXXXX \\UXXXXXXXX",
                            ));
                        }
                    };
                    let hex = self
                        .src
                        .get(p + 2..p + 2 + width)
                        .is_some_and(|h| h.bytes().all(|c| c.is_ascii_hexdigit()));
                    if !hex {
                        return Err(Issue::new(
                            p,
                            "invalid hex escape in double-quoted scalar",
                            "use exactly the required hex digits",
                        ));
                    }
                    p += 2 + width;
                }
                _ => p += 1,
            }
        }
        Err(Issue::new(
            open,
            "unclosed quoted scalar",
            format!("close it with `{}`", char::from(q)),
        ))
    }

    /// Flow whitespace: spaces, line breaks and ` #` comments.
    fn flow_ws(&self, p: &mut usize, limit: usize) {
        let s = self.src.as_bytes();
        while *p < limit {
            match s[*p] {
                b' ' | b'\t' | b'\n' | b'\r' => *p += 1,
                b'#' if *p == 0 || matches!(s[*p - 1], b' ' | b'\t' | b'\n') => {
                    while *p < limit && s[*p] != b'\n' {
                        *p += 1;
                    }
                }
                _ => break,
            }
        }
    }

    /// One flow node at absolute offset `*p`; returns its kind.
    pub(super) fn flow_node(&mut self, p: &mut usize) -> Result<&'static str, Issue> {
        if self.depth >= Self::MAX_DEPTH {
            return Err(Issue::new(
                *p,
                format!("nesting deeper than {} levels", Self::MAX_DEPTH),
                "flatten the document",
            ));
        }
        self.depth += 1;
        let out = self.flow_node_inner(p);
        self.depth -= 1;
        out
    }

    fn flow_node_inner(&mut self, p: &mut usize) -> Result<&'static str, Issue> {
        let limit = self
            .lines
            .get(self.end.saturating_sub(1))
            .map_or(self.src.len(), |l| l.1);
        let s = self.src.as_bytes();
        while *p < limit && matches!(s[*p], b'&' | b'!') {
            let start = *p;
            while *p < limit
                && !matches!(
                    s[*p],
                    b' ' | b'\t' | b'\n' | b'\r' | b',' | b'[' | b']' | b'{' | b'}'
                )
            {
                *p += 1;
            }
            if s[start] == b'&' {
                self.anchors.insert(self.src[start + 1..*p].to_string());
            }
            self.flow_ws(p, limit);
        }
        if *p >= limit {
            return Ok("null");
        }
        match s[*p] {
            b'[' | b'{' => {
                let open = *p;
                let close = if s[*p] == b'[' { b']' } else { b'}' };
                let mut seen: BTreeMap<String, usize> = BTreeMap::new();
                *p += 1;
                loop {
                    self.flow_ws(p, limit);
                    if *p >= limit {
                        let what = if close == b']' {
                            "flow sequence `[`"
                        } else {
                            "flow mapping `{`"
                        };
                        return Err(Issue::new(
                            open,
                            format!("unclosed {what}"),
                            format!("close it with `{}`", char::from(close)),
                        ));
                    }
                    if s[*p] == close {
                        *p += 1;
                        return Ok(if close == b']' { "array" } else { "object" });
                    }
                    if matches!(s[*p], b']' | b'}') {
                        return Err(Issue::new(
                            *p,
                            format!("mismatched `{}` in flow collection", char::from(s[*p])),
                            format!("close with `{}`", char::from(close)),
                        ));
                    }
                    if s[*p] == b',' {
                        return Err(Issue::new(
                            *p,
                            "empty entry in flow collection (`,,` or leading `,`)",
                            "remove the extra comma",
                        ));
                    }
                    let key_start = *p;
                    self.flow_node(p)?;
                    let key = Self::flow_key(self.src[key_start..*p].trim());
                    self.flow_ws(p, limit);
                    if *p < limit && s[*p] == b':' {
                        *p += 1;
                        self.flow_ws(p, limit);
                        if *p < limit && !matches!(s[*p], b',' | b']' | b'}') {
                            self.flow_node(p)?;
                        }
                        self.flow_ws(p, limit);
                    }
                    if close == b'}' {
                        if let Some(first) = seen.get(&key) {
                            self.issues.push(Issue::duplicate(
                                key_start,
                                *first,
                                format!("duplicate mapping key `{key}` in flow mapping (first defined on line {})", crate::part::line_of(self.src, *first)),
                                "remove or rename one of the two keys",
                            ));
                        } else {
                            seen.insert(key, key_start);
                        }
                    }
                    if *p < limit && s[*p] == b',' {
                        *p += 1;
                    } else if *p < limit && matches!(s[*p], b']' | b'}') && s[*p] != close {
                        return Err(Issue::new(
                            *p,
                            format!("mismatched `{}` in flow collection", char::from(s[*p])),
                            format!("close with `{}`", char::from(close)),
                        ));
                    } else if *p < limit && s[*p] != close {
                        return Err(Issue::new(
                            *p,
                            format!("expected `,` or `{}` in flow collection", char::from(close)),
                            "separate entries with commas",
                        ));
                    }
                }
            }
            b'"' | b'\'' => {
                let (li, col) = self.pos(*p);
                let (el, ec) = self.quoted(li, col)?;
                *p = self.off(el, ec);
                Ok("string")
            }
            b'*' => {
                let start = *p + 1;
                *p = start;
                while *p < limit
                    && !matches!(
                        s[*p],
                        b' ' | b'\t' | b'\n' | b'\r' | b',' | b'[' | b']' | b'{' | b'}'
                    )
                {
                    *p += 1;
                }
                let name = &self.src[start..*p];
                if !self.anchors.contains(name) {
                    self.issues.push(Issue::new(start - 1, format!("undefined alias `*{name}` (no `&{name}` anchor before it in this document)"), "define the anchor first, or fix the alias name"));
                }
                Ok("alias")
            }
            b',' | b']' | b'}' => Ok("null"),
            b'@' | b'`' => Err(Issue::new(
                *p,
                format!("a plain scalar cannot start with `{}`", char::from(s[*p])),
                "quote the value",
            )),
            _ => {
                let start = *p;
                while *p < limit {
                    match s[*p] {
                        b',' | b'[' | b']' | b'{' | b'}' => break,
                        b'#' if matches!(s[*p - 1], b' ' | b'\t' | b'\n') => break,
                        b':' if *p + 1 >= limit
                            || matches!(
                                s[*p + 1],
                                b' ' | b'\t' | b'\n' | b'\r' | b',' | b'[' | b']' | b'{' | b'}'
                            ) =>
                        {
                            break;
                        }
                        _ => *p += 1,
                    }
                }
                let text = self.src[start..*p].trim_end();
                *p = start + text.len();
                Ok(if text.contains('\n') {
                    "string"
                } else {
                    Self::classify(text)
                })
            }
        }
    }

    /// Canonical key text of a flow-mapping key.
    fn flow_key(raw: &str) -> String {
        if raw.len() >= 2 && (raw.starts_with('"') || raw.starts_with('\'')) {
            Self::unquote(raw)
        } else {
            raw.split_whitespace().collect::<Vec<_>>().join(" ")
        }
    }

    /// A `|` / `>` block scalar whose header is at `(li, i)` inside a parent indented `parent`.
    pub(super) fn block_scalar(&mut self, li: usize, i: usize, parent: isize) -> Result<(), Issue> {
        let line = self.text(li);
        let bytes = line.as_bytes();
        let mut j = i + 1;
        let (mut digit, mut chomp) = (None, false);
        while let Some(&c) = bytes.get(j) {
            match c {
                b'1'..=b'9' if digit.is_none() => digit = Some(usize::from(c - b'0')),
                b'+' | b'-' if !chomp => chomp = true,
                _ => break,
            }
            j += 1;
        }
        if !(j >= bytes.len() || matches!(bytes[j], b' ' | b'\t')) || !Self::rest_is_empty(line, j)
        {
            return Err(Issue::new(
                self.off(li, i),
                "invalid block scalar header",
                "use `|`, `>`, optionally with one of `+`/`-` and an indentation digit 1-9, then a line break",
            ));
        }
        self.last = li;
        let base = usize::try_from(parent.max(0)).unwrap_or(0);
        let content = if let Some(d) = digit {
            base + d
        } else {
            let first = (li + 1..self.end).find(|k| !Self::blank(self.text(*k)));
            let Some(k) = first else {
                return Ok(());
            };
            let ind = self.text(k).bytes().take_while(|c| *c == b' ').count();
            if Self::signed(ind) <= parent {
                return Ok(());
            }
            ind
        };
        for k in li + 1..self.end {
            let t = self.text(k);
            if Self::blank(t) {
                continue;
            }
            if t.bytes().take_while(|c| *c == b' ').count() < content {
                break;
            }
            self.last = k;
        }
        Ok(())
    }

    pub(super) fn signed(n: usize) -> isize {
        isize::try_from(n).unwrap_or(isize::MAX)
    }

    /// Core-schema kind of a plain scalar.
    fn classify(v: &str) -> &'static str {
        match v {
            "" | "~" | "null" | "Null" | "NULL" => return "null",
            "true" | "True" | "TRUE" | "false" | "False" | "FALSE" => return "bool",
            ".nan" | ".NaN" | ".NAN" => return "number",
            _ => {}
        }
        let u = v.strip_prefix(['+', '-']).unwrap_or(v);
        if matches!(u, ".inf" | ".Inf" | ".INF") {
            return "number";
        }
        let all = |s: &str, f: fn(&u8) -> bool| !s.is_empty() && s.as_bytes().iter().all(f);
        if let Some(h) = v.strip_prefix("0x") {
            return if all(h, u8::is_ascii_hexdigit) {
                "number"
            } else {
                "string"
            };
        }
        if let Some(o) = v.strip_prefix("0o") {
            return if all(o, |c| (b'0'..=b'7').contains(c)) {
                "number"
            } else {
                "string"
            };
        }
        let (mant, exp) = match u.find(['e', 'E']) {
            Some(e) => (&u[..e], Some(&u[e + 1..])),
            None => (u, None),
        };
        let (int, frac) = mant
            .split_once('.')
            .map_or((mant, None), |(a, b)| (a, Some(b)));
        let digits = |s: &str| s.bytes().all(|c| c.is_ascii_digit());
        let mant_ok = digits(int)
            && frac.is_none_or(digits)
            && !(int.is_empty() && frac.is_none_or(str::is_empty));
        let exp_ok =
            exp.is_none_or(|e| all(e.strip_prefix(['+', '-']).unwrap_or(e), u8::is_ascii_digit));
        if mant_ok && exp_ok {
            "number"
        } else {
            "string"
        }
    }
}

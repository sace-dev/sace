//! Canonical record schema extraction for Rust, TypeScript/JavaScript, and Python declarations.

use super::{ANY, CanonicalField, CanonicalSchema, CanonicalType};
use sace_model::SymbolVersion;

/// Extract the canonical record schema of a tagged declaration (dispatch on `sv.language`).
pub fn extract_schema(sv: &SymbolVersion) -> Result<CanonicalSchema, String> {
    match sv.language.as_str() {
        "rust" => rust::extract(&sv.body),
        "typescript" | "javascript" => ts::extract(&sv.body),
        "python" => py::extract(&sv.body),
        other => Err(format!("no canonical schema reader for language `{other}`")),
    }
}

fn line_u32(index: usize) -> u32 {
    u32::try_from(index + 1).unwrap_or(u32::MAX)
}

/// Replace comments with spaces (newlines kept, string literals intact) so line numbers and the
/// structure survive. `hash_comments` selects Python (`#`) instead of C-style comments.
pub(super) fn blank_comments(src: &str, hash_comments: bool) -> String {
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

pub(super) fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Byte offset of the first whole-word `word` in `text` at or after `from`.
pub(super) fn find_word(text: &str, word: &str, from: usize) -> Option<usize> {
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

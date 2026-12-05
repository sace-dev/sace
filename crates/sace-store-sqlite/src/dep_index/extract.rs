//! Panic-free, line-oriented PHP, TypeScript `.d.ts`, and Python declaration extractors.

use super::collect::Decl;

/// Source language of [`mask`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lang {
    Php,
    Ts,
    Python,
}

/// Copy of `src` (same byte length) with every comment and string-literal CONTENT byte
/// replaced by a space (newlines kept), so braces, colons and keywords inside them never count.
/// Delimiters are ASCII, so the code bytes left intact are whole UTF-8 sequences.
fn mask(src: &str, lang: Lang) -> Vec<u8> {
    let bytes = src.as_bytes();
    let mut out = bytes.to_vec();
    let blank = |out: &mut Vec<u8>, from: usize, to: usize| {
        let to = to.min(out.len());
        if let Some(span) = out.get_mut(from.min(to)..to) {
            for ch in span.iter_mut().filter(|ch| **ch != b'\n') {
                *ch = b' ';
            }
        }
    };
    let at = |k: usize| bytes.get(k).copied().unwrap_or(0);
    let mut i = 0;
    while i < bytes.len() {
        let ch = at(i);
        let line_comment = (ch == b'/' && at(i + 1) == b'/' && lang != Lang::Python)
            || (ch == b'#' && (lang == Lang::Python || (lang == Lang::Php && at(i + 1) != b'[')));
        if line_comment {
            let end = bytes[i..]
                .iter()
                .position(|&x| x == b'\n')
                .map_or(bytes.len(), |p| i + p);
            blank(&mut out, i, end);
            i = end;
        } else if ch == b'/' && at(i + 1) == b'*' && lang != Lang::Python {
            let end = find_seq(bytes, i + 2, b"*/").map_or(bytes.len(), |p| p + 2);
            blank(&mut out, i, end);
            i = end;
        } else if lang == Lang::Python
            && (ch == b'"' || ch == b'\'')
            && at(i + 1) == ch
            && at(i + 2) == ch
        {
            let close = [ch, ch, ch];
            let end = find_seq(bytes, i + 3, &close).map_or(bytes.len(), |p| p + 3);
            blank(&mut out, i + 3, end.saturating_sub(3).max(i + 3));
            i = end;
        } else if ch == b'"' || ch == b'\'' || (ch == b'`' && lang == Lang::Ts) {
            let mut pos = i + 1;
            while pos < bytes.len() {
                let cur = at(pos);
                if cur == b'\\' {
                    pos += 2;
                    continue;
                }
                if cur == ch || (cur == b'\n' && ch != b'`' && lang != Lang::Php) {
                    break;
                }
                pos += 1;
            }
            blank(&mut out, i + 1, pos);
            i = pos + 1;
        } else {
            i += 1;
        }
    }
    out
}

/// First index `>= from` where `needle` starts in `hay`.
fn find_seq(hay: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || from >= hay.len() {
        return None;
    }
    hay.get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|p| from + p)
}

/// `(start, end)` byte span of every line (end excludes the `\n`).
fn line_spans(b: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, &c) in b.iter().enumerate() {
        if c == b'\n' {
            out.push((start, i));
            start = i + 1;
        }
    }
    if start < b.len() {
        out.push((start, b.len()));
    }
    out
}

/// Number of leading ASCII whitespace bytes of `line`.
fn indent_of(line: &[u8]) -> usize {
    line.iter().take_while(|c| c.is_ascii_whitespace()).count()
}

/// Strip the leading word `word` (followed by whitespace) from `s`.
fn strip_word<'a>(s: &'a [u8], word: &[u8]) -> Option<&'a [u8]> {
    let rest = s.strip_prefix(word)?;
    let ws = indent_of(rest);
    if ws == 0 {
        return None;
    }
    rest.get(ws..)
}

/// Identifier at the start of `s` (`[A-Za-z0-9_$]` plus any non-ASCII byte), if any.
fn ident(s: &[u8]) -> Option<String> {
    let len = s
        .iter()
        .take_while(|&&c| c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80)
        .count();
    let raw = s.get(..len)?;
    let first = *raw.first()?;
    if first.is_ascii_digit() {
        return None;
    }
    std::str::from_utf8(raw).ok().map(ToString::to_string)
}

/// Index just past the brace closing the `{` at `open` (or `b.len()` when unbalanced).
fn match_brace(b: &[u8], open: usize) -> usize {
    let mut depth = 0usize;
    for (i, &c) in b.iter().enumerate().skip(open) {
        match c {
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
    }
    b.len()
}

/// From `start`, the first `{` or `;` outside parentheses / brackets: `(signature end, extent
/// end)` where the extent ends after `;` or after the brace matching `{`.
fn block_extent(b: &[u8], start: usize) -> (usize, usize) {
    let mut nest = 0usize;
    for (i, &c) in b.iter().enumerate().skip(start) {
        match c {
            b'(' | b'[' => nest += 1,
            b')' | b']' => nest = nest.saturating_sub(1),
            b';' if nest == 0 => return (i, i + 1),
            b'{' if nest == 0 => return (i, match_brace(b, i)),
            _ => {}
        }
    }
    (b.len(), b.len())
}

/// Net `{` minus `}` of a masked line.
fn brace_delta(line: &[u8]) -> i64 {
    line.iter().fold(0i64, |d, &c| match c {
        b'{' => d + 1,
        b'}' => d - 1,
        _ => d,
    })
}

/// `src[from..to]` clamped to char boundaries, never panicking.
fn slice(src: &str, from: usize, to: usize) -> &str {
    let mut from = from.min(src.len());
    while from > 0 && !src.is_char_boundary(from) {
        from -= 1;
    }
    let mut to = to.min(src.len()).max(from);
    while to < src.len() && !src.is_char_boundary(to) {
        to += 1;
    }
    src.get(from..to).unwrap_or_default()
}

/// Whitespace-collapsed signature text (capped at 1024 chars).
fn signature(src: &str, from: usize, to: usize) -> String {
    let sig = slice(src, from, to)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    sig.chars().take(1024).collect()
}

/// Exact body text `src[from..to]`, truncated on a char boundary to `max` bytes.
fn body_text(src: &str, from: usize, to: usize, max: usize) -> String {
    let text = slice(src, from, to).trim_end();
    if text.len() <= max {
        return text.to_string();
    }
    let mut cut = max;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!(
        "{}\n/* ... truncated by the sace dependency index ... */",
        text.get(..cut).unwrap_or_default()
    )
}

/// The `/** ... */` doc block ending right above line `idx` (attribute / decorator lines in
/// between are skipped), cleaned of comment markers.
fn doc_block_above(src: &str, spans: &[(usize, usize)], idx: usize) -> String {
    let mut i = idx;
    let line = |k: usize| spans.get(k).map_or("", |&(s, e)| slice(src, s, e)).trim();
    while i > 0 && (line(i - 1).starts_with("#[") || line(i - 1).starts_with('@')) {
        i -= 1;
    }
    if i == 0 || !line(i - 1).ends_with("*/") {
        return String::new();
    }
    let end = i - 1;
    let mut start = end;
    while !line(start).starts_with("/*") {
        if start == 0 {
            return String::new();
        }
        start -= 1;
    }
    if !line(start).starts_with("/**") {
        return String::new();
    }
    let mut out = Vec::new();
    for k in start..=end {
        let mut l = line(k);
        l = l.strip_prefix("/**").unwrap_or(l);
        l = l.strip_suffix("*/").unwrap_or(l);
        l = l.trim();
        l = l.strip_prefix('*').unwrap_or(l).trim();
        if !l.is_empty() {
            out.push(l);
        }
    }
    out.join("\n")
}

/// Declarations of one PHP file.
pub(super) fn extract_php(src: &str, max_body: usize) -> Vec<Decl> {
    let m = mask(src, Lang::Php);
    let spans = line_spans(&m);
    let mut out = Vec::new();
    let mut namespace = String::new();
    // Open types: (qualified name, member depth, end offset).
    let mut types: Vec<(String, i64, usize)> = Vec::new();
    let mut depth: i64 = 0;
    let mut skip_until = 0usize;
    for (idx, &(start, end)) in spans.iter().enumerate() {
        let line = m.get(start..end).unwrap_or_default();
        types.retain(|t| t.2 > start);
        if start >= skip_until {
            let ind = indent_of(line);
            let decl_start = start + ind;
            let text = line.get(ind..).unwrap_or_default();
            if let Some(rest) = strip_word(text, b"namespace") {
                let len = rest
                    .iter()
                    .take_while(|&&c| c != b';' && c != b'{' && !c.is_ascii_whitespace())
                    .count();
                namespace = std::str::from_utf8(rest.get(..len).unwrap_or_default())
                    .unwrap_or_default()
                    .to_string();
            } else if let Some((kind, name, private)) = php_decl(text) {
                let (sig_end, ext_end) = block_extent(&m, decl_start);
                let doc = doc_block_above(src, &spans, idx);
                let contract = signature(src, decl_start, sig_end);
                let body = body_text(src, start, ext_end, max_body);
                if kind == "function" {
                    match types.last() {
                        Some((owner, member_depth, _)) if *member_depth == depth => {
                            if !private {
                                out.push(Decl {
                                    kind: "method",
                                    qualified: format!("{}::{name}", short_name(owner)),
                                    name,
                                    namespace: owner.clone(),
                                    contract,
                                    doc,
                                    body,
                                });
                            }
                        }
                        None => out.push(Decl {
                            kind: "function",
                            qualified: name.clone(),
                            name,
                            namespace: namespace.clone(),
                            contract,
                            doc,
                            body,
                        }),
                        Some(_) => {}
                    }
                    skip_until = ext_end;
                } else if types.is_empty() {
                    let qualified = if namespace.is_empty() {
                        name.clone()
                    } else {
                        format!("{namespace}\\{name}")
                    };
                    types.push((qualified, depth + 1, ext_end));
                    out.push(Decl {
                        kind,
                        qualified: name.clone(),
                        name,
                        namespace: namespace.clone(),
                        contract,
                        doc,
                        body,
                    });
                }
            }
        }
        depth += brace_delta(line);
    }
    out
}

/// Last `\`-separated segment of a qualified PHP name.
fn short_name(qualified: &str) -> &str {
    qualified.rsplit('\\').next().unwrap_or(qualified)
}

/// `(kind, name, is_private)` of a PHP declaration line (modifiers stripped).
fn php_decl(text: &[u8]) -> Option<(&'static str, String, bool)> {
    let mut rest = text;
    let mut private = false;
    loop {
        let mut stripped = false;
        for word in [
            &b"abstract"[..],
            b"final",
            b"readonly",
            b"public",
            b"protected",
            b"private",
            b"static",
        ] {
            if let Some(r) = strip_word(rest, word) {
                private |= word == b"private";
                rest = r;
                stripped = true;
            }
        }
        if !stripped {
            break;
        }
    }
    for (word, kind) in [
        (&b"class"[..], "class"),
        (b"interface", "interface"),
        (b"trait", "trait"),
        (b"enum", "enum"),
    ] {
        if let Some(r) = strip_word(rest, word) {
            return ident(r).map(|n| (kind, n, private));
        }
    }
    let r = strip_word(rest, b"function")?;
    let r = r.strip_prefix(b"&").unwrap_or(r);
    ident(r.get(indent_of(r)..)?).map(|n| ("function", n, private))
}

/// Declarations of one `.d.ts` file (members of classes / interfaces are not indexed).
pub(super) fn extract_ts(src: &str, max_body: usize) -> Vec<Decl> {
    let m = mask(src, Lang::Ts);
    let spans = line_spans(&m);
    let mut out = Vec::new();
    // Open ambient scopes (`declare module "x" {`, `namespace N {`): (name, member depth, end).
    let mut scopes: Vec<(String, i64, usize)> = Vec::new();
    let mut depth: i64 = 0;
    let mut skip_until = 0usize;
    for (idx, &(start, end)) in spans.iter().enumerate() {
        let line = m.get(start..end).unwrap_or_default();
        scopes.retain(|s| s.2 > start);
        let at_scope_level = scopes.last().map_or(0, |s| s.1) == depth;
        if start >= skip_until && at_scope_level {
            let ind = indent_of(line);
            let decl_start = start + ind;
            let text = line.get(ind..).unwrap_or_default();
            if let Some(d) = ts_decl(text) {
                let ambient = d.exported || !scopes.is_empty();
                let namespace = scopes
                    .iter()
                    .map(|s| s.0.as_str())
                    .collect::<Vec<_>>()
                    .join(".");
                if d.kind == "module" {
                    let (_, ext_end) = block_extent(&m, decl_start);
                    let name = if d.name.is_empty() {
                        module_name(src, &m, decl_start)
                    } else {
                        d.name
                    };
                    scopes.push((name, depth + 1, ext_end));
                } else if ambient {
                    let (sig_end, ext_end) = if d.block {
                        block_extent(&m, decl_start)
                    } else {
                        let e = statement_end(&m, decl_start);
                        (e, e)
                    };
                    let qualified = if namespace.is_empty() {
                        d.name.clone()
                    } else {
                        format!("{namespace}.{}", d.name)
                    };
                    out.push(Decl {
                        kind: d.kind,
                        name: d.name,
                        namespace,
                        qualified,
                        contract: signature(src, decl_start, sig_end)
                            .trim_end_matches(';')
                            .to_string(),
                        doc: doc_block_above(src, &spans, idx),
                        body: body_text(src, start, ext_end, max_body),
                    });
                    skip_until = ext_end;
                }
            }
        }
        depth += brace_delta(line);
    }
    out
}

/// A recognized TypeScript declaration head.
#[derive(Debug)]
struct TsDecl {
    kind: &'static str,
    name: String,
    exported: bool,
    /// Whether the extent is a `{ ... }` block (else a statement ending at `;`).
    block: bool,
}

/// Parse the head of a TypeScript declaration line.
fn ts_decl(text: &[u8]) -> Option<TsDecl> {
    let mut rest = text;
    let mut exported = false;
    loop {
        let mut stripped = false;
        for word in [
            &b"export"[..],
            b"declare",
            b"default",
            b"abstract",
            b"async",
        ] {
            if let Some(r) = strip_word(rest, word) {
                exported |= word == b"export" || word == b"declare";
                rest = r;
                stripped = true;
            }
        }
        if !stripped {
            break;
        }
    }
    if let Some(r) = strip_word(rest, b"const")
        && let Some(r2) = strip_word(r, b"enum")
    {
        return ident(r2).map(|name| TsDecl {
            kind: "enum",
            name,
            exported,
            block: true,
        });
    }
    for (word, kind, block) in [
        (&b"function"[..], "function", true),
        (b"class", "class", true),
        (b"interface", "interface", true),
        (b"enum", "enum", true),
        (b"type", "type_alias", false),
        (b"const", "const", false),
        (b"let", "let", false),
        (b"var", "var", false),
    ] {
        if let Some(r) = strip_word(rest, word) {
            let r = r.strip_prefix(b"*").unwrap_or(r);
            return ident(r.get(indent_of(r)..)?).map(|name| TsDecl {
                kind,
                name,
                exported,
                block,
            });
        }
    }
    for word in [&b"namespace"[..], b"module"] {
        if let Some(r) = strip_word(rest, word) {
            // `declare module "pkg" {`: the (masked) string name is read back by the caller.
            let name = ident(r).unwrap_or_default();
            return Some(TsDecl {
                kind: "module",
                name,
                exported,
                block: true,
            });
        }
    }
    None
}

/// The quoted name of `declare module "x"` starting at `start` (masked text is blank there).
fn module_name(src: &str, m: &[u8], start: usize) -> String {
    let (sig_end, _) = block_extent(m, start);
    let head = slice(src, start, sig_end);
    head.split(['"', '\''])
        .nth(1)
        .unwrap_or_default()
        .to_string()
}

/// End of a non-block TypeScript statement starting at `start`: after the first `;` outside
/// brackets, or at a line break outside brackets when neither side continues the expression.
fn statement_end(b: &[u8], start: usize) -> usize {
    let mut nest = 0usize;
    let mut i = start;
    while i < b.len() {
        let c = b.get(i).copied().unwrap_or(0);
        match c {
            b'(' | b'[' | b'{' | b'<' => nest += 1,
            b')' | b']' | b'}' | b'>' => {
                // `=>` is an arrow, not a closing angle bracket.
                if !(c == b'>' && i > 0 && b.get(i - 1) == Some(&b'=')) {
                    nest = nest.saturating_sub(1);
                }
            }
            b';' if nest == 0 => return i + 1,
            b'\n' if nest == 0 => {
                let before = b
                    .get(start..i)
                    .unwrap_or_default()
                    .iter()
                    .rev()
                    .find(|x| !x.is_ascii_whitespace())
                    .copied();
                let after = b
                    .get(i + 1..)
                    .unwrap_or_default()
                    .iter()
                    .find(|x| !x.is_ascii_whitespace())
                    .copied();
                let continues_before = before.is_some_and(|x| b"=|&,:?(<".contains(&x));
                let continues_after = after.is_some_and(|x| b"|&.?=".contains(&x));
                if !continues_before && !continues_after {
                    return i;
                }
            }
            _ => {}
        }
        i += 1;
    }
    b.len()
}

/// Top-level public `class` / `def` declarations of one Python module (`module` = dotted name).
pub(super) fn extract_python(src: &str, module: &str, max_body: usize) -> Vec<Decl> {
    let m = mask(src, Lang::Python);
    let spans = line_spans(&m);
    let mut out = Vec::new();
    let mut decorator_start: Option<usize> = None;
    for (idx, &(start, end)) in spans.iter().enumerate() {
        let line = m.get(start..end).unwrap_or_default();
        if line.first().is_none_or(u8::is_ascii_whitespace) {
            continue;
        }
        if line.starts_with(b"@") {
            decorator_start.get_or_insert(start);
            continue;
        }
        let head = strip_word(line, b"async").unwrap_or(line);
        let parsed = strip_word(head, b"def")
            .map(|r| ("function", r))
            .or_else(|| strip_word(head, b"class").map(|r| ("class", r)));
        let body_start = decorator_start.take().unwrap_or(start);
        let Some((kind, r)) = parsed else {
            continue;
        };
        let Some(name) = ident(r).filter(|n| !n.starts_with('_')) else {
            continue;
        };
        let sig_end = python_signature_end(&m, start);
        let ext_end = python_block_end(&m, &spans, idx, sig_end);
        out.push(Decl {
            kind,
            qualified: name.clone(),
            name,
            namespace: module.to_string(),
            contract: signature(src, start, sig_end),
            doc: python_docstring(src, sig_end + 1, ext_end),
            body: body_text(src, body_start, ext_end, max_body),
        });
    }
    out
}

/// Offset of the `:` ending a Python `def` / `class` header (outside brackets).
fn python_signature_end(b: &[u8], start: usize) -> usize {
    let mut nest = 0usize;
    for (i, &c) in b.iter().enumerate().skip(start) {
        match c {
            b'(' | b'[' | b'{' => nest += 1,
            b')' | b']' | b'}' => nest = nest.saturating_sub(1),
            b':' if nest == 0 => return i,
            _ => {}
        }
    }
    b.len()
}

/// End offset of the block whose header ends at `sig_end`: the start of the next non-blank
/// column-0 line after the header (masked, so docstring lines never end it).
fn python_block_end(b: &[u8], spans: &[(usize, usize)], idx: usize, sig_end: usize) -> usize {
    let mut last_code_end = spans.get(idx).map_or(b.len(), |s| s.1).max(sig_end);
    for &(s, e) in spans.iter().skip(idx + 1) {
        if s <= sig_end {
            last_code_end = last_code_end.max(e);
            continue;
        }
        let line = b.get(s..e).unwrap_or_default();
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        if !line.first().is_some_and(u8::is_ascii_whitespace) {
            return last_code_end;
        }
        last_code_end = e;
    }
    last_code_end
}

/// The docstring opening a block (first statement in `src[from..to]`), stripped of quotes.
fn python_docstring(src: &str, from: usize, to: usize) -> String {
    let text = slice(src, from, to).trim_start();
    let text = text.trim_start_matches(['r', 'R', 'u', 'U']);
    for q in ["\"\"\"", "'''", "\"", "'"] {
        if let Some(rest) = text.strip_prefix(q)
            && let Some(end) = rest.find(q)
        {
            return rest
                .get(..end)
                .unwrap_or_default()
                .lines()
                .map(str::trim)
                .collect::<Vec<_>>()
                .join("\n")
                .trim()
                .to_string();
        }
    }
    String::new()
}

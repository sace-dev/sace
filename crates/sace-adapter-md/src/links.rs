//! Inline link `[text](target)` / image `![alt](src)` and code span `` `x` `` extraction, plus
//! link-target classification and repo-relative path resolution. Fenced code blocks are skipped;
//! links inside code spans are not links.

use crate::parse::FenceTracker;

/// An explicit inline link (or image) found in a symbol body.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Link {
    /// Destination exactly as written (angle brackets and title removed).
    pub(crate) target: String,
    /// 1-based line within the scanned body.
    pub(crate) line: u32,
}

/// An inline code span.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct CodeSpan {
    pub(crate) text: String,
    pub(crate) line: u32,
}

/// Every link and code span of `body` outside fenced code blocks.
pub(crate) fn scan(body: &str) -> (Vec<Link>, Vec<CodeSpan>) {
    let mut links = Vec::new();
    let mut spans = Vec::new();
    let mut fences = FenceTracker::default();
    for (i, line) in body.split_inclusive('\n').enumerate() {
        if fences.step(line) {
            continue;
        }
        let line_no = u32::try_from(i + 1).unwrap_or(u32::MAX);
        let chars: Vec<char> = line.chars().collect();
        scan_inline(&chars, line_no, &mut links, &mut spans);
    }
    (links, spans)
}

fn backtick_run(chars: &[char], at: usize) -> usize {
    chars[at..].iter().take_while(|c| **c == '`').count()
}

/// End (exclusive) of the code span opened by the `n`-backtick run at `at`, if it closes.
fn code_span_end(chars: &[char], at: usize, n: usize) -> Option<(usize, usize)> {
    let mut k = at + n;
    while k < chars.len() {
        if chars[k] == '`' {
            let run = backtick_run(chars, k);
            if run == n {
                return Some((k, k + run));
            }
            k += run;
        } else {
            k += 1;
        }
    }
    None
}

fn scan_inline(chars: &[char], line: u32, links: &mut Vec<Link>, spans: &mut Vec<CodeSpan>) {
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 2,
            '`' => {
                let n = backtick_run(chars, i);
                if let Some((close, end)) = code_span_end(chars, i, n) {
                    let text: String = chars[i + n..close].iter().collect();
                    spans.push(CodeSpan {
                        text: text.trim().to_string(),
                        line,
                    });
                    i = end;
                } else {
                    i += n;
                }
            }
            '[' => {
                if let Some((label_end, dest, after)) = parse_link(chars, i) {
                    scan_inline(&chars[i + 1..label_end], line, links, spans);
                    links.push(Link { target: dest, line });
                    i = after;
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
}

/// `[label](dest "title")` starting at `open`: `(label_end, dest, index after `)`)`.
fn parse_link(chars: &[char], open: usize) -> Option<(usize, String, usize)> {
    let mut depth = 0usize;
    let mut k = open;
    let mut label_end = None;
    while k < chars.len() {
        match chars[k] {
            '\\' => k += 1,
            '`' => {
                let n = backtick_run(chars, k);
                if let Some((_, end)) = code_span_end(chars, k, n) {
                    k = end;
                    continue;
                }
                k += n;
                continue;
            }
            '[' => depth += 1,
            ']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    label_end = Some(k);
                    break;
                }
            }
            _ => {}
        }
        k += 1;
    }
    let label_end = label_end?;
    if chars.get(label_end + 1) != Some(&'(') {
        return None;
    }
    let mut j = label_end + 2;
    while chars.get(j).is_some_and(|c| *c == ' ' || *c == '\t') {
        j += 1;
    }
    let dest: String;
    if chars.get(j) == Some(&'<') {
        // Pointy-bracket destination: kept WITH its brackets so `classify` treats `<...>` as a
        // template placeholder (never checked).
        let close = chars[j..].iter().position(|c| *c == '>')? + j;
        dest = chars[j..=close].iter().collect();
        j = close + 1;
    } else {
        let start = j;
        let mut parens = 0usize;
        while j < chars.len() {
            match chars[j] {
                '\\' => j += 1,
                '(' => parens += 1,
                ')' if parens == 0 => break,
                ')' => parens -= 1,
                c if c.is_whitespace() => break,
                _ => {}
            }
            j += 1;
        }
        dest = chars[start..j.min(chars.len())].iter().collect();
    }
    // Optional title, then `)`.
    while j < chars.len() && chars[j] != ')' {
        let q = chars[j];
        if q == '"' || q == '\'' {
            j += 1;
            while j < chars.len() && chars[j] != q {
                j += 1;
            }
        }
        j += 1;
    }
    if j >= chars.len() {
        return None;
    }
    Some((label_end, dest, j + 1))
}

/// How a link target is treated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    /// External URL, protocol-relative URL, template placeholder or empty: never checked.
    Ignored,
    /// `#anchor` inside the current file.
    Local { anchor: String },
    /// A repo path (relative to the linking file, or to the repo root when written `/x`), with an
    /// optional `#anchor`.
    Path {
        path: String,
        anchor: Option<String>,
        is_dir: bool,
    },
}

fn has_scheme(t: &str) -> bool {
    let Some(colon) = t.find(':') else {
        return false;
    };
    let scheme = &t[..colon];
    !scheme.is_empty()
        && scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
}

/// Percent-decode `%XX` escapes (invalid escapes are kept verbatim).
pub(crate) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(v) = u8::from_str_radix(s.get(i + 1..i + 3).unwrap_or("zz"), 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

/// Classify `target` as written in a file at `from_path` (repo-relative).
pub(crate) fn classify(target: &str, from_path: &str) -> Target {
    let t = target.trim();
    if t.is_empty()
        || has_scheme(t)
        || t.starts_with("//")
        || t.contains(['{', '}'])
        || t.starts_with('<')
        || t.contains("$(")
    {
        return Target::Ignored;
    }
    let (path_part, anchor) = match t.split_once('#') {
        Some((p, a)) => (p, Some(percent_decode(a))),
        None => (t, None),
    };
    let path_part = path_part.split('?').next().unwrap_or(path_part);
    if path_part.is_empty() {
        return match anchor {
            Some(a) if !a.is_empty() => Target::Local { anchor: a },
            _ => Target::Ignored,
        };
    }
    let decoded = percent_decode(path_part);
    let is_dir = decoded.ends_with('/');
    let joined = if let Some(abs) = decoded.strip_prefix('/') {
        abs.to_string()
    } else {
        match from_path.rsplit_once('/') {
            Some((dir, _)) => format!("{dir}/{decoded}"),
            None => decoded,
        }
    };
    Target::Path {
        path: normalize(&joined),
        anchor: anchor.filter(|a| !a.is_empty()),
        is_dir,
    }
}

/// Lexically normalize `a/./b/../c` -> `a/c`. Leading `..` that escape the root are kept.
pub(crate) fn normalize(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|l| *l != "..") {
                    out.pop();
                } else {
                    out.push("..");
                }
            }
            s => out.push(s),
        }
    }
    out.join("/")
}

/// An identifier path `Foo`, `Foo::bar`, `foo.bar`, `foo()` named by a code span, split into
/// segments; `None` when the span is not identifier-shaped.
pub(crate) fn identifier_path(span: &str) -> Option<Vec<String>> {
    let t = span.trim();
    let t = t.strip_suffix("()").unwrap_or(t);
    let t = t.strip_suffix("!").unwrap_or(t);
    if t.is_empty() {
        return None;
    }
    let segs: Vec<String> = t
        .split("::")
        .flat_map(|s| s.split('.'))
        .flat_map(|s| s.split("->"))
        .map(|s| s.trim_start_matches('$').to_string())
        .collect();
    let ident = |s: &String| {
        !s.is_empty()
            && s.chars()
                .next()
                .is_some_and(|c| c.is_alphabetic() || c == '_')
            && s.chars().all(|c| c.is_alphanumeric() || c == '_')
    };
    segs.iter().all(ident).then_some(segs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_links_images_and_spans() {
        let body = "# T\nSee [a](./a.md#x) and ![img](i.png \"t\") [![b](badge.svg)](https://x.y)\n`[not](link.md)` and `CommitEngine` ``a ` b``\n```\n[in](fence.md) `Nope`\n```\n[x](<sp ace.md>) [p](wiki/Foo_(bar)) [bad](\n";
        let (links, spans) = scan(body);
        let targets: Vec<(&str, u32)> = links.iter().map(|l| (l.target.as_str(), l.line)).collect();
        assert_eq!(
            targets,
            [
                ("./a.md#x", 2),
                ("i.png", 2),
                ("badge.svg", 2),
                ("https://x.y", 2),
                ("<sp ace.md>", 7),
                ("wiki/Foo_(bar)", 7),
            ]
        );
        let texts: Vec<&str> = spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(texts, ["[not](link.md)", "CommitEngine", "a ` b"]);
    }

    #[test]
    fn classifies_targets() {
        assert_eq!(classify("https://x", "a.md"), Target::Ignored);
        assert_eq!(classify("mailto:x@y", "a.md"), Target::Ignored);
        assert_eq!(classify("{{url}}", "a.md"), Target::Ignored);
        assert_eq!(
            classify("#Foo", "a.md"),
            Target::Local {
                anchor: "Foo".into()
            }
        );
        assert_eq!(
            classify("../b.md#sec", "docs/x/a.md"),
            Target::Path {
                path: "docs/b.md".into(),
                anchor: Some("sec".into()),
                is_dir: false
            }
        );
        assert_eq!(
            classify("/crates/x.rs?plain=1#L3", "docs/a.md"),
            Target::Path {
                path: "crates/x.rs".into(),
                anchor: Some("L3".into()),
                is_dir: false
            }
        );
        assert_eq!(
            classify("my%20doc.md", "a.md"),
            Target::Path {
                path: "my doc.md".into(),
                anchor: None,
                is_dir: false
            }
        );
        assert_eq!(normalize("../../x"), "../../x");
        assert_eq!(normalize("a/./b/../c/"), "a/c");
    }

    #[test]
    fn identifier_paths() {
        assert_eq!(
            identifier_path("CommitEngine"),
            Some(vec!["CommitEngine".into()])
        );
        assert_eq!(
            identifier_path("ListProjectAssets::handle()"),
            Some(vec!["ListProjectAssets".into(), "handle".into()])
        );
        assert_eq!(identifier_path("cargo test"), None);
        assert_eq!(identifier_path("a/b.rs"), None);
        assert_eq!(
            identifier_path("$this->repo"),
            Some(vec!["this".into(), "repo".into()])
        );
    }
}

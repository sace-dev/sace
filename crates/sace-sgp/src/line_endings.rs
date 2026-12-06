//! Line-ending detection and CRLF/LF normalization for symbol and container edits (#321).
//!
//! Allows callers to send `\n` payloads against CRLF containers/symbols (and vice versa) while
//! preserving the target symbol or container's canonical line-ending style transparently.

use sace_model::SymbolVersion;

/// Canonical line-ending style of a symbol body or container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LineEnding {
    Lf,
    Crlf,
}

/// Detect the dominant line-ending style of `text`, or `None` if it has no line breaks.
#[must_use]
pub(crate) fn detect_line_ending(text: &str) -> Option<LineEnding> {
    let crlf = text.matches("\r\n").count();
    let lf = text.matches('\n').count().saturating_sub(crlf);
    if crlf == 0 && lf == 0 {
        None
    } else if crlf >= lf {
        Some(LineEnding::Crlf)
    } else {
        Some(LineEnding::Lf)
    }
}

/// Detect the dominant line-ending style of a container from its imports and live members.
#[must_use]
pub(crate) fn detect_container_line_ending(
    imports: &[String],
    members: &[SymbolVersion],
) -> Option<LineEnding> {
    let mut crlf = 0usize;
    let mut lf = 0usize;
    for text in imports.iter().map(String::as_str).chain(
        members
            .iter()
            .filter(|sv| sv.alive)
            .map(|sv| sv.body.as_str()),
    ) {
        let c = text.matches("\r\n").count();
        crlf += c;
        lf += text.matches('\n').count().saturating_sub(c);
    }
    if crlf == 0 && lf == 0 {
        None
    } else if crlf >= lf {
        Some(LineEnding::Crlf)
    } else {
        Some(LineEnding::Lf)
    }
}

/// Convert `\r\n` and `\n` line breaks in `text` to `style`.
#[must_use]
pub(crate) fn convert_line_endings(text: &str, style: LineEnding) -> String {
    let lf = text.replace("\r\n", "\n");
    match style {
        LineEnding::Lf => lf,
        LineEnding::Crlf => lf.replace('\n', "\r\n"),
    }
}

/// Convert `text` to `style` when `style` is known and `text` contains line breaks.
#[must_use]
pub(crate) fn normalize_to_style(text: &str, style: Option<LineEnding>) -> String {
    // @sace-calls convert_line_endings
    match style {
        Some(style) if text.contains('\n') => convert_line_endings(text, style),
        _ => text.to_owned(),
    }
}

/// Whether `haystack` contains `needle` verbatim or after CRLF/LF normalization.
#[must_use]
pub(crate) fn contains_normalized(haystack: &str, needle: &str) -> bool {
    if haystack.contains(needle) {
        return true;
    }
    if !haystack.contains("\r\n") && !needle.contains("\r\n") {
        return false;
    }
    let norm_hay = haystack.replace("\r\n", "\n");
    let norm_needle = needle.replace("\r\n", "\n");
    norm_hay.contains(&norm_needle)
}

/// Replace the single unique occurrence of `old` in `body` with `new`, matching across `\r\n`
/// and `\n` differences and normalizing `new` to the target symbol/container's canonical line
/// endings. Returns `Err(match_count)` when `old` does not match exactly once.
pub(crate) fn replace_unique_preserving_eol(
    body: &str,
    old: &str,
    new: &str,
    fallback_style: Option<LineEnding>,
) -> Result<String, usize> {
    // @sace-calls detect_line_ending
    // @sace-calls normalize_to_style
    // @sace-calls normalize_lf_with_map
    let target_style = detect_line_ending(body).or(fallback_style);
    if old.is_empty() {
        let count = body.matches(old).count();
        return if count == 1 {
            Ok(normalize_to_style(new, target_style))
        } else {
            Err(count)
        };
    }

    let exact_count = body.matches(old).count();
    if exact_count > 1 {
        return Err(exact_count);
    }
    if exact_count == 1
        && let Some(start) = body.find(old)
    {
        let end = start + old.len();
        let replacement = normalize_to_style(new, target_style);
        let mut out = String::with_capacity(body.len() - old.len() + replacement.len());
        out.push_str(&body[..start]);
        out.push_str(&replacement);
        out.push_str(&body[end..]);
        return Ok(out);
    }

    if !body.contains("\r\n") && !old.contains("\r\n") {
        return Err(0);
    }

    let (norm_body, byte_map) = normalize_lf_with_map(body);
    let norm_old = old.replace("\r\n", "\n");
    let mut iter = norm_body.match_indices(&norm_old);
    let Some((norm_start, _)) = iter.next() else {
        return Err(0);
    };
    let extra = iter.count();
    if extra > 0 {
        return Err(1 + extra);
    }
    let norm_end = norm_start + norm_old.len();
    let start = byte_map[norm_start];
    let end = byte_map[norm_end];
    let replacement = normalize_to_style(new, target_style);
    let mut out = String::with_capacity(body.len() - (end - start) + replacement.len());
    out.push_str(&body[..start]);
    out.push_str(&replacement);
    out.push_str(&body[end..]);
    Ok(out)
}

/// Normalize `\r\n` to `\n` while tracking each normalized byte offset back to `body`.
fn normalize_lf_with_map(body: &str) -> (String, Vec<usize>) {
    let bytes = body.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut map = Vec::with_capacity(bytes.len() + 1);
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
            out.push(b'\n');
            map.push(i);
            i += 2;
        } else {
            out.push(bytes[i]);
            map.push(i);
            i += 1;
        }
    }
    map.push(bytes.len());
    // Replacing ASCII `\r\n` with `\n` preserves valid UTF-8 for any valid `&str`.
    let norm = String::from_utf8(out).unwrap_or_else(|_| body.replace("\r\n", "\n"));
    (norm, map)
}

#[cfg(test)]
mod tests {
    use super::{
        LineEnding, contains_normalized, detect_container_line_ending, detect_line_ending,
        normalize_to_style, replace_unique_preserving_eol,
    };

    #[test]
    fn crlf_body_edited_with_lf_old_and_new_preserves_crlf() {
        let body = "fn f() {\r\n    let a = 1;\r\n    let b = 2;\r\n    a + b\r\n}";
        assert!(contains_normalized(body, "let a = 1;\n    let b = 2;"));
        let updated = replace_unique_preserving_eol(
            body,
            "let a = 1;\n    let b = 2;",
            "let a = 10;\n    let b = 20;",
            None,
        )
        .expect("unique match");
        assert_eq!(
            updated,
            "fn f() {\r\n    let a = 10;\r\n    let b = 20;\r\n    a + b\r\n}"
        );
        assert_eq!(detect_line_ending(&updated), Some(LineEnding::Crlf));
        assert_eq!(
            detect_container_line_ending(&["use std::io;\r\n".to_owned()], &[]),
            Some(LineEnding::Crlf)
        );
    }

    #[test]
    fn single_line_symbol_inherits_container_crlf_style() {
        let updated = replace_unique_preserving_eol(
            "fn f() { 1 }",
            "{ 1 }",
            "{\n    2\n}",
            Some(LineEnding::Crlf),
        )
        .expect("unique match");
        assert_eq!(updated, "fn f() {\r\n    2\r\n}");
        assert_eq!(normalize_to_style("a\nb", Some(LineEnding::Crlf)), "a\r\nb");
        assert_eq!(normalize_to_style("a\r\nb", Some(LineEnding::Lf)), "a\nb");
        assert_eq!(normalize_to_style("a\r\nb", None), "a\r\nb");
    }

    #[test]
    fn ambiguous_normalized_matches_report_exact_count() {
        let body = "a\r\nb\r\na\r\nb";
        assert_eq!(
            replace_unique_preserving_eol(body, "a\nb", "x\ny", None),
            Err(2)
        );
        assert_eq!(
            replace_unique_preserving_eol(body, "missing\nline", "x", None),
            Err(0)
        );
    }
}

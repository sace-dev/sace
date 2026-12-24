//! Line-ending detection and CRLF/LF normalization for symbol and container edits (#321).
//!
//! Allows callers to send `\n` payloads against CRLF containers/symbols (and vice versa) while
//! preserving the target symbol or container's canonical line-ending style transparently.

use sace_model::SymbolVersion;
use std::ops::Range;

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

/// The most places [`occurrences`] tells apart. An edit needs exactly one.
pub(crate) const MAX_OCCURRENCES: usize = 6;

/// Where `old` occurs in `text`: the byte ranges of the first [`MAX_OCCURRENCES`] places, each of
/// which may overlap the one before it. `\r\n` and `\n` match each other.
///
/// Every check of an edit and the edit itself go by this one search, so they cannot disagree
/// about how often `old` occurs or where.
#[must_use]
pub(crate) fn occurrences(text: &str, old: &str) -> Vec<Range<usize>> {
    // @sace-calls normalize_lf_with_map
    let old = old.replace("\r\n", "\n");
    let normalized = text.contains("\r\n").then(|| normalize_lf_with_map(text));
    let (lf, map) = match &normalized {
        Some((lf, map)) => (lf.as_str(), Some(map)),
        None => (text, None),
    };
    let byte = |at: usize| map.map_or(at, |map| map[at]);
    let mut found = Vec::new();
    let mut from = 0;
    while found.len() < MAX_OCCURRENCES
        && let Some(at) = lf[from..].find(&old).map(|at| from + at)
    {
        found.push(byte(at)..byte(at + old.len()));
        let Some(next) = lf[at..].chars().next() else {
            break;
        };
        from = at + next.len_utf8();
    }
    found
}

/// `body` with `new` in the `place` that [`occurrences`] found, in the line endings of `body`, or
/// in `fallback_style` if it has none.
#[must_use]
pub(crate) fn replace_at(
    body: &str,
    place: Range<usize>,
    new: &str,
    fallback_style: Option<LineEnding>,
) -> String {
    // @sace-calls detect_line_ending
    // @sace-calls normalize_to_style
    let new = normalize_to_style(new, detect_line_ending(body).or(fallback_style));
    [&body[..place.start], &new, &body[place.end..]].concat()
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
        LineEnding, MAX_OCCURRENCES, detect_container_line_ending, detect_line_ending,
        normalize_to_style, occurrences, replace_at,
    };

    fn replace(body: &str, old: &str, new: &str, style: Option<LineEnding>) -> String {
        let places = occurrences(body, old);
        assert_eq!(places.len(), 1, "{places:?}");
        replace_at(body, places[0].clone(), new, style)
    }

    #[test]
    fn crlf_body_edited_with_lf_old_and_new_preserves_crlf() {
        let body = "fn f() {\r\n    let a = 1;\r\n    let b = 2;\r\n    a + b\r\n}";
        let updated = replace(
            body,
            "let a = 1;\n    let b = 2;",
            "let a = 10;\n    let b = 20;",
            None,
        );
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
        let updated = replace(
            "fn f() { 1 }",
            "{ 1 }",
            "{\n    2\n}",
            Some(LineEnding::Crlf),
        );
        assert_eq!(updated, "fn f() {\r\n    2\r\n}");
        assert_eq!(normalize_to_style("a\nb", Some(LineEnding::Crlf)), "a\r\nb");
        assert_eq!(normalize_to_style("a\r\nb", Some(LineEnding::Lf)), "a\nb");
        assert_eq!(normalize_to_style("a\r\nb", None), "a\r\nb");
    }

    #[test]
    fn every_place_is_found_in_either_line_ending() {
        let body = "a\r\nb\r\na\r\nb";
        assert_eq!(occurrences(body, "a\nb"), [0..4, 6..10]);
        assert_eq!(occurrences("a\r\nb\na\nb", "a\nb"), [0..4, 5..8]);
        assert_eq!(occurrences(body, "\nb\r\n").as_slice(), &[1..6; 1]);
        assert!(occurrences(body, "missing\nline").is_empty());
    }

    #[test]
    fn overlapping_places_are_told_apart() {
        assert_eq!(occurrences("x\nx\nx\n", "x\nx\n"), [0..4, 2..6]);
        assert_eq!(occurrences("éééa", "éé"), [0..4, 2..6]);
        assert_eq!(occurrences(&"x".repeat(50), "xx").len(), MAX_OCCURRENCES);
        // An empty text has one place for an empty one; any other has several.
        assert_eq!(occurrences("", "").as_slice(), &[0..0; 1]);
        assert_eq!(occurrences("ab", "").len(), 3);
    }
}

//! Matching text copied from the file view against stored text.
//!
//! `read` can show a file as it is on disk, but a nested symbol is stored without the indentation
//! of its first line, or (inside a namespace) without the indentation of any line. When `old`
//! does not occur in the stored text, the edit is made in the symbol as the file view shows it,
//! and the indentation the view added is taken off again.

use std::ops::Range;

/// Replace `place` of `shown`, the lines of a symbol in the file view, by `new`: the new form of
/// `body`, its stored text, and the lines it must give. All have `\n` line ends.
///
/// # Errors
/// Why no stored text would be shown that way.
// @sace-calls stored_form
pub(crate) fn edit_shown(
    body: &str,
    shown: &str,
    place: Range<usize>,
    new: &str,
) -> Result<(String, String), &'static str> {
    let indent = &shown[..shown.len() - shown.trim_start_matches([' ', '\t']).len()];
    let form = [Form::FirstLine, Form::EveryLine, Form::Wrapped]
        .into_iter()
        .find(|form| stored_form(*form, body, shown, indent).as_deref() == Some(body))
        .filter(|_| !indent.is_empty())
        .ok_or("the file view shows the symbol as it is stored")?;
    let after = [&shown[..place.start], new, &shown[place.end..]].concat();
    let body = stored_form(form, body, &after, indent)
        .ok_or("`new` lacks the indentation that the file view gives every line there")?;
    Ok((body, after))
}

/// How a stored body relates to its lines in the file view.
#[derive(Clone, Copy)]
enum Form {
    /// Only the first line is stored without its indentation.
    FirstLine,
    /// Every line is stored without the indentation.
    EveryLine,
    /// As [`Self::EveryLine`], between a namespace header and its `end` that the view puts
    /// outside the symbol.
    Wrapped,
}

/// The body stored for `shown`, or `None` when a line lacks `indent`.
fn stored_form(form: Form, body: &str, shown: &str, indent: &str) -> Option<String> {
    if matches!(form, Form::FirstLine) {
        let rest = shown.strip_prefix(indent)?;
        return (!rest.trim_start_matches([' ', '\t']).starts_with('\n')).then(|| rest.to_owned());
    }
    let mut inner = String::with_capacity(shown.len());
    for line in shown.split_inclusive('\n') {
        if line.trim().is_empty() {
            inner.push_str(line);
        } else {
            inner.push_str(line.strip_prefix(indent)?);
        }
    }
    if matches!(form, Form::EveryLine) {
        return Some(inner);
    }
    let header = &body[..=body.find('\n')?];
    let footer = &body[body.trim_end().rfind('\n')?..];
    Some([header, inner.trim_end_matches('\n'), footer].concat())
}

/// Whether `old` occurs in `body` when the indentation of every line is ignored. Only a hint: the
/// edit itself goes by [`crate::edit_places`].
// @sace-calls unindented
pub(crate) fn may_show(body: &str, old: &str) -> bool {
    let old = unindented(old);
    !old.trim().is_empty() && unindented(body).contains(&old)
}

/// `text` without line indentation, and with `\n` line ends.
fn unindented(text: &str) -> String {
    text.split_inclusive('\n')
        .flat_map(|line| {
            let line = line.trim_start_matches([' ', '\t']);
            match line.strip_suffix("\r\n") {
                Some(line) => [line, "\n"],
                None => [line, ""],
            }
        })
        .collect()
}

/// The lines of `body` that look like `old`: from the first one equal to the first line of `old`
/// but for its indentation.
pub(crate) fn stored_excerpt(body: &str, old: &str) -> Option<String> {
    const MAX_CHARS: usize = 400;
    let wanted = old.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut lines = body.lines().skip_while(|line| !line.contains(wanted));
    let mut excerpt = lines.next()?.to_owned();
    for line in lines.take(old.trim().lines().count().saturating_sub(1)) {
        excerpt.push('\n');
        excerpt.push_str(line);
    }
    Some(match excerpt.char_indices().nth(MAX_CHARS) {
        Some((cut, _)) => format!("{}…", &excerpt[..cut]),
        None => excerpt,
    })
}

/// The import statements of `text`, one item each: an indented line or a closing bracket
/// continues the statement above it, as in `use a::{` / `    b,` / `};`.
pub(crate) fn import_items(text: &str) -> Vec<&str> {
    let mut items: Vec<&str> = Vec::new();
    let mut start = 0;
    let mut end = 0;
    for line in text.split_inclusive('\n') {
        let continues = line.starts_with([' ', '\t', '}', ')', ']']);
        if end > start && !continues {
            items.push(text[start..end].trim_end_matches('\n'));
            start = end;
        }
        end += line.len();
    }
    if end > start {
        items.push(text[start..end].trim_end_matches('\n'));
    }
    items
}

/// The Rust import entries of `text`, matching `sace-adapter-rs`'s `external_imports` layout:
/// leading outer attributes (`#[...]`) and plain/outer comments (`//`, `/*`) attach to the
/// following statement, indented or closing-bracket lines continue the item above, and a
/// blank-line gap between items stays as leading newlines on the next entry.
pub(crate) fn rust_import_items(text: &str) -> Vec<&str> {
    let mut items: Vec<&str> = Vec::new();
    let mut start = 0;
    let mut end = 0;
    let mut has_stmt = false;
    let mut in_block_comment = false;
    let mut attr_brackets = 0usize;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim();
        let is_blank = trimmed.is_empty();
        let continues =
            in_block_comment || attr_brackets > 0 || line.starts_with([' ', '\t', '}', ')', ']']);
        if has_stmt && !continues {
            if is_blank {
                let item_end = text[start..end].trim_end_matches('\n').len() + start;
                if item_end > start {
                    items.push(&text[start..item_end]);
                }
                start = item_end;
                end += line.len();
                has_stmt = false;
                continue;
            }
            items.push(text[start..end].trim_end_matches('\n'));
            start = end;
            has_stmt = false;
        }
        end += line.len();
        if in_block_comment {
            if trimmed.contains("*/") {
                in_block_comment = false;
            }
            continue;
        }
        if attr_brackets > 0 {
            for ch in trimmed.chars() {
                match ch {
                    '[' => attr_brackets += 1,
                    ']' => attr_brackets = attr_brackets.saturating_sub(1),
                    _ => {}
                }
            }
            continue;
        }
        if is_blank {
            continue;
        }
        let is_outer_attr = trimmed.starts_with("#[");
        let is_plain_comment = trimmed.starts_with("//") && !trimmed.starts_with("//!");
        let is_plain_block = trimmed.starts_with("/*") && !trimmed.starts_with("/*!");
        if is_outer_attr {
            for ch in trimmed.chars() {
                match ch {
                    '[' => attr_brackets += 1,
                    ']' => attr_brackets = attr_brackets.saturating_sub(1),
                    _ => {}
                }
            }
        } else if is_plain_block {
            if !trimmed.contains("*/") {
                in_block_comment = true;
            }
        } else if !is_plain_comment {
            has_stmt = true;
        }
    }
    if end > start {
        let tail = text[start..end].trim_end_matches('\n');
        if !tail.trim().is_empty() {
            items.push(tail);
        }
    }
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::line_endings::occurrences;

    const NAMESPACED: &str =
        "namespace app\nfunction f()\ndo\n  let a = 1\n\n  let b = 2\nend\nend";
    const NAMESPACED_VIEW: &str = "  function f()\n  do\n    let a = 1\n\n    let b = 2\n  end";
    const METHOD: &str =
        "def run(self):\n        text = \"\"\"\n        keep\n    \"\"\"\n        return text";

    fn edit(body: &str, shown: &str, old: &str, new: &str) -> Result<String, &'static str> {
        let [place] = &occurrences(shown, old)[..] else {
            return Err("not one place");
        };
        edit_shown(body, shown, place.clone(), new).map(|(body, _)| body)
    }

    #[test]
    fn text_copied_from_the_file_view_is_stored_without_the_views_indentation() {
        assert_eq!(
            edit(
                NAMESPACED,
                NAMESPACED_VIEW,
                "    let a = 1\n\n    let b = 2\n",
                "    let c = 3\n"
            ),
            Ok("namespace app\nfunction f()\ndo\n  let c = 3\nend\nend".to_owned())
        );
        let shown = format!("    {METHOD}");
        assert_eq!(
            edit(
                METHOD,
                &shown,
                "    def run(self):\n        text",
                "    def go(self):\n        word"
            ),
            Ok(METHOD.replace("run", "go").replacen("text", "word", 1))
        );
    }

    #[test]
    fn spaces_inside_string_literals_are_kept() {
        let shown = format!("    {METHOD}");
        let new = "    def run(self):\n        text = \"\"\"\n  two\n            twelve\n";
        assert_eq!(
            edit(
                METHOD,
                &shown,
                "    def run(self):\n        text = \"\"\"\n        keep\n",
                new
            ),
            Ok(METHOD.replace("        keep\n", "  two\n            twelve\n"))
        );
    }

    #[test]
    fn nothing_is_guessed() {
        let view = |old, new| edit(NAMESPACED, NAMESPACED_VIEW, old, new).is_err();
        // An offset the view does not have, two places, and lines `new` leaves too far left.
        assert!(view("      let a = 1\n\n      let b = 2\n", "x"));
        assert!(view("    let ", "    var "));
        assert!(view("    let a = 1\n\n    let b = 2\n", "let c = 3\n"));
        // A symbol the view shows as it is stored has no second reading.
        assert!(edit("a\nb", "a\nb", "a\nb", "x").is_err());
    }

    #[test]
    fn the_stored_lines_are_quoted() {
        assert!(may_show(NAMESPACED, "    let a = 1\r\n\r\n    let b"));
        assert!(!may_show(NAMESPACED, "let z"));
        assert_eq!(
            stored_excerpt(NAMESPACED, "      let a = 1\n\n      let b").as_deref(),
            Some("  let a = 1\n\n  let b = 2")
        );
    }

    #[test]
    fn an_import_spanning_lines_is_one_item() {
        assert_eq!(
            import_items("use a::{\n    b, c,\n};\nuse d;\nimport e\n"),
            ["use a::{\n    b, c,\n};", "use d;", "import e"]
        );
        assert!(import_items("").is_empty());
    }

    #[test]
    fn rust_import_items_attaches_outer_attrs_comments_and_gaps() {
        assert_eq!(
            rust_import_items("#[cfg(test)]\nuse std::io;\n// note\nuse std::fmt;\n"),
            ["#[cfg(test)]\nuse std::io;", "// note\nuse std::fmt;"]
        );
        assert_eq!(
            rust_import_items("use std::fmt;\n\n#[allow(unused)]\nuse crate::a;\n"),
            ["use std::fmt;", "\n\n#[allow(unused)]\nuse crate::a;"]
        );
        assert_eq!(
            rust_import_items("#![allow(dead_code)]\nuse std::io;\n"),
            ["#![allow(dead_code)]", "use std::io;"]
        );
    }
}

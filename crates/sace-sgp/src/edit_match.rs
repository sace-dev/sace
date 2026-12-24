//! Matching text copied from the file view against stored text.
//!
//! `read` can show a file as it is on disk, but a nested symbol is stored without the indentation
//! of its first line, or (inside a namespace) without the indentation of any line. When `old`
//! does not occur in the stored text, the edit is made in the symbol as the file view shows it,
//! and the indentation the view added is taken off again.

use crate::line_endings::{LineEnding, detect_line_ending, normalize_to_style};
use sace_engine::{CommitEngine, LanguageAdapter, ObjectStore, TxHandle};
use sace_model::{ProjectedContainer, Snapshot, SymbolVersion};
use std::collections::BTreeSet;

/// `stored.body` with `old` replaced by `new`, both as the file view shows the symbol.
///
/// # Errors
/// Why there is no such edit: `old` does not occur exactly once in the view, or the edited view
/// is not one the adapter would show for any stored text.
// @sace-calls shown_symbol
// @sace-calls edit_shown
pub(crate) fn replace_in_file_view(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    stored: &SymbolVersion,
    (old, new): (&str, &str),
    fallback_style: Option<LineEnding>,
) -> Result<String, &'static str> {
    const NO_VIEW: &str = "the file view of the symbol is not available";
    let container = &stored.container_id;
    let mut overlay =
        CommitEngine::tx_overlay_containers(store, tx, &BTreeSet::from([container.clone()]))
            .map_err(|_| NO_VIEW)?;
    let shown = |snapshot: &Snapshot| {
        let view = adapter.project_container(snapshot, container).ok()?;
        shown_symbol(&view, &stored.symbol_id)
    };
    let before = shown(&overlay).ok_or(NO_VIEW)?;
    let body = stored.body.replace("\r\n", "\n");
    let style = detect_line_ending(&stored.body).or(fallback_style);
    if normalize_to_style(&body, style) != stored.body {
        return Err("the symbol mixes line endings");
    }
    let (body, after) = edit_shown(&body, &before, old, new)?;
    let mut edited = stored.clone();
    edited.body = normalize_to_style(&body, style);
    edited.rehash();
    let body = edited.body.clone();
    overlay.symbols.insert(edited.symbol_id.clone(), edited);
    if shown(&overlay).as_ref() == Some(&after) {
        Ok(body)
    } else {
        Err("the edited text would not read back as written")
    }
}

/// The lines of `symbol` in the file view, with `\n` line ends and the indentation before it.
fn shown_symbol(view: &ProjectedContainer, symbol: &str) -> Option<String> {
    let (path, entry) = view.maps.iter().find_map(|(path, entries)| {
        let entry = entries
            .iter()
            .find(|entry| entry.symbol_id.as_deref() == Some(symbol))?;
        Some((path, entry))
    })?;
    let text = view.files.get(path)?;
    let before = text.get(..entry.start_byte)?;
    let indent = before.len() - before.trim_end_matches([' ', '\t']).len();
    let start = if before[..before.len() - indent].is_empty()
        || before[..before.len() - indent].ends_with('\n')
    {
        entry.start_byte - indent
    } else {
        entry.start_byte
    };
    Some(text.get(start..entry.end_byte)?.replace("\r\n", "\n"))
}

/// Replace `old` in `shown`, the file view of `body`: the new body, and the view it must give.
// @sace-calls stored_form
fn edit_shown(
    body: &str,
    shown: &str,
    old: &str,
    new: &str,
) -> Result<(String, String), &'static str> {
    let (old, new) = (old.replace("\r\n", "\n"), new.replace("\r\n", "\n"));
    let indent = &shown[..shown.len() - shown.trim_start_matches([' ', '\t']).len()];
    let form = [Form::FirstLine, Form::EveryLine, Form::Wrapped]
        .into_iter()
        .find(|form| stored_form(*form, body, shown, indent).as_deref() == Some(body))
        .filter(|_| !indent.is_empty())
        .ok_or("the file view shows the symbol as it is stored")?;
    let start = shown
        .find(&old)
        .ok_or("`old` is not in the file view of it either")?;
    let next = start + old.chars().next().map_or(1, char::len_utf8);
    if shown.get(next..).is_some_and(|rest| rest.contains(&old)) {
        return Err("`old` occurs more than once in the file view of it");
    }
    let after = [&shown[..start], &new, &shown[start + old.len()..]].concat();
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
/// edit itself goes by [`replace_in_file_view`].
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

#[cfg(test)]
mod tests {
    use super::*;

    const NAMESPACED: &str =
        "namespace app\nfunction f()\ndo\n  let a = 1\n\n  let b = 2\nend\nend";
    const NAMESPACED_VIEW: &str = "  function f()\n  do\n    let a = 1\n\n    let b = 2\n  end";
    const METHOD: &str =
        "def run(self):\n        text = \"\"\"\n        keep\n    \"\"\"\n        return text";

    fn edit(body: &str, shown: &str, old: &str, new: &str) -> Result<String, &'static str> {
        edit_shown(body, shown, old, new).map(|(body, _)| body)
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
        assert!(edit("a\nb", "a\nb", "  a\n  b", "x").is_err());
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
}

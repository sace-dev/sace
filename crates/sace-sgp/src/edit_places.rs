//! The one place an edit may change.
//!
//! A nested symbol is stored with less indentation than its file shows, so text copied from one
//! place in the file can equal the stored text of another. Such an edit is refused: it is made
//! only where the stored text and the file view point to the same place.

use sace_engine::{CommitEngine, LanguageAdapter, ObjectStore, TxHandle};
use sace_model::{Snapshot, SymbolId, SymbolMapEntry, SymbolVersion};
use std::collections::BTreeSet;
use std::ops::Range;

/// The most places an error lists.
const MAX_PLACES: usize = 5;

/// Check that `old` has one place: where the stored text of `stored` has it is also the only
/// place where the file view has it, if the view has it at all. The view is the whole file for
/// `whole_file`, an edit that names only the file, and otherwise the symbol.
///
/// `Ok` leaves the rest to the edit itself: no match, several in the stored text, or no view.
///
/// # Errors
/// The places, with their lines, when they differ.
// @sace-calls lf
// @sace-calls positions
pub(crate) fn require_one_place(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    stored: &SymbolVersion,
    old: &str,
    whole_file: bool,
) -> Result<(), String> {
    let (body, old) = (lf(&stored.body), lf(old));
    let hits = positions(&body, &old);
    // The view only adds indentation, so without any in `old` the symbol has no second reading.
    let indented = old.split('\n').any(|line| line.starts_with([' ', '\t']));
    if old.is_empty() || hits.len() > 1 || !(whole_file || indented && hits.len() == 1) {
        return Ok(());
    }
    let container = &stored.container_id;
    let Ok(overlay) =
        CommitEngine::tx_overlay_containers(store, tx, &BTreeSet::from([container.clone()]))
    else {
        return Ok(());
    };
    // @sace-calls of
    let Some(view) = FileView::of(adapter, &overlay, stored) else {
        return Ok(());
    };
    let mut shown = positions(&view.text, &old);
    if !whole_file {
        shown.retain(|at| view.own.start <= *at && at + old.len() <= view.own.end);
    }
    // @sace-calls place_of
    // @sace-calls owner
    let hit = hits.first().map(|at| (*at, view.place_of(&body, *at)));
    let agrees = match (hit, shown.as_slice()) {
        (_, []) | (None, [_]) => true,
        (Some((_, Some(place))), [only]) => place == *only,
        (Some((_, None)), [only]) => view.owner(*only) == Some(&stored.symbol_id),
        _ => false,
    };
    if agrees {
        return Ok(());
    }
    // @sace-calls refusal
    let mut message = view.refusal(&overlay, &body, old.len(), hit, &shown);
    if whole_file {
        message.push_str(", or name the symbol by its handle or selector instead of the file");
    }
    Err(message)
}

/// `text` with `\n` line ends.
fn lf(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// Where `old` starts in `text`, overlapping matches included; at most one more than an error
/// lists.
fn positions(text: &str, old: &str) -> Vec<usize> {
    let step = old.chars().next().map_or(1, char::len_utf8);
    let mut found = Vec::new();
    let mut from = 0;
    while found.len() <= MAX_PLACES
        && let Some(at) = text.get(from..).and_then(|rest| rest.find(old))
    {
        found.push(from + at);
        from += at + step;
    }
    found
}

/// A file as `read` shows it, with `\n` line ends.
struct FileView {
    path: String,
    text: String,
    symbols: Vec<(Range<usize>, SymbolId)>,
    /// The lines of the edited symbol.
    own: Range<usize>,
}

impl FileView {
    /// The file that shows `stored`.
    // @sace-calls lines_of
    fn of(
        adapter: &dyn LanguageAdapter,
        overlay: &Snapshot,
        stored: &SymbolVersion,
    ) -> Option<Self> {
        let view = adapter
            .project_container(overlay, &stored.container_id)
            .ok()?;
        let is_own = |entry: &SymbolMapEntry| entry.symbol_id.as_ref() == Some(&stored.symbol_id);
        let (path, entries) = view
            .maps
            .iter()
            .find(|(_, entries)| entries.iter().any(is_own))?;
        let raw = view.files.get(path)?;
        let own = lines_of(raw, entries.iter().find(|entry| is_own(entry))?)?;
        let symbols = entries
            .iter()
            .filter_map(|entry| Some((lines_of(raw, entry)?, entry.symbol_id.clone()?)))
            .collect();
        Some(Self {
            path: path.clone(),
            text: lf(raw),
            symbols,
            own,
        })
    }

    /// Where the view shows byte `at` of `body`, the stored text of its own symbol: every line
    /// is the stored one behind some indentation, and a namespace header can stand further up.
    // @sace-calls shows
    fn place_of(&self, body: &str, at: usize) -> Option<usize> {
        let own = self.text.get(self.own.clone())?.trim_end();
        let shown: Vec<&str> = own.split('\n').collect();
        let lines: Vec<&str> = body.split('\n').collect();
        let header = (0..=1).find(|header| {
            lines.len() >= shown.len() + header
                && shown
                    .iter()
                    .zip(&lines[*header..])
                    .all(|(shown, line)| shows(shown, line))
        })?;
        let before = body.get(..at)?;
        let line = before.matches('\n').count();
        let column = at - before.rfind('\n').map_or(0, |end| end + 1);
        let from_end = lines.get(line)?.trim_end().len().checked_sub(column)?;
        let (start, text) = if line < header {
            let above = self.text.get(..self.own.start)?;
            let mut start = above.len();
            above.split_inclusive('\n').rev().find_map(|text| {
                start -= text.len();
                (text.trim() == lines[0].trim()).then_some((start, text))
            })?
        } else {
            let index = line - header;
            let above: usize = shown.iter().take(index).map(|text| text.len() + 1).sum();
            (self.own.start + above, *shown.get(index)?)
        };
        Some(start + text.trim_end().len().checked_sub(from_end)?)
    }

    /// The innermost symbol whose lines contain `at`.
    fn owner(&self, at: usize) -> Option<&SymbolId> {
        self.symbols
            .iter()
            .filter(|(lines, _)| lines.contains(&at))
            .min_by_key(|(lines, _)| lines.len())
            .map(|(_, id)| id)
    }

    /// The error that shows every place of the `len` bytes: `hit` in the stored `body` with its
    /// place in the view, and those `shown` in the view.
    // @sace-calls owner
    // @sace-calls lines_around
    fn refusal(
        &self,
        overlay: &Snapshot,
        body: &str,
        len: usize,
        hit: Option<(usize, Option<usize>)>,
        shown: &[usize],
    ) -> String {
        let place = |at: usize, reading: &str| {
            let owner = self.owner(at).map_or_else(
                || "outside every symbol".to_owned(),
                |id| {
                    let symbol = overlay.symbols.get(id);
                    format!("in `{}`", symbol.map_or(id, |symbol| &symbol.display_name))
                },
            );
            format!(
                "\n{}:{}, {owner} ({reading} has it):\n{}",
                self.path,
                self.text[..at].matches('\n').count() + 1,
                lines_around(&self.text, at, len)
            )
        };
        let mut message = format!(
            "`old` fits more than one place in {}, so nothing was changed:",
            self.path
        );
        let stored_place = hit.and_then(|(_, place)| place);
        match hit {
            Some((_, Some(at))) => message.push_str(&place(at, "its stored text")),
            Some((at, None)) => {
                message.push_str("\nthe stored text of the symbol:\n");
                message.push_str(&lines_around(body, at, len));
            }
            None => {}
        }
        for at in shown
            .iter()
            .filter(|at| Some(**at) != stored_place)
            .take(MAX_PLACES)
        {
            message.push_str(&place(*at, "the file view"));
        }
        message.push_str("\nAdd surrounding lines to `old` until it fits one place");
        message
    }
}

/// The lines of `entry` in `lf(raw)`, from the start of the first one if only spaces precede it.
fn lines_of(raw: &str, entry: &SymbolMapEntry) -> Option<Range<usize>> {
    let before = lf(raw.get(..entry.start_byte)?);
    let end = lf(raw.get(..entry.end_byte)?).len();
    let line = before.rfind('\n').map_or(0, |at| at + 1);
    let indented = before[line..].trim().is_empty();
    Some(if indented { line } else { before.len() }..end)
}

/// Whether `shown` is the stored `line` behind some indentation.
fn shows(shown: &str, line: &str) -> bool {
    shown
        .trim_end()
        .strip_suffix(line.trim_end())
        .is_some_and(|indent| indent.trim().is_empty())
}

/// The whole lines of `text` that contain the `len` bytes from `at`, cut after a while.
fn lines_around(text: &str, at: usize, len: usize) -> String {
    const MAX_CHARS: usize = 400;
    let start = text[..at].rfind('\n').map_or(0, |end| end + 1);
    let end = text
        .get(at..at + len)
        .map_or(at, |old| at + old.trim_end_matches('\n').len());
    let end = text[end..].find('\n').map_or(text.len(), |rest| end + rest);
    let lines = &text[start..end];
    match lines.char_indices().nth(MAX_CHARS) {
        Some((cut, _)) => format!("{}…", &lines[..cut]),
        None => lines.to_owned(),
    }
}

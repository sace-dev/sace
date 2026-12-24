//! The one place an edit may change.
//!
//! A nested symbol is stored with less indentation than its file shows, so text copied from one
//! place in the file can equal the stored text of another. [`edited_body`] looks for `old` in
//! both, refuses it unless they point to one place, and replaces exactly that place. It finds
//! places only with [`occurrences`], and nothing searches for `old` again after that.

use crate::edit_match::{edit_shown, stored_excerpt};
use crate::line_endings::{
    LineEnding, detect_line_ending, normalize_to_style, occurrences, replace_at,
};
use crate::member_places::Parted;
use sace_engine::{CommitEngine, LanguageAdapter, ObjectStore, TxHandle};
use sace_model::{ContainerId, Snapshot, SymbolId, SymbolMapEntry, SymbolVersion};
use std::collections::BTreeSet;
use std::ops::Range;

/// The stored text of `stored` with `old` replaced by `new` in its one place. For `whole_file`,
/// an edit that names only the file, `old` must appear in the file view as written (if stored text
/// also has it, both must agree on that one place). For a named symbol, if the file view does not
/// have `old`, a single match in the stored text is accepted when the edit changes only that
/// symbol's lines and changes the file view. If the stored text does not have `old`, it is the
/// only place in the view, and the indentation the view adds is taken off again.
///
/// # Errors
/// The places, with their lines, when there are several; and why there is none.
// @sace-calls occurrences
// @sace-calls replace_at
// @sace-calls several
// @sace-calls of
// @sace-calls shown_places
// @sace-calls same_line
// @sace-calls reads_as
// @sace-calls keeps_the_rest
// @sace-calls drops_the_end
// @sace-calls edited_in_view
// @sace-calls refusal
// @sace-calls unmatched
// @sace-calls check_one_place
pub(crate) fn edited_body(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    stored: &SymbolVersion,
    (old, new): (&str, &str),
    whole_file: bool,
    fallback_style: Option<LineEnding>,
) -> Result<String, String> {
    let hits = occurrences(&stored.body, old);
    // The view only adds indentation, so a part of a line reads the same in both.
    let indented = old.starts_with([' ', '\t']) || old.contains('\n') || new.contains('\n');
    if let ([hit], false) = (&hits[..], whole_file || indented) {
        return Ok(replace_at(&stored.body, hit.clone(), new, fallback_style));
    }
    let container = &stored.container_id;
    let overlay =
        CommitEngine::tx_overlay_containers(store, tx, &BTreeSet::from([container.clone()])).ok();
    let view = overlay
        .as_ref()
        .and_then(|overlay| Some((overlay, FileView::of(adapter, overlay, stored)?)));
    let Some((overlay, view)) = view else {
        return match &hits[..] {
            [] => Err(unmatched(stored, old, NO_VIEW)),
            [hit] => {
                if whole_file {
                    check_one_place(store, adapter, tx, container, old)?;
                }
                Ok(replace_at(&stored.body, hit.clone(), new, fallback_style))
            }
            _ => Err(several(stored, hits.len())),
        };
    };
    let shown = view.shown_places(old, whole_file);
    let edited = match (&hits[..], &shown[..]) {
        ([hit], []) => {
            if whole_file {
                return Err(unmatched(
                    stored,
                    old,
                    "`old` is not in the file view as written",
                ));
            }
            let edited = replace_at(&stored.body, hit.clone(), new, fallback_style);
            let Some(after) = FileView::after(adapter, overlay, stored, &edited) else {
                return Err(unmatched(stored, old, NO_VIEW));
            };
            if after.text[..after.own.start] != view.text[..view.own.start]
                || after.text[after.own.end..] != view.text[view.own.end..]
            {
                return Err(unmatched(stored, old, NOT_ONLY_ITS_OWN));
            }
            if edited != stored.body && after.text == view.text {
                return Err(unmatched(
                    stored,
                    old,
                    "the edit would not change the file view",
                ));
            }
            Some(edited)
        }
        ([hit], [at]) => {
            let edited = replace_at(&stored.body, hit.clone(), new, fallback_style);
            // @sace-calls shown_at
            if let Some(parted) = Parted::of(adapter, overlay, stored) {
                (parted.shown_at(hit.start) == Some(at.start)).then_some(edited)
            } else if view.reads_as(adapter, overlay, stored, &edited, (at, new)) {
                Some(edited)
            } else if whole_file {
                // The stored text of the lines that `new` adds can have other indentation.
                view.edited_in_view(adapter, overlay, stored, at, new, fallback_style)
                    .ok()
            } else {
                // The text of a named symbol can be written as it is stored.
                (view.same_line(stored, hit, at)
                    && view.keeps_the_rest(adapter, overlay, stored, &edited)
                    && !view.drops_the_end(adapter, overlay, stored, &edited, (at, new)))
                .then_some(edited)
            }
        }
        ([], []) => {
            return Err(unmatched(
                stored,
                old,
                "`old` is not in the file view of it either",
            ));
        }
        ([], [at]) => {
            let edited = view.edited_in_view(adapter, overlay, stored, at, new, fallback_style);
            return edited.map_err(|reason| unmatched(stored, old, reason));
        }
        _ => None,
    };
    edited.ok_or_else(|| {
        let mut message = view.refusal(overlay, &stored.body, &hits, &shown);
        if whole_file {
            message.push_str(", or name the symbol by its handle or selector instead of the file");
        }
        message
    })
}

/// Refuse an edit that names only the file when the view of `container` has `old` in several
/// places, whatever they belong to.
///
/// # Errors
/// The places, with their lines.
// @sace-calls lines_around
pub(crate) fn check_one_place(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    container: &ContainerId,
    old: &str,
) -> Result<(), String> {
    let ids = BTreeSet::from([container.clone()]);
    let overlay =
        CommitEngine::tx_overlay_containers(store, tx, &ids).map_err(|e| e.to_string())?;
    let view = adapter.project_container(&overlay, container)?;
    let places: Vec<(&String, String, Range<usize>)> = view
        .files
        .iter()
        .flat_map(|(path, text)| {
            let text = lf(text);
            let places = occurrences(&text, old);
            places.into_iter().map(move |at| (path, text.clone(), at))
        })
        .collect();
    let [(path, ..), _, ..] = &places[..] else {
        return Ok(());
    };
    let mut message = format!("`old` fits more than one place in {path}, so nothing was changed:");
    for (path, text, at) in places.iter().take(MAX_LISTED) {
        let line = text[..at.start].matches('\n').count() + 1;
        message.extend([format!("\n{path}:{line}:\n"), lines_around(text, at)]);
    }
    message.push_str("\nAdd surrounding lines to `old` until it fits one place");
    Err(message)
}

/// Verify that replacing `old` with `new` via updated `imports` produces the exact requested
/// file projection when the adapter projects `external_imports`, and refuses ambiguous or
/// mismatched header edits instead of silently reordering or moving attributes/comments.
///
/// # Errors
/// Multi-place refusal if `old` fits several places, or exact-edit refusal if the projected
/// file would differ from replacing `old` with `new` in place.
// @sace-calls lines_around
pub(crate) fn check_import_edit(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    container: &ContainerId,
    imports: &[String],
    old: &str,
    new: &str,
) -> Result<(), String> {
    let ids = BTreeSet::from([container.clone()]);
    let overlay =
        CommitEngine::tx_overlay_containers(store, tx, &ids).map_err(|e| e.to_string())?;
    let before = adapter.project_container(&overlay, container)?;
    let places: Vec<(&String, String, Range<usize>)> = before
        .files
        .iter()
        .flat_map(|(path, text)| {
            let text = lf(text);
            let places = occurrences(&text, old);
            places.into_iter().map(move |at| (path, text.clone(), at))
        })
        .collect();
    if places.len() > 1 {
        let path = places[0].0;
        let mut message =
            format!("`old` fits more than one place in {path}, so nothing was changed:");
        for (path, text, at) in places.iter().take(MAX_LISTED) {
            let line = text[..at.start].matches('\n').count() + 1;
            message.extend([format!("\n{path}:{line}:\n"), lines_around(text, at)]);
        }
        message.push_str("\nAdd surrounding lines to `old` until it fits one place");
        return Err(message);
    }
    let mut after_overlay = overlay.clone();
    if let Some(ctr) = after_overlay.containers.get_mut(container) {
        ctr.external_imports = imports.to_vec();
        ctr.rehash();
    }
    let after = adapter.project_container(&after_overlay, container)?;
    match places.as_slice() {
        [(path, before_lf, at)] => {
            let wanted = [&before_lf[..at.start], &lf(new), &before_lf[at.end..]].concat();
            let shown = after.files.get(*path).map(|text| lf(text));
            if shown.as_deref() != Some(wanted.as_str()) {
                return Err(format!(
                    "cannot apply exact header edit in `{path}`: the projected file would not match the requested text; use `write_file` instead"
                ));
            }
            Ok(())
        }
        [] => {
            let path = overlay
                .containers
                .get(container)
                .map_or(container.as_str(), |ctr| ctr.path_meta.as_str());
            let imports_projected = after.files != before.files
                || overlay.containers.get(container).is_some_and(|ctr| {
                    ctr.external_imports.iter().any(|line| {
                        let trimmed = line.trim();
                        !trimmed.is_empty()
                            && before.files.values().any(|text| lf(text).contains(trimmed))
                    })
                });
            if imports_projected {
                return Err(format!(
                    "cannot apply exact header edit in `{path}`: `old` does not appear in the projected file; use `write_file` instead"
                ));
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

const NOT_ONLY_ITS_OWN: &str =
    "the stored text has it where the file view shows lines of other symbols too";

const NO_VIEW: &str = "the file view of the symbol is not available";

/// The error for `count` places in the stored text, when there is no view to show them in.
fn several(stored: &SymbolVersion, count: usize) -> String {
    format!(
        "`old` fits more than one place in the stored text of `{}` ({count} found), so nothing was changed; add surrounding lines to `old` until it fits one place",
        stored.symbol_id
    )
}

/// Why `old` was not replaced in `stored`, with the stored lines it resembles.
// @sace-calls stored_excerpt
fn unmatched(stored: &SymbolVersion, old: &str, reason: &str) -> String {
    let next = stored_excerpt(&stored.body, old).map_or_else(
        || "re-read the symbol (an earlier edit may have changed it) and copy `old` from it".into(),
        |lines| format!("copy `old` from the stored text, which there is:\n{lines}"),
    );
    format!(
        "replace_in_symbol requires exactly 1 match for `old` inside `{}`, found 0 ({reason}); {next}",
        stored.symbol_id
    )
}

/// `text` with `\n` line ends.
fn lf(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// The most places an error lists for each reading.
const MAX_LISTED: usize = 5;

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

    /// Where the view has `old`: anywhere for `whole_file`, otherwise in the lines of the symbol.
    fn shown_places(&self, old: &str, whole_file: bool) -> Vec<Range<usize>> {
        if whole_file {
            return occurrences(&self.text, old);
        }
        occurrences(&self.text[self.own.clone()], old)
            .into_iter()
            .map(|at| self.own.start + at.start..self.own.start + at.end)
            .collect()
    }

    /// Whether `hit` in the stored text is on the line of `at` in the view.
    // @sace-calls place_of
    fn same_line(&self, stored: &SymbolVersion, hit: &Range<usize>, at: &Range<usize>) -> bool {
        let before = lf(&stored.body[..hit.start]).len();
        self.place_of(&lf(&stored.body), before) == Some(at.start)
    }

    /// The view of the file after its symbol is stored as `body`.
    // @sace-calls with_body
    // @sace-calls of
    fn after(
        adapter: &dyn LanguageAdapter,
        overlay: &Snapshot,
        stored: &SymbolVersion,
        body: &str,
    ) -> Option<Self> {
        let (overlay, edited) = with_body(overlay, stored, body.to_owned());
        Self::of(adapter, &overlay, &edited)
    }

    /// Whether the file with the stored text `body` reads exactly as this one with `new` at `at`.
    // @sace-calls after
    fn reads_as(
        &self,
        adapter: &dyn LanguageAdapter,
        overlay: &Snapshot,
        stored: &SymbolVersion,
        body: &str,
        (at, new): (&Range<usize>, &str),
    ) -> bool {
        let wanted = [&self.text[..at.start], &lf(new), &self.text[at.end..]].concat();
        Self::after(adapter, overlay, stored, body).is_some_and(|after| after.text == wanted)
    }

    /// Whether the view does not show blank lines that `new` at `at` puts at the end of the file.
    // @sace-calls after
    fn drops_the_end(
        &self,
        adapter: &dyn LanguageAdapter,
        overlay: &Snapshot,
        stored: &SymbolVersion,
        body: &str,
        (at, new): (&Range<usize>, &str),
    ) -> bool {
        let wanted = [&self.text[..at.start], &lf(new), &self.text[at.end..]].concat();
        Self::after(adapter, overlay, stored, body)
            .is_some_and(|after| after.text != wanted && after.text.trim_end() == wanted.trim_end())
    }

    /// Whether the file with the stored text `body` differs from this one only in the lines of
    /// the symbol: the headers above it, for instance, belong to other symbols too.
    // @sace-calls after
    fn keeps_the_rest(
        &self,
        adapter: &dyn LanguageAdapter,
        overlay: &Snapshot,
        stored: &SymbolVersion,
        body: &str,
    ) -> bool {
        Self::after(adapter, overlay, stored, body).is_some_and(|after| {
            after.text[..after.own.start] == self.text[..self.own.start]
                && after.text[after.own.end..] == self.text[self.own.end..]
        })
    }

    /// The stored text that the view shows with `new` at `at`.
    // @sace-calls edit_shown
    // @sace-calls after
    // @sace-calls reads_as
    fn edited_in_view(
        &self,
        adapter: &dyn LanguageAdapter,
        overlay: &Snapshot,
        stored: &SymbolVersion,
        at: &Range<usize>,
        new: &str,
        fallback_style: Option<LineEnding>,
    ) -> Result<String, &'static str> {
        if at.start < self.own.start || at.end > self.own.end {
            return Err("the file view has it outside the lines of the symbol");
        }
        let body = lf(&stored.body);
        let style = detect_line_ending(&stored.body).or(fallback_style);
        if normalize_to_style(&body, style) != stored.body {
            return Err("the symbol mixes line endings");
        }
        let place = at.start - self.own.start..at.end - self.own.start;
        let (body, wanted) = edit_shown(&body, &self.text[self.own.clone()], place, &lf(new))?;
        let body = normalize_to_style(&body, style);
        let after = Self::after(adapter, overlay, stored, &body);
        let reads = after.is_some_and(|after| after.text[after.own.clone()] == wanted)
            && self.reads_as(adapter, overlay, stored, &body, (at, new));
        reads
            .then_some(body)
            .ok_or("the edited text would not read back as written")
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

    /// The error that lists every place: `hits` in the stored `body`, and `shown` in the view.
    // @sace-calls owner
    // @sace-calls place_of
    // @sace-calls lines_around
    fn refusal(
        &self,
        overlay: &Snapshot,
        body: &str,
        hits: &[Range<usize>],
        shown: &[Range<usize>],
    ) -> String {
        let mut message = format!(
            "`old` fits more than one place in {}, so nothing was changed:",
            self.path
        );
        let place = |at: &Range<usize>, reading: &str| {
            let owner = self.owner(at.start).map_or_else(
                || "outside every symbol".to_owned(),
                |id| {
                    let symbol = overlay.symbols.get(id);
                    format!("in `{}`", symbol.map_or(id, |symbol| &symbol.display_name))
                },
            );
            let line = self.text[..at.start].matches('\n').count() + 1;
            let lines = lines_around(&self.text, at);
            format!(
                "\n{}:{line}, {owner} ({reading} has it):\n{lines}",
                self.path
            )
        };
        let body_lf = lf(body);
        let mut listed = Vec::new();
        let mut unplaced = Vec::new();
        for hit in hits.iter().take(MAX_LISTED) {
            let start = lf(&body[..hit.start]).len();
            let end = start + lf(&body[hit.clone()]).len();
            if let Some(at) = self.place_of(&body_lf, start) {
                message.push_str(&place(&(at..at + end - start), "its stored text"));
                listed.push(at);
            } else {
                unplaced.push(lines_around(&body_lf, &(start..end)));
            }
        }
        for at in shown
            .iter()
            .filter(|at| !listed.contains(&at.start))
            .take(MAX_LISTED)
        {
            message.push_str(&place(at, "the file view"));
        }
        for lines in unplaced {
            message.push_str("\nthe stored text of the symbol:\n");
            message.push_str(&lines);
        }
        message.push_str("\nAdd surrounding lines to `old` until it fits one place");
        message
    }
}

/// `stored` with the stored text `body`, and `overlay` with that version of it.
fn with_body(
    overlay: &Snapshot,
    stored: &SymbolVersion,
    body: String,
) -> (Snapshot, SymbolVersion) {
    let mut edited = stored.clone();
    edited.body = body;
    edited.rehash();
    let mut overlay = overlay.clone();
    overlay
        .symbols
        .insert(edited.symbol_id.clone(), edited.clone());
    (overlay, edited)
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

/// The whole lines of `text` that contain `place`, cut after a while.
fn lines_around(text: &str, place: &Range<usize>) -> String {
    const MAX_CHARS: usize = 400;
    let start = text[..place.start].rfind('\n').map_or(0, |end| end + 1);
    let end = text.get(place.clone()).map_or(place.start, |old| {
        place.start + old.trim_end_matches('\n').len()
    });
    let end = text[end..].find('\n').map_or(text.len(), |rest| end + rest);
    let lines = &text[start..end];
    match lines.char_indices().nth(MAX_CHARS) {
        Some((cut, _)) => format!("{}…", &lines[..cut]),
        None => lines.to_owned(),
    }
}

//! Keeping the members of a symbol in place when its own text changes.
//!
//! The methods of a class are stored as symbols of their own, and the class keeps the text around
//! them. Where a method goes back is counted in lines of that text, so a line that is added to it
//! can move methods the edit never named. [`placement`] compares the file view after an edit with
//! the view before it: every member must still stand between the same lines of the class. If one
//! does not, the file is staged as the edit makes it read, and the adapter finds the new places.

use crate::SgpServer;
use crate::line_endings::{LineEnding, detect_line_ending};
use sace_engine::merge3::lcs_matching;
use sace_engine::{CommitEngine, LanguageAdapter, ObjectStore};
use sace_model::{Contract, Diagnostic, Snapshot, SymbolId, SymbolVersion};
use serde_json::Value;
use std::collections::BTreeSet;
use std::ops::RangeInclusive;

/// The bytes `at..at + old` of a stored text, replaced by `new` bytes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Hit {
    pub(crate) at: usize,
    pub(crate) old: usize,
    pub(crate) new: usize,
}

/// How the edited text of a symbol is staged.
#[derive(Debug, PartialEq, Eq)]
enum Placement {
    /// As it is: its members stay where they are.
    Kept,
    /// As the whole file `path`, which must read `text`, but for the blank lines `hidden` at its
    /// end (see [`same_file`]).
    File {
        path: String,
        text: String,
        hidden: String,
    },
}

/// The file view of a symbol whose text is cut by its members.
pub(crate) struct Parted {
    path: String,
    /// The stored text.
    body: String,
    /// The file above the symbol and below it.
    around: (String, String),
    /// What stands at each of `cuts`: one or more members, with the space between them.
    members: Vec<String>,
    /// Where the members cut the stored text.
    cuts: Vec<usize>,
}

impl Parted {
    /// `None` when no member cuts `symbol`, or the view does not show its text as it is stored.
    pub(crate) fn of(
        adapter: &dyn LanguageAdapter,
        overlay: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Option<Self> {
        let view = adapter
            .project_container(overlay, &symbol.container_id)
            .ok()?;
        let id = Some(&symbol.symbol_id);
        let (path, entries) = view
            .maps
            .iter()
            .find(|(_, entries)| entries.iter().any(|entry| entry.symbol_id.as_ref() == id))?;
        let text = view.files.get(path)?;
        let mut parts = entries
            .iter()
            .filter(|entry| entry.symbol_id.as_ref() == id);
        let first = parts.next()?;
        let (start, mut end) = (first.start_byte, first.end_byte);
        let mut rest = symbol.body.strip_prefix(text.get(start..end)?)?;
        let (mut members, mut cuts) = (Vec::new(), Vec::new());
        for part in parts {
            if part.start_byte > end {
                members.push(text.get(end..part.start_byte)?.to_owned());
                cuts.push(symbol.body.len() - rest.len());
            }
            rest = rest.strip_prefix(text.get(part.start_byte..part.end_byte)?)?;
            end = part.end_byte;
        }
        // The view can drop blank lines at the end of the file.
        if cuts.is_empty() || !rest.trim().is_empty() {
            return None;
        }
        Some(Self {
            path: path.clone(),
            body: symbol.body.clone(),
            around: (text.get(..start)?.to_owned(), text.get(end..)?.to_owned()),
            members,
            cuts,
        })
    }

    /// The file with `body` as the text of the symbol and the members at `cuts` of it.
    fn text(&self, body: &str, cuts: &[usize]) -> Option<String> {
        let mut text = self.around.0.clone();
        let mut from = 0;
        for (members, cut) in self.members.iter().zip(cuts) {
            text.push_str(body.get(from..*cut)?);
            text.push_str(members);
            from = *cut;
        }
        text.push_str(body.get(from..)?);
        text.push_str(&self.around.1);
        Some(text)
    }

    /// As [`Self::text`], for a `body` that was written without a view of the members: those that
    /// have whole lines of the file keep them.
    // @sace-calls detect_line_ending
    fn text_with_lines(&self, body: &str, cuts: &[usize]) -> Option<String> {
        let eol = match detect_line_ending(body) {
            Some(LineEnding::Crlf) => "\r\n",
            _ => "\n",
        };
        let ends_line = |text: &str| text.is_empty() || text.ends_with('\n');
        let starts_line = |text: &str| text.is_empty() || text.starts_with(['\n', '\r']);
        let mut wanted = self.around.0.clone();
        let mut from = 0;
        for ((members, cut), old) in self.members.iter().zip(cuts).zip(&self.cuts) {
            wanted.push_str(body.get(from..*cut)?);
            if ends_line(self.body.get(..*old)?) && !ends_line(&wanted) {
                wanted.push_str(eol);
            }
            wanted.push_str(members);
            if starts_line(self.body.get(*old..)?) && !starts_line(body.get(*cut..)?) {
                wanted.push_str(eol);
            }
            from = *cut;
        }
        wanted.push_str(body.get(from..)?);
        wanted.push_str(&self.around.1);
        Some(wanted)
    }

    /// Where the view, with `\n` line ends, shows byte `at` of the stored text.
    pub(crate) fn shown_at(&self, at: usize) -> Option<usize> {
        let members = self.members.iter().zip(&self.cuts);
        let above = members.take_while(|(_, cut)| **cut <= at);
        let lf = |text: &str| text.len() - text.matches("\r\n").count();
        let own = lf(&self.around.0) + lf(self.body.get(..at)?);
        Some(own + above.map(|(members, _)| lf(members)).sum::<usize>())
    }

    /// Where the cuts belong after `hit`, if it lies between two of them: those above it stay,
    /// those below it move along.
    fn moved(&self, hit: Hit) -> Option<Vec<usize>> {
        let end = hit.at + hit.old;
        self.cuts
            .iter()
            .map(|cut| {
                if *cut <= hit.at {
                    Some(*cut)
                } else {
                    (*cut >= end).then(|| cut - hit.old + hit.new)
                }
            })
            .collect()
    }
}

/// Where byte `at` of `old` can be in `new`: at one place if the text around it is unchanged, and
/// otherwise anywhere in the changed text. `matched` pairs the lines of both.
fn places(old: &str, new: &str, matched: &[Option<usize>], at: usize) -> RangeInclusive<usize> {
    fn starts(text: &str) -> Vec<usize> {
        let ends = text.split_inclusive('\n').scan(0, |end, line| {
            *end += line.len();
            Some(*end)
        });
        std::iter::once(0).chain(ends).collect()
    }
    let (old_starts, new_starts) = (starts(old), starts(new));
    // The changed lines around `at`: from the end of the last unchanged line above it to the
    // start of the first one below it.
    let mut from = (0, 0);
    let mut to = (old.len(), new.len());
    for (line, other) in matched.iter().enumerate() {
        let Some(other) = other else { continue };
        let (start, end) = (old_starts[line], old_starts[line + 1]);
        if end <= at {
            from = (end, new_starts[other + 1]);
        } else if start >= at {
            to = (start, new_starts[*other]);
            break;
        } else {
            let place = new_starts[*other] + at - start;
            return place..=place;
        }
    }
    let (before, after) = (&old[from.0..to.0], &new[from.1..to.1]);
    let shortest = before.len().min(after.len());
    let equal = |pairs: &mut dyn Iterator<Item = (char, char)>| -> usize {
        let same = pairs.take_while(|(a, b)| a == b);
        same.map(|(a, _)| a.len_utf8()).sum()
    };
    let head = equal(&mut before.chars().zip(after.chars()));
    let tail = equal(&mut before.chars().rev().zip(after.chars().rev())).min(shortest - head);
    if at < from.0 + head {
        let place = from.1 + at - from.0;
        place..=place
    } else if at > to.0 - tail {
        let place = to.1 - (to.0 - at);
        place..=place
    } else {
        from.1 + head..=to.1 - tail
    }
}

/// The blank lines at the end of `text`, and the end of the line above them.
fn end_of(text: &str) -> &str {
    text.get(text.trim_end().len()..).unwrap_or_default()
}

/// Whether the view `shown` is the file `wanted`. A view can drop blank lines at the end, and then
/// it may only have dropped `hidden`, those that it dropped before the edit as well: otherwise the
/// edit changed them, and nothing would show that they are lost.
fn same_file(shown: &str, wanted: &str, hidden: &str) -> bool {
    shown == wanted || shown.trim_end() == wanted.trim_end() && end_of(wanted) == hidden
}

/// How to stage `edited`, which is `stored` with another text: changed at `hit`, or anywhere.
///
/// # Errors
/// When the edit rewrote the text around a member, so that nothing tells where it belongs.
// @sace-calls of
// @sace-calls moved
// @sace-calls text
// @sace-calls text_with_lines
// @sace-calls places
fn placement(
    adapter: &dyn LanguageAdapter,
    overlay: &Snapshot,
    stored: &SymbolVersion,
    edited: &SymbolVersion,
    hit: Option<Hit>,
) -> Result<Placement, String> {
    let has_members = overlay
        .symbols
        .values()
        .any(|sv| sv.alive && sv.parent_id.as_ref() == Some(&stored.symbol_id));
    if !has_members || stored.body == edited.body {
        return Ok(Placement::Kept);
    }
    let mut before = overlay.clone();
    before
        .symbols
        .insert(stored.symbol_id.clone(), stored.clone());
    let Some(parted) = Parted::of(adapter, &before, stored) else {
        return Ok(Placement::Kept);
    };
    // The file as its symbols have it, with the blank lines at the end that the view drops.
    let raw = parted.text(&stored.body, &parted.cuts).unwrap_or_default();
    let hidden = end_of(&raw);
    let mut after = before;
    after
        .symbols
        .insert(edited.symbol_id.clone(), edited.clone());
    let shown = adapter
        .project_container(&after, &edited.container_id)
        .ok()
        .and_then(|mut view| view.files.remove(&parted.path));
    if let Some(cuts) = hit.and_then(|hit| parted.moved(hit)) {
        return Ok(parted
            .text(&edited.body, &cuts)
            .filter(|wanted| !shown.is_some_and(|shown| same_file(&shown, wanted, hidden)))
            .map_or(Placement::Kept, |text| Placement::File {
                hidden: hidden.to_owned(),
                path: parted.path,
                text,
            }));
    }
    let lines =
        |text: &str| -> Vec<String> { text.split_inclusive('\n').map(str::to_owned).collect() };
    let (old, new) = (lines(&stored.body), lines(&edited.body));
    let matched = lcs_matching(&old, &new).unwrap_or_else(|| vec![None; old.len()]);
    let allowed: Vec<_> = parted
        .cuts
        .iter()
        .map(|cut| places(&stored.body, &edited.body, &matched, *cut))
        .collect();
    let kept = shown.as_ref().is_some_and(|shown| {
        Parted::of(adapter, &after, edited).is_some_and(|now| {
            now.cuts.len() == allowed.len()
                && now
                    .cuts
                    .iter()
                    .zip(&allowed)
                    .all(|(cut, at)| at.contains(cut))
                && parted
                    .text_with_lines(&edited.body, &now.cuts)
                    .is_some_and(|wanted| same_file(shown, &wanted, hidden))
        })
    });
    if kept {
        return Ok(Placement::Kept);
    }
    let one_place = allowed.iter().all(|at| at.start() == at.end());
    let cuts: Vec<usize> = allowed.iter().map(|at| *at.start()).collect();
    let text = parted
        .text_with_lines(&edited.body, &cuts)
        .filter(|_| one_place);
    let text = text.ok_or_else(|| {
        format!(
            "the new text of `{}` does not tell where its members belong, so nothing was changed; edit fewer lines at once, or write the whole file",
            stored.display_name
        )
    })?;
    Ok(Placement::File {
        hidden: hidden.to_owned(),
        path: parted.path,
        text,
    })
}

impl SgpServer {
    /// Stage `edited`, which is `stored` with another text (see [`placement`]), so that its
    /// members stay where the file shows them.
    ///
    /// # Errors
    /// An engine refusal, or an edit after which the members would not stay in place. The
    /// transaction is unchanged then.
    // @sace-calls placement
    // @sace-calls stage_as_file
    #[expect(clippy::too_many_arguments, reason = "the parts of one staged edit")]
    pub(crate) fn stage_edited(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
        (stored, edited): (&SymbolVersion, SymbolVersion),
        hit: Option<Hit>,
        contract: Option<Contract>,
        failure_detail: &mut Option<Value>,
    ) -> Result<Vec<Diagnostic>, String> {
        let container = BTreeSet::from([edited.container_id.clone()]);
        let overlay = self
            .commit_engine
            .active_tx(tx_id)
            .and_then(|tx| CommitEngine::tx_overlay_containers(store, tx, &container).ok());
        let placed = match &overlay {
            Some(overlay) => placement(adapter, overlay, stored, &edited, hit)?,
            None => Placement::Kept,
        };
        let Placement::File { path, text, hidden } = placed else {
            return self
                .commit_engine
                .stage_write_with_contract(store, adapter, tx_id, edited, BTreeSet::new(), contract)
                .map_err(|e| Self::policy_tool_error(failure_detail, &e));
        };
        let stage = self
            .commit_engine
            .begin_deferred(tx_id)
            .map_err(|e| e.to_string())?;
        let sid = edited.symbol_id;
        let staged = self
            .stage_as_file(store, adapter, tx_id, (&path, &text, &hidden), &sid, contract)
            .map_err(|reason| {
                format!(
                    "the members of `{}` would not stay where the file shows them after this edit, so nothing was changed: {reason}",
                    stored.display_name
                )
            });
        if let Err(error) = staged {
            return Err(match self.commit_engine.abandon_deferred(stage) {
                Ok(()) => error,
                Err(restore) => format!("{error} (the tx could not be restored: {restore})"),
            });
        }
        self.commit_engine
            .finish_deferred(store, adapter, stage, true)
            .map(Option::unwrap_or_default)
            .map_err(|e| Self::policy_tool_error(failure_detail, &e))
    }

    /// Stage the symbols of the file `path` with the content `text`, and check that the view then
    /// reads `text` and still has the symbol `sid`.
    // @sace-calls stage_file_text
    fn stage_as_file(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
        (path, text, hidden): (&str, &str, &str),
        sid: &SymbolId,
        contract: Option<Contract>,
    ) -> Result<(), String> {
        let container = self.stage_file_text(store, adapter, tx_id, path, text)?;
        let tx = self
            .commit_engine
            .active_tx(tx_id)
            .ok_or_else(|| format!("tx not found: {tx_id}"))?;
        let overlay =
            CommitEngine::tx_overlay_containers(store, tx, &BTreeSet::from([container.clone()]))
                .map_err(|e| e.to_string())?;
        let shown = adapter.project_container(&overlay, &container)?;
        if !shown
            .files
            .get(path)
            .is_some_and(|now| same_file(now, text, hidden))
        {
            return Err("the edited file would not read back as written".into());
        }
        let symbol = overlay
            .symbols
            .get(sid)
            .filter(|symbol| symbol.alive)
            .ok_or("the edited file no longer has the symbol")?;
        if contract.is_some() {
            let symbol = symbol.clone();
            self.commit_engine
                .stage_write_with_contract(store, adapter, tx_id, symbol, BTreeSet::new(), contract)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::places;
    use sace_engine::merge3::lcs_matching;

    fn at(old: &str, new: &str, cut: usize) -> (usize, usize) {
        let lines =
            |text: &str| -> Vec<String> { text.split_inclusive('\n').map(str::to_owned).collect() };
        let matched = lcs_matching(&lines(old), &lines(new)).unwrap();
        let places = places(old, new, &matched, cut);
        (*places.start(), *places.end())
    }

    #[test]
    fn a_place_between_unchanged_lines_is_one_place() {
        // After `b`, with text added above, below and at both ends of the file.
        assert_eq!(at("a\nb\nc\n", "a\nX\nb\nc\n", 4), (6, 6));
        assert_eq!(at("a\nb\nc\n", "a\nb\nc\nX\n", 4), (4, 4));
        assert_eq!(at("a\nb\nc\n", "X\na\nb\nc", 4), (6, 6));
        // Within a line, unchanged or not.
        assert_eq!(at("a\nb { }\n", "a\na\nb { }\n", 5), (7, 7));
        assert_eq!(at("b { } c\n", "b { } d\n", 4), (4, 4));
        assert_eq!(at("b { } c\n", "bb { } c\n", 4), (5, 5));
    }

    #[test]
    fn a_place_where_text_was_added_or_replaced_is_a_range() {
        assert_eq!(at("a\nb\n", "a\nXY\nb\n", 2), (2, 5));
        assert_eq!(at("a\n", "a\nX\n", 2), (2, 4));
        assert_eq!(at("a\nb\nc\n", "a\nX\nY\nc\n", 3), (2, 5));
        assert_eq!(at("é\n", "è\n", 2), (0, 2));
    }
}

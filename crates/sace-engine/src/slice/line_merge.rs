//! Merging a line edit of the projection into a region that the human file writes differently.

use crate::merge3::{lcs_matching, lcs_matching_from_end};
use std::collections::{BTreeMap, BTreeSet};

/// The lines of a text that are not blank, and the number of blank ones before each (and, last,
/// after them all).
struct Lines<'a> {
    keys: Vec<&'a str>,
    /// The line in the text that each key is.
    at: Vec<usize>,
    blanks: Vec<usize>,
}

impl<'a> Lines<'a> {
    fn of(text: &'a str) -> Self {
        let mut lines = Self {
            keys: Vec::new(),
            at: Vec::new(),
            blanks: vec![0],
        };
        for (at, line) in text.split_inclusive('\n').enumerate() {
            let line = line.trim_end_matches(['\n', '\r']);
            if line.trim().is_empty() {
                if let Some(blanks) = lines.blanks.last_mut() {
                    *blanks += 1;
                }
            } else {
                lines.keys.push(line);
                lines.at.push(at);
                lines.blanks.push(0);
            }
        }
        lines
    }

    fn count(&self, line: &str) -> usize {
        self.keys.iter().filter(|key| **key == line).count()
    }

    /// The blank lines before `keys[at]`, or after the last one.
    fn blanks_before(&self, at: usize) -> usize {
        self.blanks.get(at).copied().unwrap_or(0)
    }
}

/// The first place of each of `lines` in `keys` that is after the place of the one before it.
fn places_in_order<'a>(
    lines: impl IntoIterator<Item = &'a &'a str>,
    mut keys: impl Iterator<Item = (usize, &'a &'a str)>,
) -> Option<Vec<usize>> {
    lines
        .into_iter()
        .map(|line| keys.find(|(_, key)| *key == line).map(|(at, _)| at))
        .collect()
}

/// For each line of `before`, the line of the human file that it is, if that is certain: both
/// have it once, or all of `before` is in the human file in order and this line has one place.
// @sace-calls places_in_order
fn human_places(before: &Lines<'_>, human: &Lines<'_>) -> Vec<Option<usize>> {
    let forward = places_in_order(&before.keys, human.keys.iter().enumerate());
    let backward = places_in_order(
        before.keys.iter().rev(),
        human.keys.iter().enumerate().rev(),
    );
    let in_order = forward.zip(backward);
    before
        .keys
        .iter()
        .enumerate()
        .map(|(at, line)| {
            if before.count(line) == 1 && human.count(line) == 1 {
                return human.keys.iter().position(|key| key == line);
            }
            let (forward, backward) = in_order.as_ref()?;
            let place = *forward.get(at)?;
            (backward.get(before.keys.len() - 1 - at) == Some(&place)).then_some(place)
        })
        .collect()
}

/// A drifted, container-owned region (imports / header statements the human file orders or
/// formats differently from the projection, e.g. an adapter that sorts imports) whose projection
/// went `before` → `after` by whole added / removed lines, merged into the human bytes: a removed
/// line is dropped where the human file has it, an added line goes right after the human copy of
/// the line it follows in `after` (or before the one it precedes), every other human byte stays.
/// The blank lines of the human file are layout and stay, except that a region left with only
/// blank lines is emptied (its content is gone, so is its separator); blank lines are added only
/// with the lines they come with.
///
/// Every line is counted: a line that the region already has, such as `end`, is added too. `None`
/// unless every removed line and every anchor has one place in the human file, and the result
/// does not depend on which of several equal lines is taken for the new one (the caller then
/// fails closed).
// @sace-calls of
// @sace-calls human_places
// @sace-calls merge_along
pub(super) fn merge_lines(human: &str, before: &str, after: &str) -> Option<String> {
    let (in_human, in_before, in_after) = (Lines::of(human), Lines::of(before), Lines::of(after));
    let places = human_places(&in_before, &in_human);
    let merged = |matching: &[Option<usize>]| {
        let lines = [&in_human, &in_before, &in_after];
        merge_along(human, lines, &places, matching)
    };
    let first = merged(&lcs_matching(&in_before.keys, &in_after.keys)?)?;
    let last = merged(&lcs_matching_from_end(&in_before.keys, &in_after.keys)?)?;
    (first == last).then_some(first)
}

/// [`merge_lines`] when `matching` says which line of `after` each line of `before` is.
// @sace-calls count
// @sace-calls blanks_before
fn merge_along(
    text: &str,
    [human, before, after]: [&Lines<'_>; 3],
    places: &[Option<usize>],
    matching: &[Option<usize>],
) -> Option<String> {
    let human_line = |at: usize| human.at.get(places.get(at).copied().flatten()?).copied();
    let mut removed = BTreeSet::new();
    let mut kept = Vec::new();
    for (at, matched) in matching.iter().enumerate() {
        match matched {
            Some(next) => kept.push((at, *next)),
            None => {
                removed.insert(human_line(at)?);
            }
        }
    }
    // Added lines grouped by the human line they follow (`true`) or precede (`false`).
    let mut added: BTreeMap<(usize, bool), String> = BTreeMap::new();
    for slot in 0..=kept.len() {
        let prev = slot.checked_sub(1).and_then(|slot| kept.get(slot));
        let next = kept.get(slot);
        let start = prev.map_or(0, |(_, at)| at + 1);
        let end = next.map_or(after.keys.len(), |(_, at)| *at);
        let old_start = prev.map_or(0, |(at, _)| at + 1);
        let old_end = next.map_or(before.keys.len(), |(at, _)| *at);
        let blanks: usize = (old_start..=old_end)
            .map(|at| before.blanks_before(at))
            .sum();
        let inside = prev.is_some() && next.is_some();
        if start == end {
            // Only blank lines changed here, which has no place among the human ones.
            if inside && old_start == old_end && blanks != after.blanks_before(end) {
                return None;
            }
            continue;
        }
        let (above, below) = (after.blanks_before(start), after.blanks_before(end));
        // The separator of the two kept lines stays above the added ones, or below them.
        let keeps_above = blanks > 0 && above > 0 && below == 0 && next.is_some();
        let (anchor, above, below) = match (prev, next) {
            (Some(_), Some(next)) if keeps_above => ((next.0, false), 0, 0),
            (Some(prev), Some(_)) => ((prev.0, true), above, if blanks == 0 { below } else { 0 }),
            (Some(prev), None) => ((prev.0, true), above, 0),
            (None, next) => ((next?.0, false), 0, if blanks == 0 { below } else { 0 }),
        };
        let mut lines = "\n".repeat(above);
        for at in start..end {
            let line = after.keys.get(at)?;
            // A line of the human file that the projection does not have could be this one.
            if human.count(line) != before.count(line) {
                return None;
            }
            if at > start {
                lines.push_str(&"\n".repeat(after.blanks_before(at)));
            }
            lines.push_str(line);
            lines.push('\n');
        }
        lines.push_str(&"\n".repeat(below));
        added.insert((human_line(anchor.0)?, anchor.1), lines);
    }
    let mut out = String::with_capacity(text.len());
    for (at, line) in text.split_inclusive('\n').enumerate() {
        if let Some(lines) = added.get(&(at, false)) {
            out.push_str(lines);
        }
        if !removed.contains(&at) {
            out.push_str(line);
        }
        if let Some(lines) = added.get(&(at, true)) {
            if !line.ends_with('\n') {
                return None;
            }
            out.push_str(lines);
        }
    }
    // Blank lines only separate content: a region whose every line was removed (an import block
    // emptied) takes its separator with it.
    if out.trim().is_empty() {
        out.clear();
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::merge_lines;
    use std::collections::BTreeMap;

    #[test]
    fn merge_lines_keeps_human_order_and_refuses_ambiguity() {
        let before = "import a;\nimport b;\n";
        // Added after the line it follows in the projection; removed where the human has it.
        assert_eq!(
            merge_lines(
                "import b;\n// keep\nimport a;\n",
                before,
                "import a;\nimport ab;\nimport b;\n"
            ),
            Some("import b;\n// keep\nimport a;\nimport ab;\n".into())
        );
        assert_eq!(
            merge_lines("import b;\nimport a;\n", before, "import b;\n"),
            Some("import b;\n".into())
        );
        // Emptying the whole block removes the blank line that separated it from the code.
        assert_eq!(
            merge_lines("import b;\nimport a;\n\n", before, ""),
            Some(String::new())
        );
        // First line added: before the line it precedes.
        assert_eq!(
            merge_lines(
                "import b;\nimport a;\n",
                before,
                "import _;\nimport a;\nimport b;\n"
            ),
            Some("import b;\nimport _;\nimport a;\n".into())
        );
        // An anchor or removed line the human file holds twice (or not at all) is ambiguous.
        assert_eq!(
            merge_lines(
                "import a;\nimport a;\nimport b;\n",
                before,
                "import a;\nimport c;\nimport b;\n"
            ),
            None
        );
        assert_eq!(merge_lines("import b;\n", before, "import b;\n"), None);
        // An anchor on the region's unterminated last line cannot take a line after it.
        assert_eq!(
            merge_lines(
                "import b;\nimport a;",
                before,
                "import b;\nimport a;\nimport c;\n"
            ),
            None
        );
    }

    /// Failing before the fix: a line that the region already had, such as `end`, was lost.
    #[test]
    fn merge_lines_never_loses_a_line_that_is_there_already() {
        let before = "f()\nend\n";
        // Added after a kept line, and in a region the human file spells with a comment.
        assert_eq!(
            merge_lines("f()\nend\n-- c\n", before, "f()\nend\ng()\nend\n"),
            Some("f()\nend\ng()\nend\n-- c\n".into())
        );
        // Which `end` is new cannot be told, and the comment would show the difference.
        assert_eq!(
            merge_lines("f()\n-- c\nend\n", before, "f()\nend\ng()\nend\n"),
            None
        );
        // One of several equal lines, told apart by the lines around it.
        let before = "f()\nend\ng()\nend\n";
        let human = "-- c\nf()\nend\ng()\nend\n";
        assert_eq!(
            merge_lines(human, before, "f()\nend\ng()\nx()\nend\n"),
            Some("-- c\nf()\nend\ng()\nx()\nend\n".into())
        );
        assert_eq!(
            merge_lines(human, before, "f()\nend\n"),
            Some("-- c\nf()\nend\n".into())
        );
        // The human file orders them differently: the equal lines cannot be told apart.
        assert_eq!(
            merge_lines("g()\nend\nf()\nend\n", before, "f()\ng()\nend\n"),
            None
        );
        // A line of the human file that the projection does not have is not taken for the new one.
        assert_eq!(merge_lines("a\nend\nb\n", "a\nb\n", "a\nend\nb\n"), None);
    }

    /// Failing before the fix: the region stayed as it was.
    #[test]
    fn merge_lines_does_not_lose_moved_or_blank_lines() {
        let before = "a\nb\n";
        assert_eq!(
            merge_lines("-- c\na\nb\n", before, "b\na\n"),
            Some("-- c\nb\na\n".into())
        );
        assert_eq!(merge_lines("a\n-- c\nb\n", before, "b\na\n"), None);
        assert_eq!(merge_lines("-- c\na\nb\n", before, "a\n\nb\n"), None);
        assert_eq!(
            merge_lines("-- c\na\nb\n", before, "a\n\nx\n\ny\nb\n"),
            Some("-- c\na\n\nx\n\ny\nb\n".into())
        );
    }

    /// The lines a merge must keep: whatever `before` -> `after` adds or removes, and no other.
    #[test]
    fn merge_lines_applies_every_change_or_none() {
        let mut state = 7_u64;
        let mut next = |n: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % 1_000_003).unwrap() % n
        };
        let count = |text: &str| {
            let mut lines = BTreeMap::<String, i32>::new();
            for line in text.lines().filter(|line| !line.is_empty()) {
                *lines.entry(line.into()).or_default() += 1;
            }
            lines
        };
        let words = ["a", "b", "c", "end", "end", "if"];
        let mut merged = 0;
        for _ in 0..20_000 {
            let before: Vec<&str> = (0..next(6)).map(|_| words[next(words.len())]).collect();
            let mut after = before.clone();
            for _ in 0..=next(3) {
                let at = next(after.len() + 1);
                if next(2) == 0 && at < after.len() {
                    after.remove(at);
                } else {
                    after.insert(at, words[next(words.len())]);
                }
            }
            let mut human = before.clone();
            for _ in 0..next(3) {
                human.insert(next(human.len() + 1), "-- c");
            }
            let text = |lines: &[&str]| lines.iter().flat_map(|l| [l, "\n"]).collect::<String>();
            let (human, before, after) = (text(&human), text(&before), text(&after));
            let Some(out) = merge_lines(&human, &before, &after) else {
                continue;
            };
            merged += 1;
            let comments = human.matches("-- c").count();
            assert_eq!(out.matches("-- c").count(), comments, "{human:?} {out:?}");
            let plain = out.replace("-- c\n", "");
            assert_eq!(
                count(&plain),
                count(&after),
                "{human:?} {before:?} {after:?}"
            );
            assert_eq!(plain, after, "{human:?} {before:?}");
        }
        assert!(merged > 5_000, "{merged}");
    }
}

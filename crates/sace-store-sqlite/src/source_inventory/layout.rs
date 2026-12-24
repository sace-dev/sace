//! Editing a file that differs from its projection only in white space.
//!
//! The symbols of such a file were stored by an adapter that wrote them in another layout, for
//! instance a signature of several lines on one line. Its lines are matched with the lines of the
//! projection by the text they hold, and only the lines that the edit changed are written.

use sace_engine::LanguageAdapter;
use sace_engine::merge3::{lcs_matching, lcs_matching_from_end};
use sace_model::SymbolVersion;
use std::ops::Range;

/// Lines of the projection and the lines of the file with the same text. Either range can be
/// empty, for blank lines that only the other one has.
struct Unit {
    projected: Range<usize>,
    native: Range<usize>,
}

fn dense(text: &str) -> String {
    text.split_whitespace().collect()
}

/// The smallest units of `projected` and `native`, in order, or `None` if they differ in more
/// than white space.
fn units(projected: &[&str], native: &[&str]) -> Option<Vec<Unit>> {
    let blanks = |lines: &[&str], from: usize| {
        let blank = |line: &&&str| line.trim().is_empty();
        from + lines.iter().skip(from).take_while(blank).count()
    };
    let mut units = Vec::new();
    let (mut at, mut to) = (0, 0);
    while at < projected.len() || to < native.len() {
        let (start, native_start) = (at, to);
        if at < projected.len() && projected.get(at) == native.get(to) {
            (at, to) = (at + 1, to + 1);
        } else {
            (at, to) = (blanks(projected, at), blanks(native, to));
        }
        if (at, to) == (start, native_start) {
            let (mut left, mut right) = (dense(projected.get(at)?), dense(native.get(to)?));
            (at, to) = (at + 1, to + 1);
            while left != right {
                if left.starts_with(&right) {
                    right.push_str(&dense(native.get(to)?));
                    to += 1;
                } else if right.starts_with(&left) {
                    left.push_str(&dense(projected.get(at)?));
                    at += 1;
                } else {
                    return None;
                }
            }
        }
        units.push(Unit {
            projected: start..at,
            native: native_start..to,
        });
    }
    Some(units)
}

/// `native` with the lines that differ between `before`, its projection, and `after` written as
/// `after` has them. `None` when more than white space differs between `native` and `before`,
/// when a changed line shares a native line with an unchanged one, or when the place of an added
/// line is not certain.
// @sace-calls units
// @sace-calls patch_along
pub(super) fn patch_lines(native: &str, before: &str, after: &str) -> Option<String> {
    if native.contains("\r\n") && !before.contains('\r') {
        let text = native.replace("\r\n", "\n");
        if text.contains('\r') || native.matches('\n').count() != native.matches("\r\n").count() {
            return None;
        }
        let next = patch_lines(&text, before, &after.replace("\r\n", "\n"))?;
        return Some(next.replace('\n', "\r\n"));
    }
    let lines = |text| -> Vec<&str> { str::split_inclusive(text, '\n').collect() };
    let (native, before, after) = (lines(native), lines(before), lines(after));
    let units = units(&before, &native)?;
    let first = patch_along(&native, &units, &after, &lcs_matching(&before, &after)?)?;
    let last = patch_along(
        &native,
        &units,
        &after,
        &lcs_matching_from_end(&before, &after)?,
    )?;
    (first == last).then_some(first)
}

/// [`patch_lines`] when `matching` says which line of `after` each line of the projection is.
fn patch_along(
    native: &[&str],
    units: &[Unit],
    after: &[&str],
    matching: &[Option<usize>],
) -> Option<String> {
    let mut out = String::new();
    let mut write = |lines: &[&str]| -> Option<()> {
        for line in lines {
            // A line without its end can only be the last one.
            if !out.is_empty() && !out.ends_with('\n') {
                return None;
            }
            out.push_str(line);
        }
        Some(())
    };
    // The lines of `after` that are written, or belong to a kept unit.
    let mut done = 0;
    for (index, unit) in units.iter().enumerate() {
        let lines = matching.get(unit.projected.clone())?;
        let next = matching
            .get(unit.projected.start..)?
            .iter()
            .flatten()
            .next()
            .copied()
            .unwrap_or(after.len());
        if lines.is_empty() {
            // Blank lines that only the file has: an added line could go above or below them,
            // unless it replaces a line on one side.
            let replaced = |unit: Option<&Unit>| {
                unit.and_then(|unit| matching.get(unit.projected.clone()))
                    .is_some_and(|lines| !lines.is_empty() && lines.iter().all(Option::is_none))
            };
            if next > done && !replaced(units.get(index + 1)) {
                return None;
            }
            write(native.get(unit.native.clone())?)?;
        } else if lines.iter().all(Option::is_none) {
            // Lines written in place of this unit. The ones for a run of removed units go to the
            // first of them.
            write(after.get(done..next)?)?;
            done = next;
        } else {
            let first = lines.first().copied().flatten()?;
            let kept = (first..first + lines.len()).map(Some);
            if !kept.eq(lines.iter().copied()) {
                return None;
            }
            write(after.get(done..first)?)?;
            write(native.get(unit.native.clone())?)?;
            done = first + lines.len();
        }
    }
    write(after.get(done..)?)?;
    Some(out)
}

/// What the adapter reads from a file, without the white space.
#[derive(PartialEq)]
struct Reading {
    imports: Vec<String>,
    symbols: Vec<[String; 6]>,
}

impl Reading {
    fn of(adapter: &dyn LanguageAdapter, path: &str, text: &str) -> Option<Self> {
        let file = adapter.parse_in_memory(path, text).ok()?;
        let mut symbols: Vec<&SymbolVersion> = file.symbols.values().filter(|s| s.alive).collect();
        symbols.sort_by_key(|symbol| (symbol.order_rank, &symbol.symbol_id));
        let name_of = |id: &String| file.symbols.get(id).map(|symbol| &symbol.display_name);
        Some(Self {
            imports: file
                .containers
                .values()
                .flat_map(|container| container.external_imports.iter().map(|line| dense(line)))
                .collect(),
            symbols: symbols
                .into_iter()
                .map(|symbol| {
                    [
                        format!("{:?}", symbol.kind),
                        symbol.display_name.clone(),
                        format!("{:?}", symbol.namespace),
                        format!("{:?}", symbol.parent_id.as_ref().and_then(name_of)),
                        dense(&symbol.body),
                        dense(&format!("{:?}", symbol.doc)),
                    ]
                })
                .collect(),
        })
    }
}

/// Whether the adapter reads the same symbols from both texts of the file at `path`.
// @sace-calls of
pub(super) fn reads_alike(
    adapter: &dyn LanguageAdapter,
    path: &str,
    text: &str,
    other: &str,
) -> bool {
    Reading::of(adapter, path, text)
        .is_some_and(|read| Some(read) == Reading::of(adapter, path, other))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_changed_lines_are_written() {
        let before = "f(a, b)\n  x\nend\ng()\nend\n";
        let native = "f(\n  a,\n  b\n)\n  x\nend\n\n\ng()\nend\n";
        let patch = |old: &str, new: &str| {
            assert_eq!(before.matches(old).count(), 1, "{old}");
            patch_lines(native, before, &before.replace(old, new))
        };
        assert_eq!(
            patch("  x\n", "  y\nend\n"),
            Some(native.replace("  x\n", "  y\nend\n"))
        );
        assert_eq!(
            patch("f(a, b)\n", "f(a)\n"),
            Some(native.replace("f(\n  a,\n  b\n)\n", "f(a)\n"))
        );
        assert_eq!(
            patch("g()\n", "h()\n"),
            Some(native.replace("g()\n", "h()\n"))
        );
        // The blank lines above `g` are not in the projection, which has no place for them.
        assert_eq!(patch("g()\n", "h()\ng()\n"), None);
        assert_eq!(patch("  x\n", ""), Some(native.replace("  x\n", "")));
    }

    #[test]
    fn more_than_white_space_or_an_uncertain_place_is_refused() {
        assert_eq!(
            patch_lines("f(a, # x\n b)\nz\n", "f(a, b)\nz\n", "f(a, b)\ny\n"),
            None
        );
        // Two lines of the projection on one of the file.
        assert_eq!(patch_lines("a b\nc\n", "a\nb\nc\n", "a\nx\nc\n"), None);
        // One of two equal lines that the file writes differently.
        assert_eq!(patch_lines("f(\n)\nf()\n", "f()\nf()\n", "f()\n"), None);
        assert_eq!(
            patch_lines("a\r\nb  \r\n", "a\nb\n", "a\nc\n"),
            Some("a\r\nc\r\n".into())
        );
        assert_eq!(patch_lines("a\r\nb  \n", "a\nb\n", "a\nc\n"), None);
        assert_eq!(
            patch_lines("a \nb", "a\nb", "a\nb\nc"),
            Some("a \nb\nc".into())
        );
    }
}

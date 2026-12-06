//! Structural placement of child declarations (methods, associated items, bindings) inside their
//! parent declaration, shared by the Rust, TypeScript and Python adapters.
//!
//! # Design
//!
//! A parent's stored body is its OWN source: the declaration text with every child's byte range
//! cut out. Nothing is left in a child's place (no marker comment, no placeholder statement), so
//! the parent body is plain source an agent can read and edit.
//!
//! Where each child goes back is structural metadata in the child's `order_rank` (a field SACE
//! already versions), relative to the parent's own members as the adapter's parser sees them:
//!
//! - the parent's [`MemberLayout`]: its member region (`{` .. `}` of an `impl` / class body, the
//!   suite of a Python class) and the byte ranges of its OWN members (the members that stay in the
//!   parent body: fields, docstrings, macro calls, ...). They split the region into gaps: before
//!   the first own member, between two own members, after the last one;
//! - the child's slot: which gap it sits in, counted from the END of the region (so editing the
//!   parent's header or appending a field never moves a child), how many line breaks separate it
//!   from the end of that gap, its column on that line (or on the gap's first line when no line
//!   break precedes it in the gap), and a tie-break among children cut at the same byte;
//! - the child's separator: a child that follows another child of the same gap across whitespace
//!   only (a run of methods) takes that whitespace WITH it (up to three line breaks, then up to 63
//!   spaces or tabs). The parent body therefore holds the whitespace before the FIRST child of a
//!   run and after the last, never one separator per child: adding or removing members of a run
//!   leaves the parent body byte-identical, so two branches that each add methods to one `impl` /
//!   class never both rewrite the parent's text (issue #296). The engine needs no layout rule of
//!   its own for that, and stays language-agnostic.
//!
//! [`cut_children`] (import) computes the reduced parent text and one slot rank per child;
//! [`place_children`] (projection) maps the ranks back to byte offsets of the (possibly edited)
//! parent body, and [`slot_separator`] gives the whitespace to emit before each placed child. For
//! an unedited parent the round trip is byte-exact; for an edited parent every field is clamped
//! to the gap, so a child always lands between two own members, at a line start when its recorded
//! column was 0, in rank order. Ranks are ordered like positions, so sorting a container by
//! `(order_rank, symbol_id)` keeps children in source order, and every rank stays below `2^53`
//! (exact in JSON doubles).
//!
//! Ranks stored by an older import (version 1, no separator field) still place exactly as before,
//! with an empty separator. A child whose rank is not a slot rank ([`is_slot_rank`] is false:
//! created later, or imported by an adapter version that predates this scheme) has no recorded
//! slot: the adapter appends it at the end of the member region with its language's canonical
//! separator.

use std::ops::Range;

/// Set on every slot rank; ranks without it carry no placement.
pub const SLOT_RANK_FLAG: u64 = 1 << 52;

/// Set on a version-1 slot rank (the top bit of its 10-bit gap field, set for every gap fewer
/// than 512 own members from the region end); always clear on a version-2 rank.
const V1_FLAG: u64 = 1 << 51;

const fn mask(bits: u32) -> u64 {
    (1 << bits) - 1
}

/// The field widths of one slot-rank version, from the low bits up: the separator, the
/// tie-break, the own-line flag, the column, the line count and the gap (counted from the
/// region end). Every rank also carries [`SLOT_RANK_FLAG`].
#[derive(Debug, Clone, Copy)]
struct RankFormat {
    separator: u32,
    tie: u32,
    column: u32,
    line: u32,
    gap: u32,
}

/// Version 1 (no separator), still decoded for ranks stored by older imports.
const V1: RankFormat = RankFormat {
    separator: 0,
    tie: 7,
    column: 14,
    line: 20,
    gap: 10,
};

/// Version 2, written by [`cut_children`]: 51 bits, so [`V1_FLAG`] stays clear.
const V2: RankFormat = RankFormat {
    separator: Separator::BITS,
    tie: 9,
    column: 10,
    line: 12,
    gap: 9,
};

/// One child's slot, as a [`RankFormat`] packs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Slot {
    from_end: u64,
    lines: u64,
    column: u64,
    own_line: bool,
    tie: u64,
    separator: Separator,
}

impl RankFormat {
    const fn own_line_shift(self) -> u32 {
        self.separator + self.tie
    }

    const fn column_shift(self) -> u32 {
        self.own_line_shift() + 1
    }

    const fn line_shift(self) -> u32 {
        self.column_shift() + self.column
    }

    const fn gap_shift(self) -> u32 {
        self.line_shift() + self.line
    }

    /// `slot` packed into a rank; `None` when a field overflows its width.
    fn encode(self, slot: &Slot) -> Option<u64> {
        let separator = slot.separator.bits();
        let fits = slot.from_end <= mask(self.gap)
            && slot.lines <= mask(self.line)
            && slot.column <= mask(self.column)
            && slot.tie <= mask(self.tie)
            && separator <= mask(self.separator);
        fits.then(|| {
            SLOT_RANK_FLAG
                | ((mask(self.gap) - slot.from_end) << self.gap_shift())
                | ((mask(self.line) - slot.lines) << self.line_shift())
                | (slot.column << self.column_shift())
                | (u64::from(slot.own_line) << self.own_line_shift())
                | (slot.tie << self.separator)
                | separator
        })
    }

    fn decode(self, rank: u64) -> Slot {
        let field = |shift: u32, bits: u32| (rank >> shift) & mask(bits);
        Slot {
            from_end: mask(self.gap) - field(self.gap_shift(), self.gap),
            lines: mask(self.line) - field(self.line_shift(), self.line),
            column: field(self.column_shift(), self.column),
            own_line: field(self.own_line_shift(), 1) != 0,
            tie: field(self.separator, self.tie),
            separator: Separator::from_bits(field(0, self.separator)),
        }
    }
}

/// The whitespace a child's cut absorbed before it: `newlines` line breaks (`\r\n` when `crlf`),
/// then `indent` spaces (tabs when `tab`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct Separator {
    newlines: u8,
    crlf: bool,
    tab: bool,
    indent: u8,
}

impl Separator {
    const NEWLINE_BITS: u32 = 2;
    const INDENT_BITS: u32 = 6;
    const BITS: u32 = Self::NEWLINE_BITS + 2 + Self::INDENT_BITS;

    /// The longest suffix of `between` (whitespace between two children) this encoding holds:
    /// trailing spaces or tabs (one kind), then line breaks of one style before them. What it
    /// cannot hold (a fourth line break, a 64th indentation character, trailing spaces on a
    /// blank line, ...) stays in the parent body.
    fn trailing(between: &str) -> Self {
        let bytes = between.as_bytes();
        let before = |end: usize| end.checked_sub(1).and_then(|at| bytes.get(at)).copied();
        let mut end = bytes.len();
        let mut separator = Self::default();
        if let Some(unit @ (b' ' | b'\t')) = before(end) {
            separator.tab = unit == b'\t';
            while u64::from(separator.indent) < mask(Self::INDENT_BITS) && before(end) == Some(unit)
            {
                separator.indent += 1;
                end -= 1;
            }
            if before(end) == Some(unit) {
                // Deeper indentation than the field holds: no line break before it is absorbed.
                return separator;
            }
        }
        while u64::from(separator.newlines) < mask(Self::NEWLINE_BITS) && before(end) == Some(b'\n')
        {
            let crlf = before(end - 1) == Some(b'\r');
            if separator.newlines > 0 && crlf != separator.crlf {
                break;
            }
            separator.crlf = crlf;
            separator.newlines += 1;
            end -= if crlf { 2 } else { 1 };
        }
        separator
    }

    /// Its byte length.
    fn len(self) -> usize {
        usize::from(self.newlines) * if self.crlf { 2 } else { 1 } + usize::from(self.indent)
    }

    fn text(self) -> String {
        let line = if self.crlf { "\r\n" } else { "\n" };
        let unit = if self.tab { "\t" } else { " " };
        let mut text = line.repeat(usize::from(self.newlines));
        text.push_str(&unit.repeat(usize::from(self.indent)));
        text
    }

    fn bits(self) -> u64 {
        u64::from(self.newlines)
            | (u64::from(self.crlf) << Self::NEWLINE_BITS)
            | (u64::from(self.tab) << (Self::NEWLINE_BITS + 1))
            | (u64::from(self.indent) << (Self::NEWLINE_BITS + 2))
    }

    fn from_bits(bits: u64) -> Self {
        let narrow = |value: u64| u8::try_from(value).unwrap_or(u8::MAX);
        Self {
            newlines: narrow(bits & mask(Self::NEWLINE_BITS)),
            crlf: bits & (1 << Self::NEWLINE_BITS) != 0,
            tab: bits & (1 << (Self::NEWLINE_BITS + 1)) != 0,
            indent: narrow((bits >> (Self::NEWLINE_BITS + 2)) & mask(Self::INDENT_BITS)),
        }
    }
}

/// The member structure of a parent declaration's text, as its adapter's parser sees it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MemberLayout {
    /// The member region: children are only ever placed inside it (e.g. just after `{` up to the
    /// closing `}` of a Rust `impl` / TypeScript class body; after the `:` of a Python class
    /// header up to the end of the class text).
    pub region: Range<usize>,
    /// Byte ranges of the parent's own members, ascending, disjoint and inside `region`.
    pub own: Vec<Range<usize>>,
}

impl MemberLayout {
    /// The gaps own members leave in the region, in order (`own.len() + 1` of them).
    pub fn gaps(&self) -> Vec<Range<usize>> {
        let mut gaps = Vec::with_capacity(self.own.len() + 1);
        let mut start = self.region.start;
        for member in &self.own {
            gaps.push(start..member.start.max(start));
            start = member.end.max(start);
        }
        gaps.push(start..self.region.end.max(start));
        gaps
    }

    fn is_well_formed(&self, len: usize) -> bool {
        let mut cursor = self.region.start;
        self.region.start <= self.region.end
            && self.region.end <= len
            && self.own.iter().all(|member| {
                let ok = cursor <= member.start && member.start <= member.end;
                cursor = member.end;
                ok
            })
            && cursor <= self.region.end
    }
}

/// A parent text with its children cut out: [`cut_children`]'s result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cut {
    /// The parent's own text (the stored parent body).
    pub reduced: String,
    /// One slot rank per child, in the order the children were given (ascending).
    pub ranks: Vec<u64>,
}

/// Whether `rank` carries a slot recorded by [`cut_children`].
pub fn is_slot_rank(rank: u64) -> bool {
    rank & SLOT_RANK_FLAG != 0 && rank < SLOT_RANK_FLAG << 1
}

/// The slot a rank records, in its version's format.
fn decode(rank: u64) -> Option<Slot> {
    is_slot_rank(rank).then(|| {
        if rank & V1_FLAG == 0 {
            V2.decode(rank)
        } else {
            V1.decode(rank)
        }
    })
}

/// The whitespace to emit between the parent text before a placed child's offset and the
/// child itself: the separator [`cut_children`] absorbed with it (empty for a run's first child,
/// a version-1 rank or a rank that is not a slot rank).
pub fn slot_separator(rank: u64) -> String {
    decode(rank).map_or_else(String::new, |slot| slot.separator.text())
}

/// Cut `children` (ascending, disjoint byte ranges of `text`) out of `text`, whose own members
/// are `layout` (in `text`'s coordinates, children excluded). A child that follows another child
/// of the same gap across whitespace only is cut together with (an encodable suffix of) that
/// whitespace, its separator. `None` when a child is not inside a single gap of the layout, a
/// range is not on a char boundary, or a slot overflows its rank field (more than 511 own members
/// after it, 4096 lines, a 1024-byte column or 512 children cut at one byte): the caller then
/// keeps those children inside the parent.
pub fn cut_children(text: &str, layout: &MemberLayout, children: &[Range<usize>]) -> Option<Cut> {
    if !layout.is_well_formed(text.len()) {
        return None;
    }
    let gaps = layout.gaps();
    let mut reduced = String::with_capacity(text.len());
    let mut cursor = 0;
    // The byte range each child's cut removes (its separator included).
    let mut cuts: Vec<Range<usize>> = Vec::with_capacity(children.len());
    // (offset in `reduced`, gap index, separator) per child.
    let mut slots = Vec::with_capacity(children.len());
    let mut previous_gap = None;
    for child in children {
        if child.start < cursor || child.end < child.start {
            return None;
        }
        let gap = gaps
            .iter()
            .position(|gap| gap.start <= child.start && child.end <= gap.end)?;
        let between = text.get(cursor..child.start)?;
        let separator = if previous_gap == Some(gap) && between.chars().all(char::is_whitespace) {
            Separator::trailing(between)
        } else {
            Separator::default()
        };
        let start = child.start - separator.len();
        reduced.push_str(text.get(cursor..start)?);
        text.get(child.clone())?;
        slots.push((reduced.len(), gap, separator));
        cuts.push(start..child.end);
        cursor = child.end;
        previous_gap = Some(gap);
    }
    reduced.push_str(text.get(cursor..)?);
    // Gap ends in `reduced` coordinates: every cut that ends before a gap end shifts it.
    let shifted = |offset: usize| -> usize {
        offset
            - cuts
                .iter()
                .filter(|cut| cut.end <= offset)
                .map(|cut| cut.end - cut.start)
                .sum::<usize>()
    };
    let reduced_gaps: Vec<Range<usize>> = gaps
        .iter()
        .map(|gap| shifted(gap.start)..shifted(gap.end))
        .collect();
    let last_gap = gaps.len() - 1;
    let mut ranks = Vec::with_capacity(slots.len());
    let mut previous: Option<(usize, u64)> = None;
    for &(offset, gap, separator) in &slots {
        let range = reduced_gaps.get(gap)?;
        let from_end = u64::try_from(last_gap - gap).ok()?;
        let lines = reduced.get(offset..range.end)?.matches('\n').count();
        let newline = reduced.get(range.start..offset)?.rfind('\n');
        let line_start = newline.map_or(range.start, |newline| range.start + newline + 1);
        let tie = match previous {
            Some((at, tie)) if at == offset => tie + 1,
            _ => 0,
        };
        previous = Some((offset, tie));
        ranks.push(V2.encode(&Slot {
            from_end,
            lines: u64::try_from(lines).ok()?,
            column: u64::try_from(offset - line_start).ok()?,
            own_line: newline.is_some(),
            tie,
            separator,
        })?);
    }
    Some(Cut { reduced, ranks })
}

/// Byte offsets in `reduced` (a parent body whose own members are `layout`) where the children
/// with slot `ranks` go, one per rank in the given (ascending) order; `None` for a rank that is
/// not a slot rank. Offsets never decrease along `ranks`, always lie inside the member region and
/// on char boundaries. Emit [`slot_separator`] of each rank before its child.
pub fn place_children(reduced: &str, layout: &MemberLayout, ranks: &[u64]) -> Vec<Option<usize>> {
    let layout = if layout.is_well_formed(reduced.len()) {
        layout.clone()
    } else {
        MemberLayout {
            region: 0..reduced.len(),
            own: Vec::new(),
        }
    };
    let gaps = layout.gaps();
    let mut floor = layout.region.start;
    ranks
        .iter()
        .map(|&rank| {
            let slot = decode(rank)?;
            let index = usize::try_from(slot.from_end)
                .ok()
                .and_then(|from_end| (gaps.len() - 1).checked_sub(from_end))
                .unwrap_or(0);
            let gap = gaps.get(index).cloned().unwrap_or(layout.region.clone());
            let lines = slot.own_line.then_some(slot.lines);
            let offset = slot_offset(reduced, &gap, lines, slot.column).max(floor);
            let offset = floor_char_boundary(reduced, offset.min(layout.region.end.max(floor)));
            floor = offset;
            Some(offset)
        })
        .collect()
}

/// The slot at `column` of the line that `lines` line breaks precede the end of `gap` (clamped
/// to that line), or of the gap's first line when `lines` is `None` (the slot had no line break
/// before it in its gap).
fn slot_offset(text: &str, gap: &Range<usize>, lines: Option<u64>, column: u64) -> usize {
    let body = text.get(gap.clone()).unwrap_or_default();
    let newlines: Vec<usize> = body.match_indices('\n').map(|(at, _)| at).collect();
    let line_start = match lines {
        None => 0,
        Some(lines) => usize::try_from(lines)
            .ok()
            .and_then(|lines| lines.checked_add(1))
            .and_then(|nth| newlines.len().checked_sub(nth))
            .map_or_else(
                // The gap lost lines since import: its earliest line start (never its first,
                // partial line), else its start.
                || newlines.first().map_or(0, |at| at + 1),
                |index| newlines[index] + 1,
            ),
    };
    let line_end = body
        .get(line_start..)
        .and_then(|rest| rest.find('\n'))
        .map_or(body.len(), |at| line_start + at);
    let column = usize::try_from(column).unwrap_or(usize::MAX);
    gap.start + line_start.saturating_add(column).min(line_end)
}

fn floor_char_boundary(text: &str, mut offset: usize) -> usize {
    offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

#[cfg(test)]
mod tests {
    use super::{
        MemberLayout, SLOT_RANK_FLAG, V1_FLAG, cut_children, is_slot_rank, place_children,
        slot_separator,
    };
    use std::ops::Range;

    fn range_of(text: &str, needle: &str) -> Range<usize> {
        let start = text.find(needle).unwrap_or(usize::MAX);
        start..start + needle.len()
    }

    /// Re-insert `bodies` (with their separators) at the offsets their `ranks` place them in
    /// `reduced`, the way an adapter's projection does.
    fn project(reduced: &str, layout: &MemberLayout, ranks: &[u64], bodies: &[&str]) -> String {
        let offsets = place_children(reduced, layout, ranks);
        let mut out = String::new();
        let mut cursor = 0;
        for ((body, offset), rank) in bodies.iter().zip(offsets).zip(ranks) {
            let offset = offset.unwrap_or(usize::MAX);
            out.push_str(&reduced[cursor..offset]);
            out.push_str(&slot_separator(*rank));
            out.push_str(body);
            cursor = offset;
        }
        out.push_str(&reduced[cursor..]);
        out
    }

    /// Cut, then re-insert every child at its placed offset.
    fn round_trip(text: &str, layout: &MemberLayout, children: &[Range<usize>]) -> String {
        let cut = cut_children(text, layout, children).unwrap_or_else(|| panic!("cut {text:?}"));
        let bodies: Vec<&str> = children.iter().map(|child| &text[child.clone()]).collect();
        // `layout` in reduced coordinates (what a re-parse of the reduced parent gives): every
        // cut lies inside the region, after it starts; each own member is found by its text.
        let reduced = MemberLayout {
            region: layout.region.start..layout.region.end - (text.len() - cut.reduced.len()),
            own: layout
                .own
                .iter()
                .map(|member| range_of(&cut.reduced, &text[member.clone()]))
                .collect(),
        };
        project(&cut.reduced, &reduced, &cut.ranks, &bodies)
    }

    /// A Rust `impl` text, its layout and its children (every `fn`).
    fn impl_of(text: &str, own: &[&str], children: &[&str]) -> (MemberLayout, Vec<Range<usize>>) {
        let layout = MemberLayout {
            region: text.find('{').unwrap_or_default() + 1..text.rfind('}').unwrap_or_default(),
            own: own.iter().map(|member| range_of(text, member)).collect(),
        };
        (
            layout,
            children.iter().map(|child| range_of(text, child)).collect(),
        )
    }

    const IMPL: &str = "impl A {\n    const X: u32 = 1;\n\n    fn a() {}\n\n    // between\n    fn b() {\n        x\n    }\n    fn c() {}fn d() {}\n}";

    fn impl_layout() -> (MemberLayout, Vec<Range<usize>>) {
        impl_of(
            IMPL,
            &["const X: u32 = 1;"],
            &[
                "fn a() {}",
                "fn b() {\n        x\n    }",
                "fn c() {}",
                "fn d() {}",
            ],
        )
    }

    #[test]
    fn cut_and_place_round_trip_byte_exact() {
        let (layout, children) = impl_layout();
        let cut = cut_children(IMPL, &layout, &children).unwrap_or_else(|| panic!("cut"));
        // `c` follows `b` across whitespace only: that separator leaves with `c`. `a` (after an
        // own member) and `b` (after a comment) start runs: their whitespace stays.
        assert_eq!(
            cut.reduced,
            "impl A {\n    const X: u32 = 1;\n\n    \n\n    // between\n    \n}"
        );
        assert!(cut.ranks.iter().all(|rank| is_slot_rank(*rank)));
        assert!(cut.ranks.iter().all(|rank| rank & V1_FLAG == 0));
        assert!(cut.ranks.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(cut.ranks.iter().all(|rank| *rank < 1 << 53));
        let separators: Vec<String> = cut.ranks.iter().map(|rank| slot_separator(*rank)).collect();
        assert_eq!(separators, ["", "", "\n    ", ""]);
        assert_eq!(round_trip(IMPL, &layout, &children), IMPL);
    }

    /// Issue #296: two branches that each add methods to one `impl` (one appends one method,
    /// the other two, and a third inserts one between two others) cut to the SAME parent text,
    /// and no untouched child's rank moves, so a 3-way merge of the parent never sees a
    /// blank-line edit; the union of the children places back to every method, each on its own
    /// lines.
    #[test]
    fn concurrent_member_additions_leave_the_parent_text_unchanged() {
        let methods = |names: &[&str]| -> String {
            let body: Vec<String> = names
                .iter()
                .map(|name| format!("    fn {name}() {{}}\n"))
                .collect();
            format!(
                "impl A {{\n    const X: u32 = 1;\n\n{}}}\n",
                body.join("\n")
            )
        };
        let cut = |names: &[&str]| {
            let text = methods(names);
            let children: Vec<String> = names
                .iter()
                .map(|name| format!("fn {name}() {{}}"))
                .collect();
            let children: Vec<&str> = children.iter().map(String::as_str).collect();
            let (layout, ranges) = impl_of(&text, &["const X: u32 = 1;"], &children);
            let cut = cut_children(&text, &layout, &ranges).unwrap_or_else(|| panic!("cut {text}"));
            assert_eq!(round_trip(&text, &layout, &ranges), text);
            let ranks: Vec<(String, u64)> = names
                .iter()
                .map(|name| (*name).to_string())
                .zip(cut.ranks)
                .collect();
            (cut.reduced, ranks)
        };
        let (base, base_ranks) = cut(&["a", "b"]);
        let (left, left_ranks) = cut(&["a", "b", "c"]);
        let (right, right_ranks) = cut(&["a", "b", "d", "e"]);
        let (inserted, inserted_ranks) = cut(&["a", "x", "b"]);
        assert_eq!(base, "impl A {\n    const X: u32 = 1;\n\n    \n}\n");
        assert_eq!(left, base);
        assert_eq!(right, base);
        assert_eq!(inserted, base);
        // An insertion before `b` re-ranks `b` (layout only, merged on its own), never `a`.
        assert!(inserted_ranks.contains(&base_ranks[0]));
        for (name, rank) in &base_ranks {
            for side in [&left_ranks, &right_ranks] {
                assert!(side.contains(&(name.clone(), *rank)), "{name} moved");
            }
        }
        // The merged children (base + left + right), sorted like a container, place back to a
        // valid `impl` with every method separated exactly as written.
        let mut merged: Vec<(u64, String)> = Vec::new();
        for (name, rank) in base_ranks.iter().chain(&left_ranks).chain(&right_ranks) {
            if !merged.iter().any(|(_, seen)| seen == name) {
                merged.push((*rank, name.clone()));
            }
        }
        merged.sort();
        let ranks: Vec<u64> = merged.iter().map(|(rank, _)| *rank).collect();
        let bodies: Vec<String> = merged
            .iter()
            .map(|(_, name)| format!("fn {name}() {{}}"))
            .collect();
        let bodies: Vec<&str> = bodies.iter().map(String::as_str).collect();
        let (layout, _) = impl_of(&base, &["const X: u32 = 1;"], &[]);
        assert_eq!(
            project(&base, &layout, &ranks, &bodies),
            methods(&["a", "b", "c", "d", "e"])
        );
    }

    #[test]
    fn separators_absorb_only_what_they_encode() {
        let cases: [(&str, &[&str], &str, &[&str]); 6] = [
            // CRLF line breaks and tab indentation.
            (
                "impl A {\r\n\tfn a() {}\r\n\r\n\tfn b() {}\r\n}",
                &["fn a() {}", "fn b() {}"],
                "impl A {\r\n\t\r\n}",
                &["", "\r\n\r\n\t"],
            ),
            // A fourth line break and trailing spaces on a blank line stay in the parent.
            (
                "impl A {\n    fn a() {}\n\n\n\n    fn b() {}\n    \n    fn c() {}\n}",
                &["fn a() {}", "fn b() {}", "fn c() {}"],
                "impl A {\n    \n\n    \n}",
                &["", "\n\n\n    ", "\n    "],
            ),
            // Deeper indentation than the field holds: only 63 columns move.
            (
                &"impl A {\n    fn a() {}\n__fn b() {}\n}".replace("__", &" ".repeat(70)),
                &["fn a() {}", "fn b() {}"],
                &"impl A {\n    \n_______\n}".replace('_', " "),
                &["", &" ".repeat(63)],
            ),
            // Mixed CRLF / LF breaks: only the run of the nearest style.
            (
                "impl A {\n    fn a() {}\r\n\n    fn b() {}\n}",
                &["fn a() {}", "fn b() {}"],
                "impl A {\n    \r\n\n}",
                &["", "\n    "],
            ),
            // One line: a single space.
            (
                "impl A { fn a() {} fn b() {} }",
                &["fn a() {}", "fn b() {}"],
                "impl A {  }",
                &["", " "],
            ),
            // Non-whitespace between two children (a comment) starts a new run.
            (
                "impl A {\n    fn a() {}\n    // c\n    fn b() {}\n}",
                &["fn a() {}", "fn b() {}"],
                "impl A {\n    \n    // c\n    \n}",
                &["", ""],
            ),
        ];
        for (text, children, reduced, separators) in cases {
            let (layout, ranges) = impl_of(text, &[], children);
            let cut =
                cut_children(text, &layout, &ranges).unwrap_or_else(|| panic!("cut {text:?}"));
            assert_eq!(cut.reduced, reduced, "{text:?}");
            let got: Vec<String> = cut.ranks.iter().map(|rank| slot_separator(*rank)).collect();
            assert_eq!(got, separators, "{text:?}");
            assert_eq!(round_trip(text, &layout, &ranges), text, "{text:?}");
        }
    }

    /// A rank stored by an older import (version 1: no separator field) still places exactly
    /// where it did, with no separator.
    #[test]
    fn version_one_ranks_still_place() {
        let legacy = |from_end: u64, lines: u64, column: u64, own_line: bool, tie: u64| {
            SLOT_RANK_FLAG
                | ((1023 - from_end) << 42)
                | (((1 << 20) - 1 - lines) << 22)
                | (column << 8)
                | if own_line { 1 << 7 } else { 0 }
                | tie
        };
        // The version-1 cut of `impl A {\n    fn a() {}\n\n    fn b() {}\n}`.
        let reduced = "impl A {\n    \n\n    \n}";
        let layout = MemberLayout {
            region: 8..reduced.len() - 1,
            own: Vec::new(),
        };
        let ranks = [legacy(0, 3, 4, true, 0), legacy(0, 1, 4, true, 0)];
        assert!(
            ranks
                .iter()
                .all(|rank| rank & V1_FLAG != 0 && is_slot_rank(*rank))
        );
        assert!(ranks.iter().all(|rank| slot_separator(*rank).is_empty()));
        assert_eq!(
            project(reduced, &layout, &ranks, &["fn a() {}", "fn b() {}"]),
            "impl A {\n    fn a() {}\n\n    fn b() {}\n}"
        );
        assert_eq!(slot_separator(7), "");
    }

    #[test]
    fn a_child_on_the_gap_first_line_stays_on_it() {
        // Regression: exactly `lines` breaks follow the slot (it shares the region's first line).
        let text = "class A { m() {}\n  x = 1;\n}";
        let layout = MemberLayout {
            region: 9..text.len() - 1,
            own: vec![range_of(text, "x = 1;")],
        };
        let children = vec![range_of(text, "m() {}")];
        assert_eq!(round_trip(text, &layout, &children), text);
        let text = "const first = side(),\r\n  second = 2;";
        let layout = MemberLayout {
            region: 0..text.len(),
            own: Vec::new(),
        };
        let children = vec![
            range_of(text, "first = side()"),
            range_of(text, "second = 2"),
        ];
        assert_eq!(round_trip(text, &layout, &children), text);
    }

    #[test]
    fn edits_before_a_child_never_move_it() {
        let (layout, children) = impl_layout();
        let cut = cut_children(IMPL, &layout, &children).unwrap_or_else(|| panic!("cut"));
        // The agent renames the type and adds a second own member at the top.
        let edited = cut.reduced.replace(
            "impl A {\n    const X: u32 = 1;\n",
            "impl Renamed {\n    const W: u32 = 0;\n    const X: u32 = 1;\n",
        );
        let layout = MemberLayout {
            region: edited.find('{').unwrap_or_default() + 1..edited.rfind('}').unwrap_or_default(),
            own: vec![
                range_of(&edited, "const W: u32 = 0;"),
                range_of(&edited, "const X: u32 = 1;"),
            ],
        };
        let bodies: Vec<&str> = children.iter().map(|child| &IMPL[child.clone()]).collect();
        assert_eq!(
            project(&edited, &layout, &cut.ranks, &bodies),
            IMPL.replace(
                "impl A {\n    const X: u32 = 1;\n",
                "impl Renamed {\n    const W: u32 = 0;\n    const X: u32 = 1;\n"
            )
        );
    }

    #[test]
    fn a_gap_that_lost_lines_clamps_to_its_first_line_start() {
        let text = "class P:\n    key: str\n\n    def label(self):\n        return 1\n\n\n";
        let layout = MemberLayout {
            region: text.find(':').unwrap_or_default() + 1..text.len(),
            own: vec![range_of(text, "key: str")],
        };
        let child =
            text.find("    def").unwrap_or_default()..text.find("return 1").unwrap_or(0) + 8;
        let cut = cut_children(text, &layout, std::slice::from_ref(&child))
            .unwrap_or_else(|| panic!("cut"));
        assert_eq!(cut.reduced, "class P:\n    key: str\n\n\n\n\n");
        // The agent appends a field and drops the trailing blank lines.
        let edited = "class P:\n    key: str\n    extra: int\n";
        let layout = MemberLayout {
            region: edited.find(':').unwrap_or_default() + 1..edited.len(),
            own: vec![range_of(edited, "key: str"), range_of(edited, "extra: int")],
        };
        let placed = place_children(edited, &layout, &cut.ranks);
        // After the last own member's line, never inside or before it.
        assert_eq!(placed, vec![Some(edited.len())]);

        // A slot that started a line keeps starting one when the gap lost that line break: it
        // goes to the gap's first line start, never onto the header's partial first line.
        let text = "class V:\n    def read(self):\n        return 1\n    tag = 8\n";
        let layout = MemberLayout {
            region: text.find(':').unwrap_or_default()..text.len(),
            own: vec![range_of(text, "tag = 8")],
        };
        let child =
            text.find("    def").unwrap_or_default()..text.find("return 1").unwrap_or(0) + 8;
        let cut = cut_children(text, &layout, std::slice::from_ref(&child))
            .unwrap_or_else(|| panic!("cut"));
        assert_eq!(cut.reduced, "class V:\n\n    tag = 8\n");
        let edited = "class V:\n    tag = 8\n";
        let layout = MemberLayout {
            region: edited.find(':').unwrap_or_default()..edited.len(),
            own: vec![range_of(edited, "tag = 8")],
        };
        assert_eq!(place_children(edited, &layout, &cut.ranks), vec![Some(9)]);
    }

    /// Python methods (cut from their line start up to their last line break): a run of them
    /// leaves ONE line start in the class text, so a stored class that no longer parses (its
    /// layout falls back to the whole text) still places them on their own lines.
    #[test]
    fn a_python_method_run_keeps_its_line_start() {
        let text =
            "class P:\n    def a(self):\n        return 1\n\n    def b(self):\n        return 2\n";
        let a = text.find("    def a").unwrap_or_default()..text.find("return 1").unwrap_or(0) + 8;
        let b = text.find("    def b").unwrap_or_default()..text.find("return 2").unwrap_or(0) + 8;
        let layout = MemberLayout {
            region: text.find(':').unwrap_or_default()..text.len(),
            own: Vec::new(),
        };
        let cut =
            cut_children(text, &layout, &[a.clone(), b.clone()]).unwrap_or_else(|| panic!("cut"));
        assert_eq!(cut.reduced, "class P:\n\n");
        assert_eq!(slot_separator(cut.ranks[1]), "\n\n");
        let whole = MemberLayout {
            region: 0..cut.reduced.len(),
            own: Vec::new(),
        };
        assert_eq!(
            project(&cut.reduced, &whole, &cut.ranks, &[&text[a], &text[b]]),
            text
        );
    }

    #[test]
    #[allow(
        clippy::single_range_in_vec_init,
        reason = "one-range child / own-member lists are the cases under test"
    )]
    fn non_slot_ranks_and_bad_layouts() {
        assert!(!is_slot_rank(0));
        assert!(!is_slot_rank(1024));
        assert!(is_slot_rank(SLOT_RANK_FLAG));
        assert!(!is_slot_rank(SLOT_RANK_FLAG << 1));
        let layout = MemberLayout {
            region: 0..3,
            own: Vec::new(),
        };
        assert_eq!(place_children("abc", &layout, &[7]), vec![None]);
        // A child straddling an own member, or overlapping another child, is not cut.
        let text = "{ a b }";
        let layout = MemberLayout {
            region: 1..6,
            own: vec![2..3],
        };
        assert_eq!(cut_children(text, &layout, &[1..4]), None);
        assert_eq!(cut_children(text, &layout, &[3..5, 4..6]), None);
        // An out-of-range layout places inside the whole text.
        let wild = MemberLayout {
            region: 0..99,
            own: Vec::new(),
        };
        let cut = cut_children(
            "{ x }",
            &MemberLayout {
                region: 1..4,
                own: Vec::new(),
            },
            &[2..3],
        )
        .unwrap_or_else(|| panic!("cut"));
        // Column 1 of the (single-line) gap, now measured from the text start.
        assert_eq!(
            place_children(&cut.reduced, &wild, &cut.ranks),
            vec![Some(1)]
        );
    }
}

// Surgical splice (pure) — `proofs/SACE/Slice.lean::surgical_splice_preserves_untouched`

use super::is_banner_line;
use sace_model::{ProjectedContainer, SymbolId, SymbolMapEntry};
use std::collections::{BTreeMap, BTreeSet};

/// One contiguous chunk of a projected file, in byte order: a `SymbolMap` entry (`symbol_id` is
/// the symbol owning those bytes: a whole declaration, a child, or a fragment of a parent's own
/// text around its children) or a span the map leaves to the container (`None`: imports, header
/// statements, separators).
///
/// These are the units of [`splice_projection`]: the adapter's own AST-driven rendering, so a
/// multi-line `use a::{ … };` / `from a import ( … )`, an `impl` member or a class method is never
/// split or re-assembled from text lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedSegment {
    pub symbol_id: Option<SymbolId>,
    pub text: String,
}

/// The segments of `path` in `proj` ([`ProjectedSegment`]): every map entry, plus each unmapped
/// byte range as a `None` segment, with SACE banner lines ([`is_banner_line`]) and the blank lines
/// right after a leading banner dropped. `None` when `path` is not projected, or its map overlaps
/// itself or leaves the text (the caller falls back to a full projection).
pub fn projected_segments(proj: &ProjectedContainer, path: &str) -> Option<Vec<ProjectedSegment>> {
    segments(proj, path, true)
}

/// Segment a native source projection, including comments that resemble export banners.
pub fn native_projected_segments(
    proj: &ProjectedContainer,
    path: &str,
) -> Option<Vec<ProjectedSegment>> {
    segments(proj, path, false)
}

fn segments(
    proj: &ProjectedContainer,
    path: &str,
    strip_banners: bool,
) -> Option<Vec<ProjectedSegment>> {
    let text = proj.files.get(path)?;
    let mut entries: Vec<&SymbolMapEntry> = proj
        .maps
        .get(path)
        .map(|map| map.iter().collect())
        .unwrap_or_default();
    entries.sort_by_key(|entry| (entry.start_byte, entry.end_byte));
    let mut raw: Vec<(Option<&SymbolId>, &str)> = Vec::with_capacity(entries.len() * 2 + 1);
    let mut cursor = 0;
    for entry in entries {
        if entry.start_byte < cursor || entry.end_byte < entry.start_byte {
            return None;
        }
        raw.push((None, text.get(cursor..entry.start_byte)?));
        raw.push((
            entry.symbol_id.as_ref(),
            text.get(entry.start_byte..entry.end_byte)?,
        ));
        cursor = entry.end_byte;
    }
    raw.push((None, text.get(cursor..)?));

    let mut out: Vec<ProjectedSegment> = Vec::with_capacity(raw.len());
    let mut at_line_start = true;
    let mut skipping_leading_blanks = false;
    let mut emitted = false;
    for (symbol_id, chunk) in raw {
        let mut kept = String::with_capacity(chunk.len());
        for piece in chunk.split_inclusive('\n') {
            let line_start = at_line_start;
            at_line_start = piece.ends_with('\n');
            if strip_banners && line_start && is_banner_line(piece) {
                skipping_leading_blanks = !emitted && kept.is_empty();
                continue;
            }
            if line_start && skipping_leading_blanks && piece.trim().is_empty() {
                continue;
            }
            skipping_leading_blanks = false;
            kept.push_str(piece);
        }
        if kept.is_empty() {
            continue;
        }
        emitted = true;
        if symbol_id.is_none() {
            push_segment(&mut out, None, &kept);
            continue;
        }
        // Whole blank lines around a declaration are layout, not the declaration: they belong to
        // the container, so a symbol aligns by its content whatever separator convention the
        // adapter's map uses (`}\n\n` vs a human file ending in `}\n`).
        let first = kept.find(|c: char| !c.is_whitespace());
        let last = kept.rfind(|c: char| !c.is_whitespace());
        let (lead, trail) = match (first, last) {
            (Some(first), Some(last)) => (
                kept[..first].rfind('\n').map_or(0, |n| n + 1),
                kept[last..].find('\n').map_or(kept.len(), |n| last + n + 1),
            ),
            _ => (0, kept.len()),
        };
        push_segment(&mut out, None, &kept[..lead]);
        push_segment(&mut out, symbol_id, &kept[lead..trail]);
        push_segment(&mut out, None, &kept[trail..]);
    }
    Some(out)
}

/// Append a segment; adjacent unmapped spans are one segment, empty text is dropped.
fn push_segment(out: &mut Vec<ProjectedSegment>, symbol_id: Option<&SymbolId>, text: &str) {
    if text.is_empty() {
        return;
    }
    if symbol_id.is_none()
        && let Some(last) = out.last_mut().filter(|last| last.symbol_id.is_none())
    {
        last.text.push_str(text);
        return;
    }
    out.push(ProjectedSegment {
        symbol_id: symbol_id.cloned(),
        text: text.to_string(),
    });
}

pub(super) fn unique_find(hay: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    let mut hits = hay.match_indices(needle);
    let (first, _) = hits.next()?;
    if hits.next().is_some() {
        return None;
    }
    Some(first)
}

/// Where the base projection's segments sit in the human base file.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Region {
    /// Base segment `.0` is verbatim at bytes `.1` of the base file.
    Aligned(usize, std::ops::Range<usize>),
    /// Base segments `.0` (possibly none) correspond to bytes `.1`, which the human file formats
    /// differently from the projection (or, with no segments, holds and SACE does not model).
    Drift(std::ops::Range<usize>, std::ops::Range<usize>),
}

/// Align `segments` (the base projection) to `text` (the base file) in order: each segment is
/// verbatim at the cursor, or the run of segments up to the next one found exactly once ahead of
/// the cursor is a [`Region::Drift`] over the bytes in between.
fn align_segments(text: &str, segments: &[ProjectedSegment]) -> Vec<Region> {
    fn is_ident_byte_boundary(text: &str, range: std::ops::Range<usize>) -> bool {
        let is_word = |c: char| c.is_alphanumeric() || c == '_';
        let starts_word = text[range.clone()].chars().next().is_some_and(is_word);
        let ends_word = text[range.clone()].chars().next_back().is_some_and(is_word);
        let prev_word = text[..range.start].chars().next_back().is_some_and(is_word);
        let next_word = text[range.end..].chars().next().is_some_and(is_word);
        !(starts_word && prev_word || ends_word && next_word)
    }
    let mut regions = Vec::new();
    let mut cursor = 0;
    let mut index = 0;
    while index < segments.len() {
        let rest = text.get(cursor..).unwrap_or_default();
        let seg = &segments[index];
        let segment = &seg.text;
        if rest.starts_with(segment.as_str())
            && (seg.symbol_id.is_none()
                || is_ident_byte_boundary(text, cursor..cursor + segment.len()))
        {
            regions.push(Region::Aligned(index, cursor..cursor + segment.len()));
            cursor += segment.len();
            index += 1;
            continue;
        }
        let resync = (index..segments.len()).find_map(|next| {
            let candidate = &segments[next];
            unique_find(rest, &candidate.text).and_then(|at| {
                let abs = cursor + at;
                let ok = candidate.symbol_id.is_none()
                    || is_ident_byte_boundary(text, abs..abs + candidate.text.len());
                ok.then_some((next, abs))
            })
        });
        let (next, at) = resync.unwrap_or((segments.len(), text.len()));
        regions.push(Region::Drift(index..next, cursor..at));
        cursor = at;
        index = next;
    }
    if cursor < text.len() {
        regions.push(Region::Drift(
            segments.len()..segments.len(),
            cursor..text.len(),
        ));
    }
    regions
}

/// One step of the base → target segment edit script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SegmentOp {
    /// Base segment kept unchanged.
    Keep(usize),
    /// Base segment removed.
    Delete(usize),
    /// Target segment added.
    Insert(usize),
}

/// Middle sections larger than this (`base × target` segments) are not diffed: the caller falls
/// back to a full projection rather than spend quadratic memory.
const MAX_SEGMENT_DIFF_CELLS: usize = 4_000_000;

/// Longest-common-subsequence edit script between two segment lists (equal = same symbol and same
/// text), with the common prefix / suffix trimmed first.
fn segment_edit_script(
    base: &[ProjectedSegment],
    target: &[ProjectedSegment],
) -> Option<Vec<SegmentOp>> {
    let prefix = base
        .iter()
        .zip(target)
        .take_while(|(left, right)| left == right)
        .count();
    let suffix = base[prefix..]
        .iter()
        .rev()
        .zip(target[prefix..].iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    let left = &base[prefix..base.len() - suffix];
    let right = &target[prefix..target.len() - suffix];
    let width = right.len() + 1;
    if (left.len() + 1).saturating_mul(width) > MAX_SEGMENT_DIFF_CELLS {
        return None;
    }
    // lcs[i * width + j]: LCS length of left[i..] and right[j..].
    let mut lcs = vec![0u32; (left.len() + 1) * width];
    for i in (0..left.len()).rev() {
        for j in (0..right.len()).rev() {
            lcs[i * width + j] = if left[i] == right[j] {
                lcs[(i + 1) * width + j + 1] + 1
            } else {
                lcs[(i + 1) * width + j].max(lcs[i * width + j + 1])
            };
        }
    }
    let mut ops: Vec<SegmentOp> = (0..prefix).map(SegmentOp::Keep).collect();
    let (mut i, mut j) = (0, 0);
    while i < left.len() || j < right.len() {
        if i < left.len() && j < right.len() && left[i] == right[j] {
            ops.push(SegmentOp::Keep(prefix + i));
            i += 1;
            j += 1;
        } else if j == right.len()
            || (i < left.len() && lcs[(i + 1) * width + j] >= lcs[i * width + j + 1])
        {
            ops.push(SegmentOp::Delete(prefix + i));
            i += 1;
        } else {
            ops.push(SegmentOp::Insert(prefix + j));
            j += 1;
        }
    }
    let base_tail = base.len() - suffix;
    ops.extend((0..suffix).map(|k| SegmentOp::Keep(base_tail + k)));
    Some(ops)
}

/// Tokens of a header / statement text as `(start_byte, end_byte, is_identifier)`: maximal
/// identifier runs (any language: `[A-Za-z0-9_$]` plus Unicode alphanumerics), whole quoted
/// literals (`'…'`, `"…"`, `` `…` ``; an unterminated one runs to the end) and every other
/// non-blank char on its own. Quoted literals are opaque, so a module path is never mistaken for a
/// renamed name.
fn header_tokens(line: &str) -> Vec<(usize, usize, bool)> {
    fn is_ident_char(c: char) -> bool {
        c.is_alphanumeric() || c == '_' || c == '$'
    }
    let mut out = Vec::new();
    let mut chars = line.char_indices().peekable();
    while let Some((start, c)) = chars.next() {
        if c.is_whitespace() {
            continue;
        }
        let mut end = start + c.len_utf8();
        if is_ident_char(c) {
            while let Some(&(i, d)) = chars.peek() {
                if !is_ident_char(d) {
                    break;
                }
                end = i + d.len_utf8();
                chars.next();
            }
            out.push((start, end, true));
        } else if matches!(c, '\'' | '"' | '`') {
            let mut escaped = false;
            for (i, d) in chars.by_ref() {
                end = i + d.len_utf8();
                if escaped {
                    escaped = false;
                } else if d == '\\' {
                    escaped = true;
                } else if d == c {
                    break;
                }
            }
            out.push((start, end, false));
        } else {
            out.push((start, end, false));
        }
    }
    out
}

/// `(old, new)` when `after` is `before` with every occurrence of ONE identifier renamed (all
/// other tokens kept as a multiset, so a projection that re-sorts the imported names still
/// pairs), else `None`.
pub(super) fn identifier_rename(before: &str, after: &str) -> Option<(String, String)> {
    let mut delta: BTreeMap<(&str, bool), i64> = BTreeMap::new();
    for (s, e, ident) in header_tokens(before) {
        *delta.entry((&before[s..e], ident)).or_default() += 1;
    }
    for (s, e, ident) in header_tokens(after) {
        *delta.entry((&after[s..e], ident)).or_default() -= 1;
    }
    delta.retain(|_, n| *n != 0);
    let mut old = None;
    let mut new = None;
    for ((tok, ident), n) in delta {
        match (ident, n) {
            (true, n) if n > 0 && old.is_none() => old = Some((tok, n)),
            (true, n) if n < 0 && new.is_none() => new = Some((tok, -n)),
            _ => return None,
        }
    }
    let ((old, removed), (new, added)) = old.zip(new)?;
    (removed == added).then(|| (old.to_string(), new.to_string()))
}

/// A drifted region (`human`, formatted differently from its projection `before`) whose
/// projection became `after` by one identifier rename, renamed in place: every occurrence of the
/// old identifier in `human` (outside quoted literals), only when `human` holds exactly as many as
/// `before`, none of the new one, and `after` none of the old one.
fn rename_in_place(human: &str, before: &str, after: &str) -> Option<String> {
    let (old, new) = identifier_rename(before, after)?;
    let count = |text: &str, name: &str| {
        header_tokens(text)
            .into_iter()
            .filter(|&(s, e, ident)| ident && &text[s..e] == name)
            .count()
    };
    if count(human, &old) != count(before, &old)
        || count(human, &new) != 0
        || count(after, &old) != 0
    {
        return None;
    }
    let mut out = human.to_string();
    for (s, e, ident) in header_tokens(human).into_iter().rev() {
        if ident && human[s..e] == old {
            out.replace_range(s..e, &new);
        }
    }
    Some(out)
}

/// A drifted, container-owned region (imports / header statements the human file orders or
/// formats differently from the projection, e.g. an adapter that sorts imports) whose projection
/// went `before` → `after` by whole added / removed lines, merged into the human bytes: a removed
/// line is dropped where the human file has it, an added line goes right after the human copy of
/// the line it follows in `after` (or before the one it precedes), every other human byte stays.
/// Blank lines are layout and never added or removed, except that a region left with only blank
/// lines is emptied (its content is gone, so is its separator). `None` unless every removed line and every
/// anchor occurs exactly once (the caller then fails closed).
pub(super) fn merge_lines(human: &str, before: &str, after: &str) -> Option<String> {
    fn key(line: &str) -> &str {
        line.trim_end_matches(['\n', '\r'])
    }
    fn counts(text: &str) -> BTreeMap<&str, usize> {
        let mut out = BTreeMap::new();
        for line in text.split_inclusive('\n').map(key) {
            if !line.trim().is_empty() {
                *out.entry(line).or_default() += 1;
            }
        }
        out
    }
    let (in_human, in_before, in_after) = (counts(human), counts(before), counts(after));
    let count = |map: &BTreeMap<&str, usize>, line: &str| map.get(line).copied().unwrap_or(0);
    let unique = |line: &str| count(&in_human, line) == 1 && count(&in_after, line) == 1;
    let mut removed = BTreeSet::new();
    for (&line, &n) in &in_before {
        if n > count(&in_after, line) {
            if n != 1 || count(&in_after, line) != 0 || count(&in_human, line) != 1 {
                return None;
            }
            removed.insert(line);
        }
    }
    let after_lines: Vec<&str> = after.split_inclusive('\n').map(key).collect();
    let is_added = |line: &str| !line.trim().is_empty() && count(&in_before, line) == 0;
    // Added lines grouped by the human line they follow (`true`) or precede (`false`).
    let mut placed: BTreeMap<(&str, bool), Vec<&str>> = BTreeMap::new();
    for (index, &line) in after_lines.iter().enumerate() {
        if !is_added(line) {
            continue;
        }
        if count(&in_after, line) != 1 || count(&in_human, line) != 0 {
            return None;
        }
        let kept = |other: &&&str| !other.trim().is_empty() && !is_added(other);
        let anchor = after_lines[..index]
            .iter()
            .rev()
            .find(kept)
            .map(|&prev| (prev, true))
            .or_else(|| {
                after_lines[index + 1..]
                    .iter()
                    .find(kept)
                    .map(|&next| (next, false))
            })?;
        if !unique(anchor.0) {
            return None;
        }
        placed.entry(anchor).or_default().push(line);
    }
    let mut out = String::with_capacity(human.len() + after.len());
    let mut emitted = 0;
    for line in human.split_inclusive('\n') {
        let k = key(line);
        if let Some(lines) = placed.get(&(k, false)) {
            for added in lines {
                out.push_str(added);
                out.push('\n');
                emitted += 1;
            }
        }
        if removed.contains(k) {
            continue;
        }
        out.push_str(line);
        if let Some(lines) = placed.get(&(k, true)) {
            if !line.ends_with('\n') {
                return None;
            }
            for added in lines {
                out.push_str(added);
                out.push('\n');
                emitted += 1;
            }
        }
    }
    if emitted != placed.values().map(Vec::len).sum::<usize>() {
        return None;
    }
    // Blank lines only separate content: a region whose every line was removed (an import block
    // emptied) takes its separator with it.
    if out.trim().is_empty() {
        out.clear();
    }
    Some(out)
}

/// Splice a container's TARGET projection into its human-authored base file, structurally.
///
/// `base` / `target` are the [`projected_segments`] of the base and target snapshots. The base
/// segments are aligned to `base_text` (`Region`); a segment-level edit script (LCS over
/// `(symbol, text)`) turns base into target; then every kept segment copies its human bytes,
/// deleted segments vanish and inserted segments are emitted at the position the target
/// projection gives them (inside their parent for a child, between the right two statements for an
/// import). Regions the human file formats differently from the projection are copied verbatim
/// when untouched, renamed in place when the change is a pure identifier rename, merged by whole
/// lines when container-owned, and otherwise fail closed (`None`) so callers never clobber
/// concurrent human edits on disk (#307). Human bytes SACE does not model (bytes between aligned
/// segments) are kept.
///
/// When the base projection IS the base file (byte-exact adapters on an imported base), the
/// result is exactly the target projection. `None` when no base segment is found verbatim, line
/// endings are mixed, a drifted region has an unmergeable SACE edit, or the edit script is too
/// large.
pub fn splice_projection(
    base_text: &str,
    base: &[ProjectedSegment],
    target: &[ProjectedSegment],
) -> Option<String> {
    let base_crlf = base_text.contains("\r\n");
    let projected_crlf = base.iter().any(|segment| segment.text.contains('\r'));
    if base_crlf && !projected_crlf {
        // A CRLF checkout of an LF projection: splice on LF, restore CRLF.
        let normalized = base_text.replace("\r\n", "\n");
        // Mixed line endings cannot be restored without altering untouched bytes.
        if normalized.contains('\r')
            || normalized.matches('\n').count() != base_text.matches("\r\n").count()
        {
            return None;
        }
        return splice_projection(&normalized, base, target)
            .map(|out| out.replace("\r\n", "\n").replace('\n', "\r\n"));
    }
    let regions = align_segments(base_text, base);
    // At least one non-blank segment must be found verbatim to anchor the splice.
    if !regions
        .iter()
        .any(|region| matches!(region, Region::Aligned(b, _) if !base[*b].text.trim().is_empty()))
    {
        return None;
    }
    let plan = SplicePlan::new(base, target, &segment_edit_script(base, target)?);
    let mut out = String::with_capacity(base_text.len());
    let mut head_emitted = false;
    for region in regions {
        match region {
            Region::Drift(segments, bytes) if segments.is_empty() => {
                out.push_str(base_text.get(bytes)?);
            }
            Region::Aligned(b, bytes) => {
                if !head_emitted {
                    plan.emit_head(&mut out);
                    head_emitted = true;
                }
                match (plan.kept[b], plan.replaced[b]) {
                    (true, _) => out.push_str(base_text.get(bytes)?),
                    (false, Some(t)) => out.push_str(&target[t].text),
                    (false, None) => {}
                }
                plan.emit_inserts(&mut out, Some(b));
            }
            Region::Drift(segments, bytes) => {
                if !head_emitted {
                    plan.emit_head(&mut out);
                    head_emitted = true;
                }
                let last = segments.end - 1;
                let untouched = segments.clone().all(|b| plan.kept[b])
                    && (segments.start..last).all(|b| !plan.inserts.contains_key(&Some(b)));
                let human = base_text.get(bytes)?;
                if untouched {
                    out.push_str(human);
                } else {
                    let before: String = segments.clone().map(|b| base[b].text.as_str()).collect();
                    let mut after = String::new();
                    for b in segments.clone() {
                        match (plan.kept[b], plan.replaced[b]) {
                            (true, _) => after.push_str(&base[b].text),
                            (false, Some(t)) => after.push_str(&target[t].text),
                            (false, None) => {}
                        }
                        if b != last {
                            plan.emit_inserts(&mut after, Some(b));
                        }
                    }
                    let container_owned = segments.clone().all(|b| base[b].symbol_id.is_none())
                        && plan
                            .region_targets(segments.clone(), last)
                            .all(|t| target[t].symbol_id.is_none());
                    let merged = rename_in_place(human, &before, &after)
                        .or_else(|| {
                            // A synthesized container-owned header absent from disk (e.g. a TS
                            // re-export barrel whose adapter projects an `import` line that the
                            // human file does not carry): a pure identifier rename of that absent
                            // header has no human bytes to rewrite or clobber.
                            (container_owned
                                && human.trim().is_empty()
                                && identifier_rename(&before, &after).is_some())
                            .then(|| human.to_string())
                        })
                        .or_else(|| {
                            container_owned
                                .then(|| merge_lines(human, &before, &after))
                                .flatten()
                        });
                    let Some(text) = merged else {
                        // A drifted region whose SACE edit could not be merged cleanly into
                        // the human bytes (neither in-place identifier rename nor whole-line
                        // header merge succeeded): fail closed instead of clobbering concurrent
                        // human edits on disk (#307).
                        return None;
                    };
                    out.push_str(&text);
                }
                plan.emit_inserts(&mut out, Some(last));
            }
        }
    }
    if !head_emitted {
        plan.emit_inserts(&mut out, None);
    }
    Some(out)
}

/// What happens to each base segment, and where each new target segment goes.
#[derive(Debug)]
struct SplicePlan<'a> {
    target: &'a [ProjectedSegment],
    /// Base segment kept unchanged.
    kept: Vec<bool>,
    /// Base segment rewritten in place as this target segment (same symbol, or the same
    /// container-owned slot, inside one change hunk).
    replaced: Vec<Option<usize>>,
    /// Target segments emitted right after a base segment (`None`: before the first one), in order.
    inserts: BTreeMap<Option<usize>, Vec<usize>>,
}

impl<'a> SplicePlan<'a> {
    fn new(base: &[ProjectedSegment], target: &'a [ProjectedSegment], ops: &[SegmentOp]) -> Self {
        let mut plan = Self {
            target,
            kept: vec![false; base.len()],
            replaced: vec![None; base.len()],
            inserts: BTreeMap::new(),
        };
        // Base position of the previous target segment: a new segment goes right after it.
        let mut anchor = None;
        let mut k = 0;
        while let Some(&op) = ops.get(k) {
            if let SegmentOp::Keep(b) = op {
                plan.kept[b] = true;
                anchor = Some(b);
                k += 1;
                continue;
            }
            // One change hunk: every op up to the next `Keep`.
            let end = ops[k..]
                .iter()
                .position(|op| matches!(op, SegmentOp::Keep(..)))
                .map_or(ops.len(), |n| k + n);
            let hunk = &ops[k..end];
            let inserted: Vec<usize> = hunk
                .iter()
                .filter_map(|op| match op {
                    SegmentOp::Insert(t) => Some(*t),
                    _ => None,
                })
                .collect();
            // Pair each deleted segment, in order, with the next inserted segment owned by the
            // same symbol (or both container-owned): an in-place rewrite. Pairs never cross.
            let mut paired: BTreeMap<usize, usize> = BTreeMap::new();
            let mut floor = 0;
            for op in hunk {
                let SegmentOp::Delete(b) = *op else { continue };
                if let Some(&t) = inserted
                    .iter()
                    .find(|&&t| t >= floor && target[t].symbol_id == base[b].symbol_id)
                {
                    paired.insert(t, b);
                    plan.replaced[b] = Some(t);
                    floor = t + 1;
                }
            }
            for t in inserted {
                match paired.get(&t) {
                    Some(&b) => anchor = Some(b),
                    None => plan.inserts.entry(anchor).or_default().push(t),
                }
            }
            k = end;
        }
        plan
    }

    /// Target segments rendered inside a drifted region over base segments `segments` (whose last
    /// is `last`): in-place rewrites plus inserts anchored before the region's end.
    fn region_targets(
        &self,
        segments: std::ops::Range<usize>,
        last: usize,
    ) -> impl Iterator<Item = usize> + '_ {
        segments.flat_map(move |b| {
            let inserted = if b == last {
                &[][..]
            } else {
                self.inserts
                    .get(&Some(b))
                    .map(Vec::as_slice)
                    .unwrap_or_default()
            };
            self.replaced[b].into_iter().chain(inserted.iter().copied())
        })
    }

    /// The target segments that go before every base segment, followed by human content. A new
    /// header block there (only container-owned segments: imports added to a file that had none)
    /// has no human separator to keep, and the adapter's own blank-line convention after a header
    /// (one line in TS / Rust, two in PEP 8 Python) is not the human file's: it is separated from
    /// the existing code by exactly one blank line, as a header block always was by surgical export.
    fn emit_head(&self, out: &mut String) {
        let head = self
            .inserts
            .get(&None)
            .map(Vec::as_slice)
            .unwrap_or_default();
        if head.is_empty() || head.iter().any(|&t| self.target[t].symbol_id.is_some()) {
            self.emit_inserts(out, None);
            return;
        }
        let mut block = String::new();
        self.emit_inserts(&mut block, None);
        let content = block.trim_end();
        if content.is_empty() {
            return;
        }
        let trailing = &block[content.len()..];
        out.push_str(content);
        out.push_str(match trailing.matches('\n').count() {
            0 | 1 => trailing,
            _ if trailing.contains('\r') => "\r\n\r\n",
            _ => "\n\n",
        });
    }

    fn emit_inserts(&self, out: &mut String, anchor: Option<usize>) {
        for &t in self
            .inserts
            .get(&anchor)
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            out.push_str(&self.target[t].text);
        }
    }
}

/// Remove every SACE banner line ([`is_banner_line`]) from a projected file, plus the blank
/// separator lines that directly follow a banner at the very top of the file (so a brand-new
/// file starts with its first real line, not with leftover generated spacing). Source lines
/// that merely MENTION the marker (a string literal, a constant, an assertion) are kept.
pub fn strip_banner(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut skipping_leading_blanks = false;
    for line in text.split_inclusive('\n') {
        if is_banner_line(line) {
            skipping_leading_blanks = out.is_empty();
            continue;
        }
        if skipping_leading_blanks && line.trim().is_empty() {
            continue;
        }
        skipping_leading_blanks = false;
        out.push_str(line);
    }
    out
}

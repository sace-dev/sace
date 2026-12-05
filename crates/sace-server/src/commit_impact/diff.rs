use super::{DiffLine, DiffLineKind, line_count};

const CONTEXT_LINES: usize = 2;
const MAX_DIFF_LINES: usize = 400;
const WHOLE_BODY_LINES: usize = 200;
const CALLER_SNIPPET_LINES: usize = 12;
const LINE_CELL_LIMIT: usize = 1_000_000;
const TOKEN_CELL_LIMIT: usize = 40_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditOp {
    Keep,
    Delete,
    Insert,
}

/// Longest-common-subsequence edit script of `old -> new`. The common prefix and suffix are
/// trimmed first; a middle larger than `cell_limit` cells degrades to delete-all + insert-all.
fn lcs_ops<T: PartialEq>(old: &[T], new: &[T], cell_limit: usize) -> Vec<EditOp> {
    let prefix = old
        .iter()
        .zip(new)
        .take_while(|(left, right)| left == right)
        .count();
    let old_rest = old.get(prefix..).unwrap_or_default();
    let new_rest = new.get(prefix..).unwrap_or_default();
    let suffix = old_rest
        .iter()
        .rev()
        .zip(new_rest.iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    let old_mid = old_rest
        .get(..old_rest.len().saturating_sub(suffix))
        .unwrap_or_default();
    let new_mid = new_rest
        .get(..new_rest.len().saturating_sub(suffix))
        .unwrap_or_default();
    let mut ops = vec![EditOp::Keep; prefix];
    if old_mid.len().saturating_mul(new_mid.len()) > cell_limit {
        ops.resize(ops.len() + old_mid.len(), EditOp::Delete);
        ops.resize(ops.len() + new_mid.len(), EditOp::Insert);
    } else {
        ops.extend(lcs_table_ops(old_mid, new_mid));
    }
    ops.resize(ops.len() + suffix, EditOp::Keep);
    ops
}

fn table_at(table: &[u32], index: usize) -> u32 {
    table.get(index).copied().unwrap_or_default()
}

/// Exact LCS edit script via a suffix dynamic-programming table.
fn lcs_table_ops<T: PartialEq>(old: &[T], new: &[T]) -> Vec<EditOp> {
    let width = new.len() + 1;
    let mut table = vec![0_u32; (old.len() + 1) * width];
    for (row, left) in old.iter().enumerate().rev() {
        for (column, right) in new.iter().enumerate().rev() {
            let value = if left == right {
                table_at(&table, (row + 1) * width + column + 1).saturating_add(1)
            } else {
                table_at(&table, (row + 1) * width + column)
                    .max(table_at(&table, row * width + column + 1))
            };
            if let Some(slot) = table.get_mut(row * width + column) {
                *slot = value;
            }
        }
    }
    let mut ops = Vec::with_capacity(old.len() + new.len());
    let (mut row, mut column) = (0, 0);
    while row < old.len() && column < new.len() {
        if old.get(row) == new.get(column) {
            ops.push(EditOp::Keep);
            row += 1;
            column += 1;
        } else if table_at(&table, (row + 1) * width + column)
            >= table_at(&table, row * width + column + 1)
        {
            ops.push(EditOp::Delete);
            row += 1;
        } else {
            ops.push(EditOp::Insert);
            column += 1;
        }
    }
    ops.resize(ops.len() + (old.len() - row), EditOp::Delete);
    ops.resize(ops.len() + (new.len() - column), EditOp::Insert);
    ops
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CharClass {
    Word,
    Space,
    Punct,
}

fn char_class(ch: char) -> CharClass {
    if ch.is_alphanumeric() || ch == '_' {
        CharClass::Word
    } else if ch.is_whitespace() {
        CharClass::Space
    } else {
        CharClass::Punct
    }
}

/// A word, whitespace run or punctuation char of a line, with `[start, end)` char offsets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Token<'a> {
    start: usize,
    end: usize,
    text: &'a str,
}

fn tokenize(line: &str) -> Vec<Token<'_>> {
    let mut tokens = Vec::new();
    let mut open: Option<(CharClass, usize, usize)> = None;
    let mut chars = 0;
    for (offset, (byte, ch)) in line.char_indices().enumerate() {
        chars = offset + 1;
        let class = char_class(ch);
        if let Some((open_class, start_byte, start_char)) = open {
            if open_class == class && class != CharClass::Punct {
                continue;
            }
            tokens.push(Token {
                start: start_char,
                end: offset,
                text: line.get(start_byte..byte).unwrap_or_default(),
            });
        }
        open = Some((class, byte, offset));
    }
    if let Some((_, start_byte, start_char)) = open {
        tokens.push(Token {
            start: start_char,
            end: chars,
            text: line.get(start_byte..).unwrap_or_default(),
        });
    }
    tokens
}

fn push_mark(marks: &mut Vec<[usize; 2]>, token: &Token<'_>) {
    if token.text.trim().is_empty() {
        return;
    }
    if let Some(last) = marks.last_mut().filter(|last| token.start <= last[1] + 1) {
        last[1] = token.end;
        return;
    }
    marks.push([token.start, token.end]);
}

fn whole_line_mark(line: &str) -> Vec<[usize; 2]> {
    let lead = line.chars().take_while(|ch| ch.is_whitespace()).count();
    let len = line.chars().count();
    if lead < len {
        vec![[lead, len]]
    } else {
        Vec::new()
    }
}

/// Char-offset ranges of the tokens that differ between a paired `del` / `add` line.
fn token_highlights(old: &str, new: &str) -> (Vec<[usize; 2]>, Vec<[usize; 2]>) {
    let old_tokens = tokenize(old);
    let new_tokens = tokenize(new);
    if old_tokens.len().saturating_mul(new_tokens.len()) > TOKEN_CELL_LIMIT {
        return (whole_line_mark(old), whole_line_mark(new));
    }
    let old_texts: Vec<&str> = old_tokens.iter().map(|token| token.text).collect();
    let new_texts: Vec<&str> = new_tokens.iter().map(|token| token.text).collect();
    let (mut old_marks, mut new_marks) = (Vec::new(), Vec::new());
    let (mut old_iter, mut new_iter) = (old_tokens.iter(), new_tokens.iter());
    for op in lcs_ops(&old_texts, &new_texts, TOKEN_CELL_LIMIT) {
        match op {
            EditOp::Keep => {
                old_iter.next();
                new_iter.next();
            }
            EditOp::Delete => {
                if let Some(token) = old_iter.next() {
                    push_mark(&mut old_marks, token);
                }
            }
            EditOp::Insert => {
                if let Some(token) = new_iter.next() {
                    push_mark(&mut new_marks, token);
                }
            }
        }
    }
    (old_marks, new_marks)
}

/// Pair the k-th `del` with the k-th `add` of each replace block and highlight their tokens.
fn highlight_pairs(lines: &mut [DiffLine]) {
    let mut start = 0;
    while start < lines.len() {
        let dels = lines
            .iter()
            .skip(start)
            .take_while(|line| line.kind == DiffLineKind::Del)
            .count();
        if dels == 0 {
            start += 1;
            continue;
        }
        let adds = lines
            .iter()
            .skip(start + dels)
            .take_while(|line| line.kind == DiffLineKind::Add)
            .count();
        for offset in 0..dels.min(adds) {
            let (old_index, new_index) = (start + offset, start + dels + offset);
            let Some(old_text) = lines.get(old_index).map(|line| line.text.clone()) else {
                continue;
            };
            let Some(new_text) = lines.get(new_index).map(|line| line.text.clone()) else {
                continue;
            };
            let (old_marks, new_marks) = token_highlights(&old_text, &new_text);
            if let Some(line) = lines.get_mut(old_index) {
                line.highlights = old_marks;
            }
            if let Some(line) = lines.get_mut(new_index) {
                line.highlights = new_marks;
            }
        }
        start += dels + adds;
    }
}

/// Full line-level LCS diff of two bodies (every line, no context collapsing yet).
fn line_diff(old: &str, new: &str) -> Vec<DiffLine> {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let mut lines = Vec::with_capacity(old_lines.len().max(new_lines.len()));
    let (mut old_iter, mut new_iter) = (old_lines.iter(), new_lines.iter());
    for op in lcs_ops(&old_lines, &new_lines, LINE_CELL_LIMIT) {
        let (kind, text) = match op {
            EditOp::Keep => {
                old_iter.next();
                (DiffLineKind::Ctx, new_iter.next())
            }
            EditOp::Delete => (DiffLineKind::Del, old_iter.next()),
            EditOp::Insert => (DiffLineKind::Add, new_iter.next()),
        };
        lines.push(DiffLine::new(kind, text.copied().unwrap_or_default()));
    }
    highlight_pairs(&mut lines);
    lines
}

fn is_change(line: &DiffLine) -> bool {
    matches!(line.kind, DiffLineKind::Del | DiffLineKind::Add)
}

/// Keep `context` lines around each change and fold every other unchanged run into a `gap`
/// line. Identical bodies yield no lines at all.
fn collapse_context(lines: Vec<DiffLine>, context: usize) -> Vec<DiffLine> {
    if !lines.iter().any(is_change) {
        return Vec::new();
    }
    let mut keep = vec![false; lines.len()];
    for (index, line) in lines.iter().enumerate() {
        if is_change(line) {
            let low = index.saturating_sub(context);
            let high = (index + context + 1).min(lines.len());
            for flag in keep.iter_mut().take(high).skip(low) {
                *flag = true;
            }
        }
    }
    let mut collapsed = Vec::new();
    let mut hidden = 0;
    for (line, kept) in lines.into_iter().zip(keep) {
        if kept {
            if hidden > 0 {
                collapsed.push(DiffLine::gap(hidden, "unchanged"));
                hidden = 0;
            }
            collapsed.push(line);
        } else {
            hidden += 1;
        }
    }
    if hidden > 0 {
        collapsed.push(DiffLine::gap(hidden, "unchanged"));
    }
    collapsed
}

fn cap_lines(mut lines: Vec<DiffLine>, max: usize) -> Vec<DiffLine> {
    if lines.len() > max {
        let rest = lines.len() - max;
        lines.truncate(max);
        lines.push(DiffLine::gap(rest, "more"));
    }
    lines
}

/// A whole added / removed body as clean `add` / `del` lines, capped at `WHOLE_BODY_LINES`.
fn whole_body(kind: DiffLineKind, body: &str) -> Vec<DiffLine> {
    let total = line_count(body);
    let mut lines: Vec<DiffLine> = body
        .lines()
        .take(WHOLE_BODY_LINES)
        .map(|text| DiffLine::new(kind, text))
        .collect();
    if total > WHOLE_BODY_LINES {
        lines.push(DiffLine::gap(total - WHOLE_BODY_LINES, "more"));
    }
    lines
}

/// SACE-native `diff_lines` of one symbol body: real LCS hunks with context and gaps, or the
/// whole body for an added / removed symbol. Never emits Git `@@` headers.
pub(crate) fn symbol_diff_lines(old: Option<&str>, new: Option<&str>) -> Vec<DiffLine> {
    match (old, new) {
        (Some(old), Some(new)) => cap_lines(
            collapse_context(line_diff(old, new), CONTEXT_LINES),
            MAX_DIFF_LINES,
        ),
        (None, Some(new)) => whole_body(DiffLineKind::Add, new),
        (Some(old), None) => whole_body(DiffLineKind::Del, old),
        (None, None) => Vec::new(),
    }
}

/// At most `CALLER_SNIPPET_LINES` diff lines of a caller, centred on the first changed line
/// that mentions one of the `focus` names (else on the first change).
pub(super) fn caller_snippet(old: &str, new: &str, focus: &[&str]) -> Vec<DiffLine> {
    let lines = collapse_context(line_diff(old, new), CONTEXT_LINES);
    if lines.len() <= CALLER_SNIPPET_LINES {
        return lines;
    }
    let anchor = lines
        .iter()
        .position(|line| {
            is_change(line)
                && focus
                    .iter()
                    .any(|name| !name.is_empty() && line.text.contains(name))
        })
        .or_else(|| lines.iter().position(is_change))
        .unwrap_or_default();
    let start = anchor
        .saturating_sub(CALLER_SNIPPET_LINES / 3)
        .min(lines.len().saturating_sub(CALLER_SNIPPET_LINES));
    lines
        .into_iter()
        .skip(start)
        .take(CALLER_SNIPPET_LINES)
        .collect()
}

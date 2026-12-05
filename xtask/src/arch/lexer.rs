//! Lexical views, Rust comment/literal classification, and `#[cfg(test)]` scope parsing for
//! `cargo xtask check-architecture`.

use std::collections::BTreeSet;

/// Three same-shaped views of a Rust file (newlines kept, so line numbers match): `code` with
/// comments and literal contents blanked to spaces, and `strings` / `comments` holding only
/// string-literal contents / comments (everything else becomes `\0`, so separate literals never
/// join into one needle).
#[derive(Debug, Default)]
pub(super) struct RustViews {
    pub(super) code: String,
    pub(super) strings: String,
    pub(super) comments: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Code,
    Comment,
    Literal,
}

pub(super) fn rust_views(src: &str) -> RustViews {
    let chars: Vec<char> = src.chars().collect();
    let kinds = classify(&chars);
    let mut views = RustViews::default();
    for (&c, &kind) in chars.iter().zip(&kinds) {
        if c == '\n' || c == '\r' {
            views.code.push(c);
            views.strings.push(c);
            views.comments.push(c);
            continue;
        }
        let pick = |want: Kind, blank: char| if kind == want { c } else { blank };
        views.code.push(pick(Kind::Code, ' '));
        views.strings.push(pick(Kind::Literal, '\0'));
        views.comments.push(pick(Kind::Comment, '\0'));
    }
    views
}

/// Classify every char as code, comment, or string / char literal content (delimiters are code).
fn classify(chars: &[char]) -> Vec<Kind> {
    let mut kinds = vec![Kind::Code; chars.len()];
    let at = |k: usize| chars.get(k).copied();
    let mut i = 0;
    while i < chars.len() {
        match (chars[i], at(i + 1)) {
            ('/', Some('/')) => {
                let end = chars[i..]
                    .iter()
                    .position(|&c| c == '\n')
                    .map_or(chars.len(), |p| i + p);
                kinds[i..end].fill(Kind::Comment);
                i = end;
            }
            ('/', Some('*')) => {
                let end = block_comment_end(chars, i);
                kinds[i..end].fill(Kind::Comment);
                i = end;
            }
            ('"', _) => {
                let end = string_end(chars, i + 1);
                kinds[i + 1..end].fill(Kind::Literal);
                i = end + 1;
            }
            ('r', Some('"' | '#')) if raw_prefix_ok(chars, i) => {
                let quote = i + 1 + chars[i + 1..].iter().take_while(|&&c| c == '#').count();
                if at(quote) == Some('"') {
                    let hashes = quote - i - 1;
                    let end = raw_string_end(chars, quote + 1, hashes);
                    kinds[quote + 1..end].fill(Kind::Literal);
                    i = end + 1 + hashes;
                } else {
                    i += 1; // raw identifier `r#name`
                }
            }
            ('\'', _) => match char_literal_end(chars, i) {
                Some(end) => {
                    kinds[i + 1..end].fill(Kind::Literal);
                    i = end + 1;
                }
                None => i += 1, // lifetime
            },
            _ => i += 1,
        }
    }
    kinds
}

pub(super) fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `r` at `i` starts a raw string (`r"`, `r#"`, `br"`) rather than ending an identifier.
fn raw_prefix_ok(chars: &[char], i: usize) -> bool {
    match i.checked_sub(1).map(|p| chars[p]) {
        None => true,
        Some('b' | 'c') => i < 2 || !is_ident(chars[i - 2]),
        Some(p) => !is_ident(p),
    }
}

/// Index just past the (nested) block comment starting at `start`.
fn block_comment_end(chars: &[char], start: usize) -> usize {
    let mut depth = 0usize;
    let mut i = start;
    while i < chars.len() {
        match (chars[i], chars.get(i + 1).copied()) {
            ('/', Some('*')) => {
                depth += 1;
                i += 2;
            }
            ('*', Some('/')) => {
                depth -= 1;
                i += 2;
                if depth == 0 {
                    return i;
                }
            }
            _ => i += 1,
        }
    }
    chars.len()
}

/// Index of the closing `"` of a string whose content starts at `start` (or the end of input).
fn string_end(chars: &[char], start: usize) -> usize {
    let mut i = start;
    while i < chars.len() {
        match chars[i] {
            '\\' => i += 2,
            '"' => return i,
            _ => i += 1,
        }
    }
    chars.len()
}

/// Index of the `"` that, followed by `hashes` `#`s, closes a raw string.
fn raw_string_end(chars: &[char], start: usize, hashes: usize) -> usize {
    (start..chars.len())
        .find(|&i| chars[i] == '"' && (1..=hashes).all(|h| chars.get(i + h).copied() == Some('#')))
        .unwrap_or(chars.len())
}

/// Index of the closing `'` of a char literal at `start`, or `None` for a lifetime.
fn char_literal_end(chars: &[char], start: usize) -> Option<usize> {
    match chars.get(start + 1).copied() {
        Some('\\') => (start + 3..chars.len().min(start + 12)).find(|&i| chars[i] == '\''),
        Some(c) if c != '\'' && chars.get(start + 2).copied() == Some('\'') => Some(start + 2),
        _ => None,
    }
}

/// 1-based lines covered by `#[cfg(test)]`-gated items, and the names of out-of-line
/// `#[cfg(test)] mod name;` modules. An inner `#![cfg(test)]` marks the whole file.
pub(super) fn test_scope(code: &str) -> (BTreeSet<usize>, Vec<String>) {
    let chars: Vec<char> = code.chars().collect();
    let line_of = |pos: usize| 1 + chars[..pos].iter().filter(|&&c| c == '\n').count();
    let last_line = line_of(chars.len());
    let mut lines = BTreeSet::new();
    let mut mods = Vec::new();
    let mut i = 0;
    while i + 1 < chars.len() {
        if chars[i] != '#' {
            i += 1;
            continue;
        }
        let inner = chars[i + 1] == '!';
        let open = if inner { i + 2 } else { i + 1 };
        if chars.get(open).copied() != Some('[') {
            i += 1;
            continue;
        }
        let attr_end = matching_close(&chars, open);
        let attr: String = chars[open..attr_end]
            .iter()
            .filter(|c| !c.is_whitespace())
            .collect();
        if !is_test_cfg(&attr) {
            i = attr_end;
            continue;
        }
        if inner {
            lines.extend(1..=last_line);
            return (lines, mods);
        }
        let item_end = item_end(&chars, attr_end);
        let item: String = chars[attr_end..item_end].iter().collect();
        if let Some(name) = out_of_line_mod(&item) {
            mods.push(name);
        }
        lines.extend(line_of(i)..=line_of(item_end.saturating_sub(1).max(i)));
        i = item_end;
    }
    (lines, mods)
}

/// `[cfg(test)]` or `[cfg(all(test, ...))]`, whitespace removed.
fn is_test_cfg(attr: &str) -> bool {
    attr == "[cfg(test)]" || attr.starts_with("[cfg(all(test,") || attr == "[cfg(all(test))]"
}

/// Index just past the bracket that closes the one at `open` (or the end of input).
pub(super) fn matching_close(chars: &[char], open: usize) -> usize {
    let mut depth = 0usize;
    for (i, &c) in chars.iter().enumerate().skip(open) {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
    }
    chars.len()
}

/// Index just past the item that starts at `from` (after its attribute): skips further
/// attributes, then ends at a top-level `;` or the `}` matching the item's first `{`.
pub(super) fn item_end(chars: &[char], from: usize) -> usize {
    let mut depth = 0usize;
    let mut i = from;
    while i < chars.len() {
        match chars[i] {
            '#' if depth == 0 && chars.get(i + 1).copied() == Some('[') => {
                i = matching_close(chars, i + 1);
                continue;
            }
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            '{' => return matching_close(chars, i),
            ';' if depth == 0 => return i + 1,
            _ => {}
        }
        i += 1;
    }
    chars.len()
}

/// `name` of an item text `mod name;` / `pub(crate) mod name;`.
pub(super) fn out_of_line_mod(item: &str) -> Option<String> {
    let item = item.trim();
    let body = item.strip_suffix(';')?;
    let mut words = body.split_whitespace();
    let mut word = words.next()?;
    if word.starts_with("pub") {
        word = words.next()?;
    }
    if word != "mod" {
        return None;
    }
    let name = words.next()?;
    (words.next().is_none() && name.chars().all(is_ident)).then(|| name.to_string())
}

/// Byte offsets of whole-word occurrences of `word` in `line`.
pub(super) fn word_positions(line: &str, word: &str) -> Vec<usize> {
    let chars: Vec<char> = line.chars().collect();
    char_word_positions(&chars, word)
}

/// Char indices of occurrences of `word` in `chars` not glued to identifier chars.
pub(super) fn char_word_positions(chars: &[char], word: &str) -> Vec<usize> {
    let word: Vec<char> = word.chars().collect();
    if word.is_empty() || chars.len() < word.len() {
        return Vec::new();
    }
    (0..=chars.len() - word.len())
        .filter(|&i| chars[i..i + word.len()] == word[..])
        .filter(|&i| i == 0 || !is_ident(chars[i - 1]))
        .filter(|&i| chars.get(i + word.len()).is_none_or(|&c| !is_ident(c)))
        .collect()
}

pub(super) fn source_line(code: &[char], pos: usize) -> usize {
    1 + code[..pos].iter().filter(|&&c| c == '\n').count()
}

pub(super) fn match_token(code: &[char], start: usize, token: &str) -> Option<usize> {
    let start = start
        + code[start..]
            .iter()
            .take_while(|c| c.is_whitespace())
            .count();
    let mut chars = code[start..].iter().copied();
    token
        .chars()
        .all(|c| chars.next() == Some(c))
        .then_some(start + token.len())
}

pub(super) fn string_value(literal: &str) -> Option<&str> {
    let quoted = if let Some(raw) = literal.strip_prefix('r') {
        let after_hashes = raw.trim_start_matches('#');
        after_hashes.strip_suffix(&raw[..raw.len() - after_hashes.len()])?
    } else {
        literal
    };
    quoted.strip_prefix('"')?.strip_suffix('"')
}

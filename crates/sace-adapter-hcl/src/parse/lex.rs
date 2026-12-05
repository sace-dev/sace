use super::{TokKind, Token};

/// Byte offset of the next `\n` at or after `from` (or the input length).
pub(super) fn line_end(b: &[u8], from: usize) -> usize {
    b.get(from..)
        .and_then(|rest| rest.iter().position(|c| *c == b'\n'))
        .map_or(b.len(), |p| from + p)
}

/// End of a `/* */` comment whose body starts at `from`: `(end, unclosed)`.
fn block_comment_end(b: &[u8], from: usize) -> (usize, bool) {
    b.get(from..)
        .and_then(|rest| rest.windows(2).position(|w| w == b"*/"))
        .map_or((b.len(), true), |p| (from + p + 2, false))
}

fn is_ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
}

fn is_ident_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'-' || c >= 0x80
}

/// A frame of the quoted-template scanner.
#[derive(Debug, Clone, Copy)]
enum Frame {
    /// Inside `"..."` literal text.
    Str,
    /// Inside `${ ... }` / `%{ ... }` with this many open braces.
    Interp(usize),
}

/// Scan a quoted template whose opening `"` ends right before `from`: `(end, unclosed)`.
/// A literal newline ends an unclosed string; newlines are allowed inside `${...}`.
fn scan_template(b: &[u8], from: usize) -> (usize, bool) {
    let mut stack = vec![Frame::Str];
    let mut i = from;
    while let Some(top) = stack.last().copied() {
        let Some(&c) = b.get(i) else {
            return (b.len(), true);
        };
        let next = b.get(i + 1).copied();
        match top {
            Frame::Str => match c {
                b'\\' => {
                    i += if matches!(next, None | Some(b'\n')) {
                        1
                    } else {
                        2
                    }
                }
                b'"' => {
                    stack.pop();
                    i += 1;
                }
                b'\n' => return (i, true),
                b'$' | b'%' if next == Some(c) && b.get(i + 2) == Some(&b'{') => i += 3,
                b'$' | b'%' if next == Some(b'{') => {
                    stack.push(Frame::Interp(1));
                    i += 2;
                }
                _ => i += 1,
            },
            Frame::Interp(depth) => match c {
                b'"' => {
                    stack.push(Frame::Str);
                    i += 1;
                }
                b'{' => {
                    stack.pop();
                    stack.push(Frame::Interp(depth + 1));
                    i += 1;
                }
                b'}' => {
                    stack.pop();
                    if depth > 1 {
                        stack.push(Frame::Interp(depth - 1));
                    }
                    i += 1;
                }
                b'#' => i = line_end(b, i),
                b'/' if next == Some(b'/') => i = line_end(b, i),
                b'/' if next == Some(b'*') => {
                    let (end, unclosed) = block_comment_end(b, i + 2);
                    if unclosed {
                        return (end, true);
                    }
                    i = end;
                }
                _ => i += 1,
            },
        }
    }
    (i, false)
}

/// If `<<` at `at` opens a heredoc, return `(end, unclosed)` of the whole heredoc.
fn scan_heredoc(b: &[u8], at: usize) -> Option<(usize, bool)> {
    let mut i = at + 2;
    if b.get(i) == Some(&b'-') {
        i += 1;
    }
    let marker_start = i;
    if !b.get(i).is_some_and(|c| is_ident_start(*c)) {
        return None;
    }
    while b.get(i).is_some_and(|c| is_ident_byte(*c)) {
        i += 1;
    }
    let marker = b.get(marker_start..i)?;
    if b.get(i) == Some(&b'\r') {
        i += 1;
    }
    if b.get(i) != Some(&b'\n') {
        return None;
    }
    let mut line_start = i + 1;
    while line_start < b.len() {
        let end = line_end(b, line_start);
        let line = b.get(line_start..end).unwrap_or_default();
        let indent = line
            .iter()
            .take_while(|c| matches!(c, b' ' | b'\t'))
            .count();
        let rest = line.get(indent..).unwrap_or_default();
        let trimmed_len = rest
            .iter()
            .rposition(|c| !matches!(c, b' ' | b'\t' | b'\r'))
            .map_or(0, |p| p + 1);
        if rest.get(..trimmed_len) == Some(marker) {
            return Some((line_start + indent + trimmed_len, false));
        }
        line_start = end + 1;
    }
    Some((b.len(), true))
}

/// End of a numeric literal starting with a digit at `from`.
fn scan_number(b: &[u8], from: usize) -> usize {
    let digits = |mut i: usize| {
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        i
    };
    let mut i = digits(from);
    if b.get(i) == Some(&b'.') && b.get(i + 1).is_some_and(u8::is_ascii_digit) {
        i = digits(i + 1);
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        let mut j = i + 1;
        if matches!(b.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        if b.get(j).is_some_and(u8::is_ascii_digit) {
            i = digits(j);
        }
    }
    i
}

/// Split `text` into tokens whose spans tile it exactly.
pub fn lex(text: &str) -> Vec<Token> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    if text.starts_with('\u{feff}') {
        out.push(Token {
            kind: TokKind::Space,
            start: 0,
            end: 3,
            unclosed: false,
        });
        i = 3;
    }
    while let Some(&c) = b.get(i) {
        let next = b.get(i + 1).copied();
        let mut unclosed = false;
        let (kind, end) = match c {
            b'\n' => (TokKind::Newline, i + 1),
            b' ' | b'\t' | b'\r' => {
                let run = b
                    .get(i..)
                    .unwrap_or_default()
                    .iter()
                    .take_while(|c| matches!(c, b' ' | b'\t' | b'\r'))
                    .count();
                (TokKind::Space, i + run)
            }
            b'#' => (TokKind::LineComment, line_end(b, i)),
            b'/' if next == Some(b'/') => (TokKind::LineComment, line_end(b, i)),
            b'/' if next == Some(b'*') => {
                let (end, open) = block_comment_end(b, i + 2);
                unclosed = open;
                (TokKind::BlockComment, end)
            }
            b'"' => {
                let (end, open) = scan_template(b, i + 1);
                unclosed = open;
                (TokKind::Str, end)
            }
            b'<' if next == Some(b'<') => match scan_heredoc(b, i) {
                Some((end, open)) => {
                    unclosed = open;
                    (TokKind::Heredoc, end)
                }
                None => (TokKind::Punct, i + 2),
            },
            b'0'..=b'9' => (TokKind::Number, scan_number(b, i)),
            _ if is_ident_start(c) => {
                let run = b
                    .get(i..)
                    .unwrap_or_default()
                    .iter()
                    .take_while(|c| is_ident_byte(**c))
                    .count();
                (TokKind::Ident, i + run)
            }
            b'{' => (TokKind::LBrace, i + 1),
            b'}' => (TokKind::RBrace, i + 1),
            b'[' => (TokKind::LBrack, i + 1),
            b']' => (TokKind::RBrack, i + 1),
            b'(' => (TokKind::LParen, i + 1),
            b')' => (TokKind::RParen, i + 1),
            b'=' if matches!(next, Some(b'=' | b'>')) => (TokKind::Punct, i + 2),
            b'=' => (TokKind::Equals, i + 1),
            b'!' | b'<' | b'>' if next == Some(b'=') => (TokKind::Punct, i + 2),
            b'&' | b'|' if next == Some(c) => (TokKind::Punct, i + 2),
            b'.' if next == Some(b'.') && b.get(i + 2) == Some(&b'.') => (TokKind::Punct, i + 3),
            b'.' | b',' | b'?' | b':' | b'+' | b'-' | b'*' | b'/' | b'%' | b'!' | b'<' | b'>' => {
                (TokKind::Punct, i + 1)
            }
            _ => (TokKind::Invalid, i + 1),
        };
        let end = end.clamp(i + 1, b.len());
        out.push(Token {
            kind,
            start: i,
            end,
            unclosed,
        });
        i = end;
    }
    out
}

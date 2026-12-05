//! Delimiter scanning shared by Angular template lexing and fact extraction.

use crate::check::Issue;
use crate::lexer::{Kind, Lexed};

pub(crate) fn ident(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$')
}

pub(crate) fn regex_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut class = false;
    let mut i = start + 1;
    while let Some(&byte) = bytes.get(i) {
        match byte {
            b'\\' => i += 1,
            b'\n' | b'\r' => return None,
            b'[' => class = true,
            b']' => class = false,
            b'/' if !class => {
                i += 1;
                while bytes.get(i).is_some_and(u8::is_ascii_alphabetic) {
                    i += 1;
                }
                return Some(i);
            }
            _ => {}
        }
        i += 1;
    }
    None
}

pub(crate) fn can_start_regex(prev: u8) -> bool {
    matches!(
        prev,
        0 | b'(' | b'[' | b'{' | b'=' | b'!' | b':' | b',' | b'?' | b'&' | b'|' | b'>' | b';'
    )
}

pub(crate) fn quote_end(text: &str, start: usize) -> usize {
    quote_end_at(text, start, 0)
}

fn quote_end_at(text: &str, start: usize, nesting: usize) -> usize {
    let bytes = text.as_bytes();
    let quote = bytes[start];
    let mut i = start + 1;
    while let Some(&byte) = bytes.get(i) {
        if byte == quote {
            return i + 1;
        }
        if byte == b'\\' {
            i += 2;
        } else if quote == b'`' && bytes[i..].starts_with(b"${") && nesting < 64 {
            let Some(end) = delimiter_at(text, i + 2, "}", nesting + 1) else {
                return bytes.len();
            };
            i = end + 1;
        } else {
            i += 1;
        }
    }
    bytes.len()
}

pub(crate) fn delimiter(text: &str, start: usize, stop: &str) -> Option<usize> {
    delimiter_at(text, start, stop, 0)
}

fn delimiter_at(text: &str, mut i: usize, stop: &str, nesting: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut stack = Vec::new();
    let mut prev = 0;
    while let Some(&byte) = bytes.get(i) {
        if stack.is_empty() && bytes[i..].starts_with(stop.as_bytes()) {
            return Some(i);
        }
        if bytes[i..].starts_with(b"</") || bytes[i..].starts_with(b"<!") {
            return None;
        }
        match byte {
            b'\'' | b'"' | b'`' => {
                i = quote_end_at(text, i, nesting);
                prev = byte;
                continue;
            }
            b'/' if can_start_regex(prev) => {
                if let Some(end) = regex_end(text, i) {
                    i = end;
                    prev = b'a';
                    continue;
                }
            }
            b'(' => stack.push(b')'),
            b'[' => stack.push(b']'),
            b'{' => stack.push(b'}'),
            b')' | b']' | b'}' if stack.pop() != Some(byte) => return None,
            _ => {}
        }
        if !byte.is_ascii_whitespace() {
            prev = byte;
        }
        i += 1;
    }
    None
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Block {
    If,
    ElseIf,
    Else,
    For,
    Empty,
    Switch,
    Case,
    Default,
    Defer,
    Placeholder,
    Loading,
    Error,
}

enum Header {
    Open(Block, usize),
    CaseLabel(usize),
    Exhaustive(usize),
    Let(usize),
    Invalid,
}

fn header(tail: &str) -> Option<Header> {
    let tail = tail.strip_prefix('@')?;
    let name_end = tail.bytes().take_while(|byte| ident(*byte)).count();
    let rest = tail[name_end..].trim_start();
    let mut args = rest;
    let block = match &tail[..name_end] {
        "if" => Block::If,
        "else" => {
            if let Some(after) = rest
                .strip_prefix("if")
                .filter(|after| !after.bytes().next().is_some_and(ident))
            {
                args = after.trim_start();
                Block::ElseIf
            } else {
                Block::Else
            }
        }
        "for" => Block::For,
        "empty" => Block::Empty,
        "switch" => Block::Switch,
        "case" => Block::Case,
        "default" | "defaultNever" => {
            if let Some(after) = rest
                .strip_prefix("never")
                .filter(|after| !after.bytes().next().is_some_and(ident))
                .or_else(|| (&tail[..name_end] == "defaultNever").then_some(rest))
            {
                let after = after.trim_start();
                if after.starts_with(';') {
                    return Some(Header::Exhaustive(tail.len() - after.len() + 2));
                }
                if after.starts_with('(')
                    && let Some(close) = delimiter(after, 1, ")")
                    && after[close + 1..].trim_start().starts_with(';')
                {
                    let remaining = after[close + 1..].trim_start();
                    return Some(Header::Exhaustive(tail.len() - remaining.len() + 2));
                }
                return Some(Header::Invalid);
            }
            Block::Default
        }
        "defer" => Block::Defer,
        "placeholder" => Block::Placeholder,
        "loading" => Block::Loading,
        "error" => Block::Error,
        "let" => {
            let name_end = rest.bytes().take_while(|byte| ident(*byte)).count();
            if name_end == 0 || !rest[name_end..].trim_start().starts_with('=') {
                return Some(Header::Invalid);
            }
            return Some(delimiter(rest, 0, ";").map_or(Header::Invalid, |end| {
                Header::Let(tail.len() - rest.len() + end + 2)
            }));
        }
        _ => return None,
    };
    let body = if args.starts_with('(') {
        let Some(end) = delimiter(args, 1, ")") else {
            return Some(Header::Invalid);
        };
        args[end + 1..].trim_start()
    } else {
        if matches!(
            block,
            Block::If | Block::ElseIf | Block::For | Block::Switch | Block::Case
        ) {
            return Some(Header::Invalid);
        }
        args
    };
    let offset = tail.len() - body.len() + 1;
    if body.starts_with('{') {
        Some(Header::Open(block, offset + 1))
    } else if block == Block::Case
        && (body.starts_with("@case") || is_default_block_start(body) || body.is_empty())
    {
        Some(Header::CaseLabel(offset))
    } else {
        Some(Header::Invalid)
    }
}

fn is_default_block_start(body: &str) -> bool {
    let Some(after) = body.strip_prefix("@default") else {
        return false;
    };
    if after.bytes().next().is_some_and(ident) {
        return false;
    }
    after.trim_start().starts_with('{')
}

/// Mask expressions from the HTML lexer, including comparison operators and regex literals.
pub(crate) fn text_end(text: &str, start: usize) -> Option<usize> {
    let tail = text.get(start..)?;
    if tail.starts_with("{{") {
        return delimiter(tail, 2, "}}").map(|end| start + end + 2);
    }
    if start > 0 && ident(text.as_bytes()[start - 1]) {
        return None;
    }
    match header(tail)? {
        Header::Open(_, end)
        | Header::CaseLabel(end)
        | Header::Exhaustive(end)
        | Header::Let(end) => Some(start + end),
        Header::Invalid => None,
    }
}

#[derive(Default)]
struct Balance {
    frames: Vec<(Block, usize)>,
    closed: Option<Block>,
    pending_case: Option<usize>,
    issues: Vec<Issue>,
}

impl Balance {
    fn issue(&mut self, offset: usize, message: &str) {
        self.issues.push(Issue {
            offset,
            message: message.into(),
            suggestion: "check the Angular block delimiters and branch placement".into(),
            global: true,
        });
    }

    fn interrupt_case(&mut self) {
        if let Some(offset) = self.pending_case.take() {
            self.issue(offset, "Angular case group has no block body");
        }
    }

    fn open(&mut self, block: Block, offset: usize) {
        if matches!(block, Block::Case | Block::Default) {
            self.pending_case = None;
        } else {
            self.interrupt_case();
        }
        let in_switch = self
            .frames
            .last()
            .is_some_and(|&(parent, _)| parent == Block::Switch);
        let valid = match block {
            Block::Else | Block::ElseIf => matches!(self.closed, Some(Block::If | Block::ElseIf)),
            Block::Empty => self.closed == Some(Block::For),
            Block::Case | Block::Default => in_switch,
            Block::Placeholder | Block::Loading | Block::Error => matches!(
                self.closed,
                Some(Block::Defer | Block::Placeholder | Block::Loading | Block::Error)
            ),
            _ => true,
        };
        if !valid {
            self.issue(offset, "Angular branch has no matching control-flow block");
        }
        self.frames.push((block, offset));
        self.closed = None;
    }

    fn text(&mut self, text: &str, offset: usize, angular: bool) {
        let mut i = 0;
        while i < text.len() {
            let tail = &text[i..];
            let width = tail.chars().next().map_or(1, char::len_utf8);
            if tail.starts_with("{{")
                && let Some(end) = delimiter(tail, 2, "}}")
            {
                self.interrupt_case();
                i += end + 2;
                self.closed = None;
                continue;
            }
            if tail.starts_with('@') && (i == 0 || !ident(text.as_bytes()[i - 1])) {
                match header(tail) {
                    Some(Header::Open(block, end)) => {
                        self.open(block, offset + i);
                        i += end;
                        continue;
                    }
                    Some(label @ (Header::CaseLabel(end) | Header::Exhaustive(end))) => {
                        if matches!(label, Header::CaseLabel(_)) {
                            self.pending_case.get_or_insert(offset + i);
                        } else {
                            self.interrupt_case();
                        }
                        if !self
                            .frames
                            .last()
                            .is_some_and(|&(block, _)| block == Block::Switch)
                        {
                            self.issue(offset + i, "Angular case is outside a switch block");
                        }
                        i += end;
                        continue;
                    }
                    Some(Header::Let(end)) => {
                        self.interrupt_case();
                        i += end;
                        self.closed = None;
                        continue;
                    }
                    Some(Header::Invalid) if angular => {
                        self.issue(offset + i, "Malformed Angular control-flow header");
                    }
                    _ => {}
                }
            }
            if !tail.as_bytes()[0].is_ascii_whitespace() {
                self.interrupt_case();
            }
            if tail.starts_with('}') {
                if let Some((block, _)) = self.frames.pop() {
                    self.closed = Some(block);
                } else if angular {
                    self.issue(offset + i, "Unexpected closing brace in Angular template");
                }
            } else if !tail.as_bytes()[0].is_ascii_whitespace() {
                self.closed = None;
            }
            i += width;
        }
    }
}

fn looks_like_header(text: &str) -> bool {
    let Some(tail) = text.strip_prefix('@') else {
        return false;
    };
    let len = tail.bytes().take_while(|byte| ident(*byte)).count();
    let args = tail[len..].trim_start();
    match &tail[..len] {
        "if" | "for" | "switch" | "case" | "defer" | "placeholder" | "loading" | "error" => {
            args.starts_with(['(', '{'])
        }
        "else" | "empty" => args.starts_with('{') || args.starts_with("if "),
        "let" => {
            let len = args.bytes().take_while(|byte| ident(*byte)).count();
            len > 0 && args[len..].trim_start().starts_with('=')
        }
        "default" => args.starts_with('{') || args.starts_with("never"),
        "defaultNever" => true,
        _ => false,
    }
}

pub(crate) fn check_blocks(text: &str, lexed: &Lexed) -> Vec<Issue> {
    let angular = crate::Dialect::looks_angular(text)
        || lexed.tokens.iter().any(|token| {
            token.kind == Kind::Text
                && Lexed::slice(text, token)
                    .match_indices('@')
                    .any(|(at, _)| looks_like_header(&Lexed::slice(text, token)[at..]))
        });
    let mut balance = Balance::default();
    for token in &lexed.tokens {
        if token.kind == Kind::Text {
            balance.text(Lexed::slice(text, token), token.start, angular);
        } else if token.kind != Kind::Comment {
            balance.interrupt_case();
            balance.closed = None;
        }
    }
    balance.interrupt_case();
    for (_, offset) in std::mem::take(&mut balance.frames) {
        balance.issue(offset, "Angular block is never closed with `}`");
    }
    balance.issues
}

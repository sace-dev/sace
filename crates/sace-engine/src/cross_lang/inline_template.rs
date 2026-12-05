//! Static selectors and expression names from inline decorator templates.

use super::assets::{Token, tokens};
use std::collections::BTreeSet;

#[derive(Default)]
pub(super) struct Uses {
    pub(super) selectors: BTreeSet<String>,
    pub(super) members: BTreeSet<String>,
    locals: BTreeSet<String>,
}

impl Uses {
    fn expression(&mut self, text: &str) {
        let mut previous = None;
        let mut stream = tokens(text).peekable();
        while let Some(token) = stream.next() {
            if let Token::Word(name) = token {
                if previous == Some(Token::Punct('|')) {
                    self.selectors.insert(format!("|{name}"));
                } else if previous != Some(Token::Punct('.'))
                    && stream.peek() != Some(&Token::Punct(':'))
                    && !name.starts_with('$')
                {
                    self.members.insert(name.into());
                }
            }
            previous = Some(token);
        }
    }

    fn interpolations(&mut self, mut text: &str) {
        while let Some((_, after)) = text.split_once("{{") {
            let Some(end) = expression_end(after, "}}") else {
                break;
            };
            self.expression(&after[..end]);
            text = &after[end + 2..];
        }
    }
}

fn take_name(text: &str) -> (&str, &str) {
    let rest = text.trim_start_matches(|c: char| super::is_ident_char(c) || c == '-');
    (&text[..text.len() - rest.len()], rest)
}

fn tag_end(text: &str) -> Option<usize> {
    let mut quote = None;
    for (at, ch) in text.char_indices() {
        if let Some(open) = quote {
            if ch == open {
                quote = None;
            }
        } else if matches!(ch, '\'' | '"') {
            quote = Some(ch);
        } else if ch == '>' {
            return Some(at);
        } else if ch == '<' {
            return None;
        }
    }
    None
}

fn attributes(mut attrs: &str, uses: &mut Uses) {
    while !attrs.trim_start().is_empty() {
        attrs = attrs.trim_start();
        let name_end = attrs
            .find(|c: char| c.is_ascii_whitespace() || c == '=')
            .unwrap_or(attrs.len());
        let name = &attrs[..name_end];
        attrs = attrs[name_end..].trim_start();
        if let Some(local) = name.strip_prefix('#').or_else(|| name.strip_prefix("let-")) {
            uses.locals.insert(local.into());
        } else {
            let attr = name.trim_matches(['[', ']', '(', ')', '*']);
            if !attr.is_empty() && take_name(attr).1.is_empty() {
                uses.selectors
                    .insert(format!("[{}]", attr.to_ascii_lowercase()));
            }
        }
        let Some(after) = attrs.strip_prefix('=') else {
            continue;
        };
        attrs = after.trim_start();
        let Some(quote) = attrs.chars().next() else {
            break;
        };
        if matches!(quote, '\'' | '"') {
            let Some((value, next)) = attrs[1..].split_once(quote) else {
                break;
            };
            if name.starts_with(['[', '(', '*'])
                || name.starts_with("bind-")
                || name.starts_with("on-")
            {
                uses.expression(value);
            } else {
                uses.interpolations(value);
            }
            attrs = next;
        } else {
            attrs = attrs
                .split_once(char::is_whitespace)
                .map_or("", |(_, rest)| rest);
        }
    }
}

/// Find delimiters outside quoted text, keeping Angular comparisons inside expression text.
fn expression_end(text: &str, close: &str) -> Option<usize> {
    let mut stack = Vec::new();
    let mut quote = None;
    let mut escaped = false;
    for (at, ch) in text.char_indices() {
        if let Some(open) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == open {
                quote = None;
            }
            continue;
        }
        if stack.is_empty() && text[at..].starts_with(close) {
            return Some(at);
        }
        match ch {
            '\'' | '"' | '`' => quote = Some(ch),
            '(' => stack.push(')'),
            '[' => stack.push(']'),
            '{' => stack.push('}'),
            ')' | ']' | '}' if stack.pop() != Some(ch) => return None,
            _ => {}
        }
    }
    None
}

fn block_expression<'a>(after: &'a str, uses: &mut Uses) -> Option<&'a str> {
    let (name, tail) = take_name(after);
    let tail = tail.trim_start();
    if name == "let" {
        let (local, tail) = take_name(tail);
        let expr = tail.trim_start().strip_prefix('=')?;
        let end = expression_end(expr, ";")?;
        uses.locals.insert(local.into());
        uses.expression(&expr[..end]);
        return Some(&expr[end + 1..]);
    }
    if !matches!(name, "if" | "for" | "switch" | "case" | "defer" | "else") {
        return None;
    }
    let tail = if name == "else" {
        tail.strip_prefix("if")?.trim_start()
    } else {
        tail
    };
    let expr = tail.strip_prefix('(')?;
    let end = expression_end(expr, ")")?;
    if name == "for" {
        let (local, _) = take_name(expr.trim_start());
        uses.locals.insert(local.into());
    }
    uses.expression(&expr[..end]);
    Some(&expr[end + 1..])
}

pub(super) fn uses(mut text: &str) -> Uses {
    let mut uses = Uses::default();
    while let Some(at) = text.find(['<', '{', '@']) {
        let after = &text[at + 1..];
        text = match text.as_bytes()[at] {
            b'{' => {
                if let Some(expr) = after.strip_prefix('{')
                    && let Some(end) = expression_end(expr, "}}")
                {
                    uses.expression(&expr[..end]);
                    &expr[end + 2..]
                } else {
                    after
                }
            }
            b'@' if at == 0 || !text[..at].ends_with(super::is_ident_char) => {
                block_expression(after, &mut uses).unwrap_or(after)
            }
            b'<' => {
                if let Some(comment) = after.strip_prefix("!--") {
                    comment.split_once("-->").map_or("", |(_, rest)| rest)
                } else {
                    let (name, attrs) = take_name(after);
                    if !name.is_empty()
                        && let Some(end) = tag_end(attrs)
                    {
                        uses.selectors.insert(name.to_ascii_lowercase());
                        attributes(&attrs[..end], &mut uses);
                        &attrs[end + 1..]
                    } else {
                        after
                    }
                }
            }
            _ => after,
        };
    }
    uses.members.retain(|name| !uses.locals.contains(name));
    uses
}

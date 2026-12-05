use super::{
    Item, ItemKind, Label, LineIndex, MAX_NESTING, Mode, ParseError, Span, TokKind, Token,
    closer_of, decode_string, terraform_label_count,
};
use std::collections::BTreeMap;

/// Infix-only operators: each needs an operand on both sides.
const INFIX_OPS: &[&str] = &[
    "?", ":", "==", "!=", "<", ">", "<=", ">=", "&&", "||", "+", "/", "%", "=>",
];

/// The previous significant token of an expression, for operator / operand checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Prev {
    /// Nothing yet.
    Start,
    /// `(`, `[` or `{`.
    Open,
    /// `,`.
    Comma,
    /// An infix operator (see [`INFIX_OPS`]).
    Infix(Token),
    /// An operand, a closing bracket or any other punctuation.
    Other,
}

#[derive(Debug)]
pub(super) struct Parser<'a> {
    pub(super) text: &'a str,
    pub(super) toks: Vec<Token>,
    pub(super) pos: usize,
    pub(super) lines: LineIndex,
    pub(super) errors: Vec<ParseError>,
    pub(super) mode: Mode,
}

impl Parser<'_> {
    fn error(&mut self, span: Span, message: impl Into<String>) {
        let (line, column) = self.lines.line_col(self.text, span.start);
        self.errors.push(ParseError {
            message: message.into(),
            span,
            line,
            column,
        });
    }

    fn cur(&self) -> Option<Token> {
        self.toks.get(self.pos).copied()
    }

    /// Span at the current token, or an empty span at the end of the input.
    fn here(&self) -> Span {
        self.cur()
            .map_or_else(|| Span::new(self.text.len(), self.text.len()), Token::span)
    }

    fn describe(&self, tok: Option<Token>) -> String {
        let Some(tok) = tok else {
            return "end of file".to_string();
        };
        let text = tok.span().text(self.text);
        match tok.kind {
            TokKind::Newline => "end of line".to_string(),
            TokKind::Str => "string".to_string(),
            TokKind::Heredoc => "heredoc".to_string(),
            TokKind::Number => format!("number {text}"),
            TokKind::Ident => format!("identifier '{text}'"),
            _ => format!("'{text}'"),
        }
    }

    fn skip_inline_trivia(&mut self) {
        while self.cur().is_some_and(Token::is_inline_trivia) {
            self.pos += 1;
        }
    }

    fn skip_trivia(&mut self) {
        while self.cur().is_some_and(Token::is_trivia) {
            self.pos += 1;
        }
    }

    /// Report unterminated strings / heredocs / comments and invalid characters anywhere.
    pub(super) fn lexical_errors(&mut self) {
        let toks = std::mem::take(&mut self.toks);
        for tok in &toks {
            let text = tok.span().text(self.text);
            if tok.unclosed {
                let what = match tok.kind {
                    TokKind::Str => "unterminated string: missing closing '\"'".to_string(),
                    TokKind::BlockComment => "unterminated block comment: missing '*/'".to_string(),
                    _ => {
                        let marker = text.trim_start_matches("<<").trim_start_matches('-');
                        let marker = marker.lines().next().unwrap_or("").trim_end();
                        format!("unterminated heredoc: missing closing marker '{marker}'")
                    }
                };
                self.error(Span::new(tok.start, tok.start), what);
            } else if tok.kind == TokKind::Invalid {
                let msg = match text {
                    "'" => "invalid character '\\'': strings use double quotes".to_string(),
                    _ => format!("invalid character {text:?}"),
                };
                self.error(tok.span(), msg);
            }
        }
        self.toks = toks;
    }

    /// Parse a body until EOF (depth 0) or an unconsumed `}` (nested).
    /// Returns the items and the index of the closing `}` token, if any.
    pub(super) fn body(&mut self, depth: usize) -> (Vec<Item>, Option<usize>) {
        let mut items: Vec<Item> = Vec::new();
        let mut close = None;
        loop {
            self.skip_trivia();
            let Some(tok) = self.cur() else { break };
            match tok.kind {
                TokKind::RBrace if depth > 0 => {
                    close = Some(self.pos);
                    break;
                }
                TokKind::RBrace => {
                    self.error(tok.span(), "unexpected '}' with no open block");
                    self.pos += 1;
                }
                TokKind::Ident => {
                    if let Some(item) = self.item(depth) {
                        items.push(item);
                        self.item_end(depth);
                    }
                }
                _ => {
                    let found = self.describe(Some(tok));
                    self.error(
                        tok.span(),
                        format!("expected an attribute or block, found {found}"),
                    );
                    self.recover_line(depth);
                }
            }
        }
        self.check_duplicates(&items);
        (items, close)
    }

    fn check_duplicates(&mut self, items: &[Item]) {
        let mut seen: BTreeMap<&str, u32> = BTreeMap::new();
        for item in items.iter().filter(|i| i.kind == ItemKind::Attribute) {
            if let Some(first) = seen.get(item.name.as_str()) {
                let msg = format!(
                    "duplicate attribute '{}' (first defined on line {first})",
                    item.name
                );
                self.error(item.name_span, msg);
            } else {
                seen.insert(&item.name, item.start_line);
            }
        }
    }

    /// After an item: only trivia may follow on the same line (or the enclosing `}`).
    fn item_end(&mut self, depth: usize) {
        self.skip_inline_trivia();
        match self.cur() {
            None => {}
            Some(t) if t.kind == TokKind::Newline => self.pos += 1,
            Some(t) if t.kind == TokKind::RBrace && depth > 0 => {}
            tok => {
                let found = self.describe(tok);
                self.error(
                    self.here(),
                    format!("unexpected {found}: each attribute or block must end with a newline"),
                );
                self.recover_line(depth);
            }
        }
    }

    /// Skip to the end of the current line, keeping brackets balanced; stops before a `}` that
    /// would close the enclosing block.
    fn recover_line(&mut self, depth: usize) {
        let mut open = 0usize;
        while let Some(tok) = self.cur() {
            match tok.kind {
                TokKind::Newline if open == 0 => return,
                TokKind::RBrace | TokKind::RBrack | TokKind::RParen if open == 0 => {
                    if tok.kind == TokKind::RBrace && depth > 0 {
                        return;
                    }
                }
                TokKind::LBrace | TokKind::LBrack | TokKind::LParen => open += 1,
                TokKind::RBrace | TokKind::RBrack | TokKind::RParen => open -= 1,
                _ => {}
            }
            self.pos += 1;
        }
    }

    /// Parse one attribute or block starting at the current identifier.
    fn item(&mut self, depth: usize) -> Option<Item> {
        let name_tok = self.cur()?;
        let name = name_tok.span().text(self.text).to_string();
        self.pos += 1;
        self.skip_inline_trivia();
        match self.cur().map(|t| t.kind) {
            Some(TokKind::Equals) => {
                self.pos += 1;
                let value = self.expression();
                if value.is_none() {
                    let found = self.describe(self.cur());
                    self.error(
                        self.here(),
                        format!("expected a value for attribute '{name}', found {found}"),
                    );
                }
                let end = value.map_or(name_tok.end, |v| v.end);
                Some(self.make_item(ItemKind::Attribute, name, name_tok, Vec::new(), end, value))
            }
            Some(TokKind::Str | TokKind::Ident | TokKind::LBrace) => {
                self.block(depth, name, name_tok)
            }
            _ => {
                let found = self.describe(self.cur());
                self.error(
                    self.here(),
                    format!("expected '=' or '{{' after '{name}', found {found}"),
                );
                self.recover_line(depth);
                None
            }
        }
    }

    fn make_item(
        &self,
        kind: ItemKind,
        name: String,
        name_tok: Token,
        labels: Vec<Label>,
        end: usize,
        value: Option<Span>,
    ) -> Item {
        let span = Span::new(name_tok.start, end);
        Item {
            kind,
            name,
            name_span: name_tok.span(),
            labels,
            span,
            value,
            body: Vec::new(),
            start_line: self.lines.line(span.start),
            end_line: self.lines.line(span.end.saturating_sub(1).max(span.start)),
            segment: span,
        }
    }

    /// Parse labels and `{ body }` of a block whose type identifier was just consumed.
    fn block(&mut self, depth: usize, name: String, name_tok: Token) -> Option<Item> {
        let mut labels = Vec::new();
        while let Some(tok) = self.cur() {
            let raw = tok.span().text(self.text);
            match tok.kind {
                TokKind::Str => {
                    let (value, interp) = decode_string(raw);
                    if interp {
                        self.error(
                            tok.span(),
                            "block labels must be literal strings, not templates",
                        );
                    }
                    labels.push(Label {
                        value,
                        span: tok.span(),
                    });
                }
                TokKind::Ident => labels.push(Label {
                    value: raw.to_string(),
                    span: tok.span(),
                }),
                _ => break,
            }
            self.pos += 1;
            self.skip_inline_trivia();
        }
        let Some(open) = self.cur().filter(|t| t.kind == TokKind::LBrace) else {
            let found = self.describe(self.cur());
            self.error(
                self.here(),
                format!("expected '{{' to open block '{name}', found {found}"),
            );
            self.recover_line(depth);
            return None;
        };
        self.pos += 1;
        self.check_block_header(depth, &name, name_tok, &labels);
        let (body, close) = if depth + 1 > MAX_NESTING {
            self.error(
                open.span(),
                format!("blocks nested more than {MAX_NESTING} levels deep"),
            );
            (Vec::new(), self.skip_balanced())
        } else {
            self.body(depth + 1)
        };
        let end = if let Some(close_idx) = close {
            self.pos = close_idx + 1;
            self.toks.get(close_idx).map_or(open.end, |t| t.end)
        } else {
            self.error(
                open.span(),
                format!("unclosed block '{name}': missing '}}'"),
            );
            self.toks
                .iter()
                .rev()
                .find(|t| !t.is_trivia())
                .map_or(open.end, |t| t.end.max(open.end))
        };
        let mut item = self.make_item(ItemKind::Block, name, name_tok, labels, end, None);
        item.body = body;
        Some(item)
    }

    fn check_block_header(&mut self, depth: usize, name: &str, name_tok: Token, labels: &[Label]) {
        if depth != 0 {
            return;
        }
        match self.mode {
            Mode::Vars => self.error(
                name_tok.span(),
                format!(
                    "blocks are not allowed in variable definitions files, found block '{name}'"
                ),
            ),
            Mode::Terraform => {
                if let Some(want) = terraform_label_count(name)
                    && want != labels.len()
                {
                    let noun = if want == 1 { "label" } else { "labels" };
                    self.error(
                        name_tok.span(),
                        format!(
                            "'{name}' block requires {want} {noun}, found {}",
                            labels.len()
                        ),
                    );
                }
            }
            Mode::Generic => {}
        }
    }

    /// Skip a too-deeply nested body (the `{` is consumed): returns the index of the matching
    /// `}`, or `None` at end of input.
    fn skip_balanced(&mut self) -> Option<usize> {
        let mut depth = 1usize;
        while let Some(tok) = self.cur() {
            match tok.kind {
                TokKind::LBrace => depth += 1,
                TokKind::RBrace => {
                    depth -= 1;
                    if depth == 0 {
                        return Some(self.pos);
                    }
                }
                _ => {}
            }
            self.pos += 1;
        }
        None
    }

    /// Report an infix operator with no left operand (`1 ? : 2`, `(== 1)`) or no right operand
    /// (`(1 + )`, `[1 +, 2]`); returns the new [`Prev`] state after `tok`.
    fn check_operand(&mut self, prev: Prev, tok: Token) -> Prev {
        let text = tok.span().text(self.text);
        let infix = tok.kind == TokKind::Punct && INFIX_OPS.contains(&text);
        let closes = matches!(
            tok.kind,
            TokKind::RBrace | TokKind::RBrack | TokKind::RParen
        ) || text == ",";
        if infix
            && matches!(
                prev,
                Prev::Start | Prev::Open | Prev::Comma | Prev::Infix(_)
            )
        {
            self.error(
                tok.span(),
                format!("expected an expression before '{text}'"),
            );
        } else if let (true, Prev::Infix(op)) = (closes, prev) {
            let op_text = op.span().text(self.text);
            self.error(
                op.span(),
                format!("expected an expression after '{op_text}'"),
            );
        }
        match tok.kind {
            _ if infix => Prev::Infix(tok),
            TokKind::LBrace | TokKind::LBrack | TokKind::LParen => Prev::Open,
            _ if text == "," => Prev::Comma,
            _ => Prev::Other,
        }
    }

    /// Consume an expression up to a newline / `}` outside brackets; returns its trimmed span.
    /// Two adjacent operands outside brackets (`a = 1 b = 2`) also end it, so the caller
    /// reports the missing newline.
    fn expression(&mut self) -> Option<Span> {
        let mut stack: Vec<(TokKind, Token)> = Vec::new();
        let mut first: Option<usize> = None;
        let mut last = 0usize;
        let mut after_operand = false;
        let mut prev = Prev::Start;
        let mut too_deep = false;
        while let Some(tok) = self.cur() {
            let starts_operand = matches!(
                tok.kind,
                TokKind::Ident | TokKind::Number | TokKind::Str | TokKind::Heredoc
            );
            if stack.is_empty() && after_operand && starts_operand {
                break;
            }
            match tok.kind {
                TokKind::Newline | TokKind::RBrace if stack.is_empty() => break,
                TokKind::LBrace | TokKind::LBrack | TokKind::LParen => {
                    if stack.len() >= MAX_NESTING && !too_deep {
                        too_deep = true;
                        self.error(
                            tok.span(),
                            format!("expression nested more than {MAX_NESTING} levels deep"),
                        );
                    }
                    if let Some(closer) = closer_of(tok.kind) {
                        stack.push((closer, tok));
                    }
                }
                TokKind::RBrack | TokKind::RParen if stack.is_empty() => {
                    let found = self.describe(Some(tok));
                    self.error(
                        tok.span(),
                        format!("unexpected {found} with no opening bracket"),
                    );
                }
                TokKind::RBrace | TokKind::RBrack | TokKind::RParen => {
                    if let Some((want, opener)) = stack.pop()
                        && want != tok.kind
                    {
                        let found = self.describe(Some(tok));
                        let opened = self.describe(Some(opener));
                        self.error(
                            tok.span(),
                            format!(
                                "mismatched {found}: {opened} on line {} is not closed by it",
                                self.lines.line(opener.start)
                            ),
                        );
                    }
                }
                _ => {}
            }
            if stack.is_empty() && !tok.is_trivia() {
                after_operand = starts_operand
                    || matches!(
                        tok.kind,
                        TokKind::RBrace | TokKind::RBrack | TokKind::RParen
                    );
            }
            if !tok.is_trivia() {
                prev = self.check_operand(prev, tok);
                first.get_or_insert(tok.start);
                last = tok.end;
            }
            self.pos += 1;
        }
        if let Prev::Infix(op) = prev {
            let text = op.span().text(self.text);
            self.error(op.span(), format!("expected an expression after '{text}'"));
        }
        for (_, opener) in stack {
            let found = self.describe(Some(opener));
            self.error(opener.span(), format!("unclosed {found}"));
        }
        first.map(|start| Span::new(start, last))
    }
}

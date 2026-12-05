//! Single-pass tokenizer for HTML5, SVG (XML) and Laravel Blade with exact byte spans.
//!
//! Lexing never fails: malformed input still yields tokens, and every lexical defect
//! (unclosed comment, tag, attribute value, Blade echo, ...) lands in [`Lexed::errors`] with
//! the byte offset where the broken construct starts. Blade constructs are recognized first
//! everywhere (text, tags, attribute values, comments, raw text), exactly as Blade compiles
//! them before any browser sees the markup.

use crate::blade::Role;
use crate::dialect::Dialect;

/// One attribute of a start tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attr {
    /// Name as written (compare with [`Lexed::attr`], which ignores ASCII case).
    pub name: String,
    /// Value without its quotes; `None` for a bare attribute such as `disabled`.
    pub value: Option<String>,
    /// Whether the value was quoted.
    pub quoted: bool,
    /// Byte offset where the attribute name starts.
    pub start: usize,
}

/// What a [`Token`] is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// Character data between markup.
    Text,
    /// `<name attrs...>` or `<name ... />`; `name` is folded by the dialect.
    StartTag {
        name: String,
        attrs: Vec<Attr>,
        self_closing: bool,
    },
    /// `</name>`; `name` is folded by the dialect.
    EndTag { name: String },
    /// `<!-- ... -->`.
    Comment,
    /// `<!DOCTYPE ...>` and other `<!...>` declarations.
    Declaration,
    /// `<![CDATA[ ... ]]>`.
    Cdata,
    /// `<? ... ?>` (XML declaration, PHP block).
    Instruction,
    /// Content of a raw-text element (`<script>`, `<style>`, ...) or of a Blade `@php` block.
    RawText,
    /// Blade `@name` / `@name(args)`; `nested` when it sits inside a tag, an HTML comment or
    /// raw text (it then never starts a top-level block).
    Directive {
        name: String,
        args: Option<String>,
        nested: bool,
    },
    /// Blade `{{ ... }}` (`raw: false`) or `{!! ... !!}` (`raw: true`).
    Echo { raw: bool },
    /// Blade `{{-- ... --}}`.
    BladeComment,
}

/// A token and its byte span `[start, end)` in the lexed text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: Kind,
    pub start: usize,
    pub end: usize,
}

/// Tokens, lexical errors and the line index of one lexed text.
#[derive(Debug, Clone)]
pub struct Lexed {
    /// Tokens in source order. Tokens nested in a tag / comment / raw text (Blade echoes and
    /// directives) follow the token that contains them.
    pub tokens: Vec<Token>,
    /// Lexical errors: byte offset of the broken construct and a message.
    pub errors: Vec<(usize, String)>,
    line_starts: Vec<usize>,
    dialect: Dialect,
    /// Offset of the open `@verbatim` while inside one.
    verbatim: Option<usize>,
}

impl Lexed {
    /// Lex `text` with the rules of `dialect`.
    pub fn new(text: &str, dialect: Dialect) -> Self {
        let mut line_starts = vec![0];
        line_starts.extend(text.match_indices('\n').map(|(i, _)| i + 1));
        let mut out = Self {
            tokens: Vec::new(),
            errors: Vec::new(),
            line_starts,
            dialect,
            verbatim: None,
        };
        out.run(text);
        out
    }

    pub fn dialect(&self) -> Dialect {
        self.dialect
    }

    /// 1-based line of byte `offset`.
    pub fn line_of(&self, offset: usize) -> u32 {
        let line = self.line_starts.partition_point(|s| *s <= offset);
        u32::try_from(line.max(1)).unwrap_or(u32::MAX)
    }

    /// Source text of `token`.
    pub fn slice<'t>(text: &'t str, token: &Token) -> &'t str {
        text.get(token.start..token.end).unwrap_or_default()
    }

    /// The attribute called `name` (ASCII case-insensitive).
    pub fn attr<'a>(attrs: &'a [Attr], name: &str) -> Option<&'a Attr> {
        attrs.iter().find(|a| a.name.eq_ignore_ascii_case(name))
    }

    /// Value of attribute `name` when it is static: non-empty and free of Blade / PHP
    /// interpolation (`{{`, `{!!`, `@`, `$`, `<?`).
    pub fn static_attr<'a>(attrs: &'a [Attr], name: &str) -> Option<&'a str> {
        let v = Self::attr(attrs, name)?.value.as_deref()?.trim();
        let dynamic = v.is_empty()
            || v.contains("{{")
            || v.contains("{!!")
            || v.contains('@')
            || v.contains('$')
            || v.contains("<?");
        (!dynamic).then_some(v)
    }

    fn error(&mut self, at: usize, message: String) {
        self.errors.push((at, message));
    }

    fn starts(bytes: &[u8], i: usize, pat: &[u8]) -> bool {
        bytes.get(i..i + pat.len()).is_some_and(|s| s == pat)
    }

    fn starts_ci(bytes: &[u8], i: usize, pat: &[u8]) -> bool {
        bytes
            .get(i..i + pat.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(pat))
    }

    fn find(text: &str, from: usize, pat: &str) -> Option<usize> {
        text.get(from..)?.find(pat).map(|k| k + from)
    }

    fn is_word(c: u8) -> bool {
        c.is_ascii_alphanumeric() || c == b'_'
    }

    fn ident_len(bytes: &[u8], from: usize) -> usize {
        bytes
            .get(from..)
            .map_or(0, |s| s.iter().take_while(|c| Self::is_word(**c)).count())
    }

    fn name_len(bytes: &[u8], from: usize) -> usize {
        bytes.get(from..).map_or(0, |s| {
            s.iter()
                .take_while(|c| {
                    c.is_ascii_alphanumeric()
                        || matches!(c, b'-' | b'_' | b':' | b'.')
                        || **c >= 0x80
                })
                .count()
        })
    }

    /// Index of the `)` matching the `(` at `open` (quote-aware), if any.
    fn paren_end(bytes: &[u8], open: usize) -> Option<usize> {
        let mut depth = 0usize;
        let mut quote: Option<u8> = None;
        let mut escaped = false;
        for (k, c) in bytes.iter().enumerate().skip(open) {
            if let Some(q) = quote {
                if escaped {
                    escaped = false;
                } else if *c == b'\\' {
                    escaped = true;
                } else if *c == q {
                    quote = None;
                }
                continue;
            }
            match c {
                b'\'' | b'"' => quote = Some(*c),
                b'(' => depth += 1,
                b')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some(k);
                    }
                }
                _ => {}
            }
        }
        None
    }

    /// Offset of the next `@<name>` directive (ASCII case-insensitive) at or after `from`.
    fn find_directive(text: &str, from: usize, name: &str) -> Option<usize> {
        let bytes = text.as_bytes();
        let mut at = from;
        while let Some(k) = Self::find(text, at, "@") {
            let start_ok = k == 0 || !Self::is_word(bytes[k - 1]);
            let n = Self::ident_len(bytes, k + 1);
            if start_ok && n == name.len() && Self::starts_ci(bytes, k + 1, name.as_bytes()) {
                return Some(k);
            }
            at = k + 1;
        }
        None
    }

    fn run(&mut self, text: &str) {
        let bytes = text.as_bytes();
        let mut i = 0;
        let mut text_from: Option<usize> = None;
        while i < bytes.len() {
            let step = if self.dialect.has_blade() && matches!(bytes[i], b'{' | b'@') {
                self.blade_at(text, i, false)
            } else if bytes[i] == b'<' {
                self.markup_at(text, i)
            } else if self.dialect == Dialect::Html && matches!(bytes[i], b'{' | b'@') {
                crate::angular::text_end(text, i).map(|end| (end, Vec::new()))
            } else {
                None
            };
            match step {
                Some((next, toks)) if !toks.is_empty() => {
                    if let Some(from) = text_from.take() {
                        self.tokens.push(Token {
                            kind: Kind::Text,
                            start: from,
                            end: i,
                        });
                    }
                    self.tokens.extend(toks);
                    i = next.max(i + 1);
                }
                Some((next, _)) => {
                    text_from.get_or_insert(i);
                    i = next.max(i + 1);
                }
                None => {
                    text_from.get_or_insert(i);
                    i += 1;
                }
            }
        }
        if let Some(from) = text_from {
            self.tokens.push(Token {
                kind: Kind::Text,
                start: from,
                end: bytes.len(),
            });
        }
        if let Some(at) = self.verbatim {
            self.error(
                at,
                "`@verbatim` is never closed with `@endverbatim`".to_string(),
            );
        }
    }

    /// Walk from `from` to the next `pat` (ASCII case-insensitive when `ci`), collecting the
    /// Blade constructs met on the way into `out` (as nested tokens).
    fn scan_to(
        &mut self,
        text: &str,
        from: usize,
        pat: &str,
        ci: bool,
        out: &mut Vec<Token>,
    ) -> Option<usize> {
        let bytes = text.as_bytes();
        let p = pat.as_bytes();
        let mut j = from;
        while j < bytes.len() {
            let hit = if ci {
                Self::starts_ci(bytes, j, p)
            } else {
                Self::starts(bytes, j, p)
            };
            if hit {
                return Some(j);
            }
            if self.dialect.has_blade()
                && matches!(bytes[j], b'{' | b'@')
                && let Some((next, toks)) = self.blade_at(text, j, true)
            {
                out.extend(toks);
                j = next.max(j + 1);
                continue;
            }
            j += 1;
        }
        None
    }

    /// A Blade construct at `i`: `Some((next, tokens))`, where empty `tokens` means "escaped,
    /// plain text up to `next`" (`@{{ ... }}`, `@@if`).
    fn blade_at(&mut self, text: &str, i: usize, nested: bool) -> Option<(usize, Vec<Token>)> {
        let bytes = text.as_bytes();
        if let Some(open) = self.verbatim {
            let n = Self::ident_len(bytes, i + 1);
            if bytes[i] == b'@'
                && (i == 0 || !Self::is_word(bytes[i - 1]))
                && n == "endverbatim".len()
                && Self::starts_ci(bytes, i + 1, b"endverbatim")
                && open < i
            {
                self.verbatim = None;
                let end = i + 1 + n;
                let tok = Token {
                    kind: Kind::Directive {
                        name: text.get(i + 1..end).unwrap_or_default().to_string(),
                        args: None,
                        nested,
                    },
                    start: i,
                    end,
                };
                return Some((end, vec![tok]));
            }
            return None;
        }
        let len = bytes.len();
        // An unclosed echo / comment is left as literal text by Blade (its regex does not
        // match), so lexing resumes right after the opener and later directives still count.
        let delimited = |this: &mut Self, open: usize, close: &str, kind: Kind, what: &str| {
            let end = Self::find(text, open, close).map_or_else(
                || {
                    this.error(i, format!("{what} is never closed with `{close}`"));
                    open
                },
                |k| k + close.len(),
            );
            Some((
                end,
                vec![Token {
                    kind,
                    start: i,
                    end,
                }],
            ))
        };
        if Self::starts(bytes, i, b"{{--") {
            return delimited(
                self,
                i + 4,
                "--}}",
                Kind::BladeComment,
                "Blade comment `{{--`",
            );
        }
        if Self::starts(bytes, i, b"{!!") {
            return delimited(
                self,
                i + 3,
                "!!}",
                Kind::Echo { raw: true },
                "Blade echo `{!!`",
            );
        }
        if Self::starts(bytes, i, b"{{") {
            return delimited(
                self,
                i + 2,
                "}}",
                Kind::Echo { raw: false },
                "Blade echo `{{`",
            );
        }
        if bytes[i] != b'@' {
            return None;
        }
        if Self::starts(bytes, i, b"@{{") {
            let end = Self::find(text, i + 3, "}}").map_or(i + 3, |k| k + 2);
            return Some((end, Vec::new()));
        }
        if i > 0 && Self::is_word(bytes[i - 1]) {
            return None;
        }
        if bytes.get(i + 1) == Some(&b'@') {
            let n = Self::ident_len(bytes, i + 2);
            return (n > 0).then_some((i + 2 + n, Vec::new()));
        }
        let n = Self::ident_len(bytes, i + 1);
        if n == 0 {
            return None;
        }
        let name = text.get(i + 1..i + 1 + n).unwrap_or_default().to_string();
        let mut k = i + 1 + n;
        while k < len && matches!(bytes[k], b' ' | b'\t') {
            k += 1;
        }
        let (args, mut end, unclosed) = if bytes.get(k) == Some(&b'(') {
            match Self::paren_end(bytes, k) {
                Some(e) => (text.get(k + 1..e).map(ToString::to_string), e + 1, false),
                None => (text.get(k + 1..).map(ToString::to_string), len, true),
            }
        } else {
            (None, i + 1 + n, false)
        };
        let role = Role::of(&name, args.as_deref());
        if !role.is_known() {
            return None;
        }
        if unclosed {
            self.error(i, format!("`@{name}(` arguments are never closed with `)`"));
        }
        let lower = name.to_ascii_lowercase();
        let mut toks = vec![Token {
            kind: Kind::Directive { name, args, nested },
            start: i,
            end,
        }];
        if matches!(role, Role::Raw(_)) {
            if lower == "verbatim" {
                self.verbatim = Some(i);
            } else if let Some(close) = Self::find_directive(text, end, "endphp") {
                toks.push(Token {
                    kind: Kind::RawText,
                    start: end,
                    end: close,
                });
                let close_end = close + 1 + "endphp".len();
                toks.push(Token {
                    kind: Kind::Directive {
                        name: text
                            .get(close + 1..close_end)
                            .unwrap_or_default()
                            .to_string(),
                        args: None,
                        nested,
                    },
                    start: close,
                    end: close_end,
                });
                end = close_end;
            } else {
                self.error(i, "`@php` block is never closed with `@endphp`".to_string());
                toks.push(Token {
                    kind: Kind::RawText,
                    start: end,
                    end: len,
                });
                end = len;
            }
        }
        Some((end, toks))
    }

    /// Markup starting with the `<` at `i`, or `None` when that `<` is plain text.
    fn markup_at(&mut self, text: &str, i: usize) -> Option<(usize, Vec<Token>)> {
        let bytes = text.as_bytes();
        let len = bytes.len();
        let next = *bytes.get(i + 1)?;
        let until = |this: &mut Self, from: usize, close: &str, kind: Kind, what: &str| {
            let mut nested = Vec::new();
            let end = if let Some(k) = this.scan_to(text, from, close, false, &mut nested) {
                k + close.len()
            } else {
                this.error(i, format!("{what} is never closed with `{close}`"));
                len
            };
            let mut toks = vec![Token {
                kind,
                start: i,
                end,
            }];
            toks.append(&mut nested);
            Some((end, toks))
        };
        if Self::starts(bytes, i, b"<!--") {
            return until(self, i + 4, "-->", Kind::Comment, "HTML comment `<!--`");
        }
        if Self::starts(bytes, i, b"<![CDATA[") {
            return until(self, i + 9, "]]>", Kind::Cdata, "`<![CDATA[` section");
        }
        if next == b'!' {
            return until(self, i + 2, ">", Kind::Declaration, "declaration `<!`");
        }
        if next == b'?' {
            return until(
                self,
                i + 2,
                "?>",
                Kind::Instruction,
                "processing instruction `<?`",
            );
        }
        if next == b'/' {
            let n = Self::name_len(bytes, i + 2);
            if n == 0 || !bytes[i + 2].is_ascii_alphabetic() {
                return None;
            }
            let raw = text.get(i + 2..i + 2 + n).unwrap_or_default();
            let mut j = i + 2 + n;
            while j < len && bytes[j] != b'>' && bytes[j] != b'<' {
                j += 1;
            }
            let end = if bytes.get(j) == Some(&b'>') {
                j + 1
            } else {
                self.error(i, format!("end tag `</{raw}` is never closed with `>`"));
                j
            };
            let tok = Token {
                kind: Kind::EndTag {
                    name: self.dialect.fold(raw),
                },
                start: i,
                end,
            };
            return Some((end, vec![tok]));
        }
        if next.is_ascii_alphabetic() {
            return Some(self.start_tag(text, i));
        }
        None
    }

    fn start_tag(&mut self, text: &str, i: usize) -> (usize, Vec<Token>) {
        let bytes = text.as_bytes();
        let len = bytes.len();
        let name_end = i + 1 + Self::name_len(bytes, i + 1);
        let raw_name = text.get(i + 1..name_end).unwrap_or_default().to_string();
        let name = self.dialect.fold(&raw_name);
        let mut attrs = Vec::new();
        let mut nested = Vec::new();
        let mut self_closing = false;
        let mut closed = false;
        let mut j = name_end;
        let end = loop {
            while j < len && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if j >= len {
                self.error(i, format!("tag `<{raw_name}` is never closed with `>`"));
                break len;
            }
            match bytes[j] {
                b'>' => {
                    closed = true;
                    break j + 1;
                }
                b'/' if bytes.get(j + 1) == Some(&b'>') => {
                    self_closing = true;
                    closed = true;
                    break j + 2;
                }
                b'<' => {
                    self.error(
                        i,
                        format!("tag `<{raw_name}` is not closed with `>` before the next `<`"),
                    );
                    break j;
                }
                b'/' | b'"' | b'\'' | b'=' => {
                    j += 1;
                    continue;
                }
                _ => {}
            }
            if self.dialect.has_blade()
                && matches!(bytes[j], b'{' | b'@')
                && let Some((next, toks)) = self.blade_at(text, j, true)
            {
                nested.extend(toks);
                j = next.max(j + 1);
                continue;
            }
            let a_start = j;
            while j < len
                && !bytes[j].is_ascii_whitespace()
                && !matches!(bytes[j], b'=' | b'>' | b'<' | b'"' | b'\'')
                && (bytes[j] != b'/' || bytes.get(j + 1) != Some(&b'>'))
            {
                j += 1;
            }
            let a_name = text.get(a_start..j).unwrap_or_default().to_string();
            let mut k = j;
            while k < len && bytes[k].is_ascii_whitespace() {
                k += 1;
            }
            let mut value = None;
            let mut quoted = false;
            if bytes.get(k) == Some(&b'=') {
                k += 1;
                while k < len && bytes[k].is_ascii_whitespace() {
                    k += 1;
                }
                if let Some(q @ (b'"' | b'\'')) = bytes.get(k) {
                    quoted = true;
                    let close = if *q == b'"' { "\"" } else { "'" };
                    let mut inner = Vec::new();
                    if let Some(e) = self.scan_to(text, k + 1, close, false, &mut inner) {
                        value = text.get(k + 1..e).map(ToString::to_string);
                        j = e + 1;
                    } else {
                        self.error(
                            k,
                            format!(
                                "value of attribute `{a_name}` opened with {close} is never closed"
                            ),
                        );
                        value = text.get(k + 1..).map(ToString::to_string);
                        j = len;
                    }
                    nested.append(&mut inner);
                } else {
                    let vs = k;
                    while k < len && !bytes[k].is_ascii_whitespace() {
                        if bytes[k] == b'>'
                            && !(self.dialect == Dialect::Html
                                && a_name.starts_with(['[', '('])
                                && k > vs
                                && bytes[k - 1] == b'=')
                        {
                            break;
                        }
                        if self.dialect.has_blade()
                            && matches!(bytes[k], b'{' | b'@')
                            && let Some((next, toks)) = self.blade_at(text, k, true)
                        {
                            nested.extend(toks);
                            k = next.max(k + 1);
                            continue;
                        }
                        k += 1;
                    }
                    value = text.get(vs..k.min(len)).map(ToString::to_string);
                    j = k;
                }
            }
            attrs.push(Attr {
                name: a_name,
                value,
                quoted,
                start: a_start,
            });
        };
        let raw_text = closed && !self_closing && self.dialect.is_raw_text(&name);
        let mut toks = vec![Token {
            kind: Kind::StartTag {
                name: name.clone(),
                attrs,
                self_closing,
            },
            start: i,
            end,
        }];
        toks.append(&mut nested);
        if !raw_text {
            return (end, toks);
        }
        if name == "plaintext" {
            toks.push(Token {
                kind: Kind::RawText,
                start: end,
                end: len,
            });
            return (len, toks);
        }
        let pat = format!("</{name}");
        let mut inner = Vec::new();
        let mut from = end;
        let close = loop {
            let Some(k) = self.scan_to(text, from, &pat, !self.dialect.is_xml(), &mut inner) else {
                self.error(
                    i,
                    format!("`<{raw_name}>` is never closed with `</{raw_name}>`"),
                );
                break len;
            };
            let after = bytes.get(k + pat.len()).copied();
            if after.is_none_or(|c| c == b'>' || c == b'/' || c.is_ascii_whitespace()) {
                break k;
            }
            from = k + 1;
        };
        if close > end {
            toks.push(Token {
                kind: Kind::RawText,
                start: end,
                end: close,
            });
        }
        toks.append(&mut inner);
        (close, toks)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(text: &str, d: Dialect) -> Vec<String> {
        let lx = Lexed::new(text, d);
        lx.tokens
            .iter()
            .map(|t| match &t.kind {
                Kind::StartTag { name, .. } => format!("<{name}>"),
                Kind::EndTag { name } => format!("</{name}>"),
                Kind::Directive { name, nested, .. } => {
                    format!("@{name}{}", if *nested { "~" } else { "" })
                }
                Kind::Echo { raw } => if *raw { "{!!}" } else { "{{}}" }.to_string(),
                k => format!("{k:?}"),
            })
            .collect()
    }

    #[test]
    fn spans_are_exact_and_cover_markup() {
        let text = "<!DOCTYPE html>\n<p class=\"a b\" id=x hidden>Hi &amp; <br/></p><!-- c -->";
        let lx = Lexed::new(text, Dialect::Html);
        assert!(lx.errors.is_empty(), "{:?}", lx.errors);
        let rebuilt: String = lx.tokens.iter().map(|t| Lexed::slice(text, t)).collect();
        assert_eq!(rebuilt, text);
        let Kind::StartTag { attrs, .. } = &lx.tokens[2].kind else {
            panic!("{:?}", lx.tokens[2])
        };
        assert_eq!(Lexed::static_attr(attrs, "ID"), Some("x"));
        assert_eq!(
            Lexed::attr(attrs, "class").unwrap().value.as_deref(),
            Some("a b")
        );
        assert!(Lexed::attr(attrs, "hidden").unwrap().value.is_none());
        assert_eq!(lx.line_of(0), 1);
        assert_eq!(lx.line_of(16), 2);
    }

    #[test]
    fn raw_text_and_plain_angles() {
        let text =
            "<script>if (a < b && c > d) { x = '</div>'; }</script><style>p>a{}</style>a < b";
        assert_eq!(
            kinds(text, Dialect::Html),
            [
                "<script>",
                "RawText",
                "</script>",
                "<style>",
                "RawText",
                "</style>",
                "Text"
            ]
        );
        let svg = "<svg><linearGradient id=\"g\"/></svg>";
        assert_eq!(
            kinds(svg, Dialect::Svg),
            ["<svg>", "<linearGradient>", "</svg>"]
        );
    }

    #[test]
    fn lexical_errors_carry_offsets() {
        let lx = Lexed::new("<p>\n<!-- open", Dialect::Html);
        assert_eq!(lx.errors.len(), 1);
        assert_eq!(lx.errors[0].0, 4);
        let lx = Lexed::new("<a href=\"x>\n</a>", Dialect::Html);
        assert!(
            lx.errors[0].1.contains("attribute `href`"),
            "{:?}",
            lx.errors
        );
        let lx = Lexed::new("<div class=\"a\"\n<p>x</p>", Dialect::Html);
        assert!(
            lx.errors[0].1.contains("before the next `<`"),
            "{:?}",
            lx.errors
        );
        assert!(
            lx.tokens
                .iter()
                .any(|t| t.kind == Kind::EndTag { name: "p".into() })
        );
        let lx = Lexed::new("<script>x", Dialect::Html);
        assert!(lx.errors[0].1.contains("never closed"), "{:?}", lx.errors);
    }

    #[test]
    fn blade_constructs_everywhere() {
        let text = "@if($a)\n<div class=\"{{ $a ? \"x\" : 'y' }}\" @class(['b' => $b])>{!! $html !!}</div>\n@endif\n{{-- <p> --}}<a>a@b.c @@if @{{ raw }}</a><style>@media print {}</style>";
        assert_eq!(
            kinds(text, Dialect::Blade),
            [
                "@if",
                "Text",
                "<div>",
                "{{}}",
                "@class~",
                "{!!}",
                "</div>",
                "Text",
                "@endif",
                "Text",
                "BladeComment",
                "<a>",
                "Text",
                "</a>",
                "<style>",
                "RawText",
                "</style>"
            ]
        );
        let lx = Lexed::new(text, Dialect::Blade);
        assert!(lx.errors.is_empty(), "{:?}", lx.errors);
        // The same text as plain HTML has no Blade tokens at all.
        assert!(
            !kinds(text, Dialect::Html)
                .iter()
                .any(|k| k.starts_with('@'))
        );
    }

    #[test]
    fn blade_raw_regions_and_unclosed_constructs() {
        let text = "@php\n$x = '<div>';\n@endphp\n@verbatim\n<p>{{ vue }}</p>\n@endverbatim\n";
        let k = kinds(text, Dialect::Blade);
        assert_eq!(&k[..3], ["@php", "RawText", "@endphp"]);
        assert!(
            k.contains(&"<p>".to_string()) && !k.contains(&"{{}}".to_string()),
            "{k:?}"
        );
        assert!(Lexed::new(text, Dialect::Blade).errors.is_empty());
        for (bad, needle) in [
            ("<p>{{ $x </p>", "Blade echo `{{`"),
            ("{!! $x", "Blade echo `{!!`"),
            ("{{-- note", "Blade comment"),
            ("@if($a\n<p>", "arguments"),
            ("@php\n$x = 1;", "@endphp"),
            ("@verbatim <p>", "@endverbatim"),
        ] {
            let lx = Lexed::new(bad, Dialect::Blade);
            assert!(
                lx.errors.iter().any(|(_, m)| m.contains(needle)),
                "{bad}: {:?}",
                lx.errors
            );
        }
    }

    #[test]
    fn angular_expressions_are_text_not_markup() {
        for text in [
            "<p>{{ a<b }}</p>",
            "<p>{{ count<5 ? 'few' : 'many' }} {{ x }}</p>",
            "@if (a<b) {\n  <p>x</p>\n} @else if (b<c) {\n  <i>y</i>\n}\n",
            "@for (r of rows; track r.id; let i = $index) {\n<td>{{ i<2 }}</td>\n}\n",
            "@let small = total<10;\n<p>{{ small }}</p>\n",
            "@switch (n<1) { @case (n<0) { <b>neg</b> } @default { <i>pos</i> } }\n",
            "@defer (when ready<1) { <app-chart /> } @placeholder (minimum 500ms) { <p>..</p> }\n",
        ] {
            let lx = Lexed::new(text, Dialect::Html);
            assert!(lx.errors.is_empty(), "{text}: {:?}", lx.errors);
            let rebuilt: String = lx.tokens.iter().map(|t| Lexed::slice(text, t)).collect();
            assert_eq!(rebuilt, text);
            assert!(
                !kinds(text, Dialect::Html)
                    .iter()
                    .any(|k| k == "<b>" && text.contains("a<b")),
                "{text}"
            );
        }
        assert_eq!(
            kinds("<p>{{ a<b }}</p>", Dialect::Html),
            ["<p>", "Text", "</p>"]
        );
        // Unclosed or non-Angular constructs keep the plain HTML rules.
        assert_eq!(
            kinds("{{ a <b>x</b>", Dialect::Html),
            ["Text", "<b>", "Text", "</b>"]
        );
        assert_eq!(
            kinds("mail me@if (x) <b>y</b>", Dialect::Html),
            ["Text", "<b>", "Text", "</b>"]
        );
        assert_eq!(
            kinds("@media (a<b) <i>z</i>", Dialect::Html),
            ["Text", "<b>", "<i>", "Text", "</i>"]
        );
        // Highlighted code samples: a `{{` / `@let` that would swallow markup stays plain text.
        for text in [
            "<pre><span class=\"p\">{{</span><span>x</span><span class=\"p\">}}</span></pre>",
            "<p><code>{{</code> then <b>y</b> and <code>}}</code></p>",
            "<div>{{</div>\n<p>x</p>\n<i>}}</i>",
            "<p>@let x = 1</p>\n<p>next;</p>",
            "<p>@if (a</p><p>b) {</p>",
            "<p>{{ a <!-- c --> }}</p>",
        ] {
            let lx = Lexed::new(text, Dialect::Html);
            assert!(lx.errors.is_empty(), "{text}: {:?}", lx.errors);
            let ends = kinds(text, Dialect::Html)
                .iter()
                .filter(|k| k.starts_with("</"))
                .count();
            assert_eq!(ends, text.matches("</").count(), "{text}");
        }
    }

    #[test]
    fn never_panics_on_any_prefix() {
        let samples = [
            "<!DOCTYPE html><html><head><title>é ü</title></head><body><p a='1' b=\"2\" c=3>ü</p></body></html>",
            "@section('a')<x-alert :type=\"$t\"/>{{ $x }}{!! $y !!}{{-- z --}}@endsection<script>@if(1)</script>",
            "\u{feff}<?xml version=\"1.0\"?><svg><![CDATA[ x ]]><g id=\"a\"><path d=\"M0 0\"/></g></svg>",
            "@if (a<b && é) {<p (click)=\"x('ü')\">{{ a<b | p:'é' }}</p>} @else if (c) {x} @for (i of xs(); track i) {<app-é />} @let n = 'ü';{{ ",
        ];
        for s in samples {
            for d in [Dialect::Html, Dialect::Svg, Dialect::Blade] {
                for (cut, _) in s.char_indices() {
                    let part = &s[..cut];
                    let lx = Lexed::new(part, d);
                    let mut last = 0;
                    for t in &lx.tokens {
                        assert!(t.start <= t.end && t.end <= part.len(), "{part:?}");
                        assert!(part.is_char_boundary(t.start) && part.is_char_boundary(t.end));
                        last = last.max(t.end);
                    }
                    assert!(last <= part.len());
                }
            }
        }
    }
}

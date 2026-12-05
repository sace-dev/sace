//! Lossless partition of one markup file into contiguous parts (one SACE symbol each).
//!
//! Blocks are the top-level elements (children of the document, of `<html>` / `<body>`, or of
//! the root `<svg>`) and the top-level Blade directives (`@section ... @endsection`, `@push`,
//! `@if ... @endif`, `@extends(...)`, ...). Each block owns its leading blank lines and comments
//! and the rest of its last line. What is left between blocks becomes a `preamble` (before the
//! first block: doctype, `<html>`), `markup` (between blocks: `<body>`) or `epilogue` (after the
//! last block: `</body></html>`) part. Concatenating the parts in order is exactly the input.

use crate::blade::Role;
use crate::dialect::Dialect;
use crate::lexer::{Kind, Lexed, Token};

/// Kind of one [`Part`] (stored as the symbol `kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PartKind {
    /// Bytes before the first block (doctype, XML declaration, `<html>` start tag).
    Preamble,
    /// Wrapper markup between two blocks (`</head>`-free gaps such as `<body>`).
    Markup,
    /// Bytes after the last block (`</body>`, `</html>`, `</svg>`).
    Epilogue,
    /// A top-level HTML / SVG element.
    Element,
    /// A top-level Blade `<x-...>` component.
    Component,
    /// A top-level Blade directive (with its block, if it opens one).
    Directive,
}

impl PartKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preamble => "preamble",
            Self::Markup => "markup",
            Self::Epilogue => "epilogue",
            Self::Element => "element",
            Self::Component => "component",
            Self::Directive => "directive",
        }
    }

    pub fn from_kind(kind: &str) -> Option<Self> {
        [
            Self::Preamble,
            Self::Markup,
            Self::Epilogue,
            Self::Element,
            Self::Component,
            Self::Directive,
        ]
        .into_iter()
        .find(|k| k.as_str() == kind)
    }

    /// Element, component or directive (not wrapper markup).
    pub fn is_block(self) -> bool {
        matches!(self, Self::Element | Self::Component | Self::Directive)
    }
}

/// One contiguous part `[start, end)` of the partitioned text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub kind: PartKind,
    pub start: usize,
    pub end: usize,
    /// Offset of the block's opening token (`start` for wrapper parts).
    pub head: usize,
    /// Offset just past the block's closing token (`end` for wrapper parts).
    pub tail: usize,
    /// Re-import identity: folded tag name, lowercase directive name, or the kind name.
    pub shape: String,
    /// Display name base: `head`, `section#hero`, `form[name=login]`, `@section(content)`,
    /// `x-alert`, `preamble`. [`crate::HtmlAdapter`] appends `:2`, `:3`, ... to repeats.
    pub name: String,
}

/// The parts of one text plus the lexed tokens they were cut from.
#[derive(Debug, Clone)]
pub struct Partition {
    pub parts: Vec<Part>,
    pub lexed: Lexed,
}

/// A block being collected by [`Partition::new`].
#[derive(Debug)]
struct Open {
    kind: PartKind,
    shape: String,
    name: String,
    head: usize,
    elem_depth: usize,
    dir_depth: usize,
    last_end: usize,
}

impl Partition {
    /// Partition `text` with the rules of `dialect`.
    pub fn new(text: &str, dialect: Dialect) -> Self {
        let lexed = Lexed::new(text, dialect);
        let (blocks, anchors) = Self::blocks(text, &lexed);
        let parts = Self::cut(text, &blocks, &anchors);
        Self { parts, lexed }
    }

    /// Index of the part holding byte `offset` (the last part for `offset == len`).
    pub fn part_at(&self, offset: usize) -> Option<usize> {
        let idx = self.parts.partition_point(|p| p.end <= offset);
        if idx < self.parts.len() {
            Some(idx)
        } else {
            self.parts.len().checked_sub(1)
        }
    }

    /// Display name base and shape of the block opened by `token`.
    fn describe(text: &str, token: &Token, dialect: Dialect) -> (PartKind, String, String) {
        match &token.kind {
            Kind::StartTag { name, attrs, .. } => {
                let kind = if dialect.has_blade() && name.starts_with("x-") {
                    PartKind::Component
                } else {
                    PartKind::Element
                };
                let display = if let Some(id) = Lexed::static_attr(attrs, "id") {
                    format!("{name}#{id}")
                } else if let Some(n) = Lexed::static_attr(attrs, "name") {
                    format!("{name}[name={n}]")
                } else {
                    name.clone()
                };
                (kind, name.clone(), display)
            }
            Kind::Directive { name, args, .. } => {
                let lower = name.to_ascii_lowercase();
                let arg = args
                    .as_deref()
                    .and_then(|a| Role::string_args(a).into_iter().next());
                let display = arg.map_or_else(|| format!("@{name}"), |a| format!("@{name}({a})"));
                (PartKind::Directive, lower, display)
            }
            _ => (
                PartKind::Element,
                "?".to_string(),
                Lexed::slice(text, token).to_string(),
            ),
        }
    }

    /// Top-level blocks `(kind, shape, name, head, tail)` and the wrapper "anchor" token ends.
    fn blocks(text: &str, lexed: &Lexed) -> (Vec<Part>, Vec<usize>) {
        let dialect = lexed.dialect();
        let mut stack: Vec<String> = Vec::new();
        let mut dstack: Vec<&'static [&'static str]> = Vec::new();
        let mut open: Option<Open> = None;
        let mut blocks = Vec::new();
        let mut anchors = Vec::new();
        let finish = |o: Open, tail: usize, blocks: &mut Vec<Part>| {
            blocks.push(Part {
                kind: o.kind,
                start: o.head,
                end: tail,
                head: o.head,
                tail,
                shape: o.shape,
                name: o.name,
            });
        };
        for token in &lexed.tokens {
            let blank = token.kind == Kind::Text && Lexed::slice(text, token).trim().is_empty();
            // 1. Inside a block: track nesting until the block's opener is closed.
            if let Some(mut o) = open.take() {
                let mut implicit = false;
                match &token.kind {
                    Kind::StartTag {
                        name, self_closing, ..
                    } if !*self_closing && name != "plaintext" => {
                        let foreign =
                            crate::dialect::in_foreign(stack.iter().rev().map(String::as_str));
                        if !foreign && dialect.is_void(name) {
                            open = Some(o);
                            continue;
                        }
                        while !foreign
                            && stack.len() > o.elem_depth
                            && stack
                                .last()
                                .is_some_and(|top| dialect.closes_on_start(top, name))
                        {
                            stack.pop();
                        }
                        implicit = o.kind != PartKind::Directive && stack.len() <= o.elem_depth;
                        stack.push(name.clone());
                    }
                    Kind::EndTag { name } => {
                        if let Some(k) = stack.iter().rposition(|n| n == name) {
                            stack.truncate(k);
                        }
                    }
                    Kind::Directive {
                        name,
                        args,
                        nested: false,
                    } => {
                        let role = Role::of(name, args.as_deref());
                        if let Some(closers) = role.closers() {
                            dstack.push(closers);
                        } else if role == Role::Close {
                            let lower = name.to_ascii_lowercase();
                            if let Some(k) =
                                dstack.iter().rposition(|c| c.contains(&lower.as_str()))
                            {
                                dstack.truncate(k);
                            }
                        }
                    }
                    _ => {}
                }
                let done = match o.kind {
                    PartKind::Directive => dstack.len() <= o.dir_depth,
                    _ => stack.len() <= o.elem_depth,
                };
                if implicit {
                    // A top-level optional-end element (`<p>`) closed by this start tag: the
                    // block ends before it and this tag opens the next block.
                    stack.truncate(o.elem_depth);
                    finish(o, token.start, &mut blocks);
                } else if done {
                    if o.kind == PartKind::Directive {
                        stack.truncate(o.elem_depth);
                    }
                    finish(o, token.end, &mut blocks);
                    continue;
                } else {
                    if !blank {
                        o.last_end = token.end;
                    }
                    open = Some(o);
                    continue;
                }
            }
            // 2. Top level.
            match &token.kind {
                Kind::StartTag {
                    name, self_closing, ..
                } => {
                    if !*self_closing && dialect.is_wrapper(name, &stack) {
                        stack.push(name.clone());
                        anchors.push(token.end);
                        continue;
                    }
                    if dialect.is_void(name) && !name.starts_with("x-") {
                        continue;
                    }
                    let (kind, shape, display) = Self::describe(text, token, dialect);
                    let o = Open {
                        kind,
                        shape,
                        name: display,
                        head: token.start,
                        elem_depth: stack.len(),
                        dir_depth: dstack.len(),
                        last_end: token.end,
                    };
                    if *self_closing {
                        finish(o, token.end, &mut blocks);
                    } else {
                        stack.push(name.clone());
                        open = Some(o);
                    }
                }
                Kind::EndTag { name } => {
                    if let Some(k) = stack.iter().rposition(|n| n == name) {
                        stack.truncate(k);
                    }
                    anchors.push(token.end);
                }
                Kind::Declaration | Kind::Instruction | Kind::Cdata => anchors.push(token.end),
                Kind::Directive {
                    name,
                    args,
                    nested: false,
                } => {
                    let role = Role::of(name, args.as_deref());
                    if matches!(role, Role::Close | Role::Branch) {
                        anchors.push(token.end);
                        continue;
                    }
                    let (kind, shape, display) = Self::describe(text, token, dialect);
                    let o = Open {
                        kind,
                        shape,
                        name: display,
                        head: token.start,
                        elem_depth: stack.len(),
                        dir_depth: dstack.len(),
                        last_end: token.end,
                    };
                    if let Some(closers) = role.closers() {
                        dstack.push(closers);
                        open = Some(o);
                    } else {
                        finish(o, token.end, &mut blocks);
                    }
                }
                _ => {}
            }
        }
        if let Some(o) = open.take() {
            let tail = o.last_end;
            finish(o, tail, &mut blocks);
        }
        (blocks, anchors)
    }

    /// End of the line holding `pos` when only blanks and complete comments follow on it,
    /// else `pos` itself.
    fn extend_line(text: &str, pos: usize) -> usize {
        let b = text.as_bytes();
        let mut j = pos;
        while j < b.len() {
            match b[j] {
                b' ' | b'\t' | b'\r' => j += 1,
                b'\n' => return j + 1,
                b'<' if b.get(j..j + 4) == Some(b"<!--".as_slice()) => {
                    match text.get(j..).and_then(|s| s.find("-->")) {
                        Some(k) if !text[j..j + k].contains('\n') => j += k + 3,
                        _ => return pos,
                    }
                }
                b'{' if b.get(j..j + 4) == Some(b"{{--".as_slice()) => {
                    match text.get(j..).and_then(|s| s.find("--}}")) {
                        Some(k) if !text[j..j + k].contains('\n') => j += k + 4,
                        _ => return pos,
                    }
                }
                _ => return pos,
            }
        }
        b.len()
    }

    /// Cut `text` into contiguous parts around `blocks` (see the module docs).
    fn cut(text: &str, blocks: &[Part], anchors: &[usize]) -> Vec<Part> {
        let len = text.len();
        let wrapper = |kind: PartKind, start: usize, end: usize| Part {
            kind,
            start,
            end,
            head: start,
            tail: end,
            shape: kind.as_str().to_string(),
            name: kind.as_str().to_string(),
        };
        let mut parts = Vec::new();
        let mut prev = 0;
        for (idx, block) in blocks.iter().enumerate() {
            let head = block.head.max(prev);
            // The last wrapper anchor of the gap splits it: before (and the rest of its line)
            // is wrapper markup, after it is the block's leading trivia.
            let split = anchors
                .iter()
                .copied()
                .filter(|a| *a > prev && *a <= head)
                .max()
                .map_or(prev, |a| Self::extend_line(text, a).min(head));
            if split > prev {
                let kind = if idx == 0 {
                    PartKind::Preamble
                } else {
                    PartKind::Markup
                };
                parts.push(wrapper(kind, prev, split));
            }
            let next_head = blocks.get(idx + 1).map_or(len, |n| n.head.max(head));
            let end = Self::extend_line(text, block.tail.max(head))
                .min(next_head)
                .max(head);
            parts.push(Part {
                start: split,
                end,
                head,
                tail: block.tail.clamp(head, end),
                ..block.clone()
            });
            prev = end;
        }
        if prev < len {
            let kind = if parts.is_empty() {
                PartKind::Preamble
            } else {
                PartKind::Epilogue
            };
            parts.push(wrapper(kind, prev, len));
        }
        parts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(text: &str, d: Dialect) -> Vec<(String, String)> {
        let p = Partition::new(text, d);
        let mut at = 0;
        for part in &p.parts {
            assert_eq!(part.start, at, "contiguous: {:?}", p.parts);
            assert!(part.start <= part.head && part.head <= part.tail && part.tail <= part.end);
            at = part.end;
        }
        assert_eq!(at, text.len(), "covers the text");
        p.parts
            .iter()
            .map(|x| (x.name.clone(), text[x.start..x.end].to_string()))
            .collect()
    }

    const PAGE: &str = "<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n  <title>T</title>\n</head>\n<body>\n  <!-- top -->\n  <header id=\"top\"><h1>Hi</h1></header>\n  <main>\n    <p>One<p>Two\n  </main>\n  <form name=\"login\" action=\"/login\"></form>\n  <div></div><div></div>\n</body>\n</html>\n";

    #[test]
    fn html_page_parts() {
        let got = names(PAGE, Dialect::Html);
        let expect = [
            ("preamble", "<!DOCTYPE html>\n<html lang=\"en\">\n"),
            ("head", "<head>\n  <title>T</title>\n</head>\n"),
            ("markup", "<body>\n"),
            (
                "header#top",
                "  <!-- top -->\n  <header id=\"top\"><h1>Hi</h1></header>\n",
            ),
            ("main", "  <main>\n    <p>One<p>Two\n  </main>\n"),
            (
                "form[name=login]",
                "  <form name=\"login\" action=\"/login\"></form>\n",
            ),
            ("div", "  <div></div>"),
            ("div", "<div></div>\n"),
            ("epilogue", "</body>\n</html>\n"),
        ];
        let got: Vec<(&str, &str)> = got.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
        assert_eq!(got, expect);
    }

    #[test]
    fn svg_and_blade_parts() {
        let svg = "<?xml version=\"1.0\"?>\n<svg xmlns=\"http://www.w3.org/2000/svg\">\n  <defs><linearGradient id=\"g\"/></defs>\n  <g id=\"layer\"><use href=\"#s\"/></g>\n  <symbol id=\"s\"><path d=\"M0 0\"/></symbol>\n  <circle r=\"1\"/>\n</svg>\n";
        let got: Vec<String> = names(svg, Dialect::Svg).into_iter().map(|x| x.0).collect();
        assert_eq!(
            got,
            [
                "preamble", "defs", "g#layer", "symbol#s", "circle", "epilogue"
            ]
        );
        let blade = "@extends('layouts.app')\n\n@section('title', 'Home')\n@section('content')\n  @if($a)\n    <div>\n  @else\n    <div class=\"b\">\n  @endif\n  </div>\n@endsection\n\n@push('scripts')\n<script src=\"/a.js\"></script>\n@endpush\n<x-alert type=\"info\" />\n<x-card>{{ $slot }}</x-card>\n";
        let got = names(blade, Dialect::Blade);
        let n: Vec<&str> = got.iter().map(|x| x.0.as_str()).collect();
        assert_eq!(
            n,
            [
                "@extends(layouts.app)",
                "@section(title)",
                "@section(content)",
                "@push(scripts)",
                "x-alert",
                "x-card"
            ]
        );
        assert!(got[2].1.starts_with("@section('content')") && got[2].1.ends_with("@endsection\n"));
        assert!(got[3].1.starts_with("\n@push"), "{:?}", got[3]);
        let p = Partition::new(blade, Dialect::Blade);
        assert_eq!(p.parts[4].kind, PartKind::Component);
        assert_eq!(p.parts[0].shape, "extends");
    }

    #[test]
    fn odd_inputs_stay_lossless() {
        for text in [
            "",
            "plain text only",
            "<div>unclosed",
            "</div></div>stray",
            "<p>a</p>\r\n<p>b</p>",
            "\u{feff}<section>é</section>",
            "<a><b></a></b>",
            "@section('x')<div>@endsection",
            "<!-- unclosed",
            "<div class=\"a\n<p>x</p>",
        ] {
            for d in [Dialect::Html, Dialect::Svg, Dialect::Blade] {
                names(text, d);
                for (cut, _) in text.char_indices() {
                    names(&text[..cut], d);
                }
            }
        }
        assert!(Partition::new("", Dialect::Html).parts.is_empty());
        let only = names("plain", Dialect::Html);
        assert_eq!(only[0].0, "preamble");
        let p = Partition::new("<header></header><main></main>", Dialect::Html);
        assert_eq!(p.part_at(0), Some(0));
        assert_eq!(p.part_at(17), Some(1));
        assert_eq!(p.part_at(999), Some(1));
        assert_eq!(PartKind::from_kind("component"), Some(PartKind::Component));
        assert!(PartKind::Directive.is_block() && !PartKind::Epilogue.is_block());
    }

    #[test]
    fn reparse_of_projection_is_a_fixpoint() {
        for (text, d) in [(PAGE, Dialect::Html)] {
            let first = Partition::new(text, d);
            let joined: String = first.parts.iter().map(|p| &text[p.start..p.end]).collect();
            let second = Partition::new(&joined, d);
            assert_eq!(first.parts, second.parts);
            for part in &first.parts {
                let alone = Partition::new(&text[part.start..part.end], d);
                let blocks: Vec<&Part> = alone.parts.iter().filter(|p| p.kind.is_block()).collect();
                if part.kind.is_block() {
                    assert_eq!(blocks.len(), 1, "{part:?}");
                    assert_eq!(blocks[0].shape, part.shape);
                } else {
                    assert!(blocks.is_empty(), "{part:?}");
                }
            }
        }
    }
}

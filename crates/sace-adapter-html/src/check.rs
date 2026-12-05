//! Whole-document validation: HTML5 / SVG (XML) structure, duplicate ids, SVG references and
//! Laravel Blade directive balance. Every finding is an [`Issue`] at a byte offset, so the
//! adapter can map it to the exact symbol and 1-based line inside that symbol.
//!
//! Blade files get the lexical checks (unclosed comments, tags, attribute values, echoes,
//! `@php` / `@verbatim`), strict directive balance and "markup opened inside a captured block
//! (`@section`, `@push`, `@slot`, `@component`) or a loop body must close inside it". HTML
//! balance is checked too, but the first conditional branch that leaves the element stack different from
//! where it started (`@if <div a> @else <div b> @endif ... </div>`, valid Blade) switches the
//! rest of the document to lenient element checking, and duplicate ids are not checked (they
//! are routinely split across `@if` / `@else`).

use crate::blade::Role;
use crate::dialect::Dialect;
use crate::facts::Facts;
use crate::lexer::{Attr, Kind, Lexed, Token};
use std::collections::{BTreeMap, BTreeSet};

/// One validation finding.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Issue {
    /// Byte offset of the offending construct in the checked text.
    pub offset: usize,
    pub message: String,
    pub suggestion: String,
    /// Document-level wrapper structure (`<html>`, `<head>`, `<body>`, the SVG root) that an
    /// edit of ANOTHER symbol can break: reported even when its own symbol is not checked.
    pub global: bool,
}

/// Validation state over one document (see the module docs).
#[derive(Debug)]
pub struct Checker {
    dialect: Dialect,
    line_starts: Vec<usize>,
    /// Open elements: folded name + start-tag offset.
    stack: Vec<(String, usize)>,
    /// Open Blade blocks: name as written, offset, role, element stack at the opener.
    #[expect(
        clippy::type_complexity,
        reason = "one private field; a named frame type would only rename the tuple"
    )]
    frames: Vec<(String, usize, Role, Vec<(String, usize)>)>,
    ids: BTreeMap<String, usize>,
    lenient: bool,
    root_seen: bool,
    root_closed: bool,
    issues: BTreeSet<Issue>,
}

impl Checker {
    /// Every issue of `text` validated as `dialect`, sorted by offset.
    pub fn check(text: &str, dialect: Dialect) -> Vec<Issue> {
        let lexed = Lexed::new(text, dialect);
        let mut c = Self {
            dialect,
            line_starts: std::iter::once(0)
                .chain(text.match_indices('\n').map(|(i, _)| i + 1))
                .collect(),
            stack: Vec::new(),
            frames: Vec::new(),
            ids: BTreeMap::new(),
            lenient: false,
            root_seen: false,
            root_closed: false,
            issues: BTreeSet::new(),
        };
        for (at, message) in &lexed.errors {
            c.issue(
                *at,
                message.clone(),
                "add the missing closing delimiter named in the message",
                true,
            );
        }
        for token in &lexed.tokens {
            c.token(text, token);
        }
        c.finish(text);
        if dialect == Dialect::Html {
            c.issues.extend(crate::angular::check_blocks(text, &lexed));
        }
        c.issues.into_iter().collect()
    }

    fn line(&self, offset: usize) -> usize {
        self.line_starts.partition_point(|s| *s <= offset).max(1)
    }

    fn issue(&mut self, offset: usize, message: String, suggestion: &str, global: bool) {
        self.issues.insert(Issue {
            offset,
            message,
            suggestion: suggestion.to_string(),
            global,
        });
    }

    /// Wrapper element whose breakage is reported document-wide.
    fn is_wrapper(&self, name: &str, depth: usize) -> bool {
        if self.dialect.is_xml() {
            depth == 0
        } else {
            matches!(name, "html" | "head" | "body")
        }
    }

    /// Element-stack length when the innermost open Blade block started.
    fn frame_base(&self) -> usize {
        self.frames.last().map_or(0, |f| f.3.len())
    }

    fn token(&mut self, text: &str, token: &Token) {
        match &token.kind {
            Kind::StartTag {
                name,
                attrs,
                self_closing,
            } => self.start_tag(token, name, attrs, *self_closing),
            Kind::EndTag { name } => self.end_tag(token, name),
            Kind::Directive { name, args, .. } if self.dialect.has_blade() => {
                self.directive(token, name, args.as_deref());
            }
            Kind::Text if self.dialect.is_xml() => {
                let src = Lexed::slice(text, token);
                if self.root_closed && !src.trim().is_empty() {
                    self.issue(
                        token.start,
                        "text after the root `</svg>` element".into(),
                        "an SVG document has exactly one root element: move it inside `<svg>`",
                        true,
                    );
                }
                self.ampersands(src, token.start);
            }
            _ => {}
        }
    }

    /// XML: every `&` must start an entity or character reference.
    fn ampersands(&mut self, src: &str, base: usize) {
        for (k, _) in src.match_indices('&') {
            let rest = &src[k + 1..];
            let body: String = rest.chars().take_while(|c| *c != ';').take(12).collect();
            let named = body.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                && body.chars().all(|c| c.is_ascii_alphanumeric());
            let numeric = body.strip_prefix('#').is_some_and(|n| {
                n.strip_prefix(['x', 'X']).map_or_else(
                    || !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()),
                    |h| !h.is_empty() && h.chars().all(|c| c.is_ascii_hexdigit()),
                )
            });
            let terminated = rest.len() > body.len() && rest[body.len()..].starts_with(';');
            if !(terminated && (named || numeric)) {
                self.issue(
                    base + k,
                    "unescaped `&` in SVG (XML) content".into(),
                    "write `&amp;` (or a complete entity such as `&#160;`)",
                    false,
                );
            }
        }
    }

    fn in_foreign(&self) -> bool {
        self.dialect.is_xml()
            || crate::dialect::in_foreign(self.stack.iter().rev().map(|(name, _)| name.as_str()))
    }

    fn start_tag(&mut self, token: &Token, name: &str, attrs: &[Attr], self_closing: bool) {
        let xml = self.dialect.is_xml();
        if xml {
            let mut seen = BTreeSet::new();
            for a in attrs {
                if !seen.insert(a.name.as_str()) {
                    self.issue(
                        a.start,
                        format!("duplicate attribute `{}` on `<{name}>` (XML)", a.name),
                        "keep a single occurrence of the attribute",
                        false,
                    );
                }
                match &a.value {
                    Some(_) if !a.quoted => {
                        self.issue(
                            a.start,
                            format!("unquoted value of attribute `{}` on `<{name}>` (XML requires quotes)", a.name),
                            "wrap the value in double quotes",
                            false,
                        );
                    }
                    Some(v) => self.ampersands(v, a.start),
                    None => self.issue(
                        a.start,
                        format!("attribute `{}` on `<{name}>` has no value (XML)", a.name),
                        "give it a value, e.g. `name=\"name\"`",
                        false,
                    ),
                }
            }
            if self.stack.is_empty() {
                if self.root_closed {
                    self.issue(
                        token.start,
                        format!("element `<{name}>` after the root `</svg>`"),
                        "an SVG document has exactly one root element: move it inside `<svg>`",
                        true,
                    );
                } else if !self.root_seen {
                    self.root_seen = true;
                    if name != "svg" {
                        self.issue(
                            token.start,
                            format!("SVG root element is `<{name}>`, expected `<svg>`"),
                            "wrap the document in `<svg xmlns=\"http://www.w3.org/2000/svg\">`",
                            true,
                        );
                    }
                }
            }
        }
        if !self.dialect.has_blade()
            && let Some(id) = Lexed::static_attr(attrs, "id")
        {
            let at = Lexed::attr(attrs, "id").map_or(token.start, |a| a.start);
            if let Some(first) = self.ids.get(id).copied() {
                // Reported at BOTH holders, so the clash is caught whichever one an edit
                // touches (an id added above an existing one included).
                let (first_line, at_line) = (self.line(first), self.line(at));
                let fix = "ids must be unique within a document: rename one of them";
                self.issue(
                    at,
                    format!("duplicate id=\"{id}\" (first defined on line {first_line})"),
                    fix,
                    false,
                );
                self.issue(
                    first,
                    format!("duplicate id=\"{id}\" (defined again on line {at_line})"),
                    fix,
                    false,
                );
            } else {
                self.ids.insert(id.to_string(), at);
            }
        }
        let foreign = self.in_foreign() || matches!(name, "svg" | "math");
        if self_closing
            && !foreign
            && !self.dialect.is_void(name)
            && !crate::facts::angular::is_component_tag(name)
            && !self.dialect.has_blade()
            && !matches!(name, "ng-container" | "ng-template" | "ng-content")
        {
            self.issue(
                token.start,
                format!("HTML element `<{name}>` cannot be self-closing"),
                "use an explicit end tag",
                false,
            );
        }
        if self_closing
            || (!foreign && self.dialect.is_void(name))
            || (!foreign && name == "plaintext")
        {
            return;
        }
        let base = self.frame_base();
        while !foreign
            && self.stack.len() > base
            && self
                .stack
                .last()
                .is_some_and(|(top, _)| self.dialect.closes_on_start(top, name))
        {
            self.stack.pop();
        }
        self.stack.push((name.to_string(), token.start));
    }

    fn end_tag(&mut self, token: &Token, name: &str) {
        if !self.in_foreign() && self.dialect.is_void(name) {
            self.issue(
                token.start,
                format!("void element `<{name}>` cannot have an end tag `</{name}>`"),
                "delete the end tag (void elements never have content)",
                false,
            );
            return;
        }
        let base = self.frame_base();
        let at_line = self.line(token.start);
        // Blade closes `<x-slot:title>` with a plain `</x-slot>` (Laravel's documented form).
        let blade_slot = self.dialect.has_blade() && name == "x-slot";
        match self
            .stack
            .iter()
            .rposition(|(n, _)| n == name || (blade_slot && n.starts_with("x-slot:")))
        {
            Some(k) if k >= base => {
                let closed: Vec<(String, usize)> = self.stack.drain(k + 1..).collect();
                for (depth, (n, at)) in closed.iter().enumerate() {
                    if (!self.dialect.has_optional_end(n) || self.in_foreign()) && !self.lenient {
                        let global = self.is_wrapper(n, k + 1 + depth);
                        self.issue(
                            *at,
                            format!("`<{n}>` is not closed before `</{name}>` on line {at_line}"),
                            &format!("add `</{n}>` before `</{name}>`"),
                            global,
                        );
                    }
                }
                self.stack.truncate(k);
                if self.dialect.is_xml() && k == 0 {
                    self.root_closed = true;
                }
            }
            Some(k) => {
                // Closes an element opened outside the current Blade block (a conditional
                // wrapper): valid Blade, so element checking turns lenient.
                self.lenient = true;
                self.stack.truncate(k);
            }
            None => {
                if !self.lenient {
                    let global = self.is_wrapper(name, 0) && !self.dialect.is_xml();
                    self.issue(
                        token.start,
                        format!("stray end tag `</{name}>`: no `<{name}>` is open"),
                        &format!("delete `</{name}>` or add the missing `<{name}>`"),
                        global,
                    );
                }
            }
        }
    }

    fn directive(&mut self, token: &Token, name: &str, args: Option<&str>) {
        let role = Role::of(name, args);
        let lower = name.to_ascii_lowercase();
        if role.closers().is_some() {
            self.frames
                .push((name.to_string(), token.start, role, self.stack.clone()));
            return;
        }
        match role {
            Role::Branch => {
                let top = self.frames.last().map(|f| (f.0.to_ascii_lowercase(), f.2));
                let fits = match lower.as_str() {
                    "case" | "default" => top.as_ref().is_some_and(|t| t.0 == "switch"),
                    "empty" => top.as_ref().is_some_and(|t| t.0 == "forelse"),
                    _ => top
                        .as_ref()
                        .is_some_and(|t| matches!(t.1, Role::Conditional(_))),
                };
                if fits {
                    self.branch();
                } else if !matches!(lower.as_str(), "case" | "default" | "empty") {
                    self.issue(
                        token.start,
                        format!("`@{name}` outside of an `@if`-style block"),
                        "move it between `@if(...)` and `@endif`, or delete it",
                        false,
                    );
                }
            }
            Role::Close => {
                let Some(k) = self
                    .frames
                    .iter()
                    .rposition(|f| f.2.closers().is_some_and(|c| c.contains(&lower.as_str())))
                else {
                    self.issue(
                        token.start,
                        format!("`@{name}` has no matching opening directive"),
                        "delete it or add the opening directive it closes",
                        false,
                    );
                    return;
                };
                let line = self.line(token.start);
                let inner: Vec<_> = self.frames.drain(k + 1..).collect();
                for f in inner.iter().rev() {
                    let want =
                        f.2.closers()
                            .and_then(|c| c.first())
                            .copied()
                            .unwrap_or("end");
                    self.issue(
                        f.1,
                        format!("`@{}` is not closed before `@{name}` on line {line}", f.0),
                        &format!("add `@{want}` before `@{name}`"),
                        false,
                    );
                }
                if let Some(frame) = self.frames.pop() {
                    self.close_frame(frame, name);
                }
            }
            _ => {}
        }
    }

    /// `@else`-style branch: the element stack must match the block's opener again.
    fn branch(&mut self) {
        let Some(saved) = self.frames.last().map(|f| f.3.clone()) else {
            return;
        };
        self.trim_optional(saved.len());
        if self.stack != saved {
            self.lenient = true;
        }
        self.stack = saved;
    }

    fn trim_optional(&mut self, keep: usize) {
        while self.stack.len() > keep
            && self
                .stack
                .last()
                .is_some_and(|(n, _)| self.dialect.has_optional_end(n))
        {
            self.stack.pop();
        }
    }

    fn close_frame(&mut self, frame: (String, usize, Role, Vec<(String, usize)>), closer: &str) {
        let (name, _, role, saved) = frame;
        self.trim_optional(saved.len());
        let same_prefix = self.stack.len() >= saved.len() && self.stack[..saved.len()] == saved[..];
        let leaked: Vec<(String, usize)> = if same_prefix {
            self.stack[saved.len()..].to_vec()
        } else {
            Vec::new()
        };
        match role {
            Role::Capture(_) | Role::Loop(_) if same_prefix => {
                for (n, at) in leaked {
                    if !self.lenient {
                        self.issue(
                            at,
                            format!(
                                "`<{n}>` opened inside `@{name}` is not closed before `@{closer}`"
                            ),
                            &format!("add `</{n}>` before `@{closer}`"),
                            false,
                        );
                    }
                }
            }
            Role::Raw(_) => {}
            _ => {
                if !same_prefix || !leaked.is_empty() {
                    self.lenient = true;
                }
            }
        }
        self.stack = saved;
    }

    fn finish(&mut self, text: &str) {
        let frames = std::mem::take(&mut self.frames);
        for (name, at, role, _) in frames {
            let want = role
                .closers()
                .and_then(|c| c.first())
                .copied()
                .unwrap_or("end");
            self.issue(
                at,
                format!("`@{name}` is never closed (expected `@{want}`)"),
                &format!("add `@{want}`"),
                false,
            );
        }
        let open = std::mem::take(&mut self.stack);
        for (depth, (n, at)) in open.iter().enumerate() {
            if (!self.dialect.has_optional_end(n)
                || crate::dialect::in_foreign(
                    open[..depth].iter().rev().map(|(name, _)| name.as_str()),
                ))
                && !self.lenient
            {
                let global = self.is_wrapper(n, depth);
                self.issue(
                    *at,
                    format!("`<{n}>` is never closed"),
                    &format!("add `</{n}>`"),
                    global,
                );
            }
        }
        if !self.dialect.is_xml() {
            return;
        }
        if !self.root_seen && !text.trim().is_empty() {
            self.issue(
                0,
                "SVG document has no `<svg>` root element".into(),
                "wrap the content in `<svg xmlns=\"http://www.w3.org/2000/svg\">`",
                true,
            );
        }
        let facts = Facts::of(text, self.dialect);
        let ids: BTreeSet<&str> = facts.ids.iter().map(|(i, _)| i.as_str()).collect();
        for (id, at, strict) in &facts.id_refs {
            if *strict && !ids.contains(id.as_str()) {
                self.issue(
                    *at,
                    format!("reference `#{id}` points at no element with id=\"{id}\""),
                    "fix the reference or add the referenced element (e.g. in `<defs>`)",
                    false,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msgs(text: &str, d: Dialect) -> Vec<String> {
        Checker::check(text, d)
            .into_iter()
            .map(|i| format!("{}: {}", i.offset, i.message))
            .collect()
    }

    #[test]
    fn valid_documents_pass() {
        let html = "<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\"><title>x</title><link rel=\"stylesheet\" href=\"a.css\"></head>\n<body><ul><li>a<li>b</ul><p>one<p>two<div><br><img src=\"x\"><input></div><table><tr><td>1<td>2</table><script>if (a<b) {}</script></body></html>\n";
        assert!(
            msgs(html, Dialect::Html).is_empty(),
            "{:?}",
            msgs(html, Dialect::Html)
        );
        let svg = "<?xml version=\"1.0\"?>\n<svg xmlns=\"http://www.w3.org/2000/svg\"><defs><linearGradient id=\"g\"/></defs><rect fill=\"url(#g)\"/><text>A &amp; B &#160;</text></svg>\n";
        assert!(
            msgs(svg, Dialect::Svg).is_empty(),
            "{:?}",
            msgs(svg, Dialect::Svg)
        );
        let blade = "@extends('l')\n@section('c')\n@if($a)\n<div class=\"a\">\n@else\n<div class=\"b\">\n@endif\n<p>x</p>\n</div>\n@foreach($xs as $x)\n<li>{{ $x }}</li>\n@endforeach\n@forelse($ys as $y)\n{{ $y }}\n@empty\nnone\n@endforelse\n@switch($k)\n@case(1)\na\n@break\n@default\nb\n@endswitch\n<input @checked($on) @if($r) required @endif>\n@endsection\n@section('t', 'Title')\n";
        assert!(
            msgs(blade, Dialect::Blade).is_empty(),
            "{:?}",
            msgs(blade, Dialect::Blade)
        );
    }

    #[test]
    fn html_structure_errors() {
        let got = msgs(
            "<main>\n<div>\n</main>\n<span></b>\n<br></br>\n",
            Dialect::Html,
        );
        assert!(
            got.iter()
                .any(|m| m.starts_with("7: `<div>` is not closed before `</main>` on line 3")),
            "{got:?}"
        );
        assert!(
            got.iter().any(|m| m.contains("stray end tag `</b>`")),
            "{got:?}"
        );
        assert!(
            got.iter().any(|m| m.contains("void element `<br>`")),
            "{got:?}"
        );
        assert!(
            got.iter().any(|m| m.contains("`<span>` is never closed")),
            "{got:?}"
        );
        let dup = Checker::check("<p id=\"a\"></p>\n<div id=\"a\"></div>", Dialect::Html);
        assert_eq!(dup.len(), 2);
        assert!(dup[0].offset == 3 && dup[0].message.contains("defined again on line 2"));
        assert!(
            dup[1]
                .message
                .contains("duplicate id=\"a\" (first defined on line 1)")
        );
        let wrap = Checker::check("<html><body><main></main></html>", Dialect::Html);
        assert!(
            wrap.iter()
                .any(|i| i.global && i.message.contains("`<body>`")),
            "{wrap:?}"
        );
        let lex = Checker::check("<div>\n<!-- x\n</div>", Dialect::Html);
        assert!(lex.iter().any(|i| i.message.contains("HTML comment")));
    }

    #[test]
    fn svg_xml_errors() {
        for (text, needle) in [
            ("<svg><g></svg>", "`<g>` is not closed"),
            ("<svg><G></g></svg>", "stray end tag `</g>`"),
            ("<svg><rect width=3/></svg>", "unquoted value"),
            ("<svg><rect a=\"1\" a=\"2\"/></svg>", "duplicate attribute"),
            ("<svg></svg><g/>", "after the root"),
            ("<g/>", "expected `<svg>`"),
            ("<svg><text>a & b</text></svg>", "unescaped `&`"),
            ("<svg><use href=\"#nope\"/></svg>", "`#nope`"),
            ("<svg><path d=\"M0\"></svg>", "`<path>` is not closed"),
            ("<svg><br></svg>", "`<br>` is not closed"),
        ] {
            let got = msgs(text, Dialect::Svg);
            assert!(got.iter().any(|m| m.contains(needle)), "{text}: {got:?}");
        }
    }

    #[test]
    fn blade_balance_errors() {
        for (text, needle) in [
            (
                "@section('a')\n<p>x</p>\n",
                "`@section` is never closed (expected `@endsection`)",
            ),
            (
                "@if($a)\n@foreach($b as $c)\n@endif\n",
                "`@foreach` is not closed before `@endif` on line 3",
            ),
            (
                "@endforeach\n",
                "`@endforeach` has no matching opening directive",
            ),
            ("@else\n", "`@else` outside"),
            (
                "@push('js')\n<div>\n@endpush\n",
                "`<div>` opened inside `@push` is not closed before `@endpush`",
            ),
            ("@component('alert')\nx\n", "`@component` is never closed"),
            ("<p>{{ $x </p>\n", "Blade echo `{{`"),
            ("{!! $x\n", "Blade echo `{!!`"),
            ("{{-- note\n", "Blade comment"),
        ] {
            let got = msgs(text, Dialect::Blade);
            assert!(got.iter().any(|m| m.contains(needle)), "{text}: {got:?}");
        }
        // Conditional wrappers are valid Blade: lenient from the first divergent branch on.
        let ok = "@if($w)\n<div class=\"wrap\">\n@endif\n<p>x</p>\n@if($w)\n</div>\n@endif\n";
        assert!(
            msgs(ok, Dialect::Blade).is_empty(),
            "{:?}",
            msgs(ok, Dialect::Blade)
        );
        // Laravel's documented slot syntax closes `<x-slot:name>` with `</x-slot>`.
        let slot =
            "<x-alert>\n<x-slot:title>T</x-slot>\n<x-slot:footer>F</x-slot:footer>\n</x-alert>\n";
        assert!(
            msgs(slot, Dialect::Blade).is_empty(),
            "{:?}",
            msgs(slot, Dialect::Blade)
        );
        assert!(!msgs("<x-slot:title>T</x-slot>", Dialect::Html).is_empty());
        // Duplicate ids across branches are not Blade errors.
        let ids = "@if($a)<input id=\"x\">@else<input id=\"x\" disabled>@endif";
        assert!(msgs(ids, Dialect::Blade).is_empty());
    }
}

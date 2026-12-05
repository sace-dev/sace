//! What one symbol body defines and references: DOM ids, templates, forms, SVG symbols and
//! defs, Blade sections / yields / stacks / props / slots (the contract), plus URL, id,
//! class, view, component and route references (the edges) and a short doc text.

use crate::blade::Role;
use crate::dialect::Dialect;
use crate::lexer::{Attr, Kind, Lexed};
use std::collections::BTreeSet;

/// Everything [`Facts::of`] extracts from one body. Offsets are byte offsets into that body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Facts {
    /// Static `id="..."` values with the offset of their attribute.
    pub ids: Vec<(String, usize)>,
    /// Same-document id references (`href="#x"`, `for`, `aria-*`, `url(#x)`, ...), with
    /// `strict == true` for SVG paint / `<use>` references that must resolve.
    pub id_refs: Vec<(String, usize, bool)>,
    /// Local URL references (`href`, `src`, `action`, `srcset`, `@vite`, `asset()`), as written
    /// without query / fragment.
    pub urls: BTreeSet<String>,
    /// Blade view references: `("extends" | "include" | "component", "view.name")`.
    pub views: BTreeSet<(String, String)>,
    /// Laravel `route('name')` references.
    pub routes: BTreeSet<String>,
    /// Static class names used in `class="..."`.
    pub classes: BTreeSet<String>,
    /// Contract lines (`id #hero`, `blade-section content`, ...).
    pub surface: BTreeSet<String>,
    /// Blade `@section` / `@push` names this body fills (for `@yield` / `@stack` resolution).
    pub fills: BTreeSet<(String, String)>,
    /// Blade `@yield` / `@stack` / `@section ... @show` names this body exposes.
    pub slots_exposed: BTreeSet<(String, String)>,
    /// Plain text summary: `<title>`, first heading, `aria-label`, or directive.
    pub doc: String,
    /// Angular component members the body binds to (`(click)="onSave()"`, `[asset]="current"`,
    /// `{{ total() }}`, `*ngIf="show"`, `@if (loading())`), template locals excluded (HTML
    /// dialect only; see [`angular::Uses`]).
    pub ng_members: BTreeSet<String>,
    /// Angular child-component tags the body renders (`<app-asset-card>`), HTML dialect only.
    pub ng_selectors: BTreeSet<String>,
    pub(crate) ng_directives_and_pipes: BTreeSet<String>,
    pub(crate) ng_locals: BTreeSet<String>,
}

impl Facts {
    /// `EdgeKind::Unresolved` prefix of a local URL reference outside this snapshot.
    pub const URL_PREFIX: &'static str = "html-ref:";
    /// `EdgeKind::Unresolved` prefix of a Blade view reference outside this snapshot.
    pub const VIEW_PREFIX: &'static str = "blade-view:";
    /// `EdgeKind::Unresolved` prefix of a Laravel route-name reference.
    pub const ROUTE_PREFIX: &'static str = "blade-route:";
    /// `EdgeKind::Unresolved` prefix of a class-name reference (resolved by CSS, not here).
    pub const CLASS_PREFIX: &'static str = "html-class:";
    /// `EdgeKind::Unresolved` prefix of an id reference no symbol of the document defines.
    pub const ID_PREFIX: &'static str = "html-idref:";
    /// Doc text cap (characters).
    pub const DOC_CAP: usize = 240;
    /// Class names kept per symbol (keeps utility-class heavy markup from bloating refs).
    pub const CLASS_CAP: usize = 64;

    /// Extract the facts of `body` (lexed with `dialect`).
    pub fn of(body: &str, dialect: Dialect) -> Self {
        let lexed = Lexed::new(body, dialect);
        let mut f = Self::default();
        let mut defs_depth: Vec<usize> = Vec::new();
        let mut depth = 0usize;
        let mut heading: Option<(String, String)> = None;
        let mut title = String::new();
        let mut label = String::new();
        let mut in_title = false;
        let mut first_directive = String::new();
        let mut ng = (dialect == Dialect::Html).then(angular::Uses::default);
        for (idx, token) in lexed.tokens.iter().enumerate() {
            let src = Lexed::slice(body, token);
            match &token.kind {
                Kind::StartTag {
                    name,
                    attrs,
                    self_closing,
                } => {
                    f.tag(name, attrs, dialect, !defs_depth.is_empty());
                    if let Some(ng) = ng.as_mut() {
                        ng.element(name, attrs);
                    }
                    if label.is_empty()
                        && let Some(l) = Lexed::static_attr(attrs, "aria-label")
                    {
                        label = l.to_string();
                    }
                    let opens = !*self_closing && !dialect.is_void(name);
                    if opens {
                        depth += 1;
                        if name == "defs" {
                            defs_depth.push(depth);
                        }
                    }
                    if name == "title" {
                        in_title = title.is_empty();
                    }
                    if heading.is_none() && is_heading(name) && opens {
                        heading = Some((name.clone(), String::new()));
                    }
                    if name == "style" && dialect.is_xml() {
                        // SVG `<style>` text is CSS: `url(#g)` paints count as references.
                        if let Some(next) = lexed.tokens.get(idx + 1)
                            && next.kind == Kind::RawText
                        {
                            f.url_id_refs(Lexed::slice(body, next), next.start);
                        }
                    }
                }
                Kind::EndTag { name } => {
                    if defs_depth.last() == Some(&depth) && name == "defs" {
                        defs_depth.pop();
                    }
                    depth = depth.saturating_sub(1);
                    in_title = false;
                    if let Some((h, text)) = &heading
                        && h == name
                        && !text.trim().is_empty()
                        && f.doc.is_empty()
                    {
                        f.doc.clone_from(text);
                    }
                }
                Kind::Text | Kind::RawText => {
                    if let Some(ng) = ng.as_mut()
                        && (token.kind == Kind::Text || in_title)
                    {
                        ng.text(src);
                    }
                    if in_title {
                        title.push_str(src);
                    }
                    if let Some((_, text)) = heading.as_mut()
                        && f.doc.is_empty()
                    {
                        text.push_str(src);
                        text.push(' ');
                    }
                }
                Kind::Directive { name, args, .. } => {
                    if first_directive.is_empty() {
                        first_directive = src.to_string();
                    }
                    f.directive(name, args.as_deref());
                }
                Kind::Echo { .. } => f.helpers(src),
                _ => {}
            }
        }
        let doc = [title, std::mem::take(&mut f.doc), label, first_directive]
            .into_iter()
            .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
            .find(|s| !s.is_empty())
            .unwrap_or_default();
        f.doc = doc.chars().take(Self::DOC_CAP).collect();
        if let Some(mut ng) = ng {
            f.ng_directives_and_pipes = std::mem::take(&mut ng.directives_and_pipes);
            f.ng_locals.clone_from(&ng.locals);
            (f.ng_members, f.ng_selectors) = ng.finish();
        }
        f
    }

    /// Contract surface of a symbol of `kind` / `shape` with these facts: a header line plus
    /// every exposed name, sorted (body-only edits leave it unchanged).
    pub fn contract_surface(&self, kind: &str, shape: &str) -> String {
        let mut out = format!("{kind} {shape}");
        for line in &self.surface {
            out.push('\n');
            out.push_str(line);
        }
        out
    }

    fn tag(&mut self, name: &str, attrs: &[Attr], dialect: Dialect, in_defs: bool) {
        if let Some(id) = Lexed::static_attr(attrs, "id") {
            let at = Lexed::attr(attrs, "id").map_or(0, |a| a.start);
            self.ids.push((id.to_string(), at));
            self.surface.insert(format!("id #{id}"));
            match name {
                "template" => {
                    self.surface.insert(format!("template #{id}"));
                }
                "symbol" => {
                    self.surface.insert(format!("svg-symbol #{id}"));
                }
                _ if in_defs => {
                    self.surface.insert(format!("svg-def #{id}"));
                }
                _ => {}
            }
        }
        if name == "form" {
            let who = Lexed::static_attr(attrs, "name")
                .or_else(|| Lexed::static_attr(attrs, "id"))
                .unwrap_or("-");
            let action = Lexed::attr(attrs, "action")
                .and_then(|a| a.value.as_deref())
                .unwrap_or("");
            let method = Lexed::static_attr(attrs, "method").unwrap_or("get");
            self.surface.insert(format!(
                "form {who} action={} method={}",
                action.trim(),
                method.to_ascii_lowercase()
            ));
        }
        if dialect.has_blade() && name.starts_with("x-") {
            if let Some(slot) = name.strip_prefix("x-slot:") {
                self.surface.insert(format!("blade-slot {slot}"));
            } else if name == "x-slot" {
                if let Some(slot) = Lexed::static_attr(attrs, "name") {
                    self.surface.insert(format!("blade-slot {slot}"));
                }
            } else if name != "x-dynamic-component" {
                self.views
                    .insert(("component".into(), name["x-".len()..].to_string()));
            }
        }
        for a in attrs {
            let Some(value) = a.value.as_deref() else {
                continue;
            };
            let attr = a.name.to_ascii_lowercase();
            if dialect.has_blade() {
                self.helpers(value);
            }
            for id in crate::mdn_data::id_targets(name, a) {
                self.id_refs.push((id.to_string(), a.start, false));
            }
            match attr.as_str() {
                "href" | "xlink:href" | "src" | "action" | "poster" | "data" | "formaction" => {
                    if let Some(id) = value.trim().strip_prefix('#') {
                        let strict = name == "use" || (dialect.is_xml() && name == "image");
                        self.id_ref(id, a.start, strict);
                    } else {
                        self.url(value);
                    }
                }
                "srcset" | "imagesrcset" => {
                    for candidate in value.split(',') {
                        if let Some(u) = candidate.split_whitespace().next() {
                            self.url(u);
                        }
                    }
                }
                "usemap" => {
                    if let Some(id) = value.trim().strip_prefix('#') {
                        self.id_ref(id, a.start, false);
                    }
                }
                "class" => {
                    for c in value.split_whitespace() {
                        let dynamic = c.contains(['{', '}', '$', '@', '<', '>', '(', ')']);
                        if !dynamic && self.classes.len() < Self::CLASS_CAP {
                            self.classes.insert(c.to_string());
                        }
                    }
                }
                _ => {}
            }
            if value.contains("url(") {
                self.url_id_refs(value, a.start);
            }
        }
    }

    fn id_ref(&mut self, id: &str, at: usize, strict: bool) {
        let dynamic = id.is_empty() || id.contains(['{', '}', '$', '@', '<', ' ', '/']);
        if !dynamic {
            self.id_refs.push((id.to_string(), at, strict));
        }
    }

    /// `url(#id)` paint / clip / mask / filter / marker references in CSS-ish text.
    fn url_id_refs(&mut self, text: &str, at: usize) {
        let mut rest = text;
        while let Some(k) = rest.find("url(") {
            let tail = rest[k + 4..].trim_start_matches(['\'', '"', ' ']);
            if let Some(id) = tail.strip_prefix('#') {
                let id: String = id
                    .chars()
                    .take_while(|c| !matches!(c, ')' | '\'' | '"' | ' '))
                    .collect();
                self.id_ref(&id, at, true);
            }
            rest = &rest[k + 4..];
        }
    }

    fn url(&mut self, raw: &str) {
        let v = raw.trim();
        let lower = v.to_ascii_lowercase();
        let external = lower.contains("://")
            || lower.starts_with("//")
            || ["mailto:", "tel:", "data:", "javascript:", "blob:", "sms:"]
                .iter()
                .any(|p| lower.starts_with(p));
        let dynamic = v.contains(['{', '}', '$', '@', '<', '>']);
        let path = v.split(['?', '#']).next().unwrap_or("").trim();
        if !external && !dynamic && !path.is_empty() {
            self.urls.insert(path.to_string());
        }
    }

    /// Laravel helpers in Blade echoes / directive args / attribute values: `route('n')`,
    /// `asset('p')`, `url('p')`, `mix('p')`, `view('v')`.
    fn helpers(&mut self, text: &str) {
        for func in ["route", "asset", "url", "mix", "secure_asset", "view"] {
            let mut rest = text;
            let pat = format!("{func}(");
            while let Some(k) = rest.find(&pat) {
                let boundary = rest[..k]
                    .chars()
                    .last()
                    .is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '$' || c == '>'));
                let after = &rest[k + pat.len()..];
                if boundary
                    && let Some(close) = after.find(')')
                    && let Some(arg) = Role::string_args(&after[..close]).into_iter().next()
                {
                    match func {
                        "route" => {
                            self.routes.insert(arg);
                        }
                        "view" => {
                            self.views.insert(("include".into(), arg));
                        }
                        _ => self.url(&arg),
                    }
                }
                rest = after;
            }
        }
    }

    fn directive(&mut self, name: &str, args: Option<&str>) {
        let lower = name.to_ascii_lowercase();
        let raw = args.unwrap_or_default();
        self.helpers(raw);
        let strings = Role::string_args(raw);
        let first = strings.first().cloned();
        match (lower.as_str(), first) {
            ("extends", Some(v)) => {
                self.surface.insert(format!("blade-extends {v}"));
                self.views.insert(("extends".into(), v));
            }
            (
                "include" | "includeif" | "includewhen" | "includeunless" | "includeisolated"
                | "each",
                Some(v),
            ) => {
                self.views.insert(("include".into(), v));
            }
            ("component" | "componentfirst", Some(v)) => {
                self.views.insert(("component".into(), v));
            }
            ("includefirst", _) => {
                for v in Role::string_args(raw.trim().trim_start_matches('[').trim_end_matches(']'))
                {
                    self.views.insert(("include".into(), v));
                }
            }
            ("section", Some(v)) => {
                self.surface.insert(format!("blade-section {v}"));
                self.fills.insert(("section".into(), v));
            }
            ("yield", Some(v)) => {
                self.surface.insert(format!("blade-yield {v}"));
                self.slots_exposed.insert(("section".into(), v));
            }
            ("stack", Some(v)) => {
                self.surface.insert(format!("blade-stack {v}"));
                self.slots_exposed.insert(("stack".into(), v));
            }
            ("push" | "prepend" | "pushonce" | "prependonce", Some(v)) => {
                self.surface.insert(format!("blade-push {v}"));
                self.fills.insert(("stack".into(), v));
            }
            ("slot", Some(v)) => {
                self.surface.insert(format!("blade-slot {v}"));
            }
            ("props" | "aware", _) => {
                let keys = Self::prop_keys(raw);
                self.surface
                    .insert(format!("blade-{lower} {}", keys.join(", ")));
            }
            ("vite", _) => {
                for v in Role::string_args(raw.trim().trim_start_matches('[').trim_end_matches(']'))
                {
                    self.url(&v);
                }
            }
            _ => {}
        }
    }

    /// Keys of a Blade `@props([...])` array: `['type' => 'info', 'message']` gives
    /// `["message", "type"]` (sorted).
    fn prop_keys(args: &str) -> Vec<String> {
        let inner = args.trim().trim_start_matches('[').trim_end_matches(']');
        let mut keys: Vec<String> = Vec::new();
        let mut depth = 0usize;
        let mut item = String::new();
        let mut items = Vec::new();
        for c in inner.chars() {
            match c {
                '[' | '(' | '{' => depth += 1,
                ']' | ')' | '}' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => {
                    items.push(std::mem::take(&mut item));
                    continue;
                }
                _ => {}
            }
            item.push(c);
        }
        items.push(item);
        for it in items {
            let key = it.split("=>").next().unwrap_or("").trim();
            let key = key.trim_matches(['\'', '"']);
            if !key.is_empty() && !key.contains(['$', '(', ' ']) {
                keys.push(key.to_string());
            }
        }
        keys.sort();
        keys.dedup();
        keys
    }
}

/// Angular template syntax in the HTML dialect (`.component.html` and plain `.html` templates):
/// event / property / two-way bindings, structural directives, template references,
/// interpolations, built-in control flow (`@if`, `@for`, `@switch`, `@defer`, `@let`) and
/// custom-element tags, reduced to the component members and child-component selectors one
/// template block uses. Template locals (`let item`, `#ref`, `as x`, `@let x`, `@for (x of ...)`)
/// are dropped, so they never become references.
pub mod angular {
    use crate::lexer::Attr;
    use std::collections::BTreeSet;

    /// `EdgeKind::Unresolved` prefix of a component member a template binds to:
    /// `ng-member:<template path>:<name>` (resolved to the `@Component` class by the engine's
    /// cross-language Angular bridge).
    pub const MEMBER_PREFIX: &str = "ng-member:";
    /// `EdgeKind::Unresolved` prefix of a child component tag: `ng-selector:<tag>`.
    pub const SELECTOR_PREFIX: &str = "ng-selector:";
    /// Names kept per symbol and kind (keeps huge templates from bloating refs).
    pub const CAP: usize = 128;

    /// Expression words that are never component members.
    const KEYWORDS: &[&str] = &[
        "true",
        "false",
        "null",
        "undefined",
        "this",
        "typeof",
        "void",
        "in",
        "instanceof",
        "new",
        "let",
        "of",
        "as",
    ];

    /// Hyphenated SVG / `MathML` element names (never component selectors).
    const FOREIGN_TAGS: &[&str] = &[
        "annotation-xml",
        "color-profile",
        "font-face",
        "font-face-format",
        "font-face-name",
        "font-face-src",
        "font-face-uri",
        "missing-glyph",
    ];

    /// Angular built-in template-context variables (`*ngFor="...; index as i"`).
    const CONTEXT_VARS: &[&str] = &["index", "count", "first", "last", "even", "odd"];

    /// Members, selectors and locals collected over one body.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    pub struct Uses {
        members: BTreeSet<String>,
        selectors: BTreeSet<String>,
        pub(super) directives_and_pipes: BTreeSet<String>,
        pub(super) locals: BTreeSet<String>,
    }

    /// Whether `tag` (already lowercased by the HTML dialect) names a custom element that can
    /// be an Angular component: hyphenated, not an Angular built-in (`ng-container`,
    /// `ng-template`, `ng-content`) and not a hyphenated SVG / `MathML` element.
    pub fn is_component_tag(tag: &str) -> bool {
        tag.contains('-')
            && tag.starts_with(|c: char| c.is_ascii_alphabetic())
            && tag
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            && !matches!(tag, "ng-container" | "ng-template" | "ng-content")
            && !FOREIGN_TAGS.contains(&tag)
    }

    fn is_ident_start(c: u8) -> bool {
        c.is_ascii_alphabetic() || c == b'_' || c == b'$'
    }

    fn is_ident(c: u8) -> bool {
        c.is_ascii_alphanumeric() || c == b'_' || c == b'$'
    }

    /// The leading identifier of `s` (after whitespace) and the rest after it.
    fn leading_ident(s: &str) -> Option<(&str, &str)> {
        let t = s.trim_start();
        let n = t.bytes().take_while(|c| is_ident(*c)).count();
        (n > 0 && t.bytes().next().is_some_and(is_ident_start)).then(|| (&t[..n], &t[n..]))
    }

    /// Split `s` at top-level `sep` bytes (quotes and `()[]{}` nesting respected).
    fn split_top(s: &str, sep: u8) -> Vec<&str> {
        let sep = char::from(sep).to_string();
        let mut out = Vec::new();
        let mut rest = s;
        while let Some(end) = crate::angular::delimiter(rest, 0, &sep) {
            out.push(&rest[..end]);
            rest = &rest[end + 1..];
        }
        out.push(rest);
        out
    }

    fn arrow_locals(expr: &str, at: usize) -> Option<(std::ops::Range<usize>, BTreeSet<&str>)> {
        let lhs = expr[..at].trim_end();
        let (start, params) = if let Some(inner) = lhs.strip_suffix(')') {
            let open = inner.rfind('(')?;
            (open, &inner[open + 1..])
        } else {
            let start = lhs
                .trim_end_matches(|c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '$'))
                .len();
            (start, &lhs[start..])
        };
        let names = params
            .split(',')
            .filter_map(|p| leading_ident(p.trim().trim_start_matches("...")).map(|(name, _)| name))
            .collect();
        let end = [",", ")", "]", "}", ";"]
            .iter()
            .filter_map(|stop| crate::angular::delimiter(expr, at + 2, stop))
            .min()
            .unwrap_or(expr.len());
        Some((start..end, names))
    }

    /// Root identifiers of an Angular expression: names not reached through `.` / `?.` / `!.`,
    /// not object-literal keys, not pipe names, not keywords and not `$`-prefixed context
    /// variables (`$event`, `$index`, `$any`); `this.x` yields `x`. With `calls`, every called
    /// name is kept too, including members reached through a path (`ctrl.onSave($event)`
    /// yields `ctrl` and `onSave`), which is how event-binding handlers are written.
    pub fn expression_names(expr: &str, calls: bool) -> BTreeSet<String> {
        scan_expression(expr, calls, &mut BTreeSet::new(), 0)
    }

    fn scan_expression(
        expr: &str,
        calls: bool,
        pipes: &mut BTreeSet<String>,
        depth: usize,
    ) -> BTreeSet<String> {
        let b = expr.as_bytes();
        let mut locals = Vec::new();
        let mut out = BTreeSet::new();
        let (mut i, mut prev, mut braces) = (0usize, 0u8, 0usize);
        let (mut after_pipe, mut this_dot, mut literal_receiver) = (false, false, false);
        while i < b.len() {
            let c = b[i];
            if c.is_ascii_whitespace() {
                i += 1;
                continue;
            }
            if matches!(c, b'\'' | b'"' | b'`') {
                let end = crate::angular::quote_end(expr, i);
                if c == b'`' && depth < 64 {
                    let mut at = i + 1;
                    while at < end {
                        if b[at] == b'\\' {
                            at += 2;
                        } else if b[at..].starts_with(b"${") {
                            let Some(close) = crate::angular::delimiter(expr, at + 2, "}") else {
                                break;
                            };
                            for name in
                                scan_expression(&expr[at + 2..close], calls, pipes, depth + 1)
                            {
                                out.insert((name, at));
                            }
                            at = close + 1;
                        } else {
                            at += 1;
                        }
                    }
                }
                i = end;
                prev = c;
                literal_receiver = true;
                continue;
            }
            if c == b'/'
                && crate::angular::can_start_regex(prev)
                && let Some(end) = crate::angular::regex_end(expr, i)
            {
                i = end;
                prev = b'a';
                literal_receiver = true;
                continue;
            }
            if b[i..].starts_with(b"...") {
                i += 3;
                prev = 0;
                literal_receiver = false;
                continue;
            }
            if b[i..].starts_with(b"=>") {
                locals.extend(arrow_locals(expr, i));
            }
            if c.is_ascii_digit() {
                while i < b.len() && (is_ident(b[i]) || b[i] == b'.') {
                    i += 1;
                }
                prev = b'0';
                literal_receiver = true;
                continue;
            }
            if is_ident_start(c) {
                let start = i;
                while i < b.len() && is_ident(b[i]) {
                    i += 1;
                }
                let name = &expr[start..i];
                let next = expr[i..].trim_start().bytes().next();
                let accessed = prev == b'.';
                let key = braces > 0 && next == Some(b':') && matches!(prev, b'{' | b',');
                if after_pipe {
                    pipes.insert(name.to_string());
                    after_pipe = false;
                } else if !key && (!accessed || this_dot) {
                    if name == "this" && next == Some(b'.') {
                        this_dot = true;
                        prev = b'a';
                        continue;
                    }
                    if !KEYWORDS.contains(&name) && !name.starts_with('$') {
                        out.insert((name.to_string(), start));
                    }
                } else if calls && accessed && !literal_receiver && next == Some(b'(') {
                    out.insert((name.to_string(), start));
                }
                this_dot = false;
                if !accessed {
                    literal_receiver = false;
                }
                prev = if !accessed && matches!(name, "typeof" | "void" | "in" | "instanceof") {
                    0
                } else {
                    b'a'
                };
                continue;
            }
            match c {
                b'|' if b.get(i + 1) == Some(&b'|') => {
                    i += 1;
                }
                b'|' => after_pipe = true,
                b'{' => braces += 1,
                b'}' => braces = braces.saturating_sub(1),
                _ => {}
            }
            if c != b'.' && !(c == b'?' && b.get(i + 1) == Some(&b'.')) {
                literal_receiver = false;
            }
            prev = c;
            i += 1;
        }
        out.into_iter()
            .filter(|(name, at)| {
                !locals
                    .iter()
                    .any(|(range, params)| range.contains(at) && params.contains(name.as_str()))
            })
            .map(|(name, _)| name)
            .collect()
    }

    impl Uses {
        fn member(&mut self, name: &str) {
            if self.members.len() < CAP {
                self.members.insert(name.to_string());
            }
        }

        fn expression(&mut self, expr: &str, calls: bool) {
            let mut pipes = BTreeSet::new();
            for name in scan_expression(expr, calls, &mut pipes, 0) {
                self.member(&name);
            }
            for pipe in pipes {
                if self.directives_and_pipes.len() < CAP {
                    self.directives_and_pipes.insert(format!("|{pipe}"));
                }
            }
        }

        fn local(&mut self, name: &str) {
            if !name.is_empty() {
                self.locals.insert(name.to_string());
            }
        }

        /// `expr as name` / `expr; as name`: the alias is a template local.
        fn alias(&mut self, seg: &str) -> String {
            match seg.rsplit_once(" as ") {
                Some((expr, name))
                    if leading_ident(name)
                        .is_some_and(|(n, r)| r.trim().is_empty() && !n.is_empty()) =>
                {
                    self.local(name.trim());
                    expr.to_string()
                }
                _ => seg.to_string(),
            }
        }

        /// Every `{{ ... }}` interpolation in `text`.
        fn interpolations(&mut self, text: &str) {
            let mut rest = text;
            while let Some(open) = rest.find("{{") {
                let after = &rest[open + 2..];
                let Some(close) = crate::angular::delimiter(after, 0, "}}") else {
                    break;
                };
                self.expression(&after[..close], false);
                rest = &after[close + 2..];
            }
        }

        /// Structural-directive microsyntax (`*ngFor="let item of items; trackBy: byId"`,
        /// `*ngIf="user$ | async as user; else loading"`).
        fn microsyntax(&mut self, value: &str) {
            for seg in split_top(value, b';') {
                let seg = seg.trim();
                if let Some(rest) = seg.strip_prefix("let ") {
                    let Some((name, tail)) = leading_ident(rest) else {
                        continue;
                    };
                    self.local(name);
                    if let Some(expr) = tail.trim_start().strip_prefix("of ") {
                        let expr = self.alias(expr);
                        self.expression(&expr, false);
                    }
                    continue;
                }
                if let Some((name, tail)) = leading_ident(seg)
                    && let Some(alias) = tail.trim_start().strip_prefix("as ")
                    && CONTEXT_VARS.contains(&name)
                {
                    self.local(alias.trim());
                    continue;
                }
                let expr = match leading_ident(seg) {
                    Some((_, tail)) if tail.trim_start().starts_with(':') => {
                        tail.trim_start()[1..].to_string()
                    }
                    Some(("else" | "then", tail)) => tail.to_string(),
                    _ => seg.to_string(),
                };
                let expr = self.alias(&expr);
                self.expression(&expr, false);
            }
        }

        /// One start tag: its custom-element name and every Angular attribute.
        pub fn element(&mut self, tag: &str, attrs: &[Attr]) {
            if is_component_tag(tag) && self.selectors.len() < CAP {
                self.selectors.insert(tag.to_string());
            }
            for a in attrs {
                let name = a.name.as_str();
                let value = a.value.as_deref().unwrap_or("");
                let selector = name.trim_matches(['[', ']', '(', ')', '*']);
                if self.directives_and_pipes.len() < CAP
                    && !selector.is_empty()
                    && selector.bytes().all(|byte| is_ident(byte) || byte == b'-')
                {
                    self.directives_and_pipes
                        .insert(format!("[{}]", selector.to_ascii_lowercase()));
                }
                if let Some(r) = name.strip_prefix('#').or_else(|| name.strip_prefix("ref-")) {
                    self.local(r);
                } else if let Some(l) = name.strip_prefix("let-") {
                    self.local(l);
                } else if name.starts_with('(') || name.starts_with("on-") {
                    self.expression(value, true);
                } else if name.starts_with('[')
                    || name.starts_with("bind-")
                    || name.starts_with("bindon-")
                {
                    self.expression(value, false);
                } else if name.starts_with('*') {
                    self.microsyntax(value);
                } else if value.contains("{{") {
                    self.interpolations(value);
                }
            }
        }

        /// Character data: interpolations and the parameters of built-in control-flow blocks.
        pub fn text(&mut self, text: &str) {
            self.interpolations(text);
            let b = text.as_bytes();
            let mut from = 0;
            while let Some(k) = text[from..].find('@').map(|k| k + from) {
                from = k + 1;
                if k > 0 && is_ident(b[k - 1]) {
                    continue;
                }
                let Some((word, rest)) = leading_ident(&text[k + 1..]) else {
                    continue;
                };
                let rest_at = text.len() - rest.len();
                let mut tail = rest.trim_start();
                let word = if word == "else" && tail.starts_with("if") {
                    tail = tail[2..].trim_start();
                    "if"
                } else {
                    word
                };
                if word == "let" {
                    let Some((name, after)) = leading_ident(tail) else {
                        continue;
                    };
                    self.local(name);
                    if let Some(expr) = after.trim_start().strip_prefix('=') {
                        let end = crate::angular::delimiter(expr, 0, ";").unwrap_or(expr.len());
                        self.expression(&expr[..end], false);
                    }
                    continue;
                }
                if !matches!(
                    word,
                    "if" | "for" | "switch" | "case" | "defer" | "placeholder" | "loading"
                ) || !tail.starts_with('(')
                {
                    continue;
                }
                let params_at = rest_at + (rest.len() - tail.len()) + 1;
                let Some(len) = crate::angular::delimiter(&text[params_at..], 0, ")") else {
                    continue;
                };
                let params = &text[params_at..params_at + len];
                from = params_at + len;
                self.block(word, params);
            }
        }

        /// The `( ... )` parameters of control-flow block `@word`.
        fn block(&mut self, word: &str, params: &str) {
            for (n, seg) in split_top(params, b';').into_iter().enumerate() {
                let seg = seg.trim();
                match word {
                    "for" if n == 0 => {
                        if let Some((name, tail)) = leading_ident(seg)
                            && let Some(expr) = tail.trim_start().strip_prefix("of ")
                        {
                            self.local(name);
                            self.expression(expr, false);
                        }
                    }
                    "for" => {
                        if let Some(expr) = seg.strip_prefix("track ") {
                            self.expression(expr, false);
                        } else if let Some(lets) = seg.strip_prefix("let ") {
                            for decl in split_top(lets, b',') {
                                if let Some((name, _)) = leading_ident(decl) {
                                    self.local(name);
                                }
                            }
                        }
                    }
                    "defer" | "placeholder" | "loading" => {
                        let seg = seg
                            .strip_prefix("prefetch ")
                            .or_else(|| seg.strip_prefix("hydrate "))
                            .unwrap_or(seg)
                            .trim_start();
                        if let Some(expr) = seg.strip_prefix("when ") {
                            self.expression(expr, false);
                        }
                    }
                    _ if n == 0 => self.expression(seg, false),
                    _ => {
                        if let Some(name) = seg.strip_prefix("as ") {
                            self.local(name.trim());
                        }
                    }
                }
            }
        }

        /// `(members, selectors)` with every template local removed from the members.
        pub fn finish(mut self) -> (BTreeSet<String>, BTreeSet<String>) {
            self.members.retain(|m| !self.locals.contains(m));
            (self.members, self.selectors)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn names(expr: &str, calls: bool) -> Vec<String> {
            expression_names(expr, calls).into_iter().collect()
        }

        #[test]
        fn expression_roots_skip_paths_keys_pipes_and_context() {
            assert_eq!(names("onSave($event)", true), ["onSave"]);
            assert_eq!(names("ctrl.onSave($event)", true), ["ctrl", "onSave"]);
            assert_eq!(names("ctrl.onSave($event)", false), ["ctrl"]);
            assert_eq!(
                names("isSaving || !selectedAsset", false),
                ["isSaving", "selectedAsset"]
            );
            assert_eq!(
                names("total() | currency:'USD':code | async", false),
                ["code", "total"]
            );
            assert_eq!(
                names("{active: isActive, 'b': y}", false),
                ["isActive", "y"]
            );
            assert_eq!(
                names("this.items.length > 0 ? a : b", false),
                ["a", "b", "items"]
            );
            assert_eq!(names("user?.name ?? 'x' + 2.5e3", false), ["user"]);
            assert_eq!(names("open = !open; log('it')", true), ["log", "open"]);
            assert_eq!(names("$any(x).y", false), ["x"]);
            assert!(names("true && null", false).is_empty());
        }

        #[test]
        fn component_tags() {
            assert!(is_component_tag("app-asset-card") && is_component_tag("ss-header"));
            for t in [
                "div",
                "ng-container",
                "ng-template",
                "ng-content",
                "font-face",
                "-x",
            ] {
                assert!(!is_component_tag(t), "{t}");
            }
        }

        #[test]
        fn control_flow_microsyntax_and_locals() {
            let mut u = Uses::default();
            u.text("@if (isLoading(); as l) { x } @else if (error) { y } @for (a of assets(); track a.id; let i = $index, e = $even) { {{ a.name }} {{ i }} {{ total }} } @switch (mode) { @case (Mode.Grid) {} } @defer (on viewport; prefetch when ready) {} @let n = count() + 1; {{ n }} mail@x.y @if is text");
            u.microsyntax("let item of items | slice:0:limit; trackBy: byId; index as idx");
            u.microsyntax("user$ | async as user; else loading");
            u.local("loading");
            let (m, _) = u.finish();
            assert_eq!(
                m.into_iter().collect::<Vec<_>>(),
                [
                    "Mode",
                    "assets",
                    "byId",
                    "count",
                    "error",
                    "isLoading",
                    "items",
                    "limit",
                    "mode",
                    "ready",
                    "total",
                    "user$"
                ]
            );
        }
    }
}

fn is_heading(name: &str) -> bool {
    matches!(name, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_contract_refs_and_doc() {
        let body = "<section id=\"hero\" class=\"big {{ $x }} hero\">\n  <h2>Welcome <b>home</b></h2>\n  <template id=\"row\"><tr></tr></template>\n  <form name=\"login\" action=\"/login\" method=\"POST\"><label for=\"user\">U</label><input id=\"user\"></form>\n  <a href=\"#top\">top</a> <a href=\"docs/a.html?x=1#s\">a</a> <a href=\"https://x.y/\">x</a>\n  <img srcset=\"a.png 1x, b.png 2x\" src=\"/img/c.png\">\n</section>\n";
        let f = Facts::of(body, Dialect::Html);
        let ids: Vec<&str> = f.ids.iter().map(|(i, _)| i.as_str()).collect();
        assert_eq!(ids, ["hero", "row", "user"]);
        assert!(f.surface.contains("template #row"));
        assert!(f.surface.contains("form login action=/login method=post"));
        let refs: Vec<&str> = f.id_refs.iter().map(|(i, _, _)| i.as_str()).collect();
        assert_eq!(refs, ["user", "top"]);
        assert_eq!(
            f.urls.iter().map(String::as_str).collect::<Vec<_>>(),
            ["/img/c.png", "/login", "a.png", "b.png", "docs/a.html"]
        );
        assert!(f.classes.contains("big") && f.classes.contains("hero") && f.classes.len() == 2);
        assert_eq!(f.doc, "Welcome home");
        assert_eq!(
            f.contract_surface("element", "section").lines().next(),
            Some("element section")
        );
    }

    #[test]
    fn svg_defs_symbols_and_paint_refs() {
        let body = "<defs><linearGradient id=\"g\"/><clipPath id=\"c\"></clipPath></defs><symbol id=\"s\"/><use href=\"#s\"/><rect fill=\"url(#g)\" style=\"clip-path: url('#c')\"/><style>.a{fill:url(#g)}</style>";
        let f = Facts::of(body, Dialect::Svg);
        assert!(f.surface.contains("svg-def #g") && f.surface.contains("svg-def #c"));
        assert!(f.surface.contains("svg-symbol #s") && !f.surface.contains("svg-def #s"));
        let strict: Vec<&str> = f
            .id_refs
            .iter()
            .filter(|r| r.2)
            .map(|r| r.0.as_str())
            .collect();
        assert_eq!(strict, ["s", "g", "c", "g"]);
    }

    #[test]
    fn blade_views_sections_props_and_routes() {
        let body = "@extends('layouts.app')\n@section('content')\n<x-alert type=\"info\"/><x-slot:title>T</x-slot:title><x-forms.input name=\"q\"/>\n@include('partials.nav', ['a' => 1])\n<a href=\"{{ route('home') }}\">h</a><link href=\"{{ asset('css/app.css') }}\">\n@vite(['resources/js/app.js'])\n@yield('sub')\n@stack('scripts')\n@push('scripts') x @endpush\n@props(['type' => 'info', 'message'])\n@endsection\n";
        let f = Facts::of(body, Dialect::Blade);
        let views: Vec<String> = f.views.iter().map(|(k, v)| format!("{k}:{v}")).collect();
        assert_eq!(
            views,
            [
                "component:alert",
                "component:forms.input",
                "extends:layouts.app",
                "include:partials.nav"
            ]
        );
        assert!(f.routes.contains("home"));
        assert!(f.urls.contains("css/app.css") && f.urls.contains("resources/js/app.js"));
        for line in [
            "blade-extends layouts.app",
            "blade-section content",
            "blade-slot title",
            "blade-yield sub",
            "blade-stack scripts",
            "blade-push scripts",
            "blade-props message, type",
        ] {
            assert!(f.surface.contains(line), "{line}: {:?}", f.surface);
        }
        assert!(f.fills.contains(&("section".into(), "content".into())));
        assert!(
            f.slots_exposed
                .contains(&("stack".into(), "scripts".into()))
        );
        assert_eq!(f.doc, "@extends('layouts.app')");
        let head = Facts::of("<head><title> My  Page </title></head>", Dialect::Html);
        assert_eq!(head.doc, "My Page");
    }

    #[test]
    fn angular_extraction_never_panics_on_any_prefix() {
        let s = "<ss-x [a]=\"b['é']\" (c)=\"d.e(`ü`)\" *ngFor=\"let i of xs; trackBy: f; index as j\" #r>{{ i<2 | p:'ü' }}</ss-x>\n@if (a(); as v) { <app-é [x]=\"v\" /> } @else if (b) {} @for (y of ys(); track y.id; let k = $index) {} @switch (m) { @case ('é') {} } @defer (when ok) {} @let n = 'ü'; {{ n ";
        for (cut, _) in s.char_indices() {
            let f = Facts::of(&s[..cut], Dialect::Html);
            assert!(f.ng_members.len() <= angular::CAP && f.ng_selectors.len() <= angular::CAP);
        }
        let all = Facts::of(s, Dialect::Html);
        assert!(all.ng_members.contains("xs") && all.ng_members.contains("ys"));
        assert!(!all.ng_members.contains("i") && !all.ng_members.contains("v"));
    }

    #[test]
    fn angular_bindings_and_child_components() {
        let body = "<section class=\"assets\">\n  <ss-header [title]=\"pageTitle\" (logout)=\"auth.logout()\"></ss-header>\n  <input #searchInput [(ngModel)]=\"query\" (keyup.enter)=\"search(searchInput.value)\" [disabled]=\"isSaving\">\n  <button type=\"button\" (click)=\"onSave($event)\" [class.active]=\"isActive\" title=\"{{ saveLabel }}\">Save</button>\n  <div *ngIf=\"show; else empty\">{{ total() | number }}</div>\n  <ng-template #empty><p>None</p></ng-template>\n  <app-asset-card *ngFor=\"let item of items; trackBy: trackById\" [asset]=\"item\" (selected)=\"select(item)\"></app-asset-card>\n  <ng-container *ngTemplateOutlet=\"tpl\"></ng-container>\n</section>\n";
        let f = Facts::of(body, Dialect::Html);
        assert_eq!(
            f.ng_members.iter().map(String::as_str).collect::<Vec<_>>(),
            [
                "auth",
                "isActive",
                "isSaving",
                "items",
                "logout",
                "onSave",
                "pageTitle",
                "query",
                "saveLabel",
                "search",
                "select",
                "show",
                "total",
                "tpl",
                "trackById"
            ]
        );
        assert_eq!(
            f.ng_selectors
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["app-asset-card", "ss-header"]
        );
        let flow = Facts::of(
            "@if (isLoading()) {\n  <app-spinner />\n} @else {\n  <app-asset-list [assets]=\"assets()\" />\n}\n",
            Dialect::Html,
        );
        assert_eq!(
            flow.ng_members
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["assets", "isLoading"]
        );
        assert!(
            flow.ng_selectors.contains("app-spinner")
                && flow.ng_selectors.contains("app-asset-list")
        );
        // Blade and SVG never produce Angular references.
        let blade = Facts::of(
            "<x-alert :type=\"$t\"/><my-el>{{ $x }}</my-el>",
            Dialect::Blade,
        );
        assert!(blade.ng_members.is_empty() && blade.ng_selectors.is_empty());
    }
}

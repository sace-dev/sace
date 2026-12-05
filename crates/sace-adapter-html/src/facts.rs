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
pub mod angular;

fn is_heading(name: &str) -> bool {
    matches!(name, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
}

#[cfg(test)]
mod tests;

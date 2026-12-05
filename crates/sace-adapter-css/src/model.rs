//! Facts of ONE top-level stylesheet item, re-derived from its body alone: kind, display name,
//! contract surface, doc comment, the names it defines (its public face) and the names / files
//! it uses (resolved into dependency edges by `crate::resolve`).

use crate::scan::{self, Dialect, Node, clip, split};
use std::collections::{BTreeMap, BTreeSet};

/// Maximum characters of a display name (long selector lists are clipped with `…`).
const MAX_DISPLAY: usize = 120;

/// Maximum resolved selectors per nesting level (`&` cross products stay bounded).
const MAX_SELECTORS: usize = 64;

/// Category of a stylesheet name; also the first word of its contract-surface line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Cat {
    CustomProperty,
    Class,
    Id,
    Placeholder,
    Keyframes,
    Layer,
    FontFamily,
    Mixin,
    Function,
    Variable,
    LessMixin,
}

impl Cat {
    const ALL: [Self; 11] = [
        Self::CustomProperty,
        Self::Class,
        Self::Id,
        Self::Placeholder,
        Self::Keyframes,
        Self::Layer,
        Self::FontFamily,
        Self::Mixin,
        Self::Function,
        Self::Variable,
        Self::LessMixin,
    ];

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::CustomProperty => "custom-property",
            Self::Class => "class",
            Self::Id => "id",
            Self::Placeholder => "placeholder",
            Self::Keyframes => "keyframes",
            Self::Layer => "layer",
            Self::FontFamily => "font-family",
            Self::Mixin => "mixin",
            Self::Function => "function",
            Self::Variable => "variable",
            Self::LessMixin => "less-mixin",
        }
    }

    pub(crate) fn parse(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_str() == word)
    }
}

/// An `@use` / `@forward` / `@import` target of an item.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Import {
    pub(crate) target: String,
    /// Explicit `as <ns>` / `as *` of an `@use`.
    pub(crate) alias: Option<String>,
}

/// Everything derived from one item body.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct Facts {
    pub(crate) kind: String,
    pub(crate) display: String,
    pub(crate) surface: String,
    pub(crate) doc: String,
    pub(crate) defines: BTreeSet<(Cat, String)>,
    pub(crate) uses: BTreeSet<(Cat, String)>,
    pub(crate) imports: BTreeSet<Import>,
    pub(crate) compositions: BTreeSet<(String, Option<String>)>,
}

impl Facts {
    /// Facts of `body` (expected to hold one item; extra items are ignored here and rejected by
    /// validation).
    pub(crate) fn of(body: &str, d: Dialect) -> Self {
        let sp = split(body, d);
        let Some(item) = sp.items.first() else {
            return Self::comment(body, d);
        };
        let Some(first) = item.nodes.first() else {
            return Self::comment(body, d);
        };
        let (kind, display) = classify(first, d);
        let mut w = Walker {
            d,
            defines: BTreeSet::new(),
            uses: BTreeSet::new(),
            imports: BTreeSet::new(),
            compositions: BTreeSet::new(),
            locals: BTreeSet::new(),
            signatures: BTreeMap::new(),
        };
        w.walk(&item.nodes, &[], Ctx::top());
        for def in &w.defines {
            w.uses.remove(def);
        }
        let display = if kind == "font-face" {
            w.defines
                .iter()
                .find(|(c, _)| *c == Cat::FontFamily)
                .map_or(display.clone(), |(_, f)| format!("@font-face {f}"))
        } else {
            display
        };
        let mut lines: BTreeSet<String> = BTreeSet::new();
        lines.insert(format!("= {display}"));
        for (cat, name) in &w.defines {
            let shown = w.signatures.get(&(*cat, name.clone())).unwrap_or(name);
            lines.insert(format!("{} {shown}", cat.as_str()));
        }
        for imp in &w.imports {
            match &imp.alias {
                Some(a) => lines.insert(format!("import {} as {a}", imp.target)),
                None => lines.insert(format!("import {}", imp.target)),
            };
        }
        Self {
            kind,
            display,
            surface: lines.into_iter().collect::<Vec<_>>().join("\n"),
            doc: comments_text(scan_slice(body, item.start, item.head), d),
            defines: w.defines,
            uses: w.uses,
            imports: w.imports,
            compositions: w.compositions,
        }
    }

    fn comment(body: &str, d: Dialect) -> Self {
        Self {
            kind: "comment".into(),
            display: "comment".into(),
            surface: "= comment".into(),
            doc: comments_text(body, d),
            ..Self::default()
        }
    }
}

fn scan_slice(s: &str, a: usize, b: usize) -> &str {
    s.get(a..b).unwrap_or_default()
}

/// Cleaned text of every comment in `s` (markers and leading `*` stripped, whitespace collapsed).
#[expect(
    clippy::many_single_char_names,
    reason = "byte-level lexer loop: b = bytes, i / j = cursors, c = current byte, d = dialect"
)]
pub(crate) fn comments_text(s: &str, d: Dialect) -> String {
    let mut words: Vec<&str> = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let line = d.line_comments() && b.get(i..i + 2) == Some(b"//".as_slice());
        let block = b.get(i..i + 2) == Some(b"/*".as_slice());
        if !line && !block {
            if matches!(b[i], b'"' | b'\'') {
                let q = b[i];
                i += 1;
                while i < b.len() && b[i] != q && b[i] != b'\n' {
                    i += 1;
                }
            }
            i += 1;
            continue;
        }
        let end = if line {
            s.get(i..)
                .and_then(|r| r.find('\n'))
                .map_or(s.len(), |p| p + i)
        } else {
            s.get(i + 2..)
                .and_then(|r| r.find("*/"))
                .map_or(s.len(), |p| p + i + 4)
        };
        let inner = s.get(i + 2..end).unwrap_or_default();
        let inner = inner.strip_suffix("*/").unwrap_or(inner);
        for l in inner.lines() {
            let l = l.trim().trim_start_matches(['*', '/', '!']).trim();
            words.extend(l.split_whitespace());
        }
        i = end.max(i + 1);
    }
    words.join(" ")
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || c == '-' || c == '\\' || !c.is_ascii()
}

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-' || !c.is_ascii()
}

/// Identifier at the start of `s` (with CSS escapes kept verbatim); empty when none.
fn ident(s: &str) -> &str {
    let mut end = 0;
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c == '\\' {
            end = chars.next().map_or(i + 1, |(j, e)| j + e.len_utf8());
            continue;
        }
        if !is_ident_char(c) {
            break;
        }
        end = i + c.len_utf8();
    }
    s.get(..end).unwrap_or_default()
}

/// Sass treats `-` and `_` as the same character in variable, mixin and function names.
fn sass_name(s: &str) -> String {
    s.replace('_', "-")
}

/// Lowercased at-keyword of a prelude starting with `@` (`media`, `-webkit-keyframes`).
pub(crate) fn at_name(p: &str) -> String {
    ident(p.get(1..).unwrap_or_default()).to_ascii_lowercase()
}

/// At-keyword without a vendor prefix (`-webkit-keyframes` -> `keyframes`).
fn unprefixed(at: &str) -> &str {
    for prefix in ["-webkit-", "-moz-", "-ms-", "-o-"] {
        if let Some(rest) = at.strip_prefix(prefix) {
            return rest;
        }
    }
    at
}

fn after_at(p: &str) -> &str {
    let name_len = ident(p.get(1..).unwrap_or_default()).len();
    p.get(1 + name_len..).unwrap_or_default().trim()
}

/// Less `@name:` variable (or detached ruleset) declaration.
fn less_var(p: &str) -> Option<String> {
    let name = ident(p.get(1..)?);
    let rest = p.get(1 + name.len()..)?.trim_start();
    (!name.is_empty() && rest.starts_with(':')).then(|| format!("@{name}"))
}

/// Less `.name(...)` / `#name(...)` mixin definition prelude: `.name` when it is one.
fn less_mixin_def(p: &str) -> Option<String> {
    let sigil = p.chars().next().filter(|c| *c == '.' || *c == '#')?;
    let name = ident(p.get(1..)?);
    let rest = p.get(1 + name.len()..)?.trim_start();
    (!name.is_empty() && rest.starts_with('(')).then(|| format!("{sigil}{name}"))
}

const KNOWN_AT: &[&str] = &[
    "media",
    "supports",
    "container",
    "layer",
    "keyframes",
    "font-face",
    "property",
    "page",
    "counter-style",
    "font-feature-values",
    "font-palette-values",
    "namespace",
    "charset",
    "import",
    "use",
    "forward",
    "mixin",
    "function",
    "include",
    "extend",
    "if",
    "else",
    "each",
    "for",
    "while",
    "scope",
    "starting-style",
    "view-transition",
    "at-root",
    "document",
    "viewport",
    "plugin",
];

/// `(kind, display)` of an item from its first node.
pub(crate) fn classify(node: &Node, d: Dialect) -> (String, String) {
    let p = node.prelude.as_str();
    let block = node.children.is_some();
    if d == Dialect::Sass {
        if let Some(rest) = p.strip_prefix('=') {
            return (
                "mixin".into(),
                format!("@mixin {}", ident(rest.trim_start())),
            );
        }
        if let Some(rest) = p.strip_prefix('+') {
            return (
                "include".into(),
                format!("@include {}", ident(rest.trim_start())),
            );
        }
    }
    if p.starts_with('@') {
        if d == Dialect::Less
            && let Some(v) = less_var(p)
        {
            return ("variable".into(), v);
        }
        let at = at_name(p);
        let base = unprefixed(&at);
        let arg = after_at(p);
        return match base {
            "keyframes" => (base.into(), format!("@{at} {}", ident(arg))),
            "mixin" | "function" | "include" => {
                let name = arg.split(['(', ' ', ';']).next().unwrap_or_default();
                (base.into(), format!("@{base} {name}"))
            }
            _ if KNOWN_AT.contains(&base) => (base.into(), clip(p, MAX_DISPLAY)),
            _ => ("at-rule".into(), clip(p, MAX_DISPLAY)),
        };
    }
    if let Some(rest) = p.strip_prefix('$') {
        return ("variable".into(), format!("${}", ident(rest)));
    }
    if p.starts_with("--") && !block {
        return ("custom-property".into(), ident(p).to_string());
    }
    if d == Dialect::Less {
        if block && let Some(m) = less_mixin_def(p) {
            return ("mixin".into(), format!("{m}()"));
        }
        if !block && (p.starts_with('.') || p.starts_with('#')) {
            return ("include".into(), clip(p, MAX_DISPLAY));
        }
    }
    if block {
        ("rule".into(), clip(p, MAX_DISPLAY))
    } else {
        ("declaration".into(), clip(p, MAX_DISPLAY))
    }
}

/// Split `s` at top-level commas (outside strings, brackets and interpolations).
pub(crate) fn split_commas(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut start = 0;
    let mut prev = ' ';
    for (i, c) in s.char_indices() {
        if let Some(q) = quote {
            if c == q && prev != '\\' {
                quote = None;
            }
        } else {
            match c {
                '"' | '\'' => quote = Some(c),
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => {
                    out.push(s.get(start..i).unwrap_or_default().trim());
                    start = i + 1;
                }
                _ => {}
            }
        }
        prev = c;
    }
    out.push(s.get(start..).unwrap_or_default().trim());
    out.retain(|p| !p.is_empty());
    out
}

/// Class / id / placeholder names a (resolved) selector defines; interpolated names are skipped.
pub(crate) fn selector_names(sel: &str, out: &mut BTreeSet<(Cat, String)>) {
    let mut chars = sel.char_indices().peekable();
    let mut bracket = 0usize;
    while let Some((i, c)) = chars.next() {
        match c {
            '"' | '\'' => {
                for (_, e) in chars.by_ref() {
                    if e == c {
                        break;
                    }
                }
            }
            '[' => bracket += 1,
            ']' => bracket = bracket.saturating_sub(1),
            '.' | '#' | '%' if bracket == 0 => {
                let rest = sel.get(i + 1..).unwrap_or_default();
                if rest.chars().next().is_some_and(is_ident_start) && !rest.starts_with('{') {
                    let name = ident(rest);
                    let dynamic = rest.get(name.len()..).is_some_and(|r| r.starts_with("#{"));
                    if !name.is_empty() && !dynamic && !name.starts_with("--") {
                        let cat = match c {
                            '.' => Cat::Class,
                            '#' => Cat::Id,
                            _ => Cat::Placeholder,
                        };
                        out.insert((cat, format!("{c}{name}")));
                    }
                }
            }
            _ => {}
        }
    }
}

/// Selectors of a nested prelude resolved against its parents (`&` substituted, descendant
/// combination otherwise), bounded by [`MAX_SELECTORS`].
fn resolve_selectors(p: &str, parents: &[String]) -> Vec<String> {
    /// Longest resolved selector kept: `&&` nesting doubles the length per level, so hostile
    /// input would otherwise grow exponentially.
    const MAX_SELECTOR_LEN: usize = 4096;
    let parts = split_commas(p);
    if parents.is_empty() {
        return parts.into_iter().map(str::to_string).collect();
    }
    let mut out = Vec::new();
    'outer: for part in parts {
        for parent in parents {
            let amps = part.matches('&').count();
            if part.len() + amps.max(1).saturating_mul(parent.len() + 1) > MAX_SELECTOR_LEN {
                continue;
            }
            let s = if part.contains('&') {
                part.replace('&', parent)
            } else {
                format!("{parent} {part}")
            };
            out.push(s);
            if out.len() >= MAX_SELECTORS {
                break 'outer;
            }
        }
    }
    out
}

const BUILTIN_FUNCTIONS: &[&str] = &[
    "url",
    "var",
    "calc",
    "min",
    "max",
    "clamp",
    "rgb",
    "rgba",
    "hsl",
    "hsla",
    "hwb",
    "lab",
    "lch",
    "oklab",
    "oklch",
    "color",
    "env",
    "attr",
    "if",
    "not",
    "is",
    "where",
    "has",
    "nth-child",
    "nth-of-type",
    "linear-gradient",
    "radial-gradient",
    "conic-gradient",
    "repeat",
    "minmax",
    "translate",
    "translatex",
    "translatey",
    "rotate",
    "scale",
    "matrix",
    "format",
    "local",
    "selector",
    "counter",
    "counters",
    "cubic-bezier",
    "steps",
    "blur",
    "drop-shadow",
    "fit-content",
];

/// Traversal context.
#[derive(Debug, Clone, Copy)]
struct Ctx {
    /// Directly inside the item (top-level statements define exported names).
    top: bool,
    /// Children of `@keyframes`: `from` / `to` / `%` selectors, not class selectors.
    keyframes: bool,
    /// Inside `@mixin` / `@function` / a Less mixin: selectors there are templates.
    template: bool,
}

impl Ctx {
    fn top() -> Self {
        Self {
            top: true,
            keyframes: false,
            template: false,
        }
    }

    fn nested(self) -> Self {
        Self { top: false, ..self }
    }
}

struct Walker {
    d: Dialect,
    defines: BTreeSet<(Cat, String)>,
    uses: BTreeSet<(Cat, String)>,
    imports: BTreeSet<Import>,
    compositions: BTreeSet<(String, Option<String>)>,
    /// Block-local variables (`$x:` in a block, mixin / function / loop parameters).
    locals: BTreeSet<String>,
    signatures: BTreeMap<(Cat, String), String>,
}

impl Walker {
    fn var_name(&self, raw: &str) -> String {
        if self.d.is_sassy() {
            sass_name(raw)
        } else {
            raw.to_string()
        }
    }

    fn walk(&mut self, nodes: &[Node], parents: &[String], ctx: Ctx) {
        for node in nodes {
            match &node.children {
                Some(children) => self.block(&node.prelude, children, parents, ctx),
                None => self.statement(&node.prelude, ctx),
            }
        }
    }

    fn params(&mut self, sig: &str) {
        let Some(open) = sig.find('(') else {
            return;
        };
        let inner = sig.get(open + 1..).unwrap_or_default();
        let inner = inner.rsplit_once(')').map_or(inner, |(a, _)| a);
        for param in inner.split([',', ';']) {
            let param = param.trim();
            let Some(sigil) = param.chars().next().filter(|c| *c == '$' || *c == '@') else {
                continue;
            };
            let name = ident(param.get(1..).unwrap_or_default());
            if !name.is_empty() {
                let local = self.var_name(&format!("{sigil}{name}"));
                self.locals.insert(local);
            }
            if let Some((_, default)) = param.split_once(':') {
                self.value_uses(default);
            }
        }
    }

    fn define_callable(&mut self, cat: Cat, sig: &str, ctx: Ctx) {
        let name = sig.split(['(', ' ']).next().unwrap_or_default().trim();
        if name.is_empty() {
            return;
        }
        let name = if cat == Cat::LessMixin {
            name.to_string()
        } else {
            sass_name(name)
        };
        if ctx.top {
            let shown = match sig.find('(') {
                Some(open) => format!("{name}{}", sig.get(open..).unwrap_or_default()),
                None => name.clone(),
            };
            self.signatures.insert((cat, name.clone()), shown);
            self.defines.insert((cat, name));
        }
        self.params(sig);
    }

    fn block(&mut self, p: &str, children: &[Node], parents: &[String], ctx: Ctx) {
        let sass_def = (self.d == Dialect::Sass)
            .then(|| p.strip_prefix('='))
            .flatten();
        let sass_inc = (self.d == Dialect::Sass)
            .then(|| p.strip_prefix('+'))
            .flatten();
        if let Some(sig) = sass_def {
            self.define_callable(Cat::Mixin, sig.trim(), ctx);
            let inner = Ctx {
                template: true,
                ..ctx.nested()
            };
            return self.walk(children, &[], inner);
        }
        if let Some(call) = sass_inc {
            self.include(call.trim());
            return self.walk(children, parents, ctx.nested());
        }
        if p.starts_with('@') {
            if self.d == Dialect::Less
                && let Some(v) = less_var(p)
            {
                if ctx.top {
                    self.defines.insert((Cat::Variable, v));
                }
                return self.walk(children, parents, ctx.nested());
            }
            let at = at_name(p);
            let arg = after_at(p).to_string();
            match unprefixed(&at) {
                "keyframes" => {
                    let name = ident(&arg);
                    if !name.is_empty() {
                        self.defines.insert((Cat::Keyframes, name.to_string()));
                    }
                    let inner = Ctx {
                        keyframes: true,
                        ..ctx.nested()
                    };
                    self.walk(children, &[], inner);
                }
                "mixin" | "function" => {
                    let cat = if at == "mixin" {
                        Cat::Mixin
                    } else {
                        Cat::Function
                    };
                    self.define_callable(cat, &arg, ctx);
                    let inner = Ctx {
                        template: true,
                        ..ctx.nested()
                    };
                    self.walk(children, &[], inner);
                }
                "include" => {
                    self.include(&arg);
                    self.walk(children, parents, ctx.nested());
                }
                "font-face" => {
                    for c in children {
                        if let Some((prop, value)) = c.prelude.split_once(':')
                            && prop.trim().eq_ignore_ascii_case("font-family")
                        {
                            let fam = value.trim().trim_matches(['"', '\'']).to_string();
                            if !fam.is_empty() {
                                self.defines.insert((Cat::FontFamily, fam));
                            }
                        }
                    }
                    self.walk(children, parents, ctx.nested());
                }
                "layer" => {
                    self.layers(&arg);
                    self.walk(children, parents, ctx.nested());
                }
                "property" => {
                    let name = ident(&arg);
                    if name.starts_with("--") {
                        self.defines.insert((Cat::CustomProperty, name.to_string()));
                    }
                    self.walk(children, parents, ctx.nested());
                }
                "at-root" => {
                    self.value_uses(&arg);
                    self.walk(children, &[], ctx.nested());
                }
                "each" | "for" => {
                    let head = arg.split(" in ").next().unwrap_or_default();
                    let head = head.split(" from ").next().unwrap_or_default();
                    for v in head.split(',') {
                        let v = v.trim();
                        if let Some(rest) = v.strip_prefix('$') {
                            let local = self.var_name(&format!("${}", ident(rest)));
                            self.locals.insert(local);
                        }
                    }
                    self.value_uses(&arg);
                    self.walk(children, parents, ctx.nested());
                }
                _ => {
                    self.value_uses(&arg);
                    self.walk(children, parents, ctx.nested());
                }
            }
            return;
        }
        if self.d == Dialect::Less
            && let Some(m) = less_mixin_def(p)
        {
            self.define_callable(
                Cat::LessMixin,
                &format!("{m}{}", p.get(m.len()..).unwrap_or_default()),
                ctx,
            );
            let inner = Ctx {
                template: true,
                ..ctx.nested()
            };
            return self.walk(children, &[], inner);
        }
        if ctx.keyframes || p.ends_with(':') {
            self.value_uses(p);
            let inner = Ctx {
                keyframes: false,
                ..ctx.nested()
            };
            return self.walk(children, parents, inner);
        }
        let resolved = resolve_selectors(p, parents);
        if !ctx.template {
            for sel in &resolved {
                selector_names(sel, &mut self.defines);
            }
        }
        self.interpolation_uses(p);
        self.walk(children, &resolved, ctx.nested());
    }

    fn layers(&mut self, arg: &str) {
        for name in arg.split(',') {
            let name = name.trim();
            if !name.is_empty() && !name.contains(['(', ' ']) {
                self.defines.insert((Cat::Layer, name.to_string()));
            }
        }
    }

    fn include(&mut self, call: &str) {
        let name = call
            .split(['(', ' ', ';'])
            .next()
            .unwrap_or_default()
            .trim();
        if !name.is_empty() {
            let name = name.split_once('.').map_or_else(
                || sass_name(name),
                |(namespace, member)| format!("{namespace}.{}", sass_name(member)),
            );
            self.uses.insert((Cat::Mixin, name));
        }
        if let Some(open) = call.find('(') {
            self.value_uses(call.get(open..).unwrap_or_default());
        }
    }

    fn statement(&mut self, p: &str, ctx: Ctx) {
        if self.d == Dialect::Sass {
            if let Some(call) = p.strip_prefix('+') {
                return self.include(call.trim());
            }
            if let Some(sig) = p.strip_prefix('=') {
                return self.define_callable(Cat::Mixin, sig.trim(), ctx);
            }
        }
        if p.starts_with('@') {
            if self.d == Dialect::Less
                && let Some(v) = less_var(p)
            {
                if ctx.top {
                    self.defines.insert((Cat::Variable, v));
                } else {
                    self.locals.insert(v);
                }
                let value = p.split_once(':').map_or("", |(_, v)| v);
                return self.value_uses(value);
            }
            let at = at_name(p);
            let arg = after_at(p).to_string();
            match at.as_str() {
                "include" => self.include(&arg),
                "extend" => {
                    let target = arg.trim_end_matches("!optional").trim();
                    let mut names = BTreeSet::new();
                    selector_names(target, &mut names);
                    self.uses.extend(names);
                }
                "use" | "forward" => {
                    if let Some(target) = strings(&arg).into_iter().next() {
                        let alias = arg.split_once(" as ").map(|(_, a)| {
                            a.split_whitespace().next().unwrap_or_default().to_string()
                        });
                        self.import(&target, alias);
                    }
                    if let Some((_, with)) = arg.split_once(" with ") {
                        self.value_uses(with);
                    }
                }
                "import" => {
                    for target in strings(&arg) {
                        self.import(&target, None);
                    }
                }
                "layer" => self.layers(&arg),
                _ => self.value_uses(&arg),
            }
            return;
        }
        if let Some(rest) = p.strip_prefix('$') {
            let name = self.var_name(&format!("${}", ident(rest)));
            let global = p.contains("!global");
            if ctx.top || global {
                self.defines.insert((Cat::Variable, name));
            } else {
                self.locals.insert(name);
            }
            let value = p.split_once(':').map_or("", |(_, v)| v);
            return self.value_uses(value);
        }
        if self.d == Dialect::Less && (p.starts_with('.') || p.starts_with('#')) && !p.contains(':')
        {
            let call = p.split('(').next().unwrap_or_default();
            let last = call
                .rsplit(|c: char| c == '>' || c.is_whitespace())
                .find(|s| !s.is_empty())
                .unwrap_or_default();
            let name = last
                .rfind('.')
                .map_or(last, |dot| last.get(dot..).unwrap_or(last));
            if !name.is_empty() {
                self.uses.insert((Cat::LessMixin, name.to_string()));
            }
            if let Some(open) = p.find('(') {
                self.value_uses(p.get(open..).unwrap_or_default());
            }
            return;
        }
        if self.d == Dialect::Less
            && let Some((_, arg)) = p.split_once(":extend(")
        {
            let mut names = BTreeSet::new();
            selector_names(arg.trim_end_matches(')'), &mut names);
            self.uses.extend(names);
            return;
        }
        let Some((prop, value)) = p.split_once(':') else {
            return self.value_uses(p);
        };
        let prop = prop.trim();
        if prop.starts_with("--") {
            self.defines
                .insert((Cat::CustomProperty, ident(prop).to_string()));
        }
        let lower = prop.to_ascii_lowercase();
        if lower == "composes" {
            return self.compose(value);
        }
        if unprefixed(&lower) == "animation" || unprefixed(&lower) == "animation-name" {
            for token in value.split([' ', ',', '\t']) {
                let t = token.trim();
                if t.chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                    && ident(t) == t
                {
                    self.uses.insert((Cat::Keyframes, t.to_string()));
                }
            }
        }
        if lower == "font-family" {
            for fam in split_commas(value) {
                let fam = fam
                    .trim_end_matches("!important")
                    .trim()
                    .trim_matches(['"', '\'']);
                if !fam.is_empty() {
                    self.uses.insert((Cat::FontFamily, fam.to_string()));
                }
            }
        }
        self.interpolation_uses(prop);
        self.value_uses(value);
    }

    fn compose(&mut self, value: &str) {
        let mut rest = value.trim();
        let mut names = Vec::new();
        let mut target = None;
        while !rest.is_empty() {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let word = &rest[..end];
            rest = rest[end..].trim_start();
            if word == "from" && rest == "global" {
                return;
            }
            if word == "from" && rest.starts_with(['"', '\'']) {
                let Some(source) = strings(rest).into_iter().next() else {
                    return;
                };
                target = Some(source);
                break;
            }
            if ident(word) != word {
                return;
            }
            names.push(format!(".{word}"));
        }
        self.compositions
            .extend(names.into_iter().map(|name| (name, target.clone())));
    }

    fn import(&mut self, target: &str, alias: Option<String>) {
        let t = target.trim();
        if t.is_empty() {
            return;
        }
        self.imports.insert(Import {
            target: t.to_string(),
            alias,
        });
    }

    /// Variable uses inside `#{...}` (SCSS) / `@{...}` (Less) interpolations of a selector.
    fn interpolation_uses(&mut self, s: &str) {
        let mut rest = s;
        while let Some(pos) = rest.find("#{").or_else(|| rest.find("@{")) {
            let after = rest.get(pos + 2..).unwrap_or_default();
            let end = after.find('}').unwrap_or(after.len());
            let inner = after.get(..end).unwrap_or_default();
            if rest.get(pos..pos + 1) == Some("@") {
                let name = ident(inner);
                if !name.is_empty() {
                    self.use_var(&format!("@{name}"));
                }
            } else {
                self.value_uses(inner);
            }
            rest = after.get(end..).unwrap_or_default();
        }
    }

    fn use_var(&mut self, name: &str) {
        if let Some((namespace, member)) = name.split_once('.') {
            self.uses.insert((
                Cat::Variable,
                format!("{namespace}.{}", self.var_name(member)),
            ));
        } else {
            let name = self.var_name(name);
            if !self.locals.contains(&name) {
                self.uses.insert((Cat::Variable, name));
            }
        }
    }

    /// `var(--x)`, `$x` / `ns.$x`, Less `@x`, and `fn(` / `ns.fn(` call candidates in a value.
    fn value_uses(&mut self, v: &str) {
        self.value_uses_at(v, 0);
    }

    /// [`Self::value_uses`] at string-interpolation nesting `depth` (bounded: no stack overflow
    /// on hostile `"#{"#{...` input).
    #[expect(
        clippy::many_single_char_names,
        reason = "byte-level lexer loop: b = bytes, i / j = cursors, c = current byte, d = dialect"
    )]
    fn value_uses_at(&mut self, v: &str, depth: u8) {
        const MAX_INTERPOLATION_DEPTH: u8 = 4;
        let b = v.as_bytes();
        let mut i = 0;
        while i < b.len() {
            let c = b[i];
            if c == b'"' || c == b'\'' {
                let mut j = i + 1;
                while j < b.len() && b[j] != c {
                    if b[j] == b'#' && b.get(j + 1) == Some(&b'{') {
                        let end = v
                            .get(j..)
                            .and_then(|r| r.find('}'))
                            .map_or(b.len(), |p| p + j);
                        if depth < MAX_INTERPOLATION_DEPTH {
                            self.value_uses_at(v.get(j + 2..end).unwrap_or_default(), depth + 1);
                        }
                        j = end;
                    }
                    j += if b.get(j) == Some(&b'\\') { 2 } else { 1 };
                }
                i = j + 1;
                continue;
            }
            let prev_ident = i > 0 && is_ident_char(char::from(b[i - 1]));
            let rest = v.get(i..).unwrap_or_default();
            if c == b'$' && self.d != Dialect::Less && self.d != Dialect::Css {
                let name = ident(rest.get(1..).unwrap_or_default());
                if !name.is_empty() {
                    let ns = namespace_before(v, i);
                    self.use_var(&format!("{ns}${name}"));
                }
                i += 1 + name.len();
                continue;
            }
            if c == b'@' && self.d == Dialect::Less {
                let tail = rest.get(1..).unwrap_or_default().trim_start_matches('@');
                let name = ident(tail.trim_start_matches('{'));
                if !name.is_empty() {
                    self.use_var(&format!("@{name}"));
                }
                i += 1 + name.len().max(1);
                continue;
            }
            if !prev_ident && rest.chars().next().is_some_and(is_ident_start) {
                let name = ident(rest);
                let after = rest.get(name.len()..).unwrap_or_default();
                let lower = name.to_ascii_lowercase();
                if after.starts_with('(') {
                    let ns = namespace_before(v, i);
                    if lower == "var" && ns.is_empty() {
                        let arg = after.get(1..).unwrap_or_default().trim_start();
                        if arg.starts_with("--") {
                            self.uses
                                .insert((Cat::CustomProperty, ident(arg).to_string()));
                        }
                    } else if self.d.is_sassy()
                        && (!ns.is_empty() || !BUILTIN_FUNCTIONS.contains(&lower.as_str()))
                    {
                        self.uses
                            .insert((Cat::Function, format!("{ns}{}", sass_name(name))));
                    }
                }
                i += name.len().max(1);
                continue;
            }
            i += 1;
        }
    }
}

/// `ns.` when `v[..i]` ends with a Sass module namespace (`math.`, `colors.`).
fn namespace_before(v: &str, i: usize) -> String {
    let head = v.get(..i).unwrap_or_default();
    let Some(before_dot) = head.strip_suffix('.') else {
        return String::new();
    };
    let start = before_dot
        .char_indices()
        .rev()
        .take_while(|(_, c)| is_ident_char(*c))
        .last()
        .map_or(before_dot.len(), |(k, _)| k);
    let ns = before_dot.get(start..).unwrap_or_default();
    if ns.is_empty() || ns.starts_with(|c: char| c.is_ascii_digit()) {
        String::new()
    } else {
        format!("{ns}.")
    }
}

/// String literals and unquoted `url(...)` arguments of an `@import` / `@use` prelude.
#[expect(
    clippy::many_single_char_names,
    reason = "byte-level lexer loop: b = bytes, i / j = cursors, c = current byte, d = dialect"
)]
pub(crate) fn strings(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'"' || c == b'\'' {
            let mut j = i + 1;
            while j < b.len() && b[j] != c {
                j += if b[j] == b'\\' { 2 } else { 1 };
            }
            out.push(s.get(i + 1..j.min(b.len())).unwrap_or_default().to_string());
            i = j + 1;
            continue;
        }
        if s.get(i..i + 4)
            .is_some_and(|w| w.eq_ignore_ascii_case("url("))
        {
            let rest = s.get(i + 4..).unwrap_or_default();
            let trimmed = rest.trim_start();
            if !trimmed.starts_with(['"', '\'']) {
                let end = rest.find(')').unwrap_or(rest.len());
                out.push(rest.get(..end).unwrap_or_default().trim().to_string());
                i += 4 + end + 1;
                continue;
            }
            i += 4;
            continue;
        }
        i += 1;
    }
    out
}

/// Parse a contract surface back into `(defines, imports)` (the cheap index of other symbols).
pub(crate) fn parse_surface(surface: &str) -> (Vec<(Cat, String)>, Vec<Import>) {
    let mut defs = Vec::new();
    let mut imports = Vec::new();
    for line in surface.lines() {
        let Some((word, rest)) = line.split_once(' ') else {
            continue;
        };
        if word == "import" {
            let (target, alias) = match rest.rsplit_once(" as ") {
                Some((t, a)) => (t, Some(a.to_string())),
                None => (rest, None),
            };
            imports.push(Import {
                target: target.to_string(),
                alias,
            });
        } else if let Some(cat) = Cat::parse(word) {
            let name = match cat {
                Cat::Mixin | Cat::Function | Cat::LessMixin => {
                    rest.split('(').next().unwrap_or(rest)
                }
                _ => rest,
            };
            defs.push((cat, name.trim().to_string()));
        }
    }
    (defs, imports)
}

/// Re-exported for the validator: whether a prelude is a Less variable / detached ruleset.
pub(crate) fn is_less_var(p: &str) -> bool {
    p.starts_with('@') && less_var(p).is_some()
}

/// Every item of `text` with its facts (import and projection-time partition).
pub(crate) fn items_with_facts(text: &str, d: Dialect) -> Vec<(scan::Item, Facts)> {
    split(text, d)
        .items
        .into_iter()
        .map(|it| {
            let body = text.get(it.start..it.end).unwrap_or_default();
            let facts = Facts::of(body, d);
            (it, facts)
        })
        .collect()
}

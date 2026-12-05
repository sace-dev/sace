//! Facts of ONE top-level stylesheet item, re-derived from its body alone: kind, display name,
//! contract surface, doc comment, the names it defines (its public face) and the names / files
//! it uses (resolved into dependency edges by `crate::resolve`).

mod walker;

use self::walker::{Ctx, Walker};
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

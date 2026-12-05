use super::{
    Cat, Import, after_at, at_name, ident, is_ident_char, is_ident_start, less_mixin_def, less_var,
    resolve_selectors, sass_name, selector_names, split_commas, strings, unprefixed,
};
use crate::scan::{Dialect, Node};
use std::collections::{BTreeMap, BTreeSet};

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
pub(super) struct Ctx {
    /// Directly inside the item (top-level statements define exported names).
    top: bool,
    /// Children of `@keyframes`: `from` / `to` / `%` selectors, not class selectors.
    keyframes: bool,
    /// Inside `@mixin` / `@function` / a Less mixin: selectors there are templates.
    template: bool,
}

impl Ctx {
    pub(super) fn top() -> Self {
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

pub(super) struct Walker {
    pub(super) d: Dialect,
    pub(super) defines: BTreeSet<(Cat, String)>,
    pub(super) uses: BTreeSet<(Cat, String)>,
    pub(super) imports: BTreeSet<Import>,
    pub(super) compositions: BTreeSet<(String, Option<String>)>,
    /// Block-local variables (`$x:` in a block, mixin / function / loop parameters).
    pub(super) locals: BTreeSet<String>,
    pub(super) signatures: BTreeMap<(Cat, String), String>,
}

impl Walker {
    fn var_name(&self, raw: &str) -> String {
        if self.d.is_sassy() {
            sass_name(raw)
        } else {
            raw.to_string()
        }
    }

    pub(super) fn walk(&mut self, nodes: &[Node], parents: &[String], ctx: Ctx) {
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

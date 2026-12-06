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
                        for name in scan_expression(&expr[at + 2..close], calls, pipes, depth + 1) {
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

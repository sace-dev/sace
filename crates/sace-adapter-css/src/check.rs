//! Grammar validation of one item's node tree (on top of the lexical errors of
//! [`crate::scan`]): `property: value` declaration syntax, rule / at-rule structure
//! (block-only vs statement-only at-rules, named `@keyframes` / `@mixin` / `@function`,
//! keyframe selectors), declarations outside of rules and empty block preludes.

use crate::model::is_less_var;
use crate::scan::{Dialect, Node, ScanError, clip};

/// At-rules that only make sense with a block.
const BLOCK_ONLY: &[&str] = &[
    "media",
    "supports",
    "container",
    "keyframes",
    "font-face",
    "page",
    "counter-style",
    "font-feature-values",
    "font-palette-values",
    "property",
    "mixin",
    "function",
    "if",
    "else",
    "each",
    "for",
    "while",
    "scope",
    "starting-style",
    "document",
];

/// At-rules that are statements and never take a block.
const STATEMENT_ONLY: &[&str] = &[
    "import",
    "use",
    "forward",
    "charset",
    "namespace",
    "extend",
    "return",
    "content",
    "debug",
    "warn",
    "error",
];

/// Lowercased at-keyword without vendor prefix.
fn keyword(p: &str) -> String {
    let rest = p.get(1..).unwrap_or_default();
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .unwrap_or(rest.len());
    let at = rest.get(..end).unwrap_or_default().to_ascii_lowercase();
    for prefix in ["-webkit-", "-moz-", "-ms-", "-o-"] {
        if let Some(r) = at.strip_prefix(prefix) {
            return r.to_string();
        }
    }
    at
}

fn dynamic_at_rule(prelude: &str, dialect: Dialect) -> bool {
    dialect.is_sassy() && prelude.starts_with("@#{")
}

fn argument(p: &str) -> &str {
    let rest = p.get(1..).unwrap_or_default();
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .unwrap_or(rest.len());
    rest.get(end..).unwrap_or_default().trim()
}

/// Byte offset of the first `:` outside strings, brackets and interpolations.
pub(crate) fn colon(p: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut prev = ' ';
    for (i, c) in p.char_indices() {
        if let Some(q) = quote {
            if c == q && prev != '\\' {
                quote = None;
            }
        } else {
            match c {
                '"' | '\'' => quote = Some(c),
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' => depth = depth.saturating_sub(1),
                ':' if depth == 0 => return Some(i),
                _ => {}
            }
        }
        prev = c;
    }
    None
}

/// A property name: optional `*` / `_` hack, then identifier characters and `#{}` / `@{}`
/// interpolations, or a `--custom-property`.
pub(crate) fn valid_property(prop: &str) -> bool {
    let p = prop.strip_prefix('*').unwrap_or(prop);
    if p.is_empty() {
        return false;
    }
    let mut chars = p.chars().peekable();
    let mut depth = 0usize;
    while let Some(c) = chars.next() {
        if depth > 0 {
            match c {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            continue;
        }
        if (c == '#' || c == '@') && chars.peek() == Some(&'{') {
            chars.next();
            depth = 1;
            continue;
        }
        if c == '\\' {
            chars.next();
            continue;
        }
        if !(c.is_ascii_alphanumeric() || c == '-' || c == '_' || !c.is_ascii()) {
            return false;
        }
    }
    depth == 0
}

fn keyframe_selector_ok(sel: &str) -> bool {
    sel.split(',').all(|part| {
        let s = part.trim().to_ascii_lowercase();
        if s == "from" || s == "to" || s.contains("#{") || s.starts_with('$') || s.starts_with('@')
        {
            return true;
        }
        // Timeline ranges (`entry 10%`) and plain percentages.
        let last = s.split_whitespace().last().unwrap_or_default();
        last.strip_suffix('%')
            .is_some_and(|n| !n.is_empty() && n.parse::<f64>().is_ok())
    })
}

/// Where a node sits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// Directly in the file.
    Top,
    /// Inside a rule / at-rule block: declarations allowed.
    Block,
    /// Children of `@keyframes`.
    Keyframes,
}

/// Grammar errors of the item `nodes` (offsets into the body they were parsed from).
pub(crate) fn check(nodes: &[Node], d: Dialect) -> Vec<ScanError> {
    let mut out = Vec::new();
    let mut todo: Vec<(&Node, Place)> = nodes.iter().rev().map(|n| (n, Place::Top)).collect();
    while let Some((node, place)) = todo.pop() {
        match &node.children {
            Some(children) => {
                let inner = block(node, place, d, &mut out);
                todo.extend(children.iter().rev().map(|c| (c, inner)));
            }
            None => statement(node, place, d, &mut out),
        }
    }
    out
}

fn err(node: &Node, message: String, suggestion: &str) -> ScanError {
    ScanError {
        offset: node.start,
        message,
        suggestion: suggestion.to_string(),
        trailing_ok: false,
    }
}

fn block(node: &Node, place: Place, d: Dialect, out: &mut Vec<ScanError>) -> Place {
    let p = node.prelude.as_str();
    let nested = if d == Dialect::Sass {
        "an indented block"
    } else {
        "a `{ }` block"
    };
    if p.is_empty() {
        out.push(err(
            node,
            "block without a selector or at-rule prelude".into(),
            "put a selector (`.name`) or an at-rule before the `{`",
        ));
        return Place::Block;
    }
    if place == Place::Keyframes {
        if !keyframe_selector_ok(p) {
            out.push(err(
                node,
                format!("invalid keyframe selector `{}`", clip(p, 60)),
                "use `from`, `to` or percentages such as `50%` inside `@keyframes`",
            ));
        }
        return Place::Block;
    }
    if p.starts_with('@')
        && !dynamic_at_rule(p, d)
        && !(d == Dialect::Less && (p.starts_with("@{") || is_less_var(p)))
    {
        let kw = keyword(p);
        let arg = argument(p);
        if kw.is_empty() {
            out.push(err(
                node,
                "`@` must be followed by an at-rule name".into(),
                "write a full at-rule such as `@media`",
            ));
        } else if STATEMENT_ONLY.contains(&kw.as_str()) {
            out.push(err(
                node,
                format!("`@{kw}` is a statement and cannot take {nested}"),
                "end the at-rule with `;` (or a line break in `.sass`) and move the block out",
            ));
        } else if matches!(kw.as_str(), "keyframes" | "mixin" | "function") && arg.is_empty() {
            out.push(err(
                node,
                format!("`@{kw}` needs a name"),
                "name it, e.g. `@keyframes fade-in` / `@mixin button`",
            ));
        }
        if kw == "keyframes" {
            return Place::Keyframes;
        }
    }
    Place::Block
}

fn statement(node: &Node, place: Place, d: Dialect, out: &mut Vec<ScanError>) {
    let p = node.prelude.as_str();
    if p.is_empty() || p == "}" {
        return;
    }
    if place == Place::Keyframes {
        out.push(err(
            node,
            format!(
                "`{}` is not allowed directly inside `@keyframes`",
                clip(p, 60)
            ),
            "put declarations inside a `from` / `to` / `<percentage>` block",
        ));
        return;
    }
    if d == Dialect::Sass && (p.starts_with('+') || p.starts_with('=')) {
        return;
    }
    if dynamic_at_rule(p, d) {
        return;
    }
    if p.starts_with('@') && !(d == Dialect::Less && p.starts_with("@{")) {
        if d == Dialect::Less && is_less_var(p) {
            let value = p.split_once(':').map_or("", |(_, v)| v.trim());
            if value.is_empty() {
                out.push(err(
                    node,
                    format!("Less variable `{}` has no value", clip(p, 60)),
                    "give it a value: `@name: value;`",
                ));
            }
            return;
        }
        let kw = keyword(p);
        if kw.is_empty() {
            out.push(err(
                node,
                "`@` must be followed by an at-rule name".into(),
                "write a full at-rule such as `@import \"file\";`",
            ));
        } else if BLOCK_ONLY.contains(&kw.as_str()) {
            let nested = if d == Dialect::Sass {
                "an indented block below it"
            } else {
                "a `{ }` block"
            };
            out.push(err(
                node,
                format!("`@{kw}` needs {nested}"),
                "add the block with the nested rules / declarations",
            ));
        }
        return;
    }
    // `$x: v` and module assignments `ns.$x: v`.
    let module_var = p.split_once(".$").is_some_and(|(ns, _)| {
        !ns.is_empty()
            && ns
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    });
    if d.is_sassy() && (p.starts_with('$') || module_var) {
        match colon(p) {
            Some(k) if !p.get(k + 1..).unwrap_or_default().trim().is_empty() => {}
            Some(_) => out.push(err(
                node,
                format!("variable `{}` has no value", clip(p, 60)),
                "give it a value: `$name: value`",
            )),
            None => out.push(err(
                node,
                format!("expected `$name: value`, found `{}`", clip(p, 60)),
                "separate the variable name and its value with `:`",
            )),
        }
        return;
    }
    if d == Dialect::Less
        && (p.contains(":extend(")
            || ((p.starts_with('.') || p.starts_with('#')) && colon(p).is_none()))
    {
        // Less mixin call: `.mixin();`, `#ns > .mixin();`, `.mixin;`
        return;
    }
    if d == Dialect::Sass && p.starts_with(':') {
        // Old-style Sass property syntax `:prop value`.
        return;
    }
    if place == Place::Top {
        out.push(err(
            node,
            format!("declaration `{}` outside of a rule block", clip(p, 60)),
            "move it inside a rule (e.g. `:root { --x: 1; }`), or make it a variable",
        ));
        return;
    }
    let selector_like = p.starts_with(['.', '#', '&', '[', '%', '>', '+', '~', '*']);
    let hint = if selector_like {
        if d == Dialect::Sass {
            "this looks like a selector: nest its declarations below it"
        } else {
            "this looks like a selector: give it a `{ }` block"
        }
    } else {
        "write declarations as `property: value`"
    };
    let colon_at = colon(p);
    let prop = colon_at.map_or(p, |k| p.get(..k).unwrap_or_default().trim());
    let value = colon_at.map_or("", |k| p.get(k + 1..).unwrap_or_default().trim());
    if colon_at.is_none() || (selector_like && !valid_property(prop)) {
        out.push(err(
            node,
            format!("expected `property: value`, found `{}`", clip(p, 60)),
            hint,
        ));
    } else if !valid_property(prop) {
        out.push(err(
            node,
            format!("invalid property name `{}`", clip(prop, 60)),
            "property names are identifiers such as `color` or `--brand-color`",
        ));
    } else if value.is_empty() && !prop.starts_with("--") {
        out.push(err(
            node,
            format!("property `{prop}` has no value"),
            "give the declaration a value: `property: value`",
        ));
    }
}

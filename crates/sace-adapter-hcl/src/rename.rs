//! Reference-safe HCL rename (owner: HCL agent 37).
//!
//! Seam contract used by `lib.rs`: [`rename_in_body`] renames the declaration whose Terraform
//! address is `old_name` (the symbol's [`crate::model::Decl::display`]) inside ONE body.
//!
//! | Old address            | Definition rewritten (`is_definition`)  | References rewritten       |
//! |------------------------|-----------------------------------------|----------------------------|
//! | `var.NAME`             | `variable "NAME"` label                 | `var.NAME`                 |
//! | `local.NAME`           | `NAME =` key of a `locals { }` block    | `local.NAME`               |
//! | `module.NAME`          | `module "NAME"` label                   | `module.NAME`              |
//! | `output.NAME`          | `output "NAME"` label                   | `module.<any>.NAME`        |
//! | `TYPE.NAME`            | 2nd label of `resource "TYPE" "NAME"`   | `TYPE.NAME`                |
//! | `data.TYPE.NAME`       | 2nd label of `data "TYPE" "NAME"`       | `data.TYPE.NAME`           |
//! | `NAME` (attribute)     | top-level `NAME =` key                  | (none)                     |
//!
//! `new_name` is the new bare name (`aws_region`) or the full new address (`var.aws_region`,
//! whose prefix must match the old one). Only real references are rewritten: traversals in code
//! and inside `${ ... }` / `%{ ... }` interpolations of quoted strings and heredocs. Literal
//! string / heredoc text, comments, attribute keys, other kinds' same-named declarations
//! (`local.x` when renaming `var.x`), longer names (`var.xy`) and trailing attribute segments
//! (`aws_s3_bucket.logs.region`) are never touched. Any other address (`provider.aws`,
//! `locals`, `terraform`) or an invalid new name leaves the body unchanged (0 occurrences).
//!
//! A BARE `old_name` (no `.`: the SGP `rename_symbol` tool stores the bare new name as the
//! display name, since `new_name` must be a plain identifier there) is resolved from the body
//! itself for the definition (the header label / `locals` key / attribute key it declares),
//! and for a referrer rewrites the name segment of every `var.` / `local.` / `module.` /
//! `data.TYPE.` / `TYPE.` reference named `old_name` (referrers are only ever bodies holding a
//! resolved edge to the renamed declaration, and every rewritten body is re-validated).

use crate::model::{ATTRIBUTE_KIND, describe};

/// What is being renamed, parsed from a Terraform address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Var(String),
    Local(String),
    Module(String),
    Output(String),
    Resource {
        ty: String,
        name: String,
    },
    Data {
        ty: String,
        name: String,
    },
    Attribute(String),
    /// Any `var` / `local` / `module` / data / resource reference with this name segment.
    AnyReference(String),
}

/// Interpolations nested deeper than this are kept as literal text (bounded recursion on
/// hostile input).
const MAX_INTERP_DEPTH: u32 = 64;

/// Block types whose `TYPE.NAME`-shaped address is never a resource.
const NOT_RESOURCES: &[&str] = &[
    "provider",
    "terraform",
    "locals",
    "moved",
    "import",
    "removed",
    "check",
    "each",
    "count",
    "self",
    "path",
];

impl Target {
    /// Parse a Terraform address (see the module docs).
    pub fn parse(address: &str) -> Option<Self> {
        let segs: Vec<&str> = address.split('.').collect();
        if segs.iter().any(|s| !is_hcl_identifier(s)) {
            return None;
        }
        let s = |n: &str| n.to_string();
        match segs.as_slice() {
            ["var", n] => Some(Self::Var(s(n))),
            ["local", n] => Some(Self::Local(s(n))),
            ["module", n] => Some(Self::Module(s(n))),
            ["output", n] => Some(Self::Output(s(n))),
            ["data", t, n] => Some(Self::Data {
                ty: s(t),
                name: s(n),
            }),
            [t, n] if !NOT_RESOURCES.contains(t) => Some(Self::Resource {
                ty: s(t),
                name: s(n),
            }),
            [n] => Some(Self::Attribute(s(n))),
            _ => None,
        }
    }

    /// The renamed name segment.
    pub fn name(&self) -> &str {
        match self {
            Self::Var(n)
            | Self::Local(n)
            | Self::Module(n)
            | Self::Output(n)
            | Self::Attribute(n)
            | Self::AnyReference(n)
            | Self::Resource { name: n, .. }
            | Self::Data { name: n, .. } => n,
        }
    }

    /// The address without its last segment plus `.` (`var.`, `data.aws_ami.`), or `""`.
    fn prefix(&self) -> String {
        match self {
            Self::Var(_) => "var.".into(),
            Self::Local(_) => "local.".into(),
            Self::Module(_) => "module.".into(),
            Self::Output(_) => "output.".into(),
            Self::Resource { ty, .. } => format!("{ty}."),
            Self::Data { ty, .. } => format!("data.{ty}."),
            Self::Attribute(_) | Self::AnyReference(_) => String::new(),
        }
    }

    /// The new bare name for `new_name`: a bare name, or a full address with the same prefix
    /// (any address for a target known only by its bare name).
    pub fn new_label<'a>(&self, new_name: &'a str) -> Option<&'a str> {
        let prefix = self.prefix();
        let bare = if prefix.is_empty() {
            new_name.rsplit('.').next().unwrap_or(new_name)
        } else {
            new_name.strip_prefix(prefix.as_str()).unwrap_or(new_name)
        };
        is_hcl_identifier(bare).then_some(bare)
    }
}

/// Whether `name` is a valid HCL identifier: a letter or `_` (Unicode letters too), then
/// letters, digits, `_` or `-`.
pub fn is_hcl_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_alphabetic() || c == '_')
        && chars.all(|c| c.is_alphanumeric() || c == '_' || c == '-')
}

/// Rename `old_name` (a Terraform address) to `new_name` inside one body (see the module
/// docs): its definition site when `is_definition`, and every reference. Returns the new body
/// and the number of rewritten occurrences (`(body, 0)` when nothing applies).
pub fn rename_in_body(
    body: &str,
    old_name: &str,
    new_name: &str,
    is_definition: bool,
) -> (String, usize) {
    let unchanged = || (body.to_string(), 0);
    let toks = lex(body);
    let target = if old_name.contains('.') {
        Target::parse(old_name)
    } else if is_definition {
        definition_target(body, &toks, old_name)
    } else {
        is_hcl_identifier(old_name).then(|| Target::AnyReference(old_name.to_string()))
    };
    let Some(target) = target else {
        return unchanged();
    };
    let Some(label) = target.new_label(new_name) else {
        return unchanged();
    };
    let mut spans: Vec<(usize, usize)> = traversals(body, &toks)
        .iter()
        .filter_map(|t| reference_span(t, &target))
        .collect();
    if is_definition && let Some(def) = definition_span(body, &toks, &target) {
        spans.push(def);
    }
    spans.sort_unstable();
    spans.dedup();
    if spans.is_empty() {
        return unchanged();
    }
    let mut out = String::with_capacity(body.len() + spans.len() * label.len());
    let mut at = 0usize;
    for &(s, e) in &spans {
        out.push_str(body.get(at..s).unwrap_or_default());
        out.push_str(label);
        at = e;
    }
    out.push_str(body.get(at..).unwrap_or_default());
    (out, spans.len())
}

/// Byte range of the segment of `t` that names `target`, when `t` references it.
fn reference_span(t: &[Seg<'_>], target: &Target) -> Option<(usize, usize)> {
    let is = |i: usize, n: &str| t.get(i).is_some_and(|s| s.text == n);
    let hit = |i: usize| t.get(i).map(|s| (s.start, s.end));
    match target {
        Target::Var(n) if is(0, "var") && is(1, n) => hit(1),
        Target::Local(n) if is(0, "local") && is(1, n) => hit(1),
        Target::Module(n) if is(0, "module") && is(1, n) => hit(1),
        Target::Output(n) if is(0, "module") && is(2, n) => hit(2),
        Target::Resource { ty, name } if is(0, ty) && is(1, name) => hit(1),
        Target::Data { ty, name } if is(0, "data") && is(1, ty) && is(2, name) => hit(2),
        Target::AnyReference(n) => match t.first()?.text {
            "var" | "local" | "module" if is(1, n) => hit(1),
            "data" if is(2, n) => hit(2),
            "var" | "local" | "module" | "data" | "output" => None,
            r if !NOT_RESOURCES.contains(&r) && is(1, n) => hit(1),
            _ => None,
        },
        _ => None,
    }
}

/// A block / attribute header: its first identifier and the labels up to the opening `{`.
struct Header<'a> {
    block_type: &'a str,
    key: (usize, usize),
    labels: Vec<(&'a str, usize, usize)>,
}

impl Header<'_> {
    fn label(&self, i: usize, want: &str) -> Option<(usize, usize)> {
        self.labels
            .get(i)
            .filter(|l| l.0 == want)
            .map(|l| (l.1, l.2))
    }
}

/// The header of the first item of `body` (identifier labels or `"..."` string labels).
fn header<'a>(body: &'a str, toks: &[Tok]) -> Option<Header<'a>> {
    let code: Vec<&Tok> = toks
        .iter()
        .filter(|t| t.depth == 0 && !matches!(t.kind, Kind::Space | Kind::Comment))
        .collect();
    let head = code.iter().position(|t| t.kind != Kind::Newline)?;
    let first = code.get(head).filter(|t| t.kind == Kind::Ident)?;
    let mut labels: Vec<(&str, usize, usize)> = Vec::new();
    let mut k = head + 1;
    while let Some(t) = code.get(k) {
        match t.kind {
            Kind::Ident => labels.push((t.text(body), t.start, t.end)),
            Kind::StrOpen => {
                let text = code.get(k + 1).filter(|u| u.kind == Kind::StrText);
                let close = code.get(k + 1 + usize::from(text.is_some()));
                if !close.is_some_and(|c| c.kind == Kind::StrClose) {
                    break;
                }
                match text {
                    Some(u) => labels.push((u.text(body), u.start, u.end)),
                    None => labels.push(("", t.end, t.end)),
                }
                k += usize::from(text.is_some()) + 1;
            }
            _ => break,
        }
        k += 1;
    }
    Some(Header {
        block_type: first.text(body),
        key: (first.start, first.end),
        labels,
    })
}

/// The exact target a definition body declares under the bare name `name`.
fn definition_target(body: &str, toks: &[Tok], name: &str) -> Option<Target> {
    let h = header(body, toks)?;
    let label = |i: usize| h.labels.get(i).map(|l| l.0);
    let n = || name.to_string();
    match (h.block_type, label(0), label(1)) {
        ("variable", Some(l), None) if l == name => Some(Target::Var(n())),
        ("module", Some(l), None) if l == name => Some(Target::Module(n())),
        ("output", Some(l), None) if l == name => Some(Target::Output(n())),
        ("resource", Some(t), Some(l)) if l == name => Some(Target::Resource {
            ty: t.to_string(),
            name: n(),
        }),
        ("data", Some(t), Some(l)) if l == name => Some(Target::Data {
            ty: t.to_string(),
            name: n(),
        }),
        ("locals", None, _) if local_key_span(body, toks, name).is_some() => {
            Some(Target::Local(n()))
        }
        (key, _, _) if key == name && describe(body).kind == ATTRIBUTE_KIND => {
            Some(Target::Attribute(n()))
        }
        _ => None,
    }
}

/// Byte range of the definition site of `target` in `body`, if `body` defines it.
fn definition_span(body: &str, toks: &[Tok], target: &Target) -> Option<(usize, usize)> {
    let h = header(body, toks)?;
    match target {
        Target::Attribute(n) => {
            (h.block_type == n && describe(body).kind == ATTRIBUTE_KIND).then_some(h.key)
        }
        Target::Var(n) if h.block_type == "variable" => h.label(0, n),
        Target::Module(n) if h.block_type == "module" => h.label(0, n),
        Target::Output(n) if h.block_type == "output" => h.label(0, n),
        Target::Resource { ty, name } if h.block_type == "resource" => {
            h.label(0, ty).and(h.label(1, name))
        }
        Target::Data { ty, name } if h.block_type == "data" => h.label(0, ty).and(h.label(1, name)),
        Target::Local(n) if h.block_type == "locals" && h.labels.is_empty() => {
            local_key_span(body, toks, n)
        }
        _ => None,
    }
}

/// Byte range of the top-level `name =` key inside the (only) `locals { }` block of `body`.
fn local_key_span(body: &str, toks: &[Tok], name: &str) -> Option<(usize, usize)> {
    let mut brackets = 0usize;
    let mut line_start = false;
    let mut k = 0usize;
    while let Some(t) = toks.get(k) {
        k += 1;
        if t.depth > 0 {
            line_start = false;
            continue;
        }
        match t.kind {
            Kind::Punct => match t.text(body) {
                "{" | "[" | "(" => {
                    brackets += 1;
                    line_start = brackets == 1;
                }
                "}" | "]" | ")" => {
                    brackets = brackets.saturating_sub(1);
                    line_start = false;
                }
                _ => line_start = false,
            },
            Kind::Newline => line_start = brackets == 1,
            Kind::Space | Kind::Comment => {}
            Kind::Ident if line_start && t.text(body) == name => {
                let mut n = k;
                while toks.get(n).is_some_and(|u| u.kind == Kind::Space) {
                    n += 1;
                }
                let eq = toks.get(n).is_some_and(|u| u.is_punct(body, "="));
                let eq2 = toks.get(n + 1).is_some_and(|u| u.is_punct(body, "="));
                if eq && !eq2 {
                    return Some((t.start, t.end));
                }
                line_start = false;
            }
            _ => line_start = false,
        }
    }
    None
}

/// One identifier segment of a traversal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seg<'a> {
    text: &'a str,
    start: usize,
    end: usize,
}

/// Every dotted traversal (`a.b[.c...]`, two segments or more) in code, at any interpolation
/// depth, never in literal text or comments.
fn traversals<'a>(body: &'a str, toks: &[Tok]) -> Vec<Vec<Seg<'a>>> {
    let mut out = Vec::new();
    let mut k = 0usize;
    while let Some(t) = toks.get(k) {
        let after_dot = k
            .checked_sub(1)
            .and_then(|p| toks.get(p))
            .is_some_and(|p| p.is_punct(body, ".") && p.end == t.start);
        if t.kind != Kind::Ident || after_dot {
            k += 1;
            continue;
        }
        let mut segs = vec![Seg {
            text: t.text(body),
            start: t.start,
            end: t.end,
        }];
        let mut j = k + 1;
        let mut last = t.end;
        while let (Some(dot), Some(id)) = (toks.get(j), toks.get(j + 1)) {
            if !(dot.is_punct(body, ".")
                && dot.start == last
                && id.kind == Kind::Ident
                && id.start == dot.end)
            {
                break;
            }
            segs.push(Seg {
                text: id.text(body),
                start: id.start,
                end: id.end,
            });
            last = id.end;
            j += 2;
        }
        if segs.len() > 1 {
            out.push(segs);
        }
        k = j;
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Ident,
    Punct,
    StrOpen,
    StrText,
    StrClose,
    Interp,
    Heredoc,
    Comment,
    Space,
    Newline,
}

/// One token over `body[start..end]`; `depth` = interpolation nesting (0 = plain code).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Tok {
    kind: Kind,
    start: usize,
    end: usize,
    depth: u32,
}

impl Tok {
    fn text<'a>(&self, body: &'a str) -> &'a str {
        body.get(self.start..self.end).unwrap_or_default()
    }

    fn is_punct(&self, body: &str, p: &str) -> bool {
        self.kind == Kind::Punct && self.text(body) == p
    }
}

fn ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

fn ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b >= 0x80
}

/// Tokenize `body`: code, quoted templates and heredocs split into literal text and
/// interpolation code, comments. Malformed input is tokenized best-effort, never rejected.
fn lex(body: &str) -> Vec<Tok> {
    let mut lx = Lexer {
        s: body.as_bytes(),
        i: 0,
        depth: 0,
        toks: Vec::new(),
    };
    lx.code(body.len(), false);
    lx.toks
}

struct Lexer<'a> {
    s: &'a [u8],
    i: usize,
    depth: u32,
    toks: Vec<Tok>,
}

impl Lexer<'_> {
    fn at(&self, k: usize) -> Option<u8> {
        self.s.get(k).copied()
    }

    fn push(&mut self, kind: Kind, start: usize, end: usize) {
        if end > start {
            self.toks.push(Tok {
                kind,
                start,
                end,
                depth: self.depth,
            });
        }
    }

    /// Lex code up to `end`; inside an interpolation, stop after its closing `}` (`true`).
    fn code(&mut self, end: usize, in_interp: bool) -> bool {
        let mut braces = 0usize;
        while self.i < end {
            let start = self.i;
            let Some(c) = self.at(start) else { break };
            let next = self.at(start + 1).filter(|_| start + 1 < end);
            let kind = match c {
                b'\n' => {
                    self.i += 1;
                    Kind::Newline
                }
                b' ' | b'\t' | b'\r' => {
                    self.i += 1;
                    while self.i < end && matches!(self.at(self.i), Some(b' ' | b'\t' | b'\r')) {
                        self.i += 1;
                    }
                    Kind::Space
                }
                b'#' => self.line_comment(end),
                b'/' if next == Some(b'/') => self.line_comment(end),
                b'/' if next == Some(b'*') => {
                    let rest = self.s.get(start + 2..end).unwrap_or_default();
                    self.i = rest
                        .windows(2)
                        .position(|w| w == b"*/")
                        .map_or(end, |k| start + 4 + k);
                    Kind::Comment
                }
                b'"' => {
                    self.i += 1;
                    self.push(Kind::StrOpen, start, self.i);
                    self.template(end, true);
                    continue;
                }
                b'<' if next == Some(b'<') && self.heredoc(end) => continue,
                b'}' if in_interp && braces == 0 => {
                    self.i += 1;
                    self.push(Kind::Interp, start, self.i);
                    return true;
                }
                c if ident_start(c) => {
                    while self.i < end && self.at(self.i).is_some_and(ident_continue) {
                        self.i += 1;
                    }
                    Kind::Ident
                }
                c if c.is_ascii_digit() => {
                    while self.i < end && self.at(self.i).is_some_and(|b| b.is_ascii_alphanumeric())
                    {
                        self.i += 1;
                    }
                    Kind::Punct
                }
                _ => {
                    if c == b'{' {
                        braces += 1;
                    } else if c == b'}' {
                        braces = braces.saturating_sub(1);
                    }
                    self.i += 1;
                    Kind::Punct
                }
            };
            self.push(kind, start, self.i);
        }
        false
    }

    fn line_comment(&mut self, end: usize) -> Kind {
        while self.i < end && self.at(self.i) != Some(b'\n') {
            self.i += 1;
        }
        Kind::Comment
    }

    /// A heredoc at `self.i` (`<<EOT` / `<<-EOT` + line break): lex it and return `true`, or
    /// return `false` with nothing consumed.
    fn heredoc(&mut self, end: usize) -> bool {
        let start = self.i;
        let mut k = start + 2;
        if self.at(k) == Some(b'-') {
            k += 1;
        }
        let name_start = k;
        if !self.at(k).is_some_and(ident_start) {
            return false;
        }
        while k < end && self.at(k).is_some_and(ident_continue) {
            k += 1;
        }
        let name = self.s.get(name_start..k).unwrap_or_default();
        if self.at(k) == Some(b'\r') {
            k += 1;
        }
        if k >= end || self.at(k) != Some(b'\n') {
            return false;
        }
        let content = k + 1;
        let mut line = content;
        let mut close = end;
        while line < end {
            let rest = self.s.get(line..end).unwrap_or_default();
            let len = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
            let text = rest.get(..len).unwrap_or_default();
            let trimmed: &[u8] = text.trim_ascii();
            if trimmed == name {
                close = line;
                break;
            }
            line += len + 1;
        }
        self.i = content;
        self.push(Kind::Heredoc, start, content);
        self.template(close, false);
        self.i = close;
        true
    }

    /// Lex template text up to `end` (a quoted template stops after its closing `"` or at a
    /// line break).
    fn template(&mut self, end: usize, quoted: bool) {
        let mut text_start = self.i;
        while self.i < end {
            let i = self.i;
            let Some(c) = self.at(i) else { break };
            let n1 = self.at(i + 1).filter(|_| i + 1 < end);
            let n2 = self.at(i + 2).filter(|_| i + 2 < end);
            if quoted && (c == b'"' || c == b'\n') {
                self.push(Kind::StrText, text_start, i);
                if c == b'"' {
                    self.i = i + 1;
                    self.push(Kind::StrClose, i, self.i);
                }
                return;
            }
            if quoted && c == b'\\' {
                self.i = (i + 2).min(end);
                continue;
            }
            if (c == b'$' || c == b'%') && n1 == Some(c) && n2 == Some(b'{') {
                self.i = i + 3;
                continue;
            }
            if (c == b'$' || c == b'%') && n1 == Some(b'{') && self.depth < MAX_INTERP_DEPTH {
                self.push(Kind::StrText, text_start, i);
                self.i = i + 2;
                self.push(Kind::Interp, i, self.i);
                self.depth += 1;
                self.code(end, true);
                self.depth -= 1;
                text_start = self.i;
                continue;
            }
            self.i = i + 1;
        }
        self.push(Kind::StrText, text_start, self.i.min(end));
    }
}

#[cfg(test)]
mod tests {
    use super::{Target, is_hcl_identifier, lex, rename_in_body};

    fn ren(body: &str, old: &str, new: &str, def: bool) -> (String, usize) {
        rename_in_body(body, old, new, def)
    }

    #[test]
    fn variable_definition_and_references() {
        let body = "variable \"region\" {\n  default = \"region\" # region\n}\n";
        assert_eq!(
            ren(body, "var.region", "aws_region", true),
            (
                "variable \"aws_region\" {\n  default = \"region\" # region\n}\n".into(),
                1
            )
        );
        let caller = "x = \"${var.region}-${local.region}\" # var.region\ny = var.region_suffix\nz = var.region\n";
        assert_eq!(
            ren(caller, "var.region", "var.aws_region", false),
            (
                "x = \"${var.aws_region}-${local.region}\" # var.region\ny = var.region_suffix\nz = var.aws_region\n".into(),
                2
            )
        );
    }

    #[test]
    fn literal_text_and_heredocs() {
        let body = "p = <<-EOT\n  {\"r\": \"${var.a}\", \"lit\": \"var.a\"}\n  EOT\nq = \"var.a $${var.a}\"\n/* var.a */ r = [var.a]\n";
        let (out, n) = ren(body, "var.a", "b", false);
        assert_eq!(n, 2);
        assert_eq!(
            out,
            "p = <<-EOT\n  {\"r\": \"${var.b}\", \"lit\": \"var.a\"}\n  EOT\nq = \"var.a $${var.a}\"\n/* var.a */ r = [var.b]\n"
        );
    }

    #[test]
    fn locals_key_and_references() {
        let body = "locals {\n  a = 1\n  b = local.a + 1\n  c = { a = local.a }\n  d = a == 1\n}\n";
        let (out, n) = ren(body, "local.a", "base", true);
        assert_eq!(n, 3);
        assert_eq!(
            out,
            "locals {\n  base = 1\n  b = local.base + 1\n  c = { a = local.base }\n  d = a == 1\n}\n"
        );
        // The `locals` block itself has no single name.
        assert_eq!(ren(body, "locals", "x", true).1, 0);
    }

    #[test]
    fn resource_data_module_output() {
        let res = "resource \"aws_s3_bucket\" \"logs\" {\n  bucket = \"logs\"\n}\n";
        assert_eq!(
            ren(res, "aws_s3_bucket.logs", "audit", true).0,
            "resource \"aws_s3_bucket\" \"audit\" {\n  bucket = \"logs\"\n}\n"
        );
        let caller = "v = [aws_s3_bucket.logs.arn, aws_iam_role.logs.arn, aws_s3_bucket.logs_old.id, x.aws_s3_bucket.logs]\n";
        assert_eq!(
            ren(caller, "aws_s3_bucket.logs", "aws_s3_bucket.audit", false),
            (
                "v = [aws_s3_bucket.audit.arn, aws_iam_role.logs.arn, aws_s3_bucket.logs_old.id, x.aws_s3_bucket.logs]\n".into(),
                1
            )
        );
        let data = "data \"aws_ami\" \"ubuntu\" {}\n";
        assert_eq!(
            ren(data, "data.aws_ami.ubuntu", "debian", true).0,
            "data \"aws_ami\" \"debian\" {}\n"
        );
        assert_eq!(
            ren(
                "o = data.aws_ami.ubuntu.id\n",
                "data.aws_ami.ubuntu",
                "debian",
                false
            )
            .0,
            "o = data.aws_ami.debian.id\n"
        );
        assert_eq!(
            ren(
                "module \"vpc\" {\n  source = \"./vpc\"\n}\n",
                "module.vpc",
                "net",
                true
            )
            .0,
            "module \"net\" {\n  source = \"./vpc\"\n}\n"
        );
        assert_eq!(
            ren("o = module.vpc.id\n", "module.vpc", "net", false).0,
            "o = module.net.id\n"
        );
        assert_eq!(
            ren(
                "output \"id\" {\n  value = aws_vpc.main.id\n}\n",
                "output.id",
                "vpc_id",
                true
            ),
            (
                "output \"vpc_id\" {\n  value = aws_vpc.main.id\n}\n".into(),
                1
            )
        );
        assert_eq!(
            ren("x = module.vpc.id\n", "output.id", "vpc_id", false).0,
            "x = module.vpc.vpc_id\n"
        );
        assert_eq!(
            ren("region = \"x\"\n", "region", "aws_region", true).0,
            "aws_region = \"x\"\n"
        );
    }

    #[test]
    fn rejects_mismatches_and_bad_names() {
        let body = "variable \"a\" {}\n";
        for (old, new) in [
            ("var.a", "1bad"),
            ("var.a", "has space"),
            ("var.a", "local.b"),
            ("var.b", "c"),
            ("provider.aws", "x"),
            ("module.a", "b"),
        ] {
            assert_eq!(
                ren(body, old, new, true),
                (body.to_string(), 0),
                "{old}->{new}"
            );
        }
        assert_eq!(
            ren(body, "var.a", "with-dash", true).0,
            "variable \"with-dash\" {}\n"
        );
        assert!(is_hcl_identifier("_x-1") && !is_hcl_identifier("") && !is_hcl_identifier("a.b"));
        assert_eq!(Target::parse("provider.aws"), None);
        assert_eq!(Target::parse("a..b"), None);
    }

    #[test]
    fn bare_old_names_resolve_from_the_definition_and_any_reference() {
        // What `rename_symbol` passes after an earlier rename stored a bare display name.
        let def = "variable \"cidr\" {\n  type = string\n}\n";
        assert_eq!(
            ren(def, "cidr", "net_cidr", true),
            ("variable \"net_cidr\" {\n  type = string\n}\n".into(), 1)
        );
        let res = "resource \"aws_vpc\" \"main\" {\n  cidr_block = var.cidr\n}\n";
        assert_eq!(
            ren(res, "main", "core", true).0,
            "resource \"aws_vpc\" \"core\" {\n  cidr_block = var.cidr\n}\n"
        );
        let caller = "# web\nv = [aws_instance.web.id, var.web, data.t.web.x, each.web, \"web\", webby]\nweb = 1\n";
        assert_eq!(
            ren(caller, "web", "api", false),
            (
                "# web\nv = [aws_instance.api.id, var.api, data.t.api.x, each.web, \"web\", webby]\nweb = 1\n".into(),
                3
            )
        );
        assert_eq!(ren("x = var.a\n", "a", "module.b", false).0, "x = var.b\n");
        assert_eq!(ren(def, "nope", "x", true).1, 0);
        assert_eq!(
            ren("locals {\n  k = 1\n}\n", "k", "j", true).0,
            "locals {\n  j = 1\n}\n"
        );
    }

    #[test]
    fn deep_interpolation_nesting_is_bounded() {
        let deep = format!(
            "x = {}var.a{}\n",
            "\"${".repeat(10_000),
            "}\"".repeat(10_000)
        );
        let (out, _) = rename_in_body(&deep, "var.a", "b", false);
        assert_eq!(out.len(), deep.len());
        assert_eq!(
            lex(&deep).iter().map(|t| t.end - t.start).sum::<usize>(),
            deep.len()
        );
    }

    #[test]
    fn tokenizer_is_lossless_and_total_on_byte_soup() {
        let alphabet = [
            "{", "}", "\"", "${", "%{", "<<EOF\n", "EOF", "\n", "\r\n", " ", "=", "#", "//", "/*",
            "*/", "var", ".", "a", "\\", "1", "\u{e9}",
        ];
        let mut seed: u64 = 7;
        let mut next = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            usize::try_from(seed >> 33).unwrap_or_default()
        };
        for _ in 0..3000 {
            let len = next() % 30;
            let text: String = (0..len)
                .map(|_| alphabet[next() % alphabet.len()])
                .collect();
            let toks = lex(&text);
            let mut at = 0;
            for t in &toks {
                assert_eq!(t.start, at, "{text:?}");
                at = t.end;
            }
            assert_eq!(at, text.len(), "{text:?}");
            let (out, n) = rename_in_body(&text, "var.a", "bb", true);
            assert_eq!(out.len(), text.len() + n, "{text:?}");
        }
    }
}

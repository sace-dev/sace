use std::collections::BTreeSet;

use super::lex::TokKind;
use super::parse::{Parsed, is_punct, label_of, text};
use super::{NON_REF_ATTRS, NON_REF_BLOCKS, NON_RESOURCE_ROOTS, UNRESOLVED_PREFIX};

/// An address one symbol declares (`resource.aws_instance.web`, `variable.region`, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Def {
    pub address: String,
    pub at: usize,
    /// Declared inside another block (e.g. a scoped `data` source of a `check` block): it resolves
    /// references but is exempt from duplicate detection.
    pub nested: bool,
}

/// Every address `parsed` declares.
pub fn definitions(src: &str, parsed: &Parsed) -> Vec<Def> {
    let mut out = Vec::new();
    for (idx, b) in parsed.blocks.iter().enumerate() {
        let top = b.depth == 0;
        let in_check = b
            .parent
            .and_then(|pi| parsed.blocks.get(pi))
            .is_some_and(|pb| pb.depth == 0 && pb.kind == "check");
        let address = match (b.kind.as_str(), b.labels.as_slice()) {
            ("resource" | "data" | "ephemeral", [t, n])
                if top || (in_check && b.kind == "data") =>
            {
                Some(format!("{}.{t}.{n}", b.kind))
            }
            ("variable" | "output" | "module", [n]) if top => Some(format!("{}.{n}", b.kind)),
            ("provider", [n]) if top => {
                let alias = parsed
                    .attrs
                    .iter()
                    .find(|a| a.parent == Some(idx) && a.name == "alias")
                    .and_then(|a| {
                        let (s, e) = a.value_toks;
                        match parsed.lexed.toks.get(s..e) {
                            Some([t]) if t.kind == TokKind::Str => label_of(src, t).ok(),
                            _ => None,
                        }
                    });
                Some(alias.map_or_else(|| format!("provider.{n}"), |a| format!("provider.{n}.{a}")))
            }
            ("locals", []) if top => {
                for a in parsed.attrs.iter().filter(|a| a.parent == Some(idx)) {
                    out.push(Def {
                        address: format!("local.{}", a.name),
                        at: a.at,
                        nested: false,
                    });
                }
                None
            }
            _ => None,
        };
        if let Some(address) = address {
            out.push(Def {
                address,
                at: b.at,
                nested: !top,
            });
        }
    }
    out
}

/// A module-level reference a traversal expression makes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Ref {
    Var(String),
    Local(String),
    Data(String, String),
    Ephemeral(String, String),
    Module(String),
    Resource(String, String),
}

impl Ref {
    /// The declaration address that resolves this reference (see [`Def::address`]).
    pub fn address(&self) -> String {
        match self {
            Self::Var(n) => format!("variable.{n}"),
            Self::Local(n) => format!("local.{n}"),
            Self::Data(t, n) => format!("data.{t}.{n}"),
            Self::Ephemeral(t, n) => format!("ephemeral.{t}.{n}"),
            Self::Module(n) => format!("module.{n}"),
            Self::Resource(t, n) => format!("resource.{t}.{n}"),
        }
    }

    /// The reference as written in HCL (`var.region`, `aws_instance.web`, ...).
    pub fn display(&self) -> String {
        match self {
            Self::Var(n) => format!("var.{n}"),
            Self::Local(n) => format!("local.{n}"),
            Self::Data(t, n) => format!("data.{t}.{n}"),
            Self::Ephemeral(t, n) => format!("ephemeral.{t}.{n}"),
            Self::Module(n) => format!("module.{n}"),
            Self::Resource(t, n) => format!("{t}.{n}"),
        }
    }

    /// Key of the `Unresolved` baseline edge tolerating this reference.
    pub fn baseline_key(&self) -> String {
        format!("{UNRESOLVED_PREFIX}{}", self.display())
    }

    pub(super) fn declaration(&self) -> String {
        match self {
            Self::Var(n) => format!("`variable \"{n}\"` block"),
            Self::Local(n) => format!("`locals` entry `{n}`"),
            Self::Data(t, n) => format!("`data \"{t}\" \"{n}\"` block"),
            Self::Ephemeral(t, n) => format!("`ephemeral \"{t}\" \"{n}\"` block"),
            Self::Module(n) => format!("`module \"{n}\"` block"),
            Self::Resource(t, n) => format!("`resource \"{t}\" \"{n}\"` block"),
        }
    }
}

/// One reference and the byte offset of its root identifier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefSite {
    pub reference: Ref,
    pub at: usize,
}

/// Names bound by `for` expressions / directives, `dynamic` block labels and their `iterator`s.
fn bound_names(src: &str, parsed: &Parsed) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for stream in std::iter::once(&parsed.lexed.toks).chain(&parsed.lexed.interps) {
        let mut binding = false;
        for t in stream {
            match (t.kind, text(src, t)) {
                (TokKind::Ident, "for") => binding = true,
                (TokKind::Ident, "in") => binding = false,
                (TokKind::Ident, name) if binding => {
                    out.insert(name.to_string());
                }
                (TokKind::Punct, ",") => {}
                _ => binding = false,
            }
        }
    }
    for (idx, b) in parsed.blocks.iter().enumerate() {
        if b.kind != "dynamic" {
            continue;
        }
        out.extend(b.labels.first().cloned());
        for a in parsed
            .attrs
            .iter()
            .filter(|a| a.parent == Some(idx) && a.name == "iterator")
        {
            if let Some([t]) = parsed.lexed.toks.get(a.value_toks.0..a.value_toks.1)
                && t.kind == TokKind::Ident
            {
                out.insert(text(src, t).to_string());
            }
        }
    }
    out
}

/// Every module-level reference of a (syntactically valid) `parsed` body. References inside
/// `moved` / `removed` blocks and `ignore_changes` / `provider` / `providers` values, and roots
/// bound by `for` / `dynamic`, are not references.
pub fn references(src: &str, parsed: &Parsed) -> Vec<RefSite> {
    let mut excluded: Vec<(usize, usize)> = parsed
        .blocks
        .iter()
        .filter(|b| b.depth == 0 && NON_REF_BLOCKS.contains(&b.kind.as_str()))
        .map(|b| (b.at, b.end))
        .collect();
    excluded.extend(
        parsed
            .attrs
            .iter()
            .filter(|a| NON_REF_ATTRS.contains(&a.name.as_str()))
            .map(|a| a.value),
    );
    let bound = bound_names(src, parsed);
    let mut out = Vec::new();
    for stream in std::iter::once(&parsed.lexed.toks).chain(&parsed.lexed.interps) {
        for (idx, t) in stream.iter().enumerate() {
            if t.kind != TokKind::Ident
                || idx
                    .checked_sub(1)
                    .and_then(|p| stream.get(p))
                    .is_some_and(|p| is_punct(src, p, ".") || is_punct(src, p, "::"))
                || excluded.iter().any(|(s, e)| *s <= t.start && t.start < *e)
            {
                continue;
            }
            let mut parts = vec![text(src, t)];
            let mut j = idx + 1;
            while parts.len() < 3 {
                match (stream.get(j), stream.get(j + 1)) {
                    (Some(dot), Some(name))
                        if is_punct(src, dot, ".") && name.kind == TokKind::Ident =>
                    {
                        parts.push(text(src, name));
                        j += 2;
                    }
                    _ => break,
                }
            }
            let s = |k: usize| parts.get(k).map(|p| (*p).to_string());
            let root = parts.first().copied().unwrap_or_default();
            let reference = match (root, s(1), s(2)) {
                ("var", Some(n), _) => Some(Ref::Var(n)),
                ("local", Some(n), _) => Some(Ref::Local(n)),
                ("data", Some(ty), Some(n)) => Some(Ref::Data(ty, n)),
                ("ephemeral", Some(ty), Some(n)) => Some(Ref::Ephemeral(ty, n)),
                ("module", Some(n), _) => Some(Ref::Module(n)),
                (ty, Some(n), _)
                    if ty.contains('_')
                        && !NON_RESOURCE_ROOTS.contains(&ty)
                        && !bound.contains(ty) =>
                {
                    Some(Ref::Resource(ty.to_string(), n))
                }
                _ => None,
            };
            if let Some(reference) = reference
                && !bound.contains(root)
            {
                out.push(RefSite {
                    reference,
                    at: t.start,
                });
            }
        }
    }
    out.sort_by_key(|r| r.at);
    out
}

//! HCL reference extraction, cross-file / cross-module resolution and reverse impact
//! (owner: HCL agent 35).
//!
//! Terraform evaluates every `.tf` file of one directory as ONE module, so a reference in
//! `main.tf` routinely binds to a declaration in `variables.tf` or `locals.tf`.
//!
//! Seam contract used by `lib.rs` and `check`:
//! - [`traversals`] lists every reference expression of a body: bare expressions plus `${...}`
//!   interpolations and `%{...}` directives inside quoted strings and heredocs. Comments and
//!   the literal text of strings never yield references; neither do Terraform's builtin roots
//!   (`count`, `each`, `self`, `path`, `terraform`), `for` expression / directive iterators,
//!   `dynamic` block iterators or the `provider` / `providers` meta-arguments.
//! - [`Traversal::address`] maps one to the [`crate::model::Decl::display`] it binds to:
//!
//!   | expression                 | binds to                                              |
//!   |----------------------------|-------------------------------------------------------|
//!   | `var.<name>`               | `var.<name>` (a `variable` block)                     |
//!   | `local.<name>`             | the `locals` block assigning `<name>`                 |
//!   | `data.<type>.<name>`       | `data.<type>.<name>`                                  |
//!   | `<type>.<name>`            | the `resource` `<type>.<name>`                        |
//!   | `module.<name>[.<output>]` | `module.<name>`, plus `output.<output>` of an in-repo (`./`, `../`) module source |
//!
//! - [`record`] (import) binds a symbol's traversals across all `.tf` files of its Terraform
//!   module (directory) as [`EdgeKind::References`] edges, follows `module.<name>.<output>` into
//!   a local child module, adds [`EdgeKind::Instantiates`] edges from a `module` block to the
//!   child's `variable`s it binds, and records every traversal nothing declares as the tolerated
//!   [`EdgeKind::Unresolved`] baseline edge `hcl-unresolved:<address>` ([`unresolved_key`],
//!   the `check` convention). [`resolve`] (analysis of an edit) re-emits a baseline edge only
//!   when the symbol already carries it, so a newly broken reference always fails `check`.
//! - [`impacted`] is the exact one-hop reverse impact of a declaration: resolved referrers
//!   (any file of the module, parent modules through outputs, `module` blocks through child
//!   variables) plus referrers whose baseline edge it now satisfies ([`awaits`]).
//! - [`seed_patterns`] names the addresses a validation slice must include.
//!
//! The template scanner recurses only for strings nested inside interpolations, capped at
//! [`MAX_TEMPLATE_NESTING`], so hostile input can neither overflow the stack nor panic.

use crate::LANGUAGE;
use crate::check::UNRESOLVED_PREFIX;
use crate::model::{describe, is_tfvars_path, module_dir};
use sace_model::{DependencyEdge, EdgeKind, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

/// Deepest `"${ "${ ... }" }"` string-in-interpolation nesting still scanned for references;
/// deeper template text is treated as literal text.
mod lex;

use self::lex::{Tok, Token, lex};

pub const MAX_TEMPLATE_NESTING: usize = 64;

/// Root identifiers that are never user declarations.
const BUILTIN_ROOTS: &[&str] = &[
    "each",
    "count",
    "self",
    "path",
    "terraform",
    "resource",
    "provider",
];

/// One `root.attr[.attr...]` reference expression (`[...]` indexes and splats skipped).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Traversal {
    /// Dot-separated identifier segments, `root` first (at most four).
    pub segments: Vec<String>,
    /// 1-based line in the scanned body.
    pub line: u32,
}

impl Traversal {
    /// The declaration address this traversal binds to (`None` for builtins / lone idents),
    /// plus the `locals` attribute name for `local.x`.
    pub fn address(&self) -> Option<Address> {
        let seg = |i: usize| self.segments.get(i).map(String::as_str);
        let root = seg(0)?;
        if BUILTIN_ROOTS.contains(&root) {
            return None;
        }
        let one = seg(1)?;
        Some(match root {
            "var" => Address::Decl(format!("var.{one}")),
            "module" => Address::Decl(format!("module.{one}")),
            "local" => Address::Local(one.to_string()),
            "data" | "ephemeral" => Address::Decl(format!("{root}.{one}.{}", seg(2)?)),
            _ => Address::Decl(format!("{root}.{one}")),
        })
    }

    /// `(module name, output name)` of a `module.<name>.<output>` traversal.
    pub fn module_output(&self) -> Option<(&str, &str)> {
        match self.segments.as_slice() {
            [root, name, output, ..] if root == "module" => Some((name, output)),
            _ => None,
        }
    }
}

/// What a [`Traversal`] binds to.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Address {
    /// A declaration whose display name is this address.
    Decl(String),
    /// An attribute of some `locals` block.
    Local(String),
}

impl Address {
    /// The address as written in Terraform (`local.<name>` for a local).
    pub fn display(&self) -> String {
        match self {
            Self::Decl(a) => a.clone(),
            Self::Local(n) => format!("local.{n}"),
        }
    }
}

/// Target of the [`EdgeKind::Unresolved`] baseline edge tolerating a reference to `address`
/// (as written: `var.x`, `local.x`, `data.t.n`, `t.n`, `module.m.output`, ...).
pub fn unresolved_key(address: &str) -> String {
    format!("{UNRESOLVED_PREFIX}{address}")
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b >= 0x80
}

/// Every traversal of `body` (see the module docs), in source order; an identical
/// segments + line pair is reported once.
pub fn traversals(body: &str) -> Vec<Traversal> {
    scan_refs(&lex(body))
}

/// Attribute names a `locals` block body assigns at its top level (empty for other bodies).
pub fn locals_defined(body: &str) -> Vec<String> {
    let toks = lex(body);
    top_level_blocks(&toks)
        .into_iter()
        .filter(|b| b.kind == "locals")
        .flat_map(|b| attributes(toks.get(b.body).unwrap_or_default()))
        .map(|(name, _, _)| name)
        .collect()
}

/// Literal `source` argument of a `module` block body.
pub fn module_source(body: &str) -> Option<String> {
    let toks = lex(body);
    let block = top_level_blocks(&toks)
        .into_iter()
        .find(|b| b.kind == "module")?;
    let inner = toks.get(block.body).unwrap_or_default();
    attributes(inner).into_iter().find_map(|(name, _, value)| {
        match inner.get(value).unwrap_or_default() {
            [
                Token {
                    tok: Tok::Lit(source),
                    ..
                },
            ] if name == "source" => Some(source.clone()),
            _ => None,
        }
    })
}

/// Resolves a local module `source` (`./x`, `../x`) against the calling module directory.
/// Registry, Git and other remote sources, and paths escaping the repository, yield `None`.
pub fn join_module_path(dir: &str, source: &str) -> Option<String> {
    let source = source.replace('\\', "/");
    let local =
        source == "." || source == ".." || source.starts_with("./") || source.starts_with("../");
    if !local {
        return None;
    }
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for part in source.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

/// Module directory of an HCL symbol whose expressions are evaluated (`None` for `.tfvars`
/// value files, other languages and orphans).
fn tf_module_of(snapshot: &Snapshot, symbol: &SymbolVersion) -> Option<String> {
    if symbol.language != LANGUAGE {
        return None;
    }
    let path = &snapshot.containers.get(&symbol.container_id)?.path_meta;
    (!is_tfvars_path(path)).then(|| module_dir(path).to_string())
}

/// The declarations of one Terraform module directory.
#[derive(Debug, Default)]
struct ModuleView<'a> {
    /// Display address -> declaring symbols.
    decls: BTreeMap<String, Vec<&'a SymbolId>>,
    /// Local name -> `locals` blocks assigning it.
    locals: BTreeMap<String, Vec<&'a SymbolId>>,
    /// The directory holds at least one live `.tf` symbol.
    present: bool,
}

fn module_view<'a>(snapshot: &'a Snapshot, dir: &str) -> ModuleView<'a> {
    let mut view = ModuleView::default();
    for (sid, sv) in snapshot.live_symbols() {
        if tf_module_of(snapshot, sv).as_deref() != Some(dir) {
            continue;
        }
        view.present = true;
        let d = describe(&sv.body);
        if d.kind == "locals" {
            for name in locals_defined(&sv.body) {
                view.locals.entry(name).or_default().push(sid);
            }
        }
        view.decls.entry(d.display).or_default().push(sid);
    }
    view
}

impl ModuleView<'_> {
    /// In-repo directory of the module called by `module.<name>` (first declaring block).
    fn child_dir(&self, snapshot: &Snapshot, dir: &str, name: &str) -> Option<String> {
        let sid = self.decls.get(&format!("module.{name}"))?.first()?;
        let body = &snapshot.symbols.get(*sid)?.body;
        join_module_path(dir, &module_source(body)?)
    }
}

/// Adds References edges to `targets` (minus `own`), or one Unresolved edge to `key`.
fn bind(
    out: &mut BTreeSet<DependencyEdge>,
    own: &SymbolId,
    targets: Option<&Vec<&SymbolId>>,
    key: String,
) {
    match targets.filter(|t| !t.is_empty()) {
        Some(sids) => {
            for sid in sids.iter().filter(|s| **s != own) {
                out.insert(DependencyEdge {
                    to: (*sid).clone(),
                    kind: EdgeKind::References,
                });
            }
        }
        None => {
            out.insert(DependencyEdge {
                to: key,
                kind: EdgeKind::Unresolved,
            });
        }
    }
}

/// Dependency edges of an edited `symbol` (see the module docs): resolved edges, plus the
/// baseline [`EdgeKind::Unresolved`] edges `symbol` already carries and still needs.
pub fn resolve(snapshot: &Snapshot, symbol: &SymbolVersion) -> BTreeSet<DependencyEdge> {
    let mut out = record(snapshot, symbol);
    out.retain(|e| e.kind != EdgeKind::Unresolved || symbol.refs.contains(e));
    out
}

/// Dependency edges of `symbol` at import (see the module docs): every reference nothing
/// declares is recorded as a tolerated [`EdgeKind::Unresolved`] baseline edge.
pub fn record(snapshot: &Snapshot, symbol: &SymbolVersion) -> BTreeSet<DependencyEdge> {
    let mut out = BTreeSet::new();
    let Some(dir) = tf_module_of(snapshot, symbol) else {
        return out;
    };
    let own = describe(&symbol.body);
    let own_locals: BTreeSet<String> = if own.kind == "locals" {
        locals_defined(&symbol.body).into_iter().collect()
    } else {
        BTreeSet::new()
    };
    let view = module_view(snapshot, &dir);
    let mut children: BTreeMap<String, ModuleView<'_>> = BTreeMap::new();
    let me = &symbol.symbol_id;
    for t in traversals(&symbol.body) {
        match t.address() {
            Some(Address::Decl(a)) if a != own.display => {
                let key = unresolved_key(&a);
                bind(&mut out, me, view.decls.get(&a), key);
            }
            Some(Address::Local(n)) if !own_locals.contains(&n) => {
                let key = unresolved_key(&format!("local.{n}"));
                bind(&mut out, me, view.locals.get(&n), key);
            }
            _ => {}
        }
        let Some((name, output)) = t.module_output() else {
            continue;
        };
        let Some(child_dir) = view.child_dir(snapshot, &dir, name) else {
            continue;
        };
        let child = children
            .entry(child_dir.clone())
            .or_insert_with(|| module_view(snapshot, &child_dir));
        if child.present {
            let address = format!("output.{output}");
            let key = unresolved_key(&format!("module.{name}.{output}"));
            bind(&mut out, me, child.decls.get(&address), key);
        }
    }
    // A `module` block binds the input variables of the module it calls.
    if own.kind == "module"
        && let Some(child_dir) =
            module_source(&symbol.body).and_then(|s| join_module_path(&dir, &s))
    {
        let child = module_view(snapshot, &child_dir);
        let vars = child.decls.iter().filter(|(d, _)| d.starts_with("var."));
        for sid in vars.flat_map(|(_, sids)| sids) {
            out.insert(DependencyEdge {
                to: (*sid).clone(),
                kind: EdgeKind::Instantiates,
            });
        }
    }
    out
}

/// Whether `referrer` carries an [`EdgeKind::Unresolved`] baseline edge that declaration
/// `target` satisfies: its address (or one of its `locals`) in the same module, or
/// `module.<name>.<output>` of a parent module calling `target`'s module.
pub fn awaits(snapshot: &Snapshot, referrer: &SymbolVersion, target: &SymbolVersion) -> bool {
    let pending: BTreeSet<&str> = referrer
        .refs
        .iter()
        .filter(|e| e.kind == EdgeKind::Unresolved)
        .filter_map(|e| e.to.strip_prefix(UNRESOLVED_PREFIX))
        .collect();
    if pending.is_empty() {
        return false;
    }
    let (Some(rdir), Some(tdir)) = (
        tf_module_of(snapshot, referrer),
        tf_module_of(snapshot, target),
    ) else {
        return false;
    };
    let d = describe(&target.body);
    if rdir == tdir {
        return if d.kind == "locals" {
            locals_defined(&target.body)
                .iter()
                .any(|n| pending.contains(format!("local.{n}").as_str()))
        } else {
            pending.contains(d.display.as_str())
        };
    }
    let Some(output) = d.display.strip_prefix("output.") else {
        return false;
    };
    let view = module_view(snapshot, &rdir);
    pending
        .iter()
        .filter_map(|p| p.strip_prefix("module.")?.split_once('.'))
        .any(|(name, o)| {
            o == output && view.child_dir(snapshot, &rdir, name).as_deref() == Some(tdir.as_str())
        })
}

/// Exact one-hop reverse impact of `target` (see the module docs): every other live HCL
/// symbol with a resolved edge to it, or a baseline edge it satisfies ([`awaits`]).
pub fn impacted(snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
    let declaration = snapshot.symbols.get(target).filter(|t| t.alive);
    snapshot
        .live_symbols()
        .filter(|(sid, sv)| {
            *sid != target
                && sv.language == LANGUAGE
                && (sv
                    .refs
                    .iter()
                    .any(|e| e.kind != EdgeKind::Unresolved && &e.to == target)
                    || declaration.is_some_and(|t| awaits(snapshot, sv, t)))
        })
        .map(|(sid, _)| sid.clone())
        .collect()
}

/// Addresses a validation slice of `symbol` must contain: the last segment of every
/// traversal not yet bound by a stored resolved edge (and the output of a module output).
pub fn seed_patterns(symbol: &SymbolVersion) -> Vec<String> {
    let bound: BTreeSet<&str> = symbol
        .refs
        .iter()
        .filter(|e| e.kind != EdgeKind::Unresolved)
        .map(|e| e.to.as_str())
        .collect();
    let mut out = BTreeSet::new();
    for t in traversals(&symbol.body) {
        let name = match t.address() {
            Some(Address::Decl(a)) => a.rsplit('.').next().map(str::to_string),
            Some(Address::Local(n)) => Some(n),
            None => None,
        };
        let output = t.module_output().map(|(_, o)| o.to_string());
        for n in name.into_iter().chain(output).filter(|n| !n.is_empty()) {
            let s = crate::model::slug(&n);
            if !bound.iter().any(|b| b.contains(&s)) {
                out.insert(n);
            }
        }
    }
    out.into_iter().collect()
}

// ─── Reference scanner ──────────────────────────────────────────────────────────────────
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenKind {
    /// `{` opening a block body.
    Block,
    /// `(`, `[` or an object / `for` expression `{`.
    Expr,
    /// `${` / `%{`.
    Interp,
}

#[derive(Debug)]
struct Scope {
    names: Vec<String>,
    /// Popped once fewer brackets are open, or (`None`) at the directive `endfor`.
    depth: Option<usize>,
}

fn is_open(tok: &Tok) -> bool {
    matches!(tok, Tok::Open(_) | Tok::InterpOpen)
}

fn is_close(tok: &Tok) -> bool {
    matches!(tok, Tok::Close(_) | Tok::InterpClose)
}

/// Index of the bracket closing the one opened at `open`, if balanced.
fn matching(toks: &[Token], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (i, t) in toks.iter().enumerate().skip(open) {
        if is_open(&t.tok) {
            depth += 1;
        } else if is_close(&t.tok) {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(i);
            }
        }
    }
    None
}

fn ident(toks: &[Token], i: usize) -> Option<&str> {
    match toks.get(i).map(|t| &t.tok) {
        Some(Tok::Ident(name)) => Some(name),
        _ => None,
    }
}

fn tok_at(toks: &[Token], i: usize) -> Option<&Tok> {
    toks.get(i).map(|t| &t.tok)
}

/// Names bound by a `for` at `i` (`for k, v in`), or `None` when it is not a `for` header.
fn for_iterators(toks: &[Token], i: usize) -> Option<Vec<String>> {
    let first = ident(toks, i + 1)?;
    match (tok_at(toks, i + 2), ident(toks, i + 3), ident(toks, i + 4)) {
        (Some(Tok::Comma), Some(second), Some("in")) => {
            Some(vec![first.to_string(), second.to_string()])
        }
        _ if ident(toks, i + 2) == Some("in") => Some(vec![first.to_string()]),
        _ => None,
    }
}

/// Iterator names of a `dynamic "<label>" {` block whose `{` is at `open`.
fn dynamic_iterators(toks: &[Token], open: usize) -> Option<Vec<String>> {
    let label = match (
        tok_at(toks, open.checked_sub(1)?),
        ident(toks, open.checked_sub(2)?),
    ) {
        (Some(Tok::Lit(label) | Tok::Ident(label)), Some("dynamic")) => label.clone(),
        _ => return None,
    };
    let mut names = vec![label];
    let close = matching(toks, open).unwrap_or(toks.len());
    let mut depth = 0usize;
    for i in open..close {
        let tok = tok_at(toks, i);
        if tok.is_some_and(is_open) {
            depth += 1;
        } else if tok.is_some_and(is_close) {
            depth = depth.saturating_sub(1);
        } else if depth == 1
            && ident(toks, i) == Some("iterator")
            && tok_at(toks, i + 1) == Some(&Tok::Assign)
            && let Some(name) = ident(toks, i + 2)
        {
            names.push(name.to_string());
        }
    }
    Some(names)
}

/// Attribute names of the traversal rooted at `i` (up to three), skipping `[...]` indexes.
fn traversal_attrs(toks: &[Token], i: usize) -> Vec<String> {
    let mut attrs = Vec::new();
    let mut j = i + 1;
    while attrs.len() < 3 {
        match tok_at(toks, j) {
            Some(Tok::Dot) => match ident(toks, j + 1) {
                Some(name) => {
                    attrs.push(name.to_string());
                    j += 2;
                }
                None => break,
            },
            Some(Tok::Open(b'[')) => match matching(toks, j) {
                Some(close) => j = close + 1,
                None => break,
            },
            _ => break,
        }
    }
    attrs
}

/// Scans a token slice for traversals (see the module docs).
fn scan_refs(toks: &[Token]) -> Vec<Traversal> {
    let mut refs: Vec<Traversal> = Vec::new();
    let mut seen: BTreeSet<Traversal> = BTreeSet::new();
    let mut opens: Vec<OpenKind> = Vec::new();
    let mut scopes: Vec<Scope> = Vec::new();
    let mut skip_meta: Option<usize> = None;
    for (i, token) in toks.iter().enumerate() {
        let prev = i.checked_sub(1).and_then(|p| tok_at(toks, p));
        let in_body = matches!(opens.last(), None | Some(OpenKind::Block));
        match &token.tok {
            Tok::Open(b) => {
                let block =
                    *b == b'{' && in_body && matches!(prev, Some(Tok::Ident(_) | Tok::Lit(_)));
                opens.push(if block {
                    OpenKind::Block
                } else {
                    OpenKind::Expr
                });
                if block && let Some(names) = dynamic_iterators(toks, i) {
                    scopes.push(Scope {
                        names,
                        depth: Some(opens.len()),
                    });
                }
            }
            Tok::InterpOpen => opens.push(OpenKind::Interp),
            Tok::Close(_) | Tok::InterpClose => {
                opens.pop();
                let depth = opens.len();
                scopes.retain(|s| s.depth.is_none_or(|d| d <= depth));
                if skip_meta.is_some_and(|d| depth < d) {
                    skip_meta = None;
                }
            }
            Tok::Newline => {
                if skip_meta == Some(opens.len()) {
                    skip_meta = None;
                }
            }
            Tok::Ident(name) => {
                if prev == Some(&Tok::Dot) {
                    continue;
                }
                if name == "endfor" && prev == Some(&Tok::InterpOpen) {
                    if let Some(pos) = scopes.iter().rposition(|s| s.depth.is_none()) {
                        scopes.remove(pos);
                    }
                    continue;
                }
                if name == "for" {
                    let directive = prev == Some(&Tok::InterpOpen);
                    if (directive || matches!(prev, Some(Tok::Open(b'[' | b'{'))))
                        && let Some(names) = for_iterators(toks, i)
                    {
                        scopes.push(Scope {
                            names,
                            depth: (!directive).then_some(opens.len()),
                        });
                        continue;
                    }
                }
                let attr_start = matches!(prev, None | Some(Tok::Newline | Tok::Open(b'{')));
                if (name == "provider" || name == "providers")
                    && in_body
                    && attr_start
                    && tok_at(toks, i + 1) == Some(&Tok::Assign)
                {
                    skip_meta = Some(opens.len());
                    continue;
                }
                if skip_meta.is_some() || scopes.iter().any(|s| s.names.contains(name)) {
                    continue;
                }
                let attrs = traversal_attrs(toks, i);
                if attrs.is_empty() {
                    continue;
                }
                let mut segments = vec![name.clone()];
                segments.extend(attrs);
                let t = Traversal {
                    segments,
                    line: token.line,
                };
                if seen.insert(t.clone()) {
                    refs.push(t);
                }
            }
            _ => {}
        }
    }
    refs
}

#[derive(Debug)]
struct Block {
    kind: String,
    /// Token range strictly inside the braces.
    body: Range<usize>,
}

/// Top-level `type "label"... { ... }` blocks.
fn top_level_blocks(toks: &[Token]) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut i = 0usize;
    while i < toks.len() {
        if let Some(kind) = ident(toks, i).filter(|_| {
            matches!(
                i.checked_sub(1).and_then(|p| tok_at(toks, p)),
                None | Some(Tok::Newline | Tok::Close(_))
            )
        }) {
            let mut j = i + 1;
            while let Some(Tok::Lit(_) | Tok::Ident(_)) = tok_at(toks, j) {
                j += 1;
            }
            if tok_at(toks, j) == Some(&Tok::Open(b'{')) {
                let close = matching(toks, j).unwrap_or(toks.len());
                blocks.push(Block {
                    kind: kind.to_string(),
                    body: j + 1..close,
                });
                i = close + 1;
                continue;
            }
        }
        if tok_at(toks, i).is_some_and(is_open) {
            i = matching(toks, i).unwrap_or(toks.len()) + 1;
        } else {
            i += 1;
        }
    }
    blocks
}

/// `name = value` attributes directly inside a body: `(name, line, value token range)`.
fn attributes(body: &[Token]) -> Vec<(String, u32, Range<usize>)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < body.len() {
        let at_start = matches!(
            i.checked_sub(1).and_then(|p| tok_at(body, p)),
            None | Some(Tok::Newline)
        );
        if let (true, Some(name), Some(Tok::Assign)) =
            (at_start, ident(body, i), tok_at(body, i + 1))
        {
            let start = i + 2;
            let mut j = start;
            while let Some(tok) = tok_at(body, j) {
                if *tok == Tok::Newline {
                    break;
                }
                j = if is_open(tok) {
                    matching(body, j).unwrap_or(body.len()) + 1
                } else {
                    j + 1
                };
            }
            let end = j.min(body.len());
            out.push((
                name.to_string(),
                body.get(i).map_or(1, |t| t.line),
                start..end,
            ));
            i = end;
            continue;
        }
        if tok_at(body, i).is_some_and(is_open) {
            i = matching(body, i).unwrap_or(body.len()) + 1;
        } else {
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests;

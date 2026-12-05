use super::crate_index::CrateIndex;
use super::{
    MACRO_FIRST, ModKey, Res, TYPE_FIRST, VALUE_FIRST, absolute_prefix, flatten_use, is_type_kind,
};
use crate::model::{DependencyEdge, EdgeKind};
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use std::collections::{BTreeMap, BTreeSet};
use syn::Item;
use syn::visit::{self, Visit};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Ctx {
    Call,
    Value,
    Type,
    Macro,
    Implements,
}

const KEYWORDS: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "dyn", "else", "enum", "extern", "false",
    "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref",
    "return", "static", "struct", "trait", "true", "type", "unsafe", "use", "where", "while",
    "Self",
];

pub(super) struct RefVisitor<'a> {
    pub(super) idx: &'a CrateIndex,
    pub(super) module: ModKey,
    pub(super) self_sym: String,
    pub(super) impl_id: Option<&'a str>,
    pub(super) receiver_bindings: ReceiverBindings,
    pub(super) local_uses: BTreeMap<String, Vec<String>>,
    /// `use path::*;` inside the body (an inline module's `use super::*;`, a fn-local glob).
    pub(super) local_globs: Vec<Vec<String>>,
    pub(super) edges: BTreeSet<DependencyEdge>,
    pub(super) unresolved: BTreeSet<String>,
}

impl RefVisitor<'_> {
    fn add(&mut self, to: &str, kind: EdgeKind) {
        if to != self.self_sym {
            self.edges.insert(DependencyEdge {
                to: to.to_string(),
                kind,
            });
        }
    }

    pub(super) fn record_path(&mut self, path: &syn::Path, ctx: Ctx) {
        let mut segs = absolute_prefix(path.leading_colon.is_some());
        segs.extend(path.segments.iter().map(|s| s.ident.to_string()));
        self.record_segs(segs, ctx);
    }

    fn record_self_member(&mut self, name: &str, ctx: Ctx) {
        let Some(parent) = self.impl_id else { return };
        let preferred: Vec<_> = self.idx.members_named(parent, name, ctx).collect();
        if preferred.is_empty() {
            if let Some(owner) = self.idx.impl_owners.get(parent) {
                self.record_associated(owner, name, ctx);
            }
        } else {
            for item in preferred {
                self.add(&item.sym, Self::associated_edge(ctx));
            }
        }
    }

    fn associated_edge(ctx: Ctx) -> EdgeKind {
        match ctx {
            Ctx::Call => EdgeKind::Calls,
            Ctx::Type => EdgeKind::TypeRef,
            _ => EdgeKind::References,
        }
    }

    fn record_associated(&mut self, owner: &str, name: &str, ctx: Ctx) {
        let idx = self.idx;
        let Some(parents) = idx.impls_of.get(owner) else {
            return;
        };
        let mut inherent = Vec::new();
        let mut trait_members = Vec::new();
        for parent in parents {
            if idx.trait_impls.contains(parent) {
                trait_members.extend(idx.members_named(parent, name, ctx));
            } else {
                inherent.extend(idx.members_named(parent, name, ctx));
            }
        }
        if inherent.is_empty() {
            for item in trait_members {
                self.add(&item.sym, Self::associated_edge(ctx));
            }
            // Old snapshots still store their methods directly on the impl symbol.
            for parent in parents.intersection(&idx.legacy_impls) {
                self.add(parent, Self::associated_edge(ctx));
            }
        } else {
            for item in inherent {
                self.add(&item.sym, Self::associated_edge(ctx));
            }
        }
    }

    fn record_segs(&mut self, mut segs: Vec<String>, ctx: Ctx) {
        if segs.is_empty() {
            return;
        }
        if segs[0] == "Self" {
            if let Some(name) = segs.get(1) {
                self.record_self_member(name, ctx);
            }
            return;
        }
        if let Some(p) = self.local_uses.get(&segs[0]) {
            let mut full = p.clone();
            full.extend(segs.drain(1..));
            segs = full;
        }
        let pref = match ctx {
            Ctx::Call | Ctx::Value => VALUE_FIRST,
            Ctx::Type | Ctx::Implements => TYPE_FIRST,
            Ctx::Macro => MACRO_FIRST,
        };
        let resolved = self
            .idx
            .resolve_path(&self.module, &segs, pref)
            .or_else(|| {
                if matches!(segs[0].as_str(), "" | "crate" | "self" | "super") {
                    return None;
                }
                // Names brought in by a body-local glob (`mod tests { use super::*; … }`).
                self.local_globs.iter().find_map(|g| {
                    let mut full = g.clone();
                    full.extend(segs.iter().cloned());
                    self.idx
                        .resolve_path(&self.module, &full, pref)
                        .filter(|(_, n)| *n > g.len())
                        .map(|(r, n)| (r, n - g.len()))
                })
            });
        let Some((res, n)) = resolved else {
            if segs.len() == 1 && ctx != Ctx::Macro {
                self.unresolved.insert(segs[0].clone());
            }
            return;
        };
        let Res::Item(it) = res else { return };
        if n < segs.len() {
            if is_type_kind(&it.kind) {
                self.add(&it.sym, EdgeKind::TypeRef);
                self.record_associated(&it.sym, &segs[n], ctx);
            }
            return;
        }
        let kind = match ctx {
            Ctx::Implements if it.kind == "trait" => EdgeKind::Implements,
            Ctx::Implements | Ctx::Type => EdgeKind::TypeRef,
            Ctx::Call => EdgeKind::Calls,
            Ctx::Value if is_type_kind(&it.kind) => EdgeKind::TypeRef,
            Ctx::Macro | Ctx::Value => EdgeKind::References,
        };
        self.add(&it.sym, kind);
    }

    /// `syn` cannot see inside macro invocations, so scan their tokens for `a::b::c` paths.
    fn scan_tokens(&mut self, ts: TokenStream) {
        let toks: Vec<TokenTree> = ts.into_iter().collect();
        let mut i = 0;
        let mut prev_dot = false;
        while i < toks.len() {
            match &toks[i] {
                TokenTree::Group(g) => {
                    self.scan_tokens(g.stream());
                    prev_dot = false;
                    i += 1;
                }
                TokenTree::Punct(p) if p.as_char() == '$' => {
                    i += 2;
                    prev_dot = false;
                }
                TokenTree::Punct(p) => {
                    prev_dot = p.as_char() == '.';
                    i += 1;
                }
                TokenTree::Ident(id) => {
                    let mut segs = vec![id.to_string()];
                    let mut j = i + 1;
                    loop {
                        let is_sep = matches!((&toks.get(j), &toks.get(j + 1)),
                            (Some(TokenTree::Punct(a)), Some(TokenTree::Punct(b))) if a.as_char() == ':' && b.as_char() == ':');
                        if is_sep && let Some(TokenTree::Ident(n)) = toks.get(j + 2) {
                            segs.push(n.to_string());
                            j += 3;
                        } else {
                            break;
                        }
                    }
                    let ctx = match toks.get(j) {
                        Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis => {
                            Ctx::Call
                        }
                        Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Brace => Ctx::Type,
                        Some(TokenTree::Punct(p)) if p.as_char() == '!' => Ctx::Macro,
                        _ => Ctx::Value,
                    };
                    let kw = segs.len() == 1 && KEYWORDS.contains(&segs[0].as_str());
                    if !prev_dot && !kw {
                        self.record_segs(segs, ctx);
                    }
                    prev_dot = false;
                    i = j;
                }
                TokenTree::Literal(_) => {
                    prev_dot = false;
                    i += 1;
                }
            }
        }
    }
}

impl<'ast> Visit<'ast> for RefVisitor<'_> {
    fn visit_attribute(&mut self, _: &'ast syn::Attribute) {}

    fn visit_item_use(&mut self, u: &'ast syn::ItemUse) {
        let mut prefix = absolute_prefix(u.leading_colon.is_some());
        let mut pairs = Vec::new();
        let mut globs = Vec::new();
        flatten_use(&u.tree, &mut prefix, &mut pairs, &mut globs);
        for (alias, p) in pairs {
            // A `use` inside a body is itself a reference to the imported item.
            self.record_segs(p.clone(), Ctx::Value);
            self.local_uses.insert(alias, p);
        }
        self.local_globs.extend(globs);
    }

    /// An inline module (`#[cfg(test)] mod tests { use super::*; … }`) is its own scope: paths
    /// inside resolve from the child module (`super::x` is the enclosing file module's `x`), and
    /// its `use`s / globs do not leak out of it.
    fn visit_item_mod(&mut self, m: &'ast syn::ItemMod) {
        let Some((_, items)) = &m.content else {
            return;
        };
        let child = self.module.child(&m.ident.to_string());
        let module = std::mem::replace(&mut self.module, child);
        let uses = std::mem::take(&mut self.local_uses);
        let globs = std::mem::take(&mut self.local_globs);
        for it in items {
            self.visit_item(it);
        }
        self.module = module;
        self.local_uses = uses;
        self.local_globs = globs;
    }

    fn visit_item_fn(&mut self, function: &'ast syn::ItemFn) {
        with_receiver_bindings(self, &function.sig, &function.block, |visitor| {
            visit::visit_item_fn(visitor, function);
        });
    }

    fn visit_impl_item_fn(&mut self, method: &'ast syn::ImplItemFn) {
        with_receiver_bindings(self, &method.sig, &method.block, |visitor| {
            visit::visit_impl_item_fn(visitor, method);
        });
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        if self.receiver_bindings.scopes.is_empty() {
            visit::visit_block(self, block);
            return;
        }
        self.receiver_bindings.scopes.push(BTreeMap::new());
        visit::visit_block(self, block);
        self.receiver_bindings.scopes.pop();
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        // The initializer sees the previous binding. Even an untyped local shadows it afterward.
        visit::visit_local(self, local);
        if let Some((name, ty)) = receiver_binding(&local.pat) {
            record_receiver_binding(self, name, ty);
        }
    }

    fn visit_expr_call(&mut self, c: &'ast syn::ExprCall) {
        if let syn::Expr::Path(p) = &*c.func
            && p.qself.is_none()
        {
            self.record_path(&p.path, Ctx::Call);
            visit::visit_path(self, &p.path);
            for a in &c.args {
                self.visit_expr(a);
            }
            return;
        }
        visit::visit_expr_call(self, c);
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if let syn::Expr::Path(receiver) = &*call.receiver
            && let Some(name) = receiver.path.get_ident()
        {
            let name = name.to_string();
            if name == "self" {
                self.record_self_member(&call.method.to_string(), Ctx::Call);
            } else if let Some(Some(owner)) = self
                .receiver_bindings
                .scopes
                .iter()
                .rev()
                .find_map(|scope| scope.get(&name))
                .cloned()
            {
                self.record_associated(&owner, &call.method.to_string(), Ctx::Call);
            }
        }
        visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_path(&mut self, p: &'ast syn::ExprPath) {
        if p.qself.is_none() {
            self.record_path(&p.path, Ctx::Value);
        }
        visit::visit_expr_path(self, p);
    }

    fn visit_type_path(&mut self, t: &'ast syn::TypePath) {
        if t.qself.is_none() {
            self.record_path(&t.path, Ctx::Type);
        }
        visit::visit_type_path(self, t);
    }

    fn visit_expr_struct(&mut self, s: &'ast syn::ExprStruct) {
        self.record_path(&s.path, Ctx::Type);
        visit::visit_expr_struct(self, s);
    }

    fn visit_pat_struct(&mut self, s: &'ast syn::PatStruct) {
        self.record_path(&s.path, Ctx::Type);
        visit::visit_pat_struct(self, s);
    }

    fn visit_pat_tuple_struct(&mut self, s: &'ast syn::PatTupleStruct) {
        self.record_path(&s.path, Ctx::Type);
        visit::visit_pat_tuple_struct(self, s);
    }

    fn visit_trait_bound(&mut self, b: &'ast syn::TraitBound) {
        self.record_path(&b.path, Ctx::Type);
        visit::visit_trait_bound(self, b);
    }

    fn visit_macro(&mut self, m: &'ast syn::Macro) {
        self.record_path(&m.path, Ctx::Macro);
        self.scan_tokens(m.tokens.clone());
    }
}

#[derive(Default)]
pub(super) struct ReceiverBindings {
    scopes: Vec<BTreeMap<String, Option<String>>>,
    type_parameters: BTreeSet<String>,
    indirect_names: BTreeSet<String>,
}

/// Patterns introduced by match arms, closures and other scopes that the resolver does not
/// model explicitly. An ambiguous name stays unresolved throughout the containing function.
#[derive(Default)]
struct IndirectReceiverBindings(BTreeSet<String>);

impl<'ast> Visit<'ast> for IndirectReceiverBindings {
    fn visit_item(&mut self, _: &'ast Item) {}

    fn visit_pat_ident(&mut self, pat: &'ast syn::PatIdent) {
        self.0.insert(pat.ident.to_string());
        visit::visit_pat_ident(self, pat);
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        if receiver_binding(&local.pat).is_none() {
            self.visit_pat(&local.pat);
        }
        if let Some(init) = &local.init {
            self.visit_expr(&init.expr);
            if let Some((_, diverge)) = &init.diverge {
                self.visit_expr(diverge);
            }
        }
    }
}

fn receiver_binding(pat: &syn::Pat) -> Option<(&syn::Ident, Option<&syn::Type>)> {
    let (pat, ty) = match pat {
        syn::Pat::Type(typed) => (typed.pat.as_ref(), Some(typed.ty.as_ref())),
        _ => (pat, None),
    };
    if let syn::Pat::Ident(binding) = pat
        && binding.subpat.is_none()
    {
        Some((&binding.ident, ty))
    } else {
        None
    }
}

fn declared_receiver_owner(visitor: &RefVisitor<'_>, ty: &syn::Type) -> Option<String> {
    let path = match ty {
        syn::Type::Reference(reference) => {
            return declared_receiver_owner(visitor, &reference.elem);
        }
        syn::Type::Paren(paren) => return declared_receiver_owner(visitor, &paren.elem),
        syn::Type::Group(group) => return declared_receiver_owner(visitor, &group.elem),
        syn::Type::Path(path) if path.qself.is_none() => &path.path,
        _ => return None,
    };
    if let Some(name) = path.get_ident() {
        if name == "Self" {
            return visitor
                .impl_id
                .and_then(|parent| visitor.idx.impl_owners.get(parent))
                .cloned();
        }
        if visitor
            .receiver_bindings
            .type_parameters
            .contains(&name.to_string())
        {
            return None;
        }
    }
    let mut segments = absolute_prefix(path.leading_colon.is_some());
    segments.extend(
        path.segments
            .iter()
            .map(|segment| segment.ident.to_string()),
    );
    if let Some(alias) = visitor.local_uses.get(segments.first()?) {
        segments.splice(..1, alias.iter().cloned());
    }
    let (Res::Item(item), matched) =
        visitor
            .idx
            .resolve_path(&visitor.module, &segments, TYPE_FIRST)?
    else {
        return None;
    };
    (matched == segments.len() && is_type_kind(&item.kind)).then_some(item.sym)
}

fn record_receiver_binding(
    visitor: &mut RefVisitor<'_>,
    name: &syn::Ident,
    ty: Option<&syn::Type>,
) {
    let name = name.to_string();
    if visitor.receiver_bindings.scopes.is_empty()
        || visitor.receiver_bindings.indirect_names.contains(&name)
    {
        return;
    }
    let owner = ty.and_then(|ty| declared_receiver_owner(visitor, ty));
    if let Some(scope) = visitor.receiver_bindings.scopes.last_mut() {
        scope.insert(name, owner);
    }
}

fn with_receiver_bindings(
    visitor: &mut RefVisitor<'_>,
    signature: &syn::Signature,
    body: &syn::Block,
    walk: impl FnOnce(&mut RefVisitor<'_>),
) {
    let mut indirect = IndirectReceiverBindings::default();
    indirect.visit_block(body);
    let bindings = ReceiverBindings {
        scopes: vec![BTreeMap::new()],
        type_parameters: signature
            .generics
            .type_params()
            .map(|param| param.ident.to_string())
            .collect(),
        indirect_names: indirect.0,
    };
    let previous = std::mem::replace(&mut visitor.receiver_bindings, bindings);
    for arg in &signature.inputs {
        if let syn::FnArg::Typed(arg) = arg
            && let Some((name, _)) = receiver_binding(&arg.pat)
        {
            record_receiver_binding(visitor, name, Some(&arg.ty));
        }
    }
    walk(visitor);
    visitor.receiver_bindings = previous;
}

use super::visitor::{Ctx, ReceiverBindings, RefVisitor};
use super::workspace::WorkspaceCrates;
use super::{
    GLOB_FIXPOINT_ROUNDS, Guard, ItemRef, Local, MemoKey, ModInfo, ModKey, Pref, Res, TYPE_FIRST,
    absolute_prefix, aux_package, base_name, build_pkg_siblings, flatten_use, is_inline_mod,
    lib_crate_name, module_key_for_path, normalize_rel, path_attr,
};
use crate::extract::parse_single_item;
use crate::model::{DepOrderEntry, DependencyEdge, Snapshot, SymbolVersion};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use syn::Item;
use syn::visit::Visit;

pub(crate) struct CrateIndex {
    mods: BTreeMap<ModKey, ModInfo>,
    ctr_mod: BTreeMap<String, ModKey>,
    pub(super) impls_of: BTreeMap<String, BTreeSet<String>>,
    pub(super) impl_owners: BTreeMap<String, String>,
    pub(super) impl_members: BTreeMap<String, BTreeMap<String, Vec<ItemRef>>>,
    pub(super) trait_impls: BTreeSet<String>,
    pub(super) legacy_impls: BTreeSet<String>,
    /// Crate key -> extern crate name -> the library's root module.
    ext: BTreeMap<String, BTreeMap<String, ModKey>>,
    /// Container ID -> sibling crate-root containers in the same Cargo package (star topology),
    /// emitted in `dep_order` with `side_effect_only: true` so closure slices pull in every
    /// target declared by the package's `Cargo.toml` (#137).
    pkg_siblings: BTreeMap<String, Vec<String>>,
    /// `(module, name, preference)` -> lookup result, for every lookup that hit no cycle cut.
    /// Repeated lookups of the same name (`String`, `Option`, a missing std name, ...) from the
    /// same module are answered once per index.
    memo: RefCell<BTreeMap<MemoKey, Option<Res>>>,
    /// Module visits by uncached lookups (tests assert the resolver's work is bounded).
    #[cfg(test)]
    pub(super) probes: std::cell::Cell<usize>,
}

impl CrateIndex {
    /// `O(S log S)` in the number of symbols plus one memoized lookup per distinct
    /// `(module, name)`: symbols are grouped by container once, glob targets are resolved once
    /// per module, and no lookup visits a module twice.
    #[cfg(test)]
    pub(crate) fn build(snap: &Snapshot) -> Self {
        Self::build_in(snap, None)
    }

    /// Build the name index for an import, including workspace dependencies when present.
    #[cfg(test)]
    pub(crate) fn build_in(snap: &Snapshot, root: Option<&Path>) -> Self {
        Self::build_cached(snap, root, &mut crate::check::MetaCache::default())
    }

    /// Reuse the adapter's Cargo metadata cache when re-analyzing edited symbols.
    pub(crate) fn build_cached(
        snap: &Snapshot,
        root: Option<&Path>,
        state: &mut crate::check::MetaCache,
    ) -> Self {
        let workspace = root.and_then(|root| WorkspaceCrates::load(snap, root, state));
        let mut idx = CrateIndex {
            mods: BTreeMap::new(),
            ctr_mod: BTreeMap::new(),
            impls_of: BTreeMap::new(),
            impl_owners: BTreeMap::new(),
            impl_members: BTreeMap::new(),
            trait_impls: BTreeSet::new(),
            legacy_impls: BTreeSet::new(),
            ext: BTreeMap::new(),
            pkg_siblings: BTreeMap::new(),
            memo: RefCell::new(BTreeMap::new()),
            #[cfg(test)]
            probes: std::cell::Cell::new(0),
        };
        let mut by_ctr = snap.live_symbols_by_container();
        for symbols in by_ctr.values_mut() {
            symbols.sort_by_key(|symbol| (symbol.order_rank, &symbol.symbol_id));
        }
        let ctr_syms = |cid: &str| by_ctr.get(cid).map(Vec::as_slice).unwrap_or_default();
        let path_to_ctr: BTreeMap<&str, &str> = snap
            .containers
            .values()
            .filter(|c| c.language == "rust")
            .map(|c| (c.path_meta.as_str(), c.container_id.as_str()))
            .collect();

        // Pass 1: default module keys from file paths, plus `#[path = ".."]` overrides.
        for c in snap.containers.values().filter(|c| c.language == "rust") {
            let key = workspace.as_ref().map_or_else(
                || module_key_for_path(&c.path_meta),
                |workspace| workspace.module_key(&c.path_meta),
            );
            idx.ctr_mod.insert(c.container_id.clone(), key);
        }
        let libraries = workspace
            .as_ref()
            .map(|workspace| workspace.library_keys(&path_to_ctr, &idx.ctr_mod))
            .unwrap_or_default();
        for c in snap.containers.values().filter(|c| c.language == "rust") {
            let parent = idx.ctr_mod[&c.container_id].clone();
            for sv in ctr_syms(&c.container_id) {
                // Only a `#[path]` attribute on an out-of-line module re-keys it: rule out the
                // common inline modules (whole test modules) without a full parse.
                if sv.kind != "mod" || !sv.body.contains("path") || is_inline_mod(&sv.body) {
                    continue;
                }
                let Ok(Item::Mod(m)) = parse_single_item(&sv.body) else {
                    continue;
                };
                if m.content.is_some() {
                    continue;
                }
                if let Some(p) = path_attr(&m.attrs) {
                    let dir = c.path_meta.rsplit_once('/').map_or("", |(d, _)| d);
                    let target = normalize_rel(&if dir.is_empty() {
                        p
                    } else {
                        format!("{dir}/{p}")
                    });
                    if let Some(cid) = path_to_ctr.get(target.as_str()) {
                        idx.ctr_mod
                            .insert(cid.to_string(), parent.child(&m.ident.to_string()));
                    }
                }
            }
        }
        // A package with both `src/lib.rs` and `src/main.rs` builds two crates: the binary root
        // gets its own key and reaches the library by crate name (below).
        for c in snap.containers.values().filter(|c| c.language == "rust") {
            if let Some(pkg) = c.path_meta.strip_suffix("src/main.rs")
                && (pkg.is_empty() || pkg.ends_with('/'))
                && (path_to_ctr.contains_key(format!("{pkg}src/lib.rs").as_str())
                    || libraries
                        .values()
                        .any(|(_, library)| idx.ctr_mod.get(&c.container_id) == Some(library)))
            {
                idx.ctr_mod.insert(
                    c.container_id.clone(),
                    ModKey {
                        krate: c.path_meta.clone(),
                        path: Vec::new(),
                    },
                );
            }
        }
        for (cid, key) in &idx.ctr_mod {
            idx.mods.entry(key.clone()).or_default().ctr = Some(cid.clone());
        }
        // Test / example / bench / binary crates see their package's library under its crate
        // name (`use my_crate::f;`, `my_crate::f()`).
        let krates: BTreeSet<String> = idx.ctr_mod.values().map(|k| k.krate.clone()).collect();
        let mut names: BTreeMap<String, Option<String>> = BTreeMap::new();
        for krate in krates {
            let Some(pkg) = aux_package(&krate) else {
                continue;
            };
            let lib = ModKey {
                krate: if pkg.is_empty() {
                    "src".to_string()
                } else {
                    format!("{pkg}/src")
                },
                path: Vec::new(),
            };
            let lib_file = format!("{}/lib.rs", lib.krate);
            if !path_to_ctr.contains_key(lib_file.as_str()) {
                continue;
            }
            let name = names
                .entry(pkg.clone())
                .or_insert_with(|| lib_crate_name(&pkg, root))
                .clone();
            if let Some(name) = name {
                idx.ext.entry(krate).or_default().insert(name, lib);
            }
        }
        if let Some(workspace) = &workspace {
            workspace.add_externs(snap, &idx.ctr_mod, &libraries, &mut idx.ext);
        }

        // Pass 2: items, child modules and `use` imports.
        for c in snap.containers.values().filter(|c| c.language == "rust") {
            let key = idx.ctr_mod[&c.container_id].clone();
            let mut child_order = Vec::new();
            let mut children = BTreeMap::new();
            let mut items: BTreeMap<String, Vec<ItemRef>> = BTreeMap::new();
            for sv in ctr_syms(&c.container_id) {
                let item = ItemRef {
                    sym: sv.symbol_id.clone(),
                    kind: sv.kind.clone(),
                    namespace: sv.namespace.clone(),
                };
                let name = base_name(&sv.display_name).to_string();
                if let Some(parent) = &sv.parent_id {
                    idx.impl_members
                        .entry(parent.clone())
                        .or_default()
                        .entry(name)
                        .or_default()
                        .push(item);
                    continue;
                }
                items.entry(name).or_default().push(item);
                if sv.kind == "mod" {
                    let name = base_name(&sv.display_name).to_string();
                    let child = key.child(&name);
                    if let Some(cc) = idx.mods.get(&child).and_then(|m| m.ctr.clone()) {
                        child_order.push(cc);
                    }
                    children.insert(name, child);
                }
            }
            let mut uses = BTreeMap::new();
            let mut use_order = Vec::new();
            let mut globs = Vec::new();
            for imp in &c.external_imports {
                let Ok(file) = syn::parse_file(imp) else {
                    continue;
                };
                for it in &file.items {
                    let mut pairs = Vec::new();
                    match it {
                        Item::Use(u) => {
                            let mut prefix = absolute_prefix(u.leading_colon.is_some());
                            flatten_use(&u.tree, &mut prefix, &mut pairs, &mut globs);
                        }
                        Item::ExternCrate(ext) => {
                            let name = ext.ident.to_string();
                            let alias = ext
                                .rename
                                .as_ref()
                                .map_or_else(|| name.clone(), |(_, alias)| alias.to_string());
                            let path = if name == "self" {
                                vec!["crate".to_string()]
                            } else {
                                vec![String::new(), name]
                            };
                            pairs.push((alias, path));
                        }
                        _ => continue,
                    }
                    for (alias, path) in pairs {
                        if alias != "_" {
                            uses.insert(alias, path.clone());
                        }
                        use_order.push(path);
                    }
                }
            }
            for g in &globs {
                use_order.push(g.clone());
            }
            let info = idx.mods.entry(key).or_default();
            info.items = items;
            info.child_mods = children;
            info.child_order = child_order;
            info.uses = uses;
            info.use_order = use_order;
            info.globs = globs;
        }
        idx.resolve_glob_targets();
        idx.pkg_siblings = build_pkg_siblings(snap, root, &idx.mods);

        // Pass 3: impl blocks indexed by their self type (for `Type::assoc` edges).
        for c in snap.containers.values().filter(|c| c.language == "rust") {
            let key = idx.ctr_mod[&c.container_id].clone();
            for sv in ctr_syms(&c.container_id) {
                if sv.kind != "impl" {
                    continue;
                }
                let Ok(Item::Impl(i)) = parse_single_item(&sv.body) else {
                    continue;
                };
                if i.trait_.is_some() {
                    idx.trait_impls.insert(sv.symbol_id.clone());
                }
                if !i.items.is_empty() && !idx.impl_members.contains_key(&sv.symbol_id) {
                    idx.legacy_impls.insert(sv.symbol_id.clone());
                }
                if let syn::Type::Path(tp) = &*i.self_ty
                    && tp.qself.is_none()
                {
                    let mut segs = absolute_prefix(tp.path.leading_colon.is_some());
                    segs.extend(tp.path.segments.iter().map(|s| s.ident.to_string()));
                    if let Some((Res::Item(it), n)) =
                        idx.resolve(&key, &segs, TYPE_FIRST, &mut Guard::default())
                        && n == segs.len()
                    {
                        idx.impl_owners.insert(sv.symbol_id.clone(), it.sym.clone());
                        idx.impls_of
                            .entry(it.sym)
                            .or_default()
                            .insert(sv.symbol_id.clone());
                    }
                }
            }
        }
        idx
    }

    /// Resolve every module's glob paths to target modules, iterating to a fixed point because a
    /// glob path may itself be reached through another glob (each round sees the previous one).
    fn resolve_glob_targets(&mut self) {
        let keys: Vec<ModKey> = self.mods.keys().cloned().collect();
        for _ in 0..GLOB_FIXPOINT_ROUNDS {
            self.memo.borrow_mut().clear();
            let round: Vec<Vec<ModKey>> = keys
                .iter()
                .map(|k| {
                    let mut targets: Vec<ModKey> = Vec::new();
                    for g in &self.mods[k].globs {
                        if let Some((Res::Mod(gm), n)) =
                            self.resolve(k, g, TYPE_FIRST, &mut Guard::default())
                            && n == g.len()
                            && gm != *k
                            && !targets.contains(&gm)
                        {
                            targets.push(gm);
                        }
                    }
                    targets
                })
                .collect();
            let mut changed = false;
            for (k, targets) in keys.iter().zip(round) {
                if let Some(info) = self.mods.get_mut(k)
                    && info.glob_mods != targets
                {
                    info.glob_mods = targets;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        self.memo.borrow_mut().clear();
    }

    /// Look `name` up in module `m`: its items, child modules and explicit `use`s, then (in
    /// declaration order, depth first) the modules its globs import. Each module is visited at
    /// most once, so glob cycles (`a::*` <-> `b::*`) and dense glob meshes stay `O(modules)`.
    fn lookup_in(&self, m: &ModKey, name: &str, pref: Pref, g: &mut Guard) -> Option<Res> {
        let key: MemoKey = (m.clone(), name.to_string(), pref[0]);
        if let Some(r) = self.memo.borrow().get(&key) {
            return r.clone();
        }
        let outer_cut = std::mem::replace(&mut g.cut, false);
        let r = self.lookup_uncached(m, name, pref, g);
        if !g.cut {
            self.memo.borrow_mut().insert(key, r.clone());
        }
        g.cut |= outer_cut;
        r
    }

    fn lookup_uncached(&self, m: &ModKey, name: &str, pref: Pref, g: &mut Guard) -> Option<Res> {
        let mut seen: BTreeSet<&ModKey> = BTreeSet::new();
        let mut stack: Vec<&ModKey> = vec![m];
        while let Some(cur) = stack.pop() {
            if !seen.insert(cur) {
                continue;
            }
            let Some(info) = self.mods.get(cur) else {
                continue;
            };
            #[cfg(test)]
            self.probes.set(self.probes.get() + 1);
            match self.lookup_local(cur, info, name, pref, g) {
                Local::Found(r) => return Some(r),
                Local::Stop => {}
                Local::Continue => {
                    stack.extend(info.glob_mods.iter().rev().filter(|gm| !seen.contains(gm)));
                }
            }
        }
        None
    }

    fn lookup_local(
        &self,
        m: &ModKey,
        info: &ModInfo,
        name: &str,
        pref: Pref,
        g: &mut Guard,
    ) -> Local {
        if let Some(cands) = info.items.get(name) {
            for ns in pref {
                if let Some(it) = cands.iter().find(|c| c.namespace == *ns && c.kind != "mod") {
                    return Local::Found(Res::Item(it.clone()));
                }
            }
            if let Some(it) = cands.iter().find(|c| c.kind != "mod") {
                return Local::Found(Res::Item(it.clone()));
            }
        }
        if let Some(k) = info.child_mods.get(name) {
            return Local::Found(Res::Mod(k.clone()));
        }
        if let Some(p) = info.uses.get(name) {
            let active = (m.clone(), name.to_string());
            if !g.active.insert(active.clone()) {
                g.cut = true;
                return Local::Stop;
            }
            let r = self.resolve(m, p, pref, g);
            g.active.remove(&active);
            return match r {
                Some((r, n)) if n == p.len() => Local::Found(r),
                _ => Local::Stop,
            };
        }
        Local::Continue
    }

    /// Resolve `segs` from module `from`. Returns the resolution and how many segments it
    /// consumed (fewer than `segs.len()` when the path continues into an item, e.g. `Type::new`).
    fn resolve(
        &self,
        from: &ModKey,
        segs: &[String],
        pref: Pref,
        g: &mut Guard,
    ) -> Option<(Res, usize)> {
        let first = segs.first()?.as_str();
        let step_pref = |i: usize| {
            if i + 1 == segs.len() {
                pref
            } else {
                TYPE_FIRST
            }
        };
        let extern_root = |name: &str| {
            self.ext
                .get(&from.krate)
                .and_then(|names| names.get(name))
                .cloned()
                .map(Res::Mod)
        };
        let (mut cur, mut i) = match first {
            "" => (extern_root(segs.get(1)?)?, 2),
            "crate" => (Res::Mod(from.root()), 1),
            "self" => (Res::Mod(from.clone()), 1),
            "super" => (Res::Mod(from.parent()?), 1),
            "Self" => return None,
            name => (
                self.lookup_in(from, name, step_pref(0), g)
                    .or_else(|| extern_root(name))?,
                1,
            ),
        };
        while i < segs.len() {
            let Res::Mod(m) = &cur else { break };
            let next = match segs[i].as_str() {
                "super" => Res::Mod(m.parent()?),
                "self" => Res::Mod(m.clone()),
                name => self.lookup_in(m, name, step_pref(i), g)?,
            };
            cur = next;
            i += 1;
        }
        Some((cur, i))
    }

    /// Top-level resolution with a fresh cycle guard.
    pub(super) fn resolve_path(
        &self,
        from: &ModKey,
        segs: &[String],
        pref: Pref,
    ) -> Option<(Res, usize)> {
        self.resolve(from, segs, pref, &mut Guard::default())
    }

    fn ctr_of_sym<'a>(snap: &'a Snapshot, sym: &str) -> Option<&'a str> {
        snap.symbols.get(sym).map(|s| s.container_id.as_str())
    }

    /// Ordered dependency containers: parent module, declared child modules (both
    /// `side_effect_only`, so any closure slice pulls in the whole crate for `cargo check`), then
    /// containers of resolved `use` targets.
    pub(crate) fn dep_order(&self, snap: &Snapshot, container_id: &str) -> Vec<DepOrderEntry> {
        let mut out: Vec<DepOrderEntry> = Vec::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        seen.insert(container_id.to_string());
        let mut push = |cid: &str, side: bool, out: &mut Vec<DepOrderEntry>| {
            if seen.insert(cid.to_string()) {
                out.push(DepOrderEntry {
                    container_id: cid.to_string(),
                    side_effect_only: side,
                });
            }
        };
        let Some(key) = self.ctr_mod.get(container_id) else {
            return out;
        };
        let mut anc = key.parent();
        while let Some(p) = anc {
            if let Some(c) = self.mods.get(&p).and_then(|m| m.ctr.as_deref()) {
                push(c, true, &mut out);
                break;
            }
            anc = p.parent();
        }
        let Some(info) = self.mods.get(key) else {
            return out;
        };
        for c in &info.child_order {
            push(c, true, &mut out);
        }
        for p in &info.use_order {
            match self.resolve_path(key, p, TYPE_FIRST) {
                Some((Res::Mod(m), _)) => {
                    if let Some(c) = self.mods.get(&m).and_then(|mi| mi.ctr.clone()) {
                        push(&c, false, &mut out);
                    }
                }
                Some((Res::Item(it), _)) => {
                    if let Some(c) = Self::ctr_of_sym(snap, &it.sym) {
                        let c = c.to_string();
                        push(&c, false, &mut out);
                    }
                }
                None => {}
            }
        }
        // Stdio analysis starts with the current container's closure. Pull in declared
        // workspace dependencies even before any symbol in this crate references them.
        if key.path.is_empty()
            && let Some(externs) = self.ext.get(&key.krate)
        {
            for library in externs.values() {
                if let Some(cid) = self.mods.get(library).and_then(|info| info.ctr.as_deref()) {
                    push(cid, true, &mut out);
                }
            }
        }
        if let Some(siblings) = self.pkg_siblings.get(container_id) {
            for cid in siblings {
                push(cid, true, &mut out);
            }
        }
        out
    }

    pub(super) fn members_named(
        &self,
        parent: &str,
        name: &str,
        ctx: Ctx,
    ) -> impl Iterator<Item = &ItemRef> {
        self.impl_members
            .get(parent)
            .and_then(|items| items.get(name))
            .into_iter()
            .flatten()
            .filter(move |item| match ctx {
                Ctx::Call => item.kind == "function",
                Ctx::Type => item.namespace == "type",
                Ctx::Value => item.namespace == "value",
                Ctx::Implements | Ctx::Macro => false,
            })
    }

    /// Resolved outgoing edges of one symbol body.
    pub(crate) fn refs_for(&self, sv: &SymbolVersion) -> (Vec<DependencyEdge>, BTreeSet<String>) {
        let Some(key) = self.ctr_mod.get(&sv.container_id) else {
            return (Vec::new(), BTreeSet::new());
        };
        let impl_id = sv
            .parent_id
            .as_deref()
            .or_else(|| (sv.kind == "impl").then_some(sv.symbol_id.as_str()));
        let mut v = RefVisitor {
            idx: self,
            module: key.clone(),
            self_sym: sv.symbol_id.clone(),
            impl_id,
            receiver_bindings: ReceiverBindings::default(),
            local_uses: BTreeMap::new(),
            local_globs: Vec::new(),
            edges: BTreeSet::new(),
            unresolved: BTreeSet::new(),
        };
        if sv.parent_id.is_some() {
            if let Ok(item) = syn::parse_str::<syn::ImplItem>(&sv.body) {
                v.visit_impl_item(&item);
            }
        } else if let Ok(item) = parse_single_item(&sv.body) {
            if let Item::Impl(i) = &item
                && let Some((path, _)) = &i.trait_
            {
                v.record_path(path, Ctx::Implements);
                if !v
                    .edges
                    .iter()
                    .any(|e| e.kind == crate::model::EdgeKind::Implements)
                {
                    let target = self
                        .impl_owners
                        .get(&sv.symbol_id)
                        .unwrap_or(&sv.symbol_id)
                        .clone();
                    v.edges.insert(DependencyEdge {
                        to: target,
                        kind: crate::model::EdgeKind::TraitImpl,
                    });
                }
            }
            v.visit_item(&item);
        }
        (v.edges.into_iter().collect(), v.unresolved)
    }
}

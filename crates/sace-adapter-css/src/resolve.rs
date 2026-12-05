//! Resolution of item facts against a snapshot into `EdgeKind::References` dependency edges:
//! `var(--x)` -> the custom property's definers, `animation(-name)` -> `@keyframes`,
//! `@include` -> `@mixin`, `@extend` -> the placeholder / class, `$x` / `@x` -> the variable,
//! `@use` / `@forward` / `@import` -> the imported stylesheet's first symbol.
//!
//! Names resolve in tiers (same file, then the transitive import closure, then any live
//! stylesheet symbol) and link to every definer of the first non-empty tier. Resolution is
//! deliberately soft: an unknown name simply has no edge (custom properties and classes are
//! routinely defined outside the stylesheet graph).

use crate::LANGUAGE;
use crate::model::{Cat, Facts, Import, parse_surface};
use crate::scan::Dialect;
use sace_model::{DependencyEdge, EdgeKind, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// Upper bound on edges created for one used name (a token defined in many themes).
const MAX_DEFINERS: usize = 16;

/// Upper bound on containers visited by one import closure walk.
const MAX_CLOSURE: usize = 256;

/// Name / path index over the live stylesheet symbols of a snapshot (built from contracts).
#[derive(Debug)]
pub(crate) struct Index<'a> {
    snap: &'a Snapshot,
    defs: BTreeMap<(Cat, String), BTreeSet<(&'a str, &'a str)>>,
    paths: BTreeMap<&'a str, &'a str>,
    imports: BTreeMap<&'a str, Vec<Import>>,
}

/// `a/./b/../c` -> `a/c`; `None` when `..` climbs above the repository root.
fn normalize_path(p: &str) -> Option<String> {
    let mut out: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop()?;
            }
            s => out.push(s),
        }
    }
    Some(out.join("/"))
}

impl<'a> Index<'a> {
    pub(crate) fn new(snap: &'a Snapshot) -> Self {
        let mut paths = BTreeMap::new();
        for (cid, c) in &snap.containers {
            if c.language == LANGUAGE {
                paths.insert(c.path_meta.as_str(), cid.as_str());
            }
        }
        let mut defs: BTreeMap<(Cat, String), BTreeSet<(&str, &str)>> = BTreeMap::new();
        let mut imports: BTreeMap<&str, Vec<Import>> = BTreeMap::new();
        for (sid, sv) in snap.live_symbols() {
            if sv.language != LANGUAGE {
                continue;
            }
            let (d, imps) = parse_surface(&sv.contract.surface);
            for key in d {
                defs.entry(key)
                    .or_default()
                    .insert((sv.container_id.as_str(), sid.as_str()));
            }
            if !imps.is_empty() {
                imports
                    .entry(sv.container_id.as_str())
                    .or_default()
                    .extend(imps);
            }
        }
        Self {
            snap,
            defs,
            paths,
            imports,
        }
    }

    fn path_of(&self, cid: &str) -> &'a str {
        self.snap
            .containers
            .get(cid)
            .map_or("", |c| c.path_meta.as_str())
    }

    /// First live member (by `(order_rank, symbol_id)`) of container `cid`.
    fn first_member(&self, cid: &str) -> Option<&'a SymbolId> {
        let ctr = self.snap.containers.get(cid)?;
        ctr.members
            .iter()
            .filter_map(|id| self.snap.symbols.get(id))
            .filter(|sv| sv.alive && sv.container_id == cid)
            .min_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)))
            .map(|sv| &sv.symbol_id)
    }

    /// Container an `@use` / `@forward` / `@import` `target` written in `from_path` loads:
    /// relative to the importing file first, then to the repository root, trying Sass partials
    /// (`_name`), every stylesheet extension and `_index` / `index` files.
    pub(crate) fn resolve_path(&self, from_path: &str, target: &str) -> Option<&'a str> {
        let t = target.trim().split(['?', '#']).next().unwrap_or_default();
        let external = t.is_empty()
            || t.starts_with("sass:")
            || t.contains("://")
            || t.starts_with("//")
            || t.starts_with('~')
            || t.starts_with("data:");
        if external {
            return None;
        }
        let dir = from_path.rsplit_once('/').map_or("", |(d, _)| d);
        let mut bases = Vec::new();
        if let Some(rel) = normalize_path(&format!("{dir}/{t}")) {
            bases.push(rel);
        }
        if let Some(root) = normalize_path(t) {
            bases.push(root);
        }
        for base in bases {
            let (parent, name) = match base.rsplit_once('/') {
                Some((p, n)) => (format!("{p}/"), n.to_string()),
                None => (String::new(), base.clone()),
            };
            let mut cands = Vec::new();
            if Dialect::from_path(&name).is_some() {
                cands.push(base.clone());
                cands.push(format!("{parent}_{name}"));
            } else {
                for ext in ["scss", "sass", "css", "less"] {
                    cands.push(format!("{base}.{ext}"));
                    cands.push(format!("{parent}_{name}.{ext}"));
                    cands.push(format!("{base}/_index.{ext}"));
                    cands.push(format!("{base}/index.{ext}"));
                }
            }
            if let Some(cid) = cands.iter().find_map(|c| self.paths.get(c.as_str())) {
                return Some(cid);
            }
        }
        None
    }

    /// Containers transitively imported by `roots` (excluding nothing; bounded).
    fn closure(&self, roots: &[&'a str]) -> BTreeSet<&'a str> {
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        let mut todo: Vec<&str> = roots.to_vec();
        while let Some(cid) = todo.pop() {
            if seen.len() >= MAX_CLOSURE || !seen.insert(cid) {
                continue;
            }
            let from = self.path_of(cid);
            for imp in self.imports.get(cid).map(Vec::as_slice).unwrap_or_default() {
                if let Some(t) = self.resolve_path(from, &imp.target) {
                    todo.push(t);
                }
            }
        }
        seen
    }

    fn default_alias(target: &str) -> String {
        let name = target.rsplit(['/', ':']).next().unwrap_or(target);
        let name = name.strip_prefix('_').unwrap_or(name);
        name.split('.').next().unwrap_or(name).to_string()
    }

    fn composition_container(&self, from: &str, target: &str) -> Option<&'a str> {
        if target.starts_with('/') {
            return None;
        }
        let dir = from.rsplit_once('/').map_or("", |(dir, _)| dir);
        let path = normalize_path(&format!("{dir}/{target}"))?;
        self.paths.get(path.as_str()).copied()
    }

    fn namespace_target(&self, from: &str, imports: &[&Import], ns: &str) -> Option<&'a str> {
        let module = imports
            .iter()
            .find(|imp| imp.alias.as_deref() == Some(ns))
            .or_else(|| {
                imports
                    .iter()
                    .find(|imp| imp.alias.is_none() && Self::default_alias(&imp.target) == ns)
            })?;
        self.resolve_path(from, &module.target)
    }

    /// Dependency edges of `sv` whose current body has `facts`.
    pub(crate) fn edges(&self, sv: &SymbolVersion, facts: &Facts) -> BTreeSet<DependencyEdge> {
        let cid = sv.container_id.as_str();
        let from = self.path_of(cid);
        let mut out = BTreeSet::new();
        let mut edge = |to: &str| {
            if to != sv.symbol_id {
                out.insert(DependencyEdge {
                    to: to.to_string(),
                    kind: EdgeKind::References,
                });
            }
        };
        // Imports of the whole file (other members) plus this body's own (it may be staged).
        let mut file_imports: Vec<&Import> = self
            .imports
            .get(cid)
            .map(|v| v.iter().collect())
            .unwrap_or_default();
        file_imports.extend(facts.imports.iter());
        let mut direct: Vec<&str> = Vec::new();
        for imp in &file_imports {
            if let Some(t) = self.resolve_path(from, &imp.target)
                && t != cid
            {
                direct.push(t);
            }
        }
        for imp in &facts.imports {
            if let Some(t) = self.resolve_path(from, &imp.target)
                && t != cid
                && let Some(first) = self.first_member(t)
            {
                edge(first);
            }
        }
        for (class, target) in &facts.compositions {
            let scope = target
                .as_deref()
                .map_or(Some(cid), |path| self.composition_container(from, path));
            if let Some(definers) = self.defs.get(&(Cat::Class, class.clone())) {
                for (container, symbol) in definers {
                    if Some(*container) == scope {
                        edge(symbol);
                    }
                }
            }
        }
        let mut closure: Option<BTreeSet<&str>> = None;
        for (cat, name) in &facts.uses {
            let (ns, bare) = match name.rsplit_once('.') {
                Some((ns, bare))
                    if matches!(cat, Cat::Variable | Cat::Function | Cat::Mixin)
                        && !ns.is_empty() =>
                {
                    (Some(ns), bare)
                }
                _ => (None, name.as_str()),
            };
            let definers = self.defs.get(&(*cat, bare.to_string()));
            let others: Vec<&(&str, &str)> = definers
                .into_iter()
                .flatten()
                .filter(|(_, s)| *s != sv.symbol_id)
                .collect();
            let mut pick: Vec<&str> = Vec::new();
            if let Some(target) = ns.and_then(|ns| self.namespace_target(from, &file_imports, ns)) {
                pick.extend(others.iter().filter(|(c, _)| *c == target).map(|(_, s)| *s));
                if pick.is_empty() {
                    let scope = self.closure(&[target]);
                    pick.extend(
                        others
                            .iter()
                            .filter(|(c, _)| scope.contains(c))
                            .map(|(_, s)| *s),
                    );
                }
                if pick.is_empty()
                    && let Some(first) = self.first_member(target)
                {
                    edge(first);
                }
            }
            if pick.is_empty() {
                pick = others
                    .iter()
                    .filter(|(c, _)| *c == cid)
                    .map(|(_, s)| *s)
                    .collect();
            }
            if pick.is_empty() && !direct.is_empty() {
                let scope = closure.get_or_insert_with(|| self.closure(&direct));
                pick = others
                    .iter()
                    .filter(|(c, _)| scope.contains(c))
                    .map(|(_, s)| *s)
                    .collect();
            }
            if pick.is_empty() {
                pick = others.iter().map(|(_, s)| *s).collect();
            }
            for s in pick.into_iter().take(MAX_DEFINERS) {
                edge(s);
            }
        }
        out
    }
}

//! Resolution of one symbol's [`Facts`] into SACE edges, contract and doc against a snapshot.
//!
//! Same-document id references resolve to the sibling symbol that defines the id. Local URLs,
//! Blade views (`@extends`, `@include`, `<x-component>`) and Blade section / stack fills
//! resolve to symbols of other HTML containers when those containers are in the snapshot;
//! everything else becomes a deterministic `EdgeKind::Unresolved` key (`html-ref:...`,
//! `blade-view:...`, `blade-route:...`, `html-class:...`, `html-idref:...`), so a closure slice
//! that lacks the target never invents or drops a resolved edge.

use crate::dialect::Dialect;
use crate::facts::Facts;
use crate::partition::{Part, PartKind, Partition};
use sace_model::{
    ContainerId, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolId, SymbolVersion,
};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};

/// Lazily cached lookup tables over one snapshot (one import, or one tx overlay).
#[derive(Debug)]
pub struct Index<'a> {
    snap: &'a Snapshot,
    by_path: BTreeMap<&'a str, &'a ContainerId>,
    facts: RefCell<BTreeMap<SymbolId, Facts>>,
}

impl<'a> Index<'a> {
    pub fn new(snap: &'a Snapshot) -> Self {
        let by_path = snap
            .containers
            .iter()
            .filter(|(_, c)| c.language == crate::LANGUAGE)
            .map(|(cid, c)| (c.path_meta.as_str(), cid))
            .collect();
        Self {
            snap,
            by_path,
            facts: RefCell::new(BTreeMap::new()),
        }
    }

    /// Dialect of container `cid` (by its path; HTML when unknown).
    pub fn dialect(&self, cid: &str) -> Dialect {
        self.snap
            .containers
            .get(cid)
            .and_then(|c| Dialect::from_path(&c.path_meta))
            .unwrap_or(Dialect::Html)
    }

    /// Facts of `sv`'s current body (cached by container + body content: a staged symbol
    /// may still carry the `body_hash` of its previous body while it is analysed).
    pub fn facts_of(&self, sv: &SymbolVersion) -> Facts {
        let key = format!(
            "{}\0{}",
            sv.container_id,
            sace_model::sha256_hex(sv.body.as_bytes())
        );
        if let Some(f) = self.facts.borrow().get(&key) {
            return f.clone();
        }
        let f = Facts::of(&sv.body, self.dialect(&sv.container_id));
        self.facts.borrow_mut().insert(key, f.clone());
        f
    }

    /// Shape of `sv` (`wrapper` for preamble / markup / epilogue, else the block's folded tag
    /// or lowercase directive name), or `Err((line, why))` when the body does not hold exactly
    /// the one block its kind promises.
    pub fn shape(sv: &SymbolVersion, dialect: Dialect) -> Result<String, (u32, String)> {
        let block_kind = PartKind::from_kind(&sv.kind).is_some_and(PartKind::is_block);
        let p = Partition::new(&sv.body, dialect);
        let blocks: Vec<&Part> = p.parts.iter().filter(|x| x.kind.is_block()).collect();
        match (block_kind, blocks.as_slice()) {
            (false, []) => Ok("wrapper".into()),
            (false, [first, ..]) => Err((
                p.lexed.line_of(first.head),
                format!(
                    "a `{}` symbol must not contain a top-level block, found `{}`",
                    sv.kind, first.name
                ),
            )),
            (true, [only]) => Ok(only.shape.clone()),
            (true, []) => Err((
                1,
                format!(
                    "a `{}` symbol must contain one top-level block, found none",
                    sv.kind
                ),
            )),
            (true, [_, second, ..]) => Err((
                p.lexed.line_of(second.head),
                format!(
                    "body holds a second top-level block `{}` (line {}): one block per symbol",
                    second.name,
                    p.lexed.line_of(second.head)
                ),
            )),
        }
    }

    /// Live members of container `cid` in projection order `(order_rank, symbol_id)`.
    pub fn members<'s>(snap: &'s Snapshot, cid: &str) -> Vec<&'s SymbolVersion> {
        let mut seen = BTreeSet::new();
        let mut out = snap.live_symbols_in_container(cid);
        out.retain(|symbol| seen.insert(symbol.symbol_id.as_str()));
        out.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
        out
    }

    /// Live members of `cid` in projection order, with `replace` substituted for its id.
    fn members_with(
        &self,
        cid: &str,
        replace: Option<&'a SymbolVersion>,
    ) -> Vec<&'a SymbolVersion> {
        Self::members(self.snap, cid)
            .into_iter()
            .map(|sv| match replace {
                Some(r) if r.symbol_id == sv.symbol_id => r,
                _ => sv,
            })
            .collect()
    }

    fn first_member(&self, cid: &str) -> Option<SymbolId> {
        Self::members(self.snap, cid)
            .first()
            .map(|sv| sv.symbol_id.clone())
    }

    /// Repo-relative candidates for URL `url` written in file `from`.
    fn url_candidates(from: &str, url: &str, dialect: Dialect) -> Vec<String> {
        let dir = from.rsplit_once('/').map_or("", |(d, _)| d);
        let mut out = Vec::new();
        if let Some(abs) = url.strip_prefix('/') {
            out.push(Self::normalize(abs));
            out.push(Self::normalize(&format!("public/{abs}")));
        } else {
            let joined = if dir.is_empty() {
                url.to_string()
            } else {
                format!("{dir}/{url}")
            };
            out.push(Self::normalize(&joined));
            if dialect.has_blade() {
                out.push(Self::normalize(&format!("public/{url}")));
            }
        }
        out.retain(|c| !c.is_empty());
        out.dedup();
        out
    }

    /// `a/./b/../c` -> `a/c` (leading `..` segments are dropped).
    fn normalize(path: &str) -> String {
        let mut segs: Vec<&str> = Vec::new();
        for seg in path.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    segs.pop();
                }
                s => segs.push(s),
            }
        }
        segs.join("/")
    }

    /// Container of Blade view `name` of `kind` (`extends` / `include` / `component`).
    fn view_container(&self, kind: &str, name: &str) -> Option<&'a ContainerId> {
        if name.contains("::") || name.is_empty() {
            return None;
        }
        let rel = name.replace('.', "/");
        let tails: Vec<String> = if kind == "component" {
            vec![
                format!("views/components/{rel}.blade.php"),
                format!("views/components/{rel}/index.blade.php"),
                format!("components/{rel}.blade.php"),
            ]
        } else {
            vec![format!("views/{rel}.blade.php"), format!("{rel}.blade.php")]
        };
        for tail in &tails {
            let exact = format!("resources/{tail}");
            if let Some(cid) = self.by_path.get(exact.as_str()) {
                return Some(cid);
            }
            let hit = self
                .by_path
                .iter()
                .find(|(p, _)| **p == tail.as_str() || p.ends_with(&format!("/{tail}")));
            if let Some((_, cid)) = hit {
                return Some(cid);
            }
        }
        None
    }

    /// Refs, contract and doc of `symbol` (its body may differ from the snapshot's copy).
    pub fn analyze(
        &self,
        symbol: &'a SymbolVersion,
    ) -> (BTreeSet<DependencyEdge>, Contract, String) {
        let cid = symbol.container_id.as_str();
        let dialect = self.dialect(cid);
        let path = self
            .snap
            .containers
            .get(cid)
            .map_or("", |c| c.path_meta.as_str());
        let facts = self.facts_of(symbol);
        let shape = Self::shape(symbol, dialect).unwrap_or_else(|_| symbol.kind.clone());
        let contract = Contract::new(
            crate::LANGUAGE,
            facts.contract_surface(&symbol.kind, &shape),
        );
        let mut refs = BTreeSet::new();
        let edge = |to: String, kind: EdgeKind| DependencyEdge { to, kind };
        let unresolved =
            |prefix: &str, key: &str| edge(format!("{prefix}{key}"), EdgeKind::Unresolved);
        // Same-document ids.
        let siblings = self.members_with(cid, Some(symbol));
        let mut defined: BTreeMap<String, SymbolId> = BTreeMap::new();
        let mut locals = BTreeSet::new();
        for sv in &siblings {
            let sibling_facts = self.facts_of(sv);
            locals.extend(sibling_facts.ng_locals);
            for (id, _) in sibling_facts.ids {
                defined.entry(id).or_insert_with(|| sv.symbol_id.clone());
            }
        }
        for (id, _, _) in &facts.id_refs {
            match defined.get(id) {
                Some(target) if *target == symbol.symbol_id => {}
                Some(target) => {
                    refs.insert(edge(target.clone(), EdgeKind::References));
                }
                None => {
                    refs.insert(unresolved(Facts::ID_PREFIX, id));
                }
            }
        }
        // Local URLs.
        for url in &facts.urls {
            let cands = Self::url_candidates(path, url, dialect);
            let hit = cands.iter().find_map(|c| {
                self.by_path
                    .get(c.as_str())
                    .and_then(|t| self.first_member(t))
            });
            match hit {
                Some(t) if t != symbol.symbol_id => {
                    refs.insert(edge(t, EdgeKind::References));
                }
                Some(_) => {}
                None => {
                    let key = cands.first().map_or(url.as_str(), String::as_str);
                    refs.insert(unresolved(Facts::URL_PREFIX, key));
                }
            }
        }
        // Blade views and components.
        for (kind, name) in &facts.views {
            match self
                .view_container(kind, name)
                .and_then(|t| self.first_member(t))
            {
                Some(t) if t != symbol.symbol_id => {
                    refs.insert(edge(t, EdgeKind::References));
                }
                Some(_) => {}
                None => {
                    let key = if kind == "component" {
                        format!("components.{name}")
                    } else {
                        name.clone()
                    };
                    refs.insert(unresolved(Facts::VIEW_PREFIX, &key));
                }
            }
        }
        // `@section` / `@push` fills -> the extended layout's `@yield` / `@stack`.
        if !facts.fills.is_empty() {
            let layouts: BTreeSet<String> = siblings
                .iter()
                .flat_map(|sv| self.facts_of(sv).views)
                .filter(|(k, _)| k == "extends")
                .map(|(_, v)| v)
                .collect();
            for layout in layouts {
                let Some(lcid) = self.view_container("extends", &layout) else {
                    continue;
                };
                for sv in self.members_with(lcid, None) {
                    let exposed = self.facts_of(sv).slots_exposed;
                    if facts.fills.iter().any(|f| exposed.contains(f)) {
                        refs.insert(edge(sv.symbol_id.clone(), EdgeKind::References));
                    }
                }
            }
        }
        for r in &facts.routes {
            refs.insert(unresolved(Facts::ROUTE_PREFIX, r));
        }
        for c in &facts.classes {
            refs.insert(unresolved(Facts::CLASS_PREFIX, c));
        }
        // Angular: `ng-member:<template path>:<name>` / `ng-selector:<tag>`, resolved to the
        // `@Component` classes by the engine's cross-language Angular bridge.
        for m in facts.ng_members.difference(&locals) {
            refs.insert(unresolved(
                crate::facts::angular::MEMBER_PREFIX,
                &format!("{path}:{m}"),
            ));
        }
        for tag in facts
            .ng_selectors
            .iter()
            .chain(&facts.ng_directives_and_pipes)
        {
            refs.insert(unresolved(crate::facts::angular::SELECTOR_PREFIX, tag));
        }
        (refs, contract, facts.doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_candidates_and_normalize() {
        assert_eq!(Index::normalize("a/./b/../c"), "a/c");
        assert_eq!(Index::normalize("../../x"), "x");
        assert_eq!(
            Index::url_candidates("site/docs/a.html", "../img/x.svg", Dialect::Html),
            ["site/img/x.svg"]
        );
        assert_eq!(
            Index::url_candidates("site/a.html", "/css/app.css", Dialect::Html),
            ["css/app.css", "public/css/app.css"]
        );
        assert_eq!(
            Index::url_candidates("resources/views/a.blade.php", "css/app.css", Dialect::Blade),
            ["resources/views/css/app.css", "public/css/app.css"]
        );
    }
}

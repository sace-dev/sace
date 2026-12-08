//! # `sace-adapter-html` — built-in pure-Rust HTML, SVG and Laravel Blade adapter
//!
//! Owns `.html`, `.htm`, `.svg` and `.blade.php` files (see [`Dialect`]). Every file is
//! partitioned LOSSLESSLY into contiguous symbols (see [`Partition`]) whose concatenation in
//! `(order_rank, symbol_id)` order is exactly the original bytes:
//!
//! - `element` / `component` / `directive`: one top-level element (`<head>`, `<header>`,
//!   `<main>`, `<section id="hero">`, `<form>`, `<template>`, `<script>`, SVG `<defs>` /
//!   `<g id>` / `<symbol id>` / shapes, Blade `<x-alert>`) or top-level Blade directive
//!   (`@extends`, `@props`, `@section ... @endsection`, `@push ... @endpush`, `@if ... @endif`),
//!   with its leading blank lines / comments. Named `tag#id`, `tag[name=n]`, `@section(name)`,
//!   repeats suffixed `:2`, `:3`, ...
//! - `preamble` / `markup` / `epilogue`: the document wrapper bytes (doctype, `<html>`,
//!   `<body>`, `</body></html>`, the SVG root tags).
//!
//! `contract.surface` lists what a symbol exposes (DOM ids, templates, forms, SVG symbols and
//! defs, Blade sections / yields / stacks / props / slots), `refs` what it uses (see
//! [`resolve::Index`]), `doc` a short plain-text summary. `validate_scoped` rejects broken
//! markup ([`Checker`]) and edits that would re-import as different symbols, with the exact
//! symbol id and 1-based line inside it.

pub use check::{Checker, Issue};
pub use dialect::{Dialect, is_html_path};
pub use discover::discover;
pub use facts::Facts;
pub use partition::{Part, PartKind, Partition};
use resolve::Index;
use sace_engine::{
    CompatClass, LanguageAdapter, ParsedSymbol, SoundnessMode, SymbolAnalysis, SyntaxError,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolMapEntry, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

mod advisories;
mod angular;
pub mod blade;
pub mod check;
pub mod dialect;
pub mod discover;
pub mod facts;
pub mod lexer;
pub mod mdn_data;
pub mod partition;
pub mod resolve;

/// Adapter language identifier for `sace-adapter-html`.
pub const LANGUAGE: &str = "html";

/// The HTML / SVG / Blade [`LanguageAdapter`] (see the crate docs).
#[derive(Debug, Clone, Copy, Default)]
pub struct HtmlAdapter;

impl HtmlAdapter {
    pub fn new() -> Self {
        Self
    }

    /// `[A-Za-z0-9]` runs joined by `_` (ids of containers and symbols).
    pub fn id_slug(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut last_us = false;
        for c in s.chars() {
            if c.is_ascii_alphanumeric() {
                out.push(c);
                last_us = false;
            } else if !last_us {
                out.push('_');
                last_us = true;
            }
        }
        let trimmed = out.trim_matches('_');
        if trimmed.is_empty() {
            "x".to_string()
        } else {
            trimmed.to_string()
        }
    }

    /// Partition `text` (repo-relative file `rel`) into its container and member symbols.
    /// `refs`, `contract` and `doc` are filled by [`Self::relink`].
    pub fn build_file(rel: &str, text: &str, path_slug: &str) -> (Container, Vec<SymbolVersion>) {
        let cid = format!("ctr_html_{path_slug}");
        let dialect = Dialect::from_path(rel).unwrap_or(Dialect::Html);
        let partition = Partition::new(text, dialect);
        let mut taken: BTreeSet<String> = BTreeSet::new();
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        let mut syms = Vec::new();
        for (i, part) in partition.parts.iter().enumerate() {
            let n = seen.entry(part.name.clone()).or_insert(0);
            *n += 1;
            let display = if *n == 1 {
                part.name.clone()
            } else {
                format!("{}:{n}", part.name)
            };
            let base = format!("sym_html_{path_slug}__{}", Self::id_slug(&display));
            let mut sid = base.clone();
            let mut k = 2;
            while !taken.insert(sid.clone()) {
                sid = format!("{base}_{k}");
                k += 1;
            }
            let order_rank = u64::try_from(i + 1)
                .unwrap_or(u64::MAX)
                .saturating_mul(1024);
            let mut sv = SymbolVersion {
                symbol_id: sid,
                alive: true,
                language: LANGUAGE.into(),
                kind: part.kind.as_str().into(),
                display_name: display,
                namespace: rel.to_string(),
                container_id: cid.clone(),
                parent_id: None,
                visibility: "public".into(),
                body: text
                    .get(part.start..part.end)
                    .unwrap_or_default()
                    .to_string(),
                doc: String::new(),
                contract: Contract::new(LANGUAGE, ""),
                refs: BTreeSet::new(),
                order_rank,
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
                source_line: None,
            };
            sv.rehash();
            syms.push(sv);
        }
        let mut ctr = Container::new(cid, LANGUAGE, "document", rel, true);
        ctr.members = syms.iter().map(|s| s.symbol_id.clone()).collect();
        ctr.rehash();
        (ctr, syms)
    }

    /// Live members of container `cid` in projection order `(order_rank, symbol_id)`.
    pub fn members<'a>(snap: &'a Snapshot, cid: &str) -> Vec<&'a SymbolVersion> {
        Index::members(snap, cid)
    }

    /// Re-extract refs, contract and doc of every live HTML symbol in `containers` (all HTML
    /// containers when `None`) against `snapshot`. Recomputes `snapshot_id`.
    pub fn relink(snapshot: &mut Snapshot, containers: Option<&BTreeSet<ContainerId>>) {
        let updates: Vec<(SymbolId, BTreeSet<DependencyEdge>, Contract, String)> = {
            let index = Index::new(snapshot);
            snapshot
                .live_symbols()
                .filter(|(_, sv)| sv.language == LANGUAGE)
                .filter(|(_, sv)| containers.is_none_or(|c| c.contains(&sv.container_id)))
                .map(|(sid, sv)| {
                    let (refs, contract, doc) = index.analyze(sv);
                    (sid.clone(), refs, contract, doc)
                })
                .collect()
        };
        for (sid, refs, contract, doc) in updates {
            if let Some(sv) = snapshot.symbols.get_mut(&sid)
                && (sv.refs != refs || sv.contract != contract || sv.doc != doc)
            {
                sv.refs = refs;
                sv.contract = contract;
                sv.doc = doc;
                sv.rehash();
            }
        }
        snapshot.compute_id();
    }

    /// Import the files [`sace_host::WorkspaceDiscovery`] loaded (a non-UTF-8 file cannot
    /// round-trip through a `String` body, so it stays out).
    fn import_loaded(loaded: &sace_host::Loaded) -> Result<Snapshot, String> {
        loaded.report("sace-adapter-html");
        let mut snap = Snapshot::default();
        let extracted = sace_host::parallel_map(&loaded.files, |(rel, text)| {
            let path_slug = sace_model::sha256_hex(rel.as_bytes());
            Self::build_file(rel, text, &path_slug)
        })?;
        for (ctr, syms) in extracted {
            for sv in syms {
                snap.symbols.insert(sv.symbol_id.clone(), sv);
            }
            snap.containers.insert(ctr.container_id.clone(), ctr);
        }
        Self::relink(&mut snap, None);
        Ok(snap)
    }

    fn diag(symbol_id: &str, line: u32, message: String, suggestion: &str) -> Diagnostic {
        Diagnostic {
            symbol_id: symbol_id.to_string(),
            line: line.max(1),
            message,
            suggestion: Some(suggestion.to_string()),
        }
    }

    /// 1-based line of byte `offset` inside `body`.
    fn line_in(body: &str, offset: usize) -> u32 {
        let upto = body.get(..offset.min(body.len())).unwrap_or(body);
        u32::try_from(upto.matches('\n').count() + 1).unwrap_or(u32::MAX)
    }

    /// The projection of `cid` must re-import to its current members (same kinds, same block
    /// shapes, same count): new top-level blocks go in new symbols.
    fn structure_diags(
        path: &str,
        text: &str,
        mems: &[&SymbolVersion],
        dialect: Dialect,
        to_check: &BTreeSet<SymbolId>,
    ) -> Vec<Diagnostic> {
        let suggestion = "keep exactly one top-level element / directive block per symbol (add new blocks with create_symbol, remove blocks with delete_symbol)";
        let checked_first = mems
            .iter()
            .filter(|sv| to_check.contains(&sv.symbol_id))
            .chain(mems.iter().filter(|sv| !to_check.contains(&sv.symbol_id)));
        let mut stored = Vec::new();
        for sv in mems {
            if sv.body.is_empty() {
                return vec![Self::diag(
                    &sv.symbol_id,
                    1,
                    format!("`{path}`: empty HTML symbol body"),
                    "delete the symbol instead of emptying it",
                )];
            }
            stored.push(Index::shape(sv, dialect).ok());
        }
        for sv in checked_first {
            if let Err((line, why)) = Index::shape(sv, dialect) {
                return vec![Self::diag(
                    &sv.symbol_id,
                    line,
                    format!("`{path}`: {why}"),
                    suggestion,
                )];
            }
        }
        let fresh: Vec<String> = Partition::new(text, dialect)
            .parts
            .iter()
            .map(|p| {
                if p.kind.is_block() {
                    p.shape.clone()
                } else {
                    "wrapper".to_string()
                }
            })
            .collect();
        let stored: Vec<String> = stored.into_iter().map(Option::unwrap_or_default).collect();
        if fresh == stored {
            return Vec::new();
        }
        let at = fresh
            .iter()
            .zip(&stored)
            .position(|(a, b)| a != b)
            .unwrap_or_else(|| fresh.len().min(stored.len()));
        let blame = mems.get(at).or(mems.last());
        blame
            .map(|sv| {
                vec![Self::diag(
                    &sv.symbol_id,
                    1,
                    format!(
                        "`{path}` no longer re-imports to the same symbols at `{}` (the projection would split or merge top-level blocks)",
                        sv.display_name
                    ),
                    suggestion,
                )]
            })
            .unwrap_or_default()
    }

    fn validate_container(
        snap: &Snapshot,
        cid: &str,
        to_check: &BTreeSet<SymbolId>,
    ) -> Vec<Diagnostic> {
        let Some(ctr) = snap.containers.get(cid) else {
            return Vec::new();
        };
        let path = ctr.path_meta.as_str();
        let dialect = Dialect::from_path(path).unwrap_or(Dialect::Html);
        let mems = Self::members(snap, cid);
        let mut text = String::new();
        let mut starts = Vec::with_capacity(mems.len());
        for sv in &mems {
            starts.push(text.len());
            text.push_str(&sv.body);
        }
        let mut out = Self::structure_diags(path, &text, &mems, dialect, to_check);
        // Wrapper-level (document-wide) issues count when this tx touches wrapper markup or
        // deletes a member; otherwise only issues inside checked symbols do.
        let wrapper_touched = to_check.iter().any(|id| {
            snap.symbols.get(id).is_some_and(|s| {
                s.container_id == cid
                    && (!s.alive || !PartKind::from_kind(&s.kind).is_some_and(PartKind::is_block))
            })
        });
        let mut seen = BTreeSet::new();
        for issue in Checker::check(&text, dialect) {
            let idx = starts
                .partition_point(|s| *s <= issue.offset)
                .saturating_sub(1);
            let Some(sv) = mems.get(idx) else {
                continue;
            };
            let checked = to_check.contains(&sv.symbol_id);
            if !(checked || (issue.global && wrapper_touched)) {
                continue;
            }
            let line = Self::line_in(&sv.body, issue.offset - starts[idx]);
            if seen.insert((sv.symbol_id.clone(), line, issue.message.clone())) {
                out.push(Self::diag(
                    &sv.symbol_id,
                    line,
                    format!("`{path}`: {}", issue.message),
                    &issue.suggestion,
                ));
            }
        }
        out
    }

    fn analyze(overlay: &Snapshot, symbol: &SymbolVersion) -> SymbolAnalysis {
        let index = Index::new(overlay);
        let (refs, contract, doc) = index.analyze(symbol);
        SymbolAnalysis {
            refs,
            contract,
            doc: Some(doc),
        }
    }
}

impl LanguageAdapter for HtmlAdapter {
    fn language(&self) -> &str {
        LANGUAGE
    }

    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::DynamicPartial
    }

    /// Re-link callers of deleted symbols and siblings whose document declarations changed.
    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        let dead: BTreeSet<_> = writes
            .iter()
            .filter_map(|(id, sv)| (!sv.alive).then_some(id))
            .collect();
        let index = Index::new(snapshot);
        let changed_documents: BTreeSet<_> = writes
            .values()
            .filter(|symbol| symbol.language == LANGUAGE)
            .filter_map(|next| {
                let old = snapshot
                    .symbols
                    .get(&next.symbol_id)
                    .filter(|old| old.alive)
                    .map_or_else(Facts::default, |old| index.facts_of(old));
                let new = if next.alive {
                    index.facts_of(next)
                } else {
                    Facts::default()
                };
                let id_names = |facts: Facts| {
                    (
                        facts
                            .ids
                            .into_iter()
                            .map(|(id, _)| id)
                            .collect::<BTreeSet<_>>(),
                        facts.ng_locals,
                    )
                };
                (id_names(old) != id_names(new)).then_some(&next.container_id)
            })
            .collect();
        if dead.is_empty() && changed_documents.is_empty() {
            return BTreeMap::new();
        }
        let affected: Vec<_> = snapshot
            .live_symbols()
            .map(|(_, sv)| sv)
            .filter(|sv| sv.language == LANGUAGE && !writes.contains_key(&sv.symbol_id))
            .filter(|sv| {
                changed_documents.contains(&sv.container_id)
                    || sv
                        .refs
                        .iter()
                        .any(|e| e.kind != EdgeKind::Unresolved && dead.contains(&e.to))
            })
            .collect();
        if affected.is_empty() {
            return BTreeMap::new();
        }
        let mut overlay = snapshot.clone();
        for (sid, sv) in writes {
            overlay.symbols.insert(sid.clone(), sv.clone());
        }
        let index = Index::new(&overlay);
        let mut out = BTreeMap::new();
        for sv in affected {
            let (refs, _, _) = index.analyze(sv);
            if refs != sv.refs {
                let mut next = sv.clone();
                next.refs = refs;
                next.rehash();
                out.insert(next.symbol_id.clone(), next);
            }
        }
        out
    }

    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.contract_hash == new.contract_hash {
            CompatClass::Identical
        } else {
            CompatClass::Breaking
        }
    }

    /// HTML symbols with a resolved edge to `target` (id references, links, Blade views and
    /// section fills).
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        snapshot
            .live_symbols()
            .filter(|(sid, sv)| {
                *sid != target
                    && sv.language == LANGUAGE
                    && sv
                        .refs
                        .iter()
                        .any(|e| &e.to == target && e.kind != EdgeKind::Unresolved)
            })
            .map(|(sid, _)| sid.clone())
            .collect()
    }

    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let mut containers: BTreeSet<&ContainerId> = BTreeSet::new();
        for sid in to_check {
            if let Some(sv) = overlay_snapshot.symbols.get(sid)
                && sv.language == LANGUAGE
                && overlay_snapshot.containers.contains_key(&sv.container_id)
            {
                containers.insert(&sv.container_id);
            }
        }
        let mut diags = Vec::new();
        for cid in containers {
            diags.extend(Self::validate_container(overlay_snapshot, cid, to_check));
        }
        if diags.is_empty() { Ok(()) } else { Err(diags) }
    }

    fn advisories_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Vec<sace_model::AdapterAdvisory> {
        advisories::scoped(overlay_snapshot, to_check)
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("container `{container_id}` not found"))?;
        let mut text = String::new();
        let mut map = Vec::new();
        let mut line = 1u32;
        for sv in Self::members(snapshot, container_id) {
            let start = text.len();
            text.push_str(&sv.body);
            map.push(SymbolMapEntry {
                start_byte: start,
                end_byte: text.len(),
                symbol_id: Some(sv.symbol_id.clone()),
                line_offset: line,
            });
            line = line
                .saturating_add(u32::try_from(sv.body.matches('\n').count()).unwrap_or(u32::MAX));
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::from([(ctr.path_meta.clone(), map)]),
        })
    }

    fn analyze_symbol(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        let a = Self::analyze(overlay_snapshot, symbol);
        Ok((a.refs, a.contract))
    }

    fn analyze_symbol_with_doc(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        Ok(Self::analyze(overlay_snapshot, symbol))
    }

    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        let fail = |line: u32, message: String| ParsedSymbol {
            ok: false,
            syntax_error: Some(SyntaxError { line, message }),
            ..ParsedSymbol::default()
        };
        if body.trim().is_empty() {
            return Ok(fail(1, "empty HTML body".into()));
        }
        let dialect = Dialect::sniff(body);
        let p = Partition::new(body, dialect);
        let blocks: Vec<&Part> = p.parts.iter().filter(|x| x.kind.is_block()).collect();
        let (kind, display, shape) = match blocks.as_slice() {
            [] => (PartKind::Markup, "markup".to_string(), "markup".to_string()),
            [b] => (b.kind, b.name.clone(), b.shape.clone()),
            [_, second, ..] => {
                let line = p.lexed.line_of(second.head);
                return Ok(fail(
                    line,
                    format!(
                        "body holds more than one top-level block (`{}` starts at line {line})",
                        second.name
                    ),
                ));
            }
        };
        let facts = Facts::of(body, dialect);
        Ok(ParsedSymbol {
            ok: true,
            kind: Some(kind.as_str().into()),
            namespace: None,
            display_name: Some(display),
            visibility: Some("public".into()),
            contract: Some(Contract::new(
                LANGUAGE,
                facts.contract_surface(kind.as_str(), &shape),
            )),
            doc: Some(facts.doc),
            syntax_error: None,
        })
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        let loaded = discover::discovery(Path::new(repo_root)).load_repo()?;
        Self::import_loaded(&loaded)
    }

    fn supports_sparse_indexed_import(&self) -> bool {
        true
    }

    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        let loaded = discover::discovery(Path::new(repo_root)).load_files(rel_paths)?;
        Self::import_loaded(&loaded)
    }

    /// [`Self::import_files`] of a root holding only `content` at `path`, without touching disk:
    /// the import reads nothing beyond the loaded file.
    fn parse_in_memory(
        &self,
        path: &str,
        content: &str,
    ) -> Result<Snapshot, sace_engine::InMemoryParseError> {
        let loaded = discover::discovery(Path::new("")).load_in_memory(path, content);
        Ok(Self::import_loaded(&loaded)?)
    }

    fn is_public(&self, symbol: &SymbolVersion) -> bool {
        sace_engine::visibility_is_one_of(&symbol.visibility, &["public"])
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        is_html_path(path).then(|| LANGUAGE.to_string())
    }

    /// Angular templates: the TypeScript `@Component` classes a template block binds to or
    /// renders may be reachable through no stored edge yet (a new block, a new child tag), so
    /// they are seeded into its analysis / validation slice by body grep: every child tag's
    /// quoted selector (`'app-x'`, `"app-x"`, `` `app-x` ``) and, when the block binds component
    /// members in a `*.component.html` file or with Angular binding / control-flow syntax, the
    /// template file name its class's `templateUrl` names (plus `class <Pascal>Component` for
    /// the `*.component.html` naming convention). Narrow on purpose: every hit also feeds the
    /// commit staleness guard.
    fn analysis_seed_patterns(&self, symbol: &SymbolVersion) -> Vec<String> {
        let path = symbol.namespace.as_str();
        let dialect = Dialect::from_path(path).unwrap_or_else(|| Dialect::sniff(&symbol.body));
        if symbol.language != LANGUAGE || dialect != Dialect::Html {
            return Vec::new();
        }
        let facts = Facts::of(&symbol.body, dialect);
        let mut out = Vec::new();
        for tag in &facts.ng_selectors {
            for q in ['\'', '"', '`'] {
                out.push(format!("{q}{tag}{q}"));
            }
        }
        let file = path.rsplit('/').next().unwrap_or(path);
        // File-name seeds only on Angular evidence: a bare `index.html` grep on a Vue /
        // Handlebars page would pull (and stale-guard) every container mentioning the name.
        let angular_file = file.len() > ".component.html".len()
            && file
                .get(file.len() - ".component.html".len()..)
                .is_some_and(|ext| ext.eq_ignore_ascii_case(".component.html"));
        if !facts.ng_members.is_empty()
            && Dialect::from_path(file) == Some(Dialect::Html)
            && (angular_file || Dialect::looks_angular(&symbol.body))
        {
            out.push(file.to_string());
            if let Some(stem) = file.strip_suffix(".component.html") {
                let pascal: String = stem
                    .split(['-', '_', '.'])
                    .flat_map(|w| {
                        let mut c = w.chars();
                        c.next()
                            .map(|f| f.to_ascii_uppercase())
                            .into_iter()
                            .chain(c)
                    })
                    .collect();
                out.push(format!("class {pascal}Component"));
            }
        }
        out
    }

    fn reconcile_indexed_import(
        &self,
        input: &sace_engine::IndexedImport<'_>,
        partial: &mut Snapshot,
    ) -> Result<Option<sace_engine::IndexedImportResult>, String> {
        input.relink_indexed_language(
            partial,
            LANGUAGE,
            is_html_path,
            sace_host::sync_memory::batch_limit_bytes,
            |view| Self::relink(view, None),
        )
    }

    fn link_partial_import(
        &self,
        context: &Snapshot,
        partial: &mut Snapshot,
    ) -> Result<(), String> {
        let mut view = context.clone();
        let reimported: BTreeSet<ContainerId> = partial.containers.keys().cloned().collect();
        view.symbols
            .retain(|_, sv| !reimported.contains(&sv.container_id));
        for (cid, c) in &partial.containers {
            view.containers.insert(cid.clone(), c.clone());
        }
        for (sid, sv) in &partial.symbols {
            view.symbols.insert(sid.clone(), sv.clone());
        }
        let html: BTreeSet<ContainerId> = partial
            .containers
            .iter()
            .filter(|(_, c)| c.language == LANGUAGE)
            .map(|(id, _)| id.clone())
            .collect();
        Self::relink(&mut view, Some(&html));
        for (sid, sv) in &mut partial.symbols {
            if let Some(linked) = view.symbols.get(sid) {
                sv.clone_from(linked);
            }
        }
        partial.compute_id();
        Ok(())
    }
}

#[cfg(test)]
mod import_tests {
    use super::HtmlAdapter;

    #[test]
    fn indexed_relink_resolves_a_new_target_from_an_untouched_document() {
        use sace_engine::{IndexedImport, LanguageAdapter, MemoryStore, ObjectStore};
        use sace_model::{Container, EdgeKind};
        use std::collections::{BTreeMap, BTreeSet};
        use std::path::Path;

        let adapter = HtmlAdapter::new();
        let consumer = "site/index.html";
        let provider = "site/detail.html";
        let before = adapter
            .parse_in_memory(consumer, "<main><a href='detail.html'>Visit</a></main>\n")
            .unwrap();
        let mut partial = adapter
            .parse_in_memory(provider, "<article>Detail</article>\n")
            .unwrap();
        let original_source = before
            .symbols
            .values()
            .find(|symbol| {
                symbol
                    .refs
                    .iter()
                    .any(|edge| edge.kind == EdgeKind::Unresolved)
            })
            .unwrap();
        let mut fresh = before.clone();
        fresh.containers.extend(partial.containers.clone());
        fresh.symbols.extend(partial.symbols.clone());
        HtmlAdapter::relink(&mut fresh, None);

        let mut store = MemoryStore::new();
        let base_snapshot = store.put_snapshot(before.clone()).unwrap();
        let mut mixed = before.clone();
        mixed.containers.insert(
            "other".into(),
            Container::new("other", "css", "stylesheet", "site/style.css", true),
        );
        mixed.compute_id();
        let mixed_base = store.put_snapshot(mixed).unwrap();
        let changed = BTreeSet::from([provider.to_string()]);
        let removed = BTreeSet::new();
        let replaced = BTreeSet::new();
        let aliases = BTreeMap::new();
        let target_path_exists: sace_engine::PinnedSourceLookup =
            std::sync::Arc::new(|_: &str| true);
        let mut input = IndexedImport {
            store: &store,
            base_snapshot: &base_snapshot,
            baseline: &|| Err("indexed link tried to read the source tree".into()),
            target_root: Path::new(""),
            target_path_exists: &target_path_exists,
            before_source: "before",
            target_source: "after",
            changed_paths: &changed,
            removed_paths: &removed,
            replaced_container_ids: &replaced,
            aliases: &aliases,
            excluded_bridge_languages: &BTreeSet::new(),
            trace: None,
        };
        let staged = partial.clone();
        assert!(
            adapter
                .reconcile_indexed_import(&input, &mut partial)
                .unwrap()
                .is_none()
        );
        assert_eq!(partial, staged);
        input.base_snapshot = &mixed_base;
        assert!(
            adapter
                .reconcile_indexed_import(&input, &mut partial)
                .unwrap()
                .is_some()
        );
        assert_eq!(partial.containers.len(), 1);
        let linked = &partial.symbols[original_source.symbol_id.as_str()];
        assert_eq!(*linked, fresh.symbols[original_source.symbol_id.as_str()]);
        assert!(
            linked
                .refs
                .iter()
                .any(|edge| edge.kind == EdgeKind::References)
        );
    }

    #[test]
    fn import_is_identical_across_worker_counts() {
        // Give each test process its own environment.
        const CHILD: &str = "SACE_IMPORT_DETERMINISM_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let files = (0..12)
                .map(|i| {
                    (
                        format!("page-{i:02}.html"),
                        "<main id=content><a href=page-00.html#content>Link</a></main>\n".into(),
                    )
                })
                .collect();
            let loaded = sace_host::Loaded {
                files,
                ..Default::default()
            };
            let snapshot = HtmlAdapter::import_loaded(&loaded).unwrap();
            assert_eq!(snapshot.containers.len(), 12);
            println!("snapshot: {snapshot:?}");
            return;
        }
        let run = |jobs: &str| {
            let output = sace_host::command(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "import_tests::import_is_identical_across_worker_counts",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("SACE_IMPORT_JOBS", jobs)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .find(|line| line.starts_with("snapshot: "))
                .unwrap()
                .to_owned()
        };
        assert_eq!(run("1"), run("4"));
    }
}

#[cfg(test)]
mod web_tests;

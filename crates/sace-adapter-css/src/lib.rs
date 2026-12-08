//! # `sace-adapter-css` — built-in pure-Rust stylesheet adapter (`.css`, `.scss`, `.sass`, `.less`)
//!
//! Every stylesheet is partitioned LOSSLESSLY into contiguous top-level symbols whose
//! concatenation in `(order_rank, symbol_id)` order is exactly the original bytes (comments,
//! `//` lines, blank lines and rule order included): one symbol per ruleset (`.btn`, `#header`,
//! `:root`), at-rule (`@media`, `@supports`, `@container`, `@layer`, `@keyframes`, `@font-face`,
//! `@property`, `@mixin`, `@function`, `@include`, `@use`, `@forward`, `@import`, `@if` /
//! `@else` chains) and top-level variable (`$x`, Less `@x`). Each symbol owns its leading
//! comments (its `doc`) and the rest of its last line. Indented Sass is split by indentation.
//!
//! - ids: `sym_css_<path>__<kind>_<name>`, repeated names get a deterministic `_2`, `_3` ...
//!   suffix (and display names a ` (2)` suffix);
//! - `contract.surface`: the item's face — exposed classes / ids / placeholders, custom
//!   properties, `@keyframes`, `@layer`, `@font-face` families, `@mixin` / `@function`
//!   signatures, variables and imports (declaration values are NOT part of the face);
//! - edges (`EdgeKind::References`): `var(--x)`, `animation(-name)`, `@include`, `@extend`,
//!   `$x` / `@x`, Sass functions and `@use` / `@forward` / `@import` paths (see `resolve`);
//! - validation fails closed on any lexical or grammar error of an edited symbol (unclosed
//!   comment / string / `url(` / bracket / block, stray `}`, `property: value` syntax, at-rule
//!   structure) with the exact symbol id and 1-based line, and on any edit that would make the
//!   projection re-import differently.

pub use discover::discover;
use model::Facts;
use resolve::Index;
use sace_engine::{
    CompatClass, LanguageAdapter, ParsedSymbol, SoundnessMode, SymbolAnalysis, SyntaxError,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolMapEntry, SymbolVersion,
};
pub use scan::Dialect;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

mod advisory;
mod check;
mod discover;
mod indexed;
mod mdn_data;
mod model;
mod resolve;
pub mod scan;

/// Adapter language identifier for `sace-adapter-css`.
pub const LANGUAGE: &str = "css";

/// Whether `path` is a stylesheet this adapter imports.
pub fn is_stylesheet_path(path: &str) -> bool {
    Dialect::from_path(path).is_some()
}

/// The stylesheet [`LanguageAdapter`] (see the crate docs).
#[derive(Debug, Clone, Copy, Default)]
pub struct CssAdapter;

/// `[A-Za-z0-9]` runs joined by `_` (`x` when nothing is left), at most `max` bytes.
fn id_slug(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_us = true;
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            last_us = false;
        } else if !last_us {
            out.push('_');
            last_us = true;
        }
        if out.len() >= max {
            break;
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "x".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Live members of `cid` in projection order.
fn members<'a>(snap: &'a Snapshot, cid: &str) -> Vec<&'a SymbolVersion> {
    let mut seen = BTreeSet::new();
    let mut out = snap.live_symbols_in_container(cid);
    out.retain(|symbol| seen.insert(symbol.symbol_id.as_str()));
    out.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
    out
}

fn diag(symbol_id: &str, line: u32, message: String, suggestion: impl Into<String>) -> Diagnostic {
    Diagnostic {
        symbol_id: symbol_id.to_string(),
        line: line.max(1),
        message,
        suggestion: Some(suggestion.into()),
    }
}

fn newlines(s: &str) -> u32 {
    u32::try_from(s.matches('\n').count()).unwrap_or(u32::MAX)
}

impl CssAdapter {
    pub fn new() -> Self {
        Self
    }

    /// Dialect of container `cid` (by its path), plain CSS when unknown.
    fn dialect_of(snap: &Snapshot, cid: &str) -> Dialect {
        snap.containers
            .get(cid)
            .and_then(|c| Dialect::from_path(&c.path_meta))
            .unwrap_or_default()
    }

    /// Partition `text` (file `rel`) into a container + its member symbols (refs are filled by
    /// [`Self::relink`]).
    fn build_file(rel: &str, text: &str, path_slug: &str) -> (Container, Vec<SymbolVersion>) {
        let d = Dialect::from_path(rel).unwrap_or_default();
        let cid = format!("ctr_css_{path_slug}");
        let mut taken: BTreeSet<String> = BTreeSet::new();
        let mut names: BTreeMap<String, usize> = BTreeMap::new();
        let mut syms = Vec::new();
        for (i, (item, facts)) in model::items_with_facts(text, d).into_iter().enumerate() {
            let n = names.entry(facts.display.clone()).or_insert(0);
            *n += 1;
            let display = if *n == 1 {
                facts.display.clone()
            } else {
                format!("{} ({n})", facts.display)
            };
            let base = format!(
                "sym_css_{path_slug}__{}_{}",
                id_slug(&facts.kind, 24),
                id_slug(&facts.display, 48)
            );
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
                kind: facts.kind.clone(),
                display_name: display,
                namespace: rel.to_string(),
                container_id: cid.clone(),
                parent_id: None,
                visibility: "public".into(),
                body: text
                    .get(item.start..item.end)
                    .unwrap_or_default()
                    .to_string(),
                doc: facts.doc.clone(),
                contract: Contract::new(LANGUAGE, facts.surface.clone()),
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
        let mut ctr = Container::new(cid, LANGUAGE, "stylesheet", rel, true);
        ctr.members = syms.iter().map(|s| s.symbol_id.clone()).collect();
        ctr.rehash();
        (ctr, syms)
    }

    /// Re-extract refs, contract and doc of every live stylesheet symbol in `containers` (all
    /// stylesheet containers when `None`) against `snapshot`. Recomputes `snapshot_id`.
    pub fn relink(&self, snapshot: &mut Snapshot, containers: Option<&BTreeSet<ContainerId>>) {
        let updates: Vec<(SymbolId, SymbolAnalysis)> = {
            let index = Index::new(snapshot);
            let targets: Vec<(&SymbolId, &SymbolVersion)> = snapshot
                .live_symbols()
                .filter(|(_, sv)| sv.language == LANGUAGE)
                .filter(|(_, sv)| containers.is_none_or(|c| c.contains(&sv.container_id)))
                .collect();
            let analyze = |&(sid, sv): &(&SymbolId, &SymbolVersion)| {
                (sid.clone(), Self::analyze_with(&index, snapshot, sv))
            };
            sace_host::parallel_map(&targets, analyze)
                .unwrap_or_else(|_| targets.iter().map(analyze).collect())
        };
        for (sid, a) in updates {
            if let Some(sv) = snapshot.symbols.get_mut(&sid) {
                Self::apply_analysis(sv, a);
            }
        }
        snapshot.compute_id();
    }

    fn apply_analysis(sv: &mut SymbolVersion, analysis: SymbolAnalysis) -> bool {
        let doc = analysis.doc.unwrap_or_default();
        if sv.refs == analysis.refs && sv.contract == analysis.contract && sv.doc == doc {
            return false;
        }
        sv.refs = analysis.refs;
        sv.contract = analysis.contract;
        sv.doc = doc;
        sv.rehash();
        true
    }

    /// Import the files [`sace_host::WorkspaceDiscovery`] loaded (a non-UTF-8 stylesheet cannot
    /// round-trip through a `String` body, so it stays out).
    fn import_loaded(self, loaded: &sace_host::Loaded) -> Snapshot {
        loaded.report("sace-adapter-css");
        self.import_texts(&loaded.files)
    }

    /// Import in-memory `(relative path, text)` files (sorted by path) into a linked snapshot.
    pub fn import_texts(self, files: &[(String, String)]) -> Snapshot {
        let mut snap = Snapshot::default();
        let build = |(rel, text): &(String, String)| {
            let path_slug = sace_model::sha256_hex(rel.as_bytes());
            Self::build_file(rel, text, &path_slug)
        };
        let extracted = sace_host::parallel_map(files, build)
            .unwrap_or_else(|_| files.iter().map(build).collect());
        for (ctr, syms) in extracted {
            for sv in syms {
                snap.symbols.insert(sv.symbol_id.clone(), sv);
            }
            snap.containers.insert(ctr.container_id.clone(), ctr);
        }
        self.relink(&mut snap, None);
        snap
    }

    /// Projected text of container `cid` (header lines first, then every member body) plus its
    /// symbol map.
    fn project_text(snapshot: &Snapshot, cid: &str) -> (String, Vec<SymbolMapEntry>) {
        let mut text = String::new();
        let mut map = Vec::new();
        if let Some(ctr) = snapshot.containers.get(cid)
            && !ctr.external_imports.is_empty()
        {
            for line in &ctr.external_imports {
                text.push_str(line);
                text.push('\n');
            }
            map.push(SymbolMapEntry {
                start_byte: 0,
                end_byte: text.len(),
                symbol_id: None,
                line_offset: 0,
            });
        }
        for sv in members(snapshot, cid) {
            let start = text.len();
            text.push_str(&sv.body);
            map.push(SymbolMapEntry {
                start_byte: start,
                end_byte: text.len(),
                symbol_id: Some(sv.symbol_id.clone()),
                line_offset: 1,
            });
        }
        (text, map)
    }

    fn analyze_with(index: &Index, view: &Snapshot, sv: &SymbolVersion) -> SymbolAnalysis {
        let d = if view.containers.contains_key(&sv.container_id) {
            Self::dialect_of(view, &sv.container_id)
        } else {
            Dialect::guess(&sv.body)
        };
        Self::analyze_dialect(index, sv, d)
    }

    fn analyze_dialect(index: &Index, sv: &SymbolVersion, dialect: Dialect) -> SymbolAnalysis {
        let facts = Facts::of(&sv.body, dialect);
        SymbolAnalysis {
            refs: index.edges(sv, &facts),
            contract: Contract::new(LANGUAGE, facts.surface),
            doc: Some(facts.doc),
        }
    }

    /// Errors of ONE member body checked on its own: lexical, grammar, item count, kind and
    /// position rules. Lines are 1-based within the body; messages carry the file line too.
    fn local_diags(
        sv: &SymbolVersion,
        d: Dialect,
        path: &str,
        file_line: u32,
        last: bool,
    ) -> Vec<Diagnostic> {
        let id = sv.symbol_id.as_str();
        let at = |line: u32| {
            format!(
                "`{path}:{}`",
                file_line.saturating_add(line.saturating_sub(1))
            )
        };
        if sv.body.is_empty() || (!last && sv.body.trim().is_empty()) {
            return vec![diag(
                id,
                1,
                format!("{}: empty stylesheet symbol body", at(1)),
                "delete the symbol instead of emptying it",
            )];
        }
        let sp = scan::split(&sv.body, d);
        let mut out: Vec<Diagnostic> = Vec::new();
        let mut push = |offset: usize, message: &str, suggestion: &str| {
            let line = scan::line_of(&sv.body, offset);
            out.push(diag(
                id,
                line,
                format!("{}: syntax error: {message}", at(line)),
                suggestion,
            ));
        };
        for e in sp.errors.iter().filter(|e| !(last && e.trailing_ok)) {
            push(e.offset, &e.message, &e.suggestion);
        }
        if let Some(item) = sp.items.first() {
            for e in check::check(&item.nodes, d) {
                push(e.offset, &e.message, &e.suggestion);
            }
        }
        if let Some(extra) = sp.items.get(1) {
            let line = scan::line_of(&sv.body, extra.head);
            let what = extra
                .nodes
                .first()
                .map(|n| scan::clip(&n.prelude, 60))
                .unwrap_or_default();
            out.push(diag(
                id,
                line,
                format!(
                    "{}: body holds more than one top-level item (`{what}` starts at line {line}): one rule / at-rule / statement per symbol",
                    at(line)
                ),
                "move the extra item into a new symbol (create_symbol with after_symbol_id)",
            ));
        }
        if !out.is_empty() {
            return out;
        }
        let facts = Facts::of(&sv.body, d);
        if !sv.kind.is_empty() && facts.kind != sv.kind {
            out.push(diag(
                id,
                1,
                format!(
                    "{}: body is now a `{}` but the symbol is a `{}`",
                    at(1),
                    facts.kind,
                    sv.kind
                ),
                "keep the item kind, or delete this symbol and create_symbol the new item",
            ));
        }
        if !last && facts.kind == "comment" {
            out.push(diag(
                id,
                1,
                format!(
                    "{}: a comment-only symbol must be the last of its file (it would merge into the next item on re-import)",
                    at(1)
                ),
                "move the comment into the leading comment of the next symbol",
            ));
        }
        if !last && d == Dialect::Sass && !sv.body.ends_with('\n') {
            out.push(diag(
                id,
                newlines(&sv.body) + 1,
                format!(
                    "{}: an indented Sass body must end with a newline (the next item would join this line)",
                    at(newlines(&sv.body) + 1)
                ),
                "append `\\n` to the body",
            ));
        }
        out
    }

    /// The projection of `cid` must re-import to exactly its current members (same bytes).
    fn structure_diags(
        path: &str,
        d: Dialect,
        mems: &[&SymbolVersion],
        to_check: &BTreeSet<SymbolId>,
    ) -> Vec<Diagnostic> {
        let text: String = mems.iter().map(|sv| sv.body.as_str()).collect();
        let sp = scan::split(&text, d);
        let mut bounds = Vec::with_capacity(mems.len());
        let mut pos = 0;
        for sv in mems {
            bounds.push((pos, pos + sv.body.len()));
            pos += sv.body.len();
        }
        let got: Vec<(usize, usize)> = sp.items.iter().map(|it| (it.start, it.end)).collect();
        if got == bounds {
            return Vec::new();
        }
        let first_bad = bounds
            .iter()
            .zip(&got)
            .position(|(a, b)| a != b)
            .unwrap_or_else(|| bounds.len().min(got.len()));
        let lo = first_bad.saturating_sub(1);
        let blame = (lo..=first_bad.min(mems.len().saturating_sub(1)))
            .filter_map(|k| mems.get(k))
            .find(|sv| to_check.contains(&sv.symbol_id))
            .or_else(|| mems.get(first_bad))
            .or_else(|| mems.last());
        blame
            .map(|sv| {
                vec![diag(
                    &sv.symbol_id,
                    1,
                    format!(
                        "`{path}` no longer re-imports to the same stylesheet symbols at `{}` (the projection would split or merge top-level items here)",
                        sv.display_name
                    ),
                    "keep exactly one top-level rule / at-rule / statement per symbol, end a trailing `//` comment with a newline, and never split an `@if` / `@else` chain",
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
        let d = Self::dialect_of(snap, cid);
        let mems = members(snap, cid);
        let mut line = 1 + u32::try_from(ctr.external_imports.len()).unwrap_or(u32::MAX);
        let mut out = Vec::new();
        for (k, sv) in mems.iter().enumerate() {
            if to_check.contains(&sv.symbol_id) {
                out.extend(Self::local_diags(sv, d, path, line, k + 1 == mems.len()));
            }
            line = line.saturating_add(newlines(&sv.body));
        }
        if out.is_empty() {
            out = Self::structure_diags(path, d, &mems, to_check);
        }
        out
    }

    fn surface_lines(c: &Contract) -> BTreeSet<&str> {
        c.surface.lines().filter(|l| !l.starts_with("= ")).collect()
    }
}

impl LanguageAdapter for CssAdapter {
    fn language(&self) -> &str {
        LANGUAGE
    }

    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::DynamicPartial
    }

    /// Stylesheet symbols whose stored edges point at a symbol this tx deletes or whose face
    /// (contract) it changes are re-linked, so edges never dangle or point at a renamed name.
    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        let changed: BTreeSet<&SymbolId> = writes
            .iter()
            .filter(|(id, sv)| {
                !sv.alive
                    || snapshot
                        .symbols
                        .get(*id)
                        .is_some_and(|old| old.contract.contract_hash != sv.contract.contract_hash)
            })
            .map(|(id, _)| id)
            .collect();
        if changed.is_empty() {
            return BTreeMap::new();
        }
        let affected: Vec<&SymbolVersion> = snapshot
            .live_symbols()
            .map(|(_, sv)| sv)
            .filter(|sv| sv.language == LANGUAGE && !writes.contains_key(&sv.symbol_id))
            .filter(|sv| {
                sv.refs
                    .iter()
                    .any(|e| e.kind != EdgeKind::Unresolved && changed.contains(&e.to))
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
            let a = Self::analyze_with(&index, &overlay, sv);
            if a.refs != sv.refs {
                let mut next = sv.clone();
                next.refs = a.refs;
                next.rehash();
                out.insert(next.symbol_id.clone(), next);
            }
        }
        out
    }

    /// `Identical` on the same hash, `Compatible` when the new face only ADDS names,
    /// `Breaking` when it removes or renames one.
    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.contract_hash == new.contract_hash {
            return CompatClass::Identical;
        }
        let (o, n) = (Self::surface_lines(old), Self::surface_lines(new));
        if o.is_subset(&n) {
            CompatClass::Compatible
        } else {
            CompatClass::Breaking
        }
    }

    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        if snapshot
            .symbols
            .get(target)
            .is_some_and(|t| t.language != LANGUAGE)
        {
            return BTreeSet::new();
        }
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
        to_check
            .iter()
            .filter_map(|id| overlay_snapshot.symbols.get(id))
            .filter(|symbol| symbol.alive && symbol.language == LANGUAGE)
            .filter_map(|symbol| {
                let container = overlay_snapshot.containers.get(&symbol.container_id)?;
                let dialect = Dialect::from_path(&container.path_meta)?;
                Some(advisory::collect(symbol, &container.path_meta, dialect))
            })
            .flatten()
            .collect()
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
        let (text, map) = Self::project_text(snapshot, container_id);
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
        let a = self.analyze_symbol_with_doc(overlay_snapshot, symbol)?;
        Ok((a.refs, a.contract))
    }

    fn analyze_symbol_with_doc(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        let index = Index::new(overlay_snapshot);
        Ok(Self::analyze_with(&index, overlay_snapshot, symbol))
    }

    /// One stylesheet item. The dialect is guessed from the body (indented Sass when it has no
    /// braces or semicolons); the commit re-validates it with its container's real dialect.
    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        let fail = |line: u32, message: String| ParsedSymbol {
            ok: false,
            syntax_error: Some(SyntaxError { line, message }),
            ..ParsedSymbol::default()
        };
        if body.trim().is_empty() {
            return Ok(fail(1, "empty stylesheet body".into()));
        }
        let d = Dialect::guess(body);
        let sp = scan::split(body, d);
        let grammar = sp
            .items
            .first()
            .map(|it| check::check(&it.nodes, d))
            .unwrap_or_default();
        let lexical = sp.errors.iter().find(|e| !e.trailing_ok);
        if let Some(e) = lexical.or_else(|| grammar.first()) {
            return Ok(fail(scan::line_of(body, e.offset), e.message.clone()));
        }
        if let Some(extra) = sp.items.get(1) {
            let line = scan::line_of(body, extra.head);
            return Ok(fail(
                line,
                format!(
                    "body holds more than one top-level stylesheet item (another starts at line {line})"
                ),
            ));
        }
        let facts = Facts::of(body, d);
        Ok(ParsedSymbol {
            ok: true,
            kind: Some(facts.kind),
            namespace: None,
            display_name: Some(facts.display),
            visibility: Some("public".into()),
            contract: Some(Contract::new(LANGUAGE, facts.surface)),
            doc: Some(facts.doc),
            syntax_error: None,
        })
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        let loaded = discover::discovery(Path::new(repo_root)).load_repo()?;
        Ok(self.import_loaded(&loaded))
    }

    fn supports_sparse_indexed_import(&self) -> bool {
        true
    }

    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        let loaded = discover::discovery(Path::new(repo_root)).load_files(rel_paths)?;
        Ok(self.import_loaded(&loaded))
    }

    /// [`Self::import_files`] of a root holding only `content` at `path`, without touching disk:
    /// the import reads nothing beyond the loaded file.
    fn parse_in_memory(
        &self,
        path: &str,
        content: &str,
    ) -> Result<Snapshot, sace_engine::InMemoryParseError> {
        let loaded = discover::discovery(Path::new("")).load_in_memory(path, content);
        Ok(self.import_loaded(&loaded))
    }

    fn is_public(&self, symbol: &SymbolVersion) -> bool {
        sace_engine::visibility_is_one_of(&symbol.visibility, &["public"])
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        is_stylesheet_path(path).then(|| LANGUAGE.to_string())
    }

    /// Names this body uses (`--token`, `$var`, mixins, keyframes, placeholders): every live
    /// definer contains the name in its body, so seeding the slice with them keeps edge
    /// resolution complete on closure slices.
    fn analysis_seed_patterns(&self, symbol: &SymbolVersion) -> Vec<String> {
        const MAX_PATTERNS: usize = 32;
        if symbol.language != LANGUAGE {
            return Vec::new();
        }
        let d = Dialect::guess(&symbol.body);
        let facts = Facts::of(&symbol.body, d);
        let mut out = BTreeSet::new();
        for (_, name) in &facts.uses {
            let bare = name.rsplit('.').next().unwrap_or(name);
            let bare = bare.trim_start_matches(['$', '@', '%', '#']);
            if bare.chars().count() >= 3 {
                out.insert(bare.to_string());
            }
            if out.len() >= MAX_PATTERNS {
                break;
            }
        }
        for (class, _) in &facts.compositions {
            if out.len() >= MAX_PATTERNS {
                break;
            }
            out.insert(class.clone());
        }
        out.into_iter().collect()
    }

    fn reconcile_indexed_import(
        &self,
        input: &sace_engine::IndexedImport<'_>,
        partial: &mut Snapshot,
    ) -> Result<Option<sace_engine::IndexedImportResult>, String> {
        indexed::reconcile(input, partial)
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
        let css: BTreeSet<ContainerId> = partial
            .containers
            .iter()
            .filter(|(_, c)| c.language == LANGUAGE)
            .map(|(id, _)| id.clone())
            .collect();
        self.relink(&mut view, Some(&css));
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
mod tests;

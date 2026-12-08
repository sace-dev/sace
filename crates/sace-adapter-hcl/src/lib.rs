//! # `sace-adapter-hcl` — built-in pure-Rust HCL / Terraform (`.tf`, `.tfvars`) adapter
//!
//! Every HCL file is partitioned LOSSLESSLY into one symbol per top-level block or attribute,
//! whose concatenation in `(order_rank, symbol_id)` order is exactly the original bytes. A
//! symbol holds its leading comments / blank lines, the block and the rest of its closing
//! line; trailing comments after the last block form one `trivia` symbol.
//!
//! This crate root only wires the [`LanguageAdapter`] trait to its submodules:
//! - [`parse`]: lossless lexing, top-level partitioning, syntax errors.
//! - [`model`]: kinds, Terraform addresses (display names), docs and contracts.
//! - [`refs`]: `var.` / `local.` / `module.` / `data.` / resource traversals and resolution
//!   within one Terraform module (directory).
//! - [`check`]: scoped validation (syntax, duplicates, ...).
//! - [`project`]: discovery, import (`build_file`) and projection.
//! - [`rename`]: HCL-aware identifier rename.

pub use model::{ATTRIBUTE_KIND, TRIVIA_KIND, is_tfvars_path};
use model::{contract_of, describe, is_hcl_path, members};
pub use project::discover;
use sace_engine::{
    CompatClass, LanguageAdapter, ParsedSymbol, SoundnessMode, SymbolAnalysis, SyntaxError,
};
use sace_model::{
    ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer, Snapshot,
    SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Adapter language identifier for `sace-adapter-hcl`.
pub const LANGUAGE: &str = "hcl";

pub mod check;
pub mod model;
pub mod parse;
pub mod project;
pub mod refs;
pub mod rename;

/// The HCL [`LanguageAdapter`] (see the crate docs).
#[derive(Debug, Clone, Copy, Default)]
pub struct HclAdapter;

impl HclAdapter {
    pub fn new() -> Self {
        Self
    }

    /// Re-extract refs, contract and doc of every live HCL symbol in `containers` (all HCL
    /// containers when `None`) against `snapshot`. Recomputes `snapshot_id`.
    pub fn relink(snapshot: &mut Snapshot, containers: Option<&BTreeSet<ContainerId>>) {
        let updates: Vec<(SymbolId, SymbolAnalysis)> = {
            let targets: Vec<&SymbolVersion> = snapshot
                .containers
                .iter()
                .filter(|(cid, ctr)| {
                    ctr.language == LANGUAGE && containers.is_none_or(|c| c.contains(*cid))
                })
                .flat_map(|(cid, _)| members(snapshot, cid))
                .collect();
            let analyze =
                |sv: &&SymbolVersion| (sv.symbol_id.clone(), Self::analyze_import(snapshot, sv));
            sace_host::parallel_map(&targets, analyze)
                .unwrap_or_else(|_| targets.iter().map(analyze).collect())
        };
        for (sid, a) in updates {
            if let Some(sv) = snapshot.symbols.get_mut(&sid) {
                let doc = a.doc.unwrap_or_default();
                if sv.refs != a.refs || sv.contract != a.contract || sv.doc != doc {
                    sv.refs = a.refs;
                    sv.contract = a.contract;
                    sv.doc = doc;
                    sv.rehash();
                }
            }
        }
        snapshot.compute_id();
    }

    /// Import the files [`project::discovery`] loaded (a non-UTF-8 file cannot round-trip
    /// through a `String` body, so it stays out).
    fn import_loaded(loaded: &sace_host::Loaded) -> Result<Snapshot, String> {
        loaded.report("sace-adapter-hcl");
        let mut snap = Snapshot::default();
        let extracted = sace_host::parallel_map(&loaded.files, |(rel, text)| {
            let path_slug = sace_model::sha256_hex(rel.as_bytes());
            project::build_file(rel, text, &path_slug)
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

    /// Refs, contract and doc of `symbol` against `overlay`.
    fn analyze(overlay: &Snapshot, symbol: &SymbolVersion) -> SymbolAnalysis {
        let d = describe(&symbol.body);
        SymbolAnalysis {
            refs: refs::resolve(overlay, symbol),
            contract: contract_of(&d, &symbol.body),
            doc: Some(d.doc),
        }
    }

    /// [`Self::analyze`] at import: every unresolved reference is recorded as the tolerated
    /// baseline ([`refs::record`]).
    fn analyze_import(snapshot: &Snapshot, symbol: &SymbolVersion) -> SymbolAnalysis {
        let d = describe(&symbol.body);
        SymbolAnalysis {
            refs: refs::record(snapshot, symbol),
            contract: contract_of(&d, &symbol.body),
            doc: Some(d.doc),
        }
    }
}

impl LanguageAdapter for HclAdapter {
    fn language(&self) -> &str {
        LANGUAGE
    }

    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::DynamicPartial
    }

    /// HCL symbols whose stored edges point at a symbol this tx writes (deleted, renamed or
    /// edited), or whose baseline unresolved edges a written declaration now satisfies, are
    /// re-linked.
    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        let declared: Vec<&SymbolVersion> = writes.values().filter(|sv| sv.alive).collect();
        let affected: Vec<&SymbolVersion> = snapshot
            .live_symbols()
            .map(|(_, sv)| sv)
            .filter(|sv| sv.language == LANGUAGE && !writes.contains_key(&sv.symbol_id))
            .filter(|sv| {
                sv.refs
                    .iter()
                    .any(|e| e.kind != EdgeKind::Unresolved && writes.contains_key(&e.to))
                    || declared.iter().any(|t| refs::awaits(snapshot, sv, t))
            })
            .collect();
        if affected.is_empty() {
            return BTreeMap::new();
        }
        let mut overlay = snapshot.clone();
        for (sid, sv) in writes {
            overlay.symbols.insert(sid.clone(), sv.clone());
        }
        let mut out = BTreeMap::new();
        for sv in affected {
            let refs = refs::resolve(&overlay, sv);
            if refs != sv.refs {
                let mut next = sv.clone();
                next.refs = refs;
                next.rehash();
                out.insert(next.symbol_id.clone(), next);
            }
        }
        out
    }

    /// Canonical Terraform contract compatibility (see [`model::classify_compat`]).
    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        model::classify_compat(old, new)
    }

    /// Exact one-hop reverse impact across the files of a Terraform module and its in-repo
    /// child modules (see [`refs::impacted`]).
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        refs::impacted(snapshot, target)
    }

    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let diags = check::validate(overlay_snapshot, to_check);
        if diags.is_empty() { Ok(()) } else { Err(diags) }
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        project::project(snapshot, container_id)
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

    /// One top-level block or attribute, or one trivia block.
    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        let fail = |line: u32, message: String| ParsedSymbol {
            ok: false,
            syntax_error: Some(SyntaxError { line, message }),
            ..ParsedSymbol::default()
        };
        if body.trim().is_empty() {
            return Ok(fail(1, "empty HCL body".into()));
        }
        if let Some(e) = parse::first_error(body) {
            return Ok(fail(e.line, e.message));
        }
        if parse::partition(body).len() > 1 {
            return Ok(fail(
                1,
                "expected exactly one top-level HCL block or attribute".into(),
            ));
        }
        let d = describe(body);
        Ok(ParsedSymbol {
            ok: true,
            kind: Some(d.kind.clone()),
            namespace: Some(d.namespace.clone()),
            display_name: Some(d.display.clone()),
            visibility: Some("public".into()),
            contract: Some(contract_of(&d, body)),
            doc: Some(d.doc),
            syntax_error: None,
        })
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        let loaded = project::discovery(Path::new(repo_root)).load_repo()?;
        Self::import_loaded(&loaded)
    }

    fn supports_sparse_indexed_import(&self) -> bool {
        true
    }

    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        let loaded = project::discovery(Path::new(repo_root)).load_files(rel_paths)?;
        Self::import_loaded(&loaded)
    }

    /// [`Self::import_files`] of a root holding only `content` at `path`, without touching disk:
    /// the import reads nothing beyond the loaded file.
    fn parse_in_memory(
        &self,
        path: &str,
        content: &str,
    ) -> Result<Snapshot, sace_engine::InMemoryParseError> {
        let loaded = project::discovery(Path::new("")).load_in_memory(path, content);
        Ok(Self::import_loaded(&loaded)?)
    }

    fn is_public(&self, symbol: &SymbolVersion) -> bool {
        sace_engine::visibility_is_one_of(&symbol.visibility, &["public"])
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        is_hcl_path(path).then(|| LANGUAGE.to_string())
    }

    fn analysis_seed_patterns(&self, symbol: &SymbolVersion) -> Vec<String> {
        if symbol.language != LANGUAGE {
            return Vec::new();
        }
        refs::seed_patterns(symbol)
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
        let hcl: BTreeSet<ContainerId> = partial
            .containers
            .iter()
            .filter(|(_, c)| c.language == LANGUAGE)
            .map(|(id, _)| id.clone())
            .collect();
        Self::relink(&mut view, Some(&hcl));
        for (sid, sv) in &mut partial.symbols {
            if let Some(linked) = view.symbols.get(sid) {
                sv.clone_from(linked);
            }
        }
        partial.compute_id();
        Ok(())
    }

    fn rename_symbol_body(
        &self,
        _language: &str,
        body: &str,
        old_name: &str,
        new_name: &str,
        is_definition: bool,
    ) -> Result<(String, usize), String> {
        Ok(rename::rename_in_body(
            body,
            old_name,
            new_name,
            is_definition,
        ))
    }
}

#[cfg(test)]
mod tests;

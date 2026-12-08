use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use sace_engine::{CompatClass, LanguageAdapter, ParsedSymbol, SoundnessMode, SymbolAnalysis};
use sace_model::{
    ContainerId, Contract, Diagnostic, EdgeKind, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};

mod blocks;
mod graph;
mod identifiers;
mod markup;
mod partition;
mod rename;
mod script;
mod validate;

pub use blocks::{BlockKind, SfcBlock, SfcDialect, scan_blocks};

/// Language identifier for single-file components.
pub const LANGUAGE: &str = "sfc";

/// Native Vue, Svelte and Astro adapter.
#[derive(Debug, Clone, Default)]
pub struct SfcAdapter {
    repo_root: Option<std::path::PathBuf>,
    dialect: Option<SfcDialect>,
}

impl SfcAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_repo_root(mut self, root: std::path::PathBuf) -> Self {
        self.repo_root = Some(root);
        self
    }

    #[must_use]
    pub fn with_dialect(mut self, dialect: SfcDialect) -> Self {
        self.dialect = Some(dialect);
        self
    }

    pub(crate) fn serves_path(&self, path: &str) -> bool {
        SfcDialect::from_path(path)
            .is_some_and(|dialect| self.dialect.is_none_or(|active| active == dialect))
    }
}

/// Whether the path names a supported single-file component.
pub fn is_sfc_path(path: &str) -> bool {
    SfcDialect::from_path(path).is_some()
}

impl LanguageAdapter for SfcAdapter {
    fn language(&self) -> &str {
        self.dialect.map_or(LANGUAGE, SfcDialect::language)
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        self.serves_path(path)
            .then(|| SfcDialect::from_path(path))
            .flatten()
            .map(|dialect| dialect.language().to_owned())
    }

    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::DynamicPartial
    }

    fn compute_derived_writes(
        &self,
        _snapshot: &Snapshot,
        _writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }

    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.contract_hash == new.contract_hash {
            CompatClass::Identical
        } else {
            CompatClass::Breaking
        }
    }

    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        snapshot
            .live_symbols()
            .filter(|(_, symbol)| {
                symbol.parent_id.as_ref() == Some(target)
                    || symbol
                        .refs
                        .iter()
                        .any(|edge| edge.kind != EdgeKind::Unresolved && &edge.to == target)
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn validation_auxiliary_files(&self) -> Vec<String> {
        validate::auxiliary_files()
    }

    fn validate_scoped(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        validate::scoped(self, self.repo_root.as_deref(), snapshot, to_check)
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        let mut snapshot =
            partition::import_disk(Path::new(repo_root), None, |path| self.serves_path(path))?;
        graph::relink(self, None, &mut snapshot);
        Ok(snapshot)
    }

    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        let mut snapshot = partition::import_disk(Path::new(repo_root), Some(rel_paths), |path| {
            self.serves_path(path)
        })?;
        graph::relink(self, None, &mut snapshot);
        Ok(snapshot)
    }

    fn parse_in_memory(
        &self,
        path: &str,
        content: &str,
    ) -> Result<Snapshot, sace_engine::InMemoryParseError> {
        let mut snapshot = if self.serves_path(path) {
            partition::import_in_memory(path, content)?
        } else {
            partition::import_in_memory("", "")?
        };
        graph::relink(self, None, &mut snapshot);
        Ok(snapshot)
    }

    fn is_public(&self, symbol: &SymbolVersion) -> bool {
        sace_engine::visibility_is_one_of(&symbol.visibility, &["export", "exported", "public"])
    }

    fn link_partial_import(
        &self,
        context: &Snapshot,
        partial: &mut Snapshot,
    ) -> Result<(), String> {
        graph::relink(self, Some(context), partial);
        Ok(())
    }

    fn analyze_symbol(
        &self,
        snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<sace_model::DependencyEdge>, Contract), String> {
        let analysis = graph::analyze(self, snapshot, symbol)?;
        Ok((analysis.refs, analysis.contract))
    }

    fn analyze_symbol_with_doc(
        &self,
        snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        graph::analyze(self, snapshot, symbol)
    }

    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        partition::parse_symbol(self.dialect.unwrap_or(SfcDialect::Vue).language(), body)
    }

    fn parse_symbol_in_language(&self, language: &str, body: &str) -> Result<ParsedSymbol, String> {
        partition::parse_symbol(language, body)
    }

    fn rename_symbol_body(
        &self,
        language: &str,
        body: &str,
        old_name: &str,
        new_name: &str,
        _is_definition: bool,
    ) -> Result<(String, usize), String> {
        rename::rename(language, body, old_name, new_name)
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let container = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("container `{container_id}` not found"))?;
        let mut members = snapshot.live_symbols_in_container(container_id);
        members.retain(|symbol| symbol.kind != "vue_slot");
        members.sort_unstable_by(|left, right| {
            (left.order_rank, &left.symbol_id).cmp(&(right.order_rank, &right.symbol_id))
        });
        let mut source = String::new();
        let mut map = Vec::with_capacity(members.len());
        let mut line = 1_u32;
        for symbol in members {
            let start_byte = source.len();
            source.push_str(&symbol.body);
            map.push(sace_model::SymbolMapEntry {
                start_byte,
                end_byte: source.len(),
                symbol_id: Some(symbol.symbol_id.clone()),
                line_offset: line,
            });
            line = line.saturating_add(
                u32::try_from(symbol.body.matches('\n').count()).unwrap_or(u32::MAX),
            );
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(container.path_meta.clone(), source)]),
            maps: BTreeMap::from([(container.path_meta.clone(), map)]),
        })
    }
}

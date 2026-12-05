//! Native Python language adapter.

use sace_engine::{CompatClass, LanguageAdapter, ParsedSymbol, SoundnessMode, SymbolAnalysis};
use sace_model::{
    ContainerId, Contract, DependencyEdge, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

mod boundary;
mod compat;
mod contract;
pub mod conventions;
mod discover;
mod extract;
mod header;
mod project;
mod rename;
mod resolve;
mod scope;

#[cfg(test)]
mod tests;

mod validate;

/// Language identifier shared with the Python sidecar.
pub const LANGUAGE: &str = "python";

/// Native Python adapter.
#[derive(Debug, Default, Clone)]
pub struct PyAdapter {
    repo_root: Option<PathBuf>,
}

impl PyAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create an adapter rooted at `root` for host toolchain and `.venv` discovery.
    pub fn with_repo_root(root: PathBuf) -> Self {
        Self {
            repo_root: Some(root),
        }
    }

    /// Repository root used to locate host toolchain binaries and `.venv`.
    pub fn repo_root(&self) -> Option<&Path> {
        self.repo_root.as_deref()
    }
}

impl LanguageAdapter for PyAdapter {
    fn language(&self) -> &str {
        LANGUAGE
    }

    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::DynamicPartial
    }

    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        let parents: BTreeSet<_> = writes
            .values()
            .filter(|symbol| symbol.language == LANGUAGE)
            .filter_map(|symbol| symbol.parent_id.as_ref())
            .collect();
        if parents.is_empty() {
            return BTreeMap::new();
        }
        let mut overlay = snapshot.clone();
        overlay.symbols.extend(writes.clone());
        parents
            .into_iter()
            .filter_map(|id| {
                if writes.contains_key(id) {
                    return None;
                }
                let parent = overlay.symbols.get(id).filter(|symbol| symbol.alive)?;
                let source = project::symbol_source(&overlay, parent);
                let parsed = extract::Facts::parse_one(&source).ok()?;
                let contract = parsed.contract?;
                if parent.contract == contract {
                    return None;
                }
                let mut parent = parent.clone();
                parent.contract = contract;
                parent.rehash();
                Some((id.clone(), parent))
            })
            .collect()
    }

    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        compat::compatible(old, new, LANGUAGE)
    }

    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        resolve::impacted(snapshot, target)
    }

    fn validation_auxiliary_files(&self) -> Vec<String> {
        validate::AUXILIARY_FILES
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    fn validate_scoped(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        validate::validate_scoped(self, self.repo_root(), snapshot, to_check)
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        project::project_container(snapshot, container_id)
    }

    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        extract::Facts::parse_one(body)
    }

    fn analyze_symbol(
        &self,
        snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        let analysis = self.analyze_symbol_with_doc(snapshot, symbol)?;
        Ok((analysis.refs, analysis.contract))
    }

    fn analyze_symbol_with_doc(
        &self,
        snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        let body = project::symbol_source(snapshot, symbol);
        let (source, parsed, offset) =
            extract::parse_body(&body).ok_or("Python symbol exceeds Ruff's byte limit")?;
        let statements = extract::declarations(parsed.syntax(), offset);
        if !parsed.has_no_syntax_errors() && symbol.kind != "unparsed" {
            let error = parsed.errors().first().map_or_else(
                || "unsupported Python syntax".to_string(),
                ToString::to_string,
            );
            return Err(format!("{}: {error}", symbol.display_name));
        }

        let facts = match symbol.kind.as_str() {
            "unparsed" | "statement" => None,
            "import" => statements
                .iter()
                .find(|stmt| {
                    matches!(
                        stmt,
                        ruff_python_ast::Stmt::Import(_) | ruff_python_ast::Stmt::ImportFrom(_)
                    )
                })
                .map(|stmt| extract::Facts::of(&source, stmt)),
            _ => {
                let [statement] = statements else {
                    return Err(format!(
                        "{} must contain one Python declaration",
                        symbol.display_name
                    ));
                };
                let facts = extract::Facts::of(&source, statement);
                let expected_kind = match symbol.kind.as_str() {
                    "method" => "function",
                    "async_method" => "async_function",
                    other => other,
                };
                if facts.kind != expected_kind {
                    return Err(format!(
                        "{} must remain a Python {expected_kind}",
                        symbol.display_name
                    ));
                }
                Some(facts)
            }
        };
        let default_surface = if symbol.kind == "unparsed" {
            "<unparsed>"
        } else {
            "..."
        };
        let (surface, doc) = facts.map_or_else(
            || {
                let surface = if symbol.kind == "statement" {
                    boundary::append(default_surface.to_string(), statements)
                } else {
                    default_surface.to_string()
                };
                (surface, String::new())
            },
            |facts| (facts.surface, facts.doc),
        );
        let (_, refs_parsed, refs_offset) =
            extract::parse_body(&symbol.body).ok_or("Python symbol exceeds Ruff's byte limit")?;
        let refs = resolve::Index::new(snapshot, &BTreeSet::new()).refs(
            symbol,
            extract::declarations(refs_parsed.syntax(), refs_offset),
        );
        Ok(SymbolAnalysis {
            refs,
            contract: Contract::new(LANGUAGE, surface),
            doc: Some(doc),
        })
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        let root = Path::new(repo_root);
        let mut snapshot = discover::read_snapshot(root, &discover::discover(root)?)?;
        let roots = roots::from_disk(
            root,
            snapshot
                .containers
                .values()
                .map(|container| container.path_meta.as_str()),
        );
        resolve::link(None, &mut snapshot, &roots);
        Ok(snapshot)
    }

    fn import_files(&self, repo_root: &str, paths: &[String]) -> Result<Snapshot, String> {
        let root = Path::new(repo_root);
        let requested: BTreeSet<_> = paths
            .iter()
            .map(|path| discover::normalize(path))
            .filter(|path| discover::is_python(path))
            .collect();
        // An earlier file with the same readable slug can claim an unsuffixed symbol ID.
        // Include those files during extraction so partial imports use the full import's IDs.
        let id_prefixes: BTreeSet<_> = requested
            .iter()
            .map(|path| format!("{}__", extract::path_slug(path)))
            .collect();
        let mut candidates = Vec::new();
        if !requested.is_empty() {
            candidates.extend(discover::discover(root)?.into_iter().filter(|path| {
                let prefix = format!("{}__", extract::path_slug(path));
                id_prefixes.iter().any(|requested| {
                    prefix.starts_with(requested.as_str()) || requested.starts_with(prefix.as_str())
                })
            }));
        }
        let mut snapshot = discover::read_snapshot(root, &candidates)?;
        let roots = roots::from_disk(
            root,
            snapshot
                .containers
                .values()
                .map(|container| container.path_meta.as_str()),
        );
        snapshot
            .containers
            .retain(|_, container| requested.contains(&container.path_meta));
        snapshot
            .symbols
            .retain(|_, symbol| snapshot.containers.contains_key(&symbol.container_id));
        resolve::link(None, &mut snapshot, &roots);
        Ok(snapshot)
    }

    /// [`Self::import_files`] of a root holding only `content` at `path`, read from memory. Such
    /// a root has no `pyproject.toml`, so no source roots are configured either.
    fn parse_in_memory(
        &self,
        path: &str,
        content: &str,
    ) -> Result<Snapshot, sace_engine::InMemoryParseError> {
        let files = discover::load_in_memory(path, content);
        let mut snapshot = extract::import_texts(
            files
                .iter()
                .map(|(path, source)| (path.as_str(), source.as_str())),
        )?;
        resolve::link(None, &mut snapshot, &BTreeSet::new());
        Ok(snapshot)
    }

    fn is_public(&self, symbol: &SymbolVersion) -> bool {
        conventions::is_public(symbol)
    }

    fn is_test(&self, symbol: &SymbolVersion) -> bool {
        conventions::is_test(symbol)
    }

    fn skipped_test_markers(&self, symbol: &SymbolVersion) -> usize {
        conventions::skipped_test_markers(symbol)
    }

    fn test_probe_markers(&self) -> Vec<String> {
        conventions::test_probe_markers()
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        discover::is_python(path).then(|| LANGUAGE.to_string())
    }

    fn link_partial_import(
        &self,
        context: &Snapshot,
        partial: &mut Snapshot,
    ) -> Result<(), String> {
        resolve::link(Some(context), partial, &BTreeSet::new());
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
        rename::rename(body, old_name, new_name, is_definition)
    }
}

mod roots;

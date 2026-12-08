use sace_engine::{
    CompatClass, LanguageAdapter, ParsedSymbol, SoundnessMode, SymbolAnalysis, SyntaxError,
};
use sace_model::{
    ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub mod conventions;
mod extract;
mod lsp;
mod move_containers;
mod project;
mod rename;
mod resolve;
mod validate;

/// Language identifier for TypeScript and JavaScript containers.
pub const LANGUAGE: &str = "typescript";

/// Which TypeScript compiler validates staged sources (`[adapters.typescript] checker` in
/// `sace.toml`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Checker {
    /// `tsgo` when one is installed (project-local first, then `PATH`), validating in place
    /// through its warm `--lsp` server; otherwise `tsc` (project-local first, then `PATH`).
    #[default]
    Auto,
    /// Only `tsgo`; validation fails when none is installed.
    Tsgo,
    /// Only `tsc` (e.g. a project whose pinned `tsgo` preview is broken): never `tsgo`, so
    /// never the in-place language server either.
    Tsc,
}

impl Checker {
    /// Every accepted configuration value, in documentation order.
    pub const NAMES: [&'static str; 3] = ["auto", "tsgo", "tsc"];

    /// The configuration value naming this checker.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Tsgo => "tsgo",
            Self::Tsc => "tsc",
        }
    }

    /// The compilers this checker may run, in order of preference.
    pub(crate) fn tools(self) -> &'static [&'static str] {
        match self {
            Self::Auto => &["tsgo", "tsc"],
            Self::Tsgo => &["tsgo"],
            Self::Tsc => &["tsc"],
        }
    }
}

impl std::str::FromStr for Checker {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "auto" => Ok(Self::Auto),
            "tsgo" => Ok(Self::Tsgo),
            "tsc" => Ok(Self::Tsc),
            other => Err(format!(
                "unknown TypeScript checker `{other}` (expected one of: {})",
                Self::NAMES.join(", ")
            )),
        }
    }
}

/// In-process TypeScript and JavaScript adapter.
#[derive(Debug, Default)]
pub struct TsAdapter {
    repo_root: Option<PathBuf>,
    layout_project: Option<PathBuf>,
    checker: Checker,
    /// Warm `tsgo --lsp` servers that validate staged sources in place against `repo_root`
    /// (#247), one per root and executable.
    lsp: lsp::LspPool,
}

impl TsAdapter {
    /// Create an adapter for a repository at `root`.
    pub fn with_repo_root(root: PathBuf) -> Self {
        Self {
            repo_root: Some(root),
            ..Self::default()
        }
    }

    /// Select the compiler that validates staged sources (default [`Checker::Auto`]).
    #[must_use]
    pub fn with_checker(mut self, checker: Checker) -> Self {
        self.checker = checker;
        self
    }

    /// The compiler that validates staged sources.
    pub fn checker(&self) -> Checker {
        self.checker
    }

    /// Select a repo-relative TypeScript project for validation.
    pub fn with_layout_project(mut self, project: PathBuf) -> Self {
        self.layout_project = Some(project);
        self
    }

    /// Repository used to locate project and dependency configuration.
    pub fn repo_root(&self) -> Option<&Path> {
        self.repo_root.as_deref()
    }

    /// Repo-relative TypeScript project selected for validation.
    pub fn layout_project(&self) -> Option<&Path> {
        self.layout_project.as_deref()
    }

    /// Contract and doc from each declaration, edges from one shared graph index.
    fn analyze_all(
        &self,
        snapshot: &Snapshot,
        symbols: &[&SymbolVersion],
    ) -> Vec<Result<SymbolAnalysis, String>> {
        // @sace-calls analyze_declaration
        let mut out: Vec<Result<SymbolAnalysis, String>> = symbols
            .iter()
            .map(|symbol| Self::analyze_declaration(snapshot, symbol))
            .collect();
        let (slots, linked): (Vec<_>, Vec<&SymbolVersion>) = out
            .iter_mut()
            .zip(symbols)
            .filter(|(analysis, symbol)| analysis.is_ok() && symbol.kind != "trivia")
            .map(|(analysis, symbol)| (analysis, *symbol))
            .unzip();
        if linked.is_empty() {
            return out;
        }
        let edges = resolve::symbol_edges(
            snapshot,
            &linked,
            self.repo_root(),
            self.layout_project(),
            &project::project,
        );
        for (slot, edges) in slots.into_iter().zip(edges) {
            match edges {
                Ok(refs) => {
                    if let Ok(analysis) = slot {
                        analysis.refs = refs;
                    }
                }
                Err(error) => *slot = Err(error),
            }
        }
        out
    }

    fn analyze_declaration(
        snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        if matches!(symbol.kind.as_str(), "trivia" | "binding_group") {
            return Ok(SymbolAnalysis {
                refs: symbol.refs.clone(),
                contract: Contract::new(LANGUAGE, ""),
                doc: Some(String::new()),
            });
        }
        let source_type = snapshot
            .containers
            .get(&symbol.container_id)
            .and_then(|container| project::source_type(&container.path_meta))
            .unwrap_or_else(oxc_span::SourceType::tsx);
        let method = symbol.kind == "method";
        let binding = symbol
            .parent_id
            .as_ref()
            .and_then(|parent| snapshot.symbols.get(parent))
            .is_some_and(|parent| parent.kind == "binding_group");
        let wrapped;
        let body = if method {
            wrapped = format!("class __Sace {{\n{}\n}}", symbol.body);
            &wrapped
        } else if binding {
            let export = if symbol.visibility == "exported" {
                "export "
            } else {
                ""
            };
            wrapped = format!("{export}{} {}", symbol.kind, symbol.body);

            &wrapped
        } else {
            &symbol.body
        };
        // Import tolerates pre-existing parser errors; writing an edited declaration does not.
        // Class methods may depend on sibling declarations (for example, private fields).
        let parsed = extract::inspect(body, source_type, !method);
        if let Some(error) = parsed.error {
            let line = if method {
                error.line.saturating_sub(1).max(1)
            } else {
                error.line
            };
            return Err(format!("line {line}: {}", error.message));
        }
        let [declaration] = parsed.declarations.as_slice() else {
            return Err("expected one TypeScript or JavaScript declaration".into());
        };
        let declaration = if method {
            let [method] = declaration.children.as_slice() else {
                return Err("expected one TypeScript or JavaScript method".into());
            };
            method
        } else {
            declaration
        };
        Ok(SymbolAnalysis {
            refs: symbol.refs.clone(),
            contract: Contract::new(LANGUAGE, &declaration.surface),
            doc: Some(declaration.doc.clone()),
        })
    }
    /// The confined on-disk file and TS 7 `--lsp` compiler answering `main` queries about the
    /// repo-relative `container_path`; `None` when disabled, escaping the root, or unavailable.
    fn lsp_target_on_main(&self, container_path: &str) -> Option<MainLspTarget> {
        if self.checker == Checker::Tsc
            || std::env::var_os("SACE_TS_LSP").is_some_and(|value| value == "0")
        {
            return None;
        }
        let rel_path = Path::new(container_path);
        if !validate::workspace::safe_relative_path(rel_path) {
            return None;
        }
        let root = self.repo_root.as_deref().filter(|root| root.is_dir())?;
        let canon_root = sace_host::canonical_plain(root).ok()?;
        let abs = canon_root.join(rel_path);
        let canon_abs = sace_host::canonical_plain(&abs).ok()?;
        if !canon_abs.starts_with(&canon_root) || !canon_abs.is_file() {
            return None;
        }
        let project_dir = canon_abs
            .parent()
            .filter(|d| d.starts_with(&canon_root))
            .unwrap_or(&canon_root);
        let bins = sace_host::ProjectBins {
            start: project_dir,
            root: &canon_root,
        };
        let executable = validate::compiler::discover_ts7_lsp(bins, &self.lsp)?;
        Some(MainLspTarget {
            executable,
            root: canon_root,
            file: canon_abs,
        })
    }

    /// Resolve the committed `main` definition `(container_path, 1_based_line)` for a call site
    /// inside `container_path` using a read-only TS 7 LSP session, if available.
    pub fn resolve_ts_definition_on_main(
        &self,
        container_path: &str,
        line_1_based: usize,
        character_0_based: usize,
    ) -> Option<(String, usize)> {
        // @sace-calls definition_on_main
        let target = self.lsp_target_on_main(container_path)?;
        let locations = self
            .lsp
            .definition_on_main(
                &target.executable,
                &target.root,
                self.layout_project.as_deref(),
                &target.file,
                line_1_based.saturating_sub(1),
                character_0_based,
            )
            .ok()?;
        repo_relative_lines(locations, &target.root)
            .into_iter()
            .next()
    }

    /// Committed `main` references `(container_path, 1_based_line)` to the identifier declared at
    /// `(line, character)` of `container_path`, deduplicated and confined to the repository;
    /// `None` when no read-only TS 7 LSP session can answer. Line 0 sends no query and only
    /// answers whether one can.
    pub fn resolve_ts_references_on_main(
        &self,
        container_path: &str,
        line_1_based: usize,
        character_0_based: usize,
    ) -> Option<Vec<(String, usize)>> {
        // @sace-calls references_on_main
        let target = self.lsp_target_on_main(container_path)?;
        if line_1_based == 0 {
            return Some(Vec::new());
        }
        let locations = self
            .lsp
            .references_on_main(
                &target.executable,
                &target.root,
                self.layout_project.as_deref(),
                &target.file,
                line_1_based.saturating_sub(1),
                character_0_based,
            )
            .ok()??;
        let mut seen = BTreeSet::new();
        let mut references = repo_relative_lines(locations, &target.root);
        references.retain(|reference| seen.insert(reference.clone()));
        Some(references)
    }
}

/// A confined `main` file with the repository root and TS 7 compiler that serve it.
struct MainLspTarget {
    executable: PathBuf,
    root: PathBuf,
    file: PathBuf,
}

/// `(repo-relative path, 1-based line)` of every location inside `root`; others are dropped.
fn repo_relative_lines(locations: Vec<lsp::LspLocation>, root: &Path) -> Vec<(String, usize)> {
    locations
        .into_iter()
        .filter_map(|location| {
            let rel = lsp::uri_to_relative_path(&lsp::file_uri(&location.path), root)?;
            let rel = rel.to_str()?.replace('\\', "/");
            validate::workspace::safe_relative_path(Path::new(&rel))
                .then(|| (rel, location.line.saturating_add(1)))
        })
        .collect()
}

impl TsAdapter {
    /// `project::import` of a root holding only `content` at `path`, read from memory. Such a
    /// root has no `node_modules` and no JSON configuration, so resolution reads no disk either
    /// (`link_snapshot` without a root never touches the file system).
    fn import_in_memory(&self, path: &str, content: &str) -> Result<Snapshot, String> {
        // `project::source_type` already refuses every skipped directory.
        let loaded = sace_host::WorkspaceDiscovery::new(Path::new(""))
            .select(|relative| project::source_type(relative).is_some())
            .load_in_memory(path, content);
        loaded.report("sace-adapter-ts");
        let mut snapshot = Snapshot::default();
        for (relative, text) in loaded.files {
            let Some(source_type) = project::source_type(&relative) else {
                continue;
            };
            let (container, symbols) = project::build_file(&relative, &text, source_type);
            snapshot
                .containers
                .insert(container.container_id.clone(), container);
            snapshot.symbols.extend(
                symbols
                    .into_iter()
                    .map(|symbol| (symbol.symbol_id.clone(), symbol)),
            );
        }
        resolve::link_snapshot(
            &mut snapshot,
            None,
            self.layout_project(),
            &project::project,
        )?;
        snapshot.compute_id();
        Ok(snapshot)
    }
}

impl LanguageAdapter for TsAdapter {
    fn language(&self) -> &str {
        LANGUAGE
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
        resolve::classify_compat(old, new)
    }

    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        resolve::impacted(snapshot, target)
    }

    fn impacted_in_language(
        &self,
        snapshot: &Snapshot,
        language: &str,
        targets: &BTreeSet<SymbolId>,
    ) -> Option<BTreeSet<SymbolId>> {
        Some(sace_engine::reverse_dependents(
            snapshot, language, targets, true,
        ))
    }

    fn validation_auxiliary_files(&self) -> Vec<String> {
        validate::auxiliary_files(self.layout_project())
    }

    fn validate_scoped(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.validate_scoped_with_hints(snapshot, to_check, sace_engine::ValidationHints::default())
    }

    fn validate_scoped_with_hints(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
        hints: sace_engine::ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        let workspace = validate::ValidationWorkspace {
            repo_root: self.repo_root(),
            project: self.layout_project(),
            checker: self.checker,
        };
        validate::validate(self, &self.lsp, &workspace, snapshot, to_check, &hints)
    }

    fn rename_symbol_body(
        &self,
        _language: &str,
        body: &str,
        old_name: &str,
        new_name: &str,
        is_definition: bool,
    ) -> Result<(String, usize), String> {
        rename::rename_symbol_body(body, old_name, new_name, is_definition)
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        project::project(snapshot, container_id)
    }

    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        let source_type = oxc_span::SourceType::ts();
        let mut parsed = extract::inspect(body, source_type, true);
        if parsed.error.is_some() {
            let with_jsx = extract::inspect(body, source_type.with_jsx(true), true);
            if with_jsx.error.is_none() {
                parsed = with_jsx;
            }
        }
        let [declaration] = parsed.declarations.as_slice() else {
            return Ok(ParsedSymbol {
                syntax_error: parsed.error.or_else(|| {
                    Some(SyntaxError {
                        line: 1,
                        message: "expected one TypeScript or JavaScript declaration".into(),
                    })
                }),
                ..ParsedSymbol::default()
            });
        };
        if let Some(error) = parsed.error {
            return Ok(ParsedSymbol {
                syntax_error: Some(error),
                ..ParsedSymbol::default()
            });
        }
        if declaration.kind == "binding_group" {
            return Ok(ParsedSymbol {
                syntax_error: Some(SyntaxError {
                    line: 1,
                    message: "expected one variable binding".into(),
                }),
                ..ParsedSymbol::default()
            });
        }
        Ok(ParsedSymbol {
            ok: true,
            kind: Some(declaration.kind.into()),
            namespace: Some(declaration.namespace.into()),
            display_name: Some(declaration.name.clone()),
            visibility: Some(declaration.visibility.into()),
            contract: Some(Contract::new(LANGUAGE, &declaration.surface)),
            doc: Some(declaration.doc.clone()),
            syntax_error: None,
        })
    }

    fn analyze_symbol_with_doc(
        &self,
        snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        self.analyze_all(snapshot, &[symbol])
            .pop()
            .unwrap_or_else(|| Err("TypeScript analysis returned no result".into()))
    }

    fn analyze_symbols_with_doc(
        &self,
        snapshot: &Snapshot,
        symbols: &[&SymbolVersion],
    ) -> Option<Vec<Result<SymbolAnalysis, String>>> {
        Some(self.analyze_all(snapshot, symbols))
    }

    fn analyze_symbol(
        &self,
        snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<sace_model::DependencyEdge>, Contract), String> {
        let analysis = self.analyze_symbol_with_doc(snapshot, symbol)?;
        Ok((analysis.refs, analysis.contract))
    }

    fn module_requests(&self, symbol: &SymbolVersion) -> Vec<String> {
        if symbol.language == LANGUAGE {
            extract::module_requests(&symbol.body)
        } else {
            Vec::new()
        }
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        project::import(Path::new(repo_root), None, self.layout_project())
    }

    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        project::import(Path::new(repo_root), Some(rel_paths), self.layout_project())
    }

    fn parse_in_memory(
        &self,
        path: &str,
        content: &str,
    ) -> Result<Snapshot, sace_engine::InMemoryParseError> {
        self.import_in_memory(path, content)
            .map_err(sace_engine::InMemoryParseError::Failed)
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

    fn link_partial_import(
        &self,
        context: &Snapshot,
        partial: &mut Snapshot,
    ) -> Result<(), String> {
        self.link_partial_import_at(context, partial, None)
    }

    fn import_with_source_aliases(
        &self,
        repo_root: &str,
        paths: Option<&[String]>,
        aliases: &BTreeMap<String, Vec<u8>>,
    ) -> Result<Snapshot, String> {
        sace_host::with_source_aliases(sace_host::SourceAliases::new(aliases.clone()), || {
            match paths {
                Some(paths) => self.import_files(repo_root, paths),
                None => self.import_repo(repo_root),
            }
        })
    }

    fn is_import_resolution_input(&self, path: &str) -> bool {
        // A tsconfig can extend an arbitrarily named JSON file.
        project::source_type(path).is_some()
            || Path::new(path).extension().is_some_and(|ext| ext == "json")
    }

    fn supports_sparse_indexed_import(&self) -> bool {
        true
    }

    fn sparse_indexed_import_auxiliary_file(&self, path: &str) -> bool {
        resolve::is_disk_resolution_input(Path::new(path))
    }

    fn reconcile_indexed_import(
        &self,
        input: &sace_engine::IndexedImport<'_>,
        partial: &mut Snapshot,
    ) -> Result<Option<sace_engine::IndexedImportResult>, String> {
        resolve::reconcile_indexed_import(input, partial, self.layout_project())
    }

    fn preserve_import_links(
        &self,
        previous: &Snapshot,
        partial: &mut Snapshot,
    ) -> Result<bool, String> {
        resolve::preserve_import_links(previous, partial)
    }

    fn link_partial_import_at(
        &self,
        context: &Snapshot,
        partial: &mut Snapshot,
        repo_root: Option<&Path>,
    ) -> Result<(), String> {
        resolve::link_partial(
            context,
            partial,
            repo_root.or(self.repo_root()),
            self.layout_project(),
            &project::project,
        )
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        project::source_type(path).map(|_| LANGUAGE.into())
    }

    fn move_advisory_candidate(&self, _language: &str) -> Option<fn(&str) -> bool> {
        Some(move_containers::may_contain_computed_specifier)
    }

    fn plan_move_containers(
        &self,
        snapshot: &Snapshot,
        moves: &[sace_engine::ContainerMoveRequest],
    ) -> Result<sace_engine::MovePlan, String> {
        move_containers::plan_move_containers(
            snapshot,
            moves,
            self.repo_root(),
            self.layout_project(),
        )
    }
    fn resolve_definition_on_main(
        &self,
        _language: &str,
        container_path: &str,
        line_1_based: usize,
        character_0_based: usize,
    ) -> Option<(String, usize)> {
        self.resolve_ts_definition_on_main(container_path, line_1_based, character_0_based)
    }
    fn resolve_references_on_main(
        &self,
        _language: &str,
        container_path: &str,
        line_1_based: usize,
        character_0_based: usize,
    ) -> Option<Vec<(String, usize)>> {
        self.resolve_ts_references_on_main(container_path, line_1_based, character_0_based)
    }
    fn unresolved_member_call_scope_compatible(
        &self,
        _language: &str,
        target_path: &str,
        caller_path: &str,
        read_file: &mut dyn FnMut(&str) -> Option<String>,
    ) -> bool {
        // @sace-calls unresolved_member_call_scope_compatible
        validate::workspace::unresolved_member_call_scope_compatible(
            target_path,
            caller_path,
            read_file,
        )
    }
}

#[cfg(test)]
mod tests;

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
}

impl TsAdapter {
    /// `project::import` of a root holding only `content` at `path`, read from memory. Such a
    /// root has no `node_modules` and no JSON configuration, so resolution reads no disk either
    /// (`link_snapshot` without a root never touches the file system).
    fn import_in_memory(&self, path: &str, content: &str) -> Result<Snapshot, String> {
        /// `project::import`'s per-file byte cap.
        const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
        // `project::source_type` already refuses every skipped directory.
        let loaded = sace_host::WorkspaceDiscovery::new(Path::new(""))
            .select(|relative| project::source_type(relative).is_some())
            .filter_ignored(false)
            .root_gitignore(false)
            .max_file_bytes(MAX_FILE_BYTES)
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
        let mut analysis = Self::analyze_declaration(snapshot, symbol)?;
        if symbol.kind != "trivia" {
            analysis.refs = resolve::symbol_edges(
                snapshot,
                symbol,
                self.repo_root(),
                self.layout_project(),
                &project::project,
            )?;
        }
        Ok(analysis)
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
}

#[cfg(test)]
mod tests {
    use crate::project::{build_file, source_type};
    use crate::{LANGUAGE, TsAdapter};
    use sace_engine::LanguageAdapter;
    use sace_model::{Snapshot, SymbolVersion};
    use std::collections::BTreeMap;

    fn imported(path: &str, text: &str) -> (Snapshot, String) {
        let (container, symbols) = build_file(path, text, source_type(path).expect("source type"));
        let id = container.container_id.clone();
        let snapshot = Snapshot::from_maps(
            symbols
                .into_iter()
                .map(|symbol| (symbol.symbol_id.clone(), symbol))
                .collect(),
            BTreeMap::from([(id.clone(), container)]),
        );
        (snapshot, id)
    }

    fn symbol<'a>(snapshot: &'a Snapshot, name: &str) -> &'a SymbolVersion {
        snapshot
            .symbols
            .values()
            .find(|symbol| symbol.display_name == name)
            .expect(name)
    }

    fn projection(snapshot: &Snapshot, id: &String, path: &str) -> String {
        TsAdapter::default()
            .project_container(snapshot, id)
            .expect("projected container")
            .files
            .remove(path)
            .expect("projected file")
    }

    #[test]
    fn projects_every_supported_extension_without_normalizing_bytes() {
        let cases = [
            (
                "a.js",
                "#!/usr/bin/env node\r\n'use strict';\r\n// café\r\nexport const a = 1",
            ),
            (
                "a.jsx",
                "export const Box = () => <div title=\"é\">🙂</div>",
            ),
            ("a.mjs", "export default function () {}"),
            ("a.cjs", "\"use strict\"; module.exports = { answer: 42 };"),
            (
                "a.ts",
                "\u{feff}// leading\r\nexport const a: number = 1;\r\nimport type { T } from './x';",
            ),
            (
                "a.tsx",
                "import React from 'react';\nexport const Box = () => <p>🙂</p>\n",
            ),
            (
                "a.mts",
                "type Id = number;\nexport const a: Id = 1; // after",
            ),
            (
                "a.cts",
                "import fs = require('node:fs');\nexport const a = fs;",
            ),
            (
                "a.d.ts",
                "declare namespace API { type Id = string }\r\nexport declare function get(id: API.Id): string;\r\n",
            ),
            ("empty.ts", ""),
            ("comments.ts", "// just a comment"),
        ];
        for (path, text) in cases {
            let (snapshot, id) = imported(path, text);
            assert_eq!(projection(&snapshot, &id, path), text, "{path}");
        }
    }

    #[test]
    fn extracts_namespace_contracts_decorators_methods_and_jsdoc() {
        let text = concat!(
            "/** Represents an ID. */\n",
            "export interface Id { key: number }\n",
            "export const Id: number = 1;\n",
            "export type Result<T> = T | undefined;\n",
            "export enum Mode { Fast, Safe }\n",
            "namespace Internal { export const value = 3; }\n",
            "/** Public class. */\n",
            "@sealed\nexport class Client {\n",
            "  /** Read the current value. */\n",
            "  @measure\n  read(input: Id): number { return input.key; }\n",
            "  private reset() {}\n",
            "}\n",
        );
        let (snapshot, id) = imported("a.ts", text);
        assert_eq!(projection(&snapshot, &id, "a.ts"), text);
        let ids = snapshot
            .symbols
            .values()
            .filter(|symbol| symbol.display_name == "Id")
            .collect::<Vec<_>>();
        assert_eq!(ids.len(), 2);
        assert!(
            ids.iter()
                .any(|symbol| symbol.kind == "interface" && symbol.doc == "Represents an ID.")
        );
        assert!(
            ids.iter()
                .any(|symbol| symbol.contract.surface == "const Id: number")
        );
        assert_eq!(
            symbol(&snapshot, "Result").contract.surface,
            "type Result<T> = T | undefined"
        );
        assert_eq!(symbol(&snapshot, "Mode").namespace, "both");
        assert_eq!(symbol(&snapshot, "Internal").kind, "namespace");
        let class = symbol(&snapshot, "Client");
        assert_eq!(class.doc, "Public class.");
        assert!(class.body.contains("@sealed"));
        let method = symbol(&snapshot, "Client.read");
        assert_eq!(method.parent_id.as_ref(), Some(&class.symbol_id));
        assert_eq!(method.doc, "Read the current value.");
        assert!(method.body.contains("@measure"));
        assert_eq!(
            method.contract.surface,
            "method read: (input: Id) => number"
        );
        assert_eq!(symbol(&snapshot, "Client.reset").visibility, "private");
    }

    #[test]
    fn projects_edits_additions_tombstones_and_consecutive_byte_ranges() {
        let text = "import 'setup';\r\nclass Box {\r\n  first(): string { return 'é'; }\r\n  second() {}\r\n}\r\nexport const after = 3;";
        let (mut snapshot, id) = imported("edit.ts", text);
        let first = symbol(&snapshot, "Box.first").symbol_id.clone();
        let second = symbol(&snapshot, "Box.second").symbol_id.clone();
        let after = symbol(&snapshot, "after").clone();
        let method = snapshot.symbols.get_mut(&first).expect("first");
        method.body = "first(): string { return '👋'; }".into();
        method.rehash();
        let removed = snapshot.symbols.get_mut(&second).expect("second");
        *removed = removed.deleted();
        let mut addition = after.clone();
        addition.symbol_id = "fresh".into();
        addition.display_name = "fresh".into();
        addition.source_line = None;
        addition.order_rank = addition.order_rank.saturating_add(1024);
        addition.body = "export const fresh = 4;".into();
        addition.rehash();
        snapshot
            .symbols
            .insert(addition.symbol_id.clone(), addition);
        snapshot
            .containers
            .get_mut(&id)
            .expect("module")
            .members
            .push("fresh".into());

        let projected = TsAdapter::default()
            .project_container(&snapshot, &id)
            .expect("projection");
        let content = &projected.files["edit.ts"];
        assert_eq!(
            content,
            "import 'setup';\r\nclass Box {\r\n  first(): string { return '👋'; }\r\n}\r\nexport const after = 3;\nexport const fresh = 4;"
        );
        let mut cursor = 0;
        let mut method_range = None;
        for range in &projected.maps["edit.ts"] {
            assert_eq!(range.start_byte, cursor);
            assert!(content.is_char_boundary(range.start_byte));
            assert!(content.is_char_boundary(range.end_byte));
            if range.symbol_id.as_ref() == Some(&first) {
                method_range = content.get(range.start_byte..range.end_byte);
                assert_eq!(range.line_offset, 1);
            }
            cursor = range.end_byte;
        }
        assert_eq!(cursor, content.len());
        assert_eq!(method_range, Some("first(): string { return '👋'; }"));
    }

    #[test]
    fn malformed_sources_preserve_bytes_and_report_parse_errors() {
        for text in [
            "export const good = 1;\r\nfunction {",
            "const broken = '\u{2028}unterminated;",
            "export const bad = <div>",
            "export const x = \0;",
            "class Foo { #x: number; f( {",
        ] {
            let (snapshot, id) = imported("bad.tsx", text);
            assert_eq!(projection(&snapshot, &id, "bad.tsx"), text);
            let parsed = TsAdapter::default()
                .parse_symbol(text)
                .expect("parse result");
            assert!(!parsed.ok, "{text:?}");
            assert!(parsed.syntax_error.is_some(), "{text:?}");
        }
    }

    #[test]
    fn reanalyzes_public_signatures_after_edits() {
        let adapter = TsAdapter::default();
        assert_eq!(adapter.language(), LANGUAGE);
        let text =
            "/** Original. */\nexport function read(id: string): number { return id.length; }";
        let (snapshot, _) = imported("a.ts", text);
        let mut read = symbol(&snapshot, "read").clone();
        let original = read.contract.clone();
        read.body =
            "/** Revised. */\nexport function read(id: string): number { return 0; }".into();
        let analysis = adapter
            .analyze_symbol_with_doc(&snapshot, &read)
            .expect("analysis");
        assert_eq!(analysis.contract, original);
        assert_eq!(analysis.doc.as_deref(), Some("Revised."));
        read.body = "export function read(id: number): string { return String(id); }".into();
        let analysis = adapter
            .analyze_symbol_with_doc(&snapshot, &read)
            .expect("analysis");
        assert_ne!(analysis.contract, original);
        assert_eq!(
            analysis.contract.surface,
            "function read: (id: number) => string"
        );

        let jsx = adapter
            .parse_symbol("export const Box = () => <div />")
            .expect("TSX snippet");
        assert!(jsx.ok, "{jsx:?}");
        assert_eq!(jsx.display_name.as_deref(), Some("Box"));
    }

    #[test]
    fn preserves_overloads_as_one_symbol_and_reads_jsdoc_types() {
        let text = concat!(
            "export function key(value: string): string;\n",
            "export function key(value: number): number;\n",
            "export function key(value: string | number) { return value; }\n",
        );
        let (snapshot, id) = imported("overloads.ts", text);
        assert_eq!(projection(&snapshot, &id, "overloads.ts"), text);
        assert_eq!(
            snapshot
                .symbols
                .values()
                .filter(|s| s.kind == "function")
                .count(),
            1
        );
        assert!(
            symbol(&snapshot, "key")
                .contract
                .surface
                .contains("(value: number) => number")
        );

        let js = "/**\n * Read a key.\n * @param {{key: string}} input\n * @returns {string}\n */\nexport function read(input) { return input.key; }";
        let (snapshot, id) = imported("read.js", js);
        assert_eq!(projection(&snapshot, &id, "read.js"), js);
        assert_eq!(
            symbol(&snapshot, "read").contract.surface,
            "export function read: (input: {key: string}) => string"
        );
    }

    #[test]
    fn edits_and_deletes_bindings_without_rewriting_the_statement() {
        let text =
            "export const first = side(),\r\n  second: number = 2, /* keep, note */ third = 3;\r\n";
        let (mut snapshot, id) = imported("bindings.ts", text);
        assert_eq!(projection(&snapshot, &id, "bindings.ts"), text);
        let first = symbol(&snapshot, "first").symbol_id.clone();
        let second = symbol(&snapshot, "second").symbol_id.clone();
        let third = symbol(&snapshot, "third").symbol_id.clone();
        let child = snapshot.symbols.get_mut(&second).expect("second");
        child.body = "second: string = 'two'".into();
        child.rehash();
        let analysis = TsAdapter::default()
            .analyze_symbol_with_doc(&snapshot, &snapshot.symbols[&second])
            .expect("binding analysis");
        assert_eq!(analysis.contract.surface, "const second: string");
        assert_eq!(
            projection(&snapshot, &id, "bindings.ts"),
            "export const first = side(),\r\n  second: string = 'two', /* keep, note */ third = 3;\r\n"
        );
        let removed = snapshot.symbols.get_mut(&first).expect("first");
        *removed = removed.deleted();
        let projected = projection(&snapshot, &id, "bindings.ts");
        assert!(projected.contains("export const \r\n  second: string = 'two',"));
        let removed = snapshot.symbols.get_mut(&third).expect("third");
        *removed = removed.deleted();
        let projected = projection(&snapshot, &id, "bindings.ts");
        assert!(!projected.contains("third"));
        assert!(!projected.contains("side()"));
        assert!(projected.ends_with(";\r\n"));
    }

    #[test]
    fn class_members_do_not_consume_slot_like_user_text() {
        // Source text that looks like the retired per-method marker comment is plain text: it
        // stays literally in the class's own body and round-trips byte-for-byte.
        let tag = ["", "", "sace", "ts", "method"].join("_");
        let marker = format!("/*{tag}:sym_0123456789ab__*/");
        let text = format!("class Box {{ label = '{marker}'; method() {{}} {marker} }}");
        let (snapshot, id) = imported("box.ts", &text);
        assert_eq!(projection(&snapshot, &id, "box.ts"), text);
        let method = symbol(&snapshot, "Box.method");
        assert_eq!(method.kind, "method");
        assert_eq!(method.body, "method() {}");
        let class = symbol(&snapshot, "Box");
        assert_eq!(
            class.body,
            format!("class Box {{ label = '{marker}';  {marker} }}")
        );
    }

    #[test]
    fn class_parent_holds_only_its_own_text_and_round_trips() {
        let text = concat!(
            "/** A box. */\n",
            "export class Box<T> extends Base {\n",
            "  static count = 0;\n",
            "\n",
            "  /** Make one. */\n",
            "  constructor(private value: T) { super(); }\n",
            "\n",
            "  // between\n",
            "  label = 'x';\n",
            "  get size(): number { return 1; }\n",
            "  read(): T;\n",
            "  read(): T { return this.value; }\n",
            "  @log run() {}\n",
            "}\n",
        );
        let (snapshot, id) = imported("box.ts", text);
        assert_eq!(projection(&snapshot, &id, "box.ts"), text);
        let class = symbol(&snapshot, "Box");
        assert_eq!(
            class.body,
            concat!(
                "/** A box. */\n",
                "export class Box<T> extends Base {\n",
                "  static count = 0;\n",
                "\n",
                "  \n",
                "\n",
                "  // between\n",
                "  label = 'x';\n",
                "  \n",
                "}",
            )
        );
        let methods: Vec<&SymbolVersion> = snapshot
            .symbols
            .values()
            .filter(|symbol| symbol.parent_id.as_ref() == Some(&class.symbol_id))
            .collect();
        assert_eq!(methods.len(), 4);
        assert!(
            methods
                .iter()
                .all(|method| sace_host::is_slot_rank(method.order_rank))
        );
        assert_eq!(
            symbol(&snapshot, "Box.read").body,
            "read(): T;\n  read(): T { return this.value; }"
        );
        // Fixed point: importing the projection gives the same symbols.
        let (again, _) = imported("box.ts", &projection(&snapshot, &id, "box.ts"));
        assert_eq!(again.symbols, snapshot.symbols);
    }

    #[test]
    fn editing_the_class_header_or_adding_a_property_keeps_methods_in_place() {
        let text =
            "export class Box {\n  label = 'x';\n\n  read() { return 1; }\n\n  write() {}\n}\n";
        let (mut snapshot, id) = imported("box.ts", text);
        let class_id = symbol(&snapshot, "Box").symbol_id.clone();
        let class = snapshot.symbols.get_mut(&class_id).expect("class");
        class.body = class.body.replace(
            "export class Box {\n  label = 'x';\n",
            "export class Crate<T> implements Sized {\n  label = 'x';\n  size: number = 2;\n",
        );
        class.rehash();
        assert_eq!(
            projection(&snapshot, &id, "box.ts"),
            "export class Crate<T> implements Sized {\n  label = 'x';\n  size: number = 2;\n\n  read() { return 1; }\n\n  write() {}\n}\n"
        );
    }

    #[test]
    fn created_methods_land_before_the_closing_brace_and_deletes_stay_valid() {
        let text =
            "class Box {\n  label = 'x';\n  read() { return 1; }\n}\nexport const after = 1;\n";
        let (mut snapshot, id) = imported("box.ts", text);
        let read = symbol(&snapshot, "Box.read").clone();
        let mut created = read.clone();
        created.symbol_id = "sym_created".into();
        created.display_name = "Box.write".into();
        created.body = "write() {}".into();
        created.source_line = None;
        // A rank from `next_order_rank` (max + 1) or an older adapter: not a slot rank.
        created.order_rank = 7 * 1024;
        created.rehash();
        snapshot.symbols.insert(created.symbol_id.clone(), created);
        snapshot
            .containers
            .get_mut(&id)
            .expect("module")
            .members
            .push("sym_created".into());
        let projected = projection(&snapshot, &id, "box.ts");
        assert_eq!(
            projected,
            "class Box {\n  label = 'x';\n  read() { return 1; }\nwrite() {}\n}\nexport const after = 1;\n"
        );
        let checked = crate::extract::inspect(&projected, oxc_span::SourceType::ts(), true);
        assert!(checked.error.is_none(), "{projected}");
        let removed = snapshot.symbols.get_mut(&read.symbol_id).expect("read");
        *removed = removed.deleted();
        let projected = projection(&snapshot, &id, "box.ts");
        assert_eq!(
            projected,
            "class Box {\n  label = 'x';\n  \nwrite() {}\n}\nexport const after = 1;\n"
        );
    }

    #[test]
    fn binding_groups_add_and_remove_bindings_structurally() {
        let text = "export const a = 1, /* x, y */ b = 2, c = 3;\n";
        let (mut snapshot, id) = imported("bindings.ts", text);
        assert_eq!(projection(&snapshot, &id, "bindings.ts"), text);
        let group = snapshot
            .symbols
            .values()
            .find(|symbol| symbol.kind == "binding_group")
            .expect("group")
            .clone();
        // A binding's leading comment travels with it.
        assert_eq!(group.body, "export const , , ;");
        assert_eq!(symbol(&snapshot, "b").body, "/* x, y */ b = 2");
        let b = symbol(&snapshot, "b").clone();
        let mut d = b.clone();
        d.symbol_id = "sym_d".into();
        d.display_name = "d".into();
        d.body = "d = 4".into();
        d.order_rank = 1;
        d.rehash();
        snapshot.symbols.insert(d.symbol_id.clone(), d);
        snapshot
            .containers
            .get_mut(&id)
            .expect("module")
            .members
            .push("sym_d".into());
        assert_eq!(
            projection(&snapshot, &id, "bindings.ts"),
            "export const a = 1, /* x, y */ b = 2, c = 3, d = 4;\n"
        );
        let removed = snapshot.symbols.get_mut(&b.symbol_id).expect("b");
        *removed = removed.deleted();
        assert_eq!(
            projection(&snapshot, &id, "bindings.ts"),
            "export const a = 1,  c = 3, d = 4;\n"
        );
        for name in ["a", "c"] {
            let sid = symbol(&snapshot, name).symbol_id.clone();
            let removed = snapshot.symbols.get_mut(&sid).expect("binding");
            *removed = removed.deleted();
        }
        let projected = projection(&snapshot, &id, "bindings.ts");
        assert_eq!(projected, "export const   d = 4;\n");
    }
}

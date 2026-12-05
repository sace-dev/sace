pub(crate) use self::pipeline::{ValidationWorkspace, auxiliary_files, validate};

mod pipeline {
    //! Ephemeral TypeScript validation over the projected dependency closure.
    use self::compiler::{
        collect_compiler_diagnostics, collect_lint_diagnostics, compiler_config, project_tool,
        run_oxlint, run_type_checker,
    };
    use self::workspace::{
        group_targets, load_checkout_configs, materialize_overlay, safe_relative_path,
    };
    use crate::Checker;
    use crate::lsp::{self, LspPool};
    use oxc_allocator::Allocator;
    use oxc_parser::Parser;
    use oxc_span::SourceType;
    use sace_adapter_config::ConfigAdapter;
    use sace_engine::adapter::{VALIDATION_INPUT_KIND, matches_validation_auxiliary_file};
    use sace_engine::overlay::{self, ContainerOverlay, OverlayContainer};
    use sace_engine::{LanguageAdapter, ValidationHints};
    use sace_model::{ContainerId, Diagnostic, Snapshot, SymbolId, SymbolMapEntry};
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::path::{Path, PathBuf};

    pub(crate) fn auxiliary_files(project: Option<&Path>) -> Vec<String> {
        let mut patterns = [
            "tsconfig.json",
            "tsconfig.*.json",
            "package.json",
            "jsconfig.json",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
        if let Some(project) = project.filter(|path| safe_relative_path(path)) {
            let project = project.to_string_lossy().to_string();
            if !matches_validation_auxiliary_file(&project, &patterns) {
                patterns.push(project);
            }
        }
        patterns
    }

    #[derive(Debug)]
    pub(crate) struct ValidationWorkspace<'a> {
        pub(crate) repo_root: Option<&'a Path>,
        pub(crate) project: Option<&'a Path>,
        pub(crate) checker: Checker,
    }

    #[derive(Debug, Default)]
    struct ValidationSource {
        text: String,
        map: Vec<SymbolMapEntry>,
        checked: Option<SymbolId>,
        /// The file's module-level import declarations (`__import_N`): every symbol of the file
        /// resolves through them, so a finding inside one belongs to the file as a whole.
        roots: BTreeSet<SymbolId>,
    }

    #[derive(Debug, Default)]
    struct ValidationOverlay {
        sources: BTreeMap<String, ValidationSource>,
        configs: BTreeMap<String, String>,
        known_configs: BTreeSet<String>,
        /// Tracked sources with no live symbol: deleted in the snapshot, maybe still on disk.
        deleted: BTreeSet<String>,
        /// Checkout-backed source paths used by the untracked-source guard.
        unchanged_sources: BTreeSet<String>,
    }

    pub(crate) fn validate(
        adapter: &dyn LanguageAdapter,
        lsp: &LspPool,
        workspace: &ValidationWorkspace<'_>,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
        hints: &ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        let auxiliary = auxiliary_files(workspace.project);
        let mut checked = BTreeMap::new();
        let mut checked_config = None;
        for id in to_check {
            let Some(symbol) = snapshot.symbols.get(id).filter(|symbol| symbol.alive) else {
                continue;
            };
            let Some(container) = snapshot.containers.get(&symbol.container_id) else {
                continue;
            };
            if is_source(&container.path_meta) && container.language == adapter.language() {
                checked.entry(container.container_id.as_str()).or_insert(id);
            } else if matches_validation_auxiliary_file(&container.path_meta, &auxiliary) {
                checked_config = Some(id);
            }
        }
        let Some(fallback) = checked.values().next().copied().or(checked_config) else {
            return Ok(());
        };
        let fail = |message| vec![diagnostic(fallback, 1, message)];
        let check_all = checked_config.is_some();
        let lint = std::env::var_os("SACE_TS_OXLINT").is_some_and(|value| value == "1");
        let delta = hints
            .changed_containers
            .as_ref()
            .filter(|_| hints.base_matches_checkout && !check_all && !lint);
        if let Some(changed) = delta
            && workspace.checker != Checker::Tsc
            && workspace.repo_root.is_some()
            && std::env::var_os("SACE_TS_LSP").is_none_or(|value| value != "0")
            && let Some(result) = validate_delta(
                adapter, workspace, snapshot, &checked, changed, to_check, fallback,
            )
        {
            return result;
        }
        let containers = validation_containers(snapshot, adapter.language(), &auxiliary);
        let mut overlay =
            collect_overlay(adapter, snapshot, &checked, &containers, check_all).map_err(fail)?;
        let target_paths: Vec<String> = overlay
            .sources
            .iter()
            .filter(|(_, file)| check_all || file.checked.is_some())
            .map(|(path, _)| path.clone())
            .collect();
        let targets: Vec<&str> = target_paths.iter().map(String::as_str).collect();
        if targets.is_empty() {
            return Ok(());
        }
        let mut diagnostics = Vec::new();
        for path in &targets {
            let file = &overlay.sources[*path];
            syntax_diagnostics(path, file, to_check, fallback, check_all, &mut diagnostics);
        }
        if !diagnostics.is_empty() {
            return Err(diagnostics);
        }
        // The compiler needs dependencies even for scoped checks. Delay projecting them
        // until the targeted syntax check succeeds.
        if !check_all {
            project_overlay_sources(
                adapter,
                snapshot,
                &checked,
                containers
                    .sources
                    .iter()
                    .filter(|entry| !checked.contains_key(entry.id.as_str())),
                &mut overlay,
            )
            .map_err(fail)?;
        }
        overlay
            .deleted
            .retain(|path| !overlay.sources.contains_key(path));
        load_checkout_configs(
            workspace,
            &overlay.sources,
            &mut overlay.configs,
            &overlay.known_configs,
            &auxiliary,
        )
        .map_err(|error| fail(format!("cannot load TypeScript configuration: {error}")))?;
        let context = CheckContext {
            overlay: &overlay,
            to_check,
            fallback,
            check_all,
        };
        let in_place = !hints.base_matches_checkout
            && check_in_place(lsp, workspace, &context, &targets, &mut diagnostics);
        if in_place && !lint {
            return finish(diagnostics);
        }
        let scratch = sace_host::ScratchDir::new("sace-ts").map_err(|error| {
            fail(format!(
                "cannot create TypeScript validation workspace: {error}"
            ))
        })?;
        let root = scratch.path().join("sources");
        materialize_overlay(workspace, &root, &overlay).map_err(|error| {
            fail(format!(
                "cannot materialize TypeScript validation workspace: {error}"
            ))
        })?;
        let projects = if in_place {
            BTreeMap::new()
        } else {
            group_targets(workspace, &overlay.configs, &targets).map_err(fail)?
        };
        for (project, paths) in projects {
            let (wrapper, config) = compiler_config(project.as_deref(), &paths);
            if overlay.configs.contains_key(&wrapper) {
                return Err(fail(format!(
                    "TypeScript validation config {wrapper:?} collides with a project file"
                )));
            }
            // The wrapper sits in the project's own directory (#247), so `types`, automatic
            // `@types` and relative paths resolve from where the project's `tsc` / `tsgo` would.
            let config_path = root.join(&wrapper);
            fs::write(&config_path, config.to_string()).map_err(|error| {
                fail(format!(
                    "cannot write TypeScript validation config: {error}"
                ))
            })?;
            let project_dir = config_path
                .parent()
                .map_or_else(|| root.clone(), Path::to_path_buf);
            let output = run_type_checker(
                workspace.checker,
                &root,
                &project_dir,
                scratch.path(),
                &config_path,
            )
            .map_err(fail)?;
            collect_compiler_diagnostics(
                &output,
                &root,
                &overlay,
                to_check,
                fallback,
                check_all,
                &mut diagnostics,
            )
            .map_err(fail)?;
        }
        if lint {
            let output = run_oxlint(&root, scratch.path(), &targets).map_err(fail)?;
            collect_lint_diagnostics(
                &output,
                &root,
                &overlay.sources,
                to_check,
                fallback,
                check_all,
                &mut diagnostics,
            )
            .map_err(fail)?;
        }
        finish(diagnostics)
    }

    fn finish(mut diagnostics: Vec<Diagnostic>) -> Result<(), Vec<Diagnostic>> {
        diagnostics.sort_by(|a, b| {
            (&a.symbol_id, a.line, &a.message).cmp(&(&b.symbol_id, b.line, &b.message))
        });
        diagnostics.dedup();
        if diagnostics.is_empty() {
            Ok(())
        } else {
            Err(diagnostics)
        }
    }

    #[cfg(test)]
    fn large_validation_snapshot() -> Snapshot {
        use sace_model::{Container, Contract, SymbolVersion};

        let language = "typescript";
        let mut snapshot = Snapshot::default();
        for file in 0..5_000 {
            let container_id = format!("container_{file:04}");
            let path = format!("src/file_{file:04}.ts");
            let mut container = Container::new(&container_id, language, "file", &path, false);
            for index in 0..10 {
                let symbol_id = format!("symbol_{file:04}_{index}");
                let symbol = SymbolVersion {
                    symbol_id: symbol_id.clone(),
                    alive: true,
                    language: language.into(),
                    kind: if index == 0 { "import" } else { "function" }.into(),
                    display_name: symbol_id.clone(),
                    namespace: "value".into(),
                    container_id: container_id.clone(),
                    parent_id: None,
                    visibility: "public".into(),
                    body: String::new(),
                    doc: String::new(),
                    contract: Contract::new(language, ""),
                    refs: BTreeSet::new(),
                    order_rank: index,
                    body_hash: String::new(),
                    version_hash: String::new(),
                    body_commit: String::new(),
                    meta_commit: String::new(),
                    last_commit: String::new(),
                    sym_ver: 0,
                    source_line: None,
                };
                container.members.push(symbol_id.clone());
                snapshot.symbols.insert(symbol_id, symbol);
            }
            snapshot.containers.insert(container_id, container);
        }
        snapshot
    }

    #[test]
    fn validation_overlay_scales_to_fifty_thousand_symbols() {
        use std::time::{Duration, Instant};

        let language = "typescript";
        let snapshot = large_validation_snapshot();
        let auxiliary = vec!["tsconfig.json".into()];
        #[expect(
            clippy::disallowed_methods,
            reason = "the scale regression measures wall-clock time in the test harness"
        )]
        let start = Instant::now();
        let overlay = validation_containers(&snapshot, language, &auxiliary);
        let roots: usize = overlay
            .sources
            .iter()
            .map(|entry| entry.root_ids(|symbol| symbol.kind == "import").len())
            .sum();
        let elapsed = start.elapsed();
        eprintln!("{language} overlay: {elapsed:?}");
        assert_eq!(overlay.sources.len(), 5_000);
        assert_eq!(roots, 5_000);
        assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    }

    #[test]
    fn hinted_validation_projects_one_of_five_thousand_containers() {
        use std::time::{Duration, Instant};

        let mut snapshot = large_validation_snapshot();
        let target = "symbol_0000_1".to_string();
        snapshot.symbols.get_mut(&target).unwrap().body = "export const broken = ;".into();
        let changed = BTreeSet::from(["container_0000".to_string()]);
        let checked = BTreeMap::from([("container_0000", &target)]);
        let root = sace_host::ScratchDir::new("sace-ts-scale").unwrap();
        let adapter = crate::TsAdapter::with_repo_root(root.path().to_path_buf());
        let auxiliary = auxiliary_files(None);

        #[expect(
            clippy::disallowed_methods,
            reason = "the scale regression measures collection and projection time"
        )]
        let start = Instant::now();
        let overlay = collect_delta_overlay(&adapter, &snapshot, &checked, &changed, &auxiliary)
            .expect("clean checkout delta");
        let elapsed = start.elapsed();
        eprintln!("delta overlay collection and projection: {elapsed:?}");
        assert_eq!(
            overlay.sources.keys().collect::<Vec<_>>(),
            ["src/file_0000.ts"]
        );
        assert!(overlay.unchanged_sources.is_empty());
        assert!(elapsed < Duration::from_millis(100), "{elapsed:?}");

        let diagnostics = adapter
            .validate_scoped_with_hints(
                &snapshot,
                &BTreeSet::from([target.clone()]),
                ValidationHints {
                    base_matches_checkout: true,
                    changed_containers: Some(changed),
                    ..ValidationHints::default()
                },
            )
            .expect_err("the edited declaration still receives syntax diagnostics");
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.symbol_id == target)
        );
    }

    fn validate_delta(
        adapter: &dyn LanguageAdapter,
        workspace: &ValidationWorkspace<'_>,
        snapshot: &Snapshot,
        checked: &BTreeMap<&str, &SymbolId>,
        changed: &BTreeSet<ContainerId>,
        to_check: &BTreeSet<SymbolId>,
        fallback: &SymbolId,
    ) -> Option<Result<(), Vec<Diagnostic>>> {
        let auxiliary = auxiliary_files(workspace.project);
        let mut overlay = collect_delta_overlay(adapter, snapshot, checked, changed, &auxiliary)?;
        load_checkout_configs(
            workspace,
            &overlay.sources,
            &mut overlay.configs,
            &overlay.known_configs,
            &auxiliary,
        )
        .ok()?;
        let target_paths: Vec<String> = overlay
            .sources
            .iter()
            .filter(|(_, file)| file.checked.is_some())
            .map(|(path, _)| path.clone())
            .collect();
        let targets: Vec<&str> = target_paths.iter().map(String::as_str).collect();
        if targets.is_empty() {
            return None;
        }
        let mut diagnostics = Vec::new();
        for path in &targets {
            syntax_diagnostics(
                path,
                &overlay.sources[*path],
                to_check,
                fallback,
                false,
                &mut diagnostics,
            );
        }
        if !diagnostics.is_empty() {
            return Some(Err(diagnostics));
        }
        // Identify omitted sources for the untracked-file guard without
        // collecting their symbols or reading their contents.
        for (id, container) in &snapshot.containers {
            if container.language == adapter.language()
                && is_source(&container.path_meta)
                && !changed.contains(id)
                && !checked.contains_key(id.as_str())
            {
                if overlay.sources.contains_key(&container.path_meta) {
                    return None;
                }
                overlay
                    .unchanged_sources
                    .insert(container.path_meta.clone());
            }
        }
        let context = CheckContext {
            overlay: &overlay,
            to_check,
            fallback,
            check_all: false,
        };
        // The checkout proof applies to this invocation. A warm server from
        // another checkout baseline can still cache files absent from this
        // snapshot, so use a fresh server for the partial overlay.
        check_in_place(
            &LspPool::default(),
            workspace,
            &context,
            &targets,
            &mut diagnostics,
        )
        .then(|| finish(diagnostics))
    }

    fn collect_delta_overlay(
        adapter: &dyn LanguageAdapter,
        snapshot: &Snapshot,
        checked: &BTreeMap<&str, &SymbolId>,
        changed: &BTreeSet<ContainerId>,
        auxiliary: &[String],
    ) -> Option<ValidationOverlay> {
        let ids: BTreeSet<&str> = changed
            .iter()
            .map(String::as_str)
            .chain(checked.keys().copied())
            .collect();
        let mut selected = ContainerOverlay::default();
        for id in ids {
            let (id, container) = snapshot.containers.get_key_value(id)?;
            let config = matches_validation_auxiliary_file(&container.path_meta, auxiliary);
            if !config
                && (container.language != adapter.language() || !is_source(&container.path_meta))
            {
                return None;
            }
            let mut symbols = snapshot.live_symbols_in_container(id);
            symbols.sort_by_key(|symbol| &symbol.symbol_id);
            let entry = OverlayContainer {
                id,
                container,
                symbols,
            };
            if config {
                selected.configs.push(entry);
            } else if entry.symbols.is_empty() {
                // A language server rooted in the checkout cannot hide a deleted source.
                return None;
            } else {
                selected.sources.push(entry);
            }
        }
        // Every selected source is projected, but only checked files become targets.
        collect_overlay(adapter, snapshot, checked, &selected, true).ok()
    }

    fn validation_containers<'a>(
        snapshot: &'a Snapshot,
        language: &str,
        auxiliary: &[String],
    ) -> ContainerOverlay<'a> {
        overlay::collect(
            snapshot,
            |container| matches_validation_auxiliary_file(&container.path_meta, auxiliary),
            |container| container.language == language && is_source(&container.path_meta),
        )
    }

    fn collect_overlay(
        adapter: &dyn LanguageAdapter,
        snapshot: &Snapshot,
        checked: &BTreeMap<&str, &SymbolId>,
        containers: &ContainerOverlay<'_>,
        check_all: bool,
    ) -> Result<ValidationOverlay, String> {
        let mut overlay = ValidationOverlay::default();
        for entry in &containers.configs {
            let path = &entry.container.path_meta;
            overlay.known_configs.insert(path.clone());
            if let Some(first) = entry.symbols.first() {
                let text = if entry.container.kind == VALIDATION_INPUT_KIND
                    || entry.container.language == "text"
                {
                    first.body.clone()
                } else {
                    ConfigAdapter::new()
                        .project_container(snapshot, entry.id)?
                        .files
                        .remove(path)
                        .ok_or_else(|| format!("validation input {path:?} was not projected"))?
                };
                overlay.configs.insert(path.clone(), text);
            }
        }
        overlay.deleted.extend(
            containers
                .deleted_sources
                .iter()
                .map(|entry| entry.container.path_meta.clone()),
        );
        project_overlay_sources(
            adapter,
            snapshot,
            checked,
            containers
                .sources
                .iter()
                .filter(|entry| check_all || checked.contains_key(entry.id.as_str())),
            &mut overlay,
        )?;
        Ok(overlay)
    }

    fn project_overlay_sources<'a>(
        adapter: &dyn LanguageAdapter,
        snapshot: &Snapshot,
        checked: &BTreeMap<&str, &SymbolId>,
        entries: impl Iterator<Item = &'a OverlayContainer<'a>>,
        overlay: &mut ValidationOverlay,
    ) -> Result<(), String> {
        for entry in entries {
            let path = &entry.container.path_meta;
            let projected = adapter.project_container(snapshot, entry.id)?;
            let fallback = checked
                .get(entry.id.as_str())
                .map(|symbol| (*symbol).clone());
            let roots = entry.root_ids(|symbol| {
                matches!(symbol.kind.as_str(), "import" | "reexport" | "trivia")
            });
            let mut maps = projected.maps;
            if !projected.files.contains_key(path) {
                return Err(format!("TypeScript source {path:?} was not projected"));
            }
            for (path, text) in projected.files {
                let map = maps
                    .remove(&path)
                    .ok_or_else(|| format!("TypeScript projection {path:?} has no symbol map"))?;
                let file = ValidationSource {
                    text,
                    map,
                    checked: fallback.clone(),
                    roots: roots.clone(),
                };
                if overlay.sources.insert(path.clone(), file).is_some() {
                    return Err(format!("duplicate TypeScript projection {path:?}"));
                }
            }
        }
        Ok(())
    }

    /// What every checker needs to map its findings onto the checked symbols.
    #[derive(Debug)]
    struct CheckContext<'a> {
        overlay: &'a ValidationOverlay,
        to_check: &'a BTreeSet<SymbolId>,
        fallback: &'a SymbolId,
        check_all: bool,
    }

    /// Check `targets` in place with the warm `tsgo --lsp` rooted at the real checkout (#247):
    /// the project's own `include` (ambient `.d.ts`), JSON imports, `extends` from packages,
    /// untracked generated files and linked installs all resolve exactly as on disk, and only
    /// the staged bytes are overlaid. Returns `false` (nothing added) when the in-place check does
    /// not apply or fails, so the scratch CLI checker runs instead:
    /// - `SACE_TS_LSP=0`, no checkout, or a target without a natural `tsconfig.json` /
    ///   `jsconfig.json` (the CLI's default options apply then);
    /// - a configured project other than the one the server discovers for every target (e.g.
    ///   `tsconfig.sace.json`, which the language server never selects);
    /// - a staged config that differs from the checkout (or a deleted one still on disk);
    /// - a source the snapshot deletes that is still on disk: a language server reads every file
    ///   it does not have open from disk, so it cannot model the deletion, while the scratch tree
    ///   simply never contains the file;
    /// - checker `tsc` (`[adapters.typescript]`), or no `tsgo` (project-local or on `PATH`) at
    ///   all, or one without pull diagnostics.
    ///
    /// Under the default checker `auto` a project-local `tsc` does not disable the in-place
    /// check: `tsgo` is preferred wherever it is installed; a project whose pinned compiler must
    /// win sets `checker = "tsc"` (#221).
    fn check_in_place(
        lsp: &LspPool,
        workspace: &ValidationWorkspace<'_>,
        context: &CheckContext<'_>,
        targets: &[&str],
        diagnostics: &mut Vec<Diagnostic>,
    ) -> bool {
        if std::env::var_os("SACE_TS_LSP").is_some_and(|value| value == "0") {
            return false;
        }
        let Some(request) = in_place_request(workspace, context.overlay, targets) else {
            return false;
        };
        let Ok(reports) = lsp.diagnose(&request) else {
            return false;
        };
        let mut found = Vec::new();
        for path in targets {
            let Some(file) = context.overlay.sources.get(*path) else {
                return false;
            };
            for record in reports.get(&request.root.join(path)).into_iter().flatten() {
                let Some(byte) = compiler_byte(
                    &file.text,
                    record.line.saturating_add(1),
                    record.character.saturating_add(1),
                ) else {
                    return false;
                };
                let message = format!("TS{}: {}", record.code, record.message);
                found.extend(map_compiler_diagnostic(file, byte, message, context));
            }
        }
        diagnostics.extend(found);
        true
    }

    fn in_place_request<'a>(
        workspace: &ValidationWorkspace<'_>,
        overlay: &'a ValidationOverlay,
        targets: &[&str],
    ) -> Option<lsp::Request<'a>> {
        let root = workspace.repo_root.filter(|root| root.is_dir())?;
        let root = sace_host::canonical_plain(root).ok()?;
        let natural = ValidationWorkspace {
            repo_root: workspace.repo_root,
            project: None,
            checker: workspace.checker,
        };
        let projects = group_targets(&natural, &overlay.configs, targets).ok()?;
        let mut project_dirs = Vec::new();
        for project in projects.keys() {
            let project = project.as_deref()?;
            if workspace
                .project
                .is_some_and(|explicit| explicit.to_string_lossy().replace('\\', "/") != project)
            {
                return None;
            }
            project_dirs.push(
                Path::new(project)
                    .parent()
                    .map_or_else(|| root.clone(), |dir| root.join(dir)),
            );
        }
        for (path, text) in &overlay.configs {
            if !safe_relative_path(Path::new(path))
                || fs::read_to_string(root.join(path)).ok().as_ref() != Some(text)
            {
                return None;
            }
        }
        if overlay
            .known_configs
            .iter()
            .any(|path| !overlay.configs.contains_key(path) && root.join(path).exists())
        {
            return None;
        }
        let mut executable = None;
        for directory in &project_dirs {
            let bins = sace_host::ProjectBins {
                start: directory,
                root: &root,
            };
            if workspace.checker == Checker::Tsc {
                return None;
            }
            let tool =
                project_tool("tsgo", bins).or_else(|| sace_host::resolve_program("tsgo", None))?;
            if executable.get_or_insert_with(|| tool.clone()) != &tool {
                return None;
            }
        }
        let mut open = Vec::new();
        let mut watched = Vec::new();
        for (path, file) in &overlay.sources {
            if !safe_relative_path(Path::new(path)) {
                return None;
            }
            let absolute = root.join(path);
            if targets.contains(&path.as_str())
                || fs::read_to_string(&absolute).ok().as_ref() != Some(&file.text)
            {
                open.push((absolute.clone(), file.text.as_str()));
            }
            watched.push(absolute);
        }
        for path in &overlay.deleted {
            if !safe_relative_path(Path::new(path)) {
                return None;
            }
            let absolute = root.join(path);
            // Still on disk: the server would resolve it from there (an empty open document
            // would only turn it into an empty module), so the scratch tree checks instead.
            if fs::symlink_metadata(&absolute).is_ok() {
                return None;
            }
            // Gone from disk too: a server that saw it before is told it was deleted
            // (`FileChangeType.Deleted`) through the watched-file refresh.
            watched.push(absolute);
        }
        watched.extend(
            overlay
                .known_configs
                .iter()
                .chain(overlay.configs.keys())
                .filter(|path| safe_relative_path(Path::new(path)))
                .map(|path| root.join(path)),
        );
        if has_untracked_on_disk_sources(&root, overlay) {
            return None;
        }
        let modules: BTreeSet<PathBuf> = targets
            .iter()
            .flat_map(|path| Path::new(path).ancestors().skip(1))
            .map(|directory| root.join(directory).join("node_modules"))
            .collect();
        Some(lsp::Request {
            executable: executable?,
            targets: targets.iter().map(|path| root.join(path)).collect(),
            root,
            open,
            watched,
            modules: modules.into_iter().collect(),
        })
    }

    /// [`map_diagnostic`] for a type-checker finding, attributed by where it is, never by its
    /// code: a finding inside one of the file's module-level imports (e.g. TS2307 on an
    /// unchecked `__import_N` binding, or a missing type root reported at the first import)
    /// belongs to the file as a whole, so it is reported on the file's checked symbol, prefixed
    /// `module import:`, and the root problem stays visible instead of only its downstream
    /// implicit-`any` (TS7006) errors (#247). A finding inside an unchecked sibling declaration
    /// is still ignored, whatever its code.
    fn is_declaration_file(path: &str) -> bool {
        let lower = path.to_ascii_lowercase();
        lower.ends_with(".d.ts") || lower.ends_with(".d.mts") || lower.ends_with(".d.cts")
    }

    /// Whether `root` holds an untracked non-declaration TS/JS source file outside `overlay`:
    /// `tsgo --lsp` loads the project include globs directly from disk, so an untracked broken or
    /// shadowing `.ts` file on disk could alter validation verdicts; falling back to the isolated
    /// scratch tree excludes it (#137). Ambient `.d.ts` files stay permitted.
    fn has_untracked_on_disk_sources(root: &Path, overlay: &ValidationOverlay) -> bool {
        if let Some(listed) = sace_host::git_ls_files(
            root,
            &["--others", "--exclude-standard"],
            sace_host::DEFAULT_GIT_TIMEOUT,
        ) {
            return listed.paths.iter().any(|rel| {
                is_source(rel)
                    && !is_declaration_file(rel)
                    && !overlay.sources.contains_key(rel)
                    && !overlay.unchanged_sources.contains(rel)
            });
        }
        let dirs: BTreeSet<&Path> = overlay
            .sources
            .keys()
            .chain(&overlay.unchanged_sources)
            .filter_map(|path| Path::new(path).parent())
            .collect();
        for dir in dirs {
            let Ok(entries) = fs::read_dir(root.join(dir)) else {
                continue;
            };
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
                    continue;
                }
                let relative = dir.join(entry.file_name());
                let Some(rel) = relative.to_str().map(|p| p.replace('\\', "/")) else {
                    continue;
                };
                if is_source(&rel)
                    && !is_declaration_file(&rel)
                    && !overlay.sources.contains_key(&rel)
                    && !overlay.unchanged_sources.contains(&rel)
                {
                    return true;
                }
            }
        }
        false
    }

    fn map_compiler_diagnostic(
        file: &ValidationSource,
        byte: usize,
        message: String,
        context: &CheckContext<'_>,
    ) -> Option<Diagnostic> {
        let entry_symbol = entry_at(file, byte).and_then(|entry| entry.symbol_id.as_ref());
        let in_root = entry_symbol.is_some_and(|symbol| file.roots.contains(symbol));
        let unattributed = entry_symbol.is_none();
        let root_message = if in_root {
            Some(format!("module import: {message}"))
        } else if unattributed {
            Some(message.clone())
        } else {
            None
        };
        map_diagnostic(
            file,
            byte,
            message,
            context.to_check,
            context.fallback,
            context.check_all,
        )
        .or_else(|| {
            let target = file.checked.as_ref().unwrap_or(context.fallback);
            Some(diagnostic(target, 1, root_message?))
        })
    }

    /// The symbol-map entry holding `byte` (a zero-width end-of-file span maps to the last byte).
    fn entry_at(file: &ValidationSource, byte: usize) -> Option<&SymbolMapEntry> {
        let byte = if byte == file.text.len() {
            byte.saturating_sub(1)
        } else {
            byte
        };
        file.map
            .iter()
            .find(|entry| (entry.start_byte..entry.end_byte).contains(&byte))
    }

    fn is_source(path: &str) -> bool {
        matches!(
            Path::new(path)
                .extension()
                .and_then(std::ffi::OsStr::to_str),
            Some("ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs")
        )
    }

    fn syntax_diagnostics(
        path: &str,
        file: &ValidationSource,
        to_check: &BTreeSet<SymbolId>,
        fallback: &SymbolId,
        check_all: bool,
        diagnostics: &mut Vec<Diagnostic>,
    ) {
        let Ok(source_type) = SourceType::from_path(path) else {
            diagnostics.push(diagnostic(
                fallback,
                1,
                format!("unsupported TypeScript source {path:?}"),
            ));
            return;
        };
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, &file.text, source_type).parse();
        let initial_count = diagnostics.len();
        let fatal = parsed.fatal_error;
        for error in parsed.diagnostics {
            let byte = error
                .labels
                .first()
                .and_then(|label| usize::try_from(label.offset()).ok())
                .unwrap_or(0);
            if let Some(diagnostic) = map_diagnostic(
                file,
                byte,
                format!("TypeScript syntax: {error}"),
                to_check,
                fallback,
                check_all,
            ) {
                diagnostics.push(diagnostic);
            }
        }
        if fatal && diagnostics.len() == initial_count {
            let symbol = file.checked.as_ref().unwrap_or(fallback);
            diagnostics.push(diagnostic(
                symbol,
                1,
                format!("TypeScript syntax: could not parse {path:?}"),
            ));
        }
    }

    fn diagnostic(symbol: &SymbolId, line: u32, message: String) -> Diagnostic {
        Diagnostic {
            symbol_id: symbol.clone(),
            line,
            message,
            suggestion: None,
        }
    }

    fn map_diagnostic(
        file: &ValidationSource,
        byte: usize,
        message: String,
        to_check: &BTreeSet<SymbolId>,
        fallback: &SymbolId,
        check_all: bool,
    ) -> Option<Diagnostic> {
        // At EOF the parser can report a zero-width span at the end of the final entry.
        let Some((entry, symbol)) =
            entry_at(file, byte).and_then(|entry| Some((entry, entry.symbol_id.as_ref()?)))
        else {
            return file
                .checked
                .as_ref()
                .or(check_all.then_some(fallback))
                .map(|id| diagnostic(id, 1, message));
        };
        if !check_all && !to_check.contains(symbol) {
            return None;
        }
        let before = file
            .text
            .as_bytes()
            .get(entry.start_byte..byte)
            .unwrap_or_default();
        let line = u32::try_from(source_line_breaks(before))
            .unwrap_or(u32::MAX)
            .saturating_add(1);
        Some(diagnostic(symbol, line, message))
    }

    fn source_line_breaks(text: &[u8]) -> usize {
        let mut text = text;
        let mut count = 0;
        while let Some((&byte, rest)) = text.split_first() {
            text = match (byte, rest) {
                (b'\r', [b'\n', tail @ ..]) | (0xe2, [0x80, 0xa8 | 0xa9, tail @ ..]) => tail,
                _ => rest,
            };
            count += usize::from(text.len() != rest.len() || matches!(byte, b'\r' | b'\n'));
        }
        count
    }

    fn compiler_byte(text: &str, line: usize, column: usize) -> Option<usize> {
        let mut lines = text.split_inclusive(['\r', '\n', '\u{2028}', '\u{2029}']);
        let mut offset = 0;
        for _ in 0..line.checked_sub(1)? {
            let segment = lines.next()?;
            offset += segment.len();
            if segment.ends_with('\r') && text.as_bytes().get(offset) == Some(&b'\n') {
                offset += lines.next()?.len();
            }
        }
        let column = column.checked_sub(1)?;
        let source_line = lines
            .next()
            .unwrap_or_default()
            .trim_end_matches(['\r', '\n', '\u{2028}', '\u{2029}']);
        let mut utf16 = 0;
        for (index, ch) in source_line.char_indices() {
            if utf16 == column {
                return Some(offset + index);
            }
            utf16 += ch.len_utf16();
        }
        (utf16 == column).then_some(offset + source_line.len())
    }

    mod workspace {
        use super::{ValidationOverlay, ValidationSource, ValidationWorkspace};
        use sace_engine::adapter::matches_validation_auxiliary_file;
        use std::collections::{BTreeMap, BTreeSet};
        use std::fs;
        use std::io;
        use std::path::{Path, PathBuf};

        fn source_directories(sources: &BTreeMap<String, ValidationSource>) -> BTreeSet<&Path> {
            sources
                .keys()
                .map(Path::new)
                .flat_map(|path| path.ancestors().skip(1))
                .collect()
        }

        pub(super) fn safe_relative_path(path: &Path) -> bool {
            let Some(text) = path.to_str() else {
                return false;
            };
            !text.is_empty()
                && !text.contains(['\\', ':', '\r', '\n', '\0'])
                && text
                    .split('/')
                    .all(|part| !matches!(part, "" | "." | ".." | "node_modules"))
        }

        pub(super) fn load_checkout_configs(
            workspace: &ValidationWorkspace<'_>,
            sources: &BTreeMap<String, ValidationSource>,
            configs: &mut BTreeMap<String, String>,
            known_configs: &BTreeSet<String>,
            auxiliary: &[String],
        ) -> io::Result<()> {
            let Some(root) = workspace.repo_root.filter(|root| root.is_dir()) else {
                return Ok(());
            };
            let root = sace_host::canonical_plain(root)?;
            for directory in source_directories(sources) {
                if !directory.as_os_str().is_empty() && !safe_relative_path(directory) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "unsafe TypeScript source directory",
                    ));
                }
                let entries = match fs::read_dir(root.join(directory)) {
                    Ok(entries) => entries,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                for entry in entries {
                    let entry = entry?;
                    let path = directory.join(entry.file_name());
                    let Some(name) = path.to_str().map(|p| p.replace('\\', "/")) else {
                        continue;
                    };
                    if safe_relative_path(Path::new(&name))
                        && matches_validation_auxiliary_file(&name, auxiliary)
                        && !known_configs.contains(&name)
                        && !configs.contains_key(&name)
                        && entry.file_type()?.is_file()
                    {
                        let canonical = sace_host::canonical_plain(&entry.path())?;
                        if canonical.starts_with(&root) {
                            configs.insert(name, fs::read_to_string(canonical)?);
                        }
                    }
                }
            }
            if let Some(project) = workspace.project.filter(|p| safe_relative_path(p)) {
                let name = project.to_string_lossy().replace('\\', "/");
                if !known_configs.contains(&name) && !configs.contains_key(&name) {
                    let candidate = root.join(project);
                    if candidate.is_file() {
                        let canonical = sace_host::canonical_plain(&candidate)?;
                        if canonical.starts_with(&root) {
                            configs.insert(name, fs::read_to_string(canonical)?);
                        }
                    }
                }
            }
            Ok(())
        }

        pub(super) fn materialize_overlay(
            workspace: &ValidationWorkspace<'_>,
            root: &Path,
            overlay: &ValidationOverlay,
        ) -> io::Result<()> {
            for (path, text) in overlay
                .sources
                .iter()
                .map(|(path, file)| (path, &file.text))
                .chain(overlay.configs.iter())
            {
                let relative = Path::new(path);
                if !safe_relative_path(relative) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("unsafe TypeScript projection path {path:?}"),
                    ));
                }
                let target = root.join(relative);
                if let Some(parent) = target.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(target, text)?;
            }
            if let Some(checkout) = workspace.repo_root.filter(|path| path.is_dir()) {
                // Every ancestor of a source or a project config: package-local and hoisted
                // installs (Bun / pnpm isolated `node_modules`, #247) resolve as on disk.
                let directories: BTreeSet<&Path> = source_directories(&overlay.sources)
                    .into_iter()
                    .chain(
                        overlay
                            .configs
                            .keys()
                            .map(Path::new)
                            .flat_map(|path| path.ancestors().skip(1)),
                    )
                    .collect();
                let checkout = sace_host::canonical_plain(checkout)?;
                for directory in directories {
                    let dependencies = checkout.join(directory).join("node_modules");
                    if dependencies.is_dir() {
                        let target = root.join(directory).join("node_modules");
                        let links = workspace_dependency_links(
                            &checkout,
                            root,
                            &dependencies,
                            &overlay.known_configs,
                            true,
                        )?;
                        link_dependency_directory(&dependencies, &target, &links)?;
                    }
                }
            }
            Ok(())
        }

        /// Installed workspace packages must resolve against their projected manifest and
        /// source. Links to external dependencies and the pnpm store retain their disk targets.
        fn workspace_dependency_links(
            checkout: &Path,
            root: &Path,
            dependencies: &Path,
            known_configs: &BTreeSet<String>,
            allow_scopes: bool,
        ) -> io::Result<BTreeMap<PathBuf, PathBuf>> {
            let mut links = BTreeMap::new();
            for entry in fs::read_dir(dependencies)? {
                let entry = entry?;
                let path = entry.path();
                if allow_scopes && entry.file_name().to_string_lossy().starts_with('@') {
                    if path.is_dir() {
                        links.extend(workspace_dependency_links(
                            checkout,
                            root,
                            &path,
                            known_configs,
                            false,
                        )?);
                    }
                    continue;
                }
                if !path.is_dir() || fs::read_link(&path).is_err() {
                    continue;
                }
                let canonical = sace_host::canonical_plain(&path)?;
                let Ok(relative) = canonical.strip_prefix(checkout) else {
                    continue;
                };
                let manifest = relative
                    .join("package.json")
                    .to_string_lossy()
                    .replace('\\', "/");
                if safe_relative_path(Path::new(&manifest))
                    && (root.join(&manifest).is_file() || known_configs.contains(&manifest))
                {
                    links.insert(path, root.join(relative));
                }
            }
            Ok(links)
        }

        fn link_dependency_directory(
            source: &Path,
            target: &Path,
            workspace_links: &BTreeMap<PathBuf, PathBuf>,
        ) -> io::Result<()> {
            if !workspace_links
                .range(source.to_path_buf()..)
                .next()
                .is_some_and(|(path, _)| path.starts_with(source))
            {
                return sace_host::link_any(&sace_host::canonical_plain(source)?, target);
            }
            fs::create_dir_all(target)?;
            for entry in fs::read_dir(source)? {
                let entry = entry?;
                let path = entry.path();
                let destination = target.join(entry.file_name());
                if let Some(projected) = workspace_links.get(&path) {
                    if projected.is_dir() {
                        sace_host::link_any(projected, &destination)?;
                    }
                } else if path.is_dir() {
                    link_dependency_directory(&path, &destination, workspace_links)?;
                } else {
                    sace_host::link_any(&path, &destination)?;
                }
            }
            Ok(())
        }

        pub(super) fn group_targets<'a>(
            workspace: &ValidationWorkspace<'_>,
            configs: &BTreeMap<String, String>,
            targets: &[&'a str],
        ) -> Result<BTreeMap<Option<String>, Vec<&'a str>>, String> {
            let explicit_project = workspace
                .project
                .map(|path| {
                    if !safe_relative_path(path) {
                        return Err("invalid repository-relative TypeScript project path".into());
                    }
                    let key = path.to_string_lossy().replace('\\', "/");
                    if !configs.contains_key(&key) {
                        return Err(format!(
                            "TypeScript project {key:?} is missing from validation"
                        ));
                    }
                    Ok(key)
                })
                .transpose()?;
            let mut groups = BTreeMap::<_, Vec<_>>::new();
            for path in targets {
                let project = explicit_project.clone().or_else(|| {
                    Path::new(path).ancestors().skip(1).find_map(|directory| {
                        ["tsconfig.json", "jsconfig.json"]
                            .into_iter()
                            .find_map(|name| {
                                let candidate =
                                    directory.join(name).to_string_lossy().replace('\\', "/");
                                configs.contains_key(&candidate).then_some(candidate)
                            })
                    })
                });
                groups.entry(project).or_default().push(*path);
            }
            Ok(groups)
        }
    }

    mod compiler {
        use super::{
            CheckContext, ValidationOverlay, ValidationSource, compiler_byte, diagnostic,
            map_compiler_diagnostic, map_diagnostic,
        };
        use crate::Checker;
        use sace_model::{Diagnostic, SymbolId};
        use serde_json::{Value, json};
        use std::collections::{BTreeMap, BTreeSet};
        use std::ffi::OsString;
        use std::fs::File;
        use std::io::{self, Read};
        use std::path::{Component, Path, PathBuf};
        use std::process::ExitStatus;
        use std::time::Duration;

        /// File name of the synthetic validation config, written beside the project's config.
        pub(super) const WRAPPER_CONFIG: &str = ".sace-validate.tsconfig.json";

        /// The validation config for `paths` and its repository-relative location: in the
        /// directory of `project` (the scratch root without one), extending it by file name, so
        /// the checker resolves `compilerOptions.types`, automatic `@types` roots and relative
        /// paths from the project's directory exactly as `tsc -p <project>` does (#247).
        pub(super) fn compiler_config(project: Option<&str>, paths: &[&str]) -> (String, Value) {
            let (directory, name) = match project {
                Some(project) => project
                    .rsplit_once('/')
                    .map_or(("", Some(project)), |(directory, name)| {
                        (directory, Some(name))
                    }),
                None => ("", None),
            };
            let mut options = json!({
                "allowJs": true,
                "noCheck": false,
                "skipLibCheck": true,
                "emitDeclarationOnly": false,
                "tsBuildInfoFile": "./.sace-validate.tsbuildinfo",
                "incremental": true,
            });
            if project.is_none() {
                options["target"] = json!("ES2022");
                options["module"] = json!("ESNext");
                options["moduleResolution"] = json!("Bundler");
                options["jsx"] = json!("react-jsx");
                options["strict"] = json!(true);
                options["allowImportingTsExtensions"] = json!(true);
            }
            let files: Vec<_> = paths
                .iter()
                .map(|path| relative_to(directory, path))
                .collect();
            let mut config =
                json!({"compilerOptions": options, "files": files, "include": [], "exclude": []});
            if let Some(name) = name {
                config["extends"] = json!(format!("./{name}"));
            }
            let wrapper = if directory.is_empty() {
                WRAPPER_CONFIG.to_owned()
            } else {
                format!("{directory}/{WRAPPER_CONFIG}")
            };
            (wrapper, config)
        }

        /// Repository-relative `path` as seen from repository-relative `directory` (`/`-separated).
        fn relative_to(directory: &str, path: &str) -> String {
            if directory.is_empty() {
                return format!("./{path}");
            }
            if let Some(rest) = path
                .strip_prefix(directory)
                .and_then(|rest| rest.strip_prefix('/'))
            {
                return format!("./{rest}");
            }
            format!("{}{path}", "../".repeat(directory.split('/').count()))
        }

        #[derive(Debug)]
        pub(super) struct ToolOutput {
            pub(super) status: ExitStatus,
            pub(super) stdout: String,
            pub(super) stderr: String,
        }

        pub(super) fn run_type_checker(
            checker: Checker,
            root: &Path,
            project_dir: &Path,
            scratch: &Path,
            config_path: &Path,
        ) -> Result<ToolOutput, String> {
            let args = [
                OsString::from("--noEmit"),
                OsString::from("--pretty"),
                OsString::from("false"),
                OsString::from("--project"),
                config_path.as_os_str().to_owned(),
            ];
            // Each compiler the checker allows, in preference order; for each, the project's own
            // (pinned in its `node_modules`) wins over a global one, so a project on TypeScript
            // 5.4 that selects `tsc` is checked by 5.4.
            let bins = sace_host::ProjectBins {
                start: project_dir,
                root,
            };
            select_checker(checker.tools(), |tool| {
                let executable = project_tool(tool, bins)
                    .or_else(|| sace_host::resolve_program(tool, None))
                    .ok_or(io::ErrorKind::NotFound)?;
                run_tool(tool, Some(executable), &args, root, scratch)
            })
        }

        /// `program` in the project's own `node_modules/.bin` (from `bins.start` up to the
        /// scratch root), through `PATHEXT` on Windows where npm tools are `.cmd` shims.
        pub(super) fn project_tool(
            program: &str,
            bins: sace_host::ProjectBins<'_>,
        ) -> Option<PathBuf> {
            sace_host::find_program(
                program,
                Some(bins),
                None,
                std::env::var("PATHEXT").ok().as_deref(),
                cfg!(windows),
                Path::is_file,
            )
            .map(|path| sace_host::plain_path(&path))
        }

        /// Run the first of `tools` that is installed: only a missing tool (`NotFound`) falls
        /// through to the next; any other failure of an installed one is the answer.
        pub(super) fn select_checker(
            tools: &[&str],
            mut run: impl FnMut(&str) -> io::Result<ToolOutput>,
        ) -> Result<ToolOutput, String> {
            for tool in tools {
                match run(tool) {
                    Ok(output) => return Ok(output),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(format!("could not run {tool}: {error}")),
                }
            }
            Err(format!(
                "could not run TypeScript checker: none of {} is installed (project \
                 `node_modules/.bin` or PATH)",
                tools.join(", ")
            ))
        }

        pub(super) fn run_oxlint(
            root: &Path,
            scratch: &Path,
            targets: &[&str],
        ) -> Result<ToolOutput, String> {
            let mut args = vec![OsString::from("--format=json"), OsString::from("--")];
            args.extend(
                targets
                    .iter()
                    .map(|path| OsString::from(format!("./{path}"))),
            );
            let executable =
                sace_host::resolve_program("oxlint", Some(sace_host::ProjectBins::only(root)));
            run_tool("oxlint", executable, &args, root, scratch)
                .map_err(|error| format!("could not run enabled TypeScript linter oxlint: {error}"))
        }

        /// Default deadline of one external TypeScript tool run; `SACE_TS_EXTERNAL_TIMEOUT_MS`
        /// overrides it (a cold `tsc` on a large monorepo can need longer).
        const TOOL_TIMEOUT: Duration = Duration::from_mins(1);

        /// Run `program` from `executable` (resolved through `PATHEXT` by the caller) in the
        /// plain scratch `root`. A tool found nowhere (`None`) is `NotFound`, so
        /// [`select_checker`] still falls back from `tsgo` to `tsc`. Past its deadline the tool's
        /// whole process tree is killed (an npm shim starts the compiler as a separate process).
        fn run_tool(
            program: &str,
            executable: Option<PathBuf>,
            args: &[OsString],
            root: &Path,
            scratch: &Path,
        ) -> io::Result<ToolOutput> {
            let Some(executable) = executable else {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("{program} is not in node_modules/.bin or PATH"),
                ));
            };
            let out = scratch.join("tool.stdout");
            let err = scratch.join("tool.stderr");
            let mut command = sace_host::command(executable);
            command
                .args(args)
                .current_dir(sace_host::plain_path(root))
                .env_clear()
                .stdout(File::create(&out)?)
                .stderr(File::create(&err)?);
            for key in [
                "PATH",
                "HOME",
                "USERPROFILE",
                "SYSTEMROOT",
                "WINDIR",
                "COMSPEC",
                "PATHEXT",
                "TEMP",
                "TMP",
                "TMPDIR",
            ] {
                if let Some(value) = std::env::var_os(key) {
                    command.env(key, value);
                }
            }
            let timeout = sace_host::timeout_from_env("SACE_TS_EXTERNAL_TIMEOUT_MS", TOOL_TIMEOUT);
            let mut child = sace_host::spawn_in_group(&mut command)?;
            let exit = sace_host::wait_bounded(&mut child, timeout)?;
            if exit.timed_out {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "{program} exceeded its {} ms timeout (SACE_TS_EXTERNAL_TIMEOUT_MS)",
                        timeout.as_millis()
                    ),
                ));
            }
            Ok(ToolOutput {
                status: exit.status,
                stdout: read_tool_output(&out).map_err(io::Error::other)?,
                stderr: read_tool_output(&err).map_err(io::Error::other)?,
            })
        }

        fn read_tool_output(path: &Path) -> io::Result<String> {
            const OUTPUT_LIMIT: u64 = 1_048_576;
            let mut text = String::new();
            File::open(path)?
                .take(OUTPUT_LIMIT + 1)
                .read_to_string(&mut text)?;
            if text.len() as u64 > OUTPUT_LIMIT {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "TypeScript tool output exceeded 1 MiB",
                ));
            }
            Ok(text)
        }

        #[derive(Debug)]
        pub(super) struct CompilerDiagnostic<'a> {
            pub(super) location: Option<(&'a str, usize, usize)>,
            pub(super) code: &'a str,
            message: String,
        }

        pub(super) fn parse_compiler_diagnostic(line: &str) -> Option<CompilerDiagnostic<'_>> {
            let (location, detail) = if let Some(detail) = line.strip_prefix("error TS") {
                (None, detail)
            } else {
                let (head, detail) = line.split_once("): error TS")?;
                let (path, coordinates) = head.rsplit_once('(')?;
                let (source_line, column) = coordinates.split_once(',')?;
                (
                    Some((path, source_line.parse().ok()?, column.parse().ok()?)),
                    detail,
                )
            };
            let (code, message) = detail.split_once(": ")?;
            if code.is_empty() || !code.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            Some(CompilerDiagnostic {
                location,
                code,
                message: message.to_owned(),
            })
        }

        fn diagnostic_path(raw: &str, root: &Path) -> Option<String> {
            let normalized = raw.replace('\\', "/");
            let path = Path::new(normalized.strip_prefix("//?/").unwrap_or(&normalized));
            if path.is_absolute() {
                let root = root.to_string_lossy().replace('\\', "/");
                let root = root.strip_prefix("//?/").unwrap_or(&root);
                return path
                    .strip_prefix(root)
                    .ok()
                    .map(|relative| relative.to_string_lossy().replace('\\', "/"));
            }
            if path.components().any(|part| part == Component::ParentDir) {
                return None;
            }
            Some(normalized.trim_start_matches("./").to_owned())
        }

        pub(super) fn collect_compiler_diagnostics(
            output: &ToolOutput,
            root: &Path,
            overlay: &ValidationOverlay,
            to_check: &BTreeSet<SymbolId>,
            fallback: &SymbolId,
            check_all: bool,
            diagnostics: &mut Vec<Diagnostic>,
        ) -> Result<(), String> {
            if !matches!(output.status.code(), Some(0..=2)) {
                return Err(tool_failure("TypeScript checker", output));
            }
            let mut records: Vec<CompilerDiagnostic<'_>> = Vec::new();
            for line in output
                .stdout
                .lines()
                .chain(output.stderr.lines())
                .filter(|line| !line.trim().is_empty())
            {
                if let Some(record) = parse_compiler_diagnostic(line) {
                    records.push(record);
                } else if line.starts_with(char::is_whitespace)
                    && let Some(previous) = records.last_mut()
                {
                    previous.message.push('\n');
                    previous.message.push_str(line);
                } else {
                    return Err(tool_failure("TypeScript checker", output));
                }
            }
            if records.is_empty() && !output.status.success() {
                return Err(tool_failure("TypeScript checker", output));
            }
            for record in records {
                let message = format!("TS{}: {}", record.code, record.message);
                let Some((path, line, column)) = record.location else {
                    diagnostics.push(diagnostic(fallback, 1, message));
                    continue;
                };
                let relative = diagnostic_path(path, root);
                if let Some(file) = relative.as_ref().and_then(|path| overlay.sources.get(path)) {
                    let byte = compiler_byte(&file.text, line, column).ok_or_else(|| {
                        format!("invalid TypeScript checker location {path}({line},{column})")
                    })?;
                    let context = CheckContext {
                        overlay,
                        to_check,
                        fallback,
                        check_all,
                    };
                    diagnostics.extend(map_compiler_diagnostic(file, byte, message, &context));
                } else if relative.as_ref().is_some_and(|path| {
                    overlay.configs.contains_key(path)
                        || path.rsplit('/').next() == Some(WRAPPER_CONFIG)
                }) {
                    diagnostics.push(diagnostic(fallback, 1, message));
                } else {
                    return Err(format!(
                        "TypeScript checker reported an unprojected file {path:?}: {message}"
                    ));
                }
            }
            Ok(())
        }

        pub(super) fn collect_lint_diagnostics(
            output: &ToolOutput,
            root: &Path,
            sources: &BTreeMap<String, ValidationSource>,
            to_check: &BTreeSet<SymbolId>,
            fallback: &SymbolId,
            check_all: bool,
            diagnostics: &mut Vec<Diagnostic>,
        ) -> Result<(), String> {
            if !matches!(output.status.code(), Some(0 | 1)) || !output.stderr.trim().is_empty() {
                return Err(tool_failure("oxlint", output));
            }
            let parsed: Value =
                serde_json::from_str(&output.stdout).map_err(|_| tool_failure("oxlint", output))?;
            let records = parsed["diagnostics"]
                .as_array()
                .ok_or_else(|| tool_failure("oxlint", output))?;
            if records.is_empty() && !output.status.success() {
                return Err(tool_failure("oxlint", output));
            }
            for record in records {
                let message = record["message"]
                    .as_str()
                    .ok_or_else(|| tool_failure("oxlint", output))?;
                let path = record["filename"]
                    .as_str()
                    .and_then(|path| diagnostic_path(path, root))
                    .ok_or_else(|| tool_failure("oxlint", output))?;
                let file = sources
                    .get(&path)
                    .ok_or_else(|| format!("oxlint reported an unprojected file {path:?}"))?;
                let byte = record["labels"][0]["span"]["offset"]
                    .as_u64()
                    .and_then(|offset| usize::try_from(offset).ok())
                    .filter(|offset| *offset <= file.text.len())
                    .ok_or_else(|| tool_failure("oxlint", output))?;
                let description = record["code"].as_str().unwrap_or("diagnostic");
                if let Some(diagnostic) = map_diagnostic(
                    file,
                    byte,
                    format!("oxlint {description}: {message}"),
                    to_check,
                    fallback,
                    check_all,
                ) {
                    diagnostics.push(diagnostic);
                }
            }
            Ok(())
        }

        fn tool_failure(program: &str, output: &ToolOutput) -> String {
            let detail: String = output
                .stderr
                .trim()
                .chars()
                .chain(output.stdout.trim().chars())
                .take(400)
                .collect();
            format!("{program} failed ({}): {detail}", output.status)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::compiler::{
            ToolOutput, collect_compiler_diagnostics, collect_lint_diagnostics, compiler_config,
            parse_compiler_diagnostic, select_checker,
        };
        use super::{
            CheckContext, ValidationOverlay, ValidationSource, ValidationWorkspace,
            auxiliary_files, compiler_byte, in_place_request, map_compiler_diagnostic,
            map_diagnostic, safe_relative_path, syntax_diagnostics,
        };
        use crate::Checker;
        use sace_engine::adapter::matches_validation_auxiliary_file;
        use sace_model::SymbolMapEntry;
        use std::collections::BTreeSet;
        use std::io;
        use std::path::Path;
        use std::process::ExitStatus;

        fn status(code: i32) -> ExitStatus {
            #[cfg(unix)]
            {
                use std::os::unix::process::ExitStatusExt;
                ExitStatus::from_raw(code << 8)
            }
            #[cfg(windows)]
            {
                use std::os::windows::process::ExitStatusExt;
                ExitStatus::from_raw(u32::try_from(code).unwrap())
            }
        }

        /// #247: the wrapper lives in the project's directory, so `types` / `@types` and the
        /// project's relative paths resolve from there, and targets are relative to it.
        #[test]
        fn the_validation_config_is_rooted_in_the_project_directory() {
            let (wrapper, config) = compiler_config(
                Some("frontend/libs/app/tsconfig.json"),
                &["frontend/libs/app/src/App.tsx", "frontend/shared/util.ts"],
            );
            assert_eq!(wrapper, "frontend/libs/app/.sace-validate.tsconfig.json");
            assert_eq!(config["extends"], "./tsconfig.json");
            assert_eq!(
                config["files"],
                serde_json::json!(["./src/App.tsx", "../../../frontend/shared/util.ts"])
            );
            assert!(config["compilerOptions"].get("jsx").is_none());

            let (wrapper, config) = compiler_config(Some("tsconfig.json"), &["src/a.ts"]);
            assert_eq!(wrapper, ".sace-validate.tsconfig.json");
            assert_eq!(config["extends"], "./tsconfig.json");
            assert_eq!(config["files"], serde_json::json!(["./src/a.ts"]));

            let (wrapper, config) = compiler_config(None, &["src/a.ts"]);
            assert_eq!(wrapper, ".sace-validate.tsconfig.json");
            assert!(config.get("extends").is_none());
            assert_eq!(config["compilerOptions"]["jsx"], "react-jsx");
        }

        #[test]
        fn maps_utf16_columns_to_the_exact_body_and_line() {
            let text = "// header\r\nexport function first() {\r\n    return '🦀';\r\n}\r\nexport const second = '🦀' + nope;\n";
            let start = text.find("export function").unwrap();
            let second = text.find("export const").unwrap();
            let checked = String::from("first");
            let file = ValidationSource {
                text: text.to_owned(),
                map: vec![
                    SymbolMapEntry {
                        start_byte: start,
                        end_byte: second,
                        symbol_id: Some(checked.clone()),
                        line_offset: 1,
                    },
                    SymbolMapEntry {
                        start_byte: second,
                        end_byte: text.len(),
                        symbol_id: Some("second".to_owned()),
                        line_offset: 1,
                    },
                ],
                checked: Some(checked.clone()),
                roots: BTreeSet::new(),
            };
            let ids = BTreeSet::from([checked.clone()]);
            assert!(compiler_byte(text, 3, 14).is_none());
            let byte = compiler_byte(text, 3, 13).unwrap();
            let diagnostic =
                map_diagnostic(&file, byte, "error".into(), &ids, &checked, false).unwrap();
            assert_eq!(
                (diagnostic.symbol_id.as_str(), diagnostic.line),
                ("first", 2)
            );
            let column = text[second..text.find("nope").unwrap()]
                .encode_utf16()
                .count()
                + 1;
            let byte = compiler_byte(text, 5, column).unwrap();
            assert_eq!(&text[byte..byte + 4], "nope");
            assert!(map_diagnostic(&file, byte, "error".into(), &ids, &checked, false).is_none());
        }

        /// #247: a finding inside an unchecked module-level import (`__import_N`) is reported on
        /// the file's checked symbol whatever its code; a finding inside an unchecked sibling
        /// declaration is ignored whatever its code (attribution by span, not by error code).
        #[test]
        fn findings_in_unchecked_imports_belong_to_the_file_and_siblings_stay_ignored() {
            let text = "import { helper } from './missing';\nexport function run() {\n    return helper();\n}\nexport function sibling(): number {\n    return 'x';\n}\n";
            let run = text.find("export function run").unwrap();
            let sibling = text.find("export function sibling").unwrap();
            let entry = |start, end, id: &str| SymbolMapEntry {
                start_byte: start,
                end_byte: end,
                symbol_id: Some(id.to_owned()),
                line_offset: 1,
            };
            let checked = String::from("run");
            let file = ValidationSource {
                text: text.to_owned(),
                map: vec![
                    entry(0, run, "__import_0"),
                    entry(run, sibling, "run"),
                    entry(sibling, text.len(), "sibling"),
                ],
                checked: Some(checked.clone()),
                roots: BTreeSet::from(["__import_0".to_owned()]),
            };
            let overlay = ValidationOverlay::default();
            let to_check = BTreeSet::from([checked.clone()]);
            let context = CheckContext {
                overlay: &overlay,
                to_check: &to_check,
                fallback: &checked,
                check_all: false,
            };
            let missing = "TS2307: Cannot find module './missing'.".to_owned();
            let surfaced = map_compiler_diagnostic(&file, 23, missing, &context).unwrap();
            assert_eq!(surfaced.symbol_id, checked);
            assert_eq!(
                surfaced.message,
                "module import: TS2307: Cannot find module './missing'."
            );
            // Codes outside any fixed list surface too: the span, not the code, decides.
            for message in [
                "TS2503: Cannot find namespace 'JSX'.",
                "TS2503: Cannot find namespace 'Api'.",
                "TS1192: Module './missing' has no default export.",
                "TS2305: Module './missing' has no exported member 'helper'.",
            ] {
                let surfaced = map_compiler_diagnostic(&file, 9, message.to_owned(), &context);
                assert_eq!(
                    surfaced.map(|d| d.symbol_id),
                    Some(checked.clone()),
                    "{message}"
                );
            }
            let byte = text.find("'x'").unwrap();
            let ordinary = "TS2322: Type 'string' is not assignable.".to_owned();
            assert!(map_compiler_diagnostic(&file, byte, ordinary, &context).is_none());
            let unresolved = "TS2307: Cannot find module 'y'.".to_owned();
            assert!(
                map_compiler_diagnostic(&file, byte, unresolved, &context).is_none(),
                "a resolution failure inside an unchecked sibling is that sibling's"
            );
            // A file whose imports are checked themselves reports on the import, not the root.
            let import_checked = BTreeSet::from(["__import_0".to_owned()]);
            let context = CheckContext {
                to_check: &import_checked,
                ..context
            };
            let missing = "TS2307: Cannot find module './missing'.".to_owned();
            let direct = map_compiler_diagnostic(&file, 23, missing, &context).unwrap();
            assert_eq!(
                (direct.symbol_id.as_str(), direct.message.as_str()),
                ("__import_0", "TS2307: Cannot find module './missing'.")
            );
        }

        #[test]
        fn the_syntax_gate_rejects_unterminated_tsx_and_hostile_projection_paths() {
            let symbol = String::from("broken");
            let checked = BTreeSet::from([symbol.clone()]);
            let text = "export const Broken = <div>{";
            let file = ValidationSource {
                text: text.to_owned(),
                map: vec![SymbolMapEntry {
                    start_byte: 0,
                    end_byte: text.len(),
                    symbol_id: Some(symbol.clone()),
                    line_offset: 1,
                }],
                checked: Some(symbol.clone()),
                roots: BTreeSet::new(),
            };
            let mut diagnostics = Vec::new();
            syntax_diagnostics(
                "src/broken.tsx",
                &file,
                &checked,
                &symbol,
                false,
                &mut diagnostics,
            );
            assert!(!diagnostics.is_empty());
            assert_eq!(
                (diagnostics[0].symbol_id.as_str(), diagnostics[0].line),
                ("broken", 1)
            );
            for path in [
                "../escape.ts",
                "/tmp/escape.ts",
                "src/../escape.ts",
                "C:/escape.ts",
                "a\\evil.ts",
                "a\nb.ts",
                "node_modules/escape.ts",
            ] {
                assert!(!safe_relative_path(Path::new(path)), "accepted {path:?}");
            }
        }

        #[test]
        fn auxiliary_patterns_match_only_on_component_boundaries() {
            let patterns = auxiliary_files(None);
            for path in [
                "package.json",
                "frontend/jsconfig.json",
                "frontend/tsconfig.json",
                "config/tsconfig.build.json",
            ] {
                assert!(
                    matches_validation_auxiliary_file(path, &patterns),
                    "missed {path}"
                );
            }
            for path in [
                "frontend/nottsconfig.json",
                "tsconfig.foo/bar.json",
                "package.json.bak",
            ] {
                assert!(
                    !matches_validation_auxiliary_file(path, &patterns),
                    "matched {path}"
                );
            }
        }

        /// Removes a fixture checkout when the test ends, even on a failed assertion.
        struct Checkout(std::path::PathBuf);

        impl Drop for Checkout {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        /// #258: the in-place `tsgo --lsp` check runs the project's `tsgo` even though the
        /// project also installs `tsc` (nearly every real repository does); `checker = "tsc"`
        /// opts out; a deleted source still on disk falls back to the scratch tree (the server
        /// would read it from disk), and one gone from disk is only reported as a watched-file
        /// deletion, never overlaid as a fake empty document.
        #[test]
        fn in_place_check_prefers_tsgo_over_a_project_tsc_and_never_fakes_deletions() {
            let checkout = Checkout(std::env::temp_dir().join(format!(
                "sace-ts-in-place-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            )));
            let root = &checkout.0;
            let _ = std::fs::remove_dir_all(root);
            let bin = root.join("node_modules/.bin");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::create_dir_all(root.join("src")).unwrap();
            for tool in ["tsgo", "tsc", "tsgo.cmd", "tsc.cmd"] {
                std::fs::write(bin.join(tool), "").unwrap();
            }
            let config = r#"{"include":["src"]}"#;
            std::fs::write(root.join("tsconfig.json"), config).unwrap();
            let text = "export const a = 1;\n";
            std::fs::write(root.join("src/a.ts"), text).unwrap();
            let mut overlay = ValidationOverlay::default();
            overlay
                .configs
                .insert("tsconfig.json".to_owned(), config.to_owned());
            overlay.known_configs.insert("tsconfig.json".to_owned());
            overlay.sources.insert(
                "src/a.ts".to_owned(),
                ValidationSource {
                    text: text.to_owned(),
                    ..ValidationSource::default()
                },
            );
            overlay.deleted.insert("src/gone.ts".to_owned());
            let workspace = |checker| ValidationWorkspace {
                repo_root: Some(root),
                project: None,
                checker,
            };
            let targets = ["src/a.ts"];
            let canonical = sace_host::canonical_plain(root).unwrap();
            for checker in [Checker::Auto, Checker::Tsgo] {
                let request = in_place_request(&workspace(checker), &overlay, &targets)
                    .expect("tsgo is installed in the project");
                let tool = request.executable.file_name().unwrap().to_string_lossy();
                assert!(tool.starts_with("tsgo"), "{checker:?} ran {tool}");
                assert!(request.executable.starts_with(&canonical));
                assert!(
                    request.open.iter().all(|(_, text)| !text.is_empty()),
                    "no deleted file is overlaid as an empty document"
                );
                assert!(request.watched.contains(&canonical.join("src/gone.ts")));
            }
            assert!(
                in_place_request(&workspace(Checker::Tsc), &overlay, &targets).is_none(),
                "checker = \"tsc\" never starts tsgo"
            );
            std::fs::write(root.join("src/gone.ts"), "export const gone = 1;\n").unwrap();
            assert!(
                in_place_request(&workspace(Checker::Auto), &overlay, &targets).is_none(),
                "a deleted source still on disk is checked in the scratch tree"
            );
        }

        #[test]
        fn checker_selection_falls_back_only_when_tsgo_is_missing() {
            let mut invoked = Vec::new();
            let result = select_checker(Checker::Auto.tools(), |tool| {
                invoked.push(tool.to_owned());
                if tool == "tsgo" {
                    Err(io::ErrorKind::NotFound.into())
                } else {
                    Ok(ToolOutput {
                        status: status(0),
                        stdout: String::new(),
                        stderr: String::new(),
                    })
                }
            });
            assert!(result.unwrap().status.success());
            assert_eq!(invoked, ["tsgo", "tsc"]);
            let unavailable = select_checker(Checker::Auto.tools(), |_| {
                Err(io::ErrorKind::NotFound.into())
            })
            .unwrap_err();
            assert!(
                unavailable.contains("none of tsgo, tsc is installed"),
                "{unavailable}"
            );
            // An explicit checker never falls back to the other compiler.
            let mut invoked = Vec::new();
            let pinned = select_checker(Checker::Tsc.tools(), |tool| {
                invoked.push(tool.to_owned());
                Err(io::ErrorKind::NotFound.into())
            })
            .unwrap_err();
            assert_eq!(invoked, ["tsc"]);
            assert!(pinned.contains("none of tsc is installed"), "{pinned}");
            let mut invoked = Vec::new();
            let _ = select_checker(Checker::Tsgo.tools(), |tool| {
                invoked.push(tool.to_owned());
                Err(io::ErrorKind::NotFound.into())
            });
            assert_eq!(invoked, ["tsgo"]);
            let crashed = select_checker(Checker::Auto.tools(), |tool| {
                assert_eq!(tool, "tsgo");
                Ok(ToolOutput {
                    status: status(2),
                    stdout: String::new(),
                    stderr: "panic: compiler crash".into(),
                })
            })
            .unwrap();
            assert!(!crashed.status.success());
            assert!(
                collect_compiler_diagnostics(
                    &crashed,
                    Path::new("."),
                    &ValidationOverlay::default(),
                    &BTreeSet::new(),
                    &"checked".to_owned(),
                    false,
                    &mut Vec::new(),
                )
                .unwrap_err()
                .contains("compiler crash")
            );
        }

        #[test]
        fn compiler_parser_accepts_parentheses_in_paths_and_rejects_unrecognized_output() {
            let diagnostic =
                parse_compiler_diagnostic("src/(main).ts(2,14): error TS2322: Type mismatch.")
                    .unwrap();
            assert_eq!(diagnostic.location, Some(("src/(main).ts", 2, 14)));
            assert_eq!(diagnostic.code, "2322");
            assert!(parse_compiler_diagnostic("abort without a diagnostic").is_none());
        }

        #[test]
        fn oxlint_uses_its_byte_span_for_symbol_mapping() {
            let symbol = String::from("linted");
            let text = "// 🦀\nexport function run() {\n  debugger;\n}\n";
            let start = text.find("export").unwrap();
            let offset = text.find("debugger").unwrap();
            let mut overlay = ValidationOverlay::default();
            overlay.sources.insert(
                "src/run.ts".to_owned(),
                ValidationSource {
                    text: text.to_owned(),
                    map: vec![SymbolMapEntry {
                        start_byte: start,
                        end_byte: text.len(),
                        symbol_id: Some(symbol.clone()),
                        line_offset: 1,
                    }],
                    checked: Some(symbol.clone()),
                    roots: BTreeSet::new(),
                },
            );
            let output = ToolOutput {
                status: status(1),
                stdout: serde_json::json!({"diagnostics": [{
                    "filename": "src/run.ts",
                    "message": "debugger is not allowed",
                    "code": "eslint(no-debugger)",
                    "labels": [{"span":{"offset": offset}}]
                }]})
                .to_string(),
                stderr: String::new(),
            };
            let mut diagnostics = Vec::new();
            collect_lint_diagnostics(
                &output,
                Path::new("."),
                &overlay.sources,
                &BTreeSet::from([symbol.clone()]),
                &symbol,
                false,
                &mut diagnostics,
            )
            .unwrap();
            assert_eq!(
                (diagnostics[0].symbol_id.as_str(), diagnostics[0].line),
                ("linted", 2)
            );
        }

        #[test]
        fn dependency_import_and_unattributed_diagnostics_surface_on_fallback() {
            let text = "import { missing } from \"./nope\";\nexport const dep = missing;\n";
            let export_at = text.find("export const").unwrap();
            let dep_file = ValidationSource {
                text: text.to_owned(),
                map: vec![
                    SymbolMapEntry {
                        start_byte: 0,
                        end_byte: export_at,
                        symbol_id: Some("__import_0".to_owned()),
                        line_offset: 1,
                    },
                    SymbolMapEntry {
                        start_byte: export_at,
                        end_byte: text.len(),
                        symbol_id: Some("dep".to_owned()),
                        line_offset: 1,
                    },
                ],
                checked: None,
                roots: BTreeSet::from(["__import_0".to_owned()]),
            };
            let fallback = String::from("caller");
            let overlay = ValidationOverlay::default();
            let to_check = BTreeSet::from([fallback.clone()]);
            let context = CheckContext {
                overlay: &overlay,
                to_check: &to_check,
                fallback: &fallback,
                check_all: false,
            };
            let diag = map_compiler_diagnostic(
                &dep_file,
                10,
                "TS2307: Cannot find module './nope'.".to_owned(),
                &context,
            )
            .expect("dependency import root diagnostic must surface on fallback");
            assert_eq!(diag.symbol_id, fallback);
            assert!(diag.message.starts_with("module import: TS2307:"));

            // Unattributed gap in a dependency file also surfaces on fallback.
            let gap_file = ValidationSource {
                text: "/// <reference types=\"missing\" />\n".to_owned(),
                map: vec![SymbolMapEntry {
                    start_byte: 0,
                    end_byte: 34,
                    symbol_id: None,
                    line_offset: 1,
                }],
                checked: None,
                roots: BTreeSet::new(),
            };
            let gap_diag = map_compiler_diagnostic(
                &gap_file,
                4,
                "TS2688: Cannot find type definition file.".to_owned(),
                &context,
            )
            .expect("unattributed file-level diagnostic must surface on fallback");
            assert_eq!(gap_diag.symbol_id, fallback);
            assert!(gap_diag.message.contains("TS2688"));

            // Unchecked sibling declaration stays ignored.
            assert!(
                map_compiler_diagnostic(
                    &dep_file,
                    export_at + 1,
                    "TS2322: Type mismatch.".to_owned(),
                    &context,
                )
                .is_none()
            );
        }

        #[test]
        fn in_place_check_falls_back_when_untracked_ts_source_sits_on_disk() {
            let checkout = Checkout(std::env::temp_dir().join(format!(
                "sace-ts-untracked-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            )));
            let root = &checkout.0;
            let _ = std::fs::remove_dir_all(root);
            let bin = root.join("node_modules/.bin");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::create_dir_all(root.join("src")).unwrap();
            for tool in ["tsgo", "tsgo.cmd"] {
                std::fs::write(bin.join(tool), "").unwrap();
            }
            let config = r#"{"include":["src"]}"#;
            std::fs::write(root.join("tsconfig.json"), config).unwrap();
            let text = "export const a = 1;\n";
            std::fs::write(root.join("src/a.ts"), text).unwrap();
            // Ambient declaration file stays allowed in-place.
            std::fs::write(root.join("src/env.d.ts"), "declare const ENV: string;\n").unwrap();

            let mut overlay = ValidationOverlay::default();
            overlay
                .configs
                .insert("tsconfig.json".to_owned(), config.to_owned());
            overlay.known_configs.insert("tsconfig.json".to_owned());
            overlay.sources.insert(
                "src/a.ts".to_owned(),
                ValidationSource {
                    text: text.to_owned(),
                    ..ValidationSource::default()
                },
            );
            let workspace = ValidationWorkspace {
                repo_root: Some(root),
                project: None,
                checker: Checker::Auto,
            };
            let targets = ["src/a.ts"];
            assert!(
                in_place_request(&workspace, &overlay, &targets).is_some(),
                "ambient .d.ts file must not disable in-place tsgo"
            );

            // Adding an untracked broken .ts source forces the isolated scratch tree.
            std::fs::write(
                root.join("src/untracked_broken.ts"),
                "export const x = {{{;\n",
            )
            .unwrap();
            assert!(
                in_place_request(&workspace, &overlay, &targets).is_none(),
                "untracked .ts file on disk must force scratch fallback"
            );
        }
    }
}

//! Ephemeral TypeScript validation over the projected dependency closure.

pub(crate) mod compiler;
pub(crate) mod workspace;

use self::compiler::{
    PROBE_TEXT, collect_compiler_diagnostics, collect_lint_diagnostics, compiler_config,
    discover_ts7_lsp, probe_path, run_oxlint, run_type_checker,
};
use self::workspace::{
    backfill_checkout_sources, group_targets, load_checkout_configs, materialize_overlay,
    safe_relative_path,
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
    /// An unchanged checkout file copied only so the scratch tree can resolve imports of it:
    /// its own findings are not the transaction's.
    checkout: bool,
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
    /// Caller already proved no untracked checkout sources collide with this snapshot.
    untracked_verified: bool,
    /// Unchecked snapshot sources included in the scratch program only via ambient
    /// augmentations (not reachable from `targets`); their diagnostics never fail targets.
    ambient_only: BTreeSet<String>,
}

fn load_overlay_configs(
    workspace: &ValidationWorkspace<'_>,
    overlay: &mut ValidationOverlay,
    auxiliary: &[String],
) -> std::io::Result<()> {
    load_checkout_configs(
        workspace,
        &overlay.sources,
        &mut overlay.configs,
        &overlay.known_configs,
        auxiliary,
    )
}

#[derive(Debug, Clone, Copy)]
struct ScratchTools {
    type_check: bool,
    lint: bool,
}

/// Run the CLI tools over a materialized copy of the overlay.
fn check_in_scratch(
    workspace: &ValidationWorkspace<'_>,
    context: &CheckContext<'_>,
    targets: &[&str],
    project_ambient: &BTreeMap<Option<String>, Vec<String>>,
    tools: ScratchTools,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), String> {
    let &CheckContext {
        overlay,
        to_check,
        fallback,
        check_all,
    } = context;
    let scratch = sace_host::ScratchDir::new("sace-ts")
        .map_err(|error| format!("cannot create TypeScript validation workspace: {error}"))?;
    let root = scratch.path().join("sources");
    materialize_overlay(workspace, &root, overlay)
        .map_err(|error| format!("cannot materialize TypeScript validation workspace: {error}"))?;
    let projects = if tools.type_check {
        group_targets(workspace, &overlay.configs, targets)?
    } else {
        BTreeMap::new()
    };
    for (project, mut paths) in projects {
        let probe = probe_path(paths.first().copied().unwrap_or_default());
        if let Some(ambient) = project_ambient.get(&project) {
            for path in ambient {
                if !paths.contains(&path.as_str()) {
                    paths.push(path.as_str());
                }
            }
        }
        paths.push(&probe);
        let (wrapper, config) = compiler_config(project.as_deref(), &paths);
        if overlay.configs.contains_key(&wrapper) || overlay.sources.contains_key(&probe) {
            return Err(format!(
                "TypeScript validation file {wrapper:?} or {probe:?} collides with a project file"
            ));
        }
        fs::write(root.join(&probe), PROBE_TEXT)
            .map_err(|error| format!("cannot write TypeScript validation probe: {error}"))?;
        // The wrapper sits in the project's own directory (#247), so `types`, automatic
        // `@types` and relative paths resolve from where the project's `tsc` / `tsgo` would.
        let config_path = root.join(&wrapper);
        fs::write(&config_path, config.to_string())
            .map_err(|error| format!("cannot write TypeScript validation config: {error}"))?;
        let project_dir = config_path
            .parent()
            .map_or_else(|| root.clone(), Path::to_path_buf);
        let output = run_type_checker(
            workspace.checker,
            &root,
            &project_dir,
            scratch.path(),
            &config_path,
        )?;
        collect_compiler_diagnostics(&output, &root, context, &probe, diagnostics)?;
    }
    if tools.lint {
        let output = run_oxlint(&root, scratch.path(), targets)?;
        collect_lint_diagnostics(
            &output,
            &root,
            &overlay.sources,
            to_check,
            fallback,
            check_all,
            diagnostics,
        )?;
    }
    Ok(())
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
    let fail = |message| vec![Diagnostic::not_run(fallback.clone(), 1, message, None)];
    let check_all = checked_config.is_some();
    let lint = std::env::var_os("SACE_TS_OXLINT").is_some_and(|value| value == "1");
    let delta = hints
        .changed_containers
        .as_ref()
        .filter(|_| hints.base_matches_checkout && !check_all && !lint);
    if delta.is_some()
        && workspace.checker != Checker::Tsc
        && workspace.repo_root.is_some()
        && std::env::var_os("SACE_TS_LSP").is_none_or(|value| value != "0")
        && let Some(result) =
            validate_delta(adapter, lsp, workspace, snapshot, &checked, to_check, hints)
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
    // A source that does not parse leaves the rest unchecked.
    if !diagnostics.is_empty() {
        return Err(diagnostics
            .into_iter()
            .map(Diagnostic::incomplete)
            .collect());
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
    let config_error = |error| fail(format!("cannot load TypeScript configuration: {error}"));
    load_overlay_configs(workspace, &mut overlay, &auxiliary).map_err(config_error)?;
    let in_place = !hints.base_matches_checkout && {
        let context = CheckContext {
            overlay: &overlay,
            to_check,
            fallback,
            check_all,
        };
        check_in_place(lsp, workspace, &context, &targets, None, &mut diagnostics)
    };
    if in_place && !lint {
        return finish(diagnostics);
    }
    let project_ambient = if in_place {
        BTreeMap::new()
    } else {
        let projects = group_targets(workspace, &overlay.configs, &targets).map_err(fail)?;
        let ambient =
            backfill_checkout_sources(workspace, snapshot, &mut overlay, &targets, &projects)
                .map_err(|error| {
                    fail(format!(
                        "cannot read unchanged TypeScript dependencies: {error}"
                    ))
                })?;
        load_overlay_configs(workspace, &mut overlay, &auxiliary).map_err(config_error)?;
        ambient
    };
    let context = CheckContext {
        overlay: &overlay,
        to_check,
        fallback,
        check_all,
    };
    let tools = ScratchTools {
        type_check: !in_place,
        lint,
    };
    check_in_scratch(
        workspace,
        &context,
        &targets,
        &project_ambient,
        tools,
        &mut diagnostics,
    )
    .map_err(fail)?;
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

fn validate_delta(
    adapter: &dyn LanguageAdapter,
    lsp: &LspPool,
    workspace: &ValidationWorkspace<'_>,
    snapshot: &Snapshot,
    checked: &BTreeMap<&str, &SymbolId>,
    to_check: &BTreeSet<SymbolId>,
    hints: &ValidationHints,
) -> Option<Result<(), Vec<Diagnostic>>> {
    let changed = hints.changed_containers.as_ref()?;
    let fallback = *checked.values().next()?;
    let auxiliary = auxiliary_files(workspace.project);
    let mut overlay = collect_delta_overlay(adapter, snapshot, checked, changed, &auxiliary)?;
    overlay.untracked_verified = hints.untracked_verified;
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
        return Some(Err(diagnostics
            .into_iter()
            .map(Diagnostic::incomplete)
            .collect()));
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
            if !hints.untracked_verified {
                overlay
                    .unchanged_sources
                    .insert(container.path_meta.clone());
            }
        }
    }
    let context = CheckContext {
        overlay: &overlay,
        to_check,
        fallback,
        check_all: false,
    };
    // When the caller proves the checkout baseline via `base_git_sha`, reuse the
    // adapter's warm LSP pool keyed on `(repo_root, project, executable, base_git_sha)`.
    // Without a baseline identifier, fall back to a fresh ephemeral server.
    let baseline = hints
        .base_git_sha
        .as_deref()
        .map(str::trim)
        .filter(|sha| !sha.is_empty());
    let ephemeral;
    let pool = if baseline.is_some() {
        lsp
    } else {
        ephemeral = LspPool::default();
        &ephemeral
    };
    check_in_place(
        pool,
        workspace,
        &context,
        &targets,
        baseline,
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
        if !config && (container.language != adapter.language() || !is_source(&container.path_meta))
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
        let roots = entry
            .root_ids(|symbol| matches!(symbol.kind.as_str(), "import" | "reexport" | "trivia"));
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
                checkout: false,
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
/// - checker `tsc` (`[adapters.typescript]`), or no `tsgo` / `tsc-native` / TS 7 `tsc` at all,
///   or one without pull diagnostics.
///
/// Under the default checker `auto` a project-local `tsc` does not disable the in-place
/// check unless neither `tsgo`, `tsc-native`, nor a TS 7 `--lsp` `tsc` is installed; a project
/// whose pinned compiler must win sets `checker = "tsc"` (#221).
fn check_in_place(
    lsp: &LspPool,
    workspace: &ValidationWorkspace<'_>,
    context: &CheckContext<'_>,
    targets: &[&str],
    baseline: Option<&str>,
    diagnostics: &mut Vec<Diagnostic>,
) -> bool {
    if std::env::var_os("SACE_TS_LSP").is_some_and(|value| value == "0") {
        return false;
    }
    let Some(mut request) = in_place_request(lsp, workspace, context.overlay, targets) else {
        return false;
    };
    request.baseline = baseline.map(str::to_owned);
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
    lsp: &LspPool,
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
        let tool = discover_ts7_lsp(bins, lsp)?;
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
        // `tsgo --lsp` resolves relative imports to virtual `didOpen` files only when the
        // target parent directory exists on disk; fall back to the scratch tree when a move
        // or create introduces a directory absent from the checkout.
        if !absolute.parent().is_some_and(Path::is_dir) {
            return None;
        }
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
    if !overlay.untracked_verified && has_untracked_on_disk_sources(&root, overlay) {
        return None;
    }
    let project = workspace
        .project
        .map(|path| PathBuf::from(path.to_string_lossy().replace('\\', "/")));
    let modules: BTreeSet<PathBuf> = targets
        .iter()
        .flat_map(|path| Path::new(path).ancestors().skip(1))
        .map(|directory| root.join(directory).join("node_modules"))
        .collect();
    Some(lsp::Request {
        executable: executable?,
        targets: targets.iter().map(|path| root.join(path)).collect(),
        root,
        project,
        baseline: None,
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
    if file.checkout {
        return None;
    }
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

#[cfg(test)]
mod tests;

pub(crate) mod ambient;

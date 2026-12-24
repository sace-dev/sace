use crate::promote::AdapterSpec;
use crate::repo_layout::RepoLayout;
use sace_adapter_stdio::StdioAdapter;
use sace_engine::{LanguageAdapter, RouterAdapter};
use sace_model::{Contract, Snapshot};
use sace_sgp::adapter_catalog::{self, Wiring};
use sace_sgp::repo_config::{AdapterSection, CONFIG_PATH};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::RepoEntry;
use super::types::{
    AdapterWorkers, BUILTIN_ADAPTER, RegistryConfig, RegistryError, is_builtin_adapter,
};

/// Spawn one stdio sidecar per `(language, [program, args...])` behind a polyglot router (an
/// empty config yields an empty router that reports every language as unsupported).
/// `("markdown", ["builtin"])` wraps the router in [`sace_adapter_md::MarkdownOverlay`] so `.md`
/// and `.mdc` docs see code symbols for cross-references without spawning a subprocess.
/// `("text", ["builtin"])` / `("text", ["builtin:.lean", ".qnt"])` registers the lossless
/// [`sace_adapter_text::TextAdapter`] as the router's FALLBACK: it only gets files it selects that
/// no configured specific adapter (or the Markdown overlay) owns; without it, files and symbols
/// of unconfigured languages keep failing closed.
#[cfg(test)]
pub(super) fn spawn_adapters(
    adapters: &[(String, Vec<String>)],
    repo_root: Option<&Path>,
) -> Result<Box<dyn LanguageAdapter>, RegistryError> {
    spawn_adapters_checked(adapters, repo_root, false)
}

/// [`spawn_adapters`] shaped by `layout` (a repo's `sace.toml`, #142).
pub fn spawn_adapters_with_layout(
    adapters: &[(String, Vec<String>)],
    repo_root: Option<&Path>,
    layout: &RepoLayout,
) -> Result<Box<dyn LanguageAdapter>, RegistryError> {
    spawn_adapters_with_env(adapters, repo_root, false, &[], None, None, layout)
}

/// Refuse an import whose `sace.toml` names paths the imported snapshot lacks, or that no
/// adapter imported (so it would never be validated on commit).
pub(super) fn check_imported_config(
    layout: &RepoLayout,
    snapshot: &Snapshot,
) -> Result<(), RegistryError> {
    let Some(config) = layout.config() else {
        return Ok(());
    };
    if snapshot
        .containers
        .values()
        .all(|c| c.path_meta != CONFIG_PATH)
    {
        return Err(RegistryError::Adapter(format!(
            "{CONFIG_PATH} is in the checkout but no adapter imported it: register the built-in \
             config adapter (`--adapter config=builtin`) so it is part of the graph and checked \
             on every commit"
        )));
    }
    let paths = snapshot
        .containers
        .values()
        .map(|c| c.path_meta.clone())
        .collect();
    let dangling = config.dangling_paths(&paths);
    if dangling.is_empty() {
        Ok(())
    } else {
        Err(RegistryError::Adapter(format!(
            "{CONFIG_PATH} names paths the imported snapshot does not hold:\n{}",
            sace_sgp::repo_config::render_issues(CONFIG_PATH, &dangling)
        )))
    }
}

/// The adapter set a handle of `entry` serves (`config.default_adapters` when it has none).
pub(super) fn effective_adapters<'a>(
    entry: &'a RepoEntry,
    config: &'a RegistryConfig,
) -> &'a Vec<AdapterSpec> {
    if entry.adapters.is_empty() {
        &config.default_adapters
    } else {
        &entry.adapters
    }
}

/// Resolve the adapters for a new CLI or REST registration and persist the selected routes.
pub fn registration_adapters(
    mut adapters: Vec<AdapterSpec>,
    defaults: &[AdapterSpec],
    default_text_fallback: bool,
) -> Vec<AdapterSpec> {
    if adapters.is_empty() {
        adapters.extend_from_slice(defaults);
    }
    if default_text_fallback
        && !adapters
            .iter()
            .any(|(language, _)| language == sace_adapter_text::LANGUAGE)
    {
        adapters.push((
            sace_adapter_text::LANGUAGE.to_owned(),
            vec![sace_adapter_text::CATCH_ALL_BUILTIN.to_owned()],
        ));
    }
    adapters
}

/// The routers of one repo handle: the commit guard, the dedicated fast AST staging lane and one
/// per compiler-pool worker. Lightweight adapters share the guard slot across compiler workers.
pub struct LiveRouters {
    pub guard: Arc<dyn LanguageAdapter>,
    /// Fast AST staging lane (issue #100): `stage_batch` / `write_symbol` / `create_symbol`
    /// parse and analyze here, NEVER on a compiler-pool worker, so staging answers in
    /// milliseconds even while every worker sits in a slow `validate_scoped`.
    pub fast: Arc<dyn LanguageAdapter>,
    pub workers: Vec<Arc<dyn LanguageAdapter>>,
}

impl std::fmt::Debug for LiveRouters {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveRouters")
            .field("workers", &self.workers.len())
            .finish_non_exhaustive()
    }
}

/// Adapter-cache slot of the commit guard router.
pub const GUARD_SLOT: &str = "guard";

/// Adapter-cache slot of the fast AST staging router.
pub const FAST_SLOT: &str = "fast";

/// Adapter-cache slot of compiler-pool worker `index` (`w0`, `w1`, ...).
pub fn worker_slot(index: usize) -> String {
    format!("w{index}")
}

/// Private `(SACE_RS_SCRATCH_DIR, SACE_RS_TARGET_DIR)` of router `slot` under a repo's adapter
/// cache root (`{data_dir}/adapter-cache/{repo_id}`): `{root}/{slot}/scratch` and
/// `{root}/{slot}/target`. Every slot (guard, fast lane, each compiler worker) owns its own pair,
/// so concurrent `validate_scoped` calls never serialize on (or contaminate) a shared mirror's
/// `.sace.lock` / `.sace-target.lock`.
pub fn adapter_slot_dirs(cache_root: &Path, slot: &str) -> (PathBuf, PathBuf) {
    let base = cache_root.join(slot);
    (base.join("scratch"), base.join("target"))
}

/// `{data_dir}/adapter-cache/{repo_id}` made absolute (a relative `--data-dir` must not become a
/// relative `CARGO_TARGET_DIR` resolved against a sidecar's or cargo's own working directory), or
/// `None` for a registry without a data dir.
pub fn adapter_cache_root(data_dir: &Path, repo_id: &str) -> Option<PathBuf> {
    if data_dir.as_os_str().is_empty() {
        return None;
    }
    let root = data_dir.join("adapter-cache").join(repo_id);
    Some(std::path::absolute(&root).unwrap_or(root))
}

/// Spawn the router of slot `slot`. With `cache_root` and at least one stdio sidecar or
/// in-process Rust adapter, that slot's private scratch / target dirs ([`adapter_slot_dirs`])
/// are created and handed to its sidecars as `SACE_RS_SCRATCH_DIR` / `SACE_RS_TARGET_DIR` and
/// to its `rust=builtin` adapter directly, so the guard, the fast lane and every compiler
/// worker keep isolated Cargo mirrors and target dirs.
pub(super) fn spawn_slot_router(
    adapters: &[AdapterSpec],
    repo_root: Option<&Path>,
    cache_root: Option<&Path>,
    slot: &str,
    workers: &mut AdapterWorkers,
    layout: &RepoLayout,
) -> Result<Arc<dyn LanguageAdapter>, RegistryError> {
    let needs_slot_dirs = adapters.iter().any(|(language, command)| {
        !is_builtin_adapter(command)
            || matches!(
                adapter_catalog::builtin_wiring(language),
                Some(Wiring::Rust)
            )
    });
    let mut env: Vec<(String, String)> = Vec::new();
    let mut slot_dirs = None;
    if let Some(root) = cache_root.filter(|_| needs_slot_dirs) {
        let (scratch, target) = adapter_slot_dirs(root, slot);
        for dir in [&scratch, &target] {
            fs::create_dir_all(dir).map_err(|source| RegistryError::Io {
                path: dir.clone(),
                source: Arc::new(source),
            })?;
        }
        env.push((
            "SACE_RS_SCRATCH_DIR".to_owned(),
            scratch.to_string_lossy().into_owned(),
        ));
        env.push((
            "SACE_RS_TARGET_DIR".to_owned(),
            target.to_string_lossy().into_owned(),
        ));
        slot_dirs = Some((scratch, target));
    }
    Ok(Arc::from(spawn_adapters_with_env(
        adapters,
        repo_root,
        false,
        &env,
        Some((slot, workers)),
        slot_dirs.as_ref(),
        layout,
    )?))
}

/// Configure lazy guard, fast AST and compiler worker routers for `adapters`. With
/// `cache_root` ([`adapter_cache_root`]) every slot gets its own scratch / target dirs
/// ([`adapter_slot_dirs`]: `guard`, `fast`, `w0`, `w1`, ...).
pub(super) fn spawn_live_routers(
    adapters: &[AdapterSpec],
    repo_root: Option<&Path>,
    cache_root: Option<&Path>,
    workers: usize,
    layout: &RepoLayout,
) -> Result<(LiveRouters, AdapterWorkers), RegistryError> {
    let mut health = AdapterWorkers::new();
    let mut spawn =
        |slot: &str| spawn_slot_router(adapters, repo_root, cache_root, slot, &mut health, layout);
    let guard = spawn(GUARD_SLOT)?;
    let fast = spawn(FAST_SLOT)?;
    let workers = (0..workers.max(1))
        .map(|i| spawn(&worker_slot(i)))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((
        LiveRouters {
            guard,
            fast,
            workers,
        },
        health,
    ))
}

/// [`spawn_adapters`]; with `probe`, every stdio sidecar must also answer one side-effect-free
/// `classify_compat` round trip (a sidecar that exits, hangs up or speaks no protocol fails
/// here, before anything is mutated).
pub(crate) fn spawn_adapters_checked(
    adapters: &[(String, Vec<String>)],
    repo_root: Option<&Path>,
    probe: bool,
) -> Result<Box<dyn LanguageAdapter>, RegistryError> {
    spawn_adapters_with_env(
        adapters,
        repo_root,
        probe,
        &[],
        None,
        None,
        &RepoLayout::default(),
    )
}

/// Spawn every adapter of `adapters` (rooted at `repo_root`) and require each stdio sidecar to
/// answer its startup probe, then stop them again: the `adapters` check of
/// `sace-server doctor --runtime` (#141). Nothing is registered or mutated.
pub fn probe_adapters(
    adapters: &[AdapterSpec],
    repo_root: Option<&Path>,
) -> Result<(), RegistryError> {
    spawn_adapters_checked(adapters, repo_root, true).map(drop)
}

/// [`spawn_adapters_checked`] whose stdio sidecars additionally receive `extra_env` (e.g. a
/// router slot's private `SACE_RS_SCRATCH_DIR` / `SACE_RS_TARGET_DIR`) and whose in-process
/// Rust adapter uses `slot_dirs` (that slot's private `(scratch, target)` pair).
pub(super) fn spawn_adapters_with_env(
    adapters: &[(String, Vec<String>)],
    repo_root: Option<&Path>,
    probe: bool,
    extra_env: &[(String, String)],
    mut live_slot: Option<(&str, &mut AdapterWorkers)>,
    slot_dirs: Option<&(PathBuf, PathBuf)>,
    layout: &RepoLayout,
) -> Result<Box<dyn LanguageAdapter>, RegistryError> {
    let mut owned_env: Vec<(String, String)> = Vec::with_capacity(extra_env.len() + 1);
    if let Some(root) = repo_root {
        owned_env.push((
            "SACE_REPO_ROOT".to_owned(),
            root.to_string_lossy().into_owned(),
        ));
    }
    owned_env.extend(extra_env.iter().cloned());
    let mut router = RouterAdapter::new();
    if let Some(filter) = layout.path_filter() {
        router.set_path_filter(filter);
    }
    let mut enable_markdown = false;
    for (language, command) in adapters {
        let Some((program, args)) = command.split_first() else {
            return Err(RegistryError::Adapter(format!(
                "adapter `{language}` has an empty command"
            )));
        };
        if language == sace_adapter_text::LANGUAGE
            && let Some(text) = sace_adapter_text::TextAdapter::from_builtin_command(program, args)
        {
            let mut text =
                text.map_err(|e| RegistryError::Adapter(format!("adapter `{language}`: {e}")))?;
            if !layout.text_include().is_empty() {
                let specs: Vec<String> = text
                    .patterns()
                    .iter()
                    .map(ToString::to_string)
                    .chain(layout.text_include().iter().cloned())
                    .collect();
                text = sace_adapter_text::TextAdapter::with_patterns(specs)
                    .map(|t| t.with_max_file_bytes(text.max_file_bytes()))
                    .map_err(|e| {
                        RegistryError::Adapter(format!("{CONFIG_PATH} text include: {e}"))
                    })?;
            }
            router.register_fallback(language.clone(), Box::new(text));
            router.set_import_path_discovery(language, sace_sgp::text_import_candidates);
            continue;
        }
        if program.starts_with("builtin:") {
            return Err(RegistryError::Adapter(format!(
                "adapter `{language}`: only `{}=builtin` takes a pattern list",
                sace_adapter_text::LANGUAGE
            )));
        }
        if program == BUILTIN_ADAPTER && args.is_empty() {
            let configured = layout.config().and_then(|config| config.adapter(language));
            match adapter_catalog::builtin_wiring(language) {
                Some(Wiring::TypeScript) => {
                    // @sace-calls typescript_adapter
                    let adapter = typescript_adapter(repo_root, configured)?;
                    router.register(language.clone(), Box::new(adapter));
                }
                Some(Wiring::MarkdownOverlay) => enable_markdown = true,
                Some(Wiring::Router(build)) => {
                    // @sace-calls checked_adapter
                    let build = |checker: Option<&str>| checker.is_none().then(build);
                    router.register(language.clone(), checked_adapter(configured, build)?);
                }
                Some(Wiring::RouterWithChecker(build)) => {
                    router.register(language.clone(), checked_adapter(configured, build)?);
                }
                Some(Wiring::Sfc) => register_sfc(&mut router, adapters, repo_root),
                Some(Wiring::Python) => {
                    router.register(
                        language.clone(),
                        Box::new(sace_adapter_py::PyAdapter::new()),
                    );
                }
                Some(Wiring::Rust) => {
                    let (scratch, target) = slot_dirs.cloned().unzip();
                    router.register(
                        language.clone(),
                        Box::new(sace_adapter_rs::RustAdapter::new(
                            repo_root, scratch, target,
                        )),
                    );
                }
                // `text=builtin` was dispatched above (it is the router's fallback).
                Some(Wiring::TextFallback) | None => {
                    return Err(RegistryError::Adapter(format!(
                        "adapter {language} does not have a builtin implementation (supported: {})",
                        adapter_catalog::builtin_languages_list()
                    )));
                }
            }
            continue;
        }
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let mode = adapter_catalog::soundness(language);
        let mut sidecar_env = owned_env.clone();
        sidecar_env.extend(layout.sidecar_env(language, repo_root));
        let envs: Vec<(&str, &str)> = sidecar_env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        if let Some((slot, workers)) = &mut live_slot {
            let slots = workers.entry(language.clone()).or_default();
            let child = if *slot != GUARD_SLOT
                && *slot != FAST_SLOT
                && adapter_catalog::shared_across_workers(language)
                && let Some(guard) = slots.first()
            {
                Arc::clone(guard)
            } else {
                let declared = adapter_catalog::auxiliary_files(language);
                let child = Arc::new(
                    StdioAdapter::lazy_with_env(language.clone(), mode, program, &arg_refs, &envs)
                        .with_auxiliary_discovery(declared, slots.first().map(Arc::as_ref)),
                );
                slots.push(Arc::clone(&child));
                child
            };
            router.register_shared_with_mode(language.clone(), child, mode);
            continue;
        }
        let child = StdioAdapter::spawn_with_env(language.clone(), mode, program, &arg_refs, &envs)
            .map_err(|e| {
                RegistryError::Adapter(format!("failed to spawn `{language}` adapter: {e}"))
            })?;
        if probe {
            let face = Contract::new(language.clone(), String::new());
            let reply = child
                .call_raw(
                    "classify_compat",
                    serde_json::json!({ "old": face, "new": face }),
                )
                .map_err(|e| {
                    RegistryError::Adapter(format!(
                        "`{language}` adapter failed its startup probe: {e}"
                    ))
                })?;
            if reply.get("compat").is_none() {
                return Err(RegistryError::Adapter(format!(
                    "`{language}` adapter answered its startup probe without `compat`: {reply}"
                )));
            }
        }
        router.register_with_mode(language.clone(), Box::new(child), mode);
    }
    for (language, command) in adapters {
        if command.as_slice() == ["builtin"] && language != sace_adapter_text::LANGUAGE {
            router.set_import_path_discovery(language, sace_sgp::git_import_candidates);
        }
    }
    if enable_markdown {
        // The overlay owns `.md` / `.mdc`: the text fallback must never import them too.
        router.reserve_language("markdown");
        let mut md = sace_adapter_md::MarkdownAdapter::from_env().map_err(|e| {
            RegistryError::Adapter(format!("invalid markdown adapter configuration: {e}"))
        })?;
        if let Some(root_path) = repo_root {
            md = md.with_repo_root(root_path.to_path_buf());
        }
        let mut overlay = sace_adapter_md::MarkdownOverlay::new(Box::new(router), md);
        // The overlay wraps the router from the outside, so it takes the same `sace.toml` scope.
        if let Some(filter) = layout.path_filter() {
            overlay = overlay.with_path_filter(filter);
        }
        Ok(Box::new(overlay))
    } else {
        Ok(Box::new(router))
    }
}

pub(super) fn register_sfc(
    router: &mut RouterAdapter,
    configured: &[AdapterSpec],
    repo_root: Option<&Path>,
) {
    use sace_adapter_sfc::{SfcAdapter, SfcDialect};

    for dialect in [SfcDialect::Vue, SfcDialect::Svelte, SfcDialect::Astro] {
        let language = dialect.language();
        if configured.iter().any(|(explicit, _)| explicit == language) {
            continue;
        }
        let mut adapter = SfcAdapter::new().with_dialect(dialect);
        if let Some(root) = repo_root {
            adapter = adapter.with_repo_root(root.to_path_buf());
        }
        router.register(language, Box::new(adapter));
    }
}

/// The built-in TypeScript adapter with the `project` and `checker` of `[adapters.typescript]`.
fn typescript_adapter(
    repo_root: Option<&Path>,
    configured: Option<&AdapterSection>,
) -> Result<sace_adapter_ts::TsAdapter, RegistryError> {
    let mut adapter = repo_root.map_or_else(sace_adapter_ts::TsAdapter::default, |root| {
        sace_adapter_ts::TsAdapter::with_repo_root(root.to_path_buf())
    });
    if let Some(project) = configured.and_then(|c| c.project.as_deref()) {
        adapter = adapter.with_layout_project(PathBuf::from(project));
    }
    if let Some(checker) = configured.and_then(|c| c.checker.as_deref()) {
        let checker = checker.parse::<sace_adapter_ts::Checker>().map_err(|e| {
            RegistryError::Adapter(format!("{CONFIG_PATH} [adapters.typescript] checker: {e}"))
        })?;
        adapter = adapter.with_checker(checker);
    }
    Ok(adapter)
}

/// What `build` makes of the `checker` in `[adapters.<lang>]`; `None` refuses that value.
fn checked_adapter(
    configured: Option<&AdapterSection>,
    build: impl FnOnce(Option<&str>) -> Option<Box<dyn LanguageAdapter>>,
) -> Result<Box<dyn LanguageAdapter>, RegistryError> {
    build(configured.and_then(|c| c.checker.as_deref())).ok_or_else(|| {
        let section = configured.cloned().unwrap_or_default();
        RegistryError::Adapter(format!(
            "{CONFIG_PATH} [adapters.{}] checker: this server's adapter has no checker `{}`",
            section.lang,
            section.checker.unwrap_or_default()
        ))
    })
}

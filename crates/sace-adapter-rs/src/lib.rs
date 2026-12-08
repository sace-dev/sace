//! `sace-adapter-rs`: SACE's built-in, in-process Rust [`LanguageAdapter`] (`rust=builtin`).
//!
//! `syn` parsing for import / analysis / projection / move planning, and a real `cargo check`
//! (or direct `rustc` replay, or rust-analyzer) for `StaticSound` validation. The same code also
//! serves the legacy stdio sidecar (`adapters/rs`, [`stdio_main`]).
//!
//! Locking: only `validate_scoped*` takes the `cargo check` state ([`check::CheckState`]). The
//! AST paths (import, `parse_in_memory`, analysis, projection, move planning, rename) keep their
//! own `cargo metadata` cache, so a long `cargo check` never stalls them.
//!
//! `RUSTC_WRAPPER`: the direct-`rustc` engine captures Cargo's exact `rustc` invocations by
//! running the CURRENT executable as `RUSTC_WRAPPER`. A host binary opts in by calling
//! [`rustc_wrapper_entry`] first thing in `main`; without it, validation runs plain
//! `cargo check` (same verdict, no replay fast path).

mod bridges;
pub mod cargo_layout;
mod check;
mod extract;
mod import;
mod includes;
mod lifecycle;
mod model;
mod move_containers;
mod project;
mod ra_daemon;
mod rename;
mod resolve;
mod rustc_direct;
mod stdio;

pub use stdio::stdio_main;

use model::{Contract, DependencyEdge, Diagnostic, ProjectedContainer, Snapshot, SymbolVersion};
use sace_engine::{
    CompatClass, ContainerMoveRequest, InMemoryParseError, LanguageAdapter, MovePlan, ParsedSymbol,
    SoundnessMode, SymbolAnalysis, SyntaxError, ValidationHints,
};
use sace_model::{ContainerId, SymbolId};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The router language this adapter serves.
pub const LANGUAGE: &str = import::LANGUAGE;

/// Repo-relative build inputs every Rust validation must see next to the sources.
pub const AUXILIARY_FILES: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain",
    "rust-toolchain.toml",
    ".cargo/config",
    ".cargo/config.toml",
];

/// Snapshots up to this many containers are handed over whole (never re-sliced).
const SLICE_THRESHOLD: usize = 64;

/// Set once a host binary ran [`rustc_wrapper_entry`]: its executable then answers the
/// `RUSTC_WRAPPER` protocol, so the direct-`rustc` engine may use it for flag capture.
static WRAPPER_CAPABLE: AtomicBool = AtomicBool::new(false);

/// The `RUSTC_WRAPPER` hook every host binary embedding this adapter calls FIRST in `main`
/// (before argument parsing or any runtime starts).
///
/// When Cargo runs this executable as `RUSTC_WRAPPER` for flag capture
/// (`SACE_RS_CAPTURE_OUT` set, `<exe> <rustc> <args...>`), it records the invocation, runs the
/// real `rustc` and returns its exit code: the caller must exit with it immediately. Otherwise
/// it returns `None` and marks this executable as wrapper-capable.
pub fn rustc_wrapper_entry() -> Option<i32> {
    if let Some(dir) = std::env::var_os(rustc_direct::CAPTURE_ENV) {
        let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
        if args.len() >= 2 {
            return Some(rustc_direct::wrapper_main(Path::new(&dir), &args));
        }
    }
    WRAPPER_CAPABLE.store(true, Ordering::Release);
    None
}

/// Whether the current executable answers the `RUSTC_WRAPPER` protocol
/// ([`rustc_wrapper_entry`] ran in this process).
pub(crate) fn wrapper_capable() -> bool {
    WRAPPER_CAPABLE.load(Ordering::Acquire)
}

/// Lock `mutex`, recovering a poisoned lock: every guarded value here is a cache whose worst
/// state after a panic is a stale entry the next call revalidates.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Drop `proc_macro2`'s thread-local span source map after AST-heavy work: it grows with every
/// parse and would otherwise accumulate forever on long-lived (e.g. Tokio blocking) threads.
pub(crate) fn release_spans() {
    proc_macro2::extra::invalidate_current_thread_spans();
}

/// The built-in Rust [`LanguageAdapter`].
pub struct RustAdapter {
    /// Import roots seen by this adapter, most recent last (the repo root first).
    roots: Mutex<Vec<PathBuf>>,
    /// The AST side's `cargo metadata` cache. Never held across a `cargo check`.
    ast: Mutex<check::MetaCache>,
    /// The `cargo check` side (scratch mirrors, target dirs, captured flags, rust-analyzer).
    /// Locked ONLY by `validate_scoped*`.
    check: Mutex<check::CheckState>,
}

impl std::fmt::Debug for RustAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RustAdapter")
            .field("roots", &*lock(&self.roots))
            .finish_non_exhaustive()
    }
}

impl Default for RustAdapter {
    fn default() -> Self {
        Self::new(None, None, None)
    }
}

impl RustAdapter {
    /// An adapter rooted at `repo_root` whose `cargo check` mirrors live under `scratch_dir`
    /// and whose Cargo builds go to `target_dir`. Each `None` falls back to
    /// `SACE_REPO_ROOT` / `SACE_RS_SCRATCH_DIR` / `SACE_RS_TARGET_DIR`, then to temp dirs.
    /// Hosts give every concurrently validating instance (guard, fast lane, each compiler
    /// worker) its own scratch / target pair.
    pub fn new(
        repo_root: Option<&Path>,
        scratch_dir: Option<PathBuf>,
        target_dir: Option<PathBuf>,
    ) -> Self {
        let mut ast = check::MetaCache::default();
        let mut state = check::CheckState::default();
        state.scratch_dir = scratch_dir.map(absolute);
        state.target_dir = target_dir.map(absolute);
        if let Some(root) = repo_root {
            ast.note_root(root);
            state.note_root(root);
        }
        Self {
            roots: Mutex::new(ast.roots.clone()),
            ast: Mutex::new(ast),
            check: Mutex::new(state),
        }
    }

    /// Record an import root (canonical, most recent last).
    fn note_root(&self, root: &Path) {
        let root = sace_host::canonical_plain(root).unwrap_or_else(|_| root.to_path_buf());
        let mut roots = lock(&self.roots);
        roots.retain(|r| r != &root);
        roots.push(root);
    }

    fn roots(&self) -> Vec<PathBuf> {
        lock(&self.roots).clone()
    }

    /// The AST-side metadata cache with the current roots.
    fn ast(&self) -> MutexGuard<'_, check::MetaCache> {
        let roots = self.roots();
        let mut ast = lock(&self.ast);
        ast.roots = roots;
        ast
    }

    /// Refs, contract and doc of `symbol` resolved against `snapshot` (which must hold it).
    fn analyze(&self, snapshot: &Snapshot, symbol: &SymbolVersion) -> AnalyzedSymbol {
        let root = check::pick_root(&self.roots(), snapshot);
        let idx = {
            let mut ast = self.ast();
            resolve::CrateIndex::build_cached(snapshot, root.as_deref(), &mut ast)
        };
        let (refs, unresolved) = idx.refs_for(symbol);
        let (surface, doc) = if symbol.parent_id.is_some() {
            let (_, surface, doc) = associated_metadata(&symbol.body);
            (surface, doc)
        } else {
            (
                extract::surface_for(&symbol.body),
                extract::doc_for(&symbol.body),
            )
        };
        AnalyzedSymbol {
            refs,
            unresolved,
            contract: Contract::new(LANGUAGE, surface),
            doc,
        }
    }

    /// `validate_scoped` on the `cargo check` side, returning the full report.
    fn validate(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
        engine: check::Engine,
        hints: check::ValidateHints,
        baseline: Option<&check::BaselineScope>,
    ) -> check::Validation {
        let roots = self.roots();
        let mut state = lock(&self.check);
        for root in &roots {
            if !state.meta.roots.contains(root) {
                state.meta.roots.push(root.clone());
            }
        }
        check::validate_scoped_with_baseline(
            &mut state, snapshot, to_check, engine, hints, baseline,
        )
    }
}

/// `path` made absolute against the current directory (Cargo runs elsewhere).
fn absolute(path: PathBuf) -> PathBuf {
    std::path::absolute(&path).unwrap_or(path)
}

/// What [`RustAdapter::analyze`] extracts from one symbol.
struct AnalyzedSymbol {
    refs: Vec<DependencyEdge>,
    unresolved: BTreeSet<String>,
    contract: Contract,
    doc: String,
}

/// `(info, surface, doc)` of an `impl` / `trait` member body.
fn associated_metadata(body: &str) -> (Option<extract::ItemInfo>, String, String) {
    let Ok(item) = extract::parse_impl_member(body) else {
        return (None, extract::collapse(body), String::new());
    };
    let Some((info, attrs)) = extract::impl_member_info(&item) else {
        return (None, extract::collapse(body), String::new());
    };
    (
        Some(info),
        extract::impl_member_surface(body, &item),
        extract::doc_of(attrs),
    )
}

/// One declaration's metadata ([`LanguageAdapter::parse_symbol`]).
fn parse_symbol(body: &str) -> ParsedSymbol {
    match extract::parse_single_item(body) {
        Err((line, message)) => ParsedSymbol {
            ok: false,
            syntax_error: Some(SyntaxError { line, message }),
            ..ParsedSymbol::default()
        },
        Ok(item) => {
            let info = extract::item_info(&item, 0);
            ParsedSymbol {
                ok: true,
                kind: info.as_ref().map(|i| i.kind.to_owned()),
                namespace: info.as_ref().map(|i| i.namespace.to_owned()),
                display_name: info.as_ref().map(|i| i.name.clone()),
                visibility: info.as_ref().map(|i| i.visibility.clone()),
                contract: Some(Contract::new(LANGUAGE, extract::surface_for(body))),
                doc: Some(extract::doc_for(body)),
                syntax_error: None,
            }
        }
    }
}

/// Compatibility of two contract surfaces. Rust has very few non-breaking face changes: we
/// recognise new members added to an inherent `impl` block; any other change is `Breaking`.
fn classify_compat(old: &Contract, new: &Contract) -> CompatClass {
    if old.surface == new.surface {
        return CompatClass::Identical;
    }
    if old.language != new.language {
        return CompatClass::Unknown;
    }
    // Boundary lines (`provides` / `consumes`, see `bridges`) never change the Rust face: the
    // engine relinks cross-language edges from them on its own.
    let (old_native, new_native) = (
        bridges::strip_lines(&old.surface),
        bridges::strip_lines(&new.surface),
    );
    if old_native == new_native {
        return CompatClass::Compatible;
    }
    let header = |s: &str| s.split_once('{').map(|(h, _)| h.trim().to_string());
    let inherent_impl =
        |h: &str| (h.starts_with("impl") || h.contains(" impl")) && !h.contains(" for ");
    if let (Some(ha), Some(hb)) = (header(&old_native), header(&new_native))
        && ha == hb
        && inherent_impl(&ha)
        && impl_members(&old_native).is_subset(&impl_members(&new_native))
    {
        return CompatClass::Compatible;
    }
    CompatClass::Breaking
}

fn impl_members(surface: &str) -> BTreeSet<String> {
    let inner = surface.split_once('{').map_or("", |(_, r)| r);
    let inner = inner.rsplit_once('}').map_or(inner, |(l, _)| l);
    inner
        .split(';')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// A minimal self-contained sub-snapshot covering `seeds` plus their transitive dependency
/// closure (`refs` + `dep_order`): exactly what the stdio sidecar was sent, so the in-process
/// adapter compiles and resolves the same inputs. Borrowed when nothing would be dropped.
fn slice_closure<'a>(snapshot: &'a Snapshot, seeds: &BTreeSet<ContainerId>) -> Cow<'a, Snapshot> {
    if snapshot.containers.len() <= SLICE_THRESHOLD {
        return Cow::Borrowed(snapshot);
    }
    let mut wanted: BTreeSet<ContainerId> = seeds.clone();
    let mut frontier: Vec<ContainerId> = seeds.iter().cloned().collect();
    while let Some(cid) = frontier.pop() {
        let Some(ctr) = snapshot.containers.get(&cid) else {
            continue;
        };
        for dep in &ctr.dep_order {
            if wanted.insert(dep.container_id.clone()) {
                frontier.push(dep.container_id.clone());
            }
        }
        for sid in &ctr.members {
            let Some(sv) = snapshot.symbols.get(sid) else {
                continue;
            };
            for edge in &sv.refs {
                if let Some(target) = snapshot.symbols.get(&edge.to)
                    && wanted.insert(target.container_id.clone())
                {
                    frontier.push(target.container_id.clone());
                }
            }
        }
    }
    if snapshot.containers.keys().all(|c| wanted.contains(c))
        && snapshot
            .symbols
            .values()
            .all(|sv| wanted.contains(&sv.container_id))
    {
        return Cow::Borrowed(snapshot);
    }
    let containers: BTreeMap<_, _> = wanted
        .iter()
        .filter_map(|cid| {
            snapshot
                .containers
                .get(cid)
                .map(|c| (cid.clone(), c.clone()))
        })
        .collect();
    // Live symbols newly staged into a wanted container are not in its `members` yet.
    let symbols: BTreeMap<_, _> = snapshot
        .symbols
        .iter()
        .filter(|(_, sv)| wanted.contains(&sv.container_id))
        .map(|(sid, sv)| (sid.clone(), sv.clone()))
        .collect();
    Cow::Owned(Snapshot {
        snapshot_id: snapshot.snapshot_id.clone(),
        symbols,
        containers,
    })
}

/// Closure seeds of a validation: the containers of `to_check`, every container drifted from
/// the on-disk checkout (`sym_ver > 0`, or an empty new container), every build input,
/// any container named in `baseline_paths`, and every container of ANOTHER language
/// (materialized compile-time inputs).
fn validation_seeds(
    snapshot: &Snapshot,
    to_check: &BTreeSet<SymbolId>,
    baseline_paths: Option<&BTreeSet<String>>,
) -> BTreeSet<ContainerId> {
    let auxiliary: Vec<String> = AUXILIARY_FILES.iter().map(|f| (*f).to_owned()).collect();
    let mut seeds: BTreeSet<ContainerId> = to_check
        .iter()
        .filter_map(|sid| snapshot.symbols.get(sid))
        .map(|sv| sv.container_id.clone())
        .collect();
    seeds.extend(
        snapshot
            .symbols
            .values()
            .filter(|sv| sv.sym_ver > 0)
            .map(|sv| sv.container_id.clone()),
    );
    seeds.extend(
        snapshot
            .containers
            .iter()
            .filter(|(_, ctr)| {
                ctr.members.is_empty()
                    || ctr.language != LANGUAGE
                    || sace_engine::adapter::matches_validation_auxiliary_file(
                        &ctr.path_meta,
                        &auxiliary,
                    )
                    || baseline_paths
                        .is_some_and(|paths| paths.contains(&check::compiler_path(&ctr.path_meta)))
            })
            .map(|(cid, _)| cid.clone()),
    );
    let manifest_dirs = resolve::collect_manifest_dirs(snapshot, None);
    let seeded_pkgs: BTreeSet<String> = seeds
        .iter()
        .filter_map(|cid| snapshot.containers.get(cid))
        .filter(|ctr| ctr.language == LANGUAGE)
        .map(|ctr| resolve::rust_package_dir(&ctr.path_meta, &manifest_dirs))
        .collect();
    if !seeded_pkgs.is_empty() {
        seeds.extend(
            snapshot
                .containers
                .iter()
                .filter(|(_, ctr)| {
                    ctr.language == LANGUAGE
                        && seeded_pkgs
                            .contains(&resolve::rust_package_dir(&ctr.path_meta, &manifest_dirs))
                })
                .map(|(cid, _)| cid.clone()),
        );
    }
    seeds
}

/// The Rust source conventions (`pub` only is public, test attributes, `#[ignore]`).
fn conventions() -> &'static sace_adapter_stdio::conventions::Conventions {
    sace_adapter_stdio::conventions::for_language(LANGUAGE)
}

impl LanguageAdapter for RustAdapter {
    fn language(&self) -> &str {
        LANGUAGE
    }

    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }

    /// Rust items have no inferred cross-item contracts that change another symbol's face.
    fn compute_derived_writes(
        &self,
        _snapshot: &Snapshot,
        _writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }

    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        classify_compat(old, new)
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

    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        if snapshot.containers.len() > SLICE_THRESHOLD {
            // Direct reverse refs and structural children, in one linear scan.
            return snapshot
                .symbols
                .values()
                .filter(|sv| {
                    sv.alive
                        && (sv
                            .refs
                            .iter()
                            .any(|e| &e.to == target && e.kind != sace_model::EdgeKind::Unresolved)
                            || sv.parent_id.as_ref() == Some(target))
                })
                .map(|sv| sv.symbol_id.clone())
                .collect();
        }
        resolve::impacted(snapshot, target)
    }

    fn validation_auxiliary_files(&self) -> Vec<String> {
        AUXILIARY_FILES.iter().map(|f| (*f).to_owned()).collect()
    }

    fn known_validation_auxiliary_files(&self) -> Vec<String> {
        self.validation_auxiliary_files()
    }

    fn validation_referenced_paths(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> BTreeSet<String> {
        let sliced = slice_closure(snapshot, &validation_seeds(snapshot, to_check, None));
        let root = check::pick_root(&self.roots(), &sliced);
        let paths = includes::referenced_paths(&sliced, root.as_deref());
        release_spans();
        paths
    }

    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.validate_scoped_with_hints(overlay_snapshot, to_check, ValidationHints::default())
    }

    fn validate_scoped_with_hints(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
        hints: ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        let engine = match check::Engine::select(None) {
            Ok(engine) => engine,
            Err(message) => {
                return Err(vec![Diagnostic::not_run(
                    "__adapter__".into(),
                    1,
                    format!("validate_scoped failed closed: {message}"),
                    Some("fix SACE_RS_ENGINE"),
                )]);
            }
        };
        let baseline = hints.baseline_paths.map(|paths| check::BaselineScope {
            paths,
            include_test_targets: hints.include_test_targets,
        });
        let sliced = slice_closure(
            overlay_snapshot,
            &validation_seeds(
                overlay_snapshot,
                to_check,
                baseline.as_ref().map(|b| &b.paths),
            ),
        );
        let report = self.validate(
            &sliced,
            to_check,
            engine,
            check::ValidateHints {
                direct_packages_only: hints.direct_packages_only,
                advisory: hints.advisory,
            },
            baseline.as_ref(),
        );
        drop(sliced);
        release_spans();
        if report.diagnostics.is_empty() {
            Ok(())
        } else {
            Err(report.diagnostics)
        }
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let projected = project::project_container(snapshot, container_id);
        release_spans();
        projected
    }

    fn analyze_symbol(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        self.analyze_symbol_with_doc(overlay_snapshot, symbol)
            .map(|a| (a.refs, a.contract))
    }

    fn analyze_symbol_with_doc(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        if !symbol.alive {
            return Ok(SymbolAnalysis {
                refs: BTreeSet::new(),
                contract: symbol.contract.clone(),
                doc: None,
            });
        }
        if symbol.kind != "verbatim_file" {
            let multi = if symbol.parent_id.is_some() {
                extract::parse_impl_member(&symbol.body).err()
            } else {
                extract::parse_single_item(&symbol.body).err()
            };
            if let Some((line, message)) = multi
                && message.contains("must contain exactly one")
            {
                release_spans();
                return Err(format!("line {line}: {message}"));
            }
        }
        let seeds = BTreeSet::from([symbol.container_id.clone()]);
        let mut sliced = slice_closure(overlay_snapshot, &seeds);
        // The engine's probe overlay already carries `symbol`: only copy when it does not.
        if sliced.symbols.get(&symbol.symbol_id) != Some(symbol) {
            sliced
                .to_mut()
                .symbols
                .insert(symbol.symbol_id.clone(), symbol.clone());
        }
        let analyzed = self.analyze(&sliced, symbol);
        drop(sliced);
        release_spans();
        Ok(SymbolAnalysis {
            refs: analyzed.refs.into_iter().collect(),
            contract: analyzed.contract,
            doc: Some(analyzed.doc),
        })
    }

    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        let parsed = parse_symbol(body);
        release_spans();
        Ok(parsed)
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        self.import_repo_paths(repo_root, None)
    }

    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        let root = PathBuf::from(repo_root);
        self.note_root(&root);
        let snapshot = {
            let mut ast = self.ast();
            import::import_files_cached(&root, rel_paths, &mut ast)
        };
        release_spans();
        snapshot
    }

    fn parse_in_memory(&self, path: &str, content: &str) -> Result<Snapshot, InMemoryParseError> {
        let snapshot = import::parse_in_memory(path, content);
        release_spans();
        Ok(snapshot)
    }

    fn plan_move_containers(
        &self,
        snapshot: &Snapshot,
        moves: &[ContainerMoveRequest],
    ) -> Result<MovePlan, String> {
        let root = check::pick_root(&self.roots(), snapshot);
        let plan = move_containers::plan(snapshot, moves, root.as_deref());
        release_spans();
        plan
    }

    fn rename_symbol_body(
        &self,
        _language: &str,
        body: &str,
        old_name: &str,
        new_name: &str,
        is_definition: bool,
    ) -> Result<(String, usize), String> {
        let renamed = rename::rename_symbol_body(body, old_name, new_name, is_definition);
        release_spans();
        let renamed = renamed?;
        let roots = self.roots();
        let formatted =
            rename::format_renamed(body, &renamed.body, roots.last().map(PathBuf::as_path));
        Ok((formatted, renamed.replacements))
    }

    fn is_public(&self, symbol: &SymbolVersion) -> bool {
        conventions().is_public(symbol)
    }

    fn is_test(&self, symbol: &SymbolVersion) -> bool {
        conventions().is_test(symbol)
    }

    fn skipped_test_markers(&self, symbol: &SymbolVersion) -> usize {
        conventions().skipped_test_markers(symbol)
    }

    fn test_probe_markers(&self) -> Vec<String> {
        conventions().test_probe_markers()
    }
}

#[cfg(test)]
mod adapter_tests;

/// Parse one associated Rust `impl` member declaration (`create_symbol` with `parent_id`).
#[must_use]
pub fn parse_impl_member_symbol(body: &str) -> ParsedSymbol {
    let parsed = match extract::parse_impl_member(body) {
        Err((line, message)) => ParsedSymbol {
            ok: false,
            syntax_error: Some(SyntaxError { line, message }),
            ..ParsedSymbol::default()
        },
        Ok(item) => {
            let info = extract::impl_member_info(&item);
            let surface = extract::impl_member_surface(body, &item);
            let doc = info.as_ref().map(|(_, attrs)| extract::doc_of(attrs));
            ParsedSymbol {
                ok: true,
                kind: info.as_ref().map(|(i, _)| i.kind.to_owned()),
                namespace: info.as_ref().map(|(i, _)| i.namespace.to_owned()),
                display_name: info.as_ref().map(|(i, _)| i.name.clone()),
                visibility: info.as_ref().map(|(i, _)| i.visibility.clone()),
                contract: Some(Contract::new(LANGUAGE, surface)),
                doc,
                syntax_error: None,
            }
        }
    };
    release_spans();
    parsed
}

/// Normalize indentation of a newly created Rust `impl` member so `project_impl` (which prepends
/// 4 spaces before line 1) renders byte-cleanly and matches the importer's canonical body layout.
#[must_use]
pub fn normalize_impl_member_body(body: &str) -> String {
    fn literal_cont_lines(stream: proc_macro2::TokenStream, out: &mut BTreeSet<usize>) {
        for tt in stream {
            match tt {
                proc_macro2::TokenTree::Group(group) => {
                    literal_cont_lines(group.stream(), out);
                }
                proc_macro2::TokenTree::Literal(lit) => {
                    let start = lit.span().start().line;
                    let end = lit.span().end().line;
                    if end > start {
                        for line in (start + 1)..=end {
                            out.insert(line);
                        }
                    }
                }
                proc_macro2::TokenTree::Ident(_) | proc_macro2::TokenTree::Punct(_) => {}
            }
        }
    }
    let trimmed = body.trim_start_matches(['\r', '\n']).trim_end();
    if trimmed.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = trimmed.lines().collect();
    if lines.len() == 1 {
        return lines[0].trim_start().to_string();
    }
    let lead = |line: &str| line.len() - line.trim_start_matches([' ', '\t']).len();
    let first_indent = lead(lines[0]);
    if first_indent > 0 {
        let mut out = String::with_capacity(trimmed.len());
        out.push_str(&lines[0][first_indent..]);
        for line in &lines[1..] {
            out.push('\n');
            out.push_str(line);
        }
        return out;
    }
    let min_cont_indent = lines[1..]
        .iter()
        .filter(|line| !line.trim().is_empty())
        .map(|line| lead(line))
        .min()
        .unwrap_or(0);
    let cont_tab = lines[1..]
        .iter()
        .filter(|line| !line.trim().is_empty())
        .all(|line| line.starts_with('\t'));
    if min_cont_indent >= 4 || cont_tab {
        return trimmed.to_string();
    }
    let mut literal_lines = BTreeSet::new();
    if let Ok(stream) = trimmed.parse::<proc_macro2::TokenStream>() {
        literal_cont_lines(stream, &mut literal_lines);
    }
    release_spans();
    let mut out = String::with_capacity(trimmed.len() + lines.len() * 4);
    out.push_str(lines[0]);
    for (idx, line) in lines[1..].iter().enumerate() {
        let line_no = idx + 2;
        out.push('\n');
        if !line.trim().is_empty() && !literal_lines.contains(&line_no) {
            out.push_str("    ");
        }
        out.push_str(line);
    }
    out
}

/// Map a Rust path stem or display name to the importer's deterministic `[A-Za-z0-9_]` slug.
#[must_use]
pub fn sanitize_slug(s: &str) -> String {
    extract::sanitize(s)
}

pub mod imports;

impl RustAdapter {
    fn import_repo_paths(
        &self,
        repo_root: &str,
        paths: Option<&[String]>,
    ) -> Result<Snapshot, String> {
        let root = PathBuf::from(repo_root);
        self.note_root(&root);
        let snapshot = {
            let mut ast = self.ast();
            import::import_repo_cached(&root, paths, &mut ast)
        };
        release_spans();
        snapshot
    }
}

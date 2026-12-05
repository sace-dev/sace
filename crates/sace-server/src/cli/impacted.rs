//! `sace impacted-tests`: the tests SACE's symbol graph says a change can reach, per `sace.toml`
//! suite (or, without declared suites, per suite zero-config discovery finds), as ready-to-run
//! narrowed commands (`--run` runs them).
//!
//! The graph is cached per checkout in `.sace/impact.db`, guarded by the advisory lock
//! `.sace/impact.lock` (concurrent runs in one checkout take turns):
//! - ref `base` is the import of the merge base of `HEAD` and `--base` (materialized with Git
//!   plumbing into a scratch directory, never a worktree), rebuilt only when that merge base
//!   moves or the adapter changes;
//! - ref `wt` is `base` plus the working tree's changed files ([`sace_git::sync_from_git`] from the
//!   merge base to the working tree). It is re-synced only when a changed file's content hash
//!   differs from the last run, so an unchanged rerun never starts an adapter.
//!
//! The symbols that sync rewrote seed [`sace_sgp::runner_impact::find_impacted_tests_for_suites`]
//! and the runner port narrows each suite (`cargo nextest run -p <pkg> -E 'test(..)'`). Whatever
//! the graph cannot vouch for fails closed: a changed global input, a changed file no adapter
//! imported, a file the suite's sources mention by path, or a fallback walk runs the suite's FULL
//! command (for Cargo suites: the reverse-dependency closure of the touched crates when every
//! touched file is a crate's Rust source). When the walk falls back, a Cargo suite none of whose
//! own files changed still runs in full if a local path dependency of its workspace changed.

mod cache;
mod report;
mod select;

use self::cache::{CACHE_DIR, Graph};
use self::report::{Report, run_selection};
use self::select::{Context, Selection, program_dirs};
use super::{Result, options::Options};
use crate::repo_layout::RepoLayout;
use sace_engine::{CompatClass, LanguageAdapter, SoundnessMode};
use sace_model::{
    ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId, SymbolVersion,
};
use sace_sgp::repo_config::ResolvedSuite;
use sace_sgp::runner_impact::{
    discover_test_suites, find_impacted_tests_for_suites, is_fallback_path,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

/// `sace impacted-tests [path] [--base <ref>] [--suite <name>] [--json] [--run] [--rebuild]`.
pub(super) async fn entry(args: Vec<String>) -> ExitCode {
    match tokio::task::spawn_blocking(move || run(&args)).await {
        Ok(Ok(code)) => code,
        Ok(Err(error)) => {
            eprintln!("sace impacted-tests: {error}");
            ExitCode::FAILURE
        }
        Err(error) => {
            eprintln!("sace impacted-tests: {error}");
            ExitCode::FAILURE
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "the CLI reports its own wall-clock latency to humans; nothing replays it"
)]
fn now() -> Instant {
    Instant::now()
}

fn run(args: &[String]) -> Result<ExitCode> {
    let options = Options::parse(args, &["json", "run", "rebuild"], &["base", "suite"], 1)?;
    let started = now();
    let start = options
        .positional
        .first()
        .map_or_else(std::env::current_dir, |path| Ok(PathBuf::from(*path)))?;
    let root = PathBuf::from(git(&start, &["rev-parse", "--show-toplevel"])?);
    let base = options
        .value("base")
        .map_or_else(|| default_base(&root), str::to_owned);
    if base.starts_with('-') {
        return Err(format!("invalid --base `{base}`").into());
    }
    let merge_base = git(&root, &["merge-base", &base, "HEAD"])?;
    let diff = sace_git::git_changed_files(&root, &merge_base, None)?;
    let changed: BTreeSet<String> = diff
        .added
        .iter()
        .chain(&diff.modified)
        .chain(&diff.deleted)
        .filter(|path| !path.starts_with(&format!("{CACHE_DIR}/")))
        .cloned()
        .collect();
    let suites = load_suites(&root, options.value("suite"))?;
    let mut phases = vec![("git", started.elapsed())];
    let global = changed
        .iter()
        .find(|path| is_fallback_path(path))
        .map(|path| format!("`{path}` is a global test input"));
    let graph = if global.is_some() || changed.is_empty() {
        None
    } else {
        Some(
            Graph::load(&root, &merge_base, &diff, options.flag("rebuild"))
                .map_err(|e| e.to_string()),
        )
    };
    let resolved: Vec<ResolvedSuite> = suites.iter().map(|(_, suite)| suite.clone()).collect();
    phases.push(("graph", started.elapsed()));
    let plan = match &graph {
        Some(Ok(graph)) => Some(
            find_impacted_tests_for_suites(
                &graph.store,
                &Conventions,
                &graph.snapshot_id,
                &graph.seeds,
                &graph.seed_containers,
                &resolved,
                Some(&root),
            )
            .map_err(|e| e.to_string())?,
        ),
        _ => None,
    };
    let context = Context {
        root: &root,
        changed: &changed,
        global: global.as_deref(),
        programs: suites
            .iter()
            .flat_map(|(_, suite)| program_dirs(suite))
            .collect(),
        graph: graph.as_ref(),
        plan: plan.as_ref(),
    };
    phases.push(("impact", started.elapsed()));
    let selections: Vec<Selection> = suites
        .iter()
        .filter_map(|(name, suite)| context.select(name, suite).transpose())
        .collect::<Result<_>>()?;
    phases.push(("select", started.elapsed()));
    let report = Report {
        base: &base,
        merge_base: &merge_base,
        changed: &changed,
        graph: graph.as_ref(),
        plan: plan.as_ref(),
        selections: &selections,
        elapsed: started.elapsed(),
        phases: &phases,
    };
    if options.flag("json") {
        println!("{}", serde_json::to_string_pretty(&report.json()?)?);
    } else {
        print!("{}", report.text()?);
    }
    if !options.flag("run") {
        return Ok(ExitCode::SUCCESS);
    }
    // Release the cache lock: the test runs below may be long and never read the cache.
    drop(graph);
    for selection in &selections {
        let code = run_selection(&root, selection)?;
        if code != 0 {
            return Ok(ExitCode::from(u8::try_from(code).unwrap_or(1).max(1)));
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `origin/main` when it exists, else `HEAD` (only the working tree's own changes).
fn default_base(root: &Path) -> String {
    if git(
        root,
        &["rev-parse", "--verify", "--quiet", "origin/main^{commit}"],
    )
    .is_ok()
    {
        "origin/main".to_owned()
    } else {
        "HEAD".to_owned()
    }
}

/// The suites to report: every `sace.toml` `[tests.*]` suite (or only `only`), or, without
/// declared suites, every suite [`discover_test_suites`] finds in the checkout (a Cargo
/// workspace, a Vitest/Jest/Bun/Deno package, pytest, Go, `PHPUnit`, Gradle, Swift, ...).
fn load_suites(root: &Path, only: Option<&str>) -> Result<Vec<(String, ResolvedSuite)>> {
    let layout = RepoLayout::for_import(root)?;
    let mut suites = Vec::new();
    if let Some(config) = layout.config().filter(|config| !config.tests.is_empty()) {
        for name in config.tests.keys() {
            if only.is_some_and(|only| only != name) {
                continue;
            }
            match config.resolve_suite(name, None) {
                Ok(suite) => suites.push((name.clone(), suite)),
                Err(error) => eprintln!("sace impacted-tests: skipping suite `{name}`: {error}"),
            }
        }
    } else {
        suites.extend(
            discover_test_suites(root, None)
                .into_iter()
                .filter(|suite| only.is_none_or(|only| only == suite.name))
                .map(|suite| (suite.name.clone(), suite)),
        );
    }
    if suites.is_empty() {
        return Err(match only {
            Some(only) => format!("no test suite `{only}` (see sace.toml [tests.*])"),
            None => "no test suites: declare [tests.<name>] in sace.toml (no test runner was \
                     detected in the checkout)"
                .to_owned(),
        }
        .into());
    }
    Ok(suites)
}

/// Run `git args` in `dir`; its trimmed stdout.
fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = sace_host::command("git")
        .current_dir(sace_host::plain_path(dir))
        .args(args)
        .output()?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into())
    }
}

/// Test-identity conventions of the cached graph's languages, answered without a running
/// sidecar ([`sace_adapter_stdio::conventions`]): a cache hit plans without starting one.
struct Conventions;

const PROBE_LANGUAGES: [&str; 4] = ["rust", "typescript", "python", "quint"];

impl LanguageAdapter for Conventions {
    fn language(&self) -> &'static str {
        "polyglot"
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::DynamicPartial
    }
    fn compute_derived_writes(
        &self,
        _: &Snapshot,
        _: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }
    fn classify_compat(&self, _: &Contract, _: &Contract) -> CompatClass {
        CompatClass::Unknown
    }
    fn impacted(&self, _: &Snapshot, _: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }
    fn validate_scoped(
        &self,
        _: &Snapshot,
        _: &BTreeSet<SymbolId>,
    ) -> std::result::Result<(), Vec<Diagnostic>> {
        Ok(())
    }
    fn project_container(
        &self,
        _: &Snapshot,
        _: &ContainerId,
    ) -> std::result::Result<ProjectedContainer, String> {
        Err("the impact cache never projects".into())
    }
    fn is_public(&self, symbol: &SymbolVersion) -> bool {
        sace_adapter_stdio::conventions::for_language(&symbol.language).is_public(symbol)
    }
    fn is_test(&self, symbol: &SymbolVersion) -> bool {
        sace_adapter_stdio::conventions::for_language(&symbol.language).is_test(symbol)
    }
    fn skipped_test_markers(&self, symbol: &SymbolVersion) -> usize {
        sace_adapter_stdio::conventions::for_language(&symbol.language).skipped_test_markers(symbol)
    }
    fn test_probe_markers(&self) -> Vec<String> {
        PROBE_LANGUAGES
            .iter()
            .flat_map(|language| {
                sace_adapter_stdio::conventions::for_language(language).test_probe_markers()
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod manifest_adapter_regression;

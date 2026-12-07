//! Runner-owned test discovery and impact reporting.

pub use crate::runner_port::{discover_test_suites, suite_program_available};
use sace_adapter_rs::cargo_layout::is_proc_macro_body;
use sace_engine::impact::{self, ImpactPolicy};
use sace_engine::{LanguageAdapter, ObjectStore, StoreError, TxHandle};
use sace_model::{ContainerId, SymbolId, SymbolVersion};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

mod classify;

#[cfg(test)]
mod tests;

pub(crate) use classify::is_js_test_path;
pub use classify::{classify_test, classify_test_with};
use classify::{is_test_path, js_test_name, swift_filter_regex};
#[cfg(test)]
pub(crate) use tests::SidecarConventions;

/// One test symbol reverse-reachable from the seeds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactedTest {
    pub symbol_id: SymbolId,
    pub name: String,
    pub kind: String,
    pub language: String,
    pub container_id: ContainerId,
    pub path: String,
    /// `cargo`, `pytest`, `node`, `phpunit`, `go`, `quint` or `swift`.
    pub runner: String,
    /// Test names selecting this symbol's tests in `runner` (Rust test-module symbols carry one
    /// name per `#[test]` function in their body).
    pub filters: Vec<String>,
    /// Reverse-edge hops from the nearest seed (0 = the seed itself is a test).
    pub depth: usize,
}

/// Result of [`find_impacted_tests`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ImpactTestPlan {
    /// Reachable tests, sorted by `(path, name, symbol_id)`.
    pub tests: Vec<ImpactedTest>,
    pub visited_symbols: usize,
    /// `true`: selection is not provably sound, run the FULL suite (see `fallback_reason`).
    pub fallback_to_full: bool,
    pub fallback_reason: Option<String>,
    /// Runner (`cargo` / `pytest` / `node` / `phpunit` / `go` / `quint`) -> arguments to APPEND to
    /// that runner's command to run exactly the impacted tests (`cargo`: `-- name...` substring
    /// filters; `pytest`: `-k "a or b"`; `node`: `--test-name-pattern`; `phpunit`: `--filter`;
    /// `go`: `-run ^(TestA|TestB)$`; `quint`: `--match ^(runA|runB)$`; `swift`: `--filter Suite[./]method`). Quint also gets one
    /// `quint:<path>` entry per impacted module holding the whole `quint test` invocation
    /// (`test <path> --match ^(..)$`, see [`quint_file_filters`]).
    pub suggested_filters: BTreeMap<String, Vec<String>>,
}

/// Whether the runner conventions recognize a symbol as a test for edit policy.
pub fn is_test(symbol: &SymbolVersion, path: &str) -> bool {
    classify_test(symbol, path).is_some()
}

/// Whether editing the file at `path` can change what ANY test observes (manifest, build
/// script, test configuration).
pub fn is_fallback_path(path: &str) -> bool {
    crate::runner_port::is_global_input(path)
}

/// Ready-to-append runner arguments for `names` (see [`ImpactTestPlan::suggested_filters`]).
pub fn runner_filter_args(runner: &str, names: &BTreeSet<String>) -> Vec<String> {
    let alternation = || {
        names
            .iter()
            .map(|n| regex_escape(n))
            .collect::<Vec<_>>()
            .join("|")
    };
    match runner {
        "cargo" => std::iter::once("--".to_string())
            .chain(names.iter().cloned())
            .collect(),
        "pytest" => vec![
            "-k".to_string(),
            names.iter().cloned().collect::<Vec<_>>().join(" or "),
        ],
        "node" => vec!["--test-name-pattern".to_string(), alternation()],
        "phpunit" => vec!["--filter".to_string(), alternation()],
        // Anchored, so `TestA` never also selects `TestAB` (`go test` matches substrings).
        "go" => vec!["-run".to_string(), format!("^({})$", alternation())],
        // `cargo nextest run -E`: the whole test name, top-level or module-nested (`a::b::name`),
        // never a `name_suffix` lookalike.
        "nextest" => vec![
            "-E".to_string(),
            format!("test(/^(.*::)?({})$/)", alternation()),
        ],
        // `quint test --match` is an unanchored JS regex: anchor it.
        "quint" => vec!["--match".to_string(), format!("^({})$", alternation())],
        // `swift test --filter` matches `<Target>.<Suite>/<method>` (XCTest) and
        // `<Module>.<Suite>/<method>()` (Swift Testing): `Suite.method` becomes `Suite[./]method`.
        "swift" => vec![
            "--filter".to_string(),
            names
                .iter()
                .map(|n| swift_filter_regex(n))
                .collect::<Vec<_>>()
                .join("|"),
        ],
        _ => Vec::new(),
    }
}

/// Per-file `quint test` invocations of the impacted Quint `run` tests in `tests`: key
/// `quint:<path>` -> `["test", <path>, "--match", "^(run_a|run_b)$"]`. `quint test` takes ONE
/// input file, so (unlike the plain `quint` entry of [`ImpactTestPlan::suggested_filters`],
/// which only carries `--match`) each impacted `.qnt` module gets its own command.
pub fn quint_file_filters(tests: &[ImpactedTest]) -> BTreeMap<String, Vec<String>> {
    let mut by_file: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for t in tests.iter().filter(|t| t.runner == "quint") {
        by_file
            .entry(t.path.as_str())
            .or_default()
            .extend(t.filters.iter().cloned());
    }
    by_file
        .into_iter()
        .filter(|(_, names)| !names.is_empty())
        .map(|(path, names)| {
            let mut args = vec!["test".to_string(), path.to_string()];
            args.extend(runner_filter_args("quint", &names));
            (format!("quint:{path}"), args)
        })
        .collect()
}

pub(crate) fn regex_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if "\\.^$|?*+()[]{}/".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// The self type and trait names of a Rust `impl` symbol (`impl_Trait_for_Type` / `impl_Type`).
pub(crate) fn impl_type_names(display_name: &str) -> Vec<&str> {
    let Some(rest) = display_name.strip_prefix("impl_") else {
        return Vec::new();
    };
    match rest.split_once("_for_") {
        Some((tr, ty)) => vec![tr.strip_prefix("not_").unwrap_or(tr), ty],
        None => vec![rest],
    }
}

/// Suite path ownership, including the invocation working directory.
#[derive(Debug, Clone, Default)]
pub(crate) struct SuiteScope {
    pub cwd: String,
    pub matches: Vec<String>,
    pub(crate) allow_opaque: bool,
}

impl SuiteScope {
    pub(crate) fn contains(&self, path: &str) -> bool {
        (self.cwd.is_empty()
            || self.cwd == "."
            || path
                .strip_prefix(&self.cwd)
                .is_some_and(|p| p.starts_with('/')))
            && (self.matches.is_empty()
                || self.matches.iter().any(|glob| {
                    sace_adapter_text::pattern::Pattern::parse(glob)
                        .is_ok_and(|pattern| pattern.matches(path))
                }))
    }
}

/// Runner conventions over `scopes`, with the adapter's test syntax and probe markers.
struct SuitePolicy<'a> {
    scopes: &'a [SuiteScope],
    adapter: &'a dyn LanguageAdapter,
}

impl SuitePolicy<'_> {
    /// Whether a suite's `match` globs make `path` a configured test file. Rust sources never
    /// are: a Rust test is exactly a test-attributed function ([`classify_test_with`]), so a
    /// suite glob over `crates/**/*.rs` adds no opaque tests and keeps library code library code.
    fn suite_file(&self, path: &str) -> bool {
        !crate::runner_port::has_ext(path, &["rs"])
            && self
                .scopes
                .iter()
                .any(|scope| !scope.matches.is_empty() && scope.contains(path))
    }
}

impl ImpactPolicy for SuitePolicy<'_> {
    fn test_names(&self, sv: &SymbolVersion, path: &str) -> Option<Vec<String>> {
        if !sv.alive {
            return None;
        }
        if let Some((_, names)) = classify_test_with(Some(self.adapter), sv, path) {
            return Some(names);
        }
        if self.suite_file(path) {
            // Configured test files can contain dynamic or adapter-opaque tests. An empty list
            // requires the runner to fall back unless it can select the entire file.
            if crate::runner_port::has_ext(path, &["py"])
                && (sv.display_name.starts_with("test") || sv.display_name.starts_with("Test"))
            {
                return Some(vec![sv.display_name.clone()]);
            }
            if crate::runner_port::is_js_source(path)
                && let Some(names) = js_test_name(&sv.body)
            {
                return Some(names.into_iter().collect());
            }
            if self
                .scopes
                .iter()
                .any(|scope| scope.allow_opaque && scope.contains(path))
            {
                return Some(Vec::new());
            }
        }
        None
    }

    fn opaque_expansion(&self, sv: &SymbolVersion, is_test: bool) -> bool {
        sv.kind == "macro" || is_proc_macro_body(&sv.body) || (sv.kind == "macro_call" && !is_test)
    }

    fn global_input(&self, path: &str) -> bool {
        is_fallback_path(path)
    }

    fn test_path(&self, path: &str) -> bool {
        is_test_path(path) || self.suite_file(path)
    }

    fn probe_markers(&self) -> Vec<String> {
        self.adapter.test_probe_markers()
    }

    fn structural_types<'a>(&self, symbol: &'a SymbolVersion) -> Vec<&'a str> {
        if symbol.kind == "impl" {
            impl_type_names(&symbol.display_name)
        } else {
            Vec::new()
        }
    }

    /// Crate-visible Rust items (`pub`), plus every `impl`: a trait impl adds methods to a type
    /// whatever its own visibility says. The scope is the item's file: the cross-crate check
    /// groups files by the Cargo package (and target) the graph's manifests assign them to.
    fn external_scope<'a>(&self, sv: &SymbolVersion, path: &'a str) -> Option<&'a str> {
        (sv.alive
            && (self.adapter.is_public(sv) || sv.kind == "impl")
            && (sv.language == "rust" || crate::runner_port::has_ext(path, &["rs"])))
        .then_some(path)
    }

    fn external_gap(
        &self,
        store: &dyn ObjectStore,
        snapshot: &str,
        scopes: &BTreeMap<String, Vec<SymbolVersion>>,
        visited: &BTreeSet<SymbolId>,
    ) -> Result<Option<String>, StoreError> {
        crate::rust_cross_crate::cross_crate_gap(store, snapshot, scopes, visited)
    }
    fn unresolved_edge_compatible(
        &self,
        source_language: &str,
        unresolved_to: &str,
        target_languages: &BTreeSet<String>,
    ) -> bool {
        fn family(lang: &str) -> &str {
            match lang {
                "typescript" | "javascript" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs"
                | "mts" | "cts" | "sfc" | "vue" | "svelte" | "astro" => "js",
                "c" | "cpp" | "cc" | "cxx" | "objc" | "objcpp" => "c",
                other => other,
            }
        }
        fn is_non_code(lang: &str) -> bool {
            matches!(
                lang,
                "markdown" | "html" | "css" | "hcl" | "config" | "text" | "toml" | "yaml" | "json"
            )
        }
        let non_code_prefix = sace_engine::graph_audit::is_marker_key(unresolved_to)
            || [
                "md-broken:",
                "md-broken-link:",
                "md-off-snapshot:",
                "md-offsnapshot-link:",
                "hcl-unresolved:",
                "html-",
                "blade-",
                "ng-",
            ]
            .iter()
            .any(|prefix| unresolved_to.starts_with(prefix));
        if non_code_prefix {
            return false;
        }
        let source_family = family(source_language);
        if is_non_code(source_family) {
            return target_languages.contains(source_language);
        }
        target_languages.iter().any(|target| {
            let target_family = family(target);
            !is_non_code(target_family) && target_family == source_family
        })
    }
}

fn report(plan: impact::ImpactTestPlan, allow_file_selection: bool) -> ImpactTestPlan {
    let mut result = ImpactTestPlan {
        visited_symbols: plan.visited_symbols,
        fallback_to_full: plan.fallback_to_full,
        fallback_reason: plan.fallback_reason,
        tests: plan
            .tests
            .into_iter()
            .map(|t| ImpactedTest {
                runner: String::new(),
                symbol_id: t.symbol_id,
                name: t.name,
                kind: t.kind,
                language: t.language,
                container_id: t.container_id,
                path: t.path,
                filters: t.test_names,
                depth: t.depth,
            })
            .collect(),
        suggested_filters: BTreeMap::new(),
    };
    for t in &mut result.tests {
        t.runner = crate::runner_port::default_owner(&t.path, &t.language).to_owned();
    }
    if !allow_file_selection
        && !result.fallback_to_full
        && let Some(test) = result.tests.iter().find(|t| t.filters.is_empty())
    {
        result.fallback_to_full = true;
        result.fallback_reason = Some(format!(
            "cannot derive a `{}` filter for test `{}` in `{}`",
            test.runner, test.name, test.path
        ));
    }
    let mut by_runner: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for t in result.tests.iter().filter(|test| !test.filters.is_empty()) {
        by_runner
            .entry(t.runner.clone())
            .or_default()
            .extend(t.filters.iter().cloned());
    }
    result.suggested_filters = by_runner
        .iter()
        .map(|(runner, names)| (runner.clone(), runner_filter_args(runner, names)))
        .collect();
    result
        .suggested_filters
        .extend(quint_file_filters(&result.tests));
    result
}

pub(crate) fn find_impacted_tests(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    snapshot: &str,
    symbols: &BTreeSet<SymbolId>,
    containers: &BTreeSet<ContainerId>,
) -> Result<ImpactTestPlan, StoreError> {
    find_with_suites(store, adapter, snapshot, symbols, containers, &[])
}

pub(crate) fn find_with_suites(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    snapshot: &str,
    symbols: &BTreeSet<SymbolId>,
    containers: &BTreeSet<ContainerId>,
    scopes: &[SuiteScope],
) -> Result<ImpactTestPlan, StoreError> {
    let policy = SuitePolicy { scopes, adapter };
    impact::find_impacted_tests(store, snapshot, symbols, containers, &policy)
        .map(|plan| report(plan, false))
}

/// Impacted tests of committed `snapshot` (seeded by `symbols` and the members of
/// `containers`) under the runner and `match` scopes of `suites`, rooted at the checkout `root`.
pub fn find_impacted_tests_for_suites(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    snapshot: &str,
    symbols: &BTreeSet<SymbolId>,
    containers: &BTreeSet<ContainerId>,
    suites: &[crate::repo_config::ResolvedSuite],
    root: Option<&std::path::Path>,
) -> Result<ImpactTestPlan, StoreError> {
    let scopes: Vec<_> = suites
        .iter()
        .map(|suite| crate::runner_port::suite_scope(suite, root))
        .collect();
    find_with_suites(store, adapter, snapshot, symbols, containers, &scopes)
}

/// Whether suite `suite` covers repo-relative `path`: inside its `cwd` and, when it declares
/// `match` globs, matched by one of them.
pub fn suite_covers(
    suite: &crate::repo_config::ResolvedSuite,
    path: &str,
    root: Option<&std::path::Path>,
) -> bool {
    crate::runner_port::suite_scope(suite, root).contains(path)
}

pub(crate) fn find_impacted_tests_in_tx(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    symbols: &BTreeSet<SymbolId>,
    scopes: &[SuiteScope],
) -> Result<ImpactTestPlan, StoreError> {
    let policy = SuitePolicy { scopes, adapter };
    impact::find_impacted_tests_in_tx(store, tx, symbols, &policy)
        .map(|plan| report(plan, !scopes.is_empty()))
}

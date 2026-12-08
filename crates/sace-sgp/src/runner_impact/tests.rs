//! Unit tests for runner-owned test discovery and impact reporting.

use super::*;
use sace_engine::LanguageAdapter;
use sace_model::{ContainerId, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// Test stand-in for a polyglot router of sidecar languages: each symbol answers with its
/// language's [`sace_adapter_stdio::conventions`], and the probe is their union.
pub(crate) struct SidecarConventions;

impl LanguageAdapter for SidecarConventions {
    fn language(&self) -> &'static str {
        "polyglot"
    }
    fn soundness_mode(&self) -> sace_engine::SoundnessMode {
        sace_engine::SoundnessMode::DynamicPartial
    }
    fn compute_derived_writes(
        &self,
        _: &Snapshot,
        _: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }
    fn classify_compat(&self, _: &Contract, _: &Contract) -> sace_engine::CompatClass {
        sace_engine::CompatClass::Unknown
    }
    fn impacted(&self, _: &Snapshot, _: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }
    fn validate_scoped(
        &self,
        _: &Snapshot,
        _: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<sace_model::Diagnostic>> {
        Ok(())
    }
    fn project_container(
        &self,
        _: &Snapshot,
        _: &ContainerId,
    ) -> Result<sace_model::ProjectedContainer, String> {
        Err("not projected".into())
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
        [
            "rust",
            "typescript",
            "python",
            "go",
            "php",
            "swift",
            "java",
            "quint",
        ]
        .iter()
        .flat_map(|language| {
            sace_adapter_stdio::conventions::for_language(language).test_probe_markers()
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
    }
}

use sace_engine::MemoryStore;
use sace_engine::impact::MAX_IMPACT_VISITED;
use sace_model::{Container, Contract, DependencyEdge, EdgeKind, Snapshot};

#[test]
fn suite_globs_include_custom_javascript_files_and_pytest_tests_py() {
    let root = sym(
        "root",
        "src",
        "python",
        "function",
        "load",
        "def load(): pass",
        &[],
    );
    let python = sym(
        "py",
        "pyfile",
        "python",
        "function",
        "test_load",
        "def test_load(): load()",
        &["root"],
    );
    let js = sym(
        "custom",
        "jsfile",
        "typescript",
        "expression",
        "registration",
        "test('loads metadata', load)",
        &["root"],
    );
    let snap = snapshot(
        &[
            ("src", "python", "src/load.py"),
            ("pyfile", "python", "backend/tests.py"),
            ("jsfile", "typescript", "frontend/qa/load.ts"),
        ],
        vec![root, python, js],
    );
    let (store, head) = MemoryStore::init_with_root(snap, "main");
    let snap = store.get_commit(&head).unwrap().snapshot_id;
    let scope = SuiteScope {
        cwd: "frontend".into(),
        matches: vec!["frontend/qa/**/*.ts".into()],
        allow_opaque: true,
    };
    let plan = find_with_suites(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["root"]),
        &BTreeSet::new(),
        &[scope],
    )
    .unwrap();
    assert!(!plan.fallback_to_full, "{plan:?}");
    assert_eq!(
        plan.tests
            .iter()
            .map(|t| (t.path.as_str(), t.filters[0].as_str()))
            .collect::<Vec<_>>(),
        [
            ("backend/tests.py", "test_load"),
            ("frontend/qa/load.ts", "loads metadata")
        ]
    );
}

#[test]
fn opaque_suite_helpers_still_check_unresolved_callers() {
    let helper = sym(
        "helper",
        "a",
        "typescript",
        "function",
        "makeUser",
        "function makeUser() {}",
        &[],
    );
    let reachable = sym(
        "known",
        "a",
        "typescript",
        "test",
        "known",
        "test('known', makeUser)",
        &["helper"],
    );
    let mut hidden = sym(
        "hidden",
        "b",
        "typescript",
        "test",
        "hidden",
        "test('hidden', makeUser)",
        &[],
    );
    hidden.refs.insert(DependencyEdge {
        to: "makeUser".into(),
        kind: EdgeKind::Unresolved,
    });
    let (store, snap) = store_of(snapshot(
        &[
            ("a", "typescript", "qa/a.test.ts"),
            ("b", "typescript", "qa/b.test.ts"),
        ],
        vec![helper, reachable, hidden],
    ));
    let scope = SuiteScope {
        cwd: "qa".into(),
        matches: vec!["qa/**/*.ts".into()],
        allow_opaque: true,
    };
    let plan = find_with_suites(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["helper"]),
        &BTreeSet::new(),
        &[scope],
    )
    .unwrap();
    assert!(
        plan.fallback_reason
            .as_deref()
            .is_some_and(|why| why.contains("unresolved") && why.contains("makeUser")),
        "{plan:?}"
    );
}

#[test]
fn runner_discovery_recognizes_bare_and_underscore_names_and_root_gradle_tests() {
    let js = sym(
        "test",
        "c",
        "typescript",
        "expression",
        "call",
        "test('runs', f)",
        &[],
    );
    for file in ["qa/router_spec.ts", "qa/test.js", "qa/spec.js", "test.ts"] {
        assert!(classify_test(&js, file).is_some(), "{file}");
    }
    let java = sym(
        "jvm",
        "j",
        "java",
        "class",
        "SmokeTest",
        "class SmokeTest {}",
        &[],
    );
    assert_eq!(
        classify_test(&java, "src/test/java/SmokeTest.java")
            .unwrap()
            .0,
        "gradle"
    );
}

#[test]
fn policy_callback_protects_runner_tests_and_allows_production_test_prefixed_names() {
    use sace_engine::CommitEngine;
    use sace_model::{CallerPolicyScope, RepoPolicy};
    let policy = RepoPolicy {
        deny_test_weakening: true,
        ..RepoPolicy::default()
    };
    for (attribute, name, denied) in [
        ("#[rstest]\n", "case", true),
        ("#[test_case(1)]\n", "case", true),
        ("#[wasm_bindgen_test]\n", "case", true),
        ("#[quickcheck]\n", "case", true),
        ("", "testConnection", false),
    ] {
        let body = format!("{attribute}fn {name}() {{ assert!(true); }}");
        let before = sym("sym", "lib", "rust", "function", name, &body, &[]);
        let (mut store, snap) = store_of(snapshot(
            &[("lib", "rust", "src/lib.rs")],
            vec![before.clone()],
        ));
        let mut engine = CommitEngine::new(1);
        let tx_id = engine.begin_tx(&mut store, "agent", "main").unwrap();
        let tx = engine.active_tx(tx_id).unwrap();
        let mut after = before;
        after.body = if denied {
            format!("#[ignore]\n{body}")
        } else {
            format!("fn {name}() {{}}")
        };
        // `#[ignore]` is the Rust adapter's test-disabling marker; runner conventions
        // (`is_test`) recognize the test attributes.
        let result = CommitEngine::check_commit_policy_with_adapter(
            &store,
            tx,
            &snap,
            &BTreeMap::from([("sym".into(), after)]),
            &policy,
            &CallerPolicyScope::unrestricted_admin(),
            is_test,
            Some(&SidecarConventions),
        );
        assert_eq!(
            matches!(result, Err(sace_engine::CommitError::PolicyDenied(_))),
            denied,
            "{attribute}: {result:?}"
        );
    }
}

fn sym(
    id: &str,
    ctr: &str,
    lang: &str,
    kind: &str,
    name: &str,
    body: &str,
    calls: &[&str],
) -> SymbolVersion {
    SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: lang.into(),
        kind: kind.into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: ctr.into(),
        parent_id: None,
        visibility: "pub".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new(lang, name),
        refs: calls
            .iter()
            .map(|t| DependencyEdge {
                to: (*t).to_string(),
                kind: EdgeKind::Calls,
            })
            .collect(),
        order_rank: 0,
        body_hash: String::new(),
        version_hash: format!("v_{id}"),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    }
}

fn snapshot(ctrs: &[(&str, &str, &str)], syms: Vec<SymbolVersion>) -> Snapshot {
    let mut snap = Snapshot::default();
    for (cid, lang, path) in ctrs {
        let mut c = Container::new(*cid, *lang, "module", *path, false);
        c.members = syms
            .iter()
            .filter(|s| s.container_id == *cid)
            .map(|s| s.symbol_id.clone())
            .collect();
        c.rehash();
        snap.containers.insert((*cid).to_string(), c);
    }
    for s in syms {
        snap.symbols.insert(s.symbol_id.clone(), s);
    }
    snap.compute_id();
    snap
}

fn store_of(snap: Snapshot) -> (MemoryStore, String) {
    let id = snap.snapshot_id.clone();
    (MemoryStore::init_with_root(snap, "main").0, id)
}

fn ids(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

fn test_ids(plan: &ImpactTestPlan) -> Vec<&str> {
    plan.tests.iter().map(|t| t.symbol_id.as_str()).collect()
}

/// Two independent Rust modules + a 3-cycle (`a1 -> a2 -> a3 -> a1`) under `math_a`.
fn rust_fixture() -> Snapshot {
    snapshot(
        &[
            ("c_ma", "rust", "src/math_a.rs"),
            ("c_mb", "rust", "src/math_b.rs"),
            ("c_ta", "rust", "tests/test_a.rs"),
            ("c_tb", "rust", "tests/test_b.rs"),
            ("c_mac", "rust", "src/macros.rs"),
        ],
        vec![
            sym(
                "add_a",
                "c_ma",
                "rust",
                "function",
                "add_a",
                "pub fn add_a() {}",
                &[],
            ),
            sym(
                "a1",
                "c_ma",
                "rust",
                "function",
                "a1",
                "fn a1() {}",
                &["add_a", "a3"],
            ),
            sym(
                "a2",
                "c_ma",
                "rust",
                "function",
                "a2",
                "fn a2() {}",
                &["a1"],
            ),
            sym(
                "a3",
                "c_ma",
                "rust",
                "function",
                "a3",
                "fn a3() {}",
                &["a2"],
            ),
            sym(
                "mod_ta",
                "c_ma",
                "rust",
                "mod",
                "tests",
                "#[cfg(test)]\nmod tests {\n    #[test]\n    fn deep_a() {}\n    #[tokio::test]\n    async fn deep_a_async() {}\n    fn helper() {}\n}",
                &["a3"],
            ),
            sym(
                "test_a",
                "c_ta",
                "rust",
                "function",
                "test_a",
                "#[test]\nfn test_a() {}",
                &["add_a"],
            ),
            sym(
                "mul_b",
                "c_mb",
                "rust",
                "function",
                "mul_b",
                "pub fn mul_b() {}",
                &[],
            ),
            sym(
                "test_b",
                "c_tb",
                "rust",
                "function",
                "test_b",
                "#[test]\nfn test_b() {}",
                &["mul_b"],
            ),
            sym(
                "mk",
                "c_mac",
                "rust",
                "macro",
                "mk",
                "macro_rules! mk { () => {} }",
                &[],
            ),
        ],
    )
}

#[test]
fn rust_suite_globs_over_sources_add_no_opaque_tests() {
    let (store, snap) = store_of(rust_fixture());
    let scope = SuiteScope {
        cwd: String::new(),
        matches: vec!["src/**/*.rs".into(), "tests/**/*.rs".into()],
        allow_opaque: true,
    };
    let plan = find_with_suites(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["add_a"]),
        &BTreeSet::new(),
        &[scope],
    )
    .unwrap();
    assert!(!plan.fallback_to_full, "{plan:?}");
    assert_eq!(test_ids(&plan), ["mod_ta", "test_a"]);
    // A seed in a matched library file that reaches no test selects nothing (no fallback).
    let (store, snap) = store_of(rust_fixture());
    let scope = SuiteScope {
        cwd: String::new(),
        matches: vec!["src/**/*.rs".into()],
        allow_opaque: true,
    };
    let plan = find_with_suites(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["a2"]),
        &BTreeSet::new(),
        &[scope],
    )
    .unwrap();
    assert!(!plan.fallback_to_full, "{plan:?}");
    assert_eq!(test_ids(&plan), ["mod_ta"]);
}

#[test]
fn transitive_cycle_safe_bfs_selects_only_reachable_tests() {
    let (store, snap) = store_of(rust_fixture());
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["add_a"]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(!plan.fallback_to_full, "{plan:?}");
    // add_a <- a1 <- a2 <- a3 <- a1 (cycle) and a3 <- mod tests; add_a <- test_a.
    assert_eq!(test_ids(&plan), ["mod_ta", "test_a"]);
    assert_eq!(plan.visited_symbols, 6);
    let deep = &plan.tests[0];
    assert_eq!(deep.filters, ["deep_a", "deep_a_async"]);
    assert_eq!(deep.depth, 4);
    assert_eq!(plan.tests[1].depth, 1);
    assert_eq!(
        plan.suggested_filters["cargo"],
        ["--", "deep_a", "deep_a_async", "test_a"]
    );
    assert!(!test_ids(&plan).contains(&"test_b"));

    let only_b = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["mul_b"]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert_eq!(test_ids(&only_b), ["test_b"]);
    assert_eq!(only_b.suggested_filters["cargo"], ["--", "test_b"]);
}

#[test]
fn seed_containers_seed_all_members() {
    let (store, snap) = store_of(rust_fixture());
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &BTreeSet::new(),
        &ids(&["c_mb"]),
    )
    .unwrap();
    assert_eq!(test_ids(&plan), ["test_b"]);
}

#[test]
fn conditional_vitest_registrations_preserve_impacted_test_filters() {
    let production = sym(
        "window",
        "src",
        "typescript",
        "function",
        "canOpen",
        "export function canOpen() { return true; }",
        &[],
    );
    for (registration, name) in [
        (
            r#"describe.skipIf(!isNightlyE2eEnabled())("enterprise identity (e2e)", () => canOpen());"#,
            Some("enterprise identity (e2e)"),
        ),
        (
            "it.runIf(flags.has(')') && ready(/* ) */))('available window', () => canOpen());",
            Some("available window"),
        ),
        (
            "test.skipIf(shouldSkip())(runtimeTestName(), () => canOpen());",
            None,
        ),
        (
            "test.runIf(isActive())('active: ' + mode, () => canOpen());",
            None,
        ),
    ] {
        let fixture = snapshot(
            &[
                ("src", "typescript", "src/window.ts"),
                ("suite", "typescript", "src/window.test.ts"),
            ],
            vec![
                production.clone(),
                sym(
                    "conditional",
                    "suite",
                    "typescript",
                    "initializer",
                    "__init_1",
                    registration,
                    &["window"],
                ),
            ],
        );
        let (store, snap) = store_of(fixture);
        let plan = find_impacted_tests(
            &store,
            &SidecarConventions,
            &snap,
            &ids(&["window"]),
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(plan.fallback_to_full, name.is_none(), "{plan:?}");
        assert_eq!(test_ids(&plan), ["conditional"]);
        assert_eq!(plan.tests[0].filters, name.into_iter().collect::<Vec<_>>());
    }
}

#[test]
fn multi_language_test_detection() {
    let py = sym(
        "p",
        "c",
        "python",
        "function",
        "test_parse",
        "def test_parse(): pass",
        &[],
    );
    assert_eq!(
        classify_test(&py, "pkg/test_io.py"),
        Some(("pytest", vec!["test_parse".to_string()]))
    );
    assert_eq!(
        classify_test(&py, "pkg/io_test.py").map(|t| t.0),
        Some("pytest")
    );
    assert_eq!(classify_test(&py, "pkg/io.py"), None);
    let helper = sym(
        "h",
        "c",
        "python",
        "function",
        "make_io",
        "def make_io(): pass",
        &[],
    );
    assert_eq!(classify_test(&helper, "pkg/test_io.py"), None);

    let ts = sym(
        "t",
        "c",
        "typescript",
        "initializer",
        "__init_3",
        "test(\"adds two\", () => {\n  assert.equal(add(1, 2), 3);\n});",
        &[],
    );
    assert_eq!(
        classify_test(&ts, "src/add.test.ts"),
        Some(("node", vec!["adds two".to_string()]))
    );
    let it = sym(
        "i",
        "c",
        "typescript",
        "initializer",
        "__init_4",
        "await it.only('spec it', async () => {});",
        &[],
    );
    assert_eq!(
        classify_test(&it, "src/add.spec.ts"),
        Some(("node", vec!["spec it".to_string()]))
    );
    assert_eq!(classify_test(&ts, "src/add.ts"), None);
    let dynamic = sym(
        "d",
        "c",
        "typescript",
        "initializer",
        "__init_5",
        "test(name, () => {});",
        &[],
    );
    assert_eq!(
        classify_test(&dynamic, "src/add.test.ts"),
        Some(("node", Vec::new()))
    );
    let kind_test = sym("k", "c", "typescript", "test", "renders", "", &[]);
    assert_eq!(
        classify_test(&kind_test, "src/x.ts").map(|t| t.0),
        Some("node")
    );

    let php = sym(
        "m",
        "c",
        "php",
        "method",
        "testCreatesUser",
        "public function testCreatesUser(): void {}",
        &[],
    );
    assert_eq!(
        classify_test(&php, "tests/Feature/UserTest.php"),
        Some(("phpunit", vec!["testCreatesUser".to_string()]))
    );
    let attr = sym(
        "m2",
        "c",
        "php",
        "method",
        "creates_user",
        "#[Test]\npublic function creates_user(): void {}",
        &[],
    );
    assert_eq!(
        classify_test(&attr, "tests/Unit/UserTest.php").map(|t| t.0),
        Some("phpunit")
    );
    let not_test = sym(
        "m3",
        "c",
        "php",
        "method",
        "store",
        "public function store() {}",
        &[],
    );
    assert_eq!(classify_test(&not_test, "tests/Unit/UserTest.php"), None);

    let rs_mod = sym(
        "r",
        "c",
        "rust",
        "mod",
        "tests",
        "#[cfg(test)]\nmod tests {\n    fn helper() {}\n}",
        &[],
    );
    assert_eq!(classify_test(&rs_mod, "src/lib.rs"), None);
    let prop = sym(
        "pp",
        "c",
        "rust",
        "macro_call",
        "__macro_2",
        "proptest! {\n    #[test]\n    fn roundtrip(x in 0..9u8) {}\n}",
        &[],
    );
    assert_eq!(
        classify_test(&prop, "src/lib.rs"),
        Some(("cargo", vec!["roundtrip".to_string()]))
    );

    let mut names = BTreeSet::new();
    names.insert("a.b".to_string());
    names.insert("c".to_string());
    assert_eq!(
        runner_filter_args("node", &names),
        ["--test-name-pattern", "a\\.b|c"]
    );
    assert_eq!(
        runner_filter_args("phpunit", &names),
        ["--filter", "a\\.b|c"]
    );
    assert_eq!(runner_filter_args("pytest", &names), ["-k", "a.b or c"]);
}

#[test]
fn sound_fallback_on_macro_manifest_build_script_and_no_tests() {
    let (store, snap) = store_of(rust_fixture());
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["mk"]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(plan.fallback_to_full);
    assert!(plan.fallback_reason.unwrap().contains("macro"));

    let build = snapshot(
        &[
            ("c_build", "rust", "build.rs"),
            ("c_t", "rust", "tests/t.rs"),
        ],
        vec![
            sym(
                "main",
                "c_build",
                "rust",
                "function",
                "main",
                "fn main() {}",
                &[],
            ),
            sym(
                "t",
                "c_t",
                "rust",
                "function",
                "t",
                "#[test]\nfn t() {}",
                &[],
            ),
        ],
    );
    let (store, snap) = store_of(build);
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["main"]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(plan.fallback_to_full);
    assert!(plan.fallback_reason.unwrap().contains("build.rs"));
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &BTreeSet::new(),
        &ids(&["c_build"]),
    )
    .unwrap();
    assert!(plan.fallback_to_full);
    assert!(is_fallback_path("crates/x/Cargo.toml"));
    assert!(is_fallback_path("composer.json") && is_fallback_path("web/tsconfig.json"));
    assert!(is_fallback_path("pkg/package.json") && is_fallback_path("tests/conftest.py"));
    assert!(!is_fallback_path("src/lib.rs"));

    let proc = snapshot(
        &[("c", "rust", "src/lib.rs"), ("c_t", "rust", "tests/t.rs")],
        vec![
            sym(
                "d",
                "c",
                "rust",
                "function",
                "derive_x",
                "#[proc_macro_derive(X)]\npub fn derive_x() {}",
                &[],
            ),
            sym(
                "t",
                "c_t",
                "rust",
                "function",
                "t",
                "#[test]\nfn t() {}",
                &[],
            ),
        ],
    );
    let (store, snap) = store_of(proc);
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["d"]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(plan.fallback_to_full);

    let no_tests = snapshot(
        &[("c", "rust", "src/lib.rs")],
        vec![sym("f", "c", "rust", "function", "f", "pub fn f() {}", &[])],
    );
    let (store, snap) = store_of(no_tests);
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["f"]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(plan.fallback_to_full);
    assert!(plan.fallback_reason.unwrap().contains("no test symbols"));

    // Tests exist but none is reachable: a sound empty plan, no fallback.
    let mut fx = rust_fixture();
    let lonely = sym(
        "lonely",
        "c_mb",
        "rust",
        "function",
        "lonely",
        "fn lonely() {}",
        &[],
    );
    fx.symbols.insert("lonely".into(), lonely);
    fx.compute_id();
    let (store, snap) = store_of(fx);
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["lonely"]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(!plan.fallback_to_full, "{plan:?}");
    assert!(plan.tests.is_empty() && plan.suggested_filters.is_empty());
    assert_eq!(plan.visited_symbols, 1);

    // The probe markers are the adapter's: one that reports none cannot prove the snapshot
    // holds tests, so the same plan fails safe to the full suite.
    let plan = find_impacted_tests(
        &store,
        &sace_adapter_text::TextAdapter::new(),
        &snap,
        &ids(&["lonely"]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(plan.fallback_to_full, "{plan:?}");
    assert!(plan.fallback_reason.unwrap().contains("no test symbols"));
}

#[test]
fn unresolved_edges_naming_a_visited_symbol_force_fallback() {
    let mut caller = sym(
        "c1",
        "c",
        "rust",
        "function",
        "caller",
        "fn caller() {}",
        &[],
    );
    caller.refs.insert(DependencyEdge {
        to: "other::add_a".into(),
        kind: EdgeKind::Unresolved,
    });
    let mut fx = rust_fixture();
    fx.symbols.insert("c1".into(), caller);
    fx.compute_id();
    let (store, snap) = store_of(fx);
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["add_a"]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(plan.fallback_to_full);
    assert!(plan.fallback_reason.unwrap().contains("add_a"));
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["mul_b"]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(!plan.fallback_to_full, "{plan:?}");
}

#[test]
fn impl_seeds_reach_tests_through_the_self_type_and_parents() {
    let mut imp = sym(
        "imp",
        "c",
        "rust",
        "impl",
        "impl_S",
        "impl S { fn m(&self) {} }",
        &["helper"],
    );
    imp.refs.insert(DependencyEdge {
        to: "s".into(),
        kind: EdgeKind::TypeRef,
    });
    let mut user = sym(
        "t",
        "c_t",
        "rust",
        "function",
        "uses_s",
        "#[test]\nfn uses_s() {}",
        &[],
    );
    user.refs.insert(DependencyEdge {
        to: "s".into(),
        kind: EdgeKind::TypeRef,
    });
    let mut method = sym(
        "pm",
        "cp",
        "python",
        "method",
        "area",
        "def area(self): ...",
        &[],
    );
    method.parent_id = Some("cls".into());
    let py_test = sym(
        "pt",
        "cpt",
        "python",
        "function",
        "test_area",
        "def test_area(): ...",
        &["cls"],
    );
    let fx = snapshot(
        &[
            ("c", "rust", "src/s.rs"),
            ("c_t", "rust", "tests/t.rs"),
            ("cp", "python", "shapes.py"),
            ("cpt", "python", "test_shapes.py"),
        ],
        vec![
            sym("s", "c", "rust", "struct", "S", "pub struct S;", &[]),
            sym(
                "helper",
                "c",
                "rust",
                "function",
                "helper",
                "fn helper() {}",
                &[],
            ),
            imp,
            user,
            sym(
                "cls",
                "cp",
                "python",
                "class",
                "Shape",
                "class Shape: ...",
                &[],
            ),
            method,
            py_test,
        ],
    );
    let (store, snap) = store_of(fx);
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["imp"]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert_eq!(test_ids(&plan), ["t"], "{plan:?}");
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["pm"]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert_eq!(test_ids(&plan), ["pt"], "{plan:?}");
    assert_eq!(plan.suggested_filters["pytest"], ["-k", "test_area"]);
}

#[test]
fn pub_items_of_a_library_in_a_multi_crate_workspace_force_fallback() {
    let mut private = sym("h", "ca", "rust", "function", "h", "fn h() {}", &[]);
    private.visibility = "private".into();
    let ws = snapshot(
        &[
            ("ca", "rust", "crates/a/src/lib.rs"),
            ("cat", "rust", "crates/a/tests/t.rs"),
            ("cb", "rust", "crates/b/src/lib.rs"),
        ],
        vec![
            sym("f", "ca", "rust", "function", "f", "pub fn f() {}", &[]),
            private,
            sym(
                "t",
                "cat",
                "rust",
                "function",
                "t",
                "#[test]\nfn t() {}",
                &["f", "h"],
            ),
            sym("g", "cb", "rust", "function", "g", "pub fn g() {}", &[]),
        ],
    );
    let (store, snap) = store_of(ws);
    // `crates/b` may call `a::f` through an edge the graph never resolved: full run.
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["f"]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(plan.fallback_to_full, "{plan:?}");
    assert!(plan.fallback_reason.unwrap().contains("crates/a/"));
    // A crate-private edit (visited: `h` and the integration test `t`) stays narrowed.
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["h"]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(!plan.fallback_to_full, "{plan:?}");
    assert_eq!(test_ids(&plan), ["t"]);
}

/// A resolved two-crate workspace: `crates/b` depends on `crates/a` (its root's `dep_order`
/// names `a`'s root, as the Rust adapter records it), `b::g` calls `a::f`, and `b`'s
/// integration test `t` calls `g`. `edit` adjusts symbols and containers before hashing.
fn resolved_workspace(edit: impl FnOnce(&mut Vec<SymbolVersion>, &mut Snapshot)) -> Snapshot {
    let mut syms = vec![
        sym("f", "ca", "rust", "function", "f", "pub fn f() {}", &[]),
        sym("f2", "cai", "rust", "function", "f2", "pub fn f2() {}", &[]),
        sym(
            "g",
            "cb",
            "rust",
            "function",
            "g",
            "pub fn g() { a::f() }",
            &["f"],
        ),
        sym(
            "t",
            "cbt",
            "rust",
            "function",
            "t",
            "#[test]\nfn t() { b::g() }",
            &["g"],
        ),
    ];
    let mut probe = Snapshot::default();
    edit(&mut syms, &mut probe);
    let mut snap = snapshot(
        &[
            ("ca", "rust", "crates/a/src/lib.rs"),
            ("cai", "rust", "crates/a/src/inner.rs"),
            ("cb", "rust", "crates/b/src/lib.rs"),
            ("cbt", "rust", "crates/b/tests/t.rs"),
        ],
        syms,
    );
    let cb = snap.containers.get_mut("cb").unwrap();
    cb.dep_order = vec![sace_model::DepOrderEntry {
        container_id: "ca".into(),
        side_effect_only: true,
    }];
    for (cid, c) in probe.containers {
        let target = snap.containers.get_mut(&cid).unwrap();
        target.dep_order.extend(c.dep_order);
        target.external_imports.extend(c.external_imports);
    }
    with_manifest(
        &mut snap,
        "crates/a/Cargo.toml",
        "[package]\nname = \"a\"\n",
    );
    with_manifest(
        &mut snap,
        "crates/b/Cargo.toml",
        "[package]\nname = \"b\"\n\n[dependencies]\na = { path = \"../a\" }\n",
    );
    for c in snap.containers.values_mut() {
        c.rehash();
    }
    snap.compute_id();
    snap
}

/// Insert (or replace) the `config` container of manifest `path` with `text`, as the
/// built-in config adapter imports it.
fn with_manifest(snap: &mut Snapshot, path: &str, text: &str) {
    let slug = path.replace(['/', '.', '-'], "_");
    let (container, symbols) = sace_adapter_config::ConfigAdapter::build_file(
        path,
        text,
        sace_adapter_config::Format::Toml,
        &slug,
    );
    snap.symbols
        .retain(|_, s| s.container_id != container.container_id);
    for s in symbols {
        snap.symbols.insert(s.symbol_id.clone(), s);
    }
    snap.containers
        .insert(container.container_id.clone(), container);
    snap.compute_id();
}

fn plan_for(snap: Snapshot, seeds: &[&str]) -> ImpactTestPlan {
    let (store, snap_id) = store_of(snap);
    find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap_id,
        &ids(seeds),
        &BTreeSet::new(),
    )
    .unwrap()
}

fn with_imports(snap: &mut Snapshot, cid: &str, imports: &[&str], deps: &[&str]) {
    let mut c = Container::new(cid, "rust", "module", "", false);
    c.external_imports = imports.iter().map(|i| (*i).to_string()).collect();
    c.dep_order = deps
        .iter()
        .map(|d| sace_model::DepOrderEntry {
            container_id: (*d).to_string(),
            side_effect_only: false,
        })
        .collect();
    snap.containers.insert(cid.to_string(), c);
}

#[test]
fn resolved_cross_crate_callers_narrow_to_the_dependent_crate() {
    let plan = plan_for(resolved_workspace(|_, _| {}), &["f"]);
    assert!(!plan.fallback_to_full, "{plan:?}");
    assert_eq!(test_ids(&plan), ["t"]);
    assert_eq!(plan.suggested_filters["cargo"], ["--", "t"]);
    // A resolved `use a::inner::f2;` (its home container is in `b`'s `dep_order`).
    let snap = resolved_workspace(|syms, snap| {
        syms.push(sym(
            "h",
            "cb",
            "rust",
            "function",
            "h",
            "pub fn h() { f2() }",
            &["f2"],
        ));
        syms.push(sym(
            "t2",
            "cbt",
            "rust",
            "function",
            "t2",
            "#[test]\nfn t2() { b::h() }",
            &["h"],
        ));
        with_imports(snap, "cb", &["use a::inner::f2;"], &["cai"]);
    });
    let plan = plan_for(snap, &["f2"]);
    assert!(!plan.fallback_to_full, "{plan:?}");
    assert_eq!(test_ids(&plan), ["t2"]);
    // `a::inner::f` names the visited `f` only by its last segment: it resolved to `inner`'s
    // own `f`, so it hides no caller.
    let snap = resolved_workspace(|syms, _| {
        syms.push(sym(
            "f_inner",
            "cai",
            "rust",
            "function",
            "f",
            "pub fn f() {}",
            &[],
        ));
        syms.push(sym(
            "h",
            "cb",
            "rust",
            "function",
            "h",
            "pub fn h() { a::inner::f() }",
            &["f_inner"],
        ));
    });
    let plan = plan_for(snap, &["f"]);
    assert!(!plan.fallback_to_full, "{plan:?}");
    assert_eq!(test_ids(&plan), ["t"]);
}

#[test]
fn a_library_nobody_depends_on_needs_no_cross_crate_fallback() {
    let snap = resolved_workspace(|syms, snap| {
        syms.retain(|s| s.symbol_id != "g" && s.symbol_id != "t");
        syms.push(sym(
            "ta",
            "cat",
            "rust",
            "function",
            "ta",
            "#[test]\nfn ta() { a::f() }",
            &["f"],
        ));
        // `b` now depends on `c`, not on `a`: the graph still holds resolved crate edges.
        with_imports(snap, "cb", &[], &[]);
    });
    let mut snap = snap;
    let mut cat = Container::new("cat", "rust", "module", "crates/a/tests/at.rs", false);
    cat.members = vec!["ta".into()];
    cat.rehash();
    snap.containers.insert("cat".into(), cat);
    let mut cc = Container::new("cc", "rust", "crate_root", "crates/c/src/lib.rs", false);
    cc.rehash();
    snap.containers.insert("cc".into(), cc);
    let cb = snap.containers.get_mut("cb").unwrap();
    cb.dep_order = vec![sace_model::DepOrderEntry {
        container_id: "cc".into(),
        side_effect_only: true,
    }];
    cb.rehash();
    with_manifest(
        &mut snap,
        "crates/b/Cargo.toml",
        "[package]\nname = \"b\"\n\n[dependencies]\nc = { path = \"../c\" }\n",
    );
    with_manifest(
        &mut snap,
        "crates/c/Cargo.toml",
        "[package]\nname = \"c\"\n",
    );
    snap.compute_id();
    let plan = plan_for(snap, &["f"]);
    assert!(!plan.fallback_to_full, "{plan:?}");
    assert_eq!(test_ids(&plan), ["ta"]);
}

/// Hostile cross-crate cases the graph cannot vouch for: each must fall back with a reason.
#[test]
fn hidden_cross_crate_callers_force_fallback() {
    type Edit = fn(&mut Vec<SymbolVersion>, &mut Snapshot);
    let cases: [(&str, &[&str], Edit, &str); 7] = [
        (
            "file glob",
            &["f"],
            |_, snap| with_imports(snap, "cb", &["use a::*;"], &["ca"]),
            "glob-imports `a::…::*`",
        ),
        (
            "body glob",
            &["f"],
            |syms, _| {
                syms.push(sym(
                    "h",
                    "cb",
                    "rust",
                    "function",
                    "h",
                    "fn h() { use a::prelude::*; }",
                    &[],
                ));
            },
            "glob-imports `a::…::*`",
        ),
        (
            "trait",
            &["f", "tr"],
            |syms, _| {
                syms.push(sym(
                    "tr",
                    "ca",
                    "rust",
                    "trait",
                    "Tr",
                    "pub trait Tr { fn m(&self); }",
                    &[],
                ));
            },
            "is a trait",
        ),
        (
            "macro",
            &["f"],
            |syms, _| {
                let mut mac = sym(
                    "mac",
                    "ca",
                    "rust",
                    "macro",
                    "mac",
                    "#[macro_export]\nmacro_rules! mac { () => { $crate::f() } }",
                    &["f"],
                );
                mac.refs = [DependencyEdge {
                    to: "f".into(),
                    kind: EdgeKind::References,
                }]
                .into();
                syms.push(mac);
            },
            "is a macro",
        ),
        (
            "method call",
            &["f"],
            |syms, _| {
                let mut imp = sym("imp", "ca", "rust", "impl", "impl_S", "impl S {}", &[]);
                imp.visibility = "private".into();
                let mut bump = sym(
                    "bump",
                    "ca",
                    "rust",
                    "function",
                    "bump",
                    "pub fn bump(&self) { f() }",
                    &["f"],
                );
                bump.parent_id = Some("imp".into());
                syms.push(imp);
                syms.push(bump);
                syms.push(sym(
                    "h",
                    "cb",
                    "rust",
                    "function",
                    "h",
                    "pub fn h(s: &dyn std::any::Any) { s.bump() }",
                    &[],
                ));
            },
            "calls a method `bump`",
        ),
        (
            "unresolved path",
            &["f"],
            |syms, _| {
                syms.push(sym(
                    "h",
                    "cb",
                    "rust",
                    "function",
                    "h",
                    "pub fn h() { a::generated::f() }",
                    &[],
                ));
            },
            "names `a::…::f`",
        ),
        (
            "unresolved import",
            &["f2"],
            |_, snap| with_imports(snap, "cb", &["use a::inner::f2 as two;"], &["ca"]),
            "imports `a::…::f2`",
        ),
    ];
    for (name, seeds, edit, fragment) in cases {
        let plan = plan_for(resolved_workspace(edit), seeds);
        assert!(plan.fallback_to_full, "{name}: {plan:?}");
        let reason = plan.fallback_reason.unwrap_or_default();
        assert!(reason.contains(fragment), "{name}: {reason}");
    }
}

/// A two-crate workspace whose crates and names come only from `manifests` (path,
/// text): `lib` (container `cl`, file `lib_path`) holds the visited `pub fn f`, `user`
/// (`cu`, `crates/user/src/lib.rs`, resolved `dep_order` into `cl`) holds `g` calling it and
/// the integration test `t` calling `g`; `extra` symbols are added to `user`.
fn named_workspace(
    lib_path: &str,
    manifests: &[(&str, &str)],
    extra: Vec<SymbolVersion>,
) -> Snapshot {
    let mut syms = vec![
        sym("f", "cl", "rust", "function", "f", "pub fn f() {}", &[]),
        sym(
            "g",
            "cu",
            "rust",
            "function",
            "g",
            "pub fn g() { lib::f() }",
            &["f"],
        ),
        sym(
            "t",
            "cut",
            "rust",
            "function",
            "t",
            "#[test]\nfn t() { user::g() }",
            &["g"],
        ),
    ];
    syms.extend(extra);
    let mut snap = snapshot(
        &[
            ("cl", "rust", lib_path),
            ("cu", "rust", "crates/user/src/lib.rs"),
            ("cut", "rust", "crates/user/tests/t.rs"),
        ],
        syms,
    );
    let cu = snap.containers.get_mut("cu").unwrap();
    cu.dep_order = vec![sace_model::DepOrderEntry {
        container_id: "cl".into(),
        side_effect_only: true,
    }];
    cu.rehash();
    for (path, text) in manifests {
        with_manifest(&mut snap, path, text);
    }
    snap
}

fn hidden(id: &str, body: &str, calls: &[&str]) -> SymbolVersion {
    sym(id, "cu", "rust", "function", id, body, calls)
}

const USER_OF_DIR_LIB: &str =
    "[package]\nname = \"user\"\n[dependencies]\nlib = { path = \"../lib\" }\n";

/// Bug A: the ROOT package (`""`) is a library like any other: rules 3 and 5 apply to the
/// name its dependents use for it.
#[test]
fn root_library_package_hidden_callers_force_fallback() {
    let manifests = [
        (
            "Cargo.toml",
            "[package]\nname = \"root-lib\"\n[workspace]\nmembers = [\"crates/user\"]\n",
        ),
        (
            "crates/user/Cargo.toml",
            "[package]\nname = \"user\"\n[dependencies]\nroot-lib = { path = \"../..\" }\n",
        ),
    ];
    let resolved = plan_for(named_workspace("src/lib.rs", &manifests, vec![]), &["f"]);
    assert!(!resolved.fallback_to_full, "{resolved:?}");
    assert_eq!(test_ids(&resolved), ["t"]);
    for (extra, fragment) in [
        (
            hidden("h", "pub fn h() { root_lib::generated::f() }", &[]),
            "names `root_lib::…::f`",
        ),
        (
            hidden("h", "fn h() { use root_lib::*; }", &[]),
            "glob-imports `root_lib::…::*`",
        ),
    ] {
        let plan = plan_for(
            named_workspace("src/lib.rs", &manifests, vec![extra]),
            &["f"],
        );
        assert!(plan.fallback_to_full, "{fragment}: {plan:?}");
        let reason = plan.fallback_reason.unwrap_or_default();
        assert!(reason.contains(fragment), "{fragment}: {reason}");
        assert!(reason.contains("library package `.`"), "{reason}");
    }
}

/// Bug B: `[lib] name`, a `[package] name` unlike its directory, dependency renames,
/// inherited workspace renames and `extern crate … as …` all name the library.
#[test]
fn renamed_crates_are_matched_by_their_manifest_names() {
    let lib_dir = "crates/lib/src/lib.rs";
    let cases: [(&str, &str, &str); 5] = [
        (
            "[package]\nname = \"alpha-pkg\"\n[lib]\nname = \"alpha_core\"\n",
            "[package]\nname = \"user\"\n[dependencies]\nalpha-pkg = { path = \"../lib\" }\n",
            "alpha_core",
        ),
        (
            "[package]\nname = \"not-the-dir\"\n",
            "[package]\nname = \"user\"\n[dependencies]\nnot-the-dir = { path = \"../lib\" }\n",
            "not_the_dir",
        ),
        (
            "[package]\nname = \"alpha-pkg\"\n",
            "[package]\nname = \"user\"\n[dependencies]\nal = { package = \"alpha-pkg\", path = \"../lib\" }\n",
            "al",
        ),
        (
            "[package]\nname = \"alpha-pkg\"\n",
            "[package]\nname = \"user\"\n[dependencies]\nengine.workspace = true\n",
            "engine",
        ),
        (
            "[package]\nname = \"alpha-pkg\"\n",
            "[package]\nname = \"user\"\n[dependencies]\nalpha-pkg = { path = \"../lib\" }\n",
            "aka",
        ),
    ];
    for (lib, user, name) in cases {
        let root = "[workspace]\nmembers = [\"crates/*\"]\n[workspace.dependencies]\n\
                    engine = { package = \"alpha-pkg\", path = \"crates/lib\" }\n";
        let manifests = [
            ("Cargo.toml", root),
            ("crates/lib/Cargo.toml", lib),
            ("crates/user/Cargo.toml", user),
        ];
        let mut extra = vec![hidden(
            "h",
            &format!("pub fn h() {{ {name}::generated::f() }}"),
            &[],
        )];
        if name == "aka" {
            extra.push(hidden("ext", "extern crate alpha_pkg as aka;", &[]));
        }
        let plan = plan_for(named_workspace(lib_dir, &manifests, extra), &["f"]);
        assert!(plan.fallback_to_full, "{name}: {plan:?}");
        let reason = plan.fallback_reason.unwrap_or_default();
        assert!(
            reason.contains(&format!("names `{name}::…::f`")),
            "{name}: {reason}"
        );
        // The directory name is NOT a name of the crate: no guessing.
        let decoy = vec![hidden("h", "pub fn h() { lib::generated::f() }", &[])];
        if name != "aka" {
            let plan = plan_for(named_workspace(lib_dir, &manifests, decoy), &["f"]);
            assert!(!plan.fallback_to_full, "{name}: {plan:?}");
        }
    }
}

/// Bug C: dependency coverage is per crate. Another crate pair's resolved edges do not
/// vouch for a dependent whose own edges into the library were never resolved.
#[test]
fn a_dependent_without_resolved_edges_forces_fallback() {
    let manifests = [
        ("crates/lib/Cargo.toml", "[package]\nname = \"lib\"\n"),
        ("crates/user/Cargo.toml", USER_OF_DIR_LIB),
        (
            "crates/other/Cargo.toml",
            "[package]\nname = \"other\"\n[dependencies]\nlib = { path = \"../lib\" }\n",
        ),
    ];
    let tr = sym(
        "tr",
        "cl",
        "rust",
        "trait",
        "Tr",
        "pub trait Tr { fn m(&self); }",
        &[],
    );
    let mut snap = named_workspace("crates/lib/src/lib.rs", &manifests, vec![tr]);
    let mut other = Container::new("co", "rust", "module", "crates/other/src/lib.rs", false);
    other.members = vec!["o".into()];
    other.rehash();
    snap.containers.insert("co".into(), other);
    snap.symbols.insert(
        "o".into(),
        sym(
            "o",
            "co",
            "rust",
            "function",
            "o",
            "pub fn o(x: &dyn Tr) { x.m() }",
            &[],
        ),
    );
    snap.compute_id();
    let plan = plan_for(snap, &["f"]);
    assert!(plan.fallback_to_full, "{plan:?}");
    let reason = plan.fallback_reason.unwrap_or_default();
    assert!(
        reason.contains("package `crates/other/` depends on library package `crates/lib/`"),
        "{reason}"
    );
    // A graph without any `Cargo.toml` cannot tell its crates apart: it fails closed too.
    let bare = resolved_workspace(|_, _| {});
    let mut bare = bare;
    bare.containers
        .retain(|_, c| !c.path_meta.ends_with("Cargo.toml"));
    bare.symbols.retain(|_, s| s.language == "rust");
    bare.compute_id();
    let plan = plan_for(bare, &["f"]);
    assert!(plan.fallback_to_full, "{plan:?}");
    assert!(
        plan.fallback_reason
            .unwrap()
            .contains("holds no `Cargo.toml`")
    );
}

/// Bug D: an unrelated resolved edge sharing the visited item's name (`Thing::new` of
/// another crate) does not account for a mention of `lib::…::new`.
#[test]
fn a_same_named_edge_into_another_crate_does_not_hide_a_mention() {
    let manifests = [
        ("crates/lib/Cargo.toml", "[package]\nname = \"lib\"\n"),
        (
            "crates/user/Cargo.toml",
            "[package]\nname = \"user\"\n[dependencies]\nlib = { path = \"../lib\" }\n\
             other = { path = \"../other\" }\n",
        ),
        ("crates/other/Cargo.toml", "[package]\nname = \"other\"\n"),
    ];
    let new = sym(
        "new",
        "cl",
        "rust",
        "function",
        "new",
        "pub fn new() {}",
        &[],
    );
    let mut snap = named_workspace(
        "crates/lib/src/lib.rs",
        &manifests,
        vec![
            new,
            hidden(
                "h",
                "pub fn h() { other::Thing::new(); lib::generated::new() }",
                &["other_new"],
            ),
        ],
    );
    let mut other = Container::new("co", "rust", "module", "crates/other/src/lib.rs", false);
    other.members = vec!["other_new".into()];
    other.rehash();
    snap.containers.insert("co".into(), other);
    snap.symbols.insert(
        "other_new".into(),
        sym(
            "other_new",
            "co",
            "rust",
            "function",
            "new",
            "pub fn new() {}",
            &[],
        ),
    );
    let cu = snap.containers.get_mut("cu").unwrap();
    cu.dep_order.push(sace_model::DepOrderEntry {
        container_id: "co".into(),
        side_effect_only: true,
    });
    cu.rehash();
    snap.compute_id();
    let plan = plan_for(snap, &["new"]);
    assert!(plan.fallback_to_full, "{plan:?}");
    let reason = plan.fallback_reason.unwrap_or_default();
    assert!(reason.contains("names `lib::…::new`"), "{reason}");
}

/// Bug E: method calls split by whitespace / line breaks, and a library rooted at a custom
/// `[lib] path` outside `src/`.
#[test]
fn spaced_method_calls_and_custom_lib_paths_force_fallback() {
    let manifests = [
        ("crates/lib/Cargo.toml", "[package]\nname = \"lib\"\n"),
        ("crates/user/Cargo.toml", USER_OF_DIR_LIB),
    ];
    for call in [
        "s\n        .bump\n        ()",
        "s.bump ()",
        "s . bump::<u8> ()",
    ] {
        let mut imp = sym("imp", "cl", "rust", "impl", "impl_S", "impl S {}", &[]);
        imp.visibility = "private".into();
        let mut bump = sym(
            "bump",
            "cl",
            "rust",
            "function",
            "bump",
            "pub fn bump(&self) { f() }",
            &["f"],
        );
        bump.parent_id = Some("imp".into());
        let caller = hidden(
            "h",
            &format!("pub fn h(s: &dyn std::any::Any) {{ {call} }}"),
            &[],
        );
        let snap = named_workspace("crates/lib/src/lib.rs", &manifests, vec![imp, bump, caller]);
        let plan = plan_for(snap, &["f"]);
        assert!(plan.fallback_to_full, "{call:?}: {plan:?}");
        assert!(
            plan.fallback_reason
                .unwrap()
                .contains("calls a method `bump`"),
            "{call:?}"
        );
    }
    let custom = [
        (
            "crates/lib/Cargo.toml",
            "[package]\nname = \"lib\"\n[lib]\npath = \"lib/root.rs\"\n",
        ),
        ("crates/user/Cargo.toml", USER_OF_DIR_LIB),
    ];
    let snap = named_workspace("crates/lib/lib/root.rs", &custom, vec![]);
    let plan = plan_for(snap, &["f"]);
    assert!(!plan.fallback_to_full, "{plan:?}");
    let snap = named_workspace(
        "crates/lib/lib/root.rs",
        &custom,
        vec![hidden("h", "pub fn h() { lib::generated::f() }", &[])],
    );
    let plan = plan_for(snap, &["f"]);
    assert!(plan.fallback_to_full, "{plan:?}");
    assert!(plan.fallback_reason.unwrap().contains("names `lib::…::f`"));
}

#[test]
fn bfs_cap_forces_fallback() {
    // MAX_IMPACT_VISITED + 1 direct callers of `s0`: the second BFS layer trips the cap.
    let mut syms = vec![
        sym("s0", "c", "rust", "function", "s0", "fn s0() {}", &[]),
        sym(
            "t",
            "ct",
            "rust",
            "function",
            "t",
            "#[test]\nfn t() {}",
            &["s0"],
        ),
    ];
    for i in 0..=MAX_IMPACT_VISITED {
        let id = format!("f{i}");
        syms.push(sym(&id, "c", "rust", "function", &id, "fn f() {}", &["s0"]));
    }
    let fx = snapshot(
        &[("c", "rust", "src/lib.rs"), ("ct", "rust", "tests/t.rs")],
        syms,
    );
    let (store, snap) = store_of(fx);
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["s0"]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(plan.fallback_to_full);
    assert!(plan.fallback_reason.unwrap().contains("safety cap"));
    assert!(plan.visited_symbols > MAX_IMPACT_VISITED);
}

/// A PHP method shaped like the PHP adapter's output (`Class::method`, indented body).
fn php_method(id: &str, ctr: &str, name: &str, body: &str, calls: &[&str]) -> SymbolVersion {
    sym(id, ctr, "php", "method", name, body, calls)
}

#[test]
fn phpunit_standard_attribute_and_helper_methods() {
    let path = "tests/Feature/ImportCatalogRecordsFromCsvTest.php";
    // Standard `test_*` / `testFoo` methods without `@test` / `#[Test]`, under
    // the adapter's qualified `Class::method` names.
    let snake = php_method(
        "s",
        "c",
        "ImportCatalogRecordsFromCsvTest::test_happy_path_imports_records",
        "    public function test_happy_path_imports_records(): void\n    {\n        $this->assertTrue(true);\n    }",
        &[],
    );
    assert_eq!(
        classify_test(&snake, path),
        Some((
            "phpunit",
            vec!["ImportCatalogRecordsFromCsvTest::test_happy_path_imports_records".to_string()]
        ))
    );
    let camel = php_method(
        "cc",
        "c",
        "ImportCatalogRecordsFromCsvTest::testCreatesRecord",
        "    public function testCreatesRecord(): void\n    {\n    }",
        &[],
    );
    assert_eq!(classify_test(&camel, path).map(|t| t.0), Some("phpunit"));
    assert_eq!(classify_test(&camel, "app/Actions/Import.php"), None);
    // `*Test.php` outside `tests/`, implicitly public.
    let implicit = php_method(
        "i",
        "c",
        "RecordTest::testDefaults",
        "    function testDefaults() {}",
        &[],
    );
    assert_eq!(
        classify_test(&implicit, "app/RecordTest.php").map(|t| t.0),
        Some("phpunit")
    );
    // A `static fn` closure inside a real test does not make the test static.
    let closure = php_method(
        "cl",
        "c",
        "ImportCatalogRecordsFromCsvTest::test_maps_rows",
        "    public function test_maps_rows(): void\n    {\n        $f = static function ($r) { return $r; };\n    }",
        &[],
    );
    assert_eq!(classify_test(&closure, path).map(|t| t.0), Some("phpunit"));

    // `@test` (doc or body docblock) and `#[Test]` (bare, qualified, grouped) still select.
    let mut doc_tag = php_method(
        "d",
        "c",
        "ImportCatalogRecordsFromCsvTest::imports_rows",
        "    public function imports_rows(): void {}",
        &[],
    );
    doc_tag.doc = "/**\n * @test\n */".into();
    assert_eq!(classify_test(&doc_tag, path).map(|t| t.0), Some("phpunit"));
    for (name, body) in [
        (
            "ImportCatalogRecordsFromCsvTest::skips_blank_rows",
            "    /** @test */\n    public function skips_blank_rows(): void {}",
        ),
        (
            "ImportCatalogRecordsFromCsvTest::rejects_bad_headers",
            "    #[Test]\n    public function rejects_bad_headers(): void {}",
        ),
        (
            "ImportCatalogRecordsFromCsvTest::rejects_empty_file",
            "    #[\\PHPUnit\\Framework\\Attributes\\Test, Group('csv')]\n    public function rejects_empty_file(): void {}",
        ),
    ] {
        let marked = php_method("m", "c", name, body, &[]);
        assert_eq!(
            classify_test(&marked, path),
            Some(("phpunit", vec![name.to_string()])),
            "{name}"
        );
    }

    // Helpers in a `*Test.php` file are never runnable tests.
    for (name, body) in [
        (
            "ImportCatalogRecordsFromCsvTest::makeCsv",
            "    private function makeCsv(array $rows): string\n    {\n        return '';\n    }",
        ),
        (
            "ImportCatalogRecordsFromCsvTest::testRows",
            "    private function testRows(): array { return []; }",
        ),
        (
            "ImportCatalogRecordsFromCsvTest::test_fixture",
            "    protected function test_fixture(): void {}",
        ),
        (
            "ImportCatalogRecordsFromCsvTest::testDataProvider",
            "    public static function testDataProvider(): array { return []; }",
        ),
        (
            "ImportCatalogRecordsFromCsvTest::describe",
            "    /** @testdox describes */\n    public function describe(): string { return ''; }",
        ),
    ] {
        let helper = php_method("h", "c", name, body, &[]);
        assert_eq!(classify_test(&helper, path), None, "{name}");
    }
}

#[test]
fn phpunit_seeds_select_their_tests_or_fail_safe() {
    let t = "ImportCatalogRecordsFromCsvTest";
    let fx = snapshot(
        &[
            (
                "c_app",
                "php",
                "app/Actions/ImportCatalogRecordsFromCsv.php",
            ),
            (
                "c_t",
                "php",
                "tests/Feature/ImportCatalogRecordsFromCsvTest.php",
            ),
        ],
        vec![
            php_method(
                "handle",
                "c_app",
                "ImportCatalogRecordsFromCsv::handle",
                "    public function handle(string $csv): int\n    {\n        return 0;\n    }",
                &[],
            ),
            php_method(
                "happy",
                "c_t",
                &format!("{t}::test_happy_path_imports_records"),
                "    public function test_happy_path_imports_records(): void\n    {\n        (new ImportCatalogRecordsFromCsv())->handle($this->makeCsv([]));\n    }",
                &["handle", "make_csv"],
            ),
            php_method(
                "creates",
                "c_t",
                &format!("{t}::testCreatesRecord"),
                "    public function testCreatesRecord(): void\n    {\n        (new ImportCatalogRecordsFromCsv())->handle('');\n    }",
                &["handle"],
            ),
            php_method(
                "make_csv",
                "c_t",
                &format!("{t}::makeCsv"),
                "    private function makeCsv(array $rows): string\n    {\n        return '';\n    }",
                &[],
            ),
            php_method(
                "unused",
                "c_t",
                &format!("{t}::unusedHelper"),
                "    private function unusedHelper(): void {}",
                &[],
            ),
        ],
    );
    let (store, snap) = store_of(fx);
    // Direct test-method seed: the test method itself is selected (depth 0), not an empty plan.
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["happy"]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(!plan.fallback_to_full, "{plan:?}");
    assert_eq!(test_ids(&plan), ["happy"]);
    assert_eq!(plan.tests[0].depth, 0);
    assert_eq!(
        plan.suggested_filters["phpunit"],
        [
            "--filter",
            "ImportCatalogRecordsFromCsvTest::test_happy_path_imports_records"
        ]
    );
    // A production edit selects both standard-named callers.
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["handle"]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(!plan.fallback_to_full, "{plan:?}");
    assert_eq!(test_ids(&plan), ["creates", "happy"]);
    assert_eq!(plan.tests[0].depth, 1);
    // A helper with a test caller selects that caller, never the helper itself.
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["make_csv"]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(!plan.fallback_to_full, "{plan:?}");
    assert_eq!(test_ids(&plan), ["happy"]);
    // A helper nobody calls: 0 tests from a test-file seed fails safe.
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["unused"]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(plan.fallback_to_full, "{plan:?}");
    assert!(plan.tests.is_empty());
    assert!(plan.fallback_reason.unwrap().contains("test file"));
    // The whole test container: its runnable tests only.
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &BTreeSet::new(),
        &ids(&["c_t"]),
    )
    .unwrap();
    assert!(!plan.fallback_to_full, "{plan:?}");
    assert_eq!(test_ids(&plan), ["creates", "happy"]);
}

#[test]
fn seeds_in_test_files_never_yield_an_empty_narrowed_plan() {
    let fx = snapshot(
        &[
            ("c", "rust", "src/lib.rs"),
            ("c_t", "rust", "tests/it.rs"),
            ("c_js", "typescript", "web/add.test.ts"),
            ("c_py", "python", "pkg/test_io.py"),
            ("c_base", "php", "tests/TestCase.php"),
        ],
        vec![
            sym("f", "c", "rust", "function", "f", "pub fn f() {}", &[]),
            sym(
                "t",
                "c_t",
                "rust",
                "function",
                "t",
                "#[test]\nfn t() {}",
                &["f"],
            ),
            sym(
                "fixture",
                "c_t",
                "rust",
                "function",
                "fixture",
                "fn fixture() {}",
                &[],
            ),
            sym(
                "render",
                "c_js",
                "typescript",
                "function",
                "render",
                "function render() {}",
                &[],
            ),
            sym(
                "make_io",
                "c_py",
                "python",
                "function",
                "make_io",
                "def make_io(): pass",
                &[],
            ),
            sym(
                "base",
                "c_base",
                "php",
                "class",
                "TestCase",
                "abstract class TestCase extends BaseTestCase {}",
                &[],
            ),
        ],
    );
    let (store, snap) = store_of(fx);
    for seed in ["fixture", "render", "make_io", "base"] {
        let plan = find_impacted_tests(
            &store,
            &SidecarConventions,
            &snap,
            &ids(&[seed]),
            &BTreeSet::new(),
        )
        .unwrap();
        assert!(plan.fallback_to_full, "{seed}: {plan:?}");
        assert!(plan.tests.is_empty(), "{seed}: {plan:?}");
        assert!(
            plan.fallback_reason
                .as_deref()
                .is_some_and(|r| r.contains("test file")),
            "{seed}: {plan:?}"
        );
    }
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &BTreeSet::new(),
        &ids(&["c_base"]),
    )
    .unwrap();
    assert!(plan.fallback_to_full, "{plan:?}");
    // A seed whose test-file caller IS a test stays narrowed.
    let plan = find_impacted_tests(
        &store,
        &SidecarConventions,
        &snap,
        &ids(&["f"]),
        &BTreeSet::new(),
    )
    .unwrap();
    assert!(!plan.fallback_to_full, "{plan:?}");
    assert_eq!(test_ids(&plan), ["t"]);
    for (path, test) in [
        ("tests/Feature/UserTest.php", true),
        ("app/UserTest.php", true),
        ("crates/x/src/io_test.rs", true),
        ("crates/x/src/tests.rs", true),
        ("web/src/add.test.ts", true),
        ("web/src/add.spec.ts", true),
        ("web/src/__tests__/add.ts", true),
        ("pkg/test_io.py", true),
        ("pkg/io_test.py", true),
        ("crates/x/tests/it.rs", true),
        ("src/lib.rs", false),
        ("app/Models/Testimonial.php", false),
        ("pkg/testing.py", false),
        ("src/latest.rs", false),
    ] {
        assert_eq!(is_test_path(path), test, "{path}");
    }
}

#[cfg(test)]
mod fallback_path_tests {
    use super::is_fallback_path;

    #[test]
    fn lockfiles_toolchain_and_discovery_settings_force_a_full_run() {
        for path in [
            "pnpm-lock.yaml",
            "web/yarn.lock",
            "bun.lock",
            "api/uv.lock",
            "poetry.lock",
            "requirements-dev.txt",
            "pnpm-workspace.yaml",
            "tsconfig.base.json",
            "babel.config.cjs",
            ".babelrc.json",
            "turbo.json",
            "deno.json",
            "jest.setup.ts",
            "playwright.config.ts",
            ".cargo/config.toml",
            "rust-toolchain",
            "backend/.env.test",
            "backend/settings.py",
        ] {
            assert!(is_fallback_path(path), "{path}");
        }
    }

    #[test]
    fn vitest_nx_gradle_and_xcode_configs_force_a_full_run() {
        for p in [
            "vite.config.ts",
            "packages/a/vitest.workspace.ts",
            "web/vitest.setup.ts",
            "nx.json",
            "libs/ui/project.json",
            "app/build.gradle.kts",
            "settings.gradle",
            "gradle.properties",
            "Package.swift",
            "App.xcodeproj/project.pbxproj",
        ] {
            assert!(is_fallback_path(p), "{p}");
        }
        assert!(!is_fallback_path("libs/ui/src/button.test.ts"));
        assert!(!is_fallback_path("app/src/test/java/com/acme/FooTest.java"));
    }
}

#[cfg(test)]
mod go_test_classification_tests {
    use super::{classify_test, is_fallback_path, is_test_path, runner_filter_args};
    use sace_model::{Contract, SymbolVersion};
    use std::collections::BTreeSet;

    fn go_fn(kind: &str, name: &str, body: &str) -> SymbolVersion {
        SymbolVersion {
            symbol_id: format!("sym_{name}"),
            alive: true,
            language: "go".into(),
            kind: kind.into(),
            display_name: name.into(),
            namespace: "value".into(),
            container_id: "ctr_go".into(),
            parent_id: None,
            visibility: "pub".into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new("go", name),
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: format!("v_{name}"),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        }
    }

    fn go_names(sv: &SymbolVersion, path: &str) -> Option<(&'static str, Vec<String>)> {
        classify_test(sv, path)
    }

    #[test]
    fn go_test_benchmark_fuzz_and_example_functions_in_test_files_are_tests() {
        for (name, body) in [
            ("TestAdd", "func TestAdd(t *testing.T) {\n\tt.Log(1)\n}"),
            ("Test_sub", "func Test_sub(t *testing.T) {}"),
            ("Test", "func Test(t *testing.T) {}"),
            ("BenchmarkAdd", "func BenchmarkAdd(b *testing.B) {}"),
            ("FuzzParse", "func FuzzParse(f *testing.F) {}"),
            ("ExampleAdd", "// Output: 3\nfunc ExampleAdd() {}"),
        ] {
            let sv = go_fn("function", name, body);
            assert_eq!(
                go_names(&sv, "pkg/math/add_test.go"),
                Some(("go", vec![name.to_string()])),
                "{name}"
            );
        }
        let qualified = go_fn("function", "math.TestMul", "func TestMul(t *testing.T) {}");
        assert_eq!(
            go_names(&qualified, "math_test.go"),
            Some(("go", vec!["TestMul".to_string()]))
        );
    }

    #[test]
    fn go_non_tests_are_not_classified() {
        // Lowercase continuation: `Testify` / `Benchmarking` are ordinary helpers.
        let helper = go_fn("function", "Testify", "func Testify(t *testing.T) {}");
        assert_eq!(go_names(&helper, "a_test.go"), None);
        let helper = go_fn("function", "setupDB", "func setupDB(t *testing.T) {}");
        assert_eq!(go_names(&helper, "a_test.go"), None);
        // Not a `*_test.go` file.
        let prod = go_fn("function", "TestAdd", "func TestAdd(t *testing.T) {}");
        assert_eq!(go_names(&prod, "pkg/math/add.go"), None);
        // Testify suite methods are not top-level `-run` names.
        let method = go_fn("method", "TestCreate", "func (s *Suite) TestCreate() {}");
        assert_eq!(go_names(&method, "suite_test.go"), None);
        let receiver = go_fn("function", "TestCreate", "func (s *Suite) TestCreate() {}");
        assert_eq!(go_names(&receiver, "suite_test.go"), None);
        // A body that merely mentions the name does not declare it.
        let mention = go_fn("var", "TestTable", "var TestTable = []int{1}");
        assert_eq!(go_names(&mention, "a_test.go"), None);
    }

    #[test]
    fn go_filters_are_one_anchored_run_alternation() {
        let names: BTreeSet<String> = ["TestB", "TestA", "FuzzC"]
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            runner_filter_args("go", &names),
            ["-run", "^(FuzzC|TestA|TestB)$"]
        );
        let one: BTreeSet<String> = std::iter::once("TestOnly".to_string()).collect();
        assert_eq!(runner_filter_args("go", &one), ["-run", "^(TestOnly)$"]);
    }

    #[test]
    fn go_manifests_force_a_full_run_and_test_files_are_test_paths() {
        for p in ["go.mod", "svc/go.sum", "go.work", "go.work.sum"] {
            assert!(is_fallback_path(p), "{p}");
        }
        assert!(!is_fallback_path("pkg/math/add_test.go"));
        assert!(is_test_path("pkg/math/add_test.go"));
        assert!(!is_test_path("pkg/math/add.go"));
    }
}

#[cfg(test)]
mod quint_test_classification_tests {
    use super::*;
    use sace_engine::MemoryStore;
    use sace_model::{Container, Contract, DependencyEdge, EdgeKind, Snapshot};

    fn quint_sym(id: &str, ctr: &str, kind: &str, name: &str, calls: &[&str]) -> SymbolVersion {
        SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "quint".into(),
            kind: kind.into(),
            display_name: name.into(),
            namespace: "value".into(),
            container_id: ctr.into(),
            parent_id: None,
            visibility: "pub".into(),
            body: format!("{kind} {name} = true"),
            doc: String::new(),
            contract: Contract::new("quint", name),
            refs: calls
                .iter()
                .map(|t| DependencyEdge {
                    to: (*t).to_string(),
                    kind: EdgeKind::Calls,
                })
                .collect(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: format!("v_{id}"),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        }
    }

    fn names(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    fn impacted(id: &str, runner: &str, path: &str, filter: &str) -> ImpactedTest {
        ImpactedTest {
            symbol_id: id.into(),
            name: filter.into(),
            kind: "run".into(),
            language: "quint".into(),
            container_id: format!("ctr_{id}"),
            path: path.into(),
            runner: runner.into(),
            filters: vec![filter.into()],
            depth: 1,
        }
    }

    #[test]
    fn quint_run_definitions_are_tests_and_other_declarations_are_not() {
        let run = quint_sym("r", "c", "run", "commitTest", &[]);
        assert_eq!(
            classify_test(&run, "models/commit.qnt"),
            Some(("quint", vec!["commitTest".to_string()]))
        );
        // The `.qnt` extension alone selects the Quint rules.
        let mut by_ext = run.clone();
        by_ext.language = "config".into();
        assert_eq!(
            classify_test(&by_ext, "models/commit.qnt").map(|(r, _)| r),
            Some("quint")
        );
        for kind in [
            "val", "def", "pure def", "action", "temporal", "var", "module",
        ] {
            let decl = quint_sym("d", "c", kind, "commitTest", &[]);
            assert_eq!(classify_test(&decl, "models/commit.qnt"), None, "{kind}");
        }
        let mut dead = run.clone();
        dead.alive = false;
        assert_eq!(classify_test(&dead, "models/commit.qnt"), None);
        // A module-qualified display name keeps the run's own name.
        let qualified = quint_sym("q", "c", "run", "commit::replayTest", &[]);
        assert_eq!(
            classify_test(&qualified, "models/commit.qnt"),
            Some(("quint", vec!["replayTest".to_string()]))
        );
        // A name that is not a plain identifier yields no filter (the plan then fails open).
        let odd = quint_sym("o", "c", "run", "bad name", &[]);
        assert_eq!(
            classify_test(&odd, "models/commit.qnt"),
            Some(("quint", Vec::new()))
        );
    }

    #[test]
    fn quint_match_filters_are_anchored_and_split_per_module() {
        assert_eq!(
            runner_filter_args("quint", &names(&["bTest", "aTest"])),
            ["--match", "^(aTest|bTest)$"]
        );
        let tests = [
            impacted("a", "quint", "models/commit.qnt", "aTest"),
            impacted("b", "quint", "models/commit.qnt", "bTest"),
            impacted("g", "quint", "models/gc.qnt", "gcTest"),
            impacted("r", "cargo", "src/lib.rs", "rust_test"),
        ];
        let per_file = quint_file_filters(&tests);
        assert_eq!(per_file.len(), 2, "{per_file:?}");
        assert_eq!(
            per_file["quint:models/commit.qnt"],
            ["test", "models/commit.qnt", "--match", "^(aTest|bTest)$"]
        );
        assert_eq!(
            per_file["quint:models/gc.qnt"],
            ["test", "models/gc.qnt", "--match", "^(gcTest)$"]
        );
        // A run whose filter cannot be derived never yields an invocation selecting nothing.
        let mut empty = impacted("e", "quint", "models/x.qnt", "eTest");
        empty.filters.clear();
        assert!(quint_file_filters(&[empty]).is_empty());
    }

    #[test]
    fn impact_plan_selects_reachable_quint_runs_with_quint_test_invocations() {
        let syms = vec![
            quint_sym("step", "c", "action", "step", &[]),
            quint_sym("step_t", "c", "run", "stepTest", &["step"]),
            quint_sym("other_t", "c", "run", "otherTest", &["init"]),
            quint_sym("init", "c", "action", "init", &[]),
            quint_sym("gc_t", "c_gc", "run", "gcTest", &["step"]),
        ];
        let mut snap = Snapshot::default();
        for (cid, path) in [("c", "models/commit.qnt"), ("c_gc", "models/gc.qnt")] {
            let mut c = Container::new(cid, "quint", "module", path, false);
            c.members = syms
                .iter()
                .filter(|s| s.container_id == cid)
                .map(|s| s.symbol_id.clone())
                .collect();
            c.rehash();
            snap.containers.insert(cid.to_string(), c);
        }
        for s in syms {
            snap.symbols.insert(s.symbol_id.clone(), s);
        }
        snap.compute_id();
        let snap_id = snap.snapshot_id.clone();
        let store = MemoryStore::init_with_root(snap, "main").0;
        let plan = find_impacted_tests(
            &store,
            &SidecarConventions,
            &snap_id,
            &names(&["step"]),
            &BTreeSet::new(),
        )
        .unwrap();
        assert!(!plan.fallback_to_full, "{plan:?}");
        let selected: Vec<(&str, &str)> = plan
            .tests
            .iter()
            .map(|t| (t.symbol_id.as_str(), t.runner.as_str()))
            .collect();
        assert_eq!(selected, [("step_t", "quint"), ("gc_t", "quint")]);
        assert_eq!(
            plan.suggested_filters["quint"],
            ["--match", "^(gcTest|stepTest)$"]
        );
        assert_eq!(
            plan.suggested_filters["quint:models/commit.qnt"],
            ["test", "models/commit.qnt", "--match", "^(stepTest)$"]
        );
        assert_eq!(
            plan.suggested_filters["quint:models/gc.qnt"],
            ["test", "models/gc.qnt", "--match", "^(gcTest)$"]
        );
    }
}

#[cfg(test)]
mod swift_test_classification_tests {
    use super::{
        SidecarConventions, classify_test, find_impacted_tests, is_fallback_path, is_test_path,
    };
    use super::{runner_filter_args, swift_filter_regex};
    use sace_engine::MemoryStore;
    use sace_model::{Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
    use std::collections::BTreeSet;

    const TESTS: &str = "Tests/CoreTests/ParserTests.swift";

    fn swift(id: &str, kind: &str, name: &str, body: &str, calls: &[&str]) -> SymbolVersion {
        let ctr = if id.starts_with("t_") {
            "c_test"
        } else {
            "c_src"
        };
        SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "swift".into(),
            kind: kind.into(),
            display_name: name.into(),
            namespace: "value".into(),
            container_id: ctr.into(),
            parent_id: None,
            visibility: "internal".into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new("swift", name),
            refs: calls
                .iter()
                .map(|t| DependencyEdge {
                    to: (*t).to_string(),
                    kind: EdgeKind::Calls,
                })
                .collect(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: format!("v_{id}"),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        }
    }

    /// The `swift` filter names of `(kind, name, body)` in the file at `path`.
    fn names(kind: &str, name: &str, body: &str, path: &str) -> Option<Vec<String>> {
        classify_test(&swift("x", kind, name, body, &[]), path).map(|(runner, n)| {
            assert_eq!(runner, "swift");
            n
        })
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "compared against `names`, which returns an `Option`"
    )]
    fn one(name: &str) -> Option<Vec<String>> {
        Some(vec![name.to_string()])
    }

    #[test]
    fn swift_testing_test_functions_are_tests_anywhere() {
        let body = "@Test func parsesEmpty() async throws {\n    #expect(parse(\"\") == nil)\n}";
        assert_eq!(
            names("function", "parsesEmpty()", body, TESTS),
            one("parsesEmpty")
        );
        assert_eq!(
            names("function", "parsesEmpty", body, "Sources/Core/Inline.swift"),
            one("parsesEmpty")
        );
        let member = "@Test(\"rejects garbage\", arguments: [\"x\", \"y\"])\n\
                      func rejectsGarbage(input: String) {\n    #expect(parse(input) == nil)\n}";
        assert_eq!(
            names("method", "ParserSuite::rejectsGarbage", member, TESTS),
            one("ParserSuite.rejectsGarbage")
        );
        // `@TestFixture` is not `@Test`.
        let fixture = "@TestFixture func makeFixture() {}";
        assert_eq!(names("function", "makeFixture", fixture, TESTS), None);
    }

    #[test]
    fn xctest_methods_need_a_test_file_a_test_name_and_no_parameters() {
        let body = "func testParse() throws {\n    XCTAssertEqual(parse(\"1\"), 1)\n}";
        let name = "ParserTests.testParse";
        assert_eq!(names("method", name, body, TESTS), one(name));
        assert_eq!(
            names("method", name, body, "Tests/ParserTests/Parser.swift"),
            one(name)
        );
        // Production code never holds XCTest methods.
        assert_eq!(
            names("method", name, body, "Sources/Core/Parser.swift"),
            None
        );
        for (short, body) in [
            ("testWith", "func testWith(value: Int) {}"),
            ("testParse", "static func testParse() {}"),
            ("testParse", "class func testParse() {}"),
            ("testParse", "private func testParse() {}"),
            ("testParse", "fileprivate func testParse() {}"),
            ("makeParser", "func makeParser() {}"),
        ] {
            let name = format!("ParserTests.{short}");
            assert_eq!(names("method", &name, body, TESTS), None, "{body}");
        }
        // No parsable declaration: trust the `test*` name (a filter matching nothing is harmless).
        assert_eq!(
            names("method", "testLegacy()", "", TESTS),
            one("testLegacy")
        );
    }

    #[test]
    fn test_bearing_types_select_their_whole_suite() {
        let case = "final class ParserTests: XCTestCase {\n    func helper() {}\n}";
        assert_eq!(
            names("class", "ParserTests", case, "Sources/Odd.swift"),
            one("ParserTests")
        );
        let suite = "@Suite(\"Math\") struct MathSuite {\n    func helper() {}\n}";
        assert_eq!(names("struct", "MathSuite", suite, TESTS), one("MathSuite"));
        let holder = "struct Checks {\n    @Test func adds() {}\n}";
        assert_eq!(names("struct", "Checks", holder, TESTS), one("Checks"));
        let ext = "extension ParserTests {\n    func testExtra() {}\n}";
        assert_eq!(
            names("extension", "ParserTests", ext, TESTS),
            one("ParserTests")
        );
        // `XCTestCaseHelpers` is not `XCTestCase`; a plain model type is no test.
        let lookalike = "class Helper: XCTestCaseHelpers {}";
        assert_eq!(
            names("class", "Helper", lookalike, "Sources/Helper.swift"),
            None
        );
        assert_eq!(
            names("struct", "Point", "struct Point { var x: Int }", TESTS),
            None
        );
    }

    #[test]
    fn swift_filters_match_xctest_and_swift_testing_specifiers() {
        assert_eq!(
            swift_filter_regex("ParserTests.testParse"),
            "ParserTests[./]testParse"
        );
        assert_eq!(
            swift_filter_regex("Outer.Inner.check"),
            "Outer[./]Inner[./]check"
        );
        assert_eq!(swift_filter_regex("parsesEmpty"), "parsesEmpty");
        let names: BTreeSet<String> = ["ParserTests.testParse", "parsesEmpty", "MathSuite"]
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(
            runner_filter_args("swift", &names),
            ["--filter", "MathSuite|ParserTests[./]testParse|parsesEmpty"]
        );
    }

    #[test]
    fn swift_test_paths_and_manifests() {
        for (path, test) in [
            (TESTS, true),
            ("Tests/CoreTests/Fixtures.swift", true),
            ("App/AppTests/LoginTests.swift", true),
            ("App/UITests/Flow.swift", true),
            ("Sources/Core/ParserTest.swift", true),
            ("Sources/Core/Parser.swift", false),
            ("Sources/Core/Contest.swift", false),
            ("Sources/Testing/Parser.swift", false),
        ] {
            assert_eq!(is_test_path(path), test, "{path}");
        }
        assert!(is_fallback_path("Package.swift"));
        assert!(!is_fallback_path(TESTS));
    }

    #[test]
    fn impact_plan_selects_only_reachable_swift_tests_with_a_swift_filter() {
        let syms = vec![
            swift(
                "parse",
                "function",
                "parse",
                "func parse(_ s: String) -> Int? { Int(s) }",
                &[],
            ),
            swift(
                "format",
                "function",
                "format",
                "func format(_ i: Int) -> String { \"\" }",
                &[],
            ),
            swift(
                "t_parse",
                "method",
                "ParserTests.testParse",
                "func testParse() {\n    XCTAssertEqual(parse(\"1\"), 1)\n}",
                &["parse"],
            ),
            swift(
                "t_empty",
                "function",
                "parsesEmpty",
                "@Test func parsesEmpty() {\n    #expect(parse(\"\") == nil)\n}",
                &["parse"],
            ),
            swift(
                "t_format",
                "method",
                "ParserTests.testFormat",
                "func testFormat() {\n    XCTAssertEqual(format(1), \"1\")\n}",
                &["format"],
            ),
        ];
        let mut snap = Snapshot::default();
        for (cid, path) in [("c_src", "Sources/Core/Parser.swift"), ("c_test", TESTS)] {
            let mut c = Container::new(cid, "swift", "module", path, false);
            c.members = syms
                .iter()
                .filter(|s| s.container_id == cid)
                .map(|s| s.symbol_id.clone())
                .collect();
            c.rehash();
            snap.containers.insert(cid.to_string(), c);
        }
        for s in syms {
            snap.symbols.insert(s.symbol_id.clone(), s);
        }
        snap.compute_id();
        let snap_id = snap.snapshot_id.clone();
        let store = MemoryStore::init_with_root(snap, "main").0;
        let seeds: BTreeSet<String> = std::iter::once("parse".to_string()).collect();
        let plan = find_impacted_tests(
            &store,
            &SidecarConventions,
            &snap_id,
            &seeds,
            &BTreeSet::new(),
        )
        .unwrap();
        assert!(!plan.fallback_to_full, "{plan:?}");
        let ids: Vec<&str> = plan.tests.iter().map(|t| t.symbol_id.as_str()).collect();
        assert_eq!(ids, ["t_parse", "t_empty"]);
        assert!(
            plan.tests
                .iter()
                .all(|t| t.runner == "swift" && t.depth == 1)
        );
        assert_eq!(
            plan.suggested_filters["swift"],
            ["--filter", "ParserTests[./]testParse|parsesEmpty"]
        );
    }
}

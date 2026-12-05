use super::{
    DefaultFilter, MAX_FILTER_BYTES, MAX_FILTER_TESTS, cargo_package_of, mini_regex, package_name,
    parse_negated_names, scope_to_packages,
};
use crate::cargo_manifest::CargoManifest;
use crate::runner_impact::{ImpactTestPlan, ImpactedTest, is_fallback_path, runner_filter_args};
use crate::runner_port::{apply_impact_plan, apply_impact_plan_in, test_runner_kind};
use crate::test_runner::{ScratchDir, TestRunSpec};
use std::collections::BTreeSet;
use std::fs;

fn spec(command: &str, args: &[&str]) -> TestRunSpec {
    TestRunSpec::new(
        command,
        args.iter().map(|arg| (*arg).into()).collect(),
        None,
        None,
    )
}

fn test(path: &str, name: &str) -> ImpactedTest {
    ImpactedTest {
        path: path.into(),
        runner: "cargo".into(),
        name: name.into(),
        filters: vec![name.into()],
        symbol_id: name.into(),
        container_id: path.into(),
        kind: "function".into(),
        language: "rust".into(),
        depth: 1,
    }
}

fn plan(tests: Vec<ImpactedTest>) -> ImpactTestPlan {
    ImpactTestPlan {
        tests,
        ..ImpactTestPlan::default()
    }
}

/// A two-crate workspace: `crates/a` (package `alpha`) and `crates/b` (package `beta`).
fn workspace() -> ScratchDir {
    let dir = ScratchDir::create().unwrap();
    let root = dir.path();
    fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = [\"crates/*\"]\n",
    )
    .unwrap();
    for (dir, name) in [("crates/a", "alpha"), ("crates/b", "beta")] {
        fs::create_dir_all(root.join(dir).join("src")).unwrap();
        fs::create_dir_all(root.join(dir).join("tests")).unwrap();
        fs::write(
            root.join(dir).join("Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\" # the crate\nversion.workspace = true\n\n\
                 [dependencies]\nname = {{ path = \"x\" }}\n"
            ),
        )
        .unwrap();
    }
    dir
}

#[test]
fn recognizes_cargo_nextest_run_and_its_aliases() {
    for (program, args) in [
        ("cargo", &["nextest", "run"][..]),
        ("cargo", &["nextest", "r", "--workspace"][..]),
        ("cargo", &["+nightly", "--locked", "nextest", "run"][..]),
        ("cargo-nextest", &["nextest", "run"][..]),
        ("cargo-nextest", &["run"][..]),
        ("cargo-nextest.exe", &["r"][..]),
    ] {
        assert_eq!(
            test_runner_kind(&spec(program, args)),
            Some("nextest"),
            "{program} {args:?}"
        );
    }
    assert_eq!(test_runner_kind(&spec("cargo", &["test"])), Some("cargo"));
    assert_eq!(
        test_runner_kind(&spec("cargo", &["nextest", "list"])),
        None,
        "`nextest list` runs no tests"
    );
    assert_eq!(test_runner_kind(&spec("cargo", &["build"])), None);
}

#[test]
fn filterset_matches_whole_names_at_any_module_depth() {
    let names: BTreeSet<String> = ["merges_clean", "a.b"].map(String::from).into();
    assert_eq!(
        runner_filter_args("nextest", &names),
        ["-E", r"test(/^(.*::)?(a\.b|merges_clean)$/)"]
    );
}

#[test]
fn narrows_with_one_anchored_filterset_and_keeps_harness_flags() {
    let plan = plan(vec![
        test("crates/a/src/lib.rs", "parses"),
        test("crates/a/tests/it.rs", "round_trips"),
    ]);
    let (narrowed, impact) = apply_impact_plan(
        spec(
            "cargo",
            &["nextest", "run", "--profile", "fast", "--", "--nocapture"],
        ),
        &plan,
    );
    assert_eq!(
        narrowed.args,
        [
            "nextest",
            "run",
            "--profile",
            "fast",
            "-E",
            r"test(/^(.*::)?(parses|round_trips)$/)",
            "--",
            "--nocapture"
        ],
        "{impact:?}"
    );
    assert_eq!(
        impact.tests,
        Some(vec!["parses".to_string(), "round_trips".to_string()])
    );
    assert!(impact.note.unwrap().contains("impacted `nextest`"));
}

#[test]
fn workspace_runs_are_replaced_by_the_owning_packages() {
    let dir = workspace();
    let plan = plan(vec![
        test("crates/b/tests/it.rs", "beta_works"),
        test("crates/a/src/deep/mod.rs", "alpha_works"),
        test("crates/b/src/lib.rs", "beta_unit"),
    ]);
    let (narrowed, impact) = apply_impact_plan_in(
        spec("cargo", &["nextest", "run", "--workspace", "--locked"]),
        &plan,
        Some(dir.path()),
    );
    assert_eq!(
        narrowed.args,
        [
            "nextest",
            "run",
            "-p",
            "alpha",
            "-p",
            "beta",
            "--locked",
            "-E",
            r"test(/^(.*::)?(alpha_works|beta_unit|beta_works)$/)"
        ],
        "{impact:?}"
    );
    assert!(impact.note.unwrap().contains("in 2 package(s)"));
    let (all, _) = apply_impact_plan_in(
        spec("cargo", &["nextest", "r", "--all"]),
        &plan,
        Some(dir.path()),
    );
    assert_eq!(&all.args[2..6], ["-p", "alpha", "-p", "beta"]);
}

#[test]
fn unmapped_tests_or_explicit_selection_keep_the_workspace() {
    let dir = workspace();
    // `tests/top.rs` sits under the virtual workspace manifest: no package owns it.
    let unmapped = plan(vec![
        test("crates/a/src/lib.rs", "alpha_works"),
        test("tests/top.rs", "top_level"),
    ]);
    let (narrowed, _) = apply_impact_plan_in(
        spec("cargo", &["nextest", "run", "--workspace"]),
        &unmapped,
        Some(dir.path()),
    );
    assert_eq!(&narrowed.args[..3], ["nextest", "run", "--workspace"]);
    assert_eq!(narrowed.args[3], "-E");
    let mapped = plan(vec![test("crates/a/src/lib.rs", "alpha_works")]);
    for selection in [
        &["--workspace", "--exclude", "beta"][..],
        &["--workspace", "--lib"][..],
        &["--workspace", "--package=alpha"][..],
    ] {
        let mut args = vec!["nextest", "run"];
        args.extend(selection);
        let (narrowed, _) = apply_impact_plan_in(spec("cargo", &args), &mapped, Some(dir.path()));
        assert!(
            narrowed.args.iter().any(|a| a == "--workspace"),
            "{selection:?}: {:?}",
            narrowed.args
        );
        assert!(narrowed.args.iter().any(|a| a == "-E"));
    }
    // Without a root, nothing is resolved: only the filterset is added.
    let (rootless, _) =
        apply_impact_plan(spec("cargo", &["nextest", "run", "--workspace"]), &mapped);
    assert_eq!(&rootless.args[..3], ["nextest", "run", "--workspace"]);
}

#[test]
fn existing_filters_and_underivable_names_fall_back_to_the_full_command() {
    let plan_ok = plan(vec![test("crates/a/src/lib.rs", "works")]);
    for args in [
        &["nextest", "run", "-E", "test(=x)"][..],
        &["nextest", "run", "-Etest(=x)"][..],
        &["nextest", "run", "--filterset=test(=x)"][..],
        &["nextest", "run", "some_name"][..],
        &["nextest", "run", "--", "some_name"][..],
        &["nextest", "run", "--", "--exact", "x"][..],
    ] {
        let original = spec("cargo", args);
        let (narrowed, impact) = apply_impact_plan(original.clone(), &plan_ok);
        assert_eq!(narrowed.args, original.args, "{args:?}");
        assert!(impact.tests.is_none(), "{args:?}");
        assert!(impact.note.unwrap().contains("FULL command"));
    }
    // Option values and `--skip <pattern>` are not name filters.
    let (narrowed, impact) = apply_impact_plan(
        spec(
            "cargo",
            &["nextest", "run", "-p", "alpha", "--", "--skip", "slow"],
        ),
        &plan_ok,
    );
    assert!(impact.tests.is_some(), "{impact:?}");
    assert_eq!(narrowed.args[4], "-E");
    assert!(
        !narrowed.args.iter().any(|a| a.starts_with("--no-tests")),
        "a narrowed run that matches nothing must fail, never warn: {:?}",
        narrowed.args
    );
    let (narrowed, _) = apply_impact_plan(
        spec("cargo", &["nextest", "run", "--no-tests", "fail"]),
        &plan_ok,
    );
    assert_eq!(
        narrowed.args[..5],
        ["nextest", "run", "--no-tests", "fail", "-E"]
    );
    let mut nameless = test("crates/a/src/lib.rs", "macro_tests");
    nameless.filters.clear();
    let (narrowed, impact) = apply_impact_plan(
        spec("cargo", &["nextest", "run"]),
        &plan(vec![plan_ok.tests[0].clone(), nameless]),
    );
    assert_eq!(narrowed.args, ["nextest", "run"]);
    assert!(impact.note.unwrap().contains("cannot derive filters"));
}

#[test]
fn empty_impact_and_fallback_plans_run_the_full_command() {
    let (narrowed, impact) =
        apply_impact_plan(spec("cargo", &["nextest", "run"]), &plan(Vec::new()));
    assert_eq!(narrowed.args, ["nextest", "run"]);
    assert!(impact.note.unwrap().contains("no impacted `nextest` tests"));
    let fallback = ImpactTestPlan {
        fallback_to_full: true,
        fallback_reason: Some("`Cargo.toml` changed".into()),
        ..plan(vec![test("crates/a/src/lib.rs", "works")])
    };
    let (narrowed, impact) = apply_impact_plan(spec("cargo", &["nextest", "run"]), &fallback);
    assert_eq!(narrowed.args, ["nextest", "run"]);
    assert!(impact.note.unwrap().contains("`Cargo.toml` changed"));
}

#[test]
fn nextest_config_is_a_global_input() {
    assert!(is_fallback_path(".config/nextest.toml"));
    assert!(is_fallback_path("sub/.config/nextest.toml"));
    assert!(is_fallback_path("crates/a/Cargo.toml"));
    assert!(is_fallback_path("rust-toolchain.toml"));
    assert!(!is_fallback_path(".config/other.toml"));
    assert!(!is_fallback_path("crates/a/src/lib.rs"));
}

#[test]
fn package_names_come_from_the_nearest_manifest() {
    let dir = workspace();
    let root = dir.path();
    assert_eq!(
        cargo_package_of(root, "crates/a/src/x/y.rs").as_deref(),
        Some("alpha")
    );
    assert_eq!(
        cargo_package_of(root, "crates/b/tests/it.rs").as_deref(),
        Some("beta")
    );
    assert_eq!(cargo_package_of(root, "tests/top.rs"), None);
    // A nested, separate workspace (its own `[workspace]`) is not a member.
    fs::create_dir_all(root.join("tools/own/src")).unwrap();
    fs::write(
        root.join("tools/own/Cargo.toml"),
        "[package]\nname = \"own\"\n\n[workspace]\n",
    )
    .unwrap();
    assert_eq!(cargo_package_of(root, "tools/own/src/lib.rs"), None);
    assert_eq!(cargo_package_of(root, "../crates/a/src/lib.rs"), None);
    assert_eq!(cargo_package_of(root, "/crates/a/src/lib.rs"), None);
    let name = |text: &str| package_name(&CargoManifest::parse(text).unwrap());
    assert_eq!(
        name("[package]\nname = 'single'\n").as_deref(),
        Some("single"),
        "literal strings are TOML strings too"
    );
    assert_eq!(
        name("[lib]\nname = \"lib\"\n[package]\nname=\"p-1_x\"\n").as_deref(),
        Some("p-1_x")
    );
    assert_eq!(
        name("[package]\n# name = \"commented\"\nname = \"\"\"real\"\"\"\n").as_deref(),
        Some("real"),
        "comments and multi-line strings are parsed, not line-split"
    );
    assert_eq!(name("[package]\nname = \"bad name\"\n"), None);
    assert_eq!(name("[workspace]\nmembers = []\n"), None);
    // A manifest that is not valid TOML owns its files but names no package.
    fs::create_dir_all(root.join("crates/broken/src")).unwrap();
    fs::write(
        root.join("crates/broken/Cargo.toml"),
        "[package\nname = \"x\"",
    )
    .unwrap();
    assert_eq!(cargo_package_of(root, "crates/broken/src/lib.rs"), None);
}

#[test]
fn scope_to_packages_replaces_only_unscoped_workspace_runs() {
    let packages: BTreeSet<String> = ["beta", "alpha"].map(String::from).into();
    let scoped = scope_to_packages(
        &spec(
            "cargo",
            &["nextest", "run", "--workspace", "--", "--nocapture"],
        ),
        &packages,
    )
    .unwrap();
    assert_eq!(
        scoped.args,
        [
            "nextest",
            "run",
            "-p",
            "alpha",
            "-p",
            "beta",
            "--",
            "--nocapture"
        ]
    );
    let cargo = scope_to_packages(&spec("cargo", &["test", "--all"]), &packages).unwrap();
    assert_eq!(cargo.args, ["test", "-p", "alpha", "-p", "beta"]);
    assert!(scope_to_packages(&spec("cargo", &["nextest", "run"]), &packages).is_none());
    assert!(
        scope_to_packages(
            &spec("cargo", &["nextest", "run", "--workspace", "-p", "x"]),
            &packages
        )
        .is_none()
    );
    assert!(scope_to_packages(&spec("npm", &["test"]), &packages).is_none());
    assert!(
        scope_to_packages(
            &spec("cargo", &["nextest", "run", "--workspace"]),
            &BTreeSet::new()
        )
        .is_none()
    );
}

/// `[profile.default] default-filter = "not test(/_benchmark($|_on_)/)"` (SACE's own) plus a
/// `ci` profile without one and an `opaque` profile SACE cannot evaluate.
fn workspace_with_profiles() -> ScratchDir {
    let dir = workspace();
    fs::create_dir_all(dir.path().join(".config")).unwrap();
    fs::write(
        dir.path().join(".config/nextest.toml"),
        "[profile.default]\ndefault-filter = \"not test(/_benchmark($|_on_)/)\"\n\
         [profile.ci]\ndefault-filter = \"all()\"\n\
         [profile.opaque]\ndefault-filter = \"not package(beta)\"\n",
    )
    .unwrap();
    dir
}

#[test]
fn only_tests_the_profile_excludes_may_make_an_empty_run() {
    let dir = workspace_with_profiles();
    let root = Some(dir.path());
    let mixed = plan(vec![
        test("crates/a/src/lib.rs", "merge_benchmark"),
        test("crates/a/src/lib.rs", "works"),
    ]);
    let (narrowed, impact) = apply_impact_plan_in(spec("cargo", &["nextest", "run"]), &mixed, root);
    assert_eq!(
        narrowed.args,
        ["nextest", "run", "-E", r"test(/^(.*::)?(works)$/)"],
        "{impact:?}"
    );
    assert!(
        impact
            .note
            .unwrap()
            .contains("1 excluded by the `default` profile")
    );
    let benches = plan(vec![
        test("crates/a/src/lib.rs", "merge_benchmark"),
        test("crates/a/src/lib.rs", "load_benchmark_on_big_repo"),
    ]);
    let (narrowed, impact) =
        apply_impact_plan_in(spec("cargo", &["nextest", "run"]), &benches, root);
    assert_eq!(&narrowed.args[..3], ["nextest", "run", "--no-tests=warn"]);
    assert!(
        impact
            .note
            .unwrap()
            .contains("all excluded by the `default` profile")
    );
    // A profile running everything, or a filter SACE cannot evaluate: nothing is assumed
    // excluded, and an empty run fails.
    for profile in ["ci", "opaque"] {
        let (narrowed, _) = apply_impact_plan_in(
            spec("cargo", &["nextest", "run", "--profile", profile]),
            &benches,
            root,
        );
        assert!(
            !narrowed.args.iter().any(|a| a.starts_with("--no-tests")),
            "{profile}: {:?}",
            narrowed.args
        );
        assert!(
            narrowed
                .args
                .last()
                .unwrap()
                .contains("load_benchmark_on_big_repo"),
            "{profile}"
        );
    }
    // An explicit `--config-file` may define other profiles: opaque too.
    let (narrowed, _) = apply_impact_plan_in(
        spec("cargo", &["nextest", "run", "--config-file", "x.toml"]),
        &benches,
        root,
    );
    assert!(!narrowed.args.iter().any(|a| a.starts_with("--no-tests")));
}

#[test]
fn default_filters_parse_only_negated_name_matchers() {
    let excludes = |filter: &str, name: &str| {
        let filter = DefaultFilter {
            profile: "p".into(),
            excluded: parse_negated_names(filter).unwrap(),
        };
        filter.excludes(name)
    };
    assert!(excludes("not test(/_benchmark($|_on_)/)", "x_benchmark"));
    assert!(excludes(
        "not test(/_benchmark($|_on_)/)",
        "x_benchmark_on_y"
    ));
    assert!(!excludes("not test(/_benchmark($|_on_)/)", "x_benchmarks"));
    assert!(excludes("!test(slow)", "very_slow_one"));
    assert!(excludes("not (test(~slow) | test(e2e))", "x_e2e"));
    assert!(!excludes("not (test(~slow) | test(e2e))", "fast"));
    for opaque in [
        "all()",
        "test(x)",
        "not test(=exact)",
        "not test(/^anchored/)",
        "not test(#glob*)",
        "not package(p)",
        "not test(a) | test(b)",
        "not (test(a) & test(b))",
        "not test(/[ab]/)",
        "not test(/a{2}/)",
        "not (test(a)",
    ] {
        assert!(parse_negated_names(opaque).is_none(), "{opaque}");
    }
}

#[test]
fn mini_regex_matches_the_supported_subset() {
    let m = |re: &str, text: &str| mini_regex::is_match(&mini_regex::parse(re).unwrap(), text);
    assert!(m("a.c", "xabcx"));
    assert!(m("^ab+c?$", "abbb"));
    assert!(!m("^ab+c?$", "ac"));
    assert!(m(r"v\d+\.\d", "v12.3"));
    assert!(m("(?:foo|bar)_\\w*$", "x_bar_baz"));
    assert!(m("a*?b", "b"));
    assert!(!m("(x|y)z", "xy"));
    assert!(mini_regex::parse("(unclosed").is_none());
    assert!(mini_regex::parse("closed)").is_none());
    assert!(mini_regex::parse("*lead").is_none());
    assert!(mini_regex::parse(r"\q").is_none());
}

#[test]
fn oversized_filtersets_fall_back_to_the_owning_packages() {
    let dir = workspace();
    let many: Vec<ImpactedTest> = (0..=MAX_FILTER_TESTS)
        .map(|i| test("crates/b/tests/it.rs", &format!("case_{i}")))
        .collect();
    let (narrowed, impact) = apply_impact_plan_in(
        spec("cargo", &["nextest", "run", "--workspace"]),
        &plan(many.clone()),
        Some(dir.path()),
    );
    assert_eq!(
        narrowed.args,
        ["nextest", "run", "-p", "beta"],
        "{impact:?}"
    );
    assert_eq!(
        impact.tests.as_ref().map(Vec::len),
        Some(MAX_FILTER_TESTS + 1)
    );
    assert!(impact.note.unwrap().contains("exceed one filterset"));
    // Few names but one huge filterset: the byte cap applies too.
    let long: Vec<ImpactedTest> = (0..3)
        .map(|i| {
            test(
                "crates/a/src/lib.rs",
                &format!("{}{i}", "n".repeat(MAX_FILTER_BYTES / 2)),
            )
        })
        .collect();
    let (narrowed, _) = apply_impact_plan_in(
        spec("cargo", &["nextest", "run", "--workspace"]),
        &plan(long),
        Some(dir.path()),
    );
    assert_eq!(narrowed.args, ["nextest", "run", "-p", "alpha"]);
    // Without packages to scope to, the FULL command runs.
    let (narrowed, impact) = apply_impact_plan(
        spec("cargo", &["nextest", "run", "--workspace"]),
        &plan(many),
    );
    assert_eq!(narrowed.args, ["nextest", "run", "--workspace"]);
    assert!(impact.tests.is_none());
    assert!(
        impact
            .note
            .unwrap()
            .contains("exceed one nextest filterset")
    );
}

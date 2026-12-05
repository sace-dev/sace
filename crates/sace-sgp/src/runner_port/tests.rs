use super::{apply_impact_plan, apply_in_suite, test_runner_kind};
use crate::repo_config::{LocalConfig, RepoConfig};
use crate::runner_impact::{ImpactTestPlan, ImpactedTest};
use crate::test_runner::{ScratchDir, TestRunSpec};
use std::fs;

fn spec(command: &str, args: &[&str]) -> TestRunSpec {
    TestRunSpec::new(
        command,
        args.iter().map(|arg| (*arg).into()).collect(),
        None,
        None,
    )
}

fn test(path: &str, runner: &str, name: &str) -> ImpactedTest {
    ImpactedTest {
        path: path.into(),
        runner: runner.into(),
        name: name.into(),
        filters: vec![name.into()],
        symbol_id: name.into(),
        container_id: path.into(),
        kind: "test".into(),
        language: String::new(),
        depth: 1,
    }
}

#[test]
fn launcher_parser_locates_the_runner_under_nested_wrappers() {
    for (program, args, expected) in [
        (
            "env.exe",
            &["CI=1", "uv", "run", "py.exe", "-m", "pytest"][..],
            "pytest",
        ),
        ("poetry", &["run", "pytest"][..], "pytest"),
        ("hatch", &["run", "pytest"][..], "pytest"),
        (
            "npx.cmd",
            &["--yes", "playwright", "test"][..],
            "playwright",
        ),
        ("pnpm.cmd", &["exec", "jest"][..], "jest"),
        ("bun.exe", &["x", "vitest", "run"][..], "vitest"),
        ("cargo.exe", &["+stable", "--locked", "t"][..], "cargo"),
        ("vendor\\bin\\phpunit.bat", &[][..], "phpunit"),
    ] {
        assert_eq!(test_runner_kind(&spec(program, args)), Some(expected));
    }
}

#[test]
fn pytest_intersects_the_callers_keyword_expression_with_impact() {
    let plan = ImpactTestPlan {
        tests: vec![test("backend/tests.py", "pytest", "test_happy")],
        ..ImpactTestPlan::default()
    };
    let (narrowed, impact) =
        apply_impact_plan(spec("uv", &["run", "pytest", "-k", "not slow"]), &plan);
    assert_eq!(
        narrowed.args,
        ["run", "pytest", "-k", "(not slow) and (test_happy)"]
    );
    assert!(impact.tests.is_some());
}

#[test]
fn suite_resolves_the_package_script_in_its_cwd_and_scopes_test_files() {
    let root = ScratchDir::create().unwrap();
    let root = root.path();
    fs::create_dir(root.join("frontend")).unwrap();
    fs::write(
        root.join("package.json"),
        r#"{"scripts":{"test":"eslint"}}"#,
    )
    .unwrap();
    fs::write(
        root.join("frontend/package.json"),
        r#"{"scripts":{"test":"vitest run"}}"#,
    )
    .unwrap();
    let config = RepoConfig::parse(
        r#"
        [tests.web]
        command = ["npm", "test"]
        cwd = "frontend"
        match = ["frontend/unit/**/*.ts"]
    "#,
    )
    .unwrap();
    let suite = config.resolve_suite("web", None).unwrap();
    let mut command = spec("npm", &["test"]);
    command.cwd.clone_from(&suite.cwd);
    let plan = ImpactTestPlan {
        tests: vec![
            test("frontend/unit/custom.ts", "node", "kept"),
            test("frontend/e2e/browser.spec.ts", "node", "excluded"),
            test("other/unit/custom.ts", "node", "elsewhere"),
        ],
        ..ImpactTestPlan::default()
    };
    let (narrowed, impact) = apply_in_suite(command, &plan, Some(root), Some(&suite));
    assert_eq!(
        narrowed.args,
        ["test", "--", "unit/custom.ts"],
        "{impact:?}"
    );
}

#[test]
fn local_config_can_replace_the_suite_runner_and_argument_template() {
    let config = RepoConfig::parse(
        r#"
        [tests.unit]
        command = ["wrapper"]
        match = ["test/**/*.ts"]
        runner = "vitest"
        narrow = { files = "{files}", names = ["-t", "{names_regex}"] }
    "#,
    )
    .unwrap();
    let local = LocalConfig::parse(
        r#"
        [tests.unit]
        runner = "bun"
        narrow = { files = "{files}", names = ["--name", "{names_regex}"] }
    "#,
    )
    .unwrap();
    let suite = config.resolve_suite("unit", Some(&local)).unwrap();
    assert_eq!(suite.runner.as_deref(), Some("bun"));
    let plan = ImpactTestPlan {
        tests: vec![test("test/math.ts", "node", "add (fast)")],
        ..ImpactTestPlan::default()
    };
    let (narrowed, impact) = apply_in_suite(spec("wrapper", &[]), &plan, None, Some(&suite));
    assert_eq!(narrowed.args, ["./test/math.ts", "--name", r"add \(fast\)"]);
    assert!(impact.tests.is_some());
}

#[test]
fn bun_keeps_an_existing_name_filter_while_narrowing_files() {
    let plan = ImpactTestPlan {
        tests: vec![test("src/math.test.ts", "node", "2+2")],
        ..ImpactTestPlan::default()
    };
    let (narrowed, impact) = apply_impact_plan(spec("bun", &["test", "-t", "fast"]), &plan);
    assert_eq!(narrowed.args, ["test", "-t", "fast", "./src/math.test.ts"]);
    assert!(impact.tests.is_some());
}

#[test]
fn phpunit_intersection_matches_a_namespaced_test_after_the_prefix() {
    let plan = ImpactTestPlan {
        tests: vec![test(
            "tests/Unit/FooTest.php",
            "phpunit",
            r"Tests\Unit\FooTest::testBar",
        )],
        ..ImpactTestPlan::default()
    };
    let (narrowed, _) = apply_impact_plan(spec("phpunit", &["--filter", "Unit"]), &plan);
    assert_eq!(
        narrowed.args,
        [
            "--filter",
            r"/^(?=.*Unit).*(?:Tests\\Unit\\FooTest::testBar)/i"
        ]
    );
}

#[test]
fn name_filters_keep_impacted_tests_outside_suite_cwd_and_match() {
    let config = RepoConfig::parse(
        r#"
        [tests.workspace]
        command = ["cargo", "test", "--workspace", "--", "--test-threads", "1"]
        cwd = "crates/x"
        match = ["crates/x/**/*.rs"]
    "#,
    )
    .unwrap();
    let suite = config.resolve_suite("workspace", None).unwrap();
    let mut command = spec(
        "cargo",
        &["test", "--workspace", "--", "--test-threads", "1"],
    );
    command.cwd.clone_from(&suite.cwd);
    let plan = ImpactTestPlan {
        tests: vec![
            test("crates/x/src/lib.rs", "cargo", "test_x"),
            test("crates/y/src/lib.rs", "cargo", "test_y"),
        ],
        ..ImpactTestPlan::default()
    };
    let (result, impact) = apply_in_suite(command, &plan, None, Some(&suite));
    assert_eq!(
        result.args,
        [
            "test",
            "--workspace",
            "--",
            "--test-threads",
            "1",
            "test_x",
            "test_y"
        ],
        "{impact:?}"
    );

    let mut pytest = spec("pytest", &["../shared/tests"]);
    pytest.cwd = Some("app".into());
    let plan = ImpactTestPlan {
        tests: vec![test("shared/tests/test_common.py", "pytest", "test_common")],
        ..ImpactTestPlan::default()
    };
    let (result, impact) = apply_impact_plan(pytest, &plan);
    assert_eq!(
        result.args,
        ["../shared/tests", "-k", "test_common"],
        "{impact:?}"
    );
}

#[test]
fn configured_bun_isolate_suite_narrows() {
    let config = RepoConfig::parse(
        r#"
        [tests.frontend]
        command = ["bun", "test", "--isolate"]
    "#,
    )
    .unwrap();
    let suite = config.resolve_suite("frontend", None).unwrap();
    let plan = ImpactTestPlan {
        tests: vec![test("src/math_spec.ts", "node", "adds")],
        ..ImpactTestPlan::default()
    };
    let (narrowed, impact) = apply_in_suite(
        spec("bun", &["test", "--isolate"]),
        &plan,
        None,
        Some(&suite),
    );
    assert_eq!(
        narrowed.args,
        ["test", "--isolate", "./src/math_spec.ts", "-t", "adds"],
        "{impact:?}"
    );
}

#[test]
fn jest_deno_and_playwright_use_their_own_file_arguments() {
    for (runner, file, expected) in [
        (
            "jest",
            "qa/spec.js",
            &["--runTestsByPath", "./qa/spec.js"][..],
        ),
        ("deno", "qa/test.ts", &["test", "./qa/test.ts"]),
        ("playwright", "qa/a.spec.ts", &["test", r"qa\/a\.spec\.ts"]),
    ] {
        let plan = ImpactTestPlan {
            tests: vec![test(file, "node", "works")],
            ..ImpactTestPlan::default()
        };
        let args = if runner == "jest" {
            &[][..]
        } else {
            &["test"][..]
        };
        let (narrowed, impact) = apply_impact_plan(spec(runner, args), &plan);
        assert_eq!(narrowed.args, expected, "{impact:?}");
    }
}

#[test]
fn discovery_overrides_fall_back_and_standard_vitest_config_still_narrows() {
    let fixture = ScratchDir::create().unwrap();
    let root = fixture.path();
    let plan = ImpactTestPlan {
        tests: vec![test("qa/a.test.ts", "node", "works")],
        ..ImpactTestPlan::default()
    };
    let run = |command| apply_in_suite(spec(command, &[]), &plan, Some(root), None).1;
    let config = root.join("vite.config.ts");
    fs::write(&config, "export default { test: { globals: true } }").unwrap();
    assert!(run("vitest").tests.is_some());
    fs::write(
        &config,
        "export default { test: { include: ['qa/**/*.ts'] } }",
    )
    .unwrap();
    assert!(
        run("vitest")
            .note
            .unwrap()
            .contains("change test discovery")
    );
    fs::write(
        root.join("jest.config.js"),
        "module.exports = { preset: 'ts-jest', testEnvironment: 'node' }",
    )
    .unwrap();
    assert!(
        run("jest").tests.is_some(),
        "standard jest preset config must narrow without explicit suite match globs (#222 M3)"
    );
    fs::write(
        root.join("jest.config.js"),
        "module.exports = { testMatch: ['qa/**'] }",
    )
    .unwrap();
    assert!(run("jest").note.unwrap().contains("change test discovery"));
    let pw_plan = ImpactTestPlan {
        tests: vec![test("tests/login.spec.ts", "node", "logs in")],
        ..ImpactTestPlan::default()
    };
    let run_pw = || apply_in_suite(spec("playwright", &["test"]), &pw_plan, Some(root), None).1;
    let pw_cfg = root.join("playwright.config.ts");
    fs::write(
        &pw_cfg,
        "export default { testDir: './tests', use: { baseURL: 'http://localhost:3000' }, projects: [{ name: 'chromium' }] };",
    )
    .unwrap();
    assert!(
        run_pw().tests.is_some(),
        "standard playwright.config.ts must narrow without explicit suite match globs (#222 M3)"
    );
    fs::write(&pw_cfg, "export default { testMatch: /.*\\.e2e\\.ts/ };").unwrap();
    assert!(run_pw().note.unwrap().contains("change test discovery"));
    fs::write(
        root.join("pytest.ini"),
        "[pytest]\npython_files = specs_*.py",
    )
    .unwrap();
    assert!(
        run("pytest")
            .note
            .unwrap()
            .contains("change test discovery")
    );
}

#[test]
fn package_scripts_can_invoke_a_runner_through_pnpm_or_yarn() {
    let fixture = ScratchDir::create().unwrap();
    let root = fixture.path();
    let plan = ImpactTestPlan {
        tests: vec![test("qa/a.test.ts", "node", "works")],
        ..ImpactTestPlan::default()
    };
    for manager in ["pnpm", "yarn"] {
        fs::write(
            root.join("package.json"),
            format!(r#"{{"scripts":{{"test":"{manager} vitest"}}}}"#),
        )
        .unwrap();
        let (result, impact) = apply_in_suite(spec("npm", &["test"]), &plan, Some(root), None);
        assert_eq!(result.args, ["test", "--", "qa/a.test.ts"], "{impact:?}");
    }
}

#[test]
fn unknown_runner_names_are_rejected_in_committed_and_local_config() {
    let config = r#"[tests.unit]
        command = ["wrapper"]
        runner = "typo"
        narrow = { files = "{files}" }
    "#;
    assert!(RepoConfig::parse(config).is_err());
    assert!(LocalConfig::parse(config).is_err());
}

#[test]
fn bun_selects_files_and_escapes_test_names() {
    let plan = ImpactTestPlan {
        tests: vec![test("src/math.test.ts", "node", "2+2")],
        ..ImpactTestPlan::default()
    };
    let (narrowed, impact) = apply_impact_plan(spec("bun", &["test"]), &plan);
    assert_eq!(narrowed.args, ["test", "./src/math.test.ts", "-t", r"2\+2"]);
    assert!(impact.tests.is_some());
}

//! Zero-config test discovery (#298): the suites a checkout WITHOUT `sace.toml` `[tests.*]`
//! obviously has, from the root-level markers of every ecosystem (a polyglot repository gets one
//! suite per ecosystem). Each [`RunnerBackend::detect`] calls one function here; an explicit
//! `[tests.*]` table in `sace.toml` always wins ([`discover_test_suites`]).
//!
//! | marker | suite |
//! |---|---|
//! | `Cargo.toml` | `cargo nextest run --workspace` when `cargo-nextest` resolves, else `cargo test --workspace` |
//! | `vitest.config.*` / a `vitest` dependency | `<exec> vitest run` |
//! | `jest.config.*` / a `jest` dependency or key | `<exec> jest` |
//! | `playwright.config.*` | `<exec> playwright test` |
//! | `nx.json` | `<exec> nx run-many -t test` |
//! | `bun.lock` / `bun.lockb` / `bunfig.toml` (no Vitest / Jest) | `bun test` |
//! | `deno.json` / `deno.jsonc` | `deno test` |
//! | a `package.json` `test` script (no runner above) | `<pm> test` |
//! | `pytest.ini` / `pyproject.toml` / `setup.cfg` / `conftest.py` / `tests/*.py` | the repo venv's or the host's `pytest`, else `python3 -m unittest discover` |
//! | `go.mod` | `go test ./...` |
//! | `phpunit.xml*` / a `composer.json` requiring `PHPUnit` | `vendor/bin/phpunit`, else `phpunit` |
//! | `gradlew` / `build.gradle*` / `settings.gradle*` | `./gradlew test`, else `gradle test` |
//! | `Package.swift` | `swift test` |
//! | `models/check.sh`, else `*.qnt` under `models/` (with `quint` installed) | `sh models/check.sh` / `quint test <file>` |
//!
//! `<pm>` is the repository's package manager (`pnpm-lock.yaml`, `yarn.lock`, `bun.lock*`,
//! `package.json` `packageManager`, else npm) and `<exec>` runs the locally installed
//! `node_modules/.bin` tool through it (`pnpm exec`, `yarn exec`, `bunx`, `npx --no-install`).

use crate::repo_config::{RepoConfig, ResolvedSuite};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

/// The npm default `test` script, which runs nothing.
const NPM_PLACEHOLDER_TEST: &str = "no test specified";

/// A root-level suite named `name` running `command`.
pub(super) fn suite(name: &str, command: &[&str]) -> ResolvedSuite {
    ResolvedSuite {
        name: name.to_owned(),
        matches: Vec::new(),
        runner: None,
        narrow: None,
        command: command.iter().map(|word| (*word).to_owned()).collect(),
        cwd: None,
        env: Vec::new(),
        cacheable: true,
        timeout_secs: None,
    }
}

fn file(root: &Path, rel: &str) -> bool {
    root.join(rel).is_file()
}

fn any_file(root: &Path, rels: &[&str]) -> bool {
    rels.iter().any(|rel| file(root, rel))
}

/// Whether `root` holds a file named `<stem>.<ext>` for one of `exts`.
fn config_file(root: &Path, stem: &str, exts: &[&str]) -> bool {
    exts.iter().any(|ext| file(root, &format!("{stem}.{ext}")))
}

const JS_CONFIG_EXTS: &[&str] = &["ts", "mts", "cts", "js", "mjs", "cjs", "json"];

/// Whether `program` resolves on the host `PATH`.
fn installed(program: &str) -> bool {
    sace_host::resolve_program(program, None).is_some()
}

/// The root `package.json`, parsed.
fn package_json(root: &Path) -> Option<Value> {
    serde_json::from_str(&fs::read_to_string(root.join("package.json")).ok()?).ok()
}

/// Whether `package` is a (dev / peer / optional) dependency in `manifest`.
fn depends_on(manifest: Option<&Value>, package: &str) -> bool {
    manifest.is_some_and(|manifest| {
        [
            "dependencies",
            "devDependencies",
            "peerDependencies",
            "optionalDependencies",
        ]
        .iter()
        .any(|table| manifest[table].get(package).is_some())
    })
}

/// The repository's JavaScript package manager.
fn package_manager(root: &Path, manifest: Option<&Value>) -> &'static str {
    if file(root, "pnpm-lock.yaml") {
        return "pnpm";
    }
    if file(root, "yarn.lock") {
        return "yarn";
    }
    if any_file(root, &["bun.lock", "bun.lockb"]) {
        return "bun";
    }
    let declared = manifest
        .and_then(|m| m["packageManager"].as_str())
        .unwrap_or_default();
    ["pnpm", "yarn", "bun"]
        .into_iter()
        .find(|pm| declared.starts_with(&format!("{pm}@")))
        .unwrap_or("npm")
}

/// The words running the locally installed (`node_modules/.bin`) `tool` through the repo's
/// package manager.
fn exec_prefix(pm: &str) -> &'static [&'static str] {
    match pm {
        "pnpm" => &["pnpm", "exec"],
        "yarn" => &["yarn", "exec"],
        "bun" => &["bunx"],
        _ => &["npx", "--no-install"],
    }
}

fn js_tool(root: &Path, name: &str, tool: &[&str]) -> ResolvedSuite {
    let manifest = package_json(root);
    let mut command: Vec<&str> = exec_prefix(package_manager(root, manifest.as_ref())).to_vec();
    command.extend_from_slice(tool);
    suite(name, &command)
}

fn has_vitest(root: &Path, manifest: Option<&Value>) -> bool {
    config_file(root, "vitest.config", JS_CONFIG_EXTS)
        || config_file(root, "vitest.workspace", JS_CONFIG_EXTS)
        || depends_on(manifest, "vitest")
}

fn has_jest(root: &Path, manifest: Option<&Value>) -> bool {
    config_file(root, "jest.config", JS_CONFIG_EXTS)
        || depends_on(manifest, "jest")
        || manifest.is_some_and(|m| m.get("jest").is_some())
}

fn has_playwright(root: &Path) -> bool {
    config_file(root, "playwright.config", JS_CONFIG_EXTS)
}

fn has_bun(root: &Path) -> bool {
    any_file(root, &["bun.lock", "bun.lockb", "bunfig.toml"])
}

pub(super) fn vitest(root: &Path) -> Vec<ResolvedSuite> {
    if has_vitest(root, package_json(root).as_ref()) {
        vec![js_tool(root, "vitest", &["vitest", "run"])]
    } else {
        Vec::new()
    }
}

pub(super) fn jest(root: &Path) -> Vec<ResolvedSuite> {
    if has_jest(root, package_json(root).as_ref()) {
        vec![js_tool(root, "jest", &["jest"])]
    } else {
        Vec::new()
    }
}

pub(super) fn playwright(root: &Path) -> Vec<ResolvedSuite> {
    if has_playwright(root) {
        vec![js_tool(root, "playwright", &["playwright", "test"])]
    } else {
        Vec::new()
    }
}

pub(super) fn nx(root: &Path) -> Vec<ResolvedSuite> {
    if file(root, "nx.json") {
        vec![js_tool(root, "nx", &["nx", "run-many", "-t", "test"])]
    } else {
        Vec::new()
    }
}

pub(super) fn bun(root: &Path) -> Vec<ResolvedSuite> {
    let manifest = package_json(root);
    if has_bun(root) && !has_vitest(root, manifest.as_ref()) && !has_jest(root, manifest.as_ref()) {
        vec![suite("bun", &["bun", "test"])]
    } else {
        Vec::new()
    }
}

pub(super) fn deno(root: &Path) -> Vec<ResolvedSuite> {
    if any_file(root, &["deno.json", "deno.jsonc"]) {
        vec![suite("deno", &["deno", "test"])]
    } else {
        Vec::new()
    }
}

/// The `package.json` `test` script, when no dedicated JavaScript runner was detected.
pub(super) fn package_script(root: &Path) -> Vec<ResolvedSuite> {
    let Some(manifest) = package_json(root) else {
        return Vec::new();
    };
    let script = manifest["scripts"]["test"].as_str().unwrap_or_default();
    let dedicated = has_vitest(root, Some(&manifest))
        || has_jest(root, Some(&manifest))
        || has_playwright(root)
        || has_bun(root)
        || file(root, "nx.json");
    if script.trim().is_empty() || script.contains(NPM_PLACEHOLDER_TEST) || dedicated {
        return Vec::new();
    }
    let pm = package_manager(root, Some(&manifest));
    vec![suite("js", &[pm, "test"])]
}

pub(super) fn cargo(root: &Path, nextest: bool) -> Vec<ResolvedSuite> {
    if !file(root, "Cargo.toml") || nextest != installed("cargo-nextest") {
        return Vec::new();
    }
    if nextest {
        vec![suite("rust", &["cargo", "nextest", "run", "--workspace"])]
    } else {
        vec![suite("rust", &["cargo", "test", "--workspace"])]
    }
}

/// The repository's virtualenv interpreter (repo-relative), if one exists.
fn venv_python(root: &Path) -> Option<String> {
    [".venv", "venv"].iter().find_map(|venv| {
        ["bin/python", "Scripts/python.exe"]
            .iter()
            .map(|bin| format!("{venv}/{bin}"))
            .find(|python| file(root, python))
    })
}

fn venv_has(root: &Path, tool: &str) -> bool {
    [".venv", "venv"].iter().any(|venv| {
        any_file(
            root,
            &[
                &format!("{venv}/bin/{tool}"),
                &format!("{venv}/Scripts/{tool}.exe"),
            ],
        )
    })
}

/// Whether `root/tests` holds a Python file.
fn python_tests_dir(root: &Path) -> bool {
    fs::read_dir(root.join("tests"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .any(|entry| entry.path().extension().is_some_and(|ext| ext == "py"))
}

fn mentions(root: &Path, rel: &str, needle: &str) -> bool {
    fs::read_to_string(root.join(rel)).is_ok_and(|text| text.contains(needle))
}

pub(super) fn python(root: &Path) -> Vec<ResolvedSuite> {
    let markers = any_file(
        root,
        &[
            "pytest.ini",
            "pyproject.toml",
            "setup.cfg",
            "setup.py",
            "tox.ini",
            "conftest.py",
        ],
    ) || python_tests_dir(root);
    if !markers {
        return Vec::new();
    }
    let pytest_configured = any_file(root, &["pytest.ini", "conftest.py"])
        || mentions(root, "pyproject.toml", "[tool.pytest")
        || mentions(root, "setup.cfg", "[tool:pytest]")
        || mentions(root, "tox.ini", "[pytest]");
    let venv = venv_python(root);
    if let Some(python) = &venv
        && venv_has(root, "pytest")
    {
        return vec![suite("pytest", &[python, "-m", "pytest"])];
    }
    if installed("pytest") {
        return vec![suite("pytest", &["pytest"])];
    }
    let python = venv.or_else(|| {
        sace_host::resolve_python(None).map(|path| path.to_string_lossy().into_owned())
    });
    let python = python.as_deref().unwrap_or("python");
    if pytest_configured {
        return vec![suite("pytest", &[python, "-m", "pytest"])];
    }
    let mut command = vec![python, "-m", "unittest", "discover"];
    if python_tests_dir(root) {
        command.extend(["-s", "tests"]);
    }
    vec![suite("unittest", &command)]
}

pub(super) fn go(root: &Path) -> Vec<ResolvedSuite> {
    if file(root, "go.mod") {
        vec![suite("go", &["go", "test", "./..."])]
    } else {
        Vec::new()
    }
}

pub(super) fn phpunit(root: &Path) -> Vec<ResolvedSuite> {
    let configured = any_file(
        root,
        &["phpunit.xml", "phpunit.xml.dist", "phpunit.dist.xml"],
    ) || mentions(root, "composer.json", "phpunit/phpunit");
    if !configured {
        return Vec::new();
    }
    let vendored = suite("phpunit", &["vendor/bin/phpunit"]);
    if suite_program_available(root, &vendored) {
        vec![vendored]
    } else {
        vec![suite("phpunit", &["phpunit"])]
    }
}

pub(super) fn gradle(root: &Path) -> Vec<ResolvedSuite> {
    let wrapper = suite("gradle", &["./gradlew", "test"]);
    if suite_program_available(root, &wrapper) {
        return vec![wrapper];
    }
    if any_file(
        root,
        &[
            "build.gradle",
            "build.gradle.kts",
            "settings.gradle",
            "settings.gradle.kts",
        ],
    ) {
        return vec![suite("gradle", &["gradle", "test"])];
    }
    Vec::new()
}

pub(super) fn swift(root: &Path) -> Vec<ResolvedSuite> {
    if file(root, "Package.swift") {
        vec![suite("swift", &["swift", "test"])]
    } else {
        Vec::new()
    }
}

pub(super) fn quint(root: &Path) -> Vec<ResolvedSuite> {
    if file(root, "models/check.sh") {
        let shell = fs::read_to_string(root.join("models/check.sh"))
            .ok()
            .and_then(|text| text.lines().next().map(str::to_owned))
            .is_some_and(|line| line.starts_with("#!") && line.contains("bash"));
        return vec![suite(
            "quint",
            &[if shell { "bash" } else { "sh" }, "models/check.sh"],
        )];
    }
    if !installed("quint") {
        return Vec::new();
    }
    let mut specs: Vec<String> = fs::read_dir(root.join("models"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            Path::new(&name)
                .extension()
                .is_some_and(|ext| ext == "qnt")
                .then(|| format!("models/{name}"))
        })
        .collect();
    specs.sort();
    specs
        .iter()
        .map(|spec| {
            let stem = Path::new(spec)
                .file_stem()
                .map_or_else(String::new, |s| s.to_string_lossy().into_owned());
            suite(&format!("quint-{stem}"), &["quint", "test", spec])
        })
        .collect()
}

/// The test suites of the checkout at `root`: the `[tests.*]` suites of `config` (resolved
/// without `local.toml`) when it declares any, else every suite a registered runner detects
/// ([`super::RunnerBackend::detect`]), in registry order, one per name.
pub fn discover_test_suites(root: &Path, config: Option<&RepoConfig>) -> Vec<ResolvedSuite> {
    if let Some(config) = config.filter(|config| !config.tests.is_empty()) {
        return config
            .tests
            .keys()
            .filter_map(|name| config.resolve_suite(name, None).ok())
            .collect();
    }
    let mut names = BTreeSet::new();
    super::RUNNERS
        .iter()
        .flat_map(|runner| runner.detect(root))
        .filter(|suite| names.insert(suite.name.clone()))
        .collect()
}

/// Whether discovered `suite`'s program can start on this machine: a repo-relative program
/// (`vendor/bin/phpunit`, `./gradlew`) must resolve under `root`, any other must resolve on the
/// `PATH` (through `sace_host::resolve_program` with Windows `PATHEXT` support, #222 L1).
pub fn suite_program_available(root: &Path, suite: &ResolvedSuite) -> bool {
    let Some(program) = suite.command.first() else {
        return false;
    };
    if program.contains(['/', '\\']) {
        let dir = suite
            .cwd
            .as_deref()
            .map_or_else(|| root.to_path_buf(), |cwd| root.join(cwd));
        return sace_host::resolve_program(program, Some(sace_host::ProjectBins::only(&dir)))
            .is_some();
    }
    installed(program)
}

#[cfg(test)]
mod tests {
    use super::{discover_test_suites, installed, suite_program_available};
    use crate::repo_config::RepoConfig;
    use crate::test_runner::ScratchDir;
    use std::fs;
    use std::path::Path;

    const PHPUNIT_FILE: &str = if cfg!(windows) {
        "vendor/bin/phpunit.bat"
    } else {
        "vendor/bin/phpunit"
    };
    const GRADLE_WRAPPER_FILE: &str = if cfg!(windows) {
        "gradlew.bat"
    } else {
        "gradlew"
    };

    fn repo(files: &[(&str, &str)]) -> ScratchDir {
        let dir = ScratchDir::create().unwrap();
        for (path, text) in files {
            let path = dir.path().join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        dir
    }

    fn found(root: &Path) -> Vec<(String, Vec<String>)> {
        discover_test_suites(root, None)
            .into_iter()
            .map(|s| (s.name, s.command))
            .collect()
    }

    fn words(command: &[&str]) -> Vec<String> {
        command.iter().map(|w| (*w).to_owned()).collect()
    }

    fn rust_command() -> Vec<String> {
        if installed("cargo-nextest") {
            words(&["cargo", "nextest", "run", "--workspace"])
        } else {
            words(&["cargo", "test", "--workspace"])
        }
    }

    fn pytest_command(root: &Path) -> Vec<String> {
        if installed("pytest") {
            words(&["pytest"])
        } else {
            let python = sace_host::resolve_python(Some(sace_host::ProjectBins::only(root)))
                .map_or_else(
                    || "python".into(),
                    |path| path.to_string_lossy().into_owned(),
                );
            words(&[&python, "-m", "pytest"])
        }
    }

    /// A fixture: its label, its `(path, contents)` files, and the `(name, command)` suites it must
    /// yield.
    type Case<'a> = (
        &'a str,
        Vec<(&'a str, &'a str)>,
        Vec<(&'a str, Vec<String>)>,
    );

    /// One fixture per ecosystem, none with a `sace.toml`: each yields exactly its suite.
    #[test]
    fn every_ecosystem_is_discovered_without_sace_toml() {
        let pkg = |deps: &str| format!("{{\"name\":\"x\",\"devDependencies\":{{{deps}}}}}");
        let vitest_pkg = pkg("\"vitest\":\"^2\"");
        let jest_pkg = pkg("\"jest\":\"^29\"");
        let cases: Vec<Case<'_>> = vec![
            (
                "rust",
                vec![("Cargo.toml", "[package]\nname = \"x\"\n")],
                vec![("rust", rust_command())],
            ),
            (
                "vitest (pnpm)",
                vec![
                    ("package.json", vitest_pkg.as_str()),
                    ("pnpm-lock.yaml", ""),
                    ("vitest.config.ts", ""),
                ],
                vec![("vitest", words(&["pnpm", "exec", "vitest", "run"]))],
            ),
            (
                "jest (npm)",
                vec![("package.json", jest_pkg.as_str())],
                vec![("jest", words(&["npx", "--no-install", "jest"]))],
            ),
            (
                "jest config (yarn)",
                vec![("jest.config.js", ""), ("yarn.lock", "")],
                vec![("jest", words(&["yarn", "exec", "jest"]))],
            ),
            (
                "bun",
                vec![("package.json", "{\"name\":\"x\"}"), ("bun.lock", "")],
                vec![("bun", words(&["bun", "test"]))],
            ),
            (
                "deno",
                vec![("deno.json", "{}")],
                vec![("deno", words(&["deno", "test"]))],
            ),
            (
                "playwright + nx",
                vec![("playwright.config.ts", ""), ("nx.json", "{}")],
                vec![
                    (
                        "nx",
                        words(&["npx", "--no-install", "nx", "run-many", "-t", "test"]),
                    ),
                    (
                        "playwright",
                        words(&["npx", "--no-install", "playwright", "test"]),
                    ),
                ],
            ),
            (
                "package script",
                vec![(
                    "package.json",
                    "{\"scripts\":{\"test\":\"node --test\"},\"packageManager\":\"yarn@4.1.0\"}",
                )],
                vec![("js", words(&["yarn", "test"]))],
            ),
            (
                "npm placeholder",
                vec![(
                    "package.json",
                    "{\"scripts\":{\"test\":\"echo \\\"Error: no test specified\\\" && exit 1\"}}",
                )],
                vec![],
            ),
            (
                "go",
                vec![("go.mod", "module x\n")],
                vec![("go", words(&["go", "test", "./..."]))],
            ),
            (
                "phpunit (vendored)",
                vec![("phpunit.xml.dist", "<phpunit/>"), (PHPUNIT_FILE, "")],
                vec![("phpunit", words(&["vendor/bin/phpunit"]))],
            ),
            (
                "phpunit (composer)",
                vec![(
                    "composer.json",
                    "{\"require-dev\":{\"phpunit/phpunit\":\"^11\"}}",
                )],
                vec![("phpunit", words(&["phpunit"]))],
            ),
            (
                "gradle wrapper",
                vec![(GRADLE_WRAPPER_FILE, ""), ("build.gradle.kts", "")],
                vec![("gradle", words(&["./gradlew", "test"]))],
            ),
            (
                "gradle",
                vec![("settings.gradle", "")],
                vec![("gradle", words(&["gradle", "test"]))],
            ),
            (
                "swift",
                vec![("Package.swift", "// swift-tools-version:5.9\n")],
                vec![("swift", words(&["swift", "test"]))],
            ),
            (
                "quint",
                vec![
                    ("models/check.sh", "#!/bin/sh\n"),
                    ("models/a.qnt", "module a {}"),
                ],
                vec![("quint", words(&["sh", "models/check.sh"]))],
            ),
        ];
        for (name, files, expected) in cases {
            let dir = repo(&files);
            let expected: Vec<(String, Vec<String>)> = expected
                .into_iter()
                .map(|(n, c)| (n.to_owned(), c))
                .collect();
            assert_eq!(found(dir.path()), expected, "{name}");
        }
    }

    #[test]
    fn python_prefers_the_repo_venv_then_pytest_then_unittest() {
        let venv = repo(&[
            ("pyproject.toml", "[project]\nname = \"x\"\n"),
            (".venv/bin/python", ""),
            (".venv/bin/pytest", ""),
        ]);
        assert_eq!(
            found(venv.path()),
            [(
                "pytest".to_owned(),
                vec![".venv/bin/python".to_owned(), "-m".into(), "pytest".into()]
            )]
        );
        let configured = repo(&[("pytest.ini", "[pytest]\n")]);
        assert_eq!(
            found(configured.path()),
            [("pytest".to_owned(), pytest_command(configured.path()))]
        );
        let plain = repo(&[("tests/test_x.py", "import unittest\n")]);
        let expected = if installed("pytest") {
            ("pytest".to_owned(), vec!["pytest".to_owned()])
        } else {
            let python = sace_host::resolve_python(None).map_or_else(
                || "python".into(),
                |path| path.to_string_lossy().into_owned(),
            );
            (
                "unittest".to_owned(),
                words(&[&python, "-m", "unittest", "discover", "-s", "tests"]),
            )
        };
        assert_eq!(found(plain.path()), [expected]);
        assert!(found(repo(&[("README.md", "# x\n")]).path()).is_empty());
    }

    /// A polyglot checkout gets one suite per ecosystem.
    #[test]
    fn a_polyglot_repo_gets_one_suite_per_ecosystem() {
        let dir = repo(&[
            ("Cargo.toml", "[workspace]\nmembers = []\n"),
            ("package.json", "{\"devDependencies\":{\"vitest\":\"^2\"}}"),
            ("pytest.ini", "[pytest]\n"),
            ("go.mod", "module x\n"),
            ("Package.swift", ""),
        ]);
        let names: Vec<String> = found(dir.path()).into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["rust", "pytest", "go", "swift", "vitest"]);
    }

    /// Explicit `[tests.*]` suites always win over discovery; a `sace.toml` without any falls
    /// back to discovery.
    #[test]
    fn explicit_sace_toml_suites_take_precedence() {
        let dir = repo(&[
            ("Cargo.toml", "[package]\nname = \"x\"\n"),
            ("go.mod", "module x\n"),
        ]);
        let config = RepoConfig::parse(
            "[tests.unit]\ncommand = [\"cargo\", \"test\", \"--lib\"]\nmatch = [\"src/**\"]\n",
        )
        .unwrap();
        let suites = discover_test_suites(dir.path(), Some(&config));
        assert_eq!(suites.len(), 1);
        assert_eq!(suites[0].name, "unit");
        assert_eq!(suites[0].command, ["cargo", "test", "--lib"]);
        let empty = RepoConfig::parse("[sandbox]\n").unwrap_or_default();
        let names: Vec<String> = discover_test_suites(dir.path(), Some(&empty))
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(names, ["rust", "go"]);
    }

    #[test]
    fn program_availability_checks_repo_relative_programs_on_disk() {
        let dir = repo(&[(PHPUNIT_FILE, ""), (GRADLE_WRAPPER_FILE, "")]);
        let vendored = super::suite("phpunit", &["vendor/bin/phpunit"]);
        assert!(suite_program_available(dir.path(), &vendored));
        let wrapper = super::suite("gradle", &["./gradlew", "test"]);
        assert!(suite_program_available(dir.path(), &wrapper));
        let missing = super::suite("gradle", &["./missing-gradlew", "test"]);
        assert!(!suite_program_available(dir.path(), &missing));
        let absent = super::suite("x", &["definitely-not-a-sace-test-program"]);
        assert!(!suite_program_available(dir.path(), &absent));
    }
}

#[cfg(test)]
mod quint_shebang_regression {
    use super::*;

    #[test]
    fn quint_uses_bash_when_check_sh_has_bash_shebang() {
        let tmp = std::env::temp_dir().join(format!("sace-discover-quint-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("models")).unwrap();
        fs::write(
            tmp.join("models/check.sh"),
            "#!/usr/bin/env bash\necho ok\n",
        )
        .unwrap();
        let suites = quint(&tmp);
        assert_eq!(suites.len(), 1);
        assert_eq!(suites[0].command, vec!["bash", "models/check.sh"]);

        fs::write(tmp.join("models/check.sh"), "#!/bin/sh\necho ok\n").unwrap();
        let suites = quint(&tmp);
        assert_eq!(suites.len(), 1);
        assert_eq!(suites[0].command, vec!["sh", "models/check.sh"]);
        let _ = fs::remove_dir_all(&tmp);
    }
}

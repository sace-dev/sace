//! Runners narrowed by appending impacted test files: bun, Jest, Deno and Playwright.

use super::{Narrowed, RunnerBackend, ToolCall, file_changes_discovery, flag_value, test_files};
use crate::repo_config::ResolvedSuite;
use crate::runner_impact::{ImpactTestPlan, ImpactedTest, is_js_test_path, regex_escape};
use crate::test_runner::TestRunSpec;
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

/// How a file-selecting runner takes test files and reports its own name filters.
trait FileRunner: RunnerBackend {
    /// Options through which a caller already filters tests by name.
    fn name_flags(&self) -> &'static [&'static str];

    /// Whether `arg` only changes how the selected files run (never which ones).
    fn execution_flag(&self, _arg: &str) -> bool {
        false
    }

    /// The arguments selecting `files` (`./`-relative to the runner's cwd).
    fn file_args(&self, files: &[String]) -> Vec<String> {
        files.to_vec()
    }

    /// Whether impacted test names are also appended as a name pattern.
    fn appends_name_pattern(&self) -> bool {
        false
    }
}

/// Implements [`RunnerBackend`] for a [`FileRunner`] from its static description.
macro_rules! file_runner {
    ($runner:ty, $name:literal, programs: $programs:expr, action: $action:expr $(, $extra:item)*) => {
        impl RunnerBackend for $runner {
            fn name(&self) -> &'static str {
                $name
            }
            fn programs(&self) -> &'static [&'static str] {
                $programs
            }
            fn action(&self) -> &'static [&'static str] {
                $action
            }
            fn owner(&self) -> &'static str {
                "node"
            }
            fn narrow(
                &self,
                spec: &TestRunSpec,
                call: &ToolCall,
                plan: &ImpactTestPlan,
                _root: Option<&Path>,
                matched: bool,
            ) -> Result<Option<Narrowed>, String> {
                file_selection(self, spec, call, &plan.tests, matched)
            }
            $($extra)*
        }
    };
}

pub(super) struct Bun;
pub(super) struct Jest;
pub(super) struct Deno;
pub(super) struct Playwright;

file_runner!(Bun, "bun", programs: &["bun"], action: &["test"],
    fn global_input(&self, _path: &str, file: &str) -> bool {
        file == "bunfig.toml"
    },
    fn changes_discovery(&self, entry: &str, _path: &Path) -> bool {
        entry == "bunfig.toml"
    },
    fn detect(&self, root: &Path) -> Vec<ResolvedSuite> {
        super::discover::bun(root)
    }
);

impl FileRunner for Bun {
    fn name_flags(&self) -> &'static [&'static str] {
        &["-t", "--test-name-pattern"]
    }

    fn execution_flag(&self, arg: &str) -> bool {
        matches!(arg, "--isolate" | "--coverage" | "--bail" | "--concurrent")
    }

    fn appends_name_pattern(&self) -> bool {
        true
    }
}

/// Jest configuration keys that redefine which files are tests (#222 M3: standard `preset` /
/// `rootDir` settings keep Jest's default `*.test.*` / `*.spec.*` discovery).
const JEST_DISCOVERY: &[&str] = &["testMatch", "testRegex", "projects", "roots"];

file_runner!(Jest, "jest", programs: &["jest"], action: &[],
    fn global_input(&self, _path: &str, file: &str) -> bool {
        file.starts_with("jest.config.") || file.starts_with("jest.setup.")
    },
    fn changes_discovery(&self, entry: &str, path: &Path) -> bool {
        if entry == "package.json" {
            return fs::read_to_string(path)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
                .and_then(|json| json.get("jest").cloned())
                .is_some_and(|jest| JEST_DISCOVERY.iter().any(|key| jest.get(key).is_some()));
        }
        entry.starts_with("jest.config.") && file_changes_discovery(path, JEST_DISCOVERY)
    },
    fn detect(&self, root: &Path) -> Vec<ResolvedSuite> {
        super::discover::jest(root)
    }
);

impl FileRunner for Jest {
    fn name_flags(&self) -> &'static [&'static str] {
        &["-t", "--testNamePattern"]
    }

    fn file_args(&self, files: &[String]) -> Vec<String> {
        std::iter::once("--runTestsByPath".to_string())
            .chain(files.iter().cloned())
            .collect()
    }
}

file_runner!(Deno, "deno", programs: &["deno"], action: &["test"],
    fn global_input(&self, _path: &str, file: &str) -> bool {
        matches!(file, "deno.json" | "deno.jsonc")
    },
    fn changes_discovery(&self, entry: &str, _path: &Path) -> bool {
        matches!(entry, "deno.json" | "deno.jsonc")
    },
    fn detect(&self, root: &Path) -> Vec<ResolvedSuite> {
        super::discover::deno(root)
    }
);

impl FileRunner for Deno {
    fn name_flags(&self) -> &'static [&'static str] {
        &["--filter"]
    }
}

file_runner!(Playwright, "playwright", programs: &["playwright"], action: &["test"],
    fn global_input(&self, _path: &str, file: &str) -> bool {
        file.starts_with("playwright.config.") || file.starts_with("playwright.setup.")
    },
    fn changes_discovery(&self, entry: &str, path: &Path) -> bool {
        entry.starts_with("playwright.config.")
            && file_changes_discovery(path, PLAYWRIGHT_DISCOVERY)
    },
    fn detect(&self, root: &Path) -> Vec<ResolvedSuite> {
        super::discover::playwright(root)
    }
);

impl FileRunner for Playwright {
    fn name_flags(&self) -> &'static [&'static str] {
        &["-g", "--grep", "--grep-invert"]
    }

    /// Playwright reads file filters as regular expressions.
    fn file_args(&self, files: &[String]) -> Vec<String> {
        files
            .iter()
            .map(|path| regex_escape(path.trim_start_matches("./")))
            .collect()
    }
}

fn file_selection<R: FileRunner>(
    runner: &R,
    spec: &TestRunSpec,
    call: &ToolCall,
    tests: &[ImpactedTest],
    matched: bool,
) -> Result<Option<Narrowed>, String> {
    // File selectors are additive for these runners. An existing positional filter cannot be
    // merged without evaluating the runner's own discovery and pattern rules.
    let own = &spec.args[call.args_at..];
    let given: Vec<_> = call.script_args.iter().chain(own).cloned().collect();
    let (mut index, mut own_names) = (0, false);
    while let Some(arg) = given.get(index) {
        if let Some((_, used)) = flag_value(&given, index, runner.name_flags()) {
            own_names = true;
            index += used;
            continue;
        }
        if !runner.execution_flag(arg)
            && !matches!(
                arg.as_str(),
                "test" | "--" | "--ci" | "--runInBand" | "--no-watch" | "--silent"
            )
        {
            return Err("the command already has options or file selectors with unknown selection semantics".into());
        }
        index += 1;
    }
    if !matched && tests.iter().any(|t| !is_js_test_path(&t.path)) {
        return Err(
            "an impacted test uses custom discovery; declare the suite's match globs".into(),
        );
    }
    let names = test_files(&call.cwd, tests)?;
    if names.is_empty() {
        return Ok(None);
    }
    let mut args = spec.args.clone();
    if call.npm_script && !args[call.args_at..].iter().any(|a| a == "--") {
        args.push("--".into());
    }
    args.extend(runner.file_args(&names));
    if runner.appends_name_pattern() && !call.script && !own_names {
        let patterns: BTreeSet<_> = tests
            .iter()
            .flat_map(|t| t.filters.iter())
            .map(|name| regex_escape(name))
            .collect();
        if !patterns.is_empty() && tests.iter().all(|t| !t.filters.is_empty()) {
            args.extend([
                "-t".into(),
                patterns.into_iter().collect::<Vec<_>>().join("|"),
            ]);
        }
    }
    Ok(Some(Narrowed {
        args,
        names,
        how: "test file(s)".into(),
    }))
}

/// Playwright configuration keys that redefine which filename patterns match tests (#222 M3).
const PLAYWRIGHT_DISCOVERY: &[&str] = &["testMatch", "testIgnore"];

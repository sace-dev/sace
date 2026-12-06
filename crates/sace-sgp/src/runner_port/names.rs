//! Runners narrowed by appending test-name filters: cargo, pytest, `node --test`, `PHPUnit`, Go
//! and `SwiftPM`.

use super::{Narrowed, RunnerBackend, ToolCall, flag_value, has_ext, leading_action};
use crate::repo_config::ResolvedSuite;
use crate::runner_impact::{ImpactTestPlan, ImpactedTest, regex_escape, runner_filter_args};
use crate::test_runner::TestRunSpec;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

/// How a name-filtering runner accepts, detects and merges test-name filters.
trait NameRunner: RunnerBackend {
    /// Options through which a caller already selects tests by name (the first one is used
    /// when a merged filter replaces the caller's).
    fn filter_flags(&self) -> &'static [&'static str];

    /// Whether `arg` is (the start of) one of [`Self::filter_flags`].
    fn is_filter_arg(&self, arg: &str) -> bool {
        has_flag(self.filter_flags(), arg)
    }

    /// Whether an end-of-options `--` in the invocation still lets appended filters through.
    fn accepts_separator(&self) -> bool {
        false
    }

    /// Index in the tool's own arguments where filters are inserted (`None`: at the end).
    fn filter_end(&self, _own: &[String]) -> Option<usize> {
        None
    }

    /// The caller's single filter at `args[at]` merged with the impact `filter`:
    /// `(merged value, tokens it replaces)`; `None` when the runner cannot merge filters.
    fn merge_filter(
        &self,
        _args: &[String],
        _at: usize,
        _filter: &str,
    ) -> Result<Option<(String, usize)>, String> {
        Ok(None)
    }

    /// Refuse or adjust `filters` before they are appended to the unfiltered `own` arguments.
    fn prepare_filters(&self, _own: &[String], _filters: &mut Vec<String>) -> Result<(), String> {
        Ok(())
    }
}

/// Whether `arg` is `flag`, or `flag=value`, for one of `flags`.
fn has_flag(flags: &[&str], arg: &str) -> bool {
    flags
        .iter()
        .any(|flag| arg == *flag || arg.strip_prefix(flag).is_some_and(|s| s.starts_with('=')))
}

/// Implements [`RunnerBackend`] for a [`NameRunner`] from its static description.
macro_rules! name_runner {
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
                $name
            }
            fn selects_by_name(&self) -> bool {
                true
            }
            fn narrow(
                &self,
                spec: &TestRunSpec,
                call: &ToolCall,
                plan: &ImpactTestPlan,
                _root: Option<&Path>,
                _matched: bool,
            ) -> Result<Option<Narrowed>, String> {
                name_selection(self, spec, call, &plan.tests)
            }
            $($extra)*
        }
    };
}

pub(super) struct Cargo;
pub(super) struct Pytest;
pub(super) struct Node;
pub(super) struct Phpunit;
pub(super) struct Go;
pub(super) struct Swift;

name_runner!(Cargo, "cargo", programs: &["cargo"], action: &["test", "t"],
    fn global_input(&self, path: &str, file: &str) -> bool {
        matches!(
            file,
            "Cargo.toml" | "build.rs" | "rust-toolchain" | "rust-toolchain.toml"
        ) || path == ".cargo/config"
            || path == ".cargo/config.toml"
            || path.ends_with("/.cargo/config")
            || path.ends_with("/.cargo/config.toml")
    },
    fn detect(&self, root: &Path) -> Vec<ResolvedSuite> {
        super::discover::cargo(root, false)
    }
);

impl NameRunner for Cargo {
    fn filter_flags(&self) -> &'static [&'static str] {
        &[]
    }

    fn accepts_separator(&self) -> bool {
        true
    }

    fn prepare_filters(&self, own: &[String], filters: &mut Vec<String>) -> Result<(), String> {
        if let Some(split) = own.iter().position(|a| a == "--") {
            if cargo_harness_has_selection(&own[split + 1..]) {
                return Err("cargo already selects tests with positional filters".into());
            }
            filters.remove(0);
        }
        // Plain cargo accepts one positional filter before libtest's separator.
        let anchor = own
            .iter()
            .position(|a| a == "test" || a == "t")
            .map_or(0, |i| i + 1);
        if cargo_positional(&own[anchor..]) {
            return Err("cargo already selects tests with a positional filter".into());
        }
        Ok(())
    }
}

name_runner!(Pytest, "pytest", programs: &["pytest", "py.test"], action: &[],
    fn global_input(&self, _path: &str, file: &str) -> bool {
        matches!(
            file,
            "conftest.py"
                | "pyproject.toml"
                | "setup.py"
                | "setup.cfg"
                | "pytest.ini"
                | "tox.ini"
                | "settings.py"
        ) || (file.starts_with("requirements") && has_ext(file, &["txt"]))
    },
    fn changes_discovery(&self, entry: &str, path: &Path) -> bool {
        matches!(entry, "pytest.ini" | "setup.cfg" | "tox.ini" | "pyproject.toml")
            && fs::read_to_string(path).map_or(true, |text| {
                ["python_files", "python_functions", "python_classes"]
                    .iter()
                    .any(|key| text.contains(key))
            })
    },
    fn detect(&self, root: &Path) -> Vec<ResolvedSuite> {
        super::discover::python(root)
    }
);

impl NameRunner for Pytest {
    fn filter_flags(&self) -> &'static [&'static str] {
        &["-k"]
    }

    fn is_filter_arg(&self, arg: &str) -> bool {
        arg.starts_with("-k")
    }

    /// `-k <prior>` / `-k<prior>` becomes `-k "(<prior>) and (<filter>)"`.
    fn merge_filter(
        &self,
        args: &[String],
        at: usize,
        filter: &str,
    ) -> Result<Option<(String, usize)>, String> {
        let (prior, used) = flag_value(args, at, self.filter_flags())
            .or_else(|| {
                args.get(at)?
                    .strip_prefix("-k")
                    .filter(|v| !v.is_empty())
                    .map(|v| (v, 1))
            })
            .ok_or("missing pytest -k value")?;
        Ok(Some((format!("({prior}) and ({filter})"), used)))
    }
}

name_runner!(Node, "node", programs: &["node"], action: &["--test"],
    /// `--test` may follow other Node options (it is itself an option).
    fn recognizes(&self, command: &str, args: &[String]) -> bool {
        self.programs().contains(&command)
            && args
                .iter()
                .take_while(|arg| *arg != "--")
                .any(|arg| self.action().contains(&arg.as_str()))
    },
    fn detect(&self, root: &Path) -> Vec<ResolvedSuite> {
        super::discover::package_script(root)
    }
);

impl NameRunner for Node {
    fn filter_flags(&self) -> &'static [&'static str] {
        &["--test-name-pattern", "--testNamePatterns"]
    }
}

name_runner!(Phpunit, "phpunit", programs: &["phpunit"], action: &[],
    fn global_input(&self, _path: &str, file: &str) -> bool {
        matches!(file, "composer.json" | "phpunit.xml" | "phpunit.xml.dist")
    },
    fn detect(&self, root: &Path) -> Vec<ResolvedSuite> {
        super::discover::phpunit(root)
    }
);

impl NameRunner for Phpunit {
    fn filter_flags(&self) -> &'static [&'static str] {
        &["--filter"]
    }

    /// A plain identifier filter becomes `/^(?=.*<prior>).*(?:<filter>)/i`.
    fn merge_filter(
        &self,
        args: &[String],
        at: usize,
        filter: &str,
    ) -> Result<Option<(String, usize)>, String> {
        let (prior, used) =
            flag_value(args, at, self.filter_flags()).ok_or("missing phpunit --filter value")?;
        if prior.is_empty()
            || !prior
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_:".contains(c))
        {
            return Err("PHPUnit already has a filter whose regex semantics are ambiguous".into());
        }
        // PHPUnit treats a plain filter as a case-insensitive substring.
        let merged = format!("/^(?=.*{}).*(?:{filter})/i", regex_escape(prior));
        Ok(Some((merged, used)))
    }
}

name_runner!(Go, "go", programs: &["go"], action: &["test"],
    fn global_input(&self, _path: &str, file: &str) -> bool {
        matches!(file, "go.mod" | "go.sum" | "go.work" | "go.work.sum")
    },
    fn detect(&self, root: &Path) -> Vec<ResolvedSuite> {
        super::discover::go(root)
    }
);

impl NameRunner for Go {
    fn filter_flags(&self) -> &'static [&'static str] {
        &["-run", "--run", "-test.run"]
    }

    fn accepts_separator(&self) -> bool {
        true
    }

    /// Arguments after `-args` go to the test binary, so filters precede it.
    fn filter_end(&self, own: &[String]) -> Option<usize> {
        own.iter().position(|a| a == "-args" || a == "--args")
    }
}

name_runner!(Swift, "swift", programs: &["swift", "swift-test"], action: &["test"],
    /// `swift test`, or the `swift-test` driver itself.
    fn recognizes(&self, command: &str, args: &[String]) -> bool {
        command == "swift-test" || (command == "swift" && leading_action(args, self.action()))
    },
    fn global_input(&self, _path: &str, file: &str) -> bool {
        matches!(file, "Package.swift" | "Package.resolved")
    },
    fn detect(&self, root: &Path) -> Vec<ResolvedSuite> {
        super::discover::swift(root)
    }
);

impl NameRunner for Swift {
    fn filter_flags(&self) -> &'static [&'static str] {
        &["--filter", "-s", "--specifier"]
    }
}

fn name_selection<R: NameRunner>(
    runner: &R,
    spec: &TestRunSpec,
    call: &ToolCall,
    tests: &[ImpactedTest],
) -> Result<Option<Narrowed>, String> {
    let names: BTreeSet<String> = tests
        .iter()
        .flat_map(|t| t.filters.iter().cloned())
        .collect();
    if names.is_empty() {
        return Ok(None);
    }
    if tests.iter().any(|t| t.filters.is_empty()) {
        return Err("cannot derive filters for every impacted test in this suite".into());
    }
    if call.script {
        return Err("cannot forward test-name filters safely through the package script".into());
    }
    let own = &spec.args[call.args_at..];
    if !runner.accepts_separator() && own.iter().any(|arg| arg == "--") {
        return Err("the invocation uses an end-of-options separator".into());
    }
    let mut filters = runner_filter_args(runner.name(), &names);
    let mut args = spec.args.clone();
    let end = runner
        .filter_end(own)
        .map_or(args.len(), |i| i + call.args_at);
    if call.script_args.iter().any(|a| runner.is_filter_arg(a)) {
        return Err("the package script already selects tests with its own filter".into());
    }
    let given: Vec<_> = (call.args_at..end)
        .filter(|i| runner.is_filter_arg(&args[*i]))
        .collect();
    let merged = match (given.as_slice(), filters.get(1)) {
        ([i], Some(filter)) => runner
            .merge_filter(&args, *i, filter)?
            .map(|merged| (*i, merged)),
        _ => None,
    };
    if let Some((i, (merged, used))) = merged {
        let flag = runner.filter_flags().first().copied().unwrap_or_default();
        args.splice(i..i + used, [flag.into(), merged]);
    } else if !given.is_empty() {
        return Err(format!(
            "`{}` already selects tests with its own `{}`",
            runner.name(),
            runner.filter_flags().first().copied().unwrap_or_default()
        ));
    } else {
        runner.prepare_filters(own, &mut filters)?;
        if call.npm_script && !own.iter().any(|a| a == "--") {
            filters.insert(0, "--".into());
        }
        args.splice(end..end, filters);
    }
    Ok(Some(Narrowed {
        args,
        names: names.into_iter().collect(),
        how: "test filter(s)".into(),
    }))
}

fn cargo_harness_has_selection(args: &[String]) -> bool {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--test-threads" | "--format" | "--color" | "--logfile" => {
                if args.next().is_none() {
                    return true;
                }
            }
            "--" => return true,
            value if !value.starts_with('-') => return true,
            _ => {}
        }
    }
    false
}

fn cargo_positional(args: &[String]) -> bool {
    let mut value = false;
    for arg in args.iter().take_while(|a| *a != "--") {
        if value {
            value = false;
            continue;
        }
        if !arg.starts_with('-') {
            return true;
        }
        value = matches!(
            arg.as_str(),
            "-p" | "--package"
                | "--exclude"
                | "--features"
                | "-F"
                | "--test"
                | "--bin"
                | "--example"
                | "--bench"
                | "--manifest-path"
                | "--target"
                | "--target-dir"
                | "-j"
                | "--jobs"
                | "--profile"
                | "--color"
                | "--config"
        );
    }
    false
}

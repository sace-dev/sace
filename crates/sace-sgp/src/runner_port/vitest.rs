//! Vitest: impacted test files appended relative to the tool's working directory.

use super::{Narrowed, RunnerBackend, ToolCall, file_changes_discovery, relative_to, safe_arg};
use crate::repo_config::ResolvedSuite;
use crate::runner_impact::ImpactTestPlan;
use crate::test_runner::TestRunSpec;
use std::collections::BTreeSet;
use std::path::Path;

pub(super) struct Vitest;

impl RunnerBackend for Vitest {
    fn name(&self) -> &'static str {
        "vitest"
    }

    fn programs(&self) -> &'static [&'static str] {
        &["vitest"]
    }

    fn owner(&self) -> &'static str {
        "node"
    }

    fn detect(&self, root: &Path) -> Vec<ResolvedSuite> {
        super::discover::vitest(root)
    }

    fn global_input(&self, _path: &str, file: &str) -> bool {
        [
            "vitest.config.",
            "vitest.workspace.",
            "vitest.setup.",
            "vite.config.",
        ]
        .iter()
        .any(|prefix| file.starts_with(prefix))
    }

    fn changes_discovery(&self, entry: &str, path: &Path) -> bool {
        entry.starts_with("vitest.workspace.")
            || ((entry.starts_with("vitest.config.") || entry.starts_with("vite.config."))
                && file_changes_discovery(
                    path,
                    &["include", "projects", "workspace", "root", "dir"],
                ))
    }

    fn narrow(
        &self,
        spec: &TestRunSpec,
        call: &ToolCall,
        plan: &ImpactTestPlan,
        _root: Option<&Path>,
        matched: bool,
    ) -> Result<Option<Narrowed>, String> {
        if !matched
            && let Some(test) = plan.tests.iter().find(|t| {
                let file = t.path.rsplit('/').next().unwrap_or(&t.path);
                !(file.contains(".test.") || file.contains(".spec."))
            })
        {
            return Err(format!(
                "impacted test `{}` is not a Vitest test file",
                test.path
            ));
        }
        vitest_selection(spec, call, plan)
    }
}

/// Vitest options taking a separate value (so it is never mistaken for a file filter).
const VITEST_VALUE_FLAGS: &[&str] = &[
    "-c",
    "--config",
    "-t",
    "--testNamePattern",
    "--project",
    "--reporter",
    "--outputFile",
    "--environment",
    "--pool",
    "--shard",
    "--mode",
    "--maxWorkers",
    "--minWorkers",
    "--testTimeout",
    "--hookTimeout",
    "--retry",
    "--bail",
];

/// Why Vitest arguments `args` cannot be narrowed by appending file filters (`None`: they can).
fn vitest_refusal(args: &[&str]) -> Option<String> {
    let mut i = 0;
    while let Some(arg) = args.get(i).copied() {
        if matches!(arg, "-r" | "--root" | "--dir")
            || arg.starts_with("--root=")
            || arg.starts_with("--dir=")
        {
            return Some(format!("`{arg}` moves the Vitest root"));
        }
        if arg == "--passWithNoTests" || arg.starts_with("--passWithNoTests=") {
            return Some(
                "`--passWithNoTests` would turn a filter matching nothing into a pass".into(),
            );
        }
        if VITEST_VALUE_FLAGS.contains(&arg) {
            i += 2;
            continue;
        }
        if matches!(
            arg,
            "related" | "watch" | "dev" | "bench" | "list" | "typecheck" | "init"
        ) {
            return Some(format!("`vitest {arg}` is not narrowed"));
        }
        if !arg.starts_with('-') && arg != "run" && arg != "--" {
            return Some(format!(
                "the command already selects `{arg}`; ran it as given"
            ));
        }
        i += 1;
    }
    None
}

/// Vitest: the impacted test files under the tool's working dir, appended
/// relative to it (Vitest keeps every test file whose path contains a filter: a superset).
fn vitest_selection(
    spec: &TestRunSpec,
    call: &ToolCall,
    plan: &ImpactTestPlan,
) -> Result<Option<Narrowed>, String> {
    let own = &spec.args[call.args_at.min(spec.args.len())..];
    // The script body's own vitest arguments, then the caller's.
    let given: Vec<&str> = call
        .script_args
        .iter()
        .chain(own)
        .map(String::as_str)
        .collect();
    if let Some(why) = vitest_refusal(&given) {
        return Err(why);
    }
    let mut files: BTreeSet<String> = BTreeSet::new();
    for t in &plan.tests {
        let Some(rel) = relative_to(&call.cwd, &t.path) else {
            continue;
        };
        if !safe_arg(rel) {
            return Err(format!("unsafe characters in test path `{}`", t.path));
        }
        files.insert(rel.to_string());
    }
    if files.is_empty() {
        return Ok(None);
    }
    let mut args = spec.args.clone();
    if call.npm_script && !own.iter().any(|a| a == "--") {
        args.push("--".to_string());
    }
    let names: Vec<String> = files.into_iter().collect();
    args.extend(names.iter().cloned());
    Ok(Some(Narrowed {
        args,
        names,
        how: "test file(s)".into(),
    }))
}

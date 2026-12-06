//! Quint: `quint test <module>.qnt` narrowed to the impacted `run` definitions of that module.

use super::{Narrowed, RunnerBackend, ToolCall, join_rel, module_call};
use crate::repo_config::ResolvedSuite;
use crate::runner_impact::{ImpactTestPlan, runner_filter_args};
use crate::test_runner::TestRunSpec;
use std::collections::BTreeSet;
use std::path::Path;

pub(super) struct Quint;

impl RunnerBackend for Quint {
    fn name(&self) -> &'static str {
        "quint"
    }

    fn programs(&self) -> &'static [&'static str] {
        &["quint"]
    }

    fn action(&self) -> &'static [&'static str] {
        &["test"]
    }

    fn owner(&self) -> &'static str {
        "quint"
    }

    fn detect(&self, root: &Path) -> Vec<ResolvedSuite> {
        super::discover::quint(root)
    }

    fn selects_by_name(&self) -> bool {
        true
    }

    fn forwards_through_scripts(&self) -> bool {
        false
    }

    fn local_module_ext(&self) -> Option<&'static str> {
        Some("qnt")
    }

    fn narrow(
        &self,
        spec: &TestRunSpec,
        call: &ToolCall,
        plan: &ImpactTestPlan,
        _root: Option<&Path>,
        _matched: bool,
    ) -> Result<Option<Narrowed>, String> {
        module_selection(spec, call, plan)
    }
}

/// Narrow a `quint test <module>.qnt` command to the impacted `run` definitions of THAT module by
/// appending an anchored `--match ^(a|b)$`. `quint test` takes ONE input module, so impacted runs
/// of other modules never narrow it; with none in this module, a caller's own `--match` (a second
/// one would silently replace it) or no `.qnt` input, the FULL command runs (a sound superset) and
/// the note says why.
fn module_selection(
    spec: &TestRunSpec,
    call: &ToolCall,
    plan: &ImpactTestPlan,
) -> Result<Option<Narrowed>, String> {
    let parsed = module_call(spec, call).ok_or("cannot locate the test action")?;
    let key = call.runner.name();
    if spec
        .args
        .iter()
        .skip(parsed.test_at + 1)
        .any(|a| a == "--match" || a.starts_with("--match="))
    {
        return Err(format!("`{key} test` already selects runs with `--match`"));
    }
    let file = parsed
        .file
        .ok_or("the command names no `.qnt` input module")?;
    let module = join_rel(&call.cwd, &file)?;
    let tests: Vec<_> = plan.tests.iter().filter(|t| t.path == module).collect();
    if tests.iter().any(|test| test.filters.is_empty()) {
        return Err(format!(
            "cannot derive filters for every test in `{module}`"
        ));
    }
    let names: BTreeSet<_> = tests
        .into_iter()
        .flat_map(|t| t.filters.iter().cloned())
        .collect();
    if names.is_empty() {
        return Err(format!("no impacted `{key}` runs in `{module}`"));
    }
    let mut args = spec.args.clone();
    args.extend(runner_filter_args(key, &names));
    Ok(Some(Narrowed {
        args,
        names: names.into_iter().collect(),
        how: format!("run(s) of `{module}`"),
    }))
}

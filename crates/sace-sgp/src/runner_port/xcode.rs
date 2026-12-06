//! `xcodebuild test`: impacted `XCTest` classes / methods as `-only-testing:` selectors.

use super::{Narrowed, RunnerBackend, ToolCall, has_ext, is_ident, test_class_of};
use crate::runner_impact::{ImpactTestPlan, ImpactedTest};
use crate::test_runner::TestRunSpec;
use std::collections::BTreeSet;
use std::path::Path;

pub(super) struct Xcode;

impl RunnerBackend for Xcode {
    fn name(&self) -> &'static str {
        "xcode"
    }

    fn programs(&self) -> &'static [&'static str] {
        &["xcodebuild"]
    }

    fn owner(&self) -> &'static str {
        "swift"
    }

    fn global_input(&self, _path: &str, file: &str) -> bool {
        file == "project.pbxproj"
    }

    /// Objective-C tests run under `xcodebuild` too.
    fn owns(&self, test: &ImpactedTest) -> bool {
        self.owner() == test.runner
            || self.name() == test.runner
            || has_ext(&test.path, &["m", "mm"])
    }

    fn forwards_through_scripts(&self) -> bool {
        false
    }

    fn narrow(
        &self,
        spec: &TestRunSpec,
        _call: &ToolCall,
        plan: &ImpactTestPlan,
        _root: Option<&Path>,
        _matched: bool,
    ) -> Result<Option<Narrowed>, String> {
        xcode_selection(spec, plan)
    }
}

/// `xcodebuild test`: one `-only-testing:<Target>/<Class>[/<method>]` per impacted Swift /
/// Objective-C test; `<Target>` is the nearest enclosing `*Tests` directory.
fn xcode_selection(spec: &TestRunSpec, plan: &ImpactTestPlan) -> Result<Option<Narrowed>, String> {
    if !spec
        .args
        .iter()
        .any(|a| a == "test" || a == "test-without-building")
    {
        return Err("no `test` / `test-without-building` action".into());
    }
    if spec.args.iter().any(|a| a.starts_with("-only-testing")) {
        return Err("the command already selects tests with -only-testing; ran it as given".into());
    }
    let mut ids: BTreeSet<String> = BTreeSet::new();
    for t in &plan.tests {
        if !has_ext(&t.path, &["swift", "m", "mm"]) {
            continue;
        }
        let target = t
            .path
            .split('/')
            .rev()
            .skip(1)
            .find(|d| d.ends_with("Tests") && is_ident(d))
            .ok_or_else(|| format!("no `*Tests` target directory above `{}`", t.path))?;
        let (class, method) = test_class_of(t).ok_or_else(|| {
            format!(
                "cannot derive the XCTest class of `{}` in `{}`",
                t.name, t.path
            )
        })?;
        ids.insert(match method {
            Some(m) => format!("{target}/{class}/{m}"),
            None => format!("{target}/{class}"),
        });
    }
    if ids.is_empty() {
        return Ok(None);
    }
    let mut args = spec.args.clone();
    args.extend(ids.iter().map(|id| format!("-only-testing:{id}")));
    Ok(Some(Narrowed {
        args,
        names: ids.into_iter().collect(),
        how: "test class(es) / method(s)".into(),
    }))
}

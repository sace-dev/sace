//! Gradle: one `<project>:test --tests <class>...` group per project owning impacted JVM tests.

use super::{Narrowed, RunnerBackend, ToolCall, has_ext, is_ident, safe_arg, test_class_of};
use crate::repo_config::ResolvedSuite;
use crate::runner_impact::{ImpactTestPlan, ImpactedTest};
use crate::test_runner::TestRunSpec;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub(super) struct Gradle;

impl RunnerBackend for Gradle {
    fn name(&self) -> &'static str {
        "gradle"
    }

    fn programs(&self) -> &'static [&'static str] {
        &["gradle", "gradlew"]
    }

    fn owner(&self) -> &'static str {
        "gradle"
    }

    fn detect(&self, root: &Path) -> Vec<ResolvedSuite> {
        super::discover::gradle(root)
    }

    fn global_input(&self, _path: &str, file: &str) -> bool {
        matches!(
            file,
            "build.gradle"
                | "build.gradle.kts"
                | "settings.gradle"
                | "settings.gradle.kts"
                | "gradle.properties"
                | "gradle-wrapper.properties"
                | "libs.versions.toml"
        )
    }

    fn forwards_through_scripts(&self) -> bool {
        false
    }

    fn narrow(
        &self,
        spec: &TestRunSpec,
        _call: &ToolCall,
        plan: &ImpactTestPlan,
        root: Option<&Path>,
        _matched: bool,
    ) -> Result<Option<Narrowed>, String> {
        gradle_selection(spec, plan, root)
    }
}

/// Gradle project path (`:`, `:app`, `:libs:core`) and fully-qualified test class of the JVM
/// test file `path` (`<module>/src/<sourceSet>/<java|kotlin|groovy|scala>/<pkg>/<File>`).
fn gradle_test_of(t: &ImpactedTest, repo_root: Option<&Path>) -> Result<(String, String), String> {
    let path = t.path.as_str();
    let (module, in_src) = if let Some(rest) = path.strip_prefix("src/") {
        ("", rest)
    } else {
        let at = path
            .find("/src/")
            .ok_or_else(|| format!("`{path}` is not under a Gradle `src/` dir"))?;
        (&path[..at], &path[at + 5..])
    };
    let mut parts = in_src.splitn(3, '/');
    let (_set, lang, file) = (parts.next(), parts.next(), parts.next());
    let (Some(lang), Some(file)) = (lang, file) else {
        return Err(format!(
            "`{path}` is not under `src/<sourceSet>/<language>/`"
        ));
    };
    if !matches!(lang, "java" | "kotlin" | "groovy" | "scala") {
        return Err(format!("`{path}` is not under a JVM source root"));
    }
    let (pkg_path, file_name) = file.rsplit_once('/').unwrap_or(("", file));
    let stem = file_name.split('.').next().unwrap_or(file_name);
    let class = match test_class_of(t) {
        Some((class, _)) => class,
        // Java requires a public top-level class to match its file name.
        None if has_ext(path, &["java"]) && is_ident(stem) => stem.to_string(),
        None => {
            return Err(format!(
                "cannot derive the test class of `{}` in `{path}`",
                t.name
            ));
        }
    };
    if !pkg_path
        .split('/')
        .all(|p| pkg_path.is_empty() || is_ident(p))
    {
        return Err(format!("`{path}` has a non-identifier package directory"));
    }
    let fqcn = if pkg_path.is_empty() {
        class
    } else {
        format!("{}.{class}", pkg_path.replace('/', "."))
    };
    if let Some(root) = repo_root {
        let dir = root.join(module);
        if !dir.join("build.gradle").is_file() && !dir.join("build.gradle.kts").is_file() {
            return Err(format!("no build.gradle(.kts) in `{module}` for `{path}`"));
        }
    }
    if !module
        .split('/')
        .all(|s| module.is_empty() || (safe_arg(s) && !s.contains('.')))
    {
        return Err(format!("unsupported Gradle module dir `{module}`"));
    }
    let project = if module.is_empty() {
        String::new()
    } else {
        format!(":{}", module.replace('/', ":"))
    };
    Ok((project, fqcn))
}

/// Gradle: exactly one `test` task (`test` -> one `<project>:test --tests <fqcn>...` group per
/// project owning an impacted JVM test; `:p:test` keeps only that project's classes).
fn gradle_selection(
    spec: &TestRunSpec,
    plan: &ImpactTestPlan,
    repo_root: Option<&Path>,
) -> Result<Option<Narrowed>, String> {
    if spec
        .args
        .iter()
        .any(|a| a == "--tests" || a.starts_with("--tests="))
    {
        return Err("the command already selects tests with --tests; ran it as given".into());
    }
    let tasks: Vec<usize> = spec
        .args
        .iter()
        .enumerate()
        .filter(|(_, a)| *a == "test" || (a.ends_with(":test") && !a.starts_with('-')))
        .map(|(i, _)| i)
        .collect();
    let [task_at] = tasks[..] else {
        return Err(format!(
            "expected exactly one `test` task, found {}",
            tasks.len()
        ));
    };
    let mut by_project: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for t in &plan.tests {
        if !has_ext(&t.path, &["java", "kt", "groovy", "scala"]) {
            continue;
        }
        let (project, fqcn) = gradle_test_of(t, repo_root)?;
        by_project.entry(project).or_default().insert(fqcn);
    }
    let task = spec.args[task_at].as_str();
    if let Some(project) = task.strip_suffix(":test").filter(|_| task != "test") {
        by_project.retain(|p, _| p == project);
    }
    if by_project.is_empty() {
        return Ok(None);
    }
    let mut group: Vec<String> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    for (project, classes) in &by_project {
        group.push(if task == "test" {
            format!("{project}:test")
        } else {
            task.to_string()
        });
        for fqcn in classes {
            group.extend(["--tests".to_string(), fqcn.clone()]);
            names.push(fqcn.clone());
        }
    }
    let mut args: Vec<String> = spec.args[..task_at].to_vec();
    args.extend(group);
    args.extend(spec.args[task_at + 1..].iter().cloned());
    Ok(Some(Narrowed {
        args,
        names,
        how: "test class(es)".into(),
    }))
}

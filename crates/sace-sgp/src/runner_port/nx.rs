//! Nx: `affected` / `run-many` narrowed to impacted projects, one project's `test` target to its
//! impacted test files.

use super::{Narrowed, RunnerBackend, ToolCall, flag_value, safe_arg};
use crate::repo_config::ResolvedSuite;
use crate::runner_impact::ImpactTestPlan;
use crate::test_runner::TestRunSpec;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

pub(super) struct Nx;

impl RunnerBackend for Nx {
    fn name(&self) -> &'static str {
        "nx"
    }

    fn programs(&self) -> &'static [&'static str] {
        &["nx"]
    }

    /// Nx projects can hold tests of any runner convention.
    fn owner(&self) -> &'static str {
        ""
    }

    fn detect(&self, root: &Path) -> Vec<ResolvedSuite> {
        super::discover::nx(root)
    }

    fn global_input(&self, _path: &str, file: &str) -> bool {
        matches!(file, "nx.json" | "project.json")
    }

    fn forwards_through_scripts(&self) -> bool {
        false
    }

    fn narrow(
        &self,
        spec: &TestRunSpec,
        call: &ToolCall,
        plan: &ImpactTestPlan,
        root: Option<&Path>,
        _matched: bool,
    ) -> Result<Option<Narrowed>, String> {
        nx_selection(spec, call, plan, root)
    }
}

/// Nx project `(name, root dir)` owning `path`: the nearest `project.json` (its `name`), else
/// the nearest non-root `package.json` with a `name`.
fn nx_project_of(root: &Path, path: &str) -> Result<(String, String), String> {
    let mut dir = Path::new(path).parent();
    while let Some(d) = dir {
        let rel = d.to_string_lossy().replace('\\', "/");
        for (manifest, root_ok) in [("project.json", true), ("package.json", false)] {
            if rel.is_empty() && !root_ok {
                continue;
            }
            let Ok(text) = fs::read_to_string(root.join(d).join(manifest)) else {
                continue;
            };
            let json: Value = serde_json::from_str(&text)
                .map_err(|e| format!("{rel}/{manifest} is not JSON: {e}"))?;
            if let Some(name) = json.get("name").and_then(Value::as_str) {
                return Ok((name.to_string(), rel));
            }
            if manifest == "project.json" {
                return Err(format!("`{rel}/project.json` has no `name`"));
            }
        }
        dir = d.parent();
    }
    Err(format!("no Nx project owns `{path}`"))
}

/// Nx options of `nx affected` that only drive its git diff (dropped by the rewrite).
const NX_AFFECTED_ONLY: &[&str] = &["--base", "--head", "--files"];

/// Nx: impacted projects (`affected` -> `run-many --projects`, `run-many` gets `--projects`) or,
/// for one project (`run <p>:<target>` / `<target> <p>`), its impacted test files after `--`.
fn nx_selection(
    spec: &TestRunSpec,
    call: &ToolCall,
    plan: &ImpactTestPlan,
    repo_root: Option<&Path>,
) -> Result<Option<Narrowed>, String> {
    let root = repo_root.ok_or("no repo_root to read the Nx workspace from")?;
    if !root.join(&call.cwd).join("nx.json").is_file() {
        return Err("no `nx.json` in the Nx working directory".into());
    }
    if !call.cwd.is_empty() {
        return Err("Nx must run from the repository root".into());
    }
    // Project -> its root and impacted test files (relative to the project root).
    let mut projects: BTreeMap<String, (String, BTreeSet<String>)> = BTreeMap::new();
    for t in &plan.tests {
        let (name, dir) = nx_project_of(root, &t.path)?;
        if !safe_arg(&name) {
            return Err(format!("unsafe characters in Nx project name `{name}`"));
        }
        let rel = if dir.is_empty() {
            t.path.clone()
        } else {
            t.path
                .strip_prefix(&format!("{dir}/"))
                .unwrap_or(&t.path)
                .to_string()
        };
        let entry = projects
            .entry(name)
            .or_insert_with(|| (dir, BTreeSet::new()));
        entry.1.insert(rel);
    }
    if projects.is_empty() {
        return Ok(None);
    }
    let prefix = &spec.args[..call.args_at.min(spec.args.len())];
    let own = &spec.args[call.args_at.min(spec.args.len())..];
    let Some(sub_at) = own.iter().position(|a| !a.starts_with('-')) else {
        return Err("no Nx command".into());
    };
    let sub = own[sub_at].as_str();
    let rebuild = |tail: Vec<String>| -> Vec<String> {
        prefix
            .iter()
            .chain(own[..sub_at].iter())
            .cloned()
            .chain(tail)
            .collect()
    };
    let rest = &own[sub_at + 1..];
    if sub == "affected" || sub.starts_with("affected:") || sub == "run-many" {
        let mut tail = vec!["run-many".to_string()];
        if let Some(target) = sub.strip_prefix("affected:") {
            tail.extend(["-t".to_string(), target.to_string()]);
        }
        let mut targets: Vec<&str> = sub.strip_prefix("affected:").into_iter().collect();
        let mut wanted: Option<BTreeSet<String>> = None;
        let mut i = 0;
        while i < rest.len() {
            if let Some((list, used)) = flag_value(rest, i, &["--targets", "--target", "-t"]) {
                targets.extend(list.split(',').map(str::trim));
                tail.extend(rest[i..i + used].iter().cloned());
                i += used;
            } else if let Some((list, used)) = flag_value(rest, i, &["--projects", "-p"]) {
                wanted = Some(list.split(',').map(str::trim).map(String::from).collect());
                i += used;
            } else if let Some((_, used)) = flag_value(rest, i, NX_AFFECTED_ONLY) {
                i += used;
            } else if matches!(rest[i].as_str(), "--all" | "--uncommitted" | "--untracked") {
                i += 1;
            } else {
                tail.push(rest[i].clone());
                i += 1;
            }
        }
        // Other targets (build, lint, e2e) must still run for every affected project.
        if targets != ["test"] {
            return Err(format!(
                "target(s) `{}` are not exactly `test`",
                targets.join(",")
            ));
        }
        let names: Vec<String> = projects
            .keys()
            .filter(|p| wanted.as_ref().is_none_or(|w| w.contains(*p)))
            .cloned()
            .collect();
        if names.is_empty() {
            return Ok(None);
        }
        tail.push(format!("--projects={}", names.join(",")));
        let how = if sub == "run-many" {
            "project(s)"
        } else {
            "project(s) (`nx affected` rewritten to `nx run-many`: the sandbox has no `.git` to diff)"
        };
        return Ok(Some(Narrowed {
            args: rebuild(tail),
            names,
            how: how.into(),
        }));
    }
    let split = |s: &str| {
        let mut parts = s.split(':').map(ToString::to_string);
        (parts.next(), parts.next())
    };
    let (project, target) = if sub == "run" {
        rest.first().map(String::as_str).map_or((None, None), split)
    } else if sub.contains(':') {
        split(sub)
    } else {
        (
            rest.iter().find(|a| !a.starts_with('-')).cloned(),
            Some(sub.to_string()),
        )
    };
    if target.as_deref() != Some("test") {
        return Err(format!(
            "target `{}` is not `test`",
            target.unwrap_or_default()
        ));
    }
    let Some(project) = project else {
        return Err(format!("unsupported Nx command `{sub}`"));
    };
    let Some((_, files)) = projects.get(&project) else {
        return Ok(None);
    };
    if let Some(bad) = files.iter().find(|f| !safe_arg(f)) {
        return Err(format!("unsafe characters in test path `{bad}`"));
    }
    let mut args = spec.args.clone();
    if !own.iter().any(|a| a == "--") {
        args.push("--".to_string());
    }
    let names: Vec<String> = files.iter().cloned().collect();
    args.extend(names.iter().cloned());
    Ok(Some(Narrowed {
        args,
        names,
        how: "test file(s)".into(),
    }))
}

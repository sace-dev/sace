//! Suite selection and Cargo dependency fallback analysis for `sace impacted-tests`.

use super::super::Result;
use super::cache::Graph;
use sace_mcp::repo_config::ResolvedSuite;
use sace_mcp::runner_impact::{ImpactTestPlan, suite_covers};
use sace_mcp::test_runner::{
    TestRunSpec, apply_in_suite, cargo_package_of, scope_to_packages, test_runner_kind,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// What one run of the command decided.
pub(super) struct Context<'a> {
    pub(super) root: &'a Path,
    pub(super) changed: &'a BTreeSet<String>,
    pub(super) global: Option<&'a str>,
    /// The `cwd` of every suite that has one: the programs those suites test.
    pub(super) programs: BTreeSet<String>,
    pub(super) graph: Option<&'a std::result::Result<Graph, String>>,
    pub(super) plan: Option<&'a ImpactTestPlan>,
}

/// One suite to run: its (possibly narrowed) command and why.
pub(super) struct Selection {
    pub(super) name: String,
    pub(super) spec: TestRunSpec,
    pub(super) env: Vec<(String, String)>,
    /// Impacted test names it runs (`None`: the full command or a package-level run).
    pub(super) tests: Option<Vec<String>>,
    pub(super) fallback_to_full: bool,
    pub(super) reason: String,
}

impl Context<'_> {
    /// The run of suite `name`, or `None` when no change reaches it.
    pub(super) fn select(&self, name: &str, suite: &ResolvedSuite) -> Result<Option<Selection>> {
        let root = Some(self.root);
        let touched: Vec<&String> = self
            .changed
            .iter()
            .filter(|path| suite_covers(suite, path, root))
            .collect();
        let (program, args) = suite
            .command
            .split_first()
            .ok_or_else(|| format!("suite `{name}` has no command"))?;
        let mut spec = TestRunSpec::new(program.clone(), args.to_vec(), None, None);
        spec.cwd.clone_from(&suite.cwd);
        let full = |reason: String| Selection {
            name: name.to_owned(),
            spec: spec.clone(),
            env: suite.env.clone(),
            tests: None,
            fallback_to_full: true,
            reason,
        };
        if let Some(global) = self.global {
            return Ok(Some(full(global.to_owned())));
        }
        let Some(graph) = self.graph else {
            return Ok(None);
        };
        let graph = match graph {
            Ok(graph) => graph,
            Err(error) => {
                let reason = format!("the symbol graph is unavailable: {error}");
                if touched.is_empty() {
                    return Ok(self
                        .upstream_change(suite, &spec)
                        .map(|why| full(format!("{reason}; {why}"))));
                }
                return Ok(Some(full(reason)));
            }
        };
        if let Some(mention) = self.mentioned(suite, graph)? {
            return Ok(Some(full(mention)));
        }
        for path in &touched {
            if self.root.join(path).is_file() && !graph.holds(path)? {
                return Ok(Some(full(format!(
                    "`{path}` is not in the symbol graph (no adapter imports it)"
                ))));
            }
        }
        let Some(plan) = self.plan else {
            return Ok(None);
        };
        let own = ImpactTestPlan {
            tests: plan
                .tests
                .iter()
                .filter(|t| suite.matches.is_empty() || suite_covers(suite, &t.path, root))
                .cloned()
                .collect(),
            ..plan.clone()
        };
        if plan.fallback_to_full {
            let reason = plan
                .fallback_reason
                .clone()
                .unwrap_or_else(|| "the impact walk fell back".to_owned());
            if touched.is_empty() && own.tests.is_empty() {
                // None of the suite's own files changed, but its Cargo workspace may build one
                // that did (an adapter workspace with a path dependency on a core crate).
                return Ok(self
                    .upstream_change(suite, &spec)
                    .map(|why| full(format!("{reason}; {why}"))));
            }
            if let Some(scoped) = self.crate_closure(&spec, &touched)? {
                return Ok(Some(Selection {
                    reason: format!(
                        "{reason}; running the reverse-dependency closure of the touched crates"
                    ),
                    spec: scoped,
                    fallback_to_full: false,
                    ..full(String::new())
                }));
            }
            return Ok(Some(full(reason)));
        }
        if own.tests.is_empty() {
            return Ok(None);
        }
        let (narrowed, run) = apply_in_suite(spec.clone(), &own, root, Some(suite));
        let note = run.note.unwrap_or_default();
        let note = note.strip_prefix("impacted_only: ").unwrap_or(&note);
        Ok(Some(Selection {
            fallback_to_full: run.tests.is_none(),
            tests: run.tests,
            reason: note.to_owned(),
            spec: narrowed,
            ..full(String::new())
        }))
    }

    /// A reason when a source this suite covers names a changed file it does not cover (by
    /// path or file name, or by the directory of the suite testing it): such a file is read or
    /// launched at test time (`include_str!`, fixtures, sidecar programs), outside the graph.
    fn mentioned(&self, suite: &ResolvedSuite, graph: &Graph) -> Result<Option<String>> {
        let root = Some(self.root);
        let mut patterns = BTreeSet::new();
        for path in self.changed {
            patterns.insert(path.clone());
            let parts: Vec<&str> = path.split('/').collect();
            if suite_covers(suite, path, root) {
                // `../sace-mcp/src/lib.rs` from a sibling crate.
                if parts.len() >= 4 {
                    patterns.insert(parts[1..].join("/"));
                }
                continue;
            }
            // A bare file name names data (fixtures, docs, assets); source files the graph
            // holds are named by path, and their bare names (`main.rs`) are everywhere.
            if let Some(file) = parts.last().filter(|f| f.contains('.'))
                && !graph.holds(path)?
            {
                patterns.insert((*file).to_owned());
            }
            // Another suite's directory is a program this suite's tests may launch (a sidecar).
            patterns.extend(
                self.programs
                    .iter()
                    .filter(|dir| path.starts_with(&format!("{dir}/")))
                    .cloned(),
            );
        }
        let mut command = sace_host::command("git");
        command.current_dir(self.root).args([
            "grep",
            "-I",
            "-o",
            "-F",
            "--untracked",
            "--full-name",
        ]);
        for pattern in &patterns {
            command.arg("-e").arg(pattern);
        }
        command.arg("--");
        if suite.matches.is_empty() {
            command.arg(format!(
                ":(glob){}",
                suite.cwd.as_deref().map_or_else(
                    || "**".to_owned(),
                    |cwd| format!("{}/**", cwd.trim_end_matches('/'))
                )
            ));
        } else {
            command.args(suite.matches.iter().map(|glob| format!(":(glob){glob}")));
        }
        command.args(
            self.changed
                .iter()
                .filter(|path| suite_covers(suite, path, root))
                .map(|path| format!(":(exclude,literal){path}")),
        );
        let output = command.output()?;
        // 1: no match.
        if output.status.code() == Some(1) {
            return Ok(None);
        }
        if !output.status.success() {
            return Err(format!(
                "git grep failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )
            .into());
        }
        let hit = String::from_utf8_lossy(&output.stdout);
        Ok(hit.lines().next().map(|line| {
            let (file, text) = line.split_once(':').unwrap_or((line, ""));
            format!("`{file}` names `{text}`, a changed path outside the symbol graph")
        }))
    }

    /// Why Cargo suite `suite` (run as `spec`) is reached by a change outside the files it
    /// covers: a changed file inside a local package its Cargo workspace builds ([`local_crates`]).
    /// Fails closed (a reason) when that workspace's Cargo metadata cannot be read.
    pub(super) fn upstream_change(
        &self,
        suite: &ResolvedSuite,
        spec: &TestRunSpec,
    ) -> Option<String> {
        if !matches!(test_runner_kind(spec), Some("nextest" | "cargo")) || self.changed.is_empty() {
            return None;
        }
        let dir = suite
            .cwd
            .as_deref()
            .map_or_else(|| self.root.to_path_buf(), |cwd| self.root.join(cwd));
        let crates = match local_crates(&dir) {
            Ok(crates) => crates,
            Err(error) => {
                return Some(format!(
                    "cannot read the Cargo dependencies of the suite's workspace: {error}"
                ));
            }
        };
        let root = canonical(self.root);
        let repo_relative_posix = |path: &str| path.replace(std::path::MAIN_SEPARATOR, "/");
        self.changed.iter().find_map(|path| {
            let path = repo_relative_posix(path);
            let file = root.join(&path);
            crates
                .iter()
                .filter(|dir| file.starts_with(dir))
                .max_by_key(|dir| dir.components().count())
                .map(|dir| {
                    let package = match dir.strip_prefix(&root) {
                        Ok(relative) => repo_relative_posix(&relative.to_string_lossy()),
                        Err(_) => dir.display().to_string(),
                    };
                    format!(
                        "`{path}` changed in `{package}`, a local package the suite's Cargo workspace \
                         builds"
                    )
                })
        })
    }

    /// `spec` scoped to the touched crates and every workspace crate depending on them, when
    /// it is an unscoped Cargo workspace run and every touched file belongs to a crate.
    fn crate_closure(
        &self,
        spec: &TestRunSpec,
        touched: &[&String],
    ) -> Result<Option<TestRunSpec>> {
        if !matches!(test_runner_kind(spec), Some("nextest" | "cargo")) || touched.is_empty() {
            return Ok(None);
        }
        let mut packages = BTreeSet::new();
        for path in touched {
            if Path::new(path.as_str())
                .extension()
                .is_none_or(|ext| ext != "rs")
            {
                return Ok(None);
            }
            match cargo_package_of(self.root, path) {
                Some(package) => packages.insert(package),
                None => return Ok(None),
            };
        }
        let closure = reverse_dependency_closure(self.root, &packages)?;
        Ok(scope_to_packages(spec, &closure))
    }
}

/// Directories holding a program `suite` tests (a sidecar other suites may launch): its `cwd`
/// and the literal prefix of each `match` glob, when two or more segments deep (`adapters/py`,
/// never `crates`).
pub(super) fn program_dirs(suite: &ResolvedSuite) -> Vec<String> {
    let globs = suite.matches.iter().map(|glob| {
        glob.split('/')
            .take_while(|part| !part.contains(['*', '?', '[', '{']))
            .collect::<Vec<_>>()
    });
    let cwd = suite
        .cwd
        .iter()
        .map(|cwd| cwd.trim_end_matches('/').split('/').collect::<Vec<_>>());
    cwd.chain(globs)
        .filter(|parts| parts.len() >= 2 && !parts.iter().any(|p| p.is_empty() || *p == "."))
        .map(|parts| parts.join("/"))
        .collect()
}

/// `packages` plus every workspace member depending on one of them (normal, dev or build
/// dependency), transitively, from `cargo metadata --no-deps`.
fn reverse_dependency_closure(
    root: &Path,
    packages: &BTreeSet<String>,
) -> Result<BTreeSet<String>> {
    let metadata = cargo_metadata(root)?;
    let mut dependents: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let members = metadata["packages"].as_array().cloned().unwrap_or_default();
    for package in &members {
        let Some(name) = package["name"].as_str() else {
            continue;
        };
        for dependency in package["dependencies"].as_array().into_iter().flatten() {
            if let Some(dep) = dependency["name"].as_str() {
                dependents
                    .entry(dep.to_owned())
                    .or_default()
                    .insert(name.to_owned());
            }
        }
    }
    let mut closure = packages.clone();
    let mut queue: Vec<String> = packages.iter().cloned().collect();
    while let Some(package) = queue.pop() {
        for dependent in dependents.get(&package).into_iter().flatten() {
            if closure.insert(dependent.clone()) {
                queue.push(dependent.clone());
            }
        }
    }
    Ok(closure)
}

/// `cargo metadata --no-deps` of the Cargo workspace holding `dir`.
fn cargo_metadata(dir: &Path) -> Result<Value> {
    let output = sace_host::program_command("cargo", None)
        .current_dir(sace_host::plain_path(dir))
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "cargo metadata failed in {}: {}",
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

/// `path` canonicalized, or as given when it cannot be (it does not exist).
pub(super) fn canonical(path: &Path) -> PathBuf {
    sace_host::canonical_plain(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The (canonical) directories of every local package the Cargo workspace holding `dir` builds:
/// its members and, transitively, their path dependencies (the members' dev dependencies too,
/// only normal and build dependencies past them), each read from the `cargo metadata` of the
/// workspace it belongs to, so a dependency's own `workspace = true` paths resolve as Cargo
/// resolves them.
pub(super) fn local_crates(dir: &Path) -> Result<BTreeSet<PathBuf>> {
    /// Package directory -> its path dependencies (directory, whether a dev dependency).
    type Packages = BTreeMap<PathBuf, Vec<(PathBuf, bool)>>;
    fn load(dir: &Path, packages: &mut Packages) -> Result<Vec<PathBuf>> {
        let metadata = cargo_metadata(dir)?;
        let mut members = Vec::new();
        for package in metadata["packages"].as_array().into_iter().flatten() {
            let Some(manifest) = package["manifest_path"].as_str().map(Path::new) else {
                continue;
            };
            let Some(home) = manifest.parent().map(canonical) else {
                continue;
            };
            let dependencies = package["dependencies"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|dependency| {
                    let path = dependency["path"].as_str()?;
                    Some((
                        canonical(Path::new(path)),
                        dependency["kind"].as_str() == Some("dev"),
                    ))
                })
                .collect();
            packages.insert(home.clone(), dependencies);
            members.push(home);
        }
        Ok(members)
    }
    let mut packages = Packages::new();
    let members: BTreeSet<PathBuf> = load(dir, &mut packages)?.into_iter().collect();
    let mut seen = BTreeSet::new();
    let mut queue: Vec<PathBuf> = members.iter().cloned().collect();
    while let Some(package) = queue.pop() {
        if !seen.insert(package.clone()) {
            continue;
        }
        if !packages.contains_key(&package) {
            load(&package, &mut packages)?;
        }
        let member = members.contains(&package);
        queue.extend(
            packages
                .get(&package)
                .into_iter()
                .flatten()
                .filter(|(_, dev)| member || !dev)
                .map(|(dependency, _)| dependency.clone()),
        );
    }
    Ok(seen)
}

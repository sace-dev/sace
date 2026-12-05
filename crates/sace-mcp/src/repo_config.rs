//! Optional, sparse `sace.toml` repo facts (issue #142).
//!
//! A repository MAY commit a `sace.toml` at its root recording what auto-detection cannot know
//! or gets wrong: adapter roots and path globs, named test commands, the paths the `run_tests`
//! sandbox relies on, and Git bridge defaults. Four rules shape it:
//!
//! 1. **Optional and sparse.** No file means today's auto-detection, unchanged. Every key is an
//!    override; nothing restates the repo.
//! 2. **Validated on commit.** `sace.toml` is an ordinary container (imported by the built-in
//!    `config` adapter), so it is edited through transactions, and the `commit` tool refuses a
//!    commit that leaves it invalid or pointing at a path the commit removed
//!    ([`snapshot::check_commit`]), naming the key.
//! 3. **The snapshot is the source of truth.** It is read from a snapshot
//!    ([`snapshot::load`]), never from the host checkout. Git settings live in the optional
//!    `[bridges.git]` section.
//! 4. **Repo facts only.** Secrets, ports, worker and memory limits and absolute paths are
//!    refused. A value a machine must provide is NAMED (`requires_local`) and set in the repo's
//!    `local.toml`, which lives in SACE's local state (`{data_dir}/{repo_id}.local.toml`), never
//!    in the checkout ([`LocalConfig`]).

pub mod snapshot;
pub mod value;

use sace_adapter_text::pattern::Pattern;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use value::Value;

/// Repo-relative path of the committed file.
pub const CONFIG_PATH: &str = "sace.toml";

/// Largest accepted `sace.toml` / `local.toml`.
pub const MAX_CONFIG_BYTES: usize = 64 * 1024;

/// One problem with a config file: the dotted key it concerns (`adapters[0].root`, `""` for the
/// whole file) and what is wrong.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ConfigIssue {
    pub key: String,
    pub message: String,
}

impl ConfigIssue {
    fn new(key: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for ConfigIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.key.is_empty() {
            f.write_str(&self.message)
        } else {
            write!(f, "{}: {}", self.key, self.message)
        }
    }
}

/// `issues` as one line per issue, prefixed with `file`.
pub fn render_issues(file: &str, issues: &[ConfigIssue]) -> String {
    issues
        .iter()
        .map(|i| format!("{file}: {i}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The error message of a commit refused by [`snapshot::check_commit`].
pub fn commit_refusal(issues: &[ConfigIssue]) -> String {
    format!(
        "commit refused: it leaves {CONFIG_PATH} invalid or stale (the tx stays open; fix \
         {CONFIG_PATH} in this tx and commit again)\n{}",
        render_issues(CONFIG_PATH, issues)
    )
}

/// The compiled path globs of a [`RepoConfig`] (see [`RepoConfig::admits`]).
#[derive(Debug, Clone, Default)]
pub struct PathScope {
    exclude: Vec<Pattern>,
    /// language -> (include, exclude); an empty include admits everything.
    adapters: BTreeMap<String, (Vec<Pattern>, Vec<Pattern>)>,
}

impl PathScope {
    /// Whether `language` may import repo-relative `path`.
    pub fn admits(&self, language: &str, path: &str) -> bool {
        let any = |patterns: &[Pattern]| patterns.iter().any(|p| p.matches(path));
        if any(&self.exclude) {
            return false;
        }
        match self.adapters.get(language) {
            None => true,
            Some((include, exclude)) => !any(exclude) && (include.is_empty() || any(include)),
        }
    }
}

/// The parsed, validated `sace.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RepoConfig {
    pub repo: RepoSection,
    pub adapters: Vec<AdapterSection>,
    pub tests: BTreeMap<String, TestSuite>,
    pub sandbox: SandboxSection,
    pub policy: sace_model::RepoPolicy,
    #[serde(rename = "bridges.git")]
    pub git: GitBridge,
}

/// `[repo]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RepoSection {
    /// Globs no adapter imports (on top of each adapter's own exclusions).
    pub exclude: Vec<String>,
}

/// The values `[adapters.typescript] checker` accepts (the built-in TypeScript adapter's
/// `Checker`): `auto` prefers `tsgo` and falls back to `tsc`; `tsgo` / `tsc` allow only that one.
pub const TYPESCRIPT_CHECKERS: [&str; 3] = ["auto", "tsgo", "tsc"];

/// One adapter entry, written either as an `[[adapters]]` array entry with a `lang` key or as
/// an `[adapters.<lang>]` table: layout facts for an adapter registered for the repo. The
/// command that runs the adapter stays in the server's registry (it is machine-specific).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct AdapterSection {
    pub lang: String,
    /// Directory the adapter resolves from instead of walking up from each file (TypeScript:
    /// the workspace root; `tsconfig` `paths` resolve from its project file).
    pub root: Option<String>,
    /// The project file the adapter reads its settings from (TypeScript: the `tsconfig`).
    pub project: Option<String>,
    /// When set, the adapter imports only paths matching one of these globs. For the built-in
    /// `text` adapter they are ADDED to its registered patterns.
    pub include: Vec<String>,
    /// Paths the adapter never imports.
    pub exclude: Vec<String>,
    /// `typescript` only: which compiler validates staged sources (one of
    /// [`TYPESCRIPT_CHECKERS`]; unset means `auto`).
    pub checker: Option<String>,
}

/// One `[tests.<name>]` suite.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TestSuite {
    /// Program and arguments (`run_tests(suite: name)` runs exactly this).
    pub command: Vec<String>,
    /// Working directory inside the sandbox (repo-relative; default the repo root).
    pub cwd: Option<String>,
    /// Test files this suite runs (`find_impacted_tests` groups impacted tests by suite).
    #[serde(rename = "match")]
    pub matches: Vec<String>,
    pub env: BTreeMap<String, String>,
    /// Environment variables each machine must provide (in `local.toml` `[env]`, or the
    /// server's own environment); the values are never committed.
    pub requires_local: Vec<String>,
    pub runner: Option<String>,
    pub narrow: Option<NarrowTemplate>,
}

/// `[sandbox]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SandboxSection {
    /// Host directories the `run_tests` sandbox links instead of rebuilding (installed
    /// dependencies, virtualenvs, or prebuilt outputs that would otherwise be isolated).
    pub reuse: Vec<String>,
    /// Extra repo-relative directories (or single-segment directory names) the `run_tests`
    /// sandbox isolates from `repo_root` in addition to the default build-output directories.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub isolate: Vec<String>,
}

/// `[bridges.git]`: defaults for `git pull` / `git status` (each field falls back to the
/// built-in default when absent).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct GitBridge {
    pub remote: Option<String>,
    pub branch: Option<String>,
    pub tracking_ref: Option<String>,
    /// `forge`: `github`, `gitlab`, `bitbucket`, `azure-devops` or `none` (detected from the
    /// remote URL when absent).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forge: Option<String>,
    /// `forge_host`: the forge's web host (`host[:port]`) when it differs from the remote's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forge_host: Option<String>,
}

impl GitBridge {
    /// Resolve the Git bridge, deriving the default tracking ref from its remote and branch.
    #[must_use]
    pub fn export_target(&self) -> sace_git::pr::GitTarget {
        let builtin = sace_git::pr::GitTarget::default();
        let remote = self.remote.clone().unwrap_or(builtin.remote);
        let branch = self.branch.clone().unwrap_or(builtin.branch);
        let tracking_ref = self
            .tracking_ref
            .clone()
            .unwrap_or_else(|| format!("{remote}-{branch}"));
        sace_git::pr::GitTarget {
            remote,
            branch,
            tracking_ref,
            forge: self
                .forge
                .as_deref()
                .and_then(sace_git::forge::ForgeKind::parse),
            forge_host: self.forge_host.clone(),
        }
    }

    /// `self`, with each field `local` sets replaced.
    #[must_use]
    pub fn overlaid(&self, local: &Self) -> Self {
        Self {
            remote: local.remote.clone().or_else(|| self.remote.clone()),
            branch: local.branch.clone().or_else(|| self.branch.clone()),
            tracking_ref: local
                .tracking_ref
                .clone()
                .or_else(|| self.tracking_ref.clone()),
            forge: local.forge.clone().or_else(|| self.forge.clone()),
            forge_host: local.forge_host.clone().or_else(|| self.forge_host.clone()),
        }
    }
}

/// The per-machine `local.toml` (`{data_dir}/{repo_id}.local.toml`): machine values and
/// overrides that must never be committed. It may hold secrets and ports; it may NOT change the
/// graph (`[repo]`, `[[adapters]]`), so every machine imports the same snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LocalConfig {
    /// Machine values handed to every suite run (and satisfying `requires_local`).
    pub env: BTreeMap<String, String>,
    pub tests: BTreeMap<String, LocalSuite>,
    #[serde(rename = "bridges.git")]
    pub git: GitBridge,
}

/// A `local.toml` `[tests.<name>]`: overrides of the committed suite field by field (a suite
/// that is only local must set `command`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LocalSuite {
    pub command: Option<Vec<String>>,
    pub cwd: Option<String>,
    #[serde(rename = "match")]
    pub matches: Option<Vec<String>>,
    pub runner: Option<String>,
    pub narrow: Option<NarrowTemplate>,
    pub env: BTreeMap<String, String>,
}

/// A suite resolved for one run: committed suite, local overrides and machine values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedSuite {
    pub name: String,
    pub matches: Vec<String>,
    pub runner: Option<String>,
    pub narrow: Option<NarrowTemplate>,
    pub command: Vec<String>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
}

/// Local file name of `repo_id`'s `local.toml` inside the data dir.
pub fn local_file_name(repo_id: &str) -> String {
    format!("{repo_id}.local.toml")
}

impl RepoConfig {
    /// Parse and validate `sace.toml` text, collecting every issue.
    pub fn parse(text: &str) -> Result<Self, Vec<ConfigIssue>> {
        let root = parse_root(text)?;
        let mut issues = Vec::new();
        let config = Self::from_root(root, &mut issues);
        if issues.is_empty() {
            Ok(config)
        } else {
            Err(issues)
        }
    }

    fn from_root(root: BTreeMap<String, Value>, issues: &mut Vec<ConfigIssue>) -> Self {
        parse_repo_config(root, issues).repo
    }

    /// Paths this config names that `paths` (every container path of a snapshot) does not hold:
    /// `adapters[i].root` / `project` and `tests.<name>.cwd` must name a file or a directory
    /// holding at least one file of the snapshot. Globs and `sandbox.reuse` (host directories
    /// such as `node_modules`, never in the graph) are not checked here.
    pub fn dangling_paths(&self, paths: &BTreeSet<String>) -> Vec<ConfigIssue> {
        let mut out = Vec::new();
        let mut check = |key: String, path: &str| {
            if !path_exists(paths, path) {
                out.push(ConfigIssue::new(
                    key,
                    format!(
                        "`{path}` names no file or directory in this snapshot (renamed or \
                         deleted?); update `{CONFIG_PATH}` in the same commit"
                    ),
                ));
            }
        };
        for (i, a) in self.adapters.iter().enumerate() {
            if let Some(root) = &a.root {
                check(format!("adapters[{i}].root"), root);
            }
            if let Some(project) = &a.project {
                check(format!("adapters[{i}].project"), project);
            }
        }
        for (name, suite) in &self.tests {
            if let Some(cwd) = &suite.cwd {
                check(format!("tests.{name}.cwd"), cwd);
            }
        }
        out
    }

    /// The `[[adapters]]` entry of `lang`, if any.
    pub fn adapter(&self, lang: &str) -> Option<&AdapterSection> {
        self.adapters.iter().find(|a| a.lang == lang)
    }

    /// Whether `language` may import repo-relative `path`: not excluded by `[repo].exclude` or
    /// the language's `exclude`, and matched by its `include` when it sets one (`text` is
    /// exempt from `include`: there the globs widen the adapter's own patterns).
    pub fn admits(&self, language: &str, path: &str) -> bool {
        self.path_scope().admits(language, path)
    }

    /// [`Self::admits`] with every glob parsed once (for checking many paths, e.g. an import).
    pub fn path_scope(&self) -> PathScope {
        let compile = |globs: &[String]| -> Vec<Pattern> {
            globs
                .iter()
                .filter_map(|g| Pattern::parse(g).ok())
                .collect()
        };
        PathScope {
            exclude: compile(&self.repo.exclude),
            adapters: self
                .adapters
                .iter()
                .map(|a| {
                    let include = if a.lang == sace_adapter_text::LANGUAGE {
                        Vec::new()
                    } else {
                        compile(&a.include)
                    };
                    (a.lang.clone(), (include, compile(&a.exclude)))
                })
                .collect(),
        }
    }

    /// Whether this config changes which files are imported (any exclude or include).
    pub fn scopes_paths(&self) -> bool {
        !self.repo.exclude.is_empty()
            || self
                .adapters
                .iter()
                .any(|a| !a.exclude.is_empty() || !a.include.is_empty())
    }

    /// Names of the suites whose `match` globs select repo-relative `path`, with `local`'s
    /// `match` overrides applied.
    pub fn suites_for_path(&self, path: &str, local: Option<&LocalConfig>) -> Vec<String> {
        let mut names: BTreeSet<&String> = self.tests.keys().collect();
        if let Some(local) = local {
            names.extend(local.tests.keys());
        }
        names
            .into_iter()
            .filter(|name| {
                let globs = local
                    .and_then(|l| l.tests.get(*name))
                    .and_then(|s| s.matches.as_ref())
                    .or_else(|| self.tests.get(*name).map(|s| &s.matches));
                globs.is_some_and(|globs| {
                    globs
                        .iter()
                        .filter_map(|g| Pattern::parse(g).ok())
                        .any(|p| p.matches(path))
                })
            })
            .cloned()
            .collect()
    }

    /// Resolve suite `name` for a run: the committed suite overlaid by `local`, its env plus
    /// every local machine value. Each `requires_local` name must come from `local`: the
    /// server's own environment is never consulted, because `self` may be an uncommitted draft
    /// any `Commit`-role agent staged, and reading host variables for it would hand the run the
    /// server's credentials (`SACE_ADMIN_TOKEN`, `GITHUB_TOKEN`, ...). A missing value is an
    /// error naming it and where to set it.
    pub fn resolve_suite(
        &self,
        name: &str,
        local: Option<&LocalConfig>,
    ) -> Result<ResolvedSuite, SuiteError> {
        self.resolve_suite_inner(name, local, true)
    }

    pub(crate) fn resolve_suite_for_report(
        &self,
        name: &str,
        local: Option<&LocalConfig>,
    ) -> Result<ResolvedSuite, SuiteError> {
        self.resolve_suite_inner(name, local, false)
    }

    fn resolve_suite_inner(
        &self,
        name: &str,
        local: Option<&LocalConfig>,
        require_local: bool,
    ) -> Result<ResolvedSuite, SuiteError> {
        let committed = self.tests.get(name);
        let overrides = local.and_then(|l| l.tests.get(name));
        if committed.is_none() && overrides.is_none() {
            let mut known: Vec<String> = self.tests.keys().cloned().collect();
            if let Some(l) = local {
                known.extend(l.tests.keys().cloned());
            }
            return Err(SuiteError::Unknown {
                name: name.to_string(),
                known,
            });
        }
        let base = committed.cloned().unwrap_or_default();
        let command = overrides
            .and_then(|o| o.command.clone())
            .unwrap_or(base.command);
        if command.is_empty() {
            return Err(SuiteError::Invalid(format!(
                "test suite `{name}` has no `command` (set one in `{CONFIG_PATH}` or local.toml)"
            )));
        }
        let cwd = overrides.and_then(|o| o.cwd.clone()).or(base.cwd);
        let mut env: BTreeMap<String, String> = base.env;
        if let Some(local) = local {
            env.extend(local.env.clone());
        }
        if let Some(o) = overrides {
            env.extend(o.env.clone());
        }
        let missing: Vec<&str> = base
            .requires_local
            .iter()
            .filter(|var| !env.contains_key(*var))
            .map(String::as_str)
            .collect();
        if require_local && !missing.is_empty() {
            return Err(SuiteError::Invalid(format!(
                "test suite `{name}` requires local value(s) {} this machine does not provide: \
                 set them under `[env]` in the repo's local.toml ({{data_dir}}/<repo>.local.toml)",
                missing.join(", ")
            )));
        }
        Ok(ResolvedSuite {
            name: name.to_string(),
            matches: overrides
                .and_then(|s| s.matches.clone())
                .unwrap_or(base.matches),
            runner: overrides.and_then(|s| s.runner.clone()).or(base.runner),
            narrow: overrides.and_then(|s| s.narrow.clone()).or(base.narrow),
            command,
            cwd,
            env: env.into_iter().collect(),
        })
    }

    /// `requires_local` names of every suite that `local` does not provide, as `(suite, name)`
    /// (the server's environment never provides them; see [`Self::resolve_suite`]).
    pub fn missing_local_values(&self, local: Option<&LocalConfig>) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for (suite, s) in &self.tests {
            for var in &s.requires_local {
                let provided = local.is_some_and(|l| {
                    l.env.contains_key(var)
                        || l.tests.get(suite).is_some_and(|t| t.env.contains_key(var))
                }) || s.env.contains_key(var);
                if !provided {
                    out.push((suite.clone(), var.clone()));
                }
            }
        }
        out
    }
}

/// Why a `run_tests(suite)` name did not resolve ([`RepoConfig::resolve_suite`]). Callers branch
/// on the variant (e.g. the `sgp` Cargo fallback for [`SuiteError::Unknown`]), never on the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SuiteError {
    /// No committed or local suite has this name.
    Unknown {
        /// The requested suite.
        name: String,
        /// Every configured suite name (committed, then local).
        known: Vec<String>,
    },
    /// The configuration (or reading it) is broken: no command, missing local values, ...
    Invalid(String),
}

impl fmt::Display for SuiteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown { name, known } => write!(
                f,
                "no test suite `{name}` in `{CONFIG_PATH}` or local.toml (known: {})",
                if known.is_empty() {
                    "none".to_string()
                } else {
                    known.join(", ")
                }
            ),
            Self::Invalid(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for SuiteError {}

impl From<String> for SuiteError {
    fn from(message: String) -> Self {
        Self::Invalid(message)
    }
}

impl LocalConfig {
    /// Parse and validate a `local.toml`.
    pub fn parse(text: &str) -> Result<Self, Vec<ConfigIssue>> {
        let root = parse_root(text)?;
        let mut issues = Vec::new();
        let mut local = Self::default();
        let mut top = Fields::new(String::new(), root);
        for graph_key in ["repo", "adapters"] {
            if top.take(graph_key).is_some() {
                issues.push(ConfigIssue::new(
                    graph_key,
                    "changes the graph, so it belongs in the committed sace.toml (every machine \
                     must import the same snapshot)",
                ));
            }
        }
        if let Some(env) = top.table("env", &mut issues) {
            local.env = string_map("env", env, false, &mut issues);
        }
        if let Some(tests) = top.table("tests", &mut issues) {
            for (name, suite) in tests {
                let key = format!("tests.{name}");
                check_suite_name(&key, &name, &mut issues);
                let Value::Table(suite) = suite else {
                    issues.push(ConfigIssue::new(&key, "must be a table"));
                    continue;
                };
                let mut f = Fields::new(key.clone(), suite);
                let command = f
                    .take("command")
                    .map(|v| command_list(&format!("{key}.command"), v, false, &mut issues));
                let cwd = f.path("cwd", &mut issues);
                let matches = f
                    .take("match")
                    .map(|v| glob_list(&format!("{key}.match"), v, &mut issues));
                let env = f
                    .table("env", &mut issues)
                    .map(|t| string_map(&format!("{key}.env"), t, false, &mut issues))
                    .unwrap_or_default();
                let runner = suite_runner(&mut f, &mut issues);
                let narrow = narrow_template(&mut f, &mut issues);
                f.finish(
                    &["command", "cwd", "match", "env", "runner", "narrow"],
                    &mut issues,
                );
                local.tests.insert(
                    name,
                    LocalSuite {
                        command,
                        cwd,
                        matches,
                        runner,
                        narrow,
                        env,
                    },
                );
            }
        }
        if let Some(bridges) = top.table("bridges", &mut issues) {
            local.git = bridges_section(bridges, &mut issues);
        }
        top.finish(&["env", "tests", "bridges"], &mut issues);
        if issues.is_empty() {
            Ok(local)
        } else {
            Err(issues)
        }
    }
}

fn parse_root(text: &str) -> Result<BTreeMap<String, Value>, Vec<ConfigIssue>> {
    if text.len() > MAX_CONFIG_BYTES {
        return Err(vec![ConfigIssue::new(
            "",
            format!("file is larger than {MAX_CONFIG_BYTES} bytes"),
        )]);
    }
    value::parse(text).map_err(|e| {
        vec![ConfigIssue::new(
            "",
            format!("line {}: {}", e.line, e.message),
        )]
    })
}

/// Whether `path` is a file of `paths` or a directory holding one.
fn path_exists(paths: &BTreeSet<String>, path: &str) -> bool {
    if paths.contains(path) {
        return true;
    }
    let dir = format!("{path}/");
    paths
        .range(dir.clone()..)
        .next()
        .is_some_and(|p| p.starts_with(&dir))
}

/// The keys of one table, consumed as they are read; whatever is left over is an unknown key.
struct Fields {
    prefix: String,
    table: BTreeMap<String, Value>,
}

impl Fields {
    fn new(prefix: String, table: BTreeMap<String, Value>) -> Self {
        Self { prefix, table }
    }

    fn key(&self, name: &str) -> String {
        if self.prefix.is_empty() {
            name.to_string()
        } else {
            format!("{}.{name}", self.prefix)
        }
    }

    fn take(&mut self, name: &str) -> Option<Value> {
        self.table.remove(name)
    }

    fn table(
        &mut self,
        name: &str,
        issues: &mut Vec<ConfigIssue>,
    ) -> Option<BTreeMap<String, Value>> {
        match self.take(name)? {
            Value::Table(t) => Some(t),
            other => {
                issues.push(ConfigIssue::new(
                    self.key(name),
                    format!("must be a table, not {}", other.kind()),
                ));
                None
            }
        }
    }

    fn string(&mut self, name: &str, issues: &mut Vec<ConfigIssue>) -> Option<String> {
        let key = self.key(name);
        match self.take(name)? {
            Value::String(s) => Some(s),
            other => {
                issues.push(ConfigIssue::new(
                    key,
                    format!("must be a string, not {}", other.kind()),
                ));
                None
            }
        }
    }

    fn path(&mut self, name: &str, issues: &mut Vec<ConfigIssue>) -> Option<String> {
        let key = self.key(name);
        let raw = self.string(name, issues)?;
        match normalize_rel_path(&raw) {
            Ok(p) => Some(p),
            Err(e) => {
                issues.push(ConfigIssue::new(key, e));
                None
            }
        }
    }

    fn paths(&mut self, name: &str, issues: &mut Vec<ConfigIssue>) -> Vec<String> {
        let key = self.key(name);
        let Some(v) = self.take(name) else {
            return Vec::new();
        };
        strings(&key, v, issues)
            .into_iter()
            .enumerate()
            .filter_map(|(i, s)| match normalize_rel_path(&s) {
                Ok(p) => Some(p),
                Err(e) => {
                    issues.push(ConfigIssue::new(format!("{key}[{i}]"), e));
                    None
                }
            })
            .collect()
    }

    fn globs(&mut self, name: &str, issues: &mut Vec<ConfigIssue>) -> Vec<String> {
        let key = self.key(name);
        self.take(name)
            .map(|v| glob_list(&key, v, issues))
            .unwrap_or_default()
    }

    /// Report every key not consumed (`expected` lists the valid ones).
    fn finish(self, expected: &[&str], issues: &mut Vec<ConfigIssue>) {
        for name in self.table.keys() {
            let key = if self.prefix.is_empty() {
                name.clone()
            } else {
                format!("{}.{name}", self.prefix)
            };
            issues.push(ConfigIssue::new(
                key,
                format!("unknown key (expected one of: {})", expected.join(", ")),
            ));
        }
    }
}

/// `adapters`: an array of tables (`[[adapters]]`, each naming its `lang`) or a table keyed by
/// language (`[adapters.typescript]`, where the key is the `lang`).
fn adapter_sections(list: Value, issues: &mut Vec<ConfigIssue>) -> Vec<AdapterSection> {
    let entries: Vec<(String, Option<String>, Value)> = match list {
        Value::Array(items) => items
            .into_iter()
            .enumerate()
            .map(|(i, item)| (format!("adapters[{i}]"), None, item))
            .collect(),
        Value::Table(languages) => languages
            .into_iter()
            .map(|(lang, item)| (format!("adapters.{lang}"), Some(lang), item))
            .collect(),
        _ => {
            issues.push(ConfigIssue::new(
                "adapters",
                "must be an array of tables (`[[adapters]]`) or a table per language \
                 (`[adapters.typescript]`)",
            ));
            return Vec::new();
        }
    };
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    let mut out = Vec::new();
    for (key, implied, item) in entries {
        let Value::Table(table) = item else {
            issues.push(ConfigIssue::new(&key, "must be a table"));
            continue;
        };
        let mut f = Fields::new(key.clone(), table);
        let lang = match implied {
            Some(lang) => {
                if f.take("lang").is_some() {
                    issues.push(ConfigIssue::new(
                        format!("{key}.lang"),
                        "is the table name already; remove the key",
                    ));
                }
                lang
            }
            None => f.string("lang", issues).unwrap_or_default(),
        };
        let lang_key = if key.starts_with("adapters[") {
            format!("{key}.lang")
        } else {
            key.clone()
        };
        if lang.is_empty()
            || !lang
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        {
            issues.push(ConfigIssue::new(
                lang_key,
                "must be a registered adapter's language name (e.g. `typescript`, `text`)",
            ));
        } else if let Some(first) = seen.insert(lang.clone(), key.clone()) {
            issues.push(ConfigIssue::new(
                lang_key,
                format!("`{lang}` is already configured by {first}"),
            ));
        }
        let checker = f.string("checker", issues);
        if let Some(checker) = &checker {
            if lang != "typescript" {
                issues.push(ConfigIssue::new(
                    format!("{key}.checker"),
                    "only the `typescript` adapter takes a checker",
                ));
            } else if !TYPESCRIPT_CHECKERS.contains(&checker.as_str()) {
                issues.push(ConfigIssue::new(
                    format!("{key}.checker"),
                    format!(
                        "unknown TypeScript checker `{checker}` (expected one of: {})",
                        TYPESCRIPT_CHECKERS.join(", ")
                    ),
                ));
            }
        }
        let section = AdapterSection {
            root: f.path("root", issues),
            project: f.path("project", issues),
            include: f.globs("include", issues),
            exclude: f.globs("exclude", issues),
            checker,
            lang,
        };
        f.finish(
            &["lang", "root", "project", "include", "exclude", "checker"],
            issues,
        );
        out.push(section);
    }
    out
}

fn test_suite(mut f: Fields, issues: &mut Vec<ConfigIssue>) -> TestSuite {
    let key = f.prefix.clone();
    let command = if let Some(v) = f.take("command") {
        command_list(&format!("{key}.command"), v, true, issues)
    } else {
        issues.push(ConfigIssue::new(
            format!("{key}.command"),
            "is required (an array: program, then arguments)",
        ));
        Vec::new()
    };
    let cwd = f.path("cwd", issues);
    let matches = f.globs("match", issues);
    let env = f
        .table("env", issues)
        .map(|t| string_map(&format!("{key}.env"), t, true, issues))
        .unwrap_or_default();
    let requires_local: Vec<String> = f
        .take("requires_local")
        .map(|v| strings(&format!("{key}.requires_local"), v, issues))
        .unwrap_or_default();
    for (i, var) in requires_local.iter().enumerate() {
        let k = format!("{key}.requires_local[{i}]");
        if !is_env_name(var) {
            issues.push(ConfigIssue::new(
                k,
                format!("`{var}` is not an environment variable name"),
            ));
        } else if env.contains_key(var) {
            issues.push(ConfigIssue::new(
                k,
                format!("`{var}` is also set in `env`; a local value must not be committed"),
            ));
        }
    }
    let runner = suite_runner(&mut f, issues);
    let narrow = narrow_template(&mut f, issues);
    f.finish(
        &[
            "command",
            "cwd",
            "match",
            "env",
            "requires_local",
            "runner",
            "narrow",
        ],
        issues,
    );
    TestSuite {
        command,
        cwd,
        matches,
        env,
        requires_local,
        runner,
        narrow,
    }
}

/// Arguments appended to a suite command when the selected test files are known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NarrowTemplate {
    pub files: String,
    pub names: Vec<String>,
}

fn suite_runner(f: &mut Fields, issues: &mut Vec<ConfigIssue>) -> Option<String> {
    let runner = f.string("runner", issues)?;
    if !crate::runner_port::known_runner(&runner) {
        issues.push(ConfigIssue::new(
            format!("{}.runner", f.prefix),
            format!("unknown test runner `{runner}`"),
        ));
    }
    Some(runner)
}

fn narrow_template(f: &mut Fields, issues: &mut Vec<ConfigIssue>) -> Option<NarrowTemplate> {
    let mut fields = Fields::new(format!("{}.narrow", f.prefix), f.table("narrow", issues)?);
    let files = fields.string("files", issues).unwrap_or_default();
    if files != "{files}" {
        issues.push(ConfigIssue::new(
            format!("{}.files", fields.prefix),
            "must be `{files}`",
        ));
    }
    let key = format!("{}.names", fields.prefix);
    let names = fields
        .take("names")
        .map(|v| strings(&key, v, issues))
        .unwrap_or_default();
    if !names.is_empty()
        && names
            .iter()
            .filter(|s| s.as_str() == "{names_regex}")
            .count()
            != 1
    {
        issues.push(ConfigIssue::new(
            key,
            "must contain one `{names_regex}` argument",
        ));
    }
    fields.finish(&["files", "names"], issues);
    Some(NarrowTemplate { files, names })
}

fn bridges_section(bridges: BTreeMap<String, Value>, issues: &mut Vec<ConfigIssue>) -> GitBridge {
    let mut top = Fields::new("bridges".into(), bridges);
    let mut git = GitBridge::default();
    if let Some(table) = top.table("git", issues) {
        let mut f = Fields::new("bridges.git".into(), table);
        git.remote = f.string("remote", issues);
        git.branch = f.string("branch", issues);
        git.tracking_ref = f.string("tracking_ref", issues);
        git.forge = f.string("forge", issues);
        git.forge_host = f.string("forge_host", issues);
        for (name, v) in [
            ("remote", &git.remote),
            ("branch", &git.branch),
            ("tracking_ref", &git.tracking_ref),
        ] {
            if let Some(v) = v
                && !(is_ref_name(v) && sace_git::pr::is_plain_git_name(v))
            {
                // #223: the same plain-name rule `pull_from_git` and `export_pr` enforce, so an
                // option, URL or revision expression is refused when `sace.toml` is committed.
                issues.push(ConfigIssue::new(
                    format!("bridges.git.{name}"),
                    "must be a plain Git name of at most 255 bytes (ASCII letters, digits, `.`, \
                     `_`, `/` and `-`) that does not start with `-`",
                ));
            }
        }
        if git.tracking_ref.as_deref() == Some("main") {
            issues.push(ConfigIssue::new(
                "bridges.git.tracking_ref",
                "must not be `main`: the tracking ref mirrors the remote and is never the active \
                 branch",
            ));
        }
        if git
            .forge
            .as_deref()
            .is_some_and(|forge| sace_git::forge::ForgeKind::parse(forge).is_none())
        {
            issues.push(ConfigIssue::new(
                "bridges.git.forge",
                "must be `github`, `gitlab`, `bitbucket`, `azure-devops` or `none`",
            ));
        }
        if git
            .forge_host
            .as_deref()
            .is_some_and(|host| sace_git::forge::parse_forge_host(host).is_err())
        {
            // The value is not echoed: a mistyped `user:token@host` must not leak its token.
            issues.push(ConfigIssue::new(
                "bridges.git.forge_host",
                "must be a plain host name with an optional `:port` (no scheme, credentials, \
                 path or whitespace)",
            ));
        }
        f.finish(
            &["remote", "branch", "tracking_ref", "forge", "forge_host"],
            issues,
        );
    }
    top.finish(&["git"], issues);
    git
}

fn check_suite_name(key: &str, name: &str, issues: &mut Vec<ConfigIssue>) {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        issues.push(ConfigIssue::new(
            key,
            "suite names use letters, digits, `_` and `-` only",
        ));
    }
}

fn strings(key: &str, v: Value, issues: &mut Vec<ConfigIssue>) -> Vec<String> {
    let Value::Array(items) = v else {
        issues.push(ConfigIssue::new(
            key,
            format!("must be an array of strings, not {}", v.kind()),
        ));
        return Vec::new();
    };
    items
        .into_iter()
        .enumerate()
        .filter_map(|(i, item)| match item {
            Value::String(s) => Some(s),
            other => {
                issues.push(ConfigIssue::new(
                    format!("{key}[{i}]"),
                    format!("must be a string, not {}", other.kind()),
                ));
                None
            }
        })
        .collect()
}

fn glob_list(key: &str, v: Value, issues: &mut Vec<ConfigIssue>) -> Vec<String> {
    strings(key, v, issues)
        .into_iter()
        .enumerate()
        .filter_map(|(i, g)| match Pattern::parse(&g) {
            Ok(_) => Some(g),
            Err(e) => {
                issues.push(ConfigIssue::new(format!("{key}[{i}]"), e));
                None
            }
        })
        .collect()
}

/// A command array; `committed` refuses machine-specific programs and secret-looking arguments.
fn command_list(
    key: &str,
    v: Value,
    committed: bool,
    issues: &mut Vec<ConfigIssue>,
) -> Vec<String> {
    let command = strings(key, v, issues);
    if command.is_empty() || command.iter().any(String::is_empty) {
        issues.push(ConfigIssue::new(
            key,
            "must be a non-empty array of non-empty strings (program, then arguments)",
        ));
        return command;
    }
    if committed {
        if is_absolute_path(&command[0]) {
            issues.push(ConfigIssue::new(
                format!("{key}[0]"),
                "is an absolute path, which is machine-specific: name a program on PATH or a \
                 repo-relative path, and put machine paths in local.toml",
            ));
        }
        for (i, arg) in command.iter().enumerate() {
            if let Some(why) = secret_value(arg) {
                issues.push(ConfigIssue::new(
                    format!("{key}[{i}]"),
                    format!("{why}; secrets belong in local.toml, never in the repo"),
                ));
            }
        }
    }
    command
}

/// An `env` table; `committed` refuses secret, machine-specific and absolute-path values.
fn string_map(
    key: &str,
    table: BTreeMap<String, Value>,
    committed: bool,
    issues: &mut Vec<ConfigIssue>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (name, v) in table {
        let k = format!("{key}.{name}");
        let Value::String(value) = v else {
            issues.push(ConfigIssue::new(
                k,
                format!("must be a string, not {}", v.kind()),
            ));
            continue;
        };
        if !is_env_name(&name) {
            issues.push(ConfigIssue::new(
                k,
                "is not an environment variable name ([A-Za-z_][A-Za-z0-9_]*)",
            ));
            continue;
        }
        if committed {
            if let Some(why) = secret_env_name(&name) {
                issues.push(ConfigIssue::new(
                    k,
                    format!(
                        "{why}: secrets never go in the repo; list `{name}` in `requires_local` \
                         and set it in local.toml"
                    ),
                ));
                continue;
            }
            if let Some(why) = machine_env_name(&name) {
                issues.push(ConfigIssue::new(
                    k,
                    format!(
                        "{why}: list `{name}` in `requires_local` and set it per machine in \
                         local.toml"
                    ),
                ));
                continue;
            }
            if is_absolute_path(&value) {
                issues.push(ConfigIssue::new(
                    k,
                    "is an absolute path, which is machine-specific: use a repo-relative path or \
                     set it in local.toml",
                ));
                continue;
            }
            if let Some(why) = secret_value(&value) {
                issues.push(ConfigIssue::new(
                    k,
                    format!("{why}; secrets belong in local.toml, never in the repo"),
                ));
                continue;
            }
        }
        out.insert(name, value);
    }
    out
}

/// `raw` as a normalised repo-relative path (`/`-separated, no leading `./`, no trailing `/`), or
/// why it is not one.
pub fn normalize_rel_path(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    let s = s.strip_prefix("./").unwrap_or(s);
    let s = s.trim_end_matches('/');
    if s.is_empty() || s == "." {
        return Err("must be a non-empty repo-relative path".into());
    }
    if s.contains(['\\', '\0']) {
        return Err(format!(
            "`{}` holds a backslash or NUL; use `/` separators",
            s.escape_default()
        ));
    }
    if is_absolute_path(s) {
        return Err(format!(
            "`{s}` is absolute; paths in sace.toml are relative to the repo root"
        ));
    }
    if s.split('/')
        .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return Err(format!(
            "`{s}` must not contain empty, `.` or `..` segments"
        ));
    }
    Ok(s.to_string())
}

fn is_absolute_path(s: &str) -> bool {
    let b = s.as_bytes();
    s.starts_with('/')
        || s.starts_with('~')
        || s.starts_with("\\\\")
        || (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':')
}

fn is_env_name(s: &str) -> bool {
    let mut bytes = s.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn is_ref_name(s: &str) -> bool {
    !s.trim().is_empty()
        && s.len() <= 255
        && !s.starts_with('-')
        && !s.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// Why environment variable `name` looks like it holds a secret.
fn secret_env_name(name: &str) -> Option<&'static str> {
    let upper = name.to_ascii_uppercase();
    let segs: Vec<&str> = upper.split('_').filter(|s| !s.is_empty()).collect();
    let secret = segs.iter().any(|s| {
        matches!(
            *s,
            "TOKEN"
                | "TOKENS"
                | "SECRET"
                | "SECRETS"
                | "PASSWORD"
                | "PASSWD"
                | "CREDENTIAL"
                | "CREDENTIALS"
                | "APIKEY"
        )
    }) || upper == "SACE_SESSION_KEY"
        || segs.windows(2).any(|w| {
            w[1] == "KEY" && matches!(w[0], "API" | "PRIVATE" | "ACCESS" | "SECRET" | "SIGNING")
        });
    secret.then_some("the name looks like a secret")
}

/// Why environment variable `name` looks machine-specific (ports, worker / memory limits).
fn machine_env_name(name: &str) -> Option<&'static str> {
    let upper = name.to_ascii_uppercase();
    upper
        .split('_')
        .any(|s| {
            matches!(
                s,
                "PORT" | "WORKERS" | "JOBS" | "THREADS" | "MEMORY" | "RAM" | "CPUS"
            )
        })
        .then_some("a port, worker or memory setting is machine tuning, not a repo fact")
}

/// Why `value` looks like a credential (well-known token prefixes, private keys, URLs with a
/// password).
fn secret_value(value: &str) -> Option<&'static str> {
    const PREFIXES: [&str; 11] = [
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "sk-",
        "sk_live_",
        "AKIA",
    ];
    let v = value.trim();
    if v.contains("-----BEGIN") {
        return Some("the value looks like a private key");
    }
    if PREFIXES
        .iter()
        .any(|p| v.starts_with(p) && v.len() >= p.len() + 12)
    {
        return Some("the value looks like an access token");
    }
    if let Some((_, rest)) = v.split_once("://") {
        let authority = rest.split('/').next().unwrap_or(rest);
        if let Some((userinfo, _)) = authority.rsplit_once('@')
            && userinfo.contains(':')
        {
            return Some("the value is a URL with a password");
        }
    }
    None
}

#[cfg(test)]
mod tests;

mod policy_parser {
    use super::{ConfigIssue, Value, normalize_rel_path};
    use std::collections::BTreeSet;

    pub(super) fn parse_policy(
        value: Value,
        issues: &mut Vec<ConfigIssue>,
    ) -> sace_model::RepoPolicy {
        let policy: sace_model::RepoPolicy = match serde_json::from_value(config_json(value)) {
            Ok(policy) => policy,
            Err(error) => {
                issues.push(ConfigIssue::new("policy", error.to_string()));
                return sace_model::RepoPolicy::default();
            }
        };
        let mut ids = BTreeSet::new();
        check_policy_strings(
            "policy.protected_paths",
            &policy.protected_paths,
            true,
            issues,
        );
        check_policy_strings(
            "policy.deny_delete_symbol_kinds",
            &policy.deny_delete_symbol_kinds,
            false,
            issues,
        );
        for (index, rule) in policy.forbid_imports.iter().enumerate() {
            let key = format!("policy.forbid_imports[{index}]");
            check_policy_id(&key, &rule.id, &mut ids, issues);
            check_required_policy_strings(&key, "from", &rule.from, true, issues);
            check_required_policy_strings(&key, "to", &rule.to, false, issues);
        }
        for (index, rule) in policy.forbid_patterns.iter().enumerate() {
            let key = format!("policy.forbid_patterns[{index}]");
            check_policy_id(&key, &rule.id, &mut ids, issues);
            check_required_policy_strings(&key, "paths", &rule.paths, true, issues);
            check_required_policy_strings(&key, "patterns", &rule.patterns, false, issues);
            check_policy_strings(&format!("{key}.exclude"), &rule.exclude, true, issues);
        }
        for (index, rule) in policy.adapter_rules.iter().enumerate() {
            let key = format!("policy.adapter_rules[{index}]");
            check_policy_id(&key, &rule.id, &mut ids, issues);
            check_required_policy_strings(&key, "paths", &rule.paths, true, issues);
            check_required_policy_strings(&key, "rules", &rule.rules, false, issues);
            check_policy_strings(&format!("{key}.exclude"), &rule.exclude, true, issues);
        }
        for (warn_key, warn, max_key, max) in [
            (
                "policy.warn_container_lines",
                policy.warn_container_lines,
                "policy.max_container_lines",
                policy.max_container_lines,
            ),
            (
                "policy.warn_symbol_lines",
                policy.warn_symbol_lines,
                "policy.max_symbol_lines",
                policy.max_symbol_lines,
            ),
        ] {
            if max == Some(0) {
                issues.push(ConfigIssue::new(max_key, "must be at least 1"));
            }
            if warn == Some(0) {
                issues.push(ConfigIssue::new(warn_key, "must be at least 1"));
            } else if let (Some(warn), Some(max)) = (warn, max)
                && warn > max
            {
                issues.push(ConfigIssue::new(
                    warn_key,
                    format!("must be at most {max_key}"),
                ));
            }
        }
        policy
    }

    fn config_json(value: Value) -> serde_json::Value {
        match value {
            Value::String(value) => serde_json::Value::String(value),
            Value::Bool(value) => serde_json::Value::Bool(value),
            Value::Integer(value) => serde_json::Value::Number(value.into()),
            Value::Array(items) => {
                serde_json::Value::Array(items.into_iter().map(config_json).collect())
            }
            Value::Table(fields) => serde_json::Value::Object(
                fields
                    .into_iter()
                    .map(|(key, value)| (key, config_json(value)))
                    .collect(),
            ),
        }
    }

    fn check_policy_id<'a>(
        key: &str,
        id: &'a str,
        ids: &mut BTreeSet<&'a str>,
        issues: &mut Vec<ConfigIssue>,
    ) {
        if id.trim().is_empty() || !ids.insert(id) {
            issues.push(ConfigIssue::new(
                format!("{key}.id"),
                "must be non-empty and unique",
            ));
        }
    }

    fn check_required_policy_strings(
        key: &str,
        field: &str,
        values: &[String],
        glob: bool,
        issues: &mut Vec<ConfigIssue>,
    ) {
        let key = format!("{key}.{field}");
        if values.is_empty() {
            issues.push(ConfigIssue::new(&key, "must contain at least one entry"));
        }
        check_policy_strings(&key, values, glob, issues);
    }

    fn check_policy_strings(
        key: &str,
        values: &[String],
        glob: bool,
        issues: &mut Vec<ConfigIssue>,
    ) {
        for (index, value) in values.iter().enumerate() {
            let error = if value.trim().is_empty() || value.contains('\0') {
                Some("must be non-empty and contain no NUL".to_string())
            } else if glob {
                normalize_rel_path(value).err()
            } else {
                None
            };
            if let Some(error) = error {
                issues.push(ConfigIssue::new(format!("{key}[{index}]"), error));
            }
        }
    }
}

mod policy_tools {
    use crate::{McpServer, repo_config, str_param};
    use sace_engine::{CommitError, ObjectStore};
    use serde_json::{Value, json};
    use std::{fs, path::Path};

    impl McpServer {
        /// Set caller scope from the authenticated host, never from MCP tool arguments.
        pub fn set_caller_policy_scope(&mut self, caller: sace_model::CallerPolicyScope) {
            self.commit_engine.set_caller_policy_scope(caller);
        }

        /// Read write policy from the head of a target ref.
        ///
        /// # Errors
        /// Returns a diagnostic if the ref or its policy cannot be read.
        pub fn load_repo_policy(
            store: &dyn ObjectStore,
            target_ref: &str,
        ) -> Result<sace_model::RepoPolicy, String> {
            Self::load_repo_policy_with_root(store, target_ref, None)
        }

        /// Read write policy from the head of a target ref, with a host-root fallback.
        ///
        /// # Errors
        /// Returns a diagnostic if a policy source cannot be read or parsed.
        pub fn load_repo_policy_with_root(
            store: &dyn ObjectStore,
            target_ref: &str,
            repo_root: Option<&Path>,
        ) -> Result<sace_model::RepoPolicy, String> {
            let head = store
                .get_ref(target_ref)
                .map_err(|error| error.to_string())?;
            let commit = store.get_commit(&head).map_err(|error| error.to_string())?;
            Self::load_repo_policy_at_snapshot(store, &commit.snapshot_id, repo_root)
        }

        /// Read write policy from the snapshot the commit would replace.
        ///
        /// # Errors
        /// Returns a diagnostic if a policy source cannot be read or parsed.
        pub fn load_repo_policy_at_snapshot(
            store: &dyn ObjectStore,
            snapshot_id: &str,
            repo_root: Option<&Path>,
        ) -> Result<sace_model::RepoPolicy, String> {
            if let Some(config) = repo_config::snapshot::load(store, snapshot_id)
                .map_err(|error| error.to_string())?
            {
                return Ok(config.policy);
            }
            let Some(root) = repo_root else {
                return Ok(sace_model::RepoPolicy::default());
            };
            let path = root.join(repo_config::CONFIG_PATH);
            match fs::read_to_string(&path) {
                Ok(text) => repo_config::RepoConfig::parse(&text)
                    .map(|config| config.policy)
                    .map_err(|issues| {
                        repo_config::render_issues(repo_config::CONFIG_PATH, &issues)
                    }),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Ok(sace_model::RepoPolicy::default())
                }
                Err(error) => Err(format!("cannot read `{}`: {error}", path.display())),
            }
        }

        pub(crate) fn policy_tool_error(detail: &mut Option<Value>, error: &CommitError) -> String {
            if let CommitError::PolicyDenied(violation) = error {
                *detail = Some(json!({
                    "error_code": "POLICY_DENIED",
                    "policy_violation": violation,
                }));
            }
            error.to_string()
        }

        pub(crate) fn check_move_paths(&self, params: &Value) -> Result<(), CommitError> {
            if params.get("dry_run").and_then(Value::as_bool) == Some(true) {
                return Ok(());
            }
            if let Some(moves) = params.get("moves").and_then(Value::as_array) {
                for request in moves {
                    for path in ["from_path", "to_path"] {
                        if let Some(path) = str_param(request, path) {
                            self.commit_engine.check_path_policy(path.trim())?;
                        }
                    }
                }
            }
            Ok(())
        }
    }
}

/// One committed codegen entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CodegenSpec {
    pub command: String,
    pub args: Vec<String>,
    pub allowed_output_paths: Vec<String>,
    pub timeout_ms: Option<u64>,
}

/// Validated repository settings and their allowlisted generators.
#[derive(Debug, Default)]
pub struct ParsedRepoConfig {
    pub repo: RepoConfig,
    pub codegen: BTreeMap<String, CodegenSpec>,
}

impl ParsedRepoConfig {
    /// Parse and validate all repository settings, retaining the codegen entries.
    pub fn parse(text: &str) -> Result<Self, Vec<ConfigIssue>> {
        let root = parse_root(text)?;
        let mut issues = Vec::new();
        let config = parse_repo_config(root, &mut issues);
        if issues.is_empty() {
            Ok(config)
        } else {
            Err(issues)
        }
    }
}

fn codegen_spec(mut f: Fields, issues: &mut Vec<ConfigIssue>) -> CodegenSpec {
    let command = f.string("command", issues).unwrap_or_default();
    let program = command.strip_prefix("./").unwrap_or(&command);
    if program.trim().is_empty()
        || program.trim() != program
        || normalize_rel_path(program).is_err()
    {
        issues.push(ConfigIssue::new(
            f.key("command"),
            "must name a non-empty executable on PATH or a safe repo-relative path",
        ));
    }
    let args = f
        .take("args")
        .map_or_else(Vec::new, |v| strings(&f.key("args"), v, issues));
    for (i, arg) in args.iter().enumerate() {
        let problem = if arg.contains('\0') {
            Some("argument contains a NUL")
        } else {
            secret_value(arg)
        };
        if let Some(problem) = problem {
            issues.push(ConfigIssue::new(format!("{}[{i}]", f.key("args")), problem));
        }
    }
    let allowed_output_paths = f.globs("allowed_output_paths", issues);
    if allowed_output_paths.is_empty()
        || allowed_output_paths.iter().any(|glob| {
            let glob = glob.trim();
            let glob = glob.strip_prefix("./").unwrap_or(glob);
            normalize_rel_path(glob).is_err()
                || !glob.bytes().any(|b| !matches!(b, b'/' | b'*' | b'?'))
        })
    {
        issues.push(ConfigIssue::new(
            f.key("allowed_output_paths"),
            "must contain non-empty repo-relative patterns scoped to particular output paths",
        ));
    }
    let timeout_ms = f
        .string("timeout_ms", issues)
        .and_then(|millis| millis.parse::<u64>().ok())
        .map(|millis| millis.clamp(1_000, 300_000));
    f.finish(
        &["command", "args", "allowed_output_paths", "timeout_ms"],
        issues,
    );
    CodegenSpec {
        command,
        args,
        allowed_output_paths,
        timeout_ms,
    }
}

fn parse_repo_config(
    root: BTreeMap<String, Value>,
    issues: &mut Vec<ConfigIssue>,
) -> ParsedRepoConfig {
    let mut config = RepoConfig::default();
    let mut generators = BTreeMap::new();
    let mut top = Fields::new(String::new(), root);
    if let Some(repo) = top.table("repo", issues) {
        let mut f = Fields::new("repo".into(), repo);
        if f.take("eol").is_some() {
            issues.push(ConfigIssue::new(
                "repo.eol",
                "a line-ending policy is not supported yet (tracked in #61); remove the key",
            ));
        }
        config.repo.exclude = f.globs("exclude", issues);
        f.finish(&["exclude"], issues);
    }
    if let Some(list) = top.take("adapters") {
        config.adapters = adapter_sections(list, issues);
    }
    if let Some(tests) = top.table("tests", issues) {
        for (name, suite) in tests {
            let key = format!("tests.{name}");
            check_suite_name(&key, &name, issues);
            let Value::Table(suite) = suite else {
                issues.push(ConfigIssue::new(&key, "must be a table"));
                continue;
            };
            config
                .tests
                .insert(name, test_suite(Fields::new(key, suite), issues));
        }
    }
    if let Some(codegen) = top.table("codegen", issues) {
        for (name, generator) in codegen {
            let key = format!("codegen.{name}");
            check_suite_name(&key, &name, issues);
            let Value::Table(generator) = generator else {
                issues.push(ConfigIssue::new(&key, "must be a table"));
                continue;
            };
            generators.insert(name, codegen_spec(Fields::new(key, generator), issues));
        }
    }
    if let Some(sandbox) = top.table("sandbox", issues) {
        let mut f = Fields::new("sandbox".into(), sandbox);
        config.sandbox.reuse = f.paths("reuse", issues);
        config.sandbox.isolate = f.paths("isolate", issues);
        f.finish(&["reuse", "isolate"], issues);
    }
    if let Some(bridges) = top.table("bridges", issues) {
        config.git = bridges_section(bridges, issues);
    }
    if let Some(value) = top.take("policy") {
        config.policy = policy_parser::parse_policy(value, issues);
    }
    top.finish(
        &[
            "repo", "adapters", "tests", "codegen", "sandbox", "bridges", "policy",
        ],
        issues,
    );
    ParsedRepoConfig {
        repo: config,
        codegen: generators,
    }
}

/// The repo's `local.toml` at `path`: `Ok(None)` when the file does not exist; an unreadable or
/// invalid file is an error naming it.
///
/// # Errors
///
/// The read error, or the rendered [`ConfigIssue`]s of an invalid file.
pub fn read_local_config(path: &std::path::Path) -> Result<Option<LocalConfig>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("cannot read `{}`: {e}", path.display())),
    };
    LocalConfig::parse(&text)
        .map(Some)
        .map_err(|issues| render_issues(&path.display().to_string(), &issues))
}

/// THE strict `[bridges.git]` resolver (#142, #193) every host shares (MCP `export_pr`, REST
/// `git/*`, `sace pr`, the background sync, `/v1/status`): `main`'s committed `sace.toml` overlaid
/// by the repo's `local.toml` at `local_path` (`None` or a missing file: no overlay). An invalid or
/// unreadable file is an error, never a silent fall back to the built-in `origin` / `main` /
/// `origin-main`.
///
/// # Errors
///
/// The `sace.toml` load error at `main`, or [`read_local_config`]'s.
pub fn resolve_git_bridge(
    store: &dyn sace_engine::ObjectStore,
    local_path: Option<&std::path::Path>,
) -> Result<GitBridge, String> {
    let committed = snapshot::load_at_ref(store, "main")
        .map_err(|e| e.to_string())?
        .map(|c| c.git)
        .unwrap_or_default();
    Ok(
        match local_path.map(read_local_config).transpose()?.flatten() {
            Some(local) => committed.overlaid(&local.git),
            None => committed,
        },
    )
}

/// Resolve the MCP pull arguments and fetch outside the supplied host's store writer.
pub fn run_hosted_pull(
    bridge: &GitBridge,
    host: &mut impl sace_git::pr::PrExportHost,
    adapter: &dyn sace_engine::LanguageAdapter,
    repo_root: Option<&std::path::Path>,
    params: &serde_json::Value,
    agent: &str,
) -> Result<serde_json::Value, String> {
    let argument = |key: &str| {
        params
            .get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
    };
    let repo = std::path::Path::new(argument("repo").ok_or("repo is required")?);
    let remote = argument("remote")
        .or(bridge.remote.as_deref())
        .unwrap_or("origin");
    let remote_branch = argument("remote_branch")
        .or(bridge.branch.as_deref())
        .unwrap_or("main");
    let default_tracking = format!("{remote}-{remote_branch}");
    let tracking_ref = argument("tracking_ref")
        .or(bridge.tracking_ref.as_deref())
        .unwrap_or(&default_tracking);
    let opts = sace_git::PullOptions {
        remote,
        remote_branch,
        tracking_ref,
        target_ref: argument("target_ref").unwrap_or("main"),
        from: argument("from"),
        fetch: params
            .get("fetch")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true),
        agent,
        max_cas_retries: params
            .get("max_cas_retries")
            .and_then(serde_json::Value::as_u64)
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(8),
    };
    // #223 / #234: pull_from_git only ever pulls into the server's registered checkout. A server
    // without one fails closed: an unregistered server must not become a way to run `git` on an
    // arbitrary host path.
    let Some(root) = repo_root else {
        return Err(format!(
            "pull_from_git needs a registered repo_root; this server has none, so it refuses \
             to pull into `{}`",
            repo.display()
        ));
    };
    let backs_run_tests = sace_host::canonical_plain(root)
        .is_ok_and(|root| sace_host::canonical_plain(repo).is_ok_and(|pulled| pulled == root));
    if !backs_run_tests {
        return Err(format!(
            "repo `{}` is not this server's registered repo_root `{}`; \
             pull_from_git only pulls into that checkout",
            repo.display(),
            root.display()
        ));
    }
    let report = sace_git::pr::pull_with_host(host, adapter, repo, &opts, Some("main"))
        .map_err(|error| error.to_string())?;
    serde_json::to_value(report).map_err(|error| error.to_string())
}

fn recover_repo_table(text: &str) -> Option<&str> {
    let mut offset = 0;
    let mut repo_start = None;
    let mut repo_end = text.len();
    for line in text.split_inclusive('\n') {
        if line.trim_start().starts_with('[') {
            // Stop at the next table-like line even if that header is itself malformed.
            if repo_start.is_some() && repo_end == text.len() {
                repo_end = offset;
            }
            if let Ok((statements, _)) = sace_adapter_config::toml::parse(line)
                && let [header] = statements.as_slice()
                && header.display == "[repo]"
            {
                // Duplicate candidates are ambiguous when the rest of the syntax is broken.
                if repo_start.is_some() {
                    return None;
                }
                repo_start = Some(offset);
            }
        }
        offset += line.len();
    }
    repo_start.map(|start| &text[start..repo_end])
}

/// Recover valid repo-wide excludes from an invalid `sace.toml`.
///
/// Other settings still require full config validation. When the document syntax is
/// broken, recovery is limited to a standalone `[repo]` table.
pub fn extract_repo_excludes_best_effort(toml_text: &str) -> Vec<String> {
    if toml_text.len() > MAX_CONFIG_BYTES {
        return Vec::new();
    }
    let root = parse_root(toml_text).or_else(|_| {
        let repo_text = match sace_adapter_config::toml::partition(toml_text) {
            Some(parts) => parts
                .iter()
                .filter(|part| {
                    (part.kind == "table" && part.path == "repo")
                        || (part.kind == "key"
                            && (part.path == "repo" || part.path.starts_with("repo.")))
                })
                .map(|part| &toml_text[part.start..part.end])
                .collect::<String>(),
            None => recover_repo_table(toml_text)
                .unwrap_or_default()
                .to_string(),
        };
        parse_root(&repo_text)
    });
    let Ok(mut root) = root else {
        return Vec::new();
    };
    let Some(Value::Table(mut repo)) = root.remove("repo") else {
        return Vec::new();
    };
    repo.remove("exclude").map_or_else(Vec::new, |value| {
        glob_list("repo.exclude", value, &mut Vec::new())
    })
}

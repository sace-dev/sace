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

mod parse;
mod policy;
pub mod snapshot;
pub mod value;

use parse::{
    Fields, bridges_section, check_suite_name, command_list, glob_list, narrow_template,
    parse_repo_config, parse_root, path_exists, string_map, suite_runner,
};
pub use parse::{extract_repo_excludes_best_effort, normalize_rel_path};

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

/// The values `[adapters.sal] checker` accepts: `embedded` (the default) is the checker inside the
/// SAL adapter; `project` has its refusals checked again by the compiler the server's operator
/// configured.
pub const SAL_CHECKERS: [&str; 2] = ["embedded", "project"];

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
    /// `typescript` and `sal` only: what validates staged sources (one of
    /// [`TYPESCRIPT_CHECKERS`] or [`SAL_CHECKERS`]; unset means the first).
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
    /// Whether passing runs of this suite may be served from and stored in SACE's
    /// content-addressed test cache (`models/test_cache.qnt`). Default: `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cacheable: Option<bool>,
    /// Per-suite `run_tests` timeout in whole seconds (`timeout_secs`, positive). Unset keeps
    /// the server default; always capped by the server's timeout ceiling.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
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

    /// [`Self::export_target`] with unset `remote` and `branch` resolved against the Git checkout
    /// at `repo` (#319). Explicit `[bridges.git]` fields are honored verbatim; `tracking_ref`
    /// keeps [`Self::export_target`]'s value so it matches the import cursor (#219).
    #[must_use]
    pub fn export_target_for_repo(&self, repo: &std::path::Path) -> sace_git::pr::GitTarget {
        let mut target = self.target_remote_for_repo(repo);
        if self.branch.is_none()
            && let Some(detected_branch) = sace_git::detect_default_branch(repo, &target.remote)
        {
            target.branch = detected_branch;
        }
        target
    }

    /// Resolve the PR base without fetching. An offline directory export can still use its
    /// recorded cursor if the checkout's default branch hint is unusable.
    ///
    /// # Errors
    ///
    /// A Git-backed PR export with a dangling automatic base requires a refreshed remote HEAD
    /// or an explicitly configured branch.
    pub fn export_target_for_pr(
        &self,
        repo: &std::path::Path,
        offline: bool,
    ) -> Result<sace_git::pr::GitTarget, sace_git::GitBridgeError> {
        if offline {
            return Ok(self.export_target_for_repo(repo));
        }
        let mut target = self.target_remote_for_repo(repo);
        if self.branch.is_none()
            && let Some(detected_branch) = sace_git::detect_pr_base_branch(repo, &target.remote)?
        {
            target.branch = detected_branch;
        }
        Ok(target)
    }

    fn target_remote_for_repo(&self, repo: &std::path::Path) -> sace_git::pr::GitTarget {
        let mut target = self.export_target();
        if self.remote.is_none()
            && let Some(detected_remote) = sace_git::detect_default_remote(repo)
        {
            target.remote = detected_remote;
        }
        target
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cacheable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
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
    pub cacheable: bool,
    /// `timeout_secs` (local override, else committed); `None` uses the server default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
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
            cacheable: overrides
                .and_then(|s| s.cacheable)
                .or(base.cacheable)
                .unwrap_or(true),
            timeout_secs: overrides.and_then(|s| s.timeout_secs).or(base.timeout_secs),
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
                let timeout_secs = parse::suite_timeout_secs(&mut f, &mut issues);
                let cacheable = match f.take("cacheable") {
                    None => None,
                    Some(Value::Bool(b)) => Some(b),
                    Some(other) => {
                        issues.push(ConfigIssue::new(
                            format!("{key}.cacheable"),
                            format!("must be a boolean, not {}", other.kind()),
                        ));
                        None
                    }
                };
                f.finish(
                    &[
                        "command",
                        "cwd",
                        "match",
                        "env",
                        "runner",
                        "narrow",
                        "cacheable",
                        "timeout_secs",
                    ],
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
                        cacheable,
                        timeout_secs,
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

/// Arguments appended to a suite command when the selected test files are known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NarrowTemplate {
    pub files: String,
    pub names: Vec<String>,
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

/// THE strict `[bridges.git]` resolver (#142, #193) every host shares (SGP `export_pr`, REST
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

/// Resolve the pull arguments and fetch outside the supplied host's store writer.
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
    // #223 / #234: pull_from_git only ever pulls into the server's registered checkout. A server
    // without one fails closed: an unregistered server must not become a way to run `git` on an
    // arbitrary host path. Validate before touching `repo` with any `git` helper.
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
    let defaults = bridge.export_target_for_repo(repo);
    let explicit_remote = argument("remote");
    let explicit_branch = argument("remote_branch");
    let remote = explicit_remote.unwrap_or(&defaults.remote);
    let resolved_branch = explicit_branch.map_or_else(|| defaults.branch.clone(), str::to_owned);
    let custom_tracking = format!("{remote}-{resolved_branch}");
    let tracking_ref = argument("tracking_ref")
        .or(bridge.tracking_ref.as_deref())
        .unwrap_or(if explicit_remote.is_some() || explicit_branch.is_some() {
            &custom_tracking
        } else {
            &defaults.tracking_ref
        });
    let fetch = params
        .get("fetch")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(true);
    let target_ref = argument("target_ref").unwrap_or("main");
    let from = argument("from");
    let max_cas_retries = params
        .get("max_cas_retries")
        .and_then(serde_json::Value::as_u64)
        .and_then(|count| usize::try_from(count).ok())
        .unwrap_or(8);
    let mut opts = sace_git::PullOptions {
        remote,
        remote_branch: &resolved_branch,
        tracking_ref,
        target_ref,
        from,
        fetch,
        agent,
        max_cas_retries,
    };
    let mut attempt = sace_git::pr::pull_with_host(host, adapter, repo, &opts, Some("main"));
    let fallback_branch;
    if let Err(error) = &attempt
        && fetch
        && explicit_branch.is_none()
        && bridge.branch.is_none()
        && sace_git::is_missing_remote_ref_error(&error.to_string())
        && let Ok(Some(remote_default)) =
            sace_git::detect_remote_default_branch(repo, remote, |url, command| {
                host.configure_git(url, command)
            })
        && remote_default != resolved_branch
    {
        fallback_branch = remote_default;
        opts.remote_branch = &fallback_branch;
        attempt = sace_git::pr::pull_with_host(host, adapter, repo, &opts, Some("main"));
    }
    let report = attempt.map_err(|error| error.to_string())?;
    serde_json::to_value(report).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests;

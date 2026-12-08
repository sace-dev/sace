//! How a repo's `sace.toml` (#142) shapes its adapters: per-language roots and project files
//! handed to each stdio sidecar, extra `text` patterns, and the router's path filter.
//!
//! The layout is always read from a snapshot: the `main` head when a repo handle opens, and, at
//! import, the `sace.toml` container the built-in config adapter imports first (the import is
//! the one moment SACE reads the checkout; everything after reads the graph). Without a
//! `sace.toml` the layout is empty and adapters spawn exactly as before.

use sace_engine::{LanguageAdapter, ObjectStore, PathFilter};
use sace_sgp::repo_config::snapshot::{self, LoadError};
use sace_sgp::repo_config::{CONFIG_PATH, RepoConfig};
use std::path::Path;
use std::sync::Arc;

/// Environment variable naming the absolute directory a sidecar resolves from
/// (`[[adapters]].root`) instead of walking up from each file.
pub const ADAPTER_ROOT_ENV: &str = "SACE_ADAPTER_ROOT";

/// Environment variable naming the absolute project file a sidecar reads its settings from
/// (`[[adapters]].project`; TypeScript: the `tsconfig`).
pub const ADAPTER_PROJECT_ENV: &str = "SACE_ADAPTER_PROJECT";

/// The adapter-facing part of a repo's `sace.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoLayout {
    config: Option<RepoConfig>,
    config_error: Option<LoadError>,
}

impl RepoLayout {
    /// The layout of `config` (`None`: auto-detection).
    pub fn new(config: Option<RepoConfig>) -> Self {
        Self {
            config,
            config_error: None,
        }
    }

    /// The effective config. If loading failed, this contains only recovered repo excludes.
    pub fn config(&self) -> Option<&RepoConfig> {
        self.config.as_ref()
    }

    /// Why the committed config could not be loaded, even if its excludes were recovered.
    pub fn config_error(&self) -> Option<&LoadError> {
        self.config_error.as_ref()
    }

    /// Whether a `sace.toml` shapes the adapters at all.
    pub fn is_empty(&self) -> bool {
        self.config.is_none()
    }

    /// The layout at the head of `ref_name` in `store`. An invalid or unreadable config
    /// keeps the repo-wide excludes when they can be recovered from the file or its history.
    pub fn at_ref(store: &dyn ObjectStore, ref_name: &str, repo_id: &str) -> Self {
        let commit = store.get_ref(ref_name).and_then(|id| store.get_commit(&id));
        let (error, current_excludes) = match &commit {
            Ok(commit) => match snapshot::read_text(store, &commit.snapshot_id) {
                Ok(None) => return Self::default(),
                Ok(Some(text)) => match RepoConfig::parse(&text) {
                    Ok(config) => return Self::new(Some(config)),
                    Err(issues) => (
                        LoadError::Invalid(issues),
                        sace_sgp::repo_config::extract_repo_excludes_best_effort(&text),
                    ),
                },
                Err(error) => (LoadError::Read(error), Vec::new()),
            },
            Err(error) => (LoadError::Read(error.to_string()), Vec::new()),
        };

        let (exclude, source) = if current_excludes.is_empty() {
            let first_parent = commit
                .ok()
                .and_then(|commit| commit.parents.into_iter().next());
            match first_parent.and_then(|parent| Self::last_valid_repo_excludes(store, parent)) {
                Some((ancestor, excludes)) => (
                    excludes,
                    format!("using repo excludes from ancestor `{ancestor}`"),
                ),
                None => (
                    Vec::new(),
                    "no repo excludes could be recovered".to_string(),
                ),
            }
        } else {
            (
                current_excludes,
                "using repo excludes from the current file".to_string(),
            )
        };
        eprintln!(
            "sace-server: repo `{repo_id}`: {CONFIG_PATH} error at `{ref_name}`: {error}; \
             {source} ({} rules)",
            exclude.len()
        );
        let config = (!exclude.is_empty()).then_some(RepoConfig {
            repo: sace_sgp::repo_config::RepoSection { exclude },
            ..RepoConfig::default()
        });
        Self {
            config,
            config_error: Some(error),
        }
    }

    fn last_valid_repo_excludes(
        store: &dyn ObjectStore,
        mut commit_id: String,
    ) -> Option<(String, Vec<String>)> {
        const CONFIG_HISTORY_LIMIT: usize = 16;
        for _ in 0..CONFIG_HISTORY_LIMIT {
            let commit = store.get_commit(&commit_id).ok()?;
            if let Ok(Some(config)) = snapshot::load(store, &commit.snapshot_id) {
                return Some((commit_id, config.repo.exclude));
            }
            commit_id = commit.parents.into_iter().next()?;
        }
        None
    }

    /// The layout an import of `repo_root` must use: the checkout's `sace.toml` imported through
    /// the built-in config adapter and read back from that container. A missing file is an empty
    /// layout; an invalid one fails the import, naming every bad key.
    pub fn for_import(repo_root: &Path) -> Result<Self, String> {
        if !repo_root.join(CONFIG_PATH).is_file() {
            return Ok(Self::default());
        }
        let root = repo_root.to_string_lossy();
        let snap = sace_adapter_config::ConfigAdapter::new()
            .import_files(&root, &[CONFIG_PATH.to_string()])
            .map_err(|e| format!("cannot import {CONFIG_PATH}: {e}"))?;
        let config = snapshot::load_from(&snap)
            .map_err(|e: LoadError| e.to_string())?
            .ok_or_else(|| {
                format!("cannot import {CONFIG_PATH}: the file is excluded or unreadable")
            })?;
        Ok(Self::new(Some(config)))
    }

    /// Extra environment for the stdio sidecar of `language`: absolute
    /// [`ADAPTER_ROOT_ENV`] / [`ADAPTER_PROJECT_ENV`] below `repo_root`.
    pub fn sidecar_env(&self, language: &str, repo_root: Option<&Path>) -> Vec<(String, String)> {
        let (Some(adapter), Some(root)) = (
            self.config.as_ref().and_then(|c| c.adapter(language)),
            repo_root,
        ) else {
            return Vec::new();
        };
        let abs = |rel: &str| {
            rel.split('/')
                .fold(root.to_path_buf(), |p, seg| p.join(seg))
                .to_string_lossy()
                .into_owned()
        };
        let mut env = Vec::new();
        if let Some(dir) = &adapter.root {
            env.push((ADAPTER_ROOT_ENV.to_string(), abs(dir)));
        }
        if let Some(project) = &adapter.project {
            env.push((ADAPTER_PROJECT_ENV.to_string(), abs(project)));
        }
        env
    }

    /// Patterns `sace.toml` adds to the built-in `text` adapter (`[[adapters]] lang = "text"`
    /// `include`).
    pub fn text_include(&self) -> &[String] {
        self.config
            .as_ref()
            .and_then(|c| c.adapter(sace_adapter_text::LANGUAGE))
            .map_or(&[], |a| a.include.as_slice())
    }

    /// The router path filter of `[repo].exclude` and each adapter's `include` / `exclude`, or
    /// `None` when the config scopes no paths.
    pub fn path_filter(&self) -> Option<PathFilter> {
        let scope = self
            .config
            .as_ref()
            .filter(|c| c.scopes_paths())?
            .path_scope();
        Some(Arc::new(move |language: &str, path: &str| {
            scope.admits(language, path)
        }))
    }

    /// `[[adapters]]` languages the repo has no registered adapter for (their entries do
    /// nothing until one is added).
    pub fn unregistered_languages(&self, registered: &[(String, Vec<String>)]) -> Vec<String> {
        self.config
            .as_ref()
            .map(|c| {
                c.adapters
                    .iter()
                    .filter(|a| !registered.iter().any(|(l, _)| *l == a.lang))
                    .map(|a| a.lang.clone())
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// What `repo config check` / `show` and `doctor --runtime` report about one repo's
/// `sace.toml` and `local.toml` (#142). `errors` fail; `warnings` do not.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct ConfigReport {
    /// The validated committed file (`None`: none, or invalid; see `errors`).
    pub config: Option<RepoConfig>,
    /// The validated `local.toml` (`None`: none, or invalid).
    pub local: Option<sace_sgp::repo_config::LocalConfig>,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl ConfigReport {
    /// Check `text` (a committed `sace.toml` or a draft of one; `None`: the repo has none)
    /// against `paths` (the container paths of the snapshot it must fit, if known), `local_text`
    /// (the repo's `local.toml`, if any), the registered `adapters` and the host `repo_root`
    /// (for `sandbox.reuse`).
    pub fn build(
        text: Option<&str>,
        paths: Option<&std::collections::BTreeSet<String>>,
        local_text: Option<&str>,
        adapters: &[(String, Vec<String>)],
        repo_root: Option<&Path>,
    ) -> Self {
        use sace_sgp::repo_config::{LocalConfig, render_issues};
        let mut report = Self::default();
        if let Some(local_text) = local_text {
            match LocalConfig::parse(local_text) {
                Ok(local) => report.local = Some(local),
                Err(issues) => report.errors.push(render_issues("local.toml", &issues)),
            }
        }
        let Some(text) = text else {
            return report;
        };
        let config = match RepoConfig::parse(text) {
            Ok(config) => config,
            Err(issues) => {
                report.errors.push(render_issues(CONFIG_PATH, &issues));
                return report;
            }
        };
        if let Some(paths) = paths {
            let dangling = config.dangling_paths(paths);
            if !dangling.is_empty() {
                report.errors.push(render_issues(CONFIG_PATH, &dangling));
            }
        }
        for lang in RepoLayout::new(Some(config.clone())).unregistered_languages(adapters) {
            report.warnings.push(format!(
                "{CONFIG_PATH}: [[adapters]] `{lang}` has no registered adapter for this repo, so \
                 it has no effect here"
            ));
        }
        for (suite, var) in config.missing_local_values(report.local.as_ref()) {
            report.warnings.push(format!(
                "tests.{suite} requires local value `{var}`: set it under [env] in the repo's \
                 local.toml"
            ));
        }
        if let Some(root) = repo_root {
            for dir in &config.sandbox.reuse {
                let host = dir.split('/').fold(root.to_path_buf(), |p, s| p.join(s));
                if !host.is_dir() {
                    report.warnings.push(format!(
                        "sandbox.reuse `{dir}` is missing from the host checkout `{}` (install \
                         dependencies / create the virtualenv there; run_tests links it)",
                        root.display()
                    ));
                }
            }
        }
        report.config = Some(config);
        report
    }

    /// Whether nothing failed.
    pub fn ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// `sace.toml` text and every container path at the head of `ref_name` (`None` text: no file).
pub fn snapshot_config_text(
    store: &dyn ObjectStore,
    ref_name: &str,
) -> Result<(Option<String>, std::collections::BTreeSet<String>), String> {
    let head = store.get_ref(ref_name).map_err(|e| e.to_string())?;
    let snapshot_id = store
        .get_commit(&head)
        .map_err(|e| e.to_string())?
        .snapshot_id;
    let text = snapshot::read_text(store, &snapshot_id)?;
    let paths = store
        .container_paths_in_snapshot(&snapshot_id)
        .map_err(|e| e.to_string())?;
    Ok((text, paths))
}

/// The repo's resolved `[bridges.git]`: the one strict resolver
/// ([`sace_sgp::repo_config::resolve_git_bridge`], #193) over `main` of `store` and
/// `{data_dir}/{repo_id}.local.toml`, for hosts that hold no `SgpServer` (the `/v1/status`
/// reader, `sace pr`).
///
/// # Errors
///
/// An invalid or unreadable `sace.toml` / `local.toml`.
pub fn git_bridge_strict(
    store: &dyn ObjectStore,
    data_dir: &Path,
    repo_id: &str,
) -> Result<sace_sgp::repo_config::GitBridge, String> {
    let local = data_dir.join(sace_sgp::repo_config::local_file_name(repo_id));
    sace_sgp::repo_config::resolve_git_bridge(store, Some(&local))
}

/// `{data_dir}/{repo_id}.local.toml` text, `None` when it does not exist.
pub fn read_local_text(data_dir: &Path, repo_id: &str) -> Result<Option<String>, String> {
    let path = data_dir.join(sace_sgp::repo_config::local_file_name(repo_id));
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read `{}`: {e}", path.display())),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod exclude_recovery_tests {
    use super::{CONFIG_PATH, LoadError, RepoLayout};
    use sace_adapter_config::{ConfigAdapter, Format};
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_model::{Commit, Snapshot};
    use std::collections::BTreeSet;

    fn commit_config(store: &mut MemoryStore, text: &str, parent: Option<&str>) -> String {
        let (container, symbols) =
            ConfigAdapter::build_file(CONFIG_PATH, text, Format::Toml, "sace_toml");
        let snapshot = Snapshot::from_maps(
            symbols
                .into_iter()
                .map(|symbol| (symbol.symbol_id.clone(), symbol))
                .collect(),
            [(container.container_id.clone(), container)].into(),
        );
        let snapshot_id = store.put_snapshot(snapshot).unwrap();
        let seq = parent.map_or(0, |p| store.get_commit(p).unwrap().seq + 1);
        store
            .put_commit(Commit::new(
                parent.into_iter().map(str::to_string).collect(),
                snapshot_id,
                "test",
                seq,
                BTreeSet::new(),
            ))
            .unwrap()
    }

    #[test]
    fn invalid_tests_keep_current_excludes() {
        let mut store = MemoryStore::new();
        let text = "[repo]\nexclude = [\"secrets/**\"]\n[tests.web]\ncommand = true\n";
        let head = commit_config(&mut store, text, None);
        store.cas_ref("main", None, head).unwrap();

        let layout = RepoLayout::at_ref(&store, "main", "test");
        let filter = layout.path_filter().expect("repo exclude filter");
        assert!(!filter("text", "secrets/key.txt"));
        assert!(filter("text", "public/notes.txt"));
        assert!(matches!(
            layout.config_error(),
            Some(LoadError::Invalid(issues))
                if issues.iter().any(|issue| issue.key == "tests.web.command")
        ));
    }

    #[test]
    fn broken_repo_syntax_keeps_last_valid_ancestor_excludes() {
        let mut store = MemoryStore::new();
        let oldest = commit_config(&mut store, "[repo]\nexclude = [\"old/**\"]\n", None);
        let valid = "[repo]\nexclude = [\"secrets/**\"]\n";
        let last_good = commit_config(&mut store, valid, Some(&oldest));
        let broken = commit_config(&mut store, "[repo]\nexclude = [\n", Some(&last_good));
        let head = commit_config(&mut store, "[repo]\nexclude = \"\n", Some(&broken));
        store.cas_ref("main", None, head).unwrap();

        let layout = RepoLayout::at_ref(&store, "main", "test");
        let filter = layout.path_filter().expect("ancestor repo exclude filter");
        assert!(!filter("text", "secrets/key.txt"));
        assert!(filter("text", "old/notes.txt"));
        assert!(matches!(
            layout.config_error(),
            Some(LoadError::Invalid(issues))
                if issues.iter().any(|issue| issue.message.contains("invalid TOML"))
        ));
    }
}

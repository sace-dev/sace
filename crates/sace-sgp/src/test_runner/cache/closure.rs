//! Proven `effective_closure` computation for SACE's content-addressed test result cache
//! (`models/test_cache.qnt`, `proofs/SACE/TestCache.lean`).

use super::modules::{ModuleGraph, ModuleScans, Walk, is_js_module_path};
use super::{
    ContainerDigest, DISK_ROOT_CANDIDATES, ExecContext, TestRunSpec, ToolchainVersionCache,
};
use super::{cargo_closure, vitest};
use sace_model::{Container, ContainerId, Snapshot, SymbolId, SymbolVersion};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

const GLOBAL_ROOT_FILES: &str = "\
    sace.toml Cargo.toml Cargo.lock rust-toolchain rust-toolchain.toml \
    clippy.toml .clippy.toml deny.toml rustfmt.toml .rustfmt.toml \
    package.json package-lock.json pnpm-lock.yaml pnpm-workspace.yaml \
    yarn.lock bun.lock bun.lockb .npmrc .nvmrc .node-version \
    pyproject.toml poetry.lock uv.lock setup.py setup.cfg pytest.ini \
    tox.ini conftest.py Pipfile Pipfile.lock .python-version \
    go.mod go.sum go.work go.work.sum Package.swift Package.resolved \
    lakefile.lean lakefile.toml lean-toolchain Makefile justfile Justfile";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PathScopeKind {
    Pytest,
    Python,
    Vitest,
    Node,
    Go,
}

impl PathScopeKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Pytest => "pytest",
            Self::Python => "python",
            Self::Vitest => "vitest",
            Self::Node => "node",
            Self::Go => "go",
        }
    }
}

/// A scoped closure's resolved targets, and the unindexed disk files (with their hashes) it
/// also depends on.
type ScopedInputs = (Vec<String>, Vec<(String, String)>);

#[derive(Debug, Clone, PartialEq, Eq)]
struct ScopedPathSpec {
    kind: PathScopeKind,
    targets: Vec<String>,
    config_paths: Vec<String>,
}

/// Result of computing a [`ClosureDigest`], together with any fallback reason and extra
/// untracked/config disk paths hashed into `disk_roots_digest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosureOutcome {
    pub digest: ClosureDigest,
    pub fallback_reason: Option<String>,
    pub extra_disk_paths: Vec<String>,
}

/// Content-addressed closure digest (`SACE.TestCache.effectiveClosure`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum ClosureDigest {
    FullSnapshot {
        snapshot_id: String,
        disk_roots_digest: String,
    },
    Scoped {
        scope_kind: &'static str,
        targets: Vec<String>,
        containers: Vec<ContainerDigest>,
        disk_roots_digest: String,
    },
}

impl ClosureDigest {
    /// Global workspace/toolchain/manifest/lockfile roots (`GLOBAL_ROOTS` in `SACE.TestCache`).
    #[must_use]
    pub fn is_global_root(raw_path: &str) -> bool {
        let path = raw_path.strip_prefix("./").unwrap_or(raw_path);
        if path == sace_host::SOURCE_ENCODINGS_PATH
            || path.starts_with(".sace/")
            || path.starts_with(".cargo/")
            || GLOBAL_ROOT_FILES
                .split_ascii_whitespace()
                .any(|w| w == path)
        {
            return true;
        }
        if !path.contains('/') {
            let ext_is = |want: &str| {
                Path::new(path)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case(want))
            };
            return (path.starts_with("tsconfig") && ext_is("json"))
                || (path.starts_with("requirements") && ext_is("txt"))
                || path.starts_with("rust-toolchain")
                || path.starts_with("vitest.config.")
                || path.starts_with("vitest.workspace.")
                || path.starts_with("vite.config.")
                || path.starts_with("jest.config.")
                || path.starts_with("babel.config.");
        }
        false
    }

    /// Compute the proven `effective_closure` digest for `(snapshot, spec, batch)`.
    #[must_use]
    pub fn compute(
        snapshot: &Snapshot,
        has_runtime_edges: bool,
        repo_root: Option<&Path>,
        spec: &TestRunSpec,
        is_batch: bool,
    ) -> Self {
        let head = repo_root.and_then(ExecContext::git_head);
        Self::compute_with_head(
            snapshot,
            has_runtime_edges,
            repo_root,
            head.as_deref(),
            spec,
            is_batch,
        )
    }

    /// Compute the proven `effective_closure` digest using a pre-verified Git `HEAD` SHA.
    // @sace-calls compute_with_head_outcome
    #[must_use]
    pub fn compute_with_head(
        snapshot: &Snapshot,
        has_runtime_edges: bool,
        repo_root: Option<&Path>,
        git_head: Option<&str>,
        spec: &TestRunSpec,
        is_batch: bool,
    ) -> Self {
        Self::compute_with_head_outcome(
            snapshot,
            has_runtime_edges,
            repo_root,
            git_head,
            spec,
            is_batch,
        )
        .digest
    }

    /// Compute the proven `effective_closure` digest plus any fallback reason and extra config
    /// disk paths using a pre-verified Git `HEAD` SHA.
    // @sace-calls hash_untracked_disk_roots_with_extras
    // @sace-calls hash_disk_roots_from_root
    // @sace-calls parse_scoped_cargo_packages_outcome
    // @sace-calls cargo_closure
    // @sace-calls parse_scoped_path_spec
    // @sace-calls graph_closure_outcome
    // @sace-calls expand_graph_closure
    // @sace-calls collect_scoped_closure
    // @sace-calls insert_global_roots
    // @sace-calls match_containers_for_target
    // @sace-calls expand_container_companions
    // @sace-calls enqueue_container_symbols
    // @sace-calls build_container_digests
    // @sace-calls split_closure_path
    // @sace-calls testdata_owner_dir
    // @sace-calls extract_python_targets
    // @sace-calls extract_node_targets
    // @sace-calls scan_path_args
    // @sace-calls normalize_target_paths_reason
    // @sace-calls as_str
    #[must_use]
    pub fn compute_with_head_outcome(
        snapshot: &Snapshot,
        has_runtime_edges: bool,
        repo_root: Option<&Path>,
        git_head: Option<&str>,
        spec: &TestRunSpec,
        is_batch: bool,
    ) -> ClosureOutcome {
        let disk_roots_digest =
            Self::hash_untracked_disk_roots_with_extras(snapshot, repo_root, git_head, &[]);
        let full = |reason: &str| ClosureOutcome {
            digest: Self::FullSnapshot {
                snapshot_id: snapshot.snapshot_id.clone(),
                disk_roots_digest: disk_roots_digest.clone(),
            },
            fallback_reason: Some(reason.to_string()),
            extra_disk_paths: Vec::new(),
        };
        if is_batch {
            return full("batch_run");
        }
        if spec.cwd.is_some() {
            return full("explicit_cwd");
        }
        match cargo_closure::parse_scoped_cargo_packages_outcome(&spec.command, &spec.args) {
            Ok(Some(packages)) => {
                return match cargo_closure::cargo_closure(
                    snapshot,
                    &packages,
                    disk_roots_digest.clone(),
                    Self::build_container_digests,
                ) {
                    Some(digest) => ClosureOutcome {
                        digest,
                        fallback_reason: None,
                        extra_disk_paths: Vec::new(),
                    },
                    None => full("cargo_closure_unavailable"),
                };
            }
            Err(reason) => return full(&reason),
            Ok(None) => {}
        }
        match Self::parse_scoped_path_spec(&spec.command, &spec.args) {
            Ok(Some(scoped)) => {
                if has_runtime_edges {
                    return full("runtime_edges_present");
                }
                match Self::graph_closure_outcome(snapshot, &scoped, repo_root, git_head) {
                    Ok((digest, extra_disk_paths)) => ClosureOutcome {
                        digest,
                        fallback_reason: None,
                        extra_disk_paths,
                    },
                    Err(reason) => full(&reason),
                }
            }
            Err(reason) => full(&reason),
            Ok(None) => full("unscoped_command"),
        }
    }

    /// Build a fail-closed `FullSnapshot` closure digest without loading all containers.
    #[must_use]
    pub fn full_snapshot(snapshot_id: String, repo_root: Option<&Path>) -> Self {
        let head = repo_root.and_then(ExecContext::git_head);
        Self::full_snapshot_with_head(snapshot_id, repo_root, head.as_deref())
    }

    /// Build a fail-closed `FullSnapshot` closure digest with a pre-verified Git `HEAD` SHA.
    // @sace-calls hash_disk_roots_from_root
    #[must_use]
    pub fn full_snapshot_with_head(
        snapshot_id: String,
        repo_root: Option<&Path>,
        git_head: Option<&str>,
    ) -> Self {
        let disk_roots_digest = repo_root.map_or_else(String::new, |root| {
            Self::hash_disk_roots_from_root(root, git_head, None, &[])
        });
        Self::FullSnapshot {
            snapshot_id,
            disk_roots_digest,
        }
    }

    /// Extract target package names from `cargo test|clippy|check -p <crate>...`.
    // @sace-calls parse_scoped_cargo_packages_outcome
    #[must_use]
    pub fn parse_scoped_cargo_packages(command: &str, args: &[String]) -> Option<Vec<String>> {
        cargo_closure::parse_scoped_cargo_packages_outcome(command, args)
            .ok()
            .flatten()
    }

    /// Extract explicit relative target paths for scoped file/path test runners.
    // @sace-calls parse_scoped_path_spec
    #[must_use]
    pub fn parse_scoped_path_targets(command: &str, args: &[String]) -> Option<Vec<String>> {
        Self::parse_scoped_path_spec(command, args)
            .ok()
            .flatten()
            .map(|spec| spec.targets)
    }

    /// Canonical `(runner, targets, config_paths)` key for `ClosureDigestCache`.
    // @sace-calls parse_scoped_path_spec
    // @sace-calls as_str
    #[must_use]
    pub(crate) fn parse_scoped_path_cache_key(
        command: &str,
        args: &[String],
    ) -> Option<(&'static str, Vec<String>, Vec<String>)> {
        Self::parse_scoped_path_spec(command, args)
            .ok()
            .flatten()
            .map(|spec| (spec.kind.as_str(), spec.targets, spec.config_paths))
    }

    // @sace-calls extract_vitest_args
    // @sace-calls parse_vitest_args
    fn parse_scoped_path_spec(
        command: &str,
        args: &[String],
    ) -> Result<Option<ScopedPathSpec>, String> {
        let name = ToolchainVersionCache::program_basename(command);
        if name == "pytest" {
            return Self::scan_path_args(
                args,
                "-k -m --junitxml --maxfail --tb --durations -n --ignore --deselect",
                "-c -o --rootdir --confcutdir --override-ini",
                "-c -o --rootdir= --confcutdir= --override-ini=",
                true,
                true,
            )
            .map(|targets| {
                Some(ScopedPathSpec {
                    kind: PathScopeKind::Pytest,
                    targets,
                    config_paths: Vec::new(),
                })
            });
        }
        if name == "python" || name == "python3" || name.starts_with("python3.") {
            return Self::extract_python_targets(args).map(|targets| {
                Some(ScopedPathSpec {
                    kind: PathScopeKind::Python,
                    targets,
                    config_paths: Vec::new(),
                })
            });
        }
        if let Some(vitest_args) = vitest::extract_vitest_args(&name, args)? {
            let (targets, config_paths) = vitest::parse_vitest_args(vitest_args)?;
            return Ok(Some(ScopedPathSpec {
                kind: PathScopeKind::Vitest,
                targets,
                config_paths,
            }));
        }
        if name == "node" {
            return Self::extract_node_targets(args).map(|targets| {
                Some(ScopedPathSpec {
                    kind: PathScopeKind::Node,
                    targets,
                    config_paths: Vec::new(),
                })
            });
        }
        if name == "go" && args.first().map(String::as_str) == Some("test") {
            return Self::scan_path_args(
                &args[1..],
                "-run -skip -bench -count -timeout -tags -cpu -parallel -fuzz -fuzztime -outputdir",
                "-modfile --modfile -overlay --overlay -C --C ./... ... .",
                "-modfile= --modfile= -overlay= --overlay= -C= --C=",
                false,
                false,
            )
            .map(|targets| {
                Some(ScopedPathSpec {
                    kind: PathScopeKind::Go,
                    targets,
                    config_paths: Vec::new(),
                })
            });
        }
        Ok(None)
    }

    // @sace-calls hash_disk_roots_from_root
    fn hash_untracked_disk_roots_with_extras(
        snapshot: &Snapshot,
        repo_root: Option<&Path>,
        git_head: Option<&str>,
        extra_disk_files: &[(String, String)],
    ) -> String {
        let Some(root) = repo_root else {
            return if extra_disk_files.is_empty() {
                String::new()
            } else {
                sace_model::content_hash(&[(
                    "__config_chain__",
                    sace_model::content_hash(extra_disk_files),
                )])
            };
        };
        let tracked: BTreeSet<&str> = snapshot
            .containers
            .values()
            .map(|c| c.path_meta.as_str())
            .collect();
        Self::hash_disk_roots_from_root(root, git_head, Some(&tracked), extra_disk_files)
    }

    fn hash_disk_roots_from_root(
        root: &Path,
        git_head: Option<&str>,
        tracked: Option<&BTreeSet<&str>>,
        extra_disk_files: &[(String, String)],
    ) -> String {
        let mut extras = vec![("__git_head__", git_head.unwrap_or("<missing>").to_string())];
        for &rel in DISK_ROOT_CANDIDATES {
            if tracked.is_some_and(|set| set.contains(rel)) {
                continue;
            }
            let path = root.join(rel);
            if path.is_file()
                && let Ok(bytes) = std::fs::read(&path)
            {
                extras.push((rel, sace_model::sha256_hex(&bytes)));
            }
        }
        if !extra_disk_files.is_empty() {
            extras.push((
                "__config_chain__",
                sace_model::content_hash(extra_disk_files),
            ));
        }
        sace_model::content_hash(&extras)
    }

    // @sace-calls resolve_config_chain
    // @sace-calls match_vitest_containers
    fn graph_closure_outcome(
        snapshot: &Snapshot,
        scoped: &ScopedPathSpec,
        repo_root: Option<&Path>,
        git_head: Option<&str>,
    ) -> Result<(Self, Vec<String>), String> {
        let mut closure_containers = BTreeSet::new();
        let (resolved_targets, mut extra_disk_files) = Self::collect_scoped_closure(
            snapshot,
            scoped,
            repo_root,
            &mut closure_containers,
            None,
        )?;
        extra_disk_files.sort();
        extra_disk_files.dedup();
        let extra_disk_paths = extra_disk_files
            .iter()
            .map(|(path, _)| path.clone())
            .collect();
        let disk_roots_digest = Self::hash_untracked_disk_roots_with_extras(
            snapshot,
            repo_root,
            git_head,
            &extra_disk_files,
        );
        Ok((
            Self::Scoped {
                scope_kind: "graph",
                targets: resolved_targets,
                containers: Self::build_container_digests(snapshot, &closure_containers),
                disk_roots_digest,
            },
            extra_disk_paths,
        ))
    }

    /// Fill `closure_containers` for `scoped`. On error the set holds everything reached so
    /// far.
    fn collect_scoped_closure(
        snapshot: &Snapshot,
        scoped: &ScopedPathSpec,
        repo_root: Option<&Path>,
        closure_containers: &mut BTreeSet<ContainerId>,
        scans: Option<&mut ModuleScans>,
    ) -> Result<ScopedInputs, String> {
        let mut pending_containers = VecDeque::new();
        let mut extra_disk_files: Vec<(String, String)> = Vec::new();

        if !scoped.config_paths.is_empty() {
            let (cfg_containers, cfg_disk_files) =
                vitest::resolve_config_chain(snapshot, repo_root, &scoped.config_paths)?;
            for cid in cfg_containers {
                if closure_containers.insert(cid.clone()) {
                    pending_containers.push_back(cid);
                }
            }
            extra_disk_files.extend(cfg_disk_files);
        }

        let mut resolved_targets = Vec::with_capacity(scoped.targets.len());
        for target in &scoped.targets {
            let matched = if scoped.kind == PathScopeKind::Vitest {
                vitest::match_vitest_containers(snapshot, target, &scoped.config_paths)?
            } else {
                let ids = Self::match_containers_for_target(snapshot, scoped.kind, target);
                if ids.is_empty() {
                    return Err(format!("unindexed_target:{target}"));
                }
                ids
            };
            for cid in &matched {
                if closure_containers.insert(cid.clone()) {
                    pending_containers.push_back(cid.clone());
                }
            }
            if matched.len() == 1
                && let Some(ctr) = snapshot.containers.get(&matched[0])
            {
                resolved_targets.push(
                    ctr.path_meta
                        .strip_prefix("./")
                        .unwrap_or(&ctr.path_meta)
                        .to_string(),
                );
            } else {
                resolved_targets.push(target.clone());
            }
        }

        let walk = Self::expand_graph_closure(
            snapshot,
            scoped.kind,
            repo_root,
            closure_containers,
            &mut pending_containers,
            scans,
        );
        Self::insert_global_roots(snapshot, closure_containers);
        if let Some(reason) = walk.unproven {
            return Err(reason);
        }
        extra_disk_files.extend(walk.disk_imports.into_iter().map(|path| {
            let hash = repo_root
                .and_then(|root| std::fs::read(root.join(&path)).ok())
                .map_or_else(|| "<missing>".to_string(), |b| sace_model::sha256_hex(&b));
            (path, hash)
        }));
        Ok((resolved_targets, extra_disk_files))
    }

    pub(super) fn insert_global_roots(
        snapshot: &Snapshot,
        closure_containers: &mut BTreeSet<ContainerId>,
    ) {
        for container in snapshot.containers.values() {
            if Self::is_global_root(&container.path_meta) {
                closure_containers.insert(container.container_id.clone());
            }
        }
    }

    /// The containers a scoped Vitest command's closure reaches, even when the closure cannot
    /// be proven complete; `None` for any other command.
    pub(crate) fn scoped_vitest_members(
        snapshot: &Snapshot,
        repo_root: Option<&Path>,
        command: &str,
        args: &[String],
        scans: &mut ModuleScans,
    ) -> Option<BTreeSet<ContainerId>> {
        let scoped = Self::parse_scoped_path_spec(command, args)
            .ok()
            .flatten()
            .filter(|scoped| scoped.kind == PathScopeKind::Vitest)?;
        let mut closure = BTreeSet::new();
        // An incomplete closure still names what to load; the digest reports why.
        let _ =
            Self::collect_scoped_closure(snapshot, &scoped, repo_root, &mut closure, Some(scans));
        Some(closure)
    }

    /// Walk reference edges (and, for Vitest, module imports) to a fixed point. The walk
    /// finishes even after an unprovable dependency, and reports the first one.
    // @sace-calls imports_of
    pub(super) fn expand_graph_closure(
        snapshot: &Snapshot,
        kind: PathScopeKind,
        repo_root: Option<&Path>,
        closure_containers: &mut BTreeSet<ContainerId>,
        pending_containers: &mut VecDeque<ContainerId>,
        mut scans: Option<&mut ModuleScans>,
    ) -> Walk {
        let mut by_dir: BTreeMap<&str, Vec<&Container>> = BTreeMap::new();
        let mut testdata_by_dir: BTreeMap<&str, Vec<&Container>> = BTreeMap::new();
        for ctr in snapshot.containers.values() {
            let (dir, _) = Self::split_closure_path(&ctr.path_meta);
            by_dir.entry(dir).or_default().push(ctr);
            if let Some(owner) = Self::testdata_owner_dir(&ctr.path_meta) {
                testdata_by_dir.entry(owner).or_default().push(ctr);
            }
        }
        let mut container_symbols: BTreeMap<&str, Vec<&SymbolVersion>> = BTreeMap::new();
        for (_, sv) in snapshot.live_symbols() {
            container_symbols
                .entry(sv.container_id.as_str())
                .or_default()
                .push(sv);
        }
        let modules =
            (kind == PathScopeKind::Vitest).then(|| ModuleGraph::new(snapshot, repo_root));
        let mut disk_imports = BTreeSet::new();
        let mut unproven: Option<String> = None;
        let mut unproven_import: Option<String> = None;
        let mut visited_symbols = BTreeSet::new();
        let mut worklist = VecDeque::new();
        while !pending_containers.is_empty() || !worklist.is_empty() {
            while let Some(cid) = pending_containers.pop_front() {
                Self::enqueue_container_symbols(
                    &cid,
                    &container_symbols,
                    &mut visited_symbols,
                    &mut worklist,
                );
                let Some(ctr) = snapshot.containers.get(&cid) else {
                    continue;
                };
                Self::expand_container_companions(
                    ctr,
                    kind,
                    &by_dir,
                    &testdata_by_dir,
                    closure_containers,
                    pending_containers,
                );
                let Some(modules) = &modules else {
                    continue;
                };
                let bodies = container_symbols.get(cid.as_str()).into_iter().flatten();
                let imports =
                    modules.imports_of(&ctr.path_meta, bodies.copied(), scans.as_deref_mut());
                for target in imports.containers {
                    if closure_containers.insert(target.clone()) {
                        pending_containers.push_back(target);
                    }
                }
                disk_imports.extend(imports.disk_files);
                unproven_import = unproven_import.or_else(|| imports.error.clone());
                unproven = unproven.or(imports.error);
            }
            let Some(sym_id) = worklist.pop_front() else {
                continue;
            };
            let Some(sv) = snapshot.symbols.get(&sym_id) else {
                unproven.get_or_insert_with(|| format!("unresolved_edge:missing_symbol:{sym_id}"));
                continue;
            };
            // A member call on an unknown receiver loads no module: the receiver's code is
            // already in the module closure.
            let imports_followed = modules.is_some()
                && snapshot
                    .containers
                    .get(&sv.container_id)
                    .is_some_and(|c| is_js_module_path(&c.path_meta));
            for edge in &sv.refs {
                // Only executable code edges belong to the test's dependency closure;
                // documentation links (EdgeKind::DocLink) never force fallback or pull docs in.
                if !edge.kind.is_code_edge()
                    || (imports_followed && edge.kind.is_unresolved_member_call())
                {
                    continue;
                }
                let target = edge
                    .kind
                    .is_resolved()
                    .then(|| snapshot.symbols.get(&edge.to))
                    .flatten();
                let Some(target_sv) = target else {
                    unproven.get_or_insert_with(|| {
                        format!("unresolved_edge:{}->{}", sv.symbol_id, edge.to)
                    });
                    continue;
                };
                if !target_sv.alive {
                    continue;
                }
                if closure_containers.insert(target_sv.container_id.clone()) {
                    pending_containers.push_back(target_sv.container_id.clone());
                }
                if visited_symbols.insert(edge.to.clone()) {
                    worklist.push_back(edge.to.clone());
                }
            }
        }
        Walk {
            disk_imports,
            unproven,
            unproven_import,
        }
    }

    fn expand_container_companions(
        ctr: &Container,
        kind: PathScopeKind,
        by_dir: &BTreeMap<&str, Vec<&Container>>,
        testdata_by_dir: &BTreeMap<&str, Vec<&Container>>,
        closure_containers: &mut BTreeSet<ContainerId>,
        pending_containers: &mut VecDeque<ContainerId>,
    ) {
        let (pkg_dir, _) = Self::split_closure_path(&ctr.path_meta);
        let ext = Path::new(ctr.path_meta.strip_prefix("./").unwrap_or(&ctr.path_meta))
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("");
        let want_py = matches!(kind, PathScopeKind::Pytest | PathScopeKind::Python)
            || ext.eq_ignore_ascii_case("py");
        let want_ts_js = matches!(kind, PathScopeKind::Vitest | PathScopeKind::Node)
            || matches!(
                ext.to_ascii_lowercase().as_str(),
                "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs"
            );
        if want_py || want_ts_js {
            let mut cur = Some(pkg_dir);
            while let Some(dir) = cur {
                for sibling in by_dir.get(dir).into_iter().flatten() {
                    let (_, name) = Self::split_closure_path(&sibling.path_meta);
                    let is_py_cfg = matches!(
                        name,
                        "conftest.py"
                            | "__init__.py"
                            | "pytest.ini"
                            | "pyproject.toml"
                            | "setup.cfg"
                            | "tox.ini"
                    );
                    let is_ts_cfg = name == "package.json"
                        || (name.starts_with("tsconfig")
                            && Path::new(name)
                                .extension()
                                .is_some_and(|e| e.eq_ignore_ascii_case("json")))
                        || name.starts_with("vitest.config.")
                        || name.starts_with("vitest.workspace.")
                        || name.starts_with("vite.config.");
                    if ((want_py && is_py_cfg) || (want_ts_js && is_ts_cfg))
                        && closure_containers.insert(sibling.container_id.clone())
                    {
                        pending_containers.push_back(sibling.container_id.clone());
                    }
                }
                cur = (!dir.is_empty()).then(|| dir.rsplit_once('/').map_or("", |(p, _)| p));
            }
        }
        if ext.eq_ignore_ascii_case("go") {
            for companion in [by_dir.get(pkg_dir), testdata_by_dir.get(pkg_dir)]
                .into_iter()
                .flatten()
                .flatten()
            {
                if closure_containers.insert(companion.container_id.clone()) {
                    pending_containers.push_back(companion.container_id.clone());
                }
            }
        }
    }

    fn split_closure_path(raw: &str) -> (&str, &str) {
        let p = raw.strip_prefix("./").unwrap_or(raw);
        p.rsplit_once('/')
            .map_or(("", p), |(dir, name)| (dir, name))
    }

    fn testdata_owner_dir(raw: &str) -> Option<&str> {
        let p = raw.strip_prefix("./").unwrap_or(raw);
        if p.starts_with("testdata/") {
            Some("")
        } else {
            p.find("/testdata/").map(|idx| &p[..idx])
        }
    }

    fn match_containers_for_target(
        snapshot: &Snapshot,
        kind: PathScopeKind,
        target: &str,
    ) -> Vec<ContainerId> {
        fn norm(raw: &str) -> &str {
            raw.strip_prefix("./").unwrap_or(raw)
        }
        let _ = kind;
        if let Some(dir) = target.strip_suffix("/...") {
            let prefix = format!("{dir}/");
            return snapshot
                .containers
                .values()
                .filter(|c| norm(&c.path_meta).starts_with(&prefix))
                .map(|c| c.container_id.clone())
                .collect();
        }
        let dir_prefix = format!("{target}/");
        snapshot
            .containers
            .values()
            .filter(|c| {
                let p = norm(&c.path_meta);
                p == target || p.starts_with(&dir_prefix)
            })
            .map(|c| c.container_id.clone())
            .collect()
    }

    fn enqueue_container_symbols(
        container_id: &str,
        container_symbols: &BTreeMap<&str, Vec<&SymbolVersion>>,
        visited: &mut BTreeSet<SymbolId>,
        worklist: &mut VecDeque<SymbolId>,
    ) {
        for sv in container_symbols.get(container_id).into_iter().flatten() {
            if visited.insert(sv.symbol_id.clone()) {
                worklist.push_back(sv.symbol_id.clone());
            }
        }
    }

    fn build_container_digests(
        snapshot: &Snapshot,
        selected: &BTreeSet<ContainerId>,
    ) -> Vec<ContainerDigest> {
        let mut by_ctr: BTreeMap<&str, Vec<(String, String)>> = BTreeMap::new();
        for (sid, sv) in snapshot.live_symbols() {
            if selected.contains(&sv.container_id) {
                by_ctr
                    .entry(sv.container_id.as_str())
                    .or_default()
                    .push((sid.clone(), sv.version_hash.clone()));
            }
        }
        let mut out = Vec::with_capacity(selected.len());
        for cid in selected {
            let Some(container) = snapshot.containers.get(cid) else {
                continue;
            };
            let mut symbols = by_ctr.remove(cid.as_str()).unwrap_or_default();
            symbols.sort();
            out.push(ContainerDigest {
                container_id: cid.clone(),
                path_meta: container.path_meta.clone(),
                container_hash: container.container_hash.clone(),
                symbols,
            });
        }
        out
    }

    fn scan_path_args(
        args: &[String],
        value_flags: &str,
        blocked: &str,
        blocked_pfx: &str,
        collect_after_double_dash: bool,
        strip_nodeid: bool,
    ) -> Result<Vec<String>, String> {
        let mut targets = Vec::new();
        let mut i = 0usize;
        let to_target = |raw: &str| {
            if strip_nodeid {
                raw.split("::").next().unwrap_or(raw).to_string()
            } else {
                raw.to_string()
            }
        };
        while i < args.len() {
            let arg = args[i].as_str();
            if arg == "--" {
                if collect_after_double_dash {
                    targets.extend(args[i + 1..].iter().map(|r| to_target(r)));
                }
                break;
            }
            if blocked.split_ascii_whitespace().any(|f| f == arg)
                || blocked_pfx
                    .split_ascii_whitespace()
                    .any(|p| arg.starts_with(p))
            {
                return Err(format!("blocked_flag:{arg}"));
            }
            if value_flags.split_ascii_whitespace().any(|f| f == arg) {
                if i + 1 >= args.len() {
                    return Err(format!("missing_flag_value:{arg}"));
                }
                i += 2;
            } else if arg.starts_with('-') {
                i += 1;
            } else {
                targets.push(to_target(arg));
                i += 1;
            }
        }
        Self::normalize_target_paths_reason(targets)
    }

    fn extract_python_targets(args: &[String]) -> Result<Vec<String>, String> {
        let mut i = 0usize;
        while i < args.len() {
            let arg = args[i].as_str();
            if arg.starts_with("-c") || arg == "-" {
                return Err(format!("blocked_flag:{arg}"));
            }
            let module_spec = if arg == "-m" {
                let Some(m) = args.get(i + 1) else {
                    return Err("missing_flag_value:-m".to_string());
                };
                Some((m.as_str(), &args[i + 2..]))
            } else {
                arg.strip_prefix("-m")
                    .filter(|m| !m.is_empty())
                    .map(|attached| (attached, &args[i + 1..]))
            };
            if let Some((module, rest)) = module_spec {
                return match module {
                    "pytest" => Self::scan_path_args(
                        rest,
                        "-k -m --junitxml --maxfail --tb --durations -n --ignore --deselect",
                        "-c -o --rootdir --confcutdir --override-ini",
                        "-c -o --rootdir= --confcutdir= --override-ini=",
                        true,
                        true,
                    ),
                    "unittest" => Self::scan_path_args(rest, "-k", "discover", "", false, false),
                    _ => Err(format!("blocked_flag:-m{module}")),
                };
            }
            if matches!(arg, "-W" | "-X") {
                if i + 1 >= args.len() {
                    return Err(format!("missing_flag_value:{arg}"));
                }
                i += 2;
            } else if arg.starts_with('-') {
                i += 1;
            } else {
                return Self::normalize_target_paths_reason(vec![arg.to_string()]);
            }
        }
        Err("no_scoped_target".to_string())
    }

    fn extract_node_targets(args: &[String]) -> Result<Vec<String>, String> {
        let value_flags = "--test-name-pattern --test-reporter --test-reporter-destination \
            --test-concurrency --test-shard --test-timeout --conditions -C";
        let blocked = "-e --eval -p --print -r --require --import --loader \
            --experimental-loader --env-file --env-file-if-exists";
        let blocked_pfx = "-r --eval= --print= --require= --import= --loader= \
            --experimental-loader= --env-file= --env-file-if-exists=";
        let mut is_test = false;
        let mut targets = Vec::new();
        let mut i = 0usize;
        while i < args.len() {
            let arg = args[i].as_str();
            if blocked.split_ascii_whitespace().any(|f| f == arg)
                || blocked_pfx
                    .split_ascii_whitespace()
                    .any(|p| arg.starts_with(p))
            {
                return Err(format!("blocked_flag:{arg}"));
            }
            if arg == "--test" {
                is_test = true;
                i += 1;
            } else if value_flags.split_ascii_whitespace().any(|f| f == arg) {
                if i + 1 >= args.len() {
                    return Err(format!("missing_flag_value:{arg}"));
                }
                i += 2;
            } else if arg.starts_with('-') {
                i += 1;
            } else {
                targets.push(arg.to_string());
                if !is_test {
                    break;
                }
                i += 1;
            }
        }
        Self::normalize_target_paths_reason(targets)
    }

    // @sace-calls normalize_relative_path
    fn normalize_target_paths_reason(raw_targets: Vec<String>) -> Result<Vec<String>, String> {
        if raw_targets.is_empty() {
            return Err("no_scoped_target".to_string());
        }
        let mut out = BTreeSet::new();
        for raw in raw_targets {
            let norm = vitest::normalize_relative_path(&raw)
                .map_err(|()| format!("invalid_target:{raw}"))?;
            out.insert(norm);
        }
        Ok(out.into_iter().collect())
    }
}

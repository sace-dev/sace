//! Proven `effective_closure` computation for SACE's content-addressed test result cache
//! (`models/test_cache.qnt`, `proofs/SACE/TestCache.lean`).

use super::{
    ContainerDigest, DISK_ROOT_CANDIDATES, ExecContext, TestRunSpec, ToolchainVersionCache,
};
use crate::cargo_manifest::{CargoManifest, CargoManifests};
use sace_model::{Container, ContainerId, EdgeKind, Snapshot, SymbolId, SymbolVersion};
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
enum PathScopeKind {
    Pytest,
    Python,
    Vitest,
    Node,
    Go,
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
        if path.starts_with(".sace/")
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
    // @sace-calls hash_untracked_disk_roots
    // @sace-calls cargo_closure
    // @sace-calls resolve_cargo_transitive_crates
    // @sace-calls manifest_has_escaping_path
    // @sace-calls parse_cargo_container
    // @sace-calls parse_scoped_path_targets_with_kind
    // @sace-calls graph_closure
    // @sace-calls match_containers_for_target
    // @sace-calls expand_container_companions
    // @sace-calls enqueue_container_symbols
    // @sace-calls build_container_digests
    // @sace-calls split_closure_path
    // @sace-calls testdata_owner_dir
    #[must_use]
    pub fn compute_with_head(
        snapshot: &Snapshot,
        has_runtime_edges: bool,
        repo_root: Option<&Path>,
        git_head: Option<&str>,
        spec: &TestRunSpec,
        is_batch: bool,
    ) -> Self {
        let disk_roots_digest = Self::hash_untracked_disk_roots(snapshot, repo_root, git_head);
        let full = || Self::FullSnapshot {
            snapshot_id: snapshot.snapshot_id.clone(),
            disk_roots_digest: disk_roots_digest.clone(),
        };
        if is_batch || spec.cwd.is_some() {
            return full();
        }
        if let Some(packages) = Self::parse_scoped_cargo_packages(&spec.command, &spec.args) {
            return Self::cargo_closure(snapshot, &packages, disk_roots_digest.clone())
                .unwrap_or_else(full);
        }
        if !has_runtime_edges
            && let Some((kind, targets)) =
                Self::parse_scoped_path_targets_with_kind(&spec.command, &spec.args)
        {
            return Self::graph_closure(snapshot, kind, &targets, disk_roots_digest.clone())
                .unwrap_or_else(full);
        }
        full()
    }

    /// Build a fail-closed `FullSnapshot` closure digest without loading all containers.
    #[must_use]
    pub fn full_snapshot(snapshot_id: String, repo_root: Option<&Path>) -> Self {
        let head = repo_root.and_then(ExecContext::git_head);
        Self::full_snapshot_with_head(snapshot_id, repo_root, head.as_deref())
    }

    /// Build a fail-closed `FullSnapshot` closure digest with a pre-verified Git `HEAD` SHA.
    #[must_use]
    pub fn full_snapshot_with_head(
        snapshot_id: String,
        repo_root: Option<&Path>,
        git_head: Option<&str>,
    ) -> Self {
        let disk_roots_digest = repo_root.map_or_else(String::new, |root| {
            let mut extras = vec![("__git_head__", git_head.unwrap_or("<missing>").to_string())];
            for &rel in DISK_ROOT_CANDIDATES {
                let path = root.join(rel);
                if path.is_file()
                    && let Ok(bytes) = std::fs::read(&path)
                {
                    extras.push((rel, sace_model::sha256_hex(&bytes)));
                }
            }
            sace_model::content_hash(&extras)
        });
        Self::FullSnapshot {
            snapshot_id,
            disk_roots_digest,
        }
    }

    /// Extract target package names from `cargo test|clippy|check -p <crate>...`.
    #[must_use]
    pub fn parse_scoped_cargo_packages(command: &str, args: &[String]) -> Option<Vec<String>> {
        if ToolchainVersionCache::program_basename(command) != "cargo" {
            return None;
        }
        let mut i = usize::from(args.first().is_some_and(|a| a.starts_with('+')));
        match args.get(i)?.as_str() {
            "test" | "clippy" | "check" => i += 1,
            "nextest" if args.get(i + 1).map(String::as_str) == Some("run") => i += 2,
            _ => return None,
        }
        let blocked = "--workspace --all --manifest-path --exclude --config -Z";
        let blocked_pfx = "--manifest-path= --exclude= --config= -Z";
        let mut packages = BTreeSet::new();
        while i < args.len() {
            let arg = args[i].as_str();
            if arg == "--" {
                break;
            }
            if blocked.split_ascii_whitespace().any(|f| f == arg)
                || blocked_pfx
                    .split_ascii_whitespace()
                    .any(|p| arg.starts_with(p))
            {
                return None;
            }
            if arg == "-p" || arg == "--package" {
                let pkg = args.get(i + 1)?;
                if pkg.is_empty() || pkg.starts_with('-') {
                    return None;
                }
                packages.insert(pkg.clone());
                i += 2;
                continue;
            }
            if let Some(pkg) = arg
                .strip_prefix("--package=")
                .or_else(|| arg.strip_prefix("-p="))
            {
                if pkg.is_empty() {
                    return None;
                }
                packages.insert(pkg.to_string());
            }
            i += 1;
        }
        (!packages.is_empty()).then(|| packages.into_iter().collect())
    }

    /// Extract explicit relative target paths for scoped file/path test runners.
    // @sace-calls parse_scoped_path_targets_with_kind
    // @sace-calls extract_python_targets
    // @sace-calls extract_node_targets
    // @sace-calls scan_path_args
    // @sace-calls normalize_target_paths
    #[must_use]
    pub fn parse_scoped_path_targets(command: &str, args: &[String]) -> Option<Vec<String>> {
        Self::parse_scoped_path_targets_with_kind(command, args).map(|(_, targets)| targets)
    }

    fn parse_scoped_path_targets_with_kind(
        command: &str,
        args: &[String],
    ) -> Option<(PathScopeKind, Vec<String>)> {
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
            .map(|t| (PathScopeKind::Pytest, t));
        }
        if name == "python" || name == "python3" || name.starts_with("python3.") {
            return Self::extract_python_targets(args).map(|t| (PathScopeKind::Python, t));
        }
        if name == "vitest"
            || (matches!(name.as_str(), "npx" | "pnpm")
                && args.first().map(String::as_str) == Some("vitest"))
        {
            let rest = if name == "vitest" { args } else { &args[1..] };
            let start = usize::from(rest.first().map(String::as_str) == Some("run"));
            return Self::scan_path_args(
                &rest[start..],
                "-t --testNamePattern --reporter --project --pool --maxWorkers --minWorkers --testTimeout --environment",
                "-c --config -r --root --setupFiles --setup-files",
                "-c -r --config= --root= --setupFiles= --setup-files=",
                false,
                false,
            )
            .map(|t| (PathScopeKind::Vitest, t));
        }
        if name == "node" {
            return Self::extract_node_targets(args).map(|t| (PathScopeKind::Node, t));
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
            .map(|t| (PathScopeKind::Go, t));
        }
        None
    }

    fn hash_untracked_disk_roots(
        snapshot: &Snapshot,
        repo_root: Option<&Path>,
        git_head: Option<&str>,
    ) -> String {
        let Some(root) = repo_root else {
            return String::new();
        };
        let tracked: BTreeSet<&str> = snapshot
            .containers
            .values()
            .map(|c| c.path_meta.as_str())
            .collect();
        let mut extras = vec![("__git_head__", git_head.unwrap_or("<missing>").to_string())];
        for &rel in DISK_ROOT_CANDIDATES {
            if !tracked.contains(rel) {
                let path = root.join(rel);
                if path.is_file()
                    && let Ok(bytes) = std::fs::read(&path)
                {
                    extras.push((rel, sace_model::sha256_hex(&bytes)));
                }
            }
        }
        sace_model::content_hash(&extras)
    }

    fn cargo_closure(
        snapshot: &Snapshot,
        target_packages: &[String],
        disk_roots_digest: String,
    ) -> Option<Self> {
        let mut parsed_manifests: BTreeMap<String, CargoManifest> = BTreeMap::new();
        for container in snapshot.containers.values() {
            let prefix = if container.path_meta == "Cargo.toml" {
                ""
            } else if let Some(p) = container.path_meta.strip_suffix("/Cargo.toml") {
                p
            } else {
                continue;
            };
            parsed_manifests.insert(
                prefix.to_string(),
                Self::parse_cargo_container(snapshot, container)?,
            );
        }
        if parsed_manifests.is_empty() {
            return None;
        }
        let manifests = CargoManifests::new(parsed_manifests);
        if manifests
            .get("")
            .is_some_and(|root| root.has_patch_or_replace)
        {
            return None;
        }
        let closure_prefixes = Self::resolve_cargo_transitive_crates(&manifests, target_packages)?;
        let selected: BTreeSet<ContainerId> = snapshot
            .containers
            .values()
            .filter(|c| {
                Self::is_global_root(&c.path_meta)
                    || manifests
                        .package_of(&c.path_meta)
                        .is_some_and(|p| closure_prefixes.contains(p))
                    || closure_prefixes.iter().any(|p| {
                        !p.is_empty()
                            && (c.path_meta == *p || c.path_meta.starts_with(&format!("{p}/")))
                    })
            })
            .map(|c| c.container_id.clone())
            .collect();
        if selected.is_empty() {
            return None;
        }
        Some(Self::Scoped {
            scope_kind: "cargo",
            targets: target_packages.to_vec(),
            containers: Self::build_container_digests(snapshot, &selected),
            disk_roots_digest,
        })
    }

    fn manifest_has_escaping_path(manifest: &CargoManifest) -> bool {
        let escapes = |p: &str| {
            let norm = p.replace('\\', "/");
            norm.starts_with('/') || norm.get(1..2) == Some(":") || norm.contains("..")
        };
        manifest.lib_path.as_deref().is_some_and(escapes)
            || manifest.build_script.as_deref().is_some_and(escapes)
            || manifest.target_paths.iter().any(|p| escapes(p))
    }

    fn resolve_cargo_transitive_crates(
        manifests: &CargoManifests,
        target_packages: &[String],
    ) -> Option<BTreeSet<String>> {
        let mut by_name: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (prefix, manifest) in manifests.packages() {
            if let Some(name) = manifest.package.as_deref() {
                by_name.entry(name).or_default().push(prefix);
            }
        }
        let mut closure_prefixes = BTreeSet::new();
        let mut queue = VecDeque::new();
        for pkg in target_packages {
            let matches = by_name.get(pkg.as_str())?;
            if matches.len() != 1 {
                return None;
            }
            let prefix = matches[0].to_string();
            if closure_prefixes.insert(prefix.clone()) {
                queue.push_back(prefix);
            }
        }
        while let Some(own_dir) = queue.pop_front() {
            let manifest = manifests.get(&own_dir)?;
            if manifest.has_patch_or_replace || Self::manifest_has_escaping_path(manifest) {
                return None;
            }
            let workspace = manifests.workspace_of(&own_dir);
            for dep in &manifest.dependencies {
                if dep.workspace && !workspace?.1.workspace_dependencies.contains_key(&dep.key) {
                    return None;
                }
                let (resolved, path_dir) = dep.resolve(&own_dir, workspace);
                if resolved.path.is_some() {
                    let dep_prefix = path_dir?;
                    manifests.get(&dep_prefix)?;
                    if closure_prefixes.insert(dep_prefix.clone()) {
                        queue.push_back(dep_prefix);
                    }
                }
            }
        }
        Some(closure_prefixes)
    }

    fn parse_cargo_container(snapshot: &Snapshot, container: &Container) -> Option<CargoManifest> {
        let mut members: Vec<&SymbolVersion> = Vec::with_capacity(container.members.len());
        for id in &container.members {
            let symbol = snapshot.symbols.get(id)?;
            if symbol.alive && symbol.parent_id.is_none() {
                members.push(symbol);
            }
        }
        members.sort_by(|a, b| {
            a.order_rank
                .cmp(&b.order_rank)
                .then_with(|| a.symbol_id.cmp(&b.symbol_id))
        });
        let mut text = String::new();
        for symbol in members {
            text.push_str(&symbol.body);
            text.push('\n');
        }
        CargoManifest::parse(&text).ok()
    }

    fn graph_closure(
        snapshot: &Snapshot,
        kind: PathScopeKind,
        targets: &[String],
        disk_roots_digest: String,
    ) -> Option<Self> {
        let mut closure_containers = BTreeSet::new();
        let mut pending_containers = VecDeque::new();
        for target in targets {
            let matched = Self::match_containers_for_target(snapshot, kind, target);
            if matched.is_empty() {
                return None;
            }
            for cid in matched {
                if closure_containers.insert(cid.clone()) {
                    pending_containers.push_back(cid);
                }
            }
        }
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
                if let Some(ctr) = snapshot.containers.get(&cid) {
                    Self::expand_container_companions(
                        ctr,
                        kind,
                        &by_dir,
                        &testdata_by_dir,
                        &mut closure_containers,
                        &mut pending_containers,
                    );
                }
            }
            let Some(sym_id) = worklist.pop_front() else {
                continue;
            };
            let sv = snapshot.symbols.get(&sym_id)?;
            for edge in &sv.refs {
                if edge.kind == EdgeKind::Unresolved {
                    return None;
                }
                let target_sv = snapshot.symbols.get(&edge.to)?;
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
        for container in snapshot.containers.values() {
            if Self::is_global_root(&container.path_meta) {
                closure_containers.insert(container.container_id.clone());
            }
        }
        Some(Self::Scoped {
            scope_kind: "graph",
            targets: targets.to_vec(),
            containers: Self::build_container_digests(snapshot, &closure_containers),
            disk_roots_digest,
        })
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
        if kind == PathScopeKind::Vitest {
            let exact: Vec<ContainerId> = snapshot
                .containers
                .values()
                .filter(|c| norm(&c.path_meta) == target)
                .map(|c| c.container_id.clone())
                .collect();
            let needle = target.to_ascii_lowercase();
            let ambiguous = snapshot.containers.values().any(|c| {
                let p = norm(&c.path_meta);
                p != target && p.to_ascii_lowercase().contains(&needle)
            });
            return if exact.is_empty() || ambiguous {
                Vec::new()
            } else {
                exact
            };
        }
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
    ) -> Option<Vec<String>> {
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
                return None;
            }
            if value_flags.split_ascii_whitespace().any(|f| f == arg) {
                i += 2;
            } else if arg.starts_with('-') {
                i += 1;
            } else {
                targets.push(to_target(arg));
                i += 1;
            }
        }
        Self::normalize_target_paths(targets)
    }

    fn extract_python_targets(args: &[String]) -> Option<Vec<String>> {
        let mut i = 0usize;
        while i < args.len() {
            let arg = args[i].as_str();
            if arg.starts_with("-c") || arg == "-" {
                return None;
            }
            let module_spec = if arg == "-m" {
                Some((args.get(i + 1)?.as_str(), &args[i + 2..]))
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
                    _ => None,
                };
            }
            if matches!(arg, "-W" | "-X") {
                i += 2;
            } else if arg.starts_with('-') {
                i += 1;
            } else {
                return Self::normalize_target_paths(vec![arg.to_string()]);
            }
        }
        None
    }

    fn extract_node_targets(args: &[String]) -> Option<Vec<String>> {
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
                return None;
            }
            if arg == "--test" {
                is_test = true;
                i += 1;
            } else if value_flags.split_ascii_whitespace().any(|f| f == arg) {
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
        Self::normalize_target_paths(targets)
    }

    fn normalize_target_paths(raw_targets: Vec<String>) -> Option<Vec<String>> {
        if raw_targets.is_empty() {
            return None;
        }
        let mut out = BTreeSet::new();
        for raw in raw_targets {
            let trimmed = raw.strip_prefix("./").unwrap_or(&raw).trim_end_matches('/');
            if trimmed.is_empty()
                || trimmed.starts_with('/')
                || trimmed.contains('\\')
                || trimmed.split('/').any(|seg| seg == ".." || seg == ".")
            {
                return None;
            }
            out.insert(trimmed.to_string());
        }
        Some(out.into_iter().collect())
    }
}

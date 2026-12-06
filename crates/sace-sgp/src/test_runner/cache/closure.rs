//! Proven `effective_closure` computation for SACE's content-addressed test result cache
//! (`models/test_cache.qnt`, `proofs/SACE/TestCache.lean`).

use super::TestRunSpec;
use super::{ContainerDigest, DISK_ROOT_CANDIDATES, ToolchainVersionCache};
use crate::cargo_manifest::{CargoManifest, CargoManifests};
use sace_model::{Container, ContainerId, EdgeKind, Snapshot, SymbolId, SymbolVersion};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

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
        if path.starts_with(".sace/") || path.starts_with(".cargo/") {
            return true;
        }
        if matches!(
            path,
            "sace.toml"
                | "Cargo.toml"
                | "Cargo.lock"
                | "rust-toolchain"
                | "rust-toolchain.toml"
                | "clippy.toml"
                | ".clippy.toml"
                | "deny.toml"
                | "rustfmt.toml"
                | ".rustfmt.toml"
                | "package.json"
                | "package-lock.json"
                | "pnpm-lock.yaml"
                | "pnpm-workspace.yaml"
                | "yarn.lock"
                | "bun.lock"
                | "bun.lockb"
                | ".npmrc"
                | ".nvmrc"
                | ".node-version"
                | "pyproject.toml"
                | "poetry.lock"
                | "uv.lock"
                | "setup.py"
                | "setup.cfg"
                | "pytest.ini"
                | "tox.ini"
                | "conftest.py"
                | "Pipfile"
                | "Pipfile.lock"
                | ".python-version"
                | "go.mod"
                | "go.sum"
                | "go.work"
                | "go.work.sum"
                | "Package.swift"
                | "Package.resolved"
                | "lakefile.lean"
                | "lakefile.toml"
                | "lean-toolchain"
                | "Makefile"
                | "justfile"
                | "Justfile"
        ) {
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
                || path.starts_with("jest.config.")
                || path.starts_with("babel.config.");
        }
        false
    }

    /// Compute the proven `effective_closure` digest for `(snapshot, spec, batch)`.
    // @sace-calls hash_untracked_disk_roots
    // @sace-calls cargo_closure
    // @sace-calls resolve_cargo_transitive_crates
    // @sace-calls parse_cargo_container
    // @sace-calls graph_closure
    // @sace-calls match_containers_for_target
    // @sace-calls enqueue_container_symbols
    // @sace-calls build_container_digests
    #[must_use]
    pub fn compute(
        snapshot: &Snapshot,
        has_runtime_edges: bool,
        repo_root: Option<&Path>,
        spec: &TestRunSpec,
        is_batch: bool,
    ) -> Self {
        let disk_roots_digest = Self::hash_untracked_disk_roots(snapshot, repo_root);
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
            && let Some(targets) = Self::parse_scoped_path_targets(&spec.command, &spec.args)
        {
            return Self::graph_closure(snapshot, &targets, disk_roots_digest.clone())
                .unwrap_or_else(full);
        }
        full()
    }

    /// Build a fail-closed `FullSnapshot` closure digest without loading all containers.
    #[must_use]
    pub fn full_snapshot(snapshot_id: String, repo_root: Option<&Path>) -> Self {
        let disk_roots_digest = repo_root.map_or_else(String::new, |root| {
            let mut extras: Vec<(&str, String)> = Vec::new();
            for &rel in DISK_ROOT_CANDIDATES {
                let path = root.join(rel);
                if path.is_file()
                    && let Ok(bytes) = std::fs::read(&path)
                {
                    extras.push((rel, sace_model::sha256_hex(&bytes)));
                }
            }
            if extras.is_empty() {
                String::new()
            } else {
                sace_model::content_hash(&extras)
            }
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
        let sub = args.get(i)?.as_str();
        match sub {
            "test" | "clippy" | "check" => i += 1,
            "nextest" if args.get(i + 1).map(String::as_str) == Some("run") => i += 2,
            _ => return None,
        }
        let mut packages = BTreeSet::new();
        while i < args.len() {
            let arg = args[i].as_str();
            if arg == "--" {
                break;
            }
            if matches!(
                arg,
                "--workspace" | "--all" | "--manifest-path" | "--exclude"
            ) || arg.starts_with("--manifest-path=")
                || arg.starts_with("--exclude=")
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
    // @sace-calls extract_pytest_targets
    // @sace-calls extract_python_targets
    // @sace-calls extract_unittest_targets
    // @sace-calls extract_vitest_targets
    // @sace-calls extract_node_targets
    // @sace-calls extract_go_test_targets
    // @sace-calls normalize_target_paths
    #[must_use]
    pub fn parse_scoped_path_targets(command: &str, args: &[String]) -> Option<Vec<String>> {
        let name = ToolchainVersionCache::program_basename(command);
        if name == "pytest" {
            return Self::extract_pytest_targets(args);
        }
        if name == "python" || name == "python3" || name.starts_with("python3.") {
            return Self::extract_python_targets(args);
        }
        if name == "vitest" {
            return Self::extract_vitest_targets(args);
        }
        if matches!(name.as_str(), "npx" | "pnpm")
            && args.first().map(String::as_str) == Some("vitest")
        {
            return Self::extract_vitest_targets(&args[1..]);
        }
        if name == "node" {
            return Self::extract_node_targets(args);
        }
        if name == "go" && args.first().map(String::as_str) == Some("test") {
            return Self::extract_go_test_targets(&args[1..]);
        }
        None
    }

    fn hash_untracked_disk_roots(snapshot: &Snapshot, repo_root: Option<&Path>) -> String {
        let Some(root) = repo_root else {
            return String::new();
        };
        let tracked: BTreeSet<&str> = snapshot
            .containers
            .values()
            .map(|c| c.path_meta.as_str())
            .collect();
        let mut extras: Vec<(&str, String)> = Vec::new();
        for &rel in DISK_ROOT_CANDIDATES {
            if tracked.contains(rel) {
                continue;
            }
            let path = root.join(rel);
            if path.is_file()
                && let Ok(bytes) = std::fs::read(&path)
            {
                extras.push((rel, sace_model::sha256_hex(&bytes)));
            }
        }
        if extras.is_empty() {
            String::new()
        } else {
            sace_model::content_hash(&extras)
        }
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
            let manifest = Self::parse_cargo_container(snapshot, container)?;
            parsed_manifests.insert(prefix.to_string(), manifest);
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
        let containers = Self::build_container_digests(snapshot, &selected);
        Some(Self::Scoped {
            scope_kind: "cargo",
            targets: target_packages.to_vec(),
            containers,
            disk_roots_digest,
        })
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
        let mut closure_prefixes: BTreeSet<String> = BTreeSet::new();
        let mut queue: VecDeque<String> = VecDeque::new();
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
            if manifest.has_patch_or_replace
                || manifest
                    .build_script
                    .as_deref()
                    .is_some_and(|bs| bs.contains(".."))
            {
                return None;
            }
            let workspace = manifests.workspace_of(&own_dir);
            for dep in &manifest.dependencies {
                if dep.workspace {
                    let (_, ws_manifest) = workspace?;
                    if !ws_manifest.workspace_dependencies.contains_key(&dep.key) {
                        return None;
                    }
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
        targets: &[String],
        disk_roots_digest: String,
    ) -> Option<Self> {
        let mut closure_containers: BTreeSet<ContainerId> = BTreeSet::new();
        for target in targets {
            let matched = Self::match_containers_for_target(snapshot, target);
            if matched.is_empty() {
                return None;
            }
            closure_containers.extend(matched);
        }
        let mut container_symbols: BTreeMap<&str, Vec<&SymbolVersion>> = BTreeMap::new();
        for sv in snapshot.live_symbols().map(|(_, sv)| sv) {
            container_symbols
                .entry(sv.container_id.as_str())
                .or_default()
                .push(sv);
        }
        let mut visited_symbols: BTreeSet<SymbolId> = BTreeSet::new();
        let mut worklist: VecDeque<SymbolId> = VecDeque::new();
        for cid in &closure_containers {
            Self::enqueue_container_symbols(
                cid,
                &container_symbols,
                &mut visited_symbols,
                &mut worklist,
            );
        }
        while let Some(sym_id) = worklist.pop_front() {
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
                    Self::enqueue_container_symbols(
                        &target_sv.container_id,
                        &container_symbols,
                        &mut visited_symbols,
                        &mut worklist,
                    );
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
        let containers = Self::build_container_digests(snapshot, &closure_containers);
        Some(Self::Scoped {
            scope_kind: "graph",
            targets: targets.to_vec(),
            containers,
            disk_roots_digest,
        })
    }

    fn match_containers_for_target(snapshot: &Snapshot, target: &str) -> Vec<ContainerId> {
        if let Some(dir) = target.strip_suffix("/...") {
            let prefix = format!("{dir}/");
            return snapshot
                .containers
                .values()
                .filter(|c| c.path_meta.starts_with(&prefix))
                .map(|c| c.container_id.clone())
                .collect();
        }
        let dir_prefix = format!("{target}/");
        snapshot
            .containers
            .values()
            .filter(|c| c.path_meta == target || c.path_meta.starts_with(&dir_prefix))
            .map(|c| c.container_id.clone())
            .collect()
    }

    fn enqueue_container_symbols(
        container_id: &str,
        container_symbols: &BTreeMap<&str, Vec<&SymbolVersion>>,
        visited: &mut BTreeSet<SymbolId>,
        worklist: &mut VecDeque<SymbolId>,
    ) {
        if let Some(symbols) = container_symbols.get(container_id) {
            for sv in symbols {
                if visited.insert(sv.symbol_id.clone()) {
                    worklist.push_back(sv.symbol_id.clone());
                }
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

    fn extract_pytest_targets(args: &[String]) -> Option<Vec<String>> {
        const VALUE_FLAGS: &[&str] = &[
            "-k",
            "-m",
            "-c",
            "-o",
            "--rootdir",
            "--confcutdir",
            "--junitxml",
            "--maxfail",
            "--tb",
            "--durations",
            "-n",
            "--ignore",
            "--deselect",
        ];
        let mut targets = Vec::new();
        let mut i = 0usize;
        while i < args.len() {
            let arg = args[i].as_str();
            if arg == "--" {
                for rest in &args[i + 1..] {
                    targets.push(rest.split("::").next().unwrap_or(rest).to_string());
                }
                break;
            }
            if VALUE_FLAGS.contains(&arg) {
                i += 2;
                continue;
            }
            if arg.starts_with('-') {
                i += 1;
                continue;
            }
            targets.push(arg.split("::").next().unwrap_or(arg).to_string());
            i += 1;
        }
        Self::normalize_target_paths(targets)
    }

    fn extract_python_targets(args: &[String]) -> Option<Vec<String>> {
        let mut i = 0usize;
        while i < args.len() {
            let arg = args[i].as_str();
            if arg == "-c" || arg == "-" {
                return None;
            }
            if arg == "-m" {
                let module = args.get(i + 1)?.as_str();
                return match module {
                    "pytest" => Self::extract_pytest_targets(&args[i + 2..]),
                    "unittest" => Self::extract_unittest_targets(&args[i + 2..]),
                    _ => None,
                };
            }
            if matches!(arg, "-W" | "-X") {
                i += 2;
                continue;
            }
            if arg.starts_with('-') {
                i += 1;
                continue;
            }
            return Self::normalize_target_paths(vec![arg.to_string()]);
        }
        None
    }

    fn extract_unittest_targets(args: &[String]) -> Option<Vec<String>> {
        let mut targets = Vec::new();
        let mut i = 0usize;
        while i < args.len() {
            let arg = args[i].as_str();
            if arg == "discover" {
                return None;
            }
            if arg == "-k" {
                i += 2;
                continue;
            }
            if arg.starts_with('-') {
                i += 1;
                continue;
            }
            targets.push(arg.to_string());
            i += 1;
        }
        Self::normalize_target_paths(targets)
    }

    fn extract_vitest_targets(args: &[String]) -> Option<Vec<String>> {
        const VALUE_FLAGS: &[&str] = &[
            "-t",
            "--testNamePattern",
            "--reporter",
            "-r",
            "--config",
            "-c",
            "--project",
            "--pool",
            "--maxWorkers",
            "--minWorkers",
            "--testTimeout",
            "--environment",
        ];
        let mut targets = Vec::new();
        let mut i = usize::from(args.first().map(String::as_str) == Some("run"));
        while i < args.len() {
            let arg = args[i].as_str();
            if arg == "--" {
                break;
            }
            if VALUE_FLAGS.contains(&arg) {
                if matches!(arg, "--config" | "-c") {
                    return None;
                }
                i += 2;
                continue;
            }
            if arg.starts_with("--config=") || arg.starts_with("-c=") {
                return None;
            }
            if arg.starts_with('-') {
                i += 1;
                continue;
            }
            targets.push(arg.to_string());
            i += 1;
        }
        Self::normalize_target_paths(targets)
    }

    fn extract_node_targets(args: &[String]) -> Option<Vec<String>> {
        const VALUE_FLAGS: &[&str] = &[
            "--test-name-pattern",
            "--test-reporter",
            "--test-reporter-destination",
            "--test-concurrency",
            "--test-shard",
            "--test-timeout",
            "-r",
            "--require",
            "--import",
            "--loader",
            "--conditions",
            "-C",
        ];
        let mut is_test = false;
        let mut targets = Vec::new();
        let mut i = 0usize;
        while i < args.len() {
            let arg = args[i].as_str();
            if matches!(arg, "-e" | "--eval" | "-p" | "--print") {
                return None;
            }
            if arg == "--test" {
                is_test = true;
                i += 1;
                continue;
            }
            if VALUE_FLAGS.contains(&arg) {
                i += 2;
                continue;
            }
            if arg.starts_with('-') {
                i += 1;
                continue;
            }
            targets.push(arg.to_string());
            if !is_test {
                break;
            }
            i += 1;
        }
        Self::normalize_target_paths(targets)
    }

    fn extract_go_test_targets(args: &[String]) -> Option<Vec<String>> {
        const VALUE_FLAGS: &[&str] = &[
            "-run",
            "-skip",
            "-bench",
            "-count",
            "-timeout",
            "-tags",
            "-cpu",
            "-parallel",
            "-fuzz",
            "-fuzztime",
            "-outputdir",
        ];
        let mut targets = Vec::new();
        let mut i = 0usize;
        while i < args.len() {
            let arg = args[i].as_str();
            if arg == "--" {
                break;
            }
            if VALUE_FLAGS.contains(&arg) {
                i += 2;
                continue;
            }
            if arg.starts_with('-') {
                i += 1;
                continue;
            }
            if arg == "./..." || arg == "..." || arg == "." {
                return None;
            }
            targets.push(arg.to_string());
            i += 1;
        }
        Self::normalize_target_paths(targets)
    }

    fn normalize_target_paths(raw_targets: Vec<String>) -> Option<Vec<String>> {
        if raw_targets.is_empty() {
            return None;
        }
        let mut out = BTreeSet::new();
        for raw in raw_targets {
            let trimmed = raw.strip_prefix("./").unwrap_or(&raw);
            let trimmed = trimmed.trim_end_matches('/');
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

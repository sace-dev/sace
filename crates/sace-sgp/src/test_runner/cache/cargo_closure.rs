//! Transitive Cargo crate closure resolution for SACE's test result cache.

use super::{ClosureDigest, ContainerDigest, ToolchainVersionCache};
use crate::cargo_manifest::{CargoManifest, CargoManifests};
use sace_model::{Container, ContainerId, Snapshot, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub(super) fn parse_scoped_cargo_packages_outcome(
    command: &str,
    args: &[String],
) -> Result<Option<Vec<String>>, String> {
    if ToolchainVersionCache::program_basename(command) != "cargo" {
        return Ok(None);
    }
    let mut i = usize::from(args.first().is_some_and(|a| a.starts_with('+')));
    match args.get(i).map(String::as_str) {
        Some("test" | "clippy" | "check") => i += 1,
        Some("nextest") if args.get(i + 1).map(String::as_str) == Some("run") => i += 2,
        _ => return Ok(None),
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
            return Err(format!("blocked_flag:{arg}"));
        }
        if arg == "-p" || arg == "--package" {
            let Some(pkg) = args.get(i + 1) else {
                return Err(format!("missing_flag_value:{arg}"));
            };
            if pkg.is_empty() || pkg.starts_with('-') {
                return Err(format!("invalid_target:{pkg}"));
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
                return Err(format!("invalid_target:{arg}"));
            }
            packages.insert(pkg.to_string());
        }
        i += 1;
    }
    if packages.is_empty() {
        Err("no_scoped_target".to_string())
    } else {
        Ok(Some(packages.into_iter().collect()))
    }
}

// @sace-calls parse_cargo_container
// @sace-calls resolve_cargo_transitive_crates
// @sace-calls manifest_has_escaping_path
pub(super) fn cargo_closure(
    snapshot: &Snapshot,
    target_packages: &[String],
    disk_roots_digest: String,
    build_digests: fn(&Snapshot, &BTreeSet<ContainerId>) -> Vec<ContainerDigest>,
) -> Option<ClosureDigest> {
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
            parse_cargo_container(snapshot, container)?,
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
    let closure_prefixes = resolve_cargo_transitive_crates(&manifests, target_packages)?;
    let selected: BTreeSet<ContainerId> = snapshot
        .containers
        .values()
        .filter(|c| {
            ClosureDigest::is_global_root(&c.path_meta)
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
    Some(ClosureDigest::Scoped {
        scope_kind: "cargo",
        targets: target_packages.to_vec(),
        containers: build_digests(snapshot, &selected),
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
        if manifest.has_patch_or_replace || manifest_has_escaping_path(manifest) {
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

use super::{
    ValidationOverlay, ValidationSource, ValidationWorkspace, is_declaration_file, is_source,
};
use crate::move_containers::{module_resolver, resolve_relative_target};
use oxc_resolver::Resolver;
use sace_engine::adapter::matches_validation_auxiliary_file;
use sace_model::Snapshot;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

fn source_directories(sources: &BTreeMap<String, ValidationSource>) -> BTreeSet<&Path> {
    sources
        .keys()
        .map(Path::new)
        .flat_map(|path| path.ancestors().skip(1))
        .collect()
}

pub(crate) fn safe_relative_path(path: &Path) -> bool {
    let Some(text) = path.to_str() else {
        return false;
    };
    !text.is_empty()
        && !text.contains(['\\', ':', '\r', '\n', '\0'])
        && text
            .split('/')
            .all(|part| !matches!(part, "" | "." | ".." | "node_modules"))
}

pub(super) fn load_checkout_configs(
    workspace: &ValidationWorkspace<'_>,
    sources: &BTreeMap<String, ValidationSource>,
    configs: &mut BTreeMap<String, String>,
    known_configs: &BTreeSet<String>,
    auxiliary: &[String],
) -> io::Result<()> {
    let Some(root) = workspace.repo_root.filter(|root| root.is_dir()) else {
        return Ok(());
    };
    let root = sace_host::canonical_plain(root)?;
    for directory in source_directories(sources) {
        if !directory.as_os_str().is_empty() && !safe_relative_path(directory) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsafe TypeScript source directory",
            ));
        }
        let entries = match fs::read_dir(root.join(directory)) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        for entry in entries {
            let entry = entry?;
            let path = directory.join(entry.file_name());
            let Some(name) = path.to_str().map(|p| p.replace('\\', "/")) else {
                continue;
            };
            if safe_relative_path(Path::new(&name))
                && matches_validation_auxiliary_file(&name, auxiliary)
                && !known_configs.contains(&name)
                && !configs.contains_key(&name)
                && entry.file_type()?.is_file()
            {
                let canonical = sace_host::canonical_plain(&entry.path())?;
                if canonical.starts_with(&root) {
                    configs.insert(name, fs::read_to_string(canonical)?);
                }
            }
        }
    }
    if let Some(project) = workspace.project.filter(|p| safe_relative_path(p)) {
        let name = project.to_string_lossy().replace('\\', "/");
        if !known_configs.contains(&name) && !configs.contains_key(&name) {
            let candidate = root.join(project);
            if candidate.is_file() {
                let canonical = sace_host::canonical_plain(&candidate)?;
                if canonical.starts_with(&root) {
                    configs.insert(name, fs::read_to_string(canonical)?);
                }
            }
        }
    }
    Ok(())
}

/// Largest checkout file copied into the scratch tree (the adapter's own import limit).
pub(super) const MAX_BACKFILL_BYTES: u64 = 8 * 1024 * 1024;

struct Backfill<'a> {
    root: PathBuf,
    resolver: Resolver,
    snapshot: &'a Snapshot,
    overlay: &'a ValidationOverlay,
    projected: BTreeSet<&'a str>,
    untracked: BTreeSet<String>,
}

impl Backfill<'_> {
    fn resolve(&self, importer: &str, specifier: &str) -> Option<String> {
        let relative = matches!(specifier, "." | "..")
            || specifier.starts_with("./")
            || specifier.starts_with("../");
        let mut from = self.root.join(importer);
        if relative {
            if let Some((found, _)) =
                resolve_relative_target(importer, specifier, &self.projected, false)
            {
                return Some(found.to_owned());
            }
        } else {
            // A moved or created file's directory may not exist in the checkout.
            let directory = from.ancestors().skip(1).find(|dir| dir.is_dir())?;
            from = directory.join(from.file_name()?);
        }
        let resolved = self.resolver.resolve_file(&from, specifier).ok()?;
        let path = resolved.path().strip_prefix(&self.root).ok()?;
        let path = path.to_str()?.replace('\\', "/");
        safe_relative_path(Path::new(&path)).then_some(path)
    }

    /// Repository-relative files the imports of `importer` resolve to.
    fn imports(&self, importer: &str, text: &str) -> Vec<String> {
        crate::extract::module_requests(text)
            .iter()
            .filter_map(|specifier| self.resolve(importer, specifier))
            .collect()
    }

    /// The checkout copy of `path`, unless the overlay already decides what is at `path`.
    fn unchanged_copy(&self, path: &str) -> Option<(String, ValidationSource)> {
        let json = Path::new(path)
            .extension()
            .is_some_and(|extension| extension == "json");
        if self.overlay.sources.contains_key(path)
            || self.overlay.deleted.contains(path)
            || !(is_source(path) || json)
            || (self.untracked.contains(path) && !is_declaration_file(path))
        {
            return None;
        }
        let file = self.root.join(path);
        let metadata = fs::metadata(&file).ok()?;
        if !metadata.is_file() || metadata.len() > MAX_BACKFILL_BYTES {
            return None;
        }
        let text = fs::read_to_string(file).ok()?;
        if let Some(source_type) = crate::project::source_type(path) {
            let (_, symbols) = crate::project::build_file(path, &text, source_type);
            if symbols
                .iter()
                .any(|symbol| self.snapshot.symbols.contains_key(&symbol.symbol_id))
            {
                return None;
            }
        }
        let copy = ValidationSource {
            text,
            checkout: true,
            ..ValidationSource::default()
        };
        Some((path.to_owned(), copy))
    }

    /// Breadth-first walk of the import graph from `targets`, one parallel level at a time.
    fn reachable(
        &self,
        targets: &[&str],
    ) -> Result<(BTreeMap<String, ValidationSource>, BTreeSet<String>), String> {
        let mut found = BTreeMap::<String, ValidationSource>::new();
        let mut seen: BTreeSet<String> = targets.iter().map(|path| (*path).to_owned()).collect();
        let mut frontier: Vec<String> = seen.iter().cloned().collect();
        while !frontier.is_empty() {
            let level: Vec<(&str, &str)> = frontier
                .iter()
                .filter(|path| is_source(path))
                .filter_map(|path| {
                    let file = self.overlay.sources.get(path).or_else(|| found.get(path))?;
                    Some((path.as_str(), file.text.as_str()))
                })
                .collect();
            let imports = sace_host::parallel_try_map(&level, |&(path, text)| {
                Ok::<_, String>(self.imports(path, text))
            })?;
            let next: Vec<String> = imports
                .into_iter()
                .flatten()
                .filter(|path| seen.insert(path.clone()))
                .collect();
            let copies = sace_host::parallel_try_map(&next, |path| {
                Ok::<_, String>(self.unchanged_copy(path))
            })?;
            found.extend(copies.into_iter().flatten());
            frontier = next;
        }
        Ok((found, seen))
    }
}

/// Add to `overlay` every unchanged checkout file that `targets` reach through their imports,
/// plus ambient augmentation files (`declare module`, `declare global`, ambient `.d.ts`) in each
/// touched `tsconfig` project and their transitive imports.
///
/// The validation snapshot is a dependency closure, so modules reached through `tsconfig`
/// `paths`, package names, or ambient module augmentations are usually not in it. The in-place
/// language server reads them from the checkout; the scratch tree must too, or each such import
/// or augmented type is a false error. A checkout file whose declarations the snapshot holds
/// elsewhere was moved or deleted by the transaction and is never copied, so a stale import of
/// it still fails. Untracked non-declaration sources stay out of the tree (#137), and unchecked
/// snapshot sources pulled in only via ambient augmentations are recorded in `overlay.ambient_only`
/// so unrelated diagnostics in them never fail narrow target validation.
pub(super) fn backfill_checkout_sources(
    workspace: &ValidationWorkspace<'_>,
    snapshot: &Snapshot,
    overlay: &mut ValidationOverlay,
    targets: &[&str],
    projects: &BTreeMap<Option<String>, Vec<&str>>,
) -> io::Result<BTreeMap<Option<String>, Vec<String>>> {
    let overlay_reachable = |sources: &BTreeMap<String, ValidationSource>, seeds: &[&str]| {
        let projected: BTreeSet<&str> = sources.keys().map(String::as_str).collect();
        let mut seen: BTreeSet<String> = seeds.iter().map(|path| (*path).to_owned()).collect();
        let mut frontier: Vec<String> = seen.iter().cloned().collect();
        while !frontier.is_empty() {
            let mut next = Vec::new();
            for path in &frontier {
                let Some(file) = sources.get(path) else {
                    continue;
                };
                if !is_source(path) {
                    continue;
                }
                for specifier in crate::extract::module_requests(&file.text) {
                    let relative = matches!(specifier.as_str(), "." | "..")
                        || specifier.starts_with("./")
                        || specifier.starts_with("../");
                    if relative
                        && let Some((found, _)) =
                            resolve_relative_target(path, &specifier, &projected, false)
                        && seen.insert(found.to_owned())
                    {
                        next.push(found.to_owned());
                    }
                }
            }
            frontier = next;
        }
        seen
    };
    let canonical_root = workspace
        .repo_root
        .filter(|root| root.is_dir())
        .map(sace_host::canonical_plain)
        .transpose()?;
    let untracked: BTreeSet<String> = canonical_root
        .as_deref()
        .and_then(|root| {
            sace_host::git_ls_files(
                root,
                &["--others", "--exclude-standard"],
                sace_host::DEFAULT_GIT_TIMEOUT,
            )
        })
        .map(|listed| listed.paths.into_iter().collect())
        .unwrap_or_default();

    let target_reachable = if let Some(root) = canonical_root.as_deref() {
        let backfill = Backfill {
            resolver: module_resolver(root, workspace.project),
            root: root.to_path_buf(),
            snapshot,
            projected: overlay.sources.keys().map(String::as_str).collect(),
            overlay,
            untracked: untracked.clone(),
        };
        let (found, seen) = Backfill::reachable(&backfill, targets).map_err(io::Error::other)?;
        overlay.sources.extend(found);
        seen
    } else {
        overlay_reachable(&overlay.sources, targets)
    };

    // @sace-calls collect_project_ambient_sources
    let project_ambient = super::ambient::collect_project_ambient_sources(
        workspace, snapshot, overlay, projects, &untracked,
    )?;

    let ambient_paths: Vec<String> = project_ambient
        .values()
        .flatten()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if !ambient_paths.is_empty() {
        let seeds: Vec<&str> = ambient_paths.iter().map(String::as_str).collect();
        let ambient_reachable = if let Some(root) = canonical_root.as_deref() {
            let backfill = Backfill {
                resolver: module_resolver(root, workspace.project),
                root: root.to_path_buf(),
                snapshot,
                projected: overlay.sources.keys().map(String::as_str).collect(),
                overlay,
                untracked,
            };
            let (found, seen) = Backfill::reachable(&backfill, &seeds).map_err(io::Error::other)?;
            overlay.sources.extend(found);
            seen
        } else {
            overlay_reachable(&overlay.sources, &seeds)
        };
        for path in ambient_reachable {
            if !target_reachable.contains(&path)
                && overlay
                    .sources
                    .get(&path)
                    .is_some_and(|file| file.checked.is_none() && !file.checkout)
            {
                overlay.ambient_only.insert(path);
            }
        }
    }
    Ok(project_ambient)
}

pub(super) fn materialize_overlay(
    workspace: &ValidationWorkspace<'_>,
    root: &Path,
    overlay: &ValidationOverlay,
) -> io::Result<()> {
    for (path, text) in overlay
        .sources
        .iter()
        .map(|(path, file)| (path, &file.text))
        .chain(overlay.configs.iter())
    {
        let relative = Path::new(path);
        if !safe_relative_path(relative) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("unsafe TypeScript projection path {path:?}"),
            ));
        }
        let target = root.join(relative);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(target, text)?;
    }
    if let Some(checkout) = workspace.repo_root.filter(|path| path.is_dir()) {
        // Every ancestor of a source or a project config: package-local and hoisted
        // installs (Bun / pnpm isolated `node_modules`, #247) resolve as on disk.
        let directories: BTreeSet<&Path> = source_directories(&overlay.sources)
            .into_iter()
            .chain(
                overlay
                    .configs
                    .keys()
                    .map(Path::new)
                    .flat_map(|path| path.ancestors().skip(1)),
            )
            .collect();
        let checkout = sace_host::canonical_plain(checkout)?;
        for directory in directories {
            let dependencies = checkout.join(directory).join("node_modules");
            if dependencies.is_dir() {
                let target = root.join(directory).join("node_modules");
                let links = workspace_dependency_links(
                    &checkout,
                    root,
                    &dependencies,
                    &overlay.known_configs,
                    true,
                )?;
                link_dependency_directory(&dependencies, &target, &links)?;
            }
        }
    }
    Ok(())
}

/// Installed workspace packages must resolve against their projected manifest and
/// source. Links to external dependencies and the pnpm store retain their disk targets.
fn workspace_dependency_links(
    checkout: &Path,
    root: &Path,
    dependencies: &Path,
    known_configs: &BTreeSet<String>,
    allow_scopes: bool,
) -> io::Result<BTreeMap<PathBuf, PathBuf>> {
    let mut links = BTreeMap::new();
    for entry in fs::read_dir(dependencies)? {
        let entry = entry?;
        let path = entry.path();
        if allow_scopes && entry.file_name().to_string_lossy().starts_with('@') {
            if path.is_dir() {
                links.extend(workspace_dependency_links(
                    checkout,
                    root,
                    &path,
                    known_configs,
                    false,
                )?);
            }
            continue;
        }
        if !path.is_dir() || fs::read_link(&path).is_err() {
            continue;
        }
        let canonical = sace_host::canonical_plain(&path)?;
        let Ok(relative) = canonical.strip_prefix(checkout) else {
            continue;
        };
        let manifest = relative
            .join("package.json")
            .to_string_lossy()
            .replace('\\', "/");
        if safe_relative_path(Path::new(&manifest))
            && (root.join(&manifest).is_file() || known_configs.contains(&manifest))
        {
            links.insert(path, root.join(relative));
        }
    }
    Ok(links)
}

fn link_dependency_directory(
    source: &Path,
    target: &Path,
    workspace_links: &BTreeMap<PathBuf, PathBuf>,
) -> io::Result<()> {
    if !workspace_links
        .range(source.to_path_buf()..)
        .next()
        .is_some_and(|(path, _)| path.starts_with(source))
    {
        return sace_host::link_any(&sace_host::canonical_plain(source)?, target);
    }
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let path = entry.path();
        let destination = target.join(entry.file_name());
        if let Some(projected) = workspace_links.get(&path) {
            if projected.is_dir() {
                sace_host::link_any(projected, &destination)?;
            }
        } else if path.is_dir() {
            link_dependency_directory(&path, &destination, workspace_links)?;
        } else {
            sace_host::link_any(&path, &destination)?;
        }
    }
    Ok(())
}

pub(super) fn group_targets<'a>(
    workspace: &ValidationWorkspace<'_>,
    configs: &BTreeMap<String, String>,
    targets: &[&'a str],
) -> Result<BTreeMap<Option<String>, Vec<&'a str>>, String> {
    let explicit_project = workspace
        .project
        .map(|path| {
            if !safe_relative_path(path) {
                return Err("invalid repository-relative TypeScript project path".into());
            }
            let key = path.to_string_lossy().replace('\\', "/");
            if !configs.contains_key(&key) {
                return Err(format!(
                    "TypeScript project {key:?} is missing from validation"
                ));
            }
            Ok(key)
        })
        .transpose()?;
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for path in targets {
        let project = explicit_project.clone().or_else(|| {
            Path::new(path).ancestors().skip(1).find_map(|directory| {
                ["tsconfig.json", "jsconfig.json"]
                    .into_iter()
                    .find_map(|name| {
                        let candidate = directory.join(name).to_string_lossy().replace('\\', "/");
                        configs.contains_key(&candidate).then_some(candidate)
                    })
            })
        });
        groups.entry(project).or_default().push(*path);
    }
    Ok(groups)
}

/// Package-scope boundary for TS/JS `UnresolvedMemberCall` matching: true when `target_path`
/// has no owning `package.json`, or `caller_path` lives in the same package or a package that
/// declares a dependency on `target_path`'s package.
pub(crate) fn unresolved_member_call_scope_compatible(
    target_path: &str,
    caller_path: &str,
    read_file: &mut dyn FnMut(&str) -> Option<String>,
) -> bool {
    let find_pkg = |file_path: &str, read: &mut dyn FnMut(&str) -> Option<String>| {
        let normalized = file_path.replace('\\', "/");
        let mut dir = normalized.rsplit_once('/').map_or("", |(d, _)| d);
        loop {
            let pkg_path = if dir.is_empty() {
                "package.json".to_owned()
            } else {
                format!("{dir}/package.json")
            };
            if let Some(text) = read(&pkg_path)
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
                && let Some(obj) = val.as_object()
            {
                let name = obj
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                let mut deps = BTreeSet::new();
                for field in [
                    "dependencies",
                    "devDependencies",
                    "peerDependencies",
                    "optionalDependencies",
                ] {
                    if let Some(map) = obj.get(field).and_then(serde_json::Value::as_object) {
                        deps.extend(map.keys().cloned());
                    }
                }
                return Some((dir.to_owned(), name, deps));
            }
            if dir.is_empty() {
                return None;
            }
            dir = dir.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
    };
    let Some((target_dir, target_name, _)) = find_pkg(target_path, read_file) else {
        return true;
    };
    let Some((caller_dir, _, caller_deps)) = find_pkg(caller_path, read_file) else {
        return false;
    };
    caller_dir == target_dir
        || target_name
            .as_deref()
            .is_some_and(|name| caller_deps.contains(name))
}

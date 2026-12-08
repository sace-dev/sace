//! The workspace inclusion policy and the provenance of each ignore decision.

use super::{
    DEFAULT_GIT_TIMEOUT, Rejection, RootGitignore, WorkspaceDiscovery, git_ls_files,
    gitignore_fallback::workspace_matches, is_nested_repository, run_git,
};
use crate::ScratchDir;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read as _;
use std::path::Path;
use std::time::Duration;

const SIGNATURE: &[u8; 43] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// An exact Git ignore match.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct IgnoreMatch {
    /// The file containing the matched rule.
    pub source: String,
    /// One-based source line.
    pub line: usize,
    /// The original pattern, including a leading negation if present.
    pub pattern: String,
}

/// The workspace policy answer before a language adapter selects files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathExplanation {
    /// Whether the path passes workspace discovery.
    pub included: bool,
    /// Whether Git tracks this path.
    pub tracked: bool,
    /// Human-readable reason for inclusion or exclusion.
    pub reason: String,
    /// The exact matching ignore rule, when one determines the answer.
    pub rule: Option<IgnoreMatch>,
}

pub(super) fn vcs_metadata(name: &str) -> bool {
    [".git", ".hg", ".svn"]
        .iter()
        .any(|metadata| name.eq_ignore_ascii_case(metadata))
}

pub(super) fn check_file(path: &Path) -> Result<(), Rejection> {
    let metadata = fs::symlink_metadata(path).map_err(|err| metadata_rejection(&err))?;
    if metadata.file_type().is_symlink() {
        Err(Rejection::Symlink)
    } else if metadata.is_file() {
        Ok(())
    } else {
        Err(Rejection::NotRegularFile)
    }
}

pub(super) fn check_directory(path: &Path) -> Result<(), Rejection> {
    let metadata = fs::symlink_metadata(path).map_err(|err| metadata_rejection(&err))?;
    if metadata.file_type().is_symlink() {
        Err(Rejection::Symlink)
    } else if !metadata.is_dir() {
        Err(Rejection::NotRegularFile)
    } else if is_nested_repository(path) {
        Err(Rejection::NestedRepository)
    } else {
        Ok(())
    }
}

pub(super) fn metadata_rejection(err: &std::io::Error) -> Rejection {
    if err.kind() == std::io::ErrorKind::NotFound {
        Rejection::Missing
    } else {
        Rejection::Unreadable
    }
}

fn regular(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
}

fn directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

fn cache_tag(path: &Path) -> bool {
    let path = path.join("CACHEDIR.TAG");
    if !regular(&path) {
        return false;
    }
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut signature = [0; SIGNATURE.len()];
    let mut terminator = [0];
    file.read_exact(&mut signature).is_ok()
        && &signature == SIGNATURE
        && match file.read(&mut terminator) {
            Ok(0) => true,
            Ok(1) => matches!(terminator[0], b'\r' | b'\n'),
            _ => false,
        }
}

fn lexical_structural(relative: &str, name: &str) -> Option<&'static str> {
    match name {
        "node_modules" => Some("node_modules package directory"),
        ".pnpm-store" => Some(".pnpm-store package directory"),
        "cache" if relative == ".yarn/cache" || relative.ends_with("/.yarn/cache") => {
            Some(".yarn/cache package directory")
        }
        "__pycache__" => Some("__pycache__ runtime directory"),
        ".terraform" => Some(".terraform data directory"),
        ".terragrunt-cache" => Some(".terragrunt-cache data directory"),
        _ => None,
    }
}

pub(super) fn lexical_structural_ancestor(relative: &str) -> Option<String> {
    let mut current = relative;
    while let Some((parent, _)) = current.rsplit_once('/') {
        let name = parent.rsplit('/').next().unwrap_or(parent);
        if let Some(marker) = lexical_structural(parent, name) {
            return Some(format!("{marker} in {parent}/"));
        }
        current = parent;
    }
    None
}

/// Whether this concrete path is a structural cache or dependency directory.
pub fn is_structural_directory(path: &Path, relative: &str) -> bool {
    structural_directory(path, relative).is_some()
}

/// Classify a concrete cache, package, or runtime directory by name or its verified marker.
/// Git-tracked paths override this classification.
pub fn structural_directory(path: &Path, relative: &str) -> Option<&'static str> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if let Some(marker) = lexical_structural(relative, name) {
        return Some(marker);
    }
    let known = match name {
        "vendor" if regular(&path.join("modules.txt")) => Some("vendor/modules.txt"),
        "vendor"
            if directory(&path.join("composer"))
                && regular(&path.join("composer/installed.json")) =>
        {
            Some("vendor/composer/installed.json")
        }
        ".lake" if directory(&path.join("packages")) => Some(".lake/packages"),
        ".lake" if has_manifest(path, "lake-manifest.json") => Some("lake-manifest.json"),
        ".build" if directory(&path.join("checkouts")) => Some(".build/checkouts"),
        ".build" if has_manifest(path, "Package.resolved") => Some("Package.resolved"),
        _ => None,
    };
    known.or_else(|| {
        if regular(&path.join("pyvenv.cfg")) {
            Some("pyvenv.cfg")
        } else {
            cache_tag(path).then_some("CACHEDIR.TAG")
        }
    })
}

fn has_manifest(path: &Path, name: &str) -> bool {
    regular(&path.join(name))
        || path
            .parent()
            .is_some_and(|parent| regular(&parent.join(name)))
}

pub(super) fn structural_ancestor(
    root: &Path,
    relative: &str,
    is_dir: bool,
    cache: &mut BTreeMap<String, Option<&'static str>>,
) -> Option<String> {
    let parent = if is_dir {
        relative
    } else {
        relative.rsplit_once('/').map_or("", |(dir, _)| dir)
    };
    let mut current = Some(parent);
    while let Some(dir) = current {
        let matched = cache
            .entry(dir.to_owned())
            .or_insert_with(|| structural_directory(&root.join(dir), dir));
        if let Some(marker) = matched {
            return Some(if dir.is_empty() {
                format!("{marker} at workspace root")
            } else {
                format!("{marker} in {dir}/")
            });
        }
        current = dir
            .rsplit_once('/')
            .map(|(parent, _)| parent)
            .or_else(|| (!dir.is_empty()).then_some(""));
    }
    None
}

/// Read the repo-level rule file without following a symlink.
pub fn read_sace_ignore(root: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let path = root.join(".saceignore");
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => fs::read(path).map(Some),
        Ok(_) => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            ".saceignore must be a regular file",
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

pub(super) fn sace_ignore_matches(
    root: &Path,
    paths: &[String],
    timeout: Duration,
) -> Result<BTreeMap<String, IgnoreMatch>, String> {
    if paths.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rules = read_sace_ignore(root).map_err(|err| format!("read .saceignore: {err}"))?;
    matches_with_rules(rules.as_deref().unwrap_or_default(), paths, timeout)
}

/// Use Git's matcher in a clean scratch repo holding only the supplied rule file.
fn matches_with_rules(
    rules: &[u8],
    paths: &[String],
    timeout: Duration,
) -> Result<BTreeMap<String, IgnoreMatch>, String> {
    if rules.is_empty() || paths.is_empty() {
        return Ok(BTreeMap::new());
    }
    let Ok(scratch) = isolated_git(timeout) else {
        return Ok(native_sace_ignore_matches(rules, paths));
    };
    fs::write(scratch.path().join(".gitignore"), rules)
        .map_err(|err| format!("prepare .saceignore matcher: {err}"))?;
    let Some(mut matched) = verbose_matches(
        scratch.path(),
        &["-c", "core.excludesFile=.git/sace-ignore-empty"],
        paths,
        timeout,
    ) else {
        return Ok(native_sace_ignore_matches(rules, paths));
    };
    for rule in matched.values_mut() {
        rule.source = ".saceignore".into();
    }
    Ok(matched)
}

pub(super) fn native_sace_ignore_matches(
    rules: &[u8],
    paths: &[String],
) -> BTreeMap<String, IgnoreMatch> {
    let rules = RootGitignore::from_bytes(rules);
    paths
        .iter()
        .filter_map(|path| {
            rules
                .match_path(path, ".saceignore")
                .map(|rule| (path.clone(), rule))
        })
        .collect()
}

/// Match the repo-level .saceignore against paths even when they do not exist on disk.
pub fn sace_ignored_paths(root: &Path, paths: &[String]) -> Result<BTreeSet<String>, String> {
    let rules = read_sace_ignore(root).map_err(|err| format!("read .saceignore: {err}"))?;
    sace_ignored_paths_with_rules(rules.as_deref().unwrap_or_default(), paths)
}

/// Apply recorded .saceignore rules using the same matcher as a live workspace.
pub fn sace_ignored_paths_with_rules(
    rules: &[u8],
    paths: &[String],
) -> Result<BTreeSet<String>, String> {
    Ok(matches_with_rules(rules, paths, DEFAULT_GIT_TIMEOUT)?
        .into_iter()
        .filter_map(|(path, rule)| (!rule.pattern.starts_with('!')).then_some(path))
        .collect())
}

fn isolated_git(timeout: Duration) -> Result<ScratchDir, String> {
    let dir = ScratchDir::new("sace-ignore").map_err(|err| err.to_string())?;
    if !matches!(
        run_git(dir.path(), &["init", "-q", "--template="], None, timeout),
        Some((Some(0), _))
    ) {
        return Err("could not start isolated Git ignore matcher".into());
    }
    Ok(dir)
}

fn verbose_matches(
    root: &Path,
    prefix: &[&str],
    paths: &[String],
    timeout: Duration,
) -> Option<BTreeMap<String, IgnoreMatch>> {
    let input = paths
        .iter()
        .flat_map(|path| path.bytes().chain([0]))
        .collect();
    let mut args = prefix.to_vec();
    args.extend(["check-ignore", "-v", "-z", "--no-index", "--stdin"]);
    let (status, bytes) = run_git(root, &args, Some(input), timeout)?;
    if !matches!(status, Some(0 | 1)) {
        return None;
    }
    let bytes = bytes.strip_suffix(&[0]).unwrap_or(&bytes);
    let fields: Vec<_> = bytes.split(|byte| *byte == 0).collect();
    let mut matches = BTreeMap::new();
    for chunk in fields.chunks_exact(4) {
        let [source, line, pattern, path] = chunk else {
            continue;
        };
        let source = String::from_utf8_lossy(source).into_owned();
        let line = std::str::from_utf8(line).ok()?.parse().ok()?;
        let pattern = String::from_utf8_lossy(pattern).into_owned();
        let path = std::str::from_utf8(path).ok()?.to_owned();
        matches.insert(
            path,
            IgnoreMatch {
                source,
                line,
                pattern,
            },
        );
    }
    Some(matches)
}

/// Explain inclusion or exclusion by the workspace policy.
///
/// # Errors
/// Returns an error if the workspace's ignore rules cannot be evaluated.
pub fn explain_path(root: &Path, relative: &str) -> Result<PathExplanation, String> {
    let rel = relative.trim_start_matches("./").replace('\\', "/");
    let rel = rel.trim_end_matches('/');
    let discovery = WorkspaceDiscovery::new(root);
    if let Err(rejection) = discovery.check_path_lexically(rel) {
        return Ok(PathExplanation {
            included: false,
            tracked: false,
            reason: rejection.to_string(),
            rule: None,
        });
    }
    let is_dir = directory(&root.join(rel)) || relative.ends_with('/');
    let input = if is_dir {
        format!("{rel}/")
    } else {
        rel.to_owned()
    };
    let tracked = git_ls_files(root, &["--cached", "--", "."], DEFAULT_GIT_TIMEOUT);
    let is_tracked = tracked.as_ref().is_some_and(|listed| {
        listed.paths.contains(rel)
            || is_dir
                && listed
                    .paths
                    .range(input.clone()..)
                    .next()
                    .is_some_and(|path| path.starts_with(&input))
    });
    let reply = |included, reason: String, rule| PathExplanation {
        included,
        tracked: is_tracked,
        reason,
        rule,
    };
    let checked = if is_dir {
        discovery.check_path(&format!("{rel}/.sace-explain-entry"))
    } else {
        discovery.check_path(rel)
    };
    if let Err(rejection) = &checked
        && *rejection != Rejection::Missing
    {
        return Ok(reply(false, rejection.to_string(), None));
    }
    let paths = [input.clone()];
    let mut included_by = None;
    if !is_tracked {
        let matched = if tracked.is_some() {
            verbose_matches(root, &[], &paths, DEFAULT_GIT_TIMEOUT)
                .ok_or("Git could not evaluate the workspace ignore rules")?
        } else {
            workspace_matches(root, &paths)
        };
        if let Some(rule) = matched.get(&input) {
            if !rule.pattern.starts_with('!') {
                return Ok(reply(
                    false,
                    "excluded by Git ignore rules".into(),
                    Some(rule.clone()),
                ));
            }
            included_by = Some(rule.clone());
        }
        if let Some(marker) = structural_ancestor(root, rel, is_dir, &mut BTreeMap::new()) {
            return Ok(reply(
                false,
                Rejection::StructuralDirectory(marker).to_string(),
                None,
            ));
        }
    }
    if let Some(rule) = sace_ignore_matches(root, &paths, DEFAULT_GIT_TIMEOUT)?.remove(&input) {
        if !rule.pattern.starts_with('!') {
            return Ok(reply(false, "excluded by .saceignore".into(), Some(rule)));
        }
        included_by = Some(rule);
    }
    if !is_dir && let Err(rejection) = checked {
        return Ok(reply(false, rejection.to_string(), None));
    }
    Ok(reply(
        true,
        if is_tracked {
            "tracked by Git"
        } else {
            "included by workspace policy"
        }
        .into(),
        included_by,
    ))
}

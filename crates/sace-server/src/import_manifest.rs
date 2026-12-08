//! Coverage of the checkout used for an initial import. Counts come from the imported graph.

use sace_host::{
    DEFAULT_GIT_TIMEOUT, Rejection, SourceEncoding, SourceEncodings, WorkspaceDiscovery,
    git_ls_files, structural_directory,
};
use sace_model::Snapshot;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::Path;

const SAMPLES: usize = 8;
const TOP_DIRECTORIES: usize = 5;
const SUGGESTIONS: usize = 8;
const GENERATED_BUCKET_FILES: usize = 20;
const LARGE_MINIFIED_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanguageCount {
    pub files: usize,
    pub symbols: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryCount {
    pub path: String,
    pub files: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathsSummary {
    pub count: usize,
    pub top_directories: Vec<DirectoryCount>,
    pub sample_paths: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IgnoreSuggestion {
    pub pattern: String,
    pub tracked_files: usize,
}

/// Coverage at the initial imported Git revision or work tree. The registry retains it for status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportManifest {
    pub git_revision: Option<String>,
    pub indexed_files: usize,
    pub languages: BTreeMap<String, LanguageCount>,
    pub gitignored: PathsSummary,
    pub saceignored: PathsSummary,
    pub structural: PathsSummary,
    /// Tracked files absent from the graph, including exclusions and files no adapter indexed.
    pub skipped_tracked: PathsSummary,
    pub non_utf8_tracked_names: usize,
    pub binary_or_non_utf8_tracked: PathsSummary,
    pub over_limit_tracked: PathsSummary,
    /// Paths barred by filesystem checks, such as symlinks and unavailable files.
    #[serde(default)]
    pub filesystem_rejected_tracked: PathsSummary,
    /// Files without a graph entry or a classified exclusion, including unsupported formats.
    pub other_unindexed_tracked: PathsSummary,
    pub suggested_ignores: Vec<IgnoreSuggestion>,
    pub tracked_inventory_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discovery_error: Option<String>,
}

impl ImportManifest {
    pub(crate) fn census(
        root: &Path,
        snapshot: &Snapshot,
        git_revision: Option<&str>,
        file_limit: impl Fn(&str) -> Option<u64>,
    ) -> Self {
        let mut files_by_language = BTreeMap::<&str, BTreeSet<&str>>::new();
        let mut graph_paths = BTreeSet::new();
        for container in snapshot.containers.values() {
            files_by_language
                .entry(&container.language)
                .or_default()
                .insert(container.path_meta.as_str());
            graph_paths.insert(container.path_meta.as_str());
        }
        let mut languages: BTreeMap<_, _> = files_by_language
            .into_iter()
            .map(|(language, files)| {
                (
                    language,
                    LanguageCount {
                        files: files.len(),
                        symbols: 0,
                    },
                )
            })
            .collect();
        for (_, symbol) in snapshot.live_symbols() {
            languages
                .entry(symbol.language.as_str())
                .or_default()
                .symbols += 1;
        }

        let git_tracked = git_ls_files(root, &["--cached"], DEFAULT_GIT_TIMEOUT);
        let gitignored_inventory = git_tracked.as_ref().and_then(|_| {
            git_ls_files(
                root,
                &["--others", "--ignored", "--exclude-standard"],
                DEFAULT_GIT_TIMEOUT,
            )
        });
        let tracked = git_tracked.as_ref().map(|inventory| &inventory.paths);
        let discovered = WorkspaceDiscovery::new(root).discover();
        let rejections = discovered.as_ref().ok().map(|listing| &listing.rejected);
        let rejected = |classify: fn(&Rejection) -> bool| {
            let graph_paths = &graph_paths;
            rejections
                .into_iter()
                .flatten()
                .filter_map(move |(path, reason)| {
                    (!graph_paths.contains(path.as_str()) && classify(reason))
                        .then_some(path.as_str())
                })
        };
        // Use classified discovery rejects for non-Git folders and Git's full ignored inventory
        // otherwise. Git-ignored untracked paths are absent from the discovery candidates.
        let gitignored = gitignored_inventory.as_ref().map_or_else(
            || summarize(rejected(|r| matches!(r, Rejection::Ignored)), 0),
            |inventory| {
                summarize(
                    inventory.paths.iter().map(String::as_str),
                    inventory.non_utf8,
                )
            },
        );
        let saceignored = summarize(rejected(|r| matches!(r, Rejection::SaceIgnored(_))), 0);
        let structural = summarize(
            rejected(|r| {
                matches!(
                    r,
                    Rejection::GitMetadata | Rejection::StructuralDirectory(_)
                )
            }),
            0,
        );
        let skipped = tracked
            .into_iter()
            .flatten()
            .map(String::as_str)
            .filter(|path| !graph_paths.contains(path))
            .collect::<Vec<_>>();
        let encodings = SourceEncodings::load(root).unwrap_or_default();
        let mut binary = Vec::new();
        let mut over_limit = Vec::new();
        let mut filesystem_rejected = Vec::new();
        let mut other = Vec::new();
        for path in skipped.iter().copied() {
            if let Some(reason) = rejections.and_then(|reasons| reasons.get(path)) {
                if !matches!(
                    reason,
                    Rejection::Ignored
                        | Rejection::SaceIgnored(_)
                        | Rejection::GitMetadata
                        | Rejection::StructuralDirectory(_)
                ) {
                    filesystem_rejected.push(path);
                }
                continue;
            }
            let safe = discovered.as_ref().is_ok_and(|listing| {
                listing
                    .paths
                    .binary_search_by(|candidate| candidate.as_str().cmp(path))
                    .is_ok()
            });
            if safe
                && file_limit(path).is_some_and(|max| {
                    root.join(path)
                        .symlink_metadata()
                        .is_ok_and(|meta| meta.is_file() && meta.len() > max)
                })
            {
                over_limit.push(path);
            } else if safe && binary_or_non_utf8(root, path, encodings.for_path(path)) {
                binary.push(path);
            } else {
                other.push(path);
            }
        }
        let non_utf8_tracked_names = git_tracked.as_ref().map_or(0, |listing| listing.non_utf8);
        let suggested_ignores = suggest(
            root,
            tracked
                .into_iter()
                .flatten()
                .filter(|path| rejections.is_some_and(|reasons| !reasons.contains_key(*path))),
        );
        Self {
            git_revision: git_revision.map(str::to_owned),
            indexed_files: graph_paths.len(),
            languages: languages
                .into_iter()
                .map(|(language, count)| (language.to_owned(), count))
                .collect(),
            gitignored,
            saceignored,
            structural,
            skipped_tracked: summarize(skipped, non_utf8_tracked_names),
            non_utf8_tracked_names,
            binary_or_non_utf8_tracked: summarize(binary, 0),
            over_limit_tracked: summarize(over_limit, 0),
            filesystem_rejected_tracked: summarize(filesystem_rejected, 0),
            other_unindexed_tracked: summarize(other, 0),
            suggested_ignores,
            tracked_inventory_available: tracked.is_some(),
            discovery_error: discovered.err().or_else(|| {
                (git_tracked.is_some() && gitignored_inventory.is_none())
                    .then(|| "Git could not count ignored files".to_owned())
            }),
        }
    }
}

fn summarize<'a>(paths: impl IntoIterator<Item = &'a str>, unprintable: usize) -> PathsSummary {
    let mut summary = PathsSummary {
        count: unprintable,
        ..PathsSummary::default()
    };
    let mut by_directory = BTreeMap::<&str, usize>::new();
    for path in paths {
        summary.count += 1;
        *by_directory
            .entry(path.split_once('/').map_or(".", |(head, _)| head))
            .or_default() += 1;
        if summary.sample_paths.len() < SAMPLES {
            summary.sample_paths.push(path.to_owned());
        }
    }
    let mut directories: Vec<_> = by_directory.into_iter().collect();
    directories.sort_unstable_by(|(left, a), (right, b)| b.cmp(a).then_with(|| left.cmp(right)));
    summary.top_directories = directories
        .into_iter()
        .take(TOP_DIRECTORIES)
        .map(|(path, files)| DirectoryCount {
            path: path.to_owned(),
            files,
        })
        .collect();
    summary
}

/// Warn only when the first bytes prove this path cannot be decoded with its source encoding.
fn binary_or_non_utf8(root: &Path, path: &str, encoding: SourceEncoding) -> bool {
    let path = root.join(path);
    if !path.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
        return false;
    }
    let mut prefix = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(8192).read_to_end(&mut prefix))
        .is_ok()
        && encoding.is_opaque_prefix(&prefix)
}

/// Advisory only. Large buckets are flagged for review even if their contents are intentional.
fn suggest<'a>(root: &Path, paths: impl IntoIterator<Item = &'a String>) -> Vec<IgnoreSuggestion> {
    let mut buckets = BTreeMap::<&str, usize>::new();
    let mut structural = BTreeMap::<&str, bool>::new();
    let mut large_minified = Vec::new();
    for path in paths {
        let mut bucket = None;
        for (end, _) in path.match_indices('/') {
            let dir = &path[..end];
            let verified = *structural
                .entry(dir)
                .or_insert_with(|| structural_directory(&root.join(dir), dir).is_some());
            if verified {
                bucket = Some(dir);
                break;
            }
            let name = dir.rsplit('/').next().unwrap_or(dir);
            if matches!(
                name,
                "build" | "dist" | "vendor" | "generated" | "target" | "out"
            ) {
                bucket.get_or_insert(dir);
            }
        }
        if let Some(dir) = bucket {
            *buckets.entry(dir).or_default() += 1;
        }
        if (path.ends_with(".min.js") || path.ends_with(".min.css"))
            && root
                .join(path)
                .symlink_metadata()
                .is_ok_and(|m| m.is_file() && m.len() >= LARGE_MINIFIED_BYTES)
        {
            large_minified.push(path.as_str());
        }
    }
    let mut suggestions: Vec<_> = buckets
        .into_iter()
        .filter(|(path, count)| {
            *count >= GENERATED_BUCKET_FILES || structural.get(path) == Some(&true)
        })
        .filter_map(|(path, count)| suggest_rule(path, true, count))
        .chain(
            large_minified
                .into_iter()
                .filter_map(|path| suggest_rule(path, false, 1)),
        )
        .collect();
    suggestions.sort_unstable_by(|a, b| {
        b.tracked_files
            .cmp(&a.tracked_files)
            .then_with(|| a.pattern.cmp(&b.pattern))
    });
    suggestions.truncate(SUGGESTIONS);
    suggestions
}

fn suggest_rule(path: &str, directory: bool, tracked_files: usize) -> Option<IgnoreSuggestion> {
    if path.chars().any(char::is_control)
        || sace_host::validate_lexical_path(Path::new(path)).is_err()
    {
        return None;
    }
    let mut pattern = String::from("/");
    for ch in path.chars() {
        if matches!(ch, '\\' | '*' | '?' | '[' | ']' | ' ' | '#' | '!') {
            pattern.push('\\');
        }
        pattern.push(ch);
    }
    if directory {
        pattern.push('/');
    }
    Some(IgnoreSuggestion {
        pattern,
        tracked_files,
    })
}

/// Suggested `.saceignore` rules before the first import. Existing exclusions stay in place.
pub(crate) fn setup_suggestions(root: &Path) -> Result<Vec<IgnoreSuggestion>, String> {
    let Some(tracked) = git_ls_files(root, &["--cached"], DEFAULT_GIT_TIMEOUT) else {
        return Ok(Vec::new());
    };
    let discovered = WorkspaceDiscovery::new(root).discover()?;
    Ok(suggest(
        root,
        tracked
            .paths
            .iter()
            .filter(|path| !discovered.rejected.contains_key(*path)),
    ))
}

#[cfg(test)]
mod tests;

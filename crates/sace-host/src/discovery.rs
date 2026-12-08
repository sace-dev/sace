//! ONE workspace discovery service for every adapter (#245, #235).
//!
//! Every adapter used to paste its own ~80-line copy of the same walk: `git ls-files` /
//! `git check-ignore` filtering, a non-Git fallback walk honouring the root `.gitignore`, symlink
//! and nested-repository rejection, non-UTF-8 handling and case-insensitive alias deduplication.
//! The copies drifted (the TypeScript adapter never rejected nested `.git` checkouts, the CSS and
//! HTML walks descended into them, ...). [`WorkspaceDiscovery`] is the single implementation; an
//! adapter supplies the file types it owns. Git visibility, the repo-level `.saceignore`, and
//! structural cache detection define the common import boundary.
//!
//! - [`WorkspaceDiscovery::discover`]: every selected file under the root (Git's view of the work
//!   tree inside one, else a walk).
//! - [`WorkspaceDiscovery::check`]: the subset of explicit paths (an `import_files` request) that
//!   discovery could have listed.
//! - [`WorkspaceDiscovery::load`]: the UTF-8 contents of checked paths, with non-UTF-8 files and
//!   every rejected entry reported instead of silently dropped.

mod gitignore_fallback;
mod policy;

pub use gitignore_fallback::RootGitignore;
#[cfg(test)]
use gitignore_fallback::glob;

pub use policy::{
    IgnoreMatch, PathExplanation, explain_path, is_structural_directory, read_sace_ignore,
    sace_ignored_paths, sace_ignored_paths_with_rules, structural_directory,
};

use crate::{command, spawn_in_group_with_stdin, wait_bounded};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// How long one `git ls-files` / `git check-ignore` may run before discovery gives up on Git
/// (the process tree is killed and the non-Git fallback applies).
pub const DEFAULT_GIT_TIMEOUT: Duration = Duration::from_mins(5);

/// Why a selected entry was left out.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Rejection {
    /// Not a plain relative `/`-separated path: empty, absolute, `.` / `..` / empty segments, or a
    /// NUL, `\` or `:` (a Windows drive or alternate data stream).
    InvalidPath,
    /// A VCS metadata component (any case).
    GitMetadata,
    /// Lies under a directory the adapter never scans.
    SkippedDir,
    /// Hidden by Git's exclude rules (or, outside Git, the root `.gitignore`).
    Ignored,
    /// An explicit repo-level .saceignore rule.
    SaceIgnored(IgnoreMatch),
    /// A cache, package, or runtime directory identified by workspace policy.
    StructuralDirectory(String),
    /// A symlink on the way (the file or one of its directories). A link may point outside the
    /// root, so links are never followed.
    Symlink,
    /// Inside a nested Git repository or submodule checkout (a directory holding `.git`).
    NestedRepository,
    /// Does not exist (any more).
    Missing,
    /// Exists but is not a regular file / directory where one is required.
    NotRegularFile,
    /// Larger than the configured byte cap.
    TooLarge,
    /// The same physical file as this (lexicographically earlier) spelling on a
    /// case-insensitive filesystem.
    CaseAlias(String),
}

impl fmt::Display for Rejection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath => f.write_str("not a plain relative path"),
            Self::GitMetadata => f.write_str("VCS metadata"),
            Self::SkippedDir => f.write_str("under a skipped directory"),
            Self::Ignored => f.write_str("ignored by Git exclude rules"),
            Self::SaceIgnored(rule) => write!(f, "{}:{}: {}", rule.source, rule.line, rule.pattern),
            Self::StructuralDirectory(marker) => write!(f, "structural exclusion: {marker}"),
            Self::Symlink => f.write_str("symlink (never followed)"),
            Self::NestedRepository => f.write_str("inside a nested Git repository"),
            Self::Missing => f.write_str("missing"),
            Self::NotRegularFile => f.write_str("not a regular file"),
            Self::TooLarge => f.write_str("over the byte cap"),
            Self::CaseAlias(first) => write!(f, "case alias of {first:?}"),
        }
    }
}

/// Paths [`WorkspaceDiscovery::discover`] / [`WorkspaceDiscovery::check`] accept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    /// Accepted repo-relative `/`-separated paths, sorted and unique.
    pub paths: Vec<String>,
    /// Entries skipped because their NAME is not UTF-8 (they cannot be a container path).
    pub non_utf8_names: usize,
    /// Selected entries left out by workspace policy or for safety reasons. A rejected
    /// directory is keyed by its path plus a trailing `/`.
    pub rejected: BTreeMap<String, Rejection>,
}

/// Contents [`WorkspaceDiscovery::load`] read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Loaded {
    /// `(path, contents)` of every accepted UTF-8 file, sorted by path.
    pub files: Vec<(String, String)>,
    /// Accepted files whose contents are not UTF-8 (they cannot round-trip through a `String`
    /// body), sorted.
    pub non_utf8: Vec<String>,
    /// See [`Listing::non_utf8_names`].
    pub non_utf8_names: usize,
    /// See [`Listing::rejected`].
    pub rejected: BTreeMap<String, Rejection>,
}

impl Loaded {
    /// Warn on stderr (prefixed with `label`, e.g. the adapter name) about the entries a user
    /// would otherwise lose without a trace: non-UTF-8 names and case aliases.
    pub fn report(&self, label: &str) {
        if self.non_utf8_names > 0 {
            eprintln!(
                "{label}: warning: skipped {} non-UTF-8 paths",
                self.non_utf8_names
            );
        }
        let too_large = self
            .rejected
            .iter()
            .filter(|(_, reason)| **reason == Rejection::TooLarge);
        let large_count = too_large.clone().count();
        if large_count > 0 {
            let samples: Vec<_> = too_large.take(5).map(|(path, _)| path.as_str()).collect();
            eprintln!(
                "{label}: warning: skipped {large_count} files over the byte cap: {samples:?}"
            );
        }
        if !self.non_utf8.is_empty() {
            let samples: Vec<_> = self.non_utf8.iter().take(5).collect();
            eprintln!(
                "{label}: warning: skipped {} files with non-UTF-8 contents: {samples:?}",
                self.non_utf8.len()
            );
        }
        for (path, why) in &self.rejected {
            if let Rejection::CaseAlias(first) = why {
                eprintln!(
                    "{label}: warning: skipping case alias {path:?}; it resolves to the same file as {first:?}"
                );
            }
        }
    }
}

type PathPredicate<'a> = Box<dyn Fn(&str) -> bool + 'a>;
type DirPredicate<'a> = Box<dyn Fn(&Path, &str) -> bool + 'a>;

/// The shared discovery service (see the module docs). Build with [`WorkspaceDiscovery::new`]
/// and the builder methods; the defaults list every file, skip only `.git`, use Git, filter
/// explicit paths through Git's exclude rules and honour the root `.gitignore` outside Git.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent builder switches, each documented on its setter"
)]
pub struct WorkspaceDiscovery<'a> {
    root: PathBuf,
    select: PathPredicate<'a>,
    skip_dirs: Vec<String>,
    skip_dir_if: Option<DirPredicate<'a>>,
    skip_hidden_dirs: bool,
    git: bool,
    filter_ignored: bool,
    root_gitignore: bool,
    max_file_bytes: Option<u64>,
    git_timeout: Duration,
}

impl fmt::Debug for WorkspaceDiscovery<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkspaceDiscovery")
            .field("root", &self.root)
            .field("skip_dirs", &self.skip_dirs)
            .field("skip_dir_if", &self.skip_dir_if.is_some())
            .field("skip_hidden_dirs", &self.skip_hidden_dirs)
            .field("git", &self.git)
            .field("filter_ignored", &self.filter_ignored)
            .field("root_gitignore", &self.root_gitignore)
            .field("max_file_bytes", &self.max_file_bytes)
            .field("git_timeout", &self.git_timeout)
            .finish_non_exhaustive()
    }
}

impl<'a> WorkspaceDiscovery<'a> {
    /// Discovery under `root` with the defaults (see the type docs).
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            select: Box::new(|_| true),
            skip_dirs: Vec::new(),
            skip_dir_if: None,
            skip_hidden_dirs: false,
            git: true,
            filter_ignored: true,
            root_gitignore: true,
            max_file_bytes: None,
            git_timeout: DEFAULT_GIT_TIMEOUT,
        }
    }

    /// The files this adapter owns: `select(relative_path)`.
    pub fn select(mut self, select: impl Fn(&str) -> bool + 'a) -> Self {
        self.select = Box::new(select);
        self
    }

    /// Directories never scanned: a bare name matches at any depth, a `a/b` entry matches that
    /// trailing directory sequence (`bootstrap/cache`). `.git` is always skipped.
    pub fn skip_dirs<S: AsRef<str>>(mut self, dirs: &[S]) -> Self {
        self.skip_dirs = dirs.iter().map(|d| d.as_ref().to_string()).collect();
        self
    }

    /// Also skip a directory when `skip(absolute_path, relative_path)` holds (a check that needs
    /// to look inside it, e.g. whether a `target` directory is build output).
    pub fn skip_dir_if(mut self, skip: impl Fn(&Path, &str) -> bool + 'a) -> Self {
        self.skip_dir_if = Some(Box::new(skip));
        self
    }

    /// Skip every dot-directory (`.venv`, `.cache`, ...).
    pub fn skip_hidden_dirs(mut self, skip: bool) -> Self {
        self.skip_hidden_dirs = skip;
        self
    }

    /// Use Git (`ls-files` for [`Self::discover`], `check-ignore` for [`Self::check`]) when the
    /// root is inside a work tree.
    pub fn git(mut self, git: bool) -> Self {
        self.git = git;
        self
    }

    /// Drop explicit paths ([`Self::check`]) that Git's exclude rules hide (tracked files are
    /// never ignored) or, outside Git, that the root `.gitignore` matches.
    pub fn filter_ignored(mut self, filter: bool) -> Self {
        self.filter_ignored = filter;
        self
    }

    /// Outside a Git work tree, honour the simple patterns of the root `.gitignore`.
    pub fn root_gitignore(mut self, honour: bool) -> Self {
        self.root_gitignore = honour;
        self
    }

    /// Reject files larger than `max` bytes on [`Self::load`].
    pub fn max_file_bytes(mut self, max: u64) -> Self {
        self.max_file_bytes = Some(max);
        self
    }

    /// Bound each Git invocation (default [`DEFAULT_GIT_TIMEOUT`]).
    pub fn git_timeout(mut self, timeout: Duration) -> Self {
        self.git_timeout = timeout;
        self
    }

    /// The root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Whether the directory at repo-relative `rel` is never scanned.
    pub fn skips_dir(&self, rel: &str) -> bool {
        let name = rel.rsplit('/').next().unwrap_or(rel);
        policy::vcs_metadata(name)
            || (self.skip_hidden_dirs && name.starts_with('.'))
            || under_skip_entry(rel, &self.skip_dirs)
            || self
                .skip_dir_if
                .as_ref()
                .is_some_and(|skip| skip(&self.root.join(rel), rel))
    }

    /// Whether repo-relative file path `rel` could be imported: a plain relative path outside
    /// Git metadata and skipped directories whose directories are real (non-symlink) directories
    /// outside any nested repository and whose leaf is a regular (non-symlink) file.
    pub fn check_path(&self, rel: &str) -> Result<(), Rejection> {
        self.check_path_lexically(rel)?;
        for (end, _) in rel.match_indices('/') {
            policy::check_directory(&self.root.join(&rel[..end]))?;
        }
        policy::check_file(&self.root.join(rel))
    }

    // Enumerating a work tree checks many siblings. Share directory proofs in that pass only.
    // The actual reader still rechecks each path immediately before opening it.
    fn check_candidate(
        &self,
        rel: &str,
        directories: &mut BTreeMap<String, Result<(), Rejection>>,
    ) -> Result<(), Rejection> {
        self.check_path_lexically(rel)?;
        if let Some((parent, _)) = rel.rsplit_once('/') {
            self.check_directory(parent, directories)?;
        }
        policy::check_file(&self.root.join(rel))
    }

    fn check_directory(
        &self,
        rel: &str,
        directories: &mut BTreeMap<String, Result<(), Rejection>>,
    ) -> Result<(), Rejection> {
        if let Some(result) = directories.get(rel) {
            return result.clone();
        }
        let result = (|| {
            if let Some((parent, _)) = rel.rsplit_once('/') {
                self.check_directory(parent, directories)?;
            }
            policy::check_directory(&self.root.join(rel))
        })();
        directories.insert(rel.to_owned(), result.clone());
        result
    }

    /// The part of [`Self::check_path`] that needs no file system: a plain relative path outside
    /// Git metadata and skipped directories.
    fn check_path_lexically(&self, rel: &str) -> Result<(), Rejection> {
        if !plain_relative(rel) {
            return Err(Rejection::InvalidPath);
        }
        if rel.split('/').any(policy::vcs_metadata) {
            return Err(Rejection::GitMetadata);
        }
        if !self.skip_dirs.is_empty() || self.skip_hidden_dirs || self.skip_dir_if.is_some() {
            for (end, _) in rel.match_indices('/') {
                if self.skips_dir(&rel[..end]) {
                    return Err(Rejection::SkippedDir);
                }
            }
        }
        Ok(())
    }

    /// Every selected file under the root: inside a Git work tree, Git's view of it (tracked and
    /// untracked files minus every exclude rule); else a walk honouring the root `.gitignore`
    /// (when enabled). Skipped directories, nested repositories and symlinks are never entered.
    pub fn discover(&self) -> Result<Listing, String> {
        if !self.root.is_dir() {
            return Err(format!(
                "import root `{}` is not a directory",
                self.root.display()
            ));
        }
        if self.git
            && let Some((code, bytes)) = run_git(
                &self.root,
                &[
                    "ls-files",
                    "-z",
                    "-t",
                    "--cached",
                    "--others",
                    "--exclude-standard",
                    "--",
                    ".",
                ],
                None,
                self.git_timeout,
            )
            && code == Some(0)
        {
            return self.filter_git_listing(&bytes);
        }
        if self.git
            && matches!(
                run_git(&self.root, &["rev-parse", "--is-inside-work-tree"], None, self.git_timeout),
                Some((Some(0), output)) if output.starts_with(b"true")
            )
        {
            return Err(format!(
                "Git could not list workspace files at {}",
                self.root.display()
            ));
        }

        let mut listing = self.walk()?;
        if self.root_gitignore {
            retain_non_git_paths(&self.root, &mut listing, self.git_timeout);
        }
        self.apply_sace_ignore(&mut listing)?;
        Ok(listing)
    }

    fn filter_git_listing(&self, raw: &[u8]) -> Result<Listing, String> {
        let mut listing = Listing::default();
        let mut candidates = BTreeMap::new();
        for row in raw.split(|byte| *byte == 0).filter(|row| !row.is_empty()) {
            let Some(path) = row.get(2..) else { continue };
            let Ok(path) = std::str::from_utf8(path) else {
                listing.non_utf8_names += 1;
                continue;
            };
            if (self.select)(path) {
                let tracked = row[0] != b'?';
                candidates
                    .entry(path)
                    .and_modify(|value| *value |= tracked)
                    .or_insert(tracked);
            }
        }
        let mut structural = BTreeMap::new();
        let mut directories = BTreeMap::new();
        for (rel, tracked) in candidates {
            let reason = self
                .check_candidate(rel, &mut directories)
                .err()
                .or_else(|| {
                    if tracked {
                        None
                    } else {
                        policy::structural_ancestor(&self.root, rel, false, &mut structural)
                            .map(Rejection::StructuralDirectory)
                    }
                });
            if let Some(reason) = reason {
                record(&mut listing.rejected, rel.to_owned(), reason);
            } else {
                listing.paths.push(rel.to_owned());
            }
        }
        self.apply_sace_ignore(&mut listing)?;
        Ok(listing)
    }

    fn apply_sace_ignore(&self, listing: &mut Listing) -> Result<(), String> {
        let mut rules = policy::sace_ignore_matches(&self.root, &listing.paths, self.git_timeout)?;
        listing.paths.retain(|path| {
            if let Some(rule) = rules
                .remove(path)
                .filter(|rule| !rule.pattern.starts_with('!'))
            {
                record(
                    &mut listing.rejected,
                    path.clone(),
                    Rejection::SaceIgnored(rule),
                );
                false
            } else {
                true
            }
        });
        Ok(())
    }

    fn walk(&self) -> Result<Listing, String> {
        let mut listing = Listing::default();
        if let Some(marker) = structural_directory(&self.root, "") {
            record(
                &mut listing.rejected,
                "./".into(),
                Rejection::StructuralDirectory(marker.into()),
            );
            return Ok(listing);
        }
        let mut directories = vec![String::new()];
        let mut saw_gitignore = false;
        while !directories.is_empty() {
            let mut children = Vec::new();
            for directory in directories {
                saw_gitignore |= self.walk_directory(&directory, &mut listing, &mut children)?;
            }
            let mut pending_dirs = Listing {
                paths: children,
                ..Listing::default()
            };
            if self.root_gitignore && saw_gitignore {
                retain_non_git_paths(&self.root, &mut pending_dirs, self.git_timeout);
            }
            self.apply_sace_ignore(&mut pending_dirs)?;
            listing.rejected.extend(pending_dirs.rejected);
            directories = pending_dirs
                .paths
                .into_iter()
                .map(|dir| dir.trim_end_matches('/').to_owned())
                .collect();
        }
        listing.paths.sort();
        Ok(listing)
    }

    fn walk_directory(
        &self,
        dir: &str,
        listing: &mut Listing,
        children: &mut Vec<String>,
    ) -> Result<bool, String> {
        let abs = self.root.join(dir);
        let entries =
            std::fs::read_dir(&abs).map_err(|e| format!("cannot read `{}`: {e}", abs.display()))?;
        let mut saw_gitignore = false;
        for entry in entries {
            let entry = entry.map_err(|e| format!("cannot read `{}`: {e}", abs.display()))?;
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let Ok(name) = entry.file_name().into_string() else {
                listing.non_utf8_names += 1;
                continue;
            };
            if policy::vcs_metadata(&name) {
                continue;
            }
            saw_gitignore |= name == ".gitignore" && kind.is_file();
            let rel = if dir.is_empty() {
                name
            } else {
                format!("{dir}/{name}")
            };
            if kind.is_dir() {
                if self.skips_dir(&rel) {
                    continue;
                }
                if let Some(marker) = structural_directory(&entry.path(), &rel) {
                    record(
                        &mut listing.rejected,
                        format!("{rel}/"),
                        Rejection::StructuralDirectory(marker.into()),
                    );
                } else if is_nested_repository(&entry.path()) {
                    record(
                        &mut listing.rejected,
                        format!("{rel}/"),
                        Rejection::NestedRepository,
                    );
                } else if plain_relative(&rel) {
                    children.push(format!("{rel}/"));
                }
            } else if (self.select)(&rel) {
                if kind.is_symlink() {
                    record(&mut listing.rejected, rel, Rejection::Symlink);
                } else if !plain_relative(&rel) {
                    record(&mut listing.rejected, rel, Rejection::InvalidPath);
                } else if kind.is_file() {
                    listing.paths.push(rel);
                }
            }
        }
        Ok(saw_gitignore)
    }

    /// The explicit `paths` (normalised: `./` prefix dropped, `\` read as `/`) that
    /// [`Self::discover`] could list: selected, passing [`Self::check_path`] and, when
    /// [`Self::filter_ignored`] is on, not hidden by Git's exclude rules (outside Git: the root
    /// `.gitignore`, when enabled).
    pub fn check(&self, paths: &[String]) -> Listing {
        match self.try_check(paths) {
            Ok(listing) => listing,
            Err(error) => {
                eprintln!("sace discovery: {error}");
                Listing::default()
            }
        }
    }

    /// Check explicit paths and propagate policy evaluation errors.
    ///
    /// # Errors
    /// Returns any error reading or evaluating .saceignore.
    pub fn try_check(&self, paths: &[String]) -> Result<Listing, String> {
        let mut listing = Listing::default();
        let mut directories = BTreeMap::new();
        for rel in normalized(paths).filter(|rel| (self.select)(rel)) {
            match self.check_candidate(&rel, &mut directories) {
                Ok(()) => listing.paths.push(rel),
                Err(why) => record(&mut listing.rejected, rel, why),
            }
        }
        if self.filter_ignored && !listing.paths.is_empty() {
            let git = if self.git {
                git_check_ignore(&self.root, &listing.paths, self.git_timeout)
            } else {
                None
            };
            if let Some(ignored) = git {
                listing.paths.retain(|path| {
                    if ignored.contains(path) {
                        record(&mut listing.rejected, path.clone(), Rejection::Ignored);
                        false
                    } else {
                        true
                    }
                });
            } else if self.root_gitignore {
                retain_non_git_paths(&self.root, &mut listing, self.git_timeout);
            }
        }
        let mut structural = BTreeMap::new();
        let mut tracked = None;
        listing.paths.retain(|path| {
            let Some(marker) =
                policy::structural_ancestor(&self.root, path, false, &mut structural)
            else {
                return true;
            };
            let tracked = tracked.get_or_insert_with(|| {
                if self.git {
                    git_ls_files(&self.root, &["--cached", "--", "."], self.git_timeout)
                        .map(|listing| listing.paths)
                        .unwrap_or_default()
                } else {
                    BTreeSet::new()
                }
            });
            if tracked.contains(path) {
                return true;
            }
            record(
                &mut listing.rejected,
                path.clone(),
                Rejection::StructuralDirectory(marker),
            );
            false
        });
        self.apply_sace_ignore(&mut listing)?;
        Ok(listing)
    }

    /// Read the selected `paths` (normalised as in [`Self::check`]; each re-checked with
    /// [`Self::check_path`], so a link swapped in after discovery is still refused). Files over
    /// the byte cap and case aliases of an earlier spelling are rejected; files whose bytes are
    /// not UTF-8 are reported in [`Loaded::non_utf8`]. Only a read failure of an accepted
    /// regular file is an error.
    pub fn load(&self, paths: &[String]) -> Result<Loaded, String> {
        self.load_files(paths)
    }

    fn load_checked(&self, paths: &[String]) -> Result<Loaded, String> {
        let mut loaded = Loaded::default();
        let mut spellings: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for rel in normalized(paths).filter(|rel| (self.select)(rel)) {
            if let Err(why) = self.check_path(&rel) {
                record(&mut loaded.rejected, rel, why);
                continue;
            }
            let abs = self.root.join(&rel);
            if let Some(max) = self.max_file_bytes
                && std::fs::symlink_metadata(&abs).is_ok_and(|meta| meta.len() > max)
            {
                record(&mut loaded.rejected, rel, Rejection::TooLarge);
                continue;
            }
            let seen = spellings.entry(rel.to_ascii_lowercase()).or_default();
            if let Some(first) = seen
                .iter()
                .find(|first| same_physical_file(&self.root.join(first), &abs))
            {
                let first = first.clone();
                record(&mut loaded.rejected, rel, Rejection::CaseAlias(first));
                continue;
            }
            seen.push(rel.clone());
            let bytes = read_capped(&abs, self.max_file_bytes)
                .map_err(|e| format!("cannot read `{rel}`: {e}"))?;
            let Some(bytes) = bytes else {
                record(&mut loaded.rejected, rel, Rejection::TooLarge);
                continue;
            };
            match String::from_utf8(bytes) {
                Ok(text) => loaded.files.push((rel, text)),
                Err(_) => loaded.non_utf8.push(rel),
            }
        }
        Ok(loaded)
    }

    /// [`Self::discover`] then [`Self::load`] (an `import_repo`).
    pub fn load_repo(&self) -> Result<Loaded, String> {
        let listing = self.discover()?;
        let mut loaded = self.load_checked(&listing.paths)?;
        merge(&mut loaded, listing);
        Ok(loaded)
    }

    /// [`Self::check`] then [`Self::load`] (an `import_files`).
    pub fn load_files(&self, paths: &[String]) -> Result<Loaded, String> {
        let listing = self.try_check(paths)?;
        let mut loaded = self.load_checked(&listing.paths)?;
        merge(&mut loaded, listing);
        Ok(loaded)
    }
}

impl WorkspaceDiscovery<'_> {
    /// Exactly what [`Self::load_files`] returns for `[path]` under a fresh root (outside any
    /// Git work tree) holding only that file with `content`: an `import_files` of a file that
    /// lives in memory, with no file-system access. The root is never read (directory
    /// predicates see paths under it, which hold nothing but this file).
    pub fn load_in_memory(&self, path: &str, content: &str) -> Loaded {
        let mut loaded = Loaded::default();
        for rel in normalized(std::slice::from_ref(&path.to_string())) {
            if !(self.select)(&rel) {
                continue;
            }
            if let Err(why) = self.check_path_lexically(&rel) {
                record(&mut loaded.rejected, rel, why);
                continue;
            }
            // `check`: outside Git, the root `.gitignore` is the only exclude source, and it
            // exists only when it is the file itself.
            if self.filter_ignored
                && self.root_gitignore
                && rel == ".gitignore"
                && RootGitignore::parse(content).ignores_path(&rel)
            {
                record(&mut loaded.rejected, rel, Rejection::Ignored);
                continue;
            }
            if let Some(marker) = policy::lexical_structural_ancestor(&rel) {
                record(
                    &mut loaded.rejected,
                    rel,
                    Rejection::StructuralDirectory(marker),
                );
                continue;
            }
            let len = u64::try_from(content.len()).unwrap_or(u64::MAX);
            if self.max_file_bytes.is_some_and(|max| len > max) {
                record(&mut loaded.rejected, rel, Rejection::TooLarge);
                continue;
            }
            loaded.files.push((rel, content.to_string()));
        }
        loaded
    }
}

fn retain_non_git_paths(root: &Path, listing: &mut Listing, timeout: Duration) {
    if listing.paths.is_empty() {
        return;
    }
    let matched = policy::non_git_matches(root, &listing.paths, timeout);
    let fallback = matched.is_none().then(|| RootGitignore::load(root));
    listing.paths.retain(|path| {
        let ignored = matched.as_ref().map_or_else(
            || {
                fallback
                    .as_ref()
                    .is_some_and(|rules| rules.ignores_path(path))
            },
            |rules| {
                rules
                    .get(path)
                    .is_some_and(|rule| !rule.pattern.starts_with('!'))
            },
        );
        if ignored {
            record(&mut listing.rejected, path.clone(), Rejection::Ignored);
        }
        !ignored
    });
}

fn merge(loaded: &mut Loaded, listing: Listing) {
    loaded.non_utf8_names += listing.non_utf8_names;
    for (path, why) in listing.rejected {
        loaded.rejected.entry(path).or_insert(why);
    }
}

fn record(rejected: &mut BTreeMap<String, Rejection>, rel: String, why: Rejection) {
    if !matches!(why, Rejection::SkippedDir) {
        rejected.insert(rel, why);
    }
}

fn normalized(paths: &[String]) -> impl Iterator<Item = String> {
    paths
        .iter()
        .map(|p| p.trim_start_matches("./").replace('\\', "/"))
        .collect::<BTreeSet<_>>()
        .into_iter()
}

/// Whether `rel` is a plain relative `/`-separated path (see [`Rejection::InvalidPath`]).
fn plain_relative(rel: &str) -> bool {
    !rel.is_empty()
        && !rel.contains(['\0', '\\', ':'])
        && !rel.starts_with('/')
        && rel.split('/').all(|s| !matches!(s, "" | "." | ".."))
}

/// Whether directory `rel` (or the trailing directories it ends with) is one of `entries`.
fn under_skip_entry(rel: &str, entries: &[String]) -> bool {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    entries.iter().any(|entry| {
        if entry.contains('/') {
            rel == entry
                || rel
                    .strip_suffix(entry.as_str())
                    .is_some_and(|head| head.ends_with('/'))
        } else {
            name == entry
        }
    })
}

/// Whether any directory of repo-relative path `rel` is one of the `skip_dirs` (see
/// [`WorkspaceDiscovery::skip_dirs`]); `..` counts as skipped.
pub fn under_skipped_dir<S: AsRef<str>>(rel: &str, skip_dirs: &[S]) -> bool {
    let entries: Vec<String> = skip_dirs.iter().map(|d| d.as_ref().to_string()).collect();
    let mut prefix = String::new();
    let mut segments = rel.split('/').peekable();
    while let Some(segment) = segments.next() {
        if segments.peek().is_none() {
            break;
        }
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(segment);
        if segment == ".." || under_skip_entry(&prefix, &entries) {
            return true;
        }
    }
    false
}

/// A directory holding `.git` (a directory, or a gitlink file of a submodule / worktree).
fn is_nested_repository(dir: &Path) -> bool {
    std::fs::symlink_metadata(dir.join(".git")).is_ok()
}

/// `path`'s bytes, or `None` when it holds more than `max` bytes.
fn read_capped(path: &Path, max: Option<u64>) -> std::io::Result<Option<Vec<u8>>> {
    let file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(max.map_or(u64::MAX, |max| max.saturating_add(1)))
        .read_to_end(&mut bytes)?;
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    Ok(max.is_none_or(|max| len <= max).then_some(bytes))
}

fn same_physical_file(left: &Path, right: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        let (Ok(left), Ok(right)) = (
            std::fs::symlink_metadata(left),
            std::fs::symlink_metadata(right),
        ) else {
            return false;
        };
        (left.dev(), left.ino()) == (right.dev(), right.ino())
    }
    #[cfg(not(unix))]
    {
        let (Ok(left), Ok(right)) = (crate::canonical_plain(left), crate::canonical_plain(right))
        else {
            return false;
        };
        left == right
    }
}

/// `git ls-files -z <args>` output under a root.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitListing {
    /// The UTF-8 paths, relative to the root, sorted and unique.
    pub paths: BTreeSet<String>,
    /// How many listed names were not UTF-8 (left out of [`Self::paths`]).
    pub non_utf8: usize,
}

impl GitListing {
    /// Partition the NUL-separated `raw` output of `git ls-files -z`.
    pub fn parse(raw: &[u8]) -> Self {
        let mut listing = Self::default();
        for name in raw.split(|b| *b == 0).filter(|name| !name.is_empty()) {
            match std::str::from_utf8(name) {
                Ok(path) => {
                    listing.paths.insert(path.to_owned());
                }
                Err(_) => listing.non_utf8 += 1,
            }
        }
        listing
    }
}

/// `git -C root ls-files -z <args>` within `timeout`; `None` outside a work tree, when Git is
/// missing or fails, or on timeout.
pub fn git_ls_files(root: &Path, args: &[&str], timeout: Duration) -> Option<GitListing> {
    let mut all = vec!["ls-files", "-z"];
    all.extend_from_slice(args);
    let (code, stdout) = run_git(root, &all, None, timeout)?;
    (code == Some(0)).then(|| GitListing::parse(&stdout))
}

/// The `paths` Git's exclude rules hide (nested `.gitignore` files with `!` negations,
/// `.git/info/exclude`, `core.excludesFile`), exactly as `git ls-files --exclude-standard` omits
/// them; tracked files are never ignored. `None` outside a usable work tree.
pub fn git_check_ignore(
    root: &Path,
    paths: &[String],
    timeout: Duration,
) -> Option<BTreeSet<String>> {
    if paths.is_empty() {
        return Some(BTreeSet::new());
    }
    let input: Vec<u8> = paths.iter().flat_map(|p| p.bytes().chain([0])).collect();
    let (code, stdout) = run_git(
        root,
        &["check-ignore", "-z", "--no-index", "--stdin"],
        Some(input),
        timeout,
    )?;
    // Check patterns for the batch, then consult the index only for matches. Asking Git
    // for both together pays index pathspec matching for every candidate in a large import.
    if !matches!(code, Some(0 | 1)) {
        return None;
    }
    let mut ignored = GitListing::parse(&stdout).paths;
    if !ignored.is_empty() {
        let tracked = git_ls_files(root, &["--cached", "--", "."], timeout)?;
        ignored.retain(|path| !tracked.paths.contains(path));
    }
    Some(ignored)
}

/// Run `git -C root <args>` (stdin fed from `input` on another thread so a large answer cannot
/// fill the pipe and deadlock, stdout drained on another thread) within `timeout`: its exit code
/// and stdout, or `None` when it cannot start, the input cannot be written, or it times out (its
/// whole process tree is killed).
fn run_git(
    root: &Path,
    args: &[&str],
    input: Option<Vec<u8>>,
    timeout: Duration,
) -> Option<(Option<i32>, Vec<u8>)> {
    let mut git = command("git");
    git.arg("-C")
        .arg(root)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_PREFIX",
    ] {
        git.env_remove(key);
    }
    let stdin = if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    let mut child = spawn_in_group_with_stdin(&mut git, stdin).ok()?;
    let writer = input.and_then(|bytes| {
        child
            .stdin
            .take()
            .map(|mut stdin| std::thread::spawn(move || stdin.write_all(&bytes)))
    });
    let reader = child.stdout.take().map(|mut stdout| {
        std::thread::spawn(move || {
            let mut out = Vec::new();
            stdout.read_to_end(&mut out).map(|_| out)
        })
    });
    let exit = wait_bounded(&mut child, timeout).ok()?;
    let stdout = reader?.join().ok()?.ok()?;
    if let Some(writer) = writer {
        writer.join().ok()?.ok()?;
    }
    (!exit.timed_out).then_some((exit.status.code(), stdout))
}

#[cfg(test)]
mod tests;

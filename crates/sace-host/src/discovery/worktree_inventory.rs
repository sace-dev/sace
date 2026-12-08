//! A dirty Git worktree's inventory uses Git for path visibility and the filesystem for bytes.

use super::{
    FilesystemEntry, FilesystemInventory, FilesystemKind, Listing, Rejection, WorkspaceDiscovery,
    is_nested_repository, policy, record, run_git, same_physical_file,
};
use crate::source_aliases;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::Path;
use std::time::Duration;

pub(super) const VISIBLE_WORKTREE_ARGS: &[&str] = &[
    "ls-files",
    "-z",
    "-t",
    "--stage",
    "--cached",
    "--others",
    "--exclude-standard",
    "--",
    ".",
];

const IGNORED_WORKTREE_ARGS: &[&str] = &[
    "ls-files",
    "-z",
    "--others",
    "--ignored",
    "--exclude-standard",
    "--directory",
    "--",
    ".",
];

const STAGED_PATH_ARGS: &[&str] = &["ls-files", "-tz", "--stage", "--cached", "--"];
const STAGED_PATHSPEC: &str = ":(literal,icase)";

// This budget is below Windows' 32,767-unit process command-line limit, including quotes.
const PATH_ARG_BATCH_BYTES: usize = 16 * 1024;
const MAX_LINK_PLACEHOLDER_BYTES: u64 = 64 * 1024;

pub(super) fn visible_rows(raw: &[u8]) -> impl Iterator<Item = (&[u8], Visibility)> {
    raw.split(|byte| *byte == 0).filter_map(|row| match row {
        [b'?', b' ', path @ ..] if !path.is_empty() => Some((path, Visibility::Untracked)),
        [_, b' ', staged @ ..] => {
            let split = staged.iter().position(|byte| *byte == b'\t')?;
            let metadata = staged.get(..split)?;
            let path = staged.get((split + 1)..)?;
            // Only the merged index entry has a definitive worktree mode.
            let mode = if metadata.starts_with(b"120000 ") && metadata.ends_with(b" 0") {
                Visibility::TrackedSymlink
            } else {
                Visibility::Tracked
            };
            (!path.is_empty()).then_some((path, mode))
        }
        _ => None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Visibility {
    Ignored,
    Untracked,
    Tracked,
    TrackedSymlink,
}

impl Visibility {
    pub(super) fn tracked(self) -> bool {
        matches!(self, Self::Tracked | Self::TrackedSymlink)
    }
}

pub(super) fn checkout_links_are_files(root: &Path, timeout: Duration) -> bool {
    matches!(
        run_git(root, &["config", "--get", "--bool", "core.symlinks"], None, timeout),
        Some((Some(0), output)) if output.starts_with(b"false")
    )
}

pub(super) fn exclude_aliases(listing: &mut Listing, is_alias: impl Fn(&str) -> bool) {
    listing.paths.retain(|path| {
        if is_alias(path) {
            record(&mut listing.rejected, path.clone(), Rejection::Symlink);
            false
        } else {
            true
        }
    });
}

impl WorkspaceDiscovery<'_> {
    /// Capture the current worktree using Git's tracked and untracked path policy. Ignored
    /// directories that Git prunes are represented once at their boundary. Paths and source
    /// bytes are observed on disk, so the result is independent of the Git commit currently
    /// checked out and can include edits that are not yet committed.
    ///
    /// # Errors
    /// Git could not list the worktree or project-specific ignore rules were unreadable.
    pub fn git_worktree_inventory(&self) -> Result<FilesystemInventory, String> {
        let visible = self.git_paths(VISIBLE_WORKTREE_ARGS)?;
        let ignored = self.git_paths(IGNORED_WORKTREE_ARGS)?;
        let candidates = worktree_candidates(&visible, &ignored);
        let placeholders = candidates
            .values()
            .any(|mode| *mode == Visibility::TrackedSymlink)
            && checkout_links_are_files(&self.root, self.git_timeout);
        let paths: Vec<_> = candidates
            .keys()
            .filter_map(|path| std::str::from_utf8(path).ok())
            .filter(|path| {
                self.check_path_lexically(path.trim_end_matches('/'))
                    .is_ok()
            })
            .filter(|path| (self.select)(path.trim_end_matches('/')))
            .map(ToOwned::to_owned)
            .collect();
        let mut ignore = policy::sace_ignore_matches(&self.root, &paths, self.git_timeout)?;
        let mut inventory = FilesystemInventory::default();
        let mut directories = BTreeMap::new();
        let mut structural = BTreeMap::new();
        for (path, visibility) in candidates {
            let Ok(path) = std::str::from_utf8(path) else {
                let raw = path.strip_suffix(b"/").unwrap_or(path);
                inventory.non_utf8.insert(
                    raw.to_vec(),
                    FilesystemEntry::unavailable(Rejection::InvalidPath),
                );
                continue;
            };
            let dir = path.ends_with('/');
            let relative = path.trim_end_matches('/');
            if !(self.select)(relative) {
                continue;
            }
            let reason = ignore
                .remove(path)
                .filter(|rule| !rule.pattern.starts_with('!'))
                .map(Rejection::SaceIgnored)
                .or_else(|| (visibility == Visibility::Ignored).then_some(Rejection::Ignored));
            let mut entry = self.observe_entry(relative, reason, &mut directories);
            if placeholders
                && visibility == Visibility::TrackedSymlink
                && matches!(entry.kind, FilesystemKind::File { .. })
            {
                self.read_placeholder(relative, &mut entry);
            }
            if entry.rejection.is_none() {
                let is_dir = matches!(entry.kind, FilesystemKind::Directory);
                if is_dir && is_nested_repository(&self.root.join(relative)) {
                    entry.rejection = Some(Rejection::NestedRepository);
                } else if visibility == Visibility::Untracked {
                    entry.rejection = policy::structural_ancestor(
                        &self.root,
                        relative,
                        is_dir || dir,
                        &mut structural,
                    )
                    .map(Rejection::StructuralDirectory);
                }
            }
            inventory.entries.insert(relative.to_owned(), entry);
        }
        for (path, result) in directories {
            if result.is_ok() {
                inventory
                    .entries
                    .entry(path)
                    .or_insert_with(|| FilesystemEntry::directory(None));
            }
        }
        inventory.non_utf8_names = inventory.non_utf8.len();
        Ok(inventory)
    }

    pub(super) fn reject_checkout_aliases(&self, listing: &mut Listing) -> Result<(), String> {
        if listing.paths.is_empty() {
            return Ok(());
        }
        if let Some(aliases) = source_aliases() {
            exclude_aliases(listing, |path| {
                aliases.target(path).is_some()
                    || aliases
                        .paths()
                        .any(|tracked| self.is_checkout_spelling(path, tracked))
            });
        } else if self.git
            && checkout_links_are_files(&self.root, self.git_timeout)
            && matches!(
                run_git(&self.root, &["rev-parse", "--is-inside-work-tree"], None, self.git_timeout),
                Some((Some(0), output)) if output.starts_with(b"true")
            )
        {
            let staged = self.staged_symlink_paths(&listing.paths)?;
            exclude_aliases(listing, |path| {
                staged.contains(path)
                    || staged
                        .iter()
                        .any(|tracked| self.is_checkout_spelling(path, tracked))
            });
        }
        Ok(())
    }

    fn staged_symlink_paths(&self, paths: &[String]) -> Result<BTreeSet<String>, String> {
        let mut symlinks = BTreeSet::new();
        let mut args = Vec::new();
        let mut bytes = 0_usize;
        for path in paths {
            let cost = path.len().saturating_add(STAGED_PATHSPEC.len() + 3);
            if bytes.saturating_add(cost) > PATH_ARG_BATCH_BYTES && bytes != 0 {
                self.collect_staged_symlinks(&args, &mut symlinks)?;
                args.clear();
                bytes = 0;
            }
            args.push(format!("{STAGED_PATHSPEC}{path}"));
            bytes = bytes.saturating_add(cost);
        }
        if bytes != 0 {
            self.collect_staged_symlinks(&args, &mut symlinks)?;
        }
        Ok(symlinks)
    }

    fn collect_staged_symlinks(
        &self,
        pathspecs: &[String],
        symlinks: &mut BTreeSet<String>,
    ) -> Result<(), String> {
        let mut args = STAGED_PATH_ARGS.to_vec();
        args.extend(pathspecs.iter().map(String::as_str));
        let raw = self.git_paths(&args)?;
        symlinks.extend(visible_rows(&raw).filter_map(|(path, visibility)| {
            (visibility == Visibility::TrackedSymlink)
                .then(|| std::str::from_utf8(path).ok().map(ToOwned::to_owned))
                .flatten()
        }));
        Ok(())
    }

    fn is_checkout_spelling(&self, path: &str, tracked: &str) -> bool {
        path.eq_ignore_ascii_case(tracked)
            && same_physical_file(&self.root.join(path), &self.root.join(tracked))
    }

    fn read_placeholder(&self, relative: &str, entry: &mut FilesystemEntry) {
        let mut target = Vec::new();
        if entry.rejection.is_none() {
            if entry
                .size
                .is_some_and(|size| size > MAX_LINK_PLACEHOLDER_BYTES)
            {
                entry.rejection = Some(Rejection::TooLarge);
            } else if self
                .read_placeholder_target(relative, entry, &mut target)
                .is_err()
            {
                entry.rejection = Some(Rejection::Unreadable);
                target.clear();
            }
        }
        entry.set_link_target(target);
    }

    fn read_placeholder_target(
        &self,
        relative: &str,
        entry: &FilesystemEntry,
        target: &mut Vec<u8>,
    ) -> Result<(), String> {
        let mut source = self
            .open_inventory_file(relative, entry)
            .map_err(|err| err.to_string())?;
        source.read_to_end(target).map_err(|err| err.to_string())?;
        source.verify_unchanged()
    }

    fn git_paths(&self, args: &[&str]) -> Result<Vec<u8>, String> {
        match run_git(&self.root, args, None, self.git_timeout) {
            Some((Some(0), output)) => Ok(output),
            _ => Err(format!(
                "Git could not list workspace files at {}",
                self.root.display()
            )),
        }
    }
}

fn worktree_candidates<'a>(visible: &'a [u8], ignored: &'a [u8]) -> BTreeMap<&'a [u8], Visibility> {
    let mut paths = BTreeMap::new();
    for (path, mode) in visible_rows(visible) {
        let visibility = paths.entry(path).or_insert(mode);
        *visibility = (*visibility).max(mode);
    }
    for path in ignored
        .split(|byte| *byte == 0)
        .filter(|path| !path.is_empty())
    {
        paths.entry(path).or_insert(Visibility::Ignored);
    }
    paths
}

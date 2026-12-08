//! Resolve links using the paths and modes of the selected source snapshot.

use super::{plain_relative, policy};
use std::borrow::Cow;
use std::path::Path;

/// The object at an exact path in a pinned inventory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotPath<'a> {
    /// A regular file.
    File,
    /// A directory.
    Directory,
    /// Original symlink target bytes.
    Symlink(&'a [u8]),
}

/// The observable outcome of resolving a path within a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathResolution {
    /// The canonical file path.
    File(String),
    /// The canonical directory path, empty for the snapshot root.
    Directory(String),
    /// The first absent path that prevented traversal.
    Missing(String),
    /// A file used as a directory.
    NotDirectory(String),
    /// A symlink encountered during its own expansion.
    Cycle(String),
    /// The requested path or target was absolute or left the snapshot boundary.
    External,
    /// A path or link target that cannot be represented as a portable path.
    InvalidTarget,
    /// The inventory exceeded the maximum safe number of link expansions.
    ExpansionLimit,
}

/// Resolve a path over a pinned inventory. Lookups must recognize real directory prefixes and
/// return their mode without following links. A Git inventory uses forward-slash target paths
/// on every host. The root is considered a directory even when no explicit entry exists for it.
pub fn resolve_snapshot_path<'a>(
    path: &'a str,
    mut lookup: impl FnMut(&str) -> Option<SnapshotPath<'a>>,
) -> PathResolution {
    resolve_path(path, false, |path| lookup(path).map(Entry::from))
}

/// The filesystem form of [`resolve_snapshot_path`]. Windows reparse-point targets may contain
/// backslash separators. The original target bytes are left intact.
pub fn resolve_filesystem_path<'a>(
    path: &'a str,
    mut lookup: impl FnMut(&str) -> Option<SnapshotPath<'a>>,
) -> PathResolution {
    resolve_path(path, cfg!(windows), |path| lookup(path).map(Entry::from))
}

/// Check a workspace-relative file or directory using the host's path spelling rules. A link
/// pointing outside the root is rejected before accessing its target.
#[must_use]
pub fn workspace_path_exists(root: &Path, path: &str) -> bool {
    if path.is_empty() {
        return root.is_dir();
    }
    matches!(
        resolve_path(path, cfg!(windows), |component| {
            let absolute = root.join(component);
            let metadata = absolute.symlink_metadata().ok()?;
            if metadata.is_symlink() {
                let target = std::fs::read_link(absolute).ok()?.into_os_string();
                Some(
                    target
                        .into_string()
                        .map_or(Entry::InvalidLink, |target| Entry::Link(Cow::Owned(target))),
                )
            } else if metadata.is_dir() {
                Some(Entry::Directory)
            } else {
                metadata.is_file().then_some(Entry::File)
            }
        }),
        PathResolution::File(_) | PathResolution::Directory(_)
    )
}

enum Entry<'a> {
    File,
    Directory,
    Link(Cow<'a, str>),
    InvalidLink,
}

impl<'a> From<SnapshotPath<'a>> for Entry<'a> {
    fn from(value: SnapshotPath<'a>) -> Self {
        match value {
            SnapshotPath::File => Self::File,
            SnapshotPath::Directory => Self::Directory,
            SnapshotPath::Symlink(bytes) => std::str::from_utf8(bytes)
                .map_or(Self::InvalidLink, |target| {
                    Self::Link(Cow::Borrowed(target))
                }),
        }
    }
}

const MAX_LINK_EXPANSIONS: usize = 64;

struct LinkFrame<'a> {
    path: Cow<'a, str>,
    offset: usize,
    separator: fn(char) -> bool,
    directory_end: bool,
    link: Option<String>,
}

impl<'a> LinkFrame<'a> {
    fn new(path: Cow<'a, str>, backslash: bool, link: Option<String>) -> Self {
        let separator: fn(char) -> bool = if backslash {
            |ch| matches!(ch, '/' | '\\')
        } else {
            |ch| ch == '/'
        };
        let offset = path.len() - path.trim_start_matches(separator).len();
        let directory_end = path.ends_with(separator);
        Self {
            path,
            offset,
            separator,
            directory_end,
            link,
        }
    }

    fn take_component(&mut self) -> Option<&str> {
        let remaining = &self.path[self.offset..];
        if remaining.is_empty() {
            return std::mem::take(&mut self.directory_end).then_some(".");
        }
        let (component, rest) = remaining
            .split_once(self.separator)
            .unwrap_or((remaining, ""));
        self.offset = self.path.len() - rest.trim_start_matches(self.separator).len();
        Some(component)
    }

    fn has_component(&self) -> bool {
        self.offset < self.path.len() || self.directory_end
    }
}

fn resolve_path<'a>(
    path: &'a str,
    windows_target: bool,
    mut lookup: impl FnMut(&str) -> Option<Entry<'a>>,
) -> PathResolution {
    let relative = path.strip_suffix('/').unwrap_or(path);
    if is_external(path) {
        return PathResolution::External;
    }
    if !plain_relative(relative) {
        return PathResolution::InvalidTarget;
    }
    let mut pending = vec![LinkFrame::new(Cow::Borrowed(path), false, None)];
    let mut current = String::new();
    let mut expansions = 0;
    while let Some(frame) = pending.last_mut() {
        let Some(component) = frame.take_component() else {
            pending.pop();
            continue;
        };
        match component {
            "." => continue,
            ".." if current.is_empty() => return PathResolution::External,
            ".." => {
                current.truncate(parent_len(&current));
                continue;
            }
            invalid if policy::vcs_metadata(invalid) => return PathResolution::InvalidTarget,
            _ => {}
        }
        let parent = current.len();
        if parent != 0 {
            current.push('/');
        }
        current.push_str(component);
        match lookup(&current) {
            Some(Entry::Directory) => {}
            None => return PathResolution::Missing(current),
            Some(Entry::File) => {
                return if pending.iter().any(LinkFrame::has_component) {
                    PathResolution::NotDirectory(current)
                } else {
                    PathResolution::File(current)
                };
            }
            Some(Entry::InvalidLink) => return PathResolution::InvalidTarget,
            Some(Entry::Link(target)) => {
                if is_external(&target) {
                    return PathResolution::External;
                }
                if target.is_empty()
                    || target.contains(['\0', ':'])
                    || !windows_target && target.contains('\\')
                {
                    return PathResolution::InvalidTarget;
                }
                if pending
                    .iter()
                    .any(|frame| frame.link.as_ref() == Some(&current))
                {
                    return PathResolution::Cycle(current);
                }
                if expansions == MAX_LINK_EXPANSIONS {
                    return PathResolution::ExpansionLimit;
                }
                expansions += 1;
                pending.push(LinkFrame::new(
                    target,
                    windows_target,
                    Some(current.clone()),
                ));
                current.truncate(parent);
            }
        }
    }
    PathResolution::Directory(current)
}

fn is_external(path: &str) -> bool {
    path.starts_with(['/', '\\']) || path.as_bytes().get(1) == Some(&b':')
}

fn parent_len(path: &str) -> usize {
    path.rfind('/').unwrap_or(0)
}

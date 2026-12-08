//! Resolve links using the paths and modes of the selected source snapshot.

use super::{plain_relative, policy};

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
    lookup: impl FnMut(&str) -> Option<SnapshotPath<'a>>,
) -> PathResolution {
    resolve_path(path, false, lookup)
}

/// The filesystem form of [`resolve_snapshot_path`]. Windows reparse-point targets may contain
/// backslash separators. The original target bytes are left intact.
pub fn resolve_filesystem_path<'a>(
    path: &'a str,
    lookup: impl FnMut(&str) -> Option<SnapshotPath<'a>>,
) -> PathResolution {
    resolve_path(path, cfg!(windows), lookup)
}

const MAX_LINK_EXPANSIONS: usize = 64;

struct LinkFrame<'a> {
    rest: &'a str,
    separator: fn(char) -> bool,
    directory_end: bool,
    link: Option<String>,
}

impl<'a> LinkFrame<'a> {
    fn new(path: &'a str, backslash: bool, link: Option<String>) -> Self {
        let separator: fn(char) -> bool = if backslash {
            |ch| matches!(ch, '/' | '\\')
        } else {
            |ch| ch == '/'
        };
        Self {
            rest: path.trim_start_matches(separator),
            separator,
            directory_end: path.ends_with(separator),
            link,
        }
    }

    fn take_component(&mut self) -> Option<&'a str> {
        if self.rest.is_empty() {
            return std::mem::take(&mut self.directory_end).then_some(".");
        }
        let (component, rest) = self
            .rest
            .split_once(self.separator)
            .unwrap_or((self.rest, ""));
        self.rest = rest.trim_start_matches(self.separator);
        Some(component)
    }

    fn has_component(&self) -> bool {
        !self.rest.is_empty() || self.directory_end
    }
}

fn resolve_path<'a>(
    path: &'a str,
    windows_target: bool,
    mut lookup: impl FnMut(&str) -> Option<SnapshotPath<'a>>,
) -> PathResolution {
    let relative = path.strip_suffix('/').unwrap_or(path);
    if is_external(path) {
        return PathResolution::External;
    }
    if !plain_relative(relative) {
        return PathResolution::InvalidTarget;
    }
    let mut pending = vec![LinkFrame::new(path, false, None)];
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
            Some(SnapshotPath::Directory) => {}
            None => return PathResolution::Missing(current),
            Some(SnapshotPath::File) => {
                return if pending.iter().any(LinkFrame::has_component) {
                    PathResolution::NotDirectory(current)
                } else {
                    PathResolution::File(current)
                };
            }
            Some(SnapshotPath::Symlink(bytes)) => {
                let Ok(target) = std::str::from_utf8(bytes) else {
                    return PathResolution::InvalidTarget;
                };
                if is_external(target) {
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

//! A filesystem inventory and checked access to its regular files.

use super::{
    Listing, PathResolution, Rejection, SnapshotPath, WorkspaceDiscovery, apply_sace_matches,
    gitignore_fallback::workspace_matches, is_nested_repository, plain_relative, policy,
    read_sace_ignore, record, resolve_filesystem_path, retain_non_git_paths, structural_directory,
};
use crate::SourceAliases;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

pub(super) enum WalkEvent<'a> {
    Directory(&'a str),
    NonUtf8 {
        parent: &'a str,
        entry: &'a fs::DirEntry,
    },
}

impl WorkspaceDiscovery<'_> {
    pub(super) fn read_filesystem_sace_ignore(&self) -> Result<Vec<u8>, String> {
        read_sace_ignore(&self.root)
            .map(Option::unwrap_or_default)
            .map_err(|err| format!("read .saceignore: {err}"))
    }

    pub(super) fn walk(
        &self,
        sace_rules: &[u8],
        mut observe: impl FnMut(WalkEvent<'_>),
    ) -> Result<Listing, String> {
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
                observe(WalkEvent::Directory(&directory));
                saw_gitignore |=
                    self.walk_directory(&directory, &mut listing, &mut children, &mut observe)?;
            }
            let mut pending_dirs = Listing {
                paths: children,
                ..Listing::default()
            };
            if self.root_gitignore && saw_gitignore {
                retain_non_git_paths(&self.root, &mut pending_dirs);
            }
            let matches = policy::native_sace_ignore_matches(sace_rules, &pending_dirs.paths);
            apply_sace_matches(&mut pending_dirs, matches);
            listing.rejected.extend(pending_dirs.rejected);
            directories = pending_dirs
                .paths
                .into_iter()
                .map(|dir| dir.trim_end_matches('/').to_owned())
                .collect();
        }
        listing.paths.sort();
        if self.root_gitignore && saw_gitignore {
            retain_non_git_paths(&self.root, &mut listing);
        }
        let matches = policy::native_sace_ignore_matches(sace_rules, &listing.paths);
        apply_sace_matches(&mut listing, matches);
        Ok(listing)
    }

    fn walk_directory(
        &self,
        dir: &str,
        listing: &mut Listing,
        children: &mut Vec<String>,
        observe: &mut impl FnMut(WalkEvent<'_>),
    ) -> Result<bool, String> {
        let abs = self.root.join(dir);
        if !dir.is_empty() {
            for end in dir
                .match_indices('/')
                .map(|(end, _)| end)
                .chain([dir.len()])
            {
                if let Err(reason) = policy::check_directory(&self.root.join(&dir[..end])) {
                    record(&mut listing.rejected, format!("{dir}/"), reason);
                    return Ok(false);
                }
            }
        }
        let entries = match fs::read_dir(&abs) {
            Ok(entries) => entries,
            Err(e) if dir.is_empty() => {
                return Err(format!("cannot read `{}`: {e}", abs.display()));
            }
            Err(e) => {
                record(
                    &mut listing.rejected,
                    format!("{dir}/"),
                    policy::metadata_rejection(&e),
                );
                return Ok(false);
            }
        };
        let mut saw_gitignore = false;
        for entry in entries {
            let entry = entry.map_err(|e| format!("cannot read `{}`: {e}", abs.display()))?;
            let Ok(name) = entry.file_name().into_string() else {
                listing.non_utf8_names += 1;
                observe(WalkEvent::NonUtf8 {
                    parent: dir,
                    entry: &entry,
                });
                continue;
            };
            if policy::vcs_metadata(&name) {
                continue;
            }
            let gitignore = name == ".gitignore";
            let rel = if dir.is_empty() {
                name
            } else {
                format!("{dir}/{name}")
            };
            let kind = match entry.file_type() {
                Ok(kind) => kind,
                Err(e) => {
                    record(&mut listing.rejected, rel, policy::metadata_rejection(&e));
                    continue;
                }
            };
            saw_gitignore |= gitignore && kind.is_file();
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
                } else {
                    record(
                        &mut listing.rejected,
                        format!("{rel}/"),
                        Rejection::InvalidPath,
                    );
                }
            } else if (self.select)(&rel) {
                if kind.is_symlink() {
                    record(&mut listing.rejected, rel, Rejection::Symlink);
                } else if !plain_relative(&rel) {
                    record(&mut listing.rejected, rel, Rejection::InvalidPath);
                } else if kind.is_file() {
                    listing.paths.push(rel);
                } else {
                    record(&mut listing.rejected, rel, Rejection::NotRegularFile);
                }
            }
        }
        Ok(saw_gitignore)
    }
}

/// The immediately observed filesystem inventory. Excluded directories are represented once
/// at their boundary. Their children are outside discovery.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilesystemInventory {
    /// Plain repo-relative paths ordered by name, including excluded entries.
    pub entries: BTreeMap<String, FilesystemEntry>,
    /// Count of names that cannot serve as UTF-8 graph keys.
    pub non_utf8_names: usize,
    /// Off-boundary raw paths whose encoding cannot be used as a graph key. A non-UTF-8
    /// directory is represented once, since discovery cannot index paths through it.
    pub non_utf8: BTreeMap<Vec<u8>, FilesystemEntry>,
}

/// A path and its eligibility for analysis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilesystemEntry {
    /// Filesystem object captured without following a symlink.
    pub kind: FilesystemKind,
    /// Size of a regular file, or of the original encoded link target.
    pub size: Option<u64>,
    /// A policy or availability reason the path is outside analysis.
    pub rejection: Option<Rejection>,
    file_stamp: Option<FileStamp>,
}

/// A workspace path's filesystem type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilesystemKind {
    /// A regular file, with the Unix owner execute bit when that information exists.
    File {
        /// Whether the owner execute bit is set.
        executable: bool,
    },
    /// A real directory.
    Directory,
    /// A link entry whose target was read without dereferencing it.
    Symlink {
        /// The original target bytes, using the host's encoded path representation.
        target: Vec<u8>,
    },
    /// A filesystem object that is neither a regular file, directory, nor link.
    Other,
    /// The type could not be observed safely.
    Unknown,
}

impl WorkspaceDiscovery<'_> {
    /// Inventory a native project or plain folder without invoking Git, even when Git is installed.
    /// The directory walk shares workspace discovery's selection and ignore rules.
    ///
    /// # Errors
    /// Returns an error if the root or its ignore policy cannot be read.
    pub fn filesystem_inventory(&self) -> Result<FilesystemInventory, String> {
        let mut entries = BTreeMap::new();
        let mut non_utf8 = BTreeMap::new();
        let sace_rules = self.read_filesystem_sace_ignore()?;
        let listing = self.walk(&sace_rules, |event| match event {
            WalkEvent::Directory(dir) if !dir.is_empty() => {
                entries.insert(dir.to_owned(), FilesystemEntry::directory(None));
            }
            WalkEvent::NonUtf8 { parent, entry } => {
                let mut path = parent.as_bytes().to_vec();
                if !path.is_empty() {
                    path.push(b'/');
                }
                path.extend(entry.file_name().as_encoded_bytes());
                let mut entry = observe_entry(&entry.path()).unwrap_or(FilesystemEntry {
                    kind: FilesystemKind::Unknown,
                    size: None,
                    rejection: None,
                    file_stamp: None,
                });
                entry.rejection = Some(Rejection::InvalidPath);
                non_utf8.insert(path, entry);
            }
            WalkEvent::Directory(_) => {}
        })?;
        let symlinks: Vec<_> = listing
            .rejected
            .iter()
            .filter(|(_, reason)| **reason == Rejection::Symlink)
            .map(|(path, _)| path.clone())
            .collect();
        let mut git_matches = if self.root_gitignore {
            workspace_matches(&self.root, &symlinks)
        } else {
            BTreeMap::new()
        };
        let mut sace_matches = policy::native_sace_ignore_matches(&sace_rules, &symlinks);
        let mut directories = BTreeMap::new();
        for path in listing.paths {
            let entry = self.observe_entry(&path, None, &mut directories);
            entries.insert(path, entry);
        }
        for (path, rejection) in listing.rejected {
            if let Some(dir) = path.strip_suffix('/') {
                entries.insert(dir.to_owned(), FilesystemEntry::directory(Some(rejection)));
                continue;
            }
            let reason = if rejection == Rejection::Symlink {
                if git_matches
                    .remove(&path)
                    .is_some_and(|rule| !rule.pattern.starts_with('!'))
                {
                    Some(Rejection::Ignored)
                } else {
                    sace_matches
                        .remove(&path)
                        .filter(|rule| !rule.pattern.starts_with('!'))
                        .map(Rejection::SaceIgnored)
                }
            } else {
                Some(rejection)
            };
            let entry = self.observe_entry(&path, reason, &mut directories);
            entries.insert(path, entry);
        }
        Ok(FilesystemInventory {
            entries,
            non_utf8_names: listing.non_utf8_names,
            non_utf8,
        })
    }

    pub(super) fn observe_entry(
        &self,
        path: &str,
        rejection: Option<Rejection>,
        directories: &mut BTreeMap<String, Result<(), Rejection>>,
    ) -> FilesystemEntry {
        let result = (|| {
            self.check_path_lexically(path)?;
            if let Some((parent, _)) = path.rsplit_once('/') {
                self.check_directory(parent, directories)?;
            }
            observe_entry(&self.root.join(path)).map_err(|e| policy::metadata_rejection(&e))
        })();
        match result {
            Ok(mut entry) => {
                entry.rejection = rejection.or_else(|| {
                    (entry.file_stamp.is_some()
                        && self
                            .max_file_bytes
                            .zip(entry.size)
                            .is_some_and(|(max, size)| size > max))
                    .then_some(Rejection::TooLarge)
                });
                entry
            }
            Err(reason) => FilesystemEntry {
                kind: FilesystemKind::Unknown,
                size: None,
                rejection: rejection.or(Some(reason)),
                file_stamp: None,
            },
        }
    }
}

impl FilesystemEntry {
    pub(super) const fn directory(rejection: Option<Rejection>) -> Self {
        Self {
            kind: FilesystemKind::Directory,
            size: None,
            rejection,
            file_stamp: None,
        }
    }

    pub(super) const fn unavailable(rejection: Rejection) -> Self {
        Self {
            kind: FilesystemKind::Unknown,
            size: None,
            rejection: Some(rejection),
            file_stamp: None,
        }
    }

    pub(super) fn set_link_target(&mut self, target: Vec<u8>) {
        self.kind = FilesystemKind::Symlink { target };
        self.file_stamp = None;
    }
}

fn observe_entry(path: &Path) -> io::Result<FilesystemEntry> {
    let metadata = fs::symlink_metadata(path)?;
    let (kind, size, file_stamp) = if metadata.file_type().is_symlink() {
        let link = fs::read_link(path)?;
        let target = link.as_os_str().as_encoded_bytes().to_vec();
        let size = u64::try_from(target.len()).unwrap_or(u64::MAX);
        (FilesystemKind::Symlink { target }, Some(size), None)
    } else if metadata.is_file() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt as _;
        #[cfg(unix)]
        let executable = metadata.permissions().mode() & 0o100 != 0;
        #[cfg(not(unix))]
        let executable = false;
        (
            FilesystemKind::File { executable },
            Some(metadata.len()),
            Some(FileStamp::new(&metadata)),
        )
    } else if metadata.is_dir() {
        (FilesystemKind::Directory, None, None)
    } else {
        (FilesystemKind::Other, None, None)
    };
    Ok(FilesystemEntry {
        kind,
        size,
        rejection: None,
        file_stamp,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    size: u64,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    mode: u32,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl FileStamp {
    fn new(metadata: &fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;
        Self {
            size: metadata.len(),
            modified: metadata.modified().ok(),
            created: metadata.created().ok(),
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
            #[cfg(unix)]
            mode: metadata.mode(),
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }

    fn matches(self, metadata: &fs::Metadata) -> bool {
        metadata.is_file() && self == Self::new(metadata)
    }
}

/// Streaming access to an inventoried regular file. Complete the read with
/// [`InventoryFile::verify_unchanged`] before publishing any bytes.
#[derive(Debug)]
pub struct InventoryFile {
    root: PathBuf,
    path: String,
    contents: io::Take<fs::File>,
    expected: FileStamp,
}

/// Why the original bytes of an inventoried path could not be opened.
#[derive(Debug)]
pub enum InventoryOpenError {
    /// The inventoried file still matches, but its permissions do not allow reading it.
    Unreadable(String),
    /// The file changed, is no longer present, or cannot safely be verified.
    Changed(String),
}

impl std::fmt::Display for InventoryOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable(message) | Self::Changed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for InventoryOpenError {}

impl io::Read for InventoryFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.contents.read(buf)
    }
}

impl InventoryFile {
    /// Confirm that all enumerated bytes were consumed and the path and opened file still
    /// identify the regular file observed at inventory time.
    ///
    /// # Errors
    /// Returns an error if the file was replaced, moved, modified, or only partially read.
    pub fn verify_unchanged(self) -> Result<(), String> {
        if self.contents.limit() != 0 {
            return Err(format!("did not read all bytes of `{}`", self.path));
        }
        let discovery = WorkspaceDiscovery::new(&self.root);
        discovery.verify_inventory_file(&self.path, self.contents.get_ref(), self.expected)
    }
}

impl WorkspaceDiscovery<'_> {
    /// Open a regular file for a streaming read of at most its inventoried size. Check the
    /// path and file metadata against the inventory before returning the reader.
    ///
    /// # Errors
    /// Returns an error if the expected entry is not a regular file, or the source disappeared,
    /// changed, or became a symlink since enumeration.
    pub fn open_inventory_file(
        &self,
        path: &str,
        expected: &FilesystemEntry,
    ) -> Result<InventoryFile, InventoryOpenError> {
        let expected = expected.file_stamp.ok_or_else(|| {
            InventoryOpenError::Changed(format!("`{path}` is not an inventoried regular file"))
        })?;
        self.check_path(path)
            .map_err(|why| InventoryOpenError::Changed(format!("cannot read `{path}`: {why}")))?;
        let absolute = self.root.join(path);
        let file = fs::File::open(&absolute).map_err(|err| {
            let message = format!("cannot read `{path}`: {err}");
            if err.kind() == io::ErrorKind::PermissionDenied
                && fs::symlink_metadata(&absolute).is_ok_and(|meta| expected.matches(&meta))
            {
                InventoryOpenError::Unreadable(message)
            } else {
                InventoryOpenError::Changed(message)
            }
        })?;
        self.verify_inventory_file(path, &file, expected)
            .map_err(InventoryOpenError::Changed)?;
        Ok(InventoryFile {
            root: self.root.clone(),
            path: path.to_owned(),
            contents: file.take(expected.size),
            expected,
        })
    }

    fn verify_inventory_file(
        &self,
        path: &str,
        file: &fs::File,
        expected: FileStamp,
    ) -> Result<(), String> {
        self.check_path(path)
            .map_err(|why| format!("cannot read `{path}`: {why}"))?;
        let opened = file.metadata();
        let current = fs::symlink_metadata(self.root.join(path));
        if opened.is_ok_and(|metadata| expected.matches(&metadata))
            && current.is_ok_and(|metadata| expected.matches(&metadata))
        {
            Ok(())
        } else {
            Err(format!("`{path}` changed during the source inventory read"))
        }
    }
}

impl FilesystemInventory {
    /// A pinned link map for adapters. A rejected alias remains present so it cannot
    /// silently fall back to a live filesystem path.
    pub fn source_aliases(&self) -> SourceAliases {
        SourceAliases::new(
            self.entries
                .iter()
                .filter_map(|(path, entry)| {
                    let FilesystemKind::Symlink { target } = &entry.kind else {
                        return None;
                    };
                    let mut bytes = if entry.rejection.is_none() {
                        target.clone()
                    } else {
                        Vec::new()
                    };
                    if cfg!(windows) {
                        for byte in &mut bytes {
                            if *byte == b'\\' {
                                *byte = b'/';
                            }
                        }
                    }
                    Some((path.clone(), bytes))
                })
                .collect(),
        )
    }

    /// Resolve a path using the captured inventory, with all symlink targets interpreted
    /// relative to their containing directory. Includes no filesystem reads.
    pub fn resolve(&self, path: &str) -> PathResolution {
        resolve_filesystem_path(path, |relative| {
            let entry = self.entries.get(relative)?;
            match &entry.kind {
                FilesystemKind::File { .. } => Some(SnapshotPath::File),
                FilesystemKind::Directory => Some(SnapshotPath::Directory),
                FilesystemKind::Symlink { target } => Some(SnapshotPath::Symlink(target)),
                _ => None,
            }
        })
    }
}

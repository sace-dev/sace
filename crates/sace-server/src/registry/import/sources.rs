use sace_engine::StoreError;
use sace_host::{
    FilesystemEntry, FilesystemInventory, FilesystemKind, InventoryFile, InventoryOpenError,
    Rejection, SourceAliases, SourceEncoding, SourceEncodings, WorkspaceDiscovery,
};
use sace_model::Snapshot;
use sace_store_sqlite::source_inventory::{SourceInput, SourceKind, SourceStatus};
use std::collections::BTreeSet;
use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};

pub(in crate::registry) struct NativeSourceImport {
    root: PathBuf,
    worktree: bool,
    inventory: FilesystemInventory,
    encodings: SourceEncodings,
    indexed: BTreeSet<String>,
    oversized: BTreeSet<String>,
}

impl NativeSourceImport {
    pub(in crate::registry) fn capture(root: &Path) -> Result<Self, String> {
        Self::capture_workspace(root, false)
    }

    pub(super) fn capture_worktree(root: &Path) -> Result<Self, String> {
        Self::capture_workspace(root, true)
    }

    fn capture_workspace(root: &Path, worktree: bool) -> Result<Self, String> {
        let root = sace_host::canonical_plain(root)
            .map_err(|error| format!("resolve source root: {error}"))?;
        let inventory = observe(&root, worktree)?;
        let encodings = SourceEncodings::load(&root)?;
        Ok(Self {
            root,
            worktree,
            inventory,
            encodings,
            indexed: BTreeSet::new(),
            oversized: BTreeSet::new(),
        })
    }

    pub(in crate::registry) fn verify_unchanged(&self) -> Result<(), String> {
        let observed = observe(&self.root, self.worktree)?;
        if observed != self.inventory || SourceEncodings::load(&self.root)? != self.encodings {
            return Err("workspace sources changed during import; rerun setup".into());
        }
        Ok(())
    }

    pub(in crate::registry) fn aliases(&self) -> SourceAliases {
        self.inventory.source_aliases()
    }

    pub(in crate::registry) fn classify(
        &mut self,
        snapshot: &Snapshot,
        file_limit: impl Fn(&str) -> Option<u64>,
    ) {
        self.indexed.extend(
            snapshot
                .containers
                .values()
                .map(|container| container.path_meta.clone()),
        );
        self.oversized
            .extend(self.inventory.entries.iter().filter_map(|(path, file)| {
                let too_large = file
                    .size
                    .zip(file_limit(path))
                    .is_some_and(|(size, limit)| size > limit);
                (too_large && !self.indexed.contains(path)).then(|| path.clone())
            }));
    }

    pub(in crate::registry) fn inputs(
        self,
    ) -> impl Iterator<Item = Result<SourceInput, StoreError>> {
        let Self {
            root,
            inventory,
            encodings,
            indexed,
            oversized,
            ..
        } = self;
        let workspace = WorkspaceDiscovery::new(root);
        inventory
            .entries
            .into_iter()
            .filter(|(path, _)| path != ".")
            .map(move |(path, entry)| {
                let file = FileClassification {
                    indexed: indexed.contains(&path),
                    oversized: oversized.contains(&path),
                    encoding: encodings.for_path(&path),
                };
                source_input(&workspace, &path, entry, file)
            })
            .chain(inventory.non_utf8.into_iter().map(|(path, entry)| {
                let kind = source_kind(&entry.kind);
                let content = match entry.kind {
                    FilesystemKind::Symlink { target } => {
                        let reader: Box<dyn Read> = Box::new(Cursor::new(target));
                        Some(reader)
                    }
                    _ => None,
                };
                Ok(SourceInput {
                    path,
                    kind,
                    size: entry.size,
                    status: SourceStatus::Unsupported,
                    reason: Some("path is not valid UTF-8".into()),
                    content,
                })
            }))
    }
}

fn observe(root: &Path, worktree: bool) -> Result<FilesystemInventory, String> {
    let workspace = WorkspaceDiscovery::new(root);
    if worktree {
        workspace.git_worktree_inventory()
    } else {
        workspace.filesystem_inventory()
    }
}

#[derive(Clone, Copy)]
struct FileClassification {
    indexed: bool,
    oversized: bool,
    encoding: SourceEncoding,
}

fn source_kind(kind: &FilesystemKind) -> SourceKind {
    match kind {
        FilesystemKind::File { executable } => SourceKind::File {
            executable: *executable,
        },
        FilesystemKind::Directory => SourceKind::Directory,
        FilesystemKind::Symlink { .. } => SourceKind::Symlink,
        FilesystemKind::Other => SourceKind::Other,
        FilesystemKind::Unknown => SourceKind::Unknown,
    }
}

fn source_input(
    workspace: &WorkspaceDiscovery<'_>,
    path: &str,
    entry: FilesystemEntry,
    file: FileClassification,
) -> Result<SourceInput, StoreError> {
    let kind = source_kind(&entry.kind);
    let rejected = match &entry.rejection {
        Some(Rejection::Unreadable | Rejection::Missing) => Some(SourceStatus::Unreadable),
        Some(Rejection::NotRegularFile | Rejection::InvalidPath) => Some(SourceStatus::Unsupported),
        Some(Rejection::Binary) => Some(SourceStatus::Opaque),
        Some(Rejection::TooLarge) => Some(SourceStatus::Oversized),
        Some(Rejection::Symlink) | None => None,
        Some(_) => Some(SourceStatus::Excluded),
    };
    let reason = entry
        .rejection
        .as_ref()
        .filter(|reason| **reason != Rejection::Symlink)
        .map(ToString::to_string);
    let mut input = SourceInput {
        path: path.as_bytes().to_vec(),
        size: entry.size,
        kind,
        status: rejected.unwrap_or(SourceStatus::Unsupported),
        content: None,
        reason,
    };
    match entry.kind {
        FilesystemKind::File { .. }
            if matches!(
                rejected,
                None | Some(SourceStatus::Opaque | SourceStatus::Oversized)
            ) =>
        {
            set_file_content(&mut input, workspace, path, &entry, file)?;
        }
        FilesystemKind::Symlink { target } if rejected.is_none() => {
            input.status = SourceStatus::Alias;
            input.size = Some(
                u64::try_from(target.len())
                    .map_err(|error| StoreError::Backend(error.to_string()))?,
            );
            input.content = Some(Box::new(Cursor::new(target)));
        }
        FilesystemKind::Directory if rejected.is_none() => input.status = SourceStatus::Directory,
        _ => {}
    }
    Ok(input)
}

fn set_file_content(
    input: &mut SourceInput,
    workspace: &WorkspaceDiscovery<'_>,
    path: &str,
    entry: &FilesystemEntry,
    file: FileClassification,
) -> Result<(), StoreError> {
    let open = || workspace.open_inventory_file(path, entry);
    let store_error = |error: InventoryOpenError| StoreError::Backend(error.to_string());
    let mut reader = match open() {
        Ok(reader) => reader,
        Err(InventoryOpenError::Unreadable(reason)) if !file.indexed => {
            input.status = SourceStatus::Unreadable;
            input.reason = Some(reason);
            return Ok(());
        }
        Err(error) => return Err(store_error(error)),
    };
    if file.indexed {
        input.status = SourceStatus::Indexed;
    } else if file.oversized {
        input.status = SourceStatus::Oversized;
        input.reason = Some("over the adapter byte cap".into());
    } else if input.status == SourceStatus::Unsupported {
        let text_source_len = file
            .encoding
            .text_source_len(&mut reader)
            .map_err(|error| StoreError::Backend(error.to_string()))?;
        if text_source_len.is_none() {
            input.status = SourceStatus::Opaque;
            input.reason = Some("source bytes are binary or undecodable".into());
        } else {
            input.reason = Some("no graph container produced".into());
        }
        reader = open().map_err(store_error)?;
    }
    input.content = Some(Box::new(VerifiedRead(Some(reader))));
    Ok(())
}

/// Verify the physical source at end of stream before the transaction records its bytes.
struct VerifiedRead(Option<InventoryFile>);

impl Read for VerifiedRead {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let Some(reader) = self.0.as_mut() else {
            return Ok(0);
        };
        let count = reader.read(buf)?;
        if count == 0
            && let Some(reader) = self.0.take()
        {
            reader.verify_unchanged().map_err(io::Error::other)?;
        }
        Ok(count)
    }
}

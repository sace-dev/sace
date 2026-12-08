//! Raw source paths and backing objects of a pinned Git revision.

use crate::{GitBridgeError, GitRev, git_command, pr};
use sace_host::{
    PathResolution, ScratchDir, SnapshotPath, SourceAliases, WorkspaceDiscovery,
    resolve_snapshot_path, sace_ignored_paths, sync_memory,
};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read as _, Write};
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitSourceMode {
    File { executable: bool },
    Symlink,
    Directory,
    Gitlink,
    Other(u32),
}

impl GitSourceMode {
    #[must_use]
    pub fn bits(self) -> u32 {
        match self {
            Self::File { executable: false } => 0o100_644,
            Self::File { executable: true } => 0o100_755,
            Self::Symlink => 0o120_000,
            Self::Directory => 0o040_000,
            Self::Gitlink => 0o160_000,
            Self::Other(bits) => bits,
        }
    }

    fn from_bits(bits: u32) -> Self {
        match bits {
            0o100_644 => Self::File { executable: false },
            0o100_755 => Self::File { executable: true },
            0o120_000 => Self::Symlink,
            0o040_000 => Self::Directory,
            0o160_000 => Self::Gitlink,
            other => Self::Other(other),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSourceEntry {
    pub mode: GitSourceMode,
    pub oid: String,
    /// Uncompressed source bytes for a blob. Trees and Gitlinks have no blob size.
    pub size: Option<u64>,
}

impl GitSourceEntry {
    /// Read the original object bytes without checkout, conversion, or replacement objects.
    ///
    /// # Errors
    /// The object is absent, is larger than `max_bytes`, or is not a blob.
    pub fn read_blob(&self, repo: &Path, max_bytes: u64) -> Result<Vec<u8>, GitBridgeError> {
        let size = self.checked_blob_size(max_bytes)?;
        let capacity = usize::try_from(size)
            .map_err(|_| GitBridgeError::Invalid("Git blob exceeds the address space".into()))?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(capacity).map_err(|error| {
            GitBridgeError::Io(format!("cannot allocate Git blob buffer: {error}"))
        })?;
        write_bounded_blob(repo, &self.oid, size, &mut bytes)?;
        Ok(bytes)
    }

    fn checked_blob_size(&self, max_bytes: u64) -> Result<u64, GitBridgeError> {
        let size = self
            .size
            .filter(|_| is_object_id(&self.oid))
            .ok_or_else(|| GitBridgeError::Invalid("source entry has no Git blob".into()))?;
        if size > max_bytes {
            return Err(GitBridgeError::Invalid(format!(
                "Git blob has {size} bytes and exceeds the read budget of {max_bytes} bytes"
            )));
        }
        Ok(size)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSourceInventory {
    pub git_sha: String,
    /// Exact root-relative Git path bytes. UTF-8 paths are directly usable by the symbol graph.
    pub entries: BTreeMap<Vec<u8>, GitSourceEntry>,
}

impl GitSourceInventory {
    /// Enumerate the commit's tracked sources under `repo`, which may be a registered subdirectory.
    /// An absent source directory in the pinned revision has an empty inventory.
    ///
    /// # Errors
    /// Git cannot resolve the revision or enumerate its tree.
    pub fn read(repo: &Path, rev: &GitRev) -> Result<Self, GitBridgeError> {
        let prefix = source_git(repo, &["rev-parse", "--show-prefix"])?;
        Self::read_at(repo, rev, git_line(&prefix)?)
    }

    /// Read a repo-root-relative directory in `rev`, even when it is absent from the checkout.
    /// An empty `prefix` selects the entire root.
    ///
    /// # Errors
    /// The prefix is invalid, or Git cannot resolve the revision or enumerate its tree.
    pub fn read_at(repo: &Path, rev: &GitRev, prefix: &str) -> Result<Self, GitBridgeError> {
        let directory = prefix.strip_suffix('/').unwrap_or(prefix);
        if !prefix.is_empty()
            && directory
                .split('/')
                .any(|part| matches!(part, "" | "." | "..") || part.contains('\0'))
        {
            return Err(GitBridgeError::Invalid("invalid Git source prefix".into()));
        }
        let sha = source_git(
            repo,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{rev}^{{commit}}"),
            ],
        )?;
        let sha = git_line(&sha)?;
        if !is_object_id(sha) {
            return Err(GitBridgeError::Git("invalid resolved Git revision".into()));
        }
        let mut args = vec!["ls-tree", "--full-tree", "-r", "-t", "-l", "-z", sha];
        let pathspec;
        let qualified_prefix;
        let prefix = if directory.is_empty() {
            b"".as_slice()
        } else {
            pathspec = format!(":(literal){directory}");
            args.extend(["--", &pathspec]);
            qualified_prefix = format!("{directory}/");
            qualified_prefix.as_bytes()
        };
        let listing = source_git(repo, &args)?;
        let entries = parse_inventory(&listing, prefix)?;
        Ok(Self {
            git_sha: sha.to_owned(),
            entries,
        })
    }

    /// Read original bytes for an exact inventory path.
    ///
    /// # Errors
    /// The path is absent, has no blob, or exceeds `max_bytes`.
    pub fn read_blob(
        &self,
        repo: &Path,
        path: &[u8],
        max_bytes: u64,
    ) -> Result<Vec<u8>, GitBridgeError> {
        self.blob_entry(path)?.read_blob(repo, max_bytes)
    }

    /// Stream original bytes to `output` within `max_bytes` and return the number written.
    ///
    /// # Errors
    /// The path is absent, does not have a readable blob, or exceeds `max_bytes`, or the
    /// output could not be written. A failed read or write can leave partial output.
    pub fn write_blob(
        &self,
        repo: &Path,
        path: &[u8],
        max_bytes: u64,
        output: &mut dyn Write,
    ) -> Result<u64, GitBridgeError> {
        let entry = self.blob_entry(path)?;
        let size = entry.checked_blob_size(max_bytes)?;
        write_bounded_blob(repo, &entry.oid, size, output)
    }

    fn blob_entry(&self, path: &[u8]) -> Result<&GitSourceEntry, GitBridgeError> {
        self.entries
            .get(path)
            .ok_or_else(|| GitBridgeError::Invalid("path is absent from source inventory".into()))
    }

    /// Read the tracked symlink payloads in one Git process, independently of the checkout.
    ///
    /// # Errors
    /// A link blob is unavailable or the sum of original link bytes exceeds `max_bytes`.
    pub fn read_link_targets(
        &self,
        repo: &Path,
        max_bytes: u64,
    ) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, GitBridgeError> {
        self.read_selected_link_targets(repo, max_bytes, |_| true)
    }

    pub(crate) fn path_lookup(
        self,
        repo: &Path,
    ) -> Result<sace_host::PinnedSourceLookup, GitBridgeError> {
        let targets = self.read_link_targets(repo, sync_memory::batch_limit_bytes())?;
        Ok(std::sync::Arc::new(move |path| {
            path.is_empty()
                || match self.entries.get(path.as_bytes()).map(|entry| entry.mode) {
                    Some(
                        GitSourceMode::File { .. }
                        | GitSourceMode::Directory
                        | GitSourceMode::Gitlink,
                    ) => true,
                    Some(GitSourceMode::Other(_)) => false,
                    Some(GitSourceMode::Symlink) | None => matches!(
                        self.resolve_path(path, &targets),
                        PathResolution::File(_) | PathResolution::Directory(_)
                    ),
                }
        }))
    }

    fn read_selected_link_targets(
        &self,
        repo: &Path,
        max_bytes: u64,
        eligible: impl Fn(&[u8]) -> bool,
    ) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, GitBridgeError> {
        let links: Vec<_> = self
            .entries
            .iter()
            .filter(|(path, entry)| entry.mode == GitSourceMode::Symlink && eligible(path))
            .collect();
        let mut requests = BTreeMap::new();
        let mut remaining = max_bytes;
        for (_, entry) in &links {
            let size = entry.checked_blob_size(remaining)?;
            remaining -= size;
            requests.insert(entry.oid.as_str(), size);
        }
        if requests.is_empty() {
            return Ok(BTreeMap::new());
        }

        let scratch = ScratchDir::new("git-link-targets")?;
        let stdin = scratch.path().join("objects");
        {
            let mut file = File::create_new(&stdin)?;
            for oid in requests.keys() {
                writeln!(file, "{oid}")?;
            }
        }
        let output = object_command(repo)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::from(File::open(stdin)?))
            .output()?;
        let bytes = checked_stdout(output)?;
        let targets = parse_link_blobs(&bytes, &requests)?;
        links
            .into_iter()
            .map(|(path, entry)| {
                let bytes = targets
                    .get(entry.oid.as_str())
                    .ok_or_else(malformed_batch)?;
                Ok((path.clone(), bytes.to_vec()))
            })
            .collect()
    }

    /// Follow aliases and directory prefixes against this revision only.
    #[must_use]
    pub fn resolve_path(
        &self,
        path: &str,
        link_targets: &BTreeMap<Vec<u8>, Vec<u8>>,
    ) -> PathResolution {
        resolve_snapshot_path(path, |candidate| {
            let key = candidate.as_bytes();
            let entry = self.entries.get(key)?;
            match entry.mode {
                GitSourceMode::File { .. } => Some(SnapshotPath::File),
                GitSourceMode::Directory => Some(SnapshotPath::Directory),
                GitSourceMode::Symlink => Some(SnapshotPath::Symlink(link_targets.get(key)?)),
                GitSourceMode::Gitlink | GitSourceMode::Other(_) => None,
            }
        })
    }
}

/// Read revision-pinned aliases for graph resolution under the registration's source policy.
///
/// # Errors
/// The revision or source policy cannot be read, or live link targets exceed the sync budget.
pub fn git_source_aliases(
    repo: &Path,
    revision: &str,
    discovery_root: &Path,
) -> Result<SourceAliases, GitBridgeError> {
    let inventory = GitSourceInventory::read(repo, &GitRev::new(revision)?)?;
    inventory_aliases(&inventory, repo, discovery_root)
}

pub(crate) fn inventory_aliases(
    inventory: &GitSourceInventory,
    repo: &Path,
    discovery_root: &Path,
) -> Result<SourceAliases, GitBridgeError> {
    let paths: Vec<String> = inventory
        .entries
        .iter()
        .filter(|(_, entry)| entry.mode == GitSourceMode::Symlink)
        .filter_map(|(path, _)| std::str::from_utf8(path).ok().map(str::to_owned))
        .collect();
    let ignored = sace_ignored_paths(discovery_root, &paths).map_err(GitBridgeError::Invalid)?;
    let discovery = WorkspaceDiscovery::new(discovery_root);
    let mut targets =
        inventory.read_selected_link_targets(repo, sync_memory::batch_limit_bytes(), |path| {
            std::str::from_utf8(path).is_ok_and(|path| {
                !ignored.contains(path) && !path.split('/').any(|part| discovery.skips_dir(part))
            })
        })?;
    Ok(SourceAliases::new(
        paths
            .into_iter()
            .map(|path| {
                // A blocked link is present with an invalid target so a resolver cannot follow
                // the actual checkout's link after failing to resolve it in the graph.
                let target = targets.remove(path.as_bytes()).unwrap_or_default();
                (path, target)
            })
            .collect(),
    ))
}

fn parse_inventory(
    bytes: &[u8],
    prefix: &[u8],
) -> Result<BTreeMap<Vec<u8>, GitSourceEntry>, GitBridgeError> {
    let mut entries = BTreeMap::new();
    for record in bytes.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let tab = record
            .iter()
            .position(|b| *b == b'\t')
            .ok_or_else(malformed_tree)?;
        let Some(path) = record[tab + 1..].strip_prefix(prefix) else {
            // ls-tree -t can also report ancestors of a registered root.
            continue;
        };
        let mut fields = git_text(&record[..tab])?.split_ascii_whitespace();
        let bits = fields
            .next()
            .and_then(|mode| u32::from_str_radix(mode, 8).ok())
            .ok_or_else(malformed_tree)?;
        let kind = fields.next().ok_or_else(malformed_tree)?;
        let oid = fields
            .next()
            .filter(|id| is_object_id(id))
            .ok_or_else(malformed_tree)?;
        let size = match fields.next() {
            Some("-") if kind != "blob" => None,
            Some("BAD") if kind == "blob" => None,
            Some(size) if kind == "blob" => Some(size.parse().map_err(|_| malformed_tree())?),
            _ => return Err(malformed_tree()),
        };
        if fields.next().is_some() || path.is_empty() {
            return Err(malformed_tree());
        }
        entries.insert(
            path.to_vec(),
            GitSourceEntry {
                mode: GitSourceMode::from_bits(bits),
                oid: oid.to_owned(),
                size,
            },
        );
    }
    Ok(entries)
}

fn parse_link_blobs<'a>(
    mut bytes: &'a [u8],
    requests: &BTreeMap<&str, u64>,
) -> Result<BTreeMap<&'a str, &'a [u8]>, GitBridgeError> {
    let mut targets = BTreeMap::new();
    for (&expected_oid, &expected_size) in requests {
        let end = bytes
            .iter()
            .position(|b| *b == b'\n')
            .ok_or_else(malformed_batch)?;
        let mut fields = git_text(&bytes[..end])?.split_ascii_whitespace();
        let oid = fields
            .next()
            .filter(|id| *id == expected_oid)
            .ok_or_else(malformed_batch)?;
        if fields.next() != Some("blob")
            || fields.next().and_then(|size| size.parse::<u64>().ok()) != Some(expected_size)
            || fields.next().is_some()
        {
            return Err(malformed_batch());
        }
        bytes = &bytes[end + 1..];
        let size = usize::try_from(expected_size).map_err(|_| malformed_batch())?;
        let (target, rest) = bytes.split_at_checked(size).ok_or_else(malformed_batch)?;
        bytes = rest.strip_prefix(b"\n").ok_or_else(malformed_batch)?;
        targets.insert(oid, target);
    }
    if !bytes.is_empty() {
        return Err(malformed_batch());
    }
    Ok(targets)
}

fn is_object_id(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn write_bounded_blob(
    repo: &Path,
    oid: &str,
    size: u64,
    output: &mut dyn Write,
) -> Result<u64, GitBridgeError> {
    let mut child = object_command(repo)
        .args(["cat-file", "blob", oid])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let written = child
        .stdout
        .take()
        .ok_or_else(|| GitBridgeError::Io("Git blob output pipe was not attached".into()))
        .and_then(|mut stdout| {
            let written = io::copy(&mut (&mut stdout).take(size), output)?;
            let excess = stdout.read(&mut [0])? != 0;
            Ok((written, excess))
        });
    if matches!(written.as_ref(), Err(_) | Ok((_, true))) {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let (written, excess) = written?;
    if excess || written != size && status.success() {
        return Err(GitBridgeError::Git("Git blob size changed".into()));
    }
    if !status.success() {
        return Err(GitBridgeError::Git(format!(
            "cannot read Git blob {oid} ({status})"
        )));
    }
    Ok(written)
}

fn object_command(repo: &Path) -> Command {
    let mut command = git_command(repo);
    command.env("GIT_NO_REPLACE_OBJECTS", "1");
    command
}

fn source_git(repo: &Path, args: &[&str]) -> Result<Vec<u8>, GitBridgeError> {
    checked_stdout(object_command(repo).args(args).output()?)
}

fn checked_stdout(output: std::process::Output) -> Result<Vec<u8>, GitBridgeError> {
    if !output.status.success() {
        return Err(GitBridgeError::Git(format!(
            "Git source lookup failed ({}): {}",
            output.status,
            pr::scrub_git_error(&output.stderr)
        )));
    }
    Ok(output.stdout)
}

fn git_text(bytes: &[u8]) -> Result<&str, GitBridgeError> {
    std::str::from_utf8(bytes).map_err(|error| GitBridgeError::Git(error.to_string()))
}

fn git_line(bytes: &[u8]) -> Result<&str, GitBridgeError> {
    let line = bytes
        .strip_suffix(b"\r\n")
        .or_else(|| bytes.strip_suffix(b"\n"));
    git_text(line.unwrap_or(bytes))
}

fn malformed_tree() -> GitBridgeError {
    GitBridgeError::Git("malformed Git source tree entry".into())
}

fn malformed_batch() -> GitBridgeError {
    GitBridgeError::Git("invalid Git link blob response".into())
}

#[cfg(test)]
mod tests {
    use super::{GitRev, GitSourceInventory, GitSourceMode, PathResolution, git_source_aliases};
    use crate::{git, git_command};
    use sace_host::ScratchDir;
    use std::fs::{self, File};
    use std::path::Path;
    use std::process::Stdio;

    fn repository() -> ScratchDir {
        let scratch = ScratchDir::new("source-inventory-test").unwrap();
        let root = scratch.path();
        git(root, &["init", "-q"]).unwrap();
        git(root, &["config", "user.email", "sace@example.test"]).unwrap();
        git(root, &["config", "user.name", "SACE"]).unwrap();
        git(root, &["config", "core.autocrlf", "false"]).unwrap();
        git(root, &["config", "commit.gpgsign", "false"]).unwrap();
        scratch
    }

    fn write_blob(repo: &Path, source: &[u8]) -> String {
        let scratch = ScratchDir::new("source-inventory-blob").unwrap();
        let value = scratch.path().join("blob");
        fs::write(&value, source).unwrap();
        git(repo, &["hash-object", "-w", value.to_str().unwrap()])
            .unwrap()
            .trim()
            .into()
    }

    fn index_link(repo: &Path, path: &str, target: &[u8]) {
        let oid = write_blob(repo, target);
        let cacheinfo = format!("120000,{oid},{path}");
        git(repo, &["update-index", "--add", "--cacheinfo", &cacheinfo]).unwrap();
    }

    #[test]
    fn git_inventory_is_anchored_to_the_pinned_commit_and_registered_root() {
        let scratch = repository();
        let root = scratch.path();
        let registration = root.join("packages/inner");
        fs::create_dir_all(registration.join("data")).unwrap();
        let content = b"AGRIS\r\nR\xfa\x00\r\n";
        fs::write(registration.join("data/fixture.FIL"), content).unwrap();
        fs::write(root.join("outside"), b"outside").unwrap();
        git(root, &["add", "--", "."]).unwrap();
        index_link(root, "packages/inner/alias", b"data");
        index_link(root, "packages/inner/chain", b"alias");
        git(root, &["commit", "-q", "-m", "first"]).unwrap();

        let head = GitRev::new("HEAD").unwrap();
        let first = GitSourceInventory::read(&registration, &head).unwrap();
        assert_eq!(
            first,
            GitSourceInventory::read_at(root, &head, "packages/inner").unwrap()
        );
        assert_eq!(first.entries.len(), 4);
        assert!(!first.entries.contains_key(b"outside".as_slice()));
        let links = first.read_link_targets(root, 9).unwrap();
        assert_eq!(links[b"alias".as_slice()], b"data");
        assert_eq!(links[b"chain".as_slice()], b"alias");
        assert!(first.read_link_targets(root, 8).is_err());
        assert_eq!(
            first.resolve_path("chain/fixture.FIL", &links),
            PathResolution::File("data/fixture.FIL".into())
        );

        fs::write(registration.join("data/fixture.FIL"), b"worktree edit").unwrap();
        assert_eq!(
            first.read_blob(root, b"data/fixture.FIL", 100).unwrap(),
            content
        );
        assert!(first.read_blob(root, b"data/fixture.FIL", 1).is_err());
        let mut streamed = Vec::new();
        assert_eq!(
            first
                .write_blob(root, b"data/fixture.FIL", 100, &mut streamed)
                .unwrap(),
            content.len() as u64
        );
        assert_eq!(streamed, content);

        fs::write(registration.join(".saceignore"), b"/alias\n").unwrap();
        let aliases = git_source_aliases(&registration, &first.git_sha, &registration).unwrap();
        assert_eq!(aliases.target("alias"), Some(b"".as_slice()));
        assert_eq!(aliases.target("chain"), Some(b"alias".as_slice()));

        index_link(root, "packages/inner/alias", b"../../outside");
        let gitlink = format!("160000,{},packages/inner/submodule", first.git_sha);
        git(root, &["update-index", "--add", "--cacheinfo", &gitlink]).unwrap();
        git(root, &["commit", "-q", "-m", "retarget alias"]).unwrap();
        let second = GitSourceInventory::read(&registration, &head).unwrap();
        assert_eq!(
            second.entries[b"submodule".as_slice()].mode,
            GitSourceMode::Gitlink
        );
        let next_links = second.read_link_targets(root, 100).unwrap();
        assert_eq!(
            second.resolve_path("chain", &next_links),
            PathResolution::External
        );
        assert_eq!(
            first.resolve_path("chain", &links),
            PathResolution::Directory("data".into())
        );
        assert!(GitSourceInventory::read_at(root, &head, "../outside").is_err());
        assert!(
            GitSourceInventory::read_at(root, &head, "packages/absent")
                .unwrap()
                .entries
                .is_empty()
        );
    }

    #[test]
    fn the_revision_inventory_preserves_unrepresentable_path_bytes() {
        let scratch = repository();
        let root = scratch.path();
        let path = b"unknown-\xff\t\n";
        let oid = write_blob(root, b"source");
        let mut entry = format!("100644 blob {oid}\t").into_bytes();
        entry.extend_from_slice(path);
        entry.push(0);
        let input = ScratchDir::new("source-inventory-tree").unwrap();
        let record = input.path().join("tree");
        fs::write(&record, entry).unwrap();
        let tree = git_command(root)
            .args(["mktree", "-z"])
            .stdin(Stdio::from(File::open(record).unwrap()))
            .output()
            .unwrap();
        assert!(tree.status.success());
        let tree_oid = String::from_utf8(tree.stdout).unwrap();
        let commit = git(root, &["commit-tree", tree_oid.trim(), "-m", "byte path"]).unwrap();
        let revision = GitRev::new(commit.trim()).unwrap();
        let inventory = GitSourceInventory::read(root, &revision).unwrap();
        assert_eq!(inventory.entries.len(), 1);
        assert_eq!(inventory.read_blob(root, path, 10).unwrap(), b"source");
        let mut stale = inventory.entries[path.as_slice()].clone();
        stale.size = Some(1);
        assert!(stale.read_blob(root, 10).is_err());
    }
}

//! Inspect the sources paired with a published local revision.

use super::{Result, options::Options};
use crate::registry::{RepoEntry, RepoRegistry, validate_repo_id};
use sace_engine::{ObjectStore, StoreError, parse_byte_size};
use sace_git::{GitRev, GitSourceInventory, GitSourceMode};
use sace_host::{PathResolution, SnapshotPath, resolve_filesystem_path};
use sace_model::Commit;
use sace_store_sqlite::SqliteStore;
use sace_store_sqlite::source_inventory::{SourceKind, SourceRecord, SourceStatus};
use serde::Serialize;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write as _};
use std::path::Path;

const DEFAULT_READ_BYTES: u64 = 16 * 1024 * 1024;
const LINK_BYTES: u64 = 16 * 1024 * 1024;
const USAGE: &str = "
sace files list [--ref <revision>] [--repo <id>] [--path-prefix <prefix>] [--json]
sace files read <path> [--ref <revision>] [--repo <id>] [--follow] [--max-bytes <size>]
sace files read --path-hex <bytes> [--ref <revision>] [--repo <id>] [--max-bytes <size>]
sace files refresh [--ref <branch>] [--repo <id>]

The default revision is main. Reads write original bytes to stdout. Use --follow to read the
file behind an internal link in the same revision. The default read limit is 16 MiB.
";

pub(super) async fn run(home: &Path, args: &[String]) -> Result<()> {
    let Some((action, args)) = args.split_first() else {
        print!("{USAGE}");
        return Ok(());
    };
    if matches!(action.as_str(), "help" | "-h" | "--help") {
        print!("{USAGE}");
        return Ok(());
    }
    let home = home.to_owned();
    let action = action.clone();
    let args = args.to_owned();
    tokio::task::spawn_blocking(move || run_blocking(&home, &action, &args)).await?
}

fn run_blocking(home: &Path, action: &str, args: &[String]) -> Result<()> {
    let options = match action {
        "list" => Options::parse(args, &["json"], &["repo", "ref", "path-prefix"], 0)?,
        "read" => Options::parse(
            args,
            &["follow"],
            &["repo", "ref", "max-bytes", "path-hex"],
            1,
        )?,
        "refresh" => Options::parse(args, &[], &["repo", "ref"], 0)?,
        _ => {
            return Err(
                "use `sace files list`, `sace files read <path>`, or `sace files refresh`".into(),
            );
        }
    };
    let registry = RepoRegistry::open_at(home.join("data"))?;
    let entry = select_entry(&registry, options.value("repo"))?;
    let reference = options.value("ref").unwrap_or("main");
    if action == "refresh" {
        let commit =
            registry.refresh_native_sources(&entry.repo_id, reference, "source-refresh")?;
        if let Some(commit) = commit {
            println!("Recorded source revision {commit}");
        } else {
            println!("No source changes.");
        }
        return Ok(());
    }
    if !entry.db_path.is_file() {
        return Err(format!("database for `{}` is unavailable", entry.repo_id).into());
    }
    let store = SqliteStore::open_with_pool(&entry.db_path, 1, 1)?;
    let commit = resolve_commit(&store, reference)?;
    let source = if store.has_source_revision(&commit.commit_id)? {
        Revision::Native {
            store: &store,
            commit: &commit,
        }
    } else {
        let root = entry
            .repo_root
            .as_deref()
            .ok_or_else(|| unavailable(&commit))?;
        let inventory = read_git_inventory(&store, root, &commit, reference)?;
        Revision::Git {
            store: &store,
            commit: &commit,
            root,
            inventory,
        }
    };
    match action {
        "list" => list(
            &source,
            options.value("path-prefix").unwrap_or_default(),
            options.flag("json"),
        ),
        "read" => {
            let path = match (options.positional.first(), options.value("path-hex")) {
                (Some(path), None) => Cow::Borrowed(path.as_bytes()),
                (None, Some(hex)) => Cow::Owned(decode_path_hex(hex)?),
                _ => return Err("read needs exactly one path or --path-hex".into()),
            };
            let max_bytes = options
                .value("max-bytes")
                .map(parse_byte_size)
                .transpose()?
                .unwrap_or(DEFAULT_READ_BYTES);
            source.read(
                &path,
                options.flag("follow"),
                max_bytes,
                &mut io::stdout().lock(),
            )
        }
        _ => Err("unknown source inventory command".into()),
    }
}

fn decode_path_hex(hex: &str) -> Result<Vec<u8>> {
    if hex.is_empty()
        || !hex.len().is_multiple_of(2)
        || !hex.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("--path-hex needs a nonempty even-length hexadecimal string".into());
    }
    (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).map_err(Into::into))
        .collect()
}

fn select_entry(registry: &RepoRegistry, explicit: Option<&str>) -> Result<RepoEntry> {
    if let Some(repo) = explicit {
        validate_repo_id(repo)?;
        return registry
            .get_entry(repo)
            .ok_or_else(|| format!("repository `{repo}` is not registered").into());
    }
    let cwd = sace_host::canonical_plain(&std::env::current_dir()?)?;
    let entries = registry.list();
    if let Some(entry) = entries
        .iter()
        .filter(|entry| {
            entry
                .repo_root
                .as_deref()
                .is_some_and(|root| cwd.starts_with(root))
        })
        .max_by_key(|entry| {
            entry
                .repo_root
                .as_ref()
                .map(|root| root.components().count())
        })
    {
        return Ok(entry.clone());
    }
    if entries.len() == 1
        && let Some(entry) = entries.into_iter().next()
    {
        return Ok(entry);
    }
    Err("choose a registered repository with --repo <id>".into())
}

fn unavailable(commit: &Commit) -> String {
    format!(
        "revision {} has no recorded source inventory",
        commit.commit_id
    )
}

fn resolve_commit(store: &dyn ObjectStore, reference: &str) -> Result<Commit> {
    if let Ok(commit) = store.get_commit(reference) {
        return Ok(commit);
    }
    match store.get_ref(reference) {
        Ok(id) => return Ok(store.get_commit(&id)?),
        Err(StoreError::RefNotFound(_)) => {}
        Err(error) => return Err(error.into()),
    }
    if git_identifier(reference)
        && let Some(id) = store.resolve_git_sha(reference)?
    {
        return Ok(store.get_commit(&id)?);
    }
    Err(format!("unknown source revision `{reference}`").into())
}

fn git_identifier(reference: &str) -> bool {
    (7..=64).contains(&reference.len()) && reference.bytes().all(|b| b.is_ascii_hexdigit())
}

fn read_git_inventory(
    store: &dyn ObjectStore,
    root: &Path,
    commit: &Commit,
    reference: &str,
) -> Result<GitSourceInventory> {
    let exact = store.git_checkout_provenance(&commit.commit_id)?;
    let recorded = store.git_shas_for_commit(&commit.commit_id)?;
    let named = if git_identifier(reference) {
        let prefix = reference.to_ascii_lowercase();
        let mut matches = recorded.iter().filter(|sha| sha.starts_with(&prefix));
        let first = matches.next();
        if matches.next().is_some() {
            return Err(format!("ambiguous recorded Git revision `{reference}`").into());
        }
        first.cloned()
    } else {
        store
            .get_git_ref_cursor(reference)?
            .and_then(|(sha, id)| (id == commit.commit_id).then_some(sha))
    };
    let sha = named
        .or_else(|| exact.as_ref().map(|(sha, _)| sha.clone()))
        .or_else(|| (recorded.len() == 1).then(|| recorded[0].clone()))
        .ok_or_else(|| unavailable(commit))?;
    let revision = GitRev::new(&sha)?;
    if let Some((_, prefix)) = exact {
        Ok(GitSourceInventory::read_at(root, &revision, &prefix)?)
    } else {
        Ok(GitSourceInventory::read(root, &revision)?)
    }
}

enum Revision<'a> {
    Native {
        store: &'a SqliteStore,
        commit: &'a Commit,
    },
    Git {
        store: &'a SqliteStore,
        commit: &'a Commit,
        root: &'a Path,
        inventory: GitSourceInventory,
    },
}

impl Revision<'_> {
    fn rows(&self, prefix: &str) -> Result<Vec<InventoryRow>> {
        match self {
            Self::Native { store, commit } => {
                let inventory = NativeInventory::load(store, commit)?;
                inventory
                    .entries
                    .values()
                    .filter(|record| record.path.starts_with(prefix.as_bytes()))
                    .map(|record| {
                        let mut row = InventoryRow::new(
                            &record.path,
                            native_kind(record.kind),
                            native_status(record.status),
                            record.size,
                        );
                        row.object.clone_from(&record.blob_id);
                        row.reason.clone_from(&record.reason);
                        if record.status == SourceStatus::Alias {
                            row.resolution = Some(report_resolution(inventory.resolve(&row.path)));
                        }
                        Ok(row)
                    })
                    .collect()
            }
            Self::Git {
                store,
                commit,
                root,
                inventory,
            } => git_rows(store, commit, root, inventory, prefix),
        }
    }

    fn read(
        &self,
        path: &[u8],
        follow: bool,
        max_bytes: u64,
        out: &mut dyn io::Write,
    ) -> Result<()> {
        let portable_path = follow.then(|| std::str::from_utf8(path)).transpose()?;
        match self {
            Self::Native { store, commit } => {
                let selected = if let Some(portable_path) = portable_path {
                    Cow::Owned(
                        require_file(NativeInventory::load(store, commit)?.resolve(portable_path))?
                            .into_bytes(),
                    )
                } else {
                    Cow::Borrowed(path)
                };
                store.write_source(&commit.commit_id, &selected, max_bytes, out)?;
            }
            Self::Git {
                root, inventory, ..
            } => {
                let selected = if let Some(portable_path) = portable_path {
                    let targets = inventory.read_link_targets(root, LINK_BYTES)?;
                    Cow::Owned(
                        require_file(inventory.resolve_path(portable_path, &targets))?.into_bytes(),
                    )
                } else {
                    Cow::Borrowed(path)
                };
                inventory.write_blob(root, &selected, max_bytes, out)?;
            }
        }
        Ok(())
    }
}

struct NativeInventory {
    entries: BTreeMap<Vec<u8>, SourceRecord>,
    links: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl NativeInventory {
    fn load(store: &SqliteStore, commit: &Commit) -> Result<Self> {
        let records = store
            .source_records(&commit.commit_id)?
            .ok_or_else(|| unavailable(commit))?;
        let mut entries = BTreeMap::new();
        let mut links = BTreeMap::new();
        let mut remaining = LINK_BYTES;
        for record in records {
            if record.status == SourceStatus::Alias {
                let target = store.read_source(&commit.commit_id, &record.path, remaining)?;
                remaining = remaining.saturating_sub(u64::try_from(target.len())?);
                links.insert(record.path.clone(), target);
            }
            entries.insert(record.path.clone(), record);
        }
        Ok(Self { entries, links })
    }

    fn resolve(&self, path: &str) -> PathResolution {
        resolve_filesystem_path(path, |relative| {
            let key = relative.as_bytes();
            let record = self.entries.get(key)?;
            match record.kind {
                SourceKind::File { .. } if record.blob_id.is_some() => Some(SnapshotPath::File),
                SourceKind::Directory if record.status == SourceStatus::Directory => {
                    Some(SnapshotPath::Directory)
                }
                SourceKind::Symlink => self
                    .links
                    .get(key)
                    .map(|target| SnapshotPath::Symlink(target)),
                _ => None,
            }
        })
    }
}

fn require_file(resolution: PathResolution) -> Result<String> {
    if let PathResolution::File(path) = resolution {
        return Ok(path);
    }
    Err(format!(
        "path does not resolve to a file ({:?})",
        report_resolution(resolution)
    )
    .into())
}

#[derive(Debug, Serialize)]
#[serde(tag = "state", content = "path", rename_all = "snake_case")]
enum Resolution {
    File(String),
    Directory(String),
    Missing(String),
    NotDirectory(String),
    Cycle(String),
    External,
    InvalidTarget,
    ExpansionLimit,
}

fn report_resolution(resolution: PathResolution) -> Resolution {
    match resolution {
        PathResolution::File(path) => Resolution::File(path),
        PathResolution::Directory(path) => Resolution::Directory(path),
        PathResolution::Missing(path) => Resolution::Missing(path),
        PathResolution::NotDirectory(path) => Resolution::NotDirectory(path),
        PathResolution::Cycle(path) => Resolution::Cycle(path),
        PathResolution::External => Resolution::External,
        PathResolution::InvalidTarget => Resolution::InvalidTarget,
        PathResolution::ExpansionLimit => Resolution::ExpansionLimit,
    }
}

#[derive(Serialize)]
struct InventoryRow {
    path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    path_bytes: Option<Vec<u8>>,
    kind: &'static str,
    status: &'static str,
    size: Option<u64>,
    object: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    git_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    resolution: Option<Resolution>,
}

impl InventoryRow {
    fn new(path: &[u8], kind: &'static str, status: &'static str, size: Option<u64>) -> Self {
        let decoded = String::from_utf8_lossy(path);
        let invalid = matches!(decoded, Cow::Owned(_));
        Self {
            path: decoded.into_owned(),
            path_bytes: invalid.then(|| path.to_vec()),
            kind,
            status,
            size,
            object: None,
            git_mode: None,
            reason: invalid.then(|| "path is not valid UTF-8".into()),
            resolution: None,
        }
    }
}

fn native_kind(kind: SourceKind) -> &'static str {
    match kind {
        SourceKind::File { executable: false } => "file",
        SourceKind::File { executable: true } => "executable",
        SourceKind::Directory => "directory",
        SourceKind::Symlink => "symlink",
        SourceKind::Other => "other",
        SourceKind::Unknown => "unknown",
    }
}

fn native_status(status: SourceStatus) -> &'static str {
    match status {
        SourceStatus::Indexed => "indexed",
        SourceStatus::Opaque => "opaque",
        SourceStatus::Unsupported => "unsupported",
        SourceStatus::Excluded => "excluded",
        SourceStatus::Unreadable => "unreadable",
        SourceStatus::Oversized => "oversized",
        SourceStatus::Directory => "directory",
        SourceStatus::Alias => "alias",
    }
}

fn git_rows(
    store: &SqliteStore,
    commit: &Commit,
    root: &Path,
    inventory: &GitSourceInventory,
    prefix: &str,
) -> Result<Vec<InventoryRow>> {
    let indexed = store.container_paths_in_snapshot(&commit.snapshot_id)?;
    let candidates: Vec<_> = inventory
        .entries
        .iter()
        .filter(|(path, entry)| {
            path.starts_with(prefix.as_bytes())
                && matches!(
                    entry.mode,
                    GitSourceMode::File { .. } | GitSourceMode::Symlink
                )
                && std::str::from_utf8(path).is_ok_and(|path| !indexed.contains(path))
        })
        .filter_map(|(path, _)| String::from_utf8(path.clone()).ok())
        .collect();
    let has_ignore = inventory
        .entries
        .get(b".saceignore".as_slice())
        .is_some_and(|entry| matches!(entry.mode, GitSourceMode::File { .. }));
    let ignored = if !candidates.is_empty() && has_ignore {
        let rules = inventory.read_blob(root, b".saceignore", DEFAULT_READ_BYTES)?;
        sace_host::sace_ignored_paths_with_rules(&rules, &candidates)?
    } else {
        BTreeSet::new()
    };
    let links = inventory.read_link_targets(root, LINK_BYTES)?;
    inventory
        .entries
        .iter()
        .filter(|(path, _)| path.starts_with(prefix.as_bytes()))
        .map(|(path, entry)| {
            let name = std::str::from_utf8(path).ok();
            let (kind, mut status) = match entry.mode {
                GitSourceMode::File { executable } => {
                    let status = if name.is_some_and(|path| indexed.contains(path)) {
                        "indexed"
                    } else if entry.size.is_none() {
                        "unreadable"
                    } else {
                        "unindexed"
                    };
                    (native_kind(SourceKind::File { executable }), status)
                }
                GitSourceMode::Directory => ("directory", "directory"),
                GitSourceMode::Symlink => ("symlink", "alias"),
                GitSourceMode::Gitlink => ("gitlink", "unsupported"),
                GitSourceMode::Other(_) => ("other", "unsupported"),
            };
            if status != "indexed" && name.is_some_and(|path| ignored.contains(path)) {
                status = "excluded";
            }
            let mut row = InventoryRow::new(path, kind, status, entry.size);
            row.object = Some(entry.oid.clone());
            row.git_mode = Some(format!("{:06o}", entry.mode.bits()));
            if status == "excluded" {
                row.reason = Some(".saceignore".into());
            }
            if entry.mode == GitSourceMode::Symlink
                && let Some(name) = name
            {
                row.resolution = Some(report_resolution(inventory.resolve_path(name, &links)));
            }
            Ok(row)
        })
        .collect()
}

#[cfg(test)]
mod tests;

fn list(source: &Revision<'_>, prefix: &str, json: bool) -> Result<()> {
    let rows = source.rows(prefix)?;
    let mut out = io::stdout().lock();
    if json {
        serde_json::to_writer_pretty(&mut out, &rows)?;
        writeln!(out)?;
        return Ok(());
    }
    for row in rows {
        write!(out, "{:<11} {:<10} {:?}", row.status, row.kind, row.path)?;
        if let Some(resolution) = row.resolution {
            write!(out, " {resolution:?}")?;
        }
        if let Some(reason) = row.reason {
            write!(out, " {reason:?}")?;
        }
        writeln!(out)?;
    }
    Ok(())
}

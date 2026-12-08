//! Incremental Git → SACE sync, changed-file discovery, provenance restoration, and landed export
//! commit detection.

use crate::{GitBridgeError, GitRev, TempWorktree, plumbing, pr, rev_parse_commit, rev_parse_str};
use sace_engine::slice::{GitChanges, container_meta_eq, parse_name_status_z, same_record};
use sace_engine::{ExportProvenance, LanguageAdapter, ObjectStore, StoreError};
use sace_model::{Commit, CommitId, Container, ContainerId, Snapshot, SymbolId, SymbolVersion};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

mod fresh_delta;
mod ignore;
mod import_batches;
mod indexed;
mod relink;
mod source_revision;
mod sparse;
mod sparse_commit;
mod stable;
mod topology;

pub(crate) use ignore::is_ignore_sync;
pub use ignore::{
    IgnorePaths, IgnoreSyncPlan, IgnoreSyncReport, ignore_policy_message, read_ignore_policy,
};
use relink::{Importers, link_without_deleted};
use sparse_commit::{Rewrite, commit_rewrite};
use stable::previous_with_preserved_links;

pub fn git_changed_files(
    repo: &Path,
    from: &str,
    to: Option<&str>,
) -> Result<GitChanges, GitBridgeError> {
    let from_sha = rev_parse_str(repo, from)?;
    let to_sha = to.map(|to| rev_parse_str(repo, to)).transpose()?;
    // Decoded strictly: a lossy `git()` would turn a non-UTF-8 path into one that does not exist.
    let mut ch = if let Some(to_sha) = &to_sha {
        parse_name_status_z(&pr::git_utf8(
            repo,
            &[
                "diff",
                "--name-status",
                "-z",
                "--no-renames",
                "--relative",
                &from_sha,
                to_sha,
            ],
        )?)
    } else {
        let mut ch = parse_name_status_z(&pr::git_utf8(
            repo,
            &[
                "diff",
                "--name-status",
                "-z",
                "--no-renames",
                "--relative",
                &from_sha,
            ],
        )?);
        let untracked = pr::git_utf8(repo, &["ls-files", "-z", "--others", "--exclude-standard"])?;
        ch.added.extend(
            untracked
                .split('\0')
                .filter(|p| !p.is_empty())
                .map(String::from),
        );
        ch
    };
    if !ch.added.is_empty() || !ch.modified.is_empty() || !ch.deleted.is_empty() {
        let old_links = pr::gitlinks(repo, Some(&from_sha))?;
        let new_links = pr::gitlinks(repo, to_sha.as_deref())?;
        ch.added.retain(|path| !new_links.contains(path));
        ch.deleted.retain(|path| !old_links.contains(path));
        ch.modified.retain(|path| {
            if !new_links.contains(path) {
                return true;
            }
            if !old_links.contains(path) {
                ch.deleted.push(path.clone());
            }
            false
        });
    }
    ch.added.sort();
    ch.added.dedup();
    ch.modified.sort();
    ch.deleted.sort();
    Ok(ch)
}

fn ancestor_attributes_changed(
    repo: &Path,
    from: &str,
    to: &str,
    prefix: &str,
) -> Result<bool, GitBridgeError> {
    let registration = prefix.trim_end_matches('/');
    if registration.is_empty() || from == to {
        return Ok(false);
    }

    // The registration-relative diff omits these files, but Git applies their conversions
    // even to unchanged blobs in the registered directory.
    let mut paths = BTreeSet::from([".gitattributes".to_owned()]);
    paths.extend(
        registration
            .match_indices('/')
            .map(|(end, _)| format!("{}/.gitattributes", &registration[..end])),
    );
    let pathspecs: Vec<_> = paths
        .iter()
        .map(|path| format!(":(top,literal){path}"))
        .collect();
    let mut args = vec![
        "--no-literal-pathspecs",
        "diff",
        "--name-only",
        "-z",
        "--no-relative",
        "--no-renames",
        from,
        to,
        "--",
    ];
    args.extend(pathspecs.iter().map(String::as_str));
    let changed = crate::git_bytes(repo, &args)?;
    Ok(changed
        .split(|byte| *byte == 0)
        .any(|path| std::str::from_utf8(path).is_ok_and(|path| paths.contains(path))))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReport {
    pub git_from: String,
    /// Resolved `to` SHA, or `"WORKTREE"`.
    pub git_to: String,
    pub target_ref: String,
    pub changes: GitChanges,
    /// Changed paths considered for incremental analysis.
    pub reimported_files: Vec<String>,
    /// The adapter needed a clean-tree reconciliation of resolver state.
    #[serde(default)]
    pub reconciled_entire_tree: bool,
    #[serde(default)]
    pub indexed_reconciliation: bool,
    pub containers_written: BTreeSet<ContainerId>,
    pub containers_removed: BTreeSet<ContainerId>,
    pub symbols_written: BTreeSet<SymbolId>,
    /// Written symbols whose canonical version matched a live export receipt and so kept
    /// their exported provenance instead of the fresh `git-sync` stamp (#56).
    #[serde(default)]
    pub provenance_restored: BTreeSet<SymbolId>,
    pub commit: Option<Commit>,
    #[serde(default)]
    pub head_commit_id: CommitId,
    pub snapshot_id: String,
}

impl SyncReport {
    fn pending_pinned_sync(
        expected: &Commit,
        target_ref: &str,
        git_from: String,
        git_to: String,
        changes: GitChanges,
        reimported_files: Vec<String>,
    ) -> Self {
        Self {
            git_from,
            git_to,
            target_ref: target_ref.to_owned(),
            changes,
            reimported_files,
            reconciled_entire_tree: false,
            indexed_reconciliation: false,
            containers_written: BTreeSet::new(),
            containers_removed: BTreeSet::new(),
            symbols_written: BTreeSet::new(),
            provenance_restored: BTreeSet::new(),
            commit: None,
            head_commit_id: expected.commit_id.clone(),
            snapshot_id: expected.snapshot_id.clone(),
        }
    }
}

/// Options for [`sync_from_git_with_options`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncOptions {
    /// Sync onto `target_ref` even when it has local SACE commits the Git baseline `from` does
    /// not contain (re-imported files then overwrite those local same-file edits). Default
    /// `false`: such a sync is refused by the clobber guard.
    pub allow_clobber: bool,
}

/// Fail-closed provenance restoration for [`sync_from_git`] (#56): every live re-imported write
/// whose canonical `(symbol_id, version_hash)` EXACTLY matches an export receipt whose
/// (non-empty) commits all still exist keeps the exported provenance. Anything else (a reviewer's edit on GitHub, a
/// GC'd commit, no receipt) gets the fresh `git-sync` stamp, so a concurrent local edit still
/// raises a real `SymbolConflict`.
fn restorable_provenance(
    store: &dyn ObjectStore,
    writes: &BTreeMap<SymbolId, SymbolVersion>,
) -> Result<BTreeMap<SymbolId, ExportProvenance>, GitBridgeError> {
    let mut out = BTreeMap::new();
    for (sid, sv) in writes {
        if !sv.alive {
            continue;
        }
        let mut canon = sv.clone();
        canon.rehash();
        let Some(prov) = store.lookup_export_provenance(sid, &canon.version_hash)? else {
            continue;
        };
        // `last_commit` must name a live commit; body / meta lineages may be empty (a root
        // import never stamps them) but must otherwise exist too (never a GC'd commit).
        let live = !prov.last_commit.is_empty()
            && [&prov.body_commit, &prov.meta_commit, &prov.last_commit]
                .iter()
                .all(|c| c.is_empty() || store.get_commit(c).is_ok());
        if live {
            out.insert(sid.clone(), prov);
        }
    }
    Ok(out)
}

/// Incremental Git → SACE sync.
///
/// Diffs `from..to` (or `from..working tree`), re-imports ONLY added/modified files through
/// [`LanguageAdapter::import_files`], tombstones symbols of deleted files and symbols that
/// vanished from modified files, and commits the result onto `target_ref`. Symbols whose
/// re-imported record is identical keep their existing record (provenance, `sym_ver`). If
/// `target_ref` does not exist yet it is forked from `parent_ref`.
///
/// Equivalent to [`sync_from_git_with_options`] with [`SyncOptions::default`]: the clobber guard
/// refuses to sync onto a `target_ref` that carries local SACE commits beyond the Git baseline.
pub fn sync_from_git(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    repo: &Path,
    from: &str,
    to: Option<&str>,
    target_ref: &str,
    parent_ref: Option<&str>,
) -> Result<SyncReport, GitBridgeError> {
    sync_from_git_with_options(
        store,
        adapter,
        repo,
        from,
        to,
        target_ref,
        parent_ref,
        SyncOptions::default(),
    )
}

/// Clobber guard (#55): `Err` when `target_ref` exists and its HEAD is neither the SACE commit
/// recorded for Git baseline `from_sha` (via `target_ref`'s cursor or [`ObjectStore::resolve_git_sha`])
/// nor one of its ancestors, i.e. `target_ref` has local SACE commits a re-import of the changed
/// files would silently overwrite. Unknown baselines (nothing recorded) are not judged.
fn clobber_guard(
    store: &dyn ObjectStore,
    target_ref: &str,
    from_sha: &str,
) -> Result<(), GitBridgeError> {
    let Ok(head) = store.get_ref(target_ref) else {
        return Ok(());
    };
    let mut baselines: Vec<CommitId> = Vec::new();
    if let Some((sha, cid)) = store.get_git_ref_cursor(target_ref)?
        && sha.eq_ignore_ascii_case(from_sha)
    {
        baselines.push(cid);
    }
    if let Some(cid) = store.resolve_git_sha(from_sha)? {
        baselines.push(cid);
    }
    if baselines.is_empty()
        || baselines
            .iter()
            .any(|b| *b == head || store.ancestors(b).is_ok_and(|a| a.contains(&head)))
    {
        return Ok(());
    }
    Err(GitBridgeError::Invalid(format!(
        "refusing to sync Git {from_sha} onto SACE ref `{target_ref}`: its HEAD {head} has local \
         SACE commits that are not part of that Git baseline, and re-importing the changed files \
         would overwrite their same-file edits. Sync onto a tracking ref instead (e.g. \
         `origin-main`) and merge it, use `pull_from_git` (does both), or pass \
         `allow_clobber: true` to overwrite deliberately"
    )))
}

/// A sync to a Git commit reads from an isolated checkout or a Git slice index.
fn import_source(
    repo: &Path,
    to_sha: Option<&str>,
    has_index: bool,
) -> Result<(PathBuf, Option<TempWorktree>), GitBridgeError> {
    let Some(sha) = to_sha.filter(|_| !has_index) else {
        return Ok((repo.to_path_buf(), None));
    };
    let (root, guard) = detached_import_source(repo, sha)?;
    Ok((root, Some(guard)))
}

fn detached_import_source(
    repo: &Path,
    sha: &str,
) -> Result<(PathBuf, TempWorktree), GitBridgeError> {
    let prefix = pr::git_line(repo, &["rev-parse", "--show-prefix"])?;
    // Match the registered checkout's conversion, including worktree-local config.
    // Checkout discovery must use the same filesystem rules as the registered directory.
    let workspace = sace_host::ScratchDir::create_in(repo, ".sace-sync")?;
    let mut conversion = pr::line_ending_config(repo);
    conversion.extend([
        format!("core.hooksPath={}", workspace.path().display()),
        "core.sparseCheckout=false".to_owned(),
    ]);
    let worktree = TempWorktree::add_in(repo, workspace, &["--detach", sha], &conversion)?;
    Ok((worktree.dir.join(prefix), worktree))
}

fn import_pinned_local_edit(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    repo: &Path,
    revision: &str,
    prefix: &str,
    snapshot: &str,
    paths: &[String],
) -> Result<Option<(Snapshot, Snapshot)>, GitBridgeError> {
    let import = || {
        let index = plumbing::SliceIndex::new(repo, prefix, revision)?;
        if !index.ignored_import_paths(paths)?.is_empty() {
            return Ok(Snapshot::default());
        }
        import_batches::import_batches(
            paths,
            |path| index.import_source_len(path),
            |paths, source_bytes| index.import_files(adapter, paths, source_bytes),
        )
    };
    let Ok(mut partial) = import() else {
        return Ok(None);
    };
    let previous = previous_with_preserved_links(store, adapter, snapshot, paths, &mut partial)?;
    Ok(previous.map(|previous| (previous, partial)))
}

/// The SACE head to sync onto, forking `target_ref` from `parent_ref` when it does not exist.
/// Its snapshot must exist (checked in O(1)) but is only loaded once the sync is known to touch
/// something.
fn sync_head(
    store: &mut dyn ObjectStore,
    target_ref: &str,
    parent_ref: Option<&str>,
) -> Result<Commit, GitBridgeError> {
    let expected = if let Ok(cid) = store.get_ref(target_ref) {
        store.get_commit(&cid)?
    } else {
        let parent = parent_ref.ok_or_else(|| {
            GitBridgeError::Invalid(format!(
                "SACE ref `{target_ref}` does not exist; pass parent_ref to fork it"
            ))
        })?;
        let pc = store.get_commit(&store.get_ref(parent)?)?;
        if !store.has_snapshot(&pc.snapshot_id) {
            return Err(StoreError::SnapshotNotFound(pc.snapshot_id).into());
        }
        store.cas_ref(target_ref, None, pc.commit_id.clone())?;
        pc
    };
    if !store.has_snapshot(&expected.snapshot_id) {
        return Err(StoreError::SnapshotNotFound(expected.snapshot_id).into());
    }
    Ok(expected)
}

/// Refuse an imported container whose id already belongs to a different, surviving path.
fn check_container_owners(
    head: &Snapshot,
    partial: &Snapshot,
    changes: &GitChanges,
) -> Result<(), GitBridgeError> {
    for container in partial.containers.values() {
        if let Some(previous) = head.containers.get(&container.container_id)
            && previous.path_meta != container.path_meta
            && changes.deleted.binary_search(&previous.path_meta).is_err()
        {
            return Err(GitBridgeError::Invalid(format!(
                "imported container `{}` for `{}` already belongs to `{}`",
                container.container_id, container.path_meta, previous.path_meta
            )));
        }
    }
    Ok(())
}

/// `(head containers this sync replaces or retires, those it retires)`. Graph deletions include
/// paths explicitly excluded by policy and paths the pinned import can no longer represent.
fn replaced_containers(
    head: &Snapshot,
    partial: &Snapshot,
    changes: &GitChanges,
) -> (BTreeSet<ContainerId>, BTreeSet<ContainerId>) {
    let paths: BTreeSet<&str> = changes
        .deleted
        .iter()
        .map(String::as_str)
        .chain(partial.containers.values().map(|c| c.path_meta.as_str()))
        .collect();
    let replaced: BTreeSet<ContainerId> = head
        .containers
        .values()
        .filter(|container| paths.contains(container.path_meta.as_str()))
        .map(|container| container.container_id.clone())
        .collect();
    let removed = replaced
        .iter()
        .filter(|id| !partial.containers.contains_key(*id))
        .cloned()
        .collect();
    (replaced, removed)
}

/// Live members of the replaced containers that the re-import no longer produces.
fn retired_symbols(
    head: &Snapshot,
    replaced: &BTreeSet<ContainerId>,
    partial: &Snapshot,
) -> BTreeSet<SymbolId> {
    replaced
        .iter()
        .filter_map(|id| head.containers.get(id))
        .flat_map(|container| &container.members)
        .filter_map(|id| head.symbols.get(id))
        .filter(|symbol| symbol.alive && !partial.symbols.contains_key(&symbol.symbol_id))
        .map(|symbol| symbol.symbol_id.clone())
        .collect()
}

/// The records the sync rewrites: a tombstone per retired symbol, plus every re-imported symbol
/// and container that differs from `head`.
fn changed_records(
    head: &Snapshot,
    partial: &Snapshot,
    retired: &BTreeSet<SymbolId>,
) -> (
    BTreeMap<SymbolId, SymbolVersion>,
    BTreeMap<ContainerId, Container>,
) {
    let mut writes: BTreeMap<SymbolId, SymbolVersion> = retired
        .iter()
        .filter_map(|id| head.symbols.get(id))
        .map(|symbol| (symbol.symbol_id.clone(), symbol.deleted()))
        .collect();
    for (sid, sv) in &partial.symbols {
        match head.symbols.get(sid) {
            Some(existing)
                if same_record(existing, sv) && existing.source_line == sv.source_line => {}
            _ => {
                writes.insert(sid.clone(), sv.clone());
            }
        }
    }
    let containers = partial
        .containers
        .iter()
        .filter(|(cid, c)| {
            head.containers
                .get(*cid)
                .is_none_or(|h| h.members != c.members || !container_meta_eq(h, c))
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    (writes, containers)
}

/// [`sync_from_git`] with explicit [`SyncOptions`].
///
/// Diffs with no graph changes can use the HEAD commit record alone. An adapter that certifies
/// unchanged resolution inputs can link same-path edits using only the affected containers.
#[expect(
    clippy::too_many_arguments,
    reason = "sync_from_git's argument tuple plus its options; mirrors the SGP tool parameters"
)]
pub fn sync_from_git_with_options(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    repo: &Path,
    from: &str,
    to: Option<&str>,
    target_ref: &str,
    parent_ref: Option<&str>,
    options: SyncOptions,
) -> Result<SyncReport, GitBridgeError> {
    sync_git_sources(
        store,
        adapter,
        (repo, None),
        from,
        to,
        target_ref,
        parent_ref,
        options,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal variant of sync_from_git_with_options"
)]
pub(crate) fn sync_git_sources(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    (repo, index): (&Path, Option<&plumbing::SliceIndex>),
    from: &str,
    to: Option<&str>,
    target_ref: &str,
    parent_ref: Option<&str>,
    options: SyncOptions,
) -> Result<SyncReport, GitBridgeError> {
    // @sace-calls import_source
    // @sace-calls sync_head
    // @sace-calls check_container_owners
    // @sace-calls replaced_containers
    // @sace-calls retired_symbols
    // @sace-calls changed_records
    // @sace-calls find
    // @sace-calls lend
    // @sace-calls is_empty
    // @sace-calls reclaim
    // @sace-calls link_without_deleted
    let repo = sace_host::canonical_plain(repo)?;
    // #234: both revisions are validated before they reach `git` (never an option like `--all`).
    let from = GitRev::new(from)?;
    let to = to.map(GitRev::new).transpose()?;
    let from_sha = rev_parse_commit(&repo, &from)?;
    let to_sha = to
        .as_ref()
        .map(|t| rev_parse_commit(&repo, t))
        .transpose()?;
    if !options.allow_clobber {
        clobber_guard(store, target_ref, &from_sha)?;
    }
    let changes = git_changed_files(&repo, &from_sha, to_sha.as_deref())?;

    let expected = sync_head(store, target_ref, parent_ref)?;
    let source_prefix = if let Some(index) = index {
        to_sha
            .as_deref()
            .and_then(|sha| index.exact_source_prefix(sha))
            .map(str::to_owned)
    } else if to_sha.is_some() {
        crate::git_show_prefix(&repo)
    } else {
        None
    };
    let checkout_prefix = if options.allow_clobber {
        None
    } else {
        store
            .git_checkout_provenance(&expected.commit_id)?
            .filter(|(sha, prefix)| sha == &from_sha && source_prefix.as_ref() == Some(prefix))
            .map(|(_, prefix)| prefix)
    };

    let mut reimport: Vec<String> = changes
        .added
        .iter()
        .chain(changes.modified.iter())
        .cloned()
        .collect();
    let touches_encoding = reimport
        .iter()
        .chain(&changes.deleted)
        .any(|path| path == sace_host::SOURCE_ENCODINGS_PATH);
    let encoding_changed = if touches_encoding {
        source_revision::encoding_changes(&repo, &repo, &from_sha, to_sha.as_deref())?
    } else {
        BTreeSet::new()
    };
    reimport.extend(encoding_changed.iter().cloned());
    reimport.sort();
    reimport.dedup();
    if let (Some(revision), Some(prefix)) = (to_sha.as_deref(), checkout_prefix.as_deref())
        && ancestor_attributes_changed(&repo, &from_sha, revision, prefix)?
    {
        let (root, _checkout) = detached_import_source(&repo, revision)?;
        let mut report = SyncReport::pending_pinned_sync(
            &expected,
            target_ref,
            from_sha,
            revision.to_owned(),
            changes,
            reimport,
        );
        report.reconciled_entire_tree = true;
        return topology::reconcile(store, adapter, (&repo, &root), &expected, prefix, report);
    }
    let pinned_edit = if index.is_none()
        && reimport.len() == 1
        && changes.added.is_empty()
        && changes.deleted.is_empty()
        && !touches_encoding
        && !indexed::source_policy_changed(&changes)
        && store.supports_delta_commit()
        && let (Some(revision), Some(prefix)) = (&to_sha, &checkout_prefix)
    {
        import_pinned_local_edit(
            store,
            adapter,
            &repo,
            revision,
            prefix,
            &expected.snapshot_id,
            &reimport,
        )?
    } else {
        None
    };
    let has_changes = !reimport.is_empty() || !changes.deleted.is_empty();
    let checkout = to_sha
        .as_deref()
        .filter(|_| has_changes && pinned_edit.is_none());
    let sparse = if index.is_none()
        && store.supports_delta_commit()
        && adapter.supports_sparse_indexed_import()
        && !indexed::source_policy_changed(&changes)
        && let (Some(revision), Some(prefix)) = (checkout, checkout_prefix.as_deref())
    {
        sparse::SparseCheckout::prepare(&repo, revision, prefix, &reimport, adapter)
    } else {
        None
    };
    let (sparse_checkout, sparse_inventory) = sparse
        .map_or((None, None), |(checkout, inventory)| {
            (Some(checkout), Some(inventory))
        });
    let (import_root, worktree_guard) = if let Some(sparse) = &sparse_checkout {
        (sparse.root().to_path_buf(), None)
    } else {
        import_source(&repo, checkout, index.is_some())?
    };
    let early_edit = pinned_edit.is_some();
    let worktree_sources = if !early_edit && !reimport.is_empty() && index.is_none() {
        Some(import_batches::WorktreeSources::new(
            &import_root,
            &reimport,
        )?)
    } else {
        None
    };
    let index_ignored = index
        .map(|index| index.ignored_import_paths(&reimport))
        .transpose()?
        .unwrap_or_default();
    let (early_previous, mut partial) = if let Some((previous, partial)) = pinned_edit {
        (Some(previous), partial)
    } else {
        (
            None,
            import_batches::import_batches(
                &reimport,
                |path| {
                    if let Some(index) = index {
                        if index_ignored.contains(path) {
                            Ok(None)
                        } else {
                            index.import_source_len(path)
                        }
                    } else if let Some(sources) = &worktree_sources {
                        sources.source_len(path)
                    } else {
                        Ok(None)
                    }
                },
                |paths, source_bytes| match index {
                    Some(index) => index.import_files(adapter, paths, source_bytes),
                    None => adapter
                        .import_files(&import_root.to_string_lossy(), paths)
                        .map_err(GitBridgeError::Adapter),
                },
            )?,
        )
    };
    let mut retirement_candidates = index_ignored;
    retirement_candidates.extend(
        worktree_sources
            .iter()
            .flat_map(import_batches::WorktreeSources::excluded_by_policy)
            .cloned(),
    );
    if checkout_prefix.is_some() && !changes.modified.is_empty() {
        // A snapshot bound to a pinned Git revision must match a fresh import.
        let imported: BTreeSet<_> = partial
            .containers
            .values()
            .map(|container| container.path_meta.as_str())
            .collect();
        retirement_candidates.extend(
            changes
                .modified
                .iter()
                .filter(|path| !imported.contains(path.as_str()))
                .cloned(),
        );
    }
    let retired_paths = if retirement_candidates.is_empty() {
        BTreeSet::new()
    } else {
        store
            .container_ids_for_paths_in_snapshot(&expected.snapshot_id, &retirement_candidates)?
            .into_keys()
            .collect()
    };
    let previous = if early_previous.is_some() {
        early_previous
    } else if changes.added.is_empty() && changes.deleted.is_empty() && !touches_encoding {
        previous_with_preserved_links(
            store,
            adapter,
            &expected.snapshot_id,
            &reimport,
            &mut partial,
        )?
    } else {
        None
    };
    let link_changes = if previous.is_none() {
        let touched: Vec<_> = reimport.iter().chain(&changes.deleted).cloned().collect();
        source_revision::link_changes(&repo, &from_sha, to_sha.as_deref(), &touched)?
    } else {
        source_revision::LinkChanges::default()
    };
    let resolver_changed = previous.is_none()
        && (indexed::source_policy_changed(&changes)
            || link_changes.changed
            || reimport
                .iter()
                .chain(&changes.deleted)
                .any(|path| adapter.is_import_resolution_input(path)));

    // A new tracked path can resolve a previously broken Markdown link.
    if partial.containers.is_empty()
        && partial.symbols.is_empty()
        && (changes.added.is_empty() || checkout_prefix.is_none())
        && changes.deleted.is_empty()
        && !resolver_changed
        && encoding_changed.is_empty()
        && retired_paths.is_empty()
    {
        let commit = source_revision::commit_source_revision(
            store,
            &expected,
            target_ref,
            &from_sha,
            to_sha.as_deref(),
            checkout_prefix.as_deref(),
        )?;
        if let (Some(revision), Some(prefix)) = (&to_sha, &checkout_prefix)
            && revision != &from_sha
        {
            indexed::inherit_semantics(store, revision, &from_sha, prefix);
        }
        return Ok(SyncReport {
            git_from: from_sha,
            git_to: to_sha.unwrap_or_else(|| "WORKTREE".into()),
            target_ref: target_ref.to_string(),
            changes,
            reimported_files: reimport,
            reconciled_entire_tree: false,
            indexed_reconciliation: false,
            containers_written: BTreeSet::new(),
            containers_removed: BTreeSet::new(),
            symbols_written: BTreeSet::new(),
            provenance_restored: BTreeSet::new(),
            head_commit_id: commit.as_ref().map_or_else(
                || expected.commit_id.clone(),
                |commit| commit.commit_id.clone(),
            ),
            commit,
            snapshot_id: expected.snapshot_id,
        });
    }
    let mut graph_changes = changes.clone();
    graph_changes.deleted.extend(retired_paths);
    if !link_changes.replacements.is_empty() {
        partial
            .containers
            .retain(|_, container| !link_changes.replacements.contains(&container.path_meta));
        partial
            .symbols
            .retain(|_, symbol| partial.containers.contains_key(&symbol.container_id));
        graph_changes.deleted.extend(link_changes.replacements);
    }

    let imported_paths: BTreeSet<&str> = partial
        .containers
        .values()
        .map(|c| c.path_meta.as_str())
        .collect();
    graph_changes.deleted.extend(
        encoding_changed
            .into_iter()
            .filter(|path| !imported_paths.contains(path.as_str())),
    );
    graph_changes.deleted.sort();
    graph_changes.deleted.dedup();
    if previous.is_none()
        && index.is_none()
        && let Some(revision) = &to_sha
        && store.supports_delta_commit()
        && let Some(prefix) = checkout_prefix.as_deref()
    {
        let report = SyncReport::pending_pinned_sync(
            &expected,
            target_ref,
            from_sha.clone(),
            revision.clone(),
            changes.clone(),
            reimport.clone(),
        );
        if let Some(report) = indexed::reconcile(
            store,
            adapter,
            indexed::IndexedSync {
                repo: &repo,
                target_root: &import_root,
                expected: &expected,
                prefix,
                graph_changes: &graph_changes,
            },
            partial,
            report.clone(),
            sparse_inventory,
        )? {
            return Ok(report);
        }
        // An adapter can declare its filesystem inputs but still require a full graph rebuild
        // for this change. Its whole-tree import must run against a complete pinned checkout.
        let full = sparse_checkout
            .is_some()
            .then(|| detached_import_source(&repo, revision))
            .transpose()?;
        let reconcile_root = full
            .as_ref()
            .map_or(import_root.as_path(), |(root, _)| root);
        return topology::reconcile(
            store,
            adapter,
            (&repo, reconcile_root),
            &expected,
            prefix,
            SyncReport {
                reconciled_entire_tree: true,
                ..report
            },
        );
    }
    let full_previous = previous.is_none();
    let mut head_snap = match previous {
        Some(previous) => previous,
        None => store.get_snapshot(&expected.snapshot_id)?,
    };
    let inherit = |store: &mut dyn ObjectStore| {
        if !full_previous
            && let (Some(revision), Some(prefix)) = (&to_sha, &checkout_prefix)
            && revision != &from_sha
        {
            indexed::inherit_semantics(store, revision, &from_sha, prefix);
        }
    };
    check_container_owners(&head_snap, &partial, &graph_changes)?;
    let (old_ctrs, removed_containers) = replaced_containers(&head_snap, &partial, &graph_changes);
    let retired = retired_symbols(&head_snap, &old_ctrs, &partial);
    let (relinked, linked_containers) = if full_previous {
        let mut importers = Importers::find(&head_snap, &old_ctrs, &retired);
        importers.include_dep_order_users(&head_snap, &removed_containers);
        // An unresolved import has no reverse edge. A newly visible module can also
        // take precedence over a previously resolved path.
        if resolver_changed || !graph_changes.added.is_empty() {
            importers.include_all_live(&head_snap, &old_ctrs);
        }
        importers.lend(&head_snap, &mut partial);
        if !reimport.is_empty() || !importers.is_empty() {
            let link = || {
                link_without_deleted(
                    adapter,
                    &mut head_snap,
                    &graph_changes.deleted,
                    &mut partial,
                    &import_root,
                )
            };
            let aliases = if let Some(revision) = &to_sha {
                crate::git_source_aliases(&repo, revision, &import_root)?
            } else {
                sace_host::WorkspaceDiscovery::new(import_root.clone())
                    .git_worktree_inventory()
                    .map_err(GitBridgeError::Adapter)?
                    .source_aliases()
            };
            sace_host::with_source_aliases(aliases, link)?;
        }
        let linked_containers = importers.linked_containers(&head_snap, &partial);
        let relinked = importers.reclaim(&head_snap, &mut partial, &retired);
        (relinked, linked_containers)
    } else {
        (BTreeMap::new(), BTreeMap::new())
    };
    drop(worktree_guard);
    let (mut writes, mut containers) = changed_records(&head_snap, &partial, &retired);
    containers.extend(linked_containers);

    let mut report = SyncReport {
        git_from: from_sha.clone(),
        git_to: to_sha.clone().unwrap_or_else(|| "WORKTREE".into()),
        target_ref: target_ref.to_string(),
        changes,
        reimported_files: reimport,
        reconciled_entire_tree: false,
        indexed_reconciliation: false,
        containers_written: containers.keys().cloned().collect(),
        containers_removed: removed_containers.clone(),
        symbols_written: writes.keys().cloned().collect(),
        provenance_restored: BTreeSet::new(),
        commit: None,
        head_commit_id: expected.commit_id.clone(),
        snapshot_id: head_snap.snapshot_id.clone(),
    };
    if writes.is_empty()
        && relinked.is_empty()
        && containers.is_empty()
        && removed_containers.is_empty()
    {
        report.commit = source_revision::commit_source_revision(
            store,
            &expected,
            target_ref,
            &from_sha,
            to_sha.as_deref(),
            checkout_prefix.as_deref(),
        )?;
        if let Some(commit) = &report.commit {
            report.head_commit_id.clone_from(&commit.commit_id);
        }
        inherit(store);
        return Ok(report);
    }
    // Restore provenance BEFORE adding re-linked symbols: their canonical version still matches
    // an old export receipt, which would let the stale edge win the next merge.
    let restored = restorable_provenance(store, &writes)?;
    writes.extend(relinked);
    report.symbols_written = writes.keys().cloned().collect();
    let agent = format!("git-sync:{}", report.git_to);
    let commit = commit_rewrite(
        store,
        &Rewrite {
            target_ref,
            expected: &expected,
            previous: &head_snap,
            full_previous,
            writes: &writes,
            containers: &containers,
            removed_containers: &removed_containers,
            restored: &restored,
            agent: &agent,
            message: None,
            git_sha: to_sha.as_deref(),
            git_prefix: checkout_prefix.as_deref(),
        },
    )?;
    report.provenance_restored = restored.into_keys().collect();
    inherit(store);
    report.snapshot_id.clone_from(&commit.snapshot_id);
    report.head_commit_id.clone_from(&commit.commit_id);
    report.commit = Some(commit);
    Ok(report)
}

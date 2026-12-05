//! Incremental Git → SACE sync, changed-file discovery, provenance restoration, and landed export
//! commit detection.

use crate::{
    GitBridgeError, GitRev, TempWorktree, git_ok, plumbing, pr, rev_parse_commit, rev_parse_str,
};
use sace_engine::slice::{GitChanges, container_meta_eq, parse_name_status_z, same_record};
use sace_engine::{ExportProvenance, LanguageAdapter, ObjectStore, StoreError, apply_overlay};
use sace_model::{Commit, CommitId, Container, ContainerId, Snapshot, SymbolId, SymbolVersion};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncReport {
    pub git_from: String,
    /// Resolved `to` SHA, or `"WORKTREE"`.
    pub git_to: String,
    pub target_ref: String,
    pub changes: GitChanges,
    /// Files actually handed to the adapter for re-import.
    pub reimported_files: Vec<String>,
    pub containers_written: BTreeSet<ContainerId>,
    pub containers_removed: BTreeSet<ContainerId>,
    pub symbols_written: BTreeSet<SymbolId>,
    /// Written symbols whose canonical version matched a live export receipt and so kept
    /// their exported provenance instead of the fresh `git-sync` stamp (#56).
    #[serde(default)]
    pub provenance_restored: BTreeSet<SymbolId>,
    pub commit: Option<Commit>,
    pub snapshot_id: String,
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

/// Commit `writes` + replaced/removed containers on top of `head` (same provenance stamping and
/// `sym_ver` bump as `CommitEngine::commit`, so open transactions see a write conflict).
#[expect(
    clippy::too_many_arguments,
    reason = "internal commit builder taking the exact provenance tuple sync_from_git computed"
)]
fn commit_rewrite(
    store: &mut dyn ObjectStore,
    target_ref: &str,
    expected: &Commit,
    head_snap: &Snapshot,
    writes: &BTreeMap<SymbolId, SymbolVersion>,
    containers: &BTreeMap<ContainerId, Container>,
    removed_containers: &BTreeSet<ContainerId>,
    restored: &BTreeMap<SymbolId, ExportProvenance>,
    agent: &str,
    git_sha: Option<&str>,
) -> Result<Commit, GitBridgeError> {
    let mut base = head_snap.clone();
    for cid in removed_containers {
        base.containers.remove(cid);
    }
    for (cid, c) in containers {
        base.containers.insert(cid.clone(), c.clone());
    }
    let touched: BTreeSet<ContainerId> = containers.keys().cloned().collect();
    let empty = BTreeMap::new();
    let written: BTreeSet<SymbolId> = writes.keys().cloned().collect();
    let mut provisional = apply_overlay(&base, writes, &empty, &touched, expected.seq + 1, None);
    let landed = if git_sha.is_some() {
        landed_export_commits(store, expected, &provisional, restored)?
    } else {
        Vec::new()
    };
    let mut parents = vec![expected.commit_id.clone()];
    let mut max_seq = expected.seq;
    for parent in landed {
        max_seq = max_seq.max(parent.seq);
        parents.push(parent.commit_id);
    }
    let next_seq = max_seq + 1;
    if max_seq != expected.seq {
        for id in &touched {
            if let Some(container) = provisional.containers.get_mut(id) {
                container.order_ver = next_seq;
                container.rehash();
            }
        }
        provisional.compute_id();
    }
    let provisional_commit = Commit::new(
        parents,
        provisional.snapshot_id.clone(),
        agent,
        next_seq,
        written,
    );
    let mut final_snap = apply_overlay(
        &base,
        writes,
        &empty,
        &touched,
        next_seq,
        Some(&provisional_commit.commit_id),
    );
    // #56: exact round-trips of an exported version keep their export provenance (never part of
    // `version_hash` or the snapshot id, so the snapshot id is unchanged).
    for (sid, prov) in restored {
        if let Some(sv) = final_snap.symbols.get_mut(sid) {
            sv.body_commit.clone_from(&prov.body_commit);
            sv.meta_commit.clone_from(&prov.meta_commit);
            sv.last_commit.clone_from(&prov.last_commit);
        }
    }
    // O(k) delta commit onto `expected` (#79): only the rewritten symbols / containers reach the
    // store, so `SqliteStore` advances its HEAD indexes instead of rebuilding them. With a Git
    // SHA the commit, the ref CAS, `git_sha -> commit` and the cursor of `target_ref` land in ONE
    // store transaction (#246): a lost CAS or a crash leaves none of them behind.
    Ok(sace_engine::store::commit_snapshot_onto_recording_git(
        store,
        target_ref,
        Some((expected, head_snap)),
        final_snap,
        provisional_commit,
        git_sha,
    )?)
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

/// [`sync_from_git`] with explicit [`SyncOptions`].
///
/// The full HEAD snapshot is loaded only once the sync is known to touch something: a diff that
/// re-imports nothing (or only files no adapter imports) and deletes nothing returns from the
/// commit record alone, without reading a single symbol (#220 M8).
#[expect(
    clippy::too_many_arguments,
    reason = "sync_from_git's argument tuple plus its options; mirrors the MCP tool parameters"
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

    // Where to read `to` file contents from: the repo itself when it already sits at `to` with a
    // clean tree under the import root, else a temporary detached worktree.
    let mut worktree_guard: Option<TempWorktree> = None;
    let import_root: PathBuf = match &to_sha {
        None => repo.clone(),
        Some(_) if index.is_some() => repo.clone(),
        Some(sha) => {
            let head = rev_parse_str(&repo, "HEAD").ok();
            let clean = git_ok(&repo, &["diff", "--quiet", "HEAD", "--", "."]);
            if head.as_deref() == Some(sha.as_str()) && clean {
                repo.clone()
            } else {
                let prefix = pr::git_line(&repo, &["rev-parse", "--show-prefix"])?;
                // Match the registered checkout's conversion, including worktree-local config.
                let wt = TempWorktree::add(
                    &repo,
                    "sync",
                    &["--detach", sha],
                    &pr::line_ending_config(&repo),
                )?;
                let root = wt.dir.join(prefix);
                worktree_guard = Some(wt);
                root
            }
        }
    };

    // Resolve the SACE head we sync onto. Its snapshot must exist (checked in O(1)), but is only
    // loaded below once the sync is known to touch something.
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

    let mut reimport: Vec<String> = changes
        .added
        .iter()
        .chain(changes.modified.iter())
        .cloned()
        .collect();
    reimport.sort();
    let mut partial = if reimport.is_empty() {
        Snapshot::default()
    } else if let Some(index) = index {
        index.import_files(adapter, &reimport)?
    } else {
        adapter
            .import_files(&import_root.to_string_lossy(), &reimport)
            .map_err(GitBridgeError::Adapter)?
    };
    // Nothing imported and nothing deleted: no container is replaced or retired and no symbol is
    // written, so the sync is a no-op whatever HEAD holds. Answer without loading it.
    if partial.containers.is_empty() && partial.symbols.is_empty() && changes.deleted.is_empty() {
        return Ok(SyncReport {
            git_from: from_sha,
            git_to: to_sha.unwrap_or_else(|| "WORKTREE".into()),
            target_ref: target_ref.to_string(),
            changes,
            reimported_files: reimport,
            containers_written: BTreeSet::new(),
            containers_removed: BTreeSet::new(),
            symbols_written: BTreeSet::new(),
            provenance_restored: BTreeSet::new(),
            commit: None,
            snapshot_id: expected.snapshot_id,
        });
    }
    let head_snap = store.get_snapshot(&expected.snapshot_id)?;
    if !reimport.is_empty() {
        for container in partial.containers.values() {
            if let Some(previous) = head_snap.containers.get(&container.container_id)
                && previous.path_meta != container.path_meta
                && changes.deleted.binary_search(&previous.path_meta).is_err()
            {
                return Err(GitBridgeError::Invalid(format!(
                    "imported container `{}` for `{}` already belongs to `{}`",
                    container.container_id, container.path_meta, previous.path_meta
                )));
            }
        }
        // Deletions and moves must be reflected in the resolver view before linking.
        let mut context = Cow::Borrowed(&head_snap);
        if !changes.deleted.is_empty() {
            let deleted: BTreeSet<&str> = changes.deleted.iter().map(String::as_str).collect();
            let context = context.to_mut();
            context
                .containers
                .retain(|_, container| !deleted.contains(container.path_meta.as_str()));
            context
                .symbols
                .retain(|_, symbol| context.containers.contains_key(&symbol.container_id));
        }
        adapter
            .link_partial_import_at(&context, &mut partial, Some(&import_root))
            .map_err(GitBridgeError::Adapter)?;
    }
    drop(worktree_guard);

    let path_to_ctr: BTreeMap<&str, &ContainerId> = head_snap
        .containers
        .values()
        .map(|c| (c.path_meta.as_str(), &c.container_id))
        .collect();
    // A modified file may be absent from a sparse checkout or unsupported by its adapter.
    // Only a Git deletion or a successfully imported replacement retires the old container.
    let replaced_paths: BTreeSet<&str> = changes
        .deleted
        .iter()
        .map(String::as_str)
        .chain(partial.containers.values().map(|c| c.path_meta.as_str()))
        .collect();
    let imported_ctrs: BTreeSet<&ContainerId> = partial.containers.keys().collect();
    let mut removed_containers: BTreeSet<ContainerId> = BTreeSet::new();
    let mut old_ctrs: BTreeSet<ContainerId> = BTreeSet::new();
    for p in &replaced_paths {
        if let Some(cid) = path_to_ctr.get(p) {
            old_ctrs.insert((*cid).clone());
            if !imported_ctrs.contains(cid) {
                removed_containers.insert((*cid).clone());
            }
        }
    }

    // Tombstone symbols the re-import no longer produces by visiting the affected containers.
    let mut writes: BTreeMap<SymbolId, SymbolVersion> = old_ctrs
        .iter()
        .filter_map(|id| head_snap.containers.get(id))
        .flat_map(|container| &container.members)
        .filter_map(|id| head_snap.symbols.get(id))
        .filter(|symbol| symbol.alive && !partial.symbols.contains_key(&symbol.symbol_id))
        .map(|symbol| (symbol.symbol_id.clone(), symbol.deleted()))
        .collect();
    for (sid, sv) in &partial.symbols {
        match head_snap.symbols.get(sid) {
            Some(existing) if same_record(existing, sv) => {}
            _ => {
                writes.insert(sid.clone(), sv.clone());
            }
        }
    }
    let containers: BTreeMap<ContainerId, Container> = partial
        .containers
        .iter()
        .filter(|(cid, c)| {
            head_snap
                .containers
                .get(*cid)
                .is_none_or(|h| h.members != c.members || !container_meta_eq(h, c))
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    let mut report = SyncReport {
        git_from: from_sha.clone(),
        git_to: to_sha.clone().unwrap_or_else(|| "WORKTREE".into()),
        target_ref: target_ref.to_string(),
        changes,
        reimported_files: reimport,
        containers_written: containers.keys().cloned().collect(),
        containers_removed: removed_containers.clone(),
        symbols_written: writes.keys().cloned().collect(),
        provenance_restored: BTreeSet::new(),
        commit: None,
        snapshot_id: head_snap.snapshot_id.clone(),
    };
    if writes.is_empty() && containers.is_empty() && removed_containers.is_empty() {
        return Ok(report);
    }
    let restored = restorable_provenance(store, &writes)?;
    let agent = format!("git-sync:{}", report.git_to);
    let commit = commit_rewrite(
        store,
        target_ref,
        &expected,
        &head_snap,
        &writes,
        &containers,
        &removed_containers,
        &restored,
        &agent,
        to_sha.as_deref(),
    )?;
    report.provenance_restored = restored.into_keys().collect();
    report.snapshot_id.clone_from(&commit.snapshot_id);
    report.commit = Some(commit);
    Ok(report)
}

/// Compare projected records, ignoring version counters and provenance. A dead symbol and
/// an absent symbol both project as an absence.
fn export_delta_is_present(base: &Snapshot, exported: &Snapshot, incoming: &Snapshot) -> bool {
    let same_symbol = |a: Option<&SymbolVersion>, b: Option<&SymbolVersion>| match (
        a.filter(|sv| sv.alive),
        b.filter(|sv| sv.alive),
    ) {
        (Some(a), Some(b)) => same_record(a, b),
        (None, None) => true,
        _ => false,
    };
    let same_container = |a: Option<&Container>, b: Option<&Container>| match (a, b) {
        (Some(a), Some(b)) => a.members == b.members && container_meta_eq(a, b),
        (None, None) => true,
        _ => false,
    };
    base.symbols
        .keys()
        .chain(exported.symbols.keys())
        .all(|id| {
            let version = exported.symbols.get(id);
            same_symbol(base.symbols.get(id), version)
                || same_symbol(incoming.symbols.get(id), version)
        })
        && base
            .containers
            .keys()
            .chain(exported.containers.keys())
            .all(|id| {
                let container = exported.containers.get(id);
                same_container(base.containers.get(id), container)
                    || same_container(incoming.containers.get(id), container)
            })
}

/// A matching symbol receipt identifies a possible export, including older exports without
/// branch metadata. Link a commit only if the incoming snapshot covers its full delta from
/// the fork, so a selected export or a reviewer edit cannot mark missing work as merged.
///
/// When the store bounds the fork -> tip delta ([`ObjectStore::changed_containers_between`]),
/// only those containers and their live members are read from both ends, never two full
/// snapshots per candidate tip (#220 M8). This relies on the bound covering the container of
/// every symbol or container RECORD that differs between fork and tip (refs included), as
/// `SqliteStore`'s delta-chain walk does: records outside it are then identical at both ends
/// and pass [`export_delta_is_present`] trivially. Stores that cannot bound the delta keep the
/// full-snapshot comparison.
fn landed_export_commits(
    store: &dyn ObjectStore,
    expected: &Commit,
    incoming: &Snapshot,
    restored: &BTreeMap<SymbolId, ExportProvenance>,
) -> Result<Vec<Commit>, StoreError> {
    /// The live members of `changed` plus those container records, read from `snapshot_id`.
    fn delta_slice(
        store: &dyn ObjectStore,
        snapshot_id: &str,
        changed: &BTreeSet<ContainerId>,
    ) -> Result<Snapshot, StoreError> {
        let mut slice = Snapshot {
            snapshot_id: snapshot_id.to_owned(),
            containers: store.get_containers_in_snapshot(snapshot_id, changed)?,
            ..Snapshot::default()
        };
        for cid in changed {
            for sv in store.container_members_in_snapshot(snapshot_id, cid)? {
                slice.symbols.insert(sv.symbol_id.clone(), sv);
            }
        }
        Ok(slice)
    }

    if restored.is_empty() {
        return Ok(Vec::new());
    }
    let existing = store.ancestors(&expected.commit_id)?;
    let origins: BTreeSet<CommitId> = restored
        .values()
        .map(|prov| &prov.last_commit)
        .filter(|id| !existing.contains(*id))
        .cloned()
        .collect();
    if origins.is_empty() {
        return Ok(Vec::new());
    }

    let mut candidates = origins.clone();
    candidates.extend(store.list_refs().into_values());
    let mut landed = BTreeMap::new();
    for id in candidates.difference(&existing) {
        let ancestry = store.ancestors(id)?;
        if ancestry.is_disjoint(&origins) {
            continue;
        }
        let tip = store.get_commit(id)?;
        let base = ancestry
            .intersection(&existing)
            .map(|cid| store.get_commit(cid))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .max_by(|a, b| (a.seq, &a.commit_id).cmp(&(b.seq, &b.commit_id)));
        let Some(base) = base else {
            continue;
        };
        let missing_is_none = |loaded: Result<Snapshot, StoreError>| match loaded {
            Ok(snap) => Ok(Some(snap)),
            Err(StoreError::SnapshotNotFound(_)) => Ok(None),
            Err(err) => Err(err),
        };
        let pair = match store.changed_containers_between(&base.snapshot_id, &tip.snapshot_id)? {
            Some(changed) => (
                missing_is_none(delta_slice(store, &base.snapshot_id, &changed))?,
                missing_is_none(delta_slice(store, &tip.snapshot_id, &changed))?,
            ),
            None => (
                missing_is_none(store.get_snapshot(&base.snapshot_id))?,
                missing_is_none(store.get_snapshot(&tip.snapshot_id))?,
            ),
        };
        let (Some(base), Some(exported)) = pair else {
            continue;
        };
        if export_delta_is_present(&base, &exported, incoming) {
            landed.insert(id.clone(), (tip, ancestry));
        }
    }
    Ok(landed
        .iter()
        .filter(|(id, _)| {
            !landed
                .iter()
                .any(|(other, (_, ancestry))| other != *id && ancestry.contains(*id))
        })
        .map(|(_, (tip, _))| tip.clone())
        .collect())
}

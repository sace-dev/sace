use super::layout_imports::{is_sal_layout_line, single_sal_layout};
use super::{CommitEngine, CommitError, ContainerOps, TxHandle};
use crate::adapter::LanguageAdapter;
use crate::store::ObjectStore;
use sace_model::{Container, ContainerId, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// Apply `writes ∪ derived_writes` and bump `order_ver` on `order_touched` containers.
pub fn apply_overlay(
    base: &Snapshot,
    writes: &BTreeMap<SymbolId, SymbolVersion>,
    derived_writes: &BTreeMap<SymbolId, SymbolVersion>,
    order_touched: &BTreeSet<ContainerId>,
    new_ver: u64,
    commit_id_stamp: Option<&str>,
) -> Snapshot {
    let mut syms = base.symbols.clone();
    for (id, sv) in derived_writes {
        let mut copy = sv.clone();
        copy.sym_ver = new_ver;
        if let Some(cid) = commit_id_stamp {
            copy.body_commit = cid.to_string();
            copy.last_commit = cid.to_string();
        }
        copy.rehash();
        syms.insert(id.clone(), copy);
    }
    for (id, sv) in writes {
        let mut copy = sv.clone();
        copy.sym_ver = new_ver;
        if let Some(cid) = commit_id_stamp {
            let prev = base.symbols.get(id);
            // Layout (`order_rank`) is NOT body content (issue #280): a rank-only re-write keeps
            // its body lineage, so a concurrent insertion above it never forks the lineage.
            let body_changed =
                prev.is_none_or(|p| p.body_hash != copy.body_hash || p.contract != copy.contract);
            let meta_changed = prev.is_none_or(|p| {
                p.display_name != copy.display_name
                    || p.namespace != copy.namespace
                    || p.container_id != copy.container_id
                    || p.parent_id != copy.parent_id
                    || p.alive != copy.alive
                    || p.visibility != copy.visibility
            });
            if body_changed {
                copy.body_commit = cid.to_string();
            }
            if meta_changed {
                copy.meta_commit = cid.to_string();
            }
            copy.last_commit = cid.to_string();
        }
        copy.rehash();
        syms.insert(id.clone(), copy);
    }

    let mut ctrs = base.containers.clone();
    for cid in order_touched {
        if let Some(ctr) = ctrs.get_mut(cid) {
            ctr.order_ver = new_ver;
            ctr.rehash();
        }
    }

    Snapshot::from_maps(syms, ctrs)
}

/// [`apply_overlay`] plus the tx's container operations: `ops.writes` (created / updated
/// containers, keeping the target snapshot's `members` + `order_ver`), `ops.deleted` (removed),
/// and commutative `members` reconciliation for every created, tombstoned or moved symbol
/// (see [`reconcile_members`]). With `ContainerOps::none()` and no membership change this is
/// byte-identical to [`apply_overlay`].
pub fn apply_overlay_full(
    base: &Snapshot,
    writes: &BTreeMap<SymbolId, SymbolVersion>,
    derived_writes: &BTreeMap<SymbolId, SymbolVersion>,
    ops: ContainerOps<'_>,
    order_touched: &BTreeSet<ContainerId>,
    new_ver: u64,
    commit_id_stamp: Option<&str>,
) -> Snapshot {
    CommitEngine::overlay(
        base,
        writes,
        derived_writes,
        ops,
        order_touched,
        new_ver,
        commit_id_stamp,
    )
}

/// Apply `ops` to a container map: each staged container's non-member metadata over the current
/// container's `members` / `order_ver` (so concurrent member changes on `HEAD` survive), new
/// containers inserted (`order_ver = new_ver` when order-touched), then deletions removed.
pub(super) fn apply_container_writes(
    ctrs: &mut BTreeMap<ContainerId, Container>,
    ops: ContainerOps<'_>,
    order_touched: &BTreeSet<ContainerId>,
    new_ver: u64,
) {
    for (cid, staged) in ops.writes {
        let mut next = staged.clone();
        match ctrs.get(cid) {
            Some(cur) => {
                next.members.clone_from(&cur.members);
                next.order_ver = cur.order_ver;
            }
            None if order_touched.contains(cid) => next.order_ver = new_ver,
            None => {}
        }
        next.rehash();
        ctrs.insert(cid.clone(), next);
    }
    for cid in ops.deleted {
        ctrs.remove(cid);
    }
}

/// Commutative `container.members` maintenance shared by the full-snapshot and O(k) delta commit
/// paths. Only symbols whose LIVE membership changes between `prev` (their version in the snapshot
/// being written onto) and `changed` (their new version) are touched: created, resurrected or
/// moved-in symbols are appended to their container in `(order_rank, symbol_id)` order; tombstoned
/// or moved-out symbols are removed. Every other member keeps its position, so two transactions
/// creating siblings in one container commute (neither loses the other's member).
///
/// Placed creates (`create_symbol` with `before_symbol_id` / `after_symbol_id`) also re-rank the
/// siblings that follow the new symbol. An added symbol is therefore inserted right before the
/// first member that `changed` re-ranked (live in the same container in `prev` and `changed`, with
/// a different `order_rank`) and that sorts after it by `(order_rank, symbol_id)`; with no such
/// member it is appended as before. The rule reads only `prev` and `changed`, so the full-snapshot
/// and delta paths produce identical `members`, and plain appends are unchanged.
///
/// Returns the ids of the containers whose `members` changed (already rehashed).
pub fn reconcile_members<'a>(
    ctrs: &mut BTreeMap<ContainerId, Container>,
    prev: &BTreeMap<SymbolId, SymbolVersion>,
    changed: impl IntoIterator<Item = &'a SymbolVersion>,
) -> BTreeSet<ContainerId> {
    reconcile_members_in_order(ctrs, prev, changed, &BTreeSet::new())
}

/// Like [`reconcile_members`], plus explicit `order_touched` containers whose surviving written
/// members also reconcile their stored `members` order to `(order_rank, symbol_id)` even when
/// their numeric `order_rank` stayed the same (e.g. a mid-file replacement on `write_file
/// --overwrite` where followers keep their original rank).
pub(super) fn reconcile_members_in_order<'a>(
    ctrs: &mut BTreeMap<ContainerId, Container>,
    prev: &BTreeMap<SymbolId, SymbolVersion>,
    changed: impl IntoIterator<Item = &'a SymbolVersion>,
    order_touched: &BTreeSet<ContainerId>,
) -> BTreeSet<ContainerId> {
    let mut removals: BTreeMap<ContainerId, BTreeSet<SymbolId>> = BTreeMap::new();
    let mut additions: BTreeMap<ContainerId, BTreeSet<(u64, SymbolId)>> = BTreeMap::new();
    let mut reranked: BTreeMap<ContainerId, BTreeMap<SymbolId, u64>> = BTreeMap::new();
    let mut known_ranks: BTreeMap<ContainerId, BTreeMap<SymbolId, u64>> = BTreeMap::new();
    for sv in changed {
        let was = prev
            .get(&sv.symbol_id)
            .filter(|p| p.alive)
            .map(|p| &p.container_id);
        let now = sv.alive.then_some(&sv.container_id);
        if was == now {
            if sv.alive {
                known_ranks
                    .entry(sv.container_id.clone())
                    .or_default()
                    .insert(sv.symbol_id.clone(), sv.order_rank);
                let rank_changed = prev
                    .get(&sv.symbol_id)
                    .is_some_and(|p| p.order_rank != sv.order_rank);
                if rank_changed {
                    reranked
                        .entry(sv.container_id.clone())
                        .or_default()
                        .insert(sv.symbol_id.clone(), sv.order_rank);
                }
            }
            continue;
        }
        if let Some(c) = was {
            removals
                .entry(c.clone())
                .or_default()
                .insert(sv.symbol_id.clone());
        }
        if let Some(c) = now {
            additions
                .entry(c.clone())
                .or_default()
                .insert((sv.order_rank, sv.symbol_id.clone()));
        }
    }
    let ids: BTreeSet<ContainerId> = removals
        .keys()
        .chain(additions.keys())
        .chain(reranked.keys())
        .chain(
            known_ranks
                .keys()
                .filter(|cid| order_touched.contains(*cid)),
        )
        .cloned()
        .collect();
    let mut touched = BTreeSet::new();
    for cid in ids {
        let Some(ctr) = ctrs.get_mut(&cid) else {
            continue;
        };
        let before = ctr.members.clone();
        if let Some(rm) = removals.get(&cid) {
            ctr.members.retain(|m| !rm.contains(m));
        }
        if (order_touched.contains(&cid) || reranked.contains_key(&cid))
            && let Some(ranks) = known_ranks.get(&cid)
            && ranks.len() >= 2
        {
            let slots: Vec<usize> = ctr
                .members
                .iter()
                .enumerate()
                .filter_map(|(i, m)| ranks.contains_key(m).then_some(i))
                .collect();
            if slots.len() >= 2 {
                let mut ordered: Vec<(u64, SymbolId)> = slots
                    .iter()
                    .filter_map(|&i| {
                        let m = &ctr.members[i];
                        ranks.get(m).map(|&r| (r, m.clone()))
                    })
                    .collect();
                ordered.sort();
                for (slot, (_, sid)) in slots.into_iter().zip(ordered) {
                    ctr.members[slot] = sid;
                }
            }
        }
        if let Some(add) = additions.get(&cid) {
            let present: BTreeSet<SymbolId> = ctr.members.iter().cloned().collect();
            let ranks = known_ranks.get(&cid);
            for (rank, sid) in add {
                if present.contains(sid) {
                    continue;
                }
                let slot = ranks.and_then(|r| {
                    ctr.members
                        .iter()
                        .position(|m| r.get(m).is_some_and(|mr| (*mr, m) > (*rank, sid)))
                });
                match slot {
                    Some(i) => ctr.members.insert(i, sid.clone()),
                    None => ctr.members.push(sid.clone()),
                }
            }
        }
        if ctr.members != before {
            ctr.rehash();
            touched.insert(cid);
        }
    }
    touched
}

/// Reject container paths that could escape or confuse a working tree: empty, absolute (`/x`,
/// `\x`, `C:`), `..` traversal, empty / `.` segments, or NUL bytes.
pub fn validate_container_path(path: &str) -> Result<(), CommitError> {
    let bad = |why: &str| Err(CommitError::InvalidPath(format!("`{path}`: {why}")));
    if path.trim().is_empty() {
        return bad("empty path");
    }
    if path.contains('\0') {
        return bad("NUL byte");
    }
    if path.starts_with('/') || path.starts_with('\\') || path.as_bytes().get(1) == Some(&b':') {
        return bad("absolute path");
    }
    for seg in path.split(['/', '\\']) {
        if seg == ".." {
            return bad("`..` traversal");
        }
        if seg.is_empty() || seg == "." {
            return bad("empty or `.` path segment");
        }
    }
    Ok(())
}

/// Container metadata that a concurrent writer may NOT change under a tx that creates, edits or
/// deletes the same container: everything except `members` / `order_ver` / `container_hash`
/// (another agent merely creating a sibling symbol in it is not a conflict), plus existence.
pub fn same_container_meta(a: Option<&Container>, b: Option<&Container>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            a.path_meta == b.path_meta
                && a.language == b.language
                && a.kind == b.kind
                && a.external_imports == b.external_imports
                && a.dep_order == b.dep_order
                && a.ordering_sensitive == b.ordering_sensitive
        }
        _ => false,
    }
}

/// Identifier-like tokens of `text` (`[A-Za-z0-9_$]+`), language-agnostic.
pub(super) fn identifier_tokens(text: &str) -> BTreeSet<&str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .filter(|t| !t.is_empty())
        .collect()
}

/// Every identifier an import / header line may bind, and whether any line is a wildcard or
/// glob import that may bind names it does not spell out.
pub(super) fn import_line_names<'a>(
    adapter: &dyn LanguageAdapter,
    language: &str,
    lines: &'a [String],
) -> (BTreeSet<&'a str>, bool) {
    let wildcard = lines
        .iter()
        .any(|line| line.contains('*') || adapter.is_wildcard_import_line(language, line));
    let names = lines.iter().flat_map(|l| identifier_tokens(l)).collect();
    (names, wildcard)
}

/// Containers an added / removed import line can newly bind a member of `members` to, which the
/// dependency closure (existing edges + `dep_order`) does not reach yet:
/// - every container defining a live symbol named by a line token the members mention;
/// - for a wildcard / glob line (whose bound names are not spelled out), every container whose
///   file stem or parent directory is one of the line's tokens (the imported module).
///
/// An over-approximation only widens the analysis slice; it never drops an input.
pub(super) fn import_target_seeds<'a>(
    store: &dyn ObjectStore,
    snapshot_id: &str,
    names: &BTreeSet<&str>,
    wildcard: bool,
    members: impl Iterator<Item = &'a SymbolVersion>,
) -> Result<BTreeSet<ContainerId>, CommitError> {
    let mut mentioned: BTreeSet<String> = BTreeSet::new();
    for sv in members {
        mentioned.extend(
            identifier_tokens(&sv.body)
                .into_iter()
                .filter(|token| names.contains(token))
                .map(str::to_string),
        );
    }
    let mut seeds: BTreeSet<ContainerId> = store
        .symbols_named_in_snapshot(snapshot_id, &mentioned)?
        .into_values()
        .map(|sv| sv.container_id)
        .collect();
    if wildcard {
        for path in store.container_paths_in_snapshot(snapshot_id)? {
            let mut segments = path.rsplit('/');
            let stem = segments
                .next()
                .and_then(|file| file.split('.').next())
                .unwrap_or_default();
            let parent = segments.next().unwrap_or_default();
            if (names.contains(stem) || names.contains(parent))
                && let Some(cid) = store.find_container_by_path_in_snapshot(snapshot_id, &path)?
            {
                seeds.insert(cid);
            }
        }
    }
    Ok(seeds)
}

/// `c` with `external_imports` replaced (rehashed).
pub(super) fn with_imports(c: &Container, imports: &[String]) -> Container {
    let mut next = c.clone();
    next.external_imports = imports.to_vec();
    next.rehash();
    next
}

/// Deterministic 3-way merge of two concurrent edits of one `external_imports` list: `theirs`
/// (HEAD) order is kept, lines `ours` removed relative to `base` are dropped, and lines `ours`
/// added are appended in `ours` order. Commutes with the symmetric merge on set contents.
///
/// `# sal-layout ` lines are merged as a singleton slot: identical layouts deduplicate to one,
/// while two distinct layouts (or modifying vs removing a layout) return `None` as a conflict.
pub fn merge_imports(base: &[String], ours: &[String], theirs: &[String]) -> Option<Vec<String>> {
    let base_layout = single_sal_layout(base).ok()?;
    let ours_layout = single_sal_layout(ours).ok()?;
    let theirs_layout = single_sal_layout(theirs).ok()?;
    let winner = if ours_layout == theirs_layout {
        ours_layout
    } else if ours_layout == base_layout {
        theirs_layout
    } else if theirs_layout == base_layout {
        ours_layout
    } else {
        return None;
    };
    let removed: BTreeSet<&String> = base
        .iter()
        .filter(|l| !is_sal_layout_line(l) && !ours.contains(l))
        .collect();
    let mut out: Vec<String> = Vec::with_capacity(theirs.len().max(ours.len()));
    let mut placed_layout = false;
    for line in theirs {
        if is_sal_layout_line(line) {
            if winner == Some(line) && !placed_layout {
                out.push(line.clone());
                placed_layout = true;
            }
        } else if !removed.contains(line) {
            out.push(line.clone());
        }
    }
    for line in ours {
        if !is_sal_layout_line(line) && !base.contains(line) && !out.contains(line) {
            out.push(line.clone());
        }
    }
    if let Some(layout) = winner
        && !placed_layout
    {
        out.push(layout.clone());
    }
    Some(out)
}

/// Read-only view of one snapshot used by the Phase 2 container guards, so the full-snapshot
/// (`MemoryStore`) and O(k) indexed (`SqliteStore`) commit paths share one implementation.
pub(super) trait SnapView {
    fn container(&self, cid: &str) -> Result<Option<Container>, CommitError>;
    fn live_members(&self, cid: &str) -> Result<Vec<SymbolVersion>, CommitError>;
    fn container_by_path(&self, path: &str) -> Result<Option<ContainerId>, CommitError>;
}

pub(super) struct FullView<'a>(pub(super) &'a Snapshot);

impl SnapView for FullView<'_> {
    fn container(&self, cid: &str) -> Result<Option<Container>, CommitError> {
        Ok(self.0.containers.get(cid).cloned())
    }
    fn live_members(&self, cid: &str) -> Result<Vec<SymbolVersion>, CommitError> {
        Ok(self
            .0
            .live_symbols()
            .filter(|(_, sv)| sv.container_id == cid)
            .map(|(_, sv)| sv.clone())
            .collect())
    }
    fn container_by_path(&self, path: &str) -> Result<Option<ContainerId>, CommitError> {
        Ok(self
            .0
            .containers
            .values()
            .find(|c| c.path_meta == path)
            .map(|c| c.container_id.clone()))
    }
}

pub(super) struct StoreView<'a> {
    pub(super) store: &'a dyn ObjectStore,
    pub(super) snapshot_id: &'a str,
}

impl SnapView for StoreView<'_> {
    fn container(&self, cid: &str) -> Result<Option<Container>, CommitError> {
        let mut ids = BTreeSet::new();
        ids.insert(cid.to_string());
        Ok(self
            .store
            .get_containers_in_snapshot(self.snapshot_id, &ids)?
            .remove(cid))
    }
    fn live_members(&self, cid: &str) -> Result<Vec<SymbolVersion>, CommitError> {
        Ok(self
            .store
            .container_members_in_snapshot(self.snapshot_id, cid)?)
    }
    fn container_by_path(&self, path: &str) -> Result<Option<ContainerId>, CommitError> {
        Ok(self
            .store
            .find_container_by_path_in_snapshot(self.snapshot_id, path)?)
    }
}

/// Phase 2 container guards (inside the retry loop of both commit paths, so a CAS retry
/// re-evaluates them against the new `HEAD`):
/// 1. Container write & path collision: every container `tx` creates / edits / deletes must have
///    the same non-member metadata (and existence) at `HEAD` as at `tx.base`, and a created
///    container's `path_meta` must not be owned by another live container at `HEAD`.
/// 2. Live container: every live symbol `tx` writes must target a container that exists at
///    `HEAD + tx` (concurrently deleted -> `ContainerConflict`, never existed -> `ContainerNotFound`).
/// 3. Non-empty delete: a deleted container must have zero live symbols at `HEAD + tx`.
pub(super) fn container_guards(
    tx: &TxHandle,
    base: &dyn SnapView,
    head: &dyn SnapView,
) -> Result<(), CommitError> {
    let ops = tx.container_ops();
    let mut conflicts = Vec::new();
    for cid in ops.touched() {
        let base_c = match tx.container_bases.get(&cid) {
            Some(expected) => expected.clone(),
            None => base.container(&cid)?,
        };
        let head_c = head.container(&cid)?;
        if !same_container_meta(base_c.as_ref(), head_c.as_ref()) {
            conflicts.push(cid.clone());
            continue;
        }
        if base_c.is_none()
            && let Some(created) = ops.writes.get(&cid)
            && let Some(owner) = head.container_by_path(&created.path_meta)?
            && owner != cid
            && !ops.deleted.contains(&owner)
        {
            conflicts.push(cid.clone());
        }
    }
    if !conflicts.is_empty() {
        return Err(CommitError::ContainerConflict(conflicts));
    }

    let mut checked: BTreeSet<&ContainerId> = BTreeSet::new();
    for sv in tx.writes.values().filter(|sv| sv.alive) {
        let cid = &sv.container_id;
        if !checked.insert(cid) || ops.writes.contains_key(cid) {
            continue;
        }
        if ops.deleted.contains(cid) || head.container(cid)?.is_none() {
            return Err(if base.container(cid)?.is_some() {
                CommitError::ContainerConflict(vec![cid.clone()])
            } else {
                CommitError::ContainerNotFound(cid.clone())
            });
        }
    }

    for cid in ops.deleted {
        let mut live: BTreeSet<SymbolId> = head
            .live_members(cid)?
            .into_iter()
            .filter(|sv| !tx.writes.contains_key(&sv.symbol_id))
            .map(|sv| sv.symbol_id)
            .collect();
        for (sid, sv) in &tx.writes {
            if sv.alive && &sv.container_id == cid {
                live.insert(sid.clone());
            }
        }
        if !live.is_empty() {
            return Err(CommitError::ContainerNotEmpty {
                container_id: cid.clone(),
                live_symbols: live.into_iter().collect(),
            });
        }
    }
    Ok(())
}

// Stacked PR slice planning and store-backed persistence.

use super::graph::{
    EditGraph, apply_slice_symbols, auto_groups, dependency_closure, edit_graph,
    is_dependency_closed,
};
use super::{
    SliceError, changed_symbols, container_meta_eq, projection_key, same_record,
    text_changed_containers, text_changed_containers_among,
};
use crate::adapter::{LanguageAdapter, ValidationHints};
use crate::store::ObjectStore;
use sace_model::{
    Commit, CommitId, Container, ContainerId, Diagnostic, EdgeKind, Snapshot, SymbolId,
    SymbolVersion,
};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

/// Options controlling [`plan_slices_with_options`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SliceOptions {
    /// Whether to compute full SHA-256 `snapshot_id`s on intermediate slices.
    ///
    /// Leave `true` when slices will be persisted to an [`ObjectStore`] or compared directly
    /// against `build_mixed_snapshot`; set `false` for transient checkout-backed PR planning
    /// to skip SHA-256 hashing all unchanged symbols on every intermediate slice.
    pub compute_snapshot_ids: bool,
}

impl Default for SliceOptions {
    fn default() -> Self {
        Self {
            compute_snapshot_ids: true,
        }
    }
}

/// One stacked PR slice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrSlice {
    pub index: usize,
    /// Edits introduced by THIS slice (not cumulative).
    pub symbols: BTreeSet<SymbolId>,
    /// Display names of `symbols` (for PR titles / humans).
    pub symbol_names: Vec<String>,
    /// Containers whose text changes in this slice vs the previous slice.
    pub containers: BTreeSet<ContainerId>,
    pub paths: Vec<String>,
    /// Intermediate snapshot = previous slice + this slice.
    pub snapshot: Snapshot,
    pub checked: BTreeSet<SymbolId>,
    pub valid: bool,
    pub diagnostics: Vec<Diagnostic>,
    /// SACE commit id when the slice stack was stored as refs.
    pub commit_id: Option<CommitId>,
    pub ref_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlicePlan {
    pub base_snapshot_id: String,
    pub target_snapshot_id: String,
    pub slices: Vec<PrSlice>,
}

impl SlicePlan {
    pub fn all_valid(&self) -> bool {
        self.slices.iter().all(|s| s.valid)
    }
}

/// Precomputed endpoint diff between `base` and `target` (one sorted merge over symbols and one
/// over containers) so per-slice steps stay `O(|edits|)` instead of rescanning the full repo.
struct EndpointDiff {
    /// Containers holding symbols where `same_record(b, t)` is true yet `b != t` (e.g. provenance
    /// or source-location metadata observed by projectors at the endpoint).
    extra_sym_ctrs: BTreeSet<ContainerId>,
    /// Containers where `base.containers.get(cid) != target.containers.get(cid)`.
    changed_ctrs: BTreeSet<ContainerId>,
    /// Containers added, removed, or with `!container_meta_eq(b, t)`.
    meta_changed_ctrs: BTreeSet<ContainerId>,
    /// True if any `base` container was deleted or changed `path_meta` in `target`.
    path_renamed_or_deleted: bool,
    /// Containers whose `dep_order` mentions any container ID absent from `base` or `target`.
    dep_order_watchers: BTreeSet<ContainerId>,
}

fn compute_endpoint_diff(base: &Snapshot, target: &Snapshot) -> EndpointDiff {
    let mut extra_sym_ctrs = BTreeSet::new();
    let mut bs = base.symbols.iter().peekable();
    let mut ts = target.symbols.iter().peekable();
    while let (Some(&(bk, bv)), Some(&(tk, tv))) = (bs.peek(), ts.peek()) {
        match bk.cmp(tk) {
            Ordering::Less => {
                bs.next();
            }
            Ordering::Greater => {
                ts.next();
            }
            Ordering::Equal => {
                if same_record(bv, tv) && bv != tv {
                    extra_sym_ctrs.insert(bv.container_id.clone());
                    extra_sym_ctrs.insert(tv.container_id.clone());
                }
                bs.next();
                ts.next();
            }
        }
    }

    let mut changed_ctrs = BTreeSet::new();
    let mut meta_changed_ctrs = BTreeSet::new();
    let mut path_renamed_or_deleted = false;
    let mut dep_order_watchers = BTreeSet::new();
    let mut watch_deps = |cid: &ContainerId, ctr: &Container| {
        if ctr.dep_order.iter().any(|d| {
            !base.containers.contains_key(&d.container_id)
                || !target.containers.contains_key(&d.container_id)
        }) {
            dep_order_watchers.insert(cid.clone());
        }
    };

    let mut bc = base.containers.iter().peekable();
    let mut tc = target.containers.iter().peekable();
    while bc.peek().is_some() || tc.peek().is_some() {
        let ord = match (bc.peek(), tc.peek()) {
            (Some(&(bk, _)), Some(&(tk, _))) => bk.cmp(tk),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => break,
        };
        match ord {
            Ordering::Less => {
                if let Some((bk, bv)) = bc.next() {
                    changed_ctrs.insert(bk.clone());
                    meta_changed_ctrs.insert(bk.clone());
                    path_renamed_or_deleted = true;
                    watch_deps(bk, bv);
                }
            }
            Ordering::Greater => {
                if let Some((tk, tv)) = tc.next() {
                    changed_ctrs.insert(tk.clone());
                    meta_changed_ctrs.insert(tk.clone());
                    watch_deps(tk, tv);
                }
            }
            Ordering::Equal => {
                if let (Some((bk, bv)), Some((tk, tv))) = (bc.next(), tc.next()) {
                    watch_deps(bk, bv);
                    if bv != tv {
                        changed_ctrs.insert(bk.clone());
                        if !container_meta_eq(bv, tv) {
                            meta_changed_ctrs.insert(bk.clone());
                        }
                        if bv.path_meta != tv.path_meta {
                            path_renamed_or_deleted = true;
                        }
                        watch_deps(tk, tv);
                    }
                }
            }
        }
    }

    EndpointDiff {
        extra_sym_ctrs,
        changed_ctrs,
        meta_changed_ctrs,
        path_renamed_or_deleted,
        dep_order_watchers,
    }
}

fn slice_dependencies(symbol: &SymbolVersion) -> impl Iterator<Item = &SymbolId> {
    symbol.parent_id.iter().chain(
        symbol
            .refs
            .iter()
            .filter(|edge| edge.kind != EdgeKind::Unresolved)
            .map(|edge| &edge.to),
    )
}

/// Index both endpoint records in ONE pass over `base.live_symbols()` plus ONLY `edits` in
/// `target`. Any symbol outside `edits` has identical `alive`, `parent_id`, and `refs` in both
/// endpoints.
fn slice_reverse_refs<'a>(
    base: &'a Snapshot,
    target: &'a Snapshot,
    edits: &BTreeSet<SymbolId>,
) -> BTreeMap<SymbolId, Vec<&'a SymbolId>> {
    if edits.is_empty() {
        return BTreeMap::new();
    }
    let mut reverse = BTreeMap::<_, Vec<_>>::new();
    for (id, symbol) in base.live_symbols() {
        for dependency in slice_dependencies(symbol) {
            if edits.contains(dependency) {
                reverse.entry(dependency.clone()).or_default().push(id);
            }
        }
    }
    for edit_id in edits {
        if let Some((id, symbol)) = target.symbols.get_key_value(edit_id)
            && symbol.alive
        {
            for dependency in slice_dependencies(symbol) {
                if edits.contains(dependency) {
                    reverse.entry(dependency.clone()).or_default().push(id);
                }
            }
        }
    }
    reverse
}

fn collect_candidate_live_ids(
    snap: &Snapshot,
    candidates: &BTreeSet<ContainerId>,
) -> BTreeMap<ContainerId, BTreeSet<SymbolId>> {
    if candidates.is_empty() {
        return BTreeMap::new();
    }
    let mut out: BTreeMap<ContainerId, BTreeSet<SymbolId>> = BTreeMap::new();
    for (id, sv) in snap.live_symbols() {
        if candidates.contains(&sv.container_id) {
            out.entry(sv.container_id.clone())
                .or_default()
                .insert(id.clone());
        }
    }
    out
}

fn sorted_live_refs<'a>(
    snap: &'a Snapshot,
    ids: Option<&BTreeSet<SymbolId>>,
) -> Vec<&'a SymbolVersion> {
    let mut members: Vec<&SymbolVersion> = ids
        .into_iter()
        .flatten()
        .filter_map(|id| snap.symbols.get(id).filter(|sv| sv.alive))
        .collect();
    members.sort_by_key(|symbol| (symbol.order_rank, &symbol.symbol_id));
    members
}

/// Incrementally maintained per-slice state so building intermediate snapshots, computing
/// `text_changed_containers`, and deriving `ValidationHints` touch only `O(|slice_edits|)`
/// containers instead of rescanning the entire snapshot on every slice.
struct SliceContext<'a> {
    base: &'a Snapshot,
    target: &'a Snapshot,
    graph: EditGraph,
    diff: EndpointDiff,
    edits_by_ctr: BTreeMap<ContainerId, BTreeSet<SymbolId>>,
    meta_changed_no_edits: BTreeSet<ContainerId>,
    reverse_refs: BTreeMap<SymbolId, Vec<&'a SymbolId>>,
    live_by_ctr: BTreeMap<ContainerId, BTreeSet<SymbolId>>,
}

fn new_slice_context<'a>(base: &'a Snapshot, target: &'a Snapshot) -> SliceContext<'a> {
    let diff = compute_endpoint_diff(base, target);
    let graph = edit_graph(base, target);
    let mut edits_by_ctr: BTreeMap<ContainerId, BTreeSet<SymbolId>> = BTreeMap::new();
    for e in &graph.edits {
        for rec in [base.symbols.get(e), target.symbols.get(e)]
            .into_iter()
            .flatten()
        {
            edits_by_ctr
                .entry(rec.container_id.clone())
                .or_default()
                .insert(e.clone());
        }
    }
    let meta_changed_no_edits: BTreeSet<ContainerId> = diff
        .meta_changed_ctrs
        .iter()
        .filter(|cid| !edits_by_ctr.contains_key(*cid))
        .cloned()
        .collect();
    let reverse_refs = slice_reverse_refs(base, target, &graph.edits);

    let mut all_candidates: BTreeSet<ContainerId> = edits_by_ctr.keys().cloned().collect();
    all_candidates.extend(diff.changed_ctrs.iter().cloned());
    all_candidates.extend(diff.meta_changed_ctrs.iter().cloned());
    all_candidates.extend(diff.dep_order_watchers.iter().cloned());
    for caller in reverse_refs.values().flatten().copied() {
        all_candidates.extend(
            [base.symbols.get(caller), target.symbols.get(caller)]
                .into_iter()
                .flatten()
                .map(|r| r.container_id.clone()),
        );
    }
    let live_by_ctr = collect_candidate_live_ids(base, &all_candidates);

    SliceContext {
        base,
        target,
        graph,
        diff,
        edits_by_ctr,
        meta_changed_no_edits,
        reverse_refs,
        live_by_ctr,
    }
}

fn advance_live_members(
    ctx: &mut SliceContext<'_>,
    prev: &Snapshot,
    introduced: &BTreeSet<SymbolId>,
) -> BTreeMap<ContainerId, BTreeSet<SymbolId>> {
    let mut touched_ctrs = BTreeSet::new();
    for s in introduced {
        for rec in [prev.symbols.get(s), ctx.target.symbols.get(s)]
            .into_iter()
            .flatten()
        {
            touched_ctrs.insert(rec.container_id.clone());
        }
    }
    let mut saved_prev = BTreeMap::new();
    for cid in &touched_ctrs {
        let prev_set = ctx.live_by_ctr.get(cid).cloned().unwrap_or_default();
        saved_prev.insert(cid.clone(), prev_set);
    }
    for s in introduced {
        if let Some(old) = prev.symbols.get(s)
            && old.alive
            && let Some(set) = ctx.live_by_ctr.get_mut(&old.container_id)
        {
            set.remove(s);
        }
        if let Some(new_sv) = ctx.target.symbols.get(s)
            && new_sv.alive
        {
            ctx.live_by_ctr
                .entry(new_sv.container_id.clone())
                .or_default()
                .insert(s.clone());
        }
    }
    saved_prev
}

fn build_incremental_containers(
    ctx: &SliceContext<'_>,
    prev_containers: &BTreeMap<ContainerId, Container>,
    cum: &BTreeSet<SymbolId>,
    introduced: &BTreeSet<SymbolId>,
    is_first: bool,
) -> (BTreeMap<ContainerId, Container>, BTreeSet<ContainerId>) {
    let mut containers = prev_containers.clone();
    let mut recompute = BTreeSet::new();
    for s in introduced {
        for rec in [ctx.base.symbols.get(s), ctx.target.symbols.get(s)]
            .into_iter()
            .flatten()
        {
            recompute.insert(rec.container_id.clone());
        }
    }
    if is_first {
        recompute.extend(ctx.meta_changed_no_edits.iter().cloned());
    }
    recompute.extend(ctx.diff.dep_order_watchers.iter().cloned());

    for cid in &recompute {
        let touching = ctx.edits_by_ctr.get(cid);
        let (any_applied, all_touch_applied) = match touching {
            Some(set) if !set.is_empty() => (
                set.iter().any(|e| cum.contains(e)),
                set.iter().all(|e| cum.contains(e)),
            ),
            _ => (false, true),
        };
        let chosen = if touching.is_none_or(BTreeSet::is_empty) {
            if ctx.meta_changed_no_edits.contains(cid) {
                ctx.target.containers.get(cid)
            } else {
                ctx.base.containers.get(cid)
            }
        } else if all_touch_applied {
            ctx.target.containers.get(cid)
        } else if !any_applied {
            ctx.base.containers.get(cid)
        } else {
            ctx.target
                .containers
                .get(cid)
                .or_else(|| ctx.base.containers.get(cid))
        };
        let Some(chosen) = chosen else {
            containers.remove(cid);
            continue;
        };
        let mut ctr = chosen.clone();
        if any_applied && !all_touch_applied {
            let pos = |id: &SymbolId| -> (usize, usize) {
                let at = |s: &Snapshot| {
                    s.containers
                        .get(cid)
                        .and_then(|c| c.members.iter().position(|m| m == id))
                        .unwrap_or(usize::MAX)
                };
                (at(ctx.target), at(ctx.base))
            };
            let mut members: Vec<SymbolId> = ctx
                .live_by_ctr
                .get(cid)
                .map(|set| set.iter().cloned().collect())
                .unwrap_or_default();
            members.sort_by_key(|id| (pos(id), id.clone()));
            ctr.members = members;
            ctr.rehash();
        }
        containers.insert(cid.clone(), ctr);
    }

    for cid in &recompute {
        let needs_prune = containers.get(cid).is_some_and(|ctr| {
            ctr.dep_order
                .iter()
                .any(|d| !containers.contains_key(&d.container_id))
        });
        if needs_prune {
            let kept: Vec<_> = containers
                .get(cid)
                .into_iter()
                .flat_map(|c| &c.dep_order)
                .filter(|d| containers.contains_key(&d.container_id))
                .cloned()
                .collect();
            if let Some(ctr) = containers.get_mut(cid) {
                ctr.dep_order = kept;
                ctr.rehash();
            }
        }
    }

    let updates = recompute
        .into_iter()
        .filter(|cid| containers.get(cid) != prev_containers.get(cid))
        .collect();
    (containers, updates)
}

fn slice_text_changed(
    ctx: &SliceContext<'_>,
    prev: &Snapshot,
    snap: &Snapshot,
    introduced: &BTreeSet<SymbolId>,
    slice_ctr_updates: &BTreeSet<ContainerId>,
    saved_prev_live: &BTreeMap<ContainerId, BTreeSet<SymbolId>>,
) -> BTreeSet<ContainerId> {
    let path_changed_or_deleted = slice_ctr_updates.iter().any(|cid| {
        match (prev.containers.get(cid), snap.containers.get(cid)) {
            (Some(before), Some(after)) => before.path_meta != after.path_meta,
            (Some(_), None) => true,
            _ => false,
        }
    });
    if path_changed_or_deleted {
        return text_changed_containers(prev, snap);
    }

    let mut candidates: BTreeSet<ContainerId> = slice_ctr_updates.clone();
    for s in introduced {
        for rec in [prev.symbols.get(s), snap.symbols.get(s)]
            .into_iter()
            .flatten()
        {
            candidates.insert(rec.container_id.clone());
        }
        for caller in ctx.reverse_refs.get(s).into_iter().flatten() {
            for rec in [prev.symbols.get(*caller), snap.symbols.get(*caller)]
                .into_iter()
                .flatten()
            {
                candidates.insert(rec.container_id.clone());
            }
        }
    }

    let mut out = BTreeSet::new();
    for cid in &candidates {
        let prev_ids = saved_prev_live
            .get(cid)
            .or_else(|| ctx.live_by_ctr.get(cid));
        let pg = BTreeMap::from([(cid, sorted_live_refs(prev, prev_ids))]);
        let sg = BTreeMap::from([(cid, sorted_live_refs(snap, ctx.live_by_ctr.get(cid)))]);
        if projection_key(prev, &pg, cid) != projection_key(snap, &sg, cid) {
            out.insert(cid.clone());
        }
    }
    out
}

fn resolve_group(
    graph: &EditGraph,
    base: &Snapshot,
    target: &Snapshot,
    items: &[String],
) -> Result<BTreeSet<SymbolId>, SliceError> {
    let mut out = BTreeSet::new();
    for item in items {
        let before = out.len();
        if graph.edits.contains(item) {
            out.insert(item.clone());
            continue;
        }
        for e in &graph.edits {
            let rec = target.symbols.get(e).or_else(|| base.symbols.get(e));
            let cid = graph.container_of.get(e);
            let path = cid.and_then(|c| {
                target
                    .containers
                    .get(c)
                    .or_else(|| base.containers.get(c))
                    .map(|c| c.path_meta.clone())
            });
            if cid == Some(item)
                || path.as_deref() == Some(item.as_str())
                || rec.is_some_and(|r| &r.display_name == item)
            {
                out.insert(e.clone());
            }
        }
        if out.len() == before {
            return Err(SliceError::Invalid(format!(
                "slice group item `{item}` matches no changed symbol, container or path"
            )));
        }
    }
    Ok(out)
}

fn slice_validation_hints_for_updates(
    hints: &ValidationHints,
    base: &Snapshot,
    snapshot: &Snapshot,
    updated_ctrs: &BTreeSet<ContainerId>,
    mut changed: BTreeSet<ContainerId>,
) -> ValidationHints {
    let mut hints = ValidationHints {
        changed_containers: None,
        ..hints.clone()
    };
    if !hints.base_matches_checkout {
        return hints;
    }
    // A removed or renamed path may still exist in the checkout. An overlay
    // containing only the new paths cannot hide the old path from the checker.
    if updated_ctrs.iter().any(|id| {
        base.containers.get(id).is_some_and(|before| {
            snapshot.containers.get(id).is_none_or(|after| {
                before.path_meta != after.path_meta || before.language != after.language
            })
        })
    }) {
        return hints;
    }
    changed.extend(
        updated_ctrs
            .iter()
            .filter(|id| {
                snapshot
                    .containers
                    .get(*id)
                    .is_some_and(|container| base.containers.get(*id) != Some(container))
            })
            .cloned(),
    );
    hints.changed_containers = Some(changed);
    hints
}

fn validate_slice(
    adapter: &dyn LanguageAdapter,
    snap: &Snapshot,
    introduced: &BTreeSet<SymbolId>,
    touched_ctrs: &BTreeSet<ContainerId>,
    reverse_refs: &BTreeMap<SymbolId, Vec<&SymbolId>>,
    live_by_ctr: Option<&BTreeMap<ContainerId, BTreeSet<SymbolId>>>,
    hints: ValidationHints,
) -> (BTreeSet<SymbolId>, Result<(), Vec<Diagnostic>>) {
    let mut to_check: BTreeSet<SymbolId> = BTreeSet::new();
    for s in introduced {
        if snap.symbols.get(s).is_some_and(|sv| sv.alive) {
            to_check.insert(s.clone());
            to_check.extend(adapter.impacted(snap, s));
        }
    }
    // Any live symbol still referencing an introduced symbol (incl. deleted ones) is checked too.
    for target in introduced {
        for id in reverse_refs.get(target).into_iter().flatten() {
            if snap.symbols.get(*id).is_some_and(|symbol| {
                symbol.alive && slice_dependencies(symbol).any(|dependency| dependency == target)
            }) {
                to_check.insert((*id).clone());
            }
        }
    }
    if to_check.is_empty() {
        if let Some(by_ctr) = live_by_ctr {
            for cid in touched_ctrs {
                for sid in by_ctr.get(cid).into_iter().flatten() {
                    if snap.symbols.get(sid).is_some_and(|sv| sv.alive) {
                        to_check.insert(sid.clone());
                    }
                }
            }
        } else {
            for sv in snap.symbols.values() {
                if sv.alive && touched_ctrs.contains(&sv.container_id) {
                    to_check.insert(sv.symbol_id.clone());
                }
            }
        }
    }
    to_check.retain(|s| snap.symbols.get(s).is_some_and(|sv| sv.alive));
    if to_check.is_empty() {
        return (to_check, Ok(()));
    }
    let res = adapter.validate_scoped_with_hints(snap, &to_check, hints);
    (to_check, res)
}

/// A whole or selectively projected PR, validated as one slice including metadata-only edits.
pub fn plan_single_pr(
    adapter: &dyn LanguageAdapter,
    base: &Snapshot,
    target: &Snapshot,
) -> SlicePlan {
    plan_single_pr_with_hints(adapter, base, target, &ValidationHints::default())
}

/// Plan one PR with optional checkout equivalence proved by the caller.
/// The planner derives the container delta relative to `base`.
pub fn plan_single_pr_with_hints(
    adapter: &dyn LanguageAdapter,
    base: &Snapshot,
    target: &Snapshot,
    hints: &ValidationHints,
) -> SlicePlan {
    let diff = compute_endpoint_diff(base, target);
    let symbols = changed_symbols(base, target);
    let mut slices = Vec::new();
    if symbols.is_empty() && diff.meta_changed_ctrs.is_empty() {
        return SlicePlan {
            base_snapshot_id: base.snapshot_id.clone(),
            target_snapshot_id: target.snapshot_id.clone(),
            slices,
        };
    }
    let reverse_refs = slice_reverse_refs(base, target, &symbols);
    let containers = if diff.path_renamed_or_deleted {
        text_changed_containers(base, target)
    } else {
        let mut candidates = diff.meta_changed_ctrs.clone();
        for id in symbols
            .iter()
            .chain(reverse_refs.values().flatten().copied())
        {
            candidates.extend(
                [base.symbols.get(id), target.symbols.get(id)]
                    .into_iter()
                    .flatten()
                    .map(|r| r.container_id.clone()),
            );
        }
        text_changed_containers_among(base, target, &candidates)
    };
    if !containers.is_empty() {
        let mut changed = containers.clone();
        if hints.base_matches_checkout {
            for id in &symbols {
                changed.extend(
                    [base.symbols.get(id), target.symbols.get(id)]
                        .into_iter()
                        .flatten()
                        .map(|r| r.container_id.clone()),
                );
            }
            changed.extend(diff.extra_sym_ctrs.iter().cloned());
        }
        let slice_hints =
            slice_validation_hints_for_updates(hints, base, target, &diff.changed_ctrs, changed);
        let (checked, validation) = validate_slice(
            adapter,
            target,
            &symbols,
            &containers,
            &reverse_refs,
            None,
            slice_hints,
        );
        let symbol_names = symbols
            .iter()
            .filter_map(|id| target.symbols.get(id).or_else(|| base.symbols.get(id)))
            .map(|sv| sv.display_name.clone())
            .collect();
        let paths = containers
            .iter()
            .filter_map(|id| {
                target
                    .containers
                    .get(id)
                    .or_else(|| base.containers.get(id))
            })
            .map(|container| container.path_meta.clone())
            .collect();
        slices.push(PrSlice {
            index: 0,
            symbols,
            symbol_names,
            containers,
            paths,
            snapshot: target.clone(),
            checked,
            valid: validation.is_ok(),
            diagnostics: validation.err().unwrap_or_default(),
            commit_id: None,
            ref_name: None,
        });
    }
    SlicePlan {
        base_snapshot_id: base.snapshot_id.clone(),
        target_snapshot_id: target.snapshot_id.clone(),
        slices,
    }
}

/// Pure slice planner: ordered, dependency-closed, validated stacked slices from `base` to
/// `target`. `groups` items name changed symbol ids, display names, container ids or paths;
/// edits not named by any group form a trailing slice. `None` uses [`auto_groups`].
pub fn plan_slices(
    adapter: &dyn LanguageAdapter,
    base: &Snapshot,
    target: &Snapshot,
    groups: Option<&[Vec<String>]>,
) -> Result<SlicePlan, SliceError> {
    plan_slices_with_options(
        adapter,
        base,
        target,
        groups,
        &ValidationHints::default(),
        SliceOptions::default(),
    )
}

/// Plan a slice stack with optional checkout equivalence proved by the caller.
/// Each delta is relative to the original `base`, even for later slices.
pub fn plan_slices_with_hints(
    adapter: &dyn LanguageAdapter,
    base: &Snapshot,
    target: &Snapshot,
    groups: Option<&[Vec<String>]>,
    hints: &ValidationHints,
) -> Result<SlicePlan, SliceError> {
    plan_slices_with_options(
        adapter,
        base,
        target,
        groups,
        hints,
        SliceOptions {
            compute_snapshot_ids: !hints.base_matches_checkout,
        },
    )
}

/// Plan a slice stack with explicit [`ValidationHints`] and [`SliceOptions`].
pub fn plan_slices_with_options(
    adapter: &dyn LanguageAdapter,
    base: &Snapshot,
    target: &Snapshot,
    groups: Option<&[Vec<String>]>,
    hints: &ValidationHints,
    options: SliceOptions,
) -> Result<SlicePlan, SliceError> {
    let mut ctx = new_slice_context(base, target);
    let mut seeds: Vec<BTreeSet<SymbolId>> = match groups {
        Some(gs) => gs
            .iter()
            .map(|g| resolve_group(&ctx.graph, base, target, g))
            .collect::<Result<_, _>>()?,
        None => auto_groups(&ctx.graph),
    };
    let named: BTreeSet<SymbolId> = seeds.iter().flatten().cloned().collect();
    let rest: BTreeSet<SymbolId> = ctx.graph.edits.difference(&named).cloned().collect();
    if !rest.is_empty() {
        seeds.push(rest);
    }

    let mut applied: BTreeSet<SymbolId> = BTreeSet::new();
    let mut slices: Vec<PrSlice> = Vec::new();
    let mut cumulative_changes = BTreeSet::new();
    let mut cumulative_ctr_updates = BTreeSet::new();
    let mut untracked_verified = hints.untracked_verified;
    for seed in seeds {
        let mut cum_seed = applied.clone();
        cum_seed.extend(seed);
        let cum = dependency_closure(&ctx.graph, &cum_seed);
        debug_assert!(is_dependency_closed(&ctx.graph, &cum));
        let introduced: BTreeSet<SymbolId> = cum.difference(&applied).cloned().collect();
        if introduced.is_empty() {
            continue;
        }
        let is_first = slices.is_empty();
        let is_final = cum == ctx.graph.edits;
        let prev = slices.last().map_or(base, |slice| &slice.snapshot);
        let saved_prev_live = advance_live_members(&mut ctx, prev, &introduced);

        let (snap, slice_ctr_updates) = if is_final {
            let mut candidate_updates = ctx.diff.changed_ctrs.clone();
            candidate_updates.extend(ctx.diff.dep_order_watchers.iter().cloned());
            for s in &introduced {
                for rec in [base.symbols.get(s), target.symbols.get(s)]
                    .into_iter()
                    .flatten()
                {
                    candidate_updates.insert(rec.container_id.clone());
                }
            }
            let updates = candidate_updates
                .into_iter()
                .filter(|cid| target.containers.get(cid) != prev.containers.get(cid))
                .collect();
            (target.clone(), updates)
        } else {
            let mut symbols = prev.symbols.clone();
            apply_slice_symbols(&mut symbols, target, &introduced);
            let (containers, updates) =
                build_incremental_containers(&ctx, &prev.containers, &cum, &introduced, is_first);
            let snap = if options.compute_snapshot_ids {
                Snapshot::from_maps(symbols, containers)
            } else {
                Snapshot {
                    snapshot_id: String::new(),
                    symbols,
                    containers,
                }
            };
            (snap, updates)
        };

        let containers = slice_text_changed(
            &ctx,
            prev,
            &snap,
            &introduced,
            &slice_ctr_updates,
            &saved_prev_live,
        );
        let paths = containers
            .iter()
            .filter_map(|c| snap.containers.get(c).or_else(|| prev.containers.get(c)))
            .map(|c| c.path_meta.clone())
            .collect();
        cumulative_ctr_updates.extend(slice_ctr_updates);
        if hints.base_matches_checkout {
            cumulative_changes.extend(containers.iter().cloned());
            for id in &introduced {
                cumulative_changes.extend(
                    [prev.symbols.get(id), snap.symbols.get(id)]
                        .into_iter()
                        .flatten()
                        .map(|symbol| symbol.container_id.clone()),
                );
            }
            if is_final {
                cumulative_changes.extend(ctx.diff.extra_sym_ctrs.iter().cloned());
            }
        }
        let mut slice_hints = slice_validation_hints_for_updates(
            hints,
            base,
            &snap,
            &cumulative_ctr_updates,
            cumulative_changes.clone(),
        );
        slice_hints.untracked_verified |= slice_hints.base_matches_checkout && untracked_verified;
        let delta_checked =
            slice_hints.base_matches_checkout && slice_hints.changed_containers.is_some();
        let (checked, res) = validate_slice(
            adapter,
            &snap,
            &introduced,
            &containers,
            &ctx.reverse_refs,
            Some(&ctx.live_by_ctr),
            slice_hints,
        );
        untracked_verified |= delta_checked && !checked.is_empty() && res.is_ok();
        let symbol_names = introduced
            .iter()
            .filter_map(|s| target.symbols.get(s).or_else(|| base.symbols.get(s)))
            .map(|sv| sv.display_name.clone())
            .collect();
        slices.push(PrSlice {
            index: slices.len(),
            symbols: introduced,
            symbol_names,
            containers,
            paths,
            snapshot: snap,
            checked,
            valid: res.is_ok(),
            diagnostics: res.err().unwrap_or_default(),
            commit_id: None,
            ref_name: None,
        });
        applied = cum;
    }
    debug_assert!(applied == ctx.graph.edits);
    Ok(SlicePlan {
        base_snapshot_id: base.snapshot_id.clone(),
        target_snapshot_id: target.snapshot_id.clone(),
        slices,
    })
}

/// Store-backed `slice_pr`: load both commits, plan the stack, and (with `ref_prefix`) persist
/// each slice as a SACE commit chained on `base_commit` under refs `<prefix>/<n>`.
pub fn slice_pr(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    base_commit: &str,
    target_commit: &str,
    groups: Option<&[Vec<String>]>,
    ref_prefix: Option<&str>,
) -> Result<SlicePlan, SliceError> {
    slice_pr_with_hints(
        store,
        adapter,
        base_commit,
        target_commit,
        groups,
        ref_prefix,
        &ValidationHints::default(),
    )
}

/// [`slice_pr`] forwarding trusted [`ValidationHints`] to [`plan_slices_with_options`].
pub fn slice_pr_with_hints(
    store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    base_commit: &str,
    target_commit: &str,
    groups: Option<&[Vec<String>]>,
    ref_prefix: Option<&str>,
    hints: &ValidationHints,
) -> Result<SlicePlan, SliceError> {
    let bc = store.get_commit(base_commit)?;
    let tc = store.get_commit(target_commit)?;
    let base = store.get_snapshot(&bc.snapshot_id)?;
    let target = store.get_snapshot(&tc.snapshot_id)?;
    let options = SliceOptions {
        compute_snapshot_ids: ref_prefix.is_some() || !hints.base_matches_checkout,
    };
    let mut plan = plan_slices_with_options(adapter, &base, &target, groups, hints, options)?;
    if let Some(prefix) = ref_prefix {
        let mut parent = bc.commit_id.clone();
        let mut seq = bc.seq;
        for s in &mut plan.slices {
            seq += 1;
            let snap_id = store.put_snapshot(s.snapshot.clone())?;
            s.snapshot.snapshot_id.clone_from(&snap_id);
            let commit = Commit::new(
                vec![parent.clone()],
                snap_id,
                "slice_pr",
                seq,
                s.symbols.clone(),
            );
            let cid = store.put_commit(commit)?;
            let name = format!("{prefix}/{}", s.index + 1);
            let current = store.get_ref(&name).ok();
            store.cas_ref(&name, current.as_deref(), cid.clone())?;
            s.commit_id = Some(cid.clone());
            s.ref_name = Some(name);
            parent = cid;
        }
    }
    Ok(plan)
}

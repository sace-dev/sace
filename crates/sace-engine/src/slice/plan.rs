// Stacked PR slice planning and store-backed persistence.

use super::graph::{
    EditGraph, apply_slice_symbols, auto_groups, dependency_closure, edit_graph,
    is_dependency_closed, mixed_containers,
};
use super::{SliceError, changed_symbols, text_changed_containers};
use crate::adapter::{LanguageAdapter, ValidationHints};
use crate::store::ObjectStore;
use sace_model::{
    Commit, CommitId, ContainerId, Diagnostic, EdgeKind, Snapshot, SymbolId, SymbolVersion,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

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

/// Index both endpoint records. A mixed snapshot can only take one of those two
/// records, so the lookup is filtered against the actual live record for each slice.
fn slice_reverse_refs<'a>(
    base: &'a Snapshot,
    target: &'a Snapshot,
    edits: &BTreeSet<SymbolId>,
) -> BTreeMap<SymbolId, Vec<&'a SymbolId>> {
    let mut reverse = BTreeMap::<_, Vec<_>>::new();
    for (id, symbol) in base.live_symbols().chain(target.live_symbols()) {
        for dependency in slice_dependencies(symbol) {
            if edits.contains(dependency) {
                reverse.entry(dependency.clone()).or_default().push(id);
            }
        }
    }
    reverse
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

fn slice_validation_hints(
    hints: &ValidationHints,
    base: &Snapshot,
    snapshot: &Snapshot,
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
    if base.containers.iter().any(|(id, before)| {
        snapshot.containers.get(id).is_none_or(|after| {
            before.path_meta != after.path_meta || before.language != after.language
        })
    }) {
        return hints;
    }
    changed.extend(
        snapshot
            .containers
            .iter()
            .filter(|(id, container)| base.containers.get(*id) != Some(*container))
            .map(|(id, _)| id.clone()),
    );
    hints.changed_containers = Some(changed);
    hints
}

fn extend_changed_symbol_containers(
    base: &Snapshot,
    snapshot: &Snapshot,
    changed: &mut BTreeSet<ContainerId>,
) {
    // A projector can observe record changes beyond the generic projection key
    // (for example, source locations). Compare full records at the endpoint.
    for (before, after) in [(base, snapshot), (snapshot, base)] {
        changed.extend(
            before
                .symbols
                .iter()
                .filter(|(id, symbol)| after.symbols.get(*id) != Some(*symbol))
                .map(|(_, symbol)| symbol.container_id.clone()),
        );
    }
}

fn validate_slice(
    adapter: &dyn LanguageAdapter,
    snap: &Snapshot,
    introduced: &BTreeSet<SymbolId>,
    touched_ctrs: &BTreeSet<ContainerId>,
    reverse_refs: &BTreeMap<SymbolId, Vec<&SymbolId>>,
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
        for sv in snap.symbols.values() {
            if sv.alive && touched_ctrs.contains(&sv.container_id) {
                to_check.insert(sv.symbol_id.clone());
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
    let symbols = changed_symbols(base, target);
    let containers = text_changed_containers(base, target);
    let mut slices = Vec::new();
    if !containers.is_empty() {
        let reverse_refs = slice_reverse_refs(base, target, &symbols);
        let mut changed = containers.clone();
        if hints.base_matches_checkout {
            extend_changed_symbol_containers(base, target, &mut changed);
        }
        let hints = slice_validation_hints(hints, base, target, changed);
        let (checked, validation) =
            validate_slice(adapter, target, &symbols, &containers, &reverse_refs, hints);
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
    plan_slices_with_hints(adapter, base, target, groups, &ValidationHints::default())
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
    let graph = edit_graph(base, target);
    let mut seeds: Vec<BTreeSet<SymbolId>> = match groups {
        Some(gs) => gs
            .iter()
            .map(|g| resolve_group(&graph, base, target, g))
            .collect::<Result<_, _>>()?,
        None => auto_groups(&graph),
    };
    let named: BTreeSet<SymbolId> = seeds.iter().flatten().cloned().collect();
    let rest: BTreeSet<SymbolId> = graph.edits.difference(&named).cloned().collect();
    if !rest.is_empty() {
        seeds.push(rest);
    }

    let reverse_refs = slice_reverse_refs(base, target, &graph.edits);
    let mut applied: BTreeSet<SymbolId> = BTreeSet::new();
    let mut slices: Vec<PrSlice> = Vec::new();
    let mut cumulative_changes = BTreeSet::new();
    for seed in seeds {
        let mut cum_seed = applied.clone();
        cum_seed.extend(seed);
        let cum = dependency_closure(&graph, &cum_seed);
        debug_assert!(is_dependency_closed(&graph, &cum));
        let introduced: BTreeSet<SymbolId> = cum.difference(&applied).cloned().collect();
        if introduced.is_empty() {
            continue;
        }
        let prev = slices.last().map_or(base, |slice| &slice.snapshot);
        let snap = if cum == graph.edits {
            target.clone()
        } else {
            // Each returned slice owns its full snapshot. Clone the previous symbol
            // map once for that output, then apply only the newly introduced records.
            let mut symbols = prev.symbols.clone();
            apply_slice_symbols(&mut symbols, target, &introduced);
            let containers = mixed_containers(base, target, &graph, &cum, &symbols);
            Snapshot::from_maps(symbols, containers)
        };
        let containers = text_changed_containers(prev, &snap);
        let paths = containers
            .iter()
            .filter_map(|c| snap.containers.get(c).or_else(|| prev.containers.get(c)))
            .map(|c| c.path_meta.clone())
            .collect();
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
            if cum == graph.edits {
                extend_changed_symbol_containers(base, &snap, &mut cumulative_changes);
            }
        }
        let hints = slice_validation_hints(hints, base, &snap, cumulative_changes.clone());
        let (checked, res) = validate_slice(
            adapter,
            &snap,
            &introduced,
            &containers,
            &reverse_refs,
            hints,
        );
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
    debug_assert!(applied == graph.edits);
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

/// [`slice_pr`] forwarding trusted [`ValidationHints`] to [`plan_slices_with_hints`].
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
    let mut plan = plan_slices_with_hints(adapter, &base, &target, groups, hints)?;
    if let Some(prefix) = ref_prefix {
        let mut parent = bc.commit_id.clone();
        let mut seq = bc.seq;
        for s in &mut plan.slices {
            seq += 1;
            let snap_id = store.put_snapshot(s.snapshot.clone())?;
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

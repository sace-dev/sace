// One-slice PR planning and the endpoint-scoped container text diff it shares with callers.

use super::plan::{
    EndpointDiff, PrSlice, SlicePlan, compute_endpoint_diff, slice_reverse_refs,
    slice_validation_hints_for_updates, validate_slice,
};
use super::{changed_symbols, text_changed_containers, text_changed_containers_among};
use crate::adapter::{LanguageAdapter, ValidationHints};
use sace_model::{ContainerId, Snapshot, SymbolId};
use std::collections::{BTreeMap, BTreeSet};

/// [`text_changed_containers`] that compares only the containers an edit between `base` and
/// `target` can reach, instead of projecting every container of both.
#[must_use]
pub fn changed_text_containers(base: &Snapshot, target: &Snapshot) -> BTreeSet<ContainerId> {
    let symbols = changed_symbols(base, target);
    let diff = compute_endpoint_diff(base, target);
    let reverse_refs = slice_reverse_refs(base, target, &symbols);
    text_changed_among_edits((base, target), &diff, &symbols, &reverse_refs)
}

/// A container's text can change only if its record did, if it holds a changed symbol or a
/// reference to one, or (anywhere) once a container path was renamed or removed.
fn text_changed_among_edits(
    (base, target): (&Snapshot, &Snapshot),
    diff: &EndpointDiff,
    symbols: &BTreeSet<SymbolId>,
    reverse_refs: &BTreeMap<SymbolId, Vec<&SymbolId>>,
) -> BTreeSet<ContainerId> {
    if diff.path_renamed_or_deleted {
        return text_changed_containers(base, target);
    }
    let mut candidates = diff.meta_changed_ctrs.clone();
    candidates.extend(diff.dep_order_watchers.iter().cloned());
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
    let containers = text_changed_among_edits((base, target), &diff, &symbols, &reverse_refs);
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
            (&symbols, None),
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

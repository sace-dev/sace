//! Transient PR export plans ([`super::plan_export_slices`]): views instead of whole
//! repositories per slice, and the merge's check carried by the final slice.

use super::{
    ExportPlan, PROJECTION_SLICE_MIN_CONTAINERS, SliceOptions, SlicePlan, plan_export_slices,
    plan_slices_with_options, projection_slice,
};
use crate::adapter::ValidationHints;
use crate::adapter::test_support::{VocabAdapter, symbol};
use sace_model::{Container, ContainerId, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// One symbol per file, far more files than a projection needs; `s1` refers to `s40` and
/// `s60` to `s2`.
fn repo() -> Snapshot {
    let (mut symbols, mut containers) = (BTreeMap::new(), BTreeMap::new());
    for i in 0..PROJECTION_SLICE_MIN_CONTAINERS + 16 {
        let mut sv = symbol("visible", &format!("fn s{i}() {{}}"));
        (sv.symbol_id, sv.container_id) = (format!("s{i}"), format!("c{i}"));
        sv.display_name = format!("s{i}");
        let to = match i {
            1 => Some("s40"),
            60 => Some("s2"),
            _ => None,
        };
        sv.refs.extend(to.map(|to| DependencyEdge {
            to: to.into(),
            kind: EdgeKind::Calls,
        }));
        sv.rehash();
        let mut ctr = Container::new(format!("c{i}"), "toy", "file", format!("m{i}"), false);
        ctr.members = vec![format!("s{i}")];
        ctr.rehash();
        symbols.insert(format!("s{i}"), sv);
        containers.insert(format!("c{i}"), ctr);
    }
    Snapshot::from_maps(symbols, containers)
}

fn edited(base: &Snapshot, ids: &[&str]) -> Snapshot {
    let mut target = base.clone();
    for id in ids {
        let sv = target.symbols.get_mut(*id).unwrap();
        sv.body.push_str(" // edited");
        sv.rehash();
    }
    target.compute_id();
    target
}

fn projected(snap: &Snapshot, cid: &ContainerId) -> Snapshot {
    let mut members: BTreeMap<&ContainerId, Vec<&SymbolVersion>> = BTreeMap::new();
    for sv in snap.symbols.values() {
        members.entry(&sv.container_id).or_default().push(sv);
    }
    projection_slice(snap, &members, cid)
}

fn export(base: &Snapshot, target: &Snapshot, export: ExportPlan<'_>) -> SlicePlan {
    let groups = [vec!["s1".into()], vec!["s2".into()], vec!["s3".into()]];
    plan_export_slices(
        &VocabAdapter::default(),
        base,
        target,
        Some(&groups),
        &ValidationHints::default(),
        export,
    )
    .unwrap()
}

#[test]
fn export_plans_hold_only_what_each_slice_projects_from() {
    let base = repo();
    let target = edited(&base, &["s1", "s2", "s3"]);
    let groups = [vec!["s1".into()], vec!["s2".into()], vec!["s3".into()]];
    let options = SliceOptions {
        compute_snapshot_ids: false,
    };
    let full = plan_slices_with_options(
        &VocabAdapter::default(),
        &base,
        &target,
        Some(&groups),
        &ValidationHints::default(),
        options,
    )
    .unwrap();
    let views = export(
        &base,
        &target,
        ExportPlan {
            projection_only: true,
            ..ExportPlan::default()
        },
    );

    assert_eq!(views.slices.len(), 3);
    let stack: BTreeSet<&ContainerId> = full.slices.iter().flat_map(|s| &s.containers).collect();
    for (full, view) in full.slices.iter().zip(&views.slices) {
        assert_eq!(view.containers, full.containers);
        assert_eq!(view.checked, full.checked);
        assert_eq!(view.valid, full.valid);
        assert!(
            view.snapshot.symbols.len() < 8,
            "slice {} retains {} of {} symbols",
            view.index,
            view.snapshot.symbols.len(),
            full.snapshot.symbols.len()
        );
        for cid in &stack {
            assert_eq!(
                projected(&view.snapshot, cid),
                projected(&full.snapshot, cid),
                "slice {} projects {cid} differently",
                view.index
            );
        }
    }
}

#[test]
fn the_final_slice_also_checks_what_the_merge_left_unchecked() {
    let base = repo();
    let target = edited(&base, &["s1", "s2", "s3"]);
    let unchecked = BTreeSet::from(["s50".to_string()]);
    let plan = export(
        &base,
        &target,
        ExportPlan {
            final_checks: Some(&unchecked),
            projection_only: true,
        },
    );

    let checks: Vec<bool> = plan
        .slices
        .iter()
        .map(|slice| slice.checked.contains("s50"))
        .collect();
    assert_eq!(checks, vec![false, false, true]);
}

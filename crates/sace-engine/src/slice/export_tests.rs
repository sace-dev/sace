//! Transient PR export plans ([`super::plan_export_slices`]): views instead of whole
//! repositories per slice, and the merge's check carried by the final slice.

use super::{
    ExportPlan, PROJECTION_SLICE_MIN_CONTAINERS, SliceOptions, SlicePlan, plan_export_slices,
    plan_slices_with_options, projection_slice,
};
use crate::adapter::ValidationHints;
use crate::adapter::test_support::{VocabAdapter, symbol};
use sace_model::{
    Container, ContainerId, DepOrderEntry, DependencyEdge, EdgeKind, Snapshot, SymbolVersion,
};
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

fn assert_views_match_full(
    base: &Snapshot,
    target: &Snapshot,
    max_view_symbols: usize,
) -> SlicePlan {
    let groups = [vec!["s1".into()], vec!["s2".into()], vec!["s3".into()]];
    let options = SliceOptions {
        compute_snapshot_ids: false,
    };
    let full = plan_slices_with_options(
        &VocabAdapter::default(),
        base,
        target,
        Some(&groups),
        &ValidationHints::default(),
        options,
    )
    .unwrap();
    let views = export(
        base,
        target,
        ExportPlan {
            projection_only: true,
            ..ExportPlan::default()
        },
    );

    assert_eq!(views.slices.len(), full.slices.len());
    let stack: BTreeSet<&ContainerId> = full.slices.iter().flat_map(|s| &s.containers).collect();
    for (full_slice, view_slice) in full.slices.iter().zip(&views.slices) {
        assert_eq!(view_slice.containers, full_slice.containers);
        assert_eq!(view_slice.paths, full_slice.paths);
        assert_eq!(view_slice.checked, full_slice.checked);
        assert_eq!(view_slice.valid, full_slice.valid);
        assert!(
            view_slice.snapshot.symbols.len() < max_view_symbols,
            "slice {} retains {} of {} symbols (expected < {max_view_symbols})",
            view_slice.index,
            view_slice.snapshot.symbols.len(),
            full_slice.snapshot.symbols.len()
        );
        for cid in &stack {
            assert_eq!(
                projected(&view_slice.snapshot, cid),
                projected(&full_slice.snapshot, cid),
                "slice {} projects {cid} differently",
                view_slice.index
            );
        }
    }
    views
}

#[test]
fn export_plans_hold_only_what_each_slice_projects_from() {
    let base = repo();
    let target = edited(&base, &["s1", "s2", "s3"]);
    let views = assert_views_match_full(&base, &target, 8);
    assert_eq!(views.slices.len(), 3);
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

#[test]
fn export_views_stay_slim_on_path_rename_and_track_watchers() {
    let mut base = repo();
    let c61 = base.containers.get_mut("c61").unwrap();
    c61.dep_order.push(DepOrderEntry {
        container_id: "c2".into(),
        side_effect_only: true,
    });
    c61.rehash();
    let s56 = base.symbols.get_mut("s56").unwrap();
    s56.refs.insert(DependencyEdge {
        to: "s55".into(),
        kind: EdgeKind::Calls,
    });
    s56.rehash();
    let c57 = base.containers.get_mut("c57").unwrap();
    c57.dep_order.push(DepOrderEntry {
        container_id: "c55".into(),
        side_effect_only: true,
    });
    c57.rehash();
    base.compute_id();

    let mut target = edited(&base, &["s1", "s2", "s3"]);
    let c2 = target.containers.get_mut("c2").unwrap();
    c2.path_meta = "m2_renamed".into();
    c2.rehash();
    let c55 = target.containers.get_mut("c55").unwrap();
    c55.path_meta = "m55_renamed".into();
    c55.rehash();
    target.compute_id();

    let views = assert_views_match_full(&base, &target, 16);
    assert_eq!(views.slices.len(), 3);
    assert!(views.slices[0].containers.contains("c1"));
    assert!(views.slices[0].containers.contains("c55"));
    assert!(views.slices[0].containers.contains("c56"));
    assert!(views.slices[0].containers.contains("c57"));
    assert!(views.slices[1].containers.contains("c2"));
    assert!(views.slices[1].containers.contains("c60"));
    assert!(views.slices[1].containers.contains("c61"));
    assert!(views.slices[2].containers.contains("c3"));
}

#[test]
fn export_views_stay_slim_on_container_delete_and_track_watchers() {
    let mut base = repo();
    let c61 = base.containers.get_mut("c61").unwrap();
    c61.dep_order.push(DepOrderEntry {
        container_id: "c2".into(),
        side_effect_only: true,
    });
    c61.rehash();
    base.compute_id();

    let mut target = edited(&base, &["s1", "s3"]);
    let s2 = target.symbols.get_mut("s2").unwrap();
    s2.alive = false;
    s2.rehash();
    target.containers.remove("c2");
    target.compute_id();

    let views = assert_views_match_full(&base, &target, 16);
    assert_eq!(views.slices.len(), 3);
    assert!(views.slices[1].containers.contains("c2"));
    assert!(views.slices[1].containers.contains("c60"));
    assert!(views.slices[1].containers.contains("c61"));
    assert!(!views.slices[1].snapshot.containers.contains_key("c2"));
}

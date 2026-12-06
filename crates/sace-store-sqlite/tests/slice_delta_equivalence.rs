//! Strict equivalence and O(|edits|) scale tests for `SqliteStore::load_diff_snapshots`.

use sace_engine::{
    CommitPins, CompatClass, DeltaCommit, LanguageAdapter, ObjectStore, SoundnessMode, StoreError,
    ValidationHints,
    slice::{SlicePlan, plan_slices_with_hints},
};
use sace_model::{
    Commit, Container, ContainerId, Contract, DepOrderEntry, DependencyEdge, Diagnostic, EdgeKind,
    ProjectedContainer, Snapshot, SymbolId, SymbolVersion,
};
use sace_store_sqlite::SqliteStore;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

#[derive(Default)]
struct ProjectionCheckAdapter;

impl LanguageAdapter for ProjectionCheckAdapter {
    fn language(&self) -> &'static str {
        "toy"
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }
    fn compute_derived_writes(
        &self,
        _: &Snapshot,
        _: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }
    fn classify_compat(&self, a: &Contract, b: &Contract) -> CompatClass {
        if a.contract_hash == b.contract_hash {
            CompatClass::Identical
        } else {
            CompatClass::Breaking
        }
    }
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        snapshot
            .live_symbols()
            .filter(|(_, sv)| {
                sv.parent_id.as_ref() == Some(target)
                    || sv
                        .refs
                        .iter()
                        .any(|e| &e.to == target && e.kind != EdgeKind::Unresolved)
            })
            .map(|(id, _)| id.clone())
            .collect()
    }
    fn validate_scoped(&self, _: &Snapshot, _: &BTreeSet<SymbolId>) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("missing container {container_id}"))?;
        let mut members: Vec<&SymbolVersion> = snapshot
            .live_symbols()
            .filter(|(_, sv)| &sv.container_id == container_id)
            .map(|(_, sv)| sv)
            .collect();
        members.sort_by_key(|sv| (sv.order_rank, &sv.symbol_id));
        let mut imports = BTreeSet::new();
        for dep in &ctr.dep_order {
            if let Some(dc) = snapshot.containers.get(&dep.container_id) {
                imports.insert(format!("dep {}", dc.path_meta));
            }
        }
        for sv in &members {
            for edge in &sv.refs {
                if edge.kind == EdgeKind::Unresolved {
                    continue;
                }
                if let Some(target) = snapshot.symbols.get(&edge.to)
                    && &target.container_id != container_id
                {
                    let path = snapshot
                        .containers
                        .get(&target.container_id)
                        .map_or("", |c| c.path_meta.as_str());
                    imports.insert(format!(
                        "import {} from {path} (alive={})",
                        target.display_name, target.alive
                    ));
                }
            }
        }
        let mut text = String::new();
        for imp in imports {
            text.push_str(&imp);
            text.push('\n');
        }
        for sv in members {
            text.push_str(&sv.display_name);
            text.push_str(": ");
            text.push_str(&sv.body);
            text.push('\n');
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::new(),
        })
    }
}

fn make_sym(id: &str, ctr: &str, name: &str, body: &str, refs: &[&str]) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "toy".into(),
        kind: "function".into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: ctr.into(),
        parent_id: None,
        visibility: "pub".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("toy", format!("fn {name}()")),
        refs: refs
            .iter()
            .map(|to| DependencyEdge {
                to: (*to).into(),
                kind: EdgeKind::Calls,
            })
            .collect(),
        order_rank: 0,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: "c0".into(),
        meta_commit: "c0".into(),
        last_commit: "c0".into(),
        sym_ver: 0,
        source_line: None,
    };
    sv.rehash();
    sv
}

fn make_ctr(id: &str, path: &str, members: &[&str], deps: &[&str]) -> Container {
    let mut ctr = Container::new(id, "toy", "file", path, false);
    ctr.members = members.iter().map(|s| (*s).into()).collect();
    ctr.dep_order = deps
        .iter()
        .map(|d| DepOrderEntry {
            container_id: (*d).into(),
            side_effect_only: false,
        })
        .collect();
    ctr.rehash();
    ctr
}

fn commit_delta_step(
    store: &mut SqliteStore,
    ref_name: &str,
    parent: (&str, &str),
    seq: u64,
    delta_syms: &BTreeMap<SymbolId, SymbolVersion>,
    delta_ctrs: &BTreeMap<ContainerId, Container>,
    deleted_ctrs: &BTreeSet<ContainerId>,
) -> Result<(String, String), StoreError> {
    let new_snap_id = format!("snap_delta_{seq}");
    let touched: BTreeSet<SymbolId> = delta_syms.keys().cloned().collect();
    let commit = Commit::new(
        vec![parent.0.into()],
        new_snap_id.clone(),
        "test-agent",
        seq,
        touched,
    );
    let cid = store.commit_delta_full(DeltaCommit {
        ref_name,
        expected_parent_commit: parent.0,
        parent_snapshot_id: parent.1,
        new_snapshot_id: &new_snap_id,
        commit: &commit,
        delta_symbols: delta_syms,
        delta_containers: delta_ctrs,
        deleted_containers: deleted_ctrs,
        pins: CommitPins::NONE,
    })?;
    Ok((cid, new_snap_id))
}

fn assert_plans_strictly_equivalent(
    adapter: &ProjectionCheckAdapter,
    full_plan: &SlicePlan,
    scoped_plan: &SlicePlan,
) {
    assert_eq!(scoped_plan.base_snapshot_id, full_plan.base_snapshot_id);
    assert_eq!(scoped_plan.target_snapshot_id, full_plan.target_snapshot_id);
    assert_eq!(scoped_plan.slices.len(), full_plan.slices.len());
    for (full, scoped) in full_plan.slices.iter().zip(scoped_plan.slices.iter()) {
        assert_eq!(scoped.index, full.index);
        assert_eq!(scoped.symbols, full.symbols);
        assert_eq!(scoped.symbol_names, full.symbol_names);
        assert_eq!(scoped.containers, full.containers);
        assert_eq!(scoped.paths, full.paths);
        assert_eq!(scoped.checked, full.checked);
        assert_eq!(scoped.valid, full.valid);
        assert_eq!(scoped.diagnostics, full.diagnostics);
        for cid in &full.containers {
            let full_proj = adapter.project_container(&full.snapshot, cid);
            let scoped_proj = adapter.project_container(&scoped.snapshot, cid);
            assert_eq!(scoped_proj, full_proj, "projection mismatch on {cid}");
        }
    }
}

fn seed_edit_kinds_store() -> Result<(SqliteStore, String, String), StoreError> {
    let mut store = SqliteStore::open_in_memory(0)?;
    let symbols = BTreeMap::from([
        (
            "s_u1".into(),
            make_sym("s_u1", "c_utils", "u1", "return 1;", &[]),
        ),
        (
            "s_u2".into(),
            make_sym("s_u2", "c_utils", "u2", "return 2;", &[]),
        ),
        (
            "s_c1".into(),
            make_sym("s_c1", "c_core", "core_fn", "return u1();", &["s_u1"]),
        ),
        (
            "s_svc".into(),
            make_sym(
                "s_svc",
                "c_svc",
                "svc",
                "return u1() + core_fn();",
                &["s_u1", "s_c1"],
            ),
        ),
        (
            "s_del".into(),
            make_sym("s_del", "c_svc", "legacy", "return 0;", &[]),
        ),
        (
            "s_app".into(),
            make_sym(
                "s_app",
                "c_app",
                "app",
                "return core_fn() + legacy();",
                &["s_c1", "s_del"],
            ),
        ),
        (
            "s_un1".into(),
            make_sym("s_un1", "c_un1", "un1", "return 10;", &[]),
        ),
        (
            "s_un2".into(),
            make_sym("s_un2", "c_un2", "un2", "return un1();", &["s_un1"]),
        ),
    ]);
    let containers = BTreeMap::from([
        (
            "c_utils".into(),
            make_ctr("c_utils", "src/utils.toy", &["s_u1", "s_u2"], &[]),
        ),
        (
            "c_core".into(),
            make_ctr("c_core", "src/core.toy", &["s_c1"], &["c_utils"]),
        ),
        (
            "c_svc".into(),
            make_ctr(
                "c_svc",
                "src/svc.toy",
                &["s_svc", "s_del"],
                &["c_utils", "c_core"],
            ),
        ),
        (
            "c_app".into(),
            make_ctr("c_app", "src/app.toy", &["s_app"], &["c_core", "c_svc"]),
        ),
        (
            "c_un1".into(),
            make_ctr("c_un1", "src/un1.toy", &["s_un1"], &[]),
        ),
        (
            "c_un2".into(),
            make_ctr("c_un2", "src/un2.toy", &["s_un2"], &["c_un1"]),
        ),
    ]);
    let base_id = store.put_snapshot(Snapshot::from_maps(symbols, containers))?;
    let c0 = store.put_commit(Commit::new(
        vec![],
        base_id.clone(),
        "seed",
        0,
        BTreeSet::new(),
    ))?;
    store.cas_ref("main", None, c0.clone())?;
    let (empty_ctrs, empty_del) = (BTreeMap::new(), BTreeSet::new());

    let (c1, s1) = commit_delta_step(
        &mut store,
        "main",
        (&c0, &base_id),
        1,
        &BTreeMap::from([(
            "s_u1".into(),
            make_sym("s_u1", "c_utils", "u1", "return 100;", &[]),
        )]),
        &empty_ctrs,
        &empty_del,
    )?;
    let (c2, s2) = commit_delta_step(
        &mut store,
        "main",
        (&c1, &s1),
        2,
        &BTreeMap::from([(
            "s_c1".into(),
            make_sym("s_c1", "c_core", "core_renamed", "return u1();", &["s_u1"]),
        )]),
        &empty_ctrs,
        &empty_del,
    )?;
    let (c3, s3) = commit_delta_step(
        &mut store,
        "main",
        (&c2, &s2),
        3,
        &BTreeMap::from([(
            "s_extra".into(),
            make_sym("s_extra", "c_extra", "extra", "return un1();", &["s_un1"]),
        )]),
        &BTreeMap::from([(
            "c_extra".into(),
            make_ctr("c_extra", "src/extra.toy", &["s_extra"], &["c_un1"]),
        )]),
        &empty_del,
    )?;
    let mut del_tomb = make_sym("s_del", "c_svc", "legacy", "return 0;", &[]);
    del_tomb.alive = false;
    del_tomb.rehash();
    let app_v2 = make_sym("s_app", "c_app", "app", "return core_renamed();", &["s_c1"]);
    let svc_v2 = make_ctr("c_svc", "src/svc.toy", &["s_svc"], &["c_utils", "c_core"]);
    let (_c4, target_id) = commit_delta_step(
        &mut store,
        "main",
        (&c3, &s3),
        4,
        &BTreeMap::from([("s_del".into(), del_tomb), ("s_app".into(), app_v2)]),
        &BTreeMap::from([("c_svc".into(), svc_v2)]),
        &empty_del,
    )?;
    Ok((store, base_id, target_id))
}

#[test]
fn load_diff_snapshots_matches_full_planning_across_all_edit_kinds()
-> Result<(), Box<dyn std::error::Error>> {
    let (store, base_snap_id, target_snap_id) = seed_edit_kinds_store()?;
    let full_base = store.get_snapshot(&base_snap_id)?;
    let full_target = store.get_snapshot(&target_snap_id)?;
    let Some((scoped_base, scoped_target)) =
        store.load_diff_snapshots(&base_snap_id, &target_snap_id)?
    else {
        return Err("expected scoped diff fast path".into());
    };
    assert!(!scoped_base.containers.contains_key("c_un2"));
    assert!(!scoped_target.containers.contains_key("c_un2"));
    assert!(!scoped_base.symbols.contains_key("s_un2"));

    let adapter = ProjectionCheckAdapter;
    let hints = ValidationHints {
        base_matches_checkout: true,
        ..ValidationHints::default()
    };
    let full_plan = plan_slices_with_hints(&adapter, &full_base, &full_target, None, &hints)?;
    let scoped_plan = plan_slices_with_hints(&adapter, &scoped_base, &scoped_target, None, &hints)?;
    assert!(full_plan.slices.len() >= 3);
    assert_plans_strictly_equivalent(&adapter, &full_plan, &scoped_plan);
    Ok(())
}

#[test]
fn load_diff_snapshots_falls_back_on_container_rename_and_deletion()
-> Result<(), Box<dyn std::error::Error>> {
    let mut store = SqliteStore::open_in_memory(0)?;
    let symbols = BTreeMap::from([
        ("s_a".into(), make_sym("s_a", "c_a", "a", "return 1;", &[])),
        ("s_b".into(), make_sym("s_b", "c_b", "b", "return 2;", &[])),
    ]);
    let containers = BTreeMap::from([
        ("c_a".into(), make_ctr("c_a", "src/a.toy", &["s_a"], &[])),
        ("c_b".into(), make_ctr("c_b", "src/b.toy", &["s_b"], &[])),
    ]);
    let base_id = store.put_snapshot(Snapshot::from_maps(symbols, containers))?;
    let c0 = store.put_commit(Commit::new(
        vec![],
        base_id.clone(),
        "seed",
        0,
        BTreeSet::new(),
    ))?;
    store.cas_ref("main", None, c0.clone())?;

    let Some(same) = store.load_diff_snapshots(&base_id, &base_id)? else {
        return Err("expected identical snapshot fast path".into());
    };
    assert!(same.0.symbols.is_empty() && same.1.symbols.is_empty());
    assert!(store.load_diff_snapshots(&base_id, "missing").is_err());

    let empty_syms = BTreeMap::new();
    let empty_ctrs = BTreeMap::new();
    let empty_del = BTreeSet::new();

    let renamed_ctr = make_ctr("c_a", "src/a_renamed.toy", &["s_a"], &[]);
    let (c1, s1) = commit_delta_step(
        &mut store,
        "main",
        (&c0, &base_id),
        1,
        &empty_syms,
        &BTreeMap::from([("c_a".into(), renamed_ctr)]),
        &empty_del,
    )?;
    assert!(store.load_diff_snapshots(&base_id, &s1)?.is_none());

    let (_c2, s2) = commit_delta_step(
        &mut store,
        "main",
        (&c1, &s1),
        2,
        &empty_syms,
        &empty_ctrs,
        &BTreeSet::from(["c_b".into()]),
    )?;
    assert!(store.load_diff_snapshots(&s1, &s2)?.is_none());
    Ok(())
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "scale regression wall-clock timing benchmark"
)]
fn load_diff_snapshots_scales_o_edits_on_10k_symbol_sqlite_store()
-> Result<(), Box<dyn std::error::Error>> {
    let mut store = SqliteStore::open_in_memory(0)?;
    let mut symbols = BTreeMap::new();
    let mut containers = BTreeMap::new();
    for c in 0..1_000usize {
        let cid = format!("c_{c:04}");
        let mut members = Vec::with_capacity(10);
        for m in 0..10usize {
            let sid = format!("s_{c:04}_{m:02}");
            let sv = make_sym(&sid, &cid, &format!("f_{c}_{m}"), "return 1;", &[]);
            symbols.insert(sid.clone(), sv);
            members.push(sid);
        }
        let mut ctr = Container::new(&cid, "toy", "file", format!("src/m_{c:04}.toy"), false);
        ctr.members = members;
        ctr.rehash();
        containers.insert(cid, ctr);
    }
    let base_id = store.put_snapshot(Snapshot::from_maps(symbols, containers))?;
    let mut cur_c = store.put_commit(Commit::new(
        vec![],
        base_id.clone(),
        "seed",
        0,
        BTreeSet::new(),
    ))?;
    let mut cur_s = base_id.clone();
    store.cas_ref("main", None, cur_c.clone())?;

    let empty_ctrs = BTreeMap::new();
    let empty_del = BTreeSet::new();
    for step in 1..=4usize {
        let cid = format!("c_{step:04}");
        let sid = format!("s_{step:04}_00");
        let sv = make_sym(&sid, &cid, &format!("f_{step}_0"), "return 42;", &[]);
        (cur_c, cur_s) = commit_delta_step(
            &mut store,
            "main",
            (&cur_c, &cur_s),
            step as u64,
            &BTreeMap::from([(sid, sv)]),
            &empty_ctrs,
            &empty_del,
        )?;
    }

    let adapter = ProjectionCheckAdapter;
    let hints = ValidationHints {
        base_matches_checkout: true,
        ..ValidationHints::default()
    };

    let start = Instant::now();
    let Some((scoped_base, scoped_target)) = store.load_diff_snapshots(&base_id, &cur_s)? else {
        return Err("expected scoped fast path".into());
    };
    let scoped_plan = plan_slices_with_hints(&adapter, &scoped_base, &scoped_target, None, &hints)?;
    let elapsed_ms = start.elapsed().as_millis();
    eprintln!(
        "[slice_delta 10k bench] load_diff_snapshots + 4-slice plan = {elapsed_ms} ms (loaded {} ctrs / {} syms)",
        scoped_base.containers.len(),
        scoped_base.symbols.len(),
    );

    assert_eq!(scoped_base.containers.len(), 4);
    assert_eq!(scoped_target.containers.len(), 4);
    assert_eq!(scoped_base.symbols.len(), 40);
    assert_eq!(scoped_target.symbols.len(), 40);
    assert_eq!(scoped_plan.slices.len(), 4);
    assert!(
        elapsed_ms < 200,
        "10k-symbol SQLite diff load + 4-slice plan took {elapsed_ms}ms (budget: < 200ms)"
    );

    let full_base = store.get_snapshot(&base_id)?;
    let full_target = store.get_snapshot(&cur_s)?;
    let full_plan = plan_slices_with_hints(&adapter, &full_base, &full_target, None, &hints)?;
    assert_plans_strictly_equivalent(&adapter, &full_plan, &scoped_plan);
    Ok(())
}

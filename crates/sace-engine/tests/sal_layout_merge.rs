//! Regression tests for B1: `# sal-layout ` singleton invariant across `merge_imports`,
//! concurrent rebase, 3-way branch merge, and container staging/commit without stored bytes.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration tests unwrap setup values directly"
)]

use sace_engine::{
    CommitEngine, CommitError, CompatClass, LanguageAdapter, MemoryStore, MergeConflict,
    MergeEngine, MergeOutcome, MergeResolution, ObjectStore, SoundnessMode, merge_imports,
};
use sace_model::{
    Commit, CommitId, Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot,
    SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};

const LAYOUT_A: &str = r#"# sal-layout {"gap":"\n\n"}"#;
const LAYOUT_B: &str = r#"# sal-layout {"end":"\n\n"}"#;
const LAYOUT_C: &str = r#"# sal-layout {"as_written":true}"#;

#[derive(Debug)]
struct SalTestAdapter;

impl LanguageAdapter for SalTestAdapter {
    fn language(&self) -> &'static str {
        "sal"
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }
    fn compute_derived_writes(
        &self,
        _snapshot: &Snapshot,
        _writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }
    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.contract_hash == new.contract_hash {
            CompatClass::Identical
        } else {
            CompatClass::Breaking
        }
    }
    fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }
    fn validate_scoped(
        &self,
        _overlay_snapshot: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
    fn project_container(
        &self,
        _snapshot: &Snapshot,
        _container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Ok(ProjectedContainer {
            files: BTreeMap::new(),
            maps: BTreeMap::new(),
        })
    }
}

fn seed_store(imports: &[&str]) -> MemoryStore {
    let mut ctr = Container::new("ctr_a", "sal", "file", "a.sal", false);
    ctr.external_imports = imports.iter().map(|s| (*s).to_owned()).collect();
    ctr.members.push("sym_f".into());
    ctr.rehash();
    let mut sym = SymbolVersion {
        symbol_id: "sym_f".into(),
        alive: true,
        language: "sal".into(),
        kind: "function".into(),
        display_name: "f".into(),
        namespace: "app".into(),
        container_id: "ctr_a".into(),
        parent_id: None,
        visibility: "pub".into(),
        body: "function f() do 1 end".into(),
        doc: String::new(),
        contract: Contract::new("sal", "fn f()"),
        refs: BTreeSet::new(),
        order_rank: 0,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 1,
        source_line: None,
    };
    sym.rehash();
    let snap = Snapshot::from_maps(
        BTreeMap::from([("sym_f".into(), sym)]),
        BTreeMap::from([("ctr_a".into(), ctr)]),
    );
    let (store, _) = MemoryStore::init_with_root(snap, "main");
    store
}

fn branch_imports(
    store: &mut MemoryStore,
    parent: &CommitId,
    tag: &str,
    imports: Vec<String>,
) -> CommitId {
    let base = store.get_commit(parent).unwrap();
    let mut snap = store.get_snapshot(&base.snapshot_id).unwrap();
    let ctr = snap.containers.get_mut("ctr_a").unwrap();
    ctr.external_imports = imports;
    ctr.rehash();
    snap.compute_id();
    let snap_id = store.put_snapshot(snap).unwrap();
    let commit = Commit::new(
        vec![parent.clone()],
        snap_id,
        tag,
        base.seq + 1,
        BTreeSet::new(),
    );
    store.put_commit(commit).unwrap()
}

#[test]
fn merge_imports_deduplicates_identical_sal_layout_and_conflicts_on_distinct() {
    let base: Vec<String> = vec!["use foo".into()];
    let ours_a = vec!["use foo".into(), LAYOUT_A.into()];
    let theirs_a = vec!["use foo".into(), "use bar".into(), LAYOUT_A.into()];
    let theirs_b = vec!["use foo".into(), LAYOUT_B.into()];

    // Identical layout added by both sides deduplicates to one.
    let merged = merge_imports(&base, &ours_a, &theirs_a).expect("identical layouts merge");
    assert_eq!(
        merged
            .iter()
            .filter(|l| l.starts_with("# sal-layout "))
            .count(),
        1
    );
    assert!(merged.contains(&"use bar".to_owned()));

    // Distinct layouts added from empty base conflict.
    assert_eq!(merge_imports(&base, &ours_a, &theirs_b), None);

    // Distinct modifications of an existing layout conflict.
    let base_a = vec![LAYOUT_A.into()];
    assert_eq!(
        merge_imports(&base_a, &[LAYOUT_B.into()], &[LAYOUT_C.into()]),
        None
    );

    // Deleting vs modifying an existing layout conflicts.
    assert_eq!(merge_imports(&base_a, &[], &[LAYOUT_B.into()]), None);
    assert_eq!(merge_imports(&base_a, &[LAYOUT_B.into()], &[]), None);

    // One side changes layout while the other adds an ordinary import -> clean merge.
    let merged = merge_imports(
        &base_a,
        &[LAYOUT_A.into(), "use extra".into()],
        &[LAYOUT_B.into()],
    )
    .expect("single-sided layout change merges");
    assert_eq!(merged, vec![LAYOUT_B.to_owned(), "use extra".to_owned()]);
}

#[test]
fn rebase_tx_conflicts_on_distinct_sal_layouts_and_merges_identical() {
    let adapter = SalTestAdapter;

    // Distinct layouts: rebase flags conflict and commit refuses with ContainerConflict.
    let mut store = seed_store(&[]);
    let mut engine = CommitEngine::new(1);
    let tx1 = engine.begin_tx(&mut store, "a1", "main").unwrap();
    let tx2 = engine.begin_tx(&mut store, "a2", "main").unwrap();
    engine
        .stage_update_container_imports(
            &store,
            &adapter,
            tx1,
            "ctr_a".into(),
            vec![LAYOUT_A.into()],
        )
        .unwrap();
    engine
        .stage_update_container_imports(
            &store,
            &adapter,
            tx2,
            "ctr_a".into(),
            vec![LAYOUT_B.into()],
        )
        .unwrap();
    engine.commit(&mut store, &adapter, tx1).unwrap();

    let report = engine.rebase_tx(&mut store, &adapter, tx2).unwrap();
    assert_eq!(report.conflicting_containers, vec!["ctr_a".to_owned()]);
    assert!(report.merged_containers.is_empty());
    let err = engine.commit(&mut store, &adapter, tx2).unwrap_err();
    assert!(matches!(err, CommitError::ContainerConflict(_)), "{err}");

    // Identical layouts: rebase deduplicates cleanly and commit keeps exactly one layout line.
    let mut store = seed_store(&[]);
    let mut engine = CommitEngine::new(1);
    let tx1 = engine.begin_tx(&mut store, "a1", "main").unwrap();
    let tx2 = engine.begin_tx(&mut store, "a2", "main").unwrap();
    engine
        .stage_update_container_imports(
            &store,
            &adapter,
            tx1,
            "ctr_a".into(),
            vec!["use x".into(), LAYOUT_A.into()],
        )
        .unwrap();
    engine
        .stage_update_container_imports(
            &store,
            &adapter,
            tx2,
            "ctr_a".into(),
            vec!["use y".into(), LAYOUT_A.into()],
        )
        .unwrap();
    engine.commit(&mut store, &adapter, tx1).unwrap();

    let report = engine.rebase_tx(&mut store, &adapter, tx2).unwrap();
    assert!(report.conflicting_containers.is_empty());
    assert_eq!(report.merged_containers, vec!["ctr_a".to_owned()]);
    let landed = engine.commit(&mut store, &adapter, tx2).unwrap();
    let snap = store.get_snapshot(&landed.snapshot_id).unwrap();
    let imports = &snap.containers["ctr_a"].external_imports;
    assert_eq!(
        imports
            .iter()
            .filter(|l| l.starts_with("# sal-layout "))
            .count(),
        1,
        "{imports:?}"
    );
}

#[test]
fn three_way_branch_merge_conflicts_on_distinct_sal_layouts_and_deduplicates_identical() {
    let adapter = SalTestAdapter;

    // Distinct layouts on b1 and b2 conflict.
    let mut store = seed_store(&[]);
    let root = store.get_ref("main").unwrap();
    let c1 = branch_imports(&mut store, &root, "b1", vec![LAYOUT_A.into()]);
    let c2 = branch_imports(&mut store, &root, "b2", vec![LAYOUT_B.into()]);
    match MergeEngine::merge_commits(&store, &adapter, &[c1.clone(), c2.clone()]).unwrap() {
        MergeOutcome::Conflicts(conflicts) => {
            assert!(
                conflicts.iter().any(|c| {
                    matches!(c, MergeConflict::SemanticConflict(diags) if diags.iter().any(|d| {
                        d.symbol_id == "ctr_a" && d.message.contains("external_imports")
                    }))
                }),
                "{conflicts:?}"
            );
        }
        MergeOutcome::Merged(snap) => {
            panic!(
                "expected conflict, got merged imports: {:?}",
                snap.containers["ctr_a"].external_imports
            );
        }
    }

    // Passing a ContainerFix with two layout lines is also rejected.
    let mut bad_fix = BTreeMap::new();
    bad_fix.insert(
        "ctr_a".to_owned(),
        MergeResolution::Container {
            external_imports: Some(vec![LAYOUT_A.into(), LAYOUT_B.into()]),
            dep_order: None,
        },
    );
    assert!(matches!(
        MergeEngine::merge_commits_with_resolutions(&store, &adapter, &[c1, c2], &bad_fix).unwrap(),
        MergeOutcome::Conflicts(_)
    ));

    // Identical layouts on b1 and b2 merge cleanly with one layout line.
    let mut store = seed_store(&[]);
    let root = store.get_ref("main").unwrap();
    let c1 = branch_imports(
        &mut store,
        &root,
        "b1",
        vec!["use one".into(), LAYOUT_A.into()],
    );
    let c2 = branch_imports(
        &mut store,
        &root,
        "b2",
        vec!["use two".into(), LAYOUT_A.into()],
    );
    match MergeEngine::merge_commits(&store, &adapter, &[c1, c2]).unwrap() {
        MergeOutcome::Merged(snap) => {
            let imports = &snap.containers["ctr_a"].external_imports;
            assert_eq!(
                imports
                    .iter()
                    .filter(|l| l.starts_with("# sal-layout "))
                    .count(),
                1,
                "{imports:?}"
            );
            assert!(imports.contains(&"use one".to_owned()));
            assert!(imports.contains(&"use two".to_owned()));
        }
        MergeOutcome::Conflicts(conflicts) => panic!("expected clean merge, got: {conflicts:?}"),
    }
}

#[test]
fn staging_rejects_duplicate_or_unreadable_sal_layout_without_stored_bytes() {
    let adapter = SalTestAdapter;
    let mut store = seed_store(&[]);
    let mut engine = CommitEngine::new(1);
    let tx = engine.begin_tx(&mut store, "a1", "main").unwrap();

    for bad in [
        vec![LAYOUT_A.into(), LAYOUT_B.into()],
        vec!["# sal-layout not-json".into()],
        vec![r#"# sal-layout {"as_written": 123}"#.into()],
    ] {
        let err = engine
            .stage_update_container_imports(&store, &adapter, tx, "ctr_a".into(), bad.clone())
            .unwrap_err();
        assert!(
            matches!(err, CommitError::ValidationFailed(_)),
            "{bad:?} -> {err}"
        );
    }

    let mut bad_ctr = Container::new("ctr_b", "sal", "file", "b.sal", false);
    bad_ctr.external_imports = vec![LAYOUT_A.into(), LAYOUT_B.into()];
    let err = engine
        .stage_create_container(&store, tx, bad_ctr)
        .unwrap_err();
    assert!(matches!(err, CommitError::ValidationFailed(_)), "{err}");
}

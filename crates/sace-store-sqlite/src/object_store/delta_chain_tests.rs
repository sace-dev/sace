//! Regression tests for Blocker 1 (#102): atomic `commit_delta_chain_cas` inside ONE

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "unit test"
)]
//! `IMMEDIATE` `SQLite` transaction.

use crate::SqliteStore;
use sace_engine::{CommitPins, DeltaCommit, ObjectStore, StoreError};
use sace_model::{Commit, Container, ContainerId, Contract, Snapshot, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

#[test]
fn commit_delta_chain_cas_is_atomic_and_rolls_back_on_error_or_cas_loss() {
    let chain_sym = |id: &str, cid: &str, body: &str| {
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "rust".into(),
            kind: "function".into(),
            display_name: id.into(),
            namespace: "value".into(),
            container_id: cid.into(),
            parent_id: None,
            visibility: "pub".into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new("rust", format!("fn {id}();")),
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        sv
    };
    let mut store = SqliteStore::open_in_memory(4).unwrap();
    let mut c0 = Container::new("c0", "rust", "module", "src/a.rs", false);
    c0.members = vec!["s0".into(), "s1".into()];
    c0.rehash();
    let root_snap = Snapshot::from_maps(
        BTreeMap::from([
            ("s0".into(), chain_sym("s0", "c0", "fn s0() {}")),
            ("s1".into(), chain_sym("s1", "c0", "fn s1() {}")),
        ]),
        BTreeMap::from([("c0".into(), c0)]),
    );
    let root = store.ensure_root(root_snap, "main").unwrap();
    let root_commit = store.get_commit(&root).unwrap();
    let d0_syms = BTreeMap::from([("s0".to_string(), chain_sym("s0", "c0", "fn s0() { 1; }"))]);
    let d1_syms = BTreeMap::from([("s1".to_string(), chain_sym("s1", "c0", "fn s1() { 2; }"))]);
    let empty_ctrs: BTreeMap<ContainerId, Container> = BTreeMap::new();
    let empty_deleted: BTreeSet<ContainerId> = BTreeSet::new();
    let c1 = Commit::new(
        vec![root.clone()],
        "snap-chain-1".into(),
        "a1",
        root_commit.seq + 1,
        BTreeSet::from(["s0".to_string()]),
    );
    let c2 = Commit::new(
        vec![c1.commit_id.clone()],
        "snap-chain-2".into(),
        "a2",
        root_commit.seq + 2,
        BTreeSet::from(["s1".to_string()]),
    );
    let c1_id = c1.commit_id.clone();
    let c2_id = c2.commit_id.clone();
    let deltas = [
        DeltaCommit {
            ref_name: "main",
            expected_parent_commit: &root,
            parent_snapshot_id: &root_commit.snapshot_id,
            new_snapshot_id: "snap-chain-1",
            commit: &c1,
            delta_symbols: &d0_syms,
            delta_containers: &empty_ctrs,
            deleted_containers: &empty_deleted,
            pins: CommitPins::default(),
        },
        DeltaCommit {
            ref_name: "main",
            expected_parent_commit: &c1_id,
            parent_snapshot_id: "snap-chain-1",
            new_snapshot_id: "snap-chain-2",
            commit: &c2,
            delta_symbols: &d1_syms,
            delta_containers: &empty_ctrs,
            deleted_containers: &empty_deleted,
            pins: CommitPins::default(),
        },
    ];

    // 1. Injected SQLite failure on step 2 must roll back step 1 completely.
    store
        .conn()
        .execute_batch(&format!(
            "CREATE TRIGGER abort_step2 BEFORE INSERT ON commits \
             WHEN NEW.commit_id = '{c2_id}' \
             BEGIN SELECT RAISE(ABORT, 'boom-step2'); END;"
        ))
        .unwrap();
    let err = store.commit_delta_chain_cas(&deltas).unwrap_err();
    assert!(err.to_string().contains("boom-step2"), "{err}");
    assert_eq!(store.get_ref("main").unwrap(), root, "ref must not advance");
    assert!(
        store.get_commit(&c1_id).is_err(),
        "step 1 commit must not leak"
    );
    assert!(
        store.get_snapshot("snap-chain-1").is_err(),
        "step 1 snapshot must not leak"
    );

    // 2. Removing the trigger allows the full 2-step chain to land atomically.
    store
        .conn()
        .execute_batch("DROP TRIGGER abort_step2;")
        .unwrap();
    let head = store.commit_delta_chain_cas(&deltas).unwrap();
    assert_eq!(head, c2_id);
    assert_eq!(store.get_ref("main").unwrap(), c2_id);
    assert!(store.get_commit(&c1_id).is_ok());
    assert!(store.get_commit(&c2_id).is_ok());

    // 3. Replaying against stale expected_parent_commit returns CasFailed with unchanged ref.
    let err_cas = store.commit_delta_chain_cas(&deltas[..1]).unwrap_err();
    assert!(
        matches!(err_cas, StoreError::CasFailed { .. }),
        "{err_cas:?}"
    );
    assert_eq!(store.get_ref("main").unwrap(), c2_id);
}

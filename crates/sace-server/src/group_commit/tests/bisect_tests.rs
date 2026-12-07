use super::{Probe, repo, sqlite_repo, sym, tx};
use crate::compiler_pool::SharedStore;
use crate::group_commit::{GroupCommitConfig, GroupCommitter, GroupTxOutcome, PendingCommit};
use sace_engine::{CommitError, CommitMeta, MemoryStore, ObjectStore};
use sace_model::{Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use sace_store_sqlite::SqliteStore;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

#[test]
fn culprit_first_falls_back_on_cross_tx_ref_coupling() {
    // 4-tx batch where tx 1 updates `s0`'s contract and tx 2 (`s1`, with ref to `s0`) expects
    // old `s0` contract. Union pass fails ONLY on `s1`, yet `tx_has_peer_coupling` blocks
    // premature culprit rejection and falls back to `n/2`, landing `tx 1`, `tx 3`, `tx 4`.
    let store = sqlite_repo(4);
    let probe = Arc::new(Probe::default());
    let gc = GroupCommitter::new(store.clone(), probe.clone(), GroupCommitConfig::default());
    let report = gc
        .commit_batch(
            probe.as_ref(),
            vec![
                PendingCommit {
                    tx: tx(
                        &store,
                        1,
                        vec![sym_with_edges("s0", "c0", "v2", "fn(i32)", &[])],
                    ),
                    meta: CommitMeta::default(),
                },
                PendingCommit {
                    tx: tx(
                        &store,
                        2,
                        vec![sym_with_edges(
                            "s1",
                            "c1",
                            "expects s0 fn()",
                            "fn()",
                            &["s0"],
                        )],
                    ),
                    meta: CommitMeta::default(),
                },
                PendingCommit {
                    tx: tx(&store, 3, vec![sym("s2", "c2", "v2")]),
                    meta: CommitMeta::default(),
                },
                PendingCommit {
                    tx: tx(&store, 4, vec![sym("s3", "c3", "v2")]),
                    meta: CommitMeta::default(),
                },
            ],
        )
        .unwrap();
    assert!(
        report.validation_passes > 2,
        "cross-tx edge must disable 2-pass culprit fast path, got {} passes",
        report.validation_passes
    );
    assert!(matches!(
        report.outcome(1),
        Some(GroupTxOutcome::Committed { .. })
    ));
    assert!(matches!(
        report.outcome(2),
        Some(GroupTxOutcome::Rejected(_))
    ));
    assert!(matches!(
        report.outcome(3),
        Some(GroupTxOutcome::Committed { .. })
    ));
    assert!(matches!(
        report.outcome(4),
        Some(GroupTxOutcome::Committed { .. })
    ));
}

#[test]
fn culprit_first_falls_back_on_multi_tx_shared_container_and_untouched_diag() {
    // 1. Multi-tx failures (2 broken out of 4): falls back cleanly beyond 2 passes
    let store = repo(4);
    let probe = Arc::new(Probe::default());
    let gc = GroupCommitter::new(store.clone(), probe.clone(), GroupCommitConfig::default());
    let r1 = gc
        .commit_batch(
            probe.as_ref(),
            vec![
                PendingCommit {
                    tx: tx(&store, 1, vec![sym("s0", "c0", "BAD")]),
                    meta: CommitMeta::default(),
                },
                PendingCommit {
                    tx: tx(&store, 2, vec![sym("s1", "c1", "v2")]),
                    meta: CommitMeta::default(),
                },
                PendingCommit {
                    tx: tx(&store, 3, vec![sym("s2", "c2", "BAD")]),
                    meta: CommitMeta::default(),
                },
                PendingCommit {
                    tx: tx(&store, 4, vec![sym("s3", "c3", "v2")]),
                    meta: CommitMeta::default(),
                },
            ],
        )
        .unwrap();
    assert!(r1.validation_passes > 2);
    assert!(matches!(r1.outcome(1), Some(GroupTxOutcome::Rejected(_))));
    assert!(matches!(r1.outcome(3), Some(GroupTxOutcome::Rejected(_))));
    assert!(matches!(
        r1.outcome(2),
        Some(GroupTxOutcome::Committed { .. })
    ));
    assert!(matches!(
        r1.outcome(4),
        Some(GroupTxOutcome::Committed { .. })
    ));

    // 2. Shared container: two txs writing distinct symbols inside c0 -> container_owners[c0].len() > 1
    let mut c0 = Container::new(
        "c0".to_string(),
        "test",
        "module",
        "c0.test".to_string(),
        false,
    );
    c0.members = vec!["sa".into(), "sb".into()];
    c0.rehash();
    let (s_shared, _) = MemoryStore::init_with_root(
        Snapshot::from_maps(
            BTreeMap::from([
                ("sa".into(), sym("sa", "c0", "v1")),
                ("sb".into(), sym("sb", "c0", "v1")),
            ]),
            BTreeMap::from([("c0".into(), c0)]),
        ),
        "main",
    );
    let shared_store = Arc::new(Mutex::new(s_shared));
    let gc_shared = GroupCommitter::new(
        shared_store.clone(),
        probe.clone(),
        GroupCommitConfig::default(),
    );
    let r2 = gc_shared
        .commit_batch(
            probe.as_ref(),
            vec![
                PendingCommit {
                    tx: tx(&shared_store, 1, vec![sym("sa", "c0", "BAD")]),
                    meta: CommitMeta::default(),
                },
                PendingCommit {
                    tx: tx(&shared_store, 2, vec![sym("sb", "c0", "v2")]),
                    meta: CommitMeta::default(),
                },
            ],
        )
        .unwrap();
    assert_eq!(
        r2.validation_passes, 3,
        "shared container must fall back to n/2 split"
    );
    assert!(matches!(r2.outcome(1), Some(GroupTxOutcome::Rejected(_))));
    assert!(matches!(
        r2.outcome(2),
        Some(GroupTxOutcome::Committed { .. })
    ));

    // 3. Untouched-container diagnostic (points at s3 not written by tx 1 or tx 2): falls back to n/2
    let store3 = repo(4);
    let gc3 = GroupCommitter::new(store3.clone(), probe.clone(), GroupCommitConfig::default());
    let r3 = gc3
        .commit_batch(
            probe.as_ref(),
            vec![
                PendingCommit {
                    tx: tx(&store3, 1, vec![sym("s0", "c0", "fail_other s3")]),
                    meta: CommitMeta::default(),
                },
                PendingCommit {
                    tx: tx(&store3, 2, vec![sym("s1", "c1", "v2")]),
                    meta: CommitMeta::default(),
                },
            ],
        )
        .unwrap();
    assert_eq!(
        r3.validation_passes, 3,
        "untouched diagnostic symbol must fall back to n/2"
    );
    assert!(matches!(r3.outcome(1), Some(GroupTxOutcome::Rejected(_))));
    assert!(matches!(
        r3.outcome(2),
        Some(GroupTxOutcome::Committed { .. })
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn culprit_first_isolates_one_broken_tx_out_of_eight_in_two_passes() {
    for is_sqlite in [false, true] {
        let store_mem;
        let store_sql;
        let (shared, pending): (SharedStore, Vec<PendingCommit>) = if is_sqlite {
            store_sql = sqlite_repo(8);
            let p = (0..8u64)
                .map(|i| PendingCommit {
                    tx: tx(
                        &store_sql,
                        i + 1,
                        vec![sym(
                            &format!("s{i}"),
                            &format!("c{i}"),
                            if i == 2 { "BAD" } else { "v2" },
                        )],
                    ),
                    meta: CommitMeta::default(),
                })
                .collect();
            (store_sql.clone(), p)
        } else {
            store_mem = repo(8);
            let p = (0..8u64)
                .map(|i| PendingCommit {
                    tx: tx(
                        &store_mem,
                        i + 1,
                        vec![sym(
                            &format!("s{i}"),
                            &format!("c{i}"),
                            if i == 2 { "BAD" } else { "v2" },
                        )],
                    ),
                    meta: CommitMeta::default(),
                })
                .collect();
            (store_mem.clone(), p)
        };
        let probe = Arc::new(Probe::default());
        let gc = Arc::new(GroupCommitter::new(
            shared,
            probe.clone(),
            GroupCommitConfig::default(),
        ));
        let report = gc.commit_batch(probe.as_ref(), pending.clone()).unwrap();
        assert_eq!(
            report.validation_passes, 3,
            "sqlite={is_sqlite}: O(1) verified culprit isolate (3 passes vs 7 binary)"
        );
        assert_eq!(report.bisects, 1, "sqlite={is_sqlite}");
        assert!(matches!(
            report.outcome(3),
            Some(GroupTxOutcome::Rejected(CommitError::ValidationFailed(_)))
        ));
        for id in [1u64, 2, 4, 5, 6, 7, 8] {
            assert!(
                matches!(report.outcome(id), Some(GroupTxOutcome::Committed { .. })),
                "sqlite={is_sqlite}: good tx {id} must commit"
            );
        }
        // Async path with SqliteStore fresh repo also hits O(1) 2-pass isolation
        if is_sqlite {
            let store2 = sqlite_repo(8);
            let p2: Vec<PendingCommit> = (0..8u64)
                .map(|i| PendingCommit {
                    tx: tx(
                        &store2,
                        i + 1,
                        vec![sym(
                            &format!("s{i}"),
                            &format!("c{i}"),
                            if i == 4 { "BAD" } else { "v2" },
                        )],
                    ),
                    meta: CommitMeta::default(),
                })
                .collect();
            let probe2 = Arc::new(Probe::default());
            let gc2 = Arc::new(GroupCommitter::new(
                store2,
                probe2.clone(),
                GroupCommitConfig::default(),
            ));
            let r2 = gc2.commit_batch_async(p2).await.unwrap();
            assert_eq!(r2.validation_passes, 3);
            assert!(matches!(r2.outcome(5), Some(GroupTxOutcome::Rejected(_))));
            for id in [1u64, 2, 3, 4, 6, 7, 8] {
                assert!(matches!(
                    r2.outcome(id),
                    Some(GroupTxOutcome::Committed { .. })
                ));
            }
        }
    }
}

// @sace-calls sym_with_edges
fn sym_with_edges(id: &str, ctr: &str, body: &str, surface: &str, deps: &[&str]) -> SymbolVersion {
    let mut sv = sym(id, ctr, body);
    sv.contract = Contract::new("test", surface);
    sv.refs = deps
        .iter()
        .map(|d| DependencyEdge {
            to: (*d).to_string(),
            kind: EdgeKind::Calls,
        })
        .collect();
    sv.rehash();
    sv
}

/// Regression (Blocker 1): `[tx0, tx1(create dup), tx2(delete old dup)]` on `SqliteStore` must
/// never partially commit `tx0` and then report `tx0` as `Rejected` (sync & async).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_delta_batch_sequential_scope_collision_never_partially_commits() {
    for is_async in [false, true] {
        let mut c0 = Container::new("c0", "test", "module", "c0.test", false);
        c0.members = vec!["s0".into()];
        c0.rehash();
        let mut c1 = Container::new("c1", "test", "module", "c1.test", false);
        c1.members = vec!["s2".into()];
        c1.rehash();
        let mut s2 = sym("s2", "c1", "v1");
        s2.display_name = "dup".into();
        s2.rehash();
        let mut store = SqliteStore::open_in_memory(8).unwrap();
        store
            .ensure_root(
                Snapshot::from_maps(
                    BTreeMap::from([
                        ("s0".into(), sym("s0", "c0", "v1")),
                        ("s2".into(), s2.clone()),
                    ]),
                    BTreeMap::from([("c0".into(), c0), ("c1".into(), c1)]),
                ),
                "main",
            )
            .unwrap();
        let store = Arc::new(Mutex::new(store));
        let mut s1_dup = sym("s1", "c1", "v2");
        s1_dup.display_name = "dup".into();
        s1_dup.rehash();
        let mut s2_del = s2;
        s2_del.alive = false;
        s2_del.rehash();
        let pending = vec![
            PendingCommit {
                tx: tx(&store, 1, vec![sym("s0", "c0", "v2")]),
                meta: CommitMeta::default(),
            },
            PendingCommit {
                tx: tx(&store, 2, vec![s1_dup]),
                meta: CommitMeta::default(),
            },
            PendingCommit {
                tx: tx(&store, 3, vec![s2_del]),
                meta: CommitMeta::default(),
            },
        ];
        let probe = Arc::new(Probe::default());
        let gc = Arc::new(GroupCommitter::new(
            store.clone(),
            probe.clone(),
            GroupCommitConfig::default(),
        ));
        let report = if is_async {
            gc.commit_batch_async(pending).await.unwrap()
        } else {
            gc.commit_batch(probe.as_ref(), pending).unwrap()
        };
        assert!(
            matches!(report.outcome(1), Some(GroupTxOutcome::Committed { .. })),
            "async={is_async}: tx0 must commit, got {:?}",
            report.outcome(1)
        );
        assert!(
            matches!(report.outcome(2), Some(GroupTxOutcome::Rejected(_))),
            "async={is_async}: tx1 must fail with scope collision, got {:?}",
            report.outcome(2)
        );
        assert!(
            matches!(report.outcome(3), Some(GroupTxOutcome::Committed { .. })),
            "async={is_async}: tx2 must commit, got {:?}",
            report.outcome(3)
        );
        let s = store.lock().unwrap();
        let tip = s.get_ref("main").unwrap();
        let snap = s
            .get_snapshot(&s.get_commit(&tip).unwrap().snapshot_id)
            .unwrap();
        assert_eq!(snap.symbols["s0"].body, "v2");
        assert!(!snap.symbols["s2"].alive);
        assert!(!snap.symbols.contains_key("s1"));
    }
}

/// Regression (Blocker 2A & 2B): untouched caller `u0` in `c0` broken by `tx1` in `c1`, and an
/// indirect peer-caused diagnostic pointing directly at `tx0`'s symbol, must NEVER reject `tx0`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn culprit_first_never_rejects_valid_tx_on_untouched_sibling_or_indirect_diag() {
    // (a) Untouched sibling caller `u0` in `c0` calls `s1` in `c1`; `tx0` edits `s0` in `c0`.
    for is_async in [false, true] {
        let mut c0 = Container::new("c0", "test", "module", "c0.test", false);
        c0.members = vec!["s0".into(), "u0".into()];
        c0.rehash();
        let mut c1 = Container::new("c1", "test", "module", "c1.test", false);
        c1.members = vec!["s1".into()];
        c1.rehash();
        let mut store = SqliteStore::open_in_memory(8).unwrap();
        store
            .ensure_root(
                Snapshot::from_maps(
                    BTreeMap::from([
                        ("s0".into(), sym_with_edges("s0", "c0", "v1", "fn()", &[])),
                        (
                            "u0".into(),
                            sym_with_edges("u0", "c0", "expects s1 fn()", "fn()", &["s1"]),
                        ),
                        ("s1".into(), sym_with_edges("s1", "c1", "v1", "fn()", &[])),
                    ]),
                    BTreeMap::from([("c0".into(), c0), ("c1".into(), c1)]),
                ),
                "main",
            )
            .unwrap();
        let store = Arc::new(Mutex::new(store));
        let pending = vec![
            PendingCommit {
                tx: tx(
                    &store,
                    1,
                    vec![sym_with_edges("s0", "c0", "v2", "fn()", &[])],
                ),
                meta: CommitMeta::default(),
            },
            PendingCommit {
                tx: tx(
                    &store,
                    2,
                    vec![sym_with_edges("s1", "c1", "v2", "fn(i32)", &[])],
                ),
                meta: CommitMeta::default(),
            },
        ];
        let probe = Arc::new(Probe::default());
        let gc = Arc::new(GroupCommitter::new(
            store.clone(),
            probe.clone(),
            GroupCommitConfig::default(),
        ));
        let rep = if is_async {
            gc.commit_batch_async(pending).await.unwrap()
        } else {
            gc.commit_batch(probe.as_ref(), pending).unwrap()
        };
        assert!(
            matches!(rep.outcome(1), Some(GroupTxOutcome::Committed { .. })),
            "async={is_async}: valid tx0 must land, got {:?}",
            rep.outcome(1)
        );
        assert!(
            matches!(rep.outcome(2), Some(GroupTxOutcome::Rejected(_))),
            "async={is_async}: bad tx1 must reject, got {:?}",
            rep.outcome(2)
        );
    }
    // (b) Indirect diagnostic directly on `s0` caused by uncoupled peer `tx1` (`fail_other s0`): hSound verifies `[tx0]` alone and lands it!
    for is_async in [false, true] {
        let store = sqlite_repo(2);
        let pending = vec![
            PendingCommit {
                tx: tx(&store, 1, vec![sym("s0", "c0", "v2")]),
                meta: CommitMeta::default(),
            },
            PendingCommit {
                tx: tx(&store, 2, vec![sym("s1", "c1", "fail_other s0")]),
                meta: CommitMeta::default(),
            },
        ];
        let probe = Arc::new(Probe::default());
        let gc = Arc::new(GroupCommitter::new(
            store.clone(),
            probe.clone(),
            GroupCommitConfig::default(),
        ));
        let rep = if is_async {
            gc.commit_batch_async(pending).await.unwrap()
        } else {
            gc.commit_batch(probe.as_ref(), pending).unwrap()
        };
        assert!(
            matches!(rep.outcome(1), Some(GroupTxOutcome::Committed { .. })),
            "async={is_async}: valid tx0 must land despite false diag blame, got {:?}",
            rep.outcome(1)
        );
        assert!(
            matches!(rep.outcome(2), Some(GroupTxOutcome::Rejected(_))),
            "async={is_async}: bad tx1 must reject, got {:?}",
            rep.outcome(2)
        );
    }
}

/// Regression (Blocker 2C): `Landing::Undecomposable` in `bisect_sync` must binary-split and
/// never feed synthetic `undecomposable_error` into `find_exclusive_culprit` to blame valid `tx0`.
#[test]
fn bisect_sync_undecomposable_never_blames_valid_tx_via_culprit_first() {
    let mut c0 = Container::new("c0", "test", "module", "c0.test", false);
    c0.members = vec!["a_good".into()];
    c0.rehash();
    let mut c1 = Container::new("c1", "test", "module", "c1.test", false);
    c1.members = vec!["z_existing".into()];
    c1.rehash();
    let mut z_existing = sym("z_existing", "c1", "v1");
    z_existing.display_name = "dup".into();
    z_existing.rehash();
    let mut store = SqliteStore::open_in_memory(8).unwrap();
    store
        .ensure_root(
            Snapshot::from_maps(
                BTreeMap::from([
                    ("a_good".into(), sym("a_good", "c0", "v1")),
                    ("z_existing".into(), z_existing),
                ]),
                BTreeMap::from([("c0".into(), c0), ("c1".into(), c1)]),
            ),
            "main",
        )
        .unwrap();
    let store = Arc::new(Mutex::new(store));
    let mut z_collide = sym("z_collide", "c1", "v2");
    z_collide.display_name = "dup".into();
    z_collide.rehash();
    let probe = Arc::new(Probe::default());
    let gc = GroupCommitter::new(store.clone(), probe.clone(), GroupCommitConfig::default());
    let rep = gc
        .commit_batch(
            probe.as_ref(),
            vec![
                PendingCommit {
                    tx: tx(&store, 1, vec![sym("a_good", "c0", "v2")]),
                    meta: CommitMeta::default(),
                },
                PendingCommit {
                    tx: tx(&store, 2, vec![z_collide]),
                    meta: CommitMeta::default(),
                },
            ],
        )
        .unwrap();
    assert!(
        matches!(rep.outcome(1), Some(GroupTxOutcome::Committed { .. })),
        "valid tx0 must land, got {:?}",
        rep.outcome(1)
    );
    assert!(
        matches!(rep.outcome(2), Some(GroupTxOutcome::Rejected(_))),
        "colliding tx1 must reject, got {:?}",
        rep.outcome(2)
    );
    // Direct `Landing::Undecomposable` on derived writes (SqliteStore):
    // `bisect_sync` must split cleanly and land BOTH valid txs instead of blaming lexicographically first `s0`.
    let sql = sqlite_repo(3);
    let probe_u = Arc::new(Probe {
        peer_derived: true,
        ..Probe::default()
    });
    let gc_u = GroupCommitter::new(sql.clone(), probe_u.clone(), GroupCommitConfig::default());
    let rep_u = gc_u
        .commit_batch(
            probe_u.as_ref(),
            vec![
                PendingCommit {
                    tx: tx(&sql, 1, vec![sym("s0", "c0", "v2")]),
                    meta: CommitMeta::default(),
                },
                PendingCommit {
                    tx: tx(&sql, 2, vec![sym("s1", "c1", "v2")]),
                    meta: CommitMeta::default(),
                },
            ],
        )
        .unwrap();
    assert!(
        matches!(rep_u.outcome(1), Some(GroupTxOutcome::Committed { .. })),
        "valid s0 must land on Undecomposable split, got {:?}",
        rep_u.outcome(1)
    );
    assert!(
        matches!(rep_u.outcome(2), Some(GroupTxOutcome::Committed { .. })),
        "valid s1 must land on Undecomposable split, got {:?}",
        rep_u.outcome(2)
    );
}

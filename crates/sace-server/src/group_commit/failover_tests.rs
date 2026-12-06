use super::test_harness::{
    ConcurrencyTracker, SlotProbe, WorkerBehavior, assert_history_valid_and_linear, head_seq,
    make_batch, make_pool, next_rand, pending, pooled_committer, sym_with, tx_on_head, wide_repo,
};
use super::{
    GroupCommitConfig, GroupCommitter, GroupTxOutcome, TransientFaultKind,
    VALIDATOR_UNAVAILABLE_SYMBOL_ID, ValidationFault, classify_commit_error,
};
use crate::compiler_pool::SharedStore;
use sace_engine::{CommitError, CommitMeta, MemoryStore};
use sace_model::{Container, Diagnostic, Snapshot};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[test]
fn fault_classifier_distinguishes_deterministic_from_transient() {
    let det = CommitError::ValidationFailed(vec![Diagnostic {
        symbol_id: "s0".into(),
        line: 1,
        message: "syntax error".into(),
        suggestion: None,
    }]);
    assert!(matches!(
        classify_commit_error(det),
        ValidationFault::Deterministic(_)
    ));

    let timeout = CommitError::ValidationFailed(vec![Diagnostic {
        symbol_id: VALIDATOR_UNAVAILABLE_SYMBOL_ID.into(),
        line: 0,
        message: "worker timed out after 5000 ms".into(),
        suggestion: None,
    }]);
    assert!(matches!(
        classify_commit_error(timeout),
        ValidationFault::Transient {
            kind: TransientFaultKind::Timeout,
            ..
        }
    ));

    let outage = CommitError::ValidationFailed(vec![Diagnostic {
        symbol_id: VALIDATOR_UNAVAILABLE_SYMBOL_ID.into(),
        line: 0,
        message: "connection refused".into(),
        suggestion: None,
    }]);
    assert!(matches!(
        classify_commit_error(outage),
        ValidationFault::Transient {
            kind: TransientFaultKind::Unavailable,
            ..
        }
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_bisection_isolates_one_bad_tx_out_of_16_and_lands_all_good() {
    let k = 16usize;
    let bad = BTreeSet::from([3usize]);
    let store = wide_repo(k);
    let tracker = ConcurrencyTracker::new(true);
    let pool = make_pool(&vec![WorkerBehavior::Healthy; 4], &tracker);
    let committer = pooled_committer(&store, pool);

    let report = committer
        .commit_batch_async(make_batch(&store, k, &bad))
        .await
        .unwrap();

    assert!(
        report.parallel_bisect_waves >= 1,
        "expected >= 1 parallel bisection wave: {report:?}"
    );
    assert!(
        report.max_concurrent_validations >= 2,
        "expected >= 2 concurrent validations: {report:?}"
    );
    assert!(
        tracker.peak() >= 2,
        "workers must actually overlap in flight during bisection, peak={}",
        tracker.peak()
    );
    assert_eq!(report.worker_retries, 0);
    assert_eq!(report.worker_failovers_exhausted, 0);
    assert_eq!(head_seq(&store), 15);
    for i in 0..k {
        let id = u64::try_from(i).unwrap() + 1;
        if bad.contains(&i) {
            match report.outcome(id) {
                Some(GroupTxOutcome::Rejected(CommitError::ValidationFailed(diags))) => {
                    assert!(diags.iter().all(|d| d.symbol_id == format!("s{i}")));
                }
                other => panic!("bad tx {id} must be rejected, got {other:?}"),
            }
        } else {
            assert!(
                matches!(report.outcome(id), Some(GroupTxOutcome::Committed { .. })),
                "good tx {id} must land, got {:?}",
                report.outcome(id)
            );
        }
    }
    assert_history_valid_and_linear(&store, &report);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_bisection_isolates_two_bad_txs_out_of_16_and_lands_all_good() {
    let k = 16usize;
    for bad_pair in [[3usize, 11], [0, 15], [1, 2]] {
        let bad: BTreeSet<usize> = bad_pair.into_iter().collect();
        let store = wide_repo(k);
        let tracker = ConcurrencyTracker::new(true);
        let pool = make_pool(&vec![WorkerBehavior::Healthy; 4], &tracker);
        let committer = pooled_committer(&store, pool);

        let report = committer
            .commit_batch_async(make_batch(&store, k, &bad))
            .await
            .unwrap();

        assert!(
            report.parallel_bisect_waves >= 1,
            "pair {bad_pair:?}: {report:?}"
        );
        assert!(
            report.max_concurrent_validations >= 2,
            "pair {bad_pair:?}: {report:?}"
        );
        assert!(
            tracker.peak() >= 2,
            "pair {bad_pair:?}: expected parallel overlap, peak={}",
            tracker.peak()
        );
        assert_eq!(report.worker_retries, 0);
        assert_eq!(head_seq(&store), 14, "pair {bad_pair:?}");
        for i in 0..k {
            let id = u64::try_from(i).unwrap() + 1;
            if bad.contains(&i) {
                match report.outcome(id) {
                    Some(GroupTxOutcome::Rejected(CommitError::ValidationFailed(diags))) => {
                        assert!(!diags.is_empty());
                        assert!(diags.iter().all(|d| d.symbol_id == format!("s{i}")));
                    }
                    other => panic!("pair {bad_pair:?}: bad tx {id} got {other:?}"),
                }
            } else {
                assert!(
                    matches!(report.outcome(id), Some(GroupTxOutcome::Committed { .. })),
                    "pair {bad_pair:?}: good tx {id} got {:?}",
                    report.outcome(id)
                );
            }
        }
        assert_history_valid_and_linear(&store, &report);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_bisection_catches_hidden_pairwise_conflict_split_across_halves() {
    let mut containers = BTreeMap::new();
    for name in ["lib", "app", "misc0", "misc1"] {
        let mut ctr = Container::new(name, "test", "module", format!("{name}.test"), false);
        if name == "lib" {
            ctr.members = vec!["f".into()];
        } else if name == "misc0" {
            ctr.members = vec!["e0".into()];
        } else if name == "misc1" {
            ctr.members = vec!["e1".into()];
        }
        ctr.rehash();
        containers.insert(name.to_string(), ctr);
    }
    let mut symbols = BTreeMap::new();
    symbols.insert("f".into(), sym_with("f", "lib", "v1", "fn(i32)", &[]));
    symbols.insert("e0".into(), sym_with("e0", "misc0", "v1", "fn()", &[]));
    symbols.insert("e1".into(), sym_with("e1", "misc1", "v1", "fn()", &[]));
    let (mem, _) = MemoryStore::init_with_root(Snapshot::from_maps(symbols, containers), "main");
    let store = Arc::new(Mutex::new(mem));

    // `a` and `b` are each valid alone, incompatible together, and split into opposite halves.
    let a = tx_on_head(&store, 1, vec![sym_with("f", "lib", "v2", "fn(i64)", &[])]);
    let e0 = tx_on_head(&store, 2, vec![sym_with("e0", "misc0", "v2", "fn()", &[])]);
    let b = tx_on_head(
        &store,
        3,
        vec![sym_with("g", "app", "expects f fn(i32)", "fn()", &["f"])],
    );
    let e1 = tx_on_head(&store, 4, vec![sym_with("e1", "misc1", "v2", "fn()", &[])]);

    let tracker = ConcurrencyTracker::new(true);
    let pool = make_pool(&vec![WorkerBehavior::Healthy; 4], &tracker);
    let committer = pooled_committer(&store, pool);
    let report = committer
        .commit_batch_async(vec![pending(a), pending(e0), pending(b), pending(e1)])
        .await
        .unwrap();

    assert!(matches!(
        report.outcome(1),
        Some(GroupTxOutcome::Committed { .. })
    ));
    assert!(matches!(
        report.outcome(2),
        Some(GroupTxOutcome::Committed { .. })
    ));
    assert!(
        matches!(
            report.outcome(3),
            Some(GroupTxOutcome::Rejected(CommitError::ValidationFailed(_)))
        ),
        "incompatible caller b must be re-validated after a lands and rejected: {report:?}"
    );
    assert!(matches!(
        report.outcome(4),
        Some(GroupTxOutcome::Committed { .. })
    ));
    assert_eq!(head_seq(&store), 3);
    assert_history_valid_and_linear(&store, &report);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mid_bisection_worker_crash_fails_over_cleanly_without_dropping_good_or_landing_bad() {
    let k = 16usize;
    let bad = BTreeSet::from([3usize, 11usize]);
    let store = wide_repo(k);
    let tracker = ConcurrencyTracker::new(false);
    // Worker 0 always panics (simulated hard crash); workers 1..3 are healthy.
    let pool = make_pool(
        &[
            WorkerBehavior::AlwaysPanic,
            WorkerBehavior::Healthy,
            WorkerBehavior::Healthy,
            WorkerBehavior::Healthy,
        ],
        &tracker,
    );
    let committer = Arc::new(
        GroupCommitter::with_parts(
            store.clone(),
            SlotProbe::new(
                usize::MAX,
                WorkerBehavior::Healthy,
                ConcurrencyTracker::new(false),
            ),
            Some(pool),
            Arc::new(tokio::sync::Mutex::new(())),
            GroupCommitConfig {
                window_ms: 0,
                max_batch_size: 16,
            },
        )
        .with_max_worker_retries(2),
    );

    let report = committer
        .commit_batch_async(make_batch(&store, k, &bad))
        .await
        .unwrap();

    assert!(
        report.worker_retries >= 1,
        "expected failover retry after worker 0 crash: {report:?}"
    );
    assert_eq!(report.worker_failovers_exhausted, 0);
    assert_eq!(head_seq(&store), 14);
    for i in 0..k {
        let id = u64::try_from(i).unwrap() + 1;
        if bad.contains(&i) {
            assert!(
                matches!(
                    report.outcome(id),
                    Some(GroupTxOutcome::Rejected(CommitError::ValidationFailed(_)))
                ),
                "bad tx {id} must still be isolated and rejected, got {:?}",
                report.outcome(id)
            );
        } else {
            assert!(
                matches!(report.outcome(id), Some(GroupTxOutcome::Committed { .. })),
                "good tx {id} must not be dropped by worker crash, got {:?}",
                report.outcome(id)
            );
        }
    }
    assert_history_valid_and_linear(&store, &report);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mid_bisection_worker_timeout_fails_over_cleanly_and_exports_metrics() {
    let k = 16usize;
    let bad = BTreeSet::from([5usize]);

    // (a) Worker 0 reports transient timeout diagnostic on calls 1..=2 during bisection.
    let store = wide_repo(k);
    let tracker = ConcurrencyTracker::new(false);
    let pool = make_pool(
        &[
            WorkerBehavior::UnavailableOnWorkerCalls(
                BTreeSet::from([1, 2]),
                "worker timed out after 5000 ms",
            ),
            WorkerBehavior::Healthy,
            WorkerBehavior::Healthy,
            WorkerBehavior::Healthy,
        ],
        &tracker,
    );
    let committer = pooled_committer(&store, pool);
    let report = committer
        .commit_batch_async(make_batch(&store, k, &bad))
        .await
        .unwrap();

    assert!(report.worker_retries >= 1, "{report:?}");
    assert_eq!(report.worker_failovers_exhausted, 0);
    assert_eq!(head_seq(&store), 15);
    assert!(matches!(
        report.outcome(6),
        Some(GroupTxOutcome::Rejected(CommitError::ValidationFailed(_)))
    ));
    assert_history_valid_and_linear(&store, &report);

    let prom = committer.metrics().render_prometheus();
    for metric in [
        "sace_group_commit_worker_retries_total",
        "sace_group_commit_worker_failovers_exhausted_total",
        "sace_group_commit_parallel_bisect_waves_total",
    ] {
        assert!(prom.contains(metric), "{metric} missing from:\n{prom}");
    }

    // (b) Worker 0 genuinely hangs past `worker_timeout`; failover lands on healthy worker.
    let store2 = wide_repo(8);
    let tracker2 = ConcurrencyTracker::new(false);
    let pool2 = make_pool(
        &[
            WorkerBehavior::Sleep(Duration::from_millis(300)),
            WorkerBehavior::Healthy,
            WorkerBehavior::Healthy,
        ],
        &tracker2,
    );
    let committer2 = Arc::new(
        GroupCommitter::with_parts(
            store2.clone(),
            SlotProbe::new(
                usize::MAX,
                WorkerBehavior::Healthy,
                ConcurrencyTracker::new(false),
            ),
            Some(pool2),
            Arc::new(tokio::sync::Mutex::new(())),
            GroupCommitConfig {
                window_ms: 0,
                max_batch_size: 16,
            },
        )
        .with_worker_timeout(Duration::from_millis(40))
        .with_max_worker_retries(2),
    );
    let bad2 = BTreeSet::from([2usize]);
    let report2 = committer2
        .commit_batch_async(make_batch(&store2, 8, &bad2))
        .await
        .unwrap();
    assert!(
        report2.worker_retries >= 1,
        "hung worker must trigger timeout failover retry: {report2:?}"
    );
    assert_eq!(head_seq(&store2), 7);
    assert!(matches!(
        report2.outcome(3),
        Some(GroupTxOutcome::Rejected(CommitError::ValidationFailed(_)))
    ));
    assert_history_valid_and_linear(&store2, &report2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exhausted_retries_fail_closed_without_corrupting_repo_state() {
    // (a) Total worker crash from the start: retries bound at max_worker_retries, HEAD untouched.
    let store = wide_repo(16);
    let tracker = ConcurrencyTracker::new(false);
    let pool = make_pool(&vec![WorkerBehavior::AlwaysPanic; 4], &tracker);
    let committer = Arc::new(
        GroupCommitter::with_parts(
            store.clone(),
            SlotProbe::new(
                usize::MAX,
                WorkerBehavior::Healthy,
                ConcurrencyTracker::new(false),
            ),
            Some(pool),
            Arc::new(tokio::sync::Mutex::new(())),
            GroupCommitConfig::default(),
        )
        .with_max_worker_retries(2),
    );
    let report = committer
        .commit_batch_async(make_batch(&store, 16, &BTreeSet::from([4])))
        .await
        .unwrap();

    assert_eq!(report.validation_passes, 3, "1 initial + 2 retries");
    assert_eq!(report.worker_retries, 2);
    assert_eq!(report.worker_failovers_exhausted, 1);
    assert_eq!(report.bisects, 0, "never bisect on worker crashes");
    assert!(
        report
            .outcomes
            .iter()
            .all(|(_, o)| matches!(o, GroupTxOutcome::Unavailable { .. })),
        "{report:?}"
    );
    assert_eq!(
        head_seq(&store),
        0,
        "HEAD must not move on exhausted outage"
    );
    assert_eq!(
        committer
            .metrics()
            .worker_failovers_exhausted_total
            .load(Ordering::Relaxed),
        1
    );

    // (b) Mid-bisection total outage: Wave 0 splits 16 -> [0..8, 8..16], Wave 1 validates both
    //     halves and lands the green half [8..16] (8 commits), then ALL workers die in Wave 2.
    //     The 8 already-landed commits remain intact and valid; the undecided 8 fail closed as
    //     Unavailable (zero false rejections, zero bad txs landed, zero reverts).
    let store_mid = wide_repo(16);
    let tracker_mid = ConcurrencyTracker::new(false);
    let pool_mid = make_pool(
        &[
            WorkerBehavior::PanicAfterGlobalPasses(3),
            WorkerBehavior::PanicAfterGlobalPasses(3),
            WorkerBehavior::PanicAfterGlobalPasses(3),
            WorkerBehavior::PanicAfterGlobalPasses(3),
        ],
        &tracker_mid,
    );
    let committer_mid = Arc::new(
        GroupCommitter::with_parts(
            store_mid.clone(),
            SlotProbe::new(
                usize::MAX,
                WorkerBehavior::Healthy,
                ConcurrencyTracker::new(false),
            ),
            Some(pool_mid),
            Arc::new(tokio::sync::Mutex::new(())),
            GroupCommitConfig::default(),
        )
        .with_max_worker_retries(2),
    );
    let report_mid = committer_mid
        .commit_batch_async(make_batch(&store_mid, 16, &BTreeSet::from([2])))
        .await
        .unwrap();

    assert_eq!(report_mid.worker_failovers_exhausted, 1);
    assert!(report_mid.worker_retries >= 2, "{report_mid:?}");
    let committed_count = report_mid
        .outcomes
        .iter()
        .filter(|(_, o)| matches!(o, GroupTxOutcome::Committed { .. }))
        .count();
    let unavailable_count = report_mid
        .outcomes
        .iter()
        .filter(|(_, o)| matches!(o, GroupTxOutcome::Unavailable { .. }))
        .count();
    let rejected_count = report_mid
        .outcomes
        .iter()
        .filter(|(_, o)| matches!(o, GroupTxOutcome::Rejected(_)))
        .count();
    assert_eq!(committed_count, 8, "green right half landed cleanly");
    assert_eq!(unavailable_count, 8, "undecided left half failed closed");
    assert_eq!(rejected_count, 0, "no false rejections during outage");
    assert_eq!(head_seq(&store_mid), 8);
    let snap = store_mid.lock().unwrap().head_snapshot("main").unwrap().1;
    assert_eq!(snap.symbols["s2"].body, "v1", "bad tx s2 never landed");
    assert_history_valid_and_linear(&store_mid, &report_mid);

    // (c) All workers hang past `worker_timeout`: fails closed cleanly in bounded time.
    let store_hang = wide_repo(4);
    let tracker_hang = ConcurrencyTracker::new(false);
    let pool_hang = make_pool(
        &[
            WorkerBehavior::Sleep(Duration::from_millis(400)),
            WorkerBehavior::Sleep(Duration::from_millis(400)),
        ],
        &tracker_hang,
    );
    let committer_hang = Arc::new(
        GroupCommitter::with_parts(
            store_hang.clone(),
            SlotProbe::new(
                usize::MAX,
                WorkerBehavior::Healthy,
                ConcurrencyTracker::new(false),
            ),
            Some(pool_hang),
            Arc::new(tokio::sync::Mutex::new(())),
            GroupCommitConfig::default(),
        )
        .with_worker_timeout(Duration::from_millis(25))
        .with_max_worker_retries(1),
    );
    let report_hang = committer_hang
        .commit_batch_async(make_batch(&store_hang, 4, &BTreeSet::new()))
        .await
        .unwrap();
    assert_eq!(report_hang.worker_failovers_exhausted, 1);
    assert_eq!(report_hang.worker_retries, 1);
    assert_eq!(head_seq(&store_hang), 0);
    assert!(
        report_hang
            .outcomes
            .iter()
            .all(|(_, o)| matches!(o, GroupTxOutcome::Unavailable { .. }))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dst_seeded_crash_and_timeout_during_parallel_bisect() {
    let k = 16usize;
    for seed in 1..=24u64 {
        let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let bad_count = 1 + usize::try_from(next_rand(&mut rng) % 2).unwrap();
        let mut bad = BTreeSet::new();
        while bad.len() < bad_count {
            bad.insert(usize::try_from(next_rand(&mut rng) % 16).unwrap());
        }
        let crash_call_a = 1 + usize::try_from(next_rand(&mut rng) % 3).unwrap();
        let crash_call_b = 1 + usize::try_from(next_rand(&mut rng) % 3).unwrap();
        let behaviors = [
            if seed % 3 == 0 {
                WorkerBehavior::AlwaysPanic
            } else {
                WorkerBehavior::CrashOnWorkerCalls(BTreeSet::from([crash_call_a]))
            },
            if seed % 2 == 0 {
                WorkerBehavior::UnavailableOnWorkerCalls(
                    BTreeSet::from([crash_call_b]),
                    "worker timed out",
                )
            } else {
                WorkerBehavior::AlwaysUnavailable("transient transport drop")
            },
            WorkerBehavior::Healthy,
            WorkerBehavior::Healthy,
        ];

        let store = wide_repo(k);
        let tracker = ConcurrencyTracker::new(false);
        let pool = make_pool(&behaviors, &tracker);
        let committer = Arc::new(
            GroupCommitter::with_parts(
                store.clone(),
                SlotProbe::new(
                    usize::MAX,
                    WorkerBehavior::Healthy,
                    ConcurrencyTracker::new(false),
                ),
                Some(pool),
                Arc::new(tokio::sync::Mutex::new(())),
                GroupCommitConfig {
                    window_ms: 0,
                    max_batch_size: 16,
                },
            )
            .with_max_worker_retries(3),
        );

        let report = committer
            .commit_batch_async(make_batch(&store, k, &bad))
            .await
            .unwrap();

        assert_eq!(
            report.worker_failovers_exhausted, 0,
            "seed {seed}: 2 healthy workers available, retries must succeed: {report:?}"
        );
        assert_eq!(
            head_seq(&store),
            u64::try_from(k - bad.len()).unwrap(),
            "seed {seed}: every good tx lands"
        );
        for i in 0..k {
            let id = u64::try_from(i).unwrap() + 1;
            if bad.contains(&i) {
                match report.outcome(id) {
                    Some(GroupTxOutcome::Rejected(CommitError::ValidationFailed(diags))) => {
                        assert!(
                            diags.iter().all(|d| d.symbol_id == format!("s{i}")),
                            "seed {seed}: wrong diagnostics for tx {id}: {diags:?}"
                        );
                    }
                    other => panic!("seed {seed}: bad tx {id} got {other:?}"),
                }
            } else {
                assert!(
                    matches!(report.outcome(id), Some(GroupTxOutcome::Committed { .. })),
                    "seed {seed}: good tx {id} got {:?}",
                    report.outcome(id)
                );
            }
        }
        assert_history_valid_and_linear(&store, &report);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn submit_async_uses_parallel_bisection_and_failover_end_to_end() {
    let k = 16usize;
    let bad = BTreeSet::from([4usize, 12usize]);
    let store = wide_repo(k);
    let tracker = ConcurrencyTracker::new(false);
    let pool = make_pool(
        &[
            WorkerBehavior::AlwaysPanic,
            WorkerBehavior::Healthy,
            WorkerBehavior::Healthy,
            WorkerBehavior::Healthy,
        ],
        &tracker,
    );
    let committer = Arc::new(
        GroupCommitter::with_parts(
            store.clone(),
            SlotProbe::new(
                usize::MAX,
                WorkerBehavior::Healthy,
                ConcurrencyTracker::new(false),
            ),
            Some(pool),
            Arc::new(tokio::sync::Mutex::new(())),
            GroupCommitConfig {
                window_ms: 40,
                max_batch_size: 16,
            },
        )
        .with_max_worker_retries(2),
    );

    let handles: Vec<_> = (0..k)
        .map(|i| {
            let body = if bad.contains(&i) {
                "BAD".to_string()
            } else {
                format!("v2 by {i}")
            };
            let t = tx_on_head(
                &store,
                u64::try_from(i).unwrap() + 1,
                vec![sym_with(
                    &format!("s{i}"),
                    &format!("c{i}"),
                    &body,
                    "fn()",
                    &[],
                )],
            );
            let c = Arc::clone(&committer);
            tokio::spawn(async move { (i, c.submit(t, CommitMeta::default()).await) })
        })
        .collect();

    for h in handles {
        let (i, outcome) = h.await.unwrap();
        let outcome = outcome.unwrap();
        if bad.contains(&i) {
            assert!(
                matches!(
                    outcome,
                    GroupTxOutcome::Rejected(CommitError::ValidationFailed(_))
                ),
                "bad submit {i} must be rejected, got {outcome:?}"
            );
        } else {
            assert!(
                matches!(outcome, GroupTxOutcome::Committed { .. }),
                "good submit {i} must land, got {outcome:?}"
            );
        }
    }
    assert_eq!(head_seq(&store), 14);
    assert_eq!(
        committer.metrics().committed_total.load(Ordering::Relaxed),
        14
    );
    assert_eq!(
        committer.metrics().rejected_total.load(Ordering::Relaxed),
        2
    );
    assert!(
        committer
            .metrics()
            .worker_retries_total
            .load(Ordering::Relaxed)
            >= 1
    );
}

#[test]
fn sync_commit_batch_retries_transient_outage_up_to_limit_and_isolates_bad_tx() {
    let store = wide_repo(8);
    let tracker = ConcurrencyTracker::new(false);
    // Transient outage on calls 1 and 2, then healthy: recovers with max_worker_retries = 2.
    let probe = SlotProbe::new(
        0,
        WorkerBehavior::UnavailableOnWorkerCalls(
            BTreeSet::from([1, 2]),
            "remote worker connection reset",
        ),
        Arc::clone(&tracker),
    );
    let shared: SharedStore = store.clone();
    let committer = GroupCommitter::new(shared, probe.clone(), GroupCommitConfig::default())
        .with_max_worker_retries(2);
    let bad = BTreeSet::from([3usize]);
    let report = committer
        .commit_batch(probe.as_ref(), make_batch(&store, 8, &bad))
        .unwrap();

    assert_eq!(report.worker_retries, 2);
    assert_eq!(report.worker_failovers_exhausted, 0);
    assert_eq!(head_seq(&store), 7);
    assert!(matches!(
        report.outcome(4),
        Some(GroupTxOutcome::Rejected(CommitError::ValidationFailed(_)))
    ));
    assert_history_valid_and_linear(&store, &report);
}

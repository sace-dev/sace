use super::{
    GroupCommitConfig, GroupCommitter, GroupTxOutcome, PendingCommit,
    VALIDATOR_UNAVAILABLE_SYMBOL_ID,
};
use crate::compiler_pool::SharedStore;
use sace_engine::{
    CommitError, CommitMeta, CompatClass, LanguageAdapter, MemoryStore, ObjectStore, SoundnessMode,
    TxHandle,
};
use sace_model::{
    Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};
use sace_store_sqlite::SqliteStore;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// A body `BAD` fails validation; `down` reports a validator outage on every pass.
#[derive(Debug, Default)]
struct Probe {
    down: bool,
    peer_derived: bool,
    validations: AtomicUsize,
}

impl LanguageAdapter for Probe {
    fn language(&self) -> &'static str {
        "test"
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }
    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        if self.peer_derived
            && writes.len() >= 2
            && let Some((id, sv)) = snapshot
                .symbols
                .iter()
                .find(|(id, _)| !writes.contains_key(*id))
        {
            let mut derived = sv.clone();
            derived.contract = Contract::new("test", "union-only-derived");
            derived.rehash();
            return BTreeMap::from([(id.clone(), derived)]);
        }
        BTreeMap::new()
    }
    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.contract_hash == new.contract_hash {
            CompatClass::Identical
        } else {
            CompatClass::Breaking
        }
    }
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        snapshot
            .symbols
            .iter()
            .filter(|(_, sv)| sv.alive && sv.refs.iter().any(|e| &e.to == target))
            .map(|(id, _)| id.clone())
            .collect()
    }
    fn validate_scoped(
        &self,
        overlay: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.validations.fetch_add(1, Ordering::SeqCst);
        if self.down {
            return Err(vec![Diagnostic {
                symbol_id: VALIDATOR_UNAVAILABLE_SYMBOL_ID.into(),
                line: 0,
                message: "remote worker pool unreachable".into(),
                suggestion: None,
            }]);
        }
        let mut diags = Vec::new();
        for id in to_check {
            let Some(sv) = overlay.symbols.get(id).filter(|sv| sv.alive) else {
                continue;
            };
            if sv.body == "BAD" {
                diags.push(Diagnostic {
                    symbol_id: id.clone(),
                    line: 1,
                    message: "syntax error".into(),
                    suggestion: None,
                });
            }
            for line in sv.body.lines() {
                if let Some(target) = line.strip_prefix("fail_other ") {
                    diags.push(Diagnostic {
                        symbol_id: target.into(),
                        line: 1,
                        message: format!("external failure on {target}"),
                        suggestion: None,
                    });
                } else if let Some(rest) = line.strip_prefix("expects ")
                    && let Some((callee, want)) = rest.split_once(' ')
                {
                    let got = overlay
                        .symbols
                        .get(callee)
                        .filter(|c| c.alive)
                        .map(|c| c.contract.surface.as_str());
                    if got != Some(want) {
                        diags.push(Diagnostic {
                            symbol_id: id.clone(),
                            line: 1,
                            message: format!("contract skew against {callee}"),
                            suggestion: None,
                        });
                    }
                }
            }
        }
        if diags.is_empty() { Ok(()) } else { Err(diags) }
    }
    fn project_container(
        &self,
        _snapshot: &Snapshot,
        _container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("projection unsupported by the probe adapter".into())
    }
}

fn sym(id: &str, ctr: &str, body: &str) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "test".into(),
        kind: "function".into(),
        display_name: id.into(),
        namespace: "value".into(),
        container_id: ctr.into(),
        parent_id: None,
        visibility: "pub".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("test", "fn()"),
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
}

/// `MemoryStore` on `main` with symbol `s{i}` in container `c{i}` for every `i < n`.
fn repo(n: usize) -> Arc<Mutex<MemoryStore>> {
    let mut containers = BTreeMap::new();
    let mut symbols = BTreeMap::new();
    for i in 0..n {
        let (s, c) = (format!("s{i}"), format!("c{i}"));
        let mut ctr = Container::new(c.clone(), "test", "module", format!("{c}.test"), false);
        ctr.members = vec![s.clone()];
        ctr.rehash();
        containers.insert(c.clone(), ctr);
        symbols.insert(s.clone(), sym(&s, &c, "v1"));
    }
    let (store, _) = MemoryStore::init_with_root(Snapshot::from_maps(symbols, containers), "main");
    Arc::new(Mutex::new(store))
}

fn tx<S: ObjectStore>(store: &Mutex<S>, tx_id: u64, writes: Vec<SymbolVersion>) -> TxHandle {
    let s = store.lock().unwrap();
    let base_commit = s.get_ref("main").unwrap();
    let base_snapshot_id = s.get_commit(&base_commit).unwrap().snapshot_id;
    TxHandle {
        tx_id,
        agent_id: format!("agent-{tx_id}"),
        target_ref: "main".into(),
        base_commit,
        base_snapshot_id,
        writes: writes
            .into_iter()
            .map(|sv| (sv.symbol_id.clone(), sv))
            .collect(),
        order_touched: BTreeSet::new(),
        contract_overrides: BTreeMap::new(),
        container_writes: BTreeMap::new(),
        deleted_containers: BTreeSet::new(),
        container_bases: BTreeMap::new(),
        staged_source_writes: BTreeMap::new(),
        unresolved_ratchet: sace_engine::UnresolvedRatchet::Off,
    }
}

fn head_seq(store: &Mutex<MemoryStore>) -> u64 {
    store.lock().unwrap().head_snapshot("main").unwrap().0.seq
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn submit_groups_concurrent_orthogonal_commits_and_exports_metrics() {
    let n = 8;
    let store = repo(n);
    let probe = Arc::new(Probe::default());
    let adapter: Arc<dyn LanguageAdapter> = probe.clone();
    let shared: SharedStore = store.clone();
    let committer = Arc::new(GroupCommitter::new(
        shared,
        adapter,
        GroupCommitConfig {
            window_ms: 100,
            max_batch_size: 16,
        },
    ));
    let handles: Vec<_> = (0..n)
        .map(|i| {
            let t = tx(
                &store,
                u64::try_from(i).unwrap() + 1,
                vec![sym(
                    &format!("s{i}"),
                    &format!("c{i}"),
                    &format!("v2 by {i}"),
                )],
            );
            let c = Arc::clone(&committer);
            tokio::spawn(async move {
                c.submit(
                    t,
                    CommitMeta {
                        message: Some(format!("commit {i}")),
                        timestamp_ms: None,
                    },
                )
                .await
            })
        })
        .collect();
    for h in handles {
        match h.await.unwrap().unwrap() {
            GroupTxOutcome::Committed { commit } => {
                assert!(commit.message.as_deref().unwrap().starts_with("commit "));
            }
            other => panic!("orthogonal submission must land, got {other:?}"),
        }
    }
    assert_eq!(head_seq(&store), 8, "one commit record per tx");
    let passes = probe.validations.load(Ordering::SeqCst);
    assert!(
        passes < n,
        "grouped: {passes} validation passes for {n} txs"
    );
    let metrics = committer.metrics();
    assert_eq!(metrics.committed_total.load(Ordering::Relaxed), 8);
    assert!(metrics.validation_passes_saved.load(Ordering::Relaxed) >= 1);
    let text = metrics.render_prometheus();
    for name in [
        "sace_group_commit_batches_total",
        "sace_group_commit_bisects_total",
        "sace_group_commit_validation_passes_saved",
    ] {
        assert!(text.contains(name), "{name} missing from:\n{text}");
    }
}

#[test]
fn validator_outage_answers_unavailable_instead_of_bisecting() {
    let store = repo(4);
    let probe = Arc::new(Probe {
        down: true,
        ..Probe::default()
    });
    let shared: SharedStore = store.clone();
    let committer = GroupCommitter::new(shared, probe.clone(), GroupCommitConfig::default());
    let pending: Vec<PendingCommit> = (0..4)
        .map(|i| PendingCommit {
            tx: tx(
                &store,
                i + 1,
                vec![sym(&format!("s{i}"), &format!("c{i}"), "v2")],
            ),
            meta: CommitMeta::default(),
        })
        .collect();
    let report = committer.commit_batch(probe.as_ref(), pending).unwrap();
    assert_eq!(probe.validations.load(Ordering::SeqCst), 1);
    assert_eq!(report.bisects, 0);
    assert!(
        report
            .outcomes
            .iter()
            .all(|(_, o)| matches!(o, GroupTxOutcome::Unavailable { .. })),
        "{report:?}"
    );
    assert_eq!(head_seq(&store), 0, "an outage never moves HEAD");
}

#[test]
fn container_order_changes_are_ineligible_and_empty_txs_rejected() {
    let store = repo(2);
    let probe = Arc::new(Probe::default());
    let shared: SharedStore = store.clone();
    let committer = GroupCommitter::new(shared, probe.clone(), GroupCommitConfig::default());
    let mut reorder = tx(&store, 1, vec![sym("s0", "c0", "v2")]);
    reorder.order_touched.insert("c0".into());
    let empty = tx(&store, 2, Vec::new());
    let report = committer
        .commit_batch(
            probe.as_ref(),
            vec![
                PendingCommit {
                    tx: reorder,
                    meta: CommitMeta::default(),
                },
                PendingCommit {
                    tx: empty,
                    meta: CommitMeta::default(),
                },
            ],
        )
        .unwrap();
    assert!(matches!(
        report.outcome(1),
        Some(GroupTxOutcome::Ineligible { .. })
    ));
    assert_eq!(
        report.outcome(2),
        Some(&GroupTxOutcome::Rejected(CommitError::EmptyTransaction(2)))
    );
    assert_eq!(report.validation_passes, 0);
    assert_eq!(head_seq(&store), 0);
}

#[test]
fn heavy_manifest_and_many_package_commits_are_ineligible() {
    let store = repo_with_paths(&[
        ("sc", "cc", "Cargo.toml"),
        ("st", "ct", "tsconfig.app.json"),
        ("sp", "cp", "package.json"),
        ("sr", "cr", "README.md"),
        ("sp0", "cp0", "crates/p0/src/lib.rs"),
        ("sp1", "cp1", "crates/p1/src/lib.rs"),
        ("sp2", "cp2", "crates/p2/src/lib.rs"),
        ("sp3", "cp3", "crates/p3/src/lib.rs"),
    ]);
    let probe = Arc::new(Probe::default());
    let gc = GroupCommitter::new(store.clone(), probe.clone(), GroupCommitConfig::default());

    let heavy_four_pkgs = tx(
        &store,
        4,
        vec![
            sym("sp0", "cp0", "v2"),
            sym("sp1", "cp1", "v2"),
            sym("sp2", "cp2", "v2"),
            sym("sp3", "cp3", "v2"),
        ],
    );
    let express_three_pkgs = tx(
        &store,
        5,
        vec![
            sym("sp0", "cp0", "v2"),
            sym("sp1", "cp1", "v2"),
            sym("sp2", "cp2", "v2"),
        ],
    );
    let doc_tx = tx(&store, 6, vec![sym("sr", "cr", "v2")]);
    let report = gc
        .commit_batch(
            probe.as_ref(),
            vec![
                PendingCommit {
                    tx: tx(&store, 1, vec![sym("sc", "cc", "v2")]),
                    meta: CommitMeta::default(),
                },
                PendingCommit {
                    tx: tx(&store, 2, vec![sym("st", "ct", "v2")]),
                    meta: CommitMeta::default(),
                },
                PendingCommit {
                    tx: tx(&store, 3, vec![sym("sp", "cp", "v2")]),
                    meta: CommitMeta::default(),
                },
                PendingCommit {
                    tx: heavy_four_pkgs,
                    meta: CommitMeta::default(),
                },
                PendingCommit {
                    tx: express_three_pkgs,
                    meta: CommitMeta::default(),
                },
                PendingCommit {
                    tx: doc_tx,
                    meta: CommitMeta::default(),
                },
            ],
        )
        .unwrap();
    for id in 1..=4u64 {
        assert!(
            matches!(report.outcome(id), Some(GroupTxOutcome::Ineligible { .. })),
            "heavy tx {id} must be Ineligible, got {:?}",
            report.outcome(id)
        );
    }
    assert!(matches!(
        report.outcome(5),
        Some(GroupTxOutcome::Committed { .. })
    ));
    assert!(matches!(
        report.outcome(6),
        Some(GroupTxOutcome::Committed { .. })
    ));
    assert_eq!(report.validation_passes, 1);
}

#[test]
fn sqlite_delta_batch_coalesces_into_one_pass_and_linear_chain() {
    let n = 8usize;
    let store = sqlite_repo(n);
    let probe = Arc::new(Probe::default());
    let shared: SharedStore = store.clone();
    let gc = GroupCommitter::new(
        shared,
        probe.clone(),
        GroupCommitConfig {
            window_ms: 0,
            max_batch_size: 16,
        },
    );
    let pending: Vec<PendingCommit> = (0..n)
        .map(|i| PendingCommit {
            tx: tx(
                &store,
                u64::try_from(i).unwrap() + 1,
                vec![sym(&format!("s{i}"), &format!("c{i}"), &format!("v2-{i}"))],
            ),
            meta: CommitMeta {
                message: Some(format!("delta {i}")),
                timestamp_ms: None,
            },
        })
        .collect();
    let report = gc.commit_batch(probe.as_ref(), pending).unwrap();
    assert_eq!(report.batches, 1);
    assert_eq!(report.validation_passes, 1);
    assert_eq!(probe.validations.load(Ordering::SeqCst), 1);
    assert_eq!(report.validated_txs, u64::try_from(n).unwrap());

    let s = store.lock().unwrap();
    let tip = s.get_ref("main").unwrap();
    let mut prev_cid = None;
    for i in 0..n {
        let id = u64::try_from(i).unwrap() + 1;
        let Some(GroupTxOutcome::Committed { commit }) = report.outcome(id) else {
            panic!(
                "tx {id} must commit on SqliteStore, got {:?}",
                report.outcome(id)
            );
        };
        assert_eq!(commit.seq, id);
        if let Some(prev) = prev_cid {
            assert_eq!(commit.parents, vec![prev]);
        }
        let snap = s.get_snapshot(&commit.snapshot_id).unwrap();
        assert_eq!(snap.symbols[&format!("s{i}")].body, format!("v2-{i}"));
        prev_cid = Some(commit.commit_id.clone());
    }
    assert_eq!(prev_cid, Some(tip));
}

// @sace-calls repo_with_paths
fn repo_with_paths(spec: &[(&str, &str, &str)]) -> Arc<Mutex<MemoryStore>> {
    let mut containers = BTreeMap::new();
    let mut symbols = BTreeMap::new();
    for (s, c, path) in spec {
        let mut ctr = Container::new(
            (*c).to_string(),
            "test",
            "module",
            (*path).to_string(),
            false,
        );
        ctr.members = vec![(*s).into()];
        ctr.rehash();
        containers.insert((*c).into(), ctr);
        symbols.insert((*s).into(), sym(s, c, "v1"));
    }
    let (store, _) = MemoryStore::init_with_root(Snapshot::from_maps(symbols, containers), "main");
    Arc::new(Mutex::new(store))
}

// @sace-calls sqlite_repo
fn sqlite_repo(n: usize) -> Arc<Mutex<SqliteStore>> {
    let mut containers = BTreeMap::new();
    let mut symbols = BTreeMap::new();
    for i in 0..n {
        let (s, c) = (format!("s{i}"), format!("c{i}"));
        let mut ctr = Container::new(c.clone(), "test", "module", format!("{c}.test"), false);
        ctr.members = vec![s.clone()];
        ctr.rehash();
        containers.insert(c.clone(), ctr);
        symbols.insert(s.clone(), sym(&s, &c, "v1"));
    }
    let mut store = SqliteStore::open_in_memory(8).unwrap();
    store
        .ensure_root(Snapshot::from_maps(symbols, containers), "main")
        .unwrap();
    assert!(store.supports_delta_commit());
    Arc::new(Mutex::new(store))
}

/// Regression (Blocker 3): `GroupCommitter::partition_pending` must fail closed to
/// `GroupTxOutcome::Ineligible` (Heavy) when `tx_touched_paths` errors on a missing container
/// or unreadable base snapshot.
#[test]
fn partition_pending_fails_closed_on_missing_container_or_store_error() {
    let store = sqlite_repo(2);
    let probe = Arc::new(Probe::default());
    let gc = GroupCommitter::new(store.clone(), probe.clone(), GroupCommitConfig::default());
    let mut missing_ctr_tx = tx(&store, 1, vec![sym("s_ghost", "c_missing", "v1")]);
    missing_ctr_tx
        .writes
        .insert("s0".into(), sym("s0", "c0", "v2"));
    let mut bad_snap_tx = tx(&store, 2, vec![sym("s1", "c1", "v2")]);
    bad_snap_tx.base_snapshot_id = "missing-snapshot-id".into();
    let rep = gc
        .commit_batch(
            probe.as_ref(),
            vec![
                PendingCommit {
                    tx: missing_ctr_tx,
                    meta: CommitMeta::default(),
                },
                PendingCommit {
                    tx: bad_snap_tx,
                    meta: CommitMeta::default(),
                },
            ],
        )
        .unwrap();
    assert!(
        matches!(rep.outcome(1), Some(GroupTxOutcome::Ineligible { .. })),
        "missing container must be Ineligible, got {:?}",
        rep.outcome(1)
    );
    assert!(
        matches!(rep.outcome(2), Some(GroupTxOutcome::Ineligible { .. })),
        "store error must be Ineligible, got {:?}",
        rep.outcome(2)
    );
}

mod bisect_tests;

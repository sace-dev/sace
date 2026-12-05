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
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// A body `BAD` fails validation; `down` reports a validator outage on every pass.
#[derive(Debug, Default)]
struct Probe {
    down: bool,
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
        let diags: Vec<Diagnostic> = to_check
            .iter()
            .filter(|id| overlay.symbols.get(*id).is_some_and(|sv| sv.body == "BAD"))
            .map(|id| Diagnostic {
                symbol_id: id.clone(),
                line: 1,
                message: "syntax error".into(),
                suggestion: None,
            })
            .collect();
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

fn tx(store: &Mutex<MemoryStore>, tx_id: u64, writes: Vec<SymbolVersion>) -> TxHandle {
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

use super::{
    GroupCommitConfig, GroupCommitReport, GroupCommitter, PendingCommit,
    VALIDATOR_UNAVAILABLE_SYMBOL_ID,
};
use crate::compiler_pool::{CompilerPool, CompilerPoolConfig, SharedStore};
use sace_engine::{
    CommitMeta, CompatClass, LanguageAdapter, MemoryStore, ObjectStore, SoundnessMode, TxHandle,
    UnresolvedRatchet,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone)]
pub(super) enum WorkerBehavior {
    Healthy,
    AlwaysPanic,
    AlwaysUnavailable(&'static str),
    CrashOnWorkerCalls(BTreeSet<usize>),
    UnavailableOnWorkerCalls(BTreeSet<usize>, &'static str),
    PanicAfterGlobalPasses(usize),
    Sleep(Duration),
}

#[derive(Debug)]
pub(super) struct ConcurrencyTracker {
    in_flight: AtomicUsize,
    peak_in_flight: AtomicUsize,
    total_passes: AtomicUsize,
    hold_until_parallel: bool,
}

impl ConcurrencyTracker {
    pub(super) fn new(hold_until_parallel: bool) -> Arc<Self> {
        Arc::new(Self {
            in_flight: AtomicUsize::new(0),
            peak_in_flight: AtomicUsize::new(0),
            total_passes: AtomicUsize::new(0),
            hold_until_parallel,
        })
    }

    fn enter(&self) {
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak_in_flight.fetch_max(now, Ordering::SeqCst);
        if self.hold_until_parallel && now < 2 {
            // Brief bounded wait so a concurrent wave sibling catches up and proves true overlap,
            // while finishing quickly on single-item waves (root pass).
            for _ in 0..15 {
                if self.peak_in_flight.load(Ordering::SeqCst) >= 2 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    fn leave(&self) {
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }

    pub(super) fn peak(&self) -> usize {
        self.peak_in_flight.load(Ordering::SeqCst)
    }
}

#[derive(Debug)]
pub(super) struct SlotProbe {
    slot: usize,
    behavior: WorkerBehavior,
    worker_calls: AtomicUsize,
    tracker: Arc<ConcurrencyTracker>,
}

impl SlotProbe {
    pub(super) fn new(
        slot: usize,
        behavior: WorkerBehavior,
        tracker: Arc<ConcurrencyTracker>,
    ) -> Arc<Self> {
        Arc::new(Self {
            slot,
            behavior,
            worker_calls: AtomicUsize::new(0),
            tracker,
        })
    }
}

impl LanguageAdapter for SlotProbe {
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
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        snapshot
            .live_symbols()
            .filter(|(_, sv)| sv.resolved_deps().contains(target))
            .map(|(id, _)| id.clone())
            .collect()
    }
    fn validate_scoped(
        &self,
        overlay: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        struct LeaveGuard<'a>(&'a ConcurrencyTracker);
        impl Drop for LeaveGuard<'_> {
            fn drop(&mut self) {
                self.0.leave();
            }
        }
        self.tracker.enter();
        let _leave = LeaveGuard(&self.tracker);
        let global_call = self.tracker.total_passes.fetch_add(1, Ordering::SeqCst) + 1;
        let local_call = self.worker_calls.fetch_add(1, Ordering::SeqCst) + 1;

        match &self.behavior {
            WorkerBehavior::Healthy => {}
            WorkerBehavior::AlwaysPanic => {
                panic!("simulated worker crash on slot {}", self.slot);
            }
            WorkerBehavior::AlwaysUnavailable(msg) => {
                return Err(vec![Diagnostic {
                    symbol_id: VALIDATOR_UNAVAILABLE_SYMBOL_ID.into(),
                    line: 0,
                    message: (*msg).to_string(),
                    suggestion: None,
                }]);
            }
            WorkerBehavior::CrashOnWorkerCalls(calls) => {
                assert!(
                    !calls.contains(&local_call),
                    "simulated transient crash on slot {} call {local_call}",
                    self.slot
                );
            }
            WorkerBehavior::UnavailableOnWorkerCalls(calls, msg) => {
                if calls.contains(&local_call) {
                    return Err(vec![Diagnostic {
                        symbol_id: VALIDATOR_UNAVAILABLE_SYMBOL_ID.into(),
                        line: 0,
                        message: (*msg).to_string(),
                        suggestion: None,
                    }]);
                }
            }
            WorkerBehavior::PanicAfterGlobalPasses(limit) => {
                assert!(
                    global_call <= *limit,
                    "simulated total outage on slot {} at global pass {global_call}",
                    self.slot
                );
            }
            WorkerBehavior::Sleep(duration) => {
                std::thread::sleep(*duration);
            }
        }

        let mut diags = Vec::new();
        for sid in to_check {
            let Some(sv) = overlay.symbols.get(sid).filter(|sv| sv.alive) else {
                continue;
            };
            if sv.body == "BAD" {
                diags.push(Diagnostic {
                    symbol_id: sid.clone(),
                    line: 1,
                    message: format!("syntax error in `{sid}`"),
                    suggestion: None,
                });
            }
            for line in sv.body.lines() {
                let mut parts = line.splitn(3, ' ');
                if parts.next() != Some("expects") {
                    continue;
                }
                let (Some(callee), Some(want)) = (parts.next(), parts.next()) else {
                    continue;
                };
                let got = overlay
                    .symbols
                    .get(callee)
                    .filter(|c| c.alive)
                    .map(|c| c.contract.surface.clone());
                if got.as_deref() != Some(want) {
                    diags.push(Diagnostic {
                        symbol_id: sid.clone(),
                        line: 1,
                        message: format!("`{sid}` expects `{callee}: {want}`, got {got:?}"),
                        suggestion: None,
                    });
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
        Err("projection unsupported by the slot probe".into())
    }
}

pub(super) fn sym_with(
    id: &str,
    ctr: &str,
    body: &str,
    surface: &str,
    deps: &[&str],
) -> SymbolVersion {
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
        contract: Contract::new("test", surface),
        refs: deps
            .iter()
            .map(|to| DependencyEdge {
                to: (*to).into(),
                kind: EdgeKind::Calls,
            })
            .collect(),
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

pub(super) fn wide_repo(n: usize) -> Arc<Mutex<MemoryStore>> {
    let mut containers = BTreeMap::new();
    let mut symbols = BTreeMap::new();
    for i in 0..n {
        let (s, c) = (format!("s{i}"), format!("c{i}"));
        let mut ctr = Container::new(c.clone(), "test", "module", format!("{c}.test"), false);
        ctr.members = vec![s.clone()];
        ctr.rehash();
        containers.insert(c.clone(), ctr);
        symbols.insert(s.clone(), sym_with(&s, &c, "v1", "fn()", &[]));
    }
    let (store, _) = MemoryStore::init_with_root(Snapshot::from_maps(symbols, containers), "main");
    Arc::new(Mutex::new(store))
}

pub(super) fn tx_on_head(
    store: &Mutex<MemoryStore>,
    tx_id: u64,
    writes: Vec<SymbolVersion>,
) -> TxHandle {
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
        unresolved_ratchet: UnresolvedRatchet::Off,
    }
}

pub(super) fn pending(tx: TxHandle) -> PendingCommit {
    let id = tx.tx_id;
    PendingCommit {
        tx,
        meta: CommitMeta {
            message: Some(format!("commit of tx {id}")),
            timestamp_ms: None,
        },
    }
}

pub(super) fn make_batch(
    store: &Mutex<MemoryStore>,
    k: usize,
    bad: &BTreeSet<usize>,
) -> Vec<PendingCommit> {
    (0..k)
        .map(|i| {
            let body = if bad.contains(&i) {
                "BAD".to_string()
            } else {
                format!("v2 by {i}")
            };
            pending(tx_on_head(
                store,
                u64::try_from(i).unwrap() + 1,
                vec![sym_with(
                    &format!("s{i}"),
                    &format!("c{i}"),
                    &body,
                    "fn()",
                    &[],
                )],
            ))
        })
        .collect()
}

pub(super) fn make_pool(
    behaviors: &[WorkerBehavior],
    tracker: &Arc<ConcurrencyTracker>,
) -> CompilerPool {
    let behaviors = behaviors.to_vec();
    let tracker = Arc::clone(tracker);
    CompilerPool::new(
        CompilerPoolConfig {
            max_workers: behaviors.len(),
            max_queue_depth: 64,
            retry_after_secs: 1,
        },
        move |slot| {
            let behavior = behaviors[slot].clone();
            SlotProbe::new(slot, behavior, Arc::clone(&tracker))
        },
    )
}

pub(super) fn pooled_committer(
    store: &Arc<Mutex<MemoryStore>>,
    pool: CompilerPool,
) -> Arc<GroupCommitter> {
    let guard_tracker = ConcurrencyTracker::new(false);
    let guard_adapter: Arc<dyn LanguageAdapter> =
        SlotProbe::new(usize::MAX, WorkerBehavior::Healthy, guard_tracker);
    let shared: SharedStore = store.clone();
    Arc::new(GroupCommitter::with_parts(
        shared,
        guard_adapter,
        Some(pool),
        Arc::new(tokio::sync::Mutex::new(())),
        GroupCommitConfig {
            window_ms: 0,
            max_batch_size: 16,
        },
    ))
}

pub(super) fn head_seq(store: &Mutex<MemoryStore>) -> u64 {
    store.lock().unwrap().head_snapshot("main").unwrap().0.seq
}

/// Audit every commit from `HEAD` back to genesis: linear parent chain, valid snapshot at every
/// commit, and every published `HEAD` is an ancestor of the final `HEAD` (zero reverts).
pub(super) fn assert_history_valid_and_linear(
    store: &Mutex<MemoryStore>,
    report: &GroupCommitReport,
) {
    let audit = SlotProbe::new(0, WorkerBehavior::Healthy, ConcurrencyTracker::new(false));
    let s = store.lock().unwrap();
    let tip = s.get_ref("main").unwrap();
    let mut cursor = Some(tip.clone());
    let mut expected_seq = s.get_commit(&tip).unwrap().seq;
    while let Some(cid) = cursor {
        let commit = s.get_commit(&cid).unwrap();
        assert_eq!(commit.seq, expected_seq, "linear seq chain");
        let snap = s.get_snapshot(&commit.snapshot_id).unwrap();
        let live: BTreeSet<SymbolId> = snap.live_symbols().map(|(id, _)| id.clone()).collect();
        assert!(
            audit.validate_scoped(&snap, &live).is_ok(),
            "commit {} (seq {}) is invalid",
            commit.commit_id,
            commit.seq
        );
        assert!(commit.parents.len() <= 1, "group commit never merges");
        cursor = commit.parents.first().cloned();
        expected_seq = expected_seq.saturating_sub(1);
    }
    let ancestors = s.ancestors(&tip).unwrap();
    let mut last_seq = 0;
    for published in &report.published_heads {
        assert!(
            ancestors.contains(published),
            "published HEAD {published} was reverted"
        );
        let seq = s.get_commit(published).unwrap().seq;
        assert!(seq > last_seq, "published HEADs only move forward");
        last_seq = seq;
    }
}

pub(super) fn next_rand(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

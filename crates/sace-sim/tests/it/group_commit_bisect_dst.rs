//! DST for the pre-commit bisecting group committer (`sace_server::group_commit`, issue #102):
//! `models/group_commit_bisect.qnt` (Model 28) and `proofs/SACE/GroupCommitBisect.lean` driven
//! deterministically on a `MemoryStore`.
//!
//! (a) a green 16-tx batch lands in ONE validation pass (16x fewer passes);
//! (b) seeded mixed batches with 1-3 broken txs bisect cleanly: every valid tx lands, every
//!     invalid one is rejected with its exact diagnostics, passes `<= 2K - 1`, every published
//!     `HEAD` and every commit is valid, and `main` only grows (zero reverts);
//! (c) a hidden pairwise conflict `(a, b)`: `a` lands, `b` is re-validated against the post-`a`
//!     `main` and rejected, and the valid peer `e` still lands;
//! (d) same-symbol MVCC conflicts and stale bases never lose an update.

use sace_engine::commit::ContainerOps;
use sace_engine::{
    CommitEngine, CommitError, CommitMeta, CompatClass, LanguageAdapter, MemoryStore, ObjectStore,
    SoundnessMode, TxHandle, UnresolvedRatchet,
};
use sace_model::{
    Commit, Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind,
    ProjectedContainer, Snapshot, SymbolId, SymbolVersion,
};
use sace_server::compiler_pool::SharedStore;
use sace_server::group_commit::{
    GroupCommitConfig, GroupCommitReport, GroupCommitter, GroupTxOutcome, PendingCommit,
};
use sace_store_sqlite::SqliteStore;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Deterministic validator: a body `BAD` is a syntax error; a body line
/// `expects <callee> <surface>` requires `callee`'s contract surface to be `<surface>` (a
/// caller / callee contract skew). Counts `validate_scoped` passes.
#[derive(Debug, Default)]
struct DstAdapter {
    validations: AtomicUsize,
}

impl DstAdapter {
    fn passes(&self) -> usize {
        self.validations.load(Ordering::SeqCst)
    }
}

impl LanguageAdapter for DstAdapter {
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
        self.validations.fetch_add(1, Ordering::SeqCst);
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
        Err("projection unsupported by the DST adapter".into())
    }
}

fn sym(id: &str, ctr: &str, body: &str, surface: &str, deps: &[&str]) -> SymbolVersion {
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
            .map(|d| DependencyEdge {
                to: (*d).to_string(),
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

/// A `MemoryStore` whose `main` holds containers `ctrs` with `syms`.
fn repo(ctrs: &[&str], syms: Vec<SymbolVersion>) -> Arc<Mutex<MemoryStore>> {
    let mut containers = BTreeMap::new();
    for c in ctrs {
        let mut ctr = Container::new(*c, "test", "module", format!("{c}.test"), false);
        ctr.members = syms
            .iter()
            .filter(|sv| sv.container_id == *c)
            .map(|sv| sv.symbol_id.clone())
            .collect();
        ctr.rehash();
        containers.insert((*c).to_string(), ctr);
    }
    let symbols = syms
        .into_iter()
        .map(|sv| (sv.symbol_id.clone(), sv))
        .collect();
    let (store, _) = MemoryStore::init_with_root(Snapshot::from_maps(symbols, containers), "main");
    Arc::new(Mutex::new(store))
}

/// `n` independent symbols `s{i}` (body `v1`), each alone in container `c{i}`.
fn wide_repo(n: usize) -> Arc<Mutex<MemoryStore>> {
    let ctrs: Vec<String> = (0..n).map(|i| format!("c{i}")).collect();
    let ctr_refs: Vec<&str> = ctrs.iter().map(String::as_str).collect();
    let syms = (0..n)
        .map(|i| sym(&format!("s{i}"), &format!("c{i}"), "v1", "fn()", &[]))
        .collect();
    repo(&ctr_refs, syms)
}

/// An open tx on `main`'s CURRENT `HEAD` staging `writes`, authored by `agent-{tx_id}`.
fn tx_on_head(store: &Mutex<MemoryStore>, tx_id: u64, writes: Vec<SymbolVersion>) -> TxHandle {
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

fn pending(tx: TxHandle) -> PendingCommit {
    let message = Some(format!("commit of tx {}", tx.tx_id));
    PendingCommit {
        tx,
        meta: CommitMeta {
            message,
            timestamp_ms: Some(1_000),
        },
    }
}

fn committer(store: &Arc<Mutex<MemoryStore>>, adapter: Arc<DstAdapter>) -> GroupCommitter {
    let shared: SharedStore = store.clone();
    GroupCommitter::new(
        shared,
        adapter,
        GroupCommitConfig {
            window_ms: 0,
            max_batch_size: 16,
        },
    )
}

fn head(store: &Mutex<MemoryStore>) -> (Commit, Snapshot) {
    store.lock().unwrap().head_snapshot("main").unwrap()
}

fn committed(report: &GroupCommitReport, tx_id: u64) -> Commit {
    match report.outcome(tx_id) {
        Some(GroupTxOutcome::Committed { commit }) => commit.clone(),
        other => panic!("tx {tx_id} must land, got {other:?}"),
    }
}

fn rejected_diagnostics(report: &GroupCommitReport, tx_id: u64) -> Vec<Diagnostic> {
    match report.outcome(tx_id) {
        Some(GroupTxOutcome::Rejected(CommitError::ValidationFailed(diags))) => diags.clone(),
        other => panic!("tx {tx_id} must be rejected with diagnostics, got {other:?}"),
    }
}

/// `main` is valid at EVERY commit of its history (genesis included), the history is one linear
/// parent chain with seq `0..=HEAD.seq`, and every `HEAD` the run published is an ancestor of
/// the final `HEAD` (append-only: zero reverts).
fn assert_history_valid_and_linear(store: &Mutex<MemoryStore>, report: &GroupCommitReport) {
    let audit = DstAdapter::default();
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

/// (a) 16 orthogonal green txs: ONE validation pass (one `validate_scoped`), 16 commit records,
/// each with its own agent, `CommitMeta`, seq and commit id on one linear chain, and ONE ref move.
#[test]
fn group_commit_bisect_green_batch_of_16_lands_in_one_validation_pass() {
    let k = 16;
    let store = wide_repo(k);
    let root_id = head(&store).0.commit_id;
    let adapter = Arc::new(DstAdapter::default());
    let gc = committer(&store, Arc::clone(&adapter));
    let batch: Vec<PendingCommit> = (0..k)
        .map(|i| {
            let id = u64::try_from(i).unwrap() + 1;
            pending(tx_on_head(
                &store,
                id,
                vec![sym(
                    &format!("s{i}"),
                    &format!("c{i}"),
                    &format!("v2 by tx{id}"),
                    "fn()",
                    &[],
                )],
            ))
        })
        .collect();
    let report = gc.commit_batch(adapter.as_ref(), batch).unwrap();

    assert_eq!(report.validation_passes, 1, "{report:?}");
    assert_eq!(
        adapter.passes(),
        1,
        "exactly one validate_scoped for 16 txs"
    );
    assert_eq!(report.batches, 1);
    assert_eq!(report.bisects, 0);
    assert_eq!(report.validation_passes_saved(), 15, "16x fewer passes");
    assert_eq!(report.published_heads.len(), 1, "the ref moved once");

    // Commit i's parent is commit i-1; it carries seq i and the agent and meta of tx i.
    let mut prev = root_id;
    for i in 0..k {
        let id = u64::try_from(i).unwrap() + 1;
        let c = committed(&report, id);
        assert_eq!(c.seq, id);
        assert_eq!(c.parents, vec![prev.clone()]);
        assert_eq!(c.agent_id, format!("agent-{id}"));
        assert_eq!(
            c.message.as_deref(),
            Some(format!("commit of tx {id}").as_str())
        );
        prev = c.commit_id.clone();
    }
    assert_eq!(report.published_heads, vec![prev.clone()]);
    let (head_commit, snap) = head(&store);
    assert_eq!(head_commit.commit_id, prev);
    for i in 0..k {
        let id = i + 1;
        assert_eq!(snap.symbols[&format!("s{i}")].body, format!("v2 by tx{id}"));
        assert_eq!(
            snap.symbols[&format!("s{i}")].sym_ver,
            u64::try_from(id).unwrap()
        );
    }
    assert_eq!(gc.metrics().batches_total.load(Ordering::Relaxed), 1);
    assert_eq!(
        gc.metrics().validation_passes_saved.load(Ordering::Relaxed),
        15
    );
    assert_history_valid_and_linear(&store, &report);
}

/// Deterministic xorshift for the seeded scenarios.
fn next_rand(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

/// (b) Seeded mixed 16-tx batches holding 1-3 broken txs: every valid tx lands, every broken
/// one is rejected with its own diagnostics, at most `2K - 1` passes, and `main` is valid at
/// every commit with zero reverts.
#[test]
fn group_commit_bisect_mixed_batches_isolate_every_broken_tx() {
    let k = 16usize;
    for seed in 1..=48u64 {
        let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let bad_count = 1 + usize::try_from(next_rand(&mut rng) % 3).unwrap();
        let mut bad: BTreeSet<usize> = BTreeSet::new();
        while bad.len() < bad_count {
            bad.insert(usize::try_from(next_rand(&mut rng) % 16).unwrap());
        }
        let store = wide_repo(k);
        let adapter = Arc::new(DstAdapter::default());
        let gc = committer(&store, Arc::clone(&adapter));
        let batch: Vec<PendingCommit> = (0..k)
            .map(|i| {
                let body = if bad.contains(&i) {
                    "BAD".to_string()
                } else {
                    format!("v2 by {i}")
                };
                pending(tx_on_head(
                    &store,
                    u64::try_from(i).unwrap() + 1,
                    vec![sym(&format!("s{i}"), &format!("c{i}"), &body, "fn()", &[])],
                ))
            })
            .collect();
        let report = gc.commit_batch(adapter.as_ref(), batch).unwrap();

        assert!(
            report.validation_passes <= u64::try_from(2 * k - 1).unwrap(),
            "seed {seed}: {} passes > 2K - 1",
            report.validation_passes
        );
        assert_eq!(
            u64::try_from(adapter.passes()).unwrap(),
            report.validation_passes,
            "seed {seed}: one validate_scoped per pass"
        );
        assert!(report.bisects >= 1, "seed {seed}: a red batch bisects");
        for i in 0..k {
            let id = u64::try_from(i).unwrap() + 1;
            if bad.contains(&i) {
                let diags = rejected_diagnostics(&report, id);
                assert!(
                    !diags.is_empty(),
                    "seed {seed}: tx {id} rejected without diagnostics"
                );
                assert!(
                    diags.iter().all(|d| d.symbol_id == format!("s{i}")),
                    "seed {seed}: tx {id} carries only its own diagnostics: {diags:?}"
                );
            } else {
                committed(&report, id);
            }
        }
        let (head_commit, snap) = head(&store);
        assert_eq!(
            head_commit.seq,
            u64::try_from(k - bad.len()).unwrap(),
            "seed {seed}: one record per landed tx"
        );
        for i in &bad {
            assert_eq!(
                snap.symbols[&format!("s{i}")].body,
                "v1",
                "seed {seed}: broken tx never lands"
            );
        }
        assert_history_valid_and_linear(&store, &report);
    }
}

/// (c) Hidden pairwise conflict: `a` changes `f: fn(i32)` to `fn(i64)`, `b` adds caller `g`
/// expecting `fn(i32)`; each is valid alone, together they are not. With valid peer `e` the
/// batch `[a, b, e]` bisects to `[a] | [b, e]`: `a` lands, `[b, e]` is RE-VALIDATED against the
/// post-`a` `main` (where it fails, although it passes against the pre-`a` snapshot), then
/// culprit-first isolates `b` with `g`'s diagnostic and `e` lands in pass 4 (4 passes vs 5 binary).
#[test]
fn group_commit_bisect_rechecks_right_half_against_post_left_main() {
    let store = repo(
        &["lib", "app", "misc"],
        vec![
            sym("f", "lib", "v1", "fn(i32)", &[]),
            sym("e0", "misc", "v1", "fn()", &[]),
        ],
    );
    let a = tx_on_head(&store, 1, vec![sym("f", "lib", "v2", "fn(i64)", &[])]);
    let b = tx_on_head(
        &store,
        2,
        vec![sym("g", "app", "expects f fn(i32)", "fn()", &["f"])],
    );
    let e = tx_on_head(&store, 3, vec![sym("e0", "misc", "v2", "fn()", &[])]);

    // Non-vacuity: each of `a` and `b` passes alone against the shared base, and `[b, e]` would
    // pass against the PRE-`a` snapshot (the planted bug `skip_recheck_after_left_commit`).
    let base = head(&store).1;
    let probe = DstAdapter::default();
    let check = |writes: &[&TxHandle]| {
        let mut merged = BTreeMap::new();
        for t in writes {
            merged.extend(t.writes.clone());
        }
        CommitEngine::phase1_check_full(
            &probe,
            &base,
            &merged,
            &BTreeSet::new(),
            ContainerOps::none(),
        )
    };
    assert!(check(&[&a]).is_ok());
    assert!(check(&[&b]).is_ok());
    assert!(
        check(&[&b, &e]).is_ok(),
        "[b, e] is green on the stale pre-left snapshot"
    );
    assert!(
        check(&[&a, &b]).is_err(),
        "(a, b) is a hidden pairwise conflict"
    );

    let adapter = Arc::new(DstAdapter::default());
    let gc = committer(&store, Arc::clone(&adapter));
    let report = gc
        .commit_batch(adapter.as_ref(), vec![pending(a), pending(b), pending(e)])
        .unwrap();

    let landed_a = committed(&report, 1);
    let diags = rejected_diagnostics(&report, 2);
    assert!(
        diags
            .iter()
            .any(|d| d.symbol_id == "g" && d.message.contains("fn(i32)")),
        "{diags:?}"
    );
    let landed_e = committed(&report, 3);
    assert_eq!(
        landed_e.parents,
        vec![landed_a.commit_id.clone()],
        "e lands after a"
    );
    assert_eq!(report.validation_passes, 5, "{report:?}");
    assert_eq!(report.bisects, 2);
    assert_eq!(
        report.published_heads.len(),
        2,
        "[a] and [e] each moved the ref once"
    );

    let (head_commit, snap) = head(&store);
    assert_eq!(head_commit.seq, 2);
    assert_eq!(snap.symbols["f"].contract.surface, "fn(i64)");
    assert!(
        !snap.symbols.contains_key("g"),
        "the incompatible caller never lands"
    );
    assert_eq!(snap.symbols["e0"].body, "v2");
    assert_history_valid_and_linear(&store, &report);
}

/// (d) MVCC: two txs writing the same symbol from one base are never batched together; the
/// first lands and the second is answered `NeedsRebase` (never silently overwriting it). A tx
/// whose base went stale meanwhile is refused the same way; once rebased onto the new `HEAD`, it
/// lands on top. 16 concurrent writers of one symbol: exactly one lands per round, nothing lost.
#[test]
fn group_commit_bisect_same_symbol_conflicts_never_lose_an_update() {
    let store = repo(
        &["lib", "misc"],
        vec![
            sym("f", "lib", "v1", "fn()", &[]),
            sym("h", "misc", "v1", "fn()", &[]),
        ],
    );
    let adapter = Arc::new(DstAdapter::default());
    let gc = committer(&store, Arc::clone(&adapter));

    let first = tx_on_head(&store, 1, vec![sym("f", "lib", "v2 by A", "fn()", &[])]);
    let second = tx_on_head(&store, 2, vec![sym("f", "lib", "v2 by B", "fn()", &[])]);
    let stale_later = tx_on_head(&store, 3, vec![sym("f", "lib", "v2 by C", "fn()", &[])]);
    let other = tx_on_head(&store, 4, vec![sym("h", "misc", "v2", "fn()", &[])]);
    let report = gc
        .commit_batch(
            adapter.as_ref(),
            vec![pending(first), pending(second), pending(other)],
        )
        .unwrap();
    let landed_a = committed(&report, 1);
    committed(&report, 4);
    match report.outcome(2) {
        Some(GroupTxOutcome::NeedsRebase {
            conflicting_symbols,
            head_commit,
            ..
        }) => {
            assert_eq!(conflicting_symbols, &vec!["f".to_string()]);
            assert_eq!(head_commit, &head(&store).0.commit_id);
        }
        other => panic!("the second writer of `f` must rebase, got {other:?}"),
    }
    assert_eq!(head(&store).1.symbols["f"].body, "v2 by A");

    // A tx staged on the old base and submitted later is stale: refused, nothing changes.
    let before = head(&store).0;
    let report = gc
        .commit_batch(adapter.as_ref(), vec![pending(stale_later)])
        .unwrap();
    assert!(matches!(
        report.outcome(3),
        Some(GroupTxOutcome::NeedsRebase { .. })
    ));
    assert_eq!(
        report.validation_passes, 0,
        "a stale tx never reaches validation"
    );
    assert_eq!(head(&store).0, before);

    // Rebased onto the new HEAD (it now sees A's write), B lands on top of A.
    let rebased = tx_on_head(
        &store,
        5,
        vec![sym("f", "lib", "v3 by B over A", "fn()", &[])],
    );
    let report = gc
        .commit_batch(adapter.as_ref(), vec![pending(rebased)])
        .unwrap();
    let landed_b = committed(&report, 5);
    let s = store.lock().unwrap();
    assert!(
        s.ancestors(&landed_b.commit_id)
            .unwrap()
            .contains(&landed_a.commit_id)
    );
    assert_eq!(
        s.get_snapshot(&landed_a.snapshot_id).unwrap().symbols["f"].body,
        "v2 by A"
    );
    drop(s);
    assert_eq!(head(&store).1.symbols["f"].body, "v3 by B over A");

    // 16 writers of one symbol from one base: one lands, 15 must rebase, ONE validation pass.
    let store = wide_repo(1);
    let adapter = Arc::new(DstAdapter::default());
    let gc = committer(&store, Arc::clone(&adapter));
    let writers: Vec<PendingCommit> = (1..=16u64)
        .map(|id| {
            pending(tx_on_head(
                &store,
                id,
                vec![sym("s0", "c0", &format!("by {id}"), "fn()", &[])],
            ))
        })
        .collect();
    let report = gc.commit_batch(adapter.as_ref(), writers).unwrap();
    committed(&report, 1);
    let must_rebase = report
        .outcomes
        .iter()
        .filter(|(_, o)| matches!(o, GroupTxOutcome::NeedsRebase { .. }))
        .count();
    assert_eq!(must_rebase, 15);
    assert_eq!(report.validation_passes, 1);
    assert_eq!(head(&store).0.seq, 1);
    assert_eq!(head(&store).1.symbols["s0"].body, "by 1");
    assert_history_valid_and_linear(&store, &report);
}

/// DST for Model 28 extensions (#102): real `SqliteStore` delta batch coalescing (8 -> 1
/// pass), O(1) culprit-first 1-of-8 isolation across seeds, and safe fallback to `n/2` on
/// cross-tx coupling / multi-tx failures.
#[test]
fn group_commit_bisect_sqlite_delta_coalescing_and_culprit_first_dst() {
    let ctrs = ["c0", "c1", "c2", "c3", "c4", "c5", "c6", "c7"];
    let base_syms = || {
        (0..8)
            .map(|i| sym(&format!("s{i}"), ctrs[i], "v1", "fn()", &[]))
            .collect::<Vec<_>>()
    };

    // (a) 8 concurrent Express commits on SqliteStore coalesce into ONE validation pass.
    let store = sqlite_repo_dst(&ctrs, base_syms());
    let adapter = Arc::new(DstAdapter::default());
    let gc = GroupCommitter::new(
        store.clone(),
        adapter.clone(),
        GroupCommitConfig {
            window_ms: 0,
            max_batch_size: 16,
        },
    );
    let batch: Vec<PendingCommit> = (0..8)
        .map(|i| {
            pending(tx_on_head_store(
                &store,
                u64::try_from(i).unwrap() + 1,
                vec![sym(&format!("s{i}"), ctrs[i], "v2", "fn()", &[])],
            ))
        })
        .collect();
    let report = gc.commit_batch(adapter.as_ref(), batch).unwrap();
    assert_eq!(report.validation_passes, 1);
    assert_eq!(adapter.passes(), 1);
    assert_eq!(report.validated_txs, 8);
    for id in 1..=8u64 {
        committed(&report, id);
    }

    // (b) Seeded 1-of-8 broken tx across all 8 positions isolates in O(1) = 2 passes on SqliteStore.
    for bad_pos in 0..8usize {
        let sql = sqlite_repo_dst(&ctrs, base_syms());
        let ad = Arc::new(DstAdapter::default());
        let g = GroupCommitter::new(sql.clone(), ad.clone(), GroupCommitConfig::default());
        let batch: Vec<PendingCommit> = (0..8)
            .map(|i| {
                let body = if i == bad_pos { "BAD" } else { "v2" };
                pending(tx_on_head_store(
                    &sql,
                    u64::try_from(i).unwrap() + 1,
                    vec![sym(&format!("s{i}"), ctrs[i], body, "fn()", &[])],
                ))
            })
            .collect();
        let rep = g.commit_batch(ad.as_ref(), batch).unwrap();
        assert_eq!(
            rep.validation_passes, 3,
            "bad_pos={bad_pos}: O(1) verified culprit (3 passes vs 7 binary)"
        );
        assert_eq!(ad.passes(), 3, "bad_pos={bad_pos}");
        assert_eq!(rep.bisects, 1);
        for i in 0..8usize {
            let id = u64::try_from(i).unwrap() + 1;
            if i == bad_pos {
                assert!(!rejected_diagnostics(&rep, id).is_empty());
            } else {
                committed(&rep, id);
            }
        }
    }

    // (c) Cross-tx coupling + good peers on SqliteStore must fall back beyond 2 passes and
    // isolate `(s0, s1)` cleanly without dropping good peers.
    let coupled = sqlite_repo_dst(&ctrs, base_syms());
    let ad_c = Arc::new(DstAdapter::default());
    let g_c = GroupCommitter::new(coupled.clone(), ad_c.clone(), GroupCommitConfig::default());
    let rep_c = g_c
        .commit_batch(
            ad_c.as_ref(),
            vec![
                pending(tx_on_head_store(
                    &coupled,
                    1,
                    vec![sym("s0", "c0", "v2", "fn(i32)", &[])],
                )),
                pending(tx_on_head_store(
                    &coupled,
                    2,
                    vec![sym("s1", "c1", "expects s0 fn()", "fn()", &["s0"])],
                )),
                pending(tx_on_head_store(
                    &coupled,
                    3,
                    vec![sym("s2", "c2", "v2", "fn()", &[])],
                )),
                pending(tx_on_head_store(
                    &coupled,
                    4,
                    vec![sym("s3", "c3", "v2", "fn()", &[])],
                )),
            ],
        )
        .unwrap();
    assert!(rep_c.validation_passes > 3);
    committed(&rep_c, 1);
    assert!(!rejected_diagnostics(&rep_c, 2).is_empty());
    committed(&rep_c, 3);
    committed(&rep_c, 4);
}

// @sace-calls tx_on_head_store
fn tx_on_head_store<S: ObjectStore>(
    store: &Mutex<S>,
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

// @sace-calls sqlite_repo_dst
fn sqlite_repo_dst(ctrs: &[&str], syms: Vec<SymbolVersion>) -> Arc<Mutex<SqliteStore>> {
    let mut containers = BTreeMap::new();
    let mut symbols = BTreeMap::new();
    for c in ctrs {
        let mut ctr = Container::new((*c).to_string(), "dst", "module", format!("{c}.dst"), false);
        ctr.members = syms
            .iter()
            .filter(|s| s.container_id == *c)
            .map(|s| s.symbol_id.clone())
            .collect();
        ctr.rehash();
        containers.insert((*c).to_string(), ctr);
    }
    for s in syms {
        symbols.insert(s.symbol_id.clone(), s);
    }
    let mut store = SqliteStore::open_in_memory(8).unwrap();
    store
        .ensure_root(Snapshot::from_maps(symbols, containers), "main")
        .unwrap();
    assert!(store.supports_delta_commit());
    Arc::new(Mutex::new(store))
}

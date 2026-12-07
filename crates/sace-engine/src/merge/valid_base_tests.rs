//! Merging onto a trusted upstream base (stacked PR export).

use super::tests::{BodyAdapter, branch, dag_commit, resolution_repo, semantic_diags};
use super::{MergeEngine, MergeOutcome};
use crate::store::{MemoryStore, ObjectStore};
use sace_model::{CommitId, Contract, Diagnostic, Snapshot, SymbolId};
use std::collections::BTreeSet;

/// `resolution_repo` with `m1` listed in source order `h, g, f`, which `(order_rank, id)`
/// does not reproduce.
fn source_ordered_repo() -> (MemoryStore, CommitId) {
    let (store, root) = resolution_repo();
    let mut snap = store
        .get_snapshot(&store.get_commit(&root).unwrap().snapshot_id)
        .unwrap();
    let ctr = snap.containers.get_mut("m1").unwrap();
    ctr.members = vec!["h".into(), "g".into(), "f".into()];
    ctr.rehash();
    snap.compute_id();
    MemoryStore::init_with_root(snap, "main")
}

fn last_checked(adapter: &BodyAdapter) -> BTreeSet<SymbolId> {
    adapter.checked.lock().unwrap().last().unwrap().clone()
}

fn ids(ids: &[&str]) -> BTreeSet<SymbolId> {
    ids.iter().map(|id| (*id).to_string()).collect()
}

#[test]
fn onto_a_valid_base_only_the_heads_changes_are_checked_and_untouched_layout_stays() {
    let adapter = BodyAdapter::default();
    let (mut store, root) = source_ordered_repo();
    let upstream = branch(&mut store, &root, "upstream", &[("g", "fn g() { 1 }")]);
    let pr = branch(&mut store, &root, "pr", &[("f", "fn f() { 2 }")]);

    let MergeOutcome::Merged(merged) =
        MergeEngine::merge_onto_valid_base(&store, &adapter, &upstream, &pr).unwrap()
    else {
        panic!("clean merge expected");
    };
    assert_eq!(
        last_checked(&adapter),
        ids(&["f"]),
        "upstream's `g` is not re-checked"
    );
    assert_eq!(merged.containers["m1"].members, vec!["h", "g", "f"]);
    assert_eq!(merged.symbols["f"].body, "fn f() { 2 }");
    assert_eq!(merged.symbols["g"].body, "fn g() { 1 }");
}

/// `(base, head)` where `head` changes the face of `f`, so its caller `h` is checked.
fn face_change_against(
    store: &mut MemoryStore,
    root: &CommitId,
    base_edits: &[(&str, &str)],
    f_body: &'static str,
) -> (CommitId, CommitId) {
    let upstream = branch(store, root, "upstream", base_edits);
    let pr = dag_commit(store, &[root], "pr", move |snap| {
        let f = snap.symbols.get_mut("f").unwrap();
        f.body = f_body.into();
        f.contract = Contract::new("mock", "2.0");
        f.rehash();
        vec!["f".into()]
    });
    (upstream, pr)
}

#[test]
fn onto_a_valid_base_inherited_diagnostics_pass_and_introduced_ones_fail() {
    let adapter = BodyAdapter::default();
    let broken_upstream = [("h", "TYPE_ERROR call:f")];

    let (mut store, root) = resolution_repo();
    let (upstream, pr) = face_change_against(&mut store, &root, &broken_upstream, "fn f(x) {}");
    let outcome = MergeEngine::merge_onto_valid_base(&store, &adapter, &upstream, &pr).unwrap();
    assert!(
        matches!(outcome, MergeOutcome::Merged(_)),
        "the base already reports `h`: {outcome:?}"
    );

    let (mut store, root) = resolution_repo();
    let (upstream, pr) = face_change_against(&mut store, &root, &broken_upstream, "TYPE_ERROR");
    let MergeOutcome::Conflicts(conflicts) =
        MergeEngine::merge_onto_valid_base(&store, &adapter, &upstream, &pr).unwrap()
    else {
        panic!("the head's own error must fail");
    };
    let failed: Vec<SymbolId> = semantic_diags(&conflicts)
        .into_iter()
        .map(|diag| diag.symbol_id)
        .collect();
    assert_eq!(failed, vec!["f".to_string()]);
}

/// A checker that is refused admission: it reports that it did not run, not a finding.
struct Refused(BodyAdapter);

fn refusal() -> Diagnostic {
    Diagnostic::not_run("h".into(), 0, "compile lane over budget".into(), None)
}

crate::delegate_language_adapter! {
    impl LanguageAdapter for Refused => |this| this.0;
    fn validate_scoped(
        &self,
        _: &Snapshot,
        _: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        Err(vec![refusal()])
    }
}

fn inherited_finding() -> Diagnostic {
    Diagnostic {
        symbol_id: "h".into(),
        line: 1,
        message: "type error upstream already has".into(),
        suggestion: None,
    }
}

#[test]
fn a_baseline_that_did_not_run_fails_with_its_own_reason() {
    let (store, root) = resolution_repo();
    let base = store
        .get_snapshot(&store.get_commit(&root).unwrap().snapshot_id)
        .unwrap();
    let adapter = Refused(BodyAdapter::default());
    let left = MergeEngine::introduced_diagnostics(
        &adapter,
        &base,
        &ids(&["h"]),
        vec![inherited_finding()],
    );
    assert_eq!(
        left,
        vec![inherited_finding(), refusal()],
        "keep the finding and report the check that did not run"
    );
}

#[test]
fn a_check_that_did_not_run_is_never_excused_by_the_same_refusal() {
    let (store, root) = resolution_repo();
    let base = store
        .get_snapshot(&store.get_commit(&root).unwrap().snapshot_id)
        .unwrap();
    let adapter = Refused(BodyAdapter::default());
    let left = MergeEngine::introduced_diagnostics(&adapter, &base, &ids(&["h"]), vec![refusal()]);
    assert_eq!(left, vec![refusal()], "unchecked code must not pass");
}

#[test]
fn an_unfinished_check_excuses_nothing() {
    let (store, root) = resolution_repo();
    let base = store
        .get_snapshot(&store.get_commit(&root).unwrap().snapshot_id)
        .unwrap();
    let stopped = inherited_finding().incomplete();
    assert!(stopped.is_not_run(), "{stopped:?}");
    let adapter = Refused(BodyAdapter::default());
    let left =
        MergeEngine::introduced_diagnostics(&adapter, &base, &ids(&["h"]), vec![stopped.clone()]);
    assert_eq!(left, vec![stopped]);
}

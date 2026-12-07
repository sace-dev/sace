//! Batched impact through the router.

use super::RouterAdapter;
use super::tests::symbol;
use crate::adapter::{CompatClass, LanguageAdapter, SoundnessMode};
use sace_model::{
    ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer, Snapshot,
    SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

/// Records every `impacted_many` batch and the symbol count of the view it was handed.
/// `impacted` is the live direct callers.
#[derive(Debug, Default)]
struct Batches(Arc<Mutex<Vec<(usize, usize)>>>);

impl LanguageAdapter for Batches {
    fn language(&self) -> &'static str {
        "mock"
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::DynamicPartial
    }
    fn compute_derived_writes(
        &self,
        _: &Snapshot,
        _: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }
    fn classify_compat(&self, _: &Contract, _: &Contract) -> CompatClass {
        CompatClass::Unknown
    }
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        crate::reverse_dependents(snapshot, "mock", &BTreeSet::from([target.clone()]), false)
    }
    fn impacted_many(
        &self,
        snapshot: &Snapshot,
        targets: &BTreeSet<SymbolId>,
    ) -> BTreeSet<SymbolId> {
        self.0
            .lock()
            .expect("lock")
            .push((snapshot.symbols.len(), targets.len()));
        crate::reverse_dependents(snapshot, "mock", targets, false)
    }
    fn validate_scoped(&self, _: &Snapshot, _: &BTreeSet<SymbolId>) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
    fn project_container(
        &self,
        _: &Snapshot,
        _: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("unused".into())
    }
}

/// `n` symbols `s0..`, each calling the next two, so a target set contains its own callers.
fn call_chain(n: usize) -> Snapshot {
    let mut snap = Snapshot::default();
    for i in 0..n {
        let mut sv = symbol(&format!("s{i}"), "mock", "c");
        sv.refs = (i + 1..n.min(i + 3))
            .map(|to| DependencyEdge {
                to: format!("s{to}"),
                kind: EdgeKind::Calls,
            })
            .collect();
        sv.rehash();
        snap.symbols.insert(sv.symbol_id.clone(), sv);
    }
    snap
}

/// One language view per batch, never one per target: copying a 496k-symbol view for each of
/// thousands of changed symbols ran a PR dry run out of memory.
#[test]
fn impacted_many_asks_each_language_once_and_matches_per_target_results() {
    let batches = Batches::default();
    let seen = Arc::clone(&batches.0);
    let router = RouterAdapter::new().with("mock", Box::new(batches));
    let snap = call_chain(12);
    let targets: BTreeSet<SymbolId> = (3..9).map(|i| format!("s{i}")).collect();

    let one_by_one: BTreeSet<SymbolId> = targets
        .iter()
        .flat_map(|target| {
            let mut found = router.impacted(&snap, target);
            found.remove(target);
            found
        })
        .collect();
    seen.lock().expect("lock").clear();
    assert_eq!(router.impacted_many(&snap, &targets), one_by_one);
    assert_eq!(*seen.lock().expect("lock"), vec![(12, targets.len())]);
}

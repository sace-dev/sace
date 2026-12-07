use super::{ContainerId, EdgeKind, RouterAdapter, Snapshot, SymbolId, SymbolVersion};
use crate::adapter::{CompatClass, LanguageAdapter, SoundnessMode};
use sace_model::{Container, Contract, DependencyEdge, Diagnostic, ProjectedContainer};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

#[derive(Debug)]
struct SpyChild(Arc<Mutex<Vec<BTreeSet<ContainerId>>>>);

impl LanguageAdapter for SpyChild {
    fn language(&self) -> &'static str {
        "alpha"
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }
    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        _writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        self.0
            .lock()
            .expect("lock")
            .push(snapshot.containers.keys().cloned().collect());
        snapshot
            .symbols
            .get("sym_dep")
            .map(|dep| {
                let mut updated = dep.clone();
                updated.body = "updated_dep".into();
                updated.rehash();
                BTreeMap::from([(updated.symbol_id.clone(), updated)])
            })
            .unwrap_or_default()
    }
    fn classify_compat(&self, _: &Contract, _: &Contract) -> CompatClass {
        CompatClass::Identical
    }
    fn impacted(&self, _: &Snapshot, _: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }
    fn validate_scoped(&self, _: &Snapshot, _: &BTreeSet<SymbolId>) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
    fn project_container(
        &self,
        _: &Snapshot,
        _: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err(String::new())
    }
}

fn make_sym(id: &str, lang: &str, cid: &str, refs: BTreeSet<DependencyEdge>) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: lang.into(),
        kind: "function".into(),
        display_name: id.into(),
        namespace: "value".into(),
        container_id: cid.into(),
        parent_id: None,
        visibility: "pub".into(),
        body: format!("fn {id}() {{}}"),
        doc: String::new(),
        contract: Contract::new(lang, id),
        refs,
        order_rank: 1,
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

#[test]
fn compute_derived_writes_slices_to_touched_and_dependent_containers_only() {
    let mut symbols = BTreeMap::new();
    let mut containers = BTreeMap::new();
    let mut add = |cid: &str, lang: &str, path: &str, sid: &str, refs: BTreeSet<DependencyEdge>| {
        let mut ctr = Container::new(cid, lang, "module", path, false);
        ctr.members.push(sid.into());
        ctr.rehash();
        containers.insert(cid.to_string(), ctr);
        symbols.insert(sid.to_string(), make_sym(sid, lang, cid, refs));
    };
    for i in 0..200 {
        add(
            &format!("ctr_a_{i}"),
            "alpha",
            &format!("a/{i}.alpha"),
            &format!("sym_a_{i}"),
            BTreeSet::new(),
        );
    }
    add(
        "ctr_fwd",
        "alpha",
        "a/fwd.alpha",
        "sym_fwd",
        BTreeSet::new(),
    );
    let dep_refs = BTreeSet::from([
        DependencyEdge {
            to: "sym_a_0".into(),
            kind: EdgeKind::References,
        },
        DependencyEdge {
            to: "sym_fwd".into(),
            kind: EdgeKind::References,
        },
        DependencyEdge {
            to: "sym_beta_0".into(),
            kind: EdgeKind::CrossLangContract,
        },
    ]);
    add("ctr_dep", "alpha", "a/dep.alpha", "sym_dep", dep_refs);
    add(
        "ctr_beta",
        "beta",
        "b/0.beta",
        "sym_beta_0",
        BTreeSet::new(),
    );

    let snapshot = Snapshot::from_maps(symbols, containers);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let router = RouterAdapter::new().with("alpha", Box::new(SpyChild(Arc::clone(&seen))));
    let mut edited = snapshot.symbols["sym_a_0"].clone();
    edited.body = "fn sym_a_0() { 1 }".into();
    edited.rehash();
    let writes = BTreeMap::from([(edited.symbol_id.clone(), edited)]);

    let derived = router.compute_derived_writes(&snapshot, &writes);
    assert_eq!(router.derived_write_passes(), 1);
    let recorded = seen.lock().expect("lock");
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0],
        BTreeSet::from(["ctr_a_0".into(), "ctr_dep".into(), "ctr_fwd".into()]),
        "unrelated alpha and beta containers must not be cloned"
    );
    assert!(
        derived["sym_dep"]
            .refs
            .iter()
            .any(|e| e.kind == EdgeKind::CrossLangContract && e.to == "sym_beta_0")
    );
    let native = RouterAdapter::language_slice(&snapshot, "alpha");
    assert!(matches!(
        RouterAdapter::language_view_for_writes(&native, "alpha", &writes),
        Cow::Borrowed(_)
    ));
}

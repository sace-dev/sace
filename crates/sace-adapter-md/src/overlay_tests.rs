use super::MarkdownOverlay;
use crate::MarkdownAdapter;
use sace_engine::adapter::VALIDATION_INPUT_KIND;
use sace_engine::{CompatClass, LanguageAdapter, SoundnessMode, ValidationHints};
use sace_model::{
    Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

type RecordedCall = (Snapshot, BTreeSet<SymbolId>, ValidationHints);

#[derive(Debug, Default)]
struct RecordingCodeAdapter {
    referenced_paths: BTreeSet<String>,
    calls: Arc<Mutex<Vec<RecordedCall>>>,
}

impl LanguageAdapter for RecordingCodeAdapter {
    fn language(&self) -> &'static str {
        "rust"
    }

    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }

    fn compute_derived_writes(
        &self,
        _: &Snapshot,
        _: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }

    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old == new {
            CompatClass::Identical
        } else {
            CompatClass::Breaking
        }
    }

    fn impacted(&self, _: &Snapshot, _: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }

    fn validation_referenced_paths(
        &self,
        _: &Snapshot,
        _: &BTreeSet<SymbolId>,
    ) -> BTreeSet<String> {
        self.referenced_paths.clone()
    }

    fn validate_scoped(&self, _: &Snapshot, _: &BTreeSet<SymbolId>) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }

    fn validate_scoped_with_hints(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
        hints: ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        self.calls
            .lock()
            .unwrap()
            .push((overlay_snapshot.clone(), to_check.clone(), hints));
        Ok(())
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        cid: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot.containers.get(cid).ok_or("no container")?;
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), String::new())]),
            maps: BTreeMap::new(),
        })
    }

    fn import_repo(&self, _: &str) -> Result<Snapshot, String> {
        Ok(Snapshot::default())
    }
}

fn fixture_snapshot() -> (Snapshot, ContainerId, SymbolId) {
    let mut snap = Snapshot::default();
    let mut code_ctr = Container::new("ctr_code", "rust", "module", "src/lib.rs", false);
    code_ctr.members = vec!["sym_code".to_string()];
    code_ctr.rehash();
    let mut code_sym = SymbolVersion {
        symbol_id: "sym_code".into(),
        alive: true,
        language: "rust".into(),
        kind: "function".into(),
        display_name: "hello".into(),
        namespace: "crate".into(),
        container_id: "ctr_code".into(),
        parent_id: None,
        visibility: "pub".into(),
        body: "fn hello() {}".into(),
        doc: String::new(),
        contract: Contract::new("rust", "fn hello()"),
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
    code_sym.rehash();
    snap.containers.insert("ctr_code".to_string(), code_ctr);
    snap.symbols.insert("sym_code".to_string(), code_sym);

    let (md_ctr, md_syms) =
        MarkdownAdapter::build_file("README.md", "# Title\n\nBody.\n", "ctr_md");
    let md_container = md_ctr.container_id.clone();
    let md_symbol = md_syms[0].symbol_id.clone();
    snap.containers.insert(md_container.clone(), md_ctr);
    for sv in md_syms {
        snap.symbols.insert(sv.symbol_id.clone(), sv);
    }
    snap.compute_id();
    (snap, md_container, md_symbol)
}

fn full_hints() -> ValidationHints {
    ValidationHints {
        direct_packages_only: true,
        advisory: true,
        base_matches_checkout: true,
        changed_containers: Some(BTreeSet::from(["ctr_code".to_string()])),
        base_git_sha: Some("0123456789abcdef".to_string()),
        untracked_verified: true,
        baseline_paths: Some(BTreeSet::from(["src/untouched.rs".to_string()])),
        include_test_targets: true,
    }
}

#[test]
fn forwards_all_validation_hints_and_merges_injected_markdown_containers() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let overlay = MarkdownOverlay::new(
        Box::new(RecordingCodeAdapter {
            referenced_paths: BTreeSet::new(),
            calls: Arc::clone(&calls),
        }),
        MarkdownAdapter::new(),
    );
    let (snap, md_container, md_symbol) = fixture_snapshot();
    let hints = full_hints();
    overlay
        .validate_scoped_with_hints(&snap, &BTreeSet::from(["sym_code".into()]), hints.clone())
        .unwrap();
    overlay
        .validate_scoped_with_hints(
            &snap,
            &BTreeSet::from(["sym_code".into(), md_symbol]),
            hints.clone(),
        )
        .unwrap();

    let recorded = calls.lock().unwrap();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0].2, hints);
    let mut expected_mixed = hints.clone();
    expected_mixed.direct_packages_only = false;
    assert_eq!(recorded[1].2, expected_mixed);
    drop(recorded);

    let injected_calls = Arc::new(Mutex::new(Vec::new()));
    let injected_overlay = MarkdownOverlay::new(
        Box::new(RecordingCodeAdapter {
            referenced_paths: BTreeSet::from(["README.md".to_string()]),
            calls: Arc::clone(&injected_calls),
        }),
        MarkdownAdapter::new(),
    );
    injected_overlay
        .validate_scoped_with_hints(&snap, &BTreeSet::from(["sym_code".into()]), hints.clone())
        .unwrap();
    let mut none_changed = hints.clone();
    none_changed.changed_containers = None;
    injected_overlay
        .validate_scoped_with_hints(
            &snap,
            &BTreeSet::from(["sym_code".into()]),
            none_changed.clone(),
        )
        .unwrap();

    let injected_recorded = injected_calls.lock().unwrap();
    assert_eq!(injected_recorded.len(), 2);
    assert_eq!(
        injected_recorded[0].0.containers[&md_container].kind,
        VALIDATION_INPUT_KIND
    );
    let mut expected_with_md = hints;
    expected_with_md
        .changed_containers
        .as_mut()
        .unwrap()
        .insert(md_container);
    assert_eq!(injected_recorded[0].2, expected_with_md);
    assert_eq!(injected_recorded[1].2, none_changed);
}

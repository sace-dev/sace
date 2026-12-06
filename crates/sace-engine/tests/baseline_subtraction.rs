//! Regression tests for #317: language-agnostic baseline-diagnostic subtraction in commit
//! validation.

#![allow(
    clippy::expect_used,
    reason = "integration-test helpers: a failed setup step IS a test failure"
)]

use sace_engine::{
    CommitEngine, CommitError, CommitMeta, CompatClass, ContainerOps, LanguageAdapter, MemoryStore,
    ObjectStore, PREEXISTING_BASE_DIAGNOSTIC_CODE, SoundnessMode, ValidationHints,
};
use sace_model::{
    Commit, Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind,
    ProjectedContainer, Snapshot, SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

type ValidatorFn = dyn Fn(&Snapshot, &BTreeSet<SymbolId>, &ValidationHints) -> Result<(), Vec<Diagnostic>>
    + Send
    + Sync;

struct ScriptedAdapter {
    seen_hints: Arc<Mutex<Vec<ValidationHints>>>,
    validator: Box<ValidatorFn>,
}

impl LanguageAdapter for ScriptedAdapter {
    fn language(&self) -> &'static str {
        "rust"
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
        if old == new {
            CompatClass::Identical
        } else {
            CompatClass::Breaking
        }
    }

    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        snapshot
            .live_symbols()
            .filter(|(sid, sv)| {
                *sid != target
                    && sv
                        .refs
                        .iter()
                        .any(|e| e.to == *target && e.kind != EdgeKind::Unresolved)
            })
            .map(|(sid, _)| sid.clone())
            .collect()
    }

    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.validate_scoped_with_hints(overlay_snapshot, to_check, ValidationHints::default())
    }

    fn validate_scoped_with_hints(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
        hints: ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        self.seen_hints.lock().expect("lock").push(hints.clone());
        (self.validator)(overlay_snapshot, to_check, &hints)
    }

    fn project_container(
        &self,
        _snapshot: &Snapshot,
        _container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Ok(ProjectedContainer {
            files: BTreeMap::new(),
            maps: BTreeMap::new(),
        })
    }

    fn analyze_symbol(
        &self,
        _overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        let first_line = symbol.body.lines().next().unwrap_or("");
        Ok((symbol.refs.clone(), Contract::new("rust", first_line)))
    }

    fn is_test(&self, symbol: &SymbolVersion) -> bool {
        symbol.body.contains("#[test]")
    }
}

fn make_symbol(
    id: &str,
    ctr: &str,
    name: &str,
    visibility: &str,
    body: &str,
    refs: BTreeSet<DependencyEdge>,
    rank: u64,
) -> SymbolVersion {
    let first_line = body.lines().next().unwrap_or("");
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "rust".into(),
        kind: "function".into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: ctr.into(),
        parent_id: None,
        visibility: visibility.into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("rust", first_line),
        refs,
        order_rank: rank,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 1,
        source_line: None,
    };
    sv.rehash();
    sv
}

fn two_crate_store() -> (MemoryStore, Snapshot) {
    let mut ctr_a = Container::new("ctr_a", "rust", "file", "crates/a/src/lib.rs", false);
    ctr_a.members = vec!["a::api".into(), "a::helper".into(), "a::broken_in_a".into()];
    ctr_a.rehash();

    let mut ctr_b = Container::new("ctr_b", "rust", "file", "crates/b/src/lib.rs", false);
    ctr_b.members = vec!["b::uses_a".into(), "b::broken".into()];
    ctr_b.rehash();

    let api = make_symbol(
        "a::api",
        "ctr_a",
        "api",
        "pub",
        "pub fn api() -> u32 {\n    helper()\n}",
        BTreeSet::from([DependencyEdge {
            to: "a::helper".into(),
            kind: EdgeKind::Calls,
        }]),
        1,
    );
    let helper = make_symbol(
        "a::helper",
        "ctr_a",
        "helper",
        "private",
        "fn helper() -> u32 {\n    1\n}",
        BTreeSet::new(),
        2,
    );
    let broken_in_a = make_symbol(
        "a::broken_in_a",
        "ctr_a",
        "broken_in_a",
        "private",
        "fn broken_in_a() -> u32 {\n    \"bad\"\n}",
        BTreeSet::new(),
        3,
    );
    let uses_a = make_symbol(
        "b::uses_a",
        "ctr_b",
        "uses_a",
        "pub",
        "pub fn uses_a() -> u32 {\n    a::api()\n}",
        BTreeSet::from([DependencyEdge {
            to: "a::api".into(),
            kind: EdgeKind::Calls,
        }]),
        1,
    );
    let broken_b = make_symbol(
        "b::broken",
        "ctr_b",
        "broken",
        "private",
        "fn broken() -> u32 {\n    \"wrong\"\n}",
        BTreeSet::new(),
        2,
    );

    let snap = Snapshot::from_maps(
        BTreeMap::from([
            (api.symbol_id.clone(), api),
            (helper.symbol_id.clone(), helper),
            (broken_in_a.symbol_id.clone(), broken_in_a),
            (uses_a.symbol_id.clone(), uses_a),
            (broken_b.symbol_id.clone(), broken_b),
        ]),
        BTreeMap::from([
            (ctr_a.container_id.clone(), ctr_a),
            (ctr_b.container_id.clone(), ctr_b),
        ]),
    );
    let mut store = MemoryStore::default();
    let snap_id = store.put_snapshot(snap.clone()).expect("put snapshot");
    let commit = Commit::new(vec![], snap_id, "init", 1, BTreeSet::new());
    let cid = store.put_commit(commit).expect("put commit");
    store.cas_ref("main", None, cid).expect("cas main");
    (store, snap)
}

#[test]
fn preexisting_error_in_untouched_reverse_dependent_is_subtracted_and_warned() {
    let (mut store, snap) = two_crate_store();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let adapter = ScriptedAdapter {
        seen_hints: Arc::clone(&seen),
        validator: Box::new(|s, _to_check, hints| {
            // Simulate line-shift difference between overlay (line 25) and base (line 12):
            // baseline subtraction must still match cleanly without line-number brittleness.
            let line = if hints.baseline_paths.is_some() {
                12
            } else {
                25
            };
            let mut diags = vec![Diagnostic {
                symbol_id: "b::broken".into(),
                line,
                message: format!(
                    "error[E0308]: mismatched types — expected `u32`, found `&str` (rustc, crates/b/src/lib.rs:{line})"
                ),
                suggestion: None,
            }];
            // Breaking `a::api`'s signature causes a NEW diagnostic in `b::uses_a`.
            if s.symbols["a::api"].body.contains("x: u32") {
                diags.push(Diagnostic {
                    symbol_id: "b::uses_a".into(),
                    line: 2,
                    message: "error[E0061]: this function takes 1 argument but 0 arguments were supplied (rustc, crates/b/src/lib.rs:4)".into(),
                    suggestion: None,
                });
            }
            Err(diags)
        }),
    };

    let mut engine = CommitEngine::new(2);
    let tx = engine
        .begin_tx(&mut store, "agent-1", "main")
        .expect("begin");
    let mut edited_helper = snap.symbols["a::helper"].clone();
    // Change private fn signature so direct_packages_only is false.
    edited_helper.body = "fn helper(delta: u32) -> u32 {\n    1 + delta\n}".into();
    let _ = engine
        .stage_write(&store, &adapter, tx, edited_helper, BTreeSet::new())
        .expect("stage");

    let (_commit, warnings) = engine
        .commit_with_meta_and_warnings(&mut store, &adapter, tx, &CommitMeta::default())
        .expect("clean upstream edit must succeed when downstream error is pre-existing");
    assert_eq!(
        warnings.len(),
        1,
        "expected 1 pre-existing warning: {warnings:?}"
    );
    assert_eq!(warnings[0].code, PREEXISTING_BASE_DIAGNOSTIC_CODE);
    assert_eq!(warnings[0].symbol_id, "b::broken");
    assert_eq!(warnings[0].container_path, "crates/b/src/lib.rs");
    assert!(warnings[0].message.contains("E0308"), "{:?}", warnings[0]);

    // Now break `a::api`'s public signature used by `b::uses_a`: commit MUST still fail,
    // reporting ONLY the newly introduced diagnostic in `b::uses_a`.
    let tx2 = engine
        .begin_tx(&mut store, "agent-1", "main")
        .expect("begin 2");
    let mut broken_api = snap.symbols["a::api"].clone();
    broken_api.body = "pub fn api(x: u32) -> u32 {\n    helper(x)\n}".into();
    let _ = engine
        .stage_write(&store, &adapter, tx2, broken_api, BTreeSet::new())
        .expect("stage 2");
    let err = engine
        .commit_with_meta_and_warnings(&mut store, &adapter, tx2, &CommitMeta::default())
        .expect_err("breaking public signature used by reverse dependent must fail");
    let CommitError::ValidationFailed(diags) = err else {
        panic!("expected ValidationFailed, got {err:?}");
    };
    assert_eq!(
        diags.len(),
        1,
        "only newly introduced error must block: {diags:?}"
    );
    assert_eq!(diags[0].symbol_id, "b::uses_a");
    assert!(diags[0].message.contains("E0061"));
}

#[test]
fn preexisting_error_in_touched_file_is_never_subtracted() {
    let (mut store, snap) = two_crate_store();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let adapter = ScriptedAdapter {
        seen_hints: Arc::clone(&seen),
        validator: Box::new(|_s, _to_check, _hints| {
            Err(vec![Diagnostic {
                symbol_id: "a::broken_in_a".into(),
                line: 2,
                message: "error[E0308]: mismatched types (rustc, crates/a/src/lib.rs:9)".into(),
                suggestion: None,
            }])
        }),
    };

    let mut engine = CommitEngine::new(2);
    let tx = engine
        .begin_tx(&mut store, "agent-1", "main")
        .expect("begin");
    let mut edited_helper = snap.symbols["a::helper"].clone();
    edited_helper.body = "fn helper() -> u32 {\n    2\n}".into();
    let _ = engine
        .stage_write(&store, &adapter, tx, edited_helper, BTreeSet::new())
        .expect("stage");
    seen.lock().expect("lock").clear();

    let err = engine
        .commit_with_meta_and_warnings(&mut store, &adapter, tx, &CommitMeta::default())
        .expect_err("pre-existing error in a touched file must NEVER be subtracted");
    assert!(matches!(err, CommitError::ValidationFailed(ref d) if d.len() == 1));
    // Must short-circuit without invoking a second baseline check because the file is touched.
    assert_eq!(seen.lock().expect("lock").len(), 1);
}

#[test]
fn unprojected_file_diagnostics_use_multiset_counting_and_test_hints() {
    let (_store, snap) = two_crate_store();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let adapter = ScriptedAdapter {
        seen_hints: Arc::clone(&seen),
        validator: Box::new(|s, _to_check, hints| {
            let preexisting = Diagnostic {
                symbol_id: "__crate__".into(),
                line: 5,
                message: "error[E0308]: mismatched types — expected `u32`, found `&str` (rustc, crates/b/tests/broken.rs:5)".into(),
                suggestion: None,
            };
            if hints.baseline_paths.is_some() {
                return Err(vec![preexisting]);
            }
            let mut diags = vec![preexisting.clone()];
            // Introducing a SECOND identical error in the same untouched file must still block!
            if s.symbols["a::helper"].body.contains("DUPLICATE_ERR") {
                diags.push(Diagnostic {
                    symbol_id: "__crate__".into(),
                    line: 18,
                    message: "error[E0308]: mismatched types — expected `u32`, found `&str` (rustc, crates/b/tests/broken.rs:18)".into(),
                    suggestion: None,
                });
            }
            Err(diags)
        }),
    };

    // 1. Single pre-existing unprojected diagnostic + #[test] edit -> subtracted, and baseline
    //    hints carry `baseline_paths` + `include_test_targets = true`.
    let mut edited_test = snap.symbols["a::helper"].clone();
    edited_test.body = "#[test]\nfn helper() -> u32 {\n    9\n}".into();
    edited_test.rehash();
    let writes = BTreeMap::from([(edited_test.symbol_id.clone(), edited_test)]);
    let checked = CommitEngine::phase1_check_full(
        &adapter,
        &snap,
        &writes,
        &BTreeSet::new(),
        ContainerOps::none(),
    )
    .expect("single pre-existing unprojected error should subtract cleanly");
    assert_eq!(checked.preexisting_warnings.len(), 1);
    assert_eq!(
        checked.preexisting_warnings[0].container_path,
        "crates/b/tests/broken.rs"
    );
    let hints = seen.lock().expect("lock").clone();
    assert_eq!(hints.len(), 2);
    assert_eq!(
        hints[1].baseline_paths,
        Some(BTreeSet::from(["crates/b/tests/broken.rs".to_string()]))
    );
    assert!(hints[1].include_test_targets);

    // 2. Duplicate identical error on overlay vs count 1 on base -> second error blocks!
    let mut dup_edit = snap.symbols["a::helper"].clone();
    dup_edit.body = "fn helper() -> u32 {\n    // DUPLICATE_ERR\n    9\n}".into();
    dup_edit.rehash();
    let dup_writes = BTreeMap::from([(dup_edit.symbol_id.clone(), dup_edit)]);
    let err = CommitEngine::phase1_check_full(
        &adapter,
        &snap,
        &dup_writes,
        &BTreeSet::new(),
        ContainerOps::none(),
    )
    .expect_err("second identical error must not be swallowed by multiset subtraction");
    let CommitError::ValidationFailed(diags) = err else {
        panic!("expected ValidationFailed, got {err:?}");
    };
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0].line, 18);
}

#[test]
fn adapter_infra_and_unattributed_diagnostics_fail_closed() {
    let (_store, snap) = two_crate_store();
    let mut edited = snap.symbols["a::helper"].clone();
    edited.body = "fn helper(x: u32) -> u32 {\n    x\n}".into();
    edited.rehash();
    let writes = BTreeMap::from([(edited.symbol_id.clone(), edited)]);

    for diag in [
        Diagnostic {
            symbol_id: "__adapter__".into(),
            line: 1,
            message: "cargo check failed to spawn".into(),
            suggestion: None,
        },
        Diagnostic {
            symbol_id: "__crate__".into(),
            line: 1,
            message: "error: duplicate lang item without file span".into(),
            suggestion: None,
        },
    ] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let returned = diag.clone();
        let adapter = ScriptedAdapter {
            seen_hints: Arc::clone(&seen),
            validator: Box::new(move |_s, _to_check, _hints| Err(vec![returned.clone()])),
        };
        let err = CommitEngine::phase1_check_full(
            &adapter,
            &snap,
            &writes,
            &BTreeSet::new(),
            ContainerOps::none(),
        )
        .expect_err("adapter failure and unattributed diagnostics must fail closed");
        assert!(matches!(err, CommitError::ValidationFailed(ref d) if d == &[diag]));
        assert_eq!(
            seen.lock().expect("lock").len(),
            1,
            "fail-closed diagnostics must not run a baseline subtraction pass"
        );
    }
}

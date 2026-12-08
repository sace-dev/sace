use super::engine::inherited_scope_collision;
use super::three_way::merge_rank;
use super::*;
use crate::adapter::LanguageAdapter;
use crate::policy::PolicyContext;
use sace_model::{Container, ContainerId, Contract, SymbolVersion};
use std::collections::BTreeMap;
use std::sync::Arc;

fn sym(id: &str, name: &str, ctr: &str) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "mock".into(),
        kind: "function".into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: ctr.into(),
        parent_id: None,
        visibility: "exported".into(),
        body: format!("fn {name}() {{}}"),
        doc: String::new(),
        contract: Contract::new("mock", "1.0"),
        refs: BTreeSet::new(),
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

fn snap(syms: &[SymbolVersion]) -> Snapshot {
    let map = syms
        .iter()
        .map(|s| (s.symbol_id.clone(), s.clone()))
        .collect();
    Snapshot::from_maps(map, BTreeMap::new())
}

fn parents(snaps: Vec<Snapshot>) -> BTreeMap<CommitId, Arc<Snapshot>> {
    snaps
        .into_iter()
        .enumerate()
        .map(|(i, s)| (format!("c{i}"), Arc::new(s)))
        .collect()
}

fn collisions(diags: &[Diagnostic]) -> Vec<(String, String)> {
    diags
        .iter()
        .filter(|d| d.message.contains("scope collision"))
        .map(|d| (d.symbol_id.clone(), d.message.clone()))
        .collect()
}

/// Issue #78 (a): a pair that collides in every parent (a baseline duplicate in an untouched
/// file) is inherited, not introduced, and no longer blocks the merge.
#[test]
fn baseline_collision_present_in_every_parent_is_tolerated() {
    let (a, b) = (sym("a", "dup", "m1"), sym("b", "dup", "m1"));
    let left = snap(&[a.clone(), b.clone(), sym("x", "x", "m2")]);
    let right = snap(&[a.clone(), b.clone(), sym("y", "y", "m3")]);
    let merged = snap(&[a, b, sym("x", "x", "m2"), sym("y", "y", "m3")]);
    let diags = MergeEngine::core_diagnostics(&merged, &parents(vec![left, right]));
    assert!(diags.is_empty(), "{diags:?}");
}

/// Issue #78 (b): a duplicate only ONE parent has (single-branch import) or that two branches
/// introduce concurrently still fails closed, even next to a tolerated baseline pair, and
/// only the new pair is reported.
#[test]
fn new_duplicates_still_fail_closed_next_to_a_baseline_pair() {
    let (base_a, base_b) = (sym("a", "dup", "m1"), sym("b", "dup", "m1"));
    let (twin_c, twin_d) = (sym("c", "twin", "m2"), sym("d", "twin", "m2"));
    // Branch-only duplicate: `c` + `d` exist only on the left parent.
    let left = snap(&[
        base_a.clone(),
        base_b.clone(),
        twin_c.clone(),
        twin_d.clone(),
    ]);
    let right = snap(&[base_a.clone(), base_b.clone()]);
    let merged = snap(&[
        base_a.clone(),
        base_b.clone(),
        twin_c.clone(),
        twin_d.clone(),
    ]);
    let diags = MergeEngine::core_diagnostics(&merged, &parents(vec![left, right]));
    let got = collisions(&diags);
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(
        got.iter()
            .all(|(sid, msg)| (sid == "c" || sid == "d") && msg.contains("(m2, value, twin)"))
    );

    // Concurrent adds: each branch adds one `twin`.
    let left = snap(&[base_a.clone(), base_b.clone(), twin_c.clone()]);
    let right = snap(&[base_a.clone(), base_b.clone(), twin_d.clone()]);
    let diags = MergeEngine::core_diagnostics(&merged, &parents(vec![left, right]));
    assert_eq!(collisions(&diags).len(), 2, "{diags:?}");

    // A third symbol joining a baseline pair is new for every pair it forms.
    let third_e = sym("e", "dup", "m1");
    let left = snap(&[base_a.clone(), base_b.clone(), third_e.clone()]);
    let right = snap(&[base_a.clone(), base_b.clone()]);
    let merged = snap(&[base_a, base_b, third_e]);
    let diags = MergeEngine::core_diagnostics(&merged, &parents(vec![left, right]));
    let got = collisions(&diags);
    assert_eq!(got.len(), 4, "{got:?}");
    assert!(
        got.iter()
            .all(|(sid, msg)| sid == "e" || msg.contains("`e`"))
    );
}

/// A pair whose key differs in some parent (one side renamed onto the other's name) is new.
#[test]
fn rename_onto_an_existing_name_is_not_inherited() {
    let a = sym("a", "dup", "m1");
    let b_old = sym("b", "other", "m1");
    let b_new = b_old.renamed("dup");
    let left = snap(&[a.clone(), b_new.clone()]);
    let right = snap(&[a.clone(), b_old]);
    let merged = snap(&[a, b_new]);
    let diags = MergeEngine::core_diagnostics(&merged, &parents(vec![left, right]));
    assert_eq!(collisions(&diags).len(), 2, "{diags:?}");
    assert!(!inherited_scope_collision(
        &BTreeMap::new(),
        &"a".to_string(),
        &"b".to_string(),
        &sym("a", "dup", "m1").scope_key()
    ));
}

#[test]
fn inherited_dangling_refs_do_not_hide_new_cross_branch_refs() {
    let mut caller = sym("caller", "caller", "m1");
    caller.refs.insert(DependencyEdge {
        to: "missing".into(),
        kind: EdgeKind::Calls,
    });
    caller.refs.insert(DependencyEdge {
        to: "target".into(),
        kind: EdgeKind::Calls,
    });
    caller.refs.insert(DependencyEdge {
        to: "target".into(),
        kind: EdgeKind::References,
    });
    caller.rehash();
    let target = sym("target", "target", "m1");
    let left = snap(&[caller.clone(), target]);
    let right = snap(&[{
        let mut caller = caller.clone();
        caller.refs.retain(|dep| dep.to != "target");
        caller.rehash();
        caller
    }]);
    let merged = snap(&[caller]);
    let diags = MergeEngine::core_diagnostics(&merged, &parents(vec![left, right]));
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert_eq!(diags[0].message, "cross-branch dangling ref to `target`");
}

#[test]
fn ancestor_tip_with_restored_provenance_cannot_conflict_with_descendant() {
    let (mut store, root) = resolution_repo();
    let exported = branch(
        &mut store,
        &root,
        "export",
        &[
            ("f", "fn f() { exported }"),
            ("g", "fn g() { export only }"),
        ],
    );
    let ancestor = branch(
        &mut store,
        &root,
        &exported,
        &[("f", "fn f() { exported }")],
    );
    let tip = branch(&mut store, &ancestor, "tip", &[("f", "fn f() { updated }")]);
    let peer = branch(&mut store, &ancestor, "peer", &[("g", "fn g() { peer }")]);
    // Only the redundant ancestor carries the restored version in the N-way case.
    let independent = branch(
        &mut store,
        &root,
        "independent",
        &[("g", "fn g() { independent }")],
    );
    let adapter = BodyAdapter::default();

    let expected = store
        .get_snapshot(&store.get_commit(&tip).unwrap().snapshot_id)
        .unwrap();
    let fast_forward =
        MergeEngine::merge_commits(&store, &adapter, &[ancestor.clone(), tip.clone()]).unwrap();
    assert_eq!(fast_forward, MergeOutcome::Merged(expected));

    let maximal =
        MergeEngine::merge_commits(&store, &adapter, &[tip.clone(), independent.clone()]).unwrap();
    assert!(matches!(maximal, MergeOutcome::Merged(_)), "{maximal:?}");
    let with_ancestor = MergeEngine::merge_commits(
        &store,
        &adapter,
        &[ancestor.clone(), tip.clone(), independent],
    )
    .unwrap();
    assert_eq!(with_ancestor, maximal);

    // A maximal peer still carrying the restored version forks `f`'s provenance, but `f` is
    // unchanged on it against the merge base (`ancestor`): merged by value, only `tip`'s
    // edit is taken (issue #280: one-sided edits never conflict).
    let with_peer = MergeEngine::merge_commits(&store, &adapter, &[tip.clone(), peer]).unwrap();
    let MergeOutcome::Merged(merged) = &with_peer else {
        panic!("{with_peer:?}")
    };
    assert_eq!(merged.symbols["f"].body, "fn f() { updated }");
    assert_eq!(merged.symbols["g"].body, "fn g() { peer }");

    // A peer that ALSO rewrote the same line of `f` is a genuine conflict.
    let rival = branch(&mut store, &ancestor, "rival", &[("f", "fn f() { rival }")]);
    let with_rival = MergeEngine::merge_commits(&store, &adapter, &[tip, rival]).unwrap();
    let MergeOutcome::Conflicts(conflicts) = &with_rival else {
        panic!("{with_rival:?}")
    };
    assert_eq!(symbol_conflicts(conflicts), vec!["f".to_string()]);
}

// ─── Issue #57: manual conflict resolutions ──────────────────────────────────────────

use crate::adapter::{CompatClass, SoundnessMode};
use crate::store::MemoryStore;
use sace_model::{DependencyEdge, EdgeKind, ProjectedContainer};
use std::sync::Mutex;

/// Body-derived mock adapter: `call:<id>` tokens are `Calls` edges, the contract surface is
/// the body's first line, a body containing `TYPE_ERROR` fails `validate_scoped`, and
/// `impacted` is the live direct callers. Records every scoped check set it validates.
#[derive(Debug, Default)]
pub(super) struct BodyAdapter {
    pub(super) checked: Mutex<Vec<BTreeSet<SymbolId>>>,
}

impl LanguageAdapter for BodyAdapter {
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
        snapshot
            .live_symbols()
            .filter(|(_, sv)| sv.resolved_deps().contains(target))
            .map(|(sid, _)| sid.clone())
            .collect()
    }
    fn validate_scoped(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.checked.lock().unwrap().push(to_check.clone());
        let diags: Vec<Diagnostic> = to_check
            .iter()
            .filter_map(|sid| snapshot.symbols.get(sid))
            .filter(|sv| sv.alive && sv.body.contains("TYPE_ERROR"))
            .map(|sv| Diagnostic {
                symbol_id: sv.symbol_id.clone(),
                line: 1,
                message: "type error".into(),
                suggestion: None,
            })
            .collect();
        if diags.is_empty() { Ok(()) } else { Err(diags) }
    }
    fn project_container(
        &self,
        _: &Snapshot,
        _: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("unused".into())
    }
    fn analyze_symbol(
        &self,
        _: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        let refs = symbol
            .body
            .split_whitespace()
            .filter_map(|tok| tok.strip_prefix("call:"))
            .map(|to| DependencyEdge {
                to: to.into(),
                kind: EdgeKind::Calls,
            })
            .collect();
        let surface = symbol.body.lines().next().unwrap_or_default();
        Ok((refs, Contract::new("mock", surface)))
    }
}

/// Root `main` with container `m1` holding `f`, `g` and `h`; `h` calls `f`.
pub(super) fn resolution_repo() -> (MemoryStore, CommitId) {
    let mut h = sym("h", "h", "m1");
    h.body = "fn h() { call:f }".into();
    h.refs.insert(DependencyEdge {
        to: "f".into(),
        kind: EdgeKind::Calls,
    });
    h.rehash();
    let syms = [sym("f", "f", "m1"), sym("g", "g", "m1"), h];
    let mut ctr = Container::new("m1", "mock", "module", "m1.mock", false);
    ctr.members = syms.iter().map(|s| s.symbol_id.clone()).collect();
    ctr.rehash();
    let root = Snapshot::from_maps(
        syms.iter()
            .map(|s| (s.symbol_id.clone(), s.clone()))
            .collect(),
        BTreeMap::from([("m1".to_string(), ctr)]),
    );
    MemoryStore::init_with_root(root, "main")
}

/// A branch commit on `parent` replacing the bodies of `edits` (`(symbol_id, body)`), every
/// edit stamped with the provenance `tag` (distinct per branch, so edits are concurrent).
pub(super) fn branch(
    store: &mut MemoryStore,
    parent: &CommitId,
    tag: &str,
    edits: &[(&str, &str)],
) -> CommitId {
    let base = store.get_commit(parent).unwrap();
    let mut snap = store.get_snapshot(&base.snapshot_id).unwrap();
    for (sid, body) in edits {
        let sv = snap.symbols.get_mut(*sid).unwrap();
        sv.body = (*body).into();
        sv.last_commit = tag.into();
        sv.body_commit = tag.into();
        sv.meta_commit = tag.into();
        sv.rehash();
    }
    snap.compute_id();
    let snap_id = store.put_snapshot(snap).unwrap();
    let written = edits.iter().map(|(s, _)| (*s).to_string()).collect();
    let commit = Commit::new(vec![parent.clone()], snap_id, tag, base.seq + 1, written);
    store.put_commit(commit).unwrap()
}

fn resolve(pairs: &[(&str, &str)]) -> BTreeMap<SymbolId, MergeResolution> {
    pairs
        .iter()
        .map(|(s, b)| ((*s).to_string(), MergeResolution::from(*b)))
        .collect()
}

fn symbol_conflicts(conflicts: &[MergeConflict]) -> Vec<SymbolId> {
    conflicts
        .iter()
        .filter_map(|c| match c {
            MergeConflict::SymbolConflict { symbol_id, .. } => Some(symbol_id.clone()),
            MergeConflict::SemanticConflict(_)
            | MergeConflict::PreviouslyUndoneMerge { .. }
            | MergeConflict::PolicyDenied(_) => None,
        })
        .collect()
}

pub(super) fn semantic_diags(conflicts: &[MergeConflict]) -> Vec<Diagnostic> {
    conflicts
        .iter()
        .filter_map(|c| match c {
            MergeConflict::SemanticConflict(d) => Some(d.clone()),
            MergeConflict::SymbolConflict { .. }
            | MergeConflict::PreviouslyUndoneMerge { .. }
            | MergeConflict::PolicyDenied(_) => None,
        })
        .flatten()
        .collect()
}

#[test]
fn resolving_a_symbol_conflict_produces_a_valid_n_parent_merge() {
    let (mut store, root) = resolution_repo();
    let a = branch(&mut store, &root, "ba", &[("f", "fn f() { a }")]);
    let b = branch(&mut store, &root, "bb", &[("f", "fn f() { b }")]);
    let c = branch(&mut store, &root, "bc", &[("g", "fn g() { c }")]);
    let adapter = BodyAdapter::default();

    // Without a resolution `f` is a genuine conflict.
    let MergeOutcome::Conflicts(cs) =
        MergeEngine::merge_commits(&store, &adapter, &[a.clone(), b.clone(), c.clone()]).unwrap()
    else {
        panic!("expected a conflict");
    };
    assert_eq!(symbol_conflicts(&cs), vec!["f".to_string()]);

    let resolved_body = "fn f(x: u32) { call:g }";
    let res = resolve(&[("f", resolved_body)]);
    let merge = MergeEngine::merge_into_ref_with_resolutions(
        &mut store,
        &adapter,
        &[a.clone(), b.clone(), c.clone()],
        "main",
        "merger",
        &res,
        &PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    let parents: BTreeSet<CommitId> = merge.parents.iter().cloned().collect();
    assert_eq!(parents, BTreeSet::from([root, a, b, c]));
    assert_eq!(store.get_ref("main").unwrap(), merge.commit_id);

    let (_, head) = store.head_snapshot("main").unwrap();
    let f = &head.symbols["f"];
    assert_eq!(f.body, resolved_body);
    assert!(f.alive);
    // refs + contract re-extracted from the resolved body.
    assert!(f.resolved_deps().contains("g"));
    assert_eq!(f.contract.surface, resolved_body);
    // Provenance stamped with the merge commit: the resolution dominates both branches.
    assert_eq!(f.last_commit, merge.commit_id);
    assert_eq!(f.body_commit, merge.commit_id);
    assert_eq!(f.meta_commit, merge.commit_id);
    assert_eq!(head.symbols["g"].body, "fn g() { c }");

    // The resolved symbol AND its caller `h` (face changed) were adapter-validated.
    let checked = adapter.checked.lock().unwrap();
    let last = checked.last().unwrap();
    assert!(last.contains("f") && last.contains("h"), "{last:?}");
}

#[test]
fn merge_preserves_inherited_symbols_with_split_provenance() {
    let (mut store, root) = resolution_repo();
    let base_commit = store.get_commit(&root).unwrap();
    let mut base = store.get_snapshot(&base_commit.snapshot_id).unwrap();
    let h = base.symbols.get_mut("h").unwrap();
    h.body = "fn h() { call:f } // previously edited".into();
    h.last_commit.clone_from(&root);
    h.body_commit.clone_from(&root);
    h.rehash();
    base.compute_id();
    let inherited = base.symbols["h"].clone();
    let base = Commit::new(
        vec![root.clone()],
        store.put_snapshot(base).unwrap(),
        "fixture",
        base_commit.seq + 1,
        BTreeSet::from(["h".into()]),
    );
    let base = store.put_commit(base).unwrap();
    let left = branch(&mut store, &base, "left", &[("f", "fn f() { left }")]);
    let right = branch(&mut store, &base, "right", &[("g", "fn g() { right }")]);
    store.cas_ref("main", Some(&root), left).unwrap();

    let merge = MergeEngine::merge_into_ref(
        &mut store,
        &BodyAdapter::default(),
        &[right],
        "main",
        "merger",
        &PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    assert_eq!(merge.written_symbols, BTreeSet::from(["g".into()]));
    let (_, merged) = store.head_snapshot("main").unwrap();
    assert_eq!(merged.symbols["h"], inherited);
}

#[test]
fn merge_preview_keeps_untouched_imported_layout_out_of_validation() {
    let (mut store, root) = layout_repo();
    let base = dag_commit(&mut store, &[&root], "import", |snapshot| {
        let mut imported = Container::new("imported", "mock", "module", "imported.mock", true);
        let mut class = sym("class", "Class", "imported");
        class.order_rank = 1;
        class.rehash();
        let mut method = sym("method", "Class.method", "imported");
        method.parent_id = Some(class.symbol_id.clone());
        method.order_rank = 100;
        method.rehash();
        let mut trailing = sym("trailing", "trailing", "imported");
        trailing.order_rank = 2;
        trailing.rehash();

        imported.members = vec!["class".into(), "method".into(), "trailing".into()];
        imported.rehash();
        snapshot
            .containers
            .insert(imported.container_id.clone(), imported);
        for symbol in [class, method, trailing] {
            snapshot.symbols.insert(symbol.symbol_id.clone(), symbol);
        }
        vec!["class".into(), "method".into(), "trailing".into()]
    });
    let imported = store
        .get_snapshot(&store.get_commit(&base).unwrap().snapshot_id)
        .unwrap()
        .containers["imported"]
        .clone();
    let left = branch(&mut store, &base, "left", &[("a", "fn a() { left }")]);
    let right = branch(&mut store, &base, "right", &[("b", "fn b() { right }")]);

    for commits in [[left.clone(), right.clone()], [right, left]] {
        let adapter = BodyAdapter::default();
        let outcome = merged(MergeEngine::merge_commits(&store, &adapter, &commits).unwrap());
        assert_eq!(outcome.containers["imported"], imported);
        assert_eq!(outcome.symbols["a"].body, "fn a() { left }");
        assert_eq!(outcome.symbols["b"].body, "fn b() { right }");
        assert_eq!(
            *adapter.checked.lock().unwrap(),
            [BTreeSet::from(["a".into(), "b".into()])]
        );
    }
}

#[test]
fn merge_preview_rebuilds_imported_layout_with_duplicate_members() {
    let (mut store, root) = layout_repo();
    let base = dag_commit(&mut store, &[&root], "import", |snapshot| {
        let mut imported = Container::new("imported", "mock", "module", "imported.mock", true);
        imported.members = vec!["first".into(), "first".into()];
        imported.rehash();
        snapshot
            .containers
            .insert(imported.container_id.clone(), imported);
        for id in ["first", "second"] {
            snapshot.symbols.insert(id.into(), sym(id, id, "imported"));
        }
        vec!["first".into(), "second".into()]
    });
    let left = branch(&mut store, &base, "left", &[("a", "fn a() { left }")]);
    let right = branch(&mut store, &base, "right", &[("b", "fn b() { right }")]);

    let adapter = BodyAdapter::default();
    let outcome = merged(MergeEngine::merge_commits(&store, &adapter, &[left, right]).unwrap());
    assert_eq!(outcome.containers["imported"].members, ["first", "second"]);
    assert_eq!(
        *adapter.checked.lock().unwrap(),
        [BTreeSet::from([
            "a".into(),
            "b".into(),
            "first".into(),
            "second".into(),
        ])]
    );
}

#[test]
fn resolutions_keep_the_merge_order_independent() {
    let (mut store, root) = resolution_repo();
    let a = branch(&mut store, &root, "ba", &[("f", "fn f() { a }")]);
    let b = branch(&mut store, &root, "bb", &[("f", "fn f() { b }")]);
    let c = branch(&mut store, &root, "bc", &[("g", "fn g() { c }")]);
    let adapter = BodyAdapter::default();
    let res = resolve(&[("f", "fn f() { resolved }")]);

    let fwd = MergeEngine::merge_commits_with_resolutions(
        &store,
        &adapter,
        &[a.clone(), b.clone(), c.clone()],
        &res,
    )
    .unwrap();
    let rev = MergeEngine::merge_commits_with_resolutions(
        &store,
        &adapter,
        &[c.clone(), b.clone(), a.clone(), b],
        &res,
    )
    .unwrap();
    assert!(matches!(fwd, MergeOutcome::Merged(_)), "{fwd:?}");
    assert_eq!(fwd, rev);
}

#[test]
fn partial_resolutions_still_report_the_remaining_conflict() {
    let (mut store, root) = resolution_repo();
    let a = branch(
        &mut store,
        &root,
        "ba",
        &[("f", "fn f() { a }"), ("g", "fn g() { a }")],
    );
    let b = branch(
        &mut store,
        &root,
        "bb",
        &[("f", "fn f() { b }"), ("g", "fn g() { b }")],
    );
    let adapter = BodyAdapter::default();
    let head_before = store.get_ref("main").unwrap();

    let res = resolve(&[("f", "fn f() { resolved }")]);
    let out = MergeEngine::merge_into_ref_with_resolutions(
        &mut store,
        &adapter,
        &[a, b],
        "main",
        "merger",
        &res,
        &PolicyContext::TrustedImport,
    )
    .unwrap();
    let conflicts = out.unwrap_err();
    assert_eq!(symbol_conflicts(&conflicts), vec!["g".to_string()]);
    assert!(semantic_diags(&conflicts).is_empty(), "{conflicts:?}");
    assert_eq!(store.get_ref("main").unwrap(), head_before);
}

#[test]
fn extraneous_resolutions_fail_closed() {
    let (mut store, root) = resolution_repo();
    let a = branch(&mut store, &root, "ba", &[("f", "fn f() { a }")]);
    let b = branch(&mut store, &root, "bb", &[("g", "fn g() { b }")]);
    let adapter = BodyAdapter::default();
    let head_before = store.get_ref("main").unwrap();

    // `f` merges cleanly (only one branch edited it) and `nope` does not exist.
    for res in [
        resolve(&[("f", "fn f() { sneaky }")]),
        resolve(&[("nope", "fn nope() {}")]),
    ] {
        let MergeOutcome::Conflicts(cs) = MergeEngine::merge_commits_with_resolutions(
            &store,
            &adapter,
            &[a.clone(), b.clone()],
            &res,
        )
        .unwrap() else {
            panic!("an unused resolution must fail closed");
        };
        let diags = semantic_diags(&cs);
        let named: Vec<&SymbolId> = res.keys().collect();
        assert_eq!(diags.len(), 1, "{diags:?}");
        assert_eq!(&&diags[0].symbol_id, &named[0]);
        assert!(diags[0].message.contains("matches no symbol conflict"));

        let out = MergeEngine::merge_into_ref_with_resolutions(
            &mut store,
            &adapter,
            &[a.clone(), b.clone()],
            "main",
            "merger",
            &res,
            &PolicyContext::TrustedImport,
        )
        .unwrap();
        assert!(out.is_err());
        assert_eq!(store.get_ref("main").unwrap(), head_before);
    }

    // A real conflict resolved next to an extraneous entry still fails closed.
    let c = branch(&mut store, &root, "bc", &[("f", "fn f() { c }")]);
    let res = resolve(&[("f", "fn f() { ok }"), ("g", "fn g() { sneaky }")]);
    let MergeOutcome::Conflicts(cs) =
        MergeEngine::merge_commits_with_resolutions(&store, &adapter, &[a, b, c], &res).unwrap()
    else {
        panic!("an unused resolution must fail closed");
    };
    assert!(symbol_conflicts(&cs).is_empty(), "{cs:?}");
    let diags = semantic_diags(&cs);
    assert_eq!(diags.len(), 1, "{diags:?}");
    assert_eq!(diags[0].symbol_id, "g");
}

#[test]
fn invalid_resolutions_fail_closed_without_moving_the_target() {
    let (mut store, root) = resolution_repo();
    let a = branch(&mut store, &root, "ba", &[("f", "fn f() { a }")]);
    let b = branch(&mut store, &root, "bb", &[("f", "fn f() { b }")]);
    let adapter = BodyAdapter::default();
    let head_before = store.get_ref("main").unwrap();

    // Adapter type error in the resolved body, then a dangling ref the core checks catch.
    for (body, needle) in [
        ("fn f() { TYPE_ERROR }", "type error"),
        ("fn f() { call:missing }", "dangling ref"),
    ] {
        let res = resolve(&[("f", body)]);
        let conflicts = MergeEngine::merge_into_ref_with_resolutions(
            &mut store,
            &adapter,
            &[a.clone(), b.clone()],
            "main",
            "merger",
            &res,
            &PolicyContext::TrustedImport,
        )
        .unwrap()
        .unwrap_err();
        let diags = semantic_diags(&conflicts);
        assert!(
            diags
                .iter()
                .any(|d| d.symbol_id == "f" && d.message.contains(needle)),
            "{conflicts:?}"
        );
        assert!(symbol_conflicts(&conflicts).is_empty());
        assert_eq!(store.get_ref("main").unwrap(), head_before);
    }
}

// ─── Issue #26: merge DAG hardening ──────────────────────────────────────────────────

/// A commit on `parents` (first parent's snapshot) with real provenance: `edit` returns the
/// written symbols, which are stamped with the new commit's id (as the engine does).
pub(super) fn dag_commit(
    store: &mut MemoryStore,
    parents: &[&CommitId],
    tag: &str,
    edit: impl FnOnce(&mut Snapshot) -> Vec<SymbolId>,
) -> CommitId {
    let seq = parents
        .iter()
        .map(|p| store.get_commit(p).unwrap().seq)
        .max()
        .unwrap()
        + 1;
    let mut snap = store
        .get_snapshot(&store.get_commit(parents[0]).unwrap().snapshot_id)
        .unwrap();
    let written = edit(&mut snap);
    snap.compute_id();
    let provisional = Commit::new(
        parents.iter().map(|p| (*p).clone()).collect(),
        snap.snapshot_id.clone(),
        tag,
        seq,
        written.iter().cloned().collect(),
    );
    for sid in &written {
        let sv = snap.symbols.get_mut(sid).unwrap();
        sv.last_commit.clone_from(&provisional.commit_id);
        sv.body_commit.clone_from(&provisional.commit_id);
        sv.meta_commit.clone_from(&provisional.commit_id);
        sv.rehash();
    }
    snap.compute_id();
    let snapshot_id = store.put_snapshot(snap).unwrap();
    store
        .put_commit(Commit {
            snapshot_id,
            ..provisional
        })
        .unwrap()
}

fn set_body(sid: &'static str, body: &'static str) -> impl FnOnce(&mut Snapshot) -> Vec<SymbolId> {
    move |snap| {
        let sv = snap.symbols.get_mut(sid).unwrap();
        sv.body = body.into();
        sv.rehash();
        vec![sid.into()]
    }
}

/// Several body edits in one commit (a revert that also touches another symbol, so its
/// snapshot never collides with an older snapshot whose ids ignore provenance).
fn set_bodies(
    edits: &'static [(&'static str, &'static str)],
) -> impl FnOnce(&mut Snapshot) -> Vec<SymbolId> {
    move |snap| {
        for (sid, body) in edits {
            let sv = snap.symbols.get_mut(*sid).unwrap();
            sv.body = (*body).into();
            sv.rehash();
        }
        edits.iter().map(|(sid, _)| (*sid).to_string()).collect()
    }
}

fn set_imports(imports: &'static [&'static str]) -> impl FnOnce(&mut Snapshot) -> Vec<SymbolId> {
    move |snap| {
        let ctr = snap.containers.get_mut("m1").unwrap();
        ctr.external_imports = imports.iter().map(|s| (*s).to_string()).collect();
        ctr.rehash();
        Vec::new()
    }
}

fn advance(store: &mut MemoryStore, to: &CommitId) {
    let head = store.get_ref("main").unwrap();
    store.cas_ref("main", Some(&head), to.clone()).unwrap();
}

#[test]
fn merge_commit_parent_zero_is_always_the_target_head() {
    let adapter = BodyAdapter::default();
    for round in 0..6 {
        let (mut store, root) = resolution_repo();
        let tag = format!("main{round}");
        let head = dag_commit(&mut store, &[&root], &tag, set_body("f", "fn f() { main }"));
        advance(&mut store, &head);
        let side = dag_commit(
            &mut store,
            &[&root],
            "side",
            set_body("g", "fn g() { side }"),
        );
        let merge = MergeEngine::merge_into_ref(
            &mut store,
            &adapter,
            std::slice::from_ref(&side),
            "main",
            "m",
            &PolicyContext::TrustedImport,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            merge.parents,
            vec![head.clone(), side.clone()],
            "round {round}"
        );
        // The merged snapshot does not depend on the parent order (commutativity).
        let pure = MergeEngine::merge_commits(&store, &adapter, &[side, head]).unwrap();
        let MergeOutcome::Merged(pure) = pure else {
            panic!("{pure:?}")
        };
        assert_eq!(pure.symbols["f"].body, "fn f() { main }");
        assert_eq!(pure.symbols["g"].body, "fn g() { side }");
    }
}

#[test]
fn criss_cross_bases_that_disagree_on_a_container_are_reported() {
    let adapter = BodyAdapter::default();
    let (mut store, root) = resolution_repo();
    let c_a = dag_commit(&mut store, &[&root], "a", set_imports(&["use a;"]));
    let c_b = dag_commit(&mut store, &[&root], "b", set_body("g", "fn g() { b }"));
    // X keeps A's import, Y resolves the criss-cross by dropping it.
    let c_x = dag_commit(&mut store, &[&c_a, &c_b], "x", |snap| {
        let sv = snap.symbols.get_mut("g").unwrap();
        sv.body = "fn g() { b }".into();
        sv.rehash();
        snap.containers.get_mut("m1").unwrap().external_imports = vec!["use a;".into()];
        snap.containers.get_mut("m1").unwrap().rehash();
        vec!["g".into()]
    });
    let c_y = dag_commit(
        &mut store,
        &[&c_b, &c_a],
        "y",
        set_body("f", "fn f() { y }"),
    );
    let outcome =
        MergeEngine::merge_commits(&store, &adapter, &[c_x.clone(), c_y.clone()]).unwrap();
    let diags = semantic_diags(match &outcome {
        MergeOutcome::Conflicts(c) => c,
        MergeOutcome::Merged(_) => panic!("criss-cross base disagreement merged silently"),
    });
    assert!(
        diags
            .iter()
            .any(|d| d.symbol_id == "m1" && d.message.contains("AllBasesAgree")),
        "{diags:?}"
    );
    // Commutative: the reversed order reports the same conflict.
    assert_eq!(
        MergeEngine::merge_commits(&store, &adapter, &[c_y, c_x]).unwrap(),
        outcome
    );

    // When every base yields the same container, the criss-cross merges.
    let right_agree = dag_commit(&mut store, &[&c_b, &c_a], "y2", |snap| {
        let sv = snap.symbols.get_mut("f").unwrap();
        sv.body = "fn f() { y2 }".into();
        sv.rehash();
        snap.containers.get_mut("m1").unwrap().external_imports = vec!["use a;".into()];
        snap.containers.get_mut("m1").unwrap().rehash();
        vec!["f".into()]
    });
    let left_agree = dag_commit(
        &mut store,
        &[&c_a, &c_b],
        "x2",
        set_body("h", "fn h() { call:f } // x2"),
    );
    let merged = MergeEngine::merge_commits(&store, &adapter, &[left_agree, right_agree]).unwrap();
    let MergeOutcome::Merged(merged) = merged else {
        panic!("{merged:?}")
    };
    assert_eq!(
        merged.containers["m1"].external_imports,
        vec!["use a;".to_string()]
    );
}

#[test]
fn remerging_a_reverted_branch_reports_previously_undone_merge() {
    let adapter = BodyAdapter::default();
    let (mut store, root) = resolution_repo();
    let f1 = dag_commit(
        &mut store,
        &[&root],
        "feature",
        set_body("g", "fn g() { feature }"),
    );
    let m1 = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&f1),
        "main",
        "m",
        &PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    assert_eq!(m1.parents[0], root);
    // `main` undoes the merged change; the feature branch keeps going.
    let revert = dag_commit(
        &mut store,
        &[&m1.commit_id],
        "revert",
        set_bodies(&[("g", "fn g() {}"), ("h", "fn h() { call:f } // reverted")]),
    );
    advance(&mut store, &revert);
    let f2 = dag_commit(
        &mut store,
        &[&f1],
        "feature2",
        set_body("f", "fn f() { more }"),
    );

    let conflicts = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&f2),
        "main",
        "m",
        &PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap_err();
    assert_eq!(
        conflicts,
        vec![MergeConflict::PreviouslyUndoneMerge {
            symbol_id: "g".into(),
            merged_commit: f1.clone(),
            undoing_commit: revert.clone(),
        }]
    );
    assert_eq!(
        store.get_ref("main").unwrap(),
        revert,
        "a conflict never moves the ref"
    );

    // A resolution re-applies the undone body explicitly.
    let merge = MergeEngine::merge_into_ref_with_resolutions(
        &mut store,
        &adapter,
        &[f2],
        "main",
        "m",
        &resolve(&[("g", "fn g() { feature }")]),
        &PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    assert_eq!(merge.parents[0], revert);
    let (_, head) = store.head_snapshot("main").unwrap();
    assert_eq!(head.symbols["g"].body, "fn g() { feature }");
    assert_eq!(head.symbols["g"].body_commit, merge.commit_id);
    assert_eq!(head.symbols["f"].body, "fn f() { more }");
}

/// Issue #257: reverting a MULTI-commit branch (`b1 -> b2` both edit `g`, merged, then `g`
/// reverted to its pre-merge body) is an undone merge. The branch's last body commit `b2`
/// has `b1`'s body as its own first parent, so only the pre-merge TARGET version (the merge
/// commit's `parents[0]`) recognises the revert.
#[test]
fn remerging_a_reverted_multi_commit_branch_reports_previously_undone_merge() {
    let adapter = BodyAdapter::default();
    let (mut store, root) = resolution_repo();
    let b1 = dag_commit(&mut store, &[&root], "b1", set_body("g", "fn g() { b1 }"));
    let b2 = dag_commit(&mut store, &[&b1], "b2", set_body("g", "fn g() { b2 }"));
    let m1 = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&b2),
        "main",
        "m",
        &PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    let revert = dag_commit(
        &mut store,
        &[&m1.commit_id],
        "revert",
        set_bodies(&[("g", "fn g() {}"), ("h", "fn h() { call:f } // reverted")]),
    );
    advance(&mut store, &revert);
    let b3 = dag_commit(&mut store, &[&b2], "b3", set_body("f", "fn f() { more }"));

    let conflicts = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&b3),
        "main",
        "m",
        &PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap_err();
    assert_eq!(
        conflicts,
        vec![MergeConflict::PreviouslyUndoneMerge {
            symbol_id: "g".into(),
            merged_commit: b2.clone(),
            undoing_commit: revert.clone(),
        }]
    );
    assert_eq!(store.get_ref("main").unwrap(), revert);

    let merge = MergeEngine::merge_into_ref_with_resolutions(
        &mut store,
        &adapter,
        &[b3],
        "main",
        "m",
        &resolve(&[("g", "fn g() { b2 }")]),
        &PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    let (_, head) = store.head_snapshot("main").unwrap();
    assert_eq!(merge.parents[0], revert);
    assert_eq!(head.symbols["g"].body, "fn g() { b2 }");
    assert_eq!(head.symbols["f"].body, "fn f() { more }");
}

/// Issue #257: a resolution for a merged symbol the target DELETED re-creates it from the
/// branch version (container membership included) instead of failing unresolvably.
#[test]
fn a_resolution_resurrects_a_merged_symbol_the_target_deleted() {
    let adapter = BodyAdapter::default();
    let (mut store, root) = resolution_repo();
    let feat = dag_commit(&mut store, &[&root], "feat", |snap| {
        let mut n = sym("n", "n", "m1");
        n.body = "fn n() { new }".into();
        n.order_rank = 9;
        n.rehash();
        snap.symbols.insert("n".into(), n);
        let ctr = snap.containers.get_mut("m1").unwrap();
        ctr.members.push("n".into());
        ctr.rehash();
        vec!["n".into()]
    });
    let m1 = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&feat),
        "main",
        "m",
        &PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    let delete = dag_commit(&mut store, &[&m1.commit_id], "delete", |snap| {
        let n = snap.symbols.get_mut("n").unwrap();
        n.alive = false;
        n.rehash();
        let h = snap.symbols.get_mut("h").unwrap();
        h.body = "fn h() { call:f } // deleted n".into();
        h.rehash();
        let ctr = snap.containers.get_mut("m1").unwrap();
        ctr.members.retain(|m| m != "n");
        ctr.rehash();
        vec!["n".into(), "h".into()]
    });
    advance(&mut store, &delete);
    let feat2 = dag_commit(
        &mut store,
        &[&feat],
        "feat2",
        set_body("f", "fn f() { more }"),
    );

    let conflicts = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&feat2),
        "main",
        "m",
        &PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap_err();
    assert_eq!(
        conflicts,
        vec![MergeConflict::PreviouslyUndoneMerge {
            symbol_id: "n".into(),
            merged_commit: feat.clone(),
            undoing_commit: delete.clone(),
        }]
    );

    let merge = MergeEngine::merge_into_ref_with_resolutions(
        &mut store,
        &adapter,
        &[feat2],
        "main",
        "m",
        &resolve(&[("n", "fn n() { back }")]),
        &PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    let (_, head) = store.head_snapshot("main").unwrap();
    assert_eq!(merge.parents[0], delete);
    assert!(head.symbols["n"].alive);
    assert_eq!(head.symbols["n"].body, "fn n() { back }");
    assert_eq!(head.symbols["n"].body_commit, merge.commit_id);
    assert!(head.containers["m1"].members.contains(&"n".to_string()));
    assert_eq!(head.symbols["f"].body, "fn f() { more }");
}

/// Issue #212: the mandatory policy context of a ref-advancing merge denies a clean merge
/// touching a protected / denied path for a scoped caller, and a resolution with forbidden
/// content for anyone; the ref never moves. An admin (or in-scope caller) merges cleanly.
#[test]
fn merge_into_ref_enforces_the_callers_policy_context() {
    use sace_model::{CallerPolicyScope, ForbidPatternRule, RepoPolicy};
    let adapter = BodyAdapter::default();
    let protected = RepoPolicy {
        protected_paths: vec!["m1.mock".into()],
        ..RepoPolicy::default()
    };
    let scoped = CallerPolicyScope {
        agent_id: "scoped".into(),
        ..CallerPolicyScope::default()
    };
    let admin = CallerPolicyScope::unrestricted_admin();

    let (mut store, root) = resolution_repo();
    let b = branch(&mut store, &root, "bb", &[("g", "fn g() { b }")]);
    let denied = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&b),
        "main",
        "scoped",
        &PolicyContext::caller(&protected, &scoped),
    )
    .unwrap()
    .unwrap_err();
    assert!(
        matches!(denied.as_slice(), [MergeConflict::PolicyDenied(v)] if v.code == "protected_path"),
        "{denied:?}"
    );
    assert_eq!(
        store.get_ref("main").unwrap(),
        root,
        "a denial never moves the ref"
    );

    let deny_scope = CallerPolicyScope {
        deny_paths: vec!["*.mock".into()],
        ..scoped.clone()
    };
    let denied = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&b),
        "main",
        "scoped",
        &PolicyContext::caller(&RepoPolicy::default(), &deny_scope),
    )
    .unwrap()
    .unwrap_err();
    assert!(
        matches!(denied.as_slice(), [MergeConflict::PolicyDenied(v)] if v.code == "path_denied"),
        "{denied:?}"
    );

    // Forbidden content in a caller-supplied resolution is denied even for an admin.
    let forbid = RepoPolicy {
        forbid_patterns: vec![ForbidPatternRule {
            id: "no-secret".into(),
            paths: vec!["**".into()],
            exclude: Vec::new(),
            patterns: vec!["SECRET".into()],
        }],
        ..RepoPolicy::default()
    };
    let x = branch(&mut store, &root, "bx", &[("f", "fn f() { x }")]);
    let y = branch(&mut store, &root, "by", &[("f", "fn f() { y }")]);
    let denied = MergeEngine::merge_into_ref_with_resolutions(
        &mut store,
        &adapter,
        &[x.clone(), y.clone()],
        "main",
        "admin",
        &resolve(&[("f", "fn f() { SECRET }")]),
        &PolicyContext::caller(&forbid, &admin),
    )
    .unwrap()
    .unwrap_err();
    assert!(
        matches!(denied.as_slice(), [MergeConflict::PolicyDenied(v)] if v.code == "forbidden_pattern"),
        "{denied:?}"
    );
    assert_eq!(store.get_ref("main").unwrap(), root);

    // The admin merges the protected change; a clean resolution lands too.
    MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&b),
        "main",
        "admin",
        &PolicyContext::caller(&protected, &admin),
    )
    .unwrap()
    .unwrap();
    let merged = MergeEngine::merge_into_ref_with_resolutions(
        &mut store,
        &adapter,
        &[x, y],
        "main",
        "admin",
        &resolve(&[("f", "fn f() { xy }")]),
        &PolicyContext::caller(&forbid, &scoped),
    )
    .unwrap()
    .unwrap();
    let (_, head) = store.head_snapshot("main").unwrap();
    assert_eq!(head.symbols["f"].body, "fn f() { xy }");
    assert_eq!(store.get_ref("main").unwrap(), merged.commit_id);
}

#[test]
fn a_revert_of_the_targets_own_change_is_not_an_undone_merge() {
    let adapter = BodyAdapter::default();
    let (mut store, root) = resolution_repo();
    let own = dag_commit(&mut store, &[&root], "own", set_body("g", "fn g() { own }"));
    advance(&mut store, &own);
    let feature = dag_commit(
        &mut store,
        &[&own],
        "feature",
        set_body("f", "fn f() { feat }"),
    );
    let undo = dag_commit(
        &mut store,
        &[&own],
        "undo",
        set_bodies(&[("g", "fn g() {}"), ("h", "fn h() { call:f } // undo")]),
    );
    advance(&mut store, &undo);
    let merge = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        &[feature],
        "main",
        "m",
        &PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    let (_, head) = store.head_snapshot("main").unwrap();
    assert_eq!(merge.parents[0], undo);
    assert_eq!(head.symbols["g"].body, "fn g() {}");
    assert_eq!(head.symbols["f"].body, "fn f() { feat }");
}

#[test]
fn first_parent_fast_forward_classification() {
    let (mut store, root) = resolution_repo();
    let a = dag_commit(&mut store, &[&root], "a", set_body("f", "fn f() { a }"));
    let side = dag_commit(&mut store, &[&root], "side", set_body("g", "fn g() { s }"));
    // `side` merged `a` in through its SECOND parent.
    let side_merge = dag_commit(
        &mut store,
        &[&side, &a],
        "sm",
        set_body("h", "fn h() { call:f } //"),
    );
    let a2 = dag_commit(&mut store, &[&a], "a2", set_body("f", "fn f() { a2 }"));
    let classify = |t: &str, c: &str| classify_fast_forward(&store, t, c);
    assert_eq!(classify(&a, &root), FastForward::UpToDate);
    assert_eq!(classify(&a, &a), FastForward::UpToDate);
    assert_eq!(classify(&a, &a2), FastForward::FirstParent);
    assert_eq!(classify(&a, &side_merge), FastForward::NotFirstParent);
    assert_eq!(classify(&a2, &side_merge), FastForward::Diverged);
}

/// Issue #26 benchmark: a merge over 1,000 commits of history stays correct; the
/// `seq`-bounded walks only visit commits above the merge base.
#[test]
fn thousand_commit_history_merge() {
    let adapter = BodyAdapter::default();
    let (mut store, root) = resolution_repo();
    let mut tip = root;
    for i in 0..1_000u32 {
        let sid = if i % 2 == 0 { "f" } else { "g" };
        let body: &'static str = if i % 4 < 2 {
            "fn x() { even }"
        } else {
            "fn x() { odd }"
        };
        tip = dag_commit(&mut store, &[&tip], &format!("c{i}"), set_body(sid, body));
    }
    advance(&mut store, &tip);
    let left = dag_commit(
        &mut store,
        &[&tip],
        "left",
        set_body("f", "fn f() { left }"),
    );
    let right = dag_commit(
        &mut store,
        &[&tip],
        "right",
        set_body("g", "fn g() { right }"),
    );
    advance(&mut store, &left);
    let merge = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&right),
        "main",
        "m",
        &PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    assert_eq!(merge.parents, vec![left.clone(), right]);
    assert_eq!(merge.seq, 1_002);
    let (_, head) = store.head_snapshot("main").unwrap();
    assert_eq!(head.symbols["f"].body, "fn f() { left }");
    assert_eq!(head.symbols["g"].body, "fn g() { right }");

    let mut graph = CommitGraph::new(&store);
    let bases = graph
        .merge_bases(&BTreeSet::from([left, merge.commit_id]))
        .unwrap();
    assert_eq!(bases.len(), 1);
    assert!(graph.loaded() < 10, "walked {} commits", graph.loaded());
}

// ─── Issue #280: layout vs content, intra-body merge, delete & container resolutions ──

/// Root `main` with container `m1` holding `a`, `b`, `c`, `d` at ranks `0..4` (no calls).
fn layout_repo() -> (MemoryStore, CommitId) {
    let syms: Vec<SymbolVersion> = ["a", "b", "c", "d"]
        .iter()
        .zip(0u64..)
        .map(|(id, rank)| {
            let mut sv = sym(id, id, "m1");
            sv.order_rank = rank;
            sv.rehash();
            sv
        })
        .collect();
    let mut ctr = Container::new("m1", "mock", "module", "m1.mock", true);
    ctr.members = syms.iter().map(|s| s.symbol_id.clone()).collect();
    ctr.external_imports = vec!["use base::one;".into(), "use base::two;".into()];
    ctr.rehash();
    let root = Snapshot::from_maps(
        syms.iter()
            .map(|s| (s.symbol_id.clone(), s.clone()))
            .collect(),
        BTreeMap::from([("m1".to_string(), ctr)]),
    );
    MemoryStore::init_with_root(root, "main")
}

/// Insert `new_id` right before `anchor` in `m1`, re-ranking every follower by `+ 1` (as a
/// Git re-import or a placed create does). Every re-ranked symbol is WRITTEN, and
/// [`dag_commit`] stamps body / meta / last provenance on it: the legacy rank-as-body
/// stamping that produced issue #280's false conflicts.
fn insert_before(
    new_id: &'static str,
    anchor: &'static str,
) -> impl FnOnce(&mut Snapshot) -> Vec<SymbolId> {
    move |snap| {
        let at = snap.symbols[anchor].order_rank;
        let mut written = vec![new_id.to_string()];
        for sv in snap.symbols.values_mut() {
            if sv.alive && sv.container_id == "m1" && sv.order_rank >= at {
                sv.order_rank += 1;
                sv.rehash();
                written.push(sv.symbol_id.clone());
            }
        }
        let mut sv = sym(new_id, new_id, "m1");
        sv.order_rank = at;
        sv.rehash();
        snap.symbols.insert(new_id.into(), sv);
        snap.containers
            .get_mut("m1")
            .unwrap()
            .members
            .push(new_id.into());
        written
    }
}

fn top_level_order(snap: &Snapshot, ctr: &str) -> Vec<String> {
    let mut v: Vec<(u64, &SymbolId)> = snap
        .live_symbols()
        .filter(|(_, sv)| sv.container_id == ctr && sv.parent_id.is_none())
        .map(|(sid, sv)| (sv.order_rank, sid))
        .collect();
    v.sort();
    v.into_iter().map(|(_, s)| s.clone()).collect()
}

fn merged(outcome: MergeOutcome) -> Snapshot {
    match outcome {
        MergeOutcome::Merged(s) => s,
        MergeOutcome::Conflicts(c) => panic!("unexpected conflicts: {c:?}"),
    }
}

/// Failing before #280: both branches insert above untouched `c` / `d`; every shifted rank
/// was a (legacy-stamped) body change on both sides, so `c` and `d` conflicted although no
/// body changed. Now: zero conflicts, untouched bodies kept, both inserts in place, and the
/// result is commutative.
#[test]
fn concurrent_inserts_above_untouched_symbols_never_conflict() {
    let adapter = BodyAdapter::default();
    let (mut store, root) = layout_repo();
    let left = dag_commit(&mut store, &[&root], "left", insert_before("x", "a"));
    let right = dag_commit(&mut store, &[&root], "right", insert_before("a0", "c"));
    let out = merged(
        MergeEngine::merge_commits(&store, &adapter, &[left.clone(), right.clone()]).unwrap(),
    );
    assert_eq!(top_level_order(&out, "m1"), ["x", "a", "b", "a0", "c", "d"]);
    for sid in ["a", "b", "c", "d"] {
        assert_eq!(out.symbols[sid].body, format!("fn {sid}() {{}}"), "{sid}");
    }
    let members: Vec<&str> = out.containers["m1"]
        .members
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(members, ["x", "a", "b", "a0", "c", "d"]);
    assert_eq!(
        MergeEngine::merge_commits(&store, &adapter, &[right.clone(), left.clone()]).unwrap(),
        MergeOutcome::Merged(out)
    );
    // The ref-moving merge lands too, and stamps every synthesized version.
    advance(&mut store, &left);
    let commit = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&right),
        "main",
        "m",
        &PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    let (_, head) = store.head_snapshot("main").unwrap();
    assert_eq!(
        top_level_order(&head, "m1"),
        ["x", "a", "b", "a0", "c", "d"]
    );
    // `a0` tied `b`'s merged rank and would project before it: bumped by `+ 1`, a new
    // version of the merge itself.
    assert_eq!(
        head.symbols["a0"].order_rank,
        head.symbols["b"].order_rank + 1
    );
    assert_eq!(head.symbols["a0"].last_commit, commit.commit_id);
}

/// One branch edits `c`'s body, the other only shifts its rank (legacy stamping forks the
/// body lineage): the edit wins, with the merged layout. Deleting `b` on one side while the
/// other only shifted it deletes it. Delete vs. modify is still a conflict.
#[test]
fn one_sided_content_changes_win_over_layout_shifts() {
    let adapter = BodyAdapter::default();
    let (mut store, root) = layout_repo();
    let edit = dag_commit(&mut store, &[&root], "edit", |snap| {
        let sv = snap.symbols.get_mut("c").unwrap();
        sv.body = "fn c() { edited }".into();
        sv.rehash();
        let b = snap.symbols.get_mut("b").unwrap();
        *b = b.deleted();
        vec!["c".into(), "b".into()]
    });
    let shift = dag_commit(&mut store, &[&root], "shift", insert_before("x", "b"));
    let out = merged(MergeEngine::merge_commits(&store, &adapter, &[edit, shift.clone()]).unwrap());
    assert_eq!(out.symbols["c"].body, "fn c() { edited }");
    assert!(
        !out.symbols["b"].alive,
        "delete vs. rank-only shift deletes"
    );
    assert_eq!(top_level_order(&out, "m1"), ["a", "x", "c", "d"]);

    // Delete vs. a real body edit stays a conflict.
    let modify = dag_commit(
        &mut store,
        &[&root],
        "modify",
        set_body("b", "fn b() { kept }"),
    );
    let gone = dag_commit(&mut store, &[&root], "gone", |snap| {
        let b = snap.symbols.get_mut("b").unwrap();
        *b = b.deleted();
        vec!["b".into()]
    });
    let outcome = MergeEngine::merge_commits(&store, &adapter, &[modify, gone]).unwrap();
    let MergeOutcome::Conflicts(c) = &outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(symbol_conflicts(c), vec!["b".to_string()]);
}

/// Both branches genuinely edit the same body on different lines: `diff3` line-merges it,
/// re-extracts its refs, and stays commutative; edits to the same line still conflict.
#[test]
fn non_overlapping_body_edits_line_merge_and_overlapping_ones_conflict() {
    let adapter = BodyAdapter::default();
    let (mut store, root) = resolution_repo();
    let base = dag_commit(
        &mut store,
        &[&root],
        "base",
        set_body("g", "fn g() {\n    one();\n    two();\n    three();\n}"),
    );
    let left = dag_commit(
        &mut store,
        &[&base],
        "left",
        set_body(
            "g",
            "fn g() {\n    zero();\n    one();\n    two();\n    three();\n}",
        ),
    );
    let right = dag_commit(
        &mut store,
        &[&base],
        "right",
        set_body(
            "g",
            "fn g() {\n    one();\n    two();\n    three();\n    call:f\n}",
        ),
    );
    let out = merged(
        MergeEngine::merge_commits(&store, &adapter, &[left.clone(), right.clone()]).unwrap(),
    );
    assert_eq!(
        out.symbols["g"].body,
        "fn g() {\n    zero();\n    one();\n    two();\n    three();\n    call:f\n}"
    );
    assert!(
        out.symbols["g"].resolved_deps().contains("f"),
        "refs re-extracted from the merged body"
    );
    assert_eq!(
        MergeEngine::merge_commits(&store, &adapter, &[right.clone(), left.clone()]).unwrap(),
        MergeOutcome::Merged(out)
    );
    // The ref-moving merge stamps the merged body as the merge's own.
    advance(&mut store, &left);
    let commit = MergeEngine::merge_into_ref(
        &mut store,
        &adapter,
        std::slice::from_ref(&right),
        "main",
        "m",
        &PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    let (_, head) = store.head_snapshot("main").unwrap();
    assert_eq!(head.symbols["g"].body_commit, commit.commit_id);

    let clash = dag_commit(
        &mut store,
        &[&base],
        "clash",
        set_body(
            "g",
            "fn g() {\n    ZERO();\n    one();\n    two();\n    three();\n}",
        ),
    );
    let outcome = MergeEngine::merge_commits(&store, &adapter, &[left, clash]).unwrap();
    let MergeOutcome::Conflicts(c) = &outcome else {
        panic!("{outcome:?}")
    };
    assert_eq!(symbol_conflicts(c), vec!["g".to_string()]);
}

/// Two reduced parent shells that differ only in blank-line spacing merge cleanly to the
/// canonical (shortest) one, in either order.
#[test]
fn blank_line_edits_are_content_and_conflict() {
    let adapter = BodyAdapter::default();
    let cases: [(&'static str, &'static str, &'static str); 3] = [
        // Markdown: one side keeps two paragraphs apart, the other joins them (the old rule
        // took the version with the fewest lines and silently joined them).
        ("para1\n\n\npara2\n", "para1\n\npara2\n", "para1\npara2\n"),
        // A multi-line string literal: each side widens its blank line differently (the old
        // rule kept both insertions and silently rewrote the literal).
        (
            "fn g() {\n    let s = \"x\n\ny\";\n}",
            "fn g() {\n    let s = \"x\n\n\ny\";\n}",
            "fn g() {\n    let s = \"x\n\n\n\ny\";\n}",
        ),
        // The pre-#296 reduced parent shell: no longer canonicalised either.
        (
            "impl G {\n    fn a() {}\n\n    fn b() {}\n}",
            "impl G {\n\n}",
            "impl G {\n}",
        ),
    ];
    for (base_body, left_body, right_body) in cases {
        let (mut store, root) = resolution_repo();
        let base = dag_commit(&mut store, &[&root], "base", set_body("g", base_body));
        let left = dag_commit(&mut store, &[&base], "left", set_body("g", left_body));
        let right = dag_commit(&mut store, &[&base], "right", set_body("g", right_body));
        for tips in [[left.clone(), right.clone()], [right, left]] {
            let outcome = MergeEngine::merge_commits(&store, &adapter, &tips).unwrap();
            assert!(
                matches!(outcome, MergeOutcome::Conflicts(_)),
                "{base_body:?}: {outcome:?}"
            );
        }
    }
}

/// Issue #296: methods added under one parent on two branches (the adapter keeps the
/// parent's text unchanged, see `sace_host::cut_children`) merge cleanly with no layout rule
/// in the engine: both members land, the parent body is untouched, in either order.
#[test]
fn member_additions_under_one_parent_on_both_sides_merge_cleanly() {
    let adapter = BodyAdapter::default();
    let (mut store, root) = resolution_repo();
    let shell = "impl G {\n    const X: u32 = 1;\n\n    \n}";
    let base = dag_commit(&mut store, &[&root], "base", |snap| {
        let mut written = set_body("g", shell)(snap);
        written.extend(add_member("ga", "g", 1 << 52)(snap));
        written
    });
    let left = dag_commit(
        &mut store,
        &[&base],
        "left",
        add_member("gb", "g", (1 << 52) | 1),
    );
    let right = dag_commit(&mut store, &[&base], "right", |snap| {
        let mut written = add_member("gc", "g", (1 << 52) | 1)(snap);
        written.extend(add_member("gd", "g", (1 << 52) | 2)(snap));
        written
    });
    let out = merged(
        MergeEngine::merge_commits(&store, &adapter, &[left.clone(), right.clone()]).unwrap(),
    );
    assert_eq!(out.symbols["g"].body, shell);
    for member in ["ga", "gb", "gc", "gd"] {
        let sv = &out.symbols[member];
        assert!(sv.alive, "{member}");
        assert_eq!(sv.parent_id.as_deref(), Some("g"), "{member}");
    }
    assert_eq!(
        MergeEngine::merge_commits(&store, &adapter, &[right, left]).unwrap(),
        MergeOutcome::Merged(out)
    );
}

/// A member `new_id` of `parent` in container `m1` at `rank`.
fn add_member(
    new_id: &'static str,
    parent: &'static str,
    rank: u64,
) -> impl FnOnce(&mut Snapshot) -> Vec<SymbolId> {
    move |snap| {
        let mut sv = sym(new_id, new_id, "m1");
        sv.parent_id = Some(parent.into());
        sv.order_rank = rank;
        sv.rehash();
        snap.symbols.insert(new_id.into(), sv);
        snap.containers
            .get_mut("m1")
            .unwrap()
            .members
            .push(new_id.into());
        vec![new_id.into()]
    }
}

/// A delete-vs-modify conflict resolves by DELETION (no forced resurrection); deleting a
/// symbol a live caller still uses fails closed; the deletion is policy-checked.
#[test]
fn deletion_resolutions_are_validated_and_policy_checked() {
    use sace_model::{CallerPolicyScope, RepoPolicy};
    let adapter = BodyAdapter::default();
    let (mut store, root) = resolution_repo();
    let modify = branch(&mut store, &root, "bm", &[("g", "fn g() { modified }")]);
    let gone = dag_commit(&mut store, &[&root], "gone", |snap| {
        let g = snap.symbols.get_mut("g").unwrap();
        *g = g.deleted();
        vec!["g".into()]
    });
    let delete = BTreeMap::from([("g".to_string(), MergeResolution::Delete)]);
    let out = merged(
        MergeEngine::merge_commits_with_resolutions(
            &store,
            &adapter,
            &[modify.clone(), gone.clone()],
            &delete,
        )
        .unwrap(),
    );
    assert!(!out.symbols["g"].alive);
    assert!(!out.containers["m1"].members.contains(&"g".to_string()));

    // `h` calls `f`: deleting `f` leaves a dangling ref and fails closed.
    let fa = branch(&mut store, &root, "fa", &[("f", "fn f() { a }")]);
    let fgone = dag_commit(&mut store, &[&root], "fgone", |snap| {
        let f = snap.symbols.get_mut("f").unwrap();
        *f = f.deleted();
        vec!["f".into()]
    });
    let outcome = MergeEngine::merge_commits_with_resolutions(
        &store,
        &adapter,
        &[fa, fgone],
        &BTreeMap::from([("f".to_string(), MergeResolution::Delete)]),
    )
    .unwrap();
    let MergeOutcome::Conflicts(c) = &outcome else {
        panic!("{outcome:?}")
    };
    assert!(
        semantic_diags(c)
            .iter()
            .any(|d| d.symbol_id == "h" && d.message.contains("dangling")),
        "{c:?}"
    );

    // The deletion lands on the target only if the caller's policy allows it.
    advance(&mut store, &modify);
    let protected = RepoPolicy {
        protected_paths: vec!["m1.mock".into()],
        ..RepoPolicy::default()
    };
    let scoped = CallerPolicyScope {
        agent_id: "scoped".into(),
        ..CallerPolicyScope::default()
    };
    let denied = MergeEngine::merge_into_ref_with_resolutions(
        &mut store,
        &adapter,
        std::slice::from_ref(&gone),
        "main",
        "scoped",
        &delete,
        &PolicyContext::caller(&protected, &scoped),
    )
    .unwrap()
    .unwrap_err();
    assert!(
        matches!(denied.as_slice(), [MergeConflict::PolicyDenied(_)]),
        "{denied:?}"
    );
    assert_eq!(store.get_ref("main").unwrap(), modify);
    let commit = MergeEngine::merge_into_ref_with_resolutions(
        &mut store,
        &adapter,
        std::slice::from_ref(&gone),
        "main",
        "admin",
        &delete,
        &PolicyContext::TrustedImport,
    )
    .unwrap()
    .unwrap();
    let (_, head) = store.head_snapshot("main").unwrap();
    assert!(!head.symbols["g"].alive);
    assert_eq!(head.symbols["g"].meta_commit, commit.commit_id);
}

/// Failing before #280: editing the SAME import line differently on both sides kept both
/// versions (duplicate, uncompilable imports). Now it is a container conflict that names
/// `external_imports` (and reports no orphaned members), resolvable with a container
/// resolution; independent import edits and `dep_order` additions merge cleanly.
#[test]
fn container_imports_and_dep_order_merge_three_way() {
    let adapter = BodyAdapter::default();
    let (mut store, root) = layout_repo();
    let set = |imports: &'static [&'static str]| {
        move |snap: &mut Snapshot| -> Vec<SymbolId> {
            let ctr = snap.containers.get_mut("m1").unwrap();
            ctr.external_imports = imports.iter().map(|s| (*s).to_string()).collect();
            ctr.rehash();
            Vec::new()
        }
    };
    let left = dag_commit(
        &mut store,
        &[&root],
        "l",
        set(&["use base::{one, x};", "use base::two;"]),
    );
    let right = dag_commit(
        &mut store,
        &[&root],
        "r",
        set(&["use base::{one, y};", "use base::two;"]),
    );
    let outcome =
        MergeEngine::merge_commits(&store, &adapter, &[left.clone(), right.clone()]).unwrap();
    let MergeOutcome::Conflicts(c) = &outcome else {
        panic!("duplicate imports merged silently: {outcome:?}")
    };
    let diags = semantic_diags(c);
    assert!(
        diags
            .iter()
            .any(|d| d.symbol_id == "m1" && d.message.contains("external_imports")),
        "{diags:?}"
    );
    assert!(
        diags.iter().all(|d| !d.message.contains("deleted")),
        "no false orphaned-symbol diagnostics: {diags:?}"
    );
    let fixed = vec![
        "use base::{one, x, y};".to_string(),
        "use base::two;".into(),
    ];
    let resolution = BTreeMap::from([(
        "m1".to_string(),
        MergeResolution::Container {
            external_imports: Some(fixed.clone()),
            dep_order: None,
        },
    )]);
    let out = merged(
        MergeEngine::merge_commits_with_resolutions(
            &store,
            &adapter,
            &[left.clone(), right.clone()],
            &resolution,
        )
        .unwrap(),
    );
    assert_eq!(out.containers["m1"].external_imports, fixed);

    // Edits of DIFFERENT import lines plus a concurrent dependency entry merge cleanly.
    let one = dag_commit(&mut store, &[&root], "one", |snap| {
        let ctr = snap.containers.get_mut("m1").unwrap();
        ctr.external_imports = vec!["use base::{one, x};".into(), "use base::two;".into()];
        ctr.dep_order.push(DepOrderEntry {
            container_id: "dep_a".into(),
            side_effect_only: false,
        });
        ctr.rehash();
        Vec::new()
    });
    let two = dag_commit(&mut store, &[&root], "two", |snap| {
        let ctr = snap.containers.get_mut("m1").unwrap();
        ctr.external_imports = vec!["use base::one;".into(), "use base::{two, z};".into()];
        ctr.dep_order.push(DepOrderEntry {
            container_id: "dep_b".into(),
            side_effect_only: true,
        });
        ctr.rehash();
        Vec::new()
    });
    let out =
        merged(MergeEngine::merge_commits(&store, &adapter, &[one.clone(), two.clone()]).unwrap());
    assert_eq!(
        out.containers["m1"].external_imports,
        vec![
            "use base::{one, x};".to_string(),
            "use base::{two, z};".into()
        ]
    );
    let deps: Vec<&str> = out.containers["m1"]
        .dep_order
        .iter()
        .map(|e| e.container_id.as_str())
        .collect();
    assert_eq!(deps, ["dep_a", "dep_b"]);
    assert_eq!(
        MergeEngine::merge_commits(&store, &adapter, &[two.clone(), one.clone()]).unwrap(),
        MergeOutcome::Merged(out)
    );

    // A container resolution for a container that does not conflict fails closed.
    let outcome =
        MergeEngine::merge_commits_with_resolutions(&store, &adapter, &[one, two], &resolution)
            .unwrap();
    let MergeOutcome::Conflicts(c) = &outcome else {
        panic!("{outcome:?}")
    };
    assert!(
        semantic_diags(c)
            .iter()
            .any(|d| d.symbol_id == "m1" && d.message.contains("matches no container conflict")),
        "{c:?}"
    );
}

/// Same-name members of DIFFERENT parents in one container (two `impl` blocks each with a
/// `new`) are separate scopes; the same name twice under one parent still collides.
#[test]
fn scope_collisions_are_per_parent() {
    let child = |id: &str, parent: &str| {
        let mut sv = sym(id, "new", "m1");
        sv.parent_id = Some(parent.into());
        sv.rehash();
        sv
    };
    let (p1, p2) = (sym("p1", "P1", "m1"), sym("p2", "P2", "m1"));
    let (a, b) = (child("a", "p1"), child("b", "p2"));
    let left = snap(&[p1.clone(), p2.clone(), a.clone()]);
    let right = snap(&[p1.clone(), p2.clone(), b.clone()]);
    let merged = snap(&[p1.clone(), p2.clone(), a.clone(), b]);
    let diags = MergeEngine::core_diagnostics(&merged, &parents(vec![left.clone(), right.clone()]));
    assert!(collisions(&diags).is_empty(), "{diags:?}");
    let twin = child("c", "p1");
    let merged = snap(&[p1, p2, a, twin]);
    let diags = MergeEngine::core_diagnostics(&merged, &parents(vec![left, right]));
    assert_eq!(collisions(&diags).len(), 2, "{diags:?}");
}

#[test]
fn layout_rank_merge_is_three_way_and_never_hash_based() {
    assert_eq!(merge_rank(Some(5), [5, 5].into_iter()), 5);
    assert_eq!(merge_rank(Some(5), [5, 9].into_iter()), 9);
    assert_eq!(merge_rank(Some(5), [2, 5].into_iter()), 2);
    assert_eq!(merge_rank(Some(5), [7, 6].into_iter()), 7);
    assert_eq!(merge_rank(Some(5), [6, 7].into_iter()), 7);
    assert_eq!(merge_rank(None, [3, 1].into_iter()), 3);
}

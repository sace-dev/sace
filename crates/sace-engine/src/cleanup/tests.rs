use super::{
    check_cleanup_ratchet, check_cleanup_tampering, evaluate_cleanup_gate_counts,
    evaluate_cleanup_gates,
};
use crate::policy::PolicyContext;
use sace_model::{
    CallerPolicyScope, CleanupGate, Container, Contract, ForbidTermRule, RepoPolicy, Snapshot,
    SymbolVersion, TermScope,
};
use std::collections::{BTreeMap, BTreeSet};

fn gate() -> CleanupGate {
    CleanupGate {
        id: "legacy".into(),
        forbid: vec!["legacy".into()],
        case_insensitive: true,
        scopes: TermScope::all(),
        paths: vec!["**".into()],
        exclude: Vec::new(),
        auto_retire: true,
    }
}

fn fixture_container(path: &str, import: &str) -> Container {
    let mut container = Container::new(path, "sample", "file", path, false);
    if !import.is_empty() {
        container.external_imports.push(import.into());
        container.rehash();
    }
    container
}

fn fixture_symbol(path: &str, id: &str, name: &str, body: &str) -> SymbolVersion {
    let mut symbol = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "sample".into(),
        kind: "symbol".into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: path.into(),
        parent_id: None,
        visibility: "public".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("sample", ""),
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
    symbol.rehash();
    symbol
}

fn snapshot(containers: Vec<Container>, symbols: Vec<SymbolVersion>) -> Snapshot {
    Snapshot::from_maps(
        symbols
            .into_iter()
            .map(|symbol| (symbol.symbol_id.clone(), symbol))
            .collect(),
        containers
            .into_iter()
            .map(|container| (container.container_id.clone(), container))
            .collect(),
    )
}

#[test]
fn report_counts_all_scopes_beyond_the_record_limit_and_filters_more_than_paths() {
    let path = "src/LEGACY/file";
    let outside = "other/legacy";
    let excluded = "src/excluded/legacy";
    let control = "./sace.toml";
    let dead = fixture_symbol(path, "dead-legacy", "legacy", "legacy").deleted();
    let snapshot = snapshot(
        vec![
            fixture_container(path, "current\nLEGACY"),
            fixture_container(outside, "legacy"),
            fixture_container(excluded, "legacy"),
            fixture_container(control, "legacy"),
        ],
        vec![
            fixture_symbol(path, "id-legacy", "legacy-name", "current\nlegacy LEGACY"),
            dead,
        ],
    );
    let mut limited = gate();
    limited.paths = vec!["src/**".into()];
    limited.exclude = vec!["src/excluded/**".into()];
    let all = evaluate_cleanup_gates(&snapshot, &[limited.clone()], None, usize::MAX);
    let item = &all.cleanups[0];
    assert_eq!(item.remaining, 6);
    assert_eq!(
        item.by_directory,
        BTreeMap::from([("src/LEGACY".into(), 6)])
    );
    assert_eq!(item.container_count, 1);
    assert_eq!(
        item.violations
            .iter()
            .filter(|hit| hit.scope == TermScope::Paths)
            .count(),
        1
    );
    assert_eq!(
        item.violations
            .iter()
            .filter(|hit| hit.scope == TermScope::Symbols)
            .count(),
        2
    );
    assert_eq!(
        item.violations
            .iter()
            .filter(|hit| hit.scope == TermScope::Contents)
            .count(),
        3
    );
    assert!(
        item.violations
            .iter()
            .filter(|hit| hit.scope == TermScope::Contents)
            .all(|hit| hit.line == Some(2))
    );
    assert_eq!(
        evaluate_cleanup_gate_counts(&snapshot, &limited),
        BTreeMap::from([(path.into(), 6)])
    );

    let report = evaluate_cleanup_gates(&snapshot, &[limited.clone()], Some("legacy"), 2);
    assert_eq!(report.total_remaining, 6);
    assert_eq!(report.cleanups[0].violations, item.violations[..2]);
    assert!(report.cleanups[0].truncated);
    assert!(!report.cleanups[0].complete);
    assert!(
        evaluate_cleanup_gates(&snapshot, &[limited.clone()], Some("other"), 0)
            .cleanups
            .is_empty()
    );

    let case_sensitive = CleanupGate {
        case_insensitive: false,
        scopes: vec![TermScope::Contents],
        ..limited
    };
    assert_eq!(
        evaluate_cleanup_gates(&snapshot, &[case_sensitive], None, 0).total_remaining,
        1
    );
    assert_eq!(
        evaluate_cleanup_gates(&snapshot, &[gate()], None, 0).total_remaining,
        10
    );
}

#[test]
fn zero_counts_and_control_file_are_safe_for_retirement() {
    let config = "./sace.toml";
    let snapshot = snapshot(
        vec![fixture_container(config, "legacy")],
        vec![fixture_symbol(config, "legacy", "legacy", "legacy")],
    );
    let manual = CleanupGate {
        id: "manual".into(),
        auto_retire: false,
        ..gate()
    };
    let report = evaluate_cleanup_gates(&snapshot, &[manual, gate()], None, 0);
    assert_eq!(report.total_remaining, 0);
    assert_eq!(report.ready_to_retire, ["legacy"]);
    assert!(
        report
            .cleanups
            .iter()
            .all(|item| item.complete && !item.truncated)
    );
}

#[test]
fn ratchet_blocks_container_and_symbol_increases_and_allows_decreases() {
    let path = "src/file";
    let fixture = |import, first, second| {
        snapshot(
            vec![fixture_container(path, import)],
            vec![
                fixture_symbol(path, "a", "a", first),
                fixture_symbol(path, "b", "b", second),
            ],
        )
    };
    let before = fixture("", "legacy legacy", "");
    let gates = [gate()];
    let more_imports = fixture("legacy", "legacy legacy", "");
    let error = check_cleanup_ratchet(&before, &more_imports, &gates).expect("import increase");
    assert_eq!(error.code, "cleanup_ratchet");
    assert_eq!(error.symbol_id, None);
    let shifted = fixture("", "", "legacy");
    let error = check_cleanup_ratchet(&before, &shifted, &gates).expect("symbol increase");
    assert_eq!(error.symbol_id.as_deref(), Some("b"));
    let fewer = fixture("", "legacy", "");
    assert!(check_cleanup_ratchet(&before, &fewer, &gates).is_none());
}

#[test]
fn ratchet_counts_overlapping_occurrences_and_case_equivalent_rules_once() {
    let path = "src/item";
    let before = snapshot(vec![fixture_container(path, "ÄÄ")], Vec::new());
    let after = snapshot(vec![fixture_container(path, "ÄÄÄ")], Vec::new());
    let gates = [CleanupGate {
        forbid: vec!["ää".into(), "ÄÄ".into()],
        ..gate()
    }];
    assert_eq!(
        evaluate_cleanup_gates(&after, &gates, None, 0).total_remaining,
        2
    );
    assert!(check_cleanup_ratchet(&before, &after, &gates).is_some());
}

#[test]
fn multiline_cleanup_counts_boundary_and_in_symbol_matches_once_each() {
    let path = "rules.toml";
    let term = "old = 1\n[next]";
    let mut left = fixture_symbol(path, "z", "first", "old = 1");
    left.order_rank = 1;
    left.rehash();
    let mut right = fixture_symbol(path, "a", "next", "[next]");
    right.order_rank = 2;
    right.rehash();
    let container = fixture_container(path, "");
    let split = snapshot(vec![container.clone()], vec![left, right]);
    let only_one = snapshot(
        vec![container],
        vec![fixture_symbol(path, "other", "standalone", term)],
    );
    let gates = [CleanupGate {
        forbid: vec![term.into()],
        scopes: vec![TermScope::Contents],
        ..gate()
    }];
    for view in [&split, &only_one] {
        let report = evaluate_cleanup_gates(view, &gates, None, 10);
        assert_eq!(report.total_remaining, 1);
        assert!(report.ready_to_retire.is_empty());
        assert_eq!(
            check_cleanup_tampering(&gates, &[], view, false, &BTreeSet::new()).len(),
            1,
        );
    }

    let policy = RepoPolicy {
        forbid_terms: vec![ForbidTermRule {
            id: "permanent".into(),
            terms: vec![term.into()],
            scopes: vec![TermScope::Contents],
            case_insensitive: false,
            paths: vec!["**".into()],
            exclude: Vec::new(),
        }],
        ..RepoPolicy::default()
    };
    let caller = CallerPolicyScope::unrestricted_admin();
    let context = PolicyContext::caller(&policy, &caller);
    assert!(context.check_change(&Snapshot::default(), &split).is_err());
    assert!(context.check_change(&split, &split).is_ok());
}

#[test]
fn cleanup_tampering_requires_both_admin_and_explicit_cancellation_until_zero() {
    let path = "src/LEGACY";
    let dirty = snapshot(vec![fixture_container(path, "legacy old")], Vec::new());
    let clean = Snapshot::default();
    let base = CleanupGate {
        forbid: vec!["legacy".into(), "old".into()],
        ..gate()
    };
    let old = [base.clone()];
    let cancel = BTreeSet::from([base.id.clone()]);
    for (admin, ids, allowed) in [
        (false, BTreeSet::new(), false),
        (false, cancel.clone(), false),
        (true, BTreeSet::new(), false),
        (true, BTreeSet::from(["wrong-id".into()]), false),
        (true, cancel, true),
    ] {
        let errors = check_cleanup_tampering(&old, &[], &dirty, admin, &ids);
        assert_eq!(errors.is_empty(), allowed);
        if let Some(error) = errors.first() {
            assert_eq!(error.rule_id, "legacy");
            assert_eq!(error.code, "cleanup_tampering");
            assert!(error.reason.contains("3 occurrences"));
        }
    }
    assert!(check_cleanup_tampering(&old, &[], &clean, false, &BTreeSet::new()).is_empty());

    for weakened in [
        CleanupGate {
            forbid: vec!["old".into()],
            ..base.clone()
        },
        CleanupGate {
            scopes: vec![TermScope::Paths],
            ..base.clone()
        },
        CleanupGate {
            paths: vec!["other/**".into()],
            ..base.clone()
        },
        CleanupGate {
            exclude: vec!["src/**".into()],
            ..base.clone()
        },
        CleanupGate {
            case_insensitive: false,
            ..base.clone()
        },
    ] {
        assert_eq!(
            check_cleanup_tampering(&old, &[weakened], &dirty, false, &BTreeSet::new()).len(),
            1
        );
    }
    let strengthened = CleanupGate {
        forbid: vec!["OLD".into(), "legacy".into(), "more".into()],
        ..base
    };
    assert!(
        check_cleanup_tampering(&old, &[strengthened], &dirty, false, &BTreeSet::new()).is_empty()
    );
}

#[test]
fn permanent_terms_block_changed_paths_symbols_and_imports_through_policy_context() {
    let rule = ForbidTermRule {
        id: "permanent".into(),
        terms: vec!["legacy".into()],
        scopes: TermScope::all(),
        case_insensitive: true,
        paths: vec!["**".into()],
        exclude: Vec::new(),
    };
    let policy = RepoPolicy {
        forbid_terms: vec![rule],
        ..RepoPolicy::default()
    };
    let caller = CallerPolicyScope::unrestricted_admin();
    let context = PolicyContext::caller(&policy, &caller);
    let before = Snapshot::default();
    let path = "src/item";
    for (after, symbol_id) in [
        (
            snapshot(vec![fixture_container("src/legacy", "")], Vec::new()),
            None,
        ),
        (
            snapshot(vec![fixture_container(path, "legacy")], Vec::new()),
            None,
        ),
        (
            snapshot(
                vec![fixture_container(path, "")],
                vec![fixture_symbol(path, "id", "legacy", "")],
            ),
            Some("id"),
        ),
        (
            snapshot(
                vec![fixture_container(path, "")],
                vec![fixture_symbol(path, "id", "name", "legacy")],
            ),
            Some("id"),
        ),
    ] {
        let error = context
            .check_change(&before, &after)
            .expect_err("permanent terms apply to admins");
        assert_eq!(error.code, "forbidden_term");
        assert_eq!(error.symbol_id.as_deref(), symbol_id);
    }
    let config = snapshot(vec![fixture_container("sace.toml", "legacy")], Vec::new());
    assert!(context.check_change(&before, &config).is_ok());
}

#[test]
fn cleanup_ratchet_runs_through_policy_context() {
    let policy = RepoPolicy {
        cleanups: vec![gate()],
        ..RepoPolicy::default()
    };
    let caller = CallerPolicyScope::unrestricted_admin();
    let context = PolicyContext::caller(&policy, &caller);
    let before = Snapshot::default();
    let after = snapshot(vec![fixture_container("src/file", "legacy")], Vec::new());
    let error = context
        .check_change(&before, &after)
        .expect_err("ratchet applies to admins");
    assert_eq!(error.code, "cleanup_ratchet");
    assert!(context.check_change(&after, &before).is_ok());
}

#[test]
fn staged_container_changes_are_checked_at_commit() {
    use crate::{CommitEngine, CommitError, MemoryStore};

    let (mut store, _) = MemoryStore::init_with_root(Snapshot::default(), "main");
    let mut engine = CommitEngine::new(1);
    let tx_id = engine
        .begin_tx(&mut store, "test-caller", "main")
        .expect("open transaction");
    engine
        .stage_create_container(&store, tx_id, fixture_container("src/item", "legacy"))
        .expect("stage a container before applying policy");
    let tx = engine.active_tx(tx_id).expect("open transaction");
    let policy = RepoPolicy {
        cleanups: vec![gate()],
        ..RepoPolicy::default()
    };
    let caller = CallerPolicyScope::unrestricted_admin();
    let result = CommitEngine::check_commit_policy(&store, tx, &policy, &caller);
    assert!(
        matches!(result, Err(CommitError::PolicyDenied(error)) if error.code == "cleanup_ratchet")
    );
}

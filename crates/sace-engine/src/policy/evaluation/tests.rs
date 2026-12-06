use super::{
    PolicyEdit, evaluate_commit_policy, evaluate_stage_policy, normalize_policy_path,
    policy_glob_matches, weakens_test,
};
use sace_model::{
    CallerPolicyScope, Contract, DependencyEdge, EdgeKind, ForbidImportRule, ForbidPatternRule,
    RepoPolicy, SymbolVersion,
};
use std::collections::BTreeSet;

#[test]
fn globs_match_complete_paths_and_normalize_portably() {
    for (glob, path, expected) in [
        ("**/*.rs", "x.rs", true),
        ("**/*.rs", "one/two/x.rs", true),
        ("one/**/x.rs", "one/x.rs", true),
        ("one/**", "one", true),
        ("one/**", "one/two/three", true),
        ("one/*.rs", "one/two/x.rs", false),
        ("one/?.rs", "./one//λ.rs", true),
        ("one/?.rs", "one/ab.rs", false),
        ("one/**", "one\\two.rs", true),
        ("one", "ones", false),
        ("*.rs", "one/x.rs", false),
        ("**", "../secret.rs", false),
        ("**", "/absolute.rs", false),
        ("**", "C:\\absolute.rs", false),
    ] {
        assert_eq!(policy_glob_matches(glob, path), expected, "{glob} ~ {path}");
    }
    assert!(normalize_policy_path("./").is_err());
    assert!(normalize_policy_path("one/../two").is_err());
    assert!(normalize_policy_path("one/\0two").is_err());
}

#[test]
fn token_denial_overrides_allow_and_admin_then_repository_protection_applies() {
    let edit = test_edit("src/generated/cache.rs", None, None);
    let policy = RepoPolicy {
        protected_paths: vec!["src/generated/**".into()],
        ..RepoPolicy::default()
    };
    let mut caller = CallerPolicyScope {
        allow_paths: vec!["src/**".into()],
        deny_paths: vec!["src/generated/**".into()],
        ..CallerPolicyScope::unrestricted_admin()
    };
    let error = evaluate_stage_policy(&policy, &caller, &edit).expect_err("deny first");
    assert_eq!(error.code, "path_denied");
    assert!(error.fix_hint.contains("token"));
    caller.deny_paths.clear();
    caller.allow_paths = vec!["tests/**".into()];
    assert_eq!(
        evaluate_stage_policy(&policy, &caller, &edit)
            .expect_err("outside allow list")
            .code,
        "path_outside_scope"
    );
    caller.allow_paths.clear();
    caller.is_admin = false;
    caller.allow_protected = false;
    assert_eq!(
        evaluate_stage_policy(&policy, &caller, &edit)
            .expect_err("protected")
            .code,
        "protected_path"
    );
    caller.allow_protected = true;
    assert!(evaluate_stage_policy(&policy, &caller, &edit).is_ok());
}

#[test]
fn test_deletion_requires_both_admin_and_explicit_grant() {
    let test = symbol("TeSt", "fn check() { assert!(valid()); }");
    let policy = RepoPolicy {
        deny_delete_symbol_kinds: vec!["test".into()],
        ..RepoPolicy::default()
    };
    for (is_admin, allow_protected, allowed) in [
        (false, false, false),
        (true, false, false),
        (false, true, false),
        (true, true, true),
    ] {
        let caller = CallerPolicyScope {
            is_admin,
            allow_protected,
            ..CallerPolicyScope::default()
        };
        let edit = test_edit("tests/check.rs", Some(&test), None);
        let result = evaluate_commit_policy(&policy, &caller, [edit]);
        assert_eq!(result.is_ok(), allowed);
        if let Err(error) = result {
            assert_eq!(error.code, "symbol_delete_denied");
            assert_eq!(error.symbol_id.as_deref(), Some("check"));
            assert!(error.fix_hint.contains("Keep the symbol"));
        }
    }
}

#[test]
fn test_weakening_reports_adapter_markers_and_body_removal() {
    use crate::adapter::test_support::VocabAdapter;
    let toy = VocabAdapter::default();
    let original = "fn check() { assert!(valid()); }";
    let before = symbol("function", original);
    // Test-disabling markers are the adapter's call: the engine knows no syntax.
    let skipped = symbol("function", &format!("@@skip {original}"));
    assert!(weakens_test(Some(&toy), &before, &skipped));
    assert!(!weakens_test(None, &before, &skipped));
    let twice = symbol("function", &format!("@@skip @@skip {original}"));
    assert!(weakens_test(Some(&toy), &skipped, &twice));
    assert!(!weakens_test(Some(&toy), &twice, &skipped));
    for foreign in ["#[ignore]", ".skip(", "pytest.mark.skip", "xfail"] {
        let other = symbol("function", &format!("{foreign} {original}"));
        assert!(!weakens_test(Some(&toy), &before, &other), "{foreign}");
    }
    let emptied = symbol("function", "fn check() { }");
    assert!(weakens_test(None, &before, &emptied));
    assert!(weakens_test(
        None,
        &symbol("function", "def test_check():\n    assert valid()"),
        &symbol("function", "def test_check():\n    pass")
    ));
    let before = symbol("function", original);
    let after = symbol("function", "");
    let edit = test_edit("tests/check.rs", Some(&before), Some(&after));
    let policy = RepoPolicy {
        deny_test_weakening: true,
        ..RepoPolicy::default()
    };
    let error = evaluate_stage_policy(&policy, &CallerPolicyScope::unrestricted_admin(), &edit)
        .expect_err("test container");
    assert_eq!(error.code, "test_weakening");
    assert!(error.fix_hint.contains("restore its executable body"));
}

#[test]
fn removed_assertions_are_advisory_while_disabled_tests_are_denied() {
    use crate::adapter::test_support::VocabAdapter;
    let adapter = VocabAdapter::default();
    let before = symbol(
        "test",
        "check { assertEqual(actual, expected); assert valid; }",
    );
    let policy = RepoPolicy {
        deny_test_weakening: true,
        ..RepoPolicy::default()
    };
    let caller = CallerPolicyScope::unrestricted_admin();
    let path = "tests/check";
    for (body, denial, advisory_counts) in [
        (
            "@@skip check { assertEqual(actual, expected); assert valid; }",
            true,
            None,
        ),
        (
            "check { assertEqual(actual, expected); }",
            false,
            Some((2, 1)),
        ),
        (
            "check { expect(actual).toEqual(expected); assert valid; }",
            false,
            None,
        ),
    ] {
        let after = symbol("test", body);
        let edit = PolicyEdit {
            adapter: Some(&adapter),
            ..test_edit(path, Some(&before), Some(&after))
        };
        let outcome = evaluate_stage_policy(&policy, &caller, &edit);
        if denial {
            assert_eq!(outcome.expect_err("test disabled").code, "test_weakening");
        } else {
            assert!(outcome.is_ok(), "{outcome:?}");
        }
        let advisory =
            crate::policy::test_assertion_advisory(&before, &after, path, Some(&adapter));
        assert_eq!(
            advisory.map(|item| (item.before_count, item.after_count)),
            advisory_counts
        );
    }
}

/// Outside test directories, only the adapter knows a symbol is a test by its syntax.
#[test]
fn adapter_recognizes_tests_outside_test_paths() {
    use crate::adapter::test_support::VocabAdapter;
    let toy = VocabAdapter::default();
    let before = symbol("function", "@@check fn check() { assert!(valid()); }");
    let after = symbol(
        "function",
        "@@check @@skip fn check() { assert!(valid()); }",
    );
    let policy = RepoPolicy {
        deny_test_weakening: true,
        ..RepoPolicy::default()
    };
    let caller = CallerPolicyScope::unrestricted_admin();
    let plain = test_edit("src/check.toy", Some(&before), Some(&after));
    assert!(evaluate_stage_policy(&policy, &caller, &plain).is_ok());
    let adapted = PolicyEdit {
        adapter: Some(&toy),
        ..test_edit("src/check.toy", Some(&before), Some(&after))
    };
    assert_eq!(
        evaluate_stage_policy(&policy, &caller, &adapted)
            .expect_err("adapter test")
            .code,
        "test_weakening"
    );
    let production = symbol("function", "fn check() { assert!(valid()); }");
    let disabled = symbol("function", "@@skip fn check() { assert!(valid()); }");
    let not_a_test = PolicyEdit {
        adapter: Some(&toy),
        ..test_edit("src/check.toy", Some(&production), Some(&disabled))
    };
    assert!(evaluate_stage_policy(&policy, &caller, &not_a_test).is_ok());
}

#[test]
fn import_rules_see_headers_refs_and_resolved_paths() {
    let rule = ForbidImportRule {
        id: "dependency-boundary".into(),
        from: vec!["core/**".into()],
        exclude: Vec::new(),
        to: vec!["db::".into(), "db/".into()],
    };
    let policy = RepoPolicy {
        forbid_imports: vec![rule],
        ..RepoPolicy::default()
    };
    let mut test = symbol("function", "core body");
    test.refs.insert(DependencyEdge {
        kind: EdgeKind::References,
        to: "db::connect".into(),
    });
    let imports = ["use db::client;".into()];
    let targets = ["db/client.rs".into()];
    let caller = CallerPolicyScope::unrestricted_admin();
    for edit in [
        PolicyEdit {
            classify: crate::policy::no_test_classification,
            adapter: None,
            imports: &imports,
            ..test_edit("core/x", None, None)
        },
        test_edit("core/x", None, Some(&test)),
        PolicyEdit {
            classify: crate::policy::no_test_classification,
            adapter: None,
            dependency_paths: &targets,
            ..test_edit("core/x", None, None)
        },
    ] {
        let error = evaluate_stage_policy(&policy, &caller, &edit).expect_err("forbidden import");
        assert_eq!(error.rule_id, "dependency-boundary");
        assert_eq!(error.code, "forbidden_import");
        assert!(error.fix_hint.contains("Remove the import"));
    }
    assert!(evaluate_stage_policy(&policy, &caller, &test_edit("db/x", None, Some(&test))).is_ok());
}

#[test]
fn pattern_rules_honor_path_exclusions() {
    let policy = RepoPolicy {
        forbid_patterns: vec![ForbidPatternRule {
            id: "core-pattern".into(),
            paths: vec!["core/**".into()],
            exclude: vec!["core/tests/**".into()],
            patterns: vec!["forbidden_literal".into()],
        }],
        ..RepoPolicy::default()
    };
    let body = symbol("function", "forbidden_literal()");
    let caller = CallerPolicyScope::unrestricted_admin();
    let edit = test_edit("core/main", None, Some(&body));
    let error = evaluate_stage_policy(&policy, &caller, &edit).expect_err("literal in scope");
    assert_eq!(error.rule_id, "core-pattern");
    assert_eq!(error.code, "forbidden_pattern");
    assert!(error.fix_hint.contains("Remove"));
    let excluded = test_edit("core/tests/main", None, Some(&body));
    assert!(evaluate_stage_policy(&policy, &caller, &excluded).is_ok());
}

#[test]
fn staging_is_atomic_and_commit_rechecks_a_new_scope() {
    use crate::{CommitEngine, MemoryStore};
    use sace_model::{Container, Snapshot};

    let (mut store, _) = MemoryStore::init_with_root(Snapshot::default(), "main");
    let mut engine = CommitEngine::new(1);
    let tx_id = engine
        .begin_tx(&mut store, "test-caller", "main")
        .expect("open transaction");
    engine.set_caller_policy_scope(CallerPolicyScope {
        allow_paths: vec!["src/**".into()],
        deny_paths: vec!["src/private/**".into()],
        ..CallerPolicyScope::default()
    });
    let allowed = Container::new("lib", "text", "module", "src/lib", false);
    engine
        .stage_create_container(&store, tx_id, allowed)
        .expect("allowed write");
    let blocked = Container::new("private", "text", "module", "src/private/lib", false);
    let error = engine
        .stage_create_container(&store, tx_id, blocked)
        .expect_err("denied");
    assert!(matches!(error, crate::CommitError::PolicyDenied(_)));
    let tx = engine.active_tx(tx_id).expect("open transaction");
    assert_eq!(tx.container_writes.len(), 1);
    let stricter = CallerPolicyScope {
        deny_paths: vec!["src/**".into()],
        ..CallerPolicyScope::default()
    };
    let result = CommitEngine::check_commit_policy(&store, tx, &RepoPolicy::default(), &stricter);
    assert!(matches!(result, Err(crate::CommitError::PolicyDenied(_))));
}

fn test_edit<'a>(
    path: &'a str,
    before: Option<&'a SymbolVersion>,
    after: Option<&'a SymbolVersion>,
) -> PolicyEdit<'a> {
    PolicyEdit {
        classify: crate::policy::no_test_classification,
        adapter: None,
        path,
        before,
        after,
        imports: &[],
        dependency_paths: &[],
        resolved_refs: &[],
    }
}

fn symbol(kind: &str, body: &str) -> SymbolVersion {
    SymbolVersion {
        symbol_id: "check".into(),
        alive: true,
        language: "text".into(),
        kind: kind.into(),
        display_name: "check".into(),
        namespace: "value".into(),
        container_id: "test-container".into(),
        parent_id: None,
        visibility: "private".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("text", ""),
        refs: BTreeSet::new(),
        order_rank: 0,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    }
}

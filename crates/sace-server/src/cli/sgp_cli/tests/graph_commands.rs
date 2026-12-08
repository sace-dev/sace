use super::super::args::USAGE;
use super::{
    TestResult, UsageError, argv, can_retry_after_tx_loss, parse, parsed, plan_of, render, reply,
};
use serde_json::json;

#[test]
fn installed_dependency_reads_are_planned_as_read_only_steps() -> TestResult {
    let argv = [
        "dep",
        "read",
        "@org/demo::format",
        "--language",
        "typescript",
    ];
    assert_eq!(
        plan_of(&argv, false)?,
        json!([{"op": "dep_read", "package": "@org/demo::format", "language": "typescript"}])
    );
    assert!(can_retry_after_tx_loss(&parsed(&argv)?));
    assert!(plan_of(&["dep", "write", "demo"], false).is_err());
    Ok(())
}

#[test]
fn sgp_rename_and_split_parse_plan_and_usage() -> TestResult {
    // Help text advertises both commands under the right sections.
    assert!(USAGE.contains("split <file>"));
    assert!(USAGE.contains("rename <target> <new-name> [--metadata-only]"));

    // Parsing + planning: rename (default updates references) and --metadata-only.
    assert_eq!(
        plan_of(&["rename", "src/lib.rs::old_fn", "new_fn"], false)?,
        json!([{
            "op": "rename",
            "target": "src/lib.rs::old_fn",
            "new_name": "new_fn",
            "update_references": true
        }])
    );
    assert_eq!(
        plan_of(&["rename", "@s1", "new_fn", "--metadata-only"], true)?,
        json!([{
            "op": "rename",
            "target": "@s1",
            "new_name": "new_fn",
            "update_references": false
        }])
    );
    assert_eq!(
        plan_of(&["rename", "@s1", "new_fn", "--validate"], true)?,
        json!([{
            "op": "rename",
            "target": "@s1",
            "new_name": "new_fn",
            "update_references": true,
            "validate": true
        }])
    );

    // Parsing + planning: split <file> [--include-fragments].
    assert_eq!(
        plan_of(&["split", "crates/sace-engine/src/commit.rs"], false)?,
        json!([{
            "op": "split",
            "target": "crates/sace-engine/src/commit.rs"
        }])
    );
    assert_eq!(
        plan_of(
            &[
                "split",
                "crates/sace-engine/src/commit.rs",
                "--include-fragments"
            ],
            false
        )?,
        json!([{
            "op": "split",
            "target": "crates/sace-engine/src/commit.rs",
            "include_fragments": true
        }])
    );

    // Arity validation: reject missing or extra positional args.
    for bad in [
        &["rename"][..],
        &["rename", "@s1"],
        &["rename", "@s1", "a", "b"],
        &["split"],
        &["split", "a.rs", "b.rs"],
    ] {
        let error = parse(&argv(bad)).err();
        assert!(
            error.as_ref().is_some_and(|e| e.is::<UsageError>()),
            "{bad:?}: {error:?}"
        );
    }

    // Retry policy: `split` is read-only (safe to retry on expired tx), `rename` is not.
    assert!(can_retry_after_tx_loss(&parsed(&["split", "src/lib.rs"])?));
    assert!(!can_retry_after_tx_loss(&parsed(&[
        "rename",
        "src/lib.rs::a",
        "b"
    ])?));
    Ok(())
}

#[test]
fn sgp_rename_and_split_render_human_readable_output() {
    let rename_body = reply(
        &[json!({
            "staged": true,
            "renamed_symbol": "sym_old",
            "old_name": "old_fn",
            "new_name": "new_fn",
            "update_references": true,
            "definition_occurrences": 2,
            "updated_callers": [
                { "symbol_id": "sym_c1", "name": "caller_one", "container_id": "ctr_b", "occurrences": 3 }
            ],
            "unchanged_callers": [
                { "symbol_id": "sym_c2", "name": "aliased_caller", "reason": "aliased import" }
            ],
            "updated_imports": [
                { "container_id": "ctr_b", "path": "src/b.rs", "external_imports": ["use crate::a::new_fn;"] }
            ],
            "advisory_diagnostics": [
                { "severity": "warning", "path": "src/b.rs", "line": 10, "message": "unused import" }
            ]
        })],
        true,
    );
    let rendered = render("rename", &rename_body, true, false);
    assert!(rendered.ok);
    assert_eq!(
        rendered.stdout,
        concat!(
            "renamed old_fn -> new_fn\n",
            "  definition: 2 occurrence(s)\n",
            "  updated callers (1):\n",
            "    caller_one (3 occurrence(s))\n",
            "  updated imports (1):\n",
            "    src/b.rs\n",
            "  unchanged callers (1):\n",
            "    aliased_caller: aliased import\n",
            "tx 5 open\n",
        )
    );
    assert_eq!(rendered.stderr, "warning: src/b.rs:10: unused import\n");

    let meta_only = reply(
        &[json!({
            "staged": true,
            "renamed_symbol": "sym_old",
            "old_name": "old_fn",
            "new_name": "new_fn",
            "update_references": false,
            "advisory_diagnostics": []
        })],
        true,
    );
    let rendered_meta = render("rename", &meta_only, true, false);
    assert!(rendered_meta.ok);
    assert_eq!(
        rendered_meta.stdout,
        "renamed old_fn -> new_fn (metadata-only)\ntx 5 open\n"
    );

    let split_body = reply(
        &[json!({
            "container_id": "ctr_big",
            "path": "src/big.rs",
            "total_lines": 180,
            "test_cluster": {
                "suggested_name": "tests",
                "line_count": 40,
                "symbol_ids": ["sym_t1"],
                "symbols": ["test_parse"],
                "internal_edges": 0,
                "external_callers": []
            },
            "clusters": [
                {
                    "suggested_name": "parse",
                    "line_count": 90,
                    "symbol_ids": ["sym_p1", "sym_p2"],
                    "symbols": ["parse", "parse_helper"],
                    "internal_edges": 1,
                    "external_callers": ["sym_main"]
                },
                {
                    "suggested_name": "render",
                    "line_count": 50,
                    "symbol_ids": ["sym_r1"],
                    "symbols": ["render"],
                    "internal_edges": 0,
                    "external_callers": []
                }
            ],
            "cross_cluster_exports": [
                {
                    "symbol_id": "sym_p1",
                    "name": "parse",
                    "from_cluster": "parse",
                    "referenced_by_clusters": ["tests"]
                }
            ]
        })],
        false,
    );
    let rendered_split = render("split", &split_body, true, false);
    assert!(rendered_split.ok);
    assert_eq!(
        rendered_split.stdout,
        concat!(
            "src/big.rs (180 lines)\n",
            "tests (40 lines, 1 symbols): test_parse\n",
            "clusters (2):\n",
            "  parse (90 lines, 2 symbols, 1 internal edges, 1 external callers): parse, parse_helper\n",
            "  render (50 lines, 1 symbols, 0 internal edges, 0 external callers): render\n",
            "cross-cluster visibility boundaries (1):\n",
            "  parse (from parse -> referenced by tests)\n",
        )
    );
}

#[test]
fn sgp_split_renders_associated_shared_imports_and_omitted_fragments() {
    let split_with_fragments = reply(
        &[json!({
            "container_id": "ctr_orders",
            "path": "src/orders.ts",
            "total_lines": 240,
            "test_cluster": null,
            "clusters": [
                {
                    "suggested_name": "open_order",
                    "line_count": 80,
                    "symbol_ids": ["sym_open"],
                    "symbols": ["openOrder"],
                    "internal_edges": 1,
                    "external_callers": [],
                    "associated_imports": ["sym_imp_open"]
                },
                {
                    "suggested_name": "cancel_order",
                    "line_count": 70,
                    "symbol_ids": ["sym_cancel"],
                    "symbols": ["cancelOrder"],
                    "internal_edges": 0,
                    "external_callers": [],
                    "associated_imports": []
                }
            ],
            "cross_cluster_exports": [],
            "shared_imports": ["sym_imp_shared_1", "sym_imp_shared_2"],
            "omitted_fragments": 5
        })],
        false,
    );
    let rendered = render("split", &split_with_fragments, true, false);
    assert!(rendered.ok);
    assert_eq!(
        rendered.stdout,
        concat!(
            "src/orders.ts (240 lines)\n",
            "clusters (2):\n",
            "  open_order (80 lines, 1 symbols, 1 internal edges, 0 external callers, 1 associated imports): openOrder\n",
            "  cancel_order (70 lines, 1 symbols, 0 internal edges, 0 external callers): cancelOrder\n",
            "Shared imports: 2\n",
            "Suppressed fragments: 5 (pass --include-fragments for raw view)\n",
        )
    );
}

#[test]
fn sgp_cleanup_plans_status_retirement_and_cancellation() -> TestResult {
    assert_eq!(plan_of(&["cleanup"], true)?, json!([{"op": "cleanup"}]));
    assert_eq!(
        plan_of(&["cleanup", "--limit", "0"], false)?,
        json!([{"op": "cleanup", "limit": 0}])
    );
    assert_eq!(
        plan_of(&["cleanup", "--id", "old-api", "--limit", "3"], true)?,
        json!([{"op": "cleanup", "id": "old-api", "limit": 3}])
    );
    assert_eq!(
        plan_of(&["cleanup", "retire"], false)?,
        json!([{"op": "cleanup_retire"}])
    );
    assert_eq!(
        plan_of(&["cleanup", "retire", "old-api"], false)?,
        json!([{"op": "cleanup_retire", "id": "old-api"}])
    );
    let cancel = ["cleanup", "cancel", "old-api", "--reason", "Changed plans"];
    assert_eq!(
        plan_of(&cancel, false)?,
        json!([{"op": "cleanup_cancel", "id": "old-api", "reason": "Changed plans"}])
    );
    assert!(can_retry_after_tx_loss(&parsed(&["cleanup"])?));
    assert!(!can_retry_after_tx_loss(&parsed(&["cleanup", "retire"])?));
    assert!(!can_retry_after_tx_loss(&parsed(&cancel)?));
    Ok(())
}

#[test]
fn sgp_cleanup_rejects_invalid_arguments() {
    for (args, message) in [
        (&["cleanup", "cancel", "old-api"][..], "non-empty --reason"),
        (
            &["cleanup", "cancel", "old-api", "--reason", " \t "][..],
            "non-empty --reason",
        ),
        (&["cleanup", "cancel"][..], "needs a cleanup ID"),
        (
            &["cleanup", "retire", "--limit", "2"][..],
            "--id and --limit are only for cleanup status",
        ),
        (
            &["cleanup", "--reason", "changed"][..],
            "only for cleanup cancel",
        ),
        (&["cleanup", "--limit", "-1"][..], "non-negative integer"),
        (&["cleanup", "status"][..], "unknown cleanup action"),
    ] {
        let error = plan_of(args, false).expect_err("cleanup should reject invalid arguments");
        assert!(error.is::<UsageError>());
        assert!(error.to_string().contains(message), "{args:?}: {error}");
    }
}

#[test]
fn sgp_cleanup_renders_status_and_mutation_confirmations() {
    let status = reply(
        &[json!({
            "total_remaining": 7,
            "ready_to_retire": ["finished"],
            "cleanups": [
                {
                    "id": "old-api", "remaining": 7,
                    "by_directory": {"docs": 2, "src": 5},
                    "violations": [
                        {"path": "src/main.rs", "line": 7, "symbol_name": "old_api",
                         "matched_term": "old_api", "scope": "contents"},
                        {"path": "docs/old_api.md", "matched_term": "old_api", "scope": "paths"}
                    ],
                    "truncated": true
                },
                {"id": "finished", "remaining": 0, "complete": true},
                {"id": "manual", "remaining": 0, "complete": true}
            ]
        })],
        false,
    );
    assert_eq!(
        render("cleanup", &status, true, false).stdout,
        concat!(
            "7 remaining across 3 cleanup(s)\n",
            "old-api: 7 remaining (in progress)\n",
            "  top directories:\n    src: 5\n    docs: 2\n",
            "  sample violations:\n",
            "    src/main.rs::old_api (symbol line 7)  old_api (contents)\n",
            "    docs/old_api.md  old_api (paths)\n",
            "  more violations available via --limit\n",
            "finished: 0 remaining (ready to retire)\n",
            "manual: 0 remaining (complete)\n",
        )
    );
    for (result, expected) in [
        (json!({"cleanups": []}), "no active cleanups\n"),
        (json!({"retired": []}), "no cleanups retired\n"),
        (
            json!({"retired": ["finished"], "commit_id": "c1"}),
            "retired cleanup: finished\ncommit c1\n",
        ),
        (
            json!({"cancelled": ["old-api"], "commit_id": "c2"}),
            "cancelled cleanup: old-api\ncommit c2\n",
        ),
    ] {
        let body = reply(&[result], false);
        assert_eq!(render("cleanup", &body, true, false).stdout, expected);
    }
}

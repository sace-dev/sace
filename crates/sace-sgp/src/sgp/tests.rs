//! Unit tests for declarative SGP orchestration.

use super::pipeline::Pipeline;
use super::schema::{
    add_inventory_stats, cargo_suite_fallback, limit_list_reply, normalize_test_args,
    preflight_step_layout, resolve_caller_name, take_list_limit, value_matches,
};
use super::targets::import_replacement;
use super::{Op, TxOptions, run, run_hosted, run_with_session};
use crate::sgp_session::SgpSessionState;
use crate::{SgpServer, ToolRequest, ToolResponse};
use sace_adapter_text::TextAdapter;
use sace_engine::{MemoryStore, WarningDelivery};
use sace_model::{Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

fn fixture(ambiguous: bool) -> (SgpServer, MemoryStore) {
    fixture_with_inventory(ambiguous, false)
}

fn fixture_with_inventory(ambiguous: bool, synthetic: bool) -> (SgpServer, MemoryStore) {
    let fixture_symbol = |id: &str, ctr: &str, name: &str, namespace: &str, refs| {
        let mut symbol = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "text".into(),
            kind: "document".into(),
            display_name: name.into(),
            namespace: namespace.into(),
            container_id: ctr.into(),
            parent_id: None,
            visibility: "public".into(),
            body: format!("initial {name}\n"),
            doc: String::new(),
            contract: Contract::new("text", "text: document"),
            refs,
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
    };
    let mut target = Container::new("ctr_target", "text", "file", "target.txt", false);
    target.members.push("sym_target".into());
    let mut other = Container::new("ctr_caller", "text", "file", "caller.txt", false);
    other.members.push("sym_caller".into());
    other.rehash();
    let mut symbols = BTreeMap::from([
        (
            "sym_target".into(),
            fixture_symbol("sym_target", "ctr_target", "down", "value", BTreeSet::new()),
        ),
        (
            "sym_caller".into(),
            fixture_symbol(
                "sym_caller",
                "ctr_caller",
                "up",
                "value",
                BTreeSet::from([DependencyEdge {
                    to: "sym_target".into(),
                    kind: EdgeKind::Calls,
                }]),
            ),
        ),
    ]);
    if ambiguous {
        target.members.push("sym_type".into());
        symbols.insert(
            "sym_type".into(),
            fixture_symbol("sym_type", "ctr_target", "down", "type", BTreeSet::new()),
        );
    }
    if synthetic {
        target.members.push("sym_trivia".into());
        let mut trivia = fixture_symbol(
            "sym_trivia",
            "ctr_target",
            "trivia",
            "value",
            BTreeSet::new(),
        );
        trivia.kind = "trivia".into();
        trivia.body = "\n".into();
        trivia.rehash();
        symbols.insert(trivia.symbol_id.clone(), trivia);
    }
    target.rehash();
    let snapshot = Snapshot::from_maps(
        symbols,
        BTreeMap::from([("ctr_target".into(), target), ("ctr_caller".into(), other)]),
    );
    let (store, _) = MemoryStore::init_with_root(snapshot, "main");
    (SgpServer::new(2, 10), store)
}

fn call(
    server: &mut SgpServer,
    store: &mut MemoryStore,
    tool: &str,
    params: Value,
) -> ToolResponse {
    server.handle(
        store,
        &TextAdapter::new(),
        &ToolRequest {
            session_id: "sgp-test".into(),
            tool: tool.into(),
            params,
        },
    )
}

fn successful(reply: ToolResponse) -> Value {
    assert!(reply.ok, "{}", reply.result);
    reply.result
}

#[test]
fn head_and_branch_operations_reuse_canonical_results() {
    let (mut server, mut store) = fixture(false);
    let result = successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({
            "steps": [
                {"op": "head"},
                {"op": "branch", "action": "create", "name": "feature", "from_ref": "main"},
                {"op": "branch", "action": "list"},
            ],
        }),
    ));
    let head = &result["steps"][0]["result"]["commit_id"];
    assert!(head.is_string());
    assert_eq!(&result["steps"][1]["result"]["commit_id"], head);
    assert_eq!(
        result["steps"][2]["result"]["branches"][0]["name"],
        "feature"
    );
    assert_eq!(result["tx_alive"], false);
}

#[test]
fn native_inventory_reports_exact_counts_and_projected_lines() {
    let (mut server, mut store) = fixture_with_inventory(false, true);
    let result = successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({
            "steps": [{"op": "list", "prefix": "target", "limit": 1}]
        }),
    ));
    let item = &result["steps"][0]["result"]["containers"][0];
    assert_eq!(item["entries"], 2);
    assert_eq!(item["declarations"], 1);
    assert_eq!(item["synthetic"], 1);
    assert_eq!(item["physical_lines"], 2);
}

#[test]
fn native_search_and_grep_report_total_hits_before_the_limit() {
    let (mut server, mut store) = fixture(false);
    let result = successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({
            "steps": [
                {"op": "search", "query": "", "limit": 1},
                {"op": "grep", "pattern": "initial", "limit": 1},
                {"op": "list", "paths_only": true, "limit": 1}
            ]
        }),
    ));
    for step in result["steps"].as_array().expect("steps") {
        let output = &step["result"];
        assert_eq!(output["returned"], 1, "{output}");
        assert_eq!(output["total"], 2, "{output}");
        assert_eq!(output["truncated"], true, "{output}");
    }
}

#[test]
fn callers_resolves_a_unique_bare_declaration() {
    let (mut server, mut store) = fixture(false);
    let result = successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({
            "steps": [{"op": "callers", "target": "down"}]
        }),
    ));
    let output = &result["steps"][0]["result"];
    assert_eq!(output["symbol_id"], "sym_target");
    assert_eq!(output["callers"][0]["symbol_id"], "sym_caller");
}

#[test]
fn callers_lists_selectors_for_ambiguous_bare_declarations() {
    let (mut server, mut store) = fixture(true);
    let reply = call(
        &mut server,
        &mut store,
        "sgp",
        json!({
            "steps": [{"op": "callers", "target": "down"}]
        }),
    );
    assert!(!reply.ok);
    let reason = reply.result["error"]["reason"].as_str().expect("reason");
    assert!(reason.contains("target.txt::type::down"), "{reason}");
    assert!(reason.contains("target.txt::value::down"), "{reason}");
}

#[test]
fn callers_feed_a_following_read_and_emit_handles() {
    let (mut server, mut store) = fixture(false);
    let result = successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({
            "steps": [
                {"id": "hits", "op": "callers", "target": "target.txt::down"},
                {"op": "read", "targets": "$hits.symbol_ids"},
                {"op": "read", "target": "@s1", "bodies": false}
            ],
        }),
    ));
    let first = &result["steps"][0]["result"];
    assert_eq!(first["symbol_ids"], json!(["sym_caller"]));
    assert_eq!(first["callers"][0]["handle"], "@s1");
    let second = &result["steps"][1]["result"]["symbols"][0]["symbol"];
    assert_eq!(second["symbol_id"], "sym_caller");
    assert_eq!(second["body"], "initial up\n");
    assert!(
        result["steps"][2]["result"]["symbols"][0]["symbol"]
            .get("body")
            .is_none()
    );
}

#[test]
fn bad_operation_and_ambiguous_targets_have_recovery_details() {
    let (mut server, mut store) = fixture(true);
    let reply = call(
        &mut server,
        &mut store,
        "sgp",
        json!({"steps": [{"op": "invent"}]}),
    );
    assert!(!reply.ok);
    assert_eq!(reply.result["error"]["code"], "invalid_op");
    assert_eq!(reply.result["error"]["step_index"], 0);
    assert!(reply.result["error"]["fix_hint"].is_string());
    assert_eq!(reply.result["error"]["valid_ops"][0], "list");

    let reply = call(
        &mut server,
        &mut store,
        "sgp",
        json!({
            "steps": [{"op": "read", "target": "target.txt::down"}],
        }),
    );
    assert!(!reply.ok);
    assert_eq!(reply.result["error"]["code"], "ambiguous_target");
    let candidates = &reply.result["error"]["detail"]["candidates"];
    assert_eq!(candidates.as_array().expect("candidates").len(), 2);
    assert_eq!(candidates[0]["handle"], "@s1");
    assert!(candidates[1]["symbol_id"].is_string());
}

#[test]
fn edit_and_multiple_tests_land_together() {
    let (mut server, mut store) = fixture(false);
    let result = successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({
            "steps": [
                {"op": "edit", "target": "target.txt::down", "old": "initial", "new": "updated"},
                {"op": "test", "commands": [
                    ["cargo", "--version"],
                    ["cargo", "--version"]
                ]},
                {"op": "commit", "message": "Update target"}
            ]
        }),
    ));
    assert_eq!(
        result["steps"][1]["result"]["commands"]
            .as_array()
            .expect("commands")
            .len(),
        2
    );
    assert!(result["steps"][2]["result"]["commit_id"].is_string());
    assert_eq!(result["tx_alive"], false);
    let read = successful(call(
        &mut server,
        &mut store,
        "read_symbol",
        json!({"symbol_id": "sym_target"}),
    ));
    assert_eq!(read["symbol"]["body"], "updated down\n");
}

#[test]
fn failures_abort_or_keep_the_transaction_as_requested() {
    for keep in [false, true] {
        let (mut server, mut store) = fixture(false);
        let reply = call(
            &mut server,
            &mut store,
            "sgp",
            json!({
                "tx": {"keep_tx_on_error": keep},
                "steps": [
                    {"op": "edit", "target": "sym_target", "body": "staged\n"},
                    {"op": "test", "command": "cargo", "args": ["--invalid-sgp-test-option"]},
                    {"op": "commit"}
                ]
            }),
        );
        assert!(!reply.ok);
        assert_eq!(
            reply.result["error"]["code"], "test_failed",
            "{}",
            reply.result
        );
        assert_eq!(reply.result["tx_alive"], keep);
        assert_eq!(server.commit_engine.active_tx_count(), usize::from(keep));
        if keep {
            let id = reply.result["tx_id"]
                .as_u64()
                .expect("retained transaction");
            let read = successful(call(
                &mut server,
                &mut store,
                "read_symbol",
                json!({
                    "symbol_id": "sym_target", "tx_id": id,
                }),
            ));
            assert_eq!(read["symbol"]["body"], "staged\n");
        }
    }
}

#[test]
fn rebase_retries_after_a_real_orthogonal_commit() {
    let (mut server, mut store) = fixture(false);
    let mut rebases = 0;
    let mut advanced = false;
    let reply = run(
        &json!({
            "steps": [
                {"op": "edit", "target": "sym_target", "body": "ours\n"},
                {"op": "test", "command": "cargo", "args": ["--version"]},
                {"op": "commit"}
            ],
        }),
        |tool, args| {
            // The standalone commit engine retries clean drift internally. Inject the HTTP
            // dispatcher's retry receipt after landing an actual independent edit through the dispatcher.
            if tool == "commit" && !advanced {
                advanced = true;
                let parallel = successful(call(&mut server, &mut store, "begin_tx", json!({})));
                let tx = &parallel["tx_id"];
                successful(call(
                    &mut server,
                    &mut store,
                    "write_symbol",
                    json!({
                        "tx_id": tx, "symbol_id": "sym_caller", "body": "theirs\n",
                    }),
                ));
                successful(call(
                    &mut server,
                    &mut store,
                    "commit",
                    json!({"tx_id": tx}),
                ));
                return ToolResponse {
                    ok: false,
                    warnings: WarningDelivery::default(),
                    result: json!({
                        "tx_alive": true, "needs_rebase": true,
                        "conflicting_symbols": [], "conflicting_containers": [],
                    }),
                };
            }
            if tool == "rebase_tx" {
                rebases += 1;
            }
            call(&mut server, &mut store, tool, args)
        },
    );
    successful(reply);
    assert_eq!(rebases, 1);
    let read = successful(call(
        &mut server,
        &mut store,
        "read_symbols",
        json!({
            "symbol_ids": ["sym_target", "sym_caller"],
        }),
    ));
    assert_eq!(read["symbols"][0]["symbol"]["body"], "ours\n");
    assert_eq!(read["symbols"][1]["symbol"]["body"], "theirs\n");
}

#[test]
fn file_scope_and_path_prefix_aliases_keep_reads_focused() {
    let (mut server, mut store) = fixture(false);
    let result = successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({
            "steps": [
                {"op": "read", "scope": "file", "target": "target.txt", "bodies": true},
                {"op": "search", "query": "down", "prefix": "target"},
                {"op": "grep", "pattern": "initial", "prefix": "target"}
            ],
        }),
    ));
    assert_eq!(
        result["steps"][0]["result"]["files"]["target.txt"],
        "initial down\n"
    );
    assert_eq!(
        result["steps"][1]["result"]["symbol_ids"],
        json!(["sym_target"])
    );
    assert_eq!(
        result["steps"][2]["result"]["symbol_ids"],
        json!(["sym_target"])
    );
}

#[test]
fn normalize_test_shorthands_without_interpreting_shell_syntax() {
    let mut compound = json!({
        "commands": ["cargo test -p fixture", ["node", "build.mjs"]],
    });
    assert!(normalize_test_args(compound.as_object_mut().expect("args")).is_ok());
    assert_eq!(
        compound["commands"],
        json!([["cargo", "test", "-p", "fixture"], ["node", "build.mjs"]])
    );
    for command in [
        json!("cargo test -p fixture"),
        json!(["cargo", "test", "-p", "fixture"]),
    ] {
        let mut single = json!({"command": command});
        assert!(normalize_test_args(single.as_object_mut().expect("args")).is_ok());
        assert_eq!(
            single,
            json!({"command": "cargo", "args": ["test", "-p", "fixture"]})
        );
    }

    let mut literal = json!({"command": "/a folder/test program", "args": ["literal argument"]});
    let before = literal.clone();
    assert!(normalize_test_args(literal.as_object_mut().expect("args")).is_ok());
    assert_eq!(literal, before);

    let mut named = json!({"suite": "cargo test -p suite name"});
    let before = named.clone();
    assert!(normalize_test_args(named.as_object_mut().expect("args")).is_ok());
    assert_eq!(named, before);

    let mut with_shell = json!({"commands": ["cargo test && touch marker"]});
    let result = normalize_test_args(with_shell.as_object_mut().expect("args"));
    assert!(result.is_err());
}

#[test]
fn list_limit_truncates_paths_before_handle_annotation() {
    let mut args = json!({"limit": 1, "paths_only": true});
    let Ok(limit) = take_list_limit(Op::List, args.as_object_mut().expect("args")) else {
        panic!("valid limit");
    };
    assert_eq!(args, json!({"paths_only": true}));
    let mut result = json!({"containers": ["alpha.rs", "beta.rs"]});
    limit_list_reply(&mut result, limit);
    assert_eq!(
        result,
        json!({"containers": ["alpha.rs"], "returned": 1, "total": 2, "truncated": true})
    );
}

#[test]
fn static_layout_preflight_checks_duplicate_ids_and_terminal_ops() {
    for (steps, expected_index) in [
        (
            json!([{"op": "head", "id": "once"}, {"op": "head", "id": "once"}]),
            1,
        ),
        (json!([{"op": "commit"}, {"op": "head"}]), 0),
        (json!([{"op": "abort"}, {"op": "head"}]), 0),
    ] {
        let result = preflight_step_layout(steps.as_array().expect("steps"));
        let Err((index, _, failure)) = result else {
            panic!("invalid layout");
        };
        assert_eq!(index, expected_index);
        assert_eq!(failure.code, "invalid_arguments");
    }
}

#[test]
fn container_create_with_body_explains_the_two_steps() {
    let (mut server, mut store) = fixture(false);
    let reply = call(
        &mut server,
        &mut store,
        "sgp",
        json!({
            "steps": [
                {"op": "create", "scope": "container", "path": "new.rs", "body": "fn first() {}"}
            ],
        }),
    );
    assert!(!reply.ok);
    assert_eq!(reply.result["error"]["code"], "invalid_arguments");
    assert!(
        reply.result["error"]["fix_hint"]
            .as_str()
            .expect("actionable hint")
            .contains("one symbol per declaration")
    );
    assert_eq!(server.commit_engine.active_tx_count(), 0);
}

#[test]
fn hosted_raw_dispatch_cannot_run_nested_operations() {
    let (_, mut store) = fixture(false);
    let mut server = SgpServer::with_limits(2, 10, 16, 64);
    let reply = call(
        &mut server,
        &mut store,
        "sgp",
        json!({
            "steps": [{"op": "edit", "target": "sym_target", "body": "blocked\n"}],
        }),
    );
    assert!(!reply.ok);
    assert_eq!(reply.result["error"]["code"], "host_dispatch_required");
    assert_eq!(server.commit_engine.active_tx_count(), 0);
}

#[test]
fn session_reuses_handles_and_branch_selection_across_calls() {
    let (mut server, mut store) = fixture(false);
    let mut session = SgpSessionState::with_capacity(1);
    let mut request = |params| {
        run_with_session(&params, &mut session, |tool, args| {
            call(&mut server, &mut store, tool, args)
        })
    };
    let result = successful(request(json!({"tx": {"ref": "feature"}, "steps": [
        {"op": "branch", "action": "create", "name": "feature", "from_ref": "main"},
        {"op": "head"},
        {"op": "edit", "target": "sym_target", "body": "feature body\n"},
        {"op": "commit"},
    ]})));
    assert_eq!(result["steps"][1]["result"]["ref"], "feature");
    let result = successful(request(json!({"steps": [
        {"op": "read", "target": "sym_target"},
    ]})));
    assert_eq!(
        result["steps"][0]["result"]["symbols"][0]["symbol"]["body"],
        "feature body\n"
    );
    assert_eq!(
        result["steps"][0]["result"]["symbols"][0]["symbol"]["handle"],
        "@s1"
    );
    let result = successful(request(json!({"steps": [{"op": "read", "target": "@s1"}]})));
    assert_eq!(
        result["steps"][0]["result"]["symbol_ids"],
        json!(["sym_target"])
    );

    let result = successful(request(json!({"tx": {"ref": "main"}, "steps": [
        {"op": "read", "target": "sym_caller"},
    ]})));
    assert_eq!(
        result["steps"][0]["result"]["symbols"][0]["symbol"]["handle"],
        "@s2"
    );
    let reply = request(json!({"steps": [{"op": "read", "target": "@s1"}]}));
    assert_eq!(reply.result["error"]["code"], "stale_handle");
    let hint = reply.result["error"]["fix_hint"].as_str().expect("hint");
    assert!(hint.contains("re-read"), "{hint}");
    assert!(hint.contains("sym_target"), "{hint}");
    let reason = reply.result["error"]["reason"].to_string();
    assert!(
        reason.contains("@s1") && reason.contains("sym_target"),
        "{reason}"
    );
    let result = successful(request(json!({"steps": [{"op": "head"}]})));
    assert_eq!(result["steps"][0]["result"]["ref"], "main");
}

#[test]
fn file_edit_changes_one_symbol_and_reports_a_miss() {
    let (mut server, mut store) = fixture(false);
    let result = successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({"steps": [
            {"op": "edit", "path": "target.txt", "old": "initial down", "new": "staged down"},
            {"op": "edit", "path": "target.txt", "old": "staged down", "new": "final down"},
            {"op": "diff"},
            {"op": "commit"},
        ]}),
    ));
    let first = &result["steps"][0]["result"];
    assert_eq!(first["routed_symbol_id"], "sym_target");
    assert_eq!(first["handle"], "@s1");
    assert_eq!(result["steps"][1]["result"]["handle"], "@s1");
    let diff = result["steps"][2]["result"]["symbols"]
        .as_array()
        .expect("changed symbols");
    assert_eq!(diff.len(), 1);
    assert_eq!(diff[0]["symbol_id"], "sym_target");

    let reply = call(
        &mut server,
        &mut store,
        "sgp",
        json!({"steps": [
            {"op": "edit", "path": "target.txt", "old": "missing", "new": "replacement"},
        ]}),
    );
    assert!(!reply.ok);
    assert_eq!(reply.result["error"]["code"], "edit_target_not_found");
    assert_eq!(
        reply.result["error"]["detail"]["symbols"][0]["selector"],
        "target.txt::value::down"
    );
    assert_eq!(reply.result["tx_alive"], false);
}

fn mock_reply(result: Value) -> ToolResponse {
    ToolResponse {
        ok: true,
        warnings: WarningDelivery::default(),
        result,
    }
}

#[test]
fn file_edit_reports_three_candidates_and_rejects_incomplete_reads() {
    let outline: Vec<_> = (0..6)
        .rev()
        .map(|index| {
            json!({
                "symbol_id": format!("id{index}"), "name": format!("fn{index}"),
                "namespace": "value", "kind": "function",
            })
        })
        .collect();
    for truncated in [false, true] {
        let reply = run(
            &json!({"steps": [
                {"op": "edit", "path": "file.rs", "old": "old", "new": "new"},
            ]}),
            |tool, params| match tool {
                "begin_tx" => mock_reply(json!({"tx_id": 7})),
                "read_container" => {
                    assert_eq!(params["tx_id"], 7);
                    mock_reply(json!({"outline": outline, "truncated": truncated}))
                }
                "read_symbols" if !truncated => {
                    assert_eq!(params["tx_id"], 7);
                    mock_reply(json!({"symbols": outline.iter().map(|entry| json!({
                    "symbol": {"symbol_id": entry["symbol_id"], "body": "old", "alive": true},
                })).collect::<Vec<_>>()}))
                }
                "abort" => mock_reply(json!({})),
                other => panic!("unexpected {other}"),
            },
        );
        assert!(!reply.ok);
        if truncated {
            assert_eq!(reply.result["error"]["code"], "incomplete_target");
        } else {
            let error = &reply.result["error"];
            assert_eq!(error["code"], "ambiguous_edit_target");
            assert_eq!(error["detail"]["total_candidates"], 6);
            let candidates = error["detail"]["candidates"]
                .as_array()
                .expect("candidates");
            assert_eq!(candidates.len(), 5);
            assert_eq!(candidates[0]["symbol_id"], "id0");
            assert_eq!(candidates[0]["selector"], "file.rs::value::fn0");
            assert_eq!(candidates[4]["handle"], "@s5");
            let hint = error["fix_hint"].as_str().expect("fix_hint");
            assert!(hint.contains("@s1 (file.rs::value::fn0)"), "{hint}");
        }
    }
}

#[test]
fn import_edits_preserve_header_order_and_ignore_nonunique_slices() {
    let (mut server, mut store) = fixture(false);
    let result = successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({"steps": [
            {"op": "imports", "target": "target.txt", "add": ["use first;", "use second;", "use third;"]},
            {"op": "edit", "path": "target.txt", "old": "use third;\n", "new": "use tail;\n"},
            {"op": "edit", "path": "target.txt", "old": "use first;\nuse second;", "new": "use head;"},
            {"op": "commit"},
        ]}),
    ));
    assert_eq!(
        result["steps"][1]["result"]["external_imports"],
        json!(["use first;", "use second;", "use tail;"])
    );
    assert_eq!(
        result["steps"][2]["result"]["external_imports"],
        json!(["use head;", "use tail;"])
    );
    assert!(
        import_replacement(
            &json!({"imports": ["same", "same"]}),
            "target.txt",
            7,
            "same",
            "different",
        )
        .is_none()
    );
}

#[test]
fn qualified_selectors_resolve_namespace_and_parent_and_suggest_typos() {
    let (mut server, mut store) = fixture(true);
    let good = successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({"steps": [
            {"op": "read", "target": "target.txt::type::down"},
        ]}),
    ));
    assert_eq!(
        good["steps"][0]["result"]["symbol_ids"],
        json!(["sym_type"])
    );

    let outline = json!([
        {"symbol_id":"p1","kind":"impl","namespace":"impl","name":"impl_Parent"},
        {"symbol_id":"p2","kind":"class","namespace":"Outer","name":"Other"},
        {"symbol_id":"m1","kind":"function","namespace":"value","name":"method"},
        {"symbol_id":"m2","kind":"function","namespace":"value","name":"method"},
        {"symbol_id":"m3","kind":"function","namespace":"inner","name":"methods"},
        {"symbol_id":"m4","kind":"function","namespace":"inner","name":"method_extra"},
    ]);
    let mock = |tool: &str, params: Value| match tool {
        "read_container" => mock_reply(json!({"outline": outline})),
        "read_symbols" => mock_reply(json!({"symbols": params["symbol_ids"]
            .as_array().expect("IDs").iter().map(|id| {
                let parent = match id.as_str() {
                    Some("m1") => Some("p1"),
                    Some("m2") => Some("p2"),
                    _ => None,
                };
                json!({"symbol": {"symbol_id": id, "parent_id": parent}})
            }).collect::<Vec<_>>()})),
        other => panic!("unexpected {other}"),
    };
    let good = successful(run(
        &json!({"steps": [
            {"op": "read", "targets": ["file::Parent::method", "file::Outer::Other::method"]},
        ]}),
        mock,
    ));
    assert_eq!(
        good["steps"][0]["result"]["symbol_ids"],
        json!(["m1", "m2"])
    );

    let typo = run(
        &json!({"steps": [{"op": "read", "target": "file::methd"}]}),
        mock,
    );
    assert_eq!(typo.result["error"]["code"], "target_not_found");
    let suggestions = typo.result["error"]["detail"]["suggestions"]
        .as_array()
        .expect("suggestions");
    assert_eq!(suggestions.len(), 3);
    assert_eq!(suggestions[0]["selector"], "file::Parent::method");
    assert_eq!(suggestions[1]["selector"], "file::Other::method");
    assert_eq!(suggestions[2]["handle"], "@s3");
    let hint = typo.result["error"]["fix_hint"].as_str().expect("fix_hint");
    assert!(hint.contains("@s1 (file::Parent::method)"), "{hint}");
}

#[test]
fn test_cmd_splits_literals_without_a_shell() {
    let (mut server, mut store) = fixture(false);
    successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({"steps": [
            {"op": "test", "cmd": "cargo --version"},
        ]}),
    ));
    successful(run(
        &json!({"steps": [
            {"op": "test", "cmd": "tester 'two words' \"another word\" a\\ b '' 'a|b' \"x\\q\""},
        ]}),
        |tool, params| {
            assert_eq!(tool, "run_tests");
            assert_eq!(params["command"], "tester");
            assert_eq!(
                params["args"],
                json!(["two words", "another word", "a b", "", "a|b", "x\\q"])
            );
            mock_reply(json!({"passed": true}))
        },
    ));
    for cmd in [
        "cargo && cargo",
        "cargo | other",
        "cargo ; other",
        "cargo $(other)",
        "cargo 'unclosed",
        "cargo\nother",
        "cargo \\",
    ] {
        let reply = run(
            &json!({"steps": [
                {"op": "test", "cmd": cmd},
            ]}),
            |tool, _| panic!("unexpected {tool}"),
        );
        assert_eq!(reply.result["error"]["code"], "invalid_arguments");
    }
    let reply = run(
        &json!({"steps": [
            {"op": "test", "cmd": "cargo --version", "args": []},
        ]}),
        |tool, _| panic!("unexpected {tool}"),
    );
    assert_eq!(reply.result["error"]["code"], "invalid_arguments");
}

#[test]
fn pr_and_merge_use_canonical_tools_without_opening_a_transaction() {
    let mut seen = Vec::new();
    successful(run(
        &json!({"tx": {"ref": "feature"}, "steps": [
            {"op": "pr", "dry_run": true},
            {"op": "merge", "commits": ["source"]},
            {"op": "merge", "target_ref": "specified", "commits": ["source"]},
            {"op": "merge", "dry_run": true, "commits": ["source"]},
            {"op": "gc"},
        ]}),
        recording(&mut seen, |_| json!({})),
    ));
    let expected = [
        ("export_pr", json!({"ref": "feature", "dry_run": true})),
        (
            "merge_branches",
            json!({"commits": ["source"], "target_ref": "feature"}),
        ),
        (
            "merge_branches",
            json!({"commits": ["source"], "target_ref": "specified"}),
        ),
        ("preview_merge", json!({"commits": ["source"]})),
        ("gc_sweep", json!({})),
    ];
    assert_eq!(seen, expected.map(|(tool, args)| (tool.to_owned(), args)));
}

#[test]
fn write_file_dispatches_and_annotates_symbols() {
    let mut session = SgpSessionState::default();
    let mut pipeline = Pipeline {
        hosted_test_queue: false,
        dispatch: |tool: &str, params: Value| {
            assert_eq!(tool, "write_file");
            assert_eq!(
                params,
                json!({"tx_id": 2, "path": "new.rs", "content": "fn new() {}"})
            );
            mock_reply(json!({"symbols": [{"symbol_id": "sym_new"}]}))
        },
        tx: TxOptions {
            tx_id: Some(2),
            ..TxOptions::default()
        },
        warnings: WarningDelivery::default(),
        active_siblings: None,
        lease: None,
        session: &mut session,
        active_ref: "main".into(),
        staged_since_validation: false,
        unstaged_own_tx: None,
        unknown_op_step: None,
        prior: BTreeMap::new(),
        schemas: json!([{
            "name": "write_file",
            "inputSchema": {
                "properties": {
                    "tx_id": {"type": "integer"},
                    "path": {"type": "string"},
                    "content": {"type": "string"},
                },
                "required": ["tx_id", "path", "content"],
            },
        }]),
        results: Vec::new(),
    };
    assert!(Op::WriteFile.needs_tx());
    let step = serde_json::from_value(json!({
        "op": "write_file", "path": "new.rs", "content": "fn new() {}",
    }))
    .expect("write_file step");
    let result = pipeline
        .execute(step)
        .unwrap_or_else(|failure| panic!("{}", failure.reason));
    assert_eq!(result["symbols"][0]["handle"], "@s1");
    assert_eq!(result["symbol_ids"], json!(["sym_new"]));
    assert_eq!(result["paths"], json!(["new.rs"]));
}

#[test]
fn standalone_server_keeps_handles_and_ref_per_session() {
    let (mut server, mut store) = fixture(false);
    let mut sgp = |session: &str, params: Value| {
        server.handle(
            &mut store,
            &TextAdapter::new(),
            &ToolRequest {
                session_id: session.into(),
                tool: "sgp".into(),
                params,
            },
        )
    };
    let first = successful(sgp(
        "alpha",
        json!({"tx": {"ref": "feature"}, "steps": [
            {"op": "branch", "action": "create", "name": "feature", "from_ref": "main"},
            {"op": "read", "target": "sym_target"},
        ]}),
    ));
    assert_eq!(
        first["steps"][1]["result"]["symbols"][0]["symbol"]["handle"],
        "@s1"
    );
    let again = successful(sgp(
        "alpha",
        json!({"steps": [{"op": "head"}, {"op": "read", "target": "@s1"}]}),
    ));
    assert_eq!(again["steps"][0]["result"]["ref"], "feature", "{again}");
    assert_eq!(
        again["steps"][1]["result"]["symbol_ids"],
        json!(["sym_target"])
    );

    let other = sgp("beta", json!({"steps": [{"op": "read", "target": "@s1"}]}));
    assert!(!other.ok, "{}", other.result);
    let other = successful(sgp("beta", json!({"steps": [{"op": "head"}]})));
    assert_eq!(other["steps"][0]["result"]["ref"], "main", "{other}");
}

#[test]
fn write_file_and_commit_create_a_real_file_on_the_standalone_server() {
    let (mut server, mut store) = fixture(false);
    let result = successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({"steps": [
            {"op": "write_file", "path": "notes/new.txt", "content": "fresh notes\n"},
            {"op": "commit", "message": "Add notes"},
        ]}),
    ));
    let written = &result["steps"][0]["result"];
    assert_eq!(written["paths"], json!(["notes/new.txt"]), "{result}");
    assert_eq!(written["created_symbols"].as_array().map(Vec::len), Some(1));
    assert_eq!(written["symbols"][0]["handle"], "@s1", "{result}");
    let symbol_id = written["symbol_ids"][0].clone();
    assert!(symbol_id.is_string(), "{result}");
    assert!(
        result["steps"][1]["result"]["commit_id"].is_string(),
        "{result}"
    );
    assert_eq!(result["tx_alive"], false);

    let read = successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({"steps": [{"op": "read", "target": "@s1"}]}),
    ));
    let symbol = &read["steps"][0]["result"]["symbols"][0]["symbol"];
    assert_eq!(symbol["symbol_id"], symbol_id, "{read}");
    assert_eq!(symbol["body"], "fresh notes\n", "{read}");
    let listed = successful(call(
        &mut server,
        &mut store,
        "list_containers",
        json!({"prefix": "notes/", "paths_only": true}),
    ));
    assert!(listed.to_string().contains("notes/new.txt"), "{listed}");
}

/// Records every canonical call; `begin_tx` opens tx 7 and `reply` answers the rest.
fn recording<'a>(
    seen: &'a mut Vec<(String, Value)>,
    reply: impl Fn(&str) -> Value + 'a,
) -> impl FnMut(&str, Value) -> ToolResponse + 'a {
    move |tool, params| {
        seen.push((tool.to_owned(), params));
        match tool {
            "begin_tx" => mock_reply(json!({"tx_id": 7})),
            "abort" => mock_reply(json!({"aborted": true})),
            other => mock_reply(reply(other)),
        }
    }
}

#[test]
fn move_routes_dry_run_to_the_plan_tool_and_validates_move_items() {
    let moves = json!([{"from_path": "a.md", "to_path": "b/a.md"}]);
    let mut seen = Vec::new();
    let planned = successful(run(
        &json!({"steps": [{"op": "move", "moves": moves, "dry_run": true}]}),
        recording(&mut seen, |_| json!({"staged": false})),
    ));
    assert_eq!(planned["steps"][0]["result"]["staged"], false);
    assert_eq!(planned["tx_alive"], true);
    // `plan_move_containers` has no `dry_run` field: routing implies it.
    assert_eq!(
        seen[1],
        (
            "plan_move_containers".into(),
            json!({"tx_id": 7, "moves": moves})
        )
    );

    let mut seen = Vec::new();
    successful(run(
        &json!({"steps": [
            {"op": "move", "moves": moves, "dry_run": false},
            {"op": "move", "moves": moves},
            {"op": "move", "symbol_id": "sym_example", "container_id": "ctr_example"},
        ]}),
        recording(&mut seen, |_| json!({})),
    ));
    assert_eq!(
        seen[1],
        (
            "move_containers".into(),
            json!({"tx_id": 7, "moves": moves, "dry_run": false})
        )
    );
    assert_eq!(
        seen[2],
        (
            "move_containers".into(),
            json!({"tx_id": 7, "moves": moves})
        )
    );

    assert_eq!(
        seen[3],
        (
            "move_symbol".into(),
            json!({"tx_id": 7, "symbol_id": "sym_example", "container_id": "ctr_example", "validate": false})
        )
    );

    for bad in [
        json!({"op": "move", "moves": moves, "dry_run": "yes"}),
        json!({"op": "move", "moves": [{"from_path": "a.md"}]}),
        json!({"op": "move", "moves": [{"from_path": "a.md", "to_path": 3}]}),
        json!({"op": "move", "moves": ["a.md"]}),
        json!({"op": "move", "moves": []}),
        json!({"op": "move"}),
    ] {
        let mut seen = Vec::new();
        let reply = run(
            &json!({"steps": [bad]}),
            recording(&mut seen, |_| json!({})),
        );
        assert!(!reply.ok, "{bad}");
        assert_eq!(reply.result["error"]["code"], "invalid_arguments", "{bad}");
        assert!(
            seen.iter().all(|(tool, _)| !tool.contains("move")),
            "{bad}: {seen:?}"
        );
    }
}

#[test]
fn preview_keeps_a_tx_that_would_not_commit_alive() {
    let mut seen = Vec::new();
    let previewed = successful(run(
        &json!({"steps": [
            {"op": "edit", "target": "sym", "body": "new"},
            {"op": "preview"},
        ]}),
        recording(&mut seen, |tool| match tool {
            "preview_tx" => json!({"would_commit": false, "diagnostics": [{"message": "x"}]}),
            _ => json!({"staged": true}),
        }),
    ));
    assert_eq!(previewed["steps"][1]["result"]["would_commit"], false);
    assert_eq!(previewed["tx_alive"], true);
    assert_eq!(previewed["tx_id"], 7);
    assert_eq!(seen[2], ("preview_tx".into(), json!({"tx_id": 7})));
    assert!(seen.iter().all(|(tool, _)| tool != "abort"), "{seen:?}");

    // Against the real server: preview after a staged edit is a dry run of the same tx.
    let (mut server, mut store) = fixture(false);
    let result = successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({"steps": [
            {"op": "edit", "target": "target.txt::down", "old": "initial", "new": "previewed"},
            {"op": "preview"},
        ]}),
    ));
    let preview = &result["steps"][1]["result"];
    assert!(preview["would_commit"].is_boolean(), "{preview}");
    assert_eq!(preview["tx_id"], result["tx_id"]);
    assert_eq!(result["tx_alive"], true);
    let tx_id = result["tx_id"].clone();
    successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({"tx": {"tx_id": tx_id}, "steps": [{"op": "commit", "message": "After preview"}]}),
    ));
}

#[test]
fn impacted_selects_on_a_ref_or_inside_the_tx_and_emits_handles() {
    let plan = |_: &str| {
        json!({
            "tests": [{"symbol_id": "sym_test", "name": "t", "path": "tests/t.rs", "filters": ["t"]}],
            "visited_symbols": 2, "fallback_to_full": false,
        })
    };
    let mut seen = Vec::new();
    let on_ref = successful(run(
        &json!({"tx": {"ref": "feature"}, "steps": [
            {"op": "impacted", "target": "sym_a"},
            {"op": "impacted", "targets": ["sym_a", "sym_b"]},
        ]}),
        recording(&mut seen, plan),
    ));
    assert_eq!(
        seen,
        [
            (
                "find_impacted_tests".into(),
                json!({"symbol_ids": ["sym_a"], "ref": "feature"})
            ),
            (
                "find_impacted_tests".into(),
                json!({"symbol_ids": ["sym_a", "sym_b"], "ref": "feature"})
            ),
        ]
    );
    let first = &on_ref["steps"][0]["result"];
    assert_eq!(first["tests"][0]["handle"], "@s1");
    assert_eq!(first["symbol_ids"], json!(["sym_test"]));
    assert_eq!(first["paths"], json!(["tests/t.rs"]));
    assert_eq!(on_ref["tx_alive"], false);

    let mut seen = Vec::new();
    let in_tx = successful(run(
        &json!({"steps": [
            {"op": "edit", "target": "sym_a", "body": "new"},
            {"op": "impacted"},
        ]}),
        recording(&mut seen, plan),
    ));
    assert_eq!(seen[2], ("find_impacted_tests".into(), json!({"tx_id": 7})));
    assert_eq!(in_tx["steps"][1]["result"]["tests"][0]["handle"], "@s1");
    assert_eq!(in_tx["tx_alive"], true);

    for steps in [
        json!([{"op": "impacted"}]),
        json!([{"op": "impacted", "targets": []}]),
    ] {
        let reply = run(&json!({"steps": steps}), |tool, _| {
            panic!("unexpected {tool}")
        });
        assert_eq!(
            reply.result["error"]["code"], "invalid_arguments",
            "{steps}"
        );
    }

    // Against the real server: a committed ref with a selector target.
    let (mut server, mut store) = fixture(false);
    let result = successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({"steps": [{"op": "impacted", "target": "target.txt::down"}]}),
    ));
    let plan = &result["steps"][0]["result"];
    assert!(plan["tests"].is_array(), "{plan}");
    assert!(
        plan["symbol_ids"].is_array() && plan["paths"].is_array(),
        "{plan}"
    );
    assert_eq!(result["tx_alive"], false);
}

#[test]
fn export_git_projects_the_active_ref_without_a_transaction() {
    let mut seen = Vec::new();
    successful(run(
        &json!({"tx": {"ref": "feature"}, "steps": [
            {"op": "export_git", "out_dir": "/tmp/out", "surgical": true},
        ]}),
        recording(&mut seen, |_| json!({"files_written": 1})),
    ));
    assert_eq!(
        seen,
        [(
            "export_git".into(),
            json!({"out_dir": "/tmp/out", "surgical": true, "ref": "feature"})
        )]
    );
    let reply = run(&json!({"steps": [{"op": "export_git"}]}), |tool, _| {
        panic!("unexpected {tool}")
    });
    assert_eq!(reply.result["error"]["code"], "invalid_arguments");
}

#[cfg(test)]
mod hosted_queue_tests {
    use super::*;

    fn hosted(params: &Value, dispatch: impl FnMut(&str, Value) -> ToolResponse) -> ToolResponse {
        run_hosted(params, &mut SgpSessionState::default(), dispatch)
    }

    fn reply(ok: bool, result: Value) -> ToolResponse {
        ToolResponse {
            ok,
            warnings: WarningDelivery::default(),
            result,
        }
    }

    #[test]
    fn queue_admission_defers_commit_without_aborting_staged_edits() {
        let response = hosted(
            &json!({
                "tx": {"tx_id": 7},
                "steps": [
                    {"op": "edit", "target": "sym_demo", "old": "old", "new": "new"},
                    {"op": "test", "command": "cargo", "args": ["test"]},
                    {"op": "commit"}
                ]
            }),
            |tool, args| match tool {
                "replace_in_symbol" => reply(true, json!({"staged": true})),
                "run_tests" => {
                    assert_eq!(args["queue_on_busy"], true);
                    assert_eq!(args["tx_id"], 7);
                    reply(
                        true,
                        json!({"status": "queued", "job_id": "job-7", "tx_id": 7}),
                    )
                }
                unexpected => panic!("queued pipeline dispatched {unexpected}"),
            },
        );
        assert!(response.ok, "{:?}", response.result);
        assert_eq!(response.result["tx_id"], 7);
        assert_eq!(response.result["steps"].as_array().map(Vec::len), Some(2));
        assert_eq!(response.result["test_barrier"]["status"], "queued");
        assert_eq!(response.result["test_barrier"]["remaining_steps"], 1);
    }

    #[test]
    fn status_allows_commit_only_after_a_passing_result() {
        for status in ["running", "failed", "passed"] {
            let mut committed = false;
            let response = hosted(
                &json!({
                    "tx": {"tx_id": 7},
                    "steps": [
                        {"op": "test_status", "job_id": "job-7", "wait_ms": 100},
                        {"op": "commit"}
                    ]
                }),
                |tool, args| match tool {
                    "test_status" => {
                        assert_eq!(args["job_id"], "job-7");
                        assert_eq!(args["wait_ms"], 100);
                        reply(
                            true,
                            json!({"status": status, "job_id": "job-7", "tx_id": 7}),
                        )
                    }
                    "commit" => {
                        committed = true;
                        reply(true, json!({"commit_id": "c1"}))
                    }
                    unexpected => panic!("polling dispatched {unexpected}"),
                },
            );
            assert!(response.ok, "{:?}", response.result);
            assert_eq!(committed, status == "passed");
            assert_eq!(response.result["tx_alive"], status != "passed");
        }
    }

    #[test]
    fn pending_commit_error_keeps_staged_edits_without_opt_in() {
        let response = hosted(
            &json!({"tx": {"tx_id": 7}, "steps": [{"op": "commit"}]}),
            |tool, _| {
                assert_eq!(tool, "commit");
                reply(false, json!({"code": "test_pending", "job_id": "job-7"}))
            },
        );
        assert!(!response.ok);
        assert_eq!(response.result["error"]["code"], "test_pending");
        assert_eq!(response.result["tx_id"], 7);
        assert_eq!(response.result["tx_alive"], true);
    }

    #[test]
    fn a_missing_job_does_not_discard_the_staged_transaction() {
        let response = hosted(
            &json!({
                "tx": {"tx_id": 7},
                "steps": [{"op": "test_status", "job_id": "missing"}]
            }),
            |tool, _| {
                assert_eq!(tool, "test_status");
                reply(false, json!({"code": "test_job_not_found"}))
            },
        );
        assert!(!response.ok);
        assert_eq!(response.result["error"]["code"], "test_job_not_found");
        assert_eq!(response.result["tx_id"], 7);
    }

    #[test]
    fn stdio_tests_use_the_existing_synchronous_dispatch() {
        let response = run(
            &json!({
                "tx": {"tx_id": 7},
                "steps": [{"op": "test", "command": "cargo", "args": ["test"]}]
            }),
            |tool, args| {
                assert_eq!(tool, "run_tests");
                assert!(args.get("queue_on_busy").is_none());
                reply(true, json!({"passed": true}))
            },
        );
        assert!(response.ok, "{:?}", response.result);
    }

    #[test]
    fn invalid_pipeline_layout_leaves_a_staged_transaction_untouched() {
        let response = hosted(
            &json!({
                "tx": {"tx_id": 7},
                "steps": [
                    {"op": "test", "id": "same", "command": "cargo", "args": ["test"]},
                    {"op": "commit", "id": "same"}
                ]
            }),
            |tool, _| panic!("invalid pipeline dispatched {tool}"),
        );
        assert!(!response.ok);
        assert_eq!(response.result["error"]["step_index"], 1);
        assert_eq!(response.result["tx_id"], 7);
    }

    #[test]
    fn list_limits_paths_before_exposing_bindings() {
        let response = run(
            &json!({"steps": [{"op": "list", "paths_only": true, "limit": 1}]}),
            |tool, params| {
                assert_eq!(tool, "list_containers");
                assert!(params.get("limit").is_none());
                reply(true, json!({"containers": ["a.rs", "b.rs"]}))
            },
        );
        assert!(response.ok, "{:?}", response.result);
        let list = &response.result["steps"][0]["result"];
        assert_eq!(list["paths"], json!(["a.rs"]));
        assert_eq!(list["truncated"], true);
    }

    #[test]
    fn list_defaults_to_500_without_prefix_unlimited_with_prefix_and_honors_explicit_limit() {
        let default_reply = run(&json!({"steps": [{"op": "list"}]}), |tool, params| {
            assert_eq!(tool, "list_containers");
            assert_eq!(params["inventory"], json!(true));
            assert_eq!(params["limit"], json!(500));
            reply(
                true,
                json!({"containers": [{"path": "a.rs"}], "returned": 1, "total": 1, "truncated": false}),
            )
        });
        assert!(default_reply.ok, "{:?}", default_reply.result);

        let prefixed_reply = run(
            &json!({"steps": [{"op": "list", "prefix": "frontend/"}]}),
            |tool, params| {
                assert_eq!(tool, "list_containers");
                assert_eq!(params["inventory"], json!(true));
                assert!(
                    params.get("limit").is_none(),
                    "prefixed list should not cap at 500: {params}"
                );
                reply(
                    true,
                    json!({"containers": [{"path": "frontend/a.sal"}], "returned": 1, "total": 1, "truncated": false}),
                )
            },
        );
        assert!(prefixed_reply.ok, "{:?}", prefixed_reply.result);

        let explicit_reply = run(
            &json!({"steps": [{"op": "list", "prefix": "frontend/", "limit": 1}]}),
            |tool, params| {
                assert_eq!(tool, "list_containers");
                assert_eq!(params["limit"], json!(1));
                reply(
                    true,
                    json!({"containers": [{"path": "frontend/a.sal"}], "returned": 1, "total": 5, "truncated": true}),
                )
            },
        );
        assert!(explicit_reply.ok, "{:?}", explicit_reply.result);
        let step = &explicit_reply.result["steps"][0]["result"];
        assert_eq!(step["returned"], 1);
        assert_eq!(step["total"], 5);
        assert_eq!(step["truncated"], true);
    }

    #[test]
    fn only_shell_free_cargo_tests_are_suite_fallbacks() {
        assert_eq!(
            cargo_suite_fallback("cargo test -p sace-sgp"),
            Some(vec!["cargo", "test", "-p", "sace-sgp"])
        );
        assert!(cargo_suite_fallback("cargo test; echo wrong").is_none());
        assert!(cargo_suite_fallback("cargo build").is_none());
        assert!(cargo_suite_fallback("release suite").is_none());
    }

    #[test]
    fn handles_survive_the_hosted_test_barrier() {
        let mut session = SgpSessionState::default();
        let queued = run_hosted(
            &json!({"tx": {"tx_id": 7}, "steps": [
                {"op": "read", "target": "sym_demo"},
                {"op": "test", "cmd": "cargo test"},
                {"op": "commit"}
            ]}),
            &mut session,
            |tool, _| match tool {
                "read_symbols" => reply(
                    true,
                    json!({"symbols": [
                        {"symbol": {"symbol_id": "sym_demo"}}
                    ]}),
                ),
                "run_tests" => reply(
                    true,
                    json!({
                        "status": "queued", "job_id": "job-7", "tx_id": 7
                    }),
                ),
                unexpected => panic!("queued pipeline dispatched {unexpected}"),
            },
        );
        assert!(queued.ok, "{:?}", queued.result);
        assert_eq!(queued.result["test_barrier"]["job_id"], "job-7");
        let handle = &queued.result["steps"][0]["result"]["symbols"][0]["symbol"]["handle"];
        assert_eq!(handle.as_str(), Some("@s1"));

        let resumed = run_hosted(
            &json!({"tx": {"tx_id": 7}, "steps": [
                {"op": "test_status", "job_id": "job-7"},
                {"op": "read", "target": handle},
                {"op": "commit"}
            ]}),
            &mut session,
            |tool, args| match tool {
                "test_status" => reply(
                    true,
                    json!({
                        "status": "passed", "job_id": "job-7", "tx_id": 7
                    }),
                ),
                "read_symbols" => {
                    assert_eq!(args["symbol_ids"], json!(["sym_demo"]));
                    reply(true, json!({"symbols": []}))
                }
                "commit" => reply(true, json!({"commit_id": "c1"})),
                unexpected => panic!("resuming dispatched {unexpected}"),
            },
        );
        assert!(resumed.ok, "{:?}", resumed.result);
        assert_eq!(resumed.result["tx_alive"], false);
    }

    #[test]
    fn transient_backpressure_errors_never_auto_abort_staged_tx() {
        let cases = [
            (
                "budget_full",
                json!({
                    "code": "budget_full",
                    "error": "heavy lane memory budget exhausted",
                    "retry_after_secs": 2,
                    "http_status": 429,
                }),
                "budget_full",
                2_000_u64,
            ),
            (
                "pressure_red",
                json!({
                    "reason": "pressure_red",
                    "error": "host memory pressure red",
                    "retry_after_ms": 5_000,
                }),
                "pressure_red",
                5_000_u64,
            ),
            (
                "sqlite_busy",
                json!({
                    "error": "SQLITE_BUSY: database is locked",
                }),
                "sqlite_busy",
                1_000_u64,
            ),
            (
                "http_503",
                json!({
                    "error": "service unavailable",
                    "http_status": 503,
                    "retry_after_ms": 1_500,
                }),
                "transient_backpressure",
                1_500_u64,
            ),
            (
                "http_429_nested_data",
                json!({
                    "error": {"message": "too many requests", "data": {"http_status": 429, "retry_after_secs": 3}},
                }),
                "transient_backpressure",
                3_000_u64,
            ),
        ];

        for (label, err_detail, expected_code, expected_retry_ms) in cases {
            let mut aborted = false;
            let response = hosted(
                &json!({
                    "tx": {"tx_id": 42, "auto_abort_on_error": true},
                    "steps": [
                        {"op": "edit", "target": "sym_demo", "old": "old", "new": "new"},
                        {"op": "commit"}
                    ]
                }),
                |tool, _| match tool {
                    "replace_in_symbol" => reply(true, json!({"staged": true})),
                    "commit" => reply(false, err_detail.clone()),
                    "abort" => {
                        aborted = true;
                        reply(true, json!({"aborted": true}))
                    }
                    unexpected => panic!("{label}: unexpected tool {unexpected}"),
                },
            );
            assert!(!response.ok, "{label}: should report error");
            assert!(
                !aborted,
                "{label}: transient backpressure must never call abort"
            );
            assert_eq!(
                response.result["tx_alive"], true,
                "{label}: staged tx must survive transient backpressure"
            );
            assert_eq!(response.result["tx_id"], 42, "{label}: tx_id must remain");
            assert_eq!(
                response.result["error"]["code"], expected_code,
                "{label}: unexpected error code: {:?}",
                response.result["error"]
            );
            assert_eq!(
                response.result["error"]["retryable"], true,
                "{label}: must mark retryable"
            );
            assert_eq!(
                response.result["error"]["retry_after_ms"], expected_retry_ms,
                "{label}: must report retry_after_ms"
            );
        }
    }

    #[test]
    fn real_validation_and_syntax_errors_still_respect_auto_abort_on_error() {
        for (label, err_detail) in [
            (
                "syntax_error",
                json!({"error": "syntax error: expected `;` at line 4"}),
            ),
            (
                "validation_error",
                json!({"code": "validation_error", "error": "invalid symbol body"}),
            ),
        ] {
            let mut aborted = false;
            let response = hosted(
                &json!({
                    "tx": {"tx_id": 99, "auto_abort_on_error": true},
                    "steps": [
                        {"op": "edit", "target": "sym_demo", "old": "old", "new": "new"},
                    ]
                }),
                |tool, _| match tool {
                    "replace_in_symbol" => reply(false, err_detail.clone()),
                    "abort" => {
                        aborted = true;
                        reply(true, json!({"aborted": true}))
                    }
                    unexpected => panic!("{label}: unexpected tool {unexpected}"),
                },
            );
            assert!(!response.ok, "{label}: should fail");
            assert!(aborted, "{label}: real error must still auto-abort");
            assert_eq!(response.result["tx_alive"], false, "{label}: tx aborted");
            assert!(
                response.result["error"].get("retry_after_ms").is_none(),
                "{label}: real error should not carry retry_after_ms"
            );
        }
    }
}

#[cfg(test)]
mod additional_properties_tests {
    use super::value_matches;
    use serde_json::json;

    /// #296: `additionalProperties: false` on a NESTED object refuses an undeclared (typoed)
    /// key instead of silently accepting and then ignoring it.
    #[test]
    fn nested_additional_properties_false_refuses_a_typoed_key() {
        let schema = json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "tx": {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "ref": { "type": "string" },
                        "auto_rebase": { "type": "boolean" }
                    }
                }
            }
        });
        assert!(value_matches(
            &json!({ "tx": { "ref": "main", "auto_rebase": true } }),
            &schema
        ));
        assert!(
            !value_matches(
                &json!({ "tx": { "ref": "main", "auto_rebsae": true } }),
                &schema
            ),
            "a typoed nested key must fail validation"
        );
        assert!(
            !value_matches(&json!({ "tx": { "ref": "main" }, "stpes": [] }), &schema),
            "a typoed top-level key must fail validation"
        );
    }

    /// Objects without `additionalProperties: false` keep accepting extra keys; a schema-valued
    /// `additionalProperties` (free-form maps) validates each extra value.
    #[test]
    fn open_objects_and_typed_free_form_maps_keep_their_shape() {
        let open = json!({
            "type": "object",
            "properties": { "name": { "type": "string" } }
        });
        assert!(value_matches(&json!({ "name": "x", "extra": 1 }), &open));
        let map = json!({
            "type": "object",
            "additionalProperties": { "type": "string" }
        });
        assert!(value_matches(&json!({ "a": "x", "b": "y" }), &map));
        assert!(!value_matches(&json!({ "a": 1 }), &map));
        let free = json!({ "type": "object", "additionalProperties": true });
        assert!(value_matches(&json!({ "anything": [1, 2] }), &free));
    }
}

#[cfg(test)]
mod zero_arg_test_regression {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_op_allows_zero_args_for_zero_config_discovery() {
        let mut seen = Vec::new();
        let reply = run(&json!({"steps": [{"op": "test"}]}), |tool, args| {
            seen.push((tool.to_string(), args));
            ToolResponse {
                ok: true,
                result: json!({"passed": true}),
                warnings: WarningDelivery::default(),
            }
        });
        assert!(reply.ok, "{reply:?}");
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "run_tests");
    }
}

#[cfg(test)]
mod red_team_backpressure_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn overloaded_rpc_with_data_preserves_tx_and_retry_after_secs() {
        let mut aborted = false;
        let reply = run(
            &json!({
                "tx": {"auto_abort_on_error": true},
                "steps": [
                    {"op": "commit", "message": "test"}
                ]
            }),
            |tool, _args| match tool {
                "begin_tx" => ToolResponse {
                    ok: true,
                    result: json!({"tx_id": 7}),
                    warnings: WarningDelivery::default(),
                },
                "commit" => ToolResponse {
                    ok: false,
                    result: json!({
                        "code": "no_free_compile_slot",
                        "error": {
                            "code": -32004,
                            "message": "compile lane over its memory budget (no_free_compile_slot); retry after 3s",
                            "data": {"reason": "no_free_compile_slot", "retry_after_secs": 3, "http_status": 429}
                        }
                    }),
                    warnings: WarningDelivery::default(),
                },
                "abort" => {
                    aborted = true;
                    ToolResponse {
                        ok: true,
                        result: json!({}),
                        warnings: WarningDelivery::default(),
                    }
                }
                _ => ToolResponse {
                    ok: true,
                    result: json!({}),
                    warnings: WarningDelivery::default(),
                },
            },
        );
        assert!(!reply.ok);
        assert!(!aborted, "no_free_compile_slot must never abort staged tx");
        assert_eq!(reply.result["tx_alive"], json!(true));
        assert_eq!(reply.result["error"]["retryable"], json!(true));
        assert_eq!(reply.result["error"]["retry_after_ms"], json!(3000));
    }

    #[test]
    fn compiler_diagnostics_quoting_budget_full_are_not_misclassified_as_backpressure() {
        let mut aborted = false;
        let reply = run(
            &json!({
                "tx": {"auto_abort_on_error": true},
                "steps": [
                    {"op": "commit", "message": "bad syntax"}
                ]
            }),
            |tool, _args| match tool {
                "begin_tx" => ToolResponse {
                    ok: true,
                    result: json!({"tx_id": 8}),
                    warnings: WarningDelivery::default(),
                },
                "commit" => ToolResponse {
                    ok: false,
                    result: json!({
                        "error": "type mismatch near `budget_full` in sgp.rs",
                        "diagnostics": [{"message": "expected u64, found &str near budget_full"}]
                    }),
                    warnings: WarningDelivery::default(),
                },
                "abort" => {
                    aborted = true;
                    ToolResponse {
                        ok: true,
                        result: json!({}),
                        warnings: WarningDelivery::default(),
                    }
                }
                _ => ToolResponse {
                    ok: true,
                    result: json!({}),
                    warnings: WarningDelivery::default(),
                },
            },
        );
        assert!(!reply.ok);
        assert!(
            aborted,
            "real compiler diagnostic quoting budget_full must still auto-abort"
        );
        assert_eq!(reply.result["tx_alive"], json!(false));
        assert_eq!(reply.result["error"]["code"], json!("step_failed"));
    }
}

#[cfg(test)]
mod target_resolution_314_tests {
    use super::{run, run_with_session};
    use crate::ToolResponse;
    use crate::sgp_session::SgpSessionState;
    use sace_engine::WarningDelivery;
    use serde_json::{Value, json};

    fn ok(result: Value) -> ToolResponse {
        ToolResponse {
            ok: true,
            warnings: WarningDelivery::default(),
            result,
        }
    }

    #[test]
    fn resolves_nested_mod_impl_suffix_and_raw_impl_selectors() {
        let outline = json!([
            {"symbol_id": "sym_impl", "kind": "impl", "namespace": "impl", "name": "impl_Engine"},
            {"symbol_id": "sym_tests", "kind": "mod", "namespace": "mod", "name": "tests"},
            {"symbol_id": "sym_qual", "kind": "function", "namespace": "value", "name": "Widget::render"},
            {"symbol_id": "sym_child", "kind": "function", "namespace": "value", "name": "boot"},
        ]);
        let mock = |tool: &str, params: Value| match tool {
            "read_container" => ok(json!({"outline": outline})),
            "read_symbols" => {
                let ids = params["symbol_ids"].as_array().expect("symbol_ids");
                let rows: Vec<_> = ids
                    .iter()
                    .map(|id| match id.as_str().unwrap_or_default() {
                        "sym_impl" => json!({"symbol": {
                            "symbol_id": "sym_impl",
                            "body": "impl Engine {\n    pub fn execute_plan(&self) {}\n}",
                            "alive": true,
                        }}),
                        "sym_tests" => json!({"symbol": {
                            "symbol_id": "sym_tests",
                            "body": "#[cfg(test)]\nmod tests {\n    #[test]\n    fn nested_regression() {}\n}",
                            "alive": true,
                        }}),
                        "sym_child" => json!({"symbol": {
                            "symbol_id": "sym_child",
                            "parent_id": "sym_impl",
                            "body": "fn boot() {}",
                            "alive": true,
                        }}),
                        other => json!({"symbol": {
                            "symbol_id": other,
                            "body": "fn other() {}",
                            "alive": true,
                        }}),
                    })
                    .collect();
                ok(json!({"symbols": rows}))
            }
            other => panic!("unexpected {other}"),
        };

        for (selector, expected_id) in [
            ("src/lib.rs::Engine", "sym_impl"),
            ("src/lib.rs::impl_Engine::boot", "sym_child"),
            ("src/lib.rs::Engine::execute_plan", "sym_impl"),
            ("src/lib.rs::execute_plan", "sym_impl"),
            ("src/lib.rs::tests::nested_regression", "sym_tests"),
            ("src/lib.rs::nested_regression", "sym_tests"),
            ("src/lib.rs::Widget::render", "sym_qual"),
            ("src/lib.rs::render", "sym_qual"),
        ] {
            let reply = run(
                &json!({"steps": [{"op": "read", "target": selector}]}),
                mock,
            );
            assert!(reply.ok, "{selector}: {}", reply.result);
            assert_eq!(
                reply.result["steps"][0]["result"]["symbol_ids"],
                json!([expected_id]),
                "{selector}"
            );
        }
    }

    #[test]
    fn enclosing_body_resolution_fails_closed_when_ambiguous() {
        let outline = json!([
            {"symbol_id": "sym_mod_a", "kind": "mod", "namespace": "mod", "name": "mod_a"},
            {"symbol_id": "sym_mod_b", "kind": "mod", "namespace": "mod", "name": "mod_b"},
        ]);
        let mut session = SgpSessionState::default();
        let mock = |tool: &str, params: Value| match tool {
            "read_container" => ok(json!({"outline": outline})),
            "read_symbols" => {
                let ids = params["symbol_ids"].as_array().expect("symbol_ids");
                let rows: Vec<_> = ids
                    .iter()
                    .map(|id| {
                        json!({"symbol": {
                            "symbol_id": id,
                            "body": "mod m { fn shared_helper() {} }",
                            "alive": true,
                        }})
                    })
                    .collect();
                ok(json!({"symbols": rows}))
            }
            other => panic!("unexpected {other}"),
        };
        let err = run_with_session(
            &json!({"steps": [{"op": "read", "target": "src/lib.rs::shared_helper"}]}),
            &mut session,
            mock,
        );
        assert!(!err.ok);
        assert_eq!(err.result["error"]["code"], "ambiguous_target");
        let hint = err.result["error"]["fix_hint"].as_str().expect("fix_hint");
        assert!(hint.contains("@s1") && hint.contains("@s2"), "{hint}");
        // Live handles minted in the error work immediately on the next step.
        let follow_up = run_with_session(
            &json!({"steps": [{"op": "read", "target": "@s2"}]}),
            &mut session,
            mock,
        );
        assert!(follow_up.ok, "{}", follow_up.result);
        assert_eq!(
            follow_up.result["steps"][0]["result"]["symbol_ids"],
            json!(["sym_mod_b"])
        );
    }

    #[test]
    fn container_scoped_edit_accepts_path_in_target_and_fails_closed_with_live_handles() {
        let outline = json!([
            {"symbol_id": "sym_a", "kind": "function", "namespace": "value", "name": "alpha"},
            {"symbol_id": "sym_b", "kind": "function", "namespace": "value", "name": "beta"},
        ]);
        let mut session = SgpSessionState::default();
        let mock = |tool: &str, params: Value| match tool {
            "begin_tx" => ok(json!({"tx_id": 11})),
            "read_container" => ok(json!({"outline": outline})),
            "read_symbols" => ok(json!({"symbols": [
                {"symbol": {"symbol_id": "sym_a", "body": "fn alpha() { shared(); unique_a(); }", "alive": true}},
                {"symbol": {"symbol_id": "sym_b", "body": "fn beta() { shared(); unique_b(); }", "alive": true}},
            ]})),
            "replace_in_symbol" => ok(json!({
                "symbol_id": params["symbol_id"],
                "staged": true,
            })),
            "abort" => ok(json!({})),
            other => panic!("unexpected {other}"),
        };

        // Unique old text using `target: "src/lib.rs"` resolves directly to `sym_b`.
        let unique = run_with_session(
            &json!({"steps": [{"op": "edit", "target": "src/lib.rs", "old": "unique_b()", "new": "updated_b()"}]}),
            &mut session,
            mock,
        );
        assert!(unique.ok, "{}", unique.result);
        assert_eq!(
            unique.result["steps"][0]["result"]["routed_symbol_id"],
            "sym_b"
        );

        // Non-unique old text fails closed with minted live handles in detail + fix_hint.
        let mut session2 = SgpSessionState::default();
        let ambig = run_with_session(
            &json!({"steps": [{"op": "edit", "path": "src/lib.rs", "old": "shared()", "new": "next()"}]}),
            &mut session2,
            mock,
        );
        assert!(!ambig.ok);
        assert_eq!(ambig.result["error"]["code"], "ambiguous_edit_target");
        let hint = ambig.result["error"]["fix_hint"]
            .as_str()
            .expect("fix_hint");
        assert!(hint.contains("@s1") && hint.contains("@s2"), "{hint}");
        let retry = run_with_session(
            &json!({"steps": [{"op": "edit", "target": "@s1", "old": "shared()", "new": "next()"}]}),
            &mut session2,
            mock,
        );
        assert!(retry.ok, "{}", retry.result);
        assert_eq!(retry.result["steps"][0]["result"]["symbol_id"], "sym_a");
    }

    #[test]
    fn target_not_found_mints_top_five_live_handles_even_with_zero_fuzzy_matches() {
        let outline: Vec<_> = (1..=7)
            .map(|idx| {
                json!({
                    "symbol_id": format!("sym_{idx}"),
                    "kind": "function",
                    "namespace": "value",
                    "name": format!("handler_{idx}"),
                })
            })
            .collect();
        let mut session = SgpSessionState::default();
        let mock = |tool: &str, params: Value| match tool {
            "read_container" => ok(json!({"outline": outline})),
            "read_symbols" => {
                let ids = params["symbol_ids"].as_array().expect("symbol_ids");
                let rows: Vec<_> = ids
                    .iter()
                    .map(|id| json!({"symbol": {"symbol_id": id, "body": "fn x() {}", "alive": true}}))
                    .collect();
                ok(json!({"symbols": rows}))
            }
            other => panic!("unexpected {other}"),
        };

        let miss = run_with_session(
            &json!({"steps": [{"op": "read", "target": "src/lib.rs::zzzz_totally_unrelated"}]}),
            &mut session,
            mock,
        );
        assert!(!miss.ok);
        assert_eq!(miss.result["error"]["code"], "target_not_found");
        let suggestions = miss.result["error"]["detail"]["suggestions"]
            .as_array()
            .expect("suggestions");
        assert_eq!(suggestions.len(), 5);
        assert_eq!(suggestions[0]["handle"], "@s1");
        assert_eq!(suggestions[4]["handle"], "@s5");
        let hint = miss.result["error"]["fix_hint"].as_str().expect("fix_hint");
        assert!(
            hint.contains("@s1 (src/lib.rs::value::handler_1)"),
            "{hint}"
        );
        assert!(hint.contains("sgp read @s1"), "{hint}");

        // Immediately reading `@s1` on the same session succeeds with zero extra search.
        let direct = run_with_session(
            &json!({"steps": [{"op": "read", "target": "@s1"}]}),
            &mut session,
            mock,
        );
        assert!(direct.ok, "{}", direct.result);
        assert_eq!(
            direct.result["steps"][0]["result"]["symbol_ids"],
            json!(["sym_1"])
        );
    }

    #[test]
    fn add_inventory_stats_omits_physical_lines_when_projection_fails() {
        use sace_engine::{CompatClass, LanguageAdapter, MemoryStore, ObjectStore, SoundnessMode};
        use sace_model::{
            Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
            SymbolVersion,
        };
        use std::collections::{BTreeMap, BTreeSet};

        struct RejectProjectAdapter;
        impl LanguageAdapter for RejectProjectAdapter {
            fn language(&self) -> &'static str {
                "reject"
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
            fn classify_compat(&self, _: &Contract, _: &Contract) -> CompatClass {
                CompatClass::Identical
            }
            fn impacted(&self, _: &Snapshot, _: &SymbolId) -> BTreeSet<SymbolId> {
                BTreeSet::new()
            }
            fn validate_scoped(
                &self,
                _: &Snapshot,
                _: &BTreeSet<SymbolId>,
            ) -> Result<(), Vec<Diagnostic>> {
                Ok(())
            }
            fn project_container(
                &self,
                _: &Snapshot,
                _: &ContainerId,
            ) -> Result<ProjectedContainer, String> {
                Err("unsupported language".into())
            }
        }

        let mut store = MemoryStore::new();
        let mut snap = Snapshot::default();
        let mut ctr = Container::new("ctr_1", "unknown-lang", "file", "notes/custom.xyz", false);
        ctr.members = vec!["sym_1".into(), "sym_2".into()];
        ctr.rehash();
        snap.containers.insert("ctr_1".into(), ctr.clone());
        let mk = |id: &str, kind: &str| SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "unknown-lang".into(),
            kind: kind.into(),
            display_name: id.into(),
            namespace: "value".into(),
            container_id: "ctr_1".into(),
            parent_id: None,
            visibility: "public".into(),
            body: "x".into(),
            doc: String::new(),
            contract: Contract::new("unknown-lang", ""),
            refs: BTreeSet::new(),
            order_rank: 1,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 1,
            source_line: None,
        };
        snap.symbols.insert("sym_1".into(), mk("sym_1", "function"));
        snap.symbols.insert("sym_2".into(), mk("sym_2", "trivia"));
        snap.snapshot_id = "inv-snap".into();
        let snap_id = store.put_snapshot(snap).expect("put snapshot");

        let mut item = json!({ "path": "notes/custom.xyz" });
        super::add_inventory_stats(&store, &RejectProjectAdapter, &snap_id, &ctr, &mut item)
            .expect("inventory stats must not fail when projection fails");
        assert_eq!(item["entries"], 2);
        assert_eq!(item["declarations"], 1);
        assert_eq!(item["synthetic"], 1);
        assert!(item.get("physical_lines").is_none());
    }

    #[test]
    fn count_results_is_bounded_and_sets_total_capped_above_scan_ceiling() {
        use sace_engine::{CompatClass, LanguageAdapter, MemoryStore, ObjectStore, SoundnessMode};
        use sace_model::{
            Commit, Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot,
            SymbolId, SymbolVersion,
        };
        use std::collections::{BTreeMap, BTreeSet};

        struct StubAdapter;
        impl LanguageAdapter for StubAdapter {
            fn language(&self) -> &'static str {
                "stub"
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
            fn classify_compat(&self, _: &Contract, _: &Contract) -> CompatClass {
                CompatClass::Identical
            }
            fn impacted(&self, _: &Snapshot, _: &SymbolId) -> BTreeSet<SymbolId> {
                BTreeSet::new()
            }
            fn validate_scoped(
                &self,
                _: &Snapshot,
                _: &BTreeSet<SymbolId>,
            ) -> Result<(), Vec<Diagnostic>> {
                Ok(())
            }
            fn project_container(
                &self,
                _: &Snapshot,
                _: &ContainerId,
            ) -> Result<ProjectedContainer, String> {
                Ok(ProjectedContainer {
                    files: BTreeMap::new(),
                    maps: BTreeMap::new(),
                })
            }
        }

        let mut store = MemoryStore::new();
        let mut snap = Snapshot::default();
        let mut members = Vec::new();
        for i in 0..520usize {
            let sid = format!("sym_{i:04}");
            members.push(sid.clone());
            snap.symbols.insert(
                sid.clone(),
                SymbolVersion {
                    symbol_id: sid,
                    alive: true,
                    language: "rust".into(),
                    kind: "function".into(),
                    display_name: format!("alpha_{i:04}"),
                    namespace: "value".into(),
                    container_id: "ctr_1".into(),
                    parent_id: None,
                    visibility: "public".into(),
                    body: format!("fn alpha_{i:04}() {{ /* needle */ }}"),
                    doc: String::new(),
                    contract: Contract::new("rust", ""),
                    refs: BTreeSet::new(),
                    order_rank: i as u64,
                    body_hash: String::new(),
                    version_hash: String::new(),
                    body_commit: String::new(),
                    meta_commit: String::new(),
                    last_commit: String::new(),
                    sym_ver: 1,
                    source_line: None,
                },
            );
        }
        let mut ctr = Container::new("ctr_1", "rust", "file", "src/lib.rs", false);
        ctr.members = members;
        ctr.rehash();
        snap.containers.insert("ctr_1".into(), ctr);
        snap.snapshot_id = "count-snap".into();
        let snap_id = store.put_snapshot(snap).expect("put snapshot");
        let commit = Commit::new(vec![], snap_id.clone(), "test", 0, BTreeSet::new());
        store.put_commit(commit.clone()).expect("commit");
        store.cas_ref("main", None, commit.commit_id).expect("ref");

        let mut server = crate::SgpServer::new(2, 16);
        let adapter = StubAdapter;
        let search_reply = server.handle(
            &mut store,
            &adapter,
            &crate::ToolRequest {
                tool: "search_symbols".into(),
                params: json!({ "query": "alpha_", "limit": 5, "count_results": true, "ref": "main" }),
                session_id: "test".into(),
            },
        );
        assert!(search_reply.ok, "{}", search_reply.result);
        assert_eq!(search_reply.result["returned"], 5);
        assert_eq!(search_reply.result["total"], 500);
        assert_eq!(search_reply.result["total_capped"], true);
        assert_eq!(search_reply.result["truncated"], true);

        let grep_reply = server.handle(
            &mut store,
            &adapter,
            &crate::ToolRequest {
                tool: "grep_graph".into(),
                params: json!({ "pattern": "needle", "limit": 5, "count_results": true, "ref": "main" }),
                session_id: "test".into(),
            },
        );
        assert!(grep_reply.ok, "{}", grep_reply.result);
        assert_eq!(grep_reply.result["returned"], 5);
        assert_eq!(grep_reply.result["total"], 500);
        assert_eq!(grep_reply.result["total_capped"], true);
        assert_eq!(grep_reply.result["truncated"], true);

        // Bare caller resolution must fail closed when candidate scan hits cap instead of
        // silently picking an incomplete subset or scanning unboundedly.
        let err = super::resolve_caller_name(
            &store,
            &snap_id,
            None,
            &json!({ "symbol_id": "alpha_", "resolve_name": true }),
        )
        .expect_err("capped scan must refuse");
        assert!(err.contains("too many symbols"), "{err}");
    }
}

mod auto_rebase;
mod delete_file;
mod stale_whole_file;
mod tx_retention;

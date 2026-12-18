//! A failed read-only probe or a timed-out test run must not discard an open transaction's
//! staged work (`auto_abort_on_error`), so the commit gate is decided by the latest run, not
//! by a transient or mistyped step. Genuine test failures and staging failures still abort.

use super::{call, fixture, successful};
use crate::ToolResponse;
use crate::sgp::run_hosted;
use crate::sgp_session::SgpSessionState;
use sace_engine::WarningDelivery;
use serde_json::{Value, json};

fn reply(ok: bool, result: Value) -> ToolResponse {
    ToolResponse {
        ok,
        warnings: WarningDelivery::default(),
        result,
    }
}

#[test]
fn failed_read_only_probes_keep_the_staged_tx_committable() {
    let (mut server, mut store) = fixture(false);
    let staged = successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({"steps": [{"op": "edit", "target": "sym_target", "body": "staged\n"}]}),
    ));
    let tx_id = staged["tx_id"].as_u64().expect("open tx");
    for (label, step) in [
        (
            "bad selector",
            json!({"op": "read", "target": "target.txt::no_such_symbol"}),
        ),
        (
            "unknown argument",
            json!({"op": "read", "target": "sym_target", "bogus": 1}),
        ),
        (
            "missing symbol",
            json!({"op": "read", "target": "sym_gone"}),
        ),
        ("bad search", json!({"op": "search"})),
        ("unknown op", json!({"op": "raed", "target": "sym_target"})),
    ] {
        let reply = call(
            &mut server,
            &mut store,
            "sgp",
            json!({"tx": {"tx_id": tx_id}, "steps": [step]}),
        );
        assert!(!reply.ok, "{label}: {}", reply.result);
        assert_eq!(reply.result["tx_alive"], true, "{label}: {}", reply.result);
        assert_eq!(reply.result["tx_id"], tx_id, "{label}");
        assert_eq!(server.commit_engine.active_tx_count(), 1, "{label}");
    }
    let previewed = successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({"tx": {"tx_id": tx_id}, "steps": [{"op": "preview"}]}),
    ));
    assert_eq!(
        previewed["steps"][0]["result"]["would_commit"], true,
        "{previewed}"
    );
    let committed = successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({"tx": {"tx_id": tx_id}, "steps": [{"op": "commit"}]}),
    ));
    assert_eq!(committed["tx_alive"], false);
    let read = successful(call(
        &mut server,
        &mut store,
        "read_symbol",
        json!({"symbol_id": "sym_target"}),
    ));
    assert_eq!(read["symbol"]["body"], "staged\n");
}

#[test]
fn a_probe_that_fails_before_anything_is_staged_still_cleans_up_its_own_tx() {
    let (mut server, mut store) = fixture(false);
    let reply = call(
        &mut server,
        &mut store,
        "sgp",
        json!({"steps": [
            {"op": "read", "target": "target.txt::no_such_symbol"},
            {"op": "edit", "target": "sym_target", "body": "never\n"},
        ]}),
    );
    assert!(!reply.ok);
    assert_eq!(reply.result["tx_alive"], false, "{}", reply.result);
    assert_eq!(server.commit_engine.active_tx_count(), 0);
}

#[test]
fn a_failed_staging_step_still_aborts_by_default() {
    let (mut server, mut store) = fixture(false);
    let staged = successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({"steps": [{"op": "edit", "target": "sym_target", "body": "staged\n"}]}),
    ));
    let tx_id = staged["tx_id"].as_u64().expect("open tx");
    let reply = call(
        &mut server,
        &mut store,
        "sgp",
        json!({"tx": {"tx_id": tx_id}, "steps": [
            {"op": "edit", "target": "sym_target", "bogus": 1, "body": "x\n"},
        ]}),
    );
    assert!(!reply.ok);
    assert_eq!(reply.result["tx_alive"], false, "{}", reply.result);
    assert_eq!(server.commit_engine.active_tx_count(), 0);
}

/// Drive `[test, commit]` on adopted tx 7 where `run_tests` returns `test`.
fn test_then_commit(test: &ToolResponse) -> (ToolResponse, bool, bool) {
    let (mut aborted, mut committed) = (false, false);
    let response = run_hosted(
        &json!({
            "tx": {"tx_id": 7},
            "steps": [
                {"op": "test", "suite": "rust"},
                {"op": "commit"},
            ]
        }),
        &mut SgpSessionState::default(),
        |tool, _| match tool {
            "run_tests" => test.clone(),
            "commit" => {
                committed = true;
                reply(true, json!({"commit_id": "c1"}))
            }
            "abort" => {
                aborted = true;
                reply(true, json!({"aborted": true}))
            }
            unexpected => panic!("unexpected tool {unexpected}"),
        },
    );
    (response, aborted, committed)
}

#[test]
fn a_timed_out_test_keeps_the_tx_until_a_later_run_passes() {
    let timed_out = reply(
        true,
        json!({"passed": false, "timed_out": true, "exit_code": -1}),
    );
    let (response, aborted, committed) = test_then_commit(&timed_out);
    assert!(!response.ok);
    assert_eq!(response.result["error"]["code"], "test_failed");
    assert!(!aborted, "a timeout is transient and must not abort");
    assert!(!committed, "a timed-out run still blocks this commit");
    assert_eq!(response.result["tx_alive"], true);
    assert_eq!(response.result["tx_id"], 7);

    let passed = reply(
        true,
        json!({"passed": true, "timed_out": false, "exit_code": 0}),
    );
    let (response, aborted, committed) = test_then_commit(&passed);
    assert!(response.ok, "{}", response.result);
    assert!(!aborted);
    assert!(committed, "the latest (passing) run clears the gate");
}

#[test]
fn a_test_that_could_not_run_keeps_the_tx() {
    let unknown_suite = reply(false, json!({"error": "no test suite `rsut` configured"}));
    let (response, aborted, committed) = test_then_commit(&unknown_suite);
    assert!(!response.ok);
    assert_eq!(response.result["error"]["code"], "unknown_test_suite");
    assert!(!aborted);
    assert!(!committed);
    assert_eq!(response.result["tx_alive"], true);
}

#[test]
fn a_genuine_test_failure_still_blocks_and_aborts_by_default() {
    let failed = reply(
        true,
        json!({"passed": false, "timed_out": false, "exit_code": 101}),
    );
    let (response, aborted, committed) = test_then_commit(&failed);
    assert!(!response.ok);
    assert_eq!(response.result["error"]["code"], "test_failed");
    assert!(
        aborted,
        "a real failure keeps its auto_abort_on_error semantics"
    );
    assert!(!committed);
    assert_eq!(response.result["tx_alive"], false);
}

/// Run `params` where every staging call succeeds but the pipeline-level `preview_tx`
/// validation fails; returns the response, whether `abort` ran and the tx `begin_tx` opened.
fn failing_deferred_validation(params: &Value) -> (ToolResponse, bool) {
    let mut aborted = false;
    let response = run_hosted(
        params,
        &mut SgpSessionState::default(),
        |tool, _| match tool {
            "begin_tx" => reply(true, json!({"tx_id": 43})),
            "preview_tx" => reply(
                false,
                json!({"code": "validation_error", "error": "invalid symbol body"}),
            ),
            "abort" => {
                aborted = true;
                reply(true, json!({"aborted": true}))
            }
            _ => reply(true, json!({"staged": true})),
        },
    );
    (response, aborted)
}

#[test]
fn a_failed_pipeline_validation_still_aborts_a_caller_supplied_tx() {
    let (response, aborted) = failing_deferred_validation(&json!({
        "tx": {"tx_id": 42, "auto_abort_on_error": true},
        "validate": true,
        "steps": [{"op": "edit", "target": "sym_target", "body": "broken\n"}],
    }));
    assert!(!response.ok);
    assert_eq!(
        response.result["error"]["op"], "validate",
        "{}",
        response.result
    );
    assert!(
        aborted,
        "a real validation failure keeps auto_abort_on_error"
    );
    assert_eq!(response.result["tx_alive"], false, "{}", response.result);
}

#[test]
fn a_failed_pipeline_validation_still_aborts_a_pipeline_opened_tx() {
    let (response, aborted) = failing_deferred_validation(&json!({
        "tx": {"auto_abort_on_error": true},
        "validate": true,
        "steps": [{"op": "edit", "target": "sym_target", "body": "broken\n"}],
    }));
    assert!(!response.ok);
    assert_eq!(
        response.result["error"]["op"], "validate",
        "{}",
        response.result
    );
    assert!(
        aborted,
        "a real validation failure keeps auto_abort_on_error"
    );
    assert_eq!(response.result["tx_alive"], false, "{}", response.result);
}

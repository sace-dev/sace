//! `auto_rebase` on a commit refused with symbol write conflicts: SGP retries through
//! `rebase_tx`, which carries rank-only re-ranks forward and fails closed on a symbol both
//! sides changed. Covers the hosted refusal shape (`needs_rebase` + `conflicting_symbols`).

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

fn hosted_conflict() -> Value {
    json!({
        "error": "commit conflict: write conflict; rebase_tx and retry commit",
        "tx_id": 7, "tx_alive": true, "conflict": true, "needs_rebase": true,
        "conflicting_symbols": ["sym_gamma"], "conflicting_containers": [],
    })
}

/// Run `[commit]` on tx 7 where the first commit is refused with `refusal`.
fn commit_with(refusal: &Value, rebase: &ToolResponse) -> (ToolResponse, usize, usize) {
    let (mut commits, mut rebase_calls) = (0, 0);
    let response = run_hosted(
        &json!({"tx": {"tx_id": 7}, "steps": [{"op": "commit"}]}),
        &mut SgpSessionState::default(),
        |tool, _| match tool {
            "commit" => {
                commits += 1;
                if commits == 1 {
                    reply(false, refusal.clone())
                } else {
                    reply(true, json!({"commit_id": "c1"}))
                }
            }
            "rebase_tx" => {
                rebase_calls += 1;
                rebase.clone()
            }
            "abort" => reply(true, json!({"aborted": true})),
            unexpected => panic!("unexpected tool {unexpected}"),
        },
    );
    (response, commits, rebase_calls)
}

#[test]
fn a_rebasable_symbol_conflict_is_retried_through_rebase_tx() {
    let clean_rebase = reply(
        true,
        json!({"conflicting_symbols": [], "base_changed": true}),
    );
    for refusal in [
        hosted_conflict(),
        json!({
            "error": "write conflict on symbols: [\"sym_gamma\"]", "code": "WriteConflict",
            "tx_id": 7, "tx_alive": true, "conflict": true,
            "conflicting_symbols": ["sym_gamma"], "fresh_symbols": [],
        }),
    ] {
        let (response, commits, rebase_calls) = commit_with(&refusal, &clean_rebase);
        assert!(response.ok, "{}", response.result);
        assert_eq!((commits, rebase_calls), (2, 1));
        assert_eq!(
            response.result["steps"][0]["result"]["auto_rebase_retries"],
            1
        );
    }
}

#[test]
fn a_real_conflict_reports_the_commit_refusal_after_rebase_fails_closed() {
    let refused = reply(
        false,
        json!({"error": "write conflict on symbols", "code": "WriteConflict",
               "conflicting_symbols": ["sym_gamma"], "tx_alive": true}),
    );
    let (response, commits, rebase_calls) = commit_with(&hosted_conflict(), &refused);
    assert!(!response.ok);
    assert_eq!((commits, rebase_calls), (1, 1));
    assert_eq!(response.result["error"]["code"], "conflict");
    assert_eq!(
        response.result["error"]["detail"]["needs_rebase"], true,
        "the commit's own refusal is reported: {}",
        response.result
    );
}

#[test]
fn container_conflicts_hot_symbols_and_gate_refusals_are_not_retried() {
    let clean_rebase = reply(true, json!({"conflicting_symbols": []}));
    let mut containers = hosted_conflict();
    containers["conflicting_containers"] = json!(["ctr_a"]);
    let mut hot = hosted_conflict();
    hot["hot_symbol"] = json!({"symbol_id": "sym_gamma"});
    let mut gate = hosted_conflict();
    gate["code"] = json!("test_stale");
    let mut dead = hosted_conflict();
    dead["tx_alive"] = json!(false);
    for refusal in [containers, hot, gate, dead] {
        let (response, commits, rebase_calls) = commit_with(&refusal, &clean_rebase);
        assert!(!response.ok, "{refusal}");
        assert_eq!((commits, rebase_calls), (1, 0), "{refusal}");
    }
}

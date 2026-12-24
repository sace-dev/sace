//! The branch a sticky session follows, once that branch is gone: the session reads `main` and
//! says so, and its open transaction stays as it is. It writes nowhere until a command names a
//! branch, so that a script which overlooks the notice does not put half of its work on `main`.

use super::Result;
use super::session::SessionState;
use sace_sgp::branches::MAIN_REF;
use serde_json::Value;

/// Whether `reason` refuses exactly the branch `name` as missing.
fn names_missing(reason: &str, name: &str) -> bool {
    reason.split("ref not found: ").skip(1).any(|rest| {
        rest.strip_prefix(name).is_some_and(|rest| {
            !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || "._/-".contains(c))
        })
    })
}

/// Whether the pipeline reply `body` failed because the branch `name` is missing.
pub(super) fn is_missing(body: &Value, name: &str) -> bool {
    body.pointer("/result/error/reason")
        .and_then(Value::as_str)
        .is_some_and(|reason| names_missing(reason, name))
}

/// Whether a step of the pipeline reply `body` deleted the branch `name`.
fn deleted(body: &Value, name: &str) -> bool {
    body.pointer("/result/steps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|step| step["op"] == "branch" && step["result"]["deleted"] == name)
}

/// Point `state` back at `main` when `gone` says the branch it follows no longer exists; returns
/// the notice to print. `main` is named rather than left out, because the server remembers the
/// session's branch too.
fn leave_if(state: &mut SessionState, gone: impl Fn(&str) -> bool) -> Option<String> {
    let name = state
        .ref_name
        .take_if(|name| name != MAIN_REF && gone(name))?;
    state.ref_name = Some(MAIN_REF.to_owned());
    state.lost_ref = Some(name.clone());
    let tx = state
        .tx_id
        .map_or_else(String::new, |id| format!("; tx {id} is still open"));
    Some(format!(
        "branch `{name}` no longer exists; this session is back on `{MAIN_REF}` for reading{tx}. Name a branch to write to: --ref {MAIN_REF} or --ref <branch>"
    ))
}

/// Whether the pipeline step only reads, or names the branch that it changes.
fn reads(step: &Value) -> bool {
    const READS: &[&str] = &[
        "head",
        "branch",
        "list",
        "search",
        "grep",
        "callers",
        "read",
        "dep_read",
        "neighborhood",
        "diff",
        "test",
        "test_status",
        "abort",
        "preview",
        "impacted",
        "audit_bloat",
        "split",
        "cleanup",
    ];
    step["dry_run"] == true || step["op"].as_str().is_some_and(|op| READS.contains(&op))
}

/// Refuse the pipeline `payload` if it would write to the branch that the session went back to
/// without being told to. `named`: the command names a branch or a transaction.
///
/// # Errors
/// How to choose a branch.
// @sace-calls reads
pub(super) fn refuse_write(state: &SessionState, payload: &Value, named: bool) -> Result<()> {
    let steps = payload["steps"].as_array();
    match &state.lost_ref {
        Some(lost) if !named && !steps.is_some_and(|steps| steps.iter().all(reads)) => {
            Err(format!(
                "branch `{lost}`, which this session followed, no longer exists, so nothing was written; name the branch to write to: --ref {MAIN_REF} or --ref <branch> (later commands follow it)"
            )
            .into())
        }
        _ => Ok(()),
    }
}

/// Leave the followed branch when the pipeline reply `body` says it is gone.
pub(super) fn leave_after_reply(state: &mut SessionState, body: &Value) -> Option<String> {
    leave_if(state, |name| is_missing(body, name) || deleted(body, name))
}

/// Leave the followed branch when a REST refusal says it is gone.
pub(super) fn leave_after_refusal(state: &mut SessionState, refusal: &str) -> Option<String> {
    leave_if(state, |name| names_missing(refusal, name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn following(name: &str) -> SessionState {
        SessionState {
            tx_id: Some(5),
            ref_name: Some(name.to_owned()),
            ..SessionState::default()
        }
    }

    #[test]
    fn nothing_is_written_until_a_branch_is_named() {
        let mut state = following("main");
        let refused = |state: &SessionState, step: Value, named| {
            refuse_write(state, &json!({"steps": [{"op": "read"}, step]}), named).is_err()
        };
        assert!(!refused(&state, json!({"op": "edit"}), false));
        state.lost_ref = Some("feat".to_owned());
        for op in [
            "edit",
            "commit",
            "write_file",
            "pr",
            "merge",
            "stage_batch",
            "new_op",
        ] {
            assert!(refused(&state, json!({"op": op}), false), "{op}");
            assert!(!refused(&state, json!({"op": op}), true), "{op}");
        }
        for step in [
            json!({"op": "grep"}),
            json!({"op": "replace", "dry_run": true}),
        ] {
            assert!(!refused(&state, step, false));
        }
    }

    #[test]
    fn only_the_followed_branch_is_left_and_the_tx_stays() {
        let refused = |name: &str| json!({"ok": false, "result": {"error": {"reason": format!("ref not found: {name}")}}});
        for other in ["feat2", "feat/x", "feat-1", "fea", "main"] {
            let mut state = following("feat");
            assert_eq!(leave_after_reply(&mut state, &refused(other)), None);
            assert_eq!(state, following("feat"));
        }
        let removed = json!({"ok": true, "result": {"steps": [
            {"op": "branch", "result": {"deleted": "feat"}}
        ]}});
        for body in [refused("feat"), removed] {
            let mut state = following("feat");
            let notice = leave_after_reply(&mut state, &body).unwrap_or_default();
            assert!(notice.contains("`feat` no longer exists"), "{notice}");
            assert!(notice.contains("tx 5 is still open"), "{notice}");
            let left = SessionState {
                lost_ref: Some("feat".to_owned()),
                ..following("main")
            };
            assert_eq!(state, left);
        }
        let mut state = following("main");
        assert_eq!(leave_after_reply(&mut state, &refused("main")), None);
    }
}

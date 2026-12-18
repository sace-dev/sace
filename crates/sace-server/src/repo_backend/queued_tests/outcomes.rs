//! Per-check outcomes of a tx's hosted tests: the commit gate tracks the latest pass/fail of
//! EACH suite / command on the staged revision, so a passing run of one check never hides a
//! failing run of another (a failing `cargo test foo` followed by a passing `cargo test --lib`
//! still refuses the commit until `cargo test foo` passes again).
//!
//! In memory only, like the job results: a restart forgets them, and the durable gate of a
//! queued tx then fails closed on its own (`test_stale`).

use std::collections::BTreeMap;

use serde_json::{Value, json};

/// The latest outcome of every check key run on each tx's staged revision.
#[derive(Debug, Default)]
pub(super) struct Outcomes {
    by_tx: BTreeMap<u64, (String, BTreeMap<String, bool>)>,
}

impl Outcomes {
    /// Record whether `args`'s check `passed` on `tx_id`'s staged `revision`. A new revision
    /// drops the tx's older outcomes: a staged edit invalidates every earlier pass and failure.
    pub(super) fn record(&mut self, tx_id: u64, revision: &str, args: &Value, passed: bool) {
        let (tested, checks) = self.by_tx.entry(tx_id).or_default();
        if tested != revision {
            revision.clone_into(tested);
            checks.clear();
        }
        checks.insert(check_key(args), passed);
    }

    /// `Err`: a `test_gate_failed` refusal naming every check whose latest run on `revision`
    /// failed.
    pub(super) fn check(&self, tx_id: u64, revision: &str) -> Result<(), Value> {
        let failing: Vec<&str> = self
            .by_tx
            .get(&tx_id)
            .filter(|(tested, _)| tested == revision)
            .into_iter()
            .flat_map(|(_, checks)| checks.iter())
            .filter(|(_, passed)| !**passed)
            .map(|(key, _)| key.as_str())
            .collect();
        if failing.is_empty() {
            return Ok(());
        }
        let names = failing
            .iter()
            .map(|key| format!("`{key}`"))
            .collect::<Vec<_>>()
            .join(", ");
        Err(json!({
            "code":"test_gate_failed", "tx_id":tx_id, "tx_alive":true, "failing_tests":failing,
            "error":format!(
                "The latest run of {names} failed on the staged revision. Re-run that suite or \
                 command until it passes before committing; a passing run of a different suite \
                 or command does not clear it."
            )
        }))
    }

    pub(super) fn forget(&mut self, tx_id: u64) {
        self.by_tx.remove(&tx_id);
    }
}

impl super::Queue {
    /// Record `args`'s outcome on `tx_id`'s staged `revision` (see [`Outcomes::record`]).
    pub(super) fn record_outcome(&self, tx_id: u64, revision: &str, args: &Value, passed: bool) {
        // @sace-calls record
        self.lock().outcomes.record(tx_id, revision, args, passed);
    }

    /// Record a finished `run_tests` `response` as `args`'s outcome, but only when the check
    /// actually ran (`ok`, carrying a report). A call that never produced a report (unknown
    /// suite, bad arguments, spawn failure) is not a verdict on the staged revision: recording
    /// it as a failure would block the commit under a check key that can never pass.
    pub(super) fn record_response(
        &self,
        tx_id: u64,
        revision: &str,
        args: &Value,
        response: &sace_sgp::ToolResponse,
    ) {
        if !response.ok {
            return;
        }
        // @sace-calls record_outcome
        self.record_outcome(tx_id, revision, args, response.result["passed"] == true);
    }
}

/// A `run_tests` call's check key: `--suite <name>` for a suite, else the normalized command
/// line (argv words joined by single spaces; a batch's commands joined by ` && `).
pub(super) fn check_key(args: &Value) -> String {
    if let Some(suite) = args["suite"].as_str() {
        return format!("--suite {suite}");
    }
    let line = |words: &[Value]| {
        words
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(" ")
    };
    if let Some(commands) = args["commands"].as_array() {
        return commands
            .iter()
            .filter_map(Value::as_array)
            .map(|command| line(command))
            .collect::<Vec<_>>()
            .join(" && ");
    }
    let mut words = vec![args["command"].clone()];
    words.extend(args["args"].as_array().into_iter().flatten().cloned());
    line(&words)
}

#[cfg(test)]
mod tests {
    use super::{Outcomes, check_key};
    use serde_json::json;

    #[test]
    fn check_keys_name_the_suite_or_the_normalized_command_line() {
        assert_eq!(check_key(&json!({"suite":"rust"})), "--suite rust");
        assert_eq!(
            check_key(&json!({"command":"cargo","args":["test","p112"]})),
            "cargo test p112"
        );
        assert_eq!(
            check_key(&json!({"commands":[["cargo","test"],["node","b.mjs"]]})),
            "cargo test && node b.mjs"
        );
    }

    #[test]
    fn a_failing_check_is_only_cleared_by_its_own_pass_or_a_new_revision() {
        let failing_a = json!({"command":"cargo","args":["test","p112_jit_redteam"]});
        let passing_b = json!({"command":"cargo","args":["test","--lib"]});
        let mut outcomes = Outcomes::default();
        assert_eq!(outcomes.check(7, "r1"), Ok(()));
        outcomes.record(7, "r1", &failing_a, false);
        outcomes.record(7, "r1", &passing_b, true);
        let refusal = outcomes.check(7, "r1").unwrap_err();
        assert_eq!(refusal["code"], "test_gate_failed");
        assert_eq!(
            refusal["failing_tests"],
            json!(["cargo test p112_jit_redteam"])
        );
        assert!(
            refusal["error"]
                .as_str()
                .is_some_and(|error| error.contains("`cargo test p112_jit_redteam`"))
        );
        // Other txs are unaffected.
        assert_eq!(outcomes.check(8, "r1"), Ok(()));
        outcomes.record(7, "r1", &failing_a, true);
        assert_eq!(outcomes.check(7, "r1"), Ok(()));
        // A new staged edit (revision) drops every older outcome, failures included.
        outcomes.record(7, "r1", &failing_a, false);
        outcomes.record(7, "r2", &passing_b, true);
        assert_eq!(outcomes.check(7, "r2"), Ok(()));
        assert_eq!(outcomes.check(7, "r1"), Ok(()));
        outcomes.record(7, "r2", &failing_a, false);
        outcomes.forget(7);
        assert_eq!(outcomes.check(7, "r2"), Ok(()));
    }
}

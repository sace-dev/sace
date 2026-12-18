use super::{
    Arc, Clock, GatePass, Job, JobKey, MAX_PENDING_AGE, MAX_RESULT_AGE, Queue, SqliteStore, Status,
    Value, json, monotonic_now,
};
use std::fs;

#[test]
fn cargo_suite_fallback_reserves_a_cargo_slot() {
    let mut args = json!({"suite":"cargo test -p sace-sgp"});
    assert!(!super::super::is_cargo_run(&args));
    args["sgp_cargo_suite_fallback"] = Value::Bool(true);
    assert!(super::super::is_cargo_run(&args));
}

#[test]
fn queued_test_gates_are_owned_revision_bound_and_fail_closed_on_restart()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!(
        "sace-queued-test-{}-{}",
        std::process::id(),
        sace_sgp::SystemClock.now_ms()
    ));
    fs::create_dir_all(&root)?;
    let db = root.join("repo.sqlite");
    let queue = Queue::new(Arc::new(SqliteStore::open(&db, 4)?));
    assert_eq!(queue.commit_gate(7, "same", "base"), Ok(None));
    assert!(!queue.has_gate(7));
    let job = queue.register(7, "owner", "same".into(), "base", "request".into(), None)?;
    assert!(
        queue.has_gate(7),
        "the durable gate is written before the ack"
    );
    assert!(queue.status("other", &job.id, 0).is_none());
    assert_eq!(
        queue.status("owner", &job.id, 0).ok_or("missing job")?["status"],
        "queued"
    );
    assert_eq!(
        queue.commit_gate(7, "same", "base").unwrap_err()["code"],
        "test_pending"
    );
    assert_eq!(
        queue
            .existing(7, "owner", "same", "request")
            .ok_or("not deduplicated")?["job_id"],
        job.id
    );
    queue.update(&job, Status::Failed, Some(json!({"passed":false})));
    assert_eq!(
        queue.commit_gate(7, "same", "base").unwrap_err()["code"],
        "test_gate_failed"
    );
    queue.update(
        &job,
        Status::Passed,
        Some(json!({"passed":true,"snapshot_id":"tested"})),
    );
    assert_eq!(
        queue.commit_gate(7, "same", "base"),
        Ok(Some(GatePass {
            job_id: job.id.clone(),
            tested_snapshot: "base".into(),
            tested_impact: None,
        }))
    );
    // Same revision but another base (a rebase without re-testing): fail closed.
    assert_eq!(
        queue.commit_gate(7, "same", "moved").unwrap_err()["code"],
        "test_stale"
    );
    assert_eq!(
        queue.status("owner", &job.id, 0).ok_or("missing result")?["snapshot_id"],
        "tested"
    );
    assert_eq!(
        queue.commit_gate(7, "edited", "base").unwrap_err()["code"],
        "test_stale"
    );
    // A restart (a fresh queue over the same DB) keeps the gate: fail closed.
    let restarted = Queue::new(Arc::new(SqliteStore::open(&db, 4)?));
    assert_eq!(
        restarted.commit_gate(7, "same", "base").unwrap_err()["code"],
        "test_stale"
    );
    queue.close(7);
    assert_eq!(queue.commit_gate(7, "same", "base"), Ok(None));
    assert_eq!(restarted.commit_gate(7, "same", "base"), Ok(None));
    drop((queue, restarted));
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn queued_expiry_does_not_shorten_a_running_job_or_its_result() {
    let start = monotonic_now();
    let after_pending = start + MAX_PENDING_AGE;
    let mut job = Job {
        key: JobKey {
            id: "job".into(),
            tx_id: 1,
            revision: "revision".into(),
            owner: "session".into(),
            request: "tests".into(),
            created: start,
        },
        status: Status::Queued,
        test: None,
        updated: after_pending,
    };
    assert!(!job.expired_at(start));
    assert!(job.expired_at(after_pending));
    job.status = Status::Running;
    assert!(!job.expired_at(after_pending));
    job.status = Status::Passed;
    assert!(!job.expired_at(after_pending));
    assert!(job.expired_at(after_pending + MAX_RESULT_AGE));
}

#[cfg(unix)]
#[test]
fn hosted_staged_test_waits_for_budget_without_blocking_staging()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::registry::{RegistryConfig, RepoRegistry};
    use crate::scheduler::{COMPILE_WEIGHT_MB, LaneScheduler};
    use crate::sgp_http::tool_response;
    use sace_engine::SimClock;
    use sace_model::Snapshot;

    let root = std::env::temp_dir().join(format!(
        "sace-queued-hosted-test-{}-{}",
        std::process::id(),
        sace_sgp::SystemClock.now_ms()
    ));
    let mut config = RegistryConfig::new(root.join("data"));
    let lanes = Arc::new(LaneScheduler::new(COMPILE_WEIGHT_MB, 1));
    config.scheduler = Arc::clone(&lanes);
    config.test_slots_per_repo = 1;
    let clock: Arc<dyn Clock> = Arc::new(SimClock::new(1_700_000_000_000));
    let registry = RepoRegistry::open(config, clock)?;
    registry.import_snapshot(
        registry.new_entry("r", None, Vec::new())?,
        "seed",
        Snapshot::default(),
    )?;
    let handle = registry.open_or_get("r")?;
    let call = |session: &str, name: &str, args: Value| -> Result<Value, &'static str> {
        let msg = json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":name,"arguments":args}});
        let response = handle
            .dispatch_jsonrpc(session, &msg, None, Some(&handle))
            .ok_or("no reply")?;
        tool_response(&response).ok_or("no tool response")
    };
    let tx_id = call("owner", "begin_tx", json!({"ref":"main"}))?["result"]["tx_id"]
        .as_u64()
        .ok_or("begin_tx returned no tx")?;
    let occupied = lanes
        .try_admit_compile()
        .map_err(|_| "could not fill budget")?;
    let args = json!({"tx_id":tx_id,"queue_on_busy":true,"command":"sh","args":["-c","printf queued-done"]});
    let queued = call("owner", "run_tests", args.clone())?;
    assert_eq!(queued["result"]["status"], "queued", "{queued}");
    let job_id = queued["result"]["job_id"].clone();
    assert_eq!(
        call("owner", "run_tests", args)?["result"]["job_id"],
        job_id
    );
    assert_eq!(
        call("other", "test_status", json!({"job_id":job_id}))?["result"]["code"],
        "test_job_not_found"
    );
    assert_eq!(
        call("owner", "commit", json!({"tx_id":tx_id}))?["result"]["code"],
        "test_pending"
    );
    drop(occupied);
    let complete = call(
        "owner",
        "test_status",
        json!({"job_id":job_id, "wait_ms":10000}),
    )?;
    assert_eq!(complete["result"]["status"], "passed", "{complete}");
    assert_eq!(complete["result"]["test"]["stdout"], "queued-done");
    assert_eq!(call("owner", "abort", json!({"tx_id":tx_id}))?["ok"], true);
    // Memory is available now, but the per-repo Cargo slot is occupied.
    let tx_id = call("owner", "begin_tx", json!({"ref":"main"}))?["result"]["tx_id"]
        .as_u64()
        .ok_or("begin_tx returned no tx for the slot probe")?;
    let slot = handle.sgp().cargo_slots.acquire();
    let queued = call(
        "owner",
        "run_tests",
        json!({
            "tx_id":tx_id, "queue_on_busy":true, "command":"sh",
            "args":["-c","command -v cargo >/dev/null; printf slot-done"]
        }),
    )?;
    assert_eq!(queued["result"]["status"], "queued", "{queued}");
    let job_id = queued["result"]["job_id"].clone();
    drop(slot);
    let complete = call(
        "owner",
        "test_status",
        json!({"job_id":job_id, "wait_ms":10000}),
    )?;
    assert_eq!(complete["result"]["status"], "passed", "{complete}");
    assert_eq!(complete["result"]["test"]["stdout"], "slot-done");
    assert_eq!(call("owner", "abort", json!({"tx_id":tx_id}))?["ok"], true);
    drop(handle);
    drop(registry);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn a_failing_check_blocks_the_commit_until_that_same_check_passes()
-> Result<(), Box<dyn std::error::Error>> {
    let root = std::env::temp_dir().join(format!(
        "sace-queued-outcomes-{}-{}",
        std::process::id(),
        sace_sgp::SystemClock.now_ms()
    ));
    fs::create_dir_all(&root)?;
    let queue = Queue::new(Arc::new(SqliteStore::open(root.join("repo.sqlite"), 4)?));
    let (suite_a, suite_b) = (json!({"suite":"a"}), json!({"suite":"b"}));
    // Ungated (immediate) runs: A fails, then a DIFFERENT suite B passes.
    queue.record_outcome(7, "r1", &suite_a, false);
    queue.record_outcome(7, "r1", &suite_b, true);
    let refusal = queue.commit_gate(7, "r1", "base").unwrap_err();
    assert_eq!(refusal["code"], "test_gate_failed");
    assert_eq!(refusal["failing_tests"], json!(["--suite a"]));
    queue.record_outcome(7, "r1", &suite_a, true);
    assert_eq!(queue.commit_gate(7, "r1", "base"), Ok(None));
    // Gated (queued) runs: B's passing job replaces A's failed one, yet A still blocks.
    let a = queue.register(7, "owner", "r1".into(), "base", "a".into(), None)?;
    queue.update(&a, Status::Failed, Some(json!({"passed":false})));
    queue.record_outcome(7, "r1", &suite_a, false);
    let b = queue.register(7, "owner", "r1".into(), "base", "b".into(), None)?;
    queue.update(&b, Status::Passed, Some(json!({"passed":true})));
    queue.record_outcome(7, "r1", &suite_b, true);
    assert_eq!(
        queue.commit_gate(7, "r1", "base").unwrap_err()["failing_tests"],
        json!(["--suite a"])
    );
    let a = queue.register(7, "owner", "r1".into(), "base", "a".into(), None)?;
    queue.update(&a, Status::Passed, Some(json!({"passed":true})));
    queue.record_outcome(7, "r1", &suite_a, true);
    assert!(matches!(queue.commit_gate(7, "r1", "base"), Ok(Some(_))));
    // A new staged edit (another revision) invalidates every earlier pass.
    assert_eq!(
        queue.commit_gate(7, "r2", "base").unwrap_err()["code"],
        "test_stale"
    );
    queue.close(7);
    assert_eq!(queue.commit_gate(7, "r1", "base"), Ok(None));
    drop(queue);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn a_check_that_never_ran_does_not_poison_the_commit_gate() -> Result<(), Box<dyn std::error::Error>>
{
    let root = std::env::temp_dir().join(format!(
        "sace-queued-never-ran-{}-{}",
        std::process::id(),
        sace_sgp::SystemClock.now_ms()
    ));
    fs::create_dir_all(&root)?;
    let queue = Queue::new(Arc::new(SqliteStore::open(root.join("repo.sqlite"), 4)?));
    let response = |ok: bool, result: Value| sace_sgp::ToolResponse {
        ok,
        warnings: sace_engine::WarningDelivery::default(),
        result,
    };
    // A mistyped suite never runs: no report, so no verdict on the staged revision.
    let typo = json!({"suite":"tyop"});
    queue.record_response(
        7,
        "r1",
        &typo,
        &response(false, json!({"error":"unknown suite"})),
    );
    assert_eq!(queue.commit_gate(7, "r1", "base"), Ok(None));
    // A timed-out run is a real (failing) verdict until the same check passes again.
    let suite = json!({"suite":"unit"});
    queue.record_response(
        7,
        "r1",
        &suite,
        &response(true, json!({"passed":false, "timed_out":true})),
    );
    assert_eq!(
        queue.commit_gate(7, "r1", "base").unwrap_err()["failing_tests"],
        json!(["--suite unit"])
    );
    queue.record_response(7, "r1", &suite, &response(true, json!({"passed":true})));
    assert_eq!(queue.commit_gate(7, "r1", "base"), Ok(None));
    // A genuine failure still blocks.
    queue.record_response(7, "r1", &suite, &response(true, json!({"passed":false})));
    assert!(queue.commit_gate(7, "r1", "base").is_err());
    drop(queue);
    fs::remove_dir_all(root)?;
    Ok(())
}

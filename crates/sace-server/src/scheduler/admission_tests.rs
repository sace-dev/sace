use super::CompileClass;
use super::{
    COMPILE_WEIGHT_MB, JobLane, LaneScheduler, RejectReason, TestClass, admission_rejected_reply,
    run_tests_class, tool_lane,
};
use crate::sgp_http::rpc_code;
use serde_json::json;
use std::sync::Arc;

#[test]
fn scheduler_tool_lanes_follow_model_27() {
    assert_eq!(tool_lane("run_tests", false), JobLane::Test);
    assert_eq!(tool_lane("run_tests", true), JobLane::Test);
    assert_eq!(tool_lane("commit", true), JobLane::Compile);
    assert_eq!(tool_lane("preview_tx", true), JobLane::Compile);
    // #215: generators are heavy external processes, admitted like tests.
    assert_eq!(tool_lane("run_codegen", true), JobLane::Test);
    assert_eq!(tool_lane("no_such_tool", true), JobLane::FastAst);
    for fast in [
        "read_symbol",
        "stage_batch",
        "write_symbol",
        "begin_tx",
        "abort",
    ] {
        assert_eq!(tool_lane(fast, true), JobLane::FastAst, "{fast}");
    }
    assert_eq!(
        tool_lane("commit", false),
        JobLane::FastAst,
        "no tx: the engine refuses it"
    );
}

#[test]
fn scheduler_run_tests_class_from_sgp_arguments() {
    let quint = json!({ "command": "npx", "args": ["quint", "test", "m.qnt"] });
    assert_eq!(run_tests_class(&quint, false), TestClass::Jvm);
    let cargo = json!({ "command": "sh", "args": ["-c", "cargo test"] });
    assert_eq!(
        run_tests_class(&cargo, true),
        TestClass::Cargo,
        "the slot detector wins"
    );
    assert_eq!(
        run_tests_class(&json!({ "command": "pytest" }), false),
        TestClass::Light
    );
    assert_eq!(run_tests_class(&json!({}), false), TestClass::Light);
}

/// `admit_lane` + the `OVERLOADED` reply: `FastAst` at saturation, a 429 carrying
/// `retry_after_secs` (the HTTP `Retry-After`), the tx kept alive, nothing reserved.
#[test]
fn scheduler_admit_lane_and_overloaded_reply() {
    let s = Arc::new(LaneScheduler::new(COMPILE_WEIGHT_MB, 1));
    let compile = s.admit_lane(JobLane::Compile, TestClass::Light).unwrap();
    let fast = s.admit_lane(JobLane::FastAst, TestClass::Jvm).unwrap();
    assert_eq!(fast.weight_mb(), 0);
    let refused = s.admit_lane(JobLane::Test, TestClass::Cargo).unwrap_err();
    assert_eq!(refused.reason, RejectReason::BudgetFull);
    let reply = admission_rejected_reply(json!(7), Some(42), &refused);
    assert_eq!(reply["id"], 7);
    assert_eq!(reply["error"]["code"], rpc_code::OVERLOADED);
    let data = &reply["error"]["data"];
    assert_eq!(data["retry_after_secs"], refused.retry_after_secs);
    assert_eq!(data["lane"], "test");
    assert_eq!(data["tx_id"], 42);
    assert_eq!(data["tx_alive"], true);
    assert_eq!(data["http_status"], 429);
    let no_tx = admission_rejected_reply(json!(8), None, &refused);
    assert!(no_tx["error"]["data"].get("tx_id").is_none());
    assert_eq!(s.snapshot().used_mb, COMPILE_WEIGHT_MB);
    drop((compile, fast));
    assert!(s.snapshot().is_drained());
}

#[test]
fn scheduler_admit_lane_with_compile_routes_heavy_vs_express() {
    let s = Arc::new(LaneScheduler::new(100_000, 3));
    let heavy = s
        .admit_lane_with_compile(JobLane::Compile, TestClass::Light, CompileClass::Heavy)
        .unwrap();
    let second_heavy = s
        .admit_lane_with_compile(JobLane::Compile, TestClass::Light, CompileClass::Heavy)
        .unwrap_err();
    assert_eq!(second_heavy.reason, RejectReason::HeavyCompileCap);
    let express_one = s
        .admit_lane_with_compile(JobLane::Compile, TestClass::Light, CompileClass::Express)
        .unwrap();
    let express_two = s
        .admit_lane_with_compile(JobLane::Compile, TestClass::Light, CompileClass::Express)
        .unwrap();
    assert_eq!(s.snapshot().free_compile_slots, 0);
    drop((heavy, express_one, express_two));
    assert!(s.snapshot().is_drained());
}

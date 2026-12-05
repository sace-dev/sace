use super::{
    AdmissionRejected, CGROUP_SCOPE_ENV, COMPILE_WEIGHT_MB, CapacitySignal, JobLane, LaneScheduler,
    RejectReason, ScopeLimits, TestClass, cgroup_scope_enabled, classify_test_command,
    default_child_env, systemd_scope_argv,
};
use crate::pressure::PressureLevel;
use std::ffi::OsStr;
use std::sync::Arc;
use std::time::Duration;

fn strings(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_string()).collect()
}

#[test]
fn capacity_signal_wakes_waiters_and_never_loses_a_release() {
    let signal = Arc::new(CapacitySignal::default());
    // A release between the probe and the wait is not lost: the wait returns at once.
    let seen = signal.generation();
    signal.notify();
    assert_ne!(signal.wait_past(seen, Duration::from_mins(1)), seen);
    // A sleeping waiter wakes on the next release (bounded only by a generous timeout).
    let seen = signal.generation();
    let waiter = {
        let signal = Arc::clone(&signal);
        std::thread::spawn(move || signal.wait_past(seen, Duration::from_mins(1)))
    };
    signal.notify();
    assert_ne!(waiter.join().expect("waiter"), seen);
    // Releasing a permit and changing pressure both raise the scheduler's signal.
    let lanes = Arc::new(LaneScheduler::new(COMPILE_WEIGHT_MB, 1));
    let seen = lanes.capacity_signal().generation();
    let permit = lanes.try_admit_compile().expect("admit");
    assert_eq!(
        lanes.capacity_signal().generation(),
        seen,
        "admission is silent"
    );
    drop(permit);
    let released = lanes.capacity_signal().generation();
    assert_ne!(released, seen);
    lanes.set_pressure(PressureLevel::Green, COMPILE_WEIGHT_MB);
    assert_ne!(lanes.capacity_signal().generation(), released);
}

/// `invNoFastHolBlocking` / `scheduler_fast_lane_nonblocking_saturated`: budget exactly full
/// and every slot busy, yet `FastAst` is admitted at once and changes nothing heavy.
#[test]
fn scheduler_fast_lane_admitted_at_full_saturation() {
    let s = Arc::new(LaneScheduler::new(2 * COMPILE_WEIGHT_MB + 1024, 2));
    let c1 = s.try_admit_compile().unwrap();
    let c2 = s.try_admit_compile().unwrap();
    let tests: Vec<_> = (0..4)
        .map(|_| s.try_admit_test(TestClass::Light).unwrap())
        .collect();
    let full = s.snapshot();
    assert_eq!(full.used_mb, full.static_budget_mb);
    assert_eq!(full.free_compile_slots, 0);

    let refused = s.try_admit_test(TestClass::Light).unwrap_err();
    assert_eq!(refused.reason, RejectReason::BudgetFull);
    assert!((1..=4).contains(&refused.retry_after_secs));
    assert_eq!(s.snapshot(), full, "a 429 reserves nothing");

    let fast = s.admit_fast();
    assert_eq!(fast.lane(), JobLane::FastAst);
    assert_eq!(fast.weight_mb(), 0);
    let with_fast = s.snapshot();
    assert_eq!(with_fast.used_mb, full.used_mb);
    assert_eq!(with_fast.fast_active, 1);
    assert_eq!(s.rejected_total(JobLane::FastAst), 0);

    drop((c1, c2, tests, fast));
    assert!(s.snapshot().is_drained());
    assert_eq!(s.snapshot().fast_active, 0);
}

/// `invSlotExclusive`: distinct active `Compile` jobs hold distinct slots; with every slot busy
/// a `Compile` is refused at once even when the budget has room; a freed slot is reused.
#[test]
fn scheduler_compile_slots_exclusive_and_reused() {
    let s = Arc::new(LaneScheduler::new(100_000, 2));
    let c1 = s.try_admit_compile().unwrap();
    let c2 = s.try_admit_compile().unwrap();
    assert_eq!((c1.slot(), c2.slot()), (Some(0), Some(1)));
    let busy = s.try_admit_compile().unwrap_err();
    assert_eq!(busy.reason, RejectReason::NoFreeSlot);
    assert_eq!(busy.used_mb, 2 * COMPILE_WEIGHT_MB);
    assert_eq!(s.snapshot().used_mb, 2 * COMPILE_WEIGHT_MB);
    let test = s.try_admit_test(TestClass::Cargo).unwrap();
    assert_eq!(test.slot(), None, "Test never takes a worker slot");
    drop(c1);
    let c3 = s.try_admit_compile().unwrap();
    assert_eq!(c3.slot(), Some(0));
    drop((c2, c3, test));
    assert!(s.snapshot().is_drained());
}

/// The single RAII release path: finish, error, timeout, cancel and an unwinding panic all
/// hand back exactly the weight and slot (`scheduler_drain`).
#[test]
fn scheduler_permit_released_on_every_exit() {
    let s = Arc::new(LaneScheduler::new(10_000, 2));
    {
        let _finish = s.try_admit_test(TestClass::Cargo).unwrap();
    }
    let run = |fail: bool| -> Result<u64, String> {
        let permit = s.try_admit_compile().map_err(|e| e.to_string())?;
        if fail {
            return Err("validator error".to_string());
        }
        Ok(permit.weight_mb())
    };
    assert!(run(true).is_err());
    assert_eq!(run(false), Ok(COMPILE_WEIGHT_MB));
    let worker = Arc::clone(&s);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        let _held = worker.try_admit_compile().unwrap();
        std::panic::resume_unwind(Box::new("worker panicked"));
    }));
    assert!(panicked.is_err());
    let cancelled = s.try_admit_test(TestClass::Jvm).unwrap();
    drop(cancelled);
    let snap = s.snapshot();
    assert!(snap.is_drained(), "{snap:?}");
    assert_eq!(s.admitted_total(JobLane::Compile), 3);
}

/// Yellow keeps one `Compile` weight in reserve (tests are shed first), Red refuses every
/// heavy request with a longer `Retry-After`, and `FastAst` stays open throughout.
#[test]
fn scheduler_yellow_sheds_tests_and_red_closes_heavy_lanes() {
    let s = Arc::new(LaneScheduler::new(8192, 2));
    s.set_pressure(PressureLevel::Yellow, 3072);
    let shed = s.try_admit_test(TestClass::Cargo).unwrap_err();
    assert_eq!(shed.reason, RejectReason::TestShedUnderPressure);
    assert_eq!(shed.limit_mb, 3072 - COMPILE_WEIGHT_MB);
    let light = s.try_admit_test(TestClass::Light).unwrap();
    let compile = s.try_admit_compile().unwrap();

    s.set_pressure(PressureLevel::Red, 0);
    let red = s.try_admit_compile().unwrap_err();
    assert_eq!(red.reason, RejectReason::PressureRed);
    assert!((5..=10).contains(&red.retry_after_secs));
    assert_eq!(
        s.try_admit_test(TestClass::Light).unwrap_err().reason,
        RejectReason::PressureRed
    );
    let fast = s.admit_fast();
    assert_eq!(s.rejected_total(JobLane::FastAst), 0);
    assert_eq!(s.rejected_total(JobLane::Compile), 1);
    assert_eq!(s.rejected_total(JobLane::Test), 2);

    drop((light, compile, fast));
    s.set_pressure(PressureLevel::Green, 2 * 8192);
    let snap = s.snapshot();
    assert_eq!(
        snap.effective_budget_mb, 8192,
        "clamped to the static budget"
    );
    assert!(snap.is_drained());
}

#[test]
fn scheduler_weight_clamps_to_static_budget() {
    let s = Arc::new(LaneScheduler::new(1024, 1));
    let jvm = s.try_admit_test(TestClass::Jvm).unwrap();
    assert_eq!(jvm.weight_mb(), 1024);
    assert_eq!(
        s.try_admit_test(TestClass::Light).unwrap_err().reason,
        RejectReason::BudgetFull
    );
    drop(jvm);
    assert_eq!(
        s.try_admit(JobLane::FastAst, 99_999).unwrap().weight_mb(),
        0
    );
    assert_eq!(s.try_admit(JobLane::Test, 0).unwrap().weight_mb(), 1);
    assert!(LaneScheduler::unbounded().static_budget_mb() > 1 << 30);
}

#[test]
fn scheduler_retry_after_is_seeded_jitter() {
    let a = Arc::new(LaneScheduler::new(1, 1).with_retry_seed(7));
    let b = Arc::new(LaneScheduler::new(1, 1).with_retry_seed(7));
    let _hold_a = a.try_admit_test(TestClass::Light).unwrap();
    let _hold_b = b.try_admit_test(TestClass::Light).unwrap();
    let draws = |s: &Arc<LaneScheduler>| -> Vec<u64> {
        (0..32)
            .map(|_| s.try_admit_compile().unwrap_err().retry_after_secs)
            .collect()
    };
    let ra = draws(&a);
    assert_eq!(ra, draws(&b));
    assert!(ra.iter().all(|secs| (1..=4).contains(secs)));
    assert!(ra.iter().any(|secs| *secs != ra[0]), "jittered: {ra:?}");
}

#[test]
fn scheduler_rejection_data_and_prometheus() {
    let s = Arc::new(LaneScheduler::new(1000, 1));
    let _hold = s.try_admit_compile().unwrap();
    let err: AdmissionRejected = s.try_admit_test(TestClass::Light).unwrap_err();
    let data = err.data();
    assert_eq!(data["http_status"], 429);
    assert_eq!(data["lane"], "test");
    assert_eq!(data["reason"], "budget_full");
    assert!(data["retry_after_secs"].as_u64().unwrap() >= 1);
    assert!(err.to_string().contains("test lane"));
    let mut out = String::new();
    s.render_prometheus(&mut out);
    for needle in [
        "sace_memory_budget_used_mb 1000",
        "sace_memory_budget_limit_mb 1000",
        "sace_memory_budget_effective_mb 1000",
        "sace_pressure_level 0",
        "sace_admission_rejected_total{lane=\"test\"} 1",
        "sace_admission_rejected_total{lane=\"compile\"} 0",
        "sace_admission_rejected_total{lane=\"fast_ast\"} 0",
    ] {
        assert!(out.contains(needle), "{needle} missing from:\n{out}");
    }
}

#[test]
fn scheduler_classifies_test_commands() {
    let none: Vec<String> = Vec::new();
    assert_eq!(
        classify_test_command("cargo", &strings(&["test"])),
        TestClass::Cargo
    );
    assert_eq!(
        classify_test_command("/usr/bin/cargo", &none),
        TestClass::Cargo
    );
    assert_eq!(
        classify_test_command("cargo-nextest", &none),
        TestClass::Cargo
    );
    assert_eq!(
        classify_test_command("env", &strings(&["RUST_LOG=1", "cargo", "test"])),
        TestClass::Cargo
    );
    assert_eq!(
        classify_test_command("npx", &strings(&["--yes", "quint", "test"])),
        TestClass::Jvm
    );
    assert_eq!(classify_test_command("./gradlew", &none), TestClass::Jvm);
    assert_eq!(
        classify_test_command("lake", &strings(&["build"])),
        TestClass::Jvm
    );
    assert_eq!(
        classify_test_command("C:\\jdk\\bin\\java.exe", &none),
        TestClass::Jvm
    );
    assert_eq!(classify_test_command("python3", &none), TestClass::Light);
    assert_eq!(classify_test_command("npx", &none), TestClass::Light);
    assert_eq!(TestClass::Cargo.weight_mb(), 2048);
    assert_eq!(TestClass::Jvm.weight_mb(), 3072);
    assert_eq!(TestClass::Light.weight_mb(), 256);
    let batch = serde_json::json!({"commands": [["cargo", "test"], ["gradle", "test"]]});
    assert_eq!(super::run_tests_class(&batch, true), TestClass::Jvm);
}

#[test]
fn scheduler_sandbox_env_caps_and_systemd_scope() {
    assert_eq!(
        default_child_env(|_| false),
        vec![("_JAVA_OPTIONS", "-Xmx2G")]
    );
    assert!(default_child_env(|key| key == "_JAVA_OPTIONS").is_empty());
    let limits = ScopeLimits::for_weight(2048, 200);
    assert_eq!(limits.memory_max_mb, 2560);
    let argv = systemd_scope_argv(limits, "cargo", &strings(&["test", "-p", "x"]));
    assert_eq!(
        argv,
        strings(&[
            "systemd-run",
            "--user",
            "--scope",
            "--quiet",
            "-p",
            "MemoryHigh=2048M",
            "-p",
            "MemoryMax=2560M",
            "-p",
            "CPUQuota=200%",
            "--",
            "cargo",
            "test",
            "-p",
            "x",
        ])
    );
    assert!(!cgroup_scope_enabled(None, Some(OsStr::new("/usr/bin"))));
    assert!(!cgroup_scope_enabled(
        Some("0"),
        Some(OsStr::new("/usr/bin"))
    ));
    assert!(!cgroup_scope_enabled(Some("1"), None));
    assert_eq!(CGROUP_SCOPE_ENV, "SACE_RUN_TESTS_CGROUP_SCOPE");
}

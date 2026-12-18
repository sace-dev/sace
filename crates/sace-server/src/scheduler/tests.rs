use super::{
    AdmissionRejected, CGROUP_SCOPE_ENV, COMPILE_WEIGHT_MB, CapacitySignal, JobLane, LaneScheduler,
    RejectReason, ScopeLimits, TestClass, cgroup_scope_enabled, classify_test_command,
    default_child_env, systemd_scope_argv,
};
use super::{CompileClass, classify_compile_paths, is_doc_only_tx_paths, max_heavy_compile_slots};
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
    // Clients (`sgp test` backoff, `extract_retry_after_ms`) read the millisecond hint first.
    assert_eq!(
        data["retry_after_ms"].as_u64(),
        Some(err.retry_after_secs * 1_000)
    );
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

/// Heavy compile cap (`max(1, slots / 3)`) keeps Express slots reserved and never starves Express.
#[test]
fn scheduler_heavy_compile_cap_reserves_express_slots() {
    assert_eq!(max_heavy_compile_slots(1), 1);
    assert_eq!(max_heavy_compile_slots(2), 1);
    assert_eq!(max_heavy_compile_slots(3), 1);
    assert_eq!(max_heavy_compile_slots(6), 2);

    let s = Arc::new(LaneScheduler::new(100_000, 6));
    let h1 = s.try_admit_compile_class(CompileClass::Heavy).unwrap();
    let h2 = s.try_admit_compile_class(CompileClass::Heavy).unwrap();
    assert_eq!(s.snapshot().heavy_compile_active, 2);
    assert_eq!(s.snapshot().max_heavy_compile_slots, 2);

    let capped = s.try_admit_compile_class(CompileClass::Heavy).unwrap_err();
    assert_eq!(capped.reason, RejectReason::HeavyCompileCap);

    let express: Vec<_> = (0..4)
        .map(|_| s.try_admit_compile_class(CompileClass::Express).unwrap())
        .collect();
    assert_eq!(s.snapshot().free_compile_slots, 0);
    assert_eq!(
        s.try_admit_compile_class(CompileClass::Express)
            .unwrap_err()
            .reason,
        RejectReason::NoFreeSlot
    );

    drop(h1);
    let h3 = s.try_admit_compile_class(CompileClass::Heavy).unwrap();
    drop((h2, h3, express));
    assert!(s.snapshot().is_drained());
}

/// Even when RAM budget is tight (`2 * COMPILE_WEIGHT_MB` on 6 slots), Heavy leaves Express RAM.
#[test]
fn scheduler_heavy_express_ram_reserve_prevents_starvation() {
    let s = Arc::new(LaneScheduler::new(2 * COMPILE_WEIGHT_MB, 6));
    let h1 = s.try_admit_compile_class(CompileClass::Heavy).unwrap();
    let refused = s.try_admit_compile_class(CompileClass::Heavy).unwrap_err();
    assert_eq!(refused.reason, RejectReason::HeavyCompileCap);
    let express = s.try_admit_compile_class(CompileClass::Express).unwrap();
    assert_eq!(s.snapshot().used_mb, 2 * COMPILE_WEIGHT_MB);
    drop((h1, express));
    assert!(s.snapshot().is_drained());
}

#[test]
fn scheduler_classifies_doc_only_and_heavy_manifest_paths() {
    let aux = strings(&["build.custom"]);
    assert!(is_doc_only_tx_paths(["README.md", "docs/notes.txt"], &aux));
    assert!(is_doc_only_tx_paths(["NOTES.MD", "sub/INFO.TXT"], &aux));
    assert!(!is_doc_only_tx_paths(["README.md", "src/lib.rs"], &aux));
    assert!(!is_doc_only_tx_paths(["CMakeLists.txt"], &aux));
    assert!(!is_doc_only_tx_paths(["requirements.txt"], &aux));
    assert!(!is_doc_only_tx_paths(["constraints.txt"], &aux));
    assert!(!is_doc_only_tx_paths(std::iter::empty::<&str>(), &aux));

    for manifest in [
        "Cargo.toml",
        "crates/a/Cargo.lock",
        ".cargo/config.toml",
        "tsconfig.json",
        "web/tsconfig.app.json",
        "package.json",
        "pyproject.toml",
        "dir/build.custom",
    ] {
        assert_eq!(
            classify_compile_paths([manifest], &aux),
            CompileClass::Heavy,
            "{manifest}"
        );
    }
    assert_eq!(
        classify_compile_paths(
            [
                "crates/a/src/lib.rs",
                "crates/b/src/lib.rs",
                "crates/c/src/lib.rs"
            ],
            &aux,
        ),
        CompileClass::Express
    );
    assert_eq!(
        classify_compile_paths(
            [
                "crates/a/src/lib.rs",
                "crates/b/src/lib.rs",
                "crates/c/src/lib.rs",
                "crates/d/src/lib.rs",
            ],
            &aux,
        ),
        CompileClass::Heavy
    );
}

/// Regression (Blocker 3): `tx_touched_paths` must include prior base containers for moved
/// symbols and renamed containers, and fail closed (`Err`) on missing containers, empty
/// `path_meta`, or missing base snapshots.
#[test]
fn tx_touched_paths_fails_closed_and_includes_prior_containers() {
    use sace_engine::{ObjectStore, TxHandle, UnresolvedRatchet};
    use sace_model::{Container, Contract, Snapshot, SymbolVersion};
    use sace_store_sqlite::SqliteStore;
    use std::collections::{BTreeMap, BTreeSet};

    let make_sym = |id: &str, cid: &str| {
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "rust".into(),
            kind: "function".into(),
            display_name: id.into(),
            namespace: "value".into(),
            container_id: cid.into(),
            parent_id: None,
            visibility: "pub".into(),
            body: format!("fn {id}() {{}}"),
            doc: String::new(),
            contract: Contract::new("rust", format!("fn {id}();")),
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        sv
    };
    let mut c_code = Container::new("c_code", "rust", "module", "src/lib.rs", false);
    c_code.members = vec!["s_code".into()];
    c_code.rehash();
    let mut c_doc = Container::new("c_doc", "text", "module", "notes.txt", false);
    c_doc.members = vec!["s_doc".into()];
    c_doc.rehash();
    let mut c_cargo = Container::new("c_cargo", "toml", "module", "Cargo.toml", false);
    c_cargo.rehash();
    let mut store = SqliteStore::open_in_memory(4).unwrap();
    let root = store
        .ensure_root(
            Snapshot::from_maps(
                BTreeMap::from([
                    ("s_code".into(), make_sym("s_code", "c_code")),
                    ("s_doc".into(), make_sym("s_doc", "c_doc")),
                ]),
                BTreeMap::from([
                    ("c_code".into(), c_code),
                    ("c_doc".into(), c_doc),
                    ("c_cargo".into(), c_cargo.clone()),
                ]),
            ),
            "main",
        )
        .unwrap();
    let base_snap = store.get_commit(&root).unwrap().snapshot_id;
    let base_tx = || TxHandle {
        tx_id: 1,
        agent_id: "a".into(),
        target_ref: "main".into(),
        base_commit: root.clone(),
        base_snapshot_id: base_snap.clone(),
        writes: BTreeMap::new(),
        order_touched: BTreeSet::new(),
        contract_overrides: BTreeMap::new(),
        container_writes: BTreeMap::new(),
        deleted_containers: BTreeSet::new(),
        container_bases: BTreeMap::new(),
        staged_source_writes: BTreeMap::new(),
        unresolved_ratchet: UnresolvedRatchet::default(),
    };

    // 1. Symbol moved from `src/lib.rs` into `notes.txt` must include BOTH paths.
    let mut moved_tx = base_tx();
    moved_tx
        .writes
        .insert("s_code".into(), make_sym("s_code", "c_doc"));
    let moved_paths = super::tx_touched_paths(&store, &moved_tx).unwrap();
    assert!(
        moved_paths.iter().any(|p| p == "src/lib.rs"),
        "{moved_paths:?}"
    );
    assert!(
        moved_paths.iter().any(|p| p == "notes.txt"),
        "{moved_paths:?}"
    );
    assert!(!is_doc_only_tx_paths(
        moved_paths.iter().map(String::as_str),
        &[]
    ));

    // 2. Container renamed from `Cargo.toml` to `notes.txt` must still classify as Heavy.
    let mut renamed_tx = base_tx();
    let mut renamed = c_cargo.clone();
    renamed.path_meta = "notes.txt".into();
    renamed.rehash();
    renamed_tx
        .container_writes
        .insert("c_cargo".into(), renamed);
    renamed_tx
        .container_bases
        .insert("c_cargo".into(), Some(c_cargo));
    let renamed_paths = super::tx_touched_paths(&store, &renamed_tx).unwrap();
    assert!(
        renamed_paths.iter().any(|p| p == "Cargo.toml"),
        "{renamed_paths:?}"
    );
    assert!(!is_doc_only_tx_paths(
        renamed_paths.iter().map(String::as_str),
        &[]
    ));
    assert_eq!(
        classify_compile_paths(renamed_paths.iter().map(String::as_str), &[]),
        CompileClass::Heavy
    );

    // 3. Missing container alongside `notes.txt` fails closed with `Err`.
    let mut missing_ctr_tx = base_tx();
    missing_ctr_tx
        .writes
        .insert("s_doc".into(), make_sym("s_doc", "c_doc"));
    missing_ctr_tx
        .writes
        .insert("s_ghost".into(), make_sym("s_ghost", "c_missing"));
    assert!(super::tx_touched_paths(&store, &missing_ctr_tx).is_err());

    // 4. Empty `path_meta` fails closed with `Err`.
    let mut empty_path_tx = base_tx();
    empty_path_tx.container_writes.insert(
        "c_blank".into(),
        Container::new("c_blank", "text", "module", "   ", false),
    );
    assert!(super::tx_touched_paths(&store, &empty_path_tx).is_err());

    // 5. Missing base snapshot (store error) fails closed with `Err`.
    let mut bad_snap_tx = base_tx();
    bad_snap_tx.base_snapshot_id = "no-such-snapshot".into();
    bad_snap_tx
        .writes
        .insert("s_doc".into(), make_sym("s_doc", "c_doc"));
    assert!(super::tx_touched_paths(&store, &bad_snap_tx).is_err());
}

//! Seeded DST of the 3-lane `LaneScheduler` + `MemoryBudget` (issue #101) against Model 27
//! (`models/server_scheduler_lanes.qnt`) and `proofs/SACE/ServerSchedulerLanes.lean`:
//!
//! * a seeded burst of `FastAst` / `Compile` / `Test` requests whose jobs end by finish, error,
//!   timeout, cancel or panic (`catch_unwind`), checking after EVERY step `invMemBounded`
//!   (`used_mb == sum of held weights <= effective budget`), `invSlotExclusive`, that a 429
//!   happens exactly when the admission guard fails and reserves nothing, that `FastAst` is
//!   admitted even at 100% saturation (`invNoFastHolBlocking`), and a clean drain
//!   (`invCleanIdle`: `used_mb == 0`, every slot free);
//! * the same burst from real threads (admission is atomic: the budget is never exceeded);
//! * the closed pressure loop with a `FakePressureSampler`: Green -> Yellow -> Red -> Green,
//!   checking `429` shedding (Test first under Yellow, every heavy request under Red), zero
//!   `FastAst` refusals, and a smooth AIMD recovery back to the static budget.
//!   (The real HTTP 429 gate test lives in `crates/sace-server/tests/scheduler_http_gate.rs`.)

use sace_server::pressure::{
    FakePressureSampler, PressureController, PressureLevel, PressureSample, PressureSampler,
};
use sace_server::scheduler::{
    AdmissionRejected, BudgetPermit, COMPILE_WEIGHT_MB, JobLane, LaneScheduler, RejectReason,
    TestClass,
};
use sace_server::scheduler::{
    CompileClass, MAX_EXPRESS_PACKAGES, classify_compile_paths, is_doc_only_tx_paths,
};
use std::collections::BTreeSet;
use std::sync::Arc;

const SEEDS: u64 = 48;
const STEPS: usize = 400;

/// Static `MemoryBudget` of the simulated server, MiB.
const BUDGET_MB: u64 = 10_240;

/// Exclusive `Compile` worker slots of the simulated server.
const SLOTS: usize = 3;

const CLASSES: [TestClass; 3] = [TestClass::Cargo, TestClass::Jvm, TestClass::Light];

/// `SplitMix64` stream: the only randomness of the simulation, fully determined by the seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn pick(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % u64::try_from(n).unwrap()).unwrap()
    }
}

/// How a heavy job ends; every exit must run the permit's single RAII release.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Exit {
    Finish,
    Error,
    Timeout,
    Cancel,
    Panic,
}

const EXITS: [Exit; 5] = [
    Exit::Finish,
    Exit::Error,
    Exit::Timeout,
    Exit::Cancel,
    Exit::Panic,
];

/// A job body that fails after admission (validator / command error): `?`-style early return.
fn failing_job(permit: BudgetPermit) -> Result<u64, String> {
    let held = permit;
    if held.weight_mb() > 0 {
        return Err("validator error".to_string());
    }
    Ok(held.weight_mb())
}

/// End `permit`'s job the way `exit` says.
fn end_job(permit: BudgetPermit, exit: Exit) {
    match exit {
        Exit::Finish => drop(permit),
        Exit::Error => assert!(failing_job(permit).is_err()),
        // The run's hard timeout kills the worker; its thread ends and drops the permit.
        Exit::Timeout => std::thread::spawn(move || drop(permit)).join().unwrap(),
        // A cancelled request drops its whole call state, permit included.
        Exit::Cancel => drop(vec![permit]),
        Exit::Panic => {
            let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let _held = permit;
                std::panic::resume_unwind(Box::new("worker panicked"));
            }));
            assert!(unwound.is_err());
        }
    }
}

/// `invMemBounded` (exact accounting) + `invSlotExclusive` + `invCleanIdle` against the held
/// permits.
fn check_invariants(s: &LaneScheduler, held: &[BudgetPermit], ctx: &str) {
    let snap = s.snapshot();
    let weight: u64 = held.iter().map(BudgetPermit::weight_mb).sum();
    assert_eq!(snap.used_mb, weight, "{ctx}: used_mb == summed held weight");
    assert!(snap.used_mb <= snap.static_budget_mb, "{ctx}: {snap:?}");
    assert_eq!(snap.active_heavy_jobs, held.len(), "{ctx}");
    let slots: Vec<usize> = held.iter().filter_map(BudgetPermit::slot).collect();
    let distinct: BTreeSet<usize> = slots.iter().copied().collect();
    assert_eq!(
        distinct.len(),
        slots.len(),
        "{ctx}: two Compile jobs share a slot"
    );
    assert!(slots.iter().all(|slot| *slot < snap.compile_slots), "{ctx}");
    let compiles = held.iter().filter(|p| p.lane() == JobLane::Compile).count();
    assert_eq!(
        compiles,
        slots.len(),
        "{ctx}: every Compile job holds a slot"
    );
    assert_eq!(
        snap.free_compile_slots,
        snap.compile_slots - compiles,
        "{ctx}"
    );
    if held.is_empty() {
        assert!(snap.is_drained(), "{ctx}: {snap:?}");
    }
}

fn admit_heavy(
    s: &Arc<LaneScheduler>,
    compile: bool,
    class: TestClass,
) -> Result<BudgetPermit, AdmissionRejected> {
    if compile {
        s.try_admit_compile()
    } else {
        s.try_admit_test(class)
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct BurstStats {
    admitted: u64,
    rejected_budget: u64,
    rejected_slot: u64,
    fast_while_saturated: u64,
    exits: [u64; 5],
}

/// One seeded burst; returns the outcome trace (for replay) and witness counters.
fn run_burst(seed: u64) -> (Vec<u64>, BurstStats) {
    let s = Arc::new(LaneScheduler::new(BUDGET_MB, SLOTS).with_retry_seed(seed));
    let mut rng = Rng(seed);
    let mut held: Vec<BudgetPermit> = Vec::new();
    let mut trace = Vec::with_capacity(STEPS);
    let mut stats = BurstStats::default();
    for step in 0..STEPS {
        let ctx = format!("seed {seed} step {step}");
        let before = s.snapshot();
        match rng.pick(10) {
            0 | 1 => {
                let fast = s.admit_fast();
                let after = s.snapshot();
                assert_eq!(
                    (
                        after.used_mb,
                        after.free_compile_slots,
                        after.active_heavy_jobs
                    ),
                    (
                        before.used_mb,
                        before.free_compile_slots,
                        before.active_heavy_jobs
                    ),
                    "{ctx}: FastAst touched a heavy resource"
                );
                let budget_full =
                    before.used_mb + TestClass::Light.weight_mb() > before.effective_budget_mb;
                if budget_full && before.free_compile_slots == 0 {
                    stats.fast_while_saturated += 1;
                }
                drop(fast);
                trace.push(0);
            }
            2..=6 => {
                let compile = rng.pick(5) < 2;
                let class = CLASSES[rng.pick(CLASSES.len())];
                let weight = if compile {
                    COMPILE_WEIGHT_MB
                } else {
                    class.weight_mb()
                };
                let fits = before.used_mb + weight <= before.effective_budget_mb;
                let slot_ok = !compile || before.free_compile_slots > 0;
                match admit_heavy(&s, compile, class) {
                    Ok(permit) => {
                        assert!(fits && slot_ok, "{ctx}: admitted beyond the guard");
                        assert_eq!(permit.weight_mb(), weight, "{ctx}");
                        assert_eq!(permit.slot().is_some(), compile, "{ctx}");
                        let after = s.snapshot();
                        assert!(after.used_mb <= after.effective_budget_mb, "{ctx}");
                        held.push(permit);
                        stats.admitted += 1;
                        trace.push(1);
                    }
                    Err(refused) => {
                        assert!(!(fits && slot_ok), "{ctx}: refused although admissible");
                        assert_eq!(s.snapshot(), before, "{ctx}: a 429 reserves nothing");
                        assert!((1..=4).contains(&refused.retry_after_secs), "{ctx}");
                        match refused.reason {
                            RejectReason::BudgetFull => {
                                assert!(!fits, "{ctx}");
                                stats.rejected_budget += 1;
                            }
                            RejectReason::NoFreeSlot => {
                                assert!(compile && fits && !slot_ok, "{ctx}");
                                stats.rejected_slot += 1;
                            }
                            other => panic!("{ctx}: unexpected {other:?} without pressure"),
                        }
                        trace.push(10 + refused.retry_after_secs);
                    }
                }
            }
            _ => {
                if held.is_empty() {
                    trace.push(2);
                } else {
                    let exit = rng.pick(EXITS.len());
                    let permit = held.swap_remove(rng.pick(held.len()));
                    end_job(permit, EXITS[exit]);
                    stats.exits[exit] += 1;
                    trace.push(3 + u64::try_from(exit).unwrap());
                }
            }
        }
        check_invariants(&s, &held, &ctx);
    }
    while !held.is_empty() {
        let exit = rng.pick(EXITS.len());
        let permit = held.swap_remove(rng.pick(held.len()));
        end_job(permit, EXITS[exit]);
        stats.exits[exit] += 1;
    }
    check_invariants(&s, &held, &format!("seed {seed} drained"));
    assert_eq!(s.rejected_total(JobLane::FastAst), 0);
    (trace, stats)
}

/// Seeded burst over every exit kind: budget never exceeded, exact accounting, exclusive slots,
/// immediate 429 exactly when the guard fails, `FastAst` at full saturation, clean drain.
#[test]
fn server_scheduler_lanes_seeded_burst_dst() {
    let mut total = BurstStats::default();
    for seed in 0..SEEDS {
        let (_, stats) = run_burst(seed);
        total.admitted += stats.admitted;
        total.rejected_budget += stats.rejected_budget;
        total.rejected_slot += stats.rejected_slot;
        total.fast_while_saturated += stats.fast_while_saturated;
        for (sum, n) in total.exits.iter_mut().zip(stats.exits) {
            *sum += n;
        }
    }
    // Non-vacuity (the Lean `w1..w12` witnesses): every branch was exercised.
    assert!(total.admitted > 0, "{total:?}");
    assert!(total.rejected_budget > 0, "{total:?}");
    assert!(total.rejected_slot > 0, "{total:?}");
    assert!(total.fast_while_saturated > 0, "{total:?}");
    assert!(total.exits.iter().all(|n| *n > 0), "{total:?}");
}

/// Same seed, same schedule, same outcomes (including the jittered `Retry-After`).
#[test]
fn server_scheduler_lanes_seed_replays_identically() {
    for seed in [0, 7, 41] {
        assert_eq!(run_burst(seed), run_burst(seed), "seed {seed}");
    }
}

/// Real threads hammering one scheduler: admission is atomic, so the budget and the slot table
/// are never overrun at any instant, and everything drains.
#[test]
fn server_scheduler_lanes_threaded_burst_never_overruns() {
    let s = Arc::new(LaneScheduler::new(BUDGET_MB, SLOTS));
    std::thread::scope(|scope| {
        for worker in 0..8_u64 {
            let s = Arc::clone(&s);
            scope.spawn(move || {
                let mut rng = Rng(0x00C0_FFEE ^ worker);
                let mut held: Vec<BudgetPermit> = Vec::new();
                for _ in 0..300 {
                    drop(s.admit_fast());
                    let compile = rng.pick(3) == 0;
                    if let Ok(permit) = admit_heavy(&s, compile, CLASSES[rng.pick(3)]) {
                        held.push(permit);
                    }
                    let snap = s.snapshot();
                    assert!(snap.used_mb <= snap.effective_budget_mb, "{snap:?}");
                    assert!(snap.compile_slots - snap.free_compile_slots <= SLOTS);
                    if !held.is_empty() && rng.pick(2) == 0 {
                        let permit = held.swap_remove(rng.pick(held.len()));
                        end_job(permit, EXITS[rng.pick(EXITS.len())]);
                    }
                    std::thread::yield_now();
                }
                for permit in held {
                    end_job(permit, Exit::Finish);
                }
            });
        }
    });
    assert!(s.snapshot().is_drained(), "{:?}", s.snapshot());
    assert_eq!(s.rejected_total(JobLane::FastAst), 0);
    assert_eq!(s.admitted_total(JobLane::FastAst), 8 * 300);
}

/// A reading of a 32 GiB host with `available_pct` free and memory PSI `mem_psi` (hundredths).
fn reading(available_pct: u64, mem_psi: u32) -> PressureSample {
    PressureSample {
        mem_total_mb: 32_768,
        mem_available_mb: 32_768 * available_pct / 100,
        mem_psi_hundredths: mem_psi,
        cpu_psi_hundredths: 0,
    }
}

/// Closed loop with a `FakePressureSampler`: Green -> Yellow -> Red -> Green. Under Red every
/// heavy request gets 429 (longer `Retry-After`), under Yellow tests are shed before `Compile`,
/// `FastAst` is never refused, no admission ever exceeds the effective budget, jobs admitted
/// before the squeeze keep running and drain cleanly, and the AIMD climbs back smoothly.
#[test]
fn server_scheduler_lanes_pressure_loop_dst() {
    let mut red_rejections = 0_u64;
    let mut yellow_sheds = 0_u64;
    for seed in 0..16_u64 {
        let s = Arc::new(LaneScheduler::new(BUDGET_MB, SLOTS).with_retry_seed(seed));
        let sampler = FakePressureSampler::default();
        let mut controller = PressureController::new(BUDGET_MB);
        let mut rng = Rng(seed ^ 0x0D57);
        let mut held: Vec<BudgetPermit> = Vec::new();
        // Yellow / Red are reached through MemAvailable on even seeds, memory PSI on odd ones.
        let by_psi = seed % 2 == 1;
        let phases = [
            (PressureLevel::Green, reading(60, 0), 8),
            (
                PressureLevel::Yellow,
                if by_psi {
                    reading(60, 1_500)
                } else {
                    reading(22, 0)
                },
                10,
            ),
            (
                PressureLevel::Red,
                if by_psi {
                    reading(60, 5_000)
                } else {
                    reading(10, 0)
                },
                6,
            ),
            (PressureLevel::Green, reading(70, 0), 40),
        ];
        for (phase, (expected, sample, ticks)) in phases.into_iter().enumerate() {
            sampler.set(Some(sample));
            for tick in 0..ticks {
                let ctx = format!("seed {seed} phase {phase} tick {tick}");
                let previous = controller.effective_budget_mb();
                let level = controller.tick_and_apply(sampler.sample().as_ref(), &s);
                assert_eq!(level, expected, "{ctx}");
                let effective = controller.effective_budget_mb();
                assert_eq!(s.snapshot().effective_budget_mb, effective, "{ctx}");
                assert_eq!(s.snapshot().level, level, "{ctx}");
                match level {
                    PressureLevel::Green => assert!(
                        effective >= previous
                            && effective - previous <= controller.additive_step_mb()
                            && effective <= BUDGET_MB,
                        "{ctx}: smooth additive increase"
                    ),
                    PressureLevel::Yellow => assert!(
                        effective <= previous.max(BUDGET_MB / 4),
                        "{ctx}: multiplicative decrease"
                    ),
                    PressureLevel::Red => assert_eq!(effective, 0, "{ctx}"),
                }
                for _ in 0..6 {
                    drop(s.admit_fast());
                    let before = s.snapshot();
                    let compile = rng.pick(3) == 0;
                    let result = admit_heavy(&s, compile, CLASSES[rng.pick(3)]);
                    if level == PressureLevel::Red {
                        let refused = result.expect_err("heavy job admitted under Red");
                        assert_eq!(refused.reason, RejectReason::PressureRed, "{ctx}");
                        assert!((5..=10).contains(&refused.retry_after_secs), "{ctx}");
                        red_rejections += 1;
                    } else {
                        match result {
                            Ok(permit) => {
                                let after = s.snapshot();
                                assert!(after.used_mb <= effective, "{ctx}: {after:?}");
                                if level == PressureLevel::Yellow && permit.lane() == JobLane::Test
                                {
                                    assert!(
                                        after.used_mb + COMPILE_WEIGHT_MB.min(effective)
                                            <= effective,
                                        "{ctx}: Test ate the Compile reserve"
                                    );
                                }
                                held.push(permit);
                            }
                            Err(refused) => {
                                assert_eq!(s.snapshot(), before, "{ctx}: 429 reserves nothing");
                                assert!(refused.retry_after_secs >= 1, "{ctx}");
                                if refused.reason == RejectReason::TestShedUnderPressure {
                                    yellow_sheds += 1;
                                }
                            }
                        }
                    }
                    if !held.is_empty() && rng.pick(4) == 0 {
                        let permit = held.swap_remove(rng.pick(held.len()));
                        end_job(permit, EXITS[rng.pick(EXITS.len())]);
                    }
                    check_invariants(&s, &held, &ctx);
                }
            }
        }
        assert_eq!(
            controller.effective_budget_mb(),
            BUDGET_MB,
            "seed {seed}: full recovery"
        );
        assert_eq!(s.rejected_total(JobLane::FastAst), 0, "seed {seed}");
        while !held.is_empty() {
            let permit = held.swap_remove(rng.pick(held.len()));
            end_job(permit, EXITS[rng.pick(EXITS.len())]);
        }
        check_invariants(&s, &held, &format!("seed {seed} drained"));
        let compile = s.try_admit_compile().unwrap();
        let cargo = s.try_admit_test(TestClass::Cargo).unwrap();
        drop((compile, cargo));
        assert!(s.snapshot().is_drained());
    }
    assert!(red_rejections > 0);
    assert!(yellow_sheds > 0, "Yellow never shed a Test");
}

/// Issue #305 DST: heavy Rust build page-cache churn filling cgroup `memory.current` to 92–99.8%
/// of `memory.max` with reclaimable `inactive_file + slab_reclaimable` must NEVER deadlock
/// admission in `pressure_red (0/0 MiB)`, while a genuine anonymous working-set spike still trips
/// `Red` and recovers cleanly even while clean page cache remains pinned at 98% of `memory.max`.
#[test]
fn server_scheduler_lanes_page_cache_churn_never_deadlocks_dst() {
    use sace_server::pressure::{
        CgroupMemoryMax, CgroupMemoryStat, MemInfo, cgroup_working_set_bytes, combine_sample,
    };

    const MIB: u64 = 1024 * 1024;
    const CGROUP_LIMIT_MB: u64 = 8_192;
    let host = MemInfo {
        total_mb: 32_768,
        available_mb: 24_576,
    };
    let cgroup_max = Some(CgroupMemoryMax::Bytes(CGROUP_LIMIT_MB * MIB));

    let mut churn_admitted = 0_u64;
    let mut genuine_red_rejections = 0_u64;
    let mut post_spike_admitted = 0_u64;

    for seed in 0..16_u64 {
        let s = Arc::new(LaneScheduler::new(BUDGET_MB, SLOTS).with_retry_seed(seed));
        let sampler = FakePressureSampler::default();
        let mut controller = PressureController::new(BUDGET_MB);
        let mut rng = Rng(seed ^ 0x3050_CACA);
        let mut held: Vec<BudgetPermit> = Vec::new();

        // Phase 0 (24 ticks): heavy build page-cache churn (92–99.8% raw `memory.current`,
        //   only 10–40% true working set) -> must stay Green and keep admitting heavy work.
        // Phase 1 (6 ticks): genuine anonymous working-set spike (88–95% anon) -> must trip Red.
        // Phase 2 (32 ticks): working set drops to 15% while clean page cache stays pinned at
        //   98% of `memory.max` -> must recover smoothly to full `BUDGET_MB` with zero deadlock.
        for tick in 0..62_usize {
            let ctx = format!("seed {seed} tick {tick}");
            let (raw_current_bytes, stat, expect_red) = if tick < 24 {
                let raw_pct_tenths = 920 + (rng.next() % 79); // 92.0% ..= 99.8%
                let raw_bytes = CGROUP_LIMIT_MB * MIB * raw_pct_tenths / 1000;
                let ws_pct = 10 + (rng.next() % 31); // 10% ..= 40% working set
                let ws_bytes = CGROUP_LIMIT_MB * MIB * ws_pct / 100;
                // Occasionally overshoot reclaimable by a few MiB to model racy kernel snapshots.
                let reclaimable = if rng.pick(8) == 0 {
                    raw_bytes.saturating_add(16 * MIB)
                } else {
                    raw_bytes.saturating_sub(ws_bytes)
                };
                let slab = reclaimable / 10;
                let inactive_file = reclaimable.saturating_sub(slab);
                (
                    raw_bytes,
                    CgroupMemoryStat {
                        inactive_file_bytes: inactive_file,
                        slab_reclaimable_bytes: slab,
                    },
                    false,
                )
            } else if tick < 30 {
                let anon_pct = 88 + (rng.next() % 8); // 88% ..= 95% working set
                let ws_bytes = CGROUP_LIMIT_MB * MIB * anon_pct / 100;
                let reclaimable = 128 * MIB;
                (
                    ws_bytes.saturating_add(reclaimable),
                    CgroupMemoryStat {
                        inactive_file_bytes: 96 * MIB,
                        slab_reclaimable_bytes: 32 * MIB,
                    },
                    true,
                )
            } else {
                // Clean page cache stays stuck at 98% raw usage, real working set is 15%.
                let raw_bytes = CGROUP_LIMIT_MB * MIB * 98 / 100;
                let ws_bytes = CGROUP_LIMIT_MB * MIB * 15 / 100;
                let reclaimable = raw_bytes.saturating_sub(ws_bytes);
                let slab = reclaimable / 8;
                (
                    raw_bytes,
                    CgroupMemoryStat {
                        inactive_file_bytes: reclaimable.saturating_sub(slab),
                        slab_reclaimable_bytes: slab,
                    },
                    false,
                )
            };

            let working_set = cgroup_working_set_bytes(raw_current_bytes, Some(stat));
            let sample = combine_sample(host, cgroup_max, Some(working_set), 0, 0);
            sampler.set(Some(sample));
            let level = controller.tick_and_apply(sampler.sample().as_ref(), &s);

            if expect_red {
                assert_eq!(
                    level,
                    PressureLevel::Red,
                    "{ctx}: real anon spike must trip Red"
                );
                assert_eq!(controller.effective_budget_mb(), 0, "{ctx}");
            } else {
                assert_eq!(
                    level,
                    PressureLevel::Green,
                    "{ctx}: reclaimable page cache must never trip Yellow/Red (sample={sample:?})"
                );
                if tick < 24 {
                    assert_eq!(
                        controller.effective_budget_mb(),
                        BUDGET_MB,
                        "{ctx}: budget must not shrink under page-cache churn"
                    );
                }
            }

            for _ in 0..4 {
                drop(s.admit_fast());
                let compile = rng.pick(2) == 0;
                let res = admit_heavy(&s, compile, CLASSES[rng.pick(3)]);
                if expect_red {
                    let err = res.expect_err("heavy work admitted under genuine anon Red");
                    assert_eq!(err.reason, RejectReason::PressureRed, "{ctx}");
                    genuine_red_rejections += 1;
                } else if let Ok(permit) = res {
                    if tick < 24 {
                        churn_admitted += 1;
                    } else {
                        post_spike_admitted += 1;
                    }
                    held.push(permit);
                }
                if !held.is_empty() && rng.pick(3) == 0 {
                    let permit = held.swap_remove(rng.pick(held.len()));
                    end_job(permit, EXITS[rng.pick(EXITS.len())]);
                }
                check_invariants(&s, &held, &ctx);
            }
        }

        assert_eq!(
            controller.effective_budget_mb(),
            BUDGET_MB,
            "seed {seed}: must fully recover while clean page cache remains at 98%"
        );
        while !held.is_empty() {
            let permit = held.swap_remove(rng.pick(held.len()));
            end_job(permit, EXITS[rng.pick(EXITS.len())]);
        }
        check_invariants(&s, &held, &format!("seed {seed} drained"));
        assert!(s.snapshot().is_drained());
    }

    assert!(
        churn_admitted > 0,
        "builds must be admitted during page-cache churn"
    );
    assert!(
        genuine_red_rejections > 0,
        "genuine anon spike must reject heavy work"
    );
    assert!(
        post_spike_admitted > 0,
        "builds must resume after spike despite 98% page cache"
    );
}

/// DST for Model 27 extensions (#102): Heavy compile cap + Express RAM reserve never starves
/// Express commits across arbitrary release sequences, while doc-only commits classify for
/// weight-0 `FastAst` bypass and manifests / `> MAX_EXPRESS_PACKAGES` classify `Heavy`.
#[test]
fn server_scheduler_lanes_heavy_compile_cap_never_starves_express_dst() {
    let aux: Vec<String> = Vec::new();
    assert!(is_doc_only_tx_paths(["README.md", "docs/notes.txt"], &aux));
    assert!(!is_doc_only_tx_paths(["CMakeLists.txt"], &aux));
    assert!(!is_doc_only_tx_paths(["requirements.txt"], &aux));
    assert_eq!(
        classify_compile_paths(["crates/a/Cargo.toml"], &aux),
        CompileClass::Heavy
    );
    assert_eq!(
        classify_compile_paths(["web/tsconfig.json"], &aux),
        CompileClass::Heavy
    );
    assert_eq!(
        classify_compile_paths(["web/package.json"], &aux),
        CompileClass::Heavy
    );
    let many_pkgs: Vec<String> = (0..=MAX_EXPRESS_PACKAGES)
        .map(|i| format!("crates/p{i}/src/lib.rs"))
        .collect();
    assert_eq!(
        classify_compile_paths(many_pkgs.iter().map(String::as_str), &aux),
        CompileClass::Heavy
    );

    for slots in 2..=6usize {
        let budget = u64::try_from(slots).unwrap() * COMPILE_WEIGHT_MB;
        for seed in 0..8u64 {
            let s = Arc::new(LaneScheduler::new(budget, slots).with_retry_seed(seed));
            let cap = s.max_heavy_compile_slots();
            assert!(cap >= 1 && cap < slots, "slots={slots} cap={cap}");
            let mut rng = Rng(seed.wrapping_add(u64::try_from(slots).unwrap() * 17));
            let mut heavy_held: Vec<BudgetPermit> = Vec::new();
            for step in 0..40 {
                if rng.pick(2) == 0 && !heavy_held.is_empty() {
                    let p = heavy_held.swap_remove(rng.pick(heavy_held.len()));
                    end_job(p, EXITS[rng.pick(EXITS.len())]);
                } else {
                    match s.try_admit_compile_class(CompileClass::Heavy) {
                        Ok(p) => heavy_held.push(p),
                        Err(err) => {
                            assert!(
                                matches!(
                                    err.reason,
                                    RejectReason::HeavyCompileCap
                                        | RejectReason::BudgetFull
                                        | RejectReason::NoFreeSlot
                                ),
                                "slots={slots} step={step}: {err:?}"
                            );
                        }
                    }
                }
                assert!(s.snapshot().heavy_compile_active <= cap);
                // While only Heavy compiles hold resources, an Express compile MUST succeed.
                if s.snapshot().used_mb + COMPILE_WEIGHT_MB <= budget
                    && s.snapshot().free_compile_slots > 0
                {
                    let express = s
                        .try_admit_compile_class(CompileClass::Express)
                        .expect("Heavy cap + Express reserve must prevent Express starvation");
                    heavy_held.push(express);
                    check_invariants(
                        &s,
                        &heavy_held,
                        &format!("slots={slots} seed={seed} step={step} +express"),
                    );
                    if let Some(p) = heavy_held.pop() {
                        end_job(p, Exit::Finish);
                    }
                } else {
                    panic!(
                        "slots={slots} step={step}: Heavy compiles alone starved Express! snap={:?}",
                        s.snapshot()
                    );
                }
                check_invariants(
                    &s,
                    &heavy_held,
                    &format!("slots={slots} seed={seed} step={step}"),
                );
                let _fast = s.admit_fast();
            }
            while let Some(p) = heavy_held.pop() {
                end_job(p, Exit::Finish);
            }
            check_invariants(&s, &heavy_held, "drained");
            assert_eq!(s.snapshot().heavy_compile_active, 0);
        }
    }
}

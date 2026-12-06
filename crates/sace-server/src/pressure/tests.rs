use super::{
    CgroupMemoryMax, CgroupMemoryStat, CgroupVersion, FALLBACK_STATIC_BUDGET_MB,
    FakePressureSampler, MIB, MemInfo, MemorySnapshot, PressureController, PressureLevel,
    PressureSample, PressureSampler, PressureThresholds, ProcCgroups, SystemPressureSampler,
    auto_static_budget_mb, cgroup_working_set_bytes, combine_sample, combine_sample_with_cgroup,
    detect_static_budget_mb, effective_cgroup_limit, parse_cgroup_memory_current,
    parse_cgroup_memory_max, parse_cgroup_v1_limit, parse_cgroup_v1_memory_stat,
    parse_cgroup_v2_memory_stat, parse_meminfo, parse_proc_self_cgroup, parse_psi_some_avg10,
};
use crate::scheduler::{LaneScheduler, TestClass};
use std::sync::Arc;

/// Verbatim shape of a Linux 6.x `/proc/meminfo` head.
const MEMINFO: &str = "MemTotal:       16303428 kB\nMemFree:          501234 kB\nMemAvailable:    8151714 kB\nBuffers:          123456 kB\nCached:          4567890 kB\nSwapCached:            0 kB\nSwapTotal:       2097148 kB\n";

/// Verbatim shape of `/proc/pressure/memory`.
const PSI_MEMORY: &str = "some avg10=12.34 avg60=5.00 avg300=1.25 total=987654\nfull avg10=3.10 avg60=1.00 avg300=0.50 total=123456\n";

/// `/proc/pressure/cpu` on kernels without a `full` line.
const PSI_CPU: &str = "some avg10=0.07 avg60=0.10 avg300=0.00 total=42\n";

fn sample(total: u64, available: u64, mem_psi: u32, cpu_psi: u32) -> PressureSample {
    PressureSample {
        mem_total_mb: total,
        mem_available_mb: available,
        mem_psi_hundredths: mem_psi,
        cpu_psi_hundredths: cpu_psi,
    }
}

#[test]
fn pressure_parses_real_proc_meminfo() {
    let mem = parse_meminfo(MEMINFO).unwrap();
    assert_eq!(mem.total_mb, 16_303_428 / 1024);
    assert_eq!(mem.available_mb, 8_151_714 / 1024);
    assert_eq!(parse_meminfo("MemFree: 1 kB\n"), None);
    assert_eq!(parse_meminfo("MemTotal: 0 kB\nMemAvailable: 0 kB\n"), None);
    assert_eq!(
        parse_meminfo("MemTotal: 1024 kB\nMemAvailable: 4096 kB\n").map(|m| m.available_mb),
        Some(1),
        "MemAvailable is clamped to MemTotal"
    );
}

#[test]
fn pressure_parses_psi_some_avg10_as_hundredths() {
    assert_eq!(parse_psi_some_avg10(PSI_MEMORY), Some(1234));
    assert_eq!(parse_psi_some_avg10(PSI_CPU), Some(7));
    assert_eq!(
        parse_psi_some_avg10("some avg10=100.00 avg60=0 total=0"),
        Some(10_000)
    );
    assert_eq!(
        parse_psi_some_avg10("some avg10=250.5 avg60=0"),
        Some(10_000)
    );
    assert_eq!(parse_psi_some_avg10("some avg10=5 avg60=0"), Some(500));
    assert_eq!(parse_psi_some_avg10("some avg10=1.239 avg60=0"), Some(123));
    assert_eq!(parse_psi_some_avg10("full avg10=1.00 avg60=0"), None);
    assert_eq!(parse_psi_some_avg10("some avg10=x.y avg60=0"), None);
}

#[test]
fn pressure_parses_cgroup_v2_memory_files() {
    assert_eq!(
        parse_cgroup_memory_max("max\n"),
        Some(CgroupMemoryMax::Unlimited)
    );
    assert_eq!(
        parse_cgroup_memory_max("8589934592\n"),
        Some(CgroupMemoryMax::Bytes(8_589_934_592))
    );
    assert_eq!(parse_cgroup_memory_max("lots"), None);
    assert_eq!(
        parse_cgroup_memory_current("1073741824\n"),
        Some(1_073_741_824)
    );
    assert_eq!(parse_cgroup_memory_current(""), None);
}

#[test]
fn pressure_cgroup_limit_caps_total_and_available() {
    let host = MemInfo {
        total_mb: 65_536,
        available_mb: 60_000,
    };
    let capped = combine_sample(
        host,
        Some(CgroupMemoryMax::Bytes(8 * 1024 * MIB)),
        Some(6 * 1024 * MIB),
        0,
        0,
    );
    assert_eq!(capped.mem_total_mb, 8192);
    assert_eq!(capped.mem_available_mb, 2048);
    assert_eq!(capped.available_pct(), 25);
    let unlimited = combine_sample(host, Some(CgroupMemoryMax::Unlimited), None, 0, 0);
    assert_eq!(unlimited.mem_total_mb, 65_536);
    assert_eq!(unlimited.mem_available_mb, 60_000);
    assert_eq!(PressureSample::default().available_pct(), 100);
}

#[test]
fn pressure_auto_static_budget_is_min_of_host_and_cgroup() {
    assert_eq!(auto_static_budget_mb(Some(16_000), None), 11_200);
    assert_eq!(
        auto_static_budget_mb(Some(16_000), Some(CgroupMemoryMax::Bytes(4096 * MIB))),
        3276
    );
    assert_eq!(
        auto_static_budget_mb(Some(16_000), Some(CgroupMemoryMax::Unlimited)),
        11_200
    );
    assert_eq!(
        auto_static_budget_mb(None, Some(CgroupMemoryMax::Bytes(10_000 * MIB))),
        8000
    );
    assert_eq!(auto_static_budget_mb(None, None), FALLBACK_STATIC_BUDGET_MB);
    assert!(detect_static_budget_mb() >= 1);
}

#[test]
fn proc_self_cgroup_names_the_v2_and_v1_memory_paths() {
    assert_eq!(
        parse_proc_self_cgroup("0::/system.slice/sace.service\n"),
        ProcCgroups {
            v2: Some("system.slice/sace.service".into()),
            v1_memory: None,
        }
    );
    assert_eq!(
        parse_proc_self_cgroup(
            "12:pids:/docker/abc\n4:cpuacct,memory:/docker/abc\n1:name=systemd:/docker/abc\n"
        ),
        ProcCgroups {
            v2: None,
            v1_memory: Some("docker/abc".into()),
        }
    );
    assert_eq!(parse_proc_self_cgroup("0::/\n").v2, Some(String::new()));
    assert_eq!(parse_proc_self_cgroup("garbage"), ProcCgroups::default());
    assert_eq!(
        parse_cgroup_v1_limit("536870912\n"),
        Some(CgroupMemoryMax::Bytes(536_870_912))
    );
    assert_eq!(
        parse_cgroup_v1_limit("9223372036854771712\n"),
        Some(CgroupMemoryMax::Unlimited)
    );
    assert_eq!(parse_cgroup_v1_limit("max"), None);
}

/// #221: a systemd `MemoryMax=` on the service's own (non-root) cgroup, and a cgroup v1
/// container limit, both bind the budget.
#[test]
fn pressure_system_sampler_finds_non_root_v2_and_v1_limits() {
    let root = std::env::temp_dir().join(format!(
        "sace-pressure-cgroups-{}-{}",
        std::process::id(),
        line!()
    ));
    let proc_root = root.join("proc");
    let cgroup_root = root.join("cgroup");
    let service = cgroup_root.join("system.slice/sace.service");
    std::fs::create_dir_all(proc_root.join("self")).unwrap();
    std::fs::create_dir_all(&service).unwrap();
    std::fs::write(proc_root.join("meminfo"), MEMINFO).unwrap();
    std::fs::write(
        proc_root.join("self/cgroup"),
        "0::/system.slice/sace.service\n",
    )
    .unwrap();
    std::fs::write(cgroup_root.join("system.slice/memory.max"), "max\n").unwrap();
    std::fs::write(service.join("memory.max"), "1073741824\n").unwrap();
    std::fs::write(service.join("memory.current"), "104857600\n").unwrap();
    let sampler = SystemPressureSampler::with_roots(&proc_root, &cgroup_root);
    assert_eq!(
        sampler.read_cgroup_max(),
        Some(CgroupMemoryMax::Bytes(1_073_741_824))
    );
    let got = sampler.sample().unwrap();
    assert_eq!(got.mem_total_mb, 1024);
    assert_eq!(got.mem_available_mb, 924);

    // cgroup v1 inside a container: `/proc/self/cgroup` names the host-side path, the
    // namespaced mount shows the container's own cgroup at the controller root.
    let v1_root = root.join("cgroup-v1");
    std::fs::create_dir_all(v1_root.join("memory")).unwrap();
    std::fs::write(proc_root.join("self/cgroup"), "4:memory:/docker/abc\n").unwrap();
    std::fs::write(v1_root.join("memory/memory.limit_in_bytes"), "536870912\n").unwrap();
    std::fs::write(v1_root.join("memory/memory.usage_in_bytes"), "0\n").unwrap();
    let v1 = SystemPressureSampler::with_roots(&proc_root, &v1_root);
    assert_eq!(
        v1.read_cgroup_max(),
        Some(CgroupMemoryMax::Bytes(536_870_912))
    );
    assert_eq!(v1.sample().unwrap().mem_total_mb, 512);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn pressure_system_sampler_reads_proc_and_cgroup_roots() {
    let root = std::env::temp_dir().join(format!(
        "sace-pressure-sampler-{}-{}",
        std::process::id(),
        line!()
    ));
    let proc_root = root.join("proc");
    let cgroup_root = root.join("cgroup");
    std::fs::create_dir_all(proc_root.join("pressure")).unwrap();
    std::fs::create_dir_all(&cgroup_root).unwrap();
    std::fs::write(proc_root.join("meminfo"), MEMINFO).unwrap();
    std::fs::write(proc_root.join("pressure").join("memory"), PSI_MEMORY).unwrap();
    std::fs::write(proc_root.join("pressure").join("cpu"), PSI_CPU).unwrap();
    std::fs::write(cgroup_root.join("memory.max"), "8589934592\n").unwrap();
    std::fs::write(cgroup_root.join("memory.current"), "2147483648\n").unwrap();

    let sampler = SystemPressureSampler::with_roots(&proc_root, &cgroup_root);
    let got = sampler.sample().unwrap();
    assert_eq!(got.mem_total_mb, 8192);
    assert_eq!(got.mem_available_mb, 6144);
    assert_eq!(got.mem_psi_hundredths, 1234);
    assert_eq!(got.cpu_psi_hundredths, 7);
    assert_eq!(
        sampler.read_cgroup_max(),
        Some(CgroupMemoryMax::Bytes(8_589_934_592))
    );

    std::fs::remove_file(proc_root.join("pressure").join("memory")).unwrap();
    std::fs::write(cgroup_root.join("memory.max"), "max\n").unwrap();
    let no_psi = sampler.sample().unwrap();
    assert_eq!(
        no_psi.mem_psi_hundredths, 0,
        "missing PSI reads as no pressure"
    );
    assert_eq!(no_psi.mem_total_mb, 16_303_428 / 1024);

    let missing = SystemPressureSampler::with_roots(root.join("nope"), root.join("nope"));
    assert_eq!(
        missing.sample(),
        None,
        "no /proc (macOS, Windows): no sample"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn pressure_thresholds_classify_green_yellow_red() {
    let t = PressureThresholds::default();
    assert_eq!(t.classify(&sample(1000, 500, 0, 0)), PressureLevel::Green);
    assert_eq!(t.classify(&sample(1000, 300, 0, 0)), PressureLevel::Green);
    assert_eq!(t.classify(&sample(1000, 299, 0, 0)), PressureLevel::Yellow);
    assert_eq!(t.classify(&sample(1000, 150, 0, 0)), PressureLevel::Yellow);
    assert_eq!(t.classify(&sample(1000, 149, 0, 0)), PressureLevel::Red);
    assert_eq!(
        t.classify(&sample(1000, 900, 1000, 0)),
        PressureLevel::Yellow
    );
    assert_eq!(
        t.classify(&sample(1000, 900, 0, 8000)),
        PressureLevel::Yellow
    );
    assert_eq!(t.classify(&sample(1000, 900, 4000, 0)), PressureLevel::Red);
    assert_eq!(PressureLevel::Red.gauge(), 2);
    assert_eq!(PressureLevel::Yellow.name(), "yellow");
}

/// Green -> Yellow -> Red -> Green: multiplicative decrease to the Yellow floor, `0` on Red
/// (heavy lanes `429`, `FastAst` open), then additive recovery that never overshoots.
#[test]
fn pressure_aimd_controller_green_yellow_red_green() {
    let scheduler = Arc::new(LaneScheduler::new(8192, 2));
    let mut c = PressureController::new(8192);
    assert_eq!(c.additive_step_mb(), 512);
    let green = sample(16_000, 12_000, 0, 0);
    let yellow = sample(16_000, 3_000, 0, 0);
    let red = sample(16_000, 1_000, 0, 0);

    assert_eq!(
        c.tick_and_apply(Some(&green), &scheduler),
        PressureLevel::Green
    );
    assert_eq!(c.effective_budget_mb(), 8192);

    let mut yellow_steps = Vec::new();
    for _ in 0..5 {
        assert_eq!(
            c.tick_and_apply(Some(&yellow), &scheduler),
            PressureLevel::Yellow
        );
        yellow_steps.push(c.effective_budget_mb());
    }
    assert_eq!(yellow_steps, vec![5734, 4013, 2809, 2048, 2048]);
    assert_eq!(scheduler.snapshot().effective_budget_mb, 2048);
    assert_eq!(
        scheduler
            .try_admit_test(TestClass::Cargo)
            .unwrap_err()
            .reason,
        crate::scheduler::RejectReason::TestShedUnderPressure
    );

    assert_eq!(c.tick_and_apply(Some(&red), &scheduler), PressureLevel::Red);
    assert_eq!(c.effective_budget_mb(), 0);
    assert!(scheduler.try_admit_compile().is_err());
    let fast = scheduler.admit_fast();
    drop(fast);

    assert_eq!(
        c.tick_and_apply(Some(&yellow), &scheduler),
        PressureLevel::Yellow
    );
    assert_eq!(
        c.effective_budget_mb(),
        512,
        "Yellow after Red climbs toward its floor"
    );

    let mut previous = c.effective_budget_mb();
    for _ in 0..32 {
        c.tick_and_apply(Some(&green), &scheduler);
        let now = c.effective_budget_mb();
        assert!(now >= previous && now - previous <= 512 && now <= 8192);
        previous = now;
    }
    assert_eq!(c.effective_budget_mb(), 8192);
    assert_eq!(c.tick(None), PressureLevel::Green, "no OS data: Green");
    assert_eq!(c.static_budget_mb(), 8192);
    assert_eq!(c.level(), PressureLevel::Green);
    assert!(scheduler.try_admit_compile().is_ok());
}

#[test]
fn pressure_fake_sampler_replays_what_was_set() {
    let fake = FakePressureSampler::new(None);
    assert_eq!(fake.sample(), None);
    let s = sample(100, 10, 0, 0);
    fake.set(Some(s));
    assert_eq!(fake.sample(), Some(s));
    let boxed: Box<dyn PressureSampler> = Box::new(fake);
    assert_eq!(boxed.sample(), Some(s));
}

#[test]
fn pressure_cgroup_v2_reclaimable_page_cache_never_triggers_red() {
    let root = std::env::temp_dir().join(format!(
        "sace-pressure-v2-cache-{}-{}",
        std::process::id(),
        line!()
    ));
    let proc_root = root.join("proc");
    let cgroup_root = root.join("cgroup");
    std::fs::create_dir_all(&proc_root).unwrap();
    std::fs::create_dir_all(&cgroup_root).unwrap();
    std::fs::write(proc_root.join("meminfo"), MEMINFO).unwrap();
    // 8 GiB cgroup limit, 99% current usage (8110 MiB), of which 76% is inactive_file
    // and 8% is slab_reclaimable -> 15% working set (1228 MiB), ~85% available -> Green.
    let limit_bytes = 8192 * MIB;
    let current_bytes = 8110 * MIB;
    let inactive_file_bytes = 6226 * MIB;
    let slab_reclaimable_bytes = 656 * MIB;
    std::fs::write(cgroup_root.join("memory.max"), format!("{limit_bytes}\n")).unwrap();
    std::fs::write(
        cgroup_root.join("memory.current"),
        format!("{current_bytes}\n"),
    )
    .unwrap();
    std::fs::write(
        cgroup_root.join("memory.stat"),
        format!(
            "anon 1287651328\nfile 6800000000\ninactive_file {inactive_file_bytes}\nslab_reclaimable {slab_reclaimable_bytes}\nslab_unreclaimable 10485760\n"
        ),
    )
    .unwrap();

    let sampler = SystemPressureSampler::with_roots(&proc_root, &cgroup_root);
    let got = sampler.sample().unwrap();
    assert_eq!(got.mem_total_mb, 8192);
    // Working set = 8110 - (6226 + 656) = 1228 MiB -> cgroup headroom = 6964 MiB (~85%).
    assert_eq!(got.mem_available_mb, 6964);
    assert_eq!(
        PressureThresholds::default().classify(&got),
        PressureLevel::Green,
        "clean build page cache must never trigger pressure_red"
    );
    let snap = MemorySnapshot::capture(&sampler);
    let cg = snap.cgroup.unwrap();
    assert_eq!(cg.version, CgroupVersion::V2);
    assert_eq!(cg.current_bytes, Some(current_bytes));
    assert_eq!(cg.working_set_bytes, Some(1228 * MIB));
    assert_eq!(snap.sample, Some(got));
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn pressure_cgroup_v2_high_anonymous_working_set_triggers_red() {
    let root = std::env::temp_dir().join(format!(
        "sace-pressure-v2-anon-red-{}-{}",
        std::process::id(),
        line!()
    ));
    let proc_root = root.join("proc");
    let cgroup_root = root.join("cgroup");
    std::fs::create_dir_all(&proc_root).unwrap();
    std::fs::create_dir_all(&cgroup_root).unwrap();
    std::fs::write(proc_root.join("meminfo"), MEMINFO).unwrap();
    // 8 GiB cgroup limit, 7680 MiB used, only 128 MiB reclaimable -> 7552 MiB working set
    // (~92% used, ~7.8% available < 15% red threshold).
    let limit_bytes = 8192 * MIB;
    let current_bytes = 7680 * MIB;
    let inactive_file_bytes = 100 * MIB;
    let slab_reclaimable_bytes = 28 * MIB;
    std::fs::write(cgroup_root.join("memory.max"), format!("{limit_bytes}\n")).unwrap();
    std::fs::write(
        cgroup_root.join("memory.current"),
        format!("{current_bytes}\n"),
    )
    .unwrap();
    std::fs::write(
        cgroup_root.join("memory.stat"),
        format!(
            "anon {}\ninactive_file {inactive_file_bytes}\nslab_reclaimable {slab_reclaimable_bytes}\n",
            7500 * MIB
        ),
    )
    .unwrap();

    let sampler = SystemPressureSampler::with_roots(&proc_root, &cgroup_root);
    let got = sampler.sample().unwrap();
    assert_eq!(got.mem_total_mb, 8192);
    assert_eq!(got.mem_available_mb, 640);
    assert_eq!(
        PressureThresholds::default().classify(&got),
        PressureLevel::Red
    );

    let scheduler = Arc::new(LaneScheduler::new(4096, 2));
    let mut controller = PressureController::new(4096);
    assert_eq!(
        controller.tick_and_apply(Some(&got), &scheduler),
        PressureLevel::Red
    );
    assert_eq!(controller.effective_budget_mb(), 0);
    assert_eq!(
        scheduler.try_admit_compile().unwrap_err().reason,
        crate::scheduler::RejectReason::PressureRed
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn pressure_cgroup_v1_total_inactive_file_and_stat_fallbacks() {
    let root = std::env::temp_dir().join(format!(
        "sace-pressure-v1-stat-{}-{}",
        std::process::id(),
        line!()
    ));
    let proc_root = root.join("proc");
    let cgroup_root = root.join("cgroup");
    let v1_mem = cgroup_root.join("memory");
    std::fs::create_dir_all(proc_root.join("self")).unwrap();
    std::fs::create_dir_all(&v1_mem).unwrap();
    std::fs::write(proc_root.join("meminfo"), MEMINFO).unwrap();
    std::fs::write(proc_root.join("self/cgroup"), "4:memory:/docker/abc\n").unwrap();

    // 4 GiB limit, 4000 MiB raw usage (~97.6%).
    let limit_bytes = 4096 * MIB;
    let usage_bytes = 4000 * MIB;
    std::fs::write(
        v1_mem.join("memory.limit_in_bytes"),
        format!("{limit_bytes}\n"),
    )
    .unwrap();
    std::fs::write(
        v1_mem.join("memory.usage_in_bytes"),
        format!("{usage_bytes}\n"),
    )
    .unwrap();

    // 1) Prefers hierarchical `total_inactive_file` (3300 MiB) over local `inactive_file`.
    std::fs::write(
        v1_mem.join("memory.stat"),
        format!(
            "inactive_file {}\ntotal_inactive_file {}\nrss {}\n",
            200 * MIB,
            3300 * MIB,
            600 * MIB
        ),
    )
    .unwrap();
    let sampler = SystemPressureSampler::with_roots(&proc_root, &cgroup_root);
    let snap = MemorySnapshot::capture(&sampler);
    let cg = snap.cgroup.unwrap();
    assert_eq!(cg.version, CgroupVersion::V1);
    assert_eq!(cg.working_set_bytes, Some(700 * MIB));
    let got = snap.sample.unwrap();
    assert_eq!(got.mem_total_mb, 4096);
    assert_eq!(got.mem_available_mb, 3396);
    assert_eq!(
        PressureThresholds::default().classify(&got),
        PressureLevel::Green
    );

    // 2) Falls back to `inactive_file` when `total_inactive_file` is absent.
    std::fs::write(
        v1_mem.join("memory.stat"),
        format!("inactive_file {}\nrss {}\n", 3000 * MIB, 900 * MIB),
    )
    .unwrap();
    let fallback_local = sampler.sample().unwrap();
    assert_eq!(fallback_local.mem_available_mb, 3096);
    assert_eq!(
        PressureThresholds::default().classify(&fallback_local),
        PressureLevel::Green
    );

    // 3) Malformed `memory.stat` degrades monotonically to raw `usage_in_bytes`.
    std::fs::write(
        v1_mem.join("memory.stat"),
        "total_inactive_file not_a_number\ninactive_file -5\ngarbage_only\n",
    )
    .unwrap();
    let malformed = sampler.sample().unwrap();
    assert_eq!(malformed.mem_available_mb, 96);
    assert_eq!(
        PressureThresholds::default().classify(&malformed),
        PressureLevel::Red
    );

    // 4) Missing `memory.stat` degrades monotonically to raw `usage_in_bytes`.
    std::fs::remove_file(v1_mem.join("memory.stat")).unwrap();
    let missing_stat = MemorySnapshot::capture(&sampler);
    assert_eq!(missing_stat.cgroup.unwrap().stat, None);
    assert_eq!(
        missing_stat.cgroup.unwrap().working_set_bytes,
        Some(usage_bytes)
    );
    assert_eq!(missing_stat.sample.unwrap().mem_available_mb, 96);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn pressure_cgroup_v2_memory_high_unlimited_and_saturation_edge_cases() {
    let overflow_stat = CgroupMemoryStat {
        inactive_file_bytes: u64::MAX,
        slab_reclaimable_bytes: 4096,
    };
    assert_eq!(overflow_stat.reclaimable_bytes(), u64::MAX);
    assert_eq!(cgroup_working_set_bytes(1024 * MIB, Some(overflow_stat)), 0);
    assert_eq!(cgroup_working_set_bytes(1024 * MIB, None), 1024 * MIB);
    assert_eq!(
        parse_cgroup_v2_memory_stat("inactive_file bad\nslab_reclaimable 4096\n"),
        CgroupMemoryStat {
            inactive_file_bytes: 0,
            slab_reclaimable_bytes: 4096,
        }
    );
    assert_eq!(
        parse_cgroup_v1_memory_stat("total_inactive_file 2048\ninactive_file 1024\n"),
        CgroupMemoryStat {
            inactive_file_bytes: 2048,
            slab_reclaimable_bytes: 0,
        }
    );

    assert_eq!(
        effective_cgroup_limit(
            CgroupMemoryMax::Unlimited,
            Some(CgroupMemoryMax::Bytes(4096 * MIB))
        ),
        CgroupMemoryMax::Bytes(4096 * MIB)
    );
    assert_eq!(
        effective_cgroup_limit(
            CgroupMemoryMax::Bytes(8192 * MIB),
            Some(CgroupMemoryMax::Bytes(4096 * MIB))
        ),
        CgroupMemoryMax::Bytes(4096 * MIB)
    );
    assert_eq!(
        effective_cgroup_limit(
            CgroupMemoryMax::Bytes(8192 * MIB),
            Some(CgroupMemoryMax::Bytes(0))
        ),
        CgroupMemoryMax::Bytes(8192 * MIB)
    );
    assert_eq!(
        effective_cgroup_limit(CgroupMemoryMax::Unlimited, Some(CgroupMemoryMax::Unlimited)),
        CgroupMemoryMax::Unlimited
    );

    let host = MemInfo {
        total_mb: 16_384,
        available_mb: 12_000,
    };
    let zero_limit = combine_sample(host, Some(CgroupMemoryMax::Bytes(0)), Some(0), 0, 0);
    assert_eq!(zero_limit.mem_total_mb, 16_384);
    assert_eq!(zero_limit.mem_available_mb, 12_000);

    // Monotonicity: increasing reclaimable page cache never reduces available memory.
    let mut prev_avail = 0_u64;
    for reclaimable_mb in (0..=8192_u64).step_by(256) {
        let ws = cgroup_working_set_bytes(
            8000 * MIB,
            Some(CgroupMemoryStat {
                inactive_file_bytes: reclaimable_mb * MIB,
                slab_reclaimable_bytes: 0,
            }),
        );
        let s = combine_sample(
            host,
            Some(CgroupMemoryMax::Bytes(8192 * MIB)),
            Some(ws),
            0,
            0,
        );
        assert!(
            s.mem_available_mb >= prev_avail,
            "available_mb must be monotonic as reclaimable cache grows"
        );
        prev_avail = s.mem_available_mb;
    }

    // End-to-end `memory.max == "max"` with tighter `memory.high` + snapshot race.
    let root = std::env::temp_dir().join(format!(
        "sace-pressure-v2-high-{}-{}",
        std::process::id(),
        line!()
    ));
    let proc_root = root.join("proc");
    let cgroup_root = root.join("cgroup");
    std::fs::create_dir_all(&proc_root).unwrap();
    std::fs::create_dir_all(&cgroup_root).unwrap();
    std::fs::write(proc_root.join("meminfo"), MEMINFO).unwrap();
    std::fs::write(cgroup_root.join("memory.max"), "max\n").unwrap();
    std::fs::write(cgroup_root.join("memory.high"), format!("{}\n", 4096 * MIB)).unwrap();
    std::fs::write(
        cgroup_root.join("memory.current"),
        format!("{}\n", 3900 * MIB),
    )
    .unwrap();
    // Kernel snapshot skew: reclaimable > current -> working set saturates at 0.
    std::fs::write(
        cgroup_root.join("memory.stat"),
        format!(
            "inactive_file {}\nslab_reclaimable {}\n",
            3500 * MIB,
            600 * MIB
        ),
    )
    .unwrap();
    let sampler = SystemPressureSampler::with_roots(&proc_root, &cgroup_root);
    let snap = MemorySnapshot::capture(&sampler);
    let cg = snap.cgroup.unwrap();
    assert_eq!(cg.memory_max, CgroupMemoryMax::Unlimited);
    assert_eq!(cg.memory_high, Some(CgroupMemoryMax::Bytes(4096 * MIB)));
    assert_eq!(cg.effective_limit, CgroupMemoryMax::Bytes(4096 * MIB));
    assert_eq!(cg.working_set_bytes, Some(0));
    let combined = combine_sample_with_cgroup(host, Some(cg), 0, 0);
    assert_eq!(combined.mem_total_mb, 4096);
    assert_eq!(combined.mem_available_mb, 4096);
    let _ = std::fs::remove_dir_all(&root);
}

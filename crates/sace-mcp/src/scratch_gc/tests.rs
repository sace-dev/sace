use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use super::{
    LEGACY_TARGET_ROOT, PidLiveness, PidProbe, RemovalReason, SCRATCH_PREFIXES, ScratchGcConfig,
    ScratchKind, ScratchSweepConfig, ScratchSweepReport, TARGET_ROOT, classify_scratch,
    cleanup_own_targets, parse_slot_staging_pid, parse_slot_workspace_pid, parse_target_pid,
    probe_pid, remove_dir_all_forced, slot_workspace_name, sweep_stale_scratch,
    sweep_stale_scratch_with,
};

const DEAD: u32 = 999_999;
const ALIVE: u32 = 4_242;
const UNKNOWN: u32 = 4_343;
const HASH: &str = "0123456789abcdef";
const PAYLOAD: &[u8] = b"0123456789";
const HOUR: Duration = Duration::from_hours(1);

/// A fake `<temp>` root (NEVER the real temp dir's SACE entries), removed on drop.
struct FakeTemp(PathBuf);

impl FakeTemp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!(
            "sace-scratch-gc-unit-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&root).unwrap();
        Self(root)
    }

    /// `<root>/<rel>/` holding a 10-byte payload file.
    fn dir(&self, rel: &str) -> PathBuf {
        let dir = self.0.join(rel);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("payload.bin"), PAYLOAD).unwrap();
        dir
    }

    fn target(&self, pid: u32) -> PathBuf {
        self.dir(&format!("{TARGET_ROOT}/{HASH}-p{pid}"))
    }

    /// The filesystem's "now": the mtime of a file written after every fixture entry.
    fn clock(&self) -> SystemTime {
        let marker = self.0.join("clock-marker");
        fs::write(&marker, b"").unwrap();
        fs::metadata(&marker).unwrap().modified().unwrap()
    }

    fn sweep(&self, now: SystemTime, probe: &FakeProbe) -> ScratchSweepReport {
        sweep_stale_scratch_with(&self.0, &config(now), probe, &AtomicBool::new(false))
    }
}

impl Drop for FakeTemp {
    fn drop(&mut self) {
        let _cleanup = remove_dir_all_forced(&self.0);
    }
}

/// Fixed answers; any other PID is `Unknown`.
struct FakeProbe(BTreeMap<u32, PidLiveness>);

impl PidProbe for FakeProbe {
    fn liveness(&self, pid: u32) -> PidLiveness {
        self.0.get(&pid).copied().unwrap_or(PidLiveness::Unknown)
    }
}

fn standard_probe() -> FakeProbe {
    FakeProbe(BTreeMap::from([
        (DEAD, PidLiveness::Dead),
        (ALIVE, PidLiveness::Alive),
        (UNKNOWN, PidLiveness::Unknown),
    ]))
}

fn config(now: SystemTime) -> ScratchSweepConfig {
    let mut config = ScratchSweepConfig::new(now);
    config.max_age = HOUR;
    config
}

fn make_read_only(path: &Path) {
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions).unwrap();
}

#[test]
fn names_are_parsed_strictly() {
    assert_eq!(parse_target_pid("0123456789abcdef-p42"), Some(42));
    assert_eq!(parse_target_pid("0123456789abcdef-p1"), Some(1));
    assert_eq!(parse_target_pid("0123456789abcdef-p12"), Some(12));
    for bad in [
        "0123456789ABCDEF-p42",
        "0123456789abcde-p42",
        "0123456789abcdef0-p42",
        "0123456789abcdef-p",
        "0123456789abcdef-p42x",
        "0123456789abcdef-p-1",
        "0123456789abcdef-p0",
        "0123456789abcdef-p42-p3",
        "0123456789abcdef-p99999999999",
        "0123456789abcdef_p42",
        "zzzzzzzzzzzzzzzz-p42",
    ] {
        assert_eq!(parse_target_pid(bad), None, "{bad}");
    }
    assert_eq!(
        classify_scratch("sace-run-tests-12-3"),
        Some((ScratchKind::RunTests, 12))
    );
    assert_eq!(
        classify_scratch("sace-exportpr-12-0"),
        Some((ScratchKind::ExportPr, 12))
    );
    assert_eq!(
        classify_scratch("sace-export-pr-7-1"),
        Some((ScratchKind::ExportPr, 7))
    );
    for bad in [
        "sace-run-tests-stable-slots",
        "sace-run-tests-12",
        "sace-run-tests-12-",
        "sace-run-tests-x-1",
        "sace-run-tests-12-3-4",
        "sace-run-tests--1",
        "sace-run-tests-0-1",
        "sace-exportpr-12",
        "sace-syncgit-12-0",
        "sace-test-target",
        "other",
    ] {
        assert_eq!(classify_scratch(bad), None, "{bad}");
    }
}

#[test]
fn dead_owner_target_dir_with_read_only_tree_is_removed() {
    let temp = FakeTemp::new();
    let dead = temp.target(DEAD);
    let nested = dead.join("deps").join("read-only");
    fs::create_dir_all(&nested).unwrap();
    fs::write(nested.join("artifact.rlib"), b"abc").unwrap();
    make_read_only(&nested.join("artifact.rlib"));
    make_read_only(&nested);
    make_read_only(&dead.join("payload.bin"));

    let report = temp.sweep(temp.clock(), &standard_probe());

    assert!(!dead.exists(), "{report:?}");
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.removed.len(), 1);
    assert_eq!(report.removed[0].kind, ScratchKind::TargetDir);
    assert_eq!(report.removed[0].reason, RemovalReason::DeadOwner);
    assert_eq!(report.reclaimed_bytes, 13);
    assert!(
        temp.0.join(TARGET_ROOT).is_dir(),
        "only the entry is removed"
    );
}

#[test]
fn every_scratch_prefix_is_classified_by_the_one_table() {
    for (prefix, kind) in SCRATCH_PREFIXES {
        assert_eq!(classify_scratch(&format!("{prefix}12-3")), Some((kind, 12)));
        assert_eq!(classify_scratch(&format!("{prefix}12")), None);
    }
    assert_eq!(
        classify_scratch("sace-sync-7-0"),
        Some((ScratchKind::Sync, 7))
    );
    assert_eq!(
        classify_scratch("sace-slice-7-0"),
        Some((ScratchKind::Slice, 7))
    );
    assert_eq!(classify_scratch("sace-syncgit-7-0"), None);
    assert_eq!(parse_slot_workspace_pid("workspace-r-p42-slot-0"), Some(42));
    assert_eq!(
        parse_slot_workspace_pid("workspace-my%2Drepo-p1-p42-slot-13"),
        Some(42)
    );
    for bad in [
        "workspace--p42-slot-0",
        "workspace-r-p42-slot-",
        "workspace-r-p42-slot-x",
        "workspace-r-p0-slot-1",
        "workspace-r-42-slot-1",
        "workspaces-r-p42-slot-1",
        "slot-3",
    ] {
        assert_eq!(parse_slot_workspace_pid(bad), None, "{bad}");
    }
}

#[test]
fn dead_owners_slot_workspaces_under_warm_roots_are_reaped() {
    let temp = FakeTemp::new();
    let warm = temp.0.join("warm");
    let dead = temp.dir(&format!("warm/workspace-repo-p{DEAD}-slot-0"));
    let alive = temp.dir(&format!("warm/workspace-repo-p{ALIVE}-slot-0"));
    let shared_target = temp.dir("warm/slot-0");
    let sync = temp.dir(&format!("sace-sync-{DEAD}-1"));
    let slice = temp.dir(&format!("sace-slice-{DEAD}-2"));
    let mut config = config(temp.clock() + HOUR * 2);
    config.workspace_roots = vec![warm];

    let report =
        sweep_stale_scratch_with(&temp.0, &config, &standard_probe(), &AtomicBool::new(false));

    assert!(!dead.exists(), "{report:?}");
    assert!(!sync.exists(), "{report:?}");
    assert!(!slice.exists(), "{report:?}");
    assert!(alive.join("payload.bin").is_file());
    assert!(shared_target.join("payload.bin").is_file());
    let kinds: Vec<ScratchKind> = report.removed.iter().map(|r| r.kind).collect();
    assert!(kinds.contains(&ScratchKind::SlotWorkspace), "{kinds:?}");
    assert!(kinds.contains(&ScratchKind::Sync), "{kinds:?}");
    assert!(kinds.contains(&ScratchKind::Slice), "{kinds:?}");
}

#[test]
fn compact_and_legacy_slot_and_target_names_are_parsed_strictly() {
    // Compact (#282) and legacy target dir names.
    assert_eq!(parse_target_pid("01234567-p42"), Some(42));
    assert_eq!(parse_target_pid("0123456789abcdef-p42"), Some(42));
    for bad in [
        "0123456-p42",
        "012345678-p42",
        "0123456G-p42",
        "01234567-p0",
    ] {
        assert_eq!(parse_target_pid(bad), None, "{bad}");
    }
    // Compact slot workspaces round-trip their PID; the name stays short.
    let name = slot_workspace_name("my-repo-pool-3", 4_242, 1);
    assert_eq!(parse_slot_workspace_pid(&name), Some(4_242), "{name}");
    assert!(
        name.starts_with("w-") && name.ends_with("-p4242-s1"),
        "{name}"
    );
    assert!(name.len() <= 2 + 8 + 2 + 10 + 2 + 3, "{name}");
    assert_ne!(name, slot_workspace_name("other-pool-3", 4_242, 1));
    assert_ne!(name, slot_workspace_name("my-repo-pool-3", 4_242, 2));
    assert_ne!(name, slot_workspace_name("my-repo-pool-3", 4_243, 1));
    for bad in [
        "w-0123456-p42-s0",
        "w-0123456789-p42-s0",
        "w-0123456Z-p42-s0",
        "w-01234567-p42-s",
        "w-01234567-p42-sx",
        "w-01234567-p0-s1",
        "w-01234567-42-s1",
        "w-01234567-p42-slot-1",
    ] {
        assert_eq!(parse_slot_workspace_pid(bad), None, "{bad}");
    }
    // Compact and legacy staging siblings.
    assert_eq!(parse_slot_staging_pid(".st-42-7"), Some(42));
    assert_eq!(
        parse_slot_staging_pid(".workspace-repo-pool-1-p9-slot-0.staging-42-7"),
        Some(42)
    );
    for bad in [
        ".st-42",
        ".st-0-1",
        ".st-x-1",
        ".st42-1",
        "st-42-1",
        ".workspace-repo-p9-slot-0.staging-42",
        ".other.staging-42-7",
        ".fingerprint",
    ] {
        assert_eq!(parse_slot_staging_pid(bad), None, "{bad}");
    }
}

#[test]
fn compact_and_legacy_target_roots_and_slot_dirs_are_both_reaped() {
    let temp = FakeTemp::new();
    let compact = temp.dir(&format!("{TARGET_ROOT}/01234567-p{DEAD}"));
    let legacy = temp.dir(&format!("{LEGACY_TARGET_ROOT}/{HASH}-p{DEAD}"));
    let compact_alive = temp.dir(&format!("{TARGET_ROOT}/01234567-p{ALIVE}"));
    let warm = temp.0.join("warm");
    let workspace = slot_workspace_name("repo-pool-1", DEAD, 0);
    let compact_ws = temp.dir(&format!("warm/{workspace}"));
    let legacy_ws = temp.dir(&format!("warm/workspace-repo-pool-1-p{DEAD}-slot-0"));
    let compact_staging = temp.dir(&format!("warm/.st-{DEAD}-3"));
    let legacy_staging = temp.dir(&format!(
        "warm/.workspace-repo-pool-1-p{DEAD}-slot-0.staging-{DEAD}-4"
    ));
    let live_staging = temp.dir(&format!("warm/.st-{ALIVE}-3"));
    let mut config = config(temp.clock() + HOUR * 2);
    config.workspace_roots = vec![warm];

    let report =
        sweep_stale_scratch_with(&temp.0, &config, &standard_probe(), &AtomicBool::new(false));

    for gone in [
        &compact,
        &legacy,
        &compact_ws,
        &legacy_ws,
        &compact_staging,
        &legacy_staging,
    ] {
        assert!(!gone.exists(), "{}: {report:?}", gone.display());
    }
    assert!(compact_alive.join("payload.bin").is_file());
    assert!(live_staging.join("payload.bin").is_file());
    let count = |kind| report.removed.iter().filter(|r| r.kind == kind).count();
    assert_eq!(count(ScratchKind::TargetDir), 2, "{report:?}");
    assert_eq!(count(ScratchKind::SlotWorkspace), 2, "{report:?}");
    assert_eq!(count(ScratchKind::SlotStaging), 2, "{report:?}");
}

#[test]
fn cleanup_own_targets_covers_compact_and_legacy_roots() {
    let temp = FakeTemp::new();
    let compact = temp.dir(&format!("{TARGET_ROOT}/01234567-p7"));
    let legacy = temp.dir(&format!("{LEGACY_TARGET_ROOT}/{HASH}-p7"));
    let other = temp.dir(&format!("{TARGET_ROOT}/01234567-p8"));

    let report = cleanup_own_targets(&temp.0, 7);

    assert!(!compact.exists() && !legacy.exists(), "{report:?}");
    assert!(other.is_dir());
    assert_eq!(report.removed.len(), 2);
}

#[test]
fn scratch_gc_config_sweeps_every_extra_root_once() {
    let temp = FakeTemp::new();
    let short = FakeTemp::new();
    let gc = ScratchGcConfig::new(temp.0.clone())
        .with_extra_root(short.0.clone())
        .with_extra_root(short.0.clone())
        .with_extra_root(temp.0.clone());
    let roots: Vec<&Path> = gc.roots().collect();
    assert_eq!(roots, [temp.0.as_path(), short.0.as_path()]);
    let mut merged = ScratchSweepReport::default();
    merged.merge(ScratchSweepReport {
        kept: 2,
        reclaimed_bytes: 5,
        target_cache_bytes: Some(3),
        ..ScratchSweepReport::default()
    });
    merged.merge(ScratchSweepReport {
        kept: 1,
        reclaimed_bytes: 7,
        target_cache_bytes: Some(4),
        cancelled: true,
        ..ScratchSweepReport::default()
    });
    assert_eq!(
        (
            merged.kept,
            merged.reclaimed_bytes,
            merged.target_cache_bytes
        ),
        (3, 12, Some(7))
    );
    assert!(merged.cancelled);
}

#[test]
fn scratch_gc_config_is_instance_state() {
    let temp = FakeTemp::new();
    let gc = ScratchGcConfig::new(temp.0.clone());
    assert_eq!(gc.temp_dir(), temp.0.as_path());
    let report = gc.sweep(temp.clock());
    assert!(report.errors.is_empty(), "{report:?}");
}

#[test]
fn remove_dir_all_forced_clears_read_only_trees_and_tolerates_missing_paths() {
    let temp = FakeTemp::new();
    let tree = temp.dir("tree/a/b");
    make_read_only(&tree.join("payload.bin"));
    make_read_only(&tree);
    make_read_only(&temp.0.join("tree").join("a"));
    remove_dir_all_forced(&temp.0.join("tree")).unwrap();
    assert!(!temp.0.join("tree").exists());
    remove_dir_all_forced(&temp.0.join("tree")).unwrap();
}

#[test]
fn live_own_and_unverifiable_owners_are_never_removed() {
    let temp = FakeTemp::new();
    let me = std::process::id();
    let mut kept = Vec::new();
    for pid in [me, ALIVE, UNKNOWN] {
        kept.push(temp.target(pid));
        kept.push(temp.dir(&format!("sace-run-tests-{pid}-0")));
        kept.push(temp.dir(&format!("sace-exportpr-{pid}-0")));
    }
    // Ten days old: age alone never reaps a live or unverifiable owner's dir.
    let now = temp.clock() + HOUR * 240;

    let report = temp.sweep(now, &standard_probe());

    assert!(report.removed.is_empty(), "{report:?}");
    assert_eq!(report.kept, kept.len());
    for dir in &kept {
        assert!(dir.join("payload.bin").is_file(), "{}", dir.display());
    }
}

#[test]
fn own_pid_target_survives_the_real_os_probe() {
    let temp = FakeTemp::new();
    let own = temp.target(std::process::id());
    assert_eq!(probe_pid(std::process::id()), PidLiveness::Alive);

    let report = sweep_stale_scratch(&temp.0, &config(temp.clock() + HOUR * 240));

    assert!(own.join("payload.bin").is_file(), "{report:?}");
    assert!(report.removed.is_empty(), "{report:?}");
}

#[test]
fn dead_owner_scratch_dirs_are_removed_once_older_than_max_age() {
    let temp = FakeTemp::new();
    let scratch = [
        temp.dir(&format!("sace-run-tests-{DEAD}-1")),
        temp.dir(&format!("sace-exportpr-{DEAD}-2")),
        temp.dir(&format!("sace-export-pr-{DEAD}-3")),
    ];
    let created = temp.clock();

    let fresh = temp.sweep(created, &standard_probe());
    assert!(fresh.removed.is_empty(), "fresh dirs are kept: {fresh:?}");
    assert_eq!(fresh.kept, scratch.len());
    assert!(scratch.iter().all(|dir| dir.is_dir()));

    let expired = temp.sweep(created + HOUR + Duration::from_secs(1), &standard_probe());
    assert_eq!(expired.removed.len(), scratch.len(), "{expired:?}");
    assert!(scratch.iter().all(|dir| !dir.exists()));
    assert!(
        expired
            .removed
            .iter()
            .all(|r| r.reason == RemovalReason::DeadOwner && r.bytes == 10)
    );
    assert_eq!(
        expired
            .removed
            .iter()
            .filter(|r| r.kind == ScratchKind::ExportPr)
            .count(),
        2
    );
}

#[test]
fn unrelated_and_malformed_entries_are_never_touched() {
    let temp = FakeTemp::new();
    let mut untouched = Vec::new();
    for rel in [
        "sace-run-tests-stable-slots".to_string(),
        format!("sace-run-tests-{DEAD}"),
        "sace-run-tests-x-1".to_string(),
        format!("sace-exportpr-{DEAD}"),
        format!("sace-syncgit-{DEAD}-0"),
        "unrelated".to_string(),
        format!("{TARGET_ROOT}/0123456789ABCDEF-p{DEAD}"),
        format!("{TARGET_ROOT}/zzzz-p{DEAD}"),
        format!("{TARGET_ROOT}/{HASH}-p{DEAD}x"),
    ] {
        untouched.push(temp.dir(&rel));
    }
    // SACE names that are plain files, not directories.
    let file = temp.0.join(format!("sace-run-tests-{DEAD}-7"));
    fs::write(&file, PAYLOAD).unwrap();
    let target_file = temp
        .0
        .join(TARGET_ROOT)
        .join(format!("{HASH}-p{}", DEAD - 1));
    fs::write(&target_file, PAYLOAD).unwrap();
    #[cfg(unix)]
    let links = {
        let outside = temp.dir("outside");
        let link = temp.0.join(format!("sace-run-tests-{DEAD}-9"));
        sace_host::link_any(&outside, &link).unwrap();
        let target_link = temp
            .0
            .join(TARGET_ROOT)
            .join(format!("{HASH}-p{}", DEAD - 2));
        sace_host::link_any(&outside, &target_link).unwrap();
        vec![link, target_link]
    };
    let probe = FakeProbe(BTreeMap::from([
        (DEAD, PidLiveness::Dead),
        (DEAD - 1, PidLiveness::Dead),
        (DEAD - 2, PidLiveness::Dead),
    ]));

    let report = temp.sweep(temp.clock() + HOUR * 240, &probe);

    assert!(report.removed.is_empty(), "{report:?}");
    assert!(report.errors.is_empty(), "{report:?}");
    for dir in &untouched {
        assert!(dir.join("payload.bin").is_file(), "{}", dir.display());
    }
    assert!(file.is_file() && target_file.is_file());
    #[cfg(unix)]
    for link in links {
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            link.join("payload.bin").is_file(),
            "the link target is intact"
        );
    }
}

#[test]
fn real_os_probe_reaps_a_target_dir_of_an_exited_child() {
    let exe = std::env::current_exe().unwrap();
    let mut child = sace_host::command(exe)
        .arg("--list")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    child.wait().unwrap();
    assert_eq!(probe_pid(pid), PidLiveness::Dead, "exited child {pid}");

    let temp = FakeTemp::new();
    let dead = temp.target(pid);
    let own = temp.target(std::process::id());

    let report = sweep_stale_scratch(&temp.0, &config(temp.clock()));

    assert!(!dead.exists(), "{report:?}");
    assert!(own.is_dir(), "{report:?}");
}

#[test]
fn cleanup_own_targets_matches_the_exact_pid_only() {
    let temp = FakeTemp::new();
    let one = temp.target(1);
    let twelve = temp.target(12);
    let other_hash = temp.dir(&format!("{TARGET_ROOT}/fedcba9876543210-p1"));
    let scratch = temp.dir("sace-run-tests-1-0");

    let report = cleanup_own_targets(&temp.0, 1);

    assert!(!one.exists() && !other_hash.exists(), "{report:?}");
    assert!(twelve.is_dir(), "-p1 must never match -p12");
    assert!(scratch.is_dir(), "only target dirs are cleaned on exit");
    assert_eq!(report.removed.len(), 2);
    assert!(
        report
            .removed
            .iter()
            .all(|r| r.reason == RemovalReason::OwnerExit)
    );
    assert!(
        cleanup_own_targets(&temp.0.join("missing"), 1)
            .removed
            .is_empty()
    );
}

#[test]
fn an_owner_seen_alive_again_right_before_removal_keeps_its_dir() {
    /// `Dead` on the first probe, `Alive` afterwards: the PID was reused mid-sweep.
    struct ReusedPid(std::cell::Cell<u32>);
    impl PidProbe for ReusedPid {
        fn liveness(&self, _pid: u32) -> PidLiveness {
            let calls = self.0.get();
            self.0.set(calls + 1);
            if calls == 0 {
                PidLiveness::Dead
            } else {
                PidLiveness::Alive
            }
        }
    }
    let temp = FakeTemp::new();
    let target = temp.target(DEAD);
    let probe = ReusedPid(std::cell::Cell::new(0));
    let report = sweep_stale_scratch_with(
        &temp.0,
        &config(temp.clock()),
        &probe,
        &AtomicBool::new(false),
    );
    assert!(target.join("payload.bin").is_file(), "{report:?}");
    assert!(report.removed.is_empty() && report.errors.is_empty());
    assert_eq!((report.kept, probe.0.get()), (1, 2));

    let temp = FakeTemp::new();
    let scratch = temp.dir(&format!("sace-run-tests-{DEAD}-1"));
    let probe = ReusedPid(std::cell::Cell::new(0));
    let now = temp.clock() + HOUR * 2;
    let report = sweep_stale_scratch_with(&temp.0, &config(now), &probe, &AtomicBool::new(false));
    assert!(scratch.join("payload.bin").is_file(), "{report:?}");
    assert!(report.removed.is_empty());
}

#[test]
fn a_raised_cancel_flag_stops_before_removing_anything() {
    let temp = FakeTemp::new();
    let dead = temp.target(DEAD);
    let report = sweep_stale_scratch_with(
        &temp.0,
        &config(temp.clock()),
        &standard_probe(),
        &AtomicBool::new(true),
    );
    assert!(report.cancelled);
    assert!(dead.is_dir());
}

#[test]
fn size_cap_reports_but_never_evicts_live_targets() {
    let temp = FakeTemp::new();
    let dead = temp.target(DEAD);
    let own = temp.target(std::process::id());
    let alive = temp.target(ALIVE);
    let mut capped = config(temp.clock());
    capped.target_cache_max_bytes = Some(1);

    let report =
        sweep_stale_scratch_with(&temp.0, &capped, &standard_probe(), &AtomicBool::new(false));

    assert!(!dead.exists());
    assert!(own.is_dir() && alive.is_dir(), "{report:?}");
    assert_eq!(report.target_cache_bytes, Some(20));
    assert_eq!(report.warnings.len(), 1, "{report:?}");
    assert_eq!(report.to_json()["removed"][0]["reason"], "dead_owner");
}

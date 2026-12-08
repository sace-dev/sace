//! Closed-loop OS memory pressure for the heavy-lane `MemoryBudget` (issue #101).
//!
//! Pure stdlib parsers for Linux `/proc/meminfo`, cgroup v2 `memory.max` / `memory.current` and
//! PSI `/proc/pressure/{memory,cpu}` (`some avg10`), a [`PressureSampler`] seam
//! ([`SystemPressureSampler`] in production, [`FakePressureSampler`] for the DST), and the AIMD
//! [`PressureController`] that drives the dynamic `effective_budget_mb` of
//! [`LaneScheduler`]:
//!
//! * Green (`MemAvailable >= 30%`, low PSI): additive increase toward `static_budget_mb`;
//! * Yellow (`15..30%`, or moderate memory / CPU PSI): multiplicative decrease, floored at a
//!   quarter of the static budget, and `Test` admission keeps one `Compile` weight in reserve
//!   (tests are shed first, `FastAst` stays open);
//! * Red (`< 15%`, or high memory PSI): heavy admission budget `0` (every `Compile` / `Test`
//!   request gets `429 + Retry-After`), `FastAst` stays open.
//!
//! Hosts without these files (macOS, Windows) start with the static budget for compilation and
//! tests. Source syncs use a conservative ceiling when no pressure readings are available. All
//! arithmetic is integer: PSI percentages are hundredths (`12.34%` -> `1234`).

use crate::scheduler::LaneScheduler;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

/// Background sampling period of `serve`'s pressure loop.
pub const SAMPLE_INTERVAL_MS: u64 = 500;

/// One MiB in bytes.
const MIB: u64 = 1024 * 1024;

/// Highest PSI value in hundredths of a percent (`100.00%`).
pub const MAX_PSI_HUNDREDTHS: u32 = 10_000;

/// Static budget when neither the host RAM nor a cgroup limit can be read.
pub const FALLBACK_STATIC_BUDGET_MB: u64 = 4096;

/// Host memory read from `/proc/meminfo`, in MiB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemInfo {
    pub total_mb: u64,
    pub available_mb: u64,
}

/// Parse `MemTotal` and `MemAvailable` (kB) out of `/proc/meminfo` text. `None` when either is
/// missing or `MemTotal` is `0`; `MemAvailable` is clamped to `MemTotal`.
pub fn parse_meminfo(text: &str) -> Option<MemInfo> {
    let mut total_kb = None;
    let mut available_kb = None;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(key), Some(value)) = (fields.next(), fields.next()) else {
            continue;
        };
        match key {
            "MemTotal:" => total_kb = value.parse::<u64>().ok(),
            "MemAvailable:" => available_kb = value.parse::<u64>().ok(),
            _ => {}
        }
    }
    let total_kb = total_kb.filter(|kb| *kb > 0)?;
    let available_kb = available_kb?.min(total_kb);
    Some(MemInfo {
        total_mb: total_kb / 1024,
        available_mb: available_kb / 1024,
    })
}

/// A cgroup v2 `memory.max` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CgroupMemoryMax {
    /// `max`: the cgroup sets no memory limit.
    Unlimited,
    /// A hard limit in bytes.
    Bytes(u64),
}

/// Parse a cgroup v2 `memory.max` file (`max` or a byte count); `None` when unparseable.
pub fn parse_cgroup_memory_max(text: &str) -> Option<CgroupMemoryMax> {
    let value = text.trim();
    if value == "max" {
        return Some(CgroupMemoryMax::Unlimited);
    }
    value.parse::<u64>().ok().map(CgroupMemoryMax::Bytes)
}

/// Parse a cgroup v2 `memory.current` file (bytes in use); `None` when unparseable.
pub fn parse_cgroup_memory_current(text: &str) -> Option<u64> {
    text.trim().parse::<u64>().ok()
}

/// Complete OS and cgroup memory breakdown for diagnostics and pressure sampling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemorySnapshot {
    /// Host `/proc/meminfo` reading, when available.
    pub host: Option<MemInfo>,
    /// Binding cgroup memory breakdown, when running under a cgroup memory controller.
    pub cgroup: Option<CgroupMemorySnapshot>,
    /// Combined pressure sample derived from `host`, `cgroup`, and PSI, when `host` is readable.
    pub sample: Option<PressureSample>,
}

impl MemorySnapshot {
    /// Capture a complete host + cgroup memory breakdown from `sampler` for diagnostics
    /// (e.g. `/v1/health/diagnostics`).
    #[must_use]
    pub fn capture(sampler: &SystemPressureSampler) -> Self {
        let host = sampler.read_meminfo();
        let cgroup = sampler.read_cgroup_memory();
        let sample = host.map(|mem| {
            combine_sample_with_cgroup(
                mem,
                cgroup,
                sampler.read_psi("memory"),
                sampler.read_psi("cpu"),
            )
        });
        Self {
            host,
            cgroup,
            sample,
        }
    }
}

/// Structured breakdown of the binding cgroup's memory accounting (bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CgroupMemorySnapshot {
    /// Whether the reading came from cgroup v2 or cgroup v1.
    pub version: CgroupVersion,
    /// Hard limit (`memory.max` on v2, `memory.limit_in_bytes` on v1).
    pub memory_max: CgroupMemoryMax,
    /// Soft/throttle limit (`memory.high` on v2; `None` on v1 or when absent).
    pub memory_high: Option<CgroupMemoryMax>,
    /// Tighter effective limit combining `memory_max` and `memory_high`.
    pub effective_limit: CgroupMemoryMax,
    /// Raw current usage (`memory.current` on v2, `memory.usage_in_bytes` on v1), bytes.
    pub current_bytes: Option<u64>,
    /// Reclaimable counters parsed from `memory.stat`, when readable.
    pub stat: Option<CgroupMemoryStat>,
    /// Effective working-set memory (`current_bytes - reclaimable_bytes`), bytes.
    pub working_set_bytes: Option<u64>,
}

/// Combine cgroup v2 `memory.max` and optional `memory.high` into the tighter effective limit.
///
/// A `memory.high` of `Unlimited` (`"max"`), `0`, or `None` never overrides `memory.max`. When
/// `memory.max` is `Unlimited` and `memory.high` is a positive byte limit, `memory.high` governs
/// so kernel throttling pressure is visible before OOM.
#[must_use]
pub const fn effective_cgroup_limit(
    memory_max: CgroupMemoryMax,
    memory_high: Option<CgroupMemoryMax>,
) -> CgroupMemoryMax {
    match (memory_max, memory_high) {
        (CgroupMemoryMax::Bytes(max), Some(CgroupMemoryMax::Bytes(high))) if high > 0 => {
            if high < max {
                CgroupMemoryMax::Bytes(high)
            } else {
                CgroupMemoryMax::Bytes(max)
            }
        }
        (CgroupMemoryMax::Unlimited, Some(CgroupMemoryMax::Bytes(high))) if high > 0 => {
            CgroupMemoryMax::Bytes(high)
        }
        (limit, _) => limit,
    }
}

/// Compute cgroup working-set memory in bytes: `current_bytes` minus reclaimable page cache and
/// slab (`inactive_file + slab_reclaimable`), clamped at `0` via `saturating_sub`.
///
/// Matches Linux `MemAvailable` and Kubernetes `container_memory_working_set_bytes` so clean
/// build page cache never triggers false memory pressure. When `stat` is `None`, falls back
/// monotonically to `current_bytes`.
#[must_use]
pub const fn cgroup_working_set_bytes(current_bytes: u64, stat: Option<CgroupMemoryStat>) -> u64 {
    match stat {
        Some(stat) => current_bytes.saturating_sub(stat.reclaimable_bytes()),
        None => current_bytes,
    }
}

/// Parse reclaimable page cache from cgroup v1 `memory.stat` (bytes): prefers the hierarchical
/// `total_inactive_file` counter and falls back to `inactive_file` when absent. Malformed lines
/// are skipped and missing keys default to `0`.
#[must_use]
pub fn parse_cgroup_v1_memory_stat(text: &str) -> CgroupMemoryStat {
    let mut total_inactive_file = None;
    let mut inactive_file = None;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(key), Some(value)) = (fields.next(), fields.next()) else {
            continue;
        };
        match key {
            "total_inactive_file" => {
                if let Ok(bytes) = value.parse::<u64>() {
                    total_inactive_file = Some(bytes);
                }
            }
            "inactive_file" => {
                if let Ok(bytes) = value.parse::<u64>() {
                    inactive_file = Some(bytes);
                }
            }
            _ => {}
        }
    }
    CgroupMemoryStat {
        inactive_file_bytes: total_inactive_file.or(inactive_file).unwrap_or(0),
        slab_reclaimable_bytes: 0,
    }
}

/// Parse reclaimable counters (`inactive_file` and `slab_reclaimable`, bytes) from cgroup v2
/// `memory.stat`. Malformed lines are skipped and missing keys default to `0`.
#[must_use]
pub fn parse_cgroup_v2_memory_stat(text: &str) -> CgroupMemoryStat {
    let mut stat = CgroupMemoryStat::default();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let (Some(key), Some(value)) = (fields.next(), fields.next()) else {
            continue;
        };
        match key {
            "inactive_file" => {
                if let Ok(bytes) = value.parse::<u64>() {
                    stat.inactive_file_bytes = bytes;
                }
            }
            "slab_reclaimable" => {
                if let Ok(bytes) = value.parse::<u64>() {
                    stat.slab_reclaimable_bytes = bytes;
                }
            }
            _ => {}
        }
    }
    stat
}

impl CgroupMemoryStat {
    /// Total reclaimable bytes (`inactive_file + slab_reclaimable`), saturating on overflow.
    #[must_use]
    pub const fn reclaimable_bytes(self) -> u64 {
        self.inactive_file_bytes
            .saturating_add(self.slab_reclaimable_bytes)
    }
}

/// Reclaimable page-cache and slab counters parsed from cgroup `memory.stat` (bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CgroupMemoryStat {
    /// Reclaimable inactive file-backed page cache (`inactive_file` on v2; `total_inactive_file`
    /// falling back to `inactive_file` on v1).
    pub inactive_file_bytes: u64,
    /// Kernel reclaimable slab (`slab_reclaimable` on v2; `0` on v1).
    pub slab_reclaimable_bytes: u64,
}

/// Which Linux cgroup hierarchy produced a [`CgroupMemorySnapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CgroupVersion {
    /// Unified cgroup v2 hierarchy (`memory.max`, `memory.high`, `memory.current`, `memory.stat`).
    V2,
    /// Legacy cgroup v1 `memory` controller (`memory.limit_in_bytes`, `memory.usage_in_bytes`,
    /// `memory.stat`).
    V1,
}

/// The `some avg10` value of a PSI file (`/proc/pressure/memory`, `/proc/pressure/cpu`) in
/// hundredths of a percent (`some avg10=12.34 ...` -> `1234`), capped at
/// [`MAX_PSI_HUNDREDTHS`]. `None` without a parseable `some` line.
pub fn parse_psi_some_avg10(text: &str) -> Option<u32> {
    let line = text.lines().find(|line| line.starts_with("some "))?;
    let value = line
        .split_whitespace()
        .find_map(|field| field.strip_prefix("avg10="))?;
    parse_hundredths(value)
}

/// `"12.34"` -> `1234`: a non-negative decimal in hundredths, extra fractional digits
/// truncated, capped at [`MAX_PSI_HUNDREDTHS`].
fn parse_hundredths(text: &str) -> Option<u32> {
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    let whole = whole.parse::<u32>().ok()?;
    let mut digits = fraction.chars();
    let tenths = digits.next().map_or(Some(0), |c| c.to_digit(10))?;
    let hundredths = digits.next().map_or(Some(0), |c| c.to_digit(10))?;
    let value = whole
        .checked_mul(100)?
        .checked_add(tenths * 10 + hundredths)?;
    Some(value.min(MAX_PSI_HUNDREDTHS))
}

/// One OS pressure reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PressureSample {
    /// Memory the jobs can use in total (host RAM, or the cgroup limit when lower), MiB.
    pub mem_total_mb: u64,
    /// Memory still available (host `MemAvailable`, or the cgroup headroom when lower), MiB.
    pub mem_available_mb: u64,
    /// PSI `memory` `some avg10`, hundredths of a percent (`0` when unavailable).
    pub mem_psi_hundredths: u32,
    /// PSI `cpu` `some avg10`, hundredths of a percent (`0` when unavailable).
    pub cpu_psi_hundredths: u32,
}

impl PressureSample {
    /// `mem_available_mb` as a whole percentage of `mem_total_mb` (`100` when the total is `0`).
    pub fn available_pct(&self) -> u64 {
        if self.mem_total_mb == 0 {
            return 100;
        }
        self.mem_available_mb
            .min(self.mem_total_mb)
            .saturating_mul(100)
            / self.mem_total_mb
    }
}

/// Combine the host reading with the cgroup limit: a positive cgroup limit at or below host RAM
/// becomes the total, and its working-set headroom (`limit - working_set`) caps available memory.
pub fn combine_sample(
    host: MemInfo,
    cgroup_max: Option<CgroupMemoryMax>,
    cgroup_current_bytes: Option<u64>,
    mem_psi_hundredths: u32,
    cpu_psi_hundredths: u32,
) -> PressureSample {
    let mut total_mb = host.total_mb;
    let mut available_mb = host.available_mb;
    if let Some(CgroupMemoryMax::Bytes(limit_bytes)) = cgroup_max {
        let limit_mb = limit_bytes / MIB;
        if limit_mb > 0 && limit_mb <= total_mb {
            total_mb = limit_mb;
            let used_bytes = cgroup_current_bytes.unwrap_or(0);
            let headroom_mb = limit_bytes.saturating_sub(used_bytes) / MIB;
            available_mb = available_mb.min(headroom_mb);
        }
    }
    PressureSample {
        mem_total_mb: total_mb,
        mem_available_mb: available_mb.min(total_mb),
        mem_psi_hundredths,
        cpu_psi_hundredths,
    }
}

/// Combine the host reading with a [`CgroupMemorySnapshot`] (using its `effective_limit` and
/// reclaimable-adjusted `working_set_bytes`) and PSI readings.
#[must_use]
pub fn combine_sample_with_cgroup(
    host: MemInfo,
    cgroup: Option<CgroupMemorySnapshot>,
    mem_psi_hundredths: u32,
    cpu_psi_hundredths: u32,
) -> PressureSample {
    combine_sample(
        host,
        cgroup.map(|snap| snap.effective_limit),
        cgroup.and_then(|snap| snap.working_set_bytes),
        mem_psi_hundredths,
        cpu_psi_hundredths,
    )
}

/// Default `--memory-budget-mb`: `min(70% of host RAM, 80% of the cgroup v2 memory.max)`, the one
/// that is known when only one is, [`FALLBACK_STATIC_BUDGET_MB`] when neither is (at least `1`).
pub fn auto_static_budget_mb(
    host_total_mb: Option<u64>,
    cgroup_max: Option<CgroupMemoryMax>,
) -> u64 {
    let host = host_total_mb
        .filter(|mb| *mb > 0)
        .map(|mb| mb.saturating_mul(70) / 100);
    let cgroup = match cgroup_max {
        Some(CgroupMemoryMax::Bytes(bytes)) if bytes >= MIB => {
            Some((bytes / MIB).saturating_mul(80) / 100)
        }
        _ => None,
    };
    let budget = match (host, cgroup) {
        (Some(host), Some(cgroup)) => host.min(cgroup),
        (Some(only), None) | (None, Some(only)) => only,
        (None, None) => FALLBACK_STATIC_BUDGET_MB,
    };
    budget.max(1)
}

/// [`auto_static_budget_mb`] of THIS host: `/proc/meminfo` and this process's cgroup memory
/// limit on Linux ([`SystemPressureSampler::read_cgroup_max`]), `sysctl -n hw.memsize` where
/// there is no `/proc` (macOS / BSD), the physical RAM Windows reports, else the fallback.
pub fn detect_static_budget_mb() -> u64 {
    let sampler = SystemPressureSampler::default();
    let host_total_mb = sampler
        .read_meminfo()
        .map(|mem| mem.total_mb)
        .or_else(host_total_mb_from_sysctl)
        .or_else(host_total_mb_from_windows);
    auto_static_budget_mb(host_total_mb, sampler.read_cgroup_max())
}

/// Host RAM via `sysctl -n hw.memsize` (bytes), for hosts without `/proc/meminfo`.
fn host_total_mb_from_sysctl() -> Option<u64> {
    let output = sace_host::command("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let bytes = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(bytes / MIB).filter(|mb| *mb > 0)
}

/// Source of OS pressure readings (`None` = this host reports nothing).
pub trait PressureSampler: Send + Sync {
    fn sample(&self) -> Option<PressureSample>;
}

/// Production sampler: `<proc_root>/meminfo`, `<proc_root>/pressure/{memory,cpu}` and this
/// process's cgroup memory limit (defaults `/proc` and `/sys/fs/cgroup`), found through
/// `<proc_root>/self/cgroup`: cgroup v2 `memory.{max,current}` in the process's own cgroup or an
/// ancestor (a systemd `MemoryMax=` sits on the service's unit cgroup, not the root), else
/// cgroup v1 `memory/<path>/memory.{limit,usage}_in_bytes` (Ubuntu 20.04, Amazon Linux 2, a
/// `CentOS` 7 container). Yields `None` where `meminfo` is unreadable (macOS, Windows); missing PSI
/// or cgroup files read as "no pressure" / "no limit".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemPressureSampler {
    proc_root: PathBuf,
    cgroup_root: PathBuf,
}

impl Default for SystemPressureSampler {
    fn default() -> Self {
        Self::with_roots("/proc", "/sys/fs/cgroup")
    }
}

impl SystemPressureSampler {
    /// A sampler over other roots (tests, containers mounting `/proc` elsewhere).
    pub fn with_roots(proc_root: impl Into<PathBuf>, cgroup_root: impl Into<PathBuf>) -> Self {
        Self {
            proc_root: proc_root.into(),
            cgroup_root: cgroup_root.into(),
        }
    }

    pub fn read_meminfo(&self) -> Option<MemInfo> {
        parse_meminfo(&read_text(&self.proc_root.join("meminfo"))?)
    }

    /// The memory limit binding this process (the tightest of its cgroup and ancestors).
    pub fn read_cgroup_max(&self) -> Option<CgroupMemoryMax> {
        self.read_cgroup_memory().map(|snap| snap.effective_limit)
    }

    /// Structured memory breakdown of the cgroup whose effective limit binds this process: the
    /// tightest limit among its cgroup v2 dir and ancestors (combining `memory.max` and
    /// `memory.high` and subtracting `inactive_file + slab_reclaimable` from `memory.current`),
    /// else among the v1 `memory` controller dirs (subtracting `total_inactive_file` or
    /// `inactive_file` from `memory.usage_in_bytes`); `Unlimited` when files exist without a
    /// limit; `None` without any cgroup memory files.
    #[must_use]
    pub fn read_cgroup_memory(&self) -> Option<CgroupMemorySnapshot> {
        let cgroups = read_text(&self.proc_root.join("self").join("cgroup"))
            .map(|text| parse_proc_self_cgroup(&text))
            .unwrap_or_default();
        let v2 = cgroup_dirs(&self.cgroup_root, cgroups.v2.as_deref())
            .into_iter()
            .filter_map(|dir| {
                let memory_max = read_text(&dir.join("memory.max"))
                    .and_then(|text| parse_cgroup_memory_max(&text));
                let memory_high = read_text(&dir.join("memory.high"))
                    .and_then(|text| parse_cgroup_memory_max(&text));
                let memory_max = match (memory_max, memory_high) {
                    (Some(max), _) => max,
                    (None, Some(CgroupMemoryMax::Bytes(high))) if high > 0 => {
                        CgroupMemoryMax::Unlimited
                    }
                    (None, _) => return None,
                };
                let effective_limit = effective_cgroup_limit(memory_max, memory_high);
                let current_bytes = read_text(&dir.join("memory.current"))
                    .and_then(|text| parse_cgroup_memory_current(&text));
                let stat = read_text(&dir.join("memory.stat"))
                    .map(|text| parse_cgroup_v2_memory_stat(&text));
                let working_set_bytes =
                    current_bytes.map(|current| cgroup_working_set_bytes(current, stat));
                Some(CgroupMemorySnapshot {
                    version: CgroupVersion::V2,
                    memory_max,
                    memory_high,
                    effective_limit,
                    current_bytes,
                    stat,
                    working_set_bytes,
                })
            });
        let v1_mount = self.cgroup_root.join("memory");
        let v1 = cgroup_dirs(&v1_mount, cgroups.v1_memory.as_deref())
            .into_iter()
            .filter_map(|dir| {
                let memory_max =
                    parse_cgroup_v1_limit(&read_text(&dir.join("memory.limit_in_bytes"))?)?;
                let current_bytes = read_text(&dir.join("memory.usage_in_bytes"))
                    .and_then(|text| parse_cgroup_memory_current(&text));
                let stat = read_text(&dir.join("memory.stat"))
                    .map(|text| parse_cgroup_v1_memory_stat(&text));
                let working_set_bytes =
                    current_bytes.map(|current| cgroup_working_set_bytes(current, stat));
                Some(CgroupMemorySnapshot {
                    version: CgroupVersion::V1,
                    memory_max,
                    memory_high: None,
                    effective_limit: memory_max,
                    current_bytes,
                    stat,
                    working_set_bytes,
                })
            });
        tightest(v2).or_else(|| tightest(v1))
    }

    fn read_psi(&self, resource: &str) -> u32 {
        read_text(&self.proc_root.join("pressure").join(resource))
            .and_then(|text| parse_psi_some_avg10(&text))
            .unwrap_or(0)
    }
}

impl PressureSampler for SystemPressureSampler {
    fn sample(&self) -> Option<PressureSample> {
        let host = self.read_meminfo()?;
        let cgroup = self.read_cgroup_memory();
        Some(combine_sample_with_cgroup(
            host,
            cgroup,
            self.read_psi("memory"),
            self.read_psi("cpu"),
        ))
    }
}

fn read_text(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// Scripted sampler for the DST and unit tests: returns whatever was last [`set`](Self::set).
#[derive(Debug, Default)]
pub struct FakePressureSampler {
    current: Mutex<Option<PressureSample>>,
}

impl FakePressureSampler {
    pub fn new(sample: Option<PressureSample>) -> Self {
        Self {
            current: Mutex::new(sample),
        }
    }

    pub fn set(&self, sample: Option<PressureSample>) {
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = sample;
    }
}

impl PressureSampler for FakePressureSampler {
    fn sample(&self) -> Option<PressureSample> {
        *self.current.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Pressure level of one tick (`sace_pressure_level`: Green `0`, Yellow `1`, Red `2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum PressureLevel {
    #[default]
    Green,
    Yellow,
    Red,
}

impl PressureLevel {
    pub const fn gauge(self) -> u64 {
        match self {
            Self::Green => 0,
            Self::Yellow => 1,
            Self::Red => 2,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Green => "green",
            Self::Yellow => "yellow",
            Self::Red => "red",
        }
    }
}

/// Classification thresholds (percentages of available memory; PSI in hundredths).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PressureThresholds {
    /// Below this share of available memory: at least Yellow.
    pub yellow_available_pct: u64,
    /// Below this share of available memory: Red.
    pub red_available_pct: u64,
    /// Memory PSI `some avg10` at or above this: at least Yellow.
    pub yellow_mem_psi: u32,
    /// Memory PSI `some avg10` at or above this: Red.
    pub red_mem_psi: u32,
    /// CPU PSI `some avg10` at or above this: at least Yellow.
    pub yellow_cpu_psi: u32,
}

impl Default for PressureThresholds {
    fn default() -> Self {
        Self {
            yellow_available_pct: 30,
            red_available_pct: 15,
            yellow_mem_psi: 1_000,
            red_mem_psi: 4_000,
            yellow_cpu_psi: 8_000,
        }
    }
}

impl PressureThresholds {
    pub fn classify(&self, sample: &PressureSample) -> PressureLevel {
        let available = sample.available_pct();
        if available < self.red_available_pct || sample.mem_psi_hundredths >= self.red_mem_psi {
            PressureLevel::Red
        } else if available < self.yellow_available_pct
            || sample.mem_psi_hundredths >= self.yellow_mem_psi
            || sample.cpu_psi_hundredths >= self.yellow_cpu_psi
        {
            PressureLevel::Yellow
        } else {
            PressureLevel::Green
        }
    }
}

/// Yellow multiplicative decrease: `effective * 7 / 10` per tick.
const YELLOW_DECREASE_NUM: u64 = 7;

const YELLOW_DECREASE_DEN: u64 = 10;

/// Yellow never shrinks the budget below this share of the static budget (Red alone closes it).
const YELLOW_FLOOR_PCT: u64 = 25;

/// Smallest additive-increase step (the step is `static / 16`, at least this).
const MIN_ADDITIVE_STEP_MB: u64 = 256;

/// AIMD auto-throttle of the heavy-lane admission budget, one [`tick`](Self::tick) per sample.
/// The effective budget always stays within `0..=static_budget_mb`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PressureController {
    static_budget_mb: u64,
    effective_budget_mb: u64,
    additive_step_mb: u64,
    thresholds: PressureThresholds,
    level: PressureLevel,
}

impl PressureController {
    pub fn new(static_budget_mb: u64) -> Self {
        Self::with_thresholds(static_budget_mb, PressureThresholds::default())
    }

    pub fn with_thresholds(static_budget_mb: u64, thresholds: PressureThresholds) -> Self {
        Self {
            static_budget_mb,
            effective_budget_mb: static_budget_mb,
            additive_step_mb: (static_budget_mb / 16).max(MIN_ADDITIVE_STEP_MB),
            thresholds,
            level: PressureLevel::Green,
        }
    }

    pub fn static_budget_mb(&self) -> u64 {
        self.static_budget_mb
    }

    pub fn effective_budget_mb(&self) -> u64 {
        self.effective_budget_mb
    }

    pub fn additive_step_mb(&self) -> u64 {
        self.additive_step_mb
    }

    pub fn level(&self) -> PressureLevel {
        self.level
    }

    /// Classify `sample` and adjust the effective budget. Green adds one step up to the static
    /// budget. Yellow cuts it to 70% per tick, with a floor of [`YELLOW_FLOOR_PCT`] of the static
    /// budget. After Red, Yellow climbs toward that floor one step per tick. Red sets the budget
    /// to `0`. A missing sample keeps the last decision.
    pub fn tick(&mut self, sample: Option<&PressureSample>) -> PressureLevel {
        let Some(sample) = sample else {
            return self.level;
        };
        let level = self.thresholds.classify(sample);
        let current = self.effective_budget_mb;
        self.effective_budget_mb = match level {
            PressureLevel::Green => current
                .saturating_add(self.additive_step_mb)
                .min(self.static_budget_mb),
            PressureLevel::Yellow => {
                let floor = self.static_budget_mb / 100 * YELLOW_FLOOR_PCT
                    + self.static_budget_mb % 100 * YELLOW_FLOOR_PCT / 100;
                if current > floor {
                    (current / YELLOW_DECREASE_DEN * YELLOW_DECREASE_NUM
                        + current % YELLOW_DECREASE_DEN * YELLOW_DECREASE_NUM / YELLOW_DECREASE_DEN)
                        .max(floor)
                } else {
                    current.saturating_add(self.additive_step_mb).min(floor)
                }
            }
            PressureLevel::Red => 0,
        };
        self.level = level;
        level
    }

    /// [`tick`](Self::tick), then publish the level and effective budget to `scheduler`.
    pub fn tick_and_apply(
        &mut self,
        sample: Option<&PressureSample>,
        scheduler: &LaneScheduler,
    ) -> PressureLevel {
        let level = self.tick(sample);
        scheduler.set_pressure_sampled(level, self.effective_budget_mb, sample.is_some());
        level
    }
}

/// `serve`'s closed pressure loop: every [`SAMPLE_INTERVAL_MS`] read `sampler` and let the AIMD
/// [`PressureController`] move `scheduler`'s effective heavy-lane budget, until `stop` changes
/// (or its sender is dropped). Level changes are logged to stderr.
pub async fn run_pressure_loop(
    scheduler: Arc<LaneScheduler>,
    sampler: impl PressureSampler,
    mut stop: tokio::sync::watch::Receiver<bool>,
) {
    let mut controller = PressureController::new(scheduler.static_budget_mb());
    let mut ticker = tokio::time::interval(std::time::Duration::from_millis(SAMPLE_INTERVAL_MS));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last = controller.level();
    loop {
        tokio::select! {
            _tick = ticker.tick() => {
                let level = controller.tick_and_apply(sampler.sample().as_ref(), &scheduler);
                if level != last {
                    eprintln!(
                        "sace-server: memory pressure {} -> {} (heavy-lane budget {} / {} MiB)",
                        last.name(),
                        level.name(),
                        controller.effective_budget_mb(),
                        controller.static_budget_mb(),
                    );
                    last = level;
                }
            }
            _changed = stop.changed() => break,
        }
    }
}

/// A cgroup v1 `memory.limit_in_bytes` at or above this is the kernel's "no limit"
/// (`PAGE_COUNTER_MAX` rounded to the page size, e.g. `9223372036854771712`).
const CGROUP_V1_UNLIMITED: u64 = 1 << 60;

/// Parse a cgroup v1 `memory.limit_in_bytes` file; a huge value means unlimited.
pub fn parse_cgroup_v1_limit(text: &str) -> Option<CgroupMemoryMax> {
    let bytes = text.trim().parse::<u64>().ok()?;
    Some(if bytes >= CGROUP_V1_UNLIMITED {
        CgroupMemoryMax::Unlimited
    } else {
        CgroupMemoryMax::Bytes(bytes)
    })
}

/// This process's cgroups, from `/proc/self/cgroup`: the v2 path (`0::/system.slice/x.service`)
/// and the v1 `memory` controller's path (`4:memory:/docker/<id>`), each without the leading `/`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcCgroups {
    /// cgroup v2 (unified hierarchy) path.
    pub v2: Option<String>,
    /// cgroup v1 `memory` controller path.
    pub v1_memory: Option<String>,
}

/// Parse `/proc/self/cgroup` (`<id>:<controllers>:<path>` lines).
pub fn parse_proc_self_cgroup(text: &str) -> ProcCgroups {
    let mut cgroups = ProcCgroups::default();
    for line in text.lines() {
        let mut fields = line.splitn(3, ':');
        let (Some(id), Some(controllers), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let path = path.trim().trim_start_matches('/').to_string();
        if id == "0" && controllers.is_empty() {
            cgroups.v2 = Some(path);
        } else if controllers.split(',').any(|c| c == "memory") {
            cgroups.v1_memory = Some(path);
        }
    }
    cgroups
}

/// The directories whose memory limit binds a process in cgroup `relative` of the hierarchy
/// mounted at `mount`: its own cgroup, then each ancestor up to `mount` itself (a cgroup
/// namespace shows the process at `/`, so `mount` alone is checked then).
fn cgroup_dirs(mount: &Path, relative: Option<&str>) -> Vec<PathBuf> {
    let relative = Path::new(relative.unwrap_or_default());
    relative
        .ancestors()
        .map(|dir| mount.join(dir))
        .filter(|dir| dir.starts_with(mount))
        .collect()
}

/// The cgroup snapshot with the lowest effective byte limit (>= 1 MiB), else the first reading.
fn tightest(readings: impl Iterator<Item = CgroupMemorySnapshot>) -> Option<CgroupMemorySnapshot> {
    readings.reduce(
        |best, next| match (best.effective_limit, next.effective_limit) {
            (CgroupMemoryMax::Unlimited, CgroupMemoryMax::Bytes(b)) if b >= MIB => next,
            (CgroupMemoryMax::Bytes(a), CgroupMemoryMax::Bytes(b))
                if b >= MIB && (a < MIB || b < a) =>
            {
                next
            }
            _ => best,
        },
    )
}

/// Host RAM on Windows (bytes from CIM's `Win32_ComputerSystem`), read once at startup through
/// PowerShell, so the budget is not the static fallback there. `None` elsewhere.
fn host_total_mb_from_windows() -> Option<u64> {
    if !cfg!(windows) {
        return None;
    }
    let output = sace_host::command("powershell")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "(Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory",
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let bytes = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
        .ok()?;
    Some(bytes / MIB).filter(|mb| *mb > 0)
}

#[cfg(test)]
mod loop_tests;

#[cfg(test)]
mod tests;

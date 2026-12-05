//! Garbage collection of orphaned scratch and per-process Cargo target directories (#231).
//!
//! `run_tests` builds into `<scratch>/sace-t/<8 hex>-p<pid>`
//! ([`crate::test_runner::per_process_target_dir`], under
//! [`crate::test_runner::scratch_base_dir`]) and stages every run in
//! `<scratch>/sace-run-tests-<pid>-<seq>`; `export_pr` clones into `<temp>/sace-exportpr-<pid>-<seq>`
//! (`sace-git` strips the `-` from its `export-pr` tag); Git sync and PR slicing stage in
//! `<temp>/sace-sync-<pid>-<seq>` / `<temp>/sace-slice-<pid>-<seq>`; `sace-server` test slots sync
//! into `<warm target>/w-<8 hex>-p<pid>-s<n>` ([`slot_workspace_name`]), staging a cold sync in
//! the sibling `<warm target>/.st-<pid>-<seq>`. The names are compact so deep repositories stay
//! under Windows' `MAX_PATH` (issue #282); the legacy `sace-test-target/<16 hex>-p<pid>`,
//! `workspace-<repo key>-p<pid>-slot-<n>` and `.workspace-...-slot-<n>.staging-<pid>-<seq>` names
//! are still recognized so older processes' directories are reaped too. Every name is recognized
//! by ONE table ([`SCRATCH_PREFIXES`], [`classify_scratch`], [`parse_target_pid`],
//! [`parse_slot_workspace_pid`], [`parse_slot_staging_pid`]). A crashed,
//! killed or restarted process never removes its own, so [`sweep_stale_scratch`] reaps the ones
//! whose owner is gone. Opting a server in is explicit instance state ([`ScratchGcConfig`] on
//! [`crate::McpServer`]), never a process global.
//!
//! Safety rules, in order:
//! - only exact SACE names are touched (strict `<8|16 hex>-p<pid>` / `<prefix><pid>-<seq>`), never a
//!   symlink, never anything that is not a real directory;
//! - this process's own directories are never swept (their RAII guards own them);
//! - a target dir is removed only when its owner PID is definitely dead: a live or unverifiable
//!   PID always keeps it, and the size cap never overrides that;

use serde::Serialize;
use serde_json::Value;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

/// Directory under the scratch root holding every per-process `run_tests` Cargo target dir.
pub const TARGET_ROOT: &str = "sace-t";

/// The pre-#282 [`TARGET_ROOT`], still swept so older processes' target dirs are reaped.
pub const LEGACY_TARGET_ROOT: &str = "sace-test-target";

/// Every per-process target-dir root a sweep visits under a scratch root.
pub const TARGET_ROOTS: [&str; 2] = [TARGET_ROOT, LEGACY_TARGET_ROOT];

/// Default `max_age` (TTL) of a dead owner's scratch dir (`SACE_SCRATCH_MAX_AGE_SECS`). Every
/// removal needs the owner PID confirmed dead: a live or unverifiable owner's directory is never
/// removed, whatever its age, and the size cap never overrides that.
pub const DEFAULT_MAX_AGE_SECS: u64 = 3_600;

/// Every top-level `<temp>/<prefix><pid>-<seq>` SACE scratch name and its kind: the ONE list
/// [`classify_scratch`] (and so every sweep) recognizes.
pub const SCRATCH_PREFIXES: [(&str, ScratchKind); 5] = [
    // `test_runner::ScratchDir::create`.
    ("sace-run-tests-", ScratchKind::RunTests),
    // `sace-git`'s `scratch_dir("export-pr")` (the `-` is stripped) and the hyphenated spelling.
    ("sace-exportpr-", ScratchKind::ExportPr),
    ("sace-export-pr-", ScratchKind::ExportPr),
    ("sace-sync-", ScratchKind::Sync),
    ("sace-slice-", ScratchKind::Slice),
];

/// `w-<8 hex>-p<pid>-s<index>`: a `sace-server` test slot's synced workspace directly under a
/// warm `CARGO_TARGET_DIR` ([`slot_workspace_name`]).
const SLOT_WORKSPACE_PREFIX: &str = "w-";

/// The pre-#282 `workspace-<repo key>-p<pid>-slot-<index>` slot workspace name.
const LEGACY_SLOT_WORKSPACE_PREFIX: &str = "workspace-";

/// Hex digits of the owner hash in a [`slot_workspace_name`].
const SLOT_OWNER_HASH_LEN: usize = 8;

const BYTES_PER_GB: u64 = 1024 * 1024 * 1024;

/// What kind of SACE scratch directory an entry is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScratchKind {
    /// `<temp>/sace-test-target/<hash>-p<pid>`.
    TargetDir,
    /// `<temp>/sace-run-tests-<pid>-<seq>`.
    RunTests,
    /// `<temp>/sace-exportpr-<pid>-<seq>` (or `sace-export-pr-<pid>-<seq>`).
    ExportPr,
    /// `<temp>/sace-sync-<pid>-<seq>`.
    Sync,
    /// `<temp>/sace-slice-<pid>-<seq>`.
    Slice,
    /// `<warm target>/w-<8 hex>-p<pid>-s<index>` (or the legacy
    /// `workspace-<repo key>-p<pid>-slot-<index>`).
    SlotWorkspace,
    /// `<warm target>/.st-<pid>-<seq>`: a cold slot sync's staging copy (or the legacy
    /// `.workspace-<repo key>-p<pid>-slot-<index>.staging-<pid>-<seq>`).
    SlotStaging,
}

/// Why a directory was removed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RemovalReason {
    /// Its owner PID is definitely no longer running.
    DeadOwner,
    /// This process removed its own target dirs on a graceful exit.
    OwnerExit,
}

/// Result of the portable `sace-host` PID probe (`Unknown` must be treated like `Alive`).
pub use sace_host::PidLiveness;

/// Decides whether a PID is running. [`SystemPidProbe`] asks the OS; tests inject fakes.
pub trait PidProbe {
    fn liveness(&self, pid: u32) -> PidLiveness;
}

/// The OS probe ([`sace_host::pid_liveness`]: `/proc/<pid>` on Linux, `ps -p` on other Unixes,
/// `tasklist` on Windows).
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemPidProbe;

impl PidProbe for SystemPidProbe {
    fn liveness(&self, pid: u32) -> PidLiveness {
        probe_pid(pid)
    }
}

/// Tunables of one sweep.
#[derive(Clone, Debug)]
pub struct ScratchSweepConfig {
    /// Wall-clock "now" the directory mtimes are compared against (injected: never read here).
    pub now: SystemTime,
    /// Minimum age (TTL) of a dead owner's `run_tests` / `export_pr` scratch dir before removal.
    pub max_age: Duration,
    /// Optional `<temp>/sace-test-target` size cap (`SACE_TARGET_CACHE_MAX_GB`).
    pub target_cache_max_bytes: Option<u64>,
    /// This process: its directories are never swept.
    pub self_pid: u32,
    /// Warm `CARGO_TARGET_DIR`s shared across processes (`SACE_CARGO_TARGET_DIR`,
    /// `SACE_TEST_TARGET_DIR`), swept for dead owners' `workspace-*-p<pid>-slot-<n>` dirs.
    pub workspace_roots: Vec<PathBuf>,
}

impl ScratchSweepConfig {
    /// Defaults: `max_age` 3600 s, no size cap, this process's PID.
    pub fn new(now: SystemTime) -> Self {
        Self {
            now,
            max_age: Duration::from_secs(DEFAULT_MAX_AGE_SECS),
            target_cache_max_bytes: None,
            self_pid: std::process::id(),
            workspace_roots: Vec::new(),
        }
    }

    /// [`Self::new`] overridden by `SACE_SCRATCH_MAX_AGE_SECS` and `SACE_TARGET_CACHE_MAX_GB`
    /// (`0` or unparsable = no cap).
    pub fn from_env(now: SystemTime) -> Self {
        let mut config = Self::new(now);
        if let Some(secs) = env_u64("SACE_SCRATCH_MAX_AGE_SECS") {
            config.max_age = Duration::from_secs(secs);
        }
        config.target_cache_max_bytes = env_u64("SACE_TARGET_CACHE_MAX_GB")
            .filter(|gb| *gb > 0)
            .map(|gb| gb.saturating_mul(BYTES_PER_GB));
        config.workspace_roots = ["SACE_CARGO_TARGET_DIR", "SACE_TEST_TARGET_DIR"]
            .into_iter()
            .filter_map(std::env::var_os)
            .filter(|raw| !raw.is_empty())
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .collect();
        config
    }
}

/// One removed directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RemovedScratch {
    pub path: String,
    pub kind: ScratchKind,
    pub reason: RemovalReason,
    /// Apparent size (sum of file lengths, symlinks not followed) before removal.
    pub bytes: u64,
}

/// What one sweep did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ScratchSweepReport {
    pub removed: Vec<RemovedScratch>,
    pub reclaimed_bytes: u64,
    /// SACE-named directories left in place (live / unverifiable / own owner, or too young).
    pub kept: usize,
    /// Size of the target dirs still present, measured only when a size cap is configured.
    pub target_cache_bytes: Option<u64>,
    pub warnings: Vec<String>,
    pub errors: Vec<String>,
    /// The sweep stopped early because its cancel flag was raised.
    pub cancelled: bool,
}

impl ScratchSweepReport {
    /// Fold `other` (a sweep of another root) into this report.
    pub fn merge(&mut self, other: Self) {
        self.removed.extend(other.removed);
        self.reclaimed_bytes = self.reclaimed_bytes.saturating_add(other.reclaimed_bytes);
        self.kept += other.kept;
        self.target_cache_bytes = match (self.target_cache_bytes, other.target_cache_bytes) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            (a, b) => a.or(b),
        };
        self.warnings.extend(other.warnings);
        self.errors.extend(other.errors);
        self.cancelled |= other.cancelled;
    }

    /// One-line human summary for logs.
    pub fn summary(&self) -> String {
        format!(
            "removed {} dir(s), reclaimed {} MiB, kept {}, {} warning(s), {} error(s){}",
            self.removed.len(),
            self.reclaimed_bytes / (1024 * 1024),
            self.kept,
            self.warnings.len(),
            self.errors.len(),
            if self.cancelled { " (cancelled)" } else { "" },
        )
    }

    /// The report as JSON (the `scratch` section of `gc_sweep`).
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// Measure `path`, re-check `still_reclaimable` right before deleting (measuring a large tree
    /// takes a while and its owner PID may be reused meanwhile), then remove it and record the
    /// outcome. `true` when the directory is gone.
    fn remove(
        &mut self,
        kind: ScratchKind,
        path: &Path,
        reason: RemovalReason,
        still_reclaimable: impl FnOnce() -> bool,
    ) -> bool {
        let bytes = tree_size(path);
        if !still_reclaimable() {
            return false;
        }
        match remove_dir_all_forced(path) {
            Ok(()) => {
                self.reclaimed_bytes = self.reclaimed_bytes.saturating_add(bytes);
                self.removed.push(RemovedScratch {
                    path: path.display().to_string(),
                    kind,
                    reason,
                    bytes,
                });
                true
            }
            Err(error) => {
                self.errors
                    .push(format!("remove {}: {error}", path.display()));
                false
            }
        }
    }
}

/// A server's opt-in to sweeping `temp_dir` on every `gc_sweep` tool call (the `scratch`
/// section of its reply), held by the [`crate::McpServer`] instance
/// ([`crate::McpServer::with_scratch_gc`]). Off by default so embedded and test servers never
/// touch the shared temp dir; `sace-server serve` turns it on for its repos.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScratchGcConfig {
    temp_dir: PathBuf,
    extra_roots: Vec<PathBuf>,
}

impl ScratchGcConfig {
    /// Sweep `temp_dir` (normally [`std::env::temp_dir`]).
    pub fn new(temp_dir: PathBuf) -> Self {
        Self {
            temp_dir,
            extra_roots: Vec::new(),
        }
    }

    /// Also sweep `root` (e.g. a short `SACE_SCRATCH_ROOT`, issue #282); a root already swept is
    /// ignored.
    #[must_use]
    pub fn with_extra_root(mut self, root: PathBuf) -> Self {
        if root != self.temp_dir && !self.extra_roots.contains(&root) {
            self.extra_roots.push(root);
        }
        self
    }

    /// The swept temp dir.
    pub fn temp_dir(&self) -> &Path {
        &self.temp_dir
    }

    /// Every swept root: the temp dir, then each extra root.
    pub fn roots(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.temp_dir.as_path())
            .chain(self.extra_roots.iter().map(PathBuf::as_path))
    }

    /// One sweep of every root at wall-clock `now` with the environment's tunables
    /// ([`ScratchSweepConfig::from_env`]) and the OS PID probe.
    pub fn sweep(&self, now: SystemTime) -> ScratchSweepReport {
        let config = ScratchSweepConfig::from_env(now);
        let mut report = ScratchSweepReport::default();
        for root in self.roots() {
            report.merge(sweep_stale_scratch(root, &config));
        }
        report
    }
}

/// The scratch roots a server sweeps: [`crate::test_runner::scratch_base_dir`] (where
/// `run_tests` writes) and the system temp dir (where `sace-git` stages and pre-#282 processes
/// wrote), deduplicated, temp dir first.
#[must_use]
pub fn default_scratch_gc_config() -> ScratchGcConfig {
    ScratchGcConfig::new(std::env::temp_dir())
        .with_extra_root(crate::test_runner::scratch_base_dir())
}

/// Reap orphaned SACE scratch and Cargo target directories directly under `temp_dir`, with the
/// OS PID probe and no cancellation. See the module docs for the safety rules.
pub fn sweep_stale_scratch(temp_dir: &Path, config: &ScratchSweepConfig) -> ScratchSweepReport {
    sweep_stale_scratch_with(temp_dir, config, &SystemPidProbe, &AtomicBool::new(false))
}

/// [`sweep_stale_scratch`] with an injected `probe` and a `cancel` flag checked before each entry
/// (so a graceful shutdown never waits for more than one in-flight removal).
pub fn sweep_stale_scratch_with(
    temp_dir: &Path,
    config: &ScratchSweepConfig,
    probe: &dyn PidProbe,
    cancel: &AtomicBool,
) -> ScratchSweepReport {
    let mut report = ScratchSweepReport::default();
    for (name, path) in sorted_entries(temp_dir, &mut report) {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            return report;
        }
        let Some((kind, pid)) = classify_scratch(&name) else {
            continue;
        };
        let Some(age) = directory_age(&path, config.now) else {
            continue;
        };
        // Liveness is probed before measuring and again right before the removal; `Alive` and
        // `Unknown` always keep the directory.
        let reap = pid != config.self_pid
            && age >= config.max_age
            && probe.liveness(pid) == PidLiveness::Dead;
        let still_dead = || probe.liveness(pid) == PidLiveness::Dead;
        if !(reap && report.remove(kind, &path, RemovalReason::DeadOwner, still_dead)) {
            report.kept += 1;
        }
    }
    for target_root in TARGET_ROOTS {
        sweep_target_root(
            &temp_dir.join(target_root),
            config,
            probe,
            cancel,
            &mut report,
        );
    }
    for root in &config.workspace_roots {
        sweep_slot_workspaces(root, config, probe, cancel, &mut report);
    }
    report
}

/// Dead owners' slot workspaces ([`parse_slot_workspace_pid`]) and cold-sync staging copies
/// ([`parse_slot_staging_pid`]) directly under the shared warm target `root` (the per-slot
/// `slot-<n>` target dirs there are shared and warm: never touched).
fn sweep_slot_workspaces(
    root: &Path,
    config: &ScratchSweepConfig,
    probe: &dyn PidProbe,
    cancel: &AtomicBool,
    report: &mut ScratchSweepReport,
) {
    if !is_real_dir(root) {
        return;
    }
    for (name, path) in sorted_entries(root, report) {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            return;
        }
        let Some((kind, pid)) = parse_slot_workspace_pid(&name)
            .map(|pid| (ScratchKind::SlotWorkspace, pid))
            .or_else(|| parse_slot_staging_pid(&name).map(|pid| (ScratchKind::SlotStaging, pid)))
        else {
            continue;
        };
        if !is_real_dir(&path) {
            continue;
        }
        let reap = pid != config.self_pid && probe.liveness(pid) == PidLiveness::Dead;
        let still_dead = || probe.liveness(pid) == PidLiveness::Dead;
        if !(reap && report.remove(kind, &path, RemovalReason::DeadOwner, still_dead)) {
            report.kept += 1;
        }
    }
}

/// Remove this process's (`pid`) own `<temp_dir>/sace-t/*-p<pid>` (and legacy
/// `sace-test-target/*-p<pid>`) dirs: the graceful shutdown hook. Never touches another PID's
/// directory.
pub fn cleanup_own_targets(temp_dir: &Path, pid: u32) -> ScratchSweepReport {
    let mut report = ScratchSweepReport::default();
    for target_root in TARGET_ROOTS {
        let root = temp_dir.join(target_root);
        if !is_real_dir(&root) {
            continue;
        }
        for (name, path) in sorted_entries(&root, &mut report) {
            if parse_target_pid(&name) == Some(pid) && is_real_dir(&path) {
                report.remove(
                    ScratchKind::TargetDir,
                    &path,
                    RemovalReason::OwnerExit,
                    || true,
                );
            }
        }
    }
    report
}

/// `fs::remove_dir_all`, retried once after making the whole tree owner-writable (never following
/// symlinks) so read-only build artifacts (Go / Swift / Cargo caches) cannot wedge it. A path that
/// is already gone counts as removed.
pub fn remove_dir_all_forced(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(_) => {}
    }
    make_tree_writable(path);
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Liveness of `pid` on this host ([`sace_host::pid_liveness`]). `0` is never a real owner
/// (`Unknown`); this process is `Alive`.
pub fn probe_pid(pid: u32) -> PidLiveness {
    sace_host::pid_liveness(pid)
}

/// `<hash>-p<pid>` where `<hash>` is exactly 8 (`per_process_target_dir`) or 16 (its pre-#282
/// spelling) lowercase hex digits.
pub fn parse_target_pid(name: &str) -> Option<u32> {
    let (hash, pid) = name.split_once("-p")?;
    if matches!(hash.len(), 8 | 16) && is_lower_hex(hash) {
        parse_pid(pid)
    } else {
        None
    }
}

/// The kind and owner PID of a top-level temp-dir entry, for exact SACE scratch names only.
pub fn classify_scratch(name: &str) -> Option<(ScratchKind, u32)> {
    SCRATCH_PREFIXES.iter().find_map(|(prefix, kind)| {
        let pid = parse_pid_seq(name.strip_prefix(prefix)?)?;
        Some((*kind, pid))
    })
}

/// The workspace directory name of test slot `index` of workspace `owner` (a repo id plus its
/// pool id) in process `pid`: `w-<sha256(owner)[..8]>-p<pid>-s<index>`. Compact (issue #282) yet
/// collision-resistant across the few owners one process holds, and the PID stays extractable
/// ([`parse_slot_workspace_pid`]) so a dead process's workspaces are reaped.
#[must_use]
pub fn slot_workspace_name(owner: &str, pid: u32, index: usize) -> String {
    let hash = sace_model::sha256_hex(owner.as_bytes());
    let short = hash.get(..SLOT_OWNER_HASH_LEN).unwrap_or(hash.as_str());
    format!("{SLOT_WORKSPACE_PREFIX}{short}-p{pid}-s{index}")
}

/// The owner PID of a slot workspace name: the compact `w-<8 hex>-p<pid>-s<index>`
/// ([`slot_workspace_name`]) or the legacy `workspace-<repo key>-p<pid>-slot-<index>`
/// (`<repo key>` non-empty and percent-encoded, so the LAST `-p` before `-slot-` is the PID's).
/// `<pid>` and `<index>` are all-digit.
pub fn parse_slot_workspace_pid(name: &str) -> Option<u32> {
    if let Some(rest) = name.strip_prefix(SLOT_WORKSPACE_PREFIX) {
        let (hash, rest) = rest.split_once("-p")?;
        let (pid, index) = rest.split_once("-s")?;
        let is_hash = hash.len() == SLOT_OWNER_HASH_LEN && is_lower_hex(hash);
        return if is_hash && all_digits(index) {
            parse_pid(pid)
        } else {
            None
        };
    }
    let rest = name.strip_prefix(LEGACY_SLOT_WORKSPACE_PREFIX)?;
    let (owner, index) = rest.rsplit_once("-slot-")?;
    if !all_digits(index) {
        return None;
    }
    let (key, pid) = owner.rsplit_once("-p")?;
    if key.is_empty() { None } else { parse_pid(pid) }
}

/// The owner PID of a cold slot sync's staging sibling: the compact `.st-<pid>-<seq>`
/// ([`crate::test_runner::SLOT_STAGING_PREFIX`]) or the legacy
/// `.<slot workspace name>.staging-<pid>-<seq>` (the PID after `.staging-` is the creator's).
pub fn parse_slot_staging_pid(name: &str) -> Option<u32> {
    if let Some(rest) = name
        .strip_prefix(crate::test_runner::SLOT_STAGING_PREFIX)
        .and_then(|rest| rest.strip_prefix('-'))
    {
        return parse_pid_seq(rest);
    }
    let (workspace, rest) = name.strip_prefix('.')?.rsplit_once(".staging-")?;
    parse_slot_workspace_pid(workspace)?;
    parse_pid_seq(rest)
}

fn is_lower_hex(text: &str) -> bool {
    text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Dead-owner target dirs under `root`, then the (reporting-only) size cap over the survivors.
fn sweep_target_root(
    root: &Path,
    config: &ScratchSweepConfig,
    probe: &dyn PidProbe,
    cancel: &AtomicBool,
    report: &mut ScratchSweepReport,
) {
    if !is_real_dir(root) {
        return;
    }
    let mut remaining = Vec::new();
    for (name, path) in sorted_entries(root, report) {
        if cancel.load(Ordering::Relaxed) {
            report.cancelled = true;
            return;
        }
        let Some(pid) = parse_target_pid(&name) else {
            continue;
        };
        if !is_real_dir(&path) {
            continue;
        }
        let reap = pid != config.self_pid && probe.liveness(pid) == PidLiveness::Dead;
        let still_dead = || probe.liveness(pid) == PidLiveness::Dead;
        let kind = ScratchKind::TargetDir;
        if !(reap && report.remove(kind, &path, RemovalReason::DeadOwner, still_dead)) {
            report.kept += 1;
            remaining.push(path);
        }
    }
    if let Some(cap) = config.target_cache_max_bytes {
        // Dead owners' dirs (the only evictable ones) are already gone, oldest or not: what is
        // left belongs to live or unverifiable processes and is never evicted for size.
        let total = remaining
            .iter()
            .map(|path| tree_size(path))
            .fold(0_u64, u64::saturating_add);
        report.target_cache_bytes = Some(total);
        if total > cap {
            report.warnings.push(format!(
                "{} holds {total} bytes, over the SACE_TARGET_CACHE_MAX_GB cap of {cap} bytes, but \
                 every remaining target dir belongs to a live (or unverifiable) process",
                root.display()
            ));
        }
    }
}

/// `<pid>-<seq>`, both all-digit.
fn parse_pid_seq(rest: &str) -> Option<u32> {
    let (pid, seq) = rest.split_once('-')?;
    if all_digits(seq) {
        parse_pid(pid)
    } else {
        None
    }
}

fn parse_pid(digits: &str) -> Option<u32> {
    if all_digits(digits) {
        digits.parse().ok().filter(|pid| *pid > 0)
    } else {
        None
    }
}

fn all_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.trim().parse().ok()
}

/// `(file name, path)` of every UTF-8-named entry of `dir`, sorted by name. A missing `dir` is
/// empty; any other read error is recorded.
fn sorted_entries(dir: &Path, report: &mut ScratchSweepReport) -> Vec<(String, PathBuf)> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            report
                .errors
                .push(format!("read {}: {error}", dir.display()));
            return Vec::new();
        }
    };
    let mut named: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry.path())))
        .collect();
    named.sort();
    named
}

/// A real directory (a symlink to one is not).
fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

/// Age of the real directory `path` at `now` (zero for a future or unreadable mtime); `None` when
/// `path` is not a real directory.
fn directory_age(path: &Path, now: SystemTime) -> Option<Duration> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_dir() {
        return None;
    }
    Some(
        meta.modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .unwrap_or(Duration::ZERO),
    )
}

/// Paths of `dir`'s entries (empty when unreadable).
fn child_paths(dir: &Path) -> Vec<PathBuf> {
    fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .collect()
        })
        .unwrap_or_default()
}

/// Sum of file lengths under `root`, never following symlinks.
pub(crate) fn tree_size(root: &Path) -> u64 {
    let mut total = 0_u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.is_dir() {
            stack.extend(child_paths(&path));
        } else {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Make every directory and file under `root` owner-writable (directories also readable and
/// searchable), skipping symlinks so nothing outside the tree is ever chmod-ed.
fn make_tree_writable(root: &Path) {
    let mut stack = vec![root.to_path_buf()];
    while let Some(path) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        platform::make_writable(&path, &meta);
        if meta.is_dir() {
            stack.extend(child_paths(&path));
        }
    }
}

/// Platform-specific permission fix-ups (one item per platform).
mod platform {
    use std::fs;
    use std::path::Path;

    #[cfg(unix)]
    pub(super) fn make_writable(path: &Path, meta: &fs::Metadata) {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        let wanted = if meta.is_dir() {
            mode | 0o700
        } else {
            mode | 0o200
        };
        if wanted != mode {
            // Best effort: a failure surfaces as the retried removal's error.
            let _best_effort = fs::set_permissions(path, fs::Permissions::from_mode(wanted));
        }
    }

    #[cfg(not(unix))]
    #[expect(
        clippy::permissions_set_readonly_false,
        reason = "no mode bits here: clearing the read-only attribute of an entry of a tree that is \
                  about to be deleted is exactly the intent"
    )]
    pub(super) fn make_writable(path: &Path, meta: &fs::Metadata) {
        let mut permissions = meta.permissions();
        if permissions.readonly() {
            permissions.set_readonly(false);
            let _best_effort = fs::set_permissions(path, permissions);
        }
    }
}

/// Reap dead-PID `<base>/sace-t/*-p<dead_pid>` (and legacy `sace-test-target/*-p<dead_pid>`)
/// target directories under `base` using the OS PID probe (issue #301).
#[must_use]
pub fn reap_dead_targets_in(base: &Path) -> ScratchSweepReport {
    reap_dead_targets_with(base, std::process::id(), &SystemPidProbe)
}

/// [`reap_dead_targets_in`] with an injected `self_pid` and [`PidProbe`] for deterministic tests.
#[must_use]
pub fn reap_dead_targets_with(
    base: &Path,
    self_pid: u32,
    probe: &dyn PidProbe,
) -> ScratchSweepReport {
    let mut config = ScratchSweepConfig::new(std::time::UNIX_EPOCH);
    config.self_pid = self_pid;
    let cancel = AtomicBool::new(false);
    let mut report = ScratchSweepReport::default();
    for target_root in TARGET_ROOTS {
        sweep_target_root(
            &base.join(target_root),
            &config,
            probe,
            &cancel,
            &mut report,
        );
    }
    report
}

#[cfg(test)]
mod tests;

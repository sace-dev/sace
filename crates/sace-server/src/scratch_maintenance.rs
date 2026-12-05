use sace_engine::Clock;
use sace_sgp::scratch_gc::{
    PidProbe, ScratchSweepConfig, ScratchSweepReport, SystemPidProbe, cleanup_own_targets,
    sweep_stale_scratch_with,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, UNIX_EPOCH};
use tokio::sync::watch;

/// Admission gate of the server's test target directories: every `run_tests` holds a
/// [`Self::reserve`] guard while it may write into one, and shutdown cleanup
/// ([`ScratchMaintenance::cleanup_on_exit`]) closes it only once no guard is held. Instance
/// state shared (`Arc`) by the registry's repos and the server's [`ScratchMaintenance`], never a
/// process global, so embedded servers and tests never see each other's shutdown.
#[derive(Debug, Default)]
pub struct TestTargetGate {
    state: Mutex<GateState>,
}

#[derive(Debug, Default)]
struct GateState {
    closed: bool,
    reservations: usize,
}

/// One test's hold on [`TestTargetGate`]; released on drop. `Send`, so a queued test's
/// dispatcher can hand it to the thread that runs the test.
#[derive(Debug)]
#[must_use = "the reservation ends when dropped"]
pub struct TestTargetReservation<'a> {
    gate: &'a TestTargetGate,
}

impl Drop for TestTargetReservation<'_> {
    fn drop(&mut self) {
        let mut state = self.gate.lock();
        state.reservations = state.reservations.saturating_sub(1);
    }
}

impl TestTargetGate {
    /// An open gate.
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keep shutdown cleanup out of the target directories until the guard drops; `None` once
    /// the gate is closed (the server is shutting down).
    pub fn reserve(&self) -> Option<TestTargetReservation<'_>> {
        let mut state = self.lock();
        if state.closed {
            return None;
        }
        state.reservations += 1;
        Some(TestTargetReservation { gate: self })
    }

    /// Close admission for good: `false` (still open) while any test holds a reservation.
    pub fn close(&self) -> bool {
        let mut state = self.lock();
        if state.reservations > 0 {
            return false;
        }
        state.closed = true;
        true
    }

    /// `true` once [`Self::close`] succeeded.
    pub fn is_closed(&self) -> bool {
        self.lock().closed
    }
}

/// Lifecycle settings for the server process's scratch directories.
#[derive(Clone, Debug)]
pub struct ScratchMaintenance {
    temp_root: PathBuf,
    /// Further roots swept alongside `temp_root` (a short `--scratch-root` /
    /// `SACE_SCRATCH_ROOT`, issue #282).
    extra_roots: Vec<PathBuf>,
    interval: Option<Duration>,
    keep_targets: bool,
    test_targets: Arc<TestTargetGate>,
}

impl ScratchMaintenance {
    /// Read the server lifecycle overrides once at startup.
    #[must_use]
    pub fn from_env(temp_root: PathBuf) -> Self {
        let interval = std::env::var("SACE_SCRATCH_SWEEP_SECS").ok();
        let keep_targets = std::env::var("SACE_KEEP_TEST_TARGET_ON_EXIT").ok();
        Self::new(temp_root, interval.as_deref(), keep_targets.as_deref())
    }

    fn new(temp_root: PathBuf, interval: Option<&str>, keep_targets: Option<&str>) -> Self {
        let seconds = interval
            .and_then(|value| value.trim().parse::<u64>().ok())
            .unwrap_or(900);
        Self {
            temp_root,
            extra_roots: Vec::new(),
            interval: (seconds != 0).then(|| Duration::from_secs(seconds)),
            keep_targets: keep_targets.is_some_and(|value| value.trim() == "1"),
            test_targets: Arc::new(TestTargetGate::new()),
        }
    }

    /// Also sweep (and clean this process's targets under) `root`; a root already covered is
    /// ignored.
    #[must_use]
    pub fn with_extra_root(mut self, root: PathBuf) -> Self {
        if root != self.temp_root && !self.extra_roots.contains(&root) {
            self.extra_roots.push(root);
        }
        self
    }

    /// Every root this maintenance covers: the temp root, then each extra root.
    fn roots(&self) -> Vec<PathBuf> {
        std::iter::once(self.temp_root.clone())
            .chain(self.extra_roots.iter().cloned())
            .collect()
    }

    /// Guard `gate` (the registry's [`crate::registry::RegistryConfig::test_targets`]) on exit.
    #[must_use]
    pub fn with_test_targets(mut self, gate: Arc<TestTargetGate>) -> Self {
        self.test_targets = gate;
        self
    }

    /// Sweep at startup, then wait between sweeps. A stop signal cancels the scan
    /// between entries and joins the blocking worker before returning.
    pub async fn run(self, stop: watch::Receiver<bool>, clock: Arc<dyn Clock>) {
        let config = ScratchSweepConfig::from_env(UNIX_EPOCH);
        self.run_with_probe(stop, clock, config, SystemPidProbe)
            .await;
    }

    async fn run_with_probe(
        self,
        mut stop: watch::Receiver<bool>,
        clock: Arc<dyn Clock>,
        config: ScratchSweepConfig,
        probe: impl PidProbe + Clone + Send + 'static,
    ) {
        let mut trigger = "startup";
        while !*stop.borrow() {
            let cancel = Arc::new(AtomicBool::new(false));
            let worker_cancel = Arc::clone(&cancel);
            let roots = self.roots();
            let probe = probe.clone();
            let clock = Arc::clone(&clock);
            let mut sweep_config = config.clone();
            let mut worker = tokio::task::spawn_blocking(move || {
                let now = UNIX_EPOCH
                    .checked_add(Duration::from_millis(clock.now_ms()))
                    .unwrap_or(UNIX_EPOCH);
                sweep_config.now = now;
                let mut report = ScratchSweepReport::default();
                for root in &roots {
                    report.merge(sweep_stale_scratch_with(
                        root,
                        &sweep_config,
                        &probe,
                        &worker_cancel,
                    ));
                }
                log_report(trigger, &report);
            });

            let (result, stopping) = tokio::select! {
                biased;
                _ = stop.changed() => {
                    cancel.store(true, Ordering::Relaxed);
                    (worker.await, true)
                }
                result = &mut worker => (result, false),
            };
            if let Err(error) = result {
                eprintln!("sace-server: scratch {trigger} sweep task failed: {error}");
            }
            if stopping {
                return;
            }
            let Some(interval) = self.interval else {
                return;
            };
            tokio::select! {
                biased;
                _ = stop.changed() => return,
                () = tokio::time::sleep(interval) => trigger = "periodic",
            }
        }
    }

    /// Reclaim this process's build directories after both listeners have drained.
    pub async fn cleanup_on_exit(self) {
        if self.keep_targets {
            return;
        }
        // An HTTP client can disconnect while its blocking test command still runs.
        if !self.test_targets.close() {
            eprintln!("sace-server: skipping scratch shutdown cleanup while tests are active");
            return;
        }
        let roots = self.roots();
        let result = tokio::task::spawn_blocking(move || {
            let mut report = ScratchSweepReport::default();
            for root in &roots {
                report.merge(cleanup_own_targets(root, std::process::id()));
            }
            log_report("shutdown", &report);
        })
        .await;
        if let Err(error) = result {
            eprintln!("sace-server: scratch shutdown cleanup task failed: {error}");
        }
    }
}

fn log_report(trigger: &str, report: &ScratchSweepReport) {
    if !report.removed.is_empty() || !report.warnings.is_empty() || !report.errors.is_empty() {
        eprintln!(
            "sace-server: scratch {trigger} sweep removed {} dir(s), reclaimed {} bytes ({} warnings, {} errors)",
            report.removed.len(),
            report.reclaimed_bytes,
            report.warnings.len(),
            report.errors.len(),
        );
        for detail in report.warnings.iter().chain(&report.errors).take(5) {
            eprintln!("sace-server: scratch {trigger} sweep: {detail}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ScratchMaintenance, TestTargetGate};
    use sace_engine::{Clock, SimClock};
    use sace_sgp::SystemClock;
    use sace_sgp::scratch_gc::{PidLiveness, PidProbe, ScratchSweepConfig, TARGET_ROOT};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, UNIX_EPOCH};
    use tokio::sync::watch;

    const OTHER_PID: u32 = 1;

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new() -> Self {
            static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);
            let now = SystemClock.now_ms();
            let seq = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "sace-server-scratch-gc-test-{}-{now}-{seq}",
                std::process::id()
            ));
            fs::create_dir(&root).expect("create isolated temp root");
            Self(root)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Clone)]
    struct DeadOwner;

    impl PidProbe for DeadOwner {
        fn liveness(&self, _: u32) -> PidLiveness {
            PidLiveness::Dead
        }
    }

    fn target(root: &Path, pid: u32) -> PathBuf {
        let name = format!("0000000000000000-p{pid}");
        let target = root.join(TARGET_ROOT).join(name);
        fs::create_dir_all(&target).expect("create target fixture");
        target
    }

    async fn wait_until_removed(path: &Path) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while path.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("scratch sweep should remove fixture");
    }

    #[test]
    fn lifecycle_config_parses_intervals_and_exit_opt_out() {
        let settings = |interval, keep| ScratchMaintenance::new(PathBuf::new(), interval, keep);
        let default = Some(Duration::from_mins(15));
        let configured = Some(Duration::from_mins(1));
        assert_eq!(settings(None, None).interval, default);
        assert_eq!(settings(Some("invalid"), None).interval, default);
        assert_eq!(settings(Some(" 60 "), None).interval, configured);
        assert_eq!(settings(Some("0"), None).interval, None);
        assert!(!settings(None, None).keep_targets);
        assert!(!settings(None, Some("0")).keep_targets);
        assert!(settings(None, Some("1")).keep_targets);
    }

    #[tokio::test]
    async fn zero_interval_still_runs_startup_sweep_once() {
        let root = TempRoot::new();
        let dead = target(root.path(), OTHER_PID);
        let own = target(root.path(), std::process::id());
        let (_stop, stop_receiver) = watch::channel(false);
        let settings = ScratchMaintenance::new(root.path().to_owned(), Some("0"), None);

        settings
            .run_with_probe(
                stop_receiver,
                Arc::new(SystemClock),
                ScratchSweepConfig::new(UNIX_EPOCH),
                DeadOwner,
            )
            .await;

        assert!(!dead.exists());
        assert!(own.is_dir());
    }

    #[tokio::test]
    async fn periodic_sweep_runs_again_and_stops() {
        let root = TempRoot::new();
        let first = target(root.path(), OTHER_PID);
        let (stop, stop_receiver) = watch::channel(false);
        let mut settings = ScratchMaintenance::new(root.path().to_owned(), None, None);
        settings.interval = Some(Duration::from_millis(10));
        // Advance past the scratch TTL without waiting in real time.
        let aged_now = SystemClock.now_ms().saturating_add(7_200_000);
        let clock = Arc::new(SimClock::new(aged_now));
        let config = ScratchSweepConfig::new(UNIX_EPOCH);
        let task = tokio::spawn(settings.run_with_probe(stop_receiver, clock, config, DeadOwner));
        wait_until_removed(&first).await;

        let second = root.path().join(format!("sace-run-tests-{OTHER_PID}-1"));
        fs::create_dir(&second).expect("create scratch fixture between sweeps");
        let export = root.path().join(format!("sace-exportpr-{OTHER_PID}-2"));
        fs::create_dir(&export).expect("create export scratch fixture between sweeps");
        wait_until_removed(&second).await;
        wait_until_removed(&export).await;

        stop.send_replace(true);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("scratch maintenance should stop")
            .expect("maintenance task should succeed");
    }

    #[tokio::test]
    async fn extra_scratch_root_is_swept_and_cleaned_alongside_the_temp_root() {
        // Issue #282: a short `--scratch-root` holds run_tests targets while sace-git and
        // pre-#282 processes still write under the temp dir; both must be reaped.
        let temp = TempRoot::new();
        let short = TempRoot::new();
        let dead_temp = target(temp.path(), OTHER_PID);
        let dead_short = target(short.path(), OTHER_PID);
        let (_stop, stop_receiver) = watch::channel(false);
        ScratchMaintenance::new(temp.path().to_owned(), Some("0"), None)
            .with_extra_root(short.path().to_owned())
            .with_extra_root(temp.path().to_owned())
            .run_with_probe(
                stop_receiver,
                Arc::new(SystemClock),
                ScratchSweepConfig::new(UNIX_EPOCH),
                DeadOwner,
            )
            .await;
        assert!(!dead_temp.exists());
        assert!(!dead_short.exists());

        let own = target(short.path(), std::process::id());
        ScratchMaintenance::new(temp.path().to_owned(), None, None)
            .with_extra_root(short.path().to_owned())
            .cleanup_on_exit()
            .await;
        assert!(
            !own.exists(),
            "own targets under the extra root are cleaned on exit"
        );
    }

    #[tokio::test]
    async fn shutdown_cleans_only_own_targets_unless_opted_out() {
        let root = TempRoot::new();
        let own = target(root.path(), std::process::id());
        let other = target(root.path(), OTHER_PID);
        let same_prefix = root
            .path()
            .join(TARGET_ROOT)
            .join(format!("0000000000000000-p{}2", std::process::id()));
        fs::create_dir(&same_prefix).expect("create target fixture with a longer PID");
        let gate = Arc::new(TestTargetGate::new());

        ScratchMaintenance::new(root.path().to_owned(), None, Some("1"))
            .with_test_targets(Arc::clone(&gate))
            .cleanup_on_exit()
            .await;
        assert!(own.is_dir());
        assert!(!gate.is_closed());

        ScratchMaintenance::new(root.path().to_owned(), None, None)
            .with_test_targets(Arc::clone(&gate))
            .cleanup_on_exit()
            .await;
        assert!(!own.exists());
        assert!(other.is_dir());
        assert!(same_prefix.is_dir());
        assert!(gate.is_closed());
        assert!(gate.reserve().is_none(), "no test starts after shutdown");
    }

    #[test]
    fn target_admission_stays_open_while_a_test_can_still_write() {
        let gate = TestTargetGate::new();
        let reservation = gate.reserve().expect("reserve target");
        assert!(!gate.close());
        drop(reservation);

        assert!(gate.close());
        assert!(gate.is_closed());
        // Instances are independent: another server's gate is still open.
        assert!(TestTargetGate::new().reserve().is_some());
    }
}

//! Bounded `run_tests` workspace slot pool and per-slot Cargo target/workspace paths.

use crate::scheduler::CapacitySignal;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

/// Non-Cargo `run_tests` commands (`vitest`, `pytest`, `go test`, `sh -c "echo ok"`, ...) of one
/// repo allowed to run at once. They never take a Cargo slot (nor wait for one): this cap only
/// bounds the scratch workspaces and child process trees a burst of them can create.
pub(super) const SGP_MAX_NON_CARGO_RUNS: usize = 16;

/// Bounded pool of `run_tests` slots `0..capacity` (stdlib `Mutex` + `Condvar`, no `unsafe`):
/// [`Self::acquire`] hands out the LOWEST free index and blocks while every slot is taken; the
/// [`TestSlot`] guard gives its index back on drop (every exit path, panic unwind included),
/// wakes one waiter and raises the shared [`CapacitySignal`] for queued-test dispatchers.
///
/// The pool OWNS its warm-workspace state: a process-unique `workspace_id` naming its slot
/// workspaces and each used slot's [`sace_sgp::test_runner::WarmSlot`] manifest. Both live and
/// die with the pool (no side table keyed by its address), so two pools never share a workspace
/// and a dropped pool leaves nothing behind.
#[derive(Debug)]
pub struct TestSlotPool {
    free: Mutex<BTreeSet<usize>>,
    returned: Condvar,
    capacity: usize,
    workspace_id: u64,
    slots: Mutex<BTreeMap<usize, sace_sgp::test_runner::WarmSlot>>,
    pub(super) released: Arc<CapacitySignal>,
}

impl TestSlotPool {
    /// A pool of `capacity` slots (`0` behaves as `1`).
    pub fn new(capacity: usize) -> Self {
        /// Monotonic pool id allocator (never reused within the process).
        static NEXT_WORKSPACE_ID: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let capacity = capacity.max(1);
        Self {
            free: Mutex::new((0..capacity).collect()),
            returned: Condvar::new(),
            capacity,
            workspace_id: NEXT_WORKSPACE_ID.fetch_add(1, Ordering::Relaxed),
            slots: Mutex::new(BTreeMap::new()),
            released: Arc::new(CapacitySignal::default()),
        }
    }

    /// Raise `signal` (normally the lane scheduler's) whenever a slot comes back.
    #[must_use]
    pub fn with_release_signal(mut self, signal: Arc<CapacitySignal>) -> Self {
        self.released = signal;
        self
    }

    /// This pool's process-unique workspace id (`<repo>-pool-<id>` workspace owners).
    pub fn workspace_id(&self) -> u64 {
        self.workspace_id
    }

    /// The warm manifest of slot `index` (created empty on first use).
    pub(super) fn warm_state(&self, index: usize) -> sace_sgp::test_runner::WarmSlot {
        self.slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(index)
            .or_default()
            .clone()
    }

    /// Slots in the pool.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Slots free right now.
    pub fn available(&self) -> usize {
        self.free_slots().len()
    }

    /// Take the lowest free slot, waiting for one to be returned while all are taken.
    pub fn acquire(&self) -> TestSlot<'_> {
        let mut free = self.free_slots();
        loop {
            if let Some(index) = free.pop_first() {
                return TestSlot { pool: self, index };
            }
            free = self
                .returned
                .wait(free)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    pub(super) fn free_slots(&self) -> MutexGuard<'_, BTreeSet<usize>> {
        // The free set is only ever popped or extended: a panicked holder leaves it whole.
        self.free.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One held slot of a [`TestSlotPool`], returned to it on drop.
#[derive(Debug)]
pub struct TestSlot<'a> {
    pub(super) pool: &'a TestSlotPool,
    pub(super) index: usize,
}

impl TestSlot<'_> {
    /// This slot's index (`0..capacity`).
    pub fn index(&self) -> usize {
        self.index
    }
}

impl Drop for TestSlot<'_> {
    fn drop(&mut self) {
        self.pool.free_slots().insert(self.index);
        self.pool.returned.notify_one();
        self.pool.released.notify();
    }
}

/// Private `CARGO_TARGET_DIR` of Cargo `run_tests` slot `index` of the repo at `repo_root`:
/// `<isolated_cargo_target_dir>/slot-<index>`, outside `repo_root` and persistent across runs,
/// so each slot stays warm (incremental) and no two concurrent Cargo runs ever share one.
pub fn slot_target_dir(repo_root: Option<&std::path::Path>, index: usize) -> std::path::PathBuf {
    sace_sgp::test_runner::isolated_cargo_target_dir(repo_root).join(format!("slot-{index}"))
}

/// Stable `run_tests` workspace of slot `index` of repo `repo_id` (root `repo_root`, issue
/// #93): [`slot_workspace_dir_in`] the slot's target-dir base ([`slot_target_dir`]), outside
/// `repo_root`. Every run holding the slot is delta-synced into this SAME path, so the
/// workspace's absolute paths (and with them Cargo's fingerprints of every path dependency) stay
/// stable and builds stay incremental.
pub fn slot_workspace_dir(
    repo_root: Option<&std::path::Path>,
    repo_id: &str,
    index: usize,
) -> std::path::PathBuf {
    slot_workspace_dir_in(
        &sace_sgp::test_runner::isolated_cargo_target_dir(repo_root),
        repo_id,
        std::process::id(),
        index,
    )
}

/// `<base>/w-<sha256(repo id)[..8]>-p<pid>-s<index>` ([`sace_sgp::scratch_gc::slot_workspace_name`]).
/// A slot index is exclusive only within ONE repo of ONE server process, and `base` is shared by
/// every repo when `SACE_CARGO_TARGET_DIR` is set (or when repos share a root, or have none), so
/// the name carries both a hash of the repo id (one path-safe segment whatever the id holds) and
/// the PID: no two repos or processes ever sync into each other's workspace (a restart costs one
/// cold build per slot). The name is compact (issue #282): every projected file path under it
/// counts against Windows' 260-char `MAX_PATH`.
pub fn slot_workspace_dir_in(
    base: &std::path::Path,
    repo_id: &str,
    pid: u32,
    index: usize,
) -> std::path::PathBuf {
    base.join(sace_sgp::scratch_gc::slot_workspace_name(
        repo_id, pid, index,
    ))
}

/// A checked-out workspace and its runner state. Keep the lease across command execution.
pub(super) struct WarmTestSlot<'a> {
    _lease: TestSlot<'a>,
    pub(super) workspace: std::path::PathBuf,
    pub(super) state: sace_sgp::test_runner::WarmSlot,
    pub(super) cargo_target: Option<std::path::PathBuf>,
}

pub(super) fn warm_test_slot<'a>(
    root: Option<&std::path::Path>,
    repo_id: &str,
    is_cargo: bool,
    lease: TestSlot<'a>,
) -> WarmTestSlot<'a> {
    let index = lease.index();
    let state = lease.pool.warm_state(index);
    let workspace_owner = format!("{repo_id}-pool-{}", lease.pool.workspace_id());
    WarmTestSlot {
        _lease: lease,
        workspace: slot_workspace_dir(root, &workspace_owner, index),
        state,
        cargo_target: is_cargo.then(|| slot_target_dir(root, index)),
    }
}

//! Incremental source analysis consumes the same memory budget and worker slots as compilation.

use super::{AdmissionRejected, BudgetPermit, CompileClass, JobLane, LaneScheduler, LaneState};
use crate::pressure::PressureLevel;
use sace_host::sync_memory::{UNSAMPLED_LIMIT_MB, scope_batch_limit};
use std::sync::Arc;

const MIB: u64 = 1024 * 1024;
const HEALTHY_LIMIT_MB: u64 = 1024;
const PRESSURED_LIMIT_MB: u64 = 128;
const MIN_RESERVATION_MB: u64 = 64;

/// Hosted Git tools that need an admission permit before they can analyze source.
pub(crate) fn git_tool_may_sync_sources(tool: &str) -> bool {
    matches!(
        tool,
        "sync_from_git" | "pull_from_git" | "export_pr" | "slice_pr"
    )
}

#[derive(Clone, Copy)]
pub(super) enum MemoryRequest {
    Fixed(u64),
    SourceSync,
}

impl From<u64> for MemoryRequest {
    fn from(request: u64) -> Self {
        Self::Fixed(request)
    }
}

impl MemoryRequest {
    pub(super) fn weight(self, state: &LaneState, static_mb: u64) -> u64 {
        match self {
            Self::Fixed(request) => request.clamp(1, static_mb),
            Self::SourceSync => {
                let cap_mb = batch_cap_mb(state, static_mb);
                available_mb(state, 0).clamp(MIN_RESERVATION_MB.min(cap_mb), cap_mb)
            }
        }
    }
}

fn batch_cap_mb(state: &LaneState, static_mb: u64) -> u64 {
    let ceiling_mb = match state.level {
        PressureLevel::Red => 0,
        PressureLevel::Yellow => PRESSURED_LIMIT_MB,
        PressureLevel::Green if state.pressure_sampled => HEALTHY_LIMIT_MB,
        PressureLevel::Green => UNSAMPLED_LIMIT_MB,
    };
    // Leave room for compiler and test jobs on small machines as well as on large ones.
    (static_mb / 4)
        .max(MIN_RESERVATION_MB)
        .min(static_mb)
        .min(ceiling_mb)
}

fn available_mb(state: &LaneState, reserved_mb: u64) -> u64 {
    state
        .effective_budget_mb
        .saturating_sub(state.used_mb.saturating_sub(reserved_mb))
}

impl LaneScheduler {
    /// Reserve a worker slot and an automatically sized share of the process-wide memory budget
    /// for source sync. Busy and pressured hosts can admit smaller analyses.
    pub(crate) fn try_admit_source_sync(
        self: &Arc<Self>,
    ) -> Result<BudgetPermit, AdmissionRejected> {
        self.try_admit_heavy(
            JobLane::Compile,
            Some(CompileClass::Express),
            MemoryRequest::SourceSync,
            true,
        )
    }
}

impl BudgetPermit {
    /// Scope the sync planner's batch ceiling to this reservation. A pressure change can shrink
    /// future batches without releasing the reservation while an earlier batch is running.
    pub(crate) fn source_sync_scope(&self) -> impl Drop + use<'_> {
        let scheduler = Arc::clone(&self.scheduler);
        let reserved_mb = self.weight_mb;
        scope_batch_limit(move || {
            let state = scheduler.state();
            available_mb(&state, reserved_mb)
                .min(batch_cap_mb(&state, scheduler.static_budget_mb))
                .min(reserved_mb)
                * MIB
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{MIB, UNSAMPLED_LIMIT_MB, git_tool_may_sync_sources};
    use crate::pressure::{PressureController, PressureLevel, PressureSample};
    use crate::scheduler::{JobLane, LaneScheduler, RejectReason};
    use sace_host::{sync_memory::batch_limit_bytes, worker_count};
    use std::sync::Arc;

    #[test]
    fn hosted_git_export_and_slice_admission_obeys_live_pressure() {
        let scheduler = Arc::new(LaneScheduler::new(4096, 1));
        for tool in ["export_pr", "slice_pr", "sync_from_git", "pull_from_git"] {
            assert!(git_tool_may_sync_sources(tool), "{tool}");
            scheduler.set_pressure(PressureLevel::Red, 0);
            assert_eq!(
                scheduler.try_admit_source_sync().unwrap_err().reason,
                RejectReason::PressureRed,
                "{tool} escaped memory admission"
            );
            scheduler.set_pressure(PressureLevel::Green, 4096);
            let permit = scheduler.try_admit_source_sync().unwrap();
            let _scope = permit.source_sync_scope();
            assert_eq!(batch_limit_bytes(), 1024 * MIB, "{tool}");
        }
        assert!(!git_tool_may_sync_sources("read_symbols"));
        assert!(scheduler.snapshot().is_drained());
    }

    #[test]
    fn sync_uses_shared_budget_and_shrinks_when_live_pressure_rises() {
        let scheduler = Arc::new(LaneScheduler::new(4096, 3));
        let mut pressure = PressureController::new(4096);
        let sample = |available| PressureSample {
            mem_total_mb: 4096,
            mem_available_mb: available,
            mem_psi_hundredths: 0,
            cpu_psi_hundredths: 0,
        };
        pressure.tick_and_apply(None, &scheduler);
        let sync = scheduler.try_admit_source_sync().unwrap();
        assert_eq!(sync.weight_mb(), UNSAMPLED_LIMIT_MB);
        {
            let _scope = sync.source_sync_scope();
            assert_eq!(batch_limit_bytes(), UNSAMPLED_LIMIT_MB * MIB);
            assert_eq!(worker_count(), 1);
        }
        drop(sync);

        pressure.tick_and_apply(Some(&sample(3000)), &scheduler);
        let other = scheduler.try_admit(JobLane::Test, 3970).unwrap();
        let sync = scheduler.try_admit_source_sync().unwrap();
        assert_eq!(sync.weight_mb(), 126);
        let scope = sync.source_sync_scope();
        assert_eq!(batch_limit_bytes(), 126 * MIB);
        assert_eq!(
            scheduler.try_admit_source_sync().unwrap_err().reason,
            RejectReason::BudgetFull
        );
        pressure.tick_and_apply(Some(&sample(1000)), &scheduler);
        assert_eq!(
            batch_limit_bytes(),
            0,
            "other jobs hold the shrunken budget"
        );
        drop(other);
        assert_eq!(batch_limit_bytes(), 126 * MIB);
        pressure.tick_and_apply(Some(&sample(100)), &scheduler);
        assert_eq!(batch_limit_bytes(), 0);
        assert_eq!(
            pressure.tick_and_apply(None, &scheduler),
            PressureLevel::Red
        );
        assert_eq!(
            batch_limit_bytes(),
            0,
            "missing readings do not imply recovery"
        );
        assert_eq!(
            scheduler.try_admit_source_sync().unwrap_err().reason,
            RejectReason::PressureRed
        );
        drop(scope);
        drop(sync);
        assert!(scheduler.snapshot().is_drained());
    }

    #[test]
    fn losing_pressure_readings_lowers_an_active_reservation_ceiling() {
        let scheduler = Arc::new(LaneScheduler::new(8192, 2));
        scheduler.set_pressure(PressureLevel::Green, 8192);
        let sync = scheduler.try_admit_source_sync().unwrap();
        assert_eq!(sync.weight_mb(), 1024);
        let _scope = sync.source_sync_scope();
        assert_eq!(batch_limit_bytes(), 1024 * MIB);
        scheduler.set_pressure_sampled(PressureLevel::Green, 8192, false);
        assert_eq!(batch_limit_bytes(), UNSAMPLED_LIMIT_MB * MIB);
        assert_eq!(scheduler.snapshot().used_mb, 1024);
    }
}

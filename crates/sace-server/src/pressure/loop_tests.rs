use super::{FakePressureSampler, PressureLevel, PressureSample, run_pressure_loop};
use crate::scheduler::LaneScheduler;
use std::sync::Arc;

/// The real async loop: a Red reading closes the heavy lanes within a tick, the stop signal
/// ends the task.
#[tokio::test]
async fn pressure_loop_applies_samples_until_stopped() {
    let scheduler = Arc::new(LaneScheduler::new(8192, 2));
    let red = PressureSample {
        mem_total_mb: 16_000,
        mem_available_mb: 800,
        mem_psi_hundredths: 0,
        cpu_psi_hundredths: 0,
    };
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(run_pressure_loop(
        Arc::clone(&scheduler),
        FakePressureSampler::new(Some(red)),
        stopped,
    ));
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let snap = scheduler.snapshot();
    assert_eq!(snap.level, PressureLevel::Red);
    assert_eq!(snap.effective_budget_mb, 0);
    assert!(scheduler.try_admit_compile().is_err());
    drop(scheduler.admit_fast());
    stop.send_replace(true);
    task.await.unwrap();
}

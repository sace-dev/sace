//! Bounded process shutdown: in-flight work never keeps the server alive past a grace period.
//!
//! Dropping a Tokio runtime waits for its blocking tasks without bound, so one long request kept
//! `SIGTERM` pending until the service manager sent `SIGKILL`. Abandoned store transactions
//! roll back, exactly as on that kill.

use std::future::Future;
use std::time::Duration;
use tokio::task::JoinHandle;

/// How long blocking work may outlast the server loop before the process exits anyway.
pub(super) const RUNTIME_STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// How long background tasks (lease reaper, auto sync) may take to stop.
const BACKGROUND_STOP_TIMEOUT: Duration = Duration::from_secs(10);

/// Run `work`, then stop `runtime`, abandoning blocking tasks still running after `grace`.
pub(super) fn run_then_stop<T>(
    runtime: tokio::runtime::Runtime,
    grace: Duration,
    work: impl Future<Output = T>,
) -> T {
    let out = runtime.block_on(work);
    runtime.shutdown_timeout(grace);
    out
}

/// Wait for the server's background tasks. One waiting behind a long write is abandoned.
pub(super) async fn join_background<const N: usize>(tasks: [JoinHandle<()>; N]) {
    let all = async {
        for task in tasks {
            let _done = task.await;
        }
    };
    if tokio::time::timeout(BACKGROUND_STOP_TIMEOUT, all)
        .await
        .is_err()
    {
        eprintln!("sace-server: stopping with background work still in flight");
    }
}

#[cfg(test)]
mod tests {
    use super::run_then_stop;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn shutdown_does_not_wait_for_a_stuck_blocking_task() {
        let (release, stuck) = mpsc::channel::<()>();
        let (stopped, has_stopped) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("runtime");
            run_then_stop(runtime, Duration::from_millis(200), async {
                let (running, is_running) = tokio::sync::oneshot::channel();
                tokio::task::spawn_blocking(move || {
                    let _ = running.send(());
                    // A request that outlives the server: ends only when the test releases it.
                    let _ = stuck.recv();
                });
                is_running.await.expect("blocking task started");
            });
            let _ = stopped.send(());
        });
        let result = has_stopped.recv_timeout(Duration::from_mins(1));
        drop(release);
        server.join().expect("server thread");
        result.expect("the stop waited for the blocking task");
    }

    #[test]
    fn shutdown_does_not_wait_for_the_heavy_lane() {
        let (release, stuck) = mpsc::channel::<()>();
        let (stopped, has_stopped) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("runtime");
            run_then_stop(runtime, Duration::from_hours(1), async {
                let (running, is_running) = tokio::sync::oneshot::channel();
                crate::heavy_lane::queue(move || {
                    let _ = running.send(());
                    let _ = stuck.recv();
                })
                .expect("heavy lane");
                is_running.await.expect("heavy job started");
            });
            let _ = stopped.send(());
        });
        let result = has_stopped.recv_timeout(Duration::from_mins(1));
        drop(release);
        server.join().expect("server thread");
        result.expect("the stop waited for the heavy lane");
    }
}

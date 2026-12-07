//! One long-lived thread for work that materializes whole-repository snapshots (PR export,
//! Git pull, auto-sync).
//!
//! glibc keeps freed memory in the arena of the thread that allocated it, and pooled blocking
//! threads use different arenas: on whichever is free, such work retains one working set per
//! arena. One thread reuses the same pages, and one job at a time bounds the live peak.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::OnceLock;
use std::sync::mpsc::{Sender, channel};
use tokio::runtime::Handle;
use tokio::sync::oneshot;

type Job = Box<dyn FnOnce() + Send>;

fn lane() -> Option<&'static Sender<Job>> {
    static LANE: OnceLock<Option<Sender<Job>>> = OnceLock::new();
    LANE.get_or_init(|| {
        let (send, receive) = channel::<Job>();
        std::thread::Builder::new()
            .name("sace-heavy".into())
            .spawn(move || receive.into_iter().for_each(|job| job()))
            .ok()
            .map(|_| send)
    })
    .as_ref()
}

/// Queue `job` for the heavy thread, behind the jobs already queued. The receiver yields its
/// value, and closes without one if the job panics. The job runs whether or not the receiver
/// is kept, and no runtime waits for it to stop.
///
/// # Errors
/// The heavy thread could not be started or has stopped.
pub fn queue<T: Send + 'static>(
    job: impl FnOnce() -> T + Send + 'static,
) -> Result<oneshot::Receiver<T>, String> {
    let (done, wait) = oneshot::channel();
    let runtime = Handle::try_current().ok();
    let queued: Job = Box::new(move || {
        let _entered = runtime.as_ref().map(Handle::enter);
        if let Ok(value) = catch_unwind(AssertUnwindSafe(job)) {
            let _ = done.send(value);
        }
    });
    let lane = lane().ok_or("cannot start the heavy-work thread")?;
    lane.send(queued)
        .map_err(|_| "the heavy-work thread stopped")?;
    Ok(wait)
}

/// Run `job` off the async workers: on the heavy thread when `heavy`, else on the blocking
/// pool. A job that panics fails alone; the heavy thread outlives it.
pub(crate) async fn blocking<T: Send + 'static>(
    heavy: bool,
    job: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    if !heavy {
        return tokio::task::spawn_blocking(job)
            .await
            .map_err(|error| error.to_string());
    }
    queue(job)?.await.map_err(|_| "the job panicked".to_owned())
}

#[cfg(test)]
mod tests {
    use super::blocking;
    use std::thread::current;

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn heavy_jobs_share_one_thread_even_while_the_pool_is_busy() {
        let (release, held) = std::sync::mpsc::channel::<()>();
        let first = blocking(true, || current().id()).await.unwrap();
        // Occupy the pooled thread a second request would otherwise have reused.
        let busy = tokio::spawn(blocking(false, move || held.recv()));
        let jobs: Vec<_> = (0..8)
            .map(|_| tokio::spawn(blocking(true, || current().id())))
            .collect();
        for job in jobs {
            assert_eq!(job.await.unwrap().unwrap(), first);
        }
        release.send(()).unwrap();
        busy.await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_panicking_job_fails_alone() {
        let failed: Result<(), String> = blocking(true, || panic!("job failure")).await;
        assert!(failed.is_err());
        assert_eq!(blocking(true, || 7).await, Ok(7));
    }
}

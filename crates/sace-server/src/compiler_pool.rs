//! Bounded pool of warm compiler workers for lock-free parallel Phase 1 + 1 ms Phase 2 CAS.

use axum::response::{IntoResponse, Response};
use http::{StatusCode, header};
use sace_engine::{CommitError, LanguageAdapter, ObjectStore, ParsedSymbol, TxHandle};
use sace_model::{
    ContainerId, Contract, DependencyEdge, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};
use std::collections::BTreeSet;
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, TryAcquireError};

/// Configuration for a per-repo parallel compiler worker pool.
#[derive(Debug, Clone)]
pub struct CompilerPoolConfig {
    /// Warm `LanguageAdapter` worker slots (clamped to `>= 1`): at most this many compiler jobs
    /// (Phase 1 validations, analyses, projections) run at once per repo.
    pub max_workers: usize,
    /// Requests allowed to WAIT for a busy worker; one more fails fast with
    /// [`CompilerPoolError::Overloaded`] (HTTP `429 Too Many Requests`).
    pub max_queue_depth: usize,
    /// `Retry-After` hint (seconds) carried by [`CompilerPoolError::Overloaded`].
    pub retry_after_secs: u64,
}

impl Default for CompilerPoolConfig {
    fn default() -> Self {
        Self {
            max_workers: 4,
            max_queue_depth: 256,
            retry_after_secs: 1,
        }
    }
}

/// Bounded pool of `N` warm [`LanguageAdapter`] worker slots for lock-free parallel Phase 1.
///
/// A [`tokio::sync::Semaphore`] bounds concurrent compiler jobs to `max_workers`; a queue
/// counter bounds waiters to `max_queue_depth` (beyond it: [`CompilerPoolError::Overloaded`]).
/// Every job runs on `tokio::task::spawn_blocking`, so async HTTP handlers never block a Tokio
/// worker thread on `tsgo` / `rustc` / Python.
#[derive(Clone)]
pub struct CompilerPool {
    shared: Arc<PoolShared>,
    repo: Option<Arc<str>>,
}

impl CompilerPool {
    /// Build a pool whose slot `i` runs on `make_worker(i)` (e.g. one warm adapter process per
    /// slot). `config.max_workers` is clamped to at least 1.
    pub fn new(
        mut config: CompilerPoolConfig,
        make_worker: impl FnMut(usize) -> Arc<dyn LanguageAdapter>,
    ) -> Self {
        config.max_workers = config.max_workers.max(1);
        let n = config.max_workers;
        let workers: Vec<Arc<dyn LanguageAdapter>> = (0..n).map(make_worker).collect();
        Self {
            shared: Arc::new(PoolShared {
                config,
                workers,
                free_slots: Mutex::new((0..n).rev().collect()),
                permits: Arc::new(Semaphore::new(n)),
                queued: AtomicUsize::new(0),
                outside_workers: ValidationActivity::default(),
            }),
            repo: None,
        }
    }

    pub(crate) fn with_repo(mut self, repo: &str) -> Self {
        self.repo = Some(Arc::from(repo));
        self
    }

    fn log_wait(&self, resource: &'static str, started: Instant) {
        if let Some(repo) = &self.repo {
            crate::request_log::log_wait(repo, resource, started);
        }
    }

    /// Pool whose every slot shares one (thread-safe) adapter.
    pub fn with_shared_adapter(
        config: CompilerPoolConfig,
        adapter: &Arc<dyn LanguageAdapter>,
    ) -> Self {
        Self::new(config, |_| Arc::clone(adapter))
    }

    pub fn max_workers(&self) -> usize {
        self.shared.config.max_workers
    }

    pub fn max_queue_depth(&self) -> usize {
        self.shared.config.max_queue_depth
    }

    /// Requests currently waiting for a worker.
    pub fn queued(&self) -> usize {
        self.shared.queued.load(Ordering::Acquire)
    }

    /// Worker slots not leased right now.
    pub fn idle_workers(&self) -> usize {
        self.shared.permits.available_permits()
    }

    /// Leased pool workers plus validation running on this repo's dedicated adapters.
    pub fn active_workers(&self) -> usize {
        self.max_workers()
            .saturating_sub(self.idle_workers())
            .saturating_add(self.shared.outside_workers.0.load(Ordering::Relaxed))
    }

    pub(crate) fn validation_activity(&self) -> ValidationActivity {
        self.shared.outside_workers.clone()
    }

    /// Run `job` on one leased worker adapter ON THE CALLING THREAD, for a caller already on a
    /// blocking thread (the SGP backend runs inside `spawn_blocking`): the lease is taken with
    /// `runtime.block_on` under the same backpressure as a commit's Phase 1 (at most
    /// `max_workers` jobs at once; beyond `max_queue_depth` waiters the call fails fast with
    /// [`CompilerPoolError::Overloaded`]) and released when `job` returns. The caller must hold
    /// no repo lock: a job may wait for a worker and then run a slow compiler call.
    ///
    /// Must NOT be called from an async task (`block_on` would panic).
    pub fn with_worker_blocking<T>(
        &self,
        runtime: &tokio::runtime::Handle,
        job: impl FnOnce(&dyn LanguageAdapter) -> T,
    ) -> Result<T, CompilerPoolError> {
        let mut lease = runtime.block_on(self.acquire())?;
        lease.run_inline(job)
    }

    /// `preview_tx` (dry-run commit report of an open tx copy `tx`) on one pooled worker over
    /// `store` (the repo's pooled read-only connections): see [`Self::with_worker_blocking`].
    pub fn run_preview_blocking(
        &self,
        runtime: &tokio::runtime::Handle,
        store: &dyn ObjectStore,
        tx: &TxHandle,
        repo_root: Option<&std::path::Path>,
        caller: &sace_model::policy::CallerPolicyScope,
    ) -> Result<serde_json::Value, CompilerPoolError> {
        self.with_worker_blocking(runtime, |adapter| {
            sace_sgp::tx_preview::preview_tx_with_context(store, adapter, tx, repo_root, caller)
        })
    }

    /// Shut the pool down: pending and future `acquire` calls fail with `Closed`.
    pub fn close(&self) {
        self.shared.permits.close();
    }

    /// Lease a warm worker slot, waiting while all are busy, unless `max_queue_depth` requests
    /// already wait (then fail fast with [`CompilerPoolError::Overloaded`]).
    pub async fn acquire(&self) -> Result<WorkerLease, CompilerPoolError> {
        let shared = &self.shared;
        let permit = match Arc::clone(&shared.permits).try_acquire_owned() {
            Ok(permit) => permit,
            Err(TryAcquireError::Closed) => return Err(CompilerPoolError::Closed),
            Err(TryAcquireError::NoPermits) => {
                let Some(_ticket) =
                    QueueTicket::enter(&shared.queued, shared.config.max_queue_depth)
                else {
                    return Err(CompilerPoolError::Overloaded {
                        retry_after_secs: shared.config.retry_after_secs,
                    });
                };
                let started = crate::request_log::now();
                let permit = Arc::clone(&shared.permits).acquire_owned().await;
                self.log_wait("compiler_worker", started);
                permit.map_err(|_| CompilerPoolError::Closed)?
            }
        };
        let index = shared
            .free_slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop()
            .ok_or_else(|| CompilerPoolError::WorkerFailed("no free worker slot".into()))?;
        let Some(adapter) = shared.workers.get(index).cloned() else {
            return Err(CompilerPoolError::WorkerFailed(format!(
                "worker slot {index} out of range"
            )));
        };
        Ok(WorkerLease {
            slot: Some(WorkerSlot {
                shared: Arc::clone(shared),
                index,
                adapter,
                _permit: permit,
            }),
        })
    }
}

/// Errors of the compiler pool and the two-phase commit orchestrator.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CompilerPoolError {
    /// Every worker is busy and `max_queue_depth` requests are already waiting.
    #[error("compiler pool overloaded: retry after {retry_after_secs}s")]
    Overloaded { retry_after_secs: u64 },
    /// The pool was shut down ([`CompilerPool::close`]).
    #[error("compiler pool is shut down")]
    Closed,
    /// A compiler job panicked or its worker slot was lost.
    #[error("compiler worker failed: {0}")]
    WorkerFailed(String),
    /// The repository store mutex was poisoned by a panicking holder.
    #[error("repository store lock poisoned")]
    StorePoisoned,
    /// Storage failure while reading `HEAD` / snapshots or landing a commit.
    #[error(transparent)]
    Commit(#[from] CommitError),
}

impl CompilerPoolError {
    /// HTTP status for this error (`Overloaded` -> `429 Too Many Requests`).
    pub fn status_code(&self) -> StatusCode {
        match self {
            Self::Overloaded { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::Closed => StatusCode::SERVICE_UNAVAILABLE,
            Self::WorkerFailed(_) | Self::StorePoisoned | Self::Commit(CommitError::Store(_)) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
            Self::Commit(CommitError::ValidationFailed(_)) => StatusCode::UNPROCESSABLE_ENTITY,
            Self::Commit(
                CommitError::WriteConflict(_)
                | CommitError::ContainerConflict(_)
                | CommitError::ScopeCollision { .. }
                | CommitError::RetriesExhausted { .. },
            ) => StatusCode::CONFLICT,
            Self::Commit(CommitError::TxNotFound(_)) => StatusCode::NOT_FOUND,
            Self::Commit(_) => StatusCode::BAD_REQUEST,
        }
    }
}

impl IntoResponse for CompilerPoolError {
    fn into_response(self) -> Response {
        let status = self.status_code();
        let body = axum::Json(serde_json::json!({ "ok": false, "error": self.to_string() }));
        match self {
            Self::Overloaded { retry_after_secs } => (
                status,
                [(header::RETRY_AFTER, retry_after_secs.to_string())],
                body,
            )
                .into_response(),
            _ => (status, body).into_response(),
        }
    }
}

/// State shared by a [`CompilerPool`] and every outstanding [`WorkerLease`].
struct PoolShared {
    config: CompilerPoolConfig,
    workers: Vec<Arc<dyn LanguageAdapter>>,
    free_slots: Mutex<Vec<usize>>,
    permits: Arc<Semaphore>,
    queued: AtomicUsize,
    outside_workers: ValidationActivity,
}

#[derive(Clone, Default)]
pub(crate) struct ValidationActivity(Arc<AtomicUsize>);

impl ValidationActivity {
    pub(crate) fn enter(&self) -> ValidationGuard<'_> {
        self.0.fetch_add(1, Ordering::Relaxed);
        ValidationGuard(&self.0)
    }
}

pub(crate) struct ValidationGuard<'a>(&'a AtomicUsize);

impl Drop for ValidationGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl fmt::Debug for CompilerPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CompilerPool")
            .field("config", &self.shared.config)
            .field("idle_workers", &self.idle_workers())
            .field("queued", &self.queued())
            .finish_non_exhaustive()
    }
}

/// RAII count of one request waiting for a worker (released on drop, including cancellation).
struct QueueTicket<'a>(&'a AtomicUsize);

impl<'a> QueueTicket<'a> {
    fn enter(queued: &'a AtomicUsize, max_queue_depth: usize) -> Option<Self> {
        queued
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |q| {
                (q < max_queue_depth).then_some(q + 1)
            })
            .ok()
            .map(|_| Self(queued))
    }
}

impl Drop for QueueTicket<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// One leased worker slot; returns itself to the free list on drop, BEFORE its permit is
/// released (field drop order), so a permit holder always finds a free slot.
struct WorkerSlot {
    shared: Arc<PoolShared>,
    index: usize,
    adapter: Arc<dyn LanguageAdapter>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for WorkerSlot {
    fn drop(&mut self) {
        self.shared
            .free_slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(self.index);
    }
}

/// Exclusive lease of one warm compiler worker (see [`CompilerPool::acquire`]).
///
/// While a job runs, the slot travels INTO the blocking task: if the awaiting future is
/// cancelled, the slot is only freed once the job really finishes, so the pool never runs more
/// than `max_workers` compiler jobs at once.
pub struct WorkerLease {
    slot: Option<WorkerSlot>,
}

impl fmt::Debug for WorkerLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerLease")
            .field("slot", &self.slot())
            .finish()
    }
}

impl WorkerLease {
    /// Index of the leased worker slot (`None` after a cancelled job took it).
    pub fn slot(&self) -> Option<usize> {
        self.slot.as_ref().map(|s| s.index)
    }

    /// Run `job` on this worker's adapter via `tokio::task::spawn_blocking`.
    pub async fn run<T, F>(&mut self, job: F) -> Result<T, CompilerPoolError>
    where
        F: FnOnce(&dyn LanguageAdapter) -> T + Send + 'static,
        T: Send + 'static,
    {
        let slot = self.slot.take().ok_or_else(|| {
            CompilerPoolError::WorkerFailed("worker lease lost its slot to a cancelled job".into())
        })?;
        let (slot, out) = tokio::task::spawn_blocking(move || {
            let out = job(slot.adapter.as_ref());
            (slot, out)
        })
        .await
        .map_err(|e| CompilerPoolError::WorkerFailed(e.to_string()))?;
        self.slot = Some(slot);
        Ok(out)
    }

    /// Run `job` on this worker's adapter ON THE CALLING THREAD. Only for callers that already
    /// sit on a blocking thread (e.g. inside `spawn_blocking`): it never consumes a second
    /// blocking-pool thread, so 1,000+ concurrent commits cannot starve the pool on nested
    /// `spawn_blocking` jobs.
    pub fn run_inline<T>(
        &mut self,
        job: impl FnOnce(&dyn LanguageAdapter) -> T,
    ) -> Result<T, CompilerPoolError> {
        let slot = self.slot.as_ref().ok_or_else(|| {
            CompilerPoolError::WorkerFailed("worker lease lost its slot to a cancelled job".into())
        })?;
        Ok(job(slot.adapter.as_ref()))
    }

    /// [`Self::run`] (`inline = false`) or [`Self::run_inline`] (`inline = true`).
    async fn run_mode<T, F>(&mut self, inline: bool, job: F) -> Result<T, CompilerPoolError>
    where
        F: FnOnce(&dyn LanguageAdapter) -> T + Send + 'static,
        T: Send + 'static,
    {
        if inline {
            self.run_inline(job)
        } else {
            self.run(job).await
        }
    }

    /// [`LanguageAdapter::analyze_symbol`] off the async runtime.
    pub async fn analyze_symbol(
        &mut self,
        overlay: Arc<Snapshot>,
        symbol: SymbolVersion,
    ) -> Result<Result<(BTreeSet<DependencyEdge>, Contract), String>, CompilerPoolError> {
        self.run(move |a| a.analyze_symbol(&overlay, &symbol)).await
    }

    /// [`LanguageAdapter::parse_symbol_in_language`] off the async runtime.
    pub async fn parse_symbol_in_language(
        &mut self,
        language: String,
        body: String,
    ) -> Result<Result<ParsedSymbol, String>, CompilerPoolError> {
        self.run(move |a| a.parse_symbol_in_language(&language, &body))
            .await
    }

    /// [`LanguageAdapter::validate_scoped`] off the async runtime.
    pub async fn validate_scoped(
        &mut self,
        overlay: Arc<Snapshot>,
        to_check: BTreeSet<SymbolId>,
    ) -> Result<Result<(), Vec<Diagnostic>>, CompilerPoolError> {
        self.run(move |a| a.validate_scoped(&overlay, &to_check))
            .await
    }

    /// [`LanguageAdapter::project_container`] off the async runtime.
    pub async fn project_container(
        &mut self,
        snapshot: Arc<Snapshot>,
        container_id: ContainerId,
    ) -> Result<Result<ProjectedContainer, String>, CompilerPoolError> {
        self.run(move |a| a.project_container(&snapshot, &container_id))
            .await
    }

    /// [`LanguageAdapter::rename_symbol_body`] off the async runtime.
    pub async fn rename_symbol_body(
        &mut self,
        language: String,
        body: String,
        old_name: String,
        new_name: String,
        is_definition: bool,
    ) -> Result<Result<(String, usize), String>, CompilerPoolError> {
        self.run(move |a| {
            a.rename_symbol_body(&language, &body, &old_name, &new_name, is_definition)
        })
        .await
    }
}

mod committer;

#[cfg(test)]
mod tests;

pub(crate) use committer::is_sqlite_busy;
pub use committer::{
    CommitOutcome, CommitPreconditions, Phase2Path, PreconditionFailed, RepoCommitter, SharedStore,
};

//! Deterministic scoped-thread parallel helpers (std-only, `unsafe`-free).
//!
//! Output order always matches input order 1-to-1 regardless of worker scheduling, so callers
//! building canonical `BTreeMap` snapshots produce bit-identical hashes across thread counts.

use std::num::NonZeroUsize;
use std::thread;

/// Minimum item count before spawning worker threads. Below this threshold the overhead of thread
/// creation exceeds any parallel win.
const DEFAULT_MIN_PARALLEL_ITEMS: usize = 8;

/// Worker count for CPU-bound import/extraction tasks.
///
/// Source syncs use one parser worker per admitted batch. Other imports respect
/// `SACE_IMPORT_JOBS` when it is a positive integer, then use available parallelism.
#[must_use]
pub fn worker_count() -> usize {
    if crate::sync_memory::is_scoped() {
        return 1;
    }
    preferred_worker_count()
}

fn preferred_worker_count() -> usize {
    if let Ok(raw) = std::env::var("SACE_IMPORT_JOBS")
        && let Ok(parsed) = raw.trim().parse::<usize>()
        && parsed >= 1
    {
        return parsed;
    }
    thread::available_parallelism().map_or(1, NonZeroUsize::get)
}

/// Apply `f` to every element of `items` in parallel, returning results in exact input order.
///
/// Falls back to sequential execution when `items.len() < 8` or `worker_count() <= 1`.
///
/// # Errors
/// Returns an error string if a worker thread cannot be spawned or panics.
pub fn parallel_map<T, R, F>(items: &[T], f: F) -> Result<Vec<R>, String>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    parallel_try_map_impl(items, None, |item| Ok::<R, String>(f(item)))
}

/// Apply `f` to every element of `items` in parallel using worker threads configured with
/// `stack_size` bytes of stack, returning results in exact input order.
///
/// Use this for recursive parsers (such as `syn` in Rust) that need a larger stack than the OS
/// default. Falls back to sequential execution when `items.len() < 8` or `worker_count() <= 1`.
///
/// # Errors
/// Returns an error string if a worker thread cannot be spawned or panics.
pub fn parallel_map_with_stack<T, R, F>(
    items: &[T],
    stack_size: usize,
    f: F,
) -> Result<Vec<R>, String>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    parallel_try_map_impl(items, Some(stack_size), |item| Ok::<R, String>(f(item)))
}

/// Apply fallible `f` to every element of `items` in parallel, returning results in exact input
/// order or the first error in input order.
///
/// Falls back to sequential execution when `items.len() < 8` or `worker_count() <= 1`.
///
/// # Errors
/// Returns the first error produced by `f` (in deterministic input order), or an error if a
/// worker thread cannot be spawned or panics.
pub fn parallel_try_map<T, R, E, F>(items: &[T], f: F) -> Result<Vec<R>, E>
where
    T: Sync,
    R: Send,
    E: Send + From<String>,
    F: Fn(&T) -> Result<R, E> + Sync,
{
    parallel_try_map_impl(items, None, f)
}

/// Apply `f` over an admitted batch with a caller-supplied worker ceiling. The caller accounts
/// for the complete batch and recalculates its limit as memory pressure changes.
pub fn parallel_try_map_with_limit<T, R, E, F>(
    items: &[T],
    worker_limit: usize,
    f: F,
) -> Result<Vec<R>, E>
where
    T: Sync,
    R: Send,
    E: Send + From<String>,
    F: Fn(&T) -> Result<R, E> + Sync,
{
    let workers = preferred_worker_count().min(worker_limit).min(items.len());
    if items.len() < DEFAULT_MIN_PARALLEL_ITEMS || workers <= 1 {
        return items.iter().map(f).collect();
    }
    parallel_try_map_with_workers(items, workers, None, f)
}

/// Apply fallible `f` to every element of `items` in parallel using worker threads configured
/// with `stack_size` bytes of stack, returning results in exact input order or the first error in
/// input order.
///
/// # Errors
/// Returns the first error produced by `f` (in deterministic input order), or an error if a
/// worker thread cannot be spawned or panics.
pub fn parallel_try_map_with_stack<T, R, E, F>(
    items: &[T],
    stack_size: usize,
    f: F,
) -> Result<Vec<R>, E>
where
    T: Sync,
    R: Send,
    E: Send + From<String>,
    F: Fn(&T) -> Result<R, E> + Sync,
{
    parallel_try_map_impl(items, Some(stack_size), f)
}

fn parallel_try_map_impl<T, R, E, F>(
    items: &[T],
    stack_size: Option<usize>,
    f: F,
) -> Result<Vec<R>, E>
where
    T: Sync,
    R: Send,
    E: Send + From<String>,
    F: Fn(&T) -> Result<R, E> + Sync,
{
    let workers = worker_count().min(items.len());
    if items.len() < DEFAULT_MIN_PARALLEL_ITEMS || workers <= 1 {
        return items.iter().map(f).collect();
    }
    parallel_try_map_with_workers(items, workers, stack_size, f)
}

fn parallel_try_map_with_workers<T, R, E, F>(
    items: &[T],
    workers: usize,
    stack_size: Option<usize>,
    f: F,
) -> Result<Vec<R>, E>
where
    T: Sync,
    R: Send,
    E: Send + From<String>,
    F: Fn(&T) -> Result<R, E> + Sync,
{
    let chunk_size = items.len().div_ceil(workers);
    let mut chunk_results: Vec<Result<Vec<R>, E>> = Vec::with_capacity(workers);
    let mut spawn_err: Option<E> = None;

    thread::scope(|scope| {
        let mut handles = Vec::with_capacity(workers);
        let f_ref = &f;
        for chunk in items.chunks(chunk_size) {
            let mut builder = thread::Builder::new();
            if let Some(bytes) = stack_size {
                builder = builder.stack_size(bytes);
            }
            match builder.spawn_scoped(scope, move || {
                chunk.iter().map(f_ref).collect::<Result<Vec<R>, E>>()
            }) {
                Ok(handle) => handles.push(handle),
                Err(err) => {
                    spawn_err = Some(E::from(format!("failed to spawn worker thread: {err}")));
                    break;
                }
            }
        }
        // Always join every spawned handle before exiting `thread::scope` so a panic in any
        // second worker is converted to `Err` instead of triggering `resume_unwind`.
        for handle in handles {
            let res = match handle.join() {
                Ok(res) => res,
                Err(_) => Err(E::from("parallel worker thread panicked".to_string())),
            };
            chunk_results.push(res);
        }
    });

    let mut out = Vec::with_capacity(items.len());
    for chunk in chunk_results {
        out.extend(chunk?);
    }
    if let Some(err) = spawn_err {
        return Err(err);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{parallel_map, parallel_try_map, parallel_try_map_with_workers};

    #[test]
    fn parallel_map_preserves_exact_order() {
        let input: Vec<usize> = (0..128).collect();
        let out = parallel_map(&input, |n| n * n + 1).expect("parallel_map succeeds");
        let expected: Vec<usize> = input.iter().map(|n| n * n + 1).collect();
        assert_eq!(out, expected);
    }

    #[test]
    fn parallel_try_map_returns_first_error_deterministically() {
        let input: Vec<usize> = (0..64).collect();
        let err = parallel_try_map(&input, |n| {
            if *n == 17 || *n == 49 {
                Err(format!("boom at {n}"))
            } else {
                Ok(*n)
            }
        })
        .expect_err("expected error");
        assert_eq!(err, "boom at 17");
    }

    #[test]
    fn parallel_map_catches_multiple_panicking_workers_without_unwinding() {
        let input: Vec<usize> = (0..32).collect();
        let err: String =
            parallel_try_map_with_workers(&input, 4, None, |n| -> Result<usize, String> {
                panic!("hostile input {n}");
            })
            .expect_err("all panicking workers must return Err, never unwind caller");
        assert_eq!(err, "parallel worker thread panicked");
    }
}

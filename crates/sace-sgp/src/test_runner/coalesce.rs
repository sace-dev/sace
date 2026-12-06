//! Single-flight in-process coalescing for concurrent identical cacheable `run_tests` (#361).
//!
//! When multiple parallel swarm agents execute the exact same cacheable test key concurrently
//! on an L1 cache miss, only ONE [`InFlightLeader`] spawns the test subprocess while every
//! concurrent [`InFlightFollower`] waits on a condition variable.
//!
//! Soundness & liveness invariants:
//! - Only passing, non-timed-out runs (`exit_code == 0`, validated via
//!   [`sace_engine::check_cacheable_test_result`]) publish [`CoalescedOutcome::Hit`].
//! - Failed, timed-out, errored, or panicked/dropped leaders ALWAYS release the flight and
//!   wake all waiters with [`CoalescedOutcome::Fallback`] via RAII [`Drop`] (zero deadlock).
//! - Uncacheable runs (`no_cache`, dirty checkouts, `suite_cacheable = false`) MUST bypass
//!   coalescing via [`InFlightTestCoalescer::acquire_if_eligible`].

#[cfg(test)]
mod tests;

use sace_engine::{CachedTestResult, check_cacheable_test_result};
use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, PoisonError};

/// Outcome delivered to waiting [`InFlightFollower`]s when a leader finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoalescedOutcome {
    /// Leader passed (`exit_code == 0`) and produced a verified cacheable result.
    Hit(CachedTestResult),
    /// Leader failed, timed out, errored, or dropped/panicked early; followers must not
    /// assume a pass and should execute independently without caching any failure.
    Fallback,
}

/// Cumulative telemetry counters and live in-flight gauge for [`InFlightTestCoalescer`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CoalesceStats {
    pub leaders: u64,
    pub coalesced_hits: u64,
    pub fallbacks: u64,
    pub in_flight: usize,
}

/// Role assigned by [`InFlightTestCoalescer::acquire`].
#[derive(Debug)]
pub enum CoalesceRole {
    /// Caller owns execution for this key and MUST complete or drop the guard.
    Leader(InFlightLeader),
    /// Another caller is already running this key; call [`InFlightFollower::wait`].
    Follower(InFlightFollower),
}

#[derive(Debug)]
struct FlightState {
    mu: Mutex<Option<CoalescedOutcome>>,
    cv: Condvar,
}

#[derive(Debug, Default)]
struct CoalesceInner {
    flights: BTreeMap<String, Arc<FlightState>>,
    leaders: u64,
    coalesced_hits: u64,
    fallbacks: u64,
}

/// Thread-safe single-flight coalescer keyed by content-addressed test cache key.
#[derive(Debug, Clone, Default)]
pub struct InFlightTestCoalescer {
    inner: Arc<Mutex<CoalesceInner>>,
}

impl InFlightTestCoalescer {
    /// Create a new empty coalescer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Non-blocking single-flight election for `cache_key`.
    #[must_use]
    pub fn acquire(&self, cache_key: &str) -> CoalesceRole {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(state) = guard.flights.get(cache_key).cloned() {
            return CoalesceRole::Follower(InFlightFollower {
                inner: Arc::clone(&self.inner),
                state,
            });
        }
        let state = Arc::new(FlightState {
            mu: Mutex::new(None),
            cv: Condvar::new(),
        });
        guard
            .flights
            .insert(cache_key.to_string(), Arc::clone(&state));
        guard.leaders = guard.leaders.saturating_add(1);
        CoalesceRole::Leader(InFlightLeader {
            key: cache_key.to_string(),
            inner: Arc::clone(&self.inner),
            state,
            finished: false,
        })
    }

    /// Gate coalescing behind cache eligibility (`!no_cache && checkout_clean && suite_cacheable`).
    ///
    /// Returns `None` when ineligible or `cache_key` is absent/empty so callers bypass
    /// single-flight coalescing completely.
    #[must_use]
    pub fn acquire_if_eligible(
        &self,
        cache_eligible: bool,
        cache_key: Option<&str>,
    ) -> Option<CoalesceRole> {
        if !cache_eligible {
            return None;
        }
        let key = cache_key.filter(|k| !k.is_empty())?;
        Some(self.acquire(key))
    }

    /// Snapshot current coalescing telemetry and in-flight count.
    #[must_use]
    pub fn stats(&self) -> CoalesceStats {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        CoalesceStats {
            leaders: guard.leaders,
            coalesced_hits: guard.coalesced_hits,
            fallbacks: guard.fallbacks,
            in_flight: guard.flights.len(),
        }
    }

    /// Number of currently active leader flights.
    #[must_use]
    pub fn in_flight_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .flights
            .len()
    }
}

/// RAII guard held by the single leader executing a test key.
///
/// Dropping without calling [`Self::complete_pass`] wakes all waiting followers with
/// [`CoalescedOutcome::Fallback`] and removes the flight entry.
#[derive(Debug)]
pub struct InFlightLeader {
    key: String,
    inner: Arc<Mutex<CoalesceInner>>,
    state: Arc<FlightState>,
    finished: bool,
}

impl InFlightLeader {
    /// The content-addressed cache key owned by this leader.
    #[must_use]
    pub fn cache_key(&self) -> &str {
        &self.key
    }

    /// Publish a passing result to all waiting followers.
    ///
    /// Rejects non-cacheable results (`exit_code != 0`) by falling back instead of publishing
    /// a hit.
    pub fn complete_pass(mut self, result: CachedTestResult) {
        self.finished = true;
        let outcome = if check_cacheable_test_result(&result).is_ok() {
            CoalescedOutcome::Hit(result)
        } else {
            CoalescedOutcome::Fallback
        };
        finish_flight(&self.inner, &self.key, &self.state, outcome);
    }

    /// Finish without caching (test failed, timed out, or errored) and wake followers to fall back.
    pub fn complete_non_cacheable(mut self) {
        self.finished = true;
        finish_flight(
            &self.inner,
            &self.key,
            &self.state,
            CoalescedOutcome::Fallback,
        );
    }
}

impl Drop for InFlightLeader {
    fn drop(&mut self) {
        if !self.finished {
            self.finished = true;
            finish_flight(
                &self.inner,
                &self.key,
                &self.state,
                CoalescedOutcome::Fallback,
            );
        }
    }
}

/// Waiter handle returned to concurrent callers joining an active [`InFlightLeader`].
#[derive(Debug)]
pub struct InFlightFollower {
    inner: Arc<Mutex<CoalesceInner>>,
    state: Arc<FlightState>,
}

impl InFlightFollower {
    /// Block until the active leader completes or drops, returning its [`CoalescedOutcome`].
    #[must_use]
    pub fn wait(self) -> CoalescedOutcome {
        let raw = {
            let mut guard = self.state.mu.lock().unwrap_or_else(PoisonError::into_inner);
            while guard.is_none() {
                guard = self
                    .state
                    .cv
                    .wait(guard)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            guard.clone().unwrap_or(CoalescedOutcome::Fallback)
        };
        let outcome = match raw {
            CoalescedOutcome::Hit(entry) if check_cacheable_test_result(&entry).is_ok() => {
                CoalescedOutcome::Hit(entry)
            }
            _ => CoalescedOutcome::Fallback,
        };
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        match outcome {
            CoalescedOutcome::Hit(_) => {
                inner.coalesced_hits = inner.coalesced_hits.saturating_add(1);
            }
            CoalescedOutcome::Fallback => inner.fallbacks = inner.fallbacks.saturating_add(1),
        }
        outcome
    }
}

fn finish_flight(
    inner: &Mutex<CoalesceInner>,
    key: &str,
    state: &Arc<FlightState>,
    outcome: CoalescedOutcome,
) {
    {
        let mut flights = inner.lock().unwrap_or_else(PoisonError::into_inner);
        if flights
            .flights
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, state))
        {
            flights.flights.remove(key);
        }
    }
    let mut guard = state.mu.lock().unwrap_or_else(PoisonError::into_inner);
    *guard = Some(outcome);
    state.cv.notify_all();
}

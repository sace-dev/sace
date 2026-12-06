use super::{CoalesceRole, CoalescedOutcome, InFlightTestCoalescer};
use sace_engine::CachedTestResult;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

fn passing_entry(stdout: &str, duration_ms: u64) -> CachedTestResult {
    CachedTestResult {
        exit_code: 0,
        stdout_tail: stdout.to_string(),
        stderr_tail: String::new(),
        duration_ms,
        created_at: 100,
        last_used_at: 100,
    }
}

#[test]
fn leader_success_coalesces_concurrent_followers() {
    let coalescer = InFlightTestCoalescer::new();
    let workers = 8usize;
    let entered = Arc::new(Barrier::new(workers));
    let exec_count = Arc::new(AtomicUsize::new(0));
    let mut handles = Vec::new();

    for _ in 0..workers {
        let c = coalescer.clone();
        let b = Arc::clone(&entered);
        let exec = Arc::clone(&exec_count);
        handles.push(thread::spawn(move || {
            let role = c.acquire("key_same");
            b.wait();
            match role {
                CoalesceRole::Leader(leader) => {
                    assert_eq!(leader.cache_key(), "key_same");
                    exec.fetch_add(1, Ordering::SeqCst);
                    let entry = passing_entry("ok 42 tests", 125);
                    leader.complete_pass(entry.clone());
                    CoalescedOutcome::Hit(entry)
                }
                CoalesceRole::Follower(follower) => follower.wait(),
            }
        }));
    }

    for h in handles {
        let outcome = h.join().unwrap();
        assert_eq!(
            outcome,
            CoalescedOutcome::Hit(passing_entry("ok 42 tests", 125))
        );
    }
    assert_eq!(exec_count.load(Ordering::SeqCst), 1);
    let stats = coalescer.stats();
    assert_eq!(stats.leaders, 1);
    assert_eq!(stats.coalesced_hits, (workers - 1) as u64);
    assert_eq!(stats.fallbacks, 0);
    assert_eq!(stats.in_flight, 0);
}

#[test]
fn leader_failure_wakes_followers_with_fallback_without_caching() {
    let coalescer = InFlightTestCoalescer::new();
    let leader = match coalescer.acquire("key_fail") {
        CoalesceRole::Leader(l) => l,
        CoalesceRole::Follower(_) => panic!("first caller must be leader"),
    };
    let f1 = match coalescer.acquire("key_fail") {
        CoalesceRole::Follower(f) => f,
        CoalesceRole::Leader(_) => panic!("second caller must be follower"),
    };
    let f2 = match coalescer.acquire("key_fail") {
        CoalesceRole::Follower(f) => f,
        CoalesceRole::Leader(_) => panic!("third caller must be follower"),
    };
    assert_eq!(coalescer.in_flight_count(), 1);

    let h1 = thread::spawn(move || f1.wait());
    let h2 = thread::spawn(move || f2.wait());
    leader.complete_non_cacheable();

    assert_eq!(h1.join().unwrap(), CoalescedOutcome::Fallback);
    assert_eq!(h2.join().unwrap(), CoalescedOutcome::Fallback);
    assert_eq!(coalescer.in_flight_count(), 0);
    assert_eq!(coalescer.stats().coalesced_hits, 0);
    assert_eq!(coalescer.stats().fallbacks, 2);
}

#[test]
fn leader_poisoned_nonzero_exit_code_rejected_as_fallback() {
    let coalescer = InFlightTestCoalescer::new();
    let leader = match coalescer.acquire("key_poison") {
        CoalesceRole::Leader(l) => l,
        CoalesceRole::Follower(_) => panic!("expected leader"),
    };
    let follower = match coalescer.acquire("key_poison") {
        CoalesceRole::Follower(f) => f,
        CoalesceRole::Leader(_) => panic!("expected follower"),
    };
    let handle = thread::spawn(move || follower.wait());
    let mut bad = passing_entry("failed", 10);
    bad.exit_code = 1;
    leader.complete_pass(bad);

    assert_eq!(handle.join().unwrap(), CoalescedOutcome::Fallback);
    assert_eq!(coalescer.stats().coalesced_hits, 0);
    assert_eq!(coalescer.stats().fallbacks, 1);
    assert_eq!(coalescer.in_flight_count(), 0);
}

#[test]
fn leader_panic_and_early_drop_guard_always_wakes_waiters() {
    let coalescer = InFlightTestCoalescer::new();
    let leader = match coalescer.acquire("key_panic") {
        CoalesceRole::Leader(l) => l,
        CoalesceRole::Follower(_) => panic!("expected leader"),
    };
    let follower = match coalescer.acquire("key_panic") {
        CoalesceRole::Follower(f) => f,
        CoalesceRole::Leader(_) => panic!("expected follower"),
    };
    let wait_handle = thread::spawn(move || follower.wait());
    let panic_handle = thread::spawn(move || {
        let _guard = leader;
        panic!("simulated leader panic");
    });
    assert!(panic_handle.join().is_err());
    assert_eq!(wait_handle.join().unwrap(), CoalescedOutcome::Fallback);
    assert_eq!(coalescer.in_flight_count(), 0);

    // After panic cleanup, a fresh leader can be elected for the same key.
    assert!(matches!(
        coalescer.acquire("key_panic"),
        CoalesceRole::Leader(_)
    ));
    assert_eq!(coalescer.in_flight_count(), 0);
}

#[test]
fn ineligible_runs_bypass_coalescing() {
    let coalescer = InFlightTestCoalescer::new();
    let _leader = coalescer.acquire("key_live");
    assert!(
        coalescer
            .acquire_if_eligible(false, Some("key_live"))
            .is_none()
    );
    assert!(coalescer.acquire_if_eligible(true, None).is_none());
    assert!(coalescer.acquire_if_eligible(true, Some("")).is_none());
    assert!(matches!(
        coalescer.acquire_if_eligible(true, Some("key_live")),
        Some(CoalesceRole::Follower(_))
    ));
}

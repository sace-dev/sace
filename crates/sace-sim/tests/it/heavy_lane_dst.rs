//! Seeded DST of the one-thread heavy-work lane (`models/heavy_lane.qnt`,
//! `proofs/SACE/HeavyLane.lean`). A held first job lets the queue build up in the test's own
//! order; seeded jobs panic and seeded callers give up before their job runs.

use sace_server::heavy_lane::queue;
use sace_sim::SplitMix64;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};

#[test]
fn dst_heavy_jobs_run_one_at_a_time_in_order_and_survive_panics() {
    let (mut served_after_panic, mut ran_unwanted) = (false, false);
    for seed in 1u64..=64 {
        let mut rng = SplitMix64::new(seed ^ 0x4EA7);
        let started = Arc::new(Mutex::new(Vec::new()));
        let active = Arc::new(AtomicUsize::new(0));
        let (release, held) = channel::<()>();
        let (entered, running) = channel::<()>();
        let gate = queue(move || {
            let _ = entered.send(());
            let _ = held.recv();
        })
        .unwrap();
        running.recv().unwrap();

        let mut jobs = Vec::new();
        for job in 1..=2 + rng.gen_range(7) {
            let panics = rng.gen_range(4) == 0;
            let abandoned = rng.gen_range(5) == 0;
            let (started, active) = (Arc::clone(&started), Arc::clone(&active));
            let answer = queue(move || {
                assert_eq!(active.fetch_add(1, Ordering::SeqCst), 0, "invSingleLane");
                started.lock().unwrap().push(job);
                std::thread::yield_now();
                active.fetch_sub(1, Ordering::SeqCst);
                assert!(!panics, "seeded job failure");
                job
            })
            .unwrap();
            ran_unwanted |= abandoned;
            jobs.push((job, panics, (!abandoned).then_some(answer)));
        }
        assert!(started.lock().unwrap().is_empty(), "queued behind the gate");
        release.send(()).unwrap();
        gate.blocking_recv().unwrap();

        let order: Vec<usize> = jobs.iter().map(|(job, ..)| *job).collect();
        let mut failed_earlier = false;
        for (job, panics, answer) in jobs {
            failed_earlier |= panics;
            let Some(answer) = answer else { continue };
            let got = answer.blocking_recv().ok();
            if panics {
                assert_eq!(got, None, "seed {seed} job {job}");
            } else {
                assert_eq!(got, Some(job), "seed {seed}: invLaneSurvives");
                served_after_panic |= failed_earlier;
            }
        }
        // Abandoned callers' jobs run too: drain the lane before reading the order.
        queue(|| ()).unwrap().blocking_recv().unwrap();
        assert_eq!(*started.lock().unwrap(), order, "seed {seed}: invFifo");
    }
    assert!(served_after_panic, "no job followed a panic");
    assert!(ran_unwanted, "no caller gave up");
}

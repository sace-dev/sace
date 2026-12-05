use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use super::config::{MAX_LATENCY_SAMPLES, MAX_SAMPLES_KEPT};
use super::resources::ResourceUsage;

/// Latency lane of a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Lane {
    /// Graph reads (`list_containers`, `search_symbols`, `read_symbol`, `read_symbols`,
    /// `grep_graph`, `read_container`).
    FastAst,
    /// Transaction and compile-gated calls other than `commit` (`begin_tx`, `stage_batch`,
    /// `preview_tx`, `diff_tx`, `rebase_tx`, `abort`) plus idempotent `commit` replays.
    Compile,
    /// First-attempt and post-rebase `commit` calls, isolated from the rest of the tx.
    Commit,
    /// `run_tests`.
    Test,
    /// The post-run read-back of every agent's landed writes.
    Readback,
}

impl Lane {
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::FastAst => "fast_ast",
            Self::Compile => "compile",
            Self::Commit => "commit",
            Self::Test => "test",
            Self::Readback => "readback",
        }
    }
}

/// Latency percentiles of one lane, in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LaneStats {
    pub count: u64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

/// Latency samples (microseconds) of one lane: exact up to [`MAX_LATENCY_SAMPLES`], then a ring.
#[derive(Debug, Default)]
pub(super) struct LaneSamples {
    pub(super) samples: Vec<u64>,
    pub(super) cursor: usize,
    pub(super) count: u64,
    pub(super) max: u64,
}

impl LaneSamples {
    pub(super) fn record(&mut self, micros: u64) {
        self.count = self.count.saturating_add(1);
        self.max = self.max.max(micros);
        if self.samples.len() < MAX_LATENCY_SAMPLES {
            self.samples.push(micros);
            return;
        }
        if let Some(slot) = self.samples.get_mut(self.cursor) {
            *slot = micros;
        }
        self.cursor = (self.cursor + 1) % MAX_LATENCY_SAMPLES;
    }

    pub(super) fn stats(&self) -> LaneStats {
        let mut sorted = self.samples.clone();
        sorted.sort_unstable();
        LaneStats {
            count: self.count,
            p50_ms: micros_to_ms(percentile(&sorted, 50)),
            p95_ms: micros_to_ms(percentile(&sorted, 95)),
            p99_ms: micros_to_ms(percentile(&sorted, 99)),
            max_ms: micros_to_ms(self.max),
        }
    }
}

/// Nearest-rank `pct` percentile of an ascending slice (`0` when empty).
pub(super) fn percentile(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let index = (sorted.len() - 1) * pct.min(100) / 100;
    sorted.get(index).copied().unwrap_or(0)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "report latencies are approximate by design"
)]
pub(super) fn micros_to_ms(micros: u64) -> f64 {
    micros as f64 / 1000.0
}

#[expect(
    clippy::cast_precision_loss,
    reason = "report rates are approximate by design"
)]
pub(super) fn per_second(count: u64, elapsed: Duration) -> f64 {
    let secs = elapsed.as_secs_f64();
    if secs > 0.0 { count as f64 / secs } else { 0.0 }
}

/// Every counter a run reports.
#[derive(Debug, Default)]
pub(super) struct Counters {
    pub(super) requests: AtomicU64,
    pub(super) fast_ops: AtomicU64,
    pub(super) commits_attempted: AtomicU64,
    pub(super) commits_landed: AtomicU64,
    pub(super) commits_rejected: AtomicU64,
    pub(super) conflicts: AtomicU64,
    pub(super) conflicts_recovered: AtomicU64,
    pub(super) stage_rejected: AtomicU64,
    pub(super) poison_attempts: AtomicU64,
    pub(super) poison_rejected: AtomicU64,
    pub(super) poison_commit_accepted: AtomicU64,
    pub(super) idempotency_replays: AtomicU64,
    pub(super) idempotency_replay_errors: AtomicU64,
    pub(super) idempotency_violations: AtomicU64,
    pub(super) tx_aliasing_violations: AtomicU64,
    pub(super) broken_pipe_errors: AtomicU64,
    pub(super) transport_errors: AtomicU64,
    pub(super) rate_limited: AtomicU64,
    pub(super) sessions_initialized: AtomicU64,
    pub(super) sessions_survived_restart: AtomicU64,
    pub(super) sessions_lost_on_restart: AtomicU64,
    pub(super) tests_run: AtomicU64,
    pub(super) tests_failed: AtomicU64,
    pub(super) agents_failed: AtomicU64,
    pub(super) cycle_errors: AtomicU64,
    pub(super) lines_committed: AtomicU64,
    pub(super) helpers_created: AtomicU64,
    pub(super) readback_checked: AtomicU64,
    pub(super) lost_writes: AtomicU64,
}

/// Shared measurement and invariant state of one run.
#[derive(Debug, Default)]
pub(super) struct Recorder {
    pub(super) c: Counters,
    pub(super) lanes: Mutex<BTreeMap<Lane, LaneSamples>>,
    pub(super) http_status: Mutex<BTreeMap<String, u64>>,
    /// `tx_id` -> the agent currently holding it (aliasing detector).
    pub(super) live_txs: Mutex<BTreeMap<u64, usize>>,
    pub(super) violations: Mutex<Vec<String>>,
    pub(super) errors: Mutex<Vec<String>>,
    /// Agent index -> what its landed commits must leave on the branch (read-back invariant).
    pub(super) expected: Mutex<BTreeMap<usize, ExpectedWrites>>,
    /// Highest `sace_process_rss_bytes` sampled from `/metrics`.
    pub(super) metrics_rss_max: AtomicU64,
    /// Why the post-run read-back could not run.
    pub(super) readback_error: Mutex<Option<String>>,
    /// Server footprint measured around the run.
    pub(super) resources: Mutex<ResourceUsage>,
}

impl Recorder {
    pub(super) fn bump(counter: &AtomicU64) {
        Self::add(counter, 1);
    }

    pub(super) fn add(counter: &AtomicU64, n: u64) {
        counter.fetch_add(n, Ordering::Relaxed);
    }

    pub(super) fn latency(&self, lane: Lane, elapsed: Duration) {
        let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        lock(&self.lanes).entry(lane).or_default().record(micros);
    }

    pub(super) fn status(&self, key: String) {
        *lock(&self.http_status).entry(key).or_insert(0) += 1;
    }

    /// Count an invariant violation on `counter` and keep its message.
    pub(super) fn violation(&self, counter: &AtomicU64, message: String) {
        Self::bump(counter);
        push_capped(&self.violations, message);
    }

    /// Count a failed agent iteration (not an invariant violation) and keep its message.
    pub(super) fn error(&self, message: String) {
        Self::bump(&self.c.cycle_errors);
        push_capped(&self.errors, message);
    }

    /// Record that `agent` holds `tx_id`; returns the OTHER live agent already holding it.
    pub(super) fn claim_tx(&self, tx_id: u64, agent: usize) -> Option<usize> {
        let mut live = lock(&self.live_txs);
        let holder = live.get(&tx_id).copied();
        match holder {
            Some(other) if other != agent => Some(other),
            _ => {
                live.insert(tx_id, agent);
                None
            }
        }
    }

    pub(super) fn release_tx(&self, tx_id: u64, agent: usize) {
        let mut live = lock(&self.live_txs);
        if live.get(&tx_id) == Some(&agent) {
            live.remove(&tx_id);
        }
    }

    /// Agent `idx` is about to commit `value` into its function `name` in `path`; until the
    /// commit is answered the branch may hold either value.
    pub(super) fn expect_pending(&self, idx: usize, path: &str, name: &str, value: u64) {
        lock(&self.expected)
            .entry(idx)
            .or_insert_with(|| ExpectedWrites::new(path, name))
            .pending
            .insert(value);
    }

    /// The commit of agent `idx`'s `value` was answered: it `landed` (with its mid-file
    /// `helper`) or was refused.
    pub(super) fn expect_settled(
        &self,
        idx: usize,
        value: u64,
        landed: bool,
        helper: Option<&str>,
    ) {
        if let Some(want) = lock(&self.expected).get_mut(&idx) {
            want.pending.remove(&value);
            if landed {
                want.confirmed = Some(want.confirmed.map_or(value, |old| old.max(value)));
                want.helpers.extend(helper.map(str::to_string));
            }
        }
    }
}

/// What one agent's landed commits must leave on the branch, checked by the post-run read-back.
#[derive(Debug, Clone, Default)]
pub(super) struct ExpectedWrites {
    /// The agent's file.
    pub(super) path: String,
    /// The agent's function.
    pub(super) name: String,
    /// Highest value a commit acknowledged as landed wrote into the function.
    pub(super) confirmed: Option<u64>,
    /// Values of commits whose answer was lost (they may or may not have landed).
    pub(super) pending: BTreeSet<u64>,
    /// Mid-file helpers whose commit landed.
    pub(super) helpers: Vec<String>,
}

impl ExpectedWrites {
    pub(super) fn new(path: &str, name: &str) -> Self {
        Self {
            path: path.to_string(),
            name: name.to_string(),
            ..Self::default()
        }
    }

    /// Whether `read` (the value the function returns on the branch now) is a legal final
    /// state: the last acknowledged write, or a newer write whose answer was lost.
    pub(super) fn accepts(&self, read: Option<u64>) -> bool {
        let Some(confirmed) = self.confirmed else {
            return true;
        };
        read.is_some_and(|read| {
            read == confirmed || (read > confirmed && self.pending.contains(&read))
        })
    }
}

/// Lock `mutex`, recovering the data of a poisoned lock (counters stay meaningful).
pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Keep `message` unless [`MAX_SAMPLES_KEPT`] messages are already kept.
pub(super) fn push_capped(list: &Mutex<Vec<String>>, message: String) {
    let mut list = lock(list);
    if list.len() < MAX_SAMPLES_KEPT {
        list.push(message);
    }
}

/// `SplitMix64`: the deterministic per-agent dice.
#[derive(Debug, Clone)]
pub(super) struct SplitMix(pub(super) u64);

impl SplitMix {
    pub(super) fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// `true` with probability `pct` percent.
    pub(super) fn percent(&mut self, pct: u8) -> bool {
        self.next_u64() % 100 < u64::from(pct)
    }
}

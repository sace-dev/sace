//! `sace-hammer` (#110, #67): a zero-LLM, real-machine synthetic load, chaos and soak harness.
//!
//! - **Load:** 1..2,000+ concurrent virtual agents (plain Tokio tasks, no model in the loop) drive
//!   a live `sace-server` over the direct SGP HTTP transport (`POST /v1/repos/{repo}/sgp`,
//!   hyper HTTP/1.1 keep-alive, `tokio-rustls` for `https://`). Every agent uses a unique
//!   `X-Sace-Session` and runs the full agent loop: fast AST reads (`list`, `search`, `read`,
//!   `grep`), staging valid edits (plus a periodic mid-file `create`, a configured share of
//!   deliberately broken poison edits and of shared-symbol conflicts), `preview` / `diff`,
//!   `commit` under an `Idempotency-Key` (periodically replayed), `rebase` on conflict, `abort`
//!   on cleanup, and optionally `test`. `429` / `503` honor `Retry-After` / `retry_after_ms`.
//! - **Invariants:** tx aliasing across live agents, poison edits that landed, duplicate commits
//!   on an idempotent replay, adapter broken pipes and landed writes missing on the post-run
//!   read-back (lost writes), plus sessions that survived or were lost across a server restart.
//! - **Scorecard:** a [`HammerReport`] with per-lane latency percentiles (`commit` isolated from
//!   the rest of the tx), commits per minute, estimated lines per hour, the server's peak RSS
//!   and disk bytes written per commit, an HTTP status breakdown and optional regression
//!   thresholds.
//! - **Languages:** agent edits are Python, Rust or TypeScript (`--lang`:
//!   `<scratch-dir>/agent_NNNN.<ext>` and `<scratch-dir>/shared.<ext>`), so the target repo
//!   must route that extension to an adapter.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

mod agent;
mod config;
mod metrics;
mod report;
mod resources;
mod sgp_client;
mod transport;

#[cfg(test)]
mod tests;

pub use config::{
    DEFAULT_BRANCH, DEFAULT_CONFLICT_PCT, DEFAULT_POISON_PCT, HammerConfig, HammerLang, HammerMode,
    parse_args, usage,
};
pub use metrics::LaneStats;
pub use report::{HammerReport, ThresholdCheck};
pub use resources::ResourceUsage;

use agent::{RunCtx, new_run_id, run_agent, setup};
use config::{CONNECT_CONCURRENCY, GRACE};
use metrics::{Recorder, lock, push_capped};
use resources::{DiskBaseline, measure_resources, sample_metrics, scrape_rss, verify_readback};
use transport::Transport;

/// Run one hammer: set up the scratch branch and shared symbol, drive `agents` concurrent
/// virtual agents until the deadline / iteration budget (sampling the server's RSS on
/// `/metrics` meanwhile), read every landed write back, then report. Never panics: a setup
/// failure is reported in [`HammerReport::setup_error`] (and fails the verdict).
#[expect(
    clippy::disallowed_methods,
    reason = "benchmark run timing and deadline of a client-side load harness, never replayed"
)]
pub async fn run_hammer(config: HammerConfig) -> HammerReport {
    let started = Instant::now();
    let rec = Arc::new(Recorder::default());
    let run_id = new_run_id(config.seed);
    let transport = match Transport::new(&config) {
        Ok(transport) => Arc::new(transport),
        Err(e) => {
            return HammerReport::from_run(&config, &run_id, &rec, started.elapsed(), Some(e));
        }
    };
    let shared = match setup(&config, &transport, &rec, &run_id).await {
        Ok(shared) => shared,
        Err(e) => {
            let error = Some(format!("setup failed: {e}"));
            return HammerReport::from_run(&config, &run_id, &rec, started.elapsed(), error);
        }
    };
    let baseline = DiskBaseline::read(&config);
    let sampler = config.tokens.first().map(|token| {
        tokio::spawn(sample_metrics(
            Arc::clone(&transport),
            token.clone(),
            Arc::clone(&rec),
        ))
    });
    let deadline = if config.duration.is_zero() {
        None
    } else {
        Instant::now().checked_add(config.duration)
    };
    let grace = config.request_timeout.saturating_add(GRACE);
    let cfg = Arc::new(config);
    let ctx = Arc::new(RunCtx {
        cfg: Arc::clone(&cfg),
        rec: Arc::clone(&rec),
        transport: Arc::clone(&transport),
        shared,
        run_id: run_id.clone(),
        deadline,
        connect_gate: Semaphore::new(CONNECT_CONCURRENCY),
    });
    let mut agents = JoinSet::new();
    for idx in 0..cfg.agents {
        agents.spawn(run_agent(Arc::clone(&ctx), idx));
    }
    let hard_stop = deadline.and_then(|deadline| deadline.checked_add(grace));
    loop {
        let next = match hard_stop {
            Some(stop) => {
                let stop = tokio::time::Instant::from_std(stop);
                if let Ok(next) = tokio::time::timeout_at(stop, agents.join_next()).await {
                    next
                } else {
                    rec.error(format!(
                        "{} agents still busy {}s past the deadline were aborted",
                        agents.len(),
                        grace.as_secs()
                    ));
                    agents.abort_all();
                    break;
                }
            }
            None => agents.join_next().await,
        };
        match next {
            Some(Ok(())) => {}
            Some(Err(e)) => {
                Recorder::bump(&rec.c.agents_failed);
                push_capped(&rec.errors, format!("agent task failed: {e}"));
            }
            None => break,
        }
    }
    if let Some(sampler) = sampler {
        sampler.abort();
    }
    finish_run(&cfg, &transport, &rec, &run_id, baseline).await;
    HammerReport::from_run(&cfg, &run_id, &rec, started.elapsed(), None)
}

/// After the agents stopped: one last RSS sample, the server footprint against `baseline`
/// and (for committing modes) the read-back of every landed write.
async fn finish_run(
    cfg: &HammerConfig,
    transport: &Arc<Transport>,
    rec: &Recorder,
    run_id: &str,
    baseline: DiskBaseline,
) {
    if let Some(token) = cfg.tokens.first()
        && let Some(rss) = scrape_rss(transport, token, &mut None).await
    {
        rec.metrics_rss_max.fetch_max(rss, Ordering::Relaxed);
    }
    let peak = rec.metrics_rss_max.load(Ordering::Relaxed);
    *lock(&rec.resources) = measure_resources(cfg, baseline, peak);
    if cfg.mode.commits()
        && let Err(e) = verify_readback(cfg, transport, rec, run_id).await
    {
        *lock(&rec.readback_error) = Some(format!("read-back failed: {e}"));
    }
}

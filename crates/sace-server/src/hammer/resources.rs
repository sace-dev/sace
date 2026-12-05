use bytes::Bytes;
use http::header::{AUTHORIZATION, HOST};
use http::{Method, Request};
use http_body_util::Full;
use hyper::client::conn::http1::SendRequest;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::agent::container_outline;
use super::config::{HammerConfig, METRICS_SAMPLE_EVERY, READBACK_CHUNK};
use super::metrics::{ExpectedWrites, Lane, Recorder, lock};
use super::sgp_client::{CallOpts, SgpConn, send_and_read};
use super::transport::{HammerError, Transport, short};

/// Server footprint measured around one run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceUsage {
    /// Peak resident set size of the server in bytes.
    pub peak_rss_bytes: Option<u64>,
    /// `vmhwm` (`/proc/<pid>/status`, the server's lifetime peak) or `metrics` (the highest
    /// `sace_process_rss_bytes` sampled during the run: server plus adapter processes).
    pub peak_rss_source: Option<String>,
    /// Highest `sace_process_rss_bytes` sampled on `/metrics` during the run.
    pub metrics_rss_max_bytes: Option<u64>,
    /// Bytes the server wrote to disk between setup and the end of the run.
    pub disk_bytes_written: Option<u64>,
    /// `proc_io` (`/proc/<pid>/io` `write_bytes`) or `data_dir` (`SQLite` file growth).
    pub disk_source: Option<String>,
}

/// Disk counters read before the agents start, subtracted at the end of the run.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct DiskBaseline {
    proc_write_bytes: Option<u64>,
    data_dir_bytes: Option<u64>,
}

impl DiskBaseline {
    pub(super) fn read(cfg: &HammerConfig) -> Self {
        Self {
            proc_write_bytes: cfg.server_pid.and_then(proc_write_bytes),
            data_dir_bytes: cfg.data_dir.as_deref().map(sqlite_bytes),
        }
    }
}

/// Peak RSS and disk bytes written of the run that started at `before`. `VmHWM` wins over the
/// sampled `/metrics` maximum; `/proc/<pid>/io` wins over `SQLite` file growth.
pub(super) fn measure_resources(
    cfg: &HammerConfig,
    before: DiskBaseline,
    metrics_rss_max: u64,
) -> ResourceUsage {
    let metrics = (metrics_rss_max > 0).then_some(metrics_rss_max);
    let (peak_rss_bytes, peak_rss_source) =
        match (cfg.server_pid.and_then(proc_vmhwm_bytes), metrics) {
            (Some(bytes), _) => (Some(bytes), Some("vmhwm")),
            (None, Some(bytes)) => (Some(bytes), Some("metrics")),
            (None, None) => (None, None),
        };
    let io_after = cfg.server_pid.and_then(proc_write_bytes);
    let dir_after = cfg.data_dir.as_deref().map(sqlite_bytes);
    let (disk_bytes_written, disk_source) = match (before.proc_write_bytes, io_after) {
        (Some(start), Some(end)) => (Some(end.saturating_sub(start)), Some("proc_io")),
        _ => match (before.data_dir_bytes, dir_after) {
            (Some(start), Some(end)) => (Some(end.saturating_sub(start)), Some("data_dir")),
            _ => (None, None),
        },
    };
    ResourceUsage {
        peak_rss_bytes,
        peak_rss_source: peak_rss_source.map(str::to_string),
        metrics_rss_max_bytes: metrics,
        disk_bytes_written,
        disk_source: disk_source.map(str::to_string),
    }
}

/// `VmHWM` (peak resident set size) of process `pid` in bytes (Linux `/proc` only).
pub(super) fn proc_vmhwm_bytes(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    proc_field(&status, "VmHWM:").map(|kib| kib.saturating_mul(1024))
}

/// `write_bytes` of process `pid` (Linux `/proc` only; needs the server's user or root).
pub(super) fn proc_write_bytes(pid: u32) -> Option<u64> {
    let io = std::fs::read_to_string(format!("/proc/{pid}/io")).ok()?;
    proc_field(&io, "write_bytes:")
}

/// The leading integer after `key` at the start of a line of a `/proc` key-value file.
pub(super) fn proc_field(text: &str, key: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix(key))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse().ok())
}

/// Bytes of every `SQLite` file (`*.db`, `*.db-wal`, `*.db-shm`, `*.db-journal`) under `dir`,
/// recursively (symlinks are not followed; unreadable entries count as 0).
pub(super) fn sqlite_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total: u64 = 0;
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let path = entry.path();
        if meta.is_dir() {
            total = total.saturating_add(sqlite_bytes(&path));
        } else if meta.is_file() && is_sqlite_file(&path) {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Whether `path` names an `SQLite` database or one of its WAL / shared-memory / journal files.
pub(super) fn is_sqlite_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            [".db", ".db-wal", ".db-shm", ".db-journal"]
                .iter()
                .any(|suffix| name.ends_with(suffix))
        })
}

/// Sample `sace_process_rss_bytes` from `GET /metrics` every [`METRICS_SAMPLE_EVERY`] until
/// aborted, keeping the maximum in `rec.metrics_rss_max`.
pub(super) async fn sample_metrics(transport: Arc<Transport>, token: String, rec: Arc<Recorder>) {
    let mut sender = None;
    loop {
        if let Some(rss) = scrape_rss(&transport, &token, &mut sender).await {
            rec.metrics_rss_max.fetch_max(rss, Ordering::Relaxed);
        }
        tokio::time::sleep(METRICS_SAMPLE_EVERY).await;
    }
}

/// One `GET /metrics` on a kept-alive connection: its `sace_process_rss_bytes` sample. Any
/// failure only skips this sample.
pub(super) async fn scrape_rss(
    transport: &Transport,
    token: &str,
    sender: &mut Option<SendRequest<Full<Bytes>>>,
) -> Option<u64> {
    let mut conn = match sender.take() {
        Some(conn) => conn,
        None => transport.connect().await.ok()?,
    };
    conn.ready().await.ok()?;
    let endpoint = &transport.endpoint;
    let request = Request::builder()
        .method(Method::GET)
        .uri(endpoint.metrics_path.as_str())
        .header(HOST, endpoint.authority.as_str())
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .body(Full::new(Bytes::new()))
        .ok()?;
    let response = tokio::time::timeout(transport.timeout, send_and_read(&mut conn, request))
        .await
        .ok()?
        .ok()?;
    *sender = Some(conn);
    if !response.status.is_success() {
        return None;
    }
    metrics_rss(&String::from_utf8_lossy(&response.body))
}

/// The `sace_process_rss_bytes` sample of a Prometheus text exposition.
pub(super) fn metrics_rss(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix("sace_process_rss_bytes "))
        .and_then(|value| value.trim().parse().ok())
}

/// The integer a hammer function body returns (`return N`), if any.
pub(super) fn returned_value(body: &str) -> Option<u64> {
    let (_, after) = body.split_once("return ")?;
    let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// The post-run read-back invariant: every agent's function must still return the value of
/// its last acknowledged commit (or of a newer commit whose answer was lost), and every
/// mid-file helper that landed must still exist. Each miss counts as a lost write.
pub(super) async fn verify_readback(
    cfg: &HammerConfig,
    transport: &Arc<Transport>,
    rec: &Recorder,
    run_id: &str,
) -> Result<(), HammerError> {
    let expected: Vec<ExpectedWrites> = lock(&rec.expected)
        .values()
        .filter(|want| want.confirmed.is_some())
        .cloned()
        .collect();
    if expected.is_empty() {
        return Ok(());
    }
    let token = cfg
        .tokens
        .first()
        .cloned()
        .ok_or_else(|| HammerError::Protocol("no bearer token".to_string()))?;
    let mut conn = SgpConn::new(
        Arc::clone(transport),
        token,
        format!("hammer-{run_id}-readback"),
    );
    conn.connect().await?;
    let outcome = readback_with(&mut conn, cfg, rec, &expected).await;
    conn.close();
    outcome
}

pub(super) async fn readback_with(
    conn: &mut SgpConn,
    cfg: &HammerConfig,
    rec: &Recorder,
    expected: &[ExpectedWrites],
) -> Result<(), HammerError> {
    let mut found = Vec::with_capacity(expected.len());
    for want in expected {
        Recorder::bump(&rec.c.readback_checked);
        let members = container_outline(conn, rec, Lane::Readback, &cfg.branch, &want.path)
            .await?
            .unwrap_or_default();
        let missing: Vec<&str> = want
            .helpers
            .iter()
            .map(String::as_str)
            .filter(|helper| !members.contains_key(*helper))
            .collect();
        if !missing.is_empty() {
            rec.violation(
                &rec.c.lost_writes,
                format!(
                    "read-back: landed mid-file helper(s) {} missing from {}",
                    missing.join(", "),
                    want.path
                ),
            );
        }
        match members.get(&want.name) {
            Some(id) => found.push((id.clone(), want)),
            None => rec.violation(
                &rec.c.lost_writes,
                format!(
                    "read-back: landed function `{}` is missing from {}",
                    want.name, want.path
                ),
            ),
        }
    }
    for chunk in found.chunks(READBACK_CHUNK) {
        let ids: Vec<&str> = chunk.iter().map(|(id, _)| id.as_str()).collect();
        let pipeline = json!({
            "tx": { "ref": cfg.branch },
            "steps": [{ "op": "read", "targets": ids }],
        });
        let out = conn
            .call(
                rec,
                Lane::Readback,
                "read_symbols",
                &pipeline,
                CallOpts::default(),
            )
            .await?;
        if !out.ok {
            return Err(HammerError::Protocol(format!(
                "read-back read_symbols failed: {}",
                short(&out.envelope)
            )));
        }
        let bodies = symbol_bodies(out.step_result(0));
        for (id, want) in chunk {
            let read = bodies.get(id).and_then(|body| returned_value(body));
            if !want.accepts(read) {
                rec.violation(
                    &rec.c.lost_writes,
                    format!(
                        "read-back: `{}` returns {} but its last landed commit wrote {}",
                        want.name,
                        read.map_or_else(|| "nothing".to_string(), |value| value.to_string()),
                        want.confirmed.unwrap_or_default()
                    ),
                );
            }
        }
    }
    Ok(())
}

/// `symbol_id -> body` of a `read_symbols` result.
pub(super) fn symbol_bodies(result: &Value) -> BTreeMap<String, String> {
    result
        .get("symbols")
        .and_then(Value::as_array)
        .map(|symbols| {
            symbols
                .iter()
                .filter_map(|entry| {
                    let symbol = entry.get("symbol")?;
                    let id = symbol.get("symbol_id").and_then(Value::as_str)?;
                    let body = symbol.get("body").and_then(Value::as_str)?;
                    Some((id.to_string(), body.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

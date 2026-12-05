use crate::AppState;
use crate::auth::{AgentClaims, Role};
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};

use super::handlers::authorize;
use super::types::RestError;

/// Parse `VmRSS:` (KiB) from Linux `/proc/self/status` text into bytes.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_proc_status_vm_rss_bytes(text: &str) -> Option<u64> {
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kib = rest.split_whitespace().next()?.parse::<u64>().ok()?;
            return Some(kib.saturating_mul(1_024));
        }
    }
    None
}

/// Server process RSS from `/proc/self/status` (`VmRSS`) on Linux; `None` on other platforms.
pub(super) fn read_server_rss_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .as_deref()
            .and_then(parse_proc_status_vm_rss_bytes)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

pub(super) fn is_loopback_bind_addr(address: &str) -> bool {
    address
        .parse::<std::net::SocketAddr>()
        .is_ok_and(|addr| addr.ip().is_loopback())
}

pub(super) fn collect_health_diagnostics(state: &AppState, claims: Option<&AgentClaims>) -> Value {
    const MIB: u64 = 1024 * 1024;
    let now_ms = state.clock.now_ms();
    let rss_bytes = read_server_rss_bytes();
    let mem_snap = crate::pressure::MemorySnapshot::capture(
        &crate::pressure::SystemPressureSampler::default(),
    );
    let scheduler = &state.registry.config().scheduler;
    let budget = scheduler.snapshot();
    let allowed = |id: &str| claims.is_none_or(|agent| agent.can_access(id, Role::Read));
    let mut compile_queue_depth = 0_usize;
    let mut compile_active_workers = 0_usize;
    let mut compile_worker_capacity = 0_usize;
    let mut open_handles = std::collections::BTreeMap::new();
    for handle in state.registry.open_repo_handles_snapshot() {
        if !allowed(handle.repo_id()) {
            continue;
        }
        let pool = handle.compiler_pool();
        compile_queue_depth += pool.queued();
        compile_active_workers += pool.active_workers();
        compile_worker_capacity += pool.max_workers();
        open_handles.insert(handle.repo_id().to_owned(), handle);
    }
    let mut active_txs = 0_u64;
    let mut healthy_repos = 0_u64;
    let mut degraded_repos = 0_u64;
    let mut degraded_adapters = Vec::new();
    let mut failed_syncs = Vec::new();
    let mut repo_items = Vec::new();
    for entry in state.registry.list() {
        if !allowed(&entry.repo_id) {
            continue;
        }
        let handle = open_handles.get(&entry.repo_id);
        let (db_health, repo_txs) = match SqliteStore::open_status_reader(&entry.db_path) {
            Ok(store) => match store.status_live_leases(now_ms) {
                Ok(leases) => ("healthy", leases),
                Err(_) => ("unavailable", 0),
            },
            Err(_) if !entry.db_path.exists() => ("uninitialized", 0),
            Err(_) => ("unavailable", 0),
        };
        let mem_txs = handle.map_or(0, |h| h.active_txs() as u64);
        let repo_active_txs = repo_txs.max(mem_txs);
        active_txs = active_txs.saturating_add(repo_active_txs);
        let mut repo_degraded_adapters = Vec::new();
        if let Some(handle) = handle {
            for (language, health) in handle.adapter_health() {
                if !matches!(health, "healthy" | "idle" | "unknown") {
                    repo_degraded_adapters.push(json!({ "language": language, "health": health }));
                    degraded_adapters.push(json!({
                        "repo_id": entry.repo_id,
                        "language": language,
                        "health": health,
                    }));
                }
            }
        }
        let sync_error = crate::auto_sync::status(&entry)
            .and_then(|sync| sync.get("last").cloned())
            .and_then(|last| {
                (last["outcome"].as_str() == Some("error") || last["error"].is_string()).then(
                    || {
                        last["error"]
                            .as_str()
                            .unwrap_or("auto-sync failed")
                            .to_owned()
                    },
                )
            });
        let sync_failed = sync_error.is_some();
        if let Some(ref err_msg) = sync_error {
            failed_syncs.push(json!({ "repo_id": entry.repo_id, "error": err_msg }));
        }
        let repo_degraded =
            db_health == "unavailable" || !repo_degraded_adapters.is_empty() || sync_failed;
        if repo_degraded {
            degraded_repos += 1;
        } else {
            healthy_repos += 1;
        }
        repo_items.push(json!({
            "repo_id": entry.repo_id,
            "db_health": db_health,
            "active_txs": repo_active_txs,
            "degraded_adapters": repo_degraded_adapters,
            "sync_failed": sync_failed,
            "sync_error": sync_error,
        }));
    }
    let cgroup_version = mem_snap.cgroup.map(|cg| match cg.version {
        crate::pressure::CgroupVersion::V2 => "v2",
        crate::pressure::CgroupVersion::V1 => "v1",
    });
    let cgroup_limit_bytes = mem_snap.cgroup.and_then(|cg| match cg.effective_limit {
        crate::pressure::CgroupMemoryMax::Bytes(bytes) => Some(bytes),
        crate::pressure::CgroupMemoryMax::Unlimited => None,
    });
    let cgroup_current_bytes = mem_snap.cgroup.and_then(|cg| cg.current_bytes);
    let cgroup_working_set_bytes = mem_snap.cgroup.and_then(|cg| cg.working_set_bytes);
    let overall_degraded =
        degraded_repos > 0 || budget.level == crate::pressure::PressureLevel::Red;
    json!({
        "ok": true,
        "status": if overall_degraded { "degraded" } else { "healthy" },
        "sampled_at_ms": now_ms,
        "process": {
            "rss_bytes": rss_bytes,
            "rss_mb": rss_bytes.map(|b| b / MIB),
        },
        "memory": {
            "host_total_mb": mem_snap.host.map(|h| h.total_mb),
            "host_available_mb": mem_snap.host.map(|h| h.available_mb),
            "cgroup_version": cgroup_version,
            "cgroup_limit_bytes": cgroup_limit_bytes,
            "cgroup_current_bytes": cgroup_current_bytes,
            "cgroup_working_set_bytes": cgroup_working_set_bytes,
            "cgroup_working_set_mb": cgroup_working_set_bytes.map(|b| b / MIB),
            "mem_psi_hundredths": mem_snap.sample.map(|s| s.mem_psi_hundredths),
            "cpu_psi_hundredths": mem_snap.sample.map(|s| s.cpu_psi_hundredths),
            "pressure_level": budget.level.name(),
            "budget_used_mb": budget.used_mb,
            "budget_effective_mb": budget.effective_budget_mb,
            "budget_static_mb": budget.static_budget_mb,
        },
        "queues": {
            "compile_queue_depth": compile_queue_depth,
            "compile_active_workers": compile_active_workers,
            "compile_worker_capacity": compile_worker_capacity,
            "compile_slots": budget.compile_slots,
            "free_compile_slots": budget.free_compile_slots,
            "active_heavy_jobs": budget.active_heavy_jobs,
            "fast_ast_active": budget.fast_active,
            "compile_admitted_total": scheduler.admitted_total(crate::scheduler::JobLane::Compile),
            "compile_rejected_total": scheduler.rejected_total(crate::scheduler::JobLane::Compile),
            "test_admitted_total": scheduler.admitted_total(crate::scheduler::JobLane::Test),
            "test_rejected_total": scheduler.rejected_total(crate::scheduler::JobLane::Test),
            "active_txs": active_txs,
        },
        "repos": {
            "total": healthy_repos + degraded_repos,
            "healthy": healthy_repos,
            "degraded": degraded_repos,
            "degraded_adapters": degraded_adapters,
            "failed_syncs": failed_syncs,
            "items": repo_items,
        },
    })
}

/// `GET /v1/health/diagnostics`: structured runtime diagnostics for `sace status` and
/// `sace doctor --runtime` (#304). Auth policy matches `/v1/status`.
pub(super) async fn health_diagnostics(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Response {
    let requires_token = !is_loopback_bind_addr(&state.config.bind_addr)
        || headers.contains_key(header::AUTHORIZATION);
    let claims = if requires_token {
        authorize(&state, &headers, Role::Read, None).map(Some)
    } else {
        Ok(None)
    };
    let mut response = match claims {
        Err(error) => error.into_response(),
        Ok(claims) => {
            let collect = move || collect_health_diagnostics(&state, claims.as_ref());
            match tokio::task::spawn_blocking(collect).await {
                Ok(snapshot) => Json(snapshot).into_response(),
                Err(_) => RestError::internal("diagnostics collection failed").into_response(),
            }
        }
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

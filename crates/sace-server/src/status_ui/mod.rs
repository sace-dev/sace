mod graph;
mod repo;
mod runtime;
mod telemetry_status;

pub(crate) use runtime::{ClientSeen, StatusRuntime};

use crate::AppState;
use crate::auth::{AgentClaims, Role};
use crate::rest::{RestError, authorize};
use crate::scheduler::JobLane;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use repo::{adapter_status, connected_machines, repo_status};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;

const TARGET_REF: &str = "main";

fn status_snapshot(state: &AppState, claims: Option<&AgentClaims>, window: Option<&str>) -> Value {
    let now_ms = state.clock.now_ms();
    let metrics = &state.metrics;
    metrics.refresh_process_sample(now_ms);
    let rss = metrics.process_rss_bytes_gauge.load(Ordering::Relaxed);
    let entries = state.registry.list();
    state.status.retain_registered(&entries);
    let allowed = |id: &str| claims.is_none_or(|agent| agent.can_access(id, Role::Read));
    let telemetry = state
        .status
        .telemetry_status(&state.config.data_dir, now_ms, window, allowed);
    let mut adapters = BTreeMap::new();
    let mut branch_audits = BTreeMap::new();
    let mut queue_depth = 0;
    let mut active_workers = 0;
    let mut worker_capacity = 0;
    for handle in state.registry.open_repo_handles_snapshot() {
        if !allowed(handle.repo_id()) {
            continue;
        }
        adapters.insert(
            handle.repo_id().to_owned(),
            adapter_status(state, &handle.entry(), Some(&handle)),
        );
        branch_audits.insert(
            handle.repo_id().to_owned(),
            handle.sgp().branch_audit_snapshot(),
        );
        let pool = handle.compiler_pool();
        queue_depth += pool.queued();
        active_workers += pool.active_workers();
        worker_capacity += pool.max_workers();
    }
    let repos: Vec<_> = entries
        .iter()
        .filter(|entry| allowed(&entry.repo_id))
        .map(|entry| {
            repo_status(
                state,
                entry,
                adapters.remove(&entry.repo_id),
                &branch_audits.remove(&entry.repo_id).unwrap_or_default(),
                now_ms,
            )
        })
        .collect();
    let recent_clients = state.status.recent_clients(allowed);
    let connected_machines = connected_machines(&recent_clients, now_ms);
    let leases: u64 = repos
        .iter()
        .filter_map(|repo| repo["active_leases"].as_u64())
        .sum();
    let degraded = repos.iter().any(|repo| repo["db_health"] == "unavailable");
    let scheduler = &state.registry.config().scheduler;
    let memory = scheduler.snapshot();
    let lanes: Vec<_> = JobLane::ALL
        .into_iter()
        .map(|lane| {
            json!({
                "name": lane.name(),
                "admitted": scheduler.admitted_total(lane),
                "rejected": scheduler.rejected_total(lane),
            })
        })
        .collect();
    // `rss_bytes` is the whole process tree: the server itself plus its adapter descendants.
    let sampled = rss > 0;
    let server = json!({
        "rss_bytes": sampled.then_some(rss),
        "server_rss_bytes": sampled.then(|| metrics.server_rss_bytes_gauge.load(Ordering::Relaxed)),
        "adapters_rss_bytes": sampled.then(|| metrics.adapters_rss_bytes_gauge.load(Ordering::Relaxed)),
        "adapter_process_count": sampled.then(|| metrics.adapter_process_count_gauge.load(Ordering::Relaxed)),
        "adapter_groups": metrics.adapter_groups(),
    });
    json!({
        "ok": true,
        "health": if degraded { "degraded" } else { "healthy" },
        "sampled_at_ms": now_ms,
        "uptime_seconds": state.status.started.elapsed().as_secs(),
        "process": {
            "rss_bytes": (rss > 0).then_some(rss),
            "cpu_micros_total": (rss > 0).then(|| metrics.process_cpu_micros_total.load(Ordering::Relaxed)),
        },
        "server": server,
        "memory_budget": {
            "used_mib": memory.used_mb,
            "effective_mib": memory.effective_budget_mb,
            "limit_mib": memory.static_budget_mb,
            "pressure": memory.level.name(),
            "active_heavy_jobs": memory.active_heavy_jobs,
            "fast_ast_active": memory.fast_active,
            "free_compile_slots": memory.free_compile_slots,
            "compile_slots": memory.compile_slots,
            "lanes": lanes,
        },
        "compiler": { "queue_depth": queue_depth, "active_workers": active_workers, "worker_capacity": worker_capacity },
        "transactions": { "active": leases, "leases": leases, "complete": !degraded },
        "commits": {
            "total": metrics.commits_total.load(Ordering::Relaxed),
            "latency_count": metrics.commit_duration_ms.count(),
            "latency_sum_ms": metrics.commit_duration_ms.sum_ms(),
        },
        "telemetry": telemetry,
        "coordination": telemetry.coordination,
        "recent_clients": recent_clients,
        "connected_machines": connected_machines,
        "repos": repos,
        "auth_summary": claims.map(|caller| auth_summary(&state.auth, caller)),
    })
}

fn is_loopback_bind(address: &str) -> bool {
    address
        .parse::<SocketAddr>()
        .is_ok_and(|address| address.ip().is_loopback())
}

/// `GET /v1/status` query: `?window=15m|1h|24h|7d|all` scopes the telemetry summary.
#[derive(Debug, Default, serde::Deserialize)]
struct StatusQuery {
    window: Option<String>,
}

async fn status(
    State(state): State<AppState>,
    headers: HeaderMap,
    query: Result<axum::extract::Query<StatusQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    // `?window=` only scopes telemetry: a malformed query falls back to `all`, never a 400.
    let window = query
        .ok()
        .and_then(|axum::extract::Query(query)| query.window);
    let requires_token =
        !is_loopback_bind(&state.config.bind_addr) || headers.contains_key(header::AUTHORIZATION);
    let claims = if requires_token {
        authorize(&state, &headers, Role::Read, None).map(Some)
    } else {
        Ok(None)
    };
    let mut response = match claims {
        Err(error) => error.into_response(),
        Ok(claims) => {
            let collect = move || status_snapshot(&state, claims.as_ref(), window.as_deref());
            match tokio::task::spawn_blocking(collect).await {
                Ok(snapshot) => Json(snapshot).into_response(),
                Err(_) => RestError::internal("status collection failed").into_response(),
            }
        }
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

pub(crate) fn routes() -> Router<AppState> {
    let router = Router::new().route("/v1/status", get(status));
    #[cfg(feature = "experimental-ui")]
    let router = router
        .route("/favicon.svg", get(favicon))
        .route("/", get(dashboard))
        .route("/ui", get(dashboard));
    router
}

#[cfg(feature = "experimental-ui")]
const FAVICON_SVG: &str = include_str!("../../../../assets/logo/sace-apollo-favicon-adaptive.svg");

#[cfg(feature = "experimental-ui")]
async fn dashboard() -> Response {
    (
        [
            (header::CONTENT_SECURITY_POLICY, crate::ui_v3::csp_header()),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        axum::response::Html(crate::ui_v3::rendered_html()),
    )
        .into_response()
}

#[cfg(feature = "experimental-ui")]
async fn favicon() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        FAVICON_SVG,
    )
        .into_response()
}

#[derive(Serialize)]
struct AuthSummary<'a> {
    caller_agent_id: &'a str,
    caller_role: Role,
    active_tokens_count: usize,
    tokens: Vec<crate::auth::TokenMetadataSummary>,
}

fn auth_summary<'a>(auth: &crate::auth::TokenStore, caller: &'a AgentClaims) -> AuthSummary<'a> {
    let (active_tokens_count, tokens) = if caller.role == Role::Admin {
        let tokens = auth.list_metadata();
        (tokens.len(), tokens)
    } else {
        (
            auth.active_token_count(),
            vec![crate::auth::TokenMetadataSummary::from(caller.clone())],
        )
    };
    AuthSummary {
        caller_agent_id: &caller.agent_id,
        caller_role: caller.role,
        active_tokens_count,
        tokens,
    }
}

#[cfg(test)]
mod session_agent_tests;

#[cfg(test)]
mod tests;

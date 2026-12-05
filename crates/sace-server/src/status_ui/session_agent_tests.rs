use super::repo::{LIVE_AGENT_WINDOW_MS, connected_machines, merge_active_agents};
use super::runtime::StatusRuntime;
use super::telemetry_status::summarize_telemetry;
use crate::auth::{AgentClaims, Role};
use crate::http_client::{SGP_CLIENT_HEADER, SGP_SESSION_HEADER};
use crate::session_token::session_tag;
use crate::sgp_http::{SgpBackend, SgpEnv, SgpSessionSeen, router};
use crate::telemetry::MetricEvent;
use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tower::ServiceExt;

const REPO: &str = "demo";
const TOKEN: &str = "t-mac";
const IDENTITY: &str = "mac-t3";

/// Answers every request with a successful, `begin_tx`-shaped tool response.
struct StubBackend;

impl SgpBackend for StubBackend {
    fn handle_jsonrpc(&self, _session_key: &str, msg: &Value) -> Option<Value> {
        let id = msg.get("id")?.clone();
        let body = json!({ "ok": true, "result": { "tx_id": 41, "head": "abc", "steps": [] } });
        Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "content": [{ "type": "text", "text": body.to_string() }] },
        }))
    }
}

/// One Bearer token (`mac-t3`) whose verified sessions land in a real [`StatusRuntime`].
#[derive(Clone)]
struct RecordingEnv {
    status: Arc<StatusRuntime>,
    clock: Arc<AtomicU64>,
}

impl SgpEnv for RecordingEnv {
    fn authenticate(&self, bearer_token: &str) -> Option<AgentClaims> {
        (bearer_token == TOKEN).then(|| AgentClaims {
            agent_id: IDENTITY.to_owned(),
            role: Role::Commit,
            repos: vec!["*".to_owned()],
            allow_paths: Vec::new(),
            deny_paths: Vec::new(),
            allow_protected: false,
        })
    }
    fn repo_backend(&self, repo_id: &str) -> Option<Arc<dyn SgpBackend>> {
        let backend: Arc<dyn SgpBackend> = Arc::new(StubBackend);
        (repo_id == REPO).then_some(backend)
    }
    fn now_ms(&self) -> u64 {
        self.clock.load(Ordering::Relaxed)
    }
    fn record_sgp_session(&self, seen: &SgpSessionSeen<'_>) {
        self.status.record_session_client(seen);
    }
}

/// `POST /v1/repos/demo/sgp` as the request middleware sees it: the bare token identity is
/// recorded (with its machine) BEFORE the SGP handler runs.
async fn post_sgp(app: &Router, status: &StatusRuntime, now_ms: u64, session: &str, body: &Value) {
    status.record_client(
        IDENTITY,
        REPO,
        Some("mac-studio".into()),
        Some("localhost".into()),
        now_ms,
    );
    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/v1/repos/{REPO}/sgp"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(SGP_SESSION_HEADER, session)
        .header(SGP_CLIENT_HEADER, "  claude-code ")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn three_sgp_sessions_on_one_token_are_three_live_agents_on_one_machine() {
    let status = Arc::new(StatusRuntime::new());
    let clock = Arc::new(AtomicU64::new(10 * LIVE_AGENT_WINDOW_MS));
    let app = router::<RecordingEnv>().with_state(RecordingEnv {
        status: status.clone(),
        clock: clock.clone(),
    });
    let now = || clock.load(Ordering::Relaxed);
    let sessions = ["sess-a", "sess-b", "sess-c"];
    let scoped = |s: &str| format!("sgp:{REPO}:{IDENTITY}:{s}");

    // Three distinct SGP sessions sharing one Bearer token; session 0 also attaches a tx label.
    for session in sessions {
        post_sgp(
            &app,
            &status,
            now(),
            session,
            &json!({ "steps": [{ "op": "head" }] }),
        )
        .await;
    }
    status.record_session_client(&SgpSessionSeen {
        repo_id: REPO,
        agent_id: IDENTITY,
        session_tag: &session_tag(&scoped(sessions[0])),
        client_name: Some("claude-code"),
        tx_label: Some("worker-a"),
        now_ms: now(),
    });

    let live = status.live_clients(REPO, now());
    assert_eq!(live.len(), 3, "{live:?}");
    assert!(live.contains(&"mac-t3/worker-a".to_owned()), "{live:?}");
    let short = &session_tag(&scoped(sessions[2]))[..6];
    assert!(
        live.contains(&format!("mac-t3/claude-code · {short}")),
        "{live:?}"
    );
    let leases = ["mac-t3/worker-a".to_owned(), IDENTITY.to_owned()];
    let active = merge_active_agents(&leases, &live);
    assert_eq!(active.len(), 3, "{active:?}");

    let recent = status.recent_clients(|_| true);
    assert_eq!(
        recent.len(),
        3,
        "the bare identity row folds into its sessions"
    );
    assert!(
        recent.iter().all(|row| row.agent_id == IDENTITY),
        "`agent_id` keeps meaning the Bearer identity"
    );
    let machines = connected_machines(&recent, now());
    assert_eq!(machines.len(), 1);
    assert_eq!(machines[0].machine, "mac-studio");
    assert_eq!(machines[0].agent_count, 3);
    assert_eq!(
        status.client_machine(IDENTITY, REPO).as_deref(),
        Some("mac-studio")
    );

    let exposed = json!({
        "recent_clients": recent,
        "connected_machines": machines,
        "active_agents": active,
    })
    .to_string();
    for raw in sessions {
        let scoped_id = scoped(raw);
        assert!(!exposed.contains(scoped_id.as_str()));
        assert!(exposed.contains(&format!("\"session_id\":\"{}\"", session_tag(&scoped_id))));
    }

    clock.fetch_add(LIVE_AGENT_WINDOW_MS + 1, Ordering::Relaxed);
    let live = status.live_clients(REPO, now());
    assert!(live.is_empty(), "{live:?}");
    assert!(merge_active_agents(&[], &live).is_empty());
    let machines = connected_machines(&status.recent_clients(|_| true), now());
    assert_eq!(machines.len(), 1);
    assert_eq!(machines[0].agent_count, 0);
}

#[test]
fn eight_sessions_sharing_a_token_count_as_eight_agents() {
    let status = StatusRuntime::new();
    let now_ms = 10 * LIVE_AGENT_WINDOW_MS;
    status.record_client(IDENTITY, REPO, Some("mac".into()), None, now_ms);
    let tags: Vec<String> = (0..8)
        .map(|i| session_tag(&format!("s1.raw-{i}")))
        .collect();
    for tag in &tags {
        status.record_session_client(&SgpSessionSeen {
            repo_id: REPO,
            agent_id: IDENTITY,
            session_tag: tag,
            client_name: Some("claude-code"),
            tx_label: None,
            now_ms,
        });
    }
    let live = status.live_clients(REPO, now_ms);
    assert_eq!(live.len(), 8, "{live:?}");
    assert_eq!(merge_active_agents(&[IDENTITY.to_owned()], &live).len(), 8);
    let machines = connected_machines(&status.recent_clients(|_| true), now_ms);
    assert_eq!((machines.len(), machines[0].agent_count), (1, 8));
    // Three name their tx alike: still three agents, and their shared lease is no fourth.
    for tag in &tags[..3] {
        status.record_session_client(&SgpSessionSeen {
            repo_id: REPO,
            agent_id: IDENTITY,
            session_tag: tag,
            client_name: None,
            tx_label: Some("worker"),
            now_ms,
        });
    }
    let live = status.live_clients(REPO, now_ms);
    assert_eq!(live.len(), 8, "{live:?}");
    let named = live
        .iter()
        .filter(|label| label.starts_with("mac-t3/worker · "))
        .count();
    assert_eq!(named, 3, "{live:?}");
    let leases = ["mac-t3/worker".to_owned(), IDENTITY.to_owned()];
    assert_eq!(merge_active_agents(&leases, &live).len(), 8);
    let machines = connected_machines(&status.recent_clients(|_| true), now_ms);
    assert_eq!(machines[0].agent_count, 8);
    // Plain REST traffic from another token with no sessions still counts once.
    status.record_client("codex", REPO, None, Some("10.0.0.9".into()), now_ms);
    assert_eq!(status.live_clients(REPO, now_ms).len(), 9);
}

#[test]
fn a_session_spanning_the_telemetry_upgrade_counts_once() {
    let raw = "s1.raw-upgrade";
    let legacy = sace_model::sha256_hex(raw.as_bytes());
    let tag = session_tag(raw);
    assert!(
        legacy.starts_with(&tag),
        "the tag is the legacy hash's prefix"
    );
    let event = |ts_ms: u64, session_id: String| MetricEvent {
        ts_ms,
        repo: REPO.to_owned(),
        session_id,
        agent_id: IDENTITY.to_owned(),
        client_name: None,
        tool: "head".to_owned(),
        ok: true,
        duration_ms: 1,
        request_bytes: 1,
        response_bytes: 1,
        truncated: false,
        error_code: None,
        branch: None,
        staged_symbols: None,
        test_command: None,
        test_passed: None,
        ..MetricEvent::default()
    };
    let events = [event(1_000, legacy), event(2_000, tag)];
    let status = summarize_telemetry(&events, 3_000, None, &|_| true);
    assert_eq!(
        (
            status.agent_count,
            status.identity_count,
            status.session_count
        ),
        (1, 1, 1)
    );
}

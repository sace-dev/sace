//! End-to-end HTTPS + multi-repo + 50-agent concurrent swarm stress tests for `sace-server`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test helper"
)]

use bytes::Bytes;
use http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use rustls::pki_types::{CertificateDer, ServerName};
use sace_server::{
    AppState, ServerConfig, auth, build_router, events, http_client, metrics, registry, tls,
    tx_store,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;
use tokio_stream::StreamExt as _;

/// Self-signed test PKI: one CA and one `localhost`/`127.0.0.1` server leaf signed by it.
struct TestPki {
    ca_der: CertificateDer<'static>,
    ca_pem: String,
    server_chain_pem: String,
    server_key_pem: String,
}

/// Mint a fresh `rcgen` CA + server certificate for one test server.
fn mint_pki() -> TestPki {
    let ca_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "sace-e2e test CA");
    ca_params.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
        rcgen::KeyUsagePurpose::DigitalSignature,
    ];
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);

    let leaf_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let mut leaf_params =
        rcgen::CertificateParams::new(vec!["localhost".to_string(), "127.0.0.1".to_string()])
            .unwrap();
    leaf_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "sace-server e2e");
    leaf_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

    TestPki {
        ca_der: ca_cert.der().clone(),
        ca_pem: ca_cert.pem(),
        server_chain_pem: format!("{}{}", leaf_cert.pem(), ca_cert.pem()),
        server_key_pem: leaf_key.serialize_pem(),
    }
}

/// Write the PKI as PEM files and load them through the server's real `tls::load_server_config`.
fn server_tls_config(pki: &TestPki, dir: &Path) -> Arc<rustls::ServerConfig> {
    let cert_pem = dir.join("server.crt.pem");
    let key_pem = dir.join("server.key.pem");
    std::fs::write(&cert_pem, &pki.server_chain_pem).unwrap();
    std::fs::write(&key_pem, &pki.server_key_pem).unwrap();
    tls::load_server_config(&tls::TlsConfig {
        cert_pem,
        key_pem,
        client_ca_pem: None,
        require_pq: false,
    })
    .unwrap()
}

/// Serve the router via the server's real `tls::serve_https` on `127.0.0.1:0`.
async fn serve_https(router: axum::Router, tls_cfg: Arc<rustls::ServerConfig>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        tls::serve_https(listener, tls_cfg, router, std::future::pending::<()>())
            .await
            .unwrap();
    });
    addr
}

/// A buffered HTTPS response.
#[derive(Debug)]
struct HttpResponse {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl HttpResponse {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// Minimal HTTPS/1.1 client that trusts ONLY the test CA (real certificate verification).
#[derive(Clone)]
struct HttpsClient {
    addr: SocketAddr,
    connector: TlsConnector,
}

impl HttpsClient {
    fn new(addr: SocketAddr, ca_der: &CertificateDer<'static>) -> Self {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca_der.clone()).unwrap();
        let provider = Arc::new(tls::default_crypto_provider());
        let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Self {
            addr,
            connector: TlsConnector::from(Arc::new(cfg)),
        }
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        headers: &[(&str, &str)],
        body: Option<&Value>,
    ) -> hyper::Response<hyper::body::Incoming> {
        let tcp = TcpStream::connect(self.addr).await.unwrap();
        tcp.set_nodelay(true).unwrap();
        let tls = self
            .connector
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(http::header::HOST, "localhost");
        if let Some(t) = token {
            builder = builder.header(http::header::AUTHORIZATION, format!("Bearer {t}"));
        }
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let payload = match body {
            Some(v) => {
                builder = builder.header(http::header::CONTENT_TYPE, "application/json");
                Bytes::from(serde_json::to_vec(v).unwrap())
            }
            None => Bytes::new(),
        };
        let req = builder.body(Full::new(payload)).unwrap();
        sender.send_request(req).await.unwrap()
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        token: Option<&str>,
        headers: &[(&str, &str)],
        body: Option<&Value>,
    ) -> HttpResponse {
        let resp = self.send(method, path, token, headers, body).await;
        let status = resp.status();
        let resp_headers = resp.headers().clone();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        HttpResponse {
            status,
            headers: resp_headers,
            body: bytes,
        }
    }

    async fn get(&self, path: &str, token: Option<&str>) -> HttpResponse {
        self.request(Method::GET, path, token, &[], None).await
    }
}

/// Read SSE `data:` payloads from a streaming body until `want` events arrive or `deadline` passes.
async fn read_sse_events(
    resp: hyper::Response<hyper::body::Incoming>,
    want: usize,
    deadline: Duration,
) -> Vec<Value> {
    let mut body = resp.into_body();
    let mut buf = String::new();
    let mut events = Vec::new();
    let _ = tokio::time::timeout(deadline, async {
        while events.len() < want {
            let Some(Ok(frame)) = body.frame().await else {
                break;
            };
            let Ok(data) = frame.into_data() else {
                continue;
            };
            buf.push_str(&String::from_utf8_lossy(&data));
            while let Some(idx) = buf.find("\n\n") {
                let block: String = buf.drain(..idx + 2).collect();
                let payload: Vec<&str> = block
                    .lines()
                    .filter_map(|l| l.strip_prefix("data:"))
                    .map(str::trim_start)
                    .collect();
                if !payload.is_empty()
                    && let Ok(v) = serde_json::from_str::<Value>(&payload.join("\n"))
                {
                    events.push(v);
                }
            }
        }
    })
    .await;
    events
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn https_healthz_and_metrics_over_rcgen_tls() {
    let server = boot_server("health", &[]).await;
    let client = &server.client;
    let health = client.get("/healthz", None).await;
    assert_eq!(health.status, StatusCode::OK, "{}", health.text());
    assert_eq!(health.json()["ok"], json!(true));
    let scrape = client.get("/metrics", None).await;
    assert_eq!(scrape.status, StatusCode::OK);
    assert!(
        scrape.text().contains("sace_requests_total"),
        "{}",
        scrape.text()
    );
    assert!(server.dir.is_dir());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn https_rejects_clients_that_do_not_trust_the_ca() {
    let server = boot_server("untrusted", &[]).await;
    let client = &server.client;
    let rogue = mint_pki();
    let untrusting = HttpsClient::new(client.addr, &rogue.ca_der);
    let tcp = TcpStream::connect(untrusting.addr).await.unwrap();
    let handshake = untrusting
        .connector
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await;
    assert!(handshake.is_err(), "TLS must fail against an unknown CA");
}

/// Fresh per-test scratch directory under the OS temp dir (no `tempfile` dev-dependency).
fn scratch_dir(tag: &str) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("sace-e2e-{}-{tag}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// One booted `sace-server` behind real rcgen HTTPS plus the state handles tests poke directly.
struct TestServer {
    client: HttpsClient,
    state: AppState,
    dir: PathBuf,
    ca_pem_path: PathBuf,
}

impl TestServer {
    /// Mint a scoped bearer token straight from the server's token store.
    fn token(&self, agent_id: &str, role: auth::Role, repos: &[&str]) -> String {
        self.state
            .auth
            .mint_token(
                agent_id,
                role,
                repos.iter().map(|r| (*r).to_string()).collect(),
            )
            .unwrap()
            .token
    }

    /// Open (or reuse) the registry handle of `repo_id`.
    fn repo(&self, repo_id: &str) -> Arc<registry::RepoHandle> {
        self.state.registry.open_or_get(repo_id).unwrap()
    }

    /// Open a direct SGP HTTP session on `repo_id` with `token`.
    async fn sgp(&self, repo_id: &str, token: &str) -> SgpClient {
        SgpClient::connect(&self.client, repo_id, token)
            .await
            .unwrap()
    }
}

/// Boot the full router (real registry with one imported Python repo per `repos` entry) behind
/// the server's real TLS listener on `127.0.0.1:0`.
async fn boot_server(tag: &str, repos: &[&str]) -> TestServer {
    boot_server_with(tag, repos, false, |_| {}).await
}

/// [`boot_server`]; with `file_tokens`, the token store is backed by `<data>/tokens.json`
/// exactly like `serve` (so out-of-process `token create/revoke` edits can be live-reloaded).
async fn boot_server_with(
    tag: &str,
    repos: &[&str],
    file_tokens: bool,
    tune: impl FnOnce(&mut registry::RegistryConfig),
) -> TestServer {
    boot_server_on_clock(
        tag,
        repos,
        file_tokens,
        tune,
        Arc::new(sace_sgp::SystemClock),
    )
    .await
}

/// [`boot_server_with`] on an injected `clock`: the registry, durable leases, SGP lease
/// checks and [`sace_server::maintenance_tick`] all read it, so lease tests advance a
/// `SimClock` instead of racing wall-clock sleeps against server latency.
async fn boot_server_on_clock(
    tag: &str,
    repos: &[&str],
    file_tokens: bool,
    tune: impl FnOnce(&mut registry::RegistryConfig),
    clock: Arc<dyn sace_engine::Clock>,
) -> TestServer {
    let dir = scratch_dir(tag);
    let mut config = registry::RegistryConfig::new(dir.join("data"));
    config.compiler.max_workers = 1;
    tune(&mut config);
    let registry = registry::RepoRegistry::open(config, clock).unwrap();
    for repo_id in repos {
        let root = dir.join("src").join(repo_id);
        write_fixture_repo(&root);
        registry
            .import_repo_with_adapters(repo_id, &root, "seed", python_adapters())
            .unwrap();
    }
    let state = AppState::new(
        ServerConfig {
            data_dir: dir.join("data"),
            ..ServerConfig::default()
        },
        Arc::new(if file_tokens {
            auth::TokenStore::load_from_file(dir.join("data").join("tokens.json")).unwrap()
        } else {
            auth::TokenStore::new()
        }),
        Arc::new(registry),
        Arc::new(metrics::ServerMetrics::new()),
    );
    let pki = mint_pki();
    let ca_pem_path = dir.join("ca.pem");
    std::fs::write(&ca_pem_path, &pki.ca_pem).unwrap();
    let addr = serve_https(build_router(state.clone()), server_tls_config(&pki, &dir)).await;
    TestServer {
        client: HttpsClient::new(addr, &pki.ca_der),
        state,
        dir,
        ca_pem_path,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn auth_rbac_over_https_401_403_and_scoped_success() {
    let server = boot_server("auth", &[]).await;
    let client = &server.client;
    // Both repos carry history so 404 (unknown repo) never masks an auth decision.
    server
        .state
        .events
        .publish("repo-a", events::RepoEvent::commit("c-a1", "seed", vec![]));
    server
        .state
        .events
        .publish("repo-b", events::RepoEvent::commit("c-b1", "seed", vec![]));
    let scoped_a = server.token("agent-scoped-a", auth::Role::Commit, &["repo-a"]);
    let reader_all = server.token("agent-reader", auth::Role::Read, &[auth::ALL_REPOS]);

    let unauth = client
        .get("/v1/repos/repo-a/events?since_seq=0", None)
        .await;
    assert_eq!(unauth.status, StatusCode::UNAUTHORIZED, "{}", unauth.text());
    assert!(unauth.headers.contains_key(http::header::WWW_AUTHENTICATE));
    assert_eq!(unauth.json()["error"], json!("unauthorized"));

    let forged = client
        .get(
            "/v1/repos/repo-a/events?since_seq=0",
            Some("sace_tok_deadbeef"),
        )
        .await;
    assert_eq!(forged.status, StatusCode::UNAUTHORIZED, "{}", forged.text());

    let cross_repo = client
        .get("/v1/repos/repo-b/events?since_seq=0", Some(&scoped_a))
        .await;
    assert_eq!(
        cross_repo.status,
        StatusCode::FORBIDDEN,
        "{}",
        cross_repo.text()
    );
    assert_eq!(cross_repo.json()["error"], json!("forbidden"));

    let unknown_repo = client
        .get("/v1/repos/repo-zzz/events?since_seq=0", Some(&reader_all))
        .await;
    assert_eq!(unknown_repo.status, StatusCode::NOT_FOUND);

    for token in [&scoped_a, &reader_all] {
        let ok = client
            .send(
                Method::GET,
                "/v1/repos/repo-a/events?since_seq=0",
                Some(token),
                &[],
                None,
            )
            .await;
        assert_eq!(ok.status(), StatusCode::OK);
        let events = read_sse_events(ok, 1, Duration::from_secs(5)).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["commit_id"], json!("c-a1"));
        assert_eq!(events[0]["repo_id"], json!("repo-a"));
    }

    // Revocation takes effect immediately for subsequent requests.
    let record = server
        .state
        .auth
        .list_tokens()
        .into_iter()
        .find(|r| r.agent_id == "agent-scoped-a")
        .unwrap();
    assert!(server.state.auth.revoke_token(&record.token_id).unwrap());
    let revoked = client
        .get("/v1/repos/repo-a/events?since_seq=0", Some(&scoped_a))
        .await;
    assert_eq!(
        revoked.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        revoked.text()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn sse_replay_and_live_fanout_to_fifty_https_subscribers_in_order() {
    const SUBSCRIBERS: usize = 50;
    const BACKLOG: u64 = 20;
    const LIVE: u64 = 30;
    let server = Arc::new(boot_server("sse", &[]).await);
    for i in 1..=BACKLOG {
        server.state.events.publish(
            "repo-a",
            events::RepoEvent::commit(
                format!("c{i}"),
                format!("agent-{}", i % 5),
                vec![format!("sym_{i}")],
            ),
        );
    }
    let mut tasks = Vec::new();
    for n in 0..SUBSCRIBERS {
        let server = Arc::clone(&server);
        let token = server.token(&format!("vm-reader-{n}"), auth::Role::Read, &["repo-a"]);
        tasks.push(tokio::spawn(async move {
            let resp = server
                .client
                .send(
                    Method::GET,
                    "/v1/repos/repo-a/events?since_seq=0",
                    Some(&token),
                    &[],
                    None,
                )
                .await;
            assert_eq!(resp.status(), StatusCode::OK);
            read_sse_events(
                resp,
                usize::try_from(BACKLOG + LIVE).unwrap(),
                Duration::from_secs(20),
            )
            .await
        }));
    }
    // Wait until every subscriber is attached live, then publish the live tail.
    let bus = server.state.events.bus("repo-a");
    tokio::time::timeout(Duration::from_secs(20), async {
        while bus.subscriber_count() < SUBSCRIBERS {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("all SSE subscribers attach");
    for i in BACKLOG + 1..=BACKLOG + LIVE {
        server.state.events.publish(
            "repo-a",
            events::RepoEvent::commit(format!("c{i}"), "agent-live", vec![format!("sym_{i}")]),
        );
    }
    let want: Vec<u64> = (1..=BACKLOG + LIVE).collect();
    for task in tasks {
        let events = task.await.unwrap();
        let seqs: Vec<u64> = events.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
        assert_eq!(
            seqs, want,
            "every subscriber sees every seq exactly once, in order"
        );
        for e in &events {
            assert_eq!(e["commit_id"], json!(format!("c{}", e["seq"])));
        }
    }

    // Last-Event-ID resume beats ?since_seq and replays only the tail.
    let token = server.token("vm-resume", auth::Role::Read, &["repo-a"]);
    let resp = server
        .client
        .send(
            Method::GET,
            "/v1/repos/repo-a/events?since_seq=0",
            Some(&token),
            &[("last-event-id", "45")],
            None,
        )
        .await;
    let tail = read_sse_events(resp, 5, Duration::from_secs(5)).await;
    let seqs: Vec<u64> = tail.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, vec![46, 47, 48, 49, 50]);
}

/// Number of independent `sym_NN` functions in each fixture repo's `app.py`.
const FIXTURE_SYMBOLS: usize = 20;

/// The repo's real Python adapter sidecar (`adapters/py`), used for import, analysis and commits.
fn python_adapters() -> Vec<(String, Vec<String>)> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters/py/sace_adapter_py.py");
    vec![(
        "python".to_string(),
        vec![
            sace_host::resolve_python(None)
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            "-B".to_string(),
            script.display().to_string(),
        ],
    )]
}

/// Write a fixture Python repo: `app.py` (`sym_00..`, plus `total()` calling all of them) and
/// an unrelated `util.py` (so delta bundles can prove they ship ONLY edited files).
fn write_fixture_repo(root: &Path) {
    std::fs::create_dir_all(root).unwrap();
    let mut app = String::new();
    for i in 0..FIXTURE_SYMBOLS {
        write!(app, "def sym_{i:02}():\n    return {i}\n\n\n").unwrap();
    }
    let calls: Vec<String> = (0..FIXTURE_SYMBOLS)
        .map(|i| format!("sym_{i:02}()"))
        .collect();
    write!(app, "def total():\n    return {}\n", calls.join(" + ")).unwrap();
    std::fs::write(root.join("app.py"), app).unwrap();
    std::fs::write(root.join("util.py"), "def helper():\n    return 1\n").unwrap();
}

/// One direct SGP HTTP client (`POST /v1/repos/{repo}/sgp`) of one Bearer-token agent.
/// Translates both direct `"sgp"` pipelines and single-operation helper calls into direct SGP
/// HTTP requests with `X-Sace-Session` and optional `Idempotency-Key` headers.
struct SgpClient {
    client: HttpsClient,
    repo_id: String,
    path: String,
    token: String,
    session_id: String,
    next_id: AtomicU64,
}

impl SgpClient {
    async fn connect(
        client: &HttpsClient,
        repo_id: &str,
        token: &str,
    ) -> Result<Self, HttpResponse> {
        static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);
        let path = format!("/v1/repos/{repo_id}/sgp");
        let client_session = format!(
            "sess-{repo_id}-{}",
            NEXT_SESSION.fetch_add(1, Ordering::Relaxed)
        );
        let probe = json!({ "steps": [{ "op": "head" }] });
        let resp = client
            .request(
                Method::POST,
                &path,
                Some(token),
                &[("x-sace-session", client_session.as_str())],
                Some(&probe),
            )
            .await;
        if resp.status != StatusCode::OK {
            return Err(resp);
        }
        let session_id = resp
            .headers
            .get("x-sace-session")
            .and_then(|v| v.to_str().ok())
            .map(ToString::to_string)
            .unwrap_or(client_session);
        Ok(Self {
            client: client.clone(),
            repo_id: repo_id.to_string(),
            path,
            token: token.to_string(),
            session_id,
            next_id: AtomicU64::new(1),
        })
    }

    async fn post(&self, body: &Value, idempotency_key: Option<&str>) -> HttpResponse {
        let mut headers = vec![("x-sace-session", self.session_id.as_str())];
        if let Some(key) = idempotency_key {
            headers.push(("idempotency-key", key));
        }
        self.client
            .request(
                Method::POST,
                &self.path,
                Some(&self.token),
                &headers,
                Some(body),
            )
            .await
    }

    fn build_sgp_request(tool: &str, arguments: &Value) -> Value {
        if tool == "sgp" {
            return arguments.clone();
        }
        let mut tx = serde_json::Map::new();
        tx.insert("keep_tx_on_error".into(), json!(true));
        if let Some(id) = arguments.get("tx_id") {
            tx.insert("tx_id".into(), id.clone());
        }
        if let Some(r) = arguments.get("ref") {
            tx.insert("ref".into(), r.clone());
        }
        if let Some(i) = arguments.get("intent") {
            tx.insert("intent".into(), i.clone());
        }
        if let Some(l) = arguments.get("lease_ms") {
            tx.insert("lease_ms".into(), l.clone());
        }
        let has_tx_fields = arguments.get("tx_id").is_some()
            || arguments.get("ref").is_some()
            || arguments.get("intent").is_some()
            || arguments.get("lease_ms").is_some();

        match tool {
            "begin_tx" => {
                tx.entry("ref").or_insert_with(|| json!("main"));
                // Force a real tx creation with `rebase` (a no-op on a fresh tx at HEAD, zero adapter calls).
                let mut body = json!({ "tx": tx, "steps": [{ "op": "rebase" }] });
                if let Some(sub) = arguments.get("agent_id") {
                    body["client_name"] = sub.clone();
                }
                body
            }
            "head" => {
                let mut step = json!({ "op": "head" });
                if let Some(r) = arguments.get("ref") {
                    step["ref"] = r.clone();
                }
                json!({ "steps": [step] })
            }
            "list_containers" => {
                let mut step = json!({ "op": "list" });
                for k in ["prefix", "language", "ref", "limit"] {
                    if let Some(v) = arguments.get(k) {
                        step[k] = v.clone();
                    }
                }
                if arguments.get("tx_id").is_some() {
                    json!({ "tx": tx, "steps": [step] })
                } else {
                    json!({ "steps": [step] })
                }
            }
            "read_container" => {
                let mut step = json!({
                    "op": "read",
                    "scope": "file",
                });
                if let Some(paths) = arguments.get("paths") {
                    step["targets"] = paths.clone();
                } else {
                    step["target"] = arguments["path"].clone();
                }
                if let Some(b) = arguments.get("bodies") {
                    step["bodies"] = b.clone();
                }
                if let Some(m) = arguments.get("max_bytes") {
                    step["max_bytes"] = m.clone();
                }
                if arguments.get("tx_id").is_some() {
                    json!({ "tx": tx, "steps": [step] })
                } else {
                    json!({ "steps": [step] })
                }
            }
            "read_symbol" => {
                let mut step = json!({
                    "op": "read",
                    "scope": "symbol",
                    "target": arguments["symbol_id"],
                    "bodies": true,
                });
                if let Some(r) = arguments.get("ref") {
                    step["ref"] = r.clone();
                }
                if arguments.get("tx_id").is_some() {
                    json!({ "tx": tx, "steps": [step] })
                } else {
                    json!({ "steps": [step] })
                }
            }
            "search_symbols" => {
                let mut step = json!({ "op": "search" });
                for k in ["query", "queries", "kind", "path_prefix", "limit", "ref"] {
                    if let Some(v) = arguments.get(k) {
                        step[k] = v.clone();
                    }
                }
                json!({ "steps": [step] })
            }
            "grep_graph" => {
                let mut step = json!({ "op": "grep" });
                for k in [
                    "pattern",
                    "patterns",
                    "path_prefix",
                    "kind",
                    "limit",
                    "max_matches_per_pattern",
                    "ref",
                    "case_insensitive",
                    "fixed_strings",
                ] {
                    if let Some(v) = arguments.get(k) {
                        step[k] = v.clone();
                    }
                }
                json!({ "steps": [step] })
            }
            "callers" => {
                let mut step = json!({ "op": "callers" });
                for k in ["symbol_id", "symbol_ids", "target", "ref", "limit"] {
                    if let Some(v) = arguments.get(k) {
                        step[k] = v.clone();
                    }
                }
                json!({ "steps": [step] })
            }
            "read_neighborhood" => {
                let mut step = json!({ "op": "neighborhood" });
                if let Some(t) = arguments
                    .get("target")
                    .or_else(|| arguments.get("symbol_id"))
                {
                    step["target"] = t.clone();
                }
                for k in ["depth", "ref", "bodies", "max_bytes"] {
                    if let Some(v) = arguments.get(k) {
                        step[k] = v.clone();
                    }
                }
                json!({ "steps": [step] })
            }
            "list_branches" => json!({ "steps": [{ "op": "branch", "action": "list" }] }),
            "create_branch" => {
                let mut step =
                    json!({ "op": "branch", "action": "create", "name": arguments["name"] });
                let from_ref = arguments
                    .get("from_ref")
                    .or_else(|| arguments.get("from"))
                    .cloned()
                    .unwrap_or_else(|| json!("main"));
                step["from_ref"] = from_ref;
                json!({ "steps": [step] })
            }
            "diff_refs" => {
                let mut step = json!({ "op": "diff" });
                for k in [
                    "from",
                    "to",
                    "from_ref",
                    "to_ref",
                    "commit_id",
                    "path_prefix",
                    "include_diff",
                ] {
                    if let Some(v) = arguments.get(k) {
                        step[k] = v.clone();
                    }
                }
                json!({ "steps": [step] })
            }
            "write_symbol" => {
                tx.insert("validate".into(), json!(true));
                let mut step = json!({
                    "op": "edit",
                    "target": arguments["symbol_id"],
                    "body": arguments["body"],
                });
                if let Some(s) = arguments.get("caller_policy_scope") {
                    step["caller_policy_scope"] = s.clone();
                }
                json!({ "tx": tx, "steps": [step] })
            }
            "replace_in_symbol" => {
                let step = json!({
                    "op": "edit",
                    "target": arguments["symbol_id"],
                    "old": arguments["old"],
                    "new": arguments["new"],
                });
                json!({ "tx": tx, "steps": [step] })
            }
            "commit" => {
                let mut step = json!({ "op": "commit" });
                if let Some(m) = arguments.get("message") {
                    step["message"] = m.clone();
                }
                if let Some(a) = arguments.get("agent_id") {
                    step["agent_id"] = a.clone();
                }
                json!({ "tx": tx, "steps": [step] })
            }
            "rebase_tx" => json!({ "tx": tx, "steps": [{ "op": "rebase" }] }),
            "abort" => json!({ "tx": tx, "steps": [{ "op": "abort" }] }),
            "preview_tx" => json!({ "tx": tx, "steps": [{ "op": "preview" }] }),
            "diff_tx" => json!({ "tx": tx, "steps": [{ "op": "diff" }] }),
            "run_tests" => {
                let mut step = json!({ "op": "test" });
                for k in ["command", "args", "timeout_ms", "projection", "cwd", "env"] {
                    if let Some(v) = arguments.get(k) {
                        step[k] = v.clone();
                    }
                }
                if has_tx_fields {
                    json!({ "tx": tx, "steps": [step] })
                } else {
                    json!({ "steps": [step] })
                }
            }
            "export_git" => {
                let mut step = json!({ "op": "export_git" });
                for k in ["out_dir", "ref", "surgical", "base_ref"] {
                    if let Some(v) = arguments.get(k) {
                        step[k] = v.clone();
                    }
                }
                json!({ "steps": [step] })
            }
            "move_containers" => {
                let mut step = json!({ "op": "move", "moves": arguments["moves"] });
                if let Some(d) = arguments.get("dry_run") {
                    step["dry_run"] = d.clone();
                }
                json!({ "tx": tx, "steps": [step] })
            }
            other => panic!("unexpected legacy tool in server_e2e: {other} ({arguments})"),
        }
    }

    fn normalize_envelope(tool: &str, _arguments: &Value, body: Value) -> Value {
        if tool == "sgp" {
            return body;
        }
        if body.get("error").is_some() && body.get("ok") != Some(&json!(true)) {
            return body;
        }
        let ok = body.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let warnings = body.get("warnings").cloned().unwrap_or(json!({}));
        let res = body.get("result").cloned().unwrap_or(Value::Null);
        if !ok {
            // Preserve step error details while keeping top-level ok=false.
            let mut out = res.clone();
            if let Some(err) = res.get("error").and_then(Value::as_object)
                && let Some(obj) = out.as_object_mut()
            {
                for (k, v) in err {
                    obj.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
            return json!({ "ok": false, "warnings": warnings, "result": out });
        }
        let step_res = res
            .get("steps")
            .and_then(Value::as_array)
            .and_then(|s| s.first())
            .and_then(|s| s.get("result"))
            .cloned()
            .unwrap_or(Value::Null);
        let mut out = match tool {
            "begin_tx" => {
                let mut m = serde_json::Map::new();
                if let Some(id) = res.get("tx_id") {
                    m.insert("tx_id".into(), id.clone());
                }
                if let Some(sib) = res.get("active_siblings") {
                    m.insert("active_siblings".into(), sib.clone());
                }
                if let Some(lease) = res.get("lease") {
                    m.insert("lease".into(), lease.clone());
                }
                Value::Object(m)
            }
            "read_symbol" => {
                if let Some(first) = step_res.pointer("/symbols/0") {
                    first.clone()
                } else if step_res.get("symbol").is_some() {
                    step_res
                } else {
                    json!({ "symbol": step_res })
                }
            }
            "rebase_tx" => {
                let mut m = step_res.as_object().cloned().unwrap_or_default();
                if let Some(sib) = res.get("active_siblings") {
                    m.insert("active_siblings".into(), sib.clone());
                }
                if let Some(lease) = res.get("lease") {
                    m.insert("lease".into(), lease.clone());
                }
                Value::Object(m)
            }
            _ => step_res,
        };
        if let Some(sib) = res.get("active_siblings")
            && let Some(obj) = out.as_object_mut()
        {
            obj.entry("active_siblings").or_insert_with(|| sib.clone());
        }
        json!({ "ok": true, "warnings": warnings, "result": out })
    }

    /// Raw direct SGP POST: the HTTP response and its parsed JSON body.
    async fn call_raw(
        &self,
        tool: &str,
        arguments: &Value,
        idempotency_key: Option<&str>,
    ) -> (HttpResponse, Value) {
        let _ = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = Self::build_sgp_request(tool, arguments);
        let resp = self.post(&req, idempotency_key).await;
        let body = if resp.body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&resp.body).unwrap_or_else(|e| {
                panic!(
                    "sgp reply is not JSON ({e}): {} {}",
                    resp.status,
                    resp.text()
                )
            })
        };
        (resp, body)
    }

    /// SGP call that must succeed at HTTP 200; returns the normalized envelope `{ ok, warnings, result }`.
    async fn tool(&self, tool: &str, arguments: Value) -> Value {
        let (resp, body) = self.call_raw(tool, &arguments, None).await;
        assert_eq!(resp.status, StatusCode::OK, "{tool}: {}", resp.text());
        Self::normalize_envelope(tool, &arguments, body)
    }

    /// SGP call whose result must be `ok`; returns `result`.
    async fn ok(&self, tool: &str, arguments: Value) -> Value {
        let envelope = self.tool(tool, arguments).await;
        assert_eq!(envelope["ok"], json!(true), "{tool} failed: {envelope}");
        envelope["result"].clone()
    }
}

/// Normalize an SGP HTTP reply body into `{ ok, warnings, result }` for tests calling `call_raw`.
fn tool_envelope(body: &Value) -> Value {
    if let Some(error) = body.get("error")
        && body.get("ok") != Some(&json!(true))
    {
        return json!({ "ok": false, "rpc_error": error, "error": error });
    }
    if let Some(step) = body
        .pointer("/result/steps/0/result")
        .filter(|_| body.get("ok") == Some(&json!(true)))
    {
        return json!({
            "ok": true,
            "warnings": body.get("warnings").cloned().unwrap_or(json!({})),
            "result": step.clone(),
        });
    }
    body.clone()
}

/// `display name -> symbol_id` of the live symbols in `path` at `main`.
async fn symbol_ids(sgp: &SgpClient, path: &str) -> BTreeMap<String, String> {
    let outline = sgp.ok("read_container", json!({ "path": path })).await;
    outline["outline"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| {
            (
                o["name"].as_str().unwrap().to_string(),
                o["symbol_id"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// Commit id currently at `main`.
async fn head_commit(sgp: &SgpClient) -> String {
    sgp.ok("head", json!({})).await["commit_id"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Every commit on `main`, newest first (via REST `GET /v1/repos/{repo}/commits`).
async fn log_commits(sgp: &SgpClient) -> Vec<Value> {
    let url = format!("/v1/repos/{}/commits?limit=200", sgp.repo_id);
    let resp = sgp.client.get(&url, Some(&sgp.token)).await;
    assert_eq!(resp.status, StatusCode::OK, "log_commits: {}", resp.text());
    let body = resp.json();
    body.pointer("/result/commits")
        .or_else(|| body.get("commits"))
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("log_commits shape: {body}"))
        .clone()
}

/// Begin → `edit` → `commit`, rebasing and retrying on a concurrent-commit conflict.
/// Returns the successful commit result.
async fn commit_symbol_edit(sgp: &SgpClient, symbol_id: &str, body: &str, message: &str) -> Value {
    for _attempt in 0..8 {
        let tx_id = sgp.ok("begin_tx", json!({})).await["tx_id"].clone();
        sgp.ok(
            "write_symbol",
            json!({ "tx_id": tx_id, "symbol_id": symbol_id, "body": body }),
        )
        .await;
        let commit = sgp
            .tool("commit", json!({ "tx_id": tx_id, "message": message }))
            .await;
        if commit["ok"] == json!(true) {
            return commit["result"].clone();
        }
        // A surviving tx can be rebased onto the new HEAD and committed again.
        let rebased = sgp.tool("rebase_tx", json!({ "tx_id": tx_id })).await;
        if rebased["ok"] == json!(true) {
            let retry = sgp
                .tool("commit", json!({ "tx_id": tx_id, "message": message }))
                .await;
            if retry["ok"] == json!(true) {
                return retry["result"].clone();
            }
        }
        let _ = sgp.tool("abort", json!({ "tx_id": tx_id })).await;
    }
    panic!("commit of {symbol_id} never succeeded");
}

/// Body of `sym_NN` returning `value`.
fn sym_body(i: usize, value: usize) -> String {
    format!("def sym_{i:02}():\n    return {value}\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sgp_auth_rbac_over_https_and_verified_commit_attribution() {
    let server = boot_server("sgp-auth", &["repo-a", "repo-b"]).await;
    let reader = server.token("vm-reader", auth::Role::Read, &["repo-a"]);
    let scoped_a = server.token("vm-scoped-a", auth::Role::Commit, &["repo-a"]);
    let alice = server.token("vm-alice", auth::Role::Commit, &["repo-a", "repo-b"]);

    // Unauthenticated -> 401 (before any session exists).
    let anon = SgpClient::connect(&server.client, "repo-a", "")
        .await
        .err()
        .unwrap();
    assert_eq!(anon.status, StatusCode::UNAUTHORIZED, "{}", anon.text());
    let forged = SgpClient::connect(&server.client, "repo-a", "sace_tok_00")
        .await
        .err()
        .unwrap();
    assert_eq!(forged.status, StatusCode::UNAUTHORIZED, "{}", forged.text());

    // Token scoped to repo-a cannot touch repo-b -> 403.
    let cross = SgpClient::connect(&server.client, "repo-b", &scoped_a)
        .await
        .err()
        .unwrap();
    assert_eq!(cross.status, StatusCode::FORBIDDEN, "{}", cross.text());

    // Read-only token may read but not open a write tx -> 403.
    let ro = server.sgp("repo-a", &reader).await;
    let head_before = head_commit(&ro).await;
    let (denied, rpc) = ro.call_raw("begin_tx", &json!({}), None).await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN, "{}", denied.text());
    assert!(
        rpc.get("error").is_some() || rpc.pointer("/result/error").is_some(),
        "{rpc}"
    );
    let (denied_commit, _) = ro
        .call_raw(
            "commit",
            &json!({ "tx_id": 1, "message": "read-only" }),
            None,
        )
        .await;
    assert_eq!(
        denied_commit.status,
        StatusCode::FORBIDDEN,
        "{}",
        denied_commit.text()
    );

    // Valid token: commit is attributed to the Bearer identity, never the spoofed client name
    // or a client-supplied begin_tx agent_id.
    let sgp = server.sgp("repo-a", &alice).await;
    let ids = symbol_ids(&sgp, "app.py").await;
    let tx_id = sgp.ok("begin_tx", json!({ "agent_id": "mallory" })).await["tx_id"].clone();
    sgp.ok(
        "write_symbol",
        json!({ "tx_id": tx_id, "symbol_id": ids["sym_01"], "body": sym_body(1, 101) }),
    )
    .await;
    let commit = sgp
        .ok(
            "commit",
            json!({ "tx_id": tx_id, "message": "alice edits sym_01" }),
        )
        .await;
    assert_eq!(commit["agent_id"], json!("vm-alice"), "{commit}");
    // Another agent cannot drive alice's (now released) tx id, nor read through repo-b scope.
    let log = log_commits(&ro).await;
    assert_eq!(log[0]["commit_id"], commit["commit_id"]);
    assert_eq!(log[0]["agent_id"], json!("vm-alice"));
    assert_eq!(log[0]["parents"][0], json!(head_before));
    // The REST view agrees (same verified agent_id).
    let rest = server
        .client
        .get("/v1/repos/repo-a/commits?limit=5", Some(&reader))
        .await;
    assert_eq!(rest.status, StatusCode::OK, "{}", rest.text());
    assert!(rest.text().contains("vm-alice"), "{}", rest.text());
    assert!(!rest.text().contains("mallory") && !rest.text().contains("spoofed-client-name"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
async fn fifty_client_https_swarm_reads_and_same_file_commits_lose_nothing() {
    const READERS: usize = 35;
    const WRITERS: usize = 15;
    let server = Arc::new(boot_server("swarm", &["repo-a"]).await);
    let admin = server.token("swarm-admin", auth::Role::Read, &["repo-a"]);
    let observer = server.sgp("repo-a", &admin).await;
    let ids = Arc::new(symbol_ids(&observer, "app.py").await);
    let total_id = ids["total"].clone();
    let head_before = head_commit(&observer).await;
    let done = Arc::new(AtomicBool::new(false));
    let overlapping_reads = Arc::new(AtomicU64::new(0));
    // Every writer stages on the SAME pre-swarm HEAD before any of them commits.
    let staged = Arc::new(tokio::sync::Barrier::new(WRITERS));

    // 15 writers, each its own VM identity, all editing DIFFERENT symbols of the SAME file.
    let mut writers = Vec::new();
    for w in 0..WRITERS {
        let (server, ids, staged) = (Arc::clone(&server), Arc::clone(&ids), Arc::clone(&staged));
        writers.push(tokio::spawn(async move {
            let agent = format!("vm-writer-{w:02}");
            let token = server.token(&agent, auth::Role::Commit, &["repo-a"]);
            let sgp = server.sgp("repo-a", &token).await;
            let sid = ids[&format!("sym_{w:02}")].clone();
            let body = sym_body(w, 1000 + w);
            let tx_id = sgp.ok("begin_tx", json!({})).await["tx_id"].clone();
            sgp.ok(
                "write_symbol",
                json!({ "tx_id": tx_id, "symbol_id": sid, "body": body }),
            )
            .await;
            staged.wait().await;
            let (result, landed) =
                land_staged(&sgp, &tx_id, &sid, &body, &format!("{agent} edit")).await;
            assert_eq!(result["agent_id"], json!(agent), "{result}");
            (result["commit_id"].as_str().unwrap().to_string(), landed)
        }));
    }

    // 35 readers hammering REST /head, /search and /callers until every writer landed.
    let mut readers = Vec::new();
    for r in 0..READERS {
        let (server, done, total_id) = (Arc::clone(&server), Arc::clone(&done), total_id.clone());
        let overlapping_reads = Arc::clone(&overlapping_reads);
        let sym_00 = ids["sym_00"].clone();
        readers.push(tokio::spawn(async move {
            let token = server.token(&format!("vm-reader-{r:02}"), auth::Role::Read, &["repo-a"]);
            let paths = [
                "/v1/repos/repo-a/head".to_string(),
                "/v1/repos/repo-a/search?q=sym_0&mode=exact".to_string(),
                format!("/v1/repos/repo-a/callers/{sym_00}"),
            ];
            let mut statuses: BTreeMap<u16, usize> = BTreeMap::new();
            let mut rounds = 0_usize;
            while rounds < 2 || !done.load(Ordering::Acquire) {
                for path in &paths {
                    let resp = server.client.get(path, Some(&token)).await;
                    *statuses.entry(resp.status.as_u16()).or_default() += 1;
                    assert!(
                        !resp.status.is_server_error(),
                        "reader {r} got {} on {path}: {}",
                        resp.status,
                        resp.text()
                    );
                    assert_eq!(resp.status, StatusCode::OK, "{path}: {}", resp.text());
                    if !done.load(Ordering::Acquire) {
                        overlapping_reads.fetch_add(1, Ordering::Relaxed);
                    }
                }
                rounds += 1;
            }
            // Callers of sym_00 always include total() (the edge never disappears mid-swarm).
            let callers = server.client.get(&paths[2], Some(&token)).await;
            assert!(callers.text().contains(&total_id), "{}", callers.text());
            statuses
        }));
    }

    let mut commit_ids = BTreeSet::new();
    let mut landed_by: BTreeMap<Landed, usize> = BTreeMap::new();
    for w in writers {
        let (commit_id, landed) = w.await.unwrap();
        assert!(commit_ids.insert(commit_id), "duplicate commit id");
        *landed_by.entry(landed).or_default() += 1;
    }
    done.store(true, Ordering::Release);
    eprintln!("swarm: 15 stale-base commits landed as {landed_by:?}");
    // Orthogonal symbol writes on a stale base must merge in Phase 2 with no rebase or retry.
    assert_eq!(landed_by, BTreeMap::from([(Landed::Direct, WRITERS)]));
    let mut reads = 0;
    for r in readers {
        let statuses = r.await.unwrap();
        assert_eq!(statuses.keys().copied().collect::<Vec<_>>(), vec![200]);
        reads += statuses.values().sum::<usize>();
    }
    assert!(reads >= READERS * 6, "readers issued {reads} requests");
    let overlapping = overlapping_reads.load(Ordering::Relaxed);
    eprintln!("swarm: {reads} REST reads, {overlapping} completed while writers were committing");
    assert!(overlapping > 0, "no read overlapped the write phase");

    // Zero lost updates: every writer's symbol holds its value; untouched symbols are intact.
    for i in 0..FIXTURE_SYMBOLS {
        let sym = observer
            .ok(
                "read_symbol",
                json!({ "symbol_id": ids[&format!("sym_{i:02}")] }),
            )
            .await;
        let body = sym["symbol"]["body"].as_str().unwrap();
        let want = if i < WRITERS { 1000 + i } else { i };
        assert!(
            body.contains(&format!("return {want}")),
            "sym_{i:02}: {body}"
        );
    }
    // Exactly one commit per writer on top of the pre-swarm head, each verified-attributed.
    let log = log_commits(&observer).await;
    let swarm: Vec<&Value> = log
        .iter()
        .take_while(|c| c["commit_id"] != json!(head_before))
        .collect();
    assert_eq!(swarm.len(), WRITERS, "{log:?}");
    let landed: BTreeSet<String> = swarm
        .iter()
        .map(|c| c["commit_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(landed, commit_ids);
    let authors: BTreeSet<String> = swarm
        .iter()
        .map(|c| c["agent_id"].as_str().unwrap().to_string())
        .collect();
    let want: BTreeSet<String> = (0..WRITERS).map(|w| format!("vm-writer-{w:02}")).collect();
    assert_eq!(authors, want);
    let scrape = server.client.get("/metrics", None).await.text();
    assert!(
        scrape.contains(&format!("sace_commits_total {WRITERS}")),
        "{scrape}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_commit_keeps_tx_alive_and_idempotent_retry_commits_exactly_once() {
    let server = boot_server("idem", &["repo-a"]).await;
    let token = server.token("vm-idem", auth::Role::Commit, &["repo-a"]);
    let sgp = server.sgp("repo-a", &token).await;
    let ids = symbol_ids(&sgp, "app.py").await;
    let sid = ids["sym_05"].clone();
    let head_before = head_commit(&sgp).await;
    let commits_before = log_commits(&sgp).await.len();

    let tx_id = sgp.ok("begin_tx", json!({})).await["tx_id"].clone();
    // A broken edit stages (advisory diagnostics) but the commit's Phase 1 must reject it.
    let broken = "def sym_05():\n    return undefined_helper_that_does_not_exist()\n";
    sgp.ok(
        "write_symbol",
        json!({ "tx_id": tx_id, "symbol_id": sid, "body": broken }),
    )
    .await;
    let rejected = sgp
        .tool("commit", json!({ "tx_id": tx_id, "message": "broken" }))
        .await;
    assert_eq!(
        rejected["ok"],
        json!(false),
        "broken commit must be rejected: {rejected}"
    );
    assert_eq!(
        head_commit(&sgp).await,
        head_before,
        "rejected commit moved HEAD"
    );

    // The SAME tx survives: fix it in place and commit with an Idempotency-Key.
    sgp.ok(
        "write_symbol",
        json!({ "tx_id": tx_id, "symbol_id": sid, "body": sym_body(5, 555) }),
    )
    .await;
    let args = json!({ "tx_id": tx_id, "message": "fixed sym_05" });
    let (first, rpc1) = sgp.call_raw("commit", &args, Some("k1")).await;
    assert_eq!(first.status, StatusCode::OK, "{}", first.text());
    let c1 = tool_envelope(&rpc1);
    assert_eq!(c1["ok"], json!(true), "{c1}");
    let commit_id = c1["result"]["commit_id"].clone();

    // Retry the exact same request + key: identical commit, HEAD advanced exactly once.
    let (second, rpc2) = sgp.call_raw("commit", &args, Some("k1")).await;
    assert_eq!(second.status, StatusCode::OK, "{}", second.text());
    let c2 = tool_envelope(&rpc2);
    assert_eq!(c2["result"]["commit_id"], commit_id, "{c2}");
    assert_eq!(json!(head_commit(&sgp).await), commit_id);
    let log = log_commits(&sgp).await;
    assert_eq!(log.len(), commits_before + 1, "retry must not commit twice");
    assert_eq!(log[0]["parents"][0], json!(head_before));
    // Reusing the key for a different request is refused, not silently replayed.
    let (reuse, _) = sgp
        .call_raw(
            "commit",
            &json!({ "tx_id": tx_id, "message": "other" }),
            Some("k1"),
        )
        .await;
    assert_eq!(reuse.status, StatusCode::CONFLICT, "{}", reuse.text());
    let scrape = server.client.get("/metrics", None).await.text();
    assert!(scrape.contains("sace_commits_total 1\n"), "{scrape}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn expired_lease_is_gone_then_reaped_and_its_snapshot_pin_released() {
    let server = boot_server("lease", &["repo-a"]).await;
    let token = server.token("vm-lease", auth::Role::Commit, &["repo-a"]);
    let repo = server.repo("repo-a");
    let pins_before = repo.store().stats().active_pins;

    let begun = server
        .client
        .request(
            Method::POST,
            "/v1/repos/repo-a/tx",
            Some(&token),
            &[],
            Some(&json!({ "lease_ms": 100 })),
        )
        .await;
    assert_eq!(begun.status, StatusCode::CREATED, "{}", begun.text());
    let tx_id = begun.json()["tx"]["tx_id"].as_str().unwrap().to_string();
    assert_eq!(
        repo.store().stats().active_pins,
        pins_before + 1,
        "tx pins its base"
    );
    let tx_path = format!("/v1/repos/repo-a/tx/{tx_id}");

    tokio::time::sleep(Duration::from_millis(250)).await;
    // Expired but not yet reaped: every late operation is 410 Gone.
    let late = server.client.get(&tx_path, Some(&token)).await;
    assert_eq!(late.status, StatusCode::GONE, "{}", late.text());
    let late_hb = server
        .client
        .request(
            Method::POST,
            &format!("{tx_path}/heartbeat"),
            Some(&token),
            &[],
            None,
        )
        .await;
    assert_eq!(late_hb.status, StatusCode::GONE, "{}", late_hb.text());
    assert!(
        matches!(
            repo.tx_store().load_tx(&tx_id, "vm-lease"),
            Err(tx_store::TxStoreError::LeaseExpired { .. })
        ),
        "an expired lease can no longer be loaded for commit"
    );

    // The reaper deletes the row and releases its GC pin.
    let reaper = tx_store::spawn_reaper_task(
        Arc::clone(repo.tx_store()),
        Duration::from_millis(10),
        Arc::clone(&server.state.metrics),
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        while !repo.tx_store().list_active(None).unwrap().is_empty()
            || server
                .state
                .metrics
                .leases_reaped_total
                .load(Ordering::Relaxed)
                < 1
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("reaper removes the expired tx and records the metric");
    reaper.abort();
    assert_eq!(
        repo.store().stats().active_pins,
        pins_before,
        "pin released"
    );
    let gone = server.client.get(&tx_path, Some(&token)).await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND, "{}", gone.text());
    let scrape = server.client.get("/metrics", None).await.text();
    assert!(scrape.contains("sace_leases_reaped_total 1\n"), "{scrape}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn vm_delta_bundle_sse_replay_and_prometheus_metrics() {
    let server = boot_server("delta", &["repo-a"]).await;
    let token = server.token("vm-delta", auth::Role::Commit, &["repo-a"]);
    let other = server.token("vm-other", auth::Role::Commit, &["repo-a"]);
    let sgp = server.sgp("repo-a", &token).await;
    let ids = symbol_ids(&sgp, "app.py").await;

    // Two landed commits, then an open tx editing ONLY app.py.
    let mut landed = Vec::new();
    for i in [3, 4] {
        let c = commit_symbol_edit(
            &sgp,
            &ids[&format!("sym_{i:02}")],
            &sym_body(i, 300 + i),
            "pre",
        )
        .await;
        landed.push(c["commit_id"].as_str().unwrap().to_string());
    }
    let tx_id = sgp.ok("begin_tx", json!({})).await["tx_id"]
        .as_u64()
        .unwrap();
    sgp.ok(
        "write_symbol",
        json!({ "tx_id": tx_id, "symbol_id": ids["sym_02"], "body": sym_body(2, 222) }),
    )
    .await;

    // VM-local delta: fetch through the real proxy client and apply into a fresh VM dir.
    let vm_dir = server.dir.join("vm-workspace");
    std::fs::create_dir_all(&vm_dir).unwrap();
    let cfg = |bearer: &str| http_client::HttpClientConfig {
        endpoint_url: format!(
            "https://127.0.0.1:{}/v1/repos/repo-a/sgp",
            server.client.addr.port()
        ),
        bearer_token: bearer.to_string(),
        ca_pem: Some(server.ca_pem_path.clone()),
        max_retries: 1,
    };
    let delta_url = format!("/v1/repos/repo-a/tx/{tx_id}/delta");
    let report = http_client::fetch_and_apply_delta(&cfg(&token), &delta_url, &vm_dir)
        .await
        .unwrap();
    assert_eq!(
        (report.files_written, report.files_deleted),
        (1, 0),
        "{report:?}"
    );
    let written: Vec<PathBuf> = std::fs::read_dir(&vm_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(
        written,
        vec![vm_dir.join("app.py")],
        "ONLY the edited file is written"
    );
    let app = std::fs::read_to_string(vm_dir.join("app.py")).unwrap();
    assert!(
        app.contains("return 222") && app.contains("return 303") && app.contains("return 304"),
        "{app}"
    );
    // Another agent cannot pull someone else's staged tx.
    let foreign = server.client.get(&delta_url, Some(&other)).await;
    assert_eq!(foreign.status, StatusCode::FORBIDDEN, "{}", foreign.text());

    let c = sgp
        .ok("commit", json!({ "tx_id": tx_id, "message": "sym_02" }))
        .await;
    landed.push(c["commit_id"].as_str().unwrap().to_string());

    // SSE replay from seq 0 streams every landed commit, in order, with verified authors.
    let resp = server
        .client
        .send(
            Method::GET,
            "/v1/repos/repo-a/events?since_seq=0",
            Some(&token),
            &[],
            None,
        )
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let events = read_sse_events(resp, landed.len(), Duration::from_secs(10)).await;
    let streamed: Vec<String> = events
        .iter()
        .map(|e| e["commit_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(streamed, landed);
    let seqs: Vec<u64> = events.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert_eq!(seqs, vec![1, 2, 3]);
    assert!(
        events
            .iter()
            .all(|e| e["agent_id"] == json!("vm-delta") && e["kind"] == json!("commit"))
    );

    // Prometheus scrape: non-zero request and commit counters.
    let scrape = server.client.get("/metrics", None).await;
    assert_eq!(scrape.status, StatusCode::OK);
    let text = scrape.text();
    let counter = |name: &str| -> u64 {
        text.lines()
            .find_map(|l| l.strip_prefix(&format!("{name} ")))
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or_else(|| panic!("{name} missing: {text}"))
    };
    assert!(counter("sace_requests_total") > 10, "{text}");
    assert_eq!(counter("sace_commits_total"), 3, "{text}");
}

/// How a staged swarm commit landed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Landed {
    /// First `commit` of the stale-base tx succeeded (Phase 2 merged the orthogonal write).
    Direct,
    /// The tx survived a refused commit and landed after `rebase_tx`.
    Rebased,
    /// Only a brand-new tx (re-begun on the new HEAD) landed.
    FreshTx,
}

/// Commit an already-staged tx, preferring the same tx (direct, then rebase) before falling back
/// to a fresh tx. Returns the commit result and how it landed.
async fn land_staged(
    sgp: &SgpClient,
    tx_id: &Value,
    symbol_id: &str,
    body: &str,
    message: &str,
) -> (Value, Landed) {
    let commit = sgp
        .tool("commit", json!({ "tx_id": tx_id, "message": message }))
        .await;
    if commit["ok"] == json!(true) {
        return (commit["result"].clone(), Landed::Direct);
    }
    let rebased = sgp.tool("rebase_tx", json!({ "tx_id": tx_id })).await;
    if rebased["ok"] == json!(true) {
        let retry = sgp
            .tool("commit", json!({ "tx_id": tx_id, "message": message }))
            .await;
        if retry["ok"] == json!(true) {
            return (retry["result"].clone(), Landed::Rebased);
        }
    }
    let _ = sgp.tool("abort", json!({ "tx_id": tx_id })).await;
    (
        commit_symbol_edit(sgp, symbol_id, body, message).await,
        Landed::FreshTx,
    )
}

/// Prometheus sample `name` (exact metric name, no labels) from a `/metrics` scrape.
fn sample(scrape: &str, name: &str) -> u64 {
    scrape
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{name} ")))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or_else(|| panic!("{name} missing: {scrape}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sgp_tx_durable_lease_heartbeats_expires_with_410_then_reaper_cleans_both_sides() {
    // Lease time runs on a `SimClock`, not the wall clock (issue #76): on a slow runner one cold
    // `write_symbol` (~600 ms) plus a 400 ms sleep outran a 1 s lease that, by design, is only
    // checked at call start and only renewed past half-life. Advancing the clock is exact.
    let clock = Arc::new(sace_engine::SimClock::new(1_700_000_000_000));
    let server = boot_server_on_clock("sgp-lease", &["repo-a"], false, |_| {}, clock.clone()).await;
    let token = server.token("vm-lease", auth::Role::Commit, &["repo-a"]);
    let sgp = server.sgp("repo-a", &token).await;
    let ids = symbol_ids(&sgp, "app.py").await;
    let repo = server.repo("repo-a");
    let pins_before = repo.store().stats().active_pins;

    // Every tx-scoped call past half-life renews the lease: activity every 400 ms keeps a 1 s
    // lease alive for > 1 s.
    let begun = sgp.ok("begin_tx", json!({ "lease_ms": 1000 })).await;
    let first_deadline = begun["lease"]["lease_expires_at_ms"].as_u64().unwrap();
    let tx = begun["tx_id"].clone();
    assert!(
        begun["lease"]["durable_tx_id"]
            .as_str()
            .unwrap()
            .starts_with("tx_"),
        "{begun}"
    );
    for v in 0..3 {
        sgp.ok(
            "write_symbol",
            json!({ "tx_id": tx, "symbol_id": ids["sym_01"], "body": sym_body(1, 100 + v) }),
        )
        .await;
        clock.advance(400);
    }
    let now = sace_engine::Clock::now_ms(clock.as_ref());
    assert!(
        now >= first_deadline,
        "past the begin_tx deadline: {now} < {first_deadline}"
    );
    let renewed = repo.tx_store().list_active(None).unwrap();
    assert_eq!(renewed.len(), 1);
    assert!(
        renewed[0].lease_expires_at_ms > now,
        "the heartbeat moved the deadline past {now}: {}",
        renewed[0].lease_expires_at_ms
    );
    let kept = sgp
        .ok("commit", json!({ "tx_id": tx, "message": "kept alive" }))
        .await;
    assert!(kept["commit_id"].is_string(), "{kept}");
    assert!(
        repo.tx_store().list_active(None).unwrap().is_empty(),
        "commit closed the lease"
    );
    assert_eq!(repo.store().stats().active_pins, pins_before);

    // An abandoned tx: short lease, no activity.
    let head_before = head_commit(&sgp).await;
    let begun = sgp.ok("begin_tx", json!({ "lease_ms": 300 })).await;
    let tx_id = begun["tx_id"].as_u64().unwrap();
    let durable = begun["lease"]["durable_tx_id"]
        .as_str()
        .unwrap()
        .to_string();
    sgp.ok(
        "write_symbol",
        json!({ "tx_id": tx_id, "symbol_id": ids["sym_02"], "body": sym_body(2, 222) }),
    )
    .await;
    assert_eq!(
        repo.store().stats().active_pins,
        pins_before + 2,
        "engine pin + durable pin"
    );
    assert_eq!(repo.sgp_lease(tx_id).unwrap().durable_tx_id, durable);
    // Exactly one lease of silence: `lease_expires_at_ms <= now` is dead.
    clock.advance(300);

    // Expired but NOT yet reaped: the late commit is 410 with the lease-expired code.
    let (late, rpc) = sgp
        .call_raw(
            "commit",
            &json!({ "tx_id": tx_id, "message": "late" }),
            None,
        )
        .await;
    assert_eq!(late.status, StatusCode::GONE, "{}", late.text());
    assert_eq!(
        rpc["result"]["error"]["code"],
        json!("lease_expired"),
        "{rpc}"
    );
    assert_eq!(
        head_commit(&sgp).await,
        head_before,
        "late commit moved HEAD"
    );
    let rows = repo.tx_store().list_active(None).unwrap();
    assert_eq!(rows.len(), 1, "not reaped yet");
    assert_eq!(rows[0].tx_id, durable);
    assert_eq!(repo.sgp().open_tx_count(), 1, "engine tx not reaped yet");

    // The server's maintenance tick (the one `serve` runs) releases the durable row AND
    // aborts + unpins the engine tx.
    let tick = sace_server::maintenance_tick(&server.state).await;
    assert_eq!(
        (tick.leases_reaped, tick.sgp_txs_aborted),
        (1, 1),
        "{tick:?}"
    );
    assert!(repo.tx_store().list_active(None).unwrap().is_empty());
    assert_eq!(repo.sgp().open_tx_count(), 0);
    assert_eq!(
        repo.active_txs(),
        0,
        "handle no longer pinned against eviction"
    );
    assert_eq!(
        repo.store().stats().active_pins,
        pins_before,
        "no pin leaks"
    );
    // The reaped tx stays durably bound to its session as `Expired` (issue #99, Model 20): its
    // owner keeps getting `410 Gone` (exactly as before the reap and after a restart), never a
    // re-open, and HEAD does not move.
    let (after, rpc) = sgp
        .call_raw("commit", &json!({ "tx_id": tx_id }), None)
        .await;
    assert_eq!(after.status, StatusCode::GONE, "{}", after.text());
    assert_eq!(rpc["error"]["code"], json!("lease_expired"), "{rpc}");
    assert_eq!(head_commit(&sgp).await, head_before);
    let scrape = server.client.get("/metrics", None).await.text();
    assert_eq!(sample(&scrape, "sace_leases_reaped_total"), 1, "{scrape}");
    assert_eq!(sample(&scrape, "sace_active_txs"), 0, "{scrape}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_sgp_commits_run_two_phase_on_the_compiler_pool_and_record_metrics() {
    const AGENTS: usize = 8;
    let server = boot_server("pool", &["repo-a"]).await;
    let repo = server.repo("repo-a");
    let seed_token = server.token("vm-seed", auth::Role::Read, &["repo-a"]);
    let seed = server.sgp("repo-a", &seed_token).await;
    let ids = symbol_ids(&seed, "app.py").await;
    let commits_before = log_commits(&seed).await.len();

    let mut tasks = Vec::new();
    for i in 0..AGENTS {
        let token = server.token(&format!("vm-pool-{i}"), auth::Role::Commit, &["repo-a"]);
        let sgp = server.sgp("repo-a", &token).await;
        let symbol = ids[&format!("sym_{i:02}")].clone();
        tasks.push(tokio::spawn(async move {
            commit_symbol_edit(&sgp, &symbol, &sym_body(i, 700 + i), "pooled").await
        }));
    }
    let mut landed = BTreeSet::new();
    for task in tasks {
        let commit = task.await.unwrap();
        // Only the pooled two-phase path reports its Phase 2 route.
        let path = commit["two_phase"]["path"].as_str().unwrap_or_default();
        assert!(
            ["fast_forward", "orthogonal", "revalidated"].contains(&path),
            "{commit}"
        );
        assert!(commit["two_phase"]["phase1_runs"].as_u64().unwrap() >= 1);
        landed.insert(commit["commit_id"].as_str().unwrap().to_string());
    }
    assert_eq!(landed.len(), AGENTS);
    let log = log_commits(&seed).await;
    assert_eq!(log.len(), commits_before + AGENTS, "no commit lost");
    // Every concurrent edit is on HEAD.
    let outline = seed
        .ok(
            "read_container",
            json!({ "path": "app.py", "bodies": true }),
        )
        .await
        .to_string();
    for i in 0..AGENTS {
        assert!(
            outline.contains(&format!("return {}", 700 + i)),
            "{outline}"
        );
    }
    // Pool drained, no tx or lease leaked.
    let pool = repo.compiler_pool();
    assert_eq!(
        (pool.idle_workers(), pool.queued()),
        (pool.max_workers(), 0)
    );
    assert_eq!(repo.sgp().open_tx_count(), 0);
    assert!(repo.tx_store().list_active(None).unwrap().is_empty());

    let scrape = server.client.get("/metrics", None).await.text();
    let commits = sample(&scrape, "sace_commits_total");
    let failed = sample(&scrape, "sace_commits_failed_total");
    assert_eq!(commits, u64::try_from(AGENTS).unwrap(), "{scrape}");
    assert_eq!(
        sample(&scrape, "sace_commit_duration_ms_count"),
        commits + failed,
        "every commit attempt is timed: {scrape}"
    );
    assert!(sample(&scrape, "sace_conflicts_total") <= failed);
    assert!(
        sample(&scrape, "sace_read_duration_ms_count") > 0,
        "{scrape}"
    );
    assert!(sample(&scrape, "sace_reads_total") > 0);
    assert!(sample(&scrape, "sace_writes_total") >= u64::try_from(AGENTS).unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_event_hub_delivers_an_sgp_commit_to_rest_sse_and_repo_handle() {
    let server = boot_server("hub", &["repo-a"]).await;
    let writer_token = server.token("vm-writer", auth::Role::Commit, &["repo-a"]);
    let reader_token = server.token("vm-reader", auth::Role::Read, &["repo-a"]);
    let writer = server.sgp("repo-a", &writer_token).await;
    let repo = server.repo("repo-a");
    assert!(Arc::ptr_eq(
        &server.state.events,
        server.state.registry.event_hub()
    ));
    assert!(Arc::ptr_eq(
        repo.events(),
        &server.state.events.bus("repo-a")
    ));
    let mut bus = Box::pin(repo.events().subscribe_messages(None));

    let ids = symbol_ids(&writer, "app.py").await;
    let mut landed = Vec::new();
    for i in [7, 8, 9] {
        let symbol = &ids[&format!("sym_{i:02}")];
        let commit = commit_symbol_edit(&writer, symbol, &sym_body(i, 700 + i), "hub").await;
        landed.push(commit["commit_id"].as_str().unwrap().to_string());
    }
    let seqs = vec![1_u64, 2, 3];

    // 1. REST SSE `/v1/repos/{repo}/events`.
    let rest = server
        .client
        .send(
            Method::GET,
            "/v1/repos/repo-a/events?since_seq=0",
            Some(&reader_token),
            &[],
            None,
        )
        .await;
    assert_eq!(rest.status(), StatusCode::OK);
    let events = read_sse_events(rest, 3, Duration::from_secs(10)).await;
    let rest_ids: Vec<String> = events
        .iter()
        .map(|e| e["commit_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(rest_ids, landed, "{events:?}");
    let rest_seqs: Vec<u64> = events.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert_eq!(rest_seqs, seqs);

    // 2. `RepoHandle::events()` (the registry-owned bus).
    for (commit_id, seq) in landed.iter().zip(&seqs) {
        let message = tokio::time::timeout(Duration::from_secs(5), bus.next())
            .await
            .expect("repo handle bus received the commit")
            .unwrap();
        let events::BusMessage::Event(event) = message else {
            panic!("unexpected overflow: {message:?}");
        };
        assert_eq!((&event.commit_id, event.seq), (commit_id, *seq));
    }
    assert_eq!(
        repo.events().head_seq(),
        3,
        "each commit published exactly once"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tokens_and_repos_live_reload_without_restart() {
    let server = boot_server_with("reload", &["repo-a"], true, |_| {}).await;
    let data = server.dir.join("data");
    let tokens_path = data.join("tokens.json");
    let head = |repo: &str| format!("/v1/repos/{repo}/head");

    // `sace-server token create` against the running server's data dir.
    let cli = auth::TokenStore::load_from_file(&tokens_path).unwrap();
    let admin = cli
        .mint_token("ops", auth::Role::Admin, vec!["*".to_string()])
        .unwrap();
    let old = cli
        .mint_token("vm-old", auth::Role::Commit, vec!["repo-a".to_string()])
        .unwrap();
    cli.save_to_file(&tokens_path).unwrap();
    let first = server.client.get(&head("repo-a"), Some(&old.token)).await;
    assert_eq!(
        first.status,
        StatusCode::OK,
        "minted token works at once: {}",
        first.text()
    );

    // `token revoke` + `token create`: the new token works immediately (on-miss reload) and
    // the admin reload makes the revocation effective without a restart.
    let cli = auth::TokenStore::load_from_file(&tokens_path).unwrap();
    cli.revoke_token(&old.token_id).unwrap();
    let new = cli
        .mint_token(
            "vm-new",
            auth::Role::Read,
            vec!["repo-a".to_string(), "repo-b".to_string()],
        )
        .unwrap();
    cli.save_to_file(&tokens_path).unwrap();
    let fresh = server.client.get(&head("repo-a"), Some(&new.token)).await;
    assert_eq!(fresh.status, StatusCode::OK, "{}", fresh.text());
    let denied = server
        .client
        .request(
            Method::POST,
            "/v1/admin/reload",
            Some(&new.token),
            &[],
            None,
        )
        .await;
    assert_eq!(
        denied.status,
        StatusCode::FORBIDDEN,
        "admin only: {}",
        denied.text()
    );
    let reload = server
        .client
        .request(
            Method::POST,
            "/v1/admin/reload",
            Some(&admin.token),
            &[],
            None,
        )
        .await;
    assert_eq!(reload.status, StatusCode::OK, "{}", reload.text());
    assert_eq!(
        reload.json()["tokens"]["count"],
        json!(3),
        "{}",
        reload.text()
    );
    let revoked = server.client.get(&head("repo-a"), Some(&old.token)).await;
    assert_eq!(
        revoked.status,
        StatusCode::UNAUTHORIZED,
        "{}",
        revoked.text()
    );

    // `sace-server repo register --import` into the running server's registry.json: the new
    // repo is served on its very first request (REST and SGP).
    let root = server.dir.join("src").join("repo-b");
    write_fixture_repo(&root);
    let cli_registry = registry::RepoRegistry::open_at(&data).unwrap();
    cli_registry
        .import_repo_with_adapters("repo-b", &root, "seed", python_adapters())
        .unwrap();
    drop(cli_registry);
    let repo_b = server.client.get(&head("repo-b"), Some(&new.token)).await;
    assert_eq!(repo_b.status, StatusCode::OK, "{}", repo_b.text());
    assert!(
        repo_b.json()["result"]["commit_id"].is_string(),
        "{}",
        repo_b.text()
    );
    let sgp = server.sgp("repo-b", &new.token).await;
    assert_eq!(symbol_ids(&sgp, "app.py").await.len(), FIXTURE_SYMBOLS + 1);
    let listed = server.client.get("/v1/repos", Some(&admin.token)).await;
    assert_eq!(listed.json()["count"], json!(2), "{}", listed.text());

    // A corrupt edit is rejected (422) and the live tokens keep working.
    std::fs::write(&tokens_path, b"{ torn write").unwrap();
    let rejected = server
        .client
        .request(
            Method::POST,
            "/v1/admin/reload",
            Some(&admin.token),
            &[],
            None,
        )
        .await;
    assert_eq!(
        rejected.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        rejected.text()
    );
    let still = server.client.get(&head("repo-a"), Some(&new.token)).await;
    assert_eq!(still.status, StatusCode::OK, "{}", still.text());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn overloaded_compiler_pool_answers_429_then_the_idempotent_retry_lands() {
    let server = boot_server_with("overload", &["repo-a"], false, |c| {
        c.compiler.max_workers = 1;
        c.compiler.max_queue_depth = 0;
        c.compiler.retry_after_secs = 2;
    })
    .await;
    let token = server.token("vm-busy", auth::Role::Commit, &["repo-a"]);
    let sgp = server.sgp("repo-a", &token).await;
    let ids = symbol_ids(&sgp, "app.py").await;
    let repo = server.repo("repo-a");
    let head_before = head_commit(&sgp).await;
    let tx_id = sgp.ok("begin_tx", json!({})).await["tx_id"].clone();
    sgp.ok(
        "write_symbol",
        json!({ "tx_id": tx_id, "symbol_id": ids["sym_03"], "body": sym_body(3, 333) }),
    )
    .await;

    // Hold the ONLY compiler worker: with no queue allowed, the commit fails fast.
    let held = repo.compiler_pool().acquire().await.unwrap();
    let args = json!({ "tx_id": tx_id, "message": "after backpressure" });
    let (busy, rpc) = sgp.call_raw("commit", &args, Some("k-429")).await;
    assert_eq!(
        busy.status,
        StatusCode::TOO_MANY_REQUESTS,
        "{}",
        busy.text()
    );
    assert_eq!(
        busy.headers.get(http::header::RETRY_AFTER).unwrap(),
        "2",
        "{:?}",
        busy.headers
    );
    assert_eq!(
        rpc["result"]["error"]["code"],
        json!("transient_backpressure"),
        "{rpc}"
    );
    assert_eq!(rpc["result"]["tx_alive"], json!(true), "{rpc}");
    assert_eq!(head_commit(&sgp).await, head_before);
    assert_eq!(
        repo.sgp().open_tx_count(),
        1,
        "the tx survives backpressure"
    );

    // Worker free again: the SAME Idempotency-Key really executes (a 429 is never replayed).
    drop(held);
    let (landed, rpc) = sgp.call_raw("commit", &args, Some("k-429")).await;
    assert_eq!(landed.status, StatusCode::OK, "{}", landed.text());
    let envelope = tool_envelope(&rpc);
    assert_eq!(envelope["ok"], json!(true), "{envelope}");
    assert!(
        envelope["result"]["two_phase"]["path"].is_string(),
        "{envelope}"
    );
    assert_ne!(head_commit(&sgp).await, head_before);
    let scrape = server.client.get("/metrics", None).await.text();
    assert_eq!(sample(&scrape, "sace_commits_total"), 1, "{scrape}");
}

/// Issue #7: prototype branches over the real HTTPS server. REST `POST /branches` and
/// `DELETE /branches/{*name}` run on the repo's shared SGP runtime, so an SGP tx open on the
/// branch blocks the REST delete (409) until it is aborted; SGP RBAC refuses `create_branch`
/// for a Read token while `list_branches` stays readable.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn branches_over_rest_and_sgp_share_one_runtime_and_enforce_roles() {
    let server = boot_server("branches", &["repo-a"]).await;
    let client = &server.client;
    let reader = server.token("br-reader", auth::Role::Read, &["repo-a"]);
    let alice = server.token("br-alice", auth::Role::Commit, &["repo-a"]);
    let admin = server.token("br-admin", auth::Role::Admin, &["repo-a"]);
    let base = "/v1/repos/repo-a/branches";
    let ro = server.sgp("repo-a", &reader).await;
    let main_head = head_commit(&ro).await;

    // REST create: Read -> 403, Commit -> 403 policy_denied, Admin -> 201, dup -> 409, bad -> 400.
    let body = json!({ "name": "proto/experiment", "reason": "experiment" });
    let bad_body = json!({ "name": "a..b" });
    let r = client.request(Method::POST, base, Some(&reader), &[], Some(&body));
    assert_eq!(r.await.status, StatusCode::FORBIDDEN);
    let c = client
        .request(Method::POST, base, Some(&alice), &[], Some(&body))
        .await;
    assert_eq!(c.status, StatusCode::FORBIDDEN);
    assert_eq!(c.json()["error"]["code"], "policy_denied");
    assert_eq!(c.json()["error"]["rule_id"], "policy.main_first");
    let ok = client
        .request(Method::POST, base, Some(&admin), &[], Some(&body))
        .await;
    assert_eq!(ok.status, StatusCode::CREATED, "{}", ok.text());
    assert_eq!(ok.json()["result"]["commit_id"], json!(main_head));
    assert_eq!(ok.json()["result"]["from_ref"], json!("main"));
    assert_eq!(ok.json()["result"]["reason"], json!("experiment"));
    let d = client.request(Method::POST, base, Some(&admin), &[], Some(&body));
    assert_eq!(d.await.status, StatusCode::CONFLICT);
    let b = client.request(Method::POST, base, Some(&admin), &[], Some(&bad_body));
    assert_eq!(b.await.status, StatusCode::BAD_REQUEST);

    // REST list (Read).
    let listed = client.get(base, Some(&reader)).await;
    assert_eq!(listed.status, StatusCode::OK, "{}", listed.text());
    let names: Vec<Value> = listed.json()["result"]["branches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].clone())
        .collect();
    assert_eq!(names, [json!("main"), json!("proto/experiment")]);

    // SGP: a Read token may list but not create.
    let (resp, rpc) = ro
        .call_raw("create_branch", &json!({ "name": "proto/ro" }), None)
        .await;
    assert_eq!(resp.status, StatusCode::FORBIDDEN, "{}", resp.text());
    assert!(
        rpc.get("error").is_some() || rpc.pointer("/result/error").is_some(),
        "{rpc}"
    );
    let sgp_listed = ro.ok("list_branches", json!({})).await;
    assert_eq!(
        sgp_listed["branches"].as_array().unwrap().len(),
        2,
        "{sgp_listed}"
    );

    // An SGP tx open on the branch blocks the REST delete until it is aborted.
    let sgp = server.sgp("repo-a", &alice).await;
    let tx_id = sgp
        .ok("begin_tx", json!({ "ref": "proto/experiment" }))
        .await["tx_id"]
        .clone();
    let path = format!("{base}/proto/experiment");
    let blocked = client
        .request(Method::DELETE, &path, Some(&alice), &[], None)
        .await;
    assert_eq!(blocked.status, StatusCode::CONFLICT, "{}", blocked.text());
    assert!(
        blocked.text().contains("open transaction"),
        "{}",
        blocked.text()
    );
    let reader_delete = client
        .request(Method::DELETE, &path, Some(&reader), &[], None)
        .await;
    assert_eq!(reader_delete.status, StatusCode::FORBIDDEN);
    sgp.ok("abort", json!({ "tx_id": tx_id })).await;
    let deleted = client
        .request(Method::DELETE, &path, Some(&alice), &[], None)
        .await;
    assert_eq!(deleted.status, StatusCode::OK, "{}", deleted.text());
    assert_eq!(
        deleted.json()["result"]["deleted"],
        json!("proto/experiment")
    );
    assert_eq!(
        deleted.json()["result"]["previous_commit_id"],
        json!(main_head)
    );

    // main is protected; a deleted branch is gone.
    let main_delete = client
        .request(
            Method::DELETE,
            &format!("{base}/main"),
            Some(&alice),
            &[],
            None,
        )
        .await;
    assert_eq!(
        main_delete.status,
        StatusCode::BAD_REQUEST,
        "{}",
        main_delete.text()
    );
    let gone = client
        .request(Method::DELETE, &path, Some(&alice), &[], None)
        .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND, "{}", gone.text());
    let listed = client.get(base, Some(&reader)).await;
    assert_eq!(
        listed.json()["result"]["branches"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "{}",
        listed.text()
    );
}

/// Issue #65: `run_tests` plans its workspace under the repo's SGP runtime locks, then runs the
/// command with NEITHER the server lock nor the store mutex held. Another agent's reads on the
/// SAME repo therefore answer while a ~2 s test command is still running, for both the
/// committed-ref and the staged-tx form. `run_tests` needs the Commit role: a Read token is
/// refused (403) before anything runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_tests_runs_its_command_without_holding_the_repo_locks() {
    let server = boot_server("run-tests-lock-free", &["repo-a"]).await;
    let runner = server.token("rt-runner", auth::Role::Commit, &["repo-a"]);
    let reader = server.token("rt-reader", auth::Role::Read, &["repo-a"]);
    let runner = Arc::new(server.sgp("repo-a", &runner).await);
    let reader = server.sgp("repo-a", &reader).await;
    let probe = json!({
        "command": std::env::current_exe().unwrap(),
        "args": ["--exact", "run_tests_sleep_probe"],
        "timeout_ms": 30_000,
    });
    let (denied, rpc) = reader.call_raw("run_tests", &probe, None).await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN, "{}", denied.text());
    assert!(
        rpc.get("error").is_some() || rpc.pointer("/result/error").is_some(),
        "{rpc}"
    );
    let tx_id = runner.ok("begin_tx", json!({})).await["tx_id"].clone();
    let mut staged = probe.clone();
    staged["tx_id"] = tx_id.clone();
    for (form, args) in [("ref", probe), ("tx", staged)] {
        let run = {
            let runner = Arc::clone(&runner);
            tokio::spawn(async move { runner.tool("run_tests", args).await })
        };
        // Let the run get past Phase A and into its command.
        tokio::time::sleep(Duration::from_millis(300)).await;
        for (tool, arguments) in [
            ("head", json!({})),
            ("list_containers", json!({})),
            ("read_container", json!({ "path": "app.py" })),
        ] {
            let started = tokio::time::Instant::now();
            reader.ok(tool, arguments).await;
            let elapsed = started.elapsed();
            assert!(
                elapsed < Duration::from_millis(500),
                "{form}: `{tool}` waited {elapsed:?} behind a running run_tests"
            );
        }
        assert!(
            !run.is_finished(),
            "{form}: the reads must overlap the running test command"
        );
        let report = run.await.unwrap();
        assert_eq!(report["ok"], json!(true), "{form}: {report}");
        let result = &report["result"];
        assert_eq!(result["passed"], json!(true), "{form}: {report}");
        assert!(result["duration_ms"].as_u64().unwrap() >= 1_500, "{report}");
    }
    runner.ok("abort", json!({ "tx_id": tx_id })).await;
}

/// Issue #65 / #82: concurrent Cargo `run_tests` calls on ONE repo queue once its Cargo test
/// slots are all taken (here `test_slots_per_repo = 1`: two Cargo runs in one target dir would
/// run each other's test binaries), while reads on that repo still answer during both runs.
/// The probe executable is named `cargo` so it uses a Cargo slot without running a build.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_run_tests_on_one_repo_queue_while_reads_stay_unblocked() {
    let server = boot_server_with("run-tests-slot", &["repo-a"], false, |config| {
        config.test_slots_per_repo = 1;
    })
    .await;
    let reader = server.token("slot-reader", auth::Role::Read, &["repo-a"]);
    let reader = server.sgp("repo-a", &reader).await;
    let cargo = server
        .dir
        .join(format!("cargo{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(std::env::current_exe().unwrap(), &cargo).unwrap();
    let started = tokio::time::Instant::now();
    let mut runs = Vec::new();
    for agent in ["slot-runner-1", "slot-runner-2"] {
        let token = server.token(agent, auth::Role::Commit, &["repo-a"]);
        let sgp = server.sgp("repo-a", &token).await;
        let cargo = cargo.clone();
        runs.push(tokio::spawn(async move {
            sgp.tool(
                "run_tests",
                json!({
                    "command": cargo,
                    "args": ["--exact", "cargo_slot_sleep_probe"],
                    "timeout_ms": 30_000,
                }),
            )
            .await
        }));
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let read = tokio::time::Instant::now();
    reader.ok("head", json!({})).await;
    let read = read.elapsed();
    assert!(
        read < Duration::from_millis(500),
        "`head` waited {read:?} behind run_tests"
    );
    for run in runs {
        let report = run.await.unwrap();
        assert_eq!(report["ok"], json!(true), "{report}");
        assert_eq!(report["result"]["passed"], json!(true), "{report}");
    }
    let total = started.elapsed();
    assert!(
        total >= Duration::from_millis(1_900),
        "two 1 s runs on one repo overlapped ({total:?}): they must queue"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn diff_tx_and_preview_tx_over_sgp_and_rest_are_owner_scoped_dry_runs() {
    use sace_server::sgp_http::required_role;
    for tool in ["diff_tx", "preview_tx"] {
        assert_eq!(required_role(tool), auth::Role::Commit, "{tool}");
    }
    let server = boot_server("tx-dry-run", &["repo-a"]).await;
    let client = &server.client;
    let alice_token = server.token("dry-alice", auth::Role::Commit, &["repo-a"]);
    let bob_token = server.token("dry-bob", auth::Role::Commit, &["repo-a"]);
    let reader_token = server.token("dry-reader", auth::Role::Read, &["repo-a"]);
    let alice = server.sgp("repo-a", &alice_token).await;
    let bob = server.sgp("repo-a", &bob_token).await;
    let ids = symbol_ids(&alice, "app.py").await;
    let head_before = head_commit(&alice).await;

    let begun = alice.ok("begin_tx", json!({})).await;
    let tx_id = begun["tx_id"].clone();
    let durable = begun["lease"]["durable_tx_id"]
        .as_str()
        .unwrap()
        .to_string();
    alice
        .ok(
            "write_symbol",
            json!({ "tx_id": tx_id, "symbol_id": ids["sym_03"], "body": sym_body(3, 33) }),
        )
        .await;

    // SGP: diff + clean preview, neither moves `main` nor closes the tx.
    let diff = alice.ok("diff_tx", json!({ "tx_id": tx_id })).await;
    assert_eq!(diff["summary"]["symbols_modified"], json!(1), "{diff}");
    let unified = diff["unified_diff"].as_str().unwrap();
    assert!(
        unified.contains("diff --git a/app.py b/app.py\n"),
        "{unified}"
    );
    assert!(unified.contains("-    return 3\n"), "{unified}");
    assert!(unified.contains("+    return 33\n"), "{unified}");
    let preview = alice.ok("preview_tx", json!({ "tx_id": tx_id })).await;
    assert_eq!(preview["would_commit"], json!(true), "{preview}");
    assert_eq!(preview["base_stale"], json!(false), "{preview}");
    assert_eq!(preview["diagnostics"], json!([]), "{preview}");
    assert_eq!(
        head_commit(&alice).await,
        head_before,
        "dry runs never move main"
    );

    // Another agent cannot dry-run alice's tx over SGP.
    let (resp, rpc) = bob
        .call_raw("preview_tx", &json!({ "tx_id": tx_id }), None)
        .await;
    assert!(rpc.get("error").is_some(), "{} {rpc}", resp.status);

    // REST: both on the durable id, owner only.
    let diff_path = format!("/v1/repos/repo-a/tx/{durable}/diff?context_lines=0");
    let rest_diff = client.get(&diff_path, Some(&alice_token)).await;
    assert_eq!(rest_diff.status, StatusCode::OK, "{}", rest_diff.text());
    let rest_diff = rest_diff.json();
    assert_eq!(
        rest_diff["result"]["context_lines"],
        json!(0),
        "{rest_diff}"
    );
    assert_eq!(
        rest_diff["result"]["symbols"][0]["symbol_id"],
        json!(ids["sym_03"])
    );
    let preview_path = format!("/v1/repos/repo-a/tx/{durable}/preview");
    for token in [&bob_token, &reader_token] {
        let denied = client
            .request(Method::POST, &preview_path, Some(token), &[], None)
            .await;
        assert_eq!(denied.status, StatusCode::FORBIDDEN, "{}", denied.text());
    }

    // Stale base: bob lands an unrelated edit; the preview says so, alice still commits.
    commit_symbol_edit(&bob, &ids["sym_04"], &sym_body(4, 44), "bob edit").await;
    let stale = client
        .request(Method::POST, &preview_path, Some(&alice_token), &[], None)
        .await;
    assert_eq!(stale.status, StatusCode::OK, "{}", stale.text());
    let stale = stale.json()["result"].clone();
    assert_eq!(stale["base_stale"], json!(true), "{stale}");
    assert_eq!(stale["needs_rebase"], json!(false), "{stale}");
    assert_eq!(stale["would_commit"], json!(true), "{stale}");
    let committed = alice
        .ok("commit", json!({ "tx_id": tx_id, "message": "alice edit" }))
        .await;
    assert!(committed["commit_id"].is_string(), "{committed}");
    let gone = client.get(&diff_path, Some(&alice_token)).await;
    assert!(gone.status.is_client_error(), "{}", gone.text());

    // A broken staged body: the lock-free preview reports the real Phase 1 diagnostics on
    // SQLite and the tx stays open (abort closes it).
    let broken_tx = alice.ok("begin_tx", json!({})).await["tx_id"].clone();
    let broken = "def sym_05():\n    return undefined_helper_that_does_not_exist()\n";
    alice
        .ok(
            "write_symbol",
            json!({ "tx_id": broken_tx, "symbol_id": ids["sym_05"], "body": broken }),
        )
        .await;
    let refused = alice.ok("preview_tx", json!({ "tx_id": broken_tx })).await;
    assert_eq!(refused["would_commit"], json!(false), "{refused}");
    assert!(
        !refused["diagnostics"].as_array().unwrap().is_empty(),
        "{refused}"
    );
    alice.ok("abort", json!({ "tx_id": broken_tx })).await;

    // REST callers takes `depth` (1..=5) and reports the honest coverage status.
    let callers_path = format!("/v1/repos/repo-a/callers/{}?depth=2", ids["sym_00"]);
    let callers = client.get(&callers_path, Some(&reader_token)).await;
    assert_eq!(callers.status, StatusCode::OK, "{}", callers.text());
    let callers = callers.json()["result"].clone();
    assert_eq!(callers["depth"], json!(2), "{callers}");
    assert_eq!(callers["callers"][0]["hop"], json!(1), "{callers}");
    assert_eq!(
        callers["coverage"]["status"],
        json!("partial_dynamic"),
        "{callers}"
    );
    let too_deep = format!("/v1/repos/repo-a/callers/{}?depth=6", ids["sym_00"]);
    let too_deep = client.get(&too_deep, Some(&reader_token)).await;
    assert_eq!(
        too_deep.status,
        StatusCode::BAD_REQUEST,
        "{}",
        too_deep.text()
    );
}

/// `POST /v1/repos` over real HTTPS as `token`.
async fn post_repo(server: &TestServer, token: &str, body: &Value) -> HttpResponse {
    server
        .client
        .request(Method::POST, "/v1/repos", Some(token), &[], Some(body))
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn post_repos_onboards_a_polyglot_repo_with_import_and_serves_sgp_without_restart() {
    let server = boot_server("onboard", &["repo-a"]).await;
    let admin = server.token("ops", auth::Role::Admin, &["*"]);
    let admin_other_repo = server.token("ops-a", auth::Role::Admin, &["repo-a"]);
    let committer = server.token("vm-onboard", auth::Role::Commit, &["*"]);
    let reader = server.token("viewer", auth::Role::Read, &["*"]);

    // A polyglot repo: Python (stdio sidecar) + Markdown + TOML config + SQL (builtins).
    let root = server.dir.join("src").join("poly");
    write_fixture_repo(&root);
    std::fs::write(
        root.join("README.md"),
        "# Poly\n\nOnboarded over HTTPS.\n\n## Usage\n\nRun `total()`.\n",
    )
    .unwrap();
    std::fs::write(
        root.join("settings.toml"),
        "[server]\nport = 8080\nhost = \"127.0.0.1\"\n",
    )
    .unwrap();
    std::fs::write(
        root.join("schema.sql"),
        "CREATE TABLE orders (\n    id INTEGER PRIMARY KEY,\n    total INTEGER NOT NULL\n);\n",
    )
    .unwrap();
    let canonical_root = sace_host::canonical_plain(&root).unwrap();
    let (py_lang, py_argv) = python_adapters().remove(0);
    let specs = vec![
        "markdown=builtin".to_string(),
        "config=builtin".to_string(),
        "sql=builtin".to_string(),
        format!("{py_lang}={}", py_argv.join(",")),
    ];
    let onboard = json!({
        "repo_id": "poly",
        "repo_root": root,
        "adapters": specs,
        "import": true,
    });
    let registry_json = server.dir.join("data").join("registry.json");
    let not_registered = |why: &str| {
        let on_disk = std::fs::read_to_string(&registry_json).unwrap_or_default();
        assert!(!on_disk.contains("\"poly\""), "{why}: {on_disk}");
    };

    // RBAC: only an Admin token whose scope covers the new repo_id may onboard it.
    for (token, why) in [
        (&committer, "commit role"),
        (&reader, "read role"),
        (&admin_other_repo, "admin scoped to another repo"),
    ] {
        let denied = post_repo(&server, token, &onboard).await;
        assert_eq!(
            denied.status,
            StatusCode::FORBIDDEN,
            "{why}: {}",
            denied.text()
        );
        assert_eq!(denied.json()["error"]["code"], json!("forbidden"), "{why}");
    }
    let anonymous = server
        .client
        .request(Method::POST, "/v1/repos", None, &[], Some(&onboard))
        .await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    not_registered("after refused onboarding");

    // Malformed adapter specs (and `import` without a root) are 400 before anything is touched.
    for (adapters, import, why) in [
        (json!(["markdown"]), json!(true), "missing `=`"),
        (json!(["=builtin"]), json!(true), "empty language"),
        (json!(["python="]), json!(true), "empty command"),
        (json!(["go=[not json"]), json!(true), "bad JSON argv"),
        (
            json!(["sql=builtin", "sql=builtin"]),
            json!(true),
            "duplicate language",
        ),
        (json!("sql=builtin"), json!(true), "adapters not an array"),
        (
            json!([{ "sql": "builtin" }]),
            json!(true),
            "spec not a string",
        ),
        (json!(["sql=builtin"]), json!("yes"), "import not a bool"),
    ] {
        let bad = json!({
            "repo_id": "poly", "repo_root": root, "adapters": adapters, "import": import,
        });
        let resp = post_repo(&server, &admin, &bad).await;
        assert_eq!(
            resp.status,
            StatusCode::BAD_REQUEST,
            "{why}: {}",
            resp.text()
        );
        assert_eq!(resp.json()["error"]["code"], json!("bad_request"), "{why}");
    }
    let rootless = post_repo(
        &server,
        &admin,
        &json!({ "repo_id": "poly", "adapters": ["sql=builtin"], "import": true }),
    )
    .await;
    assert_eq!(
        rootless.status,
        StatusCode::BAD_REQUEST,
        "{}",
        rootless.text()
    );
    // A well-formed route the server cannot run fails the import (422) and is rolled back.
    let unrunnable = post_repo(
        &server,
        &admin,
        &json!({
            "repo_id": "poly", "repo_root": root, "adapters": ["klingon=builtin"], "import": true,
        }),
    )
    .await;
    assert_eq!(
        unrunnable.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        unrunnable.text()
    );
    not_registered("after malformed or failed onboarding");
    let unknown = server.client.get("/v1/repos/poly/head", Some(&admin)).await;
    assert_eq!(unknown.status, StatusCode::NOT_FOUND, "{}", unknown.text());

    // Onboard: register + persist adapters + initial import, answered once `main` exists.
    let created = post_repo(&server, &admin, &onboard).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text());
    let created = created.json();
    assert_eq!(created["repo_id"], json!("poly"), "{created}");
    assert_eq!(created["imported"], json!(true), "{created}");
    let root_commit = created["commit_id"].as_str().unwrap().to_string();
    assert!(created["containers"].as_u64().unwrap() >= 5, "{created}");
    assert!(
        created["symbols"].as_u64().unwrap() > FIXTURE_SYMBOLS as u64,
        "{created}"
    );
    let status = server
        .client
        .get("/v1/repos/poly/import-status", Some(&reader))
        .await;
    assert_eq!(status.status, StatusCode::OK, "{}", status.text());
    assert_eq!(
        status.json()["import"]["state"],
        json!("succeeded"),
        "{}",
        status.text()
    );

    // The adapter specs are persisted in registry.json (and survive a fresh registry open).
    let on_disk: Value = serde_json::from_slice(&std::fs::read(&registry_json).unwrap()).unwrap();
    let persisted = on_disk["repos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["repo_id"] == json!("poly"))
        .unwrap_or_else(|| panic!("poly missing from registry.json: {on_disk}"))
        .clone();
    let expected_adapters: Vec<(String, Vec<String>)> = vec![
        ("markdown".to_string(), vec!["builtin".to_string()]),
        ("config".to_string(), vec!["builtin".to_string()]),
        ("sql".to_string(), vec!["builtin".to_string()]),
        (py_lang.clone(), py_argv.clone()),
        ("text".to_string(), vec!["builtin:**".to_string()]),
    ];
    assert_eq!(persisted["adapters"], json!(expected_adapters), "{on_disk}");
    assert_eq!(persisted["repo_root"], json!(canonical_root), "{on_disk}");
    let reopened = registry::RepoRegistry::open_at(server.dir.join("data")).unwrap();
    assert_eq!(
        reopened.get_entry("poly").unwrap().adapters,
        expected_adapters
    );
    drop(reopened);

    // A duplicate repo_id is 409 (with or without import, any ASCII case) and changes nothing.
    let dup = post_repo(&server, &admin, &onboard).await;
    assert_eq!(dup.status, StatusCode::CONFLICT, "{}", dup.text());
    assert_eq!(dup.json()["error"]["code"], json!("conflict"));
    for plain in [json!({ "repo_id": "poly" }), json!({ "repo_id": "POLY" })] {
        let resp = post_repo(&server, &admin, &plain).await;
        assert_eq!(
            resp.status,
            StatusCode::CONFLICT,
            "{plain}: {}",
            resp.text()
        );
    }

    // ZERO restart: the same running server serves SGP over HTTP on the new repo.
    let sgp = server.sgp("poly", &committer).await;
    assert_eq!(head_commit(&sgp).await, root_commit);
    let containers = sgp.ok("list_containers", json!({})).await;
    let paths: BTreeSet<String> = containers["containers"]
        .as_array()
        .unwrap_or_else(|| panic!("list_containers: {containers}"))
        .iter()
        .map(|c| c["path"].as_str().unwrap().to_string())
        .collect();
    for path in [
        "app.py",
        "util.py",
        "README.md",
        "settings.toml",
        "schema.sql",
    ] {
        assert!(paths.contains(path), "{path} not imported: {paths:?}");
    }
    let found = sgp
        .ok(
            "search_symbols",
            json!({ "query": "sym_07", "mode": "exact" }),
        )
        .await;
    let hit = &found["matches"][0];
    assert_eq!(hit["path"], json!("app.py"), "{found}");
    let sym_07 = hit["symbol_id"].as_str().unwrap().to_string();
    let sql = sgp
        .ok(
            "search_symbols",
            json!({ "query": "orders", "mode": "exact", "path_prefix": "schema.sql" }),
        )
        .await;
    assert!(
        !sql["matches"].as_array().unwrap().is_empty(),
        "SQL builtin indexed nothing: {sql}"
    );

    // begin_tx -> write_symbol -> commit lands on the freshly onboarded repo.
    let tx_id = sgp.ok("begin_tx", json!({})).await["tx_id"].clone();
    sgp.ok(
        "write_symbol",
        json!({ "tx_id": tx_id, "symbol_id": sym_07, "body": sym_body(7, 700) }),
    )
    .await;
    let commit_result = sgp
        .ok(
            "commit",
            json!({ "tx_id": tx_id, "message": "first edit after HTTPS onboarding" }),
        )
        .await;
    let new_head = head_commit(&sgp).await;
    assert_ne!(new_head, root_commit, "{commit_result}");
    let read = sgp.ok("read_symbol", json!({ "symbol_id": sym_07 })).await;
    assert!(
        read["symbol"]["body"].as_str().unwrap().contains("700"),
        "{read}"
    );
    let log = log_commits(&sgp).await;
    assert_eq!(log.len(), 2, "{log:?}");
    assert_eq!(log[0]["agent_id"], json!("vm-onboard"), "{log:?}");
    assert_eq!(
        log[1]["agent_id"],
        json!("ops"),
        "import authored by the admin: {log:?}"
    );

    // The REST listing shows the new repo; the pre-existing repo is unaffected.
    let listed = server.client.get("/v1/repos", Some(&admin)).await.json();
    assert_eq!(listed["count"], json!(2), "{listed}");
    let repo_a = server
        .client
        .get("/v1/repos/repo-a/head", Some(&reader))
        .await;
    assert_eq!(repo_a.status, StatusCode::OK, "{}", repo_a.text());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn post_repo_default_text_edits_and_promotes_a_mixed_repo_byte_exact() {
    let server = boot_server("default-text", &[]).await;
    let admin = server.token("ops", auth::Role::Admin, &["*"]);
    let root = server.dir.join("source");
    std::fs::create_dir_all(&root).unwrap();
    let files = [
        ("Spec.tla", "\u{feff}---- MODULE Spec ----\r\n===="),
        ("Design.bsv", "package Design;\nendpackage\n"),
        ("Cargo.lock", "version = 4\n"),
        ("lib.rs", "pub fn value() -> u8 { 1 }\n"),
        (
            "schema.sql",
            "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
        ),
    ];
    for (path, body) in files {
        std::fs::write(root.join(path), body).unwrap();
    }
    std::fs::write(root.join("bin"), b"binary\0").unwrap();
    let register = |id: &str| json!({"repo_id": id, "repo_root": root, "import": true});
    let response = post_repo(&server, &admin, &register("mixed")).await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    assert_eq!(response.json()["containers"], json!(files.len()));

    let sgp = server.sgp("mixed", &admin).await;
    let base = head_commit(&sgp).await;
    let initial = sgp.ok("list_containers", json!({})).await;
    let containers = initial["containers"].as_array().unwrap();
    for (path, _) in files {
        assert!(
            containers
                .iter()
                .any(|container| container["path"] == path && container["language"] == "text"),
            "{path} must be owned by the fallback: {initial}"
        );
    }

    let tx = sgp.ok("begin_tx", json!({})).await["tx_id"].clone();
    let edits = [
        ("Spec.tla", "MODULE Spec", "MODULE Updated"),
        ("lib.rs", "1", "2"),
    ];
    for (path, old, new) in edits {
        let outline = sgp.ok("read_container", json!({"path": path})).await;
        let symbol_id = &outline["outline"][0]["symbol_id"];
        assert!(symbol_id.is_string(), "{outline}");
        sgp.ok(
            "replace_in_symbol",
            json!({"tx_id": tx, "symbol_id": symbol_id, "old": old, "new": new}),
        )
        .await;
    }
    assert_eq!(head_commit(&sgp).await, base);
    let exe = std::env::current_exe().unwrap();
    let staged = sgp
        .ok(
            "run_tests",
            json!({
                "tx_id": tx,
                "command": exe,
                "args": ["--exact", "--nocapture", "projected_bytes_probe", "--", "Spec.tla", "lib.rs"],
            }),
        )
        .await;
    assert_eq!(staged["passed"], true, "{staged}");
    let expected = "\u{feff}---- MODULE Updated ----\r\n====pub fn value() -> u8 { 2 }\n";
    assert_projected_bytes(&staged, expected.as_bytes());
    sgp.ok("commit", json!({"tx_id": tx})).await;
    assert_ne!(head_commit(&sgp).await, base);

    let exported = server.dir.join("exported");
    sgp.ok("export_git", json!({"out_dir": exported})).await;
    for (path, body) in files {
        let expected = edits
            .iter()
            .find(|(edited, _, _)| *edited == path)
            .map_or_else(|| body.to_owned(), |(_, old, new)| body.replace(old, new));
        assert_eq!(
            std::fs::read(exported.join(path)).unwrap(),
            expected.as_bytes()
        );
        assert_eq!(std::fs::read(root.join(path)).unwrap(), body.as_bytes());
    }

    let promoted = server
        .client
        .request(
            Method::POST,
            "/v1/repos/mixed/adapters",
            Some(&admin),
            &[],
            Some(&json!({"adapters": ["sql=builtin"]})),
        )
        .await;
    assert_eq!(promoted.status, StatusCode::OK, "{}", promoted.text());
    let after = sgp.ok("list_containers", json!({})).await;
    let containers = after["containers"].as_array().unwrap();
    let schema: Vec<_> = containers
        .iter()
        .filter(|container| container["path"] == "schema.sql")
        .collect();
    assert_eq!(schema.len(), 1, "{after}");
    assert_eq!(schema[0]["language"], "sql");
    let run = sgp
        .ok(
            "run_tests",
            json!({
                "command": exe,
                "args": ["--exact", "--nocapture", "projected_bytes_probe", "--", "schema.sql"],
            }),
        )
        .await;
    assert_eq!(run["passed"], true, "{run}");
    assert_projected_bytes(&run, files[4].1.as_bytes());

    let mut disabled = register("opt-out");
    disabled["adapters"] = json!(["sql=builtin"]);
    disabled["default_text_fallback"] = json!(false);
    let response = post_repo(&server, &admin, &disabled).await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    assert_eq!(response.json()["containers"], 1);

    let cli_data = server.dir.join("cli-data");
    let cli = sace_host::command(env!("CARGO_BIN_EXE_sace-server"))
        .args(["repo", "register", "--id", "mixed", "--data-dir"])
        .arg(&cli_data)
        .arg("--root")
        .arg(&root)
        .arg("--import")
        .output()
        .unwrap();
    assert!(
        cli.status.success(),
        "{}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let registration: Value = serde_json::from_slice(&cli.stdout).unwrap();
    assert_eq!(registration["adapters"], json!([["text", ["builtin:**"]]]));
    assert!(registration["imported_commit_id"].is_string());
}

/// Bearer token the Git REST stub accepts.
const GIT_STUB_TOKEN: &str = "tok-git-cli";

fn git_stub_authorized(headers: &HeaderMap) -> bool {
    headers
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        == Some(format!("Bearer {GIT_STUB_TOKEN}").as_str())
}

/// Stand-in for the issue #58 `GET /v1/repos/{repo}/git/status` endpoint: enforces Bearer auth
/// and echoes what the CLI sent.
async fn git_stub_status(
    axum::extract::Path(repo): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<BTreeMap<String, String>>,
    headers: HeaderMap,
) -> (StatusCode, axum::Json<Value>) {
    if !git_stub_authorized(&headers) {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"error": "unauthorized"})),
        );
    }
    (
        StatusCode::OK,
        axum::Json(json!({"repo": repo, "query": query, "ahead": 0, "behind": 3})),
    )
}

/// Stand-in for the issue #58 `POST /v1/repos/{repo}/git/pull` endpoint: enforces Bearer auth,
/// echoes the JSON body, and answers `409` with conflicting symbol ids for branch `conflict`.
async fn git_stub_pull(
    axum::extract::Path(repo): axum::extract::Path<String>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> (StatusCode, axum::Json<Value>) {
    if !git_stub_authorized(&headers) {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"error": "unauthorized"})),
        );
    }
    if body["branch"] == "conflict" {
        return (
            StatusCode::CONFLICT,
            axum::Json(json!({
                "merged": false,
                "conflicts": [{"symbol_id": "sym_zeta", "reason": "both edited"}, {"symbol_id": "sym_alpha"}]
            })),
        );
    }
    (
        StatusCode::OK,
        axum::Json(json!({"merged": true, "repo": repo, "request": body})),
    )
}

/// Run the real `sace-server` binary (with `$SACE_TOKEN` cleared unless `env_token` is set).
async fn run_cli(args: Vec<String>, env_token: Option<&str>) -> std::process::Output {
    let env_token = env_token.map(ToString::to_string);
    tokio::task::spawn_blocking(move || {
        let mut cmd = sace_host::command(env!("CARGO_BIN_EXE_sace-server"));
        cmd.args(&args).env_remove("SACE_TOKEN");
        if let Some(token) = env_token {
            cmd.env("SACE_TOKEN", token);
        }
        cmd.output().unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn git_status_and_pull_cli_use_bearer_https_and_exit_2_on_conflicts() {
    let pki = mint_pki();
    let dir = scratch_dir("git-cli");
    let router = axum::Router::new()
        .route(
            "/v1/repos/{repo}/git/status",
            axum::routing::get(git_stub_status),
        )
        .route(
            "/v1/repos/{repo}/git/pull",
            axum::routing::post(git_stub_pull),
        );
    let addr = serve_https(router, server_tls_config(&pki, &dir)).await;
    let ca = dir.join("ca.pem");
    std::fs::write(&ca, &pki.ca_pem).unwrap();
    let url = format!("https://127.0.0.1:{}", addr.port());
    let ca = ca.display().to_string();
    let argv = |extra: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = extra.iter().map(ToString::to_string).collect();
        v.extend(["--url".to_string(), url.clone(), format!("--ca={ca}")]);
        v
    };
    let stdout_json = |out: &std::process::Output| -> Value {
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "stdout is not JSON ({e}): {}",
                String::from_utf8_lossy(&out.stdout)
            )
        })
    };
    let stderr = |out: &std::process::Output| String::from_utf8_lossy(&out.stderr).into_owned();

    // git status: --flag value and --flag=value, token via --token. An omitted tracking ref is
    // left to the server (the repo's sace.toml [bridges.git], else `origin-main`, #142).
    let out = run_cli(
        argv(&["git", "status", "--repo", "sace", "--token", GIT_STUB_TOKEN]),
        None,
    )
    .await;
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let status = stdout_json(&out);
    assert_eq!(status["repo"], "sace");
    assert_eq!(status["query"], json!({"target_ref": "main"}));
    assert_eq!(status["behind"], 3);

    // ... and via $SACE_TOKEN with overridden (percent-encoded) refs.
    let out = run_cli(
        argv(&[
            "git",
            "status",
            "--repo=sace",
            "--target-ref=dev",
            "--tracking-ref",
            "up/dev",
        ]),
        Some(GIT_STUB_TOKEN),
    )
    .await;
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        stdout_json(&out)["query"],
        json!({"target_ref": "dev", "tracking_ref": "up/dev"})
    );

    // git pull: default body (remote / branch / tracking ref left to the server), merged -> exit 0.
    let out = run_cli(
        argv(&["git", "pull", "--repo", "sace", "--token", GIT_STUB_TOKEN]),
        None,
    )
    .await;
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let pulled = stdout_json(&out);
    assert_eq!(pulled["merged"], true);
    assert_eq!(
        pulled["request"],
        json!({"target_ref": "main", "fetch": true})
    );

    // git pull with every option.
    let out = run_cli(
        argv(&[
            "git",
            "pull",
            "--repo",
            "sace",
            "--no-fetch",
            "--from=abc123",
            "--remote",
            "up",
            "--branch=feature",
            "--tracking-ref",
            "up-feature",
            "--target-ref",
            "dev",
        ]),
        Some(GIT_STUB_TOKEN),
    )
    .await;
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        stdout_json(&out)["request"],
        json!({"remote": "up", "branch": "feature", "tracking_ref": "up-feature",
               "target_ref": "dev", "fetch": false, "from": "abc123"})
    );

    // 409: the JSON still reaches stdout, the conflicting symbols reach stderr, exit 2.
    let out = run_cli(
        argv(&["git", "pull", "--repo", "sace", "--branch", "conflict"]),
        Some(GIT_STUB_TOKEN),
    )
    .await;
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert_eq!(stdout_json(&out)["merged"], false);
    let err = stderr(&out);
    assert!(err.contains("did NOT merge (HTTP 409)"), "{err}");
    let alpha = err.find("conflict: sym_alpha").unwrap();
    let zeta = err.find("conflict: sym_zeta").unwrap();
    assert!(alpha < zeta, "conflicts are listed sorted: {err}");

    // Fail closed: wrong token (401), missing token, missing --repo, https without --ca.
    let out = run_cli(
        argv(&["git", "pull", "--repo", "sace", "--token", "wrong"]),
        None,
    )
    .await;
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("401"), "{}", stderr(&out));
    let out = run_cli(argv(&["git", "status", "--repo", "sace"]), None).await;
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("missing required --token"),
        "{}",
        stderr(&out)
    );
    let out = run_cli(argv(&["git", "status", "--token", GIT_STUB_TOKEN]), None).await;
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("missing required --repo"),
        "{}",
        stderr(&out)
    );
    let out = run_cli(
        vec![
            "git".into(),
            "status".into(),
            "--repo".into(),
            "sace".into(),
            "--url".into(),
            url.clone(),
        ],
        Some(GIT_STUB_TOKEN),
    )
    .await;
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("ca_pem"), "{}", stderr(&out));
    let out = run_cli(vec!["git".into(), "fetch".into()], None).await;
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("unknown git subcommand"),
        "{}",
        stderr(&out)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// Run `git` in `dir` with a fixed identity and no prompts; returns trimmed stdout.
fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=SACE Test",
            "-c",
            "user.email=test@sace.invalid",
        ])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "init.defaultBranch=main",
            "-c",
            "pull.rebase=false",
        ])
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct PartialLinkFixture {
    language: &'static str,
    caller_path: &'static str,
    base_caller: &'static str,
    edited_caller: &'static str,
    target_path: &'static str,
    moved_target_path: Option<&'static str>,
    target: &'static str,
}

const PARTIAL_LINK_PY: PartialLinkFixture = PartialLinkFixture {
    language: "python",
    caller_path: "a.py",
    base_caller: "from b import callee\n\ndef caller():\n    return callee()\n",
    edited_caller: "from b import callee\n\ndef caller():\n    return callee() + 1\n",
    target_path: "b.py",
    moved_target_path: None,
    target: "def callee():\n    return 1\n",
};

const PARTIAL_LINK_TS: PartialLinkFixture = PartialLinkFixture {
    language: "typescript",
    caller_path: "a.ts",
    base_caller: "import { callee } from './b';\nexport function caller() { return callee(); }\n",
    edited_caller: "import { callee } from './b';\nexport function caller() { return callee() + 1; }\n",
    target_path: "b.ts",
    moved_target_path: None,
    target: "export function callee() { return 1; }\n",
};

fn commit_partial_link_fixture_edits(
    repo: &Path,
    fixtures: &[PartialLinkFixture],
    target_tsconfig: Option<&str>,
) -> BTreeSet<&'static str> {
    let mut reimported = BTreeSet::new();
    for fixture in fixtures {
        reimported.insert(fixture.caller_path);
        std::fs::write(repo.join(fixture.caller_path), fixture.edited_caller).unwrap();
        if let Some(destination) = fixture.moved_target_path {
            let destination_path = repo.join(destination);
            std::fs::create_dir_all(destination_path.parent().unwrap()).unwrap();
            run_git(repo, &["mv", fixture.target_path, destination]);
            reimported.insert(destination);
        }
    }
    if let Some(target) = target_tsconfig {
        reimported.insert("tsconfig.json");
        std::fs::write(repo.join("tsconfig.json"), target).unwrap();
    }
    run_git(
        repo,
        &["commit", "-qam", "edit callers and any moved targets"],
    );
    reimported
}

fn sync_edit_and_compare_with_full_import(
    fixtures: &[PartialLinkFixture],
    tsconfigs: Option<(&str, &str)>,
) {
    use sace_adapter_md::{MarkdownAdapter, MarkdownOverlay};
    use sace_engine::{LanguageAdapter, ObjectStore, RouterAdapter};
    use sace_model::{DependencyEdge, EdgeKind, Snapshot};
    use sace_store_sqlite::SqliteStore;

    fn graph(snapshot: &Snapshot) -> BTreeMap<String, BTreeSet<DependencyEdge>> {
        snapshot
            .live_symbols()
            .map(|(id, symbol)| (id.clone(), symbol.refs.clone()))
            .collect()
    }

    let dir = scratch_dir("partial-links");
    let repo = dir.join("repo");
    std::fs::create_dir(&repo).unwrap();
    run_git(&repo, &["init", "-q", "-b", "main"]);
    for fixture in fixtures {
        std::fs::write(repo.join(fixture.caller_path), fixture.base_caller).unwrap();
        std::fs::write(repo.join(fixture.target_path), fixture.target).unwrap();
    }
    if let Some((base, _)) = tsconfigs {
        std::fs::write(repo.join("tsconfig.json"), base).unwrap();
    }
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-qm", "base"]);

    let router = RouterAdapter::new()
        .with("python", Box::new(sace_adapter_py::PyAdapter::new()))
        .with(
            "typescript",
            Box::new(sace_adapter_ts::TsAdapter::with_repo_root(repo.clone())),
        );
    let adapter = MarkdownOverlay::new(Box::new(router), MarkdownAdapter::new());
    let base = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    let mut store = SqliteStore::open(dir.join("sace.db"), 8).unwrap();
    store.ensure_root(base, "main").unwrap();

    let reimported =
        commit_partial_link_fixture_edits(&repo, fixtures, tsconfigs.map(|(_, target)| target));
    let target_commit = run_git(&repo, &["rev-parse", "HEAD"]);
    let base_commit = run_git(&repo, &["rev-parse", "HEAD~1"]);
    if tsconfigs.is_some() {
        run_git(&repo, &["checkout", "--detach", &base_commit]);
    }

    let report = sace_git::sync_from_git(
        &mut store,
        &adapter,
        &repo,
        &base_commit,
        Some(&target_commit),
        "main",
        None,
    )
    .unwrap();
    assert_eq!(
        report
            .reimported_files
            .iter()
            .map(String::as_str)
            .collect::<BTreeSet<_>>(),
        reimported
    );
    assert!(report.commit.is_some());
    let (_, synced) = store.head_snapshot("main").unwrap();
    for fixture in fixtures {
        let symbol = |name: &str| {
            synced
                .live_symbols()
                .find(|(_, sv)| sv.language == fixture.language && sv.display_name == name)
                .unwrap()
                .1
        };
        let caller = symbol("caller");
        let target = symbol("callee");
        assert!(
            caller.refs.contains(&DependencyEdge {
                to: target.symbol_id.clone(),
                kind: EdgeKind::Calls,
            }),
            "{} caller refs: {:?}",
            fixture.language,
            caller.refs
        );
        assert!(
            store
                .reverse_callers_in_snapshot(&synced.snapshot_id, &target.symbol_id)
                .unwrap()
                .contains(&caller.symbol_id)
        );
    }

    if tsconfigs.is_some() {
        run_git(&repo, &["checkout", "--detach", &target_commit]);
    }
    let full = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    assert_eq!(graph(&synced), graph(&full));
    for (id, container) in &full.containers {
        assert_eq!(synced.containers[id].dep_order, container.dep_order, "{id}");
    }
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn git_sync_preserves_python_calls_to_an_unchanged_file() {
    sync_edit_and_compare_with_full_import(&[PARTIAL_LINK_PY], None);
}

#[test]
fn git_sync_preserves_typescript_calls_to_an_unchanged_file() {
    sync_edit_and_compare_with_full_import(&[PARTIAL_LINK_TS], None);
}

#[test]
fn git_sync_refs_match_full_import_in_a_python_and_typescript_repo() {
    sync_edit_and_compare_with_full_import(&[PARTIAL_LINK_PY, PARTIAL_LINK_TS], None);
}

#[test]
fn git_sync_links_python_callers_to_a_producer_moved_into_a_package() {
    sync_edit_and_compare_with_full_import(
        &[PartialLinkFixture {
            moved_target_path: Some("b/__init__.py"),
            ..PARTIAL_LINK_PY
        }],
        None,
    );
}

#[test]
fn git_sync_links_typescript_callers_to_a_producer_moved_into_an_index() {
    sync_edit_and_compare_with_full_import(
        &[PartialLinkFixture {
            moved_target_path: Some("b/index.ts"),
            ..PARTIAL_LINK_TS
        }],
        None,
    );
}

#[test]
fn git_sync_uses_the_target_commits_tsconfig_for_import_aliases() {
    sync_edit_and_compare_with_full_import(
        &[PartialLinkFixture {
            base_caller: "import { callee } from '@callee';\nexport function caller() { return callee(); }\n",
            edited_caller: "import { callee } from '@callee';\nexport function caller() { return callee() + 1; }\n",
            moved_target_path: Some("b/index.ts"),
            ..PARTIAL_LINK_TS
        }],
        Some((
            r#"{"compilerOptions":{"paths":{"@callee":["./b.ts"]}}}"#,
            r#"{"compilerOptions":{"paths":{"@callee":["./b/index.ts"]}}}"#,
        )),
    );
}

#[test]
fn git_sync_resolves_a_new_export_in_an_existing_module() {
    use sace_adapter_md::{MarkdownAdapter, MarkdownOverlay};
    use sace_engine::{LanguageAdapter, RouterAdapter};
    use sace_model::{EdgeKind, Snapshot};
    use sace_store_sqlite::SqliteStore;

    let scratch = sace_host::ScratchDir::new("git-new-export").unwrap();
    let repo = scratch.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    run_git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("producer.ts"), "function added() { return 1; }\n").unwrap();
    std::fs::write(
        repo.join("consumer.ts"),
        "import { added } from './producer';\nexport function caller() { return added(); }\n",
    )
    .unwrap();
    run_git(&repo, &["add", "-A"]);
    run_git(&repo, &["commit", "-qm", "base"]);
    let from = run_git(&repo, &["rev-parse", "HEAD"]);
    let router = RouterAdapter::new().with(
        "typescript",
        Box::new(sace_adapter_ts::TsAdapter::with_repo_root(repo.clone())),
    );
    let adapter = MarkdownOverlay::new(Box::new(router), MarkdownAdapter::new());
    let root = repo.to_str().unwrap();
    let previous = adapter.import_repo(root).unwrap();
    let caller = previous
        .live_symbols()
        .find(|(_, symbol)| symbol.display_name == "caller")
        .unwrap()
        .1;
    assert!(
        caller
            .refs
            .iter()
            .any(|edge| edge.kind == EdgeKind::Unresolved)
    );
    let caller_id = caller.symbol_id.clone();
    let mut store = SqliteStore::open(scratch.path().join("sace.db"), 8).unwrap();
    store.ensure_root(previous, "main").unwrap();

    std::fs::write(
        repo.join("producer.ts"),
        "export function added() { return 1; }\n",
    )
    .unwrap();
    run_git(&repo, &["commit", "-qam", "add export"]);
    let to = run_git(&repo, &["rev-parse", "HEAD"]);
    sace_git::sync_from_git(&mut store, &adapter, &repo, &from, Some(&to), "main", None).unwrap();
    let (_, synced) = store.head_snapshot("main").unwrap();
    assert!(
        synced.symbols[&caller_id]
            .refs
            .iter()
            .any(|edge| edge.kind == EdgeKind::Calls)
    );
    let full = adapter.import_repo(root).unwrap();
    let graph = |snapshot: &Snapshot| {
        snapshot
            .live_symbols()
            .map(|(id, symbol)| (id.clone(), symbol.refs.clone()))
            .collect::<BTreeMap<_, _>>()
    };
    assert_eq!(graph(&synced), graph(&full));
}

/// A teammate's merged GitHub PR: in their own clone, rewrite `sym_NN` of `app.py` to return
/// `value`, commit and push to the bare `origin`. Returns the pushed SHA.
fn teammate_push(clone: &Path, i: usize, value: usize) -> String {
    run_git(clone, &["pull", "--quiet", "--ff-only", "origin", "main"]);
    let app = clone.join("app.py");
    let source = std::fs::read_to_string(&app).unwrap();
    let old = format!("def sym_{i:02}():\n    return {i}\n");
    assert!(source.contains(&old), "teammate edits pristine sym_{i:02}");
    std::fs::write(&app, source.replace(&old, &sym_body(i, value))).unwrap();
    run_git(
        clone,
        &["commit", "--quiet", "-am", &format!("teammate: sym_{i:02}")],
    );
    run_git(clone, &["push", "--quiet", "origin", "main"]);
    run_git(clone, &["rev-parse", "HEAD"])
}

/// A bare `origin` seeded from a fixture checkout (the server's `repo_root` of `repo_id`, with
/// `origin` as its remote), a teammate clone of it, and `repo_id` registered via `--import`
/// (so `origin-main` and its Git cursor exist). Returns the teammate clone and the seed SHA.
fn seed_git_remote(server: &TestServer, repo_id: &str) -> (PathBuf, String) {
    let root = server.dir.join("src").join(repo_id);
    write_fixture_repo(&root);
    run_git(&root, &["init", "--quiet"]);
    run_git(&root, &["config", "core.autocrlf", "false"]);
    run_git(&root, &["add", "-A"]);
    run_git(&root, &["commit", "--quiet", "-m", "seed"]);
    let seed_sha = run_git(&root, &["rev-parse", "HEAD"]);
    let origin = server.dir.join(format!("{repo_id}-origin.git"));
    run_git(
        &server.dir,
        &[
            "clone",
            "--quiet",
            "--bare",
            root.to_str().unwrap(),
            origin.to_str().unwrap(),
        ],
    );
    run_git(
        &root,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    run_git(&root, &["fetch", "--quiet", "origin"]);
    let teammate = server.dir.join(format!("{repo_id}-teammate"));
    run_git(
        &server.dir,
        &[
            "clone",
            "--quiet",
            "--config",
            "core.autocrlf=false",
            origin.to_str().unwrap(),
            teammate.to_str().unwrap(),
        ],
    );
    server
        .state
        .registry
        .import_repo_with_adapters(repo_id, &root, "seed", python_adapters())
        .unwrap();
    (teammate, seed_sha)
}

/// Issue #58 over real HTTPS: `GET /v1/repos/{repo}/git/status` and `POST .../git/pull` against
/// a real temp Git remote. RBAC (`Read` may read status but gets `403` on pull; `Commit` and
/// `Admin` succeed), a teammate's pushed commit symbol-merged into a `main` that has a
/// concurrent local SACE commit (both survive, SSE sees the merge HEAD), and a same-symbol
/// conflict answered `409` with the `PullReport` while `main` stays untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn git_status_and_pull_over_https_merge_a_real_remote_and_409_on_conflicts() {
    let server = boot_server("git-pull", &[]).await;

    let (teammate, seed_sha) = seed_git_remote(&server, "gitrepo");

    let reader = server.token("viewer", auth::Role::Read, &["gitrepo"]);
    let committer = server.token("vm-puller", auth::Role::Commit, &["gitrepo"]);
    let admin = server.token("ops", auth::Role::Admin, &["*"]);
    let outsider = server.token("other", auth::Role::Commit, &["repo-x"]);
    let status_url = "/v1/repos/gitrepo/git/status";
    let pull_url = "/v1/repos/gitrepo/git/pull";
    let status = |token: String| {
        let client = server.client.clone();
        async move { client.get(status_url, Some(&token)).await }
    };
    let pull = |token: String, body: Value| {
        let client = server.client.clone();
        async move {
            client
                .request(Method::POST, pull_url, Some(&token), &[], Some(&body))
                .await
        }
    };

    // Right after `--import`: origin-main == main, cursor = the seed SHA.
    for token in [&reader, &committer, &admin] {
        let resp = status(token.clone()).await;
        assert_eq!(resp.status, StatusCode::OK, "{}", resp.text());
        let body = resp.json();
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["repo"], json!("gitrepo"));
        assert_eq!(body["target_ref"], json!("main"));
        assert_eq!(body["tracking_ref"], json!("origin-main"));
        assert_eq!(body["tracking_commit_id"], body["target_commit_id"]);
        assert_eq!(body["last_synced_git_sha"], json!(seed_sha));
        assert_eq!(body["tracking_is_ancestor_of_target"], json!(true));
        assert_eq!(body["target_ahead_commits"], json!(0));
    }
    let missing = server
        .client
        .get(
            &format!("{status_url}?tracking_ref=git/up/dev"),
            Some(&reader),
        )
        .await;
    assert_eq!(missing.status, StatusCode::OK, "{}", missing.text());
    assert_eq!(missing.json()["tracking_commit_id"], Value::Null);
    assert_eq!(missing.json()["last_synced_git_sha"], Value::Null);
    assert_eq!(
        server.client.get(status_url, None).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(status(outsider.clone()).await.status, StatusCode::FORBIDDEN);

    // RBAC on pull: Read and other-repo tokens are refused before anything runs.
    assert_eq!(
        pull(reader.clone(), json!({})).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        pull(outsider.clone(), json!({})).await.status,
        StatusCode::FORBIDDEN
    );

    // A local SACE agent commits sym_03 while a teammate pushes sym_02 to GitHub.
    let sgp = server.sgp("gitrepo", &committer).await;
    let ids = symbol_ids(&sgp, "app.py").await;
    commit_symbol_edit(&sgp, &ids["sym_03"], &sym_body(3, 333), "local sym_03").await;
    let teammate_sha = teammate_push(&teammate, 2, 222);
    let ahead = status(reader.clone()).await.json();
    assert_eq!(ahead["target_ahead_commits"], json!(1), "{ahead}");

    let events = server
        .client
        .send(
            Method::GET,
            "/v1/repos/gitrepo/events?since_seq=0",
            Some(&reader),
            &[],
            None,
        )
        .await;
    assert_eq!(events.status(), StatusCode::OK);

    // Commit role pulls with all defaults (fetch origin/main -> origin-main -> merge into main).
    let resp = pull(committer.clone(), json!({})).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.text());
    let body = resp.json();
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["repo"], json!("gitrepo"));
    let report = &body["report"];
    assert_eq!(report["fetched"], json!(true), "{report}");
    assert_eq!(report["merged"], json!(true), "{report}");
    assert_eq!(report["conflicts"], json!([]), "{report}");
    assert_eq!(report["sync"]["git_to"], json!(teammate_sha), "{report}");
    let merge_commit = report["merge_commit"]["commit_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(head_commit(&sgp).await, merge_commit);
    let read = |id: String| {
        let sgp = &sgp;
        async move {
            let r = sgp.ok("read_symbol", json!({ "symbol_id": id })).await;
            r["symbol"]["body"].as_str().unwrap().to_string()
        }
    };
    assert!(
        read(ids["sym_02"].clone()).await.contains("return 222"),
        "teammate edit landed"
    );
    assert!(
        read(ids["sym_03"].clone()).await.contains("return 333"),
        "local edit kept"
    );
    let log = log_commits(&sgp).await;
    assert_eq!(log[0]["agent_id"], json!("vm-puller"), "{log:?}");

    // SSE subscribers saw the local commit, then the pull's new HEAD.
    let seen = read_sse_events(events, 2, Duration::from_secs(10)).await;
    let last = seen
        .last()
        .unwrap_or_else(|| panic!("no SSE events: {seen:?}"));
    assert_eq!(last["commit_id"], json!(merge_commit), "{seen:?}");
    assert_eq!(last["agent_id"], json!("vm-puller"), "{seen:?}");
    assert_eq!(last["kind"], json!("commit"), "{seen:?}");

    let synced = status(reader.clone()).await.json();
    assert_eq!(
        synced["last_synced_git_sha"],
        json!(teammate_sha),
        "{synced}"
    );
    assert_eq!(
        synced["tracking_is_ancestor_of_target"],
        json!(true),
        "{synced}"
    );
    assert_eq!(
        synced["tracking_commit_id"], report["tracking_commit_id"],
        "{synced}"
    );

    // Same symbol edited on both sides: 409 with the full report, main untouched, mirror synced.
    commit_symbol_edit(&sgp, &ids["sym_05"], &sym_body(5, 777), "local sym_05").await;
    let conflict_sha = teammate_push(&teammate, 5, 555);
    let before = head_commit(&sgp).await;
    let resp = pull(
        admin.clone(),
        json!({ "remote": "origin", "branch": "main" }),
    )
    .await;
    assert_eq!(resp.status, StatusCode::CONFLICT, "{}", resp.text());
    let body = resp.json();
    assert_eq!(body["ok"], json!(false));
    assert_eq!(body["error"]["code"], json!("merge_conflict"));
    assert_eq!(body["report"]["merged"], json!(false));
    assert!(
        !body["report"]["conflicts"].as_array().unwrap().is_empty(),
        "{body}"
    );
    assert_eq!(body["report"]["sync"]["git_to"], json!(conflict_sha));
    assert_eq!(
        head_commit(&sgp).await,
        before,
        "a conflicted pull never moves main"
    );
    assert!(read(ids["sym_05"].clone()).await.contains("return 777"));
    let diverged = status(reader.clone()).await.json();
    assert_eq!(
        diverged["last_synced_git_sha"],
        json!(conflict_sha),
        "{diverged}"
    );
    assert_eq!(
        diverged["tracking_is_ancestor_of_target"],
        json!(false),
        "{diverged}"
    );

    // Bad input is 400 before any Git work.
    for bad in [
        json!({ "remote": "--upload-pack=x" }),
        json!({ "tracking_ref": "main" }),
    ] {
        assert_eq!(
            pull(committer.clone(), bad).await.status,
            StatusCode::BAD_REQUEST
        );
    }
    let _ = std::fs::remove_dir_all(&server.dir);
}

/// Issue #95 over real HTTPS: a pull must leave the registered `repo_root` checkout on the pulled
/// commit, so `run_tests` sees the teammate's unadapted files (`.lean`), never the stale copy.
/// Covers the REST pull (`git pull` CLI path) and the admin SGP `pull_from_git` tool pointed at
/// the server's own `repo_root`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn git_pull_fast_forwards_repo_root_so_run_tests_sees_unadapted_files() {
    let server = boot_server("git-pull-worktree", &[]).await;
    let (teammate, seed_sha) = seed_git_remote(&server, "gitroot");
    let root = server.dir.join("src").join("gitroot");
    let committer = server.token("vm-puller", auth::Role::Commit, &["gitroot"]);
    let admin = server.token("ops", auth::Role::Admin, &["*"]);
    let lean_b = "theorem pulled : True := trivial -- commit B\n";
    let lean_c = "theorem pulled : True := trivial -- commit C\n";
    let push_lean = |content: &str, i: usize, value: usize| {
        std::fs::create_dir_all(teammate.join("proofs")).unwrap();
        std::fs::write(teammate.join("proofs/pulled.lean"), content).unwrap();
        run_git(&teammate, &["add", "proofs/pulled.lean"]);
        teammate_push(&teammate, i, value)
    };

    // Teammate commit B touches BOTH an adapted file (app.py) and an unadapted one (.lean).
    let sha_b = push_lean(lean_b, 2, 222);
    assert_eq!(run_git(&root, &["rev-parse", "HEAD"]), seed_sha);
    let resp = server
        .client
        .request(
            Method::POST,
            "/v1/repos/gitroot/git/pull",
            Some(&committer),
            &[],
            Some(&json!({})),
        )
        .await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.text());
    let report = resp.json()["report"].clone();
    assert_eq!(report["merged"], json!(true), "{report}");
    assert_eq!(report["worktree"]["status"], json!("advanced"), "{report}");
    assert_eq!(report["worktree"]["to"], json!(sha_b), "{report}");
    assert_eq!(run_git(&root, &["rev-parse", "HEAD"]), sha_b);
    assert_eq!(
        std::fs::read_to_string(root.join("proofs/pulled.lean")).unwrap(),
        lean_b
    );

    // run_tests overlays main's snapshot onto repo_root: it sees commit B's unadapted file.
    let exe = std::env::current_exe().unwrap();
    let sgp = server.sgp("gitroot", &committer).await;
    let run = sgp
        .ok(
            "run_tests",
            json!({
                "command": exe,
                "args": ["--exact", "--nocapture", "projected_bytes_probe", "--", "proofs/pulled.lean"],
            }),
        )
        .await;
    assert_eq!(run["exit_code"], json!(0), "{run}");
    assert_projected_bytes(&run, lean_b.as_bytes());

    // The admin SGP tool pointed at the server's own repo_root advances it the same way.
    let sha_c = push_lean(lean_c, 4, 444);
    let pull_resp = server
        .client
        .request(
            Method::POST,
            "/v1/repos/gitroot/git/pull",
            Some(&admin),
            &[],
            Some(&json!({})),
        )
        .await;
    assert_eq!(
        pull_resp.status,
        StatusCode::OK,
        "git pull: {}",
        pull_resp.text()
    );
    let pulled = pull_resp.json()["report"].clone();
    assert_eq!(pulled["merged"], json!(true), "{pulled}");
    assert_eq!(pulled["worktree"]["status"], json!("advanced"), "{pulled}");
    assert_eq!(run_git(&root, &["rev-parse", "HEAD"]), sha_c);
    let run = sgp
        .ok(
            "run_tests",
            json!({
                "command": exe,
                "args": ["--exact", "--nocapture", "projected_bytes_probe", "--", "proofs/pulled.lean"],
            }),
        )
        .await;
    assert_projected_bytes(&run, lean_c.as_bytes());
    let _ = std::fs::remove_dir_all(&server.dir);
}

/// Issue #58 end to end with NO stubs: the real `sace-server git status|pull` CLI binary against
/// the real `build_router` over rcgen HTTPS and a real bare Git `origin`. A clean symbol merge
/// exits 0 with the wrapped `{ ok, repo, report }` JSON; a same-symbol conflict is the real
/// `409 merge_conflict` reply, exit code 2, and the conflicting `symbol_id` on stderr while
/// `main` stays untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn git_cli_status_and_pull_against_the_real_rest_router_exit_0_then_2_on_conflict() {
    let server = boot_server("git-cli-real", &[]).await;
    let (teammate, seed_sha) = seed_git_remote(&server, "clirepo");
    let committer = server.token("cli-puller", auth::Role::Commit, &["clirepo"]);
    let reader = server.token("cli-viewer", auth::Role::Read, &["clirepo"]);
    let url = format!("https://127.0.0.1:{}", server.client.addr.port());
    let ca = format!("--ca={}", server.ca_pem_path.display());
    let argv = |extra: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = extra.iter().map(ToString::to_string).collect();
        v.extend([
            "--url".to_string(),
            url.clone(),
            ca.clone(),
            "--repo".to_string(),
        ]);
        v.push("clirepo".to_string());
        v
    };
    let stdout_json = |out: &std::process::Output| -> Value {
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "stdout is not JSON ({e}): {}",
                String::from_utf8_lossy(&out.stdout)
            )
        })
    };
    let stderr = |out: &std::process::Output| String::from_utf8_lossy(&out.stderr).into_owned();

    // `git status` right after `--import`: in sync with the seed commit.
    let out = run_cli(argv(&["git", "status", "--token", &committer]), None).await;
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let status = stdout_json(&out);
    assert_eq!(status["ok"], json!(true), "{status}");
    assert_eq!(status["repo"], json!("clirepo"), "{status}");
    assert_eq!(status["last_synced_git_sha"], json!(seed_sha), "{status}");
    assert_eq!(
        status["tracking_is_ancestor_of_target"],
        json!(true),
        "{status}"
    );
    assert_eq!(status["target_ahead_commits"], json!(0), "{status}");

    // A local SACE commit on sym_03 while a teammate pushes sym_02: clean merge, exit 0.
    let sgp = server.sgp("clirepo", &committer).await;
    let ids = symbol_ids(&sgp, "app.py").await;
    commit_symbol_edit(&sgp, &ids["sym_03"], &sym_body(3, 333), "local sym_03").await;
    let teammate_sha = teammate_push(&teammate, 2, 222);
    let out = run_cli(argv(&["git", "pull", "--token", &committer]), None).await;
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let pulled = stdout_json(&out);
    assert_eq!(pulled["ok"], json!(true), "{pulled}");
    let report = &pulled["report"];
    assert_eq!(report["merged"], json!(true), "{pulled}");
    assert_eq!(report["outcome"], json!("merged"), "{pulled}");
    assert_eq!(report["conflicts"], json!([]), "{pulled}");
    assert_eq!(report["sync"]["git_to"], json!(teammate_sha), "{pulled}");
    assert_eq!(
        head_commit(&sgp).await,
        report["merge_commit"]["commit_id"].as_str().unwrap()
    );
    let read = |id: String| {
        let sgp = &sgp;
        async move {
            let r = sgp.ok("read_symbol", json!({ "symbol_id": id })).await;
            r["symbol"]["body"].as_str().unwrap().to_string()
        }
    };
    assert!(read(ids["sym_02"].clone()).await.contains("return 222"));
    assert!(read(ids["sym_03"].clone()).await.contains("return 333"));
    let out = run_cli(argv(&["git", "status"]), Some(&reader)).await;
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        stdout_json(&out)["last_synced_git_sha"],
        json!(teammate_sha)
    );

    // Same symbol on both sides: real 409 -> exit 2 naming the conflicting symbol_id.
    commit_symbol_edit(&sgp, &ids["sym_05"], &sym_body(5, 777), "local sym_05").await;
    let conflict_sha = teammate_push(&teammate, 5, 555);
    let before = head_commit(&sgp).await;
    let out = run_cli(
        argv(&["git", "pull", "--remote", "origin", "--branch", "main"]),
        Some(&committer),
    )
    .await;
    let err = stderr(&out);
    assert_eq!(out.status.code(), Some(2), "{err}");
    let body = stdout_json(&out);
    assert_eq!(body["ok"], json!(false), "{body}");
    assert_eq!(body["error"]["code"], json!("merge_conflict"), "{body}");
    assert_eq!(body["report"]["merged"], json!(false), "{body}");
    assert_eq!(body["report"]["outcome"], json!("conflicted"), "{body}");
    assert_eq!(
        body["report"]["sync"]["git_to"],
        json!(conflict_sha),
        "{body}"
    );
    assert!(err.contains("did NOT merge (HTTP 409)"), "{err}");
    assert!(err.contains("1 conflicting symbol(s)"), "{err}");
    assert!(
        err.contains(&format!("conflict: {}", ids["sym_05"])),
        "the conflicting symbol_id is printed: {err}"
    );
    assert_eq!(head_commit(&sgp).await, before, "main untouched");
    assert!(read(ids["sym_05"].clone()).await.contains("return 777"));

    // A Read token is refused by the real RBAC: generic failure, exit 1.
    let out = run_cli(argv(&["git", "pull", "--token", &reader]), None).await;
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));
    assert!(stderr(&out).contains("403"), "{}", stderr(&out));
    let _ = std::fs::remove_dir_all(&server.dir);
}

// ── Live adapter promotion (`POST /v1/repos/{repo}/adapters`) ────────────────────────────────

/// The opaque passthrough stdio fixture (`tests/fixtures/passthrough_adapter.py`) as an
/// adapter spec claiming `language`; `mangle` breaks its projection.
fn passthrough_adapter(language: &str, mangle: bool) -> (String, Vec<String>) {
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/passthrough_adapter.py");
    let python = sace_host::resolve_python(None)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let mut argv = vec![
        python,
        script.display().to_string(),
        "--language".to_string(),
        language.to_string(),
    ];
    if mangle {
        argv.push("--mangle".to_string());
    }
    (language.to_string(), argv)
}

/// `lang=["prog","arg",...]` (the JSON-argv spec form).
fn json_spec((language, argv): &(String, Vec<String>)) -> String {
    format!("{language}={}", serde_json::to_string(argv).unwrap())
}

const SHOP_SCHEMA: &str = "-- shop schema\nCREATE TABLE users (\n  id INT PRIMARY KEY,\n  email TEXT NOT NULL\n);\n\nCREATE TABLE orders (\n  id INT PRIMARY KEY,\n  user_id INT REFERENCES users(id)\n);\n";

/// Day 0: every file tracked as ONE opaque `text` document.
fn day0_text_snapshot(files: &[(&str, &str)]) -> sace_model::Snapshot {
    let mut snap = sace_model::Snapshot::default();
    for (path, body) in files {
        let slug: String = path
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let cid = format!("ctr_text_{slug}");
        let sid = format!("sym_text_{slug}__document");
        let mut ctr = sace_model::Container::new(cid.clone(), "text", "file", *path, true);
        ctr.members.push(sid.clone());
        ctr.rehash();
        let mut sv = sace_model::SymbolVersion {
            symbol_id: sid.clone(),
            alive: true,
            language: "text".into(),
            kind: "document".into(),
            display_name: (*path).to_string(),
            namespace: (*path).to_string(),
            container_id: cid.clone(),
            parent_id: None,
            visibility: "public".into(),
            body: (*body).to_string(),
            doc: String::new(),
            contract: sace_model::Contract::new("text", ""),
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        snap.containers.insert(cid, ctr);
        snap.symbols.insert(sid, sv);
    }
    snap.compute_id();
    snap
}

/// Serve an EXISTING data dir (a restarted `serve`) behind fresh HTTPS.
async fn reboot_server(dir: &Path) -> TestServer {
    let mut config = registry::RegistryConfig::new(dir.join("data"));
    config.compiler.max_workers = 1;
    let registry = registry::RepoRegistry::open(config, Arc::new(sace_sgp::SystemClock)).unwrap();
    let state = AppState::new(
        ServerConfig {
            data_dir: dir.join("data"),
            ..ServerConfig::default()
        },
        Arc::new(auth::TokenStore::new()),
        Arc::new(registry),
        Arc::new(metrics::ServerMetrics::new()),
    );
    let pki = mint_pki();
    let ca_pem_path = dir.join("ca2.pem");
    std::fs::write(&ca_pem_path, &pki.ca_pem).unwrap();
    let addr = serve_https(build_router(state.clone()), server_tls_config(&pki, dir)).await;
    TestServer {
        client: HttpsClient::new(addr, &pki.ca_der),
        state,
        dir: dir.to_path_buf(),
        ca_pem_path,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_adapter_promotion_over_https_rbac_rollback_zero_restart_and_persistence() {
    let server = boot_server("promote", &[]).await;
    let registry = &server.state.registry;
    registry
        .import_snapshot(
            registry
                .new_entry("shop", None, vec![passthrough_adapter("text", false)])
                .unwrap(),
            "seed",
            day0_text_snapshot(&[("db/schema.sql", SHOP_SCHEMA), ("NOTES.txt", "notes v1\n")]),
        )
        .unwrap();
    let root_admin = server.token("ops", auth::Role::Admin, &["*"]);
    let shop_admin = server.token("shop-admin", auth::Role::Admin, &["shop"]);
    let other_admin = server.token("other-admin", auth::Role::Admin, &["other"]);
    let committer = server.token("vm-1", auth::Role::Commit, &["shop"]);
    let reader = server.token("viewer", auth::Role::Read, &["shop"]);
    let uri = "/v1/repos/shop/adapters";
    let client = &server.client;
    let post = |token: Option<&str>, body: Value| {
        let token = token.map(str::to_string);
        async move {
            client
                .request(Method::POST, uri, token.as_deref(), &[], Some(&body))
                .await
        }
    };
    let sql = json!({ "adapters": ["sql=builtin"] });

    // RBAC first (401 / 403), then the wildcard gate on stdio command adapters.
    assert_eq!(
        post(None, sql.clone()).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        post(Some("sace_tok_bogus"), sql.clone()).await.status,
        StatusCode::UNAUTHORIZED
    );
    for token in [&reader, &committer, &other_admin] {
        let resp = post(Some(token), sql.clone()).await;
        assert_eq!(resp.status, StatusCode::FORBIDDEN, "{}", resp.text());
    }
    let mangled = json!({ "adapter": json_spec(&passthrough_adapter("sql", true)) });
    let resp = post(Some(&shop_admin), mangled.clone()).await;
    assert_eq!(
        resp.status,
        StatusCode::FORBIDDEN,
        "stdio needs `*`: {}",
        resp.text()
    );
    // 400 / 404 / 409.
    for bad in [
        json!({}),
        json!({ "adapters": [] }),
        json!({ "adapters": ["sql"] }),
        json!({ "adapters": ["sql=builtin", "sql=builtin"] }),
        json!({ "adapters": ["lua=builtin"] }),
    ] {
        let resp = post(Some(&shop_admin), bad.clone()).await;
        assert_eq!(
            resp.status,
            StatusCode::BAD_REQUEST,
            "{bad}: {}",
            resp.text()
        );
    }
    let missing = client
        .request(
            Method::POST,
            "/v1/repos/ghost/adapters",
            Some(&root_admin),
            &[],
            Some(&sql),
        )
        .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND, "{}", missing.text());
    let dup = json!({ "adapter": json_spec(&passthrough_adapter("text", false)) });
    let resp = post(Some(&root_admin), dup).await;
    assert_eq!(resp.status, StatusCode::CONFLICT, "{}", resp.text());

    // Two SGP agents are mid-transaction when the promotion lands.
    let sgp = server.sgp("shop", &committer).await;
    let before_head = head_commit(&sgp).await;
    let notes_doc = "sym_text_NOTES_txt__document";
    let schema_doc = "sym_text_db_schema_sql__document";
    let tx_unrelated = sgp.ok("begin_tx", json!({})).await["tx_id"].clone();
    sgp.ok(
        "replace_in_symbol",
        json!({ "tx_id": tx_unrelated, "symbol_id": notes_doc, "old": "notes v1", "new": "notes v2" }),
    )
    .await;
    let tx_promoted = sgp.ok("begin_tx", json!({})).await["tx_id"].clone();
    sgp.ok(
        "replace_in_symbol",
        json!({ "tx_id": tx_promoted, "symbol_id": schema_doc, "old": "email TEXT NOT NULL", "new": "email TEXT" }),
    )
    .await;

    // 422: a byte-mismatching adapter is refused; nothing is mutated anywhere.
    let registry_json = server.dir.join("data").join("registry.json");
    let registry_before = std::fs::read(&registry_json).unwrap();
    let resp = post(Some(&root_admin), mangled).await;
    assert_eq!(
        resp.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        resp.text()
    );
    let body = resp.json();
    assert_eq!(body["error"]["code"], json!("promotion_failed"));
    assert_eq!(body["error"]["path"], json!("db/schema.sql"));
    assert!(
        body["error"]["reason"]
            .as_str()
            .unwrap()
            .contains("byte-exact"),
        "{body}"
    );
    assert_eq!(head_commit(&sgp).await, before_head, "main untouched");
    assert_eq!(
        std::fs::read(&registry_json).unwrap(),
        registry_before,
        "registry untouched"
    );
    assert!(!server.dir.join("data").join("shop.promotion.json").exists());

    // 200: a repo-scoped admin promotes to the builtin SQL adapter, live.
    let resp = post(Some(&shop_admin), sql.clone()).await;
    assert_eq!(resp.status, StatusCode::OK, "{}", resp.text());
    let body = resp.json();
    assert_eq!(body["repo_id"], json!("shop"));
    assert_eq!(
        body["adapters_added"],
        json!([{ "language": "sql", "command": ["builtin"] }])
    );
    let promoted = body["promoted_containers"].as_array().unwrap();
    assert_eq!(promoted.len(), 1, "{body}");
    assert_eq!(promoted[0]["path"], json!("db/schema.sql"));
    assert_eq!(promoted[0]["from_language"], json!("text"));
    assert_eq!(promoted[0]["to_language"], json!("sql"));
    assert_eq!(promoted[0]["bytes"], json!(SHOP_SCHEMA.len()));
    assert!(body["symbols_created"].as_u64().unwrap() >= 2, "{body}");
    let commit_id = body["commit_id"].as_str().unwrap().to_string();
    assert_eq!(head_commit(&sgp).await, commit_id);
    let registry_after = String::from_utf8(std::fs::read(&registry_json).unwrap()).unwrap();
    assert!(registry_after.contains("\"sql\""), "{registry_after}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&registry_json)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // Zero restart: the SAME SGP session sees symbol-level SQL at once.
    let outline = symbol_ids(&sgp, "db/schema.sql").await;
    assert!(
        outline.contains_key("users") && outline.contains_key("orders"),
        "{outline:?}"
    );
    let users = outline["users"].as_str();
    let orders = outline["orders"].as_str();
    assert!(
        users.starts_with("sym_sql_") && users.ends_with("__table_users"),
        "unexpected SQL symbol id: {users}"
    );
    assert!(
        orders.starts_with("sym_sql_") && orders.ends_with("__table_orders"),
        "unexpected SQL symbol id: {orders}"
    );
    let found = sgp.ok("search_symbols", json!({ "query": "users" })).await;
    assert!(found.to_string().contains(users), "{found}");
    let callers = sgp.ok("callers", json!({ "symbol_id": users })).await;
    assert!(
        callers.to_string().contains(orders),
        "callers(users) = {callers}"
    );

    // The unrelated tx commits; the tx on the promoted container hits a standard conflict.
    let ok = sgp.tool("commit", json!({ "tx_id": tx_unrelated })).await;
    assert_eq!(ok["ok"], json!(true), "{ok}");
    let refused = sgp.tool("commit", json!({ "tx_id": tx_promoted })).await;
    assert_eq!(refused["ok"], json!(false), "{refused}");
    assert!(
        refused
            .to_string()
            .to_ascii_lowercase()
            .contains("conflict"),
        "{refused}"
    );
    // ... and a fresh symbol-level edit of the promoted AST commits through the SQL adapter.
    let edited = "-- shop schema\nCREATE TABLE users (\n  id INT PRIMARY KEY,\n  email TEXT NOT NULL,\n  name TEXT\n);\n";
    commit_symbol_edit(&sgp, users, edited, "add users.name").await;
    let read = sgp.ok("read_symbol", json!({ "symbol_id": users })).await;
    assert!(
        read["symbol"]["body"]
            .as_str()
            .unwrap()
            .contains("name TEXT"),
        "{read}"
    );

    // Restart: registry.json carries the new adapter; SGP symbol queries keep working.
    let rebooted = reboot_server(&server.dir).await;
    let ops = rebooted.token("ops", auth::Role::Admin, &["*"]);
    let sgp2 = rebooted.sgp("shop", &ops).await;
    let found = sgp2
        .ok("search_symbols", json!({ "query": "orders" }))
        .await;
    assert!(found.to_string().contains(orders), "{found}");
    assert_eq!(
        rebooted.state.registry.get_entry("shop").unwrap().adapters[1],
        ("sql".to_string(), vec!["builtin".to_string()])
    );
    let again = rebooted
        .client
        .request(Method::POST, uri, Some(&ops), &[], Some(&sql))
        .await;
    assert_eq!(
        again.status,
        StatusCode::CONFLICT,
        "already registered after restart"
    );
}

/// Gate of [`GatedPython`]: every gated call reports itself on `entered`, then waits until the
/// test opens the gate.
#[derive(Default)]
struct AdapterGate {
    open: std::sync::Mutex<bool>,
    opened: std::sync::Condvar,
    entered: std::sync::Mutex<Option<std::sync::mpsc::Sender<&'static str>>>,
}

impl AdapterGate {
    fn hold(&self, method: &'static str) {
        if let Some(sent) = self.entered.lock().unwrap().as_ref() {
            let _ = sent.send(method);
        }
        // Bounded (~1 min) without reading a clock: 20 ms waits.
        let mut open = self.open.lock().unwrap();
        for _ in 0..3_000 {
            if *open {
                break;
            }
            open = self
                .opened
                .wait_timeout(open, Duration::from_millis(20))
                .unwrap()
                .0;
        }
    }

    fn release(&self) {
        *self.open.lock().unwrap() = true;
        self.opened.notify_all();
    }
}

/// The real Python sidecar behind a gate: with `gate`, its symbol analysis and validation (the
/// slow compiler calls of `write_symbol` / `preview_tx`) block until the gate opens. Every
/// other method passes straight through. One sidecar answers one call at a time.
struct GatedPython {
    inner: sace_adapter_stdio::StdioAdapter,
    gate: Option<Arc<AdapterGate>>,
    fixture_moves: bool,
}

impl GatedPython {
    fn spawn(repo_root: &Path, gate: Option<Arc<AdapterGate>>) -> Self {
        let (_, command) = python_adapters().remove(0);
        let rest: Vec<&str> = command[1..].iter().map(String::as_str).collect();
        let root = repo_root.display().to_string();
        let inner = sace_adapter_stdio::StdioAdapter::spawn_with_env(
            "python",
            sace_engine::SoundnessMode::DynamicPartial,
            &command[0],
            &rest,
            &[("SACE_REPO_ROOT", root.as_str())],
        )
        .unwrap();
        Self {
            inner,
            gate,
            fixture_moves: false,
        }
    }

    fn with_fixture_moves(mut self) -> Self {
        self.fixture_moves = true;
        self
    }

    fn hold(&self, method: &'static str) {
        if let Some(gate) = &self.gate {
            gate.hold(method);
        }
    }
}

impl sace_engine::LanguageAdapter for GatedPython {
    fn language(&self) -> &str {
        self.inner.language()
    }
    fn soundness_mode(&self) -> sace_engine::SoundnessMode {
        self.inner.soundness_mode()
    }
    fn compute_derived_writes(
        &self,
        snapshot: &sace_model::Snapshot,
        writes: &BTreeMap<String, sace_model::SymbolVersion>,
    ) -> BTreeMap<String, sace_model::SymbolVersion> {
        self.inner.compute_derived_writes(snapshot, writes)
    }
    fn classify_compat(
        &self,
        old: &sace_model::Contract,
        new: &sace_model::Contract,
    ) -> sace_engine::CompatClass {
        self.inner.classify_compat(old, new)
    }
    fn impacted(&self, snapshot: &sace_model::Snapshot, target: &String) -> BTreeSet<String> {
        self.inner.impacted(snapshot, target)
    }
    fn validate_scoped(
        &self,
        overlay: &sace_model::Snapshot,
        to_check: &BTreeSet<String>,
    ) -> Result<(), Vec<sace_model::Diagnostic>> {
        self.hold("validate_scoped");
        self.inner.validate_scoped(overlay, to_check)
    }
    fn project_container(
        &self,
        snapshot: &sace_model::Snapshot,
        container_id: &String,
    ) -> Result<sace_model::ProjectedContainer, String> {
        self.inner.project_container(snapshot, container_id)
    }
    fn analyze_symbol(
        &self,
        overlay: &sace_model::Snapshot,
        symbol: &sace_model::SymbolVersion,
    ) -> Result<(BTreeSet<sace_model::DependencyEdge>, sace_model::Contract), String> {
        self.hold("analyze_symbol");
        self.inner.analyze_symbol(overlay, symbol)
    }
    fn analyze_symbol_with_doc(
        &self,
        overlay: &sace_model::Snapshot,
        symbol: &sace_model::SymbolVersion,
    ) -> Result<sace_engine::SymbolAnalysis, String> {
        self.hold("analyze_symbol_with_doc");
        self.inner.analyze_symbol_with_doc(overlay, symbol)
    }
    fn parse_symbol(&self, body: &str) -> Result<sace_engine::ParsedSymbol, String> {
        self.hold("parse_symbol");
        self.inner.parse_symbol(body)
    }
    fn parse_symbol_in_language(
        &self,
        language: &str,
        body: &str,
    ) -> Result<sace_engine::ParsedSymbol, String> {
        self.hold("parse_symbol_in_language");
        self.inner.parse_symbol_in_language(language, body)
    }
    fn import_repo(&self, repo_root: &str) -> Result<sace_model::Snapshot, String> {
        self.inner.import_repo(repo_root)
    }
    fn language_for_path(&self, path: &str) -> Option<String> {
        self.inner.language_for_path(path)
    }
    fn finalize_contract(
        &self,
        symbol: &sace_model::SymbolVersion,
        contract: &sace_model::Contract,
    ) -> sace_model::Contract {
        self.inner.finalize_contract(symbol, contract)
    }
    fn analysis_seed_patterns(&self, symbol: &sace_model::SymbolVersion) -> Vec<String> {
        self.inner.analysis_seed_patterns(symbol)
    }
    fn link_partial_import(
        &self,
        context: &sace_model::Snapshot,
        partial: &mut sace_model::Snapshot,
    ) -> Result<(), String> {
        self.inner.link_partial_import(context, partial)
    }
    fn import_files(
        &self,
        repo_root: &str,
        rel_paths: &[String],
    ) -> Result<sace_model::Snapshot, String> {
        self.inner.import_files(repo_root, rel_paths)
    }
    fn plan_move_containers(
        &self,
        snapshot: &sace_model::Snapshot,
        moves: &[sace_engine::ContainerMoveRequest],
    ) -> Result<sace_engine::MovePlan, String> {
        if self.fixture_moves {
            return Ok(sace_engine::MovePlan {
                container_renames: moves
                    .iter()
                    .map(|request| sace_engine::ContainerRename {
                        from_path: request.from_path.clone(),
                        to_path: request.to_path.clone(),
                        external_imports: None,
                        symbol_rewrites: Vec::new(),
                    })
                    .collect(),
                ..sace_engine::MovePlan::default()
            });
        }
        self.inner.plan_move_containers(snapshot, moves)
    }
    fn rename_symbol_body(
        &self,
        language: &str,
        body: &str,
        old_name: &str,
        new_name: &str,
        is_definition: bool,
    ) -> Result<(String, usize), String> {
        sace_engine::LanguageAdapter::rename_symbol_body(
            &self.inner,
            language,
            body,
            old_name,
            new_name,
            is_definition,
        )
    }
}

/// Opens the gate when dropped (also on a panicking test).
struct OpenGateOnDrop(Arc<AdapterGate>);

impl Drop for OpenGateOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// A `read_symbol` result's body without its trailing newline.
fn body_of(read: &Value) -> &str {
    read["symbol"]["body"]
        .as_str()
        .unwrap_or_default()
        .trim_end()
}

/// Issue #64 over real HTTPS: while agent A's `write_symbol` sits in a slow adapter call on the
/// compiler pool's worker, agent B's `begin_tx`, tx-scoped and tx-free `read_symbol` and
/// `abort` all answer (A still blocked); a second mutation or a commit of A's OWN tx meanwhile
/// is refused `409` (`TX_BUSY`), and A's write lands exactly once (then previews and commits
/// through the pool).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn slow_adapter_staging_never_blocks_other_agents_over_https() {
    let server = boot_server("slow-adapter", &["repo-a"]).await;
    let repo = server.repo("repo-a");
    let root = server.dir.join("src").join("repo-a");
    let gate = Arc::new(AdapterGate::default());
    // A failed assertion must not leave A's call parked in the adapter.
    let _open_on_exit = OpenGateOnDrop(Arc::clone(&gate));
    let (sent, entered) = std::sync::mpsc::channel();
    *gate.entered.lock().unwrap() = Some(sent);
    // Distinct sidecars: an ungated guard (reads, Phase 2 guards) and gated pool workers.
    let workers: Vec<Arc<dyn sace_engine::LanguageAdapter>> = (0..repo.worker_count())
        .map(|_| {
            let w: Arc<dyn sace_engine::LanguageAdapter> =
                Arc::new(GatedPython::spawn(&root, Some(Arc::clone(&gate))));
            w
        })
        .collect();
    repo.install_routers(
        registry::LiveRouters {
            guard: Arc::new(GatedPython::spawn(&root, None)),
            // Staging runs on the fast AST lane (issue #100): gate it so A's write blocks there.
            fast: Arc::new(GatedPython::spawn(&root, Some(Arc::clone(&gate)))),
            workers,
        },
        repo.adapter_specs(),
    );
    let alice_token = server.token("slow-alice", auth::Role::Commit, &["repo-a"]);
    let bob_token = server.token("slow-bob", auth::Role::Commit, &["repo-a"]);
    let alice = Arc::new(server.sgp("repo-a", &alice_token).await);
    let bob = server.sgp("repo-a", &bob_token).await;
    let ids = symbol_ids(&bob, "app.py").await;
    let sym = ids["sym_03"].clone();
    let tx_a = alice.ok("begin_tx", json!({})).await["tx_id"].clone();

    // A's write blocks inside the gated worker's analysis.
    let write = {
        let (alice, sym, tx_a) = (Arc::clone(&alice), sym.clone(), tx_a.clone());
        tokio::spawn(async move {
            alice
                .tool(
                    "write_symbol",
                    json!({ "tx_id": tx_a, "symbol_id": sym, "body": sym_body(3, 303) }),
                )
                .await
        })
    };
    let wait_entered = || {
        entered
            .recv_timeout(Duration::from_mins(1))
            .expect("A never reached the slow adapter")
    };
    tokio::task::block_in_place(wait_entered);

    let bob_round = || async {
        let started = tokio::time::Instant::now();
        let tx_b = bob.ok("begin_tx", json!({})).await["tx_id"].clone();
        let read = bob
            .ok("read_symbol", json!({ "symbol_id": sym, "tx_id": tx_b }))
            .await;
        assert_eq!(body_of(&read), sym_body(3, 3).trim_end(), "{read}");
        let read = bob.ok("read_symbol", json!({ "symbol_id": sym })).await;
        assert_eq!(body_of(&read), sym_body(3, 3).trim_end(), "{read}");
        bob.ok("abort", json!({ "tx_id": tx_b })).await;
        started.elapsed()
    };
    let took = bob_round().await;
    assert!(took < Duration::from_secs(5), "agent B waited {took:?}");
    assert!(
        !write.is_finished(),
        "A's write finished before the gate opened"
    );

    // A's OWN tx is busy while its stage is in flight: a commit or second write is refused.
    for (tool, args) in [
        ("commit", json!({ "tx_id": tx_a, "message": "racing" })),
        (
            "write_symbol",
            json!({ "tx_id": tx_a, "symbol_id": ids["sym_04"], "body": sym_body(4, 404) }),
        ),
    ] {
        let (resp, rpc) = alice.call_raw(tool, &args, None).await;
        assert_eq!(resp.status, StatusCode::CONFLICT, "{tool}: {}", resp.text());
        assert!(
            rpc.pointer("/result/error/code") == Some(&json!("tx_busy"))
                || rpc.pointer("/result/error/detail/code") == Some(&json!("tx_busy")),
            "{rpc}"
        );
    }

    gate.release();
    let staged = write.await.unwrap();
    assert_eq!(staged["ok"], json!(true), "{staged}");
    let mine = alice
        .ok("read_symbol", json!({ "symbol_id": sym, "tx_id": tx_a }))
        .await;
    assert_eq!(body_of(&mine), sym_body(3, 303).trim_end(), "{mine}");
    let preview = alice.ok("preview_tx", json!({ "tx_id": tx_a })).await;
    assert_eq!(preview["would_commit"], json!(true), "{preview}");
    let landed = alice
        .ok(
            "commit",
            json!({ "tx_id": tx_a, "message": "slow but sound" }),
        )
        .await;
    assert!(landed["commit_id"].is_string(), "{landed}");
    let main = bob.ok("read_symbol", json!({ "symbol_id": sym })).await;
    assert_eq!(body_of(&main), sym_body(3, 303).trim_end(), "{main}");
    assert_eq!(repo.sgp().open_tx_count(), 0);
    assert!(repo.sgp().idle_readers() <= sace_server::repo_backend::SGP_MAX_IDLE_READERS);
    assert!(repo.sgp().readers_share_dep_cache());
}

/// Issue #66 over the real HTTP transport: hand-written JSON-RPC bodies sent over a raw
/// `std::net::TcpStream` to `build_router` (Bearer auth, `sgp_http` sessions, `repo_backend`
/// replies, the registry's built-in config + text adapters) stay byte-exact through
/// `replace_in_symbol`, `write_symbol`, `commit`, `read_symbol`, `log_commits` and surgical
/// `export_git`. The sync twin over `SgpServer` + `SqliteStore` + stdio framing is
/// `crates/sace-sim/tests/it/escape_fidelity_e2e.rs`.
///
/// The agent tool layer that authors this file decodes a lone backslash-u-XXXX sequence before
/// SACE sees it (the upstream #66 root cause), so every lone backslash-u escape TEXT here is
/// spelled `%U` and expanded by `fx`, and every fixture is pinned to numeric byte windows before
/// anything runs.
mod escape_fidelity_66 {
    use sace_server::auth::{Role, TokenStore};
    use sace_server::metrics::ServerMetrics;
    use sace_server::registry::{RegistryConfig, RepoRegistry, parse_adapter_specs};
    use sace_server::{AppState, ServerConfig, build_router};
    use serde_json::Value;
    use std::collections::{BTreeMap, BTreeSet};
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpStream};
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    const REPO: &str = "escape66";
    const TS: &str = "web/escapes.ts";
    const JSON: &str = "config/escapes.json";
    const TXT: &str = "notes/crlf.txt";
    /// The six ASCII bytes of the escape TEXT backslash-u-`00e9` (never the decoded `é`).
    const LIT_U00E9: &[u8] = &[0x5c, 0x75, 0x30, 0x30, 0x65, 0x39];
    /// Two backslashes, then `u00e9`: the TEXT of an escaped backslash before `u00e9`.
    const LIT_BS_U00E9: &[u8] = &[0x5c, 0x5c, 0x75, 0x30, 0x30, 0x65, 0x39];
    /// The six ASCII bytes of the JSON escape TEXT backslash-u-`001b`.
    const LIT_U001B: &[u8] = &[0x5c, 0x75, 0x30, 0x30, 0x31, 0x62];
    /// The escape TEXT `\x1b` (never the ESC control byte).
    const LIT_X1B: &[u8] = &[0x5c, 0x78, 0x31, 0x62];
    /// The escape TEXT `\r\n` (never CR LF).
    const LIT_R_N: &[u8] = &[0x5c, 0x72, 0x5c, 0x6e];
    /// Real UTF-8 `é` (U+00E9).
    const UTF8_E_ACUTE: &[u8] = &[0xc3, 0xa9];
    /// A real CR LF line ending.
    const CRLF: &[u8] = &[0x0d, 0x0a];
    /// The real ESC control byte (U+001B).
    const ESC: &[u8] = &[0x1b];

    /// `web/escapes.ts` (expanded by [`fx`]): a whole-file document of the built-in text adapter.
    const ESCAPES_TS: &str = r#"export const accent = "caf%U00e9";
export const literal = "caf\\u00e9";
export const esc = "\x1b[0m";
export const real = "café";
"#;
    /// `config/escapes.json` (expanded by [`fx`]): served by the REAL built-in config adapter,
    /// where a parse-and-re-emit would normalise its JSON escapes.
    const ESCAPES_JSON: &str = r#"{
  "accent": "caf%U00e9",
  "literal": "na\\u00efve",
  "esc": "%U001b[0m",
  "real": "café"
}
"#;
    /// The JSON accent value before the edit (expanded by [`fx`]).
    const ACCENT_OLD: &str = r#""caf%U00e9""#;

    /// Direct SGP `head` probe (establishes `X-Sace-Session`). Every template below is
    /// hand-written JSON TEXT whose escapes the server's JSON parser decodes exactly once.
    const INIT: &str = r#"{"steps":[{"op":"head"}]}"#;
    /// Direct SGP begin tx (`diff` inside a new tx with `keep_tx_on_error: true`).
    const BEGIN: &str =
        r#"{"tx":{"ref":"main","keep_tx_on_error":true},"steps":[{"op":"preview"}]}"#;
    /// Direct SGP `edit` (old/new) on the JSON accent entry (expanded by [`fx`]): `old`
    /// decodes to the escape TEXT, `new` to that TEXT followed by a real `é`.
    const REPLACE: &str = concat!(
        r#"{"tx":{"tx_id":TXID,"keep_tx_on_error":true},"steps":[{"op":"edit","target":"SID","#,
        r#""old":"\"caf\\u00e9\"","new":"\"caf\\u00e9 %U00e9\""}]}"#,
    );
    /// Direct SGP `edit` (body) of the whole TypeScript document (expanded by [`fx`]).
    const TS_WRITE: &str = concat!(
        r#"{"tx":{"tx_id":TXID,"keep_tx_on_error":true},"steps":[{"op":"edit","target":"SID","#,
        r#""body":"export const accent = \"caf\\u00e9\";\nexport const real = \"caf%U00e9\";\n"#,
        r#"export const esc = \"\\x1b[0m\";\nexport const nl = \"a\\nb\";\n"}]}"#,
    );
    /// Direct SGP `edit` (body) of the whole CRLF document (expanded by [`fx`]): real CR LF,
    /// the escape TEXT `\r\n` and a real ESC byte.
    const TXT_WRITE: &str = concat!(
        r#"{"tx":{"tx_id":TXID,"keep_tx_on_error":true},"steps":[{"op":"edit","target":"SID","#,
        r#""body":"crlf\r\nliteral \\r\\n\r\nesc %U001b[0m\r\n"}]}"#,
    );
    /// Direct SGP `commit` (expanded by [`fx`]): the message holds `%U00e9` (decodes to `é`)
    /// and an escaped backslash before `u00e9` (decodes to TEXT).
    const COMMIT: &str = concat!(
        r#"{"tx":{"tx_id":TXID,"keep_tx_on_error":true},"steps":[{"op":"commit","#,
        r#""message":"wire caf%U00e9 \\u00e9"}]}"#,
    );
    /// Direct SGP `read` symbol on `main`.
    const READ: &str = r#"{"steps":[{"op":"read","scope":"symbol","target":"SID","bodies":true}]}"#;
    /// Direct SGP `read` symbol inside an open tx.
    const READ_TX: &str = r#"{"tx":{"tx_id":TXID,"keep_tx_on_error":true},"steps":[{"op":"read","scope":"symbol","target":"SID","bodies":true}]}"#;
    /// Direct SGP `read` file outline of one file.
    const OUTLINE: &str = r#"{"steps":[{"op":"read","scope":"file","target":"PATH"}]}"#;
    /// Direct SGP `read` file projection (`bodies`) of one file.
    const PROJECT: &str =
        r#"{"steps":[{"op":"read","scope":"file","target":"PATH","bodies":true}]}"#;
    /// Direct SGP `export_git`, surgical, into `OUT` against `BASE`.
    const EXPORT: &str =
        r#"{"steps":[{"op":"export_git","out_dir":OUT,"surgical":true,"base_ref":"BASE"}]}"#;

    /// Expands every `%U` placeholder into a backslash and `u` (see the module docs).
    fn fx(template: &str) -> String {
        template.replace("%U", "\\u")
    }

    /// True when `needle` occurs in `hay` (byte-window search).
    fn has(hay: &[u8], needle: &[u8]) -> bool {
        hay.windows(needle.len()).any(|window| window == needle)
    }

    /// Byte-for-byte equality, printing both sides escaped on failure.
    fn assert_bytes(ctx: &str, actual: &[u8], expected: &[u8]) {
        assert!(
            actual == expected,
            "{ctx}: bytes differ\n  actual:   {:?}\n  expected: {:?}",
            String::from_utf8_lossy(actual),
            String::from_utf8_lossy(expected),
        );
    }

    /// A wire template (expanded by [`fx`]) with its ASCII placeholders (`TXID`, `SID`, `PATH`,
    /// `OUT`, `BASE`) substituted; its escape sequences are never touched.
    fn wire(template: &str, subs: &[(&str, &str)]) -> String {
        assert!(
            template.is_ascii(),
            "wire templates are pure ASCII: {template}"
        );
        subs.iter()
            .fold(fx(template), |text, &(from, to)| text.replace(from, to))
    }

    /// `notes/crlf.txt` (expanded): real CR LF endings, the escape TEXT and a real `é`.
    fn crlf_txt() -> String {
        fx("line one\r\ncaf%U00e9 literal\r\ncaf\u{e9} real\r\n")
    }

    /// The JSON accent value JSON decodes [`REPLACE`]'s `new` to.
    fn accent_new() -> String {
        fx("\"caf%U00e9 \u{e9}\"")
    }

    /// The TypeScript document JSON decodes [`TS_WRITE`] to.
    fn ts_body() -> String {
        fx(concat!(
            "export const accent = \"caf%U00e9\";\nexport const real = \"caf\u{e9}\";\n",
            "export const esc = \"\\x1b[0m\";\nexport const nl = \"a\\nb\";\n",
        ))
    }

    /// The CRLF document JSON decodes [`TXT_WRITE`] to.
    fn txt_body() -> String {
        "crlf\r\nliteral \\r\\n\r\nesc \u{1b}[0m\r\n".to_string()
    }

    /// The commit message JSON decodes [`COMMIT`] to.
    fn wire_message() -> String {
        fx("wire caf\u{e9} %U00e9")
    }

    /// Pins every fixture, wire template and expectation to numeric byte windows first.
    fn assert_fixture_bytes() {
        assert_eq!(fx("%U00e9").as_bytes(), LIT_U00E9);
        let pins: Vec<(&str, String, &[u8], bool)> = vec![
            ("ts text", fx(ESCAPES_TS), LIT_U00E9, true),
            ("ts bs", fx(ESCAPES_TS), LIT_BS_U00E9, true),
            ("ts x1b", fx(ESCAPES_TS), LIT_X1B, true),
            ("ts real", fx(ESCAPES_TS), UTF8_E_ACUTE, true),
            ("ts no ESC", fx(ESCAPES_TS), ESC, false),
            ("json text", fx(ESCAPES_JSON), LIT_U00E9, true),
            ("json u001b", fx(ESCAPES_JSON), LIT_U001B, true),
            ("json real", fx(ESCAPES_JSON), UTF8_E_ACUTE, true),
            ("json no ESC", fx(ESCAPES_JSON), ESC, false),
            ("accent old", fx(ACCENT_OLD), LIT_U00E9, true),
            ("notes CRLF", crlf_txt(), CRLF, true),
            ("notes text", crlf_txt(), LIT_U00E9, true),
            ("notes real", crlf_txt(), UTF8_E_ACUTE, true),
            ("replace bs", fx(REPLACE), LIT_BS_U00E9, true),
            ("replace text", fx(REPLACE), LIT_U00E9, true),
            ("ts write text", fx(TS_WRITE), LIT_U00E9, true),
            ("txt write u001b", fx(TXT_WRITE), LIT_U001B, true),
            ("commit bs", fx(COMMIT), LIT_BS_U00E9, true),
            ("accent new real", accent_new(), UTF8_E_ACUTE, true),
            ("accent new text", accent_new(), LIT_U00E9, true),
            ("ts body text", ts_body(), LIT_U00E9, true),
            ("ts body real", ts_body(), UTF8_E_ACUTE, true),
            ("ts body x1b", ts_body(), LIT_X1B, true),
            ("txt body ESC", txt_body(), ESC, true),
            ("txt body r n", txt_body(), LIT_R_N, true),
            ("txt body CRLF", txt_body(), CRLF, true),
            ("message real", wire_message(), UTF8_E_ACUTE, true),
            ("message text", wire_message(), LIT_U00E9, true),
        ];
        for (label, text, needle, present) in &pins {
            assert_eq!(
                has(text.as_bytes(), needle),
                *present,
                "fixture pin `{label}`: {text:?}"
            );
        }
    }

    /// Direct SGP reply, asserted successful; returns the first step's `result` (or envelope `result`).
    fn tool_result(reply: &Value) -> Value {
        assert_eq!(reply["ok"], serde_json::json!(true), "sgp refused: {reply}");
        reply
            .pointer("/result/steps/0/result")
            .cloned()
            .unwrap_or_else(|| reply["result"].clone())
    }

    /// Writes `files` (relative path, exact text) under `root`.
    fn write_repo(root: &Path, files: &[(&str, String)]) {
        for (rel, text) in files {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    /// Owned set of `items`.
    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    /// The string entries of a JSON array (the path lists of an `export_git` report).
    fn paths(list: &Value) -> BTreeSet<String> {
        let items = list
            .as_array()
            .unwrap_or_else(|| panic!("not an array: {list}"));
        items
            .iter()
            .map(|item| item.as_str().unwrap().to_string())
            .collect()
    }

    /// The only entry of `ids` (`what` names it on failure).
    fn one(ids: Vec<String>, what: &str) -> String {
        assert_eq!(ids.len(), 1, "expected exactly one {what}: {ids:?}");
        ids.into_iter().next().unwrap()
    }

    /// Raw HTTP/1.1 client of `POST /v1/repos/{REPO}/sgp`: every request body is the caller's
    /// exact bytes, and every reply is parsed from the exact bytes read off the socket.
    struct Http {
        addr: SocketAddr,
        token: String,
        session: Option<String>,
    }

    impl Http {
        /// One `POST` on a fresh connection: status, lower-cased headers and body bytes.
        fn post(&self, body: &[u8]) -> (u16, BTreeMap<String, String>, Vec<u8>) {
            let session = self
                .session
                .as_ref()
                .map_or_else(String::new, |id| format!("X-Sace-Session: {id}\r\n"));
            let head = format!(
                "POST /v1/repos/{REPO}/sgp HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\
                 Content-Type: application/json\r\nAccept: application/json\r\n\
                 Content-Length: {}\r\nConnection: close\r\n{session}\r\n",
                self.addr,
                self.token,
                body.len(),
            );
            let mut stream = TcpStream::connect(self.addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_mins(5)))
                .unwrap();
            stream.write_all(head.as_bytes()).unwrap();
            stream.write_all(body).unwrap();
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).unwrap();
            parse_http(&raw)
        }

        /// One `GET` on a fresh connection: asserts HTTP 200 and a JSON reply.
        fn get(&self, path: &str) -> Value {
            let head = format!(
                "GET {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\n\
                 Connection: close\r\n\r\n",
                self.addr, self.token,
            );
            let mut stream = TcpStream::connect(self.addr).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_mins(5)))
                .unwrap();
            stream.write_all(head.as_bytes()).unwrap();
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).unwrap();
            let (status, _, bytes) = parse_http(&raw);
            let text = String::from_utf8_lossy(&bytes);
            assert_eq!(status, 200, "GET {path} HTTP {status}: {text}");
            assert!(!has(&bytes, ESC), "raw ESC byte in a JSON reply: {text}");
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|e| panic!("reply is not JSON ({e}): {text}"))
        }

        /// One direct SGP request (hand-written JSON text); asserts HTTP 200 and a JSON reply.
        fn rpc(&self, body: &str) -> Value {
            let (status, _, bytes) = self.post(body.as_bytes());
            let text = String::from_utf8_lossy(&bytes);
            assert_eq!(status, 200, "HTTP {status}: {text}");
            // JSON forbids raw control characters in strings: an ESC byte must travel escaped.
            assert!(!has(&bytes, ESC), "raw ESC byte in a JSON reply: {text}");
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|e| panic!("reply is not JSON ({e}): {text}"))
        }

        /// One direct SGP step, asserted successful: returns the first step's `result`.
        fn tool(&self, body: &str) -> Value {
            tool_result(&self.rpc(body))
        }

        /// Symbol ids of the file `path` (SGP file outline), in file order.
        fn outline_ids(&self, path: &str) -> Vec<String> {
            let read = self.tool(&wire(OUTLINE, &[("PATH", path)]));
            let outline = read["outline"]
                .as_array()
                .unwrap_or_else(|| panic!("no outline for `{path}`: {read}"));
            outline
                .iter()
                .map(|member| member["symbol_id"].as_str().unwrap().to_string())
                .collect()
        }

        /// Projected text of the file `path` on `main`.
        fn projected(&self, path: &str) -> String {
            let read = self.tool(&wire(PROJECT, &[("PATH", path)]));
            let text = read["files"][path].as_str();
            text.unwrap_or_else(|| panic!("no `{path}` projection: {read}"))
                .to_string()
        }

        /// Symbol body on `main`, or inside the open tx `tx`.
        fn body(&self, symbol_id: &str, tx: Option<&str>) -> String {
            let request = match tx {
                Some(tx) => wire(READ_TX, &[("TXID", tx), ("SID", symbol_id)]),
                None => wire(READ, &[("SID", symbol_id)]),
            };
            let read = self.tool(&request);
            read.pointer("/symbols/0/symbol/body")
                .or_else(|| read.get("body"))
                .or_else(|| read.pointer("/symbol/body"))
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("no body: {read}"))
                .to_string()
        }
    }

    /// Status code, lower-cased headers and (de-chunked) body of one raw HTTP/1.1 response.
    fn parse_http(raw: &[u8]) -> (u16, BTreeMap<String, String>, Vec<u8>) {
        let split = raw
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap_or_else(|| panic!("no header terminator: {}", String::from_utf8_lossy(raw)));
        let head = std::str::from_utf8(&raw[..split]).unwrap();
        let mut lines = head.split("\r\n");
        let status = lines
            .next()
            .and_then(|line| line.split(' ').nth(1))
            .and_then(|code| code.parse::<u16>().ok())
            .unwrap_or_else(|| panic!("bad status line: {head}"));
        let headers: BTreeMap<String, String> = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
            .collect();
        let body = &raw[split + 4..];
        let chunked = headers
            .get("transfer-encoding")
            .is_some_and(|value| value.eq_ignore_ascii_case("chunked"));
        (
            status,
            headers,
            if chunked {
                dechunk(body)
            } else {
                body.to_vec()
            },
        )
    }

    /// Decodes a `Transfer-Encoding: chunked` body.
    fn dechunk(mut rest: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let eol = rest
                .windows(2)
                .position(|window| window == b"\r\n")
                .expect("chunk size line");
            let size_line = std::str::from_utf8(&rest[..eol]).unwrap();
            let size_hex = size_line.split(';').next().unwrap_or_default().trim();
            let size = usize::from_str_radix(size_hex, 16).unwrap();
            rest = &rest[eol + 2..];
            if size == 0 {
                return out;
            }
            out.extend_from_slice(&rest[..size]);
            rest = &rest[size + 2..];
        }
    }

    #[test]
    fn escape_bytes_survive_sace_server_http_jsonrpc_and_surgical_export() {
        assert_fixture_bytes();
        let dir = super::scratch_dir("escape66_http");
        let root = dir.join("repo");
        let fixture = [
            (TS, fx(ESCAPES_TS)),
            (JSON, fx(ESCAPES_JSON)),
            (TXT, crlf_txt()),
        ];
        write_repo(&root, &fixture);

        // ── The real server: registry + built-in adapters + token auth + the full router ──
        let mut config = RegistryConfig::new(dir.join("data"));
        config.compiler.max_workers = 1;
        let registry = RepoRegistry::open(config, Arc::new(sace_sgp::SystemClock)).unwrap();
        let specs = parse_adapter_specs(&["config=builtin", "text=builtin:.ts,.txt"]).unwrap();
        let root_cid = registry
            .import_repo_with_adapters(REPO, &root, "seed", specs)
            .unwrap()
            .commit_id;
        let auth = Arc::new(TokenStore::new());
        let token = auth
            .mint_token("escape-agent", Role::Admin, vec![REPO.to_string()])
            .unwrap()
            .token;
        let state = AppState::new(
            ServerConfig {
                data_dir: dir.join("data"),
                ..ServerConfig::default()
            },
            auth,
            Arc::new(registry),
            Arc::new(ServerMetrics::new()),
        );
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let addr = listener.local_addr().unwrap();
        runtime.spawn(async move {
            axum::serve(listener, build_router(state)).await.unwrap();
        });
        let mut http = Http {
            addr,
            token,
            session: None,
        };
        let (status, headers, body) = http.post(wire(INIT, &[]).as_bytes());
        assert_eq!(
            status,
            200,
            "initialize: {}",
            String::from_utf8_lossy(&body)
        );
        http.session = headers.get("x-sace-session").cloned();
        assert!(
            http.session.is_some(),
            "no X-Sace-Session header: {headers:?}"
        );

        // ── Import over HTTP: every projected file is the fixture's exact bytes ──
        for (path, text) in &fixture {
            let projected = http.projected(path);
            assert_bytes(
                &format!("HTTP imported {path}"),
                projected.as_bytes(),
                text.as_bytes(),
            );
        }
        let ts_doc = one(http.outline_ids(TS), TS);
        let notes_doc = one(http.outline_ids(TXT), TXT);
        let accent_old = fx(ACCENT_OLD);
        let holders: Vec<String> = http
            .outline_ids(JSON)
            .into_iter()
            .filter(|sid| http.body(sid, None).contains(&accent_old))
            .collect();
        let accent = one(holders, "JSON accent entry");
        let accent_after = http
            .body(&accent, None)
            .replacen(&accent_old, &accent_new(), 1);

        // ── ONE tx over HTTP, every edit a hand-written JSON body ──
        let tx = http.rpc(&wire(BEGIN, &[]))["result"]["tx_id"]
            .as_u64()
            .unwrap()
            .to_string();
        http.tool(&wire(REPLACE, &[("TXID", &tx), ("SID", &accent)]));
        http.tool(&wire(TS_WRITE, &[("TXID", &tx), ("SID", &ts_doc)]));
        http.tool(&wire(TXT_WRITE, &[("TXID", &tx), ("SID", &notes_doc)]));
        let edits = [
            (&accent, accent_after, "JSON accent"),
            (&ts_doc, ts_body(), TS),
            (&notes_doc, txt_body(), TXT),
        ];
        for (sid, want, what) in &edits {
            let body = http.body(sid, Some(tx.as_str()));
            assert_bytes(
                &format!("HTTP staged {what}"),
                body.as_bytes(),
                want.as_bytes(),
            );
        }
        http.tool(&wire(COMMIT, &[("TXID", &tx)]));
        for (sid, want, what) in &edits {
            let body = http.body(sid, None);
            assert_bytes(
                &format!("HTTP main {what}"),
                body.as_bytes(),
                want.as_bytes(),
            );
        }
        let log = http.get(&format!("/v1/repos/{REPO}/commits?limit=1"));
        let message = log
            .pointer("/result/commits/0/message")
            .or_else(|| log.pointer("/commits/0/message"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert_bytes(
            "HTTP commit message",
            message.as_bytes(),
            wire_message().as_bytes(),
        );

        // ── Surgical export_git over HTTP writes those exact bytes to disk ──
        let out = serde_json::to_string(&root).unwrap();
        let rep = http.tool(&wire(EXPORT, &[("BASE", &root_cid), ("OUT", &out)]));
        eprintln!("[#66] HTTP surgical export: {rep}");
        assert_eq!(
            paths(&rep["files_written"]),
            set(&[TS, JSON, TXT]),
            "{rep:#}"
        );
        assert!(
            paths(&rep["spliced"]).contains(JSON),
            "the config file must be spliced: {rep:#}"
        );
        let config_after = fixture[1].1.replacen(&accent_old, &accent_new(), 1);
        for (path, want) in [(TS, ts_body()), (JSON, config_after), (TXT, txt_body())] {
            let on_disk = std::fs::read(root.join(path)).unwrap();
            assert_bytes(&format!("HTTP exported {path}"), &on_disk, want.as_bytes());
        }
        runtime.shutdown_timeout(Duration::from_secs(5));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batch_discovery_is_available_to_read_tokens_over_https() {
    let server = boot_server("batch-reads", &["repo-a"]).await;
    let token = server.token("batch-reader", auth::Role::Read, &["repo-a"]);
    let ro = server.sgp("repo-a", &token).await;
    let search = ro
        .ok(
            "search_symbols",
            json!({ "queries": ["sym_01", "sym_0", "helper"], "kind": "function" }),
        )
        .await;
    let hits = search["matches"].as_array().unwrap();
    assert_eq!(hits[0]["name"], "sym_01");
    assert_eq!(hits.iter().filter(|hit| hit["name"] == "sym_01").count(), 1);
    assert!(hits.iter().any(|hit| hit["name"] == "helper"));

    let grep = ro
        .ok(
            "grep_graph",
            json!({ "patterns": ["return", "def sym_01"], "max_matches_per_pattern": 1, "path_prefix": "app.py" }),
        )
        .await;
    assert_eq!(grep["groups"].as_array().unwrap().len(), 2);
    for group in grep["groups"].as_array().unwrap() {
        assert_eq!(group["hits"].as_array().unwrap().len(), 1);
        let id = group["hits"][0]["symbol_id"].as_str().unwrap();
        assert_eq!(grep["symbols"][id]["path"], "app.py");
    }

    let batch = ro
        .ok("read_container", json!({ "paths": ["util.py", "app.py"] }))
        .await;
    assert_eq!(batch["containers"][0]["outline"][0]["name"], "helper");
    assert_eq!(batch["containers"][1]["path"], "app.py");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn read_role_can_call_neighborhood_over_sgp_but_cannot_commit() {
    let server = boot_server("sgp-neighborhood", &["repo-a"]).await;
    let token = server.token("graph-reader", auth::Role::Read, &["repo-a"]);
    let ro = server.sgp("repo-a", &token).await;

    let ids = symbol_ids(&ro, "app.py").await;
    let hood = ro
        .ok("read_neighborhood", json!({ "symbol_id": ids["sym_00"] }))
        .await;
    assert_eq!(hood["targets"][0]["symbol_id"], ids["sym_00"], "{hood}");

    let (denied, _) = ro
        .call_raw(
            "sgp",
            &json!({ "steps": [
                { "op": "edit", "target": ids["sym_00"], "body": sym_body(0, 999) },
                { "op": "commit", "message": "denied" },
            ] }),
            None,
        )
        .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sgp_concurrent_same_file_requests_use_the_two_phase_pool() {
    let server = boot_server("sgp-pool", &["repo-a"]).await;
    let repo = server.repo("repo-a");
    let token = server.token("sgp-writer", auth::Role::Commit, &["repo-a"]);
    let reader = server.sgp("repo-a", &token).await;
    let ids = symbol_ids(&reader, "app.py").await;
    let clients: Vec<_> =
        futures_util::future::join_all((0..8).map(|_| server.sgp("repo-a", &token))).await;

    let mut handles = Vec::new();
    for (i, client) in clients.into_iter().enumerate() {
        let symbol_id = ids[&format!("sym_{i:02}")].clone();
        handles.push(tokio::spawn(async move {
            let body = sym_body(i, 900 + i);
            for _attempt in 0..8 {
                let res = client
                    .tool(
                        "sgp",
                        json!({
                            "tx": { "ref": "main" },
                            "steps": [
                                { "op": "edit", "target": symbol_id, "body": body },
                                { "op": "commit", "message": format!("concurrent-{i}") },
                            ],
                        }),
                    )
                    .await;
                if res["ok"] == json!(true) {
                    return res["result"]["steps"][1]["result"]["commit_id"]
                        .as_str()
                        .unwrap()
                        .to_string();
                }
            }
            panic!("concurrent sgp commit {i} never landed");
        }));
    }
    let commits: BTreeSet<String> = futures_util::future::join_all(handles)
        .await
        .into_iter()
        .map(|r| r.unwrap())
        .collect();
    assert_eq!(commits.len(), 8);
    for i in 0..8 {
        let view = reader
            .ok(
                "read_symbol",
                json!({ "symbol_id": ids[&format!("sym_{i:02}")] }),
            )
            .await;
        assert!(
            body_of(&view).contains(&format!("return {}", 900 + i)),
            "{view}"
        );
    }
    assert_eq!(repo.sgp().open_tx_count(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_dashboard_is_embedded_and_reports_registered_repos() {
    let server = boot_server("status-dashboard", &["observed"]).await;
    #[cfg(feature = "experimental-ui")]
    {
        for path in ["/", "/ui"] {
            let page = server.client.get(path, None).await;
            assert_eq!(page.status, StatusCode::OK);
            assert_eq!(
                page.headers[http::header::CONTENT_TYPE],
                "text/html; charset=utf-8"
            );
            assert!(
                page.headers
                    .contains_key(http::header::CONTENT_SECURITY_POLICY)
            );
            assert!(
                page.text()
                    .contains("<title>SACE — Apollo Workbench</title>")
            );
            assert!(page.text().contains("/v1/status"));
            assert!(page.text().contains("/favicon.svg"));
            assert!(page.text().contains("--sace-bg-canvas"));
            assert!(page.text().contains("sessionStorage"));
            assert!(!page.text().contains("<script src="));
        }

        let favicon = server.client.get("/favicon.svg", None).await;
        assert_eq!(favicon.status, StatusCode::OK);
        assert_eq!(
            favicon.headers[http::header::CONTENT_TYPE],
            "image/svg+xml; charset=utf-8"
        );
        assert!(favicon.text().trim_start().starts_with("<svg"));
    }

    #[cfg(not(feature = "experimental-ui"))]
    {
        for path in ["/", "/ui", "/favicon.svg"] {
            let resp = server.client.get(path, None).await;
            assert_eq!(
                resp.status,
                StatusCode::NOT_FOUND,
                "UI route {path} must not be served without experimental-ui"
            );
        }
    }

    let status = server.client.get("/v1/status", None).await;
    assert_eq!(status.status, StatusCode::OK);
    assert_eq!(status.headers[http::header::CACHE_CONTROL], "no-store");
    let body = status.json();
    assert_eq!(body["ok"], true);
    assert!(body["uptime_seconds"].is_u64());
    assert!(body["process"].get("rss_bytes").is_some());
    assert!(body["process"].get("cpu_micros_total").is_some());
    assert!(body["memory_budget"]["effective_mib"].is_u64());
    assert_eq!(body["memory_budget"]["lanes"].as_array().unwrap().len(), 3);
    assert_eq!(body["compiler"]["active_workers"], 0);
    assert_eq!(body["compiler"]["queue_depth"], 0);
    assert_eq!(body["transactions"]["active"], 0);
    assert_eq!(body["transactions"]["leases"], 0);
    let repo = &body["repos"][0];
    assert_eq!(repo["repo_id"], "observed");
    assert!(repo["symbol_count"].as_u64().unwrap() > 0);
    assert!(repo["container_count"].as_u64().unwrap() > 0);
    assert!(repo["db_bytes"].as_u64().unwrap() > 0);
    assert!(repo["wal_bytes"].is_u64());
    assert!(
        repo["adapters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|adapter| adapter["language"] == "python")
    );
    assert!(repo["last_commit"]["commit_id"].is_string());
    assert!(repo["git_sync"]["state"].is_string());
    assert!(body["telemetry"]["calls"].is_u64());
    assert!(body["telemetry"]["estimated_tokens"].is_u64());
    // No call has been recorded yet: percentiles are unavailable, not zero.
    let recorded = body["telemetry"]["calls"].as_u64().unwrap() > 0;
    for percentile in ["p50_ms", "p95_ms"] {
        let value = &body["telemetry"][percentile];
        assert_eq!(
            (value.is_u64(), value.is_null()),
            (recorded, !recorded),
            "{percentile} = {value}"
        );
    }
    assert!(body["telemetry"]["tools"].is_array());
    let branches = repo["branches"].as_array().unwrap();
    assert!(
        branches
            .iter()
            .any(|branch| branch["name"] == "main" && branch["is_default"] == true)
    );
    let recent = repo["recent_commits"].as_array().unwrap();
    assert!(!recent.is_empty());
    assert!(recent[0]["commit_id"].is_string());
    assert!(recent[0]["parents"].is_array());
    assert!(recent[0]["changed_symbols"].is_u64());
    assert!(recent[0]["is_merge"].is_boolean());
    assert!(repo["merges_count"].is_u64());
    assert!(repo["active_agents"].is_array());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sgp_http_rbac_and_inline_error_cleanup() {
    let server = boot_server("sgp-rbac", &["repo-a"]).await;
    let repo = server.repo("repo-a");
    let read_token = server.token("sgp-read", auth::Role::Read, &["repo-a"]);
    let write_token = server.token("sgp-write", auth::Role::Commit, &["repo-a"]);
    let reader = server.sgp("repo-a", &read_token).await;
    let writer = server.sgp("repo-a", &write_token).await;
    let ids = symbol_ids(&reader, "app.py").await;
    let before = head_commit(&reader).await;
    let pins = repo.store().stats().active_pins;
    let edit_step = json!({ "op": "edit", "target": ids["sym_00"], "body": sym_body(0, 123) });
    let (denied, _) = reader
        .call_raw(
            "sgp",
            &json!({ "steps": [edit_step, { "op": "commit" }] }),
            None,
        )
        .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);

    for keep in [false, true] {
        let python = sace_host::resolve_python(None)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let failed = writer
            .tool(
                "sgp",
                json!({
                    "tx": { "ref": "main", "keep_tx_on_error": keep, "auto_abort_on_error": !keep },
                    "steps": [
                        { "op": "edit", "target": ids["sym_00"], "body": sym_body(0, 123) },
                        { "op": "test", "command": python, "args": ["-B", "-c", "from app import sym_00; assert sym_00() == 0"], "projection": "delta" },
                        { "op": "commit", "message": "should-not-land" },
                    ],
                }),
            )
            .await;
        assert_eq!(failed["ok"], false, "{failed}");
        assert_eq!(failed["result"]["tx_alive"], keep, "{failed}");
        assert_eq!(head_commit(&reader).await, before);
        if keep {
            let tx_id = &failed["result"]["tx_id"];
            let view = writer
                .ok(
                    "read_symbol",
                    json!({ "tx_id": tx_id, "symbol_id": ids["sym_00"] }),
                )
                .await;
            assert_eq!(body_of(&view), sym_body(0, 123).trim_end());
            writer.ok("abort", json!({ "tx_id": tx_id })).await;
        }
        assert_eq!(repo.sgp().open_tx_count(), 0);
        assert!(repo.tx_store().list_active(None).unwrap().is_empty());
        assert_eq!(repo.store().stats().active_pins, pins);
    }

    let committed = writer
        .ok(
            "sgp",
            json!({
                "tx": { "ref": "main" },
                "steps": [
                    { "op": "edit", "target": ids["sym_00"], "body": sym_body(0, 123) },
                    { "op": "commit", "message": "sgp commit" },
                ],
            }),
        )
        .await;
    assert_eq!(committed["steps"][1]["result"]["agent_id"], "sgp-write");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_dashboard_enforces_read_scope_and_reports_live_leases() {
    let server = boot_server("status-auth", &["allowed", "private"]).await;
    let mut state = server.state.clone();
    Arc::make_mut(&mut state.config).bind_addr = "0.0.0.0:8443".to_owned();
    let pki = mint_pki();
    let addr = serve_https(build_router(state), server_tls_config(&pki, &server.dir)).await;
    let client = HttpsClient::new(addr, &pki.ca_der);
    #[cfg(feature = "experimental-ui")]
    assert_eq!(client.get("/", None).await.status, StatusCode::OK);
    #[cfg(not(feature = "experimental-ui"))]
    assert_eq!(client.get("/", None).await.status, StatusCode::NOT_FOUND);
    for token in [None, Some("invalid")] {
        let response = client.get("/v1/status", token).await;
        assert_eq!(response.status, StatusCode::UNAUTHORIZED);
        assert!(
            response
                .headers
                .contains_key(http::header::WWW_AUTHENTICATE)
        );
        assert_eq!(response.headers[http::header::CACHE_CONTROL], "no-store");
    }

    let reader = server.token("status-reader", auth::Role::Read, &["allowed"]);
    let private_writer = server.token("private-writer", auth::Role::Commit, &["private"]);
    let allowed_writer = server.token("allowed-writer", auth::Role::Commit, &["allowed"]);
    for (repo, token) in [("allowed", &allowed_writer), ("private", &private_writer)] {
        let response = client
            .request(
                Method::POST,
                &format!("/v1/repos/{repo}/tx"),
                Some(token),
                &[],
                None,
            )
            .await;
        assert_eq!(response.status, StatusCode::CREATED, "{}", response.text());
    }
    let pool = server.repo("allowed");
    let worker = pool.compiler_pool().acquire().await.unwrap();
    let response = client.get("/v1/status", Some(&reader)).await;
    assert_eq!(response.status, StatusCode::OK);
    let status = response.json();
    assert_eq!(status["repos"].as_array().unwrap().len(), 1);
    assert_eq!(status["repos"][0]["repo_id"], "allowed");
    assert_eq!(status["repos"][0]["active_leases"], 1);
    assert!(
        status["repos"][0]["lease_agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|agent| agent == "allowed-writer")
    );
    assert!(
        status["repos"][0]["active_agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|agent| agent == "allowed-writer")
    );
    assert!(
        status["repos"][0]["adapters"]
            .as_array()
            .unwrap()
            .iter()
            .any(|adapter| adapter["language"] == "python" && adapter["health"] == "healthy")
    );
    assert_eq!(status["transactions"]["active"], 1);
    assert_eq!(status["transactions"]["leases"], 1);
    assert_eq!(status["compiler"]["active_workers"], 1);
    assert!(!response.text().contains("private"));
    drop(worker);

    let wildcard = server.token("status-all", auth::Role::Read, &[auth::ALL_REPOS]);
    let status = client.get("/v1/status", Some(&wildcard)).await.json();
    assert_eq!(status["repos"].as_array().unwrap().len(), 2);
    assert_eq!(status["transactions"]["leases"], 2);
    assert_eq!(status["compiler"]["active_workers"], 0);

    let first = SgpClient::connect(&client, "allowed", &allowed_writer)
        .await
        .unwrap();
    let second = SgpClient::connect(&client, "allowed", &allowed_writer)
        .await
        .unwrap();
    let first_tx = first.ok("begin_tx", json!({ "agent_id": "sol-01" })).await;
    let second_tx = second.ok("begin_tx", json!({ "agent_id": "sol-02" })).await;
    assert!(first_tx["tx_id"].is_u64());
    assert!(second_tx["tx_id"].is_u64());

    let (denied, _) = second
        .call_raw("abort", &json!({ "tx_id": first_tx["tx_id"] }), None)
        .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);

    let status = client.get("/v1/status", Some(&reader)).await.json();
    let repo = &status["repos"][0];
    assert_eq!(repo["active_leases"], 3);
    for field in ["active_agents", "lease_agents"] {
        let labels = repo[field].as_array().unwrap();
        assert!(labels.iter().any(|agent| agent == "allowed-writer/sol-01"));
        assert!(labels.iter().any(|agent| agent == "allowed-writer/sol-02"));
    }

    first
        .ok("abort", json!({ "tx_id": first_tx["tx_id"] }))
        .await;
    second
        .ok("abort", json!({ "tx_id": second_tx["tx_id"] }))
        .await;
    let status = client.get("/v1/status", Some(&reader)).await.json();
    assert_eq!(
        status["repos"][0]["lease_agents"],
        json!(["allowed-writer"])
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sgp_validation_failure_keeps_staging_only_on_request() {
    let server = boot_server("sgp-validation", &["repo-a"]).await;
    let repo = server.repo("repo-a");
    let token = server.token("sgp-writer", auth::Role::Commit, &["repo-a"]);
    let client = server.sgp("repo-a", &token).await;
    let ids = symbol_ids(&client, "app.py").await;
    let head = head_commit(&client).await;
    let pins = repo.store().stats().active_pins;
    for keep in [false, true] {
        let rejected = client
            .tool(
                "sgp",
                json!({
                    "tx": { "ref": "main", "keep_tx_on_error": keep, "auto_abort_on_error": !keep },
                    "steps": [
                        {
                            "op": "edit",
                            "target": ids["sym_05"],
                            "body": "def sym_05():\n    return undefined_helper_that_does_not_exist()\n",
                        },
                        { "op": "commit", "message": "broken" },
                    ],
                }),
            )
            .await;
        assert_eq!(rejected["ok"], false, "{rejected}");
        assert_eq!(rejected["result"]["tx_alive"], keep, "{rejected}");
        assert_eq!(head_commit(&client).await, head);
        if keep {
            let tx = &rejected["result"]["tx_id"];
            client
                .ok(
                    "write_symbol",
                    json!({
                        "tx_id": tx, "symbol_id": ids["sym_05"], "body": sym_body(5, 555),
                    }),
                )
                .await;
            let fixed = client.ok("commit", json!({ "tx_id": tx })).await;
            assert_eq!(fixed["parents"][0], head);
        }
        assert_eq!(repo.sgp().open_tx_count(), 0);
        assert!(repo.tx_store().list_active(None).unwrap().is_empty());
        assert_eq!(repo.store().stats().active_pins, pins);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn committed_diff_over_https_matches_read_role_sgp() {
    let server = boot_server("committed-diff", &["repo-a", "repo-b"]).await;
    let writer_token = server.token("diff-writer", auth::Role::Commit, &["repo-a"]);
    let reader_token = server.token("diff-reader", auth::Role::Read, &["repo-a"]);
    let outside_token = server.token("diff-outside", auth::Role::Read, &["repo-b"]);
    let writer = server.sgp("repo-a", &writer_token).await;
    let reader = server.sgp("repo-a", &reader_token).await;
    let base = head_commit(&writer).await;
    let ids = symbol_ids(&writer, "app.py").await;
    let tx = writer.ok("begin_tx", json!({})).await["tx_id"].clone();
    writer
        .ok(
            "write_symbol",
            json!({
                "tx_id": tx,
                "symbol_id": ids["sym_03"],
                "body": "def sym_03(extra=0):\n    return 33 + extra\n",
                "contract_surface": "def sym_03(extra=0): ..."
            }),
        )
        .await;
    let commit = writer.ok("commit", json!({ "tx_id": tx })).await;
    let target = commit["commit_id"].as_str().unwrap();
    let path = format!("/v1/repos/repo-a/diff?commit={target}");
    let client = &server.client;
    let response = client.get(&path, Some(&reader_token)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let result = response.json()["result"].clone();
    assert_eq!(result["from"], base);
    assert_eq!(result["to"], target);
    let symbols = result["symbols"].as_array().unwrap();
    assert_eq!(symbols.len(), 1, "{result}");
    assert_eq!(symbols[0]["symbol_id"], ids["sym_03"]);
    assert_eq!(symbols[0]["path"], "app.py");
    assert_eq!(symbols[0]["contract_changed"], true);
    let diff = symbols[0]["diff"].as_str().unwrap();
    assert!(diff.contains("-    return 3\n"), "{diff}");
    assert!(diff.contains("+    return 33 + extra\n"), "{diff}");
    assert_eq!(head_commit(&reader).await, target);

    let sgp = reader.ok("diff_refs", json!({ "commit_id": target })).await;
    assert_eq!(sgp, result);
    let range = format!("/v1/repos/repo-a/diff?from={base}&to={target}&path_prefix=util.py");
    let filtered = client.get(&range, Some(&reader_token)).await;
    assert_eq!(filtered.status, StatusCode::OK, "{}", filtered.text());
    assert_eq!(filtered.json()["result"]["symbols"], json!([]));
    assert_eq!(
        client.get(&path, None).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client.get(&path, Some(&outside_token)).await.status,
        StatusCode::FORBIDDEN
    );
}

/// Poll `GET /v1/repos/{repo}/import-status` until the import leaves `running`.
async fn wait_for_import(server: &TestServer, token: &str, repo_id: &str) -> Value {
    let path = format!("/v1/repos/{repo_id}/import-status");
    for _ in 0..900 {
        let status = server.client.get(&path, Some(token)).await;
        if status.status == StatusCode::OK {
            let import = status.json()["import"].clone();
            if import["state"] != json!("running") {
                return import;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("import of {repo_id} never finished");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn post_repos_clones_a_git_url_into_a_managed_checkout_and_rejects_hostile_urls() {
    let server = boot_server("git-url", &[]).await;
    let admin = server.token("ops", auth::Role::Admin, &["*"]);
    let src = server.dir.join("upstream");
    write_fixture_repo(&src);
    run_git(&src, &["init", "-q"]);
    run_git(&src, &["add", "."]);
    run_git(&src, &["commit", "-q", "-m", "init"]);
    let bare = server.dir.join("upstream.git");
    run_git(
        &server.dir,
        &[
            "clone",
            "-q",
            "--bare",
            src.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    let url = sace_host::path_to_uri(&bare);
    let checkouts = server.dir.join("data").join("checkouts");

    for (body, why) in [
        (
            json!({ "repo_id": "evil", "git_url": "-uhttps://x/o/r" }),
            "leading `-` option injection",
        ),
        (
            json!({ "repo_id": "evil", "git_url": "--upload-pack=touch /tmp/pwned" }),
            "--upload-pack injection",
        ),
        (
            json!({ "repo_id": "evil", "git_url": "https://user:pw@github.com/o/r" }),
            "credentials embedded in the URL",
        ),
        (
            json!({ "repo_id": "evil", "git_url": "https://github.com/o/r\n" }),
            "newline",
        ),
        (
            json!({ "repo_id": "evil", "git_url": "https://github.com/o/r\r" }),
            "carriage return",
        ),
        (
            json!({ "repo_id": "evil", "git_url": "ext::sh -c touch% /tmp/pwned" }),
            "ext:: remote helper",
        ),
        (
            json!({ "repo_id": "evil", "git_url": "http://8.8.8.8/o/r" }),
            "plain http to a public host",
        ),
        (
            json!({ "repo_id": "evil", "git_url": url, "git_token": "ghp_x" }),
            "token on a non-https URL",
        ),
        (
            json!({ "repo_id": "evil", "git_url": url, "repo_root": src }),
            "both git_url and repo_root",
        ),
        (
            json!({ "repo_id": "evil", "repo_root": src, "git_token": "ghp_x", "import": true }),
            "token without git_url",
        ),
        (
            json!({ "repo_id": "../evil", "git_url": url }),
            "path traversal in repo_id",
        ),
    ] {
        let resp = post_repo(&server, &admin, &body).await;
        assert_eq!(
            resp.status,
            StatusCode::BAD_REQUEST,
            "{why}: {}",
            resp.text()
        );
    }
    assert!(!checkouts.exists(), "rejected requests must not touch disk");

    // A Commit token cannot clone onto the server.
    let committer = server.token("vm", auth::Role::Commit, &["*"]);
    let denied = post_repo(
        &server,
        &committer,
        &json!({ "repo_id": "cloned", "git_url": url }),
    )
    .await;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);

    let accepted = post_repo(
        &server,
        &admin,
        &json!({ "repo_id": "cloned", "git_url": url, "async_import": true, "auto_sync_secs": 30 }),
    )
    .await;
    assert_eq!(accepted.status, StatusCode::ACCEPTED, "{}", accepted.text());
    assert_eq!(
        accepted.json()["status_url"],
        json!("/v1/repos/cloned/import-status")
    );
    let import = wait_for_import(&server, &admin, "cloned").await;
    assert_eq!(import["state"], json!("succeeded"), "{import}");
    assert!(import["symbols"].as_u64().unwrap() > 0, "{import}");
    assert!(
        import.get("phase").is_none(),
        "finished imports carry no phase"
    );

    let checkout = sace_host::canonical_plain(&checkouts.join("cloned")).unwrap();
    assert!(checkout.join("app.py").is_file());
    let origin = run_git(&checkout, &["config", "--get", "remote.origin.url"]);
    assert_eq!(origin, url);
    let repos = server.client.get("/v1/repos", Some(&admin)).await.json();
    let cloned = repos["repos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["repo_id"] == "cloned")
        .unwrap()
        .clone();
    assert_eq!(
        cloned["repo_root"],
        json!(checkout.to_string_lossy()),
        "{cloned}"
    );

    // The name is taken now; a second clone is refused and the checkout is left intact.
    let duplicate = post_repo(
        &server,
        &admin,
        &json!({ "repo_id": "cloned", "git_url": url }),
    )
    .await;
    assert_eq!(
        duplicate.status,
        StatusCode::CONFLICT,
        "{}",
        duplicate.text()
    );
    assert!(checkout.join("app.py").is_file());

    // A failing clone (no such remote) is reported and leaves no checkout behind.
    let missing = sace_host::path_to_uri(&server.dir.join("nope.git"));
    let failed = post_repo(
        &server,
        &admin,
        &json!({ "repo_id": "ghost", "git_url": missing }),
    )
    .await;
    assert_eq!(failed.status, StatusCode::BAD_GATEWAY, "{}", failed.text());
    assert!(!checkouts.join("ghost").exists());
    let status = server
        .client
        .get("/v1/repos/ghost/import-status", Some(&admin))
        .await;
    assert_eq!(status.json()["import"]["state"], json!("failed"));
    let _ = std::fs::remove_dir_all(&server.dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn status_reports_recent_clients_with_machine_and_peer_ip() {
    let server = boot_server("clients", &["observed"]).await;
    let laptop = server.token("laptop-agent", auth::Role::Commit, &["observed"]);
    let vm = server.token("vm-agent", auth::Role::Commit, &["observed"]);
    let reader = server.token("viewer", auth::Role::Read, &["observed"]);
    let outsider = server.token("outsider", auth::Role::Read, &["elsewhere"]);
    let probe = json!({ "steps": [{ "op": "head" }] });
    let declared = server
        .client
        .request(
            Method::POST,
            "/v1/repos/observed/sgp",
            Some(&laptop),
            &[("x-sace-host", "mac studio<b>!")],
            Some(&probe),
        )
        .await;
    assert!(declared.status.is_success(), "{}", declared.text());
    let undeclared = server
        .client
        .request(
            Method::POST,
            "/v1/repos/observed/sgp",
            Some(&vm),
            &[],
            Some(&probe),
        )
        .await;
    assert!(undeclared.status.is_success(), "{}", undeclared.text());
    // Reads and bad tokens are not tracked.
    let _ = server
        .client
        .get("/v1/repos/observed/head", Some(&reader))
        .await;
    let _ = server
        .client
        .request(
            Method::POST,
            "/v1/repos/observed/sgp",
            Some("sace_not-a-real-token"),
            &[("x-sace-host", "intruder")],
            Some(&probe),
        )
        .await;

    let body = server.client.get("/v1/status", None).await.json();
    let clients = body["recent_clients"].as_array().unwrap();
    assert_eq!(clients.len(), 2, "{clients:?}");
    let by_agent = |agent: &str| {
        clients
            .iter()
            .find(|c| c["agent_id"] == agent)
            .unwrap_or_else(|| panic!("{agent} missing from {clients:?}"))
            .clone()
    };
    let mac = by_agent("laptop-agent");
    assert_eq!(mac["host"], json!("macstudiob"), "host header is sanitized");
    assert_eq!(mac["ip"], json!("localhost"));
    assert_eq!(mac["repo_id"], json!("observed"));
    assert_eq!(mac["calls"], json!(1));
    assert!(mac["last_seen_ms"].as_u64().unwrap() > 0);
    let plain = by_agent("vm-agent");
    assert_eq!(plain["host"], Value::Null);
    assert_eq!(plain["ip"], json!("localhost"));

    // Live commit events carry the committing agent's machine.
    let writer = server.sgp("observed", &laptop).await;
    let ids = symbol_ids(&writer, "app.py").await;
    let committed = writer
        .ok(
            "sgp",
            json!({
                "tx": { "ref": "main" },
                "steps": [
                    { "op": "edit", "target": ids["sym_00"], "body": sym_body(0, 7) },
                    { "op": "commit", "message": "observed" },
                ],
            }),
        )
        .await;
    let commit_id = committed["steps"][1]["result"]["commit_id"].clone();
    let stream = server
        .client
        .send(
            Method::GET,
            "/v1/repos/observed/events?since_seq=0",
            Some(&reader),
            &[],
            None,
        )
        .await;
    assert_eq!(stream.status(), StatusCode::OK);
    let events = read_sse_events(stream, 1, Duration::from_secs(5)).await;
    let event = events
        .iter()
        .find(|e| e["commit_id"] == commit_id)
        .unwrap_or_else(|| panic!("commit {commit_id} not streamed: {events:?}"));
    assert_eq!(event["host"], json!("macstudiob"), "{event}");

    let after = server.client.get("/v1/status", None).await.json();
    assert_eq!(
        after["repos"][0]["agent_hosts"]["laptop-agent"],
        json!("macstudiob"),
        "{}",
        after["repos"][0]
    );

    // Callers are scoped by the viewer's ACL like repos are.
    let scoped = server.client.get("/v1/status", Some(&outsider)).await;
    assert_eq!(scoped.status, StatusCode::OK);
    assert_eq!(scoped.json()["recent_clients"], json!([]));
}

#[cfg(test)]
mod scoped_policy_tests {
    use super::{
        GatedPython, SgpClient, TestServer, boot_server_with, python_adapters, run_cli, symbol_ids,
    };
    use http::{Method, StatusCode};
    use sace_server::{auth, registry};
    use serde_json::{Value, json};
    use std::sync::Arc;

    async fn policy_test_server(tag: &str) -> TestServer {
        let server = boot_server_with(tag, &[], true, |_| {}).await;
        let root = server.dir.join("policy-src");
        for (dir, name) in [
            ("crates/foo", "foo"),
            ("crates/bar", "bar"),
            ("guarded", "guard"),
        ] {
            let path = root.join(dir);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(
                path.join(format!("{name}.py")),
                format!("def {name}():\n    return 1\n"),
            )
            .unwrap();
        }
        std::fs::write(
            root.join("sace.toml"),
            "[policy]\nprotected_paths = [\"guarded/**\"]\n",
        )
        .unwrap();
        std::fs::write(
            root.join("package.json"),
            serde_json::to_vec_pretty(&json!({
                "name": "sace-policy-fixture",
                "version": "1.0.0",
                "dependencies": { "sace-policy-fixture-package": "0.0.1" },
            }))
            .unwrap(),
        )
        .unwrap();
        let mut adapters = python_adapters();
        adapters.push(("config".into(), vec!["builtin".into()]));
        server
            .state
            .registry
            .import_repo_with_adapters("policy", &root, "seed", adapters)
            .unwrap();
        server
    }

    fn enable_fixture_moves(server: &TestServer) {
        let repo = server.repo("policy");
        let adapter: Arc<dyn sace_engine::LanguageAdapter> =
            Arc::new(GatedPython::spawn(&server.dir.join("policy-src"), None).with_fixture_moves());
        repo.install_routers(
            registry::LiveRouters {
                guard: Arc::clone(&adapter),
                fast: Arc::clone(&adapter),
                workers: vec![adapter; repo.worker_count()],
            },
            repo.adapter_specs(),
        );
    }

    async fn assert_sgp_policy_denied(sgp: &SgpClient, tool: &str, args: Value, path: &str) {
        let (response, body) = sgp.call_raw(tool, &args, None).await;
        assert_eq!(response.status, StatusCode::FORBIDDEN, "{tool}: {body}");
        let err = body.pointer("/result/error").unwrap_or(&body["error"]);
        assert!(
            err["code"] == "policy_denied"
                || err.pointer("/detail/code") == Some(&json!("policy_denied")),
            "{tool}: {body}"
        );
        let detail = err
            .pointer("/detail/error/data")
            .or_else(|| err.pointer("/detail/data"))
            .or_else(|| err.pointer("/detail"))
            .or_else(|| err.pointer("/data"))
            .unwrap_or(err);
        assert_eq!(detail["path"], path, "{tool}: {body}");
        for field in ["rule_id", "reason", "fix_hint"] {
            assert!(
                detail[field]
                    .as_str()
                    .is_some_and(|value| !value.is_empty()),
                "missing policy detail {field}: {body}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn scoped_token_cli_and_sgp_write_paths() {
        let server = policy_test_server("token-path-acls").await;
        enable_fixture_moves(&server);
        let data_dir = server.dir.join("data");
        let args = [
            "token",
            "create",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--agent",
            "scoped",
            "--role",
            "commit",
            "--repo",
            "policy",
            "--allow-path",
            "crates/foo/**",
            "--allow-path",
            "docs/**",
            "--deny-path",
            "crates/foo/private/**",
            "--deny-path",
            ".github/**",
        ];
        let output = run_cli(args.into_iter().map(str::to_owned).collect(), None).await;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let grant: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(grant["allow_paths"], json!(["crates/foo/**", "docs/**"]));
        assert_eq!(
            grant["deny_paths"],
            json!(["crates/foo/private/**", ".github/**"])
        );
        assert_eq!(grant["allow_protected"], false);

        let client = server.sgp("policy", grant["token"].as_str().unwrap()).await;
        let foo = symbol_ids(&client, "crates/foo/foo.py").await["foo"].clone();
        let bar = symbol_ids(&client, "crates/bar/bar.py").await["bar"].clone();
        let tx = client.ok("begin_tx", json!({})).await["tx_id"].clone();
        let foo_step = json!({"op": "edit", "target": foo, "body": "def foo():\n    return 2"});
        let bar_step = json!({"op": "edit", "target": bar, "body": "def bar():\n    return 2"});
        client
            .ok(
                "write_symbol",
                json!({"tx_id": tx, "symbol_id": foo, "body": foo_step["body"]}),
            )
            .await;
        assert_sgp_policy_denied(
            &client,
            "write_symbol",
            json!({"tx_id": tx, "symbol_id": bar, "body": bar_step["body"]}),
            "crates/bar/bar.py",
        )
        .await;
        client
            .ok(
                "sgp",
                json!({"tx": {"tx_id": tx, "keep_tx_on_error": true}, "steps": [foo_step]}),
            )
            .await;
        assert_sgp_policy_denied(
            &client,
            "sgp",
            json!({"tx": {"tx_id": tx, "keep_tx_on_error": true}, "steps": [foo_step, bar_step]}),
            "crates/bar/bar.py",
        )
        .await;
        assert_sgp_policy_denied(
            &client,
            "move_containers",
            json!({"tx_id": tx, "moves": [{"from_path": "crates/foo/foo.py", "to_path": "crates/bar/moved.py"}]}),
            "crates/bar/moved.py",
        )
        .await;
        assert_sgp_policy_denied(
            &client,
            "sgp",
            json!({"tx": {"ref": "main"}, "steps": [foo_step, bar_step, {"op": "commit", "message": "denied"}]}),
            "crates/bar/bar.py",
        )
        .await;
        client
            .ok(
                "move_containers",
                json!({"tx_id": tx, "moves": [{"from_path": "crates/foo/foo.py", "to_path": "crates/foo/moved.py"}]}),
            )
            .await;
        client.ok("abort", json!({"tx_id": tx})).await;
        client
            .ok(
                "sgp",
                json!({"tx": {"ref": "main"}, "steps": [foo_step, {"op": "commit", "message": "allowed"}]}),
            )
            .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn scoped_token_checks_denies_protected_grants_and_current_commit_claims() {
        let server = policy_test_server("protected-path-acls").await;
        let store = &server.state.auth;
        let mint = |agent, role, allow: &[&str], deny: &[&str], protected| {
            store
                .mint_scoped_token(
                    agent,
                    role,
                    vec!["policy".into()],
                    allow.iter().map(|path| (*path).to_owned()).collect(),
                    deny.iter().map(|path| (*path).to_owned()).collect(),
                    protected,
                )
                .unwrap()
                .token
        };
        let guarded_token = mint(
            "writer",
            auth::Role::Commit,
            &["**"],
            &[".github/**"],
            false,
        );
        let ordinary = server.sgp("policy", &guarded_token).await;
        let guarded = symbol_ids(&ordinary, "guarded/guard.py").await["guard"].clone();
        let edit_step = json!({
            "op": "edit", "target": guarded, "body": "def guard():\n    return 2"
        });
        assert_sgp_policy_denied(
            &ordinary,
            "sgp",
            json!({"tx": {"ref": "main"}, "steps": [
                {"op": "create", "scope": "file", "path": ".github/ci.py", "language": "python"},
                {"op": "commit", "message": "ci"},
            ]}),
            ".github/ci.py",
        )
        .await;
        assert_sgp_policy_denied(
            &ordinary,
            "sgp",
            json!({"tx": {"ref": "main"}, "steps": [edit_step, {"op": "commit", "message": "guard"}]}),
            "guarded/guard.py",
        )
        .await;

        let explicitly_allowed = mint("writer", auth::Role::Commit, &[], &[], true);
        let mut writer = server.sgp("policy", &explicitly_allowed).await;
        let tx = writer.ok("begin_tx", json!({})).await["tx_id"].clone();
        writer
            .ok(
                "sgp",
                json!({"tx": {"tx_id": tx, "keep_tx_on_error": true}, "steps": [edit_step]}),
            )
            .await;
        writer.token = guarded_token;
        assert_sgp_policy_denied(&writer, "commit", json!({"tx_id": tx}), "guarded/guard.py").await;
        writer.token = explicitly_allowed;
        writer.ok("commit", json!({"tx_id": tx})).await;

        let admin_token = mint("admin", auth::Role::Admin, &[], &[], false);
        let admin = server.sgp("policy", &admin_token).await;
        admin
            .ok(
                "sgp",
                json!({"tx": {"ref": "main"}, "steps": [
                    {"op": "edit", "target": guarded, "body": "def guard():\n    return 3"},
                    {"op": "commit", "message": "admin-guard"},
                ]}),
            )
            .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn scoped_token_enforces_rest_dependency_write_paths() {
        let server = policy_test_server("rest-path-acls").await;
        let store = &server.state.auth;
        let request = json!({
            "action": "remove",
            "packages": ["sace-policy-fixture-package"],
            "manager": "npm",
        });
        for (grant, status) in [
            ("crates/foo/**", StatusCode::FORBIDDEN),
            ("package*.json", StatusCode::OK),
        ] {
            let token = store
                .mint_scoped_token(
                    "writer",
                    auth::Role::Commit,
                    vec!["policy".into()],
                    vec![grant.into()],
                    Vec::new(),
                    false,
                )
                .unwrap();
            let response = server
                .client
                .request(
                    Method::POST,
                    "/v1/repos/policy/deps",
                    Some(&token.token),
                    &[],
                    Some(&request),
                )
                .await;
            let reply = response.json();
            assert_eq!(response.status, status, "{reply}");
            if status == StatusCode::FORBIDDEN {
                assert_eq!(reply["error"]["code"], "POLICY_DENIED");
                assert!(matches!(
                    reply["error"]["path"].as_str(),
                    Some("package.json" | "package-lock.json")
                ));
                for field in ["rule_id", "reason", "fix_hint"] {
                    assert!(reply["error"][field].is_string(), "{reply}");
                }
            } else {
                assert!(reply["result"]["commit_id"].is_string(), "{reply}");
            }
        }
    }
}

/// Direct `POST /v1/repos/{repo}/sgp` serves exploration, editing, `move`, `preview`,
/// `impacted`, and Admin-only `export_git` over HTTPS. An unsupported repo route returns 404.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_sgp_endpoint_over_https_and_unknown_route_returns_404() {
    let server = boot_server("sgp-only", &["repo-a"]).await;
    let commit = server.token("sgp-committer", auth::Role::Commit, &["repo-a"]);
    let admin = server.token("sgp-admin", auth::Role::Admin, &["repo-a"]);
    let agent = server.sgp("repo-a", &commit).await;
    let operator = server.sgp("repo-a", &admin).await;

    // Unknown per-repo routes return 404. The top-level endpoint also accepts SGP pipelines.
    let unknown_route = server
        .client
        .request(
            Method::POST,
            "/v1/repos/repo-a/legacy-rpc",
            Some(&commit),
            &[],
            Some(&json!({ "steps": [{ "op": "head" }] })),
        )
        .await;
    assert_eq!(
        unknown_route.status,
        StatusCode::NOT_FOUND,
        "unknown per-repo route must return 404: {}",
        unknown_route.text()
    );
    let top_level = server
        .client
        .request(
            Method::POST,
            "/v1/sgp",
            Some(&commit),
            &[],
            Some(&json!({ "repo": "repo-a", "steps": [{ "op": "head" }] })),
        )
        .await;
    assert_eq!(top_level.status, StatusCode::OK, "{}", top_level.text());
    assert_eq!(top_level.json()["ok"], true);

    let explored = agent
        .ok(
            "sgp",
            json!({ "steps": [
                { "op": "head" },
                { "id": "hit", "op": "search", "query": "sym_01" },
                { "op": "read", "target": "app.py::sym_01" },
                { "op": "impacted", "target": "app.py::sym_01" },
            ] }),
        )
        .await;
    let plan = &explored["steps"][3]["result"];
    assert!(plan["tests"].is_array(), "{explored}");
    assert!(
        plan["symbol_ids"].is_array() && plan["paths"].is_array(),
        "{explored}"
    );

    let staged = agent
        .ok(
            "sgp",
            json!({ "tx": { "ref": "main" }, "steps": [
                { "op": "edit", "target": "app.py::sym_01", "old": "return 1", "new": "return 101" },
                { "op": "preview" },
                { "op": "impacted" },
            ] }),
        )
        .await;
    assert!(
        staged["steps"][1]["result"]["would_commit"].is_boolean(),
        "{staged}"
    );
    assert!(staged["steps"][2]["result"]["tests"].is_array(), "{staged}");
    assert_eq!(staged["tx_alive"], true, "{staged}");
    let tx_id = staged["tx_id"].clone();
    let committed = agent
        .ok(
            "sgp",
            json!({ "tx": { "tx_id": tx_id }, "steps": [{ "op": "commit", "message": "sgp-only edit" }] }),
        )
        .await;
    assert!(
        committed["steps"][0]["result"]["commit_id"].is_string(),
        "{committed}"
    );

    // `move(dry_run)` reaches the adapter's planner (the Python sidecar has none) and stages
    // nothing; a full move is covered in-process by `sgp_move_containers`.
    let planned = agent
        .tool(
            "sgp",
            json!({ "steps": [{ "op": "move", "dry_run": true,
                                "moves": [{ "from_path": "util.py", "to_path": "helpers.py" }] }] }),
        )
        .await;
    assert_eq!(planned["result"]["error"]["op"], "move", "{planned}");
    assert!(
        planned["result"]["error"]["reason"]
            .as_str()
            .unwrap()
            .contains("plan_move_containers"),
        "{planned}"
    );
    assert_eq!(planned["result"]["tx_alive"], false, "{planned}");

    // `export_git` stays Admin-only inside a pipeline.
    let out_dir = server.dir.join("sgp-export");
    let (denied_resp, denied) = agent
        .call_raw(
            "sgp",
            &json!({ "steps": [{ "op": "export_git", "out_dir": out_dir }] }),
            None,
        )
        .await;
    assert_eq!(denied_resp.status, StatusCode::FORBIDDEN, "{denied}");
    assert_eq!(denied["ok"], false, "{denied}");
    assert_eq!(denied["result"]["error"]["code"], "forbidden", "{denied}");
    assert!(!out_dir.exists());
    let exported = operator
        .ok(
            "sgp",
            json!({ "steps": [{ "op": "export_git", "out_dir": out_dir }] }),
        )
        .await;
    assert_eq!(exported["tx_alive"], false, "{exported}");
    let app = std::fs::read_to_string(out_dir.join("app.py")).unwrap();
    assert!(app.contains("return 101"), "{app}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_transaction_presence_across_direct_tools_and_pipelines() {
    let server = boot_server("live-tx-presence", &["repo-a"]).await;
    let alice_token = server.token("presence-alice", auth::Role::Commit, &["repo-a"]);
    let bob_token = server.token("presence-bob", auth::Role::Commit, &["repo-a"]);
    let alice = server.sgp("repo-a", &alice_token).await;
    let bob = server.sgp("repo-a", &bob_token).await;
    let mut sgp = server.sgp("repo-a", &bob_token).await;
    sgp.path.push_str("?profile=sgp");
    let ids = symbol_ids(&alice, "app.py").await;
    let id = &ids["sym_00"];
    let opened = alice
        .ok("begin_tx", json!({ "intent": "Edit app\nlogic" }))
        .await;
    assert!(opened.get("active_siblings").is_none(), "{opened}");
    let a = opened["tx_id"].as_u64().unwrap();
    let quiet = alice
        .tool(
            "sgp",
            json!({ "tx": { "tx_id": a, "keep_tx_on_error": true }, "steps": [
                { "op": "edit", "target": id, "body": sym_body(0, 1234) }
            ] }),
        )
        .await;
    assert_eq!(quiet["ok"], true, "{quiet}");
    assert!(
        quiet["warnings"].get("in_flight_overlap").is_none(),
        "{quiet}"
    );

    let (direct, piped) = tokio::join!(
        bob.ok("begin_tx", json!({})),
        sgp.tool(
            "sgp",
            json!({ "tx": { "intent": "Check app changes" }, "steps": [
                { "op": "edit", "target": id, "body": sym_body(0, 5678) }
            ] }),
        )
    );
    assert_eq!(piped["ok"], true, "{piped}");
    let p = piped["result"]["tx_id"].as_u64().unwrap();
    let b = direct["tx_id"].as_u64().unwrap();
    for siblings in [
        &direct["active_siblings"],
        &piped["result"]["active_siblings"],
    ] {
        let sibling = &siblings[0];
        assert_eq!(sibling["intent"], "Edit app logic", "{siblings}");
        assert_eq!(sibling["session_id"].as_str().unwrap().len(), 12);
        assert_eq!(sibling["containers"], json!(["app.py"]));
        assert_eq!(sibling["staged_count"], 1);
    }
    let overlap = &piped["warnings"]["in_flight_overlap"][0];
    assert_eq!(overlap["symbol_id"], *id, "{piped}");
    assert_eq!(overlap["sibling_intent"], "Edit app logic");
    assert_eq!(
        overlap["sibling_session_id"],
        direct["active_siblings"][0]["session_id"]
    );

    let batch = bob
        .tool(
            "sgp",
            json!({ "tx": { "tx_id": b, "keep_tx_on_error": true }, "steps": [
                { "op": "edit", "target": id, "body": sym_body(0, 9012) }
            ] }),
        )
        .await;
    assert_eq!(batch["ok"], true, "{batch}");
    assert_eq!(
        batch["warnings"]["in_flight_overlap"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let repeated = bob
        .tool(
            "write_symbol",
            json!({ "tx_id": b, "symbol_id": id, "body": sym_body(0, 9012) }),
        )
        .await;
    assert_eq!(repeated["ok"], true, "{repeated}");
    assert_eq!(
        repeated["warnings"]["in_flight_overlap"],
        batch["warnings"]["in_flight_overlap"]
    );
    let rebased = bob.ok("rebase_tx", json!({ "tx_id": b })).await;
    assert_eq!(rebased["active_siblings"].as_array().unwrap().len(), 2);
    let reused = sgp
        .ok(
            "sgp",
            json!({ "tx": { "tx_id": p }, "steps": [{ "op": "diff" }] }),
        )
        .await;
    assert_eq!(reused["active_siblings"].as_array().unwrap().len(), 2);
    bob.ok("abort", json!({ "tx_id": b })).await;
    alice.ok("commit", json!({ "tx_id": a })).await;
    let solo = sgp
        .ok(
            "sgp",
            json!({ "tx": { "tx_id": p }, "steps": [{ "op": "abort" }] }),
        )
        .await;
    assert!(solo.get("active_siblings").is_none(), "{solo}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn metrics_reports_current_compiler_queue_and_workers_without_maintenance() {
    let server = boot_server_with("compiler-metrics", &["repo-a"], false, |config| {
        config.compiler.max_queue_depth = 1;
    })
    .await;
    let repo = server.repo("repo-a");
    let pool = repo.compiler_pool();
    let held = pool.acquire().await.unwrap();
    let mut queued = std::pin::pin!(pool.acquire());
    std::future::poll_fn(|cx| {
        assert!(queued.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;

    let scrape = server.client.get("/metrics", None).await.text();
    assert_eq!(sample(&scrape, "sace_compiler_queue_depth"), 1);
    assert!(scrape.contains("# TYPE sace_compiler_active_workers gauge\n"));
    assert_eq!(sample(&scrape, "sace_compiler_active_workers"), 1);

    drop(held);
    drop(queued.await.unwrap());
    let scrape = server.client.get("/metrics", None).await.text();
    assert_eq!(sample(&scrape, "sace_compiler_queue_depth"), 0);
    assert_eq!(sample(&scrape, "sace_compiler_active_workers"), 0);
}

#[test]
fn run_tests_sleep_probe() {
    if std::env::args().any(|arg| arg == "--exact") {
        std::thread::sleep(Duration::from_secs(2));
    }
}

#[test]
fn cargo_slot_sleep_probe() {
    if std::env::args().any(|arg| arg == "--exact") {
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[test]
fn projected_bytes_probe() {
    let files: Vec<_> = std::env::args_os()
        .skip_while(|arg| arg != "--")
        .skip(1)
        .collect();
    if !files.is_empty() {
        let mut bytes = Vec::new();
        for file in files {
            bytes.extend(std::fs::read(file).unwrap());
        }
        println!("\nprojected bytes: {bytes:?}");
    }
}

fn assert_projected_bytes(report: &Value, expected: &[u8]) {
    let expected = format!("projected bytes: {expected:?}");
    assert!(
        report["stdout"]
            .as_str()
            .unwrap()
            .lines()
            .any(|line| line == expected),
        "{report}"
    );
}

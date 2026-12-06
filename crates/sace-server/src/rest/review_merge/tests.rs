//! HTTPS E2E tests for bound `ReviewPacket` `propose_merge` and `approve_merge` (issue #25).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "HTTPS E2E integration test"
)]

use crate::{AppState, ServerConfig, auth, build_router, metrics, promote, registry, tls};
use bytes::Bytes;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::TokioIo;
use rustls::pki_types::{CertificateDer, ServerName};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsConnector;

struct ReviewHttpsReply {
    status: StatusCode,
    body: Bytes,
}

impl ReviewHttpsReply {
    fn json_body(&self) -> Value {
        // @sace-calls json_body
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    fn text_body(&self) -> String {
        // @sace-calls text_body
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

struct ReviewMergeHttpsHarness {
    addr: SocketAddr,
    connector: TlsConnector,
    state: AppState,
    dir: PathBuf,
}

impl Drop for ReviewMergeHttpsHarness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl ReviewMergeHttpsHarness {
    async fn boot(tag: &str) -> Self {
        // @sace-calls boot
        // @sace-calls build_ephemeral_tls
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "sace-review-merge-{}-{tag}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join("src").join("repo-a");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("notes.txt"), "initial line\n").unwrap();

        let mut config = registry::RegistryConfig::new(dir.join("data"));
        config.compiler.max_workers = 1;
        let reg = registry::RepoRegistry::open(config, Arc::new(sace_sgp::SystemClock)).unwrap();
        let adapters = promote::parse_adapter_specs(&["text=builtin:**".to_owned()]).unwrap();
        reg.import_repo_with_adapters("repo-a", &root, "seed", adapters)
            .unwrap();

        let state = AppState::new(
            ServerConfig {
                data_dir: dir.join("data"),
                ..ServerConfig::default()
            },
            Arc::new(auth::TokenStore::new()),
            Arc::new(reg),
            Arc::new(metrics::ServerMetrics::new()),
        );

        let (ca_der, tls_cfg) = Self::build_ephemeral_tls(&dir);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = build_router(state.clone());
        tokio::spawn(async move {
            tls::serve_https(listener, tls_cfg, router, std::future::pending::<()>())
                .await
                .unwrap();
        });

        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca_der).unwrap();
        let provider = Arc::new(tls::default_crypto_provider());
        let mut client_cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        client_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];

        Self {
            addr,
            connector: TlsConnector::from(Arc::new(client_cfg)),
            state,
            dir,
        }
    }

    fn build_ephemeral_tls(
        dir: &std::path::Path,
    ) -> (CertificateDer<'static>, Arc<rustls::ServerConfig>) {
        let ca_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "sace-review-merge test CA");
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);

        let leaf_key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let mut leaf_params =
            rcgen::CertificateParams::new(vec!["localhost".to_owned(), "127.0.0.1".to_owned()])
                .unwrap();
        leaf_params
            .distinguished_name
            .push(rcgen::DnType::CommonName, "sace-review-merge server");
        leaf_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

        let cert_pem = dir.join("server.crt.pem");
        let key_pem = dir.join("server.key.pem");
        std::fs::write(&cert_pem, format!("{}{}", leaf_cert.pem(), ca_cert.pem())).unwrap();
        std::fs::write(&key_pem, leaf_key.serialize_pem()).unwrap();
        let server_cfg = tls::load_server_config(&tls::TlsConfig {
            cert_pem,
            key_pem,
            client_ca_pem: None,
            require_pq: false,
        })
        .unwrap();
        (ca_cert.der().clone(), server_cfg)
    }

    fn mint_role_token(&self, agent_id: &str, role: auth::Role) -> String {
        // @sace-calls mint_role_token
        self.state
            .auth
            .mint_token(agent_id, role, vec!["repo-a".to_owned()])
            .unwrap()
            .token
    }

    async fn exchange_https(
        &self,
        method: Method,
        path: &str,
        token: &str,
        body: Option<&Value>,
    ) -> ReviewHttpsReply {
        // @sace-calls exchange_https
        let tcp = TcpStream::connect(self.addr).await.unwrap();
        let tls_stream = self
            .connector
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls_stream))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(http::header::HOST, "localhost")
            .header(http::header::AUTHORIZATION, format!("Bearer {token}"));
        let payload = match body {
            Some(v) => {
                builder = builder.header(http::header::CONTENT_TYPE, "application/json");
                Bytes::from(serde_json::to_vec(v).unwrap())
            }
            None => Bytes::new(),
        };
        let req = builder.body(Full::new(payload)).unwrap();
        let resp = sender.send_request(req).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        ReviewHttpsReply {
            status,
            body: bytes,
        }
    }

    async fn post_review(&self, path: &str, token: &str, body: &Value) -> ReviewHttpsReply {
        // @sace-calls post_review
        self.exchange_https(Method::POST, path, token, Some(body))
            .await
    }

    async fn fetch_ref_head(&self, token: &str, ref_name: &str) -> String {
        // @sace-calls fetch_ref_head
        let reply = self
            .exchange_https(
                Method::GET,
                &format!("/v1/repos/repo-a/head?ref={ref_name}"),
                token,
                None,
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text_body());
        reply.json_body()["result"]["commit_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    async fn create_review_branch(
        &self,
        admin_token: &str,
        commit_token: &str,
        branch: &str,
        content: &str,
    ) {
        // @sace-calls create_review_branch
        let created = self
            .post_review(
                "/v1/repos/repo-a/branches",
                admin_token,
                &json!({ "name": branch, "from_ref": "main", "reason": "experiment" }),
            )
            .await;
        assert_eq!(
            created.status,
            StatusCode::CREATED,
            "{}",
            created.text_body()
        );
        self.commit_review_edit(commit_token, branch, "notes.txt", content)
            .await;
    }

    async fn commit_review_edit(&self, token: &str, branch: &str, path: &str, content: &str) {
        // @sace-calls commit_review_edit
        let reply = self
            .post_review(
                "/v1/repos/repo-a/sgp",
                token,
                &json!({
                    "tx": { "ref": branch },
                    "steps": [
                        { "op": "write_file", "path": path, "content": content, "overwrite": true },
                        { "op": "commit", "message": format!("update {path}") }
                    ]
                }),
            )
            .await;
        assert_eq!(reply.status, StatusCode::OK, "{}", reply.text_body());
        assert_eq!(
            reply.json_body()["ok"],
            json!(true),
            "{}",
            reply.text_body()
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn https_rest_agent_propose_admin_approve_stale_review_and_head_moved() {
    let srv = ReviewMergeHttpsHarness::boot("rest-workflow").await;
    let agent_tok = srv.mint_role_token("agent-dev", auth::Role::Commit);
    let admin_tok = srv.mint_role_token("admin-ops", auth::Role::Admin);
    let main_before = srv.fetch_ref_head(&agent_tok, "main").await;

    srv.create_review_branch(
        &admin_tok,
        &agent_tok,
        "feat/review-slice",
        "initial line\nagent feature line\n",
    )
    .await;

    let p1 = srv
        .post_review(
            "/v1/repos/repo-a/merge/propose",
            &agent_tok,
            &json!({ "source_ref": "feat/review-slice", "target_ref": "main" }),
        )
        .await;
    assert_eq!(p1.status, StatusCode::CREATED, "{}", p1.text_body());
    let p1_json = p1.json_body();
    let proposal_id = p1_json["proposal_id"].as_str().unwrap().to_owned();
    let packet_digest = p1_json["packet_digest"].as_str().unwrap().to_owned();
    assert_eq!(p1_json["expected_head"], json!(main_before));
    assert_eq!(srv.fetch_ref_head(&agent_tok, "main").await, main_before);

    let p2 = srv
        .post_review(
            "/v1/repos/repo-a/merge/propose",
            &agent_tok,
            &json!({ "source_ref": "feat/review-slice", "target_ref": "main" }),
        )
        .await;
    assert_eq!(p2.status, StatusCode::CREATED, "{}", p2.text_body());
    assert_eq!(p2.json_body()["proposal_id"], json!(proposal_id));
    assert_eq!(p2.json_body()["packet_digest"], json!(packet_digest));

    let approve_body = json!({
        "proposal_id": proposal_id,
        "packet_digest": packet_digest,
        "expected_head": main_before,
    });
    let non_admin_rest = srv
        .post_review("/v1/repos/repo-a/merge/approve", &agent_tok, &approve_body)
        .await;
    assert_eq!(non_admin_rest.status, StatusCode::FORBIDDEN);
    let non_admin_sgp = srv
        .post_review(
            "/v1/repos/repo-a/sgp",
            &agent_tok,
            &json!({
                "steps": [{
                    "op": "approve_merge",
                    "proposal_id": proposal_id,
                    "packet_digest": packet_digest,
                    "expected_head": main_before,
                }]
            }),
        )
        .await;
    assert_eq!(non_admin_sgp.status, StatusCode::FORBIDDEN);
    assert_eq!(srv.fetch_ref_head(&admin_tok, "main").await, main_before);

    let stale = srv
        .post_review(
            "/v1/repos/repo-a/merge/approve",
            &admin_tok,
            &json!({
                "proposal_id": proposal_id,
                "packet_digest": "0".repeat(64),
                "expected_head": main_before,
            }),
        )
        .await;
    assert_eq!(stale.status, StatusCode::CONFLICT, "{}", stale.text_body());
    assert_eq!(stale.json_body()["error"]["code"], json!("StaleReview"));

    let moved = srv
        .post_review(
            "/v1/repos/repo-a/merge/approve",
            &admin_tok,
            &json!({
                "proposal_id": proposal_id,
                "packet_digest": packet_digest,
                "expected_head": "deadbeef",
            }),
        )
        .await;
    assert_eq!(moved.status, StatusCode::CONFLICT, "{}", moved.text_body());
    assert_eq!(moved.json_body()["error"]["code"], json!("HeadMoved"));
    assert_eq!(srv.fetch_ref_head(&admin_tok, "main").await, main_before);

    let approved = srv
        .post_review("/v1/repos/repo-a/merge/approve", &admin_tok, &approve_body)
        .await;
    assert_eq!(approved.status, StatusCode::OK, "{}", approved.text_body());
    let new_head = approved.json_body()["new_head"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(new_head, main_before);
    assert_eq!(srv.fetch_ref_head(&admin_tok, "main").await, new_head);

    let replay = srv
        .post_review("/v1/repos/repo-a/merge/approve", &admin_tok, &approve_body)
        .await;
    assert_eq!(
        replay.status,
        StatusCode::CONFLICT,
        "{}",
        replay.text_body()
    );
    assert_eq!(replay.json_body()["error"]["code"], json!("HeadMoved"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn https_sgp_propose_source_drift_refuses_stale_review_and_repropose_approves() {
    let srv = ReviewMergeHttpsHarness::boot("sgp-drift").await;
    let agent_tok = srv.mint_role_token("agent-dev", auth::Role::Commit);
    let admin_tok = srv.mint_role_token("admin-ops", auth::Role::Admin);
    let main_before = srv.fetch_ref_head(&agent_tok, "main").await;

    srv.create_review_branch(&admin_tok, &agent_tok, "feat/drift", "v1\n")
        .await;

    let propose_req = json!({
        "steps": [{
            "op": "propose_merge",
            "source_ref": "feat/drift",
            "target_ref": "main"
        }]
    });
    let proposed = srv
        .post_review("/v1/repos/repo-a/sgp", &agent_tok, &propose_req)
        .await;
    assert_eq!(proposed.status, StatusCode::OK, "{}", proposed.text_body());
    let prop_res = &proposed.json_body()["result"]["steps"][0]["result"];
    let old_id = prop_res["proposal_id"].as_str().unwrap().to_owned();
    let old_digest = prop_res["packet_digest"].as_str().unwrap().to_owned();

    srv.commit_review_edit(&agent_tok, "feat/drift", "notes.txt", "v2\n")
        .await;
    let drifted = srv
        .post_review(
            "/v1/repos/repo-a/sgp",
            &admin_tok,
            &json!({
                "steps": [{
                    "op": "approve_merge",
                    "proposal_id": old_id,
                    "packet_digest": old_digest,
                    "expected_head": main_before,
                }]
            }),
        )
        .await;
    let drifted_json = drifted.json_body();
    assert_eq!(drifted_json["ok"], json!(false), "{}", drifted.text_body());
    assert_eq!(
        drifted_json["result"]["error"]["code"],
        json!("stale_review"),
        "{}",
        drifted.text_body()
    );
    assert_eq!(srv.fetch_ref_head(&admin_tok, "main").await, main_before);

    let reproposed = srv
        .post_review("/v1/repos/repo-a/sgp", &agent_tok, &propose_req)
        .await;
    let fresh = &reproposed.json_body()["result"]["steps"][0]["result"];
    let fresh_id = fresh["proposal_id"].as_str().unwrap().to_owned();
    let fresh_digest = fresh["packet_digest"].as_str().unwrap().to_owned();
    assert_ne!(fresh_digest, old_digest);

    let approved = srv
        .post_review(
            "/v1/repos/repo-a/merge/approve",
            &admin_tok,
            &json!({
                "proposal_id": fresh_id,
                "packet_digest": fresh_digest,
                "expected_head": main_before,
            }),
        )
        .await;
    assert_eq!(approved.status, StatusCode::OK, "{}", approved.text_body());
    let new_head = approved.json_body()["new_head"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(srv.fetch_ref_head(&admin_tok, "main").await, new_head);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn https_protected_branch_blocks_direct_commit_merge_delete_and_allows_bound_review() {
    let srv = ReviewMergeHttpsHarness::boot("protected-policy").await;
    let agent_tok = srv.mint_role_token("agent-dev", auth::Role::Commit);
    let admin_tok = srv.mint_role_token("admin-ops", auth::Role::Admin);

    // Enable branch protection on `main` and `release/*` via sace.toml on `main`.
    let policy_toml = r#"
[[policy.branch_protection]]
ref_pattern = "main"
forbid_direct_writes = true
forbid_delete = true
require_bound_review_packet = true

[[policy.branch_protection]]
ref_pattern = "release/*"
forbid_direct_writes = true
forbid_delete = true
require_bound_review_packet = true
"#;
    srv.commit_review_edit(&admin_tok, "main", "sace.toml", policy_toml)
        .await;
    let main_before = srv.fetch_ref_head(&admin_tok, "main").await;

    // Create a feature branch and a protected release branch.
    srv.create_review_branch(
        &admin_tok,
        &agent_tok,
        "feat/protected",
        "reviewed change\n",
    )
    .await;
    let rel_body = json!({ "name": "release/v1", "from_ref": "main", "reason": "release" });
    let release = srv
        .post_review("/v1/repos/repo-a/branches", &admin_tok, &rel_body)
        .await;
    assert_eq!(release.status, StatusCode::CREATED);

    // 1. Direct SGP commit onto protected `main` (via two_phase_commit) is rejected.
    let direct_commit = srv
        .post_review(
            "/v1/repos/repo-a/sgp",
            &agent_tok,
            &json!({
                "tx": { "ref": "main" },
                "steps": [
                    { "op": "write_file", "path": "notes.txt", "content": "bypass\n", "overwrite": true },
                    { "op": "commit", "message": "direct bypass" }
                ]
            }),
        )
        .await;
    assert_eq!(
        direct_commit.json_body()["ok"],
        json!(false),
        "{}",
        direct_commit.text_body()
    );
    assert_eq!(srv.fetch_ref_head(&admin_tok, "main").await, main_before);

    // 2. Unreviewed `merge` (`merge_branches`) onto protected `main` is rejected.
    let unreviewed_merge = srv
        .post_review(
            "/v1/repos/repo-a/sgp",
            &agent_tok,
            &json!({
                "steps": [{ "op": "merge", "commits": ["feat/protected"], "target_ref": "main" }]
            }),
        )
        .await;
    let merge_json = unreviewed_merge.json_body();
    assert_eq!(
        merge_json["ok"],
        json!(false),
        "{}",
        unreviewed_merge.text_body()
    );
    assert_eq!(
        merge_json["result"]["error"]["code"],
        json!("protected_ref_violation"),
        "{}",
        unreviewed_merge.text_body()
    );
    assert_eq!(srv.fetch_ref_head(&admin_tok, "main").await, main_before);

    // 3. `DELETE /v1/repos/repo-a/branches/release/v1` is rejected with 403 ProtectedRefViolation.
    let delete_release = srv
        .exchange_https(
            Method::DELETE,
            "/v1/repos/repo-a/branches/release/v1",
            &agent_tok,
            None,
        )
        .await;
    assert_eq!(
        delete_release.status,
        StatusCode::FORBIDDEN,
        "{}",
        delete_release.text_body()
    );
    assert_eq!(
        delete_release.json_body()["error"]["code"],
        json!("ProtectedRefViolation")
    );
    assert_eq!(
        srv.fetch_ref_head(&admin_tok, "release/v1").await,
        main_before
    );

    // 4. Client-supplied `protection_rules` on REST `propose` is rejected fail-closed (400).
    let untrusted = srv
        .post_review(
            "/v1/repos/repo-a/merge/propose",
            &agent_tok,
            &json!({
                "source_ref": "feat/protected",
                "target_ref": "main",
                "protection_rules": [{ "ref_pattern": "main", "forbid_direct_writes": false }]
            }),
        )
        .await;
    assert_eq!(
        untrusted.status,
        StatusCode::BAD_REQUEST,
        "{}",
        untrusted.text_body()
    );

    // 5. Bound `propose_merge` + admin `approve_merge` succeeds and advances `main`.
    let proposed = srv
        .post_review(
            "/v1/repos/repo-a/merge/propose",
            &agent_tok,
            &json!({ "source_ref": "feat/protected", "target_ref": "main" }),
        )
        .await;
    assert_eq!(
        proposed.status,
        StatusCode::CREATED,
        "{}",
        proposed.text_body()
    );
    let prop = proposed.json_body();
    let approved = srv
        .post_review(
            "/v1/repos/repo-a/merge/approve",
            &admin_tok,
            &json!({
                "proposal_id": prop["proposal_id"],
                "packet_digest": prop["packet_digest"],
                "expected_head": main_before,
            }),
        )
        .await;
    assert_eq!(approved.status, StatusCode::OK, "{}", approved.text_body());
    let new_head = approved.json_body()["new_head"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(new_head, main_before);
    assert_eq!(srv.fetch_ref_head(&admin_tok, "main").await, new_head);
}

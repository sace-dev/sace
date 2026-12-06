use super::{
    ALL_REPOS, AgentClaims, AuthAgent, AuthError, AuthRejection, Role, TOKEN_ID_PREFIX,
    TOKEN_PREFIX, TokenStore, ct_eq, os_random, sha256_hex, to_hex,
};
use axum::Router;
use axum::extract::{FromRequestParts, Path};
use axum::http::{Request, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use tower::ServiceExt;

fn repos(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|s| (*s).to_string()).collect()
}

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sace-auth-{tag}-{}",
        to_hex(&os_random::<8>().unwrap())
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn mint_then_verify_round_trips_claims() {
    let store = TokenStore::new();
    let minted = store
        .mint_token("agent-a", Role::Commit, repos(&["repo-1"]))
        .unwrap();
    assert!(minted.token.starts_with(TOKEN_PREFIX));
    assert_eq!(minted.token.len(), TOKEN_PREFIX.len() + 64);
    assert!(minted.token_id.starts_with(TOKEN_ID_PREFIX));
    assert_eq!(store.token_count(), 1);
    let claims = store.verify_bearer(&minted.token).unwrap();
    assert_eq!(
        claims,
        AgentClaims {
            agent_id: "agent-a".to_string(),
            role: Role::Commit,
            repos: repos(&["repo-1"]),
            allow_paths: Vec::new(),
            deny_paths: Vec::new(),
            allow_protected: false,
        }
    );
    assert_eq!(claims, minted.claims);
}

#[test]
fn legacy_token_file_defaults_to_unscoped_paths() {
    let dir = scratch_dir("legacy-grants");
    let path = dir.join("tokens.json");
    let token = format!("{TOKEN_PREFIX}{}", "a".repeat(64));
    std::fs::write(
        &path,
        serde_json::to_vec(&serde_json::json!({
            "version": 1,
            "tokens": [{
                "token_id": "tok_legacy",
                "agent_id": "legacy",
                "role": "commit",
                "repos": ["repo-1"],
                "sha256": sha256_hex(&token),
                "revoked": false
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let store = TokenStore::load_from_file(&path).unwrap();
    let claims = store.verify_bearer(&token).unwrap();
    assert!(claims.allow_paths.is_empty());
    assert!(claims.deny_paths.is_empty());
    assert!(!claims.can_access_protected());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn scoped_token_round_trips_through_disk_and_verification() {
    let dir = scratch_dir("path-grants");
    let path = dir.join("tokens.json");
    let store = TokenStore::new();
    let allow = repos(&["crates/foo/**", "crates/bar/**"]);
    let deny = repos(&[".github/**", "crates/foo/private/**"]);
    let minted = store
        .mint_scoped_token(
            "scoped",
            Role::Commit,
            repos(&["repo-1"]),
            allow.clone(),
            deny.clone(),
            true,
        )
        .unwrap();
    store.save_to_file(&path).unwrap();
    let reloaded = TokenStore::load_from_file(&path).unwrap();
    let claims = reloaded.verify_bearer(&minted.token).unwrap();
    assert_eq!(claims.allow_paths, allow);
    assert_eq!(claims.deny_paths, deny);
    assert!(claims.can_access_protected());
    assert_eq!(claims, minted.claims);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn scoped_token_rejects_unsafe_globs_in_either_list() {
    let store = TokenStore::new();
    for pattern in [
        "",
        " ",
        "bad\0glob",
        "../**",
        "crates/../**",
        "crates\\..\\**",
    ] {
        for (allow, deny) in [(repos(&[pattern]), vec![]), (vec![], repos(&[pattern]))] {
            assert!(matches!(
                store.mint_scoped_token(
                    "scoped",
                    Role::Commit,
                    repos(&["repo-1"]),
                    allow,
                    deny,
                    false
                ),
                Err(AuthError::InvalidRequest(_))
            ));
        }
    }
    assert_eq!(store.token_count(), 0);
}

#[test]
fn store_keeps_only_digest_and_debug_redacts_secret() {
    let store = TokenStore::new();
    let minted = store
        .mint_token("agent-a", Role::Read, repos(&["*"]))
        .unwrap();
    let listed = store.list_tokens();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].token_id, minted.token_id);
    assert_eq!(listed[0].sha256, sha256_hex(&minted.token));
    assert!(!listed[0].revoked);
    assert!(!format!("{listed:?}").contains(&minted.token));
    assert!(!format!("{store:?}").contains(&minted.token));
    assert!(!format!("{minted:?}").contains(&minted.token));
    assert!(format!("{minted:?}").contains("<redacted>"));
}

#[test]
fn minted_tokens_and_ids_are_unique() {
    let store = TokenStore::new();
    let minted: Vec<_> = (0..64)
        .map(|i| {
            store
                .mint_token(format!("agent-{i}"), Role::Read, repos(&["r"]))
                .unwrap()
        })
        .collect();
    let tokens: BTreeSet<_> = minted.iter().map(|m| m.token.clone()).collect();
    let ids: BTreeSet<_> = minted.iter().map(|m| m.token_id.clone()).collect();
    assert_eq!(tokens.len(), 64);
    assert_eq!(ids.len(), 64);
    assert_eq!(store.token_count(), 64);
    for m in &minted {
        assert_eq!(
            store.verify_bearer(&m.token).unwrap().agent_id,
            m.claims.agent_id
        );
    }
}

#[test]
fn unknown_and_malformed_tokens_are_rejected() {
    let store = TokenStore::new();
    let minted = store
        .mint_token("agent-a", Role::Admin, repos(&["*"]))
        .unwrap();
    let mut tampered = minted.token.clone();
    let last = if tampered.ends_with('0') { "1" } else { "0" };
    tampered.pop();
    tampered.push_str(last);
    for bad in [
        String::new(),
        "garbage".to_string(),
        minted.token[TOKEN_PREFIX.len()..].to_string(),
        format!("{TOKEN_PREFIX}{}", "0".repeat(64)),
        format!("{} ", minted.token),
        tampered,
    ] {
        assert!(
            matches!(store.verify_bearer(&bad), Err(AuthError::InvalidToken)),
            "{bad:?} must be rejected"
        );
    }
}

#[test]
fn revoke_blocks_verification_and_is_idempotent() {
    let store = TokenStore::new();
    let keep = store
        .mint_token("agent-a", Role::Read, repos(&["r"]))
        .unwrap();
    let gone = store
        .mint_token("agent-b", Role::Read, repos(&["r"]))
        .unwrap();
    assert!(store.revoke_token(&gone.token_id).unwrap());
    assert!(matches!(
        store.verify_bearer(&gone.token),
        Err(AuthError::Revoked)
    ));
    assert!(!store.revoke_token(&gone.token_id).unwrap());
    assert!(matches!(
        store.revoke_token("tok_does_not_exist"),
        Err(AuthError::UnknownToken(id)) if id == "tok_does_not_exist"
    ));
    assert_eq!(
        store.verify_bearer(&keep.token).unwrap().agent_id,
        "agent-a"
    );
    let revoked: Vec<_> = store
        .list_tokens()
        .into_iter()
        .filter(|r| r.revoked)
        .collect();
    assert_eq!(revoked.len(), 1);
    assert_eq!(revoked[0].token_id, gone.token_id);
}

#[test]
fn mint_rejects_invalid_grants() {
    let store = TokenStore::new();
    for (agent, grant) in [
        ("", repos(&["r"])),
        (" agent", repos(&["r"])),
        ("agent", Vec::new()),
        ("agent", repos(&[""])),
        ("agent", repos(&["r", " r2"])),
    ] {
        assert!(matches!(
            store.mint_token(agent, Role::Read, grant),
            Err(AuthError::InvalidRequest(_))
        ));
    }
    assert_eq!(store.token_count(), 0);
}

#[test]
fn ct_eq_compares_full_contents_and_lengths() {
    assert!(ct_eq(b"", b""));
    assert!(ct_eq(b"abcdef", b"abcdef"));
    assert!(!ct_eq(b"abcdef", b"abcdeg"));
    assert!(!ct_eq(b"abcdef", b"bbcdef"));
    assert!(!ct_eq(b"abcdef", b"abcde"));
    assert!(!ct_eq(b"", b"a"));
    let digest = sha256_hex("sace_tok_x");
    assert!(ct_eq(
        digest.as_bytes(),
        sha256_hex("sace_tok_x").as_bytes()
    ));
    assert!(!ct_eq(
        digest.as_bytes(),
        sha256_hex("sace_tok_y").as_bytes()
    ));
}

#[test]
fn role_hierarchy_is_read_commit_admin() {
    assert!(Role::Read < Role::Commit);
    assert!(Role::Commit < Role::Admin);
    assert!(Role::Read < Role::Admin);
    for role in [Role::Read, Role::Commit, Role::Admin] {
        assert_eq!(role.as_str().parse::<Role>().unwrap(), role);
        assert_eq!(
            serde_json::to_string(&role).unwrap(),
            format!("\"{}\"", role.as_str())
        );
    }
    assert_eq!(" Admin ".parse::<Role>().unwrap(), Role::Admin);
    // `agent` is an input alias of `commit`; it is still stored and printed as `commit`.
    for alias in ["agent", " Agent "] {
        let role = alias.parse::<Role>().unwrap();
        assert_eq!(role, Role::Commit, "{alias:?}");
        assert_eq!(role.as_str(), "commit");
    }
    assert!(matches!(
        "root".parse::<Role>(),
        Err(AuthError::InvalidRequest(_))
    ));
}

#[test]
fn can_access_checks_role_and_repo_acl() {
    let explicit = AgentClaims {
        agent_id: "a".to_string(),
        role: Role::Commit,
        repos: repos(&["repo-1", "repo-2"]),
        allow_paths: Vec::new(),
        deny_paths: Vec::new(),
        allow_protected: false,
    };
    assert!(explicit.can_access("repo-1", Role::Read));
    assert!(explicit.can_access("repo-2", Role::Commit));
    assert!(!explicit.can_access("repo-2", Role::Admin));
    assert!(!explicit.can_access("repo-3", Role::Read));
    assert!(!explicit.can_access("repo", Role::Read));
    assert!(!explicit.can_access("", Role::Read));

    let wildcard = AgentClaims {
        agent_id: "w".to_string(),
        role: Role::Read,
        repos: repos(&[ALL_REPOS]),
        allow_paths: Vec::new(),
        deny_paths: Vec::new(),
        allow_protected: false,
    };
    assert!(wildcard.can_access("anything", Role::Read));
    assert!(!wildcard.can_access("anything", Role::Commit));

    let admin = AgentClaims {
        agent_id: "root".to_string(),
        role: Role::Admin,
        repos: repos(&[ALL_REPOS]),
        allow_paths: Vec::new(),
        deny_paths: Vec::new(),
        allow_protected: false,
    };
    assert!(admin.can_access_protected());
    for required in [Role::Read, Role::Commit, Role::Admin] {
        assert!(admin.can_access("repo-9", required));
    }
}

#[test]
fn persistence_round_trips_with_private_atomic_file() {
    let dir = scratch_dir("persist");
    let path = dir.join("tokens.json");
    let store = TokenStore::new();
    let live = store
        .mint_token("agent-a", Role::Commit, repos(&["repo-1"]))
        .unwrap();
    let dead = store
        .mint_token("agent-b", Role::Admin, repos(&["*"]))
        .unwrap();
    store.revoke_token(&dead.token_id).unwrap();
    store.save_to_file(&path).unwrap();

    let on_disk = std::fs::read_to_string(&path).unwrap();
    assert!(!on_disk.contains(&live.token));
    assert!(!on_disk.contains(&dead.token));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(leftovers, vec![std::ffi::OsString::from("tokens.json")]);

    let loaded = TokenStore::load_from_file(&path).unwrap();
    assert_eq!(loaded.list_tokens(), store.list_tokens());
    assert_eq!(loaded.verify_bearer(&live.token).unwrap(), live.claims);
    assert!(matches!(
        loaded.verify_bearer(&dead.token),
        Err(AuthError::Revoked)
    ));

    // Overwrite in place (rename over an existing file) and reload.
    let third = loaded
        .mint_token("agent-c", Role::Read, repos(&["r"]))
        .unwrap();
    loaded.save_to_file(&path).unwrap();
    let reloaded = TokenStore::load_from_file(&path).unwrap();
    assert_eq!(reloaded.token_count(), 3);
    assert_eq!(reloaded.verify_bearer(&third.token).unwrap(), third.claims);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn load_handles_missing_and_rejects_corrupt_files() {
    let dir = scratch_dir("load");
    let missing = TokenStore::load_from_file(dir.join("absent.json")).unwrap();
    assert_eq!(missing.token_count(), 0);

    let garbage = dir.join("garbage.json");
    std::fs::write(&garbage, b"{not json").unwrap();
    assert!(matches!(
        TokenStore::load_from_file(&garbage),
        Err(AuthError::Json(_))
    ));

    let wrong_version = dir.join("v9.json");
    std::fs::write(&wrong_version, br#"{"version":9,"tokens":[]}"#).unwrap();
    assert!(matches!(
        TokenStore::load_from_file(&wrong_version),
        Err(AuthError::Corrupt(_))
    ));

    let record = r#"{"token_id":"tok_1","agent_id":"a","role":"read","repos":["r"],"sha256":"DIGEST","revoked":false}"#;
    let bad_digest = dir.join("digest.json");
    std::fs::write(
        &bad_digest,
        format!(
            r#"{{"version":1,"tokens":[{}]}}"#,
            record.replace("DIGEST", "zz")
        ),
    )
    .unwrap();
    assert!(matches!(
        TokenStore::load_from_file(&bad_digest),
        Err(AuthError::Corrupt(_))
    ));

    let good = record.replace("DIGEST", &sha256_hex("sace_tok_dup"));
    let duplicate = dir.join("dup.json");
    std::fs::write(
        &duplicate,
        format!(r#"{{"version":1,"tokens":[{good},{good}]}}"#),
    )
    .unwrap();
    assert!(matches!(
        TokenStore::load_from_file(&duplicate),
        Err(AuthError::Corrupt(_))
    ));
    std::fs::remove_dir_all(&dir).unwrap();
}

async fn extract(store: &Arc<TokenStore>, auth: Option<&str>) -> Result<AuthAgent, AuthRejection> {
    let mut builder = Request::builder().uri("/");
    if let Some(value) = auth {
        builder = builder.header(header::AUTHORIZATION, value);
    }
    let (mut parts, ()) = builder.body(()).unwrap().into_parts();
    AuthAgent::from_request_parts(&mut parts, store).await
}

#[tokio::test]
async fn extractor_rejects_bad_credentials_with_401() {
    let store = Arc::new(TokenStore::new());
    let minted = store
        .mint_token("agent-a", Role::Commit, repos(&["repo-1"]))
        .unwrap();
    let revoked = store
        .mint_token("agent-b", Role::Commit, repos(&["repo-1"]))
        .unwrap();
    store.revoke_token(&revoked.token_id).unwrap();

    assert_eq!(
        extract(&store, None).await,
        Err(AuthRejection::MissingCredentials)
    );
    let basic = format!("Basic {}", minted.token);
    let revoked_header = format!("Bearer {}", revoked.token);
    for bad in [
        "",
        "Bearer",
        "Bearer ",
        basic.as_str(),
        "Bearer sace_tok_nope",
        revoked_header.as_str(),
    ] {
        let rejection = extract(&store, Some(bad)).await.unwrap_err();
        assert_eq!(rejection, AuthRejection::InvalidCredentials, "{bad:?}");
        assert_eq!(rejection.status(), StatusCode::UNAUTHORIZED);
    }

    let ok = extract(&store, Some(&format!("bearer  {} ", minted.token)))
        .await
        .unwrap();
    assert_eq!(ok.0, minted.claims);
}

#[tokio::test]
async fn rejection_renders_json_with_www_authenticate() {
    let response = AuthRejection::MissingCredentials.into_response();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        response.headers().get(header::WWW_AUTHENTICATE).unwrap(),
        "Bearer realm=\"sace\""
    );
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"], "unauthorized");

    let forbidden = AuthRejection::Forbidden {
        repo_id: "repo-1".to_string(),
        required: Role::Admin,
    }
    .into_response();
    assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);
    assert!(forbidden.headers().get(header::WWW_AUTHENTICATE).is_none());
    let body = axum::body::to_bytes(forbidden.into_body(), 4096)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"], "forbidden");
    assert!(json["message"].as_str().unwrap().contains("repo-1"));

    assert_eq!(
        AuthRejection::from(AuthError::LockPoisoned).status(),
        StatusCode::INTERNAL_SERVER_ERROR
    );
}

async fn commit_handler(
    agent: AuthAgent,
    Path(repo): Path<String>,
) -> Result<String, AuthRejection> {
    agent.require(&repo, Role::Commit)?;
    Ok(agent.0.agent_id)
}

async fn status_for(router: &Router, uri: &str, auth: Option<&str>) -> StatusCode {
    let mut builder = Request::builder().uri(uri);
    if let Some(value) = auth {
        builder = builder.header(header::AUTHORIZATION, value);
    }
    let request = builder.body(axum::body::Body::empty()).unwrap();
    router.clone().oneshot(request).await.unwrap().status()
}

#[tokio::test]
async fn router_returns_200_401_403() {
    let store = Arc::new(TokenStore::new());
    let committer = store
        .mint_token("committer", Role::Commit, repos(&["repo-1"]))
        .unwrap();
    let reader = store
        .mint_token("reader", Role::Read, repos(&["*"]))
        .unwrap();
    let router = Router::new()
        .route("/repos/{repo}/commit", get(commit_handler))
        .with_state(Arc::clone(&store));
    let committer_auth = format!("Bearer {}", committer.token);
    let reader_auth = format!("Bearer {}", reader.token);

    assert_eq!(
        status_for(&router, "/repos/repo-1/commit", Some(&committer_auth)).await,
        StatusCode::OK
    );
    assert_eq!(
        status_for(&router, "/repos/repo-1/commit", None).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        status_for(
            &router,
            "/repos/repo-1/commit",
            Some("Bearer sace_tok_bogus")
        )
        .await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        status_for(&router, "/repos/repo-2/commit", Some(&committer_auth)).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        status_for(&router, "/repos/repo-1/commit", Some(&reader_auth)).await,
        StatusCode::FORBIDDEN
    );
    store.revoke_token(&committer.token_id).unwrap();
    assert_eq!(
        status_for(&router, "/repos/repo-1/commit", Some(&committer_auth)).await,
        StatusCode::UNAUTHORIZED
    );
}

#[test]
fn live_reload_swaps_minted_and_revoked_tokens_and_survives_corrupt_files() {
    let dir = scratch_dir("reload");
    let path = dir.join("tokens.json");
    // `serve` before any `token create`: an empty, file-backed store.
    let live = TokenStore::load_from_file(&path).unwrap();
    assert_eq!(live.source_path(), Some(path.clone()));
    assert!(
        !live.reload_if_changed().unwrap(),
        "missing file is a no-op"
    );

    // `sace-server token create` in another process.
    let cli = TokenStore::load_from_file(&path).unwrap();
    let old = cli
        .mint_token("vm-old", Role::Commit, repos(&["*"]))
        .unwrap();
    cli.save_to_file(&path).unwrap();
    // An unknown token triggers one on-demand reload: valid on its very first use.
    assert_eq!(live.verify_bearer(&old.token).unwrap().agent_id, "vm-old");
    assert!(!live.reload_if_changed().unwrap(), "already applied");

    // Revocation is picked up by the next (periodic / admin) reload.
    let cli = TokenStore::load_from_file(&path).unwrap();
    cli.revoke_token(&old.token_id).unwrap();
    let new = cli.mint_token("vm-new", Role::Read, repos(&["a"])).unwrap();
    cli.save_to_file(&path).unwrap();
    assert!(live.verify_bearer(&old.token).is_ok(), "not reloaded yet");
    assert!(live.reload_if_changed().unwrap());
    assert!(matches!(
        live.verify_bearer(&old.token),
        Err(AuthError::Revoked)
    ));
    assert_eq!(live.verify_bearer(&new.token).unwrap().role, Role::Read);

    // A corrupt edit is rejected once; the live tokens keep working.
    std::fs::write(&path, b"{not json").unwrap();
    assert!(live.reload_if_changed().is_err());
    assert!(
        !live.reload_if_changed().unwrap(),
        "a rejected version is not retried"
    );
    assert!(live.verify_bearer(&new.token).is_ok());
    assert!(
        live.reload_from_path(&path).is_err(),
        "forced reload re-parses"
    );
    assert!(live.verify_bearer(&new.token).is_ok());

    // In-memory stores never reload (they would wipe tokens minted in memory).
    let memory = TokenStore::new();
    let minted = memory
        .mint_token("vm-mem", Role::Read, repos(&["*"]))
        .unwrap();
    assert!(!memory.reload_if_changed().unwrap());
    assert!(memory.verify_bearer(&minted.token).is_ok());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn active_token_metadata_contains_only_live_grants() -> Result<(), Box<dyn std::error::Error>> {
    let store = TokenStore::new();
    store.mint_scoped_token(
        "writer",
        Role::Commit,
        vec!["repo".to_owned()],
        vec!["src/**".to_owned()],
        vec!["src/private/**".to_owned()],
        false,
    )?;
    let revoked = store.mint_token("retired", Role::Read, vec!["repo".to_owned()])?;
    store.revoke_token(&revoked.token_id)?;
    assert_eq!(store.active_token_count(), 1);
    assert_eq!(
        serde_json::to_value(store.list_metadata())?,
        serde_json::json!([{
            "agent_id": "writer",
            "role": "commit",
            "repos": ["repo"],
            "allowed_paths": ["src/**"],
            "denied_paths": ["src/private/**"],
        }]),
    );
    Ok(())
}

//! End-to-end tests for `propose_merge` and `approve_merge` bound `ReviewPacket` workflow (#25).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration tests assert fixture setup succeeds"
)]

use sace_adapter_text::TextAdapter;
use sace_engine::{LanguageAdapter, MemoryStore, ObjectStore, RouterAdapter};
use sace_model::CallerPolicyScope;
use sace_sgp::review_merge::deterministic_proposal_id;
use sace_sgp::tool_registry::{SgpTool, ToolRole};
use sace_sgp::{SgpServer, ToolRequest, ToolResponse};
use serde_json::{Value, json};
use std::path::Path;

struct ReviewMergeFixture {
    adapter: RouterAdapter,
    server: SgpServer,
    store: MemoryStore,
}

impl ReviewMergeFixture {
    fn new(files: &[(&str, &str)]) -> Self {
        // @sace-calls new
        let adapter = RouterAdapter::new().with_fallback("text", Box::new(TextAdapter::new()));
        let mut symbols = std::collections::BTreeMap::new();
        let mut containers = std::collections::BTreeMap::new();
        for (path, content) in files {
            let parsed = adapter.parse_in_memory(path, content).unwrap();
            symbols.extend(parsed.symbols);
            containers.extend(parsed.containers);
        }
        let snapshot = sace_model::Snapshot::from_maps(symbols, containers);
        let mut server = SgpServer::new(3, 64).with_repo_root(Path::new("."));
        server.set_caller_policy_scope(CallerPolicyScope::default());
        Self {
            adapter,
            server,
            store: MemoryStore::init_with_root(snapshot, "main").0,
        }
    }

    fn as_non_admin(&mut self) {
        // @sace-calls as_non_admin
        self.server
            .set_caller_policy_scope(CallerPolicyScope::default());
    }

    fn as_admin(&mut self) {
        // @sace-calls as_admin
        self.server
            .set_caller_policy_scope(CallerPolicyScope::unrestricted_admin());
    }

    fn call_as(&mut self, session: &str, tool: &str, params: Value) -> ToolResponse {
        // @sace-calls call_as
        self.server.handle(
            &mut self.store,
            &self.adapter,
            &ToolRequest {
                session_id: session.to_owned(),
                tool: tool.to_owned(),
                params,
            },
        )
    }

    fn ok_as(&mut self, session: &str, tool: &str, params: Value) -> Value {
        // @sace-calls ok_as
        let reply = self.call_as(session, tool, params);
        assert!(reply.ok, "{tool} failed: {}", reply.result);
        reply.result
    }

    fn commit_file(&mut self, session: &str, ref_name: &str, path: &str, content: &str) -> String {
        // @sace-calls commit_file
        let tx = self.ok_as(session, "begin_tx", json!({ "ref": ref_name }))["tx_id"]
            .as_u64()
            .unwrap();
        self.ok_as(
            session,
            "write_file",
            json!({ "tx_id": tx, "path": path, "content": content, "overwrite": true }),
        );
        self.ok_as(
            session,
            "commit",
            json!({ "tx_id": tx, "message": format!("update {path}") }),
        )["commit_id"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn ref_head(&self, ref_name: &str) -> String {
        // @sace-calls ref_head
        self.store.get_ref(ref_name).unwrap()
    }

    fn read_file_at(&self, ref_name: &str, path: &str) -> String {
        // @sace-calls read_file_at
        let head = self.store.get_ref(ref_name).unwrap();
        let commit = self.store.get_commit(&head).unwrap();
        let snap = self.store.get_snapshot(&commit.snapshot_id).unwrap();
        let cid = snap
            .containers
            .values()
            .find(|c| c.path_meta == path)
            .unwrap()
            .container_id
            .clone();
        snap.symbols
            .values()
            .find(|sv| sv.alive && sv.container_id == cid)
            .unwrap()
            .body
            .clone()
    }
}

#[test]
fn review_merge_non_admin_proposes_deterministic_packet() {
    assert_eq!(
        SgpTool::ProposeMerge.descriptor().required_role,
        ToolRole::Commit
    );
    assert_eq!(
        SgpTool::ApproveMerge.descriptor().required_role,
        ToolRole::Admin
    );

    let mut fx = ReviewMergeFixture::new(&[("docs/spec.txt", "line 1\n")]);
    let main_head = fx.ref_head("main");
    fx.ok_as(
        "agent-1",
        "create_branch",
        json!({ "name": "feat/a", "from_ref": "main" }),
    );
    fx.commit_file("agent-1", "feat/a", "docs/spec.txt", "line 1\nline 2\n");

    fx.as_non_admin();
    let p1 = fx.ok_as(
        "agent-1",
        "propose_merge",
        json!({ "source_ref": "feat/a", "target_ref": "main" }),
    );
    let p2 = fx.ok_as(
        "agent-2",
        "propose_merge",
        json!({ "source_ref": "feat/a", "target_ref": "main" }),
    );

    let digest = p1["packet_digest"].as_str().unwrap();
    let proposal_id = p1["proposal_id"].as_str().unwrap();
    assert_eq!(digest.len(), 64);
    assert_eq!(proposal_id, deterministic_proposal_id(digest));
    assert_eq!(p2["proposal_id"], json!(proposal_id));
    assert_eq!(p2["packet_digest"], json!(digest));
    assert_eq!(p1["expected_head"], json!(main_head));
    assert_eq!(p1["changed_symbol_count"], json!(1));
    assert_eq!(
        fx.ref_head("main"),
        main_head,
        "propose_merge must never mutate main"
    );
}

#[test]
fn review_merge_non_admin_approve_is_rejected() {
    let mut fx = ReviewMergeFixture::new(&[("docs/spec.txt", "base\n")]);
    let main_head = fx.ref_head("main");
    fx.ok_as(
        "agent-1",
        "create_branch",
        json!({ "name": "feat/b", "from_ref": "main" }),
    );
    fx.commit_file("agent-1", "feat/b", "docs/spec.txt", "base\nfeature\n");

    fx.as_non_admin();
    let proposed = fx.ok_as(
        "agent-1",
        "propose_merge",
        json!({ "source_ref": "feat/b", "target_ref": "main" }),
    );
    let proposal_id = proposed["proposal_id"].as_str().unwrap();
    let packet_digest = proposed["packet_digest"].as_str().unwrap();

    let direct = fx.call_as(
        "agent-1",
        "approve_merge",
        json!({
            "proposal_id": proposal_id,
            "packet_digest": packet_digest,
            "expected_head": main_head,
        }),
    );
    assert!(!direct.ok);
    assert_eq!(direct.result["error_code"], json!("UnauthorizedApprover"));
    assert_eq!(direct.result["code"], json!("forbidden"));

    let via_sgp = fx.call_as(
        "agent-1",
        "sgp",
        json!({
            "steps": [{
                "op": "approve_merge",
                "proposal_id": proposal_id,
                "packet_digest": packet_digest,
                "expected_head": main_head,
            }]
        }),
    );
    assert!(!via_sgp.ok);
    assert_eq!(via_sgp.result["error"]["code"], json!("forbidden"));
    assert_eq!(fx.ref_head("main"), main_head);
}

#[test]
fn review_merge_admin_rejects_tampered_digest_and_source_drift() {
    let mut fx = ReviewMergeFixture::new(&[("docs/spec.txt", "v0\n")]);
    let main_head = fx.ref_head("main");
    fx.ok_as(
        "agent-1",
        "create_branch",
        json!({ "name": "feat/c", "from_ref": "main" }),
    );
    fx.commit_file("agent-1", "feat/c", "docs/spec.txt", "v1\n");

    fx.as_non_admin();
    let proposed = fx.ok_as(
        "agent-1",
        "propose_merge",
        json!({ "source_ref": "feat/c", "target_ref": "main" }),
    );
    let proposal_id = proposed["proposal_id"].as_str().unwrap().to_owned();
    let packet_digest = proposed["packet_digest"].as_str().unwrap().to_owned();

    fx.as_admin();
    let mut bad_digest = packet_digest.clone();
    let flipped = if bad_digest.ends_with('0') { '1' } else { '0' };
    bad_digest.pop();
    bad_digest.push(flipped);
    let tampered = fx.call_as(
        "admin-1",
        "approve_merge",
        json!({
            "proposal_id": proposal_id,
            "packet_digest": bad_digest,
            "expected_head": main_head,
        }),
    );
    assert!(!tampered.ok);
    assert_eq!(tampered.result["error_code"], json!("StaleReview"));
    assert_eq!(tampered.result["code"], json!("stale_review"));
    assert_eq!(fx.ref_head("main"), main_head);

    fx.as_non_admin();
    fx.commit_file("agent-1", "feat/c", "docs/spec.txt", "v2\n");
    fx.as_admin();
    let drifted = fx.call_as(
        "admin-1",
        "sgp",
        json!({
            "steps": [{
                "op": "approve_merge",
                "proposal_id": proposal_id,
                "packet_digest": packet_digest,
                "expected_head": main_head,
            }]
        }),
    );
    assert!(!drifted.ok);
    assert_eq!(drifted.result["error"]["code"], json!("stale_review"));
    assert_eq!(fx.ref_head("main"), main_head);
}

#[test]
fn review_merge_admin_checks_expected_head_and_lands_exact_proposal() {
    let mut fx = ReviewMergeFixture::new(&[("docs/a.txt", "a0\n"), ("docs/b.txt", "b0\n")]);
    let head0 = fx.ref_head("main");
    fx.ok_as(
        "agent-1",
        "create_branch",
        json!({ "name": "feat/d", "from_ref": "main" }),
    );
    fx.commit_file("agent-1", "feat/d", "docs/b.txt", "b1\n");

    fx.as_non_admin();
    let first = fx.ok_as(
        "agent-1",
        "sgp",
        json!({
            "steps": [{
                "op": "propose_merge",
                "source_ref": "feat/d",
                "target_ref": "main"
            }]
        }),
    );
    let first_prop = &first["steps"][0]["result"];
    let first_id = first_prop["proposal_id"].as_str().unwrap().to_owned();
    let first_digest = first_prop["packet_digest"].as_str().unwrap().to_owned();

    fx.as_admin();
    let head1 = fx.commit_file("admin-1", "main", "docs/a.txt", "a1\n");
    assert_ne!(head1, head0);
    let moved = fx.call_as(
        "admin-1",
        "sgp",
        json!({
            "steps": [{
                "op": "approve_merge",
                "proposal_id": first_id,
                "packet_digest": first_digest,
                "expected_head": head0,
            }]
        }),
    );
    assert!(!moved.ok);
    assert_eq!(moved.result["error"]["code"], json!("head_moved"));
    assert_eq!(fx.ref_head("main"), head1);

    fx.as_non_admin();
    let fresh = fx.ok_as(
        "agent-1",
        "sgp",
        json!({
            "steps": [{
                "op": "propose_merge",
                "source_ref": "feat/d",
                "target_ref": "main"
            }]
        }),
    );
    let fresh_prop = &fresh["steps"][0]["result"];
    let fresh_id = fresh_prop["proposal_id"].as_str().unwrap().to_owned();
    let fresh_digest = fresh_prop["packet_digest"].as_str().unwrap().to_owned();
    assert_eq!(fresh_prop["expected_head"], json!(head1));

    fx.as_admin();
    let approved = fx.ok_as(
        "admin-1",
        "sgp",
        json!({
            "steps": [{
                "op": "approve_merge",
                "proposal_id": fresh_id,
                "packet_digest": fresh_digest,
                "expected_head": head1,
            }]
        }),
    );
    let landing = &approved["steps"][0]["result"];
    assert_eq!(landing["approved"], json!(true));
    let new_head = landing["new_head"].as_str().unwrap().to_owned();
    assert_ne!(new_head, head1);
    assert_eq!(fx.ref_head("main"), new_head);
    assert_eq!(fx.read_file_at("main", "docs/a.txt"), "a1\n");
    assert_eq!(fx.read_file_at("main", "docs/b.txt"), "b1\n");

    let replay = fx.call_as(
        "admin-1",
        "approve_merge",
        json!({
            "proposal_id": fresh_id,
            "packet_digest": fresh_digest,
            "expected_head": head1,
        }),
    );
    assert!(!replay.ok);
    assert_eq!(replay.result["error_code"], json!("HeadMoved"));
}

#[test]
fn review_merge_binds_conflict_resolutions_and_verification_digests() {
    let mut fx = ReviewMergeFixture::new(&[("docs/shared.txt", "line\n")]);
    fx.ok_as(
        "agent-1",
        "create_branch",
        json!({ "name": "feat/conflict", "from_ref": "main" }),
    );
    fx.commit_file(
        "agent-1",
        "feat/conflict",
        "docs/shared.txt",
        "branch-side\n",
    );
    fx.as_admin();
    let main_head = fx.commit_file("admin-1", "main", "docs/shared.txt", "main-side\n");

    fx.as_non_admin();
    let conflict = fx.call_as(
        "agent-1",
        "propose_merge",
        json!({ "source_ref": "feat/conflict", "target_ref": "main" }),
    );
    assert!(!conflict.ok);
    assert_eq!(conflict.result["code"], json!("merge_conflict"));
    assert_eq!(fx.ref_head("main"), main_head);

    let snap = fx
        .store
        .get_snapshot(&fx.store.get_commit(&main_head).unwrap().snapshot_id)
        .unwrap();
    let sym_id = snap.live_symbols().next().unwrap().0.clone();

    let proposed = fx.ok_as(
        "agent-1",
        "propose_merge",
        json!({
            "source_ref": "feat/conflict",
            "target_ref": "main",
            "resolutions": { &sym_id: "resolved-both\n" },
            "verification_digests": { "cargo_test": "a".repeat(64) },
            "protection_rules": [{
                "ref_pattern": "main",
                "forbid_direct_writes": true,
                "forbid_delete": true,
                "require_bound_review_packet": true
            }]
        }),
    );
    assert_eq!(proposed["resolved_conflict_count"], json!(1));
    assert_eq!(
        proposed["packet"]["verification_digests"]["cargo_test"],
        json!("a".repeat(64))
    );

    fx.as_admin();
    let approved = fx.ok_as(
        "admin-1",
        "approve_merge",
        json!({
            "proposal_id": proposed["proposal_id"],
            "packet_digest": proposed["packet_digest"],
            "expected_head": main_head,
        }),
    );
    assert_eq!(approved["approved"], json!(true));
    assert_eq!(
        fx.read_file_at("main", "docs/shared.txt"),
        "resolved-both\n"
    );
}

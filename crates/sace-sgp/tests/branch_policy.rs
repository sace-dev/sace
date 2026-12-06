//! End-to-end tests for main-first branch creation policy (`[policy.branches]`, #367).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration tests assert fixture setup succeeds"
)]

use sace_adapter_text::TextAdapter;
use sace_engine::{LanguageAdapter, MemoryStore, RouterAdapter};
use sace_model::CallerPolicyScope;
use sace_sgp::{SgpServer, ToolRequest, ToolResponse};
use serde_json::{Value, json};
use std::collections::BTreeMap;

struct BranchPolicyFixture {
    adapter: RouterAdapter,
    server: SgpServer,
    store: MemoryStore,
}

impl BranchPolicyFixture {
    fn new(sace_toml: Option<&str>) -> Self {
        let adapter = RouterAdapter::new()
            .with_fallback("text", Box::new(TextAdapter::from_spec("**").unwrap()));
        let mut symbols = BTreeMap::new();
        let mut containers = BTreeMap::new();
        let mut files = vec![("notes.txt", "hello\n")];
        if let Some(cfg) = sace_toml {
            files.push(("sace.toml", cfg));
        }
        for (path, content) in files {
            let parsed = adapter.parse_in_memory(path, content).unwrap();
            symbols.extend(parsed.symbols);
            containers.extend(parsed.containers);
        }
        let snapshot = sace_model::Snapshot::from_maps(symbols, containers);
        let server = SgpServer::new(3, 64);
        Self {
            adapter,
            server,
            store: MemoryStore::init_with_root(snapshot, "main").0,
        }
    }

    fn as_agent(&mut self, id: &str) {
        self.server.set_caller_policy_scope(CallerPolicyScope {
            agent_id: id.to_owned(),
            is_admin: false,
            ..CallerPolicyScope::default()
        });
    }

    fn as_admin(&mut self) {
        self.server
            .set_caller_policy_scope(CallerPolicyScope::unrestricted_admin());
    }

    fn call(&mut self, session: &str, tool: &str, params: Value) -> ToolResponse {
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
}

#[test]
fn commit_role_denied_by_default_via_tool_and_sgp_pipeline() {
    let mut fx = BranchPolicyFixture::new(None);
    fx.as_agent("agent-commit");

    let reply = fx.call(
        "agent-commit",
        "create_branch",
        json!({ "name": "feat/nope", "from_ref": "main" }),
    );
    assert!(!reply.ok, "default policy must deny Role::Commit");
    assert_eq!(reply.result["error_code"], "POLICY_DENIED");
    assert_eq!(
        reply.result["policy_violation"]["rule_id"],
        "policy.main_first"
    );
    assert!(
        reply.result["fix_hint"]
            .as_str()
            .unwrap()
            .contains("sgp pr")
    );

    let sgp_reply = fx.call(
        "agent-commit",
        "sgp",
        json!({
            "steps": [{
                "op": "branch",
                "action": "create",
                "name": "feat/nope-sgp",
                "from_ref": "main",
                "reason": "experiment"
            }]
        }),
    );
    assert!(!sgp_reply.ok, "sgp pipeline must deny Role::Commit");
    assert_eq!(sgp_reply.result["error"]["code"], "policy_denied");
    assert!(
        sgp_reply.result["error"]["fix_hint"]
            .as_str()
            .unwrap()
            .contains("sgp pr")
    );
}

#[test]
fn opt_in_policy_enforces_typed_reason_and_records_audit_metadata() {
    let cfg = r#"
[policy.branches]
allow_agent_create = true
allowed_reasons = ["experiment", "quarantine"]
"#;
    let mut fx = BranchPolicyFixture::new(Some(cfg));
    fx.as_agent("agent-exp");

    // Missing reason -> denied.
    let missing = fx.call(
        "agent-exp",
        "create_branch",
        json!({ "name": "exp/missing", "from_ref": "main" }),
    );
    assert!(!missing.ok);
    assert_eq!(missing.result["error_code"], "POLICY_DENIED");
    assert_eq!(
        missing.result["policy_violation"]["rule_id"],
        "policy.main_first"
    );

    // Invalid string -> clear error naming all 4 reasons.
    let invalid = fx.call(
        "agent-exp",
        "create_branch",
        json!({ "name": "exp/bad", "from_ref": "main", "reason": "feature" }),
    );
    assert!(!invalid.ok);
    let err_msg = invalid.result["error"].as_str().unwrap();
    for expected in ["experiment", "breaking_migration", "release", "quarantine"] {
        assert!(err_msg.contains(expected), "{err_msg}");
    }

    // Disallowed reason -> denied with policy.main_first.
    let disallowed = fx.call(
        "agent-exp",
        "create_branch",
        json!({ "name": "rel/1", "from_ref": "main", "reason": "release" }),
    );
    assert!(!disallowed.ok);
    assert_eq!(disallowed.result["error_code"], "POLICY_DENIED");
    assert_eq!(
        disallowed.result["policy_violation"]["rule_id"],
        "policy.main_first"
    );

    // Allowed reason -> succeeds and records audit metadata.
    let created = fx.call(
        "agent-exp",
        "create_branch",
        json!({ "name": "exp/ok", "from_ref": "main", "reason": "experiment" }),
    );
    assert!(created.ok, "{}", created.result);
    assert_eq!(created.result["reason"], "experiment");
    assert_eq!(created.result["created_by"], "agent-exp");

    // list_branches includes reason and created_by.
    let listed = fx.call("agent-exp", "list_branches", json!({}));
    assert!(listed.ok, "{}", listed.result);
    let entry = listed.result["branches"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["name"] == "exp/ok")
        .expect("exp/ok in list_branches");
    assert_eq!(entry["reason"], "experiment");
    assert_eq!(entry["created_by"], "agent-exp");

    // delete_branch cleans up audit metadata.
    let deleted = fx.call("agent-exp", "delete_branch", json!({ "name": "exp/ok" }));
    assert!(deleted.ok, "{}", deleted.result);
    assert!(!fx.server.branch_audit_records().contains_key("exp/ok"));
}

#[test]
fn admin_allowed_by_default_and_gated_by_require_reason_for_admin() {
    let mut default_fx = BranchPolicyFixture::new(None);
    default_fx.as_admin();
    let created = default_fx.call(
        "admin-1",
        "create_branch",
        json!({ "name": "release/v1", "from_ref": "main" }),
    );
    assert!(created.ok, "{}", created.result);
    assert_eq!(created.result["created_by"], "admin-1");
    assert!(created.result.get("reason").is_none());

    let strict_cfg = r#"
[policy.branches]
require_reason_for_admin = true
allowed_reasons = ["release"]
"#;
    let mut strict_fx = BranchPolicyFixture::new(Some(strict_cfg));
    strict_fx.as_admin();
    let denied = strict_fx.call(
        "admin-1",
        "create_branch",
        json!({ "name": "release/v2", "from_ref": "main" }),
    );
    assert!(!denied.ok);
    assert_eq!(denied.result["error_code"], "POLICY_DENIED");
    assert_eq!(
        denied.result["policy_violation"]["rule_id"],
        "policy.main_first"
    );

    let ok = strict_fx.call(
        "admin-1",
        "create_branch",
        json!({ "name": "release/v2", "from_ref": "main", "reason": "release" }),
    );
    assert!(ok.ok, "{}", ok.result);
    assert_eq!(ok.result["reason"], "release");
    assert_eq!(ok.result["created_by"], "admin-1");
}

//! Cleanup gates through the embedded SGP pipeline and canonical tool dispatcher.

#![allow(
    clippy::unwrap_used,
    reason = "integration tests assert fixture setup succeeds"
)]

use sace_adapter_config::ConfigAdapter;
use sace_adapter_text::TextAdapter;
use sace_engine::{LanguageAdapter, MemoryStore, ObjectStore, RouterAdapter};
use sace_model::CallerPolicyScope;
use sace_sgp::{SgpServer, ToolRequest, ToolResponse, repo_config};
use serde_json::{Value, json};
use std::path::Path;

const CLEANUP: &str = r#"
[[cleanup]]
id = "replace-api"
forbid = "legacy"
scopes = ["contents"]
paths = ["**/*.txt"]

[repo]
exclude = ["cache/**"]
"#;

struct Fixture {
    adapter: RouterAdapter,
    server: SgpServer,
    store: MemoryStore,
}

impl Fixture {
    fn new(config: &str) -> Self {
        Self::with_source(config, "docs/reference.txt", "legacy API\n")
    }

    fn with_source(config: &str, path: &str, content: &str) -> Self {
        let adapter = RouterAdapter::new()
            .with("config", Box::new(ConfigAdapter::new()))
            .with_fallback("text", Box::new(TextAdapter::new()));
        let settings = adapter.parse_in_memory("sace.toml", config).unwrap();
        let source = adapter.parse_in_memory(path, content).unwrap();
        let snapshot = sace_model::Snapshot::from_maps(
            settings.symbols.into_iter().chain(source.symbols).collect(),
            settings
                .containers
                .into_iter()
                .chain(source.containers)
                .collect(),
        );
        let mut server = SgpServer::new(3, 64).with_repo_root(Path::new("."));
        server.set_caller_policy_scope(CallerPolicyScope {
            allow_protected: true,
            ..CallerPolicyScope::default()
        });
        Self {
            adapter,
            server,
            store: MemoryStore::init_with_root(snapshot, "main").0,
        }
    }

    fn call(&mut self, tool: &str, params: Value) -> ToolResponse {
        self.server.handle(
            &mut self.store,
            &self.adapter,
            &ToolRequest {
                session_id: "test-agent".into(),
                tool: tool.into(),
                params,
            },
        )
    }

    fn ok(&mut self, tool: &str, params: Value) -> Value {
        let reply = self.call(tool, params);
        assert!(reply.ok, "{tool} failed: {}", reply.result);
        reply.result
    }

    fn fails(&mut self, tool: &str, params: Value, expected: &str) {
        let reply = self.call(tool, params);
        assert!(!reply.ok, "{tool} succeeded: {}", reply.result);
        assert!(
            reply.result.to_string().contains(expected),
            "{tool} expected {expected}: {}",
            reply.result
        );
    }

    fn begin(&mut self) -> u64 {
        self.ok("begin_tx", json!({}))["tx_id"].as_u64().unwrap()
    }

    fn write(&mut self, tx: u64, path: &str, content: &str) -> ToolResponse {
        self.call(
            "write_file",
            json!({ "tx_id": tx, "path": path, "content": content, "overwrite": true }),
        )
    }

    fn config(&self) -> String {
        let head = self.store.get_ref("main").unwrap();
        let commit = self.store.get_commit(&head).unwrap();
        repo_config::snapshot::read_text(&self.store, &commit.snapshot_id)
            .unwrap()
            .unwrap()
    }
}

#[test]
fn cleanup_configuration_requires_removable_top_level_blocks() {
    for text in [
        r#"cleanup = [{ id = "done", forbid = "legacy" }]"#,
        "cleanup = []",
        "[cleanup]\nid = 'done'\nforbid = 'legacy'\n",
    ] {
        let issues = repo_config::RepoConfig::parse(text).unwrap_err();
        assert_eq!(issues[0].key, "cleanup");
        assert_eq!(
            issues[0].message,
            "declare each cleanup gate as a top-level [[cleanup]] table block so it can be retired or cancelled cleanly",
        );
    }

    let mut repo = Fixture::new(
        "[[cleanup]]\nid = 'done'\nforbid = 'absent'\n\n[[cleanup]]\nid = 'active'\nforbid = 'legacy'\n",
    );
    assert_eq!(
        repo.ok("cleanup_retire", json!({ "id": "done" }))["retired"],
        json!(["done"]),
    );
    repo.server
        .set_caller_policy_scope(CallerPolicyScope::unrestricted_admin());
    assert_eq!(
        repo.ok(
            "cleanup_cancel",
            json!({ "id": "active", "reason": "scope changed" }),
        )["cancelled"],
        json!(["active"]),
    );
    assert!(!repo.config().contains("[[cleanup]]"));
}

#[test]
fn multiline_cleanup_cannot_retire_while_a_match_spans_symbols() {
    let mut repo = Fixture::with_source(
        "[[cleanup]]\nid = 'split'\nforbid = \"old = 1\\n[next]\"\npaths = ['fixture.toml']\n",
        "fixture.toml",
        "[first]\nold = 1\n[next]\nvalue = 2\n",
    );
    let status = repo.ok("cleanup_status", json!({ "id": "split" }));
    assert_eq!(status["cleanups"][0]["remaining"], 1);
    repo.fails("cleanup_retire", json!({ "id": "split" }), "1 remaining");
}

#[test]
fn cleanup_status_reads_snapshot_and_transaction_and_retire_commits_at_zero() {
    let mut repo = Fixture::new(CLEANUP);
    let result = repo.ok(
        "sgp",
        json!({
            "steps": [
                { "op": "cleanup", "id": "replace-api", "step_id": "progress", "limit": 0 },
                { "op": "cleanup", "id": "replace-api" }
            ]
        }),
    );
    assert_eq!(result["steps"][0]["id"], "progress");
    assert_eq!(result["steps"][0]["result"]["cleanups"][0]["remaining"], 1);
    assert_eq!(
        result["steps"][0]["result"]["cleanups"][0]["truncated"],
        true
    );
    assert_eq!(
        result["steps"][1]["result"]["cleanups"][0]["violations"][0]["path"],
        "docs/reference.txt"
    );
    repo.fails(
        "cleanup_retire",
        json!({ "id": "replace-api" }),
        "1 remaining",
    );

    let tx = repo.begin();
    let reply = repo.write(tx, "docs/reference.txt", "modern API\n");
    assert!(reply.ok, "{}", reply.result);
    assert_eq!(
        repo.ok("cleanup_status", json!({ "tx_id": tx }))["total_remaining"],
        0
    );
    assert_eq!(
        repo.ok("cleanup_status", json!({ "ref": "main" }))["total_remaining"],
        1
    );
    assert_eq!(
        repo.ok("commit", json!({ "tx_id": tx }))["cleanups_ready_to_retire"],
        json!(["replace-api"])
    );
    repo.server.set_caller_policy_scope(CallerPolicyScope {
        deny_paths: vec!["sace.toml".into()],
        ..CallerPolicyScope::default()
    });
    repo.fails(
        "cleanup_retire",
        json!({ "id": "replace-api" }),
        "deny_paths",
    );
    repo.server
        .set_caller_policy_scope(CallerPolicyScope::default());
    let retired = repo.ok(
        "sgp",
        json!({ "steps": [{ "op": "cleanup_retire", "id": "replace-api" }] }),
    );
    assert_eq!(
        retired["steps"][0]["result"]["retired"],
        json!(["replace-api"])
    );
    assert!(!repo.config().contains("[[cleanup]]"));
    assert!(repo.config().contains("[repo]\nexclude = [\"cache/**\"]"));
}

#[test]
fn active_gate_blocks_new_occurrences_config_removal_and_pr_export() {
    let mut repo = Fixture::new(CLEANUP);
    let head = repo.store.get_ref("main").unwrap();
    repo.fails(
        "export_pr",
        json!({ "dry_run": true }),
        "replace-api (1 remaining)",
    );
    let growth = repo.begin();
    let reply = repo.write(growth, "docs/addition.txt", "legacy again\n");
    if reply.ok {
        let denied = repo.call("commit", json!({ "tx_id": growth }));
        assert!(!denied.ok && denied.result.to_string().contains("replace-api"));
    } else {
        assert!(
            reply.result.to_string().contains("replace-api"),
            "{}",
            reply.result
        );
    }
    repo.ok("abort", json!({ "tx_id": growth }));

    let remove = repo.begin();
    let reply = repo.write(remove, "sace.toml", "[repo]\nexclude = [\"cache/**\"]\n");
    assert!(!reply.ok, "{}", reply.result);
    assert_eq!(
        reply.result["policy_violation"]["code"],
        "policy_config_protected"
    );
    assert_eq!(repo.store.get_ref("main").unwrap(), head);
}

#[test]
fn only_audited_admin_cancel_can_remove_an_active_cleanup() {
    let mut repo = Fixture::new(CLEANUP);
    repo.fails(
        "cleanup_cancel",
        json!({ "id": "replace-api", "reason": "scope changed" }),
        "Admin",
    );
    repo.server
        .set_caller_policy_scope(CallerPolicyScope::unrestricted_admin());
    repo.fails(
        "cleanup_cancel",
        json!({ "id": "replace-api", "reason": "  " }),
        "non-empty reason",
    );
    for (tool, args) in [
        ("cleanup_status", json!({ "unknown": true })),
        ("cleanup_retire", json!({ "unknown": true })),
        (
            "cleanup_cancel",
            json!({ "id": "replace-api", "reason": "ok", "unknown": true }),
        ),
    ] {
        repo.fails(tool, args, "unknown field");
    }

    let manual = repo.begin();
    let reply = repo.write(manual, "sace.toml", "[repo]\nexclude = [\"cache/**\"]\n");
    assert!(reply.ok, "{}", reply.result);
    repo.fails(
        "commit",
        json!({ "tx_id": manual, "message": "cancel-cleanup(replace-api): spoofed" }),
        "replace-api",
    );
    repo.ok("abort", json!({ "tx_id": manual }));

    let response = repo.ok(
        "sgp",
        json!({
            "steps": [{ "op": "cleanup_cancel", "id": "replace-api", "reason": "scope changed" }]
        }),
    );
    let result = &response["steps"][0]["result"];
    assert_eq!(result["cancelled"], json!(["replace-api"]));
    let commit = repo
        .store
        .get_commit(result["commit_id"].as_str().unwrap())
        .unwrap();
    assert_eq!(
        commit.message.as_deref(),
        Some("cancel-cleanup(replace-api): scope changed")
    );
    assert_eq!(repo.ok("cleanup_status", json!({}))["total_remaining"], 0);
    assert!(repo.config().contains("[repo]\nexclude = [\"cache/**\"]"));
}

#[test]
fn parser_rejects_unusable_gates_and_accepts_permanent_rule_alias() {
    for text in [
        "[[cleanup]]\nid = \"\"\nforbid = \"legacy\"\n",
        "[[cleanup]]\nid = \"api\"\nforbid = []\n",
        "[[cleanup]]\nid = \"api\"\nforbid = \"legacy\"\npaths = [\"../outside\"]\n",
        "[[cleanup]]\nid = \"api\"\nforbid = \"legacy\"\n[[cleanup]]\nid = \"api\"\nforbid = \"old\"\n",
        "[[policy.forbid_terms]]\nid = \"api\"\nterms = [\"\"]\n",
        "[policy]\ncleanups = []\n",
    ] {
        assert!(repo_config::RepoConfig::parse(text).is_err(), "{text}");
    }
    let config = repo_config::RepoConfig::parse(
        "[[policy.forbid_term]]\nid = \"api\"\nterms = [\"legacy\"]\n",
    )
    .unwrap();
    assert_eq!(config.policy.forbid_terms[0].id, "api");
}

#[test]
fn merge_preserves_active_target_cleanup_until_candidate_is_clean() {
    let mut repo = Fixture::new(CLEANUP);
    let target = repo.store.get_ref("main").unwrap();
    repo.store.cas_ref("peer", None, target.clone()).unwrap();
    let admin = CallerPolicyScope::unrestricted_admin();
    let delegate = CallerPolicyScope {
        allow_protected: true,
        ..CallerPolicyScope::default()
    };

    repo.server.set_caller_policy_scope(admin.clone());
    repo.ok(
        "cleanup_cancel",
        json!({ "ref": "peer", "id": "replace-api", "reason": "peer scope changed" }),
    );
    for (caller, expected) in [
        (delegate, "policy_config_protected"),
        (admin, "cleanup_tampering"),
    ] {
        repo.server.set_caller_policy_scope(caller);
        let reply = repo.call("merge_branches", json!({ "commits": ["peer"] }));
        assert!(!reply.ok, "{}", reply.result);
        assert_eq!(reply.result["policy_violation"]["code"], expected);
        assert_eq!(repo.store.get_ref("main").unwrap(), target);
    }

    let tx = repo.ok("begin_tx", json!({ "ref": "peer" }))["tx_id"]
        .as_u64()
        .unwrap();
    let reply = repo.write(tx, "docs/reference.txt", "modern API\n");
    assert!(reply.ok, "{}", reply.result);
    repo.ok("commit", json!({ "tx_id": tx }));
    let merged = repo.ok("merge_branches", json!({ "commits": ["peer"] }));
    assert_eq!(repo.store.get_ref("main").unwrap(), merged["commit_id"]);
    assert_eq!(repo.ok("cleanup_status", json!({}))["total_remaining"], 0);
    assert!(!repo.config().contains("[[cleanup]]"));
}

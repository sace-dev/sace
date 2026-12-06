#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration test suite"
)]

use sace_adapter_md::MarkdownAdapter;
use sace_engine::{LanguageAdapter, MemoryStore, ObjectStore};
use sace_model::{CallerPolicyScope, Commit};
use sace_sgp::{SgpServer, ToolRequest};
use serde_json::json;
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        loop {
            let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "sace-sgp-local-pr-{tag}-{}-{id}",
                std::process::id()
            ));
            if fs::create_dir(&path).is_ok() {
                return Self(path);
            }
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture_store() -> (MemoryStore, MarkdownAdapter, String, String) {
    let adapter = MarkdownAdapter::new();
    let base = adapter
        .parse_in_memory("README.md", "# Project\n\nInitial text.\n")
        .expect("parse base");
    let (mut store, c0) = MemoryStore::init_with_root(base, "main");

    let mut s1 = store
        .get_snapshot(&store.get_commit(&c0).expect("get c0").snapshot_id)
        .expect("get base snap");
    let alpha = adapter
        .parse_in_memory("alpha.md", "# Alpha\n\nFrom agent A.\n")
        .expect("parse alpha");
    s1.containers.extend(alpha.containers);
    s1.symbols.extend(alpha.symbols);
    s1.compute_id();
    let snap1 = store.put_snapshot(s1.clone()).expect("put s1");
    let c1 = store
        .put_commit(Commit {
            commit_id: "commit_alpha".into(),
            parents: vec![c0.clone()],
            snapshot_id: snap1,
            agent_id: "agent-a".into(),
            seq: 2,
            written_symbols: BTreeSet::new(),
            message: Some("add alpha".into()),
            timestamp_ms: Some(2),
        })
        .expect("put c1");
    store
        .cas_ref("main", Some(&c0), c1.clone())
        .expect("cas c1");

    let mut s2 = s1;
    let beta = adapter
        .parse_in_memory("beta.md", "# Beta\n\nFrom agent B.\n")
        .expect("parse beta");
    s2.containers.extend(beta.containers);
    s2.symbols.extend(beta.symbols);
    s2.compute_id();
    let snap2 = store.put_snapshot(s2).expect("put s2");
    let c2 = store
        .put_commit(Commit {
            commit_id: "commit_beta".into(),
            parents: vec![c1.clone()],
            snapshot_id: snap2,
            agent_id: "agent-b".into(),
            seq: 3,
            written_symbols: BTreeSet::new(),
            message: Some("add beta".into()),
            timestamp_ms: Some(3),
        })
        .expect("put c2");
    store
        .cas_ref("main", Some(&c1), c2.clone())
        .expect("cas c2");

    (store, adapter, c1, c2)
}

#[test]
fn export_pr_local_dir_enforces_admin_and_works_without_repo_root() {
    // @sace-calls fixture_store
    let (mut store, adapter, _c1, c2) = fixture_store();
    let tmp = TempDir::new("admin");
    let out_dir = tmp.0.join("out");

    // Non-admin caller must be refused when export_dir is set.
    let mut non_admin = SgpServer::new(2, 10);
    non_admin.set_caller_policy_scope(CallerPolicyScope {
        is_admin: false,
        ..CallerPolicyScope::default()
    });
    let denied = non_admin.handle(
        &mut store,
        &adapter,
        &ToolRequest {
            session_id: "s1".into(),
            tool: "export_pr".into(),
            params: json!({ "export_dir": out_dir.to_string_lossy() }),
        },
    );
    assert!(!denied.ok, "{}", denied.result);
    assert!(
        denied.result.to_string().contains("Admin"),
        "{}",
        denied.result
    );
    assert!(!out_dir.exists());

    // Admin caller with NO repo_root succeeds offline via export_pr with commits filter.
    let mut admin = SgpServer::new(2, 10);
    let ok = admin.handle(
        &mut store,
        &adapter,
        &ToolRequest {
            session_id: "s2".into(),
            tool: "export_pr".into(),
            params: json!({
                "export_dir": out_dir.to_string_lossy(),
                "commits": [c2],
                "title": "Beta only"
            }),
        },
    );
    assert!(ok.ok, "{}", ok.result);
    assert!(out_dir.join("README.md").is_file());
    assert!(out_dir.join("beta.md").is_file());
    assert!(!out_dir.join("alpha.md").exists());
    assert!(out_dir.join("sace-pr.json").is_file());

    // affected_tests_file without repo_root is rejected cleanly.
    let no_root = admin.handle(
        &mut store,
        &adapter,
        &ToolRequest {
            session_id: "s2".into(),
            tool: "export_pr".into(),
            params: json!({
                "export_dir": out_dir.to_string_lossy(),
                "affected_tests_file": ".sace/affected-tests.json"
            }),
        },
    );
    assert!(!no_root.ok, "{}", no_root.result);
}

#[test]
fn sgp_pipeline_pr_op_forwards_export_dir_and_agent() {
    let (mut store, adapter, _c1, _c2) = fixture_store();
    let tmp = TempDir::new("pipeline");
    let out_dir = tmp.0.join("agent-a-out");
    let mut server = SgpServer::new(2, 10);

    let reply = server.handle(
        &mut store,
        &adapter,
        &ToolRequest {
            session_id: "pipe".into(),
            tool: "sgp".into(),
            params: json!({
                "steps": [{
                    "op": "pr",
                    "export_dir": out_dir.to_string_lossy(),
                    "agent": "agent-a",
                    "title": "Agent A slice"
                }]
            }),
        },
    );
    assert!(reply.ok, "{}", reply.result);
    assert!(out_dir.join("README.md").is_file());
    assert!(out_dir.join("alpha.md").is_file());
    assert!(!out_dir.join("beta.md").exists());
    assert!(out_dir.join("sace-pr.json").is_file());
}

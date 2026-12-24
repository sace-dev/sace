//! A refused `commit` names every problem of the transaction at once, and the orphan rule judges
//! the finished transaction: a helper may be staged before its caller.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test helpers abort on setup failure by design"
)]

use sace_engine::{
    CompatClass, LanguageAdapter, MemoryStore, ObjectStore, SoundnessMode, SymbolAnalysis,
};
use sace_model::{
    Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind, ProjectedContainer,
    Snapshot, SymbolId, SymbolVersion,
};
use sace_sgp::{SgpServer, ToolRequest};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const POLICY: &str = r#"
[policy]
enforcement = "error"
deny_delete_symbol_kinds = ["test"]
duplicate_helpers = false
orphan_symbols = true
max_container_lines = 20
max_symbol_lines = 10
min_spillover_lines = 8
"#;

/// `call:<symbol_id>` in a body is a call; a body containing `BAD` fails validation.
struct WordAdapter;

impl LanguageAdapter for WordAdapter {
    fn language(&self) -> &'static str {
        "generic"
    }

    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }

    fn compute_derived_writes(
        &self,
        _snapshot: &Snapshot,
        _writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }

    fn classify_compat(&self, _old: &Contract, _new: &Contract) -> CompatClass {
        CompatClass::Compatible
    }

    fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }

    fn validate_scoped(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let diagnostics: Vec<Diagnostic> = to_check
            .iter()
            .filter(|id| {
                snapshot
                    .symbols
                    .get(*id)
                    .is_some_and(|symbol| symbol.alive && symbol.body.contains("BAD"))
            })
            .map(|id| Diagnostic {
                symbol_id: id.clone(),
                line: 1,
                message: "BAD is not a word".into(),
                suggestion: None,
            })
            .collect();
        if diagnostics.is_empty() {
            Ok(())
        } else {
            Err(diagnostics)
        }
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let container = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("missing container {container_id}"))?;
        let text = container
            .members
            .iter()
            .filter_map(|id| snapshot.symbols.get(id).filter(|symbol| symbol.alive))
            .flat_map(|symbol| [symbol.body.as_str(), "\n"])
            .collect::<String>();
        Ok(ProjectedContainer {
            files: BTreeMap::from([(container.path_meta.clone(), text)]),
            maps: BTreeMap::new(),
        })
    }

    fn analyze_symbol_with_doc(
        &self,
        _snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        Ok(SymbolAnalysis {
            refs: symbol
                .body
                .split_whitespace()
                .filter_map(|word| word.strip_prefix("call:"))
                .map(|to| DependencyEdge {
                    to: to.into(),
                    kind: EdgeKind::Calls,
                })
                .collect(),
            contract: Contract::new("generic", &symbol.display_name),
            doc: None,
        })
    }
}

fn symbol(id: &str, container_id: &str, language: &str, body: &str) -> SymbolVersion {
    let mut symbol = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: language.into(),
        kind: "fn".into(),
        display_name: id.trim_start_matches("sym_").into(),
        namespace: "value".into(),
        container_id: container_id.into(),
        parent_id: None,
        visibility: "private".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new(language, id),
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
    symbol.rehash();
    symbol
}

fn container(id: &str, language: &str, path: &str, member: &str) -> Container {
    let mut container = Container::new(id, language, "module", path, false);
    container.members = vec![member.to_owned()];
    container.rehash();
    container
}

fn lines(count: usize) -> String {
    vec!["word"; count].join("\n")
}

/// `main`: the policy, `src/app.gen` (`main`) and an 18-line `src/big.gen` (cap 20).
fn server() -> (MemoryStore, SgpServer) {
    let snapshot = Snapshot::from_maps(
        [
            symbol("sym_policy", "ctr_policy", "text", POLICY),
            symbol("sym_main", "ctr_app", "generic", "start"),
            symbol("sym_big", "ctr_big", "generic", &lines(18)),
        ]
        .into_iter()
        .map(|symbol| (symbol.symbol_id.clone(), symbol))
        .collect(),
        [
            container("ctr_policy", "text", "sace.toml", "sym_policy"),
            container("ctr_app", "generic", "src/app.gen", "sym_main"),
            container("ctr_big", "generic", "src/big.gen", "sym_big"),
        ]
        .into_iter()
        .map(|container| (container.container_id.clone(), container))
        .collect(),
    );
    let (store, _root) = MemoryStore::init_with_root(snapshot, "main");
    (store, SgpServer::new(1, 32))
}

fn call(
    server: &mut SgpServer,
    store: &mut dyn ObjectStore,
    tool: &str,
    params: Value,
) -> (bool, Value) {
    let reply = server.handle(
        store,
        &WordAdapter,
        &ToolRequest {
            session_id: "agent-every-problem".into(),
            tool: tool.into(),
            params,
        },
    );
    (reply.ok, reply.result)
}

fn helper(tx: &Value, id: &str, path: &str, body: &str) -> Value {
    json!({
        "tx_id": tx, "path": path, "symbol_id": id, "display_name": id.trim_start_matches("sym_"),
        "kind": "fn", "namespace": "value", "visibility": "private", "body": body,
    })
}

#[test]
fn a_helper_staged_before_its_caller_is_judged_at_commit() {
    let (mut store, mut server) = server();
    let (_, begun) = call(&mut server, &mut store, "begin_tx", json!({}));
    let tx = &begun["tx_id"];

    let (ok, staged) = call(
        &mut server,
        &mut store,
        "create_symbol",
        helper(tx, "sym_helper", "src/app.gen", "assist"),
    );
    assert!(ok, "a helper may be staged before its caller: {staged}");

    let (ok, refused) = call(&mut server, &mut store, "commit", json!({ "tx_id": tx }));
    assert!(!ok, "the orphan rule still holds at commit: {refused}");
    assert_eq!(refused["policy_violation"]["code"], "orphan_symbol");

    let (ok, staged) = call(
        &mut server,
        &mut store,
        "write_symbol",
        json!({ "tx_id": tx, "symbol_id": "sym_main", "body": "start call:sym_helper" }),
    );
    assert!(ok, "{staged}");
    let (ok, landed) = call(&mut server, &mut store, "commit", json!({ "tx_id": tx }));
    assert!(ok, "the caller landed with its helper: {landed}");
}

#[test]
fn a_staging_refusal_names_every_policy_violation() {
    let (mut store, mut server) = server();
    let (_, begun) = call(&mut server, &mut store, "begin_tx", json!({}));
    let (ok, refused) = call(
        &mut server,
        &mut store,
        "write_symbol",
        json!({ "tx_id": begun["tx_id"], "symbol_id": "sym_big", "body": lines(30) }),
    );
    assert!(!ok);
    let reason = refused["error"].as_str().unwrap_or_default();
    for rule in ["max_container_lines", "max_symbol_lines"] {
        assert!(reason.contains(rule), "`{rule}` in {refused}");
    }
}

#[test]
fn a_refused_commit_and_its_dry_run_list_every_problem() {
    let (mut store, mut server) = server();
    let (_, begun) = call(&mut server, &mut store, "begin_tx", json!({}));
    let tx = &begun["tx_id"];
    let (ok, made) = call(
        &mut server,
        &mut store,
        "create_container",
        json!({ "tx_id": tx, "path": "src/tiny.gen", "language": "generic", "kind": "module" }),
    );
    assert!(ok, "{made}");
    for (id, path, body) in [
        ("sym_bad", "src/app.gen", "BAD"),
        ("sym_alone", "src/tiny.gen", "alone"),
    ] {
        let (ok, staged) = call(
            &mut server,
            &mut store,
            "create_symbol",
            helper(tx, id, path, body),
        );
        assert!(ok, "{staged}");
    }

    let expected = [
        "[validation] sym_bad:1: BAD is not a word",
        "[orphan_symbol] src/app.gen",
        "[orphan_symbol] src/tiny.gen",
        "[min_spillover_lines] src/tiny.gen",
    ];
    let assert_all = |problems: &Value| {
        let listed: Vec<&str> = problems
            .as_array()
            .expect("a problem list")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        for wanted in expected {
            assert_eq!(
                listed
                    .iter()
                    .filter(|line| line.starts_with(wanted))
                    .count(),
                1,
                "`{wanted}` once in {listed:#?}"
            );
        }
    };

    let (ok, preview) = call(
        &mut server,
        &mut store,
        "preview_tx",
        json!({ "tx_id": tx }),
    );
    assert!(ok, "{preview}");
    assert_eq!(preview["would_commit"], false);
    assert_all(&preview["problems"]);

    let (ok, refused) = call(
        &mut server,
        &mut store,
        "sgp",
        json!({
            "tx": { "tx_id": tx, "auto_abort_on_error": false },
            "steps": [{ "op": "commit", "message": "refused" }],
        }),
    );
    assert!(!ok, "{refused}");
    assert_eq!(refused["tx_alive"], true);
    assert_all(&refused["error"]["detail"]["problems"]);
}

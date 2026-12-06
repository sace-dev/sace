//! Issue #57: `merge_branches` / `preview_merge` accept a `resolutions` map
//! (`symbol_id -> resolved body`) that resolves `SymbolConflict`s atomically through the real
//! in-process `SgpServer`: the resolved merge lands one N-parent commit that keeps both
//! branches' non-conflicting edits, while an invalid resolved body, an extraneous key for a
//! non-conflicting symbol, or a malformed `resolutions` value fails closed with `main` untouched.

use sace_engine::{MemoryStore, ObjectStore};
use sace_model::{Container, Snapshot};
use sace_sgp::{SgpServer, ToolRequest};
use sace_sim::{MockAdapter, MockBody, make_symbol};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// In-process `SgpServer` over a `MemoryStore` + sound `MockAdapter`.
struct Harness {
    server: SgpServer,
    store: MemoryStore,
    adapter: MockAdapter,
}

impl Harness {
    fn new() -> Self {
        Self {
            server: SgpServer::new(3, 64),
            store: MemoryStore::init_with_root(root(), "main").0,
            adapter: MockAdapter::sound(),
        }
    }

    fn call(&mut self, tool: &str, params: Value) -> (bool, Value) {
        let resp = self.server.handle(
            &mut self.store,
            &self.adapter,
            &ToolRequest {
                session_id: "merger".to_string(),
                tool: tool.to_string(),
                params,
            },
        );
        (resp.ok, resp.result)
    }

    fn ok(&mut self, tool: &str, params: Value) -> Value {
        let (ok, r) = self.call(tool, params);
        assert!(ok, "`{tool}` failed: {r:#}");
        r
    }

    fn main_head(&self) -> String {
        self.store.get_ref("main").unwrap()
    }

    fn snapshot_at(&self, commit_id: &str) -> Snapshot {
        let commit = self.store.get_commit(commit_id).unwrap();
        self.store.get_snapshot(&commit.snapshot_id).unwrap()
    }

    /// Fork `branch` from `main`, write every `(symbol_id, body)` on it in ONE tx, commit, and
    /// return the branch commit id.
    fn fork_and_edit(&mut self, branch: &str, edits: &[(&str, String)]) -> String {
        self.ok("create_branch", json!({ "name": branch }));
        let tx = self.ok("begin_tx", json!({ "ref": branch }))["tx_id"]
            .as_u64()
            .unwrap();
        for (sid, body) in edits {
            self.ok(
                "write_symbol",
                json!({ "tx_id": tx, "symbol_id": sid, "body": body, "contract_surface": "1.0" }),
            );
        }
        let c = self.ok("commit", json!({ "tx_id": tx, "message": branch }));
        c["commit_id"].as_str().unwrap().to_string()
    }

    /// A merge request that must fail closed: either a tool error, or a successful response
    /// that reports no merge (`merged: false` / `ok: false`). Returns the rendered response.
    fn refused(&mut self, tool: &str, params: Value) -> String {
        let (ok, r) = self.call(tool, params);
        if ok {
            assert!(
                r["merged"] == json!(false) || r["ok"] == json!(false),
                "`{tool}` must fail closed: {r:#}"
            );
        }
        r.to_string()
    }
}

/// One mock container `pkg/m0.mock` with three independent symbols `s0`, `s1`, `s2`.
fn root() -> Snapshot {
    let mut syms = BTreeMap::new();
    let mut members = Vec::new();
    for j in 0..3_u64 {
        let sid = format!("s{j}");
        let sv = make_symbol(
            &sid,
            &format!("fn{j}"),
            "value",
            "c0",
            "1.0",
            &MockBody::default(),
            j,
            None,
        );
        members.push(sid.clone());
        syms.insert(sid, sv);
    }
    let mut ctr = Container::new("c0", "mock", "module", "pkg/m0.mock", false);
    ctr.members = members;
    ctr.rehash();
    Snapshot::from_maps(syms, BTreeMap::from([("c0".to_string(), ctr)]))
}

/// A valid mock body distinguished only by its local names.
fn body_with_locals(locals: &[&str]) -> String {
    MockBody {
        locals: locals.iter().map(ToString::to_string).collect(),
        ..MockBody::default()
    }
    .encode()
}

/// A semantically broken mock body: it calls a symbol that does not exist.
fn broken_body() -> String {
    MockBody {
        expected_contracts: BTreeMap::from([("ghost_symbol".to_string(), "1.0".to_string())]),
        ..MockBody::default()
    }
    .encode()
}

/// Branch `fix/a` edits `s0` + `s1`, branch `fix/b` edits `s0` + `s2`: `s0` is the one
/// `SymbolConflict`. Returns `(harness, main0, tip_a, tip_b)`.
fn conflicting_branches() -> (Harness, String, String, String) {
    let mut srv = Harness::new();
    let main0 = srv.main_head();
    let tip_a = srv.fork_and_edit(
        "fix/a",
        &[
            ("s0", body_with_locals(&["from_a"])),
            ("s1", body_with_locals(&["only_a"])),
        ],
    );
    let tip_b = srv.fork_and_edit(
        "fix/b",
        &[
            ("s0", body_with_locals(&["from_b"])),
            ("s2", body_with_locals(&["only_b"])),
        ],
    );
    assert_eq!(srv.main_head(), main0, "branch commits must not move main");
    (srv, main0, tip_a, tip_b)
}

#[test]
fn resolutions_turn_a_symbol_conflict_into_one_clean_n_parent_merge() {
    let (mut srv, main0, tip_a, tip_b) = conflicting_branches();
    let resolved = body_with_locals(&["from_a", "from_b"]);

    // Without resolutions: the shared edit of `s0` is reported, nothing moves.
    let preview = srv.ok("preview_merge", json!({ "commits": [&tip_a, &tip_b] }));
    assert_eq!(preview["ok"], json!(false), "{preview:#}");
    let rendered = preview["conflicts"].to_string();
    assert!(
        rendered.contains("SymbolConflict") && rendered.contains("\"s0\""),
        "{preview:#}"
    );
    assert!(
        !rendered.contains("\"s1\"") && !rendered.contains("\"s2\""),
        "{preview:#}"
    );
    let merged = srv.ok(
        "merge_branches",
        json!({ "commits": [&tip_a, &tip_b], "target_ref": "main" }),
    );
    assert_eq!(merged["merged"], json!(false), "{merged:#}");
    assert_eq!(srv.main_head(), main0);

    // With resolutions: the dry run succeeds and still mutates nothing.
    let resolutions = json!({ "s0": &resolved });
    let preview = srv.ok(
        "preview_merge",
        json!({ "commits": [&tip_a, &tip_b], "resolutions": &resolutions }),
    );
    assert_eq!(preview["ok"], json!(true), "{preview:#}");
    assert_eq!(preview["symbol_count"], json!(3), "{preview:#}");
    assert_eq!(srv.main_head(), main0, "preview_merge must not move main");

    // merge_branches lands ONE N-parent merge commit atomically.
    let merged = srv.ok(
        "merge_branches",
        json!({ "commits": [&tip_a, &tip_b], "target_ref": "main", "resolutions": &resolutions }),
    );
    assert_ne!(merged["merged"], json!(false), "{merged:#}");
    let head = srv.main_head();
    assert_ne!(head, main0);
    assert_eq!(merged["commit_id"], json!(&head), "{merged:#}");
    let parents = srv.store.get_commit(&head).unwrap().parents;
    assert!(
        parents.len() >= 2 && parents.contains(&tip_a) && parents.contains(&tip_b),
        "merge commit must have both branch tips as parents: {parents:?}"
    );

    let snap = srv.snapshot_at(&head);
    assert_eq!(snap.symbols["s0"].body, resolved, "resolved body lands");
    assert_eq!(
        snap.symbols["s1"].body,
        body_with_locals(&["only_a"]),
        "branch A's non-conflicting edit survives"
    );
    assert_eq!(
        snap.symbols["s2"].body,
        body_with_locals(&["only_b"]),
        "branch B's non-conflicting edit survives"
    );
    assert!(snap.symbols.values().all(|sv| sv.alive));
    MockAdapter::sound().assert_global_valid(&snap).unwrap();
}

#[test]
fn invalid_resolved_body_fails_closed_with_semantic_conflict() {
    let (mut srv, main0, tip_a, tip_b) = conflicting_branches();
    let resolutions = json!({ "s0": broken_body() });

    let preview = srv.refused(
        "preview_merge",
        json!({ "commits": [&tip_a, &tip_b], "resolutions": &resolutions }),
    );
    assert!(preview.contains("SemanticConflict"), "{preview}");
    assert!(
        preview.contains("ghost_symbol"),
        "diagnostic names the broken call: {preview}"
    );

    let merged = srv.refused(
        "merge_branches",
        json!({ "commits": [&tip_a, &tip_b], "target_ref": "main", "resolutions": &resolutions }),
    );
    assert!(merged.contains("SemanticConflict"), "{merged}");
    assert_eq!(
        srv.main_head(),
        main0,
        "a rejected resolution must leave main untouched"
    );
    assert_eq!(
        srv.snapshot_at(&main0).symbols["s0"].body,
        MockBody::default().encode()
    );
}

#[test]
fn extraneous_or_malformed_resolutions_fail_closed() {
    let (mut srv, main0, tip_a, tip_b) = conflicting_branches();
    let good = body_with_locals(&["from_a", "from_b"]);

    // `s1` only changed on branch A: resolving it is an unused key, never silently ignored.
    let extraneous = json!({ "s0": &good, "s1": body_with_locals(&["sneaky"]) });
    let preview = srv.refused(
        "preview_merge",
        json!({ "commits": [&tip_a, &tip_b], "resolutions": &extraneous }),
    );
    assert!(preview.contains("s1"), "the unused key is named: {preview}");
    let merged = srv.refused(
        "merge_branches",
        json!({ "commits": [&tip_a, &tip_b], "target_ref": "main", "resolutions": &extraneous }),
    );
    assert!(merged.contains("s1"), "the unused key is named: {merged}");
    assert_eq!(
        srv.main_head(),
        main0,
        "extraneous key must leave main untouched"
    );

    // A key for a symbol that exists nowhere is equally unused.
    let unknown = json!({ "s0": &good, "nope": &good });
    let merged = srv.refused(
        "merge_branches",
        json!({ "commits": [&tip_a, &tip_b], "target_ref": "main", "resolutions": &unknown }),
    );
    assert!(
        merged.contains("nope"),
        "the unknown key is named: {merged}"
    );
    assert_eq!(srv.main_head(), main0);

    // Malformed parameter shapes are clear tool errors on both tools.
    for tool in ["preview_merge", "merge_branches"] {
        for (bad, needle) in [
            (json!({ "s0": 7 }), "`resolutions.s0` must be a string"),
            (json!({ "s0": null }), "`resolutions.s0` must be a string"),
            (json!(["s0"]), "`resolutions` must be an object"),
            (json!("s0"), "`resolutions` must be an object"),
            (json!({ "": &good }), "non-empty symbol ids"),
        ] {
            let (ok, resp) = srv.call(
                tool,
                json!({ "commits": [&tip_a, &tip_b], "target_ref": "main", "resolutions": bad }),
            );
            assert!(!ok, "{tool} accepted malformed resolutions: {resp:#}");
            let err = resp["error"].as_str().unwrap_or_default();
            assert!(
                err.contains(needle),
                "{tool}: expected `{needle}` in `{err}`"
            );
        }
    }
    assert_eq!(srv.main_head(), main0);

    // An empty map behaves exactly like no resolutions: the conflict is still reported.
    let preview = srv.ok(
        "preview_merge",
        json!({ "commits": [&tip_a, &tip_b], "resolutions": {} }),
    );
    assert_eq!(preview["ok"], json!(false), "{preview:#}");
}

#[test]
fn branch_merge_tolerates_inherited_dangling_refs_but_rejects_new_ones() {
    let mut initial = root();
    initial
        .symbols
        .get_mut("s0")
        .unwrap()
        .refs
        .insert(sace_model::DependencyEdge {
            to: "missing_from_import".into(),
            kind: sace_model::EdgeKind::Calls,
        });
    initial.compute_id();
    let mut srv = Harness::new();
    srv.store = MemoryStore::init_with_root(initial, "main").0;
    let left = srv.fork_and_edit("left", &[("s1", body_with_locals(&["left"]))]);
    let right = srv.fork_and_edit("right", &[("s2", body_with_locals(&["right"]))]);
    let merged = srv.ok("merge_branches", json!({ "commits": [left, right] }));
    let base = srv.main_head();
    assert_eq!(merged["commit_id"], json!(&base), "{merged:#}");
    assert!(
        srv.snapshot_at(&base).symbols["s0"]
            .resolved_deps()
            .contains("missing_from_import")
    );

    let mut srv = Harness::new();
    let base = srv.main_head();
    let added_call = MockBody {
        expected_contracts: BTreeMap::from([("s1".into(), "1.0".into())]),
        ..MockBody::default()
    };
    srv.ok("create_branch", json!({ "name": "caller" }));
    let mut engine = sace_engine::CommitEngine::new(2);
    let tx = engine.begin_tx(&mut srv.store, "caller", "caller").unwrap();
    engine
        .stage_write(
            &srv.store,
            &srv.adapter,
            tx,
            make_symbol("s2", "fn2", "value", "c0", "1.0", &added_call, 2, None),
            std::collections::BTreeSet::new(),
        )
        .unwrap();
    engine.commit(&mut srv.store, &srv.adapter, tx).unwrap();
    let caller = srv.store.get_ref("caller").unwrap();
    assert!(
        srv.snapshot_at(&caller).symbols["s2"]
            .resolved_deps()
            .contains("s1")
    );
    srv.ok("create_branch", json!({ "name": "delete-target" }));
    let tx = srv.ok("begin_tx", json!({ "ref": "delete-target" }))["tx_id"]
        .as_u64()
        .unwrap();
    srv.ok("delete_symbol", json!({ "tx_id": tx, "symbol_id": "s1" }));
    let deletion = srv.ok("commit", json!({ "tx_id": tx }));
    let rejected = srv.refused(
        "merge_branches",
        json!({ "commits": [json!(caller), deletion["commit_id"]] }),
    );
    assert!(
        rejected.contains("cross-branch dangling ref to `s1`"),
        "{rejected}"
    );
    assert_eq!(srv.main_head(), base);
}

#[test]
fn descendant_merges_into_main_with_foreign_restored_provenance() {
    let mut srv = Harness::new();
    let root = srv.main_head();
    let exported = srv.fork_and_edit("exported", &[("s0", body_with_locals(&["exported"]))]);
    let mut snapshot = srv.snapshot_at(&exported);
    assert_eq!(snapshot.symbols["s0"].last_commit, exported);
    let independent = srv.fork_and_edit("upstream", &[("s1", body_with_locals(&["upstream"]))]);
    snapshot.symbols.insert(
        "s1".into(),
        srv.snapshot_at(&independent).symbols["s1"].clone(),
    );
    snapshot.compute_id();

    let imported = sace_model::Commit::new(
        vec![root.clone()],
        srv.store.put_snapshot(snapshot).unwrap(),
        "git-sync",
        2,
        ["s0".into(), "s1".into()].into_iter().collect(),
    );
    let imported = srv.store.put_commit(imported).unwrap();
    assert!(!srv.store.ancestors(&imported).unwrap().contains(&exported));
    srv.store
        .cas_ref("main", Some(&root), imported.clone())
        .unwrap();

    let edited = body_with_locals(&["updated"]);
    let tip = srv.fork_and_edit("descendant", &[("s0", edited.clone())]);
    let merged = srv.ok("merge_branches", json!({ "commits": [&tip] }));
    let head = srv.main_head();
    assert_eq!(merged["commit_id"], json!(&head), "{merged:#}");
    let parents = srv.store.get_commit(&head).unwrap().parents;
    assert!(
        parents.contains(&imported) && parents.contains(&tip),
        "{parents:?}"
    );
    assert_eq!(srv.snapshot_at(&head).symbols["s0"].body, edited);
}

/// Issue #280: a delete-vs-modify conflict is resolved over SGP with `{"delete": true}` (no
/// forced resurrection), `{"body": ...}` is the object form of a body resolution, and malformed
/// object shapes fail closed with `main` untouched.
#[test]
fn merge_branches_accepts_deletion_resolutions() {
    let mut srv = Harness::new();
    let main0 = srv.main_head();
    let tip_a = srv.fork_and_edit("fix/a", &[("s0", body_with_locals(&["from_a"]))]);
    srv.ok("create_branch", json!({ "name": "fix/b" }));
    let tx = srv.ok("begin_tx", json!({ "ref": "fix/b" }))["tx_id"]
        .as_u64()
        .unwrap();
    srv.ok("delete_symbol", json!({ "tx_id": tx, "symbol_id": "s0" }));
    let tip_b = srv.ok("commit", json!({ "tx_id": tx, "message": "fix/b" }))["commit_id"]
        .as_str()
        .unwrap()
        .to_string();

    let preview = srv.ok("preview_merge", json!({ "commits": [&tip_a, &tip_b] }));
    assert_eq!(preview["ok"], json!(false), "{preview:#}");
    assert!(
        preview["conflicts"].to_string().contains("\"s0\""),
        "{preview:#}"
    );

    for (bad, needle) in [
        (
            json!({ "s0": { "delete": false } }),
            "`resolutions.s0` must be a string",
        ),
        (
            json!({ "s0": { "delete": true, "body": "x" } }),
            "{\"delete\": true}",
        ),
        (json!({ "s0": {} }), "`resolutions.s0`"),
        (json!({ "s0": { "nuke": true } }), "`resolutions.s0`"),
        (
            json!({ "s0": { "external_imports": "use x;" } }),
            "container resolution",
        ),
    ] {
        let (ok, resp) = srv.call(
            "merge_branches",
            json!({ "commits": [&tip_a, &tip_b], "target_ref": "main", "resolutions": bad }),
        );
        assert!(!ok, "accepted malformed resolution: {resp:#}");
        let err = resp["error"].as_str().unwrap_or_default();
        assert!(err.contains(needle), "expected `{needle}` in `{err}`");
    }
    // A container resolution for a SYMBOL conflict is never applied.
    let wrong_kind = srv.refused(
        "merge_branches",
        json!({ "commits": [&tip_a, &tip_b], "target_ref": "main",
                "resolutions": { "s0": { "external_imports": ["use x;"] } } }),
    );
    assert!(wrong_kind.contains("s0"), "{wrong_kind}");
    assert_eq!(srv.main_head(), main0);

    let body_form = srv.ok(
        "preview_merge",
        json!({ "commits": [&tip_a, &tip_b],
                "resolutions": { "s0": { "body": body_with_locals(&["from_a"]) } } }),
    );
    assert_eq!(body_form["ok"], json!(true), "{body_form:#}");

    let merged = srv.ok(
        "merge_branches",
        json!({ "commits": [&tip_a, &tip_b], "target_ref": "main",
                "resolutions": { "s0": { "delete": true } } }),
    );
    assert_ne!(merged["merged"], json!(false), "{merged:#}");
    let head = srv.main_head();
    assert_ne!(head, main0);
    let snap = srv.snapshot_at(&head);
    assert!(!snap.symbols["s0"].alive, "resolved by deletion");
    assert!(!snap.containers["c0"].members.contains(&"s0".to_string()));
    assert!(snap.symbols["s1"].alive && snap.symbols["s2"].alive);
}

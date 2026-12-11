//! `move_containers` for plain-text files (the text adapter's verbatim planner) and `raw: true`
//! moves in any language: a Rust file holding a `#[test]` crosses crate roots verbatim, keeps
//! every symbol id and byte, and commits under a policy that denies deleting tests.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test helpers abort on setup failure by design"
)]

use sace_adapter_rs::RustAdapter;
use sace_adapter_text::TextAdapter;
use sace_engine::{
    LanguageAdapter, MemoryStore, ObjectStore, RouterAdapter, ValidationHints,
    delegate_language_adapter,
};
use sace_model::{CallerPolicyScope, Commit, Diagnostic, Snapshot, SymbolId, SymbolVersion};
use sace_sgp::{SgpServer, ToolRequest};
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// The Rust adapter files a `#[test]` fn under kind `function`, so the policy protects that kind:
/// a move that dropped and re-created the test would be refused.
const MOVE_POLICY: &str =
    "[policy]\ndeny_delete_symbol_kinds = [\"test\", \"function\"]\ndeny_test_weakening = true\n";

const RUNTIME_C: &str =
    "#include <stdint.h>\n\nint64_t sal_dec(int64_t v) {\n    return v - 1;\n}\n";

const CODEGEN_C_RS: &str = "pub fn emit_c() -> &'static str {\n    \"int main(void) { return 0; }\"\n}\n\n#[test]\nfn emit_c_has_main() {\n    assert!(emit_c().contains(\"main\"));\n}\n";

/// [`RustAdapter`] without its `cargo check` (the fixture has no workspace on disk): the move,
/// its symbol ids and the repository policy are under test, not compilation.
struct UncheckedRust(RustAdapter);

delegate_language_adapter! {
    impl LanguageAdapter for UncheckedRust => |this| this.0;
    fn validate_scoped(
        &self,
        _overlay_snapshot: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
    fn validate_scoped_with_hints(
        &self,
        _overlay_snapshot: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
        _hints: ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
}

fn move_router() -> RouterAdapter {
    let mut router = RouterAdapter::new();
    router.register("rust", Box::new(UncheckedRust(RustAdapter::default())));
    router.register_fallback(
        sace_adapter_text::LANGUAGE,
        Box::new(TextAdapter::with_patterns(["*.c", "sace.toml"]).unwrap()),
    );
    router
}

fn seed_move_store(adapter: &dyn LanguageAdapter) -> MemoryStore {
    let files = [
        ("sace.toml", MOVE_POLICY),
        ("emit/rt/c_dec_ops.c", RUNTIME_C),
        (
            "crates/sal-codegen/src/lib.rs",
            "pub fn keep() -> i32 {\n    1\n}\n",
        ),
        ("crates/sal-codegen/src/emit/c.rs", CODEGEN_C_RS),
        (
            "crates/sal-emit/src/lib.rs",
            "pub fn emit() -> i32 {\n    2\n}\n",
        ),
    ];
    let mut snap = Snapshot::default();
    for (path, content) in files {
        let partial = adapter
            .parse_in_memory(path, content)
            .unwrap_or_else(|e| panic!("parse_in_memory {path}: {e:?}"));
        snap.containers.extend(partial.containers);
        snap.symbols.extend(partial.symbols);
    }
    snap.compute_id();
    let mut store = MemoryStore::new();
    let snap_id = store.put_snapshot(snap).expect("put_snapshot");
    let commit = Commit::new(vec![], snap_id, "seed", 0, BTreeSet::new());
    store.put_commit(commit.clone()).expect("put_commit");
    store
        .cas_ref("main", None, commit.commit_id)
        .expect("cas_ref");
    store
}

fn move_call(
    server: &mut SgpServer,
    store: &mut MemoryStore,
    adapter: &dyn LanguageAdapter,
    tool: &str,
    params: Value,
) -> (bool, Value) {
    let resp = server.handle(
        store,
        adapter,
        &ToolRequest {
            session_id: "agent-move-raw".into(),
            tool: tool.into(),
            params,
        },
    );
    (resp.ok, resp.result)
}

fn begin(server: &mut SgpServer, store: &mut MemoryStore, adapter: &dyn LanguageAdapter) -> u64 {
    let (ok, began) = move_call(
        server,
        store,
        adapter,
        "begin_tx",
        json!({ "ref": "main", "agent_id": "agent-move-raw" }),
    );
    assert!(ok, "{began}");
    began["tx_id"].as_u64().unwrap()
}

fn main_snapshot(store: &MemoryStore) -> Snapshot {
    let head = store.get_ref("main").expect("main");
    let commit = store.get_commit(&head).expect("commit");
    store.get_snapshot(&commit.snapshot_id).expect("snapshot")
}

/// The live members of the container at `path` in `snap`.
fn members_at<'a>(snap: &'a Snapshot, path: &str) -> Vec<&'a SymbolVersion> {
    let Some(container) = snap.containers.values().find(|c| c.path_meta == path) else {
        return Vec::new();
    };
    container
        .members
        .iter()
        .filter_map(|id| snap.symbols.get(id).filter(|sv| sv.alive))
        .collect()
}

fn ids_and_bodies(members: &[&SymbolVersion]) -> Vec<(String, String)> {
    members
        .iter()
        .map(|sv| (sv.symbol_id.clone(), sv.body.clone()))
        .collect()
}

#[test]
fn text_files_move_verbatim_with_their_symbol_ids() {
    let adapter = move_router();
    let mut store = seed_move_store(&adapter);
    let mut server = SgpServer::new(4, 16);
    let before = ids_and_bodies(&members_at(&main_snapshot(&store), "emit/rt/c_dec_ops.c"));
    assert_eq!(before.len(), 1, "{before:?}");

    let tx_id = begin(&mut server, &mut store, &adapter);
    let (ok, moved) = move_call(
        &mut server,
        &mut store,
        &adapter,
        "move_containers",
        json!({
            "tx_id": tx_id,
            "moves": [{
                "from_path": "emit/rt/c_dec_ops.c",
                "to_path": "crates/sal-emit/src/emit/rt/c_dec_ops.c"
            }]
        }),
    );
    assert!(ok, "a text move needs no --raw: {moved}");
    let (ok, landed) = move_call(
        &mut server,
        &mut store,
        &adapter,
        "commit",
        json!({ "tx_id": tx_id, "message": "move the C runtime" }),
    );
    assert!(ok, "{landed}");

    let snap = main_snapshot(&store);
    assert!(members_at(&snap, "emit/rt/c_dec_ops.c").is_empty());
    let after = members_at(&snap, "crates/sal-emit/src/emit/rt/c_dec_ops.c");
    assert_eq!(ids_and_bodies(&after), before, "same symbol id and bytes");
    assert_eq!(after[0].body, RUNTIME_C);
}

#[test]
fn raw_moves_carry_a_rust_test_across_crate_roots() {
    let adapter = move_router();
    let mut store = seed_move_store(&adapter);
    let mut server = SgpServer::new(4, 16);
    // A plain agent (no admin protected-path override), so `deny_delete_symbol_kinds` applies.
    server.set_caller_policy_scope(CallerPolicyScope {
        agent_id: "agent-move-raw".into(),
        is_admin: false,
        ..CallerPolicyScope::default()
    });
    let from = "crates/sal-codegen/src/emit/c.rs";
    let to = "crates/sal-emit/src/emit/c.rs";
    let before = ids_and_bodies(&members_at(&main_snapshot(&store), from));
    let test_id = before
        .iter()
        .find(|(_, body)| body.contains("#[test]"))
        .map(|(id, _)| id.clone())
        .expect("a #[test] symbol");

    // The policy is live: deleting the test is refused (at staging or at commit).
    let tx_id = begin(&mut server, &mut store, &adapter);
    let (ok, deleted) = move_call(
        &mut server,
        &mut store,
        &adapter,
        "delete_symbol",
        json!({ "tx_id": tx_id, "symbol_id": test_id }),
    );
    let refusal = if ok {
        let (ok, committed) = move_call(
            &mut server,
            &mut store,
            &adapter,
            "commit",
            json!({ "tx_id": tx_id, "message": "drop a test" }),
        );
        (!ok).then_some(committed)
    } else {
        Some(deleted)
    };
    let refusal = refusal.expect("deny_delete_symbol_kinds must refuse deleting a test");
    assert!(
        refusal.to_string().contains("deny_delete_symbol_kinds"),
        "{refusal}"
    );
    let (ok, aborted) = move_call(
        &mut server,
        &mut store,
        &adapter,
        "abort",
        json!({ "tx_id": tx_id }),
    );
    assert!(ok, "{aborted}");

    // Without raw, the Rust planner refuses and points at --raw.
    let tx_id = begin(&mut server, &mut store, &adapter);
    let cross_crate = json!([{ "from_path": from, "to_path": to }]);
    let (ok, refused) = move_call(
        &mut server,
        &mut store,
        &adapter,
        "move_containers",
        json!({ "tx_id": tx_id, "moves": cross_crate }),
    );
    assert!(!ok, "{refused}");
    assert!(refused.to_string().contains("--raw"), "{refused}");

    // raw: true relocates the file verbatim and commits.
    let (ok, onto) = move_call(
        &mut server,
        &mut store,
        &adapter,
        "move_containers",
        json!({
            "tx_id": tx_id,
            "raw": true,
            "moves": [{ "from_path": from, "to_path": "crates/sal-emit/src/lib.rs" }]
        }),
    );
    assert!(!ok, "raw moves never overwrite: {onto}");
    let (ok, moved) = move_call(
        &mut server,
        &mut store,
        &adapter,
        "move_containers",
        json!({ "tx_id": tx_id, "raw": true, "moves": cross_crate }),
    );
    assert!(ok, "{moved}");
    let (ok, landed) = move_call(
        &mut server,
        &mut store,
        &adapter,
        "commit",
        json!({ "tx_id": tx_id, "message": "move the C emitter to sal-emit" }),
    );
    assert!(ok, "a raw move keeps the test alive: {landed}");

    let snap = main_snapshot(&store);
    assert!(members_at(&snap, from).is_empty());
    assert_eq!(ids_and_bodies(&members_at(&snap, to)), before);
    let test = snap.symbols.get(&test_id).expect("test symbol");
    assert!(test.alive);
    assert_eq!(
        snap.containers
            .get(&test.container_id)
            .map(|c| c.path_meta.as_str()),
        Some(to)
    );
}

#[test]
fn sgp_pipeline_move_raw_plans_then_stages_and_commits() {
    let adapter = move_router();
    let mut store = seed_move_store(&adapter);
    let mut server = SgpServer::new(4, 16);
    let from = "crates/sal-codegen/src/emit/c.rs";
    let to = "crates/sal-emit/src/emit/c.rs";
    let before = ids_and_bodies(&members_at(&main_snapshot(&store), from));
    let relocation = json!([{ "from_path": from, "to_path": to }]);

    let (ok, planned) = move_call(
        &mut server,
        &mut store,
        &adapter,
        "sgp",
        json!({ "steps": [
            { "op": "move", "moves": relocation, "raw": true, "dry_run": true }
        ] }),
    );
    assert!(ok, "{planned}");
    let dry = &planned["steps"][0]["result"];
    assert_eq!(dry["staged"], false, "{planned}");
    assert_eq!(
        dry["plan"]["container_renames"][0]["to_path"], to,
        "{planned}"
    );

    let (ok, landed) = move_call(
        &mut server,
        &mut store,
        &adapter,
        "sgp",
        json!({ "steps": [
            { "op": "move", "moves": relocation, "raw": true },
            { "op": "commit", "message": "move the C emitter via sgp" }
        ] }),
    );
    assert!(ok, "{landed}");
    assert_eq!(landed["steps"][0]["result"]["staged"], true, "{landed}");
    let snap = main_snapshot(&store);
    assert!(members_at(&snap, from).is_empty());
    assert_eq!(ids_and_bodies(&members_at(&snap, to)), before);
}

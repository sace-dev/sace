//! End-to-end regression suite for #320:
//! 1. Multi-item Rust edits are caught immediately at stage time (`edit`, `write_symbol`,
//!    `replace_in_symbol`, `stage_batch`, `create`) with an actionable `fix_hint`.
//! 2. Adding a method into an existing `impl Type` block via `create` (`parent_id` / `within`)
//!    renders byte-cleanly and compiles with real `cargo check`.
//! 3. Multiple inherent `impl Type { ... }` blocks in the same Rust file coexist without false
//!    `ScopeCollision` and can each accept newly created methods.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration-test helpers abort on setup failure by design"
)]

use sace_adapter_rs::RustAdapter;
use sace_engine::{LanguageAdapter, MemoryStore, ObjectStore};
use sace_model::Commit;
use sace_sgp::{SgpServer, ToolRequest, ToolResponse};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

struct TempCrate {
    dir: PathBuf,
}

impl TempCrate {
    fn new(name: &str, lib_rs: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("sace_sgp_320_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"demo320\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(dir.join("src/lib.rs"), lib_rs).unwrap();
        Self { dir }
    }

    fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for TempCrate {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn boot_rust_repo(dir: &Path) -> (SgpServer, MemoryStore, RustAdapter) {
    let adapter = RustAdapter::new(
        Some(dir),
        Some(dir.join(".sace-scratch")),
        Some(dir.join(".sace-target")),
    );
    let root = dir.to_string_lossy().into_owned();
    let snap = adapter.import_repo(&root).expect("import rust fixture");
    let mut store = MemoryStore::new();
    let snap_id = store.put_snapshot(snap).unwrap();
    let commit = Commit::new(vec![], snap_id, "init", 1, BTreeSet::new());
    let cid = store.put_commit(commit).unwrap();
    store.cas_ref("main", None, cid).unwrap();
    let server = SgpServer::new(3, 64);
    (server, store, adapter)
}

fn run_sgp(
    server: &mut SgpServer,
    store: &mut MemoryStore,
    adapter: &RustAdapter,
    params: Value,
) -> ToolResponse {
    server.handle(
        store,
        adapter,
        &ToolRequest {
            session_id: "sess-320".into(),
            tool: "sgp".into(),
            params,
        },
    )
}

fn project_lib(store: &MemoryStore, adapter: &RustAdapter) -> String {
    let head = store.get_ref("main").unwrap();
    let commit = store.get_commit(&head).unwrap();
    let snap = store.get_snapshot(&commit.snapshot_id).unwrap();
    let cid = snap
        .containers
        .values()
        .find(|c| c.path_meta == "src/lib.rs")
        .expect("src/lib.rs container")
        .container_id
        .clone();
    let projected = adapter.project_container(&snap, &cid).unwrap();
    projected.files["src/lib.rs"].clone()
}

const BASE_LIB: &str = "\
pub struct Counter(pub u32);

impl Counter {
    pub fn get(&self) -> u32 {
        self.0
    }
}

pub fn top() -> u32 {
    Counter(1).get()
}
";

#[test]
fn multi_item_rust_edit_rejected_at_stage_time_across_all_paths() {
    let crate_dir = TempCrate::new("multi_item", BASE_LIB);
    let (mut server, mut store, adapter) = boot_rust_repo(crate_dir.path());

    // 1. Standalone SGP `edit` (deferred validation: validate=false by default) must reject a
    //    multi-item Rust body IMMEDIATELY at stage time rather than waiting for commit.
    let edit_resp = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        json!({
            "tx": { "ref": "main", "keep_tx_on_error": true },
            "steps": [{
                "op": "edit",
                "target": "src/lib.rs::top",
                "body": "static OFFSET: u32 = 1;\npub fn top() -> u32 {\n    Counter(OFFSET).get()\n}"
            }]
        }),
    );
    assert!(
        !edit_resp.ok,
        "multi-item edit must fail at stage time: {}",
        edit_resp.result
    );
    assert_eq!(edit_resp.result["error"]["code"], json!("multi_item_body"));
    let hint = edit_resp.result["error"]["fix_hint"].as_str().unwrap_or("");
    assert!(
        hint.contains("create"),
        "expected fix_hint recommending create, got: {hint}"
    );
    let tx_id = edit_resp.result["tx_id"].as_u64().expect("kept tx_id");

    // 2. Direct `replace_in_symbol` (with validate: false) introducing a second top-level item.
    let repl_resp = server.handle(
        &mut store,
        &adapter,
        &ToolRequest {
            session_id: "sess-320".into(),
            tool: "replace_in_symbol".into(),
            params: json!({
                "tx_id": tx_id,
                "symbol_id": "sym_src_lib__top",
                "old": "pub fn top() -> u32 {",
                "new": "const EXTRA: u32 = 2;\npub fn top() -> u32 {",
                "validate": false
            }),
        },
    );
    assert!(
        !repl_resp.ok,
        "multi-item replace_in_symbol must fail: {}",
        repl_resp.result
    );
    assert_eq!(repl_resp.result["code"], json!("multi_item_body"));
    assert!(
        repl_resp.result["fix_hint"]
            .as_str()
            .unwrap_or("")
            .contains("create")
    );

    // 3. `stage_batch` catches multi-item `write_symbol`, rolls back op #0, keeps tx alive.
    let batch_resp = server.handle(
        &mut store,
        &adapter,
        &ToolRequest {
            session_id: "sess-320".into(),
            tool: "stage_batch".into(),
            params: json!({
                "tx_id": tx_id,
                "ops": [
                    {
                        "op": "write_symbol",
                        "symbol_id": "sym_src_lib__top",
                        "body": "pub fn top() -> u32 {\n    Counter(2).get()\n}"
                    },
                    {
                        "op": "write_symbol",
                        "symbol_id": "sym_src_lib__top",
                        "body": "static BAD: u32 = 3;\npub fn top() -> u32 {\n    Counter(BAD).get()\n}"
                    }
                ]
            }),
        },
    );
    assert!(
        !batch_resp.ok,
        "multi-item stage_batch must fail: {}",
        batch_resp.result
    );
    assert_eq!(batch_resp.result["op_index"], json!(1));
    assert_eq!(batch_resp.result["rolled_back_ops"], json!(1));
    assert_eq!(batch_resp.result["tx_alive"], json!(true));
    assert_eq!(batch_resp.result["code"], json!("multi_item_body"));
    assert!(
        batch_resp.result["fix_hint"]
            .as_str()
            .unwrap_or("")
            .contains("create")
    );
    assert!(
        server
            .commit_engine()
            .active_tx(tx_id)
            .unwrap()
            .writes
            .is_empty()
    );

    // 4. Editing an existing impl method to contain two methods fails immediately at stage time.
    let impl_multi = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        json!({
            "tx": { "tx_id": tx_id, "keep_tx_on_error": true },
            "steps": [{
                "op": "edit",
                "target": "src/lib.rs::Counter::get",
                "body": "pub fn get(&self) -> u32 { self.0 }\npub fn extra(&self) -> u32 { 1 }"
            }]
        }),
    );
    assert!(
        !impl_multi.ok,
        "multi-member impl edit must fail: {}",
        impl_multi.result
    );
    assert_eq!(impl_multi.result["error"]["code"], json!("multi_item_body"));
    let impl_hint = impl_multi.result["error"]["fix_hint"]
        .as_str()
        .unwrap_or("");
    assert!(
        impl_hint.contains("parent_id") && impl_hint.contains("within"),
        "expected impl hint mentioning parent_id/within, got: {impl_hint}"
    );

    // 5. `create` with a multi-item body also surfaces `multi_item_body` + `fix_hint`.
    let multi_create = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        json!({
            "tx": { "tx_id": tx_id, "keep_tx_on_error": true },
            "steps": [{
                "op": "create",
                "path": "src/lib.rs",
                "body": "pub fn a() {}\npub fn b() {}"
            }]
        }),
    );
    assert!(
        !multi_create.ok,
        "multi-item create must fail: {}",
        multi_create.result
    );
    assert_eq!(
        multi_create.result["error"]["code"],
        json!("multi_item_body")
    );
    assert!(
        multi_create.result["error"]["fix_hint"]
            .as_str()
            .unwrap_or("")
            .contains("create")
    );
}

#[test]
fn create_method_inside_existing_impl_via_parent_id_and_within_renders_cleanly_and_compiles() {
    let crate_dir = TempCrate::new("impl_method_create", BASE_LIB);
    let (mut server, mut store, adapter) = boot_rust_repo(crate_dir.path());

    // 1. Add a documented multi-line method via SGP `create` + `within: "src/lib.rs::impl_Counter"`
    //    (omitting `path` — inferred from parent) and commit (real `cargo check`).
    let add_inc = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        json!({
            "tx": { "ref": "main" },
            "steps": [
                {
                    "op": "create",
                    "within": "src/lib.rs::impl_Counter",
                    "body": "/// Increments the counter.\npub fn inc(&mut self) {\n    self.0 += 1;\n}"
                },
                { "op": "commit", "message": "add Counter::inc" }
            ]
        }),
    );
    assert!(
        add_inc.ok,
        "create within impl_Counter failed: {}",
        add_inc.result
    );
    assert_eq!(
        add_inc.result["steps"][0]["result"]["parent_id"],
        json!("sym_src_lib__impl_Counter")
    );
    assert_eq!(
        add_inc.result["steps"][0]["result"]["display_name"],
        json!("inc")
    );

    let rendered = project_lib(&store, &adapter);
    let expected_impl = "\
impl Counter {
    pub fn get(&self) -> u32 {
        self.0
    }
    /// Increments the counter.
    pub fn inc(&mut self) {
        self.0 += 1;
    }
}";
    assert!(
        rendered.contains(expected_impl),
        "projected impl must be byte-clean:\n{rendered}"
    );

    // 2. Add a second method via canonical `create_symbol` with `parent_id` (no path), a third via
    //    SGP `path` + bare `within: "impl_Counter"`, and call all three from `top`, then commit.
    let begin = server.handle(
        &mut store,
        &adapter,
        &ToolRequest {
            session_id: "sess-320".into(),
            tool: "begin_tx".into(),
            params: json!({ "ref": "main" }),
        },
    );
    assert!(begin.ok, "{}", begin.result);
    let tx_id = begin.result["tx_id"].as_u64().unwrap();

    let add_dec = server.handle(
        &mut store,
        &adapter,
        &ToolRequest {
            session_id: "sess-320".into(),
            tool: "create_symbol".into(),
            params: json!({
                "tx_id": tx_id,
                "parent_id": "sym_src_lib__impl_Counter",
                "body": "pub fn dec(&mut self) {\n    self.0 = self.0.saturating_sub(1);\n}"
            }),
        },
    );
    assert!(
        add_dec.ok,
        "create_symbol with parent_id failed: {}",
        add_dec.result
    );
    assert_eq!(
        add_dec.result["parent_id"],
        json!("sym_src_lib__impl_Counter")
    );

    let add_reset_and_commit = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        json!({
            "tx": { "tx_id": tx_id },
            "steps": [
                {
                    "op": "create",
                    "path": "src/lib.rs",
                    "within": "impl_Counter",
                    "body": "pub fn reset(&mut self) {\n    self.0 = 0;\n}"
                },
                {
                    "op": "edit",
                    "target": "src/lib.rs::top",
                    "body": "pub fn top() -> u32 {\n    let mut c = Counter(1);\n    c.inc();\n    c.dec();\n    c.reset();\n    c.get()\n}"
                },
                { "op": "commit", "message": "add dec, reset and call them" }
            ]
        }),
    );
    assert!(
        add_reset_and_commit.ok,
        "add reset + commit failed: {}",
        add_reset_and_commit.result
    );

    let rendered = project_lib(&store, &adapter);
    assert!(rendered.contains("    pub fn inc(&mut self) {\n        self.0 += 1;\n    }\n"));
    assert!(rendered.contains(
        "    pub fn dec(&mut self) {\n        self.0 = self.0.saturating_sub(1);\n    }\n"
    ));
    assert!(rendered.contains("    pub fn reset(&mut self) {\n        self.0 = 0;\n    }\n"));
    let reparsed = adapter.parse_in_memory("src/lib.rs", &rendered).unwrap();
    assert!(
        reparsed
            .symbols
            .values()
            .any(|sv| sv.display_name == "inc" && sv.parent_id.is_some())
    );
    assert!(
        reparsed
            .symbols
            .values()
            .any(|sv| sv.display_name == "dec" && sv.parent_id.is_some())
    );
    assert!(
        reparsed
            .symbols
            .values()
            .any(|sv| sv.display_name == "reset" && sv.parent_id.is_some())
    );
}

#[test]
fn create_method_inside_impl_rejects_duplicate_and_non_impl_parent() {
    let crate_dir = TempCrate::new("impl_method_guards", BASE_LIB);
    let (mut server, mut store, adapter) = boot_rust_repo(crate_dir.path());

    // Duplicate method name inside the SAME impl still triggers ScopeCollision.
    let dup = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        json!({
            "tx": { "ref": "main" },
            "steps": [{
                "op": "create",
                "within": "src/lib.rs::impl_Counter",
                "body": "pub fn get(&self) -> u32 { 0 }"
            }]
        }),
    );
    assert!(
        !dup.ok,
        "duplicate method in same impl must fail: {}",
        dup.result
    );
    assert!(
        dup.result["error"]["reason"]
            .as_str()
            .unwrap_or("")
            .contains("scope collision"),
        "{}",
        dup.result
    );

    // Targeting a non-impl Rust parent (`struct Counter`) fails with a clear error.
    let bad_parent = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        json!({
            "tx": { "ref": "main" },
            "steps": [{
                "op": "create",
                "within": "src/lib.rs::Counter",
                "body": "pub fn nope(&self) {}"
            }]
        }),
    );
    assert!(
        !bad_parent.ok,
        "struct parent must fail: {}",
        bad_parent.result
    );
    assert!(
        bad_parent.result["error"]["reason"]
            .as_str()
            .unwrap_or("")
            .contains("only `impl` blocks"),
        "{}",
        bad_parent.result
    );
}

#[test]
fn multiple_inherent_impl_blocks_coexist_without_scope_collision_and_accept_within_methods() {
    let crate_dir = TempCrate::new("multi_impl", BASE_LIB);
    let (mut server, mut store, adapter) = boot_rust_repo(crate_dir.path());

    // Create a second and third inherent `impl Counter { ... }` block in the same file, then add
    // a method to the second impl block via `within: "src/lib.rs::impl_Counter#1"` and compile.
    let res = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        json!({
            "tx": { "ref": "main" },
            "steps": [
                {
                    "op": "create",
                    "path": "src/lib.rs",
                    "body": "impl Counter {\n    pub fn doubled(&self) -> u32 {\n        self.0 * 2\n    }\n}"
                },
                {
                    "op": "create",
                    "path": "src/lib.rs",
                    "body": "impl Counter {\n    pub fn tripled(&self) -> u32 {\n        self.0 * 3\n    }\n}"
                },
                {
                    "op": "create",
                    "within": "src/lib.rs::impl_Counter#1",
                    "body": "pub fn quadrupled(&self) -> u32 {\n    self.0 * 4\n}"
                },
                {
                    "op": "edit",
                    "target": "src/lib.rs::top",
                    "body": "pub fn top() -> u32 {\n    let c = Counter(2);\n    c.get() + c.doubled() + c.tripled() + c.quadrupled()\n}"
                },
                { "op": "commit", "message": "multiple inherent impl Counter blocks" }
            ]
        }),
    );
    assert!(
        res.ok,
        "multiple inherent impl blocks must coexist without scope collision: {}",
        res.result
    );
    assert_eq!(
        res.result["steps"][0]["result"]["display_name"],
        json!("impl_Counter#1")
    );
    assert_eq!(
        res.result["steps"][0]["result"]["symbol_id"],
        json!("sym_src_lib__impl_Counter_1")
    );
    assert_eq!(
        res.result["steps"][1]["result"]["display_name"],
        json!("impl_Counter#2")
    );
    assert_eq!(
        res.result["steps"][1]["result"]["symbol_id"],
        json!("sym_src_lib__impl_Counter_2")
    );
    assert_eq!(
        res.result["steps"][2]["result"]["parent_id"],
        json!("sym_src_lib__impl_Counter_1")
    );

    let rendered = project_lib(&store, &adapter);
    assert!(
        rendered.contains("pub fn doubled(&self) -> u32"),
        "{rendered}"
    );
    assert!(
        rendered.contains("pub fn quadrupled(&self) -> u32"),
        "{rendered}"
    );
    assert!(
        rendered.contains("pub fn tripled(&self) -> u32"),
        "{rendered}"
    );
    let reparsed = adapter.parse_in_memory("src/lib.rs", &rendered).unwrap();
    assert!(
        reparsed
            .symbols
            .values()
            .any(|sv| sv.display_name == "impl_Counter")
    );
    assert!(
        reparsed
            .symbols
            .values()
            .any(|sv| sv.display_name == "impl_Counter#1")
    );
    assert!(
        reparsed
            .symbols
            .values()
            .any(|sv| sv.display_name == "impl_Counter#2")
    );

    // Duplicate top-level `fn` MUST still fail with ScopeCollision (guard not weakened).
    let dup_fn = run_sgp(
        &mut server,
        &mut store,
        &adapter,
        json!({
            "tx": { "ref": "main" },
            "steps": [{
                "op": "create",
                "path": "src/lib.rs",
                "body": "pub fn top() -> u32 { 99 }"
            }]
        }),
    );
    assert!(
        !dup_fn.ok,
        "duplicate top-level fn must still collide: {}",
        dup_fn.result
    );
    assert!(
        dup_fn.result["error"]["reason"]
            .as_str()
            .unwrap_or("")
            .contains("scope collision"),
        "{}",
        dup_fn.result
    );
}

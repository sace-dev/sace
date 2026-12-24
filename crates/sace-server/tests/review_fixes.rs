//! End-to-end regression tests for B1 (sal-layout dry-run & imports validation),
//! H1 (Rust header attributes/comments/order), H2 (old-stored duplicate namespace edit),
//! and M1 (Python trailing blank lines at EOF).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "integration test helpers abort on setup failure by design"
)]

use sace_adapter_py::PyAdapter;
use sace_adapter_rs::RustAdapter;
use sace_adapter_text::TextAdapter;
use sace_engine::{
    CommitEngine, InMemoryParseError, LanguageAdapter, MemoryStore, ObjectStore, ValidationHints,
};
use sace_model::{
    Commit, Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolMapEntry, SymbolVersion,
};
use sace_sgp::{SgpServer, ToolRequest};
use sace_store_sqlite::SqliteStore;
use sace_store_sqlite::source_inventory::{SourceInput, SourceKind, SourceStatus};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;

struct Repo<'a> {
    server: SgpServer,
    store: SqliteStore,
    adapter: &'a dyn LanguageAdapter,
}

impl<'a> Repo<'a> {
    fn new(adapter: &'a dyn LanguageAdapter, path: &str, text: &str) -> Self {
        let mut store = SqliteStore::open_in_memory(64).unwrap();
        let snap = adapter.parse_in_memory(path, text).unwrap();
        let root = Commit::new(vec![], snap.snapshot_id.clone(), "seed", 0, BTreeSet::new());
        let input = SourceInput {
            path: path.as_bytes().to_vec(),
            kind: SourceKind::File { executable: false },
            size: Some(text.len() as u64),
            status: SourceStatus::Indexed,
            reason: None,
            content: Some(Box::new(Cursor::new(text.as_bytes().to_vec()))),
        };
        store
            .bulk_initial_import_with_sources(snap, root, "main", [Ok(input)])
            .unwrap();
        Self {
            server: SgpServer::new(1, 32),
            store,
            adapter,
        }
    }

    fn call(&mut self, tool: &str, params: Value) -> Result<Value, String> {
        let reply = self.server.handle(
            &mut self.store,
            self.adapter,
            &ToolRequest {
                session_id: "s".into(),
                tool: tool.into(),
                params,
            },
        );
        if reply.ok {
            Ok(reply.result)
        } else {
            Err(reply.result.to_string())
        }
    }

    fn begin(&mut self) -> u64 {
        self.call("begin_tx", json!({})).unwrap()["tx_id"]
            .as_u64()
            .unwrap()
    }

    fn edit(&mut self, tx: u64, path: &str, old: &str, new: &str) -> Result<Value, String> {
        let step = json!({ "op": "edit", "path": path, "old": old, "new": new });
        let tx_cfg = json!({ "tx_id": tx, "auto_abort_on_error": false });
        self.call("sgp", json!({ "tx": tx_cfg, "steps": [step] }))
    }

    fn commit(&mut self, tx: u64) -> Result<Value, String> {
        self.call("commit", json!({ "tx_id": tx, "message": "change" }))
    }

    fn bytes(&self, path: &str) -> Option<String> {
        let head = self.store.get_ref("main").unwrap();
        self.store
            .read_source(&head, path.as_bytes(), 1 << 20)
            .ok()
            .map(|b| String::from_utf8(b).unwrap())
    }

    fn view(&self, tx: u64, path: &str) -> Option<String> {
        let tx = self.server.commit_engine().active_tx(tx).unwrap();
        let cid = self
            .store
            .find_container_by_path_in_snapshot(&tx.base_snapshot_id, path)
            .unwrap()?;
        let overlay =
            CommitEngine::tx_overlay_containers(&self.store, tx, &BTreeSet::from([cid.clone()]))
                .unwrap();
        self.adapter
            .project_container(&overlay, &cid)
            .unwrap()
            .files
            .get(path)
            .cloned()
    }
}

/// Rust adapter delegating parse/project/refs/contracts to `RustAdapter`, skipping external
/// `cargo check` so in-memory single-file tests can commit and verify stored source bytes.
struct RustNoCheck(RustAdapter);

sace_engine::delegate_language_adapter! {
    impl LanguageAdapter for RustNoCheck => |this| this.0;

    fn validate_scoped(
        &self,
        _snapshot: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }

    fn validate_scoped_with_hints(
        &self,
        _snapshot: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
        _hints: ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
}

/// B1 dry-run & `imports` without stored bytes:
/// - `imports` rejects adding a second `# sal-layout` or unreadable `# sal-layout`.
/// - After `rebase_tx` flags a `# sal-layout` container conflict, `preview_tx` (`dry_run`)
///   reports `would_commit: false` and `container_conflicts`, not `would_commit: true`.
#[test]
fn b1_dry_run_and_imports_enforce_single_valid_sal_layout_without_stored_bytes() {
    let adapter = TextAdapter::new();
    let mut ctr = Container::new("ctr_a", "sal", "file", "a.sal", false);
    ctr.members.push("sym_f".into());
    ctr.rehash();
    let mut sym = SymbolVersion {
        symbol_id: "sym_f".into(),
        alive: true,
        language: "sal".into(),
        kind: "function".into(),
        display_name: "f".into(),
        namespace: "app".into(),
        container_id: "ctr_a".into(),
        parent_id: None,
        visibility: "pub".into(),
        body: "function f() do 1 end\n".into(),
        doc: String::new(),
        contract: Contract::new("sal", "fn f()"),
        refs: BTreeSet::new(),
        order_rank: 0,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 1,
        source_line: None,
    };
    sym.rehash();
    let snap = Snapshot::from_maps(
        BTreeMap::from([("sym_f".into(), sym)]),
        BTreeMap::from([("ctr_a".into(), ctr)]),
    );
    let (mut store, _) = MemoryStore::init_with_root(snap, "main");
    let mut server = SgpServer::new(1, 32);

    let call = |server: &mut SgpServer, store: &mut MemoryStore, tool: &str, params: Value| {
        server.handle(
            store,
            &adapter,
            &ToolRequest {
                session_id: "s".into(),
                tool: tool.into(),
                params,
            },
        )
    };

    // Unreadable and duplicate `# sal-layout` are refused immediately on `update_container_imports`.
    let tx_bad = call(&mut server, &mut store, "begin_tx", json!({})).result["tx_id"]
        .as_u64()
        .unwrap();
    let bad_json = call(
        &mut server,
        &mut store,
        "update_container_imports",
        json!({ "tx_id": tx_bad, "path": "a.sal", "add": ["# sal-layout not-json"] }),
    );
    assert!(!bad_json.ok, "{}", bad_json.result);
    let two_layouts = call(
        &mut server,
        &mut store,
        "update_container_imports",
        json!({
            "tx_id": tx_bad,
            "path": "a.sal",
            "add": [r#"# sal-layout {"gap":"\n\n"}"#, r#"# sal-layout {"end":"\n\n"}"#]
        }),
    );
    assert!(!two_layouts.ok, "{}", two_layouts.result);
    let _ = call(&mut server, &mut store, "abort", json!({ "tx_id": tx_bad }));

    // Concurrent distinct layout edits -> rebase reports conflict -> dry run reports would_commit: false.
    let tx1 = call(&mut server, &mut store, "begin_tx", json!({})).result["tx_id"]
        .as_u64()
        .unwrap();
    let tx2 = call(&mut server, &mut store, "begin_tx", json!({})).result["tx_id"]
        .as_u64()
        .unwrap();
    assert!(
        call(
            &mut server,
            &mut store,
            "update_container_imports",
            json!({ "tx_id": tx1, "path": "a.sal", "add": [r#"# sal-layout {"gap":"\n\n"}"#] })
        )
        .ok
    );
    assert!(
        call(
            &mut server,
            &mut store,
            "update_container_imports",
            json!({ "tx_id": tx2, "path": "a.sal", "add": [r#"# sal-layout {"end":"\n\n"}"#] })
        )
        .ok
    );
    assert!(
        call(
            &mut server,
            &mut store,
            "commit",
            json!({ "tx_id": tx1, "message": "layout 1" })
        )
        .ok
    );
    let rebased = call(
        &mut server,
        &mut store,
        "rebase_tx",
        json!({ "tx_id": tx2 }),
    );
    assert!(rebased.ok, "{}", rebased.result);
    assert_eq!(rebased.result["conflicting_containers"], json!(["ctr_a"]));

    // Dry run after rebase MUST report the unresolved container conflict, not would_commit: true.
    let preview = call(
        &mut server,
        &mut store,
        "preview_tx",
        json!({ "tx_id": tx2 }),
    );
    assert!(preview.ok, "{}", preview.result);
    assert_eq!(
        preview.result["would_commit"],
        json!(false),
        "{}",
        preview.result
    );
    assert_eq!(
        preview.result["needs_rebase"],
        json!(true),
        "{}",
        preview.result
    );
    assert_eq!(
        preview.result["container_conflicts"],
        json!(["ctr_a"]),
        "{}",
        preview.result
    );
    let commit_err = call(
        &mut server,
        &mut store,
        "commit",
        json!({ "tx_id": tx2, "message": "layout 2" }),
    );
    assert!(!commit_err.ok, "{}", commit_err.result);
}

/// H1: Rust header edits preserve `#[cfg(test)]`, `#[allow]`, comments, gated `use` additions,
/// and swapped `use` lines in exact order, and refuse edits that cannot be represented exactly.
#[test]
fn h1_rust_header_edits_preserve_attributes_comments_and_order() {
    let adapter = RustNoCheck(RustAdapter::default());
    let base = "use std::fmt;\nuse std::io;\n\npub struct S;\n";

    let exact_cases = [
        ("use std::io;", "#[cfg(test)]\nuse std::io;"),
        ("use std::io;", "#[allow(unused)]\nuse std::io;"),
        ("use std::io;", "// io import\nuse std::io;"),
        (
            "use std::io;",
            "use std::io;\n#[cfg(test)]\nuse std::collections::HashMap;",
        ),
        ("use std::fmt;\nuse std::io;", "use std::io;\nuse std::fmt;"),
    ];
    for (old, new) in exact_cases {
        let mut repo = Repo::new(&adapter, "src/lib.rs", base);
        let tx = repo.begin();
        repo.edit(tx, "src/lib.rs", old, new)
            .unwrap_or_else(|e| panic!("edit {old:?} -> {new:?} failed: {e}"));
        let wanted = base.replacen(old, new, 1);
        assert_eq!(
            repo.view(tx, "src/lib.rs").as_deref(),
            Some(wanted.as_str()),
            "{old:?} -> {new:?}"
        );
        repo.commit(tx).unwrap();
        assert_eq!(
            repo.bytes("src/lib.rs").as_deref(),
            Some(wanted.as_str()),
            "{old:?} -> {new:?}"
        );
    }

    // Inner attribute placed after `use` gets hoisted by Rust projection -> must be refused.
    let mut repo = Repo::new(&adapter, "src/lib.rs", base);
    let tx = repo.begin();
    let err = repo
        .edit(
            tx,
            "src/lib.rs",
            "use std::fmt;",
            "use std::fmt;\n#![allow(dead_code)]",
        )
        .unwrap_err();
    assert!(
        err.contains("cannot apply exact header edit") || err.contains("does not match"),
        "{err}"
    );
    assert_eq!(repo.view(tx, "src/lib.rs").as_deref(), Some(base));
}

/// Minimal adapter modeling an old-stored SAL file (no stored bytes, no layout line) where
/// consecutive symbols in the same namespace are merged into one indented block on projection.
struct MergedNamespaceAdapter(TextAdapter);

sace_engine::delegate_language_adapter! {
    impl LanguageAdapter for MergedNamespaceAdapter => |this| this.0;

    fn parse_in_memory(&self, path: &str, text: &str) -> Result<Snapshot, InMemoryParseError> {
        self.0.parse_in_memory(path, text)
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot.containers.get(container_id).ok_or("no container")?;
        let mut text = String::from("namespace app\n");
        let mut map = Vec::new();
        for (idx, id) in ctr.members.iter().enumerate() {
            let sv = snapshot.symbols.get(id).ok_or("no symbol")?;
            if idx > 0 {
                text.push('\n');
            }
            let inner: Vec<&str> = sv
                .body
                .lines()
                .skip(1)
                .take(sv.body.lines().count().saturating_sub(2))
                .collect();
            let start = text.len();
            for line in inner {
                if !line.is_empty() {
                    text.push_str("  ");
                    text.push_str(line);
                }
                text.push('\n');
            }
            map.push(SymbolMapEntry {
                start_byte: start,
                end_byte: text.len(),
                symbol_id: Some(id.clone()),
                line_offset: 1,
            });
        }
        text.push_str("end\n");
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::from([(ctr.path_meta.clone(), map)]),
        })
    }
}

/// H2: Old-stored SAL file (no stored bytes, no layout line) with a duplicate namespace and
/// trailing comment inside the second symbol: editing `\nend\n\n` must be refused instead of
/// landing inside the second block.
#[test]
fn h2_old_stored_duplicate_namespace_edit_is_refused_not_misplaced() {
    let adapter = MergedNamespaceAdapter(TextAdapter::new());
    let mut ctr = Container::new("ctr_a", "sal", "file", "a.sal", false);
    ctr.members = vec!["sym_f".into(), "sym_g".into()];
    ctr.rehash();
    let make_sym = |id: &str, name: &str, rank: u64, body: &str| {
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "sal".into(),
            kind: "function".into(),
            display_name: name.into(),
            namespace: "app".into(),
            container_id: "ctr_a".into(),
            parent_id: None,
            visibility: "pub".into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new("sal", name),
            refs: BTreeSet::new(),
            order_rank: rank,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 1,
            source_line: None,
        };
        sv.rehash();
        sv
    };
    let f = make_sym(
        "sym_f",
        "f",
        0,
        "namespace app\nfunction f()\ndo\n  1\nend\nend",
    );
    let g = make_sym(
        "sym_g",
        "g",
        1,
        "namespace app\nfunction g()\ndo\n  2\nend\n\n-- after\nend",
    );
    let snap = Snapshot::from_maps(
        BTreeMap::from([("sym_f".into(), f), ("sym_g".into(), g)]),
        BTreeMap::from([("ctr_a".into(), ctr)]),
    );
    let (mut store, _) = MemoryStore::init_with_root(snap, "main");
    let mut server = SgpServer::new(1, 32);

    let tx = server
        .handle(
            &mut store,
            &adapter,
            &ToolRequest {
                session_id: "s".into(),
                tool: "begin_tx".into(),
                params: json!({}),
            },
        )
        .result["tx_id"]
        .as_u64()
        .unwrap();

    let step = json!({
        "op": "edit",
        "path": "a.sal",
        "old": "\nend\n\n",
        "new": "\nend\n\n-- second part\n"
    });
    let reply = server.handle(
        &mut store,
        &adapter,
        &ToolRequest {
            session_id: "s".into(),
            tool: "sgp".into(),
            params: json!({
                "tx": { "tx_id": tx, "auto_abort_on_error": false },
                "steps": [step]
            }),
        },
    );
    assert!(!reply.ok, "edit should be refused, got: {}", reply.result);
    let active = server.commit_engine().active_tx(tx).unwrap();
    assert!(active.writes.is_empty(), "nothing should be staged");
}

/// M1: Python file ending with `return 1` followed by three blank lines; an edit removing
/// those trailing blank lines must be refused instead of committing a no-op.
#[test]
fn m1_python_removing_trailing_blank_lines_at_eof_is_refused_not_noop() {
    let adapter = PyAdapter::new();
    let text = "def f():\n    return 1\n\n\n\n";
    let mut repo = Repo::new(&adapter, "a.py", text);
    let head_before = repo.store.get_ref("main").unwrap();

    // Whole-file edit removing the trailing blank lines must be refused.
    let tx = repo.begin();
    let err = repo
        .edit(tx, "a.py", "    return 1\n\n\n\n", "    return 1\n")
        .unwrap_err();
    assert!(
        err.contains("not in the file view") || err.contains("replace_in_symbol"),
        "{err}"
    );
    assert_eq!(repo.store.get_ref("main").unwrap(), head_before);
    assert_eq!(repo.bytes("a.py").as_deref(), Some(text));

    // Symbol-targeted edit removing the trailing blank lines must also be refused.
    let step = json!({
        "op": "edit",
        "target": "a.py::f",
        "old": "    return 1\n\n\n\n",
        "new": "    return 1\n"
    });
    let tx_cfg = json!({ "tx_id": tx, "auto_abort_on_error": false });
    let err = repo
        .call("sgp", json!({ "tx": tx_cfg, "steps": [step] }))
        .unwrap_err();
    assert!(err.contains("would not change the file view"), "{err}");
    assert_eq!(repo.store.get_ref("main").unwrap(), head_before);
    assert_eq!(repo.bytes("a.py").as_deref(), Some(text));
}

//! Bound the work by records returned from the store, independent of machine speed.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "fixture setup and forbidden read paths"
)]

use sace_adapter_md::{MarkdownAdapter, MarkdownOverlay};
use sace_engine::{ObjectStore, StoreError};
use sace_model::{Commit, Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use sace_sgp::{SgpServer, ToolRequest};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};

struct BoundedReads {
    db: SqliteStore,
    decoded: AtomicUsize,
}

impl BoundedReads {
    fn count(&self, records: usize) {
        self.decoded.fetch_add(records, Ordering::Relaxed);
    }
}

impl ObjectStore for BoundedReads {
    fn get_snapshot(&self, _: &str) -> Result<Snapshot, StoreError> {
        panic!("local read or Markdown advisory check requested a full snapshot");
    }
    fn put_snapshot(&mut self, snapshot: Snapshot) -> Result<String, StoreError> {
        self.db.put_snapshot(snapshot)
    }
    fn has_snapshot(&self, id: &str) -> bool {
        self.db.has_snapshot(id)
    }
    fn put_commit(&mut self, commit: Commit) -> Result<String, StoreError> {
        self.db.put_commit(commit)
    }
    fn get_commit(&self, id: &str) -> Result<Commit, StoreError> {
        self.db.get_commit(id)
    }
    fn get_ref(&self, name: &str) -> Result<String, StoreError> {
        self.db.get_ref(name)
    }
    fn list_refs(&self) -> BTreeMap<String, String> {
        self.db.list_refs()
    }
    fn cas_ref(
        &mut self,
        name: &str,
        expected: Option<&str>,
        next: String,
    ) -> Result<(), StoreError> {
        self.db.cas_ref(name, expected, next)
    }
    fn ancestors(&self, id: &str) -> Result<BTreeSet<String>, StoreError> {
        self.db.ancestors(id)
    }
    fn pin_snapshot(&mut self, pin: &str, id: String) -> Result<(), StoreError> {
        self.db.pin_snapshot(pin, id)
    }
    fn narrow_pin(&mut self, pin: &str, keep: String) -> Result<(), StoreError> {
        self.db.narrow_pin(pin, keep)
    }
    fn unpin(&mut self, pin: &str) {
        self.db.unpin(pin);
    }
    fn gc_sweep(&mut self) -> usize {
        self.db.gc_sweep()
    }
    fn get_symbol_in_snapshot(
        &self,
        snapshot: &str,
        id: &str,
    ) -> Result<Option<SymbolVersion>, StoreError> {
        let record = self.db.get_symbol_in_snapshot(snapshot, id)?;
        self.count(usize::from(record.is_some()));
        Ok(record)
    }
    fn get_symbols_in_snapshot(
        &self,
        snapshot: &str,
        ids: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, SymbolVersion>, StoreError> {
        let records = self.db.get_symbols_in_snapshot(snapshot, ids)?;
        self.count(records.len());
        Ok(records)
    }
    fn symbol_versions_in_snapshot(
        &self,
        snapshot: &str,
        ids: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, String>, StoreError> {
        self.db.symbol_versions_in_snapshot(snapshot, ids)
    }
    fn get_containers_in_snapshot(
        &self,
        snapshot: &str,
        ids: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, Container>, StoreError> {
        let records = self.db.get_containers_in_snapshot(snapshot, ids)?;
        self.count(records.len());
        Ok(records)
    }
    fn container_members_in_snapshot(
        &self,
        snapshot: &str,
        cid: &str,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        let records = self.db.container_members_in_snapshot(snapshot, cid)?;
        self.count(records.len());
        Ok(records)
    }
    fn find_container_by_path_in_snapshot(
        &self,
        snapshot: &str,
        path: &str,
    ) -> Result<Option<String>, StoreError> {
        self.db.find_container_by_path_in_snapshot(snapshot, path)
    }
    fn find_container_by_path_prefix(
        &self,
        snapshot: &str,
        prefix: &str,
    ) -> Result<Option<String>, StoreError> {
        self.db.find_container_by_path_prefix(snapshot, prefix)
    }
    fn search_symbols_in_snapshot(
        &self,
        snapshot: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SymbolVersion>, StoreError> {
        let records = self.db.search_symbols_in_snapshot(snapshot, query, limit)?;
        self.count(records.len());
        Ok(records)
    }
    fn reverse_callers_in_snapshot(
        &self,
        snapshot: &str,
        id: &str,
    ) -> Result<BTreeSet<String>, StoreError> {
        self.db.reverse_callers_in_snapshot(snapshot, id)
    }
}

fn add_file(
    snapshot: &mut Snapshot,
    id: &str,
    path: &str,
    language: &str,
    name: &str,
    body: &str,
    dependency: Option<&str>,
) {
    let mut symbol = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: language.into(),
        kind: if language == "markdown" {
            "section"
        } else {
            "struct"
        }
        .into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: id.into(),
        parent_id: None,
        visibility: "public".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new(language, ""),
        order_rank: 1,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        refs: BTreeSet::new(),
        source_line: None,
    };
    if let Some(to) = dependency {
        symbol.refs.insert(DependencyEdge {
            to: to.into(),
            kind: EdgeKind::References,
        });
    }
    symbol.rehash();
    let mut container = Container::new(id, language, "module", path, true);
    container.members.push(id.into());
    container.rehash();
    snapshot.symbols.insert(id.into(), symbol);
    snapshot.containers.insert(id.into(), container);
}

fn exercise(files: usize) -> [usize; 2] {
    let mut root = Snapshot::default();
    for n in 0..files {
        let next = format!("code-{}", n + 1);
        add_file(
            &mut root,
            &format!("code-{n}"),
            &format!("src/file{n}.rs"),
            "rust",
            if n == 0 { "RelevantType" } else { "Unrelated" },
            "pub struct Example;",
            (n + 1 < files).then_some(&next),
        );
    }
    add_file(
        &mut root,
        "guide",
        "guide.md",
        "markdown",
        "Guide",
        "# Guide\n\nSee [the source](src/file0.rs).\n",
        Some("code-0"),
    );
    add_file(
        &mut root,
        "other",
        "other.md",
        "markdown",
        "Target",
        "# Target\n",
        None,
    );
    root.compute_id();
    let mut db = SqliteStore::open_in_memory(0).unwrap();
    db.ensure_root(root, "main").unwrap();
    let mut store = BoundedReads {
        db,
        decoded: AtomicUsize::new(0),
    };
    let md = MarkdownOverlay::markdown_only(MarkdownAdapter::new());
    let mut server = SgpServer::new(3, 64);
    let mut tool = |store: &mut BoundedReads, name: &str, params: Value| {
        let response = server.handle(
            store,
            &md,
            &ToolRequest {
                session_id: "agent".into(),
                tool: name.into(),
                params,
            },
        );
        assert!(response.ok, "{name}: {}", response.result);
        response.result
    };
    let tx = tool(&mut store, "begin_tx", json!({}))["tx_id"]
        .as_u64()
        .unwrap();
    let before = store.decoded.swap(0, Ordering::Relaxed);
    for params in [
        json!({"path": "guide.md", "bodies": true}),
        json!({"path": "guide.md", "bodies": true, "tx_id": tx}),
    ] {
        let result = tool(&mut store, "read_container", params);
        assert_eq!(
            result["files"]["guide.md"],
            "# Guide\n\nSee [the source](src/file0.rs).\n"
        );
    }
    let result = tool(
        &mut store,
        "read_symbol",
        json!({"symbol_id": "guide", "tx_id": tx}),
    );
    assert_eq!(result["source_line"], 1);
    let reads = store.decoded.swap(0, Ordering::Relaxed);
    let result = tool(
        &mut store,
        "write_symbol",
        json!({
            "tx_id": tx, "symbol_id": "guide", "include_refs": true,
            "body": "# Guide\n\n[Another doc](other.md#target) and `RelevantType`.\n"
        }),
    );
    assert_eq!(result["advisory_diagnostics"], json!([]));
    let staged = server.commit_engine().active_tx(tx).unwrap();
    assert_eq!(
        staged.writes["guide"].resolved_deps(),
        BTreeSet::from(["code-0".into(), "other".into()])
    );
    let diagnostics = server
        .commit_engine()
        .validate_staged(&store, &md, tx)
        .unwrap();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");
    assert!(before < 5, "unexpected begin_tx materialization: {before}");
    [reads, store.decoded.load(Ordering::Relaxed)]
}

#[test]
fn local_reads_and_markdown_staging_do_constant_work_across_a_dependency_chain() {
    let small = exercise(4);
    let large = exercise(512);
    assert_eq!(small, large);
    assert!(
        large.into_iter().all(|count| (1..50).contains(&count)),
        "{large:?}"
    );
}

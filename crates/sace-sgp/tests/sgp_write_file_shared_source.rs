//! Full-file `write_file` overwrites of a shared file on a Git-backed store (source revisions).
//!
//! The engine's exact whole-file source write pins the file's bytes: once a sibling tx commits
//! any change to the file, the store refuses to publish them ("the staged whole-file projection
//! changed"), so a full-file write of symbol A could never land after a sibling's edit of B.
//! `write_file` now skips that exact write when the base file and the new content are both
//! exactly the adapter's projection (nothing native to preserve), so the overwrite stages only
//! its changed symbols and commits after the sibling. Files with native bytes keep the exact
//! write.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers abort on setup failure by design"
)]

use sace_adapter_md::MarkdownAdapter;
use sace_engine::{InMemoryParseError, LanguageAdapter, ObjectStore};
use sace_model::{Commit, Snapshot, SymbolVersion};
use sace_sgp::{SgpServer, ToolRequest};
use sace_store_sqlite::SqliteStore;
use sace_store_sqlite::source_inventory::{SourceInput, SourceKind, SourceStatus};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::Cursor;

const PATH: &str = "docs/guide.md";
const GUIDE: &str = "# Guide\n\nIntro.\n\n## Alpha\n\nText alpha.\n\n## Beta\n\nText beta.\n\n## Gamma\n\nText gamma.\n";

/// Markdown whose parser discards trailing double spaces, so such bytes are "native": the
/// projection does not reproduce them.
struct LossyMarkdown(MarkdownAdapter);

sace_engine::delegate_language_adapter! {
    impl LanguageAdapter for LossyMarkdown => |this| this.0;

    fn parse_in_memory(&self, path: &str, content: &str) -> Result<Snapshot, InMemoryParseError> {
        self.0.parse_in_memory(path, &content.replace("  \n", "\n"))
    }
}

struct Harness {
    server: SgpServer,
    store: SqliteStore,
    adapter: Box<dyn LanguageAdapter>,
}

impl Harness {
    fn new(adapter: Box<dyn LanguageAdapter>, initial: &str) -> Self {
        let graph = adapter.parse_in_memory(PATH, initial).unwrap();
        let root = Commit::new(
            vec![],
            graph.snapshot_id.clone(),
            "seed",
            0,
            BTreeSet::new(),
        );
        let input = SourceInput {
            path: PATH.as_bytes().to_vec(),
            kind: SourceKind::File { executable: false },
            size: Some(initial.len() as u64),
            status: SourceStatus::Indexed,
            reason: None,
            content: Some(Box::new(Cursor::new(initial.as_bytes().to_vec()))),
        };
        let mut store = SqliteStore::open_in_memory(0).unwrap();
        store
            .bulk_initial_import_with_sources(graph, root.clone(), "main", [Ok(input)])
            .unwrap();
        assert!(store.has_source_revision(&root.commit_id).unwrap());
        Self {
            server: SgpServer::new(2, 64),
            store,
            adapter,
        }
    }

    fn tool(&mut self, tool: &str, params: Value) -> (bool, Value) {
        let resp = self.server.handle(
            &mut self.store,
            self.adapter.as_ref(),
            &ToolRequest {
                session_id: "agent".into(),
                tool: tool.into(),
                params,
            },
        );
        (resp.ok, resp.result)
    }

    fn ok(&mut self, tool: &str, params: Value) -> Value {
        let (ok, result) = self.tool(tool, params);
        assert!(ok, "{tool} failed: {result}");
        result
    }

    fn begin(&mut self) -> u64 {
        self.ok("begin_tx", json!({}))["tx_id"].as_u64().unwrap()
    }

    fn symbol(&self, prefix: &str) -> SymbolVersion {
        let head = self.store.get_ref("main").unwrap();
        let snap = self.store.get_commit(&head).unwrap().snapshot_id;
        self.store
            .get_snapshot(&snap)
            .unwrap()
            .symbols
            .into_values()
            .find(|sv| sv.alive && sv.body.starts_with(prefix))
            .unwrap()
    }

    fn head_source(&self) -> String {
        let head = self.store.get_ref("main").unwrap();
        let bytes = self
            .store
            .read_source(&head, PATH.as_bytes(), 4096)
            .unwrap();
        String::from_utf8(bytes).unwrap()
    }

    /// Overwrite the file in `tx`; returns whether the exact bytes were staged.
    fn overwrite(&mut self, tx: u64, content: &str) -> bool {
        let report = self.ok(
            "write_file",
            json!({ "tx_id": tx, "path": PATH, "content": content, "overwrite": true }),
        );
        assert_eq!(report["staged"], true, "{report}");
        let advisory = &report["advisories"][0];
        assert_eq!(advisory["code"], "full_file_write_on_shared_container");
        advisory["exact_bytes_staged"].as_bool().unwrap()
    }
}

#[test]
fn a_full_file_write_commits_after_a_sibling_edited_another_symbol_of_the_file() {
    let mut h = Harness::new(Box::new(MarkdownAdapter::new()), GUIDE);
    let beta = h.symbol("## Beta");
    let writer = h.begin();
    let sibling = h.begin();
    // Same base; `writer` rewrites the whole file but only Alpha differs.
    let exact = h.overwrite(writer, &GUIDE.replace("Text alpha.", "Text alpha, edited."));
    assert!(!exact, "a projection-exact overwrite stages symbols only");
    h.ok(
        "replace_in_symbol",
        json!({ "tx_id": sibling, "symbol_id": beta.symbol_id, "old": "Text beta.", "new": "Text beta, edited." }),
    );
    h.ok("commit", json!({ "tx_id": sibling }));
    let (ok, committed) = h.tool("commit", json!({ "tx_id": writer }));
    assert!(
        ok,
        "full-file write must commit after the sibling: {committed}"
    );
    assert_eq!(
        h.head_source(),
        GUIDE
            .replace("Text alpha.", "Text alpha, edited.")
            .replace("Text beta.", "Text beta, edited.")
    );
}

#[test]
fn a_projection_exact_overwrite_publishes_exactly_its_content() {
    let mut h = Harness::new(Box::new(MarkdownAdapter::new()), GUIDE);
    let tx = h.begin();
    let content = GUIDE.replace("## Beta\n\nText beta.\n\n", "");
    assert!(!h.overwrite(tx, &content));
    h.ok("commit", json!({ "tx_id": tx }));
    assert_eq!(h.head_source(), content);
}

#[test]
fn native_bytes_in_the_new_content_keep_the_exact_source_write() {
    let mut h = Harness::new(Box::new(LossyMarkdown(MarkdownAdapter::new())), GUIDE);
    let tx = h.begin();
    // Trailing double spaces are discarded by the parser, so only the exact write keeps them.
    let content = GUIDE.replace("Text alpha.\n", "Text alpha, edited.  \n");
    assert!(h.overwrite(tx, &content));
    h.ok("commit", json!({ "tx_id": tx }));
    assert_eq!(h.head_source(), content);
}

#[test]
fn native_bytes_in_the_base_file_keep_the_exact_source_write() {
    let base = GUIDE.replace("Intro.\n", "Intro.  \n");
    let mut h = Harness::new(Box::new(LossyMarkdown(MarkdownAdapter::new())), &base);
    let tx = h.begin();
    let content = base.replace("Text alpha.", "Text alpha, edited.");
    assert!(h.overwrite(tx, &content));
    h.ok("commit", json!({ "tx_id": tx }));
    assert_eq!(h.head_source(), content);
}

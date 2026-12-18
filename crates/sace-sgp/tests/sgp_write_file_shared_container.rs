//! Full-file `write_file` overwrites of a shared multi-symbol file (audit: parallel agents
//! rewriting hub files such as `lib.rs` / `main.rs` / `emit.rs` looped on `base_stale` and
//! `write conflict on symbols`):
//! - the write is never refused, but its report carries a `full_file_write_on_shared_container`
//!   advisory naming the symbols that actually changed and the symbol-targeted edit tools;
//! - only the changed symbols are staged, so a sibling tx that committed a DIFFERENT symbol of
//!   the same file first does not conflict: the full-file write still commits on the moved ref
//!   and both edits land;
//! - a full-file write that inserts a symbol re-ranks every later sibling; a sibling's edit to
//!   one of those makes the raw `commit` refuse with a `WriteConflict`, which the SGP pipeline's
//!   `auto_rebase` now resolves through `rebase_tx` (rank-only writes carry `HEAD` forward),
//!   while a symbol both sides really changed still fails as a conflict.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers abort on setup failure by design"
)]

use sace_adapter_md::MarkdownAdapter;
use sace_adapter_text::TextAdapter;
use sace_engine::{LanguageAdapter, MemoryStore, ObjectStore, RouterAdapter};
use sace_model::{Snapshot, SymbolVersion};
use sace_sgp::{SgpServer, ToolRequest};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

const GUIDE: &str = "# Guide\n\nIntro.\n\n## Alpha\n\nText alpha.\n\n## Beta\n\nText beta.\n\n## Gamma\n\nText gamma.\n";

struct Harness {
    server: SgpServer,
    store: MemoryStore,
    adapter: RouterAdapter,
}

impl Harness {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root: PathBuf = std::env::temp_dir().join(format!(
            "sace-write-file-shared-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/guide.md"), GUIDE).unwrap();
        std::fs::write(root.join("notes.txt"), "notes\n").unwrap();
        let adapter = RouterAdapter::new()
            .with(sace_adapter_md::LANGUAGE, Box::new(MarkdownAdapter::new()))
            .with_fallback("text", Box::new(TextAdapter::new()));
        let snap = adapter.import_repo(&root.to_string_lossy()).unwrap();
        Self {
            server: SgpServer::new(2, 64).with_repo_root(&root),
            store: MemoryStore::init_with_root(snap, "main").0,
            adapter,
        }
    }

    fn tool(&mut self, tool: &str, params: Value) -> (bool, Value) {
        let resp = self.server.handle(
            &mut self.store,
            &self.adapter,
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

    fn head(&self) -> Snapshot {
        let head = self.store.get_ref("main").unwrap();
        let commit = self.store.get_commit(&head).unwrap();
        self.store.get_snapshot(&commit.snapshot_id).unwrap()
    }

    fn symbol(&self, prefix: &str) -> SymbolVersion {
        self.head()
            .symbols
            .values()
            .find(|sv| sv.alive && sv.body.starts_with(prefix))
            .cloned()
            .unwrap_or_else(|| panic!("no symbol starting with {prefix:?}"))
    }

    fn projected_guide(&self) -> String {
        let snap = self.head();
        let cid = snap
            .containers
            .values()
            .find(|c| c.path_meta == "docs/guide.md")
            .unwrap()
            .container_id
            .clone();
        let projected = self.adapter.project_container(&snap, &cid).unwrap();
        projected.files.get("docs/guide.md").cloned().unwrap()
    }
}

fn overwrite(h: &mut Harness, tx: u64, content: &str) -> Value {
    h.ok(
        "write_file",
        json!({ "tx_id": tx, "path": "docs/guide.md", "content": content, "overwrite": true }),
    )
}

#[test]
fn overwriting_a_shared_file_reports_only_the_changed_symbols() {
    let mut h = Harness::new();
    let alpha = h.symbol("## Alpha");
    let tx = h.begin();
    let report = overwrite(
        &mut h,
        tx,
        &GUIDE.replace("Text alpha.", "Text alpha, edited."),
    );
    assert_eq!(report["staged"], true, "{report}");
    let advisories = report["advisories"].as_array().expect("advisories");
    assert_eq!(advisories.len(), 1, "{report}");
    let advisory = &advisories[0];
    assert_eq!(advisory["code"], "full_file_write_on_shared_container");
    assert_eq!(advisory["path"], "docs/guide.md");
    let in_file = advisory["symbols_in_file"].as_u64().unwrap();
    assert!(in_file > 1, "{advisory}");
    assert_eq!(
        advisory["changed_symbols"],
        json!([{"symbol_id": alpha.symbol_id, "name": alpha.display_name, "change": "updated"}]),
        "{advisory}"
    );
    assert_eq!(advisory["unchanged_symbols"].as_u64(), Some(in_file - 1));
    assert!(
        advisory["fix_hint"]
            .as_str()
            .is_some_and(|hint| hint.contains("replace_in_symbol"))
    );
    // Only the changed symbol is staged as a write.
    let staged: Vec<String> = h
        .server
        .commit_engine()
        .active_tx(tx)
        .unwrap()
        .writes
        .keys()
        .cloned()
        .collect();
    assert_eq!(staged, vec![alpha.symbol_id]);
}

#[test]
fn creating_a_file_or_a_no_op_overwrite_carries_no_advisory() {
    let mut h = Harness::new();
    let tx = h.begin();
    let created = h.ok(
        "write_file",
        json!({ "tx_id": tx, "path": "docs/new.md", "content": "# New\n\n## One\n\nx\n\n## Two\n\ny\n" }),
    );
    assert!(created.get("advisories").is_none(), "{created}");
    let same = overwrite(&mut h, tx, GUIDE);
    assert_eq!(same["no_op"], true, "{same}");
    assert!(same.get("advisories").is_none(), "{same}");
}

#[test]
fn a_full_file_write_commits_after_a_sibling_edited_another_symbol_of_the_file() {
    let mut h = Harness::new();
    let beta = h.symbol("## Beta");
    let writer = h.begin();
    let sibling = h.begin();
    // Both txs share the same base. `writer` rewrites the whole file but only Alpha differs.
    overwrite(
        &mut h,
        writer,
        &GUIDE.replace("Text alpha.", "Text alpha, edited."),
    );
    // `sibling` edits Beta with a symbol-targeted edit and commits first.
    h.ok(
        "replace_in_symbol",
        json!({ "tx_id": sibling, "symbol_id": beta.symbol_id, "old": "Text beta.", "new": "Text beta, edited." }),
    );
    h.ok("commit", json!({ "tx_id": sibling }));
    // The full-file write staged only Alpha, so it commits on the moved ref without a write
    // conflict and both edits land.
    let (ok, committed) = h.tool("commit", json!({ "tx_id": writer }));
    assert!(
        ok,
        "full-file write must commit on the moved ref: {committed}"
    );
    let guide = h.projected_guide();
    assert!(guide.contains("Text alpha, edited."), "{guide}");
    assert!(guide.contains("Text beta, edited."), "{guide}");
}

/// Two txs on one base: `writer` inserts `## Middle` before Beta with a full-file write (so Beta
/// and Gamma are staged as rank-only re-ranks); `sibling` edits Gamma and commits first.
fn insert_while_sibling_edits(h: &mut Harness, gamma_edit: &str) -> u64 {
    let gamma = h.symbol("## Gamma");
    let writer = h.begin();
    let sibling = h.begin();
    let report = overwrite(
        h,
        writer,
        &GUIDE
            .replace("## Beta", "## Middle\n\nNew.\n\n## Beta")
            .replace("Text gamma.", gamma_edit),
    );
    // Gamma is staged either as a rank-only re-rank or (when edited here too) as an update.
    let staged_gamma = ["reordered_symbols", "updated_symbols"].iter().any(|key| {
        report[*key]
            .as_array()
            .is_some_and(|ids| ids.iter().any(|id| id == &json!(gamma.symbol_id)))
    });
    assert!(staged_gamma, "{report}");
    h.ok(
        "replace_in_symbol",
        json!({ "tx_id": sibling, "symbol_id": gamma.symbol_id, "old": "Text gamma.", "new": "Text gamma, by sibling." }),
    );
    h.ok("commit", json!({ "tx_id": sibling }));
    writer
}

#[test]
fn sgp_auto_rebase_resolves_rank_only_conflicts_of_a_full_file_insert() {
    let mut h = Harness::new();
    let writer = insert_while_sibling_edits(&mut h, "Text gamma.");
    // The raw commit refuses: Gamma was re-ranked here and edited on HEAD.
    let (ok, refused) = h.tool("commit", json!({ "tx_id": writer }));
    assert!(!ok, "{refused}");
    assert_eq!(refused["code"], "WriteConflict", "{refused}");
    assert_eq!(refused["tx_alive"], true, "{refused}");
    // The SGP pipeline rebases (rank-only writes carry HEAD forward) and commits.
    let (ok, piped) = h.tool(
        "sgp",
        json!({ "tx": {"tx_id": writer}, "steps": [{"op": "commit"}] }),
    );
    assert!(ok, "{piped}");
    assert_eq!(
        piped["steps"][0]["result"]["auto_rebase_retries"], 1,
        "{piped}"
    );
    let guide = h.projected_guide();
    assert!(guide.contains("## Middle\n\nNew.\n\n## Beta"), "{guide}");
    assert!(guide.contains("Text gamma, by sibling."), "{guide}");
}

#[test]
fn sgp_auto_rebase_still_reports_a_symbol_both_sides_changed() {
    let mut h = Harness::new();
    let writer = insert_while_sibling_edits(&mut h, "Text gamma, by writer.");
    let (ok, piped) = h.tool(
        "sgp",
        json!({ "tx": {"tx_id": writer, "keep_tx_on_error": true}, "steps": [{"op": "commit"}] }),
    );
    assert!(!ok, "{piped}");
    assert_eq!(piped["error"]["code"], "conflict", "{piped}");
    assert!(
        piped["error"]["detail"]["fresh_symbols"]
            .to_string()
            .contains("Text gamma, by sibling."),
        "the commit's own refusal (with fresh symbols) is reported: {piped}"
    );
    assert_eq!(piped["tx_alive"], true, "{piped}");
    let guide = h.projected_guide();
    assert!(guide.contains("Text gamma, by sibling."), "{guide}");
    assert!(!guide.contains("## Middle"), "{guide}");
}

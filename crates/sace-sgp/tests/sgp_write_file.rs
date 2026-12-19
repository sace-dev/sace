//! `write_file` (#240) over an in-process `SgpServer` with the built-in config, Markdown and text
//! adapters: new files commit, project byte-exact and re-import to the same canonical ids; an
//! existing path fails closed without `overwrite`; `overwrite` stages only the changed symbols;
//! traversal, policy, stage-limit and parse failures leave the tx exactly as it was.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

use sace_adapter_config::ConfigAdapter;
use sace_adapter_md::MarkdownAdapter;
use sace_adapter_text::TextAdapter;
use sace_engine::{
    CompatClass, LanguageAdapter, MemoryStore, ObjectStore, RouterAdapter, SoundnessMode,
};
use sace_model::{
    CallerPolicyScope, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolVersion,
};
use sace_sgp::{SgpServer, ToolRequest};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const GUIDE: &str = "# Guide\n\nIntro.\n\n## Alpha\n\nText alpha.\n\n## Beta\n\nText beta.\n\n## Gamma\n\nText gamma.\n";

fn scratch(tag: &str, files: &[(&str, &str)]) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "sace-write-file-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    for (rel, text) in files {
        let path = dir.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    dir
}

fn router() -> RouterAdapter {
    RouterAdapter::new()
        .with("config", Box::new(ConfigAdapter::new()))
        .with(sace_adapter_md::LANGUAGE, Box::new(MarkdownAdapter::new()))
        .with_fallback("text", Box::new(TextAdapter::new()))
}

struct Harness {
    server: SgpServer,
    store: MemoryStore,
    adapter: RouterAdapter,
}

impl Harness {
    /// `docs/guide.md` has four sections; the policy test denies `protected/**` by caller scope.
    fn new(max_staged: usize) -> Self {
        Self::with_adapter(max_staged, router())
    }

    fn with_adapter(max_staged: usize, adapter: RouterAdapter) -> Self {
        let root = scratch(
            "repo",
            &[
                (
                    "sace.toml",
                    "[policy]\nprotected_paths = [\"protected/**\"]\n",
                ),
                ("protected/rules.txt", "rules\n"),
                ("docs/guide.md", GUIDE),
                ("notes.txt", "notes\n"),
            ],
        );
        let snap = adapter.import_repo(&root.to_string_lossy()).unwrap();
        Self {
            server: SgpServer::with_limits(3, 64, 8, max_staged).with_repo_root(&root),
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

    /// A refused call's result, after asserting its `code`.
    fn refused(&mut self, params: Value, code: &str) -> Value {
        let (ok, result) = self.tool("write_file", params);
        assert!(!ok, "write_file should fail with {code}: {result}");
        assert_eq!(result["code"], json!(code), "{result}");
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

    /// `(staged symbol ids, staged container ops)` of open tx `tx_id`.
    fn staged(&self, tx_id: u64) -> (BTreeSet<String>, usize) {
        let tx = self.server.commit_engine().active_tx(tx_id).unwrap();
        (
            tx.writes.keys().cloned().collect(),
            tx.container_writes.len() + tx.deleted_containers.len(),
        )
    }

    /// The live symbol of `path` whose body starts with `prefix`.
    fn symbol(&self, path: &str, prefix: &str) -> SymbolVersion {
        let snap = self.head();
        let cid = &container_at(&snap, path).container_id;
        snap.symbols
            .values()
            .find(|sv| sv.alive && &sv.container_id == cid && sv.body.starts_with(prefix))
            .cloned()
            .unwrap_or_else(|| panic!("no symbol of {path} starting with {prefix:?}"))
    }

    /// The committed bytes of `path`.
    fn projected(&self, path: &str) -> String {
        let snap = self.head();
        let cid = container_at(&snap, path).container_id.clone();
        let projected = self.adapter.project_container(&snap, &cid).unwrap();
        projected.files.get(path).cloned().unwrap()
    }

    /// Stage an unrelated edit of `notes.txt` (must survive every failed `write_file`).
    fn stage_unrelated_edit(&mut self, tx_id: u64) -> String {
        let notes = self.symbol("notes.txt", "notes");
        self.ok(
            "write_symbol",
            json!({ "tx_id": tx_id, "symbol_id": notes.symbol_id, "body": "notes, edited\n" }),
        );
        notes.symbol_id
    }
}

struct CountingTextAdapter {
    text: TextAdapter,
    calls: Arc<AtomicUsize>,
}

impl LanguageAdapter for CountingTextAdapter {
    fn language(&self) -> &str {
        self.text.language()
    }

    fn soundness_mode(&self) -> SoundnessMode {
        self.text.soundness_mode()
    }

    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        writes: &BTreeMap<String, SymbolVersion>,
    ) -> BTreeMap<String, SymbolVersion> {
        self.text.compute_derived_writes(snapshot, writes)
    }

    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        self.text.classify_compat(old, new)
    }

    fn impacted(&self, snapshot: &Snapshot, target: &String) -> BTreeSet<String> {
        self.text.impacted(snapshot, target)
    }

    fn validate_scoped(
        &self,
        _snapshot: &Snapshot,
        to_check: &BTreeSet<String>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Err(vec![Diagnostic {
            symbol_id: to_check.iter().next().unwrap().clone(),
            line: 1,
            message: "rejected by the counting adapter".into(),
            suggestion: None,
        }])
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &String,
    ) -> Result<ProjectedContainer, String> {
        self.text.project_container(snapshot, container_id)
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        self.text.import_repo(repo_root)
    }

    fn import_files(&self, repo_root: &str, paths: &[String]) -> Result<Snapshot, String> {
        self.text.import_files(repo_root, paths)
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        self.text.language_for_path(path)
    }
}

#[test]
fn write_file_defers_validation_to_commit_unless_requested() {
    let calls = Arc::new(AtomicUsize::new(0));
    let adapter = RouterAdapter::new().with_fallback(
        "text",
        Box::new(CountingTextAdapter {
            text: TextAdapter::new(),
            calls: Arc::clone(&calls),
        }),
    );
    let mut h = Harness::with_adapter(512, adapter);
    let tx = h.begin();
    let head = h.store.get_ref("main").unwrap();
    let staged = h.ok(
        "write_file",
        json!({ "tx_id": tx, "path": "new.txt", "content": "staged\n" }),
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert_eq!(staged["validated"], json!(false), "{staged}");
    assert_eq!(staged["advisory_diagnostics"], json!([]), "{staged}");
    assert!(staged["staged"].as_bool().unwrap(), "{staged}");

    let (ok, commit) = h.tool("commit", json!({ "tx_id": tx }));
    assert!(!ok, "{commit}");
    assert!(
        commit
            .to_string()
            .contains("rejected by the counting adapter"),
        "{commit}"
    );
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(h.store.get_ref("main").unwrap(), head);

    let inline = h.ok(
        "write_file",
        json!({
            "tx_id": tx, "path": "new.txt", "content": "updated\n",
            "overwrite": true, "validate": true
        }),
    );
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(inline["validated"], json!(true), "{inline}");
    assert_eq!(
        inline["advisory_diagnostics"][0]["message"],
        "rejected by the counting adapter"
    );

    // Multi-symbol file with `validate: false` skips validation; `validate: true` runs it once
    // (not once per symbol).
    let md_calls = Arc::new(AtomicUsize::new(0));
    let md_adapter = RouterAdapter::new()
        .with(
            "markdown",
            Box::new(CountingInnerAdapter {
                inner: MarkdownAdapter::new(),
                calls: Arc::clone(&md_calls),
            }),
        )
        .with_fallback("text", Box::new(TextAdapter::new()));
    let mut hm = Harness::with_adapter(512, md_adapter);
    let md_tx = hm.begin();
    let multi_deferred = hm.ok(
        "write_file",
        json!({
            "tx_id": md_tx,
            "path": "docs/multi.md",
            "content": "# One\n\nA.\n\n## Two\n\nB.\n\n## Three\n\nC.\n",
        }),
    );
    assert_eq!(
        ids(&multi_deferred["created_symbols"]).len(),
        3,
        "{multi_deferred}"
    );
    assert_eq!(md_calls.load(Ordering::Relaxed), 0);
    let multi_inline = hm.ok(
        "write_file",
        json!({
            "tx_id": md_tx,
            "path": "docs/multi.md",
            "content": "# One\n\nA2.\n\n## Two\n\nB2.\n\n## Three\n\nC2.\n",
            "overwrite": true,
            "validate": true,
        }),
    );
    assert_eq!(
        ids(&multi_inline["updated_symbols"]).len(),
        3,
        "{multi_inline}"
    );
    assert_eq!(md_calls.load(Ordering::Relaxed), 1);
    assert_eq!(multi_inline["validated"], json!(true), "{multi_inline}");

    // Non-boolean `validate` parameter fails closed as `invalid_params`.
    h.refused(
        json!({ "tx_id": tx, "path": "bad.txt", "content": "x\n", "validate": "yes" }),
        "invalid_params",
    );
}

struct CountingInnerAdapter<A> {
    inner: A,
    calls: Arc<AtomicUsize>,
}

impl<A: LanguageAdapter> LanguageAdapter for CountingInnerAdapter<A> {
    fn language(&self) -> &str {
        self.inner.language()
    }

    fn soundness_mode(&self) -> SoundnessMode {
        self.inner.soundness_mode()
    }

    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        writes: &BTreeMap<String, SymbolVersion>,
    ) -> BTreeMap<String, SymbolVersion> {
        self.inner.compute_derived_writes(snapshot, writes)
    }

    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        self.inner.classify_compat(old, new)
    }

    fn impacted(&self, snapshot: &Snapshot, target: &String) -> BTreeSet<String> {
        self.inner.impacted(snapshot, target)
    }

    fn validate_scoped(
        &self,
        _snapshot: &Snapshot,
        _to_check: &BTreeSet<String>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &String,
    ) -> Result<ProjectedContainer, String> {
        self.inner.project_container(snapshot, container_id)
    }

    fn analyze_symbol(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<sace_model::DependencyEdge>, Contract), String> {
        self.inner.analyze_symbol(overlay_snapshot, symbol)
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        self.inner.import_repo(repo_root)
    }

    fn import_files(&self, repo_root: &str, paths: &[String]) -> Result<Snapshot, String> {
        self.inner.import_files(repo_root, paths)
    }

    fn language_for_path(&self, path: &str) -> Option<String> {
        self.inner.language_for_path(path)
    }
}

fn container_at<'a>(snap: &'a Snapshot, path: &str) -> &'a sace_model::Container {
    snap.containers
        .values()
        .find(|c| c.path_meta == path)
        .unwrap_or_else(|| panic!("no container at {path}"))
}

fn ids(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect()
}

/// Import `files` from a fresh root with `adapter`.
fn reimport(adapter: &RouterAdapter, files: &[(&str, &str)]) -> Snapshot {
    let root = scratch("reimport", files);
    let paths: Vec<String> = files.iter().map(|(p, _)| (*p).to_string()).collect();
    adapter
        .import_files(&root.to_string_lossy(), &paths)
        .unwrap()
}

fn live_ids(snap: &Snapshot, path: &str) -> Vec<(u64, String, String, String)> {
    let cid = &container_at(snap, path).container_id;
    let mut out: Vec<_> = snap
        .symbols
        .values()
        .filter(|sv| sv.alive && &sv.container_id == cid)
        .map(|sv| {
            (
                sv.order_rank,
                sv.symbol_id.clone(),
                sv.kind.clone(),
                sv.display_name.clone(),
            )
        })
        .collect();
    out.sort();
    out
}

#[test]
fn new_files_commit_project_byte_exact_and_reimport_to_the_same_ids() {
    let mut h = Harness::new(512);
    let tx = h.begin();
    let text = "hello\nworld\n";
    let md = "# Title\n\nBody.\n\n## Part\n\nMore text.\n";
    let r = h.ok(
        "write_file",
        json!({ "tx_id": tx, "path": "notes/new.txt", "content": text }),
    );
    assert_eq!(r["ok"], json!(true), "{r}");
    assert_eq!(r["overwritten"], json!(false), "{r}");
    assert_eq!(r["language"], json!("text"), "{r}");
    assert_eq!(ids(&r["created_symbols"]).len(), 1, "{r}");
    let md_reply = h.ok(
        "write_file",
        json!({ "tx_id": tx, "path": "./docs/new.md", "content": md }),
    );
    assert_eq!(md_reply["path"], json!("docs/new.md"), "{md_reply}");
    assert_eq!(md_reply["language"], json!("markdown"), "{md_reply}");
    let symbols = md_reply["symbols"].as_array().unwrap();
    assert_eq!(symbols.len(), 2, "{md_reply}");
    assert!(
        symbols
            .iter()
            .all(|s| s["symbol_id"].is_string() && s["name"].is_string())
    );
    assert_eq!(
        ids(&md_reply["created_symbols"]),
        symbols
            .iter()
            .map(|s| s["symbol_id"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    );
    h.ok("commit", json!({ "tx_id": tx }));

    assert_eq!(h.projected("notes/new.txt"), text);
    assert_eq!(h.projected("docs/new.md"), md);
    let head = h.head();
    let fresh = reimport(&h.adapter, &[("notes/new.txt", text), ("docs/new.md", md)]);
    for path in ["notes/new.txt", "docs/new.md"] {
        let (committed, imported) = (container_at(&head, path), container_at(&fresh, path));
        assert_eq!(committed.container_id, imported.container_id, "{path}");
        assert_eq!(committed.language, imported.language, "{path}");
        assert_eq!(committed.kind, imported.kind, "{path}");
        assert_eq!(
            committed.external_imports, imported.external_imports,
            "{path}"
        );
        assert_eq!(live_ids(&head, path), live_ids(&fresh, path), "{path}");
    }
}

#[test]
fn an_existing_path_without_overwrite_fails_closed_and_stages_nothing() {
    let mut h = Harness::new(512);
    let tx = h.begin();
    for overwrite in [json!(false), Value::Null] {
        let mut params = json!({ "tx_id": tx, "path": "docs/guide.md", "content": "# Other\n" });
        if !overwrite.is_null() {
            params["overwrite"] = overwrite;
        }
        let r = h.refused(params, "container_exists");
        assert!(
            r["fix_hint"].as_str().unwrap().contains("overwrite: true"),
            "{r}"
        );
    }
    assert_eq!(h.staged(tx), (BTreeSet::new(), 0));
}

#[test]
fn overwrite_stages_only_changed_added_and_removed_symbols() {
    let mut h = Harness::new(512);
    let guide = h.symbol("docs/guide.md", "# Guide");
    let alpha = h.symbol("docs/guide.md", "## Alpha");
    let beta = h.symbol("docs/guide.md", "## Beta");
    let gamma = h.symbol("docs/guide.md", "## Gamma");
    let content = "# Guide\n\nIntro.\n\n## Alpha\n\nText alpha.\n\n## Beta\n\nText beta, rewritten.\n\n## Delta\n\nText delta.\n";
    let tx = h.begin();
    let r = h.ok(
        "write_file",
        json!({ "tx_id": tx, "path": "docs/guide.md", "content": content, "overwrite": true }),
    );
    assert_eq!(r["overwritten"], json!(true), "{r}");
    assert_eq!(r["staged"], json!(true), "{r}");
    assert_eq!(r["no_op"], json!(false), "{r}");
    assert_eq!(ids(&r["updated_symbols"]), [beta.symbol_id.as_str()], "{r}");
    assert_eq!(
        ids(&r["deleted_symbols"]),
        [gamma.symbol_id.as_str()],
        "{r}"
    );
    assert_eq!(
        ids(&r["unchanged_symbols"]),
        [guide.symbol_id.clone(), alpha.symbol_id.clone()],
        "{r}"
    );
    assert!(ids(&r["reordered_symbols"]).is_empty(), "{r}");
    let created = ids(&r["created_symbols"]);
    assert_eq!(created.len(), 1, "{r}");

    // Untouched sections are NOT in the tx: they keep symbol-level MVCC.
    let (staged, container_ops) = h.staged(tx);
    let expected: BTreeSet<String> = [&beta.symbol_id, &gamma.symbol_id, &created[0]]
        .into_iter()
        .cloned()
        .collect();
    assert_eq!(staged, expected);
    assert_eq!(container_ops, 0);

    h.ok("commit", json!({ "tx_id": tx }));
    assert_eq!(h.projected("docs/guide.md"), content);
    for before in [&guide, &alpha] {
        let after = h.symbol("docs/guide.md", &before.body);
        assert_eq!(after.symbol_id, before.symbol_id);
        assert_eq!(after.sym_ver, before.sym_ver, "{}", before.symbol_id);
        assert_eq!(
            after.last_commit, before.last_commit,
            "{}",
            before.symbol_id
        );
    }
    let rewritten = h.symbol("docs/guide.md", "## Beta");
    assert_eq!(rewritten.symbol_id, beta.symbol_id);
    assert_ne!(rewritten.last_commit, beta.last_commit);
    // The overwritten file re-imports to exactly the committed ids.
    let fresh = reimport(&h.adapter, &[("docs/guide.md", content)]);
    assert_eq!(
        live_ids(&h.head(), "docs/guide.md"),
        live_ids(&fresh, "docs/guide.md")
    );
}

#[test]
fn identical_overwrite_stages_nothing() {
    let mut h = Harness::new(512);
    let tx = h.begin();
    let r = h.ok(
        "write_file",
        json!({ "tx_id": tx, "path": "docs/guide.md", "content": GUIDE, "overwrite": true }),
    );
    assert_eq!(ids(&r["unchanged_symbols"]).len(), 4, "{r}");
    // #260: a write that changes nothing says so instead of `staged: true` + empty commit.
    assert_eq!(r["staged"], json!(false), "{r}");
    assert_eq!(r["no_op"], json!(true), "{r}");
    assert_eq!(h.staged(tx), (BTreeSet::new(), 0));
}

#[test]
fn path_traversal_and_absolute_paths_fail_closed() {
    let mut h = Harness::new(512);
    let tx = h.begin();
    for path in [
        "../escape.txt",
        "docs/../../escape.txt",
        "/etc/escape.txt",
        "",
    ] {
        h.refused(
            json!({ "tx_id": tx, "path": path, "content": "x\n" }),
            "invalid_path",
        );
    }
    h.refused(json!({ "tx_id": tx, "path": "a.txt" }), "invalid_params");
    h.refused(
        json!({ "tx_id": 9_999, "path": "a.txt", "content": "x\n" }),
        "tx_not_found",
    );
    assert_eq!(h.staged(tx), (BTreeSet::new(), 0));
}

#[test]
fn a_policy_denial_restores_the_tx_exactly() {
    let mut h = Harness::new(512);
    let tx = h.begin();
    let notes = h.stage_unrelated_edit(tx);
    h.server.set_caller_policy_scope(CallerPolicyScope {
        agent_id: "test-actor".into(),
        allow_paths: vec!["**".into()],
        deny_paths: vec!["protected/**".into()],
        ..CallerPolicyScope::default()
    });
    let r = h.refused(
        json!({ "tx_id": tx, "path": "protected/new.txt", "content": "new rules\n" }),
        "policy_denied",
    );
    assert_eq!(r["error_code"], json!("POLICY_DENIED"), "{r}");
    let r = h.refused(
        json!({ "tx_id": tx, "path": "protected/rules.txt", "content": "changed\n", "overwrite": true }),
        "policy_denied",
    );
    assert_eq!(r["error_code"], json!("POLICY_DENIED"), "{r}");
    assert_eq!(h.staged(tx), (BTreeSet::from([notes]), 0));
}

#[test]
fn a_failure_after_the_container_is_staged_rolls_back_every_write() {
    // Limit 3: the unrelated edit + the container + one section fit, the second section does not.
    let mut h = Harness::new(3);
    let tx = h.begin();
    let notes = h.stage_unrelated_edit(tx);
    h.refused(
        json!({ "tx_id": tx, "path": "docs/big.md", "content": "# One\n\nA.\n\n## Two\n\nB.\n\n## Three\n\nC.\n" }),
        "stage_limit",
    );
    assert_eq!(h.staged(tx), (BTreeSet::from([notes]), 0));
}

#[test]
fn unparseable_or_skipped_content_fails_closed() {
    let mut h = Harness::new(512);
    let tx = h.begin();
    let notes = h.stage_unrelated_edit(tx);
    // A NUL byte (the text adapter skips binary files) and a path no adapter claims.
    for (path, content) in [
        ("data/blob.txt", "binary\0data\n"),
        ("data/blob.zzq", "x\n"),
    ] {
        h.refused(
            json!({ "tx_id": tx, "path": path, "content": content }),
            "parse_failed",
        );
    }
    assert_eq!(h.staged(tx), (BTreeSet::from([notes]), 0));
}

#[test]
fn overwrite_with_renamed_middle_symbol_preserves_caller_member_order() {
    let mut h = Harness::new(512);
    let guide = h.symbol("docs/guide.md", "# Guide");
    let alpha = h.symbol("docs/guide.md", "## Alpha");
    let beta = h.symbol("docs/guide.md", "## Beta");
    let gamma = h.symbol("docs/guide.md", "## Gamma");
    let content = "# Guide\n\nIntro.\n\n## Alpha\n\nText alpha.\n\n## BetaRenamed\n\nText beta.\n\n## Gamma\n\nText gamma.\n";
    let tx = h.begin();
    let r = h.ok(
        "write_file",
        json!({ "tx_id": tx, "path": "docs/guide.md", "content": content, "overwrite": true }),
    );
    let created = ids(&r["created_symbols"]);
    assert_eq!(created.len(), 1, "{r}");
    assert_eq!(ids(&r["deleted_symbols"]), [beta.symbol_id.as_str()], "{r}");
    assert_eq!(
        ids(&r["unchanged_symbols"]),
        [guide.symbol_id.clone(), alpha.symbol_id.clone()],
        "{r}"
    );
    assert_eq!(
        ids(&r["reordered_symbols"]),
        [gamma.symbol_id.as_str()],
        "{r}"
    );

    h.ok("commit", json!({ "tx_id": tx }));
    let head = h.head();
    let members = &container_at(&head, "docs/guide.md").members;
    assert_eq!(
        members,
        &vec![
            guide.symbol_id.clone(),
            alpha.symbol_id.clone(),
            created[0].clone(),
            gamma.symbol_id.clone(),
        ],
        "renamed middle symbol must stay in its exact written slot instead of moving to EOF"
    );
    assert_eq!(h.projected("docs/guide.md"), content);
    let fresh = reimport(&h.adapter, &[("docs/guide.md", content)]);
    assert_eq!(
        live_ids(&head, "docs/guide.md"),
        live_ids(&fresh, "docs/guide.md")
    );
}

#[test]
fn overwrite_reordering_existing_symbols_updates_container_members() {
    let mut h = Harness::new(512);
    let guide = h.symbol("docs/guide.md", "# Guide");
    let alpha = h.symbol("docs/guide.md", "## Alpha");
    let beta = h.symbol("docs/guide.md", "## Beta");
    let gamma = h.symbol("docs/guide.md", "## Gamma");

    // 1. Pure swap of Alpha and Beta (zero additions/deletions).
    let swapped = "# Guide\n\nIntro.\n\n## Beta\n\nText beta.\n\n## Alpha\n\nText alpha.\n\n## Gamma\n\nText gamma.\n";
    let tx = h.begin();
    h.ok(
        "write_file",
        json!({ "tx_id": tx, "path": "docs/guide.md", "content": swapped, "overwrite": true }),
    );
    h.ok("commit", json!({ "tx_id": tx }));
    assert_eq!(
        container_at(&h.head(), "docs/guide.md").members,
        vec![
            guide.symbol_id.clone(),
            beta.symbol_id.clone(),
            alpha.symbol_id.clone(),
            gamma.symbol_id.clone(),
        ]
    );

    // 2. Delete Beta and move Gamma before Alpha (Alpha keeps numeric rank 2, Gamma moves 3 -> 1).
    let deleted_and_reordered =
        "# Guide\n\nIntro.\n\n## Gamma\n\nText gamma.\n\n## Alpha\n\nText alpha.\n";
    let tx2 = h.begin();
    h.ok(
        "write_file",
        json!({
            "tx_id": tx2,
            "path": "docs/guide.md",
            "content": deleted_and_reordered,
            "overwrite": true,
        }),
    );
    h.ok("commit", json!({ "tx_id": tx2 }));
    assert_eq!(
        container_at(&h.head(), "docs/guide.md").members,
        vec![guide.symbol_id, gamma.symbol_id, alpha.symbol_id,]
    );
    assert_eq!(h.projected("docs/guide.md"), deleted_and_reordered);
}

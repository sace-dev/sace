//! `write_file` and `create_symbol` derive importer ids through
//! `LanguageAdapter::parse_in_memory` (no scratch-directory round trip) for an in-process
//! adapter, and still fall back to a scratch-root `import_files` for an adapter that reports it
//! needs files on disk (an external sidecar).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

use sace_adapter_config::ConfigAdapter;
use sace_engine::{
    CompatClass, InMemoryParseError, LanguageAdapter, MemoryStore, ObjectStore, ParsedSymbol,
    SoundnessMode, SymbolAnalysis,
};
use sace_model::{
    ContainerId, Contract, DependencyEdge, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};
use sace_sgp::{SgpServer, ToolRequest};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

const SETTINGS: &str = "[alpha]\nx = 1\n";

/// How the wrapped config adapter may parse a single file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// `parse_in_memory` works; `import_files` fails (so any disk round trip is caught).
    MemoryOnly,
    /// `parse_in_memory` keeps the `RequiresDisk` default; `import_files` works.
    DiskOnly,
}

/// The config adapter with one parse path removed, counting both.
struct Probe {
    inner: ConfigAdapter,
    mode: Mode,
    disk_imports: AtomicUsize,
    memory_parses: AtomicUsize,
}

impl Probe {
    fn new(mode: Mode) -> Self {
        Self {
            inner: ConfigAdapter::new(),
            mode,
            disk_imports: AtomicUsize::new(0),
            memory_parses: AtomicUsize::new(0),
        }
    }
}

impl LanguageAdapter for Probe {
    fn language(&self) -> &str {
        self.inner.language()
    }
    fn soundness_mode(&self) -> SoundnessMode {
        self.inner.soundness_mode()
    }
    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        self.inner.compute_derived_writes(snapshot, writes)
    }
    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        self.inner.classify_compat(old, new)
    }
    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        self.inner.impacted(snapshot, target)
    }
    fn validate_scoped(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        self.inner.validate_scoped(snapshot, to_check)
    }
    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        self.inner.project_container(snapshot, container_id)
    }
    fn analyze_symbol(
        &self,
        snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        self.inner.analyze_symbol(snapshot, symbol)
    }
    fn analyze_symbol_with_doc(
        &self,
        snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        self.inner.analyze_symbol_with_doc(snapshot, symbol)
    }
    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        self.inner.parse_symbol(body)
    }
    fn parse_symbol_in_language(&self, language: &str, body: &str) -> Result<ParsedSymbol, String> {
        self.inner.parse_symbol_in_language(language, body)
    }
    fn language_for_path(&self, path: &str) -> Option<String> {
        self.inner.language_for_path(path)
    }
    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        self.inner.import_repo(repo_root)
    }
    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        self.disk_imports.fetch_add(1, Ordering::SeqCst);
        match self.mode {
            Mode::MemoryOnly => Err("disk import is forbidden for this adapter".into()),
            Mode::DiskOnly => self.inner.import_files(repo_root, rel_paths),
        }
    }
    fn parse_in_memory(&self, path: &str, content: &str) -> Result<Snapshot, InMemoryParseError> {
        self.memory_parses.fetch_add(1, Ordering::SeqCst);
        match self.mode {
            Mode::MemoryOnly => self.inner.parse_in_memory(path, content),
            Mode::DiskOnly => Err(InMemoryParseError::RequiresDisk),
        }
    }
    fn is_public(&self, symbol: &SymbolVersion) -> bool {
        self.inner.is_public(symbol)
    }
}

fn scratch(tag: &str, files: &[(&str, &str)]) -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "sace-parse-in-memory-{tag}-{}-{}",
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

/// What a Git sync of `files` would import: the ground truth for every authored id.
fn reimport(files: &[(&str, &str)]) -> Snapshot {
    let root = scratch("truth", files);
    let paths: Vec<String> = files.iter().map(|(p, _)| (*p).to_string()).collect();
    ConfigAdapter::new()
        .import_files(&root.to_string_lossy(), &paths)
        .unwrap()
}

/// `(container id, live (symbol id, name) pairs)` of `path` in `snap`.
fn ids_at(snap: &Snapshot, path: &str) -> (String, BTreeSet<(String, String)>) {
    let container = snap
        .containers
        .values()
        .find(|c| c.path_meta == path)
        .unwrap_or_else(|| panic!("no container at {path}"));
    let symbols = snap
        .symbols
        .values()
        .filter(|sv| sv.alive && sv.container_id == container.container_id)
        .map(|sv| (sv.symbol_id.clone(), sv.display_name.clone()))
        .collect();
    (container.container_id.clone(), symbols)
}

struct Harness {
    server: SgpServer,
    store: MemoryStore,
    adapter: Probe,
}

impl Harness {
    fn new(mode: Mode) -> Self {
        let root = scratch("repo", &[("settings.toml", SETTINGS)]);
        let snap = ConfigAdapter::new()
            .import_repo(&root.to_string_lossy())
            .unwrap();
        Self {
            server: SgpServer::new(3, 64).with_repo_root(&root),
            store: MemoryStore::init_with_root(snap, "main").0,
            adapter: Probe::new(mode),
        }
    }

    fn ok(&mut self, tool: &str, params: Value) -> Value {
        let resp = self.server.handle(
            &mut self.store,
            &self.adapter,
            &ToolRequest {
                session_id: "agent".into(),
                tool: tool.into(),
                params,
            },
        );
        assert!(resp.ok, "{tool} failed: {}", resp.result);
        resp.result
    }

    fn head(&self) -> Snapshot {
        let head = self.store.get_ref("main").unwrap();
        let commit = self.store.get_commit(&head).unwrap();
        self.store.get_snapshot(&commit.snapshot_id).unwrap()
    }

    /// `write_file` a new `fresh.toml`, `create_container` `created.toml`, `create_symbol` a
    /// table in it and in the existing `settings.toml`, commit; returns the committed head after
    /// checking the written file's ids against a Git-sync re-import of it.
    fn author(&mut self) -> Snapshot {
        let tx = self.ok("begin_tx", json!({}))["tx_id"].as_u64().unwrap();
        let fresh = "[one]\na = 1\n\n[two]\nb = 2\n";
        self.ok(
            "write_file",
            json!({ "tx_id": tx, "path": "fresh.toml", "content": fresh }),
        );
        self.ok(
            "create_container",
            json!({ "tx_id": tx, "path": "created.toml" }),
        );
        for path in ["settings.toml", "created.toml"] {
            self.ok(
                "create_symbol",
                json!({
                    "tx_id": tx, "path": path, "display_name": "[beta]",
                    "body": "[beta]\ny = 2\n",
                }),
            );
        }
        self.ok("commit", json!({ "tx_id": tx }));
        let head = self.head();
        let truth = reimport(&[("fresh.toml", fresh), ("created.toml", "")]);
        assert_eq!(
            ids_at(&head, "fresh.toml"),
            ids_at(&truth, "fresh.toml"),
            "write_file ids"
        );
        assert_eq!(
            ids_at(&head, "created.toml").0,
            ids_at(&truth, "created.toml").0,
            "create_container id"
        );
        head
    }
}

/// An in-process adapter never touches disk: every importer id comes from `parse_in_memory`
/// (its `import_files` would fail the whole authoring flow).
#[test]
fn in_process_adapters_author_through_parse_in_memory_only() {
    let mut h = Harness::new(Mode::MemoryOnly);
    h.author();
    assert_eq!(h.adapter.disk_imports.load(Ordering::SeqCst), 0);
    assert!(h.adapter.memory_parses.load(Ordering::SeqCst) >= 3);
}

/// An adapter that needs files on disk (a sidecar) keeps the scratch-root `import_files` path.
#[test]
fn disk_only_adapters_fall_back_to_a_scratch_import() {
    let mut h = Harness::new(Mode::DiskOnly);
    h.author();
    assert!(h.adapter.disk_imports.load(Ordering::SeqCst) >= 3);
}

/// Both paths author exactly the same containers and symbols.
#[test]
fn in_memory_and_disk_parses_author_identical_ids() {
    let memory = Harness::new(Mode::MemoryOnly).author();
    let disk = Harness::new(Mode::DiskOnly).author();
    for path in ["fresh.toml", "settings.toml", "created.toml"] {
        assert_eq!(ids_at(&memory, path), ids_at(&disk, path), "{path}");
    }
}

//! Issue #64: one [`SharedDepCache`] serves every `SgpServer` holding it (a host's pooled
//! readers and its stateful server), so a repo keeps ONE open dependency index instead of one
//! per idle reader, while a standalone server keeps its private cache.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

use sace_engine::{CompatClass, LanguageAdapter, MemoryStore, SoundnessMode};
use sace_model::{
    ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId, SymbolVersion,
};
use sace_sgp::{SgpServer, SharedDepCache, ToolRequest};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// Minimal adapter: the repo graph is empty, only dependency hits matter here.
struct NoopAdapter;

impl LanguageAdapter for NoopAdapter {
    fn language(&self) -> &'static str {
        "mock"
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
        CompatClass::Identical
    }
    fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }
    fn validate_scoped(
        &self,
        _overlay: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
    fn project_container(
        &self,
        _snapshot: &Snapshot,
        _container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("no projection".into())
    }
}

/// An empty repo with a `main` ref.
fn empty_store() -> MemoryStore {
    MemoryStore::init_with_root(
        Snapshot::from_maps(BTreeMap::new(), BTreeMap::new()),
        "main",
    )
    .0
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace-shared-deps-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// A repo root with one npm lockfile and one typed dependency.
fn repo_with_deps(root: &Path) {
    write(root, "package-lock.json", "{\"lockfileVersion\": 3}");
    write(
        root,
        "node_modules/@types/demo/index.d.ts",
        "export declare function sharedHelper(x: number): string;\n",
    );
}

fn search(server: &mut SgpServer, store: &mut MemoryStore) -> Value {
    let resp = server.handle(
        store,
        &NoopAdapter,
        &ToolRequest {
            session_id: "s".into(),
            tool: "search_symbols".into(),
            params: json!({ "query": "sharedHelper", "include_deps": true }),
        },
    );
    assert!(resp.ok, "{}", resp.result);
    resp.result
}

#[test]
fn servers_sharing_one_dep_cache_open_one_index() {
    let dir = scratch("one-index");
    let root = dir.join("repo");
    repo_with_deps(&root);
    let cache = SharedDepCache::new();
    let server = |cache: &SharedDepCache| {
        SgpServer::new(1, 20)
            .with_repo_root(&root)
            .with_dep_cache_dir(dir.join("cache"))
            .with_shared_dep_cache(cache.clone())
    };
    let (mut first, mut second) = (server(&cache), server(&cache));
    assert!(first.dep_cache().ptr_eq(&cache) && second.dep_cache().ptr_eq(&cache));
    assert!(!cache.is_open());

    let mut store = empty_store();
    let built = search(&mut first, &mut store);
    assert_eq!(built["deps"]["available"], json!(true), "{built}");
    assert_eq!(built["deps"]["match_count"], json!(1), "{built}");
    assert!(cache.is_open());

    // The second server reuses the index the first one opened (no re-open, no re-index).
    let reused = search(&mut second, &mut store);
    assert_eq!(reused["deps"]["cache_hit"], json!(true), "{reused}");
    assert_eq!(reused["deps"]["db_path"], built["deps"]["db_path"]);
    assert_eq!(reused["deps"]["match_count"], json!(1), "{reused}");

    // Concurrent queries through the shared cache from many threads all succeed.
    std::thread::scope(|scope| {
        for _ in 0..8 {
            let mut reader = server(&cache);
            scope.spawn(move || {
                let mut store = empty_store();
                let hit = search(&mut reader, &mut store);
                assert_eq!(hit["deps"]["match_count"], json!(1), "{hit}");
            });
        }
    });
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_standalone_server_keeps_a_private_dep_cache() {
    let a = SgpServer::new(1, 20);
    let b = SgpServer::new(1, 20);
    assert!(!a.dep_cache().ptr_eq(b.dep_cache()));
    let shared = SharedDepCache::new();
    let c = SgpServer::new(1, 20).with_shared_dep_cache(shared.clone());
    assert!(c.dep_cache().ptr_eq(&shared));
    assert!(!a.dep_cache().ptr_eq(&shared));
}

/// The shared cache is usable from many threads (it is the `Send + Sync` handle a host clones
/// into every pooled reader).
#[test]
fn shared_dep_cache_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SharedDepCache>();
}

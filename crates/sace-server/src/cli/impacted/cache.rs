//! Cached symbol graph for `sace impacted-tests` (`.sace/impact.db`, `.sace/impact.json`,
//! and `.sace/impact.lock`).

use super::super::{Result, detection, home};
use super::git;
use crate::registry::spawn_adapters_with_layout;
use crate::repo_layout::RepoLayout;
use sace_engine::ObjectStore;
use sace_model::{ContainerId, SymbolId};
use sace_store_sqlite::SqliteStore;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Cache layout version: bump when the cached graph or state changes shape.
const CACHE_VERSION: u32 = 1;

/// Scratch directory (inside the checkout) holding the cached graph.
pub(super) const CACHE_DIR: &str = ".sace";

const BASE_REF: &str = "base";
const WORKTREE_REF: &str = "wt";
const AGENT: &str = "sace-impacted-tests";

/// `SQLite` page-cache cap for the cache store.
const STORE_CACHE_CAP: usize = 4096;

/// The cached graph at the working tree, with the seeds of its changes.
pub(super) struct Graph {
    pub(super) store: SqliteStore,
    pub(super) snapshot_id: String,
    pub(super) seeds: BTreeSet<SymbolId>,
    pub(super) seed_containers: BTreeSet<ContainerId>,
    /// `cold` (base imported), `synced` (changed files re-imported) or `hit` (nothing to do).
    pub(super) cache: &'static str,
    /// `.sace/impact.lock`, held (exclusively) while this graph is alive.
    _lock: fs::File,
}

/// `.sace/impact.json`: what the cached refs were built from.
#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct CacheState {
    version: u32,
    /// Adapter commands plus the size / mtime of their programs.
    adapters: String,
    base_sha: String,
    /// `(path, blob hash)` of every changed file `wt` holds (`-`: deleted).
    fingerprint: Vec<(String, String)>,
    pub(super) seeds: BTreeSet<SymbolId>,
    pub(super) seed_containers: BTreeSet<ContainerId>,
}

impl Graph {
    pub(super) fn load(
        root: &Path,
        merge_base: &str,
        changes: &sace_engine::slice::GitChanges,
        rebuild: bool,
    ) -> Result<Self> {
        let dir = root.join(CACHE_DIR);
        fs::create_dir_all(&dir)?;
        let lock = lock_cache(&dir)?;
        // Self-ignoring, so the cache never shows up as untracked even without a `.gitignore`.
        let ignore = dir.join(".gitignore");
        if !ignore.is_file() {
            write_atomic(&ignore, b"*\n")?;
        }
        // With the lock held no other run owns a scratch tree: any left is a killed run's.
        sweep_scratch_trees(&dir)?;
        let adapters = adapter_specs(root)?;
        let signature = adapter_signature(&adapters);
        let state_path = dir.join("impact.json");
        let mut state: CacheState = fs::read(&state_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let db = dir.join("impact.db");
        let fresh = rebuild
            || state.version != CACHE_VERSION
            || state.adapters != signature
            || state.base_sha != merge_base;
        let mut cache = "hit";
        if fresh {
            remove_db(&db)?;
            state = CacheState {
                version: CACHE_VERSION,
                adapters: signature,
                base_sha: merge_base.to_owned(),
                ..CacheState::default()
            };
        }
        let mut store = SqliteStore::open(&db, STORE_CACHE_CAP)?;
        if store.get_ref(BASE_REF).is_err() {
            import_base(&mut store, &adapters, root, merge_base)?;
            cache = "cold";
            state.fingerprint.clear();
        }
        let fingerprint = fingerprint(root, changes)?;
        if state.fingerprint != fingerprint || store.get_ref(WORKTREE_REF).is_err() {
            if cache == "hit" {
                cache = "synced";
            }
            let layout = RepoLayout::for_import(root)?;
            let adapter = spawn_adapters_with_layout(&adapters, Some(root), &layout)?;
            // `wt` is rebuilt from `base` every time, so it always holds exactly base + changes.
            let _ = store.delete_ref(WORKTREE_REF);
            let report = sace_git::sync_from_git_with_options(
                &mut store,
                adapter.as_ref(),
                root,
                merge_base,
                None,
                WORKTREE_REF,
                Some(BASE_REF),
                sace_git::SyncOptions {
                    allow_clobber: true,
                },
            )?;
            let base = store.get_commit(&store.get_ref(BASE_REF)?)?.snapshot_id;
            state.seed_containers =
                import_changed_containers(&store, &base, &report.snapshot_id, changes)?;
            state.seeds = report.symbols_written;
            state.fingerprint = fingerprint;
            write_atomic(&state_path, &serde_json::to_vec_pretty(&state)?)?;
        } else if cache != "hit" {
            write_atomic(&state_path, &serde_json::to_vec_pretty(&state)?)?;
        }
        let snapshot_id = store.get_commit(&store.get_ref(WORKTREE_REF)?)?.snapshot_id;
        Ok(Self {
            store,
            snapshot_id,
            seeds: state.seeds,
            seed_containers: state.seed_containers,
            cache,
            _lock: lock,
        })
    }

    /// Whether the graph holds a container for repo-relative `path`.
    pub(super) fn holds(&self, path: &str) -> Result<bool> {
        Ok(self
            .store
            .find_container_by_path_in_snapshot(&self.snapshot_id, path)?
            .is_some())
    }
}

/// Remove the cache database, its test-cache sidecar, and their `SQLite` side files.
fn remove_db(db: &Path) -> Result<()> {
    let sidecar = sace_store_sqlite::sidecar_path_for(db);
    for base in [db, sidecar.as_path()] {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut name = base.as_os_str().to_os_string();
            name.push(suffix);
            match fs::remove_file(PathBuf::from(name)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(())
}

/// Take the cache's advisory lock `dir/impact.lock` (waiting for a concurrent run in the same
/// checkout to finish with the cache); it is released when the returned file is dropped.
pub(super) fn lock_cache(dir: &Path) -> Result<fs::File> {
    let path = dir.join("impact.lock");
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            eprintln!(
                "sace impacted-tests: waiting for another run to release {}",
                path.display()
            );
            lock.lock()?;
        }
        Err(fs::TryLockError::Error(error)) => return Err(error.into()),
    }
    Ok(lock)
}

/// Replace `path` with `bytes` atomically (a sibling temporary file renamed over it): a reader,
/// or a run killed mid-write, sees the old or the new contents, never a torn file.
pub(super) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".tmp-{}", std::process::id()));
    let temporary = PathBuf::from(name);
    fs::write(&temporary, bytes)?;
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error.into());
    }
    Ok(())
}

/// Remove the `tree-*` scratch trees (and their `tree-*.index` files) and `*.tmp-*` files runs
/// killed mid-import left in the cache directory `dir`. Call it with the cache lock held: no live
/// run owns one then. Links are removed, never followed.
pub(super) fn sweep_scratch_trees(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if !name
            .to_str()
            .is_some_and(|name| name.starts_with("tree-") || name.contains(".tmp-"))
        {
            continue;
        }
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(&path)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Import the tree of `merge_base` as ref `base`: its files are written by `git checkout-index`
/// from a private index into a scratch directory (the checkout, its index and its worktree list
/// are never touched), imported, and removed again.
fn import_base(
    store: &mut SqliteStore,
    adapters: &[(String, Vec<String>)],
    root: &Path,
    merge_base: &str,
) -> Result<()> {
    let cache_dir = root.join(CACHE_DIR);
    fs::create_dir_all(&cache_dir)?;
    let scratch = sace_host::ScratchDir::create_in(&cache_dir, "tree")?;
    let index = scratch.path().with_extension("index");
    let index_arg = format!("--index-output={}", index.display());
    git(root, &["read-tree", &index_arg, merge_base])?;
    let prefix = format!("--prefix={}/", scratch.path().display());
    let checkout = sace_host::command("git")
        .current_dir(root)
        .env("GIT_INDEX_FILE", &index)
        .args(["checkout-index", "-a", "-f", &prefix])
        .output()?;
    let _ = fs::remove_file(&index);
    if !checkout.status.success() {
        return Err(format!(
            "git checkout-index failed: {}",
            String::from_utf8_lossy(&checkout.stderr).trim()
        )
        .into());
    }
    let layout = RepoLayout::for_import(scratch.path())?;
    let adapter = spawn_adapters_with_layout(adapters, Some(scratch.path()), &layout)?;
    let snapshot = adapter
        .import_repo(&scratch.path().to_string_lossy())
        .map_err(|e| format!("cannot import the merge base {merge_base}: {e}"))?;
    let snapshot_id = store.put_snapshot(snapshot)?;
    let commit = sace_model::Commit::new(vec![], snapshot_id, AGENT, 0, BTreeSet::new())
        .with_meta(Some(format!("merge base {merge_base}")), None);
    let commit_id = store.put_commit(commit)?;
    store.cas_ref(BASE_REF, None, commit_id)?;
    Ok(())
}

/// Containers of changed files whose external imports differ between `base` and `head`: every
/// member of such a file is a seed.
fn import_changed_containers(
    store: &SqliteStore,
    base: &str,
    head: &str,
    changes: &sace_engine::slice::GitChanges,
) -> Result<BTreeSet<ContainerId>> {
    let imports = |snapshot: &str, path: &str| -> Result<Option<(ContainerId, Vec<String>)>> {
        Ok(store
            .list_containers_in_snapshot(snapshot, path)?
            .into_iter()
            .find(|c| c.path_meta == path)
            .map(|c| (c.container_id, c.external_imports)))
    };
    let mut out = BTreeSet::new();
    for path in &changes.modified {
        if let (Some((_, old)), Some((id, new))) = (imports(base, path)?, imports(head, path)?)
            && old != new
        {
            out.insert(id);
        }
    }
    Ok(out)
}

/// `(path, blob hash)` of every changed file (`-` for a deleted one), sorted by path.
fn fingerprint(
    root: &Path,
    changes: &sace_engine::slice::GitChanges,
) -> Result<Vec<(String, String)>> {
    let present: Vec<&String> = changes
        .added
        .iter()
        .chain(&changes.modified)
        .filter(|path| root.join(path).is_file())
        .collect();
    let mut out: Vec<(String, String)> = Vec::new();
    for chunk in present.chunks(256) {
        let mut command = sace_host::command("git");
        command
            .current_dir(root)
            .args(["hash-object", "--"])
            .args(chunk.iter().map(|p| p.as_str()));
        let output = command.output()?;
        if !output.status.success() {
            return Err(format!(
                "git hash-object failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )
            .into());
        }
        let hashes = String::from_utf8_lossy(&output.stdout);
        out.extend(
            chunk
                .iter()
                .zip(hashes.lines())
                .map(|(path, hash)| ((*path).clone(), hash.trim().to_owned())),
        );
    }
    out.extend(
        changes
            .added
            .iter()
            .chain(&changes.modified)
            .chain(&changes.deleted)
            .filter(|path| !root.join(path).is_file())
            .map(|path| (path.clone(), "-".to_owned())),
    );
    out.sort();
    out.dedup();
    Ok(out)
}

/// Adapters building the cache graph: the code adapters the checkout's tracked files call for
/// ([`super::super::detection::code_adapters`]: in-process built-ins, and packaged sidecars found in
/// `~/.sace/bin` or on the `PATH`). Data adapters (markdown, config, ...) stay out, so a changed
/// fixture or document is "not in the symbol graph" and fails closed. `SACE_ADAPTER_RS` still
/// selects an external `sace-adapter-rs` sidecar binary.
pub(super) fn adapter_specs(root: &Path) -> Result<Vec<(String, Vec<String>)>> {
    let mut adapters = detection::code_adapters(root, &home()?)?;
    if let Some(sidecar) = std::env::var_os("SACE_ADAPTER_RS")
        .map(PathBuf::from)
        .filter(|path| path.is_file())
    {
        for (language, command) in &mut adapters {
            if language == "rust" {
                *command = vec![sidecar.to_string_lossy().into_owned()];
            }
        }
    }
    // Cross-crate Rust impact (#296) reads `Cargo.toml` manifests from the graph; import them
    // alongside Rust code so multi-crate `pub` edits do not unconditionally hit `no_manifest_gap`.
    let has_rust = adapters.iter().any(|(language, _)| language == "rust");
    let has_text = adapters.iter().any(|(language, _)| language == "text");
    if has_rust && !has_text {
        adapters.push((
            "text".to_owned(),
            vec!["builtin:Cargo.toml".to_owned(), "**/Cargo.toml".to_owned()],
        ));
    }
    Ok(adapters)
}

/// The `<lang>=builtin` adapter command.
const BUILTIN: &str = "builtin";

/// The adapter commands plus the size and modification time of each program, so a rebuilt
/// adapter (whose extraction may differ) invalidates the cached graph.
fn adapter_signature(adapters: &[(String, Vec<String>)]) -> String {
    use std::fmt::Write as _;
    let mut out = format!("sace {}", env!("CARGO_PKG_VERSION"));
    for (language, command) in adapters {
        let _ = write!(out, " | {language}={}", command.join(" "));
        // A built-in adapter is part of this executable: a rebuilt `sace` invalidates the graph.
        let program = match command.as_slice() {
            [only] if only == BUILTIN => std::env::current_exe().ok(),
            _ => command.first().map(PathBuf::from),
        };
        if let Some(meta) = program.and_then(|p| fs::metadata(p).ok()) {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_millis());
            let _ = write!(out, " ({} bytes, {mtime})", meta.len());
        }
    }
    out
}

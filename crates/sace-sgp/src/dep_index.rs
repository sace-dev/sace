//! External dependency symbols in SGP: `search_symbols(include_deps: true)` and
//! `read_dependency` (also `read_symbol` with a `dep:` id), served from the read-only,
//! lockfile-keyed `sace_store_sqlite::dep_index` cache next to (never inside) the repo store.
//!
//! Dependency hits are tagged `"source": "dependency"`, `"package"` and `"read_only": true`.
//! With `include_deps` absent or `false`, `search_symbols` results are unchanged. No write tool
//! accepts a `dep:` id, and `commit`, `export_git`, `gc_sweep` and snapshots never see the
//! dependency cache.

use crate::{SgpServer, str_param, usize_param};
use sace_engine::{LanguageAdapter, ObjectStore};
use sace_store_sqlite::dep_index::{
    DepFilter, DepHit, DepIndex, DepLimits, DepSearchMode, DepSymbol, is_dep_symbol_id,
    lockfile_key,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Dependency-index state: the cache directory and the last opened index (reused while the
/// repo root and lockfile key are unchanged).
#[derive(Debug, Default)]
pub(crate) struct DepState {
    cache_dir: Option<PathBuf>,
    /// `(repo root, cache dir)` the open index was built for, and the index itself.
    open: Option<(PathBuf, PathBuf, DepIndex)>,
}

/// Thread-safe dependency-index cache that several [`SgpServer`]s share (issue #64): a host
/// running many pooled reader servers over one repo injects ONE of these into every reader and
/// its stateful server ([`SgpServer::with_shared_dep_cache`]), so the repo keeps one open
/// read-only `SQLite` dependency cache instead of one per idle reader.
///
/// A [`DepIndex`] owns one `SQLite` connection (`Send`, not `Sync`), so concurrent dependency
/// queries serialize on this cache's mutex for the duration of one indexed query; repo reads,
/// staging and commits never take it. A standalone `SgpServer` gets a private cache.
#[derive(Debug, Clone, Default)]
pub struct SharedDepCache(Arc<Mutex<DepState>>);

impl SharedDepCache {
    /// An empty cache (no index open yet; default directory `$TMPDIR/sace-deps`).
    pub fn new() -> Self {
        Self::default()
    }

    /// `true` when `self` and `other` are the same shared cache.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// `true` while a dependency index is open in this cache.
    pub fn is_open(&self) -> bool {
        self.state().open.is_some()
    }

    fn state(&self) -> MutexGuard<'_, DepState> {
        // Every critical section leaves the state whole (an index is opened, then stored).
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Write tools refuse `dep:` symbol ids: dependency symbols are read-only.
pub(crate) fn is_dep_write(tool: &str, params: &Value) -> bool {
    matches!(
        tool,
        "write_symbol" | "replace_in_symbol" | "rename_symbol" | "move_symbol" | "delete_symbol"
    ) && str_param(params, "symbol_id").is_some_and(is_dep_symbol_id)
}

/// Whether a `read_symbol` call targets a dependency symbol (`dep:` id).
pub(crate) fn is_dep_read(params: &Value) -> bool {
    str_param(params, "symbol_id").is_some_and(is_dep_symbol_id)
}

/// Error of a write tool called on a dependency symbol.
pub(crate) fn read_only_error(params: &Value) -> String {
    format!(
        "dependency symbol `{}` is read-only (external dependencies are indexed from vendor/ / \
         node_modules/ / .venv/ and can never be staged or committed)",
        str_param(params, "symbol_id").unwrap_or_default()
    )
}

/// `search_symbols` hit of one dependency symbol.
fn dep_hit(hit: &DepHit) -> Value {
    let s = &hit.symbol;
    let mut v = json!({
        "symbol_id": s.symbol_id,
        "name": s.display_name,
        "namespace": s.namespace,
        "kind": s.kind,
        "container_id": Value::Null,
        "path": s.path,
        "member_index": Value::Null,
        "source_line": Value::Null,
        "doc": s.doc,
        "contract": s.contract,
        "language": s.language,
        "source": "dependency",
        "package": s.package,
        "read_only": true,
    });
    if let (Some(score), Value::Object(o)) = (hit.score, &mut v) {
        o.insert("score".into(), json!(score));
    }
    v
}

/// Full `read_dependency` payload of one symbol.
fn dep_symbol_json(s: &DepSymbol) -> Value {
    json!({
        "symbol_id": s.symbol_id,
        "display_name": s.display_name,
        "namespace": s.namespace,
        "kind": s.kind,
        "language": s.language,
        "package": s.package,
        "path": s.path,
        "contract": s.contract,
        "doc": s.doc,
        "body": s.body,
    })
}

/// Add `include_deps` to `search_symbols`, a `dep:` note to `read_symbol`, and the
/// `read_dependency` tool to the `tools/list` schemas.
pub(crate) fn extend_tool_schemas(tools: &mut Value) {
    let Value::Array(all) = tools else {
        return;
    };
    for tool in all.iter_mut() {
        let name = tool
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if name == "search_symbols"
            && let Some(props) = tool
                .pointer_mut("/inputSchema/properties")
                .and_then(Value::as_object_mut)
        {
            props.insert(
                "include_deps".into(),
                json!({
                    "type": "boolean",
                    "description": "Also search the read-only dependency index (vendor/, \
                        node_modules/*.d.ts, .venv/) after repo hits (source=dependency, package, \
                        read_only=true). Default false",
                }),
            );
        } else if name == "read_symbol"
            && let Some(Value::String(desc)) = tool.get_mut("description")
        {
            desc.push_str(". A `dep:` id reads a dependency symbol (= read_dependency)");
        }
    }
    all.push(json!({
        "name": "read_dependency",
        "description": "Read installed dependency declarations by package[::Symbol], or read a dependency symbol by dep: id. Dependency sources cannot be staged.",
        "inputSchema": {
            "type": "object",
            "oneOf": [{ "required": ["symbol_id"] }, { "required": ["package"] }],
            "properties": {
                "symbol_id": { "type": "string" },
                "package": { "type": "string" },
                "language": { "type": "string", "enum": ["typescript", "rust", "python", "lean", "php", "go", "swift", "hcl"] }
            }
        }
    }));
}

impl SgpServer {
    /// Directory of the lockfile-keyed dependency caches (default: `$TMPDIR/sace-deps`). Never
    /// point it inside the repo tree. On a shared cache it applies to every sharing server.
    pub fn with_dep_cache_dir(self, dir: impl Into<PathBuf>) -> Self {
        {
            let mut state = self.deps.state();
            state.cache_dir = Some(dir.into());
            state.open = None;
        }
        self
    }

    /// Share `cache` (one open dependency index) with every other server holding it, instead of
    /// this server's private cache. A directory set on this server before is carried over when
    /// `cache` has none.
    #[must_use]
    pub fn with_shared_dep_cache(mut self, cache: SharedDepCache) -> Self {
        let own_dir = self.deps.state().cache_dir.clone();
        if let Some(dir) = own_dir {
            let mut shared = cache.state();
            if shared.cache_dir.is_none() {
                shared.cache_dir = Some(dir);
            }
        }
        self.deps = cache;
        self
    }

    /// The dependency-index cache this server uses (private unless shared).
    pub fn dep_cache(&self) -> &SharedDepCache {
        &self.deps
    }

    /// The effective dependency cache directory.
    pub fn dep_cache_dir(&self) -> PathBuf {
        Self::effective_cache_dir(&self.deps.state())
    }

    fn effective_cache_dir(state: &DepState) -> PathBuf {
        state
            .cache_dir
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("sace-deps"))
    }

    /// Run `query` on the dependency index of the repo root's CURRENT lockfiles: the open
    /// handle while root, directory and key are unchanged, else a cache-hit open or a fresh
    /// build. `query` gets `None` when the server has no repo root or the repo has no
    /// lockfile; its flag reports "no re-indexing". The shared cache stays locked only while
    /// the index is (re)opened and `query` runs.
    pub(crate) fn with_dep_index<R>(
        &self,
        store: &dyn ObjectStore,
        query: impl FnOnce(Option<&DepIndex>, bool) -> Result<R, String>,
    ) -> Result<R, String> {
        let Some(root) = self.repo_root.clone() else {
            return query(None, false);
        };
        // Hashing the lockfiles is file I/O: done before the shared cache is locked.
        let Some(key) = lockfile_key(&root).map_err(|e| e.to_string())? else {
            let mut state = self.deps.state();
            if state.open.as_ref().is_some_and(|(r, _, _)| *r == root) {
                state.open = None;
            }
            drop(state);
            return query(None, false);
        };
        let mut state = self.deps.state();
        let cache_dir = Self::effective_cache_dir(&state);
        let reusable = state
            .open
            .as_ref()
            .is_some_and(|(r, d, idx)| *r == root && *d == cache_dir && idx.key() == &key);
        let hit = if reusable {
            true
        } else {
            let seq = Self::resolve_commit(store, "main").map_or(0, |c| c.seq);
            let idx =
                DepIndex::open_or_build_keyed(&root, &cache_dir, key, &DepLimits::default(), seq)
                    .map_err(|e| e.to_string())?;
            let hit = idx.cache_hit();
            state.open = Some((root, cache_dir, idx));
            hit
        };
        query(state.open.as_ref().map(|(_, _, idx)| idx), hit)
    }

    /// `search_symbols` post-step: with `include_deps: true`, append the dependency hits (same
    /// queries, mode, limit and filters) after the repo hits and add a `deps` summary. Otherwise
    /// `result` is returned untouched.
    pub(crate) fn attach_dep_hits(
        &self,
        store: &dyn ObjectStore,
        params: &Value,
        queries: &[&str],
        mut result: Value,
    ) -> Result<Value, String> {
        if !params
            .get("include_deps")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Ok(result);
        }
        let batch = params.get("queries").is_some();
        let mode_name = str_param(params, "mode").unwrap_or("exact");
        let mode = match mode_name {
            "semantic" => DepSearchMode::Semantic,
            "hybrid" => DepSearchMode::Hybrid,
            _ => DepSearchMode::Exact,
        };
        let default_limit = if mode == DepSearchMode::Exact {
            200
        } else {
            20
        };
        let filter = DepFilter {
            path_prefix: str_param(params, "path_prefix").map(ToString::to_string),
            kind: str_param(params, "kind").map(ToString::to_string),
            limit: usize_param(
                params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(default_limit),
            ),
        };
        let summary = self.with_dep_index(store, |idx, cache_hit| match idx {
            None => Ok(json!({
                "available": false,
                "reason": "no repo root or no known lockfile (composer.lock, package-lock.json, \
                    pnpm-lock.yaml, yarn.lock, Cargo.lock, poetry.lock, uv.lock, requirements.txt)",
                "match_count": 0,
            })),
            Some(idx) => {
                let mut seen = std::collections::BTreeSet::new();
                let mut hits = Vec::new();
                for query in queries {
                    let found = idx
                        .search(query, mode, &filter)
                        .map_err(|e| e.to_string())?;
                    if !batch {
                        hits = found;
                        break;
                    }
                    let remaining = filter.limit - hits.len();
                    hits.extend(
                        found
                            .into_iter()
                            .filter(|hit| seen.insert(hit.symbol.symbol_id.clone()))
                            .take(remaining),
                    );
                    if hits.len() >= filter.limit {
                        break;
                    }
                }
                let mut summary = json!({
                    "available": true,
                    "read_only": true,
                    "lockfile_hash": idx.key().hash,
                    "lockfiles": idx.key().lockfiles,
                    "db_path": idx.path().to_string_lossy(),
                    "cache_hit": cache_hit,
                    "symbol_count": idx.symbol_count().map_err(|e| e.to_string())?,
                    "match_count": hits.len(),
                });
                if batch && let Some(summary) = summary.as_object_mut() {
                    summary.remove("cache_hit");
                }
                if let Some(Value::Array(matches)) = result.get_mut("matches") {
                    matches.extend(hits.iter().map(|hit| {
                        let mut value = dep_hit(hit);
                        if batch && let Some(fields) = value.as_object_mut() {
                            fields.retain(|key, value| {
                                !(value.is_null() || key == "doc" && hit.symbol.doc.is_empty())
                            });
                        }
                        value
                    }));
                }
                Ok(summary)
            }
        })?;
        if let Value::Object(o) = &mut result {
            o.insert("deps".into(), summary);
        }
        Ok(result)
    }

    /// `read_dependency` (and `read_symbol` with a `dep:` id): the exact signature, doc and body
    /// of one dependency symbol.
    pub(crate) fn read_dependency(
        &self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        params: &Value,
    ) -> Result<Value, String> {
        if let Some(package) = str_param(params, "package") {
            if params.get("symbol_id").is_some() {
                return Err("use package or symbol_id, not both".into());
            }
            let root = self
                .repo_root
                .as_deref()
                .ok_or("dependency reads need a registered checkout")?;
            return crate::to_json(crate::dependency_sources::read(
                adapter,
                root,
                package,
                str_param(params, "language"),
            )?);
        }
        let sid = str_param(params, "symbol_id").ok_or("symbol_id is required")?;
        if !is_dep_symbol_id(sid) {
            return Err(format!(
                "`{sid}` is not a dependency symbol id (expected the `dep:` prefix returned by \
                 search_symbols include_deps=true); use read_symbol for repo symbols"
            ));
        }
        self.with_dep_index(store, |idx, cache_hit| {
            let idx = idx.ok_or("no dependency index: no repo root or no known lockfile")?;
            let sym = idx
                .get(sid)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("dependency symbol not found: {sid}"))?;
            Ok(json!({
                "symbol": dep_symbol_json(&sym),
                "path": sym.path,
                "package": sym.package,
                "source": "dependency",
                "read_only": true,
                "lockfile_hash": idx.key().hash,
                "cache_hit": cache_hit,
            }))
        })
    }
}

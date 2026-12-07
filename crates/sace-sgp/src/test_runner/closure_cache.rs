//! Bounded, thread-safe memoization cache for [`ClosureDigest`] (#361).
//!
//! Avoids re-parsing workspace manifests and re-traversing symbol dependency graphs when
//! multiple parallel swarm agents run tests against the same immutable `snapshot_id`.
//! Untracked on-disk root files (`DISK_ROOT_CANDIDATES` absent from the snapshot) are still
//! hashed on every lookup so cached digests remain bit-for-bit identical to
//! [`ClosureDigest::compute_with_head`].

#[cfg(test)]
mod tests;

use super::TestRunSpec;
use super::cache::{
    ClosureDigest, ClosureOutcome, DISK_ROOT_CANDIDATES, ExecContext, ToolchainVersionCache,
};
use sace_model::Snapshot;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

/// Default maximum number of `(snapshot_id, scope, has_runtime_edges)` entries held in memory.
pub const DEFAULT_CLOSURE_CACHE_CAPACITY: usize = 4_096;

/// Canonical scope selector for [`ClosureCacheKey`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ClosureScopeKey {
    /// Unscoped run, batch run, or explicit `cwd` (always falls back to `FullSnapshot`).
    Full,
    /// Scoped `cargo test|clippy|check|nextest run -p <pkg>...` target packages.
    Cargo(Vec<String>),
    /// Scoped file/path runner (`pytest`, `python`, `vitest`, `node`, `go test`).
    Path {
        runner: String,
        targets: Vec<String>,
        config_paths: Vec<String>,
    },
}

/// Deterministic lookup key for [`ClosureDigestCache`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ClosureCacheKey {
    pub snapshot_id: String,
    pub refs_digest: String,
    pub scope: ClosureScopeKey,
    pub has_runtime_edges: bool,
}

impl ClosureCacheKey {
    /// Derive the canonical cache key for `(snapshot_id, spec, is_batch, has_runtime_edges)`.
    // @sace-calls parse_scoped_path_cache_key
    #[must_use]
    pub fn from_spec(
        snapshot_id: impl Into<String>,
        spec: &TestRunSpec,
        is_batch: bool,
        has_runtime_edges: bool,
    ) -> Self {
        let scope = if is_batch || spec.cwd.is_some() {
            ClosureScopeKey::Full
        } else if let Some(packages) =
            ClosureDigest::parse_scoped_cargo_packages(&spec.command, &spec.args)
        {
            ClosureScopeKey::Cargo(packages)
        } else if !has_runtime_edges
            && let Some((runner, targets, config_paths)) =
                ClosureDigest::parse_scoped_path_cache_key(&spec.command, &spec.args)
        {
            ClosureScopeKey::Path {
                runner: runner.to_string(),
                targets,
                config_paths,
            }
        } else {
            let _ = ToolchainVersionCache::program_basename(&spec.command);
            ClosureScopeKey::Full
        };
        Self {
            snapshot_id: snapshot_id.into(),
            refs_digest: String::new(),
            scope,
            has_runtime_edges,
        }
    }

    /// Derive the canonical cache key for a live [`Snapshot`], including `refs`
    /// edges (`SymbolVersion::rehash` intentionally omits `refs` from `snapshot_id`).
    #[must_use]
    pub fn from_snapshot(
        snapshot: &Snapshot,
        spec: &TestRunSpec,
        is_batch: bool,
        has_runtime_edges: bool,
    ) -> Self {
        let mut key = Self::from_spec(
            snapshot.snapshot_id.clone(),
            spec,
            is_batch,
            has_runtime_edges,
        );
        key.refs_digest = snapshot_refs_digest(snapshot);
        key
    }
}

/// Telemetry snapshot returned by [`ClosureDigestCache::stats`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClosureCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub len: usize,
    pub capacity: usize,
}

#[derive(Debug, Clone)]
struct CachedClosureEntry {
    digest: ClosureDigest,
    fallback_reason: Option<String>,
    untracked_disk_roots: Vec<&'static str>,
    extra_disk_paths: Vec<String>,
}

type InvocationSignature = (Option<String>, String, Vec<String>, Option<String>);

#[derive(Debug)]
struct ClosureCacheInner {
    capacity: usize,
    entries: BTreeMap<ClosureCacheKey, CachedClosureEntry>,
    order: VecDeque<ClosureCacheKey>,
    last_closures: BTreeMap<InvocationSignature, String>,
    last_closure_order: VecDeque<InvocationSignature>,
    hits: u64,
    misses: u64,
    evictions: u64,
}

/// Bounded, thread-safe FIFO memoization cache for [`ClosureDigest`].
#[derive(Debug, Clone)]
pub struct ClosureDigestCache {
    inner: Arc<Mutex<ClosureCacheInner>>,
}

impl Default for ClosureDigestCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ClosureDigestCache {
    /// Create a cache with [`DEFAULT_CLOSURE_CACHE_CAPACITY`] entries.
    #[must_use]
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_CLOSURE_CACHE_CAPACITY)
    }

    /// Create a cache bounded to `capacity` entries (`0` disables storage).
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(ClosureCacheInner {
                capacity,
                entries: BTreeMap::new(),
                order: VecDeque::new(),
                last_closures: BTreeMap::new(),
                last_closure_order: VecDeque::new(),
                hits: 0,
                misses: 0,
                evictions: 0,
            })),
        }
    }

    /// Compute or retrieve the proven [`ClosureDigest`] for `(snapshot, spec, is_batch)`.
    #[must_use]
    pub fn compute(
        &self,
        snapshot: &Snapshot,
        has_runtime_edges: bool,
        repo_root: Option<&Path>,
        spec: &TestRunSpec,
        is_batch: bool,
    ) -> ClosureDigest {
        let head = repo_root.and_then(ExecContext::git_head);
        self.compute_with_head(
            snapshot,
            has_runtime_edges,
            repo_root,
            head.as_deref(),
            spec,
            is_batch,
        )
    }

    /// Compute or retrieve the proven [`ClosureDigest`] using a pre-verified Git `HEAD` SHA.
    ///
    /// Guaranteed bit-for-bit equal to [`ClosureDigest::compute_with_head`].
    #[must_use]
    pub fn compute_with_head(
        &self,
        snapshot: &Snapshot,
        has_runtime_edges: bool,
        repo_root: Option<&Path>,
        git_head: Option<&str>,
        spec: &TestRunSpec,
        is_batch: bool,
    ) -> ClosureDigest {
        self.compute_with_head_outcome(
            snapshot,
            has_runtime_edges,
            repo_root,
            git_head,
            spec,
            is_batch,
        )
        .digest
    }

    /// Compute or retrieve [`ClosureOutcome`] (digest + fallback reason) using a pre-verified Git
    /// `HEAD` SHA.
    // @sace-calls collect_untracked_disk_roots
    // @sace-calls hash_untracked_list
    // @sace-calls replace_disk_roots_digest
    // @sace-calls insert_bounded
    // @sace-calls compute_with_head_outcome
    #[must_use]
    pub fn compute_with_head_outcome(
        &self,
        snapshot: &Snapshot,
        has_runtime_edges: bool,
        repo_root: Option<&Path>,
        git_head: Option<&str>,
        spec: &TestRunSpec,
        is_batch: bool,
    ) -> ClosureOutcome {
        let key = ClosureCacheKey::from_snapshot(snapshot, spec, is_batch, has_runtime_edges);
        let hit = {
            let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = guard.entries.get(&key).cloned() {
                guard.hits = guard.hits.saturating_add(1);
                Some(entry)
            } else {
                guard.misses = guard.misses.saturating_add(1);
                None
            }
        };
        if let Some(entry) = hit {
            let fresh_roots = hash_untracked_list(
                &entry.untracked_disk_roots,
                &entry.extra_disk_paths,
                repo_root,
                git_head,
            );
            return ClosureOutcome {
                digest: replace_disk_roots_digest(entry.digest, fresh_roots),
                fallback_reason: entry.fallback_reason,
                extra_disk_paths: entry.extra_disk_paths,
            };
        }
        let untracked_disk_roots = collect_untracked_disk_roots(snapshot);
        let outcome = ClosureDigest::compute_with_head_outcome(
            snapshot,
            has_runtime_edges,
            repo_root,
            git_head,
            spec,
            is_batch,
        );
        let stored = CachedClosureEntry {
            digest: replace_disk_roots_digest(outcome.digest.clone(), String::new()),
            fallback_reason: outcome.fallback_reason.clone(),
            untracked_disk_roots,
            extra_disk_paths: outcome.extra_disk_paths.clone(),
        };
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        insert_bounded(&mut guard, key, stored);
        outcome
    }

    /// Record the closure hash for an invocation and classify a miss as `"cold"` or
    /// `"closure_changed"`.
    #[must_use]
    pub fn record_invocation_closure(
        &self,
        suite_name: Option<&str>,
        command: &str,
        args: &[String],
        cwd: Option<&str>,
        closure_hash: &str,
    ) -> String {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.capacity == 0 {
            return "cold".to_string();
        }
        let sig = (
            suite_name.map(str::to_owned),
            command.to_owned(),
            args.to_vec(),
            cwd.map(str::to_owned),
        );
        let reason = match guard.last_closures.get(&sig) {
            Some(prev) if prev != closure_hash => "closure_changed",
            _ => "cold",
        };
        if guard.last_closures.contains_key(&sig) {
            guard.last_closures.insert(sig, closure_hash.to_owned());
        } else {
            while guard.last_closures.len() >= guard.capacity {
                let Some(oldest) = guard.last_closure_order.pop_front() else {
                    break;
                };
                guard.last_closures.remove(&oldest);
            }
            guard.last_closure_order.push_back(sig.clone());
            guard.last_closures.insert(sig, closure_hash.to_owned());
        }
        reason.to_string()
    }

    /// Current cache hit/miss/eviction counters and occupancy.
    #[must_use]
    pub fn stats(&self) -> ClosureCacheStats {
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        ClosureCacheStats {
            hits: guard.hits,
            misses: guard.misses,
            evictions: guard.evictions,
            len: guard.entries.len(),
            capacity: guard.capacity,
        }
    }

    /// Number of currently cached entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .len()
    }

    /// Whether the cache currently holds zero entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Remove all cached entries (preserves cumulative telemetry counters).
    pub fn clear(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        guard.entries.clear();
        guard.order.clear();
        guard.last_closures.clear();
        guard.last_closure_order.clear();
    }
}

fn insert_bounded(inner: &mut ClosureCacheInner, key: ClosureCacheKey, value: CachedClosureEntry) {
    if inner.capacity == 0 {
        return;
    }
    if let Some(existing) = inner.entries.get_mut(&key) {
        *existing = value;
        return;
    }
    while inner.entries.len() >= inner.capacity {
        let Some(oldest) = inner.order.pop_front() else {
            break;
        };
        if inner.entries.remove(&oldest).is_some() {
            inner.evictions = inner.evictions.saturating_add(1);
        }
    }
    inner.order.push_back(key.clone());
    inner.entries.insert(key, value);
}

fn collect_untracked_disk_roots(snapshot: &Snapshot) -> Vec<&'static str> {
    let tracked: BTreeSet<&str> = snapshot
        .containers
        .values()
        .map(|c| c.path_meta.as_str())
        .collect();
    DISK_ROOT_CANDIDATES
        .iter()
        .copied()
        .filter(|rel| !tracked.contains(rel))
        .collect()
}

fn hash_untracked_list(
    untracked: &[&'static str],
    extra_disk_paths: &[String],
    repo_root: Option<&Path>,
    git_head: Option<&str>,
) -> String {
    let Some(root) = repo_root else {
        return String::new();
    };
    let mut extras = vec![("__git_head__", git_head.unwrap_or("<missing>").to_string())];
    for &rel in untracked {
        let path = root.join(rel);
        if path.is_file()
            && let Ok(bytes) = std::fs::read(&path)
        {
            extras.push((rel, sace_model::sha256_hex(&bytes)));
        }
    }
    if !extra_disk_paths.is_empty() {
        let mut extra_files: Vec<(String, String)> = Vec::with_capacity(extra_disk_paths.len());
        for rel in extra_disk_paths {
            let path = root.join(rel);
            let hash = if path.is_file()
                && let Ok(bytes) = std::fs::read(&path)
            {
                sace_model::sha256_hex(&bytes)
            } else {
                "<missing>".to_string()
            };
            extra_files.push((rel.clone(), hash));
        }
        extra_files.sort();
        extras.push(("__config_chain__", sace_model::content_hash(&extra_files)));
    }
    sace_model::content_hash(&extras)
}

fn replace_disk_roots_digest(digest: ClosureDigest, disk_roots_digest: String) -> ClosureDigest {
    match digest {
        ClosureDigest::FullSnapshot { snapshot_id, .. } => ClosureDigest::FullSnapshot {
            snapshot_id,
            disk_roots_digest,
        },
        ClosureDigest::Scoped {
            scope_kind,
            targets,
            containers,
            ..
        } => ClosureDigest::Scoped {
            scope_kind,
            targets,
            containers,
            disk_roots_digest,
        },
    }
}

fn snapshot_refs_digest(snapshot: &Snapshot) -> String {
    let edges: Vec<(&str, &BTreeSet<sace_model::DependencyEdge>)> = snapshot
        .symbols
        .values()
        .filter(|sym| sym.alive && !sym.refs.is_empty())
        .map(|sym| (sym.symbol_id.as_str(), &sym.refs))
        .collect();
    if edges.is_empty() {
        String::new()
    } else {
        sace_model::content_hash(&edges)
    }
}

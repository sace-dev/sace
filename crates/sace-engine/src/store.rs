//! Content-addressed MVCC DAG storage, CAS refs, and GC snapshot pinning (§2.6, §5.5, §7).
//!
//! Matches `proofs/SACE/GC.lean`:
//! - `gc_sweep` deletes every snapshot not reachable from `refs ∪ gc_pins`.
//! - `rebase_pin` atomically pins the new snapshot BEFORE releasing the old pin.

use sace_model::{
    Commit, CommitId, Container, ContainerId, RefName, RuntimeEdge, Snapshot, SnapshotId, SymbolId,
    SymbolVersion, VersionHash,
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use thiserror::Error;

/// Search keys for an exact display name and its `::`- or dot-qualified suffixes.
pub fn symbol_name_keys(name: &str) -> impl Iterator<Item = &str> {
    std::iter::once(name).chain(
        ["::", "."]
            .into_iter()
            .filter_map(move |separator| name.rsplit_once(separator).map(|(_, suffix)| suffix)),
    )
}

pub(crate) fn visit_matching_symbol_names(
    store: &(impl ObjectStore + ?Sized),
    snapshot: &str,
    keys: &BTreeSet<String>,
    visit: &mut dyn FnMut(&str, &str, &str),
) -> Result<(), StoreError> {
    if keys.is_empty() {
        return Ok(());
    }
    store.visit_live_symbol_names(snapshot, &mut |id, name, container| {
        if symbol_name_keys(name).any(|key| keys.contains(key)) {
            visit(id, name, container);
        }
    })
}

pub(crate) fn visit_container_symbol_names(
    store: &(impl ObjectStore + ?Sized),
    snapshot: &str,
    containers: &BTreeSet<ContainerId>,
    visit: &mut dyn FnMut(&str, &str, &str),
) -> Result<(), StoreError> {
    for container in containers {
        for symbol in store.container_members_in_snapshot(snapshot, container)? {
            visit(
                &symbol.symbol_id,
                &symbol.display_name,
                &symbol.container_id,
            );
        }
    }
    Ok(())
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum StoreError {
    #[error("ref not found: {0}")]
    RefNotFound(String),
    #[error("commit not found: {0}")]
    CommitNotFound(String),
    #[error("snapshot not found: {0}")]
    SnapshotNotFound(String),
    #[error("snapshot address is already occupied: {0}")]
    SnapshotAddressConflict(String),
    #[error("cannot preserve exact native source bytes for {path:?}: {reason}")]
    SourceProjection { path: String, reason: String },
    /// The storage backend itself failed (I/O, SQL, codec). Never silently swallowed.
    #[error("storage backend error: {0}")]
    Backend(String),
    #[error("CAS failed on ref {ref_name}: expected {expected:?}, actual {actual:?}")]
    CasFailed {
        ref_name: String,
        expected: Option<CommitId>,
        actual: Option<CommitId>,
    },
}

/// One atomic O(k) delta commit (see [`ObjectStore::commit_delta_full`]): the full provenance
/// tuple of `models/delta.qnt` `commitDelta`, plus tombstoned container deletions.
#[derive(Debug, Clone, Copy)]
pub struct DeltaCommit<'a> {
    pub ref_name: &'a str,
    pub expected_parent_commit: &'a str,
    pub parent_snapshot_id: &'a str,
    pub new_snapshot_id: &'a str,
    pub commit: &'a Commit,
    pub delta_symbols: &'a BTreeMap<SymbolId, SymbolVersion>,
    pub delta_containers: &'a BTreeMap<ContainerId, Container>,
    /// Containers absent from the new snapshot (still intact in every parent snapshot).
    pub deleted_containers: &'a BTreeSet<ContainerId>,
    /// GC pins held by the committing tx itself (`models/pinned_indexes.qnt`).
    pub pins: CommitPins<'a>,
}

/// GC pins (`pin_snapshot` ids) the committing tx holds on its own behalf (#284).
///
/// A store that keeps read indexes for pinned snapshots (`SqliteStore`'s pinned overlays) must
/// not keep one alive for the committing tx: it is closing. `release` pins are dropped in the
/// SAME atomic step as a landed commit (a refused / lost-CAS commit keeps them, so the open tx
/// stays GC-safe); `exclude` pins belong to another record the host closes right after (a
/// durable lease row) and are only ignored, never released here. Stores without such indexes
/// release `release` after the commit lands and otherwise ignore both.
#[derive(Debug, Clone, Copy, Default)]
pub struct CommitPins<'a> {
    /// Released atomically with a landed commit.
    pub release: &'a [String],
    /// Ignored when deciding which snapshots still need a pinned read index.
    pub exclude: &'a [String],
}

impl<'a> CommitPins<'a> {
    /// No pin is the committing tx's own (Git syncs, ref fast-forwards, tests).
    pub const NONE: CommitPins<'static> = CommitPins {
        release: &[],
        exclude: &[],
    };

    /// Pins released by (`release`) a landed commit.
    #[must_use]
    pub const fn releasing(release: &'a [String]) -> Self {
        CommitPins {
            release,
            exclude: &[],
        }
    }

    /// Whether `pin_id` is one of the committing tx's own pins.
    #[must_use]
    pub fn owns(&self, pin_id: &str) -> bool {
        self.release.iter().chain(self.exclude).any(|p| p == pin_id)
    }
}

/// How a Git sync's commit reaches its ref (see [`ObjectStore::commit_git_sync`]).
#[derive(Debug, Clone, Copy)]
pub enum GitSyncLanding<'a> {
    /// An O(k) delta commit ([`ObjectStore::commit_delta_full`]): snapshot rows, commit and ref
    /// CAS. The snapshot address must be fresh. Use `Ref` to share an existing snapshot.
    Delta(DeltaCommit<'a>),
    /// The snapshot and commit are already stored (content-addressed, unreachable until the ref
    /// moves); only the ref CAS remains ([`ObjectStore::cas_ref`]).
    Ref {
        ref_name: &'a str,
        expected: Option<&'a str>,
        commit_id: &'a str,
    },
}

impl GitSyncLanding<'_> {
    /// The ref this landing moves; it is also the ref whose Git cursor is recorded.
    #[must_use]
    pub fn ref_name(&self) -> &str {
        match self {
            Self::Delta(delta) => delta.ref_name,
            Self::Ref { ref_name, .. } => ref_name,
        }
    }

    /// The commit the ref points at once landed.
    #[must_use]
    pub fn commit_id(&self) -> &str {
        match self {
            Self::Delta(delta) => &delta.commit.commit_id,
            Self::Ref { commit_id, .. } => commit_id,
        }
    }
}

/// The default [`ObjectStore::commit_git_sync`]: land, then record the sha and the ref cursor.
fn land_git_sync<S: ObjectStore + ?Sized>(
    store: &mut S,
    landing: GitSyncLanding<'_>,
    git_sha: &str,
) -> Result<CommitId, StoreError> {
    let sha = normalized_git_sha(git_sha)?;
    let commit_id = match landing {
        GitSyncLanding::Delta(delta) => store.commit_delta_full(delta)?,
        GitSyncLanding::Ref {
            ref_name,
            expected,
            commit_id,
        } => {
            store.cas_ref(ref_name, expected, commit_id.to_owned())?;
            commit_id.to_owned()
        }
    };
    store.record_git_sha(&sha, &commit_id)?;
    store.record_git_ref_cursor(landing.ref_name(), &sha, &commit_id)?;
    Ok(commit_id)
}

/// A full lowercase-normalized Git commit SHA (at least 7 hex digits), else
/// `StoreError::Backend`. The check every `record_git_sha` / `record_git_ref_cursor` applies.
///
/// # Errors
///
/// `StoreError::Backend` naming `git_sha` when it is not hex or shorter than 7 digits.
pub fn normalized_git_sha(git_sha: &str) -> Result<String, StoreError> {
    let sha = git_sha.trim().to_ascii_lowercase();
    if sha.len() < 7 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(StoreError::Backend(format!(
            "not a git commit SHA: `{git_sha}`"
        )));
    }
    Ok(sha)
}

fn needs_checkout_binding(
    store: &(impl ObjectStore + ?Sized),
    commit_id: &str,
    sha: &str,
    prefix: &str,
) -> Result<bool, StoreError> {
    match store.git_checkout_provenance(commit_id)? {
        None => Ok(true),
        Some((old_sha, old_prefix)) if old_sha == sha && old_prefix == prefix => Ok(false),
        Some(_) => Err(StoreError::Backend(format!(
            "commit {commit_id} already has a different Git checkout binding"
        ))),
    }
}

/// Export receipt (#56): the provenance a symbol version carried in the SACE snapshot that was
/// exported to Git (`export_git`, `slice_pr` materialize). When that exact
/// `(symbol_id, version_hash)` comes back through `sync_from_git` (e.g. a GitHub squash / rebase
/// merge of the exported PR), the sync restores this provenance instead of stamping a fresh
/// `git-sync` commit, so the round-tripped version stays causally BEFORE any newer local edit.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ExportProvenance {
    pub body_commit: CommitId,
    pub meta_commit: CommitId,
    pub last_commit: CommitId,
}

impl ExportProvenance {
    /// The provenance `sv` carries.
    pub fn of(sv: &SymbolVersion) -> Self {
        Self {
            body_commit: sv.body_commit.clone(),
            meta_commit: sv.meta_commit.clone(),
            last_commit: sv.last_commit.clone(),
        }
    }
}

mod delta;
mod scratch;
mod test_cache;
mod trait_def;

pub use delta::{
    SnapshotDelta, commit_snapshot_onto, commit_snapshot_onto_recording_git, snapshot_delta,
};
pub use scratch::{Scratch, ScratchStore};
pub use test_cache::{
    DEFAULT_TEST_CACHE_MAX_BYTES, DEFAULT_TEST_CACHE_TTL_MS, EPOCH_MS_THRESHOLD,
    MAX_AUTO_TEST_CACHE_BYTES, MIN_AUTO_TEST_CACHE_BYTES, TEST_CACHE_ROW_OVERHEAD_BYTES,
    TEST_CACHE_TOUCH_DEBOUNCE_MS, TestCacheConfig, TestCacheExportEntry, TestCachePruneOptions,
    TestCachePruneReport, TestCacheStats, TestCacheStore, cached_test_raw_bytes,
    is_cache_entry_expired, parse_byte_size, parse_duration_ms,
};

/// Safety ceiling on retained entries in the byte-budgeted LRU test cache
/// (`models/test_cache.qnt`, #359); primary cap is [`TestCacheConfig::max_bytes`].
pub const MAX_TEST_CACHE_ENTRIES: usize = 100_000;

/// One cached passing test result keyed by its content-addressed execution key
/// (`models/test_cache.qnt`, `proofs/SACE/TestCache.lean`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CachedTestResult {
    pub exit_code: i32,
    pub stdout_tail: String,
    pub stderr_tail: String,
    pub duration_ms: u64,
    pub created_at: u64,
    pub last_used_at: u64,
}

/// Reject any non-zero exit code before entering the test cache (`NoCachedFailure`).
pub fn check_cacheable_test_result(entry: &CachedTestResult) -> Result<(), StoreError> {
    if entry.exit_code != 0 {
        return Err(StoreError::Backend(format!(
            "test_result_cache refuses non-zero exit_code {}",
            entry.exit_code
        )));
    }
    Ok(())
}

pub use trait_def::ObjectStore;

/// The types [`ObjectStore`](crate::ObjectStore) signatures name, imported by every
/// [`delegate_object_store!`](crate::delegate_object_store) expansion.
#[doc(hidden)]
pub mod delegate_prelude {
    pub use super::{
        CachedTestResult, DeltaCommit, ExportProvenance, GitSyncLanding, SnapshotDelta, StoreError,
    };
    pub use crate::graph_audit::{ContainerTally, UnresolvedEdge};
    pub use crate::{LanguageAdapter, TxHandle};
    pub use sace_model::{
        Commit, CommitId, Container, ContainerId, RefName, RuntimeEdge, ScopeKey, Snapshot,
        SnapshotId, SymbolId, SymbolVersion, VersionHash,
    };
    pub use std::collections::{BTreeMap, BTreeSet};
    pub use std::sync::Arc;
}

/// Deterministic in-memory MVCC store for DST, property tests, and fast unit tests.
#[derive(Debug, Default, Clone)]
pub struct MemoryStore {
    snapshots: BTreeMap<SnapshotId, Snapshot>,
    commits: BTreeMap<CommitId, Commit>,
    refs: BTreeMap<RefName, CommitId>,
    pins: BTreeMap<String, BTreeSet<SnapshotId>>,
    /// Observed-runtime call edges keyed by `(from, to, observed_by)`.
    runtime_edges: BTreeMap<(SymbolId, SymbolId, String), RuntimeEdge>,
    /// Git SHA -> SACE commit (`record_git_sha`).
    git_shas: BTreeMap<String, CommitId>,
    /// Tracking ref -> `(git_sha, commit_id)` cursor (`record_git_ref_cursor`, #55).
    git_ref_cursors: BTreeMap<RefName, (String, CommitId)>,
    /// Commit -> exact `(git_sha, prefix)` checkout provenance (`record_git_checkout_provenance`).
    git_checkout_provenance: BTreeMap<CommitId, (String, String)>,
    /// Export receipts keyed by `(symbol_id, version_hash)` (#56).
    export_receipts: BTreeMap<(SymbolId, VersionHash), ExportProvenance>,
    /// Bounded LRU content-addressed test result cache (`models/test_cache.qnt`).
    test_result_cache: BTreeMap<String, CachedTestResult>,
    /// Budget and freshness policy for `test_result_cache`.
    test_cache_config: TestCacheConfig,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Override the test-cache byte budget, entry ceiling, and freshness TTL (for tests/DST).
    pub const fn set_test_cache_config(&mut self, config: TestCacheConfig) {
        self.test_cache_config = config;
    }

    /// Initialize a repository with an initial root snapshot and a `main` ref.
    pub fn init_with_root(root_snapshot: Snapshot, ref_name: &str) -> (Self, CommitId) {
        let mut store = Self::new();
        let snap_id = store.insert_snapshot(root_snapshot);
        let root_commit = Commit::new(vec![], snap_id, "system", 0, BTreeSet::new());
        let cid = store.insert_commit(root_commit);
        // A fresh store has no refs, so this is the `expected = None` CAS that always succeeds.
        store.refs.insert(ref_name.to_string(), cid.clone());
        (store, cid)
    }

    /// Helper: current snapshot pointed to by `ref_name`.
    pub fn head_snapshot(&self, ref_name: &str) -> Result<(Commit, Snapshot), StoreError> {
        let cid = self.get_ref(ref_name)?;
        let commit = self.get_commit(&cid)?;
        let snap = self.get_snapshot(&commit.snapshot_id)?;
        Ok((commit, snap))
    }

    pub fn snapshot_count(&self) -> usize {
        self.snapshots.len()
    }

    fn insert_snapshot(&mut self, mut snapshot: Snapshot) -> SnapshotId {
        if snapshot.snapshot_id.is_empty() {
            snapshot.compute_id();
        }
        let id = snapshot.snapshot_id.clone();
        self.snapshots.entry(id.clone()).or_insert(snapshot);
        id
    }

    fn insert_commit(&mut self, commit: Commit) -> CommitId {
        let id = commit.commit_id.clone();
        self.commits.entry(id.clone()).or_insert(commit);
        id
    }
}

impl ObjectStore for MemoryStore {
    fn put_snapshot(&mut self, snapshot: Snapshot) -> Result<SnapshotId, StoreError> {
        Ok(self.insert_snapshot(snapshot))
    }

    fn record_runtime_edges(&mut self, edges: &[RuntimeEdge]) -> Result<usize, StoreError> {
        for e in edges {
            self.runtime_edges.insert(
                (e.from.clone(), e.to.clone(), e.observed_by.clone()),
                e.clone(),
            );
        }
        Ok(edges.len())
    }

    fn runtime_edges_to(&self, target_id: &str) -> Result<Vec<RuntimeEdge>, StoreError> {
        Ok(self
            .runtime_edges
            .values()
            .filter(|e| e.to == target_id)
            .cloned()
            .collect())
    }

    fn record_git_sha(&mut self, git_sha: &str, commit_id: &str) -> Result<(), StoreError> {
        let sha = normalized_git_sha(git_sha)?;
        self.git_shas.insert(sha, commit_id.to_string());
        Ok(())
    }

    fn record_git_checkout_provenance(
        &mut self,
        commit_id: &str,
        git_sha: &str,
        prefix: &str,
    ) -> Result<(), StoreError> {
        let sha = normalized_git_sha(git_sha)?;
        self.git_checkout_provenance
            .insert(commit_id.to_string(), (sha, prefix.to_string()));
        Ok(())
    }

    fn git_checkout_provenance(
        &self,
        commit_id: &str,
    ) -> Result<Option<(String, String)>, StoreError> {
        Ok(self.git_checkout_provenance.get(commit_id).cloned())
    }

    fn resolve_git_sha(&self, sha_or_prefix: &str) -> Result<Option<CommitId>, StoreError> {
        let prefix = sha_or_prefix.trim().to_ascii_lowercase();
        if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(None);
        }
        let hits: Vec<(&String, &CommitId)> = self
            .git_shas
            .range(prefix.clone()..)
            .take_while(|(sha, _)| sha.starts_with(&prefix))
            .take(3)
            .collect();
        match hits.as_slice() {
            [] => Ok(None),
            [(_, cid)] => Ok(Some((*cid).clone())),
            many => Err(StoreError::Backend(format!(
                "ambiguous git SHA prefix `{prefix}`: matches {}",
                many.iter()
                    .map(|(sha, _)| sha.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    fn record_git_ref_cursor(
        &mut self,
        ref_name: &str,
        git_sha: &str,
        commit_id: &str,
    ) -> Result<(), StoreError> {
        let sha = normalized_git_sha(git_sha)?;
        self.git_ref_cursors
            .insert(ref_name.to_string(), (sha, commit_id.to_string()));
        Ok(())
    }

    fn git_shas_for_commit(&self, commit_id: &str) -> Result<Vec<String>, StoreError> {
        Ok(self
            .git_shas
            .iter()
            .filter(|(_, cid)| cid.as_str() == commit_id)
            .map(|(sha, _)| sha.clone())
            .collect())
    }

    fn get_git_ref_cursor(&self, ref_name: &str) -> Result<Option<(String, CommitId)>, StoreError> {
        Ok(self.git_ref_cursors.get(ref_name).cloned())
    }

    fn runtime_edge_count(&self) -> Result<usize, StoreError> {
        Ok(self.runtime_edges.len())
    }

    fn record_export_provenance(
        &mut self,
        receipts: &[(SymbolId, VersionHash, ExportProvenance)],
    ) -> Result<(), StoreError> {
        for (sid, vh, prov) in receipts {
            self.export_receipts
                .insert((sid.clone(), vh.clone()), prov.clone());
        }
        Ok(())
    }

    fn lookup_export_provenance(
        &self,
        symbol_id: &str,
        version_hash: &str,
    ) -> Result<Option<ExportProvenance>, StoreError> {
        Ok(self
            .export_receipts
            .get(&(symbol_id.to_string(), version_hash.to_string()))
            .cloned())
    }

    fn get_cached_test_result(
        &self,
        cache_key: &str,
    ) -> Result<Option<CachedTestResult>, StoreError> {
        self.get_cached_test_result_at(cache_key, 0)
    }

    fn get_cached_test_result_at(
        &self,
        cache_key: &str,
        now_ms: u64,
    ) -> Result<Option<CachedTestResult>, StoreError> {
        Ok(self
            .test_result_cache
            .get(cache_key)
            .filter(|entry| {
                entry.exit_code == 0
                    && (now_ms == 0
                        || !is_cache_entry_expired(
                            entry.last_used_at,
                            now_ms,
                            self.test_cache_config.ttl_ms,
                        ))
            })
            .cloned())
    }

    fn put_cached_test_result(
        &mut self,
        cache_key: &str,
        entry: &CachedTestResult,
    ) -> Result<(), StoreError> {
        check_cacheable_test_result(entry)?;
        let size = cached_test_raw_bytes(cache_key, entry);
        if self.test_cache_config.max_entries == 0 || size > self.test_cache_config.max_bytes {
            return Ok(());
        }
        self.test_result_cache
            .insert(cache_key.to_string(), entry.clone());
        let _ = self.prune_test_cache(
            entry.last_used_at,
            TestCachePruneOptions {
                max_age_ms: Some(self.test_cache_config.ttl_ms),
                max_bytes: Some(self.test_cache_config.max_bytes),
            },
        )?;
        Ok(())
    }

    fn get_snapshot(&self, id: &str) -> Result<Snapshot, StoreError> {
        self.snapshots
            .get(id)
            .cloned()
            .ok_or_else(|| StoreError::SnapshotNotFound(id.to_string()))
    }

    fn get_container_slice(
        &self,
        snapshot_id: &str,
        container_ids: &BTreeSet<ContainerId>,
    ) -> Result<Snapshot, StoreError> {
        let snapshot = self
            .snapshots
            .get(snapshot_id)
            .ok_or_else(|| StoreError::SnapshotNotFound(snapshot_id.to_string()))?;
        Ok(Snapshot {
            snapshot_id: snapshot_id.to_string(),
            containers: container_ids
                .iter()
                .filter_map(|id| snapshot.containers.get(id).map(|c| (id.clone(), c.clone())))
                .collect(),
            symbols: snapshot
                .live_symbols()
                .filter(|(_, sv)| container_ids.contains(&sv.container_id))
                .map(|(id, sv)| (id.clone(), sv.clone()))
                .collect(),
        })
    }

    fn has_snapshot(&self, id: &str) -> bool {
        self.snapshots.contains_key(id)
    }

    fn put_commit(&mut self, commit: Commit) -> Result<CommitId, StoreError> {
        // `seq` is the commit generation number the bounded DAG walks rely on (#26).
        crate::dag::check_commit_seq(self, &commit)?;
        Ok(self.insert_commit(commit))
    }

    fn get_commit(&self, id: &str) -> Result<Commit, StoreError> {
        self.commits
            .get(id)
            .cloned()
            .ok_or_else(|| StoreError::CommitNotFound(id.to_string()))
    }

    fn get_ref(&self, name: &str) -> Result<CommitId, StoreError> {
        self.refs
            .get(name)
            .cloned()
            .ok_or_else(|| StoreError::RefNotFound(name.to_string()))
    }

    fn list_refs(&self) -> BTreeMap<RefName, CommitId> {
        self.refs.clone()
    }

    fn delete_ref(&mut self, name: &str) -> Result<CommitId, StoreError> {
        self.refs
            .remove(name)
            .ok_or_else(|| StoreError::RefNotFound(name.to_string()))
    }

    fn cas_ref(
        &mut self,
        name: &str,
        expected: Option<&str>,
        new_commit: CommitId,
    ) -> Result<(), StoreError> {
        let current = self.refs.get(name).map(String::as_str);
        if current != expected {
            return Err(StoreError::CasFailed {
                ref_name: name.to_string(),
                expected: expected.map(ToString::to_string),
                actual: current.map(ToString::to_string),
            });
        }
        self.refs.insert(name.to_string(), new_commit);
        Ok(())
    }

    fn ancestors(&self, commit_id: &str) -> Result<BTreeSet<CommitId>, StoreError> {
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        if !self.commits.contains_key(commit_id) {
            return Err(StoreError::CommitNotFound(commit_id.to_string()));
        }
        visited.insert(commit_id.to_string());
        queue.push_back(commit_id.to_string());
        while let Some(cid) = queue.pop_front() {
            if let Some(commit) = self.commits.get(&cid) {
                for parent in &commit.parents {
                    if visited.insert(parent.clone()) {
                        queue.push_back(parent.clone());
                    }
                }
            }
        }
        Ok(visited)
    }

    fn pin_snapshot(&mut self, pin_id: &str, snapshot_id: SnapshotId) -> Result<(), StoreError> {
        self.pins
            .entry(pin_id.to_string())
            .or_default()
            .insert(snapshot_id);
        Ok(())
    }

    fn narrow_pin(&mut self, pin_id: &str, keep_snapshot: SnapshotId) -> Result<(), StoreError> {
        let mut set = BTreeSet::new();
        set.insert(keep_snapshot);
        self.pins.insert(pin_id.to_string(), set);
        Ok(())
    }

    fn unpin(&mut self, pin_id: &str) {
        self.pins.remove(pin_id);
    }

    fn gc_sweep(&mut self) -> usize {
        let mut roots: BTreeSet<SnapshotId> = BTreeSet::new();
        // Every active ref's snapshot is a GC root (and callers can pin historical snapshots explicitly).
        for cid in self.refs.values() {
            if let Some(commit) = self.commits.get(cid) {
                roots.insert(commit.snapshot_id.clone());
            }
        }
        for pinned_set in self.pins.values() {
            for snap_id in pinned_set {
                roots.insert(snap_id.clone());
            }
        }
        let before = self.snapshots.len();
        self.snapshots.retain(|sid, _| roots.contains(sid));
        before - self.snapshots.len()
    }
}

impl TestCacheStore for MemoryStore {
    fn test_cache_stats(&self) -> Result<TestCacheStats, StoreError> {
        let mut raw_bytes = 0u64;
        let mut oldest: Option<u64> = None;
        let mut newest: Option<u64> = None;
        for (key, entry) in &self.test_result_cache {
            raw_bytes = raw_bytes.saturating_add(cached_test_raw_bytes(key, entry));
            oldest = Some(oldest.map_or(entry.last_used_at, |cur| cur.min(entry.last_used_at)));
            newest = Some(newest.map_or(entry.last_used_at, |cur| cur.max(entry.last_used_at)));
        }
        Ok(TestCacheStats {
            entries: self.test_result_cache.len(),
            stored_bytes: raw_bytes,
            raw_bytes,
            max_bytes: self.test_cache_config.max_bytes,
            max_entries: self.test_cache_config.max_entries,
            ttl_ms: self.test_cache_config.ttl_ms,
            oldest_used_at: oldest,
            newest_used_at: newest,
            db_file_bytes: 0,
        })
    }

    fn clear_test_cache(&mut self) -> Result<usize, StoreError> {
        let count = self.test_result_cache.len();
        self.test_result_cache.clear();
        Ok(count)
    }

    fn prune_test_cache(
        &mut self,
        now_ms: u64,
        options: TestCachePruneOptions,
    ) -> Result<TestCachePruneReport, StoreError> {
        let ttl = options.max_age_ms.unwrap_or(self.test_cache_config.ttl_ms);
        let budget = options
            .max_bytes
            .unwrap_or(self.test_cache_config.max_bytes);
        let mut evicted_expired = 0usize;
        let mut evicted_lru = 0usize;
        let mut freed_bytes = 0u64;
        if now_ms > 0 && ttl > 0 {
            let expired: Vec<(String, u64)> = self
                .test_result_cache
                .iter()
                .filter(|(_, e)| is_cache_entry_expired(e.last_used_at, now_ms, ttl))
                .map(|(k, e)| (k.clone(), cached_test_raw_bytes(k, e)))
                .collect();
            for (key, bytes) in expired {
                if self.test_result_cache.remove(&key).is_some() {
                    evicted_expired += 1;
                    freed_bytes = freed_bytes.saturating_add(bytes);
                }
            }
        }
        let mut total_bytes: u64 = self
            .test_result_cache
            .iter()
            .map(|(k, e)| cached_test_raw_bytes(k, e))
            .fold(0u64, u64::saturating_add);
        while self.test_result_cache.len() > self.test_cache_config.max_entries
            || total_bytes > budget
        {
            let oldest = self
                .test_result_cache
                .iter()
                .min_by(|(k1, e1), (k2, e2)| {
                    (e1.last_used_at, e1.created_at, k1.as_str()).cmp(&(
                        e2.last_used_at,
                        e2.created_at,
                        k2.as_str(),
                    ))
                })
                .map(|(k, e)| (k.clone(), cached_test_raw_bytes(k, e)));
            match oldest {
                Some((key, bytes)) => {
                    self.test_result_cache.remove(&key);
                    evicted_lru += 1;
                    freed_bytes = freed_bytes.saturating_add(bytes);
                    total_bytes = total_bytes.saturating_sub(bytes);
                }
                None => break,
            }
        }
        Ok(TestCachePruneReport {
            evicted_expired,
            evicted_lru,
            freed_bytes,
            remaining_entries: self.test_result_cache.len(),
            remaining_bytes: total_bytes,
        })
    }

    fn export_test_cache_entries(&self) -> Result<Vec<TestCacheExportEntry>, StoreError> {
        Ok(self
            .test_result_cache
            .iter()
            .filter(|(_, e)| e.exit_code == 0)
            .map(|(k, e)| TestCacheExportEntry {
                cache_key: k.clone(),
                entry: e.clone(),
            })
            .collect())
    }

    fn import_test_cache_entries(
        &mut self,
        entries: &[TestCacheExportEntry],
    ) -> Result<usize, StoreError> {
        for item in entries {
            check_cacheable_test_result(&item.entry)?;
        }
        if self.test_cache_config.max_bytes == 0 || self.test_cache_config.max_entries == 0 {
            return Ok(0);
        }
        let mut imported = 0usize;
        for item in entries {
            let size = cached_test_raw_bytes(&item.cache_key, &item.entry);
            if size > self.test_cache_config.max_bytes {
                continue;
            }
            self.test_result_cache
                .insert(item.cache_key.clone(), item.entry.clone());
            imported += 1;
        }
        let _ = self.prune_test_cache(
            0,
            TestCachePruneOptions {
                max_age_ms: Some(0),
                max_bytes: Some(self.test_cache_config.max_bytes),
            },
        )?;
        Ok(imported)
    }
}

#[cfg(test)]
mod commit_delta_full_pin_tests;

/// The commits of `heads` and their `ancestors` whose id starts with `prefix`, sorted, at most
/// `limit`: the default [`ObjectStore::commits_with_prefix`].
#[doc(hidden)]
pub fn reachable_with_prefix<'a>(
    heads: impl Iterator<Item = &'a CommitId>,
    ancestors: impl Fn(&str) -> Result<BTreeSet<CommitId>, StoreError>,
    prefix: &str,
    limit: usize,
) -> Result<Vec<CommitId>, StoreError> {
    let mut found = BTreeSet::new();
    for head in heads {
        let mut ids = ancestors(head)?;
        ids.insert(head.clone());
        found.extend(ids.into_iter().filter(|id| id.starts_with(prefix)));
    }
    Ok(found.into_iter().take(limit).collect())
}

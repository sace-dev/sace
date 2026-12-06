use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::model::Diagnostic;
use crate::ra_daemon::RaDaemon;
use crate::rustc_direct::FlagCache;

use super::mirror::configured_dir;
use super::snapshot_mirror::SnapshotMirrorFiles;
use super::{mirror_watermark_path, read_watermark, write_watermark};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Engine {
    Auto,
    Rustc,
    Ra,
    Hybrid,
    Cargo,
}

impl Engine {
    pub(crate) fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Some(Engine::Auto),
            "rustc" => Some(Engine::Rustc),
            "ra" | "rust-analyzer" => Some(Engine::Ra),
            "hybrid" => Some(Engine::Hybrid),
            "cargo" => Some(Engine::Cargo),
            _ => None,
        }
    }

    /// Per-request `engine` param, else `SACE_RS_ENGINE`, else `auto`.
    pub(crate) fn select(param: Option<&str>) -> Result<Self, String> {
        let raw = match param {
            Some(p) => p.to_string(),
            None => std::env::var("SACE_RS_ENGINE").unwrap_or_default(),
        };
        Engine::parse(&raw).ok_or_else(|| {
            format!("unknown Rust validation engine `{raw}` (expected auto|rustc|ra|hybrid|cargo)")
        })
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Engine::Auto => "auto",
            Engine::Rustc => "rustc",
            Engine::Ra => "ra",
            Engine::Hybrid => "hybrid",
            Engine::Cargo => "cargo",
        }
    }
}

/// Everything `validate_scoped` reports besides the diagnostics themselves.
#[derive(Debug)]
pub(crate) struct Validation {
    pub diagnostics: Vec<Diagnostic>,
    pub engine: Engine,
    /// What actually produced the verdict: `syn`, `cargo`, `cargo-capture`, `rustc-direct`, `ra`,
    /// `ra+rustc-direct`, `ra+cargo-capture`.
    pub backend: String,
    pub soundness: &'static str,
    pub backend_ms: u128,
    pub ra_ms: Option<u128>,
    pub rustc_ms: Option<u128>,
    /// RA was asked but the verdict came from rustc (fault / not ready / untrusted).
    pub escalated: bool,
    pub note: Option<String>,
    pub ra_fault: Option<String>,
    pub ra_pid: Option<u32>,
    pub ra_rss_kib: Option<u64>,
    pub ra_requests: Option<u64>,
    pub ra_open_docs: Option<usize>,
    pub ra_stale_discarded: Option<u64>,
    /// Test, bench and example targets were checked too (`--all-targets`).
    pub all_targets: bool,
    /// The Cargo manifest dir of every group that was checked.
    pub manifest_dirs: Vec<String>,
    /// Workspace packages checked with `-p` (affected subgraph), or `None` when the whole
    /// workspace (`--workspace`) or a single standalone crate was checked.
    pub packages: Option<Vec<String>>,
}

impl Validation {
    pub(super) fn new(engine: Engine) -> Self {
        Self {
            diagnostics: Vec::new(),
            engine,
            backend: "syn".into(),
            soundness: "StaticSound",
            backend_ms: 0,
            ra_ms: None,
            rustc_ms: None,
            escalated: false,
            note: None,
            ra_fault: None,
            ra_pid: None,
            ra_rss_kib: None,
            ra_requests: None,
            ra_open_docs: None,
            ra_stale_discarded: None,
            all_targets: false,
            manifest_dirs: Vec::new(),
            packages: None,
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        json!({
            "diagnostics": self.diagnostics,
            "engine": self.engine.name(),
            "backend": self.backend,
            "soundness": self.soundness,
            "backend_ms": u64::try_from(self.backend_ms).unwrap_or(u64::MAX),
            // Kept for older clients: the wall time of whatever backend ran.
            "cargo_ms": u64::try_from(self.backend_ms).unwrap_or(u64::MAX),
            "ra_ms": self.ra_ms.map(|v| u64::try_from(v).unwrap_or(u64::MAX)),
            "rustc_ms": self.rustc_ms.map(|v| u64::try_from(v).unwrap_or(u64::MAX)),
            "escalated": self.escalated,
            "note": self.note,
            "ra_fault": self.ra_fault,
            "ra_pid": self.ra_pid,
            "ra_rss_kib": self.ra_rss_kib,
            "ra_requests": self.ra_requests,
            "ra_open_docs": self.ra_open_docs,
            "ra_stale_discarded": self.ra_stale_discarded,
            "all_targets": self.all_targets,
            "manifest_dirs": self.manifest_dirs,
            "packages": self.packages,
        })
    }
}

#[derive(Debug)]
pub(super) struct RaSlot {
    pub(super) key: String,
    pub(super) daemon: RaDaemon,
}

/// Upper bound on entries in [`CheckState::parse_memo`] (each entry stores only a 32-byte
/// SHA-256 digest + optional syntax error instead of the full source text, issue #301).
pub(super) const MAX_PARSE_MEMO_ENTRIES: usize = 4096;

/// Upper bound on remembered container paths in [`CheckState::ctr_paths`] (issue #301).
pub(super) const MAX_CTR_PATHS_ENTRIES: usize = 16_384;

/// Upper bound on per-mirror maps in [`CheckState`] and [`MetaCache`] (issue #301).
pub(super) const MAX_MIRROR_CACHE_ENTRIES: usize = 64;

/// Upper bound on cached `cargo metadata` JSON trees in [`MetaCache::metadata`] (issue #301).
pub(super) const MAX_META_CACHE_ENTRIES: usize = 64;

/// Upper bound on cached workspace-root entries in [`MetaCache::ws_of`] (issue #301).
pub(super) const MAX_WS_OF_ENTRIES: usize = 512;

/// 32-byte SHA-256 digest for compact parse-memo deduplication (issue #301).
pub(super) fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

/// Deterministic, bounded O(log N) LRU cache backed by `BTreeMap` (issue #301).
#[derive(Debug)]
pub(super) struct BoundedLru<K, V> {
    pub(super) entries: BTreeMap<K, (u64, V)>,
    pub(super) by_tick: BTreeMap<u64, K>,
    pub(super) tick: u64,
    pub(super) max_entries: usize,
}

impl<K: Ord + Clone, V> BoundedLru<K, V> {
    pub(super) fn new(max_entries: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            by_tick: BTreeMap::new(),
            tick: 0,
            max_entries,
        }
    }

    pub(super) fn peek<Q>(&self, key: &Q) -> Option<&V>
    where
        K: std::borrow::Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.entries.get(key).map(|(_, v)| v)
    }

    pub(super) fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: std::borrow::Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.entries.contains_key(key)
    }

    pub(super) fn get<Q>(&mut self, key: &Q) -> Option<&V>
    where
        K: std::borrow::Borrow<Q>,
        Q: Ord + ?Sized,
    {
        let (owned_key, old_tick) = {
            let (k, (t, _)) = self.entries.get_key_value(key)?;
            (k.clone(), *t)
        };
        self.by_tick.remove(&old_tick);
        self.tick = self.tick.wrapping_add(1);
        self.by_tick.insert(self.tick, owned_key);
        let (t, v) = self.entries.get_mut(key)?;
        *t = self.tick;
        Some(v)
    }

    pub(super) fn insert(&mut self, key: K, value: V) {
        if self.max_entries == 0 {
            return;
        }
        if let Some((old_tick, _)) = self.entries.remove(&key) {
            self.by_tick.remove(&old_tick);
        }
        while self.entries.len() >= self.max_entries {
            if let Some((_, oldest)) = self.by_tick.pop_first() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.by_tick.insert(self.tick, key.clone());
        self.entries.insert(key, (self.tick, value));
    }

    pub(super) fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: std::borrow::Borrow<Q>,
        Q: Ord + ?Sized,
    {
        let (old_tick, v) = self.entries.remove(key)?;
        self.by_tick.remove(&old_tick);
        Some(v)
    }

    pub(super) fn keys(&self) -> impl Iterator<Item = &K> {
        self.entries.keys()
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.entries.iter().map(|(k, (_, v))| (k, v))
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Cached whole-file `syn` parse result: `(sha256(text), optional (line, error))`.
type ParseMemoEntry = ([u8; 32], Option<(u32, String)>);

pub(crate) struct CheckState {
    /// Import roots and the `cargo metadata` cache of the `cargo check` side. The AST side
    /// (import, analysis, move planning) keeps its OWN [`MetaCache`], so it never waits on this
    /// state (and on a running `cargo check`).
    pub(crate) meta: MetaCache,
    /// Explicit scratch root of this adapter instance (a registry slot's private dir), else
    /// `SACE_RS_SCRATCH_DIR`, else a per-process temp dir.
    pub(crate) scratch_dir: Option<PathBuf>,
    /// Explicit Cargo target root of this adapter instance, else `SACE_RS_TARGET_DIR`, else a
    /// shared temp dir.
    pub(crate) target_dir: Option<PathBuf>,
    /// `container_id` -> `path_meta` of every Rust container seen (bounded LRU), so a container
    /// deleted from a later snapshot (`delete_container`) can still be routed and removed from
    /// the mirror.
    pub(super) ctr_paths: BoundedLru<String, String>,
    /// Per-process scratch parent directories created when `SACE_RS_SCRATCH_DIR` is unset;
    /// removed on drop so concurrent adapter processes stay isolated without leaking temp space.
    pub(super) owned_scratches: BTreeSet<PathBuf>,
    /// Overlay paths written into each scratch dir on the previous run (bounded LRU).
    pub(super) last_overlay: BoundedLru<PathBuf, BTreeSet<String>>,
    /// Cargo manifests found when the scratch tree was seeded, keyed by the mirror root (bounded LRU).
    pub(super) mirrored_manifests: BoundedLru<PathBuf, BTreeSet<String>>,
    /// Last overlay checksums and the original source roots of snapshot mirrors (bounded LRU).
    pub(super) snapshot_mirrors: BoundedLru<PathBuf, SnapshotMirrorFiles>,
    /// Hash of the workspace `Cargo.lock` last copied into each scratch dir (bounded LRU).
    pub(super) lock_source: BoundedLru<PathBuf, String>,
    /// Last whole-file `syn` verdict per projected path (`None` = parses), keyed by 32-byte
    /// SHA-256 digest of the projected text (bounded LRU, issue #301).
    pub(super) parse_memo: BoundedLru<String, ParseMemoEntry>,
    /// Captured direct-`rustc` flags (bounded LRU).
    pub(super) flags: FlagCache,
    /// The (single) warm rust-analyzer daemon.
    pub(super) ra: Option<RaSlot>,
    /// Mtime watermark per mirror root (#296, bounded LRU): when the latest `cargo check` over
    /// that mirror finished (persisted beside it, see [`mirror_watermark_path`], so a restart
    /// keeps it). Cargo stamps a unit with its build start and re-runs rustc only for sources
    /// strictly newer, so a changed file of this mirror must land past it; other mirrors, slots
    /// and repositories never move it.
    pub(super) mirror_mtimes: BoundedLru<PathBuf, SystemTime>,
    /// Cached baseline diagnostics for unmodified snapshots (#317, bounded LRU).
    pub(super) baseline_cache: BoundedLru<String, Vec<Diagnostic>>,
}

impl Default for CheckState {
    fn default() -> Self {
        Self {
            meta: MetaCache::default(),
            scratch_dir: None,
            target_dir: None,
            ctr_paths: BoundedLru::new(MAX_CTR_PATHS_ENTRIES),
            owned_scratches: BTreeSet::new(),
            last_overlay: BoundedLru::new(MAX_MIRROR_CACHE_ENTRIES),
            mirrored_manifests: BoundedLru::new(MAX_MIRROR_CACHE_ENTRIES),
            snapshot_mirrors: BoundedLru::new(MAX_MIRROR_CACHE_ENTRIES),
            lock_source: BoundedLru::new(MAX_MIRROR_CACHE_ENTRIES),
            parse_memo: BoundedLru::new(MAX_PARSE_MEMO_ENTRIES),
            flags: FlagCache::default(),
            ra: None,
            mirror_mtimes: BoundedLru::new(MAX_MIRROR_CACHE_ENTRIES),
            baseline_cache: BoundedLru::new(MAX_MIRROR_CACHE_ENTRIES),
        }
    }
}

impl std::fmt::Debug for CheckState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CheckState")
            .field("roots", &self.meta.roots)
            .finish_non_exhaustive()
    }
}

impl Drop for CheckState {
    fn drop(&mut self) {
        if let Some(slot) = self.ra.take() {
            slot.daemon.shutdown();
        }
        for dir in &self.owned_scratches {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

impl CheckState {
    pub(crate) fn note_root(&mut self, root: &Path) {
        self.meta.note_root(root);
    }

    /// Whether the scratch root is explicit (shared by every check of this instance and kept),
    /// rather than a per-process temp dir removed on drop.
    pub(super) fn explicit_scratch(&self) -> bool {
        self.scratch_dir.is_some() || std::env::var_os("SACE_RS_SCRATCH_DIR").is_some()
    }

    /// The scratch root: [`Self::scratch_dir`], else `SACE_RS_SCRATCH_DIR`, else a temp dir.
    pub(super) fn scratch_root(&self) -> PathBuf {
        configured_dir(
            self.scratch_dir.as_deref(),
            "SACE_RS_SCRATCH_DIR",
            "scratch",
        )
    }

    /// The Cargo target root: [`Self::target_dir`], else `SACE_RS_TARGET_DIR`, else a temp dir.
    pub(super) fn target_root(&self) -> PathBuf {
        configured_dir(self.target_dir.as_deref(), "SACE_RS_TARGET_DIR", "target")
    }

    /// The mtime watermark of `mirror` (#296): when the latest `cargo check` over it finished,
    /// from this state, else as an earlier process persisted it beside the mirror, else the
    /// epoch. A changed file written into this mirror must land strictly past it.
    pub(super) fn mirror_mtime_floor(&mut self, mirror: &Path) -> SystemTime {
        if let Some(at) = self.mirror_mtimes.get(mirror) {
            return *at;
        }
        let at = read_watermark(&mirror_watermark_path(mirror)).unwrap_or(UNIX_EPOCH);
        self.mirror_mtimes.insert(mirror.to_path_buf(), at);
        at
    }

    /// Record that a `cargo check` over `mirror` finished at `finished` (#296): raises (never
    /// lowers) its watermark, here and beside the mirror.
    pub(super) fn note_mirror_build(&mut self, mirror: &Path, finished: SystemTime) {
        let at = self.mirror_mtime_floor(mirror).max(finished);
        self.mirror_mtimes.insert(mirror.to_path_buf(), at);
        write_watermark(&mirror_watermark_path(mirror), at);
    }
}

/// Import roots plus the `cargo metadata` / workspace-membership cache. Cheap to keep twice:
/// the `cargo check` side owns one inside [`CheckState`], the AST side owns another, so a
/// parse, an analysis or a move plan never waits for a running `cargo check`.
#[derive(Debug)]
pub(crate) struct MetaCache {
    /// Import roots seen by this adapter (canonical), most recent last.
    pub(crate) roots: Vec<PathBuf>,
    /// `cargo metadata` per manifest dir (bounded LRU, shared via `Arc` to avoid deep cloning
    /// multi-MB JSON trees across callers, issue #301), keyed by the [`membership_key`] of its
    /// manifests.
    pub(super) metadata: BoundedLru<PathBuf, (String, std::sync::Arc<Value>)>,
    /// Package dir -> (its Cargo workspace root (canonical), [`membership_key`] at the time),
    /// learned from `cargo metadata` (bounded LRU): one metadata call answers every member of
    /// that workspace, and an edited `members` / `exclude` (or a new outer `[workspace]`)
    /// invalidates the entry.
    pub(super) ws_of: BoundedLru<PathBuf, (PathBuf, String)>,
    /// Snapshot-mirror root -> the build-inputs key of its graph-backed manifests
    /// ([`SnapshotMirrorFiles::build_inputs_key`]), part of every [`membership_key`] below it
    /// (bounded LRU).
    pub(super) mirror_keys: BoundedLru<PathBuf, String>,
}

impl Default for MetaCache {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            metadata: BoundedLru::new(MAX_META_CACHE_ENTRIES),
            ws_of: BoundedLru::new(MAX_WS_OF_ENTRIES),
            mirror_keys: BoundedLru::new(MAX_MIRROR_CACHE_ENTRIES),
        }
    }
}

impl MetaCache {
    pub(crate) fn note_root(&mut self, root: &Path) {
        let root = sace_host::canonical_plain(root).unwrap_or_else(|_| root.to_path_buf());
        self.roots.retain(|r| r != &root);
        self.roots.push(root);
    }
}

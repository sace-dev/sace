//! Multi-repo registry mapping `repo_id` to its isolated `SQLite` WAL DB, read pool, compiler pool, and event bus.

use crate::adapter_pin::{self, AdapterPin};
use crate::events::EventHub;
use crate::promote::AdapterSpec;
use crate::reload::{FileFingerprint, WatchState};
use sace_engine::Clock;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

mod adapters;
mod handle;
mod import;
mod persistence;
mod promote;
mod source_refresh;
mod types;

#[cfg(test)]
mod tests;

pub(crate) use adapters::spawn_adapters_checked;
pub use adapters::{
    FAST_SLOT, GUARD_SLOT, LiveRouters, adapter_cache_root, adapter_slot_dirs, probe_adapters,
    registration_adapters, spawn_adapters_with_layout, worker_slot,
};
pub use handle::{AdapterResidency, RepoHandle};
pub(crate) use persistence::{fsync_dir, write_atomic};
pub use promote::{AddAdaptersOutcome, AddAdaptersRequest, RepinOutcome};
pub use types::{
    BUILTIN_ADAPTER, DEFAULT_ADAPTER_IDLE_SECS, DEFAULT_TWO_PHASE_MAX_SYMBOLS, ImportOutcome,
    MAX_REPO_ID_LEN, REGISTRY_FILE, REGISTRY_FORMAT_VERSION, RegistryConfig, RegistryError,
    RegistryReload, TRACKING_REF, is_builtin_adapter, parse_adapter_spec, parse_adapter_specs,
    validate_repo_id,
};

use adapters::effective_adapters;
use import::recover_initial_imports;
use persistence::{db_path_in, load_entries, open_store};
use promote::MAX_STALE_REOPENS;
use types::{OpenRepo, RegistryState};

/// Descriptor of one registered repository hosted by `sace-server`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoEntry {
    pub repo_id: String,
    /// Always `{data_dir}/{repo_id}.sace.db`; [`RepoRegistry::new_entry`] derives it.
    pub db_path: PathBuf,
    pub repo_root: Option<PathBuf>,
    /// Optional interval for pulling origin/main into the SACE graph.
    pub auto_sync_secs: Option<u64>,
    /// Coverage at this repository's initial import.
    pub import_manifest: Option<Arc<crate::import_manifest::ImportManifest>>,
    /// Language adapter sidecars as `(language, [program, args...])`. A pinned sidecar's command
    /// points into its pinned bundle (see [`crate::adapter_pin`]).
    pub adapters: Vec<(String, Vec<String>)>,
    /// Pinned bundles by language (issue #139); a stdio adapter without one runs from the path
    /// its command names (registered before pinning, or with `--no-pin`).
    pub pins: BTreeMap<String, AdapterPin>,
}

/// Multi-repo registry (one `SQLite` WAL DB per repo, lazy open, bounded LRU eviction).
pub struct RepoRegistry {
    config: RegistryConfig,
    clock: Arc<dyn Clock>,
    state: Mutex<RegistryState>,
    /// Per-repo event buses; one bus per registered repo, independent of handle lifetime. The
    /// SAME hub is shared with [`crate::AppState::events`], so every commit published by the
    /// HTTP layers reaches [`RepoHandle::events`] subscribers too.
    events: Arc<EventHub>,
    /// `false` for [`Self::new`]: metadata lives in memory only.
    persist_metadata: bool,
}

impl RepoRegistry {
    /// Create `data_dir` if needed and load `registry.json`, failing loudly on corrupt metadata.
    pub fn open(config: RegistryConfig, clock: Arc<dyn Clock>) -> Result<Self, RegistryError> {
        let events = Arc::new(EventHub::with_capacity(
            config.event_ring_capacity,
            config.event_broadcast_capacity,
        ));
        Self::open_with_events(config, clock, events)
    }

    /// [`Self::open`] publishing into an existing (shared) [`EventHub`].
    pub fn open_with_events(
        config: RegistryConfig,
        clock: Arc<dyn Clock>,
        events: Arc<EventHub>,
    ) -> Result<Self, RegistryError> {
        fs::create_dir_all(&config.data_dir).map_err(|source| RegistryError::Io {
            path: config.data_dir.clone(),
            source: Arc::new(source),
        })?;
        let registry_path = config.data_dir.join(REGISTRY_FILE);
        let fingerprint =
            FileFingerprint::of(&registry_path).map_err(|source| RegistryError::Io {
                path: registry_path.clone(),
                source: Arc::new(source),
            })?;
        recover_initial_imports(&config.data_dir)?;
        let entries = load_entries(&config.data_dir)?;
        let mut watch = WatchState::default();
        watch.applied(fingerprint);
        let registry = Self {
            config,
            clock,
            events,
            persist_metadata: true,
            state: Mutex::new(RegistryState {
                entries,
                watch,
                ..RegistryState::default()
            }),
        };
        // Crash recovery: settle every promotion journal left by a crash between a promotion
        // commit and its `registry.json` update before serving anything.
        let ids: Vec<String> = registry.state().entries.keys().cloned().collect();
        for repo_id in ids {
            registry
                .recover_promotion(&repo_id)
                .map_err(|e| RegistryError::Metadata {
                    path: crate::promote::journal_path(&registry.config.data_dir, &repo_id),
                    message: e.to_string(),
                })?;
        }
        Ok(registry)
    }

    /// Ephemeral registry for tests and scaffolding: metadata is never written, repo DBs live in a
    /// fresh `{temp_dir}/sace-registry-ephemeral-{pid}-{n}` created on first open. Production
    /// servers use [`Self::open`] / [`Self::open_at`].
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let data_dir = std::env::temp_dir().join(format!(
            "sace-registry-ephemeral-{}-{n}",
            std::process::id()
        ));
        let config = RegistryConfig::new(data_dir);
        let events = Arc::new(EventHub::with_capacity(
            config.event_ring_capacity,
            config.event_broadcast_capacity,
        ));
        Self {
            config,
            clock: Arc::new(sace_sgp::SystemClock),
            state: Mutex::new(RegistryState::default()),
            events,
            persist_metadata: false,
        }
    }

    /// [`Self::open`] at `data_dir` with default limits and the wall clock for commit timestamps.
    pub fn open_at(data_dir: impl Into<PathBuf>) -> Result<Self, RegistryError> {
        Self::open(
            RegistryConfig::new(data_dir),
            Arc::new(sace_sgp::SystemClock),
        )
    }

    fn state(&self) -> MutexGuard<'_, RegistryState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn config(&self) -> &RegistryConfig {
        &self.config
    }

    /// The registry-wide event hub (shared with [`crate::AppState::events`]).
    pub fn event_hub(&self) -> &Arc<EventHub> {
        &self.events
    }

    /// The injected clock (commit timestamps, lease math, duration metrics).
    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    pub fn registry_path(&self) -> PathBuf {
        self.config.data_dir.join(REGISTRY_FILE)
    }

    /// `{data_dir}/{repo_id}.sace.db` for a valid `repo_id`.
    pub fn db_path_for(&self, repo_id: &str) -> Result<PathBuf, RegistryError> {
        validate_repo_id(repo_id)?;
        Ok(db_path_in(&self.config.data_dir, repo_id))
    }

    /// Build a [`RepoEntry`] whose `db_path` is derived from `repo_id`.
    pub fn new_entry(
        &self,
        repo_id: &str,
        repo_root: Option<PathBuf>,
        adapters: Vec<(String, Vec<String>)>,
    ) -> Result<RepoEntry, RegistryError> {
        Ok(RepoEntry {
            repo_id: repo_id.to_string(),
            db_path: self.db_path_for(repo_id)?,
            repo_root,
            auto_sync_secs: None,
            import_manifest: None,
            adapters,
            pins: BTreeMap::new(),
        })
    }

    /// With [`RegistryConfig::pin_adapters`], copy every not-yet-pinned stdio adapter of
    /// `adapters` into `{data_dir}/adapters/` and point its command at the copy, recording the
    /// pin in `pins`. Builtins and `PATH` programs are left as they are.
    pub(super) fn pin_specs(
        &self,
        adapters: &mut [AdapterSpec],
        pins: &mut BTreeMap<String, AdapterPin>,
    ) -> Result<(), RegistryError> {
        if !self.config.pin_adapters || !self.persist_metadata {
            return Ok(());
        }
        for (language, command) in adapters.iter_mut() {
            if pins.contains_key(language) {
                continue;
            }
            let pinned = adapter_pin::pin_command(&self.config.data_dir, language, command)
                .map_err(|e| RegistryError::Pin(format!("adapter `{language}`: {e}")))?;
            if let Some((argv, pin)) = pinned {
                *command = argv;
                pins.insert(language.clone(), pin);
            }
        }
        Ok(())
    }

    /// [`Self::pin_specs`] over an entry's own adapters and pins.
    pub(super) fn pin_entry(&self, entry: &mut RepoEntry) -> Result<(), RegistryError> {
        let mut adapters = std::mem::take(&mut entry.adapters);
        let result = self.pin_specs(&mut adapters, &mut entry.pins);
        entry.adapters = adapters;
        result
    }

    /// Explicitly (re-)pin `repo_id`'s stdio adapters from their SOURCE commands (issue #139):
    /// the only step that changes which adapter build a repo runs once pinned. `languages`
    /// selects adapters (empty = all). An unpinned adapter is pinned for the first time; a
    /// pinned one whose source changed gets a new pin beside the old one (never deleted, so a
    /// process still running it is undisturbed). Persists `registry.json` when anything changed;
    /// a running `serve` hot-swaps the repo's sidecars on its next registry reload.
    pub fn repin_adapters(
        &self,
        repo_id: &str,
        languages: &[String],
    ) -> Result<Vec<RepinOutcome>, RegistryError> {
        validate_repo_id(repo_id)?;
        self.merge_disk_edits();
        let entry = self
            .get_entry(repo_id)
            .ok_or_else(|| RegistryError::NotFound(repo_id.to_string()))?;
        if let Some(unknown) = languages
            .iter()
            .find(|l| !entry.adapters.iter().any(|(lang, _)| lang == *l))
        {
            return Err(RegistryError::Pin(format!(
                "repo `{repo_id}` has no adapter for language `{unknown}`"
            )));
        }
        let mut adapters = entry.adapters.clone();
        let mut pins = entry.pins.clone();
        let mut outcomes = Vec::new();
        for (language, command) in &mut adapters {
            if !languages.is_empty() && !languages.contains(language) {
                continue;
            }
            let previous = pins.get(language.as_str()).cloned();
            let source = previous
                .as_ref()
                .map_or_else(|| command.clone(), |pin| pin.source_command.clone());
            let pinned = adapter_pin::pin_command(&self.config.data_dir, language, &source)
                .map_err(|e| RegistryError::Pin(format!("adapter `{language}`: {e}")))?;
            let Some((argv, pin)) = pinned else {
                if previous.is_some() {
                    return Err(RegistryError::Pin(format!(
                        "adapter `{language}`: its source command {source:?} no longer names a \
                         bundle to pin (moved or deleted); the current pin is kept"
                    )));
                }
                continue;
            };
            let changed = previous.as_ref().is_none_or(|p| p.hash != pin.hash);
            outcomes.push(RepinOutcome {
                language: language.clone(),
                previous_hash: previous.map(|p| p.hash),
                hash: pin.hash.clone(),
                bundle: pin.bundle.clone(),
                changed,
            });
            *command = argv;
            pins.insert(language.clone(), pin);
        }
        if outcomes.iter().any(|o| o.changed) {
            self.set_adapters(repo_id, adapters, pins)
                .map_err(|e| RegistryError::Pin(e.to_string()))?;
        }
        Ok(outcomes)
    }

    pub(super) fn check_entry(&self, entry: &RepoEntry) -> Result<(), RegistryError> {
        let expected = self.db_path_for(&entry.repo_id)?;
        if entry.db_path == expected {
            Ok(())
        } else {
            Err(RegistryError::DbPathMismatch {
                repo_id: entry.repo_id.clone(),
                expected,
            })
        }
    }

    /// All registered repos, sorted by `repo_id`.
    pub fn list(&self) -> Vec<RepoEntry> {
        self.state().entries.values().cloned().collect()
    }

    pub fn get_entry(&self, repo_id: &str) -> Option<RepoEntry> {
        self.state().entries.get(repo_id).cloned()
    }

    /// Ids of the repos whose handles are currently open, sorted.
    pub fn open_repo_ids(&self) -> Vec<String> {
        self.state().open.keys().cloned().collect()
    }

    /// Every currently open handle WITHOUT refreshing its LRU stamp (for background work such
    /// as the lease reaper, which must not make idle repos look recently used). Holding the
    /// returned `Arc`s pins the handles; drop them promptly.
    pub fn open_repo_handles_snapshot(&self) -> Vec<Arc<RepoHandle>> {
        self.state()
            .open
            .values()
            .map(|open| Arc::clone(&open.handle))
            .collect()
    }

    /// Register `entry` and persist `registry.json`. The DB file is opened lazily. The live
    /// registry serves the repo as soon as this returns (no restart); out-of-process edits of
    /// `registry.json` are merged first so this write never drops them.
    pub fn register_repo(&self, mut entry: RepoEntry) -> Result<(), RegistryError> {
        self.check_entry(&entry)?;
        self.pin_entry(&mut entry)?;
        let _import_lock = self.import_lock(&entry.repo_id)?;
        self.merge_disk_edits();
        let mut state = self.state();
        let repo_id = entry.repo_id.clone();
        if state.entries.contains_key(&repo_id) || state.importing.contains(&repo_id) {
            return Err(RegistryError::AlreadyRegistered(repo_id));
        }
        state.entries.insert(repo_id.clone(), entry);
        if let Err(e) = self.persist(&mut state) {
            state.entries.remove(&repo_id);
            return Err(e);
        }
        Ok(())
    }

    /// Unregister `repo_id` and persist. Refused with [`RegistryError::Busy`] while its handle is
    /// in use. The repo's DB file is kept on disk (re-register to serve it again).
    pub fn unregister_repo(&self, repo_id: &str) -> Result<RepoEntry, RegistryError> {
        validate_repo_id(repo_id)?;
        let _import_lock = self.import_lock(repo_id)?;
        let (closed, removed) = {
            let mut state = self.state();
            if !state.entries.contains_key(repo_id) {
                return Err(RegistryError::NotFound(repo_id.to_string()));
            }
            if state.open.get(repo_id).is_some_and(|o| !o.is_idle()) {
                return Err(RegistryError::Busy(repo_id.to_string()));
            }
            let Some(entry) = state.entries.remove(repo_id) else {
                return Err(RegistryError::NotFound(repo_id.to_string()));
            };
            if let Err(e) = self.persist(&mut state) {
                state.entries.insert(repo_id.to_string(), entry);
                return Err(e);
            }
            (state.open.remove(repo_id), entry)
        };
        // Close the SQLite connection outside the registry lock; live subscribers end.
        drop(closed);
        self.events.remove(repo_id);
        Ok(removed)
    }

    /// Return the open handle for `repo_id`, opening its DB lazily. When `max_open_repos` handles
    /// are open, the least-recently-used idle one is evicted; with none idle, `Saturated`.
    ///
    /// A repo missing from the in-memory registry triggers one [`Self::reload_if_changed`] (a
    /// `stat` of `registry.json`), so a repo registered by `sace-server repo register` while the
    /// server runs is served on its first request.
    pub fn open_or_get(&self, repo_id: &str) -> Result<Arc<RepoHandle>, RegistryError> {
        match self.open_or_get_loaded(repo_id) {
            Err(RegistryError::NotFound(missing)) => match self.reload_if_changed() {
                Ok(Some(report)) if !report.added.is_empty() => self.open_or_get_loaded(repo_id),
                Ok(_) => Err(RegistryError::NotFound(missing)),
                Err(e) => {
                    eprintln!(
                        "sace-server: registry.json reload rejected, keeping the live registry: {e}"
                    );
                    Err(RegistryError::NotFound(missing))
                }
            },
            other => other,
        }
    }

    /// Why the newest on-disk `registry.json` version was rejected (`None` once one applies).
    pub fn last_reload_error(&self) -> Option<String> {
        self.state().watch.last_error.clone()
    }

    /// [`Self::open_or_get`] against the in-memory entries only.
    pub(super) fn open_or_get_loaded(
        &self,
        repo_id: &str,
    ) -> Result<Arc<RepoHandle>, RegistryError> {
        let mut attempts = 0;
        loop {
            match self.open_or_get_once(repo_id) {
                Err(RegistryError::Stale(_)) if attempts < MAX_STALE_REOPENS => attempts += 1,
                other => return other,
            }
        }
    }

    /// One attempt of [`Self::open_or_get_loaded`].
    pub(super) fn open_or_get_once(&self, repo_id: &str) -> Result<Arc<RepoHandle>, RegistryError> {
        validate_repo_id(repo_id)?;
        let (entry, pending) = {
            let mut state = self.state();
            let tick = state.next_tick();
            if let Some(open) = state.open.get_mut(repo_id) {
                open.last_used = tick;
                return Ok(Arc::clone(&open.handle));
            }
            if let Some(pending) = state.in_flight.get(repo_id).cloned() {
                drop(state);
                return pending.wait().clone();
            }
            let entry = state
                .entries
                .get(repo_id)
                .cloned()
                .ok_or_else(|| RegistryError::NotFound(repo_id.to_string()))?;
            let pending = Arc::new(PendingOpen::new());
            state
                .in_flight
                .insert(repo_id.to_string(), Arc::clone(&pending));
            (entry, pending)
        };
        let mut flight = OpenFlight {
            registry: self,
            repo_id,
            pending: &pending,
            outcome: None,
        };
        let result = self.open_registered(entry);
        flight.outcome = Some(result.clone());
        result
    }

    /// Open `SQLite` and start the adapter pool with the registry lock released.
    pub(super) fn open_registered(
        &self,
        entry: RepoEntry,
    ) -> Result<Arc<RepoHandle>, RegistryError> {
        let store = open_store(&entry, self.config.store_cache_cap)?;
        let events = self.events.bus(&entry.repo_id);
        let fresh = Arc::new(RepoHandle::open(
            entry,
            store,
            events,
            &self.config,
            &self.clock,
        )?);
        let (result, discarded) = self.install(fresh);
        drop(discarded);
        result
    }

    /// Insert a freshly opened handle (or adopt one a racing caller installed first). Returns the
    /// handles to close outside the lock.
    pub(super) fn install(
        &self,
        fresh: Arc<RepoHandle>,
    ) -> (Result<Arc<RepoHandle>, RegistryError>, Vec<Arc<RepoHandle>>) {
        let repo_id = fresh.repo_id().to_string();
        let mut state = self.state();
        let Some(expected) = state
            .entries
            .get(&repo_id)
            .map(|entry| effective_adapters(entry, &self.config).clone())
        else {
            return (Err(RegistryError::NotFound(repo_id)), vec![fresh]);
        };
        let tick = state.next_tick();
        if let Some(open) = state.open.get_mut(&repo_id) {
            open.last_used = tick;
            return (Ok(Arc::clone(&open.handle)), vec![fresh]);
        }
        // Opened from an entry whose adapter set changed meanwhile (live promotion / reload):
        // never install a handle routing to a stale adapter set.
        if fresh.adapter_specs() != expected {
            return (Err(RegistryError::Stale(repo_id)), vec![fresh]);
        }
        let mut discarded = Vec::new();
        let max_open = self.config.max_open_repos.max(1);
        while state.open.len() >= max_open {
            let victim = state
                .open
                .iter()
                .filter(|(_, o)| o.is_idle())
                .min_by_key(|(_, o)| o.last_used)
                .map(|(id, _)| id.clone());
            let Some(victim) = victim else {
                discarded.push(fresh);
                return (Err(RegistryError::Saturated { max_open }), discarded);
            };
            if let Some(evicted) = state.open.remove(&victim) {
                discarded.push(evicted.handle);
            }
        }
        state.open.insert(
            repo_id,
            OpenRepo {
                handle: Arc::clone(&fresh),
                last_used: tick,
            },
        );
        (Ok(fresh), discarded)
    }
}

impl Default for RepoRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for RepoRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RepoRegistry")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

type PendingOpen = std::sync::OnceLock<Result<Arc<RepoHandle>, RegistryError>>;

/// Unpublish the attempt and release every follower, including if the opener unwinds.
struct OpenFlight<'a> {
    registry: &'a RepoRegistry,
    repo_id: &'a str,
    pending: &'a PendingOpen,
    outcome: Option<Result<Arc<RepoHandle>, RegistryError>>,
}

impl Drop for OpenFlight<'_> {
    fn drop(&mut self) {
        self.registry.state().in_flight.remove(self.repo_id);
        let _ = self.pending.set(
            self.outcome
                .take()
                .unwrap_or_else(|| Err(RegistryError::OpenInterrupted(self.repo_id.to_string()))),
        );
    }
}

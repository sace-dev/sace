use crate::adapter_pin::AdapterPin;
use crate::promote::AdapterSpec;
use crate::reload::FileFingerprint;
use sace_store_sqlite::SqliteStore;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::adapters::{effective_adapters, spawn_live_routers};
use super::handle::RepoHandle;
use super::types::{
    REGISTRY_FILE, REGISTRY_FORMAT_VERSION, RegistryError, RegistryReload, RegistryState,
    validate_repo_id,
};
use super::{RepoEntry, RepoRegistry};

impl RepoRegistry {
    /// Apply out-of-process `registry.json` edits (e.g. `sace-server repo register` against this
    /// data dir) to the live registry before this process persists its own change, so a
    /// registration here never overwrites one made there. A rejected (corrupt) file keeps the
    /// live registry, exactly as on the repo-miss path of [`Self::open_or_get`].
    pub(super) fn merge_disk_edits(&self) {
        if let Err(e) = self.reload_if_changed() {
            eprintln!("sace-server: registry.json reload rejected, keeping the live registry: {e}");
        }
    }

    /// Atomically rewrite `registry.json` (`0600` temp file, fsync, rename, fsync dir).
    pub(super) fn persist(&self, state: &mut RegistryState) -> Result<(), RegistryError> {
        if !self.persist_metadata {
            return Ok(());
        }
        let path = self.registry_path();
        let file = RegistryFile {
            version: REGISTRY_FORMAT_VERSION,
            repos: state
                .entries
                .values()
                .map(|e| PersistedRepo {
                    repo_id: e.repo_id.clone(),
                    repo_root: e.repo_root.clone(),
                    auto_sync_secs: e.auto_sync_secs,
                    import_manifest: e.import_manifest.as_deref().cloned(),
                    adapters: e.adapters.clone(),
                    pins: e.pins.clone(),
                })
                .collect(),
        };
        let bytes = serde_json::to_vec_pretty(&file).map_err(|e| RegistryError::Metadata {
            path: path.clone(),
            message: e.to_string(),
        })?;
        write_atomic(&path, &bytes)?;
        // Our own write is the live version: a reload must not treat it as an external edit.
        state
            .watch
            .applied(FileFingerprint::of(&path).ok().flatten());
        Ok(())
    }

    /// Re-read `registry.json` if its fingerprint changed (e.g. `sace-server repo register` ran
    /// against this data dir) and swap in the new repo set. `Ok(None)` = nothing changed (also
    /// for the ephemeral registry and a missing file). Corrupt metadata is an `Err` reported
    /// once per file version; live entries are kept.
    pub fn reload_if_changed(&self) -> Result<Option<RegistryReload>, RegistryError> {
        self.reload(false)
    }

    /// Force a re-read of `registry.json` regardless of its fingerprint (admin reload).
    pub fn reload_from_disk(&self) -> Result<RegistryReload, RegistryError> {
        Ok(self.reload(true)?.unwrap_or_default())
    }

    /// Reload under the registry lock (so it never interleaves with this process's own
    /// `persist`). Removed repos whose handle is busy stay registered (`deferred`) until a later
    /// reload; idle removed handles are closed outside the lock. Open handles of entries that
    /// are still registered are never touched.
    pub(super) fn reload(&self, force: bool) -> Result<Option<RegistryReload>, RegistryError> {
        if !self.persist_metadata {
            return Ok(None);
        }
        let path = self.registry_path();
        let mut swaps: Vec<(Arc<RepoHandle>, Vec<AdapterSpec>)> = Vec::new();
        let (report, closed) = {
            let mut state = self.state();
            let current = FileFingerprint::of(&path).map_err(|source| RegistryError::Io {
                path: path.clone(),
                source: Arc::new(source),
            })?;
            if !state.watch.check(current.as_ref(), force) {
                return Ok(None);
            }
            let fresh = match load_entries(&self.config.data_dir) {
                Ok(fresh) => fresh,
                Err(e) => {
                    state.watch.rejected(&e);
                    return Err(e);
                }
            };
            let mut report = RegistryReload::default();
            let mut closed = Vec::new();
            let mut next = fresh.clone();
            for (repo_id, old) in &state.entries {
                if fresh.contains_key(repo_id) {
                    continue;
                }
                if state.open.get(repo_id).is_some_and(|o| !o.is_idle()) {
                    next.insert(repo_id.clone(), old.clone());
                    report.deferred.push(repo_id.clone());
                } else {
                    report.removed.push(repo_id.clone());
                }
            }
            for repo_id in &report.removed {
                if let Some(open) = state.open.remove(repo_id) {
                    closed.push(open.handle);
                }
            }
            report.added = fresh
                .keys()
                .filter(|id| !state.entries.contains_key(*id))
                .cloned()
                .collect();
            report.changed = fresh
                .iter()
                .filter(|(id, e)| state.entries.get(*id).is_some_and(|old| old != *e))
                .map(|(id, _)| id.clone())
                .collect();
            for repo_id in &report.changed {
                if let (Some(open), Some(entry)) = (state.open.get(repo_id), next.get(repo_id)) {
                    let specs = effective_adapters(entry, &self.config).clone();
                    if open.handle.adapter_specs() != specs {
                        swaps.push((Arc::clone(&open.handle), specs));
                    }
                }
            }
            state.entries = next;
            report.repo_count = state.entries.len();
            if report.deferred.is_empty() {
                state.watch.applied(current);
            } else {
                // Re-check this same file version on the next tick until the deferred removals
                // can be applied (their handles go idle).
                state.watch.attempted = None;
            }
            (report, closed)
        };
        drop(closed);
        for repo_id in &report.removed {
            self.events.remove(repo_id);
        }
        // An adapter set changed out of process (`sace-server repo add-adapter`): hot-swap the
        // open handle's routers (sidecars spawn outside the registry lock).
        for (handle, specs) in swaps {
            let root = handle.entry.repo_root.clone();
            match spawn_live_routers(
                &specs,
                root.as_deref(),
                handle.adapter_cache_dir(),
                handle.worker_count(),
                handle.layout(),
            ) {
                Ok((routers, workers)) => {
                    handle.install_tracked_routers(routers, specs, workers);
                }
                Err(e) => eprintln!(
                    "sace-server: keeping the live adapters of `{}`; respawn failed: {e}",
                    handle.repo_id()
                ),
            }
        }
        Ok(Some(report))
    }
}

/// On-disk form of one registered repo (`db_path` is re-derived on load, never trusted).
#[derive(Debug, Serialize, Deserialize)]
pub(super) struct PersistedRepo {
    repo_id: String,
    #[serde(default)]
    repo_root: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auto_sync_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    import_manifest: Option<crate::import_manifest::ImportManifest>,
    #[serde(default)]
    adapters: Vec<(String, Vec<String>)>,
    /// Absent in registries written before pinning (#139): those adapters run unpinned.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pins: BTreeMap<String, AdapterPin>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct RegistryFile {
    version: u32,
    repos: Vec<PersistedRepo>,
}

pub(super) fn db_path_in(data_dir: &Path, repo_id: &str) -> PathBuf {
    data_dir.join(format!("{repo_id}.sace.db"))
}

pub(super) fn open_store(
    entry: &RepoEntry,
    cache_cap: usize,
) -> Result<SqliteStore, RegistryError> {
    if let Some(dir) = entry.db_path.parent() {
        fs::create_dir_all(dir).map_err(|source| RegistryError::Io {
            path: dir.to_path_buf(),
            source: Arc::new(source),
        })?;
    }
    SqliteStore::open(&entry.db_path, cache_cap).map_err(|e| RegistryError::Store {
        repo_id: entry.repo_id.clone(),
        message: e.to_string(),
    })
}

/// Load and validate `{data_dir}/registry.json` (missing file = empty registry).
pub(super) fn load_entries(data_dir: &Path) -> Result<BTreeMap<String, RepoEntry>, RegistryError> {
    let path = data_dir.join(REGISTRY_FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(source) => {
            return Err(RegistryError::Io {
                path,
                source: Arc::new(source),
            });
        }
    };
    let bad = |message: String| RegistryError::Metadata {
        path: path.clone(),
        message,
    };
    let file: RegistryFile = serde_json::from_slice(&bytes).map_err(|e| bad(e.to_string()))?;
    if file.version != REGISTRY_FORMAT_VERSION {
        return Err(bad(format!(
            "unsupported version {} (expected {REGISTRY_FORMAT_VERSION})",
            file.version
        )));
    }
    let mut entries = BTreeMap::new();
    for repo in file.repos {
        validate_repo_id(&repo.repo_id).map_err(|e| bad(e.to_string()))?;
        let entry = RepoEntry {
            db_path: db_path_in(data_dir, &repo.repo_id),
            repo_id: repo.repo_id.clone(),
            repo_root: repo.repo_root,
            auto_sync_secs: repo.auto_sync_secs,
            import_manifest: repo.import_manifest.map(Arc::new),
            adapters: repo.adapters,
            pins: repo.pins,
        };
        if entries.insert(repo.repo_id.clone(), entry).is_some() {
            return Err(bad(format!("duplicate repo_id `{}`", repo.repo_id)));
        }
    }
    Ok(entries)
}

/// Crash-safe replace: readers see either the old or the new file, never a torn one. The temp
/// file is unique per process and write (`{name}.{pid}.{seq}.tmp`), so the server and an
/// out-of-process `sace-server repo register` never interleave bytes in one temp file, and it is
/// created `0600` on Unix (the registry lists repo roots and adapter command lines).
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), RegistryError> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_default();
    tmp_name.push(format!(".{}.{seq}.tmp", std::process::id()));
    let tmp = path.with_file_name(tmp_name);
    if let Err(source) = write_synced_private(&tmp, bytes) {
        let _ = fs::remove_file(&tmp);
        return Err(RegistryError::Io {
            path: tmp,
            source: Arc::new(source),
        });
    }
    if let Err(source) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(RegistryError::Io {
            path: path.to_path_buf(),
            source: Arc::new(source),
        });
    }
    if let Some(dir) = path.parent() {
        fsync_dir(dir);
    }
    Ok(())
}

/// Create `tmp` exclusively (`0600` on Unix), write `bytes` and `fsync` it. The name carries this
/// process's pid and an in-process sequence, so an existing file can only be a crashed earlier
/// process's leftover (pid reuse): it is replaced once.
pub(super) fn write_synced_private(tmp: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = match options.open(tmp) {
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            fs::remove_file(tmp)?;
            options.open(tmp)?
        }
        other => other?,
    };
    file.write_all(bytes)?;
    file.sync_all()
}

/// Best effort: persist a rename / unlink in `dir` (directory fsync is unsupported on some
/// platforms, e.g. Windows).
pub(crate) fn fsync_dir(dir: &Path) {
    if let Ok(dir) = fs::File::open(dir) {
        let _ = dir.sync_all();
    }
}

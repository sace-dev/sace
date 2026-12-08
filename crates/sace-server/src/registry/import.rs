use crate::repo_layout::RepoLayout;
use sace_engine::ObjectStore;
use sace_model::{Commit, Snapshot};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use super::adapters::{check_imported_config, spawn_adapters_with_env};
use super::persistence::{db_path_in, fsync_dir, load_entries, open_store};
use super::types::{ImportOutcome, RegistryError, validate_repo_id};
use super::{RepoEntry, RepoRegistry};

pub(super) mod sources;

use sources::NativeSourceImport;

struct ImportSources<'a> {
    git_sha: Option<&'a str>,
    ignore_rules: Option<&'a [u8]>,
    native: Option<NativeSourceImport>,
}

impl RepoRegistry {
    /// Register `repo_id` and import `repo_root` into its isolated DB with the configured
    /// `default_adapters`; the root `main` commit is authored by `agent_id`.
    pub fn import_repo(
        &self,
        repo_id: &str,
        repo_root: &Path,
        agent_id: &str,
    ) -> Result<ImportOutcome, RegistryError> {
        self.import_repo_with_adapters(
            repo_id,
            repo_root,
            agent_id,
            self.config.default_adapters.clone(),
        )
    }

    /// [`Self::import_repo`] with an explicit adapter config (persisted with the entry).
    pub fn import_repo_with_adapters(
        &self,
        repo_id: &str,
        repo_root: &Path,
        agent_id: &str,
        adapters: Vec<(String, Vec<String>)>,
    ) -> Result<ImportOutcome, RegistryError> {
        let entry = self.new_entry(repo_id, Some(repo_root.to_path_buf()), adapters)?;
        self.import_configured_repo(entry, repo_root, agent_id)
    }

    pub(crate) fn import_configured_repo(
        &self,
        mut entry: RepoEntry,
        repo_root: &Path,
        agent_id: &str,
    ) -> Result<ImportOutcome, RegistryError> {
        let started = import_timing_start();
        self.check_entry(&entry)?;
        if entry.adapters.is_empty() {
            return Err(RegistryError::NoAdapters(entry.repo_id));
        }
        let _reservation = self.reserve_import(&entry.repo_id)?;
        // The import itself already runs the pinned build.
        self.pin_entry(&mut entry)?;
        // `sace.toml` (#142) shapes the import: read through the config adapter, validated first.
        let layout = RepoLayout::for_import(repo_root).map_err(RegistryError::Adapter)?;
        let target = layout.config().map_or_else(
            || sace_sgp::repo_config::GitBridge::default().export_target_for_repo(repo_root),
            |config| config.git.export_target_for_repo(repo_root),
        );
        let (snapshot, git_sha, manifest, ignore_rules, native) =
            sace_git::pr::with_import_baseline(repo_root, &target, |import_root, git_sha| {
                let read_ignore_rules = || {
                    sace_git::read_ignore_policy(import_root)
                        .map_err(|error| import_io(&import_root.join(".saceignore"), error))
                };
                let ignore_rules = read_ignore_rules()?;
                let layout = RepoLayout::for_import(import_root).map_err(RegistryError::Adapter)?;
                let adapter = spawn_adapters_with_env(
                    &entry.adapters,
                    Some(import_root),
                    false,
                    &[],
                    None,
                    None,
                    &layout,
                )?;
                let mut native = if git_sha.is_none() {
                    let source = if sace_git::git_show_prefix(import_root).is_some() {
                        NativeSourceImport::capture_worktree(import_root)
                    } else {
                        NativeSourceImport::capture(import_root)
                    };
                    Some(source.map_err(RegistryError::Adapter)?)
                } else {
                    None
                };
                let root = import_root.to_string_lossy();
                let aliases = match (git_sha, &native) {
                    (Some(sha), _) => Some(
                        sace_git::git_source_aliases(repo_root, sha, import_root)
                            .map_err(|error| RegistryError::Adapter(error.to_string()))?,
                    ),
                    (None, Some(sources)) => Some(sources.aliases()),
                    (None, None) => None,
                };
                let links =
                    aliases.map_or_else(Default::default, sace_host::SourceAliases::into_links);
                let imported = adapter.import_with_source_aliases(&root, None, &links);
                let snapshot = imported.map_err(|error| {
                    RegistryError::Adapter(format!(
                        "failed to import `{}`: {error}",
                        import_root.display()
                    ))
                })?;
                check_imported_config(&layout, &snapshot)?;
                if let Some(sources) = &mut native {
                    sources.verify_unchanged().map_err(RegistryError::Adapter)?;
                    sources.classify(&snapshot, |path| {
                        builtin_import_limit(&*adapter, &entry.adapters, path)
                    });
                }
                let manifest = crate::import_manifest::ImportManifest::census(
                    import_root,
                    &snapshot,
                    git_sha,
                    |path| builtin_import_limit(&*adapter, &entry.adapters, path),
                );
                if ignore_rules != read_ignore_rules()? {
                    return Err(RegistryError::Adapter(
                        ".saceignore changed during initial import; rerun setup".into(),
                    ));
                }
                if import_root == repo_root
                    && let Some(sha) = git_sha
                    && sace_git::clean_head_sha(import_root).as_deref() != Some(sha)
                {
                    return Err(RegistryError::Adapter(
                        "Git checkout changed during initial import; rerun setup".into(),
                    ));
                }
                Ok::<_, RegistryError>((
                    snapshot,
                    git_sha.map(str::to_owned),
                    manifest,
                    ignore_rules.unwrap_or_default(),
                    native,
                ))
            })
            .map_err(|error| RegistryError::Adapter(error.to_string()))??;
        entry.import_manifest = Some(Arc::new(manifest));
        self.finish_import_with_sources(
            entry,
            agent_id,
            snapshot,
            started,
            ImportSources {
                git_sha: git_sha.as_deref(),
                ignore_rules: Some(&ignore_rules),
                native,
            },
        )
    }

    /// Register `entry` and write `snapshot` as the root `main` commit of its fresh DB. Refused if
    /// the repo is registered or its DB already has a `main` ref.
    pub fn import_snapshot(
        &self,
        mut entry: RepoEntry,
        agent_id: &str,
        snapshot: Snapshot,
    ) -> Result<ImportOutcome, RegistryError> {
        let started = import_timing_start();
        self.check_entry(&entry)?;
        let _reservation = self.reserve_import(&entry.repo_id)?;
        self.pin_entry(&mut entry)?;
        let git_sha = entry
            .repo_root
            .as_deref()
            .and_then(sace_git::clean_head_sha);
        self.finish_import(entry, agent_id, snapshot, git_sha.as_deref(), started, None)
    }

    /// Reserve `repo_id` for an import so concurrent imports / registers of it are refused.
    fn reserve_import(&self, repo_id: &str) -> Result<ImportReservation<'_>, RegistryError> {
        let mut state = self.state();
        if state.entries.contains_key(repo_id) || !state.importing.insert(repo_id.to_string()) {
            return Err(RegistryError::AlreadyRegistered(repo_id.to_string()));
        }
        Ok(ImportReservation {
            registry: self,
            repo_id: repo_id.to_string(),
        })
    }

    pub(super) fn import_lock(&self, repo_id: &str) -> Result<Option<ImportLock>, RegistryError> {
        if !self.persist_metadata {
            return Ok(None);
        }
        let dir = self.config.data_dir.join(INITIAL_IMPORTS_DIR);
        fs::create_dir_all(&dir).map_err(|error| import_io(&dir, error))?;
        let path = dir.join(format!("{repo_id}{INITIAL_IMPORT_SUFFIX}"));
        let marker = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|error| import_io(&path, error))?;
        match marker.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(RegistryError::AlreadyRegistered(repo_id.to_string()));
            }
            Err(fs::TryLockError::Error(error)) => return Err(import_io(&path, error)),
        }
        let lock = ImportLock(marker);
        recover_initial_import(&self.config.data_dir, repo_id, &lock)?;
        Ok(Some(lock))
    }

    pub(super) fn finish_import(
        &self,
        entry: RepoEntry,
        agent_id: &str,
        snapshot: Snapshot,
        git_sha: Option<&str>,
        started: Option<Instant>,
        ignore_rules: Option<&[u8]>,
    ) -> Result<ImportOutcome, RegistryError> {
        self.finish_import_with_sources(
            entry,
            agent_id,
            snapshot,
            started,
            ImportSources {
                git_sha,
                ignore_rules,
                native: None,
            },
        )
    }

    fn finish_import_with_sources(
        &self,
        entry: RepoEntry,
        agent_id: &str,
        mut snapshot: Snapshot,
        started: Option<Instant>,
        ImportSources {
            git_sha,
            ignore_rules,
            native,
        }: ImportSources<'_>,
    ) -> Result<ImportOutcome, RegistryError> {
        let sqlite_started = started.map(|_| import_timing_now());
        let marker = self.import_lock(&entry.repo_id)?;
        self.merge_disk_edits();
        if self.get_entry(&entry.repo_id).is_some() {
            return Err(RegistryError::AlreadyRegistered(entry.repo_id));
        }
        let mut rollback = FreshImportDb::reserve(&entry.db_path, marker.as_deref())?;
        let store_err = |e: sace_engine::StoreError| RegistryError::Store {
            repo_id: entry.repo_id.clone(),
            message: e.to_string(),
        };
        let mut store = open_store(&entry, self.config.store_cache_cap)?;
        if store.get_ref("main").is_ok() {
            return Err(RegistryError::AlreadyImported(entry.repo_id.clone()));
        }
        let source = entry
            .repo_root
            .as_ref()
            .map_or_else(|| entry.repo_id.clone(), |p| p.display().to_string());
        if snapshot.snapshot_id.is_empty() {
            snapshot.compute_id();
        }
        let import_message = match git_sha {
            Some(sha) => format!("initial import of {source} (git {sha})"),
            None => format!("initial import of {source}"),
        };
        let import_message = if let Some(rules) = ignore_rules {
            sace_git::ignore_policy_message(&import_message, rules)
        } else {
            import_message
        };
        let root = Commit::new(
            vec![],
            snapshot.snapshot_id.clone(),
            agent_id,
            0,
            BTreeSet::new(),
        )
        .with_meta(Some(import_message), Some(self.clock.now_ms()));
        // Only a freshly reserved DB owned by `FreshImportDb` may enter `bulk_initial_import`
        // (`PRAGMA synchronous = OFF`), matching `models/dynamic_repo_onboard.qnt` and
        // `proofs/SACE/DynamicRepoOnboard.lean` (`s.files = []`). Pre-existing DBs take the
        // durable `synchronous = NORMAL` incremental path.
        let commit_id = if rollback.is_some() {
            match native {
                Some(inventory) => store.bulk_initial_import_with_sources(
                    snapshot,
                    root,
                    "main",
                    inventory.inputs(),
                ),
                None => store.bulk_initial_import(snapshot, root, "main"),
            }
            .map_err(store_err)?
            .1
        } else {
            store.put_snapshot(snapshot).map_err(store_err)?;
            let commit_id = store.put_commit(root).map_err(store_err)?;
            if let Some(inventory) = native {
                store
                    .record_initial_sources(&commit_id, inventory.inputs())
                    .map_err(store_err)?;
            }
            store
                .cas_ref("main", None, commit_id.clone())
                .map_err(store_err)?;
            commit_id
        };
        // Associate a clean Git import with its configured tracking ref and cursor.
        let layout = RepoLayout::at_ref(&store, "main", &entry.repo_id);
        let bridge = layout
            .config()
            .map(|config| config.git.clone())
            .unwrap_or_default();
        let target = entry.repo_root.as_deref().map_or_else(
            || bridge.export_target(),
            |root| bridge.export_target_for_repo(root),
        );
        if let Some(sha) = git_sha {
            store.record_git_sha(sha, &commit_id).map_err(store_err)?;
            if let Some(prefix) = entry
                .repo_root
                .as_deref()
                .and_then(sace_git::git_show_prefix)
            {
                store
                    .record_git_checkout_provenance(&commit_id, sha, &prefix)
                    .map_err(store_err)?;
            }
            // Seed the tracking ref unless `target.branch` exists and diverges from `sha`
            // (e.g. direct snapshot registration while HEAD is on a feature branch). When the
            // repo has no `target.branch` ref at all (such as a fresh `master`-only checkout),
            // `with_import_baseline` imported `sha` directly and the tracking ref seeds to it.
            let on_target = entry.repo_root.as_deref().is_some_and(|repo| {
                sace_git::pr::import_merge_base(repo, &target, sha).is_none_or(|base| base == sha)
            });
            if on_target {
                if store.get_ref(&target.tracking_ref).is_err() {
                    store
                        .cas_ref(&target.tracking_ref, None, commit_id.clone())
                        .map_err(store_err)?;
                }
                store
                    .record_git_ref_cursor(&target.tracking_ref, sha, &commit_id)
                    .map_err(store_err)?;
            }
        }
        drop(store);
        let sqlite_ms = sqlite_started.map(|start| start.elapsed().as_millis());
        self.merge_disk_edits();
        let mut state = self.state();
        if state.entries.contains_key(&entry.repo_id) {
            return Err(RegistryError::AlreadyRegistered(entry.repo_id.clone()));
        }
        state.entries.insert(entry.repo_id.clone(), entry.clone());
        if let Err(e) = self.persist(&mut state) {
            state.entries.remove(&entry.repo_id);
            return Err(e);
        }
        if let Some(db) = rollback.as_mut() {
            db.published = true;
        }
        if let (Some(started), Some(sqlite_started), Some(sqlite_ms)) =
            (started, sqlite_started, sqlite_ms)
        {
            eprintln!(
                "[sace-import] repo={} extract_ms={} sqlite_ms={sqlite_ms} total_ms={}",
                entry.repo_id,
                sqlite_started.duration_since(started).as_millis(),
                started.elapsed().as_millis(),
            );
        }
        drop(rollback);
        Ok(ImportOutcome { entry, commit_id })
    }
}

/// Built-in file adapters whose importer enforces a size limit. Other adapters' omissions remain
/// visible in the tracked path inventory without assigning a reason their route did not supply.
pub(super) fn builtin_import_limit(
    adapter: &dyn sace_engine::LanguageAdapter,
    routes: &[(String, Vec<String>)],
    path: &str,
) -> Option<u64> {
    let language = adapter.language_for_path(path)?;
    let builtin = routes.iter().any(|(name, command)| {
        *name == language
            && command
                .first()
                .is_some_and(|cmd| cmd == "builtin" || cmd.starts_with("builtin:"))
    });
    if !builtin {
        return None;
    }
    match language.as_str() {
        sace_adapter_text::LANGUAGE => Some(sace_adapter_text::TextAdapter::MAX_FILE_BYTES),
        sace_adapter_config::LANGUAGE => Some(sace_adapter_config::ConfigAdapter::MAX_FILE_BYTES),
        _ => None,
    }
}

/// Releases an import reservation on every exit path.
pub(super) struct ImportReservation<'a> {
    registry: &'a RepoRegistry,
    repo_id: String,
}

impl Drop for ImportReservation<'_> {
    fn drop(&mut self) {
        self.registry.state().importing.remove(&self.repo_id);
    }
}

pub(super) fn import_timing_start() -> Option<Instant> {
    (std::env::var("SACE_IMPORT_TIMINGS").as_deref() == Ok("1")).then(import_timing_now)
}

#[expect(
    clippy::disallowed_methods,
    reason = "opt-in import benchmark timing only"
)]
pub(super) fn import_timing_now() -> Instant {
    Instant::now()
}

pub(super) const INITIAL_IMPORTS_DIR: &str = "initial-imports";
pub(super) const INITIAL_IMPORT_SUFFIX: &str = ".pending";

pub(super) fn import_io(path: &Path, source: std::io::Error) -> RegistryError {
    RegistryError::Io {
        path: path.to_path_buf(),
        source: Arc::new(source),
    }
}

/// Recover interrupted reservations. Keep lock files at stable paths so a recovering process
/// and a new importer for the same repo always lock the same file.
pub(super) fn recover_initial_imports(data_dir: &Path) -> Result<(), RegistryError> {
    let dir = data_dir.join(INITIAL_IMPORTS_DIR);
    let files = match fs::read_dir(&dir) {
        Ok(files) => files,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(import_io(&dir, error)),
    };
    for file in files {
        let file = file.map_err(|error| import_io(&dir, error))?;
        let name = file.file_name();
        let Some(repo_id) = name
            .to_str()
            .and_then(|name| name.strip_suffix(INITIAL_IMPORT_SUFFIX))
            .filter(|id| validate_repo_id(id).is_ok())
        else {
            continue;
        };
        let path = file.path();
        let marker = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .map_err(|error| import_io(&path, error))?;
        match marker.try_lock() {
            Ok(()) => {
                let lock = ImportLock(marker);
                recover_initial_import(data_dir, repo_id, &lock)?;
            }
            Err(fs::TryLockError::WouldBlock) => {}
            Err(fs::TryLockError::Error(error)) => return Err(import_io(&path, error)),
        }
    }
    Ok(())
}

/// Exclusive advisory lock on one repo's initial-import marker file.
///
/// Explicitly releases the `flock` on drop before closing the descriptor so a concurrent
/// `fork()` + `exec()` in another thread of the same process cannot keep the lock pinned across
/// the pre-`exec` `O_CLOEXEC` window.
pub(super) struct ImportLock(fs::File);

impl std::ops::Deref for ImportLock {
    type Target = fs::File;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for ImportLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub(super) fn recover_initial_import(
    data_dir: &Path,
    repo_id: &str,
    marker: &fs::File,
) -> Result<(), RegistryError> {
    let db = db_path_in(data_dir, repo_id);
    if marker
        .metadata()
        .map_err(|error| import_io(&db, error))?
        .len()
        != 0
    {
        // Read after acquiring the repo lock: a previous writer may have published since startup.
        if !load_entries(data_dir)?.contains_key(repo_id) {
            remove_initial_db(&db)?;
        }
        clear_initial_import_marker(&db, marker)?;
    }
    Ok(())
}

pub(super) fn clear_initial_import_marker(
    db: &Path,
    marker: &fs::File,
) -> Result<(), RegistryError> {
    marker
        .set_len(0)
        .and_then(|()| marker.sync_all())
        .map_err(|error| import_io(db, error))
}

pub(super) fn remove_initial_db(db: &Path) -> Result<(), RegistryError> {
    let mut failure = None;
    let sidecar = sace_store_sqlite::sidecar_path_for(db);
    for base in [db, sidecar.as_path()] {
        for suffix in ["-wal", "-shm", "-journal", ""] {
            let mut path = base.as_os_str().to_os_string();
            path.push(suffix);
            if let Err(error) = fs::remove_file(&path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                failure = Some(import_io(Path::new(&path), error));
            }
        }
    }
    if let Some(dir) = db.parent() {
        fsync_dir(dir);
    }
    failure.map_or(Ok(()), Err)
}

/// Owns a newly created `SQLite` path until registry metadata publishes it.
pub(super) struct FreshImportDb<'a> {
    path: &'a Path,
    pub(super) marker: Option<&'a fs::File>,
    pub(super) published: bool,
}

impl<'a> FreshImportDb<'a> {
    pub(super) fn reserve(
        path: &'a Path,
        marker: Option<&'a fs::File>,
    ) -> Result<Option<Self>, RegistryError> {
        if path.exists() {
            return Ok(None);
        }
        for suffix in ["-wal", "-shm", "-journal"] {
            let mut sidecar = path.as_os_str().to_os_string();
            sidecar.push(suffix);
            let sidecar = Path::new(&sidecar);
            if sidecar
                .try_exists()
                .map_err(|error| import_io(sidecar, error))?
            {
                return Err(RegistryError::Io {
                    path: sidecar.to_path_buf(),
                    source: Arc::new(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "initial import requires an unused SQLite path",
                    )),
                });
            }
        }
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|error| import_io(dir, error))?;
        }
        if let Some(marker) = marker {
            marker
                .set_len(1)
                .and_then(|()| marker.sync_all())
                .map_err(|error| import_io(path, error))?;
            if let Some(dir) = path.parent() {
                fsync_dir(&dir.join(INITIAL_IMPORTS_DIR));
                fsync_dir(dir);
            }
        }
        let owned = Self {
            path,
            marker,
            published: false,
        };
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
        {
            Ok(_) => Ok(Some(owned)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                // An external writer created the path. Clear our intent without deleting it.
                let mut owned = owned;
                owned.published = true;
                Ok(None)
            }
            Err(error) => {
                let mut owned = owned;
                owned.published = true;
                Err(import_io(path, error))
            }
        }
    }
}

impl Drop for FreshImportDb<'_> {
    fn drop(&mut self) {
        let result = if self.published {
            Ok(())
        } else {
            remove_initial_db(self.path)
        };
        let result = result.and_then(|()| {
            self.marker.map_or(Ok(()), |marker| {
                clear_initial_import_marker(self.path, marker)
            })
        });
        if let Err(error) = result {
            eprintln!("sace-server: initial import cleanup failed: {error}");
        }
    }
}

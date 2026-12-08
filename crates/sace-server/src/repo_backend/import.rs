//! Tracked initial repository imports with fail-closed rollback on error.

use crate::registry::RegistryError;
use sace_engine::Clock;
use sace_store_sqlite::SqliteStore;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// Tracked initial imports kept for `GET /v1/repos/{repo}/import-status`; beyond this the
/// oldest FINISHED entry is evicted (running imports are never evicted).
pub const MAX_TRACKED_IMPORTS: usize = 1024;

/// Lifecycle of one `POST /v1/repos` initial import (`import: true`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportState {
    /// The adapter import runs on the blocking pool; the repo is NOT registered yet.
    Running,
    /// The root `main` commit is written and the repo is registered.
    Succeeded,
    /// The import failed and was rolled back: the repo is not registered and a DB file the
    /// import created was removed.
    Failed,
}

/// What a running import is doing right now (`git_url` imports clone first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportPhase {
    /// `git clone` of the request's `git_url` into the server-managed checkout.
    Cloning,
    /// The language adapters parse the checkout into the symbol graph.
    Importing,
}

/// Counts and root commit of a successful initial import.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ImportSummary {
    pub symbols: usize,
    pub containers: usize,
    /// Root commit now at the repo's `main` ref.
    pub commit_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub import_manifest: Option<crate::import_manifest::ImportManifest>,
}

/// One tracked import as reported by `GET /v1/repos/{repo}/import-status`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ImportStatus {
    pub repo_id: String,
    pub state: ImportState,
    /// Progress of a running `git_url` import ([`ImportPhase`]); absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<ImportPhase>,
    pub started_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    /// `symbols`, `containers` and `commit_id` once [`ImportState::Succeeded`].
    #[serde(flatten)]
    pub summary: Option<ImportSummary>,
    /// Why the import failed ([`ImportState::Failed`] only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Refusal of [`ImportTracker::begin`]: an import of that repo is already running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportRunning;

/// Per-server status table of initial imports (`running` -> `succeeded` / `failed`), keyed by
/// `repo_id`. At most one import per repo runs at a time ([`Self::begin`] hands out an exclusive
/// [`ImportTicket`]); finished entries stay queryable until evicted ([`MAX_TRACKED_IMPORTS`]).
pub struct ImportTracker {
    clock: Arc<dyn Clock>,
    statuses: Mutex<BTreeMap<String, ImportStatus>>,
}

impl std::fmt::Debug for ImportTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportTracker")
            .field("tracked", &self.statuses().len())
            .finish_non_exhaustive()
    }
}

impl ImportTracker {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            statuses: Mutex::new(BTreeMap::new()),
        }
    }

    fn statuses(&self) -> MutexGuard<'_, BTreeMap<String, ImportStatus>> {
        self.statuses.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Mark `repo_id`'s import `running` and return its exclusive ticket; refused while another
    /// import of `repo_id` is running. A previous finished status of `repo_id` is replaced.
    pub fn begin(self: &Arc<Self>, repo_id: &str) -> Result<ImportTicket, ImportRunning> {
        let mut statuses = self.statuses();
        if statuses
            .get(repo_id)
            .is_some_and(|s| s.state == ImportState::Running)
        {
            return Err(ImportRunning);
        }
        if !statuses.contains_key(repo_id) && statuses.len() >= MAX_TRACKED_IMPORTS {
            let oldest = statuses
                .values()
                .filter(|s| s.state != ImportState::Running)
                .min_by_key(|s| (s.finished_at_ms, s.repo_id.clone()))
                .map(|s| s.repo_id.clone());
            if let Some(oldest) = oldest {
                statuses.remove(&oldest);
            }
        }
        statuses.insert(
            repo_id.to_string(),
            ImportStatus {
                repo_id: repo_id.to_string(),
                state: ImportState::Running,
                phase: None,
                started_at_ms: self.clock.now_ms(),
                finished_at_ms: None,
                summary: None,
                error: None,
            },
        );
        Ok(ImportTicket {
            tracker: Arc::clone(self),
            repo_id: repo_id.to_string(),
            finished: false,
        })
    }

    /// The tracked status of `repo_id`'s latest import, if any.
    pub fn status(&self, repo_id: &str) -> Option<ImportStatus> {
        self.statuses().get(repo_id).cloned()
    }

    /// `true` while an import of `repo_id` is running.
    pub fn is_running(&self, repo_id: &str) -> bool {
        self.statuses()
            .get(repo_id)
            .is_some_and(|s| s.state == ImportState::Running)
    }

    fn set_phase(&self, repo_id: &str, phase: ImportPhase) {
        if let Some(status) = self.statuses().get_mut(repo_id)
            && status.state == ImportState::Running
        {
            status.phase = Some(phase);
        }
    }

    fn finish(&self, repo_id: &str, outcome: Result<ImportSummary, String>) {
        let now = self.clock.now_ms();
        if let Some(status) = self.statuses().get_mut(repo_id) {
            status.finished_at_ms = Some(now);
            status.phase = None;
            match outcome {
                Ok(summary) => {
                    status.state = ImportState::Succeeded;
                    status.summary = Some(summary);
                    status.error = None;
                }
                Err(error) => {
                    status.state = ImportState::Failed;
                    status.summary = None;
                    status.error = Some(error);
                }
            }
        }
    }
}

/// Exclusive claim on one repo's running import. [`Self::finish`] records the outcome; a ticket
/// dropped unfinished (panicking or cancelled import task) records `failed`, so a status can
/// never stick at `running`.
#[derive(Debug)]
pub struct ImportTicket {
    tracker: Arc<ImportTracker>,
    repo_id: String,
    finished: bool,
}

impl ImportTicket {
    pub fn repo_id(&self) -> &str {
        &self.repo_id
    }

    /// Report the running import's current [`ImportPhase`].
    pub fn set_phase(&self, phase: ImportPhase) {
        self.tracker.set_phase(&self.repo_id, phase);
    }

    /// Record the import outcome (`Err` carries the client-facing failure message).
    pub fn finish(mut self, outcome: Result<ImportSummary, String>) {
        self.finished = true;
        self.tracker.finish(&self.repo_id, outcome);
    }
}

impl Drop for ImportTicket {
    fn drop(&mut self) {
        if !self.finished {
            self.tracker.finish(
                &self.repo_id,
                Err("import task ended without reporting an outcome".to_string()),
            );
        }
    }
}

/// Import `repo_root` as `repo_id`'s root `main` commit with the registry's default adapters and
/// register the repo ONLY on success, failing closed (see [`import_fail_closed_with`]).
/// Synchronous (runs the language adapters): call it from the blocking pool.
pub fn import_repo_fail_closed(
    registry: &crate::registry::RepoRegistry,
    repo_id: &str,
    repo_root: &std::path::Path,
    agent_id: &str,
) -> Result<ImportSummary, RegistryError> {
    import_fail_closed_with(registry, repo_id, || {
        registry.import_repo(repo_id, repo_root, agent_id)
    })
}

/// Run `import` (which must register `repo_id` only after writing its root commit) and count the
/// imported graph. On ANY failure the import is rolled back: an entry registered by this import
/// is unregistered and a DB file that did not exist before is removed (with its `-wal` / `-shm`
/// / `-journal` siblings), so a half-written DB is never registered as healthy nor blocks a
/// retry. A repo that was already registered or whose DB pre-existed is never touched.
pub fn import_fail_closed_with(
    registry: &crate::registry::RepoRegistry,
    repo_id: &str,
    import: impl FnOnce() -> Result<crate::registry::ImportOutcome, RegistryError>,
) -> Result<ImportSummary, RegistryError> {
    if registry.get_entry(repo_id).is_some() {
        return Err(RegistryError::AlreadyRegistered(repo_id.to_string()));
    }
    let db_path = registry.db_path_for(repo_id)?;
    let fresh_db = !sqlite_files(&db_path).iter().any(|p| p.exists());
    let result = import().and_then(|outcome| {
        import_summary(&outcome, registry.config().store_cache_cap).map_err(|e| {
            RegistryError::Store {
                repo_id: repo_id.to_string(),
                message: format!("imported graph is unreadable: {e}"),
            }
        })
    });
    if let Err(e) = &result
        && !matches!(e, RegistryError::AlreadyRegistered(_))
    {
        rollback_import(registry, repo_id, &db_path, fresh_db);
    }
    result
}

/// `db_path`, its test-cache sidecar, and the `SQLite` side files each may own.
pub(super) fn sqlite_files(db_path: &std::path::Path) -> [std::path::PathBuf; 8] {
    let with_suffix = |base: &std::path::Path, suffix: &str| {
        let mut name = base.as_os_str().to_os_string();
        name.push(suffix);
        std::path::PathBuf::from(name)
    };
    let sidecar = sace_store_sqlite::sidecar_path_for(db_path);
    [
        db_path.to_path_buf(),
        with_suffix(db_path, "-wal"),
        with_suffix(db_path, "-shm"),
        with_suffix(db_path, "-journal"),
        sidecar.clone(),
        with_suffix(&sidecar, "-wal"),
        with_suffix(&sidecar, "-shm"),
        with_suffix(&sidecar, "-journal"),
    ]
}

fn rollback_import(
    registry: &crate::registry::RepoRegistry,
    repo_id: &str,
    db_path: &std::path::Path,
    fresh_db: bool,
) {
    if registry.get_entry(repo_id).is_some()
        && let Err(e) = registry.unregister_repo(repo_id)
    {
        eprintln!("sace-server: rollback of failed import `{repo_id}` could not unregister: {e}");
    }
    if !fresh_db || registry.get_entry(repo_id).is_some() {
        return;
    }
    for path in sqlite_files(db_path) {
        if let Err(e) = std::fs::remove_file(&path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!(
                "sace-server: rollback of failed import `{repo_id}` could not remove `{}`: {e}",
                path.display()
            );
        }
    }
}

/// Symbol / container counts of `outcome`'s root commit, read on a dedicated connection that is
/// closed before returning (so a rollback can remove the DB file).
fn import_summary(
    outcome: &crate::registry::ImportOutcome,
    cache_cap: usize,
) -> Result<ImportSummary, sace_engine::StoreError> {
    let store = SqliteStore::open(&outcome.entry.db_path, cache_cap.max(1))?;
    let commit = sace_engine::ObjectStore::get_commit(&store, &outcome.commit_id)?;
    let snapshot = sace_engine::ObjectStore::get_snapshot(&store, &commit.snapshot_id)?;
    Ok(ImportSummary {
        symbols: snapshot.symbols.len(),
        containers: snapshot.containers.len(),
        commit_id: outcome.commit_id.clone(),
        import_manifest: outcome.entry.import_manifest.as_deref().cloned(),
    })
}

//! A warm `tsgo --lsp --stdio` session that checks staged TypeScript in place (#247, #137).
//!
//! The scratch-tree checker rebuilds the project in a temporary directory, which misses ambient
//! `.d.ts` files reached through `include`, JSON imports, `extends` from packages, untracked
//! generated files and Windows junction / Bun symlink layouts. This session instead roots the
//! TypeScript language server at the real checkout and overlays only the staged bytes as open
//! documents, so every other file resolves exactly as the project's own editor sees it.
//!
//! Empirically (`tsgo` 7.0.0-dev.20260707): the server offers pull diagnostics
//! (`textDocument/diagnostic`), an open document overrides the file on disk, a document that does
//! not exist on disk joins its directory's project, `didClose` restores the disk version, and
//! with no client file watcher it caches disk files until `workspace/didChangeWatchedFiles`
//! names them. Older `tsgo` builds without pull diagnostics are reported [`Failure::Unsupported`].

pub(crate) use self::protocol::{
    LspDiagnostic, LspLocation, file_uri, parse_definition_locations, uri_to_relative_path,
};
#[cfg(test)]
use self::protocol::{file_uri_from, read_frame};
use self::protocol::{
    language_id, parse_report, read_messages, server_request_result, write_frame,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

mod protocol;

#[cfg(test)]
mod tests;

/// Default deadline of one request; `SACE_TS_EXTERNAL_TIMEOUT_MS` overrides it.
const REQUEST_TIMEOUT: Duration = Duration::from_mins(1);

/// Deadline of `initialize`: a server that cannot even start in this time (e.g. an old `tsgo`
/// that never answers) is not used again by this adapter.
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(20);

/// Deadline of the `shutdown` / exit handshake before the process tree is killed.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// Longest single wait for a message; see [`Session::request`].
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Time charged per received message against a request's deadline.
const MESSAGE_COST: Duration = Duration::from_millis(1);

/// Warm servers one adapter keeps by default; past it the least recently used one shuts down.
const DEFAULT_CAPACITY: usize = 4;

/// Idle timeout in seconds before an unused warm language server session is evicted.
const DEFAULT_IDLE_SECS: u64 = 600;

/// Public handle alias for a live language server session.
pub(crate) type LspClient = Session;

/// The warm sessions of one adapter, keyed by `(root, executable)`: one live server per
/// checkout and `tsgo`, each behind its own lock, so validations of different roots (or of the
/// same root through a different `tsgo`) neither serialize behind one another nor restart each
/// other's server. At most `capacity` servers stay warm; the least recently used one beyond it
/// is shut down once its in-flight validation (if any) finishes.
#[derive(Debug)]
pub(crate) struct LspPool {
    state: Mutex<PoolState>,
}

impl Default for LspPool {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_CAPACITY)
    }
}

#[derive(Debug)]
struct PoolState {
    sessions: Slots<SessionKey, Option<LspClient>>,
    /// Executables that could not start a usable server; the CLI checker is used instead.
    unsupported: BTreeSet<PathBuf>,
    /// Cached TS 7 / `--lsp` capability probes keyed by `(executable_path, mtime)`.
    capabilities: BTreeMap<(PathBuf, Option<SystemTime>), bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SessionKey {
    root: PathBuf,
    project: Option<PathBuf>,
    executable: PathBuf,
    baseline: Option<String>,
    /// Dedicated read-only `main` session; never receives uncommitted multi-tx `didOpen` overlays.
    read_only: bool,
}

impl SessionKey {
    /// The key of the dedicated read-only `main` session.
    fn read_only(executable: &Path, root: &Path, project: Option<&Path>) -> Self {
        Self {
            root: root.to_path_buf(),
            project: project.map(Path::to_path_buf),
            executable: executable.to_path_buf(),
            baseline: None,
            read_only: true,
        }
    }
}

#[derive(Debug)]
struct Slots<K, V> {
    capacity: usize,
    clock: u64,
    entries: BTreeMap<K, (Arc<Mutex<V>>, u64, Instant)>,
}

impl<K: Ord + Clone, V: Default> Slots<K, V> {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            clock: 0,
            entries: BTreeMap::new(),
        }
    }

    /// The slot of `key` (a new, default one if absent), marked most recently used.
    fn checkout(&mut self, key: &K) -> Arc<Mutex<V>> {
        let now = now_instant();
        self.evict_idle_at(idle_timeout(), now);
        self.clock += 1;
        let clock = self.clock;
        let (slot, used, last_used) = self
            .entries
            .entry(key.clone())
            .or_insert_with(|| (Arc::new(Mutex::new(V::default())), clock, now));
        *used = clock;
        *last_used = now;
        let slot = Arc::clone(slot);
        while self.entries.len() > self.capacity {
            let oldest = self
                .entries
                .iter()
                .filter(|(other, _)| *other != key)
                .min_by_key(|(_, (_, used, _))| *used)
                .map(|(other, _)| other.clone());
            match oldest {
                Some(oldest) => self.entries.remove(&oldest),
                None => break,
            };
        }
        slot
    }

    /// Forget `key`'s slot (callers still holding it keep it until they release it).
    fn remove(&mut self, key: &K) {
        self.entries.remove(key);
    }

    #[cfg(test)]
    fn keys(&self) -> Vec<K> {
        self.entries.keys().cloned().collect()
    }

    /// Evict entries whose last checkout elapsed past `timeout` relative to `now`.
    fn evict_idle_at(&mut self, timeout: Duration, now: Instant) {
        self.entries
            .retain(|_, (_, _, last_used)| now.saturating_duration_since(*last_used) <= timeout);
    }
}

/// One validation against the checkout at `root`.
#[derive(Debug)]
pub(crate) struct Request<'a> {
    /// The `tsgo` to run (project-local first, then `PATH`).
    pub(crate) executable: PathBuf,
    /// Canonical repository root the server is rooted at.
    pub(crate) root: PathBuf,
    /// Configured repo-relative TypeScript project, if explicitly selected.
    pub(crate) project: Option<PathBuf>,
    /// Checkout baseline identifier (e.g. Git HEAD SHA) for checkout-keyed warm reuse.
    pub(crate) baseline: Option<String>,
    /// Absolute paths overlaid with these exact bytes for this call only.
    pub(crate) open: Vec<(PathBuf, &'a str)>,
    /// Absolute paths whose diagnostics are collected (each is also in `open`).
    pub(crate) targets: Vec<PathBuf>,
    /// Absolute paths whose on-disk changes since the previous call must reach the server.
    pub(crate) watched: Vec<PathBuf>,
    /// `node_modules` directories: when one changes (an install), the server restarts.
    pub(crate) modules: Vec<PathBuf>,
}

impl LspPool {
    /// A pool keeping at most `capacity` (at least one) warm servers.
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            state: Mutex::new(PoolState {
                sessions: Slots::new(capacity),
                unsupported: BTreeSet::new(),
                capabilities: BTreeMap::new(),
            }),
        }
    }

    /// Error diagnostics of every target in `request`, from the warm server for its root and
    /// executable (started, or restarted after an exit, a failure or an install, as needed).
    /// Only that server's slot is locked meanwhile: other roots are served in parallel. Every
    /// document opened for the call is closed again before this returns. On `Err` the caller
    /// falls back to the CLI checker.
    pub(crate) fn diagnose(
        &self,
        request: &Request<'_>,
    ) -> Result<BTreeMap<PathBuf, Vec<LspDiagnostic>>, String> {
        fn resolve_git_ref(git_dir: &Path, ref_name: &str) -> Option<String> {
            let common = fs::read_to_string(git_dir.join("commondir")).ok().map(|t| {
                let rel = Path::new(t.trim());
                if rel.is_absolute() {
                    rel.to_path_buf()
                } else {
                    git_dir.join(rel)
                }
            });
            for base in [Some(git_dir), common.as_deref()].into_iter().flatten() {
                if let Ok(text) = fs::read_to_string(base.join(ref_name)) {
                    return Some(text.trim().to_owned());
                }
            }
            let packed =
                fs::read_to_string(common.as_deref().unwrap_or(git_dir).join("packed-refs"))
                    .ok()?;
            packed.lines().find_map(|line| {
                let (sha, name) = line.trim().split_once(' ')?;
                (!sha.starts_with(['#', '^']) && name.trim() == ref_name).then(|| sha.to_owned())
            })
        }
        fn checkout_head_matches(root: &Path, expected: &str) -> bool {
            let Some((repo_dir, dot_git)) = root.ancestors().find_map(|d| {
                let c = d.join(".git");
                c.exists().then_some((d, c))
            }) else {
                return true;
            };
            let git_dir = if dot_git.is_dir() {
                dot_git
            } else {
                let Some(t) = fs::read_to_string(&dot_git).ok().and_then(|s| {
                    s.trim()
                        .strip_prefix("gitdir:")
                        .map(str::trim)
                        .map(PathBuf::from)
                }) else {
                    return true;
                };
                if t.is_absolute() { t } else { repo_dir.join(t) }
            };
            let Ok(head) = fs::read_to_string(git_dir.join("HEAD")) else {
                return true;
            };
            let head = head.trim();
            let Some(sha) = head.strip_prefix("ref:").map_or_else(
                || Some(head.to_owned()),
                |r| resolve_git_ref(&git_dir, r.trim()),
            ) else {
                return true;
            };
            sha.len() < 40
                || !sha.bytes().all(|b| b.is_ascii_hexdigit())
                || (expected.len() >= 7
                    && sha.len() >= expected.len()
                    && sha[..expected.len()].eq_ignore_ascii_case(expected))
        }
        if let Some(expected) = request.baseline.as_deref()
            && !checkout_head_matches(&request.root, expected)
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state
                .sessions
                .entries
                .retain(|other, _| other.root != request.root);
            return Err(format!(
                "checkout HEAD at {} no longer matches baseline {expected}",
                request.root.display()
            ));
        }
        let key = SessionKey {
            root: request.root.clone(),
            project: request.project.clone(),
            executable: request.executable.clone(),
            baseline: request.baseline.clone(),
            read_only: false,
        };
        let modules = fingerprint_modules(&request.modules);
        self.with_session(&key, modules, |running| running.diagnose(request))
    }

    /// Resolve `textDocument/definition` via a dedicated read-only `main` session.
    pub(crate) fn definition_on_main(
        &self,
        executable: &Path,
        root: &Path,
        project: Option<&Path>,
        file: &Path,
        line: usize,
        character: usize,
    ) -> Result<Vec<LspLocation>, String> {
        // @sace-calls definition
        // @sace-calls read_only
        // @sace-calls fingerprint_checkout
        let key = SessionKey::read_only(executable, root, project);
        let uri = file_uri(file);
        self.with_session(&key, fingerprint_checkout(root), |running| {
            running.definition(&uri, line, character)
        })
    }

    /// Resolve `textDocument/references` via the same dedicated read-only `main` session.
    /// `Ok(None)`: the server offers no `referencesProvider`. The file is deliberately not
    /// opened: an open document narrows `tsgo`'s search to that file's default project, hiding
    /// references from sibling projects such as the tests'.
    pub(crate) fn references_on_main(
        &self,
        executable: &Path,
        root: &Path,
        project: Option<&Path>,
        file: &Path,
        line: usize,
        character: usize,
    ) -> Result<Option<Vec<LspLocation>>, String> {
        // @sace-calls references
        // @sace-calls read_only
        // @sace-calls fingerprint_checkout
        let key = SessionKey::read_only(executable, root, project);
        let uri = file_uri(file);
        self.with_session(&key, fingerprint_checkout(root), |running| {
            running.references(&uri, line, character)
        })
    }

    /// Run `action` against a warm session for `key`, starting or restarting as needed.
    fn with_session<T>(
        &self,
        key: &SessionKey,
        modules: BTreeMap<PathBuf, Option<SystemTime>>,
        action: impl FnOnce(&mut Session) -> Result<T, String>,
    ) -> Result<T, String> {
        let slot = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if state.unsupported.contains(&key.executable) {
                return Err(format!(
                    "{} has no usable language server",
                    key.executable.display()
                ));
            }
            if key.baseline.is_some() {
                state.sessions.entries.retain(|other, _| {
                    !(other.root == key.root
                        && other.project == key.project
                        && other.executable == key.executable
                        && other.read_only == key.read_only
                        && other.baseline.is_some()
                        && other.baseline != key.baseline)
                });
            }
            Slots::checkout(&mut state.sessions, key)
        };
        let mut session = slot.lock().unwrap_or_else(PoisonError::into_inner);
        let reusable = session.as_mut().is_some_and(|session| {
            session.dirty_uris.is_empty()
                && session.modules == modules
                && session
                    .child
                    .as_mut()
                    .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
        });
        if !reusable {
            *session = None;
            match Session::start(&key.executable, &key.root, modules) {
                Ok(started) => *session = Some(started),
                Err(Failure::Unsupported(error)) => {
                    let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                    state.unsupported.insert(key.executable.clone());
                    state.sessions.remove(key);
                    return Err(error);
                }
                Err(Failure::Failed(error)) => return Err(error),
            }
        }
        let Some(running) = session.as_mut() else {
            return Err("tsgo --lsp session is unavailable".into());
        };
        let result = action(running);
        if result.is_err() || !running.dirty_uris.is_empty() {
            *session = None;
        }
        result
    }

    /// Probe and memoize whether `executable` supports TS 7 `--lsp`, keyed by `(path, mtime)`.
    pub(crate) fn cached_capability(
        &self,
        executable: &Path,
        probe: impl FnOnce(&Path) -> bool,
    ) -> bool {
        let mtime = fs::metadata(executable)
            .and_then(|meta| meta.modified())
            .ok();
        let key = (executable.to_path_buf(), mtime);
        if let Some(&supported) = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .capabilities
            .get(&key)
        {
            return supported;
        }
        let supported = probe(executable);
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .capabilities
            .insert(key, supported);
        supported
    }
}

/// Why a server could not be started.
#[derive(Debug)]
enum Failure {
    /// This executable cannot serve pull diagnostics (missing, too old, or hung on start).
    Unsupported(String),
    /// A transient failure; the next call tries again.
    Failed(String),
}

pub(crate) struct Session {
    child: Option<Child>,
    stdin: Option<Box<dyn Write + Send>>,
    messages: Receiver<Value>,
    next_id: u64,
    next_version: u64,
    timeout: Duration,
    /// Size and modification time of each watched file when the server last saw it.
    files: BTreeMap<PathBuf, Option<(u64, Option<SystemTime>)>>,
    /// Modification times of the `node_modules` directories when the server started.
    modules: BTreeMap<PathBuf, Option<SystemTime>>,
    /// Whether the server has already read the checkout (its disk cache may be stale).
    used: bool,
    /// URIs opened via `didOpen` and not yet confirmed closed via `didClose`.
    dirty_uris: BTreeSet<String>,
    /// Whether the server advertised `definitionProvider` during `initialize`.
    supports_definition: bool,
    /// Whether the server advertised `referencesProvider` during `initialize`.
    supports_references: bool,
}

impl Session {
    fn start(
        executable: &Path,
        root: &Path,
        modules: BTreeMap<PathBuf, Option<SystemTime>>,
    ) -> Result<Self, Failure> {
        let mut command = sace_host::command(executable);
        command
            .args(["--lsp", "--stdio"])
            .current_dir(root)
            .env_clear()
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for key in [
            "PATH",
            "HOME",
            "USERPROFILE",
            "SYSTEMROOT",
            "WINDIR",
            "COMSPEC",
            "PATHEXT",
            "TEMP",
            "TMP",
            "TMPDIR",
        ] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        let mut child = sace_host::spawn_in_group_with_stdin(&mut command, Stdio::piped())
            .map_err(|error| {
                let message = format!("could not start {} --lsp: {error}", executable.display());
                // A missing working directory can also cause NotFound. Only cache an
                // executable-wide failure when the requested working directory is valid.
                let program_unavailable = error.kind() == io::ErrorKind::NotFound
                    || (cfg!(windows) && matches!(error.raw_os_error(), Some(2 | 3 | 193 | 216)));
                if program_unavailable && root.is_dir() {
                    Failure::Unsupported(message)
                } else {
                    Failure::Failed(message)
                }
            })?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            sace_host::kill_tree(&mut child);
            let _ = child.wait();
            return Err(Failure::Failed("tsgo --lsp has no stdio pipes".into()));
        };
        let (sender, messages) = mpsc::channel();
        if let Err(error) = thread::Builder::new()
            .name("sace-tsgo-lsp".into())
            .spawn(move || read_messages(stdout, &sender))
        {
            sace_host::kill_tree(&mut child);
            let _ = child.wait();
            return Err(Failure::Failed(format!(
                "could not read tsgo --lsp output: {error}"
            )));
        }
        let mut session = Self {
            child: Some(child),
            stdin: Some(Box::new(stdin)),
            messages,
            next_id: 1,
            next_version: 1,
            timeout: sace_host::timeout_from_env("SACE_TS_EXTERNAL_TIMEOUT_MS", REQUEST_TIMEOUT),
            files: BTreeMap::new(),
            modules,
            used: false,
            dirty_uris: BTreeSet::new(),
            supports_definition: false,
            supports_references: false,
        };
        let uri = file_uri(root);
        let params = json!({
            "processId": std::process::id(),
            "rootUri": uri,
            "workspaceFolders": [{"uri": uri, "name": "sace"}],
            "capabilities": {"textDocument": {
                "synchronization": {"dynamicRegistration": false},
                "diagnostic": {"dynamicRegistration": false},
                "definition": {"dynamicRegistration": false, "linkSupport": true},
                "references": {"dynamicRegistration": false},
            }},
        });
        let initialized = session
            .request(
                "initialize",
                &params,
                session.timeout.min(INITIALIZE_TIMEOUT),
            )
            .map_err(Failure::Unsupported)?;
        if initialized
            .pointer("/capabilities/diagnosticProvider")
            .is_none_or(Value::is_null)
        {
            return Err(Failure::Unsupported(format!(
                "{} --lsp does not offer pull diagnostics",
                executable.display()
            )));
        }
        // @sace-calls advertises
        session.supports_definition = advertises(&initialized, "definitionProvider");
        session.supports_references = advertises(&initialized, "referencesProvider");
        session
            .notify("initialized", &json!({}))
            .map_err(Failure::Failed)?;
        Ok(session)
    }

    fn diagnose(
        &mut self,
        request: &Request<'_>,
    ) -> Result<BTreeMap<PathBuf, Vec<LspDiagnostic>>, String> {
        if !self.dirty_uris.is_empty() {
            return Err("tsgo --lsp session has unclosed overlay documents".into());
        }
        self.refresh(&request.watched)?;
        self.used = true;
        let mut documents = OpenDocuments {
            session: self,
            opened: Vec::new(),
            uris: BTreeSet::new(),
        };
        for (path, text) in &request.open {
            documents.open(path, text)?;
        }
        let mut diagnostics = BTreeMap::new();
        for target in &request.targets {
            let timeout = documents.session.timeout;
            let report = documents.session.request(
                "textDocument/diagnostic",
                &json!({"textDocument": {"uri": file_uri(target)}}),
                timeout,
            )?;
            diagnostics.insert(target.clone(), parse_report(&report)?);
        }
        let mut virtual_deleted = Vec::new();
        for (path, uri) in std::mem::take(&mut documents.opened) {
            documents.uris.remove(&uri);
            documents.session.notify(
                "textDocument/didClose",
                &json!({"textDocument": {"uri": uri}}),
            )?;
            documents.session.dirty_uris.remove(&uri);
            if fs::symlink_metadata(&path).is_err() {
                documents.session.files.insert(path, None);
                virtual_deleted.push(json!({"uri": uri, "type": 3}));
            }
        }
        if !virtual_deleted.is_empty() {
            documents.session.notify(
                "workspace/didChangeWatchedFiles",
                &json!({"changes": virtual_deleted}),
            )?;
        }
        Ok(diagnostics)
    }

    /// Tell the server which watched files changed on disk since it last saw them: it has no
    /// file watcher of its own here, so it would otherwise keep checking against stale bytes.
    fn refresh(&mut self, watched: &[PathBuf]) -> Result<(), String> {
        let mut changes = Vec::new();
        for path in watched {
            let current = fs::metadata(path)
                .ok()
                .map(|metadata| (metadata.len(), metadata.modified().ok()));
            let kind = match self.files.insert(path.clone(), current) {
                Some(previous) if previous == current => continue,
                None if !self.used => continue,
                Some(None) => 1,
                Some(Some(_)) | None if current.is_none() => 3,
                Some(Some(_)) | None => 2,
            };
            changes.push(json!({"uri": file_uri(path), "type": kind}));
        }
        if changes.is_empty() {
            return Ok(());
        }
        self.notify(
            "workspace/didChangeWatchedFiles",
            &json!({"changes": changes}),
        )
    }

    fn notify(&mut self, method: &str, params: &Value) -> Result<(), String> {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    fn send(&mut self, message: &Value) -> Result<(), String> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| "tsgo --lsp input is closed".to_owned())?;
        write_frame(stdin, message).map_err(|error| format!("tsgo --lsp write failed: {error}"))
    }

    /// Send request `method` and wait for its answer, serving the server's own requests
    /// meanwhile. The deadline is measured by the waits themselves (no clock is read, like
    /// [`sace_host::wait_bounded`]): each idle poll counts in full and each message
    /// [`MESSAGE_COST`], so a chatty server cannot hold the call open forever.
    fn request(
        &mut self,
        method: &str,
        params: &Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let mut waited = Duration::ZERO;
        loop {
            let step = POLL_INTERVAL.min(timeout.saturating_sub(waited));
            let message = match self.messages.recv_timeout(step) {
                Ok(message) => {
                    waited += MESSAGE_COST;
                    message
                }
                Err(RecvTimeoutError::Timeout) if waited < timeout => {
                    waited += step.max(MESSAGE_COST);
                    continue;
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err(format!(
                        "tsgo --lsp did not answer {method} within {} ms \
                         (SACE_TS_EXTERNAL_TIMEOUT_MS)",
                        timeout.as_millis()
                    ));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(format!("tsgo --lsp exited during {method}"));
                }
            };
            if let Some(server_method) = message.get("method").and_then(Value::as_str) {
                if let Some(request_id) = message.get("id") {
                    let result = server_request_result(server_method, &message);
                    self.send(&json!({"jsonrpc": "2.0", "id": request_id, "result": result}))?;
                }
                continue;
            }
            if message.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = message.get("error") {
                return Err(format!("tsgo --lsp {method} failed: {error}"));
            }
            return Ok(message.get("result").cloned().unwrap_or(Value::Null));
        }
    }

    /// Query `textDocument/definition` at 0-indexed `(line, character)` of `uri`.
    pub(crate) fn definition(
        &mut self,
        uri: &str,
        line: usize,
        character: usize,
    ) -> Result<Vec<LspLocation>, String> {
        if !self.supports_definition {
            return Ok(Vec::new());
        }
        let params = json!({
            "textDocument": {"uri": uri},
            "position": {"line": line, "character": character},
        });
        let response = self.request("textDocument/definition", &params, self.timeout)?;
        Ok(parse_definition_locations(&response))
    }

    /// Query `textDocument/references` (declarations excluded) at 0-indexed `(line, character)`
    /// of `uri`; `None` when the server offers no `referencesProvider`.
    pub(crate) fn references(
        &mut self,
        uri: &str,
        line: usize,
        character: usize,
    ) -> Result<Option<Vec<LspLocation>>, String> {
        if !self.supports_references {
            return Ok(None);
        }
        let params = json!({
            "textDocument": {"uri": uri},
            "position": {"line": line, "character": character},
            "context": {"includeDeclaration": false},
        });
        let response = self.request("textDocument/references", &params, self.timeout)?;
        // A reference answer is `Location[] | null`, a subset of the definition shapes.
        Ok(Some(parse_definition_locations(&response)))
    }

    /// Build an in-memory LSP client session over arbitrary writer/receiver streams for tests.
    #[cfg(test)]
    pub(crate) fn for_test(stdin: Box<dyn Write + Send>, messages: Receiver<Value>) -> Self {
        Self {
            child: None,
            stdin: Some(stdin),
            messages,
            next_id: 1,
            next_version: 1,
            timeout: REQUEST_TIMEOUT,
            files: BTreeMap::new(),
            modules: BTreeMap::new(),
            used: false,
            dirty_uris: BTreeSet::new(),
            supports_definition: true,
            supports_references: true,
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else {
            self.stdin = None;
            return;
        };
        if matches!(child.try_wait(), Ok(None)) {
            let _ = self.request("shutdown", &Value::Null, SHUTDOWN_TIMEOUT);
            let _ = self.notify("exit", &Value::Null);
        }
        // Closing stdin ends the server's read loop; past the deadline its tree is killed.
        self.stdin = None;
        let _ = sace_host::wait_bounded(&mut child, SHUTDOWN_TIMEOUT);
    }
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("next_id", &self.next_id)
            .field("supports_definition", &self.supports_definition)
            .finish_non_exhaustive()
    }
}

/// Documents opened for one call; each is closed again when this guard drops, even on an error,
/// so no staged buffer outlives its validation.
struct OpenDocuments<'a> {
    session: &'a mut Session,
    opened: Vec<(PathBuf, String)>,
    uris: BTreeSet<String>,
}

impl OpenDocuments<'_> {
    fn open(&mut self, path: &Path, text: &str) -> Result<(), String> {
        let uri = file_uri(path);
        if self.uris.contains(&uri) {
            return Ok(());
        }
        let version = self.session.next_version;
        self.session.next_version += 1;
        self.session.dirty_uris.insert(uri.clone());
        self.session.notify(
            "textDocument/didOpen",
            &json!({"textDocument": {
                "uri": uri,
                "languageId": language_id(path),
                "version": version,
                "text": text,
            }}),
        )?;
        self.uris.insert(uri.clone());
        self.opened.push((path.to_path_buf(), uri));
        Ok(())
    }
}

impl Drop for OpenDocuments<'_> {
    fn drop(&mut self) {
        for (_, uri) in std::mem::take(&mut self.opened) {
            self.uris.remove(&uri);
            if self
                .session
                .notify(
                    "textDocument/didClose",
                    &json!({"textDocument": {"uri": uri}}),
                )
                .is_ok()
            {
                self.session.dirty_uris.remove(&uri);
            }
        }
    }
}

impl std::fmt::Debug for OpenDocuments<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("OpenDocuments")
            .field("uris", &self.uris)
            .finish_non_exhaustive()
    }
}

fn fingerprint_modules(modules: &[PathBuf]) -> BTreeMap<PathBuf, Option<SystemTime>> {
    modules
        .iter()
        .map(|path| {
            let modified = fs::metadata(path).and_then(|metadata| metadata.modified());
            (path.clone(), modified.ok())
        })
        .collect()
}

/// Modification times of the checkout's Git `HEAD` and index. The read-only `main` session has
/// no file watcher, so a pull or checkout must restart it rather than answer from stale files.
fn fingerprint_checkout(root: &Path) -> BTreeMap<PathBuf, Option<SystemTime>> {
    fingerprint_modules(&[root.join(".git/HEAD"), root.join(".git/index")])
}

fn advertises(initialized: &Value, provider: &str) -> bool {
    !matches!(
        initialized.pointer(&format!("/capabilities/{provider}")),
        None | Some(Value::Null | Value::Bool(false))
    )
}

#[expect(
    clippy::disallowed_methods,
    reason = "process-local LSP idle eviction timeout only; never enters deterministic state"
)]
fn now_instant() -> Instant {
    Instant::now()
}

fn idle_timeout() -> Duration {
    std::env::var("SACE_LSP_IDLE_SECS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map_or_else(
            || Duration::from_secs(DEFAULT_IDLE_SECS),
            Duration::from_secs,
        )
}

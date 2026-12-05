//! Atomic live adapter promotion (`POST /v1/repos/{repo}/adapters`,
//! `sace-server repo add-adapter`): register new language adapter(s) on a LIVE repository and
//! promote, in place, every container on `main` whose path the new adapter claims (e.g. files
//! tracked as opaque `text` documents since Day 0) into a full AST symbol graph.
//!
//! The promotion is gated and fail-closed (`models/adapter_promotion.qnt`,
//! `proofs/SACE/AdapterPromotion.lean`):
//!
//! 1. Spec syntax, duplicates and already-registered languages are rejected first.
//! 2. [`plan_promotion`] materializes ONLY the candidate containers' projected bytes (read from
//!    the SACE snapshot, never from the host checkout) into a private scratch directory, runs the
//!    new adapter's `import_files` over them, and requires, for EVERY candidate, zero
//!    diagnostics from `validate_scoped` AND a byte-exact projection gate:
//!    `new_adapter.project_container(promoted, new_container)` equals the pre-promotion bytes.
//!    Any spawn, import, diagnostic or byte mismatch aborts with [`PromotionError::Failed`]
//!    (`422 promotion_failed`) before anything is written.
//! 3. [`commit_promotion`] lands the rewrite on `main` as ONE MVCC commit (old symbols
//!    tombstoned with a `sym_ver` bump, promoted containers + symbols inserted). Open
//!    transactions on unrelated containers rebase cleanly; a transaction that edits a promoted
//!    container sees a standard write conflict. A concurrent commit that touched a candidate
//!    between plan and commit is a [`PromotionError::Conflict`].
//! 4. The registry persists `registry.json` only AFTER the commit landed, guarded by a
//!    write-ahead [`PromotionJournal`] so a crash between the two is rolled forward (commit on
//!    `main`) or discarded (no commit) on restart: the persisted adapter set and the languages
//!    on `main` never disagree.

use sace_engine::{LanguageAdapter, ObjectStore, StoreError, apply_overlay};
use sace_model::{Commit, Container, ContainerId, Snapshot, SymbolId, SymbolVersion};
use sace_sgp::adapter_catalog;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// One adapter registration: `(language, [program, args...])`, `["builtin"]` for in-process ones.
pub type AdapterSpec = (String, Vec<String>);

/// Longest accepted adapter language name.
pub const MAX_LANGUAGE_LEN: usize = 64;

/// Most adapter specs one request may add.
pub const MAX_SPECS_PER_REQUEST: usize = 16;

/// The ref promotions land on.
pub const PROMOTION_REF: &str = "main";

/// Every way a promotion can be refused or fail. [`Self::http_status`] maps it onto REST.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PromotionError {
    /// Malformed adapter spec (`400`).
    #[error("invalid adapter spec `{spec}`: {reason}")]
    InvalidSpec { spec: String, reason: String },
    /// No adapter spec at all (`400`).
    #[error("at least one adapter spec is required")]
    NoAdapters,
    /// Too many specs in one request (`400`).
    #[error("at most {MAX_SPECS_PER_REQUEST} adapter specs per request")]
    TooManyAdapters,
    /// The same language twice in one request (`400`).
    #[error("adapter language `{0}` is given more than once")]
    DuplicateLanguage(String),
    /// Malformed repo id (`400`).
    #[error("invalid repo_id `{0}`")]
    InvalidRepoId(String),
    /// Unknown repo (`404`).
    #[error("repo `{0}` is not registered")]
    RepoNotFound(String),
    /// The language already has an adapter on this repo (`409`).
    #[error("repo `{repo_id}` already has a `{language}` adapter")]
    AlreadyRegistered { repo_id: String, language: String },
    /// Another promotion of the same repo is running (`409`).
    #[error("an adapter promotion of repo `{0}` is already in progress")]
    InProgress(String),
    /// A concurrent commit touched a candidate container between plan and commit (`409`).
    #[error("promotion conflict: {0}")]
    Conflict(String),
    /// Fail-closed gate: spawn, import, diagnostic or byte-exact check failed (`422`).
    /// `path` is the offending container path (or `adapter:<lang>` for a spawn failure).
    #[error("promotion of `{path}` failed: {reason}")]
    Failed { path: String, reason: String },
    /// Storage failure (`500`).
    #[error("store error: {0}")]
    Store(String),
    /// Registry metadata / journal I/O failure (`500`).
    #[error("registry error: {0}")]
    Registry(String),
}

impl PromotionError {
    /// HTTP status of this error.
    pub fn http_status(&self) -> u16 {
        match self {
            Self::InvalidSpec { .. }
            | Self::NoAdapters
            | Self::TooManyAdapters
            | Self::DuplicateLanguage(_)
            | Self::InvalidRepoId(_) => 400,
            Self::RepoNotFound(_) => 404,
            Self::AlreadyRegistered { .. } | Self::InProgress(_) | Self::Conflict(_) => 409,
            Self::Failed { .. } => 422,
            Self::Store(_) | Self::Registry(_) => 500,
        }
    }

    /// Stable machine-readable error code.
    pub fn code(&self) -> &'static str {
        match self.http_status() {
            400 => "bad_request",
            404 => "not_found",
            409 => "conflict",
            422 => "promotion_failed",
            _ => "internal",
        }
    }

    fn failed(path: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::Failed {
            path: path.into(),
            reason: reason.into(),
        }
    }
}

impl From<StoreError> for PromotionError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::CasFailed { .. } => {
                Self::Conflict(format!("`{PROMOTION_REF}` moved during the promotion: {e}"))
            }
            other => Self::Store(other.to_string()),
        }
    }
}

// ── Adapter spec syntax (shared by REST, `repo register` and `repo add-adapter`) ─────────────

const SPEC_SYNTAX: &str =
    "expected lang=builtin, lang=program[,arg...] or lang=[\"program\",\"arg\",...]";

/// `[A-Za-z0-9][A-Za-z0-9._+-]{0,63}`.
fn valid_language(language: &str) -> bool {
    language.len() <= MAX_LANGUAGE_LEN
        && language
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && language
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'+' | b'-'))
}

/// Parse one `--adapter` spec: `lang=builtin`, `lang=program[,arg...]` or
/// `lang=["program","arg",...]` (a JSON array, for arguments containing commas).
pub fn parse_adapter_spec(spec: &str) -> Result<AdapterSpec, PromotionError> {
    let bad = |reason: &str| PromotionError::InvalidSpec {
        spec: spec.to_string(),
        reason: reason.to_string(),
    };
    let (language, command) = spec.split_once('=').ok_or_else(|| bad(SPEC_SYNTAX))?;
    let language = language.trim();
    if !valid_language(language) {
        return Err(bad("language must match [A-Za-z0-9][A-Za-z0-9._+-]{0,63}"));
    }
    let argv: Vec<String> = if command.trim_start().starts_with('[') {
        serde_json::from_str(command.trim())
            .map_err(|e| bad(&format!("invalid JSON argv array: {e}")))?
    } else {
        command.split(',').map(str::to_string).collect()
    };
    let Some(program) = argv.first() else {
        return Err(bad(SPEC_SYNTAX));
    };
    if program.trim().is_empty() {
        return Err(bad("empty adapter program"));
    }
    if argv.iter().any(|a| a.contains('\0')) {
        return Err(bad("adapter command contains a NUL byte"));
    }
    if program == "builtin" {
        if argv.len() != 1 {
            return Err(bad("`builtin` takes no arguments"));
        }
        if adapter_catalog::builtin_wiring(language).is_none() {
            return Err(bad(&format!(
                "`{language}` has no builtin implementation (supported: {})",
                adapter_catalog::builtin_languages_list()
            )));
        }
    }
    Ok((language.to_string(), argv))
}

/// Parse every spec and reject an empty list, too many specs, or a language given twice.
pub fn parse_adapter_specs<S: AsRef<str>>(specs: &[S]) -> Result<Vec<AdapterSpec>, PromotionError> {
    if specs.is_empty() {
        return Err(PromotionError::NoAdapters);
    }
    if specs.len() > MAX_SPECS_PER_REQUEST {
        return Err(PromotionError::TooManyAdapters);
    }
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        let parsed = parse_adapter_spec(spec.as_ref())?;
        if !seen.insert(parsed.0.clone()) {
            return Err(PromotionError::DuplicateLanguage(parsed.0));
        }
        out.push(parsed);
    }
    Ok(out)
}

/// Whether `spec` runs an external program (a stdio sidecar) rather than a builtin.
pub fn is_command_adapter(spec: &AdapterSpec) -> bool {
    !(spec.1.len() == 1 && spec.1.first().is_some_and(|p| p == "builtin"))
}

/// `[{ "language": .., "command": [..] }, ...]` rendering of adapter specs (REST + CLI output).
pub fn specs_json(specs: &[AdapterSpec]) -> serde_json::Value {
    serde_json::Value::Array(
        specs
            .iter()
            .map(|(language, command)| serde_json::json!({ "language": language, "command": command }))
            .collect(),
    )
}

/// Reject any `new` language that `existing` (the repo's live adapter set) already serves.
pub fn check_new_languages(
    repo_id: &str,
    existing: &[AdapterSpec],
    new: &[AdapterSpec],
) -> Result<(), PromotionError> {
    for (language, _) in new {
        if existing.iter().any(|(l, _)| l == language) {
            return Err(PromotionError::AlreadyRegistered {
                repo_id: repo_id.to_string(),
                language: language.clone(),
            });
        }
    }
    Ok(())
}

// ── The promotion engine (pure over `LanguageAdapter` + `ObjectStore`, plus scratch I/O) ─────

/// One container promoted in place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromotedContainer {
    pub path: String,
    pub from_language: String,
    pub to_language: String,
    pub old_container_id: ContainerId,
    pub new_container_id: ContainerId,
    /// Live symbols of the old container that were tombstoned.
    pub symbols_removed: usize,
    /// Symbols the new adapter extracted (now live).
    pub symbols_created: usize,
    /// Projected size, identical before and after (byte-exact gate).
    pub bytes: usize,
}

/// A fully validated promotion, ready for [`commit_promotion`]. Holds no locks.
#[derive(Debug, Clone)]
pub struct PromotionPlan {
    /// The `main` commit / snapshot the plan was validated against.
    pub base_commit: Commit,
    pub base_snapshot: Snapshot,
    pub promoted: Vec<PromotedContainer>,
    writes: BTreeMap<SymbolId, SymbolVersion>,
    containers: BTreeMap<ContainerId, Container>,
    removed: BTreeSet<ContainerId>,
    /// Old candidate container ids (their content must be unchanged at commit time).
    guarded: BTreeSet<ContainerId>,
}

impl PromotionPlan {
    /// Nothing to promote (no candidate container on `main`).
    pub fn is_empty(&self) -> bool {
        self.promoted.is_empty()
    }

    /// Promoted symbols created by this plan.
    pub fn symbols_created(&self) -> usize {
        self.promoted.iter().map(|p| p.symbols_created).sum()
    }
}

/// `true` for a relative, `..`-free path (safe to join under the scratch dir).
fn safe_relative(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

/// First differing byte offset of `a` and `b` (`None` when equal).
fn first_difference(a: &str, b: &str) -> Option<usize> {
    if a == b {
        return None;
    }
    Some(
        a.bytes()
            .zip(b.bytes())
            .position(|(x, y)| x != y)
            .unwrap_or_else(|| a.len().min(b.len())),
    )
}

/// The candidates of a promotion: live containers on `snapshot` whose path `combined` (the
/// router AFTER the promotion: old + new adapters) routes to one of `new_languages` while the
/// container is still stored under another language. Sorted by path.
pub fn promotion_candidates<'a>(
    snapshot: &'a Snapshot,
    combined: &dyn LanguageAdapter,
    new_languages: &BTreeSet<String>,
) -> Vec<(&'a Container, String)> {
    let mut out: Vec<(&Container, String)> = snapshot
        .containers
        .values()
        .filter_map(|c| {
            let lang = combined.language_for_path(&c.path_meta)?;
            (new_languages.contains(&lang) && c.language != lang).then_some((c, lang))
        })
        .collect();
    out.sort_by(|a, b| a.0.path_meta.cmp(&b.0.path_meta));
    out
}

/// Validate a promotion of `head` (the current `main`) without writing anything.
///
/// * `combined`: the post-promotion router (old + new adapters). It selects candidates by path
///   and renders the pre-promotion bytes (routing each old container to its OLD adapter).
/// * `added`: ONLY the new adapter(s). It imports the materialized files, validates the
///   promoted symbols and renders the post-promotion bytes.
/// * `scratch`: an empty private directory; candidate bytes are written below it.
pub fn plan_promotion(
    head: (Commit, Snapshot),
    combined: &dyn LanguageAdapter,
    added: &dyn LanguageAdapter,
    new_languages: &BTreeSet<String>,
    scratch: &Path,
) -> Result<PromotionPlan, PromotionError> {
    let (base_commit, base_snapshot) = head;
    let candidates = promotion_candidates(&base_snapshot, combined, new_languages);
    let mut plan = PromotionPlan {
        base_commit: base_commit.clone(),
        base_snapshot: Snapshot::default(),
        promoted: Vec::new(),
        writes: BTreeMap::new(),
        containers: BTreeMap::new(),
        removed: BTreeSet::new(),
        guarded: BTreeSet::new(),
    };
    if candidates.is_empty() {
        plan.base_snapshot = base_snapshot;
        return Ok(plan);
    }

    // 1. Pre-promotion bytes of every candidate, straight from the SACE snapshot.
    let mut before: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    let mut written_files: BTreeSet<String> = BTreeSet::new();
    for (ctr, _) in &candidates {
        let path = ctr.path_meta.clone();
        let projected = combined
            .project_container(&base_snapshot, &ctr.container_id)
            .map_err(|e| {
                PromotionError::failed(&path, format!("current adapter cannot project it: {e}"))
            })?;
        for (file, text) in &projected.files {
            if !safe_relative(file) {
                return Err(PromotionError::failed(
                    &path,
                    format!("projected file path `{file}` is not a safe relative path"),
                ));
            }
            if !written_files.insert(file.clone()) {
                return Err(PromotionError::failed(
                    &path,
                    format!("projected file `{file}` is claimed by two candidate containers"),
                ));
            }
            let target = scratch.join(file);
            if let Some(dir) = target.parent() {
                fs::create_dir_all(dir).map_err(|e| {
                    PromotionError::Registry(format!("scratch dir `{}`: {e}", dir.display()))
                })?;
            }
            fs::write(&target, text.as_bytes()).map_err(|e| {
                PromotionError::Registry(format!("scratch file `{}`: {e}", target.display()))
            })?;
        }
        before.insert(path, projected.files);
    }

    // 2. Import ONLY the materialized candidate files with the new adapter(s).
    let paths: Vec<String> = candidates
        .iter()
        .map(|(c, _)| c.path_meta.clone())
        .collect();
    let root = scratch.to_string_lossy();
    let mut partial = added.import_files(&root, &paths).map_err(|e| {
        PromotionError::failed(
            paths.first().map_or("", String::as_str),
            format!("new adapter import failed: {e}"),
        )
    })?;
    added
        .link_partial_import_at(&base_snapshot, &mut partial, Some(scratch))
        .map_err(|e| {
            PromotionError::failed(
                paths.first().map_or("", String::as_str),
                format!("new adapter link failed: {e}"),
            )
        })?;

    // 3. Pair every candidate with exactly one imported container at the same path.
    let mut imported_by_path: BTreeMap<&str, &Container> = BTreeMap::new();
    for c in partial.containers.values() {
        if imported_by_path.insert(c.path_meta.as_str(), c).is_some() {
            return Err(PromotionError::failed(
                &c.path_meta,
                "new adapter imported the path twice",
            ));
        }
    }
    let candidate_ids: BTreeSet<ContainerId> = candidates
        .iter()
        .map(|(c, _)| c.container_id.clone())
        .collect();
    for (path, c) in &imported_by_path {
        if !before.contains_key(*path) {
            return Err(PromotionError::failed(
                *path,
                "new adapter imported a container that is not a promotion candidate",
            ));
        }
        if base_snapshot
            .containers
            .get(&c.container_id)
            .is_some_and(|existing| !candidate_ids.contains(&existing.container_id))
        {
            return Err(PromotionError::failed(
                *path,
                format!(
                    "container id `{}` already belongs to another container",
                    c.container_id
                ),
            ));
        }
    }
    for sv in partial.symbols.values() {
        if let Some(existing) = base_snapshot.symbols.get(&sv.symbol_id)
            && existing.alive
            && !candidate_ids.contains(&existing.container_id)
        {
            return Err(PromotionError::failed(
                partial
                    .containers
                    .get(&sv.container_id)
                    .map_or("", |c| c.path_meta.as_str()),
                format!(
                    "symbol id `{}` already belongs to a live symbol of another container",
                    sv.symbol_id
                ),
            ));
        }
    }

    // 4. The post-promotion view: candidates swapped for their promoted form.
    let mut overlay = base_snapshot.clone();
    for cid in &candidate_ids {
        overlay.containers.remove(cid);
    }
    overlay
        .symbols
        .retain(|_, sv| !candidate_ids.contains(&sv.container_id));
    for (cid, c) in &partial.containers {
        overlay.containers.insert(cid.clone(), c.clone());
    }
    for (sid, sv) in &partial.symbols {
        overlay.symbols.insert(sid.clone(), sv.clone());
    }
    overlay.compute_id();

    // 5. Zero diagnostics on every promoted symbol.
    let promoted_symbols: BTreeSet<SymbolId> = partial
        .symbols
        .values()
        .filter(|sv| sv.alive)
        .map(|sv| sv.symbol_id.clone())
        .collect();
    if !promoted_symbols.is_empty()
        && let Err(diags) = added.validate_scoped(&overlay, &promoted_symbols)
    {
        let first = diags.first();
        let path = first
            .and_then(|d| overlay.symbols.get(&d.symbol_id))
            .and_then(|sv| overlay.containers.get(&sv.container_id))
            .map_or_else(
                || paths.first().cloned().unwrap_or_default(),
                |c| c.path_meta.clone(),
            );
        let reason = first.map_or_else(
            || "validation failed".to_string(),
            |d| {
                format!(
                    "{} diagnostic(s); first: {} (line {}): {}",
                    diags.len(),
                    d.symbol_id,
                    d.line,
                    d.message
                )
            },
        );
        return Err(PromotionError::failed(path, reason));
    }

    // 6. Byte-exact projection gate, for EVERY candidate.
    for (ctr, lang) in &candidates {
        let path = ctr.path_meta.as_str();
        let Some(new_ctr) = imported_by_path.get(path) else {
            return Err(PromotionError::failed(
                path,
                format!("new `{lang}` adapter did not import this path"),
            ));
        };
        if new_ctr.language != *lang {
            return Err(PromotionError::failed(
                path,
                format!(
                    "new adapter imported it as `{}`, expected `{lang}`",
                    new_ctr.language
                ),
            ));
        }
        let after = added
            .project_container(&overlay, &new_ctr.container_id)
            .map_err(|e| {
                PromotionError::failed(path, format!("new adapter cannot project it: {e}"))
            })?;
        let expected = before.get(path).cloned().unwrap_or_default();
        if after.files != expected {
            let reason = byte_mismatch_reason(&expected, &after.files);
            return Err(PromotionError::failed(path, reason));
        }
        let removed: Vec<&SymbolVersion> = base_snapshot
            .symbols
            .values()
            .filter(|sv| sv.alive && sv.container_id == ctr.container_id)
            .collect();
        let created = partial
            .symbols
            .values()
            .filter(|sv| sv.alive && sv.container_id == new_ctr.container_id)
            .count();
        plan.promoted.push(PromotedContainer {
            path: path.to_string(),
            from_language: ctr.language.clone(),
            to_language: lang.clone(),
            old_container_id: ctr.container_id.clone(),
            new_container_id: new_ctr.container_id.clone(),
            symbols_removed: removed
                .iter()
                .filter(|sv| !partial.symbols.contains_key(&sv.symbol_id))
                .count(),
            symbols_created: created,
            bytes: expected.values().map(String::len).sum(),
        });
        for sv in removed {
            if !partial.symbols.contains_key(&sv.symbol_id) {
                plan.writes.insert(sv.symbol_id.clone(), sv.deleted());
            }
        }
        plan.guarded.insert(ctr.container_id.clone());
        if !partial.containers.contains_key(&ctr.container_id) {
            plan.removed.insert(ctr.container_id.clone());
        }
    }
    for (sid, sv) in partial.symbols {
        plan.writes.insert(sid, sv);
    }
    plan.containers = partial.containers;
    plan.base_snapshot = base_snapshot;
    Ok(plan)
}

fn byte_mismatch_reason(
    expected: &BTreeMap<String, String>,
    actual: &BTreeMap<String, String>,
) -> String {
    let expected_files: Vec<&String> = expected.keys().collect();
    let actual_files: Vec<&String> = actual.keys().collect();
    if expected_files != actual_files {
        return format!(
            "byte-exact gate: projected files differ (before {expected_files:?}, after {actual_files:?})"
        );
    }
    for (file, want) in expected {
        let got = actual.get(file).map_or("", String::as_str);
        if let Some(offset) = first_difference(want, got) {
            return format!(
                "byte-exact gate: `{file}` differs at byte {offset} (before {} bytes, after {} bytes)",
                want.len(),
                got.len()
            );
        }
    }
    "byte-exact gate: projection differs".to_string()
}

/// MVCC check when `main` moved after the plan: every candidate container and every symbol that
/// lived in it must be byte-identical on `head`, and every promoted id still free.
fn ensure_candidates_unchanged(
    plan: &PromotionPlan,
    head: &Snapshot,
) -> Result<(), PromotionError> {
    for cid in &plan.guarded {
        if plan.base_snapshot.containers.get(cid) != head.containers.get(cid) {
            return Err(PromotionError::Conflict(format!(
                "container `{cid}` changed on `{PROMOTION_REF}` during the promotion; retry"
            )));
        }
    }
    let in_guarded = |sv: &SymbolVersion| plan.guarded.contains(&sv.container_id);
    for (sid, sv) in plan
        .base_snapshot
        .symbols
        .iter()
        .filter(|(_, sv)| in_guarded(sv))
    {
        if head.symbols.get(sid).map(|h| &h.version_hash) != Some(&sv.version_hash) {
            return Err(PromotionError::Conflict(format!(
                "symbol `{sid}` changed on `{PROMOTION_REF}` during the promotion; retry"
            )));
        }
    }
    for (sid, sv) in head.symbols.iter().filter(|(_, sv)| in_guarded(sv)) {
        if !plan.base_snapshot.symbols.contains_key(sid) && sv.alive {
            return Err(PromotionError::Conflict(format!(
                "symbol `{sid}` was added to a promoted container during the promotion; retry"
            )));
        }
    }
    for cid in plan.containers.keys() {
        if !plan.guarded.contains(cid) && head.containers.contains_key(cid) {
            return Err(PromotionError::Conflict(format!(
                "container id `{cid}` was taken during the promotion; retry"
            )));
        }
    }
    Ok(())
}

/// Land `plan` on `main` as ONE commit authored by `agent_id`.
///
/// Re-reads `main`: when it moved since [`plan_promotion`], the rewrite is rebased onto the new
/// head only if no candidate changed (else [`PromotionError::Conflict`]). `before_write` sees
/// the final commit (its id is fixed) before anything is stored, so the caller can journal it.
/// A lost ref race is a [`PromotionError::Conflict`] and moves nothing.
pub fn commit_promotion(
    store: &mut dyn ObjectStore,
    plan: &PromotionPlan,
    agent_id: &str,
    message: &str,
    now_ms: Option<u64>,
    before_write: &mut dyn FnMut(&Commit) -> Result<(), PromotionError>,
) -> Result<Commit, PromotionError> {
    let head_id = store.get_ref(PROMOTION_REF)?;
    let moved;
    let (head_commit, head_snap): (&Commit, &Snapshot) = if head_id == plan.base_commit.commit_id {
        (&plan.base_commit, &plan.base_snapshot)
    } else {
        let commit = store.get_commit(&head_id)?;
        let snap = store.get_snapshot(&commit.snapshot_id)?;
        ensure_candidates_unchanged(plan, &snap)?;
        moved = (commit, snap);
        (&moved.0, &moved.1)
    };
    let next_seq = head_commit.seq + 1;
    let mut base = head_snap.clone();
    for cid in &plan.removed {
        base.containers.remove(cid);
    }
    for (cid, c) in &plan.containers {
        base.containers.insert(cid.clone(), c.clone());
    }
    let touched: BTreeSet<ContainerId> = plan.containers.keys().cloned().collect();
    let empty = BTreeMap::new();
    let written: BTreeSet<SymbolId> = plan.writes.keys().cloned().collect();
    let provisional = apply_overlay(&base, &plan.writes, &empty, &touched, next_seq, None);
    let commit = Commit::new(
        vec![head_commit.commit_id.clone()],
        provisional.snapshot_id.clone(),
        agent_id,
        next_seq,
        written,
    )
    .with_meta(Some(message.to_string()), now_ms);
    let final_snap = apply_overlay(
        &base,
        &plan.writes,
        &empty,
        &touched,
        next_seq,
        Some(&commit.commit_id),
    );
    before_write(&commit)?;
    Ok(sace_engine::store::commit_snapshot_onto(
        store,
        PROMOTION_REF,
        Some((head_commit, head_snap)),
        final_snap,
        commit,
    )?)
}

/// Whether `commit_id` is reachable from `ref_name` (walks parents while their `seq` is not
/// below `seq`, so the walk is bounded by the commits landed since).
pub fn ref_contains(
    store: &dyn ObjectStore,
    ref_name: &str,
    commit_id: &str,
    seq: u64,
) -> Result<bool, PromotionError> {
    let Ok(head) = store.get_ref(ref_name) else {
        return Ok(false);
    };
    let mut stack = vec![head];
    let mut seen = BTreeSet::new();
    while let Some(id) = stack.pop() {
        if id == commit_id {
            return Ok(true);
        }
        if !seen.insert(id.clone()) {
            continue;
        }
        let commit = store.get_commit(&id)?;
        if commit.seq > seq {
            stack.extend(commit.parents);
        }
    }
    Ok(false)
}

// ── Write-ahead journal (crash recovery between the commit and `registry.json`) ─────────────

/// Current on-disk format version of a [`PromotionJournal`].
pub const JOURNAL_FORMAT_VERSION: u32 = 1;

/// `{data_dir}/{repo_id}.promotion.json`: written (`0600`, fsync, rename) right before the
/// promotion commit is stored, removed once `registry.json` holds the new adapter set. On
/// restart a surviving journal is rolled FORWARD (its commit is on `main`: persist `adapters`)
/// or DISCARDED (no commit: nothing was promoted), so `registry.json` and the languages on
/// `main` always agree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromotionJournal {
    pub version: u32,
    pub repo_id: String,
    /// The repo's FULL adapter set once the promotion lands.
    pub adapters: Vec<AdapterSpec>,
    pub commit_id: String,
    pub seq: u64,
    /// Pins of the newly added adapters (issue #139); absent in older journals.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub pins: BTreeMap<String, crate::adapter_pin::AdapterPin>,
}

/// Path of `repo_id`'s promotion journal inside `data_dir`.
pub fn journal_path(data_dir: &Path, repo_id: &str) -> PathBuf {
    data_dir.join(format!("{repo_id}.promotion.json"))
}

/// Read a journal (`Ok(None)` when absent).
pub fn read_journal(path: &Path) -> Result<Option<PromotionJournal>, PromotionError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(PromotionError::Registry(format!(
                "`{}`: {e}",
                path.display()
            )));
        }
    };
    let journal: PromotionJournal = serde_json::from_slice(&bytes).map_err(|e| {
        PromotionError::Registry(format!("corrupt journal `{}`: {e}", path.display()))
    })?;
    if journal.version != JOURNAL_FORMAT_VERSION {
        return Err(PromotionError::Registry(format!(
            "journal `{}` has unsupported version {}",
            path.display(),
            journal.version
        )));
    }
    Ok(Some(journal))
}

/// Remove a journal (missing is fine), then fsync its directory.
pub fn remove_journal(path: &Path) -> Result<(), PromotionError> {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(PromotionError::Registry(format!(
                "`{}`: {e}",
                path.display()
            )));
        }
    }
    if let Some(dir) = path.parent() {
        crate::registry::fsync_dir(dir);
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests;

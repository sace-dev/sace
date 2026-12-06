//! History & Merge Browser backend (dashboard v4).
//!
//! * `GET /v1/repos/{repo}/commits` with `cursor`, `branch` or `include_merged`: the WHOLE SACE
//!   commit DAG reachable from every ref (or from one branch), newest first by
//!   `(seq, timestamp_ms, commit_id)`, paginated, with merge detection, per-commit branch hints
//!   and the branches merged back into `main` or into each other. Without any of those keys the
//!   route keeps its legacy `log_commits` contract ([`crate::rest::commits`]).
//! * `GET /v1/repos/{repo}/git/commits`: read-only `git log` of the host checkout, paginated all
//!   the way to the initial commit, plus the local and `origin` branch heads.
//! * `GET /v1/repos/{repo}/git/commits/{sha}/diff`: one historical Git commit as a structured diff
//!   for the Diff Inspector.
//!
//! Git always runs as an argv (never a shell) on a blocking thread: refs and SHAs are validated
//! first, revisions follow `--end-of-options`, prompts / optional locks / external diff and
//! textconv drivers are disabled, and every call has a timeout and an output byte cap.

use crate::AppState;
use crate::auth::{AgentClaims, Role};
use crate::registry::RegistryError;
use crate::rest::{RestBackend, RestError, authorize};
use axum::Json;
use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use sace_engine::ObjectStore;
use serde::Deserialize;
use serde_json::{Value, json};
use std::any::Any;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Default page size of both history endpoints.
const DEFAULT_LIMIT: usize = 100;

/// Largest accepted page size (`limit` is clamped to `1..=MAX_LIMIT`).
const MAX_LIMIT: usize = 500;

/// Upper bound of SACE commits loaded for one history view (memory guard).
const MAX_DAG_COMMITS: usize = 200_000;

/// Refs checked as merge targets by the ancestry scan (`main` first).
const MAX_ANCESTRY_TARGETS: usize = 64;

/// Query keys that select the full-DAG view of `/commits` (otherwise: legacy `log_commits`).
const DAG_VIEW_KEYS: [&str; 3] = ["cursor", "branch", "include_merged"];

/// The protected default branch: listed first, preferred as merge target and branch hint.
const MAIN_REF: &str = "main";

/// Query of the full-DAG view of `GET /v1/repos/{repo}/commits`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistoryQuery {
    limit: Option<u64>,
    /// Offset (`"100"`) or the `commit_id` of the last row already shown.
    cursor: Option<String>,
    /// Restrict the walk to one SACE ref (default: every ref).
    branch: Option<String>,
    /// Include `merged_branches` (default `true`).
    include_merged: Option<bool>,
}

/// Query of `GET /v1/repos/{repo}/git/commits`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GitLogQuery {
    limit: Option<u64>,
    /// Offset into the `git log` of `git_ref`.
    cursor: Option<String>,
    #[serde(alias = "ref")]
    git_ref: Option<String>,
}

/// One SACE commit as the history browser needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DagCommit {
    commit_id: String,
    parents: Vec<String>,
    seq: u64,
    agent_id: String,
    timestamp_ms: Option<u64>,
    message: Option<String>,
    written_symbols: usize,
}

impl From<sace_model::Commit> for DagCommit {
    fn from(commit: sace_model::Commit) -> Self {
        Self {
            written_symbols: commit.written_symbols.len(),
            commit_id: commit.commit_id,
            parents: commit.parents,
            seq: commit.seq,
            agent_id: commit.agent_id,
            timestamp_ms: commit.timestamp_ms,
            message: commit.message,
        }
    }
}

impl DagCommit {
    /// Parse one `log_commits` tool row (the fallback for non-registry backends).
    fn from_summary(row: &Value) -> Option<Self> {
        Some(Self {
            commit_id: row["commit_id"].as_str()?.to_owned(),
            parents: row["parents"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            seq: row["seq"].as_u64().unwrap_or_default(),
            agent_id: row["agent_id"].as_str().unwrap_or_default().to_owned(),
            timestamp_ms: row["timestamp_ms"].as_u64(),
            message: row["message"].as_str().map(str::to_owned),
            written_symbols: row["written_symbols"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or_default(),
        })
    }

    fn is_merge(&self) -> bool {
        self.parents.len() > 1
    }

    fn sort_key(&self) -> (u64, u64, &str) {
        (
            self.seq,
            self.timestamp_ms.unwrap_or_default(),
            self.commit_id.as_str(),
        )
    }
}

/// A branch that was merged into another branch (by a merge commit or a fast-forward).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MergedBranch {
    name: String,
    merge_commit_id: Option<String>,
    target_branch: Option<String>,
    source_tip: String,
    timestamp_ms: Option<u64>,
    /// `merge_commit` or `fast_forward`.
    via: &'static str,
}

impl MergedBranch {
    fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "merge_commit_id": self.merge_commit_id,
            "target_branch": self.target_branch,
            "source_tip": self.source_tip,
            "timestamp_ms": self.timestamp_ms,
            "via": self.via,
        })
    }
}

/// Derived labels of a walked DAG.
#[derive(Debug, Default)]
pub(crate) struct DagAnalysis {
    /// `commit_id` -> ref names pointing at it (`main` first).
    refs_at: BTreeMap<String, Vec<String>>,
    /// `commit_id` -> the branch whose first-parent chain owns it.
    branch_hint: BTreeMap<String, String>,
    /// Merge `commit_id` -> name of the branch it merged in.
    merge_source: BTreeMap<String, String>,
    merged_branches: Vec<MergedBranch>,
}

/// A walked, ordered and analyzed SACE history.
#[derive(Debug)]
pub(crate) struct DagView {
    /// Newest first.
    commits: Vec<DagCommit>,
    refs: BTreeMap<String, String>,
    analysis: DagAnalysis,
    /// The walk stopped at [`MAX_DAG_COMMITS`].
    truncated: bool,
}

/// `GET /v1/repos/{repo}/commits`: the full SACE DAG view when `cursor`, `branch` or
/// `include_merged` is present, the legacy `log_commits` forwarding otherwise.
pub(crate) async fn repo_commits<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    uri: Uri,
) -> Result<Response, RestError> {
    if !wants_dag_view(uri.query()) {
        return crate::rest::commits(State(backend), headers, path, Query::try_from_uri(&uri))
            .await;
    }
    let Path(repo_id) = path.map_err(|e| invalid_path(&e))?;
    let claims = authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = Query::<HistoryQuery>::try_from_uri(&uri).map_err(|e| invalid_query(&e))?;
    let limit = clamp_limit(query.limit);
    let include_merged = query.include_merged.unwrap_or(true);
    let branch = query
        .branch
        .map(|b| b.trim().to_owned())
        .filter(|b| !b.is_empty());
    let cursor = query.cursor;
    let body = run_blocking(move || {
        let view = load_dag(&backend, &claims, &repo_id, branch.as_deref())?;
        let start = page_start(cursor.as_deref(), &view.commits)?;
        Ok(history_page(&repo_id, &view, start, limit, include_merged))
    })
    .await?;
    Ok(ok_json(body))
}

/// `GET /v1/repos/{repo}/git/commits`: paginated read-only `git log` of the host checkout.
pub(crate) async fn repo_git_commits<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<String>, PathRejection>,
    query: Result<Query<GitLogQuery>, QueryRejection>,
) -> Result<Response, RestError> {
    let Path(repo_id) = path.map_err(|e| invalid_path(&e))?;
    authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    let Query(query) = query.map_err(|e| invalid_query(&e))?;
    let limit = clamp_limit(query.limit);
    let offset = parse_offset(query.cursor.as_deref())?;
    let git_ref = query
        .git_ref
        .map(|r| r.trim().to_owned())
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| "HEAD".to_owned());
    validate_git_ref(&git_ref)?;
    let body = run_blocking(move || match git_checkout(&backend, &repo_id)? {
        Some(dir) => git_log_page(&dir, &repo_id, &git_ref, offset, limit),
        None => Ok(no_git_body(&repo_id, &git_ref)),
    })
    .await?;
    Ok(ok_json(body))
}

/// `GET /v1/repos/{repo}/git/commits/{sha}/diff`: one Git commit as a structured diff.
pub(crate) async fn repo_git_commit_diff<B: RestBackend>(
    State(backend): State<B>,
    headers: HeaderMap,
    path: Result<Path<(String, String)>, PathRejection>,
) -> Result<Response, RestError> {
    let Path((repo_id, sha)) = path.map_err(|e| invalid_path(&e))?;
    authorize(&backend, &headers, Role::Read, Some(&repo_id))?;
    validate_sha(&sha)?;
    let body = run_blocking(move || {
        let dir = git_checkout(&backend, &repo_id)?
            .ok_or_else(|| RestError::not_found(format!("repo `{repo_id}` has no Git checkout")))?;
        git_commit_diff(&dir, &sha)
    })
    .await?;
    Ok(ok_json(body))
}

fn ok_json(body: Value) -> Response {
    (StatusCode::OK, Json(body)).into_response()
}

fn invalid_path(rejection: &PathRejection) -> RestError {
    RestError::bad_request(format!("invalid path: {rejection}"))
}

fn invalid_query(rejection: &QueryRejection) -> RestError {
    RestError::bad_request(format!("invalid query: {rejection}"))
}

fn registry_error(error: &RegistryError) -> RestError {
    match error {
        RegistryError::NotFound(_) => RestError::not_found(error.to_string()),
        RegistryError::InvalidRepoId(_) => RestError::bad_request(error.to_string()),
        _ => RestError::internal(error.to_string()),
    }
}

async fn run_blocking<T, F>(call: F) -> Result<T, RestError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, RestError> + Send + 'static,
{
    tokio::task::spawn_blocking(call)
        .await
        .map_err(|e| RestError::internal(format!("history task failed: {e}")))?
}

/// Whether the `/commits` query asks for the full-DAG view (any of [`DAG_VIEW_KEYS`]).
fn wants_dag_view(query: Option<&str>) -> bool {
    query.is_some_and(|query| {
        query.split('&').any(|pair| {
            let key = pair.split('=').next().unwrap_or_default();
            DAG_VIEW_KEYS.contains(&key)
        })
    })
}

/// `limit` defaulted to [`DEFAULT_LIMIT`] and clamped to `1..=MAX_LIMIT`.
fn clamp_limit(limit: Option<u64>) -> usize {
    limit
        .map_or(DEFAULT_LIMIT, |n| usize::try_from(n).unwrap_or(MAX_LIMIT))
        .clamp(1, MAX_LIMIT)
}

/// A numeric pagination offset (`None` / empty = 0).
fn parse_offset(cursor: Option<&str>) -> Result<usize, RestError> {
    match cursor.map(str::trim).filter(|c| !c.is_empty()) {
        None => Ok(0),
        Some(cursor) => cursor
            .parse::<usize>()
            .map_err(|_| RestError::bad_request("cursor must be a non-negative offset")),
    }
}

/// First row of the page: a numeric offset, or the row after the `commit_id` given as cursor.
fn page_start(cursor: Option<&str>, commits: &[DagCommit]) -> Result<usize, RestError> {
    let Some(cursor) = cursor.map(str::trim).filter(|c| !c.is_empty()) else {
        return Ok(0);
    };
    if cursor.len() <= 12 && cursor.bytes().all(|b| b.is_ascii_digit()) {
        return parse_offset(Some(cursor));
    }
    commits
        .iter()
        .position(|c| c.commit_id == cursor)
        .map(|at| at + 1)
        .ok_or_else(|| {
            RestError::bad_request(
                "unknown cursor: expected an offset or a commit_id of this history",
            )
        })
}

/// Refs ordered `main` first, then by name.
fn ordered_refs(refs: &BTreeMap<String, String>) -> Vec<(&str, &str)> {
    let mut ordered: Vec<(&str, &str)> = refs
        .iter()
        .map(|(name, tip)| (name.as_str(), tip.as_str()))
        .collect();
    ordered.sort_by_key(|&(name, _)| (name != MAIN_REF, name));
    ordered
}

/// Walk heads: one `branch` (404 when unknown) or every ref.
fn select_heads(
    refs: &BTreeMap<String, String>,
    branch: Option<&str>,
) -> Result<Vec<String>, RestError> {
    match branch {
        Some(branch) => refs
            .get(branch)
            .map(|tip| vec![tip.clone()])
            .ok_or_else(|| RestError::not_found(format!("branch `{branch}` not found"))),
        None => Ok(ordered_refs(refs)
            .into_iter()
            .map(|(_, tip)| tip.to_owned())
            .collect()),
    }
}

/// Load the history of `repo_id`: straight from the registry store when `backend` is the real
/// [`AppState`], through the `list_branches` / `log_commits` tools otherwise.
fn load_dag<B: RestBackend>(
    backend: &B,
    claims: &AgentClaims,
    repo_id: &str,
    branch: Option<&str>,
) -> Result<DagView, RestError> {
    let any: &dyn Any = backend;
    if let Some(state) = any.downcast_ref::<AppState>() {
        let handle = state
            .registry
            .open_or_get(repo_id)
            .map_err(|e| registry_error(&e))?;
        let store = handle.store();
        return build_view(store.list_refs(), branch, |id| {
            store.get_commit(id).ok().map(DagCommit::from)
        });
    }
    let listed = backend.call_tool(repo_id, claims, "list_branches", &json!({}))?;
    let refs: BTreeMap<String, String> = listed["branches"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| {
            Some((
                b["name"].as_str()?.to_owned(),
                b["commit_id"].as_str()?.to_owned(),
            ))
        })
        .collect();
    let mut known: BTreeMap<String, DagCommit> = BTreeMap::new();
    for head in select_heads(&refs, branch)? {
        if known.contains_key(&head) {
            continue;
        }
        let params = json!({ "ref": head, "limit": MAX_DAG_COMMITS });
        let log = backend.call_tool(repo_id, claims, "log_commits", &params)?;
        for commit in log["commits"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(DagCommit::from_summary)
        {
            known.entry(commit.commit_id.clone()).or_insert(commit);
        }
    }
    build_view(refs, branch, |id| known.get(id).cloned())
}

/// Walk, order and analyze the history reachable from `branch` (or every ref).
fn build_view<F>(
    refs: BTreeMap<String, String>,
    branch: Option<&str>,
    load: F,
) -> Result<DagView, RestError>
where
    F: FnMut(&str) -> Option<DagCommit>,
{
    let heads = select_heads(&refs, branch)?;
    let (commits, truncated) = walk_dag(&heads, MAX_DAG_COMMITS, load);
    let targets: Vec<String> = match branch {
        Some(branch) => vec![branch.to_owned()],
        None => refs.keys().cloned().collect(),
    };
    let analysis = analyze(&commits, &refs, &targets);
    Ok(DagView {
        commits,
        refs,
        analysis,
        truncated,
    })
}

/// Every commit reachable from `heads` through ALL parents (at most `max`), newest first by
/// `(seq, timestamp_ms, commit_id)`. Commits `load` cannot find are skipped.
fn walk_dag<F>(heads: &[String], max: usize, mut load: F) -> (Vec<DagCommit>, bool)
where
    F: FnMut(&str) -> Option<DagCommit>,
{
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    for head in heads {
        if seen.insert(head.clone()) {
            queue.push_back(head.clone());
        }
    }
    let mut commits = Vec::new();
    let mut truncated = false;
    while let Some(id) = queue.pop_front() {
        if commits.len() >= max {
            truncated = true;
            break;
        }
        let Some(commit) = load(&id) else {
            continue;
        };
        for parent in &commit.parents {
            if seen.insert(parent.clone()) {
                queue.push_back(parent.clone());
            }
        }
        commits.push(commit);
    }
    commits.sort_by(|a, b| b.sort_key().cmp(&a.sort_key()));
    (commits, truncated)
}

/// Label the walked DAG: refs per commit, branch hints (first-parent chains claimed by `main`
/// first, then by the other refs, then by the source branch of each merge), merge sources and
/// the merged branches.
fn analyze(
    commits: &[DagCommit],
    refs: &BTreeMap<String, String>,
    targets: &[String],
) -> DagAnalysis {
    let index: BTreeMap<&str, usize> = commits
        .iter()
        .enumerate()
        .map(|(at, c)| (c.commit_id.as_str(), at))
        .collect();
    let order = ordered_refs(refs);
    let mut analysis = DagAnalysis::default();
    for &(name, tip) in &order {
        if index.contains_key(tip) {
            analysis
                .refs_at
                .entry(tip.to_owned())
                .or_default()
                .push(name.to_owned());
        }
    }
    for &(name, tip) in &order {
        claim_first_parent_chain(commits, &index, tip, name, &mut analysis.branch_hint);
    }
    for merge in commits.iter().filter(|c| c.is_merge()) {
        if let Some(source) = merge_source_hint(merge, &analysis.refs_at, &analysis.branch_hint) {
            analysis
                .merge_source
                .insert(merge.commit_id.clone(), source);
        }
    }
    // Newest merges first: a side branch is claimed before the merges nested inside it.
    for merge in commits.iter().filter(|c| c.is_merge()) {
        for (k, side) in merge.parents.iter().enumerate().skip(1) {
            let name = if k == 1 {
                analysis.merge_source.get(&merge.commit_id).cloned()
            } else {
                side_name(side, &analysis.refs_at, &analysis.branch_hint)
            };
            if let Some(name) = name {
                claim_first_parent_chain(commits, &index, side, &name, &mut analysis.branch_hint);
            }
        }
    }
    analysis.merged_branches = detect_merged_branches(commits, &index, &order, targets, &analysis);
    analysis
}

/// Give `name` to every not-yet-claimed commit on the first-parent chain from `tip`.
fn claim_first_parent_chain(
    commits: &[DagCommit],
    index: &BTreeMap<&str, usize>,
    tip: &str,
    name: &str,
    hints: &mut BTreeMap<String, String>,
) {
    let mut cursor = index.get(tip).copied();
    while let Some(at) = cursor {
        let commit = &commits[at];
        match hints.entry(commit.commit_id.clone()) {
            Entry::Occupied(_) => break,
            Entry::Vacant(slot) => {
                slot.insert(name.to_owned());
            }
        }
        cursor = commit
            .parents
            .first()
            .and_then(|parent| index.get(parent.as_str()).copied());
    }
}

/// The branch a merge commit merged in: its message (`merge <src> into <dst>`, Git's
/// `Merge branch '<src>'`, ...), else a ref on its second parent, else that parent's hint.
fn merge_source_hint(
    merge: &DagCommit,
    refs_at: &BTreeMap<String, Vec<String>>,
    hints: &BTreeMap<String, String>,
) -> Option<String> {
    if let Some((source, _)) = merge.message.as_deref().and_then(parse_merge_message) {
        return Some(source);
    }
    let side = merge.parents.get(1)?;
    let own = hints.get(&merge.commit_id);
    refs_at
        .get(side)
        .and_then(|names| names.iter().find(|name| Some(*name) != own))
        .or_else(|| hints.get(side).filter(|name| Some(*name) != own))
        .cloned()
}

/// A ref at `side`, else its branch hint.
fn side_name(
    side: &str,
    refs_at: &BTreeMap<String, Vec<String>>,
    hints: &BTreeMap<String, String>,
) -> Option<String> {
    refs_at
        .get(side)
        .and_then(|names| names.first())
        .or_else(|| hints.get(side))
        .cloned()
}

/// Every commit reachable from `tip` (inclusive) within the walked DAG.
fn ancestors_of<'a>(
    commits: &'a [DagCommit],
    index: &BTreeMap<&str, usize>,
    tip: &str,
) -> BTreeSet<&'a str> {
    let mut seen: BTreeSet<&'a str> = BTreeSet::new();
    let mut stack: Vec<usize> = index.get(tip).copied().into_iter().collect();
    while let Some(at) = stack.pop() {
        let commit = &commits[at];
        if seen.insert(commit.commit_id.as_str()) {
            stack.extend(
                commit
                    .parents
                    .iter()
                    .filter_map(|parent| index.get(parent.as_str()).copied()),
            );
        }
    }
    seen
}

/// Branches merged into other branches: every side parent of a merge commit (cross-branch
/// merges included), plus every live ref whose tip is an ancestor of another ref (`main` is
/// checked first), deduplicated by `(merge_commit_id, source_tip)`. Newest first.
fn detect_merged_branches(
    commits: &[DagCommit],
    index: &BTreeMap<&str, usize>,
    order: &[(&str, &str)],
    targets: &[String],
    analysis: &DagAnalysis,
) -> Vec<MergedBranch> {
    let mut merged: Vec<MergedBranch> = Vec::new();
    for merge in commits.iter().filter(|c| c.is_merge()) {
        let target = merge
            .message
            .as_deref()
            .and_then(parse_merge_message)
            .and_then(|(_, target)| target)
            .or_else(|| analysis.branch_hint.get(&merge.commit_id).cloned())
            .or_else(|| {
                analysis
                    .refs_at
                    .get(&merge.commit_id)
                    .and_then(|names| names.first().cloned())
            });
        for (k, side) in merge.parents.iter().enumerate().skip(1) {
            let named = if k == 1 {
                analysis.merge_source.get(&merge.commit_id).cloned()
            } else {
                None
            };
            let name = named
                .or_else(|| side_name(side, &analysis.refs_at, &analysis.branch_hint))
                .unwrap_or_else(|| short_id(side).to_owned());
            merged.push(MergedBranch {
                name,
                merge_commit_id: Some(merge.commit_id.clone()),
                target_branch: target.clone(),
                source_tip: side.clone(),
                timestamp_ms: merge.timestamp_ms,
                via: "merge_commit",
            });
        }
    }
    let mut recorded: BTreeSet<&str> = BTreeSet::new();
    for &(target, target_tip) in order
        .iter()
        .filter(|(name, _)| targets.iter().any(|t| t == name))
        .take(MAX_ANCESTRY_TARGETS)
    {
        let ancestors = ancestors_of(commits, index, target_tip);
        for &(name, tip) in order {
            if name == target
                || tip == target_tip
                || recorded.contains(name)
                || !ancestors.contains(tip)
            {
                continue;
            }
            recorded.insert(name);
            let merge = commits.iter().find(|c| {
                ancestors.contains(c.commit_id.as_str())
                    && c.parents.iter().skip(1).any(|p| p == tip)
            });
            let existing = merge.and_then(|m| {
                merged.iter_mut().find(|b| {
                    b.merge_commit_id.as_deref() == Some(m.commit_id.as_str())
                        && b.source_tip == tip
                })
            });
            if let Some(existing) = existing {
                // The live ref name is authoritative over message / hint guesses.
                name.clone_into(&mut existing.name);
                if existing.target_branch.is_none() {
                    existing.target_branch = Some(target.to_owned());
                }
            } else {
                let timestamp_ms = merge.map_or_else(
                    || index.get(tip).and_then(|&at| commits[at].timestamp_ms),
                    |m| m.timestamp_ms,
                );
                merged.push(MergedBranch {
                    name: name.to_owned(),
                    merge_commit_id: merge.map(|m| m.commit_id.clone()),
                    target_branch: Some(target.to_owned()),
                    source_tip: tip.to_owned(),
                    timestamp_ms,
                    via: if merge.is_some() {
                        "merge_commit"
                    } else {
                        "fast_forward"
                    },
                });
            }
        }
    }
    merged.sort_by(|a, b| {
        b.timestamp_ms
            .cmp(&a.timestamp_ms)
            .then_with(|| a.name.cmp(&b.name))
    });
    merged
}

/// `(source, target)` of a merge commit message: `merge <src> into <dst>`,
/// `Merge branch '<src>' [into <dst>]`, `Merge remote-tracking branch '<src>' into <dst>` or
/// `Merge pull request #N from <src>`. Free text such as `merge conflicts fixed` is `None`.
pub(crate) fn parse_merge_message(message: &str) -> Option<(String, Option<String>)> {
    let line = message.lines().next()?.trim();
    let (verb, rest) = line.split_once(char::is_whitespace)?;
    if !verb.eq_ignore_ascii_case("merge") {
        return None;
    }
    let mut rest = rest.trim();
    let mut explicit = false;
    for prefix in ["remote-tracking branch ", "branch ", "branches "] {
        if let Some(stripped) = strip_prefix_ci(rest, prefix) {
            rest = stripped.trim_start();
            explicit = true;
            break;
        }
    }
    if let Some(stripped) = strip_prefix_ci(rest, "pull request ") {
        let (_, from) = split_once_ci(stripped, " from ")?;
        return Some((branch_token(from)?, None));
    }
    match split_once_ci(rest, " into ") {
        Some((source, target)) => Some((branch_token(source)?, branch_token(target))),
        None if explicit => Some((branch_token(rest)?, None)),
        None => None,
    }
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        text.get(prefix.len()..)
    } else {
        None
    }
}

fn split_once_ci<'a>(text: &'a str, needle: &str) -> Option<(&'a str, &'a str)> {
    let at = text.to_ascii_lowercase().find(needle)?;
    Some((text.get(..at)?, text.get(at + needle.len()..)?))
}

/// First word of `text` with quotes / punctuation trimmed, if it looks like a branch name.
fn branch_token(text: &str) -> Option<String> {
    let token = text
        .split_whitespace()
        .next()?
        .trim_matches(|c: char| matches!(c, '\'' | '"' | '`' | ',' | ':' | ';' | '.' | '(' | ')'));
    let plausible = !token.is_empty()
        && token.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'+' | b'@')
        });
    plausible.then(|| token.to_owned())
}

fn short_id(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

fn commit_row(commit: &DagCommit, analysis: &DagAnalysis) -> Value {
    let id = &commit.commit_id;
    json!({
        "commit_id": id,
        "seq": commit.seq,
        "parents": commit.parents,
        "is_merge": commit.is_merge(),
        "agent_id": commit.agent_id,
        "timestamp_ms": commit.timestamp_ms,
        "message": commit.message,
        "written_symbols": commit.written_symbols,
        "refs": analysis.refs_at.get(id).cloned().unwrap_or_default(),
        "branch_hint": analysis.branch_hint.get(id),
        "merge_source_hint": analysis.merge_source.get(id),
    })
}

/// One page of the DAG view (the shared v4 JSON contract).
fn history_page(
    repo_id: &str,
    view: &DagView,
    start: usize,
    limit: usize,
    include_merged: bool,
) -> Value {
    let total = view.commits.len();
    let start = start.min(total);
    let end = start.saturating_add(limit).min(total);
    let has_more = end < total;
    let commits: Vec<Value> = view
        .commits
        .get(start..end)
        .unwrap_or_default()
        .iter()
        .map(|c| commit_row(c, &view.analysis))
        .collect();
    let merged_branches: Vec<Value> = if include_merged {
        view.analysis
            .merged_branches
            .iter()
            .map(MergedBranch::to_json)
            .collect()
    } else {
        Vec::new()
    };
    let refs: Vec<Value> = ordered_refs(&view.refs)
        .into_iter()
        .map(|(name, commit_id)| json!({ "name": name, "commit_id": commit_id }))
        .collect();
    json!({
        "ok": true,
        "repo_id": repo_id,
        "total_commits": total,
        "next_cursor": has_more.then(|| end.to_string()),
        "has_more": has_more,
        "commits": commits,
        "merged_branches": merged_branches,
        "refs": refs,
        "truncated": view.truncated,
    })
}

mod git;

#[cfg(test)]
mod tests;

pub(crate) use git::{validate_git_ref, validate_sha};

#[cfg(test)]
use git::{MAX_GIT_REF_LEN, parse_patch, run_git, unquote};
use git::{git_checkout, git_commit_diff, git_log_page, no_git_body};

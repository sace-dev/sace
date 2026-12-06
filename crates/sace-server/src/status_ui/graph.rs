use super::TARGET_REF;
use super::repo::is_git_sync_agent;
use sace_engine::{ObjectStore, StoreError};
use sace_model::Commit;
use sace_store_sqlite::SqliteStore;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

pub(super) const MAX_RECENT_COMMITS: usize = 100;

#[derive(PartialEq, Eq)]
pub(super) struct GraphKey {
    pub(super) db_path: PathBuf,
    pub(super) target: Option<String>,
    pub(super) tracking: Option<String>,
    /// The resolved `[bridges.git]` tracking ref (#194): part of the key, so editing
    /// `sace.toml` / `local.toml` re-ranks the branches.
    pub(super) tracking_ref: String,
    pub(super) refs: BTreeMap<String, String>,
}

#[derive(Clone, Default)]
pub(super) struct GraphStatus {
    pub(super) symbol_count: u64,
    pub(super) container_count: usize,
    pub(super) last_commit: Option<CommitStatus>,
    pub(super) ahead: Option<usize>,
    pub(super) behind: Option<usize>,
    pub(super) branches: Vec<BranchStatus>,
    pub(super) recent_commits: Vec<RecentCommitStatus>,
    pub(super) merges_count: usize,
    pub(super) recent_agents: Vec<String>,
}

#[derive(Clone, Serialize)]
pub(super) struct CommitStatus {
    commit_id: String,
    timestamp_ms: Option<u64>,
    agent_id: String,
    message: Option<String>,
}

#[derive(Clone, Serialize)]
pub(super) struct RecentCommitStatus {
    pub(super) commit_id: String,
    pub(super) parents: Vec<String>,
    agent_id: String,
    message: Option<String>,
    timestamp_ms: Option<u64>,
    pub(super) changed_symbols: usize,
    pub(super) is_merge: bool,
}

#[derive(Clone, Default, Serialize)]
pub(super) struct BranchStatus {
    pub(super) name: String,
    commit_id: String,
    pub(super) is_default: bool,
    pub(super) is_tracking: bool,
    symbols_added: usize,
    symbols_modified: usize,
    symbols_removed: usize,
    commits_ahead: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_commit_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reason: Option<sace_model::BranchReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) created_by: Option<String>,
}

pub(super) fn graph_status(
    store: &SqliteStore,
    key: &GraphKey,
    branch_stats: &crate::branch_stats::BranchStatsCache,
) -> Result<GraphStatus, StoreError> {
    let mut branches = collect_branches(&key.refs, &key.tracking_ref);
    for branch in &mut branches {
        let stats = branch_stats.get_or_compute(store, &branch.commit_id, key.target.as_deref());
        branch.symbols_added = stats.symbols_added;
        branch.symbols_modified = stats.symbols_modified;
        branch.symbols_removed = stats.symbols_removed;
        branch.commits_ahead = stats.commits_ahead;
        branch.last_commit_ms = stats.last_commit_ms;
        branch.last_agent_id = stats.last_agent_id;
        branch.last_message = stats.last_message;
    }
    let mut recent_commits = collect_recent_commits(store, &key.refs);
    let merges_count = recent_commits
        .iter()
        .filter(|commit| commit.is_merge)
        .count();
    let mut seen_agents = BTreeSet::new();
    let recent_agents: Vec<String> = recent_commits
        .iter()
        .filter(|commit| !commit.agent_id.is_empty() && !is_git_sync_agent(&commit.agent_id))
        .filter(|commit| seen_agents.insert(commit.agent_id.clone()))
        .map(|commit| commit.agent_id.clone())
        .collect();
    // Counted above from the true recent window; the anchor only keeps `main` drawable.
    append_trunk_anchor(store, &key.refs, &mut recent_commits);
    let Some(target) = key.target.as_deref() else {
        return Ok(GraphStatus {
            branches,
            recent_commits,
            merges_count,
            recent_agents,
            ..GraphStatus::default()
        });
    };
    let commit = store.get_commit(target)?;
    let mut graph = GraphStatus {
        symbol_count: store.status_symbol_count(&commit.snapshot_id)?,
        container_count: store.container_count_in_snapshot(&commit.snapshot_id)?,
        last_commit: Some(CommitStatus {
            commit_id: commit.commit_id,
            timestamp_ms: commit.timestamp_ms,
            agent_id: commit.agent_id,
            message: commit.message,
        }),
        branches,
        recent_commits,
        merges_count,
        recent_agents,
        ..GraphStatus::default()
    };
    if let Some(tracking) = key.tracking.as_deref() {
        if target == tracking {
            graph.ahead = Some(0);
            graph.behind = Some(0);
        } else {
            let local = store.ancestors(target)?;
            let upstream = store.ancestors(tracking)?;
            graph.ahead = Some(local.difference(&upstream).count());
            graph.behind = Some(upstream.difference(&local).count());
        }
    }
    Ok(graph)
}

pub(super) fn collect_recent_commits(
    store: &SqliteStore,
    refs: &BTreeMap<String, String>,
) -> Vec<RecentCommitStatus> {
    let mut visited = BTreeSet::<String>::new();
    let mut frontier = BTreeSet::<(u64, u64, String)>::new();
    let mut loaded = BTreeMap::<String, Commit>::new();
    for commit_id in refs.values() {
        if visited.insert(commit_id.clone())
            && let Ok(commit) = store.get_commit(commit_id)
        {
            frontier.insert((
                commit.seq,
                commit.timestamp_ms.unwrap_or(0),
                commit.commit_id.clone(),
            ));
            loaded.insert(commit.commit_id.clone(), commit);
        }
    }
    let mut recent = Vec::with_capacity(MAX_RECENT_COMMITS);
    while recent.len() < MAX_RECENT_COMMITS {
        let Some((_, _, commit_id)) = frontier.pop_last() else {
            break;
        };
        let Some(commit) = loaded.remove(&commit_id) else {
            continue;
        };
        for parent_id in &commit.parents {
            if visited.insert(parent_id.clone())
                && let Ok(parent) = store.get_commit(parent_id)
            {
                frontier.insert((
                    parent.seq,
                    parent.timestamp_ms.unwrap_or(0),
                    parent.commit_id.clone(),
                ));
                loaded.insert(parent.commit_id.clone(), parent);
            }
        }
        recent.push(recent_commit_status(commit));
    }
    recent
}

fn recent_commit_status(commit: Commit) -> RecentCommitStatus {
    RecentCommitStatus {
        is_merge: commit.parents.len() > 1,
        commit_id: commit.commit_id,
        parents: commit.parents,
        agent_id: commit.agent_id,
        message: commit.message,
        timestamp_ms: commit.timestamp_ms,
        changed_symbols: commit.written_symbols.len(),
    }
}

/// Keep `main` drawable as the graph's trunk: when its tip is older than the recent window,
/// append that tip so feature branches forked off `main` can be anchored to it.
pub(super) fn append_trunk_anchor(
    store: &SqliteStore,
    refs: &BTreeMap<String, String>,
    recent: &mut Vec<RecentCommitStatus>,
) {
    if let Some(tip) = refs.get(TARGET_REF)
        && !recent.iter().any(|commit| &commit.commit_id == tip)
        && let Ok(commit) = store.get_commit(tip)
    {
        recent.push(recent_commit_status(commit));
    }
}

pub(super) fn collect_branches(
    refs: &BTreeMap<String, String>,
    tracking_ref: &str,
) -> Vec<BranchStatus> {
    let mut branches: Vec<BranchStatus> = refs
        .iter()
        .map(|(name, commit_id)| BranchStatus {
            is_default: name == TARGET_REF,
            is_tracking: name == tracking_ref,
            name: name.clone(),
            commit_id: commit_id.clone(),
            ..BranchStatus::default()
        })
        .collect();
    branches.sort_by(|left, right| {
        let rank = |branch: &BranchStatus| {
            if branch.is_default {
                0_u8
            } else if branch.is_tracking {
                1_u8
            } else {
                2_u8
            }
        };
        rank(left)
            .cmp(&rank(right))
            .then_with(|| left.name.cmp(&right.name))
    });
    branches
}

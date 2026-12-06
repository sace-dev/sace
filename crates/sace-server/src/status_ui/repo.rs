use super::graph::{BranchStatus, GraphStatus};
use super::runtime::StatusRuntime;
use super::{ClientSeen, TARGET_REF};
use crate::AppState;
use crate::registry::RepoEntry;
use sace_engine::ObjectStore;
use sace_store_sqlite::SqliteStore;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn sync_state(
    ahead: Option<usize>,
    behind: Option<usize>,
    conflicts: Option<usize>,
) -> &'static str {
    match (ahead, behind, conflicts) {
        (_, Some(behind), Some(count)) if behind > 0 && count > 0 => "conflict",
        (Some(0), Some(0), _) => "up_to_date",
        (Some(0), Some(_), _) => "behind",
        (Some(_), Some(0), _) => "ahead",
        (Some(_), Some(_), _) => "diverged",
        _ => "untracked",
    }
}

pub(super) fn repo_status(
    state: &AppState,
    entry: &RepoEntry,
    live_adapters: Option<Vec<Value>>,
    branch_audit: &BTreeMap<String, sace_model::BranchAuditRecord>,
    now_ms: u64,
) -> Value {
    let (db_bytes, db_missing) = match std::fs::metadata(&entry.db_path) {
        Ok(meta) => (Some(meta.len()), false),
        Err(err) => (None, err.kind() == std::io::ErrorKind::NotFound),
    };
    let mut wal_path = entry.db_path.as_os_str().to_owned();
    wal_path.push("-wal");
    let wal_bytes = match std::fs::metadata(wal_path) {
        Ok(meta) => Some(meta.len()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(0),
        Err(_) => None,
    };
    let (db_health, graph, leases, lease_agents, git_sync, policy) =
        match SqliteStore::open_status_reader(&entry.db_path) {
            Ok(store) => {
                let target = resolved_git_target(state, entry, &store);
                let graph = state.status.repo_graph(entry, &store, &target.tracking_ref);
                let leases = store.status_live_leases(now_ms).ok();
                let lease_agents = store
                    .list_active_txs(None)
                    .ok()
                    .map(|rows| {
                        let mut seen = BTreeSet::new();
                        rows.into_iter()
                            .filter(|row| {
                                row.lease_expires_at_ms > now_ms && !row.agent_id.is_empty()
                            })
                            .map(|row| {
                                StatusRuntime::lease_display_agent(&row.agent_id, &row.staged_json)
                            })
                            .filter(|agent| seen.insert(agent.clone()))
                            .collect()
                    })
                    .unwrap_or_default();
                let git_sync = graph.as_ref().map_or_else(
                    |_| json!({"state": "unavailable"}),
                    |graph| git_sync_status(state, entry, &store, graph, &target),
                );
                let health = if graph.is_ok() && leases.is_some() {
                    "healthy"
                } else {
                    "unavailable"
                };
                let policy = repo_policy_summary(&store);
                (health, graph.ok(), leases, lease_agents, git_sync, policy)
            }
            Err(_) if db_missing => (
                "uninitialized",
                None,
                Some(0),
                Vec::new(),
                json!({"state": "untracked"}),
                None,
            ),
            Err(_) => (
                "unavailable",
                None,
                None,
                Vec::new(),
                json!({"state": "unavailable"}),
                None,
            ),
        };
    let recent_agents = graph
        .as_ref()
        .map_or(&[][..], |value| value.recent_agents.as_slice());
    let live_clients = state.status.live_clients(&entry.repo_id, now_ms);
    let active_agents = merge_active_agents(&lease_agents, &live_clients);
    // Keyed by display label AND by bare Bearer identity (commit `agent_id`s are identities).
    let agent_hosts: BTreeMap<&str, String> = active_agents
        .iter()
        .flat_map(|agent| {
            let identity = agent.split_once('/').map_or(agent.as_str(), |(id, _)| id);
            [agent.as_str(), identity]
        })
        .filter_map(|agent| {
            state
                .status
                .client_machine(agent, &entry.repo_id)
                .map(|machine| (agent, machine))
        })
        .collect();
    // @sace-calls enrich_branches
    // @sace-calls non_main_branch_warnings
    let branches = enrich_branches(
        graph
            .as_ref()
            .map_or(&[][..], |value| value.branches.as_slice()),
        branch_audit,
    );
    let branch_warnings = non_main_branch_warnings(&branches);
    json!({
        "repo_id": entry.repo_id,
        "db_health": db_health,
        "db_bytes": db_bytes,
        "wal_bytes": wal_bytes,
        "symbol_count": graph.as_ref().map(|value| value.symbol_count),
        "container_count": graph.as_ref().map(|value| value.container_count),
        "last_commit": graph.as_ref().and_then(|value| value.last_commit.as_ref()),
        "active_leases": leases,
        "adapters": live_adapters.unwrap_or_else(|| adapter_status(state, entry, None)),
        "git_sync": git_sync,
        "policy": policy,
        "branches": branches,
        "branch_warnings": branch_warnings,
        "recent_commits": graph.as_ref().map_or(&[][..], |value| value.recent_commits.as_slice()),
        "merges_count": graph.as_ref().map_or(0, |value| value.merges_count),
        "active_agents": active_agents,
        "recent_agents": recent_agents,
        "lease_agents": lease_agents,
        "agent_hosts": agent_hosts,
    })
}

/// How recently an SGP client must have called a repo to count as an active agent.
pub(super) const LIVE_AGENT_WINDOW_MS: u64 = 5 * 60 * 1000;

/// `git-sync:<sha>` commits are Git imports, never an agent at work.
pub(super) fn is_git_sync_agent(agent: &str) -> bool {
    agent.starts_with("git-sync:")
}

/// Agents working right now: open-lease holders plus SGP clients seen within
/// [`LIVE_AGENT_WINDOW_MS`]. Historical committers and `git-sync:*` imports never count.
pub(super) fn merge_active_agents(lease_agents: &[String], live_clients: &[String]) -> Vec<String> {
    let countable = |agent: &str| !agent.is_empty() && !is_git_sync_agent(agent);
    let mut seen = BTreeSet::new();
    let mut active = Vec::new();
    for agent in lease_agents {
        // An unnamed lease `X` is held by one of `X`'s live SGP sessions (`X/...`), and a named
        // lease `X/n` shared by several sessions by `X/n · <tag>`: each session is listed
        // below as its own agent, so counting the lease too would double-count it.
        let session_prefix = format!("{agent}/");
        let shared_prefix = format!("{agent} · ");
        let held_by_live_session = live_clients.iter().any(|client| {
            client.starts_with(&shared_prefix)
                || (!agent.contains('/') && client.starts_with(&session_prefix))
        });
        if countable(agent) && !held_by_live_session && seen.insert(agent.as_str()) {
            active.push(agent.clone());
        }
    }
    for client in live_clients {
        // A lease labelled `client/sub` already represents this identity.
        let prefix = format!("{client}/");
        let covered = lease_agents.iter().any(|agent| agent.starts_with(&prefix));
        if countable(client) && !covered && seen.insert(client.as_str()) {
            active.push(client.clone());
        }
    }
    active
}

/// One caller machine with the agents (SGP sessions, or plain identities) live on it.
#[derive(Debug, Default, Serialize)]
pub(super) struct MachineStatus {
    /// Declared `X-Sace-Host`, else the peer address, else `unknown`.
    pub(super) machine: String,
    ips: BTreeSet<String>,
    /// Display labels of the agents seen within [`LIVE_AGENT_WINDOW_MS`].
    agents: BTreeSet<String>,
    /// `agents.len()`: distinct live sessions, not one per Bearer token.
    pub(super) agent_count: usize,
    calls: u64,
    last_seen_ms: u64,
}

/// Group `clients` (already viewer-scoped) by machine, most recently active first.
pub(super) fn connected_machines(clients: &[ClientSeen], now_ms: u64) -> Vec<MachineStatus> {
    let mut machines = BTreeMap::<&str, MachineStatus>::new();
    for seen in clients {
        let name = seen.machine().unwrap_or("unknown");
        let machine = machines.entry(name).or_insert_with(|| MachineStatus {
            machine: name.to_owned(),
            ..MachineStatus::default()
        });
        if let Some(ip) = &seen.ip {
            machine.ips.insert(ip.clone());
        }
        if !is_git_sync_agent(&seen.agent_id)
            && now_ms.saturating_sub(seen.last_seen_ms) <= LIVE_AGENT_WINDOW_MS
        {
            machine.agents.insert(seen.label.clone());
        }
        machine.calls = machine.calls.saturating_add(seen.calls);
        machine.last_seen_ms = machine.last_seen_ms.max(seen.last_seen_ms);
    }
    let mut machines: Vec<MachineStatus> = machines
        .into_values()
        .map(|mut machine| {
            machine.agent_count = machine.agents.len();
            machine
        })
        .collect();
    machines.sort_by(|a, b| {
        b.last_seen_ms
            .cmp(&a.last_seen_ms)
            .then_with(|| a.machine.cmp(&b.machine))
    });
    machines
}

pub(super) fn adapter_status(
    state: &AppState,
    entry: &RepoEntry,
    handle: Option<&crate::registry::RepoHandle>,
) -> Vec<Value> {
    let residency = handle.map_or_else(Vec::new, crate::registry::RepoHandle::adapter_residency);
    let adapters = handle.map_or_else(
        || {
            let specs = if entry.adapters.is_empty() {
                &state.registry.config().default_adapters
            } else {
                &entry.adapters
            };
            specs
                .iter()
                .map(|(language, _)| (language.clone(), "idle"))
                .collect()
        },
        crate::registry::RepoHandle::adapter_health,
    );
    adapters
        .into_iter()
        .map(|(language, health)| {
            let resident = residency.iter().find(|adapter| adapter.language == language);
            json!({
                "language": language,
                "health": health,
                "residency": resident.map_or("sleeping", |adapter| adapter.state),
                "live_pids": resident.map_or(0, |adapter| adapter.live_pids),
                "last_used_ms": resident.and_then(|adapter| adapter.last_used_ms),
                "idle_ttl_secs": resident.map_or(state.registry.config().adapter_idle_secs, |adapter| adapter.idle_ttl_secs),
                "rss_bytes": resident.map_or(0, |adapter| adapter.rss_bytes),
            })
        })
        .collect()
}

/// The repo's resolved `[bridges.git]` target (#193, #194): what the UI draws as the Git row.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedGitTarget {
    remote: String,
    branch: String,
    tracking_ref: String,
    /// Why `sace.toml` / `local.toml` could not be resolved; the built-in target is shown then.
    config_error: Option<String>,
}

/// `[bridges.git]` through the one strict resolver shared with `export_pr`, `git pull` and the
/// background sync ([`crate::repo_layout::git_bridge_strict`]). Status never fails on a bad
/// config: it reports the built-in `origin` / `main` / `origin-main` plus `config_error`.
fn resolved_git_target(
    state: &AppState,
    entry: &RepoEntry,
    store: &SqliteStore,
) -> ResolvedGitTarget {
    let resolved = crate::repo_layout::git_bridge_strict(
        store,
        &state.registry.config().data_dir,
        &entry.repo_id,
    );
    let (bridge, config_error) = match resolved {
        Ok(bridge) => (bridge, None),
        Err(error) => (sace_sgp::repo_config::GitBridge::default(), Some(error)),
    };
    let target = entry.repo_root.as_deref().map_or_else(
        || bridge.export_target(),
        |root| bridge.export_target_for_repo(root),
    );
    ResolvedGitTarget {
        remote: target.remote,
        branch: target.branch,
        tracking_ref: target.tracking_ref,
        config_error,
    }
}

#[derive(Serialize)]
struct GitSyncStatus<'a> {
    state: &'static str,
    /// The resolved `[bridges.git]` remote / branch / SACE tracking ref (#194).
    remote: &'a str,
    branch: &'a str,
    tracking_ref: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    config_error: Option<&'a str>,
    last_synced_git_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_synced_at_ms: Option<u64>,
    auto_sync_interval_seconds: Option<u64>,
    auto_sync_last_attempt_ms: Option<u64>,
    auto_sync_outcome: Option<&'a str>,
    ahead: Option<usize>,
    behind: Option<usize>,
    conflicts: Option<usize>,
}

fn git_sync_status(
    state: &AppState,
    entry: &RepoEntry,
    store: &SqliteStore,
    graph: &GraphStatus,
    target: &ResolvedGitTarget,
) -> Value {
    let git_sha = store
        .get_git_ref_cursor(&target.tracking_ref)
        .ok()
        .flatten()
        .map(|(sha, _)| sha);
    let auto_sync = crate::auto_sync::status(entry);
    let background_conflicts = auto_sync
        .as_ref()
        .map(|status| &status["last"])
        .filter(|last| last["git_sha"].as_str() == git_sha.as_deref())
        .and_then(|last| last["conflicts"].as_array())
        .map(Vec::len);
    let conflicts = store
        .status_ref_head(&target.tracking_ref)
        .ok()
        .flatten()
        .and_then(|tracking| state.status.conflict_count(&entry.repo_id, &tracking))
        .or(background_conflicts)
        .filter(|_| graph.behind.is_some_and(|behind| behind > 0));
    let auto_sync_last_attempt_ms = auto_sync
        .as_ref()
        .and_then(|status| status["last"]["last_attempt_ms"].as_u64());
    let last_synced_at_ms = state
        .status
        .last_pull_ms(&entry.repo_id)
        .or(auto_sync_last_attempt_ms);
    json!(GitSyncStatus {
        state: sync_state(graph.ahead, graph.behind, conflicts),
        remote: &target.remote,
        branch: &target.branch,
        tracking_ref: &target.tracking_ref,
        config_error: target.config_error.as_deref(),
        last_synced_git_sha: git_sha,
        last_synced_at_ms,
        auto_sync_interval_seconds: auto_sync
            .as_ref()
            .and_then(|status| status["interval_secs"].as_u64()),
        auto_sync_last_attempt_ms,
        auto_sync_outcome: auto_sync
            .as_ref()
            .and_then(|status| status["last"]["outcome"].as_str()),
        ahead: graph.ahead,
        behind: graph.behind,
        conflicts,
    })
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum RepoPolicyRule {
    ForbidImport(sace_model::policy::ForbidImportRule),
    ForbidPattern(sace_model::policy::ForbidPatternRule),
}

#[derive(Serialize)]
struct RepoPolicySummary {
    has_policy: bool,
    protected_paths: Vec<String>,
    deny_delete_symbol_kinds: Vec<String>,
    deny_test_weakening: bool,
    #[serde(skip_serializing_if = "sace_model::BranchPolicy::is_default")]
    branches: sace_model::BranchPolicy,
    rules: Vec<RepoPolicyRule>,
}

fn repo_policy_summary(store: &SqliteStore) -> Option<RepoPolicySummary> {
    let policy = sace_sgp::repo_config::snapshot::load_at_ref(store, TARGET_REF)
        .ok()??
        .policy;
    Some(RepoPolicySummary {
        has_policy: policy != sace_model::RepoPolicy::default(),
        protected_paths: policy.protected_paths,
        deny_delete_symbol_kinds: policy.deny_delete_symbol_kinds,
        deny_test_weakening: policy.deny_test_weakening,
        branches: policy.branches,
        rules: policy
            .forbid_imports
            .into_iter()
            .map(RepoPolicyRule::ForbidImport)
            .chain(
                policy
                    .forbid_patterns
                    .into_iter()
                    .map(RepoPolicyRule::ForbidPattern),
            )
            .collect(),
    })
}

fn enrich_branches(
    branches: &[BranchStatus],
    audit: &BTreeMap<String, sace_model::BranchAuditRecord>,
) -> Vec<BranchStatus> {
    branches
        .iter()
        .cloned()
        .map(|mut branch| {
            if let Some(record) = audit.get(&branch.name) {
                branch.reason = record.reason;
                branch.created_by = Some(record.created_by.clone());
            }
            branch
        })
        .collect()
}

fn non_main_branch_warnings(branches: &[BranchStatus]) -> Vec<Value> {
    branches
        .iter()
        .filter(|branch| !branch.is_default && !branch.is_tracking)
        .map(|branch| {
            let reason_note = branch.reason.map_or_else(
                || "no recorded BranchReason".to_owned(),
                |reason| format!("reason `{reason}`"),
            );
            let mut warning = json!({
                "branch": branch.name,
                "warning": format!(
                    "non-main branch `{}` ({reason_note}): SACE is main-first; land work via `sgp pr` / `slice_pr` and delete temporary branches when finished",
                    branch.name
                ),
            });
            if let Some(obj) = warning.as_object_mut() {
                if let Some(reason) = branch.reason {
                    obj.insert("reason".to_owned(), json!(reason));
                }
                if let Some(created_by) = &branch.created_by {
                    obj.insert("created_by".to_owned(), json!(created_by));
                }
            }
            warning
        })
        .collect()
}

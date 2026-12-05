use super::TARGET_REF;
use super::graph::{GraphKey, GraphStatus, graph_status};
use super::repo::{LIVE_AGENT_WINDOW_MS, is_git_sync_agent};
use super::telemetry_status::{TelemetryStatus, summarize_telemetry};
use crate::registry::RepoEntry;
use crate::telemetry;
use crate::telemetry::MetricEvent;
use sace_engine::{ObjectStore, StoreError};
use sace_store_sqlite::SqliteStore;
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Instant, SystemTime};

/// Distinct `(agent, repo)` callers remembered for `recent_clients` (oldest evicted first).
pub(super) const MAX_RECENT_CLIENTS: usize = 256;

/// The machine one agent last called a repo from (`X-Sace-Host` and / or the TCP peer).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ClientSeen {
    /// Bearer-token identity (unchanged meaning: several MCP sessions of one token share it).
    pub(super) agent_id: String,
    pub(super) repo_id: String,
    /// Display label of this running agent: `agent_id` for plain REST calls; for a verified MCP
    /// session `agent_id/<begin_tx label>` (as its lease is labelled), else
    /// `agent_id/<client name> · <tag6>` or `agent_id/<tag6>`.
    pub(super) label: String,
    /// Non-secret 12-hex session tag (MCP sessions only; never the signed `Mcp-Session-Id`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) session_id: Option<String>,
    /// Sanitized MCP `clientInfo.name` of the session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) client_name: Option<String>,
    /// Validated `begin_tx` `agent_id` label the session named itself with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) tx_label: Option<String>,
    /// Sanitized `X-Sace-Host` the client declared (display only).
    pub(super) host: Option<String>,
    /// Peer address (`localhost` for loopback).
    pub(super) ip: Option<String>,
    pub(super) last_seen_ms: u64,
    pub(super) calls: u64,
}

impl ClientSeen {
    /// Best display name of the originating machine.
    pub(super) fn machine(&self) -> Option<&str> {
        self.host.as_deref().or(self.ip.as_deref())
    }

    /// First six hex characters of the session tag (empty for plain calls).
    fn short_tag(&self) -> &str {
        self.session_id
            .as_deref()
            .map_or("", |tag| tag.get(..6).unwrap_or(tag))
    }

    /// Recompute `label` (equal to `lease_display_agent` output for a named tx).
    fn relabel(&mut self) {
        if self.session_id.is_none() {
            self.label.clone_from(&self.agent_id);
            return;
        }
        let short = self.short_tag();
        self.label = match (self.tx_label.as_deref(), self.client_name.as_deref()) {
            (Some(label), _) => format!("{}/{label}", self.agent_id),
            (None, Some(client)) => format!("{}/{client} · {short}", self.agent_id),
            (None, None) => format!("{}/{short}", self.agent_id),
        };
    }
}

/// `(identity, repo_id, session tag)`; the tag is empty for plain (non-session) calls.
type ClientKey = (String, String, String);

/// The entry for `key`, created (evicting the stalest beyond [`MAX_RECENT_CLIENTS`]) when new.
fn client_entry(
    clients: &mut BTreeMap<ClientKey, ClientSeen>,
    key: ClientKey,
    now_ms: u64,
) -> &mut ClientSeen {
    if !clients.contains_key(&key) && clients.len() >= MAX_RECENT_CLIENTS {
        let oldest = clients
            .iter()
            .min_by_key(|(_, seen)| seen.last_seen_ms)
            .map(|(key, _)| key.clone());
        if let Some(oldest) = oldest {
            clients.remove(&oldest);
        }
    }
    clients
        .entry(key)
        .or_insert_with_key(|(identity, repo_id, _)| ClientSeen {
            agent_id: identity.clone(),
            repo_id: repo_id.clone(),
            label: identity.clone(),
            session_id: None,
            client_name: None,
            tx_label: None,
            host: None,
            ip: None,
            last_seen_ms: now_ms,
            calls: 0,
        })
}

/// Suffix ` · <tag6>` onto session labels that several sessions of one repo share (subagents
/// naming their `begin_tx` alike stay distinct agents).
fn disambiguate_labels(clients: &mut [ClientSeen]) {
    let mut counts = BTreeMap::<(String, String), usize>::new();
    for seen in clients.iter() {
        let count = counts
            .entry((seen.repo_id.clone(), seen.label.clone()))
            .or_default();
        *count = count.saturating_add(1);
    }
    for seen in clients.iter_mut() {
        let shared = counts
            .get(&(seen.repo_id.clone(), seen.label.clone()))
            .is_some_and(|count| *count > 1);
        if shared && seen.session_id.is_some() {
            seen.label = format!("{} · {}", seen.label, seen.short_tag());
        }
    }
}

/// Shared across router clones. Keep only the latest graph summary for each registered repo.
pub(crate) struct StatusRuntime {
    pub(super) started: Instant,
    graphs: Mutex<BTreeMap<String, (GraphKey, GraphStatus)>>,
    conflicts: Mutex<BTreeMap<String, (String, usize)>>,
    branch_stats: crate::branch_stats::BranchStatsCache,
    last_pulls: Mutex<BTreeMap<String, u64>>,
    telemetry: Mutex<Option<TelemetryCache>>,
    clients: Mutex<BTreeMap<ClientKey, ClientSeen>>,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some(FileStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

struct TelemetryCache {
    path: PathBuf,
    primary: Option<FileStamp>,
    rotated: Option<FileStamp>,
    events: Vec<MetricEvent>,
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

impl StatusRuntime {
    pub(crate) fn valid_sub_agent(agent_id: &str, sub_agent: &str) -> bool {
        (1..=48).contains(&sub_agent.len())
            && sub_agent != agent_id
            && sub_agent
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    }

    pub(super) fn lease_display_agent(agent_id: &str, staged_json: &[u8]) -> String {
        if let Ok(metadata) = serde_json::from_slice::<Value>(staged_json)
            && metadata["kind"] == "mcp"
            && let Some(sub_agent) = metadata["display_sub_agent"].as_str()
            && Self::valid_sub_agent(agent_id, sub_agent)
        {
            return format!("{agent_id}/{sub_agent}");
        }
        agent_id.to_owned()
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "server uptime telemetry is non-replayed live observability"
    )]
    pub(crate) fn new() -> Self {
        Self {
            started: Instant::now(),
            graphs: Mutex::default(),
            conflicts: Mutex::default(),
            branch_stats: crate::branch_stats::BranchStatsCache::new(),
            last_pulls: Mutex::default(),
            telemetry: Mutex::default(),
            clients: Mutex::default(),
        }
    }

    /// Remember that `agent_id` called `repo_id` from `host` / `ip` (bounded; display only).
    pub(crate) fn record_client(
        &self,
        agent_id: &str,
        repo_id: &str,
        host: Option<String>,
        ip: Option<String>,
        now_ms: u64,
    ) {
        let mut clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        let key = (agent_id.to_owned(), repo_id.to_owned(), String::new());
        let seen = client_entry(&mut clients, key, now_ms);
        if host.is_some() {
            seen.host = host;
        }
        if ip.is_some() {
            seen.ip = ip;
        }
        seen.last_seen_ms = seen.last_seen_ms.max(now_ms);
        seen.calls = seen.calls.saturating_add(1);
    }

    /// Remember one VERIFIED MCP session as its own live agent, so several subagents sharing
    /// one Bearer token count separately. Its machine is copied from the identity's plain entry,
    /// which the request middleware refreshed for this very request.
    pub(crate) fn record_session_client(&self, seen: &crate::sgp_http::SgpSessionSeen<'_>) {
        let mut clients = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        let base = (
            seen.agent_id.to_owned(),
            seen.repo_id.to_owned(),
            String::new(),
        );
        let machine = clients
            .get(&base)
            .map(|plain| (plain.host.clone(), plain.ip.clone()));
        let key = (
            seen.agent_id.to_owned(),
            seen.repo_id.to_owned(),
            seen.session_tag.to_owned(),
        );
        let entry = client_entry(&mut clients, key, seen.now_ms);
        entry.session_id = Some(seen.session_tag.to_owned());
        if let Some((host, ip)) = machine {
            if host.is_some() {
                entry.host = host;
            }
            if ip.is_some() {
                entry.ip = ip;
            }
        }
        if let Some(name) = seen.client_name {
            entry.client_name = Some(name.to_owned());
        }
        match seen.tx_label {
            Some(label) => entry.tx_label = Some(label.to_owned()),
            None => entry.calls = entry.calls.saturating_add(1),
        }
        entry.last_seen_ms = entry.last_seen_ms.max(seen.now_ms);
        entry.relabel();
    }

    /// The machine `agent_id` (a Bearer identity or a session display label) last called
    /// `repo_id` from, if known.
    pub(crate) fn client_machine(&self, agent_id: &str, repo_id: &str) -> Option<String> {
        self.clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|seen| {
                seen.repo_id == repo_id && (seen.agent_id == agent_id || seen.label == agent_id)
            })
            .filter_map(|seen| seen.machine().map(|machine| (seen.last_seen_ms, machine)))
            .max_by_key(|(last_seen_ms, _)| *last_seen_ms)
            .map(|(_, machine)| machine.to_owned())
    }

    /// Clients that called `repo_id` within [`LIVE_AGENT_WINDOW_MS`] of `now_ms`, most recent
    /// first (`git-sync:*` excluded).
    ///
    /// Every live MCP session is its own agent; an identity's plain (non-session) entry only
    /// counts while none of its sessions is live (its MCP traffic is already those sessions).
    pub(super) fn live_clients(&self, repo_id: &str, now_ms: u64) -> Vec<String> {
        let mut live: Vec<ClientSeen> = self
            .clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|seen| {
                seen.repo_id == repo_id
                    && !seen.agent_id.is_empty()
                    && !is_git_sync_agent(&seen.agent_id)
                    && now_ms.saturating_sub(seen.last_seen_ms) <= LIVE_AGENT_WINDOW_MS
            })
            .cloned()
            .collect();
        let with_sessions: BTreeSet<String> = live
            .iter()
            .filter(|seen| seen.session_id.is_some())
            .map(|seen| seen.agent_id.clone())
            .collect();
        live.retain(|seen| seen.session_id.is_some() || !with_sessions.contains(&seen.agent_id));
        disambiguate_labels(&mut live);
        live.sort_by(|a, b| {
            b.last_seen_ms
                .cmp(&a.last_seen_ms)
                .then_with(|| a.label.cmp(&b.label))
        });
        live.into_iter().map(|seen| seen.label).collect()
    }

    /// Remembered callers of repos `allowed` lets the viewer see, most recent first.
    pub(super) fn recent_clients<F>(&self, allowed: F) -> Vec<ClientSeen>
    where
        F: Fn(&str) -> bool,
    {
        let guard = self.clients.lock().unwrap_or_else(PoisonError::into_inner);
        // Latest activity of each `(identity, repo)`'s MCP sessions.
        let mut session_seen = BTreeMap::<(&str, &str), u64>::new();
        for seen in guard.values().filter(|seen| seen.session_id.is_some()) {
            let last = session_seen
                .entry((seen.agent_id.as_str(), seen.repo_id.as_str()))
                .or_default();
            *last = (*last).max(seen.last_seen_ms);
        }
        // A plain entry whose traffic its sessions already explain is folded into them.
        let explained = |seen: &ClientSeen| {
            seen.session_id.is_none()
                && session_seen
                    .get(&(seen.agent_id.as_str(), seen.repo_id.as_str()))
                    .is_some_and(|last| {
                        last.saturating_add(LIVE_AGENT_WINDOW_MS) >= seen.last_seen_ms
                    })
        };
        let mut clients: Vec<ClientSeen> = guard
            .values()
            .filter(|seen| allowed(&seen.repo_id) && !explained(seen))
            .cloned()
            .collect();
        drop(guard);
        disambiguate_labels(&mut clients);
        clients.sort_by(|a, b| {
            b.last_seen_ms
                .cmp(&a.last_seen_ms)
                .then_with(|| a.agent_id.cmp(&b.agent_id))
        });
        clients
    }

    pub(crate) fn record_git_conflicts(&self, repo: &str, tracking: &str, count: usize) {
        let mut conflicts = self
            .conflicts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if count == 0 {
            conflicts.remove(repo);
        } else {
            conflicts.insert(repo.to_owned(), (tracking.to_owned(), count));
        }
    }

    pub(crate) fn record_git_pull(&self, repo: &str, now_ms: u64) {
        let mut pulls = self
            .last_pulls
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let last_pull = pulls.entry(repo.to_owned()).or_insert(now_ms);
        *last_pull = (*last_pull).max(now_ms);
    }

    pub(super) fn last_pull_ms(&self, repo: &str) -> Option<u64> {
        self.last_pulls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(repo)
            .copied()
    }

    pub(super) fn conflict_count(&self, repo: &str, tracking: &str) -> Option<usize> {
        self.conflicts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(repo)
            .filter(|(head, _)| head == tracking)
            .map(|(_, count)| *count)
    }

    pub(super) fn retain_registered(&self, entries: &[RepoEntry]) {
        let registered = |repo: &String| {
            entries
                .binary_search_by(|entry| entry.repo_id.cmp(repo))
                .is_ok()
        };
        self.graphs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|repo, _| registered(repo));
        self.conflicts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|repo, _| registered(repo));
        self.last_pulls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|repo, _| registered(repo));
        self.clients
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(_, repo, _), _| registered(repo));
    }

    pub(super) fn repo_graph(
        &self,
        entry: &RepoEntry,
        store: &SqliteStore,
        tracking_ref: &str,
    ) -> Result<GraphStatus, StoreError> {
        let key = GraphKey {
            db_path: entry.db_path.clone(),
            target: store.status_ref_head(TARGET_REF)?,
            tracking: store.status_ref_head(tracking_ref)?,
            tracking_ref: tracking_ref.to_owned(),
            refs: store.list_refs(),
        };
        let cached = self
            .graphs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&entry.repo_id)
            .filter(|(previous, _)| previous == &key)
            .map(|(_, graph)| graph.clone());
        if let Some(graph) = cached {
            return Ok(graph);
        }
        let graph = graph_status(store, &key, &self.branch_stats)?;
        self.graphs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(entry.repo_id.clone(), (key, graph.clone()));
        Ok(graph)
    }

    pub(super) fn telemetry_status<F>(
        &self,
        data_dir: &Path,
        now_ms: u64,
        window: Option<&str>,
        allowed: F,
    ) -> TelemetryStatus
    where
        F: Fn(&str) -> bool,
    {
        let path = telemetry::log_path(data_dir);
        let mut rotated = path.as_os_str().to_os_string();
        rotated.push(".1");
        let primary_stamp = file_stamp(&path);
        let rotated_stamp = file_stamp(Path::new(&rotated));

        let mut cache_guard = self
            .telemetry
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let needs_reload = cache_guard.as_ref().is_none_or(|cache| {
            cache.path != path || cache.primary != primary_stamp || cache.rotated != rotated_stamp
        });
        if needs_reload {
            let events = telemetry::read_events(&path).unwrap_or_default();
            *cache_guard = Some(TelemetryCache {
                path,
                primary: primary_stamp,
                rotated: rotated_stamp,
                events,
            });
        }
        let events = cache_guard
            .as_ref()
            .map_or(&[][..], |cache| cache.events.as_slice());
        summarize_telemetry(events, now_ms, window, &allowed)
    }
}

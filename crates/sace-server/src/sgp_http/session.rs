//! Session, transaction-ownership, and idempotency tables for `POST /v1/sgp`.

use super::SgpBackend;
use crate::auth::AgentClaims;
use axum::http::StatusCode;
use sace_model::sha256_hex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const MAX_SESSIONS: usize = 4_096;
const MAX_IDEMPOTENCY_ENTRIES: usize = 4_096;
const MAX_TX_OWNERS: usize = 8_192;

#[derive(Debug)]
pub(super) struct SgpSession {
    pub(super) repo_id: String,
    agent_id: String,
    pub(super) branches: BTreeMap<String, bool>,
    sgp_state: Arc<Mutex<sace_sgp::sgp_session::SgpSessionState>>,
}

#[derive(Debug, Clone)]
pub(super) struct TxOwner {
    pub(super) agent_id: String,
    pub(super) session_id: String,
    pub(super) ref_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct IdempotencyScope {
    pub(super) repo_id: String,
    pub(super) agent_id: String,
    pub(super) session_id: String,
    pub(super) key: String,
}

#[derive(Debug, Clone)]
enum IdempotencyEntry {
    InFlight {
        fingerprint: String,
    },
    Finished {
        fingerprint: String,
        status: u16,
        body: Value,
    },
}

#[derive(Debug, Default)]
pub(super) struct Tables {
    pub(super) sessions: BTreeMap<String, SgpSession>,
    session_order: VecDeque<String>,
    tx_owners: BTreeMap<(String, u64), TxOwner>,
    idempotency: BTreeMap<IdempotencyScope, IdempotencyEntry>,
    idempotency_order: VecDeque<IdempotencyScope>,
}

/// Shared session, transaction-ownership and idempotency table for `POST /v1/sgp`.
#[derive(Debug, Default)]
pub struct SgpSessionTable {
    tables: Mutex<Tables>,
}

impl SgpSessionTable {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Tables> {
        self.tables.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn session_state(
        &self,
        scoped_session_id: &str,
        repo_id: &str,
        agent_id: &str,
    ) -> Arc<Mutex<sace_sgp::sgp_session::SgpSessionState>> {
        let mut t = self.lock();
        if let Some(existing) = t.sessions.get(scoped_session_id)
            && existing.repo_id == repo_id
            && existing.agent_id == agent_id
        {
            return Arc::clone(&existing.sgp_state);
        }
        while t.sessions.len() >= MAX_SESSIONS {
            let Some(oldest) = t.session_order.pop_front() else {
                break;
            };
            t.sessions.remove(&oldest);
        }
        let state = Arc::new(Mutex::new(sace_sgp::sgp_session::SgpSessionState::default()));
        t.sessions.insert(
            scoped_session_id.to_owned(),
            SgpSession {
                repo_id: repo_id.to_owned(),
                agent_id: agent_id.to_owned(),
                branches: BTreeMap::new(),
                sgp_state: Arc::clone(&state),
            },
        );
        t.session_order.push_back(scoped_session_id.to_owned());
        state
    }

    pub(super) fn record_tx(
        &self,
        repo_id: &str,
        tx_id: u64,
        agent_id: &str,
        session_id: &str,
        ref_name: Option<&str>,
    ) {
        let mut t = self.lock();
        if t.tx_owners.len() >= MAX_TX_OWNERS
            && let Some(first) = t.tx_owners.keys().next().cloned()
        {
            t.tx_owners.remove(&first);
        }
        t.tx_owners.insert(
            (repo_id.to_owned(), tx_id),
            TxOwner {
                agent_id: agent_id.to_owned(),
                session_id: session_id.to_owned(),
                ref_name: ref_name.map(ToOwned::to_owned),
            },
        );
    }

    pub(super) fn release_tx(&self, repo_id: &str, tx_id: u64) {
        self.lock().tx_owners.remove(&(repo_id.to_owned(), tx_id));
    }

    pub(super) fn tx_owner(&self, repo_id: &str, tx_id: u64) -> Option<TxOwner> {
        self.lock()
            .tx_owners
            .get(&(repo_id.to_owned(), tx_id))
            .cloned()
    }

    pub(super) fn claim_idempotent(
        &self,
        scope: &IdempotencyScope,
        fingerprint: &str,
    ) -> RamIdempotencyClaim {
        let mut t = self.lock();
        if let Some(entry) = t.idempotency.get(scope) {
            return match entry {
                IdempotencyEntry::InFlight { fingerprint: fp } if fp == fingerprint => {
                    RamIdempotencyClaim::InFlight
                }
                IdempotencyEntry::Finished {
                    fingerprint: fp,
                    status,
                    body,
                } if fp == fingerprint => RamIdempotencyClaim::Replay(*status, body.clone()),
                _ => RamIdempotencyClaim::Conflict,
            };
        }
        while t.idempotency.len() >= MAX_IDEMPOTENCY_ENTRIES {
            let Some(oldest) = t.idempotency_order.pop_front() else {
                break;
            };
            t.idempotency.remove(&oldest);
        }
        t.idempotency.insert(
            scope.clone(),
            IdempotencyEntry::InFlight {
                fingerprint: fingerprint.to_owned(),
            },
        );
        t.idempotency_order.push_back(scope.clone());
        RamIdempotencyClaim::Fresh
    }

    pub(super) fn finish_idempotent(
        &self,
        scope: &IdempotencyScope,
        fingerprint: &str,
        status: StatusCode,
        body: &Value,
    ) {
        let mut t = self.lock();
        t.idempotency.insert(
            scope.clone(),
            IdempotencyEntry::Finished {
                fingerprint: fingerprint.to_owned(),
                status: status.as_u16(),
                body: body.clone(),
            },
        );
    }

    pub(super) fn abandon_idempotent(&self, scope: &IdempotencyScope) {
        self.lock().idempotency.remove(scope);
    }
}

pub(super) enum RamIdempotencyClaim {
    Fresh,
    Replay(u16, Value),
    InFlight,
    Conflict,
}

pub(super) struct ClaimGuard {
    backend: Arc<dyn SgpBackend>,
    table: Arc<SgpSessionTable>,
    scope: IdempotencyScope,
    fingerprint: String,
    settled: bool,
}

impl ClaimGuard {
    pub(super) fn new(
        backend: Arc<dyn SgpBackend>,
        table: Arc<SgpSessionTable>,
        scope: IdempotencyScope,
        fingerprint: String,
    ) -> Self {
        Self {
            backend,
            table,
            scope,
            fingerprint,
            settled: false,
        }
    }

    pub(super) fn finish(mut self, status: StatusCode, body: &Value) {
        self.settled = true;
        if let Some(log) = self.backend.idempotency_log() {
            let stored = json!({ "status": status.as_u16(), "body": body });
            let durable_key = self.scope.durable_key();
            log.finish(
                &self.scope.agent_id,
                &durable_key,
                &self.fingerprint,
                &stored,
            );
        } else {
            self.table
                .finish_idempotent(&self.scope, &self.fingerprint, status, body);
        }
    }

    pub(super) fn abandon(mut self) {
        self.settled = true;
        release_claim(&self.backend, &self.table, &self.scope, &self.fingerprint);
    }
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        self.settled = true;
        let backend = Arc::clone(&self.backend);
        let table = Arc::clone(&self.table);
        let scope = self.scope.clone();
        let fingerprint = self.fingerprint.clone();
        // Off-worker drop (#296): never run synchronous SQLite `log.abandon` (which may
        // sleep on `SQLITE_BUSY`) inline on a Tokio async worker thread.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            drop(handle.spawn_blocking(move || {
                release_claim(&backend, &table, &scope, &fingerprint);
            }));
        } else {
            release_claim(&backend, &table, &scope, &fingerprint);
        }
    }
}

impl IdempotencyScope {
    /// Durable `SQLite` idempotency key namespaced by protocol (`sgp`) and session so SGP
    /// retries never collide with REST idempotency keys or sibling sessions sharing the
    /// same Bearer token (Model 20 `invNoCrossSessionAliasing`).
    pub(super) fn durable_key(&self) -> String {
        format!("sgp\u{1f}{}\u{1f}{}", self.session_id, self.key)
    }
}

/// Canonical idempotency fingerprint binding both the request payload and the caller's
/// authorization claims (`role`, `allow_paths`, `deny_paths`, `allow_protected`) so a
/// lower-privilege token for the same `agent_id` cannot replay a higher-privilege reply
/// before step-level RBAC or path policy checks run (#215).
pub(super) fn idempotency_fingerprint(claims: &AgentClaims, body: &[u8]) -> String {
    let body_hash = sha256_hex(body);
    let canonical = json!({
        "v": 1,
        "role": claims.role,
        "allow_paths": &claims.allow_paths,
        "deny_paths": &claims.deny_paths,
        "allow_protected": claims.allow_protected,
        "body_sha256": body_hash,
    });
    sha256_hex(canonical.to_string().as_bytes())
}

fn release_claim(
    backend: &Arc<dyn SgpBackend>,
    table: &Arc<SgpSessionTable>,
    scope: &IdempotencyScope,
    fingerprint: &str,
) {
    if let Some(log) = backend.idempotency_log() {
        let durable_key = scope.durable_key();
        log.abandon(&scope.agent_id, &durable_key, fingerprint);
    } else {
        table.abandon_idempotent(scope);
    }
}

//! Cross-session transaction inspection, export, ownership handoff (`adopt`), and cleanup (#318).

use super::{INTERNAL_SESSION, LeaseLink, TxBusy, pooled_reads};
use crate::registry::RepoHandle;
use crate::sgp_http::SgpSessionTable;
use crate::tx_store::DurableTxMeta;
use sace_engine::{ObjectStore, TxHandle};
use sace_store_sqlite::durable_tx::{
    ActiveTxRow, AdoptActiveTxOutcome, AdoptSgpTxOutcome, SgpTxRow, SgpTxState,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// One staged symbol summary returned by `GET /v1/repos/{repo}/tx/{tx_id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedSymbolInfo {
    pub symbol_id: String,
    pub name: String,
    pub kind: String,
    pub container_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub status: String,
}

/// One staged container summary returned by `GET /v1/repos/{repo}/tx/{tx_id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedContainerInfo {
    pub container_id: String,
    pub path: String,
    pub status: String,
}

/// Summary row returned by `GET /v1/repos/{repo}/tx` (`sgp tx list`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxSummary {
    pub tx_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine_tx_id: Option<u64>,
    pub agent_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ref_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    pub base_snapshot_id: String,
    pub state: String,
    pub tx_version: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_ms: Option<u64>,
    pub lease_expires_at_ms: u64,
    pub lease_remaining_ms: u64,
    pub lease_expired: bool,
    pub idle_ms: u64,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub staged_symbols_count: usize,
    pub staged_containers_count: usize,
}

/// Detailed view of one open transaction (`GET /v1/repos/{repo}/tx/{tx_id}`).
/// Flattens [`DurableTxMeta`] so existing callers reading `tx.tx_id` / `tx.agent_id` /
/// `tx.lease_expires_at_ms` keep working unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxInspect {
    #[serde(flatten)]
    pub meta: DurableTxMeta,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine_tx_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ref_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_commit: Option<String>,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_ms: Option<u64>,
    pub lease_remaining_ms: u64,
    pub idle_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at_ms: Option<u64>,
    pub staged_symbols: Vec<StagedSymbolInfo>,
    pub staged_containers: Vec<StagedContainerInfo>,
}

/// Previous owner recorded in an adoption response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TxPreviousOwner {
    pub agent_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Successful response payload for `POST /v1/repos/{repo}/tx/{tx_id}/adopt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdoptedTxResult {
    pub previous_owner: TxPreviousOwner,
    pub tx: TxInspect,
}

/// Failure modes of cross-session transaction inspection, export, handoff, and abort.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxHandoffError {
    NotFound(String),
    LeaseExpired(String),
    Busy(String),
    ActiveLease {
        message: String,
        agent_id: String,
        lease_expires_at_ms: u64,
        remaining_ms: u64,
        idle_ms: u64,
    },
    Forbidden(String),
    Conflict(String),
    Internal(String),
}

enum ResolvedTx {
    Sgp { row: SgpTxRow, lease: ActiveTxRow },
    Durable { lease: ActiveTxRow },
}

fn meta_from_active(row: &ActiveTxRow) -> DurableTxMeta {
    DurableTxMeta {
        tx_id: row.tx_id.clone(),
        agent_id: row.agent_id.clone(),
        base_snapshot_id: row.base_snapshot_id.clone(),
        tx_version: row.tx_version,
        lease_expires_at_ms: row.lease_expires_at_ms,
    }
}

fn resolve_tx(handle: &RepoHandle, raw_tx_id: &str) -> Result<ResolvedTx, TxHandoffError> {
    let store = handle.tx_store().store();
    let now = handle.tx_store().now_ms();
    if let Ok(engine_tx_id) = raw_tx_id.parse::<u64>() {
        let Some(row) = store
            .get_sgp_tx(engine_tx_id)
            .map_err(|e| TxHandoffError::Internal(e.to_string()))?
        else {
            return Err(TxHandoffError::NotFound(format!(
                "transaction not found: {raw_tx_id}"
            )));
        };
        match row.state {
            SgpTxState::Open | SgpTxState::Committing => {}
            SgpTxState::Expired => {
                return Err(TxHandoffError::LeaseExpired(format!(
                    "transaction {raw_tx_id} lease expired"
                )));
            }
            SgpTxState::Committed | SgpTxState::Aborted => {
                return Err(TxHandoffError::NotFound(format!(
                    "transaction not found: {raw_tx_id}"
                )));
            }
        }
        let Some(lease) = store
            .get_active_tx(&row.durable_tx_id)
            .map_err(|e| TxHandoffError::Internal(e.to_string()))?
        else {
            return Err(TxHandoffError::LeaseExpired(format!(
                "transaction {raw_tx_id} lease expired"
            )));
        };
        if lease.lease_expires_at_ms <= now {
            return Err(TxHandoffError::LeaseExpired(format!(
                "transaction {raw_tx_id} lease expired at {} ms",
                lease.lease_expires_at_ms
            )));
        }
        return Ok(ResolvedTx::Sgp { row, lease });
    }

    let lease = store
        .get_active_tx(raw_tx_id)
        .map_err(|e| TxHandoffError::Internal(e.to_string()))?;
    let Some(lease) = lease else {
        if let Some(row) = store
            .get_sgp_tx_by_durable_id(raw_tx_id)
            .map_err(|e| TxHandoffError::Internal(e.to_string()))?
            && row.state == SgpTxState::Expired
        {
            return Err(TxHandoffError::LeaseExpired(format!(
                "transaction {raw_tx_id} lease expired"
            )));
        }
        return Err(TxHandoffError::NotFound(format!(
            "transaction not found: {raw_tx_id}"
        )));
    };
    if lease.lease_expires_at_ms <= now {
        return Err(TxHandoffError::LeaseExpired(format!(
            "transaction {raw_tx_id} lease expired at {} ms",
            lease.lease_expires_at_ms
        )));
    }
    if let Some(row) = store
        .get_sgp_tx_by_durable_id(&lease.tx_id)
        .map_err(|e| TxHandoffError::Internal(e.to_string()))?
        && matches!(row.state, SgpTxState::Open | SgpTxState::Committing)
    {
        return Ok(ResolvedTx::Sgp { row, lease });
    }
    Ok(ResolvedTx::Durable { lease })
}

fn live_tx_handle(handle: &RepoHandle, row: &SgpTxRow) -> Option<TxHandle> {
    handle
        .sgp()
        .tx_snapshot(row.engine_tx_id)
        .or_else(|| serde_json::from_slice::<TxHandle>(&row.staged_tx).ok())
}

fn summarize_staged(
    store: &dyn ObjectStore,
    tx: &TxHandle,
) -> (Vec<StagedSymbolInfo>, Vec<StagedContainerInfo>) {
    let mut ctr_ids: BTreeSet<String> = tx
        .writes
        .values()
        .map(|sv| sv.container_id.clone())
        .chain(tx.container_writes.keys().cloned())
        .chain(tx.deleted_containers.iter().cloned())
        .collect();
    let sym_ids: BTreeSet<String> = tx.writes.keys().cloned().collect();
    let base_syms = if sym_ids.is_empty() {
        BTreeMap::new()
    } else {
        store
            .get_symbols_in_snapshot(&tx.base_snapshot_id, &sym_ids)
            .unwrap_or_default()
    };
    for sv in base_syms.values() {
        ctr_ids.insert(sv.container_id.clone());
    }
    let base_ctrs = if ctr_ids.is_empty() {
        BTreeMap::new()
    } else {
        store
            .get_containers_in_snapshot(&tx.base_snapshot_id, &ctr_ids)
            .unwrap_or_default()
    };
    let path_of = |cid: &str| -> Option<String> {
        tx.container_writes
            .get(cid)
            .or_else(|| base_ctrs.get(cid))
            .map(|c| c.path_meta.clone())
    };
    let mut symbols = Vec::new();
    for (sid, sv) in &tx.writes {
        let before = base_syms.get(sid).filter(|b| b.alive);
        let status = match (before, sv.alive) {
            (None, true) => "created",
            (Some(_), false) => "deleted",
            (Some(_), true) => "modified",
            (None, false) => continue,
        };
        symbols.push(StagedSymbolInfo {
            symbol_id: sid.clone(),
            name: sv.display_name.clone(),
            kind: format!("{:?}", sv.kind).to_ascii_lowercase(),
            container_id: sv.container_id.clone(),
            path: path_of(&sv.container_id),
            status: status.to_owned(),
        });
    }
    let mut containers = Vec::new();
    for cid in &ctr_ids {
        let status = if tx.deleted_containers.contains(cid) {
            "deleted"
        } else if !base_ctrs.contains_key(cid) && tx.container_writes.contains_key(cid) {
            "created"
        } else {
            "modified"
        };
        if let Some(path) = path_of(cid) {
            containers.push(StagedContainerInfo {
                container_id: cid.clone(),
                path,
                status: status.to_owned(),
            });
        }
    }
    (symbols, containers)
}

fn build_sgp_inspect(
    handle: &RepoHandle,
    row: &SgpTxRow,
    lease: &ActiveTxRow,
    now: u64,
) -> TxInspect {
    let tx_opt = live_tx_handle(handle, row);
    let base_commit = tx_opt.as_ref().map(|tx| tx.base_commit.clone());
    let (staged_symbols, staged_containers) = tx_opt.as_ref().map_or_else(
        || (Vec::new(), Vec::new()),
        |tx| summarize_staged(handle.store().as_ref(), tx),
    );
    let last_activity = row.updated_at_ms.max(lease.updated_at_ms);
    TxInspect {
        meta: meta_from_active(lease),
        engine_tx_id: Some(row.engine_tx_id),
        session_id: Some(row.session_id.clone()),
        ref_name: Some(row.ref_name.clone()),
        base_commit,
        state: row.state.as_str().to_owned(),
        lease_ms: Some(row.lease_ms),
        lease_remaining_ms: lease.lease_expires_at_ms.saturating_sub(now),
        idle_ms: now.saturating_sub(last_activity),
        created_at_ms: Some(row.created_at_ms),
        updated_at_ms: Some(last_activity),
        staged_symbols,
        staged_containers,
    }
}

fn build_durable_inspect(lease: &ActiveTxRow, now: u64) -> TxInspect {
    TxInspect {
        meta: meta_from_active(lease),
        engine_tx_id: None,
        session_id: None,
        ref_name: None,
        base_commit: None,
        state: "open".to_owned(),
        lease_ms: None,
        lease_remaining_ms: lease.lease_expires_at_ms.saturating_sub(now),
        idle_ms: now.saturating_sub(lease.updated_at_ms),
        created_at_ms: Some(lease.created_at_ms),
        updated_at_ms: Some(lease.updated_at_ms),
        staged_symbols: Vec::new(),
        staged_containers: Vec::new(),
    }
}

fn adopt_sgp_tx_inner(
    handle: &RepoHandle,
    row: &SgpTxRow,
    new_agent_id: &str,
    new_scoped_session_id: &str,
    now: u64,
    force: bool,
    sgp_sessions: &SgpSessionTable,
) -> Result<AdoptedTxResult, TxHandoffError> {
    let tx_id = row.engine_tx_id;
    let mut inner = handle.sgp().lock();
    if inner.committing.contains(&tx_id) || inner.mutating.contains(&tx_id) {
        return Err(TxHandoffError::Busy(format!(
            "transaction {tx_id} is currently busy (committing or staging)"
        )));
    }
    let mut tx = inner
        .server
        .commit_engine()
        .active_tx(tx_id)
        .cloned()
        .ok_or_else(|| TxHandoffError::NotFound(format!("transaction not found: {tx_id}")))?;
    new_agent_id.clone_into(&mut tx.agent_id);
    let staged_bytes = serde_json::to_vec(&tx)
        .map_err(|e| TxHandoffError::Internal(format!("serialize adopted tx: {e}")))?;
    let outcome = handle
        .tx_store()
        .store()
        .adopt_sgp_tx(
            tx_id,
            new_agent_id,
            new_scoped_session_id,
            &staged_bytes,
            now,
            force,
        )
        .map_err(|e| TxHandoffError::Internal(e.to_string()))?;
    match outcome {
        AdoptSgpTxOutcome::Adopted {
            previous_agent_id,
            previous_session_id,
            row: updated_row,
            lease: updated_lease,
        } => {
            inner
                .server
                .restore_detached_tx(tx)
                .map_err(TxHandoffError::Internal)?;
            if let Some(presence) = inner.presence.get_mut(&tx_id) {
                presence.session_tag = crate::session_token::session_tag(new_scoped_session_id);
            }
            drop(inner);
            handle.sgp().link_lease(
                tx_id,
                LeaseLink {
                    durable_tx_id: updated_row.durable_tx_id.clone(),
                    agent_id: new_agent_id.to_owned(),
                    lease_ms: updated_row.lease_ms,
                },
                updated_lease.lease_expires_at_ms,
            );
            sgp_sessions.record_tx(
                handle.repo_id(),
                tx_id,
                new_agent_id,
                new_scoped_session_id,
                Some(&updated_row.ref_name),
            );
            Ok(AdoptedTxResult {
                previous_owner: TxPreviousOwner {
                    agent_id: previous_agent_id,
                    session_id: Some(previous_session_id),
                },
                tx: build_sgp_inspect(handle, &updated_row, &updated_lease, now),
            })
        }
        AdoptSgpTxOutcome::NotFound | AdoptSgpTxOutcome::Closed(_) => Err(
            TxHandoffError::NotFound(format!("transaction not found: {tx_id}")),
        ),
        AdoptSgpTxOutcome::Busy => Err(TxHandoffError::Busy(format!(
            "transaction {tx_id} is currently committing"
        ))),
        AdoptSgpTxOutcome::LeaseExpired {
            lease_expires_at_ms,
        } => Err(TxHandoffError::LeaseExpired(match lease_expires_at_ms {
            Some(at) => format!("transaction {tx_id} lease expired at {at} ms"),
            None => format!("transaction {tx_id} lease expired"),
        })),
        AdoptSgpTxOutcome::ActiveLease {
            agent_id,
            lease_expires_at_ms,
            remaining_ms,
            idle_ms,
            ..
        } => Err(TxHandoffError::ActiveLease {
            message: format!(
                "transaction `{tx_id}` still has an active lease held by `{agent_id}` \
                 ({remaining_ms} ms remaining, idle {idle_ms} ms); wait for it to go idle or \
                 pass `--force` to adopt an actively leased transaction"
            ),
            agent_id,
            lease_expires_at_ms,
            remaining_ms,
            idle_ms,
        }),
    }
}

impl RepoHandle {
    /// List every open or committing transaction in this repository (both SGP and standalone
    /// durable leases), for admin inspection (`GET /v1/repos/{repo}/tx`).
    pub fn list_open_txs(&self) -> Result<Vec<TxSummary>, TxHandoffError> {
        let store = self.tx_store().store();
        let now = self.tx_store().now_ms();
        let active_rows = store
            .list_active_txs(None)
            .map_err(|e| TxHandoffError::Internal(e.to_string()))?;
        let active_by_id: BTreeMap<String, ActiveTxRow> = active_rows
            .iter()
            .cloned()
            .map(|r| (r.tx_id.clone(), r))
            .collect();
        let mut sgp_rows = store
            .list_sgp_txs(Some(SgpTxState::Open))
            .map_err(|e| TxHandoffError::Internal(e.to_string()))?;
        sgp_rows.extend(
            store
                .list_sgp_txs(Some(SgpTxState::Committing))
                .map_err(|e| TxHandoffError::Internal(e.to_string()))?,
        );
        sgp_rows.sort_by_key(|row| row.engine_tx_id);

        let mut seen_durable = BTreeSet::new();
        let mut summaries = Vec::new();
        for row in sgp_rows {
            seen_durable.insert(row.durable_tx_id.clone());
            let lease = active_by_id.get(&row.durable_tx_id);
            let lease_expires_at_ms = lease.map_or(0, |l| l.lease_expires_at_ms);
            let tx_version = lease.map_or(row.staged_version, |l| l.tx_version);
            let updated_at_ms = lease.map_or(row.updated_at_ms, |l| {
                row.updated_at_ms.max(l.updated_at_ms)
            });
            let tx_opt = live_tx_handle(self, &row);
            let (staged_symbols_count, staged_containers_count) =
                tx_opt.as_ref().map_or((0, 0), |tx| {
                    let (syms, ctrs) = summarize_staged(self.store().as_ref(), tx);
                    (syms.len(), ctrs.len())
                });
            summaries.push(TxSummary {
                tx_id: row.durable_tx_id.clone(),
                engine_tx_id: Some(row.engine_tx_id),
                agent_id: row.agent_id,
                session_id: Some(row.session_id),
                ref_name: Some(row.ref_name),
                base_commit: tx_opt.map(|tx| tx.base_commit),
                base_snapshot_id: row.base_snapshot_id,
                state: row.state.as_str().to_owned(),
                tx_version,
                lease_ms: Some(row.lease_ms),
                lease_expires_at_ms,
                lease_remaining_ms: lease_expires_at_ms.saturating_sub(now),
                lease_expired: lease_expires_at_ms <= now,
                idle_ms: now.saturating_sub(updated_at_ms),
                created_at_ms: row.created_at_ms,
                updated_at_ms,
                staged_symbols_count,
                staged_containers_count,
            });
        }
        for row in active_rows {
            if seen_durable.contains(&row.tx_id) {
                continue;
            }
            summaries.push(TxSummary {
                tx_id: row.tx_id,
                engine_tx_id: None,
                agent_id: row.agent_id,
                session_id: None,
                ref_name: None,
                base_commit: None,
                base_snapshot_id: row.base_snapshot_id,
                state: "open".to_owned(),
                tx_version: row.tx_version,
                lease_ms: None,
                lease_expires_at_ms: row.lease_expires_at_ms,
                lease_remaining_ms: row.lease_expires_at_ms.saturating_sub(now),
                lease_expired: row.lease_expires_at_ms <= now,
                idle_ms: now.saturating_sub(row.updated_at_ms),
                created_at_ms: row.created_at_ms,
                updated_at_ms: row.updated_at_ms,
                staged_symbols_count: 0,
                staged_containers_count: 0,
            });
        }
        Ok(summaries)
    }

    /// Inspect one live transaction by engine `u64` id or durable `tx_...` id without heartbeating.
    pub fn inspect_tx(&self, raw_tx_id: &str) -> Result<TxInspect, TxHandoffError> {
        let now = self.tx_store().now_ms();
        match resolve_tx(self, raw_tx_id)? {
            ResolvedTx::Sgp { row, lease } => Ok(build_sgp_inspect(self, &row, &lease, now)),
            ResolvedTx::Durable { lease } => Ok(build_durable_inspect(&lease, now)),
        }
    }

    /// Read-only `diff_tx` on a detached copy of an open SGP transaction (never renews its lease).
    pub fn diff_tx_readonly(
        &self,
        raw_tx_id: &str,
        params: &Value,
    ) -> Result<Value, TxHandoffError> {
        let ResolvedTx::Sgp { row, .. } = resolve_tx(self, raw_tx_id)? else {
            return Err(TxHandoffError::Conflict(format!(
                "transaction `{raw_tx_id}` has no staged SGP transaction"
            )));
        };
        let tx = match self.sgp().detach_tx(row.engine_tx_id, false) {
            Ok(Some((tx, _))) => tx,
            Ok(None) => {
                return Err(TxHandoffError::NotFound(format!(
                    "transaction not found: {raw_tx_id}"
                )));
            }
            Err(TxBusy) => {
                return Err(TxHandoffError::Busy(format!(
                    "transaction {raw_tx_id} is currently committing"
                )));
            }
        };
        let mut args = params.clone();
        if let Some(obj) = args.as_object_mut() {
            obj.insert("tx_id".into(), json!(row.engine_tx_id));
        }
        let mut reader = self.sgp().checkout_reader();
        reader.adopt_detached_tx(tx);
        let store: &dyn ObjectStore = self.store().as_ref();
        let outcome = reader.diff_tx_readonly(
            &pooled_reads::PooledReads(store),
            self.adapter().as_ref(),
            &args,
        );
        let _ = reader.release_detached_tx(row.engine_tx_id);
        self.sgp().return_reader(reader);
        outcome.map_err(TxHandoffError::Internal)
    }

    /// Read-only recovery export bundle (unified patch + full projected file contents) for an
    /// open SGP transaction, without renewing its lease.
    pub fn export_tx_readonly(&self, raw_tx_id: &str) -> Result<Value, TxHandoffError> {
        let ResolvedTx::Sgp { row, lease } = resolve_tx(self, raw_tx_id)? else {
            return Err(TxHandoffError::Conflict(format!(
                "transaction `{raw_tx_id}` has no staged SGP transaction"
            )));
        };
        let tx = match self.sgp().detach_tx(row.engine_tx_id, false) {
            Ok(Some((tx, _))) => tx,
            Ok(None) => {
                return Err(TxHandoffError::NotFound(format!(
                    "transaction not found: {raw_tx_id}"
                )));
            }
            Err(TxBusy) => {
                return Err(TxHandoffError::Busy(format!(
                    "transaction {raw_tx_id} is currently committing"
                )));
            }
        };
        let mut reader = self.sgp().checkout_reader();
        reader.adopt_detached_tx(tx);
        let store: &dyn ObjectStore = self.store().as_ref();
        let outcome = reader.export_tx(
            &pooled_reads::PooledReads(store),
            self.adapter().as_ref(),
            row.engine_tx_id,
        );
        let _ = reader.release_detached_tx(row.engine_tx_id);
        self.sgp().return_reader(reader);
        let mut bundle = outcome.map_err(TxHandoffError::Internal)?;
        if let Some(obj) = bundle.as_object_mut() {
            obj.insert("engine_tx_id".into(), json!(row.engine_tx_id));
            obj.insert("durable_tx_id".into(), json!(lease.tx_id));
            obj.insert("agent_id".into(), json!(row.agent_id));
            obj.insert("session_id".into(), json!(row.session_id));
            obj.insert("ref_name".into(), json!(row.ref_name));
        }
        Ok(bundle)
    }

    /// Admin-only atomic ownership transfer of an open transaction to
    /// `(new_agent_id, new_scoped_session_id)`.
    pub fn adopt_tx(
        &self,
        raw_tx_id: &str,
        new_agent_id: &str,
        new_scoped_session_id: &str,
        force: bool,
        sgp_sessions: &SgpSessionTable,
    ) -> Result<AdoptedTxResult, TxHandoffError> {
        let now = self.tx_store().now_ms();
        match resolve_tx(self, raw_tx_id)? {
            ResolvedTx::Sgp { row, .. } => adopt_sgp_tx_inner(
                self,
                &row,
                new_agent_id,
                new_scoped_session_id,
                now,
                force,
                sgp_sessions,
            ),
            ResolvedTx::Durable { lease } => {
                let lease_ms = self.tx_store().default_lease_ms();
                match self
                    .tx_store()
                    .store()
                    .adopt_active_tx(&lease.tx_id, new_agent_id, lease_ms, now, force)
                    .map_err(|e| TxHandoffError::Internal(e.to_string()))?
                {
                    AdoptActiveTxOutcome::Adopted {
                        previous_agent_id,
                        row: updated,
                    } => Ok(AdoptedTxResult {
                        previous_owner: TxPreviousOwner {
                            agent_id: previous_agent_id,
                            session_id: None,
                        },
                        tx: build_durable_inspect(&updated, now),
                    }),
                    AdoptActiveTxOutcome::NotFound => Err(TxHandoffError::NotFound(format!(
                        "transaction not found: {raw_tx_id}"
                    ))),
                    AdoptActiveTxOutcome::LeaseExpired {
                        lease_expires_at_ms,
                    } => Err(TxHandoffError::LeaseExpired(format!(
                        "transaction {raw_tx_id} lease expired at {lease_expires_at_ms} ms"
                    ))),
                    AdoptActiveTxOutcome::ActiveLease {
                        agent_id,
                        lease_expires_at_ms,
                        remaining_ms,
                        idle_ms,
                    } => Err(TxHandoffError::ActiveLease {
                        message: format!(
                            "transaction `{raw_tx_id}` still has an active lease held by \
                             `{agent_id}` ({remaining_ms} ms remaining, idle {idle_ms} ms); pass \
                             `--force` to adopt an actively leased transaction"
                        ),
                        agent_id,
                        lease_expires_at_ms,
                        remaining_ms,
                        idle_ms,
                    }),
                }
            }
        }
    }

    /// Abort a transaction cleanly across BOTH the in-memory SGP engine (`CommitEngine`,
    /// `SgpRuntime` lease link, `SgpSessionTable`) and durable `SQLite` (`sgp_txs` + `active_txs`),
    /// atomically re-verifying caller ownership under the runtime lock and `SQLite` write check so
    /// a concurrent admin adoption cannot be aborted by the former owner (#318).
    pub fn abort_tx_full(
        &self,
        raw_tx_id: &str,
        caller_agent_id: &str,
        is_admin: bool,
        sgp_sessions: &SgpSessionTable,
    ) -> Result<DurableTxMeta, TxHandoffError> {
        let map_abort_err = |err: crate::tx_store::TxStoreError| match err {
            crate::tx_store::TxStoreError::WrongOwner(_) => TxHandoffError::Forbidden(format!(
                "transaction `{raw_tx_id}` is no longer owned by `{caller_agent_id}`"
            )),
            crate::tx_store::TxStoreError::NotFound(_) => {
                TxHandoffError::NotFound(format!("transaction not found: {raw_tx_id}"))
            }
            other => TxHandoffError::Internal(other.to_string()),
        };
        match resolve_tx(self, raw_tx_id)? {
            ResolvedTx::Sgp { row, lease } => {
                let mut inner = self.sgp().lock();
                if inner.committing.contains(&row.engine_tx_id) {
                    return Err(TxHandoffError::Busy(format!(
                        "transaction {} is currently committing",
                        row.engine_tx_id
                    )));
                }
                if !is_admin
                    && inner
                        .server
                        .commit_engine()
                        .active_tx(row.engine_tx_id)
                        .is_some_and(|tx| tx.agent_id != caller_agent_id)
                {
                    return Err(TxHandoffError::Forbidden(format!(
                        "transaction `{raw_tx_id}` is no longer owned by `{caller_agent_id}`"
                    )));
                }
                let current = self
                    .tx_store()
                    .store()
                    .get_active_tx(&lease.tx_id)
                    .map_err(|e| TxHandoffError::Internal(e.to_string()))?
                    .ok_or_else(|| {
                        TxHandoffError::NotFound(format!("transaction not found: {raw_tx_id}"))
                    })?;
                if !is_admin && current.agent_id != caller_agent_id {
                    return Err(TxHandoffError::Forbidden(format!(
                        "transaction `{raw_tx_id}` is no longer owned by `{caller_agent_id}`"
                    )));
                }
                let expected_owner = if is_admin {
                    current.agent_id.as_str()
                } else {
                    caller_agent_id
                };
                let aborted = self
                    .tx_store()
                    .abort_tx(&lease.tx_id, expected_owner)
                    .map_err(map_abort_err)?;
                let abort = json!({
                    "jsonrpc": "2.0",
                    "id": 0,
                    "method": "tools/call",
                    "params": { "name": "abort", "arguments": { "tx_id": row.engine_tx_id } },
                });
                let counted = self.sgp().run_locked(
                    &mut inner,
                    self.adapter().as_ref(),
                    INTERNAL_SESSION,
                    &abort,
                );
                drop(inner);
                let _ = self.apply_counts(counted);
                self.sgp().unlink_lease(row.engine_tx_id);
                self.close_binding(row.engine_tx_id, SgpTxState::Aborted);
                sgp_sessions.release_tx(self.repo_id(), row.engine_tx_id);
                Ok(aborted)
            }
            ResolvedTx::Durable { lease } => {
                if !is_admin && lease.agent_id != caller_agent_id {
                    return Err(TxHandoffError::Forbidden(format!(
                        "transaction `{raw_tx_id}` is no longer owned by `{caller_agent_id}`"
                    )));
                }
                let expected_owner = if is_admin {
                    lease.agent_id.as_str()
                } else {
                    caller_agent_id
                };
                self.tx_store()
                    .abort_tx(&lease.tx_id, expected_owner)
                    .map_err(map_abort_err)
            }
        }
    }
}

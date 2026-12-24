//! `ObjectStore` runtime-edge delegation, Git provenance/cursors, and delta commit operations.

use crate::{SqliteStore, backend};
use rusqlite::{OptionalExtension, params};
use sace_engine::{
    CommitPins, DeltaCommit, ExportProvenance, GitSyncLanding, ObjectStore, StoreError,
};
use sace_model::{
    Commit, CommitId, Container, ContainerId, SnapshotId, SymbolId, SymbolVersion, VersionHash,
};
use std::collections::{BTreeMap, BTreeSet};

#[expect(
    clippy::needless_pass_by_value,
    clippy::unused_self,
    clippy::too_many_arguments,
    reason = "delegated ObjectStore trait method implementations"
)]
impl SqliteStore {
    pub(crate) fn os_record_runtime_edges(
        &mut self,
        edges: &[sace_model::RuntimeEdge],
    ) -> Result<usize, StoreError> {
        self.record_runtime_edges_impl(edges)
    }

    pub(crate) fn os_runtime_edges_to(
        &self,
        target_id: &str,
    ) -> Result<Vec<sace_model::RuntimeEdge>, StoreError> {
        self.runtime_edges_to_impl(target_id)
    }

    pub(crate) fn os_runtime_edge_count(&self) -> Result<usize, StoreError> {
        self.runtime_edge_count_impl()
    }

    pub(crate) fn os_edge_tallies_in_snapshot(
        &self,
        snapshot_id: &str,
    ) -> Result<Vec<sace_engine::ContainerTally>, StoreError> {
        self.edge_tallies_impl(snapshot_id)
    }

    pub(crate) fn os_unresolved_edges_in_snapshot(
        &self,
        snapshot_id: &str,
        path_prefix: &str,
    ) -> Result<Vec<sace_engine::UnresolvedEdge>, StoreError> {
        self.unresolved_edges_impl(snapshot_id, path_prefix)
    }

    pub(crate) fn os_supports_delta_commit(&self) -> bool {
        true
    }

    pub(crate) fn os_record_export_provenance(
        &mut self,
        receipts: &[(SymbolId, VersionHash, ExportProvenance)],
    ) -> Result<(), StoreError> {
        if receipts.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn();
        let tx = conn.transaction().map_err(backend)?;
        {
            let mut stmt = tx
                .prepare_cached(
                    "INSERT INTO export_receipts(symbol_id, version_hash, body_commit, \
                     meta_commit, last_commit) VALUES (?1, ?2, ?3, ?4, ?5) \
                     ON CONFLICT(symbol_id, version_hash) DO UPDATE SET \
                     body_commit = excluded.body_commit, meta_commit = excluded.meta_commit, \
                     last_commit = excluded.last_commit",
                )
                .map_err(backend)?;
            for (sid, vh, p) in receipts {
                stmt.execute(params![
                    sid,
                    vh,
                    p.body_commit,
                    p.meta_commit,
                    p.last_commit
                ])
                .map_err(backend)?;
            }
        }
        tx.commit().map_err(backend)
    }

    pub(crate) fn os_lookup_export_provenance(
        &self,
        symbol_id: &str,
        version_hash: &str,
    ) -> Result<Option<ExportProvenance>, StoreError> {
        let conn = self.read_conn();
        let mut stmt = conn
            .prepare_cached(
                "SELECT body_commit, meta_commit, last_commit FROM export_receipts \
                 WHERE symbol_id = ?1 AND version_hash = ?2",
            )
            .map_err(backend)?;
        stmt.query_row(params![symbol_id, version_hash], |r| {
            Ok(ExportProvenance {
                body_commit: r.get(0)?,
                meta_commit: r.get(1)?,
                last_commit: r.get(2)?,
            })
        })
        .optional()
        .map_err(backend)
    }

    pub(crate) fn os_record_git_sha(
        &mut self,
        git_sha: &str,
        commit_id: &str,
    ) -> Result<(), StoreError> {
        let sha = sace_engine::normalized_git_sha(git_sha)?;
        Self::record_git_sha_in(&self.conn(), &sha, commit_id)
    }

    pub(crate) fn os_resolve_git_sha(
        &self,
        sha_or_prefix: &str,
    ) -> Result<Option<CommitId>, StoreError> {
        let prefix = sha_or_prefix.trim().to_ascii_lowercase();
        if prefix.is_empty() || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(None);
        }
        let conn = self.read_conn();
        // Prefix range scan on the primary key (hex never needs LIKE escaping).
        let hi = Self::prefix_upper_bound(&prefix).unwrap_or_else(|| format!("{prefix}~"));
        let mut stmt = conn
            .prepare_cached(
                "SELECT git_sha, commit_id FROM git_commits \
                 WHERE git_sha >= ?1 AND git_sha < ?2 ORDER BY git_sha LIMIT 3",
            )
            .map_err(backend)?;
        let hits: Vec<(String, String)> = stmt
            .query_map(params![prefix, hi], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(backend)?
            .collect::<Result<_, _>>()
            .map_err(backend)?;
        match hits.as_slice() {
            [] => Ok(None),
            [(_, cid)] => Ok(Some(cid.clone())),
            many => Err(StoreError::Backend(format!(
                "ambiguous git SHA prefix `{prefix}`: matches {}",
                many.iter()
                    .map(|(sha, _)| sha.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        }
    }

    /// `commits_with_prefix`: a range scan on the primary key.
    pub(crate) fn os_commits_with_prefix(
        &self,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<CommitId>, StoreError> {
        let conn = self.read_conn();
        let upper = Self::prefix_upper_bound(prefix);
        let mut stmt = conn
            .prepare_cached(
                "SELECT commit_id FROM commits \
                 WHERE commit_id >= ?1 AND (?2 IS NULL OR commit_id < ?2) \
                 ORDER BY commit_id LIMIT ?3",
            )
            .map_err(backend)?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = stmt
            .query_map(params![prefix, upper, limit], |row| row.get(0))
            .map_err(backend)?;
        rows.collect::<Result<_, _>>().map_err(backend)
    }

    pub(crate) fn os_git_shas_for_commit(
        &self,
        commit_id: &str,
    ) -> Result<Vec<String>, StoreError> {
        let conn = self.read_conn();
        let mut stmt = conn
            .prepare_cached("SELECT git_sha FROM git_commits WHERE commit_id = ?1 ORDER BY git_sha")
            .map_err(backend)?;
        let rows = stmt
            .query_map(params![commit_id], |r| r.get::<_, String>(0))
            .map_err(backend)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(backend)
    }

    pub(crate) fn os_record_git_ref_cursor(
        &mut self,
        ref_name: &str,
        git_sha: &str,
        commit_id: &str,
    ) -> Result<(), StoreError> {
        let sha = sace_engine::normalized_git_sha(git_sha)?;
        Self::record_git_ref_cursor_in(&self.conn(), ref_name, &sha, commit_id)
    }

    pub(crate) fn os_get_git_ref_cursor(
        &self,
        ref_name: &str,
    ) -> Result<Option<(String, CommitId)>, StoreError> {
        self.read_conn()
            .query_row(
                "SELECT git_sha, commit_id FROM git_ref_cursors WHERE ref_name = ?1",
                params![ref_name],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(backend)
    }

    pub(crate) fn os_record_git_checkout_provenance(
        &mut self,
        commit_id: &str,
        git_sha: &str,
        prefix: &str,
    ) -> Result<(), StoreError> {
        let sha = sace_engine::normalized_git_sha(git_sha)?;
        self.conn()
            .execute(
                "INSERT INTO git_checkout_provenance(commit_id, git_sha, prefix) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(commit_id) DO UPDATE SET git_sha = excluded.git_sha, prefix = excluded.prefix",
                params![commit_id, sha, prefix],
            )
            .map_err(backend)?;
        Ok(())
    }

    pub(crate) fn os_git_checkout_provenance(
        &self,
        commit_id: &str,
    ) -> Result<Option<(String, String)>, StoreError> {
        self.read_conn()
            .query_row(
                "SELECT git_sha, prefix FROM git_checkout_provenance WHERE commit_id = ?1",
                params![commit_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(backend)
    }

    pub(crate) fn os_commit_delta(
        &mut self,
        ref_name: &str,
        expected_parent_commit: &str,
        parent_snapshot_id: &str,
        new_snapshot_id: SnapshotId,
        commit: Commit,
        delta_symbols: &BTreeMap<SymbolId, SymbolVersion>,
        delta_containers: &BTreeMap<ContainerId, Container>,
    ) -> Result<CommitId, StoreError> {
        self.commit_delta_full(DeltaCommit {
            ref_name,
            expected_parent_commit,
            parent_snapshot_id,
            new_snapshot_id: &new_snapshot_id,
            commit: &commit,
            delta_symbols,
            delta_containers,
            deleted_containers: &BTreeSet::new(),
            pins: CommitPins::NONE,
        })
    }

    pub(crate) fn os_commit_delta_full(
        &mut self,
        delta: DeltaCommit<'_>,
    ) -> Result<CommitId, StoreError> {
        // `seq` is the commit generation number the bounded DAG walks rely on (#26).
        sace_engine::dag::check_commit_seq(self, delta.commit)?;
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        let cid = Self::commit_delta_in_tx(&tx, delta)?;
        tx.commit()
            .map_err(|e| StoreError::SnapshotNotFound(e.to_string()))?;
        Ok(cid)
    }

    pub(crate) fn os_commit_git_sync(
        &mut self,
        landing: GitSyncLanding<'_>,
        git_sha: &str,
        checkout_prefix: Option<&str>,
    ) -> Result<CommitId, StoreError> {
        let sha = sace_engine::normalized_git_sha(git_sha)?;
        if let GitSyncLanding::Delta(delta) = landing {
            sace_engine::dag::check_commit_seq(self, delta.commit)?;
        }
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(backend)?;
        let commit_id = match landing {
            GitSyncLanding::Delta(delta) => {
                // A canonical address may have been published by another ref while this
                // sync prepared its delta. Never overwrite the records visible at that address.
                let occupied: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM snapshots WHERE snapshot_id = ?1)",
                        [delta.new_snapshot_id],
                        |row| row.get(0),
                    )
                    .map_err(backend)?;
                if occupied {
                    return Err(StoreError::SnapshotAddressConflict(
                        delta.new_snapshot_id.to_owned(),
                    ));
                }
                Self::commit_delta_in_tx(&tx, delta)?
            }
            GitSyncLanding::Ref {
                ref_name,
                expected,
                commit_id,
            } => {
                Self::cas_ref_in(&tx, ref_name, expected, commit_id)?;
                commit_id.to_owned()
            }
        };
        Self::record_git_sha_in(&tx, &sha, &commit_id)?;
        Self::record_git_ref_cursor_in(&tx, landing.ref_name(), &sha, &commit_id)?;
        if let Some(prefix) = checkout_prefix {
            let bound = tx.execute(
                "INSERT INTO git_checkout_provenance(commit_id, git_sha, prefix) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(commit_id) DO UPDATE SET git_sha = excluded.git_sha, prefix = excluded.prefix \
                 WHERE git_checkout_provenance.git_sha = excluded.git_sha \
                   AND git_checkout_provenance.prefix = excluded.prefix",
                params![commit_id, sha, prefix],
            ).map_err(backend)?;
            if bound == 0 {
                return Err(StoreError::Backend(format!(
                    "commit {commit_id} already has a different Git checkout binding"
                )));
            }
        }
        tx.commit().map_err(backend)?;
        Ok(commit_id)
    }
    /// Atomically commit a linear chain of delta commits and advance `refs/<ref>` from
    /// `deltas[0].expected_parent_commit` to the final tip inside ONE `IMMEDIATE` `SQLite` tx (#102).
    // @sace-calls os_commit_delta_chain
    pub(crate) fn os_commit_delta_chain(
        &mut self,
        deltas: &[DeltaCommit<'_>],
    ) -> Result<CommitId, StoreError> {
        let Some(first) = deltas.first() else {
            return Err(StoreError::Backend("empty delta commit chain".into()));
        };
        sace_engine::dag::check_commit_seq(self, first.commit)?;
        for pair in deltas.windows(2) {
            let (prev, next) = (&pair[0], &pair[1]);
            if next.ref_name != prev.ref_name
                || next.expected_parent_commit != prev.commit.commit_id
                || next.parent_snapshot_id != prev.new_snapshot_id
                || next.commit.parents.len() != 1
                || next.commit.parents.first().map(String::as_str)
                    != Some(prev.commit.commit_id.as_str())
                || next.commit.seq <= prev.commit.seq
            {
                return Err(StoreError::Backend(
                    "delta commit chain is not linear or strictly increasing in seq".into(),
                ));
            }
        }
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(backend)?;
        let mut tip = CommitId::new();
        for &delta in deltas {
            tip = Self::commit_delta_in_tx(&tx, delta)?;
        }
        tx.commit().map_err(backend)?;
        Ok(tip)
    }
}

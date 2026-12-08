use super::queries::records_at;
use super::{
    CHUNK_BYTES, SourceInput, SourceRecord, insert_record, insert_tombstone, prepare_entry,
    require_revision,
};
use crate::{SqliteStore, backend};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use sace_engine::store::SnapshotDelta;
use sace_engine::{CommitPins, DeltaCommit, StoreError};
use sace_model::{Commit, CommitId};
use std::collections::{BTreeMap, BTreeSet};

impl SqliteStore {
    /// Compare a complete physical source census with the parent, stage only changed paths,
    /// and publish source and graph together. The builder binds the actual source changes to
    /// a new graph identity and returns no commit when both are unchanged.
    pub fn commit_source_census(
        &mut self,
        ref_name: &str,
        parent: &Commit,
        expected_main: Option<&str>,
        entries: impl IntoIterator<Item = Result<SourceInput, StoreError>>,
        build: impl FnOnce(Option<&str>) -> Option<(Commit, SnapshotDelta)>,
    ) -> Result<Option<CommitId>, StoreError> {
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend)?;
        check_ref(&tx, ref_name, &parent.commit_id)?;
        if let Some(main_id) = expected_main {
            check_ref(&tx, "main", main_id)?;
        }
        require_revision(&tx, &parent.commit_id)?;
        let changes = SourceCensus::compare(&tx, &parent.commit_id, entries)?;
        let digest = changes.digest();
        let Some((commit, graph)) = build(digest.as_deref()) else {
            return if digest.is_none() {
                Ok(None)
            } else {
                Err(backend("a source change requires a paired graph commit"))
            };
        };
        check_commit(&tx, parent, &commit)?;
        let commit_id = Self::commit_delta_in_tx(
            &tx,
            DeltaCommit {
                ref_name,
                expected_parent_commit: &parent.commit_id,
                parent_snapshot_id: &parent.snapshot_id,
                new_snapshot_id: &commit.snapshot_id,
                commit: &commit,
                delta_symbols: &graph.symbols,
                delta_containers: &graph.containers,
                deleted_containers: &graph.deleted_containers,
                pins: CommitPins::NONE,
            },
        )?;
        changes.insert(&tx, &commit_id, &parent.commit_id)?;
        tx.commit().map_err(backend)?;
        Ok(Some(commit_id))
    }
}

fn check_ref(tx: &Transaction<'_>, ref_name: &str, expected: &str) -> Result<(), StoreError> {
    let current: Option<CommitId> = tx
        .query_row(
            "SELECT commit_id FROM refs WHERE name = ?1",
            params![ref_name],
            |row| row.get(0),
        )
        .optional()
        .map_err(backend)?;
    if current.as_deref() != Some(expected) {
        return Err(StoreError::CasFailed {
            ref_name: ref_name.to_owned(),
            expected: Some(expected.to_owned()),
            actual: current,
        });
    }
    Ok(())
}

fn check_commit(tx: &Transaction<'_>, parent: &Commit, commit: &Commit) -> Result<(), StoreError> {
    let existing: bool = tx
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM snapshots WHERE snapshot_id = ?1)
             OR EXISTS(SELECT 1 FROM commits WHERE commit_id = ?2)",
            params![commit.snapshot_id, commit.commit_id],
            |row| row.get(0),
        )
        .map_err(backend)?;
    if existing
        || commit.parents.as_slice() != [parent.commit_id.as_str()]
        || parent.seq.checked_add(1) != Some(commit.seq)
    {
        return Err(backend("invalid source census commit"));
    }
    Ok(())
}

struct SourceCensus {
    updated: BTreeMap<Vec<u8>, SourceRecord>,
    removed: Vec<Vec<u8>>,
}

impl SourceCensus {
    fn compare(
        tx: &Transaction<'_>,
        parent: &str,
        entries: impl IntoIterator<Item = Result<SourceInput, StoreError>>,
    ) -> Result<Self, StoreError> {
        let mut pending: BTreeMap<_, _> = records_at(tx, parent)?
            .into_iter()
            .map(|entry| (entry.path.clone(), entry))
            .collect();
        let mut seen = BTreeSet::new();
        let mut updated = BTreeMap::new();
        let mut chunk = vec![0; CHUNK_BYTES];
        for input in entries {
            let record = prepare_entry(tx, input?, &mut chunk)?;
            if !seen.insert(record.path.clone()) {
                return Err(backend("duplicate path in source census"));
            }
            if pending.remove(&record.path).as_ref() != Some(&record) {
                updated.insert(record.path.clone(), record);
            }
        }
        Ok(Self {
            updated,
            removed: pending.into_keys().collect(),
        })
    }

    fn digest(&self) -> Option<String> {
        if self.updated.is_empty() && self.removed.is_empty() {
            return None;
        }
        let updated: Vec<_> = self.updated.values().collect();
        Some(sace_model::content_hash(&(
            "sace-source-census-v1",
            updated,
            &self.removed,
        )))
    }

    fn insert(
        &self,
        tx: &Transaction<'_>,
        commit_id: &str,
        parent: &str,
    ) -> Result<(), StoreError> {
        tx.execute(
            "INSERT INTO source_revisions(commit_id, parent_id) VALUES (?1, ?2)",
            params![commit_id, parent],
        )
        .map_err(backend)?;
        for record in self.updated.values() {
            insert_record(tx, commit_id, record)?;
        }
        for path in &self.removed {
            insert_tombstone(tx, commit_id, path)?;
        }
        Ok(())
    }
}

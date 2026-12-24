//! Publish consecutive authored graph and raw byte revisions through a single ref CAS.

use super::projection::{Projection, cannot_publish, read_encodings};
use super::{check_source_delta_identity, insert_revision};
use crate::{SqliteStore, backend};
use rusqlite::{Transaction, TransactionBehavior};
use sace_engine::{CommitPins, DeltaCommit, LanguageAdapter, StoreError, TxHandle};
use sace_model::{CommitId, Container, ContainerId, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// Whole files can only be written on a parent that has bytes.
fn no_staged_files(tx: &TxHandle) -> Result<(), StoreError> {
    tx.staged_source_writes
        .keys()
        .next()
        .map_or(Ok(()), |path| {
            Err(cannot_publish(
                path,
                "the landing parent has no source revision",
            ))
        })
}

impl SqliteStore {
    /// Put the edits of `delta` into the bytes at its parent, as a commit would, and drop them.
    // @sace-calls no_staged_files
    pub(crate) fn os_check_projected_delta(
        &self,
        delta: DeltaCommit<'_>,
        adapter: &dyn LanguageAdapter,
        staged: &TxHandle,
    ) -> Result<(), StoreError> {
        let parent = delta.expected_parent_commit;
        if !self.has_source_revision(parent)? {
            return no_staged_files(staged);
        }
        let conn = self.read_conn();
        let projection = Projection {
            conn: &conn,
            commit: parent,
            adapter,
            encodings: &read_encodings(&conn, parent)?,
        };
        projection
            .plan(delta, staged, delta.parent_snapshot_id, &BTreeMap::new())
            .map(drop)
    }

    pub(crate) fn os_commit_projected_delta_chain(
        &mut self,
        steps: &[(DeltaCommit<'_>, &TxHandle)],
        adapter: &dyn LanguageAdapter,
    ) -> Result<CommitId, StoreError> {
        let Some((&(first, _), rest)) = steps.split_first() else {
            return Err(backend("empty delta commit chain"));
        };
        if !self.has_source_revision(first.expected_parent_commit)? {
            for (_, tx) in steps {
                no_staged_files(tx)?;
            }
            if rest.is_empty() {
                return self.os_commit_delta_full(first);
            }
            let deltas: Vec<_> = steps.iter().map(|(delta, _)| *delta).collect();
            return self.os_commit_delta_chain(&deltas);
        }

        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend)?;
        Self::check_delta_ref_in_tx(&tx, first)?;
        let root = Self::commit_at(&tx, first.expected_parent_commit)?;
        let encodings = read_encodings(&tx, &root.commit_id)?;
        let mut parent = &root;
        let mut net = NetDelta::default();
        for &(delta, staged) in steps {
            if delta.ref_name != first.ref_name || delta.commit.parents.len() != 1 {
                return Err(backend("projected delta commit chain is not linear"));
            }
            check_source_delta_identity(&tx, delta, parent)?;
            let projection = Projection {
                conn: &tx,
                commit: &parent.commit_id,
                adapter,
                encodings: &encodings,
            };
            let changes = projection.plan(delta, staged, &root.snapshot_id, &net.symbols)?;
            let blob_keys = Self::write_delta_objects_in_tx(&tx, delta)?;
            insert_revision(
                &tx,
                &delta.commit.commit_id,
                Some(&parent.commit_id),
                changes.into_values().map(Ok),
            )?;
            if rest.is_empty() {
                Self::publish_delta_ref_in_tx(&tx, delta, &blob_keys)?;
            } else {
                net.extend(delta, blob_keys);
            }
            parent = delta.commit;
        }
        if let Some(&(last, _)) = rest.last() {
            net.publish(&tx, first, last)?;
        }
        tx.commit().map_err(backend)?;
        Ok(parent.commit_id.clone())
    }
}

/// The HEAD index is advanced once over the combined graph effects. Each stored snapshot still
/// carries its own sparse delta, so none of the intermediate graph or byte revisions are folded.
#[derive(Default)]
struct NetDelta {
    symbols: BTreeMap<SymbolId, SymbolVersion>,
    containers: BTreeMap<ContainerId, Container>,
    deleted: BTreeSet<ContainerId>,
    blob_keys: BTreeMap<SymbolId, String>,
    released_pins: Vec<String>,
    excluded_pins: Vec<String>,
}

impl NetDelta {
    fn extend(&mut self, delta: DeltaCommit<'_>, blob_keys: BTreeMap<SymbolId, String>) {
        self.symbols.extend(delta.delta_symbols.clone());
        self.blob_keys.extend(blob_keys);
        for (id, container) in delta.delta_containers {
            self.deleted.remove(id);
            self.containers.insert(id.clone(), container.clone());
        }
        for id in delta.deleted_containers {
            self.containers.remove(id);
            self.deleted.insert(id.clone());
        }
        self.released_pins.extend_from_slice(delta.pins.release);
        self.excluded_pins.extend_from_slice(delta.pins.exclude);
    }

    fn publish(
        &self,
        tx: &Transaction<'_>,
        first: DeltaCommit<'_>,
        last: DeltaCommit<'_>,
    ) -> Result<(), StoreError> {
        SqliteStore::publish_delta_ref_in_tx(
            tx,
            DeltaCommit {
                parent_snapshot_id: first.parent_snapshot_id,
                expected_parent_commit: first.expected_parent_commit,
                delta_symbols: &self.symbols,
                delta_containers: &self.containers,
                deleted_containers: &self.deleted,
                pins: CommitPins {
                    release: &self.released_pins,
                    exclude: &self.excluded_pins,
                },
                ..last
            },
            &self.blob_keys,
        )
    }
}

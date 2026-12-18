//! Whether a `write_file` overwrite needs the engine's exact whole-file source write.
//!
//! On a Git-backed store, `stage_source_write` records the file's exact bytes so native bytes the
//! adapter's projection does not reproduce survive publication. Those bytes pin the WHOLE file:
//! once another tx commits any change to it, the store refuses to publish them ("the staged
//! whole-file projection changed"), so a full-file write on a shared hub file can never land
//! after a sibling's disjoint symbol edit. When both the base file and the new content are
//! exactly what the projection produces, the exact write carries no extra information: the
//! store's projection splice publishes the same bytes, and composes with sibling commits.

use crate::SgpServer;
use sace_engine::slice::MemberIndex;
use sace_engine::{CommitError, LanguageAdapter, ObjectStore};
use sace_model::ContainerId;
use std::collections::BTreeSet;

impl SgpServer {
    /// The tx overlay's projected text of `path` (container `cid`), or `None` when the
    /// adapter does not project exactly that one file.
    fn overlay_projection(
        &self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
        cid: &ContainerId,
        path: &str,
    ) -> Result<Option<String>, CommitError> {
        let seed = BTreeSet::from([cid.clone()]);
        let overlay = self.commit_engine.tx_overlay_closure(store, tx_id, &seed)?;
        let Ok(mut projected) = MemberIndex::new(&overlay).project(adapter, cid) else {
            return Ok(None);
        };
        if projected.files.len() != 1 {
            return Ok(None);
        }
        Ok(projected.files.remove(path))
    }

    /// Before staging an overwrite of `path`: whether the tx has not touched the file yet and
    /// the base file's bytes are exactly its projection (no native bytes to preserve).
    pub(super) fn base_is_projection_exact(
        &self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
        cid: &ContainerId,
        path: &str,
    ) -> Result<bool, CommitError> {
        let tx = self
            .commit_engine
            .active_tx(tx_id)
            .ok_or(CommitError::TxNotFound(tx_id))?;
        let untouched = !tx.staged_source_writes.contains_key(path)
            && !tx.container_writes.contains_key(cid)
            && !tx.deleted_containers.contains(cid)
            && !tx.order_touched.contains(cid)
            && tx.writes.values().all(|sv| &sv.container_id != cid);
        if !untouched || !store.has_source_revision(&tx.base_commit)? {
            return Ok(false);
        }
        let base_commit = tx.base_commit.clone();
        match self.overlay_projection(store, adapter, tx_id, cid, path)? {
            Some(text) => Ok(store.source_text_matches(&base_commit, path, &text)?),
            None => Ok(false),
        }
    }

    /// After staging: whether the staged overlay projects `path` to exactly `content`.
    pub(super) fn staged_projects_exactly(
        &self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
        cid: &ContainerId,
        path: &str,
        content: &str,
    ) -> Result<bool, CommitError> {
        Ok(self
            .overlay_projection(store, adapter, tx_id, cid, path)?
            .is_some_and(|text| text == content))
    }
}

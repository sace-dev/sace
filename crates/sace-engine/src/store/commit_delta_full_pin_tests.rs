use super::*;
use sace_model::{RefName, Snapshot, SnapshotId};

/// Wraps `MemoryStore` and implements `commit_delta` while inheriting the default
/// `ObjectStore::commit_delta_full` body (verifying that default releases `delta.pins.release`).
struct DefaultDeltaStore(MemoryStore);

impl ObjectStore for DefaultDeltaStore {
    fn put_snapshot(&mut self, snapshot: Snapshot) -> Result<SnapshotId, StoreError> {
        self.0.put_snapshot(snapshot)
    }
    fn get_snapshot(&self, id: &str) -> Result<Snapshot, StoreError> {
        self.0.get_snapshot(id)
    }
    fn has_snapshot(&self, id: &str) -> bool {
        self.0.has_snapshot(id)
    }
    fn put_commit(&mut self, commit: Commit) -> Result<CommitId, StoreError> {
        self.0.put_commit(commit)
    }
    fn get_commit(&self, id: &str) -> Result<Commit, StoreError> {
        self.0.get_commit(id)
    }
    fn get_ref(&self, name: &str) -> Result<CommitId, StoreError> {
        self.0.get_ref(name)
    }
    fn cas_ref(
        &mut self,
        name: &str,
        expected: Option<&str>,
        new_commit: CommitId,
    ) -> Result<(), StoreError> {
        self.0.cas_ref(name, expected, new_commit)
    }
    fn list_refs(&self) -> BTreeMap<RefName, CommitId> {
        self.0.list_refs()
    }
    fn ancestors(&self, commit_id: &str) -> Result<BTreeSet<CommitId>, StoreError> {
        self.0.ancestors(commit_id)
    }
    fn delete_ref(&mut self, name: &str) -> Result<CommitId, StoreError> {
        self.0.delete_ref(name)
    }
    fn pin_snapshot(&mut self, pin_id: &str, snapshot_id: SnapshotId) -> Result<(), StoreError> {
        self.0.pin_snapshot(pin_id, snapshot_id)
    }
    fn narrow_pin(&mut self, pin_id: &str, keep_snapshot: SnapshotId) -> Result<(), StoreError> {
        self.0.narrow_pin(pin_id, keep_snapshot)
    }
    fn unpin(&mut self, pin_id: &str) {
        self.0.unpin(pin_id);
    }
    fn gc_sweep(&mut self) -> usize {
        self.0.gc_sweep()
    }
    fn commit_delta(
        &mut self,
        ref_name: &str,
        expected_parent_commit: &str,
        _parent_snapshot_id: &str,
        _new_snapshot_id: SnapshotId,
        commit: Commit,
        _delta_symbols: &BTreeMap<SymbolId, SymbolVersion>,
        _delta_containers: &BTreeMap<ContainerId, Container>,
    ) -> Result<CommitId, StoreError> {
        let cid = self.0.put_commit(commit)?;
        self.0
            .cas_ref(ref_name, Some(expected_parent_commit), cid.clone())?;
        Ok(cid)
    }
}

#[test]
fn default_commit_delta_full_releases_own_pins_only_on_success() {
    let mut store = DefaultDeltaStore(MemoryStore::new());
    let root_snap = Snapshot::from_maps(BTreeMap::new(), BTreeMap::new());
    let root_snapshot_id = store.put_snapshot(root_snap).unwrap();
    let root_commit = Commit::new(
        vec![],
        root_snapshot_id.clone(),
        "agent-0",
        0,
        BTreeSet::new(),
    );
    let root_cid = store.put_commit(root_commit).unwrap();
    store.cas_ref("main", None, root_cid.clone()).unwrap();

    let next_snap = Snapshot::from_maps(BTreeMap::new(), BTreeMap::new());
    let next_commit = Commit::new(
        vec![root_cid.clone()],
        next_snap.snapshot_id.clone(),
        "agent-1",
        1,
        BTreeSet::new(),
    );
    let empty_syms = BTreeMap::new();
    let empty_ctrs = BTreeMap::new();
    let empty_del = BTreeSet::new();

    // Failed CAS must keep the committing tx's pin intact.
    store
        .pin_snapshot("tx:1", root_snapshot_id.clone())
        .unwrap();
    let pin = vec!["tx:1".to_string()];
    let err = store.commit_delta_full(DeltaCommit {
        ref_name: "main",
        expected_parent_commit: "wrong-parent",
        parent_snapshot_id: &root_snapshot_id,
        new_snapshot_id: &next_snap.snapshot_id,
        commit: &next_commit,
        delta_symbols: &empty_syms,
        delta_containers: &empty_ctrs,
        deleted_containers: &empty_del,
        pins: CommitPins::releasing(&pin),
    });
    assert!(err.is_err());
    assert!(store.0.pins.contains_key("tx:1"));

    // Landed commit must release delta.pins.release via the default commit_delta_full.
    let ok = store.commit_delta_full(DeltaCommit {
        ref_name: "main",
        expected_parent_commit: &root_cid,
        parent_snapshot_id: &root_snapshot_id,
        new_snapshot_id: &next_snap.snapshot_id,
        commit: &next_commit,
        delta_symbols: &empty_syms,
        delta_containers: &empty_ctrs,
        deleted_containers: &empty_del,
        pins: CommitPins::releasing(&pin),
    });
    assert!(ok.is_ok(), "{ok:?}");
    assert!(!store.0.pins.contains_key("tx:1"));
}

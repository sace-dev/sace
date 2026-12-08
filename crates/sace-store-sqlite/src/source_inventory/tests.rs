use super::*;
use sace_engine::{CommitPins, ObjectStore};
use sace_model::{Commit, Snapshot};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;

fn input(path: &[u8], bytes: Vec<u8>, kind: SourceKind) -> SourceInput {
    SourceInput {
        path: path.to_vec(),
        kind,
        size: Some(bytes.len() as u64),
        status: SourceStatus::Indexed,
        reason: None,
        content: Some(Box::new(Cursor::new(bytes))),
    }
}

#[test]
fn exact_initial_source_bytes_are_deduplicated_and_limited() {
    let mut store = SqliteStore::open_in_memory(1).unwrap();
    let snapshot = Snapshot::from_maps(BTreeMap::new(), BTreeMap::new());
    let root = Commit::new(
        vec![],
        snapshot.snapshot_id.clone(),
        "test",
        0,
        BTreeSet::new(),
    );
    let mut raw = vec![0x91; CHUNK_BYTES + 4];
    raw[0] = 0;
    raw[1] = 0xe9;
    let kind = SourceKind::File { executable: false };
    let (_, commit) = store
        .bulk_initial_import_with_sources(
            snapshot,
            root,
            "main",
            [
                Ok(input(b"fixture.FIL", raw.clone(), kind)),
                Ok(input(b"fixture-copy.FIL", raw.clone(), kind)),
                Ok(input(
                    b"alias",
                    b"fixture.FIL".to_vec(),
                    SourceKind::Symlink,
                )),
            ],
        )
        .unwrap();

    assert_eq!(store.get_ref("main").unwrap(), commit);
    assert_eq!(
        store
            .read_source(&commit, b"fixture.FIL", u64::MAX)
            .unwrap(),
        raw
    );
    assert_eq!(
        store.read_source(&commit, b"alias", 100).unwrap(),
        b"fixture.FIL"
    );
    assert!(store.read_source(&commit, b"fixture.FIL", 100).is_err());
    let records = store.source_records(&commit).unwrap().unwrap();
    assert_eq!(records.len(), 3);
    assert_eq!(records[1].blob_id, records[2].blob_id);
    let chunks: i64 = store
        .conn()
        .query_row("SELECT count(*) FROM source_chunks", [], |row| row.get(0))
        .unwrap();
    assert_eq!(chunks, 3);
}

#[test]
fn native_delta_keeps_old_links_and_removal_and_failed_cas_leave_no_partial_revision() {
    let mut store = SqliteStore::open_in_memory(1).unwrap();
    let snapshot = Snapshot::from_maps(BTreeMap::new(), BTreeMap::new());
    let kind = SourceKind::File { executable: false };
    let root = Commit::new(
        vec![],
        snapshot.snapshot_id.clone(),
        "test",
        0,
        BTreeSet::new(),
    );
    let (old_snap, old_commit) = store
        .bulk_initial_import_with_sources(
            snapshot,
            root,
            "main",
            [
                Ok(input(b"alias", b"old.txt".to_vec(), SourceKind::Symlink)),
                Ok(input(b"old.txt", b"old".to_vec(), kind)),
            ],
        )
        .unwrap();
    let delta_commit = Commit::new(
        vec![old_commit.clone()],
        "next-snap".into(),
        "test",
        1,
        BTreeSet::new(),
    );
    let delta = DeltaCommit {
        ref_name: "main",
        expected_parent_commit: &old_commit,
        parent_snapshot_id: &old_snap,
        new_snapshot_id: "next-snap",
        commit: &delta_commit,
        delta_symbols: &BTreeMap::new(),
        delta_containers: &BTreeMap::new(),
        deleted_containers: &BTreeSet::new(),
        pins: CommitPins::NONE,
    };
    let broken = SourceInput {
        size: Some(10),
        ..input(b"alias", b"new.txt".to_vec(), SourceKind::Symlink)
    };
    assert!(
        store
            .commit_delta_with_sources(delta, [Ok(SourceChange::Upsert(broken))])
            .is_err()
    );
    assert_eq!(store.get_ref("main").unwrap(), old_commit);
    assert!(
        store
            .source_records(&delta_commit.commit_id)
            .unwrap()
            .is_none()
    );

    let next_commit = store
        .commit_delta_with_sources(
            delta,
            [
                Ok(SourceChange::Upsert(input(
                    b"alias",
                    b"new.txt".to_vec(),
                    SourceKind::Symlink,
                ))),
                Ok(SourceChange::Upsert(input(
                    b"new.txt",
                    b"new".to_vec(),
                    kind,
                ))),
                Ok(SourceChange::Remove(b"old.txt".to_vec())),
            ],
        )
        .unwrap();
    assert_eq!(store.get_ref("main").unwrap(), next_commit);
    assert_eq!(
        store.read_source(&old_commit, b"alias", 100).unwrap(),
        b"old.txt"
    );
    assert_eq!(
        store.read_source(&next_commit, b"alias", 100).unwrap(),
        b"new.txt"
    );
    assert_eq!(
        store.read_source(&old_commit, b"old.txt", 100).unwrap(),
        b"old"
    );
    assert!(store.read_source(&next_commit, b"old.txt", 100).is_err());
    assert_eq!(
        store
            .source_records(&next_commit)
            .unwrap()
            .unwrap()
            .iter()
            .map(|r| r.path.as_slice())
            .collect::<Vec<_>>(),
        vec![b"alias".as_slice(), b"new.txt".as_slice()]
    );
    assert!(matches!(
        store.commit_delta_with_sources(delta, []),
        Err(StoreError::CasFailed { .. })
    ));
    assert_eq!(store.get_ref("main").unwrap(), next_commit);
}

#[test]
fn corrupt_initial_source_read_leaves_no_published_graph() {
    let mut store = SqliteStore::open_in_memory(1).unwrap();
    let snapshot = Snapshot::from_maps(BTreeMap::new(), BTreeMap::new());
    let root = Commit::new(
        vec![],
        snapshot.snapshot_id.clone(),
        "test",
        0,
        BTreeSet::new(),
    );
    let bad = SourceInput {
        size: Some(700),
        ..input(
            b"changed.txt",
            b"different length".to_vec(),
            SourceKind::File { executable: false },
        )
    };
    assert!(
        store
            .bulk_initial_import_with_sources(snapshot, root, "main", [Ok(bad)])
            .is_err()
    );
    assert!(store.get_ref("main").is_err());
    assert!(store.is_empty_for_initial_import().unwrap());
}

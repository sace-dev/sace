//! Seeded source publication failures, stale writers, and historical reads after reopen.

use sace_engine::{CommitPins, DeltaCommit, ObjectStore};
use sace_model::{Commit, Snapshot};
use sace_sim::SplitMix64;
use sace_store_sqlite::SqliteStore;
use sace_store_sqlite::source_inventory::{SourceChange, SourceInput, SourceKind, SourceStatus};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Cursor, Read};

const PATH: &[u8] = b"source";

struct FailingRead {
    prefix: Cursor<Vec<u8>>,
}

impl Read for FailingRead {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let read = self.prefix.read(out)?;
        if read == 0 {
            Err(io::Error::other("injected source read failure"))
        } else {
            Ok(read)
        }
    }
}

fn source(blob: impl Read + 'static, len: usize) -> SourceInput {
    SourceInput {
        path: PATH.to_vec(),
        kind: SourceKind::File { executable: false },
        size: Some(len as u64),
        status: SourceStatus::Opaque,
        reason: None,
        content: Some(Box::new(blob)),
    }
}

#[test]
fn seeded_interrupted_and_stale_source_publications_preserve_history() {
    let scratch = sace_host::ScratchDir::new("source-inventory-dst").unwrap();
    for seed in 0..8 {
        let path = scratch.path().join(format!("{seed}.sace.db"));
        let mut rng = SplitMix64::new(seed);
        let original = rng.next_u64().to_le_bytes().to_vec();
        let mut store = SqliteStore::open(&path, 0).unwrap();
        let snapshot = Snapshot::from_maps(BTreeMap::new(), BTreeMap::new());
        let root = Commit::new(
            vec![],
            snapshot.snapshot_id.clone(),
            "source-dst",
            0,
            BTreeSet::new(),
        );
        store
            .bulk_initial_import_with_sources(
                snapshot,
                root.clone(),
                "main",
                [Ok(source(Cursor::new(original.clone()), original.len()))],
            )
            .unwrap();
        let mut history = vec![(root, original)];
        for attempt in 0..12 {
            let mode = rng.next_u64() % 3;
            let expected = if mode == 2 && history.len() > 1 {
                &history[history.len() - 2].0
            } else {
                &history.last().unwrap().0
            };
            let blob = rng.next_u64().to_le_bytes().to_vec();
            let next = Commit::new(
                vec![expected.commit_id.clone()],
                format!("source-dst-{seed}-{attempt}"),
                "source-dst",
                expected.seq + 1,
                BTreeSet::new(),
            );
            let delta = DeltaCommit {
                ref_name: "main",
                expected_parent_commit: &expected.commit_id,
                parent_snapshot_id: &expected.snapshot_id,
                new_snapshot_id: &next.snapshot_id,
                commit: &next,
                delta_symbols: &BTreeMap::new(),
                delta_containers: &BTreeMap::new(),
                deleted_containers: &BTreeSet::new(),
                pins: CommitPins::NONE,
            };
            let content = if mode == 1 {
                let prefix = usize::try_from(rng.next_u64() % 8).unwrap();
                source(
                    FailingRead {
                        prefix: Cursor::new(blob[..prefix].to_vec()),
                    },
                    blob.len(),
                )
            } else {
                source(Cursor::new(blob.clone()), blob.len())
            };
            let result =
                store.commit_delta_with_sources(delta, [Ok(SourceChange::Upsert(content))]);
            drop(store);
            store = SqliteStore::open(&path, 0).unwrap();
            if mode == 1 || (mode == 2 && history.len() > 1) {
                assert!(result.is_err(), "seed {seed}, attempt {attempt}");
                assert!(store.source_records(&next.commit_id).unwrap().is_none());
                assert!(store.get_commit(&next.commit_id).is_err());
                assert!(!store.has_snapshot(&next.snapshot_id));
            } else {
                assert_eq!(result.unwrap(), next.commit_id);
                history.push((next, blob));
            }

            assert_eq!(
                store.get_ref("main").unwrap(),
                history.last().unwrap().0.commit_id
            );
            for (commit, blob) in &history {
                assert_eq!(
                    store.read_source(&commit.commit_id, PATH, 8).unwrap(),
                    *blob
                );
            }
        }
    }
}

//! `commits_with_prefix` is an indexed range scan that also finds commits no ref reaches.

use sace_engine::ObjectStore;
use sace_model::{Commit, Snapshot};
use sace_store_sqlite::SqliteStore;
use std::collections::{BTreeMap, BTreeSet};

#[test]
fn commits_are_found_by_prefix_in_id_order() -> Result<(), Box<dyn std::error::Error>> {
    let mut store = SqliteStore::open_in_memory(4)?;
    let snapshot = store.put_snapshot(Snapshot::from_maps(BTreeMap::new(), BTreeMap::new()))?;
    let mut ids = BTreeSet::new();
    for index in 0..40 {
        let agent = format!("agent-{index}");
        let commit = Commit::new(Vec::new(), snapshot.clone(), agent, 0, BTreeSet::new());
        ids.insert(store.put_commit(commit)?);
    }
    for id in &ids {
        assert_eq!(
            store.commits_with_prefix(&id[..12], 5)?,
            std::slice::from_ref(id)
        );
        let first = &id[..1];
        let expected: Vec<String> = ids
            .iter()
            .filter(|other| other.starts_with(first))
            .take(3)
            .cloned()
            .collect();
        assert_eq!(store.commits_with_prefix(first, 3)?, expected);
    }
    assert!(store.commits_with_prefix("zz", 3)?.is_empty());
    Ok(())
}

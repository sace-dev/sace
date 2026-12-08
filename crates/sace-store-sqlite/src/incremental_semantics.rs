//! Immutable sparse cache of adapter-specific resolver facts.

use crate::{SqliteStore, backend, codec};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use sace_engine::StoreError;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const DDL: &str = "
CREATE TABLE IF NOT EXISTS incremental_semantics_roots(
    source TEXT NOT NULL,
    adapter TEXT NOT NULL,
    parent TEXT,
    PRIMARY KEY(source, adapter)
) WITHOUT ROWID;

CREATE TABLE IF NOT EXISTS incremental_semantics_entries(
    source TEXT NOT NULL,
    adapter TEXT NOT NULL,
    path TEXT NOT NULL,
    payload BLOB,
    encoding INTEGER NOT NULL DEFAULT 0 CHECK(encoding IN (0, 1)),
    PRIMARY KEY(source, adapter, path),
    FOREIGN KEY(source, adapter) REFERENCES incremental_semantics_roots(source, adapter)
        ON DELETE CASCADE
) WITHOUT ROWID;
";

type Facts = BTreeMap<String, Vec<u8>>;

const RAW: i64 = 0;
const ZSTD: i64 = 1;

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub(crate) enum ExistingFacts {
    VerifyBytes,
    KeepEquivalent,
}

impl SqliteStore {
    pub(crate) fn os_load_incremental_semantics(
        &self,
        source: &str,
        adapter: &str,
    ) -> Result<Option<Facts>, StoreError> {
        let mut conn = self.read_conn();
        conn.pin_transaction()?;
        load(&conn, source, adapter)
    }

    pub(crate) fn os_record_incremental_semantics(
        &mut self,
        source: &str,
        adapter: &str,
        entries: &Facts,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend)?;
        if let Some(existing) = load(&tx, source, adapter)? {
            return if existing == *entries {
                Ok(())
            } else {
                Err(conflict(source, adapter))
            };
        }
        insert_root(&tx, source, adapter, None)?;
        insert_entries(
            &tx,
            source,
            adapter,
            entries
                .iter()
                .map(|(path, bytes)| (path.as_str(), Some(bytes.as_slice()))),
        )?;
        tx.commit().map_err(backend)
    }

    pub(crate) fn os_record_incremental_semantics_delta(
        &mut self,
        source: &str,
        parent: &str,
        adapter: &str,
        entries: &BTreeMap<String, Option<Vec<u8>>>,
        existing: ExistingFacts,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend)?;
        if find_root(&tx, parent, adapter)?.is_none() {
            return Err(StoreError::Backend(format!(
                "analysis facts missing for {adapter} at {parent}"
            )));
        }
        if existing == ExistingFacts::KeepEquivalent && find_root(&tx, source, adapter)?.is_some() {
            return Ok(());
        }
        if let Some(existing) = load(&tx, source, adapter)? {
            let Some(mut proposed) = load(&tx, parent, adapter)? else {
                return Err(conflict(source, adapter));
            };
            for (path, payload) in entries {
                if let Some(payload) = payload {
                    proposed.insert(path.clone(), payload.clone());
                } else {
                    proposed.remove(path);
                }
            }
            return if existing == proposed {
                Ok(())
            } else {
                Err(conflict(source, adapter))
            };
        }
        insert_root(&tx, source, adapter, Some(parent))?;
        insert_entries(
            &tx,
            source,
            adapter,
            entries
                .iter()
                .map(|(path, bytes)| (path.as_str(), bytes.as_deref())),
        )?;
        tx.commit().map_err(backend)
    }

    pub(crate) fn os_inherit_incremental_semantics(
        &mut self,
        source: &str,
        parent: &str,
    ) -> Result<(), StoreError> {
        // An empty overlay carries exactly its parent's entries. Skip that alias so a
        // sequence of source-only changes does not grow the lookup depth.
        self.conn()
            .execute(
                "INSERT INTO incremental_semantics_roots(source, adapter, parent)
                 SELECT ?1, prior.adapter, CASE WHEN prior.parent IS NOT NULL AND NOT EXISTS (
                     SELECT 1 FROM incremental_semantics_entries e
                     WHERE e.source = prior.source AND e.adapter = prior.adapter
                 ) THEN prior.parent ELSE prior.source END
                 FROM incremental_semantics_roots prior WHERE prior.source = ?2
                 ON CONFLICT(source, adapter) DO NOTHING",
                params![source, parent],
            )
            .map_err(backend)?;
        Ok(())
    }
}

fn conflict(source: &str, adapter: &str) -> StoreError {
    StoreError::Backend(format!(
        "conflicting analysis facts for {adapter} at {source}"
    ))
}

#[derive(Debug, PartialEq, Eq)]
struct FactsRoot {
    parent: Option<String>,
}

fn find_root(
    conn: &Connection,
    source: &str,
    adapter: &str,
) -> Result<Option<FactsRoot>, StoreError> {
    conn.prepare_cached(
        "SELECT parent FROM incremental_semantics_roots WHERE source = ?1 AND adapter = ?2",
    )
    .map_err(backend)?
    .query_row(params![source, adapter], |row| {
        Ok(FactsRoot {
            parent: row.get(0)?,
        })
    })
    .optional()
    .map_err(backend)
}

fn load(conn: &Connection, source: &str, adapter: &str) -> Result<Option<Facts>, StoreError> {
    let mut statement = conn.prepare_cached(
        "SELECT path, payload, encoding FROM incremental_semantics_entries WHERE source = ?1 AND adapter = ?2",
    ).map_err(backend)?;
    let mut current = source.to_owned();
    let mut visited = BTreeSet::new();
    let mut deleted = BTreeSet::new();
    let mut facts = BTreeMap::new();
    loop {
        let Some(root) = find_root(conn, &current, adapter)? else {
            return if visited.is_empty() {
                Ok(None)
            } else {
                Err(StoreError::Backend(
                    "analysis facts have a missing parent".into(),
                ))
            };
        };
        if !visited.insert(current.clone()) {
            return Err(StoreError::Backend(
                "cycle in analysis fact revisions".into(),
            ));
        }
        let mut rows = statement
            .query(params![current, adapter])
            .map_err(backend)?;
        while let Some(row) = rows.next().map_err(backend)? {
            let path: String = row.get(0).map_err(backend)?;
            if facts.contains_key(&path) || deleted.contains(&path) {
                continue;
            }
            let payload = row
                .get_ref(1)
                .map_err(backend)?
                .as_blob_or_null()
                .map_err(backend)?;
            let encoding = row.get(2).map_err(backend)?;
            let decoded = match (encoding, payload) {
                (RAW, Some(payload)) => payload.to_vec(),
                (ZSTD, Some(payload)) => codec::decompress_opaque(payload)?,
                (RAW, None) => {
                    deleted.insert(path);
                    continue;
                }
                _ => {
                    return Err(StoreError::Backend(format!(
                        "invalid analysis fact encoding {encoding} for {path}"
                    )));
                }
            };
            facts.insert(path, decoded);
        }
        let Some(parent) = root.parent else {
            break;
        };
        current = parent;
    }
    Ok(Some(facts))
}

fn insert_root(
    conn: &Connection,
    source: &str,
    adapter: &str,
    parent: Option<&str>,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO incremental_semantics_roots(source, adapter, parent) VALUES (?1, ?2, ?3)",
        params![source, adapter, parent],
    )
    .map_err(backend)?;
    Ok(())
}

fn insert_entries<'a>(
    conn: &Connection,
    source: &str,
    adapter: &str,
    entries: impl IntoIterator<Item = (&'a str, Option<&'a [u8]>)>,
) -> Result<(), StoreError> {
    let mut statement = conn.prepare_cached(
        "INSERT INTO incremental_semantics_entries(source, adapter, path, payload, encoding) VALUES (?1, ?2, ?3, ?4, ?5)",
    ).map_err(backend)?;
    for (path, payload) in entries {
        let compressed = payload.map(codec::compress_opaque).transpose()?.flatten();
        let (bytes, encoding) = compressed
            .as_deref()
            .map_or((payload, RAW), |frame| (Some(frame), ZSTD));
        statement
            .execute(params![source, adapter, path, bytes, encoding])
            .map_err(backend)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::SqliteStore;
    use sace_engine::{ObjectStore, StoreError};
    use std::collections::BTreeMap;

    #[test]
    fn opening_an_existing_v2_store_repairs_missing_semantic_cache_tables() -> Result<(), StoreError>
    {
        let store = SqliteStore::open_in_memory(4)?;
        let mut conn = store.conn();
        conn.execute_batch(
            "DROP TABLE incremental_semantics_entries; DROP TABLE incremental_semantics_roots;",
        )
        .map_err(crate::backend)?;
        let report = crate::migrations::ensure_schema_ready(&mut conn)?;
        assert!(report.repaired_additive_schema);
        drop(conn);
        assert!(
            store
                .load_incremental_semantics("unknown", "test")?
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn old_opaque_rows_and_compressed_facts_compare_as_exact_bytes() -> Result<(), StoreError> {
        let mut store = SqliteStore::open_in_memory(4)?;
        let old_payload = b"ZSTD raw bytes\0\xff".to_vec();
        let compressible = [0, 1, 2, 0xff].repeat(1_024);
        {
            let mut conn = store.conn();
            conn.execute_batch(
                "ALTER TABLE incremental_semantics_entries DROP COLUMN encoding;
                 INSERT INTO incremental_semantics_roots(source, adapter) VALUES ('old', 'test');",
            )
            .map_err(crate::backend)?;
            conn.execute(
                "INSERT INTO incremental_semantics_entries(source, adapter, path, payload)
                 VALUES ('old', 'test', 'old.ts', ?1)",
                [&old_payload],
            )
            .map_err(crate::backend)?;
            let report = crate::migrations::ensure_schema_ready(&mut conn)?;
            assert!(report.repaired_additive_schema);
        }

        let new_entries = BTreeMap::from([("new.ts".to_owned(), Some(compressible.clone()))]);
        store.record_incremental_semantics_delta("new", "old", "test", &new_entries)?;
        store.record_incremental_semantics_delta("new", "old", "test", &new_entries)?;
        assert_eq!(
            store.load_incremental_semantics("new", "test")?,
            Some(BTreeMap::from([
                ("new.ts".to_owned(), compressible.clone()),
                ("old.ts".to_owned(), old_payload),
            ])),
        );
        let (encoding, stored_len): (i64, i64) = store
            .conn()
            .query_row(
                "SELECT encoding, length(payload) FROM incremental_semantics_entries
                 WHERE source = 'new' AND adapter = 'test'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(crate::backend)?;
        assert_eq!(encoding, super::ZSTD);
        assert!(stored_len < crate::codec::sql_limit(compressible.len()));
        Ok(())
    }

    #[test]
    fn semantic_cache_overlays_are_sparse_immutable_and_atomic() -> Result<(), StoreError> {
        let mut store = SqliteStore::open_in_memory(4)?;
        let adapter = "semantic-test-v1";
        assert!(
            store
                .load_incremental_semantics("first", adapter)?
                .is_none()
        );
        let first = BTreeMap::from([
            ("a.ts".to_owned(), vec![1]),
            ("b.ts".to_owned(), vec![2, 0xff]),
            ("c.ts".to_owned(), vec![3]),
        ]);
        store.record_incremental_semantics("first", adapter, &first)?;
        let edits = BTreeMap::from([
            ("a.ts".to_owned(), None),
            ("b.ts".to_owned(), Some(vec![4])),
        ]);
        store.record_incremental_semantics_delta("second", "first", adapter, &edits)?;
        store.record_incremental_semantics_delta("second", "first", adapter, &edits)?;
        let second = BTreeMap::from([("b.ts".to_owned(), vec![4]), ("c.ts".to_owned(), vec![3])]);
        assert_eq!(
            store.load_incremental_semantics("first", adapter)?,
            Some(first)
        );
        assert_eq!(
            store.load_incremental_semantics("second", adapter)?,
            Some(second.clone())
        );
        assert!(
            store
                .load_incremental_semantics("second", "semantic-test-v2")?
                .is_none()
        );
        let rows: u32 = store
            .conn()
            .query_row(
                "SELECT count(*) FROM incremental_semantics_entries WHERE source = 'second'",
                [],
                |row| row.get(0),
            )
            .map_err(crate::backend)?;
        assert_eq!(rows, 2);
        assert!(
            store
                .record_incremental_semantics("second", adapter, &BTreeMap::new())
                .is_err()
        );
        assert_eq!(
            store.load_incremental_semantics("second", adapter)?,
            Some(second)
        );

        store
            .conn()
            .execute_batch(
                "CREATE TRIGGER fail_fact BEFORE INSERT ON incremental_semantics_entries
             WHEN NEW.path = 'z.ts' BEGIN SELECT RAISE(ABORT, 'fact failure'); END;",
            )
            .map_err(crate::backend)?;
        let edits = BTreeMap::from([
            ("a.ts".to_owned(), Some(vec![1])),
            ("z.ts".to_owned(), Some(vec![5])),
        ]);
        assert!(
            store
                .record_incremental_semantics_delta("failed", "second", adapter, &edits)
                .is_err()
        );
        assert!(
            store
                .load_incremental_semantics("failed", adapter)?
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn equivalent_overlays_keep_first_representation_and_inherit_without_copying()
    -> Result<(), StoreError> {
        let mut store = SqliteStore::open_in_memory(4)?;
        let adapter = "semantic-test-v1";
        let first = BTreeMap::from([("a.ts".to_owned(), vec![1])]);
        let edits = BTreeMap::from([("a.ts".to_owned(), Some(vec![2]))]);
        let alternate = BTreeMap::from([("a.ts".to_owned(), Some(vec![3]))]);
        let second = BTreeMap::from([("a.ts".to_owned(), vec![2])]);
        store.record_incremental_semantics("first", adapter, &first)?;
        store.record_incremental_semantics_delta_if_missing("second", "first", adapter, &edits)?;
        assert!(
            store
                .record_incremental_semantics_delta("second", "first", adapter, &alternate)
                .is_err()
        );
        store.record_incremental_semantics_delta_if_missing(
            "second", "first", adapter, &alternate,
        )?;
        assert_eq!(
            store.load_incremental_semantics("second", adapter)?,
            Some(second.clone())
        );

        store.record_incremental_semantics("second", "empty", &BTreeMap::new())?;
        store.inherit_incremental_semantics("third", "second")?;
        store.inherit_incremental_semantics("fourth", "third")?;
        store.inherit_incremental_semantics("fourth", "first")?;
        assert_eq!(
            store.load_incremental_semantics("fourth", adapter)?,
            Some(second)
        );
        assert_eq!(
            store.load_incremental_semantics("fourth", "empty")?,
            Some(BTreeMap::new())
        );
        assert_eq!(
            super::find_root(&store.conn(), "fourth", adapter)?,
            Some(super::FactsRoot {
                parent: Some("second".into())
            })
        );
        Ok(())
    }
}

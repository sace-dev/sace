//! Stream a snapshot's canonical roots without loading its symbol or container blobs.

use super::has_legacy_manifest;
use crate::codec::{CTR_TOMBSTONE, MASK_CTR, codec_err};
use crate::{HeadIdx, MASK_SYM, SqliteStore, backend};
use rusqlite::{CachedStatement, Connection, Rows, params};
use sace_engine::StoreError;
use sace_engine::store::SnapshotDelta;
use sace_model::{SnapshotId, snapshot_id_from_roots};
use std::cmp::Reverse;
use std::collections::BinaryHeap;

struct RootQueries {
    head: &'static str,
    unmasked: &'static str,
    base: &'static str,
    delta: &'static str,
    mask_kind: i64,
}

const SYMBOLS: RootQueries = RootQueries {
    head: "SELECT symbol_id, version_hash FROM head_symbols
           WHERE ref_name = ?1 ORDER BY symbol_id",
    unmasked: "SELECT s.symbol_id, s.version_hash FROM head_symbols s
               WHERE s.ref_name = ?1 AND NOT EXISTS (
                   SELECT 1 FROM head_overlay_masks m WHERE m.ov_key = ?2
                   AND m.kind = ?3 AND m.id = s.symbol_id
               ) ORDER BY s.symbol_id",
    base: "SELECT symbol_id, version_hash FROM snapshot_symbols
           WHERE snapshot_id = ?1 ORDER BY symbol_id",
    delta: "SELECT symbol_id, version_hash FROM snapshot_sym_deltas
            WHERE snapshot_id = ?1 ORDER BY symbol_id",
    mask_kind: MASK_SYM,
};

const CONTAINERS: RootQueries = RootQueries {
    head: "SELECT container_id, container_hash FROM head_containers
           WHERE ref_name = ?1 ORDER BY container_id",
    unmasked: "SELECT c.container_id, c.container_hash FROM head_containers c
               WHERE c.ref_name = ?1 AND NOT EXISTS (
                   SELECT 1 FROM head_overlay_masks m WHERE m.ov_key = ?2
                   AND m.kind = ?3 AND m.id = c.container_id
               ) ORDER BY c.container_id",
    base: "SELECT container_id, container_hash FROM snapshot_containers
           WHERE snapshot_id = ?1 ORDER BY container_id",
    delta: "SELECT container_id, container_hash FROM snapshot_ctr_deltas
            WHERE snapshot_id = ?1 ORDER BY container_id",
    mask_kind: MASK_CTR,
};

type Root = (String, Option<String>);
type RootStream<'a> = Box<dyn Iterator<Item = Result<Root, StoreError>> + 'a>;
type PendingRoots = BinaryHeap<Reverse<(String, usize, Option<String>)>>;

enum SnapshotRead<'a> {
    Index(HeadIdx),
    History(&'a [SnapshotId]),
}

impl SqliteStore {
    pub(crate) fn os_snapshot_id_with_delta(
        &self,
        snapshot_id: &str,
        delta: &SnapshotDelta,
    ) -> Result<SnapshotId, StoreError> {
        let mut conn = self.read_conn();
        conn.pin_transaction()?;

        let chain;
        let read = if let Some(index) = Self::head_idx(&conn, snapshot_id)? {
            SnapshotRead::Index(index)
        } else {
            chain = Self::delta_chain(&conn, snapshot_id)?;
            if has_legacy_manifest(&conn, &chain)? {
                return legacy_digest(&conn, &chain, delta);
            }
            SnapshotRead::History(&chain)
        };
        let mut symbol_queries = root_statements(&conn, &read, &SYMBOLS)?;
        let mut container_queries = root_statements(&conn, &read, &CONTAINERS)?;
        let mut symbols = vec![incoming_symbols(delta)];
        let mut containers = incoming_containers(delta);
        symbols.extend(read_roots(&read, &SYMBOLS, &mut symbol_queries)?);
        containers.extend(read_roots(&read, &CONTAINERS, &mut container_queries)?);
        digest(symbols, containers)
    }
}

fn incoming_symbols(delta: &SnapshotDelta) -> RootStream<'_> {
    Box::new(
        delta
            .symbols
            .iter()
            .map(|(id, sv)| Ok((id.clone(), Some(sv.version_hash.clone())))),
    )
}

fn incoming_containers(delta: &SnapshotDelta) -> Vec<RootStream<'_>> {
    vec![
        Box::new(
            delta
                .containers
                .iter()
                .map(|(id, ctr)| Ok((id.clone(), Some(ctr.container_hash.clone())))),
        ),
        Box::new(
            delta
                .deleted_containers
                .iter()
                .map(|id| Ok((id.clone(), None))),
        ),
    ]
}

fn root_statements<'conn>(
    conn: &'conn Connection,
    read: &SnapshotRead<'_>,
    queries: &RootQueries,
) -> Result<Vec<CachedStatement<'conn>>, StoreError> {
    let sql: Vec<_> = match read {
        SnapshotRead::Index(index) if index.ov.is_some() => vec![queries.head, queries.unmasked],
        SnapshotRead::Index(_) => vec![queries.head],
        SnapshotRead::History(chain) => (0..chain.len())
            .map(|pos| {
                if pos + 1 == chain.len() {
                    queries.base
                } else {
                    queries.delta
                }
            })
            .collect(),
    };
    sql.into_iter()
        .map(|query| conn.prepare_cached(query).map_err(backend))
        .collect()
}

fn read_roots<'stmt>(
    read: &SnapshotRead<'_>,
    queries: &RootQueries,
    statements: &'stmt mut [CachedStatement<'_>],
) -> Result<Vec<RootStream<'stmt>>, StoreError> {
    let mut sources = Vec::with_capacity(statements.len());
    let is_symbol = queries.mask_kind == MASK_SYM;
    match read {
        SnapshotRead::Index(index) => {
            let mut statements = statements.iter_mut();
            if let Some(first) = statements.next() {
                let key = index.ov.as_deref().unwrap_or(&index.key);
                sources.push(roots(
                    first.query([key]).map_err(backend)?,
                    is_symbol,
                    false,
                ));
            }
            if let (Some(second), Some(overlay)) = (statements.next(), &index.ov) {
                let rows = second
                    .query(params![index.key, overlay, queries.mask_kind])
                    .map_err(backend)?;
                sources.push(roots(rows, is_symbol, false));
            }
        }
        SnapshotRead::History(chain) => {
            for (pos, (stmt, id)) in statements.iter_mut().zip(*chain).enumerate() {
                let delta_layer = pos + 1 != chain.len();
                sources.push(roots(
                    stmt.query([id]).map_err(backend)?,
                    is_symbol,
                    delta_layer,
                ));
            }
        }
    }
    Ok(sources)
}

fn roots(mut rows: Rows<'_>, is_symbol: bool, delta_layer: bool) -> RootStream<'_> {
    Box::new(std::iter::from_fn(move || match rows.next() {
        Err(error) => Some(Err(backend(error))),
        Ok(None) => None,
        Ok(Some(row)) => Some(
            (|| -> rusqlite::Result<_> {
                let id = row.get(0)?;
                let key: String = row.get(1)?;
                let hash = if is_symbol {
                    let mut key = key;
                    key.truncate(SqliteStore::semantic_version_hash(&key).len());
                    Some(key)
                } else {
                    (!delta_layer || key != CTR_TOMBSTONE).then_some(key)
                };
                Ok((id, hash))
            })()
            .map_err(backend),
        ),
    }))
}

fn legacy_digest(
    conn: &Connection,
    chain: &[SnapshotId],
    delta: &SnapshotDelta,
) -> Result<SnapshotId, StoreError> {
    let order: Vec<&str> = chain.iter().rev().map(String::as_str).collect();
    let (old_symbols, old_containers) = SqliteStore::manifest_from_index(conn, &order)?;
    let symbols: Vec<RootStream<'_>> = vec![
        incoming_symbols(delta),
        Box::new(old_symbols.into_iter().map(|(id, key)| {
            Ok((
                id,
                Some(SqliteStore::semantic_version_hash(&key).to_owned()),
            ))
        })),
    ];
    let mut containers = incoming_containers(delta);
    containers.push(Box::new(
        old_containers
            .into_iter()
            .map(|(id, hash)| Ok((id, Some(hash)))),
    ));
    digest(symbols, containers)
}

fn digest(
    symbols: Vec<RootStream<'_>>,
    containers: Vec<RootStream<'_>>,
) -> Result<SnapshotId, StoreError> {
    snapshot_id_from_roots(merge_roots(symbols)?, merge_roots(containers)?, codec_err)
}

/// Merge ordered root streams with one pending row per layer. An earlier source shadows later
/// ones, even when the earlier source's record is a container deletion.
fn merge_roots(
    mut sources: Vec<RootStream<'_>>,
) -> Result<impl Iterator<Item = Result<(String, String), StoreError>> + '_, StoreError> {
    let mut pending = BinaryHeap::new();
    for (priority, source) in sources.iter_mut().enumerate() {
        refill(&mut pending, source, priority)?;
    }
    Ok(std::iter::from_fn(move || {
        loop {
            let Reverse((id, priority, hash)) = pending.pop()?;
            if let Err(err) = refill(&mut pending, &mut sources[priority], priority) {
                return Some(Err(err));
            }
            while pending
                .peek()
                .is_some_and(|Reverse((next, _, _))| next == &id)
            {
                if let Some(Reverse((_, other, _))) = pending.pop()
                    && let Err(err) = refill(&mut pending, &mut sources[other], other)
                {
                    return Some(Err(err));
                }
            }
            if let Some(hash) = hash {
                return Some(Ok((id, hash)));
            }
        }
    }))
}

fn refill(
    pending: &mut PendingRoots,
    source: &mut RootStream<'_>,
    priority: usize,
) -> Result<(), StoreError> {
    if let Some(root) = source.next() {
        let (id, hash) = root?;
        pending.push(Reverse((id, priority, hash)));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::SqliteStore;
    use sace_engine::store::SnapshotDelta;
    use sace_engine::store::commit_snapshot_onto;
    use sace_engine::{ObjectStore, StoreError};
    use sace_model::{Commit, Container, Contract, Snapshot, SymbolVersion};
    use std::collections::{BTreeMap, BTreeSet};

    fn symbol(id: &str, container_id: &str) -> SymbolVersion {
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "text".into(),
            kind: "text".into(),
            display_name: id.into(),
            namespace: "value".into(),
            container_id: container_id.into(),
            parent_id: None,
            visibility: String::new(),
            body: "some text".into(),
            doc: String::new(),
            contract: Contract::new("text", ""),
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        sv
    }

    fn assert_symbol_visit(store: &SqliteStore, snapshot: &Snapshot) -> Result<(), StoreError> {
        let mut visited = Vec::new();
        store.visit_live_snapshot_symbols(&snapshot.snapshot_id, &mut |symbol| {
            visited.push(symbol);
        })?;
        let expected: Vec<_> = snapshot
            .live_symbols()
            .map(|(_, symbol)| symbol.clone())
            .collect();
        assert_eq!(visited, expected);
        Ok(())
    }

    #[test]
    fn ordered_symbol_visit_preserves_records_across_bounded_decode_batches()
    -> Result<(), StoreError> {
        let mut store = SqliteStore::open_in_memory(8)?;
        let mut container = Container::new("file", "text", "file", "file.txt", false);
        let mut symbols = BTreeMap::new();
        for index in 0..4_211 {
            let id = format!("symbol-{index:04}");
            let mut version = symbol(&id, "file");
            version.body = format!("{index} {}", "payload ".repeat(250));
            version.rehash();
            container.members.push(id.clone());
            symbols.insert(id, version);
        }
        container.rehash();
        let snapshot = Snapshot::from_maps(
            symbols,
            BTreeMap::from([(container.container_id.clone(), container)]),
        );
        store.ensure_root(snapshot.clone(), "main")?;
        store.cache().clear();
        assert_symbol_visit(&store, &snapshot)?;
        assert_eq!(store.stats().ram_cache_entries, 0);
        Ok(())
    }

    #[test]
    fn digest_matches_full_snapshot_on_materialized_overlay_and_historical_reads()
    -> Result<(), StoreError> {
        let mut store = SqliteStore::open_in_memory(8)?;
        let dead_id = "a\r\"";
        let changed_id = "vérité🙂";
        let untouched_id = "constant";
        let mut left = Container::new("root-a", "text", "file", "a", false);
        left.members.push(dead_id.to_owned());
        left.rehash();
        let mut right = Container::new("root-z", "text", "file", "z", false);
        right
            .members
            .extend([changed_id.to_owned(), untouched_id.to_owned()]);
        right.rehash();
        let mut dead = symbol(dead_id, "root-a");
        let mut changed = symbol(changed_id, "root-z");
        let base = Snapshot::from_maps(
            BTreeMap::from([
                (dead_id.to_owned(), dead.clone()),
                (changed_id.to_owned(), changed.clone()),
                (untouched_id.to_owned(), symbol(untouched_id, "root-z")),
            ]),
            BTreeMap::from([("root-a".to_owned(), left), ("root-z".to_owned(), right)]),
        );
        let root = store.ensure_root(base.clone(), "main")?;
        store.cache().clear();
        assert_symbol_visit(&store, &base)?;
        assert_eq!(store.stats().ram_cache_entries, 0);
        let parent = store.get_commit(&root)?;
        store.cas_ref("topic", None, root)?;
        dead.alive = false;
        dead.rehash();
        // A metadata-only rewrite exercises the stored "~..." version-key suffix.
        changed.source_line = Some(47);
        let mut next = base.clone();
        next.containers.remove("root-a");
        next.symbols.insert(dead_id.to_owned(), dead.clone());
        next.symbols.insert(changed_id.to_owned(), changed.clone());
        next.compute_id();
        let delta = SnapshotDelta {
            containers: BTreeMap::new(),
            deleted_containers: BTreeSet::from(["root-a".to_string()]),
            symbols: BTreeMap::from([
                (dead_id.to_string(), dead),
                (changed_id.to_string(), changed),
            ]),
        };
        assert_eq!(
            store.snapshot_id_with_delta(&base.snapshot_id, &delta)?,
            next.snapshot_id
        );

        let id = next.snapshot_id.clone();
        let commit = Commit::new(
            vec![parent.commit_id.clone()],
            id.clone(),
            "test",
            1,
            delta.symbols.keys().cloned().collect(),
        );
        commit_snapshot_onto(
            &mut store,
            "topic",
            Some((&parent, &base)),
            next.clone(),
            commit,
        )?;
        assert!(
            SqliteStore::head_idx(&store.read_conn(), &id)?.is_some_and(|idx| idx.ov.is_some())
        );
        assert_eq!(
            store.snapshot_id_with_delta(&id, &SnapshotDelta::default())?,
            id
        );
        assert_symbol_visit(&store, &next)?;
        assert_eq!(store.stats().ram_cache_entries, 0);

        // Once the branch is gone the pinned snapshot must be read from its delta chain.
        store.delete_ref("topic")?;
        store.pin_snapshot("test", id.clone())?;
        assert!(!store.has_head_index(&id)?);
        store.cache().clear();
        assert_eq!(
            store.snapshot_id_with_delta(&id, &SnapshotDelta::default())?,
            id
        );
        assert_symbol_visit(&store, &next)?;
        store.cache().clear();

        let new_symbol = symbol("β", "root-z");
        let mut expected = next;
        expected.symbols.insert("β".to_owned(), new_symbol.clone());
        expected.compute_id();
        let addition = SnapshotDelta {
            symbols: BTreeMap::from([("β".to_owned(), new_symbol)]),
            ..SnapshotDelta::default()
        };
        assert_eq!(
            store.snapshot_id_with_delta(&id, &addition)?,
            expected.snapshot_id
        );
        assert_eq!(store.stats().ram_cache_entries, 0);
        assert!(matches!(
            store.snapshot_id_with_delta("missing", &addition),
            Err(StoreError::SnapshotNotFound(_))
        ));
        Ok(())
    }

    #[test]
    fn legacy_manifest_roots_remain_addressable() -> Result<(), StoreError> {
        use crate::{backend, codec_err};
        use rusqlite::params;

        let id = "legacy_symbol";
        let sv = symbol(id, "legacy_container");
        let manifest =
            serde_json::to_string(&BTreeMap::from([(id, &sv.version_hash)])).map_err(codec_err)?;
        let base = Snapshot::from_maps(BTreeMap::from([(id.to_owned(), sv)]), BTreeMap::new());
        let mut store = SqliteStore::open_in_memory(0)?;
        store.put_snapshot(base.clone())?;
        {
            let conn = store.conn();
            conn.execute(
                "UPDATE snapshots SET sym_hashes = ?2 WHERE snapshot_id = ?1",
                params![base.snapshot_id, manifest],
            )
            .map_err(backend)?;
            conn.execute(
                "DELETE FROM snapshot_symbols WHERE snapshot_id = ?1",
                params![base.snapshot_id],
            )
            .map_err(backend)?;
        }
        assert_eq!(
            store.snapshot_id_with_delta(&base.snapshot_id, &SnapshotDelta::default())?,
            base.snapshot_id
        );
        Ok(())
    }

    #[test]
    fn empty_root_lists_have_the_canonical_snapshot_address() -> Result<(), StoreError> {
        let mut store = SqliteStore::open_in_memory(0)?;
        let mut empty = Snapshot::default();
        empty.compute_id();
        store.put_snapshot(empty.clone())?;
        assert_eq!(
            store.snapshot_id_with_delta(&empty.snapshot_id, &SnapshotDelta::default())?,
            empty.snapshot_id
        );
        Ok(())
    }
}

//! Indexed graph slices for importers processing many changed paths in a single revision.

use crate::codec::MASK_CTR;
use crate::{HeadIdx, MASK_SYM, SqliteStore, backend, decode_blob};
use rusqlite::{Connection, Row, params};
use sace_engine::{ObjectStore, StoreError, store::symbol_name_keys};
use sace_model::{ContainerId, EdgeKind, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

const BATCH_SIZE: usize = 256;

const CONTAINER_IDS: &str = "
SELECT c.path_meta, c.container_id
FROM json_each(?2) AS key
CROSS JOIN head_containers c INDEXED BY idx_hc_path
    ON c.ref_name = ?1 AND c.path_meta = key.value
WHERE NOT EXISTS(
    SELECT 1 FROM head_overlay_masks m WHERE m.ov_key = ?3 AND m.kind = ?4 AND m.id = c.container_id
)";

const REVERSE_CALLING_CONTAINERS: &str = "
SELECT s.container_id
FROM json_each(?2) AS key
CROSS JOIN head_edges e INDEXED BY idx_he_rev
    ON e.ref_name = ?1 AND e.to_id = key.value
CROSS JOIN head_symbols s
    ON s.ref_name = e.ref_name AND s.symbol_id = e.from_id AND s.alive = 1
WHERE NOT EXISTS(
    SELECT 1 FROM head_overlay_masks m WHERE m.ov_key = ?3 AND m.kind = ?4 AND m.id = s.symbol_id
)";

const CONTAINER_PAYLOADS: &str = "
SELECT c.container_id, b.payload
FROM json_each(?2) AS key
CROSS JOIN head_containers c
    ON c.ref_name = ?1 AND c.container_id = key.value
LEFT JOIN container_blobs b ON b.container_hash = c.container_hash
WHERE NOT EXISTS(
    SELECT 1 FROM head_overlay_masks m WHERE m.ov_key = ?3 AND m.kind = ?4 AND m.id = c.container_id
)";

const MEMBER_PAYLOADS: &str = "
SELECT s.symbol_id, b.payload
FROM json_each(?2) AS key
CROSS JOIN head_symbols s INDEXED BY idx_hs_ctr
    ON s.ref_name = ?1 AND s.container_id = key.value AND s.alive = 1
LEFT JOIN symbol_blobs b ON b.version_hash = s.version_hash
WHERE NOT EXISTS(
    SELECT 1 FROM head_overlay_masks m WHERE m.ov_key = ?3 AND m.kind = ?4 AND m.id = s.symbol_id
)";

const SYMBOL_PAYLOADS: &str = "
SELECT s.symbol_id, s.version_hash, b.payload
FROM json_each(?2) AS key
CROSS JOIN head_symbols s
    ON s.ref_name = ?1 AND s.symbol_id = key.value
LEFT JOIN symbol_blobs b ON b.version_hash = s.version_hash
WHERE NOT EXISTS(
    SELECT 1 FROM head_overlay_masks m WHERE m.ov_key = ?3 AND m.kind = ?4 AND m.id = s.symbol_id
)";

const EXACT_NAMES: &str = "
SELECT s.symbol_id, s.display_name, s.container_id
FROM json_each(?2) AS key
CROSS JOIN head_symbols s INDEXED BY idx_hs_name
    ON s.ref_name = ?1 AND s.alive = 1 AND s.display_name = key.value COLLATE NOCASE
WHERE NOT EXISTS(
    SELECT 1 FROM head_overlay_masks m WHERE m.ov_key = ?3 AND m.kind = ?4 AND m.id = s.symbol_id
)";

// JSON quoting keeps quotes and control characters in the name intact when splitting it.
macro_rules! last_segment {
    ($delimiter:literal) => {
        concat!(
            "json_extract('[' || replace(json_quote(display_name), '",
            $delimiter,
            "', '\",\"') || ']', '$[#-1]')"
        )
    };
}

macro_rules! qualified_names {
    ($index:literal, $delimiter:literal, $key:expr) => {
        (
            concat!(
                "CREATE INDEX IF NOT EXISTS ", $index, "\n",
                "ON head_symbols(ref_name, ", $key, ")\n",
                "WHERE alive = 1 AND instr(display_name, '", $delimiter, "') > 0;"
            ),
            concat!(
                "SELECT s.symbol_id, s.display_name, s.container_id\n",
                "FROM json_each(?2) AS key\n",
                "CROSS JOIN head_symbols s INDEXED BY ", $index, "\n",
                "    ON s.ref_name = ?1 AND ", $key, " = key.value\n",
                "WHERE s.alive = 1 AND instr(s.display_name, '", $delimiter, "') > 0\n",
                "AND NOT EXISTS(\n",
                "    SELECT 1 FROM head_overlay_masks m WHERE m.ov_key = ?3 AND m.kind = ?4 AND m.id = s.symbol_id\n",
                ")"
            )
        )
    };
}

const DOTTED_NAMES: (&str, &str) = qualified_names!("idx_hs_dot_name", ".", last_segment!("."));
// `replace` splits from the left. Removing a leading colon handles an odd-length run of colons.
const SCOPED_NAMES: (&str, &str) = qualified_names!(
    "idx_hs_scope_name",
    "::",
    concat!("ltrim(", last_segment!("::"), ", ':')")
);
pub(crate) const QUALIFIED_NAME_INDEXES: [&str; 2] = [DOTTED_NAMES.0, SCOPED_NAMES.0];

const MEMBER_NAMES: &str = "
SELECT s.symbol_id, s.display_name, s.container_id
FROM json_each(?2) AS key
CROSS JOIN head_symbols s INDEXED BY idx_hs_ctr
    ON s.ref_name = ?1 AND s.container_id = key.value AND s.alive = 1
WHERE NOT EXISTS(
    SELECT 1 FROM head_overlay_masks m WHERE m.ov_key = ?3 AND m.kind = ?4 AND m.id = s.symbol_id
)";

impl SqliteStore {
    pub(super) fn indexed_symbols_at(
        conn: &Connection,
        index: &HeadIdx,
        ids: &BTreeSet<SymbolId>,
    ) -> Result<BTreeMap<SymbolId, SymbolVersion>, StoreError> {
        let mut symbols = BTreeMap::new();
        indexed_batch(conn, index, ids, SYMBOL_PAYLOADS, MASK_SYM, |row| {
            let id = row.get(0).map_err(backend)?;
            let payload = row
                .get_ref(2)
                .map_err(backend)?
                .as_blob_or_null()
                .map_err(backend)?;
            let Some(payload) = payload else {
                let hash: String = row.get(1).map_err(backend)?;
                return Err(StoreError::SnapshotNotFound(format!(
                    "missing symbol blob {hash}"
                )));
            };
            symbols.insert(id, decode_blob(payload)?);
            Ok(())
        })?;
        Ok(symbols)
    }

    pub(crate) fn os_visit_matching_symbol_names(
        &self,
        snapshot_id: &str,
        keys: &BTreeSet<String>,
        visit: &mut dyn FnMut(&str, &str, &str),
    ) -> Result<(), StoreError> {
        if keys.is_empty() {
            return Ok(());
        }
        let exact = |name: &str| symbol_name_keys(name).any(|key| keys.contains(key));
        let mut conn = self.read_conn();
        conn.pin_transaction()?;
        if let Some(index) = Self::head_idx(&conn, snapshot_id)? {
            let mut visited = BTreeSet::new();
            let mut candidate = |row: &Row<'_>| {
                let (id, name, container) = name_row(row)?;
                if exact(name) && visited.insert(id.to_owned()) {
                    visit(id, name, container);
                }
                Ok(())
            };
            for query in [EXACT_NAMES, DOTTED_NAMES.1, SCOPED_NAMES.1] {
                indexed_batch(&conn, &index, keys, query, MASK_SYM, &mut candidate)?;
            }
            return Ok(());
        }

        drop(conn);
        self.os_visit_live_symbol_names(snapshot_id, &mut |id, name, container| {
            if exact(name) {
                visit(id, name, container);
            }
        })
    }

    pub(crate) fn os_visit_container_symbol_names(
        &self,
        snapshot_id: &str,
        containers: &BTreeSet<ContainerId>,
        visit: &mut dyn FnMut(&str, &str, &str),
    ) -> Result<(), StoreError> {
        if containers.is_empty() {
            return Ok(());
        }
        let mut conn = self.read_conn();
        conn.pin_transaction()?;
        if let Some(index) = Self::head_idx(&conn, snapshot_id)? {
            return indexed_batch(&conn, &index, containers, MEMBER_NAMES, MASK_SYM, |row| {
                let (id, name, container) = name_row(row)?;
                visit(id, name, container);
                Ok(())
            });
        }
        for id in containers {
            for symbol in Self::container_members_at(&conn, snapshot_id, id)? {
                visit(
                    &symbol.symbol_id,
                    &symbol.display_name,
                    &symbol.container_id,
                );
            }
        }
        Ok(())
    }

    pub(crate) fn os_container_ids_for_paths_in_snapshot(
        &self,
        snapshot_id: &str,
        paths: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, BTreeSet<ContainerId>>, StoreError> {
        if paths.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut conn = self.read_conn();
        conn.pin_transaction()?;
        Self::container_ids_for_paths_at(&conn, snapshot_id, paths)
    }

    pub(crate) fn container_ids_for_paths_at(
        conn: &Connection,
        snapshot_id: &str,
        paths: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, BTreeSet<ContainerId>>, StoreError> {
        let mut out = BTreeMap::<String, BTreeSet<ContainerId>>::new();
        if paths.is_empty() {
            return Ok(out);
        }
        if let Some(index) = Self::head_idx(conn, snapshot_id)? {
            indexed_batch(conn, &index, paths, CONTAINER_IDS, MASK_CTR, |row| {
                let path: String = row.get(0).map_err(backend)?;
                out.entry(path)
                    .or_default()
                    .insert(row.get(1).map_err(backend)?);
                Ok(())
            })?;
            return Ok(out);
        }
        for path in paths {
            for container in Self::historical_containers(conn, snapshot_id, path, usize::MAX)? {
                if container.path_meta == *path {
                    out.entry(path.clone())
                        .or_default()
                        .insert(container.container_id);
                }
            }
        }
        Ok(out)
    }

    pub(crate) fn os_reverse_calling_containers_in_snapshot(
        &self,
        snapshot_id: &str,
        target_ids: &BTreeSet<SymbolId>,
    ) -> Result<BTreeSet<ContainerId>, StoreError> {
        if target_ids.is_empty() {
            return Ok(BTreeSet::new());
        }
        let mut conn = self.read_conn();
        conn.pin_transaction()?;
        if let Some(out) =
            Self::indexed_reverse_calling_containers_at(&conn, snapshot_id, target_ids)?
        {
            return Ok(out);
        }

        let mut out = BTreeSet::new();
        drop(conn);
        self.visit_live_snapshot_symbols(snapshot_id, &mut |symbol| {
            if symbol
                .parent_id
                .as_ref()
                .is_some_and(|id| target_ids.contains(id))
                || symbol
                    .refs
                    .iter()
                    .any(|edge| edge.kind != EdgeKind::Unresolved && target_ids.contains(&edge.to))
            {
                out.insert(symbol.container_id);
            }
        })?;
        Ok(out)
    }

    pub(crate) fn indexed_reverse_calling_containers_at(
        conn: &Connection,
        snapshot_id: &str,
        target_ids: &BTreeSet<SymbolId>,
    ) -> Result<Option<BTreeSet<ContainerId>>, StoreError> {
        let mut out = BTreeSet::new();
        if let Some(index) = Self::head_idx(conn, snapshot_id)? {
            indexed_batch(
                conn,
                &index,
                target_ids,
                REVERSE_CALLING_CONTAINERS,
                MASK_SYM,
                |row| {
                    out.insert(row.get(0).map_err(backend)?);
                    Ok(())
                },
            )?;
            return Ok(Some(out));
        }
        Ok(None)
    }

    pub(crate) fn os_get_container_slice(
        &self,
        snapshot_id: &str,
        container_ids: &BTreeSet<ContainerId>,
    ) -> Result<Snapshot, StoreError> {
        let mut conn = self.read_conn();
        conn.pin_transaction()?;
        Self::container_slice_at(&conn, snapshot_id, container_ids)
    }

    pub(crate) fn container_slice_at(
        conn: &Connection,
        snapshot_id: &str,
        container_ids: &BTreeSet<ContainerId>,
    ) -> Result<Snapshot, StoreError> {
        let mut out = Snapshot {
            snapshot_id: snapshot_id.to_owned(),
            ..Snapshot::default()
        };
        if container_ids.is_empty() {
            return Ok(out);
        }

        if let Some(index) = Self::head_idx(conn, snapshot_id)? {
            indexed_batch(
                conn,
                &index,
                container_ids,
                CONTAINER_PAYLOADS,
                MASK_CTR,
                |row| read_payload(row, &mut out.containers),
            )?;
            let live_ids = out.containers.keys().cloned().collect();
            indexed_batch(conn, &index, &live_ids, MEMBER_PAYLOADS, MASK_SYM, |row| {
                read_payload(row, &mut out.symbols)
            })?;
            return Ok(out);
        }
        out.containers = Self::containers_at(conn, snapshot_id, container_ids)?;
        for cid in out.containers.keys() {
            for symbol in Self::container_members_at(conn, snapshot_id, cid)? {
                out.symbols.insert(symbol.symbol_id.clone(), symbol);
            }
        }
        Ok(out)
    }
}

fn name_row<'r>(row: &'r Row<'_>) -> Result<(&'r str, &'r str, &'r str), StoreError> {
    let text = |column| {
        row.get_ref(column)
            .map_err(backend)?
            .as_str()
            .map_err(backend)
    };
    Ok((text(0)?, text(1)?, text(2)?))
}

fn indexed_batch(
    conn: &Connection,
    index: &HeadIdx,
    keys: &BTreeSet<String>,
    query: &str,
    mask: i64,
    mut visit: impl FnMut(&Row<'_>) -> Result<(), StoreError>,
) -> Result<(), StoreError> {
    let mut statement = conn.prepare_cached(query).map_err(backend)?;
    let mut keys = keys.iter();
    loop {
        let batch: Vec<_> = keys.by_ref().take(BATCH_SIZE).collect();
        if batch.is_empty() {
            break;
        }
        let json = serde_json::to_string(&batch).map_err(backend)?;
        let layers = std::iter::once((index.key.as_str(), index.ov.as_deref()))
            .chain(index.ov.as_deref().map(|overlay| (overlay, None)));
        for (layer, hidden) in layers {
            let mut rows = statement
                .query(params![layer, json, hidden, mask])
                .map_err(backend)?;
            while let Some(row) = rows.next().map_err(backend)? {
                visit(row)?;
            }
        }
    }
    Ok(())
}

fn read_payload<T: serde::de::DeserializeOwned>(
    row: &Row<'_>,
    destination: &mut BTreeMap<String, T>,
) -> Result<(), StoreError> {
    let id: String = row.get(0).map_err(backend)?;
    let payload = row
        .get_ref(1)
        .map_err(backend)?
        .as_blob()
        .map_err(backend)?;
    destination.insert(id, decode_blob(payload)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::SqliteStore;
    use sace_engine::store::commit_snapshot_onto;
    use sace_engine::{ObjectStore, StoreError};
    use sace_model::{
        Commit, Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion,
    };
    use std::collections::{BTreeMap, BTreeSet};

    fn symbol(id: &str, owner: &str, refs: BTreeSet<DependencyEdge>) -> SymbolVersion {
        let mut symbol = SymbolVersion {
            symbol_id: id.to_owned(),
            display_name: id.to_owned(),
            container_id: owner.to_owned(),
            alive: true,
            language: "test".to_owned(),
            kind: "function".to_owned(),
            namespace: "value".to_owned(),
            parent_id: None,
            visibility: String::new(),
            body: id.to_owned(),
            doc: String::new(),
            contract: Contract::new("test", ""),
            refs,
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        symbol.rehash();
        symbol
    }

    fn names(store: &SqliteStore, snapshot: &str) -> Result<Vec<String>, StoreError> {
        let mut names = Vec::new();
        store.visit_live_symbol_names(snapshot, &mut |id, name, cid| {
            names.push(format!("{id} {name} {cid}"));
        })?;
        Ok(names)
    }

    fn matched(
        store: &SqliteStore,
        snapshot: &str,
        keys: &[&str],
    ) -> Result<BTreeSet<String>, StoreError> {
        let mut ids = BTreeSet::new();
        let keys = keys.iter().map(|key| (*key).to_owned()).collect();
        store.visit_matching_symbol_names(snapshot, &keys, &mut |id, _, _| {
            assert!(ids.insert(id.to_owned()), "duplicate match {id}");
        })?;
        Ok(ids)
    }

    #[test]
    fn indexed_names_match_exact_and_qualified_keys_case_sensitively() -> Result<(), StoreError> {
        let mut store = SqliteStore::open_in_memory(4)?;
        let mut container = Container::new("source", "test", "file", "source.ts", false);
        let names = [
            ("plain", "run"),
            ("scoped", "Widget::run"),
            ("dotted", "App.run"),
            ("short-dot", "Point.x"),
            ("short-scoped", "Point::é"),
            ("quoted", "Point::call\"me"),
            ("nested-dot", "Top.App.run"),
            ("nested-scope", "Top::Widget:::run"),
            ("escaped-dot", "Root.\\call"),
            ("empty-scope", "Root:::"),
            ("nul-in-scope", "Root::\0雪"),
            ("case-mismatch", "Widget::Run"),
            ("longer", "App.runner"),
        ];
        let symbols = names
            .into_iter()
            .map(|(id, name)| {
                container.members.push(id.to_owned());
                let mut record = symbol(id, "source", BTreeSet::new());
                record.display_name = name.to_owned();
                record.rehash();
                (id.to_owned(), record)
            })
            .collect();
        container.rehash();
        let base = Snapshot::from_maps(symbols, BTreeMap::from([("source".into(), container)]));
        store.ensure_root(base.clone(), "main")?;
        assert_eq!(
            matched(
                &store,
                &base.snapshot_id,
                &["run", "x", "é", "call\"me", "\\call", "", "\0雪"]
            )?,
            [
                "plain",
                "scoped",
                "dotted",
                "short-dot",
                "short-scoped",
                "quoted",
                "nested-dot",
                "nested-scope",
                "escaped-dot",
                "empty-scope",
                "nul-in-scope"
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        );
        Ok(())
    }

    #[test]
    fn bulk_reads_honor_overlay_masks_and_multiple_containers_per_path() -> Result<(), StoreError> {
        let mut store = SqliteStore::open_in_memory(8)?;
        let edge = |kind| {
            BTreeSet::from([DependencyEdge {
                to: "target".to_owned(),
                kind,
            }])
        };
        let resolved = edge(EdgeKind::Calls);
        let unresolved = edge(EdgeKind::Unresolved);
        let path = "a/\"é.ts";
        let source_a = Container::new("source-a", "test", "file", path, false);
        let source_b = Container::new("source-b", "test", "file", path, false);
        let target = Container::new("target-file", "test", "file", "target.ts", false);
        let symbols = [
            symbol("target", "target-file", BTreeSet::new()),
            symbol("caller-a", "source-a", resolved.clone()),
            symbol("caller-b", "source-b", unresolved),
        ]
        .into_iter()
        .map(|symbol| (symbol.symbol_id.clone(), symbol))
        .collect();
        let containers = [source_a, source_b.clone(), target]
            .into_iter()
            .map(|container| (container.container_id.clone(), container))
            .collect();
        let base = Snapshot::from_maps(symbols, containers);
        let parent_id = store.ensure_root(base.clone(), "main")?;
        let parent = store.get_commit(&parent_id)?;
        let paths = BTreeSet::from([path.to_owned()]);
        let targets = BTreeSet::from(["target".to_owned()]);
        let ids = BTreeSet::from(["source-a".to_owned(), "source-b".to_owned()]);
        assert_eq!(
            store.container_ids_for_paths_in_snapshot(&base.snapshot_id, &paths)?,
            BTreeMap::from([(path.to_owned(), ids.clone())]),
        );
        assert_eq!(
            store.reverse_calling_containers_in_snapshot(&base.snapshot_id, &targets)?,
            BTreeSet::from(["source-a".to_owned()]),
        );
        assert_eq!(
            names(&store, &base.snapshot_id)?,
            [
                "caller-a caller-a source-a",
                "caller-b caller-b source-b",
                "target target target-file",
            ],
        );
        assert_eq!(
            matched(
                &store,
                &base.snapshot_id,
                &["caller-a", "caller-b", "target"]
            )?,
            ["caller-a", "caller-b", "target"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        );
        store.cas_ref("topic", None, parent_id)?;
        let mut next = base.clone();
        next.containers.remove("source-a");
        let mut removed = symbol("caller-a", "source-a", resolved.clone());
        removed.alive = false;
        removed.rehash();
        next.symbols.insert(removed.symbol_id.clone(), removed);
        let mut replacement = symbol("caller-b", "source-b", resolved);
        replacement.display_name = "renamed caller".to_owned();
        replacement.rehash();
        next.symbols
            .insert(replacement.symbol_id.clone(), replacement.clone());
        next.compute_id();
        let commit = Commit::new(
            vec![parent.commit_id.clone()],
            next.snapshot_id.clone(),
            "test",
            1,
            BTreeSet::from(["caller-a".to_owned(), "caller-b".to_owned()]),
        );
        let landed =
            commit_snapshot_onto(&mut store, "topic", Some((&parent, &base)), next, commit)?;
        let snapshot = &landed.snapshot_id;
        assert!(
            SqliteStore::head_idx(&store.read_conn(), snapshot)?
                .is_some_and(|index| index.ov.is_some())
        );
        assert_eq!(
            store.container_ids_for_paths_in_snapshot(snapshot, &paths)?,
            BTreeMap::from([(path.to_owned(), BTreeSet::from(["source-b".to_owned()]))]),
        );
        assert_eq!(
            store.reverse_calling_containers_in_snapshot(snapshot, &targets)?,
            BTreeSet::from(["source-b".to_owned()]),
        );
        store.cache().clear();
        assert_eq!(
            names(&store, snapshot)?,
            [
                "caller-b renamed caller source-b",
                "target target target-file"
            ],
        );
        assert_eq!(
            matched(
                &store,
                snapshot,
                &["caller-a", "caller-b", "renamed caller"]
            )?,
            ["caller-b"].into_iter().map(str::to_owned).collect(),
        );
        let slice = store.get_container_slice(snapshot, &ids)?;
        assert_eq!(
            slice.containers,
            BTreeMap::from([("source-b".to_owned(), source_b)])
        );
        assert_eq!(
            slice.symbols,
            BTreeMap::from([("caller-b".to_owned(), replacement)])
        );
        assert_eq!(store.stats().ram_cache_entries, 0);

        let ids = ["caller-a", "caller-b", "target", "absent"]
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        let indexed = store.get_symbols_in_snapshot(snapshot, &ids)?;
        assert!(!indexed["caller-a"].alive);
        for id in &ids {
            assert_eq!(
                indexed.get(id),
                store.get_symbol_in_snapshot(snapshot, id)?.as_ref()
            );
        }

        store.cas_ref("topic", Some(&landed.commit_id), parent.commit_id.clone())?;
        assert!(SqliteStore::head_idx(&store.read_conn(), snapshot)?.is_none());
        assert_eq!(store.get_symbols_in_snapshot(snapshot, &ids)?, indexed);
        Ok(())
    }
}

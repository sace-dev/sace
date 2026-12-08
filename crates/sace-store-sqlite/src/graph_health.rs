//! `SQLite` backend of the graph completeness audit and observed-runtime edges (issue #39).
//!
//! - `graph_health` / `list_unresolved` read the materialized HEAD indexes (`head_edges`,
//!   `head_unresolved_edges`, `head_symbols`, `head_containers`) of the ref synced to the
//!   snapshot: a few grouped index scans, never a snapshot load. Historical snapshots fall back to
//!   the `ObjectStore` defaults, so both paths always agree.
//! - Runtime edges live in their own `runtime_edges` table, keyed by `(from_id, to_id,
//!   observed_by)` and created lazily on the first write: symbol blobs, hashes and snapshots are
//!   never touched, and databases that never recorded an edge carry no extra table.

use crate::codec::{MASK_CTR, decode_blob};
use crate::{MASK_SYM, SqliteStore, backend, lock};
use rusqlite::{Connection, OptionalExtension, params};
use sace_engine::StoreError;
use sace_engine::graph_audit::{
    ContainerTally, UnresolvedEdge, is_marker_key, snapshot_tallies, snapshot_unresolved,
};
use sace_model::RuntimeEdge;
use std::collections::BTreeMap;

const RUNTIME_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS runtime_edges (
        from_id     TEXT NOT NULL,
        to_id       TEXT NOT NULL,
        observed_by TEXT NOT NULL,
        commit_id   TEXT NOT NULL,
        PRIMARY KEY (from_id, to_id, observed_by)
    ) WITHOUT ROWID;
    CREATE INDEX IF NOT EXISTS idx_runtime_edges_to ON runtime_edges(to_id, from_id);
";

#[derive(serde::Deserialize)]
struct ContainerLanguage {
    language: String,
}

const MAX_CACHED_CONTAINER_LANGUAGES: usize = 8192;

fn has_runtime_table(conn: &Connection) -> Result<bool, StoreError> {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'runtime_edges'",
        [],
        |_| Ok(()),
    )
    .optional()
    .map(|row| row.is_some())
    .map_err(backend)
}

/// File extension (or the whole file name) keying the per-language map.
fn extension_of(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.rsplit_once('.').map_or(name, |(_, ext)| ext)
}

/// `container_id -> (path, language)` of the head index `key`. The language is read from ONE
/// container blob per file extension (head rows carry no language column).
fn container_meta(
    conn: &Connection,
    key: &str,
) -> Result<BTreeMap<String, (String, String)>, StoreError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT container_id, path_meta, container_hash FROM head_containers \
             WHERE ref_name = ?1",
        )
        .map_err(backend)?;
    let rows = stmt
        .query_map(params![key], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(backend)?;
    let mut languages: BTreeMap<String, String> = BTreeMap::new();
    let mut out = BTreeMap::new();
    for row in rows {
        let (cid, path, hash) = row.map_err(backend)?;
        let ext = extension_of(&path).to_string();
        let language = if let Some(l) = languages.get(&ext) {
            l.clone()
        } else {
            let l = SqliteStore::load_ctr_blob(conn, &hash)
                .map(|c| c.language)
                .unwrap_or_default();
            languages.insert(ext, l.clone());
            l
        };
        out.insert(cid, (path, language));
    }
    Ok(out)
}

impl SqliteStore {
    pub(crate) fn record_runtime_edges_impl(
        &self,
        edges: &[RuntimeEdge],
    ) -> Result<usize, StoreError> {
        let mut conn = lock(&self.conn);
        let tx = conn.transaction().map_err(backend)?;
        tx.execute_batch(RUNTIME_SCHEMA).map_err(backend)?;
        {
            let mut ins = tx
                .prepare_cached(
                    "INSERT INTO runtime_edges(from_id, to_id, observed_by, commit_id) \
                     VALUES (?1, ?2, ?3, ?4) ON CONFLICT(from_id, to_id, observed_by) \
                     DO UPDATE SET commit_id = excluded.commit_id",
                )
                .map_err(backend)?;
            for e in edges {
                ins.execute(params![e.from, e.to, e.observed_by, e.commit_id])
                    .map_err(backend)?;
            }
        }
        tx.commit().map_err(backend)?;
        Ok(edges.len())
    }

    pub(crate) fn runtime_edges_to_impl(
        &self,
        target_id: &str,
    ) -> Result<Vec<RuntimeEdge>, StoreError> {
        let conn = self.read_conn();
        if !has_runtime_table(&conn)? {
            return Ok(Vec::new());
        }
        let mut stmt = conn
            .prepare_cached(
                "SELECT from_id, to_id, observed_by, commit_id FROM runtime_edges \
                 WHERE to_id = ?1 ORDER BY from_id, observed_by",
            )
            .map_err(backend)?;
        let rows = stmt
            .query_map(params![target_id], |r| {
                Ok(RuntimeEdge {
                    from: r.get(0)?,
                    to: r.get(1)?,
                    observed_by: r.get(2)?,
                    commit_id: r.get(3)?,
                })
            })
            .map_err(backend)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(backend)
    }

    pub(crate) fn runtime_edge_count_impl(&self) -> Result<usize, StoreError> {
        let conn = self.read_conn();
        if !has_runtime_table(&conn)? {
            return Ok(0);
        }
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM runtime_edges", [], |r| r.get(0))
            .map_err(backend)?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    pub(crate) fn edge_tallies_impl(
        &self,
        snapshot_id: &str,
    ) -> Result<Vec<ContainerTally>, StoreError> {
        let Some((conn, key)) = self.leased_search_ref(snapshot_id)? else {
            return Ok(snapshot_tallies(&sace_engine::ObjectStore::get_snapshot(
                self,
                snapshot_id,
            )?));
        };
        let meta = container_meta(&conn, &key)?;
        let mut counts: BTreeMap<String, (usize, usize, usize)> = BTreeMap::new();
        {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT s.container_id, COUNT(*) FROM head_edges e \
                     JOIN head_symbols s ON s.ref_name = e.ref_name AND s.symbol_id = e.from_id \
                     WHERE e.ref_name = ?1 AND s.alive = 1 GROUP BY s.container_id",
                )
                .map_err(backend)?;
            let rows = stmt
                .query_map(params![key], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })
                .map_err(backend)?;
            for row in rows {
                let (cid, n) = row.map_err(backend)?;
                counts.entry(cid).or_default().0 = usize::try_from(n).unwrap_or(0);
            }
        }
        {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT s.container_id, u.to_name, COUNT(*) FROM head_unresolved_edges u \
                     JOIN head_symbols s ON s.ref_name = u.ref_name AND s.symbol_id = u.from_id \
                     WHERE u.ref_name = ?1 AND s.alive = 1 GROUP BY s.container_id, u.to_name",
                )
                .map_err(backend)?;
            let rows = stmt
                .query_map(params![key], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })
                .map_err(backend)?;
            for row in rows {
                let (cid, to, n) = row.map_err(backend)?;
                let n = usize::try_from(n).unwrap_or(0);
                let slot = counts.entry(cid).or_default();
                if is_marker_key(&to) {
                    slot.2 += n;
                } else {
                    slot.1 += n;
                }
            }
        }
        Ok(meta
            .into_iter()
            .map(|(cid, (path, language))| {
                let (resolved, unresolved, markers) = counts.get(&cid).copied().unwrap_or_default();
                ContainerTally {
                    container_id: cid,
                    path,
                    language,
                    resolved,
                    unresolved,
                    markers,
                }
            })
            .collect())
    }

    pub(crate) fn unresolved_edges_impl(
        &self,
        snapshot_id: &str,
        path_prefix: &str,
    ) -> Result<Vec<UnresolvedEdge>, StoreError> {
        let Some((conn, idx)) = self.leased_head_idx(snapshot_id)? else {
            return Ok(snapshot_unresolved(
                &sace_engine::ObjectStore::get_snapshot(self, snapshot_id)?,
                path_prefix,
            ));
        };
        let masked = Self::masked_ids(&conn, &idx, MASK_SYM)?;
        let mut stmt = conn
            .prepare_cached(
                "SELECT u.from_id, u.to_name, s.display_name, s.container_id, \
                        COALESCE(c.path_meta, ''), c.container_hash \
                 FROM head_unresolved_edges u \
                 JOIN head_symbols s ON s.ref_name = u.ref_name AND s.symbol_id = u.from_id \
                 LEFT JOIN head_overlay_masks k ON k.ov_key = ?2 AND k.kind = ?4 AND k.id = s.container_id \
                 LEFT JOIN head_containers c ON c.container_id = s.container_id \
                    AND c.ref_name = CASE WHEN k.id IS NULL THEN ?3 ELSE ?2 END \
                 WHERE u.ref_name = ?1 AND s.alive = 1",
            )
            .map_err(backend)?;
        // Container hashes are immutable across ref and overlay changes.
        let mut languages = lock(&self.unresolved_container_languages);
        let mut container_blob = conn
            .prepare_cached("SELECT payload FROM container_blobs WHERE container_hash = ?1")
            .map_err(backend)?;
        let mut out = Vec::new();
        for (key, is_base) in
            std::iter::once((idx.key.as_str(), true)).chain(idx.ov.as_deref().map(|ov| (ov, false)))
        {
            let mut rows = stmt
                .query(params![key, idx.ov, idx.key, MASK_CTR])
                .map_err(backend)?;
            while let Some(row) = rows.next().map_err(backend)? {
                let from_id: String = row.get(0).map_err(backend)?;
                let to_name: String = row.get(1).map_err(backend)?;
                let path: String = row.get(4).map_err(backend)?;
                if (is_base && masked.contains(&from_id))
                    || is_marker_key(&to_name)
                    || !path.starts_with(path_prefix)
                {
                    continue;
                }
                let hash: Option<String> = row.get(5).map_err(backend)?;
                let language = if let Some(hash) = hash {
                    if let Some(language) = languages.get(&hash) {
                        language.clone()
                    } else {
                        let payload: Vec<u8> = container_blob
                            .query_row([&hash], |row| row.get(0))
                            .map_err(backend)?;
                        let container: ContainerLanguage = decode_blob(&payload)?;
                        if languages.len() < MAX_CACHED_CONTAINER_LANGUAGES {
                            languages.insert(hash, container.language.clone());
                        }
                        container.language
                    }
                } else {
                    String::new()
                };
                out.push(UnresolvedEdge {
                    path,
                    from_id,
                    to_name,
                    from_name: row.get(2).map_err(backend)?,
                    container_id: row.get(3).map_err(backend)?,
                    language,
                });
            }
        }
        out.sort();
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sace_engine::ObjectStore;
    use sace_model::{Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
    use std::collections::BTreeSet;

    const FILES: usize = 300;
    const SYMS_PER_FILE: usize = 12;

    fn sym(f: usize, i: usize) -> SymbolVersion {
        let id = format!("s_{f}_{i}");
        let mut refs = BTreeSet::new();
        // Every symbol calls its successor; every 3rd has an unresolved name, every 7th a
        // dynamic one, every 11th an adapter bookkeeping key.
        refs.insert(DependencyEdge {
            to: format!("s_{f}_{}", (i + 1) % SYMS_PER_FILE),
            kind: EdgeKind::Calls,
        });
        if i.is_multiple_of(3) {
            refs.insert(DependencyEdge {
                to: format!("missing_{}", i % 5),
                kind: EdgeKind::Unresolved,
            });
        }
        if i.is_multiple_of(7) {
            refs.insert(DependencyEdge {
                to: "getattr(mod, name)".into(),
                kind: EdgeKind::Unresolved,
            });
        }
        if i.is_multiple_of(11) {
            refs.insert(DependencyEdge {
                to: format!("md-broken-link:{f}.md"),
                kind: EdgeKind::Unresolved,
            });
        }
        let mut sv = SymbolVersion {
            symbol_id: id.clone(),
            alive: true,
            language: if f.is_multiple_of(2) {
                "python"
            } else {
                "rust"
            }
            .into(),
            kind: "function".into(),
            display_name: format!("fn_{f}_{i}"),
            namespace: "value".into(),
            container_id: format!("c_{f}"),
            parent_id: None,
            visibility: "pub".into(),
            body: format!("def fn_{f}_{i}(): pass"),
            doc: String::new(),
            contract: Contract::new("python", &id),
            refs,
            order_rank: u64::try_from(i).unwrap_or(0),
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

    fn repo() -> Snapshot {
        let mut syms = BTreeMap::new();
        let mut ctrs = BTreeMap::new();
        for f in 0..FILES {
            let (lang, ext) = if f.is_multiple_of(2) {
                ("python", "py")
            } else {
                ("rust", "rs")
            };
            let mut c = Container::new(
                format!("c_{f}"),
                lang,
                "module",
                format!("pkg{}/m{f}.{ext}", f % 4),
                false,
            );
            for i in 0..SYMS_PER_FILE {
                let sv = sym(f, i);
                c.members.push(sv.symbol_id.clone());
                syms.insert(sv.symbol_id.clone(), sv);
            }
            c.rehash();
            ctrs.insert(c.container_id.clone(), c);
        }
        Snapshot::from_maps(syms, ctrs)
    }

    #[test]
    fn sqlite_audit_matches_the_snapshot_oracle_under_20ms() {
        let _guard = crate::HEAVY_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let snap = repo();
        let mut store = SqliteStore::open_in_memory(2).unwrap();
        store.ensure_root(snap.clone(), "main").unwrap();
        let (_, head) = store.head_snapshot("main").unwrap();
        let sid = head.snapshot_id.clone();

        assert!(
            store.leased_search_ref(&sid).unwrap().is_some(),
            "HEAD must be answered from the materialized indexes, not the snapshot fallback"
        );
        let mut want = snapshot_tallies(&snap);
        want.sort();
        let mut got = store.edge_tallies_in_snapshot(&sid).unwrap();
        got.sort();
        assert_eq!(got, want, "SQLite tallies must equal the in-memory oracle");
        assert_eq!(
            store.unresolved_edges_in_snapshot(&sid, "pkg1/").unwrap(),
            snapshot_unresolved(&snap, "pkg1/")
        );

        // Latency on a 3,600-symbol repo, best of 5 (the first calls above warmed the indexes).
        let mut best = std::time::Duration::MAX;
        for _ in 0..5 {
            #[expect(
                clippy::disallowed_methods,
                reason = "latency assertion of the issue #39 acceptance criteria"
            )]
            let t0 = std::time::Instant::now();
            let tallies = store.edge_tallies_in_snapshot(&sid).unwrap();
            let rows = store.unresolved_edges_in_snapshot(&sid, "").unwrap();
            best = best.min(t0.elapsed());
            assert_eq!(tallies.len(), FILES);
            assert!(!rows.is_empty());
        }
        assert!(
            best < std::time::Duration::from_millis(20),
            "graph audit took {best:?}"
        );
    }

    #[test]
    fn indexed_unresolved_edges_use_the_source_containers_actual_language() {
        let mut snap = repo();
        let second = snap.containers.get_mut("c_1").unwrap();
        second.path_meta = "pkg0/adapted.py".into();
        second.rehash();
        snap.compute_id();
        let mut store = SqliteStore::open_in_memory(2).unwrap();
        store.ensure_root(snap.clone(), "main").unwrap();
        let expected = snapshot_unresolved(&snap, "pkg0/");
        let actual = store
            .unresolved_edges_in_snapshot(&snap.snapshot_id, "pkg0/")
            .unwrap();
        assert!(expected.iter().any(|edge| edge.language == "rust"));
        assert_eq!(
            actual.iter().map(|edge| &edge.language).collect::<Vec<_>>(),
            expected
                .iter()
                .map(|edge| &edge.language)
                .collect::<Vec<_>>(),
            "a file's extension does not determine its configured adapter"
        );
    }

    #[test]
    fn indexed_unresolved_edges_merge_branch_masks_and_moved_paths() {
        use sace_engine::{CommitPins, DeltaCommit};
        use sace_model::Commit;

        let mut base = repo();
        let mut recovered = base.containers.remove("c_2").unwrap();
        base.compute_id();
        let mut head = base.clone();
        let ctr = head.containers.get_mut("c_0").unwrap();
        ctr.path_meta = "branch/moved.py".into();
        ctr.rehash();
        let symbol = head.symbols.get_mut("s_0_0").unwrap();
        symbol.refs.retain(|e| e.kind != EdgeKind::Unresolved);
        symbol.refs.insert(DependencyEdge {
            to: "only_on_branch".into(),
            kind: EdgeKind::Unresolved,
        });
        symbol.rehash();
        let moved = ctr.clone();
        recovered.path_meta = "branch/recovered.py".into();
        recovered.rehash();
        head.containers.insert("c_2".into(), recovered.clone());
        let containers = BTreeMap::from([("c_0".into(), moved), ("c_2".into(), recovered)]);
        let symbols = BTreeMap::from([("s_0_0".into(), symbol.clone())]);
        head.compute_id();
        let mut store = SqliteStore::open_in_memory(2).unwrap();
        let root = store.ensure_root(base.clone(), "main").unwrap();
        store.cas_ref("feature", None, root.clone()).unwrap();
        let commit = Commit::new(
            vec![root.clone()],
            head.snapshot_id.clone(),
            "fixture",
            1,
            symbols.keys().cloned().collect(),
        );
        store
            .commit_delta_full(DeltaCommit {
                ref_name: "feature",
                expected_parent_commit: &root,
                parent_snapshot_id: &base.snapshot_id,
                new_snapshot_id: &head.snapshot_id,
                commit: &commit,
                delta_symbols: &symbols,
                delta_containers: &containers,
                deleted_containers: &BTreeSet::new(),
                pins: CommitPins::NONE,
            })
            .unwrap();
        assert!(
            store
                .leased_head_idx(&head.snapshot_id)
                .unwrap()
                .unwrap()
                .1
                .ov
                .is_some()
        );
        for prefix in ["", "branch/", "pkg0/"] {
            assert_eq!(
                store
                    .unresolved_edges_in_snapshot(&head.snapshot_id, prefix)
                    .unwrap(),
                snapshot_unresolved(&head, prefix)
            );
        }
    }

    #[test]
    fn runtime_edges_persist_beside_the_graph_without_touching_snapshots() {
        let dir = std::env::temp_dir().join(format!(
            "sace_graph_health_{}_{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("r.db");
        let snap_id = {
            let mut store = SqliteStore::open(&db, 2).unwrap();
            store.ensure_root(repo(), "main").unwrap();
            assert_eq!(store.runtime_edge_count().unwrap(), 0);
            assert!(store.runtime_edges_to("s_0_1").unwrap().is_empty());
            let (_, head) = store.head_snapshot("main").unwrap();
            let edge = |from: &str, by: &str| RuntimeEdge {
                from: from.into(),
                to: "s_0_1".into(),
                observed_by: by.into(),
                commit_id: "c1".into(),
            };
            let n = store
                .record_runtime_edges(&[edge("s_3_4", "pytest"), edge("s_5_0", "pytest")])
                .unwrap();
            assert_eq!(n, 2);
            // Re-recording re-points the commit id instead of duplicating.
            let mut again = edge("s_3_4", "pytest");
            again.commit_id = "c2".into();
            store.record_runtime_edges(&[again]).unwrap();
            head.snapshot_id
        };
        let store = SqliteStore::open(&db, 2).unwrap();
        let edges = store.runtime_edges_to("s_0_1").unwrap();
        assert_eq!(edges.len(), 2);
        assert_eq!(edges[0].from, "s_3_4");
        assert_eq!(edges[0].commit_id, "c2");
        assert_eq!(store.runtime_edge_count().unwrap(), 2);
        let (_, head) = store.head_snapshot("main").unwrap();
        assert_eq!(head.snapshot_id, snap_id, "runtime edges never move HEAD");
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

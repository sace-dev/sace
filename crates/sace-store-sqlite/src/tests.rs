//! Unit and concurrency test suites for `sace-store-sqlite`.

#![allow(clippy::wildcard_imports, reason = "unit test suite")]

use crate::codec::OVERLAY_MIN_MATERIALIZE_ROWS;
use crate::snapshot_cache::estimate_snapshot_bytes;
use crate::*;
use rusqlite::params;
use sace_engine::{CommitPins, DeltaCommit, GitSyncLanding, ObjectStore};
use sace_model::{EdgeKind, ScopeKey};
use std::sync::{Mutex, PoisonError};

#[cfg(test)]
pub(crate) static HEAVY_TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod codec_tests {
    use super::*;

    #[test]
    fn small_json_and_both_zstd_levels_round_trip() {
        use crate::codec::{ZSTD_MAGIC, encode_blob};

        let tiny = "ZSTD".to_string();
        let raw = encode_blob(&tiny).unwrap();
        assert_eq!(raw, br#""ZSTD""#);
        assert_eq!(decode_blob::<String>(&raw).unwrap(), tiny);

        let large = "ZSTD".repeat(100);
        let framed = encode_blob(&large).unwrap();
        assert!(framed.starts_with(ZSTD_MAGIC));
        assert_eq!(decode_blob::<String>(&framed).unwrap(), large);

        let mut legacy = ZSTD_MAGIC.to_vec();
        legacy.extend(zstd::bulk::compress(&serde_json::to_vec(&large).unwrap(), 3).unwrap());
        assert_eq!(decode_blob::<String>(&legacy).unwrap(), large);
    }

    #[test]
    fn decode_blob_rejects_huge_declared_frame_size_without_oom() {
        // Reproducer discovered by `fuzz/fuzz_targets/fuzz_zstd_blob_decode.rs`:
        // `ZSTD` + zstd magic + single-segment header declaring 2^62 bytes + empty raw block.
        let corrupt: &[u8] = &[
            0x5a, 0x53, 0x54, 0x44, 0x28, 0xb5, 0x2f, 0xfd, 0xe0, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x40, 0x01, 0x00, 0x00,
        ];
        let err = decode_blob::<serde_json::Value>(corrupt).unwrap_err();
        assert!(
            err.to_string().contains("exceeding"),
            "expected cap error, got: {err}"
        );
    }
}

#[cfg(test)]
mod read_pool_tests {
    //! 16 reader threads on ONE pooled store race a writer (its own store on the same WAL file)
    //! that advances `main` through a fixed snapshot sequence with O(k) `commit_delta_full`.
    //! Every answer must equal the one an in-memory store (writer connection only, the pre-pool
    //! code path) gave for that snapshot while it was HEAD; any `Err` (e.g. `SQLITE_BUSY`) fails.

    use super::*;
    use sace_model::{Contract, DependencyEdge};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const STEPS: usize = 12;
    const CONTAINERS: usize = 3;
    const PER_CONTAINER: usize = 6;
    const READERS: usize = 16;
    const ROUNDS: usize = 40;
    const TARGET: &str = "sym_target";

    fn ctr_id(c: usize) -> String {
        format!("ctr_c{c}")
    }

    fn make_sym(
        symbol_id: String,
        container_id: String,
        name: &str,
        body: String,
        refs: BTreeSet<DependencyEdge>,
        rank: u64,
    ) -> SymbolVersion {
        let mut sv = SymbolVersion {
            symbol_id,
            alive: true,
            language: "rust".into(),
            kind: "function".into(),
            display_name: name.into(),
            namespace: "value".into(),
            container_id,
            parent_id: None,
            visibility: "pub".into(),
            body,
            doc: String::new(),
            contract: Contract::new("rust", format!("fn {name}();")),
            refs,
            order_rank: rank,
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

    /// Step `step`: a third of the helpers call `target` (rotating), one helper is renamed and
    /// every body carries a step-specific marker, so each snapshot answers differently.
    fn snapshot_at(step: usize) -> Snapshot {
        let mut symbols = BTreeMap::new();
        let mut containers = BTreeMap::new();
        let mut rank = 0u64;
        for c in 0..CONTAINERS {
            let mut ctr =
                Container::new(ctr_id(c), "rust", "module", format!("src/c{c}.rs"), false);
            if c == 0 {
                let t = make_sym(
                    TARGET.into(),
                    ctr_id(0),
                    "target",
                    "fn target() {}".into(),
                    BTreeSet::new(),
                    rank,
                );
                rank += 1;
                ctr.members.push(t.symbol_id.clone());
                symbols.insert(t.symbol_id.clone(), t);
            }
            for k in 0..PER_CONTAINER {
                let idx = c * PER_CONTAINER + k;
                let calls = (idx + step).is_multiple_of(3);
                let name = if idx == step % (CONTAINERS * PER_CONTAINER) {
                    format!("renamed_helper_{step}")
                } else {
                    format!("helper_{idx}")
                };
                let mut refs = BTreeSet::new();
                if calls {
                    refs.insert(DependencyEdge {
                        to: TARGET.into(),
                        kind: EdgeKind::Calls,
                    });
                }
                let body = format!(
                    "fn {name}() {{ step_{step}_marker(); {}}}",
                    if calls { "target(); " } else { "" }
                );
                let sv = make_sym(format!("sym_c{c}_f{k}"), ctr_id(c), &name, body, refs, rank);
                rank += 1;
                ctr.members.push(sv.symbol_id.clone());
                symbols.insert(sv.symbol_id.clone(), sv);
            }
            ctr.rehash();
            containers.insert(ctr.container_id.clone(), ctr);
        }
        Snapshot::from_maps(symbols, containers)
    }

    /// Commit `snaps[step]` on top of `parent` (the commit of `snaps[step - 1]`) via the O(k)
    /// production delta path.
    fn commit_step(
        store: &mut SqliteStore,
        snaps: &[Snapshot],
        step: usize,
        parent: &str,
    ) -> CommitId {
        let (old, new) = (&snaps[step - 1], &snaps[step]);
        let delta_symbols: BTreeMap<SymbolId, SymbolVersion> = new
            .symbols
            .iter()
            .filter(|(id, sv)| {
                old.symbols.get(*id).map(|o| &o.version_hash) != Some(&sv.version_hash)
            })
            .map(|(id, sv)| (id.clone(), sv.clone()))
            .collect();
        let delta_containers: BTreeMap<ContainerId, Container> = new
            .containers
            .iter()
            .filter(|(id, c)| {
                old.containers.get(*id).map(|o| &o.container_hash) != Some(&c.container_hash)
            })
            .map(|(id, c)| (id.clone(), c.clone()))
            .collect();
        let commit = Commit::new(
            vec![parent.to_string()],
            new.snapshot_id.clone(),
            "writer",
            step as u64,
            delta_symbols.keys().cloned().collect(),
        );
        store
            .commit_delta_full(DeltaCommit {
                ref_name: "main",
                expected_parent_commit: parent,
                parent_snapshot_id: &old.snapshot_id,
                new_snapshot_id: &new.snapshot_id,
                commit: &commit,
                delta_symbols: &delta_symbols,
                delta_containers: &delta_containers,
                deleted_containers: &BTreeSet::new(),
                pins: CommitPins::NONE,
            })
            .unwrap()
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Answers {
        exact: Vec<SymbolId>,
        bm25: BTreeSet<SymbolId>,
        callers: BTreeSet<SymbolId>,
        grep: Vec<SymbolId>,
        first_body: Option<String>,
        container_paths: Vec<String>,
        unresolved: (usize, usize),
    }

    fn answers(store: &SqliteStore, sid: &str) -> Result<Answers, StoreError> {
        let ids = |v: Vec<SymbolVersion>| v.into_iter().map(|s| s.symbol_id).collect::<Vec<_>>();
        Ok(Answers {
            exact: ids(store.search_symbols_in_snapshot(sid, "helper", 100)?),
            bm25: store
                .search_symbols_bm25_in_snapshot(sid, "helper", &SearchFilter::new(100))?
                .into_iter()
                .map(|s| s.symbol.symbol_id)
                .collect(),
            callers: store.reverse_callers_in_snapshot(sid, TARGET)?,
            grep: ids(store.grep_in_snapshot(sid, "_marker", 100)?),
            first_body: store
                .get_symbol_in_snapshot(sid, "sym_c0_f0")?
                .map(|s| s.body),
            container_paths: store
                .list_containers_in_snapshot(sid, "")?
                .into_iter()
                .map(|c| c.path_meta)
                .collect(),
            unresolved: store.unresolved_edge_stats_in_snapshot(sid, "target")?,
        })
    }

    #[test]
    fn caller_directive_cache_handles_bulk_import_legacy_and_overlay_edits() {
        let mut base = snapshot_at(0);
        let removed = "sym_c0_f0";
        let replaced = "sym_c0_f1";
        let added = "sym_c0_f2";
        for id in [removed, replaced] {
            let symbol = base.symbols.get_mut(id).unwrap();
            symbol.doc = "@sace-calls target".into();
            symbol.rehash();
        }
        base.compute_id();
        let base_expected = BTreeMap::from([
            (removed.into(), BTreeSet::from(["target".into()])),
            (replaced.into(), BTreeSet::from(["target".into()])),
        ]);
        let root = Commit::new(
            vec![],
            base.snapshot_id.clone(),
            "bulk-test",
            0,
            BTreeSet::new(),
        );
        let path = temp_db("caller-directives.db");
        let mut store = SqliteStore::open(&path, 0).unwrap();
        let (_, root_id) = store
            .bulk_initial_import(base.clone(), root, "main")
            .unwrap();
        let initial: String = store
            .conn()
            .query_row(
                "SELECT payload FROM initial_caller_directives WHERE snapshot_id = ?1",
                [&base.snapshot_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<sace_engine::graph_audit::CallerDirectives>(&initial).unwrap(),
            base_expected
        );

        // A read-only open can still answer from a database with no derived table.
        store
            .conn()
            .execute_batch(
                "DROP TABLE initial_caller_directives; DELETE FROM head_bodies_fts_synced;",
            )
            .unwrap();
        drop(store);
        let reader = SqliteStore::open_status_reader(&path).unwrap();
        assert_eq!(
            reader
                .caller_directives_in_snapshot(&base.snapshot_id)
                .unwrap(),
            base_expected
        );
        drop(reader);

        // A normal open repairs the table; the immutable base result is cached from one scan.
        let mut store = SqliteStore::open(&path, 0).unwrap();
        assert_eq!(
            store
                .caller_directives_in_snapshot(&base.snapshot_id)
                .unwrap(),
            base_expected
        );

        store.cas_ref("feature", None, root_id.clone()).unwrap();
        let mut branch = base.clone();
        let removed_symbol = branch.symbols.get_mut(removed).unwrap();
        removed_symbol.alive = false;
        removed_symbol.rehash();
        let replaced_symbol = branch.symbols.get_mut(replaced).unwrap();
        replaced_symbol.doc.clear();
        replaced_symbol.rehash();
        let added_symbol = branch.symbols.get_mut(added).unwrap();
        added_symbol.body.push_str("\n// @sace-dynamic new_target");
        added_symbol.rehash();
        branch.compute_id();
        let updates = [removed, replaced, added]
            .into_iter()
            .map(|id| (id.to_string(), branch.symbols[id].clone()))
            .collect();
        let commit = Commit::new(
            vec![root_id.clone()],
            branch.snapshot_id.clone(),
            "writer",
            1,
            BTreeSet::new(),
        );
        store
            .commit_delta_full(DeltaCommit {
                ref_name: "feature",
                expected_parent_commit: &root_id,
                parent_snapshot_id: &base.snapshot_id,
                new_snapshot_id: &branch.snapshot_id,
                commit: &commit,
                delta_symbols: &updates,
                delta_containers: &BTreeMap::new(),
                deleted_containers: &BTreeSet::new(),
                pins: CommitPins::NONE,
            })
            .unwrap();
        assert_eq!(
            store
                .caller_directives_in_snapshot(&branch.snapshot_id)
                .unwrap(),
            BTreeMap::from([(added.into(), BTreeSet::from(["new_target".into()]))])
        );
        assert_eq!(
            store
                .caller_directives_in_snapshot(&base.snapshot_id)
                .unwrap(),
            base_expected
        );
    }

    #[test]
    fn caller_directives_resolve_legacy_manifest_deltas() {
        let base = snapshot_at(0);
        let mut edited = base.clone();
        let id = "sym_c0_f0";
        let symbol = edited.symbols.get_mut(id).unwrap();
        symbol.doc = "@sace-calls target".into();
        symbol.rehash();
        edited.compute_id();
        let snapshots = [base, edited, snapshot_at(2)];
        let root = Commit::new(
            vec![],
            snapshots[0].snapshot_id.clone(),
            "bulk-test",
            0,
            BTreeSet::new(),
        );
        let path = temp_db("legacy-directive-delta.db");
        let mut store = SqliteStore::open(&path, 0).unwrap();
        let (_, root_id) = store
            .bulk_initial_import(snapshots[0].clone(), root, "main")
            .unwrap();
        let edit_commit = commit_step(&mut store, &snapshots, 1, &root_id);
        commit_step(&mut store, &snapshots, 2, &edit_commit);

        let edited_id = &snapshots[1].snapshot_id;
        let conn = store.conn();
        conn.execute(
            "UPDATE snapshots SET sym_hashes = json_object(?2, (
                SELECT version_hash FROM snapshot_sym_deltas WHERE snapshot_id = ?1 AND symbol_id = ?2
             )) WHERE snapshot_id = ?1",
            params![edited_id, id],
        )
        .unwrap();
        assert_eq!(
            conn.execute(
                "DELETE FROM snapshot_sym_deltas WHERE snapshot_id = ?1 AND symbol_id = ?2",
                params![edited_id, id],
            )
            .unwrap(),
            1
        );
        drop(conn);

        let reader = SqliteStore::open_status_reader(&path).unwrap();
        assert_eq!(
            reader.caller_directives_in_snapshot(edited_id).unwrap(),
            BTreeMap::from([(id.into(), BTreeSet::from(["target".into()]))])
        );
    }

    #[test]
    fn caller_directive_unpooled_reads_can_pin_a_wal_view() {
        let path = temp_db("directive-pinned.db");
        let snapshots = [snapshot_at(0), snapshot_at(1)];
        let mut writer = SqliteStore::open_with_pool(&path, 0, 0).unwrap();
        let root = writer.ensure_root(snapshots[0].clone(), "main").unwrap();
        let reader = SqliteStore::open_with_pool(&path, 0, 0).unwrap();
        let mut conn = reader.read_conn();
        assert!(conn.is_autocommit());
        conn.pin_transaction().unwrap();
        assert!(!conn.is_autocommit());
        let indexed_snapshot =
            |conn: &Connection| SqliteStore::index_snapshot(conn, "main").unwrap().unwrap();
        assert_eq!(indexed_snapshot(&conn), snapshots[0].snapshot_id);
        commit_step(&mut writer, &snapshots, 1, &root);
        assert_eq!(indexed_snapshot(&conn), snapshots[0].snapshot_id);
        drop(conn);
        let conn = reader.read_conn();
        assert!(conn.is_autocommit());
        assert_eq!(indexed_snapshot(&conn), snapshots[1].snapshot_id);
    }

    #[test]
    fn bulk_initial_import_matches_legacy_tables_and_queries() {
        let mut snapshot = snapshot_at(2);
        let dead = snapshot.symbols.get_mut("sym_c0_f1").unwrap();
        dead.alive = false;
        dead.rehash();
        let dead = dead.clone();
        snapshot
            .symbols
            .insert("sym_dead_alias".into(), dead.clone());
        let changed = snapshot.symbols.get_mut("sym_c0_f2").unwrap();
        changed.version_hash.clone_from(&dead.version_hash);
        changed.sym_ver += 1;
        changed.parent_id = Some(TARGET.into());
        changed.refs.insert(DependencyEdge {
            to: "external".into(),
            kind: EdgeKind::Unresolved,
        });
        changed.refs.insert(DependencyEdge {
            to: TARGET.into(),
            kind: EdgeKind::TypeRef,
        });
        snapshot.compute_id();
        let root = Commit::new(
            vec![],
            snapshot.snapshot_id.clone(),
            "bulk-test",
            0,
            BTreeSet::new(),
        );
        let path = temp_db("bulk-initial.db");
        let mut bulk = SqliteStore::open(&path, 0).unwrap();
        let mut legacy = SqliteStore::open_in_memory(0).unwrap();
        let sid = legacy.put_snapshot(snapshot.clone()).unwrap();
        let cid = legacy.put_commit(root.clone()).unwrap();
        legacy.cas_ref("main", None, cid.clone()).unwrap();

        let mut without_id = snapshot.clone();
        without_id.snapshot_id.clear();
        assert_eq!(
            bulk.bulk_initial_import(without_id, root.clone(), "main")
                .unwrap(),
            (sid.clone(), cid.clone())
        );
        assert!(matches!(
            bulk.bulk_initial_import(snapshot.clone(), root, "main"),
            Err(StoreError::Backend(_))
        ));
        let pragma = |name| {
            bulk.conn()
                .pragma_query_value(None, name, |row| row.get::<_, i64>(0))
                .unwrap()
        };
        assert_eq!(pragma("synchronous"), 1);
        assert_eq!(pragma("cache_size"), -16384);
        assert_eq!(
            std::fs::metadata(path.with_extension("db-wal"))
                .unwrap()
                .len(),
            0
        );
        drop(bulk);
        let bulk = SqliteStore::open(&path, 0).unwrap();
        assert_eq!(bulk.get_ref("main").unwrap(), cid);
        assert_eq!(
            bulk.get_commit(&cid).unwrap(),
            legacy.get_commit(&cid).unwrap()
        );
        assert_eq!(bulk.get_snapshot(&sid).unwrap(), snapshot);
        assert_eq!(
            bulk.get_snapshot(&sid).unwrap(),
            legacy.get_snapshot(&sid).unwrap()
        );
        assert_eq!(
            answers(&bulk, &sid).unwrap(),
            answers(&legacy, &sid).unwrap()
        );
        assert!(answers(&bulk, &sid).unwrap().callers.contains("sym_c0_f2"));
        assert!(!answers(&bulk, &sid).unwrap().callers.contains("sym_c0_f1"));

        let conn = bulk.conn();
        let legacy_conn = legacy.conn();
        for table in [
            "symbol_blobs",
            "container_blobs",
            "snapshot_symbols",
            "snapshot_containers",
            "head_refs_synced",
            "head_symbols",
            "head_containers",
            "head_edges",
            "head_symbols_fts",
            "head_unresolved_edges",
        ] {
            let rows = |conn: &Connection| {
                let mut stmt = conn
                    .prepare(&format!("SELECT * FROM {table} ORDER BY 1, 2"))
                    .unwrap();
                let columns = stmt.column_count();
                stmt.query_map([], |row| {
                    (0..columns)
                        .map(|index| row.get::<_, rusqlite::types::Value>(index))
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
            };
            assert_eq!(rows(&conn), rows(&legacy_conn), "{table}");
        }
        let indexes = |conn: &Connection| {
            conn.prepare("SELECT sql FROM sqlite_master WHERE type = 'index' AND sql IS NOT NULL ORDER BY name")
                .unwrap().query_map([], |row| row.get::<_, String>(0)).unwrap()
                .collect::<rusqlite::Result<Vec<_>>>().unwrap()
        };
        let actual_indexes = indexes(&conn);
        assert_eq!(actual_indexes, indexes(&legacy_conn));
        for name in [
            "idx_ss_ctr",
            "idx_sc_path",
            "idx_hs_ctr",
            "idx_hs_scope",
            "idx_hs_name",
            "idx_hc_path",
            "idx_he_rev",
        ] {
            assert!(
                actual_indexes
                    .iter()
                    .any(|sql| sql.split_whitespace().nth(2) == Some(name)),
                "missing {name}"
            );
        }
        assert_eq!(
            conn.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
        drop(conn);
        drop(bulk);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn bulk_initial_import_restores_settings_and_rolls_back_sql_error() {
        let mut store = SqliteStore::open_in_memory(0).unwrap();
        let snapshot = snapshot_at(1);
        let root = Commit::new(
            vec![],
            snapshot.snapshot_id.clone(),
            "bulk-test",
            0,
            BTreeSet::new(),
        );
        store
            .conn()
            .execute_batch(
                "CREATE TRIGGER fail_head_insert BEFORE INSERT ON head_edges
             BEGIN SELECT RAISE(ABORT, 'injected head failure'); END;",
            )
            .unwrap();
        let error = store
            .bulk_initial_import(snapshot.clone(), root.clone(), "main")
            .unwrap_err();
        assert!(error.to_string().contains("injected head failure"));
        assert!(store.is_empty_for_initial_import().unwrap());
        let conn = store.conn();
        assert_eq!(
            conn.pragma_query_value(None, "synchronous", |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            conn.pragma_query_value(None, "cache_size", |row| row.get::<_, i64>(0))
                .unwrap(),
            -16384
        );
        conn.execute_batch("DROP TRIGGER fail_head_insert").unwrap();
        drop(conn);
        store.bulk_initial_import(snapshot, root, "main").unwrap();
    }

    #[test]
    fn bulk_initial_import_rejects_a_busy_checkpoint() {
        let path = temp_db("bulk-checkpoint-busy.db");
        let mut store = SqliteStore::open_with_pool(&path, 0, 0).unwrap();
        store
            .conn()
            .busy_timeout(std::time::Duration::ZERO)
            .unwrap();
        let reader = Connection::open(&path).unwrap();
        reader
            .execute_batch("BEGIN; SELECT count(*) FROM snapshots;")
            .unwrap();

        let snapshot = snapshot_at(1);
        let root = Commit::new(
            vec![],
            snapshot.snapshot_id.clone(),
            "bulk-test",
            0,
            BTreeSet::new(),
        );
        let error = store
            .bulk_initial_import(snapshot, root, "main")
            .unwrap_err();
        assert!(
            matches!(error, StoreError::Backend(message) if message.contains("checkpoint incomplete"))
        );
        assert_eq!(
            store
                .conn()
                .pragma_query_value(None, "synchronous", |row| row.get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(store.cache().len(), 0);
        drop(reader);
        drop(store);
        std::fs::remove_file(path).unwrap();
    }

    fn temp_db(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sace-read-pool-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        path
    }

    #[test]
    fn pool_is_sized_per_backing_and_read_only() {
        assert_eq!(SqliteStore::open_in_memory(0).unwrap().read_pool_size(), 0);
        assert_eq!(
            SqliteStore::open(":memory:", 0).unwrap().read_pool_size(),
            0
        );
        let path = temp_db("sizes.sace.db");
        let store = SqliteStore::open(&path, 0).unwrap();
        assert_eq!(store.read_pool_size(), DEFAULT_READ_POOL_SIZE);
        assert_eq!(
            SqliteStore::open_with_pool(&path, 0, 0)
                .unwrap()
                .read_pool_size(),
            0
        );
        let conn = store.read_conn();
        assert!(
            conn.execute("DELETE FROM refs", []).is_err(),
            "pooled connections are query_only"
        );
    }

    #[test]
    fn sixteen_pooled_readers_race_a_writer_without_busy_or_inconsistency() {
        let _guard = HEAVY_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let snaps: Vec<Snapshot> = (0..=STEPS).map(snapshot_at).collect();

        // Oracle: the writer-connection path, answers recorded while each snapshot is HEAD.
        let mut oracle = SqliteStore::open_in_memory(0).unwrap();
        let mut commits = vec![oracle.ensure_root(snaps[0].clone(), "main").unwrap()];
        let mut expected = vec![answers(&oracle, &snaps[0].snapshot_id).unwrap()];
        for step in 1..=STEPS {
            let cid = commit_step(&mut oracle, &snaps, step, &commits[step - 1]);
            commits.push(cid);
            expected.push(answers(&oracle, &snaps[step].snapshot_id).unwrap());
        }
        // Precondition: HEAD-index and historical paths agree, so a reader may hit either.
        for (step, snap) in snaps.iter().enumerate() {
            assert_eq!(
                answers(&oracle, &snap.snapshot_id).unwrap(),
                expected[step],
                "step {step}"
            );
        }
        assert!(
            expected.windows(2).all(|w| w[0] != w[1]),
            "every step must answer differently"
        );

        let path = temp_db("race.sace.db");
        let mut writer = SqliteStore::open_with_pool(&path, 0, 0).unwrap();
        assert_eq!(
            writer.ensure_root(snaps[0].clone(), "main").unwrap(),
            commits[0]
        );
        let readers = SqliteStore::open_with_pool(&path, 0, 4).unwrap();
        assert_eq!(readers.read_pool_size(), 4);

        let published = AtomicUsize::new(0);
        let checks = AtomicUsize::new(0);
        let finished = AtomicUsize::new(0);
        let failures: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let head_of = |cid: &str| commits.iter().position(|c| c == cid);
        std::thread::scope(|s| {
            let (published, checks, finished, snaps, commits) =
                (&published, &checks, &finished, &snaps, &commits);
            s.spawn(move || {
                for step in 1..=STEPS {
                    // Interleave: let the readers make progress against every HEAD.
                    while checks.load(Ordering::Acquire) < step * READERS * 2
                        && finished.load(Ordering::Acquire) < READERS
                    {
                        std::thread::yield_now();
                    }
                    let cid = commit_step(&mut writer, snaps, step, &commits[step - 1]);
                    assert_eq!(cid, commits[step]);
                    published.store(step, Ordering::Release);
                }
            });
            for t in 0..READERS {
                let (readers, expected, failures, head_of) =
                    (&readers, &expected, &failures, &head_of);
                s.spawn(move || {
                    for round in 0..ROUNDS {
                        let hi = published.load(Ordering::Acquire);
                        let step = (t * 7 + round * 3) % (hi + 1);
                        let fail = |msg: String| lock(failures).push(msg);
                        match answers(readers, &snaps[step].snapshot_id) {
                            Ok(got) if got == expected[step] => {}
                            Ok(got) => {
                                fail(format!("reader {t} round {round} step {step}: {got:?}"));
                            }
                            Err(e) => fail(format!("reader {t} round {round} step {step}: {e}")),
                        }
                        // HEAD-following read: resolve `main` then query its snapshot.
                        let head = readers
                            .get_ref("main")
                            .and_then(|cid| readers.get_commit(&cid));
                        match head.map(|c| (head_of(&c.commit_id), c.snapshot_id)) {
                            Ok((Some(i), sid)) => match answers(readers, &sid) {
                                Ok(got) if got == expected[i] => {}
                                Ok(got) => fail(format!("reader {t} HEAD step {i}: {got:?}")),
                                Err(e) => fail(format!("reader {t} HEAD step {i}: {e}")),
                            },
                            Ok((None, sid)) => {
                                fail(format!("reader {t}: unknown HEAD snapshot {sid}"));
                            }
                            Err(e) => fail(format!("reader {t}: HEAD lookup: {e}")),
                        }
                        checks.fetch_add(1, Ordering::AcqRel);
                    }
                    finished.fetch_add(1, Ordering::AcqRel);
                });
            }
        });

        let failures = failures.into_inner().unwrap();
        assert!(
            failures.is_empty(),
            "{} failures, first: {:?}",
            failures.len(),
            failures.first()
        );
        assert_eq!(checks.load(Ordering::Acquire), READERS * ROUNDS);
        assert_eq!(published.load(Ordering::Acquire), STEPS);
        assert_eq!(readers.get_ref("main").unwrap(), commits[STEPS]);
    }

    /// The invariant the pooled read transaction exists for: every statement of ONE lease sees the
    /// same WAL snapshot, so a `head_refs_synced` check and the `head_*` query it guards cannot
    /// straddle a commit. Without the per-lease `BEGIN`, the second check below sees step 1.
    #[test]
    fn a_lease_pins_one_wal_snapshot_across_a_concurrent_commit() {
        let snaps: Vec<Snapshot> = (0..=1).map(snapshot_at).collect();
        let (s0, s1) = (&snaps[0].snapshot_id, &snaps[1].snapshot_id);
        let path = temp_db("pin.sace.db");
        let mut writer = SqliteStore::open_with_pool(&path, 0, 0).unwrap();
        let root = writer.ensure_root(snaps[0].clone(), "main").unwrap();
        let readers = SqliteStore::open_with_pool(&path, 0, 1).unwrap();

        let lease = readers.read_conn();
        let synced = |c: &Connection, sid: &str| SqliteStore::find_synced_head_ref(c, sid);
        assert_eq!(synced(&lease, s0).as_deref(), Some("main"));
        let next = commit_step(&mut writer, &snaps, 1, &root);
        assert_eq!(
            synced(&lease, s0).as_deref(),
            Some("main"),
            "lease must keep its snapshot"
        );
        assert_eq!(synced(&lease, s1), None);
        drop(lease);

        let lease = readers.read_conn();
        assert_eq!(
            synced(&lease, s1).as_deref(),
            Some("main"),
            "a new lease sees the commit"
        );
        assert_eq!(synced(&lease, s0), None);
        drop(lease);
        assert_eq!(readers.get_ref("main").unwrap(), next);
    }
}

#[cfg(test)]
mod delete_ref_tests {
    //! `delete_ref` removes the ref AND every materialized per-ref HEAD index row (issue #7).

    use super::*;
    use sace_model::{Contract, DependencyEdge};

    /// Every table keyed by `ref_name` that `delete_ref` must purge.
    const PER_REF_TABLES: [&str; 10] = [
        "head_refs_synced",
        "head_symbols",
        "head_containers",
        "head_edges",
        "head_symbols_fts",
        "head_bodies_fts_synced",
        "head_bodies_fts_ids",
        "head_search_fts_synced",
        "head_search_fts_ids",
        "head_unresolved_edges",
    ];

    fn rows(store: &SqliteStore, ref_name: &str) -> BTreeMap<&'static str, i64> {
        let conn = store.conn();
        PER_REF_TABLES
            .iter()
            .map(|t| {
                let n = conn
                    .query_row(
                        &format!("SELECT COUNT(*) FROM {t} WHERE ref_name = ?1"),
                        params![ref_name],
                        |r| r.get(0),
                    )
                    .unwrap();
                (*t, n)
            })
            .collect()
    }

    fn root() -> Snapshot {
        let mut sv = SymbolVersion {
            symbol_id: "sym_alpha".into(),
            alive: true,
            language: "rust".into(),
            kind: "function".into(),
            display_name: "alpha_fn".into(),
            namespace: "value".into(),
            container_id: "ctr_a".into(),
            parent_id: None,
            visibility: "pub".into(),
            body: "fn alpha_fn() { beta_fn(); }".into(),
            doc: String::new(),
            contract: Contract::new("rust", "fn alpha_fn();"),
            refs: BTreeSet::from([DependencyEdge {
                to: "beta_fn".into(),
                kind: EdgeKind::Unresolved,
            }]),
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
        let mut ctr = Container::new("ctr_a", "rust", "module", "src/a.rs", false);
        ctr.members.push(sv.symbol_id.clone());
        ctr.rehash();
        Snapshot::from_maps(
            BTreeMap::from([(sv.symbol_id.clone(), sv)]),
            BTreeMap::from([(ctr.container_id.clone(), ctr)]),
        )
    }

    #[test]
    fn delete_ref_drops_the_ref_and_every_per_ref_head_index_row() {
        let mut store = SqliteStore::open_in_memory(4).unwrap();
        let commit = store.ensure_root(root(), "main").unwrap();
        let main_before = rows(&store, "main");
        assert_eq!(main_before["head_refs_synced"], 1, "{main_before:?}");
        assert!(main_before["head_symbols"] >= 1, "{main_before:?}");

        // A branch at main's HEAD shares main's index (#74): it owns no row at all.
        store.cas_ref("proto/x", None, commit.clone()).unwrap();
        assert!(rows(&store, "proto/x").values().all(|n| *n == 0));
        assert_eq!(rows(&store, "main"), main_before);

        // A database written before #74 holds a full per-branch copy: `delete_ref` purges it.
        let snap = store.get_commit(&commit).unwrap().snapshot_id;
        {
            let mut conn = store.conn();
            let tx = conn.transaction().unwrap();
            SqliteStore::rebuild_head_index_in_tx(&tx, "proto/x", &snap).unwrap();
            tx.commit().unwrap();
        }
        assert_eq!(
            rows(&store, "proto/x"),
            main_before,
            "a complete legacy copy"
        );

        assert_eq!(store.delete_ref("proto/x").unwrap(), commit);
        let after = rows(&store, "proto/x");
        assert!(after.values().all(|n| *n == 0), "leaked rows: {after:?}");
        assert_eq!(
            rows(&store, "main"),
            main_before,
            "main's indexes untouched"
        );
        assert!(matches!(
            store.get_ref("proto/x"),
            Err(StoreError::RefNotFound(_))
        ));
        assert!(!store.list_refs().contains_key("proto/x"));
        assert!(matches!(
            store.delete_ref("proto/x"),
            Err(StoreError::RefNotFound(_))
        ));

        // Re-created under the same name, the branch shares main's index again.
        store.cas_ref("proto/x", None, commit).unwrap();
        assert!(rows(&store, "proto/x").values().all(|n| *n == 0));
        assert_eq!(rows(&store, "main"), main_before);

        // Deleting the LAST ref at a snapshot purges its shared index.
        store.delete_ref("main").unwrap();
        store.delete_ref("proto/x").unwrap();
        let gone = rows(&store, "main");
        assert!(gone.values().all(|n| *n == 0), "leaked rows: {gone:?}");
    }
}

#[cfg(test)]
mod shared_head_index_tests {
    //! Zero-copy HEAD index sharing across refs (issue #74) and O(k) overlays for diverged refs
    //! (issue #77): forking a branch copies no `head_*` row, a branch's first commit writes only
    //! its delta, every ref-HEAD snapshot keeps exactly one index (none once no ref or overlay
    //! needs it), and every read on every ref equals an independent single-ref oracle store.

    use super::*;
    use sace_model::{Contract, DependencyEdge};

    const SYMBOLS: usize = 2_000;
    const PER_CONTAINER: usize = 50;
    const BRANCHES: [&str; 5] = ["b0", "b1", "b2", "b3", "b4"];
    const TARGET: &str = "sym_00000";

    /// `SYMBOLS` symbols (a third call `TARGET`); the ones in `changed` are renamed to
    /// `variant_{variant}_fn_{i}`, stop calling `TARGET` and carry a variant-specific marker.
    fn snapshot(variant: &str, changed: &[usize]) -> Snapshot {
        let mut symbols = BTreeMap::new();
        let mut containers: BTreeMap<ContainerId, Container> = BTreeMap::new();
        for i in 0..SYMBOLS {
            let cid = format!("ctr_{:03}", i / PER_CONTAINER);
            let edited = changed.contains(&i);
            let name = if edited {
                format!("variant_{variant}_fn_{i}")
            } else {
                format!("helper_fn_{i}")
            };
            let calls = i > 0 && !edited && i % 3 == 0;
            let refs = if calls {
                BTreeSet::from([DependencyEdge {
                    to: TARGET.into(),
                    kind: EdgeKind::Calls,
                }])
            } else {
                BTreeSet::from([DependencyEdge {
                    to: format!("missing_{}", i % 7),
                    kind: EdgeKind::Unresolved,
                }])
            };
            let body = if edited {
                format!("fn {name}() {{ variant_{variant}_marker(); }}")
            } else if calls {
                format!("fn {name}() {{ helper_fn_0(); }}")
            } else {
                format!("fn {name}() {{}}")
            };
            let mut sv = SymbolVersion {
                symbol_id: format!("sym_{i:05}"),
                alive: true,
                language: "rust".into(),
                kind: "function".into(),
                display_name: name.clone(),
                namespace: "value".into(),
                container_id: cid.clone(),
                parent_id: None,
                visibility: "pub".into(),
                body,
                doc: String::new(),
                contract: Contract::new("rust", format!("fn {name}();")),
                refs,
                order_rank: i as u64,
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
                source_line: None,
            };
            sv.rehash();
            containers
                .entry(cid.clone())
                .or_insert_with(|| {
                    Container::new(
                        cid.clone(),
                        "rust",
                        "module",
                        format!("src/{cid}.rs"),
                        false,
                    )
                })
                .members
                .push(sv.symbol_id.clone());
            symbols.insert(sv.symbol_id.clone(), sv);
        }
        for ctr in containers.values_mut() {
            ctr.rehash();
        }
        Snapshot::from_maps(symbols, containers)
    }

    /// Commit `new` on `ref_name` (HEAD `parent`, at `old`) via the production O(k) delta path.
    fn commit_on(
        store: &mut SqliteStore,
        ref_name: &str,
        parent: &str,
        old: &Snapshot,
        new: &Snapshot,
    ) -> CommitId {
        let delta_symbols: BTreeMap<SymbolId, SymbolVersion> = new
            .symbols
            .iter()
            .filter(|(id, sv)| {
                old.symbols.get(*id).map(|o| &o.version_hash) != Some(&sv.version_hash)
            })
            .map(|(id, sv)| (id.clone(), sv.clone()))
            .collect();
        let delta_containers: BTreeMap<ContainerId, Container> = new
            .containers
            .iter()
            .filter(|(id, c)| {
                old.containers.get(*id).map(|o| &o.container_hash) != Some(&c.container_hash)
            })
            .map(|(id, c)| (id.clone(), c.clone()))
            .collect();
        let commit = Commit::new(
            vec![parent.to_string()],
            new.snapshot_id.clone(),
            ref_name,
            store.get_commit(parent).map_or(1, |p| p.seq + 1),
            delta_symbols.keys().cloned().collect(),
        );
        store
            .commit_delta_full(DeltaCommit {
                ref_name,
                expected_parent_commit: parent,
                parent_snapshot_id: &old.snapshot_id,
                new_snapshot_id: &new.snapshot_id,
                commit: &commit,
                delta_symbols: &delta_symbols,
                delta_containers: &delta_containers,
                deleted_containers: &BTreeSet::new(),
                pins: CommitPins::NONE,
            })
            .unwrap()
    }

    #[derive(Debug, PartialEq, Eq)]
    struct Answers {
        exact: Vec<SymbolId>,
        bm25: BTreeSet<SymbolId>,
        callers: BTreeSet<SymbolId>,
        grep: Vec<SymbolId>,
        body: Option<String>,
        containers: usize,
        members: usize,
        unresolved: (usize, usize),
    }

    fn answers(store: &SqliteStore, sid: &str) -> Answers {
        let ids = |v: Vec<SymbolVersion>| v.into_iter().map(|s| s.symbol_id).collect::<Vec<_>>();
        Answers {
            exact: ids(store
                .search_symbols_in_snapshot(sid, "variant_", 100)
                .unwrap()),
            bm25: store
                .search_symbols_bm25_in_snapshot(sid, "variant", &SearchFilter::new(100))
                .unwrap()
                .into_iter()
                .map(|s| s.symbol.symbol_id)
                .collect(),
            callers: store.reverse_callers_in_snapshot(sid, TARGET).unwrap(),
            grep: ids(store.grep_in_snapshot(sid, "_marker(", 100).unwrap()),
            body: store
                .get_symbol_in_snapshot(sid, "sym_00005")
                .unwrap()
                .map(|s| s.body),
            containers: store.container_count_in_snapshot(sid).unwrap(),
            members: store
                .container_members_in_snapshot(sid, "ctr_000")
                .unwrap()
                .len(),
            unresolved: store
                .unresolved_edge_stats_in_snapshot(sid, "missing_3")
                .unwrap(),
        }
    }

    /// Answers of a fresh single-ref store whose only HEAD index was built for `snap`.
    fn oracle(snap: &Snapshot) -> Answers {
        let mut store = SqliteStore::open_in_memory(0).unwrap();
        store.ensure_root(snap.clone(), "main").unwrap();
        answers(&store, &snap.snapshot_id)
    }

    fn count(store: &SqliteStore, sql: &str) -> i64 {
        store.conn().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn keys_at(store: &SqliteStore, sid: &str) -> Vec<String> {
        store
            .conn()
            .prepare(
                "SELECT ref_name FROM head_refs_synced WHERE snapshot_id = ?1 ORDER BY ref_name",
            )
            .unwrap()
            .query_map(params![sid], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn head_of(store: &SqliteStore, ref_name: &str) -> SnapshotId {
        let cid = store.get_ref(ref_name).unwrap();
        store.get_commit(&cid).unwrap().snapshot_id
    }

    /// Overlay keys (`head_overlays.ov_key`) serving `sid`.
    fn overlays_at(store: &SqliteStore, sid: &str) -> Vec<String> {
        store
            .conn()
            .prepare("SELECT ov_key FROM head_overlays WHERE snapshot_id = ?1 ORDER BY ov_key")
            .unwrap()
            .query_map(params![sid], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// Exactly one index (materialized or overlay) per ref-HEAD snapshot; a materialized index
    /// elsewhere only as the base of an overlay; overlays only at ref HEADs over a materialized
    /// base; no `head_*` row or mask under an unknown key.
    fn assert_no_orphans(store: &SqliteStore, ctx: &str) {
        let heads: BTreeSet<SnapshotId> = store
            .list_refs()
            .values()
            .map(|cid| store.get_commit(cid).unwrap().snapshot_id)
            .collect();
        let conn = store.conn();
        let synced: Vec<(String, String)> = conn
            .prepare("SELECT ref_name, snapshot_id FROM head_refs_synced")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let overlays: Vec<(String, String, String)> = conn
            .prepare("SELECT ov_key, base_key, snapshot_id FROM head_overlays")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let bases: BTreeSet<&String> = overlays.iter().map(|(_, b, _)| b).collect();
        for head in &heads {
            let n = synced.iter().filter(|(_, s)| s == head).count()
                + overlays.iter().filter(|(_, _, s)| s == head).count();
            assert_eq!(
                n, 1,
                "{ctx}: HEAD {head} has {n} indexes: {synced:?} {overlays:?}"
            );
        }
        for (key, sid) in &synced {
            assert!(
                heads.contains(sid) || bases.contains(key),
                "{ctx}: orphan index {key} at {sid} ({synced:?} vs heads {heads:?})"
            );
        }
        let materialized: BTreeSet<&String> = synced.iter().map(|(k, _)| k).collect();
        for (ov, base, sid) in &overlays {
            assert!(heads.contains(sid), "{ctx}: orphan overlay {ov}");
            assert!(
                materialized.contains(base),
                "{ctx}: overlay {ov} lost base {base}"
            );
        }
        let keys: BTreeSet<&String> = materialized
            .into_iter()
            .chain(overlays.iter().map(|(k, _, _)| k))
            .collect();
        for (table, col) in [
            ("head_symbols", "ref_name"),
            ("head_containers", "ref_name"),
            ("head_edges", "ref_name"),
            ("head_symbols_fts", "ref_name"),
            ("head_bodies_fts_synced", "ref_name"),
            ("head_bodies_fts_ids", "ref_name"),
            ("head_search_fts_synced", "ref_name"),
            ("head_search_fts_ids", "ref_name"),
            ("head_unresolved_edges", "ref_name"),
            ("head_overlay_masks", "ov_key"),
        ] {
            let found: Vec<String> = conn
                .prepare(&format!("SELECT DISTINCT {col} FROM {table}"))
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert!(
                found.iter().all(|k| keys.contains(k)),
                "{ctx}: {table} rows under unknown keys {found:?} (known {keys:?})"
            );
        }
    }

    fn temp_db(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sace-shared-head-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        path
    }

    /// Main database file size with the WAL folded in.
    fn db_bytes(store: &SqliteStore, path: &Path) -> u64 {
        store
            .conn()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        std::fs::metadata(path).unwrap().len()
    }

    #[test]
    fn five_forked_branches_share_one_head_index_and_read_like_an_oracle() {
        let _guard = HEAVY_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let symbols = i64::try_from(SYMBOLS).unwrap();
        let s0 = snapshot("zero", &[]);
        let (o0, s0_id) = (oracle(&s0), s0.snapshot_id.clone());
        let path = temp_db("fork.sace.db");
        let mut store = SqliteStore::open_with_pool(&path, 0, 0).unwrap();
        let root = store.ensure_root(s0.clone(), "main").unwrap();
        assert_eq!(count(&store, "SELECT COUNT(*) FROM head_symbols"), symbols);
        let bytes_before = db_bytes(&store, &path);

        // Fork: O(1), zero `head_*` rows copied. Only the five `refs` rows change.
        let changes_before = store.conn().total_changes();
        #[expect(
            clippy::disallowed_methods,
            reason = "benchmark timing of the fork, reported only"
        )]
        let started = std::time::Instant::now();
        for b in BRANCHES {
            store.cas_ref(b, None, root.clone()).unwrap();
        }
        let fork_elapsed = started.elapsed();
        assert_eq!(
            store.conn().total_changes() - changes_before,
            BRANCHES.len() as u64,
            "forking must write only the refs rows"
        );
        eprintln!(
            "#74 fork of {} branches over {SYMBOLS} symbols: {fork_elapsed:?}",
            BRANCHES.len()
        );
        assert_eq!(count(&store, "SELECT COUNT(*) FROM head_symbols"), symbols);
        assert_eq!(count(&store, "SELECT COUNT(*) FROM head_refs_synced"), 1);
        let growth = db_bytes(&store, &path).saturating_sub(bytes_before);
        assert!(
            growth < 100_000,
            "5 forks grew the database by {growth} bytes"
        );
        for r in std::iter::once("main").chain(BRANCHES) {
            assert_eq!(head_of(&store, r), s0_id);
            assert_eq!(answers(&store, &s0_id), o0, "ref {r}");
        }
        assert_no_orphans(&store, "fork");

        // b4 diverges first while main stays: b4 gets an O(k) overlay over main's untouched
        // index (#77), never a full copy.
        let sb = snapshot("beta", &[3, 77, 1_500]);
        let ob = oracle(&sb);
        let b4_head = commit_on(&mut store, "b4", &root, &s0, &sb);
        assert_eq!(keys_at(&store, &s0_id), ["main"]);
        assert!(keys_at(&store, &sb.snapshot_id).is_empty());
        assert_eq!(overlays_at(&store, &sb.snapshot_id), ["b4"]);
        assert_eq!(
            count(&store, "SELECT COUNT(*) FROM head_symbols"),
            symbols + 3
        );
        assert_eq!(answers(&store, &s0_id), o0);
        assert_eq!(answers(&store, &sb.snapshot_id), ob);
        assert_no_orphans(&store, "b4 diverged");

        // main advances in O(k) in place: b4's overlay adopts the 2 pre-images, and b0..b3
        // (left at s0) share one new overlay holding exactly those 2 pre-images.
        let sm = snapshot("alpha", &[5, 900]);
        let om = oracle(&sm);
        let main_head = commit_on(&mut store, "main", &root, &s0, &sm);
        assert_eq!(keys_at(&store, &sm.snapshot_id), ["main"]);
        assert!(keys_at(&store, &s0_id).is_empty());
        assert_eq!(overlays_at(&store, &s0_id), ["b0"]);
        assert_eq!(
            count(&store, "SELECT COUNT(*) FROM head_symbols"),
            symbols + 3 + 2 + 2
        );
        assert_eq!(answers(&store, &s0_id), o0, "stranded branches");
        assert_eq!(answers(&store, &sm.snapshot_id), om);
        assert_eq!(answers(&store, &sb.snapshot_id), ob);
        assert_no_orphans(&store, "main advanced");

        // A branch left at s0 commits: the shared s0 overlay is copied (O(overlay)), never main.
        // `sc` keeps s0's symbols 5 / 900, so b3's overlay holds them plus its own edit.
        let sc = snapshot("gamma", &[11]);
        let oc = oracle(&sc);
        commit_on(&mut store, "b3", &root, &s0, &sc);
        assert!(keys_at(&store, &sc.snapshot_id).is_empty());
        assert_eq!(overlays_at(&store, &sc.snapshot_id), ["b3"]);
        assert_eq!(answers(&store, &sc.snapshot_id), oc);
        assert_eq!(answers(&store, &s0_id), o0, "b0..b2 still at s0");
        assert_no_orphans(&store, "b3 diverged");

        // Deleting 4 branches leaves main and b4 intact and purges the s0 / b3 overlays.
        for b in &BRANCHES[..4] {
            store.delete_ref(b).unwrap();
            assert_no_orphans(&store, b);
        }
        assert_eq!(
            count(&store, "SELECT COUNT(*) FROM head_symbols"),
            symbols + 5
        );
        assert_eq!(answers(&store, &sm.snapshot_id), om);
        assert_eq!(answers(&store, &sb.snapshot_id), ob);

        // The owner of a shared index is deleted while a sharer remains: the index survives.
        store.cas_ref("e", None, b4_head).unwrap();
        store.delete_ref("b4").unwrap();
        assert_eq!(overlays_at(&store, &sb.snapshot_id), ["b4"]);
        assert_eq!(answers(&store, &sb.snapshot_id), ob);
        // Re-creating `b4` elsewhere must not clobber the live key `b4` (serving `e`).
        store.cas_ref("b4", None, root.clone()).unwrap();
        assert_eq!(keys_at(&store, &s0_id), ["b4#1"]);
        assert_eq!(answers(&store, &sb.snapshot_id), ob);
        assert_eq!(answers(&store, &s0_id), o0);
        assert_no_orphans(&store, "b4 re-created");
        store.delete_ref("b4").unwrap();
        store.delete_ref("e").unwrap();
        assert_no_orphans(&store, "sharers deleted");
        assert_eq!(count(&store, "SELECT COUNT(*) FROM head_symbols"), symbols);
        assert_eq!(count(&store, "SELECT COUNT(*) FROM head_refs_synced"), 1);

        // gc_sweep and a reopen keep main's single index exact.
        store.gc_sweep();
        assert_no_orphans(&store, "gc_sweep");
        assert_eq!(answers(&store, &sm.snapshot_id), om);
        drop(store);
        let store = SqliteStore::open_with_pool(&path, 0, 2).unwrap();
        assert_eq!(store.get_ref("main").unwrap(), main_head);
        assert_eq!(answers(&store, &sm.snapshot_id), om);
        assert_no_orphans(&store, "reopened");
    }

    /// Databases written before #74 hold one full index copy per ref: they keep working, a
    /// commit hands each ref its own copy, and `gc_sweep` / `delete_ref` drop the duplicates.
    #[test]
    fn legacy_per_ref_index_copies_migrate_to_one_shared_index() {
        let s0 = snapshot("zero", &[]);
        let sm = snapshot("alpha", &[5]);
        let (o0, om) = (oracle(&s0), oracle(&sm));
        let mut store = SqliteStore::open_in_memory(0).unwrap();
        let root = store.ensure_root(s0.clone(), "main").unwrap();
        let legacy_copy = |store: &SqliteStore, key: &str| {
            let mut conn = store.conn();
            let tx = conn.transaction().unwrap();
            SqliteStore::rebuild_head_index_in_tx(&tx, key, &s0.snapshot_id).unwrap();
            tx.commit().unwrap();
        };
        for b in ["b0", "b1"] {
            store.cas_ref(b, None, root.clone()).unwrap();
            legacy_copy(&store, b);
        }
        assert_eq!(keys_at(&store, &s0.snapshot_id), ["b0", "b1", "main"]);
        assert_eq!(answers(&store, &s0.snapshot_id), o0);

        // main moves: it advances its own copy, the branches keep theirs (no strand, no rebuild).
        commit_on(&mut store, "main", &root, &s0, &sm);
        assert_eq!(keys_at(&store, &sm.snapshot_id), ["main"]);
        assert_eq!(keys_at(&store, &s0.snapshot_id), ["b0"], "one copy kept");
        assert_eq!(answers(&store, &s0.snapshot_id), o0);
        assert_eq!(answers(&store, &sm.snapshot_id), om);
        assert_no_orphans(&store, "main moved");

        // gc_sweep dedups a re-introduced copy and keeps reclaim accounting unchanged.
        legacy_copy(&store, "b1");
        assert_eq!(store.gc_sweep(), 0);
        assert_eq!(keys_at(&store, &s0.snapshot_id), ["b0"]);
        assert_no_orphans(&store, "gc_sweep");

        // delete_ref of the copy's namesake keeps the index while b1 still sits there.
        store.delete_ref("b0").unwrap();
        assert_eq!(keys_at(&store, &s0.snapshot_id), ["b0"]);
        assert_eq!(answers(&store, &s0.snapshot_id), o0);
        store.delete_ref("b1").unwrap();
        assert!(keys_at(&store, &s0.snapshot_id).is_empty());
        assert_no_orphans(&store, "deleted");
        assert_eq!(answers(&store, &sm.snapshot_id), om);
    }

    /// `gc_sweep` must still compact the delta HEAD of a ref left behind without an index, or it
    /// pins that ref's whole delta chain (pre-#74 every HEAD was indexed and compacted).
    #[test]
    fn gc_sweep_compacts_the_delta_head_of_a_stranded_ref() {
        let (s0, s1, s2) = (
            snapshot("zero", &[]),
            snapshot("one", &[7]),
            snapshot("two", &[7, 8]),
        );
        let o1 = oracle(&s1);
        let mut store = SqliteStore::open_in_memory(0).unwrap();
        let root = store.ensure_root(s0.clone(), "main").unwrap();
        let c1 = commit_on(&mut store, "main", &root, &s0, &s1);
        store.cas_ref("feature", None, c1.clone()).unwrap();
        commit_on(&mut store, "main", &c1, &s1, &s2);
        assert!(
            keys_at(&store, &s1.snapshot_id).is_empty(),
            "feature is stranded"
        );

        assert_eq!(store.gc_sweep(), 1, "the root snapshot is reclaimable");
        assert!(!store.has_snapshot(&s0.snapshot_id));
        assert_eq!(answers(&store, &s1.snapshot_id), o1);
        assert_eq!(head_of(&store, "feature"), s1.snapshot_id);
        assert_no_orphans(&store, "gc");
    }
}

#[cfg(test)]
mod overlay_head_index_tests {
    //! O(k) overlay HEAD indexes for diverged refs (issue #77): a branch's first divergent commit
    //! writes only its delta (no full `head_*` copy), `main` keeps advancing in place while every
    //! overlay adopts the pre-images it needs, and every read on every ref equals an independent
    //! single-ref oracle store built from the same snapshot.

    use super::*;
    use sace_model::{Contract, DependencyEdge};

    const TARGET: &str = "sym_00000";

    /// Mutable repository model: `snapshot` derives container members and hashes from it.
    #[derive(Clone)]
    struct Model {
        syms: BTreeMap<SymbolId, SymbolVersion>,
        ctrs: BTreeMap<ContainerId, Container>,
    }

    fn sym(id: &str, name: &str, ctr: &str, calls: bool, body: String, rank: u64) -> SymbolVersion {
        let refs = if calls {
            BTreeSet::from([DependencyEdge {
                to: TARGET.into(),
                kind: EdgeKind::Calls,
            }])
        } else {
            BTreeSet::from([DependencyEdge {
                to: format!("missing_{}", rank % 7),
                kind: EdgeKind::Unresolved,
            }])
        };
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "rust".into(),
            kind: if rank.is_multiple_of(5) {
                "struct"
            } else {
                "function"
            }
            .into(),
            display_name: name.into(),
            namespace: "value".into(),
            container_id: ctr.into(),
            parent_id: None,
            visibility: "pub".into(),
            body,
            doc: String::new(),
            contract: Contract::new("rust", format!("fn {name}();")),
            refs,
            order_rank: rank,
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

    fn ctr_id(c: usize) -> String {
        format!("ctr_{c:03}")
    }

    /// `n` symbols in containers of `per` (a third call `TARGET`, the rest one unresolved name).
    fn model(n: usize, per: usize) -> Model {
        let mut m = Model {
            syms: BTreeMap::new(),
            ctrs: BTreeMap::new(),
        };
        for i in 0..n {
            let cid = ctr_id(i / per);
            m.ctrs.entry(cid.clone()).or_insert_with(|| {
                Container::new(
                    cid.clone(),
                    "rust",
                    "module",
                    format!("src/{cid}.rs"),
                    false,
                )
            });
            let calls = i > 0 && i % 3 == 0;
            let name = format!("helper_fn_{i}");
            let body = if calls {
                format!("fn {name}() {{ helper_fn_0(); }}")
            } else {
                format!("fn {name}() {{}}")
            };
            let id = format!("sym_{i:05}");
            m.syms
                .insert(id.clone(), sym(&id, &name, &cid, calls, body, i as u64));
        }
        m
    }

    impl Model {
        fn snapshot(&self) -> Snapshot {
            let mut ctrs = self.ctrs.clone();
            for c in ctrs.values_mut() {
                c.members.clear();
            }
            for sv in self.syms.values().filter(|s| s.alive) {
                if let Some(c) = ctrs.get_mut(&sv.container_id) {
                    c.members.push(sv.symbol_id.clone());
                }
            }
            for c in ctrs.values_mut() {
                c.rehash();
            }
            Snapshot::from_maps(self.syms.clone(), ctrs)
        }

        /// Rename `id` to `variant_{tag}_{id}`, drop its call and give it a marker body.
        fn edit(&mut self, id: &str, tag: &str) {
            let sv = self.syms.get_mut(id).unwrap();
            let name = format!("variant_{tag}_{id}");
            sv.body = format!("fn {name}() {{ variant_{tag}_marker(); }}");
            sv.display_name.clone_from(&name);
            sv.contract = Contract::new("rust", format!("fn {name}();"));
            sv.refs = BTreeSet::from([DependencyEdge {
                to: format!("missing_{tag}"),
                kind: EdgeKind::Unresolved,
            }]);
            sv.rehash();
        }

        fn create(&mut self, id: &str, ctr: &str, tag: &str) {
            let name = format!("n_{tag}_{id}");
            let body = format!("fn {name}() {{ variant_{tag}_marker(); helper_fn_0(); }}");
            self.syms
                .insert(id.into(), sym(id, &name, ctr, true, body, 9_999));
        }

        fn kill(&mut self, id: &str) {
            let sv = self.syms.get_mut(id).unwrap();
            sv.alive = false;
            sv.rehash();
        }

        fn move_to(&mut self, id: &str, ctr: &str) {
            let sv = self.syms.get_mut(id).unwrap();
            sv.container_id = ctr.into();
            sv.rehash();
        }

        fn rename_ctr(&mut self, cid: &str, path: &str) {
            let c = self.ctrs.get_mut(cid).unwrap();
            c.path_meta = path.into();
            c.rehash();
        }

        /// Delete container `cid`, killing its live members (as `delete_container` requires).
        fn delete_ctr(&mut self, cid: &str) {
            self.ctrs.remove(cid);
            let ids: Vec<String> = self
                .syms
                .values()
                .filter(|s| s.alive && s.container_id == cid)
                .map(|s| s.symbol_id.clone())
                .collect();
            for id in ids {
                self.kill(&id);
            }
        }
    }

    /// Commit `new` on `ref_name` (HEAD `parent`, at `old`) via the production O(k) delta path.
    fn commit_on(
        store: &mut SqliteStore,
        ref_name: &str,
        parent: &str,
        old: &Snapshot,
        new: &Snapshot,
    ) -> CommitId {
        let delta_symbols: BTreeMap<SymbolId, SymbolVersion> = new
            .symbols
            .iter()
            .filter(|(id, sv)| {
                old.symbols.get(*id).map(|o| &o.version_hash) != Some(&sv.version_hash)
            })
            .map(|(id, sv)| (id.clone(), sv.clone()))
            .collect();
        let delta_containers: BTreeMap<ContainerId, Container> = new
            .containers
            .iter()
            .filter(|(id, c)| {
                old.containers.get(*id).map(|o| &o.container_hash) != Some(&c.container_hash)
            })
            .map(|(id, c)| (id.clone(), c.clone()))
            .collect();
        let deleted_containers: BTreeSet<ContainerId> = old
            .containers
            .keys()
            .filter(|id| !new.containers.contains_key(*id))
            .cloned()
            .collect();
        let commit = Commit::new(
            vec![parent.to_string()],
            new.snapshot_id.clone(),
            ref_name,
            store.get_commit(parent).map_or(1, |p| p.seq + 1),
            delta_symbols.keys().cloned().collect(),
        );
        store
            .commit_delta_full(DeltaCommit {
                ref_name,
                expected_parent_commit: parent,
                parent_snapshot_id: &old.snapshot_id,
                new_snapshot_id: &new.snapshot_id,
                commit: &commit,
                delta_symbols: &delta_symbols,
                delta_containers: &delta_containers,
                deleted_containers: &deleted_containers,
                pins: CommitPins::NONE,
            })
            .unwrap()
    }

    /// Every `ObjectStore` read the HEAD indexes serve, on one snapshot.
    #[derive(Debug, PartialEq)]
    struct Reads {
        symbols: Vec<Option<(String, bool, String)>>,
        exact: Vec<SymbolId>,
        exact_short: Vec<SymbolId>,
        exact_filtered: Vec<SymbolId>,
        bm25: BTreeSet<SymbolId>,
        bm25_prefix: BTreeSet<SymbolId>,
        callers: BTreeSet<SymbolId>,
        grep: Vec<SymbolId>,
        grep_short: Vec<SymbolId>,
        containers: Vec<ContainerId>,
        prefixed: Vec<ContainerId>,
        paths: BTreeSet<String>,
        count: usize,
        members: Vec<Vec<SymbolId>>,
        by_path: Vec<Option<ContainerId>>,
        collisions: Vec<(bool, bool)>,
        unresolved: (usize, usize),
        closure: (Vec<SymbolId>, Vec<ContainerId>),
    }

    fn reads(store: &SqliteStore, sid: &str, probes: &Model) -> Reads {
        let ids = |v: Vec<SymbolVersion>| v.into_iter().map(|s| s.symbol_id).collect::<Vec<_>>();
        let probe_ids = [
            "sym_00000",
            "sym_00005",
            "sym_00011",
            "sym_00042",
            "new_0",
            "new_1",
            "nope",
        ];
        let probe_ctrs: Vec<String> = (0..4).map(ctr_id).chain(["ctr_new".into()]).collect();
        let prefix = SearchFilter {
            path_prefix: Some("src/ctr_00".into()),
            kind: None,
            limit: 1_000,
        };
        let closure = store
            .get_closure_snapshot(sid, &BTreeSet::from([ctr_id(1)]))
            .unwrap();
        Reads {
            symbols: probe_ids
                .iter()
                .map(|id| {
                    store
                        .get_symbol_in_snapshot(sid, id)
                        .unwrap()
                        .map(|s| (s.version_hash, s.alive, s.container_id))
                })
                .collect(),
            exact: ids(store
                .search_symbols_in_snapshot(sid, "variant_", 1_000)
                .unwrap()),
            exact_short: ids(store.search_symbols_in_snapshot(sid, "n_", 1_000).unwrap()),
            exact_filtered: ids(store
                .search_symbols_filtered_in_snapshot(sid, "fn_1", &prefix)
                .unwrap()),
            bm25: store
                .search_symbols_bm25_in_snapshot(sid, "variant marker", &SearchFilter::new(1_000))
                .unwrap()
                .into_iter()
                .map(|s| s.symbol.symbol_id)
                .collect(),
            bm25_prefix: store
                .search_symbols_bm25_in_snapshot(sid, "helper", &prefix)
                .unwrap()
                .into_iter()
                .map(|s| s.symbol.symbol_id)
                .collect(),
            callers: store.reverse_callers_in_snapshot(sid, TARGET).unwrap(),
            grep: ids(store.grep_in_snapshot(sid, "_marker(", 1_000).unwrap()),
            grep_short: ids(store.grep_in_snapshot(sid, "{}", 1_000).unwrap()),
            containers: store
                .list_containers_in_snapshot(sid, "")
                .unwrap()
                .into_iter()
                .map(|c| c.container_id)
                .collect(),
            prefixed: store
                .list_containers_in_snapshot(sid, "src/ctr_00")
                .unwrap()
                .into_iter()
                .map(|c| c.container_id)
                .collect(),
            paths: store.container_paths_in_snapshot(sid).unwrap(),
            count: store.container_count_in_snapshot(sid).unwrap(),
            members: probe_ctrs
                .iter()
                .map(|c| ids(store.container_members_in_snapshot(sid, c).unwrap()))
                .collect(),
            by_path: [
                "src/ctr_000.rs",
                "src/ctr_002.rs",
                "src/moved.rs",
                "src/ctr_new.rs",
            ]
            .iter()
            .map(|p| store.find_container_by_path_in_snapshot(sid, p).unwrap())
            .collect(),
            collisions: probes
                .syms
                .values()
                .filter(|s| probe_ids.contains(&s.symbol_id.as_str()))
                .map(|s| {
                    let key = s.scope_key();
                    let own = BTreeSet::from([s.symbol_id.clone()]);
                    (
                        store
                            .find_scope_collision_in_snapshot(sid, &key, &BTreeSet::new())
                            .unwrap()
                            .is_some(),
                        store
                            .find_scope_collision_in_snapshot(sid, &key, &own)
                            .unwrap()
                            .is_some(),
                    )
                })
                .collect(),
            unresolved: store
                .unresolved_edge_stats_in_snapshot(sid, "missing_3")
                .unwrap(),
            closure: (
                closure.symbols.into_keys().collect(),
                closure.containers.into_keys().collect(),
            ),
        }
    }

    /// The reads of a fresh single-ref store whose only HEAD index was built for `snap`.
    fn oracle(snap: &Snapshot, probes: &Model) -> Reads {
        let mut store = SqliteStore::open_in_memory(0).unwrap();
        store.ensure_root(snap.clone(), "main").unwrap();
        reads(&store, &snap.snapshot_id, probes)
    }

    fn count(store: &SqliteStore, sql: &str) -> i64 {
        store.conn().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn historical_prefix_queries_recheck_changed_rows_without_decoding_unrelated_bodies() {
        let mut model = model(512, 1);
        model.edit("sym_00010", "needle");
        model.edit("sym_00200", "needle");
        model.rename_ctr(&ctr_id(200), "docs/target.rs");
        let before = model.snapshot();
        let mut store = SqliteStore::open_in_memory(0).unwrap();
        let base = store.ensure_root(before.clone(), "main").unwrap();
        model.kill("sym_00200");
        model.rename_ctr(&ctr_id(200), "src/target.rs");
        let after = model.snapshot();
        commit_on(&mut store, "main", &base, &before, &after);

        // A full historical snapshot load or body scan would decode this earlier blob.
        store
            .conn()
            .execute(
                "UPDATE symbol_blobs SET payload = 'invalid' WHERE version_hash = ?1",
                params![before.symbols["sym_00000"].version_hash],
            )
            .unwrap();
        assert!(store.get_snapshot(&before.snapshot_id).is_err());
        let grep = store
            .grep_filtered_in_snapshot(&before.snapshot_id, "needle_marker", "docs/", 1)
            .unwrap();
        assert_eq!(grep[0].symbol_id, "sym_00200");
        let filter = SearchFilter {
            path_prefix: Some("docs/".into()),
            ..SearchFilter::new(1)
        };
        let names = store
            .search_symbols_filtered_in_snapshot(&before.snapshot_id, "variant_needle", &filter)
            .unwrap();
        assert_eq!(names[0].symbol_id, "sym_00200");
        assert_eq!(
            store
                .find_container_by_path_prefix(&before.snapshot_id, "docs/")
                .unwrap(),
            Some(ctr_id(200))
        );
        assert!(
            store
                .list_containers_in_snapshot(&after.snapshot_id, "docs/")
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .grep_filtered_in_snapshot(&after.snapshot_id, "needle_marker", "docs/", 1)
                .unwrap()
                .is_empty()
        );
    }

    fn materialized_at(store: &SqliteStore, sid: &str) -> Vec<String> {
        store
            .conn()
            .prepare(
                "SELECT ref_name FROM head_refs_synced WHERE snapshot_id = ?1 ORDER BY ref_name",
            )
            .unwrap()
            .query_map(params![sid], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn overlays_at(store: &SqliteStore, sid: &str) -> Vec<String> {
        store
            .conn()
            .prepare("SELECT ov_key FROM head_overlays WHERE snapshot_id = ?1 ORDER BY ov_key")
            .unwrap()
            .query_map(params![sid], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// Exactly one index per ref HEAD; materialized elsewhere only as an overlay base; overlays
    /// over a materialized base; no row or mask under an unknown key.
    fn assert_bookkeeping(store: &SqliteStore, ctx: &str) {
        let heads: BTreeSet<SnapshotId> = store
            .list_refs()
            .values()
            .map(|cid| store.get_commit(cid).unwrap().snapshot_id)
            .collect();
        let conn = store.conn();
        let pairs = |sql: &str| -> Vec<(String, String)> {
            conn.prepare(sql)
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        let synced = pairs("SELECT ref_name, snapshot_id FROM head_refs_synced");
        let overlays = pairs("SELECT ov_key, snapshot_id FROM head_overlays");
        let bases: BTreeSet<String> = pairs("SELECT base_key, ov_key FROM head_overlays")
            .into_iter()
            .map(|(b, _)| b)
            .collect();
        for head in &heads {
            let n = synced
                .iter()
                .chain(&overlays)
                .filter(|(_, s)| s == head)
                .count();
            assert_eq!(n, 1, "{ctx}: HEAD {head}: {synced:?} {overlays:?}");
        }
        for (key, sid) in &synced {
            assert!(
                heads.contains(sid) || bases.contains(key),
                "{ctx}: orphan {key}"
            );
        }
        let keys: BTreeSet<&String> = synced.iter().chain(&overlays).map(|(k, _)| k).collect();
        assert!(
            bases.iter().all(|b| synced.iter().any(|(k, _)| k == b)),
            "{ctx}: lost base"
        );
        for (table, col) in [
            ("head_symbols", "ref_name"),
            ("head_containers", "ref_name"),
            ("head_edges", "ref_name"),
            ("head_symbols_fts", "ref_name"),
            ("head_bodies_fts_ids", "ref_name"),
            ("head_search_fts_ids", "ref_name"),
            ("head_unresolved_edges", "ref_name"),
            ("head_overlay_masks", "ov_key"),
        ] {
            let found: Vec<String> = conn
                .prepare(&format!("SELECT DISTINCT {col} FROM {table}"))
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert!(
                found.iter().all(|k| keys.contains(k)),
                "{ctx}: {table} leaked {found:?} (known {keys:?})"
            );
        }
    }

    /// Every ref's reads equal its oracle's; with `snapshots`, `get_snapshot` (delta chains, not
    /// HEAD indexes, but rewritten by `gc_sweep` compaction) returns its exact content too.
    fn assert_parity(
        store: &SqliteStore,
        heads: &BTreeMap<String, (CommitId, Model)>,
        oracles: &mut BTreeMap<SnapshotId, Reads>,
        snapshots: bool,
        ctx: &str,
    ) {
        for (r, (cid, m)) in heads {
            let snap = m.snapshot();
            assert_eq!(store.get_ref(r).unwrap(), *cid, "{ctx}: {r}");
            assert_eq!(store.get_commit(cid).unwrap().snapshot_id, snap.snapshot_id);
            if snapshots {
                let got = store.get_snapshot(&snap.snapshot_id).unwrap();
                assert_eq!(got.symbols, snap.symbols, "{ctx}: {r} get_snapshot symbols");
                assert_eq!(
                    got.containers, snap.containers,
                    "{ctx}: {r} get_snapshot containers"
                );
            }
            let want = oracles
                .entry(snap.snapshot_id.clone())
                .or_insert_with(|| oracle(&snap, m));
            assert_eq!(reads(store, &snap.snapshot_id, m), *want, "{ctx}: ref {r}");
        }
        assert_bookkeeping(store, ctx);
    }

    fn temp_db(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("sace-overlay-head-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
        path
    }

    /// Main database file size with the WAL folded in.
    fn db_bytes(store: &SqliteStore, path: &Path) -> u64 {
        store
            .conn()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        std::fs::metadata(path).unwrap().len()
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "benchmark timing of commits, reported only (assertions use row counts)"
    )]
    fn timed<T>(f: impl FnOnce() -> T) -> (T, std::time::Duration) {
        let started = std::time::Instant::now();
        let out = f();
        (out, started.elapsed())
    }

    /// Scale gate: 5,000 symbols, 10 forked branches with 1-3 edits each, then `main` advances
    /// twice (content edits, a created / killed / moved symbol, a container path rename) while
    /// all 10 overlays depend on it. Every first divergent commit writes O(k) rows (a full copy
    /// would write >= 5,000), the 10 overlays grow the file by a small fraction of one index, and
    /// every ref reads exactly like its oracle, also after `gc_sweep` and a reopen. Finally one
    /// branch outgrows 1/4 of its base and is materialized.
    #[test]
    fn ten_diverged_branches_overlay_main_in_o_k_and_read_like_oracles() {
        const N: usize = 5_000;
        let _guard = HEAVY_TEST_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let path = temp_db("scale.sace.db");
        let mut store = SqliteStore::open_with_pool(&path, 0, 0).unwrap();
        let m0 = model(N, 100);
        let s0 = m0.snapshot();
        let root = store.ensure_root(s0.clone(), "main").unwrap();
        let n = i64::try_from(N).unwrap();
        assert_eq!(count(&store, "SELECT COUNT(*) FROM head_symbols"), n);
        let bytes_root = db_bytes(&store, &path);

        let mut heads: BTreeMap<String, (CommitId, Model)> = BTreeMap::new();
        heads.insert("main".into(), (root.clone(), m0.clone()));
        let branches: Vec<String> = (0..10).map(|i| format!("b{i}")).collect();
        for b in &branches {
            store.cas_ref(b, None, root.clone()).unwrap();
        }
        let mut edits = 0i64;
        for (i, b) in branches.iter().enumerate() {
            let mut m = m0.clone();
            let k = 1 + i % 3;
            for j in 0..k {
                m.edit(&format!("sym_{:05}", 7 + 300 * i + 11 * j), b);
            }
            edits += i64::try_from(k).unwrap();
            let s = m.snapshot();
            let before = store.conn().total_changes();
            let (cid, took) = timed(|| commit_on(&mut store, b, &root, &s0, &s));
            let changes = store.conn().total_changes() - before;
            eprintln!(
                "#77 first divergent commit of {b} ({k} edits, {N} symbols): {took:?}, {changes} row changes"
            );
            // A full per-branch copy writes > 25k rows here; FTS5 segment merges add noise.
            assert!(changes < 2_000, "{b}: {changes} row changes is not O(k)");
            assert_eq!(overlays_at(&store, &s.snapshot_id), [b.as_str()]);
            heads.insert(b.clone(), (cid, m));
        }
        assert_eq!(materialized_at(&store, &s0.snapshot_id), ["main"]);
        assert_eq!(count(&store, "SELECT COUNT(*) FROM head_refs_synced"), 1);
        assert_eq!(
            count(&store, "SELECT COUNT(*) FROM head_symbols"),
            n + edits
        );
        let growth = db_bytes(&store, &path).saturating_sub(bytes_root);
        eprintln!(
            "#77 10 diverged branches grew the database by {growth} bytes (root: {bytes_root} bytes)"
        );
        assert!(
            growth * 10 < bytes_root,
            "10 overlays grew the database by {growth} bytes"
        );
        let mut oracles = BTreeMap::new();
        assert_parity(&store, &heads, &mut oracles, false, "diverged");

        // main advances twice in place; each overlay adopts the pre-images it needs.
        let mut mm = m0.clone();
        for id in ["sym_00007", "sym_00042", "sym_00611"] {
            mm.edit(id, "main1");
        }
        mm.create("new_0", &ctr_id(0), "main1");
        mm.kill("sym_00005");
        mm.move_to("sym_00011", &ctr_id(3));
        let s1 = mm.snapshot();
        let before = store.conn().total_changes();
        let (c1, took) = timed(|| commit_on(&mut store, "main", &root, &s0, &s1));
        let changes = store.conn().total_changes() - before;
        eprintln!("#77 main commit over 10 overlays: {took:?}, {changes} row changes");
        assert!(changes < 4_000, "main advance: {changes} row changes");
        heads.insert("main".into(), (c1.clone(), mm.clone()));
        assert_eq!(materialized_at(&store, &s1.snapshot_id), ["main"]);
        assert_parity(&store, &heads, &mut oracles, false, "main advanced");

        let s1_snap = s1;
        mm.rename_ctr(&ctr_id(2), "src/moved.rs");
        mm.create("new_1", &ctr_id(2), "main2");
        let s2 = mm.snapshot();
        let (c2, took) = timed(|| commit_on(&mut store, "main", &c1, &s1_snap, &s2));
        eprintln!("#77 main container rename over 10 overlays: {took:?}");
        heads.insert("main".into(), (c2, mm.clone()));
        assert_parity(
            &store,
            &heads,
            &mut oracles,
            false,
            "main renamed a container",
        );
        assert_eq!(count(&store, "SELECT COUNT(*) FROM head_refs_synced"), 1);

        // A diverged branch keeps committing on its overlay (no copy, no rebuild).
        let (b0_cid, mut b0) = heads["b0"].clone();
        let b0_old = b0.snapshot();
        b0.delete_ctr(&ctr_id(4));
        b0.create("new_1", &ctr_id(1), "b0b");
        let b0_new = b0.snapshot();
        let cid = commit_on(&mut store, "b0", &b0_cid, &b0_old, &b0_new);
        assert_eq!(overlays_at(&store, &b0_new.snapshot_id), ["b0"]);
        heads.insert("b0".into(), (cid, b0));
        assert_parity(&store, &heads, &mut oracles, false, "b0 second commit");

        store.gc_sweep();
        assert_parity(&store, &heads, &mut oracles, true, "gc_sweep");
        drop(store);
        let mut store = SqliteStore::open_with_pool(&path, 0, 2).unwrap();
        assert_parity(&store, &heads, &mut oracles, false, "reopened");

        // b1 rewrites > 1/4 of the repository: its overlay is materialized.
        let (b1_cid, mut b1) = heads["b1"].clone();
        let b1_old = b1.snapshot();
        for i in (0..N).step_by(2).take(2_100) {
            let id = format!("sym_{i:05}");
            if b1.syms[&id].alive {
                b1.edit(&id, "big");
            }
        }
        let b1_new = b1.snapshot();
        let cid = commit_on(&mut store, "b1", &b1_cid, &b1_old, &b1_new);
        assert!(overlays_at(&store, &b1_new.snapshot_id).is_empty());
        assert_eq!(materialized_at(&store, &b1_new.snapshot_id), ["b1"]);
        heads.insert("b1".into(), (cid, b1));
        assert_parity(&store, &heads, &mut oracles, false, "b1 materialized");

        for b in &branches {
            store.delete_ref(b).unwrap();
            heads.remove(b);
            assert_bookkeeping(&store, b);
        }
        assert_parity(&store, &heads, &mut oracles, true, "branches deleted");
        assert_eq!(count(&store, "SELECT COUNT(*) FROM head_overlays"), 0);
        assert_eq!(count(&store, "SELECT COUNT(*) FROM head_overlay_masks"), 0);
        assert_eq!(count(&store, "SELECT COUNT(*) FROM head_symbols"), n + 2);
        drop(store);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    /// Databases written before #77: no overlay tables (created on open) and refs left at an old
    /// snapshot with no index at all (#74 "stranded" refs). They read through the historical
    /// path, their next commit materializes them once, and `gc_sweep` / reopen stay exact.
    #[test]
    fn legacy_databases_with_stranded_refs_migrate_cleanly() {
        let path = temp_db("legacy.sace.db");
        let m0 = model(200, 20);
        let s0 = m0.snapshot();
        let mut heads: BTreeMap<String, (CommitId, Model)> = BTreeMap::new();
        let mut oracles = BTreeMap::new();
        {
            let mut store = SqliteStore::open_with_pool(&path, 0, 0).unwrap();
            let root = store.ensure_root(s0.clone(), "main").unwrap();
            store.cas_ref("b1", None, root.clone()).unwrap();
            let mut m1 = m0.clone();
            m1.edit("sym_00011", "main");
            let s1 = m1.snapshot();
            let c1 = commit_on(&mut store, "main", &root, &s0, &s1);
            heads.insert("main".into(), (c1, m1));
            heads.insert("b1".into(), (root, m0.clone()));
            // Strand b1 as #74 left it (no index), then drop the #77 tables entirely.
            let ov = overlays_at(&store, &s0.snapshot_id);
            assert_eq!(ov, ["b1"]);
            let mut conn = store.conn();
            let tx = conn.transaction().unwrap();
            SqliteStore::drop_head_index_in_tx(&tx, &ov[0]).unwrap();
            tx.commit().unwrap();
            conn.execute_batch("DROP TABLE head_overlay_masks; DROP TABLE head_overlays;")
                .unwrap();
        }
        let mut store = SqliteStore::open_with_pool(&path, 0, 2).unwrap();
        assert_eq!(count(&store, "SELECT COUNT(*) FROM head_overlays"), 0);
        // b1 is stranded: exact through the historical path, then its next commit materializes it.
        for (r, (_, m)) in &heads {
            let snap = m.snapshot();
            let want = oracles
                .entry(snap.snapshot_id.clone())
                .or_insert_with(|| oracle(&snap, m));
            assert_eq!(reads(&store, &snap.snapshot_id, m), *want, "stranded {r}");
        }
        let (b1_cid, mut b1) = heads["b1"].clone();
        let old = b1.snapshot();
        b1.edit("sym_00003", "b1");
        let new = b1.snapshot();
        let cid = commit_on(&mut store, "b1", &b1_cid, &old, &new);
        assert_eq!(materialized_at(&store, &new.snapshot_id), ["b1"]);
        heads.insert("b1".into(), (cid, b1.clone()));
        assert_parity(&store, &heads, &mut oracles, true, "stranded ref committed");
        // From here on b1 diverges like any branch: main's next commit gives it no overlay
        // (it owns a materialized index), a new fork of main does.
        store.cas_ref("b2", None, heads["main"].0.clone()).unwrap();
        heads.insert("b2".into(), heads["main"].clone());
        let (b2_cid, mut b2) = heads["b2"].clone();
        let old = b2.snapshot();
        b2.create("new_0", &ctr_id(2), "b2");
        let new = b2.snapshot();
        let cid = commit_on(&mut store, "b2", &b2_cid, &old, &new);
        assert_eq!(overlays_at(&store, &new.snapshot_id), ["b2"]);
        heads.insert("b2".into(), (cid, b2));
        store.gc_sweep();
        assert_parity(&store, &heads, &mut oracles, true, "gc_sweep");
        drop(store);
        let store = SqliteStore::open_with_pool(&path, 0, 2).unwrap();
        assert_parity(&store, &heads, &mut oracles, true, "reopened");
        drop(store);
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    /// Issue #278: the scope key includes `parent_id`, so the store's collision lookup (indexed
    /// on `(container, namespace, name)`) must not report a same-named member of ANOTHER parent
    /// (`new` in two `impl` blocks of `axum/src/util.rs`), on a materialized HEAD index, on a
    /// diverged branch's overlay and on a historical (non-indexed) snapshot alike, while a
    /// same-named member of the SAME parent still collides.
    #[test]
    fn scope_collision_lookup_is_parent_aware_on_every_read_path() {
        const CTR: &str = "ctr_util";
        let member = |id: &str, name: &str, parent: Option<&str>, rank: u64| {
            let mut sv = sym(id, name, CTR, false, format!("fn {name}() {{}}"), rank);
            sv.parent_id = parent.map(Into::into);
            sv.rehash();
            sv
        };
        let mut m0 = Model {
            syms: BTreeMap::new(),
            ctrs: BTreeMap::from([(
                CTR.into(),
                Container::new(CTR, "rust", "module", "axum/src/util.rs", false),
            )]),
        };
        for sv in [
            member("impl_percent", "PercentDecodedStr", None, 1),
            member("percent_new", "new", Some("impl_percent"), 2),
            member("impl_map", "MapIntoResponse", None, 3),
            member("map_new", "new", Some("impl_map"), 4),
        ] {
            m0.syms.insert(sv.symbol_id.clone(), sv);
        }
        let s0 = m0.snapshot();
        let mut store = SqliteStore::open_in_memory(0).unwrap();
        let root = store.ensure_root(s0.clone(), "main").unwrap();
        store.cas_ref("b1", None, root.clone()).unwrap();

        // b1 diverges (overlay index): a third top-level `new` and a `from_parts` on impl_map.
        let mut m1 = m0.clone();
        for sv in [
            member("free_new", "new", None, 5),
            member("map_from_parts", "from_parts", Some("impl_map"), 6),
        ] {
            m1.syms.insert(sv.symbol_id.clone(), sv);
        }
        let s1 = m1.snapshot();
        commit_on(&mut store, "b1", &root, &s0, &s1);
        assert_eq!(overlays_at(&store, &s1.snapshot_id), ["b1"]);
        // main moves on, so the root snapshot is no longer any ref's HEAD index.
        let mut m2 = m0.clone();
        m2.edit("impl_percent", "main");
        let s2 = m2.snapshot();
        commit_on(&mut store, "main", &root, &s0, &s2);

        let key = |name: &str, parent: Option<&str>| ScopeKey {
            container_id: CTR.into(),
            parent_id: parent.map(Into::into),
            namespace: "value".into(),
            display_name: name.into(),
        };
        let own = |id: &str| BTreeSet::from([id.to_string()]);
        for (label, sid) in [
            ("historical root", &s0.snapshot_id),
            ("main HEAD", &s2.snapshot_id),
            ("b1 overlay", &s1.snapshot_id),
        ] {
            let hit = |k: &ScopeKey, exclude: &BTreeSet<SymbolId>| {
                store
                    .find_scope_collision_in_snapshot(sid, k, exclude)
                    .unwrap()
            };
            // Editing either `new` in place: only its own row matches its key.
            assert_eq!(
                hit(&key("new", Some("impl_percent")), &own("percent_new")),
                None,
                "{label}: PercentDecodedStr::new vs MapIntoResponse::new"
            );
            assert_eq!(
                hit(&key("new", Some("impl_map")), &own("map_new")),
                None,
                "{label}: MapIntoResponse::new vs PercentDecodedStr::new"
            );
            // A second `new` in the SAME impl still collides.
            assert_eq!(
                hit(&key("new", Some("impl_percent")), &BTreeSet::new()).as_deref(),
                Some("percent_new"),
                "{label}"
            );
            assert_eq!(
                hit(&key("new", Some("impl_map")), &BTreeSet::new()).as_deref(),
                Some("map_new"),
                "{label}"
            );
        }
        // Rows only the overlay holds are parent-checked too.
        let at_b1 = |k: &ScopeKey| {
            store
                .find_scope_collision_in_snapshot(&s1.snapshot_id, k, &BTreeSet::new())
                .unwrap()
        };
        assert_eq!(at_b1(&key("new", None)).as_deref(), Some("free_new"));
        assert_eq!(
            at_b1(&key("from_parts", Some("impl_map"))).as_deref(),
            Some("map_from_parts")
        );
        assert_eq!(at_b1(&key("from_parts", Some("impl_percent"))), None);
        assert_eq!(
            store
                .find_scope_collision_in_snapshot(
                    &s2.snapshot_id,
                    &key("new", None),
                    &BTreeSet::new()
                )
                .unwrap(),
            None,
            "main never saw b1's top-level `new`"
        );
    }

    /// Edge shapes on a small repository: identical edits on `main` and a branch (main ends up
    /// materialized), a branch forked from a diverged branch then committing (the shared overlay
    /// is copied), and a base whose last ref leaves (full `cas_ref` and `delete_ref` of `main`)
    /// while overlays still layer on it: kept, read exactly, then reclaimed with its last overlay.
    #[test]
    fn identical_edits_shared_overlays_and_orphaned_bases_stay_exact() {
        let mut store = SqliteStore::open_in_memory(0).unwrap();
        let m0 = model(240, 20);
        let s0 = m0.snapshot();
        let root = store.ensure_root(s0.clone(), "main").unwrap();
        let mut heads: BTreeMap<String, (CommitId, Model)> = BTreeMap::new();
        heads.insert("main".into(), (root.clone(), m0.clone()));
        let mut oracles = BTreeMap::new();

        // Identical edit: b1 first (overlay), then main reaches the same snapshot and advances
        // its materialized index in place; the redundant overlay is dropped.
        store.cas_ref("b1", None, root.clone()).unwrap();
        let mut same = m0.clone();
        same.edit("sym_00003", "twin");
        let s_same = same.snapshot();
        let b1 = commit_on(&mut store, "b1", &root, &s0, &s_same);
        assert_eq!(overlays_at(&store, &s_same.snapshot_id), ["b1"]);
        let main1 = commit_on(&mut store, "main", &root, &s0, &s_same);
        assert_eq!(materialized_at(&store, &s_same.snapshot_id), ["main"]);
        assert!(overlays_at(&store, &s_same.snapshot_id).is_empty());
        heads.insert("b1".into(), (b1, same.clone()));
        heads.insert("main".into(), (main1.clone(), same.clone()));
        assert_parity(&store, &heads, &mut oracles, true, "twin");

        // b2 diverges, b3 forks from b2 (sharing its overlay), then b3 commits: copied.
        store.cas_ref("b2", None, main1.clone()).unwrap();
        let mut m2 = same.clone();
        m2.move_to("sym_00021", &ctr_id(5));
        m2.kill("sym_00042");
        m2.create("new_0", "ctr_new", "b2");
        m2.ctrs.insert(
            "ctr_new".into(),
            Container::new("ctr_new", "rust", "module", "src/ctr_new.rs", false),
        );
        let s2 = m2.snapshot();
        let b2 = commit_on(&mut store, "b2", &main1, &s_same, &s2);
        store.cas_ref("b3", None, b2.clone()).unwrap();
        heads.insert("b2".into(), (b2.clone(), m2.clone()));
        heads.insert("b3".into(), (b2.clone(), m2.clone()));
        assert_parity(&store, &heads, &mut oracles, true, "b3 shares b2");
        let mut m3 = m2.clone();
        m3.rename_ctr(&ctr_id(5), "src/moved.rs");
        m3.edit("sym_00005", "b3");
        let s3 = m3.snapshot();
        let b3 = commit_on(&mut store, "b3", &b2, &s2, &s3);
        assert_eq!(overlays_at(&store, &s2.snapshot_id), ["b2"]);
        assert_eq!(overlays_at(&store, &s3.snapshot_id), ["b3"]);
        heads.insert("b3".into(), (b3, m3));
        assert_parity(&store, &heads, &mut oracles, true, "b3 diverged from b2");

        // main moves by a full `cas_ref` (merge-like) to the root: its old index is kept as the
        // base of b2 / b3 although no ref sits on it anymore.
        store.cas_ref("main", Some(&main1), root.clone()).unwrap();
        heads.insert("main".into(), (root.clone(), m0.clone()));
        assert_eq!(
            materialized_at(&store, &s_same.snapshot_id),
            ["main"],
            "b1 still at the twin snapshot"
        );
        store.delete_ref("b1").unwrap();
        heads.remove("b1");
        assert_eq!(
            materialized_at(&store, &s_same.snapshot_id),
            ["main"],
            "kept as a base"
        );
        assert_parity(&store, &heads, &mut oracles, true, "orphaned base");
        assert_eq!(store.gc_sweep(), 0, "the base's snapshot is a root");
        assert_parity(&store, &heads, &mut oracles, true, "orphaned base after gc");

        // main itself is deleted: overlays keep their bases; deleting them reclaims everything.
        store.delete_ref("main").unwrap();
        heads.remove("main");
        assert_parity(&store, &heads, &mut oracles, true, "main deleted");
        for b in ["b2", "b3"] {
            store.delete_ref(b).unwrap();
            heads.remove(b);
            assert_parity(&store, &heads, &mut oracles, true, b);
        }
        for table in [
            "head_refs_synced",
            "head_overlays",
            "head_overlay_masks",
            "head_symbols",
        ] {
            assert_eq!(
                count(&store, &format!("SELECT COUNT(*) FROM {table}")),
                0,
                "{table}"
            );
        }
    }

    // ── Pinned-base overlays (#284, `models/pinned_indexes.qnt`) ──────────────────────────────

    /// [`commit_on`] whose commit releases (`release`) / ignores (`exclude`) the committing tx's
    /// own pins, returning the store's verdict instead of unwrapping it.
    fn try_commit_pinned(
        store: &mut SqliteStore,
        parent: &str,
        old: &Snapshot,
        new: &Snapshot,
        release: &[String],
        exclude: &[String],
    ) -> Result<CommitId, StoreError> {
        let delta_symbols: BTreeMap<SymbolId, SymbolVersion> = new
            .symbols
            .iter()
            .filter(|(id, sv)| {
                old.symbols.get(*id).map(|o| &o.version_hash) != Some(&sv.version_hash)
            })
            .map(|(id, sv)| (id.clone(), sv.clone()))
            .collect();
        let delta_containers: BTreeMap<ContainerId, Container> = new
            .containers
            .iter()
            .filter(|(id, c)| {
                old.containers.get(*id).map(|o| &o.container_hash) != Some(&c.container_hash)
            })
            .map(|(id, c)| (id.clone(), c.clone()))
            .collect();
        let commit = Commit::new(
            vec![parent.to_string()],
            new.snapshot_id.clone(),
            "main",
            store.get_commit(parent).map_or(1, |p| p.seq + 1),
            delta_symbols.keys().cloned().collect(),
        );
        store.commit_delta_full(DeltaCommit {
            ref_name: "main",
            expected_parent_commit: parent,
            parent_snapshot_id: &old.snapshot_id,
            new_snapshot_id: &new.snapshot_id,
            commit: &commit,
            delta_symbols: &delta_symbols,
            delta_containers: &delta_containers,
            deleted_containers: &BTreeSet::new(),
            pins: CommitPins { release, exclude },
        })
    }

    fn pins_on(store: &SqliteStore, sid: &str) -> Vec<String> {
        store
            .conn()
            .prepare("SELECT pin_id FROM gc_pins WHERE snapshot_id = ?1 ORDER BY pin_id")
            .unwrap()
            .query_map(params![sid], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// Agent A pins `S0`; agent B advances `main` past it twice. `S0` keeps ONE shared overlay
    /// (also for a second pin) that answers exactly like a fresh `S0` index, and the overlay goes
    /// with the last pin (`unpin`, then `narrow_pin`).
    #[test]
    fn pinned_base_keeps_one_shared_overlay_until_its_last_pin_goes() {
        let mut m = model(96, 8);
        let m0 = m.clone();
        let s0 = m.snapshot();
        let o0 = oracle(&s0, &m0);
        let mut store = SqliteStore::open_in_memory(0).unwrap();
        let c0 = store.ensure_root(s0.clone(), "main").unwrap();
        store.pin_snapshot("tx:a", s0.snapshot_id.clone()).unwrap();
        store.pin_snapshot("tx:b", s0.snapshot_id.clone()).unwrap();

        m.edit("sym_00005", "b1");
        m.kill("sym_00011");
        m.rename_ctr(&ctr_id(2), "src/moved.rs");
        let s1 = m.snapshot();
        let m1 = m.clone();
        let c1 = commit_on(&mut store, "main", &c0, &s0, &s1);
        assert_eq!(
            overlays_at(&store, &s0.snapshot_id).len(),
            1,
            "one shared overlay"
        );
        assert!(store.has_head_index(&s0.snapshot_id).unwrap());
        assert_eq!(reads(&store, &s0.snapshot_id, &m0), o0);
        assert_eq!(reads(&store, &s1.snapshot_id, &m1), oracle(&s1, &m1));

        m.edit("sym_00042", "b2");
        m.create("new_0", &ctr_id(1), "b2");
        let s2 = m.snapshot();
        commit_on(&mut store, "main", &c1, &s1, &s2);
        assert_eq!(overlays_at(&store, &s0.snapshot_id).len(), 1);
        assert!(
            overlays_at(&store, &s1.snapshot_id).is_empty(),
            "S1 is unpinned"
        );
        assert_eq!(reads(&store, &s0.snapshot_id, &m0), o0);
        assert_eq!(reads(&store, &s2.snapshot_id, &m), oracle(&s2, &m));
        assert_bookkeeping(&store, "pinned");

        store.unpin("tx:a");
        assert_eq!(
            overlays_at(&store, &s0.snapshot_id).len(),
            1,
            "tx:b still pins S0"
        );
        store.narrow_pin("tx:b", s2.snapshot_id.clone()).unwrap();
        assert!(
            overlays_at(&store, &s0.snapshot_id).is_empty(),
            "last pin gone"
        );
        assert_eq!(store.stats().head_overlays, 0);
        assert_eq!(reads(&store, &s0.snapshot_id, &m0), o0, "exact fallback");
        assert_bookkeeping(&store, "unpinned");
    }

    /// A tx committing with its own pin released atomically leaves no overlay behind, however
    /// many sequential commits land on `main`; an excluded (lease) pin is ignored, not released.
    #[test]
    fn sequential_single_agent_commits_create_no_throwaway_overlays() {
        let mut m = model(64, 8);
        let mut prev = m.snapshot();
        let mut store = SqliteStore::open_in_memory(0).unwrap();
        let mut head = store.ensure_root(prev.clone(), "main").unwrap();
        for i in 0..6 {
            let own = [format!("tx:local:{i}")];
            let lease = [format!("tx_lease_{i}")];
            store
                .pin_snapshot(&own[0], prev.snapshot_id.clone())
                .unwrap();
            store
                .pin_snapshot(&lease[0], prev.snapshot_id.clone())
                .unwrap();
            m.edit(&format!("sym_{:05}", i * 3), &format!("s{i}"));
            let next = m.snapshot();
            head = try_commit_pinned(&mut store, &head, &prev, &next, &own, &lease).unwrap();
            assert_eq!(
                store.stats().head_overlays,
                0,
                "commit {i}: no throwaway overlay"
            );
            assert_eq!(pins_on(&store, &prev.snapshot_id), [lease[0].clone()]);
            store.unpin(&lease[0]);
            assert_eq!(store.stats().active_pins, 0);
            prev = next;
        }
        assert_eq!(reads(&store, &prev.snapshot_id, &m), oracle(&prev, &m));
    }

    /// A lost CAS rolls the whole commit back, including the release of the tx's own pin: the
    /// pin and the shared overlay of its base both survive, still reading exactly.
    #[test]
    fn failed_commit_keeps_the_committing_txs_pin_and_pinned_overlay() {
        let mut m = model(64, 8);
        let m0 = m.clone();
        let s0 = m.snapshot();
        let o0 = oracle(&s0, &m0);
        let mut store = SqliteStore::open_in_memory(0).unwrap();
        let c0 = store.ensure_root(s0.clone(), "main").unwrap();
        let own = ["tx:a".to_string()];
        store.pin_snapshot(&own[0], s0.snapshot_id.clone()).unwrap();
        m.edit("sym_00005", "b");
        let s1 = m.snapshot();
        commit_on(&mut store, "main", &c0, &s0, &s1);
        assert_eq!(overlays_at(&store, &s0.snapshot_id).len(), 1);

        // Agent A's commit still expects `c0`: refused, nothing written, its pin intact.
        let mut a = m.clone();
        a.edit("sym_00042", "a");
        let sa = a.snapshot();
        let err = try_commit_pinned(&mut store, &c0, &s0, &sa, &own, &[]).unwrap_err();
        assert!(matches!(err, StoreError::CasFailed { .. }), "{err:?}");
        assert_eq!(pins_on(&store, &s0.snapshot_id), own);
        assert_eq!(overlays_at(&store, &s0.snapshot_id).len(), 1);
        assert_eq!(reads(&store, &s0.snapshot_id, &m0), o0);
        assert!(!store.has_snapshot(&sa.snapshot_id));
        assert_eq!(store.gc_sweep(), 0, "S0 is still pinned");
        assert_eq!(reads(&store, &s0.snapshot_id, &m0), o0);
    }

    /// A pin-only overlay that outgrew the overlay budget is dropped (reads fall back exactly)
    /// rather than ever costing a full materialized copy.
    #[test]
    fn oversized_pin_only_overlay_is_dropped_not_materialized() {
        let n = usize::try_from(OVERLAY_MIN_MATERIALIZE_ROWS).unwrap() + 64;
        let mut m = model(n, 64);
        let s0 = m.snapshot();
        let mut store = SqliteStore::open_in_memory(0).unwrap();
        let c0 = store.ensure_root(s0.clone(), "main").unwrap();
        store.pin_snapshot("tx:a", s0.snapshot_id.clone()).unwrap();
        for i in 0..n {
            m.edit(&format!("sym_{i:05}"), "all");
        }
        let s1 = m.snapshot();
        commit_on(&mut store, "main", &c0, &s0, &s1);
        assert!(
            overlays_at(&store, &s0.snapshot_id).is_empty(),
            "over budget"
        );
        assert_eq!(
            materialized_at(&store, &s0.snapshot_id),
            Vec::<String>::new()
        );
        assert_eq!(store.stats().head_indexes, 1, "only main's index");
        assert!(!store.has_head_index(&s0.snapshot_id).unwrap());
        assert_eq!(
            store
                .get_symbol_in_snapshot(&s0.snapshot_id, "sym_00007")
                .unwrap(),
            s0.symbols.get("sym_00007").cloned()
        );
    }
}

#[cfg(test)]
mod schema_version_tests {
    use super::{ReadPool, SCHEMA_VERSION, SqliteStore};
    use rusqlite::{Connection, OpenFlags};
    use sace_engine::StoreError;
    use sace_model::{Container, Contract, Snapshot, SymbolVersion};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDb(PathBuf);

    impl TempDb {
        fn new(label: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            Self(std::env::temp_dir().join(format!(
                "sace-schema-version-{label}-{}-{seq}.db",
                std::process::id()
            )))
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn sidecar(&self, suffix: &str) -> PathBuf {
            let mut p = self.0.clone().into_os_string();
            p.push(suffix);
            PathBuf::from(p)
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(self.sidecar(suffix));
            }
        }
    }

    fn read_user_version(path: &Path) -> i64 {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        conn.query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap()
    }

    fn sample_snapshot() -> Snapshot {
        let mut sv = SymbolVersion {
            symbol_id: "sym_greet".into(),
            alive: true,
            language: "rust".into(),
            kind: "function".into(),
            display_name: "greet".into(),
            namespace: "value".into(),
            container_id: "ctr_lib".into(),
            parent_id: None,
            visibility: "pub".into(),
            body: "pub fn greet() -> &'static str { \"hello\" }".into(),
            doc: String::new(),
            contract: Contract::new("rust", "pub fn greet() -> &'static str;"),
            refs: BTreeSet::new(),
            order_rank: 1,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        let mut syms = BTreeMap::new();
        syms.insert(sv.symbol_id.clone(), sv);
        let mut ctrs = BTreeMap::new();
        ctrs.insert(
            "ctr_lib".into(),
            Container::new("ctr_lib", "rust", "module", "src/lib.rs", false),
        );
        Snapshot::from_maps(syms, ctrs)
    }

    #[test]
    fn legacy_projection_markers_refuse_writer_open() {
        for (kind, marker, compressed) in [
            ("class", "/*__sace_ts_method:sym1__*/", false),
            ("class", "/*__sace_ts_method:sym1__*/", true),
            ("impl", "/*__sace_impl_member:sym1__*/", true),
            ("class", "# sace:python-method=sym1", true),
        ] {
            let tmp = TempDb::new("legacy_projection");
            let conn = Connection::open(tmp.path()).unwrap();
            conn.execute_batch(
                "CREATE TABLE symbol_blobs (version_hash TEXT PRIMARY KEY, payload BLOB NOT NULL);
                 PRAGMA user_version = 1;",
            )
            .unwrap();
            let snapshot = sample_snapshot();
            let mut symbol = snapshot.symbols["sym_greet"].clone();
            symbol.kind = kind.into();
            symbol.body = marker.into();
            symbol.rehash();
            let payload = if compressed {
                crate::codec::encode_blob(&symbol).unwrap()
            } else {
                serde_json::to_vec(&symbol).unwrap()
            };
            conn.execute(
                "INSERT INTO symbol_blobs VALUES (?1, ?2)",
                rusqlite::params![symbol.version_hash, payload],
            )
            .unwrap();
            drop(conn);

            let before = std::fs::read(tmp.path()).unwrap();
            let err = SqliteStore::open(tmp.path(), 4).unwrap_err();
            let message = err.to_string();
            assert!(matches!(err, StoreError::Backend(_)));
            assert!(message.contains("pre-member_slots"), "{message}");
            assert!(message.contains("re-import"), "{message}");
            assert_eq!(std::fs::read(tmp.path()).unwrap(), before);
        }
    }

    #[test]
    fn new_db_stamps_schema_version_and_reopens_cleanly() {
        assert_eq!(SCHEMA_VERSION, 2);

        // In-memory store stamps SCHEMA_VERSION.
        let mem = SqliteStore::open_in_memory(4).unwrap();
        let mem_ver: i64 = mem
            .conn()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mem_ver, i64::from(SCHEMA_VERSION));

        // File-backed store stamps SCHEMA_VERSION and reopens cleanly across all openers.
        let tmp = TempDb::new("fresh");
        let snap = sample_snapshot();
        let root_cid = {
            let mut store = SqliteStore::open(tmp.path(), 4).unwrap();
            store.ensure_root(snap.clone(), "main").unwrap()
        };
        assert_eq!(read_user_version(tmp.path()), i64::from(SCHEMA_VERSION));

        // A clean version-1 database retains its snapshot and gets stamped on writer open.
        Connection::open(tmp.path())
            .unwrap()
            .pragma_update(None, "user_version", 1)
            .unwrap();
        let reopened = SqliteStore::open(tmp.path(), 4).unwrap();
        assert_eq!(read_user_version(tmp.path()), i64::from(SCHEMA_VERSION));
        let (commit, got) = reopened.head_snapshot("main").unwrap();
        assert_eq!(commit.commit_id, root_cid);
        assert_eq!(got.snapshot_id, snap.snapshot_id);
        drop(reopened);

        let reader = SqliteStore::open_status_reader(tmp.path()).unwrap();
        assert_eq!(reader.status_ref_head("main").unwrap(), Some(root_cid));
        drop(reader);

        let pool = ReadPool::open(tmp.path(), 2).unwrap();
        assert_eq!(pool.len(), 2);
        assert_eq!(read_user_version(tmp.path()), i64::from(SCHEMA_VERSION));
    }

    #[test]
    fn legacy_v0_db_upgrades_in_place_and_readers_accept_v0_and_v1() {
        let tmp = TempDb::new("legacy_v0");
        let snap = sample_snapshot();
        let root_cid = {
            let mut store = SqliteStore::open(tmp.path(), 4).unwrap();
            store.ensure_root(snap.clone(), "main").unwrap()
        };

        // Simulate a legacy pre-versioning database (`PRAGMA user_version = 0`).
        {
            let conn = Connection::open(tmp.path()).unwrap();
            conn.execute_batch("PRAGMA user_version = 0; PRAGMA wal_checkpoint(TRUNCATE);")
                .unwrap();
        }
        assert_eq!(read_user_version(tmp.path()), 0);

        // Read-only openers accept v0 without modifying `PRAGMA user_version`.
        {
            let reader = SqliteStore::open_status_reader(tmp.path()).unwrap();
            assert_eq!(
                reader.status_ref_head("main").unwrap(),
                Some(root_cid.clone())
            );
            assert_eq!(reader.status_symbol_count(&snap.snapshot_id).unwrap(), 1);
        }
        {
            let pool = ReadPool::open(tmp.path(), 2).unwrap();
            assert_eq!(pool.len(), 2);
        }
        assert_eq!(
            read_user_version(tmp.path()),
            0,
            "read-only openers must not write PRAGMA user_version"
        );

        // Writer open upgrades the schema in place with zero data loss.
        {
            let store = SqliteStore::open(tmp.path(), 4).unwrap();
            let (commit, got) = store.head_snapshot("main").unwrap();
            assert_eq!(commit.commit_id, root_cid);
            assert_eq!(got.snapshot_id, snap.snapshot_id);
            assert_eq!(
                got.symbols.get("sym_greet").unwrap().body,
                "pub fn greet() -> &'static str { \"hello\" }"
            );
            assert_eq!(
                got.containers.get("ctr_lib").unwrap().path_meta,
                "src/lib.rs"
            );
        }
        assert_eq!(read_user_version(tmp.path()), i64::from(SCHEMA_VERSION));

        // Read-only openers also open the upgraded DB cleanly.
        {
            let reader = SqliteStore::open_status_reader(tmp.path()).unwrap();
            assert_eq!(reader.status_ref_head("main").unwrap(), Some(root_cid));
            assert_eq!(reader.status_symbol_count(&snap.snapshot_id).unwrap(), 1);
        }
        {
            let pool = ReadPool::open(tmp.path(), 2).unwrap();
            assert_eq!(pool.len(), 2);
        }
    }

    #[test]
    fn future_schema_version_refused_by_writer_and_readers_without_mutation() {
        let tmp = TempDb::new("future_v99");
        {
            let conn = Connection::open(tmp.path()).unwrap();
            conn.execute_batch(
                "CREATE TABLE future_sentinel (k TEXT PRIMARY KEY);
                 INSERT INTO future_sentinel VALUES ('untouched');
                 PRAGMA user_version = 99;",
            )
            .unwrap();
        }
        let before = std::fs::read(tmp.path()).unwrap();

        let assert_future_err = |err: StoreError, label: &str| {
            assert!(
                matches!(err, StoreError::Backend(_)),
                "{label}: expected StoreError::Backend, got {err:?}"
            );
            let msg = err.to_string();
            assert!(
                msg.contains("v99") && msg.contains(&format!("v{SCHEMA_VERSION}")),
                "{label}: expected version numbers in error, got: {msg}"
            );
            assert!(
                msg.to_ascii_lowercase().contains("upgrade"),
                "{label}: expected upgrade guidance in error, got: {msg}"
            );
        };

        assert_future_err(
            SqliteStore::open(tmp.path(), 4).unwrap_err(),
            "SqliteStore::open",
        );
        assert_future_err(
            SqliteStore::open_with_pool(tmp.path(), 4, 2).unwrap_err(),
            "SqliteStore::open_with_pool",
        );
        assert_future_err(
            SqliteStore::open_status_reader(tmp.path()).unwrap_err(),
            "SqliteStore::open_status_reader",
        );
        assert_future_err(
            ReadPool::open(tmp.path(), 2).err().unwrap(),
            "ReadPool::open",
        );

        assert_eq!(
            std::fs::read(tmp.path()).unwrap(),
            before,
            "refused future DB must not be modified on disk"
        );
        assert!(
            !tmp.sidecar("-wal").exists() && !tmp.sidecar("-shm").exists(),
            "refused future DB must not have WAL sidecar files created"
        );
        assert_eq!(read_user_version(tmp.path()), 99);
    }

    #[test]
    fn negative_schema_version_refused_without_mutation() {
        let tmp = TempDb::new("negative_v");
        {
            let conn = Connection::open(tmp.path()).unwrap();
            conn.execute_batch("CREATE TABLE sentinel (x INTEGER); PRAGMA user_version = -1;")
                .unwrap();
        }
        let before = std::fs::read(tmp.path()).unwrap();

        for (label, err) in [
            (
                "SqliteStore::open",
                SqliteStore::open(tmp.path(), 4).unwrap_err(),
            ),
            (
                "SqliteStore::open_status_reader",
                SqliteStore::open_status_reader(tmp.path()).unwrap_err(),
            ),
            (
                "ReadPool::open",
                ReadPool::open(tmp.path(), 2).err().unwrap(),
            ),
        ] {
            assert!(
                matches!(err, StoreError::Backend(_)),
                "{label}: expected StoreError::Backend, got {err:?}"
            );
            let msg = err.to_string();
            assert!(
                msg.contains("-1"),
                "{label}: expected invalid version in error, got: {msg}"
            );
        }

        assert_eq!(
            std::fs::read(tmp.path()).unwrap(),
            before,
            "refused negative-version DB must not be modified on disk"
        );
    }
}

#[cfg(test)]
mod git_sync_atomic_tests {
    //! #246: `commit_git_sync` lands the commit, the ref CAS, `git_sha -> commit` and the Git
    //! cursor in ONE `BEGIN IMMEDIATE` transaction: all of it or none of it.

    use super::*;
    use sace_engine::store::{commit_snapshot_onto_recording_git, snapshot_delta};
    use sace_model::Contract;

    const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const TRACKING: &str = "origin-main";

    fn snapshot(body: &str) -> Snapshot {
        let mut sv = SymbolVersion {
            symbol_id: "sym_alpha".into(),
            alive: true,
            language: "rust".into(),
            kind: "function".into(),
            display_name: "alpha_fn".into(),
            namespace: "value".into(),
            container_id: "ctr_a".into(),
            parent_id: None,
            visibility: "pub".into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new("rust", "fn alpha_fn();"),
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
        let mut ctr = Container::new("ctr_a", "rust", "module", "src/a.rs", false);
        ctr.members.push(sv.symbol_id.clone());
        ctr.rehash();
        Snapshot::from_maps(
            BTreeMap::from([(sv.symbol_id.clone(), sv)]),
            BTreeMap::from([(ctr.container_id.clone(), ctr)]),
        )
    }

    /// A store whose tracking ref sits at a root commit synced from Git `SHA_A`.
    fn synced_store() -> (SqliteStore, Commit, Snapshot) {
        let mut store = SqliteStore::open_in_memory(4).unwrap();
        let root_snap = snapshot("fn alpha_fn() {}");
        let root = store.ensure_root(root_snap, TRACKING).unwrap();
        store.record_git_sha(SHA_A, &root).unwrap();
        store.record_git_ref_cursor(TRACKING, SHA_A, &root).unwrap();
        let (commit, snap) = store.head_snapshot(TRACKING).unwrap();
        (store, commit, snap)
    }

    fn next_commit(parent: &Commit) -> (Snapshot, Commit) {
        let next = snapshot("fn alpha_fn() { changed(); }");
        let commit = Commit::new(
            vec![parent.commit_id.clone()],
            next.snapshot_id.clone(),
            "git-sync:bbbbbbb",
            parent.seq + 1,
            BTreeSet::from(["sym_alpha".to_string()]),
        );
        (next, commit)
    }

    /// Nothing of the second sync is visible: ref, cursor and SHA map are exactly as before.
    fn assert_untouched(store: &SqliteStore, head: &str, root: &str, attempted: &str) {
        assert_eq!(store.get_ref(TRACKING).unwrap(), head);
        assert_eq!(
            store.get_git_ref_cursor(TRACKING).unwrap(),
            Some((SHA_A.to_string(), root.to_string()))
        );
        assert_eq!(store.resolve_git_sha(SHA_B).unwrap(), None);
        assert!(store.get_commit(attempted).is_err(), "commit row leaked");
    }

    #[test]
    fn a_successful_sync_moves_ref_cursor_and_sha_together() {
        let (mut store, root, root_snap) = synced_store();
        let (next, commit) = next_commit(&root);
        let landed = commit_snapshot_onto_recording_git(
            &mut store,
            TRACKING,
            Some((&root, &root_snap)),
            next,
            commit,
            Some(SHA_B),
        )
        .unwrap();
        assert_eq!(store.get_ref(TRACKING).unwrap(), landed.commit_id);
        assert_eq!(
            store.get_git_ref_cursor(TRACKING).unwrap(),
            Some((SHA_B.to_string(), landed.commit_id.clone()))
        );
        assert_eq!(
            store.resolve_git_sha(SHA_B).unwrap(),
            Some(landed.commit_id.clone())
        );
        assert_eq!(
            store.git_checkout_provenance(&landed.commit_id).unwrap(),
            None
        );
    }

    #[test]
    fn a_checkout_binding_failure_rolls_back_the_entire_git_landing() {
        let (mut store, root, root_snap) = synced_store();
        let (next, commit) = next_commit(&root);
        let delta = snapshot_delta(&root_snap, &next).unwrap();
        let landing = GitSyncLanding::Delta(DeltaCommit {
            ref_name: TRACKING,
            expected_parent_commit: &root.commit_id,
            parent_snapshot_id: &root.snapshot_id,
            new_snapshot_id: &next.snapshot_id,
            commit: &commit,
            delta_symbols: &delta.symbols,
            delta_containers: &delta.containers,
            deleted_containers: &delta.deleted_containers,
            pins: CommitPins::NONE,
        });
        store
            .conn()
            .execute_batch(
                "CREATE TRIGGER reject_checkout_binding BEFORE INSERT ON git_checkout_provenance \
                 BEGIN SELECT RAISE(ABORT, 'injected checkout binding failure'); END;",
            )
            .unwrap();
        let error = store
            .commit_git_sync_with_checkout(landing, SHA_B, Some("packages/app/"))
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("injected checkout binding failure")
        );
        assert_untouched(&store, &root.commit_id, &root.commit_id, &commit.commit_id);
        assert!(!store.has_snapshot(&next.snapshot_id));
        assert_eq!(
            store.git_checkout_provenance(&commit.commit_id).unwrap(),
            None
        );

        store
            .conn()
            .execute_batch("DROP TRIGGER reject_checkout_binding;")
            .unwrap();
        let landed = store
            .commit_git_sync_with_checkout(landing, SHA_B, Some("packages/app/"))
            .unwrap();
        assert_eq!(store.get_ref(TRACKING).unwrap(), landed);
        assert_eq!(
            store.get_git_ref_cursor(TRACKING).unwrap(),
            Some((SHA_B.to_owned(), landed.clone()))
        );
        assert_eq!(
            store.git_checkout_provenance(&landed).unwrap(),
            Some((SHA_B.to_owned(), "packages/app/".to_owned()))
        );
    }

    #[test]
    fn a_ref_landing_cannot_rebind_an_existing_checkout() {
        let (mut store, root, _) = synced_store();
        store
            .record_git_checkout_provenance(&root.commit_id, SHA_A, "packages/app/")
            .unwrap();
        let landing = GitSyncLanding::Ref {
            ref_name: "side",
            expected: None,
            commit_id: &root.commit_id,
        };
        let error = store
            .commit_git_sync_with_checkout(landing, SHA_A, Some("packages/other/"))
            .unwrap_err();
        assert!(error.to_string().contains("different Git checkout binding"));
        assert!(store.get_ref("side").is_err());
        assert_eq!(store.get_git_ref_cursor("side").unwrap(), None);
        assert_eq!(
            store.git_checkout_provenance(&root.commit_id).unwrap(),
            Some((SHA_A.to_owned(), "packages/app/".to_owned()))
        );
        assert_eq!(
            store
                .commit_git_sync_with_checkout(landing, SHA_A, Some("packages/app/"))
                .unwrap(),
            root.commit_id
        );
    }

    #[test]
    fn a_lost_cas_records_nothing() {
        let (mut store, root, root_snap) = synced_store();
        // Another writer moved the tracking ref after this sync read its HEAD.
        let other = Commit::new(
            vec![root.commit_id.clone()],
            root.snapshot_id.clone(),
            "other",
            root.seq + 1,
            BTreeSet::new(),
        );
        let other_id = store.put_commit(other).unwrap();
        store
            .cas_ref(TRACKING, Some(&root.commit_id), other_id.clone())
            .unwrap();
        let (next, commit) = next_commit(&root);
        let attempted = commit.commit_id.clone();
        let error = commit_snapshot_onto_recording_git(
            &mut store,
            TRACKING,
            Some((&root, &root_snap)),
            next,
            commit,
            Some(SHA_B),
        )
        .unwrap_err();
        assert!(matches!(error, StoreError::CasFailed { .. }), "{error:?}");
        assert_untouched(&store, &other_id, &root.commit_id, &attempted);

        // The plain-CAS landing (snapshot and commit already stored) rolls back the same way.
        let (next, commit) = next_commit(&root);
        store.put_snapshot(next).unwrap();
        let cid = store.put_commit(commit).unwrap();
        let error = store
            .commit_git_sync(
                GitSyncLanding::Ref {
                    ref_name: TRACKING,
                    expected: Some(&root.commit_id),
                    commit_id: &cid,
                },
                SHA_B,
            )
            .unwrap_err();
        assert!(matches!(error, StoreError::CasFailed { .. }), "{error:?}");
        assert_eq!(store.get_ref(TRACKING).unwrap(), other_id);
        assert_eq!(store.resolve_git_sha(SHA_B).unwrap(), None);
    }

    /// A failure AFTER the ref CAS inside the transaction (here an injected abort on the cursor
    /// write, standing in for a crash) rolls the commit and the ref back with it: the old
    /// two-step code left the ref moved with a stale cursor (and an un-GC'd `\0` intent row).
    #[test]
    fn a_failure_after_the_cas_rolls_everything_back() {
        let (mut store, root, root_snap) = synced_store();
        store
            .conn()
            .execute_batch(
                "CREATE TRIGGER inject_crash BEFORE INSERT ON git_ref_cursors \
                 BEGIN SELECT RAISE(ABORT, 'injected crash'); END;",
            )
            .unwrap();
        let (next, commit) = next_commit(&root);
        let attempted = commit.commit_id.clone();
        let error = commit_snapshot_onto_recording_git(
            &mut store,
            TRACKING,
            Some((&root, &root_snap)),
            next.clone(),
            commit.clone(),
            Some(SHA_B),
        )
        .unwrap_err();
        assert!(error.to_string().contains("injected crash"), "{error}");
        assert_untouched(&store, &root.commit_id, &root.commit_id, &attempted);
        assert_eq!(
            store.head_snapshot(TRACKING).unwrap().1.snapshot_id,
            root_snap.snapshot_id,
            "the HEAD index moved without its ref"
        );

        store
            .conn()
            .execute_batch("DROP TRIGGER inject_crash;")
            .unwrap();
        let landed = commit_snapshot_onto_recording_git(
            &mut store,
            TRACKING,
            Some((&root, &root_snap)),
            next,
            commit,
            Some(SHA_B),
        )
        .unwrap();
        assert_eq!(
            store.get_git_ref_cursor(TRACKING).unwrap(),
            Some((SHA_B.to_string(), landed.commit_id))
        );
    }

    #[test]
    fn a_malformed_sha_is_refused_before_anything_lands() {
        let (mut store, root, root_snap) = synced_store();
        let (next, commit) = next_commit(&root);
        let attempted = commit.commit_id.clone();
        let error = commit_snapshot_onto_recording_git(
            &mut store,
            TRACKING,
            Some((&root, &root_snap)),
            next,
            commit,
            Some("not-a-sha"),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("not a git commit SHA"),
            "{error}"
        );
        assert_untouched(&store, &root.commit_id, &root.commit_id, &attempted);
    }

    /// Pre-#246 databases hold `\0sace.git-sync:<commit>:<ref>` rows. Opening retires them: one
    /// whose commit is its ref's HEAD while the cursor lags is promoted first; every one is
    /// deleted, and no Git sync writes a new one.
    #[test]
    fn legacy_intent_rows_are_promoted_then_deleted_on_open() {
        let path =
            std::env::temp_dir().join(format!("sace-git-sync-legacy-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let (root, next_id) = {
            let mut store = SqliteStore::open(&path, 4).unwrap();
            let root = store
                .ensure_root(snapshot("fn alpha_fn() {}"), TRACKING)
                .unwrap();
            store.record_git_ref_cursor(TRACKING, SHA_A, &root).unwrap();
            let root_commit = store.get_commit(&root).unwrap();
            let (next, commit) = next_commit(&root_commit);
            store.put_snapshot(next).unwrap();
            let next_id = store.put_commit(commit).unwrap();
            // The old code: intent row, CAS, then a crash before the cursor write.
            store
                .record_git_ref_cursor(
                    &format!("\0sace.git-sync:{next_id}:{TRACKING}"),
                    SHA_B,
                    &next_id,
                )
                .unwrap();
            store
                .cas_ref(TRACKING, Some(&root), next_id.clone())
                .unwrap();
            // An abandoned attempt (lost CAS): never promoted.
            store
                .record_git_ref_cursor(&format!("\0sace.git-sync:{root}:other-ref"), SHA_B, &root)
                .unwrap();
            (root, next_id)
        };
        let store = SqliteStore::open(&path, 4).unwrap();
        assert_eq!(
            store.get_git_ref_cursor(TRACKING).unwrap(),
            Some((SHA_B.to_string(), next_id.clone()))
        );
        assert_eq!(store.resolve_git_sha(SHA_B).unwrap(), Some(next_id.clone()));
        let legacy: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM git_ref_cursors \
                 WHERE substr(CAST(ref_name AS BLOB), 1, 1) = X'00'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(legacy, 0);
        assert_eq!(store.get_git_ref_cursor("other-ref").unwrap(), None);
        drop(store);
        let _ = root;
        for suffix in ["", "-wal", "-shm"] {
            let mut p = path.as_os_str().to_owned();
            p.push(suffix);
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(test)]
mod memory_budget_tests {
    use super::{
        BoundedSnapshotCache, DEFAULT_SNAPSHOT_CACHE_MAX_BYTES, ObjectStore, Snapshot, SqliteStore,
        SymbolDiffKind, SymbolVersion, estimate_snapshot_bytes,
    };
    use sace_model::{Commit, Container, Contract};
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;

    fn make_sym(id: &str, body: &str, alive: bool) -> SymbolVersion {
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive,
            language: "rust".into(),
            kind: "function".into(),
            display_name: id.into(),
            namespace: "value".into(),
            container_id: "ctr_a".into(),
            parent_id: None,
            visibility: "pub".into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new("rust", format!("pub fn {id}();")),
            refs: BTreeSet::new(),
            order_rank: 1,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 1,
            source_line: None,
        };
        sv.rehash();
        sv
    }

    fn make_snap(syms: Vec<SymbolVersion>) -> Snapshot {
        let mut ctr = Container::new("ctr_a", "rust", "file", "src/lib.rs", false);
        ctr.members = syms.iter().map(|s| s.symbol_id.clone()).collect();
        ctr.rehash();
        Snapshot::from_maps(
            syms.into_iter().map(|s| (s.symbol_id.clone(), s)).collect(),
            BTreeMap::from([(ctr.container_id.clone(), ctr)]),
        )
    }

    #[test]
    fn cold_snapshot_joins_match_stored_snapshot_and_fail_closed() {
        use sace_engine::StoreError;

        let _guard = crate::HEAVY_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut store = SqliteStore::open_in_memory(0).unwrap();
        let expected = make_snap(
            (0..300)
                .map(|i| make_sym(&format!("sym_{i}"), "fn original() {}", true))
                .collect(),
        );
        let id = store.put_snapshot(expected.clone()).unwrap();
        assert_eq!(store.get_snapshot(&id).unwrap(), expected);

        let hash = &expected.symbols["sym_0"].version_hash;
        let corrupt = b"not JSON".as_slice();
        store
            .conn()
            .execute(
                "UPDATE symbol_blobs SET payload = ?2 WHERE version_hash = ?1",
                rusqlite::params![hash, corrupt],
            )
            .unwrap();
        let expected_error = crate::codec::decode_blob::<SymbolVersion>(corrupt).unwrap_err();
        assert_eq!(
            store.get_snapshot(&id).unwrap_err().to_string(),
            expected_error.to_string(),
        );
        store
            .conn()
            .execute("DELETE FROM symbol_blobs WHERE version_hash = ?1", [hash])
            .unwrap();
        assert!(matches!(
            store.get_snapshot(&id),
            Err(StoreError::SnapshotNotFound(message)) if message.contains(hash)
        ));
        store
            .conn()
            .execute(
                "INSERT INTO symbol_blobs VALUES (?1, ?2)",
                rusqlite::params![
                    hash,
                    crate::codec::encode_blob(&expected.symbols["sym_0"]).unwrap()
                ],
            )
            .unwrap();
        let hash = &expected.containers["ctr_a"].container_hash;
        store
            .conn()
            .execute(
                "DELETE FROM container_blobs WHERE container_hash = ?1",
                [hash],
            )
            .unwrap();
        assert!(matches!(
            store.get_snapshot(&id),
            Err(StoreError::SnapshotNotFound(message)) if message.contains(hash)
        ));
    }

    #[test]
    fn large_cached_ancestor_reconstructs_four_deltas_without_base_blobs() {
        use sace_engine::{CommitPins, DeltaCommit};

        let _guard = crate::HEAVY_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut store = SqliteStore::open_in_memory(8).unwrap();
        let mut base = make_snap(
            (0..=crate::snapshot_cache::MAX_CACHED_SNAP_SYMS)
                .map(|i| make_sym(&format!("sym_{i}"), "fn original() {}", true))
                .collect(),
        );
        let removed = Container::new("removed", "rust", "file", "removed.rs", false);
        base.containers
            .insert(removed.container_id.clone(), removed.clone());
        base.compute_id();
        let mut parent = store.ensure_root(base.clone(), "main").unwrap();
        let mut expected = base.clone();
        let mut intermediate = String::new();
        let extra = Container::new("extra", "rust", "file", "extra.rs", false);
        for step in 1..=4 {
            let old_id = expected.snapshot_id.clone();
            let mut symbols = BTreeMap::new();
            let mut containers = BTreeMap::new();
            let mut deleted = BTreeSet::new();
            match step {
                1 => {
                    let edited = make_sym("sym_0", "fn edited() {}", true);
                    symbols.insert(edited.symbol_id.clone(), edited);
                }
                2 => {
                    let killed = make_sym("sym_1", "fn original() {}", false);
                    symbols.insert(killed.symbol_id.clone(), killed);
                }
                3 => {
                    containers.insert(extra.container_id.clone(), extra.clone());
                }
                4 => {
                    deleted.insert(removed.container_id.clone());
                }
                _ => unreachable!(),
            }
            expected.symbols.extend(symbols.clone());
            expected.containers.extend(containers.clone());
            for id in &deleted {
                expected.containers.remove(id);
            }
            expected.compute_id();
            if step == 2 {
                intermediate.clone_from(&expected.snapshot_id);
            }
            let commit = Commit::new(
                vec![parent.clone()],
                expected.snapshot_id.clone(),
                "main",
                step,
                symbols.keys().cloned().collect(),
            );
            parent = store
                .commit_delta_full(DeltaCommit {
                    ref_name: "main",
                    expected_parent_commit: &parent,
                    parent_snapshot_id: &old_id,
                    new_snapshot_id: &expected.snapshot_id,
                    commit: &commit,
                    delta_symbols: &symbols,
                    delta_containers: &containers,
                    deleted_containers: &deleted,
                    pins: CommitPins::NONE,
                })
                .unwrap();
        }

        assert_eq!(
            SqliteStore::delta_chain(&store.conn(), &expected.snapshot_id)
                .unwrap()
                .len(),
            5,
        );
        store.cache().clear();
        assert_eq!(store.get_snapshot(&expected.snapshot_id).unwrap(), expected);
        store.cache().clear();
        assert_eq!(store.get_snapshot(&base.snapshot_id).unwrap(), base);
        store
            .conn()
            .execute(
                "DELETE FROM symbol_blobs WHERE version_hash = ?1",
                [&base.symbols["sym_2"].version_hash],
            )
            .unwrap();
        // This succeeds only if the cold-loaded large base was cached and reused.
        assert_eq!(store.get_snapshot(&expected.snapshot_id).unwrap(), expected);
        assert_eq!(store.cache().len(), 2);
        assert_eq!(store.get_snapshot(&base.snapshot_id).unwrap(), base);

        // A cached intermediate ancestor also bypasses every earlier blob load.
        store.cache().clear();
        store
            .conn()
            .execute(
                "INSERT INTO symbol_blobs VALUES (?1, ?2)",
                rusqlite::params![
                    base.symbols["sym_2"].version_hash,
                    crate::codec::encode_blob(&base.symbols["sym_2"]).unwrap()
                ],
            )
            .unwrap();
        assert!(!store.get_snapshot(&intermediate).unwrap().symbols["sym_1"].alive);
        store
            .conn()
            .execute(
                "DELETE FROM symbol_blobs WHERE version_hash = ?1",
                [&expected.symbols["sym_0"].version_hash],
            )
            .unwrap();
        assert_eq!(store.get_snapshot(&expected.snapshot_id).unwrap(), expected);
        store.cache().clear();
        assert!(matches!(
            store.get_snapshot(&expected.snapshot_id),
            Err(sace_engine::StoreError::SnapshotNotFound(message))
                if message.contains(&expected.symbols["sym_0"].version_hash)
        ));
    }

    #[test]
    fn shared_snapshot_reuses_cache_allocation_and_owned_read_is_independent() {
        let mut store = SqliteStore::open_in_memory(8).unwrap();
        let original = make_snap(vec![make_sym("a", "fn a() {}", true)]);
        let id = store.put_snapshot(original.clone()).unwrap();
        store.cache().clear();

        let cold = store.get_snapshot_shared(&id).unwrap();
        let warm = store.get_snapshot_shared(&id).unwrap();
        assert_eq!(*cold, original);
        assert!(Arc::ptr_eq(&cold, &warm));

        let mut owned = store.get_snapshot(&id).unwrap();
        assert_eq!(owned, original);
        owned.symbols.get_mut("a").unwrap().body.clear();
        assert_eq!(*store.get_snapshot_shared(&id).unwrap(), original);
    }

    #[test]
    fn bounded_snapshot_cache_evicts_lru_by_byte_budget() {
        let s1 = make_snap(vec![make_sym("a", &"x".repeat(2048), true)]);
        let s2 = make_snap(vec![make_sym("b", &"y".repeat(2048), true)]);
        let s3 = make_snap(vec![make_sym("c", &"z".repeat(2048), true)]);
        let single_bytes = estimate_snapshot_bytes(&s1);
        assert!(single_bytes > 2048);

        // Allow up to 2 snapshots by byte budget, even though entry capacity is 10.
        let mut cache = BoundedSnapshotCache::with_max_bytes(10, single_bytes * 2 + 64);
        cache.insert(s1.snapshot_id.clone(), s1.clone());
        cache.insert(s2.snapshot_id.clone(), s2.clone());
        assert_eq!(cache.len(), 2);
        assert!(cache.used_bytes() <= single_bytes * 2 + 64);

        // Touch s1 so s2 is evicted when s3 is inserted.
        assert!(cache.get(&s1.snapshot_id).is_some());
        cache.insert(s3.snapshot_id.clone(), s3.clone());
        assert_eq!(cache.len(), 2);
        assert!(cache.get(&s2.snapshot_id).is_none());
        assert!(cache.get(&s1.snapshot_id).is_some());
        assert!(cache.get(&s3.snapshot_id).is_some());

        // Single oversized snapshot is never cached.
        let huge = make_snap(vec![make_sym("h", &"w".repeat(16_384), true)]);
        cache.insert(huge.snapshot_id.clone(), huge.clone());
        assert!(cache.get(&huge.snapshot_id).is_none());

        cache.clear();
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.used_bytes(), 0);
        assert_eq!(DEFAULT_SNAPSHOT_CACHE_MAX_BYTES, 32 * 1024 * 1024);
    }

    #[test]
    fn sqlite_store_shrink_memory_and_pragma_caps() {
        let path =
            std::env::temp_dir().join(format!("sace-sqlite-mem-budget-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut store = SqliteStore::open_with_pool(&path, 64, 2).unwrap();
        let snap = make_snap(vec![make_sym("a", "pub fn a() {}", true)]);
        store.put_snapshot(snap).unwrap();
        assert_eq!(store.cache().len(), 1);

        let (cache_size, mmap_size): (i64, Option<i64>) = {
            let conn = store.conn();
            let c: i64 = conn
                .query_row("PRAGMA cache_size;", [], |r| r.get(0))
                .unwrap();
            let m: Option<i64> = rusqlite::OptionalExtension::optional(conn.query_row(
                "PRAGMA mmap_size;",
                [],
                |r| r.get(0),
            ))
            .unwrap();
            (c, m)
        };
        assert_eq!(cache_size, -16384);
        if let Some(m) = mmap_size {
            assert!(m <= 67_108_864, "mmap_size={m}");
        }

        store.shrink_memory();
        assert_eq!(store.cache().len(), 0);
        assert_eq!(store.cache().used_bytes(), 0);
        drop(store);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn diff_symbol_changes_handles_linear_and_diverged_delta_chains() {
        let mut store = SqliteStore::open_in_memory(64).unwrap();
        let base = make_snap(vec![
            make_sym("keep", "pub fn keep() {}", true),
            make_sym("edit", "pub fn edit() { 1 }", true),
            make_sym("drop_me", "pub fn drop_me() {}", true),
        ]);
        let base_id = store.put_snapshot(base.clone()).unwrap();
        let root_commit = Commit::new(vec![], base_id.clone(), "init", 0, BTreeSet::new());
        let root_cid = store.put_commit(root_commit).unwrap();
        store.cas_ref("main", None, root_cid.clone()).unwrap();
        store.cas_ref("feat", None, root_cid.clone()).unwrap();

        let branch_syms = vec![
            make_sym("keep", "pub fn keep() {}", true),
            make_sym("edit", "pub fn edit() { 2 }", true),
            make_sym("drop_me", "pub fn drop_me() {}", false),
            make_sym("added", "pub fn added() {}", true),
        ];
        let branch = make_snap(branch_syms.clone());
        let branch_delta: BTreeMap<_, _> = branch_syms
            .into_iter()
            .filter(|s| s.symbol_id != "keep")
            .map(|s| (s.symbol_id.clone(), s))
            .collect();
        let feat_commit = Commit::new(
            vec![root_cid.clone()],
            branch.snapshot_id.clone(),
            "agent",
            1,
            BTreeSet::new(),
        );
        store
            .commit_delta(
                "feat",
                &root_cid,
                &base_id,
                branch.snapshot_id.clone(),
                feat_commit,
                &branch_delta,
                &branch.containers,
            )
            .unwrap();

        let linear = store
            .diff_symbol_changes(&base_id, &branch.snapshot_id)
            .unwrap();
        assert_eq!(
            linear,
            vec![
                ("added".to_string(), SymbolDiffKind::Added),
                ("drop_me".to_string(), SymbolDiffKind::Removed),
                ("edit".to_string(), SymbolDiffKind::Modified),
            ]
        );

        // Diverged main branch from the same base: main adds `main_only`, branch adds `added`.
        let main_only = make_sym("main_only", "pub fn main_only() {}", true);
        let main_next = make_snap(vec![
            make_sym("keep", "pub fn keep() {}", true),
            make_sym("edit", "pub fn edit() { 1 }", true),
            make_sym("drop_me", "pub fn drop_me() {}", true),
            main_only.clone(),
        ]);
        let main_commit = Commit::new(
            vec![root_cid.clone()],
            main_next.snapshot_id.clone(),
            "agent",
            2,
            BTreeSet::new(),
        );
        store
            .commit_delta(
                "main",
                &root_cid,
                &base_id,
                main_next.snapshot_id.clone(),
                main_commit,
                &BTreeMap::from([(main_only.symbol_id.clone(), main_only)]),
                &main_next.containers,
            )
            .unwrap();

        let diverged = store
            .diff_symbol_changes(&main_next.snapshot_id, &branch.snapshot_id)
            .unwrap();
        assert_eq!(
            diverged,
            vec![
                ("added".to_string(), SymbolDiffKind::Added),
                ("drop_me".to_string(), SymbolDiffKind::Removed),
                ("edit".to_string(), SymbolDiffKind::Modified),
                ("main_only".to_string(), SymbolDiffKind::Removed),
            ]
        );
    }

    #[test]
    fn diff_symbol_changes_ignores_disambiguated_blob_key_suffix_after_revert() {
        use sace_engine::{CommitPins, DeltaCommit};
        let mut store = SqliteStore::open_in_memory(16).unwrap();
        let make_ver = |body: &str, ver: u64, commit: &str| {
            let mut sv = make_sym("a", body, true);
            sv.sym_ver = ver;
            sv.body_commit = commit.to_owned();
            sv.meta_commit = commit.to_owned();
            sv.last_commit = commit.to_owned();
            sv.rehash();
            sv
        };

        let s0 = make_snap(vec![make_ver("pub fn a() -> u32 { 1 }", 1, "c0")]);
        let sid0 = store.put_snapshot(s0).unwrap();
        let c0 = Commit::new(vec![], sid0.clone(), "a", 0, BTreeSet::new());
        let cid0 = store.put_commit(c0).unwrap();
        store.cas_ref("main", None, cid0.clone()).unwrap();

        let sv1 = make_ver("pub fn a() -> u32 { 2 }", 2, "c1");
        let mut d1 = BTreeMap::new();
        d1.insert(sv1.symbol_id.clone(), sv1.clone());
        let s1 = make_snap(vec![sv1]);
        let c1 = Commit::new(
            vec![cid0.clone()],
            s1.snapshot_id.clone(),
            "a",
            1,
            BTreeSet::new(),
        );
        let cid1 = store
            .commit_delta_full(DeltaCommit {
                ref_name: "main",
                expected_parent_commit: &cid0,
                parent_snapshot_id: &sid0,
                new_snapshot_id: &s1.snapshot_id,
                commit: &c1,
                delta_symbols: &d1,
                delta_containers: &BTreeMap::new(),
                deleted_containers: &BTreeSet::new(),
                pins: CommitPins::NONE,
            })
            .unwrap();

        // Revert to original body with bumped sym_ver/last_commit -> stores `<hash>~<16hex>`.
        let sv2 = make_ver("pub fn a() -> u32 { 1 }", 3, "c2");
        let mut d2 = BTreeMap::new();
        d2.insert(sv2.symbol_id.clone(), sv2.clone());
        let s2 = make_snap(vec![sv2]);
        let c2 = Commit::new(
            vec![cid1.clone()],
            s2.snapshot_id.clone(),
            "a",
            2,
            BTreeSet::new(),
        );
        store
            .commit_delta_full(DeltaCommit {
                ref_name: "main",
                expected_parent_commit: &cid1,
                parent_snapshot_id: &s1.snapshot_id,
                new_snapshot_id: &s2.snapshot_id,
                commit: &c2,
                delta_symbols: &d2,
                delta_containers: &BTreeMap::new(),
                deleted_containers: &BTreeSet::new(),
                pins: CommitPins::NONE,
            })
            .unwrap();

        let changes = store.diff_symbol_changes(&sid0, &s2.snapshot_id).unwrap();
        assert!(
            changes.is_empty(),
            "reverted symbol must report 0 changes, got {changes:?}"
        );
    }
}

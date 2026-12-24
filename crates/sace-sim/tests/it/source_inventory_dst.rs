//! Seeded source publication failures, stale writers, and historical reads after reopen.

use sace_engine::{CommitEngine, CommitPins, DeltaCommit, LanguageAdapter, ObjectStore, TxId};
use sace_model::{Commit, Snapshot, SymbolId};
use sace_server::group_commit::{GroupCommitReport, GroupTxOutcome};
use sace_sim::SplitMix64;
use sace_store_sqlite::SqliteStore;
use sace_store_sqlite::source_inventory::{SourceChange, SourceInput, SourceKind, SourceStatus};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Cursor, Read};
use std::path::Path;
use std::sync::Arc;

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

struct NativeFixtureAdapter(sace_adapter_ts::TsAdapter);

sace_engine::delegate_language_adapter! {
    impl LanguageAdapter for NativeFixtureAdapter => |this| this.0;

    fn parse_in_memory(&self, path: &str, content: &str) -> Result<Snapshot, InMemoryParseError> {
        // Model an adapter that discards insignificant whitespace on blank lines.
        self.0.parse_in_memory(path, &content.replace("\r\n  \r\n", "\r\n\r\n"))
    }

    fn validate_scoped(
        &self, _overlay: &Snapshot, _to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }

    fn validate_scoped_with_hints(
        &self, overlay: &Snapshot, to_check: &BTreeSet<SymbolId>, _hints: ValidationHints,
    ) -> Result<(), Vec<Diagnostic>> {
        self.validate_scoped(overlay, to_check)
    }
}

fn native_bytes(values: [u16; 2]) -> String {
    format!(
        "// exact prefix\r\n\r\nexport function left( ) {{ return {}; }}\r\n\r\n\
         // space before line end  \r\nexport function right( ) {{ return {}; }}\r\n",
        values[0], values[1]
    )
}

const NATIVE_PATH: &str = "fixture.ts";

fn native_fixture(
    database: &Path,
    adapter: &NativeFixtureAdapter,
    initial: &str,
) -> (SqliteStore, Commit, [SymbolId; 2]) {
    let mut store = SqliteStore::open(database, 0).unwrap();
    let root_graph = adapter.parse_in_memory(NATIVE_PATH, initial).unwrap();
    let symbol_ids = ["left", "right"].map(|name| {
        root_graph
            .symbols
            .values()
            .find(|symbol| symbol.display_name == name)
            .unwrap()
            .symbol_id
            .clone()
    });
    let root = Commit::new(
        vec![],
        root_graph.snapshot_id.clone(),
        "seed",
        0,
        BTreeSet::new(),
    );
    let input = SourceInput {
        path: NATIVE_PATH.as_bytes().to_vec(),
        kind: SourceKind::File { executable: false },
        size: Some(initial.len() as u64),
        status: SourceStatus::Indexed,
        reason: None,
        content: Some(Box::new(Cursor::new(initial.as_bytes().to_vec()))),
    };
    store
        .bulk_initial_import_with_sources(root_graph, root.clone(), "main", [Ok(input)])
        .unwrap();
    (store, root, symbol_ids)
}

fn stage_native_replace(
    store: &mut SqliteStore,
    engine: &mut CommitEngine,
    adapter: &NativeFixtureAdapter,
    symbol_id: &SymbolId,
    old: &str,
    new: &str,
) -> TxId {
    let tx = engine.begin_tx(store, "agent", "main").unwrap();
    let head = store.get_commit(&store.get_ref("main").unwrap()).unwrap();
    let mut write = store
        .get_symbol_in_snapshot(&head.snapshot_id, symbol_id)
        .unwrap()
        .unwrap();
    assert!(write.body.contains(old), "{write:?}");
    write.body = write.body.replace(old, new);
    engine
        .stage_write(store, adapter, tx, write, BTreeSet::new())
        .unwrap();
    tx
}

#[test]
fn seeded_same_file_mvcc_lands_original_layout_and_current_sibling_bytes() {
    use sace_engine::CommitError;

    let scratch = sace_host::ScratchDir::new("native-graph-source-dst").unwrap();
    let adapter = NativeFixtureAdapter(sace_adapter_ts::TsAdapter::default());
    for seed in 0..8 {
        let mut rng = SplitMix64::new(seed);
        let database = scratch.path().join(format!("{seed}.sace.db"));
        let mut values = [11, 22];
        let initial = native_bytes(values);
        let (mut store, root, symbol_ids) = native_fixture(&database, &adapter, &initial);

        let mut engine = CommitEngine::new(2);
        let mut history = vec![(root, initial)];
        for batch in 0..4 {
            let mut order = [0, 1];
            if rng.next_u64() % 2 == 1 {
                order.reverse();
            }
            let replacements = [batch * 10 + 100, batch * 10 + 200];
            let staged = [
                (order[0], replacements[order[0]]),
                (order[1], replacements[order[1]]),
                (order[0], replacements[order[0]] + 1),
            ]
            .map(|(lane, replacement)| {
                stage_native_replace(
                    &mut store,
                    &mut engine,
                    &adapter,
                    &symbol_ids[lane],
                    &format!("return {}", values[lane]),
                    &format!("return {replacement}"),
                )
            });
            for (lane, tx) in order.into_iter().zip(staged) {
                let commit = engine.commit(&mut store, &adapter, tx).unwrap();
                assert_eq!(
                    commit.parents,
                    [history.last().unwrap().0.commit_id.clone()]
                );
                values[lane] = replacements[lane];
                history.push((commit, native_bytes(values)));
                drop(store);
                store = SqliteStore::open(&database, 0).unwrap();
            }
            let refuse = engine.commit(&mut store, &adapter, staged[2]);
            assert!(
                matches!(refuse, Err(CommitError::WriteConflict(_))),
                "seed {seed}, batch {batch}: {refuse:?}"
            );
            engine.abort(&mut store, staged[2]).unwrap();
            assert_eq!(
                store.get_ref("main").unwrap(),
                history.last().unwrap().0.commit_id
            );
            for (commit, expected) in &history {
                assert_eq!(
                    store
                        .read_source(&commit.commit_id, NATIVE_PATH.as_bytes(), 512)
                        .unwrap(),
                    expected.as_bytes(),
                    "seed {seed}, batch {batch}"
                );
            }
        }
    }
}

fn publish_native_group(
    store: SqliteStore,
    adapter: &Arc<NativeFixtureAdapter>,
    engine: &CommitEngine,
    txs: [TxId; 2],
) -> GroupCommitReport {
    use sace_engine::CommitMeta;
    use sace_server::compiler_pool::SharedStore;
    use sace_server::group_commit::{GroupCommitConfig, GroupCommitter, PendingCommit};
    use std::sync::Mutex;

    let pending = txs.map(|tx| PendingCommit {
        tx: engine.active_tx(tx).unwrap().clone(),
        meta: CommitMeta::default(),
    });
    let store: SharedStore = Arc::new(Mutex::new(store));
    let committer = GroupCommitter::new(store, adapter.clone(), GroupCommitConfig::default());
    committer
        .commit_batch(adapter.as_ref(), Vec::from(pending))
        .unwrap()
}

fn committed_native_group(report: &GroupCommitReport) -> Vec<&Commit> {
    assert_eq!(report.batches, 1, "{report:?}");
    assert_eq!(report.validation_passes, 1, "{report:?}");
    let commits: Vec<_> = report
        .outcomes
        .iter()
        .map(|(_, outcome)| match outcome {
            GroupTxOutcome::Committed { commit } => commit,
            _ => panic!("unexpected outcome: {outcome:?}"),
        })
        .collect();
    assert_eq!(commits.len(), 2);
    assert_eq!(report.published_heads, [commits[1].commit_id.clone()]);
    commits
}

#[test]
fn grouped_native_publication_preserves_source_at_each_commit() {
    let scratch = sace_host::ScratchDir::new("group-native-graph-source").unwrap();
    let database = scratch.path().join("group.sace.db");
    let adapter = Arc::new(NativeFixtureAdapter(sace_adapter_ts::TsAdapter::default()));
    let initial = native_bytes([11, 22]);
    let (mut store, root, symbols) = native_fixture(&database, &adapter, &initial);
    let probe = rusqlite::Connection::open(&database).unwrap();
    probe
        .execute_batch(
            "CREATE TABLE native_ref_writes(tip TEXT NOT NULL);
             CREATE TRIGGER track_native_ref_writes AFTER UPDATE OF commit_id ON refs
             WHEN NEW.name = 'main'
             BEGIN
               INSERT INTO native_ref_writes(tip) VALUES (NEW.commit_id);
             END;",
        )
        .unwrap();
    let mut engine = CommitEngine::new(2);
    let txs = [0, 1].map(|lane| {
        stage_native_replace(
            &mut store,
            &mut engine,
            &adapter,
            &symbols[lane],
            ["return 11", "return 22"][lane],
            ["return 101", "return 202"][lane],
        )
    });
    let report = publish_native_group(store, &adapter, &engine, txs);
    let commits = committed_native_group(&report);
    let ref_writes: (i64, Option<String>) = probe
        .query_row(
            "SELECT COUNT(*), MIN(tip) FROM native_ref_writes",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(ref_writes, (1, Some(commits[1].commit_id.clone())));
    assert_eq!(commits[0].parents, std::slice::from_ref(&root.commit_id));
    assert_eq!(commits[1].parents, [commits[0].commit_id.clone()]);
    let reader = SqliteStore::open(&database, 0).unwrap();
    for (commit, want) in [
        (&root, initial),
        (commits[0], native_bytes([101, 22])),
        (commits[1], native_bytes([101, 202])),
    ] {
        assert_eq!(
            reader
                .read_source(&commit.commit_id, NATIVE_PATH.as_bytes(), 512)
                .unwrap(),
            want.as_bytes()
        );
    }
    assert_eq!(reader.get_ref("main").unwrap(), commits[1].commit_id);
    for (symbol, expected) in symbols.iter().zip(["return 101", "return 202"]) {
        let actual = reader
            .get_symbol_in_snapshot(&commits[1].snapshot_id, symbol)
            .unwrap()
            .unwrap();
        assert!(actual.body.contains(expected), "{actual:?}");
    }
}

#[test]
fn multiline_native_edit_keeps_crlf_exactly_once() {
    let scratch = sace_host::ScratchDir::new("native-multiline-crlf").unwrap();
    let database = scratch.path().join("multiline.sace.db");
    let adapter = NativeFixtureAdapter(sace_adapter_ts::TsAdapter::default());
    let initial = native_bytes([11, 22]);
    let (mut store, root, symbols) = native_fixture(&database, &adapter, &initial);
    let mut engine = CommitEngine::new(2);
    let single_line = "{ return 11; }";
    let multi_line = "{\r\n    return 111;\r\n}";
    let tx = stage_native_replace(
        &mut store,
        &mut engine,
        &adapter,
        &symbols[0],
        single_line,
        multi_line,
    );
    let commit = engine.commit(&mut store, &adapter, tx).unwrap();
    assert_eq!(commit.parents, [root.commit_id]);
    assert_eq!(
        store
            .read_source(&commit.commit_id, NATIVE_PATH.as_bytes(), 512)
            .unwrap(),
        initial.replace(single_line, multi_line).as_bytes()
    );
}

fn stage_native_spacing(
    store: &mut SqliteStore,
    engine: &mut CommitEngine,
    adapter: &NativeFixtureAdapter,
    root: &Commit,
    initial: &str,
) -> (TxId, String) {
    let proposed = initial.replacen("\r\n\r\n", "\r\n  \r\n", 1);
    let proposed_graph = adapter.parse_in_memory(NATIVE_PATH, &proposed).unwrap();
    assert_eq!(proposed_graph.snapshot_id, root.snapshot_id);

    let tx = engine.begin_tx(store, "agent", "main").unwrap();
    let container = proposed_graph.containers.values().next().unwrap();
    assert!(
        engine
            .stage_source_write(
                store,
                adapter,
                tx,
                NATIVE_PATH,
                &container.container_id,
                proposed.clone(),
            )
            .unwrap()
    );
    (tx, proposed)
}

#[test]
fn native_source_only_write_gets_its_own_revision() {
    let scratch = sace_host::ScratchDir::new("native-source-only-write").unwrap();
    let database = scratch.path().join("source-only.sace.db");
    let adapter = NativeFixtureAdapter(sace_adapter_ts::TsAdapter::default());
    let initial = native_bytes([11, 22]);
    let (mut store, root, _) = native_fixture(&database, &adapter, &initial);
    let mut engine = CommitEngine::new(2);
    let (tx, proposed) = stage_native_spacing(&mut store, &mut engine, &adapter, &root, &initial);
    let commit = engine.commit(&mut store, &adapter, tx).unwrap();
    assert_ne!(root.commit_id, commit.commit_id);
    assert_eq!(commit.parents, std::slice::from_ref(&root.commit_id));
    assert_eq!(store.get_ref("main").unwrap(), commit.commit_id);
    for (id, want) in [(&root.commit_id, initial), (&commit.commit_id, proposed)] {
        assert_eq!(
            store.read_source(id, NATIVE_PATH.as_bytes(), 512).unwrap(),
            want.as_bytes()
        );
    }
}

#[test]
fn grouped_native_source_only_write_is_published_with_graph_change() {
    let scratch = sace_host::ScratchDir::new("group-native-source-only-write").unwrap();
    let database = scratch.path().join("group-source-only.sace.db");
    let adapter = Arc::new(NativeFixtureAdapter(sace_adapter_ts::TsAdapter::default()));
    let initial = native_bytes([11, 22]);
    let (mut store, root, symbols) = native_fixture(&database, &adapter, &initial);
    let mut engine = CommitEngine::new(2);
    let (layout, spaced) = stage_native_spacing(&mut store, &mut engine, &adapter, &root, &initial);
    let edit = stage_native_replace(
        &mut store,
        &mut engine,
        &adapter,
        &symbols[1],
        "return 22",
        "return 202",
    );
    let report = publish_native_group(store, &adapter, &engine, [layout, edit]);
    let commits = committed_native_group(&report);
    assert_eq!(commits[0].parents, [root.commit_id]);
    assert_eq!(commits[1].parents, [commits[0].commit_id.clone()]);

    let reader = SqliteStore::open(&database, 0).unwrap();
    assert_eq!(reader.get_ref("main").unwrap(), commits[1].commit_id);
    for (commit, want) in [
        (commits[0], spaced.clone()),
        (commits[1], spaced.replace("return 22", "return 202")),
    ] {
        assert_eq!(
            reader
                .read_source(&commit.commit_id, NATIVE_PATH.as_bytes(), 512)
                .unwrap(),
            want.as_bytes()
        );
    }
}

/// A whole-file write edited again in its own transaction keeps its bytes around the edit. If
/// another commit changed the file since, the write is refused and the other commit stays.
#[test]
fn native_whole_file_write_takes_its_own_later_edit_but_no_concurrent_one() {
    for concurrent in [false, true] {
        let scratch = sace_host::ScratchDir::new("native-write-then-edit").unwrap();
        let database = scratch.path().join("write-then-edit.sace.db");
        let adapter = NativeFixtureAdapter(sace_adapter_ts::TsAdapter::default());
        let initial = native_bytes([11, 22]);
        let (mut store, root, symbols) = native_fixture(&database, &adapter, &initial);
        let mut engine = CommitEngine::new(2);
        let (tx, spaced) = stage_native_spacing(&mut store, &mut engine, &adapter, &root, &initial);
        let mut write = store
            .get_symbol_in_snapshot(&root.snapshot_id, &symbols[1])
            .unwrap()
            .unwrap();
        write.body = write.body.replace("return 22", "return 202");
        engine
            .stage_write(&store, &adapter, tx, write, BTreeSet::new())
            .unwrap();
        // As after a restart of the host.
        let saved = serde_json::to_string(engine.active_tx(tx).unwrap()).unwrap();
        assert_eq!(
            serde_json::from_str::<sace_engine::TxHandle>(&saved)
                .unwrap()
                .staged_source_writes[NATIVE_PATH]
                .projection,
            engine.active_tx(tx).unwrap().staged_source_writes[NATIVE_PATH].projection,
        );
        let mut want = spaced.replace("return 22", "return 202");
        if concurrent {
            let (old, new) = ("return 11", "return 101");
            let other =
                stage_native_replace(&mut store, &mut engine, &adapter, &symbols[0], old, new);
            engine.commit(&mut store, &adapter, other).unwrap();
            want = initial.replace(old, new);
        }
        assert_eq!(engine.commit(&mut store, &adapter, tx).is_err(), concurrent);
        let head = store.get_ref("main").unwrap();
        assert_eq!(
            store
                .read_source(&head, NATIVE_PATH.as_bytes(), 512)
                .unwrap(),
            want.as_bytes()
        );
    }
}

#[test]
fn native_group_rolls_back_first_revision_when_second_source_is_stale() {
    use sace_engine::CommitMeta;
    use sace_engine::commit::build_authored_delta_step;

    let scratch = sace_host::ScratchDir::new("group-source-rollback").unwrap();
    let database = scratch.path().join("rollback.sace.db");
    let adapter = NativeFixtureAdapter(sace_adapter_ts::TsAdapter::default());
    let initial = native_bytes([11, 22]);
    let (mut store, root, symbols) = native_fixture(&database, &adapter, &initial);
    let mut engine = CommitEngine::new(2);
    let edit = stage_native_replace(
        &mut store,
        &mut engine,
        &adapter,
        &symbols[1],
        "return 22",
        "return 202",
    );
    let (layout, _) = stage_native_spacing(&mut store, &mut engine, &adapter, &root, &initial);
    let edit = engine.active_tx(edit).unwrap();
    let layout = engine.active_tx(layout).unwrap();
    let graph = store.get_snapshot(&root.snapshot_id).unwrap();
    let first = build_authored_delta_step(
        edit,
        &BTreeMap::new(),
        &CommitMeta::default(),
        (&root.commit_id, &root.snapshot_id, root.seq),
        &graph.symbols,
        &graph.containers,
        true,
    );
    let second = build_authored_delta_step(
        layout,
        &BTreeMap::new(),
        &CommitMeta::default(),
        (
            &first.commit.commit_id,
            &first.new_snapshot_id,
            first.commit.seq,
        ),
        &BTreeMap::new(),
        &BTreeMap::new(),
        true,
    );
    let result = store.commit_projected_delta_chain(
        &[
            (first.as_delta_commit(CommitPins::NONE), edit),
            (second.as_delta_commit(CommitPins::NONE), layout),
        ],
        &adapter,
    );
    assert!(
        result.is_err_and(|error| error.to_string().contains("whole-file projection changed")),
        "the stale whole-file source must refuse publication of the entire group"
    );
    drop(store);
    let reader = SqliteStore::open(&database, 0).unwrap();
    assert_eq!(reader.get_ref("main").unwrap(), root.commit_id);
    assert_eq!(
        reader
            .read_source(&root.commit_id, NATIVE_PATH.as_bytes(), 512)
            .unwrap(),
        initial.as_bytes()
    );
    for planned in [first, second] {
        let id = &planned.commit.commit_id;
        assert!(reader.get_commit(id).is_err());
        assert!(!reader.has_snapshot(&planned.new_snapshot_id));
        assert!(reader.source_records(id).unwrap().is_none());
    }
}

use super::{Rewrite, commit_rewrite};
use sace_engine::{ExportProvenance, MemoryStore, ObjectStore};
use sace_model::{Commit, Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

const SHA: &str = "9876543210abcdef0123456789abcdef01234567";

fn fixture_snapshot() -> Snapshot {
    let mut symbol = SymbolVersion {
        symbol_id: "caller".into(),
        alive: true,
        language: "ts".into(),
        kind: "function".into(),
        display_name: "caller".into(),
        namespace: "value".into(),
        container_id: "file".into(),
        parent_id: None,
        visibility: "public".into(),
        body: "call()".into(),
        doc: String::new(),
        contract: Contract::new("ts", "caller()"),
        refs: BTreeSet::from([DependencyEdge {
            to: "first".into(),
            kind: EdgeKind::Calls,
        }]),
        order_rank: 0,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: Some(1),
    };
    symbol.rehash();
    let mut container = Container::new("file", "ts", "file", "src/file.ts", false);
    container.members.push(symbol.symbol_id.clone());
    container.rehash();
    Snapshot::from_maps(
        BTreeMap::from([(symbol.symbol_id.clone(), symbol)]),
        BTreeMap::from([(container.container_id.clone(), container)]),
    )
}

fn fixture() -> (MemoryStore, Commit, Snapshot) {
    let mut previous = fixture_snapshot();
    let first = Commit::new(
        Vec::new(),
        previous.snapshot_id.clone(),
        "system",
        0,
        BTreeSet::new(),
    );
    let symbol = previous.symbols.get_mut("caller").unwrap();
    symbol.body_commit.clone_from(&first.commit_id);
    symbol.meta_commit.clone_from(&first.commit_id);
    symbol.last_commit.clone_from(&first.commit_id);
    let (store, root) = MemoryStore::init_with_root(previous.clone(), "main");
    let expected = store.get_commit(&root).unwrap();
    (store, expected, previous)
}

fn publish(
    store: &mut MemoryStore,
    expected: &Commit,
    previous: &Snapshot,
    write: SymbolVersion,
) -> Commit {
    commit_rewrite(
        store,
        &Rewrite {
            target_ref: "main",
            expected,
            previous,
            full_previous: true,
            writes: &BTreeMap::from([(write.symbol_id.clone(), write)]),
            containers: &BTreeMap::new(),
            removed_containers: &BTreeSet::new(),
            restored: &BTreeMap::new(),
            agent: "git-sync",
            message: None,
            git_sha: Some(SHA),
            git_prefix: None,
        },
    )
    .unwrap()
}

#[test]
fn refs_only_rewrites_preserve_old_and_new_edges() {
    let (mut store, expected, previous) = fixture();
    let mut write = previous.symbols["caller"].clone();
    write.refs = BTreeSet::from([DependencyEdge {
        to: "second".into(),
        kind: EdgeKind::Calls,
    }]);
    assert_eq!(write.version_hash, previous.symbols["caller"].version_hash);
    write.body_commit.clear();
    write.meta_commit.clear();
    write.last_commit.clear();
    let landed = publish(&mut store, &expected, &previous, write.clone());
    assert_ne!(landed.snapshot_id, expected.snapshot_id);
    let after = store.get_snapshot(&landed.snapshot_id).unwrap();
    assert_eq!(after.symbols["caller"].refs, write.refs);
    assert_eq!(after.symbols["caller"].sym_ver, landed.seq);
    assert_eq!(after.symbols["caller"].last_commit, landed.commit_id);
    assert_eq!(after.symbols["caller"].body_commit, expected.commit_id);
    assert_eq!(after.symbols["caller"].meta_commit, expected.commit_id);
    assert_eq!(store.get_snapshot(&expected.snapshot_id).unwrap(), previous);
    assert_eq!(
        store.get_git_ref_cursor("main").unwrap(),
        Some((SHA.to_owned(), landed.commit_id))
    );
}

#[test]
fn an_occupied_canonical_address_cannot_alias_a_new_graph() {
    let (mut store, expected, previous) = fixture();
    let mut occupied = previous.clone();
    let mut write = previous.symbols["caller"].clone();
    write.body.push_str(" + 1");
    write.rehash();
    occupied
        .symbols
        .insert(write.symbol_id.clone(), write.clone());
    occupied.compute_id();
    store.put_snapshot(occupied.clone()).unwrap();

    write.refs = BTreeSet::from([DependencyEdge {
        to: "replacement".into(),
        kind: EdgeKind::Calls,
    }]);
    let landed = publish(&mut store, &expected, &previous, write.clone());
    assert_ne!(landed.snapshot_id, occupied.snapshot_id);
    assert_eq!(store.get_snapshot(&occupied.snapshot_id).unwrap(), occupied);
    assert_eq!(
        store.get_snapshot(&landed.snapshot_id).unwrap().symbols["caller"].refs,
        write.refs
    );
}

#[test]
fn scoped_rewrite_recognizes_a_landed_export_with_unchanged_siblings() {
    let mut base = fixture_snapshot();
    let mut sibling = base.symbols["caller"].clone();
    sibling.symbol_id = "sibling".into();
    sibling.display_name = "sibling".into();
    sibling.rehash();
    base.symbols.insert(sibling.symbol_id.clone(), sibling);
    let container = base.containers.get_mut("file").unwrap();
    container.members.push("sibling".into());
    container.rehash();
    base.compute_id();

    let (mut store, root) = MemoryStore::init_with_root(base.clone(), "main");
    let mut exported = base.clone();
    for symbol in exported.symbols.values_mut() {
        symbol.body.push_str(" + exported");
        symbol.rehash();
    }
    exported.compute_id();
    store.put_snapshot(exported.clone()).unwrap();
    let export = Commit::new(
        vec![root.clone()],
        exported.snapshot_id,
        "export",
        1,
        exported.symbols.keys().cloned().collect(),
    );
    store.put_commit(export.clone()).unwrap();
    store
        .cas_ref("export", None, export.commit_id.clone())
        .unwrap();

    // The export's other symbol already landed through a separate change.
    let unchanged = exported.symbols["sibling"].clone();
    let mut current = base.clone();
    current
        .symbols
        .insert(unchanged.symbol_id.clone(), unchanged.clone());
    current.compute_id();
    store.put_snapshot(current.clone()).unwrap();
    let expected = Commit::new(
        vec![root.clone()],
        current.snapshot_id.clone(),
        "earlier-sync",
        1,
        BTreeSet::from([unchanged.symbol_id.clone()]),
    );
    store.put_commit(expected.clone()).unwrap();
    store
        .cas_ref("main", Some(&root), expected.commit_id.clone())
        .unwrap();

    let previous = Snapshot {
        snapshot_id: current.snapshot_id,
        symbols: BTreeMap::from([("caller".into(), base.symbols["caller"].clone())]),
        containers: base.containers,
    };
    let landed = commit_rewrite(
        &mut store,
        &Rewrite {
            target_ref: "main",
            expected: &expected,
            previous: &previous,
            full_previous: false,
            writes: &BTreeMap::from([("caller".into(), exported.symbols["caller"].clone())]),
            containers: &BTreeMap::new(),
            removed_containers: &BTreeSet::new(),
            restored: &BTreeMap::from([(
                "caller".into(),
                ExportProvenance {
                    body_commit: export.commit_id.clone(),
                    meta_commit: String::new(),
                    last_commit: export.commit_id.clone(),
                },
            )]),
            agent: "git-sync",
            message: None,
            git_sha: Some(SHA),
            git_prefix: None,
        },
    )
    .unwrap();
    assert_eq!(
        landed.parents,
        [expected.commit_id, export.commit_id.clone()]
    );
    let committed = store.get_snapshot(&landed.snapshot_id).unwrap();
    assert_eq!(committed.symbols["caller"].last_commit, export.commit_id);
    assert_eq!(committed.symbols["sibling"], unchanged);
}

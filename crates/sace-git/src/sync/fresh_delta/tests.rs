use super::compare_fresh;
use sace_engine::{MemoryStore, ObjectStore};
use sace_model::{Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

fn symbol(id: &str, container_id: &str) -> SymbolVersion {
    let mut symbol = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "mock".into(),
        kind: "function".into(),
        display_name: id.into(),
        namespace: "value".into(),
        container_id: container_id.into(),
        parent_id: None,
        visibility: "public".into(),
        body: id.into(),
        doc: String::new(),
        contract: Contract::new("mock", "1.0"),
        refs: BTreeSet::new(),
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
    symbol
}

fn graph(symbols: Vec<SymbolVersion>) -> Snapshot {
    let mut containers = BTreeMap::new();
    let mut by_id = BTreeMap::new();
    for symbol in symbols {
        let container = containers
            .entry(symbol.container_id.clone())
            .or_insert_with(|| {
                let path = if matches!(symbol.container_id.as_str(), "left" | "right") {
                    "same.txt"
                } else {
                    "other.txt"
                };
                Container::new(&symbol.container_id, "mock", "module", path, false)
            });
        container.members.push(symbol.symbol_id.clone());
        by_id.insert(symbol.symbol_id.clone(), symbol);
    }
    for container in containers.values_mut() {
        container.rehash();
    }
    Snapshot::from_maps(by_id, containers)
}

#[test]
fn compares_moves_metadata_only_and_duplicate_paths_without_retaining_unchanged_records() {
    let moved = symbol("moved", "left");
    let retired = symbol("retired", "left");
    let location = symbol("location", "right");
    let edge = symbol("edge", "right");
    let unchanged = symbol("unchanged", "right");
    let before = graph(vec![
        moved.clone(),
        retired.clone(),
        location.clone(),
        edge.clone(),
        unchanged.clone(),
    ]);
    let (store, root) = MemoryStore::init_with_root(before.clone(), "main");

    let location = SymbolVersion {
        source_line: Some(10),
        ..location
    };
    let mut edge = edge;
    edge.refs.insert(DependencyEdge {
        to: "moved".into(),
        kind: EdgeKind::Calls,
    });
    let fresh = graph(vec![
        moved.moved("other"),
        location.clone(),
        edge.clone(),
        unchanged,
        symbol("added", "other"),
    ]);
    let previous_id = store.get_commit(&root).unwrap().snapshot_id;
    let delta = compare_fresh(&store, &previous_id, &fresh).unwrap();

    assert_eq!(delta.previous.snapshot_id, previous_id);
    assert_eq!(
        delta.writes.keys().map(String::as_str).collect::<Vec<_>>(),
        ["added", "edge", "location", "moved", "retired"]
    );
    assert_eq!(delta.writes["retired"], retired.deleted());
    assert!(delta.writes["moved"].alive);
    assert_eq!(delta.writes["moved"].container_id, "other");
    assert_eq!(delta.writes["location"], location);
    assert_eq!(delta.writes["edge"], edge);
    assert_eq!(
        delta
            .previous
            .symbols
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["edge", "location", "moved", "retired"]
    );
    assert_eq!(delta.removed, BTreeSet::from(["left".to_string()]));
    assert_eq!(
        delta
            .containers
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["other"]
    );
}

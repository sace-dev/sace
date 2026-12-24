//! The two-file store the orchestration tests share: `caller.txt` calls into `target.txt`.

use crate::SgpServer;
use sace_engine::MemoryStore;
use sace_model::{Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn fixture(ambiguous: bool) -> (SgpServer, MemoryStore) {
    fixture_with_inventory(ambiguous, false)
}

pub(super) fn fixture_with_inventory(ambiguous: bool, synthetic: bool) -> (SgpServer, MemoryStore) {
    let fixture_symbol = |id: &str, ctr: &str, name: &str, namespace: &str, refs| {
        let mut symbol = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "text".into(),
            kind: "document".into(),
            display_name: name.into(),
            namespace: namespace.into(),
            container_id: ctr.into(),
            parent_id: None,
            visibility: "public".into(),
            body: format!("initial {name}\n"),
            doc: String::new(),
            contract: Contract::new("text", "text: document"),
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
    };
    let mut target = Container::new("ctr_target", "text", "file", "target.txt", false);
    target.members.push("sym_target".into());
    let mut other = Container::new("ctr_caller", "text", "file", "caller.txt", false);
    other.members.push("sym_caller".into());
    other.rehash();
    let mut symbols = BTreeMap::from([
        (
            "sym_target".into(),
            fixture_symbol("sym_target", "ctr_target", "down", "value", BTreeSet::new()),
        ),
        (
            "sym_caller".into(),
            fixture_symbol(
                "sym_caller",
                "ctr_caller",
                "up",
                "value",
                BTreeSet::from([DependencyEdge {
                    to: "sym_target".into(),
                    kind: EdgeKind::Calls,
                }]),
            ),
        ),
    ]);
    if ambiguous {
        target.members.push("sym_type".into());
        symbols.insert(
            "sym_type".into(),
            fixture_symbol("sym_type", "ctr_target", "down", "type", BTreeSet::new()),
        );
    }
    if synthetic {
        target.members.push("sym_trivia".into());
        let mut trivia = fixture_symbol(
            "sym_trivia",
            "ctr_target",
            "trivia",
            "value",
            BTreeSet::new(),
        );
        trivia.kind = "trivia".into();
        trivia.body = "\n".into();
        trivia.rehash();
        symbols.insert(trivia.symbol_id.clone(), trivia);
    }
    target.rehash();
    let snapshot = Snapshot::from_maps(
        symbols,
        BTreeMap::from([("ctr_target".into(), target), ("ctr_caller".into(), other)]),
    );
    let (store, _) = MemoryStore::init_with_root(snapshot, "main");
    (SgpServer::new(2, 10), store)
}

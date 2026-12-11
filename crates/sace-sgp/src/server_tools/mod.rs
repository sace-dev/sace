//! Cohesive SGP server tool handlers, schema definitions, and read/refactor helpers.

mod create_symbol;
pub(crate) mod git_handlers;
pub(crate) mod grep;
pub(crate) mod read_handlers;
pub(crate) mod refactor;
mod rename_reconcile;
mod schemas;
pub(crate) mod tx_handlers;
mod tx_search;

#[cfg(test)]
mod tx_search_filter_tests {
    use super::tx_search::{exact_search_with_tx, semantic_search_with_tx, tx_search_base_filter};
    use sace_engine::{MemoryStore, ObjectStore, SearchFilter, TxHandle, UnresolvedRatchet};
    use sace_model::{Container, Contract, Snapshot, SymbolVersion};
    use std::collections::{BTreeMap, BTreeSet};

    fn make_sym(id: &str, name: &str, ctr: &str) -> SymbolVersion {
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "rust".into(),
            kind: "function".into(),
            display_name: name.into(),
            namespace: "value".into(),
            container_id: ctr.into(),
            parent_id: None,
            visibility: "pub".into(),
            body: format!("pub fn {name}() {{}}"),
            doc: String::new(),
            contract: Contract::new("rust", format!("pub fn {name}()")),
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
        sv
    }

    #[test]
    fn tx_search_base_filter_stays_bounded_and_preserves_limit_on_delete_and_move() {
        let syms = vec![
            make_sym("s1", "widget_a", "ctr_del"),
            make_sym("s2", "widget_b", "ctr_del"),
            make_sym("s3", "widget_c", "ctr_move"),
            make_sym("s4", "widget_d", "ctr_move"),
            make_sym("s5", "widget_e", "ctr_keep"),
            make_sym("s6", "widget_f", "ctr_keep"),
        ];
        let mut c_del = Container::new("ctr_del", "rust", "module", "src/del.rs", false);
        c_del.members = vec!["s1".into(), "s2".into()];
        c_del.rehash();
        let mut c_move = Container::new("ctr_move", "rust", "module", "src/move.rs", false);
        c_move.members = vec!["s3".into(), "s4".into()];
        c_move.rehash();
        let mut c_keep = Container::new("ctr_keep", "rust", "module", "src/keep.rs", false);
        c_keep.members = vec!["s5".into(), "s6".into()];
        c_keep.rehash();

        let snap = Snapshot::from_maps(
            syms.into_iter().map(|s| (s.symbol_id.clone(), s)).collect(),
            BTreeMap::from([
                ("ctr_del".into(), c_del),
                ("ctr_move".into(), c_move.clone()),
                ("ctr_keep".into(), c_keep),
            ]),
        );
        let (store, root_commit) = MemoryStore::init_with_root(snap, "main");
        let base_snap = store.get_commit(&root_commit).unwrap().snapshot_id;

        let mut moved_ctr = c_move.clone();
        moved_ctr.path_meta = "other/moved.rs".into();
        moved_ctr.rehash();

        let tx = TxHandle {
            tx_id: 1,
            agent_id: "test".into(),
            target_ref: "main".into(),
            base_commit: root_commit,
            base_snapshot_id: base_snap.clone(),
            writes: BTreeMap::new(),
            order_touched: BTreeSet::new(),
            contract_overrides: BTreeMap::new(),
            container_writes: BTreeMap::from([("ctr_move".into(), moved_ctr)]),
            deleted_containers: BTreeSet::from(["ctr_del".into()]),
            container_bases: BTreeMap::from([("ctr_move".into(), Some(c_move))]),
            staged_source_writes: BTreeMap::new(),
            unresolved_ratchet: UnresolvedRatchet::default(),
        };
        let filter = SearchFilter {
            path_prefix: Some("src/".into()),
            kind: None,
            limit: 2,
        };
        let base_filter = tx_search_base_filter(&store, &tx, &filter).unwrap();
        assert_eq!(
            base_filter.limit, 6,
            "limit must equal filter.limit + writes + hidden base members"
        );
        assert!(base_filter.limit < usize::MAX);

        let exact = exact_search_with_tx(&store, &base_snap, Some(&tx), "widget", &filter).unwrap();
        let exact_ids: BTreeSet<&str> = exact.iter().map(|s| s.symbol_id.as_str()).collect();
        assert_eq!(exact_ids, BTreeSet::from(["s5", "s6"]));

        let sem =
            semantic_search_with_tx(&store, &base_snap, Some(&tx), "widget", &filter).unwrap();
        let sem_ids: BTreeSet<&str> = sem.iter().map(|h| h.symbol.symbol_id.as_str()).collect();
        assert_eq!(sem_ids, BTreeSet::from(["s5", "s6"]));
    }
}

mod grep_headers;

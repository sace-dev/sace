//! The in-place batched `impacted` of each built-in adapter must equal what its per-target
//! `impacted` says on a view of its own language. The router relies on it to answer for
//! thousands of changed symbols without copying a large snapshot.

use sace_adapter_config::ConfigAdapter;
use sace_adapter_md::MarkdownAdapter;
use sace_adapter_py::PyAdapter;
use sace_adapter_rs::RustAdapter;
use sace_adapter_text::TextAdapter;
use sace_adapter_ts::TsAdapter;
use sace_engine::LanguageAdapter;
use sace_model::{Contract, DependencyEdge, EdgeKind, Snapshot, SymbolId, SymbolVersion};
use std::collections::BTreeSet;

fn symbol(id: String, language: &str) -> SymbolVersion {
    SymbolVersion {
        symbol_id: id.clone(),
        alive: true,
        language: language.into(),
        kind: "function".into(),
        display_name: id,
        namespace: "value".into(),
        container_id: format!("ctr_{language}"),
        parent_id: None,
        visibility: "public".into(),
        body: String::new(),
        doc: String::new(),
        contract: Contract::new(language, ""),
        refs: BTreeSet::new(),
        order_rank: 1,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    }
}

/// `count` symbols of `language` with pseudo-random references and parents, some dead.
fn graph(language: &str, count: u64, seed: u64) -> Vec<SymbolVersion> {
    let mut state = seed | 1;
    let mut next = move |bound: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % bound
    };
    let id = |i: u64| format!("{language}_{i}");
    (0..count)
        .map(|i| {
            let mut sv = symbol(id(i), language);
            sv.alive = next(8) != 0;
            sv.parent_id = (next(3) == 0).then(|| id(next(count)));
            for _ in 0..next(4) {
                let kind = if next(5) == 0 {
                    EdgeKind::Unresolved
                } else {
                    EdgeKind::Calls
                };
                sv.refs.insert(DependencyEdge {
                    to: id(next(count)),
                    kind,
                });
            }
            sv
        })
        .collect()
}

#[test]
fn in_place_batches_match_per_target_impact_on_a_language_view() {
    let adapters: [(&str, Box<dyn LanguageAdapter>); 6] = [
        ("typescript", Box::new(TsAdapter::default())),
        ("python", Box::new(PyAdapter::new())),
        ("rust", Box::new(RustAdapter::default())),
        ("text", Box::new(TextAdapter::new())),
        ("config", Box::new(ConfigAdapter::new())),
        ("markdown", Box::new(MarkdownAdapter::new())),
    ];
    for seed in 1..=20u64 {
        let mut polyglot = Snapshot::default();
        for (language, _) in &adapters {
            for sv in graph(language, 30, seed) {
                polyglot.symbols.insert(sv.symbol_id.clone(), sv);
            }
        }
        for (language, adapter) in &adapters {
            let mut view = polyglot.clone();
            view.symbols.retain(|_, sv| sv.language == *language);
            let targets: BTreeSet<SymbolId> = view.symbols.keys().step_by(3).cloned().collect();
            let expected: BTreeSet<SymbolId> = targets
                .iter()
                .flat_map(|target| {
                    let mut found = adapter.impacted(&view, target);
                    found.remove(target);
                    // A dead or missing owner is not a dependent to check.
                    found.retain(|id| view.symbols.get(id).is_some_and(|sv| sv.alive));
                    found
                })
                .collect();
            assert_eq!(
                adapter.impacted_in_language(&polyglot, language, &targets),
                Some(expected),
                "{language} seed {seed}"
            );
        }
    }
}

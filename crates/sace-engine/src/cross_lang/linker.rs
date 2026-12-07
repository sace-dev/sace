//! Cross-language edge extraction for many symbols of one snapshot.

use super::assets::{Imports, Stylesheets, script};
use super::{ContractIndex, ContractRole, angular, contract_bindings};
use crate::bridges::BoundaryIndex;
use sace_model::{DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// [`super::extract_contract_edges`] plus [`angular::template_edges`] for many symbols of one
/// snapshot. Every index is built at most once, so linking a large Git sync scans the snapshot a
/// constant number of times instead of once per re-imported symbol.
pub(crate) struct ContractLinker<'a> {
    snapshot: &'a Snapshot,
    contracts: Option<ContractIndex>,
    boundaries: BoundaryIndex<'a>,
    sheets: Option<Stylesheets<'a>>,
    imports: BTreeMap<&'a str, Imports>,
    components: Option<angular::ComponentIndex>,
}

impl<'a> ContractLinker<'a> {
    pub(crate) fn new(snapshot: &'a Snapshot) -> Self {
        Self {
            snapshot,
            contracts: None,
            boundaries: BoundaryIndex::new(snapshot),
            sheets: None,
            imports: BTreeMap::new(),
            components: None,
        }
    }

    /// The `CrossLangContract` edges `symbol` should carry in the snapshot.
    pub(crate) fn edges(&mut self, symbol: &SymbolVersion) -> BTreeSet<DependencyEdge> {
        // @sace-calls directive_edges
        // @sace-calls asset_edges
        // @sace-calls component_edges
        // @sace-calls components
        let mut out = BTreeSet::new();
        if symbol.alive {
            self.directive_edges(symbol, &mut out);
            out.extend(self.boundaries.edges(symbol));
            self.asset_edges(symbol, &mut out);
            self.component_edges(symbol, &mut out);
        }
        if angular::has_template_refs(&symbol.refs) {
            out.extend(self.components().edges(&symbol.refs));
        }
        out
    }

    fn directive_edges(&mut self, symbol: &SymbolVersion, out: &mut BTreeSet<DependencyEdge>) {
        for binding in contract_bindings(symbol) {
            if binding.role != ContractRole::Consumer {
                continue;
            }
            let snapshot = self.snapshot;
            let index = self
                .contracts
                .get_or_insert_with(|| ContractIndex::build(snapshot));
            out.extend(
                index
                    .by_name
                    .get(&binding.name)
                    .into_iter()
                    .flat_map(|members| &members.producers)
                    .filter(|producer| **producer != symbol.symbol_id)
                    .map(|to| DependencyEdge {
                        to: to.clone(),
                        kind: EdgeKind::CrossLangContract,
                    }),
            );
        }
    }

    fn asset_edges(&mut self, symbol: &SymbolVersion, out: &mut BTreeSet<DependencyEdge>) {
        if !script(symbol) {
            return;
        }
        let snapshot = self.snapshot;
        let Some((id, container)) = snapshot.containers.get_key_value(&symbol.container_id) else {
            return;
        };
        let sheets = self
            .sheets
            .get_or_insert_with(|| Stylesheets::build(snapshot));
        if sheets.is_empty() {
            return;
        }
        let path = &container.path_meta;
        // A symbol with no `import` of its own reads the same bindings as its siblings.
        let shared = !symbol.body.contains("import")
            && snapshot
                .symbols
                .get(&symbol.symbol_id)
                .is_some_and(|stored| stored.body == symbol.body);
        let edges = if shared {
            self.imports
                .entry(id.as_str())
                .or_insert_with(|| Imports::scan(path, snapshot.live_symbols_in_container(id)))
                .edges(path, &symbol.body, sheets)
        } else {
            let members = snapshot
                .live_symbols_in_container(id)
                .into_iter()
                .filter(|member| member.symbol_id != symbol.symbol_id)
                .chain(std::iter::once(symbol));
            Imports::scan(path, members).edges(path, &symbol.body, sheets)
        };
        out.extend(edges);
    }

    fn component_edges(&mut self, symbol: &SymbolVersion, out: &mut BTreeSet<DependencyEdge>) {
        let Some(meta) = angular::component_of(self.snapshot, symbol) else {
            return;
        };
        let snapshot = self.snapshot;
        let sheets = self
            .sheets
            .get_or_insert_with(|| Stylesheets::build(snapshot));
        let components = self
            .components
            .get_or_insert_with(|| angular::ComponentIndex::build(snapshot));
        out.extend(angular::component_targets(symbol, meta, components, sheets));
    }

    fn components(&mut self) -> &angular::ComponentIndex {
        let snapshot = self.snapshot;
        self.components
            .get_or_insert_with(|| angular::ComponentIndex::build(snapshot))
    }
}

/// One shared linker, and one batched impact query, must answer exactly as the per-symbol
/// functions do. The cross-language test fixtures run through this.
#[cfg(test)]
pub(super) fn assert_matches_per_symbol(snapshot: &Snapshot) {
    let mut linker = ContractLinker::new(snapshot);
    for symbol in snapshot.symbols.values() {
        let mut expected = super::extract_contract_edges(snapshot, symbol);
        expected.extend(angular::template_edges(snapshot, &symbol.refs));
        assert_eq!(linker.edges(symbol), expected, "{}", symbol.symbol_id);
    }
    let targets: BTreeSet<_> = snapshot.symbols.keys().cloned().collect();
    let union: BTreeSet<_> = targets
        .iter()
        .flat_map(|target| super::contract_impacted(snapshot, target))
        .collect();
    assert_eq!(super::contract_impacted_many(snapshot, &targets), union);
}

/// [`assert_matches_per_symbol`] on `snapshot` before and after linking; returns it unlinked.
#[cfg(test)]
pub(super) fn checked_unlinked_and_linked(snapshot: Snapshot) -> Snapshot {
    assert_matches_per_symbol(&snapshot);
    let mut linked = snapshot.clone();
    super::link_all_contract_edges(&mut linked);
    assert_matches_per_symbol(&linked);
    snapshot
}

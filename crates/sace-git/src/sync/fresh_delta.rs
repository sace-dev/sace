//! Compare a freshly linked graph to a stored revision without loading the old symbol bodies at once.

use sace_engine::slice::{container_meta_eq, same_record};
use sace_engine::{ObjectStore, StoreError};
use sace_model::{Container, ContainerId, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

pub(super) struct FreshDelta {
    pub previous: Snapshot,
    pub writes: BTreeMap<SymbolId, SymbolVersion>,
    pub containers: BTreeMap<ContainerId, Container>,
    pub removed: BTreeSet<ContainerId>,
}

pub(super) fn compare_fresh(
    store: &dyn ObjectStore,
    previous_id: &str,
    fresh: &Snapshot,
) -> Result<FreshDelta, StoreError> {
    let mut result = FreshDelta {
        previous: Snapshot {
            snapshot_id: previous_id.to_owned(),
            ..Snapshot::default()
        },
        writes: BTreeMap::new(),
        containers: BTreeMap::new(),
        removed: BTreeSet::new(),
    };
    let mut seen_symbols = BTreeSet::new();
    store.visit_live_snapshot_symbols(previous_id, &mut |symbol| match fresh
        .symbols
        .get_key_value(&symbol.symbol_id)
        .filter(|(_, candidate)| candidate.alive)
    {
        Some((id, candidate)) => {
            seen_symbols.insert(id);
            if !same_record(&symbol, candidate) || symbol.source_line != candidate.source_line {
                result.writes.insert(id.clone(), candidate.clone());
                result.previous.symbols.insert(id.clone(), symbol);
            }
        }
        None => {
            let id = symbol.symbol_id.clone();
            result.writes.insert(id.clone(), symbol.deleted());
            result.previous.symbols.insert(id, symbol);
        }
    })?;
    // A path can own multiple containers, so compare by ID.
    let mut seen_containers = BTreeSet::new();
    for before in store.list_containers_in_snapshot(previous_id, "")? {
        match fresh.containers.get_key_value(&before.container_id) {
            Some((id, after)) => {
                seen_containers.insert(id);
                if !container_meta_eq(&before, after)
                    || before.members != after.members
                    || before.ordering_sensitive != after.ordering_sensitive
                {
                    result.containers.insert(id.clone(), after.clone());
                    result.previous.containers.insert(id.clone(), before);
                }
            }
            None => {
                let id = before.container_id.clone();
                result.removed.insert(id.clone());
                result.previous.containers.insert(id, before);
            }
        }
    }
    result.writes.extend(
        fresh
            .live_symbols()
            .filter(|(id, _)| !seen_symbols.contains(id))
            .map(|(id, symbol)| (id.clone(), symbol.clone())),
    );
    result.containers.extend(
        fresh
            .containers
            .iter()
            .filter(|(id, _)| !seen_containers.contains(id))
            .map(|(id, container)| (id.clone(), container.clone())),
    );
    Ok(result)
}

#[cfg(test)]
mod tests;

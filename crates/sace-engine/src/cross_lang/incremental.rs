//! Sparse input to the same boundary linker used by full imports.

use super::{DIRECTIVE, SCHEMA_MARKER, angular, assets, contract_with_schema, http};
use crate::adapter::{IncrementalSemanticsPublication, IndexedImport, IndexedImportSemantics};
use crate::bridges::{self, Rule};
use crate::{ObjectStore, StoreError};
use sace_model::{
    Container, ContainerId, DependencyEdge, EdgeKind, Snapshot, SymbolId, SymbolVersion,
};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

const CACHE_ADAPTER: &str = "sace-cross-language-boundaries/v3";

/// The retained bridge inputs of a container. Stylesheet imports and Angular decorators
/// also retain the siblings they can use.
#[derive(Serialize, Deserialize)]
struct Capsule {
    container: Container,
    symbols: Vec<SymbolVersion>,
}

impl Capsule {
    fn from_snapshot(snapshot: &Snapshot, container: &Container) -> Self {
        Self {
            container: container.clone(),
            symbols: snapshot
                .live_symbols_in_container(&container.container_id)
                .into_iter()
                .cloned()
                .collect(),
        }
    }

    fn insert(self, snapshot: &mut Snapshot) {
        snapshot
            .containers
            .insert(self.container.container_id.clone(), self.container);
        for symbol in self.symbols {
            snapshot.symbols.insert(symbol.symbol_id.clone(), symbol);
        }
    }
}

/// Recompute the cross-language edges after the native adapters have linked this update.
/// Previously unresolved uses are retained in the index, so a new provider can update their
/// owners. On a cold index, the baseline is streamed without retaining unrelated
/// bodies. A warm index reads only the retained file capsules.
///
/// Returns `None` when the workspace uses custom bridge rules. A rules change can invalidate the
/// relevance predicate itself and requires rebuilding that workspace's graph.
///
/// # Errors
/// Returns a graph read error or an incomplete adapter-supplied file.
pub fn relink_indexed(
    input: &IndexedImport<'_>,
    partial: &mut Snapshot,
) -> Result<Option<Vec<IndexedImportSemantics>>, String> {
    if partial
        .containers
        .values()
        .any(|container| container.path_meta == bridges::RULES_PATH)
        || input
            .store
            .find_container_by_path_in_snapshot(input.base_snapshot, bridges::RULES_PATH)
            .map_err(|error| error.to_string())?
            .is_some()
        || input.changed_paths.contains(bridges::RULES_PATH)
        || input.removed_paths.contains(bridges::RULES_PATH)
    {
        return Ok(None);
    }
    let rules = bridges::builtin_rules();
    let adapter = if input.excluded_bridge_languages.is_empty() {
        CACHE_ADAPTER.to_owned()
    } else {
        format!(
            "{CACHE_ADAPTER}/{}",
            sace_model::content_hash(input.excluded_bridge_languages)
        )
    };
    if let Some(trace) = input.trace {
        trace("bridge cache read start");
    }
    let cached = match input
        .store
        .load_incremental_semantics(input.before_source, &adapter)
    {
        Ok(cached) => cached,
        Err(error) => {
            if let Some(trace) = input.trace {
                trace(&format!("bridge cache read failed: {error}"));
            }
            None
        }
    };
    if let Some(trace) = input.trace {
        let bytes = cached
            .as_ref()
            .map_or(0, |entries| entries.values().map(Vec::len).sum());
        trace(&format!(
            "bridge cache read done found={} bytes={bytes}",
            cached.is_some(),
        ));
        if cached.is_some() {
            trace("bridge cache decode start");
        }
    }
    let decoded = cached.and_then(|entries| match read_capsules(entries) {
        Ok(decoded) => Some(decoded),
        Err(error) => {
            if let Some(trace) = input.trace {
                trace(&format!("bridge cache decode failed: {error}"));
            }
            None
        }
    });
    let warm = decoded.is_some();
    let mut view = if let Some(decoded) = decoded {
        decoded
    } else {
        if let Some(trace) = input.trace {
            trace("bridge cold bootstrap start");
        }
        capture_baseline(
            input.store,
            input.base_snapshot,
            &rules,
            input.excluded_bridge_languages,
        )
        .map_err(|error| error.to_string())?
    };
    if let Some(trace) = input.trace {
        trace(&format!(
            "bridge inputs ready warm={warm} containers={} symbols={}",
            view.containers.len(),
            view.symbols.len()
        ));
    }
    let mut semantics = Vec::new();
    if !warm {
        if let Some(trace) = input.trace {
            trace("bridge baseline encode start");
        }
        let entries = view
            .containers
            .values()
            .map(|container| {
                encode_capsule(&view, container)
                    .map(|bytes| (container.container_id.clone(), Some(bytes)))
            })
            .collect::<Result<_, String>>()?;
        if let Some(trace) = input.trace {
            trace(&format!(
                "bridge baseline encode done bytes={}",
                encoded_bytes(&entries)
            ));
        }
        semantics.push(IndexedImportSemantics {
            source: Some(input.before_source.to_owned()),
            adapter: adapter.clone(),
            parent_source: None,
            publication: IncrementalSemanticsPublication::RequireIdentical,
            entries,
        });
    }
    let load = |ids: &BTreeSet<ContainerId>| {
        input
            .store
            .get_container_slice(input.base_snapshot, ids)
            .map_err(|error| error.to_string())
    };
    if let Some(trace) = input.trace {
        trace("bridge relink start");
    }
    let original_symbols = partial.symbols.len();
    complete_partial(partial, input.replaced_container_ids, load)?;
    let (dirty, updates) = update_view(
        &mut view,
        partial,
        input.replaced_container_ids,
        &rules,
        load,
    )?;
    if let Some(trace) = input.trace {
        trace(&format!(
            "bridge relink done dirty_containers={} updated_symbols={updates} hydrated_symbols={}",
            dirty.len(),
            partial.symbols.len().saturating_sub(original_symbols),
        ));
        trace("bridge delta encode start");
    }
    let entries: BTreeMap<String, Option<Vec<u8>>> = dirty
        .iter()
        .map(|id| {
            let bytes = view
                .containers
                .get(id)
                .map(|container| encode_capsule(&view, container))
                .transpose()?;
            Ok((id.clone(), bytes))
        })
        .collect::<Result<_, String>>()?;
    if let Some(trace) = input.trace {
        trace(&format!(
            "bridge delta encode done entries={} bytes={}",
            entries.len(),
            encoded_bytes(&entries),
        ));
    }
    semantics.push(IndexedImportSemantics {
        source: None,
        adapter,
        parent_source: Some(input.before_source.to_owned()),
        publication: IncrementalSemanticsPublication::KeepExisting,
        entries,
    });
    Ok(Some(semantics))
}

fn encoded_bytes(entries: &BTreeMap<String, Option<Vec<u8>>>) -> usize {
    entries.values().flatten().map(Vec::len).sum()
}

fn complete_partial(
    partial: &mut Snapshot,
    replaced: &BTreeSet<ContainerId>,
    load: impl FnOnce(&BTreeSet<ContainerId>) -> Result<Snapshot, String>,
) -> Result<(), String> {
    let mut missing: BTreeSet<_> = partial
        .symbols
        .values()
        .filter(|symbol| symbol.alive && !partial.containers.contains_key(&symbol.container_id))
        .map(|symbol| symbol.container_id.clone())
        .collect();
    missing.extend(
        partial
            .containers
            .values()
            .filter(|container| {
                container
                    .members
                    .iter()
                    .any(|id| !partial.symbols.contains_key(id))
            })
            .map(|container| container.container_id.clone()),
    );
    if missing.is_empty() {
        return Ok(());
    }
    if let Some(id) = missing.iter().find(|id| replaced.contains(*id)) {
        return Err(format!("indexed import omitted replacement container {id}"));
    }
    let previous = load(&missing)?;
    for container in previous.containers.into_values() {
        partial
            .containers
            .entry(container.container_id.clone())
            .or_insert(container);
    }
    for (id, symbol) in previous.symbols {
        if partial
            .containers
            .get(&symbol.container_id)
            .is_some_and(|container| container.members.contains(&id))
        {
            partial.symbols.entry(id).or_insert(symbol);
        }
    }
    if let Some(id) = missing
        .iter()
        .find(|id| !partial.containers.contains_key(*id))
    {
        return Err(format!("indexed import has no container for {id}"));
    }
    Ok(())
}

fn read_capsules(entries: BTreeMap<String, Vec<u8>>) -> Result<Snapshot, String> {
    let mut snapshot = Snapshot::default();
    for (id, bytes) in entries {
        let capsule: Capsule = serde_json::from_slice(&bytes)
            .map_err(|error| format!("decode cross-language cache for {id}: {error}"))?;
        if capsule.container.container_id != id
            || capsule
                .symbols
                .iter()
                .any(|symbol| symbol.container_id != id || !symbol.alive)
        {
            return Err(format!(
                "cross-language cache has an invalid container {id}"
            ));
        }
        capsule.insert(&mut snapshot);
    }
    Ok(snapshot)
}

fn encode_capsule(snapshot: &Snapshot, container: &Container) -> Result<Vec<u8>, String> {
    let mut capsule = Capsule::from_snapshot(snapshot, container);
    capsule
        .container
        .members
        .retain(|id| snapshot.symbols.contains_key(id));
    capsule.container.dep_order.clear();
    capsule.container.external_imports.clear();
    capsule.container.order_ver = 0;
    capsule.container.container_hash.clear();
    for symbol in &mut capsule.symbols {
        symbol.source_line = None;
        symbol.body_hash.clear();
        symbol.version_hash.clear();
        symbol.body_commit.clear();
        symbol.meta_commit.clear();
        symbol.last_commit.clear();
        symbol.sym_ver = 0;
        symbol.refs.retain(|edge| {
            edge.kind == EdgeKind::CrossLangContract || angular::is_template_ref(edge)
        });
    }
    serde_json::to_vec(&capsule).map_err(|error| {
        format!(
            "encode cross-language cache for {}: {error}",
            container.container_id
        )
    })
}

fn capture_baseline(
    store: &dyn ObjectStore,
    snapshot_id: &str,
    rules: &[Rule],
    excluded: &BTreeSet<String>,
) -> Result<Snapshot, StoreError> {
    let containers: BTreeMap<_, _> = store
        .list_containers_in_snapshot(snapshot_id, "")?
        .into_iter()
        .filter(|container| !excluded.contains(&container.language))
        .map(|container| (container.container_id.clone(), container))
        .collect();
    let mut with_siblings = BTreeSet::new();
    let mut stylesheets = StylesheetInputs::default();
    let mut view = Snapshot::default();
    store.visit_live_snapshot_symbols(snapshot_id, &mut |symbol| {
        if excluded.contains(&symbol.language) || with_siblings.contains(&symbol.container_id) {
            return;
        }
        if let Some(container) = containers.get(&symbol.container_id) {
            let relevance = relevance(container, &symbol, rules);
            if relevance == Relevance::Siblings {
                with_siblings.insert(symbol.container_id);
            } else {
                retain_member(
                    &mut view,
                    &mut stylesheets,
                    container,
                    Cow::Owned(symbol),
                    relevance,
                );
            }
        }
    })?;
    drop(containers);
    let full = store.get_container_slice(snapshot_id, &with_siblings)?;
    view.containers.extend(full.containers);
    view.symbols.extend(
        full.symbols
            .into_iter()
            .filter(|(_, symbol)| !excluded.contains(&symbol.language)),
    );
    Ok(view)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Relevance {
    None,
    Symbol,
    Siblings,
}

fn relevance(container: &Container, symbol: &SymbolVersion, rules: &[Rule]) -> Relevance {
    if angular::indexed_decorator(symbol).is_some()
        || (assets::script(symbol)
            && symbol.body.contains("@Component")
            && angular::component_meta(&symbol.body, &container.path_meta).is_some())
        || (matches!(container.language.as_str(), "typescript" | "javascript")
            && assets::requests_stylesheet(&container.path_meta, symbol))
    {
        return Relevance::Siblings;
    }
    if symbol.body.contains(DIRECTIVE)
        || symbol.doc.contains(DIRECTIVE)
        || symbol.contract.surface.contains(SCHEMA_MARKER)
        || symbol
            .refs
            .iter()
            .any(|edge| edge.kind == EdgeKind::CrossLangContract)
        || angular::has_template_refs(&symbol.refs)
        || !http::provider_endpoints(symbol).is_empty()
        || !http::consumer_endpoints(symbol).is_empty()
        || !bridges::facts(symbol, rules).is_empty()
    {
        return Relevance::Symbol;
    }
    Relevance::None
}

#[derive(Default)]
struct StylesheetInputs {
    anchors: BTreeMap<ContainerId, StylesheetAnchor>,
}

struct StylesheetAnchor {
    rank: u64,
    id: SymbolId,
    also_needed: bool,
}

impl StylesheetInputs {
    fn retain(
        &mut self,
        view: &mut Snapshot,
        container: &Container,
        symbol: Cow<'_, SymbolVersion>,
        has_contract: bool,
    ) {
        let has_class = assets::stylesheet_classes(&symbol).next().is_some();
        let order = assets::anchor_order(&symbol);
        let is_anchor = self
            .anchors
            .get(&container.container_id)
            .is_none_or(|anchor| order < (anchor.rank, anchor.id.as_str()));
        if !is_anchor && !has_class && !has_contract {
            return;
        }
        if is_anchor {
            let prior = self.anchors.insert(
                container.container_id.clone(),
                StylesheetAnchor {
                    rank: order.0,
                    id: order.1.to_owned(),
                    also_needed: has_class || has_contract,
                },
            );
            if let Some(prior) = prior.filter(|anchor| !anchor.also_needed) {
                view.symbols.remove(&prior.id);
            }
        }
        let mut symbol = symbol.into_owned();
        if !has_contract {
            // Stylesheet lookup reads class contracts, order rank and identity.
            symbol.body = String::new();
            symbol.doc = String::new();
        }
        insert_member(view, container, symbol);
    }
}

fn retain_member(
    view: &mut Snapshot,
    stylesheets: &mut StylesheetInputs,
    container: &Container,
    symbol: Cow<'_, SymbolVersion>,
    relevance: Relevance,
) {
    if container.language == "css" {
        stylesheets.retain(view, container, symbol, relevance == Relevance::Symbol);
    } else if relevance == Relevance::Symbol {
        insert_member(view, container, symbol.into_owned());
    }
}

fn insert_member(view: &mut Snapshot, container: &Container, symbol: SymbolVersion) {
    if !view.containers.contains_key(&symbol.container_id) {
        view.containers
            .insert(symbol.container_id.clone(), container.clone());
    }
    view.symbols.insert(symbol.symbol_id.clone(), symbol);
}

fn update_view(
    view: &mut Snapshot,
    partial: &mut Snapshot,
    replaced: &BTreeSet<ContainerId>,
    rules: &[Rule],
    load: impl FnOnce(&BTreeSet<ContainerId>) -> Result<Snapshot, String>,
) -> Result<(BTreeSet<ContainerId>, usize), String> {
    let mut dirty: BTreeSet<_> = replaced
        .iter()
        .cloned()
        .chain(partial.containers.keys().cloned())
        .collect();
    for id in &dirty {
        if let Some(old) = view.containers.remove(id) {
            for member in old.members {
                view.symbols.remove(&member);
            }
        }
    }
    let retained_links: BTreeMap<_, _> = view
        .symbols
        .values()
        .map(|symbol| (symbol.symbol_id.clone(), link_state(symbol)))
        .collect();
    let mut stylesheets = StylesheetInputs::default();
    for container in partial.containers.values() {
        let members = partial.live_symbols_in_container(&container.container_id);
        if members.len() != container.members.len() {
            return Err(format!(
                "indexed import supplied an incomplete container {}",
                container.path_meta
            ));
        }
        let mut include_siblings = false;
        for member in &members {
            let relevance = relevance(container, member, rules);
            if relevance == Relevance::Siblings {
                include_siblings = true;
                break;
            }
            retain_member(
                view,
                &mut stylesheets,
                container,
                Cow::Borrowed(member),
                relevance,
            );
        }
        if include_siblings {
            Capsule {
                container: container.clone(),
                symbols: members.into_iter().cloned().collect(),
            }
            .insert(view);
        }
    }
    // Match fresh import semantics. The per-symbol linker can use a narrower provider probe;
    // the full linker sees every fact selected by this index.
    super::link_all_contract_edges(view);

    let changed: BTreeSet<_> = view
        .symbols
        .values()
        .filter(|symbol| {
            retained_links
                .get(&symbol.symbol_id)
                .is_some_and(|old| *old != link_state(symbol))
        })
        .map(|symbol| symbol.container_id.clone())
        .collect();
    if !changed.is_empty() {
        let affected = load(&changed)?;
        partial.containers.extend(affected.containers);
        partial.symbols.extend(affected.symbols);
    }
    dirty.extend(changed);
    let mut updates = 0;
    for symbol in partial.symbols.values_mut() {
        if let Some(linked) = view.symbols.get(&symbol.symbol_id) {
            // The native parser owns its edges. The overlay is used only for cross-language
            // links and schema-bearing contract changes.
            let changed = super::set_contract_edges(symbol, bridge_edges(linked));
            if changed || symbol.contract != linked.contract {
                symbol.contract.clone_from(&linked.contract);
                symbol.rehash();
                updates += 1;
            }
        } else {
            let changed = super::set_contract_edges(symbol, BTreeSet::new());
            let contract = contract_with_schema(symbol, &symbol.contract);
            if changed || symbol.contract != contract {
                symbol.contract = contract;
                symbol.rehash();
                updates += 1;
            }
        }
    }
    Ok((dirty, updates))
}

fn link_state(symbol: &SymbolVersion) -> (String, BTreeSet<DependencyEdge>) {
    (symbol.contract.contract_hash.clone(), bridge_edges(symbol))
}

fn bridge_edges(symbol: &SymbolVersion) -> BTreeSet<DependencyEdge> {
    symbol
        .refs
        .iter()
        .filter(|edge| edge.kind == EdgeKind::CrossLangContract)
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests;

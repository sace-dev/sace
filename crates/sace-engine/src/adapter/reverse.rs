//! The reverse-edge scan most adapters answer `impacted` with, for many targets in one pass.

use sace_model::{EdgeKind, Snapshot, SymbolId, SymbolVersion};
use std::collections::BTreeSet;

/// Live `language` symbols with a resolved intra-language edge to (and, with `children`, whose
/// structural parent is) any of `targets` other than themselves.
///
/// `snapshot` may hold other languages: their symbols are never returned and
/// `CrossLangContract` edges are ignored (the router reports those), so a router can answer on
/// its polyglot snapshot without copying a language view.
#[must_use]
pub fn reverse_dependents(
    snapshot: &Snapshot,
    language: &str,
    targets: &BTreeSet<SymbolId>,
    children: bool,
) -> BTreeSet<SymbolId> {
    let depends = |symbol: &SymbolVersion| {
        let hit = |to: &SymbolId| *to != symbol.symbol_id && targets.contains(to);
        (children && symbol.parent_id.as_ref().is_some_and(hit))
            || symbol.refs.iter().any(|edge| {
                edge.kind.is_resolved() && edge.kind != EdgeKind::CrossLangContract && hit(&edge.to)
            })
    };
    snapshot
        .live_symbols()
        .filter(|(_, symbol)| symbol.language == language && depends(symbol))
        .map(|(id, _)| id.clone())
        .collect()
}

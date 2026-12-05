use crate::SgpServer;
use crate::read_symbols::slim_symbol_value;
use sace_engine::{ObjectStore, TxHandle};
use sace_model::{SymbolId, SymbolVersion};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Deserialize)]
struct NeighborhoodParams {
    symbol_ids: Vec<SymbolId>,
    dep_depth: Option<u64>,
    caller_depth: Option<u64>,
    include_bodies: Option<IncludeBodies>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum IncludeBodies {
    TargetOnly,
    All,
}

/// A pinned committed view with optional writes and tombstones from the caller's transaction.
struct NeighborhoodView<'a> {
    store: &'a dyn ObjectStore,
    snapshot_id: &'a str,
    tx: Option<&'a TxHandle>,
}

impl NeighborhoodView<'_> {
    fn symbols(
        &self,
        ids: &BTreeSet<SymbolId>,
    ) -> Result<BTreeMap<SymbolId, SymbolVersion>, String> {
        if ids.is_empty() {
            return Ok(BTreeMap::new());
        }
        let mut symbols = self
            .store
            .get_symbols_in_snapshot(self.snapshot_id, ids)
            .map_err(|err| err.to_string())?;
        if let Some(tx) = self.tx {
            for id in ids {
                if let Some(symbol) = tx.writes.get(id) {
                    symbols.insert(id.clone(), symbol.clone());
                }
            }
            symbols.retain(|_, symbol| !tx.deleted_containers.contains(&symbol.container_id));
        }
        symbols.retain(|_, symbol| symbol.alive);
        Ok(symbols)
    }

    fn callers(&self, callee: &str) -> Result<BTreeSet<SymbolId>, String> {
        let mut ids = self
            .store
            .reverse_callers_in_snapshot(self.snapshot_id, callee)
            .map_err(|err| err.to_string())?;
        if let Some(tx) = self.tx {
            for (id, symbol) in &tx.writes {
                if symbol.alive && SgpServer::references(symbol, callee) {
                    ids.insert(id.clone());
                } else {
                    ids.remove(id);
                }
            }
        }
        Ok(ids)
    }

    fn walk(
        &self,
        targets: &BTreeSet<SymbolId>,
        depth: u64,
        incoming: bool,
        symbols: &mut BTreeMap<SymbolId, SymbolVersion>,
    ) -> Result<(BTreeMap<SymbolId, u64>, bool), String> {
        const MAX_NEIGHBORS: usize = 128;
        let mut hops = BTreeMap::new();
        let mut frontier = targets.clone();
        let mut truncated = false;
        for hop in 1..=depth {
            let mut next = BTreeSet::new();
            for id in &frontier {
                if incoming {
                    next.extend(self.callers(id)?);
                } else if let Some(symbol) = symbols.get(id) {
                    next.extend(symbol.resolved_deps());
                }
            }
            next.retain(|id| !targets.contains(id) && !hops.contains_key(id));
            let remaining = MAX_NEIGHBORS - hops.len();
            truncated |= next.len() > remaining;
            let selected: BTreeSet<_> = next.into_iter().take(remaining).collect();
            let missing = selected
                .iter()
                .filter(|id| !symbols.contains_key(*id))
                .cloned()
                .collect();
            symbols.extend(self.symbols(&missing)?);
            frontier = selected
                .into_iter()
                .filter(|id| symbols.contains_key(id))
                .collect();
            hops.extend(frontier.iter().map(|id| (id.clone(), hop)));
            if frontier.is_empty() || truncated {
                break;
            }
        }
        Ok((hops, truncated))
    }
}

pub(crate) fn read_neighborhood_tool_schema() -> Value {
    json!({
        "name": "read_neighborhood",
        "description": "Read target bodies and deduplicated neighbor contracts with nearest dependency and caller hops.",
        "inputSchema": {
            "type": "object",
            "required": ["symbol_ids"],
            "properties": {
                "symbol_ids": {
                    "type": "array", "items": { "type": "string" },
                    "minItems": 1, "maxItems": 64
                },
                "dep_depth": { "type": "integer", "minimum": 0, "maximum": 5, "default": 1 },
                "caller_depth": { "type": "integer", "minimum": 0, "maximum": 5, "default": 0 },
                "include_bodies": { "type": "string", "enum": ["target_only", "all"], "default": "target_only" },
                "ref": { "type": "string", "description": crate::REF_PARAM_DESC },
                "tx_id": {
                    "type": "integer", "description": "Your open tx (base + staged); exclusive with ref"
                }
            }
        }
    })
}

pub(crate) fn read_neighborhood(
    store: &dyn ObjectStore,
    snapshot_id: &str,
    tx: Option<&TxHandle>,
    params: &Value,
    reads: &mut BTreeSet<SymbolId>,
) -> Result<Value, String> {
    let params: NeighborhoodParams = serde_json::from_value(params.clone())
        .map_err(|err| format!("read_neighborhood: {err}"))?;
    if !(1..=64).contains(&params.symbol_ids.len()) {
        return Err("read_neighborhood: symbol_ids must contain 1 to 64 entries".into());
    }
    let dep_depth = params.dep_depth.unwrap_or(1);
    let caller_depth = params.caller_depth.unwrap_or(0);
    if dep_depth > 5 || caller_depth > 5 {
        return Err("read_neighborhood: depths must be integers in 0..=5".into());
    }

    let view = NeighborhoodView {
        store,
        snapshot_id,
        tx,
    };
    let requested: BTreeSet<_> = params.symbol_ids.into_iter().collect();
    let mut symbols = view.symbols(&requested)?;
    let target_ids = symbols.keys().cloned().collect();
    let targets: Vec<_> = requested
        .iter()
        .map(|id| {
            symbols.get(id).map_or_else(
                || json!({ "symbol_id": id, "error": format!("symbol not found: {id}") }),
                |symbol| slim_symbol_value(symbol, false),
            )
        })
        .collect();
    let (dependencies, deps_truncated) = view.walk(&target_ids, dep_depth, false, &mut symbols)?;
    let (callers, callers_truncated) = view.walk(&target_ids, caller_depth, true, &mut symbols)?;
    let include_bodies = matches!(params.include_bodies, Some(IncludeBodies::All));
    let neighbors: Vec<_> = symbols
        .values()
        .filter(|symbol| !target_ids.contains(&symbol.symbol_id))
        .map(|symbol| {
            let mut neighbor = json!({
                "symbol_id": symbol.symbol_id,
                "display_name": symbol.display_name,
                "kind": symbol.kind,
                "contract": symbol.contract.surface,
            });
            if let Some(hop) = dependencies.get(&symbol.symbol_id) {
                neighbor["dependency_hop"] = json!(hop);
            }
            if let Some(hop) = callers.get(&symbol.symbol_id) {
                neighbor["caller_hop"] = json!(hop);
            }
            if include_bodies {
                neighbor["body"] = json!(symbol.body);
            }
            neighbor
        })
        .collect();
    reads.extend(
        symbols
            .into_keys()
            .filter(|id| tx.is_none_or(|tx| !tx.writes.contains_key(id))),
    );
    Ok(json!({
        "targets": targets,
        "neighbors": neighbors,
        "truncated": deps_truncated || callers_truncated,
    }))
}

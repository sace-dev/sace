//! Slim `read_symbol` (#70) and deduplicated batch `read_symbols` (#71) handlers.

use crate::SgpServer;
use sace_engine::slice::MemberIndex;
use sace_engine::{LanguageAdapter, ObjectStore, TxHandle};
use sace_model::{Container, ContainerId, SymbolId, SymbolVersion};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Opt-in context-pack flags shared by `read_symbol` and `read_symbols`.
#[expect(
    clippy::struct_excessive_bools,
    reason = "mirrors the four independent boolean tool parameters"
)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ReadSymbolOpts {
    pub include_outline: bool,
    pub include_deps: bool,
    pub include_imports: bool,
    pub include_metadata: bool,
}

impl ReadSymbolOpts {
    pub(crate) fn from_params(params: &Value) -> Self {
        Self {
            include_outline: bool_flag(params, "include_outline", false),
            include_deps: bool_flag(params, "include_deps", false),
            include_imports: bool_flag(params, "include_imports", false),
            include_metadata: bool_flag(params, "include_metadata", false),
        }
    }
}

fn bool_flag(params: &Value, key: &str, default: bool) -> bool {
    params.get(key).and_then(Value::as_bool).unwrap_or(default)
}

/// LLM-facing symbol projection (strips internal hashes/provenance/raw refs unless
/// `include_metadata` is requested).
pub(crate) fn slim_symbol_value(sv: &SymbolVersion, include_metadata: bool) -> Value {
    if include_metadata {
        return json!(sv);
    }
    let mut obj = Map::new();
    obj.insert("symbol_id".into(), json!(sv.symbol_id));
    obj.insert("alive".into(), json!(sv.alive));
    obj.insert("display_name".into(), json!(sv.display_name));
    obj.insert("kind".into(), json!(sv.kind));
    obj.insert("namespace".into(), json!(sv.namespace));
    obj.insert("visibility".into(), json!(sv.visibility));
    obj.insert("container_id".into(), json!(sv.container_id));
    if let Some(parent) = &sv.parent_id {
        obj.insert("parent_id".into(), json!(parent));
    }
    obj.insert("contract".into(), json!({ "surface": sv.contract.surface }));
    if !sv.doc.is_empty() {
        obj.insert("doc".into(), json!(sv.doc));
    }
    if let Some(line) = sv.source_line {
        obj.insert("source_line".into(), json!(line));
    }
    obj.insert("body".into(), json!(sv.body));
    Value::Object(obj)
}

pub(crate) fn read_symbols_tool_schema() -> Value {
    json!({
        "name": "read_symbols",
        "description": "Batch read_symbol in id order; containers and include_deps contracts deduplicated across the batch; include_* flags as in read_symbol",
        "inputSchema": {
            "type": "object",
            "required": ["symbol_ids"],
            "properties": {
                "symbol_ids": {
                    "type": "array",
                    "items": { "type": "string" }
                },
                "tx_id": {
                    "type": "integer",
                    "description": "Read YOUR open tx (base + staged); exclusive with ref"
                },
                "ref": {
                    "type": "string",
                    "description": crate::REF_PARAM_DESC
                },
                "include_outline": { "type": "boolean" },
                "include_deps": { "type": "boolean" },
                "include_imports": { "type": "boolean" },
                "include_metadata": { "type": "boolean" }
            }
        }
    })
}

fn parse_symbol_ids(params: &Value) -> Result<Vec<String>, String> {
    let arr = params
        .get("symbol_ids")
        .and_then(Value::as_array)
        .ok_or_else(|| "read_symbols: `symbol_ids` (array of strings) is required".to_string())?;
    let mut ids = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let Some(s) = item.as_str() else {
            return Err(format!("read_symbols: symbol_ids[{idx}] must be a string"));
        };
        ids.push(s.to_string());
    }
    Ok(ids)
}

impl SgpServer {
    pub(crate) fn handle_read_symbol(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        ref_name: &str,
        params: &Value,
        returned_reads: &mut BTreeSet<SymbolId>,
    ) -> Result<Value, String> {
        let sid = params
            .get("symbol_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let opts = ReadSymbolOpts::from_params(params);
        Self::head_snapshot_id(store, ref_name).and_then(|snap_id| {
            let sv = store
                .get_symbol_in_snapshot(&snap_id, sid)
                .map_err(|e| e.to_string())?
                .filter(|s| s.alive)
                .ok_or_else(|| format!("symbol not found: {sid}"))?;
            returned_reads.insert(sv.symbol_id.clone());
            let dep_ids = sv.resolved_deps();
            for d in &dep_ids {
                returned_reads.insert(d.clone());
            }
            let ctr = Self::containers_of(store, &snap_id, [sv.container_id.clone()])?
                .remove(&sv.container_id);
            let mut one = BTreeSet::new();
            one.insert(sv.symbol_id.as_str());
            let pos = match &ctr {
                Some(c) => {
                    Self::member_positions(store, adapter, &snap_id, c, &one)?.remove(&sv.symbol_id)
                }
                None => None,
            };
            let mut out = Map::new();
            out.insert(
                "symbol".into(),
                slim_symbol_value(&sv, opts.include_metadata),
            );
            out.insert(
                "path".into(),
                json!(ctr.as_ref().map(|c| c.path_meta.clone())),
            );
            out.insert("member_index".into(), json!(pos.map(|p| p.0)));
            out.insert("source_line".into(), json!(pos.map(|p| p.1)));
            if opts.include_imports {
                out.insert(
                    "container_imports".into(),
                    json!(ctr.as_ref().map(|c| c.external_imports.clone())),
                );
            }
            if opts.include_deps {
                let dep_map = store
                    .get_symbols_in_snapshot(&snap_id, &dep_ids)
                    .map_err(|e| e.to_string())?;
                let deps: Vec<Value> = dep_ids
                    .iter()
                    .filter_map(|d| {
                        dep_map.get(d).map(|dep| {
                            json!({
                                "symbol_id": dep.symbol_id,
                                "display_name": dep.display_name,
                                "namespace": dep.namespace,
                                "contract": dep.contract.surface,
                            })
                        })
                    })
                    .collect();
                out.insert("dependency_contracts".into(), json!(deps));
            }
            if opts.include_outline {
                let siblings: Vec<Value> = store
                    .container_members_in_snapshot(&snap_id, &sv.container_id)
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .filter(|other| other.symbol_id != sv.symbol_id)
                    .map(|other| {
                        json!({
                            "symbol_id": other.symbol_id,
                            "display_name": other.display_name,
                            "contract": other.contract.surface,
                        })
                    })
                    .collect();
                out.insert("container_outline".into(), json!(siblings));
            }
            Ok(Value::Object(out))
        })
    }

    pub(crate) fn handle_read_symbols(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        ref_name: &str,
        params: &Value,
        returned_reads: &mut BTreeSet<SymbolId>,
    ) -> Result<Value, String> {
        let ids = parse_symbol_ids(params)?;
        let opts = ReadSymbolOpts::from_params(params);
        Self::head_snapshot_id(store, ref_name).and_then(|snap_id| {
            let unique_ids: BTreeSet<SymbolId> = ids.iter().cloned().collect();
            let sym_map = store
                .get_symbols_in_snapshot(&snap_id, &unique_ids)
                .map_err(|e| e.to_string())?;

            let mut returned_set: BTreeSet<SymbolId> = BTreeSet::new();
            let mut dep_union: BTreeSet<SymbolId> = BTreeSet::new();
            let mut per_ctr_targets: BTreeMap<ContainerId, BTreeSet<SymbolId>> = BTreeMap::new();

            for sid in &ids {
                if let Some(sv) = sym_map.get(sid).filter(|s| s.alive) {
                    returned_set.insert(sv.symbol_id.clone());
                    returned_reads.insert(sv.symbol_id.clone());
                    for dep_id in sv.resolved_deps() {
                        returned_reads.insert(dep_id.clone());
                        dep_union.insert(dep_id);
                    }
                    per_ctr_targets
                        .entry(sv.container_id.clone())
                        .or_default()
                        .insert(sv.symbol_id.clone());
                }
            }

            let ctrs: BTreeMap<ContainerId, Container> =
                Self::containers_of(store, &snap_id, per_ctr_targets.keys().cloned())?;

            let mut positions: BTreeMap<SymbolId, (usize, usize)> = BTreeMap::new();
            for (cid, targets) in &per_ctr_targets {
                if let Some(ctr) = ctrs.get(cid) {
                    let target_refs: BTreeSet<&str> = targets.iter().map(String::as_str).collect();
                    let found =
                        Self::member_positions(store, adapter, &snap_id, ctr, &target_refs)?;
                    positions.extend(found);
                }
            }

            let mut symbols_out = Vec::with_capacity(ids.len());
            for sid in &ids {
                if let Some(sv) = sym_map.get(sid).filter(|s| s.alive) {
                    let pos = positions.get(&sv.symbol_id);
                    symbols_out.push(json!({
                        "symbol": slim_symbol_value(sv, opts.include_metadata),
                        "path": ctrs.get(&sv.container_id).map(|c| c.path_meta.clone()),
                        "member_index": pos.map(|p| p.0),
                        "source_line": pos.map(|p| p.1),
                    }));
                } else {
                    symbols_out.push(json!({
                        "symbol_id": sid,
                        "error": format!("symbol not found: {sid}"),
                    }));
                }
            }

            let mut containers_out = Map::new();
            for (cid, ctr) in &ctrs {
                let mut c_obj = Map::new();
                c_obj.insert("path".into(), json!(ctr.path_meta));
                if opts.include_imports {
                    c_obj.insert("imports".into(), json!(ctr.external_imports));
                }
                if opts.include_outline {
                    let outline: Vec<Value> = store
                        .container_members_in_snapshot(&snap_id, cid)
                        .map_err(|e| e.to_string())?
                        .into_iter()
                        .filter(|other| !returned_set.contains(&other.symbol_id))
                        .map(|other| {
                            json!({
                                "symbol_id": other.symbol_id,
                                "display_name": other.display_name,
                                "contract": other.contract.surface,
                            })
                        })
                        .collect();
                    c_obj.insert("outline".into(), json!(outline));
                }
                containers_out.insert(cid.clone(), Value::Object(c_obj));
            }

            let mut out = Map::new();
            out.insert("symbols".into(), Value::Array(symbols_out));
            out.insert("containers".into(), Value::Object(containers_out));
            if opts.include_deps {
                let extra_deps: BTreeSet<SymbolId> = dep_union
                    .into_iter()
                    .filter(|d| !returned_set.contains(d))
                    .collect();
                let dep_map = store
                    .get_symbols_in_snapshot(&snap_id, &extra_deps)
                    .map_err(|e| e.to_string())?;
                let deps: Vec<Value> = extra_deps
                    .iter()
                    .filter_map(|d| {
                        dep_map.get(d).map(|dep| {
                            json!({
                                "symbol_id": dep.symbol_id,
                                "display_name": dep.display_name,
                                "namespace": dep.namespace,
                                "contract": dep.contract.surface,
                            })
                        })
                    })
                    .collect();
                out.insert("dependency_contracts".into(), json!(deps));
            }
            Ok(Value::Object(out))
        })
    }

    pub(crate) fn tx_read_symbols(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx: &TxHandle,
        params: &Value,
        reads: &mut BTreeSet<SymbolId>,
    ) -> Result<Value, String> {
        let ids = parse_symbol_ids(params)?;
        let opts = ReadSymbolOpts::from_params(params);

        let mut seed_ctrs: BTreeSet<ContainerId> = BTreeSet::new();
        let mut base_lookup: BTreeSet<SymbolId> = BTreeSet::new();
        for sid in &ids {
            if let Some(sv) = tx.writes.get(sid) {
                seed_ctrs.insert(sv.container_id.clone());
            } else {
                base_lookup.insert(sid.clone());
            }
        }
        let base_syms = store
            .get_symbols_in_snapshot(&tx.base_snapshot_id, &base_lookup)
            .map_err(|e| e.to_string())?;
        for sv in base_syms.values() {
            seed_ctrs.insert(sv.container_id.clone());
        }

        let snap = Self::tx_overlay(store, tx, &seed_ctrs)?;
        let index = MemberIndex::new(&snap);

        let mut returned_set: BTreeSet<SymbolId> = BTreeSet::new();
        let mut dep_union: BTreeSet<SymbolId> = BTreeSet::new();
        let mut touched_ctrs: BTreeSet<ContainerId> = BTreeSet::new();

        for sid in &ids {
            if let Some(sv) = snap.symbols.get(sid).filter(|s| s.alive)
                && snap.containers.contains_key(&sv.container_id)
            {
                returned_set.insert(sv.symbol_id.clone());
                if !tx.writes.contains_key(&sv.symbol_id) {
                    reads.insert(sv.symbol_id.clone());
                }
                for d in sv.resolved_deps() {
                    if !tx.writes.contains_key(&d) {
                        reads.insert(d.clone());
                    }
                    dep_union.insert(d);
                }
                touched_ctrs.insert(sv.container_id.clone());
            }
        }

        let mut line_maps: BTreeMap<ContainerId, BTreeMap<SymbolId, (usize, usize)>> =
            BTreeMap::new();
        for cid in &touched_ctrs {
            if let Some(ctr) = snap.containers.get(cid) {
                let members = index.live(cid);
                let edited = crate::tx_reads::tx_edits_container(tx, cid);
                let imported = crate::tx_reads::imported_lines(ctr, members.iter().copied());
                let projected = if !edited
                    && imported
                        .as_ref()
                        .is_some_and(|lines| lines.len() == members.len())
                {
                    None
                } else {
                    crate::tx_reads::project_members(
                        store,
                        adapter,
                        &tx.base_snapshot_id,
                        Some(tx),
                        ctr,
                        members.iter().copied(),
                    )
                    .ok()
                    .map(|proj| Self::projected_lines(&proj))
                };
                let lines = crate::tx_reads::location_lines(
                    ctr,
                    members.iter().copied(),
                    projected,
                    edited,
                );
                let mut per_sym = BTreeMap::new();
                for (idx, sv) in members.iter().enumerate() {
                    let line = lines.get(&sv.symbol_id).copied().unwrap_or(idx + 1);
                    per_sym.insert(sv.symbol_id.clone(), (idx, line));
                }
                line_maps.insert(cid.clone(), per_sym);
            }
        }

        let mut symbols_out = Vec::with_capacity(ids.len());
        for sid in &ids {
            if let Some(sv) = snap.symbols.get(sid).filter(|s| s.alive)
                && let Some(ctr) = snap.containers.get(&sv.container_id)
            {
                let pos = line_maps
                    .get(&sv.container_id)
                    .and_then(|m| m.get(&sv.symbol_id))
                    .copied();
                symbols_out.push(json!({
                    "symbol": slim_symbol_value(sv, opts.include_metadata),
                    "staged": tx.writes.contains_key(sid),
                    "container_staged": tx.container_writes.contains_key(&sv.container_id),
                    "path": ctr.path_meta,
                    "member_index": pos.map(|p| p.0),
                    "source_line": pos.map(|p| p.1),
                }));
            } else {
                symbols_out.push(json!({
                    "symbol_id": sid,
                    "error": format!("symbol not found: {sid}"),
                }));
            }
        }

        let mut containers_out = Map::new();
        for cid in &touched_ctrs {
            if let Some(ctr) = snap.containers.get(cid) {
                let mut c_obj = Map::new();
                c_obj.insert("path".into(), json!(ctr.path_meta));
                c_obj.insert(
                    "staged".into(),
                    json!(tx.container_writes.contains_key(cid)),
                );
                if opts.include_imports {
                    c_obj.insert("imports".into(), json!(ctr.external_imports));
                }
                if opts.include_outline {
                    let outline: Vec<Value> = index
                        .live(cid)
                        .iter()
                        .filter(|other| !returned_set.contains(&other.symbol_id))
                        .map(|other| {
                            json!({
                                "symbol_id": other.symbol_id,
                                "display_name": other.display_name,
                                "contract": other.contract.surface,
                                "staged": tx.writes.contains_key(&other.symbol_id),
                            })
                        })
                        .collect();
                    c_obj.insert("outline".into(), json!(outline));
                }
                containers_out.insert(cid.clone(), Value::Object(c_obj));
            }
        }

        let mut out = Map::new();
        out.insert("symbols".into(), Value::Array(symbols_out));
        out.insert("containers".into(), Value::Object(containers_out));
        if opts.include_deps {
            let extra_deps: BTreeSet<SymbolId> = dep_union
                .into_iter()
                .filter(|d| !returned_set.contains(d))
                .collect();
            let missing: BTreeSet<SymbolId> = extra_deps
                .iter()
                .filter(|d| !snap.symbols.contains_key(*d))
                .cloned()
                .collect();
            let base_deps = crate::tx_reads::dependency_records(store, tx, &missing)?;
            let deps: Vec<Value> = extra_deps
                .iter()
                .filter_map(|d| {
                    snap.symbols.get(d).or_else(|| base_deps.get(d)).map(|dep| {
                        json!({
                            "symbol_id": dep.symbol_id,
                            "display_name": dep.display_name,
                            "namespace": dep.namespace,
                            "contract": dep.contract.surface,
                        })
                    })
                })
                .collect();
            out.insert("dependency_contracts".into(), json!(deps));
        }
        Ok(Value::Object(out))
    }
}

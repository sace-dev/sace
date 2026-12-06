//! Read-only container split planner tool (`suggest_split`) over snapshot or open-tx overlays.

use crate::{REF_PARAM_DESC, SgpServer, str_param, to_json, tx_param};
use sace_engine::ObjectStore;
use sace_model::{Snapshot, SymbolId, SymbolVersion};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// `tools/list` schema entry for `suggest_split`.
pub(crate) fn suggest_split_tool_schema() -> Value {
    json!({
        "name": "suggest_split",
        "description": "Plan a cohesive split for one container: separates tests, clusters connected symbol groups, and lists cross-cluster visibility boundaries",
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "oneOf": [{ "required": ["path"] }, { "required": ["container_id"] }],
            "properties": {
                "tx_id": { "type": "integer", "description": "Inspect YOUR open tx; exclusive with ref" },
                "container_id": { "type": "string" },
                "path": { "type": "string" },
                "ref": { "type": "string", "description": REF_PARAM_DESC },
                "include_fragments": { "type": "boolean", "description": "Include raw import/trivia/whitespace fragments as standalone clusters instead of suppressing them (default false)" }
            }
        }
    })
}

/// `suggest_split` SGP tool handler.
pub(crate) fn suggest_split_tool(
    server: &SgpServer,
    store: &dyn ObjectStore,
    params: &Value,
    ref_name: &str,
) -> Result<Value, String> {
    if let Some(obj) = params.as_object() {
        for key in obj.keys() {
            if !matches!(
                key.as_str(),
                "container_id" | "path" | "ref" | "tx_id" | "include_fragments"
            ) {
                return Err(format!("`suggest_split`: unknown parameter `{key}`"));
            }
        }
    }
    let cid_param = str_param(params, "container_id");
    let path_param = str_param(params, "path");
    if cid_param.is_some() && path_param.is_some() {
        return Err("`path` and `container_id` are mutually exclusive".into());
    }
    if cid_param.is_none() && path_param.is_none() {
        return Err("container_id (or path) is required".into());
    }
    let include_fragments = match params.get("include_fragments") {
        None | Some(Value::Null) => false,
        Some(value) => value
            .as_bool()
            .ok_or("`suggest_split`: `include_fragments` must be a boolean")?,
    };
    let options = sace_engine::split_suggest::SplitOptions { include_fragments };
    let classifier = server.commit_engine.test_classifier();

    if params.get("tx_id").is_some_and(|t| !t.is_null()) {
        // @sace-calls suggest_split_in_tx
        return suggest_split_in_tx(server, store, params, classifier, options);
    }

    let snap_id = SgpServer::head_snapshot_id(store, ref_name)?;
    let cid = match (cid_param, path_param) {
        (Some(cid), _) => cid.to_owned(),
        (None, Some(path)) => store
            .find_container_by_path_in_snapshot(&snap_id, path.trim_start_matches("./"))
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("no container owns path `{path}`"))?,
        (None, None) => return Err("container_id (or path) is required".into()),
    };
    let ctr = SgpServer::containers_of(store, &snap_id, [cid.clone()])?
        .remove(&cid)
        .ok_or_else(|| format!("container not found: {cid}"))?;
    let members = store
        .container_members_in_snapshot(&snap_id, &cid)
        .map_err(|e| e.to_string())?;
    let mut symbols: BTreeMap<SymbolId, SymbolVersion> = members
        .into_iter()
        .map(|sv| (sv.symbol_id.clone(), sv))
        .collect();
    let mut caller_ids: BTreeSet<SymbolId> = BTreeSet::new();
    for (sid, sv) in &symbols {
        if !sv.alive {
            continue;
        }
        for caller in store
            .reverse_callers_in_snapshot(&snap_id, sid)
            .map_err(|e| e.to_string())?
        {
            if !symbols.contains_key(&caller) {
                caller_ids.insert(caller);
            }
        }
    }
    if !caller_ids.is_empty() {
        let external = store
            .get_symbols_in_snapshot(&snap_id, &caller_ids)
            .map_err(|e| e.to_string())?;
        for (id, sv) in external {
            if sv.alive && sv.container_id != cid {
                symbols.insert(id, sv);
            }
        }
    }
    let snap = Snapshot {
        snapshot_id: snap_id,
        containers: BTreeMap::from([(cid.clone(), ctr)]),
        symbols,
    };
    let suggestion =
        sace_engine::split_suggest::suggest_split_with_options(&snap, &cid, classifier, options)?;
    to_json(suggestion)
}

fn suggest_split_in_tx(
    server: &SgpServer,
    store: &dyn ObjectStore,
    params: &Value,
    classifier: sace_engine::policy::TestClassifier,
    options: sace_engine::split_suggest::SplitOptions,
) -> Result<Value, String> {
    if params.get("ref").is_some_and(|r| !r.is_null()) {
        return Err(
            "`suggest_split`: `tx_id` and `ref` are mutually exclusive (a tx reads its own base + staged overlay)"
                .into(),
        );
    }
    let tx_id = tx_param(params);
    let tx = server
        .commit_engine
        .active_tx(tx_id)
        .ok_or_else(|| format!("tx not found: {tx_id}"))?;
    let cid = SgpServer::resolve_container_param(store, tx, params)?;
    if tx.deleted_containers.contains(&cid) {
        return Err(format!(
            "container not found: {cid} (deleted in tx {tx_id})"
        ));
    }
    let mut snap = SgpServer::tx_overlay(store, tx, &BTreeSet::from([cid.clone()]))?;
    let member_ids: Vec<SymbolId> = snap
        .live_symbols()
        .filter(|(_, sv)| sv.container_id == cid)
        .map(|(sid, _)| sid.clone())
        .collect();
    let mut caller_ids: BTreeSet<SymbolId> = BTreeSet::new();
    for sid in &member_ids {
        for caller in store
            .reverse_callers_in_snapshot(&tx.base_snapshot_id, sid)
            .map_err(|e| e.to_string())?
        {
            if !snap.symbols.contains_key(&caller) && !tx.writes.contains_key(&caller) {
                caller_ids.insert(caller);
            }
        }
    }
    if !caller_ids.is_empty() {
        let base_callers = store
            .get_symbols_in_snapshot(&tx.base_snapshot_id, &caller_ids)
            .map_err(|e| e.to_string())?;
        for (id, sv) in base_callers {
            if sv.alive
                && sv.container_id != cid
                && !tx.deleted_containers.contains(&sv.container_id)
            {
                snap.symbols.insert(id, sv);
            }
        }
    }
    for (id, sv) in &tx.writes {
        if sv.alive && sv.container_id != cid && !tx.deleted_containers.contains(&sv.container_id) {
            snap.symbols.insert(id.clone(), sv.clone());
        }
    }
    let suggestion =
        sace_engine::split_suggest::suggest_split_with_options(&snap, &cid, classifier, options)?;
    let mut out = to_json(suggestion)?;
    if let Value::Object(obj) = &mut out {
        obj.insert("tx_id".into(), json!(tx_id));
        obj.insert("base_commit".into(), json!(tx.base_commit));
    }
    Ok(out)
}

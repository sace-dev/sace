//! Read-only graph queries, symbol search, grep, commit log/inspection, and GC sweep handlers.

use super::tx_handlers::batch_strings;
use super::tx_search::{exact_search_with_tx, semantic_search_with_tx};
use crate::{SgpServer, ToolRequest, sgp, str_param, to_json, tx_reads, usize_param};
use sace_engine::search::{SearchFilter, reciprocal_rank_fusion};
use sace_engine::{LanguageAdapter, ObjectStore, TxHandle};
use sace_model::{Container, ContainerId, EdgeKind, SymbolId, SymbolVersion};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// `(container path, Some((member_index, approximate source_line)))` of one hit.
pub(crate) type HitLocation = (String, Option<(usize, usize)>);

impl SgpServer {
    /// Containers `cids` of `snap_id` (for `path` / `external_imports` on hits).
    pub(crate) fn containers_of(
        store: &dyn ObjectStore,
        snap_id: &str,
        cids: impl IntoIterator<Item = ContainerId>,
    ) -> Result<BTreeMap<ContainerId, Container>, String> {
        let ids: BTreeSet<ContainerId> = cids.into_iter().collect();
        store
            .get_containers_in_snapshot(snap_id, &ids)
            .map_err(|e| e.to_string())
    }

    /// Exact 1-based starting lines of projected symbols from an adapter's symbol map.
    pub(crate) fn projected_lines(
        proj: &sace_model::ProjectedContainer,
    ) -> BTreeMap<SymbolId, usize> {
        let mut out = BTreeMap::new();
        for (path, entries) in &proj.maps {
            let Some(text) = proj.files.get(path) else {
                continue;
            };
            let bytes = text.as_bytes();
            for entry in entries {
                let Some(sid) = &entry.symbol_id else {
                    continue;
                };
                let start = entry.start_byte.min(bytes.len());
                let line = bytes[..start]
                    .iter()
                    .fold(1usize, |n, &b| n + usize::from(b == b'\n'));
                out.entry(sid.clone()).or_insert(line);
            }
        }
        out
    }

    /// `(member_index, source_line)` of each of `sids` inside container `ctr` at `snap_id`:
    /// 0-based position in projection order and the exact 1-based Git declaration line while the
    /// container is still exactly as imported (`SymbolVersion::source_line`), else the exact line
    /// from the adapter's projected symbol map (falling back to a body-line estimate if
    /// projection fails).
    ///
    /// Fast path (issue #75): when every one of `sids` already has its exact Git line on a
    /// container untouched since import, neither the closure load nor the adapter projection (an
    /// IPC round trip for out-of-process adapters) can change the answer, so both are skipped.
    pub(crate) fn member_positions(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        snap_id: &str,
        ctr: &Container,
        sids: &BTreeSet<&str>,
    ) -> Result<BTreeMap<SymbolId, (usize, usize)>, String> {
        // @sace-calls member_positions_with_tx
        member_positions_with_tx(store, adapter, snap_id, None, ctr, sids)
    }

    /// Location fields (`path`, `member_index`, `source_line`) for hits in `snap_id`.
    pub(crate) fn hit_locations(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        snap_id: &str,
        hits: &[&SymbolVersion],
    ) -> Result<BTreeMap<SymbolId, HitLocation>, String> {
        // @sace-calls hit_locations_with_tx
        hit_locations_with_tx(store, adapter, snap_id, None, hits)
    }

    /// One `search_symbols` hit.
    pub(crate) fn search_hit(
        sv: &SymbolVersion,
        loc: Option<&HitLocation>,
        score: Option<f64>,
    ) -> Value {
        let mut hit = json!({
            "symbol_id": sv.symbol_id,
            "name": sv.display_name,
            "namespace": sv.namespace,
            "kind": sv.kind,
            "container_id": sv.container_id,
            "path": loc.map(|l| l.0.clone()),
            "member_index": loc.and_then(|l| l.1).map(|p| p.0),
            "source_line": loc.and_then(|l| l.1).map(|p| p.1),
            "doc": sv.doc,
            "contract": sv.contract.surface,
        });
        if let (Some(score), Value::Object(o)) = (score, &mut hit) {
            o.insert("score".into(), json!(score));
        }
        hit
    }

    pub(crate) fn ranked_search(
        store: &dyn ObjectStore,
        snap_id: &str,
        tx: Option<&TxHandle>,
        q: &str,
        mode: &str,
        filter: &SearchFilter,
    ) -> Result<Vec<(SymbolVersion, Option<f64>)>, String> {
        // @sace-calls exact_search_with_tx
        // @sace-calls semantic_search_with_tx
        let ranked = match mode {
            "exact" => exact_search_with_tx(store, snap_id, tx, q, filter)?
                .into_iter()
                .map(|sv| (sv, None))
                .collect(),
            "semantic" => semantic_search_with_tx(store, snap_id, tx, q, filter)?
                .into_iter()
                .map(|h| (h.symbol, Some(h.score)))
                .collect(),
            "hybrid" => {
                // The exact half hides `__stmt_N` pseudo-symbols too, unless asked.
                let hide_stmt = !sace_engine::search::query_wants_stmt_symbols(q);
                let exact: Vec<SymbolVersion> =
                    exact_search_with_tx(store, snap_id, tx, q, filter)?
                        .into_iter()
                        .filter(|sv| !(hide_stmt && sace_engine::search::is_stmt_pseudo_symbol(sv)))
                        .collect();
                let semantic = semantic_search_with_tx(store, snap_id, tx, q, filter)?;
                let mut pool: BTreeMap<SymbolId, SymbolVersion> = BTreeMap::new();
                let exact_ids: Vec<SymbolId> =
                    exact.iter().map(|sv| sv.symbol_id.clone()).collect();
                let sem_ids: Vec<SymbolId> = semantic
                    .iter()
                    .map(|h| h.symbol.symbol_id.clone())
                    .collect();
                pool.extend(exact.into_iter().map(|sv| (sv.symbol_id.clone(), sv)));
                pool.extend(
                    semantic
                        .into_iter()
                        .map(|h| (h.symbol.symbol_id.clone(), h.symbol)),
                );
                reciprocal_rank_fusion(&[exact_ids, sem_ids])
                    .into_iter()
                    .take(filter.limit)
                    .filter_map(|(id, score)| pool.remove(&id).map(|sv| (sv, Some(score))))
                    .collect()
            }
            other => {
                return Err(format!(
                    "unknown search mode `{other}` (expected exact | semantic | hybrid)"
                ));
            }
        };
        Ok(ranked)
    }

    pub(crate) fn search_symbols_at(
        &self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        ref_name: &str,
        params: &Value,
    ) -> Result<Value, String> {
        // @sace-calls search_symbols_inner
        let snap_id = Self::head_snapshot_id(store, ref_name)?;
        self.search_symbols_inner(store, adapter, &snap_id, None, params)
    }

    /// Run `search_symbols` against an open transaction's `tx.base + staged` overlay.
    pub(crate) fn search_symbols_in_tx(
        &self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx: &TxHandle,
        params: &Value,
    ) -> Result<Value, String> {
        // @sace-calls search_symbols_inner
        self.search_symbols_inner(store, adapter, &tx.base_snapshot_id, Some(tx), params)
    }

    fn search_symbols_inner(
        &self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        snap_id: &str,
        tx: Option<&TxHandle>,
        params: &Value,
    ) -> Result<Value, String> {
        // @sace-calls ranked_search
        // @sace-calls hit_locations
        // @sace-calls hit_locations_with_tx
        let batch = batch_strings(params, "queries")?;
        let is_batch = batch.is_some();
        if is_batch && params.get("query").is_some() {
            return Err("`query` and `queries` are mutually exclusive".into());
        }
        let queries = batch.unwrap_or_else(|| vec![str_param(params, "query").unwrap_or_default()]);
        let mode = str_param(params, "mode").unwrap_or("exact");
        let default_limit = if mode == "exact" { 200 } else { 20 };
        let mut filter = SearchFilter {
            path_prefix: str_param(params, "path_prefix").map(str::to_owned),
            kind: str_param(params, "kind").map(str::to_owned),
            limit: params
                .get("limit")
                .and_then(Value::as_u64)
                .map_or(default_limit, usize_param),
        };

        let limit = filter.limit.min(MAX_RESULT_LIMIT);
        let count_results = params["count_results"] == true;
        let count_cap = limit.max(MAX_COUNT_SCAN);
        filter.limit = if count_results {
            count_cap.saturating_add(1)
        } else {
            limit
        };
        let mut seen = BTreeSet::new();
        let mut ranked = Vec::new();
        for query in &queries {
            let candidates = Self::ranked_search(store, snap_id, tx, query, mode, &filter)?;
            if !is_batch {
                ranked = candidates;
                break;
            }
            let new_hits = candidates
                .into_iter()
                .filter(|(sv, _)| seen.insert(sv.symbol_id.clone()))
                .take(filter.limit - ranked.len());
            ranked.extend(new_hits);
            if ranked.len() >= filter.limit {
                break;
            }
        }

        let total_capped = count_results && ranked.len() > count_cap;
        let total = ranked.len().min(count_cap);
        ranked.truncate(limit);
        let refs: Vec<&SymbolVersion> = ranked.iter().map(|(sv, _)| sv).collect();
        let locs = match tx {
            Some(_) => hit_locations_with_tx(store, adapter, snap_id, tx, &refs)?,
            None => Self::hit_locations(store, adapter, snap_id, &refs)?,
        };
        let hits: Vec<Value> = ranked
            .iter()
            .map(|(sv, score)| {
                let mut hit = Self::search_hit(sv, locs.get(&sv.symbol_id), *score);
                if is_batch && let Some(hit) = hit.as_object_mut() {
                    hit.retain(|key, value| {
                        !(value.is_null() || key == "doc" && sv.doc.is_empty())
                    });
                    if hit.contains_key("path") {
                        hit.remove("container_id");
                    }
                }
                hit
            })
            .collect();
        let mut result = json!({ "mode": mode, "matches": hits });
        if count_results {
            result["returned"] = json!(hits.len());
            result["total"] = json!(total);
            result["truncated"] = json!(total_capped || hits.len() < total);
            if total_capped {
                result["total_capped"] = json!(true);
            }
        }
        self.attach_dep_hits(store, params, &queries, result)
    }

    /// Share target selection and per-target errors between snapshot and staged reads.
    pub(crate) fn read_container_targets(
        params: &Value,
        mut read: impl FnMut(&Value) -> Result<Value, String>,
    ) -> Result<Value, String> {
        let paths = batch_strings(params, "paths")?;
        let ids = batch_strings(params, "container_ids")?;
        let (key, targets) = match (paths, ids) {
            (None, None) => return read(params),
            (Some(paths), None) => ("path", paths),
            (None, Some(ids)) => ("container_id", ids),
            (Some(_), Some(_)) => {
                return Err("`paths` and `container_ids` are mutually exclusive".into());
            }
        };
        if params.get("path").is_some() || params.get("container_id").is_some() {
            return Err("use either a single container target or a batch of targets".into());
        }
        let mut containers = Vec::with_capacity(targets.len());
        for target in targets {
            let mut args = serde_json::Map::new();
            args.insert(key.into(), json!(target));
            if let Some(bodies) = params.get("bodies") {
                args.insert("bodies".into(), bodies.clone());
            }
            let entry = read(&Value::Object(args))
                .unwrap_or_else(|error| json!({ (key): target, "error": error }));
            containers.push(entry);
        }
        Ok(json!({ "containers": containers }))
    }

    pub(crate) fn read_container_at_snapshot(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        snap_id: &str,
        params: &Value,
        returned_reads: &mut BTreeSet<SymbolId>,
    ) -> Result<Value, String> {
        let bodies = params
            .get("bodies")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let ctr_id = match (str_param(params, "container_id"), str_param(params, "path")) {
            (Some(cid), _) => cid.to_string(),
            (None, Some(path)) => store
                .find_container_by_path_in_snapshot(snap_id, path.trim_start_matches("./"))
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("no container owns path `{path}`"))?,
            (None, None) => return Err("container_id (or path) is required".into()),
        };
        let ctr = Self::containers_of(store, snap_id, [ctr_id.clone()])?
            .remove(&ctr_id)
            .ok_or_else(|| format!("container not found: {ctr_id}"))?;
        if bodies {
            let members = store
                .container_members_in_snapshot(snap_id, &ctr_id)
                .map_err(|e| e.to_string())?;
            let proj = tx_reads::project_members(store, adapter, snap_id, None, &ctr, &members)?;
            returned_reads.extend(members.into_iter().map(|sv| sv.symbol_id));
            let mut out = to_json(proj)?;
            if let Value::Object(o) = &mut out {
                o.insert("container_id".into(), json!(ctr_id));
                o.insert("path".into(), json!(ctr.path_meta));
                o.insert("language".into(), json!(ctr.language));
                o.insert("external_imports".into(), json!(ctr.external_imports));
            }
            Ok(out)
        } else {
            let mut members = store
                .container_members_in_snapshot(snap_id, &ctr_id)
                .map_err(|e| e.to_string())?;
            members.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
            let outline: Vec<Value> = members
                .into_iter()
                .map(|sv| {
                    returned_reads.insert(sv.symbol_id.clone());
                    json!({
                        "symbol_id": sv.symbol_id,
                        "name": sv.display_name,
                        "namespace": sv.namespace,
                        "kind": sv.kind,
                        "contract": sv.contract.surface,
                    })
                })
                .collect();
            Ok(json!({
                "container_id": ctr_id,
                "path": ctr.path_meta,
                "language": ctr.language,
                "external_imports": ctr.external_imports,
                "outline": outline,
            }))
        }
    }

    /// The exact edge kinds by which `caller` depends on `target` (`ChildOf` for `parent_id`).
    pub(crate) fn edge_kinds(caller: &SymbolVersion, target: &str) -> Vec<Value> {
        let mut kinds: BTreeSet<&EdgeKind> = caller
            .refs
            .iter()
            .filter(|e| e.to == target && e.kind.is_resolved())
            .map(|e| &e.kind)
            .collect();
        if caller.parent_id.as_deref() == Some(target) {
            kinds.insert(&EdgeKind::ChildOf);
        }
        kinds.into_iter().map(|k| json!(k)).collect()
    }

    /// Whether `sv` depends on `target` (resolved edge or structural parent).
    pub(crate) fn references(sv: &SymbolVersion, target: &str) -> bool {
        sv.parent_id.as_deref() == Some(target)
            || sv
                .refs
                .iter()
                .any(|e| e.to == target && e.kind.is_resolved())
    }

    /// Resolve a SACE commit id (full, or a unique prefix of >= 4 hex chars), a ref name, or a
    /// Git commit SHA (full or a unique prefix of >= 7 hex chars, recorded by `--import` /
    /// `sync_from_git`) to its commit. An ambiguous prefix is an error listing its candidates.
    pub(crate) fn resolve_commit(
        store: &dyn ObjectStore,
        commit_or_ref: &str,
    ) -> Result<sace_model::Commit, String> {
        if let Ok(c) = store.get_commit(commit_or_ref) {
            return Ok(c);
        }
        let ref_err = match store.get_ref(commit_or_ref) {
            Ok(cid) => return store.get_commit(&cid).map_err(|e| e.to_string()),
            Err(e) => e.to_string(),
        };
        let prefix = commit_or_ref.trim().to_ascii_lowercase();
        if !(4..=64).contains(&prefix.len()) || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ref_err);
        }
        let mut ids = store
            .commits_with_prefix(&prefix, 6)
            .map_err(|e| e.to_string())?;
        if prefix.len() >= 7
            && let Some(id) = store.resolve_git_sha(&prefix).map_err(|e| e.to_string())?
            && !ids.contains(&id)
        {
            ids.push(id);
        }
        match ids.as_slice() {
            [] => Err(ref_err),
            [id] => store.get_commit(id).map_err(|e| e.to_string()),
            many => {
                let candidates: Vec<String> = many
                    .iter()
                    .map(|id| {
                        let message = store.get_commit(id).ok().and_then(|commit| commit.message);
                        let subject = message.as_deref().and_then(|text| text.lines().next());
                        format!("{id} {}", subject.unwrap_or("(no message)"))
                    })
                    .collect();
                Err(format!(
                    "ambiguous commit prefix `{prefix}`; use more characters of one of: {}",
                    candidates.join("; ")
                ))
            }
        }
    }

    /// Resolve every `merge_branches` / `preview_merge` `commits` entry (a SACE commit id, a ref
    /// name, or a recorded Git SHA / >= 7-char prefix) to its SACE commit id, in order. The first
    /// unresolvable entry is an error naming it.
    pub(crate) fn resolve_commit_ids(
        store: &dyn ObjectStore,
        entries: &[String],
    ) -> Result<Vec<String>, String> {
        entries
            .iter()
            .map(|entry| {
                Self::resolve_commit(store, entry)
                    .map(|c| c.commit_id)
                    .map_err(|e| {
                        format!(
                            "cannot resolve commit `{entry}` (expected a SACE commit id, a ref \
                             name, or a recorded Git SHA / >= 7-char prefix): {e}"
                        )
                    })
            })
            .collect()
    }

    /// One `log_commits` / `commit_info` entry.
    pub(crate) fn commit_summary(c: &sace_model::Commit) -> Value {
        json!({
            "commit_id": c.commit_id,
            "parents": c.parents,
            "seq": c.seq,
            "agent_id": c.agent_id,
            "message": c.message,
            "timestamp_ms": c.timestamp_ms,
            "snapshot_id": c.snapshot_id,
            "written_symbols": c.written_symbols.len(),
        })
    }

    /// `log_commits`: the ancestry of `head` newest first (highest `seq`, ties by commit id),
    /// following EVERY parent of merge commits, at most `limit` entries.
    pub(crate) fn log_commits(
        store: &dyn ObjectStore,
        head: sace_model::Commit,
        limit: usize,
    ) -> Result<Value, String> {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        seen.insert(head.commit_id.clone());
        let mut frontier: BTreeMap<(u64, String), sace_model::Commit> = BTreeMap::new();
        frontier.insert((head.seq, head.commit_id.clone()), head);
        let mut out = Vec::new();
        while out.len() < limit {
            let Some((_, c)) = frontier.pop_last() else {
                break;
            };
            for p in &c.parents {
                if seen.insert(p.clone()) {
                    let pc = store.get_commit(p).map_err(|e| e.to_string())?;
                    frontier.insert((pc.seq, pc.commit_id.clone()), pc);
                }
            }
            out.push(Self::commit_summary(&c));
        }
        Ok(json!({ "commits": out, "truncated": !frontier.is_empty() }))
    }

    /// `commit_info`: full metadata of `c` plus what it changed versus its FIRST parent:
    /// symbols and containers added / modified / deleted (each list capped at `limit`, with
    /// exact counts). `O(k)`: only the written symbols and the delta-chain candidate containers
    /// are read, never a full snapshot.
    pub(crate) fn commit_info(
        store: &dyn ObjectStore,
        c: &sace_model::Commit,
        limit: usize,
    ) -> Result<Value, String> {
        fn capped(ids: &[&String], limit: usize) -> Value {
            json!({ "count": ids.len(), "ids": ids.iter().take(limit).collect::<Vec<_>>() })
        }
        let mut info = Self::commit_summary(c);
        info["written_symbols"] = json!(c.written_symbols.iter().take(limit).collect::<Vec<_>>());
        info["written_symbols_count"] = json!(c.written_symbols.len());
        let Some(parent_id) = c.parents.first() else {
            let containers = store
                .container_count_in_snapshot(&c.snapshot_id)
                .map_err(|e| e.to_string())?;
            info["diff"] =
                json!({ "base": Value::Null, "root": true, "containers_added": containers });
            return Ok(info);
        };
        let parent = store.get_commit(parent_id).map_err(|e| e.to_string())?;
        let ids = &c.written_symbols;
        let before = store
            .get_symbols_in_snapshot(&parent.snapshot_id, ids)
            .map_err(|e| e.to_string())?;
        let after = store
            .get_symbols_in_snapshot(&c.snapshot_id, ids)
            .map_err(|e| e.to_string())?;
        let (mut s_add, mut s_mod, mut s_del) = (Vec::new(), Vec::new(), Vec::new());
        for sid in ids {
            match (
                before.get(sid).filter(|s| s.alive),
                after.get(sid).filter(|s| s.alive),
            ) {
                (None, Some(_)) => s_add.push(sid),
                (Some(_), None) => s_del.push(sid),
                (Some(b), Some(a)) if b.version_hash != a.version_hash => s_mod.push(sid),
                _ => {}
            }
        }
        let mut cands: BTreeSet<ContainerId> = store
            .changed_containers_between(&parent.snapshot_id, &c.snapshot_id)
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        cands.extend(
            before
                .values()
                .chain(after.values())
                .map(|sv| sv.container_id.clone()),
        );
        let c_before = store
            .get_containers_in_snapshot(&parent.snapshot_id, &cands)
            .map_err(|e| e.to_string())?;
        let c_after = store
            .get_containers_in_snapshot(&c.snapshot_id, &cands)
            .map_err(|e| e.to_string())?;
        let (mut c_add, mut c_mod, mut c_del) = (Vec::new(), Vec::new(), Vec::new());
        for cid in &cands {
            match (c_before.get(cid), c_after.get(cid)) {
                (None, Some(_)) => c_add.push(cid),
                (Some(_), None) => c_del.push(cid),
                (Some(b), Some(a)) if b.container_hash != a.container_hash => c_mod.push(cid),
                _ => {}
            }
        }
        info["diff"] = json!({
            "base": parent.commit_id,
            "root": false,
            "symbols": {
                "added": capped(&s_add, limit),
                "modified": capped(&s_mod, limit),
                "deleted": capped(&s_del, limit),
            },
            "containers": {
                "added": capped(&c_add, limit),
                "modified": capped(&c_mod, limit),
                "deleted": capped(&c_del, limit),
            },
        });
        Ok(info)
    }

    pub(crate) fn handle_inspect_tool(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        req: &ToolRequest,
        ref_name: &str,
    ) -> Result<Value, String> {
        match req.tool.as_str() {
            "head" => Self::resolve_commit(store, ref_name).map(|c| {
                let resolved_from = if store.get_ref(ref_name).is_ok() {
                    "ref"
                } else if c.commit_id == ref_name {
                    "commit"
                } else {
                    "git_sha"
                };
                json!({
                    "ref": ref_name,
                    "resolved_from": resolved_from,
                    "commit_id": c.commit_id,
                    "snapshot_id": c.snapshot_id,
                    "agent_id": c.agent_id,
                    "parents": c.parents,
                })
            }),

            "list_containers" => Self::head_snapshot_id(store, ref_name).and_then(|snap_id| {
                let prefix = req
                    .params
                    .get("prefix")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let paths_only = req
                    .params
                    .get("paths_only")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let compact = req
                    .params
                    .get("compact")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mut ctrs = store
                    .list_containers_in_snapshot(&snap_id, prefix)
                    .map_err(|e| e.to_string())?;
                let inventory = req.params["inventory"] == true;
                let total = ctrs.len();
                if let Some(limit) = req.params["limit"].as_u64() {
                    ctrs.truncate(usize_param(limit));
                }
                let returned = ctrs.len();
                let mut result = if paths_only {
                    let paths: Vec<String> = ctrs.into_iter().map(|c| c.path_meta).collect();
                    json!({ "containers": paths })
                } else if compact {
                    let lines: Vec<String> = ctrs
                        .into_iter()
                        .map(|c| {
                            format!("{} ({}, {})", c.path_meta, c.container_id, c.members.len())
                        })
                        .collect();
                    json!({ "containers": lines })
                } else {
                    let items: Vec<Value> = ctrs
                        .into_iter()
                        .map(|c| {
                            let mut item = json!({
                                "container_id": c.container_id,
                                "path": c.path_meta,
                                "language": c.language,
                                "member_count": c.members.len(),
                            });
                            if inventory {
                                sgp::add_inventory_stats(store, adapter, &snap_id, &c, &mut item)?;
                            }
                            Ok(item)
                        })
                        .collect::<Result<_, String>>()?;
                    json!({ "containers": items })
                };
                if returned < total || inventory {
                    result["returned"] = json!(returned);
                    result["total"] = json!(total);
                    result["truncated"] = json!(returned < total);
                }
                Ok(result)
            }),

            "log_commits" => {
                let limit = usize_param(
                    req.params
                        .get("limit")
                        .and_then(Value::as_u64)
                        .unwrap_or(20),
                );
                Self::resolve_commit(store, ref_name)
                    .and_then(|head| Self::log_commits(store, head, limit))
            }

            "commit_info" => {
                let target = str_param(&req.params, "commit_id").unwrap_or(ref_name);
                let limit = usize_param(
                    req.params
                        .get("limit")
                        .and_then(Value::as_u64)
                        .unwrap_or(200),
                );
                Self::resolve_commit(store, target)
                    .and_then(|c| Self::commit_info(store, &c, limit))
            }

            "gc_sweep" => {
                let reclaimed = store.gc_sweep();
                let mut reply = json!({
                    "reclaimed_snapshots": reclaimed,
                    "active_txs": self.commit_engine.active_tx_count(),
                    "staged_writes": self.commit_engine.total_staged_writes(),
                });
                // #231: a process that opted in (`sace-server serve`) also reaps the orphaned
                // scratch / Cargo target dirs of dead processes under its temp dir.
                if let Some(scratch) = &self.scratch_gc {
                    let now = std::time::UNIX_EPOCH
                        + std::time::Duration::from_millis(self.clock.0.now_ms());
                    reply["scratch"] = scratch.sweep(now).to_json();
                }
                Ok(reply)
            }

            other => Err(format!("unknown inspect tool: {other}")),
        }
    }
}

/// Hard ceiling on decoded symbols for `count_results` scans (bounds memory/decompression).
pub(super) const MAX_COUNT_SCAN: usize = 500;

/// Hard ceiling on a single `search_symbols` / `grep_graph` response limit.
pub(super) const MAX_RESULT_LIMIT: usize = 2_000;

pub(super) fn member_positions_with_tx(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    snap_id: &str,
    tx: Option<&TxHandle>,
    ctr: &Container,
    sids: &BTreeSet<&str>,
) -> Result<BTreeMap<SymbolId, (usize, usize)>, String> {
    let members = crate::replace::live_members(store, snap_id, tx, ctr)?;
    let edited = tx.is_some_and(|t| tx_reads::tx_edits_container(t, &ctr.container_id));
    let all_imported = !edited
        && tx_reads::imported_lines(ctr, &members)
            .is_some_and(|git| sids.iter().all(|sid| git.contains_key(*sid)));
    let exact = if all_imported {
        None
    } else {
        tx_reads::project_members(store, adapter, snap_id, tx, ctr, &members)
            .ok()
            .map(|proj| SgpServer::projected_lines(&proj))
    };
    let exact = tx_reads::location_lines(ctr, &members, exact, edited);
    let mut fallback_line = 1usize;
    if !ctr.external_imports.is_empty() {
        fallback_line += ctr.external_imports.len() + 1;
    }
    let mut out = BTreeMap::new();
    for (i, sv) in members.iter().enumerate() {
        if sids.contains(sv.symbol_id.as_str()) {
            let line = exact.get(&sv.symbol_id).copied().unwrap_or(fallback_line);
            out.insert(sv.symbol_id.clone(), (i, line));
        }
        fallback_line += sv.body.lines().count().max(1) + 1;
    }
    Ok(out)
}

pub(super) fn hit_locations_with_tx(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    snap_id: &str,
    tx: Option<&TxHandle>,
    hits: &[&SymbolVersion],
) -> Result<BTreeMap<SymbolId, HitLocation>, String> {
    let mut by_ctr: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for sv in hits {
        by_ctr
            .entry(sv.container_id.as_str())
            .or_default()
            .insert(sv.symbol_id.as_str());
    }
    let ctrs = if let Some(tx) = tx {
        let mut map = BTreeMap::new();
        for cid in by_ctr.keys() {
            if let Some(ctr) = SgpServer::staged_container(store, tx, cid)? {
                map.insert((*cid).to_owned(), ctr);
            }
        }
        map
    } else {
        SgpServer::containers_of(
            store,
            snap_id,
            hits.iter().map(|sv| sv.container_id.clone()),
        )?
    };
    let mut out = BTreeMap::new();
    for (cid, sids) in by_ctr {
        let Some(ctr) = ctrs.get(cid) else { continue };
        let pos = member_positions_with_tx(store, adapter, snap_id, tx, ctr, &sids)?;
        for sid in sids {
            out.insert(
                sid.to_string(),
                (ctr.path_meta.clone(), pos.get(sid).copied()),
            );
        }
    }
    Ok(out)
}

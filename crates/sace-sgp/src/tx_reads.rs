//! `tx_id` reads: `read_symbol` / `read_container` / `callers` over an OPEN transaction's
//! `tx.base + staged` overlay, so an agent can inspect its own staged writes, creates, deletes
//! and import edits before committing. The overlay is built in memory and never stored: reads
//! without `tx_id` (`main`, a commit id, ...) can never observe uncommitted writes.

use crate::callers_trace::{
    call_site, callers_coverage, callers_depth, expanded_hops, expanded_unresolved,
    member_caller_json, trace_callers,
};
use crate::graph_audit::{PackageScope, find_unresolved_member_callers, target_member_signature};
use crate::{SgpServer, str_param, to_json, tx_param};
use sace_engine::{CommitEngine, LanguageAdapter, MemberIndex, ObjectStore, TxHandle};
use sace_model::{Container, ContainerId, Snapshot, SymbolId, SymbolVersion};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Record `sid` for stale-contract tracking unless it is the tx's OWN staged write (an
/// uncommitted version no other agent can change under it).
fn note_read(tx: &TxHandle, reads: &mut BTreeSet<SymbolId>, sid: &str) {
    if !tx.writes.contains_key(sid) {
        reads.insert(sid.to_string());
    }
}

/// `(member_index, source_line)` of `sid` among the live `members` (projection order) of `ctr`,
/// preferring exact 1-based lines from the adapter's projected symbol map.
fn position_of(
    ctr: &Container,
    members: &[&SymbolVersion],
    sid: &str,
    exact_lines: Option<&BTreeMap<SymbolId, usize>>,
) -> Option<(usize, usize)> {
    let mut fallback_line = 1usize;
    if !ctr.external_imports.is_empty() {
        fallback_line += ctr.external_imports.len() + 1;
    }
    for (i, sv) in members.iter().enumerate() {
        if sv.symbol_id == sid {
            let line = exact_lines
                .and_then(|m| m.get(sid).copied())
                .unwrap_or(fallback_line);
            return Some((i, line));
        }
        fallback_line += sv.body.lines().count().max(1) + 1;
    }
    None
}

/// Exact 1-based Git declaration lines (`SymbolVersion::source_line`) of `ctr`'s live `members`,
/// only while the container is still exactly as imported: no SACE commit bumped its `order_ver`
/// or any live member's `sym_ver`. `None` once it was edited there, so callers fall back to the
/// adapter's projected-file lines. Members without a `source_line` are absent from the map.
pub(crate) fn imported_lines<'a>(
    ctr: &Container,
    members: impl IntoIterator<Item = &'a SymbolVersion>,
) -> Option<BTreeMap<SymbolId, usize>> {
    if ctr.order_ver > 0 {
        return None;
    }
    let mut out = BTreeMap::new();
    for sv in members {
        if sv.sym_ver > 0 {
            return None;
        }
        if let Some(line) = sv.source_line.filter(|l| *l > 0) {
            out.insert(sv.symbol_id.clone(), usize::try_from(line).ok()?);
        }
    }
    Some(out)
}

/// Whether open `tx` stages anything that moves container `cid`'s projected lines: a symbol
/// written into it, an order change (create / move / delete), or a container create, imports
/// update or delete.
pub(crate) fn tx_edits_container(tx: &TxHandle, cid: &str) -> bool {
    tx.order_touched.contains(cid)
        || tx.container_writes.contains_key(cid)
        || tx.deleted_containers.contains(cid)
        || tx.writes.values().any(|sv| sv.container_id == cid)
}

/// The `source_line` map of `ctr`'s live `members`: the exact Git declaration line of every member
/// that has one while the container is untouched since import (and not `edited_in_tx`), else the
/// exact line in the adapter's `projected` file.
pub(crate) fn location_lines<'a>(
    ctr: &Container,
    members: impl IntoIterator<Item = &'a SymbolVersion>,
    projected: Option<BTreeMap<SymbolId, usize>>,
    edited_in_tx: bool,
) -> BTreeMap<SymbolId, usize> {
    let mut lines = projected.unwrap_or_default();
    if !edited_in_tx && let Some(git) = imported_lines(ctr, members) {
        lines.extend(git);
    }
    lines
}

pub(crate) fn dependency_records(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    ids: &BTreeSet<SymbolId>,
) -> Result<BTreeMap<SymbolId, SymbolVersion>, String> {
    let unstaged = ids
        .iter()
        .filter(|id| !tx.writes.contains_key(*id))
        .cloned()
        .collect();
    let mut records = store
        .get_symbols_in_snapshot(&tx.base_snapshot_id, &unstaged)
        .map_err(|e| e.to_string())?;
    records.extend(
        ids.iter()
            .filter_map(|id| tx.writes.get(id).map(|sv| (id.clone(), sv.clone()))),
    );
    Ok(records)
}

/// Project the members of a single container with only their direct inputs. This mirrors
/// the engine's projection slice without first loading or indexing a transitive closure.
pub(crate) fn project_members<'a>(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    snapshot_id: &str,
    tx: Option<&TxHandle>,
    ctr: &Container,
    members: impl IntoIterator<Item = &'a SymbolVersion>,
) -> Result<sace_model::ProjectedContainer, String> {
    let mut symbols: BTreeMap<_, _> = members
        .into_iter()
        .map(|sv| (sv.symbol_id.clone(), sv.clone()))
        .collect();
    let extra: BTreeSet<SymbolId> = symbols
        .values()
        .flat_map(|sv| {
            sv.refs
                .iter()
                .map(|edge| edge.to.clone())
                .chain(sv.parent_id.clone())
        })
        .filter(|id| !symbols.contains_key(id))
        .collect();
    let unstaged = extra
        .iter()
        .filter(|id| tx.is_none_or(|tx| !tx.writes.contains_key(*id)))
        .cloned()
        .collect();
    symbols.extend(
        store
            .get_symbols_in_snapshot(snapshot_id, &unstaged)
            .map_err(|e| e.to_string())?,
    );
    if let Some(tx) = tx {
        symbols.extend(
            extra
                .iter()
                .filter_map(|id| tx.writes.get(id).map(|sv| (id.clone(), sv.clone()))),
        );
        symbols.retain(|_, sv| !tx.deleted_containers.contains(&sv.container_id));
    }
    let dep_ctrs = ctr
        .dep_order
        .iter()
        .map(|entry| &entry.container_id)
        .chain(symbols.values().map(|sv| &sv.container_id))
        .filter(|cid| **cid != ctr.container_id)
        .cloned()
        .collect::<BTreeSet<_>>();
    let mut containers = store
        .get_containers_in_snapshot(snapshot_id, &dep_ctrs)
        .map_err(|e| e.to_string())?;
    if let Some(tx) = tx {
        containers.extend(
            dep_ctrs
                .iter()
                .filter_map(|id| tx.container_writes.get(id).map(|c| (id.clone(), c.clone()))),
        );
        containers.retain(|cid, _| !tx.deleted_containers.contains(cid));
    }
    containers.insert(ctr.container_id.clone(), ctr.clone());
    let mut projection = Snapshot {
        snapshot_id: snapshot_id.to_string(),
        containers,
        symbols,
    };
    if tx.is_some() {
        projection.compute_id();
    }
    adapter.project_container(&projection, &ctr.container_id)
}

impl SgpServer {
    /// `read_symbol` / `read_container` / `callers` called WITH `tx_id`: answered from the open
    /// tx's `tx.base + staged` overlay (mutually exclusive with `ref`). Every result carries
    /// `tx_id` and the tx's `base_commit`.
    pub(crate) fn read_in_tx(
        &self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tool: &str,
        params: &Value,
        reads: &mut BTreeSet<SymbolId>,
    ) -> Result<Value, String> {
        if params.get("ref").is_some_and(|r| !r.is_null()) {
            return Err(format!(
                "`{tool}`: `tx_id` and `ref` are mutually exclusive (a tx reads its own base + staged overlay)"
            ));
        }
        let tx_id = tx_param(params);
        let tx = self
            .commit_engine
            .active_tx(tx_id)
            .ok_or_else(|| format!("tx not found: {tx_id}"))?;
        let mut out = match tool {
            "read_symbol" => Self::tx_read_symbol(store, adapter, tx, params, reads),
            "read_symbols" => Self::tx_read_symbols(store, adapter, tx, params, reads),
            "read_neighborhood" => crate::read_neighborhood::read_neighborhood(
                store,
                &tx.base_snapshot_id,
                Some(tx),
                params,
                reads,
            ),
            "read_container" => Self::read_container_targets(params, |target| {
                Self::tx_read_container(store, adapter, tx, target, reads)
            }),
            "callers" => Self::tx_callers(store, adapter, tx, params, reads),
            "grep_graph" => crate::server_tools::grep::grep_graph_in_tx(store, adapter, tx, params),
            "search_symbols" => {
                // @sace-calls search_symbols_in_tx
                self.search_symbols_in_tx(store, adapter, tx, params)
            }
            other => Err(format!("`{other}` does not accept tx_id")),
        }?;
        if let Value::Object(o) = &mut out {
            o.insert("tx_id".into(), json!(tx_id));
            o.insert("base_commit".into(), json!(tx.base_commit));
        }
        Ok(out)
    }

    /// `tx.base + staged` restricted to the requested containers and their live members.
    pub(crate) fn tx_overlay(
        store: &dyn ObjectStore,
        tx: &TxHandle,
        seeds: &BTreeSet<ContainerId>,
    ) -> Result<Snapshot, String> {
        CommitEngine::tx_overlay_containers(store, tx, seeds).map_err(|e| e.to_string())
    }

    /// `read_symbol(tx_id)`: the STAGED version (`symbol not found` when tombstoned in the tx),
    /// `staged` = written in the tx, and the container's staged `path` / `external_imports` /
    /// outline.
    fn tx_read_symbol(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx: &TxHandle,
        params: &Value,
        reads: &mut BTreeSet<SymbolId>,
    ) -> Result<Value, String> {
        let sid = str_param(params, "symbol_id").unwrap_or_default();
        let cid = match tx.writes.get(sid) {
            Some(sv) => sv.container_id.clone(),
            None => {
                store
                    .get_symbol_in_snapshot(&tx.base_snapshot_id, sid)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("symbol not found: {sid}"))?
                    .container_id
            }
        };
        let snap = Self::tx_overlay(store, tx, &BTreeSet::from([cid]))?;
        let sv = snap
            .symbols
            .get(sid)
            .filter(|s| s.alive)
            .ok_or_else(|| format!("symbol not found: {sid} (deleted in tx {})", tx.tx_id))?;
        let ctr = snap.containers.get(&sv.container_id).ok_or_else(|| {
            format!(
                "symbol not found: {sid} (container `{}` deleted in tx {})",
                sv.container_id, tx.tx_id
            )
        })?;
        let opts = crate::read_symbols::ReadSymbolOpts::from_params(params);
        note_read(tx, reads, sid);
        let dep_ids = sv.resolved_deps();
        for d in &dep_ids {
            note_read(tx, reads, d);
        }
        let index = MemberIndex::new(&snap);
        let members = index.live(&sv.container_id);
        let edited = tx_edits_container(tx, &ctr.container_id);
        let has_imported_line = !edited
            && imported_lines(ctr, members.iter().copied()).is_some_and(|m| m.contains_key(sid));
        let projected = if has_imported_line {
            None
        } else {
            project_members(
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
        let lines = location_lines(ctr, members.iter().copied(), projected, edited);
        let pos = position_of(ctr, members, sid, Some(&lines));
        let mut out = serde_json::Map::new();
        out.insert(
            "symbol".into(),
            crate::read_symbols::slim_symbol_value(sv, opts.include_metadata),
        );
        out.insert("staged".into(), json!(tx.writes.contains_key(sid)));
        out.insert(
            "container_staged".into(),
            json!(tx.container_writes.contains_key(&sv.container_id)),
        );
        out.insert("path".into(), json!(ctr.path_meta));
        out.insert("member_index".into(), json!(pos.map(|p| p.0)));
        out.insert("source_line".into(), json!(pos.map(|p| p.1)));
        if opts.include_imports {
            out.insert("container_imports".into(), json!(ctr.external_imports));
        }
        if opts.include_deps {
            let missing: BTreeSet<SymbolId> = dep_ids
                .iter()
                .filter(|d| !snap.symbols.contains_key(*d))
                .cloned()
                .collect();
            let base_deps = dependency_records(store, tx, &missing)?;
            let deps: Vec<Value> = dep_ids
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
        if opts.include_outline {
            let outline: Vec<Value> = index
                .live(&sv.container_id)
                .iter()
                .filter(|other| other.symbol_id != sv.symbol_id)
                .map(|other| {
                    json!({
                        "symbol_id": other.symbol_id,
                        "display_name": other.display_name,
                        "contract": other.contract.surface,
                        "staged": tx.writes.contains_key(&other.symbol_id),
                    })
                })
                .collect();
            out.insert("container_outline".into(), json!(outline));
        }
        Ok(Value::Object(out))
    }

    /// `read_container(tx_id)`: the STAGED container (staged `external_imports`, created and
    /// modified members, deleted members omitted; `container not found` when deleted in the tx).
    fn tx_read_container(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx: &TxHandle,
        params: &Value,
        reads: &mut BTreeSet<SymbolId>,
    ) -> Result<Value, String> {
        let bodies = params
            .get("bodies")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let cid = Self::resolve_container_param(store, tx, params)?;
        if tx.deleted_containers.contains(&cid) {
            return Err(format!(
                "container not found: {cid} (deleted in tx {})",
                tx.tx_id
            ));
        }
        let snap = Self::tx_overlay(store, tx, &BTreeSet::from([cid.clone()]))?;
        let ctr = snap
            .containers
            .get(&cid)
            .ok_or_else(|| format!("container not found: {cid}"))?;
        let index = MemberIndex::new(&snap);
        let members = index.live(&cid);
        for sv in members {
            note_read(tx, reads, &sv.symbol_id);
        }
        let staged_symbols: Vec<&SymbolId> = members
            .iter()
            .filter(|sv| tx.writes.contains_key(&sv.symbol_id))
            .map(|sv| &sv.symbol_id)
            .collect();
        let deleted_in_tx: Vec<&SymbolId> = tx
            .writes
            .values()
            .filter(|sv| !sv.alive && sv.container_id == cid)
            .map(|sv| &sv.symbol_id)
            .collect();
        let created_in_tx = tx.container_bases.get(&cid).is_some_and(Option::is_none);
        let imports_staged = tx.container_writes.contains_key(&cid);
        let staged = imports_staged || !staged_symbols.is_empty() || !deleted_in_tx.is_empty();
        let mut out = if bodies {
            to_json(project_members(
                store,
                adapter,
                &tx.base_snapshot_id,
                Some(tx),
                ctr,
                members.iter().copied(),
            )?)?
        } else {
            let outline: Vec<Value> = members
                .iter()
                .map(|sv| {
                    json!({
                        "symbol_id": sv.symbol_id,
                        "name": sv.display_name,
                        "namespace": sv.namespace,
                        "kind": sv.kind,
                        "contract": sv.contract.surface,
                        "staged": tx.writes.contains_key(&sv.symbol_id),
                    })
                })
                .collect();
            json!({ "outline": outline })
        };
        if let Value::Object(o) = &mut out {
            o.insert("container_id".into(), json!(cid));
            o.insert("path".into(), json!(ctr.path_meta));
            o.insert("language".into(), json!(ctr.language));
            o.insert("external_imports".into(), json!(ctr.external_imports));
            o.insert("staged".into(), json!(staged));
            o.insert("created_in_tx".into(), json!(created_in_tx));
            o.insert("container_staged".into(), json!(imports_staged));
            o.insert("staged_symbols".into(), json!(staged_symbols));
            o.insert("deleted_in_tx".into(), json!(deleted_in_tx));
        }
        Ok(out)
    }

    fn tx_callers(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx: &TxHandle,
        params: &Value,
        reads: &mut BTreeSet<SymbolId>,
    ) -> Result<Value, String> {
        let depth = callers_depth(params)?;
        let base = &tx.base_snapshot_id;
        let sid = crate::sgp::resolve_caller_name(store, base, Some(tx), params)?;
        let (traced, truncated) = trace_callers(&sid, depth, |callee| {
            let at_base = store
                .reverse_callers_in_snapshot(base, callee)
                .map_err(|e| e.to_string())?;
            let base_syms = store
                .get_symbols_in_snapshot(base, &at_base)
                .map_err(|e| e.to_string())?;
            let mut found: BTreeMap<&SymbolId, &SymbolVersion> = BTreeMap::new();
            for (id, sv) in &base_syms {
                found.insert(id, tx.writes.get(id).unwrap_or(sv));
            }
            for (id, sv) in &tx.writes {
                found.insert(id, sv);
            }
            found.retain(|_, sv| sv.alive && Self::references(sv, callee));
            Ok(found.into_values().cloned().collect())
        })?;
        let target = match tx.writes.get(&sid) {
            Some(sv) => Some(sv.clone()),
            None => store
                .get_symbol_in_snapshot(base, &sid)
                .map_err(|e| e.to_string())?,
        };
        let mut seeds: BTreeSet<ContainerId> =
            traced.iter().map(|t| t.sv.container_id.clone()).collect();
        let raw_candidates =
            collect_tx_candidate_callers(store, adapter, tx, target.as_ref(), &traced, &mut seeds)?;
        let snap = Self::tx_overlay(store, tx, &seeds)?;
        let index = MemberIndex::new(&snap);
        let mut exact_by_ctr: BTreeMap<ContainerId, BTreeMap<SymbolId, usize>> = BTreeMap::new();
        for cid in &seeds {
            let Some(ctr) = snap.containers.get(cid) else {
                continue;
            };
            let projected = project_members(
                store,
                adapter,
                base,
                Some(tx),
                ctr,
                index.live(cid).iter().copied(),
            )
            .ok()
            .map(|proj| Self::projected_lines(&proj));
            exact_by_ctr.insert(
                cid.clone(),
                location_lines(
                    ctr,
                    index.live(cid).iter().copied(),
                    projected,
                    tx_edits_container(tx, cid),
                ),
            );
        }
        let mut names: BTreeMap<&str, &str> = BTreeMap::new();
        if let Some(t) = &target {
            names.insert(&t.symbol_id, &t.display_name);
        }
        for t in &traced {
            names.insert(&t.sv.symbol_id, &t.sv.display_name);
        }
        let list: Vec<Value> = traced.iter().map(|t| {
            let sv = &t.sv;
            note_read(tx, reads, &sv.symbol_id);
            let ctr = snap.containers.get(&sv.container_id);
            let line = ctr.and_then(|c| position_of(c, index.live(&sv.container_id), &sv.symbol_id, exact_by_ctr.get(&sv.container_id))).map(|p| p.1);
            let via_name = names.get(t.via.as_str()).copied().unwrap_or_default();
            json!({
                "symbol_id": sv.symbol_id, "name": sv.display_name, "container_id": sv.container_id,
                "path": ctr.map(|c| c.path_meta.clone()), "source_line": line,
                "edge_kinds": Self::edge_kinds(sv, &t.via), "contract": sv.contract.surface,
                "staged": tx.writes.contains_key(&sv.symbol_id), "hop": t.hop, "via": t.via,
                "call_path": t.call_path, "call_site": call_site(sv, via_name, line),
            })
        }).collect();
        let method_name = target
            .as_ref()
            .and_then(target_member_signature)
            .map(|(m, _)| m)
            .or_else(|| target.as_ref().map(|sv| sv.display_name.as_str()))
            .unwrap_or_default();
        let candidate_list: Vec<Value> = raw_candidates
            .iter()
            .map(|cand| {
                let sv = &cand.sv;
                note_read(tx, reads, &sv.symbol_id);
                let ctr = snap.containers.get(&sv.container_id);
                let line = ctr
                    .and_then(|c| {
                        position_of(
                            c,
                            index.live(&sv.container_id),
                            &sv.symbol_id,
                            exact_by_ctr.get(&sv.container_id),
                        )
                    })
                    .map(|p| p.1);
                member_caller_json(
                    cand,
                    &sid,
                    ctr.map(|c| c.path_meta.as_str()),
                    line,
                    &call_site(sv, method_name, line),
                    false,
                )
            })
            .collect();
        let target_name = target
            .as_ref()
            .map(|sv| sv.display_name.clone())
            .unwrap_or_default();
        let target_stats = store
            .unresolved_edge_stats_in_snapshot(base, &target_name)
            .map_err(|e| e.to_string())?;
        let expanded = expanded_hops(&traced, &sid, depth);
        let expanded_stats = expanded_unresolved(store, base, &expanded)?;
        Ok(json!({
            "symbol_id": sid, "depth": depth, "callers": list, "candidate_callers": candidate_list,
            "truncated": truncated, "target_staged": tx.writes.contains_key(&sid),
            "target_alive": target.as_ref().is_some_and(|sv| sv.alive),
            "coverage": callers_coverage(adapter, target.as_ref(), &expanded, target_stats, expanded_stats, depth, "tx.base + staged (unresolved counts at the tx base snapshot)"),
        }))
    }
}

/// Session key of a detached read's scratch cursor: never a real session id (the HTTP
/// transport mints UUIDs; the leading NUL cannot appear in one).
const DETACHED_READ_SESSION: &str = "\u{0}sace-detached-read";

/// Detached (lock-free) reads, issue #81: a host such as `sace-server` runs tx-free read-only
/// tool calls on reusable READER servers over pooled read connections, outside the stateful
/// server's lock. Each session's stale-contract [`sace_engine::WarningCursor`] is owned by the
/// host and attached to whichever server runs that session's next stateful call, so warning
/// delivery is identical on both paths.
impl SgpServer {
    /// Run one tool call on THIS (reader) server against `store`, with an empty scratch cursor.
    /// Returns the response with NO warnings, plus the symbols the call returned: the read set
    /// [`Self::piggyback_warnings`] records in the caller's real session cursor.
    pub fn handle_detached_read(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tool: &str,
        params: &Value,
    ) -> (crate::ToolResponse, BTreeSet<SymbolId>) {
        let (response, reads, _) =
            self.handle_detached_read_with_observations(store, adapter, tool, params);
        (response, reads)
    }

    /// Detached read plus the returned snapshot observations for the hosted SGP session.
    pub fn handle_detached_read_with_observations(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tool: &str,
        params: &Value,
    ) -> (
        crate::ToolResponse,
        BTreeSet<SymbolId>,
        Option<crate::sgp_session::SessionCursor>,
    ) {
        self.sessions.remove(DETACHED_READ_SESSION);
        let request = crate::ToolRequest {
            session_id: DETACHED_READ_SESSION.to_string(),
            tool: tool.to_string(),
            params: params.clone(),
        };
        let mut response = self.handle(store, adapter, &request);
        // A fresh cursor records exactly the call's returned reads (nothing was stale yet).
        let mut observed = self.sessions.remove(DETACHED_READ_SESSION);
        let reads = observed
            .as_ref()
            .map(|cursor| cursor.warnings.recorded().keys().cloned().collect())
            .unwrap_or_default();
        if let Some(cursor) = observed.as_mut() {
            // The reply's warnings are dropped below: the session cursor this scratch one is
            // merged into delivers its `sibling_additions` / `branch_additions` instead (#184/#196).
            cursor
                .warnings
                .unreport_sibling_additions(&response.warnings.sibling_additions);
            cursor
                .warnings
                .unreport_branch_additions(std::mem::take(&mut response.warnings.branch_additions));
        }
        response.warnings = sace_engine::WarningDelivery::default();
        (response, reads, observed)
    }

    /// The stale-contract warnings `cursor` piggybacks on a call with `params` that returned
    /// `reads`: exactly the epilogue every [`Self::handle`] call runs (against `params.ref`,
    /// default `main`), and it advances `cursor` the same way.
    pub fn piggyback_warnings(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        cursor: &mut crate::sgp_session::SessionCursor,
        params: &Value,
        reads: &BTreeSet<SymbolId>,
    ) -> sace_engine::WarningDelivery {
        let ref_name = str_param(params, "ref").unwrap_or("main");
        Self::head_snapshot_id(store, ref_name)
            .map(|snap_id| {
                cursor.on_tool_call_store_for_ref(store, adapter, ref_name, &snap_id, reads)
            })
            .unwrap_or_default()
    }

    /// Detach `session_id`'s stale-contract cursor (`None`: the session has none here).
    pub fn take_warning_cursor(
        &mut self,
        session_id: &str,
    ) -> Option<crate::sgp_session::SessionCursor> {
        self.sessions.remove(session_id)
    }

    /// Attach `cursor` as `session_id`'s stale-contract cursor, replacing any it had.
    pub fn put_warning_cursor(
        &mut self,
        session_id: &str,
        cursor: crate::sgp_session::SessionCursor,
    ) {
        self.sessions.insert(session_id.to_string(), cursor);
    }

    /// Detached tx-scoped calls (issue #64): give this READER server a copy of a tx the stateful
    /// server owns (and pins), so a tx-scoped read or staging call runs here, over pooled read
    /// connections and outside the stateful server's lock. No pin is taken or released. Always
    /// hand it back with [`Self::release_detached_tx`] before the reader serves anything else.
    pub fn adopt_detached_tx(&mut self, tx: TxHandle) {
        let _replaced = self.commit_engine.adopt_detached_tx(tx);
    }

    /// Take back a [`Self::adopt_detached_tx`] copy (with whatever a staging call staged on it).
    pub fn release_detached_tx(&mut self, tx_id: u64) -> Option<TxHandle> {
        self.commit_engine.release_detached_tx(tx_id)
    }

    /// Install `tx` (a detached copy staged off-lock) over the STILL OPEN tx of the same id and
    /// base on this (stateful) server. `Err` when that tx is gone (aborted or reaped meanwhile):
    /// nothing is changed then.
    pub fn restore_detached_tx(&mut self, tx: TxHandle) -> Result<(), String> {
        self.commit_engine.restore_tx(tx).map_err(|e| e.to_string())
    }
}

fn collect_tx_candidate_callers(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    target: Option<&SymbolVersion>,
    traced: &[crate::callers_trace::TracedCaller],
    seeds: &mut BTreeSet<ContainerId>,
) -> Result<Vec<crate::graph_audit::CandidateCaller>, String> {
    let Some(t) = target else {
        return Ok(Vec::new());
    };
    seeds.insert(t.container_id.clone());
    let mut confirmed_ids: BTreeSet<SymbolId> =
        traced.iter().map(|c| c.sv.symbol_id.clone()).collect();
    confirmed_ids.insert(t.symbol_id.clone());
    let mut overlay = SgpServer::tx_overlay(store, tx, seeds)?;
    for (id, sv) in &tx.writes {
        overlay.symbols.insert(id.clone(), sv.clone());
    }
    let target_path = overlay
        .containers
        .get(&t.container_id)
        .map(|c| c.path_meta.as_str());
    let mut pkg_scope = PackageScope::default();
    let candidates = find_unresolved_member_callers(
        store,
        adapter,
        &tx.base_snapshot_id,
        Some(&overlay),
        t,
        target_path,
        &confirmed_ids,
        &mut pkg_scope,
    )?;
    for cand in &candidates {
        seeds.insert(cand.sv.container_id.clone());
    }
    Ok(candidates)
}

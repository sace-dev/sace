//! `graph_health` and `list_unresolved` (issue #39): graph completeness audit over the store's
//! indexed tallies ([`ObjectStore::edge_tallies_in_snapshot`]), ranked + classified unresolved
//! edges with candidate repo targets, observed-runtime / directive-declared caller enrichment for
//! `callers`, and the commit-time unresolved-edge ratchet configuration.

use crate::{SgpServer, str_param, to_json, usize_param};
use sace_engine::graph_audit::{
    UnresolvedEdge, classify_unresolved, declaration_covers, declared_callers, runtime_callers,
    symbol_declared_targets, tail_identifier,
};
use sace_engine::{GraphHealth, ObjectStore, UnresolvedRatchet};
use sace_model::{EdgeKind, SymbolId, SymbolVersion};
use sace_store_sqlite::dep_index::{DepFilter, DepSearchMode};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Environment variable selecting the unresolved-edge ratchet (`off` | `downward` | `strict`) of
/// every [`SgpServer`] (and so of `sace-sgp` and `sace-server`). Unset or invalid: `off`.
pub const RATCHET_ENV: &str = "SACE_UNRESOLVED_RATCHET";

/// Provenance tags of a non-static `callers` entry.
pub(crate) const OBSERVED: &str = "observed_runtime";

pub(crate) const DECLARED: &str = "directive";

/// The ratchet selected by [`RATCHET_ENV`] (`off` when unset or unparseable).
pub fn ratchet_from_env() -> UnresolvedRatchet {
    std::env::var(RATCHET_ENV)
        .ok()
        .and_then(|raw| UnresolvedRatchet::parse(&raw))
        .unwrap_or_default()
}

impl SgpServer {
    /// Commit every tx begun from now on under the unresolved-edge ratchet `mode`.
    #[must_use]
    pub fn with_unresolved_ratchet(mut self, mode: UnresolvedRatchet) -> Self {
        self.commit_engine.set_unresolved_ratchet(mode);
        self
    }

    /// `tools/list` entries of `graph_health` / `list_unresolved`, plus `run_tests`'s
    /// `record_runtime_edges` flag.
    pub(crate) fn extend_graph_audit_schemas(tools: &mut Value) {
        let Value::Array(all) = tools else { return };
        for tool in all.iter_mut() {
            if tool.get("name").and_then(Value::as_str) == Some("run_tests")
                && let Some(props) = tool
                    .pointer_mut("/inputSchema/properties")
                    .and_then(Value::as_object_mut)
            {
                props.insert(
                    "record_runtime_edges".into(),
                    json!({ "type": "boolean", "description": "No tx_id: record traced Python caller -> callee calls (sys.setprofile) as ObservedRuntime edges for callers / find_impacted_tests. Default false" }),
                );
            }
        }
        all.push(json!({
            "name": "graph_health",
            "description": "Graph completeness audit of a ref: resolved / (resolved + unresolved) edges overall, per language and per directory; edge counts by kind; top unresolved-edge containers (hotspots). Served from HEAD indexes",
            "inputSchema": { "type": "object", "properties": {
                "ref": { "type": "string", "description": "Ref name or commit id (default main)" },
                "top": { "type": "integer", "description": "Hotspots to return (default 10)" }
            } }
        }));
        all.push(json!({
            "name": "list_unresolved",
            "description": "Unresolved edges ranked by how many symbols share the name, each classified external_dependency | dynamic_dispatch | untyped_or_missing_annotation | likely_broken (with reason), whether an @sace-dynamic / @sace-calls directive declares it, and same-name candidate symbols",
            "inputSchema": { "type": "object", "properties": {
                "ref": { "type": "string" },
                "path_prefix": { "type": "string" },
                "language": { "type": "string" },
                "category": { "type": "string", "enum": ["external_dependency", "dynamic_dispatch", "untyped_or_missing_annotation", "likely_broken"] },
                "limit": { "type": "integer", "description": "Default 50, max 1000" },
                "include_deps": { "type": "boolean", "description": "Cross-check against the lockfile dependency index (may build it). Default false" }
            } }
        }));
    }

    /// `graph_health`.
    pub(crate) fn graph_health_tool(
        store: &dyn ObjectStore,
        params: &Value,
        ref_name: &str,
    ) -> Result<Value, String> {
        let snap_id = Self::head_snapshot_id(store, ref_name)?;
        let top = params
            .get("top")
            .and_then(Value::as_u64)
            .map_or(10, usize_param);
        let tallies = store
            .edge_tallies_in_snapshot(&snap_id)
            .map_err(|e| e.to_string())?;
        let observed = store.runtime_edge_count().map_err(|e| e.to_string())?;
        let health = GraphHealth::from_tallies(&tallies, observed, top);
        let mut out = to_json(health)?;
        if let Value::Object(o) = &mut out {
            o.insert("snapshot_id".into(), json!(snap_id));
            o.insert(
                "note".into(),
                json!("adapters that never report unresolved edges score 1.0; adapter_marker_edges (md/html/sql bookkeeping keys) are excluded from every score"),
            );
        }
        Ok(out)
    }

    /// `list_unresolved`.
    pub(crate) fn list_unresolved_tool(
        &mut self,
        store: &dyn ObjectStore,
        params: &Value,
        ref_name: &str,
    ) -> Result<Value, String> {
        /// Default / maximum page size.
        const DEFAULT_LIMIT: usize = 50;
        const MAX_LIMIT: usize = 1000;
        let snap_id = Self::head_snapshot_id(store, ref_name)?;
        let prefix = str_param(params, "path_prefix").unwrap_or_default();
        let language = str_param(params, "language").map(str::to_ascii_lowercase);
        let category = str_param(params, "category");
        let limit = params
            .get("limit")
            .and_then(Value::as_u64)
            .map_or(DEFAULT_LIMIT, usize_param)
            .clamp(1, MAX_LIMIT);
        let include_deps = params
            .get("include_deps")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let rows: Vec<UnresolvedEdge> = store
            .unresolved_edges_in_snapshot(&snap_id, prefix)
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|r| {
                language
                    .as_deref()
                    .is_none_or(|l| r.language.to_ascii_lowercase() == l)
            })
            .collect();
        let mut freq: BTreeMap<&str, usize> = BTreeMap::new();
        for r in &rows {
            *freq.entry(r.to_name.as_str()).or_default() += 1;
        }
        let mut ranked: Vec<&UnresolvedEdge> = rows.iter().collect();
        ranked.sort_by(|a, b| {
            freq[b.to_name.as_str()]
                .cmp(&freq[a.to_name.as_str()])
                .then_with(|| a.cmp(b))
        });

        let mut sources: BTreeMap<SymbolId, Option<SymbolVersion>> = BTreeMap::new();
        let mut candidates: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        let mut externals: BTreeMap<String, Option<bool>> = BTreeMap::new();
        let mut by_category: BTreeMap<&'static str, usize> = BTreeMap::new();
        let mut out = Vec::new();
        for r in ranked {
            if out.len() >= limit {
                break;
            }
            if !sources.contains_key(&r.from_id) {
                let sv = store
                    .get_symbol_in_snapshot(&snap_id, &r.from_id)
                    .map_err(|e| e.to_string())?;
                sources.insert(r.from_id.clone(), sv);
            }
            let declared = sources
                .get(&r.from_id)
                .and_then(Option::as_ref)
                .is_some_and(|sv| {
                    symbol_declared_targets(sv)
                        .iter()
                        .any(|d| declaration_covers(d, &r.to_name))
                });
            let tail = tail_identifier(&r.to_name).to_string();
            if !candidates.contains_key(&tail) {
                let found = Self::name_candidates(store, &snap_id, &tail)?;
                candidates.insert(tail.clone(), found);
            }
            let external = if include_deps {
                if !externals.contains_key(&tail) {
                    let known = self.dep_name_known(store, &tail)?;
                    externals.insert(tail.clone(), known);
                }
                externals.get(&tail).copied().flatten()
            } else {
                None
            };
            let cands = candidates.get(&tail).cloned().unwrap_or_default();
            let (cat, reason) = classify_unresolved(&r.to_name, declared, external, cands.len());
            let cat_name = Self::category_name(cat);
            if category.is_some_and(|c| c != cat_name) {
                continue;
            }
            *by_category.entry(cat_name).or_default() += 1;
            out.push(json!({
                "from_symbol_id": r.from_id,
                "from_name": r.from_name,
                "path": r.path,
                "language": r.language,
                "to_name": r.to_name,
                "occurrences": freq[r.to_name.as_str()],
                "category": cat_name,
                "reason": reason,
                "declared": declared,
                "candidates": cands,
            }));
        }
        Ok(json!({
            "snapshot_id": snap_id,
            "total_unresolved": rows.len(),
            "returned": out.len(),
            "returned_by_category": by_category,
            "unresolved": out,
        }))
    }

    /// Up to [`MAX_CANDIDATES`] live repo symbols named exactly `name`.
    fn name_candidates(
        store: &dyn ObjectStore,
        snap_id: &str,
        name: &str,
    ) -> Result<Vec<Value>, String> {
        /// Repo candidates reported per unresolved edge.
        const MAX_CANDIDATES: usize = 5;
        if name.is_empty() {
            return Ok(Vec::new());
        }
        let hits: Vec<SymbolVersion> = store
            .search_symbols_in_snapshot(snap_id, name, 200)
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|sv| sv.alive && sv.display_name == name)
            .take(MAX_CANDIDATES)
            .collect();
        let ctrs = store
            .get_containers_in_snapshot(
                snap_id,
                &hits.iter().map(|sv| sv.container_id.clone()).collect(),
            )
            .map_err(|e| e.to_string())?;
        Ok(hits
            .iter()
            .map(|sv| {
                json!({
                    "symbol_id": sv.symbol_id,
                    "name": sv.display_name,
                    "kind": sv.kind,
                    "path": ctrs.get(&sv.container_id).map(|c| c.path_meta.clone()),
                })
            })
            .collect())
    }

    /// `Some(true)` when the lockfile dependency index has a symbol named exactly `name`,
    /// `Some(false)` when it has none, `None` without an index.
    fn dep_name_known(
        &mut self,
        store: &dyn ObjectStore,
        name: &str,
    ) -> Result<Option<bool>, String> {
        if name.is_empty() {
            return Ok(None);
        }
        self.with_dep_index(store, |idx, _| {
            let Some(idx) = idx else { return Ok(None) };
            let filter = DepFilter {
                limit: 50,
                ..DepFilter::default()
            };
            let hits = idx
                .search(name, DepSearchMode::Exact, &filter)
                .map_err(|e| e.to_string())?;
            Ok(Some(hits.iter().any(|h| h.symbol.display_name == name)))
        })
    }

    /// Non-static callers of `target_id`: observed at runtime and/or declared by an
    /// `@sace-calls` / `@sace-dynamic` directive, with their provenance tags.
    pub(crate) fn observed_callers(
        store: &dyn ObjectStore,
        snap_id: &str,
        target_id: &str,
    ) -> Result<BTreeMap<SymbolId, BTreeSet<&'static str>>, String> {
        let mut out: BTreeMap<SymbolId, BTreeSet<&'static str>> = BTreeMap::new();
        for id in runtime_callers(store, snap_id, target_id).map_err(|e| e.to_string())? {
            out.entry(id).or_default().insert(OBSERVED);
        }
        if let Some(target) = store
            .get_symbol_in_snapshot(snap_id, target_id)
            .map_err(|e| e.to_string())?
        {
            for id in declared_callers(store, snap_id, &target).map_err(|e| e.to_string())? {
                out.entry(id).or_default().insert(DECLARED);
            }
        }
        Ok(out)
    }

    /// `callers` edge kinds: the static ones, plus `ObservedRuntime` for an observed caller and
    /// `Calls` for a directive-declared one.
    pub(crate) fn caller_edge_kinds(
        caller: &SymbolVersion,
        target: &str,
        extra: Option<&BTreeSet<&'static str>>,
    ) -> Vec<Value> {
        let mut kinds = Self::edge_kinds(caller, target);
        let mut add = |kind: EdgeKind| {
            let v = json!(kind);
            if !kinds.contains(&v) {
                kinds.push(v);
            }
        };
        if let Some(extra) = extra {
            if extra.contains(DECLARED) {
                add(EdgeKind::Calls);
            }
            if extra.contains(OBSERVED) {
                add(EdgeKind::ObservedRuntime);
            }
        }
        kinds
    }

    /// `callers` provenance: `static` when a resolved edge or parent link exists, plus any
    /// observed / declared tags.
    pub(crate) fn caller_provenance(
        caller: &SymbolVersion,
        target: &str,
        extra: Option<&BTreeSet<&'static str>>,
    ) -> Vec<&'static str> {
        let mut out = Vec::new();
        if Self::references(caller, target) {
            out.push("static");
        }
        out.extend(extra.into_iter().flatten().copied());
        out
    }

    /// Wire name of a [`sace_engine::UnresolvedCategory`].
    fn category_name(c: sace_engine::UnresolvedCategory) -> &'static str {
        match c {
            sace_engine::UnresolvedCategory::ExternalDependency => "external_dependency",
            sace_engine::UnresolvedCategory::DynamicDispatch => "dynamic_dispatch",
            sace_engine::UnresolvedCategory::UntypedOrMissingAnnotation => {
                "untyped_or_missing_annotation"
            }
            sace_engine::UnresolvedCategory::LikelyBroken => "likely_broken",
        }
    }
}

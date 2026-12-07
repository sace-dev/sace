//! `graph_health` and `list_unresolved` (issue #39): graph completeness audit over the store's
//! indexed tallies ([`ObjectStore::edge_tallies_in_snapshot`]), ranked + classified unresolved
//! edges with candidate repo targets, observed-runtime / directive-declared caller enrichment for
//! `callers`, and the commit-time unresolved-edge ratchet configuration.

use crate::{SgpServer, str_param, to_json, usize_param};
use sace_engine::graph_audit::{
    UnresolvedEdge, classify_unresolved, declaration_covers, runtime_callers,
    symbol_declared_targets, tail_identifier,
};
use sace_engine::{GraphHealth, LanguageAdapter, ObjectStore, UnresolvedRatchet};
use sace_model::{Container, ContainerId, EdgeKind, Snapshot, SymbolId, SymbolVersion};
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
    /// Load or reuse the snapshot's memoized `@sace-calls` / `@sace-dynamic` directive index.
    pub(crate) fn cached_directive_index(
        &self,
        store: &dyn ObjectStore,
        snap_id: &str,
    ) -> Result<sace_engine::graph_audit::DirectiveIndex, String> {
        if let Some(index) = self
            .directive_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(snap_id)
            .cloned()
        {
            return Ok(index);
        }
        let index = sace_engine::graph_audit::DirectiveIndex::load(store, snap_id)
            .map_err(|e| e.to_string())?;
        let mut cache = self
            .directive_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.len() >= 8 {
            cache.clear();
        }
        cache.insert(snap_id.to_owned(), index.clone());
        Ok(index)
    }
    /// Non-static callers of `target_id` using a pre-loaded [`DirectiveIndex`].
    pub(crate) fn observed_callers_with_index(
        store: &dyn ObjectStore,
        snap_id: &str,
        target_id: &str,
        directives: &sace_engine::graph_audit::DirectiveIndex,
    ) -> Result<BTreeMap<SymbolId, BTreeSet<&'static str>>, String> {
        let mut out: BTreeMap<SymbolId, BTreeSet<&'static str>> = BTreeMap::new();
        for id in runtime_callers(store, snap_id, target_id).map_err(|e| e.to_string())? {
            out.entry(id).or_default().insert(OBSERVED);
        }
        if let Some(target) = store
            .get_symbol_in_snapshot(snap_id, target_id)
            .map_err(|e| e.to_string())?
        {
            for id in directives.callers_of(&target) {
                out.entry(id).or_default().insert(DECLARED);
            }
        }
        Ok(out)
    }
}

/// Candidate caller matched via `EdgeKind::UnresolvedMemberCall` + package/arity compatibility.
#[derive(Debug, Clone)]
pub(crate) struct CandidateCaller {
    pub(crate) sv: SymbolVersion,
    pub(crate) edge_to: String,
    pub(crate) arity: Option<usize>,
}

#[derive(Debug, Clone, Default)]
struct PackageManifest {
    pkg_dir: String,
    name: Option<String>,
    deps: BTreeSet<String>,
}

/// Memoized `package.json` resolver for same-or-dependent package scoping.
#[derive(Debug, Default)]
pub(crate) struct PackageScope {
    manifests: BTreeMap<String, Option<PackageManifest>>,
    dir_owners: BTreeMap<String, Option<String>>,
}

/// Extract `(method_name, arity_range)` for a method or dot-qualified member symbol.
pub(crate) fn target_member_signature(
    target: &SymbolVersion,
) -> Option<(&str, Option<(usize, usize)>)> {
    if target.kind != "method" && !target.display_name.contains('.') {
        return None;
    }
    let method = target
        .display_name
        .rsplit('.')
        .next()
        .filter(|name| !name.is_empty())?;
    let arity = parse_contract_arity_range(&target.contract.surface);
    Some((method, arity))
}

fn is_optional_param(param: &str) -> bool {
    let bytes = param.as_bytes();
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut angle = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'=' && bytes.get(i + 1) == Some(&b'>') {
            i += 2;
            continue;
        }
        match bytes[i] {
            b'(' => paren += 1,
            b')' if paren > 0 => paren -= 1,
            b'[' => bracket += 1,
            b']' if bracket > 0 => bracket -= 1,
            b'{' => brace += 1,
            b'}' if brace > 0 => brace -= 1,
            b'<' => angle += 1,
            b'>' if angle > 0 => angle -= 1,
            b'?' | b'=' if paren == 0 && bracket == 0 && brace == 0 && angle == 0 => {
                return true;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// Parse `(min_arity, max_arity)` from a method contract surface signature.
pub(crate) fn parse_contract_arity_range(surface: &str) -> Option<(usize, usize)> {
    let bytes = surface.as_bytes();
    let mut i = 0;
    let mut lt_depth = 0usize;
    let mut open_idx = None;
    while i < bytes.len() {
        if bytes[i] == b'=' && bytes.get(i + 1) == Some(&b'>') {
            i += 2;
            continue;
        }
        match bytes[i] {
            b'<' => lt_depth += 1,
            b'>' if lt_depth > 0 => lt_depth -= 1,
            b'(' if lt_depth == 0 => {
                open_idx = Some(i + 1);
                break;
            }
            _ => {}
        }
        i += 1;
    }
    let start = open_idx?;
    let mut paren = 1usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut angle = 0usize;
    let mut pos = start;
    let mut params = Vec::new();
    let mut seg_start = start;
    while pos < bytes.len() {
        if bytes[pos] == b'=' && bytes.get(pos + 1) == Some(&b'>') {
            pos += 2;
            continue;
        }
        match bytes[pos] {
            b'(' => paren += 1,
            b')' => {
                paren -= 1;
                if paren == 0 {
                    params.push(&surface[seg_start..pos]);
                    break;
                }
            }
            b'[' => bracket += 1,
            b']' if bracket > 0 => bracket -= 1,
            b'{' => brace += 1,
            b'}' if brace > 0 => brace -= 1,
            b'<' => angle += 1,
            b'>' if angle > 0 => angle -= 1,
            b',' if paren == 1 && bracket == 0 && brace == 0 && angle == 0 => {
                params.push(&surface[seg_start..pos]);
                seg_start = pos + 1;
            }
            _ => {}
        }
        pos += 1;
    }
    if paren != 0 {
        return None;
    }
    let mut min_arity = 0usize;
    let mut max_arity = 0usize;
    for raw in params {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("...") {
            max_arity = usize::MAX;
            continue;
        }
        if is_optional_param(trimmed) {
            max_arity = max_arity.saturating_add(1);
        } else {
            min_arity += 1;
            max_arity = max_arity.saturating_add(1);
        }
    }
    Some((min_arity, max_arity))
}

/// Whether a call arity fits `target_arity` (if both bounds are known).
pub(crate) fn arity_compatible(
    target_arity: Option<(usize, usize)>,
    call_arity: Option<usize>,
) -> bool {
    match (target_arity, call_arity) {
        (Some((min, max)), Some(arity)) => arity >= min && arity <= max,
        _ => true,
    }
}

/// Context shared across candidate confirmation probes on committed `main`.
pub(crate) struct LspConfirmContext<'a> {
    pub(crate) store: &'a dyn ObjectStore,
    pub(crate) adapter: &'a dyn LanguageAdapter,
    pub(crate) snap_id: &'a str,
    pub(crate) repo_root: Option<&'a std::path::Path>,
    pub(crate) target: &'a SymbolVersion,
    pub(crate) target_path: Option<&'a str>,
    pub(crate) target_range: Option<(usize, usize)>,
}

/// Result of confirming `UnresolvedMemberCall` candidates on `main` via LSP.
#[derive(Debug, Default)]
pub(crate) struct LspConfirmedSplit {
    pub(crate) confirmed: Vec<CandidateCaller>,
    pub(crate) candidates: Vec<CandidateCaller>,
}

pub(crate) fn lookup_container_and_members(
    store: &dyn ObjectStore,
    snap_id: &str,
    tx_overlay: Option<&Snapshot>,
    path: &str,
) -> Result<Option<(Container, Vec<SymbolVersion>)>, String> {
    if let Some(overlay) = tx_overlay
        && let Some(ctr) = overlay.containers.values().find(|c| c.path_meta == path)
    {
        let mut missing = BTreeSet::new();
        for sid in &ctr.members {
            if !overlay.symbols.contains_key(sid) {
                missing.insert(sid.clone());
            }
        }
        let base_syms = if missing.is_empty() {
            BTreeMap::new()
        } else {
            store
                .get_symbols_in_snapshot(snap_id, &missing)
                .map_err(|e| e.to_string())?
        };
        let mut members: Vec<SymbolVersion> = ctr
            .members
            .iter()
            .filter_map(|sid| {
                overlay
                    .symbols
                    .get(sid)
                    .or_else(|| base_syms.get(sid))
                    .cloned()
            })
            .filter(|sv| sv.alive)
            .collect();
        members.sort_by_key(|sv| sv.order_rank);
        return Ok(Some((ctr.clone(), members)));
    }
    let Some(cid) = store
        .find_container_by_path_in_snapshot(snap_id, path)
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let cids = BTreeSet::from([cid.clone()]);
    let ctrs = store
        .get_containers_in_snapshot(snap_id, &cids)
        .map_err(|e| e.to_string())?;
    let Some(ctr) = ctrs.get(&cid).cloned() else {
        return Ok(None);
    };
    let mut members: Vec<SymbolVersion> = store
        .container_members_in_snapshot(snap_id, &cid)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|sv| {
            tx_overlay
                .and_then(|ov| ov.symbols.get(&sv.symbol_id))
                .cloned()
                .unwrap_or(sv)
        })
        .filter(|sv| sv.alive)
        .collect();
    members.sort_by_key(|sv| sv.order_rank);
    Ok(Some((ctr, members)))
}

pub(crate) fn load_container_text(
    adapter: &dyn LanguageAdapter,
    ctr: &Container,
    members: &[SymbolVersion],
) -> String {
    let mut mini = Snapshot::default();
    let mut updated_ctr = ctr.clone();
    updated_ctr.members = members.iter().map(|sv| sv.symbol_id.clone()).collect();
    mini.containers
        .insert(ctr.container_id.clone(), updated_ctr);
    for sv in members {
        mini.symbols.insert(sv.symbol_id.clone(), sv.clone());
    }
    if let Ok(proj) = adapter.project_container(&mini, &ctr.container_id)
        && let Some(text) = proj.files.get(&ctr.path_meta)
    {
        return text.clone();
    }
    members
        .iter()
        .map(|sv| sv.body.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_manifest_json(pkg_dir: String, text: &str) -> Option<PackageManifest> {
    let val: Value = serde_json::from_str(text).ok()?;
    let obj = val.as_object()?;
    let name = obj.get("name").and_then(Value::as_str).map(str::to_owned);
    let mut deps = BTreeSet::new();
    for field in [
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ] {
        if let Some(map) = obj.get(field).and_then(Value::as_object) {
            deps.extend(map.keys().cloned());
        }
    }
    Some(PackageManifest {
        pkg_dir,
        name,
        deps,
    })
}

impl PackageScope {
    fn load_manifest(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        snap_id: &str,
        tx_overlay: Option<&Snapshot>,
        pkg_dir: &str,
    ) -> Result<Option<PackageManifest>, String> {
        let pkg_path = if pkg_dir.is_empty() {
            "package.json".to_owned()
        } else {
            format!("{pkg_dir}/package.json")
        };
        if let Some(cached) = self.manifests.get(&pkg_path) {
            return Ok(cached.clone());
        }
        let manifest = match lookup_container_and_members(store, snap_id, tx_overlay, &pkg_path)? {
            Some((ctr, members)) => {
                let text = load_container_text(adapter, &ctr, &members);
                parse_manifest_json(pkg_dir.to_owned(), &text)
            }
            None => None,
        };
        self.manifests.insert(pkg_path, manifest.clone());
        Ok(manifest)
    }

    fn owning_package(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        snap_id: &str,
        tx_overlay: Option<&Snapshot>,
        container_path: &str,
    ) -> Result<Option<PackageManifest>, String> {
        let normalized = container_path.replace('\\', "/");
        let start_dir = normalized.rsplit_once('/').map_or("", |(d, _)| d);
        if let Some(cached_dir) = self.dir_owners.get(start_dir).cloned() {
            return match cached_dir {
                Some(dir) => self.load_manifest(store, adapter, snap_id, tx_overlay, &dir),
                None => Ok(None),
            };
        }
        let mut cur = start_dir;
        loop {
            if let Some(manifest) = self.load_manifest(store, adapter, snap_id, tx_overlay, cur)? {
                self.dir_owners
                    .insert(start_dir.to_owned(), Some(manifest.pkg_dir.clone()));
                return Ok(Some(manifest));
            }
            if cur.is_empty() {
                break;
            }
            cur = cur.rsplit_once('/').map_or("", |(parent, _)| parent);
        }
        self.dir_owners.insert(start_dir.to_owned(), None);
        Ok(None)
    }

    /// True when `target_path` has no owning `package.json`, OR `caller_path` belongs to the
    /// same package or a package declaring a dependency on `target_path`'s package.
    pub(crate) fn is_compatible(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        snap_id: &str,
        tx_overlay: Option<&Snapshot>,
        target_path: Option<&str>,
        caller_path: Option<&str>,
    ) -> Result<bool, String> {
        let Some(target_path) = target_path else {
            return Ok(true);
        };
        let Some(target_pkg) =
            self.owning_package(store, adapter, snap_id, tx_overlay, target_path)?
        else {
            return Ok(true);
        };
        let Some(caller_path) = caller_path else {
            return Ok(false);
        };
        let Some(caller_pkg) =
            self.owning_package(store, adapter, snap_id, tx_overlay, caller_path)?
        else {
            return Ok(false);
        };
        Ok(caller_pkg.pkg_dir == target_pkg.pkg_dir
            || target_pkg
                .name
                .as_deref()
                .is_some_and(|name| caller_pkg.deps.contains(name)))
    }
}

/// Indexed lookup for `EdgeKind::UnresolvedMemberCall` edges matching `target` by
/// method name, compatible arity, and same-or-dependent package.
#[expect(
    clippy::too_many_arguments,
    reason = "indexed lookup shares caller-resolved snapshot, overlay, target, and package cache"
)]
pub(crate) fn find_unresolved_member_callers(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    snap_id: &str,
    tx_overlay: Option<&Snapshot>,
    target: &SymbolVersion,
    target_path: Option<&str>,
    already_confirmed: &BTreeSet<SymbolId>,
    pkg_scope: &mut PackageScope,
) -> Result<Vec<CandidateCaller>, String> {
    let Some((method, arity_range)) = target_member_signature(target) else {
        return Ok(Vec::new());
    };
    let (min_a, max_a) = match arity_range {
        Some((min, max)) => (
            min,
            if max == usize::MAX {
                min.saturating_add(16)
            } else {
                max.min(min.saturating_add(32))
            },
        ),
        None => (0, 16),
    };
    let mut ids = BTreeSet::new();
    for arity in min_a..=max_a {
        let key = format!("{method}/{arity}");
        ids.extend(
            store
                .reverse_callers_in_snapshot(snap_id, &key)
                .map_err(|e| e.to_string())?,
        );
    }
    ids.extend(
        store
            .reverse_callers_in_snapshot(snap_id, method)
            .map_err(|e| e.to_string())?,
    );
    let mut syms: BTreeMap<SymbolId, SymbolVersion> = if ids.is_empty() {
        BTreeMap::new()
    } else {
        store
            .get_symbols_in_snapshot(snap_id, &ids)
            .map_err(|e| e.to_string())?
    };
    if let Some(overlay) = tx_overlay {
        for (sid, sv) in &overlay.symbols {
            if !sv.alive {
                syms.remove(sid);
            } else if syms.contains_key(sid)
                || sv.refs.iter().any(|edge| {
                    edge.kind == EdgeKind::UnresolvedMemberCall
                        && edge
                            .decode_unresolved_member_call()
                            .is_some_and(|(m, a)| m == method && arity_compatible(arity_range, a))
                })
            {
                syms.insert(sid.clone(), sv.clone());
            }
        }
    }
    let mut missing_cids: BTreeSet<ContainerId> = BTreeSet::new();
    let mut matched = Vec::new();
    for sv in syms.into_values() {
        if !sv.alive
            || sv.symbol_id == target.symbol_id
            || already_confirmed.contains(&sv.symbol_id)
        {
            continue;
        }
        let Some((edge_to, call_arity)) = sv.refs.iter().find_map(|edge| {
            if edge.kind != EdgeKind::UnresolvedMemberCall {
                return None;
            }
            let (m, a) = edge.decode_unresolved_member_call()?;
            (m == method && arity_compatible(arity_range, a)).then(|| (edge.to.clone(), a))
        }) else {
            continue;
        };
        if tx_overlay.is_none_or(|ov| !ov.containers.contains_key(&sv.container_id)) {
            missing_cids.insert(sv.container_id.clone());
        }
        matched.push(CandidateCaller {
            sv,
            edge_to,
            arity: call_arity,
        });
    }
    let base_ctrs = if missing_cids.is_empty() {
        BTreeMap::new()
    } else {
        store
            .get_containers_in_snapshot(snap_id, &missing_cids)
            .map_err(|e| e.to_string())?
    };
    let mut out = Vec::new();
    for cand in matched {
        let caller_path = tx_overlay
            .and_then(|ov| ov.containers.get(&cand.sv.container_id))
            .or_else(|| base_ctrs.get(&cand.sv.container_id))
            .map(|c| c.path_meta.as_str());
        if pkg_scope.is_compatible(
            store,
            adapter,
            snap_id,
            tx_overlay,
            target_path,
            caller_path,
        )? {
            out.push(cand);
        }
    }
    Ok(out)
}

pub(crate) fn first_member_call_position(
    body: &str,
    source_line_1_based: usize,
    method: &str,
) -> Vec<(usize, usize)> {
    const MAX_SITES_PER_CALLER: usize = 8;
    let ident_char = |ch: char| ch.is_alphanumeric() || ch == '_' || ch == '$';
    let mut sites = Vec::new();
    for (idx, line) in body.lines().enumerate() {
        for (dot_at, _) in line.match_indices('.') {
            let after_dot = &line[dot_at + 1..];
            let ws_len = after_dot
                .find(|ch: char| !ch.is_whitespace())
                .unwrap_or(after_dot.len());
            let rest = &after_dot[ws_len..];
            if !rest.starts_with(method) {
                continue;
            }
            let after_method = &rest[method.len()..];
            if after_method.chars().next().is_some_and(ident_char) {
                continue;
            }
            let trimmed_after = after_method.trim_start();
            if !trimmed_after.starts_with('(') && !trimmed_after.starts_with('<') {
                continue;
            }
            let ident_byte = dot_at + 1 + ws_len;
            let col = line[..ident_byte].encode_utf16().count();
            sites.push((source_line_1_based + idx, col));
            if sites.len() >= MAX_SITES_PER_CALLER {
                return sites;
            }
        }
    }
    sites
}

pub(crate) fn resolves_to_other_method(
    ctx: &LspConfirmContext<'_>,
    def_path: &str,
    def_line: usize,
) -> Result<bool, String> {
    let Some((ctr, members)) =
        lookup_container_and_members(ctx.store, ctx.snap_id, None, def_path)?
    else {
        return Ok(false);
    };
    let refs: Vec<&SymbolVersion> = members.iter().collect();
    let locs = SgpServer::hit_locations(ctx.store, ctx.adapter, ctx.snap_id, &refs)?;
    for member in &members {
        let Some(start) = locs.get(&member.symbol_id).and_then(|l| l.1).map(|p| p.1) else {
            continue;
        };
        let end = start + member.body.lines().count().max(1) - 1;
        if def_line >= start && def_line <= end {
            if member.symbol_id == ctx.target.symbol_id {
                return Ok(false);
            }
            if member.kind != "method" && member.kind != "function" {
                return Ok(false);
            }
            if ctx.target.refs.iter().any(|e| e.to == member.symbol_id) {
                return Ok(false);
            }
            if let Some(pid) = &ctx.target.parent_id
                && let Some(parent) = ctx
                    .store
                    .get_symbol_in_snapshot(ctx.snap_id, pid)
                    .map_err(|e| e.to_string())?
                && (parent.refs.iter().any(|e| e.to == member.symbol_id)
                    || member
                        .parent_id
                        .as_ref()
                        .is_some_and(|mp| parent.refs.iter().any(|e| &e.to == mp)))
            {
                return Ok(false);
            }
            let _ = &ctr;
            return Ok(true);
        }
    }
    Ok(false)
}

/// When TS 7 LSP on `main` is available, promote confirmed candidates into `callers` and
/// discard candidates whose every matching member call resolves exclusively to another
/// unrelated class's method.
#[expect(
    clippy::type_complexity,
    reason = "matches SgpServer::hit_locations map value type"
)]
pub(crate) fn confirm_candidates_with_lsp(
    ctx: &LspConfirmContext<'_>,
    candidates: Vec<CandidateCaller>,
    cand_locs: &BTreeMap<SymbolId, (String, Option<(usize, usize)>)>,
) -> Result<LspConfirmedSplit, String> {
    crate::callers_trace::confirm_candidates_with_lsp_checked(ctx, candidates, cand_locs)
}

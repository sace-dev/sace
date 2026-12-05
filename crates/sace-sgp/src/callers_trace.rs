//! Honest `callers` coverage and bounded multi-hop caller tracing (issue #61).
//!
//! `callers` lists RESOLVED (indexed + bridged) edges only. Its `coverage.status` says how far
//! that static answer can be trusted for the target's language: `incomplete` (an unresolved
//! edge names the target), `partial_dynamic` (dynamic / indirect dispatch the index cannot
//! observe), `static_complete` (statically typed, no unresolved edge names the target),
//! `unknown` (the adapter reports no unresolved edges at all) or `target_not_found`. `depth`
//! (1..=5) walks callers of callers breadth-first, cycle-safe, each caller carrying its `hop`
//! and `call_path`; every expanded hop's language and unresolved-name matches count too.

use crate::SgpServer;
use sace_engine::{LanguageAdapter, ObjectStore, SoundnessMode};
use sace_model::{SymbolId, SymbolVersion};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// `depth` parameter of `callers` (default 1; `Err` unless an integer in `1..=5`).
pub(crate) fn callers_depth(params: &Value) -> Result<usize, String> {
    /// Largest accepted `depth`.
    const MAX_CALLERS_DEPTH: usize = 5;
    match params.get("depth") {
        None | Some(Value::Null) => Ok(1),
        Some(v) => v
            .as_u64()
            .and_then(|d| usize::try_from(d).ok())
            .filter(|d| (1..=MAX_CALLERS_DEPTH).contains(d))
            .ok_or_else(|| {
                format!("`depth` must be an integer in 1..={MAX_CALLERS_DEPTH} (default 1)")
            }),
    }
}

/// One traced caller: `sv` references `via` (the target at hop 1, a hop-`n-1` caller beyond);
/// `call_path` runs from `sv` down to the target.
#[derive(Debug, Clone)]
pub(crate) struct TracedCaller {
    pub(crate) sv: SymbolVersion,
    pub(crate) hop: usize,
    pub(crate) via: SymbolId,
    pub(crate) call_path: Vec<SymbolId>,
}

/// Breadth-first, cycle-safe caller trace of `target` up to `depth` hops. `direct(f)` returns
/// the live direct callers of `f`. Hop 1 is exactly `direct(target)` (a self-recursive target
/// lists itself, as `callers` always did); deeper hops skip the target and every symbol already
/// listed, so cycles terminate. Returns `(callers, truncated)`.
pub(crate) fn trace_callers<F>(
    target: &str,
    depth: usize,
    mut direct: F,
) -> Result<(Vec<TracedCaller>, bool), String>
where
    F: FnMut(&str) -> Result<Vec<SymbolVersion>, String>,
{
    /// Most callers one trace returns (`truncated: true` beyond it).
    const MAX_TRACED_CALLERS: usize = 1000;
    let mut out: Vec<TracedCaller> = Vec::new();
    let mut seen: BTreeSet<SymbolId> = BTreeSet::new();
    let mut frontier: Vec<(SymbolId, Vec<SymbolId>)> =
        vec![(target.to_string(), vec![target.to_string()])];
    for hop in 1..=depth.max(1) {
        let mut next: Vec<(SymbolId, Vec<SymbolId>)> = Vec::new();
        for (callee, path) in &frontier {
            for sv in direct(callee)? {
                if hop > 1 && (sv.symbol_id == target || seen.contains(&sv.symbol_id)) {
                    continue;
                }
                if !seen.insert(sv.symbol_id.clone()) {
                    continue;
                }
                if out.len() >= MAX_TRACED_CALLERS {
                    return Ok((out, true));
                }
                let mut call_path = Vec::with_capacity(path.len() + 1);
                call_path.push(sv.symbol_id.clone());
                call_path.extend(path.iter().cloned());
                if sv.symbol_id != target {
                    next.push((sv.symbol_id.clone(), call_path.clone()));
                }
                out.push(TracedCaller {
                    sv,
                    hop,
                    via: callee.clone(),
                    call_path,
                });
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
    Ok((out, false))
}

/// The first line of `caller`'s body naming `callee_name` (`{line, file_line, text}`, `line`
/// 1-based in the body, `file_line` from the caller's `source_line`), or `null`.
pub(crate) fn call_site(
    caller: &SymbolVersion,
    callee_name: &str,
    source_line: Option<usize>,
) -> Value {
    let ident = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    caller
        .body
        .lines()
        .enumerate()
        .find(|(_, line)| {
            // `callee_name` as a whole identifier (not inside a longer `_` / `$` / alnum run).
            !callee_name.is_empty()
                && line.match_indices(callee_name).any(|(at, _)| {
                    let before = line[..at].chars().next_back();
                    let after = line[at + callee_name.len()..].chars().next();
                    !before.is_some_and(ident) && !after.is_some_and(ident)
                })
        })
        .map_or(Value::Null, |(i, line)| {
            json!({
                "line": i + 1,
                "file_line": source_line.map(|s| s + i),
                "text": line.trim(),
            })
        })
}

/// The expanded hops of a trace: callers whose own callers were walked (`hop < depth`, the
/// target excluded). Their languages and unresolved-name matches bound the trace's coverage.
pub(crate) fn expanded_hops<'a>(
    traced: &'a [TracedCaller],
    target: &str,
    depth: usize,
) -> Vec<&'a SymbolVersion> {
    traced
        .iter()
        .filter(|t| t.hop < depth && t.sv.symbol_id != target)
        .map(|t| &t.sv)
        .collect()
}

/// Unresolved edges at `snap_id` naming any of the `expanded` hops (at most 64 distinct names;
/// `(matches, capped)`).
pub(crate) fn expanded_unresolved(
    store: &dyn ObjectStore,
    snap_id: &str,
    expanded: &[&SymbolVersion],
) -> Result<(usize, bool), String> {
    /// Most distinct expanded-hop names checked for unresolved edges.
    const MAX_EXPANDED_NAMES: usize = 64;
    let names: BTreeSet<&str> = expanded.iter().map(|sv| sv.display_name.as_str()).collect();
    let mut matching = 0;
    for name in names.iter().take(MAX_EXPANDED_NAMES) {
        matching += store
            .unresolved_edge_stats_in_snapshot(snap_id, name)
            .map_err(|e| e.to_string())?
            .1;
    }
    Ok((matching, names.len() > MAX_EXPANDED_NAMES))
}

/// `coverage` of a `callers` answer for `target` (`None`: not found) traced through `expanded`
/// hops. `unresolved` / `matching` count unresolved edges in the snapshot / naming the target;
/// `expanded_matching` those naming an expanded hop. `at` names the snapshot measured.
pub(crate) fn callers_coverage(
    adapter: &dyn LanguageAdapter,
    target: Option<&SymbolVersion>,
    expanded: &[&SymbolVersion],
    (unresolved, matching): (usize, usize),
    (expanded_matching, expanded_capped): (usize, bool),
    depth: usize,
    at: &str,
) -> Value {
    /// Languages whose calls may go through dynamic / indirect dispatch (duck typing, `any`,
    /// string-keyed dispatch, magic methods, runtime imports) no static index observes.
    const DYNAMIC_DISPATCH_LANGUAGES: [&str; 7] = [
        "python",
        "javascript",
        "typescript",
        "tsx",
        "jsx",
        "php",
        "ruby",
    ];
    let dynamic_dispatch = |lang: &str| DYNAMIC_DISPATCH_LANGUAGES.contains(&lang);
    // Languages served by `DynamicPartial` adapters (references matched by name / selector,
    // never type-checked; SFC templates are not fully typed) come from the adapter catalog.
    let partial = |lang: &str| {
        dynamic_dispatch(lang)
            || crate::adapter_catalog::soundness(lang) == SoundnessMode::DynamicPartial
            || (adapter.language() == lang
                && adapter.soundness_mode() == SoundnessMode::DynamicPartial)
    };
    let language = target.map(|sv| sv.language.as_str()).unwrap_or_default();
    let dynamic_hops: Vec<&SymbolId> = expanded
        .iter()
        .filter(|sv| partial(&sv.language))
        .map(|sv| &sv.symbol_id)
        .collect();
    let status = if target.is_none() {
        "target_not_found"
    } else if matching + expanded_matching > 0 {
        "incomplete"
    } else if partial(language) || !dynamic_hops.is_empty() {
        "partial_dynamic"
    } else if unresolved == 0 {
        "unknown"
    } else {
        "static_complete"
    };
    let note = match status {
        "target_not_found" => "no symbol with this id at the snapshot: nothing was traced".into(),
        "incomplete" => format!(
            "{} unresolved edge(s) name the target or an expanded caller: some dependents \
             reference them through an import or call the adapter could not resolve and are NOT \
             listed",
            matching + expanded_matching
        ),
        "partial_dynamic" if dynamic_dispatch(language) => format!(
            "`{language}` allows dynamic / indirect dispatch (duck typing, dynamic property or \
             method access, string-keyed handlers, runtime imports, framework wiring); those \
             call sites are invisible to the static index, so the list may be incomplete"
        ),
        "partial_dynamic" if partial(language) => format!(
            "`{language}` references are matched by name / selector by a DynamicPartial adapter, \
             never type-checked; runtime use (templates, generated code, string queries) is \
             not observed"
        ),
        "partial_dynamic" => "the target is statically typed, but the trace expands through \
             callers in dynamic-dispatch / DynamicPartial languages (dynamic_expanded_callers) \
             whose own callers may be invisible to the static index"
            .into(),
        "unknown" => "the adapter reports no unresolved edges in this snapshot, so missing \
             edges cannot be ruled out; the list covers resolved edges only"
            .into(),
        _ => "statically typed target (and expanded hops) with no unresolved edge naming them: \
             every statically resolvable reference is listed (reflection, FFI and unbridged \
             cross-process callers are still not observed)"
            .into(),
    };
    json!({
        "status": status,
        "target_language": language,
        "dynamic_dispatch": partial(language),
        "dynamic_expanded_callers": dynamic_hops,
        "unresolved_edges_in_snapshot": unresolved,
        "unresolved_matching_target_name": matching,
        "unresolved_matching_expanded_callers": expanded_matching,
        "expanded_names_capped": expanded_capped,
        "depth": depth,
        "scope": format!(
            "RESOLVED edges only (indexed in-language edges + bridged cross-language contract \
             edges) at {at}; unbridged runtime / dynamic dispatch is not observed; unresolved \
             counts cover the target name and the names of expanded callers (hop < depth)"
        ),
        "note": note,
    })
}

impl SgpServer {
    /// `callers` on a committed ref / commit id (see the module docs).
    pub(crate) fn callers_at_ref(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        params: &Value,
        ref_name: &str,
        reads: &mut BTreeSet<SymbolId>,
    ) -> Result<Value, String> {
        let depth = callers_depth(params)?;
        let snap_id = Self::head_snapshot_id(store, ref_name)?;
        let sid = crate::sgp::resolve_caller_name(store, &snap_id, None, params)?;
        // Observed-runtime / directive-declared callers per callee (`graph_audit.rs`, #39).
        let mut observed: BTreeMap<SymbolId, BTreeMap<SymbolId, BTreeSet<&'static str>>> =
            BTreeMap::new();
        let (traced, truncated) = trace_callers(&sid, depth, |callee| {
            let mut ids = store
                .reverse_callers_in_snapshot(&snap_id, callee)
                .map_err(|e| e.to_string())?;
            let extra = Self::observed_callers(store, &snap_id, callee)?;
            ids.extend(extra.keys().cloned());
            observed.insert(callee.to_string(), extra);
            let syms = store
                .get_symbols_in_snapshot(&snap_id, &ids)
                .map_err(|e| e.to_string())?;
            Ok(ids.iter().filter_map(|id| syms.get(id).cloned()).collect())
        })?;
        let target = store
            .get_symbol_in_snapshot(&snap_id, &sid)
            .map_err(|e| e.to_string())?;
        let mut names: BTreeMap<&str, &str> = BTreeMap::new();
        if let Some(t) = &target {
            names.insert(&t.symbol_id, &t.display_name);
        }
        for t in &traced {
            names.insert(&t.sv.symbol_id, &t.sv.display_name);
        }
        let refs: Vec<&SymbolVersion> = traced.iter().map(|t| &t.sv).collect();
        let locs = Self::hit_locations(store, adapter, &snap_id, &refs)?;
        let list: Vec<Value> = traced
            .iter()
            .map(|t| {
                reads.insert(t.sv.symbol_id.clone());
                let loc = locs.get(&t.sv.symbol_id);
                let line = loc.and_then(|l| l.1).map(|p| p.1);
                let via_name = names.get(t.via.as_str()).copied().unwrap_or_default();
                let extra = observed.get(&t.via).and_then(|m| m.get(&t.sv.symbol_id));
                json!({
                    "symbol_id": t.sv.symbol_id,
                    "name": t.sv.display_name,
                    "container_id": t.sv.container_id,
                    "path": loc.map(|l| l.0.clone()),
                    "source_line": line,
                    "edge_kinds": Self::caller_edge_kinds(&t.sv, &t.via, extra),
                    "provenance": Self::caller_provenance(&t.sv, &t.via, extra),
                    "contract": t.sv.contract.surface,
                    "hop": t.hop,
                    "via": t.via,
                    "call_path": t.call_path,
                    "call_site": call_site(&t.sv, via_name, line),
                })
            })
            .collect();
        let target_name = target
            .as_ref()
            .map(|sv| sv.display_name.clone())
            .unwrap_or_default();
        let target_stats = store
            .unresolved_edge_stats_in_snapshot(&snap_id, &target_name)
            .map_err(|e| e.to_string())?;
        let expanded = expanded_hops(&traced, &sid, depth);
        let expanded_stats = expanded_unresolved(store, &snap_id, &expanded)?;
        Ok(json!({
            "symbol_id": sid,
            "depth": depth,
            "callers": list,
            "truncated": truncated,
            "coverage": callers_coverage(
                adapter,
                target.as_ref(),
                &expanded,
                target_stats,
                expanded_stats,
                depth,
                "the requested ref",
            ),
        }))
    }
}

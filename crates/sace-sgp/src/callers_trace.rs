//! Honest `callers` coverage and bounded multi-hop caller tracing (issue #61).
//!
//! `callers` lists resolved index and bridge edges, plus compiler-confirmed callers when the
//! checkout is proven to match the requested snapshot. Its `coverage.status` says how far
//! that static answer can be trusted for the target's language: `incomplete` (an unresolved
//! edge names the target), `partial_dynamic` (dynamic / indirect dispatch the index cannot
//! observe), `static_complete` (statically typed, no unresolved edge names the target),
//! `unknown` (the adapter reports no unresolved edges at all) or `target_not_found`. `depth`
//! (1..=5) walks callers of callers breadth-first, cycle-safe, each caller carrying its `hop`
//! and `call_path`; every expanded hop's language and unresolved-name matches count too.

mod refs;

use self::refs::{FileView, append_reference_callers, blank_non_code, ident_offsets};
use crate::SgpServer;
use crate::graph_audit::{
    CandidateCaller, LspConfirmContext, PackageScope, confirm_candidates_with_lsp,
    find_unresolved_member_callers, first_member_call_position, target_member_signature,
};
use sace_engine::{LanguageAdapter, ObjectStore, SoundnessMode};
use sace_model::{Commit, EdgeKind, SymbolId, SymbolVersion};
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

/// The first line of `caller`'s code (else of its comments) naming `callee_name`
/// (`{line, file_line, text}`, `line` 1-based in the body), or `null`. `source_line` is the
/// caller's reported location: the declaration line of an untouched import, which sits below
/// the body's leading doc comment, else the line where the body starts.
pub(crate) fn call_site(
    caller: &SymbolVersion,
    callee_name: &str,
    source_line: Option<usize>,
) -> Value {
    // @sace-calls blank_non_code
    // @sace-calls ident_offsets
    let code = blank_non_code(&caller.body, char::len_utf8);
    let named = |text: &str| {
        text.lines()
            .position(|line| ident_offsets(line, callee_name).next().is_some())
    };
    let declared = caller.source_line.and_then(|l| usize::try_from(l).ok());
    let body_start = source_line.map(|line| {
        if caller.sym_ver == 0 && declared == Some(line) {
            let lead = code.lines().take_while(|l| l.trim().is_empty()).count();
            line.saturating_sub(lead)
        } else {
            line
        }
    });
    named(&code)
        .or_else(|| named(&caller.body))
        .and_then(|i| Some((i, caller.body.lines().nth(i)?)))
        .map_or(Value::Null, |(i, line)| {
            json!({
                "line": i + 1,
                "file_line": body_start.map(|s| s + i),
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
        &self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        params: &Value,
        ref_name: &str,
        reads: &mut BTreeSet<SymbolId>,
    ) -> Result<Value, String> {
        let depth = callers_depth(params)?;
        let commit = Self::resolve_commit(store, ref_name)?;
        let snap_id = commit.snapshot_id.as_str();
        let sid = crate::sgp::resolve_caller_name(store, snap_id, None, params)?;
        let directives = self.cached_directive_index(store, snap_id)?;
        let mut observed: BTreeMap<SymbolId, BTreeMap<SymbolId, BTreeSet<&'static str>>> =
            BTreeMap::new();
        let (traced, truncated) = trace_callers(&sid, depth, |callee| {
            let mut ids = store
                .reverse_callers_in_snapshot(snap_id, callee)
                .map_err(|e| e.to_string())?;
            let extra = Self::observed_callers_with_index(store, snap_id, callee, &directives)?;
            ids.extend(extra.keys().cloned());
            observed.insert(callee.to_string(), extra);
            let syms = store
                .get_symbols_in_snapshot(snap_id, &ids)
                .map_err(|e| e.to_string())?;
            Ok(ids.iter().filter_map(|id| syms.get(id).cloned()).collect())
        })?;
        let target = store
            .get_symbol_in_snapshot(snap_id, &sid)
            .map_err(|e| e.to_string())?;
        let mut names: BTreeMap<&str, &str> = BTreeMap::new();
        if let Some(t) = &target {
            names.insert(&t.symbol_id, &t.display_name);
        }
        for t in &traced {
            names.insert(&t.sv.symbol_id, &t.sv.display_name);
        }
        let refs: Vec<&SymbolVersion> = traced.iter().map(|t| &t.sv).collect();
        let locs = Self::hit_locations(store, adapter, snap_id, &refs)?;
        let mut list: Vec<Value> = traced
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
        let mut confirmed_ids: BTreeSet<SymbolId> =
            traced.iter().map(|t| t.sv.symbol_id.clone()).collect();
        confirmed_ids.insert(sid.clone());
        let checkout_verified = target.is_some()
            && self
                .repo_root
                .as_deref()
                .is_some_and(|root| verified_caller_checkout(root, store, &commit));
        let candidate_list = if let Some(t) = &target {
            append_ref_member_candidates(
                store,
                adapter,
                snap_id,
                self.repo_root.as_deref(),
                checkout_verified,
                t,
                &confirmed_ids,
                reads,
                &mut list,
            )?
        } else {
            Vec::new()
        };
        let target_name = target
            .as_ref()
            .map(|sv| sv.display_name.clone())
            .unwrap_or_default();
        let target_stats = store
            .unresolved_edge_stats_in_snapshot(snap_id, &target_name)
            .map_err(|e| e.to_string())?;
        let expanded = expanded_hops(&traced, &sid, depth);
        let expanded_stats = expanded_unresolved(store, snap_id, &expanded)?;
        let mut coverage = callers_coverage(
            adapter,
            target.as_ref(),
            &expanded,
            target_stats,
            expanded_stats,
            depth,
            "the requested ref",
        );
        if target
            .as_ref()
            .is_some_and(|target| target.language == "typescript")
        {
            coverage["compiler_checkout_verified"] = json!(checkout_verified);
            if !checkout_verified {
                coverage["compiler_note"] = json!(
                    "Compiler confirmation skipped because the checkout could not be verified \
                     against the requested snapshot. Callers may be missing from the graph."
                );
            }
        }
        Ok(json!({
            "symbol_id": sid,
            "depth": depth,
            "callers": list,
            "candidate_callers": candidate_list,
            "truncated": truncated,
            "coverage": coverage,
        }))
    }
}

fn verified_caller_checkout(
    root: &std::path::Path,
    store: &dyn ObjectStore,
    commit: &Commit,
) -> bool {
    let matches = |id: &str| {
        store.git_checkout_provenance(id).ok().flatten().is_some()
            && sace_git::checkout_matches_commit(root, store, id, None)
    };
    matches(&commit.commit_id)
        || SgpServer::resolve_commit(store, "main").is_ok_and(|main| {
            main.commit_id != commit.commit_id
                && main.snapshot_id == commit.snapshot_id
                && matches(&main.commit_id)
        })
}

/// Serialize a confirmed-by-LSP or unconfirmed `UnresolvedMemberCall` caller entry.
pub(crate) fn member_caller_json(
    cand: &CandidateCaller,
    target_id: &str,
    path: Option<&str>,
    line: Option<usize>,
    call_site: &Value,
    confirmed: bool,
) -> Value {
    let edge_kinds: Vec<Value> = cand
        .sv
        .refs
        .iter()
        .filter(|edge| edge.kind == EdgeKind::UnresolvedMemberCall && edge.to == cand.edge_to)
        .map(|edge| json!(edge.kind))
        .collect();
    let provenance = if confirmed {
        "lsp"
    } else {
        "unresolved_member_call"
    };
    let mut obj = json!({
        "symbol_id": cand.sv.symbol_id,
        "name": cand.sv.display_name,
        "container_id": cand.sv.container_id,
        "path": path,
        "source_line": line,
        "edge_kinds": edge_kinds,
        "provenance": [provenance],
        "contract": cand.sv.contract.surface,
        "hop": 1usize,
        "via": target_id,
        "call_path": [cand.sv.symbol_id, target_id],
        "call_site": call_site,
    });
    if !confirmed && let Value::Object(map) = &mut obj {
        map.insert("arity".into(), json!(cand.arity));
    }
    obj
}

#[expect(
    clippy::too_many_arguments,
    reason = "shares pre-resolved caller query context without re-fetching snapshot targets"
)]
fn append_ref_member_candidates(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    snap_id: &str,
    repo_root: Option<&std::path::Path>,
    use_lsp: bool,
    target: &SymbolVersion,
    confirmed_ids: &BTreeSet<SymbolId>,
    reads: &mut BTreeSet<SymbolId>,
    list: &mut Vec<Value>,
) -> Result<Vec<Value>, String> {
    let t_locs = SgpServer::hit_locations(store, adapter, snap_id, &[target])?;
    let t_loc = t_locs.get(&target.symbol_id);
    let target_path = t_loc.map(|l| l.0.as_str());
    // @sace-calls append_reference_callers
    // @sace-calls lines_of
    // @sace-calls load
    let mut ctx = LspConfirmContext {
        store,
        adapter,
        snap_id,
        repo_root,
        target,
        target_path,
        target_range: None,
    };
    let mut confirmed_ids = confirmed_ids.clone();
    if use_lsp {
        confirmed_ids.extend(append_reference_callers(&ctx, reads, list)?);
    }
    let mut pkg_scope = PackageScope::default();
    let raw_candidates = find_unresolved_member_callers(
        store,
        adapter,
        snap_id,
        None,
        target,
        target_path,
        &confirmed_ids,
        &mut pkg_scope,
    )?;
    let cand_refs: Vec<&SymbolVersion> = raw_candidates.iter().map(|c| &c.sv).collect();
    let cand_locs = SgpServer::hit_locations(store, adapter, snap_id, &cand_refs)?;
    let split = if use_lsp {
        if !raw_candidates.is_empty()
            && let Some(path) = target_path
        {
            ctx.target_range = FileView::load(store, adapter, snap_id, path)?
                .and_then(|view| view.lines_of(&target.symbol_id));
        }
        confirm_candidates_with_lsp(&ctx, raw_candidates, &cand_locs)?
    } else {
        crate::graph_audit::LspConfirmedSplit {
            confirmed: Vec::new(),
            candidates: raw_candidates,
        }
    };
    let method_name =
        target_member_signature(target).map_or(target.display_name.as_str(), |(m, _)| m);
    for cand in split.confirmed {
        reads.insert(cand.sv.symbol_id.clone());
        let loc = cand_locs.get(&cand.sv.symbol_id);
        let line = loc.and_then(|l| l.1).map(|p| p.1);
        let site = call_site(&cand.sv, method_name, line);
        list.push(member_caller_json(
            &cand,
            &target.symbol_id,
            loc.map(|l| l.0.as_str()),
            line,
            &site,
            true,
        ));
    }
    let mut candidate_list = Vec::with_capacity(split.candidates.len());
    for cand in split.candidates {
        reads.insert(cand.sv.symbol_id.clone());
        let loc = cand_locs.get(&cand.sv.symbol_id);
        let line = loc.and_then(|l| l.1).map(|p| p.1);
        let site = call_site(&cand.sv, method_name, line);
        candidate_list.push(member_caller_json(
            &cand,
            &target.symbol_id,
            loc.map(|l| l.0.as_str()),
            line,
            &site,
            false,
        ));
    }
    Ok(candidate_list)
}

/// The declaration at 1-based `line` of the file the snapshot projects at `path`.
pub(crate) fn declaration_on_line(
    ctx: &LspConfirmContext<'_>,
    path: &str,
    line: usize,
) -> Result<Option<SymbolVersion>, String> {
    // @sace-calls symbol_on_line
    Ok(FileView::load(ctx.store, ctx.adapter, ctx.snap_id, path)?
        .and_then(|view| view.symbol_on_line(line).cloned()))
}

/// Confirm or discard `UnresolvedMemberCall` candidates using on-disk `main` LSP,
/// verifying disk-vs-snapshot byte parity whenever `ctx.repo_root` is attached.
#[expect(
    clippy::type_complexity,
    reason = "matches SgpServer::hit_locations map value type"
)]
pub(crate) fn confirm_candidates_with_lsp_checked(
    ctx: &LspConfirmContext<'_>,
    candidates: Vec<CandidateCaller>,
    cand_locs: &BTreeMap<SymbolId, (String, Option<(usize, usize)>)>,
) -> Result<crate::graph_audit::LspConfirmedSplit, String> {
    const MAX_LSP_PROBES: usize = 16;
    let mut split = crate::graph_audit::LspConfirmedSplit::default();
    let Some((method, _)) = target_member_signature(ctx.target) else {
        split.candidates = candidates;
        return Ok(split);
    };
    let mut disk_cache: BTreeMap<String, bool> = BTreeMap::new();
    if ctx.repo_root.is_some() {
        let Some(target_path) = ctx.target_path else {
            split.candidates = candidates;
            return Ok(split);
        };
        if !disk_matches_snapshot_path(ctx, target_path, &mut disk_cache)? {
            split.candidates = candidates;
            return Ok(split);
        }
    }
    for (idx, cand) in candidates.into_iter().enumerate() {
        if idx >= MAX_LSP_PROBES {
            split.candidates.push(cand);
            continue;
        }
        let Some(path) = cand_locs.get(&cand.sv.symbol_id).map(|l| l.0.as_str()) else {
            split.candidates.push(cand);
            continue;
        };
        if !disk_matches_snapshot_path(ctx, path, &mut disk_cache)? {
            split.candidates.push(cand);
            continue;
        }
        // @sace-calls segments
        // Positions come from the file itself: a body starts at its doc comment, above the
        // declaration line, and its first line lacks the file's indentation.
        let sites: Vec<(usize, usize)> = FileView::load(ctx.store, ctx.adapter, ctx.snap_id, path)?
            .map(|view| view.segments(&cand.sv.symbol_id))
            .unwrap_or_default()
            .iter()
            .flat_map(|(line, code)| first_member_call_position(code, *line, method))
            .collect();
        if sites.is_empty() {
            split.candidates.push(cand);
            continue;
        }
        let mut confirmed = false;
        let mut all_other_method = true;
        for (line, col) in sites {
            let Some((raw_path, def_line)) =
                ctx.adapter
                    .resolve_definition_on_main(&cand.sv.language, path, line, col)
            else {
                all_other_method = false;
                continue;
            };
            let def_path = raw_path.trim_start_matches("./").replace('\\', "/");
            if !disk_matches_snapshot_path(ctx, &def_path, &mut disk_cache)? {
                all_other_method = false;
                continue;
            }
            let matches_target = ctx.target_path == Some(def_path.as_str())
                && ctx
                    .target_range
                    .is_some_and(|(s, e)| def_line >= s && def_line <= e);
            if matches_target {
                confirmed = true;
                break;
            }
            if !crate::graph_audit::resolves_to_other_method(ctx, &def_path, def_line)? {
                all_other_method = false;
            }
        }
        if confirmed {
            split.confirmed.push(cand);
        } else if !all_other_method {
            split.candidates.push(cand);
        }
    }
    Ok(split)
}

fn disk_matches_snapshot_path(
    ctx: &LspConfirmContext<'_>,
    rel_path: &str,
    cache: &mut BTreeMap<String, bool>,
) -> Result<bool, String> {
    let Some(repo_root) = ctx.repo_root else {
        return Ok(true);
    };
    if let Some(&ok) = cache.get(rel_path) {
        return Ok(ok);
    }
    let normalized = rel_path.replace('\\', "/");
    let safe = !normalized.is_empty()
        && std::path::Path::new(&normalized)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
    let ok = if !safe {
        false
    } else if let (Ok(canon_root), Ok(canon_abs)) = (
        sace_host::canonical_plain(repo_root),
        sace_host::canonical_plain(&repo_root.join(&normalized)),
    ) && canon_abs.starts_with(&canon_root)
        && canon_abs.is_file()
        && let Ok(disk_bytes) = std::fs::read(&canon_abs)
        && let Some((ctr, members)) = crate::graph_audit::lookup_container_and_members(
            ctx.store,
            ctx.snap_id,
            None,
            &normalized,
        )?
    {
        let projected = crate::graph_audit::load_container_text(ctx.adapter, &ctr, &members);
        disk_bytes == projected.as_bytes()
    } else {
        false
    };
    cache.insert(rel_path.to_string(), ok);
    Ok(ok)
}

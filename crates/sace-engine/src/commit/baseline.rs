//! Language-agnostic baseline-diagnostic subtraction for commit validation (#317).
//!
//! When Phase 1 validation returns diagnostics ONLY in untouched reverse-dependent containers
//! (containers NOT modified by the transaction), this module compares them against the unmodified
//! `check_snapshot`'s diagnostics using a normalized multiset key `(path, symbol_key, message)`.
//! Matching pre-existing diagnostics are subtracted from blocking errors and surfaced as
//! structured [`AdapterAdvisory`] warnings; diagnostics in touched files, newly introduced
//! diagnostics in untouched files, adapter infrastructure errors (`__adapter__`), and
//! unattributed diagnostics ALWAYS remain blocking (fail closed).

use super::{CommitError, ContainerOps};
use crate::adapter::{LanguageAdapter, ValidationHints};
use sace_model::{AdapterAdvisory, ContainerId, Diagnostic, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// Structured advisory code for a pre-existing base diagnostic subtracted during commit
/// validation (#317).
pub const PREEXISTING_BASE_DIAGNOSTIC_CODE: &str = "validation/preexisting-base-diagnostic";

/// Adapter infrastructure failure sentinel: NEVER subtracted as a pre-existing code error.
const ADAPTER_INFRA_SYMBOL: &str = "__adapter__";

/// Inputs for Phase 1 adapter validation and baseline-diagnostic subtraction.
pub(super) struct BaselineCheckContext<'a> {
    pub(super) adapter: &'a dyn LanguageAdapter,
    pub(super) check_snapshot: &'a Snapshot,
    pub(super) overlay: &'a Snapshot,
    pub(super) writes: &'a BTreeMap<SymbolId, SymbolVersion>,
    pub(super) derived_writes: &'a BTreeMap<SymbolId, SymbolVersion>,
    pub(super) order_touched: &'a BTreeSet<ContainerId>,
    pub(super) ops: ContainerOps<'a>,
    pub(super) checked_set: &'a BTreeSet<SymbolId>,
    pub(super) advisory: bool,
}

/// Everything touched by the transaction: diagnostics touching any of these are NEVER eligible
/// for baseline subtraction.
struct TouchedScope<'a> {
    symbols: BTreeSet<&'a SymbolId>,
    containers: BTreeSet<ContainerId>,
    paths: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct BaselineKey {
    container_path: String,
    symbol_id: String,
    message: String,
}

#[derive(Debug, Clone)]
struct DiagnosticLocation {
    container_id: Option<ContainerId>,
    path: String,
    symbol_key: String,
    normalized_message: String,
}

fn baseline_key(loc: &DiagnosticLocation) -> BaselineKey {
    BaselineKey {
        container_path: loc.path.clone(),
        symbol_id: loc.symbol_key.clone(),
        message: loc.normalized_message.clone(),
    }
}

fn normalize_rel_path(raw: &str) -> String {
    let mut normalized = raw.trim().replace('\\', "/");
    while let Some(stripped) = normalized.strip_prefix("./") {
        normalized = stripped.to_string();
    }
    normalized
}

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Parse a trailing ` (<origin>, <path>:<line>[:<col>])` location tag from a diagnostic message.
///
/// Strips the line/column and tool-origin suffix so matching is resilient to line shifts and
/// backend origin tags, while extracting the normalized file path when present.
fn parse_trailing_location(raw: &str) -> Option<(&str, String)> {
    let trimmed = raw.trim();
    let without_close = trimmed.strip_suffix(')')?;
    let open = without_close.rfind(" (")?;
    let inside = &without_close[open + 2..];
    let (origin, loc) = inside.split_once(", ")?;
    if origin.is_empty()
        || origin
            .chars()
            .any(|ch| ch.is_whitespace() || ch == '(' || ch == ')')
    {
        return None;
    }
    let (before_last, last) = loc.rsplit_once(':')?;
    if last.is_empty() || !last.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let raw_path = match before_last.rsplit_once(':') {
        Some((path, mid)) if !mid.is_empty() && mid.bytes().all(|b| b.is_ascii_digit()) => path,
        _ => before_last,
    };
    if raw_path.is_empty()
        || raw_path.starts_with('<')
        || raw_path.contains('\0')
        || raw_path.chars().any(char::is_whitespace)
    {
        return None;
    }
    let path = normalize_rel_path(raw_path);
    if path.is_empty() || path.split('/').any(|seg| seg == "..") {
        return None;
    }
    Some((trimmed[..open].trim(), path))
}

fn normalize_diagnostic_message(raw: &str) -> (String, Option<String>) {
    match parse_trailing_location(raw) {
        Some((body, path)) => (collapse_ws(body), Some(path)),
        None => (collapse_ws(raw), None),
    }
}

fn container_path(primary: &Snapshot, fallback: &Snapshot, cid: &ContainerId) -> String {
    primary
        .containers
        .get(cid)
        .or_else(|| fallback.containers.get(cid))
        .map_or_else(String::new, |ctr| normalize_rel_path(&ctr.path_meta))
}

fn locate_diagnostic(
    diag: &Diagnostic,
    primary: &Snapshot,
    fallback: &Snapshot,
    touched: Option<&TouchedScope<'_>>,
) -> Option<DiagnosticLocation> {
    if diag.symbol_id == ADAPTER_INFRA_SYMBOL {
        return None;
    }

    if let Some(sv) = primary
        .symbols
        .get(&diag.symbol_id)
        .or_else(|| fallback.symbols.get(&diag.symbol_id))
    {
        let fallback_sv = fallback.symbols.get(&diag.symbol_id);
        let ctr_path = container_path(primary, fallback, &sv.container_id);
        let fallback_path = fallback_sv
            .map(|other| container_path(primary, fallback, &other.container_id))
            .unwrap_or_default();
        if let Some(scope) = touched
            && (scope.symbols.contains(&diag.symbol_id)
                || scope.containers.contains(&sv.container_id)
                || fallback_sv.is_some_and(|other| scope.containers.contains(&other.container_id))
                || (!ctr_path.is_empty() && scope.paths.contains(&ctr_path))
                || (!fallback_path.is_empty() && scope.paths.contains(&fallback_path)))
        {
            return None;
        }
        let (normalized_message, _) = normalize_diagnostic_message(&diag.message);
        let path = if ctr_path.is_empty() {
            sv.container_id.clone()
        } else {
            ctr_path
        };
        return Some(DiagnosticLocation {
            container_id: Some(sv.container_id.clone()),
            path,
            symbol_key: diag.symbol_id.clone(),
            normalized_message,
        });
    }

    if primary.containers.contains_key(&diag.symbol_id)
        || fallback.containers.contains_key(&diag.symbol_id)
    {
        let ctr_path = container_path(primary, fallback, &diag.symbol_id);
        if let Some(scope) = touched
            && (scope.containers.contains(&diag.symbol_id)
                || (!ctr_path.is_empty() && scope.paths.contains(&ctr_path)))
        {
            return None;
        }
        let (normalized_message, _) = normalize_diagnostic_message(&diag.message);
        let path = if ctr_path.is_empty() {
            diag.symbol_id.clone()
        } else {
            ctr_path
        };
        return Some(DiagnosticLocation {
            container_id: Some(diag.symbol_id.clone()),
            path,
            symbol_key: diag.symbol_id.clone(),
            normalized_message,
        });
    }

    let (normalized_message, extracted_path) = normalize_diagnostic_message(&diag.message);
    let path = extracted_path?;
    if let Some(scope) = touched
        && scope.paths.contains(&path)
    {
        return None;
    }
    Some(DiagnosticLocation {
        container_id: None,
        path,
        symbol_key: String::new(),
        normalized_message,
    })
}

fn collect_touched_scope<'a>(ctx: &'a BaselineCheckContext<'a>) -> TouchedScope<'a> {
    let mut symbols: BTreeSet<&'a SymbolId> = BTreeSet::new();
    let mut containers: BTreeSet<ContainerId> = ctx.order_touched.clone();
    containers.extend(ctx.ops.writes.keys().cloned());
    containers.extend(ctx.ops.deleted.iter().cloned());

    for (sid, sv) in ctx.writes.iter().chain(ctx.derived_writes.iter()) {
        symbols.insert(sid);
        containers.insert(sv.container_id.clone());
        if let Some(old) = ctx.check_snapshot.symbols.get(sid) {
            containers.insert(old.container_id.clone());
        }
    }

    let mut paths = BTreeSet::new();
    for cid in &containers {
        for ctr in [
            ctx.overlay.containers.get(cid),
            ctx.check_snapshot.containers.get(cid),
            ctx.ops.writes.get(cid),
        ]
        .into_iter()
        .flatten()
        {
            let norm = normalize_rel_path(&ctr.path_meta);
            if !norm.is_empty() {
                paths.insert(norm);
            }
        }
    }

    TouchedScope {
        symbols,
        containers,
        paths,
    }
}

fn build_base_to_check(
    ctx: &BaselineCheckContext<'_>,
    overlay_diags: &[Diagnostic],
    located: &[DiagnosticLocation],
) -> BTreeSet<SymbolId> {
    let mut out = BTreeSet::new();
    let mut fallback_containers: BTreeSet<ContainerId> = BTreeSet::new();

    for sid in ctx.checked_set {
        if ctx
            .check_snapshot
            .symbols
            .get(sid)
            .is_some_and(|sv| sv.alive)
        {
            out.insert(sid.clone());
        } else if let Some(sv) = ctx.overlay.symbols.get(sid).or_else(|| ctx.writes.get(sid)) {
            fallback_containers.insert(sv.container_id.clone());
        }
    }

    for (diag, loc) in overlay_diags.iter().zip(located) {
        if ctx
            .check_snapshot
            .symbols
            .get(&diag.symbol_id)
            .is_some_and(|sv| sv.alive)
        {
            out.insert(diag.symbol_id.clone());
        } else if let Some(cid) = &loc.container_id {
            fallback_containers.insert(cid.clone());
        }
    }

    for cid in &fallback_containers {
        if let Some(ctr) = ctx.check_snapshot.containers.get(cid) {
            for member in &ctr.members {
                if ctx
                    .check_snapshot
                    .symbols
                    .get(member)
                    .is_some_and(|sv| sv.alive)
                {
                    out.insert(member.clone());
                }
            }
        }
    }

    if out.is_empty() {
        let langs: BTreeSet<&str> = ctx
            .writes
            .values()
            .chain(ctx.derived_writes.values())
            .map(|sv| sv.language.as_str())
            .collect();
        for (sid, sv) in ctx.check_snapshot.live_symbols() {
            if langs.is_empty() || langs.contains(sv.language.as_str()) {
                out.insert(sid.clone());
            }
        }
    }

    out
}

/// Subtract matching pre-existing base diagnostics in untouched reverse-dependent containers.
///
/// Fails closed (returns `overlay_diags` intact with no warnings) whenever:
/// - any diagnostic touches a symbol, container, or file path modified by the transaction,
/// - any diagnostic is an adapter infrastructure failure (`__adapter__`) or unattributed,
/// - no base check scope can be constructed on `check_snapshot`,
/// - or the baseline validation itself reports an adapter infrastructure failure.
fn subtract_preexisting_base_diagnostics(
    ctx: &BaselineCheckContext<'_>,
    overlay_diags: Vec<Diagnostic>,
) -> (Vec<Diagnostic>, Vec<AdapterAdvisory>) {
    if overlay_diags.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let touched = collect_touched_scope(ctx);
    let mut located = Vec::with_capacity(overlay_diags.len());
    for diag in &overlay_diags {
        let Some(loc) = locate_diagnostic(diag, ctx.overlay, ctx.check_snapshot, Some(&touched))
        else {
            return (overlay_diags, Vec::new());
        };
        located.push(loc);
    }

    let candidate_paths: BTreeSet<String> = located.iter().map(|loc| loc.path.clone()).collect();
    let base_to_check = build_base_to_check(ctx, &overlay_diags, &located);
    if base_to_check.is_empty() {
        return (overlay_diags, Vec::new());
    }

    let include_test_targets = ctx.checked_set.iter().any(|sid| {
        ctx.overlay
            .symbols
            .get(sid)
            .is_some_and(|sv| ctx.adapter.is_test(sv))
            || ctx
                .check_snapshot
                .symbols
                .get(sid)
                .is_some_and(|sv| ctx.adapter.is_test(sv))
    });

    let base_hints = ValidationHints {
        direct_packages_only: false,
        advisory: ctx.advisory,
        base_matches_checkout: false,
        changed_containers: None,
        baseline_paths: Some(candidate_paths),
        include_test_targets,
        ..ValidationHints::default()
    };

    let Err(base_diags) =
        ctx.adapter
            .validate_scoped_with_hints(ctx.check_snapshot, &base_to_check, base_hints)
    else {
        return (overlay_diags, Vec::new());
    };

    if base_diags
        .iter()
        .any(|diag| diag.symbol_id == ADAPTER_INFRA_SYMBOL)
    {
        return (overlay_diags, Vec::new());
    }

    let mut base_counts: BTreeMap<BaselineKey, usize> = BTreeMap::new();
    for diag in &base_diags {
        if let Some(loc) = locate_diagnostic(diag, ctx.check_snapshot, ctx.overlay, None) {
            *base_counts.entry(baseline_key(&loc)).or_insert(0) += 1;
        }
    }

    let mut blocking = Vec::new();
    let mut preexisting_warnings = Vec::new();
    for (diag, loc) in overlay_diags.into_iter().zip(located) {
        let key = baseline_key(&loc);
        if let Some(remaining) = base_counts.get_mut(&key)
            && *remaining > 0
        {
            *remaining -= 1;
            preexisting_warnings.push(AdapterAdvisory {
                code: PREEXISTING_BASE_DIAGNOSTIC_CODE.to_string(),
                symbol_id: diag.symbol_id,
                container_path: loc.path,
                line: diag.line,
                message: format!("pre-existing base diagnostic: {}", diag.message),
                suggestion: diag.suggestion,
            });
        } else {
            blocking.push(diag);
        }
    }

    (blocking, preexisting_warnings)
}

/// Run adapter-specific scoped validation and subtract matching pre-existing base diagnostics in
/// untouched reverse-dependent containers (#317).
///
/// Returns pre-existing diagnostics subtracted as structured warnings on success, or
/// [`CommitError::ValidationFailed`] with all remaining blocking diagnostics.
pub(super) fn validate_with_baseline_subtraction(
    ctx: &BaselineCheckContext<'_>,
    direct_packages_only: bool,
) -> Result<Vec<AdapterAdvisory>, CommitError> {
    let overlay_diags = match ctx.adapter.validate_scoped_with_hints(
        ctx.overlay,
        ctx.checked_set,
        ValidationHints {
            direct_packages_only,
            advisory: ctx.advisory,
            ..ValidationHints::default()
        },
    ) {
        Ok(()) => return Ok(Vec::new()),
        Err(diags) => diags,
    };

    let (blocking, preexisting_warnings) =
        subtract_preexisting_base_diagnostics(ctx, overlay_diags);
    if !blocking.is_empty() {
        return Err(CommitError::ValidationFailed(blocking));
    }
    Ok(preexisting_warnings)
}

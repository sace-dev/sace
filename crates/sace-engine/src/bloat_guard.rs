//! Opt-in, language-agnostic symbol-graph bloat prevention (issue #311).
//!
//! Operates purely on [`Snapshot`] symbol/container graphs, live edges, and [`LanguageAdapter`]
//! metadata (`is_test`, `is_public`) with deterministic collections (`BTreeMap`/`BTreeSet`):
//!
//! 1. **Whole-repo duplicate-helper detection** — `O(N_index + N_new * k)` check comparing newly
//!    introduced helper symbols against existing symbols across the entire live snapshot using
//!    normalized identifier tokens (e.g., `scratch_dir` / `make_scratch_dir` / `ScratchDir`).
//! 2. **Call-graph orphan / dead-symbol detection** — single `O(V + E)` pass over snapshot edges
//!    flagging newly orphaned non-exported (and optionally exported) callables, respecting
//!    `@sace-calls` / `@sace-dynamic` directives and observed runtime edges.
//! 3. **Container & symbol growth guardrails** — monotonic downward ratchets for
//!    `max_container_lines` and `max_symbol_lines`: shrinking an already-large container or symbol
//!    always passes; growing it further above the threshold triggers a warning or error.

use crate::adapter::{LanguageAdapter, visibility_is_one_of};
use crate::commit::{CommitError, TxHandle, apply_overlay_full};
use crate::graph_audit::{declaration_covers, symbol_declared_targets};
use crate::store::{ObjectStore, StoreError};
use sace_model::{
    EdgeKind, PolicyEnforcement, PolicyViolation, RepoPolicy, Snapshot, SymbolId, SymbolVersion,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Cap on emitted signals per report to keep responses bounded.
const MAX_BLOAT_SIGNALS: usize = 64;

/// Maximum number of related existing matches cited per duplicate-helper signal.
const MAX_RELATED_MATCHES: usize = 5;

/// Leading helper verbs stripped when deriving a canonical noun stem (only when at least two
/// stem tokens remain after stripping, e.g. `make_scratch_dir` -> `scratch_dir`).
const LEADING_HELPER_VERBS: &[&str] = &[
    "as", "build", "calc", "check", "compute", "create", "default", "ensure", "fetch", "find",
    "format", "from", "get", "has", "helper", "init", "into", "is", "load", "make", "new", "open",
    "parse", "read", "render", "resolve", "to", "validate", "with",
];

/// Generic single-word identifiers never matched alone as duplicate helpers.
const GENERIC_SINGLE_NAMES: &[&str] = &[
    "accessor",
    "builder",
    "callback",
    "children",
    "complete",
    "config",
    "contains",
    "context",
    "continue",
    "default",
    "defaults",
    "delegate",
    "describe",
    "dispatch",
    "document",
    "encoding",
    "endpoint",
    "evaluate",
    "expected",
    "fallback",
    "finalize",
    "function",
    "generate",
    "handling",
    "identity",
    "instance",
    "internal",
    "iterator",
    "listener",
    "location",
    "metadata",
    "modifier",
    "operator",
    "optional",
    "override",
    "parameter",
    "pipeline",
    "platform",
    "position",
    "previous",
    "priority",
    "property",
    "protocol",
    "provider",
    "receiver",
    "redirect",
    "register",
    "registry",
    "renderer",
    "reporter",
    "request",
    "required",
    "resolver",
    "resource",
    "response",
    "revision",
    "schedule",
    "selected",
    "selector",
    "sequence",
    "settings",
    "snapshot",
    "solution",
    "standard",
    "strategy",
    "template",
    "terminal",
    "tracking",
    "transfer",
    "truncate",
    "validate",
    "variable",
    "verifier",
];

/// Common two-token method names on types/traits that are idiomatic rather than duplicate helpers.
const BOILERPLATE_METHOD_KEYS: &[&str] = &[
    "as_bytes",
    "as_mut",
    "as_ref",
    "as_slice",
    "as_str",
    "clone_from",
    "default_value",
    "deref_mut",
    "from_bytes",
    "from_iter",
    "from_json",
    "from_str",
    "from_utf8",
    "into_bytes",
    "into_inner",
    "into_iter",
    "into_string",
    "into_vec",
    "is_empty",
    "is_none",
    "is_ok",
    "is_some",
    "is_valid",
    "partial_cmp",
    "partial_eq",
    "to_bytes",
    "to_json",
    "to_owned",
    "to_path",
    "to_string",
    "to_value",
    "to_vec",
    "try_from",
    "try_into",
];

/// Conventional language-agnostic entrypoint and lifecycle names excluded from orphan detection.
const ENTRYPOINT_NAMES: &[&str] = &[
    "__call__",
    "__del__",
    "__enter__",
    "__eq__",
    "__exit__",
    "__hash__",
    "__init__",
    "__iter__",
    "__len__",
    "__new__",
    "__next__",
    "__repr__",
    "__str__",
    "clone",
    "cmp",
    "constructor",
    "default",
    "drop",
    "eq",
    "fmt",
    "from",
    "hash",
    "init",
    "into",
    "main",
    "new",
];

/// Kind of symbol-graph bloat signal detected across a diff or commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BloatSignalKind {
    /// A newly added helper symbol overlaps an existing symbol in the repository snapshot.
    DuplicateHelper,
    /// A callable symbol is newly orphaned (zero callers in `head`, either newly added or stripped
    /// of its last caller during a refactor).
    OrphanSymbol,
    /// A container grew strictly larger while exceeding `max_container_lines`.
    ContainerGrowth,
    /// A symbol grew strictly larger while exceeding `max_symbol_lines`.
    SymbolGrowth,
}

impl BloatSignalKind {
    /// Stable rule code for structured policy violations.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::DuplicateHelper => "duplicate_helper",
            Self::OrphanSymbol => "orphan_symbol",
            Self::ContainerGrowth => "max_container_lines",
            Self::SymbolGrowth => "max_symbol_lines",
        }
    }
}

/// Severity of a [`BloatSignal`]. Advisory thresholds always use [`BloatSeverity::Warn`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BloatSeverity {
    Warn,
    Error,
}

impl From<PolicyEnforcement> for BloatSeverity {
    fn from(enforcement: PolicyEnforcement) -> Self {
        match enforcement {
            PolicyEnforcement::Warn => Self::Warn,
            PolicyEnforcement::Error => Self::Error,
        }
    }
}

/// One deterministic bloat finding over a `before..after` snapshot delta.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BloatSignal {
    pub kind: BloatSignalKind,
    pub severity: BloatSeverity,
    pub summary: String,
    pub container_paths: Vec<String>,
    pub symbol_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub related_symbol_ids: Vec<String>,
    pub fix_hint: String,
}

/// Per-category counts for a [`BloatReport`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BloatCounts {
    pub duplicate_helpers: usize,
    pub orphan_symbols: usize,
    pub container_growth: usize,
    pub symbol_growth: usize,
    pub total: usize,
}

/// Summary report returned by [`analyze_snapshots`] and surfaced in SGP / MCP tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BloatReport {
    pub enforcement: PolicyEnforcement,
    pub blocked: bool,
    pub counts: BloatCounts,
    pub signals: Vec<BloatSignal>,
    #[serde(default)]
    pub total_signals: usize,
    #[serde(default)]
    pub truncated: bool,
}

/// Configuration for running bloat checks over a snapshot delta.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BloatPolicyOptions {
    pub enforcement: PolicyEnforcement,
    pub duplicate_helpers: bool,
    pub orphan_symbols: bool,
    pub include_exported_orphans: bool,
    pub max_container_lines: Option<usize>,
    pub max_symbol_lines: Option<usize>,
    pub warn_container_lines: Option<usize>,
    pub warn_symbol_lines: Option<usize>,
    pub path_prefix: String,
}

impl BloatPolicyOptions {
    /// Derives bloat-check options strictly from a repository's `[policy]` section.
    /// When `[policy]` has no bloat keys configured, every check stays disabled.
    #[must_use]
    pub fn from_repo_policy(policy: &RepoPolicy) -> Self {
        Self {
            enforcement: policy.effective_enforcement(),
            duplicate_helpers: policy.duplicate_helpers_enabled(),
            orphan_symbols: policy.orphan_symbols_enabled(),
            include_exported_orphans: false,
            max_container_lines: policy.max_container_lines,
            max_symbol_lines: policy.max_symbol_lines,
            warn_container_lines: policy.warn_container_lines,
            warn_symbol_lines: policy.warn_symbol_lines,
            path_prefix: String::new(),
        }
    }

    /// Options for an explicit `audit_bloat` call: uses the repo's `[policy]` if configured,
    /// otherwise enables advisory duplicate-helper and orphan-symbol checks by default.
    #[must_use]
    pub fn audit_default(policy: &RepoPolicy) -> Self {
        if policy.bloat_policy_enabled() {
            Self::from_repo_policy(policy)
        } else {
            Self {
                enforcement: PolicyEnforcement::Warn,
                duplicate_helpers: true,
                orphan_symbols: true,
                ..Self::default()
            }
        }
    }

    /// Whether at least one detector is enabled.
    #[must_use]
    pub const fn any_enabled(&self) -> bool {
        self.duplicate_helpers
            || self.orphan_symbols
            || self.max_container_lines.is_some()
            || self.max_symbol_lines.is_some()
            || self.warn_container_lines.is_some()
            || self.warn_symbol_lines.is_some()
    }
}

/// Analyze a `before..after` snapshot delta for duplicate helpers, newly orphaned callables, and
/// container/symbol growth guardrail violations.
#[must_use]
pub fn analyze_snapshots(
    before: &Snapshot,
    after: &Snapshot,
    adapter: Option<&dyn LanguageAdapter>,
    options: &BloatPolicyOptions,
) -> BloatReport {
    analyze_snapshots_with_store(None, before, after, adapter, options)
}

/// [`analyze_snapshots`] with optional store access so observed runtime edges
/// (`ObjectStore::runtime_edges_to`) are honored when checking zero-static-caller candidates.
#[must_use]
pub fn analyze_snapshots_with_store(
    store: Option<&dyn ObjectStore>,
    before: &Snapshot,
    after: &Snapshot,
    adapter: Option<&dyn LanguageAdapter>,
    options: &BloatPolicyOptions,
) -> BloatReport {
    analyze_with_candidates(store, before, after, adapter, options, &Snapshot::default())
}

/// Analyze committed snapshot slices, supplementing duplicate-helper comparisons with indexed
/// candidates outside the changed containers.
///
/// # Errors
/// Returns a store error if candidate or container lookup fails.
pub fn analyze_diff_with_store(
    store: &dyn ObjectStore,
    before: &Snapshot,
    after: &Snapshot,
    adapter: Option<&dyn LanguageAdapter>,
    options: &BloatPolicyOptions,
) -> Result<BloatReport, StoreError> {
    let mut peers = Snapshot::default();
    if options.duplicate_helpers && !before.snapshot_id.is_empty() {
        let searches: BTreeSet<String> = after
            .live_symbols()
            .filter(|(id, _)| !before.symbols.get(*id).is_some_and(|old| old.alive))
            .filter(|(_, symbol)| is_helper_kind(&symbol.kind))
            .filter(|(_, symbol)| {
                let path = container_path(after, &symbol.container_id);
                matches_prefix(path, &options.path_prefix) && !is_test_symbol(adapter, symbol, path)
            })
            .flat_map(|(_, symbol)| helper_normalization_keys(symbol))
            // Every name sharing this key contains each token, including across casing styles.
            .filter_map(|key| key.split('_').max_by_key(|token| token.len()).map(str::to_owned))
            .collect();
        for term in searches {
            for symbol in store.search_symbols_in_snapshot(&after.snapshot_id, &term, usize::MAX)? {
                if !after.symbols.contains_key(&symbol.symbol_id) {
                    peers.symbols.insert(symbol.symbol_id.clone(), symbol);
                }
            }
        }
        let container_ids = peers
            .symbols
            .values()
            .map(|symbol| symbol.container_id.clone())
            .collect();
        peers.containers = store.get_containers_in_snapshot(&after.snapshot_id, &container_ids)?;
    }
    Ok(analyze_with_candidates(
        Some(store),
        before,
        after,
        adapter,
        options,
        &peers,
    ))
}

fn analyze_with_candidates(
    store: Option<&dyn ObjectStore>,
    before: &Snapshot,
    after: &Snapshot,
    adapter: Option<&dyn LanguageAdapter>,
    options: &BloatPolicyOptions,
    peers: &Snapshot,
) -> BloatReport {
    let severity = BloatSeverity::from(options.enforcement);
    let mut signals = Vec::new();
    if options.duplicate_helpers {
        signals.extend(detect_duplicate_helpers(
            before,
            after,
            adapter,
            &options.path_prefix,
            severity,
            peers,
        ));
    }
    if options.orphan_symbols {
        signals.extend(detect_orphan_symbols(
            store, before, after, adapter, options, severity,
        ));
    }
    signals.extend(detect_growth_guardrails(before, after, options, severity));

    signals.sort_by(|a, b| {
        (a.kind, &a.container_paths, &a.symbol_ids, &a.summary).cmp(&(
            b.kind,
            &b.container_paths,
            &b.symbol_ids,
            &b.summary,
        ))
    });
    let mut counts = BloatCounts::default();
    for signal in &signals {
        match signal.kind {
            BloatSignalKind::DuplicateHelper => counts.duplicate_helpers += 1,
            BloatSignalKind::OrphanSymbol => counts.orphan_symbols += 1,
            BloatSignalKind::ContainerGrowth => counts.container_growth += 1,
            BloatSignalKind::SymbolGrowth => counts.symbol_growth += 1,
        }
    }
    let total_signals = signals.len();
    counts.total = total_signals;
    let blocked = signals
        .iter()
        .any(|signal| signal.severity == BloatSeverity::Error);
    signals.truncate(MAX_BLOAT_SIGNALS);

    BloatReport {
        enforcement: options.enforcement,
        blocked,
        counts,
        total_signals,
        truncated: total_signals > signals.len(),
        signals,
    }
}

/// Enforce opt-in `[policy]` bloat guardrails on a staged transaction when
/// `policy.effective_enforcement() == PolicyEnforcement::Error`.
///
/// Fast-paths to `Ok(())` with zero snapshot reads whenever bloat guardrails are unset or set to
/// advisory `warn` mode.
///
/// # Errors
/// Returns [`CommitError::PolicyDenied`] when `enforcement = "error"` and at least one bloat
/// guardrail signal fires, or a [`CommitError::Store`] if the base snapshot cannot be read.
pub fn check_tx_bloat_policy(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    head_snapshot_id: &str,
    derived: &BTreeMap<SymbolId, SymbolVersion>,
    policy: &RepoPolicy,
    adapter: Option<&dyn LanguageAdapter>,
) -> Result<(), CommitError> {
    if policy.effective_enforcement() != PolicyEnforcement::Error
        || !policy.has_active_bloat_checks()
    {
        return Ok(());
    }
    let options = BloatPolicyOptions {
        warn_container_lines: None,
        warn_symbol_lines: None,
        ..BloatPolicyOptions::from_repo_policy(policy)
    };
    if !options.any_enabled() {
        return Ok(());
    }
    let before = store.get_snapshot(head_snapshot_id)?;
    let after = apply_overlay_full(
        &before,
        &tx.writes,
        derived,
        tx.container_ops(),
        &tx.order_touched,
        0,
        None,
    );
    let report = analyze_snapshots_with_store(Some(store), &before, &after, adapter, &options);
    if !report.blocked {
        return Ok(());
    }
    let Some(first) = report.signals.first() else {
        return Ok(());
    };
    let reason = if report.total_signals == 1 {
        first.summary.clone()
    } else {
        format!(
            "{} (+{} more bloat policy violation(s))",
            first.summary,
            report.total_signals - 1
        )
    };
    Err(CommitError::PolicyDenied(Box::new(PolicyViolation {
        rule_id: format!("policy.{}", first.kind.code()),
        code: first.kind.code().into(),
        path: first.container_paths.first().cloned().unwrap_or_default(),
        symbol_id: first.symbol_ids.first().cloned(),
        reason,
        fix_hint: first.fix_hint.clone(),
    })))
}

/// Bare identifier segment after the final `::`, `.`, or `/`.
#[must_use]
pub fn base_name(name: &str) -> &str {
    name.rsplit([':', '.', '/']).next().unwrap_or(name)
}

/// Split an identifier (`camelCase`, `PascalCase`, `snake_case`, `kebab-case`, acronyms) into
/// lowercase alphanumeric tokens.
#[must_use]
pub fn name_tokens(name: &str) -> Vec<String> {
    let chars: Vec<char> = base_name(name).chars().collect();
    let mut tokens = Vec::new();
    let mut current = String::new();
    for (index, &ch) in chars.iter().enumerate() {
        if !ch.is_alphanumeric() {
            flush_token(&mut tokens, &mut current);
            continue;
        }
        let prev = index.checked_sub(1).and_then(|at| chars.get(at)).copied();
        let next = chars.get(index + 1).copied();
        let boundary = ch.is_uppercase()
            && prev.is_some_and(|prev| {
                prev.is_lowercase()
                    || prev.is_ascii_digit()
                    || (prev.is_uppercase() && next.is_some_and(char::is_lowercase))
            });
        if boundary {
            flush_token(&mut tokens, &mut current);
        }
        current.extend(ch.to_lowercase());
    }
    flush_token(&mut tokens, &mut current);
    tokens
}

fn flush_token(tokens: &mut Vec<String>, current: &mut String) {
    if !current.is_empty() {
        tokens.push(std::mem::take(current));
    }
}

/// Normalized lookup keys for a candidate helper symbol.
///
/// Examples:
/// - `ScratchDir` -> `["scratch_dir"]`
/// - `scratch_dir` -> `["scratch_dir"]`
/// - `make_scratch_dir` -> `["make_scratch_dir", "scratch_dir"]`
#[must_use]
pub fn helper_normalization_keys(symbol: &SymbolVersion) -> Vec<String> {
    let tokens = name_tokens(&symbol.display_name);
    if tokens.is_empty() {
        return Vec::new();
    }
    let mut keys = Vec::new();
    if tokens.len() >= 2 {
        let joined = tokens.join("_");
        if symbol.parent_id.is_some() && BOILERPLATE_METHOD_KEYS.contains(&joined.as_str()) {
            return Vec::new();
        }
        keys.push(joined);
        if tokens.len() >= 3 && LEADING_HELPER_VERBS.contains(&tokens[0].as_str()) {
            let stemmed = tokens[1..].join("_");
            if !(symbol.parent_id.is_some() && BOILERPLATE_METHOD_KEYS.contains(&stemmed.as_str()))
            {
                keys.push(stemmed);
            }
        }
    } else if symbol.parent_id.is_none()
        && tokens[0].len() >= 8
        && !GENERIC_SINGLE_NAMES.contains(&tokens[0].as_str())
    {
        keys.push(tokens[0].clone());
    }
    keys
}

/// Count non-empty lines in `text` (0 for empty string).
#[must_use]
pub fn line_count(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.lines().count()
    }
}

/// Deterministic line count of a container in `snapshot`: its `external_imports` plus the body
/// lines of every live symbol belonging to that container.
#[must_use]
pub fn container_line_count(snapshot: &Snapshot, container_id: &str) -> usize {
    let imports = snapshot
        .containers
        .get(container_id)
        .map_or(0, |c| c.external_imports.len());
    let body_lines: usize = snapshot
        .live_symbols()
        .filter(|(_, sv)| sv.container_id == container_id)
        .fold(0usize, |acc, (_, sv)| {
            acc.saturating_add(line_count(&sv.body))
        });
    imports.saturating_add(body_lines)
}

fn container_path<'a>(snapshot: &'a Snapshot, container_id: &'a str) -> &'a str {
    snapshot
        .containers
        .get(container_id)
        .map_or(container_id, |container| container.path_meta.as_str())
}

fn matches_prefix(path: &str, prefix: &str) -> bool {
    let prefix = prefix.trim_start_matches("./");
    prefix.is_empty() || path.starts_with(prefix)
}

fn is_callable(kind: &str) -> bool {
    matches!(kind, "fn" | "function" | "method")
}

fn is_helper_kind(kind: &str) -> bool {
    is_callable(kind)
        || matches!(
            kind,
            "struct" | "class" | "interface" | "type" | "trait" | "enum"
        )
}

fn is_test_name(name: &str) -> bool {
    let name = base_name(name);
    name == "tests"
        || ["test", "Test"].into_iter().any(|prefix| {
            name.strip_prefix(prefix).is_some_and(|rest| {
                rest.is_empty() || rest.starts_with('_') || rest.starts_with(char::is_uppercase)
            })
        })
}

fn is_test_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    if lower
        .split(['/', '\\'])
        .any(|segment| matches!(segment, "test" | "tests" | "__tests__" | "spec" | "specs"))
    {
        return true;
    }
    let file_name = lower.rsplit(['/', '\\']).next().unwrap_or("");
    let stem = file_name.rsplit_once('.').map_or(file_name, |(s, _)| s);
    stem.ends_with("_test")
        || stem.ends_with("_spec")
        || stem.starts_with("test_")
        || stem
            .rsplit_once('.')
            .is_some_and(|(_, suffix)| matches!(suffix, "test" | "spec"))
}

pub(crate) fn is_test_symbol(
    adapter: Option<&dyn LanguageAdapter>,
    symbol: &SymbolVersion,
    path: &str,
) -> bool {
    symbol.kind == "test"
        || is_test_name(&symbol.display_name)
        || is_test_path(path)
        || adapter.is_some_and(|a| a.is_test(symbol))
}

fn is_exported_symbol(adapter: Option<&dyn LanguageAdapter>, symbol: &SymbolVersion) -> bool {
    adapter.is_some_and(|a| a.is_public(symbol))
        || visibility_is_one_of(&symbol.visibility, &["public", "pub", "export", "exported"])
}

fn is_entrypoint_name(name: &str) -> bool {
    let bare = base_name(name);
    ENTRYPOINT_NAMES.contains(&bare)
}

fn is_related_parent_or_sibling(a: &SymbolVersion, b: &SymbolVersion) -> bool {
    a.symbol_id == b.symbol_id
        || a.parent_id.as_deref() == Some(b.symbol_id.as_str())
        || b.parent_id.as_deref() == Some(a.symbol_id.as_str())
        || (a.parent_id.is_some() && a.parent_id == b.parent_id)
}

fn body_bigrams(symbol: &SymbolVersion) -> BTreeSet<(&str, &str)> {
    let name = base_name(&symbol.display_name);
    let tokens: Vec<_> = symbol
        .body
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .filter(|token| !token.is_empty() && *token != name)
        .collect();
    tokens.windows(2).map(|pair| (pair[0], pair[1])).collect()
}

fn has_similar_implementation(
    new_symbol: &SymbolVersion,
    new_body: &BTreeSet<(&str, &str)>,
    existing: &SymbolVersion,
) -> bool {
    if new_symbol.language != existing.language
        || new_symbol.contract.language != existing.contract.language
        || (new_symbol.kind != existing.kind
            && !(is_callable(&new_symbol.kind) && is_callable(&existing.kind)))
    {
        return false;
    }
    let existing_body = body_bigrams(existing);
    let shared = new_body.intersection(&existing_body).count();
    let union = new_body.len() + existing_body.len() - shared;
    shared >= 2 && shared >= union - union / 3
}

/// Detector 1: Whole-repo duplicate-helper detection (`O(N_index + N_new * k)`).
fn detect_duplicate_helpers(
    before: &Snapshot,
    after: &Snapshot,
    adapter: Option<&dyn LanguageAdapter>,
    path_prefix: &str,
    severity: BloatSeverity,
    peers: &Snapshot,
) -> Vec<BloatSignal> {
    let mut index: BTreeMap<String, Vec<(&SymbolVersion, &str, bool)>> = BTreeMap::new();
    let mut new_helpers: Vec<(&SymbolVersion, &str, Vec<String>)> = Vec::new();

    for (snapshot, (sid, sv), unchanged) in after
        .live_symbols()
        .map(|item| (after, item, false))
        .chain(peers.live_symbols().map(|item| (peers, item, true)))
    {
        if !is_helper_kind(&sv.kind) {
            continue;
        }
        let path = container_path(snapshot, &sv.container_id);
        if is_test_symbol(adapter, sv, path) {
            continue;
        }
        let keys = helper_normalization_keys(sv);
        if keys.is_empty() {
            continue;
        }
        let existed_in_before = unchanged || before.symbols.get(sid).is_some_and(|old| old.alive);
        for key in &keys {
            index
                .entry(key.clone())
                .or_default()
                .push((sv, path, existed_in_before));
        }
        if !existed_in_before && matches_prefix(path, path_prefix) {
            new_helpers.push((sv, path, keys));
        }
    }

    let mut signals = Vec::new();
    for (new_sv, new_path, keys) in new_helpers {
        let new_body = body_bigrams(new_sv);
        let mut matched: BTreeMap<&str, (&SymbolVersion, &str)> = BTreeMap::new();
        for key in &keys {
            let Some(candidates) = index.get(key) else {
                continue;
            };
            for &(existing_sv, existing_path, existed_in_before) in candidates {
                if is_related_parent_or_sibling(new_sv, existing_sv) {
                    continue;
                }
                // Match against any pre-existing repo symbol; for two newly created duplicates,
                // report once on the lexicographically greater symbol_id so pairs don't double-fire.
                if !existed_in_before && existing_sv.symbol_id >= new_sv.symbol_id {
                    continue;
                }
                if matched.contains_key(existing_sv.symbol_id.as_str())
                    || !has_similar_implementation(new_sv, &new_body, existing_sv)
                {
                    continue;
                }
                matched
                    .entry(existing_sv.symbol_id.as_str())
                    .or_insert((existing_sv, existing_path));
            }
        }
        if matched.is_empty() {
            continue;
        }
        let mut related: Vec<(&SymbolVersion, &str)> = matched.into_values().collect();
        related.sort_by(|a, b| {
            (a.1, &a.0.display_name, &a.0.symbol_id).cmp(&(b.1, &b.0.display_name, &b.0.symbol_id))
        });
        related.truncate(MAX_RELATED_MATCHES);

        let existing_desc: Vec<String> = related
            .iter()
            .map(|(sv, path)| format!("`{}` in `{path}`", sv.display_name))
            .collect();
        let mut container_paths: BTreeSet<String> = BTreeSet::new();
        container_paths.insert(new_path.to_owned());
        for &(_, path) in &related {
            container_paths.insert(path.to_owned());
        }
        let related_symbol_ids: Vec<String> =
            related.iter().map(|(sv, _)| sv.symbol_id.clone()).collect();

        signals.push(BloatSignal {
            kind: BloatSignalKind::DuplicateHelper,
            severity,
            summary: format!(
                "New helper `{}` in `{new_path}` overlaps existing {}",
                new_sv.display_name,
                existing_desc.join(", ")
            ),
            container_paths: container_paths.into_iter().collect(),
            symbol_ids: vec![new_sv.symbol_id.clone()],
            related_symbol_ids,
            fix_hint: format!(
                "Reuse or extend the existing helper ({}) instead of introducing a duplicate `{}`.",
                existing_desc.join(", "),
                new_sv.display_name
            ),
        });
    }
    signals
}

/// Detector 2: Single `O(V + E)` call-graph orphan / dead-symbol detection.
fn detect_orphan_symbols(
    store: Option<&dyn ObjectStore>,
    before: &Snapshot,
    after: &Snapshot,
    adapter: Option<&dyn LanguageAdapter>,
    options: &BloatPolicyOptions,
    severity: BloatSeverity,
) -> Vec<BloatSignal> {
    let mut in_degree_after: BTreeMap<&str, usize> = BTreeMap::new();
    let mut trait_impl_parents: BTreeSet<&str> = BTreeSet::new();
    let mut declared_targets: BTreeSet<&str> = BTreeSet::new();

    for (sid, sv) in after.live_symbols() {
        if matches!(sv.kind.as_str(), "trait" | "interface") {
            trait_impl_parents.insert(sid.as_str());
        }
        for edge in &sv.refs {
            if matches!(edge.kind, EdgeKind::TraitImpl | EdgeKind::Implements) {
                trait_impl_parents.insert(sid.as_str());
            }
            if edge.to == *sid || matches!(edge.kind, EdgeKind::Unresolved | EdgeKind::ChildOf) {
                continue;
            }
            *in_degree_after.entry(edge.to.as_str()).or_insert(0) += 1;
        }
        declared_targets.extend(symbol_declared_targets(sv));
    }

    let mut in_degree_before: BTreeMap<&str, usize> = BTreeMap::new();
    for (sid, sv) in before.live_symbols() {
        for edge in &sv.refs {
            if edge.to == *sid || matches!(edge.kind, EdgeKind::Unresolved | EdgeKind::ChildOf) {
                continue;
            }
            *in_degree_before.entry(edge.to.as_str()).or_insert(0) += 1;
        }
    }

    let mut signals = Vec::new();
    for (sid, sv) in after.live_symbols() {
        if !is_callable(&sv.kind) {
            continue;
        }
        let path = container_path(after, &sv.container_id);
        if !matches_prefix(path, &options.path_prefix) {
            continue;
        }
        if is_test_symbol(adapter, sv, path) || is_entrypoint_name(&sv.display_name) {
            continue;
        }
        if sv
            .parent_id
            .as_deref()
            .is_some_and(|parent| trait_impl_parents.contains(parent))
            || sv
                .refs
                .iter()
                .any(|edge| matches!(edge.kind, EdgeKind::TraitImpl | EdgeKind::Implements))
        {
            continue;
        }
        if !options.include_exported_orphans && is_exported_symbol(adapter, sv) {
            continue;
        }
        if in_degree_after.get(sid.as_str()).copied().unwrap_or(0) > 0 {
            continue;
        }
        if declared_targets.iter().any(|declared| {
            declaration_covers(declared, &sv.display_name) || declaration_covers(declared, sid)
        }) {
            continue;
        }
        if store
            .and_then(|s| s.runtime_edges_to(sid).ok())
            .is_some_and(|edges| edges.iter().any(|e| e.from != *sid))
        {
            continue;
        }

        let was_created = !before.symbols.get(sid).is_some_and(|old| old.alive);
        let lost_last_caller =
            !was_created && in_degree_before.get(sid.as_str()).copied().unwrap_or(0) > 0;
        if !was_created && !lost_last_caller {
            continue;
        }

        let summary = if was_created {
            format!(
                "New callable `{}` in `{path}` has 0 callers in the live call graph",
                sv.display_name
            )
        } else {
            format!(
                "Callable `{}` in `{path}` is newly orphaned (lost its last caller)",
                sv.display_name
            )
        };
        signals.push(BloatSignal {
            kind: BloatSignalKind::OrphanSymbol,
            severity,
            summary,
            container_paths: vec![path.to_owned()],
            symbol_ids: vec![sid.clone()],
            related_symbol_ids: Vec::new(),
            fix_hint: format!(
                "Wire `{}` into a caller, remove the dead symbol, or declare dynamic dispatch with `@sace-calls`.",
                sv.display_name
            ),
        });
    }
    signals
}

fn growth_threshold(
    lines: usize,
    max_lines: Option<usize>,
    warn_lines: Option<usize>,
    enforcement_severity: BloatSeverity,
) -> Option<(usize, BloatSeverity)> {
    if let Some(limit) = max_lines.filter(|limit| lines > *limit) {
        return Some((limit, enforcement_severity));
    }
    warn_lines
        .filter(|limit| lines > *limit)
        .map(|limit| (limit, BloatSeverity::Warn))
}

/// Detector 3: Container and symbol line-count growth ratchets (`O(C + S)`).
///
/// Growing a container/symbol above its configured limit fires; leaving it unchanged or shrinking
/// an already-oversized container/symbol always passes.
fn detect_growth_guardrails(
    before: &Snapshot,
    after: &Snapshot,
    options: &BloatPolicyOptions,
    severity: BloatSeverity,
) -> Vec<BloatSignal> {
    fn container_body_lines(snapshot: &Snapshot) -> BTreeMap<&str, usize> {
        let mut lines_by_container: BTreeMap<&str, usize> = BTreeMap::new();
        for (_, sv) in snapshot.live_symbols() {
            let entry = lines_by_container
                .entry(sv.container_id.as_str())
                .or_insert(0);
            *entry = entry.saturating_add(line_count(&sv.body));
        }
        lines_by_container
    }

    let mut signals = Vec::new();

    if options.max_container_lines.is_some() || options.warn_container_lines.is_some() {
        let after_body_lines = container_body_lines(after);
        let mut before_body_lines: Option<BTreeMap<&str, usize>> = None;

        for (cid, container) in &after.containers {
            let path = container.path_meta.as_str();
            if !matches_prefix(path, &options.path_prefix) {
                continue;
            }
            let after_lines = container
                .external_imports
                .len()
                .saturating_add(after_body_lines.get(cid.as_str()).copied().unwrap_or(0));
            let Some((limit, severity)) = growth_threshold(
                after_lines,
                options.max_container_lines,
                options.warn_container_lines,
                severity,
            ) else {
                continue;
            };
            let before_lines = if let Some(before_container) = before.containers.get(cid) {
                let before_map =
                    before_body_lines.get_or_insert_with(|| container_body_lines(before));
                before_container
                    .external_imports
                    .len()
                    .saturating_add(before_map.get(cid.as_str()).copied().unwrap_or(0))
            } else {
                0
            };
            if after_lines > before_lines {
                signals.push(BloatSignal {
                    kind: BloatSignalKind::ContainerGrowth,
                    severity,
                    summary: format!(
                        "Container `{path}` grew from {before_lines} to {after_lines} lines (limit: {limit})"
                    ),
                    container_paths: vec![path.to_owned()],
                    symbol_ids: Vec::new(),
                    related_symbol_ids: Vec::new(),
                    fix_hint: format!(
                        "Split `{path}` into smaller cohesive modules instead of growing it past {limit} lines."
                    ),
                });
            }
        }
    }

    if options.max_symbol_lines.is_some() || options.warn_symbol_lines.is_some() {
        for (sid, sv) in after.live_symbols() {
            let path = container_path(after, &sv.container_id);
            if !matches_prefix(path, &options.path_prefix) {
                continue;
            }
            let after_lines = line_count(&sv.body);
            let Some((limit, severity)) = growth_threshold(
                after_lines,
                options.max_symbol_lines,
                options.warn_symbol_lines,
                severity,
            ) else {
                continue;
            };
            let before_lines = before
                .symbols
                .get(sid)
                .filter(|old| old.alive)
                .map_or(0, |old| line_count(&old.body));
            if after_lines > before_lines {
                signals.push(BloatSignal {
                    kind: BloatSignalKind::SymbolGrowth,
                    severity,
                    summary: format!(
                        "Symbol `{}` in `{path}` grew from {before_lines} to {after_lines} lines (limit: {limit})",
                        sv.display_name
                    ),
                    container_paths: vec![path.to_owned()],
                    symbol_ids: vec![sid.clone()],
                    related_symbol_ids: Vec::new(),
                    fix_hint: format!(
                        "Extract focused helpers from `{}` instead of growing it past {limit} lines.",
                        sv.display_name
                    ),
                });
            }
        }
    }

    signals
}

#[cfg(test)]
mod tests {
    use super::*;
    use sace_model::{Container, Contract, DependencyEdge};

    fn make_container(id: &str, path: &str, members: &[&str]) -> Container {
        let mut c = Container::new(id, "generic", "module", path, false);
        c.members = members.iter().map(|s| (*s).to_owned()).collect();
        c.rehash();
        c
    }

    fn make_symbol(
        id: &str,
        container_id: &str,
        kind: &str,
        display_name: &str,
        visibility: &str,
        body: &str,
        refs: &[(&str, EdgeKind)],
    ) -> SymbolVersion {
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "generic".into(),
            kind: kind.into(),
            display_name: display_name.into(),
            namespace: "value".into(),
            container_id: container_id.into(),
            parent_id: None,
            visibility: visibility.into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new("generic", display_name),
            refs: refs
                .iter()
                .map(|(to, kind)| DependencyEdge {
                    to: (*to).into(),
                    kind: kind.clone(),
                })
                .collect(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        sv
    }

    fn snapshot_from(containers: Vec<Container>, symbols: Vec<SymbolVersion>) -> Snapshot {
        let cmap = containers
            .into_iter()
            .map(|c| (c.container_id.clone(), c))
            .collect();
        let smap = symbols
            .into_iter()
            .map(|s| (s.symbol_id.clone(), s))
            .collect();
        Snapshot::from_maps(smap, cmap)
    }

    #[test]
    fn duplicate_helper_detects_normalized_match_across_containers() {
        let existing = make_symbol(
            "sym_scratch_struct",
            "ctr_host",
            "fn",
            "sace_host::ScratchDir",
            "public",
            "fn ScratchDir() { return resolve_temp_path(config, prefix); }",
            &[],
        );
        let before = snapshot_from(
            vec![make_container(
                "ctr_host",
                "crates/sace-host/src/scratch",
                &["sym_scratch_struct"],
            )],
            vec![existing.clone()],
        );

        let new_exact = make_symbol(
            "sym_scratch_fn",
            "ctr_util",
            "fn",
            "scratch_dir",
            "private",
            "fn scratch_dir() { return resolve_temp_path(config, prefix); }",
            &[],
        );
        let new_prefixed = make_symbol(
            "sym_make_scratch_fn",
            "ctr_other",
            "fn",
            "make_scratch_dir",
            "private",
            "fn make_scratch_dir() { return resolve_temp_path(config, prefix); }",
            &[],
        );
        let after = snapshot_from(
            vec![
                make_container(
                    "ctr_host",
                    "crates/sace-host/src/scratch",
                    &["sym_scratch_struct"],
                ),
                make_container("ctr_util", "crates/app/src/util", &["sym_scratch_fn"]),
                make_container(
                    "ctr_other",
                    "crates/app/src/other",
                    &["sym_make_scratch_fn"],
                ),
            ],
            vec![existing, new_exact, new_prefixed],
        );

        let options = BloatPolicyOptions {
            enforcement: PolicyEnforcement::Warn,
            duplicate_helpers: true,
            ..BloatPolicyOptions::default()
        };
        let report = analyze_snapshots(&before, &after, None, &options);
        assert!(!report.blocked);
        assert_eq!(report.counts.duplicate_helpers, 2);
        assert!(report.signals.iter().all(|s| {
            s.kind == BloatSignalKind::DuplicateHelper
                && s.severity == BloatSeverity::Warn
                && s.related_symbol_ids.contains(&"sym_scratch_struct".into())
                && s.summary.contains("sace_host::ScratchDir")
        }));
    }

    #[test]
    fn same_name_with_unrelated_body_and_contract_is_not_a_duplicate() {
        let mut acme = make_symbol(
            "acme",
            "certificates",
            "method",
            "openOrder",
            "public",
            "openOrder(account, identifiers) { return acme.createCertificateOrder(account, identifiers); }",
            &[],
        );
        acme.contract = Contract::new("generic", "Account, Identifiers -> CertificateOrder");
        let mut sales = make_symbol(
            "sales",
            "orders",
            "function",
            "OpenOrder",
            "public",
            "OpenOrder(cart, customer) { return sales.submitPurchase(cart, customer); }",
            &[],
        );
        sales.contract = Contract::new("generic", "Cart, Customer -> SalesOrder");
        let before = snapshot_from(vec![], vec![acme.clone()]);
        let after = snapshot_from(vec![], vec![acme, sales]);
        let options = BloatPolicyOptions {
            duplicate_helpers: true,
            ..BloatPolicyOptions::default()
        };
        assert!(
            analyze_snapshots(&before, &after, None, &options)
                .signals
                .is_empty()
        );
    }

    #[test]
    fn report_includes_total_before_signal_cap() {
        let symbols = (0..MAX_BLOAT_SIGNALS + 5)
            .map(|index| {
                make_symbol(
                    &format!("symbol-{index}"),
                    "app",
                    "function",
                    "helper",
                    "private",
                    "first line\nsecond line",
                    &[],
                )
            })
            .collect();
        let after = snapshot_from(vec![], symbols);
        let options = BloatPolicyOptions {
            max_symbol_lines: Some(1),
            ..BloatPolicyOptions::default()
        };
        let report = analyze_snapshots(&Snapshot::default(), &after, None, &options);
        assert_eq!(report.signals.len(), MAX_BLOAT_SIGNALS);
        assert_eq!(report.total_signals, MAX_BLOAT_SIGNALS + 5);
        assert_eq!(report.counts.total, report.total_signals);
        assert!(report.truncated);
    }

    #[test]
    fn orphan_detection_flags_newly_orphaned_and_ignores_preexisting_or_deleted() {
        let caller = make_symbol(
            "sym_entry",
            "ctr_app",
            "fn",
            "main",
            "public",
            "fn main() { helper_a(); }",
            &[("sym_helper_a", EdgeKind::Calls)],
        );
        let helper_a = make_symbol(
            "sym_helper_a",
            "ctr_app",
            "fn",
            "helper_a",
            "private",
            "fn helper_a() {}",
            &[],
        );
        let legacy_dead = make_symbol(
            "sym_legacy_dead",
            "ctr_app",
            "fn",
            "legacy_dead",
            "private",
            "fn legacy_dead() {}",
            &[],
        );
        let before = snapshot_from(
            vec![make_container(
                "ctr_app",
                "src/app",
                &["sym_entry", "sym_helper_a", "sym_legacy_dead"],
            )],
            vec![caller, helper_a.clone(), legacy_dead.clone()],
        );

        // Refactor removes the call to helper_a (newly orphaned!), adds unreferenced new_dead,
        // adds exported_api (public, not flagged unless include_exported_orphans), and leaves
        // legacy_dead untouched (must NOT false-positive).
        let updated_caller = make_symbol(
            "sym_entry",
            "ctr_app",
            "fn",
            "main",
            "public",
            "fn main() {}",
            &[],
        );
        let new_dead = make_symbol(
            "sym_new_dead",
            "ctr_app",
            "fn",
            "unused_helper",
            "private",
            "fn unused_helper() {}",
            &[],
        );
        let exported_api = make_symbol(
            "sym_exported",
            "ctr_app",
            "fn",
            "public_api",
            "public",
            "pub fn public_api() {}",
            &[],
        );
        let after = snapshot_from(
            vec![make_container(
                "ctr_app",
                "src/app",
                &[
                    "sym_entry",
                    "sym_helper_a",
                    "sym_legacy_dead",
                    "sym_new_dead",
                    "sym_exported",
                ],
            )],
            vec![
                updated_caller,
                helper_a,
                legacy_dead,
                new_dead,
                exported_api,
            ],
        );

        let options = BloatPolicyOptions {
            enforcement: PolicyEnforcement::Warn,
            orphan_symbols: true,
            ..BloatPolicyOptions::default()
        };
        let report = analyze_snapshots(&before, &after, None, &options);
        let flagged: BTreeSet<&str> = report
            .signals
            .iter()
            .flat_map(|s| s.symbol_ids.iter().map(String::as_str))
            .collect();
        assert_eq!(flagged, BTreeSet::from(["sym_helper_a", "sym_new_dead"]));

        // Deleting helper_a & legacy_dead in a cleanup commit produces zero orphan signals.
        let cleaned = snapshot_from(
            vec![make_container("ctr_app", "src/app", &["sym_entry"])],
            vec![make_symbol(
                "sym_entry",
                "ctr_app",
                "fn",
                "main",
                "public",
                "fn main() {}",
                &[],
            )],
        );
        let cleanup_report = analyze_snapshots(&before, &cleaned, None, &options);
        assert!(cleanup_report.signals.is_empty(), "{cleanup_report:?}");
    }

    #[test]
    fn growth_guardrails_ratchet_allows_shrinking_and_flags_growing() {
        let big_body = (0..12)
            .map(|i| format!("let x{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n");
        let bigger_body = (0..15)
            .map(|i| format!("let x{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n");
        let smaller_body = (0..10)
            .map(|i| format!("let x{i} = {i};"))
            .collect::<Vec<_>>()
            .join("\n");

        let before = snapshot_from(
            vec![make_container("ctr_big", "src/monolith", &["sym_big"])],
            vec![make_symbol(
                "sym_big",
                "ctr_big",
                "fn",
                "process_all",
                "public",
                &big_body,
                &[],
            )],
        );
        let grown = snapshot_from(
            vec![make_container("ctr_big", "src/monolith", &["sym_big"])],
            vec![make_symbol(
                "sym_big",
                "ctr_big",
                "fn",
                "process_all",
                "public",
                &bigger_body,
                &[],
            )],
        );
        let shrunk = snapshot_from(
            vec![make_container("ctr_big", "src/monolith", &["sym_big"])],
            vec![make_symbol(
                "sym_big",
                "ctr_big",
                "fn",
                "process_all",
                "public",
                &smaller_body,
                &[],
            )],
        );

        let options = BloatPolicyOptions {
            enforcement: PolicyEnforcement::Error,
            max_container_lines: Some(8),
            max_symbol_lines: Some(8),
            ..BloatPolicyOptions::default()
        };

        let grown_report = analyze_snapshots(&before, &grown, None, &options);
        assert!(grown_report.blocked);
        assert_eq!(grown_report.counts.container_growth, 1);
        assert_eq!(grown_report.counts.symbol_growth, 1);
        assert!(
            grown_report
                .signals
                .iter()
                .all(|s| s.severity == BloatSeverity::Error)
        );

        // Even though shrunk is still 10 > 8 lines, shrinking strictly below 12 lines passes!
        let shrunk_report = analyze_snapshots(&before, &shrunk, None, &options);
        assert!(!shrunk_report.blocked);
        assert!(shrunk_report.signals.is_empty(), "{shrunk_report:?}");
    }

    #[test]
    fn growth_warning_thresholds_remain_advisory_in_error_mode() {
        let snapshot = |lines| {
            snapshot_from(
                vec![make_container("ctr", "src/module", &["sym"])],
                vec![make_symbol(
                    "sym",
                    "ctr",
                    "fn",
                    "process",
                    "public",
                    &"statement\n".repeat(lines),
                    &[],
                )],
            )
        };
        let policy = RepoPolicy {
            enforcement: Some(PolicyEnforcement::Error),
            duplicate_helpers: Some(false),
            orphan_symbols: Some(false),
            warn_container_lines: Some(3),
            warn_symbol_lines: Some(3),
            ..RepoPolicy::default()
        };
        let before = snapshot(3);
        let warning_only = BloatPolicyOptions::from_repo_policy(&policy);
        assert!(warning_only.any_enabled());
        let report = analyze_snapshots(&before, &snapshot(6), None, &warning_only);
        assert!(!report.blocked);
        assert_eq!(report.counts.container_growth, 1);
        assert_eq!(report.counts.symbol_growth, 1);
        assert!(
            report
                .signals
                .iter()
                .all(|s| s.severity == BloatSeverity::Warn)
        );

        let dual = BloatPolicyOptions {
            max_container_lines: Some(10),
            max_symbol_lines: Some(6),
            ..warning_only
        };
        assert!(
            analyze_snapshots(&snapshot(2), &before, None, &dual)
                .signals
                .is_empty()
        );
        let at_cap = analyze_snapshots(&before, &snapshot(6), None, &dual);
        assert!(!at_cap.blocked);
        assert_eq!(at_cap.signals.len(), 2);
        assert!(
            at_cap
                .signals
                .iter()
                .all(|s| s.severity == BloatSeverity::Warn)
        );

        let mixed = analyze_snapshots(&before, &snapshot(7), None, &dual);
        assert!(mixed.blocked);
        assert_eq!(mixed.signals.len(), 2);
        assert_eq!(mixed.signals[0].severity, BloatSeverity::Warn);
        assert_eq!(mixed.signals[1].severity, BloatSeverity::Error);
    }

    #[test]
    fn is_test_path_matches_extension_agnostic_test_paths() {
        for test_path in [
            "src/foo_test.ts",
            "pkg/test_bar.py",
            "app/baz_spec.rb",
            "crates/app/src/qux_test.rs",
            "pkg/handler_test.go",
            "ui/button.test.tsx",
            "ui/button.spec.js",
            "src/tests/helpers.rs",
            "src/test/Util.java",
            "web/__tests__/store.ts",
            "ruby/spec/model.rb",
            "ruby/specs/model.rb",
            "pkg\\windows_test.go",
            "src/foo_test",
        ] {
            assert!(
                is_test_path(test_path),
                "expected `{test_path}` to be classified as a test path"
            );
        }

        for non_test_path in [
            "src/foo.rs",
            "src/contest.rs",
            "src/latest.go",
            "src/testing_helpers.py",
            "src/inspector.ts",
            "src/spec_builder.rb",
            "src/protest_handler.ts",
            "",
        ] {
            assert!(
                !is_test_path(non_test_path),
                "expected `{non_test_path}` NOT to be classified as a test path"
            );
        }
    }

    #[test]
    fn growth_guardrails_scales_linearly_across_many_containers_and_symbols() {
        let container_count = 500usize;
        let symbols_per_container = 4usize;
        let small_body = "let a = 1;\nlet b = 2;";
        let oversized_before_body =
            "let x = 1;\nlet x = 2;\nlet x = 3;\nlet x = 4;\nlet x = 5;\nlet x = 6;";
        let shrunk_after_body = "let x = 1;\nlet x = 2;\nlet x = 3;\nlet x = 4;\nlet x = 5;";
        let grown_after_body =
            "let x = 1;\nlet x = 2;\nlet x = 3;\nlet x = 4;\nlet x = 5;\nlet x = 6;\nlet x = 7;";

        let mut before_containers = Vec::with_capacity(container_count);
        let mut after_containers = Vec::with_capacity(container_count);
        let mut before_symbols = Vec::with_capacity(container_count * symbols_per_container);
        let mut after_symbols = Vec::with_capacity(container_count * symbols_per_container);

        for c_idx in 0..container_count {
            let cid = format!("ctr_{c_idx:04}");
            let path = format!("src/mod_{c_idx:04}");
            let mut member_ids = Vec::with_capacity(symbols_per_container);

            for s_idx in 0..symbols_per_container {
                let sid = format!("sym_{c_idx:04}_{s_idx}");
                let (before_body, after_body) = match c_idx {
                    0 => (oversized_before_body, shrunk_after_body),
                    1 => (oversized_before_body, grown_after_body),
                    _ => (small_body, small_body),
                };
                before_symbols.push(make_symbol(
                    &sid,
                    &cid,
                    "fn",
                    &format!("fn_{c_idx}_{s_idx}"),
                    "private",
                    before_body,
                    &[],
                ));
                after_symbols.push(make_symbol(
                    &sid,
                    &cid,
                    "fn",
                    &format!("fn_{c_idx}_{s_idx}"),
                    "private",
                    after_body,
                    &[],
                ));
                member_ids.push(sid);
            }

            let member_refs: Vec<&str> = member_ids.iter().map(String::as_str).collect();
            let mut before_c = make_container(&cid, &path, &member_refs);
            let mut after_c = make_container(&cid, &path, &member_refs);
            if c_idx == 1 {
                before_c.external_imports = vec!["dep_a".into(), "dep_b".into()];
                before_c.rehash();
                after_c.external_imports = vec!["dep_a".into(), "dep_b".into()];
                after_c.rehash();
            }
            before_containers.push(before_c);
            after_containers.push(after_c);
        }

        let before = snapshot_from(before_containers, before_symbols);
        let after = snapshot_from(after_containers, after_symbols);

        assert_eq!(container_line_count(&before, "ctr_0001"), 26);
        assert_eq!(container_line_count(&after, "ctr_0001"), 30);

        let options = BloatPolicyOptions {
            enforcement: PolicyEnforcement::Error,
            max_container_lines: Some(16),
            ..BloatPolicyOptions::default()
        };

        let report = analyze_snapshots(&before, &after, None, &options);
        assert!(report.blocked);
        assert_eq!(report.counts.container_growth, 1);
        assert_eq!(report.signals.len(), 1);
        let signal = &report.signals[0];
        assert_eq!(signal.kind, BloatSignalKind::ContainerGrowth);
        assert_eq!(signal.container_paths, vec!["src/mod_0001".to_owned()]);
        assert!(
            signal.summary.contains("from 26 to 30 lines"),
            "{}",
            signal.summary
        );
    }
}

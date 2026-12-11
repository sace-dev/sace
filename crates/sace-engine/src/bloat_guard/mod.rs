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

use crate::adapter::LanguageAdapter;
use crate::commit::{CommitError, TxHandle, apply_overlay_full};
use crate::store::{ObjectStore, StoreError};
use sace_model::{
    PolicyEnforcement, PolicyViolation, RepoPolicy, Snapshot, SymbolId, SymbolVersion,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Cap on emitted signals per report to keep responses bounded.
const MAX_BLOAT_SIGNALS: usize = 64;

mod detectors;
mod relocation;

#[cfg(test)]
use detectors::is_test_path;
pub(crate) use detectors::is_test_symbol;
pub use detectors::{
    base_name, container_line_count, helper_normalization_keys, line_count, name_tokens,
};
use detectors::{
    container_path, detect_duplicate_helpers, detect_growth_guardrails, detect_micro_spillovers,
    detect_orphan_symbols, is_helper_kind, is_spillover_candidate_path, matches_prefix,
};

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
    /// A newly created tiny non-entrypoint container sits next to a near-cap sibling container.
    MicroSpillover,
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
            Self::MicroSpillover => "min_spillover_lines",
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
    #[serde(default)]
    pub micro_spillovers: usize,
    pub total: usize,
}

/// Summary report returned by [`analyze_snapshots`] and surfaced in SGP tools.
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
    pub min_spillover_lines: Option<usize>,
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
            min_spillover_lines: policy.min_spillover_lines,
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
            || self.min_spillover_lines.is_some()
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
    if options.min_spillover_lines.is_some()
        && (options.max_container_lines.is_some() || options.warn_container_lines.is_some())
        && !after.snapshot_id.is_empty()
        && after.containers.iter().any(|(cid, container)| {
            !before.containers.contains_key(cid)
                && matches_prefix(&container.path_meta, &options.path_prefix)
                && is_spillover_candidate_path(&container.path_meta)
        })
    {
        let full = store.get_snapshot(&after.snapshot_id)?;
        for (cid, container) in full.containers {
            if !after.containers.contains_key(&cid) {
                peers.containers.entry(cid).or_insert(container);
            }
        }
        for (sid, symbol) in full.symbols {
            if !after.symbols.contains_key(&sid) {
                peers.symbols.entry(sid).or_insert(symbol);
            }
        }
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
    signals.extend(detect_micro_spillovers(
        before, after, peers, options, severity,
    ));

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
            BloatSignalKind::MicroSpillover => counts.micro_spillovers += 1,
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
/// `policy.effective_enforcement() == PolicyEnforcement::Error`, as `commit`, `preview_tx` and
/// `rebase_tx` do: every guardrail, `min_spillover_lines` included.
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
    // @sace-calls enforce_tx_bloat_policy
    enforce_tx_bloat_policy(store, tx, head_snapshot_id, derived, policy, adapter, true)
}

/// [`check_tx_bloat_policy`] for one staging call. `min_spillover_lines` judges a finished file,
/// so it waits for `commit` / `preview_tx`: a file created header-first, or filled in over
/// several staging calls, is not refused while it is still half-populated.
///
/// # Errors
/// As [`check_tx_bloat_policy`], minus the `min_spillover_lines` denial.
pub(crate) fn check_staged_tx_bloat_policy(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    head_snapshot_id: &str,
    derived: &BTreeMap<SymbolId, SymbolVersion>,
    policy: &RepoPolicy,
    adapter: Option<&dyn LanguageAdapter>,
) -> Result<(), CommitError> {
    // @sace-calls enforce_tx_bloat_policy
    enforce_tx_bloat_policy(store, tx, head_snapshot_id, derived, policy, adapter, false)
}

/// Shared body of [`check_tx_bloat_policy`] (`at_commit`) and
/// [`check_staged_tx_bloat_policy`] (staging: no `min_spillover_lines`).
fn enforce_tx_bloat_policy(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    head_snapshot_id: &str,
    derived: &BTreeMap<SymbolId, SymbolVersion>,
    policy: &RepoPolicy,
    adapter: Option<&dyn LanguageAdapter>,
    at_commit: bool,
) -> Result<(), CommitError> {
    if policy.effective_enforcement() != PolicyEnforcement::Error
        || !policy.has_active_bloat_checks()
    {
        return Ok(());
    }
    let options = BloatPolicyOptions {
        warn_container_lines: None,
        warn_symbol_lines: None,
        min_spillover_lines: policy.min_spillover_lines.filter(|_| at_commit),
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

#[cfg(test)]
mod tests;

mod member_calls;

#[cfg(test)]
mod duplicate_scope_tests;

#[cfg(test)]
mod spillover_tests;

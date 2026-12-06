//! Repository write policy and authenticated caller scope.

use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// Repository-wide rules for staged writes and opt-in symbol-graph bloat prevention.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RepoPolicy {
    pub protected_paths: Vec<String>,
    pub deny_delete_symbol_kinds: Vec<String>,
    pub deny_test_weakening: bool,
    #[serde(alias = "forbid_import")]
    pub forbid_imports: Vec<ForbidImportRule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_only: Vec<AllowOnlyRule>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seal_inbound_to: Vec<SealInboundRule>,
    #[serde(alias = "forbid_pattern")]
    pub forbid_patterns: Vec<ForbidPatternRule>,
    #[serde(default, alias = "forbid_term", skip_serializing_if = "Vec::is_empty")]
    pub forbid_terms: Vec<ForbidTermRule>,
    #[serde(default, alias = "cleanup", skip_serializing_if = "Vec::is_empty")]
    pub cleanups: Vec<CleanupGate>,
    #[serde(default, alias = "adapter_rule", skip_serializing_if = "Vec::is_empty")]
    pub adapter_rules: Vec<AdapterRulePolicy>,
    /// Branch protection rules governing direct writes, deletes, and bound review merges (#25).
    #[serde(
        default,
        alias = "branch_protection",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub branch_protections: Vec<crate::BranchProtection>,
    /// Enforcement mode for bloat guardrails (`"warn"` | `"error"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enforcement: Option<PolicyEnforcement>,
    /// Flag newly introduced helper symbols that overlap existing repo symbols.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duplicate_helpers: Option<bool>,
    /// Flag newly orphaned non-exported callable symbols via the live call graph.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orphan_symbols: Option<bool>,
    /// Optional container line-count growth ratchet (growing above limit flags; shrinking passes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_container_lines: Option<usize>,
    /// Optional symbol line-count growth ratchet (growing above limit flags; shrinking passes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_symbol_lines: Option<usize>,
    /// Advisory threshold for container growth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warn_container_lines: Option<usize>,
    /// Advisory threshold for symbol growth.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warn_symbol_lines: Option<usize>,
}

/// Prohibits dependency prefixes in matching repository-relative paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForbidImportRule {
    pub id: String,
    pub from: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    pub to: Vec<String>,
}

/// Restricts matching repository-relative paths to importing only allowed dependency prefixes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllowOnlyRule {
    pub id: String,
    pub from: Vec<String>,
    pub allow: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Seals matching targets so only allowed repository-relative caller paths may import or depend on them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealInboundRule {
    pub id: String,
    pub target: Vec<String>,
    pub allow_from: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Prohibits literal substrings in symbol bodies at matching paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForbidPatternRule {
    pub id: String,
    pub paths: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    pub patterns: Vec<String>,
}

/// Repository text inspected by literal term rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TermScope {
    Paths,
    Symbols,
    Contents,
}

impl TermScope {
    /// The default scopes for a term rule.
    #[must_use]
    pub fn all() -> Vec<Self> {
        vec![Self::Paths, Self::Symbols, Self::Contents]
    }
}

/// Permanently prohibits literal terms in matching repository paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForbidTermRule {
    pub id: String,
    #[serde(alias = "term", deserialize_with = "string_or_vec")]
    pub terms: Vec<String>,
    #[serde(default = "default_true")]
    pub case_insensitive: bool,
    #[serde(default = "TermScope::all")]
    pub scopes: Vec<TermScope>,
    #[serde(default = "default_all_paths")]
    pub paths: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

/// Ratchets literal term occurrences while a repository cleanup is active.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CleanupGate {
    pub id: String,
    #[serde(deserialize_with = "string_or_vec", alias = "terms", alias = "term")]
    pub forbid: Vec<String>,
    #[serde(default = "default_true")]
    pub case_insensitive: bool,
    #[serde(default = "TermScope::all")]
    pub scopes: Vec<TermScope>,
    #[serde(default = "default_all_paths")]
    pub paths: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default = "default_true")]
    pub auto_retire: bool,
}

/// Called by Serde's generated policy deserializer.
const fn default_true() -> bool {
    // @sace-calls default_true
    true
}

/// Called by Serde's generated policy deserializer.
fn default_all_paths() -> Vec<String> {
    // @sace-calls default_all_paths
    vec!["**".to_owned()]
}

/// Called by Serde's generated policy deserializer.
fn string_or_vec<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    // @sace-calls string_or_vec
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }

    Ok(match OneOrMany::deserialize(deserializer)? {
        OneOrMany::One(term) => vec![term],
        OneOrMany::Many(terms) => terms,
    })
}

/// One occurrence of a forbidden term.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupViolation {
    pub scope: TermScope,
    pub path: String,
    pub symbol_id: Option<String>,
    pub symbol_name: Option<String>,
    pub matched_term: String,
    pub line: Option<usize>,
}

/// Exact counts and a bounded list of occurrences for one cleanup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupItemReport {
    pub id: String,
    pub forbid: Vec<String>,
    pub remaining: usize,
    pub container_count: usize,
    pub by_directory: BTreeMap<String, usize>,
    pub violations: Vec<CleanupViolation>,
    pub truncated: bool,
    pub complete: bool,
    pub auto_retire: bool,
}

/// Cleanup progress for the selected gates in a snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupReport {
    pub cleanups: Vec<CleanupItemReport>,
    pub total_remaining: usize,
    pub ready_to_retire: Vec<String>,
}

/// Selects adapter advisory codes in matching repository-relative paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdapterRulePolicy {
    pub id: String,
    pub paths: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    pub rules: Vec<String>,
    pub enforcement: AdapterRuleEnforcement,
}

/// Disposition of a matching advisory, ordered from least to most strict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AdapterRuleEnforcement {
    Off,
    Warn,
    Error,
}

/// Trusted, server-supplied scope of the caller for one write request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerPolicyScope {
    pub agent_id: String,
    pub is_admin: bool,
    pub allow_protected: bool,
    pub allow_paths: Vec<String>,
    pub deny_paths: Vec<String>,
}

impl CallerPolicyScope {
    /// Scope for trusted embedders without an authentication layer.
    #[must_use]
    pub fn unrestricted_admin() -> Self {
        Self {
            is_admin: true,
            allow_protected: true,
            ..Self::default()
        }
    }
}

/// Machine-readable denial with a remediation hint for the caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyViolation {
    pub rule_id: String,
    pub code: String,
    pub path: String,
    pub symbol_id: Option<String>,
    pub reason: String,
    pub fix_hint: String,
}

impl fmt::Display for PolicyViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "policy_denied [{}] {}: {}. {}",
            self.rule_id, self.path, self.reason, self.fix_hint
        )
    }
}

/// Enforcement mode for opt-in symbol-graph bloat guardrails (`[policy]` in `sace.toml`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyEnforcement {
    /// Emit advisory warnings without blocking commits (default).
    #[default]
    Warn,
    /// Fail-closed: reject commits that violate active bloat guardrails.
    Error,
}

impl RepoPolicy {
    /// Whether any symbol-graph bloat guardrail key is explicitly configured in `[policy]`.
    #[must_use]
    pub const fn bloat_policy_enabled(&self) -> bool {
        self.enforcement.is_some()
            || self.duplicate_helpers.is_some()
            || self.orphan_symbols.is_some()
            || self.max_container_lines.is_some()
            || self.max_symbol_lines.is_some()
            || self.warn_container_lines.is_some()
            || self.warn_symbol_lines.is_some()
    }

    /// Effective enforcement mode for bloat guardrails (`Warn` unless configured as `Error`).
    #[must_use]
    pub const fn effective_enforcement(&self) -> PolicyEnforcement {
        match self.enforcement {
            Some(mode) => mode,
            None => PolicyEnforcement::Warn,
        }
    }

    /// Whether whole-repo duplicate-helper detection is enabled under this policy.
    #[must_use]
    pub const fn duplicate_helpers_enabled(&self) -> bool {
        match self.duplicate_helpers {
            Some(enabled) => enabled,
            None => self.bloat_policy_enabled(),
        }
    }

    /// Whether call-graph orphan-symbol detection is enabled under this policy.
    #[must_use]
    pub const fn orphan_symbols_enabled(&self) -> bool {
        match self.orphan_symbols {
            Some(enabled) => enabled,
            None => self.bloat_policy_enabled(),
        }
    }

    /// Whether at least one bloat check is active under this policy.
    #[must_use]
    pub const fn has_active_bloat_checks(&self) -> bool {
        self.duplicate_helpers_enabled()
            || self.orphan_symbols_enabled()
            || self.max_container_lines.is_some()
            || self.max_symbol_lines.is_some()
            || self.warn_container_lines.is_some()
            || self.warn_symbol_lines.is_some()
    }
}

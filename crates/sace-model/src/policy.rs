//! Repository write policy and authenticated caller scope.

use serde::{Deserialize, Serialize};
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
    #[serde(alias = "forbid_pattern")]
    pub forbid_patterns: Vec<ForbidPatternRule>,
    #[serde(default, alias = "adapter_rule", skip_serializing_if = "Vec::is_empty")]
    pub adapter_rules: Vec<AdapterRulePolicy>,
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
    pub to: Vec<String>,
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

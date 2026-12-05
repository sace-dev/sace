//! MCP response token-budget estimator and structured truncation guard.
//!
//! One unbounded tool reply (`search_symbols`, `grep_graph`, `read_container` with bodies, ...)
//! can exceed an agent's whole context window. [`TokenBudget`] estimates the token cost of a JSON
//! reply from its exact compact serialized size and enforces two configurable ceilings, each
//! given in bytes AND in tokens (the tighter one wins):
//!
//! - **soft**: advisory. A reply over it is returned untouched with
//!   [`BudgetStatus::OverSoftLimit`] so the caller can attach a non-blocking warning.
//! - **hard**: enforced. A reply over it is cut down structurally, largest site first, until it
//!   fits: arrays keep a prefix of their items, strings keep a prefix of their text (cut on a
//!   UTF-8 boundary, suffixed with `...[truncated N bytes]`) and, only when nothing else can
//!   shrink, nested objects keep their first entries. The root object then carries
//!   `{ "truncated": true, "omitted_items": N, "total_bytes": B, "continuation_hint": "...",
//!   "truncation": {...} }` where `truncation.sites` lists every cut as an RFC 6901 JSON Pointer.
//!   A reply that cannot be cut down structurally is replaced by the marker alone
//!   ([`BudgetStatus::Replaced`]). Either way the reply stays valid JSON.
//!
//! Everything is deterministic (no clock, no hash order): the same reply and budget always
//! produce the same output, byte for byte.

#![forbid(unsafe_code)]

use serde::Serialize;
use serde_json::{Map, Value, json};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Average UTF-8 bytes per token assumed for compact JSON tool replies. BPE tokenizers average
/// roughly 3.5 to 4.5 bytes per token on identifier-heavy JSON; 4 keeps the estimate useful for
/// budgeting without a tokenizer dependency.
pub const DEFAULT_BYTES_PER_TOKEN: usize = 4;

/// Continuation hint written into the marker when the caller passes an empty one.
pub const DEFAULT_CONTINUATION_HINT: &str = "the reply exceeded the response token budget and was \
     truncated; re-run the tool with a narrower query, a smaller limit or a more specific id to \
     read the omitted part";

/// Environment variable overriding the server-wide hard response ceiling, in bytes: unset, blank
/// or unparsable keeps [`TokenBudget::default`], `0` turns the guard off ([`budget_from_setting`]).
pub const RESPONSE_BUDGET_ENV: &str = "SACE_MCP_MAX_RESPONSE_BYTES";

/// Root keys the truncation marker adds. A reply that is not an object, or already uses one of
/// these keys, is wrapped as `{"value": <reply>}` before it is cut down.
const MARKER_KEYS: [&str; 5] = [
    "continuation_hint",
    "omitted_items",
    "total_bytes",
    "truncated",
    "truncation",
];

/// Key of the envelope wrapping a reply the marker cannot be merged into.
const ENVELOPE_KEY: &str = "value";

/// At most this many cut sites are listed in the marker (`truncation.unlisted_sites` counts the
/// rest); [`BudgetReport::sites`] always lists all of them.
const MAX_LISTED_SITES: usize = 16;

/// Upper bound on scan-and-shrink passes. Every pass that makes progress strictly shrinks the
/// reply and one or two passes normally suffice; the bound only guarantees termination.
const MAX_SHRINK_PASSES: usize = 64;

/// Upper bound on the length of [`string_cut_suffix`] (its ASCII text plus the widest `usize`).
const MAX_SUFFIX_LEN: usize = 48;

/// Configurable ceilings of a [`TokenBudget`], validated by [`TokenBudget::new`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct BudgetLimits {
    /// Advisory ceiling on the compact serialized reply, in bytes.
    pub soft_max_bytes: usize,
    /// Enforced ceiling on the compact serialized reply, in bytes.
    pub hard_max_bytes: usize,
    /// Advisory ceiling on the estimated reply size, in tokens.
    pub soft_max_tokens: usize,
    /// Enforced ceiling on the estimated reply size, in tokens.
    pub hard_max_tokens: usize,
    /// Bytes per estimated token (at least 1).
    pub bytes_per_token: usize,
    /// Arrays and nested objects are never cut below this many entries.
    pub min_items: usize,
    /// Strings are never cut below this many bytes of their original text.
    pub min_string_bytes: usize,
}

impl Default for BudgetLimits {
    /// 10k soft / 25k hard tokens (the common MCP client output cap), with byte ceilings above
    /// them so the token ceilings govern at the default 4 bytes per token.
    fn default() -> Self {
        Self {
            soft_max_bytes: 64 * 1024,
            hard_max_bytes: 128 * 1024,
            soft_max_tokens: 10_000,
            hard_max_tokens: 25_000,
            bytes_per_token: DEFAULT_BYTES_PER_TOKEN,
            min_items: 1,
            min_string_bytes: 256,
        }
    }
}

/// Why [`TokenBudget::new`] refused a [`BudgetLimits`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BudgetConfigError {
    /// `bytes_per_token` is 0.
    ZeroBytesPerToken,
    /// `hard_max_bytes` or `hard_max_tokens` is 0.
    ZeroHardLimit,
    /// A soft ceiling is above its hard ceiling.
    SoftAboveHard {
        /// `"bytes"` or `"tokens"`.
        unit: &'static str,
        /// The soft ceiling.
        soft: usize,
        /// The hard ceiling.
        hard: usize,
    },
}

impl fmt::Display for BudgetConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ZeroBytesPerToken => f.write_str("bytes_per_token must be at least 1"),
            Self::ZeroHardLimit => {
                f.write_str("hard_max_bytes and hard_max_tokens must be at least 1")
            }
            Self::SoftAboveHard { unit, soft, hard } => write!(
                f,
                "soft ceiling ({soft} {unit}) is above the hard ceiling ({hard} {unit})"
            ),
        }
    }
}

impl std::error::Error for BudgetConfigError {}

/// Where a reply stands against a [`TokenBudget`] ([`TokenBudget::measure`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetCheck {
    /// At or under the soft ceiling.
    WithinBudget,
    /// Over the soft ceiling, at or under the hard one.
    OverSoftLimit,
    /// Over the hard ceiling: [`TokenBudget::enforce`] would cut it down.
    OverHardLimit,
}

/// Size of a reply and its standing against a [`TokenBudget`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct BudgetMeasurement {
    /// Exact compact serialized size, in bytes.
    pub bytes: usize,
    /// Estimated size, in tokens.
    pub estimated_tokens: usize,
    /// Standing against the soft and hard ceilings.
    pub check: BudgetCheck,
}

/// What [`TokenBudget::enforce`] did to a reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetStatus {
    /// At or under the soft ceiling: returned untouched.
    WithinBudget,
    /// Over the soft ceiling, at or under the hard one: returned untouched (advisory only).
    OverSoftLimit,
    /// Over the hard ceiling: cut down structurally and marked.
    Truncated,
    /// Over the hard ceiling and irreducible: replaced by the truncation marker alone.
    Replaced,
}

/// Kind of a cut site; it also fixes the unit of [`TruncationSite::kept`] and
/// [`TruncationSite::omitted`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SiteKind {
    /// An array (unit: items).
    Array,
    /// A nested object (unit: entries).
    Object,
    /// A string (unit: bytes of the original UTF-8 text).
    String,
}

impl SiteKind {
    /// Stable lowercase name, as serialized.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Array => "array",
            Self::Object => "object",
            Self::String => "string",
        }
    }
}

/// One cut made by [`TokenBudget::enforce`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TruncationSite {
    /// RFC 6901 JSON Pointer of the cut value in the returned reply.
    pub pointer: String,
    /// Kind of the cut value.
    pub kind: SiteKind,
    /// Items, entries or bytes kept.
    pub kept: usize,
    /// Items, entries or bytes omitted.
    pub omitted: usize,
}

/// Outcome of [`TokenBudget::enforce`], serializable as a warning payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BudgetReport {
    /// What was done to the reply.
    pub status: BudgetStatus,
    /// Compact serialized size of the reply as given, in bytes.
    pub original_bytes: usize,
    /// Estimated size of the reply as given, in tokens.
    pub original_tokens: usize,
    /// Compact serialized size of the returned reply, in bytes.
    pub final_bytes: usize,
    /// Estimated size of the returned reply, in tokens.
    pub final_tokens: usize,
    /// Array items plus object entries omitted (1 when the whole reply was replaced).
    pub omitted_items: usize,
    /// Bytes of string text omitted.
    pub omitted_string_bytes: usize,
    /// Every cut, ordered by pointer.
    pub sites: Vec<TruncationSite>,
}

impl BudgetReport {
    /// Whether the returned reply differs from the one given.
    pub fn is_truncated(&self) -> bool {
        matches!(
            self.status,
            BudgetStatus::Truncated | BudgetStatus::Replaced
        )
    }

    /// One-line human advisory for a warnings channel (`None` when within budget).
    pub fn advisory(&self) -> Option<String> {
        let (bytes, tokens) = (self.original_bytes, self.original_tokens);
        match self.status {
            BudgetStatus::WithinBudget => None,
            BudgetStatus::OverSoftLimit => Some(format!(
                "reply is ~{tokens} tokens ({bytes} bytes), over the soft response budget; \
                 prefer a narrower query or a smaller limit"
            )),
            BudgetStatus::Truncated => Some(format!(
                "reply was ~{tokens} tokens ({bytes} bytes) and was truncated to ~{} tokens: {} \
                 entries and {} string bytes omitted at {} site(s)",
                self.final_tokens,
                self.omitted_items,
                self.omitted_string_bytes,
                self.sites.len()
            )),
            BudgetStatus::Replaced => Some(format!(
                "reply was ~{tokens} tokens ({bytes} bytes) and could not be cut down \
                 structurally; it was replaced by a truncation marker"
            )),
        }
    }
}

/// A reply after [`TokenBudget::enforce`] and what was done to it.
#[derive(Debug, Clone, PartialEq)]
pub struct GuardedReply {
    /// The reply to send: untouched, cut down and marked, or the marker alone.
    pub value: Value,
    /// What was done.
    pub report: BudgetReport,
}

/// Validated response budget: effective soft and hard ceilings in bytes, each the tighter of the
/// byte ceiling and the token ceiling times `bytes_per_token`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenBudget {
    limits: BudgetLimits,
    soft_bytes: usize,
    hard_bytes: usize,
}

impl Default for TokenBudget {
    fn default() -> Self {
        Self::from_valid(BudgetLimits::default())
    }
}

impl TokenBudget {
    /// Validates `limits`: `bytes_per_token` and both hard ceilings at least 1, every soft
    /// ceiling at or under its hard ceiling.
    pub fn new(limits: BudgetLimits) -> Result<Self, BudgetConfigError> {
        if limits.bytes_per_token == 0 {
            return Err(BudgetConfigError::ZeroBytesPerToken);
        }
        if limits.hard_max_bytes == 0 || limits.hard_max_tokens == 0 {
            return Err(BudgetConfigError::ZeroHardLimit);
        }
        if limits.soft_max_bytes > limits.hard_max_bytes {
            return Err(BudgetConfigError::SoftAboveHard {
                unit: "bytes",
                soft: limits.soft_max_bytes,
                hard: limits.hard_max_bytes,
            });
        }
        if limits.soft_max_tokens > limits.hard_max_tokens {
            return Err(BudgetConfigError::SoftAboveHard {
                unit: "tokens",
                soft: limits.soft_max_tokens,
                hard: limits.hard_max_tokens,
            });
        }
        Ok(Self::from_valid(limits))
    }

    /// The default limits with an effective hard ceiling of exactly `hard_bytes`: the hard token
    /// ceiling moves with it (so a ceiling above the default is not capped by the default token
    /// ceiling) and both soft ceilings are clamped under their hard ones. Refused only for 0.
    pub fn with_hard_bytes(hard_bytes: usize) -> Result<Self, BudgetConfigError> {
        let defaults = BudgetLimits::default();
        let hard_max_tokens = hard_bytes.div_ceil(defaults.bytes_per_token);
        Self::new(BudgetLimits {
            soft_max_bytes: defaults.soft_max_bytes.min(hard_bytes),
            hard_max_bytes: hard_bytes,
            soft_max_tokens: defaults.soft_max_tokens.min(hard_max_tokens),
            hard_max_tokens,
            ..defaults
        })
    }

    /// Effective ceilings of already validated `limits`.
    fn from_valid(limits: BudgetLimits) -> Self {
        let ceiling =
            |bytes: usize, tokens: usize| bytes.min(tokens.saturating_mul(limits.bytes_per_token));
        Self {
            limits,
            soft_bytes: ceiling(limits.soft_max_bytes, limits.soft_max_tokens),
            hard_bytes: ceiling(limits.hard_max_bytes, limits.hard_max_tokens),
        }
    }

    /// The limits this budget was built from.
    pub fn limits(&self) -> BudgetLimits {
        self.limits
    }

    /// Effective soft ceiling, in bytes.
    pub fn soft_ceiling_bytes(&self) -> usize {
        self.soft_bytes
    }

    /// Effective hard ceiling, in bytes.
    pub fn hard_ceiling_bytes(&self) -> usize {
        self.hard_bytes
    }

    /// Estimated tokens of `bytes` serialized bytes (rounded up).
    pub fn tokens_for_bytes(&self, bytes: usize) -> usize {
        bytes.div_ceil(self.limits.bytes_per_token.max(1))
    }

    /// Estimated tokens of `value` serialized compactly.
    pub fn estimate_tokens(&self, value: &Value) -> usize {
        self.tokens_for_bytes(serialized_len(value))
    }

    /// Size of `value` and its standing against the soft and hard ceilings.
    pub fn measure(&self, value: &Value) -> BudgetMeasurement {
        let bytes = serialized_len(value);
        let check = if bytes <= self.soft_bytes {
            BudgetCheck::WithinBudget
        } else if bytes <= self.hard_bytes {
            BudgetCheck::OverSoftLimit
        } else {
            BudgetCheck::OverHardLimit
        };
        BudgetMeasurement {
            bytes,
            estimated_tokens: self.tokens_for_bytes(bytes),
            check,
        }
    }

    /// Returns `value` untouched when it is at or under the hard ceiling; otherwise cuts it down
    /// structurally (largest arrays and strings first, nested objects only when nothing else can
    /// shrink) and merges the truncation marker, carrying `continuation_hint` (or
    /// [`DEFAULT_CONTINUATION_HINT`] when blank), into its root object. A reply that still cannot
    /// fit is replaced by the marker alone; for a hard ceiling smaller than that marker the
    /// marker is returned anyway, as the smallest meaningful reply.
    pub fn enforce(&self, value: Value, continuation_hint: &str) -> GuardedReply {
        let measured = self.measure(&value);
        let status = match measured.check {
            BudgetCheck::WithinBudget => Some(BudgetStatus::WithinBudget),
            BudgetCheck::OverSoftLimit => Some(BudgetStatus::OverSoftLimit),
            BudgetCheck::OverHardLimit => None,
        };
        if let Some(status) = status {
            let report = self.report(status, measured.bytes, measured.bytes, &BTreeMap::new());
            return GuardedReply { value, report };
        }
        let hint = if continuation_hint.trim().is_empty() {
            DEFAULT_CONTINUATION_HINT
        } else {
            continuation_hint
        };
        let mut doc = Value::Object(markable_root(value));
        let mut records: BTreeMap<String, SiteRecord> = BTreeMap::new();
        for _ in 0..MAX_SHRINK_PASSES {
            let marker = self.marker(&records, hint, measured.bytes);
            let mut candidates = Vec::new();
            let doc_len = scan(
                &doc,
                &mut String::new(),
                &self.limits,
                &records,
                &mut candidates,
            );
            let doc_is_empty = doc.as_object().is_some_and(Map::is_empty);
            let total = merged_len(doc_len, doc_is_empty, &marker);
            if total <= self.hard_bytes {
                let value = merge_marker(doc, marker);
                let final_bytes = serialized_len(&value);
                let report = self.report(
                    BudgetStatus::Truncated,
                    measured.bytes,
                    final_bytes,
                    &records,
                );
                return GuardedReply { value, report };
            }
            // Arrays and strings first; nested objects only once nothing else can shrink.
            let primary = candidates.iter().any(|c| c.kind != SiteKind::Object);
            candidates.retain(|c| (c.kind != SiteKind::Object) == primary);
            candidates.sort_by_key(|c| Reverse(c.size));
            let mut excess = total - self.hard_bytes;
            let mut progressed = false;
            for candidate in &candidates {
                if excess == 0 {
                    break;
                }
                let saved = shrink(&mut doc, candidate, excess, &self.limits, &mut records);
                progressed |= saved > 0;
                excess = excess.saturating_sub(saved);
            }
            if !progressed {
                break;
            }
        }
        self.replaced(measured.bytes, hint)
    }

    /// The marker entries merged into the root object for the cuts in `records`.
    fn marker(
        &self,
        records: &BTreeMap<String, SiteRecord>,
        hint: &str,
        original_bytes: usize,
    ) -> Map<String, Value> {
        let (omitted_items, omitted_string_bytes) = omitted_totals(records);
        let sites: Vec<Value> = records
            .iter()
            .take(MAX_LISTED_SITES)
            .map(|(pointer, record)| {
                json!({
                    "pointer": pointer,
                    "kind": record.kind.as_str(),
                    "kept": record.kept,
                    "omitted": record.omitted,
                })
            })
            .collect();
        let mut marker = Map::new();
        marker.insert("truncated".to_owned(), Value::Bool(true));
        marker.insert("omitted_items".to_owned(), Value::from(omitted_items));
        marker.insert("total_bytes".to_owned(), Value::from(original_bytes));
        marker.insert("continuation_hint".to_owned(), Value::from(hint));
        marker.insert(
            "truncation".to_owned(),
            json!({
                "original_estimated_tokens": self.tokens_for_bytes(original_bytes),
                "budget_bytes": self.hard_bytes,
                "budget_tokens": self.hard_bytes / self.limits.bytes_per_token.max(1),
                "omitted_string_bytes": omitted_string_bytes,
                "sites": sites,
                "unlisted_sites": records.len().saturating_sub(MAX_LISTED_SITES),
            }),
        );
        marker
    }

    /// The marker alone, standing in for a reply that could not be cut down to fit.
    fn replaced(&self, original_bytes: usize, hint: &str) -> GuardedReply {
        let value = json!({
            "truncated": true,
            "omitted_items": 1,
            "total_bytes": original_bytes,
            "continuation_hint": hint,
            "truncation": {
                "reason": "the reply could not be cut down structurally to fit the hard response \
                           budget, so it was omitted whole",
                "original_estimated_tokens": self.tokens_for_bytes(original_bytes),
                "budget_bytes": self.hard_bytes,
                "budget_tokens": self.hard_bytes / self.limits.bytes_per_token.max(1),
            },
        });
        let final_bytes = serialized_len(&value);
        let mut report = self.report(
            BudgetStatus::Replaced,
            original_bytes,
            final_bytes,
            &BTreeMap::new(),
        );
        report.omitted_items = 1;
        GuardedReply { value, report }
    }

    fn report(
        &self,
        status: BudgetStatus,
        original_bytes: usize,
        final_bytes: usize,
        records: &BTreeMap<String, SiteRecord>,
    ) -> BudgetReport {
        let (omitted_items, omitted_string_bytes) = omitted_totals(records);
        BudgetReport {
            status,
            original_bytes,
            original_tokens: self.tokens_for_bytes(original_bytes),
            final_bytes,
            final_tokens: self.tokens_for_bytes(final_bytes),
            omitted_items,
            omitted_string_bytes,
            sites: records
                .iter()
                .map(|(pointer, record)| TruncationSite {
                    pointer: pointer.clone(),
                    kind: record.kind,
                    kept: record.kept,
                    omitted: record.omitted,
                })
                .collect(),
        }
    }
}

/// Server-wide response budget from a raw [`RESPONSE_BUDGET_ENV`] value: unset, blank or
/// unparsable keeps [`TokenBudget::default`] (fail-safe: the guard stays on), `0` turns the guard
/// off (`None`), any other `N` sets an `N`-byte hard ceiling ([`TokenBudget::with_hard_bytes`]).
pub fn budget_from_setting(raw: Option<&str>) -> Option<TokenBudget> {
    let Some(text) = raw.map(str::trim).filter(|text| !text.is_empty()) else {
        return Some(TokenBudget::default());
    };
    match text.parse::<usize>() {
        Ok(0) => None,
        Ok(bytes) => Some(TokenBudget::with_hard_bytes(bytes).unwrap_or_default()),
        Err(_) => Some(TokenBudget::default()),
    }
}

/// Server-wide response budget read once from the [`RESPONSE_BUDGET_ENV`] environment variable
/// ([`budget_from_setting`]).
pub fn budget_from_env() -> Option<TokenBudget> {
    budget_from_setting(std::env::var(RESPONSE_BUDGET_ENV).ok().as_deref())
}

/// Exact length in bytes of `serde_json::to_string(value)` (the compact form), computed without
/// building the text.
pub fn serialized_len(value: &Value) -> usize {
    match value {
        Value::Null | Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(_) => value.to_string().len(),
        Value::String(text) => escaped_len(text),
        Value::Array(items) => {
            2 + items.len().saturating_sub(1) + items.iter().map(serialized_len).sum::<usize>()
        }
        Value::Object(map) => {
            2 + map.len().saturating_sub(1)
                + map
                    .iter()
                    .map(|(key, item)| escaped_len(key) + 1 + serialized_len(item))
                    .sum::<usize>()
        }
    }
}

/// Estimated tokens of `value` serialized compactly, at [`DEFAULT_BYTES_PER_TOKEN`].
pub fn estimate_tokens(value: &Value) -> usize {
    serialized_len(value).div_ceil(DEFAULT_BYTES_PER_TOKEN)
}

/// Estimated tokens of plain `text`, at [`DEFAULT_BYTES_PER_TOKEN`].
pub fn estimate_text_tokens(text: &str) -> usize {
    text.len().div_ceil(DEFAULT_BYTES_PER_TOKEN)
}

/// Serialized length of `text` as a JSON string, quotes included, with `serde_json`'s escaping:
/// `\"`, `\\`, `\b`, `\f`, `\n`, `\r`, `\t` take 2 bytes, other control bytes 6 (`\u00XX`),
/// everything else (DEL and non-ASCII UTF-8 included) is written as is.
fn escaped_len(text: &str) -> usize {
    2 + text
        .bytes()
        .map(|byte| match byte {
            b'"' | b'\\' | 0x08 | 0x0c | b'\n' | b'\r' | b'\t' => 2,
            0x00..=0x1f => 6,
            _ => 1,
        })
        .sum::<usize>()
}

/// `raw` escaped as one RFC 6901 JSON Pointer reference token (`~` -> `~0`, `/` -> `~1`).
fn pointer_token(raw: &str) -> String {
    raw.replace('~', "~0").replace('/', "~1")
}

/// The reference token of `pointer` directly under `parent` (`None` when `pointer` is not
/// strictly below `parent`).
fn child_token<'a>(pointer: &'a str, parent: &str) -> Option<&'a str> {
    pointer
        .strip_prefix(parent)?
        .strip_prefix('/')?
        .split('/')
        .next()
}

/// Largest char boundary of `text` at or below `index`.
fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// Text appended to a cut string.
fn string_cut_suffix(omitted: usize) -> String {
    format!("...[truncated {omitted} bytes]")
}

/// One cut so far, keyed by its JSON Pointer: entries or bytes kept and omitted.
#[derive(Debug, Clone, Copy)]
struct SiteRecord {
    kind: SiteKind,
    kept: usize,
    omitted: usize,
}

/// A site [`scan`] found shrinkable: an array or non-root object with more than `min_items`
/// entries, or a string whose kept text is longer than `min_string_bytes` plus the cut suffix.
#[derive(Debug)]
struct Candidate {
    pointer: String,
    kind: SiteKind,
    size: usize,
}

/// Compact serialized size of `value` (found at JSON Pointer `pointer`), pushing every
/// shrinkable site at or under it onto `out` (post-order, so ties keep document order).
fn scan(
    value: &Value,
    pointer: &mut String,
    limits: &BudgetLimits,
    records: &BTreeMap<String, SiteRecord>,
    out: &mut Vec<Candidate>,
) -> usize {
    let parent_len = pointer.len();
    let (size, kind) = match value {
        Value::Array(items) => {
            let mut size = 2 + items.len().saturating_sub(1);
            for (index, item) in items.iter().enumerate() {
                pointer.push('/');
                pointer.push_str(&index.to_string());
                size += scan(item, pointer, limits, records, out);
                pointer.truncate(parent_len);
            }
            let shrinkable = items.len() > limits.min_items;
            (size, shrinkable.then_some(SiteKind::Array))
        }
        Value::Object(map) => {
            let mut size = 2 + map.len().saturating_sub(1);
            for (key, item) in map {
                pointer.push('/');
                pointer.push_str(&pointer_token(key));
                size += escaped_len(key) + 1 + scan(item, pointer, limits, records, out);
                pointer.truncate(parent_len);
            }
            // The root object carries the marker: it is never cut itself.
            let shrinkable = parent_len > 0 && map.len() > limits.min_items;
            (size, shrinkable.then_some(SiteKind::Object))
        }
        Value::String(text) => {
            let kept = records
                .get(pointer.as_str())
                .filter(|record| record.kind == SiteKind::String)
                .map_or(text.len(), |record| record.kept.min(text.len()));
            let shrinkable = kept > limits.min_string_bytes.saturating_add(MAX_SUFFIX_LEN);
            (escaped_len(text), shrinkable.then_some(SiteKind::String))
        }
        scalar => (serialized_len(scalar), None),
    };
    if let Some(kind) = kind {
        out.push(Candidate {
            pointer: pointer.clone(),
            kind,
            size,
        });
    }
    size
}

/// Cuts `site` of `doc` by at least `excess` serialized bytes where its floor allows, recording
/// the cut in `records`. Returns the serialized bytes saved: 0 when nothing could be cut, e.g.
/// the site vanished with an ancestor cut earlier in the same pass.
fn shrink(
    doc: &mut Value,
    site: &Candidate,
    excess: usize,
    limits: &BudgetLimits,
    records: &mut BTreeMap<String, SiteRecord>,
) -> usize {
    match (site.kind, doc.pointer_mut(&site.pointer)) {
        (SiteKind::Array, Some(Value::Array(items))) => {
            let (mut saved, mut dropped) = (0, 0);
            while items.len() > limits.min_items && saved < excess {
                let Some(last) = items.pop() else { break };
                saved += serialized_len(&last) + usize::from(!items.is_empty());
                dropped += 1;
            }
            let kept = items.len();
            // Cuts inside dropped items are gone with them.
            records.retain(|pointer, _| {
                child_token(pointer, &site.pointer)
                    .and_then(|token| token.parse::<usize>().ok())
                    .is_none_or(|index| index < kept)
            });
            record_cut(records, site, kept, dropped);
            saved
        }
        (SiteKind::Object, Some(Value::Object(map))) => {
            let mut saved = 0;
            let mut dropped = BTreeSet::new();
            while map.len() > limits.min_items && saved < excess {
                let Some(key) = map.keys().next_back().cloned() else {
                    break;
                };
                let Some(item) = map.remove(&key) else { break };
                saved +=
                    escaped_len(&key) + 1 + serialized_len(&item) + usize::from(!map.is_empty());
                dropped.insert(pointer_token(&key));
            }
            let kept = map.len();
            records.retain(|pointer, _| {
                child_token(pointer, &site.pointer).is_none_or(|token| !dropped.contains(token))
            });
            record_cut(records, site, kept, dropped.len());
            saved
        }
        (SiteKind::String, Some(Value::String(text))) => {
            let prior = records
                .get(&site.pointer)
                .filter(|record| record.kind == SiteKind::String)
                .copied();
            let content = prior.map_or(text.len(), |record| record.kept.min(text.len()));
            let original = prior.map_or(text.len(), |record| record.kept + record.omitted);
            let wanted = content
                .saturating_sub(excess.saturating_add(MAX_SUFFIX_LEN))
                .max(limits.min_string_bytes);
            let keep = floor_char_boundary(text, wanted);
            if keep >= content {
                return 0;
            }
            let before = escaped_len(text);
            let omitted = original.saturating_sub(keep);
            text.truncate(keep);
            text.push_str(&string_cut_suffix(omitted));
            records.insert(
                site.pointer.clone(),
                SiteRecord {
                    kind: SiteKind::String,
                    kept: keep,
                    omitted,
                },
            );
            before.saturating_sub(escaped_len(text))
        }
        _ => 0,
    }
}

/// Records that `dropped` entries were cut from the array or object `site`, `kept` remaining.
fn record_cut(
    records: &mut BTreeMap<String, SiteRecord>,
    site: &Candidate,
    kept: usize,
    dropped: usize,
) {
    if dropped == 0 {
        return;
    }
    let record = records.entry(site.pointer.clone()).or_insert(SiteRecord {
        kind: site.kind,
        kept,
        omitted: 0,
    });
    record.kept = kept;
    record.omitted += dropped;
}

/// `(array items + object entries omitted, string bytes omitted)` over `records`.
fn omitted_totals(records: &BTreeMap<String, SiteRecord>) -> (usize, usize) {
    records
        .values()
        .fold((0, 0), |(entries, bytes), record| match record.kind {
            SiteKind::String => (entries, bytes + record.omitted),
            SiteKind::Array | SiteKind::Object => (entries + record.omitted, bytes),
        })
}

/// `value` as a root object the marker can be merged into without clobbering a key: the object
/// itself, or `{"value": value}` for a non-object or an object already using a marker key.
fn markable_root(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) if MARKER_KEYS.iter().all(|key| !map.contains_key(*key)) => map,
        other => {
            let mut map = Map::new();
            map.insert(ENVELOPE_KEY.to_owned(), other);
            map
        }
    }
}

/// Serialized length of a root object of serialized length `doc_len` (empty when `doc_is_empty`)
/// once the (non-colliding) `marker` entries are merged into it.
fn merged_len(doc_len: usize, doc_is_empty: bool, marker: &Map<String, Value>) -> usize {
    let entries: usize = marker
        .iter()
        .map(|(key, item)| escaped_len(key) + 1 + serialized_len(item))
        .sum();
    // One comma per marker entry, minus one when the object had no entry to follow.
    doc_len + entries + marker.len() - usize::from(doc_is_empty && !marker.is_empty())
}

/// `doc` (a root object built by [`markable_root`]) with the `marker` entries merged in.
fn merge_marker(doc: Value, marker: Map<String, Value>) -> Value {
    let mut map = markable_root(doc);
    map.extend(marker);
    Value::Object(map)
}

#[cfg(test)]
mod tests;

//! Deterministic, offline natural-language symbol search (`search_symbols` `semantic` / `hybrid`
//! modes): identifier / path tokenization, an in-memory BM25 ranker (the reference used by
//! stores without an FTS index), and Reciprocal Rank Fusion.
//!
//! `SqliteStore` indexes exactly the four token columns produced here in its FTS5
//! `head_search_fts` table (`tokenize = 'porter unicode61'`) with the same column weights, so
//! both paths rank by the same evidence: a query like `"scale ticket"` matches
//! `ScaleTicketDialog` (name tokens `scale ticket dialog`) and anything under
//! `apps/kiosk/scale-ticket.tsx` (path tokens `apps kiosk scale ticket tsx`).

use sace_model::{Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// BM25 column weights, in column order `name, path, contract, doc` (name evidence dominates).
pub const BM25_WEIGHTS: [f64; 4] = [10.0, 4.0, 2.0, 1.0];

/// BM25 term-frequency saturation and length normalization (the FTS5 defaults).
const BM25_K1: f64 = 1.2;

const BM25_B: f64 = 0.75;

/// Reciprocal Rank Fusion constant (Cormack et al.).
pub const RRF_K: f64 = 60.0;

/// Optional filters shared by every `search_symbols` mode (applied BEFORE `limit`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchFilter {
    /// Keep only symbols whose container `path_meta` starts with this prefix.
    pub path_prefix: Option<String>,
    /// Keep only symbols of exactly this `kind` (`function`, `struct`, `interface`, ...).
    pub kind: Option<String>,
    pub limit: usize,
}

impl SearchFilter {
    pub fn new(limit: usize) -> Self {
        Self {
            path_prefix: None,
            kind: None,
            limit,
        }
    }

    /// Whether `sv` (living in a container at `path`) passes the `kind` / `path_prefix` filters.
    pub fn accepts(&self, sv: &SymbolVersion, path: &str) -> bool {
        self.kind.as_deref().is_none_or(|k| sv.kind == k)
            && self
                .path_prefix
                .as_deref()
                .is_none_or(|p| path.starts_with(p))
    }
}

/// One ranked hit. `score` is "higher is better" (negated FTS5 `bm25()` for `SqliteStore`).
#[derive(Debug, Clone, PartialEq)]
pub struct ScoredSymbol {
    pub symbol: SymbolVersion,
    pub score: f64,
}

/// Split one identifier-ish word into lowercase parts on `camelCase` / `PascalCase` / acronym
/// boundaries, `_`, `-`, `.`, `/`, digits-to-letters and any other non-alphanumeric char:
/// `ScaleTicketDialog` -> `[scale, ticket, dialog]`, `HTTPServer2xx` -> `[http, server, 2, xx]`,
/// `log_order_tree` -> `[log, order, tree]`.
pub fn split_identifier(word: &str) -> Vec<String> {
    let chars: Vec<char> = word.chars().collect();
    let mut parts: Vec<String> = Vec::new();
    let mut cur = String::new();
    for (i, &c) in chars.iter().enumerate() {
        if !c.is_alphanumeric() {
            if !cur.is_empty() {
                parts.push(std::mem::take(&mut cur));
            }
            continue;
        }
        if let Some(&prev) = i.checked_sub(1).and_then(|j| chars.get(j))
            && !cur.is_empty()
        {
            let next = chars.get(i + 1).copied();
            let boundary = (prev.is_lowercase() && c.is_uppercase())
                || (prev.is_alphabetic() && c.is_numeric())
                || (prev.is_numeric() && c.is_alphabetic())
                // `HTTPServer`: the `S` starts a new word when followed by lowercase.
                || (prev.is_uppercase()
                    && c.is_uppercase()
                    && next.is_some_and(char::is_lowercase));
            if boundary {
                parts.push(std::mem::take(&mut cur));
            }
        }
        cur.extend(c.to_lowercase());
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

/// Whitespace-separated words of `text` (split on anything that cannot be part of an
/// identifier or path segment).
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .filter(|w| !w.is_empty())
}

/// Each word of `text` kept whole (lowercased) AND split into its identifier parts, deduplicated
/// in first-seen order.
fn whole_and_parts(text: &str) -> String {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out: Vec<String> = Vec::new();
    for w in words(text) {
        let whole = w.to_lowercase();
        for tok in std::iter::once(whole).chain(split_identifier(w)) {
            if seen.insert(tok.clone()) {
                out.push(tok);
            }
        }
    }
    out.join(" ")
}

/// Name column: the display name itself plus its identifier parts:
/// `ScaleTicketDialog` -> `"scaleticketdialog scale ticket dialog"`.
pub fn name_tokens(display_name: &str) -> String {
    whole_and_parts(display_name)
}

/// Path column: segments split on `/`, `_`, `-`, `.` and camelCase:
/// `apps/kiosk/scale-ticket.tsx` -> `"apps kiosk scale ticket tsx"`.
pub fn path_tokens(path: &str) -> String {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out: Vec<String> = Vec::new();
    for tok in split_identifier(path) {
        if seen.insert(tok.clone()) {
            out.push(tok);
        }
    }
    out.join(" ")
}

/// Contract column: every identifier of the contract surface, whole and split.
pub fn contract_tokens(surface: &str) -> String {
    whole_and_parts(surface)
}

/// Doc column: the doc comment's words, whole and split (so `scaleTicket` in prose matches too).
pub fn doc_tokens(doc: &str) -> String {
    whole_and_parts(doc)
}

/// Distinct lowercase query terms: every word whole AND split (`"ScaleTicket printer"` ->
/// `[scaleticket, scale, ticket, printer]`). Only `[0-9a-z]`-ish alphanumerics survive, so the
/// terms are always safe to quote into an FTS5 `MATCH` expression.
pub fn query_terms(query: &str) -> Vec<String> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    for w in words(query) {
        let whole: String = w
            .chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect();
        for tok in std::iter::once(whole).chain(split_identifier(w)) {
            if !tok.is_empty() && seen.insert(tok.clone()) {
                out.push(tok);
            }
        }
    }
    out
}

/// FTS5 `MATCH` expression OR-ing every query term as a quoted string (no FTS5 operator in the
/// user's query is ever interpreted). `None` when the query has no searchable term.
pub fn fts5_match_query(query: &str) -> Option<String> {
    let terms = query_terms(query);
    if terms.is_empty() {
        return None;
    }
    Some(
        terms
            .iter()
            .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(" OR "),
    )
}

/// The four indexed token columns of one symbol (`name, path, contract, doc`).
pub fn symbol_columns(sv: &SymbolVersion, container_path: &str) -> [String; 4] {
    [
        name_tokens(&sv.display_name),
        path_tokens(container_path),
        contract_tokens(&sv.contract.surface),
        doc_tokens(&sv.doc),
    ]
}

/// Tiny deterministic stemmer for the in-memory ranker: folds the common English plural / verb
/// suffixes FTS5's porter tokenizer folds too (`tickets` / `ticketing` -> `ticket`).
fn stem(tok: &str) -> String {
    for suffix in ["ing", "es", "ed", "s"] {
        if let Some(root) = tok.strip_suffix(suffix)
            && root.chars().count() >= 3
        {
            return root.to_string();
        }
    }
    tok.to_string()
}

/// Per-column term frequencies of one tokenized symbol.
type ColumnFreqs = [BTreeMap<String, usize>; 4];

/// In-memory BM25 over every live symbol of `snap` (reference ranker for stores without an FTS
/// index; `SqliteStore` uses FTS5 `bm25()` with the same columns and [`BM25_WEIGHTS`]).
pub fn bm25_rank_snapshot(
    snap: &Snapshot,
    query: &str,
    filter: &SearchFilter,
) -> Vec<ScoredSymbol> {
    let terms: BTreeSet<String> = query_terms(query).iter().map(|t| stem(t)).collect();
    if terms.is_empty() || filter.limit == 0 {
        return Vec::new();
    }
    // Tokenized documents: per symbol, per column, term -> frequency, plus column length.
    let mut docs: Vec<(&SymbolVersion, ColumnFreqs, [usize; 4])> = Vec::new();
    for (_, sv) in snap.live_symbols() {
        let path = snap
            .containers
            .get(&sv.container_id)
            .map_or("", |c| c.path_meta.as_str());
        let cols = symbol_columns(sv, path);
        let mut tf: [BTreeMap<String, usize>; 4] = Default::default();
        let mut len = [0usize; 4];
        for (i, col) in cols.iter().enumerate() {
            for tok in col.split_whitespace() {
                *tf[i].entry(stem(tok)).or_default() += 1;
                len[i] += 1;
            }
        }
        docs.push((sv, tf, len));
    }
    let n = docs.len();
    if n == 0 {
        return Vec::new();
    }
    let mut avg = [0f64; 4];
    for (_, _, len) in &docs {
        for i in 0..4 {
            avg[i] += usize_f64(len[i]);
        }
    }
    for a in &mut avg {
        *a = (*a / usize_f64(n)).max(1.0);
    }
    // Document frequency per (column, term).
    let mut df: BTreeMap<(usize, &str), usize> = BTreeMap::new();
    for (_, tf, _) in &docs {
        for (i, col) in tf.iter().enumerate() {
            for t in &terms {
                if col.contains_key(t) {
                    *df.entry((i, t.as_str())).or_default() += 1;
                }
            }
        }
    }
    // Statement pseudo-symbols stay in the corpus statistics (like the FTS5 index) but are not
    // returned unless the query asks for them.
    let hide_stmt = !query_wants_stmt_symbols(query);
    let mut out: Vec<ScoredSymbol> = Vec::new();
    for (sv, tf, len) in &docs {
        let path = snap
            .containers
            .get(&sv.container_id)
            .map_or("", |c| c.path_meta.as_str());
        if !filter.accepts(sv, path) || (hide_stmt && is_stmt_pseudo_symbol(sv)) {
            continue;
        }
        let mut score = 0f64;
        for (i, col) in tf.iter().enumerate() {
            for t in &terms {
                let Some(&f) = col.get(t) else { continue };
                let d = usize_f64(df.get(&(i, t.as_str())).copied().unwrap_or(0));
                let idf = ((usize_f64(n) - d + 0.5) / (d + 0.5) + 1.0).ln();
                let f = usize_f64(f);
                let norm = BM25_K1 * (1.0 - BM25_B + BM25_B * usize_f64(len[i]) / avg[i]);
                score += BM25_WEIGHTS[i] * idf * (f * (BM25_K1 + 1.0)) / (f + norm);
            }
        }
        if score > 0.0 {
            out.push(ScoredSymbol {
                symbol: (*sv).clone(),
                score,
            });
        }
    }
    sort_scored(&mut out);
    out.truncate(filter.limit);
    out
}

/// Best score first, ties broken by `symbol_id` (total, deterministic order).
pub fn sort_scored(hits: &mut [ScoredSymbol]) {
    hits.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.symbol.symbol_id.cmp(&b.symbol.symbol_id))
    });
}

#[expect(
    clippy::cast_precision_loss,
    reason = "BM25 statistics: counts far below 2^52 convert exactly"
)]
fn usize_f64(n: usize) -> f64 {
    n as f64
}

/// Reciprocal Rank Fusion of several ranked id lists: `score(d) = Σ 1 / (RRF_K + rank_d)`
/// (1-based ranks). Best first; ties broken by `symbol_id`.
pub fn reciprocal_rank_fusion(lists: &[Vec<SymbolId>]) -> Vec<(SymbolId, f64)> {
    let mut scores: BTreeMap<&SymbolId, f64> = BTreeMap::new();
    for list in lists {
        for (rank, id) in list.iter().enumerate() {
            *scores.entry(id).or_default() += 1.0 / (RRF_K + usize_f64(rank + 1));
        }
    }
    let mut out: Vec<(SymbolId, f64)> = scores.into_iter().map(|(k, v)| (k.clone(), v)).collect();
    out.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

/// Whether an `Unresolved` edge target (`to`: the unresolved identifier, path or specifier as
/// the adapter recorded it) names `target_name` as one of its identifier or member segments.
///
/// Rejects structured adapter bookkeeping keys (`md-broken-link:...`, `html-ref:...`, ...), URI
/// schemes (`https://...`), and prose/URL heading anchors containing hyphenated slugs (such as
/// `../architecture/foo.md#bootstrap-the-first-operator`) so documentation links never masquerade
/// as executable code identifiers.
pub fn unresolved_names_target(to: &str, target_name: &str) -> bool {
    unresolved_target_names(to).any(|seg| seg == target_name)
}

pub(crate) fn unresolved_target_names(to: &str) -> impl Iterator<Item = &str> {
    let searchable = !crate::graph_audit::is_marker_key(to)
        && !to.contains("://")
        && !to.starts_with('#')
        && !to
            .split_once('#')
            .is_some_and(|(_, fragment)| fragment.contains('-'));
    searchable
        .then_some(to)
        .into_iter()
        .flat_map(|target| target.split("->"))
        .flat_map(|part| {
            part.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$' || c == '-'))
                .filter(|seg| !seg.is_empty())
        })
}

/// Display-name prefix of the synthetic statement pseudo-symbols adapters create for loose
/// top-level statements (Python `__stmt_0`, `__stmt_1`, ...).
pub const STMT_PSEUDO_PREFIX: &str = "__stmt_";

/// Whether `sv` is a synthetic statement pseudo-symbol (`__stmt_N`). `semantic` / `hybrid`
/// search hides these by default: they carry no name evidence and only add noise to BM25.
pub fn is_stmt_pseudo_symbol(sv: &SymbolVersion) -> bool {
    sv.display_name.starts_with(STMT_PSEUDO_PREFIX)
}

/// Whether a `semantic` / `hybrid` query explicitly asks for statement pseudo-symbols (it
/// mentions `__stmt`); `exact` mode never hides them.
pub fn query_wants_stmt_symbols(query: &str) -> bool {
    query.contains("__stmt")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_identifiers_and_paths() {
        assert_eq!(
            split_identifier("ScaleTicketDialog"),
            ["scale", "ticket", "dialog"]
        );
        assert_eq!(
            split_identifier("logOrderTreeAtFacility"),
            ["log", "order", "tree", "at", "facility"]
        );
        assert_eq!(
            split_identifier("HTTPServer2xx"),
            ["http", "server", "2", "xx"]
        );
        assert_eq!(
            split_identifier("snake_case-kebab"),
            ["snake", "case", "kebab"]
        );
        assert_eq!(
            name_tokens("ScaleTicketDialog"),
            "scaleticketdialog scale ticket dialog"
        );
        assert_eq!(
            path_tokens("apps/kiosk/scale-ticket.tsx"),
            "apps kiosk scale ticket tsx"
        );
        assert_eq!(query_terms("scale  ticket"), ["scale", "ticket"]);
        assert_eq!(
            fts5_match_query("scale \"ticket\" OR*").as_deref(),
            Some("\"scale\" OR \"ticket\" OR \"or\"")
        );
        assert!(fts5_match_query("  ()  ").is_none());
    }

    #[test]
    fn rrf_is_deterministic() {
        let a = vec!["x".to_string(), "y".to_string()];
        let b = vec!["y".to_string(), "z".to_string()];
        let fused = reciprocal_rank_fusion(&[a, b]);
        assert_eq!(fused[0].0, "y");
        assert_eq!(fused[1].0, "x");
        assert_eq!(fused[2].0, "z");
    }

    #[test]
    fn unresolved_name_matching() {
        assert!(unresolved_names_target("foo", "foo"));
        assert!(unresolved_names_target("obj.foo", "foo"));
        assert!(unresolved_names_target("pkg::foo", "foo"));
        assert!(unresolved_names_target("./foo", "foo"));
        assert!(unresolved_names_target("self->handler", "handler"));
        assert!(unresolved_names_target("./a.js#Foo", "Foo"));
        assert!(unresolved_names_target(
            "./util::formatCents",
            "formatCents"
        ));
        assert!(!unresolved_names_target("formatCentsX", "formatCents"));
        // Prose/URL heading anchors and structured non-code markers must not match code names.
        assert!(!unresolved_names_target(
            "../architecture/foo.md#bootstrap-the-first-operator",
            "bootstrap"
        ));
        assert!(!unresolved_names_target(
            "../architecture/foo.md#bootstrap-the-first-operator",
            "foo"
        ));
        assert!(!unresolved_names_target(
            "md-broken:../architecture/enterprise-identity.md#bootstrap-the-first-operator",
            "bootstrap"
        ));
        assert!(!unresolved_names_target(
            "md-broken-link:../architecture/enterprise-identity.md#bootstrap-the-first-operator",
            "bootstrap"
        ));
        assert!(!unresolved_names_target(
            "md-off-snapshot:bootstrap",
            "bootstrap"
        ));
        assert!(!unresolved_names_target(
            "hcl-unresolved:local.bootstrap",
            "bootstrap"
        ));
        assert!(!unresolved_names_target("html-id:bootstrap", "bootstrap"));
        assert!(!unresolved_names_target(
            "blade-route:bootstrap",
            "bootstrap"
        ));
        assert!(!unresolved_names_target("ng-member:bootstrap", "bootstrap"));
        assert!(!unresolved_names_target(
            "https://example.com/bootstrap#section",
            "bootstrap"
        ));
        assert!(!unresolved_names_target("#bootstrap", "bootstrap"));
        assert!(!unresolved_names_target(
            "bootstrap-the-first-operator",
            "bootstrap"
        ));
    }
}

//! Cross-language contracts: a producer declaration in one language (a Rust `struct`, a Python
//! `@dataclass`, a TypeScript `interface`) and its consumers in other languages are bound by a
//! named contract, linked by [`EdgeKind::CrossLangContract`] edges, and checked structurally.
//!
//! 100% pure and deterministic (no I/O, `BTreeMap`/`BTreeSet` only); the router
//! ([`crate::router::RouterAdapter`]) calls it from `analyze_symbol`, `validate_scoped`,
//! `impacted` and the polyglot importers.
//!
//! # Binding directive
//!
//! A comment anywhere in a symbol's `body` (so every native compiler ignores it), with exactly
//! one space between the keyword and the name:
//!
//! ```text
//! // @sace-contract <Name> producer      (Rust / TypeScript; also inside /* ... */)
//! # @sace-contract <Name> consumer       (Python)
//! // @sace-contract <Name>               (role omitted = producer)
//! ```
//!
//! `<Name>` is case-sensitive, `[A-Za-z0-9_.:/-]+`. A directive with a bad name, other spacing,
//! an unknown role word, or placed in `doc` instead of the body is reported (fail closed), never
//! ignored. One symbol may carry several bindings.
//!
//! Placement: the Rust and Python importers keep the comment block directly above an item in its
//! body; the TypeScript importer keeps only the declaration text, so put the directive INSIDE the
//! braces there (`export interface QuoteResponse { // @sace-contract QuoteResponse consumer`).
//!
//! # Canonical schema
//!
//! Each tagged symbol must be a plain record type: a Rust struct with named fields (serde
//! `rename`, `rename_all`, `skip`, `default` honoured), a TypeScript `interface` / object-literal
//! `type` alias, or a Python annotated class (`@dataclass`, `TypedDict`, pydantic-style). Its fields
//! become `BTreeMap<String, CanonicalField>`; anything that cannot be read that way is a diagnostic.
//!
//! # Compatibility (producer type `P`, consumer type `C`)
//!
//! - identical scalars match; TypeScript `number` (`Number`) matches `Int`, `Float` and `Number`
//!   both ways; `Int` widens to a consumer `Float`;
//! - `Array(P') ~ Array(C')` and `Map(Pk, Pv) ~ Map(Ck, Cv)` recurse; `Named(a) ~ Named(b)` iff
//!   `a == b`; a consumer typed `any`/`unknown`/`Any`/`object` (`Unknown("any")`) accepts anything;
//!   any other `Unknown(t)` only matches the identical `Unknown(t)`;
//! - a field the consumer requires must exist in the producer, and must not be optional there.

use sace_model::{DependencyEdge, Diagnostic, EdgeKind, Snapshot, SymbolId, SymbolVersion};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub mod angular;
mod assets;
pub(crate) mod comment_scan;
pub mod http;
mod incremental;
mod inline_template;
mod linker;

pub use incremental::relink_indexed;
mod schema;

#[cfg(test)]
mod directive_scanner_tests;

#[cfg(test)]
mod http_tests;

pub use assets::has_script_stylesheet_imports;
pub(crate) use linker::ContractLinker;
pub use schema::extract_schema;
use schema::{blank_comments, find_word, is_ident_char};

/// The binding directive keyword.
pub const DIRECTIVE: &str = "@sace-contract";

/// Role of a symbol in a cross-language contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ContractRole {
    Producer,
    Consumer,
}

impl fmt::Display for ContractRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Producer => "producer",
            Self::Consumer => "consumer",
        })
    }
}

/// One binding directive (the [`DIRECTIVE`] keyword, a contract name and a role) found on a
/// symbol.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ContractBinding {
    pub name: String,
    pub role: ContractRole,
    /// 1-based line within `body` (1 when the directive sits in `doc`).
    pub line: u32,
}

/// A directive that could not be parsed (reported as a diagnostic, never skipped silently).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct MalformedDirective {
    pub line: u32,
    pub message: String,
}

/// Canonical, language-neutral field type.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum CanonicalType {
    Int,
    Float,
    /// TypeScript `number`: compatible with `Int`, `Float` and `Number`.
    Number,
    String,
    Bool,
    Array(Box<CanonicalType>),
    Map(Box<CanonicalType>, Box<CanonicalType>),
    Named(String),
    /// A type the canonical model cannot express; `Unknown("any")` is the top type.
    Unknown(String),
}

impl fmt::Display for CanonicalType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int => f.write_str("Int"),
            Self::Float => f.write_str("Float"),
            Self::Number => f.write_str("Number"),
            Self::String => f.write_str("String"),
            Self::Bool => f.write_str("Bool"),
            Self::Array(t) => write!(f, "Array<{t}>"),
            Self::Map(k, v) => write!(f, "Map<{k}, {v}>"),
            Self::Named(n) => write!(f, "{n}"),
            Self::Unknown(t) => write!(f, "Unknown({t})"),
        }
    }
}

/// One field of a canonical record schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalField {
    pub ty: CanonicalType,
    /// `Option<T>`, `T | null | undefined`, `field?: T`, `Optional[T]`, `NotRequired[T]`,
    /// serde `#[serde(default)]`.
    pub optional: bool,
    /// 1-based line of the field's declaration within the symbol's `body`.
    pub line: u32,
}

/// Canonical record schema extracted from one tagged declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanonicalSchema {
    pub type_name: String,
    pub fields: BTreeMap<String, CanonicalField>,
}

const ANY: &str = "any";

/// Structural compatibility of a producer field type with a consumer field type.
pub fn types_compatible(producer: &CanonicalType, consumer: &CanonicalType) -> bool {
    use CanonicalType as T;
    match (producer, consumer) {
        (_, T::Unknown(c)) if c == ANY => true,
        (T::Int | T::Number, T::Int | T::Float | T::Number)
        | (T::Float, T::Float | T::Number)
        | (T::String, T::String)
        | (T::Bool, T::Bool) => true,
        (T::Array(p), T::Array(c)) => types_compatible(p, c),
        (T::Map(pk, pv), T::Map(ck, cv)) => types_compatible(pk, ck) && types_compatible(pv, cv),
        (T::Named(p), T::Named(c)) | (T::Unknown(p), T::Unknown(c)) => p == c,
        _ => false,
    }
}

// ─── Directive binding queries ─────────────────────────────────────────────────────────────

/// Every directive on `sv` (`doc` first, then `body`), split into valid bindings and malformed
/// directives. Deterministic and sorted.
pub fn parse_bindings(sv: &SymbolVersion) -> (Vec<ContractBinding>, Vec<MalformedDirective>) {
    let mut bindings = BTreeSet::new();
    let mut malformed = BTreeSet::new();
    if sv.doc.contains(DIRECTIVE) {
        // Bindings must live in the body: the store's body index (and every importer's round
        // trip) only sees bodies, so a `doc`-only binding would be invisible to peer lookups.
        let (mut doc_b, mut doc_m) = (BTreeSet::new(), BTreeSet::new());
        comment_scan::scan_directives(&sv.doc, false, Some(1), &mut doc_b, &mut doc_m);
        if !doc_b.is_empty() || !doc_m.is_empty() {
            malformed.insert(MalformedDirective {
                line: 1,
                message: format!(
                    "`{DIRECTIVE}` directives must be a comment in the declaration body, not in `doc`"
                ),
            });
        }
    }
    if sv.body.contains(DIRECTIVE) {
        comment_scan::scan_directives(&sv.body, true, None, &mut bindings, &mut malformed);
    }
    (
        bindings.into_iter().collect(),
        malformed.into_iter().collect(),
    )
}

/// The valid contract bindings of `sv`.
pub fn contract_bindings(sv: &SymbolVersion) -> Vec<ContractBinding> {
    parse_bindings(sv).0
}

/// Body substrings locating every potential contract peer of `sv` (the [`DIRECTIVE`] keyword, one
/// space and the contract name per binding, plus the route seeds of its HTTP calls, see
/// [`http::seed_patterns`]): the store hits of these patterns are pulled into analysis /
/// validation slices.
pub fn contract_peer_patterns(sv: &SymbolVersion) -> Vec<String> {
    let names: BTreeSet<String> = contract_bindings(sv).into_iter().map(|b| b.name).collect();
    let mut out: Vec<String> = names
        .into_iter()
        .map(|n| format!("{DIRECTIVE} {n}"))
        .collect();
    out.extend(http::seed_patterns(sv));
    out.extend(crate::bridges::seed_patterns(sv));
    out
}

// ─── Contract index over a snapshot ────────────────────────────────────────────────────────

#[derive(Debug, Default)]
struct ContractMembers {
    producers: BTreeSet<SymbolId>,
    consumers: BTreeSet<SymbolId>,
}

#[derive(Debug, Default)]
struct ContractIndex {
    by_name: BTreeMap<String, ContractMembers>,
    malformed: BTreeMap<SymbolId, Vec<MalformedDirective>>,
}

impl ContractIndex {
    fn build(snapshot: &Snapshot) -> Self {
        let mut idx = Self::default();
        for (sid, sv) in snapshot.live_symbols() {
            if !sv.body.contains(DIRECTIVE) && !sv.doc.contains(DIRECTIVE) {
                continue;
            }
            let (bindings, malformed) = parse_bindings(sv);
            if !malformed.is_empty() {
                idx.malformed.insert(sid.clone(), malformed);
            }
            for b in bindings {
                let m = idx.by_name.entry(b.name).or_default();
                match b.role {
                    ContractRole::Producer => m.producers.insert(sid.clone()),
                    ContractRole::Consumer => m.consumers.insert(sid.clone()),
                };
            }
        }
        idx
    }
}

/// Live producers of contract `name` in `snapshot`, excluding `except`.
fn live_producers(snapshot: &Snapshot, name: &str, except: &str) -> BTreeSet<SymbolId> {
    snapshot
        .live_symbols()
        .filter(|(sid, sv)| {
            sid.as_str() != except
                && (sv.body.contains(DIRECTIVE) || sv.doc.contains(DIRECTIVE))
                && contract_bindings(sv)
                    .iter()
                    .any(|b| b.name == name && b.role == ContractRole::Producer)
        })
        .map(|(sid, _)| sid.clone())
        .collect()
}

/// The `CrossLangContract` edges `symbol` should carry in `snapshot`: one to every live producer
/// of each contract `symbol` consumes (exactly one when the contract is well-formed; duplicates
/// are linked too so `callers` shows them and validation reports the ambiguity), plus one to every
/// live route one of its HTTP calls reaches (see [`http`]).
pub fn extract_contract_edges(
    snapshot: &Snapshot,
    symbol: &SymbolVersion,
) -> BTreeSet<DependencyEdge> {
    let mut out = BTreeSet::new();
    if !symbol.alive {
        return out;
    }
    for b in contract_bindings(symbol) {
        if b.role != ContractRole::Consumer {
            continue;
        }
        for to in live_producers(snapshot, &b.name, &symbol.symbol_id) {
            out.insert(DependencyEdge {
                to,
                kind: EdgeKind::CrossLangContract,
            });
        }
    }
    out.extend(crate::bridges::consumer_edges(snapshot, symbol));
    out.extend(assets::edges(snapshot, symbol));
    out.extend(angular::component_edges(snapshot, symbol));
    out
}

/// Replace `sv`'s `CrossLangContract` edges with `edges` (other refs untouched). Returns whether
/// anything changed.
pub fn set_contract_edges(sv: &mut SymbolVersion, edges: BTreeSet<DependencyEdge>) -> bool {
    let before = sv.refs.clone();
    sv.refs.retain(|e| e.kind != EdgeKind::CrossLangContract);
    sv.refs.extend(edges);
    before != sv.refs
}

/// Recompute the `CrossLangContract` edges of every live symbol in `snapshot` (used by the
/// polyglot importers, so the edges exist from commit 0), HTTP client → route edges included.
/// Does NOT recompute `snapshot_id`.
pub fn link_all_contract_edges(snapshot: &mut Snapshot) {
    let idx = ContractIndex::build(snapshot);
    let mut updates: BTreeMap<SymbolId, BTreeSet<DependencyEdge>> = BTreeMap::new();
    for members in idx.by_name.values() {
        for c in &members.consumers {
            let entry = updates.entry(c.clone()).or_default();
            for p in members.producers.iter().filter(|p| *p != c) {
                entry.insert(DependencyEdge {
                    to: p.clone(),
                    kind: EdgeKind::CrossLangContract,
                });
            }
        }
    }
    crate::bridges::link_all(snapshot, &mut updates);
    angular::link_all(snapshot, &mut updates);
    assets::link_all(snapshot, &mut updates);
    for (sid, sv) in &mut snapshot.symbols {
        let edges = updates.remove(sid).unwrap_or_default();
        let mut changed = set_contract_edges(sv, edges);
        let contract = contract_with_schema(sv, &sv.contract);
        if contract != sv.contract {
            sv.contract = contract;
            changed = true;
        }
        if changed {
            sv.rehash();
        }
    }
}

/// Every live symbol whose cross-language validity depends on `target`: holders of a
/// `CrossLangContract` edge to it, plus every other member of a contract `target` is bound to.
pub fn contract_impacted(snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
    contract_impacted_many(snapshot, &BTreeSet::from([target.clone()]))
}

/// The union of [`contract_impacted`] over `targets` in one pass over `snapshot`.
pub fn contract_impacted_many(
    snapshot: &Snapshot,
    targets: &BTreeSet<SymbolId>,
) -> BTreeSet<SymbolId> {
    let mut bound: BTreeMap<String, BTreeSet<&SymbolId>> = BTreeMap::new();
    for target in targets {
        for binding in snapshot
            .symbols
            .get(target)
            .iter()
            .flat_map(|t| contract_bindings(t))
        {
            bound.entry(binding.name).or_default().insert(target);
        }
    }
    snapshot
        .live_symbols()
        .filter(|(sid, sv)| {
            let linked = sv.refs.iter().any(|e| {
                e.kind == EdgeKind::CrossLangContract && e.to != **sid && targets.contains(&e.to)
            });
            linked
                || (!bound.is_empty()
                    && (sv.body.contains(DIRECTIVE) || sv.doc.contains(DIRECTIVE))
                    && contract_bindings(sv).iter().any(|b| {
                        bound
                            .get(&b.name)
                            .is_some_and(|owners| owners.iter().any(|owner| owner != sid))
                    }))
        })
        .map(|(sid, _)| sid.clone())
        .collect()
}

// ─── Schema-carrying contracts ───────────────────────────────────────────────────────────

/// Marker of the canonical-schema suffix the router appends to the contract of every
/// contract-tagged symbol (see [`contract_with_schema`]).
pub const SCHEMA_MARKER: &str = "@sace-contract-schema";

fn comment_prefix(language: &str) -> &'static str {
    match language {
        "python" | "ruby" | "shell" => "#",
        _ => "//",
    }
}

/// `contract` with the canonical schema (or the extraction error) of `sv`'s bindings appended
/// as a language comment, so ANY schema change of a producer changes its public face and the
/// engine's reverse-impact / Phase 2 guards re-check its cross-language consumers, even when
/// the native adapter's contract surface omits field types. Untagged symbols are unchanged.
pub fn contract_with_schema(
    sv: &SymbolVersion,
    contract: &sace_model::Contract,
) -> sace_model::Contract {
    let base = strip_schema_suffix(contract);
    let bindings = contract_bindings(sv);
    if bindings.is_empty() {
        return base;
    }
    let tags: Vec<String> = bindings
        .iter()
        .map(|b| format!("{}:{}", b.name, b.role))
        .collect();
    let schema = match extract_schema(sv) {
        Ok(s) => s
            .fields
            .iter()
            .map(|(k, f)| format!("{k}{}: {}", if f.optional { "?" } else { "" }, f.ty))
            .collect::<Vec<_>>()
            .join("; "),
        Err(e) => format!("<unreadable: {e}>"),
    };
    sace_model::Contract::new(
        base.language.clone(),
        format!(
            "{}\n{} {SCHEMA_MARKER} [{}] {{ {schema} }}",
            base.surface,
            comment_prefix(&sv.language),
            tags.join(", ")
        ),
    )
}

/// `contract` without the [`contract_with_schema`] suffix (the native adapter's own contract).
pub fn strip_schema_suffix(contract: &sace_model::Contract) -> sace_model::Contract {
    let Some(at) = contract.surface.find(SCHEMA_MARKER) else {
        return contract.clone();
    };
    let head = &contract.surface[..at];
    let cut = head.rfind('\n').unwrap_or(0);
    sace_model::Contract::new(contract.language.clone(), &contract.surface[..cut])
}

// ─── Validation ────────────────────────────────────────────────────────────────────────────

fn diag(symbol_id: &str, line: u32, message: String, suggestion: impl Into<String>) -> Diagnostic {
    Diagnostic {
        symbol_id: symbol_id.to_string(),
        line,
        message,
        suggestion: Some(suggestion.into()),
    }
}

fn binding_line(sv: &SymbolVersion, name: &str) -> u32 {
    contract_bindings(sv)
        .into_iter()
        .find(|b| b.name == name)
        .map_or(1, |b| b.line)
}

/// Check every cross-language contract that a symbol of `to_check` participates in, across the
/// whole polyglot `snapshot` (see the module docs for the rules). Diagnostics are anchored to the
/// consumer field (or directive) line they concern.
pub fn validate_cross_lang_contracts(
    snapshot: &Snapshot,
    to_check: &BTreeSet<SymbolId>,
) -> Result<(), Vec<Diagnostic>> {
    let idx = ContractIndex::build(snapshot);
    let mut diags: BTreeSet<(SymbolId, u32, String, Option<String>)> = BTreeSet::new();
    let mut push = |d: Diagnostic| {
        diags.insert((d.symbol_id, d.line, d.message, d.suggestion));
    };

    for (sid, bad) in &idx.malformed {
        if to_check.contains(sid) {
            for m in bad {
                push(diag(
                    sid,
                    m.line,
                    format!("malformed cross-language contract directive: {}", m.message),
                    format!("write `{DIRECTIVE} <Name> producer` or `{DIRECTIVE} <Name> consumer`"),
                ));
            }
        }
    }

    let mut schemas: BTreeMap<SymbolId, Result<CanonicalSchema, String>> = BTreeMap::new();
    let mut schema_of = |sid: &SymbolId| -> Result<CanonicalSchema, String> {
        schemas
            .entry(sid.clone())
            .or_insert_with(|| {
                snapshot
                    .symbols
                    .get(sid)
                    .map_or_else(|| Err(format!("symbol `{sid}` not found")), extract_schema)
            })
            .clone()
    };
    let lang = |sid: &SymbolId| {
        snapshot
            .symbols
            .get(sid)
            .map_or_else(|| "?".to_string(), |s| s.language.clone())
    };

    for (name, members) in &idx.by_name {
        let relevant = members
            .producers
            .iter()
            .chain(members.consumers.iter())
            .any(|s| to_check.contains(s));
        if !relevant {
            continue;
        }

        // Rule 5: duplicate producers.
        if members.producers.len() > 1 {
            let list: Vec<&str> = members.producers.iter().map(String::as_str).collect();
            let anchors: Vec<&SymbolId> = members
                .producers
                .iter()
                .chain(members.consumers.iter())
                .filter(|s| to_check.contains(*s))
                .collect();
            for a in anchors {
                let line = snapshot
                    .symbols
                    .get(a)
                    .map_or(1, |sv| binding_line(sv, name));
                push(diag(
                    a,
                    line,
                    format!(
                        "duplicate producers for cross-language contract `{name}`: {}",
                        list.join(", ")
                    ),
                    "keep exactly one `producer` directive per contract name",
                ));
            }
            continue;
        }

        // Rule 4: dangling consumers.
        let Some(producer) = members.producers.iter().next() else {
            for c in members.consumers.iter().filter(|c| to_check.contains(*c)) {
                let line = snapshot
                    .symbols
                    .get(c)
                    .map_or(1, |sv| binding_line(sv, name));
                push(diag(
                    c,
                    line,
                    format!(
                        "dangling cross-language contract `{name}`: no live producer declares `{DIRECTIVE} {name} producer`"
                    ),
                    "restore the producer, or update/remove this consumer in the same tx",
                ));
            }
            continue;
        };
        let p_lang = lang(producer);
        let producer_checked = to_check.contains(producer);

        // Rule 6 (producer side): its schema must be readable.
        let p_schema = match schema_of(producer) {
            Ok(s) => Some(s),
            Err(e) => {
                let anchors: Vec<&SymbolId> = if producer_checked {
                    vec![producer]
                } else {
                    members
                        .consumers
                        .iter()
                        .filter(|c| to_check.contains(*c))
                        .collect()
                };
                for a in anchors {
                    push(diag(
                        a,
                        1,
                        format!(
                            "cross-language contract `{name}`: cannot derive a canonical schema from producer `{producer}` ({p_lang}): {e}"
                        ),
                        "producers must be plain record types (struct / interface / annotated class)",
                    ));
                }
                None
            }
        };

        for consumer in &members.consumers {
            if consumer == producer || !(producer_checked || to_check.contains(consumer)) {
                continue;
            }
            let Some(csv) = snapshot.symbols.get(consumer) else {
                continue;
            };
            let c_lang = csv.language.clone();
            // The consumer must be linked by a live edge so `callers` and Phase 2 see it.
            let linked = csv
                .refs
                .iter()
                .any(|e| e.kind == EdgeKind::CrossLangContract && &e.to == producer);
            if !linked {
                push(diag(
                    consumer,
                    binding_line(csv, name),
                    format!(
                        "consumer of cross-language contract `{name}` is not linked to its producer `{producer}` (missing CrossLangContract edge)"
                    ),
                    "re-stage this symbol so its contract edges are re-extracted",
                ));
            }
            let c_schema = match schema_of(consumer) {
                Ok(s) => s,
                Err(e) => {
                    push(diag(
                        consumer,
                        binding_line(csv, name),
                        format!(
                            "cross-language contract `{name}`: cannot derive a canonical schema from consumer `{consumer}` ({c_lang}): {e}"
                        ),
                        "consumers must be plain record types (struct / interface / annotated class)",
                    ));
                    continue;
                }
            };
            let Some(p_schema) = &p_schema else { continue };
            for (field, cf) in &c_schema.fields {
                match p_schema.fields.get(field) {
                    None if cf.optional => {}
                    None => push(diag(
                        consumer,
                        cf.line,
                        format!(
                            "cross-language contract `{name}`: producer `{producer}` ({p_lang}) has no field `{field}`, but consumer `{consumer}` ({c_lang}) requires it"
                        ),
                        format!(
                            "rename/remove `{field}` here (or mark it optional), or restore it in the producer in the same tx"
                        ),
                    )),
                    Some(pf) => {
                        if !types_compatible(&pf.ty, &cf.ty) {
                            push(diag(
                                consumer,
                                cf.line,
                                format!(
                                    "cross-language contract `{name}`: field `{field}` type mismatch: producer `{producer}` ({p_lang}) has {}, consumer `{consumer}` ({c_lang}) expects {}",
                                    pf.ty, cf.ty
                                ),
                                format!("change `{field}` to a type compatible with {}", pf.ty),
                            ));
                        }
                        if pf.optional && !cf.optional {
                            push(diag(
                                consumer,
                                cf.line,
                                format!(
                                    "cross-language contract `{name}`: field `{field}` nullability mismatch: producer `{producer}` ({p_lang}) makes it optional, consumer `{consumer}` ({c_lang}) requires it"
                                ),
                                format!(
                                    "mark `{field}` optional/nullable here, or make it required in the producer"
                                ),
                            ));
                        }
                    }
                }
            }
        }
    }

    for d in crate::bridges::validate_rules(snapshot, to_check) {
        push(d);
    }

    if diags.is_empty() {
        Ok(())
    } else {
        Err(diags
            .into_iter()
            .map(|(symbol_id, line, message, suggestion)| Diagnostic {
                symbol_id,
                line,
                message,
                suggestion,
            })
            .collect())
    }
}

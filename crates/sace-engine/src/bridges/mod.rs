//! Universal `provides` / `consumes` boundary linker: a symbol in one language that serves a
//! protocol endpoint (an HTTP route, a SQL table, an environment variable, an event topic, a
//! script, a named contract) and every symbol in any language that uses it are linked by
//! [`EdgeKind::CrossLangContract`] edges, so `callers`, `impact` and `slice_pr` follow them.
//!
//! Pure and deterministic like [`crate::cross_lang`] (no I/O, `BTreeMap`/`BTreeSet` only), and
//! language-agnostic: keys are protocol facts, never language syntax.
//!
//! # Boundary keys
//!
//! | key | example | matched |
//! |---|---|---|
//! | `http:<VERB>:<path>` | `http:GET:/api/orders/*` | like [`crate::cross_lang::http`] routes (`*` params, `/api` mounts) |
//! | `sql:table:<table>` | `sql:table:orders` | exact, lowercased, schema dropped |
//! | `sql:col:<table>.<col>` | `sql:col:orders.total` | exact, lowercased |
//! | `env:<NAME>` | `env:STRIPE_KEY` | exact, case-sensitive |
//! | `event:<topic>` | `event:order.created` | exact |
//! | `script:<runner>:<name>` | `script:npm:build` | exact (runner lowercased) |
//! | `contract:<name>` | `contract:Quote` | exact |
//!
//! # Where facts come from
//!
//! 1. Contract surfaces: a `provides <key>` / `consumes <key>` line of a symbol's
//!    `contract.surface` (emitted by the language adapters: SQL `CREATE TABLE`, config `.env` /
//!    compose / workflow `env:` keys, Rust / Python routes, env reads and SQL literals). HTTP
//!    `provides` lines are read by [`crate::cross_lang::http::provider_endpoints`] alongside the
//!    `<VERB> /<uri> -> <action>` route tables.
//! 2. Declarative rules: the built-in TypeScript / JavaScript pack ([`BUILTIN_RULES`]) plus the
//!    repo's own [`RULES_PATH`] (see [`parse_rules`]), applied to symbol bodies with a linear,
//!    backtracking-free prefix matcher.
//! 3. SQL string literals of TypeScript / JavaScript bodies ([`sql_tables_in_text`]).
//!
//! Every live consumer of a key is linked to every live provider of it (never to itself).

use crate::cross_lang::http;
use sace_model::SymbolId;
use std::collections::BTreeSet;

/// Longest accepted prefix, captured value or key.
pub const MAX_TOKEN: usize = 512;

/// Which side of a boundary a fact is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Provides,
    Consumes,
}

impl Role {
    fn word(self) -> &'static str {
        match self {
            Self::Provides => "provides",
            Self::Consumes => "consumes",
        }
    }
}

/// The protocol family of a key / rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Http,
    Sql,
    Env,
    Event,
    Script,
    Contract,
}

impl Kind {
    fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "http" => Self::Http,
            "sql" => Self::Sql,
            "env" => Self::Env,
            "event" => Self::Event,
            "script" => Self::Script,
            "contract" => Self::Contract,
            _ => return None,
        })
    }
}

/// One boundary fact of a symbol.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Fact {
    pub role: Role,
    /// Canonical key (see the module docs).
    pub key: String,
}

fn bounded(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_TOKEN && !s.contains(char::is_whitespace)
}

fn sql_ident(raw: &str) -> Option<String> {
    let t = raw.trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'));
    let ok = !t.is_empty()
        && t.len() <= 128
        && t.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    ok.then(|| t.to_ascii_lowercase())
}

fn env_name(raw: &str) -> Option<String> {
    let ok = raw.len() <= 128
        && raw
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
    ok.then(|| raw.to_string())
}

/// The `sql:table:` key of a (possibly schema-qualified / quoted) table name.
pub fn sql_table_key(table: &str) -> Option<String> {
    let last = table.rsplit('.').next().unwrap_or(table);
    sql_ident(last).map(|t| format!("sql:table:{t}"))
}

/// Canonical form of `raw` (see the module docs), `None` when it is not a valid key.
pub fn normalize_key(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if !bounded(raw) {
        return None;
    }
    let (kind, rest) = raw.split_once(':')?;
    match Kind::parse(kind)? {
        Kind::Http => {
            let (verb, path) = rest.split_once(':')?;
            if !path.starts_with('/') {
                return None;
            }
            http::canonical_key(verb, path)
        }
        Kind::Sql => {
            if let Some(t) = rest.strip_prefix("table:") {
                sql_table_key(t)
            } else {
                let (t, c) = rest.strip_prefix("col:")?.split_once('.')?;
                Some(format!("sql:col:{}.{}", sql_ident(t)?, sql_ident(c)?))
            }
        }
        Kind::Env => env_name(rest).map(|n| format!("env:{n}")),
        Kind::Event => Some(format!("event:{rest}")),
        Kind::Script => {
            let (runner, name) = rest.split_once(':')?;
            let runner = runner.to_ascii_lowercase();
            let ok = !runner.is_empty()
                && !name.is_empty()
                && runner
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
            ok.then(|| format!("script:{runner}:{name}"))
        }
        Kind::Contract => (!rest.is_empty()
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '/' | '-')))
        .then(|| format!("contract:{rest}")),
    }
}

/// The `provides` / `consumes` lines of a contract surface, canonicalized (invalid keys
/// dropped). Deterministic and sorted.
pub fn surface_facts(surface: &str) -> BTreeSet<Fact> {
    let mut out = BTreeSet::new();
    if !surface.contains("provides ") && !surface.contains("consumes ") {
        return out;
    }
    for line in surface.lines() {
        let t = line.trim();
        let (role, rest) = if let Some(r) = t.strip_prefix("provides ") {
            (Role::Provides, r)
        } else if let Some(r) = t.strip_prefix("consumes ") {
            (Role::Consumes, r)
        } else {
            continue;
        };
        if let Some(key) = normalize_key(rest) {
            out.insert(Fact { role, key });
        }
    }
    out
}

/// A surface line declaring `role` of `key` (what adapters append to their contracts).
pub fn fact_line(role: Role, key: &str) -> String {
    format!("{} {key}", role.word())
}

/// Repo-relative path of the declarative rules file.
pub const RULES_PATH: &str = ".sace/bridges.toml";

/// Rules files larger than this are rejected.
pub const MAX_RULES_BYTES: usize = 256 * 1024;

/// At most this many rules per file.
pub const MAX_RULES: usize = 256;

/// At most this many prefixes per rule (after `{method}` expansion).
pub const MAX_PREFIXES: usize = 128;

/// How a rule reads the value after its prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capture {
    /// The first string literal (`"x"`, `'x'`, `` `x` ``, optionally `f` / `r` / `b`-prefixed).
    Quoted,
    /// An identifier (`[A-Za-z0-9_$]+`), e.g. `process.env.NAME`.
    Ident,
}

/// One declarative rule (see [`parse_rules`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub name: String,
    /// Languages the rule applies to; empty = every code language.
    pub languages: Vec<String>,
    pub role: Role,
    pub kind: Kind,
    /// `(prefix, HTTP method)` pairs after `{method}` expansion.
    pub prefixes: Vec<(String, String)>,
    pub capture: Capture,
    /// `script` rules: the runner of `script:<runner>:<name>`.
    pub runner: Option<String>,
    /// `http` rules: a prefix whose first string literal mounts every captured path.
    pub mount: Option<String>,
    /// `http` rules: accept paths without a leading `/`.
    pub relative: bool,
    /// 1-based line of the rule's header in its file.
    pub line: u32,
    /// The rules-file symbol declaring a repo rule (`None` for built-in rules): every symbol
    /// the rule matches gets a `CrossLangContract` edge to it, so `callers` on a rule lists what
    /// it binds and the rules file joins every matched symbol's closure slice.
    pub origin: Option<SymbolId>,
}

/// A rules-file error: 1-based line and message.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct RuleError {
    pub line: u32,
    pub message: String,
}

mod matcher;
mod rules;

pub(crate) use matcher::BoundaryIndex;

pub use matcher::{
    consumer_edges, facts, link_all, rule_facts, seed_patterns, sql_tables_in_text,
    sql_tables_of_statement, string_literals,
};
pub use rules::{
    BUILTIN_RULES, active_rules, builtin_rules, parse_rules, repo_rules, validate_rules,
};

#[cfg(test)]
mod tests;

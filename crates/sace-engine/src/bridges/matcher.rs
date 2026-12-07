use super::{
    Capture, Fact, Kind, MAX_TOKEN, Role, Rule, active_rules, builtin_rules, normalize_key,
    sql_table_key, surface_facts,
};
use crate::cross_lang::http::{self, Endpoint};
use sace_model::{DependencyEdge, EdgeKind, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// Languages whose bodies are prose or data: no rule applies unless it names them.
const NON_CODE_LANGUAGES: &[&str] = &["markdown", "config", "html", "css", "sql"];

/// Languages the SQL string-literal scanner reads.
const SQL_LITERAL_LANGUAGES: &[&str] = &["typescript", "javascript"];

impl Rule {
    fn applies_to(&self, language: &str) -> bool {
        if self.languages.is_empty() {
            !NON_CODE_LANGUAGES.contains(&language)
        } else {
            self.languages.iter().any(|l| l == language)
        }
    }
}

/// The string literal starting at `at` (after whitespace and an optional `f` / `r` / `b` / `u`
/// / `r#` prefix), or `None`. Bounded by [`MAX_TOKEN`].
fn literal_at(text: &str, at: usize) -> Option<String> {
    let rest = text.get(at..)?;
    let rest = rest.trim_start();
    let rest = rest.trim_start_matches(['f', 'F', 'r', 'R', 'b', 'B', 'u', 'U', '#']);
    let mut chars = rest.chars();
    let quote = chars.next().filter(|c| matches!(c, '"' | '\'' | '`'))?;
    let mut out = String::new();
    let mut escaped = false;
    for c in chars {
        if escaped {
            out.push(c);
            escaped = false;
        } else if c == '\\' {
            escaped = true;
        } else if c == quote {
            return Some(out);
        } else if c == '\n' && quote != '`' {
            return None;
        } else {
            out.push(c);
        }
        if out.len() > MAX_TOKEN {
            return None;
        }
    }
    None
}

fn ident_at(text: &str, at: usize) -> Option<String> {
    let id: String = text
        .get(at..)?
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '$')
        .take(MAX_TOKEN + 1)
        .collect();
    (!id.is_empty() && id.len() <= MAX_TOKEN).then_some(id)
}

/// Whether the call whose prefix ends at `at` has no arguments (`@Get()`).
fn empty_call_at(text: &str, at: usize) -> bool {
    text.get(at..)
        .is_some_and(|r| r.trim_start().starts_with(')'))
}

fn rule_key(rule: &Rule, method: &str, value: &str, mount: Option<&str>) -> Option<String> {
    match rule.kind {
        Kind::Http => {
            let path = match mount {
                Some(m) if !m.is_empty() => {
                    format!("/{}/{}", m.trim_matches('/'), value.trim_start_matches('/'))
                }
                _ if value.starts_with('/') => value.to_string(),
                _ if rule.relative => format!("/{value}"),
                _ => return None,
            };
            if path.contains(char::is_whitespace) {
                return None;
            }
            http::canonical_key(method, &path)
        }
        Kind::Sql => sql_table_key(value),
        Kind::Env => normalize_key(&format!("env:{value}")),
        Kind::Event => normalize_key(&format!("event:{value}")),
        Kind::Contract => normalize_key(&format!("contract:{value}")),
        Kind::Script => normalize_key(&format!(
            "script:{}:{value}",
            rule.runner.as_deref().unwrap_or_default()
        )),
    }
}

/// The facts `rule` derives from `body` (linear: one substring search per prefix, each match
/// reading at most [`MAX_TOKEN`] bytes).
pub fn rule_facts(rule: &Rule, body: &str) -> BTreeSet<Fact> {
    let mut out = BTreeSet::new();
    let mount = rule.mount.as_deref().and_then(|m| {
        body.find(m).map(|at| {
            let end = at + m.len();
            literal_at(body, end).unwrap_or_default()
        })
    });
    for (prefix, method) in &rule.prefixes {
        for (at, _) in body.match_indices(prefix.as_str()) {
            let end = at + prefix.len();
            let value = match rule.capture {
                Capture::Ident => ident_at(body, end),
                Capture::Quoted => literal_at(body, end).or_else(|| {
                    (rule.kind == Kind::Http && mount.is_some() && empty_call_at(body, end))
                        .then(String::new)
                }),
            };
            let Some(value) = value else {
                continue;
            };
            if let Some(key) = rule_key(rule, method, &value, mount.as_deref()) {
                out.insert(Fact {
                    role: rule.role,
                    key,
                });
            }
        }
    }
    out
}

/// Every boundary fact of `sv` under `rules`: its contract-surface lines, the rule matches of
/// its body and (TypeScript / JavaScript) its SQL string literals.
pub fn facts(sv: &SymbolVersion, rules: &[Rule]) -> BTreeSet<Fact> {
    let mut out = BTreeSet::new();
    if !sv.alive {
        return out;
    }
    out.extend(surface_facts(&sv.contract.surface));
    out.extend(body_facts(sv, rules).0);
    out
}

/// The facts of `sv`'s body only (rules + SQL literals, no surface lines), plus the `origin`
/// of every repo rule that matched it.
fn body_facts(sv: &SymbolVersion, rules: &[Rule]) -> (BTreeSet<Fact>, BTreeSet<SymbolId>) {
    let mut out = BTreeSet::new();
    let mut origins = BTreeSet::new();
    if !sv.alive {
        return (out, origins);
    }
    for rule in rules.iter().filter(|r| r.applies_to(&sv.language)) {
        let found = rule_facts(rule, &sv.body);
        if !found.is_empty()
            && let Some(o) = &rule.origin
        {
            origins.insert(o.clone());
        }
        out.extend(found);
    }
    if SQL_LITERAL_LANGUAGES.contains(&sv.language.as_str()) {
        out.extend(sql_tables_in_text(&sv.body).into_iter().map(|key| Fact {
            role: Role::Consumes,
            key,
        }));
    }
    (out, origins)
}

/// Statement words a SQL string literal starts with.
const SQL_START: &[&str] = &[
    "select", "insert", "update", "delete", "with", "merge", "replace", "upsert",
];

/// The string literals of `text` (`"`, `'`, `` ` ``, triple quotes; `//`, `/* */` and `# `
/// comments skipped). Linear and deterministic; meant for SQL detection only.
pub fn string_literals(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let mut line_blank = true;
    while i < b.len() {
        let c = b[i];
        let hash_comment = c == b'#' && b.get(i + 1) == Some(&b' ') && line_blank;
        if c == b'\n' {
            line_blank = true;
        } else if !c.is_ascii_whitespace() {
            line_blank = false;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'/') || hash_comment {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && b.get(i + 1) == Some(&b'*') {
            i += 2;
            while i < b.len() && !(b[i] == b'*' && b.get(i + 1) == Some(&b'/')) {
                i += 1;
            }
            i += 2;
        } else if matches!(c, b'"' | b'\'' | b'`') {
            let triple = b.get(i..i + 3) == Some(&[c, c, c][..]);
            let open = if triple { 3 } else { 1 };
            let start = i + open;
            let mut j = start;
            let mut end = None;
            while j < b.len() {
                if b[j] == b'\\' {
                    j += 2;
                    continue;
                }
                if triple {
                    if b.get(j..j + 3) == Some(&[c, c, c][..]) {
                        end = Some((j, j + 3));
                        break;
                    }
                } else if b[j] == c {
                    end = Some((j, j + 1));
                    break;
                } else if b[j] == b'\n' && c == b'\'' {
                    break;
                }
                j += 1;
            }
            match end {
                Some((close, next)) => {
                    out.push(text.get(start..close).unwrap_or_default().to_string());
                    i = next;
                }
                None => i = j.max(i + 1),
            }
        } else {
            i += 1;
        }
    }
    out
}

/// The `sql:table:` keys a SQL statement text reads or writes (`FROM` / `JOIN` / `INTO` /
/// `UPDATE` targets; `FROM a, b` lists; function calls and sub-queries skipped). `None`-safe on
/// any input; only texts starting with a statement word are read.
pub fn sql_tables_of_statement(sql: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let words: Vec<&str> = sql
        .split(|c: char| c.is_whitespace() || c == ';' || c == '(' || c == ')' || c == ',')
        .collect();
    let first = words.iter().find(|w| !w.is_empty());
    if !first.is_some_and(|w| SQL_START.contains(&w.to_ascii_lowercase().as_str())) {
        return out;
    }
    // Byte-level pass for `FROM a, b` lists and `name(` calls.
    let lower = sql.to_ascii_lowercase();
    for kw in ["from", "join", "into", "update"] {
        let mut from = 0;
        while let Some(pos) = lower[from..].find(kw) {
            let at = from + pos;
            from = at + kw.len();
            let before_ok = at == 0
                || !lower.as_bytes()[at - 1].is_ascii_alphanumeric()
                    && lower.as_bytes()[at - 1] != b'_';
            let after = lower.as_bytes().get(from).copied();
            if !before_ok || !after.is_some_and(|c| c.is_ascii_whitespace()) {
                continue;
            }
            let mut rest = &sql[from..];
            loop {
                let t = rest.trim_start();
                let len = t
                    .find(|c: char| {
                        !(c.is_ascii_alphanumeric()
                            || matches!(c, '_' | '$' | '.' | '"' | '`' | '[' | ']'))
                    })
                    .unwrap_or(t.len());
                let name = &t[..len];
                let after_name = t[len..].trim_start();
                if name.is_empty() || (kw != "into" && after_name.starts_with('(')) {
                    break;
                }
                if matches!(
                    name.to_ascii_lowercase().as_str(),
                    "select" | "lateral" | "only"
                ) {
                    break;
                }
                if let Some(key) = sql_table_key(name) {
                    out.insert(key);
                }
                if kw != "from" {
                    break;
                }
                // `FROM a [AS] x, b`: continue after the next top-level comma of this clause.
                let clause_end = after_name
                    .find([',', '(', ')', ';'])
                    .unwrap_or(after_name.len());
                let between = after_name[..clause_end].split_whitespace().count();
                if after_name[clause_end..].starts_with(',') && between <= 2 {
                    rest = &after_name[clause_end + 1..];
                } else {
                    break;
                }
            }
        }
    }
    out
}

/// The `sql:table:` keys of every SQL string literal in `text`.
pub fn sql_tables_in_text(text: &str) -> BTreeSet<String> {
    let lower_hit = ["select", "insert", "update", "delete"]
        .iter()
        .any(|w| text.contains(w) || text.contains(&w.to_ascii_uppercase()));
    if !lower_hit {
        return BTreeSet::new();
    }
    string_literals(text)
        .iter()
        .flat_map(|s| sql_tables_of_statement(s))
        .collect()
}

/// The endpoint of an `http:` key.
fn endpoint_of(key: &str) -> Option<Endpoint> {
    let (method, path) = key.strip_prefix("http:")?.split_once(':')?;
    Some(Endpoint {
        method: method.to_string(),
        path: path.to_string(),
    })
}

fn edge(to: &SymbolId) -> DependencyEdge {
    DependencyEdge {
        to: to.clone(),
        kind: EdgeKind::CrossLangContract,
    }
}

/// What one symbol contributes: the HTTP requests it makes (TypeScript client calls included),
/// the other keys it consumes, and the repo rules that matched it.
#[derive(Debug, Default)]
struct Usage {
    calls: Vec<Endpoint>,
    keys: BTreeSet<String>,
    origins: BTreeSet<SymbolId>,
}

fn usage(sv: &SymbolVersion, rules: &[Rule]) -> Usage {
    let (body, origins) = body_facts(sv, rules);
    let mut calls: BTreeSet<Endpoint> = http::consumer_endpoints(sv).into_iter().collect();
    let mut keys = BTreeSet::new();
    let consumed = surface_facts(&sv.contract.surface)
        .into_iter()
        .chain(body)
        .filter(|f| f.role == Role::Consumes);
    for f in consumed {
        match endpoint_of(&f.key) {
            Some(ep) => {
                calls.insert(ep);
            }
            None => {
                keys.insert(f.key);
            }
        }
    }
    Usage {
        calls: calls.into_iter().collect(),
        keys,
        origins,
    }
}

/// Edges of one consumer: its calls resolved against `routes` (never against its own routes),
/// its keys against `providers`, and its matched repo rules.
fn usage_edges(
    sid: &SymbolId,
    u: &Usage,
    routes: &[(SymbolId, Endpoint)],
    providers: &BTreeMap<String, BTreeSet<SymbolId>>,
) -> BTreeSet<DependencyEdge> {
    let mut edges: BTreeSet<DependencyEdge> = u.origins.iter().map(edge).collect();
    if !u.calls.is_empty() {
        let others: Vec<(SymbolId, Endpoint)> =
            routes.iter().filter(|(p, _)| p != sid).cloned().collect();
        for c in &u.calls {
            edges.extend(http::resolve(&others, c).iter().map(edge));
        }
    }
    for k in &u.keys {
        if let Some(ps) = providers.get(k) {
            edges.extend(ps.iter().map(edge));
        }
    }
    edges.retain(|e| &e.to != sid);
    edges
}

/// Add the boundary edges of every live symbol of `snapshot` to `updates` (one index for the
/// whole snapshot; replaces [`http::link_all`], whose behaviour it keeps when no fact exists).
pub fn link_all(snapshot: &Snapshot, updates: &mut BTreeMap<SymbolId, BTreeSet<DependencyEdge>>) {
    let rules = active_rules(snapshot);
    let mut routes = http::provider_index(snapshot);
    let mut providers: BTreeMap<String, BTreeSet<SymbolId>> = BTreeMap::new();
    for (sid, sv) in snapshot.live_symbols() {
        let provided = surface_facts(&sv.contract.surface)
            .into_iter()
            .filter(|f| !f.key.starts_with("http:"))
            .chain(body_facts(sv, &rules).0)
            .filter(|f| f.role == Role::Provides);
        for f in provided {
            match endpoint_of(&f.key) {
                Some(ep) => routes.push((sid.clone(), ep)),
                None => {
                    providers.entry(f.key).or_default().insert(sid.clone());
                }
            }
        }
    }
    let has_repo_rules = rules.iter().any(|r| r.origin.is_some());
    if routes.is_empty() && providers.is_empty() && !has_repo_rules {
        return;
    }
    for (sid, sv) in snapshot.live_symbols() {
        let edges = usage_edges(sid, &usage(sv, &rules), &routes, &providers);
        if !edges.is_empty() {
            updates.entry(sid.clone()).or_default().extend(edges);
        }
    }
}

/// The body substring a provider of `key` must contain (case-insensitive for SQL keys).
fn needle(key: &str) -> Option<(String, bool)> {
    let (kind, rest) = key.split_once(':')?;
    Some(match kind {
        "sql" => {
            let rest = rest
                .strip_prefix("table:")
                .or_else(|| rest.strip_prefix("col:"))?;
            (rest.rsplit('.').next().unwrap_or(rest).to_string(), true)
        }
        "script" => (rest.split_once(':')?.1.to_string(), false),
        _ => (rest.to_string(), false),
    })
}

fn contains_ci(hay: &str, needle: &str) -> bool {
    let n = needle.as_bytes();
    !n.is_empty()
        && hay
            .as_bytes()
            .windows(n.len())
            .any(|w| w.eq_ignore_ascii_case(n))
}

/// The `CrossLangContract` edges `symbol` should carry in `snapshot`: one to every live provider
/// of each key it consumes, its HTTP calls resolved against every live route (adapter route
/// tables, `provides http:` lines, rule-derived routes), and one to each repo rule matching it.
/// Returns at once for a symbol that uses nothing, so it is cheap against a full snapshot.
pub fn consumer_edges(snapshot: &Snapshot, symbol: &SymbolVersion) -> BTreeSet<DependencyEdge> {
    if !symbol.alive {
        return BTreeSet::new();
    }
    let rules = active_rules(snapshot);
    let u = usage(symbol, &rules);
    if u.calls.is_empty() && u.keys.is_empty() {
        return u.origins.iter().map(edge).collect();
    }
    // @sace-calls hit
    // @sace-calls collect
    let probe = Probe::new(&symbol.symbol_id, &u);
    let mut routes = if u.calls.is_empty() {
        Vec::new()
    } else {
        http::provider_index(snapshot)
    };
    let mut providers: BTreeMap<String, BTreeSet<SymbolId>> = BTreeMap::new();
    for (sid, sv) in snapshot.live_symbols() {
        if let Some(route_hit) = probe.hit(sid, sv) {
            probe.collect(
                sid,
                route_hit,
                provided_facts(sv, &rules),
                &mut routes,
                &mut providers,
            );
        }
    }
    usage_edges(&symbol.symbol_id, &u, &routes, &providers)
}

/// The provider facts of one snapshot, extracted once (on the first consumer that needs them) so
/// that linking many consumers never rescans it. [`BoundaryIndex::edges`] answers exactly like
/// [`consumer_edges`].
pub(crate) struct BoundaryIndex<'a> {
    snapshot: &'a Snapshot,
    rules: Vec<Rule>,
    scanned: Option<Providers<'a>>,
}

struct Providers<'a> {
    routes: Vec<(SymbolId, Endpoint)>,
    facts: Vec<(&'a SymbolId, &'a SymbolVersion, Vec<Fact>)>,
}

impl<'a> BoundaryIndex<'a> {
    pub(crate) fn new(snapshot: &'a Snapshot) -> Self {
        Self {
            snapshot,
            rules: active_rules(snapshot),
            scanned: None,
        }
    }

    pub(crate) fn edges(&mut self, symbol: &SymbolVersion) -> BTreeSet<DependencyEdge> {
        if !symbol.alive {
            return BTreeSet::new();
        }
        let u = usage(symbol, &self.rules);
        if u.calls.is_empty() && u.keys.is_empty() {
            return u.origins.iter().map(edge).collect();
        }
        let (snapshot, rules) = (self.snapshot, &self.rules);
        let scanned = self.scanned.get_or_insert_with(|| Providers {
            routes: http::provider_index(snapshot),
            facts: snapshot
                .live_symbols()
                .filter_map(|(sid, sv)| {
                    let facts = provided_facts(sv, rules);
                    (!facts.is_empty()).then_some((sid, sv, facts))
                })
                .collect(),
        });
        let probe = Probe::new(&symbol.symbol_id, &u);
        let mut routes = if u.calls.is_empty() {
            Vec::new()
        } else {
            scanned.routes.clone()
        };
        let mut providers: BTreeMap<String, BTreeSet<SymbolId>> = BTreeMap::new();
        for (sid, sv, facts) in &scanned.facts {
            if let Some(route_hit) = probe.hit(sid, sv) {
                probe.collect(sid, route_hit, facts.clone(), &mut routes, &mut providers);
            }
        }
        usage_edges(&symbol.symbol_id, &u, &routes, &providers)
    }
}

/// The facts `sv` provides: its surface lines (HTTP lines are already in the route tables) and
/// the rule matches of its body.
fn provided_facts(sv: &SymbolVersion, rules: &[Rule]) -> Vec<Fact> {
    surface_facts(&sv.contract.surface)
        .into_iter()
        .filter(|f| !f.key.starts_with("http:"))
        .chain(body_facts(sv, rules).0)
        .filter(|f| f.role == Role::Provides)
        .collect()
}

/// The substrings that select which providers one consumer is matched against.
struct Probe<'u> {
    consumer: &'u SymbolId,
    usage: &'u Usage,
    lasts: BTreeSet<&'u str>,
    needles: Vec<(String, bool)>,
}

impl<'u> Probe<'u> {
    fn new(consumer: &'u SymbolId, usage: &'u Usage) -> Self {
        Self {
            consumer,
            usage,
            lasts: usage
                .calls
                .iter()
                .filter_map(|c| c.path.rsplit('/').find(|s| !s.is_empty() && *s != "*"))
                .collect(),
            needles: usage.keys.iter().filter_map(|k| needle(k)).collect(),
        }
    }

    /// `Some(route_hit)` when `sv` may provide something the consumer uses.
    fn hit(&self, sid: &SymbolId, sv: &SymbolVersion) -> Option<bool> {
        if sid == self.consumer {
            return None;
        }
        let route_hit = self.lasts.iter().any(|l| sv.body.contains(l));
        let key_hit = self.needles.iter().any(|(n, ci)| {
            if *ci {
                contains_ci(&sv.body, n)
            } else {
                sv.body.contains(n.as_str())
            }
        }) || (!self.usage.keys.is_empty()
            && sv.contract.surface.contains("provides "));
        (route_hit || key_hit).then_some(route_hit)
    }

    fn collect(
        &self,
        sid: &SymbolId,
        route_hit: bool,
        facts: Vec<Fact>,
        routes: &mut Vec<(SymbolId, Endpoint)>,
        providers: &mut BTreeMap<String, BTreeSet<SymbolId>>,
    ) {
        for f in facts {
            match endpoint_of(&f.key) {
                Some(ep) if route_hit => routes.push((sid.clone(), ep)),
                None if self.usage.keys.contains(&f.key) => {
                    providers.entry(f.key).or_default().insert(sid.clone());
                }
                _ => {}
            }
        }
    }
}

/// Body substrings locating the providers of every key `sv` consumes under its contract surface
/// and the built-in rules (repo rules need the snapshot; their matches reach the rules file
/// through the rule edge instead).
pub fn seed_patterns(sv: &SymbolVersion) -> Vec<String> {
    let mut out = BTreeSet::new();
    for f in facts(sv, &builtin_rules()) {
        if f.role != Role::Consumes {
            continue;
        }
        let Some((kind, rest)) = f.key.split_once(':') else {
            continue;
        };
        match kind {
            "http" => {
                if let Some(ep) = endpoint_of(&f.key) {
                    out.extend(http::path_seeds(&ep.path));
                }
            }
            "env" => {
                out.insert(format!("{rest}="));
                out.insert(format!("{rest}:"));
            }
            "sql" => {
                let t = rest.rsplit(['.', ':']).next().unwrap_or(rest);
                for name in [t.to_string(), t.to_ascii_uppercase()] {
                    for kw in ["TABLE", "table", "EXISTS", "exists", "VIEW", "view"] {
                        out.insert(format!("{kw} {name}"));
                    }
                }
            }
            "script" => {
                if let Some((_, name)) = rest.split_once(':') {
                    out.insert(name.to_string());
                }
            }
            _ => {
                out.insert(format!("\"{rest}\""));
                out.insert(format!("'{rest}'"));
            }
        }
    }
    out.into_iter().collect()
}

//! HTTP endpoint bridge: links a client request in one language (a TypeScript / JavaScript
//! `fetch`, `axios` or Angular `HttpClient` call) to the server route that serves it in another
//! (a Laravel `Route::get(...)`, ...) through a canonical endpoint key such as
//! `http:GET:/api/projects/*/assets`, as an [`EdgeKind::CrossLangContract`] edge from the calling
//! symbol to the route symbol (so `callers` of a route lists its clients).
//!
//! - **Providers** come from contract surfaces: every line `<VERB> /<uri> -> <action>` (the route
//!   table the PHP adapter appends; `ANY` = every method, `GET|HEAD` lists expand). Any adapter
//!   that emits the same lines for its framework's routes is bridged with no engine change.
//! - **Consumers** come from TypeScript / JavaScript bodies, read by a small comment- and
//!   string-aware scanner: `fetch` / `$fetch` / `ofetch` / `ky` / `got` / `useFetch(url, { method })`,
//!   `axios(url | config)`, any `<receiver>.get|post|put|patch|delete|head|options<T>(url, ...)`
//!   and `<receiver>.request(...)`. The URL is a string, a template literal, a `+` concatenation
//!   or a local `const` holding one; it must contain a literal path.
//! - **Keys**: the method is uppercased (`*` when unknown); the origin, a leading base-URL
//!   interpolation (`${this.apiUrl}`), the query and the hash are dropped; `{p}`, `{p?}`, `:p`,
//!   `${expr}` segments become `*`; empty segments (trailing `/`) vanish.
//! - **Matching**: segment by segment, a route `*` accepts any segment, a client `*` only a route
//!   `*`, literals must be equal, and at least one literal must agree (so a catch-all `/{any}`
//!   never matches). The most specific routes win. Only when no route matches the path as
//!   written, the routes under an `/api` (`/api/v<N>`) mount are tried without it, for clients
//!   whose base URL hides the mount (`apiClient.get('/projects')`).
//! - An edge exists only when a live provider matches, so a call to an external or unknown URL
//!   never produces an edge or a diagnostic.

use sace_model::{DependencyEdge, EdgeKind, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// Methods a route or a call can name; anything else (`ANY`, a non-literal) is `*`.
const METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS"];

/// Member calls named after their HTTP method (`axios.get`, `this.http.post<T>`).
const VERB_CALLS: &[&str] = &["get", "post", "put", "patch", "delete", "head", "options"];

/// Plain calls with `fetch` semantics: `(url, { method })`, `GET` by default.
const FETCH_CALLS: &[&str] = &["fetch", "$fetch", "ofetch", "useFetch", "ky", "got"];

/// Languages whose bodies are scanned for client calls.
const CONSUMER_LANGUAGES: &[&str] = &["typescript", "javascript"];

/// Languages whose contract surfaces are prose or data, never a route table.
const NON_CODE_LANGUAGES: &[&str] = &["markdown", "config", "html", "css", "sql"];

/// Stand-in for one interpolated / parameter part of a URL while it is normalized.
const PARAM: char = '\u{1}';

/// Nesting bound of `${ `...` }` templates (deeper input is skipped flat, never recursed).
const MAX_TEMPLATE_DEPTH: usize = 32;

/// One HTTP endpoint: a route a provider serves or a request a consumer makes.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Endpoint {
    /// Uppercase method, or `*` (any).
    pub method: String,
    /// Canonical path: `/`-joined segments, `*` for each parameter.
    pub path: String,
}

impl Endpoint {
    /// The canonical contract key, e.g. `http:GET:/api/projects/*/assets`.
    pub fn key(&self) -> String {
        format!("http:{}:{}", self.method, self.path)
    }
}

/// Uppercase HTTP method, `*` for `ANY` or anything unknown.
pub fn normalize_method(raw: &str) -> String {
    let m = raw.trim().to_ascii_uppercase();
    if METHODS.contains(&m.as_str()) {
        m
    } else {
        "*".into()
    }
}

/// Replace every `${expr}` and `{param}` / `{param?}` with [`PARAM`].
fn mark_params(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        let opens = c == '{' || (c == '$' && chars.peek() == Some(&'{'));
        if !opens {
            out.push(c);
            continue;
        }
        if c == '$' {
            chars.next();
        }
        let mut depth = 1usize;
        for n in chars.by_ref() {
            if n == '{' {
                depth += 1;
            } else if n == '}' {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
        }
        out.push(PARAM);
    }
    out
}

/// Canonical path of a URL or route template (see the module docs); `None` when only a
/// base-URL interpolation is left (`${url}`).
pub fn normalize_path(raw: &str) -> Option<String> {
    let marked = mark_params(raw);
    let mut rest = marked.trim();
    if let Some(r) = rest
        .strip_prefix("https://")
        .or_else(|| rest.strip_prefix("http://"))
        .or_else(|| rest.strip_prefix("//"))
    {
        rest = r.find('/').map_or("", |i| &r[i..]);
    }
    let had_base = rest.starts_with(PARAM);
    rest = rest.trim_start_matches(PARAM);
    let rest = &rest[..rest.find(['?', '#']).unwrap_or(rest.len())];
    if had_base && rest.is_empty() {
        return None;
    }
    let segments: Vec<&str> = rest
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| {
            if s.contains(PARAM)
                || (s.len() > 1 && s.starts_with(':'))
                || (s.len() > 2 && s.starts_with('<') && s.ends_with('>'))
            {
                "*"
            } else {
                s
            }
        })
        .collect();
    Some(format!("/{}", segments.join("/")))
}

/// The canonical key of `method` + `url` (any client URL or server route template).
pub fn canonical_key(method: &str, url: &str) -> Option<String> {
    normalize_path(url).map(|path| {
        Endpoint {
            method: normalize_method(method),
            path,
        }
        .key()
    })
}

/// `uri` plus one variant per trailing optional `{param?}` segment left out.
fn optional_variants(uri: &str) -> Vec<String> {
    let mut out = vec![uri.to_string()];
    let mut cur = uri.trim_end_matches('/');
    while let Some((head, last)) = cur.rsplit_once('/') {
        if !(last.starts_with('{') && last.ends_with("?}")) {
            break;
        }
        cur = head;
        out.push(if cur.is_empty() {
            "/".into()
        } else {
            cur.into()
        });
    }
    out
}

/// The routes `sv` serves: one endpoint per `<VERB> /<uri> -> <action>` line of its contract
/// surface (`GET|HEAD` lists and trailing optional `{param?}` segments expand), plus one per
/// `provides http:<VERB>:<path>` boundary line (see [`crate::bridges`]).
pub fn provider_endpoints(sv: &SymbolVersion) -> Vec<Endpoint> {
    let surface = &sv.contract.surface;
    if !sv.alive
        || NON_CODE_LANGUAGES.contains(&sv.language.as_str())
        || !(surface.contains(" -> ") || surface.contains("provides http:"))
    {
        return Vec::new();
    }
    let mut out = BTreeSet::new();
    for line in surface.lines() {
        if let Some(key) = line.trim().strip_prefix("provides ") {
            if let Some((method, path)) = crate::bridges::normalize_key(key)
                .as_deref()
                .and_then(|k| k.strip_prefix("http:"))
                .and_then(|k| k.split_once(':'))
            {
                out.insert(Endpoint {
                    method: method.to_string(),
                    path: path.to_string(),
                });
            }
            continue;
        }
        let Some((head, _action)) = line.split_once(" -> ") else {
            continue;
        };
        let Some((verbs, uri)) = head.trim().split_once(' ') else {
            continue;
        };
        let uri = uri.trim();
        if !uri.starts_with('/')
            || uri.contains(char::is_whitespace)
            || !verbs.split('|').all(|v| v == "ANY" || METHODS.contains(&v))
        {
            continue;
        }
        for verb in verbs.split('|') {
            for variant in optional_variants(uri) {
                if let Some(path) = normalize_path(&variant) {
                    out.insert(Endpoint {
                        method: normalize_method(verb),
                        path,
                    });
                }
            }
        }
    }
    out.into_iter().collect()
}

// ─── Client-call scanner ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Ident(String),
    /// A string or template literal (each `${...}` replaced by [`PARAM`]).
    Str(String),
    Punct(char),
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Read a `'` / `"` string starting after its quote; returns `(text, index past it)`. An
/// unterminated string ends at the line break.
fn read_quoted(chars: &[char], mut i: usize, quote: char) -> (String, usize) {
    let mut s = String::new();
    while let Some(&c) = chars.get(i) {
        i += 1;
        if c == '\\' {
            if let Some(&n) = chars.get(i) {
                s.push(n);
                i += 1;
            }
        } else if c == quote || c == '\n' {
            break;
        } else {
            s.push(c);
        }
    }
    (s, i)
}

/// Read a template literal starting after its backtick.
fn read_template(chars: &[char], mut i: usize, depth: usize) -> (String, usize) {
    let mut s = String::new();
    while let Some(&c) = chars.get(i) {
        i += 1;
        if c == '\\' {
            if let Some(&n) = chars.get(i) {
                s.push(n);
                i += 1;
            }
        } else if c == '`' {
            break;
        } else if c == '$' && chars.get(i) == Some(&'{') {
            i = skip_interpolation(chars, i + 1, depth + 1);
            s.push(PARAM);
        } else {
            s.push(c);
        }
    }
    (s, i)
}

/// Index just past the `}` closing the `${` expression whose body starts at `i`.
fn skip_interpolation(chars: &[char], mut i: usize, depth: usize) -> usize {
    let mut braces = 1usize;
    while let Some(&c) = chars.get(i) {
        i += 1;
        match c {
            '{' => braces += 1,
            '}' => {
                braces -= 1;
                if braces == 0 {
                    break;
                }
            }
            '\'' | '"' => i = read_quoted(chars, i, c).1,
            '`' if depth < MAX_TEMPLATE_DEPTH => i = read_template(chars, i, depth).1,
            _ => {}
        }
    }
    i
}

fn tokenize(body: &str) -> Vec<Tok> {
    let chars: Vec<char> = body.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(&c) = chars.get(i) {
        let next = chars.get(i + 1).copied();
        if c.is_whitespace() {
            i += 1;
        } else if c == '/' && next == Some('/') {
            while chars.get(i).is_some_and(|c| *c != '\n') {
                i += 1;
            }
        } else if c == '/' && next == Some('*') {
            i += 2;
            while i < chars.len() && !(chars[i] == '*' && chars.get(i + 1) == Some(&'/')) {
                i += 1;
            }
            i += 2;
        } else if c == '\'' || c == '"' {
            let (s, end) = read_quoted(&chars, i + 1, c);
            out.push(Tok::Str(s));
            i = end;
        } else if c == '`' {
            let (s, end) = read_template(&chars, i + 1, 0);
            out.push(Tok::Str(s));
            i = end;
        } else if is_ident(c) {
            let start = i;
            while chars.get(i).is_some_and(|c| is_ident(*c)) {
                i += 1;
            }
            out.push(Tok::Ident(chars[start..i].iter().collect()));
        } else {
            out.push(Tok::Punct(c));
            i += 1;
        }
    }
    out
}

/// Index of the `(` opening a call whose callee ends just before `at` (an optional generic
/// argument list `<T[]>` in between).
fn call_open(toks: &[Tok], at: usize) -> Option<usize> {
    let mut i = at;
    if toks.get(i) == Some(&Tok::Punct('<')) {
        let mut depth = 0usize;
        loop {
            match toks.get(i)? {
                Tok::Punct('<') => depth += 1,
                Tok::Punct('>') => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                Tok::Punct(';' | '(' | ')' | '{' | '}') => return None,
                _ => {}
            }
            i += 1;
        }
        i += 1;
    }
    (toks.get(i) == Some(&Tok::Punct('('))).then_some(i)
}

/// The top-level arguments of the call whose `(` is at `open`.
fn call_args(toks: &[Tok], open: usize) -> Vec<&[Tok]> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = open + 1;
    for (i, t) in toks.iter().enumerate().skip(open) {
        match t {
            Tok::Punct('(' | '[' | '{') => depth += 1,
            Tok::Punct(')' | ']' | '}') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    if let Some(arg) = toks.get(start..i).filter(|a| !a.is_empty()) {
                        out.push(arg);
                    }
                    return out;
                }
            }
            Tok::Punct(',') if depth == 1 => {
                out.push(toks.get(start..i).unwrap_or_default());
                start = i + 1;
            }
            _ => {}
        }
    }
    out
}

/// Whether `url` (after a leading base interpolation) reads as an HTTP URL or path.
fn looks_like_url(url: &str) -> bool {
    let t = url.trim_start_matches(PARAM);
    if t.starts_with('/') || t.starts_with("http://") || t.starts_with("https://") {
        return true;
    }
    t.contains('/')
        && !t.contains("://")
        && !t.contains(char::is_whitespace)
        && t.chars().next().is_some_and(char::is_alphanumeric)
}

/// The URL an argument spells: strings, templates, `+` concatenations and names of local
/// string `consts`; any other operand is a parameter. `None` unless a literal part is a URL.
fn url_of(arg: &[Tok], consts: &BTreeMap<String, String>) -> Option<String> {
    let mut url = String::new();
    let mut literal = false;
    for part in arg.split(|t| *t == Tok::Punct('+')) {
        match part {
            [] => return None,
            [Tok::Str(s)] => {
                url.push_str(s);
                literal = true;
            }
            [Tok::Ident(id)] => match consts.get(id) {
                Some(v) => {
                    url.push_str(v);
                    literal = true;
                }
                None => url.push(PARAM),
            },
            _ => url.push(PARAM),
        }
    }
    (literal && looks_like_url(&url)).then_some(url)
}

/// The value tokens of property `key` of the object literal `obj` (`{ key: value, ... }`).
fn prop<'a>(obj: &'a [Tok], key: &str) -> Option<&'a [Tok]> {
    let mut depth = 0usize;
    for (i, t) in obj.iter().enumerate() {
        match t {
            Tok::Punct('{' | '(' | '[') => depth += 1,
            Tok::Punct('}' | ')' | ']') => depth = depth.saturating_sub(1),
            Tok::Ident(k) | Tok::Str(k)
                if depth == 1
                    && k == key
                    && obj.get(i + 1) == Some(&Tok::Punct(':'))
                    && matches!(
                        i.checked_sub(1).and_then(|p| obj.get(p)),
                        Some(Tok::Punct('{' | ','))
                    ) =>
            {
                let start = i + 2;
                let mut inner = 0usize;
                let mut end = start;
                while let Some(v) = obj.get(end) {
                    match v {
                        Tok::Punct('{' | '(' | '[') => inner += 1,
                        Tok::Punct('}' | ')' | ']' | ',') if inner == 0 => break,
                        Tok::Punct('}' | ')' | ']') => inner -= 1,
                        _ => {}
                    }
                    end += 1;
                }
                return obj.get(start..end);
            }
            _ => {}
        }
    }
    None
}

fn is_object(arg: &[Tok]) -> bool {
    arg.first() == Some(&Tok::Punct('{'))
}

/// The method an object-literal options argument sets: its literal `method`, `GET` when it
/// sets none, `None` (unknown) when it is not an object literal, spreads other options or
/// sets a non-literal method.
fn option_method(arg: &[Tok]) -> Option<String> {
    if !is_object(arg) {
        return None;
    }
    match prop(arg, "method") {
        Some([Tok::Str(m)]) => Some(m.clone()),
        Some(_) => None,
        None => {
            let spread = arg
                .windows(3)
                .any(|w| w.iter().all(|t| *t == Tok::Punct('.')));
            let shorthand = arg.iter().any(|t| *t == Tok::Ident("method".into()));
            (!spread && !shorthand).then(|| "GET".into())
        }
    }
}

/// `(url, { method })` calls: `fetch` and friends, `axios(url, config)`.
fn fetch_call(args: &[&[Tok]], consts: &BTreeMap<String, String>) -> Option<(String, String)> {
    let url = url_of(args.first()?, consts)?;
    let method = args.get(1).map_or_else(
        || "GET".to_string(),
        |init| option_method(init).unwrap_or_else(|| "*".into()),
    );
    Some((method, url))
}

/// A request-config object (`{ url, method }`, `GET` by default).
fn config_call(config: &[Tok], consts: &BTreeMap<String, String>) -> Option<(String, String)> {
    let url = url_of(prop(config, "url")?, consts)?;
    Some((option_method(config).unwrap_or_else(|| "*".into()), url))
}

/// `.request('GET', url)` (Angular), `.request({ url, method })` (axios), `.request(url, init)`.
fn request_call(args: &[&[Tok]], consts: &BTreeMap<String, String>) -> Option<(String, String)> {
    match args.first()? {
        [Tok::Str(m)] if METHODS.contains(&m.to_ascii_uppercase().as_str()) => {
            Some((m.clone(), url_of(args.get(1)?, consts)?))
        }
        first if is_object(first) => config_call(first, consts),
        first => Some((
            args.get(1)
                .and_then(|init| option_method(init))
                .unwrap_or_else(|| "*".into()),
            url_of(first, consts)?,
        )),
    }
}

/// `const|let|var <name> = <string expression>` declarations of `toks` (first one wins).
fn string_consts(toks: &[Tok]) -> BTreeMap<String, String> {
    let none = BTreeMap::new();
    let mut out = BTreeMap::new();
    for (i, t) in toks.iter().enumerate() {
        if !matches!(t, Tok::Ident(k) if matches!(k.as_str(), "const" | "let" | "var")) {
            continue;
        }
        let Some(Tok::Ident(name)) = toks.get(i + 1) else {
            continue;
        };
        let Some(eq) = toks
            .iter()
            .enumerate()
            .skip(i + 2)
            .take(16)
            .take_while(|(_, t)| **t != Tok::Punct(';'))
            .find(|(_, t)| **t == Tok::Punct('='))
            .map(|(j, _)| j)
        else {
            continue;
        };
        let rest = toks.get(eq + 1..).unwrap_or_default();
        if rest.first() == Some(&Tok::Punct('>')) || rest.first() == Some(&Tok::Punct('=')) {
            continue;
        }
        let end = rest
            .iter()
            .position(|t| match t {
                Tok::Punct(';' | ',' | ')' | '}') => true,
                Tok::Ident(k) => matches!(
                    k.as_str(),
                    "const" | "let" | "var" | "return" | "await" | "if" | "for"
                ),
                _ => false,
            })
            .unwrap_or(rest.len());
        if let Some(url) = rest.get(..end).and_then(|value| url_of(value, &none)) {
            out.entry(name.clone()).or_insert(url);
        }
    }
    out
}

/// Normalize one scanned call (a trailing `${...}` glued to a literal is a query suffix).
fn endpoint(method: &str, url: &str) -> Option<Endpoint> {
    let mut url = url;
    if let Some(head) = url.strip_suffix(PARAM)
        && !head.is_empty()
        && !head.ends_with('/')
        && !head.ends_with(PARAM)
    {
        url = head;
    }
    let path = normalize_path(url)?;
    if path.split('/').all(|s| s.is_empty() || s == "*") {
        return None;
    }
    Some(Endpoint {
        method: normalize_method(method),
        path,
    })
}

/// Every HTTP request a TypeScript / JavaScript body makes (see the module docs), sorted.
pub fn calls_in_body(body: &str) -> Vec<Endpoint> {
    let toks = tokenize(body);
    let consts = string_consts(&toks);
    let mut out = BTreeSet::new();
    for (i, t) in toks.iter().enumerate() {
        let Tok::Ident(name) = t else {
            continue;
        };
        let member = i
            .checked_sub(1)
            .is_some_and(|p| toks.get(p) == Some(&Tok::Punct('.')));
        let Some(open) = call_open(&toks, i + 1) else {
            continue;
        };
        let args = call_args(&toks, open);
        let name = name.as_str();
        let call = if member && VERB_CALLS.contains(&name) {
            url_of(args.first().copied().unwrap_or_default(), &consts)
                .map(|url| (name.to_string(), url))
        } else if member && name == "request" {
            request_call(&args, &consts)
        } else if !member && FETCH_CALLS.contains(&name) {
            fetch_call(&args, &consts)
        } else if !member && name == "axios" {
            match args.first() {
                Some(first) if is_object(first) => config_call(first, &consts),
                _ => fetch_call(&args, &consts),
            }
        } else {
            None
        };
        if let Some((method, url)) = call
            && let Some(ep) = endpoint(&method, &url)
        {
            out.insert(ep);
        }
    }
    out.into_iter().collect()
}

/// The HTTP requests `sv` makes ([`calls_in_body`] of a live TypeScript / JavaScript symbol).
pub fn consumer_endpoints(sv: &SymbolVersion) -> Vec<Endpoint> {
    let body = &sv.body;
    if !sv.alive
        || !CONSUMER_LANGUAGES.contains(&sv.language.as_str())
        || !body.contains('(')
        || !body.contains('/')
        || !(body.contains('\'') || body.contains('"') || body.contains('`'))
    {
        return Vec::new();
    }
    calls_in_body(body)
}

// ─── Matching ──────────────────────────────────────────────────────────────────────────

fn segments(path: &str) -> Vec<&str> {
    path.split('/').filter(|s| !s.is_empty()).collect()
}

/// Literal segments a route path and a client path agree on, `None` when the route cannot
/// serve the path (or agrees on no literal at all).
fn path_score(route: &[&str], client: &[&str]) -> Option<usize> {
    if route.len() != client.len() {
        return None;
    }
    let mut score = 0;
    for (r, c) in route.iter().zip(client) {
        if *r == "*" {
            continue;
        }
        if r != c {
            return None;
        }
        score += 1;
    }
    (score > 0).then_some(score)
}

fn methods_match(route: &str, client: &str) -> bool {
    route == "*" || client == "*" || route == client || (route == "GET" && client == "HEAD")
}

/// Lengths of the `/api` / `/api/v<N>` mounts `route` starts with.
fn mounts(route: &[&str]) -> Vec<usize> {
    let mut out = Vec::new();
    if route.first() == Some(&"api") {
        out.push(1);
        if route.get(1).is_some_and(|v| {
            v.len() > 1 && v.starts_with('v') && v[1..].chars().all(|c| c.is_ascii_digit())
        }) {
            out.push(2);
        }
    }
    out
}

/// The most specific routes of `providers` serving `client` (see the module docs).
pub fn resolve(providers: &[(SymbolId, Endpoint)], client: &Endpoint) -> BTreeSet<SymbolId> {
    let c = segments(&client.path);
    let best = |unmounted: bool| {
        let mut top = 0usize;
        let mut hits = BTreeSet::new();
        for (sid, route) in providers {
            if !methods_match(&route.method, &client.method) {
                continue;
            }
            let r = segments(&route.path);
            let offsets = if unmounted { mounts(&r) } else { vec![0] };
            for off in offsets {
                let Some(score) = r.get(off..).and_then(|rest| path_score(rest, &c)) else {
                    continue;
                };
                if score > top {
                    top = score;
                    hits.clear();
                }
                if score == top {
                    hits.insert(sid.clone());
                }
            }
        }
        hits
    };
    let exact = best(false);
    if !exact.is_empty() || c.first() == Some(&"api") {
        return exact;
    }
    best(true)
}

/// Every route of every live symbol of `snapshot`, as `(provider, endpoint)` pairs.
pub fn provider_index(snapshot: &Snapshot) -> Vec<(SymbolId, Endpoint)> {
    snapshot
        .live_symbols()
        .flat_map(|(sid, sv)| {
            provider_endpoints(sv)
                .into_iter()
                .map(move |e| (sid.clone(), e))
        })
        .collect()
}

fn edges_to(
    providers: &[(SymbolId, Endpoint)],
    consumer: &SymbolId,
    calls: &[Endpoint],
) -> BTreeSet<DependencyEdge> {
    calls
        .iter()
        .flat_map(|c| resolve(providers, c))
        .filter(|p| p != consumer)
        .map(|to| DependencyEdge {
            to,
            kind: EdgeKind::CrossLangContract,
        })
        .collect()
}

/// The `CrossLangContract` edges from `symbol` to every live route of `snapshot` one of its
/// HTTP calls reaches.
pub fn consumer_edges(snapshot: &Snapshot, symbol: &SymbolVersion) -> BTreeSet<DependencyEdge> {
    let calls = consumer_endpoints(symbol);
    if calls.is_empty() {
        return BTreeSet::new();
    }
    edges_to(&provider_index(snapshot), &symbol.symbol_id, &calls)
}

/// Add the HTTP edges of every live consumer of `snapshot` to `updates` (one provider index
/// for the whole snapshot).
pub fn link_all(snapshot: &Snapshot, updates: &mut BTreeMap<SymbolId, BTreeSet<DependencyEdge>>) {
    let providers = provider_index(snapshot);
    if providers.is_empty() {
        return;
    }
    for (sid, sv) in snapshot.live_symbols() {
        let calls = consumer_endpoints(sv);
        if calls.is_empty() {
            continue;
        }
        let edges = edges_to(&providers, sid, &calls);
        if !edges.is_empty() {
            updates.entry(sid.clone()).or_default().extend(edges);
        }
    }
}

/// Body substrings locating the routes `sv`'s calls may reach: the last literal segment of
/// each call path as a route definition quotes it (`/assets'`, `'projects.assets'`,
/// `'assets/{asset}'`, ...), so the store pulls a brand-new client's routes into its slice.
pub fn seed_patterns(sv: &SymbolVersion) -> Vec<String> {
    let mut out = BTreeSet::new();
    for ep in consumer_endpoints(sv) {
        out.extend(path_seeds(&ep.path));
    }
    out.into_iter().collect()
}

/// Body substrings a route definition serving canonical `path` quotes: its last literal
/// segment in every route-table spelling (`'/x'`, `"x/{id}"`, `/x/:id`, `/x/<id>`, ...).
pub fn path_seeds(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Some(last) = segments(path).into_iter().rev().find(|s| *s != "*") else {
        return out;
    };
    for q in ['\'', '"'] {
        out.push(format!("/{last}{q}"));
        out.push(format!(".{last}{q}"));
        out.push(format!("{q}{last}{q}"));
        out.push(format!("{q}{last}/"));
    }
    out.push(format!("/{last}/{{"));
    out.push(format!("/{last}/:"));
    out.push(format!("/{last}/<"));
    out
}

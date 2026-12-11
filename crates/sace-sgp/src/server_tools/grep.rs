//! Graph grep (`grep_graph`): literal substring + `|`/`(...)` alternation matching over
//! committed snapshots and open `tx_id` staged overlays (#321).

use super::grep_headers::header_hits;
use super::read_handlers::{HitLocation, MAX_COUNT_SCAN, MAX_RESULT_LIMIT, hit_locations_with_tx};
use super::tx_handlers::batch_strings;
use crate::{SgpServer, str_param, usize_param};
use sace_engine::{LanguageAdapter, ObjectStore, TxHandle};
use sace_model::{ContainerId, SymbolId, SymbolVersion};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Upper bound on expanded alternation branches to prevent combinatorial blowup.
const MAX_ALT_BRANCHES: usize = 64;

/// Compiled `grep_graph` pattern: either a single literal substring or a bounded set of literal
/// alternation branches expanded from top-level/grouped `|` syntax.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GrepMatcher {
    Literal(String),
    AnyOf(Vec<String>),
}

/// Where one `grep_graph` call reads: a committed snapshot, optionally overlaid with an open tx.
pub(super) struct GrepContext<'a> {
    pub(super) store: &'a dyn ObjectStore,
    pub(super) adapter: &'a dyn LanguageAdapter,
    pub(super) snap_id: &'a str,
    pub(super) tx: Option<&'a TxHandle>,
    pub(super) path_prefix: Option<&'a str>,
}

impl GrepMatcher {
    /// Parse `pattern` into a literal or alternation matcher, returning a loud error on
    /// unsupported regex metasyntax, excessive nesting/length, or empty alternation branches.
    pub(crate) fn parse(pattern: &str) -> Result<Self, String> {
        // @sace-calls check_unsupported_regex
        // @sace-calls has_single_unescaped_pipe
        // @sace-calls unescape_pipes
        // @sace-calls alternation_group_opens
        // @sace-calls parse_alt
        check_unsupported_regex(pattern)?;
        if !has_single_unescaped_pipe(pattern) {
            return Ok(Self::Literal(unescape_pipes(pattern)));
        }
        if pattern.len() > MAX_ALT_PATTERN_BYTES {
            return Err(format!(
                "grep_graph: alternation pattern exceeds maximum length of {MAX_ALT_PATTERN_BYTES} bytes"
            ));
        }
        let alt_groups = alternation_group_opens(pattern);
        let mut pos = 0;
        let branches = parse_alt(pattern, &mut pos, false, 0, &alt_groups)?;
        let mut unique = Vec::with_capacity(branches.len());
        let mut seen = BTreeSet::new();
        for branch in branches {
            if branch.is_empty() {
                return Err(format!(
                    "grep_graph: empty alternation branch in pattern `{pattern}`; escape literal `|` as `\\|`"
                ));
            }
            if seen.insert(branch.clone()) {
                unique.push(branch);
            }
        }
        if unique.len() == 1
            && let Some(only) = unique.pop()
        {
            return Ok(Self::Literal(only));
        }
        Ok(Self::AnyOf(unique))
    }

    #[must_use]
    pub(crate) fn matches_line(&self, line: &str) -> bool {
        match self {
            Self::Literal(needle) => line.contains(needle.as_str()),
            Self::AnyOf(branches) => branches.iter().any(|b| line.contains(b.as_str())),
        }
    }

    #[must_use]
    pub(crate) fn matches_body(&self, body: &str) -> bool {
        body.lines().any(|line| self.matches_line(line))
    }
}

fn unsupported_regex(pattern: &str, token: &str) -> String {
    format!(
        "grep_graph: unsupported regex syntax `{token}` in pattern `{pattern}`; \
         grep_graph supports literal substrings and `|` / `(...)` alternation \
         (or pass `patterns: [...]` for multiple queries)"
    )
}

/// Reject unambiguous unsupported regex operators loudly instead of silently returning no hits.
fn check_unsupported_regex(pattern: &str) -> Result<(), String> {
    // @sace-calls unsupported_regex
    // @sace-calls find_unescaped_byte
    // @sace-calls is_regex_quantifier
    let bytes = pattern.as_bytes();
    let mut no_more_rbracket = false;
    let mut no_more_rbrace = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            if let Some(&next) = bytes.get(i + 1) {
                if matches!(
                    next,
                    b'd' | b'D' | b'w' | b'W' | b's' | b'S' | b'b' | b'B' | b'A' | b'z' | b'Z'
                ) {
                    return Err(unsupported_regex(pattern, &pattern[i..i + 2]));
                }
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if i == 0 && b == b'^' && bytes.get(1).is_some_and(|n| !n.is_ascii_whitespace()) {
            return Err(unsupported_regex(pattern, "^"));
        }
        if i + 1 == bytes.len() && b == b'$' && i > 0 && bytes[i - 1] != b'$' {
            return Err(unsupported_regex(pattern, "$"));
        }
        if b == b'.' && matches!(bytes.get(i + 1), Some(b'*' | b'+' | b'?')) {
            return Err(unsupported_regex(pattern, &pattern[i..i + 2]));
        }
        if b == b'(' && bytes.get(i + 1) == Some(&b'?') && bytes.get(i + 2) != Some(&b':') {
            return Err(unsupported_regex(pattern, "(?..."));
        }
        if b == b'[' && !no_more_rbracket {
            if let Some(close) = find_unescaped_byte(bytes, i + 1, b']') {
                let inner = &bytes[i + 1..close];
                let has_range = inner.windows(3).any(|w| {
                    w[1] == b'-' && w[0].is_ascii_alphanumeric() && w[2].is_ascii_alphanumeric()
                });
                if inner.starts_with(b"^") || has_range {
                    return Err(unsupported_regex(pattern, &pattern[i..=close]));
                }
            } else {
                no_more_rbracket = true;
            }
        }
        if b == b'{' && !no_more_rbrace {
            if let Some(close) = find_unescaped_byte(bytes, i + 1, b'}') {
                if is_regex_quantifier(&bytes[i + 1..close]) {
                    return Err(unsupported_regex(pattern, &pattern[i..=close]));
                }
            } else {
                no_more_rbrace = true;
            }
        }
        i += 1;
    }
    Ok(())
}

fn find_unescaped_byte(bytes: &[u8], mut i: usize, target: u8) -> Option<usize> {
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == target {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn is_regex_quantifier(inner: &[u8]) -> bool {
    let Some(comma) = inner.iter().position(|&b| b == b',') else {
        return false;
    };
    let left = &inner[..comma];
    let right = &inner[comma + 1..];
    !left.is_empty() && left.iter().all(u8::is_ascii_digit) && right.iter().all(u8::is_ascii_digit)
}

fn has_single_unescaped_pipe(pattern: &str) -> bool {
    let bytes = pattern.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'|' {
            if bytes.get(i + 1) == Some(&b'|') {
                i += 2;
                continue;
            }
            return true;
        }
        i += 1;
    }
    false
}

fn unescape_pipes(pattern: &str) -> String {
    if !pattern.contains("\\|") {
        return pattern.to_owned();
    }
    let bytes = pattern.as_bytes();
    let mut out = String::with_capacity(pattern.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && bytes.get(i + 1) == Some(&b'|') {
            out.push('|');
            i += 2;
        } else if let Some(ch) = pattern[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Maximum nested alternation group depth allowed in a `grep_graph` pattern.
const MAX_ALT_DEPTH: usize = 32;

/// Maximum byte length of an alternation pattern accepted by `grep_graph`.
const MAX_ALT_PATTERN_BYTES: usize = 4096;

/// Single O(N) pass marking every `(` byte index that closes at a matching `)` and contains at
/// least one unescaped single `|`.
fn alternation_group_opens(pattern: &str) -> Vec<bool> {
    let bytes = pattern.as_bytes();
    let mut opens = vec![false; bytes.len()];
    let mut stack: Vec<(usize, bool)> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i += 2;
                continue;
            }
            b'(' => stack.push((i, false)),
            b')' => {
                if let Some((open_idx, saw_pipe)) = stack.pop()
                    && saw_pipe
                {
                    opens[open_idx] = true;
                    if let Some(parent) = stack.last_mut() {
                        parent.1 = true;
                    }
                }
            }
            b'|' => {
                if bytes.get(i + 1) == Some(&b'|') {
                    i += 2;
                    continue;
                }
                if let Some(top) = stack.last_mut() {
                    top.1 = true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    opens
}

fn parse_alt(
    pattern: &str,
    pos: &mut usize,
    in_group: bool,
    depth: usize,
    alt_groups: &[bool],
) -> Result<Vec<String>, String> {
    // @sace-calls parse_seq
    if depth > MAX_ALT_DEPTH {
        return Err(format!(
            "grep_graph: grep pattern nesting depth exceeds maximum of {MAX_ALT_DEPTH}"
        ));
    }
    let mut out = parse_seq(pattern, pos, in_group, depth, alt_groups)?;
    let bytes = pattern.as_bytes();
    while *pos < bytes.len() && bytes[*pos] == b'|' && bytes.get(*pos + 1) != Some(&b'|') {
        *pos += 1;
        let next = parse_seq(pattern, pos, in_group, depth, alt_groups)?;
        if out.len().saturating_add(next.len()) > MAX_ALT_BRANCHES {
            return Err(format!(
                "grep_graph: alternation in `{pattern}` exceeds the {MAX_ALT_BRANCHES}-branch limit"
            ));
        }
        out.extend(next);
    }
    Ok(out)
}

fn parse_seq(
    pattern: &str,
    pos: &mut usize,
    in_group: bool,
    depth: usize,
    alt_groups: &[bool],
) -> Result<Vec<String>, String> {
    // @sace-calls parse_alt
    // @sace-calls unsupported_regex
    let bytes = pattern.as_bytes();
    let mut acc = vec![String::new()];
    while *pos < bytes.len() {
        let b = bytes[*pos];
        if b == b'|' && bytes.get(*pos + 1) != Some(&b'|') {
            break;
        }
        if in_group && b == b')' {
            break;
        }
        if b == b'\\'
            && let Some(&next) = bytes.get(*pos + 1)
            && matches!(next, b'|' | b'(' | b')' | b'\\')
        {
            for item in &mut acc {
                item.push(char::from(next));
            }
            *pos += 2;
            continue;
        }
        if b == b'|' && bytes.get(*pos + 1) == Some(&b'|') {
            for item in &mut acc {
                item.push_str("||");
            }
            *pos += 2;
            continue;
        }
        if b == b'(' && alt_groups.get(*pos).copied().unwrap_or(false) {
            *pos += 1;
            if bytes.get(*pos) == Some(&b'?') && bytes.get(*pos + 1) == Some(&b':') {
                *pos += 2;
            }
            let group = parse_alt(pattern, pos, true, depth + 1, alt_groups)?;
            if bytes.get(*pos) == Some(&b')') {
                *pos += 1;
            }
            if let Some(&q @ (b'*' | b'+' | b'?')) = bytes.get(*pos) {
                return Err(unsupported_regex(pattern, &format!("){}", char::from(q))));
            }
            if acc.len().saturating_mul(group.len()) > MAX_ALT_BRANCHES {
                return Err(format!(
                    "grep_graph: alternation in `{pattern}` exceeds the {MAX_ALT_BRANCHES}-branch limit"
                ));
            }
            let mut combined = Vec::with_capacity(acc.len() * group.len());
            for prefix in &acc {
                for suffix in &group {
                    combined.push(format!("{prefix}{suffix}"));
                }
            }
            acc = combined;
            continue;
        }
        if let Some(ch) = pattern[*pos..].chars().next() {
            for item in &mut acc {
                item.push(ch);
            }
            *pos += ch.len_utf8();
        } else {
            break;
        }
    }
    Ok(acc)
}

fn grep_candidates_snapshot(
    store: &dyn ObjectStore,
    snap_id: &str,
    matcher: &GrepMatcher,
    path_prefix: Option<&str>,
    limit: usize,
) -> Result<Vec<SymbolVersion>, String> {
    let prefix = path_prefix.unwrap_or_default();
    match matcher {
        GrepMatcher::Literal(pattern) => store
            .grep_filtered_in_snapshot(snap_id, pattern, prefix, limit)
            .map_err(|e| e.to_string()),
        GrepMatcher::AnyOf(branches) => {
            let mut by_id: BTreeMap<SymbolId, SymbolVersion> = BTreeMap::new();
            for branch in branches {
                for sv in store
                    .grep_filtered_in_snapshot(snap_id, branch, prefix, limit)
                    .map_err(|e| e.to_string())?
                {
                    by_id.entry(sv.symbol_id.clone()).or_insert(sv);
                }
            }
            Ok(by_id.into_values().take(limit).collect())
        }
    }
}

fn grep_candidates_tx(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    matcher: &GrepMatcher,
    path_prefix: Option<&str>,
    limit: usize,
) -> Result<Vec<SymbolVersion>, String> {
    // @sace-calls grep_candidates_snapshot
    let container_paths_changed = !tx.deleted_containers.is_empty()
        || tx.container_writes.iter().any(|(cid, ctr)| {
            tx.container_bases
                .get(cid)
                .and_then(Option::as_ref)
                .is_some_and(|base| base.path_meta != ctr.path_meta)
        });
    let base_limit = if container_paths_changed {
        usize::MAX
    } else {
        limit.saturating_add(tx.writes.len())
    };
    let base_hits = grep_candidates_snapshot(
        store,
        &tx.base_snapshot_id,
        matcher,
        path_prefix,
        base_limit,
    )?;

    let mut by_id: BTreeMap<SymbolId, SymbolVersion> = BTreeMap::new();
    for sv in base_hits {
        if tx.writes.contains_key(&sv.symbol_id) || tx.deleted_containers.contains(&sv.container_id)
        {
            continue;
        }
        if let Some(staged_ctr) = tx.container_writes.get(&sv.container_id)
            && let Some(prefix) = path_prefix
            && !staged_ctr.path_meta.starts_with(prefix)
        {
            continue;
        }
        by_id.insert(sv.symbol_id.clone(), sv);
    }

    if let Some(prefix) = path_prefix {
        for (cid, staged_ctr) in &tx.container_writes {
            if tx.deleted_containers.contains(cid) || !staged_ctr.path_meta.starts_with(prefix) {
                continue;
            }
            let moved_in = tx
                .container_bases
                .get(cid)
                .and_then(Option::as_ref)
                .is_some_and(|base| !base.path_meta.starts_with(prefix));
            if moved_in {
                for sv in store
                    .container_members_in_snapshot(&tx.base_snapshot_id, cid)
                    .map_err(|e| e.to_string())?
                {
                    if sv.alive
                        && !tx.writes.contains_key(&sv.symbol_id)
                        && matcher.matches_body(&sv.body)
                    {
                        by_id.insert(sv.symbol_id.clone(), sv);
                    }
                }
            }
        }
    }

    let mut needed_cids: BTreeSet<ContainerId> = BTreeSet::new();
    let mut staged_matches: Vec<&SymbolVersion> = Vec::new();
    for sv in tx.writes.values() {
        if !sv.alive
            || tx.deleted_containers.contains(&sv.container_id)
            || !matcher.matches_body(&sv.body)
        {
            continue;
        }
        if !tx.container_writes.contains_key(&sv.container_id) {
            needed_cids.insert(sv.container_id.clone());
        }
        staged_matches.push(sv);
    }
    let base_ctrs = if needed_cids.is_empty() {
        BTreeMap::new()
    } else {
        store
            .get_containers_in_snapshot(&tx.base_snapshot_id, &needed_cids)
            .map_err(|e| e.to_string())?
    };
    for sv in staged_matches {
        let path_ok = match path_prefix {
            None => true,
            Some(prefix) => tx
                .container_writes
                .get(&sv.container_id)
                .or_else(|| base_ctrs.get(&sv.container_id))
                .is_some_and(|ctr| ctr.path_meta.starts_with(prefix)),
        };
        if path_ok {
            by_id.insert(sv.symbol_id.clone(), sv.clone());
        }
    }
    Ok(by_id.into_values().take(limit).collect())
}

fn grep_hits(
    candidates: &[SymbolVersion],
    locs: &BTreeMap<SymbolId, HitLocation>,
    matcher: &GrepMatcher,
    path_prefix: Option<&str>,
    limit: usize,
) -> Vec<Value> {
    candidates
        .iter()
        .filter_map(|sv| {
            let loc = locs.get(&sv.symbol_id);
            if let Some(prefix) = path_prefix
                && !loc.is_some_and(|l| l.0.starts_with(prefix))
            {
                return None;
            }
            let start = loc.and_then(|l| l.1).map(|p| p.1);
            let lines: Vec<Value> = sv
                .body
                .lines()
                .enumerate()
                .filter(|(_, line)| matcher.matches_line(line))
                .map(|(i, line)| {
                    json!({
                        "line": i + 1,
                        "file_line": start.map(|s| s + i),
                        "text": line,
                    })
                })
                .collect();
            (!lines.is_empty()).then(|| {
                json!({
                    "symbol_id": sv.symbol_id,
                    "name": sv.display_name,
                    "container_id": sv.container_id,
                    "path": loc.map(|l| &l.0),
                    "source_line": start,
                    "lines": lines,
                })
            })
        })
        .take(limit)
        .collect()
}

/// Run `grep_graph` against a committed ref or commit id.
pub(crate) fn grep_graph_at(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    ref_name: &str,
    params: &Value,
) -> Result<Value, String> {
    // @sace-calls grep_graph_inner
    let snap_id = SgpServer::head_snapshot_id(store, ref_name)?;
    grep_graph_inner(store, adapter, &snap_id, None, params)
}

/// Run `grep_graph` against an open transaction's `tx.base + staged` overlay.
pub(crate) fn grep_graph_in_tx(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx: &TxHandle,
    params: &Value,
) -> Result<Value, String> {
    // @sace-calls grep_graph_inner
    grep_graph_inner(store, adapter, &tx.base_snapshot_id, Some(tx), params)
}

fn grep_graph_inner(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    snap_id: &str,
    tx: Option<&TxHandle>,
    params: &Value,
) -> Result<Value, String> {
    // @sace-calls grep_candidates_snapshot
    // @sace-calls grep_candidates_tx
    // @sace-calls grep_hits
    // @sace-calls grep_batch
    // @sace-calls header_hits
    let batch = batch_strings(params, "patterns")?;
    if batch.is_some() && params.get("pattern").is_some() {
        return Err("`pattern` and `patterns` are mutually exclusive".into());
    }
    let path_prefix = str_param(params, "path_prefix").map(|p| p.trim_start_matches("./"));
    let limit = params.get("limit").and_then(Value::as_u64).map(usize_param);
    let ctx = GrepContext {
        store,
        adapter,
        snap_id,
        tx,
        path_prefix,
    };
    let Some(patterns) = batch else {
        let pattern = str_param(params, "pattern").unwrap_or_default();
        let matcher = GrepMatcher::parse(pattern)?;
        let limit = limit.unwrap_or(100).min(MAX_RESULT_LIMIT);
        let count_results = params["count_results"] == true;
        let count_cap = limit.max(MAX_COUNT_SCAN);
        let fetch_limit = if count_results {
            count_cap.saturating_add(1)
        } else {
            limit
        };
        let mut candidates = match ctx.tx {
            Some(tx) => grep_candidates_tx(ctx.store, tx, &matcher, ctx.path_prefix, fetch_limit)?,
            None => grep_candidates_snapshot(
                ctx.store,
                ctx.snap_id,
                &matcher,
                ctx.path_prefix,
                fetch_limit,
            )?,
        };
        if count_results {
            candidates.retain(|symbol| matcher.matches_body(&symbol.body));
        }
        let mut headers = header_hits(&ctx, &matcher, fetch_limit)?;
        let found = candidates.len().saturating_add(headers.len());
        let total_capped = count_results && found > count_cap;
        let total = found.min(count_cap);
        candidates.truncate(limit);
        let refs: Vec<&SymbolVersion> = candidates.iter().collect();
        let locs = hit_locations_with_tx(ctx.store, ctx.adapter, ctx.snap_id, ctx.tx, &refs)?;
        let mut hits = grep_hits(&candidates, &locs, &matcher, ctx.path_prefix, limit);
        headers.truncate(limit.saturating_sub(hits.len()));
        hits.extend(headers);
        let mut result = json!({ "hits": hits });
        if count_results {
            result["returned"] = json!(hits.len());
            result["total"] = json!(total);
            result["truncated"] = json!(total_capped || hits.len() < total);
            if total_capped {
                result["total_capped"] = json!(true);
            }
        }
        return Ok(result);
    };
    grep_batch(&ctx, &patterns, limit, params)
}

fn grep_batch(
    ctx: &GrepContext<'_>,
    patterns: &[&str],
    limit: Option<usize>,
    params: &Value,
) -> Result<Value, String> {
    // @sace-calls grep_candidates_snapshot
    // @sace-calls grep_candidates_tx
    // @sace-calls grep_hits
    let mut remaining = limit.unwrap_or(usize::MAX);
    let per_pattern = params
        .get("max_matches_per_pattern")
        .and_then(Value::as_u64)
        .map_or(100, usize_param);
    let mut groups = Vec::with_capacity(patterns.len());
    let mut symbols = serde_json::Map::new();
    for &pattern in patterns {
        let matcher = GrepMatcher::parse(pattern)?;
        let count = remaining.min(per_pattern);
        let mut hits = Vec::new();
        if count > 0 {
            let candidates = match ctx.tx {
                Some(tx) => grep_candidates_tx(ctx.store, tx, &matcher, ctx.path_prefix, count)?,
                None => grep_candidates_snapshot(
                    ctx.store,
                    ctx.snap_id,
                    &matcher,
                    ctx.path_prefix,
                    count,
                )?,
            };
            let refs: Vec<&SymbolVersion> = candidates.iter().collect();
            let locs = hit_locations_with_tx(ctx.store, ctx.adapter, ctx.snap_id, ctx.tx, &refs)?;
            for mut hit in grep_hits(&candidates, &locs, &matcher, ctx.path_prefix, count) {
                let Some(obj) = hit.as_object_mut() else {
                    continue;
                };
                let Some(id) = obj
                    .get("symbol_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                else {
                    continue;
                };
                let mut meta = serde_json::Map::new();
                for key in ["name", "path", "source_line"] {
                    if let Some(value) = obj.remove(key).filter(|value| !value.is_null()) {
                        meta.insert(key.into(), value);
                    }
                }
                symbols.entry(id).or_insert(Value::Object(meta));
                obj.remove("container_id");
                if let Some(Value::Array(lines)) = obj.get_mut("lines") {
                    for line in lines {
                        if let Some(line) = line.as_object_mut() {
                            line.retain(|_, value| !value.is_null());
                        }
                    }
                }
                hits.push(hit);
            }
            hits.extend(header_hits(
                ctx,
                &matcher,
                count.saturating_sub(hits.len()),
            )?);
        }
        remaining -= hits.len();
        groups.push(json!({ "pattern": pattern, "hits": hits }));
    }
    Ok(json!({ "groups": groups, "symbols": symbols }))
}

#[cfg(test)]
mod tests {
    use super::GrepMatcher;
    use std::time::{Duration, Instant};

    #[test]
    fn parses_literals_and_alternation_patterns() {
        assert_eq!(
            GrepMatcher::parse("return loadConfig()").expect("literal"),
            GrepMatcher::Literal("return loadConfig()".to_owned())
        );
        assert_eq!(
            GrepMatcher::parse("a || b").expect("logical or"),
            GrepMatcher::Literal("a || b".to_owned())
        );
        assert_eq!(
            GrepMatcher::parse("foo\\|bar").expect("escaped pipe"),
            GrepMatcher::Literal("foo|bar".to_owned())
        );
        let alt = GrepMatcher::parse("foo|bar").expect("alt");
        assert_eq!(
            alt,
            GrepMatcher::AnyOf(vec!["foo".to_owned(), "bar".to_owned()])
        );
        assert!(alt.matches_body("let x = bar();"));
        assert!(!alt.matches_body("let x = baz();"));
        assert_eq!(
            GrepMatcher::parse("get_(foo|bar)_id()").expect("grouped alt"),
            GrepMatcher::AnyOf(vec!["get_foo_id()".to_owned(), "get_bar_id()".to_owned()])
        );
        assert_eq!(
            GrepMatcher::parse("(?:alpha|beta)_(x|y)").expect("cartesian"),
            GrepMatcher::AnyOf(vec![
                "alpha_x".to_owned(),
                "alpha_y".to_owned(),
                "beta_x".to_owned(),
                "beta_y".to_owned(),
            ])
        );
        assert_eq!(
            GrepMatcher::parse("foo()|bar()").expect("calls alt"),
            GrepMatcher::AnyOf(vec!["foo()".to_owned(), "bar()".to_owned()])
        );
    }

    #[test]
    fn rejects_unsupported_regex_metasyntax_loudly() {
        for bad in [
            "foo.*bar",
            "foo.+bar",
            "foo.?bar",
            "^pub fn ",
            "return$",
            "\\d+",
            "\\w+",
            "[a-z]",
            "[^0-9]",
            "(?i)foo",
            "a{2,5}",
            "(foo|bar)+",
            "foo|",
            "|bar",
        ] {
            let err = GrepMatcher::parse(bad).expect_err(bad);
            assert!(err.contains("grep_graph:"), "{bad}: {err}");
        }
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "hostile-input DoS regression test bounds wall-clock parse time"
    )]
    fn rejects_deeply_nested_and_hostile_alternation_patterns_without_overflow() {
        let at_limit = format!("{}a|b{}", "(".repeat(32), ")".repeat(32));
        assert_eq!(
            GrepMatcher::parse(&at_limit).expect("depth 32 allowed"),
            GrepMatcher::AnyOf(vec!["a".to_owned(), "b".to_owned()])
        );

        let over_limit = format!("{}a|b{}", "(".repeat(33), ")".repeat(33));
        let err = GrepMatcher::parse(&over_limit).expect_err("depth 33 must fail");
        assert!(
            err.contains("grep pattern nesting depth exceeds maximum of 32"),
            "{err}"
        );

        let hostile = format!("{}a|b{}", "(".repeat(10_000), ")".repeat(10_000));
        let start = Instant::now();
        let err = GrepMatcher::parse(&hostile).expect_err("10k nested parens must fail cleanly");
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "hostile pattern took {:?}",
            start.elapsed()
        );
        assert!(err.contains("grep_graph:"), "{err}");

        let unmatched = format!("{}a|b", "(".repeat(2_000));
        let start = Instant::now();
        let parsed = GrepMatcher::parse(&unmatched).expect("unmatched parens stay literal");
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "unmatched parens took {:?}",
            start.elapsed()
        );
        assert!(matches!(parsed, GrepMatcher::AnyOf(_)));
    }
}

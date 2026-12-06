//! Graph-wide exact and case-preserving text replacement (`replace_in_graph` / `op: "replace"`).
//!
//! Language-agnostic: scans live symbols across matching containers in the active transaction
//! overlay (or target ref on dry runs) and stages symbol body updates atomically through
//! [`sace_engine::CommitEngine`] in one deferred staging unit.

use crate::{SgpServer, str_param};
use sace_engine::policy::policy_glob_matches;
use sace_engine::{LanguageAdapter, ObjectStore, TxHandle};
use sace_model::{Container, ContainerId, SymbolId, SymbolVersion};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Detected casing style of one matched slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CasePattern {
    AllUpper,
    AllLower,
    TitleOrPascal,
    Camel,
    Mixed,
}

/// Validated `replace_in_graph` arguments.
struct ReplaceRequest {
    from: String,
    to: String,
    preserve_case: bool,
    prefix: Option<String>,
    exclude: Vec<String>,
    dry_run: bool,
    limit: Option<usize>,
    validate: bool,
    tx_id: Option<u64>,
}

/// One planned symbol body replacement before staging.
struct PlannedEdit {
    symbol: SymbolVersion,
    new_body: String,
    path: String,
    replacements: usize,
}

/// Exact non-overlapping substring replacement returning `(updated_text, replacement_count)`.
#[must_use]
pub fn replace_exact(text: &str, from: &str, to: &str) -> (String, usize) {
    if from.is_empty() {
        return (text.to_owned(), 0);
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    let mut count = 0;
    for (start, _) in text.match_indices(from) {
        out.push_str(&text[last..start]);
        out.push_str(to);
        last = start + from.len();
        count += 1;
    }
    if count == 0 {
        return (text.to_owned(), 0);
    }
    out.push_str(&text[last..]);
    (out, count)
}

/// Case-insensitive non-overlapping replacement preserving the casing pattern of each match:
/// `ALL_UPPER`, `all_lower`, `TitleCase` / `PascalCase`, `camelCase`, or exact `to` fallback.
#[must_use]
pub fn replace_preserving_case(text: &str, from: &str, to: &str) -> (String, usize) {
    // @sace-calls split_words
    // @sace-calls classify_case
    // @sace-calls find_case_insensitive_ranges
    // @sace-calls apply_case_pattern
    if from.is_empty() {
        return (text.to_owned(), 0);
    }
    let is_compound = |s: &str| {
        split_words(s).len() > 1
            && (s.contains('_')
                || s.contains('-')
                || matches!(
                    classify_case(s),
                    CasePattern::TitleOrPascal | CasePattern::Camel
                ))
    };
    let multi_word = is_compound(from) || is_compound(to);
    let ranges = find_case_insensitive_ranges(text, from);
    if ranges.is_empty() {
        return (text.to_owned(), 0);
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (start, end) in &ranges {
        out.push_str(&text[last..*start]);
        let replacement = apply_case_pattern(&text[*start..*end], to, multi_word);
        out.push_str(&replacement);
        last = *end;
    }
    out.push_str(&text[last..]);
    (out, ranges.len())
}

/// Non-overlapping `(start_byte, end_byte)` ranges matching `from` case-insensitively on valid
/// UTF-8 char boundaries.
fn find_case_insensitive_ranges(text: &str, from: &str) -> Vec<(usize, usize)> {
    // @sace-calls find_ascii_ci_ranges
    // @sace-calls match_unicode_ci
    if from.is_ascii() {
        return find_ascii_ci_ranges(text, from);
    }
    let needle: Vec<char> = from.chars().flat_map(char::to_lowercase).collect();
    if needle.is_empty() {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    let mut cursor = 0;
    while cursor < text.len() {
        if let Some(end) = match_unicode_ci(&text[cursor..], &needle) {
            ranges.push((cursor, cursor + end));
            cursor += end;
        } else {
            let step = text[cursor..].chars().next().map_or(1, char::len_utf8);
            cursor += step;
        }
    }
    ranges
}

/// Fast ASCII case-insensitive scan. Any slice equal ignoring ASCII case to an ASCII needle
/// contains only bytes `<= 0x7F`, so both endpoints are guaranteed UTF-8 char boundaries.
fn find_ascii_ci_ranges(text: &str, from: &str) -> Vec<(usize, usize)> {
    let hay = text.as_bytes();
    let needle = from.as_bytes();
    let nlen = needle.len();
    if nlen == 0 || hay.len() < nlen {
        return Vec::new();
    }
    let mut ranges = Vec::new();
    let mut i = 0;
    while i + nlen <= hay.len() {
        if hay[i..i + nlen].eq_ignore_ascii_case(needle) {
            ranges.push((i, i + nlen));
            i += nlen;
        } else {
            i += 1;
        }
    }
    ranges
}

/// Returns the matched byte length at the start of `slice` if its lowercased chars match `needle`.
fn match_unicode_ci(slice: &str, needle: &[char]) -> Option<usize> {
    let mut matched = 0;
    for (byte_idx, ch) in slice.char_indices() {
        for lower in ch.to_lowercase() {
            if needle.get(matched) != Some(&lower) {
                return None;
            }
            matched += 1;
        }
        if matched == needle.len() {
            return Some(byte_idx + ch.len_utf8());
        }
    }
    None
}

/// Classify the casing style of a matched substring.
fn classify_case(matched: &str) -> CasePattern {
    // @sace-calls is_title_word
    // @sace-calls every_upper_followed_by_lower
    let mut has_upper = false;
    let mut has_lower = false;
    for ch in matched.chars() {
        if ch.is_uppercase() {
            has_upper = true;
        } else if ch.is_lowercase() {
            has_lower = true;
        }
    }
    match (has_upper, has_lower) {
        (false, false) => return CasePattern::Mixed,
        (true, false) => return CasePattern::AllUpper,
        (false, true) => return CasePattern::AllLower,
        (true, true) => {}
    }
    if matched.contains('_') || matched.contains('-') {
        let all_title = matched
            .split(['_', '-'])
            .filter(|seg| seg.chars().any(|c| c.is_uppercase() || c.is_lowercase()))
            .all(is_title_word);
        return if all_title {
            CasePattern::TitleOrPascal
        } else {
            CasePattern::Mixed
        };
    }
    let first_cased = matched
        .chars()
        .find(|c| c.is_uppercase() || c.is_lowercase());
    if !every_upper_followed_by_lower(matched) {
        return CasePattern::Mixed;
    }
    match first_cased {
        Some(ch) if ch.is_uppercase() => CasePattern::TitleOrPascal,
        Some(_) => CasePattern::Camel,
        None => CasePattern::Mixed,
    }
}

/// True when the first cased char is uppercase and all subsequent cased chars are lowercase.
fn is_title_word(word: &str) -> bool {
    let mut cased = word
        .chars()
        .filter(|c| c.is_uppercase() || c.is_lowercase());
    let Some(first) = cased.next() else {
        return false;
    };
    first.is_uppercase() && cased.all(char::is_lowercase)
}

/// True when every uppercase char in `s` is immediately followed by a lowercase char.
fn every_upper_followed_by_lower(s: &str) -> bool {
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch.is_uppercase() && !chars.peek().is_some_and(|next| next.is_lowercase()) {
            return false;
        }
    }
    true
}

/// Apply `matched`'s detected casing pattern to `to`.
fn apply_case_pattern(matched: &str, to: &str, multi_word: bool) -> String {
    // @sace-calls classify_case
    // @sace-calls format_title_or_pascal
    // @sace-calls format_camel
    match classify_case(matched) {
        CasePattern::AllUpper => to.to_uppercase(),
        CasePattern::AllLower => to.to_lowercase(),
        CasePattern::TitleOrPascal => format_title_or_pascal(to),
        CasePattern::Camel if multi_word => format_camel(to),
        CasePattern::Camel | CasePattern::Mixed => to.to_owned(),
    }
}

fn format_title_or_pascal(to: &str) -> String {
    // @sace-calls title_preserving_separators
    // @sace-calls split_words
    // @sace-calls push_capitalized
    if to.contains('_') || to.contains('-') {
        return title_preserving_separators(to);
    }
    let words = split_words(to);
    if words.is_empty() {
        return to.to_owned();
    }
    let mut out = String::with_capacity(to.len());
    for word in words {
        push_capitalized(&mut out, word);
    }
    out
}

fn format_camel(to: &str) -> String {
    // @sace-calls split_words
    // @sace-calls push_capitalized
    let words = split_words(to);
    let Some((first, rest)) = words.split_first() else {
        return to.to_owned();
    };
    let mut out = String::with_capacity(to.len());
    out.push_str(&first.to_lowercase());
    for word in rest {
        push_capitalized(&mut out, word);
    }
    out
}

fn title_preserving_separators(text: &str) -> String {
    // @sace-calls push_capitalized
    let mut out = String::with_capacity(text.len());
    let mut seg_start = 0;
    for (idx, ch) in text.char_indices() {
        if matches!(ch, '_' | '-') {
            push_capitalized(&mut out, &text[seg_start..idx]);
            out.push(ch);
            seg_start = idx + ch.len_utf8();
        }
    }
    push_capitalized(&mut out, &text[seg_start..]);
    out
}

fn push_capitalized(out: &mut String, word: &str) {
    let mut chars = word.chars();
    if let Some(first) = chars.next() {
        for upper in first.to_uppercase() {
            out.push(upper);
        }
        for rest in chars {
            for lower in rest.to_lowercase() {
                out.push(lower);
            }
        }
    }
}

/// Split an identifier into word tokens across `_`, `-`, and camel/Pascal boundaries.
fn split_words(input: &str) -> Vec<&str> {
    let mut words = Vec::new();
    for part in input.split(['_', '-']).filter(|part| !part.is_empty()) {
        let chars: Vec<(usize, char)> = part.char_indices().collect();
        let mut start = 0;
        for i in 1..chars.len() {
            let prev = chars[i - 1].1;
            let curr = chars[i].1;
            let next = chars.get(i + 1).map(|(_, c)| *c);
            let lower_to_upper = (prev.is_lowercase() || prev.is_numeric()) && curr.is_uppercase();
            let acronym_end =
                prev.is_uppercase() && curr.is_uppercase() && next.is_some_and(char::is_lowercase);
            if lower_to_upper || acronym_end {
                words.push(&part[start..chars[i].0]);
                start = chars[i].0;
            }
        }
        words.push(&part[start..]);
    }
    words
}

impl ReplaceRequest {
    fn parse(params: &Value) -> Result<Self, String> {
        // @sace-calls bool_param
        // @sace-calls parse_exclude
        // @sace-calls parse_limit
        let from = str_param(params, "from")
            .ok_or("replace_in_graph: `from` is required")?
            .to_owned();
        if from.is_empty() {
            return Err("replace_in_graph: `from` must not be empty".into());
        }
        let to = str_param(params, "to")
            .ok_or("replace_in_graph: `to` is required")?
            .to_owned();
        let preserve_case = bool_param(params, "preserve_case")?;
        let dry_run = bool_param(params, "dry_run")?;
        let validate = bool_param(params, "validate")?;
        let prefix = str_param(params, "prefix")
            .map(|p| p.trim_start_matches("./"))
            .filter(|p| !p.is_empty())
            .map(str::to_owned);
        let exclude = parse_exclude(params)?;
        let limit = parse_limit(params)?;
        let tx_id = match params.get("tx_id") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                v.as_u64()
                    .ok_or("replace_in_graph: `tx_id` must be an integer")?,
            ),
        };
        if !dry_run && tx_id.is_none() {
            return Err("replace_in_graph: `tx_id` is required unless `dry_run` is true".into());
        }
        Ok(Self {
            from,
            to,
            preserve_case,
            prefix,
            exclude,
            dry_run,
            limit,
            validate,
            tx_id,
        })
    }
}

fn bool_param(params: &Value, key: &str) -> Result<bool, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(v) => v
            .as_bool()
            .ok_or_else(|| format!("replace_in_graph: `{key}` must be a boolean")),
    }
}

fn parse_exclude(params: &Value) -> Result<Vec<String>, String> {
    match params.get("exclude") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::String(glob)) => Ok(vec![glob.clone()]),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "replace_in_graph: `exclude` entries must be strings".into())
            })
            .collect(),
        Some(_) => Err("replace_in_graph: `exclude` must be a glob string or array".into()),
    }
}

fn parse_limit(params: &Value) -> Result<Option<usize>, String> {
    match params.get("limit") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| *n > 0)
                .ok_or("replace_in_graph: `limit` must be a positive integer")?;
            Ok(Some(n))
        }
    }
}

/// Collect matching containers in deterministic `(path, container_id)` order.
fn matching_containers(
    store: &dyn ObjectStore,
    snap_id: &str,
    tx: Option<&TxHandle>,
    prefix: Option<&str>,
    exclude: &[String],
) -> Result<Vec<Container>, String> {
    let mut containers: BTreeMap<ContainerId, Container> = store
        .list_containers_in_snapshot(snap_id, "")
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|c| (c.container_id.clone(), c))
        .collect();
    if let Some(tx) = tx {
        containers.extend(tx.container_writes.clone());
        containers.retain(|cid, _| !tx.deleted_containers.contains(cid));
    }
    let mut matched: Vec<Container> = containers
        .into_values()
        .filter(|ctr| {
            prefix.is_none_or(|p| ctr.path_meta.starts_with(p))
                && !exclude
                    .iter()
                    .any(|glob| policy_glob_matches(glob, &ctr.path_meta))
        })
        .collect();
    matched.sort_by(|a, b| (&a.path_meta, &a.container_id).cmp(&(&b.path_meta, &b.container_id)));
    Ok(matched)
}

/// Live members of `ctr` at `snap_id` overlaid with any staged writes in `tx`.
pub(crate) fn live_members(
    store: &dyn ObjectStore,
    snap_id: &str,
    tx: Option<&TxHandle>,
    ctr: &Container,
) -> Result<Vec<SymbolVersion>, String> {
    let base = store
        .container_members_in_snapshot(snap_id, &ctr.container_id)
        .map_err(|e| e.to_string())?;
    let mut by_id: BTreeMap<SymbolId, SymbolVersion> = base
        .into_iter()
        .map(|sv| (sv.symbol_id.clone(), sv))
        .collect();
    if let Some(tx) = tx {
        for (sid, sv) in &tx.writes {
            if sv.container_id == ctr.container_id {
                by_id.insert(sid.clone(), sv.clone());
            } else {
                by_id.remove(sid);
            }
        }
    }
    let mut members: Vec<SymbolVersion> = by_id.into_values().filter(|sv| sv.alive).collect();
    members.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
    Ok(members)
}

/// Scan containers and compute all planned symbol body updates.
fn plan_edits(
    store: &dyn ObjectStore,
    snap_id: &str,
    tx: Option<&TxHandle>,
    req: &ReplaceRequest,
) -> Result<Vec<PlannedEdit>, String> {
    // @sace-calls matching_containers
    // @sace-calls live_members
    let containers = matching_containers(store, snap_id, tx, req.prefix.as_deref(), &req.exclude)?;
    let mut edits = Vec::new();
    for ctr in &containers {
        for sv in live_members(store, snap_id, tx, ctr)? {
            let (new_body, replacements) = if req.preserve_case {
                replace_preserving_case(&sv.body, &req.from, &req.to)
            } else {
                replace_exact(&sv.body, &req.from, &req.to)
            };
            if replacements == 0 || new_body == sv.body {
                continue;
            }
            edits.push(PlannedEdit {
                symbol: sv,
                new_body,
                path: ctr.path_meta.clone(),
                replacements,
            });
        }
    }
    Ok(edits)
}

fn summarize_edits(edits: &[PlannedEdit]) -> (usize, usize, Vec<Value>, Vec<Value>) {
    let mut by_file: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    let mut total_replacements = 0usize;
    let mut matches = Vec::with_capacity(edits.len());
    for edit in edits {
        total_replacements += edit.replacements;
        let entry = by_file.entry(edit.path.as_str()).or_insert((0, 0));
        entry.0 += 1;
        entry.1 += edit.replacements;
        matches.push(json!({
            "symbol_id": edit.symbol.symbol_id,
            "name": edit.symbol.display_name,
            "path": edit.path,
            "container_id": edit.symbol.container_id,
            "replacements": edit.replacements,
        }));
    }
    let files = by_file
        .into_iter()
        .map(|(path, (symbols, replacements))| {
            json!({
                "path": path,
                "symbols": symbols,
                "replacements": replacements,
            })
        })
        .collect();
    (edits.len(), total_replacements, files, matches)
}

/// `replace_in_graph` schema for `tools/list`.
pub(crate) fn replace_in_graph_tool_schema() -> Value {
    // @sace-calls replace_in_graph_tool_schema
    json!({
        "name": "replace_in_graph",
        "description": "Graph-wide exact or case-preserving replacement across live symbol bodies. Stages updates atomically in tx_id unless dry_run=true; checked at commit / preview_tx (validate: true also checks now)",
        "inputSchema": {
            "type": "object",
            "required": ["from", "to"],
            "properties": {
                "tx_id": { "type": "integer", "description": "Active transaction id (required unless dry_run=true)" },
                "ref": { "type": "string", "description": crate::REF_PARAM_DESC },
                "from": { "type": "string", "minLength": 1 },
                "to": { "type": "string" },
                "preserve_case": { "type": "boolean", "default": false },
                "prefix": { "type": "string", "description": "Only scan containers whose path starts with prefix" },
                "exclude": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Glob patterns of container paths to skip"
                },
                "dry_run": { "type": "boolean", "default": false, "description": "Preview matches without staging any edits" },
                "limit": { "type": "integer", "minimum": 1, "description": "Maximum matching symbols to preview or stage" },
                "validate": { "type": "boolean", "default": false }
            }
        }
    })
}

impl SgpServer {
    /// `replace_in_graph`: scan matching containers and stage symbol body updates atomically.
    pub(crate) fn replace_in_graph(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        params: &Value,
        ref_name: &str,
        failure_detail: &mut Option<Value>,
    ) -> Result<Value, String> {
        // @sace-calls replace_in_graph
        // @sace-calls parse
        // @sace-calls plan_edits
        // @sace-calls summarize_edits
        // @sace-calls apply_replace_edits
        let req = ReplaceRequest::parse(params)?;
        let (snap_id, tx_opt) = match req.tx_id {
            Some(tx_id) => {
                let tx = self
                    .commit_engine
                    .active_tx(tx_id)
                    .ok_or_else(|| format!("tx not found: {tx_id}"))?;
                (tx.base_snapshot_id.clone(), Some(tx))
            }
            None => (Self::head_snapshot_id(store, ref_name)?, None),
        };
        let mut edits = plan_edits(store, &snap_id, tx_opt, &req)?;
        let total_matched_symbols = edits.len();
        let total_matched_files = edits
            .iter()
            .map(|e| e.path.as_str())
            .collect::<BTreeSet<_>>()
            .len();
        let total_replacements: usize = edits.iter().map(|e| e.replacements).sum();
        let truncated = req.limit.is_some_and(|lim| edits.len() > lim);
        if let Some(lim) = req.limit {
            edits.truncate(lim);
        }
        let (matched_symbols, replacements, files, matches) = summarize_edits(&edits);
        let matched_files = files.len();

        if req.dry_run || edits.is_empty() {
            return Ok(json!({
                "dry_run": req.dry_run,
                "staged": false,
                "from": req.from,
                "to": req.to,
                "preserve_case": req.preserve_case,
                "matched_files": matched_files,
                "matched_symbols": matched_symbols,
                "staged_symbols": 0,
                "replacements": replacements,
                "total_matched_files": total_matched_files,
                "total_matched_symbols": total_matched_symbols,
                "total_replacements": total_replacements,
                "truncated": truncated,
                "validated": false,
                "advisory_diagnostics": [],
                "files": files,
                "matches": matches,
            }));
        }

        let tx_id = req
            .tx_id
            .ok_or("replace_in_graph: `tx_id` is required unless `dry_run` is true")?;
        let stage = self
            .commit_engine
            .begin_deferred(tx_id)
            .map_err(|e| e.to_string())?;
        if let Err(err) = self.apply_replace_edits(store, adapter, tx_id, &edits, failure_detail) {
            return Err(match self.commit_engine.abandon_deferred(stage) {
                Ok(()) => format!("replace_in_graph rolled back: {err}"),
                Err(restore) => format!(
                    "replace_in_graph failed: {err} (the tx could not be restored: {restore})"
                ),
            });
        }
        let diags = self
            .commit_engine
            .finish_deferred(store, adapter, stage, req.validate)
            .map_err(|e| {
                format!(
                    "replace_in_graph rolled back: {}",
                    Self::policy_tool_error(failure_detail, &e)
                )
            })?;
        Ok(json!({
            "dry_run": false,
            "staged": true,
            "from": req.from,
            "to": req.to,
            "preserve_case": req.preserve_case,
            "matched_files": matched_files,
            "matched_symbols": matched_symbols,
            "staged_symbols": edits.len(),
            "replacements": replacements,
            "total_matched_files": total_matched_files,
            "total_matched_symbols": total_matched_symbols,
            "total_replacements": total_replacements,
            "truncated": truncated,
            "validated": diags.is_some(),
            "advisory_diagnostics": diags.unwrap_or_default(),
            "files": files,
            "matches": matches,
        }))
    }

    fn apply_replace_edits(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
        edits: &[PlannedEdit],
        failure_detail: &mut Option<Value>,
    ) -> Result<(), String> {
        for edit in edits {
            let mut next = edit.symbol.clone();
            next.body.clone_from(&edit.new_body);
            next.rehash();
            self.commit_engine
                .stage_write(store, adapter, tx_id, next, BTreeSet::new())
                .map_err(|e| {
                    format!(
                        "replace `{}`: {}",
                        edit.symbol.symbol_id,
                        Self::policy_tool_error(failure_detail, &e)
                    )
                })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{replace_exact, replace_preserving_case};

    #[test]
    fn exact_replace_is_case_sensitive() {
        let (out, count) = replace_exact("foo FOO Foo foo_bar", "foo", "bar");
        assert_eq!(out, "bar FOO Foo bar_bar");
        assert_eq!(count, 2);
    }

    #[test]
    fn preserve_case_handles_lower_upper_title_pascal_camel_snake_and_kebab() {
        let (out, count) = replace_preserving_case(
            "foo FOO Foo foo_bar FOO_BAR foo-bar FooBar myFoo",
            "foo",
            "bar",
        );
        assert_eq!(out, "bar BAR Bar bar_bar BAR_BAR bar-bar BarBar myBar");
        assert_eq!(count, 8);

        let (compound, n) =
            replace_preserving_case("fooBar FooBar FOOBAR foobar", "fooBar", "bazQux");
        assert_eq!(compound, "bazQux BazQux BAZQUX bazqux");
        assert_eq!(n, 4);

        let (snake, sn) = replace_preserving_case("foo_bar FOO_BAR Foo_Bar", "foo_bar", "baz_qux");
        assert_eq!(snake, "baz_qux BAZ_QUX Baz_Qux");
        assert_eq!(sn, 3);

        let (kebab, kn) = replace_preserving_case("foo-bar FOO-BAR Foo-Bar", "foo-bar", "baz-qux");
        assert_eq!(kebab, "baz-qux BAZ-QUX Baz-Qux");
        assert_eq!(kn, 3);
    }

    #[test]
    fn preserve_case_falls_back_to_exact_to_on_mixed_patterns() {
        let (out, count) = replace_preserving_case("fOo FoO FOo", "foo", "BaR");
        assert_eq!(out, "BaR BaR BaR");
        assert_eq!(count, 3);
    }

    #[test]
    fn preserve_case_handles_unicode_and_empty_from_safely() {
        let (out, count) = replace_preserving_case("— foo — 🚀 FOO — Foo", "foo", "bar");
        assert_eq!(out, "— bar — 🚀 BAR — Bar");
        assert_eq!(count, 3);

        let (uni, ucount) = replace_preserving_case("café CAFÉ Café", "café", "thé");
        assert_eq!(uni, "thé THÉ Thé");
        assert_eq!(ucount, 3);

        let (noop, ncount) = replace_preserving_case("anything", "", "bar");
        assert_eq!(noop, "anything");
        assert_eq!(ncount, 0);
    }
}

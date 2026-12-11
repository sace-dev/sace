use super::member_calls::{MemberCallSite, has_unresolved_member_caller};
use super::relocation::is_relocated_container;
use super::{BloatPolicyOptions, BloatSeverity, BloatSignal, BloatSignalKind};
use crate::adapter::{LanguageAdapter, visibility_is_one_of};
use crate::graph_audit::{declaration_covers, symbol_declared_targets};
use crate::store::ObjectStore;
use sace_model::{EdgeKind, Snapshot, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};

/// Maximum number of related existing matches cited per duplicate-helper signal.
const MAX_RELATED_MATCHES: usize = 5;

/// Leading helper verbs stripped when deriving a canonical noun stem (only when at least two
/// stem tokens remain after stripping, e.g. `make_scratch_dir` -> `scratch_dir`).
const LEADING_HELPER_VERBS: &[&str] = &[
    "as", "build", "calc", "check", "compute", "create", "default", "ensure", "fetch", "find",
    "format", "from", "get", "has", "helper", "init", "into", "is", "load", "make", "new", "open",
    "parse", "read", "render", "resolve", "to", "validate", "with",
];

/// Generic single-word identifiers never matched alone as duplicate helpers.
const GENERIC_SINGLE_NAMES: &[&str] = &[
    "accessor",
    "builder",
    "callback",
    "children",
    "complete",
    "config",
    "contains",
    "context",
    "continue",
    "default",
    "defaults",
    "delegate",
    "describe",
    "dispatch",
    "document",
    "encoding",
    "endpoint",
    "evaluate",
    "expected",
    "fallback",
    "finalize",
    "function",
    "generate",
    "handling",
    "identity",
    "instance",
    "internal",
    "iterator",
    "listener",
    "location",
    "metadata",
    "modifier",
    "operator",
    "optional",
    "override",
    "parameter",
    "pipeline",
    "platform",
    "position",
    "previous",
    "priority",
    "property",
    "protocol",
    "provider",
    "receiver",
    "redirect",
    "register",
    "registry",
    "renderer",
    "reporter",
    "request",
    "required",
    "resolver",
    "resource",
    "response",
    "revision",
    "schedule",
    "selected",
    "selector",
    "sequence",
    "settings",
    "snapshot",
    "solution",
    "standard",
    "strategy",
    "template",
    "terminal",
    "tracking",
    "transfer",
    "truncate",
    "validate",
    "variable",
    "verifier",
];

/// Common two-token method names on types/traits that are idiomatic rather than duplicate helpers.
const BOILERPLATE_METHOD_KEYS: &[&str] = &[
    "as_bytes",
    "as_mut",
    "as_ref",
    "as_slice",
    "as_str",
    "clone_from",
    "default_value",
    "deref_mut",
    "from_bytes",
    "from_iter",
    "from_json",
    "from_str",
    "from_utf8",
    "into_bytes",
    "into_inner",
    "into_iter",
    "into_string",
    "into_vec",
    "is_empty",
    "is_none",
    "is_ok",
    "is_some",
    "is_valid",
    "partial_cmp",
    "partial_eq",
    "to_bytes",
    "to_json",
    "to_owned",
    "to_path",
    "to_string",
    "to_value",
    "to_vec",
    "try_from",
    "try_into",
];

/// Conventional language-agnostic entrypoint and lifecycle names excluded from orphan detection.
const ENTRYPOINT_NAMES: &[&str] = &[
    "__call__",
    "__del__",
    "__enter__",
    "__eq__",
    "__exit__",
    "__hash__",
    "__init__",
    "__iter__",
    "__len__",
    "__new__",
    "__next__",
    "__repr__",
    "__str__",
    "clone",
    "cmp",
    "constructor",
    "default",
    "drop",
    "eq",
    "fmt",
    "from",
    "hash",
    "init",
    "into",
    "main",
    "new",
];

/// Bare identifier segment after the final `::`, `.`, or `/`.
#[must_use]
pub fn base_name(name: &str) -> &str {
    name.rsplit([':', '.', '/']).next().unwrap_or(name)
}

/// Split an identifier (`camelCase`, `PascalCase`, `snake_case`, `kebab-case`, acronyms) into
/// lowercase alphanumeric tokens.
#[must_use]
pub fn name_tokens(name: &str) -> Vec<String> {
    let chars: Vec<char> = base_name(name).chars().collect();
    let mut tokens = Vec::new();
    let mut current = String::new();
    for (index, &ch) in chars.iter().enumerate() {
        if !ch.is_alphanumeric() {
            flush_token(&mut tokens, &mut current);
            continue;
        }
        let prev = index.checked_sub(1).and_then(|at| chars.get(at)).copied();
        let next = chars.get(index + 1).copied();
        let boundary = ch.is_uppercase()
            && prev.is_some_and(|prev| {
                prev.is_lowercase()
                    || prev.is_ascii_digit()
                    || (prev.is_uppercase() && next.is_some_and(char::is_lowercase))
            });
        if boundary {
            flush_token(&mut tokens, &mut current);
        }
        current.extend(ch.to_lowercase());
    }
    flush_token(&mut tokens, &mut current);
    tokens
}

fn flush_token(tokens: &mut Vec<String>, current: &mut String) {
    if !current.is_empty() {
        tokens.push(std::mem::take(current));
    }
}

/// Normalized lookup keys for a candidate helper symbol.
///
/// Examples:
/// - `ScratchDir` -> `["scratch_dir"]`
/// - `scratch_dir` -> `["scratch_dir"]`
/// - `make_scratch_dir` -> `["make_scratch_dir", "scratch_dir"]`
#[must_use]
pub fn helper_normalization_keys(symbol: &SymbolVersion) -> Vec<String> {
    let tokens = name_tokens(&symbol.display_name);
    if tokens.is_empty() {
        return Vec::new();
    }
    let mut keys = Vec::new();
    if tokens.len() >= 2 {
        let joined = tokens.join("_");
        if symbol.parent_id.is_some() && BOILERPLATE_METHOD_KEYS.contains(&joined.as_str()) {
            return Vec::new();
        }
        keys.push(joined);
        if tokens.len() >= 3 && LEADING_HELPER_VERBS.contains(&tokens[0].as_str()) {
            let stemmed = tokens[1..].join("_");
            if !(symbol.parent_id.is_some() && BOILERPLATE_METHOD_KEYS.contains(&stemmed.as_str()))
            {
                keys.push(stemmed);
            }
        }
    } else if symbol.parent_id.is_none()
        && tokens[0].len() >= 8
        && !GENERIC_SINGLE_NAMES.contains(&tokens[0].as_str())
    {
        keys.push(tokens[0].clone());
    }
    keys
}

/// Count non-empty lines in `text` (0 for empty string).
#[must_use]
pub fn line_count(text: &str) -> usize {
    if text.is_empty() {
        0
    } else {
        text.lines().count()
    }
}

/// Deterministic line count of a container in `snapshot`: its `external_imports` plus the body
/// lines of every live symbol belonging to that container.
#[must_use]
pub fn container_line_count(snapshot: &Snapshot, container_id: &str) -> usize {
    let imports = snapshot
        .containers
        .get(container_id)
        .map_or(0, |c| c.external_imports.len());
    let body_lines: usize = snapshot
        .live_symbols()
        .filter(|(_, sv)| sv.container_id == container_id)
        .fold(0usize, |acc, (_, sv)| {
            acc.saturating_add(line_count(&sv.body))
        });
    imports.saturating_add(body_lines)
}

pub(super) fn container_path<'a>(snapshot: &'a Snapshot, container_id: &'a str) -> &'a str {
    snapshot
        .containers
        .get(container_id)
        .map_or(container_id, |container| container.path_meta.as_str())
}

pub(super) fn matches_prefix(path: &str, prefix: &str) -> bool {
    let prefix = prefix.trim_start_matches("./");
    prefix.is_empty() || path.starts_with(prefix)
}

fn is_callable(kind: &str) -> bool {
    matches!(kind, "fn" | "function" | "method")
}

pub(super) fn is_helper_kind(kind: &str) -> bool {
    is_callable(kind)
        || matches!(
            kind,
            "struct" | "class" | "interface" | "type" | "trait" | "enum"
        )
}

fn is_test_name(name: &str) -> bool {
    let name = base_name(name);
    name == "tests"
        || ["test", "Test"].into_iter().any(|prefix| {
            name.strip_prefix(prefix).is_some_and(|rest| {
                rest.is_empty() || rest.starts_with('_') || rest.starts_with(char::is_uppercase)
            })
        })
}

pub(super) fn is_test_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    if lower
        .split(['/', '\\'])
        .any(|segment| matches!(segment, "test" | "tests" | "__tests__" | "spec" | "specs"))
    {
        return true;
    }
    let file_name = lower.rsplit(['/', '\\']).next().unwrap_or("");
    let stem = file_name.rsplit_once('.').map_or(file_name, |(s, _)| s);
    stem.ends_with("_test")
        || stem.ends_with("_spec")
        || stem.starts_with("test_")
        || stem
            .rsplit_once('.')
            .is_some_and(|(_, suffix)| matches!(suffix, "test" | "spec"))
}

pub(crate) fn is_test_symbol(
    adapter: Option<&dyn LanguageAdapter>,
    symbol: &SymbolVersion,
    path: &str,
) -> bool {
    symbol.kind == "test"
        || is_test_name(&symbol.display_name)
        || is_test_path(path)
        || adapter.is_some_and(|a| a.is_test(symbol))
}

fn is_exported_symbol(adapter: Option<&dyn LanguageAdapter>, symbol: &SymbolVersion) -> bool {
    adapter.is_some_and(|a| a.is_public(symbol))
        || visibility_is_one_of(&symbol.visibility, &["public", "pub", "export", "exported"])
}

fn is_entrypoint_name(name: &str) -> bool {
    let bare = base_name(name);
    ENTRYPOINT_NAMES.contains(&bare)
}

fn is_related_parent_or_sibling(a: &SymbolVersion, b: &SymbolVersion) -> bool {
    a.symbol_id == b.symbol_id
        || a.parent_id.as_deref() == Some(b.symbol_id.as_str())
        || b.parent_id.as_deref() == Some(a.symbol_id.as_str())
        || (a.parent_id.is_some() && a.parent_id == b.parent_id)
}

fn body_bigrams(symbol: &SymbolVersion) -> BTreeSet<(&str, &str)> {
    let name = base_name(&symbol.display_name);
    let tokens: Vec<_> = symbol
        .body
        .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
        .filter(|token| !token.is_empty() && *token != name)
        .collect();
    tokens.windows(2).map(|pair| (pair[0], pair[1])).collect()
}

/// Body-bigram Jaccard check for a name-colliding helper pair.
///
/// Same-directory (or same-container) collisions need `>= 2/3` similarity. Cross-directory
/// collisions need `>= 4/5`, so unrelated helpers that merely share a name across sibling
/// directories (e.g. `elem_addr` in `src/llvm/` vs `src/jit/`) are only flagged when they are
/// near copy-pastes.
fn has_similar_implementation(
    new_symbol: &SymbolVersion,
    new_body: &BTreeSet<(&str, &str)>,
    existing: &SymbolVersion,
    same_dir: bool,
) -> bool {
    if new_symbol.language != existing.language
        || new_symbol.contract.language != existing.contract.language
        || (new_symbol.kind != existing.kind
            && !(is_callable(&new_symbol.kind) && is_callable(&existing.kind)))
    {
        return false;
    }
    let existing_body = body_bigrams(existing);
    let shared = new_body.intersection(&existing_body).count();
    let union = new_body.len() + existing_body.len() - shared;
    let (num, den) = if same_dir { (2, 3) } else { (4, 5) };
    shared >= 2 && shared * den >= union * num
}

/// Detector 1: Whole-repo duplicate-helper detection (`O(N_index + N_new * k)`).
///
/// A normalized-name collision only counts when the bodies are similar; the similarity bar is
/// stricter across directories than within one (see `has_similar_implementation`).
pub(super) fn detect_duplicate_helpers(
    before: &Snapshot,
    after: &Snapshot,
    adapter: Option<&dyn LanguageAdapter>,
    path_prefix: &str,
    severity: BloatSeverity,
    peers: &Snapshot,
) -> Vec<BloatSignal> {
    let mut trait_impl_parents: BTreeSet<&str> = BTreeSet::new();
    for (sid, sv) in after.live_symbols().chain(peers.live_symbols()) {
        let is_trait_parent = matches!(sv.kind.as_str(), "trait" | "interface" | "trait_impl")
            || sv
                .refs
                .iter()
                .any(|edge| matches!(edge.kind, EdgeKind::TraitImpl | EdgeKind::Implements));
        if is_trait_parent {
            trait_impl_parents.insert(sid.as_str());
        }
    }

    let mut index: BTreeMap<String, Vec<(&SymbolVersion, &str, bool)>> = BTreeMap::new();
    let mut new_helpers: Vec<(&SymbolVersion, &str, Vec<String>)> = Vec::new();

    for (snapshot, (sid, sv), unchanged) in after
        .live_symbols()
        .map(|item| (after, item, false))
        .chain(peers.live_symbols().map(|item| (peers, item, true)))
    {
        if !is_helper_kind(&sv.kind) {
            continue;
        }
        if sv
            .parent_id
            .as_deref()
            .is_some_and(|parent| trait_impl_parents.contains(parent))
            || sv
                .refs
                .iter()
                .any(|edge| matches!(edge.kind, EdgeKind::TraitImpl | EdgeKind::Implements))
        {
            continue;
        }
        let path = container_path(snapshot, &sv.container_id);
        if is_test_symbol(adapter, sv, path) {
            continue;
        }
        let keys = helper_normalization_keys(sv);
        if keys.is_empty() {
            continue;
        }
        let existed_in_before = unchanged || before.symbols.get(sid).is_some_and(|old| old.alive);
        for key in &keys {
            index
                .entry(key.clone())
                .or_default()
                .push((sv, path, existed_in_before));
        }
        if !existed_in_before && matches_prefix(path, path_prefix) {
            new_helpers.push((sv, path, keys));
        }
    }

    let mut signals = Vec::new();
    for (new_sv, new_path, keys) in new_helpers {
        let new_body = body_bigrams(new_sv);
        let mut matched: BTreeMap<&str, (&SymbolVersion, &str)> = BTreeMap::new();
        for key in &keys {
            let Some(candidates) = index.get(key) else {
                continue;
            };
            for &(existing_sv, existing_path, existed_in_before) in candidates {
                if is_related_parent_or_sibling(new_sv, existing_sv) {
                    continue;
                }
                // Match against any pre-existing repo symbol; for two newly created duplicates,
                // report once on the lexicographically greater symbol_id so pairs don't double-fire.
                if !existed_in_before && existing_sv.symbol_id >= new_sv.symbol_id {
                    continue;
                }
                let same_dir = new_sv.container_id == existing_sv.container_id
                    || new_path.rsplit_once('/').map(|(dir, _)| dir)
                        == existing_path.rsplit_once('/').map(|(dir, _)| dir);
                if matched.contains_key(existing_sv.symbol_id.as_str())
                    || !has_similar_implementation(new_sv, &new_body, existing_sv, same_dir)
                {
                    continue;
                }
                matched
                    .entry(existing_sv.symbol_id.as_str())
                    .or_insert((existing_sv, existing_path));
            }
        }
        if matched.is_empty() {
            continue;
        }
        let mut related: Vec<(&SymbolVersion, &str)> = matched.into_values().collect();
        related.sort_by(|a, b| {
            (a.1, &a.0.display_name, &a.0.symbol_id).cmp(&(b.1, &b.0.display_name, &b.0.symbol_id))
        });
        related.truncate(MAX_RELATED_MATCHES);

        let existing_desc: Vec<String> = related
            .iter()
            .map(|(sv, path)| format!("`{}` in `{path}`", sv.display_name))
            .collect();
        let mut container_paths: BTreeSet<String> = BTreeSet::new();
        container_paths.insert(new_path.to_owned());
        for &(_, path) in &related {
            container_paths.insert(path.to_owned());
        }
        let related_symbol_ids: Vec<String> =
            related.iter().map(|(sv, _)| sv.symbol_id.clone()).collect();

        signals.push(BloatSignal {
            kind: BloatSignalKind::DuplicateHelper,
            severity,
            summary: format!(
                "New helper `{}` in `{new_path}` overlaps existing {}",
                new_sv.display_name,
                existing_desc.join(", ")
            ),
            container_paths: container_paths.into_iter().collect(),
            symbol_ids: vec![new_sv.symbol_id.clone()],
            related_symbol_ids,
            fix_hint: format!(
                "Reuse or extend the existing helper ({}) instead of introducing a duplicate `{}`.",
                existing_desc.join(", "),
                new_sv.display_name
            ),
        });
    }
    signals
}

/// Detector 2: Single `O(V + E)` call-graph orphan / dead-symbol detection.
pub(super) fn detect_orphan_symbols(
    store: Option<&dyn ObjectStore>,
    before: &Snapshot,
    after: &Snapshot,
    adapter: Option<&dyn LanguageAdapter>,
    options: &BloatPolicyOptions,
    severity: BloatSeverity,
) -> Vec<BloatSignal> {
    let mut in_degree_after: BTreeMap<&str, usize> = BTreeMap::new();
    let mut member_callers_after: BTreeMap<&str, Vec<MemberCallSite<'_>>> = BTreeMap::new();
    let mut trait_impl_parents: BTreeSet<&str> = BTreeSet::new();
    let mut declared_targets: BTreeSet<&str> = BTreeSet::new();

    for (sid, sv) in after.live_symbols() {
        if matches!(sv.kind.as_str(), "trait" | "interface" | "trait_impl") {
            trait_impl_parents.insert(sid.as_str());
        }
        for edge in &sv.refs {
            if matches!(edge.kind, EdgeKind::TraitImpl | EdgeKind::Implements) {
                trait_impl_parents.insert(sid.as_str());
            }
            if edge.kind == EdgeKind::UnresolvedMemberCall
                && let Some((method, arity)) = edge.decode_unresolved_member_call()
            {
                member_callers_after
                    .entry(method)
                    .or_default()
                    .push(MemberCallSite {
                        caller_sid: sid.as_str(),
                        arity,
                        container_id: sv.container_id.as_str(),
                    });
                continue;
            }
            if edge.to == *sid || !edge.kind.is_resolved() || edge.kind == EdgeKind::ChildOf {
                continue;
            }
            *in_degree_after.entry(edge.to.as_str()).or_insert(0) += 1;
        }
        declared_targets.extend(symbol_declared_targets(sv));
    }

    let mut in_degree_before: BTreeMap<&str, usize> = BTreeMap::new();
    for (sid, sv) in before.live_symbols() {
        for edge in &sv.refs {
            if edge.to == *sid || !edge.kind.is_resolved() || edge.kind == EdgeKind::ChildOf {
                continue;
            }
            *in_degree_before.entry(edge.to.as_str()).or_insert(0) += 1;
        }
    }

    let mut file_cache: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut signals = Vec::new();
    for (sid, sv) in after.live_symbols() {
        if !is_callable(&sv.kind) {
            continue;
        }
        let path = container_path(after, &sv.container_id);
        if !matches_prefix(path, &options.path_prefix) {
            continue;
        }
        if is_test_symbol(adapter, sv, path) || is_entrypoint_name(&sv.display_name) {
            continue;
        }
        if sv
            .parent_id
            .as_deref()
            .is_some_and(|parent| trait_impl_parents.contains(parent))
            || sv
                .refs
                .iter()
                .any(|edge| matches!(edge.kind, EdgeKind::TraitImpl | EdgeKind::Implements))
        {
            continue;
        }
        if !options.include_exported_orphans && is_exported_symbol(adapter, sv) {
            continue;
        }
        if in_degree_after.get(sid.as_str()).copied().unwrap_or(0) > 0 {
            continue;
        }
        if declared_targets.iter().any(|declared| {
            declaration_covers(declared, &sv.display_name) || declaration_covers(declared, sid)
        }) {
            continue;
        }
        if store
            .and_then(|s| s.runtime_edges_to(sid).ok())
            .is_some_and(|edges| edges.iter().any(|e| e.from != *sid))
        {
            continue;
        }
        // @sace-calls has_unresolved_member_caller
        if has_unresolved_member_caller(
            (store, after, adapter),
            (sid, sv, path),
            &member_callers_after,
            &mut file_cache,
        ) {
            continue;
        }

        let was_created = !before.symbols.get(sid).is_some_and(|old| old.alive);
        let lost_last_caller =
            !was_created && in_degree_before.get(sid.as_str()).copied().unwrap_or(0) > 0;
        if !was_created && !lost_last_caller {
            continue;
        }

        let summary = if was_created {
            format!(
                "New callable `{}` in `{path}` has 0 callers in the live call graph",
                sv.display_name
            )
        } else {
            format!(
                "Callable `{}` in `{path}` is newly orphaned (lost its last caller)",
                sv.display_name
            )
        };
        signals.push(BloatSignal {
            kind: BloatSignalKind::OrphanSymbol,
            severity,
            summary,
            container_paths: vec![path.to_owned()],
            symbol_ids: vec![sid.clone()],
            related_symbol_ids: Vec::new(),
            fix_hint: format!(
                "Wire `{}` into a caller, remove the dead symbol, or declare dynamic dispatch with `@sace-calls`.",
                sv.display_name
            ),
        });
    }
    signals
}

fn growth_threshold(
    lines: usize,
    max_lines: Option<usize>,
    warn_lines: Option<usize>,
    enforcement_severity: BloatSeverity,
) -> Option<(usize, BloatSeverity)> {
    if let Some(limit) = max_lines.filter(|limit| lines > *limit) {
        return Some((limit, enforcement_severity));
    }
    warn_lines
        .filter(|limit| lines > *limit)
        .map(|limit| (limit, BloatSeverity::Warn))
}

/// Detector 3: Container and symbol line-count growth ratchets (`O(C + S)`).
///
/// Growing a container/symbol above its configured limit fires; leaving it unchanged or shrinking
/// an already-oversized container/symbol always passes.
fn container_body_lines(snapshot: &Snapshot) -> BTreeMap<&str, usize> {
    let mut lines_by_container: BTreeMap<&str, usize> = BTreeMap::new();
    for (_, sv) in snapshot.live_symbols() {
        let entry = lines_by_container
            .entry(sv.container_id.as_str())
            .or_insert(0);
        *entry = entry.saturating_add(line_count(&sv.body));
    }
    lines_by_container
}

fn normalized_parent_dir(path: &str) -> &str {
    let clean = path.trim_start_matches("./");
    clean.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn is_entrypoint_container(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    matches!(
        file,
        "lib.rs"
            | "main.rs"
            | "mod.rs"
            | "build.rs"
            | "index.js"
            | "index.jsx"
            | "index.ts"
            | "index.tsx"
            | "index.mjs"
            | "index.cjs"
            | "__init__.py"
            | "__main__.py"
            | "doc.go"
            | "package.go"
    )
}

fn is_test_container_file(path: &str) -> bool {
    if is_test_path(path) {
        return true;
    }
    let lower = path.to_ascii_lowercase();
    let file = lower.rsplit(['/', '\\']).next().unwrap_or("");
    let stem = file.rsplit_once('.').map_or(file, |(s, _)| s);
    matches!(stem, "test" | "tests") || stem.ends_with("_tests")
}

pub(super) fn is_spillover_candidate_path(path: &str) -> bool {
    !is_test_container_file(path) && !is_entrypoint_container(path)
}

pub(super) fn detect_growth_guardrails(
    before: &Snapshot,
    after: &Snapshot,
    options: &BloatPolicyOptions,
    severity: BloatSeverity,
) -> Vec<BloatSignal> {
    let mut signals = Vec::new();

    if options.max_container_lines.is_some() || options.warn_container_lines.is_some() {
        let after_body_lines = container_body_lines(after);
        let mut before_body_lines: Option<BTreeMap<&str, usize>> = None;

        for (cid, container) in &after.containers {
            let path = container.path_meta.as_str();
            if !matches_prefix(path, &options.path_prefix) {
                continue;
            }
            let after_lines = container
                .external_imports
                .len()
                .saturating_add(after_body_lines.get(cid.as_str()).copied().unwrap_or(0));
            let Some((limit, severity)) = growth_threshold(
                after_lines,
                options.max_container_lines,
                options.warn_container_lines,
                severity,
            ) else {
                continue;
            };
            let before_lines = if let Some(before_container) = before.containers.get(cid) {
                let before_map =
                    before_body_lines.get_or_insert_with(|| container_body_lines(before));
                before_container
                    .external_imports
                    .len()
                    .saturating_add(before_map.get(cid.as_str()).copied().unwrap_or(0))
            } else {
                0
            };
            if after_lines > before_lines {
                signals.push(BloatSignal {
                    kind: BloatSignalKind::ContainerGrowth,
                    severity,
                    summary: format!(
                        "Container `{path}` grew from {before_lines} to {after_lines} lines (limit: {limit})"
                    ),
                    container_paths: vec![path.to_owned()],
                    symbol_ids: Vec::new(),
                    related_symbol_ids: Vec::new(),
                    fix_hint: format!(
                        "Split `{path}` into smaller cohesive modules instead of growing it past {limit} lines."
                    ),
                });
            }
        }
    }

    if options.max_symbol_lines.is_some() || options.warn_symbol_lines.is_some() {
        for (sid, sv) in after.live_symbols() {
            let path = container_path(after, &sv.container_id);
            if !matches_prefix(path, &options.path_prefix) {
                continue;
            }
            let after_lines = line_count(&sv.body);
            let Some((limit, severity)) = growth_threshold(
                after_lines,
                options.max_symbol_lines,
                options.warn_symbol_lines,
                severity,
            ) else {
                continue;
            };
            let before_lines = before
                .symbols
                .get(sid)
                .filter(|old| old.alive)
                .map_or(0, |old| line_count(&old.body));
            if after_lines > before_lines {
                signals.push(BloatSignal {
                    kind: BloatSignalKind::SymbolGrowth,
                    severity,
                    summary: format!(
                        "Symbol `{}` in `{path}` grew from {before_lines} to {after_lines} lines (limit: {limit})",
                        sv.display_name
                    ),
                    container_paths: vec![path.to_owned()],
                    symbol_ids: vec![sid.clone()],
                    related_symbol_ids: Vec::new(),
                    fix_hint: format!(
                        "Extract focused helpers from `{}` instead of growing it past {limit} lines.",
                        sv.display_name
                    ),
                });
            }
        }
    }

    signals
}

fn record_sibling<'a>(
    by_dir: &mut BTreeMap<&'a str, (&'a str, usize)>,
    path: &'a str,
    lines: usize,
    near_cap: usize,
) {
    if is_test_container_file(path) || lines < near_cap {
        return;
    }
    let dir = normalized_parent_dir(path);
    match by_dir.get(dir) {
        Some(&(best_path, best_lines))
            if best_lines > lines || (best_lines == lines && best_path <= path) => {}
        _ => {
            by_dir.insert(dir, (path, lines));
        }
    }
}

/// Detector 4: Narrow micro-spillover guardrail (`O(C + S)`).
///
/// Fires only when a newly created non-test, non-entrypoint container has fewer than
/// `min_spillover_lines` lines AND sits in the same directory as an existing non-test sibling
/// container at or above 85% of the configured container line cap. An existing file relocated
/// by a move (every member comes from a container that no longer exists) is not new.
pub(super) fn detect_micro_spillovers(
    before: &Snapshot,
    after: &Snapshot,
    peers: &Snapshot,
    options: &BloatPolicyOptions,
    severity: BloatSeverity,
) -> Vec<BloatSignal> {
    // @sace-calls is_relocated_container
    let (Some(min_lines), Some(cap)) = (
        options.min_spillover_lines,
        options.max_container_lines.or(options.warn_container_lines),
    ) else {
        return Vec::new();
    };
    let near_cap = (cap.saturating_mul(85) / 100).max(1);
    let after_body_lines = container_body_lines(after);

    let mut candidates: Vec<(&str, &str, usize)> = Vec::new();
    for (cid, container) in &after.containers {
        if before.containers.contains_key(cid) {
            continue;
        }
        let path = container.path_meta.as_str();
        if !matches_prefix(path, &options.path_prefix) || !is_spillover_candidate_path(path) {
            continue;
        }
        let lines = container
            .external_imports
            .len()
            .saturating_add(after_body_lines.get(cid.as_str()).copied().unwrap_or(0));
        if lines > 0 && lines < min_lines && !is_relocated_container(before, after, cid) {
            candidates.push((cid.as_str(), path, lines));
        }
    }
    if candidates.is_empty() {
        return Vec::new();
    }

    let peer_body_lines = if peers.containers.is_empty() {
        BTreeMap::new()
    } else {
        container_body_lines(peers)
    };
    let mut near_cap_by_dir: BTreeMap<&str, (&str, usize)> = BTreeMap::new();
    for (cid, container) in &after.containers {
        if !before.containers.contains_key(cid) {
            continue;
        }
        let lines = container
            .external_imports
            .len()
            .saturating_add(after_body_lines.get(cid.as_str()).copied().unwrap_or(0));
        record_sibling(
            &mut near_cap_by_dir,
            container.path_meta.as_str(),
            lines,
            near_cap,
        );
    }
    for (cid, container) in &peers.containers {
        if after.containers.contains_key(cid) {
            continue;
        }
        let lines = container
            .external_imports
            .len()
            .saturating_add(peer_body_lines.get(cid.as_str()).copied().unwrap_or(0));
        record_sibling(
            &mut near_cap_by_dir,
            container.path_meta.as_str(),
            lines,
            near_cap,
        );
    }

    let mut signals = Vec::new();
    for (_cid, path, lines) in candidates {
        let dir = normalized_parent_dir(path);
        let Some(&(sib_path, sib_lines)) = near_cap_by_dir.get(dir) else {
            continue;
        };
        signals.push(BloatSignal {
            kind: BloatSignalKind::MicroSpillover,
            severity,
            summary: format!(
                "New container `{path}` ({lines} lines) is a micro-spillover next to near-cap sibling `{sib_path}` ({sib_lines} lines; cap {cap})"
            ),
            container_paths: vec![path.to_owned(), sib_path.to_owned()],
            symbol_ids: Vec::new(),
            related_symbol_ids: Vec::new(),
            fix_hint: format!(
                "Split `{sib_path}` by responsibility into balanced modules (>= {min_lines} lines each) instead of creating a tiny spillover file."
            ),
        });
    }
    signals
}

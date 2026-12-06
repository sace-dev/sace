//! Language-agnostic architectural boundary matching and import target extraction.

use super::evaluation::{
    PolicyEdit, any_glob, normalize_policy_path, policy_glob_matches, violation,
};
use sace_model::{EdgeKind, PolicyViolation, RepoPolicy};

/// Guard against adversarial deeply nested brace groups in import lines.
const MAX_BRACE_DEPTH: usize = 32;

/// Whether `policy` configures any import or dependency boundary rules.
pub(super) fn has_import_boundary_rules(policy: &RepoPolicy) -> bool {
    // @sace-calls has_import_boundary_rules
    !policy.forbid_imports.is_empty()
        || !policy.allow_only.is_empty()
        || !policy.seal_inbound_to.is_empty()
}

/// Evaluate all import boundary rules (`forbid_imports`, `allow_only`, `seal_inbound_to`)
/// against a single normalized repository path and edit.
pub(super) fn check_import_boundaries(
    policy: &RepoPolicy,
    edit: &PolicyEdit<'_>,
    path: &str,
) -> Result<(), Box<PolicyViolation>> {
    // @sace-calls check_import_boundaries
    // @sace-calls collect_import_targets
    // @sace-calls live_refs
    // @sace-calls check_forbid_imports
    // @sace-calls check_allow_only
    // @sace-calls check_seal_inbound_to
    if !has_import_boundary_rules(policy) {
        return Ok(());
    }
    let extracted_imports = collect_import_targets(edit.imports);
    let all_refs = live_refs(edit);
    check_forbid_imports(policy, edit, path, &extracted_imports, &all_refs)?;
    check_allow_only(policy, edit, path, &extracted_imports)?;
    check_seal_inbound_to(policy, edit, path, &extracted_imports, &all_refs)
}

fn check_forbid_imports(
    policy: &RepoPolicy,
    edit: &PolicyEdit<'_>,
    path: &str,
    extracted_imports: &[String],
    all_refs: &[&str],
) -> Result<(), Box<PolicyViolation>> {
    // @sace-calls target_matches_pattern
    for rule in &policy.forbid_imports {
        if !any_glob(&rule.from, path) || any_glob(&rule.exclude, path) {
            continue;
        }
        let targets = extracted_imports
            .iter()
            .map(String::as_str)
            .chain(all_refs.iter().copied())
            .chain(edit.dependency_paths.iter().map(String::as_str));
        for target in targets {
            if let Some(prefix) = rule
                .to
                .iter()
                .find(|prefix| target_matches_pattern(path, target, prefix))
            {
                return Err(violation(
                    edit,
                    &rule.id,
                    "forbidden_import",
                    format!("import or reference `{target}` matches prohibited target `{prefix}`"),
                    "Remove the import or reference, or use a dependency allowed at this path.",
                ));
            }
        }
    }
    Ok(())
}

fn check_allow_only(
    policy: &RepoPolicy,
    edit: &PolicyEdit<'_>,
    path: &str,
    extracted_imports: &[String],
) -> Result<(), Box<PolicyViolation>> {
    // @sace-calls external_qualified_refs
    // @sace-calls is_local_or_relative_target
    // @sace-calls target_matches_pattern
    // @sace-calls format_reason
    if policy.allow_only.is_empty() {
        return Ok(());
    }
    let external_refs = external_qualified_refs(edit);
    for rule in &policy.allow_only {
        if !any_glob(&rule.from, path) || any_glob(&rule.exclude, path) {
            continue;
        }
        let targets = extracted_imports
            .iter()
            .map(String::as_str)
            .chain(external_refs.iter().copied())
            .chain(edit.dependency_paths.iter().map(String::as_str));
        for target in targets {
            let permitted = is_local_or_relative_target(path, &rule.from, target)
                || rule
                    .allow
                    .iter()
                    .any(|allowed| target_matches_pattern(path, target, allowed));
            if !permitted {
                return Err(violation(
                    edit,
                    &rule.id,
                    "import_not_allowed",
                    format_reason(
                        format!(
                            "import or reference `{target}` is not permitted by allow_only rule"
                        ),
                        rule.reason.as_deref(),
                    ),
                    "Remove the import or reference, or use a dependency listed in allow_only.",
                ));
            }
        }
    }
    Ok(())
}

fn check_seal_inbound_to(
    policy: &RepoPolicy,
    edit: &PolicyEdit<'_>,
    path: &str,
    extracted_imports: &[String],
    all_refs: &[&str],
) -> Result<(), Box<PolicyViolation>> {
    // @sace-calls target_matches_pattern
    // @sace-calls format_reason
    for rule in &policy.seal_inbound_to {
        if any_glob(&rule.allow_from, path) || any_glob(&rule.exclude, path) {
            continue;
        }
        let targets = extracted_imports
            .iter()
            .map(String::as_str)
            .chain(all_refs.iter().copied())
            .chain(edit.dependency_paths.iter().map(String::as_str));
        for target in targets {
            if let Some(sealed) = rule
                .target
                .iter()
                .find(|sealed| target_matches_pattern(path, target, sealed))
            {
                return Err(violation(
                    edit,
                    &rule.id,
                    "sealed_inbound_import",
                    format_reason(
                        format!(
                            "import or reference `{target}` targets sealed boundary `{sealed}`"
                        ),
                        rule.reason.as_deref(),
                    ),
                    "Remove the import or reference, or route through an authorized caller path.",
                ));
            }
        }
    }
    Ok(())
}

fn format_reason(base: String, custom: Option<&str>) -> String {
    match custom {
        Some(detail) => format!("{base}: {detail}"),
        None => base,
    }
}

fn live_refs<'a>(edit: &'a PolicyEdit<'a>) -> Vec<&'a str> {
    edit.after
        .filter(|symbol| symbol.alive)
        .into_iter()
        .flat_map(|symbol| symbol.refs.iter().map(|edge| edge.to.as_str()))
        .collect()
}

/// Live symbol references that represent external or unresolved qualified targets
/// (skipping edges already checked via `dependency_paths`, unresolved diagnostics,
/// and bare single-segment local identifiers).
fn external_qualified_refs<'a>(edit: &'a PolicyEdit<'a>) -> Vec<&'a str> {
    // @sace-calls has_module_separator
    edit.after
        .filter(|symbol| symbol.alive)
        .into_iter()
        .flat_map(|symbol| symbol.refs.iter())
        .filter(|edge| edge.kind != EdgeKind::Unresolved)
        .map(|edge| edge.to.as_str())
        .filter(|target| !edit.resolved_refs.iter().any(|id| id == target))
        .filter(|target| has_module_separator(target))
        .collect()
}

fn has_module_separator(target: &str) -> bool {
    target.contains("::")
        || target.contains('/')
        || target.contains('\\')
        || target.contains('.')
        || target.contains(':')
}

fn collect_import_targets(imports: &[String]) -> Vec<String> {
    // @sace-calls extract_import_targets_into
    let mut out = Vec::new();
    for line in imports {
        extract_import_targets_into(line, &mut out);
    }
    out
}

/// Split a path or module target into normalized segments across `/`, `\`, `::`, `.`,
/// and single `:` (which stays attached to its scheme segment, e.g. `node:util` -> `["node:", "util"]`).
///
/// Leading relative path indicators (`.` / `..`) are preserved so relative specifiers
/// remain distinct from package names.
pub(super) fn split_segments(raw: &str) -> Vec<&str> {
    // @sace-calls split_segments
    // @sace-calls consume_leading_relative_dots
    // @sace-calls consume_slash_relative_segment
    // @sace-calls push_non_empty
    let mut segments = Vec::new();
    let bytes = raw.as_bytes();
    let mut i = consume_leading_relative_dots(raw, &mut segments);
    let mut start = i;
    while i < bytes.len() {
        match bytes[i] {
            b'/' | b'\\' => {
                push_non_empty(&mut segments, &raw[start..i]);
                i += 1;
                i = consume_slash_relative_segment(raw, i, &mut segments);
                start = i;
            }
            b'.' => {
                push_non_empty(&mut segments, &raw[start..i]);
                i += 1;
                start = i;
            }
            b':' if bytes.get(i + 1) == Some(&b':') => {
                push_non_empty(&mut segments, &raw[start..i]);
                i += 2;
                start = i;
            }
            b':' => {
                segments.push(&raw[start..=i]);
                i += 1;
                start = i;
            }
            _ => {
                i += 1;
            }
        }
    }
    push_non_empty(&mut segments, &raw[start..]);
    segments
}

fn push_non_empty<'a>(segments: &mut Vec<&'a str>, part: &'a str) {
    if !part.is_empty() {
        segments.push(part);
    }
}

fn consume_leading_relative_dots<'a>(raw: &'a str, segments: &mut Vec<&'a str>) -> usize {
    let bytes = raw.as_bytes();
    if bytes.first() != Some(&b'.') {
        return 0;
    }
    let mut dots = 0;
    while bytes.get(dots) == Some(&b'.') {
        dots += 1;
    }
    let next = bytes.get(dots).copied();
    if matches!(next, None | Some(b'/' | b'\\')) {
        if dots == 1 {
            segments.push(".");
        } else if dots == 2 {
            segments.push("..");
        } else {
            for _ in 1..dots {
                segments.push("..");
            }
        }
        return if next.is_some() { dots + 1 } else { dots };
    }
    if dots == 1 {
        segments.push(".");
    } else {
        for _ in 1..dots {
            segments.push("..");
        }
    }
    dots
}

fn consume_slash_relative_segment<'a>(
    raw: &'a str,
    pos: usize,
    segments: &mut Vec<&'a str>,
) -> usize {
    let bytes = raw.as_bytes();
    if bytes.get(pos) == Some(&b'.') {
        if bytes.get(pos + 1) == Some(&b'.')
            && matches!(bytes.get(pos + 2), None | Some(b'/' | b'\\'))
        {
            segments.push("..");
            return if bytes.get(pos + 2).is_some() {
                pos + 3
            } else {
                pos + 2
            };
        }
        if matches!(bytes.get(pos + 1), None | Some(b'/' | b'\\')) {
            return if bytes.get(pos + 1).is_some() {
                pos + 2
            } else {
                pos + 1
            };
        }
    }
    pos
}

/// Resolve a dot-relative import target against `source_path`'s directory.
pub(super) fn resolve_relative_target(source_path: &str, target: &str) -> Option<String> {
    // @sace-calls resolve_relative_target
    let bytes = target.as_bytes();
    if bytes.first() != Some(&b'.') {
        return None;
    }
    let mut parts: Vec<&str> = source_path
        .rsplit_once('/')
        .map_or_else(Vec::new, |(dir, _)| dir.split('/').collect());

    let slash_relative = target == "."
        || target == ".."
        || target.starts_with("./")
        || target.starts_with(".\\")
        || target.starts_with("../")
        || target.starts_with("..\\");

    if slash_relative {
        for part in target.split(['/', '\\']) {
            match part {
                "" | "." => {}
                ".." => {
                    parts.pop()?;
                }
                _ => parts.push(part),
            }
        }
    } else {
        let mut dots = 0;
        while bytes.get(dots) == Some(&b'.') {
            dots += 1;
        }
        for _ in 1..dots {
            parts.pop()?;
        }
        for part in target[dots..].split('.') {
            if !part.is_empty() {
                parts.push(part);
            }
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Whether `target` (or its resolved relative path) matches `pattern` at segment boundaries.
pub(super) fn target_matches_pattern(source_path: &str, target: &str, pattern: &str) -> bool {
    // @sace-calls target_matches_pattern
    // @sace-calls single_target_matches_pattern
    // @sace-calls resolve_relative_target
    if single_target_matches_pattern(target, pattern) {
        return true;
    }
    resolve_relative_target(source_path, target)
        .is_some_and(|resolved| single_target_matches_pattern(&resolved, pattern))
}

fn single_target_matches_pattern(target: &str, pattern: &str) -> bool {
    // @sace-calls normalize_for_glob
    // @sace-calls split_segments
    if pattern.contains(['*', '?']) {
        let norm_pattern = normalize_for_glob(pattern);
        let norm_target = normalize_for_glob(target);
        if norm_pattern.is_empty() || norm_target.is_empty() {
            return false;
        }
        return policy_glob_matches(&norm_pattern, &norm_target);
    }
    let prefix_segments = split_segments(pattern);
    if prefix_segments.is_empty() {
        return false;
    }
    let target_segments = split_segments(target);
    target_segments.len() >= prefix_segments.len()
        && target_segments[..prefix_segments.len()] == prefix_segments[..]
}

fn normalize_for_glob(raw: &str) -> String {
    raw.replace("::", "/")
        .replace('\\', "/")
        .trim_matches('/')
        .to_string()
}

/// Whether `target` stays within `source_path`'s local/relative module scope or `from_globs`.
pub(super) fn is_local_or_relative_target(
    source_path: &str,
    from_globs: &[String],
    target: &str,
) -> bool {
    // @sace-calls is_local_or_relative_target
    // @sace-calls super_target_within_scope
    if target.starts_with('.') {
        let has_parent = target == ".."
            || target.starts_with("..")
            || target.split(['/', '\\']).any(|part| part == "..");
        if !has_parent {
            return true;
        }
        return resolve_relative_target(source_path, target)
            .is_some_and(|resolved| resolved == source_path || any_glob(from_globs, &resolved));
    }
    let segments = split_segments(target);
    if segments.first() == Some(&"self") {
        return true;
    }
    if segments.first() == Some(&"super") {
        return super_target_within_scope(source_path, from_globs, &segments);
    }
    normalize_policy_path(target)
        .is_ok_and(|norm| norm == source_path || any_glob(from_globs, &norm))
}

fn super_target_within_scope(source_path: &str, from_globs: &[String], segments: &[&str]) -> bool {
    let super_count = segments.iter().take_while(|seg| **seg == "super").count();
    let mut parts: Vec<&str> = source_path
        .rsplit_once('/')
        .map_or_else(Vec::new, |(dir, _)| dir.split('/').collect());
    let file_name = source_path
        .rsplit_once('/')
        .map_or(source_path, |(_, file)| file);
    let stem = file_name
        .rsplit_once('.')
        .map_or(file_name, |(base, _)| base);
    let pops = if matches!(stem, "mod" | "lib" | "index" | "__init__") {
        super_count
    } else {
        super_count.saturating_sub(1)
    };
    for _ in 0..pops {
        if parts.pop().is_none() {
            return false;
        }
    }
    parts.extend_from_slice(&segments[super_count..]);
    if parts.is_empty() {
        return false;
    }
    let resolved = parts.join("/");
    resolved == source_path || any_glob(from_globs, &resolved)
}

/// Extract individual module/symbol target strings from a raw import header or specifier.
#[cfg(test)]
pub(super) fn extract_import_targets(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    extract_import_targets_into(raw, &mut out);
    out
}

fn extract_import_targets_into(raw: &str, out: &mut Vec<String>) {
    // @sace-calls strip_comments_and_attributes
    // @sace-calls split_statements
    // @sace-calls extract_statement_targets
    let cleaned = strip_comments_and_attributes(raw);
    for stmt in split_statements(&cleaned) {
        let trimmed = stmt.trim();
        if trimmed.is_empty() {
            continue;
        }
        extract_statement_targets(trimmed, out);
    }
}

fn strip_comments_and_attributes(raw: &str) -> String {
    // @sace-calls skip_to_newline
    // @sace-calls skip_block_comment
    // @sace-calls skip_hash_comment_or_attr
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut copy_start = 0;
    let mut i = 0;
    let mut quote: Option<u8> = None;
    let mut at_line_start = true;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if matches!(b, b'"' | b'\'' | b'`') {
            quote = Some(b);
            at_line_start = false;
            i += 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            out.push_str(&raw[copy_start..i]);
            i = skip_to_newline(bytes, i + 2);
            copy_start = i;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            out.push_str(&raw[copy_start..i]);
            out.push(' ');
            i = skip_block_comment(bytes, i + 2);
            copy_start = i;
            continue;
        }
        if b == b'#'
            && let Some(next_i) = skip_hash_comment_or_attr(bytes, i, at_line_start)
        {
            out.push_str(&raw[copy_start..i]);
            i = next_i;
            copy_start = i;
            continue;
        }
        if b == b'\n' {
            at_line_start = true;
        } else if !b.is_ascii_whitespace() {
            at_line_start = false;
        }
        i += 1;
    }
    out.push_str(&raw[copy_start..]);
    out
}

fn skip_to_newline(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i] != b'\n' {
        i += 1;
    }
    i
}

fn skip_block_comment(bytes: &[u8], mut i: usize) -> usize {
    while i + 1 < bytes.len() {
        if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            return i + 2;
        }
        i += 1;
    }
    bytes.len()
}

fn skip_hash_comment_or_attr(bytes: &[u8], i: usize, at_line_start: bool) -> Option<usize> {
    // @sace-calls skip_balanced_brackets
    let next = bytes.get(i + 1).copied();
    if next == Some(b'[') || (next == Some(b'!') && bytes.get(i + 2) == Some(&b'[')) {
        let open = if next == Some(b'[') { i + 1 } else { i + 2 };
        return Some(skip_balanced_brackets(bytes, open));
    }
    if next == Some(b'!')
        || (at_line_start && matches!(next, None | Some(b' ' | b'\t' | b'\r' | b'\n' | b'#')))
    {
        return Some(skip_to_newline(bytes, i + 1));
    }
    None
}

fn skip_balanced_brackets(bytes: &[u8], open: usize) -> usize {
    let mut i = open;
    let mut depth = 0usize;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' => quote = Some(b),
            b'[' => depth += 1,
            b']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

fn split_statements(input: &str) -> Vec<&str> {
    let bytes = input.as_bytes();
    let mut stmts = Vec::new();
    let mut start = 0;
    let mut i = 0;
    let mut brace_depth = 0usize;
    let mut paren_depth = 0usize;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' | b'\'' | b'`' => quote = Some(b),
            b'{' => brace_depth += 1,
            b'}' => brace_depth = brace_depth.saturating_sub(1),
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b';' | b'\n' if brace_depth == 0 && paren_depth == 0 => {
                stmts.push(&input[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < bytes.len() {
        stmts.push(&input[start..]);
    }
    stmts
}

fn extract_statement_targets(stmt: &str, out: &mut Vec<String>) {
    // @sace-calls extract_quoted_strings
    // @sace-calls extract_angle_directive_target
    // @sace-calls extract_from_import_targets
    // @sace-calls strip_leading_import_keywords
    // @sace-calls expand_braced_paths
    let quoted = extract_quoted_strings(stmt);
    if !quoted.is_empty() {
        out.extend(quoted);
        return;
    }
    if let Some(angled) = extract_angle_directive_target(stmt) {
        out.push(angled);
        return;
    }
    if extract_from_import_targets(stmt, out) {
        return;
    }
    let expr = strip_leading_import_keywords(stmt);
    if !expr.is_empty() {
        expand_braced_paths(expr, 0, out);
    }
}

fn extract_quoted_strings(stmt: &str) -> Vec<String> {
    let bytes = stmt.as_bytes();
    let mut results = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if matches!(bytes[i], b'"' | b'\'' | b'`') {
            let quote = bytes[i];
            let start = i + 1;
            i = start;
            while i < bytes.len() && bytes[i] != quote {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if i < bytes.len() {
                let value = stmt[start..i].trim();
                if !value.is_empty() {
                    results.push(value.to_string());
                }
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    results
}

fn extract_angle_directive_target(stmt: &str) -> Option<String> {
    if !stmt.starts_with('#') {
        return None;
    }
    let open = stmt.find('<')?;
    let rest = &stmt[open + 1..];
    let close = rest.find('>')?;
    let target = rest[..close].trim();
    (!target.is_empty()).then(|| target.to_string())
}

fn extract_from_import_targets(stmt: &str, out: &mut Vec<String>) -> bool {
    // @sace-calls strip_keyword
    // @sace-calls strip_alias
    let Some(rest) = strip_keyword(stmt, "from") else {
        return false;
    };
    let mut split = rest.splitn(2, char::is_whitespace);
    let Some(base) = split.next().map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let Some(tail) = split.next().map(str::trim_start) else {
        return false;
    };
    let Some(items_raw) = strip_keyword(tail, "import") else {
        return false;
    };
    let items_inner = items_raw
        .trim()
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .unwrap_or(items_raw);
    let mut emitted = false;
    for raw_item in items_inner.split(',') {
        let item = strip_alias(raw_item.trim());
        if item.is_empty() {
            continue;
        }
        if item == "*" {
            out.push(base.to_string());
        } else if base.ends_with('.') {
            out.push(format!("{base}{item}"));
        } else {
            out.push(format!("{base}.{item}"));
        }
        emitted = true;
    }
    if !emitted {
        out.push(base.to_string());
    }
    true
}

fn strip_leading_import_keywords(stmt: &str) -> &str {
    // @sace-calls strip_leading_paren_group
    let mut rest = stmt.trim();
    if let Some(after_pub) = strip_keyword(rest, "pub") {
        rest = strip_leading_paren_group(after_pub);
    } else if let Some(after_export) = strip_keyword(rest, "export") {
        rest = after_export;
    } else if let Some(after_global) = strip_keyword(rest, "global") {
        rest = after_global;
    }

    if let Some(after_use) = strip_keyword(rest, "use") {
        let after_mod = strip_keyword(after_use, "function")
            .or_else(|| strip_keyword(after_use, "const"))
            .unwrap_or(after_use);
        return after_mod.trim();
    }
    if let Some(after_extern) = strip_keyword(rest, "extern")
        && let Some(after_crate) = strip_keyword(after_extern, "crate")
    {
        return after_crate.trim();
    }
    if let Some(after_import) = strip_keyword(rest, "import") {
        let after_mod = strip_keyword(after_import, "static")
            .or_else(|| strip_keyword(after_import, "type"))
            .unwrap_or(after_import);
        return after_mod.trim();
    }
    if let Some(after_using) = strip_keyword(rest, "using") {
        let after_mod = strip_keyword(after_using, "static").unwrap_or(after_using);
        if let Some((lhs, rhs)) = after_mod.split_once('=')
            && !lhs.contains('{')
        {
            return rhs.trim();
        }
        return after_mod.trim();
    }
    stmt.trim()
}

fn strip_keyword<'a>(input: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = input.strip_prefix(keyword)?;
    let first = *rest.as_bytes().first()?;
    if first.is_ascii_whitespace() || first == b'(' {
        Some(rest.trim_start())
    } else {
        None
    }
}

fn strip_leading_paren_group(input: &str) -> &str {
    let trimmed = input.trim_start();
    if !trimmed.starts_with('(') {
        return trimmed;
    }
    let mut depth = 0usize;
    for (idx, ch) in trimmed.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return trimmed[idx + 1..].trim_start();
                }
            }
            _ => {}
        }
    }
    trimmed
}

fn expand_braced_paths(expr: &str, depth: usize, out: &mut Vec<String>) {
    // @sace-calls split_top_level_commas
    // @sace-calls find_outer_braces
    for raw_item in split_top_level_commas(expr) {
        let item = strip_alias(raw_item.trim()).trim_end_matches(';').trim();
        if item.is_empty() {
            continue;
        }
        if depth < MAX_BRACE_DEPTH
            && let Some((open, close)) = find_outer_braces(item)
        {
            let prefix = item[..open].trim();
            let inner = &item[open + 1..close];
            let mut children = Vec::new();
            expand_braced_paths(inner, depth + 1, &mut children);
            for child in children {
                if child == "self" {
                    let trimmed = prefix.trim_end_matches([':', '/', '\\', '.']);
                    if !trimmed.is_empty() {
                        out.push(trimmed.to_string());
                    }
                } else if prefix.is_empty() {
                    out.push(child);
                } else {
                    out.push(format!("{prefix}{child}"));
                }
            }
            continue;
        }
        out.push(item.to_string());
    }
}

fn split_top_level_commas(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (idx, ch) in input.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&input[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start < input.len() {
        parts.push(&input[start..]);
    }
    parts
}

fn find_outer_braces(input: &str) -> Option<(usize, usize)> {
    let open = input.find('{')?;
    let mut depth = 0usize;
    for (idx, ch) in input[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some((open, open + idx));
                }
            }
            _ => {}
        }
    }
    None
}

fn strip_alias(item: &str) -> &str {
    let bytes = item.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => depth += 1,
            b'}' => depth = depth.saturating_sub(1),
            _ if depth == 0 && bytes[i].is_ascii_whitespace() => {
                let rest = item[i..].trim_start();
                if let Some(after_as) = rest.strip_prefix("as")
                    && after_as.starts_with(char::is_whitespace)
                {
                    return item[..i].trim_end();
                }
            }
            _ => {}
        }
        i += 1;
    }
    item
}

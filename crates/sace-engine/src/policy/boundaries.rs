//! Language-agnostic architectural boundary matching and import target extraction.

use super::evaluation::{
    PolicyEdit, any_glob, normalize_policy_path, policy_glob_matches, violation,
};
use sace_model::{EdgeKind, PolicyViolation, RepoPolicy};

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
    let raw = raw.trim();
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
                push_non_empty(&mut segments, &raw[start..=i]);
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
    let trimmed = part.trim();
    if !trimmed.is_empty() {
        segments.push(trimmed);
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
    let target = target.trim();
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
            match part.trim() {
                "" | "." => {}
                ".." => {
                    parts.pop()?;
                }
                trimmed => parts.push(trimmed),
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
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed);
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
    let mut out = Vec::new();
    for seg in raw.replace("::", "/").replace('\\', "/").split('/') {
        let s: String = seg
            .trim()
            .split('.')
            .map(str::trim)
            .collect::<Vec<_>>()
            .join(".");
        if !s.is_empty() {
            out.push(s);
        }
    }
    out.join("/")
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
    let mut depth = 1usize;
    let mut first_close = None;
    while i + 1 < bytes.len() {
        if bytes[i] == b'/' && bytes[i + 1] == b'*' {
            depth += 1;
            i += 2;
            continue;
        }
        if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            depth -= 1;
            i += 2;
            if first_close.is_none() {
                first_close = Some(i);
            }
            if depth == 0 {
                return i;
            }
            continue;
        }
        i += 1;
    }
    first_close.unwrap_or(bytes.len())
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
    // @sace-calls scan_quoted_strings
    // @sace-calls strip_keyword
    // @sace-calls find_keyword_boundary
    // @sace-calls extract_unquoted_targets
    let (quoted, pure_quoted_import, unquoted) = scan_quoted_strings(stmt);
    if !quoted.is_empty() {
        out.extend(quoted);
        if pure_quoted_import {
            return;
        }
        let trimmed = unquoted.trim();
        if !trimmed.is_empty() {
            let candidate = if [
                "use", "using", "import", "from", "pub", "export", "global", "extern",
            ]
            .into_iter()
            .any(|kw| strip_keyword(trimmed, kw).is_some())
            {
                trimmed
            } else {
                ["use", "from", "import", "using", "extern"]
                    .into_iter()
                    .find_map(|kw| {
                        find_keyword_boundary(trimmed, kw, true).map(|(s, _)| &trimmed[s..])
                    })
                    .unwrap_or(trimmed)
            };
            extract_unquoted_targets(candidate, out);
        }
        return;
    }
    extract_unquoted_targets(stmt, out);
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
    // @sace-calls find_keyword_boundary
    // @sace-calls strip_alias
    let Some(rest) = strip_keyword(stmt, "from") else {
        return false;
    };
    let Some((import_start, import_end)) = find_keyword_boundary(rest, "import", false) else {
        return false;
    };
    let base: String = rest[..import_start].split_whitespace().collect();
    if base.is_empty() {
        return false;
    }
    let items_raw = rest[import_end..].trim_start();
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
            out.push(base.clone());
        } else if base.ends_with('.') {
            out.push(format!("{base}{item}"));
        } else {
            out.push(format!("{base}.{item}"));
        }
        emitted = true;
    }
    if !emitted {
        out.push(base);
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

fn expand_braced_paths(expr: &str, out: &mut Vec<String>) {
    // @sace-calls push_expanded_leaf
    let mut running_prefix = String::new();
    let mut prefix_lens: Vec<usize> = Vec::new();
    let mut current = String::new();

    for ch in expr.chars() {
        match ch {
            '{' => {
                prefix_lens.push(running_prefix.len());
                let seg = current.trim();
                if !seg.is_empty() {
                    running_prefix.push_str(seg);
                }
                current.clear();
            }
            ',' => {
                push_expanded_leaf(&running_prefix, &current, out);
                current.clear();
            }
            '}' => {
                push_expanded_leaf(&running_prefix, &current, out);
                current.clear();
                if let Some(prev_len) = prefix_lens.pop() {
                    running_prefix.truncate(prev_len);
                }
            }
            _ => current.push(ch),
        }
    }
    push_expanded_leaf(&running_prefix, &current, out);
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

fn find_keyword_boundary(
    input: &str,
    keyword: &str,
    allow_punct_before: bool,
) -> Option<(usize, usize)> {
    let (bytes, kw) = (input.as_bytes(), keyword.as_bytes());
    for i in 0..=bytes.len().saturating_sub(kw.len()) {
        let prev_ok = i == 0
            || bytes[i - 1].is_ascii_whitespace()
            || (allow_punct_before && matches!(bytes[i - 1], b')' | b']' | b'}' | b'/'));
        let next_ok =
            matches!(bytes.get(i + kw.len()), Some(&b) if b.is_ascii_whitespace() || b == b'(');
        if prev_ok && next_ok && &bytes[i..i + kw.len()] == kw {
            return Some((i, i + kw.len()));
        }
    }
    None
}

fn push_expanded_leaf(prefix: &str, raw_leaf: &str, out: &mut Vec<String>) {
    // @sace-calls strip_alias
    let item = strip_alias(raw_leaf.trim()).trim_end_matches(';').trim();
    if item.is_empty() {
        return;
    }
    if item == "self" {
        let trimmed = prefix.trim_end_matches(|c: char| {
            matches!(c, ':' | '/' | '\\' | '.') || c.is_ascii_whitespace()
        });
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
    } else if prefix.is_empty() {
        out.push(item.to_string());
    } else {
        out.push(format!("{prefix}{item}"));
    }
}

fn scan_quoted_strings(stmt: &str) -> (Vec<String>, bool, String) {
    // @sace-calls strip_keyword
    let bytes = stmt.as_bytes();
    let (mut quoted, mut unquoted) = (Vec::new(), String::with_capacity(stmt.len()));
    let (mut copy_start, mut first_quote, mut last_quote_end, mut i) = (0, None, None, 0);
    while i < bytes.len() {
        if matches!(bytes[i], b'"' | b'\'' | b'`') {
            first_quote.get_or_insert(i);
            unquoted.push_str(&stmt[copy_start..i]);
            unquoted.push(' ');
            let quote = bytes[i];
            let start = i + 1;
            i = start;
            while i < bytes.len() && bytes[i] != quote {
                i += 1 + usize::from(bytes[i] == b'\\' && i + 1 < bytes.len());
            }
            if i < bytes.len() {
                let value = stmt[start..i].trim();
                if !value.is_empty() {
                    quoted.push(value.to_string());
                }
                i += 1;
                last_quote_end = Some(i);
            }
            copy_start = i;
        } else {
            i += 1;
        }
    }
    unquoted.push_str(&stmt[copy_start..]);
    let pure_quoted_import = first_quote
        .zip(last_quote_end)
        .is_some_and(|(first, last_end)| {
            let (before, after) = (stmt[..first].trim(), stmt[last_end..].trim());
            after
                .bytes()
                .all(|b| b.is_ascii_whitespace() || matches!(b, b')' | b'}' | b';' | b','))
                && ["use", "using", "from"]
                    .iter()
                    .all(|kw| strip_keyword(before, kw).is_none())
                && strip_keyword(before, "extern")
                    .and_then(|r| strip_keyword(r, "crate"))
                    .is_none()
        });
    (quoted, pure_quoted_import, unquoted)
}

fn extract_unquoted_targets(stmt: &str, out: &mut Vec<String>) {
    // @sace-calls extract_angle_directive_target
    // @sace-calls extract_from_import_targets
    // @sace-calls strip_leading_import_keywords
    // @sace-calls expand_braced_paths
    if let Some(angled) = extract_angle_directive_target(stmt) {
        out.push(angled);
        return;
    }
    if extract_from_import_targets(stmt, out) {
        return;
    }
    let expr = strip_leading_import_keywords(stmt);
    if !expr.is_empty() {
        expand_braced_paths(expr, out);
    }
}

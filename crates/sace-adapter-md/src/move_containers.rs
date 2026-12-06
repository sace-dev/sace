//! Markdown bulk file moves (`plan_move_containers`).
//!
//! Validates requested moves fail-closed, expands directory prefixes, and rewrites relative
//! Markdown links (inline links, images, angle-bracket destinations, and reference link
//! definitions) across moved documents (outgoing links) and unmoved Markdown documents (incoming
//! links), while leaving external URLs, same-file `#anchor` links, inline code spans, and fenced
//! code blocks untouched.

use crate::links::{self, Target};
use crate::model::{LANGUAGE, is_markdown_path, members};
use crate::parse::{FenceTracker, PartKind, strip_eol};
use sace_engine::{
    ContainerMoveRequest, ContainerRename, FileRewrite, MovePlan, SymbolRewrite,
    validate_container_path,
};
use sace_model::{Container, Snapshot};
use std::collections::{BTreeMap, BTreeSet};

fn normalize_move_path(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(['\\', '\0']) {
        return Err(format!("invalid Markdown move path `{raw}`"));
    }
    if trimmed.starts_with('/') || trimmed.as_bytes().get(1) == Some(&b':') {
        return Err(format!("invalid Markdown move path `{raw}`: absolute path"));
    }
    let stripped = trimmed.strip_prefix("./").unwrap_or(trimmed);
    let stripped = stripped.strip_suffix('/').unwrap_or(stripped);
    validate_container_path(stripped)
        .map_err(|e| format!("invalid Markdown move path `{raw}`: {e}"))?;
    Ok(stripped.to_string())
}

fn expand_moves(
    snapshot: &Snapshot,
    moves: &[ContainerMoveRequest],
) -> Result<BTreeMap<String, String>, String> {
    if moves.is_empty() {
        return Err("plan_move_containers: `moves` is empty".into());
    }
    let all_containers: BTreeMap<&str, &Container> = snapshot
        .containers
        .values()
        .map(|c| (c.path_meta.as_str(), c))
        .collect();

    let mut renames: BTreeMap<String, String> = BTreeMap::new();
    let mut destinations: BTreeSet<String> = BTreeSet::new();

    for req in moves {
        let from = normalize_move_path(&req.from_path)?;
        let to = normalize_move_path(&req.to_path)?;
        let expanded: Vec<(String, String)> = if let Some(ctr) = all_containers.get(from.as_str()) {
            if ctr.language != LANGUAGE {
                return Err(format!(
                    "cannot move non-markdown container `{from}` (language `{}`) with markdown adapter",
                    ctr.language
                ));
            }
            vec![(from, to)]
        } else {
            let prefix = format!("{from}/");
            let mut matched = Vec::new();
            for (path, ctr) in all_containers
                .range(prefix.as_str()..)
                .take_while(|(path, _)| path.starts_with(&prefix))
            {
                if ctr.language != LANGUAGE {
                    return Err(format!(
                        "cannot move non-markdown container `{path}` (language `{}`) under `{from}`",
                        ctr.language
                    ));
                }
                if let Some(tail) = path.strip_prefix(&prefix) {
                    matched.push(((*path).to_string(), format!("{to}/{tail}")));
                }
            }
            if matched.is_empty() {
                return Err(format!("no Markdown container at or under `{from}`"));
            }
            matched
        };

        for (old, new) in expanded {
            if !is_markdown_path(&old) || !is_markdown_path(&new) {
                return Err(format!(
                    "Markdown moves require .md or .mdc files: `{old}` -> `{new}`"
                ));
            }
            validate_container_path(&new)
                .map_err(|e| format!("invalid Markdown move destination `{new}`: {e}"))?;
            if old == new {
                return Err(format!(
                    "cannot move Markdown container `{old}` onto itself"
                ));
            }
            if all_containers.contains_key(new.as_str()) {
                return Err(format!(
                    "`{old}` -> `{new}`: a container already exists at the target path"
                ));
            }
            if !destinations.insert(new.clone()) {
                return Err(format!("duplicate move destination `{new}`"));
            }
            if renames.insert(old.clone(), new).is_some() {
                return Err(format!("Markdown container `{old}` is moved twice"));
            }
        }
    }

    validate_no_prefix_collisions(&all_containers, &renames)?;
    Ok(renames)
}

/// Whether `s` is a single well-formed Markdown link title (`"..."`, `'...'`, or `(...)`).
fn is_valid_link_title(s: &str) -> bool {
    let bytes = s.as_bytes();
    let Some(&open) = bytes.first() else {
        return false;
    };
    let close = match open {
        b'"' => b'"',
        b'\'' => b'\'',
        b'(' => b')',
        _ => return false,
    };
    let mut i = 1usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if open == b'(' && bytes[i] == b'(' {
            return false;
        }
        if bytes[i] == close {
            return i + 1 == bytes.len();
        }
        i += 1;
    }
    false
}

/// Parse a single-line `CommonMark` link reference definition:
/// `^ {0,3}[label]:[ \t]*(<dest>|dest)([ \t]+title)?[ \t]*$`
/// Returns the byte range of the destination token (including `<` and `>` if bracketed).
fn parse_ref_link_def(line: &str) -> Option<(usize, usize)> {
    let content = strip_eol(line);
    let bytes = content.as_bytes();
    let spaces = bytes.iter().take_while(|b| **b == b' ').count();
    if spaces > 3 || bytes.get(spaces) != Some(&b'[') {
        return None;
    }

    let mut pos = spaces + 1;
    let mut has_non_ws = false;
    while pos < bytes.len() {
        match bytes[pos] {
            b'\\' => {
                pos += 2;
                has_non_ws = true;
            }
            b'[' => return None,
            b']' => break,
            b => {
                if !b.is_ascii_whitespace() {
                    has_non_ws = true;
                }
                pos += 1;
            }
        }
    }
    if !has_non_ws || bytes.get(pos) != Some(&b']') || bytes.get(pos + 1) != Some(&b':') {
        return None;
    }
    pos += 2;
    while matches!(bytes.get(pos), Some(b' ' | b'\t')) {
        pos += 1;
    }
    if pos >= bytes.len() {
        return None;
    }

    let (dest_start, dest_end) = if bytes[pos] == b'<' {
        let start = pos;
        pos += 1;
        while pos < bytes.len() && bytes[pos] != b'>' {
            if bytes[pos] == b'\\' {
                pos += 1;
            } else if bytes[pos] == b'<' {
                return None;
            }
            pos += 1;
        }
        if bytes.get(pos) != Some(&b'>') {
            return None;
        }
        pos += 1;
        (start, pos)
    } else {
        let start = pos;
        let mut parens = 0usize;
        while pos < bytes.len() {
            match bytes[pos] {
                b'\\' => pos += 1,
                b'(' => parens += 1,
                b')' if parens > 0 => parens -= 1,
                b if b.is_ascii_whitespace() => break,
                _ => {}
            }
            pos += 1;
        }
        if pos == start {
            return None;
        }
        (start, pos)
    };

    let trailing = &content[dest_end..];
    let trimmed_tail = trailing.trim();
    if trimmed_tail.is_empty() {
        return Some((dest_start, dest_end));
    }
    if !trailing.starts_with([' ', '\t']) {
        return None;
    }
    is_valid_link_title(trimmed_tail).then_some((dest_start, dest_end))
}

fn backtick_run(chars: &[(usize, char)], at: usize) -> usize {
    chars[at..].iter().take_while(|(_, c)| *c == '`').count()
}

fn code_span_end(chars: &[(usize, char)], at: usize, n: usize) -> Option<usize> {
    let mut k = at + n;
    while k < chars.len() {
        if chars[k].1 == '`' {
            let run = backtick_run(chars, k);
            if run == n {
                return Some(k + run);
            }
            k += run;
        } else {
            k += 1;
        }
    }
    None
}

/// Parse `[label](dest "title")` starting at `open`:
/// returns `(label_end_idx, dest_start_byte, dest_end_byte, index_after_close_paren)`.
fn parse_inline_link(
    chars: &[(usize, char)],
    line_len: usize,
    open: usize,
) -> Option<(usize, usize, usize, usize)> {
    let mut depth = 0usize;
    let mut k = open;
    let mut label_end = None;
    while k < chars.len() {
        match chars[k].1 {
            '\\' => k += 1,
            '`' => {
                let n = backtick_run(chars, k);
                if let Some(end) = code_span_end(chars, k, n) {
                    k = end;
                    continue;
                }
                k += n;
                continue;
            }
            '[' => depth += 1,
            ']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    label_end = Some(k);
                    break;
                }
            }
            _ => {}
        }
        k += 1;
    }
    let label_end = label_end?;
    if chars.get(label_end + 1).map(|(_, c)| *c) != Some('(') {
        return None;
    }

    let mut j = label_end + 2;
    while chars.get(j).is_some_and(|(_, c)| *c == ' ' || *c == '\t') {
        j += 1;
    }
    let (dest_start, dest_end) = if chars.get(j).map(|(_, c)| *c) == Some('<') {
        let start_byte = chars[j].0;
        let mut close_idx = j + 1;
        while close_idx < chars.len() && chars[close_idx].1 != '>' {
            if chars[close_idx].1 == '\\' {
                close_idx += 1;
            } else if chars[close_idx].1 == '<' {
                return None;
            }
            close_idx += 1;
        }
        if close_idx >= chars.len() {
            return None;
        }
        let end_byte = chars[close_idx].0 + 1;
        j = close_idx + 1;
        (start_byte, end_byte)
    } else {
        let start_byte = chars.get(j).map_or(line_len, |(b, _)| *b);
        let mut parens = 0usize;
        while j < chars.len() {
            match chars[j].1 {
                '\\' => j += 1,
                '(' => parens += 1,
                ')' if parens == 0 => break,
                ')' => parens -= 1,
                c if c.is_whitespace() => break,
                _ => {}
            }
            j += 1;
        }
        let end_byte = chars.get(j).map_or(line_len, |(b, _)| *b);
        (start_byte, end_byte)
    };

    // Optional title, then `)`.
    while j < chars.len() && chars[j].1 != ')' {
        let q = chars[j].1;
        if q == '"' || q == '\'' {
            j += 1;
            while j < chars.len() && chars[j].1 != q {
                if chars[j].1 == '\\' {
                    j += 1;
                }
                j += 1;
            }
        }
        j += 1;
    }
    if j >= chars.len() {
        return None;
    }
    Some((label_end, dest_start, dest_end, j + 1))
}

fn scan_inline_spans(chars: &[(usize, char)], line_len: usize, spans: &mut Vec<(usize, usize)>) {
    let mut i = 0;
    while i < chars.len() {
        match chars[i].1 {
            '\\' => i += 2,
            '`' => {
                let n = backtick_run(chars, i);
                if let Some(end) = code_span_end(chars, i, n) {
                    i = end;
                } else {
                    i += n;
                }
            }
            '[' => {
                if let Some((label_end, dest_start, dest_end, after)) =
                    parse_inline_link(chars, line_len, i)
                {
                    scan_inline_spans(&chars[i + 1..label_end], line_len, spans);
                    if dest_start < dest_end {
                        spans.push((dest_start, dest_end));
                    }
                    i = after;
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
}

/// Collect byte ranges of inline link / image destinations on `line`, skipping inline code spans
/// and handling nested links inside labels (`[![badge](img.svg)](doc.md)`). Returned spans are
/// non-overlapping and in strictly ascending byte order.
fn collect_inline_dest_spans(line: &str) -> Vec<(usize, usize)> {
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let mut spans = Vec::new();
    scan_inline_spans(&chars, line.len(), &mut spans);
    spans
}

/// Split `dest` at the first `?` or `#`, preserving the exact query/fragment suffix verbatim.
fn split_path_and_suffix(dest: &str) -> (&str, &str) {
    match dest.find(['?', '#']) {
        Some(idx) => (&dest[..idx], &dest[idx..]),
        None => (dest, ""),
    }
}

fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// Compute a clean relative path from directory `from_dir` to repo-relative `to_path`.
fn relative_path(from_dir: &str, to_path: &str) -> String {
    let from_parts: Vec<&str> = from_dir.split('/').filter(|p| !p.is_empty()).collect();
    let to_parts: Vec<&str> = to_path.split('/').filter(|p| !p.is_empty()).collect();
    let shared = from_parts
        .iter()
        .zip(&to_parts)
        .take_while(|(a, b)| a == b)
        .count();
    let mut out: Vec<&str> = Vec::with_capacity(
        from_parts.len().saturating_sub(shared) + to_parts.len().saturating_sub(shared),
    );
    out.extend(std::iter::repeat_n(
        "..",
        from_parts.len().saturating_sub(shared),
    ));
    out.extend_from_slice(&to_parts[shared..]);
    if out.is_empty() {
        ".".to_string()
    } else {
        out.join("/")
    }
}

/// If every known container under `dir/` was moved under one consistent new directory prefix,
/// return that new directory path.
fn moved_directory_target(
    dir: &str,
    renames: &BTreeMap<String, String>,
    known_paths: &BTreeSet<&str>,
) -> Option<String> {
    if dir.is_empty() {
        return None;
    }
    let prefix = format!("{dir}/");
    let mut common: Option<String> = None;
    for path in known_paths
        .range(prefix.as_str()..)
        .take_while(|p| p.starts_with(&prefix))
    {
        let tail = path.strip_prefix(&prefix)?;
        let new_path = renames.get(*path)?;
        let suffix = format!("/{tail}");
        let mapped_dir = new_path.strip_suffix(&suffix)?;
        match &common {
            None => common = Some(mapped_dir.to_string()),
            Some(prev) if prev == mapped_dir => {}
            Some(_) => return None,
        }
    }
    common.filter(|mapped| mapped != dir)
}

fn encode_link_path(path: &str, bracketed: bool) -> String {
    let mut out = String::with_capacity(path.len());
    for ch in path.chars() {
        match ch {
            ' ' if !bracketed => out.push_str("%20"),
            '\t' if !bracketed => out.push_str("%09"),
            '#' => out.push_str("%23"),
            '?' => out.push_str("%3F"),
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            other => out.push(other),
        }
    }
    out
}

fn rewrite_destination(
    raw_dest: &str,
    old_src: &str,
    new_src: &str,
    renames: &BTreeMap<String, String>,
    known_paths: &BTreeSet<&str>,
) -> Option<String> {
    let (is_bracketed, inner) =
        if let Some(inner) = raw_dest.strip_prefix('<').and_then(|s| s.strip_suffix('>')) {
            (true, inner)
        } else {
            (false, raw_dest)
        };
    let trimmed = inner.trim();
    let Target::Path {
        path: resolved_old,
        is_dir,
        ..
    } = links::classify(trimmed, old_src)
    else {
        return None;
    };
    if resolved_old == ".." || resolved_old.starts_with("../") {
        return None;
    }
    let (path_part, suffix) = split_path_and_suffix(trimmed);
    if path_part.is_empty() {
        return None;
    }

    let is_root_relative = path_part.starts_with('/');
    let had_dot_slash = path_part.starts_with("./");
    let old_dir = parent_dir(old_src);
    let new_dir = parent_dir(new_src);

    let (target_moved, resolved_new) = if is_dir {
        match moved_directory_target(&resolved_old, renames, known_paths) {
            Some(moved_dir) => (true, moved_dir),
            None => (false, resolved_old.clone()),
        }
    } else if let Some(moved) = renames.get(&resolved_old) {
        (true, moved.clone())
    } else {
        (false, resolved_old.clone())
    };

    if !target_moved && (is_root_relative || old_dir == new_dir) {
        return None;
    }
    // Preserve template placeholders like `[label](<url>)` or `[label](<path>)`.
    if is_bracketed
        && !target_moved
        && !known_paths.contains(resolved_old.as_str())
        && !path_part.contains(['/', '.'])
    {
        return None;
    }

    let new_path = if is_root_relative {
        let mut p = format!("/{resolved_new}");
        if is_dir && !p.ends_with('/') {
            p.push('/');
        }
        p
    } else {
        let mut rel = relative_path(new_dir, &resolved_new);
        if is_dir && !rel.ends_with('/') {
            rel.push('/');
        }
        if had_dot_slash && !rel.starts_with("../") && !rel.starts_with("./") && rel != "." {
            rel = format!("./{rel}");
        }
        rel
    };

    let encoded = encode_link_path(&new_path, is_bracketed);
    let rebuilt = if is_bracketed {
        format!("<{encoded}{suffix}>")
    } else {
        format!("{encoded}{suffix}")
    };
    (rebuilt != raw_dest).then_some(rebuilt)
}

/// Rewrite all relative Markdown links inside `body` (outside fenced code blocks and inline code
/// spans). Returns `Some(new_body)` only when at least one link changed.
fn rewrite_body(
    body: &str,
    old_src: &str,
    new_src: &str,
    renames: &BTreeMap<String, String>,
    known_paths: &BTreeSet<&str>,
) -> Option<String> {
    let mut fences = FenceTracker::default();
    let mut out = String::with_capacity(body.len());
    let mut changed = false;

    for line in body.split_inclusive('\n') {
        if fences.step(line) {
            out.push_str(line);
            continue;
        }
        if let Some((start, end)) = parse_ref_link_def(line) {
            if let Some(rewritten) =
                rewrite_destination(&line[start..end], old_src, new_src, renames, known_paths)
            {
                out.push_str(&line[..start]);
                out.push_str(&rewritten);
                out.push_str(&line[end..]);
                changed = true;
            } else {
                out.push_str(line);
            }
            continue;
        }

        let spans = collect_inline_dest_spans(line);
        if spans.is_empty() {
            out.push_str(line);
            continue;
        }
        let mut cursor = 0usize;
        for (start, end) in spans {
            if let Some(rewritten) =
                rewrite_destination(&line[start..end], old_src, new_src, renames, known_paths)
            {
                out.push_str(&line[cursor..start]);
                out.push_str(&rewritten);
                cursor = end;
                changed = true;
            }
        }
        out.push_str(&line[cursor..]);
    }

    changed.then_some(out)
}

/// Plan atomic Markdown container moves and relative link rewrites over `snapshot`.
pub(crate) fn plan(
    snapshot: &Snapshot,
    moves: &[ContainerMoveRequest],
) -> Result<MovePlan, String> {
    let renames = expand_moves(snapshot, moves)?;
    let known_paths: BTreeSet<&str> = snapshot
        .containers
        .values()
        .map(|c| c.path_meta.as_str())
        .collect();

    let mut plan = MovePlan::default();
    for ctr in snapshot.containers.values() {
        if ctr.language != LANGUAGE {
            continue;
        }
        let old_src = ctr.path_meta.as_str();
        let new_src = renames.get(old_src).map_or(old_src, String::as_str);
        let mut symbol_rewrites = Vec::new();
        for sv in members(snapshot, &ctr.container_id) {
            if sv.kind == PartKind::Frontmatter.as_str() {
                continue;
            }
            if let Some(body) = rewrite_body(&sv.body, old_src, new_src, &renames, &known_paths) {
                symbol_rewrites.push(SymbolRewrite {
                    symbol_id: sv.symbol_id.clone(),
                    body,
                });
            }
        }
        if let Some(dest) = renames.get(old_src) {
            plan.container_renames.push(ContainerRename {
                from_path: old_src.to_string(),
                to_path: dest.clone(),
                external_imports: None,
                symbol_rewrites,
            });
        } else if !symbol_rewrites.is_empty() {
            plan.file_rewrites.push(FileRewrite {
                path: old_src.to_string(),
                external_imports: None,
                symbol_rewrites,
            });
        }
    }

    plan.container_renames
        .sort_by(|a, b| a.from_path.cmp(&b.from_path));
    plan.file_rewrites.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(plan)
}

fn validate_no_prefix_collisions(
    all_containers: &BTreeMap<&str, &Container>,
    renames: &BTreeMap<String, String>,
) -> Result<(), String> {
    let mut final_paths: BTreeSet<&str> = all_containers
        .keys()
        .copied()
        .filter(|path| !renames.contains_key(*path))
        .collect();
    final_paths.extend(renames.values().map(String::as_str));
    for &path in &final_paths {
        let mut cursor = path;
        while let Some((parent, _)) = cursor.rsplit_once('/') {
            if final_paths.contains(parent) {
                return Err(format!(
                    "plan_move_containers: path `{path}` collides with container `{parent}`"
                ));
            }
            cursor = parent;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MarkdownAdapter;

    fn snap_from(files: &[(&str, &str)]) -> Snapshot {
        let mut snap = Snapshot::default();
        for (path, text) in files {
            let slug = sace_model::sha256_hex(path.as_bytes());
            let (ctr, syms) = MarkdownAdapter::build_file(path, text, &slug);
            for sv in syms {
                snap.symbols.insert(sv.symbol_id.clone(), sv);
            }
            snap.containers.insert(ctr.container_id.clone(), ctr);
        }
        snap.compute_id();
        snap
    }

    #[test]
    fn rewrites_inline_angle_bracket_reference_and_nested_links() {
        let renames = BTreeMap::from([
            ("docs/guide.md".into(), "docs/guides/guide.md".into()),
            ("docs/my notes.md".into(), "docs/archive/my notes.md".into()),
        ]);
        let known = BTreeSet::from(["docs/index.md", "docs/guide.md", "docs/my notes.md"]);
        let body = "# Index\n\
See [guide](./guide.md#install \"Install\") and [notes](<./my notes.md#Top> 'Top').\n\
Badge: [![ci](../assets/ci.svg)](./guide.md#ci)\n\
[g]: ./guide.md#install \"Ref Title\"\n\
[n]: <./my notes.md#Top>\n\
[ext]: https://example.com/guide.md\n\
[Note]: see [guide](./guide.md) in prose.\n\
```md\n[in-fence](./guide.md)\n[g]: ./guide.md\n```\n\
Code `[in-code](./guide.md)`, [top](#index), [mail](mailto:a@b.com).\n";
        let got = rewrite_body(body, "docs/index.md", "docs/index.md", &renames, &known).unwrap();
        for expected in [
            "[guide](./guides/guide.md#install \"Install\")",
            "[notes](<./archive/my notes.md#Top> 'Top')",
            "[![ci](../assets/ci.svg)](./guides/guide.md#ci)",
            "[g]: ./guides/guide.md#install \"Ref Title\"",
            "[n]: <./archive/my notes.md#Top>",
            "[ext]: https://example.com/guide.md",
            "[Note]: see [guide](./guides/guide.md) in prose.",
            "[in-fence](./guide.md)",
            "`[in-code](./guide.md)`",
            "[top](#index)",
            "[mail](mailto:a@b.com)",
        ] {
            assert!(got.contains(expected), "missing `{expected}` in:\n{got}");
        }
    }

    #[test]
    fn rewrites_outgoing_links_in_moved_doc_and_preserves_root_and_placeholders() {
        let renames = BTreeMap::from([("docs/guide.md".into(), "docs/guides/guide.md".into())]);
        let known = BTreeSet::from(["docs/guide.md", "README.md"]);
        let body = "# Guide\n\n\
Read [README](../README.md#overview \"Home\"), ![arch](img/arch.png), \
[root](/crates/lib.rs), [tpl](<url>), [same](#guide), [ext](https://example.org/x).\n";
        let got = rewrite_body(
            body,
            "docs/guide.md",
            "docs/guides/guide.md",
            &renames,
            &known,
        )
        .unwrap();
        for expected in [
            "[README](../../README.md#overview \"Home\")",
            "![arch](../img/arch.png)",
            "[root](/crates/lib.rs)",
            "[tpl](<url>)",
            "[same](#guide)",
            "[ext](https://example.org/x)",
        ] {
            assert!(got.contains(expected), "missing `{expected}` in:\n{got}");
        }
    }

    #[test]
    fn rejects_invalid_paths_collisions_and_non_markdown() {
        let mut snap = snap_from(&[("docs/a.md", "# A\n"), ("docs/b.md", "# B\n")]);
        snap.containers.insert(
            "ctr_rs".into(),
            Container::new("ctr_rs", "rust", "module", "src/lib.rs", false),
        );
        assert!(plan(&snap, &[]).unwrap_err().contains("empty"));
        for bad_to in [
            "../evil.md",
            "docs/../../evil.md",
            "/abs/a.md",
            "docs\\a.md",
            "docs/a.txt",
            "docs/b.md",
            "docs/a.md",
        ] {
            let req = [ContainerMoveRequest {
                from_path: "docs/a.md".into(),
                to_path: bad_to.into(),
            }];
            assert!(plan(&snap, &req).is_err(), "expected error for `{bad_to}`");
        }
        let dup = [
            ContainerMoveRequest {
                from_path: "docs/a.md".into(),
                to_path: "docs/same.md".into(),
            },
            ContainerMoveRequest {
                from_path: "docs/b.md".into(),
                to_path: "docs/same.md".into(),
            },
        ];
        assert!(plan(&snap, &dup).unwrap_err().contains("duplicate"));
        let non_md = [ContainerMoveRequest {
            from_path: "src/lib.rs".into(),
            to_path: "src/other.md".into(),
        }];
        assert!(plan(&snap, &non_md).unwrap_err().contains("non-markdown"));
    }
}

//! `grep_graph` header matches: container-level `use` / import / attribute lines
//! (`Container::external_imports`) that live in a file header rather than in any symbol body.

use super::grep::{GrepContext, GrepMatcher};
use sace_model::{Container, ContainerId};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Display name of a header hit, which has no `symbol_id`.
pub(super) const HEADER_HIT_NAME: &str = "<header>";

/// Live containers under the path prefix, in path order. With an open transaction, its staged
/// container creates, edits (headers, moves) and deletes are applied.
fn header_containers(scope: &GrepContext<'_>) -> Result<Vec<Container>, String> {
    let prefix = scope.path_prefix.unwrap_or_default();
    let mut by_id: BTreeMap<ContainerId, Container> = scope
        .store
        .list_containers_in_snapshot(scope.snap_id, prefix)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|c| (c.container_id.clone(), c))
        .collect();
    if let Some(tx) = scope.tx {
        by_id.extend(
            tx.container_writes
                .iter()
                .map(|(cid, ctr)| (cid.clone(), ctr.clone())),
        );
        by_id.retain(|cid, ctr| {
            !tx.deleted_containers.contains(cid) && ctr.path_meta.starts_with(prefix)
        });
    }
    let mut containers: Vec<Container> = by_id.into_values().collect();
    containers.sort_by(|a, b| a.path_meta.cmp(&b.path_meta));
    Ok(containers)
}

/// The container's projected file lines, or `None` when it cannot be projected.
fn projected_file_lines(scope: &GrepContext<'_>, ctr: &Container) -> Option<Vec<String>> {
    let members = crate::replace::live_members(scope.store, scope.snap_id, scope.tx, ctr).ok()?;
    let projected = crate::tx_reads::project_members(
        scope.store,
        scope.adapter,
        scope.snap_id,
        scope.tx,
        ctr,
        &members,
    )
    .ok()?;
    let text = projected.files.get(&ctr.path_meta)?;
    Some(text.lines().map(str::to_owned).collect())
}

/// One hit per container whose header has a line matching `matcher`: at most `limit` hits, in
/// path order. `lines[].line` counts header lines; `file_line` is the line in the projected file,
/// omitted when the container cannot be projected.
pub(super) fn header_hits(
    scope: &GrepContext<'_>,
    matcher: &GrepMatcher,
    limit: usize,
) -> Result<Vec<Value>, String> {
    // @sace-calls header_containers
    // @sace-calls projected_file_lines
    let mut hits = Vec::new();
    if limit == 0 {
        return Ok(hits);
    }
    for ctr in header_containers(scope)? {
        let header_lines: Vec<(usize, &str)> = ctr
            .external_imports
            .iter()
            .flat_map(|entry| entry.lines())
            .enumerate()
            .filter(|(_, line)| matcher.matches_line(line))
            .map(|(index, line)| (index + 1, line))
            .collect();
        if header_lines.is_empty() {
            continue;
        }
        let file = projected_file_lines(scope, &ctr);
        let mut search_from = 0usize;
        let mut lines = Vec::with_capacity(header_lines.len());
        let mut first_file_line = None;
        for (line, text) in header_lines {
            let mut entry = json!({ "line": line, "text": text });
            let found = file.as_ref().and_then(|file| {
                file.iter()
                    .skip(search_from)
                    .position(|candidate| candidate.trim_end() == text.trim_end())
                    .map(|offset| search_from + offset)
            });
            if let Some(index) = found {
                search_from = index + 1;
                entry["file_line"] = json!(index + 1);
                first_file_line.get_or_insert(index + 1);
            }
            lines.push(entry);
        }
        let mut hit = json!({
            "name": HEADER_HIT_NAME,
            "header": true,
            "container_id": ctr.container_id,
            "path": ctr.path_meta,
            "lines": lines,
        });
        if let Some(line) = first_file_line {
            hit["source_line"] = json!(line);
        }
        hits.push(hit);
        if hits.len() >= limit {
            break;
        }
    }
    Ok(hits)
}

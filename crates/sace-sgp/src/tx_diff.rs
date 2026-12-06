//! `diff_tx` (issue #61): a read-only unified diff of an OPEN transaction against its base.
//!
//! Per-symbol changes (created / modified / deleted, with the exact fields that changed) are
//! classified against `tx.base_snapshot_id`, never by mere membership in `tx.writes`: siblings
//! only re-ranked by a mid-container create and byte-identical writes are not reported. Every
//! touched container is projected at `tx.base` and at `tx.base + staged` and diffed per file,
//! so import / header edits and member creates / deletes show exactly as `git diff` would. The
//! transaction is never mutated.

use crate::{SgpServer, str_param, tx_param};
use sace_engine::{LanguageAdapter, MemberIndex, ObjectStore};
use sace_model::{Container, Snapshot, SymbolId, SymbolVersion};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// Line-level unified diff of `old` -> `new` in `diff -u` / `git diff` hunk format, labelled
/// `--- old_label` / `+++ new_label` (use `/dev/null` for a created or deleted side), with
/// `context` unchanged lines around each change. A side without a trailing newline gets the
/// standard `\ No newline at end of file` marker. Empty when the texts are equal.
///
/// Exact LCS on the region between the common prefix and suffix while it is at most 4M cells,
/// else that region is reported as one replacement (still a valid, applicable diff).
#[must_use]
pub fn unified_diff(
    old: &str,
    new: &str,
    old_label: &str,
    new_label: &str,
    context: usize,
) -> String {
    /// Largest LCS table (cells) before the middle region is diffed as one replacement.
    const MAX_LCS_CELLS: usize = 4_000_000;
    if old == new {
        return String::new();
    }
    let old_lines: Vec<&str> = old.split_inclusive('\n').collect();
    let new_lines: Vec<&str> = new.split_inclusive('\n').collect();
    let mut pre = 0;
    while pre < old_lines.len() && pre < new_lines.len() && old_lines[pre] == new_lines[pre] {
        pre += 1;
    }
    let mut suf = 0;
    while suf < old_lines.len() - pre
        && suf < new_lines.len() - pre
        && old_lines[old_lines.len() - 1 - suf] == new_lines[new_lines.len() - 1 - suf]
    {
        suf += 1;
    }
    let (ma, mb) = (
        &old_lines[pre..old_lines.len() - suf],
        &new_lines[pre..new_lines.len() - suf],
    );
    // (tag, line): ' ' keep, '-' old only, '+' new only.
    let mut ops: Vec<(char, &str)> = old_lines[..pre].iter().map(|l| (' ', *l)).collect();
    if (ma.len() + 1).saturating_mul(mb.len() + 1) <= MAX_LCS_CELLS {
        let w = mb.len() + 1;
        let mut lcs = vec![0u32; (ma.len() + 1) * w];
        for i in (0..ma.len()).rev() {
            for j in (0..mb.len()).rev() {
                lcs[i * w + j] = if ma[i] == mb[j] {
                    lcs[(i + 1) * w + j + 1] + 1
                } else {
                    lcs[(i + 1) * w + j].max(lcs[i * w + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < ma.len() || j < mb.len() {
            if i < ma.len() && j < mb.len() && ma[i] == mb[j] {
                ops.push((' ', ma[i]));
                i += 1;
                j += 1;
            } else if i < ma.len() && (j == mb.len() || lcs[(i + 1) * w + j] >= lcs[i * w + j + 1])
            {
                // Deletions before insertions on ties (the `diff -u` / `git diff` convention).
                ops.push(('-', ma[i]));
                i += 1;
            } else {
                ops.push(('+', mb[j]));
                j += 1;
            }
        }
    } else {
        ops.extend(ma.iter().map(|l| ('-', *l)));
        ops.extend(mb.iter().map(|l| ('+', *l)));
    }
    ops.extend(old_lines[old_lines.len() - suf..].iter().map(|l| (' ', *l)));

    let changed: Vec<usize> = (0..ops.len()).filter(|&k| ops[k].0 != ' ').collect();
    let mut out = format!("--- {old_label}\n+++ {new_label}\n");
    let mut k = 0;
    while k < changed.len() {
        let start = changed[k].saturating_sub(context);
        let mut last = changed[k];
        while k + 1 < changed.len() && changed[k + 1] <= last + 2 * context + 1 {
            k += 1;
            last = changed[k];
        }
        k += 1;
        let end = (last + context + 1).min(ops.len());
        let old_before = ops[..start].iter().filter(|o| o.0 != '+').count();
        let new_before = ops[..start].iter().filter(|o| o.0 != '-').count();
        let old_count = ops[start..end].iter().filter(|o| o.0 != '+').count();
        let new_count = ops[start..end].iter().filter(|o| o.0 != '-').count();
        let old_start = if old_count == 0 {
            old_before
        } else {
            old_before + 1
        };
        let new_start = if new_count == 0 {
            new_before
        } else {
            new_before + 1
        };
        for part in [
            "@@ -",
            &old_start.to_string(),
            ",",
            &old_count.to_string(),
            " +",
            &new_start.to_string(),
            ",",
            &new_count.to_string(),
            " @@\n",
        ] {
            out.push_str(part);
        }
        for (tag, line) in &ops[start..end] {
            out.push(*tag);
            out.push_str(line);
            if !line.ends_with('\n') {
                out.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
    out
}

/// Field-level changes of a symbol alive on both sides (`order_rank` alone is not a change).
fn symbol_changes(base: &SymbolVersion, staged: &SymbolVersion) -> Vec<&'static str> {
    let mut changes = Vec::new();
    if base.body != staged.body {
        changes.push("body");
    }
    if base.contract.surface != staged.contract.surface {
        changes.push("contract");
    }
    if base.container_id != staged.container_id {
        changes.push("moved");
    }
    if base.display_name != staged.display_name || base.namespace != staged.namespace {
        changes.push("renamed");
    }
    if base.kind != staged.kind
        || base.visibility != staged.visibility
        || base.doc != staged.doc
        || base.parent_id != staged.parent_id
    {
        changes.push("meta");
    }
    changes
}

/// Projected files of container `cid` in `snap` (`Err`: the adapter could not project it).
fn projected_files(
    adapter: &dyn LanguageAdapter,
    snap: &Snapshot,
    cid: &str,
) -> Result<BTreeMap<String, String>, String> {
    if !snap.containers.contains_key(cid) {
        return Ok(BTreeMap::new());
    }
    MemberIndex::new(snap)
        .project(adapter, &cid.to_string())
        .map(|p| p.files)
}

impl SgpServer {
    /// `tools/list` entry of `diff_tx`.
    pub(crate) fn diff_tx_tool_schema() -> Value {
        json!({
            "name": "diff_tx",
            "description": "Read-only diff of YOUR open tx vs its base: per-symbol changes (created / modified / deleted; fields body, contract, moved, renamed, meta; re-rank-only writes omitted) with body diffs + per-file diffs of touched containers. unified_diff = all file diffs (git format)",
            "inputSchema": { "type": "object", "required": ["tx_id"], "properties": {
                "tx_id": { "type": "integer" },
                "path": { "type": "string", "description": "Container path prefix" },
                "symbol_id": { "type": "string", "description": "Only this staged symbol and its container(s)" },
                "context_lines": { "type": "integer", "description": "Default 3, max 1000" }
            } }
        })
    }

    /// Read-only diff of open `tx_id` against its base without mutating the transaction.
    pub fn diff_tx_readonly(
        &self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        params: &Value,
    ) -> Result<Value, String> {
        // @sace-calls diff_tx
        self.diff_tx(store, adapter, params)
    }

    /// Read-only export bundle of open `tx_id`: unified patch plus full projected file contents
    /// of every created or modified file (and deleted paths) for offline recovery.
    pub fn export_tx(
        &self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
    ) -> Result<Value, String> {
        // @sace-calls diff_tx
        let mut diff = self.diff_tx(store, adapter, &json!({ "tx_id": tx_id }))?;
        let tx = self
            .commit_engine
            .active_tx(tx_id)
            .ok_or_else(|| format!("tx not found: {tx_id}"))?;
        let touched = self
            .commit_engine
            .tx_touched_containers(store, tx_id)
            .map_err(|e| e.to_string())?;
        let staged = self
            .commit_engine
            .tx_overlay_closure(store, tx_id, &touched)
            .map_err(|e| e.to_string())?;
        let mut projected_by_path: BTreeMap<String, String> = BTreeMap::new();
        for cid in &touched {
            if tx.deleted_containers.contains(cid) || !staged.containers.contains_key(cid) {
                continue;
            }
            if let Ok(files) = projected_files(adapter, &staged, cid) {
                projected_by_path.extend(files);
            }
        }
        let mut export_files = Vec::new();
        for ctr in diff["containers"].as_array().into_iter().flatten() {
            for file in ctr["files"].as_array().into_iter().flatten() {
                let path = file["path"].as_str().unwrap_or_default();
                let status = file["status"].as_str().unwrap_or("modified");
                let content = (status != "deleted")
                    .then(|| projected_by_path.get(path).cloned())
                    .flatten();
                export_files.push(json!({
                    "path": path,
                    "status": status,
                    "content": content,
                    "diff": file["diff"],
                }));
            }
        }
        diff["files"] = Value::Array(export_files);
        Ok(diff)
    }

    /// `diff_tx`: see the module docs.
    pub(crate) fn diff_tx(
        &self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        params: &Value,
    ) -> Result<Value, String> {
        /// Cap on the concatenated `unified_diff` (whole files are dropped beyond it).
        const MAX_UNIFIED_BYTES: usize = 1 << 20;
        let tx_id = tx_param(params);
        let tx = self
            .commit_engine
            .active_tx(tx_id)
            .ok_or_else(|| format!("tx not found: {tx_id}"))?;
        let context = match params.get("context_lines") {
            None | Some(Value::Null) => 3,
            Some(v) => v
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| *n <= 1000)
                .ok_or("`context_lines` must be an integer in 0..=1000 (default 3)")?,
        };
        let path_filter = str_param(params, "path").map(|p| p.trim_start_matches("./"));
        let sym_filter = str_param(params, "symbol_id");
        let base_snap = &tx.base_snapshot_id;
        let touched = self
            .commit_engine
            .tx_touched_containers(store, tx_id)
            .map_err(|e| e.to_string())?;
        let base = store
            .get_closure_snapshot(base_snap, &touched)
            .map_err(|e| e.to_string())?;
        let staged = self
            .commit_engine
            .tx_overlay_closure(store, tx_id, &touched)
            .map_err(|e| e.to_string())?;
        let ids: BTreeSet<SymbolId> = tx.writes.keys().cloned().collect();
        let base_syms = store
            .get_symbols_in_snapshot(base_snap, &ids)
            .map_err(|e| e.to_string())?;
        let path_of = |cid: &str| -> Option<String> {
            staged
                .containers
                .get(cid)
                .or_else(|| base.containers.get(cid))
                .map(|c| c.path_meta.clone())
        };
        let path_ok = |path: Option<&String>| {
            path_filter.is_none_or(|f| path.is_some_and(|p| p == f || p.starts_with(f)))
        };

        let mut symbols = Vec::new();
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        let mut sym_ctrs: BTreeSet<String> = BTreeSet::new();
        for (sid, sv) in &tx.writes {
            let before = base_syms.get(sid).filter(|b| b.alive);
            let (status, changes) = match (before, sv.alive) {
                (None, true) => ("created", vec!["body"]),
                (Some(_), false) => ("deleted", vec!["body"]),
                (Some(b), true) => {
                    let changes = symbol_changes(b, sv);
                    if changes.is_empty() {
                        *counts.entry("reordered_or_unchanged").or_default() += 1;
                        continue;
                    }
                    ("modified", changes)
                }
                (None, false) => continue,
            };
            let base_cid = before.map(|b| b.container_id.clone());
            let path = path_of(&sv.container_id);
            let base_path = base_cid.as_deref().and_then(path_of);
            if sym_filter.is_some_and(|f| f != sid)
                || !(path_ok(path.as_ref()) || path_ok(base_path.as_ref()))
            {
                continue;
            }
            *counts.entry(status).or_default() += 1;
            sym_ctrs.insert(sv.container_id.clone());
            sym_ctrs.extend(base_cid.clone());
            let label = |p: Option<&String>, name: &str, side: &str| {
                format!("{side}/{}::{name}", p.map_or("?", String::as_str))
            };
            let old_label = before.map_or_else(
                || "/dev/null".to_string(),
                |b| label(base_path.as_ref(), &b.display_name, "a"),
            );
            let new_label = if sv.alive {
                label(path.as_ref(), &sv.display_name, "b")
            } else {
                "/dev/null".to_string()
            };
            let old_body = before.map(|b| format!("{}\n", b.body)).unwrap_or_default();
            let new_body = if sv.alive {
                format!("{}\n", sv.body)
            } else {
                String::new()
            };
            symbols.push(json!({
                "symbol_id": sid,
                "name": sv.display_name,
                "kind": sv.kind,
                "status": status,
                "changes": changes,
                "container_id": sv.container_id,
                "path": path,
                "base_container_id": base_cid,
                "base_path": base_path,
                "diff": unified_diff(&old_body, &new_body, &old_label, &new_label, context),
            }));
        }

        let mut containers = Vec::new();
        let mut unified = String::new();
        let mut truncated = false;
        let mut file_count = 0usize;
        for cid in &touched {
            let before: Option<&Container> = base.containers.get(cid);
            let deleted = tx.deleted_containers.contains(cid);
            let after: Option<&Container> = staged.containers.get(cid).filter(|_| !deleted);
            let path = after.or(before).map(|c| c.path_meta.clone());
            if sym_filter.is_some_and(|_| !sym_ctrs.contains(cid)) || !path_ok(path.as_ref()) {
                continue;
            }
            let status = match (before, after) {
                (None, Some(_)) => "created",
                (Some(_), None) => "deleted",
                _ => "modified",
            };
            let empty: Vec<String> = Vec::new();
            let old_imports = before.map_or(&empty, |c| &c.external_imports);
            let new_imports = after.map_or(&empty, |c| &c.external_imports);
            let imports_added: Vec<&String> = new_imports
                .iter()
                .filter(|l| !old_imports.contains(l))
                .collect();
            let imports_removed: Vec<&String> = old_imports
                .iter()
                .filter(|l| !new_imports.contains(l))
                .collect();
            let live = |snap: &Snapshot| -> BTreeSet<SymbolId> {
                MemberIndex::new(snap)
                    .live(cid)
                    .iter()
                    .map(|sv| sv.symbol_id.clone())
                    .collect()
            };
            let old_members = if before.is_some() {
                live(&base)
            } else {
                BTreeSet::new()
            };
            let new_members = if after.is_some() {
                live(&staged)
            } else {
                BTreeSet::new()
            };
            let members_added: Vec<&SymbolId> = new_members.difference(&old_members).collect();
            let members_removed: Vec<&SymbolId> = old_members.difference(&new_members).collect();
            let projected = projected_files(adapter, &base, cid).and_then(|old| {
                let new = if after.is_some() {
                    projected_files(adapter, &staged, cid)?
                } else {
                    BTreeMap::new()
                };
                Ok((old, new))
            });
            let mut files = Vec::new();
            let mut projection_error = None;
            match projected {
                Ok((old, new)) => {
                    let paths: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
                    for p in paths {
                        let (o, n) = (old.get(p), new.get(p));
                        if o == n {
                            continue;
                        }
                        let old_label = o.map_or_else(|| "/dev/null".into(), |_| format!("a/{p}"));
                        let new_label = n.map_or_else(|| "/dev/null".into(), |_| format!("b/{p}"));
                        let diff = unified_diff(
                            o.map_or("", String::as_str),
                            n.map_or("", String::as_str),
                            &old_label,
                            &new_label,
                            context,
                        );
                        let file_status = match (o, n) {
                            (None, _) => "created",
                            (_, None) => "deleted",
                            _ => "modified",
                        };
                        let chunk = format!("diff --git a/{p} b/{p}\n{diff}");
                        if unified.len() + chunk.len() <= MAX_UNIFIED_BYTES {
                            unified.push_str(&chunk);
                        } else {
                            truncated = true;
                        }
                        file_count += 1;
                        files.push(json!({ "path": p, "status": file_status, "diff": diff }));
                    }
                }
                Err(e) => projection_error = Some(e),
            }
            let unchanged = status == "modified"
                && imports_added.is_empty()
                && imports_removed.is_empty()
                && members_added.is_empty()
                && members_removed.is_empty()
                && files.is_empty()
                && projection_error.is_none();
            if unchanged {
                continue;
            }
            *counts
                .entry(match status {
                    "created" => "containers_created",
                    "deleted" => "containers_deleted",
                    _ => "containers_modified",
                })
                .or_default() += 1;
            containers.push(json!({
                "container_id": cid,
                "path": path,
                "language": after.or(before).map(|c| c.language.clone()),
                "status": status,
                "imports_added": imports_added,
                "imports_removed": imports_removed,
                "members_added": members_added,
                "members_removed": members_removed,
                "files": files,
                "projection_error": projection_error,
            }));
        }
        let count = |k: &str| counts.get(k).copied().unwrap_or(0);
        Ok(json!({
            "tx_id": tx_id,
            "base_commit": tx.base_commit,
            "base_snapshot_id": tx.base_snapshot_id,
            "target_ref": tx.target_ref,
            "context_lines": context,
            "filter": { "path": path_filter, "symbol_id": sym_filter },
            "summary": {
                "symbols_created": count("created"),
                "symbols_modified": count("modified"),
                "symbols_deleted": count("deleted"),
                "containers_created": count("containers_created"),
                "containers_modified": count("containers_modified"),
                "containers_deleted": count("containers_deleted"),
                "files_changed": file_count,
                "staged_writes_without_changes": count("reordered_or_unchanged"),
            },
            "symbols": symbols,
            "containers": containers,
            "unified_diff": unified,
            "truncated": truncated,
        }))
    }
}

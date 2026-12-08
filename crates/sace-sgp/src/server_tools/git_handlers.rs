//! Git bridge tool handlers (`export_pr`, `export_git`, `slice_pr`, `sync_from_git`, `pull_from_git`).

use crate::{
    ExportReceipt, SgpServer, ToolRequest, affected_tests, bloat_audit, repo_config, seam_signals,
    to_json,
};
use sace_engine::{LanguageAdapter, ObjectStore};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::path::Path;

/// Record `receipts` on `store`; when the store refuses (read-only view), keep them in `pending`
/// (replacing older ones, so it never grows past one export) for the host to record. Returns
/// the `export_receipts` summary of the tool result.
fn record_export_receipts(
    store: &mut dyn ObjectStore,
    pending: &mut Vec<ExportReceipt>,
    receipts: Vec<ExportReceipt>,
) -> Value {
    let n = receipts.len();
    if n == 0 {
        return json!({ "recorded": 0 });
    }
    match store.record_export_provenance(&receipts) {
        Ok(()) => json!({ "recorded": n }),
        Err(e) => {
            *pending = receipts;
            json!({ "recorded": 0, "deferred": n, "store": e.to_string() })
        }
    }
}

/// The `export_pr` reply: `report` plus the advisory `consolidation` summary of its
/// `base..target` wave (omitted when it cannot be computed, so it never blocks an export).
pub(crate) fn export_pr_reply(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    report: sace_git::pr::ExportPrReport,
) -> Result<Value, String> {
    let consolidation = seam_signals::export_consolidation(
        store,
        adapter,
        &report.base_commit_id,
        &report.target_commit_id,
    );
    let mut reply = to_json(report)?;
    if let (Some(consolidation), Some(object)) = (consolidation, reply.as_object_mut()) {
        object.insert("consolidation".into(), consolidation);
    }
    Ok(reply)
}

/// Check the active cleanup gates on the exact commit chosen for export.
pub(crate) fn check_export_cleanups(
    store: &dyn ObjectStore,
    commit_id: &str,
) -> Result<(), String> {
    // @sace-calls check_export_cleanups
    let commit = store.get_commit(commit_id).map_err(|e| e.to_string())?;
    let report = crate::cleanup::report_snapshot(store, &commit.snapshot_id, None, 0)?;
    crate::cleanup::check_export_report(&report)
}

impl SgpServer {
    pub(crate) fn handle_git_tool(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        req: &ToolRequest,
        ref_name: &str,
    ) -> Result<Value, String> {
        match req.tool.as_str() {
            "export_pr" => req
                .params
                .as_object()
                .cloned()
                .ok_or_else(|| "export_pr arguments must be an object".into())
                .and_then(|params| {
                    affected_tests::export_pr_tool(
                        self,
                        store,
                        adapter,
                        params,
                        &self.author_for(&req.session_id),
                    )
                }),

            "export_git" => {
                let out_dir = req
                    .params
                    .get("out_dir")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let surgical = req
                    .params
                    .get("surgical")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if out_dir.is_empty() {
                    Err("out_dir is required".into())
                } else if surgical {
                    let base_dir = req
                        .params
                        .get("base_dir")
                        .and_then(Value::as_str)
                        .unwrap_or(out_dir);
                    match req.params.get("base_ref").and_then(Value::as_str) {
                        None => Err("surgical export requires base_ref".into()),
                        Some(base_ref) => Self::resolve_commit(store, base_ref).and_then(|bc| {
                            let tc = Self::resolve_commit(store, ref_name)?;
                            // O(k): when the store can bound the changed containers from its delta
                            // chain, load ONLY them (+ closure) instead of two full snapshots.
                            let changed = store
                                .changed_containers_between(&bc.snapshot_id, &tc.snapshot_id)
                                .map_err(|e| e.to_string())?;
                            let (mut base, mut target, strategy) = match &changed {
                                Some(c) => (
                                    store
                                        .get_closure_snapshot(&bc.snapshot_id, c)
                                        .map_err(|e| e.to_string())?,
                                    store
                                        .get_closure_snapshot(&tc.snapshot_id, c)
                                        .map_err(|e| e.to_string())?,
                                    "delta_chain",
                                ),
                                None => (
                                    store
                                        .get_snapshot(&bc.snapshot_id)
                                        .map_err(|e| e.to_string())?,
                                    store
                                        .get_snapshot(&tc.snapshot_id)
                                        .map_err(|e| e.to_string())?,
                                    "full_diff",
                                ),
                            };
                            sace_git::source_export_snapshots(
                                store,
                                (&bc.commit_id, &tc.commit_id),
                                &mut base,
                                &mut target,
                            )
                            .map_err(|error| error.to_string())?;
                            let mut expected_shas = store
                                .git_shas_for_commit(&bc.commit_id)
                                .map_err(|e| e.to_string())?;
                            if let Some((sha, cid)) = store
                                .get_git_ref_cursor(base_ref)
                                .map_err(|e| e.to_string())?
                                && cid == bc.commit_id
                                && !expected_shas.iter().any(|s| s.eq_ignore_ascii_case(&sha))
                            {
                                expected_shas.push(sha);
                            }
                            if let Some(git_branch) =
                                req.params.get("git_branch").and_then(Value::as_str)
                            {
                                let base_git_sha = req
                                    .params
                                    .get("base_git_sha")
                                    .and_then(Value::as_str)
                                    .or_else(|| expected_shas.first().map(String::as_str))
                                    .ok_or_else(|| {
                                        format!(
                                            "git_branch export requires base_ref `{base_ref}` to \
                                             map to a recorded Git commit or explicit base_git_sha"
                                        )
                                    })?;
                                let message = req
                                    .params
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("SACE anchored branch export");
                                let anchored = sace_git::export_branch_anchored(
                                    adapter,
                                    &base,
                                    &target,
                                    Path::new(base_dir),
                                    base_git_sha,
                                    git_branch,
                                    message,
                                    changed.as_ref(),
                                )
                                .map_err(|e| e.to_string())?;
                                let receipts = record_export_receipts(
                                    store,
                                    &mut self.pending_export_receipts,
                                    sace_git::export_receipts(
                                        &target,
                                        &anchored.report.files_written,
                                    ),
                                );
                                let mut out = to_json(anchored)?;
                                if let Value::Object(o) = &mut out {
                                    o.insert("export_receipts".into(), receipts);
                                    o.insert("strategy".into(), json!(strategy));
                                    o.insert(
                                        "candidate_containers".into(),
                                        json!(changed.as_ref().map(BTreeSet::len)),
                                    );
                                }
                                return Ok(out);
                            }
                            let report = sace_git::export_surgical_verified(
                                adapter,
                                &base,
                                &target,
                                Path::new(base_dir),
                                Path::new(out_dir),
                                changed.as_ref(),
                                &expected_shas,
                                base_ref,
                            )
                            .map_err(|e| e.to_string())?;
                            let receipts = record_export_receipts(
                                store,
                                &mut self.pending_export_receipts,
                                sace_git::export_receipts(&target, &report.files_written),
                            );
                            let mut out = to_json(report)?;
                            if let Value::Object(o) = &mut out {
                                o.insert("export_receipts".into(), receipts);
                                o.insert("strategy".into(), json!(strategy));
                                o.insert(
                                    "candidate_containers".into(),
                                    json!(changed.as_ref().map(BTreeSet::len)),
                                );
                            }
                            Ok(out)
                        }),
                    }
                } else {
                    Self::head_snapshot_id(store, ref_name).and_then(|snap_id| {
                        let snap = store.get_snapshot(&snap_id).map_err(|e| e.to_string())?;
                        let written_files =
                            sace_git::export_full(adapter, &snap, Path::new(out_dir), false)
                                .map_err(|e| e.to_string())?;
                        let receipts = record_export_receipts(
                            store,
                            &mut self.pending_export_receipts,
                            sace_git::export_receipts(&snap, &written_files),
                        );
                        Ok(json!({
                            "snapshot_id": snap.snapshot_id,
                            "files_written": written_files,
                            "export_receipts": receipts,
                        }))
                    })
                }
            }

            "slice_pr" => {
                let base_c = req
                    .params
                    .get("base_commit")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let target_c = req
                    .params
                    .get("target_commit")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let groups: Result<Option<Vec<Vec<String>>>, String> =
                    match req.params.get("groups") {
                        None | Some(Value::Null) => Ok(None),
                        Some(g) => serde_json::from_value(g.clone())
                            .map(Some)
                            .map_err(|e| format!("groups must be an array of string arrays: {e}")),
                    };
                let store_refs = req.params.get("store_refs").and_then(Value::as_str);
                let materialize = req.params.get("materialize").cloned();
                groups
                    .and_then(|groups| Self::resolve_commit(store, base_c).map(|bc| (groups, bc)))
                    .and_then(|(groups, bc)| {
                        let tc = Self::resolve_commit(store, target_c)?;
                        let hints = sace_engine::ValidationHints {
                            base_matches_checkout: self.repo_root.as_deref().is_some_and(|repo| {
                                sace_git::checkout_matches_commit(repo, store, &bc.commit_id, None)
                            }),
                            ..sace_engine::ValidationHints::default()
                        };
                        let mut base = store
                            .get_snapshot(&bc.snapshot_id)
                            .map_err(|e| e.to_string())?;
                        let mut source_plan = None;
                        if materialize.is_some() || store_refs.is_some() {
                            let mut target = store
                                .get_snapshot(&tc.snapshot_id)
                                .map_err(|e| e.to_string())?;
                            let boundary_changed = sace_git::source_export_snapshots(
                                store,
                                (&bc.commit_id, &tc.commit_id),
                                &mut base,
                                &mut target,
                            )
                            .map_err(|error| error.to_string())?;
                            if boundary_changed && store_refs.is_some() {
                                return Err(
                                    "cannot store PR slice refs across an ignore boundary change; materialize source slices without store_refs"
                                        .into(),
                                );
                            }
                            if materialize.is_some() && store_refs.is_none() {
                                source_plan = Some(
                                    sace_engine::slice::plan_slices_with_hints(
                                        adapter, &base, &target, groups.as_deref(), &hints,
                                    )
                                    .map_err(|error| error.to_string())?,
                                );
                            }
                        }
                        let plan = match source_plan {
                            Some(plan) => plan,
                            None => sace_engine::slice::slice_pr_with_hints(
                                store,
                                adapter,
                                &bc.commit_id,
                                &tc.commit_id,
                                groups.as_deref(),
                                store_refs,
                                &hints,
                            )
                            .map_err(|e| e.to_string())?,
                        };
                        let mut export_summary = Value::Null;
                        let materialized = match materialize {
                            None => Value::Null,
                            Some(m) => {
                                let get = |k: &str| m.get(k).and_then(Value::as_str);
                                let res = match get("mode").unwrap_or("git") {
                                    "git" => {
                                        let repo =
                                            get("repo").ok_or("materialize.repo is required")?;
                                        sace_git::materialize_slices_git(
                                            adapter,
                                            &plan,
                                            &base,
                                            Path::new(repo),
                                            get("base_rev").unwrap_or("HEAD"),
                                            get("branch_prefix").unwrap_or("sace/slice"),
                                            get("message").unwrap_or("SACE stacked slice"),
                                        )
                                    }
                                    "dir" => {
                                        let base_dir = get("base_dir")
                                            .ok_or("materialize.base_dir is required")?;
                                        let out_root = get("out_root")
                                            .ok_or("materialize.out_root is required")?;
                                        sace_git::materialize_slices_dir(
                                            adapter,
                                            &plan,
                                            &base,
                                            Path::new(base_dir),
                                            Path::new(out_root),
                                        )
                                    }
                                    other => {
                                        return Err(format!("unknown materialize.mode `{other}`"));
                                    }
                                };
                                let res = res.map_err(|e| e.to_string())?;
                                let receipts: Vec<ExportReceipt> = res
                                    .iter()
                                    .filter_map(|m| {
                                        plan.slices.iter().find(|s| s.index == m.index).map(|s| {
                                            sace_git::export_receipts(&s.snapshot, &m.files_written)
                                        })
                                    })
                                    .flatten()
                                    .collect();
                                export_summary = record_export_receipts(
                                    store,
                                    &mut self.pending_export_receipts,
                                    receipts,
                                );
                                to_json(res)?
                            }
                        };
                        let slices: Vec<Value> = plan
                            .slices
                            .iter()
                            .map(|s| {
                                json!({
                                    "index": s.index,
                                    "snapshot_id": s.snapshot.snapshot_id,
                                    "symbols": s.symbols,
                                    "symbol_names": s.symbol_names,
                                    "paths": s.paths,
                                    "valid": s.valid,
                                    "checked": s.checked.len(),
                                    "diagnostics": s.diagnostics,
                                    "commit_id": s.commit_id,
                                    "ref": s.ref_name,
                                })
                            })
                            .collect();
                        let consolidation = seam_signals::export_consolidation(
                            store,
                            adapter,
                            &bc.commit_id,
                            &tc.commit_id,
                        );
                        let bloat_req = req.params.get("bloat_signals").and_then(Value::as_bool);
                        let bloat_signals =
                            store
                                .get_snapshot(&tc.snapshot_id)
                                .ok()
                                .and_then(|target_snap| {
                                    bloat_audit::diff_bloat_advisory(
                                        store,
                                        adapter,
                                        self.repo_root.as_deref(),
                                        &base,
                                        &target_snap,
                                        "",
                                        bloat_req,
                                    )
                                    .ok()
                                    .flatten()
                                });
                        let mut reply = json!({
                            "base_snapshot_id": plan.base_snapshot_id,
                            "target_snapshot_id": plan.target_snapshot_id,
                            "all_valid": plan.all_valid(),
                            "slices": slices,
                            "materialized": materialized,
                            "export_receipts": export_summary,
                        });
                        if let Value::Object(obj) = &mut reply {
                            if let Some(consolidation) = consolidation {
                                obj.insert("consolidation".into(), consolidation);
                            }
                            if let Some(bloat) = bloat_signals {
                                obj.insert("bloat_signals".into(), bloat);
                            }
                        }
                        Ok(reply)
                    })
            }

            "sync_from_git" => {
                let repo = req
                    .params
                    .get("repo")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let to = req.params.get("to").and_then(Value::as_str);
                let target_ref = req
                    .params
                    .get("target_ref")
                    .and_then(Value::as_str)
                    .unwrap_or("main");
                let parent_ref = req.params.get("parent_ref").and_then(Value::as_str);
                let options = sace_git::SyncOptions {
                    allow_clobber: req
                        .params
                        .get("allow_clobber")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                // Explicit `from` > the Git cursor recorded for `target_ref` (#55).
                let from = match req.params.get("from").and_then(Value::as_str) {
                    Some(f) if !f.is_empty() => Ok(Some(f.to_string())),
                    _ => store
                        .get_git_ref_cursor(target_ref)
                        .map(|cursor| cursor.map(|(sha, _)| sha))
                        .map_err(|error| error.to_string()),
                };
                match from {
                    Err(e) => Err(e),
                    Ok(_) if repo.is_empty() => Err("repo is required".into()),
                    Ok(None) => Err(format!(
                        "from is required: no Git cursor is recorded for `{target_ref}`"
                    )),
                    Ok(Some(from)) => {
                        let repo_path = Path::new(repo);
                        let exact_prefix = (!options.allow_clobber)
                            .then(|| {
                                sace_git::exact_checkout_sync_prefix(
                                    repo_path, store, target_ref, &from,
                                )
                            })
                            .flatten();
                        sace_git::sync_from_git_with_options(
                            store, adapter, repo_path, &from, to, target_ref, parent_ref, options,
                        )
                        .map_err(|e| e.to_string())
                        .and_then(|report| {
                            // `target_ref` now reflects Git `to`: make that SHA a valid `ref` and
                            // the cursor the next sync of `target_ref` resumes from.
                            if report.git_to != "WORKTREE" {
                                let cid = match &report.commit {
                                    Some(c) => c.commit_id.clone(),
                                    None => store.get_ref(target_ref).map_err(|e| e.to_string())?,
                                };
                                store
                                    .record_git_sha(&report.git_to, &cid)
                                    .map_err(|e| e.to_string())?;
                                if let Some(prefix) = &exact_prefix {
                                    store
                                        .record_git_checkout_provenance(
                                            &cid,
                                            &report.git_to,
                                            prefix,
                                        )
                                        .map_err(|e| e.to_string())?;
                                }
                                store
                                    .record_git_ref_cursor(target_ref, &report.git_to, &cid)
                                    .map_err(|e| e.to_string())?;
                            }
                            to_json(report)
                        })
                    }
                }
            }

            "pull_from_git" => {
                let bridge = self.git_bridge_defaults(store);
                repo_config::run_hosted_pull(
                    &bridge,
                    &mut &mut *store,
                    adapter,
                    self.repo_root(),
                    &req.params,
                    &self.author_for(&req.session_id),
                )
            }

            other => Err(format!("unknown git tool: {other}")),
        }
    }
}

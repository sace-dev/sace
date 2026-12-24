//! Transaction lifecycle and branch merge tool handlers.

use crate::{
    SgpServer, ToolRequest, bloat_audit, repo_config, sgp_session, str_param, to_json, tx_param,
};
use sace_engine::{
    CommitEngine, CommitError, LanguageAdapter, MergeEngine, MergeOutcome, MergeResolution,
    ObjectStore,
};
use sace_model::{Contract, DepOrderEntry, Diagnostic, SymbolId};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

fn committed_reply(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    root: Option<&std::path::Path>,
    commit: &sace_model::Commit,
    warnings: &[sace_model::AdapterAdvisory],
) -> Result<Value, String> {
    // @sace-calls committed_reply
    // @sace-calls commit_bloat_advisory
    let mut out = to_json(commit)?;
    if let Some(bloat) = bloat_audit::commit_bloat_advisory(store, adapter, root, commit) {
        out["bloat_signals"] = bloat;
    }
    if let Some(result) = out.as_object_mut() {
        SgpServer::add_commit_advisories(store, commit, warnings, result);
    }
    Ok(out)
}

impl SgpServer {
    /// Attach adapter warnings and newly completed cleanup IDs to a successful commit response.
    pub fn add_commit_advisories(
        store: &dyn ObjectStore,
        commit: &sace_model::Commit,
        warnings: &[sace_model::AdapterAdvisory],
        result: &mut serde_json::Map<String, Value>,
    ) {
        if !warnings.is_empty() {
            result.insert("adapter_advisory_warnings".into(), json!(warnings));
        }
        let ready = Self::cleanups_ready_to_retire(store, commit);
        if !ready.is_empty() {
            result.insert("cleanups_ready_to_retire".into(), json!(ready));
        }
    }

    /// Receipt for a staged symbol. Raw dependency edges are opt-in.
    pub(crate) fn staged_result(
        engine: &CommitEngine,
        tx_id: u64,
        sid: &str,
        diags: &[Diagnostic],
        include_refs: bool,
    ) -> Value {
        let staged = engine.active_tx(tx_id).and_then(|tx| tx.writes.get(sid));
        let mut receipt = json!({
            "staged": true,
            "advisory_diagnostics": diags,
            "contract": staged.map_or(Value::Null, |sv| json!(sv.contract.surface)),
        });
        if include_refs {
            receipt["refs"] = staged.map_or(Value::Null, |sv| json!(sv.refs));
        }
        receipt
    }

    pub(crate) fn handle_tx_tool(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        req: &ToolRequest,
        ref_name: &str,
        include_refs: bool,
        failure_detail: &mut Option<Value>,
    ) -> Result<Value, String> {
        match req.tool.as_str() {
            "begin_tx" => {
                let author = str_param(&req.params, "agent_id")
                    .filter(|a| !a.trim().is_empty())
                    .map_or_else(|| self.author_for(&req.session_id), ToString::to_string);
                let tx = if let Some(base) = str_param(&req.params, "base_commit") {
                    self.begin_from_commit(store, &author, ref_name, base)
                } else {
                    self.commit_engine
                        .begin_tx(store, author.clone(), ref_name)
                        .map_err(|e| e.to_string())
                };
                tx.map(|tx_id| json!({ "tx_id": tx_id, "agent_id": author }))
            }

            "write_symbol" => {
                // @sace-calls handle_write_symbol
                // @sace-calls staged_result
                handle_write_symbol(self, store, adapter, req, include_refs, failure_detail)
            }

            "replace_in_symbol" => {
                // @sace-calls handle_replace_in_symbol
                handle_replace_in_symbol(self, store, adapter, req, include_refs, failure_detail)
            }

            "rename_symbol" => {
                let tx_id = tx_param(&req.params);
                let sid = str_param(&req.params, "symbol_id")
                    .unwrap_or_default()
                    .to_string();
                let new_name = str_param(&req.params, "new_name")
                    .unwrap_or_default()
                    .to_string();
                let update_references = req
                    .params
                    .get("update_references")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                if new_name.trim().is_empty() {
                    Err("rename_symbol requires a non-empty `new_name`".into())
                } else if update_references {
                    self.rename_refactor(store, adapter, tx_id, &sid, &new_name, failure_detail)
                } else {
                    self.commit_engine
                        .active_tx(tx_id)
                        .ok_or_else(|| format!("tx not found: {tx_id}"))
                        .and_then(|tx| {
                            let sv = match tx.writes.get(&sid).cloned() {
                                Some(staged) => staged,
                                None => store
                                    .get_symbol_in_snapshot(&tx.base_snapshot_id, &sid)
                                    .map_err(|e| e.to_string())?
                                    .ok_or_else(|| format!("symbol not found: {sid}"))?,
                            };
                            let old_name = sv.display_name.clone();
                            Ok((old_name, sv.renamed(new_name.as_str())))
                        })
                        .and_then(|(old_name, sv)| {
                            self.commit_engine
                                .stage_write(store, adapter, tx_id, sv, BTreeSet::new())
                                .map(|diags| {
                                    json!({
                                        "staged": true,
                                        "renamed_symbol": sid,
                                        "old_name": old_name,
                                        "new_name": new_name,
                                        "update_references": false,
                                        "advisory_diagnostics": diags,
                                    })
                                })
                                .map_err(|e| Self::policy_tool_error(failure_detail, &e))
                        })
                }
            }

            "move_symbol" => {
                let tx_id = req.params.get("tx_id").and_then(Value::as_u64).unwrap_or(0);
                let sid = req
                    .params
                    .get("symbol_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let dst = req
                    .params
                    .get("container_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.commit_engine
                    .active_tx(tx_id)
                    .ok_or_else(|| format!("tx not found: {tx_id}"))
                    .and_then(|tx| {
                        let sv = match tx.writes.get(sid).cloned() {
                            Some(staged) => staged,
                            None => store
                                .get_symbol_in_snapshot(&tx.base_snapshot_id, sid)
                                .map_err(|e| e.to_string())?
                                .ok_or_else(|| format!("symbol not found: {sid}"))?,
                        };
                        let mut touched = BTreeSet::new();
                        touched.insert(sv.container_id.clone());
                        touched.insert(dst.to_string());
                        Ok((sv.moved(dst), touched))
                    })
                    .and_then(|(sv, touched)| {
                        self.commit_engine
                            .stage_write(store, adapter, tx_id, sv, touched)
                            .map(|diags| json!({ "staged": true, "advisory_diagnostics": diags }))
                            .map_err(|e| Self::policy_tool_error(failure_detail, &e))
                    })
            }

            "delete_symbol" => {
                let tx_id = req.params.get("tx_id").and_then(Value::as_u64).unwrap_or(0);
                let sid = req
                    .params
                    .get("symbol_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.commit_engine
                    .active_tx(tx_id)
                    .ok_or_else(|| format!("tx not found: {tx_id}"))
                    .and_then(|tx| {
                        let sv = match tx.writes.get(sid).cloned() {
                            Some(staged) => staged,
                            None => store
                                .get_symbol_in_snapshot(&tx.base_snapshot_id, sid)
                                .map_err(|e| e.to_string())?
                                .ok_or_else(|| format!("symbol not found: {sid}"))?,
                        };
                        let mut touched = BTreeSet::new();
                        touched.insert(sv.container_id.clone());
                        Ok((sv.deleted(), touched))
                    })
                    .and_then(|(sv, touched)| {
                        self.commit_engine
                            .stage_write(store, adapter, tx_id, sv, touched)
                            .map(|diags| json!({ "staged": true, "advisory_diagnostics": diags }))
                            .map_err(|e| Self::policy_tool_error(failure_detail, &e))
                    })
            }

            "rebase_tx" => {
                let tx_id = req.params.get("tx_id").and_then(Value::as_u64).unwrap_or(0);
                let prior_base = self
                    .commit_engine
                    .active_tx(tx_id)
                    .map(|tx| tx.base_commit.clone());
                self.commit_engine
                    .rebase_tx(store, adapter, tx_id)
                    .map_err(|e| Self::policy_tool_error(failure_detail, &e))
                    .and_then(|report| {
                        let changed = prior_base.as_ref() != Some(&report.new_base_commit);
                        let mut result = to_json(report)?;
                        result["base_changed"] = json!(changed);
                        Ok(result)
                    })
            }

            "commit" => {
                let tx_id = req.params.get("tx_id").and_then(Value::as_u64).unwrap_or(0);
                let meta = sace_engine::CommitMeta {
                    message: str_param(&req.params, "message").map(ToString::to_string),
                    timestamp_ms: Some(self.clock.0.now_ms()),
                };
                if let Err(issues) = self.check_repo_config_commit(store, tx_id) {
                    // Refused before the engine runs: the tx stays open with everything staged.
                    let mut detail = serde_json::Map::new();
                    detail.insert("tx_id".into(), json!(tx_id));
                    detail.insert("tx_alive".into(), json!(true));
                    detail.insert("config_issues".into(), json!(issues));
                    *failure_detail = Some(Value::Object(detail));
                    Err(repo_config::commit_refusal(&issues))
                } else {
                    match self
                        .commit_engine
                        .commit_with_meta_and_warnings(store, adapter, tx_id, &meta)
                    {
                        Ok((c, warnings)) => committed_reply(
                            store,
                            adapter,
                            self.repo_root.as_deref(),
                            &c,
                            &warnings,
                        ),
                        Err(e) => {
                            // A rejected commit keeps the tx open with everything staged: the agent
                            // fixes the failing symbol (or `rebase_tx`es) and retries `commit`.
                            let mut detail = serde_json::Map::new();
                            detail.insert("tx_id".into(), json!(tx_id));
                            detail.insert(
                                "tx_alive".into(),
                                json!(self.commit_engine.active_tx(tx_id).is_some()),
                            );
                            if let CommitError::WriteConflict(symbols) = &e
                                && let Some(tx) = self.commit_engine.active_tx(tx_id)
                                && let Ok(fresh) = sgp_session::WriteConflictDetail::write(
                                    store,
                                    &tx.target_ref,
                                    symbols.clone(),
                                )
                                && let Value::Object(mut fields) = fresh.into_result()
                            {
                                fields.remove("error");
                                detail.extend(fields);
                            }
                            // Surface the full structured `symbol_id:line` diagnostics, not just a count.
                            if let CommitError::PolicyDenied(violation) = &e {
                                detail.insert("error_code".into(), json!("POLICY_DENIED"));
                                detail.insert("policy_violation".into(), json!(violation));
                            }
                            if let CommitError::ValidationFailed(diags) = &e {
                                detail.insert("diagnostics".into(), json!(diags));
                            }
                            *failure_detail = Some(Value::Object(detail));
                            Err(e.to_string())
                        }
                    }
                }
            }

            "abort" => {
                let tx_id = req.params.get("tx_id").and_then(Value::as_u64).unwrap_or(0);
                self.commit_engine
                    .abort(store, tx_id)
                    .map(|()| json!({ "aborted": tx_id }))
                    .map_err(|e| e.to_string())
            }

            "merge_branches" => {
                let commits: Vec<String> = req
                    .params
                    .get("commits")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let target_ref = req
                    .params
                    .get("target_ref")
                    .and_then(Value::as_str)
                    .unwrap_or("main");
                if commits.is_empty() {
                    Err("commits must be a non-empty array".into())
                } else {
                    // Resolve every entry BEFORE touching `target_ref`: one unresolvable entry
                    // fails the whole call with `target_ref` unchanged.
                    // Malformed `resolutions` and unresolvable commits both fail before any merge.
                    resolutions_param(&req.params).and_then(|resolutions| {
                        let ids = Self::resolve_commit_ids(store, &commits)?;
                        // @sace-calls check_merge_cleanups
                        let policy = Self::load_repo_policy_with_root(
                            store,
                            target_ref,
                            self.repo_root.as_deref(),
                        )?;
                        let caller = self.commit_engine.caller_policy_scope().clone();
                        let context = sace_engine::PolicyContext::caller(&policy, &caller)
                            .with_test_classifier(self.commit_engine.test_classifier())
                            .with_adapter(adapter)
                            .with_snapshot_check(repo_config::snapshot::check_merge_cleanups);
                        match MergeEngine::merge_into_ref_with_warnings(
                            store,
                            adapter,
                            &ids,
                            target_ref,
                            self.author_for(&req.session_id),
                            &resolutions,
                            &context,
                        ) {
                            Ok(Ok(report)) => to_json(report.commit).map(|mut out| {
                                if !report.adapter_advisory_warnings.is_empty() {
                                    out["adapter_advisory_warnings"] =
                                        json!(report.adapter_advisory_warnings);
                                }
                                out
                            }),
                            Ok(Err(conflicts)) => {
                                if let Some(violation) = conflicts.iter().find_map(|c| match c {
                                    sace_engine::MergeConflict::PolicyDenied(v) => Some(v),
                                    _ => None,
                                }) {
                                    *failure_detail = Some(json!({
                                        "error_code": "POLICY_DENIED",
                                        "policy_violation": violation,
                                        "merged": false,
                                    }));
                                    Err(violation.to_string())
                                } else {
                                    Ok(json!({ "merged": false, "conflicts": conflicts }))
                                }
                            }
                            Err(e) => Err(e.to_string()),
                        }
                    })
                }
            }

            "preview_merge" => {
                let commits: Vec<String> = req
                    .params
                    .get("commits")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                if commits.is_empty() {
                    Err("commits must be a non-empty array".into())
                } else {
                    resolutions_param(&req.params).and_then(|resolutions| {
                        let ids = Self::resolve_commit_ids(store, &commits)?;
                        match MergeEngine::merge_commits_with_resolutions(
                            store,
                            adapter,
                            &ids,
                            &resolutions,
                        ) {
                            Ok(MergeOutcome::Merged(s)) => Ok(json!({
                                "ok": true,
                                "snapshot_id": s.snapshot_id,
                                "symbol_count": s.symbols.len(),
                                "commits": ids,
                            })),
                            Ok(MergeOutcome::Conflicts(c)) => Ok(json!({
                                "ok": false,
                                "conflicts": c,
                                "commits": ids,
                            })),
                            Err(e) => Err(e.to_string()),
                        }
                    })
                }
            }

            other => Err(format!("unknown tx tool: {other}")),
        }
    }
}

/// The optional `resolutions` merge parameter (issues #57, #280): a JSON object mapping each
/// conflicting `symbol_id` to its resolved body string (or `{"body": "..."}`), or to
/// `{"delete": true}` to resolve it by deleting the symbol, and each conflicting container id to
/// `{"external_imports": [...], "dep_order": [{"container_id", "side_effect_only"}]}` (either
/// field optional). `Ok(empty)` when absent or `null`; `Err` when it is not an object, a key is
/// empty, or a value has none of these shapes.
pub(crate) fn resolutions_param(
    params: &Value,
) -> Result<BTreeMap<SymbolId, MergeResolution>, String> {
    match params.get("resolutions") {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Object(map)) => map
            .iter()
            .map(|(sid, value)| {
                if sid.is_empty() {
                    return Err("`resolutions` keys must be non-empty symbol ids".to_string());
                }
                resolution_value(sid, value).map(|r| (sid.clone(), r))
            })
            .collect(),
        Some(_) => Err(
            "`resolutions` must be an object mapping symbol_id -> resolved body string".to_string(),
        ),
    }
}

/// One `resolutions` value (see [`resolutions_param`]).
fn resolution_value(sid: &str, value: &Value) -> Result<MergeResolution, String> {
    let shape_error = || {
        format!(
            "`resolutions.{sid}` must be a string (the resolved symbol body), {{\"body\": string}}, {{\"delete\": true}}, or a container resolution {{\"external_imports\": [string], \"dep_order\": [{{\"container_id\": string, \"side_effect_only\": bool}}]}}"
        )
    };
    match value {
        Value::String(body) => Ok(MergeResolution::Body(body.clone())),
        Value::Object(fields) => {
            let known = ["body", "delete", "external_imports", "dep_order"];
            if fields.is_empty() || fields.keys().any(|k| !known.contains(&k.as_str())) {
                return Err(shape_error());
            }
            let body = fields.get("body");
            let delete = fields.get("delete");
            let imports = fields.get("external_imports");
            let deps = fields.get("dep_order");
            match (body, delete, imports.is_some() || deps.is_some()) {
                (Some(Value::String(b)), None, false) => Ok(MergeResolution::Body(b.clone())),
                (None, Some(Value::Bool(true)), false) => Ok(MergeResolution::Delete),
                (None, None, true) => {
                    let external_imports = imports
                        .map(|v| serde_json::from_value::<Vec<String>>(v.clone()))
                        .transpose()
                        .map_err(|_| shape_error())?;
                    let dep_order = deps
                        .map(|v| serde_json::from_value::<Vec<DepOrderEntry>>(v.clone()))
                        .transpose()
                        .map_err(|_| shape_error())?;
                    Ok(MergeResolution::Container {
                        external_imports,
                        dep_order,
                    })
                }
                _ => Err(shape_error()),
            }
        }
        _ => Err(shape_error()),
    }
}

/// Parse an optional nonempty batch and preserve the first occurrence of each item.
pub(crate) fn batch_strings<'a>(
    params: &'a Value,
    key: &str,
) -> Result<Option<Vec<&'a str>>, String> {
    let Some(value) = params.get(key) else {
        return Ok(None);
    };
    let items = value
        .as_array()
        .filter(|items| !items.is_empty())
        .ok_or_else(|| format!("`{key}` must be a nonempty array of strings"))?;
    let mut seen = BTreeSet::new();
    let mut strings = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let text = item
            .as_str()
            .filter(|text| !text.is_empty())
            .ok_or_else(|| format!("`{key}[{i}]` must be a nonempty string"))?;
        if seen.insert(text) {
            strings.push(text);
        }
    }
    Ok(Some(strings))
}

fn handle_write_symbol(
    server: &mut SgpServer,
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    req: &ToolRequest,
    include_refs: bool,
    failure_detail: &mut Option<Value>,
) -> Result<Value, String> {
    // @sace-calls container_line_ending
    let tx_id = req.params.get("tx_id").and_then(Value::as_u64).unwrap_or(0);
    let sid = req
        .params
        .get("symbol_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let new_body = req
        .params
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let new_contract = req.params.get("contract_surface").and_then(Value::as_str);

    let (sv, contract_override) = server
        .commit_engine
        .active_tx(tx_id)
        .ok_or_else(|| format!("tx not found: {tx_id}"))
        .and_then(|tx| {
            let mut sv = match tx.writes.get(sid).cloned() {
                Some(staged) => staged,
                None => store
                    .get_symbol_in_snapshot(&tx.base_snapshot_id, sid)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("symbol not found: {sid}"))?,
            };
            let target_style = crate::line_endings::detect_line_ending(&sv.body)
                .or_else(|| container_line_ending(store, tx, &sv.container_id));
            sv.body = crate::line_endings::normalize_to_style(new_body, target_style);
            let contract_override =
                new_contract.map(|surface| Contract::new(sv.language.clone(), surface));
            sv.rehash();
            Ok((sv, contract_override))
        })?;
    server
        .commit_engine
        .stage_write_with_contract(
            store,
            adapter,
            tx_id,
            sv,
            BTreeSet::new(),
            contract_override,
        )
        .map(|diags| {
            SgpServer::staged_result(&server.commit_engine, tx_id, sid, &diags, include_refs)
        })
        .map_err(|e| SgpServer::policy_tool_error(failure_detail, &e))
}

fn handle_replace_in_symbol(
    server: &mut SgpServer,
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    req: &ToolRequest,
    include_refs: bool,
    failure_detail: &mut Option<Value>,
) -> Result<Value, String> {
    // @sace-calls container_line_ending
    let tx_id = req.params.get("tx_id").and_then(Value::as_u64).unwrap_or(0);
    let sid = req
        .params
        .get("symbol_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let old = req
        .params
        .get("old")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let new = req
        .params
        .get("new")
        .and_then(Value::as_str)
        .unwrap_or_default();

    let sv = server
        .commit_engine
        .active_tx(tx_id)
        .ok_or_else(|| format!("tx not found: {tx_id}"))
        .and_then(|tx| {
            let mut sv = match tx.writes.get(sid).cloned() {
                Some(staged) => staged,
                None => store
                    .get_symbol_in_snapshot(&tx.base_snapshot_id, sid)
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| format!("symbol not found: {sid}"))?,
            };
            // Set by an edit that names only the file.
            let whole_file = req.params.get("whole_file") == Some(&Value::Bool(true));
            // @sace-calls require_one_place
            crate::edit_places::require_one_place(store, adapter, tx, &sv, old, whole_file)?;
            let fallback_style = if crate::line_endings::detect_line_ending(&sv.body).is_some() {
                None
            } else {
                container_line_ending(store, tx, &sv.container_id)
            };
            sv.body = match crate::line_endings::replace_unique_preserving_eol(
                &sv.body,
                old,
                new,
                fallback_style,
            ) {
                Ok(body) => body,
                Err(0) => {
                    // @sace-calls replace_in_file_view
                    // @sace-calls unmatched_edit
                    crate::edit_match::replace_in_file_view(
                        store,
                        adapter,
                        tx,
                        &sv,
                        (old, new),
                        fallback_style,
                    )
                    .map_err(|reason| unmatched_edit(&sv, old, reason))?
                }
                Err(matches) => {
                    return Err(format!(
                        "replace_in_symbol requires exactly 1 match for `old` inside `{sid}`, found {matches}; add surrounding lines to `old` until it is unique"
                    ));
                }
            };
            sv.rehash();
            Ok(sv)
        })?;
    server
        .commit_engine
        .stage_write(store, adapter, tx_id, sv, BTreeSet::new())
        .map(|diags| {
            SgpServer::staged_result(&server.commit_engine, tx_id, sid, &diags, include_refs)
        })
        .map_err(|e| SgpServer::policy_tool_error(failure_detail, &e))
}

/// Why `old` was not replaced in `stored`, with the stored lines it resembles.
// @sace-calls stored_excerpt
fn unmatched_edit(stored: &sace_model::SymbolVersion, old: &str, reason: &str) -> String {
    let next = crate::edit_match::stored_excerpt(&stored.body, old).map_or_else(
        || "re-read the symbol (an earlier edit may have changed it) and copy `old` from it".into(),
        |lines| format!("copy `old` from the stored text, which there is:\n{lines}"),
    );
    format!(
        "replace_in_symbol requires exactly 1 match for `old` inside `{}`, found 0 ({reason}); {next}",
        stored.symbol_id
    )
}

fn container_line_ending(
    store: &dyn ObjectStore,
    tx: &sace_engine::TxHandle,
    cid: &str,
) -> Option<crate::line_endings::LineEnding> {
    let ctr = SgpServer::staged_container(store, tx, cid).ok()??;
    let members = crate::replace::live_members(store, &tx.base_snapshot_id, Some(tx), &ctr)
        .unwrap_or_default();
    crate::line_endings::detect_container_line_ending(&ctr.external_imports, &members)
}

//! Caller rewrite planning, staging, and post-rename container reconciliation helpers.

use crate::{SgpServer, write_file};
use sace_engine::{CommitEngine, LanguageAdapter, ObjectStore, TxHandle};
use sace_model::{ContainerId, Diagnostic, Snapshot, SymbolId, SymbolVersion};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

type StagedCallerBatch = (
    Vec<Value>,
    BTreeMap<ContainerId, BTreeSet<SymbolId>>,
    Vec<Diagnostic>,
);

impl SgpServer {
    pub(super) fn stage_caller_rewrites(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
        planned_callers: Vec<(SymbolVersion, String, usize)>,
        failure_detail: &mut Option<Value>,
    ) -> Result<StagedCallerBatch, String> {
        let mut updated_callers = Vec::new();
        let mut impl_caller_ctrs: BTreeMap<ContainerId, BTreeSet<SymbolId>> = BTreeMap::new();
        let mut caller_batch = Vec::with_capacity(planned_callers.len());
        for (caller, body, n) in planned_callers {
            if caller.kind == "impl" {
                impl_caller_ctrs
                    .entry(caller.container_id.clone())
                    .or_default()
                    .insert(caller.symbol_id.clone());
            }
            let mut next = caller.clone();
            next.body = body;
            next.rehash();
            caller_batch.push((next, BTreeSet::new()));
            updated_callers.push(json!({
                "symbol_id": caller.symbol_id,
                "name": caller.display_name,
                "container_id": caller.container_id,
                "occurrences": n,
            }));
        }
        let diags = if caller_batch.is_empty() {
            Vec::new()
        } else {
            self.commit_engine
                .stage_writes(store, adapter, tx_id, caller_batch)
                .map_err(|e| Self::policy_tool_error(failure_detail, &e))?
        };
        Ok((updated_callers, impl_caller_ctrs, diags))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "reconciles definition container and impl caller containers from staged overlay"
    )]
    pub(super) fn reconcile_renamed_containers(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
        def_container_id: &str,
        def_ctx: (&str, &str, &str, &BTreeSet<SymbolId>),
        impl_caller_ctrs: &BTreeMap<ContainerId, BTreeSet<SymbolId>>,
        failure_detail: &mut Option<Value>,
    ) -> Result<(Vec<Value>, Vec<Diagnostic>), String> {
        // @sace-calls reconcile_container_updates
        if def_ctx.3.is_empty() && impl_caller_ctrs.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let mut cids = Vec::new();
        if !def_ctx.3.is_empty() || impl_caller_ctrs.contains_key(def_container_id) {
            cids.push((def_container_id.to_owned(), true));
        }
        for cid in impl_caller_ctrs.keys() {
            if cid != def_container_id {
                cids.push((cid.clone(), false));
            }
        }
        let (mut updated, mut diags) = (Vec::new(), Vec::new());
        for (cid, is_def) in cids {
            let overlay = {
                let tx = self
                    .commit_engine
                    .active_tx(tx_id)
                    .ok_or_else(|| format!("tx not found: {tx_id}"))?;
                CommitEngine::tx_overlay_containers(store, tx, &BTreeSet::from([cid.clone()]))
                    .map_err(|e| Self::policy_tool_error(failure_detail, &e))?
            };
            let Some(ctr) = overlay.containers.get(&cid) else {
                continue;
            };
            let parsed = adapter
                .project_container(&overlay, &cid)
                .and_then(|projected| {
                    let text = projected
                        .files
                        .get(&ctr.path_meta)
                        .cloned()
                        .unwrap_or_default();
                    write_file::parse_file(
                        adapter,
                        &BTreeMap::from([(ctr.path_meta.clone(), text)]),
                        &ctr.path_meta,
                    )
                })
                .ok();
            let reconciled = reconcile_container_updates(
                &overlay,
                &cid,
                &ctr.path_meta,
                parsed.as_ref(),
                is_def.then_some(def_ctx),
                impl_caller_ctrs.get(&cid),
            );
            let mut child_batch = Vec::with_capacity(reconciled.len());
            for next in reconciled {
                let child_id = next.symbol_id.clone();
                let old_child = overlay
                    .symbols
                    .get(&child_id)
                    .map(|s| s.display_name.clone());
                let (new_child, kind) = (next.display_name.clone(), next.kind.clone());
                child_batch.push((next, BTreeSet::new()));
                updated.push(json!({
                    "symbol_id": child_id,
                    "old_name": old_child,
                    "name": new_child,
                    "kind": kind,
                    "container_id": cid,
                }));
            }
            if !child_batch.is_empty() {
                diags.extend(
                    self.commit_engine
                        .stage_writes(store, adapter, tx_id, child_batch)
                        .map_err(|e| Self::policy_tool_error(failure_detail, &e))?,
                );
            }
        }
        Ok((updated, diags))
    }
}

pub(super) fn plan_caller_rewrites(
    adapter: &dyn LanguageAdapter,
    regular_callers: Vec<SymbolVersion>,
    old_name: &str,
    new_name: &str,
    unchanged: &mut Vec<Value>,
) -> Result<Vec<(SymbolVersion, String, usize)>, String> {
    let mut planned = Vec::new();
    for caller in regular_callers {
        let (body, n) = adapter.rename_symbol_body(
            &caller.language,
            &caller.body,
            old_name,
            new_name,
            false,
        )?;
        if n == 0 {
            unchanged.push(json!({
                "symbol_id": caller.symbol_id,
                "name": caller.display_name,
                "reason": "no textual occurrence of the old name (aliased import or cross-language contract)",
            }));
            continue;
        }
        planned.push((caller, body, n));
    }
    Ok(planned)
}

pub(super) fn collect_descendants(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    container_id: &str,
    root_sid: &str,
) -> Result<BTreeSet<SymbolId>, String> {
    let Some(ctr) = SgpServer::staged_container(store, tx, container_id)? else {
        return Ok(BTreeSet::new());
    };
    let members = crate::replace::live_members(store, &tx.base_snapshot_id, Some(tx), &ctr)?;
    let mut by_parent: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for sv in &members {
        if let Some(pid) = sv.parent_id.as_deref() {
            by_parent.entry(pid).or_default().push(&sv.symbol_id);
        }
    }
    let (mut descendants, mut queue) = (BTreeSet::new(), VecDeque::from([root_sid.to_owned()]));
    while let Some(pid) = queue.pop_front() {
        for &cid in by_parent.get(pid.as_str()).into_iter().flatten() {
            if cid != root_sid && descendants.insert(cid.to_owned()) {
                queue.push_back(cid.to_owned());
            }
        }
    }
    Ok(descendants)
}

fn fallback_child_rename(
    sv: &SymbolVersion,
    old_name: &str,
    new_name: &str,
) -> Option<SymbolVersion> {
    [".", "::"].into_iter().find_map(|sep| {
        sv.display_name
            .strip_prefix(&format!("{old_name}{sep}"))
            .map(|rest| sv.renamed(format!("{new_name}{sep}{rest}")))
    })
}

fn reconcile_container_updates(
    overlay: &Snapshot,
    container_id: &str,
    path: &str,
    imported: Option<&Snapshot>,
    def_ctx: Option<(&str, &str, &str, &BTreeSet<SymbolId>)>,
    impl_caller_ids: Option<&BTreeSet<SymbolId>>,
) -> Vec<SymbolVersion> {
    // @sace-calls fallback_child_rename
    let mut overlay_members = overlay.live_symbols_in_container(container_id);
    overlay_members.sort_by_key(|sv| (sv.order_rank, sv.symbol_id.as_str()));
    let Some(imported) = imported else {
        return def_ctx
            .map(|(_, old_name, new_name, desc_ids)| {
                overlay_members
                    .into_iter()
                    .filter(|sv| desc_ids.contains(&sv.symbol_id))
                    .filter_map(|sv| fallback_child_rename(sv, old_name, new_name))
                    .collect()
            })
            .unwrap_or_default();
    };
    let Some(imported_cid) = imported
        .containers
        .values()
        .find(|c| c.path_meta == path)
        .map(|c| c.container_id.as_str())
    else {
        return Vec::new();
    };
    let mut imported_members = imported.live_symbols_in_container(imported_cid);
    imported_members.sort_by_key(|sv| (sv.order_rank, sv.symbol_id.as_str()));

    let mut updates = Vec::new();
    if let Some((sid, old_name, new_name, desc_ids)) = def_ctx {
        let im_def_id = overlay.symbols.get(sid).and_then(|def_ov| {
            let same = |sv: &SymbolVersion| {
                sv.kind == def_ov.kind
                    && sv.namespace == def_ov.namespace
                    && sv.display_name == def_ov.display_name
                    && sv.parent_id.is_none() == def_ov.parent_id.is_none()
            };
            let idx = overlay_members
                .iter()
                .copied()
                .filter(|sv| same(sv))
                .position(|sv| sv.symbol_id == sid)?;
            imported_members
                .iter()
                .copied()
                .filter(|sv| same(sv))
                .nth(idx)
                .map(|sv| sv.symbol_id.clone())
        });
        let mut fallback_ids = BTreeSet::new();
        if let Some(im_def_id) = im_def_id {
            let mut queue = VecDeque::from([(sid.to_owned(), im_def_id)]);
            while let Some((ex_pid, im_pid)) = queue.pop_front() {
                let ex_children: Vec<_> = overlay_members
                    .iter()
                    .copied()
                    .filter(|sv| sv.parent_id.as_deref() == Some(ex_pid.as_str()))
                    .collect();
                let im_children: Vec<_> = imported_members
                    .iter()
                    .copied()
                    .filter(|sv| sv.parent_id.as_deref() == Some(im_pid.as_str()))
                    .collect();
                if ex_children.len() == im_children.len() {
                    for (ex, im) in ex_children.into_iter().zip(im_children) {
                        queue.push_back((ex.symbol_id.clone(), im.symbol_id.clone()));
                        if ex.display_name != im.display_name {
                            updates.push(ex.renamed(&im.display_name));
                        }
                    }
                } else {
                    fallback_ids.extend(ex_children.into_iter().map(|sv| sv.symbol_id.clone()));
                }
            }
        } else {
            fallback_ids.clone_from(desc_ids);
        }
        updates.extend(
            overlay_members
                .iter()
                .filter(|sv| fallback_ids.contains(&sv.symbol_id))
                .filter_map(|sv| fallback_child_rename(sv, old_name, new_name)),
        );
    }
    if let Some(impl_ids) = impl_caller_ids.filter(|ids| !ids.is_empty()) {
        let ex_impls: Vec<_> = overlay_members
            .iter()
            .copied()
            .filter(|sv| sv.kind == "impl")
            .collect();
        let im_impls: Vec<_> = imported_members
            .iter()
            .copied()
            .filter(|sv| sv.kind == "impl")
            .collect();
        if ex_impls.len() == im_impls.len() {
            updates.extend(
                ex_impls
                    .into_iter()
                    .zip(im_impls)
                    .filter(|(ex, im)| {
                        impl_ids.contains(&ex.symbol_id) && ex.display_name != im.display_name
                    })
                    .map(|(ex, im)| ex.renamed(&im.display_name)),
            );
        }
    }
    updates
}

//! Container staging, symbol creation, import updates, and multi-file rename refactoring.

use super::rename_reconcile::{collect_descendants, plan_caller_rewrites};
use crate::test_runner::{Materialization, ProjectionMode};
use crate::{
    SgpServer, ToolRequest, slug, str_param, string_list, test_runner, tx_param, write_file,
};
use sace_engine::{CommitError, LanguageAdapter, ObjectStore, TxHandle};
use sace_model::{Container, ContainerId, Diagnostic, SymbolId, SymbolVersion};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

struct RenameTarget<'a> {
    sid: &'a str,
    def_container_id: &'a str,
    old_name: &'a str,
    new_name: &'a str,
    ref_import_ids: &'a BTreeSet<SymbolId>,
}

struct PlannedSymbolImport {
    symbol: SymbolVersion,
    body: String,
    occurrences: usize,
    directly_refs_target: bool,
}

struct PlannedContainerImport {
    container_id: ContainerId,
    path: String,
    external_imports: Option<Vec<String>>,
    symbol_imports: Vec<PlannedSymbolImport>,
}

impl SgpServer {
    /// Deterministic fallback container id for a new path (`ctr_<path slug>`), used only when
    /// the adapter cannot import a scratch file (see [`Self::importer_ids`]).
    pub(crate) fn default_container_id(path: &str) -> String {
        format!("ctr_{}", slug(path))
    }

    /// The ids the adapter's OWN importer assigns to a file at `path` (and to the single
    /// declaration `body` in it): `body` (or an empty file) is parsed as `path`
    /// ([`LanguageAdapter::parse_in_memory`], else `import_files` over a scratch dir for
    /// adapters that need disk). Authored containers / symbols therefore get exactly the
    /// ids a later re-import (`sync_from_git` of the exported file) produces, so untouched
    /// callers keep resolving. `None` when the adapter cannot import (callers fall back).
    pub(crate) fn importer_ids(
        adapter: &dyn LanguageAdapter,
        path: &str,
        body: Option<(&str, &str, &str)>,
    ) -> Option<(String, Option<SymbolId>)> {
        sace_engine::validate_container_path(path).ok()?;
        let files = BTreeMap::from([(
            path.to_string(),
            body.map_or("", |(text, _, _)| text).to_string(),
        )]);
        let snap = write_file::parse_file(adapter, &files, path).ok()?;
        let cid = snap
            .containers
            .values()
            .find(|c| c.path_meta == path)?
            .container_id
            .clone();
        let sid = body.and_then(|(_, name, namespace)| {
            let live: Vec<&SymbolVersion> = snap
                .live_symbols()
                .map(|(_, sv)| sv)
                .filter(|sv| sv.container_id == cid)
                .collect();
            live.iter()
                .find(|sv| sv.display_name == name && sv.namespace == namespace)
                .or_else(|| live.iter().find(|sv| sv.display_name == name))
                .or_else(|| if live.len() == 1 { live.first() } else { None })
                .map(|sv| sv.symbol_id.clone())
        });
        Some((cid, sid))
    }

    /// Container `cid` at `tx.base + staged` (`None` when absent or deleted in the tx).
    pub(crate) fn staged_container(
        store: &dyn ObjectStore,
        tx: &TxHandle,
        cid: &str,
    ) -> Result<Option<Container>, String> {
        if tx.deleted_containers.contains(cid) {
            return Ok(None);
        }
        if let Some(c) = tx.container_writes.get(cid) {
            return Ok(Some(c.clone()));
        }
        let mut ids = BTreeSet::new();
        ids.insert(cid.to_string());
        Ok(store
            .get_containers_in_snapshot(&tx.base_snapshot_id, &ids)
            .map_err(|e| e.to_string())?
            .remove(cid))
    }

    /// Resolve a `container_id` (or `path`) parameter to a container id at `tx.base + staged`.
    pub(crate) fn resolve_container_param(
        store: &dyn ObjectStore,
        tx: &TxHandle,
        params: &Value,
    ) -> Result<String, String> {
        if let Some(cid) = str_param(params, "container_id") {
            return Ok(cid.to_string());
        }
        let Some(path) = str_param(params, "path") else {
            return Err("container_id (or path) is required".into());
        };
        let path = path.trim_start_matches("./");
        if let Some(c) = tx.container_writes.values().find(|c| c.path_meta == path) {
            return Ok(c.container_id.clone());
        }
        store
            .find_container_by_path_in_snapshot(&tx.base_snapshot_id, path)
            .map_err(|e| e.to_string())?
            .filter(|cid| !tx.deleted_containers.contains(cid))
            .ok_or_else(|| format!("no container owns path `{path}`"))
    }

    /// Plan the workspace of a staged `run_tests`: every container (`full`), or ONLY the
    /// containers changed since the imported root + the tx's touched containers + their
    /// callers, from an `O(k)` closure overlay (`delta`).
    pub(crate) fn plan_staged_run(
        &self,
        store: &dyn ObjectStore,
        tx_id: u64,
        mode: ProjectionMode,
    ) -> Result<Materialization, String> {
        let tx = self
            .commit_engine
            .active_tx(tx_id)
            .ok_or_else(|| format!("tx not found: {tx_id}"))?;
        let delta =
            test_runner::use_delta(store, &tx.base_snapshot_id, mode, self.repo_root.is_some())?;
        if delta && let Some(disk) = test_runner::root_snapshot_of(store, &tx.base_commit) {
            let mut extra = self
                .commit_engine
                .tx_touched_containers(store, tx_id)
                .map_err(|e| e.to_string())?;
            let mut callers: BTreeSet<SymbolId> = BTreeSet::new();
            for sid in tx.writes.keys() {
                callers.extend(
                    store
                        .reverse_callers_in_snapshot(&tx.base_snapshot_id, sid)
                        .map_err(|e| e.to_string())?,
                );
            }
            for sv in store
                .get_symbols_in_snapshot(&tx.base_snapshot_id, &callers)
                .map_err(|e| e.to_string())?
                .values()
            {
                extra.insert(sv.container_id.clone());
            }
            let engine = &self.commit_engine;
            if let Some(plan) =
                test_runner::plan_delta(store, &disk, &tx.base_snapshot_id, extra, &|seeds| {
                    engine
                        .tx_overlay_closure(store, tx_id, seeds)
                        .map_err(|e| e.to_string())
                })?
            {
                return Ok(plan);
            }
        }
        let snapshot = self
            .commit_engine
            .tx_overlay_snapshot(store, tx_id)
            .map_err(|e| e.to_string())?;
        let mut reference_paths = store
            .container_paths_in_snapshot(&tx.base_snapshot_id)
            .map_err(|e| e.to_string())?;
        if let Ok(base_commit) = store.get_commit(&tx.base_commit) {
            reference_paths.extend(test_runner::committed_reference_paths(store, &base_commit));
        }
        let mut plan = Materialization::full(snapshot, &reference_paths);
        if delta {
            plan.note = Some(test_runner::DELTA_FALLBACK_NOTE.to_string());
        }
        Ok(plan)
    }

    /// Refactoring `rename_symbol` (`update_references: true`): all-or-nothing. On any failure
    /// the tx is restored to its exact pre-call state.
    ///
    /// One deferred unit (#296): the definition, every caller and every import line are staged
    /// without a per-step check (each would see a half-applied rename), then the repository
    /// policy admits the whole rename ONCE and the tx is validated ONCE.
    pub(crate) fn rename_refactor(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
        sid: &str,
        new_name: &str,
        failure_detail: &mut Option<Value>,
    ) -> Result<Value, String> {
        // @sace-calls rename_refactor_inner
        let stage = self
            .commit_engine
            .begin_deferred(tx_id)
            .map_err(|e| e.to_string())?;
        let mut report = match self.rename_refactor_inner(
            store,
            adapter,
            tx_id,
            sid,
            new_name,
            failure_detail,
        ) {
            Ok(report) => report,
            Err(error) => {
                return Err(match self.commit_engine.abandon_deferred(stage) {
                    Ok(()) => error,
                    Err(restore) => {
                        format!("{error} (the tx could not be restored: {restore})")
                    }
                });
            }
        };
        let diags = self
            .commit_engine
            .finish_deferred(store, adapter, stage, true)
            .map_err(|e| Self::policy_tool_error(failure_detail, &e))?;
        report["advisory_diagnostics"] = json!(diags.unwrap_or_default());
        Ok(report)
    }

    fn is_import_or_reexport_symbol(sv: &SymbolVersion) -> bool {
        matches!(sv.kind.as_str(), "import" | "reexport" | "export")
            || sv.display_name.starts_with("__import_")
    }

    fn has_resolved_refs(sv: &SymbolVersion) -> bool {
        sv.refs.iter().any(|e| e.kind.is_resolved())
    }

    fn plan_container_imports(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx: &TxHandle,
        target: &RenameTarget<'_>,
        caller_ctrs: &BTreeSet<ContainerId>,
        planned_caller_ids: &BTreeSet<SymbolId>,
    ) -> Result<Vec<PlannedContainerImport>, String> {
        // @sace-calls is_import_or_reexport_symbol
        // @sace-calls has_resolved_refs
        use sace_engine::rename::rename_identifier_in_import_line;
        let mut planned = Vec::new();
        for cid in caller_ctrs {
            let Some(ctr) = Self::staged_container(store, tx, cid)? else {
                continue;
            };
            let mut ext_total = 0;
            let ext_lines: Vec<String> = ctr
                .external_imports
                .iter()
                .map(|line| {
                    let (l, n) = rename_identifier_in_import_line(
                        &ctr.language,
                        line,
                        target.old_name,
                        target.new_name,
                    );
                    ext_total += n;
                    l
                })
                .collect();
            let external_imports = (ext_total > 0).then_some(ext_lines);

            let members =
                crate::replace::live_members(store, &tx.base_snapshot_id, Some(tx), &ctr)?;
            let mut symbol_imports = Vec::new();
            for member in members {
                if member.symbol_id == target.sid
                    || !Self::is_import_or_reexport_symbol(&member)
                    || planned_caller_ids.contains(&member.symbol_id)
                {
                    continue;
                }
                let directly_refs_target = target.ref_import_ids.contains(&member.symbol_id);
                if (cid == target.def_container_id || Self::has_resolved_refs(&member))
                    && !directly_refs_target
                {
                    continue;
                }
                let (body, occurrences) = adapter.rename_symbol_body(
                    &member.language,
                    &member.body,
                    target.old_name,
                    target.new_name,
                    false,
                )?;
                if occurrences > 0 {
                    symbol_imports.push(PlannedSymbolImport {
                        symbol: member,
                        body,
                        occurrences,
                        directly_refs_target,
                    });
                }
            }

            if external_imports.is_some() || !symbol_imports.is_empty() {
                planned.push(PlannedContainerImport {
                    container_id: cid.clone(),
                    path: ctr.path_meta,
                    external_imports,
                    symbol_imports,
                });
            }
        }
        Ok(planned)
    }

    fn check_rename_stage_budget(
        tx: &TxHandle,
        limit: usize,
        sid: &str,
        planned_callers: &[(SymbolVersion, String, usize)],
        planned_imports: &[PlannedContainerImport],
        descendant_ids: &BTreeSet<SymbolId>,
    ) -> Result<(), String> {
        let mut new_sym_ids: BTreeSet<&str> = BTreeSet::new();
        if !tx.writes.contains_key(sid) {
            new_sym_ids.insert(sid);
        }
        for (caller, _, _) in planned_callers {
            if !tx.writes.contains_key(&caller.symbol_id) {
                new_sym_ids.insert(&caller.symbol_id);
            }
        }
        for desc_id in descendant_ids {
            if !tx.writes.contains_key(desc_id) {
                new_sym_ids.insert(desc_id);
            }
        }
        let mut import_sym_count = 0usize;
        let mut new_ctr_writes = 0usize;
        for plan in planned_imports {
            if plan.external_imports.is_some()
                && !tx.container_writes.contains_key(&plan.container_id)
            {
                new_ctr_writes += 1;
            }
            for imp in &plan.symbol_imports {
                import_sym_count += 1;
                if !tx.writes.contains_key(&imp.symbol.symbol_id) {
                    new_sym_ids.insert(&imp.symbol.symbol_id);
                }
            }
        }
        let new_writes = new_sym_ids.len() + new_ctr_writes;
        if tx.staged_len() + new_writes > limit {
            return Err(format!(
                "rename_symbol would stage {new_writes} more items ({} callers, {import_sym_count} import symbols, {new_ctr_writes} containers) and exceed the per-tx limit of {limit}",
                planned_callers.len()
            ));
        }
        Ok(())
    }

    fn stage_planned_imports(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
        sid: &str,
        planned_imports: Vec<PlannedContainerImport>,
    ) -> Result<(Vec<Value>, Vec<Diagnostic>), CommitError> {
        let mut updated_imports = Vec::new();
        let mut diags = Vec::new();
        let mut staged_ref_imports: Vec<SymbolVersion> = Vec::new();
        let mut sym_import_ctrs = 0usize;
        for plan in planned_imports {
            let mut entry = serde_json::Map::new();
            entry.insert("container_id".into(), json!(plan.container_id));
            entry.insert("path".into(), json!(plan.path));
            if let Some(imports) = plan.external_imports {
                diags.extend(self.commit_engine.stage_update_container_imports(
                    store,
                    adapter,
                    tx_id,
                    plan.container_id.clone(),
                    imports.clone(),
                )?);
                entry.insert("external_imports".into(), json!(imports));
            }
            if !plan.symbol_imports.is_empty() {
                sym_import_ctrs += 1;
                let mut sym_reports = Vec::new();
                for imp in plan.symbol_imports {
                    let mut next = imp.symbol.clone();
                    next.body = imp.body;
                    next.rehash();
                    diags.extend(self.commit_engine.stage_write(
                        store,
                        adapter,
                        tx_id,
                        next.clone(),
                        BTreeSet::new(),
                    )?);
                    if imp.directly_refs_target {
                        staged_ref_imports.push(next);
                    }
                    sym_reports.push(json!({
                        "symbol_id": imp.symbol.symbol_id,
                        "name": imp.symbol.display_name,
                        "kind": imp.symbol.kind,
                        "occurrences": imp.occurrences,
                    }));
                }
                entry.insert("symbols".into(), Value::Array(sym_reports));
            }
            updated_imports.push(Value::Object(entry));
        }
        if sym_import_ctrs > 1 {
            for sym in staged_ref_imports {
                let needs_relink = self
                    .commit_engine
                    .active_tx(tx_id)
                    .and_then(|tx| tx.writes.get(&sym.symbol_id))
                    .is_some_and(|staged| !Self::references(staged, sid));
                if needs_relink {
                    diags.extend(self.commit_engine.stage_write(
                        store,
                        adapter,
                        tx_id,
                        sym,
                        BTreeSet::new(),
                    )?);
                }
            }
        }
        Ok((updated_imports, diags))
    }

    fn rename_refactor_inner(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
        sid: &str,
        new_name: &str,
        failure_detail: &mut Option<Value>,
    ) -> Result<Value, String> {
        // @sace-calls is_import_or_reexport_symbol
        // @sace-calls plan_container_imports
        // @sace-calls check_rename_stage_budget
        // @sace-calls stage_planned_imports
        // @sace-calls collect_descendants
        // @sace-calls plan_caller_rewrites
        // @sace-calls stage_caller_rewrites
        // @sace-calls reconcile_renamed_containers
        use sace_engine::rename::is_identifier;
        let tx = self
            .commit_engine
            .active_tx(tx_id)
            .ok_or_else(|| format!("tx not found: {tx_id}"))?;
        let load = |id: &str| -> Result<Option<SymbolVersion>, String> {
            match tx.writes.get(id) {
                Some(staged) => Ok(Some(staged.clone())),
                None => store
                    .get_symbol_in_snapshot(&tx.base_snapshot_id, id)
                    .map_err(|e| e.to_string()),
            }
        };
        let def = load(sid)?
            .filter(|sv| sv.alive)
            .ok_or_else(|| format!("symbol not found: {sid}"))?;
        let old_name = def.display_name.clone();
        if !is_identifier(&def.language, new_name) {
            return Err(format!(
                "rename_symbol: `{new_name}` is not a valid {} identifier (pass update_references: false for a metadata-only rename)",
                def.language
            ));
        }
        if old_name == new_name {
            return Err(format!(
                "rename_symbol: `{sid}` is already named `{new_name}`"
            ));
        }
        let mut caller_ids = store
            .reverse_callers_in_snapshot(&tx.base_snapshot_id, sid)
            .map_err(|e| e.to_string())?;
        for (id, sv) in &tx.writes {
            if sv.alive && Self::references(sv, sid) {
                caller_ids.insert(id.clone());
            } else {
                caller_ids.remove(id);
            }
        }
        caller_ids.remove(sid);
        let (mut regular_callers, mut ref_import_ids, mut caller_ctrs) =
            (Vec::new(), BTreeSet::new(), BTreeSet::new());
        for id in &caller_ids {
            if let Some(sv) = load(id)?.filter(|sv| sv.alive && Self::references(sv, sid)) {
                caller_ctrs.insert(sv.container_id.clone());
                if Self::is_import_or_reexport_symbol(&sv) {
                    ref_import_ids.insert(sv.symbol_id.clone());
                } else {
                    regular_callers.push(sv);
                }
            }
        }
        let descendant_ids = collect_descendants(store, tx, &def.container_id, sid)?;
        let (def_body, def_occurrences) =
            adapter.rename_symbol_body(&def.language, &def.body, &old_name, new_name, true)?;
        let mut unchanged_callers = Vec::new();
        let planned_callers = plan_caller_rewrites(
            adapter,
            regular_callers,
            &old_name,
            new_name,
            &mut unchanged_callers,
        )?;
        let planned_caller_ids: BTreeSet<SymbolId> = planned_callers
            .iter()
            .map(|(c, _, _)| c.symbol_id.clone())
            .collect();
        let target = RenameTarget {
            sid,
            def_container_id: &def.container_id,
            old_name: &old_name,
            new_name,
            ref_import_ids: &ref_import_ids,
        };
        let planned_imports = Self::plan_container_imports(
            store,
            adapter,
            tx,
            &target,
            &caller_ctrs,
            &planned_caller_ids,
        )?;
        Self::check_rename_stage_budget(
            tx,
            self.commit_engine.max_staged_per_tx(),
            sid,
            &planned_callers,
            &planned_imports,
            &descendant_ids,
        )?;

        let mut renamed = def.renamed(new_name);
        renamed.body = def_body;
        renamed.rehash();
        let mut diags = self
            .commit_engine
            .stage_write(store, adapter, tx_id, renamed, BTreeSet::new())
            .map_err(|e| Self::policy_tool_error(failure_detail, &e))?;
        let (updated_imports, import_diags) = self
            .stage_planned_imports(store, adapter, tx_id, sid, planned_imports)
            .map_err(|e| Self::policy_tool_error(failure_detail, &e))?;
        diags.extend(import_diags);

        let (updated_callers, impl_caller_ctrs, caller_diags) =
            self.stage_caller_rewrites(store, adapter, tx_id, planned_callers, failure_detail)?;
        diags.extend(caller_diags);
        let (updated_children, child_diags) = self.reconcile_renamed_containers(
            store,
            adapter,
            tx_id,
            &def.container_id,
            (sid, &old_name, new_name, &descendant_ids),
            &impl_caller_ctrs,
            failure_detail,
        )?;
        diags.extend(child_diags);
        let updated_child_ids: BTreeSet<&str> = updated_children
            .iter()
            .filter_map(|item| item["symbol_id"].as_str())
            .collect();
        unchanged_callers.retain(|entry| {
            entry["symbol_id"]
                .as_str()
                .is_none_or(|id| !updated_child_ids.contains(id))
        });

        Ok(json!({
            "staged": true, "renamed_symbol": sid, "old_name": old_name, "new_name": new_name,
            "update_references": true, "definition_occurrences": def_occurrences,
            "updated_callers": updated_callers, "updated_children": updated_children,
            "unchanged_callers": unchanged_callers, "updated_imports": updated_imports,
            "intermediate_step_diagnostics": diags.len(),
        }))
    }

    pub(crate) fn handle_container_and_create_tool(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        req: &ToolRequest,
        include_refs: bool,
        failure_detail: &mut Option<Value>,
    ) -> Result<Value, String> {
        match req.tool.as_str() {
            "create_container" => {
                let tx_id = tx_param(&req.params);
                let path = str_param(&req.params, "path")
                    .unwrap_or_default()
                    .trim_start_matches("./")
                    .to_string();
                // Explicit > the adapter's mapping for this path (polyglot router: by extension) > default.
                let language = str_param(&req.params, "language").map_or_else(
                    || {
                        adapter
                            .language_for_path(&path)
                            .unwrap_or_else(|| adapter.language().to_string())
                    },
                    ToString::to_string,
                );
                let kind = str_param(&req.params, "kind").unwrap_or("module");
                let ordering_sensitive = req
                    .params
                    .get("ordering_sensitive")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                string_list(&req.params, "external_imports").and_then(|imports| {
                    let cid = str_param(&req.params, "container_id").map_or_else(
                        || {
                            Self::importer_ids(adapter, &path, None)
                                .map_or_else(|| Self::default_container_id(&path), |(c, _)| c)
                        },
                        ToString::to_string,
                    );
                    let mut ctr = Container::new(
                        cid.clone(),
                        language,
                        kind,
                        path.clone(),
                        ordering_sensitive,
                    );
                    ctr.external_imports = imports.unwrap_or_default();
                    ctr.rehash();
                    self.commit_engine
                        .stage_create_container(store, tx_id, ctr)
                        .map(|()| json!({ "staged": true, "container_id": cid, "path": path }))
                        .map_err(|e| Self::policy_tool_error(failure_detail, &e))
                })
            }

            "delete_container" => {
                let tx_id = tx_param(&req.params);
                let cascade = req
                    .params
                    .get("cascade_symbols")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.commit_engine
                    .active_tx(tx_id)
                    .ok_or_else(|| format!("tx not found: {tx_id}"))
                    .and_then(|tx| Self::resolve_container_param(store, tx, &req.params))
                    .and_then(|cid| {
                        let diags = self
                            .commit_engine
                            .stage_delete_container(store, adapter, tx_id, cid.clone(), cascade)
                            .map_err(|e| Self::policy_tool_error(failure_detail, &e))?;
                        let tombstoned: Vec<&String> = self
                            .commit_engine
                            .active_tx(tx_id)
                            .map(|tx| {
                                tx.writes
                                    .iter()
                                    .filter(|(_, sv)| !sv.alive && sv.container_id == cid)
                                    .map(|(sid, _)| sid)
                                    .collect()
                            })
                            .unwrap_or_default();
                        Ok(json!({
                            "staged": true,
                            "container_id": cid,
                            "tombstoned": tombstoned,
                            "advisory_diagnostics": diags,
                        }))
                    })
            }

            "update_container_imports" => {
                // @sace-calls handle_update_container_imports
                handle_update_container_imports(self, store, adapter, req, failure_detail)
            }

            "create_symbol" => {
                self.handle_create_symbol(store, adapter, req, include_refs, failure_detail)
            }

            other => Err(format!("unknown container/create tool: {other}")),
        }
    }
}

fn handle_update_container_imports(
    server: &mut SgpServer,
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    req: &ToolRequest,
    failure_detail: &mut Option<Value>,
) -> Result<Value, String> {
    let tx_id = tx_param(&req.params);
    let confirm_clear = req
        .params
        .get("confirm_clear")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let replace = string_list(&req.params, "external_imports")?;
    let add = string_list(&req.params, "add")?.unwrap_or_default();
    let remove = string_list(&req.params, "remove")?.unwrap_or_default();

    let (cid, ctr, language, members) = {
        let tx = server
            .commit_engine
            .active_tx(tx_id)
            .ok_or_else(|| format!("tx not found: {tx_id}"))?;
        let cid = SgpServer::resolve_container_param(store, tx, &req.params)?;
        // Set by an edit that names only the file.
        if req.params.get("replaced_with").is_none()
            && let Some(old) = req.params.get("only_place_of").and_then(Value::as_str)
        {
            // @sace-calls check_one_place
            crate::edit_places::check_one_place(store, adapter, tx, &cid, old)?;
        }
        let ctr = SgpServer::staged_container(store, tx, &cid)?;
        let language = ctr
            .as_ref()
            .map_or_else(|| adapter.language().to_owned(), |c| c.language.clone());
        let members = match ctr.as_ref() {
            Some(c) => crate::replace::live_members(store, &tx.base_snapshot_id, Some(tx), c)?,
            None => Vec::new(),
        };
        (cid, ctr, language, members)
    };
    let current = ctr.as_ref().map(|c| c.external_imports.clone());
    // `external_imports: []` on a container that HAS imports is almost always an
    // agent that meant `add` / `remove`: refuse the wipe unless confirmed.
    if let (Some(rep), Some(cur)) = (&replace, &current)
        && rep.is_empty()
        && !cur.is_empty()
        && !confirm_clear
    {
        return Err(format!(
            "refusing to clear all {} external_imports of `{cid}` ({}); use `add` / `remove` to edit lines, or pass `confirm_clear: true` to really remove every import",
            cur.len(),
            cur.join(" | ")
        ));
    }
    let style = ctr.as_ref().and_then(|c| {
        crate::line_endings::detect_container_line_ending(&c.external_imports, &members)
    });
    let replace = replace.map(|lines| {
        lines
            .into_iter()
            .map(|line| crate::line_endings::normalize_to_style(&line, style))
            .collect::<Vec<_>>()
    });
    let add: Vec<String> = add
        .into_iter()
        .map(|line| crate::line_endings::normalize_to_style(&line, style))
        .collect();
    let base = replace.or(current).unwrap_or_default();
    let imports = if remove.is_empty() && add.is_empty() {
        base
    } else if language == sace_adapter_rs::LANGUAGE {
        sace_adapter_rs::imports::merge_rust_imports(&base, &members, &remove, &add)
    } else {
        let norm_trim = |s: &str| s.replace("\r\n", "\n").trim().to_owned();
        let mut out: Vec<String> = base
            .into_iter()
            .filter(|line| {
                let norm = norm_trim(line);
                !remove.iter().any(|r| norm_trim(r) == norm)
            })
            .collect();
        for line in add {
            let norm = norm_trim(&line);
            if !out.iter().any(|existing| norm_trim(existing) == norm) {
                out.push(line);
            }
        }
        out
    };
    if let (Some(old), Some(new)) = (
        req.params.get("only_place_of").and_then(Value::as_str),
        req.params.get("replaced_with").and_then(Value::as_str),
    ) {
        let tx = server
            .commit_engine
            .active_tx(tx_id)
            .ok_or_else(|| format!("tx not found: {tx_id}"))?;
        // @sace-calls check_import_edit
        crate::edit_places::check_import_edit(store, adapter, tx, &cid, &imports, old, new)?;
    }
    let before: BTreeSet<SymbolId> = server
        .commit_engine
        .active_tx(tx_id)
        .map(|tx| tx.writes.keys().cloned().collect())
        .unwrap_or_default();
    let diags = server
        .commit_engine
        .stage_update_container_imports(store, adapter, tx_id, cid.clone(), imports.clone())
        .map_err(|e| SgpServer::policy_tool_error(failure_detail, &e))?;
    let restaged: Vec<String> = server
        .commit_engine
        .active_tx(tx_id)
        .map(|tx| {
            tx.writes
                .keys()
                .filter(|k| !before.contains(*k))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    Ok(json!({
        "staged": true,
        "container_id": cid,
        "external_imports": imports,
        "restaged_symbols": restaged,
        "advisory_diagnostics": diags,
    }))
}

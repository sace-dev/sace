//! Container staging, symbol creation, import updates, and multi-file rename refactoring.

use crate::test_runner::{Materialization, ProjectionMode};
use crate::{
    SgpServer, ToolRequest, slug, str_param, string_list, test_runner, tx_param, write_file,
};
use sace_engine::{LanguageAdapter, ObjectStore, TxHandle};
use sace_model::{Container, ContainerId, Contract, SymbolId, SymbolVersion};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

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

    /// Derive authored metadata using the same container context as the importer.
    pub(crate) fn imported_creation(
        adapter: &dyn LanguageAdapter,
        mut overlay: sace_model::Snapshot,
        mut symbol: SymbolVersion,
        placement: &sace_engine::commit::SymbolPlacement,
    ) -> Option<SymbolVersion> {
        use sace_engine::commit::{SymbolPlacement, placement_ranks};

        let cid = &symbol.container_id;
        let container = overlay.containers.get_mut(cid)?;
        let path = container.path_meta.clone();
        if overlay.symbols.contains_key(&symbol.symbol_id) {
            return None;
        }
        let positioned = match placement {
            SymbolPlacement::End => None,
            SymbolPlacement::Before(anchor) => Some((anchor, false)),
            SymbolPlacement::After(anchor) => Some((anchor, true)),
        };
        if let Some((anchor, after)) = positioned {
            let members = container
                .members
                .iter()
                .filter_map(|id| overlay.symbols.get(id))
                .filter(|sv| sv.alive)
                .map(|sv| (sv.symbol_id.clone(), sv.clone()))
                .collect();
            let (rank, bumped) = placement_ranks(&members, cid, anchor, after).ok()?;
            symbol.order_rank = rank;
            for member in bumped {
                overlay.symbols.insert(member.symbol_id.clone(), member);
            }
        }
        let id = symbol.symbol_id.clone();
        container.members.push(id.clone());
        overlay.symbols.insert(id.clone(), symbol.clone());
        container.members.sort_by(|a, b| {
            (overlay.symbols[a].order_rank, a).cmp(&(overlay.symbols[b].order_rank, b))
        });
        let projected = adapter.project_container(&overlay, cid).ok()?;
        for rel in projected.files.keys() {
            sace_engine::validate_container_path(rel).ok()?;
        }
        let imported = write_file::parse_file(adapter, &projected.files, &path).ok()?;
        let mut matches = imported.symbols.values().filter(|candidate| {
            candidate.language == symbol.language
                // Importers can suffix duplicate names to represent existing source.
                // A create must keep the parsed name so the scope guard can reject it.
                && candidate.display_name == symbol.display_name
                && candidate.body == symbol.body
                && (candidate.symbol_id == id
                    || !overlay.symbols.contains_key(&candidate.symbol_id))
        });
        let candidate = matches.next()?;
        matches.next().is_none().then(|| candidate.clone())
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

    fn rename_refactor_inner(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
        sid: &str,
        new_name: &str,
        failure_detail: &mut Option<Value>,
    ) -> Result<Value, String> {
        use sace_engine::rename::{is_identifier, rename_identifier_in_import_line};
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

        // Every live dependent at tx.base + staged: indexed reverse callers of the base, minus
        // staged versions that no longer reference it, plus staged symbols that now do.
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
        let mut callers: Vec<SymbolVersion> = Vec::new();
        for id in &caller_ids {
            if let Some(sv) = load(id)?.filter(|sv| sv.alive && Self::references(sv, sid)) {
                callers.push(sv);
            }
        }
        let new_writes = callers
            .iter()
            .map(|c| c.symbol_id.as_str())
            .chain(std::iter::once(sid))
            .filter(|id| !tx.writes.contains_key(*id))
            .count();
        let limit = self.commit_engine.max_staged_per_tx();
        if tx.staged_len() + new_writes > limit {
            return Err(format!(
                "rename_symbol would stage {new_writes} more symbols ({} callers) and exceed the per-tx limit of {limit}",
                callers.len()
            ));
        }

        // 1. The definition: name AND its own body.
        let (def_body, def_occurrences) =
            adapter.rename_symbol_body(&def.language, &def.body, &old_name, new_name, true)?;
        let mut renamed = def.renamed(new_name);
        renamed.body = def_body;
        renamed.rehash();
        let mut diags = self
            .commit_engine
            .stage_write(store, adapter, tx_id, renamed, BTreeSet::new())
            .map_err(|e| Self::policy_tool_error(failure_detail, &e))?;

        // 2. Every caller body (refs + contract re-extracted by stage_write).
        let mut updated_callers = Vec::new();
        let mut unchanged_callers = Vec::new();
        let mut caller_ctrs: BTreeSet<ContainerId> = BTreeSet::new();
        for caller in callers {
            caller_ctrs.insert(caller.container_id.clone());
            let (body, n) = adapter.rename_symbol_body(
                &caller.language,
                &caller.body,
                &old_name,
                new_name,
                false,
            )?;
            if n == 0 {
                unchanged_callers.push(json!({
                    "symbol_id": caller.symbol_id,
                    "name": caller.display_name,
                    "reason": "no textual occurrence of the old name (aliased import or cross-language contract)",
                }));
                continue;
            }
            let mut next = caller.clone();
            next.body = body;
            next.rehash();
            diags.extend(
                self.commit_engine
                    .stage_write(store, adapter, tx_id, next, BTreeSet::new())
                    .map_err(|e| Self::policy_tool_error(failure_detail, &e))?,
            );
            updated_callers.push(json!({
                "symbol_id": caller.symbol_id,
                "name": caller.display_name,
                "container_id": caller.container_id,
                "occurrences": n,
            }));
        }

        // 3. Verbatim import lines of the callers' containers (`use crate::m::Old;`,
        //    `import { old } from "./m.js"`, `from .m import old`).
        let mut updated_imports = Vec::new();
        for cid in caller_ctrs {
            let ctr = {
                let tx = self
                    .commit_engine
                    .active_tx(tx_id)
                    .ok_or_else(|| format!("tx not found: {tx_id}"))?;
                Self::staged_container(store, tx, &cid)?
            };
            let Some(ctr) = ctr else { continue };
            let mut n_total = 0;
            let imports: Vec<String> = ctr
                .external_imports
                .iter()
                .map(|line| {
                    let (l, n) =
                        rename_identifier_in_import_line(&ctr.language, line, &old_name, new_name);
                    n_total += n;
                    l
                })
                .collect();
            if n_total == 0 {
                continue;
            }
            diags.extend(
                self.commit_engine
                    .stage_update_container_imports(
                        store,
                        adapter,
                        tx_id,
                        cid.clone(),
                        imports.clone(),
                    )
                    .map_err(|e| Self::policy_tool_error(failure_detail, &e))?,
            );
            updated_imports.push(json!({
                "container_id": cid,
                "path": ctr.path_meta,
                "external_imports": imports,
            }));
        }
        // Per-step diagnostics would see half-applied edits (e.g. the renamed definition before
        // its callers): `rename_refactor` reports one validation of the tx as a whole instead.
        Ok(json!({
            "staged": true,
            "renamed_symbol": sid,
            "old_name": old_name,
            "new_name": new_name,
            "update_references": true,
            "definition_occurrences": def_occurrences,
            "updated_callers": updated_callers,
            "unchanged_callers": unchanged_callers,
            "updated_imports": updated_imports,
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
                let tx_id = tx_param(&req.params);
                let confirm_clear = req
                    .params
                    .get("confirm_clear")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let lists = string_list(&req.params, "external_imports").and_then(|replace| {
                    let add = string_list(&req.params, "add")?.unwrap_or_default();
                    let remove = string_list(&req.params, "remove")?.unwrap_or_default();
                    Ok((replace, add, remove))
                });
                lists.and_then(|(replace, add, remove)| {
                    let (cid, current) = {
                        let tx = self
                            .commit_engine
                            .active_tx(tx_id)
                            .ok_or_else(|| format!("tx not found: {tx_id}"))?;
                        let cid = Self::resolve_container_param(store, tx, &req.params)?;
                        let current =
                            Self::staged_container(store, tx, &cid)?.map(|c| c.external_imports);
                        (cid, current)
                    };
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
                    let mut imports = replace.or(current).unwrap_or_default();
                    imports.retain(|line| !remove.iter().any(|r| r.trim() == line.trim()));
                    for line in add {
                        if !imports.iter().any(|l| l.trim() == line.trim()) {
                            imports.push(line);
                        }
                    }
                    let before: BTreeSet<SymbolId> = self
                        .commit_engine
                        .active_tx(tx_id)
                        .map(|tx| tx.writes.keys().cloned().collect())
                        .unwrap_or_default();
                    let diags = self
                        .commit_engine
                        .stage_update_container_imports(store, adapter, tx_id, cid.clone(), imports.clone())
                        .map_err(|e| Self::policy_tool_error(failure_detail, &e))?;
                    let restaged: Vec<String> = self
                        .commit_engine
                        .active_tx(tx_id)
                        .map(|tx| tx.writes.keys().filter(|k| !before.contains(*k)).cloned().collect())
                        .unwrap_or_default();
                    Ok(json!({
                        "staged": true,
                        "container_id": cid,
                        "external_imports": imports,
                        "restaged_symbols": restaged,
                        "advisory_diagnostics": diags,
                    }))
                })
            }

            "create_symbol" => {
                let tx_id = tx_param(&req.params);
                let placement = sace_engine::commit::SymbolPlacement::from_anchors(
                    str_param(&req.params, "before_symbol_id"),
                    str_param(&req.params, "after_symbol_id"),
                )
                .map_err(|e| e.to_string());
                let body = str_param(&req.params, "body")
                    .unwrap_or_default()
                    .to_string();
                self.commit_engine
                    .active_tx(tx_id)
                    .ok_or_else(|| format!("tx not found: {tx_id}"))
                    .and_then(|tx| {
                        let cid = Self::resolve_container_param(store, tx, &req.params)?;
                        let language = Self::staged_container(store, tx, &cid)?
                            .map_or_else(|| adapter.language().to_string(), |c| c.language);
                        // Adapter parse (falls back to explicit metadata when unsupported).
                        let parsed = match adapter.parse_symbol_in_language(&language, &body) {
                            Ok(p) if !p.ok => {
                                let detail = p.syntax_error.map_or_else(String::new, |e| {
                                    format!(" (line {}: {})", e.line, e.message)
                                });
                                return Err(format!("create_symbol: body is not one parseable declaration{detail}"));
                            }
                            Ok(p) => p,
                            Err(_) => sace_engine::ParsedSymbol::default(),
                        };
                        let pick = |key: &str, parsed_v: Option<String>, default: &str| {
                            str_param(&req.params, key)
                                .map(ToString::to_string)
                                .or(parsed_v)
                                .unwrap_or_else(|| default.to_string())
                        };
                        let display_name = pick("display_name", parsed.display_name.clone(), "");
                        if display_name.is_empty() {
                            return Err("create_symbol: display_name is required (adapter could not infer it)".into());
                        }
                        let kind = pick("kind", parsed.kind.clone(), "symbol");
                        let namespace = pick("namespace", parsed.namespace.clone(), "value");
                        let visibility = pick("visibility", parsed.visibility.clone(), "exported");
                        let fallback_id = || {
                            let h = sace_model::sha256_hex(
                                format!(
                                    "create_symbol\0{}\0{tx_id}\0{}\0{cid}\0{namespace}\0{display_name}",
                                    tx.agent_id, tx.base_commit
                                )
                                .as_bytes(),
                            );
                            format!("sym_{}_{}", slug(&display_name), &h[..12])
                        };
                        let explicit_scope = str_param(&req.params, "display_name").is_some()
                            || str_param(&req.params, "namespace").is_some();
                        let taken = |sid: &str| {
                            tx.writes.contains_key(sid)
                                || store
                                    .get_symbol_in_snapshot(&tx.base_snapshot_id, sid)
                                    .ok()
                                    .flatten()
                                    .is_some()
                        };
                        let symbol_id = if let Some(sid) = str_param(&req.params, "symbol_id") {
                            sid.to_string()
                        } else if explicit_scope {
                            fallback_id()
                        } else {
                            // Importer-scheme id (matches a later re-import of the file),
                            // unless that permanent id is already taken (e.g. a tombstone).
                            let path = Self::staged_container(store, tx, &cid)?
                                .map(|c| c.path_meta)
                                .unwrap_or_default();
                            let parsed_meta = Some((body.as_str(), display_name.as_str(), namespace.as_str()));
                            Self::importer_ids(adapter, &path, parsed_meta)
                                .and_then(|(_, sid)| sid)
                                .filter(|sid| !taken(sid))
                                .unwrap_or_else(fallback_id)
                        };
                        let contract = parsed
                            .contract
                            .clone()
                            .unwrap_or_else(|| Contract::new(language.clone(), body.clone()));
                        let contract_override = str_param(&req.params, "contract_surface")
                            .map(|surface| Contract::new(language.clone(), surface));
                        let order_rank = self
                            .commit_engine
                            .next_order_rank(store, tx_id, &cid)
                            .map_err(|e| e.to_string())?;
                        let mut sv = SymbolVersion {
                            symbol_id,
                            alive: true,
                            language,
                            kind,
                            display_name,
                            namespace,
                            container_id: cid,
                            parent_id: None,
                            visibility,
                            body: body.clone(),
                            // The adapter-parsed doc comment / docstring (same rule as import);
                            // `stage_create_symbol` re-syncs it from `analyze_symbol_with_doc`.
                            doc: parsed.doc.clone().unwrap_or_default(),
                            contract,
                            refs: BTreeSet::new(),
                            order_rank,
                            body_hash: String::new(),
                            version_hash: String::new(),
                            body_commit: String::new(),
                            meta_commit: String::new(),
                            last_commit: String::new(),
                            sym_ver: 0,
                            source_line: None,
                        };
                        let mut canonical_rank = None;
                        if let Ok(placement) = &placement
                            && let Ok(overlay) = self.commit_engine.tx_overlay_closure(
                                store, tx_id, &BTreeSet::from([sv.container_id.clone()]),
                            )
                            && let Some(imported) = Self::imported_creation(
                                adapter, overlay, sv.clone(), placement,
                            )
                        {
                            if !explicit_scope && str_param(&req.params, "symbol_id").is_none()
                                && !taken(&imported.symbol_id)
                            {
                                sv.symbol_id = imported.symbol_id;
                            }
                            canonical_rank = Some(imported.order_rank);
                            if str_param(&req.params, "display_name").is_none() {
                                sv.display_name = imported.display_name;
                            }
                            if str_param(&req.params, "kind").is_none() {
                                sv.kind = imported.kind;
                            }
                            if str_param(&req.params, "namespace").is_none() {
                                sv.namespace = imported.namespace;
                            }
                            if str_param(&req.params, "visibility").is_none() {
                                sv.visibility = imported.visibility;
                            }
                            // Some adapters pack structural data into the rank. Keep the
                            // provisional rank when the importer would move this declaration.
                            if imported.order_rank >= sv.order_rank {
                                sv.order_rank = imported.order_rank;
                            }
                            sv.parent_id = imported.parent_id;
                            sv.doc = imported.doc;
                            sv.contract = imported.contract;
                        }
                        sv.rehash();
                        Ok((sv, contract_override, canonical_rank))
                    })
                    .and_then(|(sv, contract_override, canonical_rank)| {
                        let sid = sv.symbol_id.clone();
                        let meta = json!({
                            "symbol_id": sid,
                            "display_name": sv.display_name,
                            "kind": sv.kind,
                            "namespace": sv.namespace,
                            "visibility": sv.visibility,
                            "container_id": sv.container_id,
                            "order_rank": sv.order_rank,
                        });
                        let placement = placement?;
                        let diags = self
                            .commit_engine
                            .stage_create_symbol_with_order(
                                store,
                                adapter,
                                tx_id,
                                sv,
                                contract_override,
                                (&placement, canonical_rank),
                            )
                            .map_err(|e| Self::policy_tool_error(failure_detail, &e))?;
                        let mut out = Self::staged_result(
                            &self.commit_engine,
                            tx_id,
                            &sid,
                            &diags,
                            include_refs,
                        );
                        let staged_rank = self
                            .commit_engine
                            .active_tx(tx_id)
                            .and_then(|tx| tx.writes.get(&sid))
                            .map(|sv| sv.order_rank);
                        if let (Value::Object(o), Value::Object(m)) = (&mut out, meta) {
                            o.extend(m);
                            if let Some(rank) = staged_rank {
                                o.insert("order_rank".into(), json!(rank));
                            }
                        }
                        Ok(out)
                    })
            }

            other => Err(format!("unknown container/create tool: {other}")),
        }
    }
}

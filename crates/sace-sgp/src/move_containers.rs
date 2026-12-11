//! `move_containers` / `plan_move_containers`: atomic bulk file moves planned by the language
//! adapter ([`LanguageAdapter::plan_move_containers`]) and staged here with the generic
//! container / symbol primitives. Language-agnostic: every language rule lives in the adapter.

use crate::{SgpServer, str_param, tx_param};
use sace_engine::{
    CommitEngine, ContainerMoveRequest, LanguageAdapter, MemberIndex, MovePlan, ObjectStore,
    StoreError, TxHandle,
};
use sace_model::{Container, ContainerId, Snapshot};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

/// A language with at most this many containers is planned over all of its symbols.
const WHOLE_SLICE_CONTAINERS: usize = 1024;

/// Threads of the importer scan: the store's default read-connection count.
const SCAN_WORKERS: usize = 4;

/// File stems that other files may import by naming only their directory.
const DIRECTORY_ENTRY_STEMS: [&str; 3] = ["index", "mod", "__init__"];

#[expect(clippy::disallowed_methods, reason = "opt-in move timing only")]
fn candidate_timing_start() -> Option<Instant> {
    (std::env::var("SACE_MOVE_TIMINGS").as_deref() == Ok("1")).then(Instant::now)
}

/// `moves: [{from_path, to_path}, ...]` (non-empty, every path non-empty).
pub(crate) fn parse_moves(params: &Value) -> Result<Vec<ContainerMoveRequest>, String> {
    let items = params
        .get("moves")
        .and_then(Value::as_array)
        .ok_or("`moves` must be a non-empty array of {from_path, to_path}")?;
    if items.is_empty() {
        return Err("`moves` must be a non-empty array of {from_path, to_path}".into());
    }
    items
        .iter()
        .map(|m| {
            let from = str_param(m, "from_path").unwrap_or_default().trim();
            let to = str_param(m, "to_path").unwrap_or_default().trim();
            if from.is_empty() || to.is_empty() {
                return Err(format!("every move needs from_path and to_path, got {m}"));
            }
            Ok(ContainerMoveRequest {
                from_path: from.trim_start_matches("./").to_string(),
                to_path: to.trim_start_matches("./").to_string(),
            })
        })
        .collect()
}

/// The module name other files write to reach `path`, and for a directory entry file the
/// directory whose files can also reach it as `.` / `..`.
fn referenced_as(path: &str) -> (Option<&str>, Option<&str>) {
    let (directory, file) = path.rsplit_once('/').unwrap_or(("", path));
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    let stem = stem.strip_suffix(".d").unwrap_or(stem);
    if !DIRECTORY_ENTRY_STEMS.contains(&stem) {
        return (Some(stem).filter(|s| !s.is_empty()), None);
    }
    let name = directory.rsplit('/').next().filter(|s| !s.is_empty());
    (name, Some(directory))
}

/// Containers with a symbol body naming a moved module or needing a move advisory. A large
/// repository may have no body index, so scan for all candidates in one pass with bounded memory.
fn text_importers(
    store: &dyn ObjectStore,
    base: &str,
    slice: &BTreeMap<&ContainerId, &Container>,
    names: &BTreeSet<&str>,
    advisory_candidate: Option<fn(&str) -> bool>,
) -> Result<BTreeSet<ContainerId>, StoreError> {
    if names.is_empty() && advisory_candidate.is_none() {
        return Ok(BTreeSet::new());
    }
    let ids: Vec<&ContainerId> = slice.keys().copied().collect();
    let next = AtomicUsize::new(0);
    let is_candidate = |body: &str| {
        names.iter().any(|name| body.contains(name))
            || advisory_candidate.is_some_and(|matches| matches(body))
    };
    let scan = || -> Result<BTreeSet<ContainerId>, StoreError> {
        let mut out = BTreeSet::new();
        while let Some(&id) = ids.get(next.fetch_add(1, Ordering::Relaxed)) {
            let members = store.container_members_in_snapshot(base, id)?;
            if members.iter().any(|sv| is_candidate(&sv.body)) {
                out.insert(id.clone());
            }
        }
        Ok(out)
    };
    std::thread::scope(|scope| {
        let workers: Vec<_> = (1..SCAN_WORKERS.min(ids.len()))
            .map(|_| scope.spawn(scan))
            .collect();
        let mut out = scan()?;
        for worker in workers {
            out.extend(
                worker
                    .join()
                    .map_err(|_| StoreError::Backend("importer scan panicked".into()))??,
            );
        }
        Ok(out)
    })
}

/// The containers a move can rewrite: the moved ones, everything the tx has staged (absent from
/// the base indexes), every graph importer of a moved symbol, and every container whose text
/// names a moved module or may yield an advisory even without naming it.
fn move_candidates(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    slice: &BTreeMap<&ContainerId, &Container>,
    moves: &[ContainerMoveRequest],
    advisory_candidate: Option<fn(&str) -> bool>,
) -> Result<BTreeSet<ContainerId>, StoreError> {
    let base = &tx.base_snapshot_id;
    let (mut selected, mut names, mut directories) =
        (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
    let mut callers = BTreeSet::new();
    for (id, container) in slice {
        let path = container.path_meta.as_str();
        let is_moved = moves.iter().any(|m| {
            let from = m.from_path.trim_end_matches('/');
            path.strip_prefix(from)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        });
        if !is_moved {
            continue;
        }
        selected.insert((*id).clone());
        let (name, directory) = referenced_as(path);
        names.extend(name);
        directories.extend(directory);
        for member in store.container_members_in_snapshot(base, id)? {
            callers.extend(store.reverse_callers_in_snapshot(base, &member.symbol_id)?);
        }
    }
    let importers = store.get_symbols_in_snapshot(base, &callers)?;
    selected.extend(importers.into_values().map(|sv| sv.container_id));
    selected.extend(tx.writes.values().map(|sv| sv.container_id.clone()));
    selected.extend(tx.container_writes.keys().cloned());
    for (id, container) in slice {
        let beside_entry = directories.iter().any(|directory: &&str| {
            directory.is_empty()
                || container
                    .path_meta
                    .strip_prefix(*directory)
                    .is_some_and(|rest| rest.starts_with('/'))
        });
        let in_header = container
            .external_imports
            .iter()
            .any(|line| names.iter().any(|name| line.contains(name)));
        if beside_entry || in_header {
            selected.insert((*id).clone());
        }
    }
    let start = candidate_timing_start();
    selected.extend(text_importers(
        store,
        base,
        slice,
        &names,
        advisory_candidate,
    )?);
    if let Some(start) = start {
        eprintln!(
            "sace_move candidate_scan_ms={} containers={} selected={}",
            start.elapsed().as_millis(),
            slice.len(),
            selected.len()
        );
    }
    Ok(selected)
}

/// The staged view the adapter plans over. Every `language` container is present, so paths
/// resolve and collide as they will after the move, but in a large repository only the
/// containers with relevant bodies or advisory candidates carry their symbols.
fn move_overlay(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    containers: &BTreeMap<ContainerId, Container>,
    language: &str,
    moves: &[ContainerMoveRequest],
    advisory_candidate: Option<fn(&str) -> bool>,
) -> Result<Snapshot, String> {
    let slice: BTreeMap<&ContainerId, &Container> = containers
        .iter()
        .filter(|(_, c)| c.language == language)
        .collect();
    let whole = slice.len() <= WHOLE_SLICE_CONTAINERS;
    let selected: BTreeSet<ContainerId> = if whole {
        slice.keys().map(|id| (*id).clone()).collect()
    } else {
        let mut found = move_candidates(store, tx, &slice, moves, advisory_candidate)
            .map_err(|e| format!("find importers: {e}"))?;
        found.retain(|id| slice.contains_key(id));
        found
    };
    let mut overlay =
        CommitEngine::tx_overlay_containers(store, tx, &selected).map_err(|e| e.to_string())?;
    for (id, container) in slice {
        if !selected.contains(id) {
            let mut stub = container.clone();
            stub.members.clear();
            overlay.containers.insert(id.clone(), stub);
        }
    }
    Ok(overlay)
}

/// Enrich an adapter's unsupported `plan_move_containers` error with the owning language name and
/// actionable workflow guidance before any tx changes are staged.
fn format_plan_move_error(
    language: &str,
    err: String,
    failure_detail: &mut Option<Value>,
) -> String {
    let lower = err.to_ascii_lowercase();
    let unsupported = lower.contains("does not support plan_move_containers")
        || (lower.contains("plan_move_containers")
            && (lower.contains("unsupported")
                || lower.contains("not supported")
                || lower.contains("unknown method")
                || lower.contains("not implemented")));
    if !unsupported {
        return err;
    }
    let fix_hint = format!(
        "Use `move_symbol` to move declarations between existing containers, or move `{language}` files manually in one transaction: stage the destination with `write_file` (or `create_container` + `move_symbol`), update referencing files, and remove the old container with `delete_container`."
    );
    *failure_detail = Some(json!({
        "code": "unsupported_move_adapter",
        "language": language,
        "capability": "plan_move_containers",
        "fix_hint": fix_hint,
    }));
    format!(
        "bulk file move (`move_containers` / `plan_move_containers`) is not supported by the `{language}` language adapter ({err}). `move_containers` moves whole files and rewrites cross-file references, whereas `move_symbol` moves individual declarations between existing files. Fallback for `{language}` files: stage the new path with `write_file` (or `create_container` + `move_symbol`), update any referencing files, and remove the old file with `delete_container` in the same transaction."
    )
}

/// `raw: true` plan: every container `moves` names relocates verbatim, whatever its language
/// (same header, member bodies and symbol ids; no importer, `mod` declaration or path is
/// rewritten), planned by [`sace_engine::plan_verbatim_moves`] over every staged container. Use
/// it where the owning adapter cannot plan the move (e.g. a Rust file moving to another crate);
/// fix the references in the same transaction.
fn raw_move_plan(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    containers: &BTreeMap<ContainerId, Container>,
    moves: &[ContainerMoveRequest],
) -> Result<(Snapshot, MovePlan), String> {
    // @sace-calls plan_verbatim_moves
    let plan = sace_engine::plan_verbatim_moves(containers.values(), moves, &|_, _| Ok(()))
        .map_err(|e| format!("raw move: {e}"))?;
    let ids: BTreeMap<&str, &ContainerId> = containers
        .values()
        .map(|c| (c.path_meta.as_str(), &c.container_id))
        .collect();
    let relocated: BTreeSet<ContainerId> = plan
        .container_renames
        .iter()
        .filter_map(|r| ids.get(r.from_path.as_str()).map(|id| (*id).clone()))
        .collect();
    let overlay =
        CommitEngine::tx_overlay_containers(store, tx, &relocated).map_err(|e| e.to_string())?;
    Ok((overlay, plan))
}

impl SgpServer {
    /// `tools/list` entries of the bulk-move tools.
    pub(crate) fn move_tool_schemas() -> Value {
        let moves = json!({
            "type": "array",
            "minItems": 1,
            "items": {
                "type": "object",
                "required": ["from_path", "to_path"],
                "properties": {
                    "from_path": { "type": "string", "description": "Container path (or a directory prefix the adapter expands)" },
                    "to_path": { "type": "string" }
                }
            }
        });
        let raw = json!({ "type": "boolean", "default": false, "description": "Relocate the files verbatim in any language (same header, bodies and symbol ids; nothing that refers to them is rewritten), e.g. a Rust file moving to another crate. Fails if a target path exists" });
        json!([
            { "name": "move_containers", "description": "Atomic bulk file / namespace move: the adapter plans new paths + headers and every caller's rewritten imports / bodies; unless dry_run=true, all of it is staged in tx_id all-or-nothing. Returns the plan incl. advisory external_file_edits, dynamic_string_warnings, runtime_persistence_warnings to review before commit. Checked at commit / preview_tx; validate: true also checks now", "inputSchema": { "type": "object", "required": ["tx_id", "moves"], "properties": { "tx_id": { "type": "integer" }, "moves": moves, "dry_run": { "type": "boolean", "description": "Only return the plan; stage nothing" }, "raw": raw, "validate": { "type": "boolean", "default": false } } } },
            { "name": "plan_move_containers", "description": "Dry run of move_containers against tx_id's base + staged edits; stages nothing", "inputSchema": { "type": "object", "required": ["tx_id", "moves"], "properties": { "tx_id": { "type": "integer" }, "moves": moves, "raw": raw } } }
        ])
    }

    /// `move_containers {tx_id, moves, dry_run?, raw?}` (`plan_move_containers` forces `dry_run`).
    /// `raw: true` relocates the files verbatim in any language ([`raw_move_plan`]) instead of
    /// asking the owning adapter to plan the move and rewrite references.
    pub(crate) fn move_containers(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        params: &Value,
        force_dry_run: bool,
        failure_detail: &mut Option<Value>,
    ) -> Result<Value, String> {
        let tx_id = tx_param(params);
        let dry_run = force_dry_run
            || params
                .get("dry_run")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let validate = match params.get("validate") {
            None | Some(Value::Null) => false,
            Some(value) => value.as_bool().ok_or("`validate` must be a boolean")?,
        };
        let raw = match params.get("raw") {
            None | Some(Value::Null) => false,
            Some(value) => value.as_bool().ok_or("`raw` must be a boolean")?,
        };
        let moves = parse_moves(params)?;
        let tx = self
            .commit_engine
            .active_tx(tx_id)
            .ok_or_else(|| format!("tx not found: {tx_id}"))?;
        let mut containers: BTreeMap<_, _> = store
            .list_containers_in_snapshot(&tx.base_snapshot_id, "")
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|c| (c.container_id.clone(), c))
            .collect();
        containers.extend(tx.container_writes.clone());
        containers.retain(|cid, _| !tx.deleted_containers.contains(cid));
        // @sace-calls raw_move_plan
        let (overlay, plan) = if raw {
            raw_move_plan(store, tx, &containers, &moves)?
        } else {
            let language = sace_engine::router::move_language(containers.values(), &moves)?;
            let overlay = move_overlay(
                store,
                tx,
                &containers,
                &language,
                &moves,
                adapter.move_advisory_candidate(&language),
            )?;
            let plan = adapter
                .plan_move_containers(&overlay, &moves)
                .map_err(|err| format_plan_move_error(&language, err, failure_detail))?;
            (overlay, plan)
        };
        let paths: BTreeSet<&str> = containers.values().map(|c| c.path_meta.as_str()).collect();
        for rename in &plan.container_renames {
            if paths.contains(rename.to_path.as_str()) {
                return Err(format!(
                    "`{}` -> `{}`: a container already exists at the target path",
                    rename.from_path, rename.to_path
                ));
            }
        }
        validate_plan_prefix_collisions(&paths, &plan)?;
        if dry_run {
            return Ok(json!({ "dry_run": true, "staged": false, "plan": plan }));
        }
        // One deferred unit (#281, #296): every step is re-analysed but never checked on its own
        // (a 44-crate move ran one `cargo check` per moved symbol); the finished move is admitted
        // by the repository policy ONCE and, on `validate: true`, validated ONCE. `commit` /
        // `preview_tx` always check it.
        let stage = self
            .commit_engine
            .begin_deferred(tx_id)
            .map_err(|e| e.to_string())?;
        let applied = self.apply_move_plan(store, adapter, tx_id, &overlay, &plan, failure_detail);
        // The whole language slice is not needed past staging: never hold it across a check.
        drop(overlay);
        let staged = match applied {
            Ok(staged) => staged,
            Err(e) => {
                return Err(match self.commit_engine.abandon_deferred(stage) {
                    Ok(()) => format!("move_containers rolled back: {e}"),
                    Err(restore) => {
                        format!(
                            "move_containers failed: {e} (the tx could not be restored: {restore})"
                        )
                    }
                });
            }
        };
        // What a `commit` would report now (intermediate per-step states see half moves).
        let diags = self
            .commit_engine
            .finish_deferred(store, adapter, stage, validate)
            .map_err(|e| {
                format!(
                    "move_containers rolled back: {}",
                    Self::policy_tool_error(failure_detail, &e)
                )
            })?;
        let mut out = json!({
            "dry_run": false,
            "staged": true,
            "plan": plan,
            "validated": diags.is_some(),
            "advisory_diagnostics": diags.unwrap_or_default(),
        });
        if let (Value::Object(o), Value::Object(s)) = (&mut out, staged) {
            o.extend(s);
        }
        Ok(out)
    }

    /// Stage `plan` into `tx_id` (the caller restores the checkpoint on `Err`): per moved
    /// container a create at the new path, every live member moved there (with its rewritten
    /// body), then all rewritten imports, moved/rewritten symbols, emptied container deletes,
    /// and face reanalyses staged in ONE batch call.
    fn apply_move_plan(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
        overlay: &Snapshot,
        plan: &MovePlan,
        failure_detail: &mut Option<Value>,
    ) -> Result<Value, String> {
        let by_path: BTreeMap<&str, &Container> = overlay
            .containers
            .values()
            .map(|c| (c.path_meta.as_str(), c))
            .collect();
        let index = MemberIndex::new(overlay);
        let moving: BTreeSet<&str> = plan
            .container_renames
            .iter()
            .map(|r| r.from_path.as_str())
            .collect();
        let mut draft = MoveStageDraft::default();
        self.collect_move_renames(
            store,
            adapter,
            tx_id,
            &by_path,
            &index,
            plan,
            failure_detail,
            &mut draft,
        )?;
        self.collect_move_file_rewrites(tx_id, overlay, &by_path, &moving, plan, &mut draft)?;
        let (step_diags, reanalysed) = if draft.import_updates.is_empty()
            && draft.delete_containers.is_empty()
            && draft.reanalyse_ctrs.is_empty()
        {
            let diags = self
                .commit_engine
                .stage_writes(store, adapter, tx_id, draft.batch_writes)
                .map_err(|e| {
                    format!(
                        "stage move writes: {}",
                        Self::policy_tool_error(failure_detail, &e)
                    )
                })?;
            (diags, Vec::new())
        } else {
            self.commit_engine
                .stage_move_batch(
                    store,
                    adapter,
                    tx_id,
                    draft.batch_writes,
                    draft.import_updates,
                    draft.delete_containers,
                    &draft.reanalyse_ctrs,
                )
                .map_err(|e| {
                    format!(
                        "stage move batch: {}",
                        Self::policy_tool_error(failure_detail, &e)
                    )
                })?
        };
        Ok(json!({
            "reanalysed_symbols": reanalysed,
            "moved_containers": draft.moved,
            "rewritten_files": draft.rewritten,
            "intermediate_diagnostics": step_diags.len(),
        }))
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "collects moved container creates and symbol writes across rename entries"
    )]
    fn collect_move_renames(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
        by_path: &BTreeMap<&str, &Container>,
        index: &MemberIndex<'_>,
        plan: &MovePlan,
        failure_detail: &mut Option<Value>,
        draft: &mut MoveStageDraft,
    ) -> Result<(), String> {
        for r in &plan.container_renames {
            let old = by_path
                .get(r.from_path.as_str())
                .ok_or_else(|| format!("no container at `{}`", r.from_path))?;
            if by_path.contains_key(r.to_path.as_str()) {
                return Err(format!(
                    "`{}` -> `{}`: a container already exists at the target path",
                    r.from_path, r.to_path
                ));
            }
            let new_cid = Self::importer_ids(adapter, &r.to_path, None)
                .map_or_else(|| Self::default_container_id(&r.to_path), |(c, _)| c);
            let mut ctr = Container::new(
                new_cid.clone(),
                old.language.clone(),
                old.kind.clone(),
                r.to_path.clone(),
                old.ordering_sensitive,
            );
            ctr.external_imports = r
                .external_imports
                .clone()
                .unwrap_or_else(|| old.external_imports.clone());
            ctr.rehash();
            self.commit_engine
                .stage_create_container(store, tx_id, ctr)
                .map_err(|e| {
                    format!(
                        "create `{}`: {}",
                        r.to_path,
                        Self::policy_tool_error(failure_detail, &e)
                    )
                })?;
            let bodies: BTreeMap<&str, &str> = r
                .symbol_rewrites
                .iter()
                .map(|w| (w.symbol_id.as_str(), w.body.as_str()))
                .collect();
            let mut members = Vec::new();
            for sv in index.live(&old.container_id) {
                let mut next = sv.moved(new_cid.as_str());
                if let Some(body) = bodies.get(sv.symbol_id.as_str()) {
                    next.body = (*body).to_string();
                }
                if let Some(name) = plan.symbol_names.get(&sv.symbol_id) {
                    next.display_name.clone_from(name);
                }
                next.rehash();
                let touched: BTreeSet<String> = [old.container_id.clone(), new_cid.clone()]
                    .into_iter()
                    .collect();
                draft
                    .staged_by_id
                    .insert(sv.symbol_id.clone(), next.clone());
                draft.batch_writes.push((next, touched));
                members.push(sv.symbol_id.clone());
            }
            draft.delete_containers.push(old.container_id.clone());
            draft.reanalyse_ctrs.insert(new_cid.clone());
            draft.moved.push(json!({
                "from_path": r.from_path, "to_path": r.to_path,
                "old_container_id": old.container_id, "new_container_id": new_cid, "moved_symbols": members,
            }));
        }
        Ok(())
    }
    fn collect_move_file_rewrites(
        &self,
        tx_id: u64,
        overlay: &Snapshot,
        by_path: &BTreeMap<&str, &Container>,
        moving: &BTreeSet<&str>,
        plan: &MovePlan,
        draft: &mut MoveStageDraft,
    ) -> Result<(), String> {
        for f in &plan.file_rewrites {
            let ctr = by_path
                .get(f.path.as_str())
                .ok_or_else(|| format!("no container at `{}`", f.path))?;
            if moving.contains(f.path.as_str()) {
                return Err(format!(
                    "`{}` is both moved and rewritten in place; put its edits in container_renames",
                    f.path
                ));
            }
            let mut imports_changed = false;
            if let Some(imports) = &f.external_imports
                && *imports != ctr.external_imports
            {
                draft
                    .import_updates
                    .push((ctr.container_id.clone(), imports.clone()));
                imports_changed = true;
            }
            let mut symbols = Vec::new();
            for w in &f.symbol_rewrites {
                let tx = self
                    .commit_engine
                    .active_tx(tx_id)
                    .ok_or_else(|| format!("tx not found: {tx_id}"))?;
                let current = match draft
                    .staged_by_id
                    .get(&w.symbol_id)
                    .or_else(|| tx.writes.get(&w.symbol_id))
                {
                    Some(staged) => staged.clone(),
                    None => overlay
                        .symbols
                        .get(&w.symbol_id)
                        .cloned()
                        .ok_or_else(|| format!("symbol not found: {}", w.symbol_id))?,
                };
                if !current.alive || current.container_id != ctr.container_id {
                    return Err(format!(
                        "`{}` is not a live member of `{}`",
                        w.symbol_id, f.path
                    ));
                }
                let name = plan.symbol_names.get(&w.symbol_id);
                if current.body == w.body && name.is_none() {
                    continue;
                }
                let mut next = current;
                next.body.clone_from(&w.body);
                if let Some(name) = name {
                    next.display_name.clone_from(name);
                }
                next.rehash();
                draft.staged_by_id.insert(w.symbol_id.clone(), next.clone());
                draft.batch_writes.push((next, BTreeSet::new()));
                symbols.push(w.symbol_id.clone());
            }
            if imports_changed {
                draft.reanalyse_ctrs.insert(ctr.container_id.clone());
            }
            draft.rewritten.push(json!({
                "path": f.path, "container_id": ctr.container_id,
                "imports_changed": imports_changed, "rewritten_symbols": symbols,
            }));
        }
        Ok(())
    }
}

/// Reject any move plan that creates a file-vs-directory prefix collision across the full
/// polyglot snapshot (e.g. moving `src/a.ts` -> `docs/guide.md/a.ts` when `docs/guide.md` exists,
/// or moving a file onto an existing directory prefix).
fn validate_plan_prefix_collisions(
    existing_paths: &BTreeSet<&str>,
    plan: &MovePlan,
) -> Result<(), String> {
    let moving: BTreeSet<&str> = plan
        .container_renames
        .iter()
        .map(|r| r.from_path.as_str())
        .collect();
    let dests: BTreeSet<&str> = plan
        .container_renames
        .iter()
        .map(|r| r.to_path.as_str())
        .collect();
    let mut final_paths: BTreeSet<&str> = existing_paths
        .iter()
        .copied()
        .filter(|path| !moving.contains(*path))
        .collect();
    final_paths.extend(dests.iter().copied());
    for &path in &final_paths {
        let mut cursor = path;
        while let Some((parent, _)) = cursor.rsplit_once('/') {
            if final_paths.contains(parent) && (dests.contains(path) || dests.contains(parent)) {
                return Err(format!(
                    "move_containers: path `{path}` collides with container `{parent}`"
                ));
            }
            cursor = parent;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::format_plan_move_error;
    use crate::{SgpServer, ToolRequest};
    use sace_adapter_md::{MarkdownAdapter, MarkdownOverlay};
    use sace_engine::{LanguageAdapter, MemoryStore, RouterAdapter};
    use sace_model::Snapshot;
    use serde_json::{Value, json};

    fn markdown_snapshot(files: &[(&str, &str)]) -> Snapshot {
        let mut merged = Snapshot::default();
        for (path, content) in files {
            let part = MarkdownAdapter::new()
                .parse_in_memory(path, content)
                .expect("parse markdown");
            merged.containers.extend(part.containers);
            merged.symbols.extend(part.symbols);
        }
        MarkdownAdapter::new().relink(&mut merged, None, None);
        merged
    }

    fn run_markdown_move_flow(adapter: &dyn LanguageAdapter) {
        let base = markdown_snapshot(&[
            (
                "README.md",
                "# Home\n\nSee [guide](docs/guide.md#install).\n",
            ),
            (
                "docs/guide.md",
                "# Guide\n\n## Install\n\nBack to [home](../README.md).\n",
            ),
        ]);
        let (mut store, _) = MemoryStore::init_with_root(base, "main");
        let mut server = SgpServer::new(3, 64);

        let call = |srv: &mut SgpServer, st: &mut MemoryStore, tool: &str, params: Value| {
            let reply = srv.handle(
                st,
                adapter,
                &ToolRequest {
                    session_id: "agent".into(),
                    tool: tool.into(),
                    params,
                },
            );
            assert!(reply.ok, "{tool} failed: {}", reply.result);
            reply.result
        };

        let tx = call(&mut server, &mut store, "begin_tx", json!({}))["tx_id"]
            .as_u64()
            .expect("tx_id");
        let moves = json!([{ "from_path": "docs/guide.md", "to_path": "docs/guides/guide.md" }]);
        let dry = call(
            &mut server,
            &mut store,
            "move_containers",
            json!({ "tx_id": tx, "moves": moves, "dry_run": true }),
        );
        assert_eq!(dry["dry_run"], json!(true));
        assert_eq!(dry["staged"], json!(false));
        assert_eq!(
            dry["plan"]["container_renames"][0]["to_path"],
            json!("docs/guides/guide.md")
        );

        let staged = call(
            &mut server,
            &mut store,
            "move_containers",
            json!({ "tx_id": tx, "moves": moves, "dry_run": false, "validate": true }),
        );
        assert_eq!(staged["staged"], json!(true));
        assert_eq!(staged["validated"], json!(true));
        let _ = call(&mut server, &mut store, "commit", json!({ "tx_id": tx }));

        let (_, head) = store.head_snapshot("main").expect("head snapshot");
        let guide = head
            .containers
            .values()
            .find(|c| c.path_meta == "docs/guides/guide.md")
            .expect("moved guide container");
        let readme = head
            .containers
            .values()
            .find(|c| c.path_meta == "README.md")
            .expect("README container");
        let guide_text = adapter
            .project_container(&head, &guide.container_id)
            .expect("project guide")
            .files["docs/guides/guide.md"]
            .clone();
        let readme_text = adapter
            .project_container(&head, &readme.container_id)
            .expect("project readme")
            .files["README.md"]
            .clone();
        assert!(
            guide_text.contains("[home](../../README.md)"),
            "{guide_text}"
        );
        assert!(
            readme_text.contains("[guide](docs/guides/guide.md#install)"),
            "{readme_text}"
        );
    }

    #[test]
    fn unsupported_adapter_error_guides_agent_before_staging() {
        let mut detail = None;
        let msg = format_plan_move_error(
            "sql",
            "adapter `sql` does not support plan_move_containers".into(),
            &mut detail,
        );
        for needle in [
            "`sql`",
            "does not support plan_move_containers",
            "move_symbol",
            "write_file",
            "delete_container",
        ] {
            assert!(msg.contains(needle), "missing `{needle}` in: {msg}");
        }
        assert_eq!(detail.as_ref().unwrap()["language"], json!("sql"));
        assert_eq!(
            detail.as_ref().unwrap()["code"],
            json!("unsupported_move_adapter")
        );

        let mut other_detail = None;
        let passthrough = format_plan_move_error(
            "markdown",
            "duplicate move destination `docs/a.md`".into(),
            &mut other_detail,
        );
        assert_eq!(passthrough, "duplicate move destination `docs/a.md`");
        assert!(other_detail.is_none());
    }

    #[test]
    fn markdown_move_dry_run_and_commit_work_standalone_and_via_overlay() {
        run_markdown_move_flow(&MarkdownAdapter::new());
        let overlay = MarkdownOverlay::new(Box::new(RouterAdapter::new()), MarkdownAdapter::new());
        run_markdown_move_flow(&overlay);
    }
}

#[cfg(test)]
#[path = "move_containers_tests.rs"]
mod gate2_complexity_tests;

#[derive(Default)]
struct MoveStageDraft {
    batch_writes: Vec<(sace_model::SymbolVersion, BTreeSet<String>)>,
    staged_by_id: BTreeMap<String, sace_model::SymbolVersion>,
    import_updates: Vec<(String, Vec<String>)>,
    delete_containers: Vec<String>,
    reanalyse_ctrs: BTreeSet<String>,
    moved: Vec<Value>,
    rewritten: Vec<Value>,
}

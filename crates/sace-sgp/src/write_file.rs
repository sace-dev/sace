//! `write_file` (#240): stage a WHOLE file in one call. The adapter imports `content` exactly as
//! `sync_from_git` would, and the resulting canonical container + symbols are staged atomically:
//! a new file is created with the importer's ids; `overwrite: true` on an existing file stages
//! ONLY the symbols whose content or order changed, so untouched symbols keep symbol-level MVCC.
//! Compiler-backed diagnostics are opt-in at staging. Commit and preview still validate.

use crate::{SgpServer, str_param, test_runner};
use sace_engine::{CommitError, InMemoryParseError, LanguageAdapter, ObjectStore, TxHandle};
use sace_model::{Container, ContainerId, Snapshot, SymbolId, SymbolVersion};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;

mod shared_container;

/// `fix_hint` of a `container_exists` refusal.
const EXISTS_HINT: &str =
    "File already exists; use edit(path, old, new) for targeted changes or set overwrite: true.";

/// Validated `write_file` arguments.
struct WriteFileRequest {
    tx_id: u64,
    path: String,
    content: String,
    overwrite: bool,
    validate: bool,
}

impl WriteFileRequest {
    /// Parse and validate the arguments: `Err((code, message))` on a missing or malformed one.
    fn parse(params: &Value) -> Result<Self, (&'static str, String)> {
        let invalid = |message: &str| ("invalid_params", format!("write_file: {message}"));
        let tx_id = params
            .get("tx_id")
            .and_then(Value::as_u64)
            .ok_or_else(|| invalid("tx_id is required"))?;
        let path = str_param(params, "path")
            .unwrap_or_default()
            .trim()
            .trim_start_matches("./")
            .to_string();
        sace_engine::validate_container_path(&path)
            .map_err(|error| ("invalid_path", format!("write_file: {error}")))?;
        let content = str_param(params, "content")
            .ok_or_else(|| invalid("content (the whole file text) is required"))?
            .to_string();
        let flag = |name: &str| match params.get(name) {
            None | Some(Value::Null) => Ok(false),
            Some(value) => value
                .as_bool()
                .ok_or_else(|| invalid(&format!("{name} must be a boolean"))),
        };
        Ok(Self {
            tx_id,
            path,
            content,
            overwrite: flag("overwrite")?,
            validate: flag("validate")?,
        })
    }
}

/// Why staging stopped (the tx is restored before it is reported).
enum Failure {
    /// An engine refusal (policy, scope collision, stage limit, ...).
    Commit(CommitError),
    /// A `write_file` refusal: `(code, message)`.
    Refused(&'static str, String),
}

impl From<CommitError> for Failure {
    fn from(error: CommitError) -> Self {
        Self::Commit(error)
    }
}

/// One existing (or tombstoned) record rewritten from its imported version.
struct Rewrite {
    next: SymbolVersion,
    /// Body / doc / visibility / name / kind / namespace / parent changed.
    content: bool,
    /// `order_rank` changed (the container's order is touched).
    rank: bool,
    /// A tombstone brought back to life (e.g. a file deleted earlier and written again).
    revived: bool,
}

/// Every write of one `write_file` call, computed before anything is staged.
#[derive(Default)]
struct Plan {
    path: String,
    container_id: ContainerId,
    language: String,
    /// The importer's container, for a new file.
    create_container: Option<Container>,
    /// New `external_imports` of an overwritten file whose header changed.
    imports: Option<Vec<String>>,
    deletes: Vec<SymbolVersion>,
    rewrites: Vec<Rewrite>,
    creates: Vec<SymbolVersion>,
    unchanged: Vec<SymbolId>,
    /// `{symbol_id, name, kind, namespace}` of the file's symbols, in file order.
    symbols: Vec<Value>,
}

/// Merge a machine-readable `code` (and an optional `fix_hint`) into the failed call's result.
fn fail(detail: &mut Option<Value>, code: &str, hint: Option<&str>, error: String) -> String {
    let mut extra = match detail.take() {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    extra.insert("code".into(), json!(code));
    if let Some(hint) = hint {
        extra.insert("fix_hint".into(), json!(hint));
    }
    *detail = Some(Value::Object(extra));
    error
}

/// The `code` reported for an engine refusal.
fn commit_error_code(error: &CommitError) -> &'static str {
    match error {
        CommitError::PolicyDenied(_) => "policy_denied",
        CommitError::StageLimitExceeded { .. } => "stage_limit",
        CommitError::InvalidPath(_) => "invalid_path",
        _ => "stage_failed",
    }
}

/// The live container owning `path` at `tx.base + staged`, if any.
fn existing_container(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    path: &str,
) -> Result<Option<Container>, String> {
    if let Some(staged) = tx
        .container_writes
        .values()
        .find(|c| c.path_meta == path && !tx.deleted_containers.contains(&c.container_id))
    {
        return Ok(Some(staged.clone()));
    }
    let Some(cid) = store
        .find_container_by_path_in_snapshot(&tx.base_snapshot_id, path)
        .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    Ok(SgpServer::staged_container(store, tx, &cid)?.filter(|c| c.path_meta == path))
}

/// The partial snapshot `import_files` yields for a checkout holding exactly `files`, parsing
/// `path` (`files[path]`): in memory through [`LanguageAdapter::parse_in_memory`], and only when
/// the adapter reports [`InMemoryParseError::RequiresDisk`] (an external sidecar) by writing
/// `files` to a scratch root and importing `path` there.
pub(crate) fn parse_file(
    adapter: &dyn LanguageAdapter,
    files: &BTreeMap<String, String>,
    path: &str,
) -> Result<Snapshot, String> {
    let content = files.get(path).map_or("", String::as_str);
    match adapter.parse_in_memory(path, content) {
        Ok(snapshot) => return Ok(snapshot),
        Err(InMemoryParseError::Failed(error)) => return Err(error),
        Err(InMemoryParseError::RequiresDisk) => {}
    }
    let scratch = test_runner::ScratchDir::create()?;
    for (rel, text) in files {
        sace_engine::validate_container_path(rel).map_err(|e| e.to_string())?;
        let file = scratch.path().join(rel);
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("scratch directory: {e}"))?;
        }
        fs::write(&file, text).map_err(|e| format!("scratch file: {e}"))?;
    }
    adapter.import_files(&scratch.path().to_string_lossy(), &[path.to_string()])
}

/// Import `content` as `path` through the adapter (in memory, or in a scratch root when the
/// adapter needs disk, exactly like a Git sync): the canonical container and its live symbols in
/// `(order_rank, symbol_id)` order.
fn import_file(
    adapter: &dyn LanguageAdapter,
    path: &str,
    content: &str,
) -> Result<(Container, Vec<SymbolVersion>), String> {
    let files = BTreeMap::from([(path.to_string(), content.to_string())]);
    let imported = parse_file(adapter, &files, path)
        .map_err(|e| format!("write_file: the adapter could not import `{path}`: {e}"))?;
    let container = imported
        .containers
        .values()
        .find(|c| c.path_meta == path)
        .cloned()
        .ok_or_else(|| {
            format!(
                "write_file: no adapter imported `{path}` (an unsupported path, or content the \
                 adapter skips: empty, binary or oversized)"
            )
        })?;
    let mut symbols: Vec<SymbolVersion> = imported
        .symbols
        .into_values()
        .filter(|sv| sv.alive && sv.container_id == container.container_id)
        .collect();
    symbols.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
    Ok((container, symbols))
}

/// The record of `sid` at `tx.base + staged` (live or tombstone), if any.
fn stored_record(
    store: &dyn ObjectStore,
    tx: &TxHandle,
    sid: &str,
) -> Result<Option<SymbolVersion>, Failure> {
    if let Some(staged) = tx.writes.get(sid) {
        return Ok(Some(staged.clone()));
    }
    store
        .get_symbol_in_snapshot(&tx.base_snapshot_id, sid)
        .map_err(|e| Failure::Refused("stage_failed", e.to_string()))
}

/// Whether `next` differs from `current` in anything but `order_rank`.
fn content_changed(current: &SymbolVersion, next: &SymbolVersion) -> bool {
    current.alive != next.alive
        || current.body != next.body
        || current.doc != next.doc
        || current.visibility != next.visibility
        || current.kind != next.kind
        || current.display_name != next.display_name
        || current.namespace != next.namespace
        || current.parent_id != next.parent_id
        || current.container_id != next.container_id
}

/// Surviving symbols that must be staged with `order_touched` so `reconcile_members` places
/// overwritten symbols in the caller's exact `target_order`:
/// 1. Any surviving symbol whose position in `current_members` disagrees with `target_order`.
/// 2. The first surviving symbol following each newly created or revived symbol in `target_order`
///    (so `reconcile_members` inserts the added symbol before it rather than at EOF).
fn order_anchor_ids(
    current_members: &[SymbolId],
    target_order: &[(SymbolId, bool)],
) -> BTreeSet<SymbolId> {
    let mut anchors = BTreeSet::new();
    let surviving_target: Vec<&SymbolId> = target_order
        .iter()
        .filter_map(|(sid, surviving)| surviving.then_some(sid))
        .collect();
    let surviving_set: BTreeSet<&SymbolId> = surviving_target.iter().copied().collect();
    let surviving_current: Vec<&SymbolId> = current_members
        .iter()
        .filter(|sid| surviving_set.contains(sid))
        .collect();
    if surviving_current.len() == surviving_target.len() {
        for (cur, tgt) in surviving_current.iter().zip(&surviving_target) {
            if cur != tgt {
                anchors.insert((*tgt).clone());
            }
        }
    } else {
        anchors.extend(surviving_target.into_iter().cloned());
    }
    let mut saw_added = false;
    for (sid, surviving) in target_order {
        if !surviving {
            saw_added = true;
        } else if saw_added {
            anchors.insert(sid.clone());
            saw_added = false;
        }
    }
    anchors
}

/// `base` carrying the imported content and position. Provenance and `sym_ver` are kept;
/// `stage_write` re-extracts refs and contract when the body changed.
fn rewrite_record(
    base: &SymbolVersion,
    imported: &SymbolVersion,
    cid: &str,
    parent_id: Option<SymbolId>,
) -> SymbolVersion {
    let mut next = base.clone();
    next.alive = true;
    next.container_id = cid.to_string();
    next.language.clone_from(&imported.language);
    next.kind.clone_from(&imported.kind);
    next.display_name.clone_from(&imported.display_name);
    next.namespace.clone_from(&imported.namespace);
    next.parent_id = parent_id;
    next.visibility.clone_from(&imported.visibility);
    next.body.clone_from(&imported.body);
    next.doc.clone_from(&imported.doc);
    next.order_rank = imported.order_rank;
    next.rehash();
    next
}

/// Imported id -> staged id: the same id when it is live in the file, else a live record of the
/// same `(parent, namespace, name, kind)` (a file first written with explicit ids keeps them).
///
/// The parent is compared after mapping, so a member only matches a record under the staged id
/// its own parent maps to: two same-named members of different parents (`new` in two `impl`
/// blocks, `render` in two classes) never take each other's id (issue #296). Parents are
/// therefore matched before their members.
fn match_ids(
    existing: &BTreeMap<SymbolId, SymbolVersion>,
    symbols: &[SymbolVersion],
) -> BTreeMap<SymbolId, SymbolId> {
    let mut ids: BTreeMap<SymbolId, SymbolId> = symbols
        .iter()
        .filter(|sv| existing.contains_key(&sv.symbol_id))
        .map(|sv| (sv.symbol_id.clone(), sv.symbol_id.clone()))
        .collect();
    // Nesting depth through imported parents (bounded, so a malformed cycle terminates).
    let depth = |sv: &SymbolVersion| -> usize {
        let mut depth = 0;
        let mut parent = sv.parent_id.as_ref();
        while let Some(id) = parent {
            if depth >= symbols.len() {
                break;
            }
            depth += 1;
            parent = symbols
                .iter()
                .find(|other| &other.symbol_id == id)
                .and_then(|other| other.parent_id.as_ref());
        }
        depth
    };
    let mut ordered: Vec<&SymbolVersion> = symbols.iter().collect();
    ordered.sort_by_cached_key(|sv| depth(sv));
    for sv in ordered {
        if ids.contains_key(&sv.symbol_id) {
            continue;
        }
        let parent = sv.parent_id.as_ref().map(|p| ids.get(p).unwrap_or(p));
        let reuse = existing
            .values()
            .find(|old| {
                !ids.values().any(|id| id == &old.symbol_id)
                    && old.parent_id.as_ref() == parent
                    && old.namespace == sv.namespace
                    && old.display_name == sv.display_name
                    && old.kind == sv.kind
            })
            .map_or_else(|| sv.symbol_id.clone(), |old| old.symbol_id.clone());
        ids.insert(sv.symbol_id.clone(), reuse);
    }
    ids
}

impl SgpServer {
    /// `write_file`: import `content` as `path` and stage it all-or-nothing (see the module docs).
    /// Fails closed with a `code`: `invalid_params`, `invalid_path`, `tx_not_found`,
    /// `container_exists` (+ `fix_hint`), `parse_failed`, `language_mismatch`, `symbol_exists`,
    /// `policy_denied`, `stage_limit` or `stage_failed`; on any failure the tx is unchanged.
    pub(crate) fn write_file_tool(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        params: &Value,
        detail: &mut Option<Value>,
    ) -> Result<Value, String> {
        let request = WriteFileRequest::parse(params)
            .map_err(|(code, error)| fail(detail, code, None, error))?;
        let tx_id = request.tx_id;
        let current = {
            let Some(tx) = self.commit_engine.active_tx(tx_id) else {
                return Err(fail(
                    detail,
                    "tx_not_found",
                    None,
                    format!("tx not found: {tx_id}"),
                ));
            };
            existing_container(store, tx, &request.path)
                .map_err(|error| fail(detail, "stage_failed", None, error))?
        };
        if current.is_some() && !request.overwrite {
            return Err(fail(
                detail,
                "container_exists",
                Some(EXISTS_HINT),
                format!("write_file: `{}` already exists", request.path),
            ));
        }
        let (imported, symbols) = import_file(adapter, &request.path, &request.content)
            .map_err(|error| fail(detail, "parse_failed", None, error))?;
        // One deferred unit (#279, #296): every step is re-analysed but never checked on its own
        // (a compiler run per rank-shifted symbol); the finished file is admitted by the
        // repository policy ONCE, before any checker run, and validated once on `validate`.
        let stage = self
            .commit_engine
            .begin_deferred(tx_id)
            .map_err(|error| error.to_string())?;
        let staged = self
            .plan_write_file(store, tx_id, current.as_ref(), imported, &symbols)
            .and_then(|plan| {
                let container_id = plan.container_id.clone();
                let deleted_names: BTreeMap<SymbolId, String> = plan
                    .deletes
                    .iter()
                    .map(|sv| (sv.symbol_id.clone(), sv.display_name.clone()))
                    .collect();
                let mut report = self.stage_write_file(store, adapter, tx_id, plan)?;
                let exact_bytes = self.commit_engine.stage_source_write(
                    store,
                    adapter,
                    tx_id,
                    &request.path,
                    &container_id,
                    request.content,
                )?;
                if exact_bytes {
                    report["staged"] = json!(true);
                    report["no_op"] = json!(false);
                }
                if let Some(advisory) =
                    shared_container::advisory(&report, &deleted_names, exact_bytes)
                {
                    report["advisories"] = json!([advisory]);
                }
                Ok(report)
            });
        let (failure, restored) = match staged {
            Ok(mut report) => {
                // `finish_deferred` restores the tx itself when it refuses.
                match self
                    .commit_engine
                    .finish_deferred(store, adapter, stage, request.validate)
                {
                    Ok(diagnostics) => {
                        report["validated"] = json!(diagnostics.is_some());
                        report["advisory_diagnostics"] = json!(diagnostics.unwrap_or_default());
                        return Ok(report);
                    }
                    Err(error) => (Failure::Commit(error), Ok(())),
                }
            }
            Err(failure) => (failure, self.commit_engine.abandon_deferred(stage)),
        };
        let (code, message) = match failure {
            Failure::Refused(code, message) => (code, message),
            Failure::Commit(error) => {
                let message = Self::policy_tool_error(detail, &error);
                (commit_error_code(&error), message)
            }
        };
        let message = match restored {
            Ok(()) => format!("write_file: {message}"),
            Err(error) => format!("write_file: {message} (the tx could not be restored: {error})"),
        };
        Err(fail(detail, code, None, message))
    }

    /// Stage the symbols of `text`, the new content of the existing file `path`, inside the
    /// caller's deferred unit. Returns its container.
    // @sace-calls existing_container
    // @sace-calls import_file
    // @sace-calls plan_write_file
    pub(crate) fn stage_file_text(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
        path: &str,
        text: &str,
    ) -> Result<ContainerId, String> {
        let tx = self
            .commit_engine
            .active_tx(tx_id)
            .ok_or_else(|| format!("tx not found: {tx_id}"))?;
        let current = existing_container(store, tx, path)?
            .ok_or_else(|| format!("`{path}` is not a file of the transaction"))?;
        let (imported, symbols) = import_file(adapter, path, text)?;
        self.plan_write_file(store, tx_id, Some(&current), imported, &symbols)
            .and_then(|plan| self.stage_write_file(store, adapter, tx_id, plan))
            .map_err(|failure| match failure {
                Failure::Commit(error) => error.to_string(),
                Failure::Refused(_, message) => message,
            })?;
        Ok(current.container_id)
    }

    /// Diff the imported file against its live container (if any) into a [`Plan`].
    fn plan_write_file(
        &self,
        store: &dyn ObjectStore,
        tx_id: u64,
        current: Option<&Container>,
        imported: Container,
        symbols: &[SymbolVersion],
    ) -> Result<Plan, Failure> {
        let tx = self
            .commit_engine
            .active_tx(tx_id)
            .ok_or(CommitError::TxNotFound(tx_id))?;
        let mut plan = Plan {
            path: imported.path_meta.clone(),
            language: imported.language.clone(),
            ..Plan::default()
        };
        let mut existing = BTreeMap::new();
        let current_members = current
            .map(|container| container.members.clone())
            .unwrap_or_default();
        if let Some(current) = current {
            if current.language != imported.language {
                return Err(Failure::Refused(
                    "language_mismatch",
                    format!(
                        "`{}` is a {} container but its new content imports as {}",
                        current.path_meta, current.language, imported.language
                    ),
                ));
            }
            if current.external_imports != imported.external_imports {
                plan.imports = Some(imported.external_imports.clone());
            }
            plan.container_id.clone_from(&current.container_id);
            let seeds = BTreeSet::from([current.container_id.clone()]);
            existing = self
                .commit_engine
                .tx_overlay_closure(store, tx_id, &seeds)?
                .symbols
                .into_iter()
                .filter(|(_, sv)| sv.alive && sv.container_id == current.container_id)
                .collect();
        } else {
            plan.container_id.clone_from(&imported.container_id);
            plan.create_container = Some(imported);
        }
        let ids = match_ids(&existing, symbols);
        let cid = plan.container_id.clone();
        let mut target_order: Vec<(SymbolId, bool)> = Vec::with_capacity(symbols.len());
        let mut unchanged_records: BTreeMap<SymbolId, SymbolVersion> = BTreeMap::new();
        for sv in symbols {
            let sid = ids.get(&sv.symbol_id).unwrap_or(&sv.symbol_id).clone();
            let parent = sv
                .parent_id
                .as_ref()
                .map(|p| ids.get(p).unwrap_or(p).clone());
            plan.symbols.push(json!({
                "symbol_id": sid,
                "name": sv.display_name,
                "kind": sv.kind,
                "namespace": sv.namespace,
            }));
            if let Some(old) = existing.remove(&sid) {
                target_order.push((sid.clone(), true));
                let next = rewrite_record(&old, sv, &cid, parent);
                let content = content_changed(&old, &next);
                let rank = old.order_rank != next.order_rank;
                if content || rank {
                    plan.rewrites.push(Rewrite {
                        next,
                        content,
                        rank,
                        revived: false,
                    });
                } else {
                    unchanged_records.insert(sid.clone(), next);
                    plan.unchanged.push(sid);
                }
                continue;
            }
            match stored_record(store, tx, &sid)? {
                None => {
                    target_order.push((sid.clone(), false));
                    let mut fresh = sv.clone();
                    fresh.symbol_id = sid;
                    fresh.container_id.clone_from(&cid);
                    fresh.parent_id = parent;
                    fresh.alive = true;
                    fresh.rehash();
                    plan.creates.push(fresh);
                }
                Some(old) if !old.alive => {
                    target_order.push((sid.clone(), false));
                    plan.rewrites.push(Rewrite {
                        next: rewrite_record(&old, sv, &cid, parent),
                        content: true,
                        rank: true,
                        revived: true,
                    });
                }
                Some(old) => {
                    return Err(Failure::Refused(
                        "symbol_exists",
                        format!(
                            "`{sid}` is already a live symbol of container `{}`",
                            old.container_id
                        ),
                    ));
                }
            }
        }
        if current.is_some() {
            let anchor_ids = order_anchor_ids(&current_members, &target_order);
            if !anchor_ids.is_empty() {
                for rewrite in &mut plan.rewrites {
                    if anchor_ids.contains(&rewrite.next.symbol_id) {
                        rewrite.rank = true;
                    }
                }
                plan.unchanged.retain(|sid| !anchor_ids.contains(sid));
                for (sid, _) in &target_order {
                    if anchor_ids.contains(sid)
                        && let Some(next) = unchanged_records.remove(sid)
                    {
                        plan.rewrites.push(Rewrite {
                            next,
                            content: false,
                            rank: true,
                            revived: false,
                        });
                    }
                }
            }
        }
        plan.deletes = existing.into_values().map(|old| old.deleted()).collect();
        Ok(plan)
    }

    /// Stage a [`Plan`] (container or its imports, deletes, rewrites, creates) inside the
    /// caller's deferred unit, so without per-step policy or checker runs.
    fn stage_write_file(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
        plan: Plan,
    ) -> Result<Value, Failure> {
        let ids = |list: &[SymbolVersion]| -> Vec<SymbolId> {
            list.iter().map(|sv| sv.symbol_id.clone()).collect()
        };
        let rewritten = |pick: fn(&Rewrite) -> bool| -> Vec<SymbolId> {
            plan.rewrites
                .iter()
                .filter(|r| pick(r))
                .map(|r| r.next.symbol_id.clone())
                .collect()
        };
        let mut created = ids(&plan.creates);
        created.extend(rewritten(|r| r.revived));
        let updated = rewritten(|r| r.content && !r.revived);
        let reordered = rewritten(|r| !r.content);
        let deleted = ids(&plan.deletes);
        let overwritten = plan.create_container.is_none();
        // Content that re-imports to the live file stages nothing: report a no-op, never
        // `staged: true` followed by an empty commit (#260).
        let changed = !overwritten
            || plan.imports.is_some()
            || !plan.deletes.is_empty()
            || !plan.rewrites.is_empty()
            || !plan.creates.is_empty();
        let imports_updated = plan.imports.is_some();
        let cid = plan.container_id.clone();
        let touched = BTreeSet::from([cid.clone()]);

        if let Some(container) = plan.create_container {
            self.commit_engine
                .stage_create_container(store, tx_id, container)?;
        }
        if let Some(imports) = plan.imports {
            self.commit_engine.stage_update_container_imports(
                store,
                adapter,
                tx_id,
                cid.clone(),
                imports,
            )?;
        }
        // One batch: a class is analysed together with the members cut out of its text.
        let mut edits: Vec<_> = plan
            .deletes
            .into_iter()
            .map(|tombstone| (tombstone, touched.clone()))
            .collect();
        edits.extend(plan.rewrites.into_iter().map(|rewrite| {
            let order = if rewrite.rank {
                touched.clone()
            } else {
                BTreeSet::new()
            };
            (rewrite.next, order)
        }));
        self.commit_engine
            .stage_file_symbols(store, adapter, tx_id, edits, plan.creates)?;
        Ok(json!({
            "ok": true,
            "staged": changed,
            "no_op": !changed,
            "path": plan.path,
            "container_id": cid,
            "language": plan.language,
            "overwritten": overwritten,
            "imports_updated": imports_updated,
            "created_symbols": created,
            "updated_symbols": updated,
            "reordered_symbols": reordered,
            "deleted_symbols": deleted,
            "unchanged_symbols": plan.unchanged,
            "symbols": plan.symbols,
        }))
    }
}

/// `write_file` schema for `tools/list`.
pub(crate) fn write_file_tool_schema() -> Value {
    json!({
        "name": "write_file",
        "description": "Stage a whole file, adapter-imported, all-or-nothing. Existing path: container_exists unless overwrite (stages only changed symbols; a multi-symbol file adds advisory full_file_write_on_shared_container: prefer symbol edits). Checked at commit / preview_tx; validate: true also checks now",
        "inputSchema": {
            "type": "object",
            "required": ["tx_id", "path", "content"],
            "properties": {
                "tx_id": { "type": "integer" },
                "path": { "type": "string" },
                "content": { "type": "string" },
                "overwrite": { "type": "boolean" },
                "validate": { "type": "boolean", "default": false }
            }
        }
    })
}

#[cfg(test)]
mod match_ids_tests {
    use super::match_ids;
    use sace_model::{Contract, SymbolVersion};
    use std::collections::{BTreeMap, BTreeSet};

    fn sym(id: &str, kind: &str, name: &str, parent: Option<&str>) -> SymbolVersion {
        let mut sv = SymbolVersion {
            symbol_id: id.into(),
            alive: true,
            language: "rust".into(),
            kind: kind.into(),
            display_name: name.into(),
            namespace: "value".into(),
            container_id: "ctr_src_lib".into(),
            parent_id: parent.map(Into::into),
            visibility: String::new(),
            body: format!("{kind} {name}"),
            doc: String::new(),
            contract: Contract::new("rust", ""),
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        sv
    }

    /// Issue #296, failing before the fix: overwriting a file whose members carry staged ids the
    /// importer does not derive (made by `create_symbol`, or by an older importer) matched each
    /// imported member to the FIRST live record of its name, whatever its parent: `A::new` took
    /// `B::new`'s id and `B::new` took `A::new`'s, swapping their histories. Each member now
    /// keeps the id of the record under its own parent, whatever order the importer lists them.
    #[test]
    fn same_named_members_of_different_parents_keep_their_ids() {
        let existing: BTreeMap<_, _> = [
            sym("sym_a", "impl", "A", None),
            sym("sym_b", "impl", "B", None),
            // `B::new` sorts first.
            sym("sym_1_new", "function", "new", Some("sym_b")),
            sym("sym_2_new", "function", "new", Some("sym_a")),
        ]
        .into_iter()
        .map(|sv| (sv.symbol_id.clone(), sv))
        .collect();
        // The importer's own ids, a member listed before its parent.
        let imported = [
            sym("impl_A__new", "function", "new", Some("impl_A")),
            sym("impl_A", "impl", "A", None),
            sym("impl_B", "impl", "B", None),
            sym("impl_B__new", "function", "new", Some("impl_B")),
        ];
        let ids = match_ids(&existing, &imported);
        assert_eq!(ids["impl_A"], "sym_a");
        assert_eq!(ids["impl_B"], "sym_b");
        assert_eq!(ids["impl_A__new"], "sym_2_new");
        assert_eq!(ids["impl_B__new"], "sym_1_new");
        // A member of a parent no record matches takes no other parent's member id.
        let renamed = [
            sym("impl_C", "impl", "C", None),
            sym("impl_C__new", "function", "new", Some("impl_C")),
        ];
        let ids = match_ids(&existing, &renamed);
        assert_eq!(ids["impl_C"], "impl_C");
        assert_eq!(ids["impl_C__new"], "impl_C__new");
    }
}

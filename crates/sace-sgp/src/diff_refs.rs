use crate::{SgpServer, tx_diff::unified_diff};
use sace_engine::{LanguageAdapter, ObjectStore, StoreError};
use sace_model::{Commit, Container, Snapshot, SymbolVersion};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[derive(Deserialize)]
struct DiffOptions {
    commit_id: Option<String>,
    from: Option<String>,
    to: Option<String>,
    path_prefix: Option<String>,
    max_bytes: Option<usize>,
    #[serde(default)]
    seam_signals: bool,
    #[serde(default)]
    bloat_signals: Option<bool>,
}

/// Git tracking ref a ref-range diff compares against when the caller omits `from`.
pub(crate) const DEFAULT_BASE_REF: &str = "origin-main";

/// Base of a ref-range diff (`diff_refs`, `audit_bloat`) whose caller omitted `from`.
///
/// Git-synced repos keep comparing against [`DEFAULT_BASE_REF`]. A SACE-native repo with no
/// such tracking ref compares against `target`'s first parent instead, or `target` itself
/// when it is a root commit (an empty diff). An explicit `from` never reaches this fallback.
pub(crate) fn default_base(store: &dyn ObjectStore, target: &Commit) -> Result<Commit, String> {
    match store.get_ref(DEFAULT_BASE_REF) {
        Ok(base) => store.get_commit(&base).map_err(|err| err.to_string()),
        Err(StoreError::RefNotFound(_)) => target.parents.first().map_or_else(
            || Ok(target.clone()),
            |parent| store.get_commit(parent).map_err(|err| err.to_string()),
        ),
        Err(err) => Err(err.to_string()),
    }
}

/// Use the delta candidate set when the store can bound it. Historical or unrelated
/// snapshots can require a full comparison.
pub(crate) fn diff_snapshots(
    store: &dyn ObjectStore,
    base: Option<&Commit>,
    target: &Commit,
) -> Result<(Snapshot, Snapshot), String> {
    let Some(base) = base else {
        let after = store
            .get_snapshot(&target.snapshot_id)
            .map_err(|err| err.to_string())?;
        return Ok((Snapshot::default(), after));
    };
    if let Some(containers) = store
        .changed_containers_between(&base.snapshot_id, &target.snapshot_id)
        .map_err(|err| err.to_string())?
    {
        let load = |snapshot_id| store.get_containers_in_snapshot(snapshot_id, &containers);
        let before = load(&base.snapshot_id).map_err(|err| err.to_string())?;
        let after = load(&target.snapshot_id).map_err(|err| err.to_string())?;
        let ids = before
            .values()
            .chain(after.values())
            .flat_map(|container| container.members.iter().cloned())
            .collect();
        let load = |id| {
            store
                .get_symbols_in_snapshot(id, &ids)
                .map_err(|err| err.to_string())
        };
        return Ok((
            Snapshot {
                snapshot_id: base.snapshot_id.clone(),
                symbols: load(&base.snapshot_id)?,
                containers: before,
            },
            Snapshot {
                snapshot_id: target.snapshot_id.clone(),
                symbols: load(&target.snapshot_id)?,
                containers: after,
            },
        ));
    }
    let load = |id| store.get_snapshot(id).map_err(|err| err.to_string());
    Ok((load(&base.snapshot_id)?, load(&target.snapshot_id)?))
}

fn diff_symbol(
    before: &Snapshot,
    after: &Snapshot,
    id: &str,
    prefix: &str,
    adapter: &dyn LanguageAdapter,
) -> Option<Value> {
    let old = before.symbols.get(id).filter(|symbol| symbol.alive);
    let new = after.symbols.get(id).filter(|symbol| symbol.alive);
    let symbol = new.or(old)?;
    let contract_changed = old
        .zip(new)
        .is_some_and(|(old, new)| old.contract.contract_hash != new.contract.contract_hash);
    if !contract_changed && old.zip(new).is_some_and(|(old, new)| old.body == new.body) {
        return None;
    }

    let old_container = symbol_container(before, old);
    let new_container = symbol_container(after, new);
    if !matches_prefix(old_container, new_container, prefix) {
        return None;
    }
    let path = new_container
        .or(old_container)
        .map(|c| c.path_meta.as_str());
    let old_label = symbol_label(old, old_container, "a");
    let new_label = symbol_label(new, new_container, "b");
    let diff = unified_diff(
        old.map_or("", |symbol| symbol.body.as_str()),
        new.map_or("", |symbol| symbol.body.as_str()),
        &old_label,
        &new_label,
        3,
    );
    let status = match (old, new) {
        (None, _) => "created",
        (_, None) => "deleted",
        _ => "modified",
    };
    let mut entry = json!({
        "symbol_id": id,
        "name": symbol.display_name,
        "kind": symbol.kind,
        "path": path,
        "status": status,
        "contract_changed": contract_changed,
        "diff": diff,
    });
    if let Some(((old, new), path)) = old.zip(new).zip(path)
        && let Some(advisory) =
            sace_engine::policy::test_assertion_advisory(old, new, path, Some(adapter))
    {
        entry["test_assertion_advisory"] = json!(advisory);
    }
    Some(entry)
}

fn symbol_container<'a>(
    snapshot: &'a Snapshot,
    symbol: Option<&SymbolVersion>,
) -> Option<&'a Container> {
    snapshot.containers.get(&symbol?.container_id)
}

fn symbol_label(
    symbol: Option<&SymbolVersion>,
    container: Option<&Container>,
    side: &str,
) -> String {
    symbol.map_or_else(
        || "/dev/null".into(),
        |symbol| {
            let path = container.map_or("?", |container| container.path_meta.as_str());
            format!("{side}/{path}::{}", symbol.display_name)
        },
    )
}

fn matches_prefix(old: Option<&Container>, new: Option<&Container>, prefix: &str) -> bool {
    prefix.is_empty()
        || old
            .into_iter()
            .chain(new)
            .any(|container| container.path_meta.starts_with(prefix))
}

fn diff_imports(before: &Snapshot, after: &Snapshot, id: &str, prefix: &str) -> Option<Value> {
    let old = before.containers.get(id);
    let new = after.containers.get(id);
    if !matches_prefix(old, new, prefix) {
        return None;
    }
    let old_text = import_lines(old);
    let new_text = import_lines(new);
    if old_text == new_text {
        return None;
    }
    let old_label = old.map_or_else(|| "/dev/null".into(), |c| format!("a/{}", c.path_meta));
    let new_label = new.map_or_else(|| "/dev/null".into(), |c| format!("b/{}", c.path_meta));
    Some(json!({
        "path": &new.or(old)?.path_meta,
        "diff": unified_diff(&old_text, &new_text, &old_label, &new_label, 3),
    }))
}

fn import_lines(container: Option<&Container>) -> String {
    let mut lines = String::new();
    if let Some(container) = container {
        for import in &container.external_imports {
            lines.push_str(import);
            lines.push('\n');
        }
        for dependency in &container.dep_order {
            if dependency.side_effect_only {
                lines.push_str("side-effect dependency ");
            } else {
                lines.push_str("dependency ");
            }
            lines.push_str(&dependency.container_id);
            lines.push('\n');
        }
    }
    lines
}

impl SgpServer {
    pub(crate) fn diff_refs_tool_schema() -> Value {
        json!({
            "name": "diff_refs",
            "description": "Diff symbols/imports between refs or commits; omits rank-only changes.",
            "inputSchema": { "type": "object", "properties": {
                "commit_id": { "type": "string", "description": "Diff vs first parent" },
                "from": { "type": "string", "description": "Base (default origin-main, else to's first parent)" },
                "to": { "type": "string", "description": "Target (default main)" },
                "path_prefix": { "type": "string", "description": "Path prefix" },
                "seam_signals": { "type": "boolean" },
                "bloat_signals": { "type": "boolean" }
            } }
        })
    }

    pub(crate) fn diff_refs(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        repo_root: Option<&std::path::Path>,
        params: &Value,
    ) -> Result<Value, String> {
        let options: DiffOptions =
            serde_json::from_value(params.clone()).map_err(|err| err.to_string())?;
        let (base, target) = if let Some(commit_id) = options.commit_id {
            if options.from.is_some() || options.to.is_some() {
                return Err("commit_id cannot be combined with from or to".into());
            }
            let target = Self::resolve_commit(store, &commit_id)?;
            let base = target
                .parents
                .first()
                .map(|id| store.get_commit(id))
                .transpose()
                .map_err(|err| err.to_string())?;
            (base, target)
        } else {
            let target = Self::resolve_commit(store, options.to.as_deref().unwrap_or("main"))?;
            let base = match options.from.as_deref() {
                Some(from) => Self::resolve_commit(store, from)?,
                None => default_base(store, &target)?,
            };
            (Some(base), target)
        };
        let (before, after) = diff_snapshots(store, base.as_ref(), &target)?;
        let prefix = options
            .path_prefix
            .as_deref()
            .unwrap_or_default()
            .trim_start_matches("./");
        // Computed from the full diff, before `max_bytes` trims the listed symbols.
        let signals = if options.seam_signals {
            let signals = crate::seam_signals::collect(
                store,
                adapter,
                base.as_ref(),
                &target,
                &before,
                &after,
                prefix,
            )?;
            Some(serde_json::to_value(&signals).map_err(|err| err.to_string())?)
        } else {
            None
        };
        let bloat = if options.bloat_signals == Some(true)
            || (options.seam_signals && options.bloat_signals != Some(false))
        {
            crate::bloat_audit::diff_bloat_advisory(
                store,
                adapter,
                repo_root,
                &before,
                &after,
                prefix,
                options.bloat_signals,
            )?
        } else {
            None
        };
        // Signals are kept whole: the listed symbols and imports share what they leave.
        let reserved = signals
            .as_ref()
            .map_or(0, |signals| signals.to_string().len())
            .saturating_add(bloat.as_ref().map_or(0, |b| b.to_string().len()));
        let mut remaining = options
            .max_bytes
            .unwrap_or(100_000)
            .min(1 << 20)
            .saturating_sub(reserved);
        let mut truncated = false;
        let mut retain = |entry: &Value| {
            let bytes = entry.to_string().len().saturating_add(1);
            if let Some(left) = remaining.checked_sub(bytes) {
                remaining = left;
                true
            } else {
                truncated = true;
                false
            }
        };

        let symbol_ids: BTreeSet<_> = before.symbols.keys().chain(after.symbols.keys()).collect();
        let symbols: Vec<_> = symbol_ids
            .into_iter()
            .filter_map(|id| diff_symbol(&before, &after, id, prefix, adapter))
            .take_while(&mut retain)
            .collect();
        let container_ids: BTreeSet<_> = before
            .containers
            .keys()
            .chain(after.containers.keys())
            .collect();
        let imports: Vec<_> = container_ids
            .into_iter()
            .filter_map(|id| diff_imports(&before, &after, id, prefix))
            .take_while(retain)
            .collect();

        let mut object = serde_json::Map::new();
        object.insert("from".into(), json!(base.map(|commit| commit.commit_id)));
        object.insert("imports".into(), json!(imports));
        let bloat_has_signals = bloat
            .as_ref()
            .and_then(|b| b.get("signals"))
            .and_then(Value::as_array)
            .is_some_and(|list| !list.is_empty());
        if let Some(signals) = signals {
            let needs_consolidation =
                signals.as_array().is_some_and(|list| !list.is_empty()) || bloat_has_signals;
            object.insert(
                "needs_consolidation".into(),
                Value::Bool(needs_consolidation),
            );
            object.insert("seam_signals".into(), signals);
        }
        if let Some(bloat) = bloat {
            object.insert("bloat_signals".into(), bloat);
        }
        object.insert("symbols".into(), json!(symbols));
        object.insert("to".into(), json!(target.commit_id));
        object.insert("truncated".into(), json!(truncated));
        let response = Value::Object(object);
        Ok(response)
    }
}

#[cfg(test)]
#[path = "diff_refs_default_base_tests.rs"]
mod default_base_tests;

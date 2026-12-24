//! Symbol target resolution, outline selectors, fuzzy hints, and whole-file edit preparation.

use super::pipeline::Pipeline;
use super::{Failure, Op, check_reply};
use crate::ToolResponse;
use crate::sgp_session::SgpSessionState;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn normalize_targets<D: FnMut(&str, Value) -> ToolResponse>(
    pipeline: &mut Pipeline<'_, D>,
    op: Op,
    tool: &str,
    args: &mut Map<String, Value>,
) -> Result<(), Failure> {
    let single = args.remove("target");
    let multi = args.remove("targets");
    if single.is_some() && multi.is_some() {
        return Err(Failure::input("use one of target or targets"));
    }
    if let Some(target) = single {
        let target = target
            .as_str()
            .ok_or_else(|| Failure::input("target must be a string"))?;
        if op == Op::Callers
            && !target.starts_with("@s")
            && !target.starts_with("sym_")
            && !target.starts_with("dep:")
            && !target.contains("::")
            && !target.contains('/')
            && !target.contains('\\')
        {
            args.insert("resolve_name".into(), json!(true));
        }
        let (field, value) = match tool {
            "read_container"
            | "suggest_split"
            | "create_container"
            | "create_symbol"
            | "delete_container"
            | "update_container_imports" => {
                if args.contains_key("path") || args.contains_key("container_id") {
                    return Err(Failure::input("use target, path or container_id"));
                }
                let field = if target.starts_with("ctr_") && tool != "create_container" {
                    "container_id"
                } else {
                    "path"
                };
                (field, json!(target))
            }
            "read_symbols" | "read_neighborhood" | "find_impacted_tests" => {
                ("symbol_ids", json!([target]))
            }
            "callers" | "write_symbol" | "replace_in_symbol" | "delete_symbol"
            | "rename_symbol" | "diff_tx" => ("symbol_id", json!(target)),
            _ => return Err(Failure::input("target is unsupported for this operation")),
        };
        if args.insert(field.into(), value).is_some() {
            return Err(Failure::input(format!("use target or {field}")));
        }
    }
    if let Some(targets) = multi {
        let field = match tool {
            "read_container" => "paths",
            "read_symbols" | "read_neighborhood" | "find_impacted_tests" => "symbol_ids",
            _ => {
                return Err(Failure::input(
                    "targets is supported only for read, neighborhood and impacted",
                ));
            }
        };
        if args.insert(field.into(), targets).is_some() {
            return Err(Failure::input(format!("use targets or {field}")));
        }
    }
    if matches!(
        op,
        Op::Create | Op::Delete | Op::Imports | Op::Read | Op::Split
    ) && ["path", "paths", "container_id", "container_ids"]
        .into_iter()
        .filter(|key| args.contains_key(*key))
        .count()
        > 1
    {
        return Err(Failure::input("specify one container selector"));
    }
    if tool == "create_symbol"
        && let Some(within) = args.remove("within")
    {
        if args.contains_key("parent_id") {
            return Err(Failure::input("use within or parent_id"));
        }
        args.insert("parent_id".into(), within);
    }
    let container_path = args.get("path").and_then(Value::as_str).map(str::to_owned);
    for key in [
        "symbol_id",
        "before_symbol_id",
        "after_symbol_id",
        "parent_id",
    ] {
        // create_symbol accepts a caller-assigned ID as data, not a lookup selector.
        if key == "symbol_id" && tool == "create_symbol" {
            continue;
        }
        if let Some(value) = args.get_mut(key) {
            let target = value
                .as_str()
                .ok_or_else(|| Failure::input(format!("{key} must be a string")))?;
            let resolved = if key == "parent_id"
                && !target.starts_with("@s")
                && !target.starts_with("sym_")
                && !target.contains("::")
                && let Some(path) = &container_path
            {
                pipeline.resolve_symbol(&format!("{path}::{target}"))?
            } else {
                pipeline.resolve_symbol(target)?
            };
            *value = json!(resolved);
        }
    }
    if let Some(value) = args.get_mut("symbol_ids") {
        let items = value
            .as_array_mut()
            .ok_or_else(|| Failure::input("targets must be an array of strings"))?;
        for target in items {
            let id = target
                .as_str()
                .ok_or_else(|| Failure::input("targets must contain strings"))?;
            *target = json!(pipeline.resolve_symbol(id)?);
        }
    }
    Ok(())
}

/// Resolve the selectors inside every `stage_batch` op (`target`, `@sN` handles, `path::Name`)
/// exactly as for the matching single-op step, so a batch addresses symbols like `sgp edit`.
pub(super) fn normalize_batch_targets<D: FnMut(&str, Value) -> ToolResponse>(
    pipeline: &mut Pipeline<'_, D>,
    args: &mut Map<String, Value>,
) -> Result<(), Failure> {
    // @sace-calls normalize_targets
    let Some(Value::Array(ops)) = args.get_mut("ops") else {
        return Ok(());
    };
    for (index, item) in ops.iter_mut().enumerate() {
        let Value::Object(fields) = item else {
            return Err(Failure::input(format!(
                "stage_batch op #{index} must be an object"
            )));
        };
        let tool = fields
            .get("op")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if fields.contains_key("tx_id") || fields.contains_key("ref") {
            return Err(Failure::input(format!(
                "stage_batch op #{index}: set tx_id and ref under tx, not on an op"
            )));
        }
        normalize_targets(pipeline, Op::StageBatch, &tool, fields).map_err(|failure| Failure {
            reason: format!("stage_batch op #{index} ({tool}): {}", failure.reason),
            ..failure
        })?;
    }
    Ok(())
}

fn read_complete_outline<D: FnMut(&str, Value) -> ToolResponse>(
    pipeline: &mut Pipeline<'_, D>,
    path: &str,
) -> Result<(Value, Vec<Value>), Failure> {
    let mut args = json!({ "path": path });
    if let Some(id) = pipeline.tx.tx_id {
        args["tx_id"] = json!(id);
    } else {
        args["ref"] = json!(pipeline.active_ref);
    }
    let mut container = check_reply("read_container", pipeline.invoke("read_container", args))?;
    let outline = container["outline"]
        .take()
        .as_array()
        .filter(|entries| {
            entries
                .iter()
                .all(|entry| entry["alive"] == false || entry["symbol_id"].is_string())
        })
        .ok_or_else(|| incomplete_outline(path))?
        .iter()
        .filter(|entry| entry["alive"] != false)
        .cloned()
        .collect();
    if container["truncated"] == true {
        return Err(incomplete_outline(path));
    }
    Ok((container, outline))
}

fn incomplete_outline(path: &str) -> Failure {
    let mut failure = Failure::new(
        "incomplete_target",
        format!("could not read a complete outline or symbol batch for {path}"),
        "Search by exact name and path, then retry using a symbol ID.",
    );
    failure.detail = Some(Box::new(json!({ "path": path })));
    failure
}

fn read_outline_symbols<D: FnMut(&str, Value) -> ToolResponse>(
    pipeline: &mut Pipeline<'_, D>,
    path: &str,
    ids: &[&str],
) -> Result<BTreeMap<String, Value>, Failure> {
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut args = json!({ "symbol_ids": ids });
    if let Some(id) = pipeline.tx.tx_id {
        args["tx_id"] = json!(id);
    } else {
        args["ref"] = json!(pipeline.active_ref);
    }
    let mut reply = check_reply("read_symbols", pipeline.invoke("read_symbols", args))?;
    if reply["truncated"] == true {
        return Err(incomplete_outline(path));
    }
    let rows = reply["symbols"]
        .as_array_mut()
        .ok_or_else(|| incomplete_outline(path))?;
    let mut symbols = BTreeMap::new();
    for row in rows {
        let symbol = row["symbol"].take();
        if let Some(id) = symbol["symbol_id"].as_str()
            && symbol["alive"] != false
        {
            symbols.insert(id.to_owned(), symbol);
        }
    }
    if ids.iter().any(|id| !symbols.contains_key(*id)) {
        return Err(incomplete_outline(path));
    }
    Ok(symbols)
}

fn copy_parent_ids(outline: &mut [Value], symbols: &BTreeMap<String, Value>) {
    for entry in outline {
        if !entry["parent_id"].is_string()
            && let Some(id) = entry["symbol_id"].as_str()
            && let Some(parent) = symbols.get(id).and_then(|symbol| symbol.get("parent_id"))
        {
            entry["parent_id"] = parent.clone();
        }
    }
}

fn hydrate_selector_parents<D: FnMut(&str, Value) -> ToolResponse>(
    pipeline: &mut Pipeline<'_, D>,
    path: &str,
    outline: &mut [Value],
    names: &BTreeSet<String>,
) -> Result<(), Failure> {
    // Canonical container outlines omit parent_id. Batch the matching names so
    // a qualifier can resolve the parent from the same outline.
    let ids: Vec<_> = outline
        .iter()
        .filter(|entry| {
            !entry["parent_id"].is_string()
                && entry["name"]
                    .as_str()
                    .is_some_and(|name| names.contains(name))
        })
        .filter_map(|entry| entry["symbol_id"].as_str())
        .collect();
    let symbols = read_outline_symbols(pipeline, path, &ids)?;
    copy_parent_ids(outline, &symbols);
    Ok(())
}

pub(super) fn resolve_outline_selector<D: FnMut(&str, Value) -> ToolResponse>(
    pipeline: &mut Pipeline<'_, D>,
    path: &str,
    selector: &str,
) -> Result<String, Failure> {
    let (qualifier, name) = selector
        .rsplit_once("::")
        .map_or((None, selector), |(qualifier, name)| {
            (Some(qualifier), name)
        });
    let (_, mut outline) = read_complete_outline(pipeline, path)?;
    let exact_count = outline.iter().filter(|entry| entry["name"] == name).count();
    if qualifier.is_some() || exact_count > 1 {
        hydrate_selector_parents(
            pipeline,
            path,
            &mut outline,
            &BTreeSet::from([name.to_owned()]),
        )?;
    }
    let mut matches: Vec<_> = outline
        .iter()
        .filter(|entry| selector_matches(entry, &outline, qualifier, name))
        .collect();
    if matches.is_empty() {
        matches = outline
            .iter()
            .filter(|entry| fallback_outline_matches(entry, qualifier, name))
            .collect();
    }
    if matches.is_empty() {
        let enclosing_ids: Vec<_> = outline
            .iter()
            .filter(|entry| {
                entry["kind"]
                    .as_str()
                    .is_some_and(|kind| ENCLOSING_KINDS.contains(&kind))
                    && qualifier.is_none_or(|q| enclosing_matches_qualifier(entry, q))
            })
            .filter_map(|entry| entry["symbol_id"].as_str())
            .take(64)
            .collect();
        if !enclosing_ids.is_empty()
            && let Ok(enclosing_symbols) = read_outline_symbols(pipeline, path, &enclosing_ids)
        {
            matches = outline
                .iter()
                .filter(|entry| {
                    entry["symbol_id"]
                        .as_str()
                        .and_then(|id| enclosing_symbols.get(id))
                        .and_then(|symbol| symbol["body"].as_str())
                        .is_some_and(|body| body_defines_symbol(body, name))
                })
                .collect();
        }
    }
    match matches.as_slice() {
        [entry] => entry["symbol_id"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| incomplete_outline(path)),
        [] => {
            let names = fuzzy_outline_matches(&outline, name)
                .iter()
                .filter_map(|entry| entry["name"].as_str().map(str::to_owned))
                .collect();
            hydrate_selector_parents(pipeline, path, &mut outline, &names)?;
            let suggestions = fuzzy_outline_matches(&outline, name)
                .into_iter()
                .map(|entry| candidate_detail(pipeline.session, path, entry, &outline))
                .collect::<Vec<_>>();
            let hint = format_candidate_hint(&format!("Closest symbols in {path}."), &suggestions);
            let mut failure = Failure::new(
                "target_not_found",
                format!("no symbol matches {path}::{selector}"),
                hint,
            );
            failure.detail = Some(Box::new(
                json!({ "path": path, "suggestions": suggestions }),
            ));
            Err(failure)
        }
        _ => Err(ambiguous_candidates(
            pipeline.session,
            path,
            &outline,
            matches,
            Failure::new(
                "ambiguous_target",
                format!("multiple symbols match {path}::{selector}"),
                "Multiple symbols match this selector.",
            ),
        )),
    }
}

fn selector_matches(entry: &Value, outline: &[Value], qualifier: Option<&str>, name: &str) -> bool {
    if entry["name"] != name {
        return false;
    }
    let Some(qualifier) = qualifier else {
        return true;
    };
    let raw_parent = entry["parent_id"].as_str().and_then(|parent_id| {
        outline
            .iter()
            .find(|candidate| candidate["symbol_id"] == parent_id)
            .and_then(|parent| parent["name"].as_str())
    });
    entry["kind"] == qualifier
        || raw_parent == Some(qualifier)
        || entry["namespace"].as_str().is_some_and(|namespace| {
            namespace == qualifier
                || namespace.strip_suffix(qualifier).is_some_and(|prefix| {
                    prefix.ends_with("::") || prefix.ends_with(" > ") || prefix.ends_with('.')
                })
        })
        || parent_names(entry, outline)
            .is_some_and(|(parent, qualified)| parent == qualifier || qualified == qualifier)
}

fn parent_names<'a>(entry: &Value, outline: &'a [Value]) -> Option<(&'a str, String)> {
    let parent_id = entry["parent_id"].as_str()?;
    let parent = outline
        .iter()
        .find(|candidate| candidate["symbol_id"] == parent_id)?;
    let name = parent["name"].as_str()?;
    // The Rust adapter names impl containers impl_Type or impl_Trait_for_Type.
    let name = if parent["kind"] == "impl" {
        strip_impl_target(name)
    } else {
        name
    };
    let namespace = parent["namespace"].as_str().unwrap_or_default();
    Some((name, format!("{namespace}::{name}")))
}

fn candidate_detail(
    session: &mut SgpSessionState,
    path: &str,
    entry: &Value,
    outline: &[Value],
) -> Value {
    let mut detail = entry.clone();
    let id = entry["symbol_id"].as_str().unwrap_or_default();
    let name = entry["name"].as_str().unwrap_or_default();
    let parent = parent_names(entry, outline);
    let qualifiers = [
        parent.as_ref().map(|(name, _)| *name),
        parent.as_ref().map(|(_, name)| name.as_str()),
        entry["namespace"].as_str(),
        entry["kind"].as_str(),
    ];
    let selector = qualifiers
        .into_iter()
        .flatten()
        .map(Some)
        .chain([None])
        .filter(|qualifier| qualifier.is_none_or(|value| !value.is_empty()))
        .find(|qualifier| {
            outline
                .iter()
                .filter(|other| selector_matches(other, outline, *qualifier, name))
                .count()
                == 1
        })
        .map_or_else(
            || id.to_owned(),
            |qualifier| {
                qualifier.map_or_else(
                    || format!("{path}::{name}"),
                    |qualifier| format!("{path}::{qualifier}::{name}"),
                )
            },
        );
    let named = (selector != id).then_some(selector.as_str());
    detail["handle"] = json!(session.insert_handle_with_selector(id, named));
    detail["selector"] = json!(selector);
    detail
}

fn outline_order(first: &Value, second: &Value) -> std::cmp::Ordering {
    ["name", "namespace", "kind", "symbol_id"]
        .into_iter()
        .map(|field| first[field].as_str().cmp(&second[field].as_str()))
        .find(|order| !order.is_eq())
        .unwrap_or(std::cmp::Ordering::Equal)
}

fn ambiguous_candidates(
    session: &mut SgpSessionState,
    path: &str,
    outline: &[Value],
    mut matches: Vec<&Value>,
    mut failure: Failure,
) -> Failure {
    let total = matches.len();
    matches.sort_unstable_by(|first, second| outline_order(first, second));
    let candidates: Vec<_> = matches
        .into_iter()
        .take(MAX_ERROR_CANDIDATES)
        .map(|entry| candidate_detail(session, path, entry, outline))
        .collect();
    failure.fix_hint = format_candidate_hint(&failure.fix_hint, &candidates);
    failure.detail = Some(Box::new(json!({
        "path": path,
        "total_candidates": total,
        "candidates": candidates,
    })));
    failure
}

fn fuzzy_outline_matches<'a>(outline: &'a [Value], name: &str) -> Vec<&'a Value> {
    let name = name.to_lowercase();
    let limit = (name.chars().count() / 3).max(2);
    let mut matches: Vec<_> = outline
        .iter()
        .filter_map(|entry| {
            let candidate = entry["name"].as_str()?.to_lowercase();
            let rank = if candidate == name {
                (0, 0)
            } else if candidate.starts_with(&name) {
                (1, candidate.len())
            } else if candidate.contains(&name) {
                (2, candidate.len())
            } else {
                let distance = edit_distance(&name, &candidate, limit)?;
                (3, distance)
            };
            Some((rank, entry))
        })
        .collect();
    matches.sort_unstable_by(|(first_rank, first), (second_rank, second)| {
        first_rank
            .cmp(second_rank)
            .then_with(|| outline_order(first, second))
    });
    if matches.is_empty() {
        let mut fallback: Vec<_> = outline.iter().collect();
        fallback.sort_unstable_by(|first, second| outline_order(first, second));
        return fallback.into_iter().take(MAX_ERROR_CANDIDATES).collect();
    }
    matches
        .into_iter()
        .take(MAX_ERROR_CANDIDATES)
        .map(|(_, entry)| entry)
        .collect()
}

fn edit_distance(query: &str, candidate: &str, limit: usize) -> Option<usize> {
    let candidate: Vec<_> = candidate.chars().collect();
    if query.chars().count().abs_diff(candidate.len()) > limit {
        return None;
    }
    let mut costs: Vec<_> = (0..=candidate.len()).collect();
    for (row, query_char) in query.chars().enumerate() {
        let mut diagonal = costs[0];
        costs[0] = row + 1;
        for (column, candidate_char) in candidate.iter().enumerate() {
            let previous = costs[column + 1];
            costs[column + 1] = (diagonal + usize::from(query_char != *candidate_char))
                .min(previous.min(costs[column]) + 1);
            diagonal = previous;
        }
        if costs.iter().all(|cost| *cost > limit) {
            return None;
        }
    }
    costs.last().copied().filter(|distance| *distance <= limit)
}

pub(super) fn prepare_file_edit<D: FnMut(&str, Value) -> ToolResponse>(
    pipeline: &mut Pipeline<'_, D>,
    args: &Map<String, Value>,
) -> Result<(&'static str, Value), Failure> {
    let required_string = |field: &str| {
        args.get(field)
            .and_then(Value::as_str)
            .ok_or_else(|| Failure::input(format!("file edit requires a string {field}")))
    };
    if args.contains_key("body") {
        return Err(Failure::new(
            "invalid_arguments",
            "file edit requires old and new instead of body",
            "Use edit(path, old, new) for a targeted replacement or write_file for a whole-file write.",
        ));
    }
    if let Some(field) = args.keys().find(|field| {
        !matches!(
            field.as_str(),
            "path" | "old" | "new" | "include_refs" | "validate"
        )
    }) {
        return Err(Failure::input(format!("file edit: unknown field {field}")));
    }
    let path = required_string("path")?;
    let old = required_string("old")?;
    let new = required_string("new")?;
    if old.is_empty() {
        return Err(Failure::input("file edit requires non-empty old text"));
    }
    let include_refs = args.get("include_refs");
    if include_refs.is_some_and(|value| !value.is_boolean()) {
        return Err(Failure::input("include_refs must be boolean"));
    }
    let validate = args.get("validate");
    if validate.is_some_and(|value| !value.is_boolean()) {
        return Err(Failure::input("validate must be boolean"));
    }
    let tx_id = pipeline
        .tx
        .tx_id
        .ok_or_else(|| Failure::input("file edit requires an open transaction"))?;
    let (container, mut outline) = read_complete_outline(pipeline, path)?;
    let ids: Vec<_> = outline
        .iter()
        .filter_map(|entry| entry["symbol_id"].as_str())
        .collect();
    let symbols = read_outline_symbols(pipeline, path, &ids)?;
    if symbols.values().any(|symbol| !symbol["body"].is_string()) {
        return Err(incomplete_outline(path));
    }
    copy_parent_ids(&mut outline, &symbols);
    let having = |fits: fn(&str, &str) -> bool| -> Vec<&Value> {
        outline
            .iter()
            .filter(|entry| {
                entry["symbol_id"]
                    .as_str()
                    .and_then(|id| symbols.get(id))
                    .and_then(|symbol| symbol["body"].as_str())
                    .is_some_and(|body| fits(body, old))
            })
            .collect()
    };
    // @sace-calls occurrences
    let mut matches = having(|body, old| !crate::line_endings::occurrences(body, old).is_empty());
    if matches.is_empty() {
        if let Some(mut params) = import_replacement(&container, path, tx_id, old, new) {
            params["validate"] = validate.cloned().unwrap_or(Value::Bool(false));
            params["only_place_of"] = json!(old);
            params["replaced_with"] = json!(new);
            return Ok(("update_container_imports", params));
        }
        // @sace-calls may_show
        matches = having(crate::edit_match::may_show);
    }
    match matches.as_slice() {
        [entry] => {
            let mut params = json!({
                "tx_id": tx_id,
                "symbol_id": entry["symbol_id"],
                "old": old,
                "new": new,
                "whole_file": true,
                "validate": validate.cloned().unwrap_or(Value::Bool(false)),
            });
            if let Some(include_refs) = include_refs {
                params["include_refs"] = include_refs.clone();
            }
            Ok(("replace_in_symbol", params))
        }
        [] => {
            let symbols: Vec<_> = outline
                .iter()
                .take(MAX_ERROR_CANDIDATES)
                .map(|entry| candidate_detail(pipeline.session, path, entry, &outline))
                .collect();
            let hint = format_candidate_hint(
                "Check whitespace against `read` output and split edits that span more than one symbol or mix imports with code.",
                &symbols,
            );
            let mut failure = Failure::new(
                "edit_target_not_found",
                format!(
                    "old text does not match a single symbol or a unique import slice in {path}"
                ),
                hint,
            );
            failure.detail = Some(Box::new(json!({
                "path": path, "total_symbols": outline.len(), "symbols": symbols,
            })));
            Err(failure)
        }
        _ => Err(ambiguous_candidates(
            pipeline.session,
            path,
            &outline,
            matches,
            Failure::new(
                "ambiguous_edit_target",
                format!("old text matches multiple symbols in {path}"),
                "Use a candidate's handle or selector as target, or include more surrounding text.",
            ),
        )),
    }
}

pub(super) fn import_replacement(
    container: &Value,
    path: &str,
    tx_id: u64,
    old: &str,
    new: &str,
) -> Option<Value> {
    fn strip_gap(entry: &str, is_rust: bool) -> (&str, &str) {
        if !is_rust {
            return ("", entry);
        }
        let trimmed = entry.trim_start_matches('\n');
        let gap = &entry[..entry.len() - trimmed.len()];
        if gap.len() >= 2 {
            (gap, trimmed)
        } else {
            ("", entry)
        }
    }
    let imports: Vec<_> = container
        .get("imports")
        .or_else(|| container.get("external_imports"))?
        .as_array()?
        .iter()
        .map(Value::as_str)
        .collect::<Option<_>>()?;
    // @sace-calls import_items
    // @sace-calls rust_import_items
    let is_rust = container.get("language").and_then(Value::as_str) == Some("rust");
    let (old, new) = (old.replace("\r\n", "\n"), new.replace("\r\n", "\n"));
    let remove = if is_rust {
        crate::edit_match::rust_import_items(&old)
    } else {
        crate::edit_match::import_items(&old)
    };
    if remove.is_empty() {
        return None;
    }
    let add = if is_rust {
        crate::edit_match::rust_import_items(&new)
    } else {
        crate::edit_match::import_items(&new)
    };
    let norm_imports: Vec<String> = imports
        .iter()
        .map(|line| line.replace("\r\n", "\n"))
        .collect();
    let mut matches = norm_imports
        .windows(remove.len())
        .enumerate()
        .filter_map(|(idx, lines)| {
            let (gap, first) = if remove[0].starts_with('\n') {
                ("", lines[0].as_str())
            } else {
                strip_gap(lines[0].as_str(), is_rust)
            };
            if first != remove[0] {
                return None;
            }
            let rest_ok = lines[1..]
                .iter()
                .zip(&remove[1..])
                .all(|(existing, target)| existing.as_str() == *target);
            rest_ok.then(|| (idx, gap.to_owned()))
        });
    let replaced: Vec<String> = if let Some((start, gap)) = matches.next() {
        if matches.next().is_some() {
            return None;
        }
        let mut replacement: Vec<String> = add.iter().map(|s| (*s).to_owned()).collect();
        if !gap.is_empty()
            && let Some(first) = replacement.first_mut()
            && !first.starts_with('\n')
        {
            *first = format!("{gap}{first}");
        }
        let mut out: Vec<String> = imports.iter().map(|s| (*s).to_owned()).collect();
        out.splice(start..start + remove.len(), replacement);
        if !gap.is_empty()
            && add.is_empty()
            && let Some(next) = out.get_mut(start)
            && !next.starts_with('\n')
        {
            *next = format!("{gap}{next}");
        }
        out
    } else if is_rust {
        let needle = old.trim_end_matches('\n');
        let repl = new.trim_end_matches('\n');
        let mut hits = norm_imports.iter().enumerate().filter_map(|(idx, entry)| {
            let places = crate::line_endings::occurrences(entry, needle);
            match places.as_slice() {
                [at] => Some((idx, Some(at.clone()))),
                [] => None,
                _ => Some((idx, None)),
            }
        });
        let (idx, Some(at)) = hits.next()? else {
            return None;
        };
        if hits.next().is_some() {
            return None;
        }
        let mut out: Vec<String> = imports.iter().map(|s| (*s).to_owned()).collect();
        let updated = format!(
            "{}{repl}{}",
            &norm_imports[idx][..at.start],
            &norm_imports[idx][at.end..]
        );
        out[idx] = updated;
        out
    } else {
        return None;
    };

    // File edits (`edit(path, old, new)`) always send the exact header list so language-specific
    // delta mergers (like Rust import sorting) never reorder lines or move attributes/comments.
    Some(json!({
        "tx_id": tx_id,
        "path": path,
        "external_imports": replaced,
        "confirm_clear": replaced.is_empty(),
    }))
}

/// Maximum number of closest/ambiguous symbol handles minted in error details and hints.
const MAX_ERROR_CANDIDATES: usize = 5;

/// Symbol kinds that can enclose nested declarations (such as `mod tests` or `impl Type`).
const ENCLOSING_KINDS: &[&str] = &[
    "mod",
    "module",
    "impl",
    "class",
    "namespace",
    "trait",
    "interface",
];

fn strip_impl_target(raw: &str) -> &str {
    let stripped = raw.strip_prefix("impl_").unwrap_or(raw);
    let stripped = stripped.split_once('#').map_or(stripped, |(name, _)| name);
    stripped
        .rsplit_once("_for_")
        .map_or(stripped, |(_, target)| target)
}

pub(super) fn looks_like_container_path(target: &str) -> bool {
    !target.starts_with("@s")
        && !target.starts_with("sym_")
        && !target.contains("::")
        && (target.contains('/') || target.contains('.'))
}

fn fallback_outline_matches(entry: &Value, qualifier: Option<&str>, name: &str) -> bool {
    let Some(entry_name) = entry["name"].as_str() else {
        return false;
    };
    match qualifier {
        None => {
            entry_name
                .strip_suffix(name)
                .is_some_and(|prefix| prefix.ends_with("::"))
                || entry_name.strip_prefix("impl_") == Some(name)
                || (entry["kind"] == "impl" && strip_impl_target(entry_name) == name)
        }
        Some(qualifier) => {
            let full_name = format!("{qualifier}::{name}");
            entry_name == full_name
                || entry_name
                    .strip_suffix(&full_name)
                    .is_some_and(|prefix| prefix.ends_with("::"))
        }
    }
}

fn enclosing_matches_qualifier(entry: &Value, qualifier: &str) -> bool {
    let entry_name = entry["name"].as_str().unwrap_or_default();
    let last = qualifier
        .rsplit_once("::")
        .map_or(qualifier, |(_, tail)| tail);
    let first = qualifier
        .split_once("::")
        .map_or(qualifier, |(head, _)| head);
    if entry_name == qualifier || entry_name == last || entry_name == first {
        return true;
    }
    if entry["kind"] == "impl" {
        let target = strip_impl_target(entry_name);
        if target == qualifier || target == last {
            return true;
        }
    }
    entry["namespace"].as_str() == Some(qualifier)
}

/// Whether `body` contains a declaration of `name` (e.g. `fn name`, `def name`, `struct name`).
fn body_defines_symbol(body: &str, name: &str) -> bool {
    const DECL_KEYWORDS: &[&str] = &[
        "fn",
        "def",
        "function",
        "struct",
        "enum",
        "trait",
        "type",
        "const",
        "static",
        "mod",
        "class",
        "interface",
    ];
    if name.is_empty() {
        return false;
    }
    let is_ident = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("//") || (trimmed.starts_with('#') && !trimmed.starts_with("#[")) {
            continue;
        }
        let mut rest = trimmed;
        while let Some(pos) = rest.find(name) {
            let before = &rest[..pos];
            let after = &rest[pos + name.len()..];
            let left_ok = before.chars().next_back().is_none_or(|ch| !is_ident(ch));
            let right_ok = after.chars().next().is_none_or(|ch| !is_ident(ch));
            if left_ok && right_ok && !before.contains("//") {
                let prev = before.trim_end().rsplit(char::is_whitespace).next();
                if prev.is_some_and(|tok| DECL_KEYWORDS.contains(&tok)) {
                    return true;
                }
            }
            rest = &rest[pos + name.len()..];
        }
    }
    false
}

fn format_candidate_hint(prefix: &str, candidates: &[Value]) -> String {
    let items: Vec<String> = candidates
        .iter()
        .filter_map(|candidate| {
            let handle = candidate["handle"].as_str()?;
            let selector = candidate["selector"].as_str()?;
            Some(format!("{handle} ({selector})"))
        })
        .collect();
    if items.is_empty() {
        prefix.to_owned()
    } else {
        let first_handle = candidates
            .first()
            .and_then(|candidate| candidate["handle"].as_str())
            .unwrap_or("@s1");
        format!(
            "{prefix} Candidates: {}. Retry with `sgp read {first_handle}` or one of these handles/selectors.",
            items.join(", ")
        )
    }
}

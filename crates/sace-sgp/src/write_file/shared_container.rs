//! `full_file_write_on_shared_container`: the advisory a `write_file` overwrite of an existing
//! multi-symbol file attaches to its report. The write is never refused; the advisory tells the
//! agent which symbols actually changed and how to edit them without rewriting the whole file,
//! because whole-file rewrites of shared hub files (`lib.rs`, `main.rs`, ...) are what turn
//! parallel agents' disjoint edits into rebase loops.

use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Advisory code attached to a report's `advisories`.
pub(super) const CODE: &str = "full_file_write_on_shared_container";

/// Symbol-targeted edit tools to use instead of a whole-file overwrite.
const FIX_HINT: &str = "Prefer symbol-targeted edits on shared files: the sgp `edit` op with \
     `target: \"path::Name\"` and `old`/`new` (or `body`), or the `replace_in_symbol` / \
     `write_symbol` tools; add new symbols with sgp `create`. Only the symbols listed in \
     `changed_symbols` were staged.";

fn id_list(report: &Value, key: &str) -> Vec<String> {
    report[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(ToOwned::to_owned)
        .collect()
}

/// The advisory for a finished `write_file` `report`, or `None` when the call created the file,
/// staged nothing, or the file held at most one symbol. `deleted_names` maps the ids of deleted
/// symbols (absent from the new file's `symbols`) to their names; `exact_bytes` is whether the
/// whole file's bytes were staged for exact publication.
pub(super) fn advisory(
    report: &Value,
    deleted_names: &BTreeMap<String, String>,
    exact_bytes: bool,
) -> Option<Value> {
    if report["overwritten"] != true || report["staged"] != true {
        return None;
    }
    let names: BTreeMap<&str, &str> = report["symbols"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| Some((entry["symbol_id"].as_str()?, entry["name"].as_str()?)))
        .collect();
    let updated = id_list(report, "updated_symbols");
    let reordered = id_list(report, "reordered_symbols");
    let deleted = id_list(report, "deleted_symbols");
    let unchanged = id_list(report, "unchanged_symbols").len();
    let symbols_in_file = unchanged + updated.len() + reordered.len() + deleted.len();
    if symbols_in_file <= 1 {
        return None;
    }
    let changes = [
        ("created", id_list(report, "created_symbols")),
        ("updated", updated),
        ("reordered", reordered),
        ("deleted", deleted),
    ];
    let changed_symbols: Vec<Value> = changes
        .iter()
        .flat_map(|(change, ids)| ids.iter().map(move |id| (*change, id)))
        .map(|(change, id)| {
            let name = names
                .get(id.as_str())
                .copied()
                .or_else(|| deleted_names.get(id).map(String::as_str));
            json!({ "symbol_id": id, "name": name, "change": change })
        })
        .collect();
    let path = report["path"].as_str().unwrap_or_default();
    let mut message = format!(
        "write_file rewrote all of `{path}` ({symbols_in_file} symbols) but only {} symbol(s) \
         changed; whole-file writes to files other agents also edit cause base_stale rebases \
         and write conflicts.",
        changed_symbols.len()
    );
    if !changes[2].1.is_empty() {
        message.push_str(
            " Reordered symbols are staged as writes too and conflict with concurrent edits to \
             them.",
        );
    }
    if exact_bytes {
        message.push_str(
            " The file's exact bytes were also staged: the commit is refused if another \
             transaction commits a change to this file first.",
        );
    }
    Some(json!({
        "code": CODE,
        "path": path,
        "symbols_in_file": symbols_in_file,
        "changed_symbols": changed_symbols,
        "unchanged_symbols": unchanged,
        "exact_bytes_staged": exact_bytes,
        "message": message,
        "fix_hint": FIX_HINT,
    }))
}

#[cfg(test)]
mod tests {
    use super::{CODE, advisory};
    use serde_json::json;
    use std::collections::BTreeMap;

    fn report(overwritten: bool, staged: bool) -> serde_json::Value {
        json!({
            "overwritten": overwritten,
            "staged": staged,
            "path": "src/emit.rs",
            "created_symbols": ["s_new"],
            "updated_symbols": ["s_a"],
            "reordered_symbols": [],
            "deleted_symbols": ["s_old"],
            "unchanged_symbols": ["s_b", "s_c"],
            "symbols": [
                {"symbol_id": "s_a", "name": "emit_header"},
                {"symbol_id": "s_new", "name": "emit_footer"},
                {"symbol_id": "s_b", "name": "b"},
                {"symbol_id": "s_c", "name": "c"},
            ],
        })
    }

    #[test]
    fn names_only_the_changed_symbols_of_a_shared_file() {
        let deleted = BTreeMap::from([("s_old".to_owned(), "emit_legacy".to_owned())]);
        let advisory = advisory(&report(true, true), &deleted, true).expect("advisory");
        assert_eq!(advisory["code"], CODE);
        assert_eq!(advisory["symbols_in_file"], 4);
        assert_eq!(advisory["unchanged_symbols"], 2);
        assert_eq!(
            advisory["changed_symbols"],
            json!([
                {"symbol_id": "s_new", "name": "emit_footer", "change": "created"},
                {"symbol_id": "s_a", "name": "emit_header", "change": "updated"},
                {"symbol_id": "s_old", "name": "emit_legacy", "change": "deleted"},
            ])
        );
        let hint = advisory["fix_hint"].as_str().expect("hint");
        assert!(hint.contains("replace_in_symbol") && hint.contains("`edit` op"));
        assert!(
            advisory["message"]
                .as_str()
                .is_some_and(|m| m.contains("exact bytes"))
        );
    }

    #[test]
    fn new_files_no_ops_and_single_symbol_files_get_no_advisory() {
        let none = BTreeMap::new();
        assert_eq!(advisory(&report(false, true), &none, false), None);
        assert_eq!(advisory(&report(true, false), &none, false), None);
        let single = json!({
            "overwritten": true, "staged": true, "path": "a.txt",
            "updated_symbols": ["s_a"], "symbols": [{"symbol_id": "s_a", "name": "a"}],
        });
        assert_eq!(advisory(&single, &none, false), None);
    }
}

//! Durable selectors for detached reads. Never rewrite the sticky session file:
//! another process may have staged or committed work since we opened it.

use super::args::usage;
use super::session::session_digest;
use super::{Result, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

type Handles = BTreeMap<u64, String>;

fn number(value: &Value) -> Option<u64> {
    value.as_str()?.strip_prefix("@s")?.parse().ok()
}

fn collect(value: &Value, parent_path: Option<&str>, handles: &mut Handles) {
    match value {
        Value::Object(fields) => {
            let path = value["path"].as_str().or(parent_path);
            if let (Some(index), Some(id)) = (number(&value["handle"]), value["symbol_id"].as_str())
            {
                // SGP parses any string containing :: as path::Name, even when
                // it is an adapter's native ID. Use the actual path and full name.
                if id.contains("::") {
                    let name = value["name"]
                        .as_str()
                        .or_else(|| value["display_name"].as_str());
                    if let (Some(path), Some(name)) = (path, name) {
                        handles.insert(index, format!("{path}::{name}"));
                    }
                } else {
                    handles.insert(index, id.to_owned());
                }
            }
            for child in fields.values() {
                collect(child, path, handles);
            }
        }
        Value::Array(items) => {
            for child in items {
                collect(child, parent_path, handles);
            }
        }
        _ => {}
    }
}

fn load(path: &Path) -> Result<Handles> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Handles::new()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn remember(path: &Path, body: &Value) -> Result<()> {
    let mut updates = Handles::new();
    collect(&body["result"]["steps"], None, &mut updates);
    if updates.is_empty() {
        return Ok(());
    }
    // Serialize only the local merge, never the network round trip.
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let lock = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    let mut handles = load(path)?;
    handles.append(&mut updates);
    while handles.len() > sace_sgp::sgp_session::MAX_SESSION_HANDLES {
        handles.pop_first();
    }
    super::super::write_private(path, &serde_json::to_vec(&handles)?)
}

fn resolve(value: &mut Value, handles: &Handles) {
    if let Some(items) = value.as_array_mut() {
        for item in items {
            resolve(item, handles);
        }
    } else if let Some(id) = number(value).and_then(|n| handles.get(&n)) {
        *value = Value::String(id.clone());
    }
}

pub(super) fn prepare(session: &Path, payload: &mut Value) -> Result<PathBuf> {
    let branch = payload
        .pointer("/tx/ref")
        .and_then(Value::as_str)
        .unwrap_or("main");
    let key = session
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let scope = session_digest("no-tx", branch, key);
    let path = session.with_file_name(format!("{scope}.handles"));
    if !payload["tx"]["tx_id"].is_null() {
        return Err(usage("--no-tx cannot use an explicit pipeline transaction"));
    }
    let handles = load(&path)?;
    for step in payload["steps"].as_array_mut().into_iter().flatten() {
        // A missing tx_id alone does not stop the server opening a transaction.
        let op = step["op"].as_str().unwrap_or_default();
        if !step["tx_id"].is_null()
            || matches!(
                op,
                "edit"
                    | "create"
                    | "delete"
                    | "delete_file"
                    | "rename"
                    | "imports"
                    | "rebase"
                    | "commit"
                    | "abort"
                    | "write_file"
                    | "move"
                    | "preview"
                    | "stage_batch"
            )
            || (op == "replace" && step["dry_run"] != true)
        {
            return Err(usage(format!("--no-tx cannot run transaction step `{op}`")));
        }
        for key in ["target", "targets", "symbol_id", "symbol_ids"] {
            if let Some(value) = step.get_mut(key) {
                resolve(value, &handles);
            }
        }
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::{Result, prepare, remember};
    use serde_json::json;

    #[test]
    fn detached_handles_survive_reopen_without_rewriting_a_transaction() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("sgp-handles-{}", std::process::id()));
        let session = dir.join("session.json");
        let mut grep = json!({"steps":[{"op":"grep","pattern":"needle"}]});
        let path = prepare(&session, &mut grep)?;
        remember(
            &path,
            &json!({"result":{"steps":[{"result":{"hits":[
                {"symbol_id":"sym_a","handle":"@s65"}
            ]}}]}}),
        )?;
        assert!(!session.exists());
        std::fs::write(&session, br#"{"tx_id":42}"#)?;
        let read = json!({"steps":[{"op":"read","targets":["@s65","sym_b"]},
            {"op":"grep","pattern":"@s65"}]});
        let mut request = read.clone();
        prepare(&session, &mut request)?;
        assert_eq!(request["steps"][0]["targets"], json!(["sym_a", "sym_b"]));
        assert_eq!(request["steps"][1]["pattern"], "@s65");
        assert!(request["tx"].is_null());
        let mut other = read.clone();
        other["tx"] = json!({"ref":"topic"});
        assert_ne!(prepare(&session, &mut other)?, path);
        assert_eq!(other["steps"], read["steps"]);
        assert!(!prepare(&dir.join("other.json"), &mut other)?.exists());
        assert_eq!(std::fs::read(&session)?, br#"{"tx_id":42}"#);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn qualified_adapter_ids_use_real_paths_in_hits_and_nested_symbols() {
        let mut handles = super::Handles::new();
        let results = json!([
            {"hits":[{"symbol_id":"sal:value:a::f","handle":"@s2","path":"a.sal","name":"a::f"}]},
            {"path":"b.sal","symbol":{"symbol_id":"sal:value:b::g","handle":"@s3","display_name":"b::g"}}
        ]);
        super::collect(&results, None, &mut handles);
        assert_eq!(handles[&2], "a.sal::a::f");
        assert_eq!(handles[&3], "b.sal::b::g");
    }

    #[test]
    fn detached_pipelines_cannot_join_or_open_a_transaction() {
        let path = std::path::Path::new("session.json");
        for mut payload in [
            json!({"tx":{"tx_id":9},"steps":[{"op":"read"}]}),
            json!({"steps":[{"op":"list"},{"op":"edit"}]}),
        ] {
            assert!(prepare(path, &mut payload).is_err());
        }
    }
}

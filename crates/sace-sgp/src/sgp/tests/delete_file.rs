//! `delete_file`: a first-class whole-file delete op. It expands to `delete` + container scope +
//! `cascade_symbols`, so it tombstones every live symbol and also removes an already-empty
//! (0-symbol, "zombie") container.

use super::{call, fixture, successful};
use crate::sgp::normalize_consolidated_steps;
use serde_json::{Value, json};

fn listed_paths(server: &mut crate::SgpServer, store: &mut sace_engine::MemoryStore) -> Value {
    successful(call(
        server,
        store,
        "list_containers",
        json!({"paths_only": true}),
    ))
}

#[test]
fn delete_file_expands_to_a_cascading_container_delete() {
    let mut steps = vec![
        json!({"op": "delete_file", "path": "notes/a.txt"}),
        json!({"op": "delete_file", "target": "notes/b.txt"}),
        json!({"op": "delete_file", "container_id": "ctr_c"}),
    ];
    assert!(normalize_consolidated_steps(&mut steps).is_ok());
    assert_eq!(
        steps,
        vec![
            json!({"op": "delete", "path": "notes/a.txt", "scope": "file", "cascade_symbols": true}),
            json!({"op": "delete", "path": "notes/b.txt", "scope": "file", "cascade_symbols": true}),
            json!({"op": "delete", "container_id": "ctr_c", "scope": "file", "cascade_symbols": true}),
        ]
    );
    let mut missing = vec![json!({"op": "delete_file"})];
    assert!(normalize_consolidated_steps(&mut missing).is_err());
}

#[test]
fn delete_file_removes_a_file_and_tombstones_its_symbols() {
    let (mut server, mut store) = fixture(false);
    let result = successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({"steps": [
            {"op": "delete_file", "path": "caller.txt"},
            {"op": "commit", "message": "Drop caller.txt"},
        ]}),
    ));
    let deleted = &result["steps"][0]["result"];
    assert_eq!(deleted["container_id"], "ctr_caller", "{result}");
    assert_eq!(deleted["tombstoned"], json!(["sym_caller"]), "{result}");
    assert!(
        result["steps"][1]["result"]["commit_id"].is_string(),
        "{result}"
    );
    let listed = listed_paths(&mut server, &mut store);
    assert!(!listed.to_string().contains("caller.txt"), "{listed}");
    assert!(listed.to_string().contains("target.txt"), "{listed}");
}

#[test]
fn delete_file_removes_an_already_empty_container() {
    let (mut server, mut store) = fixture(false);
    // Deleting the only symbol leaves a 0-symbol ("zombie") caller.txt behind.
    successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({"steps": [
            {"op": "delete", "target": "sym_caller"},
            {"op": "commit", "message": "Drop the only symbol"},
        ]}),
    ));
    let listed = listed_paths(&mut server, &mut store);
    assert!(listed.to_string().contains("caller.txt"), "{listed}");

    let result = successful(call(
        &mut server,
        &mut store,
        "sgp",
        json!({"steps": [
            {"op": "delete_file", "path": "caller.txt"},
            {"op": "commit", "message": "Drop empty caller.txt"},
        ]}),
    ));
    let deleted = &result["steps"][0]["result"];
    assert_eq!(deleted["container_id"], "ctr_caller", "{result}");
    assert_eq!(deleted["tombstoned"], json!([]), "{result}");
    assert!(
        result["steps"][1]["result"]["commit_id"].is_string(),
        "{result}"
    );
    let listed = listed_paths(&mut server, &mut store);
    assert!(!listed.to_string().contains("caller.txt"), "{listed}");
}

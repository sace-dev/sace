use super::{EdgeKind, impacted};
use crate::import::import_repo;

#[test]
fn workspace_dependency_edges_follow_cargo_names_and_renames() {
    let root = std::env::temp_dir().join(format!(
        "sace-rs-workspace-dependencies-{}",
        std::process::id()
    ));
    for (path, source) in [
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"util\", \"types\", \"client\", \"unrelated\"]\nresolver = \"2\"\n",
        ),
        (
            "util/Cargo.toml",
            "[package]\nname = \"math-kit\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("util/src/lib.rs", "pub fn add() {}\n"),
        (
            "types/Cargo.toml",
            "[package]\nname = \"data-kit\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[lib]\nname = \"actual_types\"\npath = \"code/entry.rs\"\n",
        ),
        ("types/code/entry.rs", "pub mod api;\n"),
        (
            "types/code/api.rs",
            "pub struct Record;\npub fn read() {}\n",
        ),
        (
            "client/Cargo.toml",
            "[package]\nname = \"client\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\nmath-kit = { path = \"../util\" }\nrecord-api = { package = \"data-kit\", path = \"../types\" }\n",
        ),
        (
            "client/src/lib.rs",
            "extern crate record_api as local_types;\nuse ::record_api::api::Record;\n\npub fn consume(_: Record) {\n    math_kit::add();\n    local_types::api::read();\n}\n",
        ),
        (
            "unrelated/Cargo.toml",
            "[package]\nname = \"unrelated\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "unrelated/src/lib.rs",
            "pub fn missing_dependency() { math_kit::add(); }\n",
        ),
    ] {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, source).unwrap();
    }
    let snapshot = import_repo(&root).unwrap();
    std::fs::remove_dir_all(&root).unwrap();
    let find = |name| {
        snapshot
            .symbols
            .values()
            .find(|symbol| symbol.display_name == name)
            .unwrap()
    };
    let caller = find("consume");
    for (target, kind) in [
        ("add", EdgeKind::Calls),
        ("read", EdgeKind::Calls),
        ("Record", EdgeKind::TypeRef),
    ] {
        let target = find(target);
        assert!(
            caller
                .refs
                .iter()
                .any(|edge| edge.to == target.symbol_id && edge.kind == kind),
            "{caller:?} -> {target:?}"
        );
        assert!(impacted(&snapshot, &target.symbol_id).contains(&caller.symbol_id));
    }
    let record = find("Record");
    assert!(
        snapshot.containers[&caller.container_id]
            .dep_order
            .iter()
            .any(|entry| entry.container_id == record.container_id)
    );
    assert!(
        !impacted(&snapshot, &find("add").symbol_id)
            .contains(&find("missing_dependency").symbol_id)
    );
}

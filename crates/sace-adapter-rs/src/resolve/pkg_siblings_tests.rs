use std::collections::BTreeSet;

#[test]
fn dep_order_links_sibling_targets_within_same_cargo_package_only() {
    let dir = std::env::temp_dir().join(format!("sace-rs-pkg-siblings-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for (rel, body) in [
        (
            "Cargo.toml",
            "[workspace]\nmembers = [\"crates/app\", \"crates/other\"]\n",
        ),
        (
            "crates/app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n                 [[bin]]\nname = \"app\"\npath = \"src/main.rs\"\n                 [[bin]]\nname = \"custom\"\npath = \"cli/custom.rs\"\n",
        ),
        (
            "crates/app/src/lib.rs",
            "pub mod util;\npub fn lib_fn() -> i32 { util::val() }\n",
        ),
        ("crates/app/src/util.rs", "pub fn val() -> i32 { 1 }\n"),
        ("crates/app/src/main.rs", "fn main() { let _ = 1; }\n"),
        ("crates/app/src/bin/tool.rs", "fn main() { let _ = 2; }\n"),
        ("crates/app/cli/custom.rs", "fn main() { let _ = 3; }\n"),
        (
            "crates/other/Cargo.toml",
            "[package]\nname = \"other\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "crates/other/src/lib.rs",
            "pub fn unrelated() -> i32 { 0 }\n",
        ),
    ] {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, body).unwrap();
    }
    let snap = crate::import::import_repo(&dir).unwrap();
    let _ = std::fs::remove_dir_all(&dir);

    let closure_paths = |seed_path: &str| -> BTreeSet<String> {
        let seed = snap
            .containers
            .values()
            .find(|c| c.path_meta == seed_path)
            .unwrap()
            .container_id
            .clone();
        let mut visited = BTreeSet::new();
        let mut stack = vec![seed];
        while let Some(cid) = stack.pop() {
            if !visited.insert(cid.clone()) {
                continue;
            }
            if let Some(c) = snap.containers.get(&cid) {
                for d in &c.dep_order {
                    stack.push(d.container_id.clone());
                }
            }
        }
        visited
            .into_iter()
            .filter_map(|cid| snap.containers.get(&cid).map(|c| c.path_meta.clone()))
            .collect()
    };

    let expected: BTreeSet<String> = [
        "crates/app/src/lib.rs",
        "crates/app/src/util.rs",
        "crates/app/src/main.rs",
        "crates/app/src/bin/tool.rs",
        "crates/app/cli/custom.rs",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();

    assert_eq!(closure_paths("crates/app/src/util.rs"), expected);
    assert_eq!(closure_paths("crates/app/src/main.rs"), expected);
    assert_eq!(closure_paths("crates/app/cli/custom.rs"), expected);
    assert_eq!(
        closure_paths("crates/other/src/lib.rs"),
        BTreeSet::from(["crates/other/src/lib.rs".to_owned()])
    );
}

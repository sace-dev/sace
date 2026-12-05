use super::{MoveRequest, plan};
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture(PathBuf);

impl Fixture {
    fn new(files: &[(&str, &str)]) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "sace-rs-moves-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        let fixture = Self(path);
        for (file, body) in files {
            let file = fixture.0.join(file);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, body).unwrap();
        }
        fixture
    }

    fn plan(&self, from: &str, to: &str) -> Result<Value, String> {
        let snapshot = crate::import::import_repo(&self.0)?;
        let request = MoveRequest {
            from_path: from.into(),
            to_path: to.into(),
        };
        Ok(serde_json::to_value(plan(&snapshot, &[request], Some(&self.0))?).unwrap())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn rename_file_rewrites_declaration_imports_and_callers() {
    let f = Fixture::new(&[
        (
            "Cargo.toml",
            "[package]\nname = 'move-demo'\nversion = '0.1.0'\n",
        ),
        (
            "src/lib.rs",
            "pub mod bar;\nuse crate::{bar::f, bar as retained};\npub fn g() { crate::bar::f(); bar::f(); let _ = \"crate::bar::f()\"; }\n",
        ),
        ("src/bar.rs", "pub fn f() {}\n"),
        (
            "tests/external.rs",
            "use move_demo::bar::f;\nfn test() { move_demo::bar::f(); }\n",
        ),
    ]);
    let result = f.plan("src/bar.rs", "src/baz.rs").unwrap();
    assert_eq!(result["container_renames"][0]["to_path"], "src/baz.rs");
    let lib = &result["file_rewrites"][0];
    assert_eq!(lib["path"], "src/lib.rs");
    let headers = lib["external_imports"].to_string();
    assert!(headers.contains("crate::baz::f"), "{headers}");
    assert!(headers.contains("crate::baz as retained"), "{headers}");
    let rewrites = lib["symbol_rewrites"].as_array().unwrap();
    assert!(
        rewrites.iter().any(|w| w["body"] == "pub mod baz;"),
        "{lib}"
    );
    assert!(
        rewrites.iter().any(|w| w["body"].as_str().is_some_and(|b| b
            .matches("crate::baz::f();")
            .count()
            == 2
            && b.contains("\"crate::bar::f()\""))),
        "{lib}"
    );
    assert!(
        result["file_rewrites"][1]
            .to_string()
            .contains("move_demo::baz::f")
    );
    assert_eq!(
        result["symbol_names"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap(),
        "baz"
    );
}

/// #281: the planner only parses texts that can mention a moved module; a move in a large
/// workspace must not `syn`-parse every unrelated symbol, yet still rewrites every caller.
#[test]
fn unrelated_containers_are_not_parsed() {
    use std::fmt::Write as _;
    let mut files = vec![
        (
            "Cargo.toml".to_string(),
            "[package]\nname = 'move-demo'\nversion = '0.1.0'\n".to_string(),
        ),
        (
            "src/lib.rs".to_string(),
            "pub mod bar;\npub mod user;\n".to_string(),
        ),
        ("src/bar.rs".to_string(), "pub fn f() {}\n".to_string()),
        (
            "src/user.rs".to_string(),
            "pub fn g() { crate::bar::f(); }\n".to_string(),
        ),
    ];
    let mut lib = "pub mod bar;\npub mod user;\n".to_string();
    for i in 0..40 {
        _ = writeln!(lib, "pub mod other{i};");
        files.push((
            format!("src/other{i}.rs"),
            format!("pub fn h{i}() -> u32 {{ {i} }}\npub struct S{i}(u32);\n"),
        ));
    }
    files[1].1 = lib;
    let borrowed: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, body)| (path.as_str(), body.as_str()))
        .collect();
    let f = Fixture::new(&borrowed);
    super::REWRITE_PARSES.with(|parses| parses.set(0));
    let result = f.plan("src/bar.rs", "src/baz.rs").unwrap();
    let parses = super::REWRITE_PARSES.with(std::cell::Cell::get);
    assert!(
        result.to_string().contains("crate::baz::f()"),
        "the caller is still rewritten: {result}"
    );
    assert!(
        result.to_string().contains("pub mod baz;"),
        "the declaration is still rewritten: {result}"
    );
    assert!(
        parses < 10,
        "only the moved file, its declaration and its caller are parsed, not 80 unrelated \
         symbols: {parses} parses"
    );
}

#[test]
fn physical_subdirectory_move_retains_the_module_attachment() {
    let f = Fixture::new(&[
        (
            "src/lib.rs",
            "pub mod bar;\npub fn helper() {}\npub fn main() { crate::bar::f(); }\n",
        ),
        (
            "src/bar.rs",
            "use super::helper;\npub fn f() { helper(); }\n",
        ),
    ]);
    let result = f.plan("src/bar.rs", "src/sub/bar.rs").unwrap();
    assert_eq!(result["container_renames"][0]["to_path"], "src/sub/bar.rs");
    let rewrites = &result["file_rewrites"][0]["symbol_rewrites"];
    assert_eq!(rewrites.as_array().unwrap().len(), 1, "{result}");
    assert_eq!(
        rewrites[0]["body"],
        "#[path = \"sub/bar.rs\"]\npub mod bar;"
    );
}

#[test]
fn directory_prefix_and_relative_imports_follow_the_renamed_module() {
    let f = Fixture::new(&[
        ("src/lib.rs", "pub mod first;\n"),
        ("src/first/mod.rs", "pub mod child;\npub fn f() {}\n"),
        (
            "src/first/child.rs",
            "use super::f;\npub fn g() { crate::first::f(); }\n",
        ),
    ]);
    let result = f.plan("src/first/", "src/next/").unwrap();
    assert_eq!(result["container_renames"].as_array().unwrap().len(), 2);
    let child = &result["container_renames"][0];
    assert_eq!(child["to_path"], "src/next/child.rs");
    assert!(child.to_string().contains("crate::next::f"));
    assert_eq!(
        result["file_rewrites"][0]["symbol_rewrites"][0]["body"],
        "pub mod next;"
    );
}

#[test]
fn reports_explicit_paths_and_manifest_targets() {
    let f = Fixture::new(&[
        (
            "Cargo.toml",
            "[package]\nname = 'demo'\nversion = '0.1.0'\n[[bin]]\npath = 'src/bin/old.rs' # keep\n",
        ),
        (
            "src/lib.rs",
            "#[path = \"bin/old.rs\"]\nmod old;\nconst TEXT: &str = include_str!(\"bin/old.rs\");\n",
        ),
        ("src/bin/old.rs", "fn main() {}\n"),
    ]);
    let result = f.plan("src/bin/old.rs", "src/bin/new.rs").unwrap();
    assert_eq!(
        result["external_file_edits"][0]["after"],
        "path = 'src/bin/new.rs' # keep"
    );
    assert_eq!(
        result["dynamic_string_warnings"].as_array().unwrap().len(),
        2
    );
    assert!(
        result["file_rewrites"][0]
            .to_string()
            .contains("bin/new.rs")
    );
}

#[test]
fn rejects_invalid_moves() {
    let f = Fixture::new(&[
        (
            "Cargo.toml",
            "[package]\nname = 'demo'\nversion = '0.1.0'\n",
        ),
        ("src/lib.rs", "mod old;\n"),
        ("src/old.rs", "fn f() {}\n"),
    ]);
    for (from, to) in [
        ("", "src/new.rs"),
        ("missing.rs", "src/new.rs"),
        ("src/old.rs", "src/lib.rs"),
        ("src/old.rs", "src/new.txt"),
        ("src/old.rs", "../new.rs"),
        ("src/old.rs", "crates/another/src/new.rs"),
        ("Cargo.toml", "other/Cargo.toml"),
    ] {
        assert!(f.plan(from, to).is_err(), "{from} -> {to}");
    }
    assert!(plan(&crate::model::Snapshot::default(), &[], None).is_err());
}

#[test]
fn move_containers_rpc_returns_the_module_rename_and_preserves_its_id() {
    let f = Fixture::new(&[
        ("src/lib.rs", "pub mod old;\n"),
        ("src/old.rs", "pub struct Example;\n"),
    ]);
    let snapshot = crate::import::import_repo(&f.0).unwrap();
    let module = snapshot
        .symbols
        .values()
        .find(|sv| sv.kind == "mod")
        .unwrap();
    let params = json!({
        "snapshot": snapshot,
        "moves": [{"from_path": "src/old.rs", "to_path": "src/new.rs"}]
    });
    let result = crate::stdio::handle(
        &crate::RustAdapter::default(),
        "plan_move_containers",
        &params,
    )
    .unwrap();
    assert_eq!(result["symbol_names"][&module.symbol_id], "new");
    assert_eq!(
        result["file_rewrites"][0]["symbol_rewrites"][0]["symbol_id"],
        module.symbol_id
    );
}

#[test]
fn preserves_self_receivers_and_restricted_visibilities_in_moved_files() {
    let f = Fixture::new(&[
        ("src/lib.rs", "pub mod first;\n"),
        ("src/first.rs", "pub mod child;\n"),
        (
            "src/first/child.rs",
            concat!(
                "pub(super) struct Boxed { val: u32 }\n",
                "pub(self) fn helper() -> u32 { 1 }\n",
                "pub(in crate::first) fn scoped() -> u32 { self::helper() }\n",
                "impl Boxed {\n",
                "    pub(super) fn read(&self) -> u32 { self.val + self.extra() }\n",
                "    fn extra(&self) -> u32 { self.val }\n",
                "    pub(super) fn into_self(self) -> Self { self }\n",
                "}\n",
            ),
        ),
    ]);
    let snapshot = crate::import::import_repo(&f.0).unwrap();
    let moves = vec![
        MoveRequest {
            from_path: "src/first.rs".into(),
            to_path: "src/next.rs".into(),
        },
        MoveRequest {
            from_path: "src/first".into(),
            to_path: "src/next".into(),
        },
    ];
    let result = plan(&snapshot, &moves, Some(&f.0)).unwrap();
    let value = serde_json::to_value(&result).unwrap();
    let child_rewrites: Vec<String> = value["container_renames"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["to_path"] == "src/next/child.rs")
        .flat_map(|r| r["symbol_rewrites"].as_array().unwrap().iter())
        .map(|sr| sr["body"].as_str().unwrap().to_string())
        .collect();
    let joined = child_rewrites.join("\n");
    // Every rewritten symbol must stay valid Rust syntax: no `crate::...` replacing `self`,
    // no `pub(crate::...)` missing `in`.
    for body in &child_rewrites {
        assert!(
            syn::parse_file(body).is_ok(),
            "rewritten body is invalid Rust:\n{body}"
        );
    }
    assert!(
        !joined.contains("pub(crate::"),
        "bare pub(super)/pub(self) must never become invalid pub(crate::...):\n{joined}"
    );
    assert!(
        !joined.contains("crate::next::child.val")
            && !joined.contains("crate::next::child.extra")
            && !joined.contains("{ crate::next::child }"),
        "bare `self` receiver must never be rewritten:\n{joined}"
    );
    assert!(
        joined.contains("pub(in crate::next) fn scoped"),
        "explicit `pub(in crate::first)` must rewrite to `pub(in crate::next)`:\n{joined}"
    );
}

#[test]
fn explicit_path_parent_uses_parent_dir_for_child_mod_declarations() {
    let f = Fixture::new(&[
        ("src/lib.rs", "pub mod foo;\n"),
        ("src/foo.rs", "pub mod child;\n"),
        ("src/foo/child.rs", "pub fn val() -> u32 { 7 }\n"),
    ]);
    let snapshot = crate::import::import_repo(&f.0).unwrap();
    let moves = vec![
        MoveRequest {
            from_path: "src/foo.rs".into(),
            to_path: "src/sub/foo.rs".into(),
        },
        MoveRequest {
            from_path: "src/foo/child.rs".into(),
            to_path: "src/sub/foo/child.rs".into(),
        },
    ];
    let result = plan(&snapshot, &moves, Some(&f.0)).unwrap();
    let value = serde_json::to_value(&result).unwrap();
    let lib_rewrite = value["file_rewrites"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["path"] == "src/lib.rs")
        .expect("src/lib.rs rewritten");
    assert!(
        lib_rewrite
            .to_string()
            .contains("#[path = \\\"sub/foo.rs\\\"]"),
        "src/lib.rs should attach #[path = \"sub/foo.rs\"]: {lib_rewrite}"
    );
    let foo_rename = value["container_renames"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["to_path"] == "src/sub/foo.rs")
        .expect("src/sub/foo.rs must rewrite pub mod child with #[path]");
    assert!(
        foo_rename
            .to_string()
            .contains("#[path = \\\"foo/child.rs\\\"]"),
        "src/sub/foo.rs loaded via #[path] resolves child mods relative to src/sub/: {foo_rename}"
    );
}

#[test]
fn cyclic_explicit_path_declarations_fail_closed_instead_of_hanging() {
    let f = Fixture::new(&[
        ("src/a.rs", "mod inner { #[path = \"b.rs\"] mod b; }\n"),
        (
            "src/a/inner/b.rs",
            "mod inner { #[path = \"../../../../a.rs\"] mod a; }\n",
        ),
    ]);
    let snapshot = crate::import::import_repo(&f.0).unwrap();
    let moves = vec![MoveRequest {
        from_path: "src/a.rs".into(),
        to_path: "src/c.rs".into(),
    }];
    let Err(err) = plan(&snapshot, &moves, Some(&f.0)) else {
        panic!("expected cyclic #[path] declarations to fail closed");
    };
    assert!(
        err.contains("cycle or exceed 128 levels"),
        "expected bounded cycle error, got: {err}"
    );
}

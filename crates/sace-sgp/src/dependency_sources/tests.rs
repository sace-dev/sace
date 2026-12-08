use super::{Language, layouts, read};
use crate::{SgpServer, ToolRequest};
use sace_host::ScratchDir;
use serde_json::json;
use std::fs;
use std::path::Path;

fn put(root: &Path, path: &str, text: &str) {
    let file = root.join(path);
    fs::create_dir_all(file.parent().expect("file parent")).expect("create parent");
    fs::write(file, text).expect("write fixture");
}

fn example_node(root: &Path) {
    put(
        root,
        "node_modules/@org/demo/package.json",
        r#"{"name":"@org/demo","version":"1.2.3","exports":{".":{"import":{"types":"./types/index.d.mts","default":"./dist/index.mjs"}},"./utilities/*":{"types":"./types/*.d.ts"}}}"#,
    );
    put(
        root,
        "node_modules/@org/demo/types/index.d.mts",
        "export declare function greeting(name: string): string;\n",
    );
    put(
        root,
        "node_modules/@org/demo/types/format.d.ts",
        "export * from './format-detail.js';\n",
    );
    put(
        root,
        "node_modules/@org/demo/types/format-detail.d.ts",
        "export declare function format(n: number): string;\n",
    );
}

#[test]
fn npm_conditional_types_can_be_read_without_a_dependency_index_or_ref() {
    let fixture = ScratchDir::new("sace-dep-read").expect("fixture");
    example_node(fixture.path());
    let mut server = SgpServer::new(1, 10).with_repo_root(fixture.path());
    let mut store = sace_engine::MemoryStore::default();
    let request = ToolRequest {
        session_id: "dep-test".into(),
        tool: "sgp".into(),
        params: json!({"steps": [{"op": "dep_read", "package": "@org/demo::greeting"}]}),
    };
    let result = server.handle(&mut store, &sace_adapter_text::TextAdapter::new(), &request);
    assert!(result.ok, "{:?}", result.result);
    let output = &result.result["steps"][0]["result"];
    assert_eq!(output["read_only"], true);
    assert_eq!(output["version"], "1.2.3");
    assert_eq!(output["symbols"][0]["path"], "types/index.d.mts");
    assert_eq!(output["symbols"][0]["line"], 1);
    assert_eq!(output["symbols"][0]["name"], "greeting");
    assert!(
        output["symbols"][0]["body"]
            .as_str()
            .unwrap()
            .contains("name: string")
    );
    assert!(!server.dep_cache().is_open());
}

#[test]
fn npm_export_subpaths_are_resolved_and_confined() {
    let fixture = ScratchDir::new("sace-dep-subpath").expect("fixture");
    example_node(fixture.path());
    let adapter = sace_adapter_ts::TsAdapter::default();
    let found = read(
        &adapter,
        fixture.path(),
        "@org/demo/utilities/format::format",
        Some("typescript"),
    )
    .expect("exported subpath");
    assert_eq!(
        found.files,
        ["types/format.d.ts", "types/format-detail.d.ts"]
    );
    assert_eq!(found.symbols[0].name, "format");
    assert_eq!(found.symbols[0].path, "types/format-detail.d.ts");
    assert!(
        read(
            &adapter,
            fixture.path(),
            "@org/demo/types/index",
            Some("typescript")
        )
        .is_err()
    );
    for path in ["../demo", "/etc/passwd", "@org/../../demo", "demo\\.."] {
        assert!(read(&adapter, fixture.path(), path, None).is_err());
    }
}

#[cfg(unix)]
#[test]
fn package_and_declaration_symlinks_cannot_escape() {
    let fixture = ScratchDir::new("sace-dep-source").expect("fixture");
    let external = ScratchDir::new("sace-dep-external").expect("external fixture");
    put(external.path(), "package.json", r#"{"name":"outside"}"#);
    put(
        external.path(),
        "index.d.ts",
        "export declare const forbidden: string;",
    );
    example_node(fixture.path());
    sace_host::link_any(
        external.path(),
        &fixture.path().join("node_modules/outside"),
    )
    .expect("link package");
    let path = fixture
        .path()
        .join("node_modules/@org/demo/types/index.d.mts");
    fs::remove_file(&path).expect("replace declaration");
    sace_host::link_any(&external.path().join("index.d.ts"), &path).expect("link declaration");
    let adapter = sace_adapter_ts::TsAdapter::default();
    for selector in ["outside::forbidden", "@org/demo::forbidden"] {
        assert!(read(&adapter, fixture.path(), selector, Some("typescript")).is_err());
    }
}

#[test]
fn installed_layouts_take_metadata_from_the_project() {
    let fixture = ScratchDir::new("sace-dep-layouts").expect("fixture");
    let root = fixture.path();
    put(root, ".venv/pyvenv.cfg", "home = ignored\n");
    put(
        root,
        ".venv/lib/python3.13/site-packages/fixture_python/__init__.py",
        "pass",
    );
    put(
        root,
        "lake-manifest.json",
        r#"{"packages":[{"name":"mathlib","rev":"abc"}]}"#,
    );
    put(
        root,
        ".lake/packages/mathlib/Mathlib.lean",
        "def math : Nat := 4",
    );
    put(
        root,
        "vendor/composer/installed.json",
        r#"{"packages":[{"name":"acme/demo","version":"3.0","install-path":"../acme/demo"}]}"#,
    );
    put(
        root,
        "vendor/acme/demo/Example.php",
        "<?php class Example {}",
    );
    put(
        root,
        "vendor/modules.txt",
        "# example.com/acme v1.2.0\nexample.com/acme/api\n",
    );
    put(
        root,
        "vendor/example.com/acme/api/example.go",
        "package api",
    );
    put(
        root,
        "Package.resolved",
        r#"{"pins":[{"identity":"swift-demo","location":"https://example.invalid/Swift-Demo.git","state":{"version":"2.0.0"}}]}"#,
    );
    put(
        root,
        ".build/checkouts/Swift-Demo/Sources/Example.swift",
        "public struct Example {}",
    );
    put(
        root,
        ".terraform/modules/modules.json",
        r#"{"Modules":[{"Key":"network","Dir":".terraform/modules/network","Version":"1.0.0"}]}"#,
    );
    put(
        root,
        ".terraform/modules/network/outputs.tf",
        r#"output "name" { value = "fixture" }"#,
    );
    let root = sace_host::canonical_plain(root).expect("canonical root");
    for (language, name, version) in [
        (Language::Python, "fixture_python", None),
        (Language::Lean, "mathlib", Some("abc")),
        (Language::Php, "acme/demo", Some("3.0")),
        (Language::Go, "example.com/acme/api", Some("v1.2.0")),
        (Language::Swift, "swift-demo", Some("2.0.0")),
        (Language::Hcl, "network", Some("1.0.0")),
    ] {
        let packages = layouts::locate(&root, name, language).expect("resolve package");
        assert_eq!(packages.len(), 1, "{language:?}");
        assert_eq!(packages[0].version.as_deref(), version, "{language:?}");
        assert!(packages[0].directory.starts_with(&root));
    }
}

#[test]
fn cargo_registry_reads_only_a_lockfile_pinned_crate() {
    let fixture = ScratchDir::new("sace-dep-cargo").expect("fixture");
    let root = sace_host::canonical_plain(fixture.path()).expect("canonical root");
    put(
        &root,
        "Cargo.lock",
        "[[package]]\nname = \"demo\"\nversion = \"1.0.0\"\nsource = \"registry+https://example.invalid/\"\n",
    );
    for version in ["1.0.0", "2.0.0"] {
        put(
            &root,
            &format!("cargo/registry/src/index/demo-{version}/Cargo.toml"),
            &format!(
                "[package]\nname = \"demo\"\nversion = \"{version}\"\n[lib]\npath = \"bindings.rs\"\n"
            ),
        );
    }
    let cargo = root.join("cargo");
    let packages = layouts::rust_packages(&root, "demo", Some(&cargo)).expect("Cargo pins");
    assert_eq!(packages.len(), 1);
    assert_eq!(packages[0].version.as_deref(), Some("1.0.0"));
    assert_eq!(packages[0].preferred, ["bindings.rs"]);
    assert!(
        layouts::rust_packages(&root, "demo@2.0.0", Some(&cargo))
            .expect("Cargo pins")
            .is_empty()
    );
}

#[test]
fn ambiguous_cargo_lookup_bounds_metadata_reads_and_accepts_a_pinned_version() {
    use std::fmt::Write as _;

    let fixture = ScratchDir::new("sace-dep-cargo-budget").expect("fixture");
    let root = sace_host::canonical_plain(fixture.path()).expect("canonical root");
    let mut lock = String::new();
    for patch in 0..17 {
        let version = format!("1.0.{patch}");
        writeln!(
            lock,
            "[[package]]\nname = \"demo\"\nversion = \"{version}\"\nsource = \"registry+https://example.invalid/\""
        )
        .expect("write lock text");
        put(
            &root,
            &format!("cargo/registry/src/index/demo-{version}/Cargo.toml"),
            &format!("[package]\nname = \"demo\"\nversion = \"{version}\"\n"),
        );
    }
    put(&root, "Cargo.lock", &lock);
    let cargo = root.join("cargo");
    let error = layouts::rust_packages(&root, "demo", Some(&cargo)).expect_err("bounded read");
    assert!(error.contains("manifest read budget"));
    let requested = layouts::rust_packages(&root, "demo@1.0.16", Some(&cargo)).expect("one pin");
    assert_eq!(requested.len(), 1);
    assert_eq!(requested[0].version.as_deref(), Some("1.0.16"));
}

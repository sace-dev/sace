#![allow(clippy::expect_used, reason = "integration test helper")]

use std::collections::BTreeSet;
use std::path::Path;

use sace_adapter_sfc::{BlockKind, SfcAdapter, scan_blocks};
use sace_engine::{CompatClass, LanguageAdapter};
use sace_model::{Contract, EdgeKind, Snapshot, SymbolVersion};

fn fixtures(dialect: &str, family: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../adapters/sfc/fixtures")
        .join(dialect)
        .join(family)
}

fn find_symbol<'a>(snapshot: &'a Snapshot, path: &str, name: &str) -> &'a SymbolVersion {
    let container = snapshot
        .containers
        .values()
        .find(|container| container.path_meta == path)
        .expect("fixture container");
    container
        .members
        .iter()
        .filter_map(|id| snapshot.symbols.get(id))
        .find(|symbol| symbol.display_name == name)
        .expect("fixture symbol")
}

#[test]
fn fixture_round_trips() {
    let adapter = SfcAdapter::new();
    for dialect in ["vue", "svelte", "astro"] {
        let root = fixtures(dialect, "valid");
        let root_string = root.to_str().expect("UTF-8 fixture path");
        let snapshot = adapter.import_repo(root_string).expect("native import");
        assert_eq!(snapshot.containers.len(), 2);
        for container in snapshot.containers.values() {
            assert_eq!(container.language, dialect);
            let original =
                std::fs::read_to_string(root.join(&container.path_meta)).expect("fixture text");
            let projected = adapter
                .project_container(&snapshot, &container.container_id)
                .expect("projection");
            assert_eq!(projected.files[&container.path_meta], original);
            let map = &projected.maps[&container.path_meta];
            let mut at = 0;
            for entry in map {
                assert_eq!(entry.start_byte, at);
                let member = &snapshot.symbols[entry.symbol_id.as_ref().expect("member id")];
                assert_eq!(&original[entry.start_byte..entry.end_byte], member.body);
                assert_eq!(
                    usize::try_from(entry.line_offset).expect("line offset"),
                    1 + original[..at].matches('\n').count()
                );
                at = entry.end_byte;
            }
            assert_eq!(at, original.len());
        }
        assert_eq!(
            adapter.import_repo(root_string).expect("stable re-import"),
            snapshot
        );
    }
}

#[test]
fn vue_declares_and_links_contracts() {
    let adapter = SfcAdapter::new();
    let root = fixtures("vue", "valid");
    let snapshot = adapter
        .import_repo(root.to_str().expect("fixture root"))
        .expect("import");
    let props_type = find_symbol(&snapshot, "Child.vue", "Props");
    let props = find_symbol(&snapshot, "Child.vue", "props");
    let template = find_symbol(&snapshot, "Parent.vue", "template");
    let total = find_symbol(&snapshot, "Parent.vue", "total");
    let on_select = find_symbol(&snapshot, "Parent.vue", "onSelect");
    assert!(props_type.contract.surface.contains("prop count: number"));
    assert!(props_type.contract.surface.contains("prop tone?:"));
    assert!(props.contract.surface.contains("prop-type Props"));
    assert!(
        props
            .refs
            .iter()
            .any(|edge| edge.to == props_type.symbol_id && edge.kind == EdgeKind::TypeRef)
    );
    assert!(
        template
            .refs
            .iter()
            .any(|edge| edge.to == props.symbol_id && edge.kind == EdgeKind::Instantiates)
    );
    assert!(
        template
            .refs
            .iter()
            .any(|edge| edge.to == props_type.symbol_id && edge.kind == EdgeKind::Instantiates)
    );
    assert!(template.refs.iter().any(|edge| edge.to == total.symbol_id));
    assert!(
        template
            .refs
            .iter()
            .any(|edge| edge.to == on_select.symbol_id)
    );
    assert!(
        adapter
            .impacted(&snapshot, &props_type.symbol_id)
            .contains(&template.symbol_id)
    );

    let mut edited = snapshot.clone();
    for symbol in edited.symbols.values_mut() {
        if symbol.container_id == template.container_id {
            if symbol.kind == "import" {
                symbol.body = symbol.body.replace("import Child ", "import ChildCard ");
            } else if symbol.kind == "vue_template" {
                symbol.body = symbol
                    .body
                    .replace("<Child", "<child-card")
                    .replace("</Child>", "</child-card>");
            }
        }
    }
    let parent_template = &edited.symbols[&template.symbol_id];
    let (edges, _) = adapter
        .analyze_symbol(&edited, parent_template)
        .expect("reanalyze kebab-case component tag");
    assert!(
        edges
            .iter()
            .any(|edge| edge.to == props_type.symbol_id && edge.kind == EdgeKind::Instantiates)
    );
}

#[test]
fn svelte_and_astro_link_component_props() {
    let adapter = SfcAdapter::new();
    for dialect in ["svelte", "astro"] {
        let root = fixtures(dialect, "valid");
        let snapshot = adapter
            .import_repo(root.to_str().expect("fixture root"))
            .expect("import");
        let child = format!("Child.{dialect}");
        let parent = format!("Parent.{dialect}");
        let props = find_symbol(&snapshot, &child, "Props");
        let template = find_symbol(&snapshot, &parent, "template");
        let total = find_symbol(&snapshot, &parent, "total");
        assert!(props.contract.surface.contains("prop count: number"));
        assert!(
            template
                .refs
                .iter()
                .any(|edge| edge.to == props.symbol_id && edge.kind == EdgeKind::Instantiates)
        );
        assert!(template.refs.iter().any(|edge| edge.to == total.symbol_id));
        assert!(
            adapter
                .impacted(&snapshot, &props.symbol_id)
                .contains(&template.symbol_id)
        );
    }
}

#[test]
fn single_declaration_edits_preserve_the_other_bytes() {
    let adapter = SfcAdapter::new();
    let root = fixtures("vue", "valid");
    let root_string = root.to_str().expect("fixture root");
    let mut snapshot = adapter.import_repo(root_string).expect("import");
    let original = std::fs::read_to_string(root.join("Child.vue")).expect("fixture");
    let function = find_symbol(&snapshot, "Child.vue", "nextCount").clone();
    let mut changed = function.clone();
    changed.body = changed.body.replace("count + 1", "count + 2");
    snapshot
        .symbols
        .insert(changed.symbol_id.clone(), changed.clone());
    let (_, contract) = adapter
        .analyze_symbol(&snapshot, &changed)
        .expect("reanalyze typed declaration");
    assert_eq!(
        adapter.classify_compat(&function.contract, &contract),
        CompatClass::Identical
    );
    let projected = adapter
        .project_container(&snapshot, &changed.container_id)
        .expect("edited projection");
    assert_eq!(
        projected.files["Child.vue"],
        original.replace("count + 1", "count + 2")
    );
}

#[test]
fn incremental_import_resolves_context() {
    let adapter = SfcAdapter::new();
    let root = fixtures("vue", "valid");
    let root = root.to_str().expect("fixture root");
    let context = adapter
        .import_files(root, &["Child.vue".into()])
        .expect("import dependency");
    let target = find_symbol(&context, "Child.vue", "Props")
        .symbol_id
        .clone();
    let mut partial = adapter
        .import_files(root, &["Parent.vue".into()])
        .expect("import parent");
    adapter
        .link_partial_import(&context, &mut partial)
        .expect("relink");
    let template = find_symbol(&partial, "Parent.vue", "template");
    assert!(
        template
            .refs
            .iter()
            .any(|edge| edge.to == target && edge.kind == EdgeKind::Instantiates)
    );
}

#[test]
fn rename_uses_ast_and_sfc_boundaries() {
    let adapter = SfcAdapter::new();
    let ast = "const café = 1; const shown = { café }; function local(café: number) { return café } // café";
    let (changed, count) = adapter
        .rename_symbol_body("vue", ast, "café", "naïve", true)
        .expect("rename");
    assert_eq!(count, 2);
    assert_eq!(
        changed,
        "const naïve = 1; const shown = { café: naïve }; function local(café: number) { return café } // café"
    );
    let source = r#"<template><Child :title="count" :count>{{ count }} count</Child></template><style scoped>.count { color: v-bind(count) }</style>"#;
    let (changed, count) = adapter
        .rename_symbol_body("vue", source, "count", "total", false)
        .expect("template rename");
    assert_eq!(count, 4);
    assert_eq!(
        changed,
        r#"<template><Child :title="total" :count="total">{{ total }} count</Child></template><style scoped>.count { color: v-bind(total) }</style>"#
    );
    for dialect in ["svelte", "astro"] {
        let source = "<Child {label} label={label}>{label}</Child>";
        let (changed, count) = adapter
            .rename_symbol_body(dialect, source, "label", "title", false)
            .expect("markup rename");
        assert_eq!(count, 3);
        assert_eq!(
            changed,
            "<Child label={title} label={title}>{title}</Child>"
        );
    }
    assert!(
        adapter
            .rename_symbol_body("vue", ast, "café", "1bad", true)
            .is_err()
    );
}

#[test]
fn block_scan_handles_crlf_unicode_and_hostile_input() {
    let source = "\u{feff}---\r\nconst label = 'é 🚜';\r\n---\r\n<p>{label}</p>\r\n";
    let blocks = scan_blocks("Example.astro", source).expect("scan");
    let mut offset = 0;
    for block in &blocks {
        assert_eq!(block.range.start, offset);
        assert!(source.is_char_boundary(block.content.start));
        assert!(source.is_char_boundary(block.content.end));
        offset = block.range.end;
    }
    assert_eq!(offset, source.len());
    let frontmatter = blocks
        .iter()
        .find(|block| block.kind == BlockKind::Frontmatter)
        .expect("frontmatter");
    assert_eq!(
        &source[frontmatter.content.clone()],
        "const label = 'é 🚜';\r\n"
    );
    assert_eq!(frontmatter.lines, 1..=3);
    for (path, source) in [
        ("crash.vue", "<template /><template/>"),
        ("crash.vue", "<script setup>let x = 'é'"),
        ("crash.svelte", "{#each items as item}<p>{item}</p>"),
        ("crash.svelte", "{#if active}{/each}"),
        ("crash.astro", "---\r\nconst x = 1\r\n"),
        ("crash.astro", "<style>.a { color: red; }"),
        ("crash.astro", "<p>{ {}"),
    ] {
        assert!(scan_blocks(path, source).is_err(), "{path}: {source}");
    }
}

#[test]
fn malformed_fixtures_keep_their_bytes() {
    let adapter = SfcAdapter::new();
    for dialect in ["vue", "svelte", "astro"] {
        let root = fixtures(dialect, "malformed");
        let snapshot = adapter
            .import_repo(root.to_str().expect("fixture path"))
            .expect("import malformed");
        assert!(!snapshot.containers.is_empty());
        for container in snapshot.containers.values() {
            let original =
                std::fs::read_to_string(root.join(&container.path_meta)).expect("fixture text");
            let projected = adapter
                .project_container(&snapshot, &container.container_id)
                .expect("projection");
            assert_eq!(projected.files[&container.path_meta], original);
            assert_eq!(
                find_symbol(&snapshot, &container.path_meta, "malformed").body,
                original
            );
        }
    }
}

#[test]
fn contracts_compare_canonical_hashes() {
    let adapter = SfcAdapter::new();
    let old = Contract::new("vue", "prop count: number");
    let same = Contract::new("vue", "prop count: number");
    let changed = Contract::new("vue", "prop count: string");
    assert_eq!(adapter.classify_compat(&old, &same), CompatClass::Identical);
    assert_eq!(
        adapter.classify_compat(&old, &changed),
        CompatClass::Breaking
    );
    assert_eq!(
        adapter.impacted(&Snapshot::default(), &"absent".to_owned()),
        BTreeSet::new()
    );
}

#[test]
fn svelte_snippets_have_independent_editable_ranges() {
    let adapter = SfcAdapter::new();
    let root = fixtures("svelte", "valid");
    let snapshot = adapter
        .import_repo(root.to_str().expect("fixture path"))
        .expect("import snippets");
    let badge = find_symbol(&snapshot, "Child.svelte", "badge");
    assert_eq!(badge.kind, "snippet");
    assert!(badge.body.starts_with("{#snippet badge("));
    assert!(badge.body.ends_with("{/snippet}"));
    assert!(
        badge
            .contract
            .surface
            .contains("snippet badge(text: string)")
    );
    let id = &badge.symbol_id;
    assert!(snapshot.live_symbols().any(|(_, symbol)| {
        symbol.kind == "markup" && symbol.refs.iter().any(|edge| &edge.to == id)
    }));
}

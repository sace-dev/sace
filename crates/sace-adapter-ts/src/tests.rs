use crate::project::{build_file, source_type};
use crate::{LANGUAGE, TsAdapter};
use sace_engine::LanguageAdapter;
use sace_model::{Snapshot, SymbolVersion};
use std::collections::BTreeMap;

fn imported(path: &str, text: &str) -> (Snapshot, String) {
    let (container, symbols) = build_file(path, text, source_type(path).expect("source type"));
    let id = container.container_id.clone();
    let snapshot = Snapshot::from_maps(
        symbols
            .into_iter()
            .map(|symbol| (symbol.symbol_id.clone(), symbol))
            .collect(),
        BTreeMap::from([(id.clone(), container)]),
    );
    (snapshot, id)
}

fn symbol<'a>(snapshot: &'a Snapshot, name: &str) -> &'a SymbolVersion {
    snapshot
        .symbols
        .values()
        .find(|symbol| symbol.display_name == name)
        .expect(name)
}

fn projection(snapshot: &Snapshot, id: &String, path: &str) -> String {
    TsAdapter::default()
        .project_container(snapshot, id)
        .expect("projected container")
        .files
        .remove(path)
        .expect("projected file")
}

#[test]
fn projects_every_supported_extension_without_normalizing_bytes() {
    let cases = [
        (
            "a.js",
            "#!/usr/bin/env node\r\n'use strict';\r\n// café\r\nexport const a = 1",
        ),
        (
            "a.jsx",
            "export const Box = () => <div title=\"é\">🙂</div>",
        ),
        ("a.mjs", "export default function () {}"),
        ("a.cjs", "\"use strict\"; module.exports = { answer: 42 };"),
        (
            "a.ts",
            "\u{feff}// leading\r\nexport const a: number = 1;\r\nimport type { T } from './x';",
        ),
        (
            "a.tsx",
            "import React from 'react';\nexport const Box = () => <p>🙂</p>\n",
        ),
        (
            "a.mts",
            "type Id = number;\nexport const a: Id = 1; // after",
        ),
        (
            "a.cts",
            "import fs = require('node:fs');\nexport const a = fs;",
        ),
        (
            "a.d.ts",
            "declare namespace API { type Id = string }\r\nexport declare function get(id: API.Id): string;\r\n",
        ),
        ("empty.ts", ""),
        ("comments.ts", "// just a comment"),
    ];
    for (path, text) in cases {
        let (snapshot, id) = imported(path, text);
        assert_eq!(projection(&snapshot, &id, path), text, "{path}");
    }
}

#[test]
fn extracts_namespace_contracts_decorators_methods_and_jsdoc() {
    let text = concat!(
        "/** Represents an ID. */\n",
        "export interface Id { key: number }\n",
        "export const Id: number = 1;\n",
        "export type Result<T> = T | undefined;\n",
        "export enum Mode { Fast, Safe }\n",
        "namespace Internal { export const value = 3; }\n",
        "/** Public class. */\n",
        "@sealed\nexport class Client {\n",
        "  /** Read the current value. */\n",
        "  @measure\n  read(input: Id): number { return input.key; }\n",
        "  private reset() {}\n",
        "}\n",
    );
    let (snapshot, id) = imported("a.ts", text);
    assert_eq!(projection(&snapshot, &id, "a.ts"), text);
    let ids = snapshot
        .symbols
        .values()
        .filter(|symbol| symbol.display_name == "Id")
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), 2);
    assert!(
        ids.iter()
            .any(|symbol| symbol.kind == "interface" && symbol.doc == "Represents an ID.")
    );
    assert!(
        ids.iter()
            .any(|symbol| symbol.contract.surface == "const Id: number")
    );
    assert_eq!(
        symbol(&snapshot, "Result").contract.surface,
        "type Result<T> = T | undefined"
    );
    assert_eq!(symbol(&snapshot, "Mode").namespace, "both");
    assert_eq!(symbol(&snapshot, "Internal").kind, "namespace");
    let class = symbol(&snapshot, "Client");
    assert_eq!(class.doc, "Public class.");
    assert!(class.body.contains("@sealed"));
    let method = symbol(&snapshot, "Client.read");
    assert_eq!(method.parent_id.as_ref(), Some(&class.symbol_id));
    assert_eq!(method.doc, "Read the current value.");
    assert!(method.body.contains("@measure"));
    assert_eq!(
        method.contract.surface,
        "method read: (input: Id) => number"
    );
    assert_eq!(symbol(&snapshot, "Client.reset").visibility, "private");
}

#[test]
fn projects_edits_additions_tombstones_and_consecutive_byte_ranges() {
    let text = "import 'setup';\r\nclass Box {\r\n  first(): string { return 'é'; }\r\n  second() {}\r\n}\r\nexport const after = 3;";
    let (mut snapshot, id) = imported("edit.ts", text);
    let first = symbol(&snapshot, "Box.first").symbol_id.clone();
    let second = symbol(&snapshot, "Box.second").symbol_id.clone();
    let after = symbol(&snapshot, "after").clone();
    let method = snapshot.symbols.get_mut(&first).expect("first");
    method.body = "first(): string { return '👋'; }".into();
    method.rehash();
    let removed = snapshot.symbols.get_mut(&second).expect("second");
    *removed = removed.deleted();
    let mut addition = after.clone();
    addition.symbol_id = "fresh".into();
    addition.display_name = "fresh".into();
    addition.source_line = None;
    addition.order_rank = addition.order_rank.saturating_add(1024);
    addition.body = "export const fresh = 4;".into();
    addition.rehash();
    snapshot
        .symbols
        .insert(addition.symbol_id.clone(), addition);
    snapshot
        .containers
        .get_mut(&id)
        .expect("module")
        .members
        .push("fresh".into());

    let projected = TsAdapter::default()
        .project_container(&snapshot, &id)
        .expect("projection");
    let content = &projected.files["edit.ts"];
    assert_eq!(
        content,
        "import 'setup';\r\nclass Box {\r\n  first(): string { return '👋'; }\r\n}\r\nexport const after = 3;\nexport const fresh = 4;"
    );
    let mut cursor = 0;
    let mut method_range = None;
    for range in &projected.maps["edit.ts"] {
        assert_eq!(range.start_byte, cursor);
        assert!(content.is_char_boundary(range.start_byte));
        assert!(content.is_char_boundary(range.end_byte));
        if range.symbol_id.as_ref() == Some(&first) {
            method_range = content.get(range.start_byte..range.end_byte);
            assert_eq!(range.line_offset, 1);
        }
        cursor = range.end_byte;
    }
    assert_eq!(cursor, content.len());
    assert_eq!(method_range, Some("first(): string { return '👋'; }"));
}

#[test]
fn malformed_sources_preserve_bytes_and_report_parse_errors() {
    for text in [
        "export const good = 1;\r\nfunction {",
        "const broken = '\u{2028}unterminated;",
        "export const bad = <div>",
        "export const x = \0;",
        "class Foo { #x: number; f( {",
    ] {
        let (snapshot, id) = imported("bad.tsx", text);
        assert_eq!(projection(&snapshot, &id, "bad.tsx"), text);
        let parsed = TsAdapter::default()
            .parse_symbol(text)
            .expect("parse result");
        assert!(!parsed.ok, "{text:?}");
        assert!(parsed.syntax_error.is_some(), "{text:?}");
    }
}

#[test]
fn reanalyzes_public_signatures_after_edits() {
    let adapter = TsAdapter::default();
    assert_eq!(adapter.language(), LANGUAGE);
    let text = "/** Original. */\nexport function read(id: string): number { return id.length; }";
    let (snapshot, _) = imported("a.ts", text);
    let mut read = symbol(&snapshot, "read").clone();
    let original = read.contract.clone();
    read.body = "/** Revised. */\nexport function read(id: string): number { return 0; }".into();
    let analysis = adapter
        .analyze_symbol_with_doc(&snapshot, &read)
        .expect("analysis");
    assert_eq!(analysis.contract, original);
    assert_eq!(analysis.doc.as_deref(), Some("Revised."));
    read.body = "export function read(id: number): string { return String(id); }".into();
    let analysis = adapter
        .analyze_symbol_with_doc(&snapshot, &read)
        .expect("analysis");
    assert_ne!(analysis.contract, original);
    assert_eq!(
        analysis.contract.surface,
        "function read: (id: number) => string"
    );

    let jsx = adapter
        .parse_symbol("export const Box = () => <div />")
        .expect("TSX snippet");
    assert!(jsx.ok, "{jsx:?}");
    assert_eq!(jsx.display_name.as_deref(), Some("Box"));
}

#[test]
fn preserves_overloads_as_one_symbol_and_reads_jsdoc_types() {
    let text = concat!(
        "export function key(value: string): string;\n",
        "export function key(value: number): number;\n",
        "export function key(value: string | number) { return value; }\n",
    );
    let (snapshot, id) = imported("overloads.ts", text);
    assert_eq!(projection(&snapshot, &id, "overloads.ts"), text);
    assert_eq!(
        snapshot
            .symbols
            .values()
            .filter(|s| s.kind == "function")
            .count(),
        1
    );
    assert!(
        symbol(&snapshot, "key")
            .contract
            .surface
            .contains("(value: number) => number")
    );

    let js = "/**\n * Read a key.\n * @param {{key: string}} input\n * @returns {string}\n */\nexport function read(input) { return input.key; }";
    let (snapshot, id) = imported("read.js", js);
    assert_eq!(projection(&snapshot, &id, "read.js"), js);
    assert_eq!(
        symbol(&snapshot, "read").contract.surface,
        "export function read: (input: {key: string}) => string"
    );
}

#[test]
fn edits_and_deletes_bindings_without_rewriting_the_statement() {
    let text =
        "export const first = side(),\r\n  second: number = 2, /* keep, note */ third = 3;\r\n";
    let (mut snapshot, id) = imported("bindings.ts", text);
    assert_eq!(projection(&snapshot, &id, "bindings.ts"), text);
    let first = symbol(&snapshot, "first").symbol_id.clone();
    let second = symbol(&snapshot, "second").symbol_id.clone();
    let third = symbol(&snapshot, "third").symbol_id.clone();
    let child = snapshot.symbols.get_mut(&second).expect("second");
    child.body = "second: string = 'two'".into();
    child.rehash();
    let analysis = TsAdapter::default()
        .analyze_symbol_with_doc(&snapshot, &snapshot.symbols[&second])
        .expect("binding analysis");
    assert_eq!(analysis.contract.surface, "const second: string");
    assert_eq!(
        projection(&snapshot, &id, "bindings.ts"),
        "export const first = side(),\r\n  second: string = 'two', /* keep, note */ third = 3;\r\n"
    );
    let removed = snapshot.symbols.get_mut(&first).expect("first");
    *removed = removed.deleted();
    let projected = projection(&snapshot, &id, "bindings.ts");
    assert!(projected.contains("export const \r\n  second: string = 'two',"));
    let removed = snapshot.symbols.get_mut(&third).expect("third");
    *removed = removed.deleted();
    let projected = projection(&snapshot, &id, "bindings.ts");
    assert!(!projected.contains("third"));
    assert!(!projected.contains("side()"));
    assert!(projected.ends_with(";\r\n"));
}

#[test]
fn class_members_do_not_consume_slot_like_user_text() {
    // Source text that looks like the retired per-method marker comment is plain text: it
    // stays literally in the class's own body and round-trips byte-for-byte.
    let tag = ["", "", "sace", "ts", "method"].join("_");
    let marker = format!("/*{tag}:sym_0123456789ab__*/");
    let text = format!("class Box {{ label = '{marker}'; method() {{}} {marker} }}");
    let (snapshot, id) = imported("box.ts", &text);
    assert_eq!(projection(&snapshot, &id, "box.ts"), text);
    let method = symbol(&snapshot, "Box.method");
    assert_eq!(method.kind, "method");
    assert_eq!(method.body, "method() {}");
    let class = symbol(&snapshot, "Box");
    assert_eq!(
        class.body,
        format!("class Box {{ label = '{marker}';  {marker} }}")
    );
}

#[test]
fn class_parent_holds_only_its_own_text_and_round_trips() {
    let text = concat!(
        "/** A box. */\n",
        "export class Box<T> extends Base {\n",
        "  static count = 0;\n",
        "\n",
        "  /** Make one. */\n",
        "  constructor(private value: T) { super(); }\n",
        "\n",
        "  // between\n",
        "  label = 'x';\n",
        "  get size(): number { return 1; }\n",
        "  read(): T;\n",
        "  read(): T { return this.value; }\n",
        "  @log run() {}\n",
        "}\n",
    );
    let (snapshot, id) = imported("box.ts", text);
    assert_eq!(projection(&snapshot, &id, "box.ts"), text);
    let class = symbol(&snapshot, "Box");
    assert_eq!(
        class.body,
        concat!(
            "/** A box. */\n",
            "export class Box<T> extends Base {\n",
            "  static count = 0;\n",
            "\n",
            "  \n",
            "\n",
            "  // between\n",
            "  label = 'x';\n",
            "  \n",
            "}",
        )
    );
    let methods: Vec<&SymbolVersion> = snapshot
        .symbols
        .values()
        .filter(|symbol| symbol.parent_id.as_ref() == Some(&class.symbol_id))
        .collect();
    assert_eq!(methods.len(), 4);
    assert!(
        methods
            .iter()
            .all(|method| sace_host::is_slot_rank(method.order_rank))
    );
    assert_eq!(
        symbol(&snapshot, "Box.read").body,
        "read(): T;\n  read(): T { return this.value; }"
    );
    // Fixed point: importing the projection gives the same symbols.
    let (again, _) = imported("box.ts", &projection(&snapshot, &id, "box.ts"));
    assert_eq!(again.symbols, snapshot.symbols);
}

#[test]
fn editing_the_class_header_or_adding_a_property_keeps_methods_in_place() {
    let text = "export class Box {\n  label = 'x';\n\n  read() { return 1; }\n\n  write() {}\n}\n";
    let (mut snapshot, id) = imported("box.ts", text);
    let class_id = symbol(&snapshot, "Box").symbol_id.clone();
    let class = snapshot.symbols.get_mut(&class_id).expect("class");
    class.body = class.body.replace(
        "export class Box {\n  label = 'x';\n",
        "export class Crate<T> implements Sized {\n  label = 'x';\n  size: number = 2;\n",
    );
    class.rehash();
    assert_eq!(
        projection(&snapshot, &id, "box.ts"),
        "export class Crate<T> implements Sized {\n  label = 'x';\n  size: number = 2;\n\n  read() { return 1; }\n\n  write() {}\n}\n"
    );
}

#[test]
fn created_methods_land_before_the_closing_brace_and_deletes_stay_valid() {
    let text = "class Box {\n  label = 'x';\n  read() { return 1; }\n}\nexport const after = 1;\n";
    let (mut snapshot, id) = imported("box.ts", text);
    let read = symbol(&snapshot, "Box.read").clone();
    let mut created = read.clone();
    created.symbol_id = "sym_created".into();
    created.display_name = "Box.write".into();
    created.body = "write() {}".into();
    created.source_line = None;
    // A rank from `next_order_rank` (max + 1) or an older adapter: not a slot rank.
    created.order_rank = 7 * 1024;
    created.rehash();
    snapshot.symbols.insert(created.symbol_id.clone(), created);
    snapshot
        .containers
        .get_mut(&id)
        .expect("module")
        .members
        .push("sym_created".into());
    let projected = projection(&snapshot, &id, "box.ts");
    assert_eq!(
        projected,
        "class Box {\n  label = 'x';\n  read() { return 1; }\nwrite() {}\n}\nexport const after = 1;\n"
    );
    let checked = crate::extract::inspect(&projected, oxc_span::SourceType::ts(), true);
    assert!(checked.error.is_none(), "{projected}");
    let removed = snapshot.symbols.get_mut(&read.symbol_id).expect("read");
    *removed = removed.deleted();
    let projected = projection(&snapshot, &id, "box.ts");
    assert_eq!(
        projected,
        "class Box {\n  label = 'x';\n  \nwrite() {}\n}\nexport const after = 1;\n"
    );
}

#[test]
fn binding_groups_add_and_remove_bindings_structurally() {
    let text = "export const a = 1, /* x, y */ b = 2, c = 3;\n";
    let (mut snapshot, id) = imported("bindings.ts", text);
    assert_eq!(projection(&snapshot, &id, "bindings.ts"), text);
    let group = snapshot
        .symbols
        .values()
        .find(|symbol| symbol.kind == "binding_group")
        .expect("group")
        .clone();
    // A binding's leading comment travels with it.
    assert_eq!(group.body, "export const , , ;");
    assert_eq!(symbol(&snapshot, "b").body, "/* x, y */ b = 2");
    let b = symbol(&snapshot, "b").clone();
    let mut d = b.clone();
    d.symbol_id = "sym_d".into();
    d.display_name = "d".into();
    d.body = "d = 4".into();
    d.order_rank = 1;
    d.rehash();
    snapshot.symbols.insert(d.symbol_id.clone(), d);
    snapshot
        .containers
        .get_mut(&id)
        .expect("module")
        .members
        .push("sym_d".into());
    assert_eq!(
        projection(&snapshot, &id, "bindings.ts"),
        "export const a = 1, /* x, y */ b = 2, c = 3, d = 4;\n"
    );
    let removed = snapshot.symbols.get_mut(&b.symbol_id).expect("b");
    *removed = removed.deleted();
    assert_eq!(
        projection(&snapshot, &id, "bindings.ts"),
        "export const a = 1,  c = 3, d = 4;\n"
    );
    for name in ["a", "c"] {
        let sid = symbol(&snapshot, name).symbol_id.clone();
        let removed = snapshot.symbols.get_mut(&sid).expect("binding");
        *removed = removed.deleted();
    }
    let projected = projection(&snapshot, &id, "bindings.ts");
    assert_eq!(projected, "export const   d = 4;\n");
}

use super::splice::{identifier_rename, merge_lines, unique_find};
use super::{
    GENERATED_BANNER_MARKER, ProjectedSegment, build_mixed_snapshot, edit_graph, is_banner_line,
    parse_name_status_z, plan_slices, projected_segments, splice_projection, strip_banner,
};
use sace_model::{Container, ProjectedContainer, Snapshot, SymbolMapEntry};
use std::collections::{BTreeMap, BTreeSet};

#[test]
fn incremental_slices_match_mixed_snapshots_including_partial_containers() {
    use crate::adapter::test_support::{VocabAdapter, symbol};

    let mut container = Container::new("c", "toy", "file", "c.toy", false);
    let mut symbols = BTreeMap::new();
    for id in ["a", "b", "c"] {
        let mut record = symbol("visible", id);
        record.symbol_id = id.into();
        record.display_name = id.into();
        record.rehash();
        symbols.insert(id.into(), record);
        container.members.push(id.into());
    }
    container.rehash();
    let base = Snapshot::from_maps(symbols, BTreeMap::from([("c".into(), container)]));
    let mut target = base.clone();
    for record in target.symbols.values_mut() {
        record.body.push_str(" edited");
        record.rehash();
    }
    target.compute_id();

    let groups = [vec!["a".into()], vec!["b".into()], vec!["c".into()]];
    let graph = edit_graph(&base, &target);
    let plan = plan_slices(&VocabAdapter::default(), &base, &target, Some(&groups)).unwrap();
    assert_eq!(plan.slices.len(), 3);
    let mut applied = BTreeSet::new();
    for slice in plan.slices {
        applied.extend(slice.symbols);
        assert_eq!(
            slice.snapshot,
            build_mixed_snapshot(&base, &target, &graph, &applied)
        );
    }
}

/// A projection shaped like the Rust / TS / Python adapters' output: each header statement
/// one container-owned (`None`) map entry joined by `\n`, then every member as one symbol
/// entry after a blank line, then a final newline (the separators are unmapped bytes).
fn proj(header: &[&str], members: &[(&str, &str)]) -> Vec<ProjectedSegment> {
    let mut text = String::new();
    let mut map = Vec::new();
    for (i, statement) in header.iter().enumerate() {
        if i > 0 {
            text.push('\n');
        }
        let start = text.len();
        text.push_str(statement);
        map.push(SymbolMapEntry {
            start_byte: start,
            end_byte: text.len(),
            symbol_id: None,
            line_offset: 0,
        });
    }
    for (id, body) in members {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        let start = text.len();
        text.push_str(body);
        map.push(SymbolMapEntry {
            start_byte: start,
            end_byte: text.len(),
            symbol_id: Some((*id).to_string()),
            line_offset: 1,
        });
    }
    text.push('\n');
    let projected = ProjectedContainer {
        files: BTreeMap::from([("f".to_string(), text)]),
        maps: BTreeMap::from([("f".to_string(), map)]),
    };
    projected_segments(&projected, "f").unwrap_or_default()
}

fn joined(segments: &[ProjectedSegment]) -> String {
    segments
        .iter()
        .map(|segment| segment.text.as_str())
        .collect()
}

const BASE: &str = "import { a } from \"./a.js\";\n\n// keep me: header comment\nexport function f() {\n  return 1;\n}\n\n/** doc for g */\nexport function g() {\n  return   2; // odd spacing kept\n}\n";
const F: &str = "export function f() {\n  return 1;\n}";
const G: &str = "export function g() {\n  return   2; // odd spacing kept\n}";
const IMPORT_A: &str = "import { a } from \"./a.js\";";

#[test]
fn splice_replaces_only_modified_symbol() {
    let base = proj(&[IMPORT_A], &[("f", F), ("g", G)]);
    let target = proj(
        &[IMPORT_A],
        &[("f", "export function f() {\n  return 42;\n}"), ("g", G)],
    );
    // Human-only comments between the projected segments are kept byte for byte.
    let out = splice_projection(BASE, &base, &target).unwrap();
    assert_eq!(out, BASE.replace("return 1;", "return 42;"));
    assert!(!out.contains(GENERATED_BANNER_MARKER));
}

#[test]
fn strip_banner_keeps_code_that_mentions_the_marker() {
    let m = GENERATED_BANNER_MARKER;
    for banner in [
        format!("// {m} — snapshot abc — do not edit\n"),
        format!("# {m} — snapshot abc — do not edit"),
        format!("  /* {m} */"),
    ] {
        assert!(is_banner_line(&banner), "{banner}");
    }
    for code in [
        format!("pub const MARKER: &str = \"{m}\";"),
        format!("    !text.contains(\"{m}\"),"),
        format!("//! with no `{m}` banner"),
    ] {
        assert!(!is_banner_line(&code), "{code}");
    }
    let text = format!("// {m} — do not edit\n\nconst M: &str = \"{m}\";\nfn f() {{}}\n");
    assert_eq!(
        strip_banner(&text),
        format!("const M: &str = \"{m}\";\nfn f() {{}}\n")
    );
}

#[test]
fn projected_segments_tile_the_file_and_drop_banners() {
    let m = GENERATED_BANNER_MARKER;
    let text = format!("// {m} — do not edit\n\nuse a;\n\nfn f() {{}}\n");
    let start = text.find("fn f").unwrap();
    let projected = ProjectedContainer {
        files: BTreeMap::from([("f.rs".to_string(), text.clone())]),
        maps: BTreeMap::from([(
            "f.rs".to_string(),
            vec![SymbolMapEntry {
                start_byte: start,
                end_byte: start + "fn f() {}".len(),
                symbol_id: Some("f".into()),
                line_offset: 1,
            }],
        )]),
    };
    let segments = projected_segments(&projected, "f.rs").unwrap();
    assert_eq!(joined(&segments), "use a;\n\nfn f() {}\n");
    assert_eq!(
        segments
            .iter()
            .map(|s| s.symbol_id.as_deref())
            .collect::<Vec<_>>(),
        [None, Some("f"), None]
    );
    // Overlapping or out-of-range maps are rejected (full-projection fallback).
    let mut bad = projected.clone();
    if let Some(map) = bad.maps.get_mut("f.rs") {
        map.push(SymbolMapEntry {
            start_byte: start + 2,
            end_byte: text.len() + 9,
            symbol_id: None,
            line_offset: 0,
        });
    }
    assert!(projected_segments(&bad, "f.rs").is_none());
    assert!(projected_segments(&projected, "missing.rs").is_none());
}

#[test]
fn splice_adds_deletes_and_updates_imports() {
    // `g`'s doc comment is part of its declaration (as every adapter maps it).
    let g = format!("/** doc for g */\n{G}");
    let base = proj(&[IMPORT_A], &[("f", F), ("g", &g)]);
    let target = proj(
        &["import { a, b } from \"./a.js\";"],
        &[("f", F), ("h", "export function h() {}")],
    );
    let out = splice_projection(BASE, &base, &target).unwrap();
    assert!(out.starts_with("import { a, b } from \"./a.js\";\n\n// keep me: header comment\n"));
    assert!(out.contains("export function f() {\n  return 1;\n}\n\nexport function h() {}"));
    assert!(!out.contains("function g"));
    assert!(!out.contains("doc for g"));
}

#[test]
fn splice_copies_unmatched_untouched_regions_and_falls_back_when_nothing_aligns() {
    // A base segment the human file does not hold verbatim is kept as the human wrote it
    // while untouched.
    let base = proj(
        &[IMPORT_A],
        &[("f", "export function f() { MISSING }"), ("g", G)],
    );
    assert_eq!(splice_projection(BASE, &base, &base).as_deref(), Some(BASE));
    // Nothing of the projection is in the file: no anchor to splice against.
    let base = proj(
        &["import { zzz } from \"./zzz.js\";"],
        &[("x", "const x = 1;")],
    );
    let target = proj(
        &["import { zzz } from \"./zzz.js\";"],
        &[("x", "const x = 2;")],
    );
    assert!(splice_projection("totally different\n", &base, &target).is_none());
}

/// A TSX importer of a renamed symbol. Its Git header formats the import the
/// projection derives (`import { formatDashboard, dashboardLoaderRows } from "./dashboardLoaderRows";`)
/// as a single-quoted multi-line list next to `import type` and directive lines.
const DASHBOARD_TSX: &str = "'use client';\n\nimport type { DashboardRow } from '@/types/dashboard';\nimport {\n  formatDashboard,\n  dashboardLoaderRows,\n} from './dashboardLoaderRows';\nimport { useState } from 'react';\n\nexport function DashboardPage() {\n  const [rows] = useState<DashboardRow[]>(dashboardLoaderRows());\n  return <ul>{rows.map((r) => <li key={r.id}>{formatDashboard(r)}</li>)}</ul>;\n}\n";

fn dashboard_headers(name: &str) -> Vec<String> {
    let mut names = [name, "formatDashboard"];
    names.sort_unstable();
    vec![
        "'use client';".to_string(),
        "import type { DashboardRow } from '@/types/dashboard';".to_string(),
        "import { useState } from 'react';".to_string(),
        format!(
            "import {{ {} }} from \"./dashboardLoaderRows\";",
            names.join(", ")
        ),
    ]
}

fn dashboard_page(name: &str) -> String {
    format!(
        "export function DashboardPage() {{\n  const [rows] = useState<DashboardRow[]>({name}());\n  return <ul>{{rows.map((r) => <li key={{r.id}}>{{formatDashboard(r)}}</li>)}}</ul>;\n}}"
    )
}

fn dashboard(name: &str, extra: &[&str]) -> Vec<ProjectedSegment> {
    let mut headers = dashboard_headers(name);
    headers.extend(extra.iter().map(ToString::to_string));
    let headers: Vec<&str> = headers.iter().map(String::as_str).collect();
    proj(&headers, &[("DashboardPage", &dashboard_page(name))])
}

#[test]
fn splice_renames_an_import_the_git_header_formats_differently() {
    let out = splice_projection(
        DASHBOARD_TSX,
        &dashboard("dashboardLoaderRows", &[]),
        &dashboard("renamedDashboardLoaderRows", &[]),
    )
    .expect("a one-identifier header rename must splice, not fall back");
    // Exactly the two renamed identifiers change; the quoted module path, the multi-line
    // list, `import type`, the directive and the JSX body are byte-identical.
    assert_eq!(
        out,
        DASHBOARD_TSX
            .replace("dashboardLoaderRows,", "renamedDashboardLoaderRows,")
            .replace(
                "useState<DashboardRow[]>(dashboardLoaderRows())",
                "useState<DashboardRow[]>(renamedDashboardLoaderRows())"
            )
    );
    assert!(out.contains("from './dashboardLoaderRows';"));
}

#[test]
fn splice_rewrites_a_verbatim_renamed_header_line_in_place() {
    let text = "import { a } from \"./a.js\";\nimport { rows } from \"./rows.js\";\nimport { z } from \"./z.js\";\n\nexport const f = () => rows();\n";
    let side = |name: &str, call: &str| {
        let import = format!("import {{ {name} }} from \"./rows.js\";");
        proj(
            &[
                "import { a } from \"./a.js\";",
                &import,
                "import { z } from \"./z.js\";",
            ],
            &[("f", &format!("export const f = () => {call}();"))],
        )
    };
    let out = splice_projection(
        text,
        &side("rows", "rows"),
        &side("dashboardRows", "dashboardRows"),
    )
    .unwrap();
    assert_eq!(
        out,
        text.replace("{ rows }", "{ dashboardRows }")
            .replace("rows()", "dashboardRows()")
    );
}

#[test]
fn splice_keeps_absent_synthesized_header_empty_on_pure_rename() {
    let mk = |sym: Option<&str>, text: &str| ProjectedSegment {
        symbol_id: sym.map(str::to_string),
        text: text.to_string(),
    };
    let base_text = "export { addTax } from \"./money.js\";\n";
    let base = vec![
        mk(None, "import { addTax } from \"./money.js\";\n\n"),
        mk(Some("s1"), "export { addTax } from \"./money.js\";\n"),
        mk(None, "\n"),
    ];
    let target = vec![
        mk(None, "import { applyTax } from \"./money.js\";\n\n"),
        mk(Some("s1"), "export { applyTax } from \"./money.js\";\n"),
        mk(None, "\n"),
    ];
    let out =
        splice_projection(base_text, &base, &target).expect("absent synthesized header rename");
    assert_eq!(out, "export { applyTax } from \"./money.js\";\n");
}

#[test]
fn splice_header_rename_fails_closed_when_ambiguous() {
    // #307: When a drifted header cannot be renamed in place or line-merged cleanly, surgical
    // splice fails closed (`None`) instead of overwriting human header bytes with `after`.
    let kept = "import { dashboardLoaderRows as legacyRows } from '@/legacy';";
    let text = DASHBOARD_TSX.replace(
        "import { useState }",
        &format!("{kept}\nimport {{ useState }}"),
    );
    let base = dashboard("dashboardLoaderRows", &[kept]);
    let target = dashboard("renamedDashboardLoaderRows", &[kept]);
    assert!(
        splice_projection(&text, &base, &target).is_none(),
        "ambiguous drifted header rename must fail closed"
    );
    // The new name is already bound by an uncommitted human import on disk: must fail closed
    // instead of clobbering the human import (`@/other`).
    let text = DASHBOARD_TSX.replace(
        "import { useState }",
        "import { renamedDashboardLoaderRows as f } from '@/other';\nimport { useState }",
    );
    assert!(
        splice_projection(
            &text,
            &dashboard("dashboardLoaderRows", &[]),
            &dashboard("renamedDashboardLoaderRows", &[]),
        )
        .is_none(),
        "drifted header with extra human import must fail closed instead of dropping it"
    );
    // Two renamed identifiers are not a single rename; a changed module path is no rename.
    assert_eq!(
        identifier_rename("import { a, b } from 'x';", "import { c, d } from 'x';"),
        None
    );
    assert_eq!(
        identifier_rename("import { a } from 'x';", "import { a } from 'y';"),
        None
    );
    assert_eq!(
        identifier_rename("use a::{b, c};", "use a::{c, d};"),
        Some(("b".into(), "d".into()))
    );
}

#[test]
fn splice_fails_closed_on_insertion_inside_drifted_symbols_and_conflicting_header_drift() {
    // #307 (2a): `base` has 3 functions (a, b, c). Human edits `a` and `b` on disk while
    // leaving `c` verbatim; SACE inserts `a2` between `a` and `b` (keeping a, b, c unchanged).
    // `align_segments` groups a..b into one `Region::Drift` whose `plan.kept` is all true
    // while `plan.inserts` inserts `a2` inside it: must fail closed (`None`) instead of
    // clobbering both human edits!
    let a = "def a():\n    return 1";
    let b = "def b():\n    return 2";
    let c = "def c():\n    return 3";
    let a2 = "def a2():\n    return 15";
    let b2 = "def b2():\n    return 25";
    let base = proj(&[], &[("a", a), ("b", b), ("c", c)]);
    let target_between_ab = proj(&[], &[("a", a), ("a2", a2), ("b", b), ("c", c)]);
    let human = "def a():\n    return 100\n\ndef b():\n    return 200\n\ndef c():\n    return 3\n";
    assert!(
        splice_projection(human, &base, &target_between_ab).is_none(),
        "inserting a symbol inside a drifted human-edited symbol region must fail closed"
    );

    // Inserting AFTER the drifted region (between `b` and verbatim `c`) does not touch the
    // drifted span and preserves both human edits cleanly.
    let target_between_bc = proj(&[], &[("a", a), ("b", b), ("b2", b2), ("c", c)]);
    let spliced = splice_projection(human, &base, &target_between_bc)
        .expect("insert after drifted region should preserve human edits");
    assert!(spliced.contains("return 100"), "{spliced}");
    assert!(spliced.contains("return 200"), "{spliced}");
    assert!(spliced.contains("def b2():\n    return 25"), "{spliced}");
    assert!(spliced.contains("return 3"), "{spliced}");

    // Conflicting edit to a container-owned import/header segment where `merge_lines` returns
    // `None`: must fail closed instead of clobbering the human header edit.
    let hdr_base = proj(&[IMPORT_A], &[("f", F)]);
    let hdr_target = proj(&["import { a, b } from \"./a.js\";"], &[("f", F)]);
    let hdr_human = format!("import {{ a_human }} from \"./a.js\";\n\n{F}\n");
    assert!(
        splice_projection(&hdr_human, &hdr_base, &hdr_target).is_none(),
        "conflicting edit to drifted container-owned header must fail closed"
    );
}

#[test]
fn splice_noop_is_identity() {
    let base = proj(&[IMPORT_A], &[("f", F), ("g", G)]);
    assert_eq!(splice_projection(BASE, &base, &base).unwrap(), BASE);
}

#[test]
fn splice_rewrites_a_multiline_rust_use_in_place() {
    // #262: `crates/sace-host/src/lib.rs` on PR #258. A line-level delta cut the two
    // changed item lines and re-inserted them AFTER the block's `};`.
    let use_spawn = |items: &str| format!("pub use spawn::{{\n{items}}};");
    let before = "    BoundedExit, kill_group_args, kill_tree, spawn_bounded, spawn_in_group, timeout_from_env,\n    timeout_from_value, wait_bounded,\n";
    let after = "    BoundedExit, kill_group_args, kill_tree, spawn_bounded, spawn_in_group,\n    spawn_in_group_with_stdin, timeout_from_env, timeout_from_value, wait_bounded,\n";
    let item = "pub fn host() -> u32 {\n    1\n}";
    let side = |items: &str| {
        proj(
            &[
                "//! Host.\n",
                "pub use program::{ProjectBins, find_program};",
                &use_spawn(items),
            ],
            &[("host", item)],
        )
    };
    let file = |items: &str| joined(&side(items));
    let out = splice_projection(&file(before), &side(before), &side(after))
        .expect("a rewritten multi-line use must splice");
    assert!(!out.contains("pub use spawn::{\n};"), "{out}");
    assert_eq!(out, file(after));
}

#[test]
fn splice_keeps_python_multiline_imports_whole_and_in_target_order() {
    // #262: a name added to a `from m import ( … )` block landed after the block's `)`
    // (IndentationError); a new import must land where the target has it, never inside
    // a block and never appended after the last statement.
    let side = |block: &str, extra: &[&str]| {
        let mut header = vec!["\"\"\"Bench CLI.\"\"\"\n", "import json", block];
        header.extend(extra);
        header.push("import os");
        proj(
            &header,
            &[("main", "\ndef main():\n    return run_git, run_sace, os")],
        )
    };
    let before = "from .runners import (\n    run_git,\n    run_sace,\n)";
    let after = "from .runners import (\n    run_git,\n    run_hybrid,\n    run_sace,\n)";
    let base = side(before, &[]);
    let target = side(after, &["import sys"]);
    let out = splice_projection(&joined(&base), &base, &target).unwrap();
    assert_eq!(out, joined(&target));
    assert!(out.contains(")\nimport sys\nimport os\n"), "{out}");
}

#[test]
fn splice_handles_multibyte_bodies() {
    let text = "// ünïcode header\n\nconst é = \"✓\";\n";
    let base = proj(&["// ünïcode header"], &[("e", "const é = \"✓\";")]);
    let target = proj(&["// ünïcode header"], &[("e", "const é = \"✗\";")]);
    let out = splice_projection(text, &base, &target).unwrap();
    assert_eq!(out, "// ünïcode header\n\nconst é = \"✗\";\n");
    assert!(unique_find("ééé", "é").is_none());
    assert_eq!(unique_find("aé", "é"), Some(1));
}

#[test]
fn splice_places_inner_docs_where_the_target_projection_does() {
    // The adapter's projection orders inner docs before `use` (rustc E0753); the splice
    // follows it instead of appending new header lines after the last one.
    let rust_base = "//! Module doc.\n\nuse std::path::Path;\n\nfn f() {}\n";
    let base = proj(
        &["//! Module doc.\n", "use std::path::Path;"],
        &[("f", "fn f() {}")],
    );
    let target = proj(
        &[
            "//! Module doc.",
            "//! Second doc line.\n",
            "use std::path::Path;",
        ],
        &[("f", "fn f() {}")],
    );
    let out = splice_projection(rust_base, &base, &target).unwrap();
    assert_eq!(
        out,
        "//! Module doc.\n//! Second doc line.\n\nuse std::path::Path;\n\nfn f() {}\n"
    );

    // The first `use` of a file with only `//!` inner docs goes AFTER them.
    let doc_only = "//! Module doc.\n\nfn f() {}\n";
    let base = proj(&["//! Module doc."], &[("f", "fn f() {}")]);
    let target = proj(
        &["//! Module doc.\n", "use std::path::Path;"],
        &[("f", "fn f() {}")],
    );
    let out = splice_projection(doc_only, &base, &target).unwrap();
    let doc_pos = out.find("//! Module doc.").unwrap();
    let use_pos = out.find("use std::path::Path;").unwrap();
    assert!(doc_pos < use_pos, "use landed before inner doc:\n{out}");
}

#[test]
fn splice_matches_crlf_members_in_both_checkout_styles() {
    let before = "fn f() {\n    one();\n}";
    let after = before.replace("one()", "two()");
    let base = proj(&["// retain this comment"], &[("f", before)]);
    let target = proj(&["// retain this comment"], &[("f", &after)]);
    let text = format!(
        "// retain this comment\r\n\r\n{}\r\n",
        before.replace('\n', "\r\n")
    );
    let expected = text.replace("one()", "two()");
    // A CRLF checkout of an LF projection is spliced on LF and restored to CRLF.
    assert_eq!(
        splice_projection(&text, &base, &target),
        Some(expected.clone())
    );
    assert_eq!(
        splice_projection(&text.replace("\r\n", "\n"), &base, &target),
        Some(expected.replace("\r\n", "\n"))
    );
    // A CRLF projection splices a CRLF checkout directly.
    let crlf = |body: &str| {
        proj(
            &["// retain this comment"],
            &[("f", &body.replace('\n', "\r\n"))],
        )
        .into_iter()
        .map(|mut segment| {
            segment.text = segment.text.replace("\r\n", "\n").replace('\n', "\r\n");
            segment
        })
        .collect::<Vec<_>>()
    };
    assert_eq!(
        splice_projection(&text, &base, &crlf(&after)),
        Some(expected.clone())
    );
    assert_eq!(
        splice_projection(&text, &crlf(before), &crlf(&after)),
        Some(expected)
    );
    // Mixed line endings cannot be restored without altering untouched bytes.
    let mixed = format!("// retain this comment\r\n\n{before}\n");
    assert!(splice_projection(&mixed, &base, &target).is_none());
}

#[test]
fn splice_keeps_new_children_inside_their_parent() {
    // A parent's projection is fragments of its own text around its children; a new child
    // sits between two parent fragments, so it is spliced inside the parent (#263).
    let segment = |id: Option<&str>, text: &str| ProjectedSegment {
        symbol_id: id.map(ToString::to_string),
        text: text.to_string(),
    };
    let base = vec![
        segment(Some("Impl"), "impl A {\n    "),
        segment(Some("a"), "fn a() {}"),
        segment(Some("Impl"), "\n}"),
        segment(None, "\n\n"),
        segment(Some("f"), "fn f() {}"),
        segment(None, "\n"),
    ];
    let mut target = base.clone();
    target.insert(2, segment(Some("Impl"), "\n\n    "));
    target.insert(3, segment(Some("b"), "fn b() {}"));
    let text = joined(&base);
    let out = splice_projection(&text, &base, &target).unwrap();
    assert_eq!(
        out,
        "impl A {\n    fn a() {}\n\n    fn b() {}\n}\n\nfn f() {}\n"
    );
}

#[test]
fn splice_pairs_rewritten_segments_in_place_without_crossing() {
    let segment = |id: Option<&str>, text: &str| ProjectedSegment {
        symbol_id: id.map(ToString::to_string),
        text: text.to_string(),
    };
    let base = vec![
        segment(None, "use a;\n\n"),
        segment(Some("x"), "fn x() {}"),
        segment(None, "\n\n"),
        segment(Some("y"), "fn y() {}"),
        segment(None, "\n"),
    ];
    // Both declarations are rewritten AND swapped: pairs never cross, so the target order
    // wins.
    let target = vec![
        segment(None, "use a;\n\n"),
        segment(Some("y"), "fn y() { 2 }"),
        segment(None, "\n\n"),
        segment(Some("x"), "fn x() { 1 }"),
        segment(None, "\n"),
    ];
    let out = splice_projection(&joined(&base), &base, &target).unwrap();
    assert_eq!(out, joined(&target));
}

#[test]
fn parses_name_status_z() {
    let ch = parse_name_status_z("M\0src/a.ts\0A\0src/b.ts\0D\0src/c.ts\0");
    assert_eq!(ch.modified, vec!["src/a.ts"]);
    assert_eq!(ch.added, vec!["src/b.ts"]);
    assert_eq!(ch.deleted, vec!["src/c.ts"]);
}

/// Segments of a projection whose map gives each declaration its trailing blank line(s), the
/// way the TypeScript sidecar does (`}\n\n`), behind a sorted import block.
fn sorted_ts(imports: &[&str], decls: &[(&str, &str)]) -> Vec<ProjectedSegment> {
    let mut text = format!("{}\n\n", imports.join("\n"));
    let mut map = Vec::new();
    for (id, body) in decls {
        let start = text.len();
        text.push_str(body);
        text.push_str("\n\n");
        map.push(SymbolMapEntry {
            start_byte: start,
            end_byte: text.len(),
            symbol_id: Some((*id).to_string()),
            line_offset: 1,
        });
    }
    let projected = ProjectedContainer {
        files: BTreeMap::from([("a.ts".to_string(), text)]),
        maps: BTreeMap::from([("a.ts".to_string(), map)]),
    };
    projected_segments(&projected, "a.ts").unwrap_or_default()
}

#[test]
fn blank_lines_around_a_declaration_are_container_layout() {
    let segments = sorted_ts(
        &["import { a } from \"./a.js\";"],
        &[("f", "function f() {}")],
    );
    assert_eq!(
        segments,
        vec![
            ProjectedSegment {
                symbol_id: None,
                text: "import { a } from \"./a.js\";\n\n".into(),
            },
            ProjectedSegment {
                symbol_id: Some("f".into()),
                text: "function f() {}\n".into(),
            },
            ProjectedSegment {
                symbol_id: None,
                text: "\n".into(),
            },
        ]
    );
}

/// sace-sim `slice_pr_splits_feature_into_two_stacked_typechecking_slices`: a human CRLF file
/// ending `}\r\n` whose adapter maps `}\n\n`, imports in human (unsorted) order. Before, no
/// segment aligned verbatim, the new function lost its blank line, and the import block was
/// re-rendered in projection order.
#[test]
fn a_new_declaration_and_import_follow_the_human_layout_of_a_sorted_projection() {
    let total = "export function total(): number {\n  return 1;\n}";
    let receipt = "export function receipt(): string {\n  return format(total());\n}";
    let base = sorted_ts(
        &[
            "import { calc } from \"./calc.js\";",
            "import { Money } from \"./money.js\";",
        ],
        &[("total", total)],
    );
    let target = sorted_ts(
        &[
            "import { calc } from \"./calc.js\";",
            "import { format } from \"./format.js\";",
            "import { Money } from \"./money.js\";",
        ],
        &[("total", total), ("receipt", receipt)],
    );
    let human = format!(
        "import {{ Money }} from \"./money.js\";\nimport {{ calc }} from \"./calc.js\";\n\n{total}\n"
    );
    let expected = format!(
        "import {{ Money }} from \"./money.js\";\nimport {{ calc }} from \"./calc.js\";\nimport {{ format }} from \"./format.js\";\n\n{total}\n\n{receipt}\n"
    );
    assert_eq!(
        splice_projection(&human, &base, &target),
        Some(expected.clone())
    );
    assert_eq!(
        splice_projection(&human.replace('\n', "\r\n"), &base, &target),
        Some(expected.replace('\n', "\r\n"))
    );
}

/// sace-sim `lifecycle_python_pytest_on_staged_tx`: an import added to a file with no header,
/// by an adapter whose projection puts two blank lines after its imports (PEP 8). Before, the
/// new header kept the adapter's two blank lines; a header block is joined to existing code
/// by exactly one, like the TS and Rust cases.
#[test]
fn a_header_added_to_a_headerless_file_is_separated_by_one_blank_line() {
    let seg = |symbol_id: Option<&str>, text: &str| ProjectedSegment {
        symbol_id: symbol_id.map(str::to_string),
        text: text.to_string(),
    };
    let greet = "def greet(name: str) -> str:\n    return \"hello \" + name\n";
    let edited = greet.replace("+ name", "+ shout(name)");
    let base = vec![seg(Some("greet"), greet)];
    for separator in ["\n\n\n", "\n\n"] {
        let target = vec![
            seg(None, &format!("from .strings import shout\n{separator}")),
            seg(Some("greet"), &edited),
        ];
        assert_eq!(
            splice_projection(greet, &base, &target),
            Some(format!("from .strings import shout\n\n{edited}"))
        );
        assert_eq!(
            splice_projection(&greet.replace('\n', "\r\n"), &base, &target),
            Some(format!("from .strings import shout\n\n{edited}").replace('\n', "\r\n"))
        );
    }
    // And back: removing that import from the exported file restores it byte-for-byte.
    let exported = format!("from .strings import shout\n\n{edited}");
    let with_import = vec![
        seg(None, "from .strings import shout\n\n\n"),
        seg(Some("greet"), &edited),
    ];
    assert_eq!(
        splice_projection(&exported, &with_import, &[seg(Some("greet"), greet)]),
        Some(greet.to_string())
    );
    // A new declaration at the head keeps the adapter's separator (it is not a header).
    let first = "def first():\n    pass\n";
    let target = vec![
        seg(Some("first"), first),
        seg(None, "\n\n"),
        seg(Some("greet"), greet),
    ];
    assert_eq!(
        splice_projection(greet, &base, &target),
        Some(format!("{first}\n\n{greet}"))
    );
}

#[test]
fn merge_lines_keeps_human_order_and_refuses_ambiguity() {
    let before = "import a;\nimport b;\n";
    // Added after the line it follows in the projection; removed where the human has it.
    assert_eq!(
        merge_lines(
            "import b;\n// keep\nimport a;\n",
            before,
            "import a;\nimport ab;\nimport b;\n"
        ),
        Some("import b;\n// keep\nimport a;\nimport ab;\n".into())
    );
    assert_eq!(
        merge_lines("import b;\nimport a;\n", before, "import b;\n"),
        Some("import b;\n".into())
    );
    // Emptying the whole block removes the blank line that separated it from the code.
    assert_eq!(
        merge_lines("import b;\nimport a;\n\n", before, ""),
        Some(String::new())
    );
    // First line added: before the line it precedes.
    assert_eq!(
        merge_lines(
            "import b;\nimport a;\n",
            before,
            "import _;\nimport a;\nimport b;\n"
        ),
        Some("import b;\nimport _;\nimport a;\n".into())
    );
    // An anchor or removed line the human file holds twice (or not at all) is ambiguous.
    assert_eq!(
        merge_lines(
            "import a;\nimport a;\nimport b;\n",
            before,
            "import a;\nimport c;\nimport b;\n"
        ),
        None
    );
    assert_eq!(merge_lines("import b;\n", before, "import b;\n"), None);
    // An anchor on the region's unterminated last line cannot take a line after it.
    assert_eq!(
        merge_lines(
            "import b;\nimport a;",
            before,
            "import b;\nimport a;\nimport c;\n"
        ),
        None
    );
}

#[test]
fn fast_slice_planning_matches_oracle_across_renames_deletions_and_callers() {
    use super::{plan_single_pr_with_hints, plan_slices_with_hints, text_changed_containers};
    use crate::adapter::ValidationHints;
    use crate::adapter::test_support::{VocabAdapter, symbol};
    use sace_model::{DepOrderEntry, DependencyEdge, EdgeKind};

    let sym = |id: &str, ctr: &str, name: &str, body: &str, refs: &[&str]| {
        let mut sv = symbol("visible", id);
        (sv.symbol_id, sv.container_id, sv.display_name, sv.body) =
            (id.into(), ctr.into(), name.into(), body.into());
        sv.refs = refs
            .iter()
            .map(|to| DependencyEdge {
                to: (*to).into(),
                kind: EdgeKind::Calls,
            })
            .collect();
        sv.rehash();
        sv
    };
    let ctr = |id: &str, path: &str, members: &[&str], deps: &[&str]| {
        let mut c = Container::new(id, "toy", "file", path, false);
        c.members = members.iter().map(|s| (*s).into()).collect();
        c.dep_order = deps
            .iter()
            .map(|d| DepOrderEntry {
                container_id: (*d).into(),
                side_effect_only: false,
            })
            .collect();
        c.rehash();
        c
    };

    let base = Snapshot::from_maps(
        BTreeMap::from([
            ("u1".into(), sym("u1", "c_u", "u1", "fn u1() { 1 }", &[])),
            ("u2".into(), sym("u2", "c_u", "u2", "fn u2() { 2 }", &[])),
            (
                "m1".into(),
                sym("m1", "c_m", "m1", "fn m1() { u1() }", &["u1"]),
            ),
            (
                "old".into(),
                sym("old", "c_m", "old", "fn old() { 0 }", &[]),
            ),
            (
                "a1".into(),
                sym("a1", "c_a", "a1", "fn a1() { m1(); old() }", &["m1", "old"]),
            ),
            ("z1".into(), sym("z1", "c_z", "z1", "fn z1() { 9 }", &[])),
        ]),
        BTreeMap::from([
            ("c_u".into(), ctr("c_u", "src/u.toy", &["u1", "u2"], &[])),
            (
                "c_m".into(),
                ctr("c_m", "src/m.toy", &["m1", "old"], &["c_u"]),
            ),
            ("c_a".into(), ctr("c_a", "src/a.toy", &["a1"], &["c_m"])),
            ("c_z".into(), ctr("c_z", "src/z.toy", &["z1"], &[])),
        ]),
    );

    let mut target = base.clone();
    target
        .symbols
        .insert("u1".into(), sym("u1", "c_u", "u1", "fn u1() { 10 }", &[]));
    target.symbols.insert(
        "m1".into(),
        sym("m1", "c_m", "m1_v2", "fn m1() { u1() }", &["u1"]),
    );
    let mut tomb = sym("old", "c_m", "old", "fn old() { 0 }", &[]);
    tomb.alive = false;
    tomb.rehash();
    target.symbols.insert("old".into(), tomb);
    target.symbols.insert(
        "a1".into(),
        sym("a1", "c_a", "a1", "fn a1() { m1_v2() }", &["m1"]),
    );
    target.symbols.insert(
        "n1".into(),
        sym("n1", "c_new", "n1", "fn n1() { u1() }", &["u1"]),
    );
    target.containers.insert(
        "c_new".into(),
        ctr("c_new", "src/new.toy", &["n1"], &["c_u"]),
    );
    target
        .containers
        .insert("c_m".into(), ctr("c_m", "src/m.toy", &["m1"], &["c_u"]));
    target
        .containers
        .insert("c_z".into(), ctr("c_z", "src/z_renamed.toy", &["z1"], &[]));
    target.compute_id();

    let adapter = VocabAdapter::default();
    let graph = edit_graph(&base, &target);
    let plan = plan_slices(&adapter, &base, &target, None).unwrap();
    assert!(plan.slices.len() >= 3);
    let (mut applied, mut prev) = (BTreeSet::new(), base.clone());
    for slice in &plan.slices {
        applied.extend(slice.symbols.iter().cloned());
        let expected = build_mixed_snapshot(&base, &target, &graph, &applied);
        assert_eq!(slice.snapshot, expected);
        assert_eq!(slice.containers, text_changed_containers(&prev, &expected));
        prev = expected;
    }

    let hints = ValidationHints {
        base_matches_checkout: true,
        ..ValidationHints::default()
    };
    let hinted = plan_slices_with_hints(&adapter, &base, &target, None, &hints).unwrap();
    assert_eq!(hinted.slices.len(), plan.slices.len());
    for (a, b) in plan.slices.iter().zip(hinted.slices.iter()) {
        assert_eq!(
            (&a.symbols, &a.containers, &a.paths, &a.checked, a.valid),
            (&b.symbols, &b.containers, &b.paths, &b.checked, b.valid)
        );
    }
    let single = plan_single_pr_with_hints(&adapter, &base, &target, &hints);
    assert_eq!(single.slices.len(), 1);
    assert_eq!(
        single.slices[0].containers,
        text_changed_containers(&base, &target)
    );
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "scale regression wall-clock timing benchmark"
)]
fn slice_planning_scales_o_edits_on_10k_symbols_in_under_200ms() {
    use super::plan_slices_with_hints;
    use crate::adapter::ValidationHints;
    use crate::adapter::test_support::{VocabAdapter, symbol};
    use std::time::Instant;

    let (mut symbols, mut containers) = (BTreeMap::new(), BTreeMap::new());
    for c in 0..1_000usize {
        let cid = format!("c_{c:04}");
        let mut members = Vec::with_capacity(10);
        for m in 0..10usize {
            let sid = format!("s_{c:04}_{m:02}");
            let mut sv = symbol("visible", &sid);
            (
                sv.symbol_id,
                sv.container_id,
                sv.display_name,
                sv.body,
                sv.order_rank,
            ) = (
                sid.clone(),
                cid.clone(),
                format!("fn_{c}_{m}"),
                format!("fn fn_{c}_{m}() {{ {m} }}"),
                m as u64,
            );
            sv.rehash();
            symbols.insert(sid.clone(), sv);
            members.push(sid);
        }
        let mut ctr = Container::new(&cid, "toy", "file", format!("src/mod_{c:04}.toy"), false);
        ctr.members = members;
        ctr.rehash();
        containers.insert(cid, ctr);
    }
    let base = Snapshot {
        snapshot_id: "base_10k".into(),
        symbols,
        containers,
    };
    let mut target = base.clone();
    target.snapshot_id = "target_10k".into();
    for idx in 0..4usize {
        if let Some(sv) = target.symbols.get_mut(&format!("s_{idx:04}_00")) {
            sv.body = format!("fn fn_{idx}_0() {{ {} }}", 100 + idx);
            sv.rehash();
        }
    }

    let hints = ValidationHints {
        base_matches_checkout: true,
        ..ValidationHints::default()
    };
    let start = Instant::now();
    let plan =
        plan_slices_with_hints(&VocabAdapter::default(), &base, &target, None, &hints).unwrap();
    let elapsed_ms = start.elapsed().as_millis();
    eprintln!("[slice_plan 10k bench] 10k-symbol 4-slice plan = {elapsed_ms} ms");
    assert_eq!(plan.slices.len(), 4);
    for (i, slice) in plan.slices.iter().enumerate() {
        assert_eq!(slice.symbols, BTreeSet::from([format!("s_{i:04}_00")]));
        assert_eq!(slice.containers, BTreeSet::from([format!("c_{i:04}")]));
        assert!(slice.valid);
    }
    assert!(
        elapsed_ms < 200,
        "10k-symbol 4-slice plan took {elapsed_ms}ms (budget: < 200ms)"
    );
}

struct RecHints(
    crate::adapter::test_support::VocabAdapter,
    std::sync::Mutex<Vec<bool>>,
);

crate::delegate_language_adapter! {
    impl LanguageAdapter for RecHints => |this| this.0;
    fn validate_scoped_with_hints(&self, s: &Snapshot, ids: &BTreeSet<SymbolId>, h: ValidationHints) -> Result<(), Vec<Diagnostic>> {
        self.1.lock().unwrap().push(h.untracked_verified);
        self.0.validate_scoped_with_hints(s, ids, h)
    }
}

#[test]
fn plan_slices_never_flips_untracked_verified_from_false_to_true() {
    use super::{SliceOptions, plan_slices_with_options as plan};
    use crate::adapter::ValidationHints;
    use crate::adapter::test_support::{VocabAdapter, symbol};
    let build = |off: usize| -> Snapshot {
        let (mut s, mut c) = (BTreeMap::new(), BTreeMap::new());
        for i in 0..3usize {
            let mut sv = symbol("visible", &format!("fn f{i}(){{{}}}", i + off));
            (sv.symbol_id, sv.container_id) = (format!("s{i}"), format!("c{i}"));
            sv.rehash();
            let mut ctr = Container::new(format!("c{i}"), "toy", "file", format!("m{i}"), false);
            ctr.members = vec![format!("s{i}")];
            ctr.rehash();
            s.insert(format!("s{i}"), sv);
            c.insert(format!("c{i}"), ctr);
        }
        Snapshot::from_maps(s, c)
    };
    let (base, target) = (build(0), build(10));
    for v in [false, true] {
        let r = RecHints(VocabAdapter::default(), std::sync::Mutex::default());
        let mut h = ValidationHints::default();
        (h.base_matches_checkout, h.untracked_verified) = (true, v);
        let p = plan(&r, &base, &target, None, &h, SliceOptions::default()).unwrap();
        assert!(p.slices.len() == 3 && p.slices.iter().all(|x| x.valid && !x.checked.is_empty()));
        assert_eq!(*r.1.lock().unwrap(), vec![v; 3]);
    }
}

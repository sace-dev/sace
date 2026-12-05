use super::DiffLineKind::{Add, Ctx, Del, Gap};
use super::analysis::analyze_snapshots;
use super::diff::{caller_snippet, symbol_diff_lines};
use super::{CallerRef, ChangeCategory, ClassifyInput, CommitImpact, DiffLine, DiffLineKind};
use super::{
    ExtractionRecord, FileMerge, FileRelocation, FileSplit, MergeSource, MoveKind, RenameRecord,
    ScopeMoveRecord, SplitTarget, analyze_commit_impact, classify_symbol, is_public,
};
use sace_engine::ObjectStore;
use sace_model::{Commit, Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use sace_store_sqlite::SqliteStore;
use std::collections::BTreeSet;

fn symbol(id: &str, signature: &str, targets: &[&str]) -> SymbolVersion {
    let mut version = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "rust".into(),
        kind: "function".into(),
        display_name: id.into(),
        namespace: "value".into(),
        container_id: "fixture".into(),
        parent_id: None,
        visibility: "pub".into(),
        body: format!("{signature} {{}}"),
        doc: String::new(),
        contract: Contract::new("rust", signature),
        refs: targets
            .iter()
            .map(|target| DependencyEdge {
                to: (*target).into(),
                kind: EdgeKind::Calls,
            })
            .collect(),
        order_rank: 0,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    };
    version.rehash();
    version
}

/// A fixture symbol with an explicit name, container, visibility and body; its contract
/// is the first non-comment body line.
fn version(id: &str, name: &str, container: &str, visibility: &str, body: &str) -> SymbolVersion {
    let signature = body
        .lines()
        .find(|line| !line.trim_start().starts_with("//"))
        .unwrap_or_default()
        .trim_end_matches(" {");
    let mut version = symbol(id, signature, &[]);
    version.display_name = name.into();
    version.container_id = container.into();
    version.visibility = visibility.into();
    version.body = body.into();
    version.rehash();
    version
}

fn calling(mut version: SymbolVersion, targets: &[&str]) -> SymbolVersion {
    version.refs = targets
        .iter()
        .map(|target| DependencyEdge {
            to: (*target).into(),
            kind: EdgeKind::Calls,
        })
        .collect();
    version.rehash();
    version
}

fn work_body(name: &str) -> String {
    format!("fn {name}() {{\n    work();\n}}")
}

fn snapshot(files: &[(&str, &str)], symbols: Vec<SymbolVersion>) -> Snapshot {
    let mut snapshot = Snapshot::default();
    for (container_id, path) in files {
        let container = Container {
            container_id: (*container_id).into(),
            language: "rust".into(),
            kind: "file".into(),
            path_meta: (*path).into(),
            members: Vec::new(),
            dep_order: Vec::new(),
            external_imports: Vec::new(),
            ordering_sensitive: false,
            order_ver: 0,
            container_hash: String::new(),
        };
        snapshot
            .containers
            .insert((*container_id).into(), container);
    }
    for version in symbols {
        snapshot.symbols.insert(version.symbol_id.clone(), version);
    }
    snapshot
}

fn analyze(previous: &Snapshot, current: &Snapshot, ids: &[&str]) -> CommitImpact {
    let ids: Vec<String> = ids.iter().map(|id| (*id).to_owned()).collect();
    analyze_snapshots(previous, current, &ids)
}

fn kinds(lines: &[DiffLine]) -> Vec<DiffLineKind> {
    lines.iter().map(|line| line.kind).collect()
}

fn category(impact: &CommitImpact, id: &str) -> Option<ChangeCategory> {
    impact.symbols.get(id).map(|meta| meta.category)
}

fn move_kind(impact: &CommitImpact, id: &str) -> Option<MoveKind> {
    impact
        .symbols
        .get(id)
        .and_then(|meta| meta.move_info.as_ref())
        .map(|info| info.kind)
}

#[test]
fn classifies_every_category_in_review_priority() {
    let base = ClassifyInput {
        display_name: "helper",
        kind: "function",
        path: "src/lib.rs",
        old_public: Some(false),
        new_public: Some(false),
        ..ClassifyInput::default()
    };
    let public = ClassifyInput {
        old_public: Some(true),
        new_public: Some(true),
        ..base
    };
    let changed = |input: ClassifyInput<'static>| ClassifyInput {
        contract_changed: true,
        ..input
    };
    assert_eq!(classify_symbol(&base), ChangeCategory::Logic);
    assert_eq!(classify_symbol(&public), ChangeCategory::Logic);
    assert_eq!(classify_symbol(&changed(public)), ChangeCategory::PublicApi);
    for (old_public, new_public) in [
        (None, Some(true)),
        (Some(true), None),
        (Some(false), Some(true)),
        (Some(true), Some(false)),
    ] {
        let input = ClassifyInput {
            old_public,
            new_public,
            ..base
        };
        assert_eq!(classify_symbol(&input), ChangeCategory::PublicApi);
    }
    assert_eq!(
        classify_symbol(&changed(base)),
        ChangeCategory::InternalContract
    );
    let added = ClassifyInput {
        old_public: None,
        ..changed(base)
    };
    assert_eq!(classify_symbol(&added), ChangeCategory::Logic);
    let moved = ClassifyInput {
        pure_move: true,
        ..changed(public)
    };
    assert_eq!(classify_symbol(&moved), ChangeCategory::Move);
    let chore = ClassifyInput {
        chore_only: true,
        ..base
    };
    assert_eq!(classify_symbol(&chore), ChangeCategory::Chore);
    let ui_chore = ClassifyInput {
        path: "web/App.tsx",
        ..chore
    };
    assert_eq!(classify_symbol(&ui_chore), ChangeCategory::Chore);
}

#[test]
fn classifies_ui_test_and_import_symbols_by_path_name_and_kind() {
    let base = ClassifyInput {
        display_name: "helper",
        kind: "function",
        path: "src/lib.rs",
        old_public: Some(true),
        new_public: Some(true),
        contract_changed: true,
        ..ClassifyInput::default()
    };
    let logic = ClassifyInput {
        contract_changed: false,
        ..base
    };
    for path in [
        "crates/sace-server/src/ui_v3/app.rs",
        "src/theme_css.rs",
        "src/page_html.rs",
        "src/app_js.rs",
        "web/app.css",
        "web/index.HTML",
        "web/App.tsx",
        "web/App.jsx",
        "web/App.vue",
        "web/App.svelte",
    ] {
        let input = ClassifyInput { path, ..logic };
        assert_eq!(classify_symbol(&input), ChangeCategory::Ui, "{path}");
    }
    for display_name in ["render_table", "CSS", "HTML_SHELL"] {
        let input = ClassifyInput {
            display_name,
            ..logic
        };
        assert_eq!(
            classify_symbol(&input),
            ChangeCategory::Ui,
            "{display_name}"
        );
    }
    for path in [
        "src/tests/helpers.rs",
        "tests/helpers.rs",
        "src/helper_test.go",
        "src/helper.test.ts",
        "src/helper.spec.ts",
    ] {
        let input = ClassifyInput { path, ..base };
        assert_eq!(classify_symbol(&input), ChangeCategory::Test, "{path}");
    }
    for display_name in ["tests", "test_helper"] {
        let input = ClassifyInput {
            display_name,
            ..base
        };
        assert_eq!(
            classify_symbol(&input),
            ChangeCategory::Test,
            "{display_name}"
        );
    }
    for (kind, display_name) in [
        ("use", "use std::fmt"),
        ("use_declaration", "fmt"),
        ("import_statement", "react"),
        ("function", "imports"),
        ("function", "import React"),
    ] {
        let input = ClassifyInput {
            display_name,
            kind,
            ..base
        };
        assert_eq!(
            classify_symbol(&input),
            ChangeCategory::Chore,
            "{kind} {display_name}"
        );
    }
    for (kind, display_name) in [("function", "important"), ("clause", "helper")] {
        let input = ClassifyInput {
            display_name,
            kind,
            ..logic
        };
        assert_eq!(
            classify_symbol(&input),
            ChangeCategory::Logic,
            "{kind} {display_name}"
        );
    }
}

#[test]
fn categories_and_move_kinds_serialize_in_snake_case_review_order() {
    let ordered = [
        ChangeCategory::PublicApi,
        ChangeCategory::InternalContract,
        ChangeCategory::Move,
        ChangeCategory::Ui,
        ChangeCategory::Logic,
        ChangeCategory::Test,
        ChangeCategory::Chore,
    ];
    assert!(ordered.windows(2).all(|pair| pair[0] < pair[1]));
    let names: Vec<_> = ordered
        .iter()
        .map(|category| serde_json::to_value(category).ok())
        .collect();
    let expected = [
        "public_api",
        "internal_contract",
        "move",
        "ui",
        "logic",
        "test",
        "chore",
    ]
    .map(|name| Some(serde_json::json!(name)));
    assert_eq!(names, expected);
    let kinds = [
        MoveKind::PureMove,
        MoveKind::MovedEdited,
        MoveKind::FileRelocated,
        MoveKind::SymbolRenamed,
        MoveKind::ScopeMoved,
        MoveKind::ExtractedHelper,
        MoveKind::InlinedHelper,
        MoveKind::Reordered,
    ]
    .map(|kind| serde_json::to_value(kind).ok());
    let expected = [
        "pure_move",
        "moved_edited",
        "file_relocated",
        "symbol_renamed",
        "scope_moved",
        "extracted_helper",
        "inlined_helper",
        "reordered",
    ]
    .map(|name| Some(serde_json::json!(name)));
    assert_eq!(kinds, expected);
    let lines = [Ctx, Del, Add, Gap].map(|kind| serde_json::to_value(kind).ok());
    let expected = ["ctx", "del", "add", "gap"].map(|name| Some(serde_json::json!(name)));
    assert_eq!(lines, expected);
}

#[test]
fn detects_public_exports_from_visibility_or_surface() {
    assert!(is_public("pub", "fn x()"));
    assert!(is_public("export", ""));
    assert!(!is_public("pub(crate)", "pub(crate) fn x()"));
    assert!(!is_public("private", "fn x()"));
    assert!(is_public(
        "",
        "#[derive(Debug, Clone)] #[serde(rename_all = \"snake_case\")] pub struct X;"
    ));
    assert!(is_public("", "/// Docs.\npub fn x()"));
    assert!(is_public("", "export function x(): void"));
    assert!(!is_public("", "fn x()"));
    assert!(!is_public("", "#[derive(Debug)] struct X { pub a: u32 }"));
}

#[test]
fn diff_lines_are_lcs_hunks_with_context_gaps_and_token_highlights() {
    let step_line = |step: usize| format!("    step({step});");
    let old_lines = (0..10).map(step_line).collect::<Vec<_>>().join("\n");
    let new_lines = [0, 1, 2, 3, 4, 50, 6, 7, 8, 9].map(step_line).join("\n");
    let old = format!("fn run() {{\n{old_lines}\n}}");
    let new = format!("fn run() {{\n{new_lines}\n    done();\n}}");
    let lines = symbol_diff_lines(Some(&old), Some(&new));
    assert_eq!(
        kinds(&lines),
        [Gap, Ctx, Ctx, Del, Add, Ctx, Ctx, Ctx, Ctx, Add, Ctx]
    );
    assert_eq!(lines[0].text, "⋯ 4 unchanged lines ⋯");
    assert_eq!(lines[3].text, "    step(5);");
    assert_eq!(lines[3].highlights, [[9, 10]]);
    assert_eq!(lines[4].text, "    step(50);");
    assert_eq!(lines[4].highlights, [[9, 11]]);
    assert_eq!(lines[9].text, "    done();");
    assert!(lines[9].highlights.is_empty());
    assert!(lines.iter().all(|line| !line.text.starts_with("@@")));

    let long = (0..250)
        .map(|line| format!("line {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let added = symbol_diff_lines(None, Some(&long));
    assert_eq!(added.len(), 201);
    assert!(added.iter().take(200).all(|line| line.kind == Add));
    assert_eq!(
        added.last().map(|line| (line.kind, line.text.as_str())),
        Some((Gap, "⋯ 50 more lines ⋯"))
    );
    assert_eq!(kinds(&symbol_diff_lines(Some("a\nb"), None)), [Del, Del]);
    assert!(symbol_diff_lines(Some("same"), Some("same")).is_empty());
    assert!(symbol_diff_lines(None, None).is_empty());
}

#[test]
fn caller_snippets_stay_compact_around_the_call_site() {
    let site = |line: usize, unrelated: &str, call: &str| match line {
        3 => format!("    let a = {unrelated};"),
        30 => format!("    {call}(30);"),
        _ => format!("    step({line});"),
    };
    let old: Vec<String> = (0..40).map(|line| site(line, "1", "old_name")).collect();
    let new: Vec<String> = (0..40).map(|line| site(line, "2", "new_name")).collect();
    let snippet = caller_snippet(&old.join("\n"), &new.join("\n"), &["old_name", "new_name"]);
    assert_eq!(snippet.len(), 12);
    assert!(
        snippet
            .iter()
            .any(|line| line.kind == Del && line.text == "    old_name(30);")
    );
    assert!(
        snippet
            .iter()
            .any(|line| line.kind == Add && line.text == "    new_name(30);")
    );
    let short = caller_snippet("a\nb", "a\nc", &[]);
    assert_eq!(kinds(&short), [Ctx, Del, Add]);
}

#[test]
fn same_id_container_moves_are_pure_or_edited() {
    let files = [("ctr_a", "src/a.rs"), ("ctr_b", "src/b.rs")];
    let mover = version(
        "mover",
        "mover",
        "ctr_a",
        "pub(crate)",
        "fn mover() {\n    one();\n}",
    );
    let editor = version(
        "editor",
        "editor",
        "ctr_a",
        "pub(crate)",
        "fn editor() {\n    two();\n}",
    );
    let stay = version("stay", "stay", "ctr_a", "pub(crate)", "fn stay() {}");
    let previous = snapshot(&files, vec![mover.clone(), editor, stay.clone()]);
    let edited_body = "fn editor() {\n    two();\n    three();\n}";
    let edited = version("editor", "editor", "ctr_b", "pub(crate)", edited_body);
    let current = snapshot(&files, vec![mover.moved("ctr_b"), edited, stay]);
    let impact = analyze(&previous, &current, &["mover", "editor"]);

    let mover_meta = &impact.symbols["mover"];
    assert_eq!(mover_meta.category, ChangeCategory::Move);
    assert_eq!(
        mover_meta.move_info.as_ref().map(|info| (
            info.kind,
            info.from_path.as_str(),
            info.to_path.as_str(),
            info.body_changed
        )),
        Some((MoveKind::PureMove, "src/a.rs", "src/b.rs", false))
    );
    assert!(mover_meta.diff_lines.is_empty());
    assert!(mover_meta.entry.is_some());
    let editor_meta = &impact.symbols["editor"];
    assert_eq!(editor_meta.category, ChangeCategory::Logic);
    assert_eq!(
        editor_meta
            .move_info
            .as_ref()
            .map(|info| (info.kind, info.body_changed, info.lines_delta)),
        Some((MoveKind::MovedEdited, true, 1))
    );
    assert_eq!(kinds(&editor_meta.diff_lines), [Ctx, Ctx, Add, Ctx]);
    assert_eq!(editor_meta.entry, None);
    assert_eq!(editor_meta.old_signature, None);
    assert_eq!(
        (impact.summary.moves_pure, impact.summary.moves_edited),
        (1, 1)
    );
    assert_eq!(impact.refactors.pure_move_count, 1);
    assert!(impact.refactors.file_relocations.is_empty());
    assert!(impact.refactors.file_splits.is_empty());
    assert!(impact.refactors.file_merges.is_empty());
}

#[test]
fn cross_id_file_relocation_pairs_removed_and_added_ids() {
    let files = [("ctr_old", "src/old.rs"), ("ctr_new", "src/new.rs")];
    let old_alpha = version(
        "old_alpha",
        "alpha",
        "ctr_old",
        "pub",
        "pub fn alpha() {\n    1\n}",
    );
    let old_beta = version(
        "old_beta",
        "beta",
        "ctr_old",
        "pub",
        "pub fn beta() {\n    2\n}",
    );
    let previous = snapshot(&files, vec![old_alpha.clone(), old_beta.clone()]);
    let relocated = |old: &SymbolVersion, id: &str| {
        let mut new = old.moved("ctr_new");
        new.symbol_id = id.into();
        new.rehash();
        new
    };
    let current = snapshot(
        &files,
        vec![
            old_alpha.deleted(),
            old_beta.deleted(),
            relocated(&old_alpha, "new_alpha"),
            relocated(&old_beta, "new_beta"),
        ],
    );
    let ids = ["old_alpha", "old_beta", "new_alpha", "new_beta"];
    let impact = analyze(&previous, &current, &ids);

    for id in ids {
        assert_eq!(category(&impact, id), Some(ChangeCategory::Move), "{id}");
        assert_eq!(
            move_kind(&impact, id),
            Some(MoveKind::FileRelocated),
            "{id}"
        );
    }
    let alpha = &impact.symbols["new_alpha"];
    assert_eq!(
        alpha
            .move_info
            .as_ref()
            .and_then(|info| info.related_symbol_id.as_deref()),
        Some("old_alpha")
    );
    assert_eq!(alpha.old_signature, None);
    assert_eq!(
        impact.refactors.file_relocations,
        [FileRelocation {
            from_path: "src/old.rs".into(),
            to_path: "src/new.rs".into(),
            symbol_count: 2,
            body_edits: 0,
        }]
    );
    assert_eq!(impact.refactors.pure_move_count, 2);
    assert_eq!(impact.summary.moves_pure, 2);
    assert_eq!(impact.summary.public_api_changed, 0);
    assert_eq!(
        (impact.summary.symbols_added, impact.summary.symbols_removed),
        (2, 2)
    );
}

#[test]
fn file_splits_and_merges_group_cross_file_moves() {
    let files = [
        ("ctr_big", "src/big.rs"),
        ("ctr_x", "src/x.rs"),
        ("ctr_y", "src/y.rs"),
        ("ctr_m1", "src/m1.rs"),
        ("ctr_m2", "src/m2.rs"),
        ("ctr_merged", "src/merged.rs"),
    ];
    let sources = [
        ("s_one", "one", "ctr_big"),
        ("s_two", "two", "ctr_big"),
        ("s_three", "three", "ctr_m1"),
        ("s_four", "four", "ctr_m2"),
    ];
    let targets = [
        ("t_one", "one", "ctr_x"),
        ("t_two", "two", "ctr_y"),
        ("t_three", "three", "ctr_merged"),
        ("t_four", "four", "ctr_merged"),
    ];
    let build = |(id, name, container): &(&str, &str, &str)| {
        version(id, name, container, "pub(crate)", &work_body(name))
    };
    let old: Vec<_> = sources.iter().map(build).collect();
    let mut now: Vec<_> = old.iter().map(SymbolVersion::deleted).collect();
    now.extend(targets.iter().map(build));
    let ids: Vec<&str> = sources
        .iter()
        .chain(&targets)
        .map(|(id, _, _)| *id)
        .collect();
    let impact = analyze(&snapshot(&files, old), &snapshot(&files, now), &ids);

    let target = |to_path: &str| SplitTarget {
        to_path: to_path.into(),
        symbol_count: 1,
        pure_count: 1,
        edited_count: 0,
    };
    assert_eq!(
        impact.refactors.file_splits,
        [FileSplit {
            from_path: "src/big.rs".into(),
            targets: vec![target("src/x.rs"), target("src/y.rs")],
        }]
    );
    let source = |from_path: &str| MergeSource {
        from_path: from_path.into(),
        symbol_count: 1,
        file_removed: true,
    };
    assert_eq!(
        impact.refactors.file_merges,
        [FileMerge {
            to_path: "src/merged.rs".into(),
            sources: vec![source("src/m1.rs"), source("src/m2.rs")],
            pure_count: 2,
            edited_count: 0,
        }]
    );
    assert!(impact.refactors.file_relocations.is_empty());
    assert_eq!(move_kind(&impact, "t_three"), Some(MoveKind::PureMove));
    assert_eq!(impact.refactors.pure_move_count, 4);
}

#[test]
fn renames_report_adapted_and_unchanged_callers() {
    let files = [("ctr_lib", "src/lib.rs")];
    let site =
        |id: &str, body: &str| calling(version(id, id, "ctr_lib", "pub(crate)", body), &["target"]);
    let stale_site = site("stale_site", "fn stale_site() -> u32 {\n    old_name()\n}");
    let previous = snapshot(
        &files,
        vec![
            version(
                "target",
                "old_name",
                "ctr_lib",
                "pub",
                "pub fn old_name() -> u32 {\n    7\n}",
            ),
            site(
                "adapted_site",
                "fn adapted_site() -> u32 {\n    let base = 1;\n    old_name() + base\n}",
            ),
            stale_site.clone(),
        ],
    );
    let current = snapshot(
        &files,
        vec![
            version(
                "target",
                "new_name",
                "ctr_lib",
                "pub",
                "pub fn new_name() -> u32 {\n    7\n}",
            ),
            site(
                "adapted_site",
                "fn adapted_site() -> u32 {\n    let base = 1;\n    new_name() + base\n}",
            ),
            stale_site,
        ],
    );
    let impact = analyze(&previous, &current, &["target", "adapted_site"]);

    let meta = &impact.symbols["target"];
    assert_eq!(meta.category, ChangeCategory::Move);
    assert_eq!(
        meta.move_info.as_ref().map(|info| (
            info.kind,
            info.old_name.as_str(),
            info.new_name.as_str(),
            info.body_changed
        )),
        Some((MoveKind::SymbolRenamed, "old_name", "new_name", false))
    );
    assert_eq!(
        meta.old_signature.as_deref(),
        Some("pub fn old_name() -> u32")
    );
    assert_eq!(
        meta.new_signature.as_deref(),
        Some("pub fn new_name() -> u32")
    );
    assert_eq!(meta.caller_count, 2);
    assert_eq!(
        meta.unchanged_callers,
        [CallerRef {
            symbol_id: "stale_site".into(),
            name: "stale_site".into(),
            path: "src/lib.rs".into(),
        }]
    );
    assert_eq!(meta.adapted_callers.len(), 1);
    let adapted = &meta.adapted_callers[0];
    assert_eq!(adapted.symbol_id, "adapted_site");
    assert_eq!(kinds(&adapted.diff_lines), [Ctx, Ctx, Del, Add, Ctx]);
    assert_eq!(adapted.diff_lines[2].text, "    old_name() + base");
    assert_eq!(adapted.diff_lines[2].highlights, [[4, 12]]);
    assert_eq!(adapted.diff_lines[3].highlights, [[4, 12]]);
    assert_eq!(
        impact.refactors.renames,
        [RenameRecord {
            symbol_id: "target".into(),
            old_name: "old_name".into(),
            new_name: "new_name".into(),
            path: "src/lib.rs".into(),
            adapted_caller_count: 1,
        }]
    );
    assert_eq!(
        (
            impact.summary.callers_adapted,
            impact.summary.callers_unchanged
        ),
        (1, 1)
    );
    assert_eq!(
        category(&impact, "adapted_site"),
        Some(ChangeCategory::Logic)
    );
}

#[test]
fn scope_moves_and_visibility_promotion() {
    let files = [("ctr_lib", "src/lib.rs")];
    let body = "pub(crate) fn method() {\n    run();\n}";
    let method = version("method", "method", "ctr_lib", "pub(crate)", body);
    let body = "pub(crate) fn promoted() {\n    run();\n}";
    let promoted = version("promoted", "promoted", "ctr_lib", "pub(crate)", body);
    let previous = snapshot(&files, vec![method.clone(), promoted]);
    let mut nested = method;
    nested.parent_id = Some("impl_Engine".into());
    nested.rehash();
    let body = "pub fn promoted() {\n    run();\n}";
    let exported = version("promoted", "promoted", "ctr_lib", "pub", body);
    let current = snapshot(&files, vec![nested, exported]);
    let impact = analyze(&previous, &current, &["method", "promoted"]);

    assert_eq!(category(&impact, "method"), Some(ChangeCategory::Move));
    assert_eq!(move_kind(&impact, "method"), Some(MoveKind::ScopeMoved));
    assert!(impact.symbols["method"].entry.is_some());
    assert_eq!(
        category(&impact, "promoted"),
        Some(ChangeCategory::PublicApi)
    );
    assert_eq!(move_kind(&impact, "promoted"), Some(MoveKind::ScopeMoved));
    let record =
        |symbol_id: &str, new_parent: Option<&str>, new_visibility: &str| ScopeMoveRecord {
            symbol_id: symbol_id.into(),
            name: symbol_id.into(),
            path: "src/lib.rs".into(),
            old_parent: None,
            new_parent: new_parent.map(str::to_owned),
            old_visibility: "pub(crate)".into(),
            new_visibility: new_visibility.into(),
        };
    assert_eq!(
        impact.refactors.scope_moves,
        [
            record("method", Some("impl_Engine"), "pub(crate)"),
            record("promoted", None, "pub"),
        ]
    );
    assert_eq!(impact.summary.public_api_changed, 1);
}

#[test]
fn extracted_and_inlined_helpers_link_to_their_caller() {
    let files = [("ctr_lib", "src/lib.rs")];
    let long = "fn big() {\n    let a = 1;\n    let b = 2;\n    let c = a + b;\n    report(c);\n}";
    let short = "fn big() {\n    let c = helper();\n    report(c);\n}";
    let helper = "fn helper() -> u32 {\n    let a = 1;\n    let b = 2;\n    a + b\n}";
    let inline = snapshot(
        &files,
        vec![version("big", "big", "ctr_lib", "pub(crate)", long)],
    );
    let extracted = snapshot(
        &files,
        vec![
            calling(
                version("big", "big", "ctr_lib", "pub(crate)", short),
                &["helper"],
            ),
            version("helper", "helper", "ctr_lib", "pub(crate)", helper),
        ],
    );
    let record = |kind, from: &str, to: &str, net_lines| ExtractionRecord {
        from_symbol: from.into(),
        to_symbol: to.into(),
        from_symbol_id: from.into(),
        to_symbol_id: to.into(),
        kind,
        path: "src/lib.rs".into(),
        net_lines,
    };
    let adapted = |impact: &CommitImpact| -> Vec<String> {
        impact.symbols["helper"]
            .adapted_callers
            .iter()
            .map(|caller| caller.symbol_id.clone())
            .collect()
    };

    let impact = analyze(&inline, &extracted, &["big", "helper"]);
    let info = impact.symbols["helper"].move_info.as_ref();
    assert_eq!(
        info.map(|info| (
            info.kind,
            info.related_symbol_id.as_deref(),
            info.lines_delta
        )),
        Some((MoveKind::ExtractedHelper, Some("big"), -2))
    );
    let expected = record(MoveKind::ExtractedHelper, "big", "helper", 3);
    assert_eq!(impact.refactors.extractions, [expected]);
    assert_eq!(category(&impact, "helper"), Some(ChangeCategory::Logic));
    assert_eq!(adapted(&impact), ["big"]);
    assert_eq!(kinds(&impact.symbols["helper"].diff_lines), [Add; 5]);

    let impact = analyze(&extracted, &inline, &["big", "helper"]);
    let info = impact.symbols["helper"].move_info.as_ref();
    assert_eq!(
        info.map(|info| (
            info.kind,
            info.related_symbol_id.as_deref(),
            info.lines_delta
        )),
        Some((MoveKind::InlinedHelper, Some("big"), 2))
    );
    let expected = record(MoveKind::InlinedHelper, "helper", "big", -3);
    assert_eq!(impact.refactors.extractions, [expected]);
    assert_eq!(adapted(&impact), ["big"]);
    assert_eq!(kinds(&impact.symbols["helper"].diff_lines), [Del; 5]);
}

#[test]
fn reorders_doc_edits_and_imports_are_chores() {
    let files = [("ctr_lib", "src/lib.rs")];
    let ranked = version(
        "ranked",
        "ranked",
        "ctr_lib",
        "pub(crate)",
        "fn ranked() {}",
    );
    let body = "fn documented() {\n    run();\n}";
    let documented = version("documented", "documented", "ctr_lib", "pub(crate)", body);
    let mut import = version(
        "imports",
        "use std::fmt",
        "ctr_lib",
        "private",
        "use std::fmt;",
    );
    import.kind = "use".into();
    import.rehash();
    let previous = snapshot(&files, vec![ranked.clone(), documented, import.clone()]);
    let mut reranked = ranked;
    reranked.order_rank = 5;
    reranked.rehash();
    let body = "/// Runs it.\nfn documented() {\n    // Why: it matters.\n    run();\n}";
    let redocumented = version("documented", "documented", "ctr_lib", "pub(crate)", body);
    let mut reimport = import;
    reimport.body = "use std::fmt::{self, Write};".into();
    reimport.rehash();
    let current = snapshot(&files, vec![reranked, redocumented, reimport]);
    let impact = analyze(&previous, &current, &["ranked", "documented", "imports"]);

    for id in ["ranked", "documented", "imports"] {
        assert_eq!(category(&impact, id), Some(ChangeCategory::Chore), "{id}");
    }
    assert_eq!(move_kind(&impact, "ranked"), Some(MoveKind::Reordered));
    assert!(impact.symbols["ranked"].diff_lines.is_empty());
    assert!(impact.symbols["ranked"].entry.is_some());
    assert_eq!(
        kinds(&impact.symbols["documented"].diff_lines),
        [Add, Ctx, Add, Ctx, Ctx]
    );
    assert_eq!(impact.refactors.reordered_count, 1);
    assert_eq!(impact.summary.chores_changed, 3);
}

fn store_fixture_impact() -> Result<CommitImpact, sace_engine::StoreError> {
    let mut store = SqliteStore::open_in_memory(4)?;
    let old_api = symbol("api", "fn api()", &[]);
    let old_test = symbol("test_logic", "fn test_logic()", &[]);
    let removed = symbol("removed", "fn removed()", &[]);
    let mut previous = Snapshot::default();
    for version in [old_api, old_test.clone(), removed.clone()] {
        previous.symbols.insert(version.symbol_id.clone(), version);
    }
    let previous_id = store.put_snapshot(previous)?;
    let parent = store.put_commit(Commit::new(
        vec![],
        previous_id,
        "fixture",
        0,
        BTreeSet::new(),
    ))?;

    let mut changed_test = old_test;
    changed_test.body = "fn test_logic() { assert!(true); }".into();
    changed_test.rehash();
    let mut current = Snapshot::default();
    for version in [
        symbol("api", "fn api(input: u32)", &["api"]),
        changed_test,
        removed.deleted(),
        symbol("added", "fn added()", &[]),
        symbol("dead_caller", "fn dead_caller()", &["api"]).deleted(),
    ] {
        current.symbols.insert(version.symbol_id.clone(), version);
    }
    for index in 0..10 {
        let id = format!("caller_{index}");
        let caller = symbol(&id, "fn caller()", &["api", "test_logic", "removed"]);
        current.symbols.insert(id, caller);
    }

    let changed = ["api", "test_logic", "removed", "added", "api"].map(str::to_owned);
    let commit = Commit::new(
        vec![parent],
        store.put_snapshot(current)?,
        "fixture",
        1,
        changed.iter().cloned().collect(),
    );
    Ok(analyze_commit_impact(&store, &commit, &changed))
}

#[test]
fn analyzes_contract_changes_and_counts_unique_live_callers() -> Result<(), sace_engine::StoreError>
{
    let impact = store_fixture_impact()?;
    let (summary, impacts) = (&impact.summary, &impact.symbols);

    assert_eq!(summary.contracts_changed, 3);
    assert_eq!(summary.callers_impacted, 10);
    assert_eq!(summary.symbols_added, 1);
    assert_eq!(summary.symbols_modified, 2);
    assert_eq!(summary.symbols_removed, 1);

    let api = &impacts["api"];
    assert_eq!(api.category, ChangeCategory::PublicApi);
    assert_eq!(api.old_signature.as_deref(), Some("fn api()"));
    assert_eq!(api.new_signature.as_deref(), Some("fn api(input: u32)"));
    assert_eq!(api.caller_count, 10);
    assert_eq!(
        api.callers,
        [
            "caller_0", "caller_1", "caller_2", "caller_3", "caller_4", "caller_5", "caller_6",
            "caller_7",
        ]
    );
    let test_logic = &impacts["test_logic"];
    assert_eq!(test_logic.category, ChangeCategory::Test);
    assert_eq!(test_logic.old_signature, None);
    assert_eq!(test_logic.new_signature, None);
    assert_eq!(test_logic.caller_count, 10);
    assert_eq!(impacts["removed"].new_signature, None);
    assert_eq!(impacts["removed"].caller_count, 10);
    assert_eq!(impacts["added"].old_signature, None);
    Ok(())
}

#[test]
fn store_commit_reports_taxonomy_caller_matrix_and_body_diffs()
-> Result<(), sace_engine::StoreError> {
    let impact = store_fixture_impact()?;
    let summary = &impact.summary;
    assert_eq!(summary.public_api_changed, 3);
    assert_eq!(summary.tests_changed, 1);
    assert_eq!(summary.internal_contracts_changed, 0);
    assert_eq!(summary.callers_adapted, 0);
    assert_eq!(summary.callers_unchanged, 10);
    assert_eq!((summary.moves_pure, summary.moves_edited), (0, 0));

    let api = &impact.symbols["api"];
    assert_eq!(api.visibility, "pub");
    assert_eq!(api.unchanged_callers.len(), 10);
    assert!(api.adapted_callers.is_empty());
    assert_eq!(api.move_info, None);
    assert_eq!(kinds(&api.diff_lines), [Del, Add]);
    assert_eq!(api.diff_lines[1].text, "fn api(input: u32) {}");
    let removed = &impact.symbols["removed"];
    assert_eq!(removed.category, ChangeCategory::PublicApi);
    assert_eq!(kinds(&removed.diff_lines), [Del]);
    let added = &impact.symbols["added"];
    assert_eq!(added.category, ChangeCategory::PublicApi);
    assert_eq!(added.new_signature, None);
    assert_eq!(kinds(&added.diff_lines), [Add]);
    assert_eq!(impact.refactors.pure_move_count, 0);
    Ok(())
}

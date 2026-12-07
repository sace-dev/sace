use super::compiler::{
    ToolOutput, collect_compiler_diagnostics, collect_lint_diagnostics, compiler_config,
    parse_compiler_diagnostic, select_checker,
};
use super::{
    CheckContext, ValidationOverlay, ValidationSource, ValidationWorkspace, auxiliary_files,
    compiler_byte, in_place_request, map_compiler_diagnostic, map_diagnostic, safe_relative_path,
    syntax_diagnostics,
};
use crate::Checker;
use crate::lsp::LspPool;
use sace_engine::adapter::matches_validation_auxiliary_file;
use sace_model::SymbolMapEntry;
use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::process::ExitStatus;

fn status(code: i32) -> ExitStatus {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        ExitStatus::from_raw(code << 8)
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::ExitStatusExt;
        ExitStatus::from_raw(u32::try_from(code).unwrap())
    }
}

/// #247: the wrapper lives in the project's directory, so `types` / `@types` and the
/// project's relative paths resolve from there, and targets are relative to it.
#[test]
fn the_validation_config_is_rooted_in_the_project_directory() {
    let (wrapper, config) = compiler_config(
        Some("frontend/libs/app/tsconfig.json"),
        &["frontend/libs/app/src/App.tsx", "frontend/shared/util.ts"],
    );
    assert_eq!(wrapper, "frontend/libs/app/.sace-validate.tsconfig.json");
    assert_eq!(config["extends"], "./tsconfig.json");
    assert_eq!(
        config["files"],
        serde_json::json!(["./src/App.tsx", "../../../frontend/shared/util.ts"])
    );
    assert!(config["compilerOptions"].get("jsx").is_none());

    let (wrapper, config) = compiler_config(Some("tsconfig.json"), &["src/a.ts"]);
    assert_eq!(wrapper, ".sace-validate.tsconfig.json");
    assert_eq!(config["extends"], "./tsconfig.json");
    assert_eq!(config["files"], serde_json::json!(["./src/a.ts"]));

    let (wrapper, config) = compiler_config(None, &["src/a.ts"]);
    assert_eq!(wrapper, ".sace-validate.tsconfig.json");
    assert!(config.get("extends").is_none());
    assert_eq!(config["compilerOptions"]["jsx"], "react-jsx");
}

#[test]
fn maps_utf16_columns_to_the_exact_body_and_line() {
    let text = "// header\r\nexport function first() {\r\n    return '🦀';\r\n}\r\nexport const second = '🦀' + nope;\n";
    let start = text.find("export function").unwrap();
    let second = text.find("export const").unwrap();
    let checked = String::from("first");
    let file = ValidationSource {
        text: text.to_owned(),
        map: vec![
            SymbolMapEntry {
                start_byte: start,
                end_byte: second,
                symbol_id: Some(checked.clone()),
                line_offset: 1,
            },
            SymbolMapEntry {
                start_byte: second,
                end_byte: text.len(),
                symbol_id: Some("second".to_owned()),
                line_offset: 1,
            },
        ],
        checked: Some(checked.clone()),
        roots: BTreeSet::new(),
        checkout: false,
    };
    let ids = BTreeSet::from([checked.clone()]);
    assert!(compiler_byte(text, 3, 14).is_none());
    let byte = compiler_byte(text, 3, 13).unwrap();
    let diagnostic = map_diagnostic(&file, byte, "error".into(), &ids, &checked, false).unwrap();
    assert_eq!(
        (diagnostic.symbol_id.as_str(), diagnostic.line),
        ("first", 2)
    );
    let column = text[second..text.find("nope").unwrap()]
        .encode_utf16()
        .count()
        + 1;
    let byte = compiler_byte(text, 5, column).unwrap();
    assert_eq!(&text[byte..byte + 4], "nope");
    assert!(map_diagnostic(&file, byte, "error".into(), &ids, &checked, false).is_none());
}

/// #247: a finding inside an unchecked module-level import (`__import_N`) is reported on
/// the file's checked symbol whatever its code; a finding inside an unchecked sibling
/// declaration is ignored whatever its code (attribution by span, not by error code).
#[test]
fn findings_in_unchecked_imports_belong_to_the_file_and_siblings_stay_ignored() {
    let text = "import { helper } from './missing';\nexport function run() {\n    return helper();\n}\nexport function sibling(): number {\n    return 'x';\n}\n";
    let run = text.find("export function run").unwrap();
    let sibling = text.find("export function sibling").unwrap();
    let entry = |start, end, id: &str| SymbolMapEntry {
        start_byte: start,
        end_byte: end,
        symbol_id: Some(id.to_owned()),
        line_offset: 1,
    };
    let checked = String::from("run");
    let file = ValidationSource {
        text: text.to_owned(),
        map: vec![
            entry(0, run, "__import_0"),
            entry(run, sibling, "run"),
            entry(sibling, text.len(), "sibling"),
        ],
        checked: Some(checked.clone()),
        roots: BTreeSet::from(["__import_0".to_owned()]),
        checkout: false,
    };
    let overlay = ValidationOverlay::default();
    let to_check = BTreeSet::from([checked.clone()]);
    let context = CheckContext {
        overlay: &overlay,
        to_check: &to_check,
        fallback: &checked,
        check_all: false,
    };
    let missing = "TS2307: Cannot find module './missing'.".to_owned();
    let surfaced = map_compiler_diagnostic(&file, 23, missing, &context).unwrap();
    assert_eq!(surfaced.symbol_id, checked);
    assert_eq!(
        surfaced.message,
        "module import: TS2307: Cannot find module './missing'."
    );
    // Codes outside any fixed list surface too: the span, not the code, decides.
    for message in [
        "TS2503: Cannot find namespace 'JSX'.",
        "TS2503: Cannot find namespace 'Api'.",
        "TS1192: Module './missing' has no default export.",
        "TS2305: Module './missing' has no exported member 'helper'.",
    ] {
        let surfaced = map_compiler_diagnostic(&file, 9, message.to_owned(), &context);
        assert_eq!(
            surfaced.map(|d| d.symbol_id),
            Some(checked.clone()),
            "{message}"
        );
    }
    let byte = text.find("'x'").unwrap();
    let ordinary = "TS2322: Type 'string' is not assignable.".to_owned();
    assert!(map_compiler_diagnostic(&file, byte, ordinary, &context).is_none());
    let unresolved = "TS2307: Cannot find module 'y'.".to_owned();
    assert!(
        map_compiler_diagnostic(&file, byte, unresolved, &context).is_none(),
        "a resolution failure inside an unchecked sibling is that sibling's"
    );
    // A file whose imports are checked themselves reports on the import, not the root.
    let import_checked = BTreeSet::from(["__import_0".to_owned()]);
    let context = CheckContext {
        to_check: &import_checked,
        ..context
    };
    let missing = "TS2307: Cannot find module './missing'.".to_owned();
    let direct = map_compiler_diagnostic(&file, 23, missing, &context).unwrap();
    assert_eq!(
        (direct.symbol_id.as_str(), direct.message.as_str()),
        ("__import_0", "TS2307: Cannot find module './missing'.")
    );
}

#[test]
fn the_syntax_gate_rejects_unterminated_tsx_and_hostile_projection_paths() {
    let symbol = String::from("broken");
    let checked = BTreeSet::from([symbol.clone()]);
    let text = "export const Broken = <div>{";
    let file = ValidationSource {
        text: text.to_owned(),
        map: vec![SymbolMapEntry {
            start_byte: 0,
            end_byte: text.len(),
            symbol_id: Some(symbol.clone()),
            line_offset: 1,
        }],
        checked: Some(symbol.clone()),
        roots: BTreeSet::new(),
        checkout: false,
    };
    let mut diagnostics = Vec::new();
    syntax_diagnostics(
        "src/broken.tsx",
        &file,
        &checked,
        &symbol,
        false,
        &mut diagnostics,
    );
    assert!(!diagnostics.is_empty());
    assert_eq!(
        (diagnostics[0].symbol_id.as_str(), diagnostics[0].line),
        ("broken", 1)
    );
    for path in [
        "../escape.ts",
        "/tmp/escape.ts",
        "src/../escape.ts",
        "C:/escape.ts",
        "a\\evil.ts",
        "a\nb.ts",
        "node_modules/escape.ts",
    ] {
        assert!(!safe_relative_path(Path::new(path)), "accepted {path:?}");
    }
}

#[test]
fn auxiliary_patterns_match_only_on_component_boundaries() {
    let patterns = auxiliary_files(None);
    for path in [
        "package.json",
        "frontend/jsconfig.json",
        "frontend/tsconfig.json",
        "config/tsconfig.build.json",
    ] {
        assert!(
            matches_validation_auxiliary_file(path, &patterns),
            "missed {path}"
        );
    }
    for path in [
        "frontend/nottsconfig.json",
        "tsconfig.foo/bar.json",
        "package.json.bak",
    ] {
        assert!(
            !matches_validation_auxiliary_file(path, &patterns),
            "matched {path}"
        );
    }
}

/// Removes a fixture checkout when the test ends, even on a failed assertion.
struct Checkout(std::path::PathBuf);

impl Drop for Checkout {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// #258: the in-place `tsgo --lsp` check runs the project's `tsgo` even though the
/// project also installs `tsc` (nearly every real repository does); `checker = "tsc"`
/// opts out; a deleted source still on disk falls back to the scratch tree (the server
/// would read it from disk), and one gone from disk is only reported as a watched-file
/// deletion, never overlaid as a fake empty document.
#[test]
fn in_place_check_prefers_tsgo_over_a_project_tsc_and_never_fakes_deletions() {
    let checkout = Checkout(std::env::temp_dir().join(format!(
        "sace-ts-in-place-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    )));
    let root = &checkout.0;
    let _ = std::fs::remove_dir_all(root);
    let bin = root.join("node_modules/.bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    for tool in ["tsgo", "tsc", "tsgo.cmd", "tsc.cmd"] {
        std::fs::write(bin.join(tool), "").unwrap();
    }
    let config = r#"{"include":["src"]}"#;
    std::fs::write(root.join("tsconfig.json"), config).unwrap();
    let text = "export const a = 1;
";
    std::fs::write(root.join("src/a.ts"), text).unwrap();
    let mut overlay = ValidationOverlay::default();
    overlay
        .configs
        .insert("tsconfig.json".to_owned(), config.to_owned());
    overlay.known_configs.insert("tsconfig.json".to_owned());
    overlay.sources.insert(
        "src/a.ts".to_owned(),
        ValidationSource {
            text: text.to_owned(),
            ..ValidationSource::default()
        },
    );
    overlay.deleted.insert("src/gone.ts".to_owned());
    let workspace = |checker| ValidationWorkspace {
        repo_root: Some(root),
        project: None,
        checker,
    };
    let targets = ["src/a.ts"];
    let canonical = sace_host::canonical_plain(root).unwrap();
    for checker in [Checker::Auto, Checker::Tsgo] {
        let request =
            in_place_request(&LspPool::default(), &workspace(checker), &overlay, &targets)
                .expect("tsgo is installed in the project");
        let tool = request.executable.file_name().unwrap().to_string_lossy();
        assert!(tool.starts_with("tsgo"), "{checker:?} ran {tool}");
        assert!(request.executable.starts_with(&canonical));
        assert!(
            request.open.iter().all(|(_, text)| !text.is_empty()),
            "no deleted file is overlaid as an empty document"
        );
        assert!(request.watched.contains(&canonical.join("src/gone.ts")));
    }
    assert!(
        in_place_request(
            &LspPool::default(),
            &workspace(Checker::Tsc),
            &overlay,
            &targets
        )
        .is_none(),
        "checker = \"tsc\" never starts tsgo"
    );
    std::fs::write(
        root.join("src/gone.ts"),
        "export const gone = 1;
",
    )
    .unwrap();
    assert!(
        in_place_request(
            &LspPool::default(),
            &workspace(Checker::Auto),
            &overlay,
            &targets
        )
        .is_none(),
        "a deleted source still on disk is checked in the scratch tree"
    );
    std::fs::remove_file(root.join("src/gone.ts")).unwrap();
    overlay.sources.insert(
        "src/new_dir/moved.ts".to_owned(),
        ValidationSource {
            text: "export const moved = 1;
"
            .to_owned(),
            ..ValidationSource::default()
        },
    );
    assert!(
        in_place_request(
            &LspPool::default(),
            &workspace(Checker::Auto),
            &overlay,
            &targets
        )
        .is_none(),
        "a virtual source whose parent directory is absent from disk must fall back to the scratch tree"
    );
}

#[test]
fn checker_selection_falls_back_only_when_tsgo_is_missing() {
    let mut invoked = Vec::new();
    let result = select_checker(Checker::Auto.tools(), |tool| {
        invoked.push(tool.to_owned());
        if tool == "tsgo" {
            Err(io::ErrorKind::NotFound.into())
        } else {
            Ok(ToolOutput {
                status: status(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    });
    assert!(result.unwrap().status.success());
    assert_eq!(invoked, ["tsgo", "tsc"]);
    let unavailable = select_checker(Checker::Auto.tools(), |_| {
        Err(io::ErrorKind::NotFound.into())
    })
    .unwrap_err();
    assert!(
        unavailable.contains("none of tsgo, tsc is installed"),
        "{unavailable}"
    );
    // An explicit checker never falls back to the other compiler.
    let mut invoked = Vec::new();
    let pinned = select_checker(Checker::Tsc.tools(), |tool| {
        invoked.push(tool.to_owned());
        Err(io::ErrorKind::NotFound.into())
    })
    .unwrap_err();
    assert_eq!(invoked, ["tsc"]);
    assert!(pinned.contains("none of tsc is installed"), "{pinned}");
    let mut invoked = Vec::new();
    let _ = select_checker(Checker::Tsgo.tools(), |tool| {
        invoked.push(tool.to_owned());
        Err(io::ErrorKind::NotFound.into())
    });
    assert_eq!(invoked, ["tsgo"]);
    let crashed = select_checker(Checker::Auto.tools(), |tool| {
        assert_eq!(tool, "tsgo");
        Ok(ToolOutput {
            status: status(2),
            stdout: String::new(),
            stderr: "panic: compiler crash".into(),
        })
    })
    .unwrap();
    assert!(!crashed.status.success());
    assert!(
        collect_compiler_diagnostics(
            &crashed,
            Path::new("."),
            &CheckContext {
                overlay: &ValidationOverlay::default(),
                to_check: &BTreeSet::new(),
                fallback: &"checked".to_owned(),
                check_all: false,
            },
            "probe.ts",
            &mut Vec::new(),
        )
        .unwrap_err()
        .contains("compiler crash")
    );
}

#[test]
fn compiler_parser_accepts_parentheses_in_paths_and_rejects_unrecognized_output() {
    let diagnostic =
        parse_compiler_diagnostic("src/(main).ts(2,14): error TS2322: Type mismatch.").unwrap();
    assert_eq!(diagnostic.location, Some(("src/(main).ts", 2, 14)));
    assert_eq!(diagnostic.code, "2322");
    assert!(parse_compiler_diagnostic("abort without a diagnostic").is_none());
}

#[test]
fn oxlint_uses_its_byte_span_for_symbol_mapping() {
    let symbol = String::from("linted");
    let text = "// 🦀\nexport function run() {\n  debugger;\n}\n";
    let start = text.find("export").unwrap();
    let offset = text.find("debugger").unwrap();
    let mut overlay = ValidationOverlay::default();
    overlay.sources.insert(
        "src/run.ts".to_owned(),
        ValidationSource {
            text: text.to_owned(),
            map: vec![SymbolMapEntry {
                start_byte: start,
                end_byte: text.len(),
                symbol_id: Some(symbol.clone()),
                line_offset: 1,
            }],
            checked: Some(symbol.clone()),
            roots: BTreeSet::new(),
            checkout: false,
        },
    );
    let output = ToolOutput {
        status: status(1),
        stdout: serde_json::json!({"diagnostics": [{
            "filename": "src/run.ts",
            "message": "debugger is not allowed",
            "code": "eslint(no-debugger)",
            "labels": [{"span":{"offset": offset}}]
        }]})
        .to_string(),
        stderr: String::new(),
    };
    let mut diagnostics = Vec::new();
    collect_lint_diagnostics(
        &output,
        Path::new("."),
        &overlay.sources,
        &BTreeSet::from([symbol.clone()]),
        &symbol,
        false,
        &mut diagnostics,
    )
    .unwrap();
    assert_eq!(
        (diagnostics[0].symbol_id.as_str(), diagnostics[0].line),
        ("linted", 2)
    );
}

#[test]
fn dependency_import_and_unattributed_diagnostics_surface_on_fallback() {
    let text = "import { missing } from \"./nope\";\nexport const dep = missing;\n";
    let export_at = text.find("export const").unwrap();
    let dep_file = ValidationSource {
        text: text.to_owned(),
        map: vec![
            SymbolMapEntry {
                start_byte: 0,
                end_byte: export_at,
                symbol_id: Some("__import_0".to_owned()),
                line_offset: 1,
            },
            SymbolMapEntry {
                start_byte: export_at,
                end_byte: text.len(),
                symbol_id: Some("dep".to_owned()),
                line_offset: 1,
            },
        ],
        checked: None,
        roots: BTreeSet::from(["__import_0".to_owned()]),
        checkout: false,
    };
    let fallback = String::from("caller");
    let overlay = ValidationOverlay::default();
    let to_check = BTreeSet::from([fallback.clone()]);
    let context = CheckContext {
        overlay: &overlay,
        to_check: &to_check,
        fallback: &fallback,
        check_all: false,
    };
    let diag = map_compiler_diagnostic(
        &dep_file,
        10,
        "TS2307: Cannot find module './nope'.".to_owned(),
        &context,
    )
    .expect("dependency import root diagnostic must surface on fallback");
    assert_eq!(diag.symbol_id, fallback);
    assert!(diag.message.starts_with("module import: TS2307:"));

    // Unattributed gap in a dependency file also surfaces on fallback.
    let gap_file = ValidationSource {
        text: "/// <reference types=\"missing\" />\n".to_owned(),
        map: vec![SymbolMapEntry {
            start_byte: 0,
            end_byte: 34,
            symbol_id: None,
            line_offset: 1,
        }],
        checked: None,
        roots: BTreeSet::new(),
        checkout: false,
    };
    let gap_diag = map_compiler_diagnostic(
        &gap_file,
        4,
        "TS2688: Cannot find type definition file.".to_owned(),
        &context,
    )
    .expect("unattributed file-level diagnostic must surface on fallback");
    assert_eq!(gap_diag.symbol_id, fallback);
    assert!(gap_diag.message.contains("TS2688"));

    // Unchecked sibling declaration stays ignored.
    assert!(
        map_compiler_diagnostic(
            &dep_file,
            export_at + 1,
            "TS2322: Type mismatch.".to_owned(),
            &context,
        )
        .is_none()
    );
}

#[test]
fn in_place_check_falls_back_when_untracked_ts_source_sits_on_disk() {
    let checkout = Checkout(std::env::temp_dir().join(format!(
        "sace-ts-untracked-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    )));
    let root = &checkout.0;
    let _ = std::fs::remove_dir_all(root);
    let bin = root.join("node_modules/.bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    for tool in ["tsgo", "tsgo.cmd"] {
        std::fs::write(bin.join(tool), "").unwrap();
    }
    let config = r#"{"include":["src"]}"#;
    std::fs::write(root.join("tsconfig.json"), config).unwrap();
    let text = "export const a = 1;
";
    std::fs::write(root.join("src/a.ts"), text).unwrap();
    // Ambient declaration file stays allowed in-place.
    std::fs::write(
        root.join("src/env.d.ts"),
        "declare const ENV: string;
",
    )
    .unwrap();

    let mut overlay = ValidationOverlay::default();
    overlay
        .configs
        .insert("tsconfig.json".to_owned(), config.to_owned());
    overlay.known_configs.insert("tsconfig.json".to_owned());
    overlay.sources.insert(
        "src/a.ts".to_owned(),
        ValidationSource {
            text: text.to_owned(),
            ..ValidationSource::default()
        },
    );
    let workspace = ValidationWorkspace {
        repo_root: Some(root),
        project: None,
        checker: Checker::Auto,
    };
    let targets = ["src/a.ts"];
    assert!(
        in_place_request(&LspPool::default(), &workspace, &overlay, &targets).is_some(),
        "ambient .d.ts file must not disable in-place tsgo"
    );

    // Adding an untracked broken .ts source forces the isolated scratch tree.
    std::fs::write(
        root.join("src/untracked_broken.ts"),
        "export const x = {{{;
",
    )
    .unwrap();
    assert!(
        in_place_request(&LspPool::default(), &workspace, &overlay, &targets).is_none(),
        "untracked .ts file on disk must force scratch fallback"
    );
}

mod scale_tests {
    use super::super::{
        BTreeMap, BTreeSet, LanguageAdapter, Snapshot, ValidationHints, auxiliary_files,
        collect_delta_overlay, validation_containers,
    };

    fn large_validation_snapshot() -> Snapshot {
        use sace_model::{Container, Contract, SymbolVersion};

        let language = "typescript";
        let mut snapshot = Snapshot::default();
        for file in 0..5_000 {
            let container_id = format!("container_{file:04}");
            let path = format!("src/file_{file:04}.ts");
            let mut container = Container::new(&container_id, language, "file", &path, false);
            for index in 0..10 {
                let symbol_id = format!("symbol_{file:04}_{index}");
                let symbol = SymbolVersion {
                    symbol_id: symbol_id.clone(),
                    alive: true,
                    language: language.into(),
                    kind: if index == 0 { "import" } else { "function" }.into(),
                    display_name: symbol_id.clone(),
                    namespace: "value".into(),
                    container_id: container_id.clone(),
                    parent_id: None,
                    visibility: "public".into(),
                    body: String::new(),
                    doc: String::new(),
                    contract: Contract::new(language, ""),
                    refs: BTreeSet::new(),
                    order_rank: index,
                    body_hash: String::new(),
                    version_hash: String::new(),
                    body_commit: String::new(),
                    meta_commit: String::new(),
                    last_commit: String::new(),
                    sym_ver: 0,
                    source_line: None,
                };
                container.members.push(symbol_id.clone());
                snapshot.symbols.insert(symbol_id, symbol);
            }
            snapshot.containers.insert(container_id, container);
        }
        snapshot
    }

    #[test]
    fn validation_overlay_scales_to_fifty_thousand_symbols() {
        use std::time::{Duration, Instant};

        let language = "typescript";
        let snapshot = large_validation_snapshot();
        let auxiliary = vec!["tsconfig.json".into()];
        #[expect(
            clippy::disallowed_methods,
            reason = "the scale regression measures wall-clock time in the test harness"
        )]
        let start = Instant::now();
        let overlay = validation_containers(&snapshot, language, &auxiliary);
        let roots: usize = overlay
            .sources
            .iter()
            .map(|entry| entry.root_ids(|symbol| symbol.kind == "import").len())
            .sum();
        let elapsed = start.elapsed();
        eprintln!("{language} overlay: {elapsed:?}");
        assert_eq!(overlay.sources.len(), 5_000);
        assert_eq!(roots, 5_000);
        assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    }

    #[test]
    fn hinted_validation_projects_one_of_five_thousand_containers() {
        use std::time::{Duration, Instant};

        let mut snapshot = large_validation_snapshot();
        let target = "symbol_0000_1".to_string();
        snapshot.symbols.get_mut(&target).unwrap().body = "export const broken = ;".into();
        let changed = BTreeSet::from(["container_0000".to_string()]);
        let checked = BTreeMap::from([("container_0000", &target)]);
        let root = sace_host::ScratchDir::new("sace-ts-scale").unwrap();
        let adapter = crate::TsAdapter::with_repo_root(root.path().to_path_buf());
        let auxiliary = auxiliary_files(None);

        #[expect(
            clippy::disallowed_methods,
            reason = "the scale regression measures collection and projection time"
        )]
        let start = Instant::now();
        let overlay = collect_delta_overlay(&adapter, &snapshot, &checked, &changed, &auxiliary)
            .expect("clean checkout delta");
        let elapsed = start.elapsed();
        eprintln!("delta overlay collection and projection: {elapsed:?}");
        assert_eq!(
            overlay.sources.keys().collect::<Vec<_>>(),
            ["src/file_0000.ts"]
        );
        assert!(overlay.unchanged_sources.is_empty());
        assert!(elapsed < Duration::from_millis(100), "{elapsed:?}");

        let diagnostics = adapter
            .validate_scoped_with_hints(
                &snapshot,
                &BTreeSet::from([target.clone()]),
                ValidationHints {
                    base_matches_checkout: true,
                    changed_containers: Some(changed),
                    ..ValidationHints::default()
                },
            )
            .expect_err("the edited declaration still receives syntax diagnostics");
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.symbol_id == target)
        );
    }
}

#[test]
fn discover_ts7_lsp_prefers_tsc_native_and_caches_tsc_probe_by_mtime() {
    let checkout = Checkout(std::env::temp_dir().join(format!(
        "sace-ts-tsc-native-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    )));
    let root = &checkout.0;
    let _ = std::fs::remove_dir_all(root);
    let native_bin = root.join("node_modules/tsc-native/bin");
    let local_bin = root.join("node_modules/.bin");
    std::fs::create_dir_all(&native_bin).unwrap();
    std::fs::create_dir_all(&local_bin).unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("tsconfig.json"), r#"{"include":["src"]}"#).unwrap();
    std::fs::write(root.join("src/a.ts"), "export const a = 1;\n").unwrap();
    let tsc_native = native_bin.join("tsc");
    std::fs::write(&tsc_native, "").unwrap();
    std::fs::write(local_bin.join("tsc"), "").unwrap();

    let mut overlay = ValidationOverlay::default();
    overlay
        .configs
        .insert("tsconfig.json".into(), r#"{"include":["src"]}"#.into());
    overlay.known_configs.insert("tsconfig.json".into());
    overlay.sources.insert(
        "src/a.ts".into(),
        ValidationSource {
            text: "export const a = 1;\n".into(),
            ..ValidationSource::default()
        },
    );
    let workspace = ValidationWorkspace {
        repo_root: Some(root),
        project: None,
        checker: Checker::Auto,
    };
    let request = in_place_request(&LspPool::default(), &workspace, &overlay, &["src/a.ts"])
        .expect("tsc-native should be selected ahead of PATH or TS 5/6 tsc");
    assert!(
        request
            .executable
            .ends_with("node_modules/tsc-native/bin/tsc")
    );

    // Without tsgo or tsc-native, a non-TS7 `node_modules/.bin/tsc` is rejected (falling back
    // only to a real `tsgo` on PATH if present) and probe results are cached by `(path, mtime)`.
    std::fs::remove_file(&tsc_native).unwrap();
    let pool = LspPool::default();
    let path_tsgo = sace_host::resolve_program("tsgo", None);
    match in_place_request(&pool, &workspace, &overlay, &["src/a.ts"]) {
        None => assert!(path_tsgo.is_none()),
        Some(fallback) => {
            assert_ne!(fallback.executable, local_bin.join("tsc"));
            assert_eq!(Some(fallback.executable), path_tsgo);
        }
    }

    let probe_pool = LspPool::default();
    let fake_tsc = local_bin.join("tsc");
    let mut probe_calls = 0usize;
    assert!(!probe_pool.cached_capability(&fake_tsc, |_| {
        probe_calls += 1;
        false
    }));
    assert!(!probe_pool.cached_capability(&fake_tsc, |_| {
        probe_calls += 1;
        true
    }));
    assert_eq!(probe_calls, 1, "same `(path, mtime)` must hit cache");
}

#[test]
fn project_package_bin_windows_prefers_pathext_and_stops_at_root() {
    let checkout = Checkout(std::env::temp_dir().join(format!(
        "sace-ts-pkg-bin-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    )));
    let parent = &checkout.0;
    let _ = std::fs::remove_dir_all(parent);
    let repo = parent.join("repo");
    let nested = repo.join("apps/web");
    let outside_bin = parent.join("node_modules/tsc-native/bin");
    let repo_bin = repo.join("node_modules/tsc-native/bin");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir_all(&outside_bin).unwrap();
    std::fs::create_dir_all(&repo_bin).unwrap();
    std::fs::write(outside_bin.join("tsc"), "").unwrap();
    let bare = repo_bin.join("tsc");
    let cmd = repo_bin.join("tsc.cmd");
    std::fs::write(&bare, "#!/bin/sh\n").unwrap();
    std::fs::write(&cmd, "@echo off\r\n").unwrap();

    let bins = sace_host::ProjectBins {
        start: &nested,
        root: &repo,
    };
    let win = super::compiler::project_package_bin_for_platform(
        bins,
        "node_modules/tsc-native/bin/tsc",
        true,
    )
    .expect("windows finds tsc.cmd");
    assert!(win.ends_with("tsc.cmd"), "expected tsc.cmd, got {win:?}");

    let unix = super::compiler::project_package_bin_for_platform(
        bins,
        "node_modules/tsc-native/bin/tsc",
        false,
    )
    .expect("unix finds bare tsc");
    assert!(unix.ends_with("tsc"), "expected bare tsc, got {unix:?}");

    // Starting outside `bins.root` must not walk upward into parent directories.
    let escaped_bins = sace_host::ProjectBins {
        start: parent,
        root: &repo,
    };
    assert!(
        super::compiler::project_package_bin_for_platform(
            escaped_bins,
            "node_modules/tsc-native/bin/tsc",
            false,
        )
        .is_none()
    );
}

#[test]
fn resolve_ts_definition_on_main_rejects_traversal_abs_and_symlink_escape() {
    let checkout = Checkout(std::env::temp_dir().join(format!(
        "sace-ts-def-sec-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    )));
    let base = &checkout.0;
    let _ = std::fs::remove_dir_all(base);
    let repo = base.join("repo");
    let outside = base.join("outside.ts");
    let src = repo.join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(&outside, "export const secret = 1;\n").unwrap();
    let outside_bin = base.join("node_modules/tsc-native/bin");
    std::fs::create_dir_all(&outside_bin).unwrap();
    std::fs::write(outside_bin.join("tsc"), "#!/bin/sh\nexit 0\n").unwrap();

    #[cfg(unix)]
    sace_host::link_any(&outside, &src.join("escape.ts")).unwrap();

    let adapter = crate::TsAdapter::with_repo_root(repo.clone());
    assert!(
        adapter
            .resolve_ts_definition_on_main("../outside.ts", 1, 0)
            .is_none()
    );
    assert!(
        adapter
            .resolve_ts_definition_on_main(&outside.display().to_string(), 1, 0)
            .is_none()
    );
    #[cfg(unix)]
    assert!(
        adapter
            .resolve_ts_definition_on_main("src/escape.ts", 1, 0)
            .is_none()
    );
}

/// A moved file leaves the in-place check for the scratch tree. Modules reached only through
/// `tsconfig` `paths` are not in the dependency-closure snapshot, so the tree must take them
/// from the checkout (109 false TS2307 on a two-file move), while the moved-from file and
/// untracked sources stay out of it.
#[cfg(unix)]
#[test]
fn a_moved_file_resolves_path_aliases_without_resurrecting_its_old_copy() {
    use sace_engine::LanguageAdapter;
    use std::os::unix::fs::PermissionsExt;
    let checkout = Checkout(std::env::temp_dir().join(format!(
        "sace-ts-backfill-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    )));
    let root = &checkout.0;
    let _ = std::fs::remove_dir_all(root);
    let main = "import { id } from '@lib/ids';\nimport { old } from '@app/main';\nimport { scratch } from '@lib/scratch';\nexport function run() {\n    return [id, old, scratch];\n}\n";
    for (path, text) in [
        (
            "tsconfig.json",
            r#"{"compilerOptions":{"paths":{"@lib/*":["./libs/*"],"@app/*":["./app/src/*"]}}}"#,
        ),
        ("libs/ids.ts", "export { id } from './brand';\n"),
        ("libs/brand.ts", "export const id = 1;\n"),
        ("app/src/main.ts", main),
        (".gitignore", "node_modules\n"),
    ] {
        let file = root.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    }
    for args in [&["init", "-q"][..], &["add", "-A"][..]] {
        let git = sace_host::command("git")
            .args(args)
            .current_dir(root)
            .status()
            .unwrap();
        assert!(git.success());
    }
    std::fs::write(root.join("libs/scratch.ts"), "export const scratch = 1;\n").unwrap();
    // A stand-in `tsc` that reports which modules the scratch tree can resolve.
    let tsc = root.join("node_modules/.bin/tsc");
    std::fs::create_dir_all(tsc.parent().unwrap()).unwrap();
    let script = "#!/bin/sh\nfail=0\nfor file in libs/ids.ts libs/brand.ts; do\n  [ -f $file ] || { echo \"error TS2307: missing $file\"; fail=2; }\ndone\nfor file in app/src/main.ts libs/scratch.ts; do\n  [ ! -f $file ] || { echo \"error TS9999: leaked $file\"; fail=2; }\ndone\nprobe=$(grep -o '[^\"]*\\.sace-validate\\.probe\\.ts' \"$5\" | head -n 1)\necho \"$probe(1,14): error TS2322: probe\"\n[ $fail = 0 ] || exit $fail\nexit 2\n";
    std::fs::write(&tsc, script).unwrap();
    std::fs::set_permissions(&tsc, std::fs::Permissions::from_mode(0o755)).unwrap();

    let adapter = crate::TsAdapter::with_repo_root(root.clone()).with_checker(Checker::Tsc);
    let mut snapshot = adapter
        .import_files(root.to_str().unwrap(), &["app/src/main.ts".to_owned()])
        .unwrap();
    for container in snapshot.containers.values_mut() {
        container.path_meta = "app/src/moved/main.ts".to_owned();
    }
    let to_check: BTreeSet<_> = snapshot.symbols.keys().cloned().collect();
    assert_eq!(adapter.validate_scoped(&snapshot, &to_check), Ok(()));
}

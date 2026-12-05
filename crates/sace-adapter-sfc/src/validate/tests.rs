use super::{Checker, ExternalIssue, diagnostic_at, fast_syntax, source_offset};
use sace_model::SymbolMapEntry;

#[cfg(windows)]
#[test]
fn checker_shim_runs_from_the_project_overlay() {
    use super::{find_checker, run_checker};
    use std::fs;

    let repo = sace_host::ScratchDir::new("sace-sfc").expect("scratch repo");
    let binaries = repo.path().join("node_modules/.bin");
    fs::create_dir_all(&binaries).expect("checker bin directory");
    fs::write(
        binaries.join("vue-tsc.cmd"),
        "@echo off\r\nif not exist marker exit /b 2\r\necho checked\r\n",
    )
    .expect("write fake checker shim");
    let executable = find_checker(repo.path(), repo.path(), Checker::Vue).expect("resolve shim");
    let scratch = sace_host::ScratchDir::new("sace-sfc").expect("scratch workspace");
    let workdir = scratch.path().join("project");
    fs::create_dir(&workdir).expect("create project directory");
    fs::write(workdir.join("marker"), "").expect("write marker");
    let canonical = sace_host::canonical_plain(&workdir).expect("canonical working directory");
    let verbatim = std::path::PathBuf::from(format!(r"\\?\{}", canonical.display()));
    let (status, output) =
        run_checker(Checker::Vue, &executable, &verbatim, scratch.path()).expect("run checker");
    assert!(status.success(), "{status}: {output}");
    assert_eq!(output.trim(), "checked");
}

#[test]
fn vue_tsc_diagnostics() {
    assert_eq!(
        Checker::Vue.parse("src/Component (new).vue(3,5): error TS2322: Bad type."),
        Some(ExternalIssue {
            file: "src/Component (new).vue".into(),
            line: 3,
            column: 5,
            message: "[vue-tsc] TS2322: Bad type.".into(),
        }),
    );
    assert!(
        Checker::Vue
            .parse("src/App.vue(0,3): error TS1234: invalid")
            .is_none()
    );
}

#[test]
fn svelte_check_machine_diagnostics() {
    assert_eq!(
        Checker::Svelte
            .parse(r#"1590680326807 ERROR "src/My App.svelte" 1:16 "Cannot find \"x\"" js"#,),
        Some(ExternalIssue {
            file: "src/My App.svelte".into(),
            line: 1,
            column: 16,
            message: "[svelte-check] Cannot find \"x\"".into(),
        }),
    );
    assert!(
        Checker::Svelte
            .parse(r#"1590680326807 WARNING "App.svelte" 2:1 "warning""#)
            .is_none()
    );
}

#[test]
fn astro_check_diagnostics() {
    assert_eq!(
        Checker::Astro.parse("\x1b[36mC:\\ui\\Page.astro\x1b[0m:4:7 - error ts(2322): Bad type."),
        Some(ExternalIssue {
            file: "C:\\ui\\Page.astro".into(),
            line: 4,
            column: 7,
            message: "[astro check] TS2322: Bad type.".into(),
        }),
    );
    assert!(
        Checker::Astro
            .parse("Page.astro:4:7 - warning ts(2322): Bad type.")
            .is_none()
    );
}

#[test]
fn maps_utf16_checker_column_to_an_exact_symbol() {
    let source = "🦀 <div />\r\n  second line\n";
    let start = source.find("<div").expect("div starts after emoji");
    let map = vec![
        SymbolMapEntry {
            start_byte: 0,
            end_byte: start,
            symbol_id: Some("prefix".into()),
            line_offset: 1,
        },
        SymbolMapEntry {
            start_byte: start,
            end_byte: source.len(),
            symbol_id: Some("markup".into()),
            line_offset: 1,
        },
    ];
    for (line, column, expected) in [(1, 4, 1), (2, 3, 2)] {
        let offset = source_offset(source, line, column).expect("valid checker position");
        let finding = diagnostic_at(source, &map, offset, "type error".into())
            .expect("source map covers the position");
        assert_eq!(finding.symbol_id, "markup");
        assert_eq!(finding.line, expected);
    }
}

#[test]
fn fast_syntax_accepts_valid_fixtures_across_all_frameworks() {
    let fixtures = [
        (
            "Parent.vue",
            include_str!("../../../../adapters/sfc/fixtures/vue/valid/Parent.vue"),
        ),
        (
            "Parent.svelte",
            include_str!("../../../../adapters/sfc/fixtures/svelte/valid/Parent.svelte"),
        ),
        (
            "Parent.astro",
            include_str!("../../../../adapters/sfc/fixtures/astro/valid/Parent.astro"),
        ),
    ];
    for (path, source) in fixtures {
        let issues = fast_syntax(path, source);
        assert!(issues.is_empty(), "{path}: {issues:?}");
    }
}

#[test]
fn fast_syntax_reports_structural_markup_script_and_style_errors() {
    for (path, source, line, message) in [
        ("App.vue", "<script>\nconst bad = ;\n</script>", 2, ""),
        (
            "App.svelte",
            "<section>\n<div>\n</section>",
            2,
            "is not closed",
        ),
        (
            "App.astro",
            "---\nconst x: number = 0\n---\n<style>\np { color:; }\n</style>",
            5,
            "has no value",
        ),
        ("App.vue", "<template />\n<template />", 2, "duplicate Vue"),
        ("App.astro", "---\nconst x = 1", 1, "unterminated Astro"),
        (
            "App.svelte",
            "<p>one</p>\n{#if ok}\n<p>two</p>",
            3,
            "unclosed Svelte",
        ),
    ] {
        let issues = fast_syntax(path, source);
        let start = source_offset(source, line, 1).expect("error line exists");
        let end = source_offset(source, line + 1, 1).unwrap_or(source.len());
        assert!(
            issues.iter().any(|(offset, error)| {
                (start..=end).contains(offset) && error.contains(message)
            }),
            "{path} line {line}: {issues:?}",
        );
    }
}

#[cfg(unix)]
#[test]
fn projects_overlay_for_three_checkers_and_filters_unscoped_diagnostics() {
    use super::{ValidationFile, external_diagnostics};
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let repo = sace_host::ScratchDir::new("sace-sfc").expect("scratch repo");
    let binaries = repo.path().join("node_modules/.bin");
    fs::create_dir_all(&binaries).expect("checker bin directory");
    fs::write(repo.path().join("package.json"), "stale package").expect("checkout package");
    fs::write(repo.path().join("config.ts"), "export default {};\n").expect("support file");
    let mut files = BTreeMap::new();
    let mut paths = BTreeSet::new();
    let mut ids = BTreeSet::new();
    let cases = [
        (
            "App.vue",
            Checker::Vue,
            "App.vue(2,1): error TS1: Scoped\nApp.vue(1,1): error TS2: Unscoped",
        ),
        (
            "App.svelte",
            Checker::Svelte,
            r#"16704 ERROR "App.svelte" 2:1 "Scoped""#,
        ),
        (
            "App.astro",
            Checker::Astro,
            "App.astro:2:1 - error ts(3): Scoped",
        ),
    ];
    for (path, checker, output) in cases {
        fs::write(repo.path().join(path), "stale source").expect("checkout component");
        let runner = binaries.join(checker.executable());
        fs::write(
            &runner,
            format!(
                "#!/bin/sh\n[ -f config.ts ] || exit 2\n\
                 [ \"$(cat package.json)\" = '{{\"name\":\"projected\"}}' ] || exit 3\n\
                 [ \"$(sed -n '2p' {path})\" = edited ] || exit 4\n\
                 printf '%s\\n' '{output}'\nexit 1\n"
            ),
        )
        .expect("write fake checker");
        fs::set_permissions(runner, fs::Permissions::from_mode(0o700))
            .expect("make fake checker executable");
        let shared = SymbolMapEntry {
            start_byte: 0,
            end_byte: 7,
            symbol_id: Some("unscoped".into()),
            line_offset: 1,
        };
        let edited = SymbolMapEntry {
            start_byte: 7,
            end_byte: 14,
            symbol_id: Some(path.into()),
            line_offset: 1,
        };
        files.insert(
            path.into(),
            ValidationFile {
                text: "header\nedited\n".into(),
                map: vec![shared, edited],
            },
        );
        paths.insert(path);
        ids.insert(path.into());
    }
    files.insert(
        "package.json".into(),
        ValidationFile {
            text: "{\"name\":\"projected\"}".into(),
            map: Vec::new(),
        },
    );
    let findings = external_diagnostics(repo.path(), &files, &paths, &ids)
        .expect("checker scratch projection works");
    assert_eq!(findings.len(), 3, "{findings:?}");
    for finding in findings {
        assert_eq!(finding.line, 1);
        assert!(finding.message.ends_with("Scoped"));
        assert!(ids.contains(&finding.symbol_id));
    }
    assert_eq!(
        fs::read_to_string(repo.path().join("App.vue")).expect("checkout source"),
        "stale source"
    );
}

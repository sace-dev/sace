use super::{
    collect_scope_candidates, contains_ambient_augmentation, glob_matches, resolve_tsconfig_scopes,
    scope_matches_file, scope_walk_roots, strip_jsonc,
};
use std::collections::{BTreeMap, BTreeSet};

#[test]
fn ambient_detector_distinguishes_real_augmentations_from_comments_and_strings() {
    assert!(contains_ambient_augmentation(
        "apps/web/src/main.tsx",
        "import { r } from './rt';\ndeclare module '@tanstack/react-router' {\n  interface Register { router: typeof r }\n}\n"
    ));
    assert!(contains_ambient_augmentation(
        "src/global.ts",
        "export {};\ndeclare global { interface Window { __X__: string } }\n"
    ));
    assert!(contains_ambient_augmentation(
        "src/vite-env.d.ts",
        "/// <reference types=\"vite/client\" />\n"
    ));
    assert!(contains_ambient_augmentation(
        "src/env.d.ts",
        "declare const __DEV__: boolean;\n"
    ));
    assert!(contains_ambient_augmentation(
        "src/css.d.ts",
        "declare module '*.css';\n"
    ));
    assert!(!contains_ambient_augmentation(
        "src/types.d.ts",
        "export interface User { id: string }\n"
    ));
    assert!(!contains_ambient_augmentation(
        "src/notes.ts",
        "// declare module '@tanstack/react-router' {}\nexport const s = \"declare global { interface Window {} }\";\n"
    ));
    assert!(!contains_ambient_augmentation(
        "src/plain.js",
        "export const x = 1;\n"
    ));
    assert!(!contains_ambient_augmentation(
        "src/broken.ts",
        "declare module 'x' { {{{\n"
    ));
}

#[test]
fn jsonc_stripper_preserves_utf8_and_urls_inside_strings() {
    let raw = concat!(
        "\u{feff}{\n",
        "  // line comment\n",
        "  \"url\": \"https://example.com/*not-a-comment*/日本語\",\n",
        "  /* block\n     comment */\n",
        "  \"include\": [\"src\",],\n",
        "}\n",
    );
    let parsed: serde_json::Value = serde_json::from_str(&strip_jsonc(raw)).unwrap();
    assert_eq!(parsed["url"], "https://example.com/*not-a-comment*/日本語");
    assert_eq!(parsed["include"], serde_json::json!(["src"]));
}

#[test]
fn glob_and_tsconfig_scope_respect_include_exclude_extends_and_subprojects() {
    assert!(glob_matches("src/**/*", "src/main.tsx"));
    assert!(glob_matches("src/**/*.test.ts", "src/a/b/foo.test.ts"));
    assert!(!glob_matches("src/**/*.test.ts", "src/a/b/foo.ts"));

    let configs = BTreeMap::from([
        (
            "tsconfig.base.json".to_owned(),
            r#"{"include":["${configDir}/src"],"exclude":["${configDir}/src/**/*.test.ts"]}"#
                .to_owned(),
        ),
        (
            "apps/web/tsconfig.json".to_owned(),
            r#"{"extends":"../../tsconfig.base"}"#.to_owned(),
        ),
    ]);
    let scopes = resolve_tsconfig_scopes(
        Some("apps/web/tsconfig.json"),
        &["apps/web/src/routes/exec.tsx"],
        &configs,
        None,
    );
    assert_eq!(scopes.len(), 1);
    assert!(scope_matches_file(&scopes[0], "apps/web/src/main.tsx"));
    assert!(!scope_matches_file(
        &scopes[0],
        "apps/web/src/routes/exec.test.ts"
    ));
    assert!(!scope_matches_file(&scopes[0], "apps/other/src/main.tsx"));

    // Nested sub-project directory with its own tsconfig must be skipped by root scope walk.
    let scratch = sace_host::ScratchDir::new("sace-ts-ambient-walk").unwrap();
    let root = scratch.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join("apps/sub/src")).unwrap();
    std::fs::write(root.join("tsconfig.json"), "{}").unwrap();
    std::fs::write(root.join("src/main.tsx"), "export {};\n").unwrap();
    std::fs::write(root.join("apps/sub/tsconfig.json"), "{}").unwrap();
    std::fs::write(root.join("apps/sub/src/main.tsx"), "export {};\n").unwrap();

    let root_configs = BTreeMap::from([("tsconfig.json".to_owned(), "{}".to_owned())]);
    let root_scopes = resolve_tsconfig_scopes(
        Some("tsconfig.json"),
        &["src/a.ts"],
        &root_configs,
        Some(root),
    );
    let walk_roots = scope_walk_roots(&root_scopes[0]);
    let mut candidates = BTreeSet::new();
    collect_scope_candidates(
        root,
        &root_configs,
        &root_scopes[0],
        &walk_roots,
        &mut candidates,
    )
    .unwrap();
    assert!(candidates.contains("src/main.tsx"));
    assert!(
        !candidates.contains("apps/sub/src/main.tsx"),
        "root walk must not descend into nested tsconfig subproject: {candidates:?}"
    );
}

#[test]
fn collect_scope_candidates_rejects_symlinked_walk_root_escaping_repo() {
    let scratch = sace_host::ScratchDir::new("sace-ts-ambient-symlink").unwrap();
    let repo = scratch.path().join("repo");
    let outside = scratch.path().join("outside");
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::create_dir_all(outside.join("nested")).unwrap();
    std::fs::write(repo.join("src/ok.ts"), "export {};\n").unwrap();
    std::fs::write(
        outside.join("secret.d.ts"),
        "declare const __LEAK__: string;\n",
    )
    .unwrap();
    std::fs::write(
        outside.join("nested/deep.d.ts"),
        "declare const __DEEP__: string;\n",
    )
    .unwrap();
    sace_host::link_any(&outside, &repo.join("linked")).unwrap();

    let configs = BTreeMap::from([(
        "tsconfig.json".to_owned(),
        r#"{"include":["src","linked","linked/nested"]}"#.to_owned(),
    )]);
    let scopes =
        resolve_tsconfig_scopes(Some("tsconfig.json"), &["src/ok.ts"], &configs, Some(&repo));
    assert_eq!(scopes.len(), 1);
    let walk_roots = scope_walk_roots(&scopes[0]);
    let mut candidates = BTreeSet::new();
    collect_scope_candidates(&repo, &configs, &scopes[0], &walk_roots, &mut candidates).unwrap();
    assert!(candidates.contains("src/ok.ts"));
    assert!(
        !candidates.iter().any(|path| path.starts_with("linked/")),
        "symlinked walk root escaping repo must not be traversed: {candidates:?}"
    );
}

#[test]
fn resolve_tsconfig_scopes_terminates_fast_on_cyclic_and_diamond_array_extends() {
    // 10-way self-cyclic array extends would cause 10^8 parses without cycle/budget guards.
    let cyclic = BTreeMap::from([(
        "tsconfig.json".to_owned(),
        r#"{"extends":["./tsconfig.json","./tsconfig.json","./tsconfig.json","./tsconfig.json","./tsconfig.json","./tsconfig.json","./tsconfig.json","./tsconfig.json","./tsconfig.json","./tsconfig.json"],"include":["src"]}"#.to_owned(),
    )]);
    let scopes = resolve_tsconfig_scopes(Some("tsconfig.json"), &["src/a.ts"], &cyclic, None);
    assert_eq!(scopes.len(), 1);
    assert!(scope_matches_file(&scopes[0], "src/main.tsx"));

    // 8-level 4-way diamond DAG would cause 4^8 = 65,536 parses without a visit budget.
    let mut diamond = BTreeMap::new();
    for level in 0..8usize {
        let next = format!("./l{}.json", level + 1);
        diamond.insert(
            if level == 0 {
                "tsconfig.json".to_owned()
            } else {
                format!("l{level}.json")
            },
            format!(r#"{{"extends":["{next}","{next}","{next}","{next}"]}}"#),
        );
    }
    diamond.insert("l8.json".to_owned(), r#"{"include":["src"]}"#.to_owned());
    let scopes = resolve_tsconfig_scopes(Some("tsconfig.json"), &["src/a.ts"], &diamond, None);
    assert_eq!(scopes.len(), 1);
}

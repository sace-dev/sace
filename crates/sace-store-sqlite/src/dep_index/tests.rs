use super::collect::node_package;
use super::extract::{extract_php, extract_python, extract_ts};
use super::{DepFilter, DepIndex, DepLimits, DepSearchMode, lockfile_key};
use std::fs;
use std::path::{Path, PathBuf};

/// Fresh, unique scratch directory (the test name keeps parallel tests apart).
fn tmp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace-dep-index-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

const MODEL_PHP: &str = r#"<?php

namespace Illuminate\Database\Eloquent;

use ArrayAccess;

/**
 * Base Eloquent model. Braces in strings never count: "{".
 */
abstract class Model implements ArrayAccess
{
    /**
     * Save the model to the database.
     */
    public function save(array $options = []): bool
    {
        $x = "}";
        return true;
    }

    protected static function boot()
    {
        // }
    }

    private function secret() {}

    abstract public function getTable(): string;
}

function helper($a) { return $a; }
"#;

const DEMO_DTS: &str = r#"/**
 * Greets someone.
 */
export declare function greet(name: string): string;
export interface DemoOptions {
    verbose?: boolean;
    nested: { a: number };
}
export type DemoMode = "fast" | "slow";
export declare const VERSION: string;
declare class Hidden {}
declare module "demo-ext" {
    export function extra(): void;
}
"#;

#[test]
fn php_extractor_finds_types_public_methods_functions_and_docs() {
    let decls = extract_php(MODEL_PHP, 64 * 1024);
    let names: Vec<(&str, &str)> = decls.iter().map(|d| (d.kind, d.name.as_str())).collect();
    assert_eq!(
        names,
        vec![
            ("class", "Model"),
            ("method", "save"),
            ("method", "boot"),
            ("method", "getTable"),
            ("function", "helper"),
        ]
    );
    let model = &decls[0];
    assert_eq!(model.namespace, "Illuminate\\Database\\Eloquent");
    assert!(model.doc.contains("Base Eloquent model"));
    assert_eq!(
        model.contract,
        "abstract class Model implements ArrayAccess"
    );
    assert!(model.body.trim_end().ends_with('}'));
    let save = &decls[1];
    assert_eq!(save.qualified, "Model::save");
    assert_eq!(save.namespace, "Illuminate\\Database\\Eloquent\\Model");
    assert_eq!(
        save.contract,
        "public function save(array $options = []): bool"
    );
    assert_eq!(save.doc, "Save the model to the database.");
    assert!(save.body.contains("$x = \"}\";") && save.body.trim_end().ends_with('}'));
    assert_eq!(
        decls[3].body.trim(),
        "abstract public function getTable(): string;"
    );
}

#[test]
fn ts_extractor_finds_exported_and_ambient_declarations() {
    let decls = extract_ts(DEMO_DTS, 64 * 1024);
    let names: Vec<(&str, &str, &str)> = decls
        .iter()
        .map(|d| (d.kind, d.name.as_str(), d.namespace.as_str()))
        .collect();
    assert_eq!(
        names,
        vec![
            ("function", "greet", ""),
            ("interface", "DemoOptions", ""),
            ("type_alias", "DemoMode", ""),
            ("const", "VERSION", ""),
            ("class", "Hidden", ""),
            ("function", "extra", "demo-ext"),
        ]
    );
    assert_eq!(decls[0].doc, "Greets someone.");
    assert_eq!(
        decls[0].contract,
        "export declare function greet(name: string): string"
    );
    assert!(decls[1].body.contains("nested: { a: number };"));
    assert!(decls[1].body.trim_end().ends_with('}'));
    assert_eq!(decls[2].body, "export type DemoMode = \"fast\" | \"slow\";");
}

#[test]
fn python_extractor_finds_top_level_public_defs_and_docstrings() {
    let src = "import os\n\n@decorator\ndef get(url: str, *, timeout: float = 1.0) -> \"Response\":\n    \"\"\"Send a GET request.\n\nclass NotReal:\n    \"\"\"\n    return 1\n\n\nclass Session(Base):\n    '''A session.'''\n    def inner(self):\n        pass\n\ndef _private():\n    pass\n";
    let decls = extract_python(src, "requests.api", 4096);
    let names: Vec<(&str, &str)> = decls.iter().map(|d| (d.kind, d.name.as_str())).collect();
    assert_eq!(names, vec![("function", "get"), ("class", "Session")]);
    assert_eq!(
        decls[0].contract,
        "def get(url: str, *, timeout: float = 1.0) -> \"Response\""
    );
    assert!(decls[0].body.starts_with("@decorator\ndef get"));
    assert!(decls[0].body.ends_with("return 1"));
    assert!(decls[0].doc.starts_with("Send a GET request."));
    assert_eq!(decls[1].doc, "A session.");
    assert_eq!(decls[1].namespace, "requests.api");
}

#[test]
fn extractors_never_panic_on_hostile_input() {
    for src in [
        "",
        "{",
        "}}}}",
        "\"unterminated",
        "/* open",
        "class",
        "function &",
        "é{ ü} class Ä {",
        "export declare module",
        "def (",
        "\"\"\"",
        "@\n@\nclass",
    ] {
        let _ = extract_php(src, 3);
        let _ = extract_ts(src, 3);
        let _ = extract_python(src, "m", 3);
    }
    let long = "class Big {\n".to_string() + &"    public function f() {}\n".repeat(100) + "}\n";
    let decls = extract_php(&format!("<?php\n{long}"), 64);
    assert!(decls[0].body.contains("truncated"));
    assert_eq!(decls.len(), 101);
}

fn fixture(root: &Path, composer: &str) {
    write(root, "composer.lock", composer);
    write(
        root,
        "vendor/laravel/framework/src/Eloquent/Model.php",
        MODEL_PHP,
    );
    write(
        root,
        "vendor/laravel/framework/tests/ModelTest.php",
        "<?php class ModelTest {}",
    );
    write(root, "package-lock.json", "{\"lockfileVersion\": 3}");
    write(root, "node_modules/@types/demo/index.d.ts", DEMO_DTS);
    write(
        root,
        "node_modules/demo/lib/index.js",
        "export function greet() {}",
    );
    write(root, "poetry.lock", "# poetry");
    write(
        root,
        ".venv/lib/python3.12/site-packages/requests/api.py",
        "def get(url):\n    \"\"\"Real.\"\"\"\n    pass\n",
    );
    write(
        root,
        ".venv/lib/python3.12/site-packages/requests/api.pyi",
        "def get(url: str) -> Response: ...\n",
    );
}

#[test]
fn index_builds_once_hits_cache_rekeys_on_lockfile_change_and_is_read_only() {
    let root = tmp_dir("cache");
    let cache = root.join("cache");
    fixture(&root, "{\"packages\": []}");
    let limits = DepLimits::default();

    let first = DepIndex::open_or_build(&root, &cache, &limits, 7)
        .unwrap()
        .unwrap();
    assert!(!first.cache_hit());
    let file = first.path().to_path_buf();
    assert!(file.starts_with(&cache));
    let name = file.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        name.starts_with("deps-") && name.ends_with(".sace-deps.db"),
        "{name}"
    );
    let meta = first.meta().unwrap();
    let ecos: Vec<&str> = meta.iter().map(|m| m.ecosystem.as_str()).collect();
    assert_eq!(ecos, vec!["node", "php", "python"]);
    assert!(
        meta.iter()
            .all(|m| m.lockfile_hash == first.key().hash && m.indexed_at_seq == 7)
    );

    // Exact + BM25 search, filters, and exact bodies.
    let filter = DepFilter {
        limit: 10,
        ..DepFilter::default()
    };
    let hits = first
        .search("model", DepSearchMode::Exact, &filter)
        .unwrap();
    assert_eq!(hits[0].symbol.display_name, "Model");
    assert_eq!(hits[0].symbol.package, "laravel/framework");
    assert_eq!(
        hits[0].symbol.path,
        "vendor/laravel/framework/src/Eloquent/Model.php"
    );
    let tests_hit = first
        .search("ModelTest", DepSearchMode::Exact, &filter)
        .unwrap();
    assert!(
        tests_hit.is_empty(),
        "tests/ must be skipped: {tests_hit:?}"
    );
    let sem = first
        .search("save the model", DepSearchMode::Semantic, &filter)
        .unwrap();
    assert!(
        sem.iter().any(|h| h.symbol.display_name == "save"),
        "{sem:?}"
    );
    let hybrid = first
        .search("greet", DepSearchMode::Hybrid, &filter)
        .unwrap();
    assert_eq!(hybrid[0].symbol.package, "@types/demo");
    let py = first.search("get", DepSearchMode::Exact, &filter).unwrap();
    let get = py.iter().find(|h| h.symbol.language == "python").unwrap();
    assert!(get.symbol.path.ends_with("api.pyi"), "stub shadows .py");
    let only_ts = first
        .search(
            "e",
            DepSearchMode::Exact,
            &DepFilter {
                path_prefix: Some("node_modules/".into()),
                kind: Some("interface".into()),
                limit: 10,
            },
        )
        .unwrap();
    assert_eq!(only_ts.len(), 1);
    assert_eq!(only_ts[0].symbol.display_name, "DemoOptions");
    let got = first.get(&hits[0].symbol.symbol_id).unwrap().unwrap();
    assert_eq!(got, hits[0].symbol);
    assert!(
        got.body
            .contains("abstract class Model implements ArrayAccess")
    );
    assert!(first.get("dep:php:nope").unwrap().is_none());

    // The handle is read-only.
    let refused = first.conn.execute("DELETE FROM dep_symbols", []);
    assert!(refused.is_err(), "read-only handle accepted a write");
    let count = first.symbol_count().unwrap();
    assert!(count > 5);
    drop(first);

    // Second open: cache hit, same file, nothing rebuilt.
    let modified = fs::metadata(&file).unwrap().modified().unwrap();
    let second = DepIndex::open_or_build(&root, &cache, &limits, 99)
        .unwrap()
        .unwrap();
    assert!(second.cache_hit());
    assert_eq!(second.path(), file.as_path());
    assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), modified);
    assert_eq!(second.meta().unwrap()[0].indexed_at_seq, 7);
    drop(second);

    // A changed composer.lock produces a new key and a new index file.
    write(
        &root,
        "composer.lock",
        "{\"packages\": [\"laravel/framework\"]}",
    );
    let third = DepIndex::open_or_build(&root, &cache, &limits, 8)
        .unwrap()
        .unwrap();
    assert!(!third.cache_hit());
    assert_ne!(third.path(), file.as_path());
    assert!(file.exists(), "old keyed index is left intact");
    let _ = fs::remove_dir_all(&root);
}

/// The `*ZodError*` helper names `@sentry/core` ships next to the real `zod` class.
const ZOD_ERROR_HELPERS: [&str; 12] = [
    "applyZodErrorsToEvent",
    "isZodError",
    "formatZodError",
    "sentryZodError",
    "flattenZodError",
    "toZodError",
    "parseZodError",
    "zodErrorsIntegration",
    "ZodErrorLike",
    "ZodErrorMap",
    "zodError",
    "assertZodError",
];

/// `node_modules` with `@sentry/core`'s helpers (plus a `.d.cts` twin when `twin`) and
/// `zod`'s `ZodError` class.
fn zod_fixture(root: &Path, twin: bool) {
    write(root, "package-lock.json", "{\"lockfileVersion\": 3}");
    let mut sentry = String::new();
    for h in ZOD_ERROR_HELPERS {
        sentry += "/** Sentry zod error helper: zod error zod error. */\nexport declare function ";
        sentry += h;
        sentry += "(error: unknown): void;\n";
    }
    let helpers = "node_modules/@sentry/core/build/types/integrations/zoderrors.d";
    write(root, &format!("{helpers}.ts"), &sentry);
    if twin {
        write(root, &format!("{helpers}.cts"), &sentry);
    }
    write(
        root,
        "node_modules/zod/lib/ZodError.d.ts",
        "export declare class ZodError<T = any> extends Error {\n    issues: unknown[];\n}\n",
    );
}

/// Issue #75: searching `ZodError` ranks the exact name first among a dozen `*ZodError*`
/// helpers in every mode, even with a `limit` below the helper count.
#[test]
fn zod_error_ranks_first_among_zod_error_helpers() {
    let root = tmp_dir("zod-rank");
    zod_fixture(&root, false);
    let idx = DepIndex::open_or_build(&root, &root.join("c"), &DepLimits::default(), 0)
        .unwrap()
        .unwrap();
    assert_eq!(
        idx.symbol_count().unwrap(),
        u64::try_from(ZOD_ERROR_HELPERS.len()).unwrap() + 1
    );
    let filter = DepFilter {
        limit: 4,
        ..DepFilter::default()
    };
    for mode in [
        DepSearchMode::Exact,
        DepSearchMode::Semantic,
        DepSearchMode::Hybrid,
    ] {
        let hits = idx.search("ZodError", mode, &filter).unwrap();
        let names: Vec<&str> = hits
            .iter()
            .map(|h| h.symbol.display_name.as_str())
            .collect();
        assert_eq!(names.len(), 4, "{mode:?}: {names:?}");
        assert_eq!(names[0], "ZodError", "{mode:?}: {names:?}");
        assert_eq!(hits[0].symbol.package, "zod", "{mode:?}");
        // Same name, other case: exact-case first, then the case-insensitive match.
        let hits = idx.search("zodError", mode, &filter).unwrap();
        assert_eq!(hits[0].symbol.display_name, "zodError", "{mode:?}");
        assert_eq!(hits[1].symbol.display_name, "ZodError", "{mode:?}");
    }
    // Exact mode: exact, then prefix (`ZodErrorMap`, `ZodErrorLike`), then infix names.
    let hits = idx
        .search("ZodError", DepSearchMode::Exact, &filter)
        .unwrap();
    let names: Vec<&str> = hits
        .iter()
        .map(|h| h.symbol.display_name.as_str())
        .collect();
    assert_eq!(
        names[..4],
        ["ZodError", "zodError", "ZodErrorMap", "ZodErrorLike"]
    );
    let _ = fs::remove_dir_all(&root);
}

/// Regression test for large monorepos (100k+ dependency symbols): the file
/// budget is shared round-robin across packages, so big packages early in the alphabet
/// cannot exhaust it before `zod`, and a `.d.cts` twin never spends it twice.
#[test]
fn node_walk_is_package_fair_and_skips_type_twins() {
    let root = tmp_dir("zod-walk");
    zod_fixture(&root, true);
    for i in 0..10 {
        write(
            &root,
            &format!("node_modules/drizzle-orm/m{i}.d.ts"),
            &format!("export declare function drizzle{i}(): void;\n"),
        );
    }
    // Five files: an alphabetical walk spends them all on `@sentry/core` and `drizzle-orm`.
    let limits = DepLimits {
        max_files: 5,
        ..DepLimits::default()
    };
    let idx = DepIndex::open_or_build(&root, &root.join("c"), &limits, 0)
        .unwrap()
        .unwrap();
    let names = |q: &str| -> Vec<String> {
        let filter = DepFilter {
            limit: 100,
            ..DepFilter::default()
        };
        idx.search(q, DepSearchMode::Exact, &filter)
            .unwrap()
            .into_iter()
            .map(|h| h.symbol.display_name)
            .collect()
    };
    let zod = names("ZodError");
    assert_eq!(zod.len(), ZOD_ERROR_HELPERS.len() + 1, "{zod:?}");
    assert_eq!(zod[0], "ZodError");
    assert_eq!(
        names("drizzle").len(),
        3,
        "round-robin: one file per package per round"
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn no_lockfile_means_no_index_and_limits_bound_the_walk() {
    let root = tmp_dir("bounds");
    assert!(lockfile_key(&root).unwrap().is_none());
    assert!(
        DepIndex::open_or_build(&root, &root.join("c"), &DepLimits::default(), 0)
            .unwrap()
            .is_none()
    );
    write(&root, "package-lock.json", "{}");
    for i in 0..5 {
        write(
            &root,
            &format!("node_modules/p{i}/index.d.ts"),
            &format!("export declare function f{i}(): void;\n"),
        );
    }
    let limits = DepLimits {
        max_files: 2,
        ..DepLimits::default()
    };
    let idx = DepIndex::open_or_build(&root, &root.join("c"), &limits, 0)
        .unwrap()
        .unwrap();
    assert_eq!(idx.symbol_count().unwrap(), 2);
    assert_eq!(
        node_package("node_modules/.pnpm/a@1/node_modules/@s/b/x.d.ts"),
        "@s/b"
    );
    let _ = fs::remove_dir_all(&root);
}

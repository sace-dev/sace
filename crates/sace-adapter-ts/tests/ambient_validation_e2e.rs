//! Regression tests for ambient `declare module` / `declare global` / `.d.ts` inclusion
//! during narrow TypeScript validation in the scratch CLI workspace.

use sace_adapter_config::ConfigAdapter;
use sace_adapter_ts::{Checker, TsAdapter};
use sace_engine::{LanguageAdapter, RouterAdapter};
use sace_model::{Snapshot, SymbolId};
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::process::Stdio;

#[derive(Debug)]
struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn has_tsc() -> bool {
    sace_host::command("tsc")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[allow(clippy::unwrap_used, reason = "integration test helper")]
fn checked_symbol(snapshot: &Snapshot, name: &str) -> SymbolId {
    snapshot
        .live_symbols()
        .find(|(_, symbol)| symbol.display_name == name)
        .map(|(id, _)| id.clone())
        .unwrap()
}

#[allow(clippy::unwrap_used, reason = "integration test helper")]
fn edit(snapshot: &mut Snapshot, symbol: &SymbolId, old: &str, new: &str) {
    let body = &mut snapshot.symbols.get_mut(symbol).unwrap().body;
    assert!(body.contains(old), "{body}");
    *body = body.replace(old, new);
}

#[allow(clippy::unwrap_used, reason = "integration test helper")]
fn build_fixture(
    label: &str,
    files: &[(&str, &str)],
    tracked: &[&str],
) -> (Fixture, RouterAdapter, Snapshot) {
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "sace-ts-ambient-{label}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    )));
    let _ = fs::remove_dir_all(&fixture.0);
    for (relative, text) in files {
        let path = fixture.0.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    let mut router = RouterAdapter::new();
    router.register(
        "typescript",
        Box::new(TsAdapter::with_repo_root(fixture.0.clone()).with_checker(Checker::Tsc)),
    );
    router.register("config", Box::new(ConfigAdapter::new()));
    let paths: Vec<String> = tracked.iter().map(|path| (*path).to_owned()).collect();
    let snapshot = router
        .import_files(fixture.0.to_str().unwrap(), &paths)
        .unwrap();
    (fixture, router, snapshot)
}

const FAKE_ROUTER_PKG: &str = r#"{"name":"fake-router","version":"1.0.0","types":"./index.d.ts"}"#;

const FAKE_ROUTER_DTS: &str = concat!(
    "export interface Register {}\n",
    "export type RegisteredRouter = Register extends { router: infer R } ? R : { routes: never };\n",
    "export type ParamsOf<R> = R extends { routes: infer P } ? P : never;\n",
    "export declare function useRouteParams(): ParamsOf<RegisteredRouter>;\n",
);

const WEB_TSCONFIG: &str = r#"{
  // JSONC comment to verify tsconfig comment/trailing-comma parsing
  "compilerOptions": {
    "strict": true,
    "target": "ES2022",
    "module": "ESNext",
    "moduleResolution": "Bundler",
    "jsx": "react-jsx",
    "noEmit": true,
  },
  "include": ["src"],
  "exclude": ["src/**/*.test.ts", "src/excluded"],
}"#;

#[test]
fn scratch_validation_includes_ambient_module_augmentation_from_same_tsconfig() {
    if !has_tsc() {
        eprintln!("skipping ambient module augmentation test: tsc is not installed");
        return;
    }
    let files = [
        ("node_modules/fake-router/package.json", FAKE_ROUTER_PKG),
        ("node_modules/fake-router/index.d.ts", FAKE_ROUTER_DTS),
        ("apps/web/tsconfig.json", WEB_TSCONFIG),
        (
            "apps/web/src/routeTree.gen.ts",
            "export const routeTree = { routes: { executionId: \"\" as string, projectId: \"\" as string } };\n",
        ),
        (
            "apps/web/src/main.tsx",
            concat!(
                "import { routeTree } from \"./routeTree.gen\";\n",
                "import \"./missing-stylesheet.css\";\n",
                "const router = { routes: routeTree.routes };\n",
                "declare module \"fake-router\" {\n",
                "    interface Register {\n",
                "        router: typeof router;\n",
                "    }\n",
                "}\n",
                "export const app = router;\n",
            ),
        ),
        (
            "apps/web/src/routes/executions/detail.tsx",
            concat!(
                "import { useRouteParams } from \"fake-router\";\n",
                "export function readExecutionId(): string {\n",
                "    const params = useRouteParams();\n",
                "    return params.executionId;\n",
                "}\n",
            ),
        ),
        // Excluded files and unrelated sibling projects must never be pulled in or poison diagnostics.
        (
            "apps/web/src/routes/executions/detail.test.ts",
            concat!(
                "declare module \"fake-router\" {\n",
                "    interface Register { router: { routes: { executionId: number } }; }\n",
                "}\n",
                "export const badTest: number = \"broken\";\n",
            ),
        ),
        (
            "apps/web/src/excluded/broken.ts",
            "declare module \"fake-router\" { {{{ broken syntax\n",
        ),
        (
            "apps/other/tsconfig.json",
            r#"{"compilerOptions":{"strict":true,"target":"ES2022","module":"ESNext","moduleResolution":"Bundler","noEmit":true},"include":["src"]}"#,
        ),
        (
            "apps/other/src/main.tsx",
            concat!(
                "import \"./does-not-exist\";\n",
                "declare module \"fake-router\" {\n",
                "    interface Register { router: { routes: { otherOnly: boolean } }; }\n",
                "}\n",
                "export const other: number = \"bad\";\n",
            ),
        ),
    ];

    // 1. Narrow closure snapshot: only the route file + tsconfig are in the snapshot;
    // `apps/web/src/main.tsx` and `apps/web/src/routeTree.gen.ts` live only on disk.
    let (_narrow_fixture, narrow_adapter, mut narrow_snapshot) = build_fixture(
        "module-aug-narrow",
        &files,
        &[
            "apps/web/tsconfig.json",
            "apps/web/src/routes/executions/detail.tsx",
        ],
    );
    let narrow_fn = checked_symbol(&narrow_snapshot, "readExecutionId");
    narrow_adapter
        .validate_scoped(&narrow_snapshot, &BTreeSet::from([narrow_fn.clone()]))
        .expect("narrow validation must see declare module augmentation in sibling main.tsx");

    // A genuine type error in the route file must still be caught.
    edit(
        &mut narrow_snapshot,
        &narrow_fn,
        "params.executionId",
        "params.nonExistent",
    );
    let diagnostics = narrow_adapter
        .validate_scoped(&narrow_snapshot, &BTreeSet::from([narrow_fn.clone()]))
        .expect_err("real property error must still fail validation");
    assert!(
        diagnostics
            .iter()
            .any(|diag| diag.symbol_id == narrow_fn && diag.message.contains("TS2339")),
        "{diagnostics:?}"
    );

    // 2. Full snapshot: all files (including main.tsx with an unrelated CSS import and apps/other)
    // are in the snapshot, while only `readExecutionId` is checked.
    let (_full_fixture, full_adapter, full_snapshot) = build_fixture(
        "module-aug-full",
        &files,
        &[
            "apps/web/tsconfig.json",
            "apps/web/src/routeTree.gen.ts",
            "apps/web/src/main.tsx",
            "apps/web/src/routes/executions/detail.tsx",
            "apps/web/src/routes/executions/detail.test.ts",
            "apps/other/tsconfig.json",
            "apps/other/src/main.tsx",
        ],
    );
    let full_fn = checked_symbol(&full_snapshot, "readExecutionId");
    full_adapter
        .validate_scoped(&full_snapshot, &BTreeSet::from([full_fn]))
        .expect("full snapshot validation must include project ambient augmentation without leaking unrelated diagnostics");
}

#[test]
fn scratch_validation_includes_declare_global_and_ambient_dts_in_same_project() {
    if !has_tsc() {
        eprintln!("skipping declare global / ambient d.ts test: tsc is not installed");
        return;
    }
    let files = [
        (
            "tsconfig.json",
            r#"{"compilerOptions":{"strict":true,"target":"ES2022","module":"ESNext","moduleResolution":"Bundler","noEmit":true},"include":["src","types"]}"#,
        ),
        ("types/env.d.ts", "declare const __APP_ENV__: string;\n"),
        (
            "src/global-augment.ts",
            concat!(
                "export {};\n",
                "declare global {\n",
                "    interface AppGlobalRegistry {\n",
                "        buildId: string;\n",
                "    }\n",
                "}\n",
            ),
        ),
        (
            "src/feature.ts",
            concat!(
                "export function describeBuild(reg: AppGlobalRegistry): string {\n",
                "    return `${__APP_ENV__}:${reg.buildId}`;\n",
                "}\n",
            ),
        ),
    ];
    let (_fixture, adapter, mut snapshot) =
        build_fixture("global-aug", &files, &["tsconfig.json", "src/feature.ts"]);
    let checked = checked_symbol(&snapshot, "describeBuild");
    adapter
        .validate_scoped(&snapshot, &BTreeSet::from([checked.clone()]))
        .expect("narrow validation must see declare global and ambient .d.ts in the same project");

    edit(&mut snapshot, &checked, "reg.buildId", "reg.missingField");
    let diagnostics = adapter
        .validate_scoped(&snapshot, &BTreeSet::from([checked.clone()]))
        .expect_err("invalid property on globally augmented interface must fail");
    assert!(
        diagnostics
            .iter()
            .any(|diag| diag.symbol_id == checked && diag.message.contains("TS2339")),
        "{diagnostics:?}"
    );
}

#[test]
fn scratch_validation_respects_staged_ambient_additions_deletions_and_solution_refs() {
    if !has_tsc() {
        eprintln!("skipping staged ambient / solution refs test: tsc is not installed");
        return;
    }
    let files = [
        ("node_modules/fake-router/package.json", FAKE_ROUTER_PKG),
        ("node_modules/fake-router/index.d.ts", FAKE_ROUTER_DTS),
        (
            "apps/sol/tsconfig.json",
            r#"{"files":[],"references":[{"path":"./tsconfig.app.json"}]}"#,
        ),
        (
            "apps/sol/tsconfig.app.json",
            r#"{"compilerOptions":{"strict":true,"target":"ES2022","module":"ESNext","moduleResolution":"Bundler","jsx":"react-jsx","noEmit":true},"include":["src"]}"#,
        ),
        (
            "apps/sol/src/main.tsx",
            concat!(
                "declare module \"fake-router\" {\n",
                "    interface Register { router: { routes: { executionId: string } }; }\n",
                "}\n",
                "export const mounted = true;\n",
            ),
        ),
        (
            "apps/sol/src/route.tsx",
            concat!(
                "import { useRouteParams } from \"fake-router\";\n",
                "export function readId(): string {\n",
                "    return useRouteParams().executionId;\n",
                "}\n",
            ),
        ),
    ];

    // Solution-style tsconfig with `files: []` + `references` discovers `src/main.tsx` via `tsconfig.app.json`.
    let (_fixture, adapter, mut snapshot) = build_fixture(
        "solution-refs",
        &files,
        &[
            "apps/sol/tsconfig.json",
            "apps/sol/tsconfig.app.json",
            "apps/sol/src/main.tsx",
            "apps/sol/src/route.tsx",
        ],
    );
    let read_id = checked_symbol(&snapshot, "readId");
    adapter
        .validate_scoped(&snapshot, &BTreeSet::from([read_id.clone()]))
        .expect(
            "solution-style tsconfig should discover ambient augmentation via referenced config",
        );

    // Deleting `apps/sol/src/main.tsx` in the snapshot must NOT resurrect the on-disk copy.
    let main_ctr = snapshot
        .containers
        .values()
        .find(|container| container.path_meta == "apps/sol/src/main.tsx")
        .unwrap()
        .container_id
        .clone();
    for symbol in snapshot.symbols.values_mut() {
        if symbol.container_id == main_ctr {
            symbol.alive = false;
        }
    }
    let diagnostics = adapter
        .validate_scoped(&snapshot, &BTreeSet::from([read_id.clone()]))
        .expect_err("deleted ambient augmentation file must not be resurrected from disk");
    assert!(
        diagnostics
            .iter()
            .any(|diag| diag.symbol_id == read_id && diag.message.contains("TS2339")),
        "{diagnostics:?}"
    );
}

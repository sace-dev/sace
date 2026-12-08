mod parity {
    //! Exercise the public native adapter contract against a real compiler when installed.
    use sace_adapter_config::ConfigAdapter;
    use sace_adapter_ts::{Checker, TsAdapter};
    use sace_engine::{LanguageAdapter, RouterAdapter, ValidationHints};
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

    #[allow(clippy::unwrap_used, reason = "integration test helper")]
    fn checked_symbol(snapshot: &Snapshot, name: &str) -> SymbolId {
        snapshot
            .live_symbols()
            .find(|(_, symbol)| symbol.display_name == name)
            .map(|(id, _)| id.clone())
            .unwrap()
    }

    fn available_checker() -> Option<&'static str> {
        ["tsgo", "tsc"].into_iter().find(|bin| {
            sace_host::command(bin)
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        })
    }

    #[cfg(unix)]
    #[test]
    fn import_deduplicates_case_aliases() {
        let fixture = Fixture(
            std::env::temp_dir().join(format!("sace-ts-case-aliases-{}", std::process::id())),
        );
        fs::create_dir(&fixture.0).unwrap();
        let upper = fixture.0.join("App.ts");
        let lower = fixture.0.join("app.ts");
        fs::write(&upper, "export const value = 1;\n").unwrap();
        if !lower.exists() {
            fs::hard_link(&upper, &lower).unwrap();
        }

        let adapter = TsAdapter::with_repo_root(fixture.0.clone());
        let paths = ["app.ts".into(), "App.ts".into()];
        let snapshot = adapter
            .import_files(fixture.0.to_str().unwrap(), &paths)
            .unwrap();
        let imported: Vec<_> = snapshot
            .containers
            .values()
            .map(|container| container.path_meta.as_str())
            .collect();
        assert_eq!(imported, ["App.ts"]);
    }

    /// Regression (#245): the TypeScript walk used to import files from inside nested Git
    /// repositories (vendored checkouts, submodule worktrees) that every other adapter refused.
    #[test]
    fn import_rejects_files_inside_a_nested_git_repository() {
        let fixture = Fixture(
            std::env::temp_dir().join(format!("sace-ts-nested-git-{}", std::process::id())),
        );
        fs::create_dir_all(fixture.0.join("vendored/.git")).unwrap();
        fs::create_dir_all(fixture.0.join("module")).unwrap();
        fs::write(fixture.0.join("app.ts"), "export const app = 1;\n").unwrap();
        fs::write(
            fixture.0.join("vendored/lib.ts"),
            "export const vendored = 2;\n",
        )
        .unwrap();
        fs::write(
            fixture.0.join("module/.git"),
            "gitdir: ../.git/modules/module\n",
        )
        .unwrap();
        fs::write(fixture.0.join("module/sub.ts"), "export const sub = 3;\n").unwrap();

        let adapter = TsAdapter::with_repo_root(fixture.0.clone());
        let paths = |snapshot: &Snapshot| -> BTreeSet<String> {
            snapshot
                .containers
                .values()
                .map(|container| container.path_meta.clone())
                .collect()
        };
        let imported = adapter.import_repo(fixture.0.to_str().unwrap()).unwrap();
        assert_eq!(paths(&imported), BTreeSet::from(["app.ts".to_string()]));
        let explicit = [
            "vendored/lib.ts".into(),
            "module/sub.ts".into(),
            "app.ts".into(),
        ];
        let imported = adapter
            .import_files(fixture.0.to_str().unwrap(), &explicit)
            .unwrap();
        assert_eq!(paths(&imported), BTreeSet::from(["app.ts".to_string()]));
    }

    #[test]
    fn import_preserves_distinct_case_paths() {
        let fixture = Fixture(
            std::env::temp_dir().join(format!("sace-ts-distinct-case-{}", std::process::id())),
        );
        fs::create_dir(&fixture.0).unwrap();
        fs::write(fixture.0.join("App.ts"), "export const upper = 1;\n").unwrap();
        let lower = fixture.0.join("app.ts");
        if lower.exists() {
            return;
        }
        fs::write(lower, "export const lower = 2;\n").unwrap();

        let adapter = TsAdapter::with_repo_root(fixture.0.clone());
        let snapshot = adapter.import_repo(fixture.0.to_str().unwrap()).unwrap();
        let paths: BTreeSet<_> = snapshot
            .containers
            .values()
            .map(|container| container.path_meta.as_str())
            .collect();
        assert_eq!(paths, BTreeSet::from(["App.ts", "app.ts"]));
    }

    #[test]
    fn native_diagnostics_match_compiler_and_ignore_unchecked_siblings() {
        let Some(compiler) = available_checker() else {
            eprintln!("skipping real compiler parity: neither tsgo nor tsc is installed");
            return;
        };
        let fixture =
            Fixture(std::env::temp_dir().join(format!("sace-ts-parity-{}", std::process::id())));
        fs::create_dir(&fixture.0).unwrap();
        let source = concat!(
            "export function checked(): number {\n",
            "    return '🦀';\n",
            "}\n",
            "export function unchecked(): number {\n",
            "    return 'ignored';\n",
            "}\n",
        );
        fs::write(fixture.0.join("fixture.ts"), source).unwrap();
        let adapter = TsAdapter::with_repo_root(fixture.0.clone());
        let snapshot = adapter
            .import_files(&fixture.0.to_string_lossy(), &["fixture.ts".to_owned()])
            .unwrap();
        let checked = checked_symbol(&snapshot, "checked");
        let unchecked = checked_symbol(&snapshot, "unchecked");
        let diagnostics = adapter
            .validate_scoped(&snapshot, &BTreeSet::from([checked.clone()]))
            .unwrap_err();
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        let projected = &diagnostics[0];
        assert_eq!(projected.symbol_id, checked);
        assert!(
            !diagnostics
                .iter()
                .any(|diagnostic| diagnostic.symbol_id == unchecked)
        );
        let direct = sace_host::command(compiler)
            .current_dir(&fixture.0)
            .args(["--noEmit", "--pretty", "false", "fixture.ts"])
            .output()
            .unwrap();
        assert!(!direct.status.success());
        let stdout = String::from_utf8(direct.stdout).unwrap();
        let stderr = String::from_utf8(direct.stderr).unwrap();
        let raw = format!("{stdout}{stderr}");
        assert!(
            raw.contains(&format!("fixture.ts({},", projected.line)),
            "{raw}"
        );
        assert!(projected.message.contains("TS2322"), "{diagnostics:?}");
        assert!(raw.contains("TS2322"), "{raw}");
        assert_eq!(projected.line, 2);
    }

    /// A fixture checkout holding `fixture.ts` and, in `node_modules/.bin`, one fake compiler
    /// per `(tool, code)` that reports `error TS<code>` on line 2 of `fixture.ts`.
    #[cfg(unix)]
    #[allow(clippy::unwrap_used, reason = "integration test helper")]
    fn pinned_compilers(label: &str, tools: &[(&str, &str)]) -> Fixture {
        use std::os::unix::fs::PermissionsExt as _;
        let fixture =
            Fixture(std::env::temp_dir().join(format!("sace-ts-{label}-{}", std::process::id())));
        let _ = fs::remove_dir_all(&fixture.0);
        let bin = fixture.0.join("node_modules/.bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(
            fixture.0.join("fixture.ts"),
            "export function checked(): number {\n    return 1;\n}\n",
        )
        .unwrap();
        for (tool, code) in tools {
            let path = bin.join(tool);
            fs::write(
                &path,
                format!(
                    "#!/bin/sh\nprobe=$(grep -o '[^\"]*\\.sace-validate\\.probe\\.ts' \"$5\" | head -n 1)\necho \"$probe(1,14): error TS2322: probe\"\necho 'fixture.ts(2,5): error TS{code}: project {tool}'\nexit 2\n"
                ),
            )
            .unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fixture
    }

    /// The single diagnostic `adapter` reports for `checked()` in a [`pinned_compilers`] fixture.
    #[allow(clippy::unwrap_used, reason = "integration test helper")]
    fn pinned_verdict(adapter: &TsAdapter, fixture: &Fixture) -> String {
        let snapshot = adapter
            .import_files(&fixture.0.to_string_lossy(), &["fixture.ts".to_owned()])
            .unwrap();
        let checked = checked_symbol(&snapshot, "checked");
        let diagnostics = adapter
            .validate_scoped(&snapshot, &BTreeSet::from([checked.clone()]))
            .unwrap_err();
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert_eq!(diagnostics[0].symbol_id, checked);
        assert_eq!(diagnostics[0].line, 2);
        diagnostics[0].message.clone()
    }

    /// #258: under the default checker `auto`, the project's own `tsgo` validates even though
    /// the project also installs `tsc` (as nearly every TypeScript repository does).
    #[cfg(unix)]
    #[test]
    fn auto_prefers_the_project_tsgo_over_the_project_tsc() {
        let fixture = pinned_compilers("auto-tsgo", &[("tsgo", "9998"), ("tsc", "9999")]);
        let adapter = TsAdapter::with_repo_root(fixture.0.clone());
        assert_eq!(adapter.checker(), Checker::Auto);
        let message = pinned_verdict(&adapter, &fixture);
        assert!(message.contains("TS9998: project tsgo"), "{message}");
        let explicit = TsAdapter::with_repo_root(fixture.0.clone()).with_checker(Checker::Tsgo);
        let message = pinned_verdict(&explicit, &fixture);
        assert!(message.contains("TS9998: project tsgo"), "{message}");
    }

    /// #221 / #264: `checker = "tsc"` makes the project's own `node_modules/.bin/tsc` the
    /// checker, before any `tsgo` (even a project-local one, e.g. a broken pinned preview) and
    /// any `tsc` on `PATH`, so a project pinned to an older TypeScript is checked by that version.
    #[cfg(unix)]
    #[test]
    fn checker_tsc_runs_the_project_tsc_even_beside_a_project_tsgo() {
        let fixture = pinned_compilers("pinned", &[("tsgo", "9998"), ("tsc", "9999")]);
        let adapter = TsAdapter::with_repo_root(fixture.0.clone()).with_checker(Checker::Tsc);
        let message = pinned_verdict(&adapter, &fixture);
        assert!(message.contains("TS9999: project tsc"), "{message}");
    }

    /// #221: with only a project-local `tsc`, it is the checker before any `tsc` on `PATH`
    /// (and, under `auto`, when no `tsgo` is installed at all).
    #[cfg(unix)]
    #[test]
    fn the_project_local_compiler_wins_over_any_global_one() {
        let fixture = pinned_compilers("pinned-only", &[("tsc", "9999")]);
        let mut checkers = vec![Checker::Tsc];
        if sace_host::command("tsgo")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_err()
        {
            checkers.push(Checker::Auto);
        }
        for checker in checkers {
            let adapter = TsAdapter::with_repo_root(fixture.0.clone()).with_checker(checker);
            let message = pinned_verdict(&adapter, &fixture);
            assert!(
                message.contains("TS9999: project tsc"),
                "{checker:?}: {message}"
            );
        }
    }

    #[test]
    fn full_and_partial_imports_keep_large_and_ambiguously_named_source() {
        let fixture =
            Fixture(std::env::temp_dir().join(format!("sace-ts-discovery-{}", std::process::id())));
        fs::create_dir_all(fixture.0.join("build")).unwrap();
        let source = "export const value = 1;\n";
        fs::write(fixture.0.join("source.ts"), source).unwrap();
        fs::write(fixture.0.join("build/bundle.js"), source).unwrap();
        let large = format!("{source}/*{}*/", " ".repeat(8 * 1024 * 1024));
        fs::write(fixture.0.join("large.ts"), &large).unwrap();
        fs::write(fixture.0.join(".saceignore"), "/build/ignored.js\n").unwrap();
        fs::write(fixture.0.join("build/ignored.js"), source).unwrap();
        #[cfg(unix)]
        sace_host::link_any(
            std::path::Path::new("source.ts"),
            &fixture.0.join("alias.ts"),
        )
        .unwrap();

        let adapter = TsAdapter::default();
        let root = fixture.0.to_str().unwrap();
        let paths = [
            "source.ts",
            "build/bundle.js",
            "build/ignored.js",
            "large.ts",
            "alias.ts",
        ]
        .map(str::to_owned);
        for snapshot in [
            adapter.import_repo(root).unwrap(),
            adapter.import_files(root, &paths).unwrap(),
        ] {
            let imported = snapshot
                .containers
                .values()
                .map(|container| container.path_meta.as_str())
                .collect::<BTreeSet<_>>();
            assert_eq!(
                imported,
                BTreeSet::from(["build/bundle.js", "large.ts", "source.ts"])
            );
        }
    }

    #[test]
    fn malformed_projected_ts_is_rejected_before_checker_spawn() {
        let fixture =
            Fixture(std::env::temp_dir().join(format!("sace-ts-hostile-{}", std::process::id())));
        fs::create_dir(&fixture.0).unwrap();
        fs::write(
            fixture.0.join("hostile.ts"),
            "export function damaged(): number {\n    return 42;\n}\n",
        )
        .unwrap();
        let adapter = TsAdapter::default();
        let mut snapshot = adapter
            .import_files(&fixture.0.to_string_lossy(), &["hostile.ts".to_owned()])
            .unwrap();
        let id = checked_symbol(&snapshot, "damaged");
        snapshot.symbols.get_mut(&id).unwrap().body =
            "export function damaged(): number {\n    return \u{0};\n}\n".to_owned();
        let diagnostics = adapter
            .validate_scoped(&snapshot, &BTreeSet::from([id.clone()]))
            .unwrap_err();
        assert_eq!(diagnostics[0].symbol_id, id);
        assert_eq!(diagnostics[0].line, 2);
        assert!(
            diagnostics[0].message.starts_with("TypeScript syntax:"),
            "{diagnostics:?}"
        );
    }

    #[test]
    fn configured_project_controls_import_and_partial_link_aliases() {
        let fixture = Fixture(
            std::env::temp_dir().join(format!("sace-ts-configured-{}", std::process::id())),
        );
        fs::create_dir_all(&fixture.0).unwrap();
        for (file, text) in [
            (
                "tsconfig.json",
                r#"{"compilerOptions":{"paths":{"@selected":["./default"]}}}"#,
            ),
            (
                "tsconfig.sace.json",
                r#"{"compilerOptions":{"paths":{"@selected":["./chosen"]}}}"#,
            ),
            ("default.ts", "export const selected = 1;\n"),
            ("chosen.ts", "export const selected = 2;\n"),
            (
                "main.ts",
                "import { selected } from '@selected';\nexport function call() { return selected; }\n",
            ),
        ] {
            fs::write(fixture.0.join(file), text).unwrap();
        }
        let adapter = TsAdapter::with_repo_root(fixture.0.clone())
            .with_layout_project(PathBuf::from("tsconfig.sace.json"));
        let root = fixture.0.to_str().unwrap();
        let full = adapter.import_repo(root).unwrap();
        let chosen = full
            .containers
            .values()
            .find(|container| container.path_meta == "chosen.ts")
            .unwrap();
        let target = &chosen.members[0];
        let call = checked_symbol(&full, "call");
        assert!(
            full.symbols[&call]
                .refs
                .iter()
                .any(|edge| &edge.to == target)
        );

        let mut partial = adapter.import_files(root, &["main.ts".into()]).unwrap();
        adapter
            .link_partial_import_at(&full, &mut partial, Some(&fixture.0))
            .unwrap();
        assert!(
            partial.symbols[&call]
                .refs
                .iter()
                .any(|edge| &edge.to == target)
        );
    }

    #[test]
    fn staged_tsconfig_variant_takes_precedence_over_the_checkout() {
        if available_checker().is_none() {
            eprintln!("skipping real compiler config overlay: neither tsgo nor tsc is installed");
            return;
        }
        let fixture =
            Fixture(std::env::temp_dir().join(format!("sace-ts-config-{}", std::process::id())));
        fs::create_dir(&fixture.0).unwrap();
        fs::write(
            fixture.0.join("fixture.ts"),
            "import { value } from '@project/dep';\nexport const checked: number = value;\n",
        )
        .unwrap();
        fs::write(fixture.0.join("dep.ts"), "export const value = 42;\n").unwrap();
        fs::write(
            fixture.0.join("tsconfig.json"),
            r#"{"extends":"./tsconfig.paths.json"}"#,
        )
        .unwrap();
        fs::write(
            fixture.0.join("tsconfig.paths.json"),
            r#"{"compilerOptions":{"module":"ESNext","moduleResolution":"Bundler","paths":{"@project/dep":["./dep.ts"]}}}"#,
        ).unwrap();
        let adapter = RouterAdapter::new()
            .with(
                "typescript",
                Box::new(TsAdapter::with_repo_root(fixture.0.clone())),
            )
            .with("config", Box::new(ConfigAdapter::new()));
        let snapshot = adapter
            .import_files(
                &fixture.0.to_string_lossy(),
                &[
                    "fixture.ts",
                    "dep.ts",
                    "tsconfig.json",
                    "tsconfig.paths.json",
                ]
                .map(str::to_owned),
            )
            .unwrap();
        fs::write(
            fixture.0.join("tsconfig.paths.json"),
            r#"{"compilerOptions":{"paths":{"@project/dep":["./missing.ts"]}}}"#,
        )
        .unwrap();
        let checked = checked_symbol(&snapshot, "checked");
        adapter
            .validate_scoped(&snapshot, &BTreeSet::from([checked]))
            .unwrap();
    }

    #[test]
    fn monorepo_subpaths_resolve_in_scratch_validation() {
        let Some(compiler) = available_checker() else {
            eprintln!("skipping monorepo validation: neither tsgo nor tsc is installed");
            return;
        };
        let pinned = if compiler == "tsgo" {
            Checker::Tsgo
        } else {
            Checker::Tsc
        };
        let fixture = sace_host::ScratchDir::new("sace-ts-monorepo").unwrap();
        let root = fixture.path();
        let files = [
            (
                "tsconfig.base.json",
                r#"{"compilerOptions":{"module":"ESNext","moduleResolution":"Bundler","paths":{"@org/pkg/subpath":["./libs/pkg/src/subpath.ts"]}}}"#,
            ),
            (
                "libs/app/tsconfig.json",
                r#"{"extends":"../../tsconfig.base.json"}"#,
            ),
            (
                "libs/app/src/index.ts",
                "import { value } from '@org/pkg/subpath';\nimport { exported } from '@org/pkg/exported';\nexport const checked: number = value + exported;\n",
            ),
            ("libs/pkg/src/subpath.ts", "export const value = 1;\n"),
            ("libs/pkg/src/exported.ts", "export const exported = 2;\n"),
            (
                "libs/pkg/package.json",
                r#"{"name":"@org/pkg","exports":{"./exported":"./src/exported.ts"}}"#,
            ),
        ];
        for (path, text) in files {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        fs::create_dir_all(root.join("node_modules/@org")).unwrap();
        sace_host::link_any(&root.join("libs/pkg"), &root.join("node_modules/@org/pkg")).unwrap();
        let adapter = RouterAdapter::new()
            .with(
                "typescript",
                Box::new(TsAdapter::with_repo_root(root.to_path_buf()).with_checker(pinned)),
            )
            .with("config", Box::new(ConfigAdapter::new()));
        let snapshot = adapter
            .import_files(
                &root.to_string_lossy(),
                &files.map(|(path, _)| path.to_owned()),
            )
            .unwrap();

        // The staged manifest must control package resolution even when the installed
        // workspace link leads to a different manifest on disk.
        fs::write(
            root.join("libs/pkg/package.json"),
            r#"{"name":"@org/pkg","exports":{"./exported":"./src/missing.ts"}}"#,
        )
        .unwrap();
        let checked = checked_symbol(&snapshot, "checked");
        adapter
            .validate_scoped(&snapshot, &BTreeSet::from([checked]))
            .unwrap();
    }

    /// #247: a Bun isolated install. The package's own `node_modules/react` is a relative
    /// symlink into `frontend/node_modules/.bun` (JavaScript only, no `.d.ts`), the types come
    /// from the hoisted `frontend/node_modules/@types/react`, and the package's tsconfig names
    /// them in `compilerOptions.types` (resolved from the tsconfig's own directory).
    #[cfg(unix)]
    #[allow(clippy::unwrap_used, reason = "integration test helper")]
    fn write_bun_isolated_react_workspace(root: &std::path::Path) -> &'static str {
        let frontend = root.join("frontend");
        let react = frontend.join("node_modules/.bun/react@19.2.5/node_modules/react");
        let types = frontend.join("node_modules/@types/react");
        let package = frontend.join("libs/pm/feature-workspaces");
        for directory in [
            &react,
            &types,
            &package.join("src"),
            &package.join("node_modules"),
        ] {
            fs::create_dir_all(directory).unwrap();
        }
        for (path, text) in [
            (
                react.join("package.json"),
                r#"{"name":"react","version":"19.2.5","main":"index.js","exports":{".":"./index.js","./jsx-runtime":"./jsx-runtime.js"}}"#,
            ),
            (react.join("index.js"), "module.exports = {};\n"),
            (react.join("jsx-runtime.js"), "module.exports = {};\n"),
            (
                types.join("package.json"),
                r#"{"name":"@types/react","version":"19.2.7","types":"index.d.ts"}"#,
            ),
            (
                types.join("index.d.ts"),
                "export function useState<S>(initial: S): [S, (updater: (prev: S) => S) => void];\n",
            ),
            (
                types.join("jsx-runtime.d.ts"),
                concat!(
                    "export namespace JSX {\n",
                    "    interface Element {}\n",
                    "    interface IntrinsicElements { [name: string]: Record<string, unknown> }\n",
                    "}\n",
                    "export function jsx(type: unknown, props: unknown, key?: unknown): JSX.Element;\n",
                    "export function jsxs(type: unknown, props: unknown, key?: unknown): JSX.Element;\n",
                ),
            ),
            (
                frontend.join("tsconfig.base.json"),
                r#"{"compilerOptions":{"target":"ES2022","module":"ESNext","moduleResolution":"Bundler","skipLibCheck":true}}"#,
            ),
            (
                package.join("tsconfig.json"),
                r#"{"extends":"../../../tsconfig.base.json","compilerOptions":{"strict":true,"noImplicitAny":true,"jsx":"react-jsx","types":["react"]},"include":["src"]}"#,
            ),
            (
                package.join("src/AutomationEditor.tsx"),
                concat!(
                    "import { useState } from 'react';\n",
                    "export function AutomationEditor() {\n",
                    "    const [form, setForm] = useState(0);\n",
                    "    const bump = () => setForm((previous) => previous + 1);\n",
                    "    return <button onClick={bump}>{form}</button>;\n",
                    "}\n",
                ),
            ),
        ] {
            fs::write(path, text).unwrap();
        }
        sace_host::link_any(
            std::path::Path::new("../../../../node_modules/.bun/react@19.2.5/node_modules/react"),
            &package.join("node_modules/react"),
        )
        .unwrap();
        "frontend/libs/pm/feature-workspaces/src/AutomationEditor.tsx"
    }

    /// #247: an edit beside a React-typed callback validates cleanly (no false TS7006 or
    /// TS2688), and a real type error in the same callback is still reported.
    #[cfg(unix)]
    #[test]
    fn bun_isolated_install_resolves_hoisted_react_types() {
        if available_checker().is_none() {
            eprintln!("skipping Bun isolated-install parity: neither tsgo nor tsc is installed");
            return;
        }
        let fixture =
            Fixture(std::env::temp_dir().join(format!("sace-ts-bun-{}", std::process::id())));
        let _ = fs::remove_dir_all(&fixture.0);
        let editor = write_bun_isolated_react_workspace(&fixture.0);
        let adapter = RouterAdapter::new()
            .with(
                "typescript",
                Box::new(TsAdapter::with_repo_root(fixture.0.clone())),
            )
            .with("config", Box::new(ConfigAdapter::new()));
        let paths = [
            editor,
            "frontend/libs/pm/feature-workspaces/tsconfig.json",
            "frontend/tsconfig.base.json",
        ]
        .map(str::to_owned);
        let mut snapshot = adapter
            .import_files(&fixture.0.to_string_lossy(), &paths)
            .unwrap();
        let checked = checked_symbol(&snapshot, "AutomationEditor");
        let body = snapshot.symbols[&checked].body.clone();
        snapshot.symbols.get_mut(&checked).unwrap().body =
            body.replace("previous + 1);", "previous + 1); // bench");
        adapter
            .validate_scoped(&snapshot, &BTreeSet::from([checked.clone()]))
            .unwrap();

        snapshot.symbols.get_mut(&checked).unwrap().body =
            body.replace("previous + 1);", "`${previous}`);");
        let diagnostics = adapter
            .validate_scoped(&snapshot, &BTreeSet::from([checked.clone()]))
            .unwrap_err();
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.symbol_id == checked
                    && diagnostic.line == 3
                    && diagnostic.message.contains("TS2322")),
            "{diagnostics:?}"
        );
        assert!(
            !diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("TS7006")
                    || diagnostic.message.contains("TS2688")),
            "{diagnostics:?}"
        );
    }

    /// A `tsgo` on `PATH`: the warm in-place `tsgo --lsp` check applies (#247). Behaviour the
    /// scratch fallback cannot reproduce (an untracked ambient `.d.ts` reached only through the
    /// project's `include`) is asserted only then.
    fn in_place_checker() -> bool {
        std::env::var_os("SACE_TS_LSP").is_none_or(|value| value != "0")
            && sace_host::command("tsgo")
                .arg("--version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
    }

    /// A fixture checkout of `files`, imported (only `tracked`) through a TypeScript + config
    /// router whose TypeScript adapter is rooted at the checkout.
    #[allow(clippy::unwrap_used, reason = "integration test helper")]
    fn workspace(
        label: &str,
        files: &[(&str, &str)],
        tracked: &[&str],
    ) -> (Fixture, RouterAdapter, Snapshot) {
        let fixture =
            Fixture(std::env::temp_dir().join(format!("sace-ts-{label}-{}", std::process::id())));
        let _ = fs::remove_dir_all(&fixture.0);
        for (path, text) in files {
            let path = fixture.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let adapter = RouterAdapter::new()
            .with(
                "typescript",
                Box::new(TsAdapter::with_repo_root(fixture.0.clone())),
            )
            .with("config", Box::new(ConfigAdapter::new()));
        let tracked: Vec<String> = tracked.iter().map(|path| (*path).to_owned()).collect();
        let snapshot = adapter
            .import_files(&fixture.0.to_string_lossy(), &tracked)
            .unwrap();
        (fixture, adapter, snapshot)
    }

    #[allow(clippy::unwrap_used, reason = "integration test helper")]
    fn edit(snapshot: &mut Snapshot, symbol: &SymbolId, old: &str, new: &str) {
        let body = &mut snapshot.symbols.get_mut(symbol).unwrap().body;
        assert!(body.contains(old), "{body}");
        *body = body.replace(old, new);
    }

    const STRICT: &str = r#"{"compilerOptions":{"strict":true,"target":"ES2022","module":"ESNext","moduleResolution":"Bundler","noEmit":true},"include":["src"]}"#;

    #[test]
    fn checkout_delta_opens_an_edited_dependency_of_a_checked_target() {
        if !in_place_checker() {
            eprintln!("skipping checkout delta: tsgo is not installed or LSP is disabled");
            return;
        }
        let (_fixture, adapter, mut snapshot) = workspace(
            "checkout-delta",
            &[
                ("tsconfig.json", STRICT),
                ("src/env.d.ts", "declare const LABEL: string;"),
                ("src/dep.ts", "export const value = 1;"),
                (
                    "src/main.ts",
                    "import { value } from './dep';
export function read(): number {
    return LABEL.length + value;
}",
                ),
            ],
            &["src/dep.ts", "src/main.ts", "tsconfig.json"],
        );
        let dependency = checked_symbol(&snapshot, "value");
        let checked = BTreeSet::from([checked_symbol(&snapshot, "read")]);
        let hints = ValidationHints {
            base_matches_checkout: true,
            changed_containers: Some(BTreeSet::from([snapshot.symbols[&dependency]
                .container_id
                .clone()])),
            ..ValidationHints::default()
        };
        adapter
            .validate_scoped_with_hints(&snapshot, &checked, hints.clone())
            .unwrap();

        edit(&mut snapshot, &dependency, "= 1", "= 'changed'");
        let diagnostics = adapter
            .validate_scoped_with_hints(&snapshot, &checked, hints)
            .unwrap_err();
        assert_eq!(diagnostics.len(), 1, "{diagnostics:?}");
        assert!(diagnostics[0].message.contains("TS2322"), "{diagnostics:?}");
    }

    /// #247 / #137: an ambient declaration file and a JSON module that SACE does not track are
    /// reached only through the project's own `include` and `resolveJsonModule`, exactly as the
    /// project's `tsc -p` sees them (the scratch reconstruction's `include: []` missed both).
    #[test]
    fn ambient_declarations_and_json_resolve_through_the_project_include() {
        if !in_place_checker() {
            eprintln!("skipping in-place ambient include: tsgo is not installed");
            return;
        }
        let (_fixture, adapter, mut snapshot) = workspace(
            "ambient",
            &[
                (
                    "tsconfig.json",
                    r#"{"compilerOptions":{"strict":true,"target":"ES2022","module":"ESNext","moduleResolution":"Bundler","resolveJsonModule":true,"noEmit":true},"include":["src","types"]}"#,
                ),
                (
                    "types/env.d.ts",
                    "declare const APP_NAME: string;\ndeclare module 'virtual:config' {\n    export const port: number;\n}\n",
                ),
                ("src/data.json", "{\"retries\": 3}\n"),
                (
                    "src/main.ts",
                    concat!(
                        "import data from './data.json';\n",
                        "import { port } from 'virtual:config';\n",
                        "export function describe(extra: number): string {\n",
                        "    const total = data.retries + port + extra;\n",
                        "    return `${APP_NAME}:${total}`;\n",
                        "}\n",
                    ),
                ),
            ],
            &["src/main.ts", "tsconfig.json"],
        );
        let checked = checked_symbol(&snapshot, "describe");
        edit(&mut snapshot, &checked, "+ extra;", "+ extra; // staged");
        adapter
            .validate_scoped(&snapshot, &BTreeSet::from([checked.clone()]))
            .unwrap();
        edit(
            &mut snapshot,
            &checked,
            "const total = data.retries",
            "const total: string = data.retries",
        );
        let diagnostics = adapter
            .validate_scoped(&snapshot, &BTreeSet::from([checked.clone()]))
            .unwrap_err();
        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| diagnostic.symbol_id == checked
                    && diagnostic.line == 2
                    && diagnostic.message.contains("TS2322")),
            "{diagnostics:?}"
        );
    }

    /// #137: `extends` names a shared config package inside `node_modules`; its `strict` /
    /// `noImplicitAny` apply to the staged code.
    #[test]
    fn extends_from_a_config_package_applies_its_options() {
        if available_checker().is_none() {
            eprintln!("skipping package extends: neither tsgo nor tsc is installed");
            return;
        }
        let (_fixture, adapter, mut snapshot) = workspace(
            "extends",
            &[
                (
                    "node_modules/@org/tsconfig/package.json",
                    r#"{"name":"@org/tsconfig","version":"1.0.0"}"#,
                ),
                (
                    "node_modules/@org/tsconfig/base.json",
                    r#"{"compilerOptions":{"strict":true,"noImplicitAny":true,"target":"ES2022","module":"ESNext","moduleResolution":"Bundler","types":[]}}"#,
                ),
                (
                    "tsconfig.json",
                    r#"{"extends":"@org/tsconfig/base.json","include":["src"]}"#,
                ),
                (
                    "src/math.ts",
                    "export function twice(value: number) {\n    return value * 2;\n}\n",
                ),
            ],
            &["src/math.ts", "tsconfig.json"],
        );
        let checked = checked_symbol(&snapshot, "twice");
        adapter
            .validate_scoped(&snapshot, &BTreeSet::from([checked.clone()]))
            .unwrap();
        edit(&mut snapshot, &checked, "value: number", "value");
        let diagnostics = adapter
            .validate_scoped(&snapshot, &BTreeSet::from([checked.clone()]))
            .unwrap_err();
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.symbol_id == checked
                    && diagnostic.line == 1
                    && diagnostic.message.contains("TS7006")),
            "{diagnostics:?}"
        );
    }

    /// The snapshot wins over a divergent checkout: a stale tracked file on disk is overridden
    /// by its snapshot bytes, and a file deleted in the snapshot but still on disk is gone.
    #[allow(clippy::unwrap_used, reason = "integration test helper")]
    #[test]
    fn snapshot_bytes_win_over_a_divergent_checkout() {
        if available_checker().is_none() {
            eprintln!("skipping divergent checkout: neither tsgo nor tsc is installed");
            return;
        }
        let (fixture, adapter, mut snapshot) = workspace(
            "divergent",
            &[
                ("tsconfig.json", STRICT),
                ("src/dep.ts", "export const value: number = 1;\n"),
                (
                    "src/legacy.ts",
                    "function legacyHelper(): number {\n    return 1;\n}\n",
                ),
                (
                    "src/main.ts",
                    concat!(
                        "import { value } from './dep';\n",
                        "export function read(): number {\n",
                        "    return value;\n",
                        "}\n",
                    ),
                ),
            ],
            &[
                "src/main.ts",
                "src/dep.ts",
                "src/legacy.ts",
                "tsconfig.json",
            ],
        );
        fs::write(
            fixture.0.join("src/dep.ts"),
            "export const value: string = 'stale';\n",
        )
        .unwrap();
        let checked = checked_symbol(&snapshot, "read");
        adapter
            .validate_scoped(&snapshot, &BTreeSet::from([checked.clone()]))
            .unwrap();

        edit(
            &mut snapshot,
            &checked,
            "return value;",
            "return value + legacyHelper();",
        );
        if in_place_checker() {
            // The global script is part of the real project (its `include`).
            adapter
                .validate_scoped(&snapshot, &BTreeSet::from([checked.clone()]))
                .unwrap();
        }
        let legacy = snapshot
            .containers
            .values()
            .find(|container| container.path_meta == "src/legacy.ts")
            .unwrap()
            .container_id
            .clone();
        for symbol in snapshot.symbols.values_mut() {
            if symbol.container_id == legacy {
                symbol.alive = false;
            }
        }
        let diagnostics = adapter
            .validate_scoped(&snapshot, &BTreeSet::from([checked.clone()]))
            .unwrap_err();
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.symbol_id == checked
                    && diagnostic.line == 2
                    && diagnostic.message.contains("TS2304")),
            "{diagnostics:?}"
        );
    }

    /// The warm checker keeps nothing between calls: a broken staged body fails, and the next
    /// call on the same adapter validates the clean snapshot with no diagnostics.
    #[test]
    fn consecutive_validations_do_not_leak_staged_buffers() {
        if available_checker().is_none() {
            eprintln!("skipping warm isolation: neither tsgo nor tsc is installed");
            return;
        }
        let (_fixture, adapter, clean) = workspace(
            "warm",
            &[
                ("tsconfig.json", STRICT),
                (
                    "src/shape.ts",
                    "export function area(side: number): number {\n    return side * side;\n}\n",
                ),
                (
                    "src/use.ts",
                    "import { area } from './shape';\nexport function total(): number {\n    return area(2);\n}\n",
                ),
            ],
            &["src/shape.ts", "src/use.ts", "tsconfig.json"],
        );
        let area = checked_symbol(&clean, "area");
        let total = checked_symbol(&clean, "total");
        let mut broken = clean.clone();
        edit(
            &mut broken,
            &area,
            "side: number): number",
            "side: number): string",
        );
        let diagnostics = adapter
            .validate_scoped(&broken, &BTreeSet::from([area.clone(), total.clone()]))
            .unwrap_err();
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.symbol_id == total
                    && diagnostic.message.contains("TS2322")),
            "{diagnostics:?}"
        );
        for _ in 0..2 {
            adapter
                .validate_scoped(&clean, &BTreeSet::from([area.clone(), total.clone()]))
                .unwrap();
        }
    }

    /// #247: a root module-resolution failure on an unchecked `__import_N` binding is surfaced
    /// on the checked symbol that uses it, instead of being dropped (it used to show only as
    /// downstream implicit-`any` errors, or not at all).
    #[test]
    fn a_missing_module_on_an_unchecked_import_is_reported() {
        if available_checker().is_none() {
            eprintln!("skipping hidden import error: neither tsgo nor tsc is installed");
            return;
        }
        let (_fixture, adapter, snapshot) = workspace(
            "missing-import",
            &[
                ("tsconfig.json", STRICT),
                (
                    "src/main.ts",
                    concat!(
                        "import { helper } from './missing-module';\n",
                        "export function run(value: number) {\n",
                        "    return helper(value);\n",
                        "}\n",
                    ),
                ),
            ],
            &["src/main.ts", "tsconfig.json"],
        );
        let checked = checked_symbol(&snapshot, "run");
        let diagnostics = adapter
            .validate_scoped(&snapshot, &BTreeSet::from([checked.clone()]))
            .unwrap_err();
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.symbol_id == checked
                    && diagnostic.message.starts_with("module import: TS2307:")),
            "{diagnostics:?}"
        );
    }

    /// A module the snapshot deletes but the checkout still holds is unresolvable for its
    /// importer (TS2307), never an empty stand-in module (TS2306) or its stale disk version.
    #[test]
    fn a_deleted_module_still_on_disk_does_not_resolve() {
        if available_checker().is_none() {
            eprintln!("skipping deleted module: neither tsgo nor tsc is installed");
            return;
        }
        let (fixture, adapter, mut snapshot) = workspace(
            "deleted-module",
            &[
                ("tsconfig.json", STRICT),
                ("src/dep.ts", "export const value: number = 1;\n"),
                (
                    "src/main.ts",
                    concat!(
                        "import { value } from './dep';\n",
                        "export function read(): number {\n",
                        "    return value;\n",
                        "}\n",
                    ),
                ),
            ],
            &["src/main.ts", "src/dep.ts", "tsconfig.json"],
        );
        let checked = checked_symbol(&snapshot, "read");
        adapter
            .validate_scoped(&snapshot, &BTreeSet::from([checked.clone()]))
            .unwrap();
        let dep = snapshot
            .containers
            .values()
            .find(|container| container.path_meta == "src/dep.ts")
            .unwrap()
            .container_id
            .clone();
        for symbol in snapshot.symbols.values_mut() {
            if symbol.container_id == dep {
                symbol.alive = false;
            }
        }
        assert!(fixture.0.join("src/dep.ts").is_file());
        let diagnostics = adapter
            .validate_scoped(&snapshot, &BTreeSet::from([checked.clone()]))
            .unwrap_err();
        assert!(
            diagnostics
                .iter()
                .any(|diagnostic| diagnostic.symbol_id == checked
                    && diagnostic.message.contains("TS2307")),
            "{diagnostics:?}"
        );
        assert!(
            diagnostics
                .iter()
                .all(|diagnostic| !diagnostic.message.contains("TS2306")),
            "{diagnostics:?}"
        );
    }
}

#![allow(clippy::unwrap_used, reason = "integration test helper")]

mod corpus {
    use std::fs;
    use std::path::Path;
    use std::process::Command;
    use std::sync::Arc;

    use axum::{Router, body::Body};
    use http::{Request, StatusCode};
    use http_body_util::BodyExt as _;
    use sace_server::auth::{Role, TokenStore};
    use sace_server::metrics::ServerMetrics;
    use sace_server::registry::{RegistryConfig, RepoRegistry};
    use sace_server::{AppState, ServerConfig, build_router};
    use serde_json::{Value, json};
    use tower::ServiceExt as _;

    struct Scratch(std::path::PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn output(command: &mut Command) -> Vec<u8> {
        let result = command.output().unwrap();
        assert!(
            result.status.success(),
            "{command:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        result.stdout
    }

    fn git(root: &Path, args: &[&str]) -> Vec<u8> {
        output(
            sace_host::command("git")
                .current_dir(root)
                .args(["-c", "core.autocrlf=false", "-c", "commit.gpgsign=false"])
                .args(args),
        )
    }

    struct Sgp {
        router: Router,
        token: String,
        session: Option<http::HeaderValue>,
    }

    impl Sgp {
        async fn post(&self, request: Value) -> Value {
            let mut builder = Request::post("/v1/repos/corpus/sgp")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", self.token));
            if let Some(session) = &self.session {
                builder = builder.header("x-sace-session", session);
            }
            let response = self
                .router
                .clone()
                .oneshot(builder.body(Body::from(request.to_string())).unwrap())
                .await
                .unwrap();
            let (parts, body) = response.into_parts();
            let bytes = body.collect().await.unwrap().to_bytes();
            assert_eq!(
                parts.status,
                StatusCode::OK,
                "{}",
                String::from_utf8_lossy(&bytes)
            );
            serde_json::from_slice(&bytes).unwrap()
        }

        async fn call(&self, name: &str, args: Value) -> Value {
            let pipeline = sgp_pipeline_for(name, &args);
            let reply = self.post(pipeline).await;
            sgp_extract(name, &reply)
        }
    }

    fn sgp_pipeline_for(name: &str, args: &Value) -> Value {
        let tx_id = args.get("tx_id").and_then(Value::as_u64);
        let tx_block = |id: Option<u64>| match id {
            Some(t) => json!({ "tx_id": t, "keep_tx_on_error": true }),
            None => json!({ "ref": "main", "keep_tx_on_error": true }),
        };
        match name {
            "head" => json!({ "steps": [{ "op": "head" }] }),
            "list_containers" => json!({ "steps": [{ "op": "list" }] }),
            "read_container" => {
                let mut step = json!({
                    "op": "read",
                    "targets": [args["path"]],
                    "scope": "file",
                });
                if args
                    .get("include_bodies")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    step["bodies"] = json!(true);
                }
                json!({ "steps": [step] })
            }
            "read_symbol" => json!({ "steps": [{ "op": "read", "targets": [args["symbol_id"]] }] }),
            "begin_tx" => json!({
                "tx": { "ref": args.get("ref").and_then(Value::as_str).unwrap_or("main"), "keep_tx_on_error": true },
                "steps": [{ "op": "preview" }]
            }),
            "replace_in_symbol" => json!({
                "tx": tx_block(tx_id),
                "steps": [{
                    "op": "edit",
                    "target": args["symbol_id"],
                    "old": args["old"],
                    "new": args["new"],
                }]
            }),
            "preview_tx" => json!({
                "tx": tx_block(tx_id),
                "steps": [{ "op": "preview" }]
            }),
            "commit" => json!({
                "tx": tx_block(tx_id),
                "steps": [{ "op": "commit", "message": args.get("message").and_then(Value::as_str).unwrap_or("commit") }]
            }),
            "abort" => json!({
                "tx": tx_block(tx_id),
                "steps": [{ "op": "abort" }]
            }),
            "export_git" => {
                let mut step = args.as_object().cloned().unwrap_or_default();
                step.insert("op".into(), json!("export_git"));
                json!({ "steps": [Value::Object(step)] })
            }
            other => json!({ "steps": [{ "op": other }] }),
        }
    }

    fn sgp_extract(name: &str, reply: &Value) -> Value {
        assert_eq!(reply["ok"], true, "{name}: {reply}");
        if name == "begin_tx" {
            return json!({ "tx_id": reply["result"]["tx_id"] });
        }
        let step = &reply["result"]["steps"][0]["result"];
        match name {
            "read_container" => step["containers"][0].clone(),
            "read_symbol" => step["symbols"][0].clone(),
            _ => step.clone(),
        }
    }

    fn has_ts_checker_on_path() -> bool {
        ["tsgo", "tsc"]
            .into_iter()
            .any(|bin| sace_host::resolve_program(bin, None).is_some())
    }

    struct CommentProbe<'a> {
        path: &'a str,
        snippet: &'a str,
    }

    async fn round_trip_with_adapter(
        label: &str,
        adapter_spec: &str,
        fixtures: &[(&str, &str)],
        links: &[(&str, &str)],
        target: &str,
        edit: (&str, &str),
        comment_probe: Option<CommentProbe<'_>>,
    ) {
        let (old, new) = edit;
        let shared_node_modules =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters/ts/node_modules");
        if adapter_spec == "typescript=builtin"
            && !has_ts_checker_on_path()
            && !shared_node_modules.is_dir()
        {
            eprintln!(
                "skipping {label}: neither tsgo/tsc on PATH nor {}",
                shared_node_modules.display()
            );
            return;
        }
        let scratch = Scratch(
            std::env::temp_dir().join(format!("sace-layout-{label}-{}", std::process::id())),
        );
        let root = scratch.0.join("repo");
        let data = scratch.0.join("data");
        for &(path, bytes) in fixtures {
            let file = root.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, bytes).unwrap();
        }
        for &(path, target) in links {
            let link = root.join(path);
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            sace_host::link_any(Path::new(target), &link).unwrap();
        }
        git(&root, &["init", "-q"]);
        if adapter_spec == "typescript=builtin"
            && !has_ts_checker_on_path()
            && shared_node_modules.is_dir()
        {
            let exclude = root.join(".git/info/exclude");
            let mut body = fs::read_to_string(&exclude).unwrap_or_default();
            body.push_str("\nnode_modules/\n");
            fs::write(&exclude, body).unwrap();
            sace_host::link_any(&shared_node_modules, &root.join("node_modules")).unwrap();
        }
        git(&root, &["add", "--all"]);
        git(
            &root,
            &[
                "-c",
                "user.name=Corpus",
                "-c",
                "user.email=corpus@example.test",
                "commit",
                "-qm",
                "seed",
            ],
        );

        let original = fixtures.iter().find(|(path, _)| *path == target).unwrap().1;
        assert_eq!(original.matches(old).count(), 1);
        let expected = original.replacen(old, new, 1);
        let diff_args = ["diff", "--no-ext-diff", "--no-textconv", "--binary", "HEAD"];
        fs::write(root.join(target), &expected).unwrap();
        let expected_diff = git(&root, &diff_args);
        assert!(!expected_diff.is_empty());
        fs::write(root.join(target), original).unwrap();

        let registered: Value = serde_json::from_slice(&output(
            sace_host::command(env!("CARGO_BIN_EXE_sace-server"))
                .args(["repo", "register", "--id", "corpus", "--data-dir"])
                .arg(&data)
                .arg("--root")
                .arg(&root)
                .arg("--import")
                .arg("--adapter")
                .arg(adapter_spec),
        ))
        .unwrap();
        let base = registered["imported_commit_id"].as_str().unwrap();
        let mut config = RegistryConfig::new(data.clone());
        config.compiler.max_workers = 1;
        let registry = RepoRegistry::open(config, Arc::new(sace_sgp::SystemClock)).unwrap();
        let auth = Arc::new(TokenStore::new());
        let token = auth
            .mint_token("corpus", Role::Admin, vec!["corpus".to_owned()])
            .unwrap()
            .token;
        let state = AppState::new(
            ServerConfig {
                data_dir: data,
                // Raw canonical tools: opt out of the enforced default `sgp` profile.
                ..ServerConfig::default()
            },
            auth,
            Arc::new(registry),
            Arc::new(ServerMetrics::new()),
        );
        let sgp = Sgp {
            router: build_router(state),
            token,
            session: Some(http::HeaderValue::from_static("ts-subdir-sgp-session")),
        };
        if let Some(probe) = comment_probe {
            let probe_outline = sgp
                .call("read_container", json!({"path": probe.path}))
                .await;
            assert_eq!(probe_outline["language"], "typescript", "{probe_outline}");
            let mut probe_symbol = None;
            for member in probe_outline["outline"].as_array().unwrap() {
                let id = member["symbol_id"].as_str().unwrap();
                let read = sgp.call("read_symbol", json!({"symbol_id": id})).await;
                if read["symbol"]["body"]
                    .as_str()
                    .unwrap()
                    .contains(probe.snippet)
                {
                    assert!(probe_symbol.replace(id).is_none(), "{probe_outline}");
                }
            }
            let probe_tx = sgp.call("begin_tx", json!({})).await["tx_id"]
                .as_u64()
                .unwrap();
            let commented = format!("/* layout-corpus probe */ {}", probe.snippet);
            sgp.call(
                "replace_in_symbol",
                json!({
                    "tx_id": probe_tx,
                    "symbol_id": probe_symbol.unwrap(),
                    "old": probe.snippet,
                    "new": commented,
                }),
            )
            .await;
            let probe_preview = sgp.call("preview_tx", json!({"tx_id": probe_tx})).await;
            assert_eq!(probe_preview["would_commit"], true, "{probe_preview}");
            assert_eq!(probe_preview["diagnostics"], json!([]), "{probe_preview}");
            sgp.call("abort", json!({"tx_id": probe_tx})).await;
        }

        let outline = sgp.call("read_container", json!({"path": target})).await;
        assert_eq!(outline["language"], "typescript", "{outline}");
        let mut symbol = None;
        for member in outline["outline"].as_array().unwrap() {
            let id = member["symbol_id"].as_str().unwrap();
            let read = sgp.call("read_symbol", json!({"symbol_id": id})).await;
            if read["symbol"]["body"].as_str().unwrap().contains(old) {
                assert!(symbol.replace(id).is_none(), "{outline}");
            }
        }
        let tx = sgp.call("begin_tx", json!({})).await["tx_id"]
            .as_u64()
            .unwrap();
        sgp.call(
            "replace_in_symbol",
            json!({"tx_id": tx, "symbol_id": symbol.unwrap(), "old": old, "new": new}),
        )
        .await;
        let preview = sgp.call("preview_tx", json!({"tx_id": tx})).await;
        assert_eq!(preview["would_commit"], true, "{preview}");
        assert_eq!(preview["diagnostics"], json!([]), "{preview}");
        sgp.call("commit", json!({"tx_id": tx, "message": "Update fixture"}))
            .await;
        let export = sgp
            .call(
                "export_git",
                json!({"out_dir": root, "base_ref": base, "surgical": true}),
            )
            .await;
        assert_eq!(export["files_written"], json!([target]), "{export}");
        if adapter_spec == "typescript=builtin" {
            // Built-in Oxc stores lossless trivia symbols, so full projection is already
            // byte-exact when surgical substring splicing cannot disambiguate whitespace trivia.
            assert!(
                export["spliced"] == json!([target])
                    || export["full_projection"] == json!([target]),
                "{export}"
            );
        } else {
            assert_eq!(export["spliced"], json!([target]), "{export}");
        }
        assert_eq!(git(&root, &diff_args), expected_diff);
        assert_eq!(
            git(
                &root,
                &["status", "--porcelain=v1", "--untracked-files=all"]
            ),
            format!(" M {target}\n").as_bytes()
        );
        for &(path, original) in fixtures {
            let bytes = if path == target {
                expected.as_str()
            } else {
                original
            };
            assert_eq!(
                fs::read(root.join(path)).unwrap(),
                bytes.as_bytes(),
                "{path}"
            );
        }
    }

    async fn round_trip_stdio(
        label: &str,
        fixtures: &[(&str, &str)],
        target: &str,
        old: &str,
        new: &str,
    ) {
        let adapter = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../adapters/ts/dist/index.js");
        if !adapter.is_file() {
            eprintln!(
                "skipping {label}: TypeScript adapter not built at {}",
                adapter.display()
            );
            return;
        }
        round_trip_with_adapter(
            label,
            &format!("typescript=node,{}", adapter.display()),
            fixtures,
            &[],
            target,
            (old, new),
            None,
        )
        .await;
    }

    const NESTED_TARGET: &str = "frontend/libs/a/src/math.ts";
    const NESTED_FIXTURES: &[(&str, &str)] = &[
        (
            "frontend/tsconfig.base.json",
            r#"{"compilerOptions":{"strict":true,"paths":{"@test/shim":["./tools/test-shim.d.ts"]}}}"#,
        ),
        (
            "frontend/tools/test-shim.d.ts",
            "export declare function identity(value: number): number;\n",
        ),
        (
            "frontend/libs/a/tsconfig.json",
            r#"{"extends":"../../tsconfig.base.json","include":["src"]}"#,
        ),
        (
            NESTED_TARGET,
            "import { identity } from '@test/shim';\n\nexport function total(): number {\n    return identity(2);\n}\n",
        ),
        (
            "frontend/libs/a/src/caller.ts",
            "import { total } from './math';\n\nexport function doubleTotal(): number {\n    return total() * 2;\n}\n",
        ),
    ];

    const MIXED_TARGET: &str = "packages/web/src/value.ts";
    const MIXED_FIXTURES: &[(&str, &str)] = &[
        (
            "packages/web/tsconfig.json",
            r#"{"compilerOptions":{"strict":true,"jsx":"preserve"},"include":["src"]}"#,
        ),
        (
            MIXED_TARGET,
            "export function value(): number {\n    return 2;\n}\n",
        ),
        (
            "packages/web/src/View.tsx",
            "import { value } from './value';\n\nexport function View() {\n    return <>{value()}</>;\n}\n",
        ),
        (
            "packages/legacy/tsconfig.json",
            r#"{"compilerOptions":{"allowJs":true,"checkJs":true,"jsx":"preserve"},"include":["src"]}"#,
        ),
        (
            "packages/legacy/src/label.js",
            "export function label() {\n    return 'legacy';\n}\n",
        ),
        (
            "packages/legacy/src/View.jsx",
            "import { label } from './label';\n\nexport function LegacyView() {\n    return <>{label()}</>;\n}\n",
        ),
    ];

    /// #247: a Bun isolated install. `feature-workspaces/node_modules/react` is a relative
    /// symlink into `frontend/node_modules/.bun` (JavaScript only), the types are the hoisted
    /// `frontend/node_modules/@types/react`, and the package tsconfig names them in `types`.
    const BUN_TARGET: &str = "frontend/libs/pm/feature-workspaces/src/AutomationEditor.tsx";
    const BUN_FIXTURES: &[(&str, &str)] = &[
        (".gitignore", "node_modules/\n"),
        (
            "frontend/node_modules/.bun/react@19.2.5/node_modules/react/package.json",
            r#"{"name":"react","version":"19.2.5","main":"index.js","exports":{".":"./index.js","./jsx-runtime":"./jsx-runtime.js"}}"#,
        ),
        (
            "frontend/node_modules/.bun/react@19.2.5/node_modules/react/index.js",
            "module.exports = {};\n",
        ),
        (
            "frontend/node_modules/.bun/react@19.2.5/node_modules/react/jsx-runtime.js",
            "module.exports = {};\n",
        ),
        (
            "frontend/node_modules/@types/react/package.json",
            r#"{"name":"@types/react","version":"19.2.7","types":"index.d.ts"}"#,
        ),
        (
            "frontend/node_modules/@types/react/index.d.ts",
            "export function useState<S>(initial: S): [S, (updater: (prev: S) => S) => void];\n",
        ),
        (
            "frontend/node_modules/@types/react/jsx-runtime.d.ts",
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
            "frontend/tsconfig.base.json",
            r#"{"compilerOptions":{"target":"ES2022","module":"ESNext","moduleResolution":"Bundler","skipLibCheck":true}}"#,
        ),
        (
            "frontend/libs/pm/feature-workspaces/tsconfig.json",
            r#"{"extends":"../../../tsconfig.base.json","compilerOptions":{"strict":true,"noImplicitAny":true,"jsx":"react-jsx","types":["react"]},"include":["src"]}"#,
        ),
        (
            BUN_TARGET,
            concat!(
                "import { useState } from 'react';\n\n",
                "export function AutomationEditor() {\n",
                "    const [form, setForm] = useState(0);\n",
                "    const bump = () => setForm((previous) => previous + 1);\n",
                "    return <button onClick={bump}>{form}</button>;\n",
                "}\n",
            ),
        ),
    ];
    const BUN_LINKS: &[(&str, &str)] = &[(
        "frontend/libs/pm/feature-workspaces/node_modules/react",
        "../../../../node_modules/.bun/react@19.2.5/node_modules/react",
    )];

    /// #247 / #137: an untracked, git-ignored generated ambient `.d.ts` reached only through
    /// the project's `include`, plus a JSON import. Only the in-place `tsgo --lsp` check sees
    /// the project exactly as `tsc -p` does (the scratch reconstruction used `include: []`).
    const AMBIENT_TARGET: &str = "web/src/main.ts";
    const AMBIENT_FIXTURES: &[(&str, &str)] = &[
        (".gitignore", "generated/\n"),
        (
            "web/tsconfig.json",
            r#"{"compilerOptions":{"strict":true,"target":"ES2022","module":"ESNext","moduleResolution":"Bundler","resolveJsonModule":true,"noEmit":true},"include":["src","generated"]}"#,
        ),
        // Git-ignored, so neither tracked by Git nor imported into SACE.
        (
            "web/generated/env.d.ts",
            "declare const BUILD_ID: string;\n",
        ),
        ("web/src/config.json", "{\"retries\": 3}\n"),
        (
            AMBIENT_TARGET,
            concat!(
                "import config from './config.json';\n\n",
                "export function label(attempt: number): string {\n",
                "    return `${BUILD_ID}:${attempt + config.retries}`;\n",
                "}\n",
            ),
        ),
    ];

    #[tokio::test]
    async fn untracked_ambient_include_and_json_import_resolve_in_place_builtin() {
        if sace_host::resolve_program("tsgo", None).is_none() {
            eprintln!("skipping ambient-builtin: the in-place check needs tsgo on PATH");
            return;
        }
        round_trip_with_adapter(
            "ambient-builtin",
            "typescript=builtin",
            AMBIENT_FIXTURES,
            &[],
            AMBIENT_TARGET,
            ("attempt + config.retries", "attempt * config.retries"),
            Some(CommentProbe {
                path: AMBIENT_TARGET,
                snippet: "return `${BUILD_ID}:${attempt + config.retries}`;",
            }),
        )
        .await;
    }

    #[tokio::test]
    async fn bun_isolated_install_resolves_hoisted_react_types_builtin() {
        round_trip_with_adapter(
            "bun-builtin",
            "typescript=builtin",
            BUN_FIXTURES,
            BUN_LINKS,
            BUN_TARGET,
            ("previous + 1", "previous + 2"),
            Some(CommentProbe {
                path: BUN_TARGET,
                snippet: "const bump = () => setForm((previous) => previous + 1);",
            }),
        )
        .await;
    }

    #[tokio::test]
    async fn nested_typescript_project_resolves_test_shim_builtin() {
        round_trip_with_adapter(
            "nested-builtin",
            "typescript=builtin",
            NESTED_FIXTURES,
            &[],
            NESTED_TARGET,
            ("identity(2)", "identity(7)"),
            Some(CommentProbe {
                path: "frontend/libs/a/src/caller.ts",
                snippet: "return total() * 2;",
            }),
        )
        .await;
    }

    #[tokio::test]
    async fn mixed_projects_keep_javascript_and_jsx_byte_exact_builtin() {
        round_trip_with_adapter(
            "mixed-builtin",
            "typescript=builtin",
            MIXED_FIXTURES,
            &[],
            MIXED_TARGET,
            ("return 2;", "return 7;"),
            Some(CommentProbe {
                path: "packages/legacy/src/label.js",
                snippet: "return 'legacy';",
            }),
        )
        .await;
    }

    #[tokio::test]
    async fn imported_class_methods_and_trailing_trivia_stay_byte_exact() {
        round_trip_with_adapter(
            "class-trailing-trivia-builtin",
            "typescript=builtin",
            &[
                (
                    "tsconfig.json",
                    r#"{"compilerOptions":{"strict":true,"target":"ES2022"},"include":["*.ts"]}"#,
                ),
                (
                    "edits.ts",
                    "export function left(): number { return 1; }\n\nexport function right(): number { return 2; }\n",
                ),
                (
                    "untouched.ts",
                    "export class Untouched {\n    getValue(): number {\n        return 0;\n    }\n}\n",
                ),
            ],
            &[],
            "edits.ts",
            ("return 1;", "return 3;"),
            Some(CommentProbe {
                path: "untouched.ts",
                snippet: "return 0;",
            }),
        )
        .await;
    }

    #[tokio::test]
    async fn nested_typescript_project_resolves_test_shim() {
        round_trip_stdio(
            "nested",
            NESTED_FIXTURES,
            NESTED_TARGET,
            "identity(2)",
            "identity(7)",
        )
        .await;
    }

    #[tokio::test]
    async fn mixed_projects_keep_javascript_and_jsx_byte_exact() {
        round_trip_stdio(
            "mixed",
            MIXED_FIXTURES,
            MIXED_TARGET,
            "return 2;",
            "return 7;",
        )
        .await;
    }
}

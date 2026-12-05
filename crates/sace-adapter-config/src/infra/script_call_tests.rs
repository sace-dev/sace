use super::{join_dir, script_calls};

/// `(tool, script, dir)` of every call of `script` started in `start`.
fn calls(script: &str, start: &str) -> Vec<(&'static str, String, Option<String>)> {
    script_calls(script, start)
        .into_iter()
        .map(|c| (c.tool, c.script, c.dir))
        .collect()
}

fn call(tool: &'static str, script: &str, dir: &str) -> (&'static str, String, Option<String>) {
    (tool, script.into(), Some(dir.into()))
}

#[test]
fn npm_pnpm_and_yarn_script_invocations_are_found() {
    let script = concat!(
        "npm ci --no-audit --no-fund && npm run build && npm test\n",
        "npm run-script lint -- --fix; npm start\n",
        "npm --prefix adapters/ts run build --if-present\n",
        "npm run test -w packages/a\n",
        "CI=1 npm t | tee log # npm run commented\n",
        "pnpm install && pnpm run e2e && pnpm typecheck && pnpm exec tsc && pnpm dlx x\n",
        "pnpm -C web test\n",
        "yarn && yarn add x && yarn run fmt && yarn docs --cwd ignored-later\n",
        "yarn --cwd site build\n",
        "echo \"npm run quoted\" 'npm test'\n",
        "npm run \\\n  multi\n",
    );
    assert_eq!(
        calls(script, ""),
        [
            call("npm", "build", ""),
            call("npm", "test", ""),
            call("npm", "lint", ""),
            call("npm", "start", ""),
            call("npm", "build", "adapters/ts"),
            call("npm", "test", "packages/a"),
            call("npm", "test", ""),
            call("pnpm", "e2e", ""),
            call("pnpm", "typecheck", ""),
            call("pnpm", "test", "web"),
            call("yarn", "fmt", ""),
            call("yarn", "docs", "ignored-later"),
            call("yarn", "build", "site"),
            call("npm", "multi", ""),
        ]
    );
}

#[test]
fn working_directory_and_cd_are_tracked() {
    assert_eq!(
        calls(
            "npm test\ncd ../api && npm run build\n(cd ./sub; pnpm run x)\n",
            "web/app"
        ),
        [
            call("npm", "test", "web/app"),
            call("npm", "build", "web/api"),
            call("pnpm", "x", "web/api/sub"),
        ]
    );
    assert_eq!(
        calls(
            "cd \"$DIR\" && npm test\npnpm -r run build\nnpm run lint --workspaces\n",
            ""
        ),
        [
            ("npm", "test".to_string(), None),
            ("pnpm", "build".to_string(), None),
            ("npm", "lint".to_string(), None),
        ]
    );
    assert!(calls("npm run ${{ matrix.script }}\nnpm\nnpm run\npnpm\n", "").is_empty());
    assert_eq!(join_dir("a/./b/", "../c/"), Some("a/c".into()));
    assert_eq!(join_dir("", "./"), Some(String::new()));
    assert_eq!(join_dir("a", "../.."), None);
    assert_eq!(join_dir("a", "/abs"), None);
    assert_eq!(join_dir("${{ github.workspace }}", "x"), None);
}

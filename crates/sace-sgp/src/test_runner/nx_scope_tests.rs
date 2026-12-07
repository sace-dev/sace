//! Monorepo scoping of `run_tests`: Nx projects without a `package.json` and Vitest module
//! closures.

#![allow(clippy::unwrap_used, reason = "unit test suite")]

use super::exec::package_root;
use super::{ClosureDigest, ScratchDir, TestRunSpec};
use sace_model::{Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub(super) fn put(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(path, text).unwrap();
}

/// One indexed file: its path, its source and the edges its symbol records.
pub(super) type File<'a> = (&'a str, &'a str, &'a [(&'a str, EdgeKind)]);

pub(super) const NO_REFS: &[(&str, EdgeKind)] = &[];

pub(super) fn snapshot(files: &[File<'_>]) -> Snapshot {
    let mut symbols = BTreeMap::new();
    let mut containers = BTreeMap::new();
    for (path, body, refs) in files {
        let cid = format!("c:{path}");
        let sid = format!("s:{path}");
        let language = if *path == "sace.toml" {
            "config"
        } else {
            "typescript"
        };
        let mut symbol = SymbolVersion {
            symbol_id: sid.clone(),
            alive: true,
            language: language.into(),
            kind: "function".into(),
            display_name: sid.clone(),
            namespace: "value".into(),
            container_id: cid.clone(),
            parent_id: None,
            visibility: "pub".into(),
            body: (*body).to_string(),
            doc: String::new(),
            contract: Contract::new("typescript", sid.clone()),
            refs: refs
                .iter()
                .map(|(to, kind)| DependencyEdge {
                    to: (*to).to_string(),
                    kind: kind.clone(),
                })
                .collect(),
            order_rank: 1,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        symbol.rehash();
        let mut container = Container::new(cid.clone(), language, "module", *path, false);
        container.members.push(sid.clone());
        container.rehash();
        symbols.insert(sid, symbol);
        containers.insert(cid, container);
    }
    Snapshot::from_maps(symbols, containers)
}

#[test]
fn nx_project_without_package_json_bounds_package_root() {
    let repo = ScratchDir::create().unwrap();
    let root = repo.path();
    put(root, "package.json", "{}\n");
    put(root, "libs/nx/server/project.json", "{}\n");
    put(root, "libs/vite/vitest.config.mts", "export default {};\n");
    put(root, "libs/tsc/tsconfig.json", "{}\n");
    put(root, "libs/nx/server/src/test/tsconfig.json", "{}\n");

    for (rel, expected) in [
        ("libs/nx/server/src/lib/logic/window.ts", "libs/nx/server"),
        ("libs/nx/server/src/styles/site.css", "libs/nx/server"),
        ("libs/nx/server/src/test/window.test.ts", "libs/nx/server"),
        ("libs/vite/src/a.ts", "libs/vite"),
        ("libs/tsc/src/a.ts", "libs/tsc"),
        ("scripts/tool.ts", ""),
    ] {
        assert_eq!(package_root(root, rel).as_deref(), Some(expected), "{rel}");
    }
}

#[test]
fn module_closure_follows_alias_barrels_and_ignores_member_calls() {
    const TSCONFIG: &str = r#"{
  // JSONC, as tsc accepts it
  "compilerOptions": { "paths": { "@x/ids": ["./libs/ids/src/ids.ts"], }, },
}"#;
    let build = |barrel: &str, note: &str, test_body: &str| {
        snapshot(&[
            ("tsconfig.base.json", TSCONFIG, &[]),
            (
                "libs/a/src/window.test.ts",
                test_body,
                &[("toBe/1", EdgeKind::UnresolvedMemberCall)],
            ),
            ("libs/ids/src/ids.ts", barrel, &[]),
            ("libs/ids/src/lib/id.ts", "export const id = 1;", &[]),
            ("docs/note.md", note, &[]),
        ])
    };
    let test_body = "import { id } from '@x/ids';\nexpect(id).toBe(1);";
    let spec = TestRunSpec::new(
        "vitest",
        vec!["run".into(), "libs/a/src/window.test.ts".into()],
        None,
        None,
    );
    let containers = |snap: &Snapshot| match ClosureDigest::compute(snap, false, None, &spec, false)
    {
        ClosureDigest::Scoped { containers, .. } => Some(containers),
        ClosureDigest::FullSnapshot { .. } => None,
    };
    let barrel = "export * from './lib/id';";
    let base = containers(&build(barrel, "# one", test_body)).unwrap();
    let paths: Vec<&str> = base.iter().map(|c| c.path_meta.as_str()).collect();
    assert!(paths.contains(&"libs/ids/src/ids.ts"), "{paths:?}");
    assert!(paths.contains(&"libs/ids/src/lib/id.ts"), "{paths:?}");
    assert!(!paths.contains(&"docs/note.md"), "{paths:?}");
    assert_eq!(
        containers(&build(barrel, "# two", test_body)).unwrap(),
        base
    );
    let side_effect = "export * from './lib/id';\nglobalThis.seen = true;";
    assert_ne!(
        containers(&build(side_effect, "# one", test_body)).unwrap(),
        base
    );
    for opaque in [
        "const m = await import(name);",
        "const m = require(`./${name}`);",
        "const all = import.meta.glob('./*.ts');",
        "import { gone } from './missing';",
        "import { gone } from '@/missing';",
    ] {
        assert!(
            containers(&build(barrel, "# one", opaque)).is_none(),
            "must fail closed: {opaque}"
        );
    }
}

#[test]
fn closure_includes_setup_files_mocks_and_relative_fixtures() {
    let snap = snapshot(&[
        (
            "libs/a/vitest.config.mts",
            "export default { test: { globalSetup: slow ? ['./setup/db.ts'] : [] } };",
            &[],
        ),
        ("libs/a/setup/db.ts", "export default 1;", &[]),
        (
            "libs/a/src/a.test.ts",
            "vi.mock('./clock');\nread('./fixtures/row.json');",
            &[],
        ),
        ("libs/a/src/clock.ts", "export const now = 1;", &[]),
        (
            "libs/a/src/__mocks__/clock.ts",
            "export const now = 2;",
            &[],
        ),
        ("libs/a/src/fixtures/row.json", "{}", &[]),
    ]);
    let spec = TestRunSpec::new(
        "vitest",
        [
            "run",
            "--config",
            "libs/a/vitest.config.mts",
            "libs/a/src/a.test.ts",
        ]
        .map(String::from)
        .to_vec(),
        None,
        None,
    );
    let ClosureDigest::Scoped { containers, .. } =
        ClosureDigest::compute(&snap, false, None, &spec, false)
    else {
        unreachable!("scoped closure expected");
    };
    assert_eq!(containers.len(), snap.containers.len(), "{containers:?}");
}

#[test]
fn another_projects_alias_does_not_hide_an_installed_package() {
    let repo = ScratchDir::create().unwrap();
    put(repo.path(), "node_modules/zod/index.js", "");
    let snap = snapshot(&[
        (
            "tools/tsconfig.json",
            r#"{"compilerOptions":{"paths":{"zod":["./vendor/zod"],"gone":["./vendor/gone"]}}}"#,
            &[],
        ),
        ("libs/a/a.test.ts", "import { z } from 'zod';", &[]),
        ("libs/b/b.test.ts", "import { g } from 'gone';", &[]),
    ]);
    for (target, scoped) in [("libs/a/a.test.ts", true), ("libs/b/b.test.ts", false)] {
        let spec = TestRunSpec::new("vitest", vec!["run".into(), target.into()], None, None);
        let digest = ClosureDigest::compute(&snap, false, Some(repo.path()), &spec, false);
        assert_eq!(
            matches!(digest, ClosureDigest::Scoped { .. }),
            scoped,
            "{target}"
        );
    }
}

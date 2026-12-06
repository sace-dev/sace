//! #259 over an in-process `SgpServer` with the native TypeScript adapter: a TypeScript import
//! of a module named by `[[policy.forbid_import]]` is refused with `policy_denied` by
//! `write_file`, `create_symbol` and `write_symbol` (the tx is left as it was), and an allowed
//! import still stages, validates and commits.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

use sace_adapter_ts::TsAdapter;
use sace_engine::{LanguageAdapter, MemoryStore, ObjectStore, RouterAdapter};
use sace_model::Snapshot;
use sace_sgp::{SgpServer, ToolRequest};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Stdio;

const POLICY: &str = "[policy]\n\n[[policy.forbid_import]]\nid = \"no-node-builtins\"\nfrom = [\"src/**\"]\nto = [\"node:\", \"child_process\"]\n";

/// One file per import form that names a forbidden module.
const FORBIDDEN: &[&str] = &[
    "import { inspect } from 'node:util';\n\nexport const show = (v: unknown): string => inspect(v);\n",
    "import type { InspectOptions } from 'node:util';\n\nexport type Options = InspectOptions;\n",
    "import 'node:util';\n",
    "export { inspect } from 'node:util';\n",
    "export * from 'node:util';\n",
    "import util = require('node:util');\n\nexport const show = util.inspect;\n",
    "const { execSync } = require('child_process');\n\nexport const run = execSync;\n",
    "export async function load() {\n  return import('node:util');\n}\n",
];

struct Harness {
    root: PathBuf,
    server: SgpServer,
    store: MemoryStore,
    adapter: RouterAdapter,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Harness {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "sace-ts-forbid-import-sgp-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        for (rel, text) in [
            ("sace.toml", POLICY),
            (
                "src/util.ts",
                "export function id(x: number): number {\n  return x;\n}\n",
            ),
            (
                "src/app.ts",
                "import { id } from './util';\n\nexport const one = id(1);\n",
            ),
        ] {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let adapter = RouterAdapter::new().with(
            sace_adapter_ts::LANGUAGE,
            Box::new(TsAdapter::with_repo_root(root.clone())),
        );
        let snapshot = adapter.import_repo(&root.to_string_lossy()).unwrap();
        Self {
            server: SgpServer::with_limits(3, 64, 8, 64).with_repo_root(&root),
            store: MemoryStore::init_with_root(snapshot, "main").0,
            adapter,
            root,
        }
    }

    fn tool(&mut self, tool: &str, params: Value) -> (bool, Value) {
        let response = self.server.handle(
            &mut self.store,
            &self.adapter,
            &ToolRequest {
                session_id: "agent".into(),
                tool: tool.into(),
                params,
            },
        );
        (response.ok, response.result)
    }

    fn ok(&mut self, tool: &str, params: Value) -> Value {
        let (ok, result) = self.tool(tool, params);
        assert!(ok, "{tool} failed: {result}");
        result
    }

    fn begin(&mut self) -> u64 {
        self.ok("begin_tx", json!({}))["tx_id"].as_u64().unwrap()
    }

    fn head(&self) -> Snapshot {
        let head = self.store.get_ref("main").unwrap();
        let commit = self.store.get_commit(&head).unwrap();
        self.store.get_snapshot(&commit.snapshot_id).unwrap()
    }

    fn staged(&self, tx_id: u64) -> usize {
        self.server
            .commit_engine()
            .active_tx(tx_id)
            .unwrap()
            .staged_len()
    }

    fn assert_denied(&mut self, tool: &str, params: Value, what: &str) {
        let tx_id = params["tx_id"].as_u64().unwrap();
        let before = self.staged(tx_id);
        let (ok, result) = self.tool(tool, params);
        assert!(!ok, "{tool} {what}: must be denied, got {result}");
        let text = result.to_string();
        assert!(
            text.contains("no-node-builtins") && text.contains("forbidden_import"),
            "{tool} {what}: {text}"
        );
        assert_eq!(
            self.staged(tx_id),
            before,
            "{tool} {what}: the tx is unchanged"
        );
    }
}

fn checker_available() -> bool {
    ["tsgo", "tsc"].into_iter().any(|bin| {
        sace_host::command(bin)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    })
}

#[test]
fn write_file_denies_every_forbidden_typescript_import_form() {
    let mut h = Harness::new("write-file");
    let tx_id = h.begin();
    for (n, content) in FORBIDDEN.iter().enumerate() {
        h.assert_denied(
            "write_file",
            json!({ "tx_id": tx_id, "path": format!("src/leak{n}.ts"), "content": content }),
            content,
        );
    }
    h.assert_denied(
        "write_file",
        json!({
            "tx_id": tx_id,
            "path": "src/app.ts",
            "overwrite": true,
            "content": "import { inspect } from 'node:util';\n\nexport const one = inspect(1);\n",
        }),
        "overwrite",
    );
}

#[test]
fn create_and_write_symbol_deny_forbidden_typescript_imports() {
    let mut h = Harness::new("symbols");
    let head = h.head();
    let util = head
        .containers
        .values()
        .find(|container| container.path_meta == "src/util.ts")
        .map(|container| container.container_id.clone())
        .unwrap();
    let import = head
        .live_symbols()
        .find(|(_, symbol)| symbol.kind == "import")
        .map(|(id, _)| id.clone())
        .unwrap();
    let tx_id = h.begin();
    h.assert_denied(
        "create_symbol",
        json!({ "tx_id": tx_id, "container_id": util, "body": "import { inspect } from 'node:util';" }),
        "create_symbol",
    );
    h.assert_denied(
        "write_symbol",
        json!({ "tx_id": tx_id, "symbol_id": import, "body": "import { id } from 'node:util';" }),
        "write_symbol",
    );
}

#[test]
fn allowed_typescript_imports_still_write_and_commit() {
    let mut h = Harness::new("allowed");
    let tx_id = h.begin();
    let staged = h.ok(
        "write_file",
        json!({
            "tx_id": tx_id,
            "path": "src/two.ts",
            "content": "import { id } from './util';\n\nexport const two = id(2);\n",
        }),
    );
    assert_eq!(staged["staged"], json!(true), "{staged}");
    if !checker_available() {
        eprintln!("skipping the commit half: neither tsgo nor tsc is installed");
        return;
    }
    assert_eq!(staged["advisory_diagnostics"], json!([]), "{staged}");
    h.ok("commit", json!({ "tx_id": tx_id }));
    assert!(
        h.head()
            .containers
            .values()
            .any(|container| container.path_meta == "src/two.ts")
    );
}

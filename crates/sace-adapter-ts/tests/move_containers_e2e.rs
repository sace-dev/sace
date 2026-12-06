//! End-to-end tests for TypeScript / JavaScript `plan_move_containers` and `move_containers`.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration test helpers abort on setup failure"
)]

use sace_adapter_ts::TsAdapter;
use sace_engine::{ContainerMoveRequest, LanguageAdapter, MemoryStore};
use sace_model::{Snapshot, SymbolId};
use sace_sgp::{SgpServer, ToolRequest};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct Workspace {
    dir: PathBuf,
    adapter: TsAdapter,
    store: MemoryStore,
    server: SgpServer,
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Workspace {
    fn new(name: &str, files: &[(&str, &str)]) -> Self {
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("sace-ts-move-{name}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for (rel, body) in files {
            let full = dir.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(full, body).unwrap();
        }
        let adapter = TsAdapter::with_repo_root(dir.clone());
        let snapshot = adapter.import_repo(dir.to_str().unwrap()).unwrap();
        let store = MemoryStore::init_with_root(snapshot, "main").0;
        let server = SgpServer::with_limits(3, 64, 8, 512).with_repo_root(&dir);
        Self {
            dir,
            adapter,
            store,
            server,
        }
    }

    fn tool(&mut self, tool: &str, params: Value) -> (bool, Value) {
        let resp = self.server.handle(
            &mut self.store,
            &self.adapter,
            &ToolRequest {
                session_id: "move-test".into(),
                tool: tool.into(),
                params,
            },
        );
        (resp.ok, resp.result)
    }

    fn begin(&mut self) -> u64 {
        let (ok, res) = self.tool("begin_tx", json!({}));
        assert!(ok, "begin_tx failed: {res}");
        res["tx_id"].as_u64().unwrap()
    }

    fn head_snapshot(&self) -> Snapshot {
        use sace_engine::ObjectStore;
        let head = self.store.get_ref("main").unwrap();
        let commit = self.store.get_commit(&head).unwrap();
        self.store.get_snapshot(&commit.snapshot_id).unwrap()
    }

    fn projected_files(&self) -> BTreeMap<String, String> {
        let snap = self.head_snapshot();
        let mut out = BTreeMap::new();
        for cid in snap.containers.keys() {
            let projected = self.adapter.project_container(&snap, cid).unwrap();
            for (path, text) in projected.files {
                out.insert(path, text);
            }
        }
        out
    }

    fn symbol_id_by_name(&self, name: &str) -> SymbolId {
        let snap = self.head_snapshot();
        snap.live_symbols()
            .find(|(_, sv)| sv.display_name == name)
            .map_or_else(|| panic!("symbol `{name}` not found"), |(id, _)| id.clone())
    }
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

const TSCONFIG: &str = r#"{
  "compilerOptions": {
    "target": "ES2022",
    "module": "ESNext",
    "moduleResolution": "Bundler",
    "strict": true,
    "noEmit": true
  },
  "include": ["src/**/*"]
}"#;

#[test]
fn moves_referenced_module_across_dirs_and_validates_commit() {
    let mut ws = Workspace::new(
        "cross-dir",
        &[
            ("tsconfig.json", TSCONFIG),
            (
                "src/a/helper.ts",
                "export function prefix(s: string): string {\n  return `[${s}]`;\n}\n",
            ),
            (
                "src/a/labels.ts",
                "import { prefix } from './helper';\n\nexport function makeLabel(name: string): string {\n  return prefix(name);\n}\n",
            ),
            (
                "src/consumer.ts",
                "import { makeLabel } from './a/labels';\n\nexport const LITERAL = './a/labels';\n\nexport function render(): string {\n  return makeLabel(\"ok\");\n}\n",
            ),
        ],
    );

    let orig_label_id = ws.symbol_id_by_name("makeLabel");
    let tx = ws.begin();

    // Dry-run plan stages nothing.
    let (ok, plan) = ws.tool(
        "plan_move_containers",
        json!({
            "tx_id": tx,
            "moves": [{ "from_path": "src/a/labels.ts", "to_path": "src/shared/labels.ts" }]
        }),
    );
    assert!(ok, "plan_move_containers failed: {plan}");
    assert_eq!(plan["dry_run"], json!(true));
    assert_eq!(plan["staged"], json!(false));
    assert_eq!(
        plan["plan"]["container_renames"].as_array().unwrap().len(),
        1
    );
    assert_eq!(plan["plan"]["file_rewrites"].as_array().unwrap().len(), 1);

    // Real move_containers + commit.
    let validate_now = available_checker().is_some();
    let (ok, moved) = ws.tool(
        "move_containers",
        json!({
            "tx_id": tx,
            "moves": [{ "from_path": "src/a/labels.ts", "to_path": "src/shared/labels.ts" }],
            "validate": validate_now
        }),
    );
    assert!(ok, "move_containers failed: {moved}");
    assert_eq!(moved["staged"], json!(true));

    let (ok, committed) = ws.tool("commit", json!({ "tx_id": tx, "message": "move labels" }));
    assert!(ok, "commit failed: {committed}");

    // Symbol ID preserved across container move.
    assert_eq!(ws.symbol_id_by_name("makeLabel"), orig_label_id);

    let files = ws.projected_files();
    assert!(!files.contains_key("src/a/labels.ts"));
    assert!(
        files["src/shared/labels.ts"].contains("import { prefix } from '../a/helper';"),
        "moved file outgoing import not rewritten:\n{}",
        files["src/shared/labels.ts"]
    );
    assert!(
        files["src/consumer.ts"].contains("import { makeLabel } from './shared/labels';"),
        "caller import not rewritten:\n{}",
        files["src/consumer.ts"]
    );
    // Plain string literal MUST NOT be rewritten (proves AST rewriting, not regex).
    assert!(
        files["src/consumer.ts"].contains("export const LITERAL = './a/labels';"),
        "non-import string literal was wrongly modified:\n{}",
        files["src/consumer.ts"]
    );

    if available_checker().is_some() {
        let snap = ws.head_snapshot();
        let all_ids: BTreeSet<SymbolId> = snap.live_symbols().map(|(id, _)| id.clone()).collect();
        ws.adapter.validate_scoped(&snap, &all_ids).unwrap();
    }
}

#[test]
fn co_moves_mutually_importing_files_same_and_different_dirs() {
    let mut ws = Workspace::new(
        "co-move",
        &[
            ("tsconfig.json", TSCONFIG),
            (
                "src/a/alpha.ts",
                "import { beta } from './beta';\nexport function alpha(n: number): number {\n  return n <= 0 ? 0 : beta(n - 1);\n}\n",
            ),
            (
                "src/a/beta.ts",
                "import { alpha } from './alpha';\nexport function beta(n: number): number {\n  return n <= 0 ? 1 : alpha(n - 1);\n}\n",
            ),
            (
                "src/entry.ts",
                "import { alpha } from './a/alpha';\nimport { beta } from './a/beta';\nexport const out = alpha(1) + beta(1);\n",
            ),
        ],
    );

    // Co-move to DIFFERENT directories in one batch.
    let tx = ws.begin();
    let (ok, res) = ws.tool(
        "move_containers",
        json!({
            "tx_id": tx,
            "moves": [
                { "from_path": "src/a/alpha.ts", "to_path": "src/x/alpha.ts" },
                { "from_path": "src/a/beta.ts", "to_path": "src/y/beta.ts" }
            ]
        }),
    );
    assert!(ok, "co-move failed: {res}");
    let (ok, res) = ws.tool("commit", json!({ "tx_id": tx, "message": "split co-move" }));
    assert!(ok, "commit failed: {res}");

    let files = ws.projected_files();
    assert!(files["src/x/alpha.ts"].contains("from '../y/beta'"));
    assert!(files["src/y/beta.ts"].contains("from '../x/alpha'"));
    assert!(files["src/entry.ts"].contains("from './x/alpha'"));
    assert!(files["src/entry.ts"].contains("from './y/beta'"));

    // Now co-move both back into the SAME new directory `src/shared/`.
    let tx2 = ws.begin();
    let (ok, res) = ws.tool(
        "move_containers",
        json!({
            "tx_id": tx2,
            "moves": [
                { "from_path": "src/x/alpha.ts", "to_path": "src/shared/alpha.ts" },
                { "from_path": "src/y/beta.ts", "to_path": "src/shared/beta.ts" }
            ]
        }),
    );
    assert!(ok, "re-colocate move failed: {res}");
    let (ok, res) = ws.tool("commit", json!({ "tx_id": tx2, "message": "colocate" }));
    assert!(ok, "commit failed: {res}");

    let files = ws.projected_files();
    assert!(files["src/shared/alpha.ts"].contains("from './beta'"));
    assert!(files["src/shared/beta.ts"].contains("from './alpha'"));
    assert!(files["src/entry.ts"].contains("from './shared/alpha'"));
    assert!(files["src/entry.ts"].contains("from './shared/beta'"));
}

#[test]
fn preserves_nodenext_extensions_reexports_import_type_dynamic_and_require() {
    let mut ws = Workspace::new(
        "styles",
        &[
            ("tsconfig.json", TSCONFIG),
            ("src/a/types.d.ts", "export interface Tag { id: number; }\n"),
            (
                "src/a/labels.ts",
                "export interface Label { text: string; }\nexport const DEFAULT_LABEL: Label = { text: \"hi\" };\n",
            ),
            ("src/a/esm.mts", "export const esm = 1;\n"),
            ("src/a/cjs.cts", "export const cjs = 2;\n"),
            (
                "src/barrel.ts",
                concat!(
                    "declare global { function require(id: string): unknown; }\n",
                    "import type { Label } from \"./a/labels.js\";\n",
                    "import type { Tag } from './a/types';\n",
                    "export { DEFAULT_LABEL } from './a/labels.js';\n",
                    "export * from './a/labels';\n",
                    "export { esm } from './a/esm.mjs';\n",
                    "export { cjs } from './a/cjs.cjs';\n",
                    "export type Loaded = import('./a/labels.js').Label;\n",
                    "export class Loader {\n",
                    "  async load() {\n",
                    "    return import(`./a/labels.js`);\n",
                    "  }\n",
                    "}\n",
                    "export function loadCjs() {\n",
                    "  return require('./a/cjs.cjs');\n",
                    "}\n",
                    "export function shadowed() {\n",
                    "  const require = (p: string) => p;\n",
                    "  return require('./a/labels.js');\n",
                    "}\n",
                    "export type Alias = Label & Tag;\n",
                ),
            ),
        ],
    );

    let tx = ws.begin();
    let (ok, res) = ws.tool(
        "move_containers",
        json!({
            "tx_id": tx,
            "moves": [
                { "from_path": "src/a/labels.ts", "to_path": "src/shared/labels.ts" },
                { "from_path": "src/a/esm.mts", "to_path": "src/shared/esm.mts" },
                { "from_path": "src/a/cjs.cts", "to_path": "src/shared/cjs.cts" },
                { "from_path": "src/a/types.d.ts", "to_path": "src/shared/types.d.ts" }
            ]
        }),
    );
    assert!(ok, "move failed: {res}");
    let (ok, res) = ws.tool("commit", json!({ "tx_id": tx, "message": "move styles" }));
    assert!(ok, "commit failed: {res}");

    let barrel = &ws.projected_files()["src/barrel.ts"];
    assert!(
        barrel.contains("import type { Label } from \"./shared/labels.js\";"),
        "{barrel}"
    );
    assert!(
        barrel.contains("import type { Tag } from './shared/types';"),
        "{barrel}"
    );
    assert!(
        barrel.contains("export { DEFAULT_LABEL } from './shared/labels.js';"),
        "{barrel}"
    );
    assert!(
        barrel.contains("export * from './shared/labels';"),
        "{barrel}"
    );
    assert!(
        barrel.contains("export { esm } from './shared/esm.mjs';"),
        "{barrel}"
    );
    assert!(
        barrel.contains("export { cjs } from './shared/cjs.cjs';"),
        "{barrel}"
    );
    assert!(
        barrel.contains("import('./shared/labels.js').Label"),
        "{barrel}"
    );
    assert!(
        barrel.contains("return import(`./shared/labels.js`);"),
        "{barrel}"
    );
    assert!(
        barrel.contains("return require('./shared/cjs.cjs');"),
        "{barrel}"
    );
    // Shadowed local `require` must stay untouched.
    assert!(
        barrel.contains("return require('./a/labels.js');"),
        "{barrel}"
    );
}

#[test]
fn handles_index_imports_and_sibling_collision_safely() {
    let mut ws = Workspace::new(
        "index-imports",
        &[
            ("src/a/index.ts", "export const v = 1;\n"),
            ("src/b/index.ts", "export const w = 2;\n"),
            ("src/shared.ts", "export const collision = true;\n"),
            (
                "src/consumer.ts",
                "import { v } from './a';\nimport { w } from './b';\nexport const sum = v + w;\n",
            ),
            (
                "src/clean/peer.ts",
                "import { w } from '../b';\nexport const peer = w;\n",
            ),
        ],
    );

    let tx = ws.begin();
    let (ok, res) = ws.tool(
        "move_containers",
        json!({
            "tx_id": tx,
            "moves": [
                { "from_path": "src/a/index.ts", "to_path": "src/shared/index.ts" },
                { "from_path": "src/b/index.ts", "to_path": "src/clean/index.ts" }
            ]
        }),
    );
    assert!(ok, "index move failed: {res}");
    let (ok, res) = ws.tool(
        "commit",
        json!({ "tx_id": tx, "message": "move index files" }),
    );
    assert!(ok, "commit failed: {res}");

    let files = ws.projected_files();
    // `src/shared.ts` exists, so `src/shared/index.ts` MUST NOT shorten to `./shared`!
    assert!(
        files["src/consumer.ts"].contains("import { v } from './shared/index';"),
        "{}",
        files["src/consumer.ts"]
    );
    // `src/clean.ts` does not exist, so `src/clean/index.ts` stays clean directory style `./clean`.
    assert!(
        files["src/consumer.ts"].contains("import { w } from './clean';"),
        "{}",
        files["src/consumer.ts"]
    );
    // Peer already inside `src/clean/` imports own directory index as `.`.
    assert!(
        files["src/clean/peer.ts"].contains("import { w } from '.';"),
        "{}",
        files["src/clean/peer.ts"]
    );
}

#[test]
fn reports_dynamic_import_warnings_and_supports_directory_moves() {
    let mut ws = Workspace::new(
        "dynamic-and-dir",
        &[
            ("src/mod/one.ts", "export const one = 1;\n"),
            (
                "src/mod/sub/two.ts",
                "import { one } from '../one';\nexport const two = one + 1;\n",
            ),
            (
                "src/app.ts",
                "import { two } from './mod/sub/two';\nexport async function dyn(name: string) {\n  return import(`./mod/${name}`);\n}\nexport const val = two;\n",
            ),
        ],
    );

    let tx = ws.begin();
    let (ok, res) = ws.tool(
        "move_containers",
        json!({
            "tx_id": tx,
            "moves": [{ "from_path": "src/mod", "to_path": "src/pkg" }]
        }),
    );
    assert!(ok, "directory move failed: {res}");
    let warnings = res["plan"]["dynamic_string_warnings"].as_array().unwrap();
    assert_eq!(warnings.len(), 1, "expected 1 dynamic warning: {res}");
    assert!(
        warnings[0]["snippet"]
            .as_str()
            .unwrap()
            .contains("import(`./mod/${name}`)")
    );

    let (ok, res) = ws.tool("commit", json!({ "tx_id": tx, "message": "dir move" }));
    assert!(ok, "commit failed: {res}");
    let files = ws.projected_files();
    assert!(files.contains_key("src/pkg/one.ts"));
    assert!(files.contains_key("src/pkg/sub/two.ts"));
    assert!(files["src/pkg/sub/two.ts"].contains("from '../one'"));
    assert!(files["src/app.ts"].contains("from './pkg/sub/two'"));
}

#[test]
fn rejects_invalid_and_colliding_moves_fail_closed() {
    let ws = Workspace::new(
        "fail-closed",
        &[
            ("src/a/one.ts", "export const one = 1;\n"),
            ("src/a/two.ts", "export const two = 2;\n"),
            ("src/existing.ts", "export const existing = 3;\n"),
        ],
    );
    let snap = ws.head_snapshot();
    let mv = |from: &str, to: &str| ContainerMoveRequest {
        from_path: from.into(),
        to_path: to.into(),
    };

    // Empty moves
    assert!(ws.adapter.plan_move_containers(&snap, &[]).is_err());
    // Escaping / absolute / node_modules / invalid extension / .d.ts conversion / missing / self
    for (from, to) in [
        ("src/a/one.ts", "../escape.ts"),
        ("src/a/one.ts", "/abs/one.ts"),
        ("src/a/one.ts", "node_modules/pkg/one.ts"),
        ("src/a/one.ts", "src/shared/one.txt"),
        ("src/a/one.ts", "src/shared/one.d.ts"),
        ("src/missing.ts", "src/shared/missing.ts"),
        ("src/a/one.ts", "src/a/one.ts"),
        // Collision with existing live container
        ("src/a/one.ts", "src/existing.ts"),
    ] {
        assert!(
            ws.adapter
                .plan_move_containers(&snap, &[mv(from, to)])
                .is_err(),
            "expected failure for {from} -> {to}"
        );
    }
    // Duplicate destination in one batch
    assert!(
        ws.adapter
            .plan_move_containers(
                &snap,
                &[
                    mv("src/a/one.ts", "src/shared/same.ts"),
                    mv("src/a/two.ts", "src/shared/same.ts"),
                ]
            )
            .is_err()
    );
    // Same source moved twice
    assert!(
        ws.adapter
            .plan_move_containers(
                &snap,
                &[
                    mv("src/a/one.ts", "src/shared/x.ts"),
                    mv("src/a/one.ts", "src/shared/y.ts"),
                ]
            )
            .is_err()
    );
}

//! End-to-end tests for cross-file TypeScript symbol rename across named imports,
//! aliased imports, type-only imports, barrel re-exports, local named exports, and class methods.

#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration test helpers abort on setup failure by design"
)]

use sace_adapter_config::ConfigAdapter;
use sace_adapter_ts::TsAdapter;
use sace_engine::{LanguageAdapter, MemoryStore, ObjectStore, RouterAdapter};
use sace_model::{EdgeKind, Snapshot};
use sace_sgp::{SgpServer, ToolRequest};
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

const STRICT_TSCONFIG: &str = r#"{
  "compilerOptions": {
    "target": "ES2022",
    "module": "ESNext",
    "moduleResolution": "Bundler",
    "strict": true,
    "noEmit": true
  },
  "include": ["src/**/*.ts"]
}"#;

static NEXT_FIXTURE_ID: AtomicUsize = AtomicUsize::new(0);

struct RenameFixture {
    dir: PathBuf,
    adapter: RouterAdapter,
    store: MemoryStore,
    server: SgpServer,
}

impl Drop for RenameFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl RenameFixture {
    fn new(name: &str, files: &[(&str, &str)]) -> Self {
        let id = NEXT_FIXTURE_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "sace-ts-rename-e2e-{name}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("tsconfig.json"), STRICT_TSCONFIG).unwrap();
        let mut import_paths = vec!["tsconfig.json".to_owned()];
        for (path, content) in files {
            let full = dir.join(path);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(&full, content).unwrap();
            import_paths.push((*path).to_owned());
        }
        let adapter = RouterAdapter::new()
            .with(
                "typescript",
                Box::new(TsAdapter::with_repo_root(dir.clone())),
            )
            .with("config", Box::new(ConfigAdapter::new()));
        let snapshot = adapter
            .import_files(dir.to_str().unwrap(), &import_paths)
            .unwrap();
        let (store, _) = MemoryStore::init_with_root(snapshot, "main");
        let server = SgpServer::with_limits(3, 64, 8, 512).with_repo_root(&dir);
        Self {
            dir,
            adapter,
            store,
            server,
        }
    }

    fn head_snapshot(&self) -> Snapshot {
        let head = self.store.get_ref("main").unwrap();
        let commit = self.store.get_commit(&head).unwrap();
        self.store.get_snapshot(&commit.snapshot_id).unwrap()
    }

    fn symbol_id(&self, path: &str, name: &str) -> String {
        let snap = self.head_snapshot();
        let cid = snap
            .containers
            .values()
            .find(|c| c.path_meta == path)
            .unwrap_or_else(|| panic!("missing container {path}"))
            .container_id
            .clone();
        snap.live_symbols()
            .find(|(_, sv)| sv.container_id == cid && sv.display_name == name)
            .unwrap_or_else(|| panic!("missing symbol {name} in {path}"))
            .0
            .clone()
    }

    fn project(&self, path: &str) -> String {
        let snap = self.head_snapshot();
        let cid = snap
            .containers
            .values()
            .find(|c| c.path_meta == path)
            .unwrap_or_else(|| panic!("missing container {path}"))
            .container_id
            .clone();
        self.adapter
            .project_container(&snap, &cid)
            .unwrap()
            .files
            .remove(path)
            .unwrap()
    }

    fn tool(&mut self, tool: &str, params: Value) -> (bool, Value) {
        let resp = self.server.handle(
            &mut self.store,
            &self.adapter,
            &ToolRequest {
                session_id: "rename-e2e".into(),
                tool: tool.into(),
                params,
            },
        );
        (resp.ok, resp.result)
    }

    fn rename_and_commit(&mut self, symbol_id: &str, new_name: &str) -> Value {
        let (ok, begin) = self.tool("begin_tx", json!({}));
        assert!(ok, "begin_tx failed: {begin}");
        let tx_id = begin["tx_id"].as_u64().unwrap();

        let (ok, renamed) = self.tool(
            "rename_symbol",
            json!({
                "tx_id": tx_id,
                "symbol_id": symbol_id,
                "new_name": new_name,
            }),
        );
        assert!(ok, "rename_symbol failed: {renamed}");
        let advisory = renamed["advisory_diagnostics"].as_array().unwrap();
        assert!(
            advisory.is_empty(),
            "expected zero advisory diagnostics after rename, got: {advisory:?}"
        );

        let (ok, committed) = self.tool("commit", json!({ "tx_id": tx_id }));
        assert!(ok, "commit failed after rename: {committed}");
        renamed
    }
}

#[test]
fn renames_exported_function_and_updates_cross_file_named_import() {
    let mut fixture = RenameFixture::new(
        "named-import",
        &[
            (
                "src/labels.ts",
                "export function makeLabel(text: string): string {\n  return text.trim();\n}\n",
            ),
            (
                "src/caller.ts",
                "import { makeLabel } from './labels';\n\nexport function render(value: string): string {\n  return makeLabel(value);\n}\n",
            ),
        ],
    );

    let target_id = fixture.symbol_id("src/labels.ts", "makeLabel");
    let snap = fixture.head_snapshot();
    let import_sym = snap
        .live_symbols()
        .find(|(_, sv)| sv.kind == "import")
        .map(|(_, sv)| sv)
        .unwrap();
    assert!(
        import_sym
            .refs
            .iter()
            .any(|edge| edge.to == target_id && edge.kind == EdgeKind::References),
        "import symbol must carry a resolved edge to makeLabel: {:?}",
        import_sym.refs
    );

    fixture.rename_and_commit(&target_id, "formatLabel");

    let labels = fixture.project("src/labels.ts");
    let caller = fixture.project("src/caller.ts");
    assert!(
        labels.contains("export function formatLabel(text: string): string"),
        "{labels}"
    );
    assert!(
        caller.contains("import { formatLabel } from './labels';"),
        "{caller}"
    );
    assert!(caller.contains("return formatLabel(value);"), "{caller}");

    // Verify edges remain intact after commit by chaining a second rename.
    fixture.rename_and_commit(&target_id, "buildLabel");
    let caller_after = fixture.project("src/caller.ts");
    assert!(
        caller_after.contains("import { buildLabel } from './labels';"),
        "{caller_after}"
    );
    assert!(
        caller_after.contains("return buildLabel(value);"),
        "{caller_after}"
    );
}

#[test]
fn renames_aliased_import_and_preserves_local_alias_in_caller() {
    let mut fixture = RenameFixture::new(
        "aliased-import",
        &[
            (
                "src/labels.ts",
                "export function makeLabel(text: string): string {\n  return text.toUpperCase();\n}\n",
            ),
            (
                "src/caller.ts",
                "import { makeLabel as lbl } from './labels';\n\nexport function render(makeLabel: string): string {\n  return lbl(makeLabel);\n}\n",
            ),
        ],
    );

    let target_id = fixture.symbol_id("src/labels.ts", "makeLabel");
    fixture.rename_and_commit(&target_id, "formatLabel");

    let caller = fixture.project("src/caller.ts");
    assert!(
        caller.contains("import { formatLabel as lbl } from './labels';"),
        "{caller}"
    );
    assert!(
        caller.contains("export function render(makeLabel: string): string"),
        "{caller}"
    );
    assert!(caller.contains("return lbl(makeLabel);"), "{caller}");
}

#[test]
fn renames_across_barrel_reexport_and_type_import() {
    let mut fixture = RenameFixture::new(
        "barrel-and-type",
        &[
            (
                "src/labels.ts",
                concat!(
                    "export interface LabelOptions {\n",
                    "  prefix: string;\n",
                    "}\n",
                    "export function makeLabel(text: string, opts: LabelOptions): string {\n",
                    "  return opts.prefix + text;\n",
                    "}\n",
                ),
            ),
            (
                "src/index.ts",
                concat!(
                    "export { makeLabel } from './labels';\n",
                    "export { makeLabel as publicLabel } from './labels';\n",
                    "export type { LabelOptions } from './labels';\n",
                ),
            ),
            (
                "src/consumer.ts",
                concat!(
                    "import { makeLabel, publicLabel } from './index';\n",
                    "import type { LabelOptions } from './index';\n",
                    "\n",
                    "export function run(opts: LabelOptions): string {\n",
                    "  return makeLabel('a', opts) + publicLabel('b', opts);\n",
                    "}\n",
                ),
            ),
        ],
    );

    let fn_id = fixture.symbol_id("src/labels.ts", "makeLabel");
    let ty_id = fixture.symbol_id("src/labels.ts", "LabelOptions");
    fixture.rename_and_commit(&fn_id, "formatLabel");
    fixture.rename_and_commit(&ty_id, "FormatOptions");

    let index = fixture.project("src/index.ts");
    let consumer = fixture.project("src/consumer.ts");
    assert!(
        index.contains("export { formatLabel } from './labels';"),
        "{index}"
    );
    assert!(
        index.contains("export { formatLabel as publicLabel } from './labels';"),
        "{index}"
    );
    assert!(
        index.contains("export type { FormatOptions } from './labels';"),
        "{index}"
    );
    assert!(
        consumer.contains("import { formatLabel, publicLabel } from './index';"),
        "{consumer}"
    );
    assert!(
        consumer.contains("import type { FormatOptions } from './index';"),
        "{consumer}"
    );
    assert!(
        consumer.contains("export function run(opts: FormatOptions): string"),
        "{consumer}"
    );
    assert!(
        consumer.contains("return formatLabel('a', opts) + publicLabel('b', opts);"),
        "{consumer}"
    );
}

#[test]
fn renames_local_named_export_and_class_method_caller() {
    let mut fixture = RenameFixture::new(
        "local-export-method",
        &[
            (
                "src/labels.ts",
                "function makeLabel(text: string): string {\n  return text;\n}\nexport { makeLabel };\n",
            ),
            (
                "src/caller.ts",
                concat!(
                    "import { makeLabel } from './labels';\n",
                    "\n",
                    "export class Greeter {\n",
                    "  greet(name: string): string {\n",
                    "    return makeLabel(name);\n",
                    "  }\n",
                    "}\n",
                ),
            ),
        ],
    );

    let target_id = fixture.symbol_id("src/labels.ts", "makeLabel");
    fixture.rename_and_commit(&target_id, "formatLabel");

    let labels = fixture.project("src/labels.ts");
    let caller = fixture.project("src/caller.ts");
    assert!(
        labels.contains("function formatLabel(text: string): string"),
        "{labels}"
    );
    assert!(labels.contains("export { formatLabel };"), "{labels}");
    assert!(
        caller.contains("import { formatLabel } from './labels';"),
        "{caller}"
    );
    assert!(caller.contains("return formatLabel(name);"), "{caller}");
}

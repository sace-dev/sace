use super::{DeniesFullSnapshotReads, fs, git, git_output};
use sace_adapter_md::{MarkdownAdapter, MarkdownOverlay};
use sace_adapter_ts::TsAdapter;
use sace_engine::{LanguageAdapter as _, ObjectStore as _};
use sace_host::ScratchDir;
use sace_store_sqlite::SqliteStore;
use std::path::Path;

fn commit(repo: &Path, message: &str) -> String {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-qm", message]);
    git_output(repo, &["rev-parse", "HEAD"])
}

#[test]
fn indexed_git_sync_preserves_unchanged_markdown_and_typescript_callers() {
    let scratch = ScratchDir::new("indexed-git-markdown-and-typescript").unwrap();
    let repo = scratch.path();
    git(repo, &["init", "-q", "-b", "main", "--template="]);
    git(repo, &["config", "user.name", "SACE Test"]);
    git(repo, &["config", "user.email", "sace-test@localhost"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
    fs::write(
        repo.join("tsconfig.json"),
        r#"{"compilerOptions":{"baseUrl":".","paths":{"@api":["./api.ts"]}}}"#,
    )
    .unwrap();
    fs::write(
        repo.join("api.ts"),
        "export interface Provider { run(): number; }",
    )
    .unwrap();
    fs::write(
        repo.join("caller.ts"),
        "import { Provider } from '@api'; export const invoke = (p: Provider) => p.run();",
    )
    .unwrap();
    fs::write(
        repo.join("provider.ts"),
        "export class Engine { run() { return 1; } }",
    )
    .unwrap();
    fs::write(
        repo.join("guide.md"),
        "# Guide\n\nSee `newApi` and [setup](setup.md#start).\n",
    )
    .unwrap();

    let adapter = MarkdownOverlay::new(Box::new(TsAdapter::default()), MarkdownAdapter::new());
    let base = commit(repo, "baseline");
    let mut sql = SqliteStore::open_in_memory(4).unwrap();
    let initial = adapter.import_repo(&repo.to_string_lossy()).unwrap();
    let root = sql.ensure_root(initial, "main").unwrap();
    sql.record_git_checkout_provenance(&root, &base, "")
        .unwrap();
    sql.record_git_sha(&base, &root).unwrap();
    sql.record_git_ref_cursor("main", &base, &root).unwrap();

    fs::write(
        repo.join("api.ts"),
        "export interface Provider { run(): number; }\nexport function newApi() { return 1; }",
    )
    .unwrap();
    fs::write(
        repo.join("setup.md"),
        "# Start\n\nConfigure the provider.\n",
    )
    .unwrap();
    let seeded = commit(repo, "resolve the missing name and path");
    let mut store = DeniesFullSnapshotReads(sql);
    let seeded_report = sace_git::sync_from_git(
        &mut store,
        &adapter,
        repo,
        &base,
        Some(&seeded),
        "main",
        None,
    )
    .unwrap();
    assert!(seeded_report.indexed_reconciliation);
    let seeded_graph = store.0.get_snapshot(&seeded_report.snapshot_id).unwrap();

    fs::write(
        repo.join("provider.ts"),
        "import { Provider } from '@api'; export class Engine implements Provider { run() { return 1; } }",
    )
    .unwrap();
    fs::write(
        repo.join("other.ts"),
        "export function newApi() { return 2; }",
    )
    .unwrap();
    fs::write(repo.join("setup.md"), "# Changed heading\n").unwrap();
    let updated = commit(repo, "change the hierarchy and the old Markdown targets");
    let landed = sace_git::sync_from_git(
        &mut store,
        &adapter,
        repo,
        &seeded,
        Some(&updated),
        "main",
        None,
    )
    .unwrap();
    assert!(landed.indexed_reconciliation);
    assert!(!landed.reconciled_entire_tree);

    let actual = store.0.get_snapshot(&landed.snapshot_id).unwrap();
    let expected = adapter.import_repo(&repo.to_string_lossy()).unwrap();
    assert_eq!(
        actual.live_symbols().count(),
        expected.live_symbols().count()
    );
    assert_eq!(actual.containers.len(), expected.containers.len());
    for (id, container) in &expected.containers {
        let stored = &actual.containers[id];
        assert!(
            sace_engine::slice::container_meta_eq(stored, container),
            "{id}"
        );
        assert_eq!(stored.members, container.members, "{id}");
    }
    for (id, value) in expected.live_symbols() {
        let stored = &actual.symbols[id];
        assert!(sace_engine::slice::same_record(stored, value), "{id}");
        assert_eq!(stored.source_line, value.source_line, "{id}");
    }
    for path in ["guide.md", "caller.ts"] {
        let container = actual
            .containers
            .values()
            .find(|container| container.path_meta == path)
            .unwrap();
        assert!(
            container
                .members
                .iter()
                .any(|id| actual.symbols[id].refs != seeded_graph.symbols[id].refs),
            "{path} must contain an unchanged caller whose references are updated"
        );
    }
}

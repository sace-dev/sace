use super::{DeniesFullSnapshotReads, fs, git, git_output};
use sace_adapter_ts::TsAdapter;
use sace_engine::{LanguageAdapter, ObjectStore, RouterAdapter};
use sace_git::sync_from_git;
use sace_model::EdgeKind;
use sace_store_sqlite::SqliteStore;

#[test]
fn cached_bridge_inputs_allow_return_to_a_link_stable_source_revision() {
    let scratch = sace_host::ScratchDir::new("bridge-cache-return").unwrap();
    let repo = scratch.path();
    git(repo, &["init", "-q", "-b", "main"]);
    git(repo, &["config", "user.name", "SACE Test"]);
    git(repo, &["config", "user.email", "sace-test@localhost"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
    let caller = repo.join("caller.ts");
    let write_caller = |body| {
        fs::write(
            &caller,
            format!("export function request() {{ return {body}; }}\n"),
        )
        .unwrap();
    };
    let record = |message| {
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-qm", message]);
        git_output(repo, &["rev-parse", "HEAD"])
    };
    write_caller("fetch('/items')");
    fs::write(
        repo.join("items.ts"),
        "export const items = router.get('/items', handler);\n",
    )
    .unwrap();
    let base = record("baseline");

    let adapter = RouterAdapter::new().with("typescript", Box::new(TsAdapter::default()));
    let imported = adapter.import_repo(&repo.to_string_lossy()).unwrap();
    let mut sql = SqliteStore::open_in_memory(4).unwrap();
    let initial = sql.ensure_root(imported, "main").unwrap();
    sql.record_git_checkout_provenance(&initial, &base, "")
        .unwrap();
    sql.record_git_sha(&base, &initial).unwrap();
    sql.record_git_ref_cursor("main", &base, &initial).unwrap();
    let mut store = DeniesFullSnapshotReads(sql);
    let run = |store: &mut DeniesFullSnapshotReads, from: &str, to: &str| {
        let report = sync_from_git(store, &adapter, repo, from, Some(to), "main", None).unwrap();
        assert!(!report.reconciled_entire_tree);
        report
    };

    fs::write(
        repo.join("other.ts"),
        "export const other = router.get('/other', handler);\n",
    )
    .unwrap();
    let a = record("seed the bridge cache");
    assert!(run(&mut store, &base, &a).indexed_reconciliation);

    write_caller("(fetch('/items'))");
    let b = record("retain the same bridge inputs");
    assert!(!run(&mut store, &a, &b).indexed_reconciliation);
    let expected = adapter.import_repo(&repo.to_string_lossy()).unwrap();

    write_caller("fetch('/other')");
    let c = record("change the bridge input");
    assert!(run(&mut store, &b, &c).indexed_reconciliation);
    let returned = run(&mut store, &c, &b);
    assert!(returned.indexed_reconciliation);

    let snapshot = store.0.get_snapshot(&returned.snapshot_id).unwrap();
    let request = expected
        .live_symbols()
        .find(|(_, symbol)| symbol.display_name == "request")
        .unwrap()
        .1;
    assert!(request.refs.iter().any(|edge| {
        edge.kind == EdgeKind::CrossLangContract
            && expected.symbols[&edge.to].display_name == "items"
    }));
    let restored = &snapshot.symbols[&request.symbol_id];
    assert!(sace_engine::slice::same_record(restored, request));
    assert_eq!(restored.source_line, request.source_line);
    assert!(restored.body.contains("(fetch('/items'))"));
}

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "unit test suite")]

use super::local_export::{LocalPrManifest, load_and_plan_offline, validate_export_rel_path};
use super::{ExportPrRequest, GitTarget, export_pr};
use sace_adapter_py::PyAdapter;
use sace_engine::slice::PROJECTION_SLICE_MIN_CONTAINERS;
use sace_engine::{MemoryStore, ObjectStore};
use sace_model::{Commit, Container, Contract, Snapshot, SymbolVersion};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        loop {
            let id = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "sace-local-export-{tag}-{}-{id}",
                std::process::id()
            ));
            if fs::create_dir(&path).is_ok() {
                return Self(path);
            }
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn add_py_fn(snapshot: &mut Snapshot, path: &str, name: &str, body: &str) {
    let cid = format!("ctr_py_{path}");
    let sid = format!("sym_py_{path}__{name}");
    let ctr = snapshot
        .containers
        .entry(cid.clone())
        .or_insert_with(|| Container::new(&cid, "python", "module", path, false));
    if !ctr.members.contains(&sid) {
        ctr.members.push(sid.clone());
    }
    ctr.rehash();
    let mut sv = SymbolVersion {
        symbol_id: sid.clone(),
        alive: true,
        language: "python".into(),
        kind: "function".into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: cid,
        parent_id: None,
        visibility: "public".into(),
        contract: Contract::new("python", format!("def {name}()")),
        body: body.into(),
        doc: String::new(),
        refs: BTreeSet::new(),
        order_rank: 0,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    };
    sv.rehash();
    snapshot.symbols.insert(sid, sv);
    snapshot.compute_id();
}

fn commit_snapshot(
    store: &mut MemoryStore,
    parent: &str,
    agent: &str,
    message: &str,
    snap: Snapshot,
) -> String {
    let parent_seq = store.get_commit(parent).expect("get parent").seq;
    let snapshot_id = store.put_snapshot(snap).expect("put snapshot");
    let seq = parent_seq + 1;
    let commit = Commit {
        commit_id: format!("commit_{seq}"),
        parents: vec![parent.to_owned()],
        snapshot_id,
        agent_id: agent.to_owned(),
        seq,
        written_symbols: BTreeSet::new(),
        message: Some(message.to_owned()),
        timestamp_ms: Some(1),
    };
    let cid = store.put_commit(commit).expect("put commit");
    store
        .cas_ref("main", Some(parent), cid.clone())
        .expect("advance main");
    cid
}

fn fixture_two_agents() -> (MemoryStore, String, String, String) {
    let mut base = Snapshot::default();
    // @sace-calls add_py_fn
    add_py_fn(
        &mut base,
        "base.py",
        "base_fn",
        "def base_fn():\n    return 0\n",
    );
    let (mut store, c0) = MemoryStore::init_with_root(base.clone(), "main");

    let mut s1 = base.clone();
    add_py_fn(&mut s1, "alpha.py", "alpha", "def alpha():\n    return 1\n");
    // @sace-calls commit_snapshot
    let c1 = commit_snapshot(&mut store, &c0, "agent-a", "add alpha", s1.clone());

    let mut s2 = s1;
    add_py_fn(&mut s2, "beta.py", "beta", "def beta():\n    return 2\n");
    let c2 = commit_snapshot(&mut store, &c1, "agent-b", "add beta", s2);

    (store, c0, c1, c2)
}

#[test]
fn validate_export_rel_path_enforces_cross_platform_safety() {
    for ok in [
        "src/lib.rs",
        "nested/dir/file.py",
        "README.md",
        "con_helper.rs",
        "a/b/c.test.ts",
    ] {
        assert!(validate_export_rel_path(ok).is_ok(), "expected ok: {ok}");
    }

    for bad in [
        "",
        "/etc/passwd",
        "\\windows\\system32",
        "a\\b.rs",
        "C:foo.rs",
        "C:/foo.rs",
        "\\\\server\\share\\file",
        "a/./b.rs",
        "a/../b.rs",
        "../escape.rs",
        "a//b.rs",
        "dir/",
        "dir/file.",
        "dir/file ",
        "dir /file.rs",
        "dir./file.rs",
        ".git/config",
        "sub/.GIT/HEAD",
        "a<b.rs",
        "a>b.rs",
        "a:b.rs",
        "a\"b.rs",
        "a|b.rs",
        "a?b.rs",
        "a*b.rs",
        "bad\x01name.rs",
        "bad\0name.rs",
        "CON",
        "con.txt",
        "src/PRN.rs",
        "aux.tar.gz",
        "nul",
        "com1.py",
        "COM9",
        "lpt1.md",
        "LPT9.txt",
    ] {
        assert!(
            validate_export_rel_path(bad).is_err(),
            "expected error for unsafe path: {bad:?}"
        );
    }
}

#[test]
fn offline_single_slice_export_projects_tree_manifest_and_receipts() {
    // @sace-calls fixture_two_agents
    let (mut store, c0, _c1, c2) = fixture_two_agents();
    let adapter = PyAdapter::new();
    let tmp = TempDir::new("single");
    let out_dir = tmp.0.join("pr-out");

    let req = ExportPrRequest {
        export_dir: Some(out_dir.to_string_lossy().into_owned()),
        title: Some("Local single slice".into()),
        draft: true,
        ..ExportPrRequest::default()
    };
    let report = export_pr(
        &mut store,
        &adapter,
        Path::new(""),
        &req,
        &GitTarget::default(),
    )
    .expect("offline local export");

    assert!(!report.dry_run);
    assert!(!report.pushed);
    assert_eq!(report.base_commit_id, c0);
    assert_eq!(report.target_commit_id, c2);
    assert_eq!(report.slices.len(), 1);
    assert!(report.receipts_recorded >= 2);
    assert_eq!(
        report.export_dir.as_deref(),
        Some(out_dir.to_string_lossy().as_ref())
    );
    assert!(out_dir.join("base.py").is_file());
    assert!(out_dir.join("alpha.py").is_file());
    assert!(out_dir.join("beta.py").is_file());

    let manifest_path = out_dir.join("sace-pr.json");
    assert_eq!(
        report.manifest_path.as_deref(),
        Some(manifest_path.to_string_lossy().as_ref())
    );
    let manifest: LocalPrManifest =
        serde_json::from_slice(&fs::read(&manifest_path).expect("read manifest"))
            .expect("parse manifest");
    assert_eq!(manifest.kind, "sace-pr-export");
    assert_eq!(manifest.schema_version, 1);
    assert_eq!(manifest.title, "Local single slice");
    assert!(manifest.draft);
    assert!(!manifest.stacked);
    assert_eq!(manifest.slices.len(), 1);
    assert_eq!(manifest.slices[0].dir, ".");

    // Re-exporting over an existing managed export_dir replaces it cleanly.
    let report2 = export_pr(
        &mut store,
        &adapter,
        Path::new(""),
        &req,
        &GitTarget::default(),
    )
    .expect("re-export over managed dir");
    assert_eq!(report2.slices.len(), 1);
    assert!(manifest_path.is_file());
}

#[test]
fn offline_selective_commits_and_agent_exclude_unrelated_work() {
    let (mut store, _c0, _c1, c2) = fixture_two_agents();
    let adapter = PyAdapter::new();
    let tmp = TempDir::new("select");

    let by_commits = tmp.0.join("by-commits");
    let commits_req = ExportPrRequest {
        export_dir: Some(by_commits.to_string_lossy().into_owned()),
        commits: Some(vec![c2]),
        ..ExportPrRequest::default()
    };
    let commits_report = export_pr(
        &mut store,
        &adapter,
        Path::new(""),
        &commits_req,
        &GitTarget::default(),
    )
    .expect("commits selection");
    assert_eq!(commits_report.slices.len(), 1);
    assert!(by_commits.join("base.py").is_file());
    assert!(by_commits.join("beta.py").is_file());
    assert!(!by_commits.join("alpha.py").exists());

    let by_agent = tmp.0.join("by-agent");
    let agent_req = ExportPrRequest {
        export_dir: Some(by_agent.to_string_lossy().into_owned()),
        agent: Some("agent-a".into()),
        ..ExportPrRequest::default()
    };
    let agent_report = export_pr(
        &mut store,
        &adapter,
        Path::new(""),
        &agent_req,
        &GitTarget::default(),
    )
    .expect("agent selection");
    assert_eq!(agent_report.slices.len(), 1);
    assert!(by_agent.join("base.py").is_file());
    assert!(by_agent.join("alpha.py").is_file());
    assert!(!by_agent.join("beta.py").exists());
}

#[test]
fn offline_stacked_export_writes_numbered_slice_dirs_and_manifest() {
    let (mut store, _c0, _c1, _c2) = fixture_two_agents();
    let adapter = PyAdapter::new();
    let tmp = TempDir::new("stacked");
    let out_dir = tmp.0.join("stack-out");

    let req = ExportPrRequest {
        export_dir: Some(out_dir.to_string_lossy().into_owned()),
        stack: true,
        title: Some("Stacked local export".into()),
        ..ExportPrRequest::default()
    };
    let report = export_pr(
        &mut store,
        &adapter,
        Path::new(""),
        &req,
        &GitTarget::default(),
    )
    .expect("stacked local export");
    assert_eq!(report.slices.len(), 2);
    assert_eq!(report.slices[0].branch, "slice-01");
    assert_eq!(report.slices[1].branch, "slice-02");
    assert_eq!(report.slices[1].base_branch, "slice-01");

    assert!(out_dir.join("slice-01").is_dir());
    assert!(out_dir.join("slice-02").is_dir());
    assert!(out_dir.join("slice-02/alpha.py").is_file());
    assert!(out_dir.join("slice-02/beta.py").is_file());

    let manifest: LocalPrManifest = serde_json::from_slice(
        &fs::read(out_dir.join("sace-pr.json")).expect("read stack manifest"),
    )
    .expect("parse stack manifest");
    assert!(manifest.stacked);
    assert_eq!(manifest.slices.len(), 2);
    assert_eq!(manifest.slices[0].dir, "slice-01");
    assert_eq!(manifest.slices[1].dir, "slice-02");
}

#[test]
fn dry_run_does_not_write_to_disk() {
    let (mut store, _c0, _c1, _c2) = fixture_two_agents();
    let adapter = PyAdapter::new();
    let tmp = TempDir::new("dry");
    let out_dir = tmp.0.join("never-created");

    let req = ExportPrRequest {
        export_dir: Some(out_dir.to_string_lossy().into_owned()),
        dry_run: true,
        ..ExportPrRequest::default()
    };
    let report = export_pr(
        &mut store,
        &adapter,
        Path::new(""),
        &req,
        &GitTarget::default(),
    )
    .expect("dry run");
    assert!(report.dry_run);
    assert_eq!(report.receipts_recorded, 0);
    assert!(report.manifest_path.is_none());
    assert_eq!(report.slices.len(), 1);
    assert!(!out_dir.exists());
}

#[test]
fn local_export_enforces_flag_target_and_safety_guards() {
    let (mut store, _c0, c1, c2) = fixture_two_agents();
    let adapter = PyAdapter::new();
    let tmp = TempDir::new("guards");

    for req in [
        ExportPrRequest {
            export_dir: Some(tmp.0.join("p").to_string_lossy().into_owned()),
            push: true,
            ..ExportPrRequest::default()
        },
        ExportPrRequest {
            export_dir: Some(tmp.0.join("o").to_string_lossy().into_owned()),
            open_pr: true,
            ..ExportPrRequest::default()
        },
        ExportPrRequest {
            export_dir: Some(tmp.0.join("b").to_string_lossy().into_owned()),
            commits: Some(vec![c1]),
            agent: Some("agent-a".into()),
            ..ExportPrRequest::default()
        },
        ExportPrRequest {
            export_dir: Some("  ".into()),
            ..ExportPrRequest::default()
        },
    ] {
        assert!(
            export_pr(
                &mut store,
                &adapter,
                Path::new(""),
                &req,
                &GitTarget::default()
            )
            .is_err()
        );
    }

    let repo_root = tmp.0.join("repo");
    fs::create_dir(&repo_root).expect("create repo root");
    let req_root = ExportPrRequest {
        export_dir: Some(repo_root.to_string_lossy().into_owned()),
        ..ExportPrRequest::default()
    };
    let err = export_pr(
        &mut store,
        &adapter,
        &repo_root,
        &req_root,
        &GitTarget::default(),
    )
    .expect_err("must refuse repo root");
    assert!(err.to_string().contains("repository root"), "{err}");

    let unmanaged = tmp.0.join("unmanaged");
    fs::create_dir(&unmanaged).expect("create unmanaged");
    fs::write(unmanaged.join("notes.txt"), "keep me").expect("write note");
    let req_unmanaged = ExportPrRequest {
        export_dir: Some(unmanaged.to_string_lossy().into_owned()),
        ..ExportPrRequest::default()
    };
    assert!(
        export_pr(
            &mut store,
            &adapter,
            Path::new(""),
            &req_unmanaged,
            &GitTarget::default()
        )
        .is_err()
    );
    assert_eq!(
        fs::read_to_string(unmanaged.join("notes.txt")).unwrap(),
        "keep me"
    );

    let file_target = tmp.0.join("plain.txt");
    fs::write(&file_target, "data").expect("write plain");
    let req_file = ExportPrRequest {
        export_dir: Some(file_target.to_string_lossy().into_owned()),
        ..ExportPrRequest::default()
    };
    assert!(
        export_pr(
            &mut store,
            &adapter,
            Path::new(""),
            &req_file,
            &GitTarget::default()
        )
        .is_err()
    );

    store
        .cas_ref("origin-main", None, c2)
        .expect("set origin-main");
    let req_same = ExportPrRequest {
        export_dir: Some(tmp.0.join("noop").to_string_lossy().into_owned()),
        ..ExportPrRequest::default()
    };
    let err = export_pr(
        &mut store,
        &adapter,
        Path::new(""),
        &req_same,
        &GitTarget::default(),
    )
    .expect_err("must refuse base == target");
    assert!(err.to_string().contains("no changes to export"), "{err}");
}

#[test]
#[cfg(unix)]
fn local_export_refuses_symlink_destination() {
    let (mut store, _c0, _c1, _c2) = fixture_two_agents();
    let adapter = PyAdapter::new();
    let tmp = TempDir::new("symlink");
    let real_dir = tmp.0.join("real");
    fs::create_dir(&real_dir).expect("create real dir");
    let link = tmp.0.join("link-out");
    sace_host::link_any(&real_dir, &link).expect("create symlink");
    let req = ExportPrRequest {
        export_dir: Some(link.to_string_lossy().into_owned()),
        ..ExportPrRequest::default()
    };
    let err = export_pr(
        &mut store,
        &adapter,
        Path::new(""),
        &req,
        &GitTarget::default(),
    )
    .expect_err("must refuse symlink export_dir");
    assert!(err.to_string().contains("symlink"), "{err}");
}

#[test]
fn local_export_rejects_parent_dir_traversal_without_mutating_disk() {
    let (mut store, _c0, _c1, _c2) = fixture_two_agents();
    let adapter = PyAdapter::new();
    let tmp = TempDir::new("parent-dir");

    let repo_root = tmp.0.join("repo");
    fs::create_dir(&repo_root).expect("create repo root");
    let repo_escape = format!("{}/nonexistent/..", repo_root.display());
    let req_repo = ExportPrRequest {
        export_dir: Some(repo_escape),
        ..ExportPrRequest::default()
    };
    let err = export_pr(
        &mut store,
        &adapter,
        &repo_root,
        &req_repo,
        &GitTarget::default(),
    )
    .expect_err("must reject repo/nonexistent/..");
    assert!(err.to_string().contains(".."), "{err}");
    assert!(
        !repo_root.join("nonexistent").exists(),
        "must not create intermediate directory inside repo_root"
    );

    let unmanaged = tmp.0.join("unmanaged");
    fs::create_dir(&unmanaged).expect("create unmanaged dir");
    fs::write(unmanaged.join("keep.txt"), "safe").expect("write sentinel");
    let unmanaged_escape = format!("{}/nonexistent/..", unmanaged.display());
    let req_unmanaged = ExportPrRequest {
        export_dir: Some(unmanaged_escape),
        ..ExportPrRequest::default()
    };
    let err = export_pr(
        &mut store,
        &adapter,
        Path::new(""),
        &req_unmanaged,
        &GitTarget::default(),
    )
    .expect_err("must reject unmanaged/nonexistent/..");
    assert!(err.to_string().contains(".."), "{err}");
    assert!(
        !unmanaged.join("nonexistent").exists(),
        "must not create intermediate directory inside unmanaged dir"
    );
    assert_eq!(
        fs::read_to_string(unmanaged.join("keep.txt")).unwrap(),
        "safe"
    );
}

#[test]
#[cfg(unix)]
fn local_export_refuses_symlinked_ancestor_pointing_to_repo_root() {
    let (mut store, _c0, _c1, _c2) = fixture_two_agents();
    let adapter = PyAdapter::new();
    let tmp = TempDir::new("symlink-ancestor");

    let repo_root = tmp.0.join("repo");
    fs::create_dir(&repo_root).expect("create repo root");
    let link = tmp.0.join("repo-link");
    sace_host::link_any(&repo_root, &link).expect("create symlink to repo_root");

    let target = link.join("out");
    let req = ExportPrRequest {
        export_dir: Some(target.to_string_lossy().into_owned()),
        ..ExportPrRequest::default()
    };
    let err = export_pr(
        &mut store,
        &adapter,
        &repo_root,
        &req,
        &GitTarget::default(),
    )
    .expect_err("must reject export_dir through symlinked ancestor into repo_root");
    assert!(err.to_string().contains("repository root"), "{err}");
    assert!(
        !repo_root.join("out").exists(),
        "must not write inside repo_root via symlinked ancestor"
    );
}

fn fixture_large_stack_with_rename_and_delete(total: usize) -> (MemoryStore, String) {
    let mut base = Snapshot::default();
    for i in 0..total {
        // @sace-calls add_py_fn
        add_py_fn(
            &mut base,
            &format!("m{i:02}.py"),
            &format!("fn_{i:02}"),
            &format!("def fn_{i:02}():\n    return {i}\n"),
        );
    }
    let (mut store, c0) = MemoryStore::init_with_root(base.clone(), "main");

    let mut s1 = base;
    add_py_fn(&mut s1, "m01.py", "fn_01", "def fn_01():\n    return 101\n");
    {
        let ctr = s1.containers.get_mut("ctr_py_m05.py").unwrap();
        ctr.path_meta = "m05_renamed.py".into();
        ctr.rehash();
        let sv = s1.symbols.get_mut("sym_py_m05.py__fn_05").unwrap();
        sv.body = "def fn_05():\n    return 105\n".into();
        sv.rehash();
        s1.compute_id();
    }
    // @sace-calls commit_snapshot
    let c1 = commit_snapshot(
        &mut store,
        &c0,
        "agent-a",
        "edit m01 and rename m05",
        s1.clone(),
    );

    let mut s2 = s1;
    add_py_fn(&mut s2, "m02.py", "fn_02", "def fn_02():\n    return 202\n");
    {
        let sv = s2.symbols.get_mut("sym_py_m06.py__fn_06").unwrap();
        sv.alive = false;
        sv.rehash();
        s2.containers.remove("ctr_py_m06.py");
        s2.compute_id();
    }
    let c2 = commit_snapshot(&mut store, &c1, "agent-b", "edit m02 and delete m06", s2);
    (store, c2)
}

fn assert_file_contains(dir: &Path, rel: &str, needle: &str) {
    let content = fs::read_to_string(dir.join(rel)).unwrap();
    assert!(
        content.contains(needle),
        "{rel} missing `{needle}`: {content:?}"
    );
}

#[test]
fn offline_stacked_export_large_repo_uses_view_mode_losslessly() {
    let total = PROJECTION_SLICE_MIN_CONTAINERS + 16;
    // @sace-calls fixture_large_stack_with_rename_and_delete
    let (mut store, c2) = fixture_large_stack_with_rename_and_delete(total);
    let adapter = PyAdapter::new();
    let tmp = TempDir::new("large-view");
    let out_dir = tmp.0.join("stack-view-out");
    let req = ExportPrRequest {
        export_dir: Some(out_dir.to_string_lossy().into_owned()),
        stack: true,
        groups: Some(vec![
            vec!["m01.py".into(), "m05_renamed.py".into()],
            vec!["m02.py".into(), "m06.py".into()],
        ]),
        title: Some("Large stacked local export".into()),
        ..ExportPrRequest::default()
    };

    let (_base_cid, _base_sha, planned_base, _planned_target, plan) = load_and_plan_offline(
        &store,
        &adapter,
        "main",
        &c2,
        &req,
        &GitTarget::default(),
        None,
    )
    .expect("plan large offline stack");
    assert_eq!(plan.slices.len(), 2);
    for slice in &plan.slices {
        assert!(
            slice.snapshot.symbols.len() < planned_base.symbols.len() / 2,
            "slice {} retained {} of {} symbols; expected slim view mode",
            slice.index,
            slice.snapshot.symbols.len(),
            planned_base.symbols.len()
        );
    }

    let report = export_pr(
        &mut store,
        &adapter,
        Path::new(""),
        &req,
        &GitTarget::default(),
    )
    .expect("export large stacked PR");
    assert_eq!(report.slices.len(), 2);
    assert!(report.receipts_recorded >= 3);

    // Slice 1: m01 edited, m05 renamed to m05_renamed, m02/m06/unchanged intact.
    let s1_dir = out_dir.join("slice-01");
    // @sace-calls assert_file_contains
    assert_file_contains(&s1_dir, "m01.py", "return 101");
    assert_file_contains(&s1_dir, "m05_renamed.py", "return 105");
    assert!(!s1_dir.join("m05.py").exists());
    assert_file_contains(&s1_dir, "m02.py", "return 2");
    assert_file_contains(&s1_dir, "m06.py", "return 6");
    for unchanged in [0usize, 40, total - 1] {
        assert_file_contains(
            &s1_dir,
            &format!("m{unchanged:02}.py"),
            &format!("return {unchanged}"),
        );
    }

    // Slice 2: preserves slice 1 edits, applies m02 edit and m06 delete, keeps unchanged files.
    let s2_dir = out_dir.join("slice-02");
    assert_file_contains(&s2_dir, "m01.py", "return 101");
    assert_file_contains(&s2_dir, "m05_renamed.py", "return 105");
    assert!(!s2_dir.join("m05.py").exists());
    assert_file_contains(&s2_dir, "m02.py", "return 202");
    assert!(!s2_dir.join("m06.py").exists());
    for unchanged in [0usize, 40, total - 1] {
        assert_file_contains(
            &s2_dir,
            &format!("m{unchanged:02}.py"),
            &format!("return {unchanged}"),
        );
    }

    let manifest: LocalPrManifest = serde_json::from_slice(
        &fs::read(out_dir.join("sace-pr.json")).expect("read stack manifest"),
    )
    .expect("parse stack manifest");
    assert!(manifest.stacked);
    assert_eq!(manifest.slices.len(), 2);
    assert!(
        manifest.slices[0]
            .files_written
            .contains(&"m01.py".to_owned())
    );
    assert!(
        manifest.slices[0]
            .files_written
            .contains(&"m05_renamed.py".to_owned())
    );
    assert!(
        manifest.slices[0]
            .files_deleted
            .contains(&"m05.py".to_owned())
    );
    assert!(
        manifest.slices[1]
            .files_written
            .contains(&"m02.py".to_owned())
    );
    assert!(
        manifest.slices[1]
            .files_deleted
            .contains(&"m06.py".to_owned())
    );
}

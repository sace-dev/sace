//! Deterministic simulation tests for issue #307: fail-closed surgical export (base-SHA check,
//! splice-miss zero-write refusal, brand-new file creation, base-anchored branch export) and
//! Postmortem #15 (`import_merge_base` stale `refs/sace/remotes/*` shadowing).

use sace_engine::{CompatClass, LanguageAdapter, ObjectStore, ParsedSymbol, SoundnessMode};
use sace_git::pr::{GitTarget, import_merge_base, with_import_baseline};
use sace_git::{export_branch_anchored, export_surgical, export_surgical_verified};
use sace_model::{
    Commit, Container, ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolMapEntry, SymbolVersion,
};
use sace_sgp::{SgpServer, ToolRequest};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Hermetic multi-symbol `.py` adapter for deterministic simulation: each blank-line-separated
/// `def <name>(): ...` block is one symbol with exact byte spans in `SymbolMapEntry`.
#[derive(Debug, Default)]
struct MultiSymAdapter;

impl MultiSymAdapter {
    fn parse_file_blocks(rel: &str, text: &str) -> (Container, Vec<SymbolVersion>) {
        let slug: String = rel
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect();
        let cid = format!("ctr_dst_{slug}");
        let mut ctr = Container::new(cid.clone(), "python", "python", rel, true);
        let mut syms = Vec::new();
        for (idx, block) in text.split("\n\n").enumerate() {
            let trimmed = block.trim();
            if trimmed.is_empty() {
                continue;
            }
            let name = trimmed
                .strip_prefix("def ")
                .and_then(|rest| rest.split('(').next())
                .unwrap_or("anon")
                .trim()
                .to_owned();
            let sid = format!("sym_dst_{slug}__{name}");
            let mut sv = SymbolVersion {
                symbol_id: sid.clone(),
                alive: true,
                language: "python".into(),
                kind: "function".into(),
                display_name: name.clone(),
                namespace: "value".into(),
                container_id: cid.clone(),
                parent_id: None,
                visibility: "public".into(),
                doc: String::new(),
                body: format!("{trimmed}\n"),
                contract: Contract::new("python", format!("def {name}()")),
                refs: BTreeSet::new(),
                order_rank: u64::try_from(idx + 1).unwrap() * 1024,
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
                source_line: Some(1),
            };
            sv.rehash();
            ctr.members.push(sid);
            syms.push(sv);
        }
        ctr.rehash();
        (ctr, syms)
    }
}

impl LanguageAdapter for MultiSymAdapter {
    fn language(&self) -> &'static str {
        "python"
    }

    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }

    fn import_repo(&self, root: &str) -> Result<Snapshot, String> {
        let root_path = Path::new(root);
        let mut files = Vec::new();
        for entry in fs::read_dir(root_path).map_err(|e| e.to_string())? {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.is_file() && path.extension().is_some_and(|e| e == "py") {
                let rel = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .ok_or_else(|| "non-utf8 filename".to_owned())?
                    .to_owned();
                let text = fs::read_to_string(&path).map_err(|e| e.to_string())?;
                files.push((rel, text));
            }
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        let mut snap = Snapshot::default();
        for (rel, text) in files {
            let (ctr, syms) = Self::parse_file_blocks(&rel, &text);
            for sv in syms {
                snap.symbols.insert(sv.symbol_id.clone(), sv);
            }
            snap.containers.insert(ctr.container_id.clone(), ctr);
        }
        snap.compute_id();
        Ok(snap)
    }

    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        let name = body
            .trim()
            .strip_prefix("def ")
            .and_then(|rest| rest.split('(').next())
            .map(str::trim)
            .map(str::to_owned);
        Ok(ParsedSymbol {
            ok: name.is_some(),
            display_name: name.clone(),
            kind: Some("function".into()),
            namespace: Some("value".into()),
            visibility: Some("public".into()),
            contract: name.map(|n| Contract::new("python", format!("def {n}()"))),
            ..ParsedSymbol::default()
        })
    }

    fn compute_derived_writes(
        &self,
        _snapshot: &Snapshot,
        _writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }

    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        if old.contract_hash == new.contract_hash {
            CompatClass::Identical
        } else {
            CompatClass::Breaking
        }
    }

    fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }

    fn validate_scoped(
        &self,
        _snapshot: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| format!("container `{container_id}` not found"))?;
        let mut text = String::new();
        let mut map = Vec::new();
        let live: Vec<&SymbolVersion> = ctr
            .members
            .iter()
            .filter_map(|id| snapshot.symbols.get(id))
            .filter(|sv| sv.alive)
            .collect();
        for (idx, sv) in live.iter().enumerate() {
            if idx > 0 {
                text.push('\n');
            }
            let start = text.len();
            text.push_str(&sv.body);
            if !sv.body.ends_with('\n') {
                text.push('\n');
            }
            map.push(SymbolMapEntry {
                start_byte: start,
                end_byte: text.len(),
                symbol_id: Some(sv.symbol_id.clone()),
                line_offset: 1,
            });
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::from([(ctr.path_meta.clone(), map)]),
        })
    }
}

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace-dst-307-{tag}-{}", crate::unique_suffix()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=sace-dst",
            "-c",
            "user.email=sace-dst@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn init_py_repo(tag: &str, files: &[(&str, &str)]) -> (PathBuf, PathBuf, String) {
    let root = scratch_dir(tag);
    let repo = root.join("repo");
    fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    for &(rel, body) in files {
        let p = repo.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, body).unwrap();
    }
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "initial"]);
    let sha = git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();
    (root, repo, sha)
}

fn sgp_call(
    srv: &mut SgpServer,
    store: &mut SqliteStore,
    adapter: &MultiSymAdapter,
    tool: &str,
    params: Value,
) -> Value {
    let resp = srv.handle(
        store,
        adapter,
        &ToolRequest {
            tool: tool.to_owned(),
            params,
            session_id: "dst-307".to_owned(),
        },
    );
    json!({ "ok": resp.ok, "result": resp.result })
}

fn snapshot_tree(dir: &Path, files: &[&str]) -> BTreeMap<String, Option<String>> {
    files
        .iter()
        .map(|&rel| {
            let content = fs::read_to_string(dir.join(rel)).ok();
            (rel.to_owned(), content)
        })
        .collect()
}

/// #307: When `HEAD` has drifted past `base_ref`'s recorded Git SHA, SGP `export_git(surgical=true)`
/// refuses with ZERO files written even when the touched files would splice cleanly, while
/// `git_branch` anchored export succeeds without touching the drifted working tree.
#[test]
fn dst_drifted_head_refuses_surgical_export_with_zero_writes() {
    let (root, repo, base_sha) = init_py_repo(
        "drifted-head",
        &[
            ("alpha.py", "def alpha():\n    return 1\n"),
            ("beta.py", "def beta():\n    return 2\n"),
            ("gamma.py", "def gamma():\n    return 3\n"),
        ],
    );
    let adapter = MultiSymAdapter;
    let base_snap = adapter.import_repo(repo.to_str().unwrap()).unwrap();
    let mut store = SqliteStore::open(root.join("sace.db"), 64).unwrap();
    let snap_id = store.put_snapshot(base_snap).unwrap();
    let root_commit = store
        .put_commit(Commit::new(vec![], snap_id, "import", 0, BTreeSet::new()))
        .unwrap();
    store.cas_ref("main", None, root_commit.clone()).unwrap();
    store
        .cas_ref("origin-main", None, root_commit.clone())
        .unwrap();
    store.record_git_sha(&base_sha, &root_commit).unwrap();
    store
        .record_git_ref_cursor("origin-main", &base_sha, &root_commit)
        .unwrap();

    // Agent edits alpha.py and beta.py in SACE `main`.
    let mut srv = SgpServer::new(2, 10);
    let tx = sgp_call(
        &mut srv,
        &mut store,
        &adapter,
        "begin_tx",
        json!({"ref": "main"}),
    );
    assert_eq!(tx["ok"], true, "{tx}");
    let tx_id = tx["result"]["tx_id"].as_u64().unwrap();
    let (_, head_snap) = store.head_snapshot("main").unwrap();
    let alpha_id = head_snap
        .live_symbols()
        .find(|(_, sv)| sv.display_name == "alpha")
        .unwrap()
        .0
        .clone();
    let beta_id = head_snap
        .live_symbols()
        .find(|(_, sv)| sv.display_name == "beta")
        .unwrap()
        .0
        .clone();
    let staged = sgp_call(
        &mut srv,
        &mut store,
        &adapter,
        "stage_batch",
        json!({
            "tx_id": tx_id,
            "ops": [
                {"op": "write_symbol", "symbol_id": alpha_id, "body": "def alpha():\n    return 10\n"},
                {"op": "write_symbol", "symbol_id": beta_id, "body": "def beta():\n    return 20\n"}
            ]
        }),
    );
    assert_eq!(staged["ok"], true, "{staged}");
    let c = sgp_call(
        &mut srv,
        &mut store,
        &adapter,
        "commit",
        json!({"tx_id": tx_id}),
    );
    assert_eq!(c["ok"], true, "{c}");

    // Advance Git HEAD on an unrelated file (`gamma.py`) so alpha/beta would otherwise splice.
    fs::write(repo.join("gamma.py"), "def gamma():\n    return 300\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "upstream gamma update"]);
    let newer_sha = git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();
    assert_ne!(base_sha, newer_sha);
    let before = snapshot_tree(&repo, &["alpha.py", "beta.py", "gamma.py"]);

    // 1. Surgical export into drifted worktree MUST fail closed with zero files written.
    let exp = sgp_call(
        &mut srv,
        &mut store,
        &adapter,
        "export_git",
        json!({
            "out_dir": repo.to_str().unwrap(),
            "ref": "main",
            "surgical": true,
            "base_ref": "origin-main"
        }),
    );
    assert_eq!(exp["ok"], false, "expected refusal on drifted HEAD: {exp}");
    let err = exp["result"].to_string();
    assert!(err.contains(&newer_sha) && err.contains(&base_sha), "{err}");
    assert_eq!(
        snapshot_tree(&repo, &["alpha.py", "beta.py", "gamma.py"]),
        before,
        "zero files must be written on base-SHA mismatch"
    );
    assert!(git(&repo, &["status", "--porcelain"]).trim().is_empty());

    // 2. Base-anchored branch export via `git_branch` succeeds without touching working tree.
    let anchored = sgp_call(
        &mut srv,
        &mut store,
        &adapter,
        "export_git",
        json!({
            "out_dir": repo.to_str().unwrap(),
            "ref": "main",
            "surgical": true,
            "base_ref": "origin-main",
            "git_branch": "sace/anchored-dst",
            "message": "Anchored export from DST"
        }),
    );
    assert_eq!(anchored["ok"], true, "{anchored}");
    assert_eq!(anchored["result"]["branch"], "sace/anchored-dst");
    assert_eq!(anchored["result"]["base_git_sha"], base_sha);
    assert_eq!(
        git(&repo, &["rev-parse", "sace/anchored-dst^"]).trim(),
        base_sha
    );
    assert!(git(&repo, &["show", "sace/anchored-dst:alpha.py"]).contains("return 10"));
    assert!(git(&repo, &["show", "sace/anchored-dst:beta.py"]).contains("return 20"));
    assert_eq!(
        snapshot_tree(&repo, &["alpha.py", "beta.py", "gamma.py"]),
        before,
        "anchored branch export must leave drifted checkout untouched"
    );
    let _ = fs::remove_dir_all(&root);
}

/// #307: A concurrent newer edit touching the same symbol causes a splice miss on file 2;
/// two-phase surgical export refuses atomically with ZERO files written (file 1 stays clean),
/// while a non-overlapping human edit to a sibling symbol still splices cleanly.
#[test]
fn dst_concurrent_same_symbol_splice_miss_fails_closed_atomically() {
    let (root, repo, _sha) = init_py_repo(
        "splice-miss",
        &[
            ("a_first.py", "def a_fn():\n    return 1\n"),
            (
                "b_second.py",
                "def b_one():\n    return 1\n\ndef b_two():\n    return 2\n",
            ),
        ],
    );
    let adapter = MultiSymAdapter;
    let base = adapter.import_repo(repo.to_str().unwrap()).unwrap();

    // SACE edits `a_fn` (in a_first.py) and `b_one` (in b_second.py).
    let target = build_py_snapshot(
        &adapter,
        &root,
        "target",
        &[
            ("a_first.py", "def a_fn():\n    return 11\n"),
            (
                "b_second.py",
                "def b_one():\n    return 11\n\ndef b_two():\n    return 2\n",
            ),
        ],
    );

    // Case 1: Concurrent newer edit modifies `b_one` on disk -> splice miss on `b_second.py`.
    let drifted_b = "def b_one():\n    return 999\n\ndef b_two():\n    return 2\n";
    fs::write(repo.join("b_second.py"), drifted_b).unwrap();
    let before = snapshot_tree(&repo, &["a_first.py", "b_second.py"]);

    let err = export_surgical(&adapter, &base, &target, &repo, &repo)
        .expect_err("conflicting disk edit on b_one must fail closed");
    assert!(err.to_string().contains("b_second.py"), "{err}");
    assert_eq!(
        snapshot_tree(&repo, &["a_first.py", "b_second.py"]),
        before,
        "a_first.py must NOT be written when b_second.py fails to splice"
    );

    // Case 2: Non-overlapping human edit to untouched sibling `b_two` splices cleanly.
    let disjoint_b = "def b_one():\n    return 1\n\ndef b_two():\n    return 222\n";
    fs::write(repo.join("b_second.py"), disjoint_b).unwrap();
    let rep = export_surgical(&adapter, &base, &target, &repo, &repo)
        .expect("disjoint edit to b_two should splice cleanly");
    assert_eq!(rep.spliced, ["a_first.py", "b_second.py"]);
    assert!(rep.full_projection.is_empty());
    let final_b = fs::read_to_string(repo.join("b_second.py")).unwrap();
    assert!(final_b.contains("return 11"), "{final_b}");
    assert!(final_b.contains("return 222"), "{final_b}");
    let _ = fs::remove_dir_all(&root);
}

/// #307: Full projection is valid for brand-new files absent in `base` and on disk,
/// but refuses to clobber an unexpected existing file already on disk at that path.
#[test]
fn dst_brand_new_file_creation_allowed_and_unexpected_collision_refused() {
    let (root, repo, base_sha) = init_py_repo(
        "new-file",
        &[("existing.py", "def keep():\n    return 1\n")],
    );
    let adapter = MultiSymAdapter;
    let base = adapter.import_repo(repo.to_str().unwrap()).unwrap();

    let target = build_py_snapshot(
        &adapter,
        &root,
        "stage",
        &[
            ("existing.py", "def keep():\n    return 1\n"),
            ("added.py", "def created():\n    return 42\n"),
        ],
    );

    // 1. Collision: an unexpected file already exists on disk at `added.py` -> refuse!
    fs::write(repo.join("added.py"), "def human_new():\n    return 7\n").unwrap();
    let err = export_surgical_verified(
        &adapter,
        &base,
        &target,
        &repo,
        &repo,
        None,
        std::slice::from_ref(&base_sha),
        "main",
    )
    .expect_err("unexpected existing file at new-container path must fail closed");
    assert!(err.to_string().contains("added.py"), "{err}");
    assert_eq!(
        fs::read_to_string(repo.join("added.py")).unwrap(),
        "def human_new():\n    return 7\n"
    );

    // 2. Clean brand-new file: absent on disk -> created via full_projection!
    fs::remove_file(repo.join("added.py")).unwrap();
    let rep = export_surgical_verified(
        &adapter,
        &base,
        &target,
        &repo,
        &repo,
        None,
        std::slice::from_ref(&base_sha),
        "main",
    )
    .expect("brand-new file absent on disk must export cleanly");
    assert_eq!(rep.full_projection, ["added.py"]);
    assert_eq!(rep.files_written, ["added.py"]);
    assert!(
        fs::read_to_string(repo.join("added.py"))
            .unwrap()
            .contains("return 42")
    );
    let _ = fs::remove_dir_all(&root);
}

/// #307 / Postmortem #15: Stale hidden `refs/sace/remotes/<remote>/<branch>` behind `HEAD`
/// must never cause `import_merge_base` or `with_import_baseline` to import an obsolete commit.
#[test]
fn dst_stale_hidden_sace_remote_import_never_shadows_descendant() {
    let (root, repo, c1) = init_py_repo(
        "stale-hidden-ref",
        &[("app.py", "def ver():\n    return 1\n")],
    );
    fs::write(repo.join("app.py"), "def ver():\n    return 2\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "commit 2"]);
    fs::write(repo.join("app.py"), "def ver():\n    return 3\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-qm", "commit 3"]);
    let c3 = git(&repo, &["rev-parse", "HEAD"]).trim().to_owned();
    assert_ne!(c1, c3);

    // Plant stale hidden ref from an older server run.
    git(&repo, &["update-ref", "refs/sace/remotes/origin/main", &c1]);
    git(&repo, &["update-ref", "refs/remotes/origin/main", &c3]);
    let target = GitTarget::default();
    assert_eq!(
        import_merge_base(&repo, &target, &c3).as_deref(),
        Some(c3.as_str())
    );

    let (imported_text, imported_sha) = with_import_baseline(&repo, &target, |import_root, sha| {
        (
            fs::read_to_string(import_root.join("app.py")).unwrap(),
            sha.map(str::to_owned),
        )
    })
    .unwrap();
    assert_eq!(imported_sha.as_deref(), Some(c3.as_str()));
    assert!(
        imported_text.contains("return 3"),
        "must import c3, not stale c1: {imported_text}"
    );

    // Also verify when `refs/remotes/origin/main` is absent altogether.
    git(&repo, &["update-ref", "-d", "refs/remotes/origin/main"]);
    let (imported_text2, imported_sha2) =
        with_import_baseline(&repo, &target, |import_root, sha| {
            (
                fs::read_to_string(import_root.join("app.py")).unwrap(),
                sha.map(str::to_owned),
            )
        })
        .unwrap();
    assert_eq!(imported_sha2.as_deref(), Some(c3.as_str()));
    assert!(imported_text2.contains("return 3"), "{imported_text2}");
    let _ = fs::remove_dir_all(&root);
}

struct XorShift64(u64);

impl XorShift64 {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
}

fn build_py_snapshot(
    adapter: &MultiSymAdapter,
    root: &Path,
    tag: &str,
    files: &[(&str, &str)],
) -> Snapshot {
    let dir = root.join(tag);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    for &(rel, body) in files {
        fs::write(dir.join(rel), body).unwrap();
    }
    adapter.import_repo(dir.to_str().unwrap()).unwrap()
}

/// Seeded DST schedule mirroring `models/git_export_safety.qnt::surgical_export_safety_core`:
/// interleaves newer Git commits, uncommitted human edits, multi-file surgical exports, and
/// anchored branch exports across 12 deterministic seeds and verifies all 3 safety invariants
/// (no clobber of newer work, base-SHA soundness, atomic zero-write refusal) at every step.
#[test]
fn dst_seeded_schedule_preserves_fail_closed_surgical_export_invariants() {
    let adapter = MultiSymAdapter;
    let tracked = ["f1.py", "f2.py", "fnew.py"];

    for seed in 1u64..=12 {
        let mut rng = XorShift64(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let (root, repo, base_sha) = init_py_repo(
            &format!("sched-{seed}"),
            &[
                ("f1.py", "def f1():\n    return 1\n"),
                ("f2.py", "def f2():\n    return 2\n"),
            ],
        );
        let base_snap = adapter.import_repo(repo.to_str().unwrap()).unwrap();
        let mut newer_owned: BTreeMap<String, String> = BTreeMap::new();
        let mut head_drifted = false;
        let mut anchored_seq = 0u32;

        for step in 0..10u32 {
            let op = rng.next() % 4;
            match op {
                0 => {
                    let file = tracked[usize::try_from(rng.next() % 3).unwrap()];
                    let body = format!("def newer_{step}():\n    return {}\n", 100 + step);
                    fs::write(repo.join(file), &body).unwrap();
                    git(&repo, &["add", "-A"]);
                    git(&repo, &["commit", "-qm", &format!("newer {step}")]);
                    newer_owned.insert(file.to_owned(), body);
                    head_drifted = true;
                }
                1 => {
                    let file = tracked[usize::try_from(rng.next() % 3).unwrap()];
                    let body = format!("def human_{step}():\n    return {}\n", 200 + step);
                    fs::write(repo.join(file), &body).unwrap();
                    newer_owned.insert(file.to_owned(), body);
                }
                2 => {
                    let mask = (rng.next() % 7) + 1;
                    let mut target_files: Vec<(&str, String)> = vec![
                        (
                            "f1.py",
                            if mask & 1 != 0 {
                                format!("def f1():\n    return {}\n", 10 + step)
                            } else {
                                "def f1():\n    return 1\n".to_owned()
                            },
                        ),
                        (
                            "f2.py",
                            if mask & 2 != 0 {
                                format!("def f2():\n    return {}\n", 20 + step)
                            } else {
                                "def f2():\n    return 2\n".to_owned()
                            },
                        ),
                    ];
                    if mask & 4 != 0 {
                        target_files.push((
                            "fnew.py",
                            format!("def fnew():\n    return {}\n", 30 + step),
                        ));
                    }
                    let target_refs: Vec<(&str, &str)> =
                        target_files.iter().map(|(k, v)| (*k, v.as_str())).collect();
                    let target_snap =
                        build_py_snapshot(&adapter, &root, &format!("t-{step}"), &target_refs);
                    let before_disk = snapshot_tree(&repo, &tracked);
                    let res = export_surgical_verified(
                        &adapter,
                        &base_snap,
                        &target_snap,
                        &repo,
                        &repo,
                        None,
                        std::slice::from_ref(&base_sha),
                        "origin-main",
                    );
                    match res {
                        Ok(_) => {
                            assert!(
                                !head_drifted,
                                "seed {seed} step {step}: surgical export succeeded on drifted HEAD"
                            );
                            for (file, expected_body) in &newer_owned {
                                assert_eq!(
                                    fs::read_to_string(repo.join(file)).unwrap(),
                                    *expected_body,
                                    "seed {seed} step {step}: clobbered newer-owned {file}"
                                );
                            }
                        }
                        Err(_) => {
                            assert_eq!(
                                snapshot_tree(&repo, &tracked),
                                before_disk,
                                "seed {seed} step {step}: refused export mutated disk"
                            );
                        }
                    }
                }
                _ => {
                    anchored_seq += 1;
                    let target_snap = build_py_snapshot(
                        &adapter,
                        &root,
                        &format!("a-{step}"),
                        &[
                            ("f1.py", &format!("def f1():\n    return {}\n", 50 + step)),
                            ("f2.py", "def f2():\n    return 2\n"),
                        ],
                    );
                    let before_disk = snapshot_tree(&repo, &tracked);
                    let branch = format!("sace/dst-{seed}-{anchored_seq}");
                    let anchored = export_branch_anchored(
                        &adapter,
                        &base_snap,
                        &target_snap,
                        &repo,
                        &base_sha,
                        &branch,
                        "anchored dst",
                        None,
                    )
                    .expect("anchored branch export must succeed even on drift");
                    assert_eq!(anchored.base_git_sha, base_sha);
                    assert_eq!(
                        snapshot_tree(&repo, &tracked),
                        before_disk,
                        "seed {seed} step {step}: anchored export touched caller disk"
                    );
                }
            }
        }
        let _ = fs::remove_dir_all(&root);
    }
}

/// #307 (2a + 2b): End-to-end DST regressions for Red-Team Round 1 blockers:
/// - (2a) Inserting a new function `a2` between human-edited `a` and `b` (while `c` is verbatim)
///   must fail closed atomically instead of clobbering `a` and `b` on disk.
/// - (2b) Deleting OR renaming container `foo.py` while `foo.py` has uncommitted human edits on
///   disk (`HEAD == base_sha`) must fail closed with `GitBridgeError::Invalid` and zero files
///   touched.
#[test]
fn dst_insertion_in_drifted_region_and_drifted_remove_or_rename_fail_closed() {
    use sace_git::GitBridgeError;

    // --- (2a) Insertion inside drifted human-edited symbol region ---
    let (root_a, repo_a, base_sha_a) = init_py_repo(
        "drift-insert-2a",
        &[
            ("other.py", "def other():\n    return 0\n"),
            (
                "mod.py",
                "def a():\n    return 1\n\ndef b():\n    return 2\n\ndef c():\n    return 3\n",
            ),
        ],
    );
    let adapter = MultiSymAdapter;
    let base_a = adapter.import_repo(repo_a.to_str().unwrap()).unwrap();
    // SACE edits `other.py` and inserts `a2` between `a` and `b` in `mod.py`.
    let target_a = build_py_snapshot(
        &adapter,
        &root_a,
        "target_a",
        &[
            ("other.py", "def other():\n    return 9\n"),
            (
                "mod.py",
                "def a():\n    return 1\n\ndef a2():\n    return 15\n\ndef b():\n    return 2\n\ndef c():\n    return 3\n",
            ),
        ],
    );
    // Human edits `a` and `b` on disk while leaving `c` verbatim (`HEAD == base_sha_a`).
    let human_mod =
        "def a():\n    return 100\n\ndef b():\n    return 200\n\ndef c():\n    return 3\n";
    fs::write(repo_a.join("mod.py"), human_mod).unwrap();
    let before_a = snapshot_tree(&repo_a, &["other.py", "mod.py"]);

    let err = export_surgical_verified(
        &adapter,
        &base_a,
        &target_a,
        &repo_a,
        &repo_a,
        None,
        std::slice::from_ref(&base_sha_a),
        "origin-main",
    )
    .expect_err("insertion inside drifted human-edited region must fail closed");
    assert!(matches!(err, GitBridgeError::Invalid(_)), "{err:?}");
    assert!(err.to_string().contains("mod.py"), "{err}");
    assert_eq!(
        snapshot_tree(&repo_a, &["other.py", "mod.py"]),
        before_a,
        "zero files must be touched when mod.py fails closed"
    );
    let _ = fs::remove_dir_all(&root_a);

    // --- (2b) Container delete and container rename with uncommitted human edit on disk ---
    let (root_b, repo_b, base_sha_b) = init_py_repo(
        "drift-remove-2b",
        &[
            ("keep.py", "def keep():\n    return 1\n"),
            ("foo.py", "def foo():\n    return 2\n"),
        ],
    );
    let base_b = adapter.import_repo(repo_b.to_str().unwrap()).unwrap();
    let foo_cid = base_b
        .containers
        .iter()
        .find(|(_, c)| c.path_meta == "foo.py")
        .map(|(cid, _)| cid.clone())
        .unwrap();

    // Target delete: edits keep.py and deletes foo.py.
    let target_del = build_py_snapshot(
        &adapter,
        &root_b,
        "target_del",
        &[("keep.py", "def keep():\n    return 10\n")],
    );
    // Target rename: edits keep.py and renames foo.py -> bar.py (same container id).
    let mut target_ren = build_py_snapshot(
        &adapter,
        &root_b,
        "target_ren",
        &[
            ("keep.py", "def keep():\n    return 10\n"),
            ("foo.py", "def foo():\n    return 2\n"),
        ],
    );
    let foo_ctr = target_ren.containers.get_mut(&foo_cid).unwrap();
    foo_ctr.path_meta = "bar.py".to_owned();
    foo_ctr.rehash();
    target_ren.compute_id();

    let human_foo = "def foo():\n    return 999\n";
    fs::write(repo_b.join("foo.py"), human_foo).unwrap();
    let before_b = snapshot_tree(&repo_b, &["keep.py", "foo.py", "bar.py"]);

    let err_del = export_surgical_verified(
        &adapter,
        &base_b,
        &target_del,
        &repo_b,
        &repo_b,
        None,
        std::slice::from_ref(&base_sha_b),
        "origin-main",
    )
    .expect_err("deleting human-edited foo.py must fail closed");
    assert!(matches!(err_del, GitBridgeError::Invalid(_)), "{err_del:?}");
    assert!(err_del.to_string().contains("foo.py"), "{err_del}");
    assert_eq!(
        snapshot_tree(&repo_b, &["keep.py", "foo.py", "bar.py"]),
        before_b,
        "zero files must be touched on delete refusal"
    );

    let err_ren = export_surgical_verified(
        &adapter,
        &base_b,
        &target_ren,
        &repo_b,
        &repo_b,
        None,
        std::slice::from_ref(&base_sha_b),
        "origin-main",
    )
    .expect_err("renaming human-edited foo.py must fail closed");
    assert!(matches!(err_ren, GitBridgeError::Invalid(_)), "{err_ren:?}");
    assert!(err_ren.to_string().contains("foo.py"), "{err_ren}");
    assert_eq!(
        snapshot_tree(&repo_b, &["keep.py", "foo.py", "bar.py"]),
        before_b,
        "zero files must be touched on rename refusal"
    );

    // Reverting foo.py to base allows clean delete.
    fs::write(repo_b.join("foo.py"), "def foo():\n    return 2\n").unwrap();
    let rep = export_surgical_verified(
        &adapter,
        &base_b,
        &target_del,
        &repo_b,
        &repo_b,
        None,
        std::slice::from_ref(&base_sha_b),
        "origin-main",
    )
    .expect("clean delete of unmodified foo.py should succeed");
    assert_eq!(rep.files_deleted, ["foo.py"]);
    assert!(!repo_b.join("foo.py").exists());
    assert!(
        fs::read_to_string(repo_b.join("keep.py"))
            .unwrap()
            .contains("return 10")
    );
    let _ = fs::remove_dir_all(&root_b);
}

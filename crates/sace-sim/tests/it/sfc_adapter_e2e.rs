//! End-to-end tests for the Single-File Component adapter (`adapters/sfc`, issue #13): the real
//! Node sidecar (`adapters/sfc/dist/index.js`, one process per dialect via `--dialect`) behind the
//! UNCHANGED polyglot `RouterAdapter`, `CommitEngine` and `SqliteStore`, over the shared fixtures
//! in `adapters/sfc/fixtures/{vue,svelte,astro}/` (`valid/` parent + child with props,
//! `mismatch/` prop errors, `malformed/` broken blocks).
//!
//! Every scenario runs for `.vue`, `.svelte` AND `.astro`:
//! - import + byte-exact round-trip through a persistent `SQLite` store;
//! - four concurrent agents editing two `<script>` functions, the template and the style of the
//!   same component with zero conflicts (the merged file is the original plus exactly those edits);
//! - parent -> child prop mismatches (missing required prop, wrong literal type, child-side
//!   required-prop addition) rejected at commit with a diagnostic on the parent;
//! - malformed blocks never accepted silently.
//!
//! Symbols are located by body content, never by display name, so the tests do not depend on a
//! dialect's naming scheme. The sidecar is built on first use when `adapters/sfc/dist/index.js`
//! is missing (`npm ci && npm run build`).
//!
//! The routes use `SoundnessMode::DynamicPartial` explicitly (templates are not fully typed), the
//! same mode `sace_sgp::adapter_catalog::soundness()` gives `vue` / `svelte` / `astro`.

use sace_adapter_stdio::StdioAdapter;
use sace_engine::{CommitEngine, CommitError, LanguageAdapter, RouterAdapter, SoundnessMode};
use sace_model::{Diagnostic, Snapshot, SymbolId, SymbolVersion};
use sace_store_sqlite::SqliteStore;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const FIXTURES_REL_PATH: &str = "adapters/sfc/fixtures";

/// One SFC dialect: its SACE language, file extension and the fixture-specific needles.
#[derive(Clone, Copy, Debug)]
struct Dialect {
    /// SACE `language` string (also the `--dialect` flag value and the fixture directory).
    id: &'static str,
    ext: &'static str,
    /// First `<script>` / frontmatter function of `Child`.
    format_fn: &'static str,
    /// The parent's `<Child ...>` opening tag as written in `valid/Parent.*`.
    parent_child_tag: &'static str,
    /// The same tag with the required text prop (`label` / `title`) removed.
    parent_tag_missing_required: &'static str,
    /// The same tag passing the string literal `"three"` to the numeric `count` prop.
    parent_tag_wrong_type: &'static str,
}

const VUE: Dialect = Dialect {
    id: "vue",
    ext: "vue",
    format_fn: "function formatLabel",
    parent_child_tag: r#"<Child label="Apples" :count="total" tone="warn" @select="onSelect">"#,
    parent_tag_missing_required: r#"<Child :count="total" tone="warn" @select="onSelect">"#,
    parent_tag_wrong_type: r#"<Child label="Apples" count="three" tone="warn" @select="onSelect">"#,
};

const SVELTE: Dialect = Dialect {
    id: "svelte",
    ext: "svelte",
    format_fn: "function formatLabel",
    parent_child_tag: r#"<Child label="Apples" count={total} tone="warn" onselect={onSelect}>"#,
    parent_tag_missing_required: r#"<Child count={total} tone="warn" onselect={onSelect}>"#,
    parent_tag_wrong_type: r#"<Child label="Apples" count="three" tone="warn" onselect={onSelect}>"#,
};

const ASTRO: Dialect = Dialect {
    id: "astro",
    ext: "astro",
    format_fn: "function formatTitle",
    parent_child_tag: r#"<Child title="Apples" count={total} tone="warn">"#,
    parent_tag_missing_required: r#"<Child count={total} tone="warn">"#,
    parent_tag_wrong_type: r#"<Child title="Apples" count="three" tone="warn">"#,
};

const DIALECTS: [Dialect; 3] = [VUE, SVELTE, ASTRO];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn fixture_dir(d: Dialect, kind: &str) -> PathBuf {
    workspace_root()
        .join(FIXTURES_REL_PATH)
        .join(d.id)
        .join(kind)
}

fn read_fixture(d: Dialect, kind: &str, name: &str) -> String {
    let path = fixture_dir(d, kind).join(format!("{name}.{}", d.ext));
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn unique_tmp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace_sfc_{tag}_{}", crate::unique_suffix()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// Copy every file of `src` (flat fixture dir) into `dst/components/`.
fn copy_fixture_files(src: &Path, dst: &Path) -> Vec<String> {
    let comp = dst.join("components");
    fs::create_dir_all(&comp).unwrap();
    let mut rel = Vec::new();
    let mut entries: Vec<_> = fs::read_dir(src)
        .unwrap_or_else(|e| panic!("read fixture dir {}: {e}", src.display()))
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .collect();
    entries.sort();
    for path in entries {
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        fs::copy(&path, comp.join(&name)).unwrap();
        rel.push(format!("components/{name}"));
    }
    rel
}

/// A temp repo holding `valid/Child.*` and `valid/Parent.*` under `components/`.
fn valid_repo(d: Dialect, tag: &str) -> PathBuf {
    let dir = unique_tmp(&format!("{}_{tag}", d.id));
    copy_fixture_files(&fixture_dir(d, "valid"), &dir);
    dir
}

/// The sidecar entry point, building `adapters/sfc` once per test process when
/// `dist/index.js` is missing (a fresh checkout, e.g. CI's `rust` job, which only pre-builds
/// `adapters/ts`): `npm ci --no-audit --no-fund && npm run build`. Errors are reported cleanly
/// instead of as a spawn failure.
fn sfc_sidecar_script() -> &'static Path {
    static SCRIPT: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    match SCRIPT.get_or_init(|| {
        let dir = workspace_root().join("adapters/sfc");
        let script = dir.join("dist/index.js");
        if !script.exists() {
            let npm = if cfg!(windows) { "npm.cmd" } else { "npm" };
            for args in [
                &["ci", "--no-audit", "--no-fund"][..],
                &["run", "build"][..],
            ] {
                let out = sace_host::command(npm)
                    .args(args)
                    .current_dir(&dir)
                    .output()
                    .map_err(|e| {
                        format!(
                            "cannot run `{npm} {}` (is Node/npm on PATH?): {e}",
                            args.join(" ")
                        )
                    })?;
                if !out.status.success() {
                    return Err(format!(
                        "`npm {}` in {} failed ({}):\n{}{}",
                        args.join(" "),
                        dir.display(),
                        out.status,
                        String::from_utf8_lossy(&out.stdout),
                        String::from_utf8_lossy(&out.stderr)
                    ));
                }
            }
            if !script.exists() {
                return Err(format!(
                    "`npm run build` did not produce {}",
                    script.display()
                ));
            }
        }
        Ok(script)
    }) {
        Ok(p) => p,
        Err(e) => panic!("adapters/sfc sidecar unavailable: {e}"),
    }
}

fn spawn_sfc(d: Dialect, repo_root: &Path) -> StdioAdapter {
    let script = sfc_sidecar_script();
    StdioAdapter::spawn_with_env(
        d.id,
        SoundnessMode::DynamicPartial,
        "node",
        &[script.to_str().unwrap(), "--dialect", d.id],
        &[("SACE_REPO_ROOT", repo_root.to_str().unwrap())],
    )
    .unwrap_or_else(|e| panic!("spawn SFC sidecar for `{}`: {e}", d.id))
}

/// The polyglot router with one SFC sidecar per dialect in `dialects`, routing `.<ext>` to it.
fn sfc_router(dialects: &[Dialect], repo_root: &Path) -> RouterAdapter {
    let mut router = RouterAdapter::new();
    for &d in dialects {
        router.register_with_mode(
            d.id,
            Box::new(spawn_sfc(d, repo_root)),
            SoundnessMode::DynamicPartial,
        );
        router = router.with_extension(d.ext, d.id);
    }
    router
}

fn container_id_of(snap: &Snapshot, rel_path: &str) -> String {
    snap.containers
        .iter()
        .find(|(_, c)| c.path_meta == rel_path)
        .map_or_else(
            || {
                let paths: Vec<_> = snap.containers.values().map(|c| &c.path_meta).collect();
                panic!("no container at `{rel_path}`; containers: {paths:?}")
            },
            |(id, _)| id.clone(),
        )
}

fn live_in<'a>(snap: &'a Snapshot, ctr: &str) -> Vec<&'a SymbolVersion> {
    snap.live_symbols()
        .map(|(_, sv)| sv)
        .filter(|sv| sv.container_id == ctr)
        .collect()
}

/// The SMALLEST live symbol of container `ctr` whose body contains `needle` (so a per-declaration
/// script symbol wins over a whole-block one, whichever the dialect emits).
fn sym_with<'a>(snap: &'a Snapshot, ctr: &str, needle: &str) -> &'a SymbolVersion {
    live_in(snap, ctr)
        .into_iter()
        .filter(|sv| sv.body.contains(needle))
        .min_by_key(|sv| (sv.body.len(), sv.symbol_id.clone()))
        .unwrap_or_else(|| {
            let names: Vec<_> = live_in(snap, ctr)
                .iter()
                .map(|sv| format!("{} ({}, {})", sv.display_name, sv.kind, sv.symbol_id))
                .collect();
            panic!("no symbol of `{ctr}` contains {needle:?}; symbols: {names:?}")
        })
}

fn edited(sv: &SymbolVersion, old: &str, new: &str) -> SymbolVersion {
    assert_eq!(
        sv.body.matches(old).count(),
        1,
        "{old:?} must occur exactly once in {}: {:?}",
        sv.symbol_id,
        sv.body
    );
    let mut out = sv.clone();
    out.body = sv.body.replacen(old, new, 1);
    out
}

/// Project one container and return the text of its single file at `rel_path`.
fn project_file(adapter: &dyn LanguageAdapter, snap: &Snapshot, rel_path: &str) -> String {
    let ctr = container_id_of(snap, rel_path);
    let proj = adapter
        .project_container(snap, &ctr)
        .unwrap_or_else(|e| panic!("project `{rel_path}`: {e}"));
    proj.files.get(rel_path).cloned().unwrap_or_else(|| {
        panic!(
            "projection of `{rel_path}` lacks that file: {:?}",
            proj.files.keys().collect::<Vec<_>>()
        )
    })
}

fn all_live_ids(snap: &Snapshot) -> BTreeSet<SymbolId> {
    snap.live_symbols().map(|(id, _)| id.clone()).collect()
}

fn diag_summary(diags: &[Diagnostic]) -> String {
    diags
        .iter()
        .map(|d| format!("{}:{} {}", d.symbol_id, d.line, d.message))
        .collect::<Vec<_>>()
        .join("\n")
}

fn import_and_round_trip(d: Dialect) {
    let repo = valid_repo(d, "rt");
    let router = sfc_router(&[d], &repo);
    let child_path = format!("components/Child.{}", d.ext);
    let parent_path = format!("components/Parent.{}", d.ext);

    let snap = router.import_repo(repo.to_str().unwrap()).unwrap();
    assert_eq!(
        snap.containers.len(),
        2,
        "[{}] Child + Parent containers: {:?}",
        d.id,
        snap.containers
            .values()
            .map(|c| &c.path_meta)
            .collect::<Vec<_>>()
    );
    for c in snap.containers.values() {
        assert_eq!(c.language, d.id, "container language: {c:?}");
    }
    for (_, sv) in snap.live_symbols() {
        assert_eq!(sv.language, d.id, "symbol language of {}", sv.symbol_id);
    }

    // Script, template and style are separate symbols, and the two script functions are split.
    let child = container_id_of(&snap, &child_path);
    let f1 = sym_with(&snap, &child, d.format_fn);
    let f2 = sym_with(&snap, &child, "function nextCount");
    let tpl = sym_with(&snap, &child, r#"class="child""#);
    let style = sym_with(&snap, &child, "border-radius: 4px;");
    let ids: BTreeSet<&str> = [f1, f2, tpl, style]
        .iter()
        .map(|sv| sv.symbol_id.as_str())
        .collect();
    assert_eq!(
        ids.len(),
        4,
        "[{}] two script functions, template and style must be 4 distinct symbols: {ids:?}",
        d.id
    );
    assert!(
        live_in(&snap, &child)
            .iter()
            .any(|sv| sv.contract.surface.contains("count")),
        "[{}] the child's props contract names `count`",
        d.id
    );

    // The imported HEAD is valid as a whole.
    router
        .validate_scoped(&snap, &all_live_ids(&snap))
        .unwrap_or_else(|diags| panic!("[{}] valid fixtures: {}", d.id, diag_summary(&diags)));

    // Persist into a real SQLite store (cache cap 2), reload from disk, project byte-exact.
    let db_path = repo.join("sace.db");
    {
        let mut store = SqliteStore::open(&db_path, 2).unwrap();
        store.ensure_root(snap.clone(), "main").unwrap();
    }
    let store = SqliteStore::open(&db_path, 2).unwrap();
    let (_, reloaded) = store.head_snapshot("main").unwrap();
    assert_eq!(reloaded.snapshot_id, snap.snapshot_id);

    let out = repo.join("projected");
    for (rel, name) in [(&child_path, "Child"), (&parent_path, "Parent")] {
        let text = project_file(&router, &reloaded, rel);
        assert_eq!(
            text,
            read_fixture(d, "valid", name),
            "[{}] `{rel}` must round-trip byte-exact",
            d.id
        );
        let dst = out.join(rel);
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::write(&dst, text).unwrap();
    }

    // Re-importing the projection yields the same symbols and bodies.
    let again = router.import_repo(out.to_str().unwrap()).unwrap();
    let bodies = |s: &Snapshot| -> BTreeMap<SymbolId, String> {
        s.live_symbols()
            .map(|(id, sv)| (id.clone(), sv.body.clone()))
            .collect()
    };
    assert_eq!(
        bodies(&again),
        bodies(&snap),
        "[{}] re-import is stable",
        d.id
    );

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn vue_import_and_byte_exact_round_trip() {
    import_and_round_trip(VUE);
}

#[test]
fn svelte_import_and_byte_exact_round_trip() {
    import_and_round_trip(SVELTE);
}

#[test]
fn astro_import_and_byte_exact_round_trip() {
    import_and_round_trip(ASTRO);
}

#[test]
fn polyglot_router_imports_all_three_dialects_together() {
    let repo = unique_tmp("polyglot");
    for d in DIALECTS {
        let dst = repo.join(d.id);
        copy_fixture_files(&fixture_dir(d, "valid"), &dst);
    }
    let router = sfc_router(&DIALECTS, &repo);
    let snap = router.import_repo(repo.to_str().unwrap()).unwrap();
    for d in DIALECTS {
        for name in ["Child", "Parent"] {
            let rel = format!("{}/components/{name}.{}", d.id, d.ext);
            let ctr = container_id_of(&snap, &rel);
            assert_eq!(snap.containers[&ctr].language, d.id);
            assert_eq!(
                project_file(&router, &snap, &rel),
                read_fixture(d, "valid", name),
                "`{rel}` round-trips byte-exact in a mixed repo"
            );
        }
    }
    assert_eq!(snap.containers.len(), 6);
    router
        .validate_scoped(&snap, &all_live_ids(&snap))
        .unwrap_or_else(|diags| panic!("mixed valid repo: {}", diag_summary(&diags)));
    let _ = fs::remove_dir_all(&repo);
}

fn concurrent_block_edits(d: Dialect) {
    let repo = valid_repo(d, "concurrent");
    let router = sfc_router(&[d], &repo);
    let child_path = format!("components/Child.{}", d.ext);

    let root = router.import_repo(repo.to_str().unwrap()).unwrap();
    let mut store = SqliteStore::open_in_memory(4).unwrap();
    store.ensure_root(root.clone(), "main").unwrap();
    let mut engine = CommitEngine::new(1);
    let child = container_id_of(&root, &child_path);

    // (agent, needle locating the symbol, old, new): two functions in the SAME script block,
    // the template and the style, all of one component, all from the same base.
    let edits: [(&str, &str, &str, &str); 4] = [
        (
            "agent-script-a",
            d.format_fn,
            ".trim().toUpperCase()",
            ".trim().toLowerCase()",
        ),
        (
            "agent-script-b",
            "function nextCount",
            "value + 1",
            "value + 2",
        ),
        (
            "agent-template",
            r#"class="child""#,
            r#"class="child""#,
            r#"class="child child--edited""#,
        ),
        (
            "agent-style",
            "border-radius: 4px;",
            "border-radius: 4px;",
            "border-radius: 6px;",
        ),
    ];
    // Vue's fixture names the parameter `count`, not `value`.
    let edits = edits.map(|(a, n, old, new)| {
        if d.id == "vue" && old == "value + 1" {
            (a, n, "count + 1", "count + 2")
        } else {
            (a, n, old, new)
        }
    });

    let mut txs = Vec::new();
    for (agent, needle, old, new) in edits {
        let tx = engine.begin_tx(&mut store, agent, "main").unwrap();
        let sv = edited(sym_with(&root, &child, needle), old, new);
        let diags = engine
            .stage_write(&store, &router, tx, sv, BTreeSet::new())
            .unwrap_or_else(|e| panic!("[{}] {agent} stage: {e}", d.id));
        assert!(
            diags.is_empty(),
            "[{}] {agent}: valid edit has no diagnostics: {}",
            d.id,
            diag_summary(&diags)
        );
        txs.push((agent, tx));
    }
    for (agent, tx) in txs {
        engine
            .commit(&mut store, &router, tx)
            .unwrap_or_else(|e| panic!("[{}] {agent} must land with 0 conflicts: {e}", d.id));
    }

    // The merged file is exactly the original with the four edits applied.
    let (_, head) = store.head_snapshot("main").unwrap();
    let mut expected = read_fixture(d, "valid", "Child");
    for (_, _, old, new) in edits {
        assert_eq!(
            expected.matches(old).count(),
            1,
            "{old:?} once in the fixture"
        );
        expected = expected.replacen(old, new, 1);
    }
    assert_eq!(
        project_file(&router, &head, &child_path),
        expected,
        "[{}] merged Child must be byte-exact original + the four edits",
        d.id
    );
    router
        .validate_scoped(&head, &all_live_ids(&head))
        .unwrap_or_else(|diags| panic!("[{}] merged HEAD: {}", d.id, diag_summary(&diags)));

    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn vue_concurrent_script_template_style_edits_merge_cleanly() {
    concurrent_block_edits(VUE);
}

#[test]
fn svelte_concurrent_script_template_style_edits_merge_cleanly() {
    concurrent_block_edits(SVELTE);
}

#[test]
fn astro_concurrent_script_template_style_edits_merge_cleanly() {
    concurrent_block_edits(ASTRO);
}

fn expect_rejected_on(
    d: Dialect,
    what: &str,
    res: Result<sace_model::Commit, CommitError>,
    parent_ctr: &str,
    head: &Snapshot,
) {
    match res {
        Err(CommitError::ValidationFailed(diags)) => {
            assert!(
                diags.iter().any(|diag| head
                    .symbols
                    .get(&diag.symbol_id)
                    .is_some_and(|sv| sv.container_id == parent_ctr)),
                "[{}] {what}: expected a diagnostic on a Parent symbol, got:\n{}",
                d.id,
                diag_summary(&diags)
            );
            eprintln!(
                "[sfc-e2e] [{}] {what} rejected:\n{}",
                d.id,
                diag_summary(&diags)
            );
        }
        other => panic!(
            "[{}] {what} MUST fail commit validation, got: {other:?}",
            d.id
        ),
    }
}

fn prop_mismatch_rejected(d: Dialect) {
    let repo = valid_repo(d, "props");
    let router = sfc_router(&[d], &repo);
    let root = router.import_repo(repo.to_str().unwrap()).unwrap();
    let mut store = SqliteStore::open_in_memory(4).unwrap();
    store.ensure_root(root.clone(), "main").unwrap();
    let mut engine = CommitEngine::new(1);
    let parent = container_id_of(&root, &format!("components/Parent.{}", d.ext));
    let child = container_id_of(&root, &format!("components/Child.{}", d.ext));
    let parent_tpl = sym_with(&root, &parent, d.parent_child_tag);

    // (1) Parent drops the required text prop; (2) parent passes "three" to `count: number`.
    for (what, new_tag) in [
        ("missing required prop", d.parent_tag_missing_required),
        ("wrong prop literal type", d.parent_tag_wrong_type),
    ] {
        let tx = engine.begin_tx(&mut store, "agent-parent", "main").unwrap();
        let sv = edited(parent_tpl, d.parent_child_tag, new_tag);
        engine
            .stage_write(&store, &router, tx, sv, BTreeSet::new())
            .unwrap_or_else(|e| panic!("[{}] stage {what}: {e}", d.id));
        let res = engine.commit(&mut store, &router, tx);
        expect_rejected_on(d, what, res, &parent, &root);
        // A rejected commit may keep the tx open; release it either way.
        let _ = engine.abort(&mut store, tx);
    }

    // (3) Child adds a required prop while Parent (unchanged) does not pass it.
    let props = sym_with(&root, &child, "interface Props");
    let tx = engine.begin_tx(&mut store, "agent-child", "main").unwrap();
    let sv = edited(
        props,
        "  count: number\n",
        "  count: number\n  unit: string\n",
    );
    engine
        .stage_write(&store, &router, tx, sv, BTreeSet::new())
        .unwrap_or_else(|e| panic!("[{}] stage child props: {e}", d.id));
    let res = engine.commit(&mut store, &router, tx);
    expect_rejected_on(d, "child-side required prop addition", res, &parent, &root);
    let _ = engine.abort(&mut store, tx);

    // The `mismatch/Parent.*` fixture is rejected by validation against the valid Child.
    let bad_repo = unique_tmp(&format!("{}_mismatch_fixture", d.id));
    let comp = bad_repo.join("components");
    fs::create_dir_all(&comp).unwrap();
    fs::copy(
        fixture_dir(d, "valid").join(format!("Child.{}", d.ext)),
        comp.join(format!("Child.{}", d.ext)),
    )
    .unwrap();
    let bad_parent = read_fixture(d, "mismatch", "Parent").replace("../valid/", "./");
    fs::write(comp.join(format!("Parent.{}", d.ext)), bad_parent).unwrap();
    let bad_router = sfc_router(&[d], &bad_repo);
    let bad = bad_router.import_repo(bad_repo.to_str().unwrap()).unwrap();
    let bad_parent_ctr = container_id_of(&bad, &format!("components/Parent.{}", d.ext));
    let diags = bad_router
        .validate_scoped(&bad, &all_live_ids(&bad))
        .expect_err("mismatch/Parent fixture must not validate");
    assert!(
        diags.iter().any(|diag| bad
            .symbols
            .get(&diag.symbol_id)
            .is_some_and(|sv| sv.container_id == bad_parent_ctr)),
        "[{}] mismatch fixture diagnostics must anchor on Parent:\n{}",
        d.id,
        diag_summary(&diags)
    );

    // HEAD never moved.
    let (_, head) = store.head_snapshot("main").unwrap();
    assert_eq!(head.snapshot_id, root.snapshot_id);

    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&bad_repo);
}

#[test]
fn vue_parent_child_prop_mismatch_fails_commit() {
    prop_mismatch_rejected(VUE);
}

#[test]
fn svelte_parent_child_prop_mismatch_fails_commit() {
    prop_mismatch_rejected(SVELTE);
}

#[test]
fn astro_parent_child_prop_mismatch_fails_commit() {
    prop_mismatch_rejected(ASTRO);
}

fn malformed_blocks_rejected(d: Dialect) {
    let src = fixture_dir(d, "malformed");
    let mut names: Vec<String> = fs::read_dir(&src)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_str().unwrap().to_string())
        .collect();
    names.sort();
    assert!(!names.is_empty(), "[{}] malformed fixtures exist", d.id);

    for name in names {
        let repo = unique_tmp(&format!("{}_malformed", d.id));
        fs::create_dir_all(repo.join("components")).unwrap();
        let original = fs::read_to_string(src.join(&name)).unwrap();
        fs::write(repo.join("components").join(&name), &original).unwrap();
        let rel = format!("components/{name}");
        let router = sfc_router(&[d], &repo);

        match router.import_repo(repo.to_str().unwrap()) {
            Err(e) => eprintln!("[sfc-e2e] [{}] {name}: import refused: {e}", d.id),
            Ok(snap) => {
                // Imported losslessly, but validation must flag it on one of ITS symbols.
                let ctr = container_id_of(&snap, &rel);
                assert_eq!(
                    project_file(&router, &snap, &rel),
                    original,
                    "[{}] malformed `{name}` must still project byte-exact",
                    d.id
                );
                let diags = router
                    .validate_scoped(&snap, &all_live_ids(&snap))
                    .err()
                    .unwrap_or_else(|| {
                        panic!(
                            "[{}] malformed `{name}` validated without diagnostics",
                            d.id
                        )
                    });
                assert!(
                    diags.iter().any(|diag| snap
                        .symbols
                        .get(&diag.symbol_id)
                        .is_some_and(|sv| sv.container_id == ctr)),
                    "[{}] `{name}` diagnostics must anchor in its container:\n{}",
                    d.id,
                    diag_summary(&diags)
                );
            }
        }
        // The sidecar survived the hostile input.
        let ok_rel = format!("components/Child.{}", d.ext);
        fs::write(repo.join(&ok_rel), read_fixture(d, "valid", "Child")).unwrap();
        router
            .import_files(repo.to_str().unwrap(), &[ok_rel])
            .unwrap_or_else(|e| panic!("[{}] sidecar unusable after `{name}`: {e}", d.id));
        let _ = fs::remove_dir_all(&repo);
    }

    // A commit that breaks a valid style block is rejected.
    let repo = valid_repo(d, "malformed_commit");
    let router = sfc_router(&[d], &repo);
    let root = router.import_repo(repo.to_str().unwrap()).unwrap();
    let mut store = SqliteStore::open_in_memory(4).unwrap();
    store.ensure_root(root.clone(), "main").unwrap();
    let mut engine = CommitEngine::new(1);
    let child = container_id_of(&root, &format!("components/Child.{}", d.ext));
    let tx = engine.begin_tx(&mut store, "agent-style", "main").unwrap();
    let sv = edited(
        sym_with(&root, &child, "border-radius: 4px;"),
        "border-radius: 4px;\n",
        "border-radius: 4px;\n  .unclosed {\n",
    );
    let staged = engine.stage_write(&store, &router, tx, sv, BTreeSet::new());
    if let Ok(diags) = staged {
        eprintln!(
            "[sfc-e2e] [{}] staged broken style, advisory: {}",
            d.id,
            diag_summary(&diags)
        );
        assert!(
            matches!(
                engine.commit(&mut store, &router, tx),
                Err(CommitError::ValidationFailed(_) | CommitError::AnalysisFailed { .. })
            ),
            "[{}] unbalanced style block must fail commit",
            d.id
        );
    }
    let (_, head) = store.head_snapshot("main").unwrap();
    assert_eq!(
        head.snapshot_id, root.snapshot_id,
        "[{}] HEAD unchanged",
        d.id
    );
    let _ = fs::remove_dir_all(&repo);
}

#[test]
fn vue_malformed_blocks_are_rejected() {
    malformed_blocks_rejected(VUE);
}

#[test]
fn svelte_malformed_blocks_are_rejected() {
    malformed_blocks_rejected(SVELTE);
}

#[test]
fn astro_malformed_blocks_are_rejected() {
    malformed_blocks_rejected(ASTRO);
}

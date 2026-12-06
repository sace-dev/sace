use super::{
    SeamSignal, SeamSignalKind, Wave, analyze, is_test_path, name_tokens, new_glue, wave_commits,
};
use crate::{SgpServer, ToolRequest};
use sace_engine::{CompatClass, LanguageAdapter, MemoryStore, ObjectStore as _, SoundnessMode};
use sace_model::{
    Commit, Container, ContainerId, Contract, DependencyEdge, Diagnostic, EdgeKind,
    ProjectedContainer, Snapshot, SymbolId, SymbolVersion,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// A live TypeScript `function` `name` in container `ctr_<file>` (path `src/<file>.ts`).
fn sym(id: &str, name: &str, file: &str, body: &str) -> SymbolVersion {
    let mut symbol = SymbolVersion {
        symbol_id: id.into(),
        alive: true,
        language: "typescript".into(),
        kind: "function".into(),
        display_name: name.into(),
        namespace: "value".into(),
        container_id: format!("ctr_{file}"),
        parent_id: None,
        visibility: "exported".into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("typescript", format!("function {name}()")),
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
    symbol.rehash();
    symbol
}

/// A six-line body that is never a thin wrapper and carries no glue.
fn long_body(name: &str) -> String {
    format!(
        "function {name}(input) {{\n  const value = input.trim();\n  if (!value) {{\n    return null;\n  }}\n  return value;\n}}"
    )
}

/// One container per id. `./` marks workspace-relative fixture paths.
fn snapshot(symbols: &[SymbolVersion]) -> Snapshot {
    let mut containers: BTreeMap<String, Container> = BTreeMap::new();
    for symbol in symbols {
        let id = symbol.container_id.clone();
        let file = id.trim_start_matches("ctr_");
        let path = if let Some(path) = file.strip_prefix("./") {
            path.to_owned()
        } else if file.contains('.') {
            format!("src/{file}")
        } else {
            format!("src/{file}.ts")
        };
        let container = containers
            .entry(id.clone())
            .or_insert_with(|| Container::new(id, "typescript", "module", path, false));
        container.members.push(symbol.symbol_id.clone());
        container.rehash();
    }
    let symbols = symbols
        .iter()
        .map(|symbol| (symbol.symbol_id.clone(), symbol.clone()))
        .collect();
    Snapshot::from_maps(symbols, containers)
}

fn commit(agent: &str, written: &[&str]) -> Commit {
    let written = written.iter().map(|id| (*id).to_owned()).collect();
    Commit::new(Vec::new(), "snap".into(), agent, 1, written)
}

/// The signals of the `before -> after` wave, every candidate having `callers` callers.
fn signals(
    before: &[SymbolVersion],
    after: &[SymbolVersion],
    commits: &[Commit],
    callers: usize,
) -> Vec<SeamSignal> {
    let (before, after) = (snapshot(before), snapshot(after));
    let wave = Wave {
        before: &before,
        after: &after,
        commits,
        path_prefix: "",
        adapter: &OpenAdapter,
    };
    analyze(&wave, &mut |_| {
        Ok((0..callers).map(|id| id.to_string()).collect())
    })
    .expect("analyze")
}

fn kinds(signals: &[SeamSignal]) -> Vec<SeamSignalKind> {
    signals.iter().map(|signal| signal.kind).collect()
}

#[test]
fn clean_single_agent_wave_has_no_signals() {
    let before = [sym("s_load", "loadUser", "users", &long_body("loadUser"))];
    let edited = long_body("loadUser").replace("trim()", "trimEnd()");
    let after = [
        sym("s_load", "loadUser", "users", &edited),
        sym("s_save", "saveUser", "users", &long_body("saveUser")),
    ];
    let commits = [commit("alice", &["s_load", "s_save"])];
    assert_eq!(
        signals(&before, &after, &commits, 0),
        Vec::<SeamSignal>::new()
    );
}

#[test]
fn multi_agent_container_flags_two_agents_in_one_file() {
    let before = [
        sym("s_load", "loadUser", "users", &long_body("loadUser")),
        sym("s_save", "saveUser", "users", &long_body("saveUser")),
        sym("s_keep", "keepUser", "users", &long_body("keepUser")),
    ];
    let edit = |name: &str| long_body(name).replace("trim()", "trimStart()");
    let after = [
        sym("s_load", "loadUser", "users", &edit("loadUser")),
        sym("s_save", "saveUser", "users", &edit("saveUser")),
        sym("s_keep", "keepUser", "users", &long_body("keepUser")),
    ];
    // carol's write left `s_keep` unchanged and git-sync is an import: neither counts.
    let commits = [
        commit("alice", &["s_load"]),
        commit("bob", &["s_save"]),
        commit("carol", &["s_keep"]),
        commit("git-sync:abc123", &["s_load"]),
    ];
    let found = signals(&before, &after, &commits, 0);
    assert_eq!(
        kinds(&found),
        [SeamSignalKind::MultiAgentContainer],
        "{found:?}"
    );
    assert_eq!(found[0].agents, ["alice", "bob"]);
    assert_eq!(found[0].symbol_ids, ["s_load", "s_save"]);
    assert_eq!(found[0].container_paths, ["src/users.ts"]);
    assert!(
        found[0].summary.contains("2 agents"),
        "{}",
        found[0].summary
    );

    let solo = [
        commit("alice", &["s_load"]),
        commit("git-sync:abc123", &["s_save"]),
    ];
    assert_eq!(signals(&before, &after, &solo, 0), Vec::<SeamSignal>::new());
}

#[test]
fn name_tokens_split_camel_snake_and_acronyms() {
    assert_eq!(name_tokens("openGitCommit"), ["open", "git", "commit"]);
    assert_eq!(name_tokens("open_git_commit"), ["open", "git", "commit"]);
    assert_eq!(name_tokens("HTTPServerStart"), ["http", "server", "start"]);
    assert_eq!(name_tokens("Repo::openEntry"), ["open", "entry"]);
    assert_eq!(name_tokens("parseV2"), ["parse", "v2"]);
}

#[test]
fn overlapping_new_symbols_across_files_are_flagged_and_tests_ignored() {
    let after = [
        sym("s_oc", "openCommit", "git_a", &long_body("openCommit")),
        sym(
            "s_ogc",
            "openGitCommit",
            "git_b",
            &long_body("openGitCommit"),
        ),
        sym("s_oe", "openEntry", "entries", &long_body("openEntry")),
        sym(
            "s_t1",
            "test_open_commit",
            "t1",
            &long_body("test_open_commit"),
        ),
        sym(
            "s_t2",
            "test_open_commit",
            "t2",
            &long_body("test_open_commit"),
        ),
        sym(
            "s_spec",
            "openCommit",
            "__tests__/git",
            &long_body("openCommit"),
        ),
    ];
    let ids = ["s_oc", "s_ogc", "s_oe", "s_t1", "s_t2", "s_spec"];
    let found = signals(&[], &after, &[commit("alice", &ids)], 0);
    assert_eq!(
        kinds(&found),
        [SeamSignalKind::OverlappingNewSymbols],
        "{found:?}"
    );
    assert_eq!(found[0].symbol_ids, ["s_oc", "s_ogc"]);
    assert_eq!(found[0].container_paths, ["src/git_a.ts", "src/git_b.ts"]);
    assert!(
        found[0].summary.contains("verb `open` + stem `commit`"),
        "{}",
        found[0].summary
    );
}

fn source_type(id: &str, file: &str) -> SymbolVersion {
    sym(id, "source_type", file, &long_body("source_type"))
}

#[test]
fn unrelated_cross_package_helpers_do_not_need_consolidation() {
    for (left, right) in [
        (
            "./crates/sace-adapter-ts/src/lib.rs",
            "./crates/sace-adapter-sfc/src/lib.rs",
        ),
        ("./packages/ui/src/index.ts", "./packages/api/src/index.ts"),
        ("./adapters/ts/src/index.ts", "./adapters/sfc/src/index.ts"),
        ("./apps/web/src/index.ts", "./apps/worker/src/index.ts"),
        (
            "./services/api/src/index.ts",
            "./services/auth/src/index.ts",
        ),
        ("./frontend/src/index.ts", "./backend/src/index.ts"),
        (
            "./crates/shared/src/lib.rs",
            "./packages/shared/src/index.ts",
        ),
    ] {
        let (mut store, root) = MemoryStore::init_with_root(snapshot(&[]), "main");
        let helpers = [source_type("left", left), source_type("right", right)];
        let target = land(&mut store, &root, "alice", &helpers, &["left", "right"]);
        let mut server = SgpServer::new(2, 10);
        let reply = diff_refs(
            &mut server,
            &mut store,
            json!({ "commit_id": target, "seam_signals": true }),
        );
        assert_eq!(reply["seam_signals"], json!([]), "{reply}");
        assert_eq!(reply["needs_consolidation"], json!(false), "{reply}");
    }
}

#[test]
fn same_crate_helpers_in_different_files_overlap() {
    let after = [
        source_type("left", "./crates/adapter/src/lib.rs"),
        source_type("right", "./crates/adapter/src/helpers.rs"),
    ];
    let found = signals(&[], &after, &[commit("alice", &["left", "right"])], 0);
    assert_eq!(kinds(&found), [SeamSignalKind::OverlappingNewSymbols]);
    assert_eq!(found[0].symbol_ids, ["left", "right"]);
}

#[test]
fn cross_crate_helpers_with_an_unchanged_shared_caller_overlap() {
    let mut caller = sym("caller", "run", "engine", &long_body("run"));
    caller
        .refs
        .extend(["left", "right"].map(|id| DependencyEdge {
            to: id.into(),
            kind: EdgeKind::Calls,
        }));
    let (mut store, root) =
        MemoryStore::init_with_root(snapshot(std::slice::from_ref(&caller)), "main");
    let after = [
        caller,
        source_type("left", "./crates/left/src/lib.rs"),
        source_type("right", "./crates/right/src/lib.rs"),
        source_type("unrelated", "./crates/unrelated/src/lib.rs"),
    ];
    let target = land(
        &mut store,
        &root,
        "alice",
        &after,
        &["left", "right", "unrelated"],
    );
    let mut server = SgpServer::new(2, 10);
    let reply = diff_refs(
        &mut server,
        &mut store,
        json!({ "commit_id": target, "seam_signals": true }),
    );
    assert_eq!(reply["needs_consolidation"], json!(true), "{reply}");
    assert_eq!(
        reply["seam_signals"].as_array().map(Vec::len),
        Some(1),
        "{reply}"
    );
    assert_eq!(reply["seam_signals"][0]["kind"], "overlapping_new_symbols");
    assert_eq!(
        reply["seam_signals"][0]["symbol_ids"],
        json!(["left", "right"])
    );
}

#[test]
fn cross_crate_helpers_with_a_direct_reference_overlap() {
    let mut left = source_type("left", "./crates/left/src/lib.rs");
    left.refs.insert(DependencyEdge {
        to: "right".into(),
        kind: EdgeKind::References,
    });
    let (mut store, root) = MemoryStore::init_with_root(snapshot(&[]), "main");
    let after = [left, source_type("right", "./crates/right/src/lib.rs")];
    let target = land(&mut store, &root, "alice", &after, &["left", "right"]);
    let mut server = SgpServer::new(2, 10);
    let reply = diff_refs(
        &mut server,
        &mut store,
        json!({ "commit_id": target, "seam_signals": true }),
    );
    assert_eq!(
        reply["seam_signals"].as_array().map(Vec::len),
        Some(1),
        "{reply}"
    );
    assert_eq!(reply["seam_signals"][0]["kind"], "overlapping_new_symbols");
    assert_eq!(
        reply["seam_signals"][0]["symbol_ids"],
        json!(["left", "right"])
    );
}

#[test]
fn overlapping_new_symbols_in_one_file_need_two_agents() {
    let after = [
        sym("s_oc", "openCommit", "git", &long_body("openCommit")),
        sym(
            "s_ogc",
            "open_git_commit",
            "git",
            &long_body("open_git_commit"),
        ),
    ];
    let solo = [commit("alice", &["s_oc", "s_ogc"])];
    assert_eq!(signals(&[], &after, &solo, 0), Vec::<SeamSignal>::new());
    let pair = [commit("alice", &["s_oc"]), commit("bob", &["s_ogc"])];
    let found = signals(&[], &after, &pair, 0);
    assert_eq!(
        kinds(&found),
        [
            SeamSignalKind::MultiAgentContainer,
            SeamSignalKind::OverlappingNewSymbols
        ],
        "{found:?}"
    );
    assert_eq!(found[1].agents, ["alice", "bob"]);
}

#[test]
fn thin_forwarding_wrapper_into_the_wave_is_flagged() {
    let unchanged = sym(
        "s_parse",
        "parseConfig",
        "config",
        &long_body("parseConfig"),
    );
    let wrapper = "function fetchWrapper(path) {\n  return loadManifest(path);\n}";
    let stale = "function readWrapper(path) {\n  return parseConfig(path);\n}";
    let mut by_edge = sym(
        "s_edge",
        "viaEdge",
        "edge",
        "function viaEdge() {\n  return registry.run();\n}",
    );
    by_edge.refs.insert(DependencyEdge {
        to: "s_manifest".into(),
        kind: EdgeKind::Calls,
    });
    // A short function whose only edge is a type reference to a new class is no wrapper.
    let mut settings = sym(
        "s_settings",
        "AppSettings",
        "settings",
        "class AppSettings {}",
    );
    settings.kind = "class".into();
    settings.rehash();
    let mut typed = sym(
        "s_typed",
        "typedHelper",
        "typed",
        "function typedHelper() {\n  return 1;\n}",
    );
    typed.refs.insert(DependencyEdge {
        to: "s_settings".into(),
        kind: EdgeKind::TypeRef,
    });
    let after = [
        unchanged.clone(),
        settings,
        typed,
        sym(
            "s_manifest",
            "loadManifest",
            "manifest",
            &long_body("loadManifest"),
        ),
        sym("s_wrap", "fetchWrapper", "wrap", wrapper),
        sym("s_stale", "readWrapper", "wrap", stale),
        by_edge,
    ];
    let ids = [
        "s_manifest",
        "s_wrap",
        "s_stale",
        "s_edge",
        "s_settings",
        "s_typed",
    ];
    let commits = [commit("alice", &ids)];
    let found = signals(std::slice::from_ref(&unchanged), &after, &commits, 0);
    assert_eq!(
        kinds(&found),
        [
            SeamSignalKind::ThinForwardingWrapper,
            SeamSignalKind::ThinForwardingWrapper
        ],
        "{found:?}"
    );
    let targets: Vec<_> = found
        .iter()
        .map(|signal| signal.symbol_ids.clone())
        .collect();
    assert_eq!(
        targets,
        [["s_edge", "s_manifest"], ["s_manifest", "s_wrap"]]
    );
    assert!(
        found[1].summary.contains("3-line wrapper"),
        "{}",
        found[1].summary
    );
    // A wrapper that already has several callers is a real API, not a seam.
    assert_eq!(
        signals(&[unchanged], &after, &commits, 2),
        Vec::<SeamSignal>::new()
    );
}

#[test]
fn runtime_glue_smell_flags_new_shims_only() {
    let old = "function installHooks() {\n  return globalThis.hooks;\n}";
    let new = "function installHooks() {\n  const seen = new MutationObserver(sync);\n  window.__sace = seen;\n  return globalThis.hooks;\n}";
    let test_glue = "function test_observer() {\n  return new MutationObserver(sync);\n}";
    let mut rust = sym(
        "s_rs",
        "bridge",
        "bridge.rs",
        "fn bridge() { let _ = \"window.__x\"; }",
    );
    rust.language = "rust".into();
    rust.rehash();
    let before = [sym("s_hooks", "installHooks", "hooks", old)];
    let after = [
        sym("s_hooks", "installHooks", "hooks", new),
        sym("s_test", "test_observer", "hooks", test_glue),
        rust,
    ];
    let commits = [commit("alice", &["s_hooks", "s_test", "s_rs"])];
    let found = signals(&before, &after, &commits, 0);
    // Browser code embedded in a Rust string const is runtime glue too.
    assert_eq!(
        kinds(&found),
        [
            SeamSignalKind::RuntimeGlueSmell,
            SeamSignalKind::RuntimeGlueSmell
        ],
        "{found:?}"
    );
    assert_eq!(found[0].symbol_ids, ["s_rs"]);
    assert_eq!(found[1].symbol_ids, ["s_hooks"]);
    let summary = &found[1].summary;
    assert!(summary.contains("MutationObserver"), "{summary}");
    assert!(summary.contains("window.__"), "{summary}");
    assert!(!summary.contains("globalThis"), "{summary}");

    let patch = concat!("monkey", "_patch(target)");
    assert_eq!(new_glue("", patch), [concat!("monkey", "_patch")]);
    let timer = "setInterval(() => document.body.classList.add(\"x\"), 10)";
    assert_eq!(new_glue("", timer), ["setInterval DOM patching"]);
    assert_eq!(new_glue(timer, timer), Vec::<&str>::new());
}

/// Test code recognized only by the adapter's syntax rules (no test name, no test path) is
/// never a consolidation target: the seam detector asks [`LanguageAdapter::is_test`].
#[test]
fn adapter_recognized_tests_are_never_flagged() {
    /// Accept-everything adapter whose language marks tests with a leading `@@check`.
    struct Checked;
    impl LanguageAdapter for Checked {
        fn language(&self) -> &'static str {
            "typescript"
        }
        fn soundness_mode(&self) -> SoundnessMode {
            OpenAdapter.soundness_mode()
        }
        fn compute_derived_writes(
            &self,
            snapshot: &Snapshot,
            writes: &BTreeMap<SymbolId, SymbolVersion>,
        ) -> BTreeMap<SymbolId, SymbolVersion> {
            OpenAdapter.compute_derived_writes(snapshot, writes)
        }
        fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
            OpenAdapter.classify_compat(old, new)
        }
        fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
            OpenAdapter.impacted(snapshot, target)
        }
        fn validate_scoped(
            &self,
            snapshot: &Snapshot,
            to_check: &BTreeSet<SymbolId>,
        ) -> Result<(), Vec<Diagnostic>> {
            OpenAdapter.validate_scoped(snapshot, to_check)
        }
        fn project_container(
            &self,
            snapshot: &Snapshot,
            id: &ContainerId,
        ) -> Result<ProjectedContainer, String> {
            OpenAdapter.project_container(snapshot, id)
        }
        fn is_test(&self, symbol: &SymbolVersion) -> bool {
            symbol.body.trim_start().starts_with("@@check")
        }
    }

    let glue = "@@check\nfunction observeHooks() {\n  return new MutationObserver(sync);\n}";
    let after = [sym("s_glue", "observeHooks", "hooks", glue)];
    let commits = [commit("alice", &["s_glue"])];
    let (before, after) = (snapshot(&[]), snapshot(&after));
    let wave = |adapter: &'static dyn LanguageAdapter| {
        let wave = Wave {
            before: &before,
            after: &after,
            commits: &commits,
            path_prefix: "",
            adapter,
        };
        analyze(&wave, &mut |_| Ok(BTreeSet::new())).expect("analyze")
    };
    assert_eq!(
        kinds(&wave(&OpenAdapter)),
        [SeamSignalKind::RuntimeGlueSmell]
    );
    assert!(wave(&Checked).is_empty());
}

#[test]
fn test_paths_are_recognized() {
    for path in [
        "src/__tests__/a.ts",
        "pkg/foo_test.go",
        "crates/x/tests/it.rs",
        "src/app.spec.ts",
        "web/a.test.tsx",
        "conftest.py",
        "test_api.py",
    ] {
        assert!(is_test_path(path), "{path}");
    }
    for path in ["src/attest.ts", "src/latest/x.ts", "src/contest.rs"] {
        assert!(!is_test_path(path), "{path}");
    }
}

/// Accept-everything adapter: `diff_refs` never consults it.
#[derive(Debug)]
struct OpenAdapter;

impl LanguageAdapter for OpenAdapter {
    fn language(&self) -> &'static str {
        "typescript"
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }
    fn compute_derived_writes(
        &self,
        _snapshot: &Snapshot,
        _writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }
    fn classify_compat(&self, _old: &Contract, _new: &Contract) -> CompatClass {
        CompatClass::Compatible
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
        _snapshot: &Snapshot,
        _container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("projection not needed".into())
    }
}

/// Commit `symbols` as `agent` on top of `parent` and advance `main`; the new commit id.
fn land(
    store: &mut MemoryStore,
    parent: &str,
    agent: &str,
    symbols: &[SymbolVersion],
    written: &[&str],
) -> String {
    let snapshot_id = store.put_snapshot(snapshot(symbols)).expect("snapshot");
    let written = written.iter().map(|id| (*id).to_owned()).collect();
    // `seq` must increase along every parent edge (commit generation, #26).
    let seq = store.get_commit(parent).map_or(1, |p| p.seq + 1);
    let next = Commit::new(vec![parent.to_owned()], snapshot_id, agent, seq, written);
    let id = store.put_commit(next).expect("commit");
    store
        .cas_ref("main", Some(parent), id.clone())
        .expect("advance main");
    id
}

fn diff_refs(server: &mut SgpServer, store: &mut MemoryStore, params: Value) -> Value {
    let req = ToolRequest {
        session_id: "s".into(),
        tool: "diff_refs".into(),
        params,
    };
    let resp = server.handle(store, &OpenAdapter, &req);
    assert!(resp.ok, "{}", resp.result);
    resp.result
}

#[test]
fn diff_refs_reports_seam_signals_only_when_asked() {
    let load = sym("s_load", "loadUser", "users", &long_body("loadUser"));
    let save = sym("s_save", "saveUser", "users", &long_body("saveUser"));
    let (mut store, root) =
        MemoryStore::init_with_root(snapshot(&[load.clone(), save.clone()]), "main");
    store
        .cas_ref("origin-main", None, root.clone())
        .expect("origin-main");
    let edit = |symbol: &SymbolVersion| {
        let mut next = symbol.clone();
        next.body = next.body.replace("trim()", "trimEnd()");
        next.rehash();
        next
    };
    let (load2, save2) = (edit(&load), edit(&save));
    let first = land(
        &mut store,
        &root,
        "alice",
        &[load2.clone(), save.clone()],
        &["s_load"],
    );
    land(&mut store, &first, "bob", &[load2, save2], &["s_save"]);
    let mut server = SgpServer::new(2, 10);

    let plain = diff_refs(&mut server, &mut store, json!({}));
    assert!(plain.get("seam_signals").is_none(), "{plain}");
    assert!(plain.get("needs_consolidation").is_none(), "{plain}");
    let off = diff_refs(&mut server, &mut store, json!({ "seam_signals": false }));
    assert_eq!(off, plain);

    let on = diff_refs(&mut server, &mut store, json!({ "seam_signals": true }));
    assert_eq!(on["needs_consolidation"], json!(true), "{on}");
    assert_eq!(on["seam_signals"][0]["kind"], "multi_agent_container");
    assert_eq!(on["seam_signals"][0]["agents"], json!(["alice", "bob"]));
    assert_eq!(
        on["seam_signals"][0]["container_paths"],
        json!(["src/users.ts"])
    );
    let mut stripped = on.clone();
    if let Some(object) = stripped.as_object_mut() {
        object.remove("seam_signals");
        object.remove("needs_consolidation");
    }
    assert_eq!(stripped, plain);

    // Signals come from the whole diff, not from the byte-trimmed symbol list.
    let tiny = json!({ "seam_signals": true, "max_bytes": 0 });
    let tiny = diff_refs(&mut server, &mut store, tiny);
    assert_eq!(tiny["symbols"], json!([]), "{tiny}");
    assert_eq!(tiny["needs_consolidation"], json!(true), "{tiny}");

    // A squeezed reply loses listed symbols before it loses the signals.
    let cap = 1024;
    assert!(on.to_string().len() > cap, "{on}");
    let capped = json!({ "seam_signals": true, "max_bytes": cap });
    let capped = diff_refs(&mut server, &mut store, capped);
    assert!(capped.to_string().len() <= cap, "{capped}");
    // The budget wraps a reply that has its own `truncated` key in a `value` envelope.
    let body = capped.get("value").unwrap_or(&capped);
    assert_eq!(body["needs_consolidation"], json!(true), "{capped}");
    assert_eq!(
        body["seam_signals"][0]["kind"], "multi_agent_container",
        "{capped}"
    );

    // alice's commit alone is a clean single-agent wave.
    let clean = json!({ "commit_id": first, "seam_signals": true });
    let clean = diff_refs(&mut server, &mut store, clean);
    assert_eq!(clean["seam_signals"], json!([]), "{clean}");
    assert_eq!(clean["needs_consolidation"], json!(false), "{clean}");

    let schema = SgpServer::diff_refs_tool_schema();
    let flag = &schema["inputSchema"]["properties"]["seam_signals"];
    assert_eq!(flag["type"], "boolean");
}

/// An `export_pr` report over `base..target`; only the commit ids matter to the advisory.
fn export_report(base: &str, target: &str) -> sace_git::pr::ExportPrReport {
    sace_git::pr::ExportPrReport {
        base_git_sha: "0".repeat(40),
        base_commit_id: base.to_owned(),
        target_commit_id: target.to_owned(),
        dry_run: true,
        pushed: false,
        receipts_recorded: 0,
        slices: Vec::new(),
        export_dir: None,
        manifest_path: None,
    }
}

/// `symbol` with `trim()` edited to `trimEnd()`.
fn edited(symbol: &SymbolVersion) -> SymbolVersion {
    let mut next = symbol.clone();
    next.body = next.body.replace("trim()", "trimEnd()");
    next.rehash();
    next
}

#[test]
fn export_pr_reply_attaches_the_consolidation_advisory() {
    let load = sym("s_load", "loadUser", "users", &long_body("loadUser"));
    let save = sym("s_save", "saveUser", "users", &long_body("saveUser"));
    let (mut store, root) =
        MemoryStore::init_with_root(snapshot(&[load.clone(), save.clone()]), "main");
    let (load2, save2) = (edited(&load), edited(&save));
    let first = land(
        &mut store,
        &root,
        "alice",
        &[load2.clone(), save],
        &["s_load"],
    );
    let second = land(&mut store, &first, "bob", &[load2, save2], &["s_save"]);

    // alice and bob both changed `src/users.ts`: one multi-agent seam.
    let messy =
        crate::export_pr_reply(&store, &OpenAdapter, export_report(&root, &second)).expect("reply");
    let advisory = &messy["consolidation"];
    assert_eq!(advisory["needs_consolidation"], json!(true), "{messy}");
    assert_eq!(advisory["signal_count"], json!(1), "{messy}");
    assert_eq!(
        advisory["seam_signals"][0]["kind"], "multi_agent_container",
        "{messy}"
    );
    assert_eq!(
        advisory["seam_signals"][0]["agents"],
        json!(["alice", "bob"]),
        "{messy}"
    );
    assert_eq!(messy["target_commit_id"], json!(second), "{messy}");

    // alice's commit alone is a clean single-agent wave.
    let clean =
        crate::export_pr_reply(&store, &OpenAdapter, export_report(&root, &first)).expect("reply");
    assert_eq!(
        clean["consolidation"],
        json!({ "needs_consolidation": false, "signal_count": 0, "seam_signals": [] }),
        "{clean}"
    );

    // Fail-open: an unknown base omits the advisory instead of failing the export or
    // claiming a clean wave it never checked.
    let unknown = crate::export_pr_reply(&store, &OpenAdapter, export_report("missing", &second))
        .expect("reply");
    assert!(unknown.get("consolidation").is_none(), "{unknown}");
    assert_eq!(unknown["base_commit_id"], "missing", "{unknown}");
}

#[test]
fn export_consolidation_counts_every_signal_but_lists_at_most_ten() {
    let original: Vec<SymbolVersion> = (0..12)
        .flat_map(|i| {
            let file = format!("mod{i}");
            [
                sym(
                    &format!("s_load{i}"),
                    &format!("load{i}"),
                    &file,
                    &long_body("load"),
                ),
                sym(
                    &format!("s_save{i}"),
                    &format!("save{i}"),
                    &file,
                    &long_body("save"),
                ),
            ]
        })
        .collect();
    let (mut store, root) = MemoryStore::init_with_root(snapshot(&original), "main");
    let loads: Vec<String> = (0..12).map(|i| format!("s_load{i}")).collect();
    let saves: Vec<String> = (0..12).map(|i| format!("s_save{i}")).collect();
    let alice_state: Vec<SymbolVersion> = original
        .iter()
        .map(|symbol| {
            if loads.contains(&symbol.symbol_id) {
                edited(symbol)
            } else {
                symbol.clone()
            }
        })
        .collect();
    let all_edited: Vec<SymbolVersion> = original.iter().map(edited).collect();
    let loads: Vec<&str> = loads.iter().map(String::as_str).collect();
    let saves: Vec<&str> = saves.iter().map(String::as_str).collect();
    let first = land(&mut store, &root, "alice", &alice_state, &loads);
    let second = land(&mut store, &first, "bob", &all_edited, &saves);

    let advisory =
        super::export_consolidation(&store, &OpenAdapter, &root, &second).expect("advisory");
    assert_eq!(advisory["needs_consolidation"], json!(true), "{advisory}");
    assert_eq!(advisory["signal_count"], json!(12), "{advisory}");
    assert_eq!(
        advisory["seam_signals"].as_array().map(Vec::len),
        Some(10),
        "{advisory}"
    );
}

#[test]
fn wave_walk_stops_at_base_and_drops_diverged_history() {
    let base_symbols = [sym("s_load", "loadUser", "users", &long_body("loadUser"))];
    let (mut store, root) = MemoryStore::init_with_root(snapshot(&base_symbols), "main");
    let first = land(&mut store, &root, "alice", &base_symbols, &["s_load"]);
    let second = land(&mut store, &first, "bob", &base_symbols, &["s_load"]);
    let side_snapshot = store
        .put_snapshot(snapshot(&base_symbols))
        .expect("snapshot");
    let side = Commit::new(
        vec![root.clone()],
        side_snapshot,
        "carol",
        1,
        BTreeSet::new(),
    );
    let side_id = store.put_commit(side).expect("commit");
    let commit_of = |id: &str| store.get_commit(id).expect("commit");
    let agents = |wave: &[Commit]| -> Vec<String> {
        wave.iter().map(|commit| commit.agent_id.clone()).collect()
    };

    let from_root = wave_commits(&store, Some(&commit_of(&root)), &commit_of(&second));
    assert_eq!(agents(&from_root.expect("walk")), ["bob", "alice"]);
    let from_first = wave_commits(&store, Some(&commit_of(&first)), &commit_of(&second));
    assert_eq!(agents(&from_first.expect("walk")), ["bob"]);

    // `from` on a side branch: the shared root is not part of the wave.
    let diverged = wave_commits(&store, Some(&commit_of(&side_id)), &commit_of(&second));
    assert_eq!(agents(&diverged.expect("walk")), ["bob", "alice"]);
}

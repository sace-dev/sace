//! `callers` on `main` through a language server: exact probe positions under doc comments, and
//! reference answers mapped to their enclosing symbols without loading a full snapshot.

use sace_adapter_ts::TsAdapter;
use sace_engine::{LanguageAdapter, MemoryStore, ObjectStore, StoreError};
use sace_model::{Commit, Snapshot};
use sace_sgp::{SgpServer, ToolRequest};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Mutex, PoisonError};

type Position = (String, usize, usize);

/// The real TypeScript adapter with a scripted language server.
#[derive(Default)]
struct FakeLsp {
    ts: TsAdapter,
    definitions: BTreeMap<Position, (String, usize)>,
    /// `None`: no reference oracle.
    references: Option<BTreeMap<Position, Vec<(String, usize)>>>,
    defined: Mutex<Vec<Position>>,
    referenced: Mutex<Vec<Position>>,
}

sace_engine::delegate_language_adapter! {
    impl LanguageAdapter for FakeLsp => |this| this.ts;
    fn resolve_definition_on_main(
        &self,
        _language: &str,
        container_path: &str,
        line_1_based: usize,
        character_0_based: usize,
    ) -> Option<(String, usize)> {
        let at = (container_path.to_owned(), line_1_based, character_0_based);
        self.defined.lock().unwrap_or_else(PoisonError::into_inner).push(at.clone());
        self.definitions.get(&at).cloned()
    }
    fn resolve_references_on_main(
        &self,
        _language: &str,
        container_path: &str,
        line_1_based: usize,
        character_0_based: usize,
    ) -> Option<Vec<(String, usize)>> {
        let at = (container_path.to_owned(), line_1_based, character_0_based);
        if line_1_based > 0 {
            self.referenced.lock().unwrap_or_else(PoisonError::into_inner).push(at.clone());
        }
        self.references.as_ref().map(|all| all.get(&at).cloned().unwrap_or_default())
    }
}

/// A store whose full-snapshot load is forbidden.
struct IndexedOnly(MemoryStore);

fn refuse_write(method: &str) -> StoreError {
    StoreError::Backend(format!("`callers` wrote through {method}"))
}

sace_engine::delegate_object_store! {
    impl ObjectStore for IndexedOnly => |this| this.0;
    refuse_writes => refuse_write;
    fn get_snapshot(&self, _id: &str) -> Result<Snapshot, StoreError> {
        panic!("`callers` on main loaded a full snapshot");
    }
    fn unpin(&mut self, _pin: &str) {}
    fn gc_sweep(&mut self) -> usize {
        0
    }
}

fn store_of(files: &[(&str, String)]) -> IndexedOnly {
    let ts = TsAdapter::default();
    let (mut symbols, mut containers) = (BTreeMap::new(), BTreeMap::new());
    for (path, source) in files {
        let parsed = ts.parse_in_memory(path, source).unwrap();
        symbols.extend(parsed.symbols);
        containers.extend(parsed.containers);
    }
    let snapshot = Snapshot::from_maps(symbols, containers);
    IndexedOnly(MemoryStore::init_with_root(snapshot, "main").0)
}

pub(super) fn git(root: &Path, args: &[&str]) -> String {
    let output = sace_host::command("git")
        .current_dir(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

pub(super) fn committed_checkout(files: &[(&str, String)]) -> (sace_host::ScratchDir, String) {
    let dir = sace_host::ScratchDir::new("sace-lsp-refs-parity").unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    for (path, source) in files {
        std::fs::write(dir.path().join(path), source).unwrap();
    }
    git(dir.path(), &["init", "-q"]);
    git(dir.path(), &["add", "."]);
    git(
        dir.path(),
        &[
            "-c",
            "user.name=SACE",
            "-c",
            "user.email=sace@example.test",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "initial",
        ],
    );
    let sha = git(dir.path(), &["rev-parse", "HEAD"]);
    (dir, sha)
}

pub(super) fn verified_server(
    store: &mut dyn ObjectStore,
    files: &[(&str, String)],
) -> (SgpServer, sace_host::ScratchDir) {
    let (dir, sha) = committed_checkout(files);
    let main = store.get_ref("main").unwrap();
    store
        .record_git_checkout_provenance(&main, &sha, "")
        .unwrap();
    (SgpServer::new(2, 32).with_repo_root(dir.path()), dir)
}

/// `(path, 1-based line, UTF-16 column)` of `needle` inside the first line containing `line`.
fn position(files: &[(&str, String)], path: &str, line: &str, needle: &str) -> Position {
    let source = &files.iter().find(|(p, _)| *p == path).unwrap().1;
    let (index, text) = source
        .lines()
        .enumerate()
        .find(|(_, text)| text.contains(line))
        .unwrap();
    let column = text[..text.find(needle).unwrap()].encode_utf16().count();
    (path.to_owned(), index + 1, column)
}

fn site(position: &Position) -> (String, usize) {
    (position.0.clone(), position.1)
}

fn call(
    server: &mut SgpServer,
    store: &mut dyn ObjectStore,
    adapter: &FakeLsp,
    tool: &str,
    params: Value,
) -> Value {
    let request = ToolRequest {
        session_id: "s".into(),
        tool: tool.into(),
        params,
    };
    let response = server.handle(store, adapter, &request);
    assert!(response.ok, "{tool} failed: {:#}", response.result);
    response.result
}

/// The id of the symbol named `name`, through the indexed search.
fn symbol(store: &mut IndexedOnly, adapter: &FakeLsp, name: &str) -> String {
    let mut server = SgpServer::new(2, 32);
    let found = call(
        &mut server,
        store,
        adapter,
        "search_symbols",
        json!({ "query": name, "mode": "exact" }),
    );
    found["matches"]
        .as_array()
        .unwrap_or_else(|| panic!("no matches in {found:#}"))
        .iter()
        .find(|hit| hit["name"] == name)
        .unwrap_or_else(|| panic!("{name} not found in {found:#}"))["symbol_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn callers_of(
    server: &mut SgpServer,
    store: &mut IndexedOnly,
    adapter: &FakeLsp,
    name: &str,
) -> Value {
    let id = symbol(store, adapter, name);
    call(
        server,
        store,
        adapter,
        "callers",
        json!({ "symbol_id": id }),
    )
}

fn names(reply: &Value, key: &str) -> Vec<String> {
    let mut names: Vec<String> = reply[key]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_owned())
        .collect();
    names.sort_unstable();
    names
}

fn mesh_files() -> Vec<(&'static str, String)> {
    vec![
        (
            "src/session.ts",
            "export class MeshSession {\n  isOpen(): boolean {\n    return true;\n  }\n}\n".into(),
        ),
        (
            "src/mesh.ts",
            [
                "export class KioskMesh {",
                "  /**",
                "   * Peers whose session isOpen().",
                "   * See `s.isOpen()`.",
                "   */",
                "  openPeers(sessions: any[]): any[] {",
                "    const peers = sessions;",
                "    return peers.filter((s) => s.isOpen());",
                "  }",
                "  /** isOpen for one peer. */",
                "  speaks(p: any) { return p.isOpen(); }",
                "}",
                "",
            ]
            .join("\n"),
        ),
    ]
}

#[test]
fn doc_commented_callers_are_probed_at_the_exact_call_site() {
    let files = mesh_files();
    let open = position(&files, "src/mesh.ts", "return peers", "isOpen");
    let speaks = position(&files, "src/mesh.ts", "speaks(p", "isOpen");
    assert_eq!((open.1, speaks.1), (8, 11));
    let declared = ("src/session.ts".to_owned(), 2);
    let adapter = FakeLsp {
        definitions: BTreeMap::from([(open.clone(), declared.clone()), (speaks.clone(), declared)]),
        ..FakeLsp::default()
    };
    let mut store = store_of(&files);
    let (mut server, _checkout) = verified_server(&mut store.0, &files);
    let reply = callers_of(&mut server, &mut store, &adapter, "MeshSession.isOpen");
    let mut probed = adapter.defined.lock().unwrap().clone();
    probed.sort_unstable();
    assert_eq!(probed, [open, speaks], "{reply:#}");
    assert_eq!(
        names(&reply, "callers"),
        ["KioskMesh.openPeers", "KioskMesh.speaks"]
    );
    for caller in reply["callers"].as_array().unwrap() {
        let line = if caller["name"] == "KioskMesh.speaks" {
            11
        } else {
            8
        };
        assert_eq!(caller["call_site"]["file_line"], line, "{reply:#}");
        assert!(
            caller["call_site"]["text"]
                .as_str()
                .unwrap()
                .contains(".isOpen()"),
            "the call, not the doc comment: {reply:#}"
        );
    }
}

fn service_files() -> Vec<(&'static str, String)> {
    vec![
        (
            "src/deps.ts",
            [
                "/** Injected `now: () => Date` and friends. */",
                "export type Deps = {",
                "  /** The clock. */",
                "  readonly now: () => Date;",
                "  label?: string;",
                "};",
                "",
            ]
            .join("\n"),
        ),
        (
            "src/service.ts",
            [
                "export class Service {",
                "  /** Wires the guard. */",
                "  constructor(",
                "    private readonly canMutate: () => boolean,",
                "  ) {}",
                "",
                "  /** Calls canMutate() then now(). */",
                "  run(deps: any): string {",
                "    if (this.canMutate()) {",
                "      deps.now();",
                "    }",
                "    return deps.label;",
                "  }",
                "",
                "  retry(depth: number): void {",
                "    if (depth > 0) this.retry(depth - 1);",
                "  }",
                "}",
                "",
                "export function render(options: { readonly onPatch?: (body: string) => void }) {",
                "  options.onPatch?.(\"x\");",
                "}",
                "",
                "export function fakeSocket() {",
                "  return { write(line: string): void {} };",
                "}",
                "",
                "export function send(socket: Socket) {",
                "  socket.write(\"x\");",
                "}",
                "",
                "export function fakeReader() {",
                "  return { run: (deps: any) => deps };",
                "}",
                "",
            ]
            .join("\n"),
        ),
    ]
}

fn service_lsp(files: &[(&str, String)]) -> FakeLsp {
    let at = |line: &str, needle: &str| site(&position(files, "src/service.ts", line, needle));
    FakeLsp {
        // `socket.write` is declared by the interface typing `socket`, not by the fake.
        definitions: BTreeMap::from([(
            position(files, "src/service.ts", "socket.write", "write"),
            ("src/deps.ts".to_owned(), 2),
        )]),
        references: Some(BTreeMap::from([
            (
                position(files, "src/deps.ts", "readonly now", "now"),
                vec![at("deps.now();", "now")],
            ),
            // A property read is not a call of the type.
            (
                position(files, "src/deps.ts", "label?:", "label"),
                vec![at("return deps.label", "label")],
            ),
            (
                position(files, "src/service.ts", "private readonly", "canMutate"),
                vec![at("if (this.canMutate", "canMutate")],
            ),
            (
                position(files, "src/service.ts", "retry(depth: number)", "retry"),
                vec![at("this.retry", "retry")],
            ),
            (
                position(files, "src/service.ts", "return { write", "write"),
                vec![at("socket.write", "write")],
            ),
            // A fake declaring the same member does not call the method.
            (
                position(files, "src/service.ts", "run(deps: any): string", "run"),
                vec![at("return { run:", "run")],
            ),
            // A member of an inline parameter type, called by the symbol declaring it.
            (
                position(files, "src/service.ts", "export function render", "onPatch"),
                vec![at("options.onPatch?.(", "onPatch")],
            ),
        ])),
        ..FakeLsp::default()
    }
}

#[test]
fn references_to_type_properties_and_parameter_properties_reach_the_calling_method() {
    let files = service_files();
    let adapter = service_lsp(&files);
    let mut store = store_of(&files);
    let (mut server, _checkout) = verified_server(&mut store.0, &files);

    let reply = callers_of(&mut server, &mut store, &adapter, "Deps");
    assert_eq!(names(&reply, "callers"), ["Service.run"], "{reply:#}");
    let caller = &reply["callers"][0];
    assert_eq!(caller["provenance"], json!(["lsp"]));
    assert_eq!(caller["path"], "src/service.ts");
    assert_eq!(caller["call_site"]["file_line"], 10);
    assert_eq!(caller["call_site"]["line"], 4, "from the doc comment");
    assert_eq!(caller["call_site"]["text"], "deps.now();");
    assert_eq!(
        *adapter.referenced.lock().unwrap(),
        [
            position(&files, "src/deps.ts", "export type", "Deps"),
            position(&files, "src/deps.ts", "readonly now", "now"),
            position(&files, "src/deps.ts", "label?:", "label"),
        ]
    );

    let reply = callers_of(&mut server, &mut store, &adapter, "Service.constructor");
    assert_eq!(names(&reply, "callers"), ["Service.run"], "{reply:#}");
    assert_eq!(reply["callers"][0]["call_site"]["file_line"], 9);

    let reply = callers_of(&mut server, &mut store, &adapter, "Service.retry");
    assert_eq!(
        names(&reply, "callers"),
        ["Service.retry"],
        "a self-call off the declaration line: {reply:#}"
    );
    assert_eq!(reply["candidate_callers"], json!([]));

    for name in ["fakeSocket", "Service.run"] {
        let reply = callers_of(&mut server, &mut store, &adapter, name);
        assert_eq!(reply["callers"], json!([]), "{name}: {reply:#}");
    }

    let reply = callers_of(&mut server, &mut store, &adapter, "render");
    assert_eq!(names(&reply, "callers"), ["render"], "{reply:#}");
    assert_eq!(reply["callers"][0]["call_site"]["line"], 2);
}

#[test]
fn references_are_ignored_when_the_referring_file_differs_on_disk() {
    let files = service_files();
    let adapter = service_lsp(&files);
    let mut store = store_of(&files);
    let id = symbol(&mut store, &adapter, "Deps");
    let (mut server, dir) = verified_server(&mut store.0, &files);
    let params = json!({ "symbol_id": id });
    let clean = call(&mut server, &mut store, &adapter, "callers", params.clone());
    assert_eq!(names(&clean, "callers"), ["Service.run"], "{clean:#}");
    std::fs::write(dir.path().join("src/service.ts"), "// dirty\n").unwrap();
    let dirty = call(&mut server, &mut store, &adapter, "callers", params);
    assert_eq!(dirty["callers"], json!([]), "{dirty:#}");
}

#[test]
fn aliased_references_require_clean_checkout_provenance_for_dependencies() {
    check_alias_dependency_provenance(None);
}

#[test]
fn aliased_references_reject_dependencies_marked_assume_unchanged() {
    check_alias_dependency_provenance(Some(("--assume-unchanged", "--no-assume-unchanged")));
}

#[test]
fn aliased_references_reject_dependencies_marked_skip_worktree() {
    check_alias_dependency_provenance(Some(("--skip-worktree", "--no-skip-worktree")));
}

fn check_alias_dependency_provenance(hidden_entry: Option<(&str, &str)>) {
    let files = [
        (
            "src/session.ts",
            concat!(
                "export class A {\n  isOpen() { return true; }\n}\n",
                "export class B {\n  isOpen() { return false; }\n}\n",
            )
            .into(),
        ),
        (
            "src/factory.ts",
            "export { A as Session } from './session';\n".into(),
        ),
        (
            "src/caller.ts",
            concat!(
                "import type { Session } from './factory';\n",
                "export function run(session: Session) {\n  session.isOpen();\n}\n",
            )
            .into(),
        ),
    ];
    let definition = position(&files, "src/session.ts", "return true", "isOpen");
    let usage = position(&files, "src/caller.ts", "session.isOpen", "isOpen");
    let adapter = FakeLsp {
        definitions: BTreeMap::from([(usage.clone(), site(&definition))]),
        references: Some(BTreeMap::from([(definition, vec![site(&usage)])])),
        ..FakeLsp::default()
    };
    let (dir, sha) = committed_checkout(&files);
    let mut store = store_of(&files);
    let main = store.0.get_ref("main").unwrap();
    store.0.cas_ref("origin-main", None, main.clone()).unwrap();
    let id = symbol(&mut store, &adapter, "A.isOpen");
    let mut server = SgpServer::new(2, 32).with_repo_root(dir.path());
    let mut query = |store: &mut IndexedOnly| {
        call(
            &mut server,
            store,
            &adapter,
            "callers",
            json!({ "symbol_id": id, "ref": "origin-main" }),
        )
    };

    store
        .0
        .record_git_checkout_provenance(&main, &sha, "")
        .unwrap();
    let clean = query(&mut store);
    assert_eq!(names(&clean, "callers"), ["run"], "{clean:#}");
    assert_eq!(clean["callers"][0]["provenance"], json!(["lsp"]));
    let probes = adapter.referenced.lock().unwrap().len();
    let definitions = adapter.defined.lock().unwrap().len();
    assert!(probes > 0 || definitions > 0);

    let factory_path = "src/factory.ts";
    let factory = dir.path().join(factory_path);
    if let Some((hide, _)) = hidden_entry {
        git(dir.path(), &["update-index", hide, "--", factory_path]);
    }
    std::fs::write(&factory, "export { B as Session } from './session';\n").unwrap();
    if hidden_entry.is_some() {
        assert!(git(dir.path(), &["status", "--porcelain"]).is_empty());
    }
    let dirty_dependency = query(&mut store);
    assert_eq!(
        dirty_dependency["coverage"]["compiler_checkout_verified"],
        json!(false),
        "{dirty_dependency:#}"
    );
    assert_eq!(
        dirty_dependency["callers"],
        json!([]),
        "{dirty_dependency:#}"
    );
    std::fs::write(factory, &files[1].1).unwrap();
    if let Some((_, unhide)) = hidden_entry {
        git(dir.path(), &["update-index", unhide, "--", factory_path]);
    }
    let untracked_declaration = dir.path().join("src/other.d.ts");
    std::fs::write(&untracked_declaration, "declare const test: unknown;\n").unwrap();
    let untracked_dependency = query(&mut store);
    assert_eq!(
        untracked_dependency["callers"],
        json!([]),
        "{untracked_dependency:#}"
    );
    std::fs::remove_file(untracked_declaration).unwrap();
    let mut unmapped = store_of(&files);
    unmapped.0.cas_ref("origin-main", None, main).unwrap();
    let without_provenance = query(&mut unmapped);
    assert_eq!(
        without_provenance["callers"],
        json!([]),
        "{without_provenance:#}"
    );
    assert_eq!(adapter.referenced.lock().unwrap().len(), probes);
    assert_eq!(adapter.defined.lock().unwrap().len(), definitions);
}

#[test]
fn rootless_server_skips_a_rooted_adapters_compiler_results() {
    let files = service_files();
    let (dir, sha) = committed_checkout(&files);
    let adapter = FakeLsp {
        ts: TsAdapter::with_repo_root(dir.path().to_path_buf()),
        ..service_lsp(&files)
    };
    let mut store = store_of(&files);
    let main = store.0.get_ref("main").unwrap();
    store.0.cas_ref("origin-main", None, main.clone()).unwrap();
    store
        .0
        .record_git_checkout_provenance(&main, &sha, "")
        .unwrap();
    let id = symbol(&mut store, &adapter, "Deps");
    let mut server = SgpServer::new(2, 32);
    let result = call(
        &mut server,
        &mut store,
        &adapter,
        "callers",
        json!({ "symbol_id": id, "ref": "origin-main" }),
    );
    assert_eq!(result["callers"], json!([]), "{result:#}");
    assert!(adapter.referenced.lock().unwrap().is_empty());
    assert!(adapter.defined.lock().unwrap().is_empty());
}

#[test]
fn references_follow_verified_checkout_provenance_when_main_advances() {
    let files = service_files();
    let adapter = service_lsp(&files);
    let mut store = store_of(&files);
    let id = symbol(&mut store, &adapter, "Deps");
    let (main, mut next) = store.0.head_snapshot("main").unwrap();
    store
        .0
        .cas_ref("origin-main", None, main.commit_id.clone())
        .unwrap();
    let parsed = adapter
        .parse_in_memory("src/new-file.ts", "export const changed = 42;\n")
        .unwrap();
    next.symbols.extend(parsed.symbols);
    next.containers.extend(parsed.containers);
    next.compute_id();
    let snapshot = store.0.put_snapshot(next).unwrap();
    let diverged = Commit::new(
        vec![main.commit_id.clone()],
        snapshot,
        "test",
        main.seq + 1,
        BTreeSet::new(),
    );
    let diverged = store.0.put_commit(diverged).unwrap();
    store.0.cas_ref("feature", None, diverged.clone()).unwrap();

    let (mut server, _checkout) = verified_server(&mut store.0, &files);
    let alias = call(
        &mut server,
        &mut store,
        &adapter,
        "callers",
        json!({ "symbol_id": id, "ref": "origin-main" }),
    );
    assert_eq!(names(&alias, "callers"), ["Service.run"], "{alias:#}");
    assert_eq!(alias["callers"][0]["provenance"], json!(["lsp"]));
    assert_eq!(alias["coverage"]["compiler_checkout_verified"], true);

    let probes = adapter.referenced.lock().unwrap().len();
    assert!(probes > 0);
    let branch = call(
        &mut server,
        &mut store,
        &adapter,
        "callers",
        json!({ "symbol_id": id, "ref": "feature" }),
    );
    assert_eq!(branch["callers"], json!([]), "{branch:#}");
    assert_eq!(branch["coverage"]["compiler_checkout_verified"], false);
    assert!(branch["coverage"]["compiler_note"].is_string());
    assert_eq!(adapter.referenced.lock().unwrap().len(), probes);

    store
        .0
        .cas_ref("main", Some(&main.commit_id), diverged)
        .unwrap();
    let historical = call(
        &mut server,
        &mut store,
        &adapter,
        "callers",
        json!({ "symbol_id": id, "ref": "origin-main" }),
    );
    assert_eq!(
        names(&historical, "callers"),
        ["Service.run"],
        "{historical:#}"
    );

    store.0.delete_ref("main").unwrap();
    let without_main = call(
        &mut server,
        &mut store,
        &adapter,
        "callers",
        json!({ "symbol_id": id, "ref": "origin-main" }),
    );
    assert_eq!(
        names(&without_main, "callers"),
        ["Service.run"],
        "{without_main:#}"
    );
}

#[test]
fn a_reference_past_the_candidate_probe_cap_is_confirmed() {
    let mut files = vec![(
        "src/reopen.ts",
        "export class ReopenOrder {\n  async execute(id: string) {\n    return id;\n  }\n}\n"
            .to_owned(),
    )];
    let fan: Vec<String> = (10..40)
        .map(|i| format!("export function f{i}(x: any) {{\n  return x.execute(\"o\");\n}}\n"))
        .collect();
    files.push(("src/fan.ts", fan.concat()));
    let real = position(&files, "src/fan.ts", "f39(", "f39");
    let adapter = FakeLsp {
        references: Some(BTreeMap::from([(
            position(&files, "src/reopen.ts", "async execute", "execute"),
            vec![("src/fan.ts".to_owned(), real.1 + 1)],
        )])),
        ..FakeLsp::default()
    };
    let mut store = store_of(&files);
    let (mut server, _checkout) = verified_server(&mut store.0, &files);
    let reply = callers_of(&mut server, &mut store, &adapter, "ReopenOrder.execute");
    assert_eq!(names(&reply, "callers"), ["f39"], "{reply:#}");
    let candidates = names(&reply, "candidate_callers");
    assert_eq!(candidates.len(), 29, "{reply:#}");
    assert!(!candidates.contains(&"f39".to_owned()));
}

#[test]
fn a_doc_comment_does_not_stretch_a_member_over_the_next_declaration() {
    let files = vec![
        (
            "src/session.ts",
            "export class MeshSession {\n  isOpen(): boolean {\n    return true;\n  }\n}\n".into(),
        ),
        (
            "src/contract.ts",
            [
                "/**",
                " * Four doc lines above a one-line function: counted from the declaration line,",
                " * its body would end inside the type below.",
                " */",
                "export function unrelated(): void {}",
                "export type Openable = {",
                "  isOpen: () => boolean;",
                "};",
                "",
            ]
            .join("\n"),
        ),
        (
            "src/caller.ts",
            "export function check(s: any) {\n  return s.isOpen();\n}\n".into(),
        ),
    ];
    let call = position(&files, "src/caller.ts", "return s", "isOpen");
    let typed = site(&position(&files, "src/contract.ts", "isOpen:", "isOpen"));
    let adapter = FakeLsp {
        definitions: BTreeMap::from([(call, typed)]),
        ..FakeLsp::default()
    };
    let mut store = store_of(&files);
    let (mut server, _checkout) = verified_server(&mut store.0, &files);
    let reply = callers_of(&mut server, &mut store, &adapter, "MeshSession.isOpen");
    assert!(!adapter.defined.lock().unwrap().is_empty());
    // The call resolves to a type property, not to another method: it stays a candidate.
    assert_eq!(names(&reply, "candidate_callers"), ["check"], "{reply:#}");
}

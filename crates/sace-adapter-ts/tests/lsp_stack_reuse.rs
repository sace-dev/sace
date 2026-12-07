//! Regression tests for checkout-keyed warm LSP reuse, dirty-buffer cleanup,
//! baseline invalidation, git HEAD drift checks, and `untracked_verified` skipping.

#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "integration tests")]

use sace_adapter_config::ConfigAdapter;
use sace_adapter_ts::TsAdapter;
use sace_engine::{LanguageAdapter, RouterAdapter, ValidationHints};
use sace_model::{Container, Contract, Snapshot, SymbolId};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

const STRICT_TSCONFIG: &str = r#"{"compilerOptions":{"strict":true,"target":"ES2022","module":"ESNext","moduleResolution":"Bundler","noEmit":true},"include":["src"]}"#;

const FAKE_TSGO_PY: &str = r#"#!/usr/bin/env python3
import json, os, re, sys
from urllib.parse import unquote, urlparse

root = os.path.dirname(os.path.dirname(os.path.dirname(os.path.realpath(__file__))))
if "--lsp" not in sys.argv:
    open(os.path.join(root, ".cli-invocations.log"), "a").write(f"cli:{os.getpid()}\n")
    # Report the planted probe error, as a checker that ran its semantic pass does.
    with open(sys.argv[sys.argv.index("--project") + 1], encoding="utf-8") as config:
        probe = next(f for f in json.load(config)["files"] if f.endswith(".probe.ts"))
    print(f"{probe}(1,14): error TS2322: probe")
    sys.exit(2)

open(os.path.join(root, ".lsp-spawns.log"), "a").write(f"{os.getpid()}\n")
events_path = os.path.join(root, ".lsp-events.log")
def log_event(entry): open(events_path, "a").write(entry + "\n")
def uri_to_path(uri): return unquote(urlparse(uri).path)

def read_message():
    length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line: return None
        s = line.strip()
        if not s:
            if length is not None: break
            continue
        if s.lower().startswith(b"content-length:"):
            length = int(s.split(b":", 1)[1].strip())
    body = sys.stdin.buffer.read(length)
    return json.loads(body.decode("utf-8")) if len(body) == length else None

def send_message(payload):
    raw = json.dumps(payload).encode("utf-8")
    sys.stdout.buffer.write(f"Content-Length: {len(raw)}\r\n\r\n".encode("ascii") + raw)
    sys.stdout.buffer.flush()

open_docs, disk_cache = {}, {}

def read_source(path):
    for uri, text in open_docs.items():
        if uri_to_path(uri) == path: return text
    if path in disk_cache: return disk_cache[path]
    if os.path.isfile(path):
        disk_cache[path] = open(path, encoding="utf-8").read()
        return disk_cache[path]
    return None

def diag(line, col, code, msg):
    return {"range": {"start": {"line": line, "character": col}, "end": {"line": line, "character": col + 4}},
            "severity": 1, "code": code, "message": msg}

def check_document(uri):
    path = uri_to_path(uri)
    text = open_docs.get(uri) if uri in open_docs else (read_source(path) or "")
    if "FORCE_LSP_ERROR" in text: return None
    items = []
    dep_text = read_source(os.path.join(os.path.dirname(path), "dep.ts")) if "./dep" in text else None
    for idx, line in enumerate(text.splitlines()):
        if "return 'wrong'" in line or 'return "wrong"' in line:
            items.append(diag(idx, 4, 2322, "Type 'string' is not assignable to type 'number'."))
        if dep_text is not None and "return value" in line and re.search(r"value\s*=\s*['\"]", dep_text):
            items.append(diag(idx, 4, 2322, "Type 'string' is not assignable to type 'number'."))
        if "./extra" in line and read_source(os.path.join(os.path.dirname(path), "extra.ts")) is None:
            items.append(diag(idx, 0, 2307, "Cannot find module './extra'."))
    return items

while (msg := read_message()) is not None:
    method, msg_id = msg.get("method"), msg.get("id")
    if method == "initialize":
        send_message({"jsonrpc": "2.0", "id": msg_id, "result": {"capabilities": {"diagnosticProvider": {"interFileDependencies": True}}}})
    elif method == "textDocument/didOpen":
        doc = msg["params"]["textDocument"]
        open_docs[doc["uri"]] = doc["text"]
        log_event(f"open:{doc['uri']}")
    elif method == "textDocument/didClose":
        uri = msg["params"]["textDocument"]["uri"]
        open_docs.pop(uri, None)
        log_event(f"close:{uri}")
    elif method == "workspace/didChangeWatchedFiles":
        for ch in msg["params"].get("changes", []):
            disk_cache.pop(uri_to_path(ch["uri"]), None)
            log_event(f"watched:{ch['type']}:{ch['uri']}")
    elif method == "textDocument/diagnostic":
        items = check_document(msg["params"]["textDocument"]["uri"])
        if items is None:
            send_message({"jsonrpc": "2.0", "id": msg_id, "error": {"code": -32603, "message": "injected failure"}})
        else:
            send_message({"jsonrpc": "2.0", "id": msg_id, "result": {"kind": "full", "items": items}})
    elif method == "shutdown":
        send_message({"jsonrpc": "2.0", "id": msg_id, "result": None})
    elif method == "exit":
        break
"#;

fn create_fixture(
    label: &str,
    files: &[(&str, &str)],
    tracked: &[&str],
) -> (Fixture, RouterAdapter, Snapshot) {
    let dir =
        std::env::temp_dir().join(format!("sace-ts-lsp-reuse-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let fixture = Fixture(dir);
    for (rel, content) in files {
        let path = fixture.0.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
    }
    let bin = fixture.0.join("node_modules/.bin");
    fs::create_dir_all(&bin).unwrap();
    let tsgo = bin.join("tsgo");
    fs::write(&tsgo, FAKE_TSGO_PY).unwrap();
    fs::set_permissions(&tsgo, fs::Permissions::from_mode(0o755)).unwrap();

    let adapter = RouterAdapter::new()
        .with(
            "typescript",
            Box::new(TsAdapter::with_repo_root(fixture.0.clone())),
        )
        .with("config", Box::new(ConfigAdapter::new()));
    let tracked: Vec<String> = tracked.iter().map(|p| (*p).to_owned()).collect();
    let snapshot = adapter
        .import_files(&fixture.0.to_string_lossy(), &tracked)
        .unwrap();
    (fixture, adapter, snapshot)
}

fn find_symbol(snapshot: &Snapshot, name: &str) -> SymbolId {
    snapshot
        .symbols
        .values()
        .find(|sv| sv.alive && sv.display_name == name)
        .expect("missing symbol")
        .symbol_id
        .clone()
}

fn read_lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .map(|s| s.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

fn spawn_count(fixture: &Fixture) -> usize {
    read_lines(&fixture.0.join(".lsp-spawns.log")).len()
}

fn cli_count(fixture: &Fixture) -> usize {
    read_lines(&fixture.0.join(".cli-invocations.log")).len()
}

fn edit_body(snapshot: &mut Snapshot, symbol_id: &SymbolId, old: &str, new: &str) {
    let body = &mut snapshot.symbols.get_mut(symbol_id).unwrap().body;
    assert!(body.contains(old), "expected `{old}` in `{body}`");
    *body = body.replace(old, new);
}

fn delta_hints(
    changed: BTreeSet<String>,
    base_git_sha: Option<&str>,
    untracked_verified: bool,
) -> ValidationHints {
    ValidationHints {
        base_matches_checkout: true,
        changed_containers: Some(changed),
        base_git_sha: base_git_sha.map(str::to_owned),
        untracked_verified,
        ..ValidationHints::default()
    }
}

#[test]
fn four_slices_reuse_one_warm_lsp_with_zero_leaked_state_and_baseline_invalidation() {
    let (fixture, adapter, base) = create_fixture(
        "four-slices",
        &[
            ("tsconfig.json", STRICT_TSCONFIG),
            ("src/dep.ts", "export const value = 1;\n"),
            (
                "src/main.ts",
                "import { value } from './dep';\nexport function read(): number {\n    return value;\n}\n",
            ),
        ],
        &["src/dep.ts", "src/main.ts", "tsconfig.json"],
    );
    let dep_sym = find_symbol(&base, "value");
    let main_sym = find_symbol(&base, "read");
    let dep_ctr = base.symbols[&dep_sym].container_id.clone();
    let main_ctr = base.symbols[&main_sym].container_id.clone();
    let sha_v1 = "1111111111111111111111111111111111111111";
    let sha_v2 = "2222222222222222222222222222222222222222";

    // Slice 1: introduce a valid function `foo` in src/main.ts -> passes, 1 warm LSP spawned.
    let mut slice1 = base.clone();
    let mut foo = slice1.symbols[&main_sym].clone();
    foo.symbol_id = "sym_foo".into();
    foo.display_name = "foo".into();
    foo.body = "export function foo(): number {\n    return 42;\n}".into();
    foo.order_rank = 9999;
    foo.rehash();
    slice1.symbols.insert(foo.symbol_id.clone(), foo);
    slice1
        .containers
        .get_mut(&main_ctr)
        .unwrap()
        .members
        .push("sym_foo".into());
    adapter
        .validate_scoped_with_hints(
            &slice1,
            &BTreeSet::from(["sym_foo".to_owned(), main_sym.clone()]),
            delta_hints(BTreeSet::from([main_ctr.clone()]), Some(sha_v1), true),
        )
        .expect("slice 1 should pass");
    assert_eq!(spawn_count(&fixture), 1, "slice 1 spawns 1 warm LSP");
    assert_eq!(cli_count(&fixture), 0);

    // Slice 2: mutate dep.ts to a string -> reuses SAME warm LSP and catches real TS2322 error.
    let mut slice2 = slice1.clone();
    edit_body(&mut slice2, &dep_sym, "= 1", "= 'bad'");
    let diags = adapter
        .validate_scoped_with_hints(
            &slice2,
            &BTreeSet::from([main_sym.clone()]),
            delta_hints(
                BTreeSet::from([dep_ctr.clone(), main_ctr.clone()]),
                Some(sha_v1),
                true,
            ),
        )
        .expect_err("slice 2 must catch TS2322");
    assert!(
        diags.iter().any(|d| d.message.contains("TS2322")),
        "expected TS2322, got {diags:?}"
    );
    assert_eq!(spawn_count(&fixture), 1, "slice 2 must reuse warm LSP");

    // Slice 3: clean code -> reuses SAME warm LSP and passes with ZERO leaked diagnostics from Slice 2.
    let mut slice3 = slice1.clone();
    edit_body(&mut slice3, &"sym_foo".to_owned(), "42", "43");
    adapter
        .validate_scoped_with_hints(
            &slice3,
            &BTreeSet::from([main_sym.clone(), "sym_foo".to_owned()]),
            delta_hints(BTreeSet::from([main_ctr.clone()]), Some(sha_v1), true),
        )
        .expect("slice 3 must pass with zero leaked diagnostics");
    assert_eq!(spawn_count(&fixture), 1, "slice 3 must reuse warm LSP");

    // Slice 4: add a virtual file `src/extra.ts` (not on disk) -> reuses SAME warm LSP and cleans it up.
    let mut slice4 = slice3.clone();
    let extra_ctr_id = "ctr_extra".to_owned();
    let mut extra_ctr = Container::new(&extra_ctr_id, "typescript", "file", "src/extra.ts", false);
    let mut extra_sym = slice4.symbols[&main_sym].clone();
    extra_sym.symbol_id = "sym_extra".into();
    extra_sym.display_name = "extra".into();
    extra_sym.container_id = extra_ctr_id.clone();
    extra_sym.body = "export const extra: number = 7;".into();
    extra_sym.contract = Contract::new("typescript", "export const extra: number");
    extra_sym.order_rank = 1;
    extra_sym.rehash();
    extra_ctr.members.push("sym_extra".into());
    slice4.containers.insert(extra_ctr_id.clone(), extra_ctr);
    slice4.symbols.insert("sym_extra".into(), extra_sym);
    adapter
        .validate_scoped_with_hints(
            &slice4,
            &BTreeSet::from(["sym_extra".to_owned()]),
            delta_hints(BTreeSet::from([extra_ctr_id]), Some(sha_v1), true),
        )
        .expect("slice 4 with virtual file should pass");
    assert_eq!(
        spawn_count(&fixture),
        1,
        "all 4 slices must share 1 warm LSP"
    );

    // `didClose` is a one-way JSON-RPC notification, so allow the child fake LSP
    // process to drain its stdin pipe and flush `.lsp-events.log`.
    let events_log = fixture.0.join(".lsp-events.log");
    let mut events = Vec::new();
    for attempt in 0..200 {
        events = read_lines(&events_log);
        let opens = events.iter().filter(|e| e.starts_with("open:")).count();
        let closes = events.iter().filter(|e| e.starts_with("close:")).count();
        if (opens >= 4 && opens == closes) || attempt == 199 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let opens = events.iter().filter(|e| e.starts_with("open:")).count();
    let closes = events.iter().filter(|e| e.starts_with("close:")).count();
    assert!(opens >= 4, "expected didOpen events, got {events:?}");
    assert_eq!(
        opens, closes,
        "every opened buffer must be closed: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| e.starts_with("watched:3:") && e.ends_with("src/extra.ts")),
        "virtual file must emit Deleted watched notification on close: {events:?}"
    );

    // Changing base_git_sha invalidates the old warm LSP and respawns cleanly for the new baseline.
    adapter
        .validate_scoped_with_hints(
            &slice3,
            &BTreeSet::from([main_sym.clone()]),
            delta_hints(BTreeSet::from([main_ctr.clone()]), Some(sha_v2), true),
        )
        .expect("new baseline must succeed");
    assert_eq!(
        spawn_count(&fixture),
        2,
        "new base_git_sha must respawn LSP"
    );

    // Subsequent slice on sha_v2 reuses the new warm LSP.
    adapter
        .validate_scoped_with_hints(
            &slice3,
            &BTreeSet::from([main_sym]),
            delta_hints(BTreeSet::from([main_ctr]), Some(sha_v2), true),
        )
        .expect("second slice on sha_v2 must reuse warm LSP");
    assert_eq!(
        spawn_count(&fixture),
        2,
        "sha_v2 slices share the new warm LSP"
    );
}

#[test]
fn git_head_drift_invalidates_warm_lsp_and_fails_closed() {
    let (fixture, adapter, base) = create_fixture(
        "git-drift",
        &[
            ("tsconfig.json", STRICT_TSCONFIG),
            (".gitignore", "node_modules/\n.lsp-*.log\n.cli-*.log\n"),
            ("src/dep.ts", "export const value = 1;\n"),
            (
                "src/main.ts",
                "import { value } from './dep';\nexport function read(): number {\n    return value;\n}\n",
            ),
        ],
        &["src/dep.ts", "src/main.ts", "tsconfig.json"],
    );
    let git = |args: &[&str]| -> String {
        let out = sace_host::program_command("git", None)
            .args(args)
            .current_dir(&fixture.0)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .expect("git must run");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    git(&["init", "-b", "main"]);
    git(&[
        "add",
        "tsconfig.json",
        ".gitignore",
        "src/dep.ts",
        "src/main.ts",
    ]);
    git(&["commit", "-m", "initial"]);
    let sha1 = git(&["rev-parse", "HEAD"]);

    let main_sym = find_symbol(&base, "read");
    let main_ctr = base.symbols[&main_sym].container_id.clone();

    adapter
        .validate_scoped_with_hints(
            &base,
            &BTreeSet::from([main_sym.clone()]),
            delta_hints(BTreeSet::from([main_ctr.clone()]), Some(&sha1), true),
        )
        .expect("matching git HEAD uses warm LSP");
    assert_eq!(spawn_count(&fixture), 1);
    assert_eq!(cli_count(&fixture), 0);

    // Advance HEAD on disk without updating caller's base_git_sha.
    fs::write(fixture.0.join("src/dep.ts"), "export const value = 2;\n").unwrap();
    git(&["add", "src/dep.ts"]);
    git(&["commit", "-m", "advance"]);
    let sha2 = git(&["rev-parse", "HEAD"]);
    assert_ne!(sha1, sha2);

    // Stale sha1 must NOT reuse the warm LSP; it fails closed to CLI fallback.
    adapter
        .validate_scoped_with_hints(
            &base,
            &BTreeSet::from([main_sym.clone()]),
            delta_hints(BTreeSet::from([main_ctr.clone()]), Some(&sha1), true),
        )
        .expect("stale HEAD falls back cleanly");
    assert_eq!(
        spawn_count(&fixture),
        1,
        "stale HEAD must not spawn/reuse LSP"
    );
    assert_eq!(cli_count(&fixture), 1, "stale HEAD must fail closed to CLI");

    // Passing updated sha2 spawns a fresh warm LSP for the new HEAD.
    adapter
        .validate_scoped_with_hints(
            &base,
            &BTreeSet::from([main_sym]),
            delta_hints(BTreeSet::from([main_ctr]), Some(&sha2), true),
        )
        .expect("matching new HEAD spawns fresh warm LSP");
    assert_eq!(spawn_count(&fixture), 2);
}

#[test]
fn failed_lsp_request_tears_down_session_and_respawns_cleanly() {
    let (fixture, adapter, base) = create_fixture(
        "dirty-reset",
        &[
            ("tsconfig.json", STRICT_TSCONFIG),
            (
                "src/main.ts",
                "export function read(): number {\n    return 1;\n}\n",
            ),
        ],
        &["src/main.ts", "tsconfig.json"],
    );
    let main_sym = find_symbol(&base, "read");
    let main_ctr = base.symbols[&main_sym].container_id.clone();
    let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    adapter
        .validate_scoped_with_hints(
            &base,
            &BTreeSet::from([main_sym.clone()]),
            delta_hints(BTreeSet::from([main_ctr.clone()]), Some(sha), true),
        )
        .expect("initial clean check succeeds");
    assert_eq!(spawn_count(&fixture), 1);

    // Inject an LSP protocol error mid-request: must drop session and fall back cleanly.
    let mut failing = base.clone();
    edit_body(
        &mut failing,
        &main_sym,
        "return 1;",
        "// FORCE_LSP_ERROR\n    return 1;",
    );
    adapter
        .validate_scoped_with_hints(
            &failing,
            &BTreeSet::from([main_sym.clone()]),
            delta_hints(BTreeSet::from([main_ctr.clone()]), Some(sha), true),
        )
        .expect("injected LSP failure falls back to CLI");
    assert_eq!(cli_count(&fixture), 1);

    // Next clean request must respawn a fresh LSP (never reuse the failed session).
    adapter
        .validate_scoped_with_hints(
            &base,
            &BTreeSet::from([main_sym]),
            delta_hints(BTreeSet::from([main_ctr]), Some(sha), true),
        )
        .expect("subsequent check respawns clean LSP");
    assert_eq!(spawn_count(&fixture), 2);
}

#[test]
fn untracked_verified_skips_disk_scan_while_default_guards_untracked_files() {
    let (fixture, adapter, base) = create_fixture(
        "untracked",
        &[
            ("tsconfig.json", STRICT_TSCONFIG),
            (
                "src/main.ts",
                "export function read(): number {\n    return 1;\n}\n",
            ),
            ("src/stray.ts", "export const stray = 1;\n"),
        ],
        &["src/main.ts", "tsconfig.json"],
    );
    let main_sym = find_symbol(&base, "read");
    let main_ctr = base.symbols[&main_sym].container_id.clone();
    let sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    // untracked_verified = false catches src/stray.ts and falls back to CLI.
    adapter
        .validate_scoped_with_hints(
            &base,
            &BTreeSet::from([main_sym.clone()]),
            delta_hints(BTreeSet::from([main_ctr.clone()]), Some(sha), false),
        )
        .expect("untracked file falls back cleanly");
    assert_eq!(spawn_count(&fixture), 0);
    assert_eq!(cli_count(&fixture), 1);

    // untracked_verified = true skips the disk walk and runs in-place on the warm LSP.
    adapter
        .validate_scoped_with_hints(
            &base,
            &BTreeSet::from([main_sym]),
            delta_hints(BTreeSet::from([main_ctr]), Some(sha), true),
        )
        .expect("untracked_verified skips scan and uses warm LSP");
    assert_eq!(spawn_count(&fixture), 1);
    assert_eq!(cli_count(&fixture), 1);
}

#[test]
fn none_base_git_sha_uses_ephemeral_lsp_per_slice() {
    let (fixture, adapter, base) = create_fixture(
        "ephemeral",
        &[
            ("tsconfig.json", STRICT_TSCONFIG),
            (
                "src/main.ts",
                "export function read(): number {\n    return 1;\n}\n",
            ),
        ],
        &["src/main.ts", "tsconfig.json"],
    );
    let main_sym = find_symbol(&base, "read");
    let main_ctr = base.symbols[&main_sym].container_id.clone();

    for expected_spawns in [1, 2] {
        adapter
            .validate_scoped_with_hints(
                &base,
                &BTreeSet::from([main_sym.clone()]),
                delta_hints(BTreeSet::from([main_ctr.clone()]), None, true),
            )
            .expect("ephemeral delta check passes");
        assert_eq!(spawn_count(&fixture), expected_spawns);
    }
}

use super::{
    LspClient, LspDiagnostic, LspLocation, LspPool, Request, Slots, file_uri_from,
    parse_definition_locations, parse_report, read_frame, uri_to_relative_path, write_frame,
};
use serde_json::json;
use std::io::Cursor;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::{Mutex, mpsc};
use std::time::Duration;

/// Each `(root, executable)` gets its own slot: holding one locked never blocks another, a
/// checkout reuses the same slot, and past the capacity the least recently used slot leaves
/// the map while a caller still holding it keeps a valid value.
#[test]
fn slots_are_keyed_independently_locked_and_evicted_least_recently_used() {
    let mut slots: Slots<&str, Vec<u32>> = Slots::new(2);
    let first = slots.checkout(&"repo-a");
    let second = slots.checkout(&"repo-b");
    let held = first.lock().unwrap();
    second.lock().unwrap().push(2);
    drop(held);
    first.lock().unwrap().push(1);
    assert!(Arc::ptr_eq(&slots.checkout(&"repo-a"), &first));
    let _third = slots.checkout(&"repo-c");
    assert_eq!(
        slots.keys(),
        ["repo-a", "repo-c"],
        "repo-b was least recent"
    );
    assert_eq!(*second.lock().unwrap(), [2], "an evicted slot stays valid");
    assert_eq!(Arc::strong_count(&second), 1, "the map no longer holds it");
    assert!(slots.checkout(&"repo-b").lock().unwrap().is_empty());
    assert_eq!(*first.lock().unwrap(), [1]);
    assert_eq!(Slots::<u8, ()>::new(0).capacity, 1);
}

fn spawn_request(root: PathBuf, executable: PathBuf) -> Request<'static> {
    Request {
        executable,
        root,
        project: None,
        baseline: None,
        open: Vec::new(),
        targets: Vec::new(),
        watched: Vec::new(),
        modules: Vec::new(),
    }
}

/// An executable that cannot start is remembered as unsupported (the caller falls back to
/// the CLI checker without respawning it), without poisoning other executables or roots.
#[test]
fn a_missing_executable_is_unsupported_once_and_leaves_other_sessions_alone() {
    let pool = LspPool::with_capacity(2);
    let repo_a = sace_host::ScratchDir::new("sace-lsp-a").unwrap();
    let repo_b = sace_host::ScratchDir::new("sace-lsp-b").unwrap();
    let missing = repo_a.path().join("missing-tsgo.exe");
    let first = pool
        .diagnose(&spawn_request(repo_a.path().to_path_buf(), missing.clone()))
        .unwrap_err();
    assert!(first.contains("could not start"), "{first}");
    let again = pool
        .diagnose(&spawn_request(repo_b.path().to_path_buf(), missing))
        .unwrap_err();
    assert!(again.contains("has no usable language server"), "{again}");
    let state = pool.state.lock().unwrap();
    assert!(
        state.sessions.keys().is_empty(),
        "no slot outlives a failed start"
    );
    assert_eq!(state.unsupported.len(), 1);
}

#[test]
fn a_missing_working_directory_does_not_mark_the_executable_unsupported() {
    let pool = LspPool::with_capacity(2);
    let scratch = sace_host::ScratchDir::new("sace-lsp-cwd").unwrap();
    let executable = std::env::current_exe().unwrap();
    let request = spawn_request(scratch.path().join("missing-root"), executable);

    for _ in 0..2 {
        let error = pool.diagnose(&request).unwrap_err();
        assert!(error.contains("could not start"), "{error}");
    }
    assert!(pool.state.lock().unwrap().unsupported.is_empty());
}

#[cfg(windows)]
#[test]
fn an_invalid_windows_executable_is_marked_unsupported() {
    let pool = LspPool::with_capacity(2);
    let scratch = sace_host::ScratchDir::new("sace-lsp-exe").unwrap();
    let executable = scratch.path().join("invalid-tsgo.exe");
    std::fs::write(&executable, b"not a Windows executable").unwrap();
    let request = spawn_request(scratch.path().to_path_buf(), executable);

    let error = pool.diagnose(&request).unwrap_err();
    assert!(error.contains("could not start"), "{error}");
    let again = pool.diagnose(&request).unwrap_err();
    assert!(again.contains("has no usable language server"), "{again}");
}

#[test]
fn unix_paths_become_file_uris() {
    assert_eq!(
        file_uri_from("/home/dev/repo/src/a.ts"),
        "file:///home/dev/repo/src/a.ts"
    );
    assert_eq!(
        file_uri_from("/home/dev/my repo/src/ünï code#1.tsx"),
        "file:///home/dev/my%20repo/src/%C3%BCn%C3%AF%20code%231.tsx"
    );
    assert_eq!(file_uri_from("/a/b%c.ts"), "file:///a/b%25c.ts");
}

#[test]
fn windows_drive_verbatim_and_unc_paths_become_file_uris() {
    assert_eq!(
        file_uri_from(r"C:\Users\Dev\repo\src\App.tsx"),
        "file:///C:/Users/Dev/repo/src/App.tsx"
    );
    assert_eq!(
        file_uri_from(r"\\?\D:\work\my app\x.ts"),
        "file:///D:/work/my%20app/x.ts"
    );
    assert_eq!(
        file_uri_from("C:/a:b/x.ts"),
        "file:///C:/a%3Ab/x.ts",
        "only the drive colon stays literal"
    );
    assert_eq!(
        file_uri_from(r"\\server\share\x.ts"),
        "file://server/share/x.ts"
    );
    assert_eq!(
        file_uri_from(r"\\?\UNC\server\share\x.ts"),
        "file://server/share/x.ts"
    );
}

#[test]
fn frames_round_trip_and_reject_oversized_or_truncated_input() {
    let mut buffer = Vec::new();
    let message = json!({"jsonrpc": "2.0", "id": 1, "result": {"text": "🦀"}});
    write_frame(&mut buffer, &message).unwrap();
    write_frame(&mut buffer, &json!({"jsonrpc": "2.0", "method": "x"})).unwrap();
    let mut reader = Cursor::new(buffer);
    assert_eq!(read_frame(&mut reader).unwrap(), Some(message));
    assert!(read_frame(&mut reader).unwrap().is_some());
    assert_eq!(read_frame(&mut reader).unwrap(), None);
    let mut huge = Cursor::new(b"Content-Length: 999999999999\r\n\r\n{}".to_vec());
    assert!(read_frame(&mut huge).is_err());
    let mut short = Cursor::new(b"Content-Length: 10\r\n\r\n{}".to_vec());
    assert!(read_frame(&mut short).is_err());
}

#[test]
fn reports_keep_only_errors_with_their_codes() {
    let report = json!({"kind": "full", "items": [
        {"range": {"start": {"line": 2, "character": 18}}, "severity": 1, "code": 7006,
         "message": "Parameter 'p' implicitly has an 'any' type."},
        {"range": {"start": {"line": 1, "character": 4}}, "severity": 4, "code": 6133,
         "message": "'u' is declared but its value is never read."},
        {"range": {"start": {"line": 0, "character": 0}}, "code": "TS2307",
         "message": "Cannot find module 'nope'."},
    ]});
    assert_eq!(
        parse_report(&report).unwrap(),
        [
            LspDiagnostic {
                line: 2,
                character: 18,
                code: "7006".into(),
                message: "Parameter 'p' implicitly has an 'any' type.".into(),
            },
            LspDiagnostic {
                line: 0,
                character: 0,
                code: "2307".into(),
                message: "Cannot find module 'nope'.".into(),
            },
        ]
    );
    assert!(parse_report(&json!({"kind": "unchanged"})).is_err());
}

#[test]
fn slots_idle_eviction_drops_stale_entries_and_keeps_active() {
    let mut slots: Slots<&str, u32> = Slots::new(4);
    let base = super::now_instant();
    *slots.checkout(&"stale").lock().unwrap() = 1;
    *slots.checkout(&"fresh").lock().unwrap() = 2;
    {
        let (_, _, last_used) = slots.entries.get_mut(&"fresh").unwrap();
        *last_used = base + Duration::from_secs(500);
    }
    slots.evict_idle_at(Duration::from_secs(200), base + Duration::from_mins(10));
    assert_eq!(slots.keys(), ["fresh"]);
}

#[test]
fn parse_definition_handles_location_array_and_location_link() {
    let single = json!({
        "uri": "file:///repo/src/mesh.ts",
        "range": {"start": {"line": 12, "character": 4}, "end": {"line": 12, "character": 10}}
    });
    assert_eq!(
        parse_definition_locations(&single),
        [LspLocation {
            path: PathBuf::from("/repo/src/mesh.ts"),
            line: 12,
            character: 4,
        }]
    );
    let links = json!([
        {
            "targetUri": "file:///repo/src/dialer.ts",
            "targetRange": {"start": {"line": 20, "character": 0}, "end": {"line": 25, "character": 1}},
            "targetSelectionRange": {"start": {"line": 21, "character": 2}, "end": {"line": 21, "character": 8}}
        }
    ]);
    assert_eq!(
        parse_definition_locations(&links),
        [LspLocation {
            path: PathBuf::from("/repo/src/dialer.ts"),
            line: 21,
            character: 2,
        }]
    );
    assert!(parse_definition_locations(&serde_json::Value::Null).is_empty());
    assert_eq!(
        uri_to_relative_path(
            "file:///repo/src/mesh%20file.ts",
            std::path::Path::new("/repo")
        ),
        Some(PathBuf::from("src/mesh file.ts"))
    );
}

#[test]
fn lsp_client_definition_sends_request_and_parses_location() {
    // @sace-calls for_test
    #[derive(Clone)]
    struct SharedSink(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let written = Arc::new(Mutex::new(Vec::new()));
    let (tx, rx) = mpsc::channel();
    tx.send(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": [{
            "uri": "file:///repo/src/session.ts",
            "range": {"start": {"line": 8, "character": 2}}
        }]
    }))
    .unwrap();
    let mut client = LspClient::for_test(Box::new(SharedSink(Arc::clone(&written))), rx);
    let locs = client
        .definition("file:///repo/src/caller.ts", 14, 18)
        .unwrap();
    assert_eq!(
        locs,
        [LspLocation {
            path: PathBuf::from("/repo/src/session.ts"),
            line: 8,
            character: 2,
        }]
    );
    let bytes = written.lock().unwrap().clone();
    let mut cursor = Cursor::new(bytes);
    let sent = read_frame(&mut cursor).unwrap().unwrap();
    assert_eq!(sent["method"], "textDocument/definition");
    assert_eq!(sent["params"]["position"]["line"], 14);
    assert_eq!(sent["params"]["position"]["character"], 18);
}

#[test]
fn head_mismatch_evicts_read_only_sessions_and_missing_definition_is_noop() {
    #[derive(Clone)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let dir = std::env::temp_dir().join(format!(
        "sace-lsp-ro-evict-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(
        dir.join(".git/HEAD"),
        "1111111111111111111111111111111111111111\n",
    )
    .unwrap();

    let pool = LspPool::default();
    let ro_key = super::SessionKey {
        root: dir.clone(),
        project: None,
        executable: PathBuf::from("tsgo"),
        baseline: None,
        read_only: true,
    };
    {
        let mut state = pool.state.lock().unwrap();
        let _ = state.sessions.checkout(&ro_key);
        assert_eq!(state.sessions.keys().len(), 1);
    }
    let mut req = spawn_request(dir.clone(), PathBuf::from("tsgo"));
    req.baseline = Some("2222222222222222222222222222222222222222".into());
    let err = pool.diagnose(&req).unwrap_err();
    assert!(err.contains("no longer matches baseline"), "{err}");
    assert!(
        pool.state.lock().unwrap().sessions.keys().is_empty(),
        "HEAD mismatch must evict read_only sessions too"
    );
    let _ = std::fs::remove_dir_all(&dir);

    let written = Arc::new(Mutex::new(Vec::new()));
    let (_tx, rx) = mpsc::channel();
    let mut client = LspClient::for_test(Box::new(Sink(Arc::clone(&written))), rx);
    client.supports_definition = false;
    let locs = client
        .definition("file:///repo/src/caller.ts", 1, 2)
        .expect("missing definitionProvider must return Ok(empty), not kill session");
    assert!(locs.is_empty());
    assert!(written.lock().unwrap().is_empty());
}

/// A `Write` sink that keeps every byte the client sends.
#[derive(Clone, Default)]
struct Recorded(Arc<Mutex<Vec<u8>>>);

impl Write for Recorded {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn lsp_client_references_excludes_declarations_and_parses_locations() {
    let sent = Recorded::default();
    let (tx, rx) = mpsc::channel();
    tx.send(json!({"jsonrpc": "2.0", "id": 1, "result": [
        {"uri": "file:///repo/src/a.ts", "range": {"start": {"line": 3, "character": 9}}},
        {"uri": "file:///repo/src/b%20c.ts", "range": {"start": {"line": 0, "character": 1}}},
    ]}))
    .unwrap();
    tx.send(json!({"jsonrpc": "2.0", "id": 2, "result": null}))
        .unwrap();
    let mut client = LspClient::for_test(Box::new(sent.clone()), rx);
    let locations = client
        .references("file:///repo/src/deps.ts", 4, 11)
        .unwrap()
        .expect("the server offers references");
    assert_eq!(
        locations,
        [
            LspLocation {
                path: PathBuf::from("/repo/src/a.ts"),
                line: 3,
                character: 9,
            },
            LspLocation {
                path: PathBuf::from("/repo/src/b c.ts"),
                line: 0,
                character: 1,
            },
        ]
    );
    assert_eq!(
        client.references("file:///repo/src/deps.ts", 0, 0).unwrap(),
        Some(Vec::new()),
        "a null result is an empty answer, not a missing provider"
    );
    let request = read_frame(&mut Cursor::new(sent.0.lock().unwrap().clone()))
        .unwrap()
        .unwrap();
    assert_eq!(request["method"], "textDocument/references");
    assert_eq!(request["params"]["position"]["line"], 4);
    assert_eq!(request["params"]["position"]["character"], 11);
    assert_eq!(request["params"]["context"]["includeDeclaration"], false);
}

#[test]
fn missing_references_provider_answers_none_without_a_request() {
    let sent = Recorded::default();
    let (_tx, rx) = mpsc::channel();
    let mut client = LspClient::for_test(Box::new(sent.clone()), rx);
    client.supports_references = false;
    assert_eq!(client.references("file:///repo/a.ts", 1, 2), Ok(None));
    assert!(sent.0.lock().unwrap().is_empty());
    for (capabilities, offered) in [
        (json!({"capabilities": {"referencesProvider": true}}), true),
        (json!({"capabilities": {"referencesProvider": {}}}), true),
        (
            json!({"capabilities": {"referencesProvider": false}}),
            false,
        ),
        (json!({"capabilities": {}}), false),
    ] {
        assert_eq!(
            super::advertises(&capabilities, "referencesProvider"),
            offered,
            "{capabilities}"
        );
    }
}

#[test]
fn reference_locations_outside_the_repository_are_dropped() {
    let repo = sace_host::ScratchDir::new("sace-lsp-confine").unwrap();
    let root = sace_host::canonical_plain(repo.path()).unwrap();
    let at = |path: PathBuf, line| LspLocation {
        path,
        line,
        character: 0,
    };
    let locations = vec![
        at(root.join("src/in.ts"), 6),
        at(root.join("../outside.ts"), 1),
        at(PathBuf::from("/etc/passwd"), 1),
    ];
    assert_eq!(
        crate::repo_relative_lines(locations, &root),
        [("src/in.ts".to_owned(), 7)]
    );
}

#[test]
fn resolve_references_on_main_rejects_traversal_and_missing_roots() {
    let repo = sace_host::ScratchDir::new("sace-lsp-refs-confine").unwrap();
    let adapter = crate::TsAdapter::with_repo_root(repo.path().to_path_buf());
    for path in ["../outside.ts", "/etc/passwd", "src/missing.ts"] {
        assert_eq!(adapter.resolve_ts_references_on_main(path, 1, 0), None);
    }
    assert_eq!(
        crate::TsAdapter::default().resolve_ts_references_on_main("src/a.ts", 1, 0),
        None
    );
}

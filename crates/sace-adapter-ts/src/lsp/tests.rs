use super::{
    LspDiagnostic, LspPool, Request, Slots, file_uri_from, parse_report, read_frame, write_frame,
};
use serde_json::json;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;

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

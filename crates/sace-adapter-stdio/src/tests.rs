#![allow(clippy::expect_used, clippy::unwrap_used, reason = "unit test suite")]

use super::{
    Duration, InMemoryParseError, LanguageAdapter, SoundnessMode, StdioAdapter, StdioHealthState,
};
use sace_model::{Container, Contract, Snapshot, SymbolVersion};
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[test]
fn go_dot_imports_are_wildcards_through_the_router() {
    let go =
        StdioAdapter::lazy_with_env("go", SoundnessMode::StaticSound, "unused-sidecar", &[], &[]);
    let mut router = sace_engine::RouterAdapter::new();
    router.register("go", Box::new(go));

    assert!(router.is_wildcard_import_line("go", "  import . \"example.com/lib\""));
    assert!(router.is_wildcard_import_line("go", "import .\"example.com/lib\""));
    assert!(!router.is_wildcard_import_line("go", "import lib \"example.com/lib\""));
    assert!(!router.is_wildcard_import_line("rust", "import . \"example.com/lib\""));
}

/// One single-symbol file `ctr_{i}` / `sym_{i}` (never drifted: `sym_ver = 0`).
fn file(snap: &mut Snapshot, i: usize, path: &str, language: &str) {
    let (cid, sid) = (format!("ctr_{i}"), format!("sym_{i}"));
    let mut container = Container::new(cid.clone(), language, "module", path, false);
    container.members = vec![sid.clone()];
    snap.containers.insert(cid.clone(), container);
    let mut sv = SymbolVersion {
        symbol_id: sid.clone(),
        alive: true,
        language: language.into(),
        kind: "function".into(),
        display_name: sid.clone(),
        namespace: "value".into(),
        container_id: cid,
        parent_id: None,
        visibility: "pub".into(),
        body: "x\n".into(),
        doc: String::new(),
        contract: Contract::new(language, ""),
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
    snap.symbols.insert(sid, sv);
}

#[test]
fn validation_slices_keep_every_container_of_another_language() {
    let adapter = sidecar("exec sleep 60");
    let mut snap = Snapshot::default();
    for i in 0..70 {
        file(&mut snap, i, &format!("src/m{i}.rs"), "rust");
    }
    file(&mut snap, 70, "assets/banner.txt", "text");
    let to_check = BTreeSet::from(["sym_0".to_string()]);
    let seeds = adapter.validation_seeds(&snap, &to_check);
    let sliced = StdioAdapter::slice_closure(&snap, &seeds);
    assert!(
        sliced.containers.contains_key("ctr_70") && sliced.symbols.contains_key("sym_70"),
        "a projected compile-time input must survive the closure slice"
    );
    assert!(
        !sliced.containers.contains_key("ctr_1"),
        "unrelated Rust files are still sliced away"
    );
}

#[test]
fn referenced_paths_are_read_from_the_sidecar_reply() {
    let adapter = sidecar(
        r#"while IFS= read -r line; do printf '%s\n' '{"id":1,"ok":true,"result":{"paths":["assets/a.txt"]}}'; done"#,
    );
    let paths = adapter.validation_referenced_paths(&Snapshot::default(), &BTreeSet::new());
    assert_eq!(paths, BTreeSet::from(["assets/a.txt".to_string()]));
}

#[test]
fn a_sidecar_without_referenced_paths_is_asked_only_once() {
    let log = std::env::temp_dir().join(format!(
        "sace-stdio-referenced-paths-{}.log",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&log);
    let script = format!(
        r#"while IFS= read -r line; do echo x >> '{}'; printf '%s\n' '{{"id":1,"ok":false,"error":"unknown method: validation_referenced_paths"}}'; done"#,
        log.display()
    );
    let adapter = sidecar(&script);
    let pid = adapter.child_pid().expect("a live child");
    for _ in 0..3 {
        assert!(
            adapter
                .validation_referenced_paths(&Snapshot::default(), &BTreeSet::new())
                .is_empty()
        );
    }
    let calls = std::fs::read_to_string(&log)
        .unwrap_or_default()
        .lines()
        .count();
    let _ = std::fs::remove_file(&log);
    assert_eq!(
        calls, 1,
        "an unsupported method is cached after one round trip"
    );
    assert_eq!(
        adapter.child_pid(),
        Some(pid),
        "`ok: false` keeps the worker"
    );
}

/// A sidecar that logs every request line to a fresh log file and answers each with `reply`.
fn logging_sidecar(tag: &str, reply: &str) -> (StdioAdapter, std::path::PathBuf) {
    let log = std::env::temp_dir().join(format!(
        "sace-stdio-parse-in-memory-{tag}-{}.log",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&log);
    let script = format!(
        r#"while IFS= read -r line; do printf '%s\n' "$line" >> '{}'; printf '%s\n' '{reply}'; done"#,
        log.display()
    );
    (sidecar(&script), log)
}

fn logged_requests(log: &std::path::Path) -> Vec<Value> {
    let lines = std::fs::read_to_string(log).unwrap_or_default();
    let _ = std::fs::remove_file(log);
    lines
        .lines()
        .map(|line| serde_json::from_str(line).expect("a JSON request line"))
        .collect()
}

#[test]
fn import_uses_host_scope_even_when_an_older_sidecar_returns_extra_files() {
    let dir = sace_host::ScratchDir::new("sace-stdio-import-scope").expect("scratch dir");
    let root = dir.path();
    std::fs::create_dir(root.join("build")).expect("source directory");
    std::fs::write(root.join("build/source.rs"), "pub fn source() {}\n").expect("source file");
    std::fs::write(root.join("generated.rs"), "pub fn generated() {}\n").expect("generated file");
    std::fs::write(root.join(".saceignore"), "/generated.rs\n").expect("ignore file");
    let mut unfiltered = Snapshot::default();
    file(&mut unfiltered, 1, "build/source.rs", "rust");
    file(&mut unfiltered, 2, "generated.rs", "rust");
    unfiltered.compute_id();
    let reply = json!({"id": 1, "ok": true, "result": unfiltered}).to_string();
    let (adapter, log) = logging_sidecar("import-scope", &reply);

    let result = adapter
        .import_repo(root.to_str().expect("UTF-8 scratch path"))
        .expect("import");
    assert_eq!(result.containers.len(), 1);
    assert_eq!(result.containers["ctr_1"].path_meta, "build/source.rs");
    assert!(!result.symbols.contains_key("sym_2"));
    let files = logged_requests(&log)[0]["params"]["files"].clone();
    let paths = files.as_array().expect("host paths");
    assert!(paths.contains(&json!("build/source.rs")));
    assert!(!paths.contains(&json!("generated.rs")));
}

#[test]
fn parse_in_memory_is_answered_by_the_sidecar() {
    let snapshot = Snapshot {
        snapshot_id: "snap_in_memory".into(),
        ..Snapshot::default()
    };
    let reply = json!({ "id": 1, "ok": true, "result": snapshot }).to_string();
    let (adapter, log) = logging_sidecar("ok", &reply);
    assert_eq!(
        adapter.parse_in_memory("src/lib.rs", "pub fn a() {}\n"),
        Ok(snapshot)
    );
    let requests = logged_requests(&log);
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(requests[0]["method"], json!("parse_in_memory"));
    assert_eq!(
        requests[0]["params"],
        json!({ "path": "src/lib.rs", "content": "pub fn a() {}\n" })
    );
}

#[test]
fn a_sidecar_without_parse_in_memory_requires_disk_and_is_asked_only_once() {
    for (tag, error) in [
        ("unknown", "unknown method: parse_in_memory"),
        ("jsonrpc", "-32601 Method not found"),
    ] {
        let reply = json!({ "id": 1, "ok": false, "error": error }).to_string();
        let (adapter, log) = logging_sidecar(tag, &reply);
        let pid = adapter.child_pid();
        for _ in 0..3 {
            assert_eq!(
                adapter.parse_in_memory("src/lib.rs", "pub fn a() {}\n"),
                Err(InMemoryParseError::RequiresDisk),
                "{error}"
            );
        }
        assert_eq!(logged_requests(&log).len(), 1, "{error}: cached");
        assert_eq!(adapter.child_pid(), pid, "`ok: false` keeps the worker");
    }
}

#[test]
fn a_failed_in_memory_parse_falls_back_to_disk_without_caching() {
    let reply = json!({ "id": 1, "ok": false, "error": "parse exploded" }).to_string();
    let (adapter, log) = logging_sidecar("failed", &reply);
    for _ in 0..2 {
        assert_eq!(
            adapter.parse_in_memory("src/lib.rs", "pub fn a() {}\n"),
            Err(InMemoryParseError::RequiresDisk)
        );
    }
    assert_eq!(
        logged_requests(&log).len(),
        2,
        "a real failure is not mistaken for a missing method"
    );
}

/// Probe deadline of the hostile-sidecar tests (production default: 5 s).
const PROBE_TIMEOUT: Duration = Duration::from_millis(150);

/// A probe that must not hang finishes well within this bound.
const PROMPT: Duration = Duration::from_secs(1);

fn sidecar(script: &str) -> StdioAdapter {
    StdioAdapter::spawn("rust", SoundnessMode::StaticSound, "sh", &["-c", script])
        .expect("spawn the scripted sidecar")
        .with_probe_timeout(PROBE_TIMEOUT)
}

#[expect(
    clippy::disallowed_methods,
    reason = "the regression asserts a wall-clock bound on a probe that used to hang"
)]
fn timed<T>(f: impl FnOnce() -> T) -> (T, Duration) {
    let start = std::time::Instant::now();
    let out = f();
    (out, start.elapsed())
}

/// `kill -0 pid` succeeds while `pid` exists, including as an unreaped zombie.
fn pid_exists(pid: u32) -> bool {
    sace_host::command("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn lazy_sidecar() -> StdioAdapter {
    StdioAdapter::lazy_with_env(
        "python",
        SoundnessMode::DynamicPartial,
        "sh",
        &[
            "-c",
            r#"while IFS= read -r line; do printf '{"id":1,"ok":true,"result":%s}\n' "$$"; done"#,
        ],
        &[],
    )
}

#[test]
fn concurrent_calls_share_one_cold_child() {
    let adapter = lazy_sidecar();
    assert_eq!(adapter.health().status(), StdioHealthState::Sleeping);
    assert_eq!(adapter.child_pid(), None);
    assert_eq!(adapter.last_used_ms(), None);

    let ready = std::sync::Barrier::new(8);
    let replies = std::thread::scope(|scope| {
        let callers: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    ready.wait();
                    adapter.call_raw("echo", json!({}))
                })
            })
            .collect();
        callers
            .into_iter()
            .map(|caller| caller.join().unwrap().unwrap())
            .collect::<Vec<_>>()
    });
    let pid = adapter.child_pid().unwrap();
    assert!(replies.iter().all(|reply| reply == &json!(pid)));
    assert_eq!(adapter.generation(), 0);
    assert_eq!(adapter.health().status(), StdioHealthState::Healthy);
    assert!(adapter.last_used_ms().is_some());
}

#[test]
fn idle_reap_skips_busy_slots_and_allows_the_next_call_to_restart() {
    let adapter = lazy_sidecar();
    let ttl = Duration::from_secs(1);
    assert!(!adapter.reap_idle(ttl));
    adapter.call_raw("echo", json!({})).unwrap();
    let old_pid = adapter.child_pid().unwrap();
    {
        let mut state = adapter.lock_state();
        state.pipe.as_mut().unwrap().last_used -= ttl;
        assert!(!adapter.reap_idle(ttl), "busy slots must be skipped");
    }
    assert!(!adapter.reap_idle(Duration::ZERO));
    assert_eq!(adapter.child_pid(), Some(old_pid));

    assert!(adapter.reap_idle(ttl));
    assert_eq!(adapter.child_pid(), None);
    assert_eq!(adapter.health().status(), StdioHealthState::Sleeping);
    assert!(!pid_exists(old_pid), "idle child was not reaped");

    let reply = adapter.call_raw("echo", json!({})).unwrap();
    assert_eq!(reply, json!(adapter.child_pid().unwrap()));
    assert_eq!(adapter.generation(), 1);
    assert_eq!(adapter.health().status(), StdioHealthState::Healthy);
}

#[test]
fn a_stalled_sidecar_times_out_the_probe_and_is_killed_and_reaped() {
    // `exec`: the stalled process IS the child, which never answers yet keeps stdout open.
    let adapter = sidecar("exec sleep 60");
    let pid = adapter.child_pid().expect("a live child");
    let (files, elapsed) = timed(|| adapter.validation_auxiliary_files());
    assert!(files.is_empty(), "{files:?}");
    assert!(
        elapsed >= PROBE_TIMEOUT,
        "returned before the deadline: {elapsed:?}"
    );
    assert!(elapsed < PROMPT, "the probe hung for {elapsed:?}");
    assert_eq!(
        adapter.child_pid(),
        None,
        "the stalled child must be retired"
    );
    assert_eq!(adapter.health().status(), StdioHealthState::Unavailable);
    assert!(
        !pid_exists(pid),
        "stalled child {pid} was not killed and reaped"
    );
    // The fail-open answer is cached: no second probe (or timeout) on the startup path.
    let (again, elapsed) = timed(|| adapter.validation_auxiliary_files());
    assert!(again.is_empty(), "{again:?}");
    assert!(elapsed < PROBE_TIMEOUT, "re-probed for {elapsed:?}");
    assert_eq!(
        adapter.child_pid(),
        None,
        "the probe must not respawn the staller"
    );
}

#[test]
fn rpc_timeout_env_parses_default_disable_and_override() {
    assert_eq!(
        super::parse_rpc_timeout(None),
        Some(super::DEFAULT_RPC_TIMEOUT)
    );
    assert_eq!(
        super::parse_rpc_timeout(Some(" ")),
        Some(super::DEFAULT_RPC_TIMEOUT)
    );
    assert_eq!(
        super::parse_rpc_timeout(Some("0")),
        None,
        "0 disables the bound"
    );
    assert_eq!(
        super::parse_rpc_timeout(Some("250")),
        Some(Duration::from_millis(250))
    );
    assert_eq!(
        super::parse_rpc_timeout(Some("soon")),
        Some(super::DEFAULT_RPC_TIMEOUT)
    );
    assert_eq!(super::DEFAULT_RPC_TIMEOUT, Duration::from_mins(1));
}

/// #281: a sidecar that hangs on an ordinary (non-probe) RPC used to block its worker slot,
/// and every call queued behind it, forever. The call now fails closed after the RPC
/// deadline, the hung child is killed and reaped, and the next call respawns a live one.
#[test]
fn a_hung_sidecar_rpc_times_out_and_the_next_call_respawns() {
    // Answers every request except `hang`, on which it stops reading and never replies.
    let script = r#"while IFS= read -r line; do
        case "$line" in *'"method":"hang"'*) exec sleep 60;; esac
        printf '{"id":1,"ok":true,"result":%s}\n' "$$"
    done"#;
    let adapter = StdioAdapter::spawn("rust", SoundnessMode::StaticSound, "sh", &["-c", script])
        .expect("spawn the scripted sidecar")
        .with_rpc_timeout(Some(PROBE_TIMEOUT));
    let first = adapter
        .call_raw("echo", json!({}))
        .expect("a live sidecar answers");
    let hung_pid = adapter.child_pid().expect("a live child");
    assert_eq!(first, json!(hung_pid));

    let (reply, elapsed) = timed(|| adapter.call_raw("hang", json!({})));
    let err = reply.expect_err("a hung RPC must fail closed");
    assert!(err.contains("timed out during `hang`"), "{err}");
    assert!(
        elapsed >= PROBE_TIMEOUT,
        "returned before the deadline: {elapsed:?}"
    );
    assert!(elapsed < PROMPT, "the RPC hung for {elapsed:?}");
    assert_eq!(adapter.child_pid(), None, "the hung child must be retired");
    assert!(
        !pid_exists(hung_pid),
        "hung child {hung_pid} was not killed and reaped"
    );

    // The slot is not wedged: the next call respawns a fresh generation and is answered.
    let (next, elapsed) = timed(|| adapter.call_raw("echo", json!({})));
    let pid = adapter.child_pid().expect("respawned");
    assert_eq!(next.expect("the next call is answered"), json!(pid));
    assert_ne!(pid, hung_pid);
    assert!(adapter.generation() >= 1);
    assert!(elapsed < PROMPT, "the next call waited {elapsed:?}");
}

/// #296: whole-repo / build-backed RPCs get the long class; AST and query RPCs the fast one.
#[test]
fn rpc_methods_map_to_their_timeout_class() {
    use super::RpcTimeoutClass;
    for method in [
        "import_repo",
        "import_files",
        "validate_scoped",
        "plan_move_containers",
    ] {
        assert_eq!(
            RpcTimeoutClass::of(method),
            RpcTimeoutClass::Long,
            "{method}"
        );
    }
    for method in [
        "analyze_symbol",
        "project_container",
        "parse_in_memory",
        "parse_symbol",
        "impacted",
        "compute_derived_writes",
        "classify_compat",
        "rename_symbol_body",
        "validation_referenced_paths",
        "some_future_method",
    ] {
        assert_eq!(
            RpcTimeoutClass::of(method),
            RpcTimeoutClass::Fast,
            "{method}"
        );
    }
}

/// #296: the long bound defaults to 10 minutes, honors its own variable (`0` disables it),
/// and an explicit fast bound only ever RAISES it (never shortens long calls).
#[test]
fn long_rpc_timeout_env_parses_default_override_and_fast_fallback() {
    use super::{DEFAULT_LONG_RPC_TIMEOUT, parse_long_rpc_timeout};
    assert_eq!(DEFAULT_LONG_RPC_TIMEOUT, Duration::from_mins(10));
    assert_eq!(
        parse_long_rpc_timeout(None, None),
        Some(DEFAULT_LONG_RPC_TIMEOUT)
    );
    assert_eq!(
        parse_long_rpc_timeout(Some(" "), Some("soon")),
        Some(DEFAULT_LONG_RPC_TIMEOUT)
    );
    assert_eq!(
        parse_long_rpc_timeout(Some("900000"), None),
        Some(Duration::from_mins(15))
    );
    assert_eq!(
        parse_long_rpc_timeout(Some("250"), Some("900000")),
        Some(Duration::from_millis(250)),
        "an explicit long bound wins"
    );
    assert_eq!(parse_long_rpc_timeout(Some("0"), Some("250")), None);
    assert_eq!(
        parse_long_rpc_timeout(None, Some("250")),
        Some(DEFAULT_LONG_RPC_TIMEOUT),
        "a short fast bound never shortens long calls"
    );
    assert_eq!(
        parse_long_rpc_timeout(None, Some("1200000")),
        Some(Duration::from_mins(20)),
        "a larger fast bound raises long calls"
    );
    assert_eq!(
        parse_long_rpc_timeout(None, Some("0")),
        None,
        "an unbounded fast class leaves long calls unbounded too"
    );
    assert_eq!(
        parse_long_rpc_timeout(Some("soon"), Some("0")),
        None,
        "an unparsable long value falls back to the fast one"
    );
}

/// #296: a slow `import_files` (a cold import on a large repo) outlives the fast-RPC bound
/// and still answers, while a fast-class RPC that stalls as long is killed at its bound.
#[test]
fn a_long_rpc_outlives_the_fast_bound_and_a_fast_one_does_not() {
    // Answers every request; `import_files` and `analyze_symbol` first take ~3 fast bounds.
    let script = r#"while IFS= read -r line; do
        case "$line" in *'"method":"import_files"'*|*'"method":"analyze_symbol"'*) sleep 0.45;; esac
        printf '{"id":1,"ok":true,"result":%s}\n' "$$"
    done"#;
    let adapter = StdioAdapter::spawn("rust", SoundnessMode::StaticSound, "sh", &["-c", script])
        .expect("spawn the scripted sidecar")
        .with_rpc_timeout(Some(PROBE_TIMEOUT))
        .with_long_rpc_timeout(Some(Duration::from_secs(5)));
    let pid = adapter.child_pid().expect("a live child");

    let (reply, elapsed) = timed(|| adapter.call_raw("import_files", json!({})));
    assert_eq!(
        reply.expect("a long RPC within its own bound answers"),
        json!(pid)
    );
    assert!(
        elapsed > PROBE_TIMEOUT,
        "the sidecar did not stall: {elapsed:?}"
    );
    assert_eq!(
        adapter.child_pid(),
        Some(pid),
        "the long call kept its worker"
    );

    let (reply, elapsed) = timed(|| adapter.call_raw("analyze_symbol", json!({})));
    let err = reply.expect_err("a fast RPC past its bound fails closed");
    assert!(err.contains("timed out during `analyze_symbol`"), "{err}");
    assert!(elapsed < PROMPT, "the fast RPC hung for {elapsed:?}");
    assert_eq!(adapter.child_pid(), None, "the stalled worker is retired");
}

/// #296: the long class has its own bound: a long RPC past it is killed too.
#[test]
fn a_long_rpc_past_its_own_bound_times_out() {
    let script = r#"while IFS= read -r line; do
        case "$line" in *'"method":"validate_scoped"'*) exec sleep 60;; esac
        printf '{"id":1,"ok":true,"result":%s}\n' "$$"
    done"#;
    let adapter = StdioAdapter::spawn("rust", SoundnessMode::StaticSound, "sh", &["-c", script])
        .expect("spawn the scripted sidecar")
        .with_rpc_timeout(None)
        .with_long_rpc_timeout(Some(PROBE_TIMEOUT));
    let (reply, elapsed) = timed(|| adapter.call_raw("validate_scoped", json!({})));
    let err = reply.expect_err("a stalled long RPC must fail closed");
    assert!(err.contains("timed out during `validate_scoped`"), "{err}");
    assert!(
        elapsed >= PROBE_TIMEOUT,
        "returned before the deadline: {elapsed:?}"
    );
    assert!(elapsed < PROMPT, "the long RPC hung for {elapsed:?}");
}

#[test]
fn a_grandchild_holding_stdout_open_never_hangs_the_probe_or_drop() {
    // The background `sleep` inherits stdout, so the pipe stays open after the child is
    // reaped: the stdout reader must be detached, never joined unboundedly.
    let adapter = sidecar("sleep 3 & exec sleep 60");
    let pid = adapter.child_pid().expect("a live child");
    let (files, elapsed) = timed(move || {
        let files = adapter.validation_auxiliary_files();
        drop(adapter);
        files
    });
    assert!(files.is_empty(), "{files:?}");
    assert!(elapsed < PROMPT, "probe + drop hung for {elapsed:?}");
    assert!(
        !pid_exists(pid),
        "stalled child {pid} was not killed and reaped"
    );
}

#[test]
fn an_exiting_sidecar_fails_the_probe_open_promptly() {
    let adapter = sidecar("exit 1");
    let (files, elapsed) = timed(move || {
        let files = adapter.validation_auxiliary_files();
        drop(adapter);
        files
    });
    assert!(files.is_empty(), "{files:?}");
    assert!(elapsed < PROMPT, "probe + drop hung for {elapsed:?}");
}

#[test]
fn a_healthy_sidecar_answers_the_bounded_probe_and_unbounded_calls() {
    let adapter = sidecar(
        r#"while IFS= read -r line; do printf '%s\n' '{"id":1,"ok":true,"result":["build.rs"]}'; done"#,
    );
    let pid = adapter.child_pid().expect("a live child");
    assert_eq!(
        adapter.validation_auxiliary_files(),
        vec!["build.rs".to_owned()]
    );
    let raw = adapter
        .call_raw("echo", json!({}))
        .expect("an unbounded call");
    assert_eq!(raw, json!(["build.rs"]));
    assert_eq!(adapter.child_pid(), Some(pid));
    assert_eq!(adapter.generation(), 0);
    assert_eq!(adapter.health().status(), StdioHealthState::Healthy);
}

#[test]
fn a_sidecar_without_the_probe_keeps_its_worker() {
    let adapter = sidecar(
        r#"while IFS= read -r line; do printf '%s\n' '{"id":1,"ok":false,"error":"unknown method"}'; done"#,
    );
    let pid = adapter.child_pid().expect("a live child");
    assert!(adapter.validation_auxiliary_files().is_empty());
    assert_eq!(
        adapter.child_pid(),
        Some(pid),
        "an `ok: false` reply is not a stall"
    );
    assert_eq!(adapter.health().status(), StdioHealthState::Healthy);
}

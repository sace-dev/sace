use super::args::{Global, Parsed, UsageError, command_index, parse};
use super::output::{render, render_tx_status, tail};
use super::plan::{Plan, is_file_target, plan, read_input};
use super::progress::{
    await_with_heartbeats, format_heartbeat_line, progress_notification_detail,
    should_emit_heartbeat,
};
use super::session::{
    SessionState, can_retry_after_tx_loss, format_rpc_error, fresh_request_id, session_digest,
    session_key, session_path, split_server, tx_block,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt::Write as _;

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn argv(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_string()).collect()
}

fn parsed(args: &[&str]) -> Result<Parsed, Box<dyn std::error::Error + Send + Sync>> {
    parse(&argv(args))
}

/// Inline content, else `piped body`; a `--file missing` fails like an unreadable file.
fn no_input(
    _: &str,
    inline: Option<&str>,
    file: Option<&str>,
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    if file == Some("missing") {
        return Err("cannot read missing".into());
    }
    Ok(inline.unwrap_or("piped body\n").to_string())
}

fn steps(plan: Plan) -> Result<Vec<Value>, Box<dyn std::error::Error + Send + Sync>> {
    match plan {
        Plan::Steps(steps) => Ok(steps),
        other => Err(format!("expected steps, got {other:?}").into()),
    }
}

fn plan_of(args: &[&str], has_tx: bool) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
    let steps = steps(plan(&parsed(args)?, has_tx, &no_input)?)?;
    Ok(json!(steps))
}

#[test]
fn sgp_parser_splits_passthrough_after_double_dash() -> TestResult {
    let args = parsed(&[
        "test",
        "--impacted-only",
        "--",
        "cargo",
        "test",
        "-p",
        "foo",
        "--",
        "x",
    ])?;
    assert_eq!(args.command, "test");
    assert!(args.flag("impacted-only"));
    assert_eq!(
        args.passthrough,
        Some(argv(&["cargo", "test", "-p", "foo", "--", "x"]))
    );
    // Commands without a passthrough argv take `--` as "the rest is positional".
    let args = parsed(&["grep", "--", "--not-a-flag"])?;
    assert_eq!(args.positional, argv(&["--not-a-flag"]));
    assert_eq!(args.passthrough, None);
    Ok(())
}

#[test]
fn sgp_parser_reads_short_and_inline_values() -> TestResult {
    let args = parsed(&["commit", "-m", "land the slice"])?;
    assert_eq!(args.value("message"), Some("land the slice"));
    assert_eq!(parsed(&["commit", "-mfix"])?.value("message"), Some("fix"));
    assert_eq!(parsed(&["commit", "-m=fix"])?.value("message"), Some("fix"));
    assert_eq!(
        parsed(&["commit", "--message=a=b"])?.value("message"),
        Some("a=b")
    );
    let args = parsed(&["list", "--prefix=crates/", "-n", "5", "--paths-only"])?;
    assert_eq!(args.value("prefix"), Some("crates/"));
    assert_eq!(args.value("limit"), Some("5"));
    assert!(args.flag("paths-only"));
    Ok(())
}

#[test]
fn sgp_parser_takes_dash_leading_values_verbatim() -> TestResult {
    let args = parsed(&["edit", "@s1", "--old", "--flag", "--new", "--other"])?;
    assert_eq!(args.positional, argv(&["@s1"]));
    assert_eq!(args.value("old"), Some("--flag"));
    assert_eq!(args.value("new"), Some("--other"));
    let args = parsed(&["edit", "@s1", "--old", "-x", "--new", "-"])?;
    assert_eq!(args.value("old"), Some("-x"));
    assert_eq!(args.value("new"), Some("-"));
    Ok(())
}

#[test]
fn sgp_parser_accepts_globals_anywhere_and_repeatable_options() -> TestResult {
    let args = parsed(&[
        "--repo",
        "demo",
        "--json",
        "read",
        "a.rs",
        "--target",
        "b.rs",
        "--target=c.rs",
        "--tx",
        "7",
    ])?;
    assert_eq!(args.command, "read");
    assert!(args.flag("json"));
    assert_eq!(args.value("repo"), Some("demo"));
    assert_eq!(args.value("tx"), Some("7"));
    assert_eq!(args.positional, argv(&["a.rs"]));
    assert_eq!(args.values("target"), argv(&["b.rs", "c.rs"]).as_slice());
    assert_eq!(command_index(&argv(&["-r", "feature", "diff"])), Some(2));
    assert_eq!(command_index(&argv(&["--ref=feature", "diff"])), Some(1));
    assert_eq!(command_index(&argv(&["--json"])), None);
    // `run --json` is the inline pipeline, not the raw-output flag.
    let args = parsed(&["run", "--json", "{\"steps\":[]}"])?;
    assert_eq!(args.value("json"), Some("{\"steps\":[]}"));
    assert!(Global::from_parsed(&args)?.json);
    Ok(())
}

#[test]
fn sgp_parser_rejects_unknown_and_malformed_options() {
    for args in [
        &["grep"][..],
        &["grep", "a", "b"],
        &["grep", "x", "--bogus"],
        &["grep", "x", "-z"],
        &["list", "--paths-only=yes"],
        &["edit", "@s1", "--old"],
        &["commit", "-m", "a", "-m", "b"],
        &["frobnicate"],
        &["read", "a", "--repo", "x", "--repo", "y"],
        &["move", "a"],
    ] {
        let error = parse(&argv(args)).err();
        assert!(
            error.as_ref().is_some_and(|error| error.is::<UsageError>()),
            "{args:?}: {error:?}"
        );
    }
}

#[test]
fn sgp_global_options_validate_tx_and_tokens() -> TestResult {
    let global = Global::from_parsed(&parsed(&[
        "diff",
        "--tx",
        "12",
        "--ref",
        "feat",
        "--session",
        "s",
    ])?)?;
    assert_eq!(global.tx, Some(12));
    assert_eq!(global.ref_name.as_deref(), Some("feat"));
    assert_eq!(global.session.as_deref(), Some("s"));
    for args in [
        &["diff", "--tx", "twelve"][..],
        &["diff", "--tx", "1", "--no-tx"],
        &["diff", "--token", "a", "--token-file", "b"],
    ] {
        assert!(Global::from_parsed(&parsed(args)?).is_err(), "{args:?}");
    }
    Ok(())
}

#[test]
fn sgp_session_key_precedence() {
    let env: BTreeMap<&str, &str> = [
        ("SACE_SGP_SESSION", "shell"),
        ("CLAUDE_SESSION_ID", "claude"),
    ]
    .into();
    let lookup = |name: &str| env.get(name).map(|value| (*value).to_string());
    assert_eq!(session_key(Some("flag"), lookup), "flag");
    assert_eq!(session_key(None, lookup), "shell");
    assert_eq!(session_key(Some("  "), lookup), "shell");
    let claude_only = |name: &str| (name == "CLAUDE_SESSION_ID").then(|| "claude".to_string());
    assert_eq!(session_key(None, claude_only), "claude");
    assert_eq!(session_key(None, |_| None), "default");
}

#[test]
fn sgp_session_files_are_keyed_by_hashed_origin_repo_and_key() {
    let digest = session_digest("http://127.0.0.1:8442", "demo", "default");
    assert_eq!(digest.len(), 64);
    assert!(
        digest
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    );
    // The NUL separators keep ("ab", "c") and ("a", "bc") apart.
    assert_ne!(
        session_digest("o", "ab", "c"),
        session_digest("o", "a", "bc")
    );
    assert_ne!(
        digest,
        session_digest("http://127.0.0.1:8442", "demo", "other")
    );
    let path = session_path(std::path::Path::new("/h"), "o", "r", "k");
    assert_eq!(
        path,
        std::path::Path::new("/h/sgp-sessions")
            .join(format!("{}.json", session_digest("o", "r", "k")))
    );
}

#[test]
fn sgp_session_state_persists_atomically_and_privately() -> TestResult {
    let dir = std::env::temp_dir().join(format!("sgp-cli-state-{}", std::process::id()));
    let path = session_path(&dir, "http://h", "demo", "default");
    assert_eq!(SessionState::load(&path), None);
    let mut state = SessionState {
        session_id: Some("sid".into()),
        protocol_version: Some("2025-03-26".into()),
        tx_id: Some(4),
        ref_name: Some("feat".into()),
        repo_id: "demo".into(),
        origin: "http://h".into(),
        session_key: "default".into(),
        updated_at_ms: 0,
    };
    state.save(&path)?;
    assert!(state.updated_at_ms > 0);
    assert_eq!(SessionState::load(&path), Some(state.clone()));
    let saved: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    assert_eq!(saved["tx_id"], 4);
    assert_eq!(saved["repo_id"], "demo");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&path)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let leftovers = std::fs::read_dir(path.parent().ok_or("no parent")?)?
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
        .count();
    assert_eq!(leftovers, 0);
    std::fs::write(&path, b"{not json")?;
    assert_eq!(SessionState::load(&path), None);
    std::fs::remove_dir_all(&dir)?;
    Ok(())
}

#[test]
fn sgp_session_state_tracks_tx_alive() {
    let mut state = SessionState::default();
    let sticky = json!({"tx": {"tx_id": 9, "ref": "feat"}, "steps": []});
    state.absorb(
        &json!({"tx": {}}),
        &json!({"result": {"tx_alive": true, "tx_id": 9}}),
        true,
    );
    assert_eq!(state.tx_id, Some(9));
    // A read with --no-tx says nothing about the sticky transaction.
    state.absorb(
        &json!({"tx": {}}),
        &json!({"result": {"tx_alive": false}}),
        true,
    );
    assert_eq!(state.tx_id, Some(9));
    state.absorb(&sticky, &json!({"result": {"tx_alive": false}}), true);
    assert_eq!(state.tx_id, None);
    assert_eq!(state.ref_name.as_deref(), Some("feat"));
}

#[test]
fn sgp_tx_block_uses_the_sticky_tx_unless_overridden() {
    let state = SessionState {
        tx_id: Some(3),
        ref_name: Some("feat".into()),
        ..SessionState::default()
    };
    let global = Global::default();
    let tx = tx_block(&global, &state, None);
    assert_eq!(tx["tx_id"], 3);
    assert_eq!(tx["ref"], "feat");
    assert_eq!(tx["auto_rebase"], true);
    assert_eq!(tx["auto_abort_on_error"], false);
    let tx = tx_block(
        &Global {
            tx: Some(8),
            ref_name: Some("main".into()),
            ..Global::default()
        },
        &state,
        None,
    );
    assert_eq!(
        (tx["tx_id"].clone(), tx["ref"].clone()),
        (json!(8), json!("main"))
    );
    let tx = tx_block(
        &Global {
            no_tx: true,
            ..Global::default()
        },
        &state,
        None,
    );
    assert!(tx.get("tx_id").is_none());
}

#[test]
fn sgp_input_refuses_an_interactive_terminal() -> TestResult {
    let mut empty: &[u8] = b"";
    let error = read_input("edit", None, None, true, &mut empty)
        .err()
        .ok_or("a terminal must not block")?;
    assert!(error.is::<UsageError>());
    assert!(error.to_string().contains("--file"), "{error}");
    let mut piped: &[u8] = b"fn body() {}\n";
    assert_eq!(
        read_input("edit", None, None, false, &mut piped)?,
        "fn body() {}\n"
    );
    // Inline content wins without touching stdin, even on a terminal.
    assert_eq!(read_input("edit", Some("x"), None, true, &mut empty)?, "x");
    assert!(
        read_input(
            "edit",
            None,
            Some("/nonexistent/sgp-body"),
            true,
            &mut empty
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn sgp_verbs_build_canonical_steps() -> TestResult {
    assert_eq!(
        plan_of(&["grep", "fn main", "--prefix", "src/"], false)?,
        json!([{"op": "grep", "pattern": "fn main", "prefix": "src/"}])
    );
    assert_eq!(
        plan_of(&["search", "Options", "--kind", "struct"], false)?,
        json!([{"op": "search", "query": "Options", "kind": "struct"}])
    );
    assert_eq!(
        plan_of(&["list", "--paths-only", "--limit", "3"], false)?,
        json!([{"op": "list", "paths_only": true, "limit": 3}])
    );
    assert_eq!(
        plan_of(&["read", "src/lib.rs"], false)?,
        json!([{"op": "read", "scope": "file", "target": "src/lib.rs"}])
    );
    assert_eq!(
        plan_of(&["read", "@s1", "src/a.rs::f", "--no-bodies"], false)?,
        json!([{"op": "read", "scope": "symbol", "targets": ["@s1", "src/a.rs::f"], "bodies": false}])
    );
    assert_eq!(
        plan_of(&["edit", "@s2", "--old", "--a", "--new", "--b"], true)?,
        json!([{"op": "edit", "target": "@s2", "old": "--a", "new": "--b"}])
    );
    assert_eq!(
        plan_of(&["edit", "src/a.rs", "--old", "x", "--new", "y"], true)?,
        json!([{"op": "edit", "path": "src/a.rs", "old": "x", "new": "y"}])
    );
    assert_eq!(
        plan_of(&["edit", "@s2"], true)?,
        json!([{"op": "edit", "target": "@s2", "body": "piped body\n"}])
    );
    assert_eq!(
        plan_of(&["write-file", "notes/a.txt", "--overwrite"], true)?,
        json!([{"op": "write_file", "path": "notes/a.txt", "content": "piped body\n", "overwrite": true}])
    );
    assert_eq!(
        plan_of(&["move", "a.rs", "b.rs", "--dry-run"], false)?,
        json!([{"op": "move", "moves": [{"from_path": "a.rs", "to_path": "b.rs"}], "dry_run": true}])
    );
    assert_eq!(
        plan_of(&["diff", "--prefix", "src/"], true)?,
        json!([{"op": "diff", "path": "src/"}])
    );
    assert_eq!(
        plan_of(
            &[
                "diff",
                "origin-main..feat",
                "--seam-signals",
                "--prefix",
                "src/"
            ],
            true
        )?,
        json!([{"op": "diff", "from": "origin-main", "to": "feat", "path_prefix": "src/", "seam_signals": true}])
    );
    assert_eq!(
        plan_of(&["diff", "abc123"], false)?,
        json!([{"op": "diff", "commit_id": "abc123"}])
    );
    assert_eq!(
        plan_of(&["preview"], true)?,
        json!([{"op": "diff"}, {"op": "preview"}])
    );
    assert_eq!(
        plan_of(
            &[
                "test",
                "--impacted-only",
                "--",
                "cargo",
                "test",
                "-p",
                "foo"
            ],
            true
        )?,
        json!([{"op": "test", "command": ["cargo", "test", "-p", "foo"], "impacted_only": true}])
    );
    assert_eq!(
        plan_of(&["test", "--suite", "rust"], false)?,
        json!([{"op": "test", "suite": "rust"}])
    );
    assert_eq!(
        plan_of(&["commit", "-m", "msg"], true)?,
        json!([{"op": "commit", "message": "msg"}])
    );
    assert_eq!(
        plan_of(&["pr", "--stack", "--dry-run", "--title", "T"], false)?,
        json!([{"op": "pr", "stack": true, "dry_run": true, "title": "T"}])
    );
    assert_eq!(plan_of(&["tx", "abort"], true)?, json!([{"op": "abort"}]));
    assert_eq!(plan_of(&["tx", "rebase"], true)?, json!([{"op": "rebase"}]));
    assert_eq!(plan(&parsed(&["tx"])?, false, &no_input)?, Plan::TxStatus);
    assert_eq!(
        plan(
            &parsed(&["run", "--json", "{\"steps\":[{\"op\":\"head\"}]}"])?,
            false,
            &no_input
        )?,
        Plan::Raw(json!({"steps": [{"op": "head"}]}))
    );
    Ok(())
}

#[test]
fn sgp_verbs_reject_incomplete_requests() -> TestResult {
    for (args, has_tx) in [
        (&["commit"][..], false),
        (&["tx", "abort"], false),
        (&["tx", "explode"], true),
        (&["test"], true),
        (&["test", "--suite", "a", "--", "cargo"], true),
        (&["edit", "@s1", "--old", "x"], true),
        (&["edit", "src/a.rs"], true),
        (&["edit", "@s1", "--body", "a", "--file", "b"], true),
        (&["read", "x", "--scope", "galaxy"], false),
        (&["diff", "--seam-signals"], true),
        (&["export-git"], false),
        (&["edit", "@s1", "--file", "missing"], true),
        (&["run", "--json", "[1]"], false),
        (&["run", "--json", "{", "--file", "x"], false),
    ] {
        assert!(plan(&parsed(args)?, has_tx, &no_input).is_err(), "{args:?}");
    }
    Ok(())
}

#[test]
fn sgp_targets_and_servers_are_classified() -> TestResult {
    assert!(is_file_target("crates/a/src/lib.rs"));
    assert!(is_file_target("ctr_crates_a"));
    assert!(!is_file_target("@s12"));
    assert!(!is_file_target("src/lib.rs::main"));
    assert!(!is_file_target("sym_x"));
    assert_eq!(
        split_server("http://127.0.0.1:9/")?,
        ("http://127.0.0.1:9".into(), None)
    );
    assert_eq!(
        split_server("https://sace.example:8443/v1/repos/demo/sgp")?,
        ("https://sace.example:8443".into(), Some("demo".into()))
    );
    for bad in ["ftp://x", "http://x/other", "not a url", "http://x/?q=1"] {
        assert!(split_server(bad).is_err(), "{bad}");
    }
    Ok(())
}

fn reply(steps: &[Value], tx_alive: bool) -> Value {
    let steps: Vec<Value> = steps
        .iter()
        .map(|result| json!({"result": result}))
        .collect();
    let mut result = json!({"steps": steps, "tx_alive": tx_alive});
    if tx_alive {
        result["tx_id"] = json!(5);
    }
    json!({"ok": true, "result": result})
}

#[test]
fn sgp_plain_text_formatters() {
    let grep = reply(
        &[
            json!({"hits": [{"path": "src/a.rs", "handle": "@s1", "name": "parse",
            "lines": [{"file_line": 12, "text": "pub fn parse("}]}]}),
        ],
        false,
    );
    assert_eq!(
        render("grep", &grep, true, false).stdout,
        "src/a.rs:12  @s1  parse  pub fn parse(\n"
    );
    let search = reply(
        &[
            json!({"matches": [{"path": "src/a.rs", "source_line": 4, "handle": "@s2",
            "name": "Options", "contract": "pub struct Options {\n  a: u8,\n}"}]}),
        ],
        false,
    );
    assert_eq!(
        render("search", &search, true, false).stdout,
        "src/a.rs:4  @s2  Options  pub struct Options { a: u8, }\n"
    );
    let callers = reply(
        &[
            json!({"callers": [{"path": "src/b.rs", "source_line": 40, "handle": "@s3",
            "name": "run", "call_site": {"file_line": 42, "text": "Options::parse(args)"}}]}),
        ],
        false,
    );
    assert_eq!(
        render("callers", &callers, true, false).stdout,
        "src/b.rs:42  @s3  run  Options::parse(args)\n"
    );
    let list = reply(
        &[json!({"containers": ["a.rs", {"path": "b.rs", "language": "rust", "member_count": 2}]})],
        false,
    );
    assert_eq!(
        render("list", &list, true, false).stdout,
        "a.rs\nb.rs  rust  2 entries\n"
    );
    let read = reply(
        &[json!({"symbols": [{"path": "src/a.rs", "source_line": 3,
            "symbol": {"handle": "@s1", "display_name": "f", "body": "fn f() {}"}}]})],
        false,
    );
    assert_eq!(
        render("read", &read, true, false).stdout,
        "// src/a.rs:3  @s1  f\nfn f() {}\n"
    );
    let outline = reply(
        &[
            json!({"path": "src/a.rs", "external_imports": ["use std::fmt;"],
            "outline": [{"handle": "@s1", "name": "f", "contract": "fn f();"}]}),
        ],
        false,
    );
    assert_eq!(
        render("read", &outline, true, false).stdout,
        "// src/a.rs\n// Body: sgp read 'src/a.rs::Symbol' | Full source: sgp read 'src/a.rs' --scope file\nuse std::fmt;\n@s1  f  fn f();\n"
    );
    let diff = reply(&[json!({"unified_diff": "--- a\n+++ b\n"})], true);
    assert_eq!(render("diff", &diff, true, false).stdout, "--- a\n+++ b\n");
    let empty = render("diff", &reply(&[json!({})], false), true, false);
    assert_eq!(
        (empty.stdout.as_str(), empty.stderr.as_str()),
        ("", "no changes\n")
    );
    let edit = reply(&[json!({"handle": "@s1"})], true);
    assert_eq!(
        render("edit", &edit, true, false).stdout,
        "@s1\ntx 5 open\n"
    );
    let commit = reply(&[json!({"commit_id": "abc123"})], false);
    assert_eq!(render("commit", &commit, true, false).stdout, "abc123\n");
    let preview = render(
        "preview",
        &reply(
            &[
                json!({"unified_diff": "+x\n"}),
                json!({"would_commit": false,
            "diagnostics": [{"severity": "error", "path": "a.rs", "line": 2, "message": "E0425"}]}),
            ],
            true,
        ),
        true,
        false,
    );
    assert_eq!(preview.stdout, "+x\nwould_commit: false\n");
    assert_eq!(preview.stderr, "error: a.rs:2: E0425\n");
    assert!(!preview.ok);
}

#[test]
fn sgp_test_output_shows_verdict_and_tail() {
    let mut long = String::new();
    for line in 1..=100 {
        let _ = writeln!(long, "line {line}");
    }
    assert_eq!(tail(&long, 2), "line 99\nline 100\n");
    assert_eq!(tail("a\nb", 5), "a\nb");
    let passed = reply(
        &[json!({"passed": true, "commands": [{"argv": ["cargo", "test"], "stdout": long}]})],
        true,
    );
    let rendered = render("test", &passed, true, false);
    assert!(rendered.ok);
    assert!(
        rendered.stdout.starts_with("$ cargo test\nline 61\n"),
        "{}",
        rendered.stdout
    );
    assert!(rendered.stdout.ends_with("line 100\ntest passed\n"));
    let failed = json!({"ok": false, "result": {"tx_alive": true, "tx_id": 5, "error": {
            "code": "test_failed", "op": "test", "reason": "tests failed", "fix_hint": "fix it",
            "detail": {"passed": false, "stderr": "boom\n"}}}});
    let rendered = render("test", &failed, false, false);
    assert!(!rendered.ok);
    assert_eq!(rendered.stdout, "");
    assert_eq!(
        rendered.stderr,
        "boom\ntest failed\nsgp: test failed (test_failed): tests failed\nhint: fix it\n\
             tx 5 is still open (sgp tx abort discards it)\n"
    );
}

#[test]
fn sgp_json_mode_prints_the_raw_reply_and_warnings_go_to_stderr() {
    let body = json!({"ok": true, "result": {"steps": [], "tx_alive": false},
            "warnings": {"shown": ["stale contract a::b"], "overflow_count": 2}});
    let rendered = render("list", &body, true, true);
    assert_eq!(rendered.stdout, format!("{body}\n"));
    assert_eq!(
        rendered.stderr,
        "warning: stale contract a::b\nwarning: 2 more not shown\n"
    );
}

#[test]
fn sgp_tx_status_renders_saved_state() {
    assert_eq!(
        render_tx_status(None, "k"),
        "session k: not started\nno open transaction\n"
    );
    let state = SessionState {
        session_id: Some("sid".into()),
        tx_id: Some(7),
        ref_name: Some("feat".into()),
        repo_id: "demo".into(),
        origin: "http://h".into(),
        ..SessionState::default()
    };
    assert_eq!(
        render_tx_status(Some(&state), "k"),
        "session k: sid on demo (http://h)\ntx 7 open\nref feat\n"
    );
}
#[test]
fn fresh_request_ids_are_distinct_and_safe_integers() {
    let a = fresh_request_id();
    let b = fresh_request_id();
    let c = fresh_request_id();
    assert_ne!(a, b);
    assert_ne!(b, c);
    assert_ne!(a, c);
    let max_safe = (1u64 << 53) - 1;
    assert!((1..=max_safe).contains(&a));
    assert!((1..=max_safe).contains(&b));
    assert!((1..=max_safe).contains(&c));
}

#[test]
fn export_git_branch_overrides_ref_without_mutating_sticky_ref() {
    let global = Global::default();
    let mut state = SessionState {
        ref_name: Some("main".into()),
        ..SessionState::default()
    };
    let tx = tx_block(&global, &state, Some("release-1.0"));
    assert_eq!(tx["ref"], "release-1.0");
    let payload = json!({"tx": tx, "steps": []});
    let body = json!({"ok": true, "result": {"tx_alive": false}});
    state.absorb(&payload, &body, false);
    assert_eq!(state.ref_name.as_deref(), Some("main"));
}

#[test]
fn stale_session_retry_policy_blocks_tx_dependent_commands() -> TestResult {
    let parse_one = |argv: &[&str]| -> super::Result<Parsed> {
        let owned: Vec<String> = argv.iter().map(|s| (*s).to_string()).collect();
        parse(&owned)
    };
    assert!(can_retry_after_tx_loss(&parse_one(&["list"])?));
    assert!(can_retry_after_tx_loss(&parse_one(&[
        "read",
        "src/lib.rs"
    ])?));
    assert!(!can_retry_after_tx_loss(&parse_one(&["read", "@s1"])?));
    assert!(can_retry_after_tx_loss(&parse_one(&[
        "diff",
        "main..feat"
    ])?));
    assert!(!can_retry_after_tx_loss(&parse_one(&["diff"])?));
    assert!(!can_retry_after_tx_loss(&parse_one(&[
        "diff", "--prefix", "src/"
    ])?));
    assert!(!can_retry_after_tx_loss(&parse_one(&[
        "commit", "-m", "msg"
    ])?));
    assert!(!can_retry_after_tx_loss(&parse_one(&[
        "test", "--", "true"
    ])?));
    assert!(!can_retry_after_tx_loss(&parse_one(&["tx", "rebase"])?));
    assert!(!can_retry_after_tx_loss(&parse_one(&["preview"])?));
    Ok(())
}

#[test]
fn transient_rpc_backpressure_error_reports_retry_after_ms_and_keeps_tx() {
    let budget_err = json!({
        "code": -32004,
        "message": "heavy lane memory budget exhausted",
        "data": {
            "reason": "budget_full",
            "retry_after_secs": 3,
            "http_status": 429,
            "tx_id": 17,
            "tx_alive": true,
        }
    });
    let formatted = format_rpc_error(&budget_err, Some(17));
    assert!(formatted.contains("retry_after_ms=3000"), "{formatted}");
    assert!(formatted.contains("tx 17 is still open"), "{formatted}");

    let busy_err = json!({"message": "SQLITE_BUSY: database is locked"});
    let busy_formatted = format_rpc_error(&busy_err, Some(17));
    assert!(
        busy_formatted.contains("retry_after_ms=1000"),
        "{busy_formatted}"
    );
    assert!(
        busy_formatted.contains("tx 17 is still open"),
        "{busy_formatted}"
    );

    let non_transient = json!({"message": "unknown symbol"});
    assert_eq!(format_rpc_error(&non_transient, Some(17)), "unknown symbol");
}

#[test]
fn render_error_surfaces_retry_after_ms_and_open_tx_on_backpressure() {
    let body = json!({
        "ok": false,
        "result": {
            "tx_id": 42,
            "tx_alive": true,
            "error": {
                "op": "commit",
                "code": "budget_full",
                "reason": "transient backpressure (budget_full): budget full; staged transaction kept alive, retry after 2000ms",
                "retryable": true,
                "retry_after_ms": 2_000,
                "fix_hint": "Wait retry_after_ms and retry.",
            }
        }
    });
    let rendered = render("commit", &body, false, false);
    assert!(!rendered.ok);
    assert!(rendered.stdout.is_empty(), "stdout must stay clean");
    assert!(
        rendered.stderr.contains("retry_after_ms=2000"),
        "{}",
        rendered.stderr
    );
    assert!(
        rendered.stderr.contains("tx 42 is still open"),
        "{}",
        rendered.stderr
    );
}

#[test]
fn validate_flag_plans_for_edit_write_file_and_run() {
    let no_input =
        |_: &str, inline: Option<&str>, _: Option<&str>| Ok(inline.unwrap_or("body").to_string());
    let edit_parsed = parse(&[
        "edit".into(),
        "@s1".into(),
        "--old".into(),
        "a".into(),
        "--new".into(),
        "b".into(),
        "--validate".into(),
    ])
    .unwrap();
    assert_eq!(
        plan(&edit_parsed, true, &no_input).unwrap(),
        Plan::Steps(vec![json!({
            "op": "edit",
            "target": "@s1",
            "old": "a",
            "new": "b",
            "validate": true
        })])
    );

    let wf_parsed = parse(&[
        "write-file".into(),
        "src/a.rs".into(),
        "--overwrite".into(),
        "--validate".into(),
    ])
    .unwrap();
    assert_eq!(
        plan(&wf_parsed, true, &no_input).unwrap(),
        Plan::Steps(vec![json!({
            "op": "write_file",
            "path": "src/a.rs",
            "content": "body",
            "overwrite": true,
            "validate": true
        })])
    );

    let run_parsed = parse(&[
        "run".into(),
        "--json".into(),
        "{\"steps\":[{\"op\":\"head\"}]}".into(),
        "--validate".into(),
    ])
    .unwrap();
    assert_eq!(
        plan(&run_parsed, false, &no_input).unwrap(),
        Plan::Raw(json!({
            "steps": [{"op": "head"}],
            "validate": true
        }))
    );
}

#[test]
fn heartbeat_formatting_scope_and_json_stdout_purity() {
    assert!(should_emit_heartbeat("test"));
    assert!(should_emit_heartbeat("preview"));
    assert!(should_emit_heartbeat("commit"));
    assert!(should_emit_heartbeat("run"));
    assert!(!should_emit_heartbeat("read"));
    assert!(!should_emit_heartbeat("grep"));
    assert!(!should_emit_heartbeat("edit"));

    assert_eq!(
        format_heartbeat_line("test", std::time::Duration::from_secs(16), None),
        "sgp: still waiting on test (16s elapsed)..."
    );
    assert_eq!(
        format_heartbeat_line(
            "test",
            std::time::Duration::from_secs(14),
            Some("run_tests running (14s)")
        ),
        "sgp: still waiting on test (14s elapsed): run_tests running (14s)"
    );

    let note = json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": {"progressToken": "tok", "progress": 2, "message": "compiling\nsace-server"}
    });
    assert_eq!(
        progress_notification_detail(&note).as_deref(),
        Some("compiling sace-server")
    );
    let numeric = json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": {"progressToken": "tok", "progress": 3, "total": 10}
    });
    assert_eq!(
        progress_notification_detail(&numeric).as_deref(),
        Some("progress 3/10")
    );
    let non_progress = json!({"jsonrpc": "2.0", "method": "notifications/message"});
    assert!(progress_notification_detail(&non_progress).is_none());

    // --json stdout must stay strictly valid JSON with no heartbeat noise.
    let body = reply(&[json!({"passed": true, "stdout": "ok\n"})], false);
    let rendered = render("test", &body, true, true);
    assert!(rendered.ok);
    let parsed_stdout: Value = serde_json::from_str(&rendered.stdout).unwrap();
    assert_eq!(parsed_stdout, body);
    assert!(!rendered.stdout.contains("still waiting"));
}

#[tokio::test]
async fn heartbeats_emit_for_slow_calls_and_stay_silent_for_fast_calls() {
    let (_tx_fast, rx_fast) = tokio::sync::mpsc::unbounded_channel();
    let mut fast_lines = Vec::new();
    let fast_val = await_with_heartbeats(
        async {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            42_u64
        },
        rx_fast,
        "commit",
        std::time::Duration::from_millis(200),
        std::time::Duration::from_millis(200),
        |line| fast_lines.push(line),
    )
    .await;
    assert_eq!(fast_val, 42);
    assert!(fast_lines.is_empty(), "fast call should emit no heartbeats");

    let (tx_slow, rx_slow) = tokio::sync::mpsc::unbounded_channel();
    let mut slow_lines = Vec::new();
    let slow_val = await_with_heartbeats(
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(45)).await;
            let _ = tx_slow.send(json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {"progress": 1, "message": "cargo nextest running"}
            }));
            tokio::time::sleep(std::time::Duration::from_millis(65)).await;
            "done"
        },
        rx_slow,
        "test",
        std::time::Duration::from_millis(25),
        std::time::Duration::from_millis(35),
        |line| slow_lines.push(line),
    )
    .await;
    assert_eq!(slow_val, "done");
    assert!(
        slow_lines.len() >= 2,
        "expected periodic heartbeats, got: {slow_lines:?}"
    );
    assert!(
        slow_lines[0].starts_with("sgp: still waiting on test ("),
        "{slow_lines:?}"
    );
    assert!(
        slow_lines
            .iter()
            .any(|line| line.contains("cargo nextest running")),
        "expected server progress notification in heartbeats: {slow_lines:?}"
    );
}

#[test]
fn sgp_rename_and_split_parse_plan_and_usage() -> TestResult {
    // Help text advertises both commands under the right sections.
    assert!(super::args::USAGE.contains("split <file>"));
    assert!(super::args::USAGE.contains("rename <target> <new-name> [--metadata-only]"));

    // Parsing + planning: rename (default updates references) and --metadata-only.
    assert_eq!(
        plan_of(&["rename", "src/lib.rs::old_fn", "new_fn"], false)?,
        json!([{
            "op": "rename",
            "target": "src/lib.rs::old_fn",
            "new_name": "new_fn",
            "update_references": true
        }])
    );
    assert_eq!(
        plan_of(&["rename", "@s1", "new_fn", "--metadata-only"], true)?,
        json!([{
            "op": "rename",
            "target": "@s1",
            "new_name": "new_fn",
            "update_references": false
        }])
    );
    assert_eq!(
        plan_of(&["rename", "@s1", "new_fn", "--validate"], true)?,
        json!([{
            "op": "rename",
            "target": "@s1",
            "new_name": "new_fn",
            "update_references": true,
            "validate": true
        }])
    );

    // Parsing + planning: split <file>.
    assert_eq!(
        plan_of(&["split", "crates/sace-engine/src/commit.rs"], false)?,
        json!([{
            "op": "split",
            "target": "crates/sace-engine/src/commit.rs"
        }])
    );

    // Arity validation: reject missing or extra positional args.
    for bad in [
        &["rename"][..],
        &["rename", "@s1"],
        &["rename", "@s1", "a", "b"],
        &["split"],
        &["split", "a.rs", "b.rs"],
    ] {
        let error = parse(&argv(bad)).err();
        assert!(
            error.as_ref().is_some_and(|e| e.is::<UsageError>()),
            "{bad:?}: {error:?}"
        );
    }

    // Retry policy: `split` is read-only (safe to retry on expired tx), `rename` is not.
    assert!(can_retry_after_tx_loss(&parsed(&["split", "src/lib.rs"])?));
    assert!(!can_retry_after_tx_loss(&parsed(&[
        "rename",
        "src/lib.rs::a",
        "b"
    ])?));
    Ok(())
}

#[test]
fn sgp_rename_and_split_render_human_readable_output() {
    let rename_body = reply(
        &[json!({
            "staged": true,
            "renamed_symbol": "sym_old",
            "old_name": "old_fn",
            "new_name": "new_fn",
            "update_references": true,
            "definition_occurrences": 2,
            "updated_callers": [
                { "symbol_id": "sym_c1", "name": "caller_one", "container_id": "ctr_b", "occurrences": 3 }
            ],
            "unchanged_callers": [
                { "symbol_id": "sym_c2", "name": "aliased_caller", "reason": "aliased import" }
            ],
            "updated_imports": [
                { "container_id": "ctr_b", "path": "src/b.rs", "external_imports": ["use crate::a::new_fn;"] }
            ],
            "advisory_diagnostics": [
                { "severity": "warning", "path": "src/b.rs", "line": 10, "message": "unused import" }
            ]
        })],
        true,
    );
    let rendered = render("rename", &rename_body, true, false);
    assert!(rendered.ok);
    assert_eq!(
        rendered.stdout,
        concat!(
            "renamed old_fn -> new_fn\n",
            "  definition: 2 occurrence(s)\n",
            "  updated callers (1):\n",
            "    caller_one (3 occurrence(s))\n",
            "  updated imports (1):\n",
            "    src/b.rs\n",
            "  unchanged callers (1):\n",
            "    aliased_caller: aliased import\n",
            "tx 5 open\n",
        )
    );
    assert_eq!(rendered.stderr, "warning: src/b.rs:10: unused import\n");

    let meta_only = reply(
        &[json!({
            "staged": true,
            "renamed_symbol": "sym_old",
            "old_name": "old_fn",
            "new_name": "new_fn",
            "update_references": false,
            "advisory_diagnostics": []
        })],
        true,
    );
    let rendered_meta = render("rename", &meta_only, true, false);
    assert!(rendered_meta.ok);
    assert_eq!(
        rendered_meta.stdout,
        "renamed old_fn -> new_fn (metadata-only)\ntx 5 open\n"
    );

    let split_body = reply(
        &[json!({
            "container_id": "ctr_big",
            "path": "src/big.rs",
            "total_lines": 180,
            "test_cluster": {
                "suggested_name": "tests",
                "line_count": 40,
                "symbol_ids": ["sym_t1"],
                "symbols": ["test_parse"],
                "internal_edges": 0,
                "external_callers": []
            },
            "clusters": [
                {
                    "suggested_name": "parse",
                    "line_count": 90,
                    "symbol_ids": ["sym_p1", "sym_p2"],
                    "symbols": ["parse", "parse_helper"],
                    "internal_edges": 1,
                    "external_callers": ["sym_main"]
                },
                {
                    "suggested_name": "render",
                    "line_count": 50,
                    "symbol_ids": ["sym_r1"],
                    "symbols": ["render"],
                    "internal_edges": 0,
                    "external_callers": []
                }
            ],
            "cross_cluster_exports": [
                {
                    "symbol_id": "sym_p1",
                    "name": "parse",
                    "from_cluster": "parse",
                    "referenced_by_clusters": ["tests"]
                }
            ]
        })],
        false,
    );
    let rendered_split = render("split", &split_body, true, false);
    assert!(rendered_split.ok);
    assert_eq!(
        rendered_split.stdout,
        concat!(
            "src/big.rs (180 lines)\n",
            "tests (40 lines, 1 symbols): test_parse\n",
            "clusters (2):\n",
            "  parse (90 lines, 2 symbols, 1 internal edges, 1 external callers): parse, parse_helper\n",
            "  render (50 lines, 1 symbols, 0 internal edges, 0 external callers): render\n",
            "cross-cluster visibility boundaries (1):\n",
            "  parse (from parse -> referenced by tests)\n",
        )
    );
}

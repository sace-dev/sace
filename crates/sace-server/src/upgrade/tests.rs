use super::*;

#[test]
fn utc_stamp_formats_unix_milliseconds() {
    assert_eq!(utc_stamp(0), "19700101T000000Z");
    assert_eq!(utc_stamp(1_764_617_400_000), "20251201T193000Z");
    assert_eq!(utc_stamp(951_782_400_000), "20000229T000000Z", "leap day");
}

#[test]
fn proxy_command_lines_are_recognised_with_quoted_windows_paths() {
    assert!(is_proxy_command(
        r#""C:\Users\me\.sace\bin\sace-server.exe" proxy --url http://127.0.0.1:8443/v1/repos/r/sgp"#
    ));
    assert!(is_proxy_command(
        "/home/me/.sace/bin/sace-server proxy --url x"
    ));
    assert!(!is_proxy_command(
        "/home/me/.sace/bin/sace-server serve --bind x"
    ));
    assert!(!is_proxy_command("node proxy.js"));
}

#[test]
fn unified_cli_and_standalone_server_proxy_commands_are_recognised() {
    assert!(is_proxy_command(
        r#""C:\Program Files\sace\SACE.EXE" server proxy --auto-repo"#
    ));
    assert!(is_proxy_command("/usr/local/bin/sace server proxy --url x"));
    assert!(is_proxy_command("sace server proxy --url x"));
    assert!(is_proxy_command("/opt/sace-server server proxy --url x"));
    assert!(!is_proxy_command(
        "/usr/local/bin/sace server serve --data-dir d"
    ));
    assert!(!is_proxy_command("/usr/local/bin/sace up ."));
    assert!(!is_proxy_command("/usr/bin/saced server proxy"));
}

#[test]
fn help_output_identifies_the_sace_server_and_unified_sace_clis() {
    assert_eq!(usage_kind("sace-server <command> [options]\n"), Some(false));
    assert_eq!(
        usage_kind("sace <command> [options]\n\n  up ..."),
        Some(true)
    );
    assert_eq!(usage_kind("usage: git <command>"), None);
}

#[test]
fn supervised_servers_stop_through_their_supervisor_or_are_refused() {
    use crate::service::SACE_SERVICE;
    let cmd = Restart::Command(vec!["systemctl".into()]);
    let stop = vec!["systemctl".to_string(), "stop".to_string()];
    assert_eq!(
        control_for(None, &Restart::Recorded, None),
        Ok(Control::Direct)
    );
    assert_eq!(control_for(None, &cmd, None), Ok(Control::Direct));
    assert_eq!(
        control_for(None, &Restart::Recorded, Some(SACE_SERVICE)),
        Ok(Control::Service)
    );
    assert!(control_for(None, &cmd, Some(SACE_SERVICE)).is_err());
    let refused = control_for(None, &Restart::Recorded, Some("systemd")).unwrap_err();
    assert!(refused.contains("--stop-command"), "{refused}");
    assert!(control_for(None, &cmd, Some("launchd")).is_err());
    assert_eq!(
        control_for(Some(&stop), &cmd, Some("systemd")),
        Ok(Control::Commands(stop.clone()))
    );
    assert!(control_for(Some(&stop), &Restart::Recorded, None).is_err());
}

#[test]
fn windows_restart_request_is_ascii_json() {
    let path = "C:\\Users\\Zo\u{eb}\\\u{1f600}";
    let json = ascii_json(&json!({ "cwd": path }));
    assert!(json.is_ascii(), "{json}");
    let back: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(back["cwd"], path);
}

#[test]
fn windows_restart_line_quotes_paths_with_spaces_and_refuses_embedded_quotes() {
    let line = windows_command_line(
        Path::new(r"C:\Program Files\sace\sace-server.exe"),
        &[
            "serve".into(),
            "--data-dir".into(),
            r"C:\Users\me\.sace\data".into(),
        ],
        Path::new(r"C:\Users\me\.sace\data\serve-upgrade.log"),
    )
    .unwrap();
    assert_eq!(
        line,
        r#"cmd.exe /d /s /c ""C:\Program Files\sace\sace-server.exe" "serve" "--data-dir" "C:\Users\me\.sace\data" >> "C:\Users\me\.sace\data\serve-upgrade.log" 2>&1""#
    );
    for bad in ["a\"b", "100%", "%PATH%", "a\rb", "a\nb", "a\0b"] {
        assert!(
            windows_command_line(Path::new("x.exe"), &[bad.into()], Path::new("l")).is_err(),
            "{bad:?} must be refused"
        );
    }
    assert!(
        windows_command_line(Path::new("x.exe"), &[], Path::new(r"C:\100%\l")).is_err(),
        "the log path is checked too"
    );
    let line = windows_command_line(
        Path::new("x.exe"),
        &[r"C:\data dir\".into(), r"a\b".into()],
        Path::new("l"),
    )
    .unwrap();
    assert_eq!(
        line, r#"cmd.exe /d /s /c ""x.exe" "C:\data dir\\" "a\b" >> "l" 2>&1""#,
        "a trailing backslash is doubled so it cannot escape the closing quote"
    );
}

#[test]
fn ps_elapsed_times_parse_to_seconds() {
    assert_eq!(parse_etime("05:03"), Some(303));
    assert_eq!(parse_etime("02:05:03"), Some(7503));
    assert_eq!(parse_etime("1-00:00:01"), Some(86_401));
    assert_eq!(parse_etime("x"), None);
}

#[test]
fn ps_rows_keep_install_paths_with_spaces_and_skip_headers() {
    assert_eq!(
        split_ps_row(
            "  4242    01:02 /Users/A B/.sace/bin/sace-server proxy --url x",
            true
        ),
        Some((
            4242,
            "01:02",
            "/Users/A B/.sace/bin/sace-server proxy --url x"
        ))
    );
    assert_eq!(split_ps_row("  PID ELAPSED COMMAND", true), None);
    assert_eq!(split_ps_row("", true), None);
    // BusyBox `ps -o pid,args` (no `etime` column there).
    assert_eq!(
        split_ps_row("    7 /Users/A B/sace-server proxy", false),
        Some((7, "", "/Users/A B/sace-server proxy"))
    );
    assert_eq!(split_ps_row("PID   COMMAND", false), None);
    let installed = |path: &Path| path == Path::new("/Users/A B/.sace/bin/sace-server");
    let (program, command) =
        ps_program("/Users/A B/.sace/bin/sace-server proxy --url x", installed);
    assert_eq!(program.as_deref(), Some("/Users/A B/.sace/bin/sace-server"));
    assert_eq!(
        command,
        "\"/Users/A B/.sace/bin/sace-server\" proxy --url x"
    );
    assert!(is_proxy_command(&command));
    let (program, command) = ps_program("/usr/local/bin/sace server proxy", |_: &Path| false);
    assert_eq!(program.as_deref(), Some("/usr/local/bin/sace"));
    assert_eq!(command, "/usr/local/bin/sace server proxy");
    assert_eq!(
        ps_program("sace-server proxy", installed),
        (None, "sace-server proxy".to_string())
    );
}

#[test]
fn serve_state_round_trips_and_only_its_own_pid_clears_it() {
    let dir = std::env::temp_dir().join(format!("sace-upgrade-state-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let state = ServeState {
        pid: 42,
        exe: PathBuf::from("/bin/sace-server"),
        exe_sha256: "ab".into(),
        args: vec!["serve".into()],
        cwd: dir.clone(),
        bind: "127.0.0.1:1".into(),
        version: "0.1.0".into(),
        stop_file: Some(dir.join(SERVE_STOP_FILE)),
        supervisor: None,
        env: BTreeMap::from([("SACE_TOOL_PROFILE".into(), "full".into())]),
    };
    write_serve_state(&dir, &state).unwrap();
    assert_eq!(read_serve_state(&dir), Some(state));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(dir.join(SERVE_STATE_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "serve.json holds the environment");
    }
    // A record written before the stop file and environment were recorded still reads.
    let old: ServeState = serde_json::from_str(
        r#"{"pid":7,"exe":"x","exe_sha256":"s","args":[],"cwd":".","bind":"b","version":"v"}"#,
    )
    .unwrap();
    assert!(old.stop_file.is_none() && old.env.is_empty());
    clear_serve_state(&dir, 43);
    assert!(
        read_serve_state(&dir).is_some(),
        "another pid never clears it"
    );
    clear_serve_state(&dir, 42);
    assert!(read_serve_state(&dir).is_none());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_stale_serve_stop_is_cleared_at_startup_and_a_new_request_is_seen() {
    let dir = std::env::temp_dir().join(format!("sace-upgrade-stop-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let stop = dir.join(SERVE_STOP_FILE);
    fs::write(&stop, "stop").unwrap();
    // `$SACE_MANAGED_STOP` would win; the test environment normally has none.
    if std::env::var_os("SACE_MANAGED_STOP").is_none() {
        assert_eq!(serve_stop_file(&dir), stop);
        assert!(
            !stop.exists(),
            "a stale request never stops the next server"
        );
    }
    request_stop(&stop).unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(5), wait_for_stop_file(&stop))
                .await
                .expect("the stop request is seen");
        });
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn backup_covers_repo_databases_and_admin_files_only() {
    let dir = std::env::temp_dir().join(format!("sace-upgrade-backup-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("adapters")).unwrap();
    for name in [
        "r.sace.db",
        "r.sace.db-wal",
        "r.sace.db-journal",
        "registry.json",
        "tokens.json",
        "session.key",
        "serve.json",
        "notes.txt",
    ] {
        fs::write(dir.join(name), name).unwrap();
    }
    let names: Vec<String> = backup_files(&dir)
        .unwrap()
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        [
            "r.sace.db",
            "r.sace.db-journal",
            "r.sace.db-wal",
            "registry.json",
            "session.key",
            "tokens.json"
        ]
    );
}

/// Scripted host: records every call, fails the steps named in `fail`.
#[derive(Default)]
struct FakeHost {
    calls: Vec<String>,
    fail: Vec<&'static str>,
    smoke_fails: bool,
    unhealthy: bool,
}

impl FakeHost {
    fn step(&mut self, name: &'static str) -> Result<String, String> {
        self.calls.push(name.to_string());
        if self.fail.contains(&name) {
            Err(format!("{name} failed"))
        } else {
            Ok(name.to_string())
        }
    }
}

impl UpgradeHost for FakeHost {
    fn preflight(&mut self) -> Result<String, String> {
        self.step("preflight")
    }
    async fn healthy_before(&mut self) -> Result<String, String> {
        self.calls.push("health".into());
        if self.unhealthy {
            Err("down".into())
        } else {
            Ok("up".into())
        }
    }
    fn stop_old(&mut self) -> Result<String, String> {
        self.step("stop_old")
    }
    fn backup(&mut self) -> Result<PathBuf, String> {
        self.step("backup").map(PathBuf::from)
    }
    fn swap(&mut self) -> Result<PathBuf, String> {
        self.step("swap").map(PathBuf::from)
    }
    fn start(&mut self) -> Result<String, String> {
        self.step("start")
    }
    async fn wait_started(&mut self, new: bool) -> Result<String, String> {
        self.step(if new { "wait_new" } else { "wait_old" })
    }
    async fn smoke(&mut self) -> Vec<Check> {
        self.calls.push("smoke".into());
        let status = if self.smoke_fails {
            CheckStatus::Fail
        } else {
            CheckStatus::Ok
        };
        vec![Check {
            name: "sgp",
            status,
            detail: String::new(),
            hint: None,
        }]
    }
    fn stop_new(&mut self) -> Result<String, String> {
        self.step("stop_new")
    }
    fn restore_binary(&mut self) -> Result<String, String> {
        self.step("restore_binary")
    }
    fn restore_backup(&mut self) -> Result<String, String> {
        self.step("restore_backup")
    }
    fn stale_proxies(&mut self, _stop: bool) -> Vec<ProxyProcess> {
        self.calls.push("proxies".into());
        Vec::new()
    }
}

fn run(host: &mut FakeHost, force: bool) -> UpgradeReport {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(orchestrate(host, force, false))
}

const ROLLBACK: [&str; 6] = [
    "stop_new",
    "restore_binary",
    "restore_backup",
    "start",
    "wait_old",
    "smoke",
];

#[test]
fn successful_upgrade_runs_every_step_in_order() {
    let mut host = FakeHost::default();
    let report = run(&mut host, false);
    assert!(report.upgraded && !report.rolled_back);
    assert_eq!(
        host.calls,
        [
            "preflight",
            "health",
            "stop_old",
            "backup",
            "swap",
            "start",
            "wait_new",
            "smoke",
            "proxies"
        ]
    );
}

#[test]
fn a_new_server_that_never_comes_up_restores_the_old_binary_and_data() {
    let mut host = FakeHost {
        fail: vec!["wait_new"],
        ..FakeHost::default()
    };
    let report = run(&mut host, false);
    assert!(!report.upgraded);
    assert!(report.rolled_back);
    let tail: Vec<&str> = host.calls.iter().skip(7).map(String::as_str).collect();
    assert_eq!(tail, ROLLBACK);
}

#[test]
fn a_failed_smoke_test_rolls_back() {
    let mut host = FakeHost {
        smoke_fails: true,
        ..FakeHost::default()
    };
    let report = run(&mut host, false);
    assert!(!report.upgraded && report.rolled_back);
    assert!(host.calls.contains(&"restore_backup".to_string()));
    assert_eq!(report.steps.iter().filter(|s| s.step == "smoke").count(), 1);
}

#[test]
fn nothing_changes_when_preflight_or_the_health_gate_fails() {
    let mut host = FakeHost {
        fail: vec!["preflight"],
        ..FakeHost::default()
    };
    assert!(!run(&mut host, false).upgraded);
    assert_eq!(host.calls, ["preflight"]);

    let mut host = FakeHost {
        unhealthy: true,
        ..FakeHost::default()
    };
    let report = run(&mut host, false);
    assert!(!report.upgraded && !report.rolled_back);
    assert_eq!(host.calls, ["preflight", "health"]);
    assert!(report.steps[1].detail.contains("--force"));

    let mut forced = FakeHost {
        unhealthy: true,
        ..FakeHost::default()
    };
    assert!(
        run(&mut forced, true).upgraded,
        "--force upgrades a dead server"
    );
}

#[test]
fn a_new_server_that_cannot_be_stopped_leaves_the_binary_and_data_untouched() {
    let mut host = FakeHost {
        fail: vec!["wait_new", "stop_new"],
        ..FakeHost::default()
    };
    let report = run(&mut host, false);
    assert!(!report.upgraded && !report.rolled_back);
    assert_eq!(host.calls.last().map(String::as_str), Some("stop_new"));
    assert!(!host.calls.contains(&"restore_backup".to_string()));
    assert!(!host.calls.contains(&"restore_binary".to_string()));
    let last = report.steps.last().unwrap();
    assert_eq!(last.status, CheckStatus::Fail);
    assert!(
        last.detail.contains("may still be running"),
        "{}",
        last.detail
    );
}

#[test]
fn rolled_back_is_reported_only_when_the_old_server_answers_again() {
    let mut host = FakeHost {
        fail: vec!["wait_new", "wait_old"],
        ..FakeHost::default()
    };
    let report = run(&mut host, false);
    assert!(!report.upgraded);
    assert!(!report.rolled_back, "the old server never came back");
    assert!(host.calls.contains(&"restore_backup".to_string()));

    let mut host = FakeHost {
        fail: vec!["wait_new", "restore_binary"],
        ..FakeHost::default()
    };
    assert!(!run(&mut host, false).rolled_back);
    assert!(!host.calls.contains(&"wait_old".to_string()));
}

#[test]
fn a_failed_backup_restarts_the_untouched_old_server_without_swapping() {
    let mut host = FakeHost {
        fail: vec!["backup"],
        ..FakeHost::default()
    };
    let report = run(&mut host, false);
    assert!(!report.upgraded && !report.rolled_back);
    assert_eq!(
        host.calls,
        [
            "preflight",
            "health",
            "stop_old",
            "backup",
            "start",
            "wait_old"
        ]
    );
}

#[test]
fn server_lock_round_trips_detects_liveness_and_only_its_own_pid_clears_it() {
    let dir = std::env::temp_dir().join(format!("sace-server-lock-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let live_pid = std::process::id();
    let lock = ServerLock {
        pid: live_pid,
        bind: "127.0.0.1:8442".into(),
        scheme: "http".into(),
        data_dir: dir.clone(),
        started_at_ms: Some(1234),
        version: Some("0.1.0".into()),
    };
    write_server_lock(&dir, &lock).unwrap();
    assert_eq!(read_server_lock(&dir), Some(lock.clone()));
    assert_eq!(active_server_lock(&dir), Some(lock));

    clear_server_lock(&dir, live_pid.saturating_add(1));
    assert!(
        read_server_lock(&dir).is_some(),
        "another pid never clears server.lock.json"
    );
    clear_server_lock(&dir, live_pid);
    assert!(read_server_lock(&dir).is_none());

    // Stale lock (pid 0) is treated as inactive and replaced by ServerLockGuard::acquire.
    let dead = ServerLock {
        pid: 0,
        bind: "127.0.0.1:8442".into(),
        scheme: "http".into(),
        data_dir: dir.clone(),
        started_at_ms: None,
        version: None,
    };
    write_server_lock(&dir, &dead).unwrap();
    assert!(active_server_lock(&dir).is_none());

    let guard = ServerLockGuard::acquire(&dir, "127.0.0.1:0", "http").unwrap();
    guard.update("127.0.0.1:8442", "https").unwrap();
    let active = active_server_lock(&dir).expect("guard must write active lock");
    assert_eq!(active.pid, live_pid);
    assert_eq!(active.bind, "127.0.0.1:8442");
    assert_eq!(active.scheme, "https");
    drop(guard);
    assert!(
        read_server_lock(&dir).is_none(),
        "drop must clear server.lock.json"
    );

    let _ = fs::remove_dir_all(&dir);
}

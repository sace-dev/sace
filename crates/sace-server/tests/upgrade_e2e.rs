//! `sace-server upgrade` (#140) with real processes: an installed copy of the binary serves a
//! data dir while a proxy runs from it, and the upgrade runs FROM that same installed copy, so on
//! Windows every step works against executables that are running (and therefore locked).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "integration test helper"
)]

use sace_server::{auth, registry, upgrade};
use serde_json::Value;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

const EXE: &str = if cfg!(windows) {
    "sace-server.exe"
} else {
    "sace-server"
};

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace-upgrade-e2e-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn git(root: &Path, args: &[&str]) {
    let out = sace_host::command("git")
        .arg("-C")
        .arg(root)
        .args(["-c", "user.name=up", "-c", "user.email=up@example.invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// A free loopback port (bind, read, release).
fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Turn a copy of the binary into a different build of the same program (another SHA-256).
/// macOS kills a Mach-O whose code signature no longer matches (Apple Silicon requires one), so
/// there the copy is re-signed ad hoc under another identifier, which keeps it valid.
fn make_distinct_build(binary: &Path) {
    if cfg!(target_os = "macos") {
        let out = sace_host::command("codesign")
            .args([
                "--force",
                "--sign",
                "-",
                "--identifier",
                "sace-upgrade-e2e-new-build",
            ])
            .arg(binary)
            .output()
            .unwrap();
        assert!(out.status.success(), "codesign: {out:?}");
    } else {
        // Trailing bytes after the image are ignored by the PE (overlay) and ELF loaders.
        std::fs::OpenOptions::new()
            .append(true)
            .open(binary)
            .unwrap()
            .write_all(b"\0sace-upgrade-e2e-new-build")
            .unwrap();
    }
}

struct Fixture {
    dir: PathBuf,
    data: PathBuf,
    installed: PathBuf,
    new_binary: PathBuf,
    url: String,
    token: String,
    old_sha: String,
    new_sha: String,
}

/// An installed binary, a distinct "new" build of it, and a data dir with repo `live` imported
/// from a Git checkout plus a commit token.
fn fixture(tag: &str) -> Fixture {
    let dir = scratch_dir(tag);
    let built = Path::new(env!("CARGO_BIN_EXE_sace-server"));
    let installed = dir.join("bin").join(EXE);
    std::fs::create_dir_all(installed.parent().unwrap()).unwrap();
    std::fs::copy(built, &installed).unwrap();
    let new_binary = dir.join("new").join(EXE);
    std::fs::create_dir_all(new_binary.parent().unwrap()).unwrap();
    std::fs::copy(built, &new_binary).unwrap();
    make_distinct_build(&new_binary);

    let data = dir.join("data");
    let root = dir.join("checkout");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("notes.txt"), "hello\n").unwrap();
    git(&root, &["init", "-q"]);
    git(&root, &["add", "."]);
    git(&root, &["commit", "-q", "-m", "seed"]);
    let mut config = registry::RegistryConfig::new(&data);
    config.compiler.max_workers = 1;
    let reg = registry::RepoRegistry::open(config, Arc::new(sace_mcp::SystemClock)).unwrap();
    reg.import_repo_with_adapters(
        "live",
        &root,
        "seed",
        vec![("text".to_string(), vec!["builtin".to_string()])],
    )
    .unwrap();
    drop(reg);
    let tokens = data.join("tokens.json");
    let store = auth::TokenStore::load_from_file(&tokens).unwrap();
    let token = store
        .mint_token("ops", auth::Role::Admin, vec!["live".to_string()])
        .unwrap()
        .token;
    store.save_to_file(&tokens).unwrap();

    Fixture {
        url: format!("http://127.0.0.1:{}", free_port()),
        old_sha: upgrade::file_sha256(&installed).unwrap(),
        new_sha: upgrade::file_sha256(&new_binary).unwrap(),
        dir,
        data,
        installed,
        new_binary,
        token,
    }
}

impl Fixture {
    /// Start the installed binary's `serve` with `env` added and wait until it recorded itself
    /// and answers.
    fn start_server(&self, env: &[(&str, &Path)]) -> u32 {
        let bind = self.url.trim_start_matches("http://").to_string();
        let mut child = sace_host::command(&self.installed)
            .envs(env.iter().copied())
            .args([
                "serve",
                "--bind",
                &bind,
                "--insecure-http",
                "--workers",
                "1",
            ])
            .arg("--data-dir")
            .arg(&self.data)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        for _ in 0..240 {
            if upgrade::read_serve_state(&self.data).is_some_and(|s| s.pid == pid) && self.healthy()
            {
                return pid;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        panic!("server pid {pid} never came up");
    }

    fn healthy(&self) -> bool {
        let addr = self.url.trim_start_matches("http://");
        std::net::TcpStream::connect(addr).is_ok_and(|mut s| {
            use std::io::Read as _;
            let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
            s.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
                .is_ok()
                && {
                    let mut buf = String::new();
                    s.read_to_string(&mut buf).is_ok() && buf.starts_with("HTTP/1.1 200")
                }
        })
    }

    /// Run `upgrade --json` FROM the installed binary; returns (exit code, report).
    fn upgrade(&self, extra: &[&str]) -> (i32, Value) {
        let out = sace_host::command(&self.installed)
            .args(["upgrade", "--json", "--repo", "live", "--url", &self.url])
            .arg("--from")
            .arg(&self.new_binary)
            .arg("--data-dir")
            .arg(&self.data)
            .args(["--stop-timeout-ms", "15000", "--start-timeout-ms", "60000"])
            .args(extra)
            .env("SACE_TOKEN", &self.token)
            .output()
            .unwrap();
        let report = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "stdout is not JSON ({e}): {}\nstderr: {}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code().unwrap_or(-1), report)
    }

    fn installed_sha(&self) -> String {
        upgrade::file_sha256(&self.installed).unwrap()
    }

    /// Stop whatever server `serve.json` names through its stop file; `true` once it exited.
    fn stop_recorded_server(&self) -> bool {
        let Some(state) = upgrade::read_serve_state(&self.data) else {
            return true;
        };
        let stop = state
            .stop_file
            .unwrap_or_else(|| self.data.join(upgrade::SERVE_STOP_FILE));
        upgrade::request_stop(&stop).unwrap();
        for _ in 0..80 {
            if !upgrade::process_alive(state.pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        false
    }

    /// Stop the server and remove the scratch dir (test cleanup).
    fn shutdown(&self) {
        self.stop_recorded_server();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn step<'a>(report: &'a Value, name: &str) -> Vec<&'a Value> {
    report["steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["step"] == name)
        .collect()
}

#[test]
fn upgrade_swaps_a_running_binary_restarts_it_and_stops_stale_proxies() {
    let fx = fixture("success");
    // Started like `sace up` does: `sace down` stops it through this file.
    let managed_stop = fx.dir.join("managed.stop");
    let old_pid = fx.start_server(&[("SACE_MANAGED_STOP", managed_stop.as_path())]);

    let (code, report) = fx.upgrade(&["--stop-stale-proxies"]);
    assert_eq!(code, 0, "{report:#}");
    assert_eq!(report["upgraded"], Value::Bool(true));
    assert_eq!(report["rolled_back"], Value::Bool(false));

    assert_eq!(fx.installed_sha(), fx.new_sha, "the new build is installed");
    let state = upgrade::read_serve_state(&fx.data).unwrap();
    assert_ne!(state.pid, old_pid, "a new server process");
    assert_eq!(state.exe_sha256, fx.new_sha, "running the new build");
    assert!(fx.healthy());
    assert!(!upgrade::process_alive(old_pid));
    assert!(
        step(&report, "stop")[0]["detail"]
            .as_str()
            .unwrap()
            .contains("gracefully"),
        "a server with upgrade support drains on serve.stop: {report:#}"
    );

    let previous = PathBuf::from(report["previous_binary"].as_str().unwrap());
    assert_eq!(upgrade::file_sha256(&previous).unwrap(), fx.old_sha);
    let backup = PathBuf::from(report["backup_dir"].as_str().unwrap());
    for name in ["live.sace.db", "registry.json", "tokens.json"] {
        assert!(backup.join(name).is_file(), "{name} backed up");
    }

    for check in report["smoke"].as_array().unwrap() {
        assert_ne!(check["status"], "fail", "{report:#}");
    }

    // The restarted server kept its environment, so `sace down`'s stop file still stops it.
    assert_eq!(
        state.env.get("SACE_MANAGED_STOP").map(PathBuf::from),
        Some(managed_stop.clone())
    );
    assert_eq!(state.stop_file.as_deref(), Some(managed_stop.as_path()));
    assert!(
        fx.stop_recorded_server(),
        "the new server drains on SACE_MANAGED_STOP"
    );
    fx.shutdown();
}

#[test]
fn failed_smoke_test_restores_the_old_binary_data_and_server() {
    let fx = fixture("rollback");
    let old_pid = fx.start_server(&[]);
    let db = fx.data.join("live.sace.db");
    let db_before = std::fs::read(&db).unwrap();

    // The new server starts, but its run_tests smoke check fails.
    let (code, report) = fx.upgrade(&["--test-command", "git", "--test-arg", "no-such-subcommand"]);
    assert_eq!(code, 1, "{report:#}");
    assert_eq!(report["upgraded"], Value::Bool(false));
    assert_eq!(report["rolled_back"], Value::Bool(true), "{report:#}");
    assert_eq!(step(&report, "smoke")[0]["status"], "fail");

    assert_eq!(fx.installed_sha(), fx.old_sha, "the old binary is back");
    let state = upgrade::read_serve_state(&fx.data).unwrap();
    assert_ne!(state.pid, old_pid);
    assert_eq!(
        state.exe_sha256, fx.old_sha,
        "the restored server runs the old build"
    );
    assert!(fx.healthy());
    assert_eq!(
        std::fs::read(&db).unwrap(),
        db_before,
        "the DB is the backup"
    );
    let failed = std::fs::read_dir(fx.installed.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().contains(".failed-"));
    assert!(failed, "the rejected build is kept aside for inspection");
    fx.shutdown();
}

#[test]
fn upgrade_refuses_before_touching_anything_when_the_new_file_is_not_sace_server() {
    let fx = fixture("preflight");
    let old_pid = fx.start_server(&[]);
    std::fs::write(&fx.new_binary, b"not a binary").unwrap();
    let (code, report) = fx.upgrade(&[]);
    assert_eq!(code, 1, "{report:#}");
    assert_eq!(step(&report, "preflight")[0]["status"], "fail");
    assert_eq!(report["steps"].as_array().unwrap().len(), 1);
    assert_eq!(fx.installed_sha(), fx.old_sha);
    assert_eq!(upgrade::read_serve_state(&fx.data).unwrap().pid, old_pid);
    assert!(fx.healthy(), "the running server was never stopped");
    fx.shutdown();
}

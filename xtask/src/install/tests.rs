use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::PathBuf;

use sace_host::ScratchDir;

use super::report::{
    InstallArgs, Profile, default_bin_dir_from, extract_json_top_level_string, format_report_human,
    format_report_json, parse_args,
};
use super::{
    ServiceControl, discover_declared_bins, execute_install, find_bin_dir_leftovers,
    find_target_orphans, hash_file_fnv1a, parse_manifest_bins, plan_session_cleanup,
    remove_bin_dir_leftovers_with,
};
use crate::{Result, repo_root};

type StopHook = Box<dyn FnMut(&str)>;
type ActiveHook = Box<dyn FnMut(&str)>;

// @sace-calls stop
// @sace-calls start
// @sace-calls is_active
#[derive(Default)]
struct MockService {
    events: Vec<String>,
    fail_first_start: bool,
    inactive_on_check: bool,
    forbid_all_calls: bool,
    starts: usize,
    on_stop: Option<StopHook>,
    on_is_active: Option<ActiveHook>,
}

impl ServiceControl for MockService {
    fn stop(&mut self, unit: &str) -> Result {
        assert!(!self.forbid_all_calls, "service.stop called during dry-run");
        self.events.push(format!("stop:{unit}"));
        if let Some(hook) = self.on_stop.as_mut() {
            hook(unit);
        }
        Ok(())
    }

    fn start(&mut self, unit: &str) -> Result {
        assert!(
            !self.forbid_all_calls,
            "service.start called during dry-run"
        );
        self.starts += 1;
        self.events.push(format!("start:{unit}#{}", self.starts));
        if self.fail_first_start && self.starts == 1 {
            return Err(format!("simulated start failure for `{unit}`"));
        }
        Ok(())
    }

    fn is_active(&mut self, unit: &str) -> Result<bool> {
        assert!(
            !self.forbid_all_calls,
            "service.is_active called during dry-run"
        );
        self.events.push(format!("is-active:{unit}"));
        if let Some(hook) = self.on_is_active.as_mut() {
            hook(unit);
        }
        Ok(!self.inactive_on_check)
    }
}

struct Fixture {
    _scratch: ScratchDir,
    repo: PathBuf,
    bin_dir: PathBuf,
    other_bin_dir: PathBuf,
    data_dir: PathBuf,
    sace_home: PathBuf,
}

fn new_fixture(name: &str) -> Fixture {
    let scratch = ScratchDir::new(name).unwrap();
    let root = scratch.path().to_path_buf();
    let repo = root.join("repo");
    let bin_dir = root.join("bin");
    let other_bin_dir = root.join("other-bin");
    let data_dir = root.join("data");
    let sace_home = root.join("sace-home");
    for dir in [
        repo.join("crates/sace-server"),
        repo.join("adapters/rs"),
        repo.join("adapters/lean/src"),
        repo.join("target/release"),
        repo.join("target/debug"),
        repo.join("adapters/rs/target/release"),
        bin_dir.clone(),
        other_bin_dir.clone(),
        data_dir.clone(),
        sace_home.join("sgp-sessions"),
    ] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(
        repo.join("crates/sace-server/Cargo.toml"),
        "[package]\nname = \"sace-server\"\n\n\
         [[bin]]\nname = \"sace-server\"\n\
         [[bin]]\nname = \"sace-hammer\"\n\
         [[bin]]\nname = \"sace\"\n\
         [[bin]]\nname = \"sgp\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("adapters/rs/Cargo.toml"),
        "[package]\nname = \"sace-adapter-rs-sidecar\"\n\n\
         [[bin]]\nname = \"sace-adapter-rs\"\n",
    )
    .unwrap();
    fs::write(
        repo.join("adapters/lean/Cargo.toml"),
        "[package]\nname = \"sace-adapter-lean\"\n",
    )
    .unwrap();
    fs::write(repo.join("adapters/lean/src/main.rs"), "fn main() {}\n").unwrap();
    Fixture {
        _scratch: scratch,
        repo,
        bin_dir,
        other_bin_dir,
        data_dir,
        sace_home,
    }
}

fn write_built_bins(f: &Fixture, profile: &str, version_tag: &str, with_adapter: bool) {
    let suffix = env::consts::EXE_SUFFIX;
    for name in ["sace", "sgp", "sace-server", "sace-hammer"] {
        let p = f
            .repo
            .join("target")
            .join(profile)
            .join(format!("{name}{suffix}"));
        fs::write(p, format!("{name}:{version_tag}\n")).unwrap();
    }
    if with_adapter {
        let p = f
            .repo
            .join("adapters/rs/target")
            .join(profile)
            .join(format!("sace-adapter-rs{suffix}"));
        fs::write(p, format!("sace-adapter-rs:{version_tag}\n")).unwrap();
    }
}

fn fixture_ctx(f: &Fixture) -> super::report::InstallContext {
    super::report::InstallContext {
        repo_root: f.repo.clone(),
        target_dir: None,
        sace_home: f.sace_home.clone(),
        epoch_s: 1_770_000_123,
        git_sha: "abcdef1234567890".to_string(),
    }
}

fn bin_name(stem: &str) -> String {
    format!("{stem}{}", env::consts::EXE_SUFFIX)
}

#[test]
fn parses_declared_bins_and_sweeps_target_orphans_only() {
    let f = new_fixture("xtask-install-orphans");
    write_built_bins(&f, "release", "v2", false);
    let rel = f.repo.join("target/release");
    let dbg = f.repo.join("target/debug");
    fs::write(rel.join("sace-mcp"), "retired").unwrap();
    fs::write(rel.join("sace-mcp.d"), "retired dep").unwrap();
    fs::write(rel.join("libsace_server.rlib"), "lib").unwrap();
    fs::write(rel.join("sace_server.d"), "lib dep").unwrap();
    fs::write(rel.join("sace-server.d"), "active dep").unwrap();
    fs::write(rel.join("sace-adapter-lean"), "implicit bin").unwrap();
    fs::write(dbg.join("sace-mcp.exe"), "retired win").unwrap();
    fs::write(dbg.join("sace-mcp.pdb"), "retired pdb").unwrap();

    let active = discover_declared_bins(&f.repo).unwrap();
    for expected in [
        "sace",
        "sgp",
        "sace-server",
        "sace-hammer",
        "sace-adapter-rs",
        "sace-adapter-lean",
    ] {
        assert!(active.contains(expected), "missing active bin `{expected}`");
    }
    assert!(!active.contains("sace-mcp"));

    let orphans = find_target_orphans(&f.repo.join("target"), &active).unwrap();
    let names: Vec<String> = orphans
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        vec!["sace-mcp.exe", "sace-mcp.pdb", "sace-mcp", "sace-mcp.d"]
    );

    let args = InstallArgs {
        bin_dir: Some(f.bin_dir.clone()),
        no_build: true,
        ..InstallArgs::default()
    };
    let report = execute_install(&args, &fixture_ctx(&f), &mut MockService::default()).unwrap();
    assert_eq!(report.target_orphans.len(), 4);
    assert!(!rel.join("sace-mcp").exists() && !rel.join("sace-mcp.d").exists());
    assert!(!dbg.join("sace-mcp.exe").exists() && !dbg.join("sace-mcp.pdb").exists());
    for keep in [
        bin_name("sace"),
        bin_name("sgp"),
        bin_name("sace-server"),
        bin_name("sace-hammer"),
        "sace-server.d".into(),
        "libsace_server.rlib".into(),
        "sace-adapter-lean".into(),
    ] {
        assert!(rel.join(&keep).exists(), "{keep} should be preserved");
    }

    let real_bins = discover_declared_bins(&repo_root()).unwrap();
    for name in [
        "sace",
        "sgp",
        "sace-server",
        "sace-hammer",
        "sace-adapter-rs",
        "xtask",
    ] {
        assert!(real_bins.contains(name), "real repo missing `{name}`");
    }
    assert!(!real_bins.contains("sace-mcp"));
}

#[test]
fn sweeps_bin_dir_retired_and_leftovers_preserving_unrelated_and_other_dirs() {
    let f = new_fixture("xtask-install-bin-sweep");
    write_built_bins(&f, "release", "v2", false);
    for junk in [
        "sace-mcp",
        "sace-mcp.exe",
        "sace-server.stock.bak",
        "sace.new",
        "sgp.old",
    ] {
        fs::write(f.bin_dir.join(junk), "junk").unwrap();
    }
    for unrelated in ["claude", "agy", "sacerdote.bak", "sgpt.new"] {
        fs::write(f.bin_dir.join(unrelated), "keep").unwrap();
    }
    fs::write(f.other_bin_dir.join("sace-mcp"), "untouched-other-dir").unwrap();

    let found = find_bin_dir_leftovers(&f.bin_dir).unwrap();
    let found_names: Vec<String> = found
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        found_names,
        vec![
            "sace-mcp",
            "sace-mcp.exe",
            "sace-server.stock.bak",
            "sace.new",
            "sgp.old"
        ]
    );

    let args = InstallArgs {
        bin_dir: Some(f.bin_dir.clone()),
        no_build: true,
        ..InstallArgs::default()
    };
    let report = execute_install(&args, &fixture_ctx(&f), &mut MockService::default()).unwrap();
    assert_eq!(report.bin_dir_leftovers.len(), 5);
    for junk in [
        "sace-mcp",
        "sace-mcp.exe",
        "sace-server.stock.bak",
        "sace.new",
        "sgp.old",
    ] {
        assert!(!f.bin_dir.join(junk).exists(), "{junk} should be removed");
    }
    for unrelated in ["claude", "agy", "sacerdote.bak", "sgpt.new"] {
        assert_eq!(
            fs::read_to_string(f.bin_dir.join(unrelated)).unwrap(),
            "keep"
        );
    }
    assert!(f.other_bin_dir.join("sace-mcp").exists());
}

#[test]
fn atomic_install_writes_verified_manifest_and_cleans_rollback_dir() {
    let f = new_fixture("xtask-install-manifest");
    write_built_bins(&f, "release", "v3", true);

    let args = InstallArgs {
        bin_dir: Some(f.bin_dir.clone()),
        with_adapters: true,
        no_build: true,
        ..InstallArgs::default()
    };
    let report = execute_install(&args, &fixture_ctx(&f), &mut MockService::default()).unwrap();
    assert_eq!(report.installed.len(), 5);
    assert!(!f.bin_dir.join(".sace-rollback").exists());

    for name in [
        "sace",
        "sgp",
        "sace-server",
        "sace-hammer",
        "sace-adapter-rs",
    ] {
        let installed_path = f.bin_dir.join(bin_name(name));
        assert_eq!(
            fs::read_to_string(&installed_path).unwrap(),
            format!("{name}:v3\n")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&installed_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755, "{name} should be 0755");
        }
    }

    let manifest = fs::read_to_string(f.bin_dir.join(".sace-install.json")).unwrap();
    assert_eq!(
        extract_json_top_level_string(&manifest, "git_sha").as_deref(),
        Some("abcdef1234567890")
    );
    assert_eq!(
        extract_json_top_level_string(&manifest, "profile").as_deref(),
        Some("release")
    );
    assert!(manifest.contains("\"installed_at_epoch_s\": 1770000123"));
    let (sace_size, sace_hash) = hash_file_fnv1a(&f.bin_dir.join(bin_name("sace"))).unwrap();
    assert!(manifest.contains(&format!("\"size_bytes\": {sace_size}")));
    assert!(manifest.contains(&format!("\"fnv1a_64\": \"{sace_hash}\"")));
    assert!(manifest.contains("\"name\": \"sace-adapter-rs\""));
}

#[test]
fn pre_swap_db_backup_verifies_copies_and_leaves_originals_untouched() {
    let f = new_fixture("xtask-install-backup");
    write_built_bins(&f, "release", "v4", false);
    fs::write(f.data_dir.join("repo.sace.db"), b"sqlite-main-bytes").unwrap();
    fs::write(f.data_dir.join("repo.sace.db-wal"), b"sqlite-wal-bytes").unwrap();
    fs::write(f.data_dir.join("repo.sace.db-shm"), b"sqlite-shm-bytes").unwrap();
    fs::write(f.data_dir.join("registry.json"), b"{\"repos\":[\"sace\"]}").unwrap();
    fs::write(f.data_dir.join("tokens.json"), b"{\"secret\":true}").unwrap();
    fs::write(f.data_dir.join("session.key"), b"key-bytes").unwrap();
    fs::create_dir_all(f.data_dir.join("blobs")).unwrap();
    fs::write(f.data_dir.join("blobs/b1"), b"blob-data").unwrap();
    fs::create_dir_all(f.data_dir.join("tls")).unwrap();
    fs::write(f.data_dir.join("tls/server.pem"), b"cert-data").unwrap();

    let args = InstallArgs {
        bin_dir: Some(f.bin_dir.clone()),
        data_dir: Some(f.data_dir.clone()),
        service: Some("sace.service".to_string()),
        no_build: true,
        ..InstallArgs::default()
    };
    let mut svc = MockService::default();
    let report = execute_install(&args, &fixture_ctx(&f), &mut svc).unwrap();
    assert_eq!(
        svc.events,
        vec![
            "stop:sace.service",
            "start:sace.service#1",
            "is-active:sace.service"
        ]
    );

    let backup_dir = report.backup_dir.as_ref().unwrap();
    assert_eq!(
        backup_dir,
        &f.data_dir.join("backups/install-1770000123-abcdef123456")
    );
    assert_eq!(
        report.backed_up_files,
        vec![
            "registry.json",
            "repo.sace.db",
            "repo.sace.db-shm",
            "repo.sace.db-wal"
        ]
    );
    assert_eq!(
        fs::read(backup_dir.join("repo.sace.db")).unwrap(),
        b"sqlite-main-bytes"
    );
    assert_eq!(
        fs::read(backup_dir.join("repo.sace.db-wal")).unwrap(),
        b"sqlite-wal-bytes"
    );
    assert_eq!(
        fs::read(backup_dir.join("repo.sace.db-shm")).unwrap(),
        b"sqlite-shm-bytes"
    );
    assert_eq!(
        fs::read(backup_dir.join("registry.json")).unwrap(),
        b"{\"repos\":[\"sace\"]}"
    );

    assert_eq!(
        fs::read(f.data_dir.join("repo.sace.db")).unwrap(),
        b"sqlite-main-bytes"
    );
    assert_eq!(
        fs::read(f.data_dir.join("registry.json")).unwrap(),
        b"{\"repos\":[\"sace\"]}"
    );
    assert_eq!(
        fs::read(f.data_dir.join("tokens.json")).unwrap(),
        b"{\"secret\":true}"
    );
    assert_eq!(
        fs::read(f.data_dir.join("session.key")).unwrap(),
        b"key-bytes"
    );
    assert_eq!(fs::read(f.data_dir.join("blobs/b1")).unwrap(), b"blob-data");
    assert_eq!(
        fs::read(f.data_dir.join("tls/server.pem")).unwrap(),
        b"cert-data"
    );
}

#[test]
fn backup_enumerates_after_service_stop_handling_unlinked_shm_and_new_db() {
    let f = new_fixture("xtask-install-backup-post-stop");
    write_built_bins(&f, "release", "v4", false);
    fs::write(f.data_dir.join("repo.sace.db"), b"sqlite-main").unwrap();
    fs::write(f.data_dir.join("repo.sace.db-wal"), b"sqlite-wal").unwrap();
    fs::write(f.data_dir.join("repo.sace.db-shm"), b"sqlite-shm").unwrap();
    fs::write(f.data_dir.join("registry.json"), b"{}").unwrap();

    let data_dir_for_hook = f.data_dir.clone();
    let mut svc = MockService {
        on_stop: Some(Box::new(move |_| {
            fs::remove_file(data_dir_for_hook.join("repo.sace.db-shm")).unwrap();
            fs::write(data_dir_for_hook.join("new.sace.db"), b"new-db-bytes").unwrap();
        })),
        ..MockService::default()
    };

    let args = InstallArgs {
        bin_dir: Some(f.bin_dir.clone()),
        data_dir: Some(f.data_dir.clone()),
        service: Some("sace.service".to_string()),
        no_build: true,
        ..InstallArgs::default()
    };
    let report = execute_install(&args, &fixture_ctx(&f), &mut svc).unwrap();
    assert_eq!(
        report.backed_up_files,
        vec![
            "new.sace.db",
            "registry.json",
            "repo.sace.db",
            "repo.sace.db-wal"
        ]
    );
    let backup_dir = report.backup_dir.as_ref().unwrap();
    assert_eq!(
        fs::read(backup_dir.join("new.sace.db")).unwrap(),
        b"new-db-bytes"
    );
    assert!(!backup_dir.join("repo.sace.db-shm").exists());
}

#[test]
fn pre_swap_prep_failure_after_stop_restarts_service_and_cleans_partial_rollback() {
    let f1 = new_fixture("xtask-install-stage-rb-fail");
    write_built_bins(&f1, "release", "v2", false);
    fs::write(f1.bin_dir.join(".sace-rollback"), b"blocking-file").unwrap();

    let args1 = InstallArgs {
        bin_dir: Some(f1.bin_dir.clone()),
        service: Some("sace.service".to_string()),
        no_build: true,
        ..InstallArgs::default()
    };
    let mut svc1 = MockService::default();
    let err1 = execute_install(&args1, &fixture_ctx(&f1), &mut svc1).unwrap_err();
    assert!(
        err1.contains("restarted service `sace.service`"),
        "expected service restart on stage_rollback failure: {err1}"
    );
    assert_eq!(
        svc1.events,
        vec!["stop:sace.service", "start:sace.service#1"]
    );

    let f2 = new_fixture("xtask-install-bindir-file-fail");
    write_built_bins(&f2, "release", "v2", false);
    let bin_dir_for_hook = f2.bin_dir.clone();
    let mut svc2 = MockService {
        on_stop: Some(Box::new(move |_| {
            fs::remove_dir_all(&bin_dir_for_hook).unwrap();
            fs::write(&bin_dir_for_hook, b"not-a-dir").unwrap();
        })),
        ..MockService::default()
    };
    let args2 = InstallArgs {
        bin_dir: Some(f2.bin_dir.clone()),
        service: Some("sace.service".to_string()),
        no_build: true,
        ..InstallArgs::default()
    };
    let err2 = execute_install(&args2, &fixture_ctx(&f2), &mut svc2).unwrap_err();
    assert!(
        err2.contains("restarted service `sace.service`"),
        "expected service restart on create_dir_all failure: {err2}"
    );
    assert_eq!(svc2.starts, 1);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let f3 = new_fixture("xtask-install-partial-rb-clean");
        write_built_bins(&f3, "release", "v2", false);
        fs::write(f3.bin_dir.join(bin_name("sace")), b"old-sace").unwrap();
        let locked_sgp = f3.bin_dir.join(bin_name("sgp"));
        fs::write(&locked_sgp, b"old-sgp").unwrap();
        fs::set_permissions(&locked_sgp, fs::Permissions::from_mode(0o000)).unwrap();

        let unreadable = fs::read(&locked_sgp).is_err();
        if unreadable {
            let args3 = InstallArgs {
                bin_dir: Some(f3.bin_dir.clone()),
                service: Some("sace.service".to_string()),
                no_build: true,
                ..InstallArgs::default()
            };
            let mut svc3 = MockService::default();
            let err3 = execute_install(&args3, &fixture_ctx(&f3), &mut svc3).unwrap_err();
            assert!(
                err3.contains("restarted service `sace.service`"),
                "expected service restart on partial stage_rollback failure: {err3}"
            );
            assert_eq!(svc3.starts, 1);
            assert!(
                !f3.bin_dir.join(".sace-rollback").exists(),
                "partial .sace-rollback directory must be cleaned up"
            );
        }
        let _ = fs::set_permissions(&locked_sgp, fs::Permissions::from_mode(0o644));
    }
}

#[test]
fn locked_old_leftovers_are_best_effort_and_do_not_fail_install() {
    let locked_old = PathBuf::from("/fake/bin/sace.exe.old");
    let locked_upper = PathBuf::from("/fake/bin/sgp.OLD");
    let removable = PathBuf::from("/fake/bin/sace-mcp");

    let removed = remove_bin_dir_leftovers_with(
        &[locked_old.clone(), locked_upper.clone(), removable.clone()],
        |path| {
            if path == locked_old || path == locked_upper {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "sharing violation (running binary)",
                ))
            } else {
                Ok(())
            }
        },
    )
    .expect("locked *.old files must not fail leftover sweep");
    assert_eq!(removed, vec![removable.clone()]);

    let err = remove_bin_dir_leftovers_with(&[removable], |_| {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "cannot delete retired binary",
        ))
    })
    .unwrap_err();
    assert!(err.contains("cannot remove"), "{err}");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let f = new_fixture("xtask-install-locked-old-e2e");
        write_built_bins(&f, "release", "v2", false);
        let old_file = f.bin_dir.join("sgp.old");
        fs::write(&old_file, b"old-locked").unwrap();

        let bin_dir_for_hook = f.bin_dir.clone();
        let mut svc = MockService {
            on_is_active: Some(Box::new(move |_| {
                let _ = fs::set_permissions(&bin_dir_for_hook, fs::Permissions::from_mode(0o555));
            })),
            ..MockService::default()
        };
        let args = InstallArgs {
            bin_dir: Some(f.bin_dir.clone()),
            service: Some("sace.service".to_string()),
            no_build: true,
            ..InstallArgs::default()
        };
        let result = execute_install(&args, &fixture_ctx(&f), &mut svc);
        let _ = fs::set_permissions(&f.bin_dir, fs::Permissions::from_mode(0o755));
        let report = result.expect("locked sgp.old must not fail completed install");
        if old_file.exists() {
            assert!(
                !report.bin_dir_leftovers.contains(&old_file),
                "still-present locked sgp.old must not be reported as removed"
            );
        }
    }
}

#[test]
fn rolls_back_binaries_and_restarts_service_when_start_or_active_check_fails() {
    for (case, fail_start, inactive) in [("start-err", true, false), ("inactive", false, true)] {
        let f = new_fixture(&format!("xtask-install-rb-{case}"));
        for name in ["sace", "sgp", "sace-server", "sace-hammer"] {
            fs::write(f.bin_dir.join(bin_name(name)), format!("{name}:v1\n")).unwrap();
        }
        fs::write(
            f.bin_dir.join(".sace-install.json"),
            "{\"git_sha\":\"old\"}\n",
        )
        .unwrap();
        write_built_bins(&f, "release", "v2", true);

        let args = InstallArgs {
            bin_dir: Some(f.bin_dir.clone()),
            with_adapters: true,
            service: Some("sace.service".to_string()),
            no_build: true,
            ..InstallArgs::default()
        };
        let mut svc = MockService {
            fail_first_start: fail_start,
            inactive_on_check: inactive,
            ..MockService::default()
        };
        let err = execute_install(&args, &fixture_ctx(&f), &mut svc).unwrap_err();
        assert!(
            err.contains("rolled back binaries safely") && err.contains("restarted service"),
            "{case}: {err}"
        );
        assert_eq!(svc.starts, 2, "{case}: expected restart after rollback");

        for name in ["sace", "sgp", "sace-server", "sace-hammer"] {
            assert_eq!(
                fs::read_to_string(f.bin_dir.join(bin_name(name))).unwrap(),
                format!("{name}:v1\n")
            );
        }
        assert!(!f.bin_dir.join(bin_name("sace-adapter-rs")).exists());
        assert_eq!(
            fs::read_to_string(f.bin_dir.join(".sace-install.json")).unwrap(),
            "{\"git_sha\":\"old\"}\n"
        );
        assert!(!f.bin_dir.join(".sace-rollback").exists());
    }
}

#[test]
fn origin_scoped_session_cleanup_preserves_other_origins_and_corrupt_files() {
    let f = new_fixture("xtask-install-sessions");
    write_built_bins(&f, "release", "v2", false);
    let sess = f.sace_home.join("sgp-sessions");
    fs::write(
        sess.join("a1.json"),
        "{\"origin\": \"https://sace-a.example:8443\", \"tx_id\": 1}",
    )
    .unwrap();
    fs::write(
        sess.join("a2.json"),
        "{\"nested\": {\"origin\": \"https://other\"}, \"origin\": \"https://sace-a.example:8443/\"}",
    )
    .unwrap();
    fs::write(
        sess.join("b1.json"),
        "{\"origin\": \"https://sace-b.example:8443\", \"tx_id\": 2}",
    )
    .unwrap();
    fs::write(
        sess.join("nested_only.json"),
        "{\"nested\": {\"origin\": \"https://sace-a.example:8443\"}, \"origin\": \"https://sace-b.example:8443\"}",
    )
    .unwrap();
    fs::write(sess.join("corrupt.json"), "{not valid json").unwrap();

    let planned = plan_session_cleanup(&f.sace_home, Some("https://sace-a.example:8443")).unwrap();
    assert_eq!(planned, vec![sess.join("a1.json"), sess.join("a2.json")]);

    let args = InstallArgs {
        bin_dir: Some(f.bin_dir.clone()),
        clean_sessions: true,
        origin: Some("https://sace-a.example:8443".to_string()),
        no_build: true,
        ..InstallArgs::default()
    };
    let report = execute_install(&args, &fixture_ctx(&f), &mut MockService::default()).unwrap();
    assert_eq!(
        report.sessions_removed,
        vec![sess.join("a1.json"), sess.join("a2.json")]
    );
    assert!(!sess.join("a1.json").exists() && !sess.join("a2.json").exists());
    assert!(
        sess.join("b1.json").exists()
            && sess.join("nested_only.json").exists()
            && sess.join("corrupt.json").exists()
    );
}

#[test]
fn dry_run_reports_full_plan_with_zero_filesystem_or_service_mutations() {
    let f = new_fixture("xtask-install-dry-run");
    fs::write(f.bin_dir.join(bin_name("sace")), "old-sace").unwrap();
    fs::write(f.bin_dir.join("sace-mcp"), "retired").unwrap();
    fs::write(f.repo.join("target/release/sace-mcp"), "orphan").unwrap();
    fs::write(f.data_dir.join("live.sace.db"), "db-bytes").unwrap();
    fs::write(f.data_dir.join("registry.json"), "{}").unwrap();
    let sess = f.sace_home.join("sgp-sessions/s1.json");
    fs::write(&sess, "{\"origin\":\"https://sace.local:8443\"}").unwrap();

    let args = InstallArgs {
        bin_dir: Some(f.bin_dir.clone()),
        with_adapters: true,
        service: Some("sace.service".to_string()),
        data_dir: Some(f.data_dir.clone()),
        clean_sessions: true,
        origin: Some("https://sace.local:8443".to_string()),
        dry_run: true,
        ..InstallArgs::default()
    };
    let mut svc = MockService {
        forbid_all_calls: true,
        ..MockService::default()
    };
    let report = execute_install(&args, &fixture_ctx(&f), &mut svc).unwrap();
    assert!(report.dry_run);
    assert_eq!(report.built_commands.len(), 2);
    assert_eq!(report.installed.len(), 5);
    assert_eq!(report.target_orphans.len(), 1);
    assert_eq!(report.bin_dir_leftovers.len(), 1);
    assert_eq!(
        report.backed_up_files,
        vec!["live.sace.db", "registry.json"]
    );
    assert_eq!(report.sessions_removed, vec![sess.clone()]);

    assert!(format_report_json(&report).contains("\"dry_run\": true"));
    assert!(format_report_human(&report).contains("[dry-run]"));
    assert_eq!(
        fs::read_to_string(f.bin_dir.join(bin_name("sace"))).unwrap(),
        "old-sace"
    );
    assert!(
        !f.bin_dir.join(".sace-install.json").exists()
            && !f.bin_dir.join(".sace-rollback").exists()
    );
    assert!(f.bin_dir.join("sace-mcp").exists() && f.repo.join("target/release/sace-mcp").exists());
    assert!(!f.data_dir.join("backups").exists() && sess.exists());
}

#[test]
fn cli_arg_parsing_and_default_bin_dir_handle_cross_platform_cases() {
    let flags: Vec<String> = [
        "--bin-dir",
        "/tmp/custom",
        "--profile=debug",
        "--with-adapters",
        "--service",
        "sace-dev.service",
        "--data-dir=/var/lib/sace",
        "--clean-sessions",
        "--origin=https://sace.local:8443",
        "--no-build",
        "--dry-run",
        "--json",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    let parsed = parse_args(&flags).unwrap();
    assert_eq!(parsed.bin_dir, Some(PathBuf::from("/tmp/custom")));
    assert_eq!(parsed.profile, Profile::Debug);
    assert!(
        parsed.with_adapters
            && parsed.clean_sessions
            && parsed.no_build
            && parsed.dry_run
            && parsed.json
    );
    assert_eq!(parsed.service.as_deref(), Some("sace-dev.service"));
    assert_eq!(parsed.data_dir, Some(PathBuf::from("/var/lib/sace")));
    assert_eq!(parsed.origin.as_deref(), Some("https://sace.local:8443"));

    assert!(parse_args(&["--origin".into(), "https://x".into()]).is_err());
    assert!(parse_args(&["--profile".into(), "bench".into()]).is_err());
    assert!(parse_args(&["--service".into(), "-evil".into()]).is_err());
    assert!(parse_args(&["--unknown".into()]).is_err());

    assert_eq!(
        default_bin_dir_from(false, None, Some(PathBuf::from("/home/u"))).unwrap(),
        PathBuf::from("/home/u").join(".local").join("bin")
    );
    assert_eq!(
        default_bin_dir_from(
            true,
            Some(OsString::from(r"C:\Users\u\AppData\Local")),
            Some(PathBuf::from(r"C:\Users\u")),
        )
        .unwrap(),
        PathBuf::from(r"C:\Users\u\AppData\Local")
            .join("sace")
            .join("bin")
    );
    assert_eq!(
        default_bin_dir_from(true, None, Some(PathBuf::from(r"C:\Users\u"))).unwrap(),
        PathBuf::from(r"C:\Users\u").join(".local").join("bin")
    );
    assert!(parse_manifest_bins("[package]\nname = \"demo\"\nautobins = false\n", true).is_empty());
}

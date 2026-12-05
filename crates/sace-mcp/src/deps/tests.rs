//! Unit tests for SACE-native dependency management (`install_packages`).

use super::materialize::{WorkspaceGuard, slug};
use super::runner::{tail_str, tail_text};
use sace_engine::slice::{MemberIndex, strip_banner};
use sace_engine::store::commit_snapshot_onto;
use sace_engine::{LanguageAdapter, ObjectStore};
use sace_model::{Commit, Snapshot};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use super::*;
use crate::test_runner::ScratchDir;
use sace_adapter_config::ConfigAdapter;
use sace_adapter_text::TextAdapter;
use sace_engine::RouterAdapter;
use sace_store_sqlite::SqliteStore;
use std::fmt::Write as _;

/// `(manager, action, packages, dev, expected argv)`.
type CommandCase<'a> = (
    PackageManager,
    DepsAction,
    &'a [&'a str],
    bool,
    Vec<&'a str>,
);

const SEED_MANIFEST: &str =
    "{\n  \"name\": \"demo\",\n  \"version\": \"1.0.0\",\n  \"dependencies\": {}\n}\n";

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(ToString::to_string).collect()
}

fn argv(manager: PackageManager, action: DepsAction, packages: &[&str], dev: bool) -> Vec<String> {
    let (program, rest) = build_manager_command(manager, action, &strings(packages), dev).unwrap();
    let mut full = vec![program];
    full.extend(rest);
    full
}

fn router() -> RouterAdapter {
    RouterAdapter::new()
        .with("config", Box::new(ConfigAdapter::new()))
        .with_fallback("text", Box::new(TextAdapter::new()))
}

/// `main` = one commit importing `package.json` (no lockfile yet) and a README.
fn seeded_store(adapter: &RouterAdapter) -> SqliteStore {
    let src = ScratchDir::create().unwrap();
    fs::write(src.path().join("package.json"), SEED_MANIFEST).unwrap();
    fs::write(src.path().join("README.md"), "# demo\n").unwrap();
    let snap = adapter.import_repo(&src.path().to_string_lossy()).unwrap();
    let mut store = SqliteStore::open_in_memory(8).unwrap();
    let commit = Commit::new(
        Vec::new(),
        snap.snapshot_id.clone(),
        "seed",
        1,
        BTreeSet::new(),
    );
    commit_snapshot_onto(&mut store, "main", None, snap, commit).unwrap();
    store
}

fn file_at(store: &SqliteStore, adapter: &RouterAdapter, path: &str) -> Option<String> {
    let commit = store.get_commit(&store.get_ref("main").unwrap()).unwrap();
    let snap = store.get_snapshot(&commit.snapshot_id).unwrap();
    let ctr = snap.containers.values().find(|c| c.path_meta == path)?;
    let projected = MemberIndex::new(&snap)
        .project(adapter, &ctr.container_id)
        .unwrap();
    projected.files.get(path).map(|text| strip_banner(text))
}

fn ctx<'a>(work: &'a Path, runner: &'a dyn DepsRunner) -> DepsContext<'a> {
    DepsContext {
        agent_id: "deps-agent",
        work_dir: work,
        timeout: Duration::from_secs(5),
        timestamp_ms: Some(1_700_000_000_000),
        uv_available: false,
        runner,
    }
}

fn request(action: DepsAction, packages: &[&str]) -> InstallPackagesRequest {
    InstallPackagesRequest {
        action,
        packages: strings(packages),
        ..InstallPackagesRequest::default()
    }
}

/// Lockfile name and text `manager` (npm or pnpm) writes for `deps`.
fn lockfile(
    manager: PackageManager,
    deps: &serde_json::Map<String, Value>,
) -> (&'static str, String) {
    if manager == PackageManager::Pnpm {
        let mut yaml =
            String::from("lockfileVersion: '9.0'\nimporters:\n  .:\n    dependencies:\n");
        for (name, version) in deps {
            let version = version.as_str().unwrap();
            writeln!(yaml, "      '{name}': '{version}'").unwrap();
        }
        ("pnpm-lock.yaml", yaml)
    } else {
        let lock = json!({
            "name": "demo",
            "lockfileVersion": 3,
            "packages": { "": { "dependencies": deps } }
        });
        let text = format!("{}\n", serde_json::to_string_pretty(&lock).unwrap());
        ("package-lock.json", text)
    }
}

/// Offline npm / pnpm: rewrites `package.json` and the manager's lockfile like `npm install`
/// / `pnpm add` would, and fills `node_modules/` (the cache that must persist).
#[derive(Debug, Default)]
struct FakeJs {
    calls: Mutex<Vec<Vec<String>>>,
    fail: bool,
}

impl FakeJs {
    fn calls(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl DepsRunner for FakeJs {
    fn run(&self, inv: &DepsInvocation<'_>) -> Result<DepsRunOutput, String> {
        let mut call = vec![inv.program.to_string()];
        call.extend(inv.args.iter().cloned());
        self.calls.lock().unwrap().push(call);
        if self.fail {
            return Ok(DepsRunOutput {
                exit_code: Some(1),
                stderr: "npm ERR! 404 Not Found - left-pad".to_string(),
                ..DepsRunOutput::default()
            });
        }
        fs::create_dir_all(inv.workspace.join("node_modules/.cache")).unwrap();
        fs::write(inv.workspace.join("node_modules/package.json"), "{}").unwrap();
        if inv.action == DepsAction::Sync {
            return Ok(DepsRunOutput {
                success: true,
                exit_code: Some(0),
                stdout: "up to date".to_string(),
                ..DepsRunOutput::default()
            });
        }
        let manifest_path = inv.workspace.join("package.json");
        let mut manifest: Value =
            serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
        let specs: Vec<&String> = inv
            .args
            .iter()
            .filter(|a| !a.starts_with('-'))
            .skip(1)
            .collect();
        let deps = manifest["dependencies"].as_object_mut().unwrap();
        for spec in &specs {
            let (name, version) = spec
                .rsplit_once('@')
                .filter(|(name, _)| !name.is_empty())
                .unwrap_or((spec.as_str(), "*"));
            if inv.action == DepsAction::Add {
                deps.insert(name.to_string(), json!(version));
            } else {
                deps.remove(name);
            }
        }
        let (lock_name, lock_text) = lockfile(inv.manager, deps);
        fs::write(inv.workspace.join(lock_name), lock_text).unwrap();
        let pretty = format!("{}\n", serde_json::to_string_pretty(&manifest).unwrap());
        fs::write(&manifest_path, pretty).unwrap();
        Ok(DepsRunOutput {
            success: true,
            exit_code: Some(0),
            stdout: format!("changed {} packages", specs.len()),
            ..DepsRunOutput::default()
        })
    }
}

#[test]
fn detection_prefers_root_lockfiles_then_manifests() {
    let cases: [(&[&str], bool, PackageManager); 13] = [
        (
            &["pnpm-lock.yaml", "yarn.lock", "package.json"],
            false,
            PackageManager::Pnpm,
        ),
        (&["yarn.lock", "package.json"], false, PackageManager::Yarn),
        (&["bun.lockb", "package.json"], false, PackageManager::Bun),
        (&["bun.lock"], false, PackageManager::Bun),
        (
            &["package-lock.json", "package.json"],
            false,
            PackageManager::Npm,
        ),
        (&["package.json", "Cargo.toml"], false, PackageManager::Npm),
        (
            &["web/pnpm-lock.yaml", "package.json"],
            false,
            PackageManager::Npm,
        ),
        (
            &["Cargo.toml", "Cargo.lock", "crates/a/Cargo.toml"],
            false,
            PackageManager::Cargo,
        ),
        (&["uv.lock", "pyproject.toml"], false, PackageManager::Uv),
        (&["pyproject.toml"], true, PackageManager::Uv),
        (&["pyproject.toml"], false, PackageManager::Pip),
        (&["requirements.txt"], true, PackageManager::Pip),
        (
            &["requirements.txt", "README.md"],
            false,
            PackageManager::Pip,
        ),
    ];
    for (paths, uv, expected) in cases {
        let got = detect_package_manager(paths.iter().copied(), uv).unwrap();
        assert_eq!(got, expected, "{paths:?} uv={uv}");
    }
    assert_eq!(
        detect_package_manager(["web/package.json", "README.md"], true).unwrap(),
        PackageManager::Npm
    );
    for paths in [
        &[][..],
        &["README.md"][..],
        &["web/package.json", "api/pyproject.toml"][..],
    ] {
        let err = detect_package_manager(paths.iter().copied(), true).unwrap_err();
        assert_eq!(err.code, DepsErrorCode::NoManifest, "{paths:?}");
        assert!(err.to_string().contains("explicitly"));
    }
}

#[test]
fn package_specs_accept_every_ecosystem_and_reject_injection() {
    let longest = "a".repeat(MAX_PACKAGE_SPEC_LEN);
    for spec in [
        "left-pad",
        "a",
        "react@18.3.1",
        "@types/node",
        "@scope/pkg@^1.2.3",
        "lodash@~4.17",
        "pkg@*",
        "serde@1.0",
        "tokio@1",
        "fastapi>=0.110",
        "django>=4,<5",
        "uvicorn[standard]",
        "requests==2.32.3",
        "numpy!=1.26.0",
        "Flask_Cors~=4.0",
        longest.as_str(),
    ] {
        assert_eq!(validate_package_spec(spec), Ok(()), "{spec}");
    }
    let too_long = "a".repeat(MAX_PACKAGE_SPEC_LEN + 1);
    for spec in [
        "",
        "-D",
        "--registry=https://evil.example",
        "-rf",
        "foo; rm -rf /",
        "foo&&id",
        "foo|sh",
        "foo`id`",
        "$(id)",
        "foo$HOME",
        "foo bar",
        "foo\nbar",
        "foo\tbar",
        "foo\0",
        "foo\u{1b}[2J",
        "a\\b",
        "'quoted'",
        "\"quoted\"",
        "../../etc/passwd",
        "pkg/../x",
        "./local",
        "/abs/path",
        "file:../x",
        "git+https://github.com/x/y",
        "https://evil.example/x.tgz",
        "npm:alias@1",
        "user/repo",
        "@scope/a/b",
        "@/x",
        "@scope",
        "pkg#main",
        "foo(1)",
        "<1.0",
        ">1.0",
        "pkg>out;x",
        too_long.as_str(),
    ] {
        let err = validate_package_spec(spec).unwrap_err();
        assert_eq!(err.code, DepsErrorCode::InvalidPackage, "{spec:?}");
    }
}

#[test]
fn requests_need_packages_except_sync_and_a_plain_branch() {
    assert_eq!(validate_request(&request(DepsAction::Sync, &[])), Ok(()));
    assert_eq!(
        validate_request(&request(DepsAction::Add, &["left-pad"])),
        Ok(())
    );
    for bad in [
        request(DepsAction::Add, &[]),
        request(DepsAction::Remove, &[]),
        request(DepsAction::Sync, &["left-pad"]),
        InstallPackagesRequest {
            branch: Some("-x".to_string()),
            ..request(DepsAction::Sync, &[])
        },
        InstallPackagesRequest {
            branch: Some("feat/a b".to_string()),
            ..request(DepsAction::Sync, &[])
        },
        InstallPackagesRequest {
            message: Some("m".repeat(MAX_MESSAGE_LEN + 1)),
            ..request(DepsAction::Sync, &[])
        },
    ] {
        assert_eq!(
            validate_request(&bad).unwrap_err().code,
            DepsErrorCode::InvalidRequest,
            "{bad:?}"
        );
    }
    let many: Vec<String> = (0..=MAX_PACKAGES).map(|i| format!("pkg{i}")).collect();
    let too_many = InstallPackagesRequest {
        packages: many,
        ..request(DepsAction::Add, &[])
    };
    assert_eq!(
        validate_request(&too_many).unwrap_err().code,
        DepsErrorCode::InvalidRequest
    );
}

#[test]
fn commands_are_argv_vectors_for_all_seven_managers() {
    use DepsAction::{Add, Remove, Sync};
    use PackageManager::{Bun, Cargo, Npm, Pip, Pnpm, Uv, Yarn};
    let npm_flags = ["--no-audit", "--no-fund", "--ignore-scripts"];
    let cases: Vec<CommandCase<'_>> = vec![
        (
            Npm,
            Add,
            &["left-pad@^1.3.0"],
            false,
            [&["npm", "install"][..], &npm_flags, &["left-pad@^1.3.0"]].concat(),
        ),
        (
            Npm,
            Add,
            &["vitest"],
            true,
            [
                &["npm", "install"][..],
                &npm_flags,
                &["--save-dev", "vitest"],
            ]
            .concat(),
        ),
        (
            Npm,
            Remove,
            &["left-pad"],
            true,
            [&["npm", "uninstall"][..], &npm_flags, &["left-pad"]].concat(),
        ),
        (
            Npm,
            Sync,
            &[],
            false,
            [&["npm", "install"][..], &npm_flags].concat(),
        ),
        (
            Pnpm,
            Add,
            &["@scope/pkg@^1.2.3"],
            true,
            vec![
                "pnpm",
                "add",
                "--ignore-scripts",
                "--save-dev",
                "@scope/pkg@^1.2.3",
            ],
        ),
        (
            Pnpm,
            Remove,
            &["@scope/pkg"],
            false,
            vec!["pnpm", "remove", "@scope/pkg"],
        ),
        (
            Pnpm,
            Sync,
            &[],
            false,
            vec!["pnpm", "install", "--ignore-scripts"],
        ),
        (
            Yarn,
            Add,
            &["react@18"],
            true,
            vec!["yarn", "add", "--dev", "react@18"],
        ),
        (
            Yarn,
            Remove,
            &["react"],
            true,
            vec!["yarn", "remove", "react"],
        ),
        (Yarn, Sync, &[], false, vec!["yarn", "install"]),
        (Bun, Add, &["zod"], false, vec!["bun", "add", "zod"]),
        (Bun, Remove, &["zod"], false, vec!["bun", "remove", "zod"]),
        (Bun, Sync, &[], true, vec!["bun", "install"]),
        (
            Cargo,
            Add,
            &["serde@1.0", "tokio@1"],
            false,
            vec!["cargo", "add", "serde@1.0", "tokio@1"],
        ),
        (
            Cargo,
            Add,
            &["proptest"],
            true,
            vec!["cargo", "add", "--dev", "proptest"],
        ),
        (
            Cargo,
            Remove,
            &["proptest"],
            true,
            vec!["cargo", "remove", "--dev", "proptest"],
        ),
        (Cargo, Sync, &[], false, vec!["cargo", "fetch"]),
        (
            Uv,
            Add,
            &["fastapi>=0.110", "uvicorn[standard]"],
            false,
            vec!["uv", "add", "fastapi>=0.110", "uvicorn[standard]"],
        ),
        (
            Uv,
            Remove,
            &["pytest"],
            true,
            vec!["uv", "remove", "--dev", "pytest"],
        ),
        (Uv, Sync, &[], false, vec!["uv", "sync"]),
    ];
    for (manager, action, packages, dev, expected) in cases {
        assert_eq!(
            argv(manager, action, packages, dev),
            strings(&expected),
            "{manager} {action:?}"
        );
    }
    let resolved_python =
        sace_host::resolve_python(None).map(|path| path.to_string_lossy().into_owned());
    let expected_pip_program = resolved_python
        .clone()
        .unwrap_or_else(|| Pip.program().to_string());
    let mut pip = vec![expected_pip_program.as_str()];
    if resolved_python.is_none() && expected_pip_program == "py" {
        pip.push("-3");
    }
    pip.extend([
        "-m",
        "pip",
        "install",
        "--dry-run",
        "--disable-pip-version-check",
        "--quiet",
        "-r",
        "requirements.txt",
    ]);
    assert_eq!(argv(Pip, Add, &["fastapi>=0.110"], false), strings(&pip));
    assert_eq!(argv(Pip, Remove, &["fastapi"], false), strings(&pip));
    assert_eq!(argv(Pip, Sync, &[], false), strings(&pip));
    let dev_pip = build_manager_command(Pip, Add, &strings(&["pytest"]), true).unwrap_err();
    assert_eq!(dev_pip.code, DepsErrorCode::InvalidRequest);
    for manager in PackageManager::ALL {
        let hostile = build_manager_command(
            manager,
            Add,
            &strings(&["--registry=https://evil.example"]),
            false,
        );
        assert_eq!(
            hostile.unwrap_err().code,
            DepsErrorCode::InvalidPackage,
            "{manager}"
        );
        let (program, args) = build_manager_command(manager, Sync, &[], false).unwrap();
        let expected_program = if manager == Pip {
            expected_pip_program.as_str()
        } else {
            manager.program()
        };
        assert_eq!(program, expected_program);
        assert!(
            !args.iter().any(|a| a == "-c" || a == "sh"),
            "{manager}: {args:?}"
        );
    }
}

#[test]
fn requirements_are_edited_natively_for_pip() {
    assert_eq!(
        requirement_name("Foo_Bar.baz>=1").as_deref(),
        Some("foo-bar-baz")
    );
    assert_eq!(requirement_name("# comment"), None);
    assert_eq!(requirement_name("-r base.txt"), None);
    let text = "# deps\nfastapi==0.100\nUvicorn[standard]>=0.20\n-r base.txt\n";
    assert_eq!(
        edit_requirements(
            text,
            DepsAction::Add,
            &strings(&["FastAPI>=0.110", "httpx"])
        ),
        "# deps\nFastAPI>=0.110\nUvicorn[standard]>=0.20\n-r base.txt\nhttpx\n"
    );
    assert_eq!(
        edit_requirements(text, DepsAction::Remove, &strings(&["uvicorn"])),
        "# deps\nfastapi==0.100\n-r base.txt\n"
    );
    assert_eq!(
        edit_requirements("", DepsAction::Add, &strings(&["httpx"])),
        "httpx\n"
    );
    assert_eq!(edit_requirements(text, DepsAction::Sync, &[]), text);
}

#[test]
fn windows_lookup_finds_package_manager_shims() {
    let bin = Path::new("tools");
    let resolve = |program: &str, names: &[&str]| {
        sace_host::find_program(
            program,
            None,
            Some(bin.as_os_str()),
            Some(".EXE;.BAT;.CMD"),
            true,
            |candidate| names.iter().any(|name| candidate == bin.join(name)),
        )
    };
    for (program, file) in [
        ("npm", "npm.cmd"),
        ("pnpm", "pnpm.cmd"),
        ("yarn", "yarn.bat"),
        ("uv", "uv.exe"),
    ] {
        assert_eq!(resolve(program, &[file]), Some(bin.join(file)));
    }
}

#[cfg(windows)]
#[test]
fn windows_pip_uses_python_or_the_launcher_on_the_host_path() {
    const MARKER: &str = "SACE_TEST_WINDOWS_PIP_CHILD";
    if let Some(bin) = std::env::var_os(MARKER) {
        assert!(program_on_path("npm"));
        let argv = ProcessRunner::default().argv("npm", &[]);
        assert_eq!(Path::new(&argv[0]), Path::new(&bin).join("npm.cmd"));
        assert_eq!(PackageManager::Pip.program(), "py");
        fs::write(Path::new(&bin).join("python.exe"), "").unwrap();
        assert_eq!(PackageManager::Pip.program(), "python");
        return;
    }

    let bin = ScratchDir::create().unwrap();
    fs::write(bin.path().join("npm.cmd"), "").unwrap();
    fs::write(bin.path().join("py.exe"), "").unwrap();
    let child = sace_host::command(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "deps::tests::windows_pip_uses_python_or_the_launcher_on_the_host_path",
        ])
        .env(MARKER, bin.path())
        .env("PATH", bin.path())
        .env("PATHEXT", ".EXE;.CMD")
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&child.stdout);
    assert!(
        child.status.success() && report.contains("1 passed"),
        "{report}"
    );
}

#[cfg(unix)]
#[test]
fn process_runner_spawns_argv_bounds_time_and_honors_the_override() {
    let ws = ScratchDir::create().unwrap();
    let run = |runner: &ProcessRunner, program: &str, args: &[&str], timeout: Duration| {
        let args = strings(args);
        runner.run(&DepsInvocation {
            manager: PackageManager::Npm,
            action: DepsAction::Sync,
            program,
            args: &args,
            workspace: ws.path(),
            timeout,
        })
    };
    let plain = ProcessRunner::default();
    let echoed = run(&plain, "echo", &["hi; id"], Duration::from_secs(10)).unwrap();
    assert!(echoed.success && !echoed.timed_out);
    assert_eq!(echoed.exit_code, Some(0));
    assert_eq!(echoed.stdout, "hi; id\n", "argv is never shell-interpreted");
    let failed = run(&plain, "false", &[], Duration::from_secs(10)).unwrap();
    assert!(!failed.success);
    assert_eq!(failed.exit_code, Some(1));
    let slow = run(&plain, "sleep", &["5"], Duration::from_millis(100)).unwrap();
    assert!(slow.timed_out && !slow.success);
    let tree = run(
        &plain,
        "sh",
        &[
            "-c",
            "(sleep 1; echo survived > orphan-marker) & echo started; wait",
        ],
        Duration::from_millis(500),
    )
    .unwrap();
    assert!(tree.timed_out && !tree.success);
    assert_eq!(tree.stdout, "started\n");
    thread::sleep(Duration::from_millis(600));
    assert!(!ws.path().join("orphan-marker").exists());
    assert!(run(&plain, "sace-no-such-program", &[], Duration::from_secs(1)).is_err());
    let overridden = ProcessRunner::with_override(strings(&["echo", "via-override"]));
    assert_eq!(
        overridden.argv("npm", &strings(&["install"])),
        strings(&["echo", "via-override", "npm", "install"])
    );
    let out = run(
        &overridden,
        "npm",
        &["install", "left-pad"],
        Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(out.stdout, "via-override npm install left-pad\n");
}

#[test]
fn add_remove_sync_commit_manifests_and_keep_the_dependency_cache() {
    let adapter = router();
    let mut store = seeded_store(&adapter);
    let work = ScratchDir::create().unwrap();
    let runner = FakeJs::default();
    let seed = store.get_ref("main").unwrap();

    let add = request(DepsAction::Add, &["left-pad@^1.3.0", "@types/node@20"]);
    let added =
        run_install_packages(&mut store, &adapter, &add, &ctx(work.path(), &runner)).unwrap();
    assert_eq!(
        added.manager,
        PackageManager::Npm,
        "detected from package.json"
    );
    assert_eq!(added.branch, "main");
    assert_eq!(added.updated_files, strings(&["package.json"]));
    assert_eq!(added.untracked_files, strings(&["package-lock.json"]));
    assert_eq!(
        added.command,
        strings(&[
            "npm",
            "install",
            "--no-audit",
            "--no-fund",
            "--ignore-scripts",
            "left-pad@^1.3.0",
            "@types/node@20"
        ])
    );
    assert_eq!(added.stdout_tail, "changed 2 packages");
    let added_id = added.commit_id.clone().unwrap();
    assert_eq!(store.get_ref("main").unwrap(), added_id);
    let commit = store.get_commit(&added_id).unwrap();
    assert_eq!(commit.parents, vec![seed]);
    assert_eq!(commit.agent_id, "deps-agent");
    assert_eq!(commit.timestamp_ms, Some(1_700_000_000_000));
    assert_eq!(
        commit.message.as_deref(),
        Some("deps: add left-pad@^1.3.0 @types/node@20 (npm)")
    );
    let manifest = file_at(&store, &adapter, "package.json").unwrap();
    assert!(manifest.contains("\"left-pad\": \"^1.3.0\""), "{manifest}");
    assert_eq!(
        file_at(&store, &adapter, "package-lock.json"),
        None,
        "the config adapter never imports package-lock.json"
    );
    assert_eq!(
        file_at(&store, &adapter, "node_modules/package.json"),
        None,
        "caches are never imported"
    );
    let ws = workspace_dir(work.path(), "main");
    assert!(ws.join("node_modules/.cache").is_dir());

    let remove = InstallPackagesRequest {
        message: Some("chore: drop left-pad".to_string()),
        ..request(DepsAction::Remove, &["left-pad"])
    };
    let removed =
        run_install_packages(&mut store, &adapter, &remove, &ctx(work.path(), &runner)).unwrap();
    assert_eq!(removed.updated_files, strings(&["package.json"]));
    assert_eq!(removed.untracked_files, strings(&["package-lock.json"]));
    let removed_id = removed.commit_id.clone().unwrap();
    let commit = store.get_commit(&removed_id).unwrap();
    assert_eq!(commit.parents, vec![added_id]);
    assert_eq!(commit.message.as_deref(), Some("chore: drop left-pad"));
    let manifest = file_at(&store, &adapter, "package.json").unwrap();
    assert!(
        !manifest.contains("left-pad") && manifest.contains("@types/node"),
        "{manifest}"
    );
    let lock = fs::read_to_string(ws.join("package-lock.json")).unwrap();
    assert!(
        lock.contains("@types/node") && !lock.contains("left-pad"),
        "the workspace keeps the lockfile between runs: {lock}"
    );
    assert!(
        ws.join("node_modules/.cache").is_dir(),
        "the dependency cache persists across runs"
    );

    let synced = run_install_packages(
        &mut store,
        &adapter,
        &request(DepsAction::Sync, &[]),
        &ctx(work.path(), &runner),
    )
    .unwrap();
    assert_eq!(synced.commit_id, None);
    assert!(synced.updated_files.is_empty() && synced.untracked_files.is_empty());
    assert_eq!(store.get_ref("main").unwrap(), removed_id);
    assert_eq!(runner.calls(), 3);
}

#[test]
fn pnpm_lockfile_is_committed_with_the_manifest() {
    let adapter = router();
    let mut store = seeded_store(&adapter);
    let work = ScratchDir::create().unwrap();
    let runner = FakeJs::default();
    let add = InstallPackagesRequest {
        manager: Some(PackageManager::Pnpm),
        dev: true,
        ..request(DepsAction::Add, &["@scope/pkg@^1.2.3"])
    };
    let added =
        run_install_packages(&mut store, &adapter, &add, &ctx(work.path(), &runner)).unwrap();
    assert_eq!(
        added.command,
        strings(&[
            "pnpm",
            "add",
            "--ignore-scripts",
            "--save-dev",
            "@scope/pkg@^1.2.3"
        ])
    );
    assert_eq!(
        added.updated_files,
        strings(&["package.json", "pnpm-lock.yaml"])
    );
    assert!(added.untracked_files.is_empty());
    let commit = store.get_commit(&added.commit_id.unwrap()).unwrap();
    assert_eq!(
        commit.message.as_deref(),
        Some("deps: add @scope/pkg@^1.2.3 (pnpm)")
    );
    let lock = file_at(&store, &adapter, "pnpm-lock.yaml").unwrap();
    assert!(lock.contains("'@scope/pkg': '^1.2.3'"), "{lock}");
    let manifest = file_at(&store, &adapter, "package.json").unwrap();
    assert!(manifest.contains("@scope/pkg"), "{manifest}");
}

/// Land `files` on `main` as one commit by another agent (re-imported paths replace the
/// head's container and members). Returns the new head.
fn advance_main(
    store: &mut SqliteStore,
    adapter: &RouterAdapter,
    files: &[(&str, &str)],
) -> String {
    let src = ScratchDir::create().unwrap();
    for (path, text) in files {
        let dst = src.path().join(path);
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::write(dst, text).unwrap();
    }
    let rels: Vec<String> = files.iter().map(|(path, _)| (*path).to_string()).collect();
    let partial = adapter
        .import_files(&src.path().to_string_lossy(), &rels)
        .unwrap();
    let head = store.get_commit(&store.get_ref("main").unwrap()).unwrap();
    let snap = store.get_snapshot(&head.snapshot_id).unwrap();
    let mut symbols = snap.symbols.clone();
    let mut containers = snap.containers.clone();
    for ctr in partial.containers.values() {
        if let Some(old) = snap
            .containers
            .values()
            .find(|c| c.path_meta == ctr.path_meta)
        {
            for sid in &old.members {
                symbols.remove(sid);
            }
            containers.remove(&old.container_id);
        }
    }
    symbols.extend(partial.symbols);
    containers.extend(partial.containers);
    let next = Snapshot::from_maps(symbols, containers);
    let commit = Commit::new(
        vec![head.commit_id.clone()],
        next.snapshot_id.clone(),
        "other-agent",
        head.seq + 1,
        BTreeSet::new(),
    );
    commit_snapshot_onto(store, "main", Some((&head, &snap)), next, commit)
        .unwrap()
        .commit_id
}

#[test]
fn a_branch_that_moved_during_the_run_is_rebased_onto_unless_a_manifest_changed() {
    let adapter = router();
    let mut store = seeded_store(&adapter);
    let work = ScratchDir::create().unwrap();
    let runner = FakeJs::default();
    let cx = ctx(work.path(), &runner);

    let add = request(DepsAction::Add, &["left-pad@^1.3.0"]);
    let prepared = prepare_install(&store, &adapter, &add, &cx).unwrap();
    assert_eq!(prepared.manager(), PackageManager::Npm);
    assert_eq!(prepared.branch(), "main");
    let ran = prepared.run(&cx).unwrap();
    let moved = advance_main(
        &mut store,
        &adapter,
        &[("config/app.json", "{\"debug\": true}\n")],
    );
    let result = ran.commit(&mut store, &adapter, &cx).unwrap();
    let commit = store.get_commit(&result.commit_id.unwrap()).unwrap();
    assert_eq!(commit.parents, vec![moved], "rebased onto the moved head");
    assert!(
        file_at(&store, &adapter, "package.json")
            .unwrap()
            .contains("left-pad")
    );
    assert!(
        file_at(&store, &adapter, "config/app.json").is_some(),
        "the concurrent commit is kept"
    );

    let zod = request(DepsAction::Add, &["zod@3"]);
    let ran = prepare_install(&store, &adapter, &zod, &cx)
        .unwrap()
        .run(&cx)
        .unwrap();
    let head = advance_main(&mut store, &adapter, &[("package.json", SEED_MANIFEST)]);
    let err = ran.commit(&mut store, &adapter, &cx).unwrap_err();
    assert_eq!(err.code, DepsErrorCode::Conflict);
    assert!(err.to_string().contains("conflict"), "{err}");
    assert_eq!(store.get_ref("main").unwrap(), head, "nothing landed");
}

#[test]
fn failed_hostile_or_stale_runs_commit_nothing() {
    let adapter = router();
    let mut store = seeded_store(&adapter);
    let work = ScratchDir::create().unwrap();
    let head = store.get_ref("main").unwrap();
    let add = request(DepsAction::Add, &["left-pad"]);

    let failing = FakeJs {
        fail: true,
        ..FakeJs::default()
    };
    let err =
        run_install_packages(&mut store, &adapter, &add, &ctx(work.path(), &failing)).unwrap_err();
    assert_eq!(err.code, DepsErrorCode::CommandFailed);
    assert!(
        err.message.contains("exit code 1") && err.message.contains("npm ERR! 404"),
        "{err}"
    );
    assert_eq!(store.get_ref("main").unwrap(), head);

    let runner = FakeJs::default();
    let hostile = request(DepsAction::Add, &["--registry=https://evil.example"]);
    let err = run_install_packages(&mut store, &adapter, &hostile, &ctx(work.path(), &runner))
        .unwrap_err();
    assert_eq!(err.code, DepsErrorCode::InvalidPackage);
    let missing = InstallPackagesRequest {
        branch: Some("no-such-branch".to_string()),
        ..request(DepsAction::Sync, &[])
    };
    let err = run_install_packages(&mut store, &adapter, &missing, &ctx(work.path(), &runner))
        .unwrap_err();
    assert_eq!(err.code, DepsErrorCode::BranchNotFound);
    assert!(err.to_string().contains("not found"), "{err}");
    assert_eq!(runner.calls(), 0, "rejected before running anything");

    // Lockfiles left behind by an earlier run: an importable one nobody projected is
    // dropped, one the adapters never import stays as the manager's resolution state.
    let ws = workspace_dir(work.path(), "main");
    fs::write(ws.join("pnpm-lock.yaml"), "stale: true\n").unwrap();
    fs::write(ws.join("package-lock.json"), "{\"stale\": true}\n").unwrap();
    let synced = install_packages_tool(
        &mut store,
        &adapter,
        &json!({ "action": "sync" }),
        &ctx(work.path(), &runner),
    )
    .unwrap();
    assert_eq!(synced["commit_id"], Value::Null);
    assert_eq!(synced["updated_files"], json!([]));
    assert_eq!(synced["untracked_files"], json!([]));
    assert_eq!(synced["manager"], "npm");
    assert!(!ws.join("pnpm-lock.yaml").exists());
    assert!(ws.join("package-lock.json").exists());
    assert_eq!(store.get_ref("main").unwrap(), head);

    let busy = WorkspaceGuard::acquire(&ws).unwrap();
    let err = run_install_packages(
        &mut store,
        &adapter,
        &request(DepsAction::Sync, &[]),
        &ctx(work.path(), &runner),
    )
    .unwrap_err();
    assert_eq!(err.code, DepsErrorCode::Conflict);
    drop(busy);
}

#[test]
fn tool_schema_and_params_round_trip() {
    let schema = install_packages_tool_schema();
    assert_eq!(schema["name"], "install_packages");
    let managers = schema["inputSchema"]["properties"]["manager"]["enum"]
        .as_array()
        .unwrap();
    assert_eq!(managers.len(), PackageManager::ALL.len());
    for manager in PackageManager::ALL {
        assert!(managers.contains(&json!(manager.as_str())));
        assert_eq!(
            serde_json::to_value(manager).unwrap(),
            json!(manager.as_str())
        );
    }
    let parsed = parse_install_packages_params(&json!({
        "action": "add",
        "packages": ["serde@1.0"],
        "dev": true,
        "manager": "cargo",
        "branch": "feat/x",
        "message": "deps: serde"
    }))
    .unwrap();
    assert_eq!(parsed.action, DepsAction::Add);
    assert_eq!(parsed.manager, Some(PackageManager::Cargo));
    assert_eq!(parsed.branch.as_deref(), Some("feat/x"));
    assert!(parsed.dev);
    let back = serde_json::to_value(&parsed).unwrap();
    assert_eq!(parse_install_packages_params(&back).unwrap(), parsed);
    assert_eq!(
        parse_install_packages_params(&Value::Null).unwrap().action,
        DepsAction::Sync
    );
    for bad in [
        json!({ "action": "add" }),
        json!({ "action": "sync", "shell": "sh -c id" }),
        json!({ "action": "upgrade" }),
        json!({ "action": "sync", "manager": "gem" }),
        json!([]),
        json!("sync"),
    ] {
        assert_eq!(
            parse_install_packages_params(&bad).unwrap_err().code,
            DepsErrorCode::InvalidRequest,
            "{bad}"
        );
    }
}

#[test]
fn workspaces_are_per_branch_and_outside_names_are_sanitized() {
    let base = Path::new("/work");
    let main = workspace_dir(base, "main");
    assert!(main.starts_with("/work/deps-workspace"));
    assert_ne!(workspace_dir(base, "feat/x"), workspace_dir(base, "feat-x"));
    let name = slug("../../etc");
    assert!(!name.contains('/') && !name.contains(".."), "{name}");
    assert_eq!(tail_str("héllo", 4), "llo");
    assert_eq!(tail_text(b"abcdef", 3), "def");
}

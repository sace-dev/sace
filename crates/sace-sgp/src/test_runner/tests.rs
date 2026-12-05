use super::*;

// Unix only: process groups and `kill` exist only there.
#[cfg(all(test, unix))]
mod unix_tests {
    use super::{ScratchDir, TestRunSpec, spawn_and_wait};
    use std::process::Stdio;
    use std::time::Duration;

    fn run_batch(params: &serde_json::Value) -> Result<super::TestRunReport, String> {
        let (mut store, _) =
            sace_engine::MemoryStore::init_with_root(sace_model::Snapshot::default(), "main");
        let server = crate::SgpServer::new(0, 0);
        let adapter = sace_adapter_text::TextAdapter::new();
        server
            .prepare_run_tests(&mut store, &adapter, params)?
            .run(&adapter)
    }

    #[test]
    fn compound_commands_share_the_projected_workspace() {
        let report = run_batch(&serde_json::json!({
            "commands": [["sh", "-c", "printf shared > marker"], ["cat", "marker"]],
        }))
        .unwrap();
        assert!(report.passed);
        assert_eq!(report.exit_code, Some(0));
        let value = serde_json::to_value(report).unwrap();
        let commands = value["commands"].as_array().unwrap();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[1]["stdout"], "shared");
    }

    #[test]
    fn compound_commands_stop_on_first_failure_by_default() {
        let report = run_batch(&serde_json::json!({
            "commands": [["sh", "-c", "exit 7"], ["echo", "skipped"]],
        }))
        .unwrap();
        assert!(!report.passed);
        assert_eq!(report.exit_code, Some(7));
        let value = serde_json::to_value(report).unwrap();
        assert_eq!(value["commands"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn compound_commands_can_continue_after_failure() {
        let report = run_batch(&serde_json::json!({
            "commands": [["sh", "-c", "exit 7"], ["echo", "ran"]],
            "fail_fast": false,
        }))
        .unwrap();
        assert!(!report.passed);
        assert_eq!(report.exit_code, Some(7));
        let value = serde_json::to_value(report).unwrap();
        assert_eq!(value["commands"][1]["stdout"], "ran\n");
    }

    #[test]
    fn compound_commands_reject_invalid_or_conflicting_input() {
        use serde_json::json;

        for input in [
            json!({"commands": []}),
            json!({"commands": [[]]}),
            json!({"commands": [[" "]]}),
            json!({"commands": [["echo", 5]]}),
            json!({"commands": vec![vec!["echo"]; 17]}),
            json!({"commands": [["echo"]], "command": "echo"}),
            json!({"commands": [["echo"]], "suite": "unit"}),
            json!({"commands": [["echo"]], "args": ["extra"]}),
            json!({"commands": [["echo"]], "fail_fast": "false"}),
        ] {
            let error = run_batch(&input).unwrap_err();
            assert!(
                error.contains("`commands`") || error.contains("`fail_fast`"),
                "{input}: {error}"
            );
        }
    }

    #[test]
    fn kill_group_args_use_the_posix_signal_name_and_end_of_options() {
        assert_eq!(
            super::kill_group_args(4242),
            ["-s", "KILL", "--", "-4242"].map(String::from)
        );
    }

    /// `true` while `pid` still exists (a zombie counts until its new parent reaps it).
    fn pid_alive(pid: &str) -> bool {
        sace_host::command("kill")
            .args(["-0", pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn timeout_kills_the_whole_process_group_including_background_grandchildren() {
        let dir = ScratchDir::create().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        // The background `sleep` is a grandchild in the child's process group holding both pipes.
        let script = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
        let spec = TestRunSpec {
            command: "sh".to_string(),
            args: vec!["-c".to_string(), script],
            timeout_ms: 500,
            max_output_bytes: 4096,
            env: Vec::new(),
            cwd: None,
            config: super::TestRunConfig::default(),
            sandbox: crate::repo_config::SandboxSection::default(),
            deps_workspace: None,
        };
        let outcome = spawn_and_wait(&spec, dir.path(), None).unwrap();
        assert!(outcome.timed_out);
        assert!(!outcome.success);
        assert_eq!(outcome.exit_code, None);
        assert!(
            !outcome.truncated,
            "readers hit EOF only once every holder of the pipes (the grandchild) is dead"
        );
        let pid = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .to_string();
        assert!(!pid.is_empty());
        let mut alive = pid_alive(&pid);
        for _ in 0..100 {
            if !alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
            alive = pid_alive(&pid);
        }
        assert!(!alive, "grandchild {pid} survived the run_tests timeout");
    }
}

#[cfg(all(test, windows))]
mod windows_kill_tests {
    use super::{ScratchDir, TestRunSpec, spawn_and_wait};
    use std::process::Stdio;
    use std::time::Duration;

    /// `true` while `pid` is listed by `tasklist`.
    fn pid_alive(pid: &str) -> bool {
        sace_host::command("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\"")))
    }

    #[test]
    fn timeout_kills_the_whole_process_tree_including_grandchildren() {
        let dir = ScratchDir::create().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        // `ping` is a grandchild that inherits the child's stdio pipes, like the Unix test's
        // background `sleep`.
        let script = format!(
            "$p = Start-Process -FilePath ping.exe -ArgumentList '-n','60','127.0.0.1' \
             -PassThru -NoNewWindow; Set-Content -LiteralPath '{}' -Value $p.Id; \
             Wait-Process -Id $p.Id",
            pid_file.display()
        );
        let spec = TestRunSpec {
            command: "powershell".to_string(),
            args: vec!["-NoProfile".to_string(), "-Command".to_string(), script],
            timeout_ms: 8_000,
            max_output_bytes: 4096,
            env: Vec::new(),
            cwd: None,
            config: super::TestRunConfig::default(),
            deps_workspace: None,
            sandbox: Default::default(),
        };
        let outcome = spawn_and_wait(&spec, dir.path(), None).unwrap();
        assert!(outcome.timed_out, "{}", outcome.stderr);
        assert!(!outcome.success);
        assert_eq!(outcome.exit_code, None);
        assert!(
            !outcome.truncated,
            "readers hit EOF only once every holder of the pipes (the grandchild) is dead"
        );
        let pid = std::fs::read_to_string(&pid_file)
            .expect("the grandchild started before the timeout")
            .trim()
            .to_string();
        assert!(!pid.is_empty());
        let mut alive = pid_alive(&pid);
        for _ in 0..100 {
            if !alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
            alive = pid_alive(&pid);
        }
        assert!(!alive, "grandchild {pid} survived the run_tests timeout");
    }
}

// Write isolation of the sparse overlay (Unix: symlinks, `sh`, inode numbers).
#[cfg(all(test, unix))]
mod isolation_tests {
    use super::{
        COPY_MAX_BYTES, LARGE_COPY_BUDGET_BYTES, Overlay, ScratchDir, TestRunSpec, spawn_and_wait,
        write_new_file,
    };
    use std::collections::BTreeSet;
    use std::fs;
    use std::os::unix::fs::MetadataExt as _;
    use std::path::Path;

    fn put(root: &Path, rel: &str, text: &str) -> std::io::Result<()> {
        let p = root.join(rel);
        if let Some(dir) = p.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(p, text)
    }

    /// A file above [`COPY_MAX_BYTES`] (sparse: no bytes written).
    fn put_large(root: &Path, rel: &str) -> std::io::Result<u64> {
        let len = COPY_MAX_BYTES + 4096;
        fs::File::create(root.join(rel))?.set_len(len)?;
        Ok(len)
    }

    fn touched(dirs: &[&str]) -> BTreeSet<String> {
        dirs.iter().map(ToString::to_string).collect()
    }

    fn sh(ws: &Path, script: &str) -> Result<super::Outcome, String> {
        let spec = TestRunSpec::new("sh", vec!["-c".to_string(), script.to_string()], None, None);
        spawn_and_wait(&spec, ws, None)
    }

    #[test]
    fn overwriting_untouched_siblings_of_an_edited_file_never_mutates_repo_root() {
        let repo = ScratchDir::create().unwrap();
        let root = repo.path();
        put(root, "pkg/package.json", "{}\n").unwrap();
        put(root, "pkg/src/edited.ts", "export const a = 1;\n").unwrap();
        put(root, "pkg/src/sibling.ts", "export const b = 2;\n").unwrap();
        put(root, "pkg/src/notes.txt", "notes\n").unwrap();
        put(root, "pkg/src/fixture.json", "{\"k\":1}\n").unwrap();
        let big_len = put_large(root, "pkg/src/big.bin").unwrap();
        put(root, "docs/readme.md", "# docs\n").unwrap();
        let ws = ScratchDir::create().unwrap();
        let owned: BTreeSet<&str> = ["pkg/src/edited.ts"].into();
        let sources: BTreeSet<&str> = ["pkg/src/edited.ts", "pkg/src/sibling.ts"].into();
        let mut overlay = Overlay::default();
        overlay
            .walk(
                root,
                "",
                ws.path(),
                &touched(&["", "pkg", "pkg/src"]),
                &owned,
                &sources,
            )
            .unwrap();
        write_new_file(ws.path(), "pkg/src/edited.ts", "export const a = 2;\n").unwrap();
        // Every sibling is its own inode: nothing in a touched dir is linked to repo_root.
        assert_eq!(overlay.hardlinked_files, 0);
        assert_eq!((overlay.cloned_files, overlay.copied_files), (2, 3));
        assert_eq!(overlay.cloned_bytes, big_len + 20);
        for rel in ["pkg/src/sibling.ts", "pkg/src/notes.txt", "pkg/src/big.bin"] {
            let (a, b) = (root.join(rel), ws.path().join(rel));
            let (ma, mb) = (fs::metadata(&a).unwrap(), fs::symlink_metadata(&b).unwrap());
            assert!(mb.file_type().is_file(), "{rel} is not a regular file");
            assert_ne!(
                (ma.dev(), ma.ino()),
                (mb.dev(), mb.ino()),
                "{rel} shares its inode"
            );
        }
        // A misbehaving test: truncating overwrite, append, in-place rewrite, rename + delete.
        let out = sh(
            ws.path(),
            "set -e; cd pkg/src; printf HACKED > sibling.ts; printf X >> notes.txt; \
             printf Z | dd of=big.bin bs=1 seek=0 conv=notrunc 2>/dev/null; \
             printf Q | dd of=fixture.json bs=1 seek=1 conv=notrunc 2>/dev/null; \
             rm -f ../package.json; \
             cat edited.ts; echo WROTE",
        )
        .unwrap();
        assert!(out.success, "{}{}", out.stdout, out.stderr);
        assert!(out.stdout.contains("a = 2") && out.stdout.contains("WROTE"));
        assert_eq!(
            fs::read_to_string(root.join("pkg/src/sibling.ts")).unwrap(),
            "export const b = 2;\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("pkg/src/notes.txt")).unwrap(),
            "notes\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("pkg/src/fixture.json")).unwrap(),
            "{\"k\":1}\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("pkg/src/edited.ts")).unwrap(),
            "export const a = 1;\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("pkg/package.json")).unwrap(),
            "{}\n"
        );
        let big = fs::read(root.join("pkg/src/big.bin")).unwrap();
        assert_eq!(u64::try_from(big.len()).unwrap(), big_len);
        assert!(
            big.iter().all(|b| *b == 0),
            "big.bin was rewritten in place"
        );
    }

    #[test]
    fn tracked_build_inputs_are_isolated_in_full_delta_and_stable_overlays() {
        use super::{
            Materialization, ScaffoldCaps, Snapshot, WarmSlot, materialize, materialize_slot,
        };
        use std::collections::BTreeMap;
        use std::os::unix::fs::PermissionsExt as _;

        let repo = ScratchDir::create().unwrap();
        let root = repo.path();
        let git = |args: &[&str]| {
            let output = sace_host::command("git")
                .args(args)
                .current_dir(root)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git(&["init", "-q"]);
        put(root, "pkg/Cargo.toml", "[package]\nname = \"fixture\"\n").unwrap();
        put(root, "pkg/src/lib.rs", "pub const A: i32 = 1;\n").unwrap();
        put(root, "pkg/ui/dist/app.js", "pinned asset\n").unwrap();
        put(
            root,
            "pkg/dist/default.js",
            "a tracked asset in an untouched build directory\n",
        )
        .unwrap();
        put(root, "pkg/ui/dist/staged.js", "checkout version\n").unwrap();
        put(root, "pkg/ui/dist/deleted.js", "obsolete asset\n").unwrap();
        let binary = root.join("pkg/ui/dist/image.bin");
        fs::write(&binary, b"\0\xff\x42").unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        sace_host::link_any(Path::new("app.js"), &root.join("pkg/ui/dist/linked.js")).unwrap();
        git(&["-c", "core.filemode=true", "add", "pkg"]);
        git(&[
            "-c",
            "user.name=Workspace Test",
            "-c",
            "user.email=workspace@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "Tracked fixture",
        ]);
        put(root, "pkg/ui/dist/app.js", "working-tree artifact\n").unwrap();
        put(root, "pkg/ui/dist/index-only.js", "user staged artifact\n").unwrap();
        git(&["add", "pkg/ui/dist/app.js", "pkg/ui/dist/index-only.js"]);
        put(root, "pkg/ui/dist/untracked.js", "generated output\n").unwrap();

        let files = BTreeMap::from([
            (
                "pkg/src/lib.rs".to_string(),
                "pub const A: i32 = 2;\n".to_string(),
            ),
            (
                "pkg/ui/dist/staged.js".to_string(),
                "staged version\n".to_string(),
            ),
        ]);
        let deleted = BTreeSet::from(["pkg/ui/dist/deleted.js"]);
        let sources = BTreeSet::from(["pkg/src/lib.rs".to_string()]);
        let assert_workspace = |ws: &Path| {
            assert_eq!(
                fs::read(ws.join("pkg/dist/default.js")).unwrap(),
                b"a tracked asset in an untouched build directory\n"
            );
            assert_eq!(
                fs::read(ws.join("pkg/ui/dist/app.js")).unwrap(),
                b"pinned asset\n"
            );
            assert_eq!(
                fs::read(ws.join("pkg/ui/dist/staged.js")).unwrap(),
                b"staged version\n"
            );
            assert_eq!(
                fs::read(ws.join("pkg/ui/dist/image.bin")).unwrap(),
                b"\0\xff\x42"
            );
            assert_ne!(
                fs::metadata(ws.join("pkg/ui/dist/image.bin"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o111,
                0
            );
            for absent in ["deleted.js", "untracked.js", "linked.js", "index-only.js"] {
                assert!(
                    fs::symlink_metadata(ws.join("pkg/ui/dist").join(absent)).is_err(),
                    "{absent} leaked into projection"
                );
            }
            assert!(
                fs::symlink_metadata(ws.join("pkg/ui/dist"))
                    .unwrap()
                    .is_dir()
            );
        };
        for delta in [false, true] {
            let plan = Materialization {
                snapshot: Snapshot::default(),
                project: None,
                deleted_paths: BTreeSet::new(),
                source_paths: sources.clone(),
                delta,
                note: None,
            };
            let scratch = ScratchDir::create().unwrap();
            materialize(
                Some(root),
                &plan,
                &files,
                &deleted,
                scratch.path(),
                &BTreeSet::new(),
                Overlay::default(),
            )
            .unwrap();
            assert_workspace(scratch.path());

            let slot = ScratchDir::create().unwrap();
            let warm = WarmSlot::default();
            let run = |warm: Option<&WarmSlot>| {
                let sandbox = crate::repo_config::SandboxSection::default();
                materialize_slot(
                    slot.path(),
                    Some(root),
                    &plan,
                    &files,
                    &deleted,
                    super::warm_slot::OverlayOpts {
                        caps: ScaffoldCaps::default(),
                        sandbox: &sandbox,
                        deps_workspace: None,
                        adapter: None,
                    },
                    warm,
                )
                .unwrap()
            };
            let cold = run(Some(&warm));
            assert_eq!(cold.sync.state, "cold");
            assert_workspace(&cold.workspace);
            let repeated = run(Some(&warm));
            assert_eq!(repeated.sync.state, "warm");
            assert_workspace(&repeated.workspace);

            let dist = slot.path().join("pkg/ui/dist");
            fs::write(dist.join("app.js"), "modified in test\n").unwrap();
            put(slot.path(), "pkg/ui/dist/untracked.js", "from old run\n").unwrap();
            assert_workspace(&run(Some(&warm)).workspace);

            // A test can replace a build directory with a link. Repair the directory
            // before writing any asset, then sweep stale entries inside it.
            fs::remove_dir_all(&dist).unwrap();
            sace_host::link_any(&root.join("pkg/ui/dist"), &dist).unwrap();
            assert_workspace(&run(Some(&warm)).workspace);

            // A cold resync must also restore executable mode when bytes are unchanged.
            let binary = dist.join("image.bin");
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o644)).unwrap();
            assert_workspace(&run(None).workspace);
        }
        assert_eq!(
            fs::read(root.join("pkg/ui/dist/app.js")).unwrap(),
            b"working-tree artifact\n"
        );
    }

    #[test]
    fn only_over_budget_large_files_are_hard_linked() {
        let repo = ScratchDir::create().unwrap();
        let root = repo.path();
        put(root, "src/lib.ts", "x\n").unwrap();
        put_large(root, "src/huge.bin").unwrap();
        let ws = ScratchDir::create().unwrap();
        let mut overlay = Overlay {
            large_copied_bytes: LARGE_COPY_BUDGET_BYTES,
            ..Overlay::default()
        };
        overlay
            .walk(
                root,
                "",
                ws.path(),
                &touched(&["", "src"]),
                &BTreeSet::new(),
                &["src/lib.ts"].into(),
            )
            .unwrap();
        // The budget is spent: the large file is the (reported) residual hard link.
        assert_eq!(
            (
                overlay.hardlinked_files,
                overlay.cloned_files,
                overlay.copied_files
            ),
            (1, 1, 0)
        );
    }

    #[test]
    fn sparse_overlay_materialization_stays_proportional_to_touched_dirs() {
        let repo = ScratchDir::create().unwrap();
        let root = repo.path();
        put(root, "package.json", "{}\n").unwrap();
        for i in 0..300 {
            put(root, &format!("pkg/src/m{i}.ts"), "export const x = 1;\n").unwrap();
        }
        put(root, "pkg/package.json", "{}\n").unwrap();
        for i in 0..3_000 {
            put(root, &format!("docs/p{}/page{i}.md", i % 30), "# doc\n").unwrap();
        }
        for i in 0..1_000 {
            put(root, &format!("node_modules/d{}/f{i}.js", i % 20), "x\n").unwrap();
        }
        for i in 0..50 {
            put(root, &format!("other/src/o{i}.ts"), "y\n").unwrap();
        }
        let sources: BTreeSet<String> = (0..300).map(|i| format!("pkg/src/m{i}.ts")).collect();
        let sources: BTreeSet<&str> = sources.iter().map(String::as_str).collect();
        let owned: BTreeSet<&str> = ["pkg/src/m0.ts"].into();
        let ws = ScratchDir::create().unwrap();
        let mut overlay = Overlay::default();
        let started = super::wall_clock_now();
        overlay
            .walk(
                root,
                "",
                ws.path(),
                &touched(&["", "pkg", "pkg/src"]),
                &owned,
                &sources,
            )
            .unwrap();
        let ms = super::elapsed_ms(started);
        println!("[sparse-overlay] 300-file touched package + 4,050 untouched files: {ms} ms");
        // Work is O(files of touched dirs): docs / node_modules / other are ONE symlink each.
        assert_eq!(overlay.linked_dirs, 3);
        assert_eq!(overlay.cloned_files, 299);
        assert_eq!(overlay.copied_files, 2);
        assert_eq!(overlay.hardlinked_files, 0);
        for d in ["docs", "node_modules", "other"] {
            assert!(
                fs::symlink_metadata(ws.path().join(d))
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
        assert!(ms < 2_000, "sparse overlay took {ms} ms");
    }
}

mod affected_runner_tests {
    use super::{ImpactRun, ScratchDir, TestRunSpec, apply_impact_plan_in};
    use crate::runner_impact::{ImpactTestPlan, ImpactedTest};
    use std::fs;
    use std::path::Path;

    /// An impact plan selecting `(path, runner, kind, name)` tests.
    fn plan(tests: &[(&str, &str, &str, &str)]) -> ImpactTestPlan {
        let mut plan = ImpactTestPlan {
            visited_symbols: 7,
            ..ImpactTestPlan::default()
        };
        for (path, runner, kind, name) in tests {
            plan.tests.push(ImpactedTest {
                symbol_id: format!("s:{path}:{name}"),
                name: (*name).to_string(),
                kind: (*kind).to_string(),
                language: "x".to_string(),
                container_id: format!("c:{path}"),
                path: (*path).to_string(),
                runner: (*runner).to_string(),
                filters: vec![(*name).to_string()],
                depth: 1,
            });
        }
        plan
    }

    fn spec(command: &str, args: &[&str]) -> TestRunSpec {
        TestRunSpec::new(
            command,
            args.iter().map(ToString::to_string).collect(),
            None,
            None,
        )
    }

    fn run(
        command: &str,
        args: &[&str],
        plan: &ImpactTestPlan,
        root: Option<&Path>,
    ) -> (Vec<String>, ImpactRun) {
        let (s, r) = apply_impact_plan_in(spec(command, args), plan, root);
        (s.args, r)
    }

    fn put(root: &Path, rel: &str, text: &str) -> std::io::Result<()> {
        let p = root.join(rel);
        if let Some(dir) = p.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(p, text)
    }

    /// The run kept the FULL command; its note contains `why`.
    fn assert_full(out: &(Vec<String>, ImpactRun), args: &[&str], why: &str) {
        assert_eq!(out.0, args, "{:?}", out.1);
        assert!(out.1.tests.is_none(), "{:?}", out.1);
        let note = out.1.note.clone().unwrap_or_default();
        assert!(
            note.contains("ran the FULL command") && note.contains(why),
            "{note}"
        );
    }

    fn js_plan() -> ImpactTestPlan {
        plan(&[
            ("src/a.test.ts", "node", "test", "adds"),
            ("src/ui/b.spec.tsx", "node", "test", "renders"),
        ])
    }

    #[test]
    fn vitest_direct_and_launcher_forms_append_impacted_test_files() {
        let p = js_plan();
        let (args, r) = run("vitest", &["run"], &p, None);
        assert_eq!(args, ["run", "src/a.test.ts", "src/ui/b.spec.tsx"]);
        assert_eq!(
            r.tests.as_deref(),
            Some(&["src/a.test.ts".to_string(), "src/ui/b.spec.tsx".to_string()][..])
        );
        assert!(r.note.unwrap().contains("2 impacted `vitest` test file(s)"));
        let (args, _) = run("npx", &["vitest", "run", "--reporter", "dot"], &p, None);
        assert_eq!(
            args,
            [
                "vitest",
                "run",
                "--reporter",
                "dot",
                "src/a.test.ts",
                "src/ui/b.spec.tsx"
            ]
        );
        let (args, _) = run("pnpm", &["exec", "vitest", "run"], &p, None);
        assert_eq!(args[..3], ["exec", "vitest", "run"]);
        let (args, _) = run("./node_modules/.bin/vitest", &[], &p, None);
        assert_eq!(args, ["src/a.test.ts", "src/ui/b.spec.tsx"]);
    }

    #[test]
    fn vitest_monorepo_package_runs_only_its_own_impacted_files() {
        let p = plan(&[
            ("packages/web/src/x.test.ts", "node", "test", "x"),
            ("packages/api/src/y.test.ts", "node", "test", "y"),
        ]);
        let (args, r) = run("pnpm", &["-C", "packages/web", "vitest", "run"], &p, None);
        assert_eq!(
            args,
            ["-C", "packages/web", "vitest", "run", "src/x.test.ts"]
        );
        assert_eq!(r.tests.as_deref(), Some(&["src/x.test.ts".to_string()][..]));
        let out = run("pnpm", &["--dir=packages/docs", "vitest", "run"], &p, None);
        assert_full(
            &out,
            &["--dir=packages/docs", "vitest", "run"],
            "no impacted `vitest`",
        );
        // Workspace filters would need a package scan: run in full.
        let out = run("pnpm", &["--filter", "web", "test"], &p, None);
        assert_full(&out, &["--filter", "web", "test"], "workspace filters");
    }

    #[test]
    fn vitest_package_json_scripts_and_custom_wrappers_are_narrowed() {
        let repo = ScratchDir::create().unwrap();
        let root = repo.path();
        put(
            root,
            "package.json",
            r#"{ "scripts": { "test": "tsc -b && vitest run --coverage",
                 "dad-test": "cross-env TZ=UTC vitest", "lint": "eslint .",
                 "e2e": "vitest run && echo done" } }"#,
        )
        .unwrap();
        put(
            root,
            "packages/web/package.json",
            r#"{ "name": "web", "scripts": { "test": "vitest run" } }"#,
        )
        .unwrap();
        let p = plan(&[
            ("src/a.test.ts", "node", "test", "a"),
            ("packages/web/src/w.test.tsx", "node", "test", "w"),
        ]);
        let r = Some(root);
        let (args, _) = run("npm", &["test"], &p, r);
        assert_eq!(
            args,
            ["test", "--", "packages/web/src/w.test.tsx", "src/a.test.ts"]
        );
        let (args, _) = run("npm", &["run", "test", "--", "--reporter=dot"], &p, r);
        assert_eq!(
            args,
            [
                "run",
                "test",
                "--",
                "--reporter=dot",
                "packages/web/src/w.test.tsx",
                "src/a.test.ts"
            ]
        );
        let (args, _) = run("pnpm", &["dad-test"], &p, r);
        assert_eq!(
            args,
            ["dad-test", "packages/web/src/w.test.tsx", "src/a.test.ts"]
        );
        let (args, _) = run("yarn", &["--cwd", "packages/web", "test"], &p, r);
        assert_eq!(args, ["--cwd", "packages/web", "test", "src/w.test.tsx"]);
        // Not a Vitest script / appended args would reach `echo`: the full command.
        let out = run("npm", &["run", "lint"], &p, r);
        assert_full(&out, &["run", "lint"], "not a recognized test runner");
        let out = run("npm", &["run", "e2e"], &p, r);
        assert_full(&out, &["run", "e2e"], "not a recognized test runner");
    }

    #[test]
    fn vitest_never_appends_unsafe_paths_or_overrides_an_explicit_selection() {
        for bad in [
            "src/$(touch pwned).test.ts",
            "src/a b.test.ts",
            "src/`id`.test.ts",
            "src/a;rm -rf.test.ts",
            "-c=evil.test.ts",
        ] {
            let p = plan(&[
                (bad, "node", "test", "t"),
                ("src/ok.test.ts", "node", "test", "o"),
            ]);
            let out = run("npm", &["test"], &p, None);
            // Without repo_root `npm test` cannot read scripts: never narrowed.
            assert_eq!(out.0, ["test"]);
            let out = run("vitest", &["run"], &p, None);
            assert_full(&out, &["run"], "unsafe characters");
        }
        let p = js_plan();
        let out = run("vitest", &["run", "src/only.test.ts"], &p, None);
        assert_full(&out, &["run", "src/only.test.ts"], "already selects");
        let out = run("vitest", &["related", "src/a.ts"], &p, None);
        assert_full(&out, &["related", "src/a.ts"], "not narrowed");
        let out = run("vitest", &["run", "--root", "web"], &p, None);
        assert_full(&out, &["run", "--root", "web"], "moves the Vitest root");
        // A node:test file outside Vitest's default include is never passed as a filter.
        let p = plan(&[("src/__tests__/a.ts", "node", "test", "a")]);
        let out = run("vitest", &["run"], &p, None);
        assert_full(&out, &["run"], "not a Vitest test file");
        // A global configuration edit still requires the original command.
        let mut fb = js_plan();
        fb.fallback_to_full = true;
        fb.fallback_reason = Some("touched `vite.config.ts`".into());
        let out = run("vitest", &["run"], &fb, None);
        assert_full(&out, &["run"], "vite.config.ts");
    }

    #[test]
    fn node_derives_filters_from_tests_without_serialized_suggestions() {
        let p = plan(&[("src/a.test.js", "node", "test", "a")]);
        let (args, result) = run("node", &["--test"], &p, None);
        assert_eq!(args, ["--test", "--test-name-pattern", "a"]);
        assert!(result.tests.is_some());

        let p = plan(&[("src/lib.rs", "cargo", "function", "test_a")]);
        let out = run("node", &["--test"], &p, None);
        assert_full(&out, &["--test"], "no impacted `node` tests");
    }

    #[test]
    fn vitest_script_bodies_are_checked_like_the_callers_arguments() {
        let repo = ScratchDir::create().unwrap();
        let root = repo.path();
        put(
            root,
            "package.json",
            r#"{ "scripts": { "rooted": "vitest run --root web", "unit": "vitest run src/unit",
                 "pass": "NODE_ENV=test vitest run --passWithNoTests",
                 "ok": "NODE_ENV=test vitest run --reporter=dot" } }"#,
        )
        .unwrap();
        let p = js_plan();
        let r = Some(root);
        let out = run("npm", &["run", "rooted"], &p, r);
        assert_full(&out, &["run", "rooted"], "moves the Vitest root");
        let out = run("npm", &["run", "unit"], &p, r);
        assert_full(&out, &["run", "unit"], "already selects `src/unit`");
        let out = run("npm", &["run", "pass"], &p, r);
        assert_full(&out, &["run", "pass"], "--passWithNoTests");
        let out = run("vitest", &["run", "--passWithNoTests"], &p, None);
        assert_full(&out, &["run", "--passWithNoTests"], "--passWithNoTests");
        let (args, _) = run("npm", &["run", "ok"], &p, r);
        assert_eq!(
            args,
            ["run", "ok", "--", "src/a.test.ts", "src/ui/b.spec.tsx"]
        );
    }

    fn nx_repo() -> ScratchDir {
        let repo = ScratchDir::create().unwrap();
        let root = repo.path();
        put(root, "nx.json", "{}").unwrap();
        put(root, "package.json", r#"{ "name": "acme" }"#).unwrap();
        put(root, "libs/ui/project.json", r#"{ "name": "ui" }"#).unwrap();
        put(root, "apps/web/package.json", r#"{ "name": "@acme/web" }"#).unwrap();
        put(root, "libs/bad/project.json", r#"{ "name": "bad;rm" }"#).unwrap();
        repo
    }

    #[test]
    fn nx_affected_run_many_and_single_project_forms() {
        let repo = nx_repo();
        let r = Some(repo.path());
        let p = plan(&[
            ("libs/ui/src/b.test.ts", "node", "test", "b"),
            ("apps/web/src/a.spec.ts", "node", "test", "a"),
        ]);
        let (args, run_) = run(
            "npx",
            &[
                "nx",
                "affected",
                "-t",
                "test",
                "--base=main",
                "--head",
                "HEAD",
                "--parallel=3",
            ],
            &p,
            r,
        );
        assert_eq!(
            args,
            [
                "nx",
                "run-many",
                "-t",
                "test",
                "--parallel=3",
                "--projects=@acme/web,ui"
            ]
        );
        assert!(run_.note.unwrap().contains("rewritten to `nx run-many`"));
        let (args, _) = run("nx", &["affected:test"], &p, r);
        assert_eq!(args, ["run-many", "-t", "test", "--projects=@acme/web,ui"]);
        let (args, _) = run(
            "nx",
            &["run-many", "-t", "test", "--projects=ui,other"],
            &p,
            r,
        );
        assert_eq!(args, ["run-many", "-t", "test", "--projects=ui"]);
        let (args, _) = run("nx", &["run", "ui:test"], &p, r);
        assert_eq!(args, ["run", "ui:test", "--", "src/b.test.ts"]);
        let (args, run_) = run("pnpm", &["nx", "test", "@acme/web"], &p, r);
        assert_eq!(args, ["nx", "test", "@acme/web", "--", "src/a.spec.ts"]);
        assert_eq!(
            run_.tests.as_deref(),
            Some(&["src/a.spec.ts".to_string()][..])
        );
        let out = run("nx", &["run", "docs:test"], &p, r);
        assert_full(&out, &["run", "docs:test"], "no impacted `nx`");
    }

    #[test]
    fn nx_only_narrows_the_test_target() {
        let repo = nx_repo();
        let r = Some(repo.path());
        let p = plan(&[("libs/ui/src/b.test.ts", "node", "test", "b")]);
        for args in [
            &["build", "ui"][..],
            &["run", "ui:lint"],
            &["ui:build"],
            &["affected", "-t", "lint,test"],
            &["affected:build"],
            &["run-many", "--target=build", "--all"],
            &["run-many", "--all"],
        ] {
            let out = run("nx", args, &p, r);
            assert_full(&out, args, "`test`");
        }
        let (args, _) = run("nx", &["run", "ui:test:ci"], &p, r);
        assert_eq!(args, ["run", "ui:test:ci", "--", "src/b.test.ts"]);
        let (args, _) = run("nx", &["run-many", "--targets=test", "--all"], &p, r);
        assert_eq!(args, ["run-many", "--targets=test", "--projects=ui"]);
    }

    #[test]
    fn nx_refuses_unsafe_projects_and_missing_workspaces() {
        let repo = nx_repo();
        let p = plan(&[("libs/bad/src/x.test.ts", "node", "test", "x")]);
        let out = run("nx", &["affected", "-t", "test"], &p, Some(repo.path()));
        assert_full(&out, &["affected", "-t", "test"], "unsafe characters");
        let p = plan(&[("tools/x.test.ts", "node", "test", "x")]);
        let out = run("nx", &["affected", "-t", "test"], &p, Some(repo.path()));
        assert_full(&out, &["affected", "-t", "test"], "no Nx project owns");
        let empty = ScratchDir::create().unwrap();
        let out = run("nx", &["affected", "-t", "test"], &p, Some(empty.path()));
        assert_full(&out, &["affected", "-t", "test"], "no `nx.json`");
        let out = run("nx", &["affected", "-t", "test"], &p, None);
        assert_full(&out, &["affected", "-t", "test"], "no repo_root");
    }

    #[test]
    fn xcodebuild_gets_only_testing_per_impacted_class_or_method() {
        let p = plan(&[
            (
                "App/AppTests/LoginTests.swift",
                "xcode",
                "class",
                "LoginTests",
            ),
            (
                "Tests/CoreTests/ParserTests.swift",
                "xcode",
                "method",
                "ParserTests.testParse",
            ),
            ("src/a.test.ts", "node", "test", "ignored"),
        ]);
        let base = [
            "-scheme",
            "App",
            "-destination",
            "platform=iOS Simulator,name=iPhone 16",
            "test",
        ];
        let (args, r) = run("xcodebuild", &base, &p, None);
        let mut want: Vec<String> = base.iter().map(ToString::to_string).collect();
        want.push("-only-testing:AppTests/LoginTests".into());
        want.push("-only-testing:CoreTests/ParserTests/testParse".into());
        assert_eq!(args, want);
        assert_eq!(r.tests.as_ref().map(Vec::len), Some(2));
        // An unqualified method's class is never guessed from its file name.
        let p = plan(&[("AppTests/FooTests.swift", "xcode", "method", "testFoo")]);
        let out = run("xcodebuild", &["test"], &p, None);
        assert_full(&out, &["test"], "cannot derive the XCTest class");
        let p = plan(&[("AppTests/X.swift", "xcode", "class", "Login;Tests")]);
        let out = run("xcodebuild", &["test"], &p, None);
        assert_full(&out, &["test"], "cannot derive");
        let p = plan(&[("Sources/X.swift", "xcode", "class", "XTests")]);
        let out = run("xcodebuild", &["test"], &p, None);
        assert_full(&out, &["test"], "no `*Tests` target directory");
        let out = run("xcodebuild", &["build"], &p, None);
        assert_full(&out, &["build"], "no `test`");
        let out = run("xcodebuild", &["test", "-only-testing:A/B"], &p, None);
        assert_full(&out, &["test", "-only-testing:A/B"], "already selects");
    }

    fn gradle_repo() -> ScratchDir {
        let repo = ScratchDir::create().unwrap();
        let root = repo.path();
        put(root, "settings.gradle", "include 'app', 'libs:core'").unwrap();
        put(root, "build.gradle", "").unwrap();
        put(root, "app/build.gradle.kts", "").unwrap();
        put(root, "libs/core/build.gradle", "").unwrap();
        repo
    }

    #[test]
    fn gradle_test_task_is_split_per_project_with_tests_filters() {
        let repo = gradle_repo();
        let r = Some(repo.path());
        let p = plan(&[
            (
                "app/src/test/kotlin/com/acme/LoginTest.kt",
                "gradle",
                "class",
                "LoginTest",
            ),
            (
                "libs/core/src/test/java/com/acme/core/ParserTest.java",
                "gradle",
                "method",
                "testParse",
            ),
            ("src/test/java/RootTest.java", "gradle", "class", "RootTest"),
            ("src/a.test.ts", "node", "test", "ignored"),
        ]);
        let (args, run_) = run("./gradlew", &["--offline", "test", "--info"], &p, r);
        assert_eq!(
            args,
            [
                "--offline",
                ":test",
                "--tests",
                "RootTest",
                ":app:test",
                "--tests",
                "com.acme.LoginTest",
                ":libs:core:test",
                "--tests",
                "com.acme.core.ParserTest",
                "--info"
            ]
        );
        assert!(
            run_.note
                .unwrap()
                .contains("3 impacted `gradle` test class(es)")
        );
        let (args, _) = run("gradle", &[":app:test"], &p, r);
        assert_eq!(args, [":app:test", "--tests", "com.acme.LoginTest"]);
        let out = run("gradle", &[":docs:test"], &p, r);
        assert_full(&out, &[":docs:test"], "no impacted `gradle`");
    }

    #[test]
    fn gradle_refuses_ambiguous_or_unsafe_selections() {
        let repo = gradle_repo();
        let r = Some(repo.path());
        let p = plan(&[(
            "app/src/test/kotlin/com/acme/LoginTest.kt",
            "gradle",
            "method",
            "logs_in",
        )]);
        let out = run("gradle", &["test"], &p, r);
        assert_full(&out, &["test"], "cannot derive the test class");
        let p = plan(&[(
            "app/src/test/java/com/ac$me/XTest.java",
            "gradle",
            "class",
            "XTest",
        )]);
        let out = run("gradle", &["test"], &p, r);
        assert_full(&out, &["test"], "non-identifier package");
        let p = plan(&[(
            "tools/src/test/java/a/XTest.java",
            "gradle",
            "class",
            "XTest",
        )]);
        let out = run("gradle", &["test"], &p, r);
        assert_full(&out, &["test"], "no build.gradle");
        let p = plan(&[("app/src/test/java/a/XTest.java", "gradle", "class", "XTest")]);
        let out = run("gradle", &["test", "--tests", "a.Other"], &p, r);
        assert_full(&out, &["test", "--tests", "a.Other"], "already selects");
        let out = run("gradle", &[":app:test", ":libs:core:test"], &p, r);
        assert_full(
            &out,
            &[":app:test", ":libs:core:test"],
            "exactly one `test` task",
        );
        let out = run("gradle", &["build"], &p, r);
        assert_full(&out, &["build"], "exactly one `test` task");
    }
}

mod cargo_target_dir_tests {
    use super::{ScratchDir, TestRunSpec, cargo_target_dir, isolated_cargo_target_dir};

    #[test]
    fn the_spec_env_target_dir_wins_over_the_isolated_default() {
        let temp = ScratchDir::create().unwrap();
        let root = temp.path().join("repo");
        let slot = temp.path().join("slot-1");
        let caller = temp.path().join("caller");
        let plain = TestRunSpec::new("cargo", vec!["test".to_string()], None, None);
        assert_eq!(
            cargo_target_dir(&plain, Some(&root)),
            isolated_cargo_target_dir(Some(&root))
        );
        let slotted = plain.clone().with_default_cargo_target_dir(&slot);
        assert_eq!(cargo_target_dir(&slotted, Some(&root)), slot);

        let mut explicit = plain;
        let key = if cfg!(windows) {
            "cargo_target_dir"
        } else {
            "CARGO_TARGET_DIR"
        };
        explicit
            .env
            .push((key.to_string(), caller.to_string_lossy().into_owned()));
        let explicit = explicit.with_default_cargo_target_dir(&slot);
        assert_eq!(cargo_target_dir(&explicit, Some(&root)), caller);
        assert_eq!(explicit.env.len(), 1);
    }

    #[test]
    fn a_non_absolute_spec_target_dir_uses_the_isolated_default() {
        let mut spec = TestRunSpec::new("cargo", vec!["test".to_string()], None, None)
            .with_default_cargo_target_dir(std::path::Path::new("relative-target"));
        let isolated = isolated_cargo_target_dir(None);
        assert_eq!(cargo_target_dir(&spec, None), isolated);

        if cfg!(windows) {
            spec.env[0].1 = "/t/slot-1".to_string();
            assert_eq!(cargo_target_dir(&spec, None), isolated);
        }
    }
}

mod build_budget_tests {
    use super::{build_niceness, cargo_build_jobs};
    #[cfg(unix)]
    use super::{child_command, program_resolves};

    #[test]
    fn cargo_build_jobs_keeps_explicit_values_and_defaults_from_the_cores() {
        assert_eq!(cargo_build_jobs(Some("3"), Some("9"), Some("12"), 15), "3");
        assert_eq!(cargo_build_jobs(None, Some("9"), Some("12"), 15), "9");
        assert_eq!(cargo_build_jobs(Some(" "), Some("9"), None, 15), "9");
        assert_eq!(cargo_build_jobs(None, None, Some("12"), 15), "12");
        for junk in [None, Some(""), Some("0"), Some("-1"), Some("lots")] {
            assert_eq!(cargo_build_jobs(None, None, junk, 15), "5", "{junk:?}");
        }
        assert_eq!(cargo_build_jobs(None, None, None, 1), "2");
        assert_eq!(cargo_build_jobs(None, None, None, 8), "2");
        assert_eq!(cargo_build_jobs(None, None, None, 64), "6");
    }

    #[test]
    fn build_niceness_defaults_to_ten_and_zero_disables() {
        assert_eq!(build_niceness(None), Some(10));
        assert_eq!(build_niceness(Some("nope")), Some(10));
        assert_eq!(build_niceness(Some("4")), Some(4));
        assert_eq!(build_niceness(Some("99")), Some(19));
        assert_eq!(build_niceness(Some("0")), None);
        assert_eq!(build_niceness(Some("-3")), None);
    }

    // `nice` and `sh` are Unix tools; Windows resolution is covered by `windows_overlay_tests`.
    #[cfg(unix)]
    #[test]
    fn only_a_resolvable_command_is_wrapped_in_nice() {
        let cwd = std::env::temp_dir();
        let path = std::env::var_os("PATH");
        let nice = sace_host::resolve_program(super::NICE_BIN, None);
        let nice = nice.as_deref();
        assert!(program_resolves("sh", &cwd, path.as_deref()));
        assert!(!program_resolves(
            "definitely-not-a-binary-sace",
            &cwd,
            path.as_deref()
        ));
        assert!(!program_resolves("", &cwd, path.as_deref()));
        let missing = child_command(
            "definitely-not-a-binary-sace",
            Some(10),
            nice,
            &cwd,
            path.as_deref(),
        );
        assert_eq!(missing.get_program(), "definitely-not-a-binary-sace");
        let off = child_command("sh", None, nice, &cwd, path.as_deref());
        assert_eq!(off.get_program(), "sh");
        let no_nice = child_command("sh", Some(10), None, &cwd, path.as_deref());
        assert_eq!(no_nice.get_program(), "sh");
        if let Some(nice) = nice {
            let on = child_command("sh", Some(10), Some(nice), &cwd, path.as_deref());
            assert_eq!(on.get_program(), std::path::absolute(nice).unwrap());
            assert_eq!(on.get_args().collect::<Vec<_>>(), ["-n", "10", "sh"]);
        }
    }
}

// Windows sandbox: links of untouched directories, `.cmd` shims and plain working dirs.
#[cfg(all(test, windows))]
mod windows_overlay_tests {
    use super::{
        Overlay, ScratchDir, TestRunSpec, junction, link_any, pathext_program, plain_path,
        spawn_and_wait, strip_verbatim_drive,
    };
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn put(root: &Path, rel: &str, text: &str) -> std::io::Result<()> {
        let p = root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(p, text)
    }

    #[test]
    fn verbatim_drive_paths_become_plain_and_others_are_kept() {
        assert_eq!(strip_verbatim_drive(r"\\?\C:\Users\x"), Some(r"C:\Users\x"));
        assert_eq!(strip_verbatim_drive(r"\\?\UNC\srv\share"), None);
        assert_eq!(strip_verbatim_drive(r"C:\Users\x"), None);
        assert_eq!(
            plain_path(Path::new(r"\\?\D:\repo")),
            PathBuf::from(r"D:\repo")
        );
        let ws = ScratchDir::create().unwrap();
        assert!(
            !ws.path().to_string_lossy().starts_with(r"\\?\"),
            "the sandbox dir is a plain path: {}",
            ws.path().display()
        );
    }

    #[test]
    fn untouched_dirs_are_reachable_and_removing_the_sandbox_keeps_repo_root() {
        let repo = ScratchDir::create().unwrap();
        put(
            repo.path(),
            "node_modules/m/index.js",
            "module.exports = 1;\n",
        )
        .unwrap();
        put(repo.path(), "backend/app.py", "x = 1\n").unwrap();
        put(repo.path(), "README.md", "hi\n").unwrap();
        let ws = ScratchDir::create().unwrap();
        let mut overlay = Overlay::default();
        overlay
            .walk(
                repo.path(),
                "",
                ws.path(),
                &BTreeSet::new(),
                &BTreeSet::new(),
                &BTreeSet::new(),
            )
            .unwrap();
        assert_eq!(overlay.linked_dirs, 2, "backend/ and node_modules/");
        assert_eq!(
            fs::read_to_string(ws.path().join("node_modules/m/index.js")).unwrap(),
            "module.exports = 1;\n"
        );
        assert_eq!(
            fs::read_to_string(ws.path().join("backend/app.py")).unwrap(),
            "x = 1\n"
        );
        drop(ws);
        assert!(repo.path().join("node_modules/m/index.js").is_file());
        assert!(repo.path().join("backend/app.py").is_file());
    }

    #[test]
    fn a_junction_needs_no_privilege_and_its_removal_keeps_the_target() {
        let repo = ScratchDir::create().unwrap();
        put(repo.path(), "pkg/inner.txt", "kept\n").unwrap();
        let ws = ScratchDir::create().unwrap();
        junction(&repo.path().join("pkg"), &ws.path().join("pkg")).unwrap();
        assert!(
            fs::symlink_metadata(ws.path().join("pkg"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(ws.path().join("pkg/inner.txt")).unwrap(),
            "kept\n"
        );
        drop(ws);
        assert_eq!(
            fs::read_to_string(repo.path().join("pkg/inner.txt")).unwrap(),
            "kept\n"
        );
    }

    #[test]
    fn linked_files_and_dangling_targets_never_fail_the_overlay() {
        let repo = ScratchDir::create().unwrap();
        put(repo.path(), "data.txt", "bytes\n").unwrap();
        let ws = ScratchDir::create().unwrap();
        link_any(&repo.path().join("data.txt"), &ws.path().join("data.txt")).unwrap();
        assert_eq!(
            fs::read_to_string(ws.path().join("data.txt")).unwrap(),
            "bytes\n"
        );
        link_any(&repo.path().join("missing"), &ws.path().join("missing")).unwrap();
        assert!(fs::symlink_metadata(ws.path().join("missing")).is_err());
    }

    #[test]
    fn cmd_shims_resolve_through_pathext() {
        let bin = ScratchDir::create().unwrap();
        put(bin.path(), "tool.cmd", "@echo off\r\n").unwrap();
        put(bin.path(), "tool", "#!/bin/sh\n").unwrap();
        put(bin.path(), "both.exe", "").unwrap();
        put(bin.path(), "both.cmd", "").unwrap();
        let path = std::env::join_paths([bin.path()]).unwrap();
        let find = |p: &str| pathext_program(p, bin.path(), Some(&path), None);
        assert_eq!(
            find("tool"),
            Some(bin.path().join("tool.cmd")),
            "never the extensionless sh script"
        );
        assert_eq!(find("TOOL.CMD"), Some(bin.path().join("TOOL.CMD")));
        assert_eq!(
            find("both"),
            Some(bin.path().join("both.exe")),
            "PATHEXT order"
        );
        assert_eq!(
            pathext_program("both", bin.path(), Some(&path), Some(".CMD;.EXE")),
            Some(bin.path().join("both.cmd"))
        );
        assert_eq!(find(r".\tool"), Some(bin.path().join(r".\tool.cmd")));
        assert_eq!(find("absent"), None);
        assert_eq!(find(""), None);
    }

    #[test]
    fn a_cmd_shim_runs_by_bare_name_in_the_plain_sandbox_dir() {
        let bin = ScratchDir::create().unwrap();
        put(
            bin.path(),
            "shim.cmd",
            "@echo off\r\necho arg=%~1\r\necho cwd=%CD%\r\n",
        )
        .unwrap();
        let ws = ScratchDir::create().unwrap();
        let mut path = vec![bin.path().to_path_buf()];
        path.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let mut spec = TestRunSpec::new("shim", vec!["a b".to_string()], Some(30_000), None);
        spec.env = vec![(
            "PATH".to_string(),
            std::env::join_paths(path)
                .unwrap()
                .to_string_lossy()
                .to_string(),
        )];
        let out = spawn_and_wait(&spec, ws.path(), None).unwrap();
        assert!(out.success, "{}", out.stderr);
        assert!(out.stdout.contains("arg=a b"), "{}", out.stdout);
        assert!(
            out.stdout.contains(&format!("cwd={}", ws.path().display())),
            "cmd.exe ran in the sandbox, not C:\\Windows: {}",
            out.stdout
        );
    }
}

// Unix only: `sh`, `ps` and process groups.
#[cfg(all(test, unix))]
mod build_budget_spawn_tests {
    use super::{ScratchDir, TestRunSpec, build_niceness, cargo_build_jobs, spawn_and_wait};

    fn sh(script: &str, env: &[(&str, &str)]) -> Result<super::Outcome, String> {
        let dir = ScratchDir::create()?;
        let mut spec = TestRunSpec::new(
            "sh",
            vec!["-c".to_string(), script.to_string()],
            Some(30_000),
            None,
        );
        spec.env = env
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        spawn_and_wait(&spec, dir.path(), None)
    }

    #[test]
    fn run_tests_children_get_bounded_cargo_jobs_unless_the_caller_set_them() {
        let expected = cargo_build_jobs(
            None,
            std::env::var("CARGO_BUILD_JOBS").ok().as_deref(),
            std::env::var("SACE_CARGO_JOBS").ok().as_deref(),
            std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get),
        );
        let out = sh("printf %s \"$CARGO_BUILD_JOBS\"", &[]).unwrap();
        assert!(out.success, "{}", out.stderr);
        assert_eq!(out.stdout, expected);
        let out = sh(
            "printf %s \"$CARGO_BUILD_JOBS\"",
            &[("CARGO_BUILD_JOBS", "3")],
        )
        .unwrap();
        assert_eq!(out.stdout, "3", "an explicit CARGO_BUILD_JOBS is preserved");
    }

    #[test]
    fn inherited_cargo_config_survives_while_build_metadata_and_tokens_are_scrubbed() {
        const MARKER: &str = "SACE_TEST_CARGO_ENV_CHILD";
        if std::env::var_os(MARKER).is_none() {
            let result = sace_host::command(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "test_runner::tests::build_budget_spawn_tests::inherited_cargo_config_survives_while_build_metadata_and_tokens_are_scrubbed",
                ])
                .env(MARKER, "1")
                .env("CARGO_HTTP_PROXY", "http://proxy.invalid")
                .env("CARGO_REGISTRIES_FOO_INDEX", "https://registry.invalid")
                .env("CARGO_NET_OFFLINE", "true")
                .env("CARGO_PKG_VERSION", "0.0.0")
                .env("CARGO_REGISTRY_TOKEN", "fake-token")
                .env("CARGO_REGISTRIES_FOO_TOKEN", "fake-other-token")
                .output()
                .unwrap();
            let report = String::from_utf8_lossy(&result.stdout);
            assert!(
                result.status.success() && report.contains("1 passed"),
                "{report}"
            );
            return;
        }
        let out = sh(
            concat!(
                "printf '%s\\n' ",
                "\"$CARGO_HTTP_PROXY\" \"$CARGO_REGISTRIES_FOO_INDEX\" \"$CARGO_NET_OFFLINE\" ",
                "\"$CARGO_PKG_VERSION\" \"$CARGO_REGISTRY_TOKEN\" \"$CARGO_REGISTRIES_FOO_TOKEN\""
            ),
            &[],
        )
        .unwrap();
        assert!(out.success, "{}", out.stderr);
        assert_eq!(
            out.stdout,
            "http://proxy.invalid\nhttps://registry.invalid\ntrue\n\n\n\n"
        );
    }

    #[test]
    fn caller_cargo_environment_survives_the_build_environment_scrub() {
        let out = sh(
            concat!(
                "printf '%s\\n' ",
                "\"$CARGO_HTTP_PROXY\" \"$CARGO_REGISTRIES_FOO_INDEX\" \"$CARGO_MANIFEST_DIR\""
            ),
            &[
                ("CARGO_HTTP_PROXY", "http://proxy.invalid"),
                ("CARGO_REGISTRIES_FOO_INDEX", "https://registry.invalid"),
                ("CARGO_MANIFEST_DIR", "/explicit-manifest"),
            ],
        )
        .unwrap();
        assert!(out.success, "{}", out.stderr);
        assert_eq!(
            out.stdout,
            "http://proxy.invalid\nhttps://registry.invalid\n/explicit-manifest\n"
        );
    }

    #[test]
    fn niceness_wrapper_comes_from_the_host_path() {
        use std::os::unix::fs::PermissionsExt as _;

        const MARKER: &str = "SACE_TEST_NICE_PATH_CHILD";
        if std::env::var_os(MARKER).is_some() {
            let dir = ScratchDir::create().unwrap();
            let spec = TestRunSpec::new(
                "/bin/sh",
                vec!["-c".to_string(), "echo child".to_string()],
                Some(30_000),
                None,
            );
            let out = spawn_and_wait(&spec, dir.path(), None).unwrap();
            assert!(out.success, "{}", out.stderr);
            assert_eq!(out.stdout, "path-nice\nchild\n");
            return;
        }

        let bin = ScratchDir::create().unwrap();
        let nice = bin.path().join("nice");
        std::fs::write(&nice, "#!/bin/sh\necho path-nice\nshift 2\nexec \"$@\"\n").unwrap();
        std::fs::set_permissions(&nice, std::fs::Permissions::from_mode(0o755)).unwrap();
        let child = sace_host::command(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "test_runner::tests::build_budget_spawn_tests::niceness_wrapper_comes_from_the_host_path",
            ])
            .env(MARKER, "1")
            .env("PATH", bin.path())
            .env("SACE_BUILD_NICE", "10")
            .output()
            .unwrap();
        let report = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && report.contains("1 passed"),
            "{report}"
        );
    }

    #[test]
    fn niced_children_keep_exit_codes_and_output_and_run_at_lower_priority() {
        let out = sh("echo out; echo err >&2; exit 7", &[]).unwrap();
        assert!(!out.success);
        assert_eq!(out.exit_code, Some(7));
        assert_eq!(out.stdout, "out\n");
        assert_eq!(out.stderr, "err\n");
        let parent = sace_host::command("sh")
            .args(["-c", "ps -o nice= -p $$"])
            .output()
            .unwrap();
        let base: i64 = String::from_utf8_lossy(&parent.stdout)
            .trim()
            .parse()
            .unwrap();
        let child = sh("ps -o nice= -p $$", &[]).unwrap();
        let level: i64 = child.stdout.trim().parse().unwrap();
        let bump = match build_niceness(std::env::var("SACE_BUILD_NICE").ok().as_deref()) {
            Some(n) if sace_host::resolve_program(super::NICE_BIN, None).is_some() => i64::from(n),
            _ => 0,
        };
        let max_nice = if cfg!(target_os = "macos") { 20 } else { 19 };
        assert_eq!(level, (base + bump).min(max_nice));
    }

    #[test]
    fn cargo_profile_debug_defaults_to_zero_unless_explicitly_set() {
        let bare = TestRunSpec::new("cargo", vec!["test".to_string()], None, None);
        assert_eq!(
            super::cargo_profile_debug_defaults(&bare, &|_| None),
            vec![
                ("CARGO_PROFILE_DEV_DEBUG", "0"),
                ("CARGO_PROFILE_TEST_DEBUG", "0"),
            ]
        );
        assert_eq!(
            super::cargo_profile_debug_defaults(&bare, &|k| {
                (k == "CARGO_PROFILE_DEV_DEBUG").then(|| std::ffi::OsString::from("2"))
            }),
            vec![("CARGO_PROFILE_TEST_DEBUG", "0")]
        );
        let mut explicit = bare.clone();
        explicit
            .env
            .push(("CARGO_PROFILE_TEST_DEBUG".to_string(), "1".to_string()));
        assert_eq!(
            super::cargo_profile_debug_defaults(&explicit, &|_| None),
            vec![("CARGO_PROFILE_DEV_DEBUG", "0")]
        );

        let out = sh(
            r#"printf "%s|%s" "$CARGO_PROFILE_DEV_DEBUG" "$CARGO_PROFILE_TEST_DEBUG""#,
            &[],
        )
        .unwrap();
        assert!(out.success, "{}", out.stderr);
        let want_dev = std::env::var("CARGO_PROFILE_DEV_DEBUG")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "0".to_string());
        let want_test = std::env::var("CARGO_PROFILE_TEST_DEBUG")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "0".to_string());
        assert_eq!(out.stdout, format!("{want_dev}|{want_test}"));

        let overridden = sh(
            r#"printf "%s|%s" "$CARGO_PROFILE_DEV_DEBUG" "$CARGO_PROFILE_TEST_DEBUG""#,
            &[
                ("CARGO_PROFILE_DEV_DEBUG", "2"),
                ("CARGO_PROFILE_TEST_DEBUG", "line-tables-only"),
            ],
        )
        .unwrap();
        assert!(overridden.success, "{}", overridden.stderr);
        assert_eq!(overridden.stdout, "2|line-tables-only");
    }

    #[test]
    fn slot_target_max_bytes_config_and_prune_enforces_disk_cap() {
        let default_cfg = super::TestRunConfig::from_lookup(|_| None);
        assert_eq!(
            default_cfg.slot_target_max_bytes,
            super::DEFAULT_TEST_SLOT_MAX_BYTES
        );
        let custom_cfg = super::TestRunConfig::from_lookup(|k| {
            (k == "SACE_TEST_SLOT_MAX_BYTES").then(|| "1_048_576".to_string())
        });
        assert_eq!(custom_cfg.slot_target_max_bytes, 1_048_576);
        let zero_cfg = super::TestRunConfig::from_lookup(|k| {
            (k == "SACE_TEST_SLOT_MAX_BYTES").then(|| "0".to_string())
        });
        assert_eq!(
            zero_cfg.slot_target_max_bytes,
            super::DEFAULT_TEST_SLOT_MAX_BYTES
        );

        let dir = ScratchDir::create().unwrap();
        let target = dir.path().join("slot-0");
        assert_eq!(
            super::prune_target_dir_if_over_budget(&target, 1024),
            super::TargetPruneAction::NotPresent
        );

        let deps = target.join("debug").join("deps");
        let build = target.join("debug").join("build");
        let preserved_ws = target.join(crate::scratch_gc::slot_workspace_name("repo", 42, 0));
        std::fs::create_dir_all(&deps).unwrap();
        std::fs::create_dir_all(&build).unwrap();
        std::fs::create_dir_all(&preserved_ws).unwrap();
        std::fs::write(deps.join("heavy.o"), vec![0x78_u8; 2048]).unwrap();
        std::fs::write(build.join("keep.bin"), vec![0x79_u8; 256]).unwrap();
        std::fs::write(preserved_ws.join("src.rs"), vec![0x7a_u8; 4096]).unwrap();

        assert_eq!(
            super::prune_target_dir_if_over_budget(&target, 4096),
            super::TargetPruneAction::UnderBudget { bytes: 2304 }
        );
        assert!(deps.exists());

        assert_eq!(
            super::prune_target_dir_if_over_budget(&target, 512),
            super::TargetPruneAction::PrunedDeps {
                before_bytes: 2304,
                after_bytes: 256,
            }
        );
        assert!(!deps.exists());
        assert!(build.join("keep.bin").exists());
        assert!(preserved_ws.join("src.rs").exists());

        assert_eq!(
            super::prune_target_dir_if_over_budget(&target, 100),
            super::TargetPruneAction::ResetTargetDir {
                before_bytes: 256,
                after_bytes: 0,
            }
        );
        assert!(!build.exists());
        assert!(preserved_ws.join("src.rs").exists());
    }

    #[test]
    fn slot_init_orphan_reaper_removes_dead_pid_target_dirs_and_keeps_live_ones() {
        struct FakeProbe {
            dead: u32,
        }
        impl crate::scratch_gc::PidProbe for FakeProbe {
            fn liveness(&self, pid: u32) -> crate::scratch_gc::PidLiveness {
                if pid == self.dead {
                    crate::scratch_gc::PidLiveness::Dead
                } else {
                    crate::scratch_gc::PidLiveness::Alive
                }
            }
        }

        let base = ScratchDir::create().unwrap();
        let target_root = base.path().join(crate::scratch_gc::TARGET_ROOT);
        let dead_dir = target_root.join("deadbeef-p999001");
        let live_dir = target_root.join("cafebabe-p999002");
        let own_dir = target_root.join("12345678-p999003");
        for dir in [&dead_dir, &live_dir, &own_dir] {
            std::fs::create_dir_all(dir.join("slot-0")).unwrap();
            std::fs::write(dir.join("slot-0").join("artifact"), b"payload").unwrap();
        }
        let slot_ws = own_dir.join(crate::scratch_gc::slot_workspace_name("repo", 999_003, 0));
        assert_eq!(super::slot_target_base_for(&slot_ws), Some(base.path()));

        let report = crate::scratch_gc::reap_dead_targets_with(
            base.path(),
            999_003,
            &FakeProbe { dead: 999_001 },
        );
        assert_eq!(report.removed.len(), 1);
        assert!(!dead_dir.exists());
        assert!(live_dir.exists());
        assert!(own_dir.exists());
    }
}

// Warm `CARGO_TARGET_DIR`, `RUSTC_WRAPPER` pass-through and scaffold caps (Unix: `sh`, symlinks).
#[cfg(all(test, unix))]
mod warm_target_and_caps_tests {
    use super::{
        DEFAULT_MAX_SCAFFOLD_BYTES, DEFAULT_MAX_SCAFFOLD_FILES, DEFAULT_TIMEOUT_MS,
        HARD_MAX_SCAFFOLD_BYTES, HARD_MAX_SCAFFOLD_FILES, HARD_MAX_TIMEOUT_MS, MAX_TIMEOUT_MS,
        MIN_TIMEOUT_MS, Overlay, RustcWrapper, ScaffoldCaps, ScratchDir, TestRunConfig,
        TestRunSpec, WrapperAction, cargo_target_dir, configured_scratch_root, max_path_hint,
        path_error, per_process_target_dir, per_process_target_dir_in, rustc_wrapper_action,
        safe_rustc_wrapper, short_scratch_root_candidate, spawn_and_wait, target_dir_outside_repo,
        warm_cargo_target_dir,
    };
    use std::collections::{BTreeMap, BTreeSet};
    use std::ffi::OsStr;
    use std::fs;
    use std::path::{Path, PathBuf};

    fn config_of(pairs: &[(&str, &str)]) -> TestRunConfig {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        TestRunConfig::from_lookup(|key| map.get(key).cloned())
    }

    fn sh_spec(config: TestRunConfig, script: &str) -> TestRunSpec {
        TestRunSpec::configured(
            config,
            "sh",
            vec!["-c".to_string(), script.to_string()],
            Some(30_000),
            None,
        )
    }

    #[test]
    fn config_defaults_are_conservative_and_env_overrides_are_clamped() {
        let defaults = config_of(&[]);
        assert_eq!(defaults, TestRunConfig::default());
        assert_eq!(defaults.scaffold.max_files, 50_000);
        assert_eq!(defaults.scaffold.max_bytes, 512 * 1024 * 1024);
        assert_eq!(defaults.max_timeout_ms, 300_000);
        assert_eq!(defaults.rustc_wrapper, RustcWrapper::Inherit);

        let raised = config_of(&[
            ("SACE_RUN_TESTS_MAX_SCAFFOLD_FILES", "200_000"),
            ("SACE_RUN_TESTS_MAX_SCAFFOLD_BYTES", " 2147483648 "),
            ("SACE_RUN_TESTS_MAX_TIMEOUT_MS", "900000"),
            ("SACE_RUSTC_WRAPPER", "sccache"),
        ]);
        assert_eq!(
            raised.scaffold,
            ScaffoldCaps {
                max_files: 200_000,
                max_bytes: 2_147_483_648,
            }
        );
        assert_eq!(raised.max_timeout_ms, 900_000);
        assert_eq!(
            raised.rustc_wrapper,
            RustcWrapper::Set("sccache".to_string())
        );

        let huge = config_of(&[
            ("SACE_RUN_TESTS_MAX_SCAFFOLD_FILES", "18446744073709551615"),
            ("SACE_RUN_TESTS_MAX_SCAFFOLD_BYTES", "18446744073709551615"),
            ("SACE_RUN_TESTS_MAX_TIMEOUT_MS", "99999999999"),
        ]);
        assert_eq!(huge.scaffold.max_files, HARD_MAX_SCAFFOLD_FILES);
        assert_eq!(huge.scaffold.max_bytes, HARD_MAX_SCAFFOLD_BYTES);
        assert_eq!(huge.max_timeout_ms, HARD_MAX_TIMEOUT_MS);

        let junk = config_of(&[
            ("SACE_RUN_TESTS_MAX_SCAFFOLD_FILES", "lots"),
            ("SACE_RUN_TESTS_MAX_SCAFFOLD_BYTES", "0"),
            ("SACE_RUN_TESTS_MAX_TIMEOUT_MS", "-5"),
            ("SACE_RUSTC_WRAPPER", "./evil"),
        ]);
        assert_eq!(junk, TestRunConfig::default());
        assert_eq!(
            config_of(&[("SACE_RUN_TESTS_MAX_TIMEOUT_MS", "10")]).max_timeout_ms,
            MIN_TIMEOUT_MS
        );
    }

    #[test]
    fn the_timeout_ceiling_is_opt_in_and_always_clamped() {
        let spec = |config: TestRunConfig, timeout: Option<u64>| {
            TestRunSpec::configured(config, "true", Vec::new(), timeout, None).timeout_ms
        };
        assert_eq!(spec(TestRunConfig::default(), None), DEFAULT_TIMEOUT_MS);
        assert_eq!(
            spec(TestRunConfig::default(), Some(3_600_000)),
            MAX_TIMEOUT_MS
        );
        let raised = TestRunConfig {
            max_timeout_ms: 1_200_000,
            ..TestRunConfig::default()
        };
        assert_eq!(spec(raised.clone(), Some(900_000)), 900_000);
        assert_eq!(spec(raised, Some(u64::MAX)), 1_200_000);
        // A hand-built config past the hard bound (or below the floor) is still clamped.
        let wild = TestRunConfig {
            max_timeout_ms: u64::MAX,
            ..TestRunConfig::default()
        };
        assert_eq!(spec(wild, Some(u64::MAX)), HARD_MAX_TIMEOUT_MS);
        let tiny = TestRunConfig {
            max_timeout_ms: 0,
            ..TestRunConfig::default()
        };
        assert_eq!(spec(tiny, Some(5_000)), MIN_TIMEOUT_MS);
    }

    #[test]
    fn an_omitted_timeout_uses_the_configured_default_never_above_the_ceiling() {
        let spec = |config: TestRunConfig, timeout: Option<u64>| {
            TestRunSpec::configured(config, "true", Vec::new(), timeout, None).timeout_ms
        };
        assert_eq!(config_of(&[]).default_timeout_ms, DEFAULT_TIMEOUT_MS);
        // A raised ceiling plus a raised default: callers omitting `timeout_ms` get it (#97).
        let raised = config_of(&[
            ("SACE_RUN_TESTS_MAX_TIMEOUT_MS", "1_800_000"),
            ("SACE_RUN_TESTS_DEFAULT_TIMEOUT_MS", "900000"),
        ]);
        assert_eq!(raised.default_timeout_ms, 900_000);
        assert_eq!(spec(raised.clone(), None), 900_000);
        // An explicit `timeout_ms` still wins.
        assert_eq!(spec(raised, Some(5_000)), 5_000);
        // Clamped to the ceiling (default or raised) and to the floor; junk keeps the default.
        let over = config_of(&[("SACE_RUN_TESTS_DEFAULT_TIMEOUT_MS", "900000")]);
        assert_eq!(over.default_timeout_ms, MAX_TIMEOUT_MS);
        assert_eq!(spec(over, None), MAX_TIMEOUT_MS);
        assert_eq!(
            config_of(&[("SACE_RUN_TESTS_DEFAULT_TIMEOUT_MS", "10")]).default_timeout_ms,
            MIN_TIMEOUT_MS
        );
        for junk in ["", "0", "-1", "soon"] {
            assert_eq!(
                config_of(&[("SACE_RUN_TESTS_DEFAULT_TIMEOUT_MS", junk)]),
                TestRunConfig::default(),
                "{junk:?}"
            );
        }
        // A hand-built default past the ceiling is still clamped by the spec.
        let wild = TestRunConfig {
            default_timeout_ms: u64::MAX,
            ..TestRunConfig::default()
        };
        assert_eq!(spec(wild, None), MAX_TIMEOUT_MS);
    }

    #[test]
    fn scratch_root_env_picks_the_first_absolute_non_empty_value() {
        let abs = if cfg!(windows) { r"C:\.sace\t" } else { "/s" };
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| std::ffi::OsString::from(*v))
            }
        };
        assert_eq!(configured_scratch_root(env(&[])), None);
        assert_eq!(
            configured_scratch_root(env(&[
                ("SACE_SCRATCH_ROOT", ""),
                ("SACE_SCRATCH_DIR", "rel")
            ])),
            None
        );
        let pairs: &'static [(&'static str, &'static str)] = if cfg!(windows) {
            &[
                ("SACE_SCRATCH_ROOT", r"C:\.sace\t"),
                ("SACE_SCRATCH_DIR", r"D:\x"),
            ]
        } else {
            &[("SACE_SCRATCH_ROOT", "/s"), ("SACE_SCRATCH_DIR", "/x")]
        };
        assert_eq!(
            configured_scratch_root(env(pairs)),
            Some(PathBuf::from(abs))
        );
        let fallback: &'static [(&'static str, &'static str)] = if cfg!(windows) {
            &[
                ("SACE_SCRATCH_ROOT", "rel"),
                ("SACE_SCRATCH_DIR", r"C:\.sace\t"),
            ]
        } else {
            &[("SACE_SCRATCH_ROOT", "rel"), ("SACE_SCRATCH_DIR", "/s")]
        };
        assert_eq!(
            configured_scratch_root(env(fallback)),
            Some(PathBuf::from(abs))
        );
    }

    #[test]
    fn windows_short_scratch_root_uses_the_temp_or_system_drive() {
        let user = r"C:\Users\someone";
        let leaf = &sace_model::sha256_hex(user.to_lowercase().as_bytes())[..8];
        let short = |temp: &str, drive: Option<&str>| {
            short_scratch_root_candidate(temp, drive, user)
                .map(|p| p.to_string_lossy().into_owned())
        };
        assert_eq!(
            short(r"C:\Users\someone\AppData\Local\Temp\", None),
            Some(format!(r"C:\.sace\{leaf}\t"))
        );
        assert_eq!(
            short(r"\\?\d:\Temp", Some("C:")),
            Some(format!(r"D:\.sace\{leaf}\t"))
        );
        assert_eq!(
            short(r"\\server\share\temp", Some("E:")),
            Some(format!(r"E:\.sace\{leaf}\t"))
        );
        assert_eq!(short(r"\\server\share\temp", None), None);
        assert_eq!(short("/tmp", Some("")), None);
    }

    #[test]
    fn max_path_failures_carry_an_actionable_windows_hint() {
        // Issue #282: long projected paths failed with bare "path not found" errors.
        let hint = max_path_hint(260, Some(3), true).unwrap();
        for needle in [
            "MAX_PATH",
            "SACE_SCRATCH_ROOT",
            "LongPathsEnabled",
            "260 chars",
        ] {
            assert!(hint.contains(needle), "{needle}: {hint}");
        }
        assert!(max_path_hint(247, Some(3), true).is_none());
        assert!(max_path_hint(248, None, true).is_some());
        assert!(max_path_hint(30, Some(206), true).is_some());
        assert!(
            max_path_hint(4_000, Some(36), false).is_none(),
            "never off Windows"
        );
        let short = Path::new("/no/such/dir");
        let error = std::io::Error::from(std::io::ErrorKind::NotFound);
        let message = path_error("mkdir", short, &error);
        assert!(message.starts_with("mkdir /no/such/dir: "), "{message}");
        assert!(!message.contains("MAX_PATH"), "{message}");
    }

    #[test]
    fn per_process_target_dirs_are_compact_under_the_scratch_root() {
        let base = Path::new("/scratch");
        let dir = per_process_target_dir_in(base, Some(Path::new("/work/repo")), 4_242);
        let rel = dir
            .strip_prefix(base)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(rel.starts_with(crate::scratch_gc::TARGET_ROOT), "{rel}");
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(
            crate::scratch_gc::parse_target_pid(&name),
            Some(4_242),
            "{name}"
        );
        // `sace-t/<8 hex>-p<pid>`: 18 chars shorter than `sace-test-target/<16 hex>-p<pid>`.
        assert_eq!(rel.len(), "sace-t/".len() + 8 + "-p4242".len(), "{rel}");
        assert_ne!(
            dir,
            per_process_target_dir_in(base, Some(Path::new("/work/other")), 4_242)
        );
    }

    #[test]
    fn a_warm_target_dir_is_reused_across_runs_and_never_lands_in_repo_root() {
        let repo = ScratchDir::create().unwrap();
        let root = repo.path();
        let outside = ScratchDir::create().unwrap();
        let warm = outside.path().join("warm-target");

        // Accepted verbatim (not PID-scoped), so every process and restart reuses it.
        assert_eq!(
            warm_cargo_target_dir(Some(warm.as_os_str()), Some(root)),
            Some(warm.clone())
        );
        assert_ne!(
            per_process_target_dir(Some(root), 1),
            per_process_target_dir(Some(root), 2)
        );
        // Refused: unset / empty, relative, `..`, inside repo_root, or an alias resolving into it.
        assert_eq!(warm_cargo_target_dir(None, Some(root)), None);
        assert_eq!(
            warm_cargo_target_dir(Some(OsStr::new("")), Some(root)),
            None
        );
        assert_eq!(
            warm_cargo_target_dir(Some(OsStr::new("rel/target")), Some(root)),
            None
        );
        assert!(!target_dir_outside_repo(
            &outside.path().join("..").join("x"),
            Some(root)
        ));
        assert!(!target_dir_outside_repo(&root.join("target"), Some(root)));
        let alias = outside.path().join("alias");
        sace_host::link_any(root, &alias).unwrap();
        assert!(!target_dir_outside_repo(&alias.join("target"), Some(root)));
        assert!(target_dir_outside_repo(&warm, None));

        // A spec CARGO_TARGET_DIR inside repo_root is ignored for the isolated default.
        let inside =
            TestRunSpec::configured(TestRunConfig::default(), "cargo", Vec::new(), None, None)
                .with_default_cargo_target_dir(&root.join("target"));
        let chosen = cargo_target_dir(&inside, Some(root));
        assert_ne!(chosen, root.join("target"));
        assert!(target_dir_outside_repo(&chosen, Some(root)));

        // Two runs from two different ephemeral workspaces build into the same warm dir: the
        // second one sees the first one's artifacts.
        let spec = sh_spec(
            TestRunConfig::default(),
            "mkdir -p \"$CARGO_TARGET_DIR\" && echo run >> \"$CARGO_TARGET_DIR/artifacts\" \
             && wc -l < \"$CARGO_TARGET_DIR/artifacts\"",
        )
        .with_default_cargo_target_dir(&warm);
        assert_eq!(cargo_target_dir(&spec, Some(root)), warm);
        for expected in ["1", "2"] {
            let ws = ScratchDir::create().unwrap();
            let out = spawn_and_wait(&spec, ws.path(), Some(root)).unwrap();
            assert!(out.success, "{}", out.stderr);
            assert_eq!(out.stdout.trim(), expected);
        }
        assert!(warm.join("artifacts").is_file());
        assert!(
            fs::read_dir(root).unwrap().next().is_none(),
            "repo_root must stay untouched"
        );
    }

    #[test]
    fn rustc_wrapper_passes_through_only_when_configured_and_safe() {
        let set = |w: &str| WrapperAction::Set(w.to_string());
        let sccache = RustcWrapper::Set("sccache".to_string());
        // The spec's own value always wins.
        assert_eq!(
            rustc_wrapper_action(&sccache, Some("/opt/mine"), None, None),
            WrapperAction::Keep
        );
        assert_eq!(
            rustc_wrapper_action(
                &RustcWrapper::Disable,
                Some("/opt/mine"),
                Some("sccache"),
                None
            ),
            WrapperAction::Keep
        );
        // The configured policy overrides whatever the server inherited.
        assert_eq!(
            rustc_wrapper_action(&sccache, None, Some("other"), None),
            set("sccache")
        );
        assert_eq!(
            rustc_wrapper_action(&RustcWrapper::Disable, None, Some("sccache"), None),
            WrapperAction::Remove
        );
        // Inherit: RUSTC_WRAPPER passes through; a scrubbed CARGO_BUILD_RUSTC_WRAPPER is
        // re-exported only when safe.
        assert_eq!(
            rustc_wrapper_action(&RustcWrapper::Inherit, None, Some("sccache"), Some("/x/y")),
            WrapperAction::Keep
        );
        assert_eq!(
            rustc_wrapper_action(
                &RustcWrapper::Inherit,
                None,
                None,
                Some(" /usr/bin/sccache ")
            ),
            set("/usr/bin/sccache")
        );
        assert_eq!(
            rustc_wrapper_action(&RustcWrapper::Inherit, None, None, Some("./evil")),
            WrapperAction::Keep
        );
        assert_eq!(
            rustc_wrapper_action(&RustcWrapper::Inherit, None, Some(""), None),
            WrapperAction::Keep
        );
        for ok in ["sccache", "/usr/local/bin/sccache"] {
            assert!(safe_rustc_wrapper(ok), "{ok:?}");
        }
        for bad in [
            "",
            "./sccache",
            "bin/sccache",
            "/opt/../tmp/x",
            "sccache --flag",
            "-x",
            "a\tb",
            "/a/b\n",
        ] {
            assert!(!safe_rustc_wrapper(bad), "{bad:?}");
        }
        assert_eq!(RustcWrapper::parse(Some("OFF")), RustcWrapper::Disable);
        assert_eq!(RustcWrapper::parse(Some("  ")), RustcWrapper::Inherit);
        assert_eq!(RustcWrapper::parse(Some("../x")), RustcWrapper::Inherit);

        // End to end: the child sees the configured wrapper, none when disabled, and the
        // spec's own value over both.
        let ws = ScratchDir::create().unwrap();
        let probe = "printf %s \"${RUSTC_WRAPPER-unset}\"";
        let cfg = |w: RustcWrapper| TestRunConfig {
            rustc_wrapper: w,
            ..TestRunConfig::default()
        };
        let out = spawn_and_wait(&sh_spec(cfg(sccache.clone()), probe), ws.path(), None).unwrap();
        assert_eq!(out.stdout, "sccache");
        let out =
            spawn_and_wait(&sh_spec(cfg(RustcWrapper::Disable), probe), ws.path(), None).unwrap();
        assert_eq!(out.stdout, "unset");
        let mut explicit = sh_spec(cfg(sccache), probe);
        explicit
            .env
            .push(("RUSTC_WRAPPER".to_string(), "/opt/mine".to_string()));
        let out = spawn_and_wait(&explicit, ws.path(), None).unwrap();
        assert_eq!(out.stdout, "/opt/mine");
    }

    #[test]
    fn scaffold_caps_refuse_oversized_overlays_and_keep_repo_root_intact() {
        let repo = ScratchDir::create().unwrap();
        let root = repo.path();
        let files = [("a.txt", "aaaa"), ("b.txt", "bbbb"), ("c.txt", "cccc")];
        for (name, body) in files {
            fs::write(root.join(name), body).unwrap();
        }
        let touched: BTreeSet<String> = [String::new()].into();
        let none: BTreeSet<&str> = BTreeSet::new();
        let walk = |caps: ScaffoldCaps| -> Result<usize, String> {
            let ws = ScratchDir::create()?;
            let mut overlay = Overlay {
                caps,
                ..Overlay::default()
            };
            overlay.walk(root, "", ws.path(), &touched, &none, &none)?;
            Ok(overlay.copied_files)
        };
        assert_eq!(walk(ScaffoldCaps::default()), Ok(3));
        assert_eq!(
            walk(ScaffoldCaps {
                max_files: 3,
                max_bytes: 12,
            }),
            Ok(3)
        );
        let too_many = walk(ScaffoldCaps {
            max_files: 2,
            max_bytes: DEFAULT_MAX_SCAFFOLD_BYTES,
        })
        .unwrap_err();
        assert!(
            too_many.contains("SACE_RUN_TESTS_MAX_SCAFFOLD_FILES"),
            "{too_many}"
        );
        let too_big = walk(ScaffoldCaps {
            max_files: DEFAULT_MAX_SCAFFOLD_FILES,
            max_bytes: 11,
        })
        .unwrap_err();
        assert!(
            too_big.contains("SACE_RUN_TESTS_MAX_SCAFFOLD_BYTES"),
            "{too_big}"
        );
        for (name, body) in files {
            assert_eq!(fs::read_to_string(root.join(name)).unwrap(), body);
        }
    }
}

mod per_user_scratch_root_tests {
    use super::{scratch_user_identity, short_scratch_root_candidate};
    use std::ffi::OsString;

    /// #296: the short Windows scratch root is per user: two accounts get different
    /// `<drive>:\.sace\<8 hex>\t` roots (never one world-shared `C:\.sace\t`), and one account
    /// keeps its root whatever the case of its identity.
    #[test]
    fn two_accounts_never_share_a_short_scratch_root() {
        let temp = r"C:\Temp";
        let alice = short_scratch_root_candidate(temp, None, r"C:\Users\alice").unwrap();
        let bob = short_scratch_root_candidate(temp, None, r"C:\Users\bob").unwrap();
        assert_ne!(alice, bob);
        assert_eq!(
            short_scratch_root_candidate(temp, None, r"c:\users\ALICE"),
            Some(alice.clone())
        );
        let alice = alice.to_string_lossy().into_owned();
        let leaf = alice
            .strip_prefix(r"C:\.sace\")
            .and_then(|rest| rest.strip_suffix(r"\t"))
            .unwrap();
        assert_eq!(leaf.len(), 8);
        assert!(leaf.bytes().all(|b| b.is_ascii_hexdigit()), "{alice}");
    }

    /// The identity is the profile dir, else `DOMAIN\user`, else the per-user temp dir.
    #[test]
    fn scratch_user_identity_prefers_profile_then_account_then_temp() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |key: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, v)| OsString::from(*v))
            }
        };
        let all: &'static [(&'static str, &'static str)] = &[
            ("USERPROFILE", r"C:\Users\alice"),
            ("USERNAME", "alice"),
            ("USERDOMAIN", "CORP"),
        ];
        assert_eq!(scratch_user_identity(env(all), "T"), r"C:\Users\alice");
        let account: &'static [(&'static str, &'static str)] = &[
            ("USERPROFILE", ""),
            ("USERNAME", "alice"),
            ("USERDOMAIN", "CORP"),
        ];
        assert_eq!(scratch_user_identity(env(account), "T"), r"CORP\alice");
        let bare: &'static [(&'static str, &'static str)] = &[("USERNAME", "alice")];
        assert_eq!(scratch_user_identity(env(bare), "T"), "alice");
        assert_eq!(scratch_user_identity(env(&[]), r"C:\T"), r"C:\T");
    }
}

// `run_tests` children never inherit `SACE_*` or well-known host secrets (#97) (Unix: `sh`).
#[cfg(all(test, unix))]
mod secret_env_tests {
    use super::{
        ScratchDir, TestRunConfig, TestRunSpec, is_secret_env_key, secret_env_to_scrub,
        spawn_and_wait,
    };

    fn sh_spec(script: &str) -> TestRunSpec {
        TestRunSpec::configured(
            TestRunConfig::default(),
            "sh",
            vec!["-c".to_string(), script.to_string()],
            Some(30_000),
            None,
        )
    }

    #[test]
    fn sace_and_host_secrets_are_classified_case_insensitively() {
        for secret in [
            "SACE_TOKEN",
            "SACE_ADMIN_TOKEN",
            "SACE_SESSION_KEY",
            "SACE_RUN_TESTS_MAX_TIMEOUT_MS",
            "sace_token",
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "gh_token",
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
        ] {
            assert!(is_secret_env_key(secret), "{secret}");
        }
        for plain in [
            "PATH",
            "HOME",
            "CARGO_HOME",
            "RUSTC_WRAPPER",
            "AWS_REGION",
            "MY_SACE_TOKEN",
            "SACE",
            "GITHUB_ACTIONS",
        ] {
            assert!(!is_secret_env_key(plain), "{plain}");
        }
    }

    #[test]
    fn scrub_list_keeps_explicit_spec_env_and_plain_vars() {
        let mut spec = sh_spec("true");
        spec.env
            .push(("SACE_EXPLICIT".to_string(), "1".to_string()));
        let inherited = [
            "SACE_TOKEN",
            "SACE_EXPLICIT",
            "GITHUB_TOKEN",
            "PATH",
            "HOME",
        ]
        .map(String::from);
        assert_eq!(
            secret_env_to_scrub(inherited, &spec),
            vec!["SACE_TOKEN".to_string(), "GITHUB_TOKEN".to_string()]
        );
    }

    #[test]
    fn the_child_environment_carries_no_sace_vars_except_explicit_ones() {
        let ws = ScratchDir::create().unwrap();
        // Whatever this test process inherited, the child sees no `SACE_*` but the one the
        // spec passes explicitly.
        let mut spec = sh_spec("env | grep '^SACE_' || true");
        spec.env
            .push(("SACE_PROBE".to_string(), "kept".to_string()));
        let out = spawn_and_wait(&spec, ws.path(), None).unwrap();
        assert!(out.success, "{}", out.stderr);
        assert_eq!(out.stdout.trim(), "SACE_PROBE=kept");
    }
}

mod go_runner_tests {
    #[cfg(unix)]
    use super::go_env_overrides;
    use super::{TestRunSpec, apply_impact_plan, isolated_go_dir, test_runner_kind};
    use crate::runner_impact::runner_filter_args;
    use crate::runner_impact::{ImpactTestPlan, ImpactedTest};
    use std::collections::{BTreeMap, BTreeSet};
    #[cfg(unix)]
    use std::ffi::OsString;
    use std::path::Path;
    #[cfg(unix)]
    use std::path::PathBuf;

    fn spec(command: &str, args: &[&str]) -> TestRunSpec {
        TestRunSpec::new(
            command,
            args.iter().map(ToString::to_string).collect(),
            None,
            None,
        )
    }

    /// A non-fallback plan selecting `(runner, name)` tests, with the engine's own filters.
    fn plan(tests: &[(&str, &str)]) -> ImpactTestPlan {
        let mut plan = ImpactTestPlan {
            visited_symbols: 3,
            ..ImpactTestPlan::default()
        };
        let mut by_runner: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (runner, name) in tests {
            plan.tests.push(ImpactedTest {
                symbol_id: format!("sym_{name}"),
                name: (*name).to_string(),
                kind: "function".to_string(),
                language: "go".to_string(),
                container_id: "ctr_math_test".to_string(),
                path: "pkg/math/add_test.go".to_string(),
                runner: (*runner).to_string(),
                filters: vec![(*name).to_string()],
                depth: 1,
            });
            by_runner
                .entry((*runner).to_string())
                .or_default()
                .insert((*name).to_string());
        }
        plan.suggested_filters = by_runner
            .iter()
            .map(|(r, n)| (r.clone(), runner_filter_args(r, n)))
            .collect();
        plan
    }

    #[test]
    fn go_test_is_a_recognized_runner_but_other_go_subcommands_are_not() {
        assert_eq!(
            test_runner_kind(&spec("go", &["test", "./..."])),
            Some("go")
        );
        assert_eq!(
            test_runner_kind(&spec("/usr/local/go/bin/go", &["test", "-v", "./pkg/..."])),
            Some("go")
        );
        assert_eq!(test_runner_kind(&spec("go", &["build", "./..."])), None);
        assert_eq!(test_runner_kind(&spec("go", &["vet", "./..."])), None);
        assert_eq!(test_runner_kind(&spec("go", &[])), None);
    }

    #[test]
    fn impacted_go_tests_append_one_anchored_run_filter() {
        let p = plan(&[("go", "TestB"), ("go", "TestA"), ("cargo", "rust_only")]);
        let (narrowed, run) = apply_impact_plan(spec("go", &["test", "./..."]), &p);
        assert_eq!(narrowed.args, ["test", "./...", "-run", "^(TestA|TestB)$"]);
        assert_eq!(
            run.tests,
            Some(vec!["TestA".to_string(), "TestB".to_string()])
        );
        assert!(
            run.note.unwrap_or_default().contains("impacted `go` test"),
            "narrowed note"
        );
    }

    #[test]
    fn the_run_filter_goes_before_test_binary_args() {
        let p = plan(&[("go", "FuzzParse")]);
        let (narrowed, _) = apply_impact_plan(
            spec("go", &["test", "./...", "-args", "-run", "binary-flag"]),
            &p,
        );
        assert_eq!(
            narrowed.args,
            [
                "test",
                "./...",
                "-run",
                "^(FuzzParse)$",
                "-args",
                "-run",
                "binary-flag"
            ]
        );
    }

    #[test]
    fn a_callers_own_run_selection_or_no_go_tests_keeps_the_full_command() {
        let p = plan(&[("go", "TestA")]);
        for args in [
            &["test", "-run", "TestX", "./..."][..],
            &["test", "-run=TestX", "./..."][..],
            &["test", "--run=TestX", "./..."][..],
        ] {
            let (kept, run) = apply_impact_plan(spec("go", args), &p);
            assert_eq!(kept.args, args);
            assert!(run.tests.is_none());
            assert!(
                run.note.unwrap_or_default().contains("its own `-run`"),
                "{args:?}"
            );
        }
        let rust_only = plan(&[("cargo", "rust_only")]);
        let (kept, run) = apply_impact_plan(spec("go", &["test", "./..."]), &rust_only);
        assert_eq!(kept.args, ["test", "./..."]);
        assert!(
            run.note
                .unwrap_or_default()
                .contains("no impacted `go` tests")
        );
        let fell_back = ImpactTestPlan {
            fallback_to_full: true,
            fallback_reason: Some("touched `go.mod`".to_string()),
            ..p
        };
        let (kept, run) = apply_impact_plan(spec("go", &["test", "./..."]), &fell_back);
        assert_eq!(kept.args, ["test", "./..."]);
        assert!(run.note.unwrap_or_default().contains("go.mod"));
    }

    // The cache tests below use `/`-rooted paths and `:`-separated `GOPATH` lists (Unix only).
    #[cfg(unix)]
    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: BTreeMap<String, OsString> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), OsString::from(v)))
            .collect();
        move |k: &str| map.get(k).cloned()
    }

    #[cfg(unix)]
    fn keys(overrides: &[(&'static str, PathBuf)]) -> Vec<&'static str> {
        overrides.iter().map(|(k, _)| *k).collect()
    }

    #[test]
    #[cfg(unix)]
    fn go_caches_outside_repo_root_are_preserved_untouched() {
        let root = Path::new("/nonexistent-sace/repo");
        let inherited = env(&[
            ("HOME", "/nonexistent-sace/home"),
            ("GOPATH", "/nonexistent-sace/home/go"),
            ("GOMODCACHE", "/nonexistent-sace/home/go/pkg/mod"),
            ("GOCACHE", "/nonexistent-sace/cache/go-build"),
        ]);
        let s = spec("go", &["test", "./..."]);
        assert!(go_env_overrides(&s, Some(root), &inherited).is_empty());
        // Unset: Go's HOME-based defaults are outside repo_root too.
        let home_only = env(&[("HOME", "/nonexistent-sace/home")]);
        assert!(go_env_overrides(&s, Some(root), &home_only).is_empty());
        // No repo_root: nothing to protect.
        let inside = env(&[("GOCACHE", "/nonexistent-sace/repo/.gocache")]);
        assert!(go_env_overrides(&s, None, &inside).is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn go_caches_inside_repo_root_are_redirected_outside_it() {
        let root = Path::new("/nonexistent-sace/repo");
        let s = spec("go", &["test", "./..."]);
        let inherited = env(&[
            ("HOME", "/nonexistent-sace/home"),
            (
                "GOPATH",
                "/nonexistent-sace/other:/nonexistent-sace/repo/.gopath",
            ),
            ("GOMODCACHE", "/nonexistent-sace/home/go/pkg/mod"),
            ("GOCACHE", "/nonexistent-sace/repo/.cache/go-build"),
        ]);
        let out = go_env_overrides(&s, Some(root), &inherited);
        assert_eq!(keys(&out), ["GOPATH", "GOCACHE"]);
        for (key, dir) in &out {
            assert_eq!(dir, &isolated_go_dir(Some(root), key));
            assert!(!dir.starts_with(root), "{}", dir.display());
        }
        // HOME inside repo_root: every unset default would land there.
        let home_inside = env(&[("HOME", "/nonexistent-sace/repo/home")]);
        assert_eq!(
            keys(&go_env_overrides(&s, Some(root), &home_inside)),
            ["GOPATH", "GOMODCACHE", "GOCACHE"]
        );
        // Unset GOMODCACHE follows a GOPATH inside repo_root; relative values count as inside.
        let gopath_inside = env(&[
            ("HOME", "/nonexistent-sace/home"),
            ("GOPATH", "/nonexistent-sace/repo/go"),
            ("GOCACHE", "relative/cache"),
        ]);
        assert_eq!(
            keys(&go_env_overrides(&s, Some(root), &gopath_inside)),
            ["GOPATH", "GOMODCACHE", "GOCACHE"]
        );
        // `GOCACHE=off` names no directory.
        let off = env(&[("HOME", "/nonexistent-sace/home"), ("GOCACHE", "off")]);
        assert!(go_env_overrides(&s, Some(root), &off).is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn go_cache_dirs_the_spec_sets_itself_are_never_overridden() {
        let root = Path::new("/nonexistent-sace/repo");
        let mut s = spec("go", &["test", "./..."]);
        s.env = vec![(
            "GOCACHE".to_string(),
            "/nonexistent-sace/repo/.gocache".to_string(),
        )];
        let inherited = env(&[("HOME", "/nonexistent-sace/home")]);
        assert!(go_env_overrides(&s, Some(root), &inherited).is_empty());
    }

    #[test]
    fn isolated_go_dirs_are_per_repo_and_per_variable() {
        let a = Path::new("/nonexistent-sace/a");
        let b = Path::new("/nonexistent-sace/b");
        assert_ne!(
            isolated_go_dir(Some(a), "GOCACHE"),
            isolated_go_dir(Some(b), "GOCACHE")
        );
        assert_ne!(
            isolated_go_dir(Some(a), "GOCACHE"),
            isolated_go_dir(Some(a), "GOMODCACHE")
        );
        assert!(isolated_go_dir(Some(a), "GOPATH").starts_with(std::env::temp_dir()));
    }
}

mod quint_runner_tests {
    #[cfg(unix)]
    use super::{Overlay, ScratchDir, spawn_and_wait, with_local_runner};
    use super::{TestRunSpec, apply_impact_plan_in, quint_test_call, test_runner_kind};
    use crate::runner_impact::{ImpactTestPlan, ImpactedTest};
    use crate::runner_impact::{quint_file_filters, runner_filter_args};
    use std::collections::{BTreeMap, BTreeSet};
    #[cfg(unix)]
    use std::fs;
    #[cfg(unix)]
    use std::path::Path;

    fn spec(command: &str, args: &[&str]) -> TestRunSpec {
        TestRunSpec::new(
            command,
            args.iter().map(ToString::to_string).collect(),
            None,
            None,
        )
    }

    /// A non-fallback plan selecting `(path, runner, name)` tests, with the engine's own filters.
    fn plan(tests: &[(&str, &str, &str)]) -> ImpactTestPlan {
        let mut plan = ImpactTestPlan {
            visited_symbols: 5,
            ..ImpactTestPlan::default()
        };
        let mut by_runner: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (path, runner, name) in tests {
            plan.tests.push(ImpactedTest {
                symbol_id: format!("sym_{name}"),
                name: (*name).to_string(),
                kind: "run".to_string(),
                language: "quint".to_string(),
                container_id: format!("ctr:{path}"),
                path: (*path).to_string(),
                runner: (*runner).to_string(),
                filters: vec![(*name).to_string()],
                depth: 1,
            });
            by_runner
                .entry((*runner).to_string())
                .or_default()
                .insert((*name).to_string());
        }
        plan.suggested_filters = by_runner
            .iter()
            .map(|(r, n)| (r.clone(), runner_filter_args(r, n)))
            .collect();
        plan.suggested_filters
            .extend(quint_file_filters(&plan.tests));
        plan
    }

    fn quint_plan() -> ImpactTestPlan {
        plan(&[
            ("models/commit.qnt", "quint", "bTest"),
            ("models/commit.qnt", "quint", "aTest"),
            ("models/gc.qnt", "quint", "gcTest"),
            ("src/lib.rs", "cargo", "rust_only"),
        ])
    }

    #[cfg(unix)]
    fn put(root: &Path, rel: &str, text: &str) -> std::io::Result<()> {
        let p = root.join(rel);
        if let Some(dir) = p.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(p, text)
    }

    #[test]
    fn quint_test_invocations_are_recognized_and_other_commands_are_not() {
        for (cmd, args) in [
            ("quint", &["test", "models/commit.qnt"][..]),
            (
                "models/node_modules/.bin/quint",
                &["test", "models/commit.qnt"][..],
            ),
            ("npx", &["quint", "test", "models/commit.qnt"][..]),
            (
                "npx",
                &[
                    "-y",
                    "@informalsystems/quint@0.35.0",
                    "test",
                    "models/commit.qnt",
                ][..],
            ),
            (
                "bunx",
                &[
                    "--no-install",
                    "@informalsystems/quint",
                    "test",
                    "--main",
                    "commit",
                    "models/commit.qnt",
                ][..],
            ),
        ] {
            assert_eq!(
                test_runner_kind(&spec(cmd, args)),
                Some("quint"),
                "{cmd} {args:?}"
            );
        }
        for (cmd, args) in [
            ("quint", &["verify", "models/commit.qnt"][..]),
            ("quint", &["run", "models/commit.qnt"][..]),
            ("quint", &[][..]),
            ("npx", &["@other/quint", "test", "x.qnt"][..]),
            ("npx", &["--package", "quint", "quint", "test", "x.qnt"][..]),
            ("npx", &["eslint", "."][..]),
        ] {
            assert_eq!(test_runner_kind(&spec(cmd, args)), None, "{cmd} {args:?}");
        }
        let call = quint_test_call(&spec(
            "npx",
            &[
                "-y",
                "quint",
                "test",
                "--main",
                "commit",
                "./models/commit.qnt",
            ],
        ));
        assert_eq!(
            call.map(|c| (c.test_at, c.file)),
            Some((2, Some("./models/commit.qnt".to_string())))
        );
    }

    #[test]
    fn impacted_only_appends_an_anchored_match_for_the_commands_own_module() {
        let p = quint_plan();
        let (narrowed, run) =
            apply_impact_plan_in(spec("quint", &["test", "models/commit.qnt"]), &p, None);
        assert_eq!(
            narrowed.args,
            ["test", "models/commit.qnt", "--match", "^(aTest|bTest)$"]
        );
        assert_eq!(
            run.tests,
            Some(vec!["aTest".to_string(), "bTest".to_string()])
        );
        let note = run.note.unwrap_or_default();
        assert!(
            note.contains("2 impacted `quint` run(s) of `models/commit.qnt`"),
            "{note}"
        );
        // `npx`, a `./` prefix and options before the module; never another module's runs.
        let (narrowed, run) = apply_impact_plan_in(
            spec(
                "npx",
                &["-y", "quint", "test", "--main", "gc", "./models/gc.qnt"],
            ),
            &p,
            None,
        );
        assert_eq!(
            narrowed.args,
            [
                "-y",
                "quint",
                "test",
                "--main",
                "gc",
                "./models/gc.qnt",
                "--match",
                "^(gcTest)$"
            ]
        );
        assert_eq!(run.tests, Some(vec!["gcTest".to_string()]));
        // Exactly the engine's per-module `quint test <file> --match ..` suggestion.
        assert_eq!(
            p.suggested_filters["quint:models/gc.qnt"][2..],
            narrowed.args[6..]
        );
    }

    #[test]
    fn unprovable_quint_selections_keep_the_full_command() {
        let p = quint_plan();
        let cases: [(&[&str], &str); 4] = [
            (
                &["test", "models/sync.qnt"],
                "no impacted `quint` runs in `models/sync.qnt`",
            ),
            (
                &["test", "models/commit.qnt", "--match", "aTest"],
                "already selects runs with `--match`",
            ),
            (
                &["test", "--match=aTest", "models/commit.qnt"],
                "already selects runs with `--match`",
            ),
            (&["test"], "names no `.qnt` input module"),
        ];
        for (args, why) in cases {
            let (kept, run) = apply_impact_plan_in(spec("quint", args), &p, None);
            assert_eq!(kept.args, args);
            assert!(run.tests.is_none(), "{args:?}");
            let note = run.note.unwrap_or_default();
            assert!(
                note.contains("ran the FULL command") && note.contains(why),
                "{note}"
            );
        }
        let mut fell_back = quint_plan();
        fell_back.fallback_to_full = true;
        fell_back.fallback_reason = Some("touched `models/package.json`".to_string());
        let (kept, run) = apply_impact_plan_in(
            spec("quint", &["test", "models/commit.qnt"]),
            &fell_back,
            None,
        );
        assert_eq!(kept.args, ["test", "models/commit.qnt"]);
        assert!(run.tests.is_none());
        assert!(run.note.unwrap_or_default().contains("fell back"));
    }

    /// A fake installed Quint CLI that echoes its arguments.
    #[cfg(unix)]
    fn fake_quint(root: &Path, rel: &str) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        put(root, rel, "#!/bin/sh\necho \"quint $*\"\n")?;
        fs::set_permissions(root.join(rel), fs::Permissions::from_mode(0o755))
    }

    #[cfg(unix)]
    #[test]
    fn the_models_node_modules_quint_runs_through_the_sparse_overlay_symlink() {
        let repo = ScratchDir::create().unwrap();
        let root = repo.path();
        put(root, "models/package.json", "{}\n").unwrap();
        put(root, "models/commit.qnt", "module commit {}\n").unwrap();
        fake_quint(root, "models/node_modules/.bin/quint").unwrap();
        let empty_path = ScratchDir::create().unwrap();
        let no_path = |mut s: TestRunSpec| {
            s.env
                .push(("PATH".to_string(), empty_path.path().display().to_string()));
            s
        };

        // A bare `quint` missing from PATH, and `npx quint`, run the models package's install.
        let bare = with_local_runner(
            no_path(spec("quint", &["test", "models/commit.qnt"])),
            Some(root),
        );
        assert_eq!(bare.command, "models/node_modules/.bin/quint");
        assert_eq!(bare.args, ["test", "models/commit.qnt"]);
        let npx = with_local_runner(
            spec(
                "npx",
                &[
                    "-y",
                    "@informalsystems/quint",
                    "test",
                    "./models/commit.qnt",
                    "--match",
                    "^(aTest)$",
                ],
            ),
            Some(root),
        );
        assert_eq!(npx.command, "models/node_modules/.bin/quint");
        assert_eq!(
            npx.args,
            ["test", "./models/commit.qnt", "--match", "^(aTest)$"]
        );
        // Explicit programs, other subcommands, modules outside any install, escaping paths and
        // runs without a repo_root are left alone.
        for kept in [
            spec(
                "models/node_modules/.bin/quint",
                &["test", "models/commit.qnt"],
            ),
            no_path(spec("quint", &["verify", "models/commit.qnt"])),
            no_path(spec("quint", &["test", "specs/other.qnt"])),
            no_path(spec("quint", &["test", "../outside/x.qnt"])),
            no_path(spec("quint", &["test", "/abs/x.qnt"])),
        ] {
            let out = with_local_runner(kept.clone(), Some(root));
            assert_eq!((out.command, out.args), (kept.command, kept.args));
        }
        let unrooted =
            with_local_runner(no_path(spec("quint", &["test", "models/commit.qnt"])), None);
        assert_eq!(unrooted.command, "quint");

        // In the sandbox `models/node_modules` is ONE symlink into repo_root (never copied), and
        // the rewritten relative program resolves and runs through it.
        let ws = ScratchDir::create().unwrap();
        let mut overlay = Overlay::default();
        let owned: BTreeSet<&str> = ["models/commit.qnt"].into();
        let touched: BTreeSet<String> = [String::new(), "models".to_string()].into();
        overlay
            .walk(root, "", ws.path(), &touched, &owned, &owned)
            .unwrap();
        let link = fs::symlink_metadata(ws.path().join("models/node_modules")).unwrap();
        assert!(link.file_type().is_symlink());
        assert_eq!(overlay.linked_dirs, 1);
        let out = spawn_and_wait(&bare, ws.path(), Some(root)).unwrap();
        assert!(out.success, "{}", out.stderr);
        assert_eq!(out.stdout.trim(), "quint test models/commit.qnt");
    }
}

mod swift_runner_tests {
    use super::{
        BUILD_OUTPUT_DIRS, PACKAGE_MANIFESTS, TestRunSpec, apply_impact_plan, apply_impact_plan_in,
        child_args, isolated_swift_scratch_dir, test_runner_kind,
    };
    use crate::runner_impact::{ImpactTestPlan, ImpactedTest};
    use std::collections::BTreeSet;
    use std::path::Path;

    fn spec(command: &str, args: &[&str]) -> TestRunSpec {
        TestRunSpec::new(
            command,
            args.iter().map(ToString::to_string).collect(),
            None,
            None,
        )
    }

    /// An impact plan selecting the Swift tests `(path, name)` plus one unrelated `node` test,
    /// with the engine's own `suggested_filters`.
    fn swift_plan(tests: &[(&str, &str)]) -> ImpactTestPlan {
        let mut plan = ImpactTestPlan {
            visited_symbols: 5,
            ..ImpactTestPlan::default()
        };
        let mut push = |path: &str, runner: &str, name: &str| {
            plan.tests.push(ImpactedTest {
                symbol_id: format!("s:{path}:{name}"),
                name: name.to_string(),
                kind: "method".to_string(),
                language: runner.to_string(),
                container_id: format!("c:{path}"),
                path: path.to_string(),
                runner: runner.to_string(),
                filters: vec![name.to_string()],
                depth: 1,
            });
        };
        for (path, name) in tests {
            push(path, "swift", name);
        }
        push("web/a.test.ts", "node", "adds");
        for runner in ["swift", "node"] {
            let names: BTreeSet<String> = plan
                .tests
                .iter()
                .filter(|t| t.runner == runner)
                .map(|t| t.name.clone())
                .collect();
            plan.suggested_filters.insert(
                runner.to_string(),
                crate::runner_impact::runner_filter_args(runner, &names),
            );
        }
        plan
    }

    #[test]
    fn swift_test_is_a_recognized_runner() {
        assert_eq!(test_runner_kind(&spec("swift", &["test"])), Some("swift"));
        assert_eq!(
            test_runner_kind(&spec("/usr/bin/swift", &["test", "--parallel"])),
            Some("swift")
        );
        assert_eq!(test_runner_kind(&spec("swift-test", &[])), Some("swift"));
        assert_eq!(test_runner_kind(&spec("swift", &["build"])), None);
        assert_eq!(test_runner_kind(&spec("swift", &["--version"])), None);
        assert_eq!(test_runner_kind(&spec("swiftc", &["test"])), None);
    }

    #[test]
    fn impacted_only_appends_one_swift_filter_regex() {
        let plan = swift_plan(&[
            ("Tests/CoreTests/ParserTests.swift", "ParserTests.testParse"),
            ("Tests/CoreTests/ParserTests.swift", "parsesEmpty"),
        ]);
        let (s, run) = apply_impact_plan(spec("swift", &["test", "--parallel"]), &plan);
        assert_eq!(
            s.args,
            [
                "test",
                "--parallel",
                "--filter",
                "ParserTests[./]testParse|parsesEmpty"
            ]
        );
        assert_eq!(
            run.tests,
            Some(vec![
                "ParserTests.testParse".to_string(),
                "parsesEmpty".to_string()
            ])
        );
        let note = run.note.unwrap_or_default();
        assert!(
            note.contains("running 2 impacted `swift` test filter(s)"),
            "{note}"
        );
        // `apply_impact_plan_in` routes `swift test` through the same runner filters.
        let (s, _) = apply_impact_plan_in(spec("swift", &["test"]), &plan, None);
        assert_eq!(
            s.args,
            ["test", "--filter", "ParserTests[./]testParse|parsesEmpty"]
        );
    }

    #[test]
    fn swift_runs_in_full_when_it_cannot_narrow_soundly() {
        let plan = swift_plan(&[("Tests/CoreTests/ParserTests.swift", "ParserTests.testParse")]);
        // A caller's own selection: a second `--filter` would OR with it and widen the run.
        for own in [
            &["test", "--filter", "Foo"][..],
            &["test", "--filter=Foo"],
            &["test", "-s", "Core.Foo/testA"],
            &["test", "--specifier", "Core.Foo"],
        ] {
            let (s, run) = apply_impact_plan(spec("swift", own), &plan);
            assert_eq!(s.args, own, "{own:?}");
            assert!(run.tests.is_none());
            let note = run.note.unwrap_or_default();
            assert!(note.contains("already selects tests"), "{note}");
        }
        // Only non-Swift tests impacted.
        let only_node = swift_plan(&[]);
        let (s, run) = apply_impact_plan(spec("swift", &["test"]), &only_node);
        assert_eq!(s.args, ["test"]);
        assert!(
            run.note
                .unwrap_or_default()
                .contains("no impacted `swift` tests")
        );
        // Unsound selection: the full command.
        let mut fell_back = plan.clone();
        fell_back.fallback_to_full = true;
        fell_back.fallback_reason = Some("touched `Package.swift`".to_string());
        let (s, run) = apply_impact_plan(spec("swift", &["test"]), &fell_back);
        assert_eq!(s.args, ["test"]);
        assert!(run.note.unwrap_or_default().contains("Package.swift"));
    }

    #[test]
    fn swiftpm_builds_use_an_isolated_scratch_path_outside_repo_root() {
        let root = Path::new("/work/repo");
        let dir = isolated_swift_scratch_dir(Some(root), "");
        assert!(!dir.starts_with(root), "{}", dir.display());
        assert!(dir.starts_with(std::env::temp_dir()));
        assert_eq!(dir, isolated_swift_scratch_dir(Some(root), ""));
        assert_ne!(dir, isolated_swift_scratch_dir(Some(root), "Packages/Core"));
        assert_ne!(
            dir,
            isolated_swift_scratch_dir(Some(Path::new("/other")), "")
        );
        let scratch = dir.to_string_lossy().into_owned();
        for (command, args, want) in [
            (
                "swift",
                &["test"][..],
                &["test", "--scratch-path", &scratch][..],
            ),
            (
                "swift",
                &["test", "--filter", "X"],
                &["test", "--scratch-path", &scratch, "--filter", "X"],
            ),
            ("swift", &["build"], &["build", "--scratch-path", &scratch]),
            (
                "swift-test",
                &["--parallel"],
                &["--scratch-path", &scratch, "--parallel"],
            ),
        ] {
            assert_eq!(
                child_args(&spec(command, args), Some(root)),
                want,
                "{args:?}"
            );
        }
        let pkg = isolated_swift_scratch_dir(Some(root), "Packages/Core");
        assert_eq!(
            child_args(
                &spec("swift", &["test", "--package-path", "Packages/Core"]),
                Some(root)
            ),
            [
                "test",
                "--scratch-path",
                &pkg.to_string_lossy(),
                "--package-path",
                "Packages/Core"
            ]
        );
        // The caller's own scratch / build path, non-building subcommands and other tools are
        // left as given.
        for (command, args) in [
            ("swift", &["test", "--scratch-path", "/tmp/b"][..]),
            ("swift", &["test", "--build-path=/tmp/b"]),
            ("swift", &["package", "resolve"]),
            ("swift", &["--version"]),
            ("cargo", &["test"]),
            ("sh", &["-c", "swift test"]),
        ] {
            assert_eq!(
                child_args(&spec(command, args), Some(root)),
                args,
                "{args:?}"
            );
        }
    }

    #[test]
    fn swift_packages_and_build_dirs_are_known_to_the_sandbox() {
        assert!(PACKAGE_MANIFESTS.contains(&"Package.swift"));
        assert!(BUILD_OUTPUT_DIRS.contains(&".build"));
        assert!(BUILD_OUTPUT_DIRS.contains(&"DerivedData"));
    }

    /// `.build/` of a touched Swift package (a real dir or a symlink) is never linked into the
    /// sandbox, so `swift test` can never write `repo_root`'s build products.
    #[cfg(unix)]
    #[test]
    fn swiftpm_build_dir_of_a_touched_package_is_left_out_of_the_sandbox() {
        use super::{Overlay, ScratchDir};
        use std::fs;
        let repo = ScratchDir::create().unwrap();
        let root = repo.path();
        for rel in [
            "Pkg/Package.swift",
            "Pkg/Sources/Core/Parser.swift",
            "Pkg/.build/debug/stale.o",
            "Other/.build/debug/other.o",
        ] {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "x\n").unwrap();
        }
        sace_host::link_any(&root.join("Other/.build"), &root.join("Pkg/Sources/.build")).unwrap();
        let ws = ScratchDir::create().unwrap();
        let touched: BTreeSet<String> = ["", "Pkg", "Pkg/Sources", "Pkg/Sources/Core"]
            .iter()
            .map(ToString::to_string)
            .collect();
        let owned: BTreeSet<&str> = ["Pkg/Sources/Core/Parser.swift"].into();
        let mut overlay = Overlay::default();
        overlay
            .walk(root, "", ws.path(), &touched, &owned, &owned)
            .unwrap();
        assert_eq!(overlay.isolated_build_dirs, 2);
        assert!(ws.path().join("Pkg/Package.swift").is_file());
        assert!(fs::symlink_metadata(ws.path().join("Pkg/.build")).is_err());
        assert!(fs::symlink_metadata(ws.path().join("Pkg/Sources/.build")).is_err());
    }
}

#[cfg(all(test, unix))]
mod workspace_slot_tests {
    use super::{Materialization, ScaffoldCaps, ScratchDir, SlotSync, materialize_slot};
    use sace_model::Snapshot;
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::io;
    use std::os::unix::fs::MetadataExt as _;
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    fn put(root: &Path, rel: &str, text: &str) -> io::Result<()> {
        let path = root.join(rel);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(path, text)
    }

    fn mtime(path: &Path) -> io::Result<SystemTime> {
        fs::symlink_metadata(path)?.modified()
    }

    fn ino(path: &Path) -> io::Result<u64> {
        Ok(fs::symlink_metadata(path)?.ino())
    }

    /// A long-ago mtime, older than any build.
    fn ancient() -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000)
    }

    fn set_mtime(path: &Path, at: SystemTime) -> io::Result<()> {
        fs::File::options().write(true).open(path)?.set_modified(at)
    }

    fn plan(sources: &[&str]) -> Materialization {
        let mut plan = Materialization::full(Snapshot::default(), &BTreeSet::new());
        plan.source_paths = sources.iter().map(ToString::to_string).collect();
        plan
    }

    fn one_file(rel: &str, text: &str) -> BTreeMap<String, String> {
        [(rel.to_string(), text.to_string())].into()
    }

    #[test]
    fn unchanged_files_keep_inode_and_mtime_while_changed_ones_get_a_fresh_one() {
        let slot = ScratchDir::create().unwrap();
        let first = ScratchDir::create().unwrap();
        put(first.path(), "Cargo.toml", "[package]\n").unwrap();
        put(first.path(), "src/a.rs", "pub fn a() {}\n").unwrap();
        put(first.path(), "src/b.rs", "pub fn b() {}\n").unwrap();
        let mut sync = SlotSync::default();
        sync.sync_dir(first.path(), slot.path()).unwrap();
        assert_eq!(sync.written_files, 3);
        let (a, b) = (slot.path().join("src/a.rs"), slot.path().join("src/b.rs"));
        // The last build ran long after these files were written.
        set_mtime(&a, ancient()).unwrap();
        set_mtime(&b, ancient()).unwrap();
        let a_ino = ino(&a).unwrap();
        // The last command left junk behind, and a link to a directory outside the slot.
        put(slot.path(), "src/junk.txt", "junk").unwrap();
        put(slot.path(), "tmp/out/x.bin", "x").unwrap();
        let outside = ScratchDir::create().unwrap();
        put(outside.path(), "keep.txt", "keep").unwrap();
        sace_host::link_any(outside.path(), &slot.path().join("ext")).unwrap();

        let second = ScratchDir::create().unwrap();
        put(second.path(), "Cargo.toml", "[package]\n").unwrap();
        put(second.path(), "src/a.rs", "pub fn a() {}\n").unwrap();
        put(second.path(), "src/b.rs", "pub fn b() { /* edited */ }\n").unwrap();
        // A changed file whose staged copy is OLDER than the last build (a `repo_root` clone).
        set_mtime(
            &second.path().join("src/b.rs"),
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_000),
        )
        .unwrap();
        let mut sync = SlotSync::default();
        sync.sync_dir(second.path(), slot.path()).unwrap();
        assert_eq!(
            sync,
            SlotSync {
                unchanged_files: 2,
                written_files: 1,
                relinked: 0,
                removed_entries: 3,
                ..SlotSync::default()
            }
        );
        assert_eq!(
            (ino(&a).unwrap(), mtime(&a).unwrap()),
            (a_ino, ancient()),
            "a.rs was rewritten"
        );
        // (Its inode NUMBER may be reused by the filesystem: the old file was unlinked first.)
        assert!(
            mtime(&b).unwrap() > ancient(),
            "changed b.rs kept an old mtime"
        );
        assert_eq!(
            fs::read_to_string(&b).unwrap(),
            "pub fn b() { /* edited */ }\n"
        );
        for gone in ["src/junk.txt", "tmp", "ext"] {
            assert!(
                fs::symlink_metadata(slot.path().join(gone)).is_err(),
                "{gone} survived the sync"
            );
        }
        assert_eq!(
            fs::read_to_string(outside.path().join("keep.txt")).unwrap(),
            "keep",
            "removing a link followed it"
        );
    }

    #[test]
    fn slot_runs_keep_paths_stable_never_demote_real_dirs_and_never_touch_repo_root() {
        let repo = ScratchDir::create().unwrap();
        let root = repo.path();
        put(root, "Cargo.toml", "[workspace]\n").unwrap();
        put(root, "crates/a/Cargo.toml", "[package]\n").unwrap();
        put(root, "crates/a/src/lib.rs", "pub fn a() {}\n").unwrap();
        put(root, "crates/b/Cargo.toml", "[package]\n").unwrap();
        put(root, "crates/b/src/lib.rs", "pub fn b() {}\n").unwrap();
        let root_b = root.join("crates/b/src/lib.rs");
        set_mtime(&root_b, ancient()).unwrap();
        let sources = ["crates/a/src/lib.rs", "crates/b/src/lib.rs"];
        let slots = ScratchDir::create().unwrap();
        let slot = slots.path().join("workspace-slot-0");
        let caps = ScaffoldCaps::default();
        let none = BTreeSet::new();

        // Run 1 projects an edit of crates/b (an open tx): crates/b is mirrored for real.
        let edit = one_file("crates/b/src/lib.rs", "pub fn b() { 1 }\n");
        let sandbox = crate::repo_config::SandboxSection::default();
        let opts = super::warm_slot::OverlayOpts {
            caps,
            sandbox: &sandbox,
            deps_workspace: None,
            adapter: None,
        };
        let one =
            materialize_slot(&slot, Some(root), &plan(&sources), &edit, &none, opts, None).unwrap();
        let ws = one.workspace.clone();
        let a_dir = fs::symlink_metadata(ws.join("crates/a")).unwrap();
        assert!(
            a_dir.file_type().is_symlink(),
            "untouched crates/a is not a link"
        );
        assert!(fs::symlink_metadata(ws.join("crates/b")).unwrap().is_dir());
        let edited = ws.join("crates/b/src/lib.rs");
        let built_at = ancient() + Duration::from_mins(1);
        set_mtime(&edited, built_at).unwrap();

        // Run 2 (another snapshot) touches only crates/a: crates/b stays a real dir, and its
        // file reverted to repo_root's OLDER version still looks newer than the last build.
        let same = one_file("crates/a/src/lib.rs", "pub fn a() {}\n");
        let two =
            materialize_slot(&slot, Some(root), &plan(&sources), &same, &none, opts, None).unwrap();
        assert_eq!(two.workspace, ws, "the workspace path changed between runs");
        assert!(
            fs::symlink_metadata(ws.join("crates/b")).unwrap().is_dir(),
            "crates/b was demoted to a link into repo_root"
        );
        assert_eq!(fs::read_to_string(&edited).unwrap(), "pub fn b() {}\n");
        assert!(
            mtime(&edited).unwrap() > built_at,
            "reverted file kept an old mtime"
        );
        assert!(fs::symlink_metadata(ws.join("crates/a")).unwrap().is_dir());
        assert_eq!(
            fs::read_to_string(ws.join("crates/a/src/lib.rs")).unwrap(),
            "pub fn a() {}\n"
        );
        assert!(two.sync.unchanged_files >= 1, "{:?}", two.sync);

        // repo_root is never written, and no staging dir is left next to the slot.
        assert_eq!(fs::read_to_string(&root_b).unwrap(), "pub fn b() {}\n");
        assert_eq!(mtime(&root_b).unwrap(), ancient());
        let left: Vec<_> = fs::read_dir(slots.path())
            .unwrap()
            .flatten()
            .map(|ent| ent.file_name())
            .collect();
        assert_eq!(left, vec![std::ffi::OsString::from("workspace-slot-0")]);
    }

    #[test]
    fn a_slot_inside_repo_root_is_refused() {
        let repo = ScratchDir::create().unwrap();
        let inside = repo.path().join("ws");
        let sandbox = crate::repo_config::SandboxSection::default();
        let refused = materialize_slot(
            &inside,
            Some(repo.path()),
            &plan(&[]),
            &BTreeMap::new(),
            &BTreeSet::new(),
            super::warm_slot::OverlayOpts {
                caps: ScaffoldCaps::default(),
                sandbox: &sandbox,
                deps_workspace: None,
                adapter: None,
            },
            None,
        );
        let Err(err) = refused else {
            panic!("a slot inside repo_root was accepted");
        };
        assert!(err.contains("outside repo_root"), "{err}");
        assert!(!inside.exists(), "the refused slot was created");
    }
}

/// Issue #216: a WARM workspace slot applies only each run's delta in place. These pin that a
/// re-run copies and links nothing unchanged, that whatever the last command did is undone
/// (never through a link it left), that deleted files vanish and come back, that `repo_root`
/// drift is picked up, and that a run failing part-way leaves the next one cold.
#[cfg(all(test, unix))]
mod warm_slot_tests {
    use super::{
        Materialization, ScaffoldCaps, ScratchDir, SlotWorkspace, WarmSlot, materialize_slot,
    };
    use sace_model::Snapshot;
    use std::collections::{BTreeMap, BTreeSet};
    use std::fs;
    use std::io;
    use std::os::unix::fs::MetadataExt as _;
    use std::path::Path;

    const SOURCES: [&str; 3] = ["pkg/src/a.ts", "pkg/src/b.ts", "other/x.ts"];
    const EDIT: [(&str, &str); 1] = [("pkg/src/a.ts", "export const a = 2;\n")];

    fn put(root: &Path, rel: &str, text: &str) -> io::Result<()> {
        let path = root.join(rel);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(path, text)
    }

    /// `repo_root`: a package an edit touches (`pkg`), an untouched one (`other`) and docs.
    fn repo() -> io::Result<ScratchDir> {
        let repo = ScratchDir::create().map_err(io::Error::other)?;
        for (rel, text) in [
            ("Cargo.toml", "[workspace]\n"),
            ("pkg/package.json", "{}\n"),
            ("pkg/notes.txt", "notes\n"),
            ("pkg/src/a.ts", "export const a = 1;\n"),
            ("pkg/src/b.ts", "export const b = 1;\n"),
            ("other/package.json", "{}\n"),
            ("other/x.ts", "export const x = 1;\n"),
            ("docs/readme.md", "# docs\n"),
        ] {
            put(repo.path(), rel, text)?;
        }
        Ok(repo)
    }

    fn run(
        slot: &Path,
        root: &Path,
        warm: &WarmSlot,
        files: &[(&str, &str)],
        deleted: &[&str],
        caps: ScaffoldCaps,
    ) -> Result<SlotWorkspace, String> {
        let mut plan = Materialization::full(Snapshot::default(), &BTreeSet::new());
        plan.source_paths = SOURCES.iter().map(ToString::to_string).collect();
        let files: BTreeMap<String, String> = files
            .iter()
            .map(|(rel, text)| ((*rel).to_string(), (*text).to_string()))
            .collect();
        let deleted: BTreeSet<&str> = deleted.iter().copied().collect();
        let sandbox = crate::repo_config::SandboxSection::default();
        materialize_slot(
            slot,
            Some(root),
            &plan,
            &files,
            &deleted,
            super::warm_slot::OverlayOpts {
                caps,
                sandbox: &sandbox,
                deps_workspace: None,
                adapter: None,
            },
            Some(warm),
        )
    }

    /// `path`'s text (`""` when it cannot be read: every caller compares it).
    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap_or_default()
    }

    fn gone(path: &Path) -> bool {
        fs::symlink_metadata(path).is_err()
    }

    /// Every regular file under `dir` (never following links) by relative path.
    fn tree(dir: &Path) -> BTreeMap<String, String> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.is_dir() {
                    walk(root, &path, out);
                } else if meta.is_file()
                    && let Ok(rel) = path.strip_prefix(root)
                {
                    out.insert(rel.to_string_lossy().into_owned(), read(&path));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(dir, dir, &mut out);
        out
    }

    #[test]
    fn a_warm_rerun_keeps_every_unchanged_entry_and_copies_or_links_nothing() {
        let repo = repo().unwrap();
        let slots = ScratchDir::create().unwrap();
        let slot = slots.path().join("slot");
        let warm = WarmSlot::default();
        let caps = ScaffoldCaps::default();
        let cold = run(&slot, repo.path(), &warm, &EDIT, &[], caps).unwrap();
        assert_eq!(cold.sync.state, "cold");
        assert!(warm.is_warm(), "a successful run leaves the slot warm");
        assert_eq!(
            (
                cold.overlay.copied_files + cold.overlay.cloned_files,
                cold.overlay.linked_dirs
            ),
            (4, 2),
            "Cargo.toml, package.json, notes.txt and b.ts; docs/ and other/"
        );
        let b = cold.workspace.join("pkg/src/b.ts");
        let b_ino = fs::symlink_metadata(&b).unwrap().ino();

        let hot = run(&slot, repo.path(), &warm, &EDIT, &[], caps).unwrap();
        assert_eq!(hot.workspace, cold.workspace, "the workspace path moved");
        assert_eq!(hot.sync.state, "warm");
        assert_eq!(
            (
                hot.overlay.copied_files,
                hot.overlay.cloned_files,
                hot.overlay.hardlinked_files,
                hot.overlay.linked_dirs
            ),
            (0, 0, 0, 0),
            "a warm re-run copied or linked something unchanged"
        );
        assert_eq!((hot.sync.reused_files, hot.sync.reused_links), (4, 2));
        assert_eq!(
            (
                hot.sync.written_files,
                hot.sync.relinked,
                hot.sync.removed_entries
            ),
            (0, 0, 0)
        );
        assert_eq!(
            hot.sync.unchanged_files, 5,
            "4 scaffold files + projected a.ts"
        );
        assert_eq!(
            fs::symlink_metadata(&b).unwrap().ino(),
            b_ino,
            "b.ts was rewritten"
        );
        assert_eq!(
            read(&hot.workspace.join("pkg/src/a.ts")),
            "export const a = 2;\n"
        );
    }

    #[test]
    fn a_warm_run_undoes_what_the_last_command_did_without_following_its_links() {
        let repo = repo().unwrap();
        let before = tree(repo.path());
        let slots = ScratchDir::create().unwrap();
        let slot = slots.path().join("slot");
        let warm = WarmSlot::default();
        let caps = ScaffoldCaps::default();
        let ws = run(&slot, repo.path(), &warm, &EDIT, &[], caps)
            .unwrap()
            .workspace;
        // The last command rewrote, created and deleted files, swapped a mirrored dir for a link
        // out of the slot and a linked dir for a real one.
        let outside = ScratchDir::create().unwrap();
        put(outside.path(), "keep.txt", "outside\n").unwrap();
        fs::write(ws.join("pkg/notes.txt"), "mutated\n").unwrap();
        put(&ws, "pkg/artifact.txt", "artifact\n").unwrap();
        put(&ws, "pkg/out/bundle.js", "bundle\n").unwrap();
        fs::remove_file(ws.join("pkg/package.json")).unwrap();
        fs::remove_dir_all(ws.join("pkg/src")).unwrap();
        sace_host::link_any(outside.path(), &ws.join("pkg/src")).unwrap();
        fs::remove_file(ws.join("docs")).unwrap();
        put(&ws, "docs/junk.md", "junk\n").unwrap();

        let next = run(&slot, repo.path(), &warm, &EDIT, &[], caps).unwrap();
        assert_eq!(next.sync.state, "warm");
        assert_eq!(read(&ws.join("pkg/notes.txt")), "notes\n");
        assert_eq!(read(&ws.join("pkg/package.json")), "{}\n");
        assert_eq!(read(&ws.join("pkg/src/a.ts")), "export const a = 2;\n");
        assert_eq!(read(&ws.join("pkg/src/b.ts")), "export const b = 1;\n");
        assert!(
            fs::symlink_metadata(ws.join("pkg/src")).unwrap().is_dir(),
            "pkg/src is not a real dir again"
        );
        assert!(
            fs::symlink_metadata(ws.join("docs"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "docs/ is not one link again"
        );
        assert_eq!(read(&ws.join("docs/readme.md")), "# docs\n");
        for stale in ["pkg/artifact.txt", "pkg/out"] {
            assert!(gone(&ws.join(stale)), "{stale} survived into the next run");
        }
        assert_eq!(
            tree(outside.path()),
            BTreeMap::from([("keep.txt".to_string(), "outside\n".to_string())]),
            "a write went through the link the last command left"
        );
        assert_eq!(tree(repo.path()), before, "repo_root was mutated");
        assert_eq!(
            next.overlay.copied_files + next.overlay.cloned_files,
            3,
            "notes.txt, package.json and b.ts are restored"
        );
        assert_eq!(next.overlay.linked_dirs, 1, "only docs/ is relinked");
        assert_eq!(next.sync.removed_entries, 2, "pkg/artifact.txt and pkg/out");
    }

    #[test]
    fn deleted_files_vanish_from_a_warm_slot_and_return_on_the_clean_base() {
        let repo = repo().unwrap();
        let slots = ScratchDir::create().unwrap();
        let slot = slots.path().join("slot");
        let warm = WarmSlot::default();
        let caps = ScaffoldCaps::default();
        let base = run(&slot, repo.path(), &warm, &[], &[], caps).unwrap();
        let ws = base.workspace;
        assert_eq!(read(&ws.join("pkg/src/b.ts")), "export const b = 1;\n");

        // A tx renames b.ts to c.ts.
        let renamed = [("pkg/src/c.ts", "export const b = 1;\n")];
        let tx = run(&slot, repo.path(), &warm, &renamed, &["pkg/src/b.ts"], caps).unwrap();
        assert_eq!(tx.sync.state, "warm");
        assert!(
            gone(&ws.join("pkg/src/b.ts")),
            "the deleted b.ts is still there"
        );
        assert_eq!(read(&ws.join("pkg/src/c.ts")), "export const b = 1;\n");

        let again = run(&slot, repo.path(), &warm, &[], &[], caps).unwrap();
        assert_eq!(again.sync.state, "warm");
        assert_eq!(read(&ws.join("pkg/src/b.ts")), "export const b = 1;\n");
        assert!(
            gone(&ws.join("pkg/src/c.ts")),
            "the tx's c.ts leaked into the base run"
        );
        assert!(repo.path().join("pkg/src/b.ts").is_file());
        assert!(gone(&repo.path().join("pkg/src/c.ts")));
    }

    #[test]
    fn a_repo_root_file_changed_since_the_last_run_is_copied_again() {
        let repo = repo().unwrap();
        let slots = ScratchDir::create().unwrap();
        let slot = slots.path().join("slot");
        let warm = WarmSlot::default();
        let caps = ScaffoldCaps::default();
        let ws = run(&slot, repo.path(), &warm, &EDIT, &[], caps)
            .unwrap()
            .workspace;
        fs::write(
            repo.path().join("pkg/notes.txt"),
            "notes, edited upstream\n",
        )
        .unwrap();
        let next = run(&slot, repo.path(), &warm, &EDIT, &[], caps).unwrap();
        assert_eq!(read(&ws.join("pkg/notes.txt")), "notes, edited upstream\n");
        assert_eq!((next.overlay.copied_files, next.sync.reused_files), (1, 3));
    }

    #[test]
    fn a_warm_run_that_fails_part_way_leaves_the_next_one_cold() {
        let repo = repo().unwrap();
        let slots = ScratchDir::create().unwrap();
        let slot = slots.path().join("slot");
        let warm = WarmSlot::default();
        run(
            &slot,
            repo.path(),
            &warm,
            &EDIT,
            &[],
            ScaffoldCaps::default(),
        )
        .unwrap();
        let tight = ScaffoldCaps {
            max_files: 1,
            ..ScaffoldCaps::default()
        };
        let Err(err) = run(&slot, repo.path(), &warm, &EDIT, &[], tight) else {
            panic!("a run over the scaffold cap succeeded");
        };
        assert!(err.contains("scaffold cap"), "{err}");
        assert!(!warm.is_warm(), "a failed run left its manifest behind");
        let next = run(
            &slot,
            repo.path(),
            &warm,
            &EDIT,
            &[],
            ScaffoldCaps::default(),
        )
        .unwrap();
        assert_eq!(next.sync.state, "cold");
        assert_eq!(read(&next.workspace.join("pkg/notes.txt")), "notes\n");
        assert_eq!(
            read(&next.workspace.join("pkg/src/a.ts")),
            "export const a = 2;\n"
        );
        assert!(warm.is_warm());
    }

    #[test]
    fn a_same_length_rewrite_right_after_a_run_is_still_undone() {
        let repo = repo().unwrap();
        let slots = ScratchDir::create().unwrap();
        let slot = slots.path().join("slot");
        let warm = WarmSlot::default();
        let caps = ScaffoldCaps::default();
        for round in 0..3 {
            let ws = run(&slot, repo.path(), &warm, &EDIT, &[], caps)
                .unwrap()
                .workspace;
            assert_eq!(read(&ws.join("pkg/notes.txt")), "notes\n", "round {round}");
            assert_eq!(
                read(&ws.join("pkg/src/a.ts")),
                "export const a = 2;\n",
                "round {round}"
            );
            // At once, likely within the run's last timestamp tick: same lengths, same inodes.
            fs::write(ws.join("pkg/notes.txt"), "NOTES\n").unwrap();
            fs::write(ws.join("pkg/src/a.ts"), "export const a = 9;\n").unwrap();
        }
    }

    struct StubLangAdapter(&'static str);

    impl sace_engine::LanguageAdapter for StubLangAdapter {
        fn language(&self) -> &str {
            self.0
        }

        fn soundness_mode(&self) -> sace_engine::SoundnessMode {
            sace_engine::SoundnessMode::StaticSound
        }

        fn compute_derived_writes(
            &self,
            _snapshot: &Snapshot,
            _writes: &BTreeMap<sace_model::SymbolId, sace_model::SymbolVersion>,
        ) -> BTreeMap<sace_model::SymbolId, sace_model::SymbolVersion> {
            BTreeMap::new()
        }

        fn classify_compat(
            &self,
            _old: &sace_model::Contract,
            _new: &sace_model::Contract,
        ) -> sace_engine::CompatClass {
            sace_engine::CompatClass::Identical
        }

        fn impacted(
            &self,
            _snapshot: &Snapshot,
            _target: &sace_model::SymbolId,
        ) -> BTreeSet<sace_model::SymbolId> {
            BTreeSet::new()
        }

        fn validate_scoped(
            &self,
            _overlay_snapshot: &Snapshot,
            _to_check: &BTreeSet<sace_model::SymbolId>,
        ) -> Result<(), Vec<sace_model::Diagnostic>> {
            Ok(())
        }

        fn project_container(
            &self,
            _snapshot: &Snapshot,
            _container_id: &sace_model::ContainerId,
        ) -> Result<sace_model::ProjectedContainer, String> {
            Err("unused in warm_slot_tests".into())
        }
    }

    #[test]
    fn ghost_source_files_deleted_in_earlier_commits_are_pruned_in_cold_warm_and_ephemeral_runs() {
        let repo = ScratchDir::create().unwrap();
        for (rel, text) in [
            (
                "Cargo.toml",
                "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
            ),
            ("Cargo.lock", "# lock\n"),
            ("package-lock.json", "{\"lockfileVersion\":3}\n"),
            ("src/live.rs", "pub fn live() -> i32 { 1 }\n"),
            ("src/ghost.rs", "pub fn ghost() -> i32 { 0 }\n"),
        ] {
            put(repo.path(), rel, text).unwrap();
        }

        let rust_router =
            sace_engine::RouterAdapter::new().with("rust", Box::new(StubLangAdapter("rust")));
        let sandbox = crate::repo_config::SandboxSection::default();
        let opts = super::warm_slot::OverlayOpts {
            caps: ScaffoldCaps::default(),
            sandbox: &sandbox,
            deps_workspace: None,
            adapter: Some(&rust_router),
        };

        // 1. Cold slot run where `src/ghost.rs` is still part of the snapshot.
        let slots = ScratchDir::create().unwrap();
        let slot = slots.path().join("slot");
        let warm = WarmSlot::default();
        let mut plan_with_ghost = Materialization::full(Snapshot::default(), &BTreeSet::new());
        plan_with_ghost.source_paths =
            BTreeSet::from(["src/live.rs".to_string(), "src/ghost.rs".to_string()]);
        let files_v1 = BTreeMap::from([(
            "src/live.rs".to_string(),
            "pub fn live() -> i32 { 1 }\n".to_string(),
        )]);
        let no_deleted = BTreeSet::new();
        let cold = materialize_slot(
            &slot,
            Some(repo.path()),
            &plan_with_ghost,
            &files_v1,
            &no_deleted,
            opts,
            Some(&warm),
        )
        .unwrap();
        assert_eq!(cold.sync.state, "cold");
        let ws = cold.workspace;
        assert_eq!(
            read(&ws.join("src/live.rs")),
            "pub fn live() -> i32 { 1 }\n"
        );
        assert_eq!(
            read(&ws.join("src/ghost.rs")),
            "pub fn ghost() -> i32 { 0 }\n"
        );
        assert!(ws.join("Cargo.toml").is_file());
        assert!(ws.join("Cargo.lock").is_file());

        // 2. Warm rerun after `src/ghost.rs` was deleted in an earlier commit: it is absent from
        //    BOTH `plan.source_paths` AND `plan.deleted_paths`, yet still lingers in `repo_root`.
        let mut plan_without_ghost = Materialization::full(Snapshot::default(), &BTreeSet::new());
        plan_without_ghost.source_paths = BTreeSet::from(["src/live.rs".to_string()]);
        let files_v2 = BTreeMap::from([(
            "src/live.rs".to_string(),
            "pub fn live() -> i32 { 2 }\n".to_string(),
        )]);
        let warm_run = materialize_slot(
            &slot,
            Some(repo.path()),
            &plan_without_ghost,
            &files_v2,
            &no_deleted,
            opts,
            Some(&warm),
        )
        .unwrap();
        assert_eq!(warm_run.sync.state, "warm");
        assert_eq!(
            read(&ws.join("src/live.rs")),
            "pub fn live() -> i32 { 2 }\n"
        );
        assert!(
            ws.join("Cargo.toml").is_file(),
            "scaffold Cargo.toml must stay"
        );
        assert!(
            ws.join("Cargo.lock").is_file(),
            "scaffold Cargo.lock must stay"
        );
        assert!(
            gone(&ws.join("src/ghost.rs")),
            "warm slot must automatically prune ghost source file"
        );
        assert!(warm_run.sync.removed_entries >= 1);
        assert!(
            repo.path().join("src/ghost.rs").is_file(),
            "repo_root must never be mutated"
        );

        // 3. Fresh cold slot with `src/ghost.rs` absent from both `source_paths` and `deleted_paths`.
        let cold_slot = slots.path().join("cold-slot");
        let cold_only = materialize_slot(
            &cold_slot,
            Some(repo.path()),
            &plan_without_ghost,
            &files_v2,
            &no_deleted,
            opts,
            None,
        )
        .unwrap();
        assert_eq!(cold_only.sync.state, "cold");
        assert_eq!(
            read(&cold_only.workspace.join("src/live.rs")),
            "pub fn live() -> i32 { 2 }\n"
        );
        assert!(cold_only.workspace.join("Cargo.toml").is_file());
        assert!(
            gone(&cold_only.workspace.join("src/ghost.rs")),
            "cold slot must skip ghost source file"
        );

        // 4. Ephemeral workspace (`materialize_with_adapter`) with rust + config adapters:
        //    ghost `.rs` is pruned, while generated `package-lock.json` stays mirrored.
        let poly_router = sace_engine::RouterAdapter::new()
            .with("rust", Box::new(StubLangAdapter("rust")))
            .with("config", Box::new(StubLangAdapter("config")));
        let mut plan_poly = Materialization::full(Snapshot::default(), &BTreeSet::new());
        plan_poly.source_paths =
            BTreeSet::from(["Cargo.toml".to_string(), "src/live.rs".to_string()]);
        let eph = ScratchDir::create().unwrap();
        let proj = super::warm_slot::Projection {
            plan: &plan_poly,
            files: &files_v2,
            deleted: &no_deleted,
            adapter: Some(&poly_router),
        };
        super::warm_slot::materialize_with_adapter(
            Some(repo.path()),
            &proj,
            eph.path(),
            &BTreeSet::new(),
            super::Overlay::default(),
        )
        .unwrap();
        assert!(eph.path().join("src/live.rs").is_file());
        assert!(eph.path().join("Cargo.toml").is_file());
        assert!(
            eph.path().join("package-lock.json").is_file(),
            "generated lockfile must stay mirrored even with config adapter registered"
        );
        assert!(
            gone(&eph.path().join("src/ghost.rs")),
            "ephemeral workspace must skip ghost source file"
        );

        // 5. Empty `plan.source_paths` guard: tests passing `Snapshot::default()` keep disk files.
        let empty_plan = Materialization::full(Snapshot::default(), &BTreeSet::new());
        let empty_slot = slots.path().join("empty-plan-slot");
        let kept = materialize_slot(
            &empty_slot,
            Some(repo.path()),
            &empty_plan,
            &files_v2,
            &no_deleted,
            opts,
            None,
        )
        .unwrap();
        assert!(
            kept.workspace.join("src/ghost.rs").is_file(),
            "empty source_paths must not prune disk files"
        );
    }

    #[test]
    fn ghost_pruner_preserves_symlinks_gitignored_hidden_and_oversized_scaffold_files() {
        let shared = ScratchDir::create().unwrap();
        put(
            shared.path(),
            "tsconfig.base.json",
            "{\"compilerOptions\":{}}\n",
        )
        .unwrap();
        put(shared.path(), "jest.config.js", "module.exports = {};\n").unwrap();

        let make_repo = |init_git: bool| {
            let repo = ScratchDir::create().unwrap();
            for (rel, text) in [
                (
                    "Cargo.toml",
                    "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
                ),
                ("src/live.rs", "pub fn live() -> i32 { 1 }\n"),
                ("src/ghost.rs", "pub fn ghost() -> i32 { 0 }\n"),
                (
                    ".gitignore",
                    "config.local.json\nlocal.toml\nprisma/generated.ts\n",
                ),
                ("config.local.json", "{\"secret\":true}\n"),
                ("local.toml", "debug = true\n"),
                ("prisma/generated.ts", "export const prisma = 1;\n"),
                (".claude/settings.json", "{\"theme\":\"dark\"}\n"),
                ("package-lock.json", "{\"lockfileVersion\":3}\n"),
            ] {
                put(repo.path(), rel, text).unwrap();
            }
            // Oversized JSON fixture (> 8 MiB): never imported by ConfigAdapter.
            let huge = repo.path().join("fixtures/huge.json");
            fs::create_dir_all(huge.parent().unwrap()).unwrap();
            let f = fs::File::create(&huge).unwrap();
            f.set_len(super::warm_slot::GHOST_MAX_FILE_BYTES + 1)
                .unwrap();
            drop(f);

            // Symlinks matching adapter extensions (`config`, `typescript`): never imported.
            sace_host::link_any(
                &shared.path().join("tsconfig.base.json"),
                &repo.path().join("tsconfig.base.json"),
            )
            .unwrap();
            sace_host::link_any(
                &shared.path().join("jest.config.js"),
                &repo.path().join("jest.config.js"),
            )
            .unwrap();

            if init_git {
                // Also test nested `.gitignore` under a real Git work tree.
                put(repo.path(), "prisma/.gitignore", "nested_gen.ts\n").unwrap();
                put(repo.path(), "prisma/nested_gen.ts", "export const n = 1;\n").unwrap();
                let status = sace_host::command("git")
                    .current_dir(repo.path())
                    .args(["init", "-q"])
                    .status()
                    .unwrap();
                assert!(status.success(), "git init failed");
            }
            repo
        };

        let router = sace_engine::RouterAdapter::new()
            .with("rust", Box::new(StubLangAdapter("rust")))
            .with("typescript", Box::new(StubLangAdapter("typescript")))
            .with("config", Box::new(StubLangAdapter("config")));
        let sandbox = crate::repo_config::SandboxSection::default();
        let opts = super::warm_slot::OverlayOpts {
            caps: ScaffoldCaps::default(),
            sandbox: &sandbox,
            deps_workspace: None,
            adapter: Some(&router),
        };

        for init_git in [false, true] {
            let repo = make_repo(init_git);
            let mut plan = Materialization::full(Snapshot::default(), &BTreeSet::new());
            plan.source_paths = BTreeSet::from([
                "Cargo.toml".to_string(),
                "src/live.rs".to_string(),
                // Touch `prisma/`, `fixtures/`, and `.claude/` so walk_overlay enters them.
                "prisma/schema.ts".to_string(),
                "fixtures/keep.rs".to_string(),
                ".claude/keep.rs".to_string(),
            ]);
            let files = BTreeMap::from([
                (
                    "src/live.rs".to_string(),
                    "pub fn live() -> i32 { 2 }\n".to_string(),
                ),
                (
                    "prisma/schema.ts".to_string(),
                    "export const s = 1;\n".to_string(),
                ),
                (
                    "fixtures/keep.rs".to_string(),
                    "pub fn k() {}\n".to_string(),
                ),
                (".claude/keep.rs".to_string(), "pub fn c() {}\n".to_string()),
            ]);
            let no_deleted = BTreeSet::new();

            let check_ws = |ws: &Path, label: &str| {
                assert!(
                    fs::symlink_metadata(ws.join("tsconfig.base.json"))
                        .is_ok_and(|m| m.file_type().is_symlink()),
                    "{label} (git={init_git}): tsconfig.base.json symlink must survive"
                );
                assert!(
                    fs::symlink_metadata(ws.join("jest.config.js"))
                        .is_ok_and(|m| m.file_type().is_symlink()),
                    "{label} (git={init_git}): jest.config.js symlink must survive"
                );
                assert!(
                    ws.join("config.local.json").is_file(),
                    "{label} (git={init_git}): gitignored config.local.json must survive"
                );
                assert!(
                    ws.join("local.toml").is_file(),
                    "{label} (git={init_git}): gitignored local.toml must survive"
                );
                assert!(
                    ws.join("prisma/generated.ts").is_file(),
                    "{label} (git={init_git}): gitignored prisma/generated.ts must survive"
                );
                if init_git {
                    assert!(
                        ws.join("prisma/nested_gen.ts").is_file(),
                        "{label}: nested-gitignored prisma/nested_gen.ts must survive"
                    );
                }
                assert!(
                    ws.join(".claude/settings.json").is_file(),
                    "{label} (git={init_git}): hidden-dir .claude/settings.json must survive"
                );
                assert!(
                    ws.join("fixtures/huge.json").is_file(),
                    "{label} (git={init_git}): oversized fixtures/huge.json must survive"
                );
                assert!(
                    ws.join("package-lock.json").is_file(),
                    "{label} (git={init_git}): package-lock.json must survive"
                );
                assert!(
                    gone(&ws.join("src/ghost.rs")),
                    "{label} (git={init_git}): deleted src/ghost.rs must still be pruned"
                );
            };

            // Cold + warm slot runs.
            let slots = ScratchDir::create().unwrap();
            let slot = slots.path().join("slot");
            let warm = WarmSlot::default();
            let cold = materialize_slot(
                &slot,
                Some(repo.path()),
                &plan,
                &files,
                &no_deleted,
                opts,
                Some(&warm),
            )
            .unwrap();
            assert_eq!(cold.sync.state, "cold");
            check_ws(&cold.workspace, "cold");

            let warm_run = materialize_slot(
                &slot,
                Some(repo.path()),
                &plan,
                &files,
                &no_deleted,
                opts,
                Some(&warm),
            )
            .unwrap();
            assert_eq!(warm_run.sync.state, "warm");
            check_ws(&warm_run.workspace, "warm");

            // Ephemeral workspace run.
            let eph = ScratchDir::create().unwrap();
            let proj = super::warm_slot::Projection {
                plan: &plan,
                files: &files,
                deleted: &no_deleted,
                adapter: Some(&router),
            };
            super::warm_slot::materialize_with_adapter(
                Some(repo.path()),
                &proj,
                eph.path(),
                &BTreeSet::new(),
                super::Overlay::default(),
            )
            .unwrap();
            check_ws(eph.path(), "ephemeral");
        }
    }

    #[test]
    fn committed_reference_paths_recovers_deletions_from_surviving_ancestor_frontier() {
        use sace_engine::{MemoryStore, ObjectStore as _};
        use sace_model::{Commit, Container};

        let make_snap = |paths: &[&str]| {
            let mut containers = BTreeMap::new();
            for p in paths {
                let cid = format!("ctr_{}", p.replace(['/', '.'], "_"));
                containers.insert(
                    cid.clone(),
                    Container::new(cid, "rust", "module", *p, false),
                );
            }
            Snapshot::from_maps(BTreeMap::new(), containers)
        };

        let (mut store, c0_id) =
            MemoryStore::init_with_root(make_snap(&["src/a.rs", "src/b.rs"]), "main");
        let c0 = store.get_commit(&c0_id).unwrap();

        let s1 = store
            .put_snapshot(make_snap(&["src/a.rs", "src/b.rs", "src/c.rs"]))
            .unwrap();
        let c1 = Commit::new(vec![c0_id.clone()], s1.clone(), "t", 1, BTreeSet::new());
        let c1_id = store.put_commit(c1).unwrap();

        let s2 = store
            .put_snapshot(make_snap(&["src/a.rs", "src/c.rs"]))
            .unwrap();
        let c2 = Commit::new(vec![c1_id], s2, "t", 2, BTreeSet::new());
        let c2_id = store.put_commit(c2).unwrap();

        let s3 = store
            .put_snapshot(make_snap(&["src/a.rs", "src/c.rs", "src/d.rs"]))
            .unwrap();
        let c3 = Commit::new(vec![c2_id], s3, "t", 3, BTreeSet::new());
        let c3_id = store.put_commit(c3.clone()).unwrap();
        store.cas_ref("main", Some(&c0_id), c3_id).unwrap();

        // Pin c1 snapshot so GC reclaims c0 (the root) while c1 survives as the frontier.
        store.pin_snapshot("keep-c1", s1.clone()).unwrap();
        store.gc_sweep();
        assert!(
            !store.has_snapshot(&c0.snapshot_id),
            "c0 snapshot should be GCd"
        );
        assert!(store.has_snapshot(&s1), "c1 snapshot should survive");

        let refs = super::committed_reference_paths(&store, &c3);
        assert!(
            refs.contains("src/b.rs"),
            "surviving ancestor frontier must recover src/b.rs deleted in c2: {refs:?}"
        );
    }
}

mod slot_target_ownership_tests {
    use super::*;

    #[test]
    fn only_direct_per_process_slot_children_are_prunable() {
        let repo = Path::new("/tmp/sace-ownership-repo");
        let parent = per_process_target_dir(Some(repo), std::process::id());
        assert!(is_owned_slot_target_dir(&parent.join("slot-0"), Some(repo)));
        assert!(!is_owned_slot_target_dir(&parent, Some(repo)));
        assert!(!is_owned_slot_target_dir(&parent.join("w-abc"), Some(repo)));
        assert!(!is_owned_slot_target_dir(
            Path::new("/tmp/user-shared-cargo-target"),
            Some(repo)
        ));
        assert!(!is_owned_slot_target_dir(
            &per_process_target_dir(Some(repo), std::process::id().wrapping_add(1)).join("slot-0"),
            Some(repo)
        ));
    }
}

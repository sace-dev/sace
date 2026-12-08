mod forge_export_tests {
    use super::super::GitTarget;
    use super::super::stack::export_identity;
    use crate::forge::ForgeKind;

    #[test]
    fn export_identity_keeps_the_legacy_debug_form_whatever_the_forge() {
        let legacy =
            r#"GitTarget { remote: "origin", branch: "main", tracking_ref: "origin-main" }"#;
        assert_eq!(export_identity(&GitTarget::default()), legacy);
        let forged = GitTarget {
            forge: Some(ForgeKind::Gitlab),
            forge_host: Some("gitlab.corp.internal:8443".into()),
            ..GitTarget::default()
        };
        assert_eq!(export_identity(&forged), legacy);
    }

    #[test]
    fn check_refuses_a_forge_host_that_is_not_a_plain_host() {
        let repo = std::env::temp_dir();
        let ghe = GitTarget {
            forge: Some(ForgeKind::Github),
            forge_host: Some("ghe.corp.internal:8443".into()),
            ..GitTarget::default()
        };
        assert!(ghe.check(&repo).is_ok());
        for host in [
            "https://ghe.example",
            "ghe.example/path",
            "-x",
            "a b",
            "ghe.example:0",
        ] {
            let target = GitTarget {
                forge_host: Some(host.into()),
                ..GitTarget::default()
            };
            assert!(target.check(&repo).is_err(), "{host}");
        }
    }
}

mod forge_publish_tests {
    use super::super::ExportedPr;
    use super::super::publish::{BridgeRunner, ForgeRoute, PrText, publish_prs, same_repository};
    use crate::GitBridgeError;
    use crate::forge::{
        CommandRunner, ForgeError, ForgeKind, ForgePort, ForgeRepo, forge_with_runner,
        parse_forge_remote,
    };
    use std::collections::VecDeque;
    use std::process::Command;
    use std::sync::{Arc, Mutex};

    type Calls = Arc<Mutex<Vec<Vec<String>>>>;
    type Reply = Result<String, ForgeError>;

    /// Records every CLI call and answers with queued replies (empty stdout once drained); no
    /// process or network is involved.
    struct MockRunner {
        calls: Calls,
        replies: Mutex<VecDeque<Reply>>,
    }

    impl CommandRunner for MockRunner {
        fn run(&self, program: &str, args: &[String]) -> Result<String, ForgeError> {
            let mut call = vec![program.to_owned()];
            call.extend(args.iter().cloned());
            self.calls.lock().unwrap().push(call);
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(String::new()))
        }
    }

    struct MockForge {
        repo: ForgeRepo,
        port: Box<dyn ForgePort>,
        calls: Calls,
    }

    impl MockForge {
        fn new(remote: &str, kind: Option<ForgeKind>, replies: Vec<Reply>) -> Self {
            let repo = parse_forge_remote(remote, kind, None).unwrap();
            let calls = Calls::default();
            let runner = MockRunner {
                calls: Arc::clone(&calls),
                replies: Mutex::new(replies.into()),
            };
            let port = forge_with_runner(repo.clone(), Box::new(runner));
            Self { repo, port, calls }
        }

        fn route(&self) -> ForgeRoute<'_> {
            ForgeRoute {
                upstream: Some((&self.repo, self.port.as_ref())),
                fork: None,
            }
        }

        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.lock().unwrap().clone()
        }

        /// The subcommand of every recorded call (`list`, `create`, `edit`, `view`, ...).
        fn ops(&self) -> Vec<String> {
            self.calls().iter().map(|call| call[2].clone()).collect()
        }
    }

    fn replies(texts: &[&str]) -> Vec<Reply> {
        texts.iter().map(|text| Ok((*text).to_owned())).collect()
    }

    fn slice(branch: &str, base: &str) -> ExportedPr {
        ExportedPr {
            branch: branch.into(),
            base_branch: base.into(),
            git_sha: "0".repeat(40),
            symbols: Vec::new(),
            files_written: vec!["src/lib.rs".into()],
            files_deleted: Vec::new(),
            compare_url: None,
            pr_url: None,
            instructions: None,
        }
    }

    fn text(metadata: Option<&str>, stack: bool) -> PrText<'_> {
        PrText {
            title: "Export title",
            draft: false,
            template: Some("## Checklist\n\n- [ ] Tests"),
            metadata,
            stack,
        }
    }

    /// The value of a recorded `--flag=value` argument.
    fn flag<'c>(call: &'c [String], name: &str) -> Option<&'c str> {
        call.iter().find_map(|arg| arg.strip_prefix(name))
    }

    /// `text` as a JSON string literal, for scripted `glab` output.
    fn json_string(text: &str) -> String {
        let mut out = String::from("\"");
        for c in text.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                c => out.push(c),
            }
        }
        out.push('"');
        out
    }

    #[test]
    fn github_opens_once_then_reuses_retargets_and_rewrites_only_changed_sections() {
        let remote = "git@github.com:acme/widgets.git";
        let url = "https://github.com/acme/widgets/pull/7";
        let metadata = Some("## Affected tests\n\n- a");
        let first = MockForge::new(remote, None, replies(&["", url]));
        let mut slices = vec![slice("sace/pr/x", "main")];
        publish_prs(
            &mut slices,
            first.route(),
            "main",
            &text(metadata, false),
            true,
        );
        assert_eq!(slices[0].pr_url.as_deref(), Some(url));
        assert_eq!(
            slices[0].compare_url.as_deref(),
            Some("https://github.com/acme/widgets/compare/main...sace/pr/x?expand=1")
        );
        assert_eq!(slices[0].instructions, None);
        assert_eq!(first.ops(), ["list", "create"]);
        let create = &first.calls()[1];
        assert_eq!(flag(create, "--title="), Some("Export title"));
        assert!(!create.iter().any(|arg| arg == "--draft"));
        let body = flag(create, "--body=").unwrap().to_owned();
        assert!(
            body.starts_with("## Checklist\n\n- [ ] Tests\n\n## SACE export\n\nWrote 1 file."),
            "{body}"
        );
        assert!(
            body.ends_with(
                "<!-- sace-export-metadata:start -->\n## Affected tests\n\n- a\n\
                 <!-- sace-export-metadata:end -->"
            ),
            "{body}"
        );

        // Re-export: the PR exists with a stale base and unchanged metadata, so it is
        // retargeted and its description is read but not rewritten.
        let stale = format!("7\t{url}\tdev");
        let second = MockForge::new(remote, None, replies(&[&stale, "", &body]));
        let mut slices = vec![slice("sace/pr/x", "main")];
        publish_prs(
            &mut slices,
            second.route(),
            "main",
            &text(metadata, false),
            true,
        );
        assert_eq!(slices[0].pr_url.as_deref(), Some(url));
        assert_eq!(second.ops(), ["list", "edit", "view"]);
        assert_eq!(
            second.calls()[1][3..],
            ["7", "--repo", "github.com/acme/widgets", "--base", "main"]
        );

        // New metadata replaces only the marked section; human text stays.
        let current = format!("7\t{url}\tmain");
        let edited = format!("Human intro\n\n{body}");
        let third = MockForge::new(remote, None, replies(&[&current, &edited]));
        let mut slices = vec![slice("sace/pr/x", "main")];
        let metadata = Some("## Affected tests\n\n- b");
        publish_prs(
            &mut slices,
            third.route(),
            "main",
            &text(metadata, false),
            true,
        );
        assert_eq!(third.ops(), ["list", "view", "edit"]);
        let updated = flag(&third.calls()[2], "--body=").unwrap().to_owned();
        assert!(
            updated.starts_with("Human intro\n\n## Checklist"),
            "{updated}"
        );
        assert!(
            updated.contains("\n- b\n<!-- sace-export-metadata:end -->"),
            "{updated}"
        );
        assert!(!updated.contains("\n- a\n"), "{updated}");
    }

    #[test]
    fn gitlab_stacks_get_numbered_titles_and_navigation_written_once() {
        let remote = "git@gitlab.com:org/sub/repo.git";
        let mr = |iid: u32| format!("https://gitlab.com/org/sub/repo/-/merge_requests/{iid}");
        let created = |iid: u32| format!("!{iid} Export title\n {}\n", mr(iid));
        let first = MockForge::new(
            remote,
            None,
            replies(&["[]", &created(10), "[]", &created(11)]),
        );
        let mut slices = vec![
            slice("sace/stack/a", "main"),
            slice("sace/stack/b", "sace/stack/a"),
        ];
        publish_prs(&mut slices, first.route(), "main", &text(None, true), true);
        assert_eq!(
            first.ops(),
            ["list", "create", "list", "create", "update", "update"]
        );
        let calls = first.calls();
        assert_eq!(flag(&calls[1], "--title="), Some("[1/2] Export title"));
        assert_eq!(flag(&calls[3], "--title="), Some("[2/2] Export title"));
        assert!(
            calls[3]
                .windows(2)
                .any(|pair| pair == ["--target-branch", "sace/stack/a"])
        );
        assert_eq!((calls[4][3].as_str(), calls[5][3].as_str()), ("10", "11"));
        let bodies: Vec<String> = [&calls[4], &calls[5]]
            .iter()
            .map(|call| flag(call, "--description=").unwrap().to_owned())
            .collect();
        for (body, current) in bodies.iter().zip([1, 2]) {
            assert!(
                body.contains("<!-- sace-stack:start -->\n## PR stack"),
                "{body}"
            );
            assert!(
                body.contains(&format!("| {current} **this PR** | sace/stack/")),
                "{body}"
            );
            assert!(body.contains(&format!("[#11](<{}>)", mr(11))), "{body}");
        }
        assert_eq!(slices[1].pr_url.as_deref(), Some(mr(11).as_str()));

        // Re-export with both MRs open and their navigation current: nothing is written.
        let listed = |iid: u32, target: &str| {
            format!(
                r#"[{{"iid":{iid},"source_project_id":1,"target_project_id":1,"target_branch":"{target}","web_url":"{}"}}]"#,
                mr(iid)
            )
        };
        let viewed = |iid: u32, body: &str| {
            format!(r#"{{"iid":{iid},"description":{}}}"#, json_string(body))
        };
        let second = MockForge::new(
            remote,
            None,
            replies(&[
                &listed(10, "main"),
                &listed(11, "sace/stack/a"),
                &viewed(10, &bodies[0]),
                &viewed(11, &bodies[1]),
            ]),
        );
        let mut slices = vec![
            slice("sace/stack/a", "main"),
            slice("sace/stack/b", "sace/stack/a"),
        ];
        publish_prs(&mut slices, second.route(), "main", &text(None, true), true);
        assert_eq!(second.ops(), ["list", "list", "view", "view"]);
        assert_eq!(slices[0].pr_url.as_deref(), Some(mr(10).as_str()));
    }

    #[test]
    fn bitbucket_azure_and_no_forge_leave_a_compare_link_and_manual_steps() {
        for (remote, kind, needle) in [
            (
                "git@bitbucket.org:team/app.git",
                None,
                "https://bitbucket.org/team/app/pull-requests/new?source=sace%2Fpr%2Fx&dest=main",
            ),
            (
                "https://dev.azure.com/acme/Platform/_git/api",
                None,
                "https://dev.azure.com/acme/Platform/_git/api/pullrequestcreate?sourceRef=sace%2Fpr%2Fx&targetRef=main",
            ),
            (
                "https://code.example.org/team/app.git",
                None,
                "No forge is configured",
            ),
            (
                "https://github.com/acme/widgets.git",
                Some(ForgeKind::None),
                "No forge is configured",
            ),
        ] {
            let target = MockForge::new(remote, kind, Vec::new());
            let mut slices = vec![slice("sace/pr/x", "main")];
            publish_prs(
                &mut slices,
                target.route(),
                "main",
                &text(Some("m"), false),
                true,
            );
            let manual = slices[0].instructions.as_deref().unwrap_or_default();
            assert!(manual.contains(needle), "{remote}: {manual}");
            assert_eq!(slices[0].pr_url, None, "{remote}");
            assert_eq!(
                slices[0].compare_url.is_some(),
                needle.starts_with("https://"),
                "{remote}"
            );
            assert!(target.calls().is_empty(), "{remote}");
        }
    }

    #[test]
    fn fork_exports_link_the_upstream_compare_page_and_open_stacked_prs_in_the_fork() {
        let upstream = MockForge::new("https://github.com/acme/widgets.git", None, Vec::new());
        let fork = MockForge::new(
            "git@github.com:bob/widgets.git",
            None,
            replies(&["", "https://github.com/bob/widgets/pull/3"]),
        );
        let route = ForgeRoute {
            upstream: Some((&upstream.repo, upstream.port.as_ref())),
            fork: Some((&fork.repo, fork.port.as_ref())),
        };
        let mut slices = vec![
            slice("sace/stack/a", "main"),
            slice("sace/stack/b", "sace/stack/a"),
        ];
        publish_prs(&mut slices, route, "main", &text(None, true), true);
        assert_eq!(
            slices[0].compare_url.as_deref(),
            Some("https://github.com/acme/widgets/compare/main...bob:sace/stack/a?expand=1")
        );
        let manual = slices[0].instructions.as_deref().unwrap_or_default();
        assert!(
            manual.contains("https://github.com/bob/widgets") && manual.contains("`main`"),
            "{manual}"
        );
        assert_eq!(slices[0].pr_url, None);
        assert_eq!(
            slices[1].pr_url.as_deref(),
            Some("https://github.com/bob/widgets/pull/3")
        );
        assert!(upstream.calls().is_empty());
        // The stacked PR opens in the fork, then gets its navigation table.
        assert_eq!(fork.ops(), ["list", "create", "edit"]);
    }

    #[test]
    fn a_failing_forge_cli_leaves_instructions_instead_of_failing_the_export() {
        let denied = ForgeError::Command {
            program: "gh".into(),
            message: "HTTP 401: Bad credentials".into(),
        };
        let target = MockForge::new(
            "https://github.com/acme/widgets.git",
            None,
            vec![Err(denied)],
        );
        let mut slices = vec![slice("sace/pr/x", "main")];
        publish_prs(
            &mut slices,
            target.route(),
            "main",
            &text(None, false),
            true,
        );
        let manual = slices[0].instructions.as_deref().unwrap_or_default();
        assert!(manual.contains("HTTP 401"), "{manual}");
        assert!(
            manual.contains("https://github.com/acme/widgets/compare/main...sace/pr/x?expand=1"),
            "{manual}"
        );
        assert_eq!(slices[0].pr_url, None);
    }

    #[test]
    fn without_open_pr_or_a_forge_remote_no_cli_runs() {
        let target = MockForge::new("git@gitlab.com:org/sub/repo.git", None, Vec::new());
        let mut slices = vec![slice("sace/pr/x", "main")];
        publish_prs(
            &mut slices,
            target.route(),
            "main",
            &text(None, false),
            false,
        );
        assert!(slices[0].compare_url.as_deref().is_some_and(|url| {
            url.starts_with("https://gitlab.com/org/sub/repo/-/merge_requests/new?")
        }));
        assert_eq!(slices[0].pr_url, None);
        assert_eq!(slices[0].instructions, None);
        assert!(target.calls().is_empty());

        let local = ForgeRoute {
            upstream: None,
            fork: None,
        };
        let mut slices = vec![slice("sace/pr/x", "main")];
        publish_prs(&mut slices, local, "main", &text(None, false), true);
        assert_eq!(slices[0].compare_url, None);
        assert_eq!(slices[0].instructions, None);
    }

    #[test]
    fn https_fetch_and_ssh_push_of_one_repository_are_not_a_fork() {
        let parse = |remote: &str| parse_forge_remote(remote, None, None).unwrap();
        let upstream = parse("https://github.com/Acme/Widgets.git");
        for same in [
            "git@github.com:acme/widgets.git",
            "ssh://git@github.com:22/acme/widgets",
            "http://github.com/ACME/widgets/",
        ] {
            assert!(same_repository(&upstream, &parse(same)), "{same}");
        }
        for other in [
            "git@github.com:bob/widgets.git",
            "git@github.com:acme/gadgets.git",
            "git@gitlab.com:acme/widgets.git",
        ] {
            assert!(!same_repository(&upstream, &parse(other)), "{other}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn bridge_runner_applies_the_host_credentials_and_scrubs_them_from_errors() {
        let dir = std::env::temp_dir();
        let seen = Mutex::new(Vec::new());
        let configure = |url: &str, command: &mut Command| -> Result<(), GitBridgeError> {
            seen.lock().unwrap().push(url.to_owned());
            command.env("GH_TOKEN", "s3cret-token");
            Ok(())
        };
        let runner = BridgeRunner {
            dir: &dir,
            url: "https://github.com/acme/widgets.git",
            configure: &configure,
        };
        let script = |body: &str| vec!["-c".to_owned(), body.to_owned()];
        let output = runner
            .run(
                "sh",
                &script("printf '  %s %s\\n' \"$GH_TOKEN\" \"$GH_PROMPT_DISABLED\""),
            )
            .unwrap();
        assert_eq!(output, "s3cret-token 1");
        let error = runner
            .run("sh", &script("echo \"denied for $GH_TOKEN\" >&2; exit 3"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("denied for"), "{error}");
        assert!(!error.contains("s3cret-token"), "{error}");
        assert_eq!(
            *seen.lock().unwrap(),
            ["https://github.com/acme/widgets.git"; 2]
        );
    }
}

#[cfg(unix)]
mod bridge_command_tests {
    use super::super::transport::run_bridge_command_within;
    use std::fs;
    use std::process::Stdio;
    use std::time::Duration;

    fn alive(pid: &str) -> bool {
        sace_host::command("kill")
            .args(["-0", pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// #236: a timed-out bridge command loses its WHOLE process tree. The old runner only
    /// `child.kill()`ed the direct child, so a `git` that started `ssh` (here: a `sleep`
    /// grandchild) kept running after the timeout.
    #[test]
    fn a_timed_out_bridge_command_reaps_its_grandchildren() {
        let pid_file =
            std::env::temp_dir().join(format!("sace-git-bridge-tree-{}.pid", std::process::id()));
        let _ = fs::remove_file(&pid_file);
        let mut command = sace_host::command("sh");
        command
            .args(["-c", "sleep 60 & echo $! > \"$1\"; wait", "sh"])
            .arg(&pid_file);
        let error = run_bridge_command_within(
            command,
            "fake fetch",
            Duration::from_millis(400),
            Stdio::null(),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("timed out after 400 ms"), "{error}");
        let grandchild = fs::read_to_string(&pid_file).unwrap();
        let grandchild = grandchild.trim();
        let mut gone = false;
        for _ in 0..200 {
            if !alive(grandchild) {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = fs::remove_file(&pid_file);
        assert!(gone, "grandchild {grandchild} survived the bridge timeout");
    }

    #[test]
    fn a_quick_bridge_command_returns_its_stdout_and_failures_their_stderr() {
        let mut ok = sace_host::command("sh");
        ok.args(["-c", "printf hello"]);
        assert_eq!(
            run_bridge_command_within(ok, "echo", Duration::from_secs(30), Stdio::null()).unwrap(),
            "hello"
        );
        let mut failing = sace_host::command("sh");
        failing.args(["-c", "echo boom >&2; exit 3"]);
        let error =
            run_bridge_command_within(failing, "fail", Duration::from_secs(30), Stdio::null())
                .unwrap_err()
                .to_string();
        assert!(
            error.contains("fail failed") && error.contains("boom"),
            "{error}"
        );
    }
}

fn run_plumbing_git_stdin(
    repo: &std::path::Path,
    args: &[&str],
    index: Option<&std::path::Path>,
    stdin: &[u8],
) -> String {
    use std::io::Write as _;
    use std::process::Stdio;
    let mut cmd = crate::git_command(repo);
    if let Some(idx) = index {
        cmd.env("GIT_INDEX_FILE", idx);
    }
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    child.stdin.take().unwrap().write_all(stdin).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn ref_apply_index_slice(
    repo: &std::path::Path,
    ref_index: &std::path::Path,
    upserts: &[(&str, &str, &[u8])],
    deletes: &[&str],
) -> String {
    // @sace-calls run_plumbing_git_stdin
    use std::io::Write as _;
    let zero = "0".repeat(40);
    let mut info = Vec::new();
    for &(rel, mode, bytes) in upserts {
        let oid = run_plumbing_git_stdin(
            repo,
            &[
                "-c",
                "core.safecrlf=false",
                "hash-object",
                "-w",
                "--stdin",
                &format!("--path={rel}"),
            ],
            Some(ref_index),
            bytes,
        );
        write!(info, "{mode} {}\t{rel}\0", oid.trim()).unwrap();
    }
    for &rel in deletes {
        write!(info, "0 {zero}\t{rel}\0").unwrap();
    }
    run_plumbing_git_stdin(
        repo,
        &["update-index", "-z", "--index-info"],
        Some(ref_index),
        &info,
    );
    run_plumbing_git_stdin(repo, &["write-tree"], Some(ref_index), &[])
        .trim()
        .to_owned()
}

fn insert_py_file(
    adapter: &sace_adapter_py::PyAdapter,
    snap: &mut sace_model::Snapshot,
    path: &str,
    fn_name: &str,
    val: usize,
) -> (sace_model::ContainerId, String) {
    use sace_engine::LanguageAdapter as _;
    let body = format!("def {fn_name}():\n    return {val}\n");
    let part = adapter.parse_in_memory(path, &body).unwrap();
    let cid = part.containers.keys().next().unwrap().clone();
    snap.containers.extend(part.containers);
    snap.symbols.extend(part.symbols);
    (cid, body)
}

fn bump_py_symbol(
    snap: &mut sace_model::Snapshot,
    path: &str,
    new_val: usize,
) -> sace_model::ContainerId {
    let cid = snap
        .containers
        .values()
        .find(|c| c.path_meta == path)
        .unwrap()
        .container_id
        .clone();
    for sv in snap.symbols.values_mut() {
        if sv.container_id == cid && sv.alive {
            sv.body = format!("def {}():\n    return {new_val}\n", sv.display_name);
            sv.version_hash = format!("vh_{}_{new_val}", sv.symbol_id);
        }
    }
    cid
}

fn init_equiv_repo(repo: &std::path::Path) -> String {
    // @sace-calls run_plumbing_git_stdin
    let write = |rel: &str, body: &[u8]| {
        let dest = repo.join(rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(dest, body).unwrap();
    };
    std::fs::create_dir(repo).unwrap();
    crate::git(repo, &["init", "-q"]).unwrap();
    crate::git(repo, &["config", "user.name", "SACE Test"]).unwrap();
    crate::git(repo, &["config", "user.email", "sace@example.test"]).unwrap();
    crate::git(repo, &["config", "core.autocrlf", "false"]).unwrap();
    write(".gitattributes", b"*.py text eol=crlf\n");
    write(".gitignore", b"ignored/\n");
    write("foo-bar.py", b"def foo_bar():\r\n    return 1\r\n");
    write("foo/x.py", b"def x():\r\n    return 1\r\n");
    write("foo_baz.py", b"def foo_baz():\r\n    return 1\r\n");
    write("scripts/run.py", b"def run():\r\n    return 1\r\n");
    write("deep/nested/only.py", b"def only():\r\n    return 1\r\n");
    crate::git(repo, &["add", "-A"]).unwrap();
    let run_oid = crate::git(repo, &["rev-parse", ":scripts/run.py"]).unwrap();
    let link_oid =
        run_plumbing_git_stdin(repo, &["hash-object", "-w", "--stdin"], None, b"foo/x.py");
    let sub_oid = "1".repeat(40);
    let special = format!(
        "100755 {}\tscripts/run.py\0120000 {}\tlink.txt\0160000 {sub_oid}\tvendor/sub\0",
        run_oid.trim(),
        link_oid.trim()
    );
    run_plumbing_git_stdin(
        repo,
        &["update-index", "-z", "--index-info"],
        None,
        special.as_bytes(),
    );
    crate::git(repo, &["commit", "-q", "-m", "base"]).unwrap();
    crate::git(repo, &["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_owned()
}

#[test]
fn multi_slice_index_trees_match_git_read_tree_write_tree_bit_for_bit() {
    // @sace-calls init_equiv_repo
    // @sace-calls ref_apply_index_slice
    // @sace-calls insert_py_file
    // @sace-calls bump_py_symbol
    // @sace-calls run_plumbing_git_stdin
    use crate::plumbing::SliceIndex;
    use sace_engine::LanguageAdapter as _;
    use std::collections::BTreeSet;

    let dir = sace_host::ScratchDir::new("plumbing-equiv").unwrap();
    let repo = dir.path().join("repo");
    let base_sha = init_equiv_repo(&repo);
    let adapter = sace_adapter_py::PyAdapter::new();
    let base_snap = adapter.import_repo(&repo.to_string_lossy()).unwrap();
    let mut index = SliceIndex::new(&repo, "", &base_sha).unwrap();
    let ref_index = dir.path().join("ref.index");
    run_plumbing_git_stdin(&repo, &["read-tree", &base_sha], Some(&ref_index), &[]);

    // Slice 1: modify existing + executable, add 2 new nested files + ignored file.
    let mut s1 = base_snap.clone();
    let c_x = bump_py_symbol(&mut s1, "foo/x.py", 2);
    let c_run = bump_py_symbol(&mut s1, "scripts/run.py", 2);
    let (c_one, _) = insert_py_file(&adapter, &mut s1, "pkg/a/one.py", "one", 10);
    let (c_two, _) = insert_py_file(&adapter, &mut s1, "pkg/b/two.py", "two", 20);
    let (c_ign, _) = insert_py_file(&adapter, &mut s1, "ignored/skip.py", "skip", 99);
    let s1_ctrs: BTreeSet<_> = [c_x, c_run, c_one, c_two, c_ign].into_iter().collect();
    let staged1 = index
        .stage_snapshots(&adapter, &base_snap, &s1, &s1_ctrs, true)
        .unwrap();
    assert!(!staged1.files_written.iter().any(|p| p == "ignored/skip.py"));
    let sha1 = index.commit("sace/test/s1", "slice 1").unwrap();
    let ref_t1 = ref_apply_index_slice(
        &repo,
        &ref_index,
        &[
            ("foo/x.py", "100644", b"def x():\r\n    return 2\r\n"),
            (
                "scripts/run.py",
                "100755",
                b"def run():\r\n    return 2\r\n",
            ),
            ("pkg/a/one.py", "100644", b"def one():\n    return 10\n"),
            ("pkg/b/two.py", "100644", b"def two():\n    return 20\n"),
        ],
        &[],
    );
    assert_eq!(
        crate::git(&repo, &["rev-parse", &format!("{sha1}^{{tree}}")])
            .unwrap()
            .trim(),
        ref_t1
    );

    // Slice 2: modify sorting-adjacent files foo-bar.py & foo_baz.py.
    let mut s2 = s1.clone();
    let s2_ctrs: BTreeSet<_> = [
        bump_py_symbol(&mut s2, "foo-bar.py", 3),
        bump_py_symbol(&mut s2, "foo_baz.py", 4),
    ]
    .into_iter()
    .collect();
    index
        .stage_snapshots(&adapter, &s1, &s2, &s2_ctrs, true)
        .unwrap();
    let sha2 = index.commit("sace/test/s2", "slice 2").unwrap();
    let ref_t2 = ref_apply_index_slice(
        &repo,
        &ref_index,
        &[
            (
                "foo-bar.py",
                "100644",
                b"def foo_bar():\r\n    return 3\r\n",
            ),
            (
                "foo_baz.py",
                "100644",
                b"def foo_baz():\r\n    return 4\r\n",
            ),
        ],
        &[],
    );
    assert_eq!(
        crate::git(&repo, &["rev-parse", &format!("{sha2}^{{tree}}")])
            .unwrap()
            .trim(),
        ref_t2
    );

    // Slice 3: delete deep/nested/only.py so empty ancestor directories are pruned.
    let mut s3 = s2.clone();
    let c_only = s3
        .containers
        .values()
        .find(|c| c.path_meta == "deep/nested/only.py")
        .unwrap()
        .container_id
        .clone();
    s3.containers.remove(&c_only);
    s3.symbols.retain(|_, sv| sv.container_id != c_only);
    let s3_ctrs: BTreeSet<_> = [c_only].into_iter().collect();
    index
        .stage_snapshots(&adapter, &s2, &s3, &s3_ctrs, true)
        .unwrap();
    let sha3 = index.commit("sace/test/s3", "slice 3").unwrap();
    let ref_t3 = ref_apply_index_slice(&repo, &ref_index, &[], &["deep/nested/only.py"]);
    assert_eq!(
        crate::git(&repo, &["rev-parse", &format!("{sha3}^{{tree}}")])
            .unwrap()
            .trim(),
        ref_t3
    );

    // Slice 4: modify pkg/a/one.py created in Slice 1 (verifies warm incremental dir cache).
    let mut s4 = s3.clone();
    let s4_ctrs: BTreeSet<_> = [bump_py_symbol(&mut s4, "pkg/a/one.py", 11)]
        .into_iter()
        .collect();
    index
        .stage_snapshots(&adapter, &s3, &s4, &s4_ctrs, true)
        .unwrap();
    let sha4 = index.commit("sace/test/s4", "slice 4").unwrap();
    let ref_t4 = ref_apply_index_slice(
        &repo,
        &ref_index,
        &[("pkg/a/one.py", "100644", b"def one():\n    return 11\n")],
        &[],
    );
    assert_eq!(
        crate::git(&repo, &["rev-parse", &format!("{sha4}^{{tree}}")])
            .unwrap()
            .trim(),
        ref_t4
    );

    let listing = crate::git(&repo, &["ls-tree", "-r", &sha4]).unwrap();
    assert!(listing.contains("100755 blob") && listing.contains("scripts/run.py"));
    assert!(listing.contains("120000 blob") && listing.contains("link.txt"));
    assert!(listing.contains("160000 commit") && listing.contains("vendor/sub"));
    assert!(!listing.contains("deep/") && !listing.contains("ignored/"));
    let blob = run_plumbing_git_stdin(
        &repo,
        &["cat-file", "blob", &format!("{sha4}:foo/x.py")],
        None,
        &[],
    );
    assert_eq!(blob, "def x():\n    return 2\n");
}

#[test]
fn scoped_snapshot_export_and_receipts_match_full_on_large_snapshot() {
    // @sace-calls insert_py_file
    // @sace-calls bump_py_symbol
    // @sace-calls run_plumbing_git_stdin
    use crate::plumbing::SliceIndex;
    use crate::surgical::{export_changed_containers, scoped_snapshot_for};
    use crate::{PlannedExportOp, export_receipts};
    use std::collections::{BTreeMap, BTreeSet};
    use std::io::Write as _;

    let dir = sace_host::ScratchDir::new("scoped-scale").unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    crate::git(&repo, &["init", "-q"]).unwrap();
    crate::git(&repo, &["config", "user.name", "SACE Test"]).unwrap();
    crate::git(&repo, &["config", "user.email", "sace@example.test"]).unwrap();

    let adapter = sace_adapter_py::PyAdapter::new();
    let mut base = sace_model::Snapshot {
        snapshot_id: "snap_base".into(),
        symbols: BTreeMap::new(),
        containers: BTreeMap::new(),
    };
    let mut idx_info = Vec::new();
    for i in 0..200_usize {
        let path = format!("mods/g{:02}/m{i:03}.py", i % 20);
        let (_, body) = insert_py_file(&adapter, &mut base, &path, &format!("f_{i}"), i);
        let oid = run_plumbing_git_stdin(
            &repo,
            &["hash-object", "-w", "--stdin"],
            None,
            body.as_bytes(),
        );
        write!(idx_info, "100644 {}\t{path}\0", oid.trim()).unwrap();
    }
    run_plumbing_git_stdin(
        &repo,
        &["update-index", "-z", "--index-info"],
        None,
        &idx_info,
    );
    crate::git(&repo, &["commit", "-q", "-m", "base 200"]).unwrap();
    let base_sha = crate::git(&repo, &["rev-parse", "HEAD"])
        .unwrap()
        .trim()
        .to_owned();

    let mut target = base.clone();
    target.snapshot_id = "snap_target".into();
    let changed_cid = bump_py_symbol(&mut target, "mods/g05/m005.py", 999);
    let (added_cid, _) =
        insert_py_file(&adapter, &mut target, "mods/new_dir/added.py", "added", 42);

    let candidates: BTreeSet<_> = [changed_cid, added_cid].into_iter().collect();
    let scoped_target = scoped_snapshot_for(&target, Some(&candidates));
    assert_eq!(scoped_target.containers.len(), 2);
    assert_eq!(scoped_target.symbols.len(), 2);
    let index = SliceIndex::new(&repo, "", &base_sha).unwrap();
    let ops_scoped =
        export_changed_containers(&adapter, &base, &target, Some(&candidates), &index).unwrap();
    let ops_full = export_changed_containers(&adapter, &base, &target, None, &index).unwrap();
    let summarize = |ops: Vec<PlannedExportOp>| -> Vec<(String, String)> {
        ops.into_iter()
            .map(|op| match op {
                PlannedExportOp::Write { rel, text, .. } => (rel, text),
                PlannedExportOp::Remove(rel) => (rel, "<remove>".into()),
                PlannedExportOp::SkipIdentical(rel) => (rel, "<skip>".into()),
            })
            .collect()
    };
    assert_eq!(summarize(ops_scoped), summarize(ops_full));

    let files_written = vec!["mods/g05/m005.py".into(), "mods/new_dir/added.py".into()];
    assert_eq!(
        export_receipts(&scoped_target, &files_written),
        export_receipts(&target, &files_written)
    );
}

use super::{
    Decision, GuardEnv, GuardOptions, MUTATION_HINT, OPEN_TX_HINT, READ_HINT, SHELL_WRITE_HINT,
    STRICT_GIT_HINT, WORKTREE_HINT, evaluate_hook, glob_match, parse_payload, run_hook,
    split_command,
};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

struct Fixture {
    base: PathBuf,
    repo: PathBuf,
    home: PathBuf,
    outside: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let base =
            std::env::temp_dir().join(format!("sace-hook-guard-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let repo = base.join("repo");
        let home = base.join("home");
        let outside = base.join("elsewhere");
        for dir in [
            repo.join("src"),
            repo.join(".sace"),
            repo.join(".git"),
            home.join("data"),
            outside.clone(),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(repo.join("src/lib.rs"), "pub fn demo() {}\n").unwrap();
        fs::write(repo.join(".gitignore"), "/scratch/\n*.tmp\n").unwrap();
        fs::write(outside.join("notes.rs"), "fn main() {}\n").unwrap();
        let registry = json!({
            "version": 1,
            "repos": [{"repo_id": "demo", "repo_root": repo, "adapters": []}],
        });
        fs::write(home.join("data/registry.json"), registry.to_string()).unwrap();
        Self {
            base,
            repo,
            home,
            outside,
        }
    }

    fn env(&self) -> GuardEnv {
        GuardEnv {
            bypass: false,
            allow_branch: false,
            guard_reads: true,
            strict_git: false,
            homes: vec![self.home.clone()],
            cwd: None,
        }
    }

    fn decide(&self, tool: &str, input: Value) -> Decision {
        self.decide_with(tool, input, GuardOptions::default(), &self.env())
    }

    fn decide_with(
        &self,
        tool: &str,
        input: Value,
        options: GuardOptions,
        env: &GuardEnv,
    ) -> Decision {
        let mut payload = json!({"tool_name": tool, "cwd": self.repo});
        payload["tool_input"] = input;
        evaluate_hook(&payload, options, env)
    }

    fn bash(&self, command: &str) -> Decision {
        self.decide("Bash", json!({"command": command}))
    }

    fn write_session(&self, name: &str, session: &Value) {
        let dir = self.home.join("sgp-sessions");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{name}.json")), session.to_string()).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn denied_with(decision: &Decision, hint: &str) -> bool {
    decision == &Decision::Deny(hint.to_string())
}

fn path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[test]
fn hook_guard_allows_everything_outside_sace_repos() {
    let fixture = Fixture::new("outside");
    let payload = |tool: &str, input: Value| json!({"tool_name": tool, "tool_input": input, "cwd": fixture.outside});
    let env = fixture.env();
    for (tool, input) in [
        (
            "Edit",
            json!({"file_path": "notes.rs", "old_string": "a", "new_string": "b"}),
        ),
        (
            "Write",
            json!({"file_path": path(&fixture.outside.join("new.rs"))}),
        ),
        ("Read", json!({"file_path": "notes.rs"})),
        ("Grep", json!({"pattern": "main"})),
        (
            "Bash",
            json!({"command": "git worktree add ../wt && rg main ."}),
        ),
    ] {
        let decision = evaluate_hook(&payload(tool, input), GuardOptions::default(), &env);
        assert_eq!(decision, Decision::Allow, "{tool}");
    }
    // Writing an outside path from inside the repository is allowed too.
    let outside = path(&fixture.outside.join("notes.rs"));
    assert_eq!(
        fixture.decide("Write", json!({"file_path": outside})),
        Decision::Allow
    );
    assert_eq!(
        fixture.decide("Write", json!({"file_path": "../elsewhere/x.rs"})),
        Decision::Allow
    );
}

#[test]
fn hook_guard_bypass_env_allows_everything() {
    let fixture = Fixture::new("bypass");
    let env = GuardEnv {
        bypass: true,
        ..fixture.env()
    };
    let options = GuardOptions::default();
    for (tool, input) in [
        ("Edit", json!({"file_path": "src/lib.rs"})),
        ("Read", json!({"file_path": "src/lib.rs"})),
        ("Bash", json!({"command": "git worktree add ../wt"})),
    ] {
        assert_eq!(
            fixture.decide_with(tool, input, options, &env),
            Decision::Allow
        );
    }
}

#[test]
fn hook_guard_denies_raw_mutations_of_tracked_paths() {
    let fixture = Fixture::new("mutations");
    let lib = path(&fixture.repo.join("src/lib.rs"));
    for (tool, input) in [
        (
            "Edit",
            json!({"file_path": lib, "old_string": "demo", "new_string": "x"}),
        ),
        ("Edit", json!({"file_path": "src/lib.rs"})),
        (
            "Write",
            json!({"file_path": "src/new_module.rs", "content": "fn x() {}"}),
        ),
        (
            "MultiEdit",
            json!({"file_path": "./src/../src/lib.rs", "edits": []}),
        ),
        (
            "NotebookEdit",
            json!({"notebook_path": "src/analysis.ipynb"}),
        ),
    ] {
        let decision = fixture.decide(tool, input);
        assert!(
            denied_with(&decision, MUTATION_HINT),
            "{tool}: {decision:?}"
        );
    }
    let Decision::Deny(reason) = fixture.decide("Write", json!({"file_path": lib})) else {
        panic!("tracked write must be denied");
    };
    assert!(reason.contains("sgp edit") && reason.contains("SACE_BYPASS_GUARD=1"));
}

#[test]
fn hook_guard_allows_mutations_of_exempt_and_ignored_paths() {
    let fixture = Fixture::new("exempt");
    fs::write(
        fixture.repo.join(".sace/ignore"),
        "# local notes\ndocs/drafts/\n",
    )
    .unwrap();
    for file in [
        ".sace/session.json",
        ".agents/hooks.json",
        ".git/config",
        "target/debug/build.rs",
        "node_modules/pkg/index.js",
        "crates/x/target/out.rs",
        "scratch/notes.md",
        "src/cache.tmp",
        "docs/drafts/plan.md",
        "../elsewhere/notes.rs",
    ] {
        let decision = fixture.decide("Write", json!({"file_path": file}));
        assert_eq!(decision, Decision::Allow, "{file}");
    }
    // Anchored patterns only match at the root.
    let decision = fixture.decide("Write", json!({"file_path": "src/scratch/keep.rs"}));
    assert!(denied_with(&decision, MUTATION_HINT));
    assert_eq!(fixture.decide("Edit", json!({})), Decision::Allow);
}

#[test]
fn hook_guard_denies_raw_reads_unless_mutations_only() {
    let fixture = Fixture::new("reads");
    for (tool, input) in [
        ("Read", json!({"file_path": "src/lib.rs"})),
        ("Grep", json!({"pattern": "demo", "path": "src"})),
        ("Grep", json!({"pattern": "demo"})),
        ("Glob", json!({"pattern": "**/*.rs"})),
    ] {
        let decision = fixture.decide(tool, input);
        assert!(denied_with(&decision, READ_HINT), "{tool}: {decision:?}");
    }
    let mutations_only = GuardOptions {
        mutations_only: true,
        ..GuardOptions::default()
    };
    let reads_off = GuardEnv {
        guard_reads: false,
        ..fixture.env()
    };
    for (options, env) in [
        (mutations_only, fixture.env()),
        (GuardOptions::default(), reads_off),
    ] {
        let read = json!({"file_path": "src/lib.rs"});
        assert_eq!(
            fixture.decide_with("Read", read, options, &env),
            Decision::Allow
        );
        let grep = json!({"pattern": "demo"});
        assert_eq!(
            fixture.decide_with("Grep", grep, options, &env),
            Decision::Allow
        );
        let decision =
            fixture.decide_with("Bash", json!({"command": "rg demo src/"}), options, &env);
        assert_eq!(decision, Decision::Allow);
        // Writes stay guarded.
        let write = json!({"file_path": "src/lib.rs"});
        let decision = fixture.decide_with("Write", write, options, &env);
        assert!(denied_with(&decision, MUTATION_HINT));
    }
    for file in [
        ".git/HEAD",
        ".sace/ignore",
        ".agents/skills/sace-init/SKILL.md",
        "server.log",
        "../elsewhere/notes.rs",
    ] {
        assert_eq!(
            fixture.decide("Read", json!({"file_path": file})),
            Decision::Allow,
            "{file}"
        );
    }
    assert_eq!(
        fixture.decide("Grep", json!({"pattern": "x", "path": ".git"})),
        Decision::Allow
    );
}

#[test]
fn hook_guard_bash_steers_worktrees_searches_and_shell_writes() {
    let fixture = Fixture::new("bash");
    let outside = path(&fixture.outside);
    let denied = [
        ("git worktree add ../wt -b topic", WORKTREE_HINT),
        ("git -C src worktree list", WORKTREE_HINT),
        ("rg foo src/", READ_HINT),
        ("rg foo", READ_HINT),
        ("grep -rn foo .", READ_HINT),
        ("cd src && grep -R demo", READ_HINT),
        ("FOO=1 sudo rg -t rust demo", READ_HINT),
        ("sed -i 's/demo/x/' src/lib.rs", SHELL_WRITE_HINT),
        ("sed -i.bak -e 's/a/b/' src/lib.rs", SHELL_WRITE_HINT),
        ("echo hi > src/lib.rs", SHELL_WRITE_HINT),
        ("echo hi >>src/new.rs", SHELL_WRITE_HINT),
        ("cat <<'EOF' > src/gen.rs\nfn x() {}\nEOF", SHELL_WRITE_HINT),
        ("cat <<EOF\nx > y\nEOF\nrg demo src", READ_HINT),
        ("printf x | tee -a src/lib.rs", SHELL_WRITE_HINT),
    ];
    for (command, hint) in denied {
        let decision = fixture.bash(command);
        assert!(denied_with(&decision, hint), "{command}: {decision:?}");
    }
    let allowed = [
        "sgp grep foo".to_string(),
        "sgp edit src/lib.rs::demo < /dev/stdin".to_string(),
        "sgp edit src/lib.rs::demo <<'EOF'\npub fn demo() -> bool { 1 > 0 } // rg x src\nEOF"
            .to_string(),
        "sgp edit src/lib.rs::demo <<-\"END\" && git status\n\tlet a = b >> c;\n\tEND".to_string(),
        "sgp write-file src/new.rs <<< 'fn x() {}'".to_string(),
        "sgp delete-file src/old.rs".to_string(),
        "sgp delete-file src/old.rs && sgp commit -m 'drop old'".to_string(),
        "sace sgp --json '{\"steps\":[]}'".to_string(),
        "git status".to_string(),
        "git diff && git log --oneline -5".to_string(),
        "git fetch origin".to_string(),
        "cargo nextest run -p sace-server 2>&1 | grep -E 'FAIL|PASS'".to_string(),
        "cargo test > /dev/null 2>&1".to_string(),
        "npm test; pytest -q".to_string(),
        "sed -n 1,20p src/lib.rs".to_string(),
        "echo hi > scratch/out.txt".to_string(),
        "echo '> src/lib.rs' # quoted".to_string(),
        "grep demo".to_string(),
        format!("rg demo {outside}"),
        format!("cd {outside} && rg demo && echo x > notes.rs"),
        "git rebase origin/main".to_string(),
        "git commit -am wip && git push".to_string(),
    ];
    for command in &allowed {
        assert_eq!(fixture.bash(command), Decision::Allow, "{command}");
    }
}

#[test]
fn hook_guard_git_history_commands_respect_open_sticky_tx() {
    let fixture = Fixture::new("sticky");
    let history = [
        "git rebase origin/main",
        "git commit -m wip",
        "git push origin HEAD",
        "git merge --squash topic",
        "git -c user.name=x commit --amend",
    ];
    for command in history {
        assert_eq!(fixture.bash(command), Decision::Allow, "{command}");
    }
    fixture.write_session(
        "closed",
        &json!({"session_id": "a", "repo_id": "demo", "tx_id": null}),
    );
    fixture.write_session(
        "other",
        &json!({"session_id": "b", "repo_id": "other", "tx_id": 9}),
    );
    fs::write(fixture.home.join("sgp-sessions/garbage.json"), "{not json").unwrap();
    for command in history {
        assert_eq!(fixture.bash(command), Decision::Allow, "{command}");
    }
    fixture.write_session(
        "open",
        &json!({"session_id": "c", "repo_id": "demo", "tx_id": 42, "ref_name": "feat"}),
    );
    for command in history {
        let decision = fixture.bash(command);
        assert!(
            denied_with(&decision, OPEN_TX_HINT),
            "{command}: {decision:?}"
        );
    }
    let Decision::Deny(reason) = fixture.bash("git rebase -i HEAD~3") else {
        panic!("rebase with an open tx must be denied");
    };
    assert!(reason.contains("sgp commit") && reason.contains("sgp export-git"));
    // Read-only Git stays allowed, and other repositories are unaffected.
    assert_eq!(fixture.bash("git status && git log"), Decision::Allow);
    let outside = path(&fixture.outside);
    assert_eq!(
        fixture.bash(&format!("git -C {outside} commit -m x")),
        Decision::Allow
    );
}

#[test]
fn hook_guard_recognizes_nearest_project_config_without_a_home() {
    let fixture = Fixture::new("project-config");
    let outer = fixture.outside.join("outer");
    let project = outer.join("nested");
    let file = project.join("src/main.rs");
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    let input = json!({"file_path": file});
    let env = GuardEnv {
        homes: Vec::new(),
        ..fixture.env()
    };
    let decide = || fixture.decide_with("Edit", input.clone(), GuardOptions::default(), &env);

    assert_eq!(decide(), Decision::Allow);
    fs::write(outer.join("sace.toml"), "").unwrap();
    fs::write(outer.join(".gitignore"), "/nested/\n").unwrap();
    assert_eq!(decide(), Decision::Allow);
    fs::write(project.join("sace.toml"), "").unwrap();
    assert!(denied_with(&decide(), MUTATION_HINT));
}

#[test]
fn hook_guard_recognizes_registered_remote_checkouts_only() {
    let fixture = Fixture::new("remote-config");
    let remote = fixture.base.join("remote with spaces");
    let nearby = fixture.base.join("remote with spaces other");
    fs::create_dir_all(remote.join("src")).unwrap();
    fs::create_dir_all(nearby.join("src")).unwrap();
    fs::write(
        fixture.home.join("remotes.toml"),
        format!(
            "legacy_invite_hash = \"sace://remote.example/demo\"\n{} = \"sace://remote.example/demo\"\n",
            json!(remote),
        ),
    )
    .unwrap();

    for (root, expected) in [
        (remote, Decision::deny(READ_HINT)),
        (nearby, Decision::Allow),
    ] {
        let payload = json!({"tool_name": "Read", "tool_input": {"file_path": "lib.rs"}, "cwd": root.join("src")});
        assert_eq!(
            evaluate_hook(&payload, GuardOptions::default(), &fixture.env()),
            expected
        );
    }
}

#[test]
fn hook_guard_fails_open_on_malformed_payloads() {
    for input in ["", "   \n", "not json", "[1,2]", "42", "{\"tool_name\":"] {
        assert!(parse_payload(input).is_err(), "{input:?}");
    }
    let fixture = Fixture::new("malformed");
    let env = fixture.env();
    let options = GuardOptions::default();
    let repo = path(&fixture.repo);
    for payload in [
        json!({}),
        json!({"tool_name": 7}),
        json!({"toolCall": {"name": 7, "args": {"Path": "src/lib.rs"}}, "cwd": repo}),
        json!({"toolCall": {"name": "edit_file", "args": "src/lib.rs"}, "cwd": repo}),
        json!({"tool_name": "Edit"}),
        json!({"tool_name": "Edit", "tool_input": "src/lib.rs", "cwd": repo}),
        json!({"tool_name": "Edit", "tool_input": {"file_path": 3}, "cwd": repo}),
        json!({"tool_name": "Bash", "tool_input": {"command": ["rg"]}, "cwd": repo}),
        json!({"tool_name": "Bash", "tool_input": {"command": "'unterminated \\"}, "cwd": repo}),
        json!({"tool_name": "Write", "tool_input": {"file_path": "x"}, "cwd": ""}),
    ] {
        assert_eq!(
            evaluate_hook(&payload, options, &env),
            Decision::Allow,
            "{payload}"
        );
    }
    assert!(parse_payload("{\"tool_name\":\"Read\"}").is_ok());
}

fn hook_response(args: &[&str], payload: &Value, env: &GuardEnv) -> (ExitCode, Vec<u8>, Vec<u8>) {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
    let status = run_hook(
        &args,
        env,
        payload.to_string().as_bytes(),
        &mut stdout,
        &mut stderr,
    );
    (status, stdout, stderr)
}

#[test]
fn hook_guard_denial_json_matches_claude_code_protocol() {
    let fixture = Fixture::new("claude-output");
    let payload = json!({"tool_name": "Write", "tool_input": {"file_path": "src/lib.rs"}, "cwd": fixture.repo});
    let (status, stdout, stderr) = hook_response(&[], &payload, &fixture.env());
    assert_eq!(status, ExitCode::SUCCESS);
    assert!(stderr.is_empty());
    let output: Value = serde_json::from_slice(&stdout).unwrap();
    assert_eq!(output["hookSpecificOutput"]["hookEventName"], "PreToolUse");
    assert_eq!(output["hookSpecificOutput"]["permissionDecision"], "deny");
    assert_eq!(
        output["hookSpecificOutput"]["permissionDecisionReason"],
        "Use `sgp edit` / `sgp write-file` instead of raw file writes in this SACE repo (set SACE_BYPASS_GUARD=1 to bypass)."
    );
}

#[test]
fn hook_guard_cursor_supports_exit_code_denials() {
    let fixture = Fixture::new("cursor-output");
    let payload = json!({
        "hook_event_name": "beforeReadFile",
        "file_path": fixture.repo.join("src/lib.rs"),
        "workspace_roots": [fixture.repo],
    });
    let (status, stdout, stderr) = hook_response(&["--exit-code"], &payload, &fixture.env());
    assert_eq!(status, ExitCode::from(2));
    assert!(stdout.is_empty());
    assert_eq!(String::from_utf8(stderr).unwrap().trim_end(), READ_HINT);
}

#[test]
fn hook_guard_emits_native_antigravity_decisions() {
    let fixture = Fixture::new("antigravity-output");
    let env = fixture.env();
    let native = json!({
        "toolCall": {"name": "edit_file", "args": {"Path": "src/lib.rs"}},
        "cwd": fixture.repo,
    });
    let generic = json!({
        "tool_name": "Edit", "tool_input": {"file_path": "src/lib.rs"}, "cwd": fixture.repo,
    });
    for (args, payload) in [
        (&[][..], &native),
        (&["--exit-code"][..], &native),
        (&["--antigravity", "--exit-code"][..], &generic),
        (&["--exit-code", "--antigravity"][..], &generic),
    ] {
        let (status, stdout, stderr) = hook_response(args, payload, &env);
        assert_eq!(status, ExitCode::SUCCESS);
        assert!(stderr.is_empty());
        assert_eq!(
            serde_json::from_slice::<Value>(&stdout).unwrap(),
            json!({"decision": "deny", "reason": MUTATION_HINT}),
        );
    }
    let bypass = GuardEnv {
        bypass: true,
        ..fixture.env()
    };
    let outside = json!({
        "toolCall": {"name": "edit_file", "args": {"Path": "notes.rs"}},
        "cwd": fixture.outside,
    });
    for (payload, env) in [(&outside, &env), (&native, &bypass)] {
        let (status, stdout, stderr) = hook_response(&[], payload, env);
        assert_eq!(status, ExitCode::SUCCESS);
        assert!(stderr.is_empty());
        assert_eq!(
            serde_json::from_slice::<Value>(&stdout).unwrap(),
            json!({"decision": "allow"})
        );
    }
}

#[test]
fn hook_guard_shell_splitter_handles_quotes_pipes_and_redirects() {
    let segments = split_command(
        "A=1 echo \"a b\" 'c;d' 2>&1 >> out.txt | grep -v x && cat < in.txt; ls &> all.log",
    );
    let words: Vec<Vec<&str>> = segments
        .iter()
        .map(|segment| segment.words.iter().map(String::as_str).collect())
        .collect();
    assert_eq!(
        words,
        [
            vec!["A=1", "echo", "a b", "c;d"],
            vec!["grep", "-v", "x"],
            vec!["cat"],
            vec!["ls"],
        ]
    );
    assert_eq!(segments[0].redirects, ["out.txt"]);
    assert!(segments[1].piped && !segments[2].piped);
    assert_eq!(segments[3].redirects, ["all.log"]);
    assert!(glob_match(b"*.tmp", b"cache.tmp"));
    assert!(!glob_match(b"*.tmp", b"dir/cache.tmp"));
    assert!(glob_match(b"docs/**/*.md", b"docs/a/b/c.md"));
    assert!(glob_match(b"build?", b"build1"));
}

#[test]
fn hook_guard_denies_generic_and_cross_harness_payload_shapes() {
    let fixture = Fixture::new("generic");
    let env = fixture.env();
    let options = GuardOptions::default();
    let repo = path(&fixture.repo);
    let lib = path(&fixture.repo.join("src/lib.rs"));
    let src_dir = path(&fixture.repo.join("src"));
    let outside_file = path(&fixture.outside.join("notes.rs"));

    let cases = [
        // Generic / Antigravity shapes (including absolute paths without cwd)
        (
            json!({"tool_name": "read_file", "tool_input": {"Path": lib}}),
            READ_HINT,
        ),
        (
            json!({"tool_name": "edit_file", "tool_input": {"Path": lib, "Target": "demo", "Replacement": "next"}}),
            MUTATION_HINT,
        ),
        (
            json!({"tool_name": "write_file", "tool_input": {"Path": lib, "Content": "fn x() {}"}}),
            MUTATION_HINT,
        ),
        (
            json!({"tool_name": "grep_search", "tool_input": {"SearchPath": src_dir, "Query": "demo"}}),
            READ_HINT,
        ),
        (
            json!({"tool_name": "find_by_name", "tool_input": {"SearchDirectory": src_dir}}),
            READ_HINT,
        ),
        (
            json!({"tool_name": "run_command", "tool_input": {"CommandLine": "git worktree add ../wt"}, "cwd": repo}),
            WORKTREE_HINT,
        ),
        (
            json!({"tool_name": "run_command", "tool_input": {"CommandLine": "rg demo src/"}, "cwd": repo}),
            READ_HINT,
        ),
        (
            json!({"tool_name": "run_command", "tool_input": {"CommandLine": "sed -i 's/a/b/' src/lib.rs"}, "cwd": repo}),
            SHELL_WRITE_HINT,
        ),
        // Codex shapes (`tool`/`name` + `arguments` + `cmd`/`target_file`)
        (
            json!({"tool": "shell", "arguments": {"cmd": "rg demo src/"}, "cwd": repo}),
            READ_HINT,
        ),
        (
            json!({"name": "apply_patch", "arguments": {"target_file": "src/lib.rs", "patch": "@@"}, "cwd": repo}),
            MUTATION_HINT,
        ),
        // Cursor flat hook payloads (`beforeShellExecution` / `beforeReadFile` + `workspace_roots`)
        (
            json!({"hook_event_name": "beforeShellExecution", "command": "git worktree add ../wt", "workspace_roots": [repo]}),
            WORKTREE_HINT,
        ),
        (
            json!({"hook_event_name": "beforeReadFile", "file_path": lib}),
            READ_HINT,
        ),
        // Unknown custom tool names caught purely by payload shape
        (
            json!({"tool_name": "custom_inspector", "tool_input": {"AbsolutePath": lib}}),
            READ_HINT,
        ),
        (
            json!({"tool_name": "custom_dir_scan", "tool_input": {"directory": src_dir}}),
            READ_HINT,
        ),
        (
            json!({"tool_name": "custom_patcher", "tool_input": {"target_file": lib, "new_string": "x"}}),
            MUTATION_HINT,
        ),
        // No tool_name at all: flat mutation shape
        (
            json!({"file_path": lib, "old_string": "a", "new_string": "b"}),
            MUTATION_HINT,
        ),
    ];

    for (payload, expected_hint) in cases {
        let decision = evaluate_hook(&payload, options, &env);
        assert!(
            denied_with(&decision, expected_hint),
            "payload={payload} got={decision:?}"
        );
    }

    // SACE tools and paths outside SACE repos stay allowed.
    for payload in [
        json!({"tool_name": "sgp", "tool_input": {"Path": lib}}),
        json!({"tool_name": "read_file", "tool_input": {"Path": outside_file}}),
        json!({"hook_event_name": "beforeReadFile", "file_path": outside_file}),
        json!({"tool": "shell", "arguments": {"cmd": "sgp read src/lib.rs::demo"}, "cwd": repo}),
    ] {
        assert_eq!(
            evaluate_hook(&payload, options, &env),
            Decision::Allow,
            "{payload}"
        );
    }

    // `--mutations-only` allows generic reads/searches while still blocking generic mutations.
    let mutations_only = GuardOptions {
        mutations_only: true,
        ..GuardOptions::default()
    };
    assert_eq!(
        evaluate_hook(
            &json!({"tool_name": "read_file", "tool_input": {"Path": lib}}),
            mutations_only,
            &env,
        ),
        Decision::Allow
    );
    assert_eq!(
        evaluate_hook(
            &json!({"tool_name": "grep_search", "tool_input": {"SearchPath": src_dir, "Query": "demo"}}),
            mutations_only,
            &env,
        ),
        Decision::Allow
    );
    assert!(denied_with(
        &evaluate_hook(
            &json!({"tool_name": "edit_file", "tool_input": {"Path": lib, "Target": "a", "Replacement": "b"}}),
            mutations_only,
            &env,
        ),
        MUTATION_HINT
    ));
}

#[test]
fn hook_guard_denies_shell_readers_of_tracked_files_only() {
    let fixture = Fixture::new("shell-readers");
    for command in [
        "cat src/lib.rs",
        "cat -n src/lib.rs",
        "head -n 20 src/lib.rs",
        "sgp read src/lib.rs | head -n 90 src/lib.rs",
        "sgp --help | grep split src/lib.rs",
        "tail -n 10 src/lib.rs",
        "nl -ba src/lib.rs",
        "bat -r 1:10 src/lib.rs",
    ] {
        let decision = fixture.bash(command);
        assert!(denied_with(&decision, READ_HINT), "{command}: {decision:?}");
    }
    let outside = path(&fixture.outside.join("notes.rs"));
    for command in [
        "cargo test 2>&1 | tail -n 20".to_string(),
        "cargo test | head -n 5".to_string(),
        "sgp read src/lib.rs | head -n 90".to_string(),
        "sgp --help | grep split".to_string(),
        "sgp --help | grep -e split -".to_string(),
        "cat server.log".to_string(),
        "cat .git/HEAD".to_string(),
        "cat scratch/notes.md".to_string(),
        format!("cat {outside}"),
    ] {
        assert_eq!(fixture.bash(&command), Decision::Allow, "{command}");
    }
    let mutations_only = GuardOptions {
        mutations_only: true,
        ..GuardOptions::default()
    };
    assert_eq!(
        fixture.decide_with(
            "Bash",
            json!({"command": "cat src/lib.rs"}),
            mutations_only,
            &fixture.env(),
        ),
        Decision::Allow
    );
}

#[test]
fn hook_guard_recognizes_native_antigravity_tools() {
    let fixture = Fixture::new("antigravity");
    let env = fixture.env();
    for (name, args, hint) in [
        ("read_file", json!({"Path": "src/lib.rs"}), READ_HINT),
        (
            "view_file",
            json!({"AbsolutePath": fixture.repo.join("src/lib.rs")}),
            READ_HINT,
        ),
        (
            "view_file_outline",
            json!({"AbsolutePath": "src/lib.rs"}),
            READ_HINT,
        ),
        ("view_code_item", json!({"Path": "src/lib.rs"}), READ_HINT),
        (
            "edit_file",
            json!({"TargetFile": "src/lib.rs"}),
            MUTATION_HINT,
        ),
        ("write_file", json!({"Path": "src/new.rs"}), MUTATION_HINT),
        (
            "replace_file_content",
            json!({"TargetFile": "src/lib.rs"}),
            MUTATION_HINT,
        ),
        (
            "multi_replace_file_content",
            json!({"TargetFile": "src/lib.rs"}),
            MUTATION_HINT,
        ),
        ("grep_search", json!({"SearchPath": "src"}), READ_HINT),
        ("find_by_name", json!({"SearchDirectory": "src"}), READ_HINT),
        (
            "run_command",
            json!({"CommandLine": "git worktree add ../checkout"}),
            WORKTREE_HINT,
        ),
    ] {
        let payload = json!({"toolCall": {"name": name, "args": args}, "workspacePaths": [fixture.repo, fixture.outside]});
        let decision = evaluate_hook(&payload, GuardOptions::default(), &env);
        assert!(denied_with(&decision, hint), "{name}: {decision:?}");
    }

    let payload = json!({
        "toolCall": {"name": "read_file", "args": {"Path": "src/lib.rs"}},
        "cwd": fixture.outside,
        "workspacePaths": [fixture.repo],
    });
    assert_eq!(
        evaluate_hook(&payload, GuardOptions::default(), &env),
        Decision::Allow
    );
}

#[test]
fn hook_guard_strict_git_blocks_mutations_in_a_remote_only_checkout() {
    let fixture = Fixture::new("strict-git");
    fs::remove_file(fixture.home.join("data/registry.json")).unwrap();
    fs::write(
        fixture.home.join("remotes.toml"),
        format!("{} = \"sace://remote.example/demo\"\n", json!(fixture.repo)),
    )
    .unwrap();
    let strict_options = GuardOptions {
        strict_git: true,
        ..GuardOptions::default()
    };
    let payload = json!({
        "toolCall": {"name": "run_command", "args": {"CommandLine": "git add src/lib.rs"}},
        "cwd": fixture.repo,
    });
    let (status, stdout, stderr) = hook_response(&["--strict-git"], &payload, &fixture.env());
    assert_eq!(status, ExitCode::SUCCESS);
    assert!(stderr.is_empty());
    assert_eq!(
        serde_json::from_slice::<Value>(&stdout).unwrap(),
        json!({"decision": "deny", "reason": STRICT_GIT_HINT}),
    );
    let strict_env = GuardEnv {
        strict_git: true,
        ..fixture.env()
    };

    for command in [
        "git add src/lib.rs",
        "git add -- -n",
        "git add -n --no-dry-run src/lib.rs",
        "git add --pathspec-from-file -n",
        "git add -n --edit src/lib.rs",
        "git add -n -p src/lib.rs",
        "git commit -m change",
        "git checkout -b topic",
        "git checkout -Btopic",
        "git checkout -qb topic",
        "git switch -c topic",
        "git switch -C topic",
        "git switch --create=topic",
        "git switch --force-create topic",
        "git rebase origin/main",
        "git push origin HEAD",
        "git cherry-pick topic",
        "git merge topic",
        "git -C src add lib.rs",
        "cd src && git -c user.name=dev commit -m change",
    ] {
        assert_eq!(fixture.bash(command), Decision::Allow, "{command}");
        for (options, env) in [
            (strict_options, fixture.env()),
            (GuardOptions::default(), strict_env.clone()),
        ] {
            let decision = fixture.decide_with("Bash", json!({"command": command}), options, &env);
            assert!(
                denied_with(&decision, STRICT_GIT_HINT),
                "{command}: {decision:?}"
            );
        }
    }
    let worktree = json!({"command": "git worktree list"});
    assert!(denied_with(
        &fixture.decide_with("Bash", worktree, strict_options, &strict_env),
        WORKTREE_HINT,
    ));
    let outside = path(&fixture.outside);
    for command in [
        "git status".to_string(),
        "git add --dry-run src/lib.rs".to_string(),
        "git add -n src/lib.rs".to_string(),
        "git diff && git log".to_string(),
        "git fetch origin".to_string(),
        "git pull --ff-only".to_string(),
        "git checkout -- -b".to_string(),
        "git switch main".to_string(),
        "sgp read src/lib.rs | head -n 90".to_string(),
        "sace doctor".to_string(),
        "gh pr list".to_string(),
        format!("git -C \"{outside}\" add notes.rs"),
    ] {
        let decision = fixture.decide_with(
            "Bash",
            json!({"command": command}),
            strict_options,
            &strict_env,
        );
        assert_eq!(decision, Decision::Allow, "{command}");
    }
}

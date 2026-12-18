use super::sgp_guard::{
    BRANCH_CREATE_HINT, BranchPolicy, NON_MAIN_MUTATION_HINT, is_windows_drive_path,
    normalize_windows_drive_path, resolve_cross_platform,
};
use super::shell::{program_name, strip_command_prefixes};
use super::{
    Decision, GuardEnv, GuardOptions, MUTATION_HINT, READ_HINT, WORKTREE_HINT, evaluate_hook,
};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

struct MainFirstFixture {
    base: PathBuf,
    repo: PathBuf,
    home: PathBuf,
    outside: PathBuf,
}

impl MainFirstFixture {
    fn new(name: &str) -> Self {
        let base =
            std::env::temp_dir().join(format!("sace-hook-guard-mf-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let repo = base.join("repo");
        let home = base.join("home");
        let outside = base.join("elsewhere");
        for dir in [
            repo.join("src"),
            repo.join("sub"),
            repo.join(".sace"),
            repo.join(".git"),
            home.join("data"),
            outside.clone(),
        ] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(repo.join("src/lib.rs"), "pub fn demo() {}\n").unwrap();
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

    fn write_sace_toml(&self, content: &str) {
        fs::write(self.repo.join("sace.toml"), content).unwrap();
    }

    fn bash(&self, command: &str) -> Decision {
        self.bash_with(command, &self.env())
    }

    fn bash_with(&self, command: &str, env: &GuardEnv) -> Decision {
        let payload = json!({
            "tool_name": "Bash",
            "cwd": self.repo,
            "tool_input": {"command": command},
        });
        evaluate_hook(&payload, GuardOptions::default(), env)
    }

    fn bash_in(&self, cwd: &Path, command: &str) -> Decision {
        let payload = json!({
            "tool_name": "Bash",
            "cwd": cwd,
            "tool_input": {"command": command},
        });
        evaluate_hook(&payload, GuardOptions::default(), &self.env())
    }
}

impl Drop for MainFirstFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[test]
// @sace-calls new
// @sace-calls bash
fn worktree_hint_steers_directly_onto_main_and_slice_pr() {
    let fixture = MainFirstFixture::new("worktree-hint");
    assert_eq!(
        fixture.bash("git worktree add ../wt -b feat/x"),
        Decision::Deny(WORKTREE_HINT.to_string())
    );
    assert!(WORKTREE_HINT.contains("`main`"));
    assert!(WORKTREE_HINT.contains("--session"));
    assert!(WORKTREE_HINT.contains("sgp pr"));
    assert!(WORKTREE_HINT.contains("slice_pr"));
    assert!(!WORKTREE_HINT.contains("\"op\":\"branch\""));
}

#[test]
// @sace-calls new
// @sace-calls env
// @sace-calls write_sace_toml
// @sace-calls bash
// @sace-calls bash_with
// @sace-calls bash_in
fn sgp_branch_create_enforces_main_first_policy_and_escape_hatches() {
    let fixture = MainFirstFixture::new("branch-create");

    // Denied by default without [policy.branches].
    for cmd in [
        "sgp branch create feat/x",
        "sgp --server http://127.0.0.1:17440 --repo demo --session w1 branch create feat/x",
        "sgp branch --from-ref origin-main create feat/x",
        "sgp branch create feat/x --reason experiment",
    ] {
        assert_eq!(
            fixture.bash(cmd),
            Decision::Deny(BRANCH_CREATE_HINT.to_string()),
            "{cmd}"
        );
    }
    assert!(BRANCH_CREATE_HINT.contains("main"));
    assert!(BRANCH_CREATE_HINT.contains("sgp pr"));
    assert!(BRANCH_CREATE_HINT.contains("slice_pr"));
    assert!(BRANCH_CREATE_HINT.contains("[policy.branches]"));
    assert!(BRANCH_CREATE_HINT.contains("SACE_ALLOW_BRANCH=1"));
    for reason in ["experiment", "breaking_migration", "release", "quarantine"] {
        assert!(BRANCH_CREATE_HINT.contains(reason), "missing {reason}");
    }

    // Listing branches and outside-repo invocations stay allowed.
    assert_eq!(fixture.bash("sgp branch list"), Decision::Allow);
    assert_eq!(fixture.bash("sgp branch"), Decision::Allow);
    assert_eq!(
        fixture.bash_in(&fixture.outside, "sgp branch create feat/x"),
        Decision::Allow
    );

    // SACE_ALLOW_BRANCH=1 allows creation without sace.toml policy.
    let allow_env = GuardEnv {
        allow_branch: true,
        ..fixture.env()
    };
    assert_eq!(
        fixture.bash_with("sgp branch create feat/x", &allow_env),
        Decision::Allow
    );

    // Opt-in policy in sace.toml requires a permitted --reason.
    fixture.write_sace_toml("[policy.branches]\nallow_agent_create = true\n");
    assert_eq!(
        fixture.bash("sgp branch create feat/x"),
        Decision::Deny(BRANCH_CREATE_HINT.to_string())
    );
    assert_eq!(
        fixture.bash("sgp branch create feat/x --reason yolo"),
        Decision::Deny(BRANCH_CREATE_HINT.to_string())
    );
    assert_eq!(
        fixture.bash("sgp branch create feat/x --reason experiment"),
        Decision::Allow
    );
    assert_eq!(
        fixture.bash("sgp branch create feat/x --reason=quarantine"),
        Decision::Allow
    );

    // Narrowed allowed_reasons only permits listed reasons.
    fixture.write_sace_toml(
        "[policy.branches]\nallow_agent_create = true\nallowed_reasons = [\"release\"]\n",
    );
    assert_eq!(
        fixture.bash("sgp branch create feat/x --reason experiment"),
        Decision::Deny(BRANCH_CREATE_HINT.to_string())
    );
    assert_eq!(
        fixture.bash("sgp branch create release/v1 --reason release"),
        Decision::Allow
    );

    // Empty allowed_reasons denies all reasons.
    fixture.write_sace_toml("[policy.branches]\nallow_agent_create = true\nallowed_reasons = []\n");
    assert_eq!(
        fixture.bash("sgp branch create release/v1 --reason release"),
        Decision::Deny(BRANCH_CREATE_HINT.to_string())
    );
}

#[test]
fn sgp_run_json_guards_branch_create_and_non_main_mutations() {
    let fixture = MainFirstFixture::new("sgp-run");

    let denied_branch = [
        r#"sgp run --json '{"steps":[{"op":"branch","action":"create","name":"feat/x"}]}'"#,
        r#"sgp run --json='{"op":"branch","action":"create","name":"feat/x"}'"#,
        r#"sgp run --json '{"steps":[{"tool":"create_branch","name":"feat/x"}]}'"#,
    ];
    for cmd in denied_branch {
        assert_eq!(
            fixture.bash(cmd),
            Decision::Deny(BRANCH_CREATE_HINT.to_string()),
            "{cmd}"
        );
    }

    let denied_non_main = [
        r#"sgp run --json '{"steps":[{"op":"edit","ref":"feat/x","target":"src/lib.rs::demo"}]}'"#,
        r#"sgp run --json '{"ref":"feat/x","steps":[{"op":"commit"}]}'"#,
        r#"sgp --ref feat/x run --json '{"steps":[{"op":"write_file","path":"src/a.rs"}]}'"#,
        r#"sgp --ref feat/x run --json '{"steps":[{"op":"delete_file","path":"src/a.rs"}]}'"#,
    ];
    for cmd in denied_non_main {
        assert_eq!(
            fixture.bash(cmd),
            Decision::Deny(NON_MAIN_MUTATION_HINT.to_string()),
            "{cmd}"
        );
    }

    // Read-only steps on origin-main, branch list, and mutations on main are allowed.
    for cmd in [
        r#"sgp run --json '{"steps":[{"op":"branch","action":"list"}]}'"#,
        r#"sgp run --json '{"steps":[{"op":"read","ref":"origin-main","target":"src/lib.rs::demo"}]}'"#,
        r#"sgp --ref origin-main run --json '{"steps":[{"op":"diff"}]}'"#,
        r#"sgp run --json '{"steps":[{"op":"edit","ref":"main","target":"src/lib.rs::demo"}]}'"#,
    ] {
        assert_eq!(fixture.bash(cmd), Decision::Allow, "{cmd}");
    }

    // Policy opt-in + valid reason allows sgp run branch create and non-main mutations.
    fixture.write_sace_toml("[policy.branches]\nallow_agent_create = true\n");
    assert_eq!(
        fixture.bash(
            r#"sgp run --json '{"steps":[{"op":"branch","action":"create","name":"exp/1","reason":"experiment"}]}'"#
        ),
        Decision::Allow
    );
    assert_eq!(
        fixture.bash(
            r#"sgp run --json '{"steps":[{"tool":"create_branch","arguments":{"name":"q/1","reason":"quarantine"}}]}'"#
        ),
        Decision::Allow
    );
    assert_eq!(
        fixture.bash(
            r#"sgp run --json '{"steps":[{"op":"branch","action":"create","name":"x","reason":"yolo"}]}'"#
        ),
        Decision::Deny(BRANCH_CREATE_HINT.to_string())
    );
    assert_eq!(
        fixture.bash(
            r#"sgp run --json '{"steps":[{"op":"edit","ref":"exp/1","target":"src/lib.rs::demo"}]}'"#
        ),
        Decision::Allow
    );
}

#[test]
fn sgp_ref_blocks_non_main_mutations_but_allows_reads_and_main() {
    let fixture = MainFirstFixture::new("sgp-ref");

    for cmd in [
        "sgp --ref feat/x edit src/lib.rs::demo",
        "sgp -r feat/x commit -m wip",
        "sgp --ref=feat/x write-file src/new.rs",
        "sgp --ref feat/x delete-file src/old.rs",
        "sgp -r=feat/x rename src/lib.rs::demo demo2",
        "sgp edit --ref feat/x src/lib.rs::demo",
        "sgp --ref feat/x create src/lib.rs",
        "sgp --ref feat/x delete src/lib.rs::demo",
        "sgp --ref feat/x move src/lib.rs::demo src/other.rs",
        "sgp --ref feat/x replace old new",
        "sgp --ref feat/x imports src/lib.rs",
        "sgp --ref feat/x preview",
        "sgp --ref feat/x rebase",
    ] {
        assert_eq!(
            fixture.bash(cmd),
            Decision::Deny(NON_MAIN_MUTATION_HINT.to_string()),
            "{cmd}"
        );
    }

    // Read-only verbs on non-main refs and mutating verbs on main are allowed.
    for cmd in [
        "sgp --ref origin-main read src/lib.rs::demo",
        "sgp --ref origin-main grep demo",
        "sgp --ref origin-main search demo",
        "sgp --ref origin-main list",
        "sgp --ref origin-main callers src/lib.rs::demo",
        "sgp --ref origin-main neighborhood src/lib.rs::demo",
        "sgp --ref origin-main diff",
        "sgp --ref origin-main head",
        "sgp --ref origin-main impacted",
        "sgp status",
        "sgp --ref feat/x status",
        "sgp --no-tx status",
        "sgp --ref origin-main tx status",
        "sgp --ref origin-main watch --once",
        "sgp --ref origin-main pr --dry-run",
        "sgp --ref origin-main export-git --out /tmp/out",
        "sgp --ref origin-main branch list",
        "sgp --ref main edit src/lib.rs::demo",
        "sgp --ref main delete-file src/old.rs",
        "sgp delete-file src/old.rs",
        r#"sgp run --json '{"steps":[{"op":"delete_file","path":"src/old.rs"}]}'"#,
        "sgp -r main commit -m ok",
        r#"sgp commit -m "--ref feat/x""#,
    ] {
        assert_eq!(fixture.bash(cmd), Decision::Allow, "{cmd}");
    }

    // Allowed with SACE_ALLOW_BRANCH=1 or [policy.branches] allow_agent_create = true.
    let allow_env = GuardEnv {
        allow_branch: true,
        ..fixture.env()
    };
    assert_eq!(
        fixture.bash_with("sgp --ref feat/x edit src/lib.rs::demo", &allow_env),
        Decision::Allow
    );
    fixture.write_sace_toml("[policy.branches]\nallow_agent_create = true\n");
    assert_eq!(
        fixture.bash("sgp --ref feat/x edit src/lib.rs::demo"),
        Decision::Allow
    );
}

#[test]
fn windows_shell_wrappers_executables_and_chdir_are_hardened() {
    let fixture = MainFirstFixture::new("windows-shell");

    assert_eq!(program_name(r"C:\Program Files\Git\cmd\GIT.EXE"), "git");
    assert_eq!(program_name("SGP.EXE"), "sgp");
    assert_eq!(program_name("rg.cmd"), "rg");
    assert_eq!(program_name("pwsh.bat"), "pwsh");
    assert_eq!(program_name("script.ps1"), "script");
    assert_eq!(
        strip_command_prefixes(&["&".to_string(), "sgp.exe".to_string(), "read".to_string()]),
        ["sgp.exe", "read"]
    );

    let cases = [
        ("git.exe worktree add ../wt", WORKTREE_HINT),
        (
            r#""C:\Program Files\Git\cmd\GIT.EXE" worktree add ../wt"#,
            WORKTREE_HINT,
        ),
        ("sgp.exe branch create feat/x", BRANCH_CREATE_HINT),
        (
            r"C:\Users\dev\.local\bin\SGP.EXE --ref feat/x edit src\lib.rs",
            NON_MAIN_MUTATION_HINT,
        ),
        (
            r#"pwsh.exe -NoProfile -Command "sgp.exe branch create feat/x""#,
            BRANCH_CREATE_HINT,
        ),
        (
            r#"powershell -ExecutionPolicy Bypass -NonInteractive -c "& sgp.exe --ref feat/x commit""#,
            NON_MAIN_MUTATION_HINT,
        ),
        (r#"cmd.exe /c "git.exe worktree add wt""#, WORKTREE_HINT),
        (
            r#"CMD.EXE /K "sgp.exe branch create feat/x""#,
            BRANCH_CREATE_HINT,
        ),
        ("cmd /c git.exe worktree add wt", WORKTREE_HINT),
        ("Set-Location sub && git.exe worktree add wt", WORKTREE_HINT),
        (
            "sl -Path sub; sgp.exe branch create feat/x",
            BRANCH_CREATE_HINT,
        ),
        ("chdir /d sub && git.exe worktree add wt", WORKTREE_HINT),
        (r"rg.exe demo src\lib.rs", READ_HINT),
        (r"cat src\lib.rs", READ_HINT),
    ];
    for (cmd, hint) in cases {
        assert_eq!(fixture.bash(cmd), Decision::Deny(hint.to_string()), "{cmd}");
    }

    assert_eq!(fixture.bash("echo hi > NUL"), Decision::Allow);
    assert_eq!(fixture.bash(r"echo hi > \\.\NUL"), Decision::Allow);
}

#[test]
fn unix_wrappers_env_prefixes_and_bounded_recursion() {
    let fixture = MainFirstFixture::new("unix-wrappers");

    let cases = [
        (
            "/usr/local/bin/sgp branch create feat/x",
            BRANCH_CREATE_HINT,
        ),
        (
            r#"sh -c "sgp --ref feat/x edit src/lib.rs::demo""#,
            NON_MAIN_MUTATION_HINT,
        ),
        (r#"bash -lc "git worktree add ../wt""#, WORKTREE_HINT),
        (r#"zsh -c "sgp branch create feat/x""#, BRANCH_CREATE_HINT),
        ("env FOO=1 sgp branch create feat/x", BRANCH_CREATE_HINT),
        (
            "/usr/bin/env FOO=1 sgp --ref feat/x commit",
            NON_MAIN_MUTATION_HINT,
        ),
        // Depth 4 nested wrapper is unwrapped and caught.
        (
            r#"sh -c 'bash -c "cmd.exe /c '\''pwsh -c \"git.exe worktree add wt\"'\''"'"#,
            WORKTREE_HINT,
        ),
    ];
    for (cmd, hint) in cases {
        assert_eq!(fixture.bash(cmd), Decision::Deny(hint.to_string()), "{cmd}");
    }

    // Deeper than MAX_WRAPPER_DEPTH (4) terminates cleanly without infinite recursion.
    let deep = "sh -c \"sh -c 'sh -c \\\"sh -c \\\\\\\"sh -c echo\\\\\\\"\\\"'\"";
    assert_eq!(fixture.bash(deep), Decision::Allow);
}

#[test]
fn windows_drive_and_verbatim_paths_normalize_cross_platform() {
    assert!(is_windows_drive_path(r"C:\repo\src\lib.rs"));
    assert!(is_windows_drive_path("c:/repo/src/lib.rs"));
    assert!(is_windows_drive_path(r"\\?\C:\repo\src\lib.rs"));
    assert!(is_windows_drive_path("//?/c:/repo/src/lib.rs"));
    assert!(!is_windows_drive_path("/repo/src/lib.rs"));
    assert!(!is_windows_drive_path(r"src\lib.rs"));

    let sep = std::path::MAIN_SEPARATOR;
    let expected_lib = PathBuf::from(format!("C:{sep}repo{sep}src{sep}lib.rs"));
    for raw in [
        r"C:\repo\src\lib.rs",
        "c:/repo/src/lib.rs",
        r"\\?\C:\repo\src\..\src\lib.rs",
        "//?/c:/repo/./src/lib.rs",
    ] {
        assert_eq!(
            normalize_windows_drive_path(raw),
            Some(expected_lib.clone()),
            "{raw}"
        );
    }

    // Parent traversal never pops the Windows drive prefix.
    assert_eq!(
        normalize_windows_drive_path(r"c:\repo\..\..\..\outside\x.rs"),
        Some(PathBuf::from(format!("C:{sep}outside{sep}x.rs")))
    );
    // Relative Windows path joined against a Windows base.
    assert_eq!(
        resolve_cross_platform(
            Some(Path::new(&format!("C:{sep}repo"))),
            r"src\..\src\lib.rs"
        ),
        Some(expected_lib)
    );

    // End-to-end guard evaluation against a Windows repo_root entry in registry.json.
    let fixture = MainFirstFixture::new("win-paths-e2e");
    let registry = json!({
        "version": 1,
        "repos": [{"repo_id": "win-demo", "repo_root": r"C:\repo", "adapters": []}],
    });
    fs::write(
        fixture.home.join("data/registry.json"),
        registry.to_string(),
    )
    .unwrap();
    let env = fixture.env();

    for payload in [
        json!({"tool_name": "Edit", "cwd": r"C:\repo", "tool_input": {"file_path": "c:/repo/src/lib.rs"}}),
        json!({"tool_name": "Edit", "cwd": r"C:\repo", "tool_input": {"file_path": r"\\?\C:\repo\src\..\src\lib.rs"}}),
        json!({"tool_name": "Edit", "cwd": "c:/repo", "tool_input": {"file_path": r"src\lib.rs"}}),
    ] {
        assert_eq!(
            evaluate_hook(&payload, GuardOptions::default(), &env),
            Decision::Deny(MUTATION_HINT.to_string()),
            "{payload}"
        );
    }

    for payload in [
        json!({"tool_name": "Edit", "cwd": r"C:\repo", "tool_input": {"file_path": r"C:\repo\.git\config"}}),
        json!({"tool_name": "Edit", "cwd": r"C:\repo", "tool_input": {"file_path": r"D:\other\lib.rs"}}),
    ] {
        assert_eq!(
            evaluate_hook(&payload, GuardOptions::default(), &env),
            Decision::Allow,
            "{payload}"
        );
    }

    let win_sgp: Value = json!({
        "tool_name": "Bash",
        "cwd": "c:/repo/src",
        "tool_input": {"command": "sgp.exe branch create feat/x"},
    });
    assert_eq!(
        evaluate_hook(&win_sgp, GuardOptions::default(), &env),
        Decision::Deny(BRANCH_CREATE_HINT.to_string())
    );
}

#[test]
fn branch_policy_parser_fails_closed_on_missing_or_invalid_toml() {
    let default = BranchPolicy::default();
    assert!(!default.allow_agent_create);
    assert_eq!(
        default.allowed_reasons,
        vec!["experiment", "breaking_migration", "release", "quarantine"]
    );
    assert_eq!(BranchPolicy::parse(""), default);
    assert_eq!(BranchPolicy::parse("not = [valid"), default);

    let malformed_reasons = BranchPolicy::parse(
        "[policy.branches]\nallow_agent_create = true\nallowed_reasons = \"release\"\n",
    );
    assert!(malformed_reasons.allow_agent_create);
    assert!(malformed_reasons.allowed_reasons.is_empty());
    assert!(!malformed_reasons.allows_create(Some("release")));
}

#[test]
// @sace-calls new
// @sace-calls bash
fn red_team_regressions_tx_ref_sace_sgp_run_file_and_tx_subcommands() {
    let fixture = MainFirstFixture::new("red-team-sgp");

    // Blocker 1: real SGP wire syntax puts `ref` under `tx.ref`.
    assert_eq!(
        fixture.bash(
            r#"sgp run --json '{"tx":{"ref":"feat/x"},"steps":[{"op":"edit","target":"src/lib.rs::demo","body":"pub fn demo() {}"}]}'"#,
        ),
        Decision::Deny(NON_MAIN_MUTATION_HINT.to_string())
    );
    assert_eq!(
        fixture.bash(
            r#"sgp run --json '{"tx":{"ref":"origin-main"},"steps":[{"op":"read","target":"src/lib.rs::demo"}]}'"#,
        ),
        Decision::Allow
    );
    assert_eq!(
        fixture.bash(
            r#"sgp run --json '{"tx":{"ref":"main"},"steps":[{"op":"edit","target":"src/lib.rs::demo","body":"pub fn demo() {}"}]}'"#,
        ),
        Decision::Allow
    );

    // Blocker 2a: `sace sgp` / `sace.exe sgp` wrapper parity.
    assert_eq!(
        fixture.bash(
            r#"sace sgp --json '{"steps":[{"op":"branch","action":"create","name":"feat/x","from_ref":"main"}]}'"#,
        ),
        Decision::Deny(BRANCH_CREATE_HINT.to_string())
    );
    assert_eq!(
        fixture.bash(
            r#"sace.exe sgp --json '{"tx":{"ref":"feat/x"},"steps":[{"op":"edit","target":"src/lib.rs::demo","body":"pub fn demo() {}"}]}'"#,
        ),
        Decision::Deny(NON_MAIN_MUTATION_HINT.to_string())
    );
    assert_eq!(
        fixture.bash(
            r#"sace sgp --json '{"tx":{"ref":"origin-main"},"steps":[{"op":"read","target":"src/lib.rs::demo"}]}'"#,
        ),
        Decision::Allow
    );

    // Blocker 2b: `sgp run --file`, `sace sgp --file`, and `sgp --ref <non-main> run` via stdin.
    let branch_file = fixture.outside.join("branch.json");
    fs::write(
        &branch_file,
        r#"{"steps":[{"op":"branch","action":"create","name":"feat/x","from_ref":"main"}]}"#,
    )
    .unwrap();
    let edit_file = fixture.outside.join("edit.json");
    fs::write(
        &edit_file,
        r#"{"tx":{"ref":"feat/x"},"steps":[{"op":"edit","target":"src/lib.rs::demo","body":"pub fn demo() {}"}]}"#,
    )
    .unwrap();
    let read_file = fixture.outside.join("read.json");
    fs::write(
        &read_file,
        r#"{"tx":{"ref":"origin-main"},"steps":[{"op":"read","target":"src/lib.rs::demo"}]}"#,
    )
    .unwrap();
    assert_eq!(
        fixture.bash(&format!("sgp run --file {}", branch_file.display())),
        Decision::Deny(BRANCH_CREATE_HINT.to_string())
    );
    assert_eq!(
        fixture.bash(&format!("sgp run -f {}", edit_file.display())),
        Decision::Deny(NON_MAIN_MUTATION_HINT.to_string())
    );
    assert_eq!(
        fixture.bash(&format!("sace sgp --file {}", branch_file.display())),
        Decision::Deny(BRANCH_CREATE_HINT.to_string())
    );
    assert_eq!(
        fixture.bash(&format!("sgp run --file {}", read_file.display())),
        Decision::Allow
    );
    assert_eq!(
        fixture.bash(
            r#"echo '{"steps":[{"op":"edit","target":"src/lib.rs::demo","body":"pub fn demo() {}"}]}' | sgp --ref feat/x run"#,
        ),
        Decision::Deny(NON_MAIN_MUTATION_HINT.to_string())
    );

    // Blocker 2c: `sgp --ref <non-main> tx rebase` / `tx abort`.
    assert_eq!(
        fixture.bash("sgp --ref feat/x tx rebase"),
        Decision::Deny(NON_MAIN_MUTATION_HINT.to_string())
    );
    assert_eq!(
        fixture.bash("sgp --ref feat/x tx abort"),
        Decision::Deny(NON_MAIN_MUTATION_HINT.to_string())
    );
    assert_eq!(fixture.bash("sgp --ref feat/x tx status"), Decision::Allow);
    assert_eq!(
        fixture.bash("sgp --ref origin-main tx diff 1"),
        Decision::Allow
    );
}

#[test]
// @sace-calls new
// @sace-calls env
// @sace-calls bash_in
fn red_team_regression_powershell_working_directory_updates_inner_cwd() {
    let fixture = MainFirstFixture::new("pwsh-wd");
    let repo = fixture.repo.display();

    // Invoked from an outer non-repo directory with `-wd` / `-WorkingDirectory:`.
    assert_eq!(
        fixture.bash_in(
            &fixture.outside,
            &format!("pwsh -wd {repo} -c \"sgp branch create feat/x\""),
        ),
        Decision::Deny(BRANCH_CREATE_HINT.to_string())
    );
    assert_eq!(
        fixture.bash_in(
            &fixture.outside,
            &format!(
                "pwsh -WorkingDirectory:{repo} -Command \"sgp --ref feat/x edit src/lib.rs::demo\""
            ),
        ),
        Decision::Deny(NON_MAIN_MUTATION_HINT.to_string())
    );

    // Windows path form with registered Windows repo_root and outer C:\Users\dev cwd.
    let registry = json!({
        "version": 1,
        "repos": [{"repo_id": "win-demo", "repo_root": r"C:\repo", "adapters": []}],
    });
    fs::write(
        fixture.home.join("data/registry.json"),
        registry.to_string(),
    )
    .unwrap();
    let payload = json!({
        "tool_name": "Bash",
        "cwd": r"C:\Users\dev",
        "tool_input": {
            "command": r#"pwsh.exe -WorkingDirectory C:\repo -Command "git.exe worktree add ..\wt -b feat/x""#,
        },
    });
    assert_eq!(
        evaluate_hook(&payload, GuardOptions::default(), &fixture.env()),
        Decision::Deny(WORKTREE_HINT.to_string())
    );
}

#[test]
fn red_team_r2_regressions_pre_verb_file_flag_and_double_dash_positionals() {
    let fixture = MainFirstFixture::new("r2-regressions");
    let branch_file = fixture.repo.join("r2-branch.json");
    fs::write(
        &branch_file,
        r#"{"steps":[{"op":"branch","action":"create","name":"feat/x","from_ref":"main"}]}"#,
    )
    .unwrap();
    let edit_file = fixture.repo.join("r2-edit.json");
    fs::write(
        &edit_file,
        r#"{"tx":{"ref":"feat/x"},"steps":[{"op":"edit","target":"src/lib.rs::demo","body":"pub fn demo() {}"}]}"#,
    )
    .unwrap();

    // Bypass 2a: --file= / -f<attached> / --file <path> placed before `run`.
    assert_eq!(
        fixture.bash("sgp --file=r2-branch.json run"),
        Decision::Deny(BRANCH_CREATE_HINT.to_string())
    );
    assert_eq!(
        fixture.bash("sgp -fr2-branch.json run"),
        Decision::Deny(BRANCH_CREATE_HINT.to_string())
    );
    assert_eq!(
        fixture.bash("sgp --file r2-edit.json run"),
        Decision::Deny(NON_MAIN_MUTATION_HINT.to_string())
    );

    // Bypass 2b: `--` followed by positional subcommands (`tx -- rebase`, `tx -- abort`, `branch -- create`).
    assert_eq!(
        fixture.bash("sgp --ref feat/x tx -- rebase"),
        Decision::Deny(NON_MAIN_MUTATION_HINT.to_string())
    );
    assert_eq!(
        fixture.bash("sgp --ref feat/x tx -- abort"),
        Decision::Deny(NON_MAIN_MUTATION_HINT.to_string())
    );
    assert_eq!(
        fixture.bash("sgp branch -- create feat/x"),
        Decision::Deny(BRANCH_CREATE_HINT.to_string())
    );
    assert_eq!(
        fixture.bash("sgp --ref origin-main tx -- status"),
        Decision::Allow
    );
}

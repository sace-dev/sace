use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::super::project;
use super::binaries::is_sace_bin_entry;
use super::safety::{
    WipeRefusal, build_windows_self_delete_args, validate_service_name, validate_wipe_target,
    validate_wipe_target_with_homes,
};
use super::{DataAction, DataStatus, UninstallConfig, execute, run};

pub(super) fn populate_fake_instance(bin_dir: &Path, data_dir: &Path, origin: &str) {
    fs::create_dir_all(bin_dir).expect("create bin_dir");
    fs::create_dir_all(data_dir.join("sgp-sessions")).expect("create sgp-sessions");
    fs::create_dir_all(data_dir.join("blobs")).expect("create blobs");
    fs::create_dir_all(data_dir.join("tls")).expect("create tls");
    fs::create_dir_all(bin_dir.join(".sace-rollback")).expect("create rollback");

    for bin in [
        "sace",
        "sgp",
        "sace-server",
        "sace-hammer",
        "sace-adapter-rs",
        "sace-mcp",
        "sace.old",
        ".sace-install.json",
        "unrelated-tool",
    ] {
        fs::write(bin_dir.join(bin), b"stub").expect("write bin");
    }
    fs::write(bin_dir.join(".sace-rollback/prev"), b"old").expect("write rollback file");

    fs::write(data_dir.join("demo.sace.db"), b"sqlite-db").expect("write db");
    fs::write(data_dir.join("registry.json"), b"{}").expect("write registry");
    fs::write(data_dir.join("tokens.json"), b"{}").expect("write tokens");
    fs::write(data_dir.join("session.key"), b"secret").expect("write session key");
    fs::write(data_dir.join("blobs/obj1"), b"blob").expect("write blob");
    fs::write(data_dir.join("tls/cert.pem"), b"cert").expect("write cert");
    fs::write(
        data_dir.join("sgp-sessions/session-a.json"),
        serde_json::to_vec(&json!({ "origin": origin, "repo_id": "demo" })).expect("json"),
    )
    .expect("write session");
}

pub(super) fn base_config(bin_dir: PathBuf, data_dir: PathBuf) -> UninstallConfig {
    UninstallConfig {
        bin_dir,
        data_dir,
        current_exe: None,
        service: None,
        origin: None,
        projects: Vec::new(),
        keep_projects: false,
        data_action: DataAction::Preserve,
        dry_run: false,
        manage_services: false,
    }
}

#[tokio::test]
async fn dry_run_deletes_zero_files_or_dirs() {
    let scratch = sace_host::ScratchDir::new("uninstall-dry-run").expect("scratch");
    let bin_dir = scratch.path().join("bin");
    let data_dir = scratch.path().join("data");
    let repo = scratch.path().join("repo");
    fs::create_dir_all(&repo).expect("create repo");
    populate_fake_instance(&bin_dir, &data_dir, "http://127.0.0.1:8442");
    project::configure(&repo, true).expect("configure repo");

    let mut config = base_config(bin_dir.clone(), data_dir.clone());
    config.dry_run = true;
    config.projects = vec![repo.clone()];
    config.data_action = DataAction::Wipe { confirmed: true };

    let report = execute(&config).await.expect("dry-run succeeds");
    assert!(report.dry_run);
    assert_eq!(report.data_status, DataStatus::WouldWipe);
    assert!(!report.binaries.is_empty());
    assert!(report.binaries.iter().all(|item| !item.applied));
    assert_eq!(report.sessions.len(), 1);
    assert!(!report.sessions[0].applied);
    assert!(
        report
            .render_text()
            .contains("[dry-run] SACE uninstall plan")
    );

    assert!(bin_dir.join("sace").exists());
    assert!(bin_dir.join("sgp").exists());
    assert!(bin_dir.join("unrelated-tool").exists());
    assert!(bin_dir.join(".sace-rollback").exists());
    assert!(data_dir.join("demo.sace.db").exists());
    assert!(data_dir.join("registry.json").exists());
    assert!(data_dir.join("sgp-sessions/session-a.json").exists());
    assert!(repo.join("AGENTS.md").exists());
    assert!(repo.join(".agents/hooks.json").exists());
    assert!(repo.join(".agents/skills/sace-init/SKILL.md").exists());
    assert!(repo.join(".agents/skills/sace-red-team/SKILL.md").exists());
}

#[tokio::test]
async fn default_uninstall_removes_sace_bins_and_sessions_but_preserves_data_and_user_bins() {
    let scratch = sace_host::ScratchDir::new("uninstall-default").expect("scratch");
    let bin_dir = scratch.path().join("bin");
    let data_dir = scratch.path().join("data");
    populate_fake_instance(&bin_dir, &data_dir, "http://127.0.0.1:8442");

    let config = base_config(bin_dir.clone(), data_dir.clone());
    let report = execute(&config).await.expect("uninstall succeeds");
    assert_eq!(report.data_status, DataStatus::Preserved);
    assert!(report.render_text().contains("Data preserved at"));

    for removed in [
        "sace",
        "sgp",
        "sace-server",
        "sace-hammer",
        "sace-adapter-rs",
        "sace-mcp",
        "sace.old",
        ".sace-install.json",
        ".sace-rollback",
    ] {
        assert!(
            !bin_dir.join(removed).exists(),
            "{removed} should be removed"
        );
    }
    assert!(
        bin_dir.join("unrelated-tool").exists(),
        "unrelated user binary must never be deleted"
    );
    assert!(!data_dir.join("sgp-sessions/session-a.json").exists());

    for preserved in [
        "demo.sace.db",
        "registry.json",
        "tokens.json",
        "session.key",
        "blobs/obj1",
        "tls/cert.pem",
    ] {
        assert!(
            data_dir.join(preserved).exists(),
            "{preserved} must be preserved without --all"
        );
    }
}

#[tokio::test]
async fn wipe_without_yes_fails_safely_and_wipe_with_yes_deletes_validated_data_dir() {
    let scratch = sace_host::ScratchDir::new("uninstall-wipe").expect("scratch");
    let bin_dir = scratch.path().join("bin");
    let data_dir = scratch.path().join("data");
    populate_fake_instance(&bin_dir, &data_dir, "http://127.0.0.1:8442");

    let mut unconfirmed = base_config(bin_dir.clone(), data_dir.clone());
    unconfirmed.data_action = DataAction::Wipe { confirmed: false };
    let err = execute(&unconfirmed)
        .await
        .expect_err("--all without --yes must fail");
    assert!(err.to_string().contains("--yes"), "{err}");
    assert!(
        bin_dir.join("sace").exists(),
        "failed preflight must delete nothing"
    );
    assert!(data_dir.join("demo.sace.db").exists());

    let mut confirmed = base_config(bin_dir.clone(), data_dir.clone());
    confirmed.data_action = DataAction::Wipe { confirmed: true };
    let report = execute(&confirmed).await.expect("--all --yes succeeds");
    assert_eq!(report.data_status, DataStatus::Wiped);
    assert!(
        !data_dir.exists(),
        "validated SACE data dir should be wiped"
    );
    assert!(bin_dir.join("unrelated-tool").exists());
}

#[test]
fn validate_wipe_target_refuses_roots_homes_traversal_symlinks_and_non_sace_dirs() {
    let scratch = sace_host::ScratchDir::new("uninstall-safety").expect("scratch");
    let fake_home = scratch.path().join("fake-home");
    fs::create_dir_all(&fake_home).expect("create fake_home");
    fs::write(fake_home.join("registry.json"), b"{}").expect("plant marker in fake home");

    let non_sace = scratch.path().join("plain-dir");
    fs::create_dir_all(&non_sace).expect("create plain-dir");
    fs::write(non_sace.join("notes.txt"), b"hello").expect("write notes");

    let valid_sace = scratch.path().join("sace-home");
    fs::create_dir_all(&valid_sace).expect("create valid_sace");
    fs::write(valid_sace.join("tokens.json"), b"{}").expect("write marker");

    let nested_home = scratch.path().join("sace-nested-home");
    fs::create_dir_all(nested_home.join("data")).expect("create nested data");
    fs::write(nested_home.join("data/repo.sace.db"), b"db").expect("write db marker");

    let symlink_path = scratch.path().join("sace-link");
    sace_host::link_any(&valid_sace, &symlink_path).expect("create symlink or junction");

    let homes = vec![fake_home.clone(), PathBuf::from(r"C:\Users\Alice")];

    assert!(matches!(
        validate_wipe_target_with_homes(Path::new("/"), &homes),
        Err(WipeRefusal::Dangerous(_))
    ));
    assert!(matches!(
        validate_wipe_target_with_homes(Path::new(r"C:\"), &homes),
        Err(WipeRefusal::Dangerous(_))
    ));
    assert!(matches!(
        validate_wipe_target_with_homes(&fake_home, &homes),
        Err(WipeRefusal::Dangerous(_))
    ));
    assert!(matches!(
        validate_wipe_target_with_homes(Path::new(r"C:\Users\Alice"), &homes),
        Err(WipeRefusal::Dangerous(_))
    ));
    assert!(matches!(
        validate_wipe_target_with_homes(&valid_sace.join("..").join("sace-home"), &homes),
        Err(WipeRefusal::Dangerous(_))
    ));
    if fs::symlink_metadata(&symlink_path)
        .expect("meta")
        .file_type()
        .is_symlink()
    {
        assert!(matches!(
            validate_wipe_target_with_homes(&symlink_path, &homes),
            Err(WipeRefusal::Dangerous(_))
        ));
    }
    assert!(matches!(
        validate_wipe_target_with_homes(&non_sace, &homes),
        Err(WipeRefusal::NoSaceMarker(_))
    ));
    assert!(validate_wipe_target_with_homes(&valid_sace, &homes).is_ok());
    assert!(validate_wipe_target_with_homes(&nested_home, &homes).is_ok());

    if let Some(real_home) = sace_host::home_dir() {
        assert!(matches!(
            validate_wipe_target(&real_home),
            Err(WipeRefusal::Dangerous(_))
        ));
    }
}

#[tokio::test]
async fn trailing_slash_symlinks_are_rejected_for_data_dir_and_project() {
    let scratch = sace_host::ScratchDir::new("uninstall-trailing-slash-symlink").expect("scratch");
    let bin_dir = scratch.path().join("bin");
    let valid_sace = scratch.path().join("sace-home");
    let real_repo = scratch.path().join("real-repo");
    fs::create_dir_all(&bin_dir).expect("create bin");
    fs::create_dir_all(&valid_sace).expect("create sace-home");
    fs::write(valid_sace.join("tokens.json"), b"{}").expect("write marker");
    fs::create_dir_all(real_repo.join(".sace")).expect("create repo .sace");
    fs::write(real_repo.join(".sace/state.json"), b"{}").expect("write state");

    let sace_link = scratch.path().join("sace-link");
    let repo_link = scratch.path().join("repo-link");
    sace_host::link_any(&valid_sace, &sace_link).expect("create sace symlink");
    sace_host::link_any(&real_repo, &repo_link).expect("create repo symlink");

    if fs::symlink_metadata(&sace_link)
        .expect("sace_link meta")
        .file_type()
        .is_symlink()
    {
        let sace_link_slash = PathBuf::from(format!("{}/", sace_link.display()));
        assert!(matches!(
            validate_wipe_target_with_homes(&sace_link_slash, &[]),
            Err(WipeRefusal::Dangerous(_))
        ));

        let mut wipe_cfg = base_config(bin_dir.clone(), sace_link_slash);
        wipe_cfg.data_action = DataAction::Wipe { confirmed: true };
        assert!(
            execute(&wipe_cfg).await.is_err(),
            "trailing-slash symlink --data-dir must be rejected"
        );
        assert!(
            valid_sace.join("tokens.json").exists(),
            "target of symlinked --data-dir must remain intact"
        );
    }

    if fs::symlink_metadata(&repo_link)
        .expect("repo_link meta")
        .file_type()
        .is_symlink()
    {
        let repo_link_slash = PathBuf::from(format!("{}/", repo_link.display()));
        let mut proj_cfg = base_config(bin_dir, valid_sace);
        proj_cfg.projects = vec![repo_link_slash];
        assert!(
            execute(&proj_cfg).await.is_err(),
            "trailing-slash symlink --project must be rejected"
        );
        assert!(
            real_repo.join(".sace/state.json").exists(),
            "target of symlinked --project must remain intact"
        );
    }
}

#[tokio::test]
async fn bin_sweep_preserves_user_directories_named_like_sace_bins() {
    let scratch = sace_host::ScratchDir::new("uninstall-user-dir").expect("scratch");
    let bin_dir = scratch.path().join("bin");
    let data_dir = scratch.path().join("data");
    fs::create_dir_all(bin_dir.join("sace")).expect("create user dir named sace");
    fs::create_dir_all(bin_dir.join(".sace-install.json")).expect("create user dir named metadata");
    fs::create_dir_all(bin_dir.join(".sace-rollback")).expect("create rollback dir");
    fs::create_dir_all(&data_dir).expect("create data dir");

    fs::write(bin_dir.join("sace/keep.txt"), b"user-data").expect("write keep.txt");
    fs::write(bin_dir.join(".sace-install.json/keep2.txt"), b"user-meta").expect("write keep2");
    fs::write(bin_dir.join(".sace-rollback/prev"), b"old").expect("write rollback file");
    fs::write(bin_dir.join("sgp"), b"stub").expect("write sgp");
    fs::write(bin_dir.join("sace-server"), b"stub").expect("write sace-server");

    let config = base_config(bin_dir.clone(), data_dir);
    let report = execute(&config).await.expect("uninstall succeeds");
    assert_eq!(
        fs::read_to_string(bin_dir.join("sace/keep.txt")).expect("keep.txt survives"),
        "user-data"
    );
    assert_eq!(
        fs::read_to_string(bin_dir.join(".sace-install.json/keep2.txt"))
            .expect("keep2.txt survives"),
        "user-meta"
    );
    assert!(!bin_dir.join("sgp").exists());
    assert!(!bin_dir.join("sace-server").exists());
    assert!(!bin_dir.join(".sace-rollback").exists());
    assert!(
        !report
            .binaries
            .iter()
            .any(|item| item.target.ends_with("/sace") || item.target.ends_with("\\sace")),
        "user directory named `sace` must not be planned for removal"
    );
}

#[tokio::test]
async fn multi_instance_isolation_preserves_other_instance_bins_dbs_and_sessions() {
    let scratch = sace_host::ScratchDir::new("uninstall-multi").expect("scratch");
    let bin_a = scratch.path().join("bin-a");
    let bin_b = scratch.path().join("bin-b");
    let data_a = scratch.path().join("data-a");
    let data_b = scratch.path().join("data-b");
    populate_fake_instance(&bin_a, &data_a, "http://127.0.0.1:8442");
    populate_fake_instance(&bin_b, &data_b, "http://127.0.0.1:9442");
    fs::write(
        data_a.join("sgp-sessions/session-b.json"),
        serde_json::to_vec(&json!({ "origin": "http://127.0.0.1:9442", "repo_id": "other" }))
            .expect("json"),
    )
    .expect("write shared session-b");

    let mut config = base_config(bin_a.clone(), data_a.clone());
    config.origin = Some("http://127.0.0.1:8442/".to_owned());
    let report = execute(&config)
        .await
        .expect("instance A uninstall succeeds");
    assert_eq!(report.sessions.len(), 1);
    assert!(!bin_a.join("sace").exists());
    assert!(!data_a.join("sgp-sessions/session-a.json").exists());
    assert!(
        data_a.join("sgp-sessions/session-b.json").exists(),
        "session for origin B must remain untouched"
    );

    assert!(bin_b.join("sace").exists());
    assert!(bin_b.join("sgp").exists());
    assert!(data_b.join("demo.sace.db").exists());
    assert!(data_b.join("sgp-sessions/session-a.json").exists());
}

#[tokio::test]
async fn project_cleanup_strips_sace_hooks_rules_skills_and_metadata_preserving_user_content() {
    let scratch = sace_host::ScratchDir::new("uninstall-project").expect("scratch");
    let bin_dir = scratch.path().join("bin");
    let data_dir = scratch.path().join("data");
    let repo = scratch.path().join("repo");
    fs::create_dir_all(&bin_dir).expect("bin");
    fs::create_dir_all(&data_dir).expect("data");
    fs::create_dir_all(&repo).expect("repo");

    fs::write(repo.join("AGENTS.md"), "# User Agent Rules\nKeep this.\n").expect("write agents");
    fs::create_dir_all(repo.join(".claude")).expect("create .claude");
    fs::write(
        repo.join(".claude/settings.json"),
        serde_json::to_vec_pretty(&json!({
            "permissions": { "allow": ["Bash(cargo test)"] },
            "hooks": {
                "PreToolUse": [{
                    "matcher": "Bash",
                    "hooks": [{ "type": "command", "command": "my-custom-lint" }]
                }]
            }
        }))
        .expect("json"),
    )
    .expect("write claude settings");
    fs::create_dir_all(repo.join(".cursor")).expect("create .cursor");
    fs::write(
        repo.join(".cursor/hooks.json"),
        serde_json::to_vec_pretty(&json!({
            "version": 1,
            "hooks": {
                "beforeShellExecution": [{ "command": "user-cursor-hook" }]
            }
        }))
        .expect("json"),
    )
    .expect("write cursor hooks");
    fs::create_dir_all(repo.join(".agents/skills/user-skill")).expect("user skill dir");
    fs::write(
        repo.join(".agents/skills/user-skill/SKILL.md"),
        "# User Skill\n",
    )
    .expect("write user skill");
    fs::create_dir_all(repo.join(".sace")).expect("create .sace");
    fs::write(repo.join(".sace/state.json"), b"{}").expect("write .sace metadata");

    project::configure(&repo, true).expect("install SACE hooks, rules, and skills");
    assert!(repo.join(".agents/skills/sace-init/SKILL.md").exists());
    assert!(repo.join(".cursor/rules/sace.mdc").exists());

    let mut config = base_config(bin_dir, data_dir);
    config.projects = vec![repo.clone()];
    let report = execute(&config).await.expect("project cleanup succeeds");
    assert_eq!(report.projects.len(), 1);
    let cleaned = &report.projects[0];
    assert!(!cleaned.hooks.is_empty());
    assert!(!cleaned.rules.is_empty());
    assert_eq!(cleaned.skills.len(), 6);
    assert_eq!(cleaned.metadata.len(), 1);

    let agents_md = fs::read_to_string(repo.join("AGENTS.md")).expect("read AGENTS.md");
    assert!(!agents_md.contains("<!-- sace:begin -->"));
    assert!(agents_md.contains("# User Agent Rules"));
    assert!(agents_md.contains("Keep this."));

    assert!(!repo.join("CLAUDE.md").exists());
    assert!(!repo.join("GEMINI.md").exists());
    assert!(!repo.join(".github/copilot-instructions.md").exists());
    assert!(!repo.join(".cursor/rules/sace.mdc").exists());
    assert!(!repo.join(".agents/hooks.json").exists());
    assert!(!repo.join(".agents/skills/sace-init/SKILL.md").exists());
    assert!(!repo.join(".agents/skills/sace-workflow/SKILL.md").exists());
    assert!(!repo.join(".claude/skills/sace-init/SKILL.md").exists());
    assert!(!repo.join(".claude/skills/sace-workflow/SKILL.md").exists());
    assert!(!repo.join(".agents/skills/sace-red-team/SKILL.md").exists());
    assert!(!repo.join(".claude/skills/sace-red-team/SKILL.md").exists());
    assert!(!repo.join(".sace").exists());

    assert!(repo.join(".agents/skills/user-skill/SKILL.md").exists());
    let claude: Value = serde_json::from_str(
        &fs::read_to_string(repo.join(".claude/settings.json")).expect("read claude settings"),
    )
    .expect("parse claude settings");
    assert_eq!(claude["permissions"]["allow"][0], "Bash(cargo test)");
    let pre_tool = claude["hooks"]["PreToolUse"]
        .as_array()
        .expect("user PreToolUse kept");
    assert_eq!(pre_tool.len(), 1);
    assert_eq!(pre_tool[0]["hooks"][0]["command"], "my-custom-lint");

    let cursor: Value = serde_json::from_str(
        &fs::read_to_string(repo.join(".cursor/hooks.json")).expect("read cursor hooks"),
    )
    .expect("parse cursor hooks");
    let shell_hooks = cursor["hooks"]["beforeShellExecution"]
        .as_array()
        .expect("user cursor hook kept");
    assert_eq!(shell_hooks.len(), 1);
    assert_eq!(shell_hooks[0]["command"], "user-cursor-hook");
    assert!(cursor["hooks"].get("preToolUse").is_none());
}

#[tokio::test]
async fn project_cleanup_deletes_crlf_cursor_rule_file_when_empty() {
    let scratch = sace_host::ScratchDir::new("uninstall-cursor-crlf").expect("scratch");
    let bin_dir = scratch.path().join("bin");
    let data_dir = scratch.path().join("data");
    let repo = scratch.path().join("repo");
    fs::create_dir_all(&bin_dir).expect("bin");
    fs::create_dir_all(&data_dir).expect("data");
    fs::create_dir_all(repo.join(".cursor/rules")).expect("create .cursor/rules");
    fs::write(
        repo.join(".cursor/rules/sace.mdc"),
        "---\r\nalwaysApply: true\r\n---\r\n\r\n<!-- sace:begin -->\r\nManaged SACE rules\r\n<!-- sace:end -->\r\n",
    )
    .expect("write CRLF cursor rule");

    let mut config = base_config(bin_dir, data_dir);
    config.projects = vec![repo.clone()];
    let report = execute(&config)
        .await
        .expect("CRLF project cleanup succeeds");
    assert_eq!(report.projects.len(), 1);
    let cleaned = &report.projects[0];
    assert_eq!(cleaned.rules.len(), 1);
    assert_eq!(cleaned.rules[0].action, "remove_rule_file");
    assert!(
        !repo.join(".cursor/rules/sace.mdc").exists(),
        "CRLF .cursor/rules/sace.mdc should be deleted once only its frontmatter remains"
    );
}

#[test]
fn windows_self_delete_helper_formats_safe_args_and_refuses_unsafe_paths() {
    let args = build_windows_self_delete_args(Path::new(r"\\?\C:\Users\Alice Smith\bin\sace.exe"))
        .expect("valid path");
    assert_eq!(args[0], "/C");
    assert_eq!(
        args[1],
        r#"ping 127.0.0.1 -n 2 >NUL & del /F /Q "C:\Users\Alice Smith\bin\sace.exe""#
    );

    for bad in [
        "",
        "C:\\Users\\Alice\\bin\\sace.exe\nwhoami",
        "C:\\Users\\Alice\\bin\\sace.exe\r\n",
        r#"C:\Users\Alice\" & calc.exe"#,
        r"C:\Users\%USERNAME%\sace.exe",
        r"C:\Users\Alice\sace.exe&calc",
        r"C:\Users\Alice\sace.exe|calc",
        r"C:\Users\Alice\..\sace.exe",
    ] {
        assert!(
            build_windows_self_delete_args(Path::new(bad)).is_err(),
            "unsafe path must be refused: {bad:?}"
        );
    }

    assert!(validate_service_name("SACE Server").is_ok());
    assert!(validate_service_name("sace-standalone.service").is_ok());
    assert!(validate_service_name("com.sace.server").is_ok());
    for bad_service in [
        "",
        " SACE",
        "SACE ",
        "SACE  Server",
        "SACE\tServer",
        "SACE\nServer",
        "SACE;rm",
        "--now",
        "../evil",
        "a; rm -rf /",
        "SACE$HOME",
    ] {
        assert!(
            validate_service_name(bad_service).is_err(),
            "unsafe service name must be refused: {bad_service:?}"
        );
    }

    assert!(is_sace_bin_entry("sace"));
    assert!(is_sace_bin_entry("sgp.exe"));
    assert!(is_sace_bin_entry("sace-server.exe.bak"));
    assert!(is_sace_bin_entry("sace-server.old-20260401T120000Z"));
    assert!(is_sace_bin_entry("sace-hammer.pdb"));
    assert!(is_sace_bin_entry("sace-adapter-rs.d"));
    assert!(is_sace_bin_entry("sace-mcp.new"));
    assert!(is_sace_bin_entry(".sace-install.json"));
    assert!(is_sace_bin_entry(".sace-rollback"));
    assert!(!is_sace_bin_entry("sace-custom"));
    assert!(!is_sace_bin_entry("cargo"));
    assert!(!is_sace_bin_entry("sace.sh"));
}

#[tokio::test]
async fn cli_run_supports_help_and_dry_run_json() {
    let scratch = sace_host::ScratchDir::new("uninstall-cli").expect("scratch");
    let bin_dir = scratch.path().join("bin");
    let data_dir = scratch.path().join("data");
    populate_fake_instance(&bin_dir, &data_dir, "http://127.0.0.1:8442");

    run(&data_dir, &["--help".to_owned()])
        .await
        .expect("--help succeeds");

    let args = vec![
        "--dry-run".to_owned(),
        "--json".to_owned(),
        "--bin-dir".to_owned(),
        bin_dir.display().to_string(),
        "--data-dir".to_owned(),
        data_dir.display().to_string(),
    ];
    run(&data_dir, &args)
        .await
        .expect("--dry-run --json succeeds");
    assert!(bin_dir.join("sace").exists());
    assert!(data_dir.join("demo.sace.db").exists());
}

#[tokio::test]
async fn cli_run_requires_purge_all_or_data_and_yes_before_wiping_data() {
    let scratch = sace_host::ScratchDir::new("uninstall-purge-flags").expect("scratch");

    let bin_default = scratch.path().join("bin-default");
    let data_default = scratch.path().join("data-default");
    populate_fake_instance(&bin_default, &data_default, "http://127.0.0.1:8442");
    run(
        &data_default,
        &[
            "--bin-dir".into(),
            bin_default.display().to_string(),
            "--data-dir".into(),
            data_default.display().to_string(),
        ],
    )
    .await
    .expect("default uninstall succeeds");
    assert!(data_default.join("demo.sace.db").exists());
    assert!(!bin_default.join("sace").exists());

    for flag in ["--purge-all", "--data"] {
        let bin_dir = scratch.path().join(format!("bin-{flag}"));
        let data_dir = scratch.path().join(format!("data-{flag}"));
        populate_fake_instance(&bin_dir, &data_dir, "http://127.0.0.1:8442");
        let err = run(
            &data_dir,
            &[
                flag.into(),
                "--bin-dir".into(),
                bin_dir.display().to_string(),
                "--data-dir".into(),
                data_dir.display().to_string(),
            ],
        )
        .await
        .expect_err("must require --yes");
        assert!(err.to_string().contains("--yes"), "{err}");
        assert!(bin_dir.join("sace").exists());
        assert!(data_dir.join("demo.sace.db").exists());

        run(
            &data_dir,
            &[
                flag.into(),
                "--yes".into(),
                "--bin-dir".into(),
                bin_dir.display().to_string(),
                "--data-dir".into(),
                data_dir.display().to_string(),
            ],
        )
        .await
        .expect("wipe with --yes succeeds");
        assert!(!data_dir.exists(), "{flag} --yes must wipe data_dir");
    }
}

fn seed_multi_hook_repo(repo: &Path) {
    fs::create_dir_all(repo).expect("create repo");
    project::configure(repo, true).expect("configure repo");

    // Standalone .agents/hooks/sace-guard.json with SACE hook.
    fs::create_dir_all(repo.join(".agents/hooks")).expect("create .agents/hooks");
    fs::write(
        repo.join(".agents/hooks/sace-guard.json"),
        serde_json::to_vec_pretty(&json!({
            "sace-guard": {
                "PreToolUse": [{
                    "matcher": "run_command|read_file|write_file|edit_file",
                    "hooks": [{ "type": "command", "command": "sgp hook-guard --antigravity" }]
                }]
            }
        }))
        .expect("json"),
    )
    .expect("write .agents/hooks/sace-guard.json");

    // .gemini/settings.json with both SACE and unrelated user hook.
    fs::create_dir_all(repo.join(".gemini")).expect("create .gemini");
    fs::write(
        repo.join(".gemini/settings.json"),
        serde_json::to_vec_pretty(&json!({
            "theme": "apollo",
            "hooks": {
                "PreToolUse": [
                    { "matcher": "Shell", "hooks": [{ "type": "command", "command": "gemini-user-hook" }] },
                    { "matcher": "Write", "hooks": [{ "type": "command", "command": "/home/alice/.local/bin/sgp hook-guard" }] }
                ]
            }
        }))
        .expect("json"),
    )
    .expect("write .gemini/settings.json");

    // .codex/hooks.json with only SACE hook.
    fs::create_dir_all(repo.join(".codex")).expect("create .codex");
    fs::write(
        repo.join(".codex/hooks.json"),
        serde_json::to_vec_pretty(&json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "Bash",
                    "hooks": [{ "type": "command", "command": "sgp hook-guard" }]
                }]
            }
        }))
        .expect("json"),
    )
    .expect("write .codex/hooks.json");

    // .claude/settings.local.json with user hook + SACE hook.
    fs::write(
        repo.join(".claude/settings.local.json"),
        serde_json::to_vec_pretty(&json!({
            "hooks": {
                "PreToolUse": [
                    { "matcher": "Read", "hooks": [{ "type": "command", "command": "echo sgp hook-guard" }] },
                    { "matcher": "Edit", "hooks": [{ "type": "command", "command": "SACE_GUARD_READS=0 sgp hook-guard" }] }
                ]
            }
        }))
        .expect("json"),
    )
    .expect("write .claude/settings.local.json");
}

#[tokio::test]
async fn auto_discovers_registered_repos_and_strips_all_hook_variants_preserving_user_hooks() {
    let scratch = sace_host::ScratchDir::new("uninstall-discover").expect("scratch");
    let bin_dir = scratch.path().join("bin");
    let home_dir = scratch.path().join("sace-home");
    let repo_a = scratch.path().join("repo-a");
    let repo_b = scratch.path().join("repo-b");
    let missing_repo = scratch.path().join("deleted-repo");

    populate_fake_instance(&bin_dir, &home_dir, "http://127.0.0.1:8442");
    fs::create_dir_all(home_dir.join("data")).expect("create data subdir");
    fs::write(
        home_dir.join("data/registry.json"),
        serde_json::to_vec_pretty(&json!({
            "version": 1,
            "repos": [
                { "repo_id": "repo-a", "repo_root": repo_a },
                { "repo_id": "deleted", "repo_root": missing_repo }
            ]
        }))
        .expect("json"),
    )
    .expect("write nested registry.json");

    let repo_b_canon = {
        fs::create_dir_all(&repo_b).expect("create repo-b");
        sace_host::canonical_plain(&repo_b).expect("canon repo-b")
    };
    fs::write(
        home_dir.join("remotes.toml"),
        format!(
            "\"{}\" = \"sace://127.0.0.1:8442/repo-b\"\n",
            repo_b_canon.display().to_string().replace('\\', "\\\\")
        ),
    )
    .expect("write remotes.toml");

    seed_multi_hook_repo(&repo_a);

    // Repo B uses top-level PreToolUse in .gemini/sace-guard.json plus a custom hook in .claude/sace-guard.json.
    fs::create_dir_all(repo_b.join(".gemini")).expect("create repo_b/.gemini");
    fs::write(
        repo_b.join(".gemini/sace-guard.json"),
        serde_json::to_vec_pretty(&json!({
            "PreToolUse": [{
                "matcher": "run_command",
                "hooks": [{ "type": "command", "command": "sgp hook-guard --antigravity" }]
            }]
        }))
        .expect("json"),
    )
    .expect("write repo_b/.gemini/sace-guard.json");
    fs::create_dir_all(repo_b.join(".claude")).expect("create repo_b/.claude");
    fs::write(
        repo_b.join(".claude/sace-guard.json"),
        serde_json::to_vec_pretty(&json!({
            "sace-guard": {
                "PreToolUse": [
                    { "matcher": "Bash", "hooks": [{ "type": "command", "command": "custom-audit" }] },
                    { "matcher": "Edit", "hooks": [{ "type": "command", "command": "sgp.exe hook-guard" }] }
                ]
            }
        }))
        .expect("json"),
    )
    .expect("write repo_b/.claude/sace-guard.json");
    fs::create_dir_all(repo_b.join(".agents/hooks")).expect("create repo_b/.agents/hooks");
    fs::write(
        repo_b.join(".agents/hooks/sace-guard.json"),
        serde_json::to_vec_pretty(&json!({
            "version": 1,
            "sace-guard": {
                "PreToolUse": [{
                    "matcher": "write_file",
                    "hooks": [{ "type": "command", "command": "sgp hook-guard --antigravity" }]
                }]
            }
        }))
        .expect("json"),
    )
    .expect("write repo_b/.agents/hooks/sace-guard.json");

    // Run `sace uninstall` via CLI with NO `--project` flag.
    run(
        &home_dir,
        &[
            "--bin-dir".into(),
            bin_dir.display().to_string(),
            "--data-dir".into(),
            home_dir.display().to_string(),
        ],
    )
    .await
    .expect("uninstall without --project succeeds");

    assert!(!bin_dir.join("sgp").exists());
    assert!(!bin_dir.join("sace").exists());

    // Repo A: all SACE hooks/files stripped, unrelated user hooks preserved.
    assert!(!repo_a.join(".agents/hooks.json").exists());
    assert!(!repo_a.join(".agents/hooks/sace-guard.json").exists());
    assert!(!repo_a.join(".agents").exists());
    assert!(!repo_a.join(".claude/settings.json").exists());
    assert!(!repo_a.join(".codex").exists());
    assert!(!repo_a.join(".cursor").exists());

    let gemini: Value = serde_json::from_str(
        &fs::read_to_string(repo_a.join(".gemini/settings.json")).expect("read gemini"),
    )
    .expect("parse gemini");
    assert_eq!(gemini["theme"], "apollo");
    let gemini_pre = gemini["hooks"]["PreToolUse"]
        .as_array()
        .expect("gemini pre");
    assert_eq!(gemini_pre.len(), 1);
    assert_eq!(gemini_pre[0]["hooks"][0]["command"], "gemini-user-hook");

    let claude_local: Value = serde_json::from_str(
        &fs::read_to_string(repo_a.join(".claude/settings.local.json")).expect("read claude local"),
    )
    .expect("parse claude local");
    let claude_local_pre = claude_local["hooks"]["PreToolUse"]
        .as_array()
        .expect("claude local pre");
    assert_eq!(claude_local_pre.len(), 1);
    assert_eq!(
        claude_local_pre[0]["hooks"][0]["command"],
        "echo sgp hook-guard"
    );

    // Repo B: empty sace-guard.json files removed, custom hook in .claude/sace-guard.json kept.
    assert!(!repo_b.join(".gemini/sace-guard.json").exists());
    assert!(!repo_b.join(".gemini").exists());
    assert!(!repo_b.join(".agents/hooks/sace-guard.json").exists());
    assert!(!repo_b.join(".agents").exists());

    let repo_b_guard: Value = serde_json::from_str(
        &fs::read_to_string(repo_b.join(".claude/sace-guard.json")).expect("read repo_b guard"),
    )
    .expect("parse repo_b guard");
    let repo_b_pre = repo_b_guard["sace-guard"]["PreToolUse"]
        .as_array()
        .expect("repo_b pre");
    assert_eq!(repo_b_pre.len(), 1);
    assert_eq!(repo_b_pre[0]["hooks"][0]["command"], "custom-audit");
}

#[tokio::test]
async fn dry_run_auto_discovers_all_registered_projects_without_mutating_disk() {
    let scratch = sace_host::ScratchDir::new("uninstall-discover-dry").expect("scratch");
    let bin_dir = scratch.path().join("bin");
    let home_dir = scratch.path().join("sace-home");
    let repo_a = scratch.path().join("repo-a");
    let repo_b = scratch.path().join("repo-b");

    populate_fake_instance(&bin_dir, &home_dir, "http://127.0.0.1:8442");
    fs::create_dir_all(home_dir.join("data")).expect("create data subdir");
    fs::write(
        home_dir.join("data/registry.json"),
        serde_json::to_vec_pretty(&json!({
            "version": 1,
            "repos": [
                { "repo_id": "repo-a", "repo_root": repo_a },
                { "repo_id": "repo-b", "repo_root": repo_b }
            ]
        }))
        .expect("json"),
    )
    .expect("write registry.json");

    seed_multi_hook_repo(&repo_a);
    seed_multi_hook_repo(&repo_b);

    let mut config = base_config(bin_dir.clone(), home_dir);
    config.dry_run = true;
    let report = execute(&config).await.expect("dry-run succeeds");
    assert_eq!(report.projects.len(), 2);
    for proj in &report.projects {
        assert!(!proj.hooks.is_empty());
        assert!(proj.hooks.iter().all(|item| !item.applied));
    }
    let rendered = report.render_text();
    assert!(rendered.contains(&repo_a.file_name().unwrap().to_string_lossy().to_string()));
    assert!(rendered.contains(&repo_b.file_name().unwrap().to_string_lossy().to_string()));
    assert!(rendered.contains("[planned]"));

    assert!(bin_dir.join("sgp").exists());
    assert!(repo_a.join(".agents/hooks/sace-guard.json").exists());
    assert!(repo_b.join(".agents/hooks.json").exists());
    assert!(repo_b.join(".codex/hooks.json").exists());
}

#[tokio::test]
async fn keep_projects_skips_discovered_project_cleanup_and_rejects_project_flag() {
    let scratch = sace_host::ScratchDir::new("uninstall-keep-projects").expect("scratch");
    let bin_dir = scratch.path().join("bin");
    let home_dir = scratch.path().join("sace-home");
    let repo = scratch.path().join("repo");

    populate_fake_instance(&bin_dir, &home_dir, "http://127.0.0.1:8442");
    fs::create_dir_all(home_dir.join("data")).expect("create data subdir");
    fs::write(
        home_dir.join("data/registry.json"),
        serde_json::to_vec_pretty(&json!({
            "version": 1,
            "repos": [{ "repo_id": "repo", "repo_root": repo }]
        }))
        .expect("json"),
    )
    .expect("write registry.json");
    seed_multi_hook_repo(&repo);

    let err = run(
        &home_dir,
        &[
            "--keep-projects".into(),
            "--project".into(),
            repo.display().to_string(),
            "--bin-dir".into(),
            bin_dir.display().to_string(),
            "--data-dir".into(),
            home_dir.display().to_string(),
        ],
    )
    .await
    .expect_err("--keep-projects and --project must conflict");
    assert!(err.to_string().contains("--keep-projects"), "{err}");

    run(
        &home_dir,
        &[
            "--keep-projects".into(),
            "--bin-dir".into(),
            bin_dir.display().to_string(),
            "--data-dir".into(),
            home_dir.display().to_string(),
        ],
    )
    .await
    .expect("--keep-projects succeeds");

    assert!(!bin_dir.join("sgp").exists());
    assert!(repo.join(".agents/hooks.json").exists());
    assert!(repo.join(".agents/hooks/sace-guard.json").exists());
    assert!(repo.join(".claude/settings.json").exists());
    assert!(repo.join(".gemini/settings.json").exists());
    assert!(repo.join(".codex/hooks.json").exists());
}

#[tokio::test]
async fn cli_run_accepts_repeated_project_flags() {
    let scratch = sace_host::ScratchDir::new("uninstall-multi-project").expect("scratch");
    let bin_dir = scratch.path().join("bin");
    let data_dir = scratch.path().join("data");
    let repo1 = scratch.path().join("repo-1");
    let repo2 = scratch.path().join("repo-2");
    populate_fake_instance(&bin_dir, &data_dir, "http://127.0.0.1:8442");
    seed_multi_hook_repo(&repo1);
    seed_multi_hook_repo(&repo2);

    run(
        &data_dir,
        &[
            "--project".into(),
            repo1.display().to_string(),
            "--project".into(),
            repo2.display().to_string(),
            "--bin-dir".into(),
            bin_dir.display().to_string(),
            "--data-dir".into(),
            data_dir.display().to_string(),
        ],
    )
    .await
    .expect("repeated --project succeeds");

    assert!(!bin_dir.join("sgp").exists());
    assert!(!repo1.join(".agents/hooks.json").exists());
    assert!(!repo1.join(".agents/hooks/sace-guard.json").exists());
    assert!(!repo2.join(".agents/hooks.json").exists());
    assert!(!repo2.join(".agents/hooks/sace-guard.json").exists());
}

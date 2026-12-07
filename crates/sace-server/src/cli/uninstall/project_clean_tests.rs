use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::execute;
use super::project_clean::validate_project_root_with_homes;
use super::tests::{base_config, populate_fake_instance};

#[tokio::test]
async fn strip_hooks_preserves_unrelated_empty_arrays_and_empty_hook_events() {
    let scratch = sace_host::ScratchDir::new("uninstall-empty-arrays").expect("scratch");
    let bin_dir = scratch.path().join("bin");
    let data_dir = scratch.path().join("sace-home");
    let repo = scratch.path().join("repo");
    populate_fake_instance(&bin_dir, &data_dir, "http://127.0.0.1:8442");

    fs::create_dir_all(repo.join(".claude")).expect("create .claude");
    fs::write(
        repo.join(".claude/settings.json"),
        serde_json::to_vec_pretty(&json!({
            "additionalDirectories": [],
            "enabledMcpjsonServers": [],
            "hooks": {
                "PreToolUse": [{
                    "matcher": "Edit",
                    "hooks": [{ "type": "command", "command": "sgp hook-guard" }]
                }],
                "PostToolUse": []
            }
        }))
        .expect("json"),
    )
    .expect("write .claude/settings.json");

    let mut config = base_config(bin_dir, data_dir);
    config.projects = vec![repo.clone()];
    execute(&config).await.expect("uninstall succeeds");

    let settings_path = repo.join(".claude/settings.json");
    assert!(
        settings_path.exists(),
        ".claude/settings.json must not be deleted when unrelated empty arrays remain"
    );
    let parsed: Value =
        serde_json::from_str(&fs::read_to_string(&settings_path).expect("read settings"))
            .expect("parse settings");
    assert_eq!(parsed["additionalDirectories"], json!([]));
    assert_eq!(parsed["enabledMcpjsonServers"], json!([]));
    assert_eq!(parsed["hooks"]["PostToolUse"], json!([]));
    assert!(parsed["hooks"].get("PreToolUse").is_none());
}

#[tokio::test]
async fn uninstall_rejects_unsafe_registered_and_explicit_project_roots() {
    let scratch = sace_host::ScratchDir::new("uninstall-unsafe-roots").expect("scratch");
    let bin_dir = scratch.path().join("bin");
    let fake_home = scratch.path().join("fake-home");
    let data_dir = fake_home.join(".sace");
    populate_fake_instance(&bin_dir, &data_dir, "http://127.0.0.1:8442");

    fs::create_dir_all(fake_home.join(".claude")).expect("create fake_home/.claude");
    fs::write(
        fake_home.join(".claude/settings.json"),
        serde_json::to_vec_pretty(&json!({
            "hooks": {
                "PreToolUse": [{
                    "matcher": "Edit",
                    "hooks": [{ "type": "command", "command": "sgp hook-guard" }]
                }]
            }
        }))
        .expect("json"),
    )
    .expect("write fake_home settings");

    let fs_root = if cfg!(windows) { r"C:\" } else { "/" };
    let traversal_abs = if cfg!(windows) {
        r"C:\tmp\..\escape"
    } else {
        "/tmp/../escape"
    };
    let homes = vec![fake_home.clone()];
    assert!(
        validate_project_root_with_homes(&fake_home, true, &homes).is_err(),
        "$HOME must be rejected as a project root"
    );
    assert!(
        validate_project_root_with_homes(Path::new(fs_root), true, &homes).is_err(),
        "filesystem root must be rejected"
    );
    assert!(
        validate_project_root_with_homes(Path::new("../relative-escape"), true, &homes).is_err(),
        "relative traversal path must be rejected"
    );

    fs::write(
        data_dir.join("registry.json"),
        serde_json::to_vec_pretty(&json!({
            "version": 1,
            "repos": [
                { "repo_id": "root", "repo_root": fs_root },
                { "repo_id": "rel", "repo_root": "../relative-escape" },
                { "repo_id": "dot", "repo_root": "." },
                { "repo_id": "home", "repo_root": fake_home }
            ]
        }))
        .expect("json"),
    )
    .expect("write poisoned registry.json");
    fs::write(
        data_dir.join("remotes.toml"),
        format!(
            "\"{}\" = \"sace://127.0.0.1:8442/root\"\n\"{}\" = \"sace://127.0.0.1:8442/trav\"\n\"{}\" = \"sace://127.0.0.1:8442/home\"\n",
            fs_root.replace('\\', "\\\\"),
            traversal_abs.replace('\\', "\\\\"),
            fake_home.display().to_string().replace('\\', "\\\\"),
        ),
    )
    .expect("write poisoned remotes.toml");

    let config = base_config(bin_dir.clone(), data_dir.clone());
    let report = execute(&config).await.expect("uninstall succeeds safely");
    assert!(report.projects.is_empty(), "unsafe roots must be skipped");
    assert!(
        !report.warnings.is_empty(),
        "unsafe roots must produce warnings"
    );
    assert!(
        data_dir.exists() && data_dir.join("blobs").exists(),
        "DataAction::Preserve must never wipe fake_home/.sace"
    );
    assert!(
        fake_home.join(".claude/settings.json").exists(),
        "fake_home/.claude/settings.json must remain untouched"
    );

    for bad in [
        PathBuf::from(fs_root),
        PathBuf::from("../relative-escape"),
        fake_home.clone(),
    ] {
        let mut bad_cfg = base_config(bin_dir.clone(), data_dir.clone());
        bad_cfg.projects = vec![bad.clone()];
        assert!(
            execute(&bad_cfg).await.is_err(),
            "explicit --project {} must be rejected",
            bad.display()
        );
    }
    assert!(
        data_dir.exists(),
        "rejected explicit --project must leave data_dir intact"
    );
}

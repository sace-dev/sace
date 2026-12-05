use super::cache::adapter_specs;
use std::fs;

#[test]
fn adapter_specs_includes_cargo_manifests_for_rust_repos() {
    let tmp = std::env::temp_dir().join(format!("sace-impacted-manifests-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(tmp.join("src")).unwrap();
    fs::write(
        tmp.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(tmp.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
    assert!(
        sace_host::command("git")
            .args(["init", "-q"])
            .current_dir(&tmp)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        sace_host::command("git")
            .args(["add", "."])
            .current_dir(&tmp)
            .status()
            .unwrap()
            .success()
    );
    let specs = adapter_specs(&tmp).unwrap();
    assert!(specs.iter().any(|(lang, _)| lang == "rust"), "{specs:?}");
    assert!(
        specs
            .iter()
            .any(|(lang, cmd)| { lang == "text" && cmd.iter().any(|a| a.contains("Cargo.toml")) }),
        "{specs:?}"
    );
    let _ = fs::remove_dir_all(&tmp);
}

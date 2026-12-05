use super::{PinState, entry_pin_reports, pins_root, unpinned_warnings};
use crate::registry::{AddAdaptersRequest, RegistryConfig, RepoRegistry, spawn_adapters_checked};
use sace_engine::SimClock;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn test_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir()
        .join("sace-registry-pin-tests")
        .join(format!("{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn pinning_registry(data: &Path) -> RepoRegistry {
    let mut config = RegistryConfig::new(data);
    config.compiler.max_workers = 1;
    config.pin_adapters = true;
    RepoRegistry::open(config, Arc::new(SimClock::new(1_700_000_000_000))).unwrap()
}

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/passthrough_adapter.py")
}

/// A private copy of the passthrough fixture: the "mutable checkout" the adapter is built in.
fn checkout_adapter(dir: &Path) -> PathBuf {
    let script = dir.join("checkout/passthrough_adapter.py");
    fs::create_dir_all(script.parent().unwrap()).unwrap();
    fs::copy(fixture(), &script).unwrap();
    script
}

fn spec(language: &str, script: &Path) -> (String, Vec<String>) {
    let python = sace_host::resolve_python(None)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    (
        language.to_string(),
        vec![
            python,
            script.display().to_string(),
            "--language".to_string(),
            language.to_string(),
        ],
    )
}

/// `true` when every sidecar of `adapters` starts and answers its protocol probe.
fn starts(adapters: &[(String, Vec<String>)]) -> bool {
    spawn_adapters_checked(adapters, None, true).is_ok()
}

fn seed(reg: &RepoRegistry, adapters: Vec<(String, Vec<String>)>) {
    let files = vec![("notes.txt".to_string(), "keep me\n".to_string())];
    reg.import_snapshot(
        reg.new_entry("live", None, adapters).unwrap(),
        "seed",
        crate::promote::tests::opaque_snapshot("text", &files),
    )
    .unwrap();
}

#[test]
fn registered_sidecar_keeps_running_its_pin_while_the_checkout_changes() {
    let dir = test_dir("register");
    let script = checkout_adapter(&dir);
    let data = dir.join("data");
    let reg = pinning_registry(&data);
    let source = spec("text", &script);
    seed(&reg, vec![source.clone()]);

    let entry = reg.get_entry("live").unwrap();
    let (_, argv) = &entry.adapters[0];
    assert!(
        Path::new(&argv[1]).starts_with(pins_root(&data)),
        "{argv:?}"
    );
    assert_eq!(argv[2..], source.1[2..], "arguments are kept");
    let pin = entry.pins.get("text").unwrap();
    assert_eq!(pin.source_command, source.1);
    let on_disk = fs::read_to_string(reg.registry_path()).unwrap();
    assert!(
        on_disk.contains(&pin.hash),
        "registry.json records the hash"
    );
    assert!(starts(&entry.adapters));

    // A broken rebuild in the checkout: the source no longer starts, the pin still does,
    // including for a sidecar respawned (or a server restarted) after the change.
    fs::write(&script, "raise SystemExit(3)\n").unwrap();
    assert!(!starts(std::slice::from_ref(&source)));
    let reopened = pinning_registry(&data);
    let entry = reopened.get_entry("live").unwrap();
    assert!(starts(&entry.adapters));
    assert_eq!(entry_pin_reports(&entry)[0].state, PinState::SourceChanged);
    drop(reopened);

    // A working rebuild is promoted only by the explicit re-pin, beside the old pin.
    fs::write(
        &script,
        fs::read_to_string(fixture()).unwrap() + "\n# rebuilt\n",
    )
    .unwrap();
    let old_pin = entry.pins["text"].clone();
    let outcomes = reg.repin_adapters("live", &[]).unwrap();
    assert_eq!(outcomes.len(), 1);
    assert!(outcomes[0].changed);
    assert_eq!(
        outcomes[0].previous_hash.as_deref(),
        Some(old_pin.hash.as_str())
    );
    let promoted = reg.get_entry("live").unwrap();
    assert_ne!(promoted.adapters, entry.adapters);
    assert!(starts(&promoted.adapters));
    assert!(old_pin.bundle.is_dir(), "the previous pin is never deleted");
    assert_eq!(entry_pin_reports(&promoted)[0].state, PinState::Pinned);
    // Re-pinning an unchanged source is a no-op; an unknown language is refused.
    let again = reg.repin_adapters("live", &["text".to_string()]).unwrap();
    assert!(!again[0].changed);
    assert!(reg.repin_adapters("live", &["rust".to_string()]).is_err());
}

#[test]
fn registry_written_before_pinning_runs_unpinned_until_pinned_explicitly() {
    let dir = test_dir("legacy");
    let script = checkout_adapter(&dir);
    let data = dir.join("data");
    fs::create_dir_all(&data).unwrap();
    let legacy = serde_json::json!({
        "version": 1,
        "repos": [{ "repo_id": "live", "repo_root": null, "adapters": [spec("text", &script)] }],
    });
    fs::write(data.join("registry.json"), legacy.to_string()).unwrap();

    let reg = pinning_registry(&data);
    let entry = reg.get_entry("live").unwrap();
    assert!(entry.pins.is_empty());
    assert_eq!(
        entry.adapters,
        vec![spec("text", &script)],
        "never rewritten on start"
    );
    assert_eq!(entry_pin_reports(&entry)[0].state, PinState::Unpinned);
    let warnings = unpinned_warnings(&entry);
    assert_eq!(warnings.len(), 1);
    assert!(warnings[0].contains("repo pin"), "{warnings:?}");

    let outcomes = reg.repin_adapters("live", &[]).unwrap();
    assert_eq!(outcomes[0].previous_hash, None);
    let entry = reg.get_entry("live").unwrap();
    assert!(unpinned_warnings(&entry).is_empty());
    assert!(starts(&entry.adapters));
}

#[test]
fn added_adapters_are_pinned_and_existing_pins_survive_the_promotion() {
    let dir = test_dir("add-adapter");
    let script = checkout_adapter(&dir);
    let data = dir.join("data");
    let reg = pinning_registry(&data);
    seed(&reg, vec![spec("text", &script)]);
    let before = reg.get_entry("live").unwrap().pins["text"].clone();

    let outcome = reg
        .add_adapters(
            "live",
            AddAdaptersRequest {
                adapters: vec![spec("notes", &script)],
                promote: false,
                agent_id: "ops".to_string(),
            },
        )
        .unwrap();
    let added = &outcome.adapters_added[0].1;
    assert!(
        Path::new(&added[1]).starts_with(pins_root(&data)),
        "{added:?}"
    );
    drop(reg);
    let reopened = pinning_registry(&data);
    let entry = reopened.get_entry("live").unwrap();
    assert_eq!(entry.pins["text"], before);
    assert_eq!(entry.pins["notes"].source_command, spec("notes", &script).1);
    assert!(
        entry_pin_reports(&entry)
            .iter()
            .all(|r| r.state == PinState::Pinned)
    );
}

#[test]
fn pinning_turned_off_registers_the_source_command_verbatim() {
    let dir = test_dir("no-pin");
    let script = checkout_adapter(&dir);
    let data = dir.join("data");
    let reg = RepoRegistry::open_at(&data).unwrap();
    seed(&reg, vec![spec("text", &script)]);
    let entry = reg.get_entry("live").unwrap();
    assert_eq!(entry.adapters, vec![spec("text", &script)]);
    assert!(entry.pins.is_empty());
    assert!(!pins_root(&data).exists());
}

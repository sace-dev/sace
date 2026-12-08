use super::*;
use crate::registry::RegistryConfig;
use sace_engine::{LanguageAdapter, SimClock};
use std::fs;
use std::sync::Arc;

#[test]
fn native_refresh_publishes_only_changes_and_keeps_original_source_after_reopen() {
    let scratch = sace_host::ScratchDir::new("native-source-refresh").unwrap();
    let root = scratch.path().join("sources");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("notes.txt"), "original notes\n").unwrap();
    fs::write(root.join("raw.bin"), b"\0old").unwrap();
    #[cfg(unix)]
    sace_host::link_any(Path::new("notes.txt"), &root.join("alias")).unwrap();

    let config = RegistryConfig::new(scratch.path().join("data"));
    let clock = Arc::new(SimClock::new(0));
    let registry = RepoRegistry::open(config.clone(), clock.clone()).unwrap();
    let registered = registry
        .import_repo_with_adapters(
            "native",
            &root,
            "test",
            vec![(
                sace_adapter_text::LANGUAGE.into(),
                vec![sace_adapter_text::CATCH_ALL_BUILTIN.into()],
            )],
        )
        .unwrap();
    let old = &registered.commit_id;
    let mut fork = open_store(&registered.entry, config.store_cache_cap).unwrap();
    fork.cas_ref("source-copy", None, old.clone()).unwrap();
    drop(fork);
    assert_eq!(
        registry
            .refresh_native_sources("native", "main", "test")
            .unwrap(),
        None
    );

    fs::rename(root.join("notes.txt"), root.join("renamed.txt")).unwrap();
    fs::write(root.join("raw.bin"), b"\0new").unwrap();
    #[cfg(unix)]
    {
        fs::remove_file(root.join("alias")).unwrap();
        sace_host::link_any(Path::new("renamed.txt"), &root.join("alias")).unwrap();
    }

    let new = registry
        .refresh_native_sources("native", "main", "test")
        .unwrap()
        .unwrap();
    let copy = registry
        .refresh_native_sources("native", "source-copy", "test")
        .unwrap()
        .unwrap();
    assert_ne!(copy, new);
    assert_eq!(
        registry
            .refresh_native_sources("native", "main", "test")
            .unwrap(),
        None
    );
    drop(registry);

    let registry = RepoRegistry::open(config, clock).unwrap();
    let entry = registry.get_entry("native").unwrap();
    let store = open_store(&entry, registry.config.store_cache_cap).unwrap();
    assert_eq!(store.get_ref("main").unwrap(), new);
    assert_eq!(store.get_ref("source-copy").unwrap(), copy);
    assert_eq!(store.read_source(&copy, b"raw.bin", 20).unwrap(), b"\0new");
    assert_eq!(store.read_source(old, b"raw.bin", 20).unwrap(), b"\0old");
    assert_eq!(store.read_source(&new, b"raw.bin", 20).unwrap(), b"\0new");
    assert!(store.source_record(&new, b"notes.txt").unwrap().is_none());
    assert_eq!(
        store.read_source(&new, b"renamed.txt", 20).unwrap(),
        b"original notes\n"
    );
    #[cfg(unix)]
    {
        assert_eq!(store.read_source(old, b"alias", 20).unwrap(), b"notes.txt");
        assert_eq!(
            store.read_source(&new, b"alias", 20).unwrap(),
            b"renamed.txt"
        );
    }
    let snap = store.get_commit(&new).unwrap().snapshot_id;
    assert!(
        store
            .find_container_by_path_in_snapshot(&snap, "notes.txt")
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .find_container_by_path_in_snapshot(&snap, "renamed.txt")
            .unwrap()
            .is_some()
    );
}

#[test]
fn native_refresh_retains_untouched_symbol_lineage() {
    let adapter = sace_adapter_text::TextAdapter::with_patterns([".txt"]).unwrap();
    let mut prior = adapter.parse_in_memory("notes.txt", "first").unwrap();
    let version = prior.symbols.values_mut().next().unwrap();
    version.body_commit = "body-parent".into();
    version.meta_commit = "meta-parent".into();

    let parent = Commit::new(
        vec![],
        prior.snapshot_id.clone(),
        "test",
        0,
        BTreeSet::new(),
    );
    let body_changed = adapter.parse_in_memory("notes.txt", "next").unwrap();
    let (body_commit, changed) = NativeRewrite::compare(&prior, body_changed)
        .build(&parent, "main", 1, "test", None)
        .unwrap();
    let changed = changed.symbols.values().next().unwrap();
    assert_eq!(changed.body_commit, body_commit.commit_id);
    assert_eq!(changed.meta_commit, "meta-parent");

    let mut line_only = adapter.parse_in_memory("notes.txt", "first").unwrap();
    line_only.symbols.values_mut().next().unwrap().source_line = Some(10);
    let (line_commit, changed) = NativeRewrite::compare(&prior, line_only)
        .build(&parent, "main", 1, "test", None)
        .unwrap();
    let changed = changed.symbols.values().next().unwrap();
    assert_eq!(changed.last_commit, line_commit.commit_id);
    assert_eq!(changed.body_commit, "body-parent");
    assert_eq!(changed.meta_commit, "meta-parent");
}

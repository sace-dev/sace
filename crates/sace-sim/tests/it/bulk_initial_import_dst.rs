//! Seeded checks of bulk import equivalence and recovery before registry publication.

use sace_engine::{ObjectStore, SimClock};
use sace_model::{Commit, Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion};
use sace_server::registry::{RegistryConfig, RepoRegistry};
use sace_sim::SplitMix64;
use sace_store_sqlite::SqliteStore;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;

fn seeded_snapshot(seed: u64) -> Snapshot {
    let mut rng = SplitMix64::new(seed);
    let mut container = Container::new("module", "rust", "file", "lib.rs", false);
    let mut symbols: BTreeMap<String, SymbolVersion> = BTreeMap::new();
    for index in 0..144 {
        let random = rng.next_u64();
        let id = format!("symbol_{index:03}");
        let mut symbol = SymbolVersion {
            symbol_id: id.clone(),
            alive: !random.is_multiple_of(5),
            language: "rust".into(),
            kind: "function".into(),
            display_name: format!("helper_{index}"),
            namespace: "value".into(),
            container_id: container.container_id.clone(),
            parent_id: None,
            visibility: "pub".into(),
            body: format!("fn helper_{index}() {{ marker({random}); }}"),
            doc: String::new(),
            contract: Contract::new("rust", format!("fn helper_{index}()")),
            refs: BTreeSet::from([DependencyEdge {
                to: format!("symbol_{:03}", random % 10),
                kind: if random.is_multiple_of(3) {
                    EdgeKind::Unresolved
                } else {
                    EdgeKind::Calls
                },
            }]),
            order_rank: index,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: random,
            source_line: None,
        };
        symbol.rehash();
        if index > 0 && index % 9 == 0 {
            symbol
                .version_hash
                .clone_from(&symbols["symbol_000"].version_hash);
        }
        container.members.push(id.clone());
        symbols.insert(id, symbol);
    }
    container.rehash();
    Snapshot::from_maps(
        symbols,
        BTreeMap::from([(container.container_id.clone(), container)]),
    )
}

fn assert_no_sqlite_artifacts(db: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let mut path = db.as_os_str().to_os_string();
        path.push(suffix);
        assert!(
            !Path::new(&path).exists(),
            "{} survived failed registration",
            Path::new(&path).display()
        );
    }
}

#[test]
fn bulk_initial_import_equivalence_and_rollback_dst() {
    let dir = std::env::temp_dir().join(format!("sace-bulk-dst-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    for seed in 0..12 {
        let seed_dir = dir.join(seed.to_string());
        let config = RegistryConfig::new(&seed_dir);
        let clock = Arc::new(SimClock::new(seed));
        let registry = RepoRegistry::open(config.clone(), clock.clone()).unwrap();
        let entry = registry.new_entry("seeded", None, vec![]).unwrap();
        let snapshot = seeded_snapshot(seed);
        let sid = &snapshot.snapshot_id;
        let mut legacy = SqliteStore::open_in_memory(0).unwrap();
        legacy.put_snapshot(snapshot.clone()).unwrap();
        let cid = legacy
            .put_commit(Commit::new(vec![], sid.clone(), "dst", 0, BTreeSet::new()))
            .unwrap();
        legacy.cas_ref("main", None, cid).unwrap();

        if seed % 2 == 0 {
            fs::create_dir(registry.registry_path()).unwrap();
            assert!(
                registry
                    .import_snapshot(entry.clone(), "dst", snapshot.clone())
                    .is_err()
            );
            assert!(registry.list().is_empty());
            assert_no_sqlite_artifacts(&entry.db_path);
            fs::remove_dir(registry.registry_path()).unwrap();
        }
        let imported = registry
            .import_snapshot(entry.clone(), "dst", snapshot.clone())
            .unwrap();
        drop(registry);
        let registry = RepoRegistry::open(config, clock).unwrap();
        assert_eq!(registry.list(), std::slice::from_ref(&entry));
        let bulk = SqliteStore::open(&entry.db_path, 0).unwrap();
        assert_eq!(bulk.get_ref("main").unwrap(), imported.commit_id);
        assert_eq!(
            bulk.get_snapshot(sid).unwrap(),
            legacy.get_snapshot(sid).unwrap(),
            "seed {seed}"
        );
        assert_eq!(
            bulk.search_symbols_in_snapshot(sid, "helper", 200).unwrap(),
            legacy
                .search_symbols_in_snapshot(sid, "helper", 200)
                .unwrap(),
            "seed {seed}"
        );
        for index in 0..10 {
            let target = format!("symbol_{index:03}");
            assert_eq!(
                bulk.reverse_callers_in_snapshot(sid, &target).unwrap(),
                legacy.reverse_callers_in_snapshot(sid, &target).unwrap(),
                "seed {seed}, {target}"
            );
        }
    }
    fs::remove_dir_all(dir).unwrap();
}

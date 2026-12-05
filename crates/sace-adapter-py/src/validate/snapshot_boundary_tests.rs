#![allow(clippy::unwrap_used, clippy::expect_used, reason = "unit test setup")]

use super::{
    AUXILIARY_FILES, BTreeMap, BTreeSet, FileProjection, Finding, ScratchDir,
    checker_error_with_fallback, link_host_venv, projected_configs, validation_containers,
};
use sace_model::{Container, Contract, Snapshot, SymbolMapEntry, SymbolVersion};
use std::fs;

#[test]
fn validation_overlay_scales_to_fifty_thousand_symbols() {
    use std::time::{Duration, Instant};

    let language = "python";
    let mut snapshot = Snapshot::default();
    for file in 0..5_000 {
        let container_id = format!("container_{file:04}");
        let path = format!("src/file_{file:04}.py");
        let container = Container::new(&container_id, language, "file", &path, false);
        snapshot.containers.insert(container_id.clone(), container);
        for index in 0..10 {
            let symbol_id = format!("symbol_{file:04}_{index}");
            let symbol = SymbolVersion {
                symbol_id: symbol_id.clone(),
                alive: true,
                language: language.into(),
                kind: if index == 0 { "import" } else { "function" }.into(),
                display_name: symbol_id.clone(),
                namespace: "value".into(),
                container_id: container_id.clone(),
                parent_id: None,
                visibility: "public".into(),
                body: String::new(),
                doc: String::new(),
                contract: Contract::new(language, ""),
                refs: BTreeSet::new(),
                order_rank: index,
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
                source_line: None,
            };
            snapshot.symbols.insert(symbol_id, symbol);
        }
    }
    let auxiliary = vec!["pyproject.toml".into()];
    #[expect(
        clippy::disallowed_methods,
        reason = "the scale regression measures wall-clock time in the test harness"
    )]
    let start = Instant::now();
    let overlay = validation_containers(&snapshot, language, &auxiliary);
    let roots: usize = overlay
        .sources
        .iter()
        .map(|entry| entry.root_ids(|symbol| symbol.kind == "import").len())
        .sum();
    let elapsed = start.elapsed();
    eprintln!("{language} overlay: {elapsed:?}");
    assert_eq!(overlay.sources.len(), 5_000);
    assert_eq!(roots, 5_000);
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
}

#[test]
fn projected_configs_reads_text_and_newly_staged_config_containers() {
    let mut sym = SymbolVersion {
        symbol_id: "sym_pyproj".into(),
        alive: true,
        language: "text".into(),
        kind: "document".into(),
        display_name: "pyproject.toml".into(),
        namespace: "file".into(),
        container_id: "ctr_pyproj".into(),
        parent_id: None,
        visibility: "pub".into(),
        body: "[project]\nname = \"demo\"\n".into(),
        doc: String::new(),
        contract: Contract::new("text", ""),
        refs: BTreeSet::new(),
        order_rank: 1,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    };
    sym.rehash();
    // Deliberately leave `members` empty to simulate a newly staged container in an overlay.
    let ctr = Container::new("ctr_pyproj", "text", "document", "pyproject.toml", false);
    let snap = Snapshot::from_maps(
        BTreeMap::from([("sym_pyproj".into(), sym)]),
        BTreeMap::from([("ctr_pyproj".into(), ctr)]),
    );
    let auxiliary: Vec<String> = AUXILIARY_FILES.into_iter().map(str::to_owned).collect();
    let overlay = validation_containers(&snap, "python", &auxiliary);
    let configs = projected_configs(&snap, &overlay.configs).unwrap();
    assert_eq!(
        configs.get("pyproject.toml").map(String::as_str),
        Some("[project]\nname = \"demo\"\n")
    );
}

#[test]
fn checker_error_surfaces_unchecked_import_and_header_roots_while_ignoring_siblings() {
    let source = "from .missing import x\n\ndef sibling() -> int:\n    return 'bad'\n\ndef checked() -> int:\n    return 1\n";
    let sib_at = source.find("def sibling").unwrap();
    let chk_at = source.find("def checked").unwrap();
    let file = FileProjection {
        source: source.into(),
        map: vec![
            SymbolMapEntry {
                start_byte: 0,
                end_byte: sib_at,
                symbol_id: Some("imp_0".into()),
                line_offset: 1,
            },
            SymbolMapEntry {
                start_byte: sib_at,
                end_byte: chk_at,
                symbol_id: Some("sibling".into()),
                line_offset: 1,
            },
            SymbolMapEntry {
                start_byte: chk_at,
                end_byte: source.len(),
                symbol_id: Some("checked".into()),
                line_offset: 1,
            },
        ],
        checked: Some("checked".into()),
        roots: BTreeSet::from(["imp_0".into()]),
    };
    let scoped = BTreeSet::from(["checked"]);
    let import_err = checker_error_with_fallback(
        &file,
        Finding {
            path: "mod.py".into(),
            line: 1,
            column: 5,
            utf16: false,
            message: "unresolved import".into(),
        },
        &scoped,
        false,
        "checked",
    )
    .expect("unchecked import root error must surface");
    assert_eq!(import_err.symbol_id, "checked");
    assert!(import_err.message.starts_with("module import: "));

    // Unchecked sibling declaration stays ignored.
    assert!(
        checker_error_with_fallback(
            &file,
            Finding {
                path: "mod.py".into(),
                line: 4,
                column: 11,
                utf16: false,
                message: "invalid return".into(),
            },
            &scoped,
            false,
            "checked",
        )
        .is_none()
    );
}

#[test]
fn link_host_venv_exposes_host_venv_without_copying_disk_sources() {
    let repo = ScratchDir::new("sace-py-venv-repo").unwrap();
    fs::create_dir_all(repo.path().join(".venv/lib")).unwrap();
    fs::write(repo.path().join(".venv/pyvenv.cfg"), "home = /usr/bin\n").unwrap();
    fs::write(repo.path().join("untracked_broken.py"), "def bad(:").unwrap();

    let scratch = ScratchDir::new("sace-py-venv-scratch").unwrap();
    link_host_venv(
        Some(repo.path()),
        &scratch,
        &BTreeMap::new(),
        &BTreeMap::new(),
    );
    assert!(scratch.path().join(".venv/pyvenv.cfg").is_file());
    assert!(!scratch.path().join("untracked_broken.py").exists());
}

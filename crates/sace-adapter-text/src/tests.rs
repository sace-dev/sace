//! Adapter-level unit tests: pattern parsing and glob matching, binary / non-UTF-8 / size
//! rejection, import -> ids, byte-exact projection round trips, validation, `parse_symbol` and
//! polyglot routing.

use super::*;
use sace_engine::RouterAdapter;
use std::fs;
use std::path::PathBuf;

/// A fresh temp directory holding `files` (`(relative path, bytes)`).
fn fixture(name: &str, files: &[(&str, &[u8])]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace-text-unit-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    for (rel, bytes) in files {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }
    dir
}

fn container_of<'a>(snap: &'a Snapshot, path: &str) -> &'a Container {
    snap.containers
        .values()
        .find(|c| c.path_meta == path)
        .unwrap_or_else(|| panic!("no container for `{path}`"))
}

fn projected(adapter: &TextAdapter, snap: &Snapshot, path: &str) -> ProjectedContainer {
    let cid = container_of(snap, path).container_id.clone();
    adapter.project_container(snap, &cid).unwrap()
}

/// `snap` with `sv` inserted / replaced and listed as a member of its container.
fn with_symbol(snap: &Snapshot, sv: SymbolVersion) -> Snapshot {
    let mut out = snap.clone();
    let ctr = out.containers.get_mut(&sv.container_id).unwrap();
    if !ctr.members.contains(&sv.symbol_id) {
        ctr.members.push(sv.symbol_id.clone());
    }
    out.symbols.insert(sv.symbol_id.clone(), sv);
    out
}

fn edited(sv: &SymbolVersion, body: &str) -> SymbolVersion {
    let mut next = sv.clone();
    next.body = body.to_string();
    next.rehash();
    next
}

const NOTES: &[u8] =
    "\u{feff}Release notes \u{2014} caf\u{e9}\r\n\r\n- line two\r\nno final newline".as_bytes();

const CSV: &[u8] = b"id,name\n1,alpha\n2,beta\n";
const FLOW: &[u8] = b"  \n\nstep one\nstep two\n";
const NIX: &[u8] = b"{ pkgs ? import <nixpkgs> {} }:\npkgs.mkShell { }\n";

fn standard_fixture(name: &str) -> PathBuf {
    fixture(
        name,
        &[
            ("notes.txt", NOTES),
            ("data/table.csv", CSV),
            ("deploy/flow.txt", FLOW),
            ("shell.nix", NIX),
            ("installer/setup.NSI", b"Name \"x\"\n"),
            ("empty.txt", b""),
            ("binary.txt", b"PNG\x00\x01\x02 header\n"),
            ("latin1.txt", b"caf\xe9\n"),
            ("src/main.rs", b"fn main() {}\n"),
            ("Cargo.toml", b"[package]\n"),
            ("node_modules/pkg/readme.txt", b"vendored\n"),
            ("target/debug/out.txt", b"build output\n"),
        ],
    )
}

#[test]
fn pattern_parse_kinds_and_rejections() {
    assert_eq!(
        Pattern::parse(".TXT").unwrap(),
        Pattern::Extension(".txt".into())
    );
    assert_eq!(
        Pattern::parse(" flow.txt ").unwrap(),
        Pattern::FileName("flow.txt".into())
    );
    assert_eq!(
        Pattern::parse("./templates/*.txt").unwrap(),
        Pattern::Glob("templates/*.txt".into())
    );
    assert_eq!(
        Pattern::parse("*.tmpl").unwrap(),
        Pattern::Glob("*.tmpl".into())
    );
    for bad in [
        "",
        "  ",
        "/etc/*.conf",
        "../x.txt",
        "a/../b.txt",
        "a\\b.txt",
        "nul\0.txt",
        ".",
        "docs/",
    ] {
        assert!(
            Pattern::parse(bad).is_err(),
            "`{}` must be rejected",
            bad.escape_default()
        );
    }
}

#[test]
fn pattern_matching_extension_filename_glob() {
    let ext = Pattern::parse(".gotmpl").unwrap();
    assert!(ext.matches("charts/values.gotmpl"));
    assert!(ext.matches("X.GOTMPL"));
    assert!(!ext.matches("values.gotmpl.bak"));
    let name = Pattern::parse("flow.txt").unwrap();
    assert!(name.matches("flow.txt"));
    assert!(name.matches("a/b/flow.txt"));
    assert!(!name.matches("a/b/workflow.txt"));
    assert!(!name.matches("Flow.txt"));
    let base_glob = Pattern::parse("flow-?.txt").unwrap();
    assert!(base_glob.matches("deep/dir/flow-1.txt"));
    assert!(!base_glob.matches("flow-12.txt"));
    let anchored = Pattern::parse("templates/*.txt").unwrap();
    assert!(anchored.matches("templates/a.txt"));
    assert!(anchored.matches("./templates/a.txt"));
    assert!(!anchored.matches("templates/sub/a.txt"));
    assert!(!anchored.matches("other/templates/a.txt"));
    let anywhere = Pattern::parse("**/ci/*.pipeline").unwrap();
    assert!(anywhere.matches("ci/build.pipeline"));
    assert!(anywhere.matches("a/b/ci/build.pipeline"));
    assert!(!anywhere.matches("a/bci/build.pipeline"));
    let tree = Pattern::parse("docs/**").unwrap();
    assert!(tree.matches("docs/a"));
    assert!(tree.matches("docs/a/b/c.txt"));
    assert!(!tree.matches("docsx/a"));
    assert_eq!(anywhere.to_string(), "**/ci/*.pipeline");
}

#[test]
fn catch_all_imports_unadapted_text_and_skips_unsafe_paths() {
    let pattern = Pattern::parse("**").unwrap();
    assert!(pattern.matches("Cargo.lock"));
    assert!(pattern.matches("./specs/logic.tla"));
    let adapter = TextAdapter::from_builtin_command(CATCH_ALL_BUILTIN, &[])
        .unwrap()
        .unwrap();
    assert!(!adapter.matches("../outside"));
    assert!(adapter.matches("target/out"));

    let oversized = vec![b'x'; usize::try_from(TextAdapter::MAX_FILE_BYTES).unwrap() + 1];
    let root = fixture(
        "catch-all",
        &[
            ("Cargo.lock", b"# lock\r\n"),
            ("specs/logic.tla", NOTES),
            ("hw/design.bsv", b"package A; endpackage"),
            ("src/lib.rs", b"fn main() {}\n"),
            ("assets/binary", b"data\0"),
            ("assets/latin1", b"caf\xe9"),
            ("assets/large", &oversized),
            ("target/out", b"generated"),
            (".git", b"gitdir: elsewhere\n"),
        ],
    );
    let repo = root.to_str().unwrap();
    let snapshot = adapter.import_repo(repo).unwrap();
    assert_eq!(snapshot.containers.len(), 5);
    for path in [
        "Cargo.lock",
        "specs/logic.tla",
        "hw/design.bsv",
        "src/lib.rs",
        "target/out",
    ] {
        assert_eq!(
            projected(&adapter, &snapshot, path).files[path].as_bytes(),
            fs::read(root.join(path)).unwrap()
        );
    }
    let excluded = [".git", "assets/binary", "assets/latin1", "assets/large"].map(str::to_owned);
    assert!(
        adapter
            .import_files(repo, &excluded)
            .unwrap()
            .containers
            .is_empty()
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn glob_match_edge_cases() {
    assert!(glob_match("*", "abc"));
    assert!(!glob_match("*", "a/b"));
    assert!(glob_match("**", "a/b"));
    assert!(glob_match("a/**/b", "a/b"));
    assert!(glob_match("a/**/b", "a/x/y/b"));
    assert!(!glob_match("a/**/b", "a/xb"));
    // A `*` right after `**/` is the next segment's wildcard, not part of the globstar.
    assert!(glob_match("**/*.ps1", "scripts/deploy.ps1"));
    assert!(glob_match("**/*.ps1", "deploy.ps1"));
    assert!(glob_match(
        "frontend/**/*.test.ts",
        "frontend/libs/ui/a.test.ts"
    ));
    assert!(!glob_match("**/*.ps1", "scripts/deploy.psm1"));
    assert!(glob_match("a*b*c", "aXXbYYc"));
    assert!(!glob_match("a*b*c", "aXXbYY"));
    assert!(glob_match("", ""));
    assert!(!glob_match("", "a"));
    assert!(glob_match("caf\u{e9}?.txt", "caf\u{e9}s.txt"));
    // Hostile pattern: linear-time DP, no exponential backtracking.
    let long = "a".repeat(10_000);
    assert!(!glob_match(&"*a".repeat(200), &format!("{long}b")));
    assert!(glob_match(&"*a".repeat(200), &long));
}

#[test]
fn catch_all_respects_gitignore_and_keeps_tracked_files() {
    let root = fixture(
        "gitignore",
        &[
            (".gitignore", b"*.cache\n"),
            ("untracked.cache", b"generated"),
            ("tracked.cache", b"checked in"),
            ("src/logic.tla", b"---- MODULE logic ----"),
        ],
    );
    for args in [&["init", "-q"][..], &["add", "-f", "tracked.cache"][..]] {
        assert!(
            sace_host::command("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }
    let adapter = TextAdapter::with_patterns(["**"]).unwrap();
    let paths = adapter.discover(&root).unwrap();
    assert_eq!(paths, [".gitignore", "src/logic.tla", "tracked.cache"]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn default_patterns_select_text_files_only() {
    let a = TextAdapter::new();
    for yes in [
        "notes.txt",
        "deploy/flow.txt",
        "x.TXT",
        "default.nix",
        "installer.nsi",
        "include.nsh",
        "setup.cfg",
        "php.ini",
        "nginx.conf",
        "data.csv",
        "data.tsv",
        "chart/values.gotmpl",
        "page.tmpl",
        "app.properties",
    ] {
        assert!(a.matches(yes), "`{yes}` must be selected");
        assert_eq!(a.language_for_path(yes).as_deref(), Some(LANGUAGE));
    }
    for no in [
        "main.rs",
        "Cargo.toml",
        "README.md",
        "package.json",
        "index.html",
        "styles.css",
        "Dockerfile",
        "schema.sql",
        "txt",
    ] {
        assert!(!a.matches(no), "`{no}` must not be selected");
        assert_eq!(a.language_for_path(no), None);
    }
}

#[test]
fn custom_spec_replaces_or_appends() {
    let replaced = TextAdapter::from_spec("flow.txt, *.pipeline templates/**").unwrap();
    assert_eq!(replaced.patterns().len(), 3);
    assert!(replaced.matches("a/flow.txt"));
    assert!(replaced.matches("x.pipeline"));
    assert!(replaced.matches("templates/a/b.html.in"));
    assert!(!replaced.matches("notes.txt"));

    let appended = TextAdapter::from_spec("+.foo").unwrap();
    assert!(appended.matches("notes.txt"));
    assert!(appended.matches("bar.foo"));
    assert_eq!(appended.patterns().len(), DEFAULT_PATTERNS.len() + 1);

    assert_eq!(TextAdapter::from_spec("  ").unwrap(), TextAdapter::new());
    assert_eq!(TextAdapter::from_spec("+").unwrap(), TextAdapter::new());
    assert!(TextAdapter::from_spec(".txt,../escape.txt").is_err());
    assert!(TextAdapter::with_patterns(Vec::<String>::new()).is_err());
    let dedup = TextAdapter::with_patterns([".txt", ".TXT", ".txt"]).unwrap();
    assert_eq!(dedup.patterns(), [Pattern::Extension(".txt".into())]);
}

#[test]
fn check_bytes_rejects_binary_non_utf8_and_oversize() {
    let a = TextAdapter::new();
    assert_eq!(a.check_bytes(NOTES), Ok(()));
    assert_eq!(a.check_bytes(b""), Ok(()));
    assert_eq!(a.check_bytes(b"ab\x00cd"), Err(Rejection::Binary(2)));
    assert_eq!(a.check_bytes(b"caf\xe9"), Err(Rejection::NotUtf8(3)));
    let small = TextAdapter::new().with_max_file_bytes(4);
    assert_eq!(small.max_file_bytes(), 4);
    assert_eq!(small.check_bytes(b"1234"), Ok(()));
    assert_eq!(small.check_bytes(b"12345"), Err(Rejection::TooLarge));
    assert_eq!(a.decode(NOTES.to_vec()).unwrap().as_bytes(), NOTES);
    assert_eq!(a.decode(vec![0xff]), Err(Rejection::NotUtf8(0)));
    assert_eq!(TextAdapter::MAX_FILE_BYTES, 8 * 1024 * 1024);
}

#[test]
fn import_selects_skips_and_round_trips_byte_exact() {
    let dir = standard_fixture("import");
    let a = TextAdapter::new();
    let snap = a.import_repo(&dir.to_string_lossy()).unwrap();
    let paths: BTreeSet<&str> = snap
        .containers
        .values()
        .map(|c| c.path_meta.as_str())
        .collect();
    assert_eq!(
        paths,
        BTreeSet::from([
            "data/table.csv",
            "deploy/flow.txt",
            "empty.txt",
            "installer/setup.NSI",
            "notes.txt",
            "shell.nix",
            "target/debug/out.txt",
        ]),
        "binary, non-UTF-8, non-selected and package files must be skipped"
    );
    assert!(!snap.snapshot_id.is_empty());
    for (path, bytes) in [
        ("notes.txt", NOTES),
        ("data/table.csv", CSV),
        ("deploy/flow.txt", FLOW),
        ("shell.nix", NIX),
        ("empty.txt", b"".as_slice()),
    ] {
        let p = projected(&a, &snap, path);
        assert_eq!(
            p.files[path].as_bytes(),
            bytes,
            "`{path}` must round-trip byte for byte"
        );
        let map = &p.maps[path];
        if bytes.is_empty() {
            assert!(map.is_empty());
            assert!(container_of(&snap, path).members.is_empty());
        } else {
            assert_eq!(map.len(), 1);
            assert_eq!((map[0].start_byte, map[0].end_byte), (0, bytes.len()));
            assert_eq!(map[0].line_offset, 1);
        }
    }
    let path_hash = sace_model::sha256_hex(b"notes.txt");
    let notes = &snap.symbols[&format!("sym_txt_{path_hash}")];
    assert_eq!(notes.container_id, format!("ctr_txt_{path_hash}"));
    assert_eq!(
        notes.container_id,
        container_of(&snap, "notes.txt").container_id
    );
    assert_eq!(notes.kind, DOCUMENT_KIND);
    assert_eq!(notes.display_name, DOCUMENT_NAME);
    assert_eq!(notes.namespace, NAMESPACE);
    assert_eq!(notes.language, LANGUAGE);
    assert_eq!(notes.source_line, Some(1));
    assert_eq!(notes.contract, TextAdapter::contract());
    assert_eq!(notes.doc, "Release notes \u{2014} caf\u{e9}");
    assert_eq!(
        notes.body_hash,
        SymbolVersion::compute_body_hash(LANGUAGE, &notes.body)
    );
    assert!(notes.refs.is_empty());
    let flow = container_of(&snap, "deploy/flow.txt");
    assert_eq!(snap.symbols[&flow.members[0]].doc, "step one");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn import_skips_files_over_the_cap() {
    let dir = fixture(
        "cap",
        &[("small.txt", b"ok\n"), ("big.txt", b"0123456789\n")],
    );
    let a = TextAdapter::new().with_max_file_bytes(5);
    let snap = a.import_repo(&dir.to_string_lossy()).unwrap();
    let paths: Vec<&str> = snap
        .containers
        .values()
        .map(|c| c.path_meta.as_str())
        .collect();
    assert_eq!(paths, ["small.txt"]);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn import_files_matches_full_import_ids() {
    let dir = standard_fixture("partial");
    let a = TextAdapter::new();
    let root = dir.to_string_lossy().to_string();
    let full = a.import_repo(&root).unwrap();
    let partial = a
        .import_files(
            &root,
            &[
                "deploy/flow.txt".into(),
                "./notes.txt".into(),
                "src/main.rs".into(),
                "missing.txt".into(),
                "binary.txt".into(),
            ],
        )
        .unwrap();
    assert_eq!(partial.containers.len(), 2);
    for (sid, sv) in &partial.symbols {
        assert_eq!(
            full.symbols.get(sid),
            Some(sv),
            "`{sid}` must match the full import"
        );
    }
    for (cid, c) in &partial.containers {
        assert_eq!(full.containers.get(cid), Some(c));
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn colliding_slugs_get_distinct_ids() {
    let dir = fixture("slug", &[("a-b.txt", b"one\n"), ("a_b.txt", b"two\n")]);
    let snap = TextAdapter::new()
        .import_repo(&dir.to_string_lossy())
        .unwrap();
    assert_eq!(snap.containers.len(), 2);
    assert_eq!(snap.symbols.len(), 2);
    for path in ["a-b.txt", "a_b.txt"] {
        let partial = TextAdapter::new()
            .import_files(&dir.to_string_lossy(), &[path.into()])
            .unwrap();
        assert_eq!(container_of(&snap, path), container_of(&partial, path));
    }
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn custom_glob_import() {
    let dir = fixture(
        "glob",
        &[
            ("ci/build.pipeline", b"stage build\n"),
            ("deep/ci/test.pipeline", b"stage test\n"),
            ("notes.txt", b"not selected\n"),
        ],
    );
    let a = TextAdapter::from_spec("**/ci/*.pipeline").unwrap();
    let snap = a.import_repo(&dir.to_string_lossy()).unwrap();
    let paths: BTreeSet<&str> = snap
        .containers
        .values()
        .map(|c| c.path_meta.as_str())
        .collect();
    assert_eq!(
        paths,
        BTreeSet::from(["ci/build.pipeline", "deep/ci/test.pipeline"])
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn validate_accepts_edits_and_rejects_bad_bodies() {
    let dir = standard_fixture("validate");
    let a = TextAdapter::new();
    let snap = a.import_repo(&dir.to_string_lossy()).unwrap();
    let sv = snap.symbols[&container_of(&snap, "notes.txt").members[0]].clone();
    let check = BTreeSet::from([sv.symbol_id.clone()]);
    assert_eq!(a.validate_scoped(&snap, &check), Ok(()));

    let ok = with_symbol(
        &snap,
        edited(&sv, "anything at all {{ .Values }} \u{1f600}\n"),
    );
    assert_eq!(a.validate_scoped(&ok, &check), Ok(()));

    let binary = with_symbol(&snap, edited(&sv, "line one\nline two\0\n"));
    let diags = a.validate_scoped(&binary, &check).unwrap_err();
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0].symbol_id, sv.symbol_id);
    assert_eq!(diags[0].line, 2);
    assert!(diags[0].message.contains("NUL"), "{}", diags[0].message);

    let empty = with_symbol(&snap, edited(&sv, ""));
    let diags = a.validate_scoped(&empty, &check).unwrap_err();
    assert!(
        diags[0].message.contains("empty body"),
        "{}",
        diags[0].message
    );

    let small = TextAdapter::new().with_max_file_bytes(8);
    let big = with_symbol(&snap, edited(&sv, "123456789\n"));
    let diags = small.validate_scoped(&big, &check).unwrap_err();
    assert!(diags[0].message.contains("cap"), "{}", diags[0].message);

    // A deleted (tombstoned) symbol is not validated.
    let mut dead = edited(&sv, "");
    dead.alive = false;
    assert_eq!(a.validate_scoped(&with_symbol(&snap, dead), &check), Ok(()));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn validate_rejects_second_symbol_and_unselected_path() {
    let dir = standard_fixture("structure");
    let a = TextAdapter::new();
    let snap = a.import_repo(&dir.to_string_lossy()).unwrap();
    let first = snap.symbols[&container_of(&snap, "notes.txt").members[0]].clone();
    let mut second = first.clone();
    second.symbol_id = "sym_txt_notes_txt_extra".into();
    second.order_rank = 2048;
    second.body = "appended\n".into();
    second.rehash();
    let two = with_symbol(&snap, second.clone());
    let diags = a
        .validate_scoped(&two, &BTreeSet::from([second.symbol_id.clone()]))
        .unwrap_err();
    assert_eq!(diags.len(), 1);
    assert_eq!(diags[0].symbol_id, second.symbol_id);
    assert!(
        diags[0].message.contains("exactly one symbol"),
        "{}",
        diags[0].message
    );

    let mut moved = snap.clone();
    moved
        .containers
        .get_mut(&first.container_id)
        .unwrap()
        .path_meta = "notes.rs".into();
    let diags = a
        .validate_scoped(&moved, &BTreeSet::from([first.symbol_id.clone()]))
        .unwrap_err();
    assert!(
        diags[0]
            .message
            .contains("not a file the text adapter imports")
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn validate_ignores_other_languages() {
    let a = TextAdapter::new();
    let (ctr, syms) = TextAdapter::build_file("x.txt", "x\0\n", "x_txt");
    let mut sv = syms[0].clone();
    sv.language = "rust".into();
    let mut snap = Snapshot::default();
    snap.containers.insert(ctr.container_id.clone(), ctr);
    snap.symbols.insert(sv.symbol_id.clone(), sv.clone());
    assert_eq!(
        a.validate_scoped(&snap, &BTreeSet::from([sv.symbol_id])),
        Ok(())
    );
}

#[test]
fn analyze_reports_constant_contract_and_first_line_doc() {
    let a = TextAdapter::new();
    let (ctr, syms) = TextAdapter::build_file("t.tmpl", "hello\n", "t_tmpl");
    let mut snap = Snapshot::default();
    snap.containers.insert(ctr.container_id.clone(), ctr);
    let body = format!("\n   {}   \nrest\n", "x".repeat(DOC_MAX_CHARS + 50));
    let next = edited(&syms[0], &body);
    let analysis = a.analyze_symbol_with_doc(&snap, &next).unwrap();
    assert!(analysis.refs.is_empty());
    assert_eq!(analysis.contract, TextAdapter::contract());
    assert_eq!(analysis.doc, Some("x".repeat(DOC_MAX_CHARS)));
    let (refs, contract) = a.analyze_symbol(&snap, &next).unwrap();
    assert!(refs.is_empty());
    assert_eq!(
        a.classify_compat(&syms[0].contract, &contract),
        CompatClass::Identical
    );
    assert!(a.impacted(&snap, &next.symbol_id).is_empty());
    assert!(a.compute_derived_writes(&snap, &BTreeMap::new()).is_empty());
    assert_eq!(a.soundness_mode(), SoundnessMode::StaticSound);
    assert_eq!(a.language(), LANGUAGE);
}

#[test]
fn parse_symbol_whole_document() {
    let a = TextAdapter::new();
    let p = a.parse_symbol("# heading\nkey = value\n").unwrap();
    assert!(p.ok);
    assert_eq!(p.kind.as_deref(), Some(DOCUMENT_KIND));
    assert_eq!(p.display_name.as_deref(), Some(DOCUMENT_NAME));
    assert_eq!(p.namespace.as_deref(), Some(NAMESPACE));
    assert_eq!(p.visibility.as_deref(), Some("public"));
    assert_eq!(p.contract, Some(TextAdapter::contract()));
    assert_eq!(p.doc.as_deref(), Some("# heading"));

    let empty = a.parse_symbol("").unwrap();
    assert!(!empty.ok);
    assert_eq!(empty.syntax_error.map(|e| e.line), Some(1));

    let binary = a.parse_symbol("a\nb\nc\0").unwrap();
    assert!(!binary.ok);
    assert_eq!(binary.syntax_error.map(|e| e.line), Some(3));
}

#[test]
fn created_symbol_matches_reimport() {
    // What `create_symbol` builds from `parse_symbol` equals what a re-import of the exported
    // file extracts (so export -> import is a fixed point for new text files).
    let a = TextAdapter::new();
    let body = "new template {{ .Name }}\n";
    let p = a.parse_symbol(body).unwrap();
    let dir = fixture("create", &[("tpl/new.tmpl", body.as_bytes())]);
    let snap = a
        .import_files(&dir.to_string_lossy(), &["tpl/new.tmpl".into()])
        .unwrap();
    let sv = &snap.symbols[&container_of(&snap, "tpl/new.tmpl").members[0]];
    assert_eq!(p.kind.as_deref(), Some(sv.kind.as_str()));
    assert_eq!(p.display_name.as_deref(), Some(sv.display_name.as_str()));
    assert_eq!(p.namespace.as_deref(), Some(sv.namespace.as_str()));
    assert_eq!(p.contract.as_ref(), Some(&sv.contract));
    assert_eq!(p.doc.as_deref(), Some(sv.doc.as_str()));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn project_missing_container_errors() {
    let a = TextAdapter::new();
    assert!(
        a.project_container(&Snapshot::default(), &"ctr_txt_nope".to_string())
            .is_err()
    );
}

#[test]
fn router_routes_extensions_names_and_globs_to_text() {
    let a = TextAdapter::from_spec("+flow.pipeline,**/ci/*.job").unwrap();
    let router = RouterAdapter::new().with(LANGUAGE, Box::new(a));
    for path in [
        "notes.txt",
        "deploy/flow.pipeline",
        "a/ci/build.job",
        "x.gotmpl",
    ] {
        assert_eq!(
            router.language_for_path(path).as_deref(),
            Some(LANGUAGE),
            "{path}"
        );
    }
    assert_eq!(router.language_for_path("src/lib.rs"), None);
    assert_eq!(router.language_for_path("README"), None);
}

#[test]
fn builtin_command_selects_env_defaults_or_an_explicit_pattern_list() {
    // A bare `builtin` is the env / default configuration (no SACE_TEXT_EXTENSIONS in tests).
    if std::env::var_os(PATTERNS_ENV).is_none() {
        let a = TextAdapter::from_builtin_command(BUILTIN, &[])
            .unwrap()
            .unwrap();
        assert_eq!(a, TextAdapter::new());
    }
    // `builtin:.lean,.qnt,flake.nix` as the CLI splits it: exactly those patterns.
    let args = vec![".qnt".to_string(), "flake.nix".to_string()];
    let a = TextAdapter::from_builtin_command("builtin:.lean", &args)
        .unwrap()
        .unwrap();
    assert!(a.matches("proofs/SACE/Commit.lean"));
    assert!(a.matches("models/commit.qnt"));
    assert!(a.matches("flake.nix"));
    assert!(
        !a.matches("notes.txt"),
        "the explicit list replaces the defaults"
    );
    // `+` appends to the defaults.
    let a = TextAdapter::from_builtin_command("builtin:+.lean", &[])
        .unwrap()
        .unwrap();
    assert!(a.matches("notes.txt") && a.matches("A.lean"));
    // Sidecar commands are not this built-in.
    assert!(TextAdapter::from_builtin_command("python3", &[]).is_none());
    assert!(TextAdapter::from_builtin_command("builtinx", &[]).is_none());
    // Malformed routes fail loudly instead of silently selecting the defaults.
    for (program, args) in [
        ("builtin", vec![".lean".to_string()]),
        ("builtin:", vec![]),
        ("builtin:+", vec![]),
        ("builtin:/abs/*.txt", vec![]),
    ] {
        assert!(
            TextAdapter::from_builtin_command(program, &args)
                .unwrap()
                .is_err(),
            "{program} {args:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn import_deduplicates_case_aliases() {
    let dir = fixture("case-aliases", &[("Notes.txt", b"one physical file")]);
    let alias = dir.join("notes.txt");
    if !alias.exists() {
        fs::hard_link(dir.join("Notes.txt"), &alias).unwrap();
    }
    let paths = ["notes.txt".into(), "Notes.txt".into()];
    let result = TextAdapter::new().import_files(dir.to_str().unwrap(), &paths);
    let _ = fs::remove_dir_all(dir);

    let snapshot = result.unwrap();
    assert_eq!(snapshot.containers.len(), 1);
    assert_eq!(container_of(&snapshot, "Notes.txt").path_meta, "Notes.txt");
}

#[test]
fn partition_utf8_paths_keeps_valid_neighbors() {
    let listing = sace_host::GitListing::parse(b"ok.txt\0bad\xffname.txt\0also_ok.txt\0");
    assert_eq!(
        listing.paths.into_iter().collect::<Vec<_>>(),
        ["also_ok.txt", "ok.txt"]
    );
    assert_eq!(listing.non_utf8, 1);
}

#[test]
fn import_preserves_distinct_case_paths() {
    let dir = fixture("distinct-case", &[("Notes.txt", b"upper")]);
    let lower = dir.join("notes.txt");
    if lower.exists() {
        let _ = fs::remove_dir_all(dir);
        return;
    }
    fs::write(lower, b"lower").unwrap();
    let result = TextAdapter::new().import_repo(dir.to_str().unwrap());
    let _ = fs::remove_dir_all(dir);

    let snapshot = result.unwrap();
    assert_eq!(snapshot.containers.len(), 2);
    for (path, expected) in [("Notes.txt", "upper"), ("notes.txt", "lower")] {
        let container = container_of(&snapshot, path);
        assert_eq!(snapshot.symbols[&container.members[0]].body, expected);
    }
}

#[test]
fn declared_latin1_fixture_is_imported_as_text() {
    let bytes = b"GLI;Poids net;caf\xe9\r\n";
    let rel = "fixtures/tickets-out-agris-fil.golden.FIL";
    let root = fixture(
        "declared-latin1",
        &[
            (
                ".sace-encodings",
                b"latin-1 fixtures/tickets-out-agris-fil.golden.FIL\nlatin-1 fixtures/binary.FIL\n",
            ),
            (rel, bytes),
            ("fixtures/binary.FIL", b"\xe9\0"),
            ("fixtures/undeclared.FIL", bytes),
        ],
    );
    let adapter = TextAdapter::from_spec("**").unwrap();
    let snap = adapter.import_repo(root.to_str().unwrap()).unwrap();
    assert_eq!(
        projected(&adapter, &snap, rel).files[rel],
        "GLI;Poids net;café\r\n"
    );
    assert!(snap.containers.values().all(|container| !matches!(
        container.path_meta.as_str(),
        "fixtures/undeclared.FIL" | "fixtures/binary.FIL"
    )));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn explicit_text_patterns_keep_the_source_encoding_policy() {
    let root = fixture(
        "explicit-source-encoding",
        &[
            (".sace-encodings", b"latin-1 legacy.txt\n"),
            ("legacy.txt", b"caf\xe9\r\n"),
        ],
    );
    for adapter in [
        TextAdapter::new(),
        TextAdapter::with_patterns([".txt"]).unwrap(),
    ] {
        let snapshot = adapter.import_repo(root.to_str().unwrap()).unwrap();
        assert_eq!(
            projected(&adapter, &snapshot, ".sace-encodings").files[".sace-encodings"],
            "latin-1 legacy.txt\n"
        );
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn validates_legacy_edits_by_encoded_bytes_and_repertoire() {
    let root = fixture(
        "legacy-source-size-validation",
        &[
            (".sace-encodings", b"latin-1 legacy.txt\n"),
            ("legacy.txt", &[0xe9; 64]),
        ],
    );
    let adapter = TextAdapter::new().with_max_file_bytes(64);
    let snap = adapter.import_repo(root.to_str().unwrap()).unwrap();
    let ctr = container_of(&snap, "legacy.txt");
    let sym = &snap.symbols[&ctr.members[0]];
    let check = BTreeSet::from([sym.symbol_id.clone()]);
    let mut scoped = snap.clone();
    scoped.containers.retain(|id, _| id == &ctr.container_id);
    scoped.symbols.retain(|id, _| id == &sym.symbol_id);
    assert_eq!(sym.body.len(), 128);
    assert!(adapter.validate_scoped(&scoped, &check).is_ok());

    let over = with_symbol(&scoped, edited(sym, &"é".repeat(65)));
    let diagnostics = adapter.validate_scoped(&over, &check).unwrap_err();
    assert!(diagnostics[0].message.contains("encodes to 65 bytes"));

    let invalid = with_symbol(&scoped, edited(sym, "é\n🚜"));
    let diagnostics = adapter.validate_scoped(&invalid, &check).unwrap_err();
    assert_eq!(diagnostics[0].line, 2);
    assert!(
        diagnostics[0]
            .message
            .contains("cannot be written in ISO-8859-1")
    );
    fs::remove_dir_all(root).unwrap();
}

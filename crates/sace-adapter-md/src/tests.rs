//! Adapter-level unit tests (partition -> symbols, ids, anchors, projection, `parse_symbol`).

use super::*;
use sace_engine::{CommitEngine, MemoryStore};

fn import(files: &[(&str, &str)]) -> Snapshot {
    let mut snap = Snapshot::default();
    for (rel, text) in files {
        let (ctr, syms) = MarkdownAdapter::build_file(rel, text, &slug::id_slug(rel));
        for sv in syms {
            snap.symbols.insert(sv.symbol_id.clone(), sv);
        }
        snap.containers.insert(ctr.container_id.clone(), ctr);
    }
    MarkdownAdapter::new().relink(&mut snap, None, None);
    snap
}

fn project(snap: &Snapshot, rel: &str) -> String {
    let cid = format!("ctr_md_{}", slug::id_slug(rel));
    MarkdownAdapter::new()
        .project_container(snap, &cid)
        .unwrap()
        .files[rel]
        .clone()
}

fn by_name<'a>(snap: &'a Snapshot, name: &str) -> &'a SymbolVersion {
    snap.symbols
        .values()
        .find(|s| s.display_name == name)
        .unwrap()
}

#[test]
fn duplicate_headings_get_github_anchors_unique_names_and_ids() {
    let text = "# Doc\n\n## Foo\n\na [second](#foo-1)\n\n## Foo\n\nb\n\n## Foo\n\nc\n";
    let snap = import(&[("x.md", text)]);
    assert_eq!(project(&snap, "x.md"), text);
    let names: Vec<(&str, &str, &str)> = members(&snap, "ctr_md_x_md")
        .iter()
        .map(|s| {
            (
                s.symbol_id.as_str(),
                s.display_name.as_str(),
                s.contract.surface.as_str(),
            )
        })
        .collect();
    assert_eq!(
        names,
        [
            ("sym_md_x_md__doc", "Doc", "h1 #doc"),
            ("sym_md_x_md__foo", "Foo", "h2 #foo"),
            ("sym_md_x_md__foo_1", "Foo#1", "h2 #foo-1"),
            ("sym_md_x_md__foo_2", "Foo#2", "h2 #foo-2"),
        ]
    );
    let first = &snap.symbols["sym_md_x_md__foo"];
    assert!(
        first
            .refs
            .iter()
            .any(|e| e.to == "sym_md_x_md__foo_1" && e.kind == EdgeKind::References)
    );
    assert_eq!(first.namespace, "x.md > Doc");

    // An engine edit of one duplicate commits (no scope collision between `Foo` / `Foo#1`).
    let (mut store, _) = MemoryStore::init_with_root(snap.clone(), "main");
    let md = MarkdownAdapter::new();
    let mut engine = CommitEngine::new(2);
    let tx = engine.begin_tx(&mut store, "a", "main").unwrap();
    let mut sv = snap.symbols["sym_md_x_md__foo_1"].clone();
    sv.body = "## Foo\n\nb, edited\n\n".into();
    sv.rehash();
    engine
        .stage_write(&store, &md, tx, sv, BTreeSet::new())
        .unwrap();
    engine.commit(&mut store, &md, tx).unwrap();
}

#[test]
fn fenced_hashes_never_split_and_odd_files_round_trip() {
    let fenced = "# Script\n\n```bash\n# install deps\nnpm ci\n## not a section\n```\n\n~~~\n# also code\n~~~\nafter\n";
    let snap = import(&[
        ("f.md", fenced),
        ("none.md", "Just prose, no headings.\nSecond line"),
        ("empty.md", ""),
        ("ws.md", " \n\n\t\n"),
        ("crlf.md", "---\r\na: b\r\n---\r\n\r\n# T\r\nx\r\n"),
    ]);
    assert_eq!(members(&snap, "ctr_md_f_md").len(), 1);
    for (rel, text) in [
        ("f.md", fenced),
        ("none.md", "Just prose, no headings.\nSecond line"),
        ("empty.md", ""),
        ("ws.md", " \n\n\t\n"),
        ("crlf.md", "---\r\na: b\r\n---\r\n\r\n# T\r\nx\r\n"),
    ] {
        assert_eq!(project(&snap, rel), text, "{rel}");
    }
    assert!(members(&snap, "ctr_md_empty_md").is_empty());
    let none = members(&snap, "ctr_md_none_md");
    assert_eq!((none.len(), none[0].kind.as_str()), (1, "preamble"));
    assert_eq!(none[0].doc, "Just prose, no headings. Second line");
    let crlf: Vec<&str> = members(&snap, "ctr_md_crlf_md")
        .iter()
        .map(|s| s.kind.as_str())
        .collect();
    assert_eq!(crlf, ["frontmatter", "section"]);
    let all: BTreeSet<SymbolId> = snap.symbols.keys().cloned().collect();
    MarkdownAdapter::new().validate_scoped(&snap, &all).unwrap();
}

#[test]
fn frontmatter_and_preamble_symbols() {
    let text = "---\ndescription: \"Laravel API rules\"\nglobs:\n  - app/**/*.php\nalwaysApply: true\n---\n\nAlways read [Routes](routes/api.php).\n\n# Frontmatter\n\nA heading named like the frontmatter symbol.\n";
    let snap = import(&[(".cursor/rules/api.mdc", text)]);
    assert_eq!(project(&snap, ".cursor/rules/api.mdc"), text);
    let kinds: Vec<(&str, &str)> = members(&snap, "ctr_md_cursor_rules_api_mdc")
        .iter()
        .map(|s| (s.kind.as_str(), s.display_name.as_str()))
        .collect();
    assert_eq!(
        kinds,
        [
            ("frontmatter", "frontmatter"),
            ("preamble", "preamble"),
            ("section", "Frontmatter")
        ]
    );
    let fm = by_name(&snap, "frontmatter");
    assert_eq!(fm.doc, "Laravel API rules (globs: app/**/*.php)");
    assert_eq!(
        fm.contract.surface,
        "frontmatter\ndescription: Laravel API rules\nglobs: app/**/*.php\nalwaysApply: true"
    );
    // No repo root: the link to a non-Markdown file outside the snapshot cannot be verified.
    let pre = by_name(&snap, "preamble");
    assert!(pre.refs.is_empty(), "{:?}", pre.refs);
    assert_eq!(pre.doc, "Always read Routes.");
}

#[test]
fn parse_symbol_accepts_exactly_one_markdown_symbol() {
    let md = MarkdownAdapter::new();
    let one = md.parse_symbol("## New `API`\n\nBody text.\n").unwrap();
    assert!(one.ok);
    assert_eq!(one.kind.as_deref(), Some("section"));
    assert_eq!(one.display_name.as_deref(), Some("New `API`"));
    assert_eq!(one.contract.unwrap().surface, "h2 #new-api");
    assert_eq!(one.doc.as_deref(), Some("Body text."));
    let two = md.parse_symbol("## A\n\n## B\n").unwrap();
    assert!(!two.ok);
    assert_eq!(two.syntax_error.unwrap().line, 3);
    assert!(!md.parse_symbol("").unwrap().ok);
    assert!(!md.parse_symbol("---\nx: y\n").unwrap().ok);
}

#[test]
fn seed_patterns_are_code_shaped_backtick_mentions() {
    let snap = import(&[(
        "s.md",
        "# S\n\nUse `CommitEngine`, `Tx::begin`, `snake_case`, `run()`, `foo`, `ab`, `cargo test`.\n```\n`InFence`\n```\n",
    )]);
    let sv = &snap.symbols["sym_md_s_md__s"];
    assert_eq!(
        MarkdownAdapter::new().analysis_seed_patterns(sv),
        ["CommitEngine", "begin", "run", "snake_case"]
    );
}

#[test]
fn ratchet_modes_parse() {
    assert_eq!(
        LinkRatchet::parse("baseline-delta"),
        Some(LinkRatchet::BaselineDelta)
    );
    assert_eq!(
        LinkRatchet::parse("Touched_Section"),
        Some(LinkRatchet::TouchedSection)
    );
    assert_eq!(LinkRatchet::parse("strict"), Some(LinkRatchet::Strict));
    assert_eq!(LinkRatchet::parse("bogus"), None);
    assert_eq!(LinkRatchet::default().as_str(), "baseline-delta");
    assert_eq!(
        MarkdownAdapter::new().soundness_mode(),
        SoundnessMode::DynamicPartial
    );
    assert_eq!(MarkdownAdapter::new().language(), "markdown");
}

#[test]
fn missing_markdown_targets_are_broken_and_baselined_at_import() {
    let snap = import(&[
        (
            "docs/a.md",
            "# A\n\n[ok](../b.md#b) [gone](./nope.md) [img](x.png) [web](https://x.y) [t](<{{url}}>)\n",
        ),
        ("b.md", "# B\n"),
    ]);
    let a = &snap.symbols["sym_md_docs_a_md__a"];
    let keys = baseline_keys(&a.refs);
    assert_eq!(keys.into_iter().collect::<Vec<_>>(), ["./nope.md"]);
    assert!(a.refs.iter().any(|e| e.to == "sym_md_b_md__b"));
}

#[test]
fn symbol_map_gives_exact_1_based_source_lines() {
    /// `(path, original text, expected (display_name, 1-based line) per member)`.
    type Case = (&'static str, &'static str, &'static [(&'static str, usize)]);

    /// `(display_name, 1-based line)` of every member, derived ONLY from the adapter's own
    /// projection symbol map (`1 + '\n' count before start_byte`), after checking that each
    /// symbol really starts on that line of the ORIGINAL file.
    fn lines_of(snap: &Snapshot, rel: &str, original: &str) -> Vec<(String, usize)> {
        let cid = format!("ctr_md_{}", slug::id_slug(rel));
        let projected = MarkdownAdapter::new()
            .project_container(snap, &cid)
            .unwrap();
        let text = &projected.files[rel];
        assert_eq!(text, original, "{rel}: lossless projection");
        let source: Vec<&str> = original.split_inclusive('\n').collect();
        projected.maps[rel]
            .iter()
            .map(|entry| {
                let sid = entry.symbol_id.as_deref().unwrap();
                let sv = &snap.symbols[sid];
                let line = text[..entry.start_byte].matches('\n').count() + 1;
                assert_eq!(entry.line_offset, 1, "{rel}: {sid}");
                assert!(
                    sv.body.starts_with(source[line - 1]),
                    "{rel}: {sid} body does not start on source line {line}"
                );
                (sv.display_name.clone(), line)
            })
            .collect()
    }

    let cases: [Case; 4] = [
        (
            "no_preamble.md",
            "# Title\n\nIntro.\n\n\n## A\n\ntext\n\n## B\n",
            &[("Title", 1), ("A", 6), ("B", 10)],
        ),
        (
            "preamble.md",
            "Lead line\n\nmore lead\n\n# H1\n\n## H2\nx\n",
            &[("preamble", 1), ("H1", 5), ("H2", 7)],
        ),
        (
            "crlf_frontmatter.md",
            "---\r\na: b\r\n---\r\n\r\nLead\r\n\r\n# T\r\nx\r\n\r\n## U\r\ny\r\n",
            &[("frontmatter", 1), ("preamble", 5), ("T", 7), ("U", 10)],
        ),
        (
            "fenced.md",
            "# Script\n\n```bash\n# not a heading\n```\n\n## Next\n",
            &[("Script", 1), ("Next", 7)],
        ),
    ];
    let files: Vec<(&str, &str)> = cases.iter().map(|(rel, text, _)| (*rel, *text)).collect();
    let snap = import(&files);
    for (rel, text, expected) in cases {
        let got = lines_of(&snap, rel, text);
        let want: Vec<(String, usize)> = expected
            .iter()
            .map(|(name, line)| ((*name).to_string(), *line))
            .collect();
        assert_eq!(got, want, "{rel}");
    }
}

#[test]
fn standalone_import_files_honours_git_excludes_like_import_repo() {
    let root = std::env::temp_dir().join(format!("sace-md-ignore-parity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for dir in ["docs", "sub", "tmp", "node_modules/pkg"] {
        std::fs::create_dir_all(root.join(dir)).unwrap();
    }
    let git = sace_host::command("git")
        .args(["init", "-q"])
        .current_dir(&root)
        .status();
    assert!(git.unwrap().success());
    let files = [
        "README.md",
        "docs/README.md",
        "docs/notes.md",
        "sub/hidden.md",
        "sub/shown.md",
        "excluded.md",
        "tmp/t.md",
        "node_modules/pkg/r.md",
    ];
    for file in files {
        std::fs::write(root.join(file), "# x\n").unwrap();
    }
    std::fs::write(
        root.join(".gitignore"),
        "docs/*.md\n!docs/README.md\ntmp/\n",
    )
    .unwrap();
    std::fs::write(root.join("sub/.gitignore"), "hidden.md\n").unwrap();
    std::fs::write(root.join(".git/info/exclude"), "excluded.md\n").unwrap();
    let repo = root.to_str().unwrap();
    let paths = |snap: &Snapshot| -> BTreeSet<String> {
        snap.containers
            .values()
            .map(|container| container.path_meta.clone())
            .collect()
    };
    let expected: BTreeSet<String> = ["README.md", "docs/README.md", "sub/shown.md"]
        .map(String::from)
        .into();
    let requested: Vec<String> = files.map(String::from).into();
    let adapter = MarkdownAdapter::new();
    assert_eq!(paths(&adapter.import_repo(repo).unwrap()), expected);
    assert_eq!(
        paths(&adapter.import_files(repo, &requested).unwrap()),
        expected
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn import_is_identical_across_worker_counts() {
    // Give each test process its own environment.
    const CHILD: &str = "SACE_IMPORT_DETERMINISM_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let mut files: Vec<_> = (0..11)
            .map(|i| {
                (
                    format!("page-{i:02}.md"),
                    "# Page\n\n[Home](start.md#start)\n".into(),
                )
            })
            .collect();
        files.push(("start.md".into(), "# Start\n".into()));
        let loaded = sace_host::Loaded {
            files,
            ..Default::default()
        };
        let mut snapshot = MarkdownAdapter::build_loaded(&loaded).unwrap();
        MarkdownAdapter::relink_with(&mut snapshot, None, Disk::Empty);
        assert_eq!(snapshot.containers.len(), 12);
        println!("snapshot: {snapshot:?}");
        return;
    }
    let run = |jobs: &str| {
        let output = sace_host::command(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::import_is_identical_across_worker_counts",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("SACE_IMPORT_JOBS", jobs)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .find(|line| line.starts_with("snapshot: "))
            .unwrap()
            .to_owned()
    };
    assert_eq!(run("1"), run("4"));
}

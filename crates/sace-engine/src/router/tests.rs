use super::*;
use crate::adapter::{CompatClass, ContainerMoveRequest, InMemoryParseError};
use sace_model::{Contract, DependencyEdge, ProjectedContainer};

/// Minimal stand-in child adapter: only its language name matters for routing.
#[derive(Debug)]
struct Named(&'static str);

impl LanguageAdapter for Named {
    fn language(&self) -> &str {
        self.0
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::DynamicPartial
    }
    fn compute_derived_writes(
        &self,
        _: &Snapshot,
        _: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }
    fn classify_compat(&self, _: &Contract, _: &Contract) -> CompatClass {
        CompatClass::Unknown
    }
    fn impacted(&self, _: &Snapshot, _: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }
    fn validate_scoped(&self, _: &Snapshot, _: &BTreeSet<SymbolId>) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
    fn advisories_scoped(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Vec<sace_model::AdapterAdvisory> {
        assert!(snapshot.symbols.values().all(|sv| sv.language == self.0));
        let mut advisories = Vec::new();
        for id in to_check {
            let symbol = &snapshot.symbols[id];
            let advisory = sace_model::AdapterAdvisory {
                code: "example/rule".into(),
                symbol_id: id.clone(),
                container_path: snapshot.containers[&symbol.container_id].path_meta.clone(),
                line: 1,
                message: "example advisory".into(),
                suggestion: None,
            };
            advisories.extend([advisory.clone(), advisory]);
        }
        advisories
    }

    fn project_container(
        &self,
        _: &Snapshot,
        _: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("unused".into())
    }
}

fn ctr_snapshot(paths: &[(&str, &str)]) -> Snapshot {
    let mut snap = Snapshot::default();
    for (i, (path, lang)) in paths.iter().enumerate() {
        let cid = format!("ctr_{i}");
        snap.containers.insert(
            cid.clone(),
            sace_model::Container::new(cid, *lang, "module", *path, false),
        );
    }
    snap
}

fn mv(from: &str, to: &str) -> ContainerMoveRequest {
    ContainerMoveRequest {
        from_path: from.into(),
        to_path: to.into(),
    }
}

#[test]
fn plan_move_containers_routes_by_language_and_fails_closed() {
    let router = RouterAdapter::new()
        .with("php", Box::new(Named("php")))
        .with("rust", Box::new(Named("rust")));
    let snap = ctr_snapshot(&[
        ("app/A.php", "php"),
        ("app/B.php", "php"),
        ("src/lib.rs", "rust"),
    ]);
    // Routed to the php child, whose default reports the capability as unsupported.
    let err = router
        .plan_move_containers(&snap, &[mv("app/A.php", "app/X/A.php")])
        .unwrap_err();
    assert!(
        err.contains("`php` does not support plan_move_containers"),
        "{err}"
    );
    let err = router
        .plan_move_containers(&snap, &[mv("app", "lib")])
        .unwrap_err();
    assert!(
        err.contains("`php` does not support"),
        "directory prefix: {err}"
    );
    let err = router
        .plan_move_containers(
            &snap,
            &[mv("app/A.php", "x/A.php"), mv("src/lib.rs", "x/lib.rs")],
        )
        .unwrap_err();
    assert!(err.contains("one language"), "{err}");
    let err = router
        .plan_move_containers(&snap, &[mv("nope/Z.php", "x/Z.php")])
        .unwrap_err();
    assert!(err.contains("no container"), "{err}");
    assert!(router.plan_move_containers(&snap, &[]).is_err());
}

#[test]
fn md_and_mdc_route_to_markdown_only_when_registered() {
    let bare = RouterAdapter::new().with("rust", Box::new(Named("rust")));
    assert_eq!(bare.language_for_path("README.md"), None);
    let router = bare.with("markdown", Box::new(Named("markdown")));
    for path in [
        "README.md",
        "docs/ARCHITECTURE.md",
        ".cursor/rules/rust.mdc",
        "a.b/notes.md",
    ] {
        assert_eq!(
            router.language_for_path(path).as_deref(),
            Some("markdown"),
            "{path}"
        );
    }
    assert_eq!(
        router.language_for_path("src/lib.rs").as_deref(),
        Some("rust")
    );
    assert_eq!(router.language_for_path("notes.markdown"), None);
}

#[test]
fn wave1_and_js_extensions_route_when_registered() {
    let router = RouterAdapter::new()
        .with("typescript", Box::new(Named("typescript")))
        .with("php", Box::new(Named("php")))
        .with("css", Box::new(Named("css")))
        .with("html", Box::new(Named("html")))
        .with("config", Box::new(Named("config")))
        .with("sql", Box::new(Named("sql")));
    for (path, expected) in [
        ("src/app.js", "typescript"),
        ("src/App.jsx", "typescript"),
        ("src/util.mjs", "typescript"),
        ("src/cjs.cjs", "typescript"),
        ("styles/main.css", "css"),
        ("styles/theme.scss", "css"),
        ("styles/base.sass", "css"),
        ("styles/vars.less", "css"),
        ("index.html", "html"),
        ("icon.svg", "html"),
        ("resources/views/home.blade.php", "html"),
        ("app/Models/User.php", "php"),
        ("Cargo.toml", "config"),
        ("package.json", "config"),
        (".github/workflows/ci.yml", "config"),
        ("Dockerfile", "config"),
        ("Makefile", "config"),
        ("migrations/001.sql", "sql"),
    ] {
        assert_eq!(
            router.language_for_path(path).as_deref(),
            Some(expected),
            "{path}"
        );
    }
    // Without `html` registered, `.blade.php` still stays unrouted (never sent to `php`).
    let php_only = RouterAdapter::new().with("php", Box::new(Named("php")));
    assert_eq!(
        php_only.language_for_path("resources/views/home.blade.php"),
        None
    );
}

/// Child that claims every path with one of `exts` (any case) and whose `import_repo`
/// returns one container + one symbol per path in `paths`, whatever their extension (a
/// deliberately greedy fallback).
#[derive(Debug)]
struct Greedy {
    lang: &'static str,
    exts: &'static [&'static str],
    paths: &'static [&'static str],
}

impl Greedy {
    fn snapshot(&self, paths: &[&str]) -> Snapshot {
        let mut snap = Snapshot::default();
        for path in paths {
            let cid = format!("ctr_{}_{path}", self.lang);
            let mut ctr = sace_model::Container::new(cid.clone(), self.lang, "file", *path, true);
            let sid = format!("sym_{}_{path}", self.lang);
            ctr.members.push(sid.clone());
            ctr.rehash();
            snap.containers.insert(cid.clone(), ctr);
            snap.symbols
                .insert(sid.clone(), symbol(&sid, self.lang, &cid));
        }
        snap
    }
}

impl LanguageAdapter for Greedy {
    fn language(&self) -> &str {
        self.lang
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::DynamicPartial
    }
    fn compute_derived_writes(
        &self,
        _: &Snapshot,
        _: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }
    fn classify_compat(&self, _: &Contract, _: &Contract) -> CompatClass {
        CompatClass::Unknown
    }
    fn impacted(&self, _: &Snapshot, _: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }
    fn validate_scoped(&self, _: &Snapshot, _: &BTreeSet<SymbolId>) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
    fn project_container(
        &self,
        _: &Snapshot,
        cid: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Ok(ProjectedContainer {
            files: BTreeMap::from([(cid.clone(), self.lang.to_string())]),
            maps: BTreeMap::new(),
        })
    }
    fn import_repo(&self, _: &str) -> Result<Snapshot, String> {
        Ok(self.snapshot(self.paths))
    }
    fn import_files(&self, _: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        let paths: Vec<&str> = rel_paths.iter().map(String::as_str).collect();
        Ok(self.snapshot(&paths))
    }
    fn language_for_path(&self, path: &str) -> Option<String> {
        let ext = path.rsplit_once('.')?.1.to_ascii_lowercase();
        self.exts
            .contains(&ext.as_str())
            .then(|| self.lang.to_string())
    }
}

fn greedy(lang: &'static str, exts: &'static [&'static str]) -> Box<dyn LanguageAdapter> {
    Box::new(Greedy {
        lang,
        exts,
        paths: &[],
    })
}

pub(super) fn symbol(sid: &str, lang: &str, cid: &str) -> SymbolVersion {
    let mut sv = SymbolVersion {
        symbol_id: sid.into(),
        alive: true,
        language: lang.into(),
        kind: "document".into(),
        display_name: sid.into(),
        namespace: "default".into(),
        container_id: cid.into(),
        parent_id: None,
        visibility: "public".into(),
        body: "x\n".into(),
        doc: String::new(),
        contract: Contract::new(lang, ""),
        refs: BTreeSet::new(),
        order_rank: 1024,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    };
    sv.rehash();
    sv
}

const TEXT_EXTS: &[&str] = &[
    "rs", "toml", "md", "sql", "txt", "nix", "lean", "json", "tf",
];

#[test]
fn concurrent_import_matches_sequential_merge_with_fallback() {
    let config = Greedy {
        lang: "config",
        exts: &["toml"],
        paths: &["Cargo.toml", "claimed.txt"],
    };
    let rust = Greedy {
        lang: "rust",
        exts: &["rs"],
        paths: &["src/lib.rs"],
    };
    let hcl = Greedy {
        lang: "zz_hcl",
        exts: &["tf"],
        paths: &[],
    };
    let text = Greedy {
        lang: "text",
        exts: &["txt"],
        paths: &[],
    };

    let expected = RouterAdapter::merge_language_snapshots(vec![
        ("config".into(), config.import_repo("/repo").unwrap()),
        ("rust".into(), rust.import_repo("/repo").unwrap()),
        ("zz_hcl".into(), hcl.snapshot(&["infra/main.tf"])),
        ("text".into(), text.snapshot(&["notes.txt"])),
    ])
    .unwrap();

    let mut router = RouterAdapter::new()
        .with("zz_hcl", Box::new(hcl))
        .with_fallback("text", Box::new(text))
        .with("rust", Box::new(rust))
        .with("config", Box::new(config));
    router.set_import_path_discovery("zz_hcl", |_| {
        Ok(Some(
            [
                "Cargo.toml",
                "claimed.txt",
                "infra/main.tf",
                "notes.txt",
                "src/lib.rs",
            ]
            .map(String::from)
            .to_vec(),
        ))
    });
    let actual = router.import_repo("/repo").unwrap();
    assert_eq!(actual, expected);
    assert_eq!(actual.snapshot_id, expected.snapshot_id);
}

#[test]
fn fallback_never_outranks_a_registered_specific_route() {
    let router = RouterAdapter::new()
        .with("rust", Box::new(Named("rust")))
        .with("config", Box::new(Named("config")))
        .with("markdown", Box::new(Named("markdown")))
        .with("sql", Box::new(Named("sql")))
        // Sorts AFTER `text`, claims `.tf` itself (no table entry): still beats the fallback.
        .with("zz_hcl", greedy("zz_hcl", &["tf"]))
        .with_fallback("text", greedy("text", TEXT_EXTS));
    for (path, expected) in [
        ("src/lib.rs", Some("rust")),
        ("Cargo.toml", Some("config")),
        ("package.json", Some("config")),
        ("Dockerfile", Some("config")),
        ("README.md", Some("markdown")),
        // A case variant of a registered language's extension never falls through to text.
        ("README.MD", None),
        ("db/001.sql", Some("sql")),
        ("infra/main.tf", Some("zz_hcl")),
        ("notes.txt", Some("text")),
        ("flake.nix", Some("text")),
        ("proofs/Commit.LEAN", Some("text")),
        ("legacy/PAYROLL.cbl", None),
        ("LICENSE", None),
    ] {
        assert_eq!(
            router.language_for_path(path).as_deref(),
            expected,
            "{path}"
        );
    }
    assert_eq!(router.fallback(), Some("text"));
    // Registration order does not matter: a specific route registered AFTER the fallback
    // still wins its extensions.
    let late = RouterAdapter::new()
        .with_fallback("text", greedy("text", TEXT_EXTS))
        .with("rust", Box::new(Named("rust")));
    assert_eq!(
        late.language_for_path("src/main.rs").as_deref(),
        Some("rust")
    );
    assert_eq!(late.language_for_path("notes.txt").as_deref(), Some("text"));
}

#[test]
fn fallback_takes_known_extensions_only_without_their_adapter_or_reservation() {
    let mut router = RouterAdapter::new()
        .with("rust", Box::new(Named("rust")))
        .with_fallback("text", greedy("text", TEXT_EXTS));
    // No config / markdown adapter: the extensions the fallback claims are its own.
    assert_eq!(
        router.language_for_path("Cargo.toml").as_deref(),
        Some("text")
    );
    assert_eq!(
        router.language_for_path("docs/a.md").as_deref(),
        Some("text")
    );
    assert_eq!(
        router.language_for_path("src/lib.rs").as_deref(),
        Some("rust")
    );
    // `markdown=builtin` lives in an overlay outside the router: reserving it keeps `.md`
    // away from the fallback in every case.
    router.reserve_language("markdown");
    assert_eq!(router.language_for_path("docs/a.md"), None);
    assert_eq!(router.language_for_path("docs/A.MD"), None);
    assert_eq!(
        router.language_for_path("Cargo.toml").as_deref(),
        Some("text")
    );
}

#[test]
fn fallback_yields_to_sidecar_routes_and_owns_unadapted_blade_templates() {
    let mut router = RouterAdapter::new()
        .with_fallback(
            "text",
            greedy("text", &["qnt", "swift", "vue", "svelte", "astro", "php"]),
        )
        .with("php", Box::new(Named("php")));
    for (extension, language) in [
        ("qnt", "quint"),
        ("swift", "swift"),
        ("vue", "vue"),
        ("svelte", "svelte"),
        ("astro", "astro"),
    ] {
        let path = format!("nested/file.{extension}");
        assert_eq!(router.language_for_path(&path).as_deref(), Some("text"));
        router.register(language, Box::new(Named(language)));
        assert_eq!(router.language_for_path(&path).as_deref(), Some(language));
    }
    let template = "views/index.blade.php";
    assert_eq!(router.language_for_path(template).as_deref(), Some("text"));
    router.register("html", Box::new(Named("html")));
    assert_eq!(router.language_for_path(template).as_deref(), Some("html"));
}

#[test]
fn advisories_partition_routes_and_deduplicate_results() {
    let router = RouterAdapter::new()
        .with("first", Box::new(Named("first")))
        .with("second", Box::new(Named("second")))
        .with("unchecked", Box::new(Named("unchecked")));
    let mut snap = ctr_snapshot(&[
        ("src/one", "first"),
        ("src/two", "second"),
        ("src/three", "unchecked"),
    ]);
    for (id, language, container) in [
        ("z", "first", "ctr_0"),
        ("a", "second", "ctr_1"),
        ("u", "unchecked", "ctr_2"),
    ] {
        snap.symbols
            .insert(id.into(), symbol(id, language, container));
    }
    let advisories = router.advisories_scoped(&snap, &BTreeSet::from(["z".into(), "a".into()]));
    assert_eq!(
        advisories
            .iter()
            .map(|item| item.symbol_id.as_str())
            .collect::<Vec<_>>(),
        ["a", "z"]
    );
}

#[test]
fn without_a_fallback_unregistered_languages_still_fail_closed() {
    let router = RouterAdapter::new().with("rust", Box::new(Named("rust")));
    assert_eq!(router.fallback(), None);
    for path in [
        "notes.txt",
        "Cargo.toml",
        "flake.nix",
        "proofs/A.lean",
        "a.tmpl",
    ] {
        assert_eq!(router.language_for_path(path), None, "{path}");
    }
    let mut snap = ctr_snapshot(&[("notes.txt", "text")]);
    let sv = symbol("sym_t", "text", "ctr_0");
    snap.symbols.insert(sv.symbol_id.clone(), sv.clone());
    let diags = router
        .validate_scoped(&snap, &BTreeSet::from(["sym_t".to_string()]))
        .unwrap_err();
    assert!(
        diags[0]
            .message
            .contains("`text` has no registered adapter"),
        "{diags:?}"
    );
    let err = router
        .project_container(&snap, &"ctr_0".to_string())
        .unwrap_err();
    assert!(
        err.contains("no language adapter registered for `text`"),
        "{err}"
    );
    assert!(router.analyze_symbol(&snap, &sv).is_err());
    assert!(router.parse_symbol_in_language("text", "x\n").is_err());

    // The same calls route once a `text` fallback is configured, while a language that
    // neither a route nor the fallback serves keeps failing closed.
    let with_text = RouterAdapter::new()
        .with("rust", Box::new(Named("rust")))
        .with_fallback("text", greedy("text", &["txt"]));
    assert!(
        with_text
            .validate_scoped(&snap, &BTreeSet::from(["sym_t".to_string()]))
            .is_ok()
    );
    let mut cobol = ctr_snapshot(&[("legacy/PAYROLL.cbl", "cobol")]);
    cobol
        .symbols
        .insert("sym_c".into(), symbol("sym_c", "cobol", "ctr_0"));
    assert!(
        with_text
            .validate_scoped(&cobol, &BTreeSet::from(["sym_c".to_string()]))
            .is_err()
    );
    assert!(
        with_text
            .project_container(&cobol, &"ctr_0".to_string())
            .is_err()
    );
    assert_eq!(with_text.language_for_path("legacy/PAYROLL.cbl"), None);
}

#[test]
fn import_gives_specific_routes_priority_over_a_greedy_fallback() {
    let mut router = RouterAdapter::new()
        .with(
            "rust",
            Box::new(Greedy {
                lang: "rust",
                exts: &[],
                paths: &["src/lib.rs"],
            }),
        )
        .with(
            "config",
            Box::new(Greedy {
                lang: "config",
                exts: &[],
                paths: &["Cargo.toml", ".env.example"],
            }),
        )
        .with_fallback(
            "text",
            Box::new(Greedy {
                lang: "text",
                exts: &["rs", "toml", "example", "md", "txt", "lean"],
                paths: &[
                    "src/lib.rs",
                    "Cargo.toml",
                    ".env.example",
                    "README.md",
                    "notes.txt",
                    "proofs/A.lean",
                    "bin/tool.exe",
                ],
            }),
        );
    router.reserve_language("markdown");
    let snap = router.import_repo("/repo").unwrap();
    let owners: BTreeMap<&str, &str> = snap
        .containers
        .values()
        .map(|c| (c.path_meta.as_str(), c.language.as_str()))
        .collect();
    assert_eq!(
        owners,
        BTreeMap::from([
            (".env.example", "config"),
            ("Cargo.toml", "config"),
            ("notes.txt", "text"),
            ("proofs/A.lean", "text"),
            ("src/lib.rs", "rust"),
        ])
    );
    // Every symbol the fallback dropped a container for is gone with it.
    assert_eq!(snap.symbols.len(), 5);
    assert!(
        snap.symbols
            .values()
            .all(|sv| snap.containers.contains_key(&sv.container_id))
    );

    // Incremental import: the same split, path by path.
    let paths: Vec<String> = [
        "src/lib.rs",
        "Cargo.toml",
        "README.md",
        "notes.txt",
        "x.exe",
    ]
    .iter()
    .map(ToString::to_string)
    .collect();
    let part = router.import_files("/repo", &paths).unwrap();
    let owners: BTreeMap<&str, &str> = part
        .containers
        .values()
        .map(|c| (c.path_meta.as_str(), c.language.as_str()))
        .collect();
    assert_eq!(
        owners,
        BTreeMap::from([
            ("Cargo.toml", "config"),
            ("notes.txt", "text"),
            ("src/lib.rs", "rust"),
        ])
    );
}

#[test]
fn path_filter_drops_refused_containers_their_symbols_and_edges_into_them() {
    let mut router = RouterAdapter::new()
        .with(
            "rust",
            Box::new(Greedy {
                lang: "rust",
                exts: &["rs"],
                paths: &["src/lib.rs", "vendor/dep.rs"],
            }),
        )
        .with_fallback(
            "text",
            Box::new(Greedy {
                lang: "text",
                exts: &["txt"],
                paths: &["notes.txt", "vendor/notes.txt"],
            }),
        );
    let unscoped = router.import_repo("/repo").unwrap();
    assert_eq!(unscoped.containers.len(), 4);
    router.set_path_filter(Arc::new(|_lang: &str, path: &str| {
        !path.starts_with("vendor/")
    }));
    let snap = router.import_repo("/repo").unwrap();
    let paths: BTreeSet<&str> = snap
        .containers
        .values()
        .map(|c| c.path_meta.as_str())
        .collect();
    assert_eq!(paths, BTreeSet::from(["notes.txt", "src/lib.rs"]));
    assert_eq!(snap.symbols.len(), 2);
    // A refused path routes nowhere: never re-imported, no container can be created there.
    assert_eq!(router.language_for_path("vendor/dep.rs"), None);
    assert_eq!(
        router.language_for_path("src/main.rs").as_deref(),
        Some("rust")
    );
    let files = router
        .import_files("/repo", &["vendor/dep.rs".into(), "src/lib.rs".into()])
        .unwrap();
    assert_eq!(files.containers.len(), 1);
}

#[test]
fn scoped_part_removes_edges_to_dropped_symbols() {
    let mut router = RouterAdapter::new();
    router.set_path_filter(Arc::new(|_: &str, path: &str| path != "b.rs"));
    let mut part = Greedy {
        lang: "rust",
        exts: &[],
        paths: &[],
    }
    .snapshot(&["a.rs", "b.rs"]);
    let target = "sym_rust_b.rs".to_string();
    for sv in part.symbols.values_mut() {
        if sv.symbol_id != target {
            sv.refs.insert(DependencyEdge {
                to: target.clone(),
                kind: EdgeKind::Calls,
            });
        }
    }
    let scoped = router.scoped_part("rust", part);
    assert_eq!(scoped.symbols.len(), 1);
    assert!(scoped.symbols.values().all(|sv| sv.refs.is_empty()));
}

/// What [`Includer::validate_scoped`] saw: non-Rust path -> (language, kind, text).
type SeenInputs = Arc<std::sync::Mutex<BTreeMap<String, (String, String, String)>>>;

/// Stand-in Rust validator: each `include:<path>` line is a compile-time input; its
/// `validate_scoped` records the non-Rust files of the view it is handed.
#[derive(Debug)]
struct Includer {
    seen: SeenInputs,
}

impl LanguageAdapter for Includer {
    fn language(&self) -> &'static str {
        "rust"
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }
    fn compute_derived_writes(
        &self,
        _: &Snapshot,
        _: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }
    fn classify_compat(&self, _: &Contract, _: &Contract) -> CompatClass {
        CompatClass::Unknown
    }
    fn impacted(&self, _: &Snapshot, _: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }
    fn validation_referenced_paths(
        &self,
        snapshot: &Snapshot,
        _: &BTreeSet<SymbolId>,
    ) -> BTreeSet<String> {
        snapshot
            .symbols
            .values()
            .filter(|sv| sv.language == "rust")
            .flat_map(|sv| sv.body.lines())
            .filter_map(|line| line.strip_prefix("include:"))
            .map(str::to_string)
            .collect()
    }
    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        _: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let mut seen = self.seen.lock().unwrap();
        for c in overlay_snapshot
            .containers
            .values()
            .filter(|c| c.language != "rust")
        {
            let text: String = overlay_snapshot
                .symbols
                .values()
                .filter(|sv| sv.container_id == c.container_id)
                .map(|sv| sv.body.as_str())
                .collect();
            seen.insert(
                c.path_meta.clone(),
                (c.language.clone(), c.kind.clone(), text),
            );
        }
        Ok(())
    }
    fn project_container(
        &self,
        _: &Snapshot,
        _: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("unused".into())
    }
}

/// Stand-in CSS adapter whose projection is NOT a plain concatenation of its rule bodies.
#[derive(Debug)]
struct Css;

impl LanguageAdapter for Css {
    fn language(&self) -> &'static str {
        "css"
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::DynamicPartial
    }
    fn compute_derived_writes(
        &self,
        _: &Snapshot,
        _: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }
    fn classify_compat(&self, _: &Contract, _: &Contract) -> CompatClass {
        CompatClass::Unknown
    }
    fn impacted(&self, _: &Snapshot, _: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }
    fn validate_scoped(&self, _: &Snapshot, _: &BTreeSet<SymbolId>) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let ctr = snapshot
            .containers
            .get(container_id)
            .ok_or_else(|| "missing container".to_string())?;
        let mut rules: Vec<&SymbolVersion> = snapshot
            .symbols
            .values()
            .filter(|sv| sv.container_id == *container_id && sv.alive)
            .collect();
        rules.sort_by_key(|sv| sv.order_rank);
        let text = rules
            .iter()
            .map(|sv| sv.body.trim_end())
            .collect::<Vec<_>>()
            .join("\n/* -- */\n");
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::new(),
        })
    }
}

#[test]
fn validate_scoped_projects_referenced_assets_through_their_own_adapter() {
    let seen = SeenInputs::default();
    let router = RouterAdapter::new()
        .with(
            "rust",
            Box::new(Includer {
                seen: Arc::clone(&seen),
            }),
        )
        .with("css", Box::new(Css));
    let mut snap = ctr_snapshot(&[
        ("src/lib.rs", "rust"),
        ("assets/style.css", "css"),
        ("assets/unused.css", "css"),
        ("assets/gone.css", "css"),
    ]);
    let mut lib = symbol("sym_lib", "rust", "ctr_0");
    lib.body =
        "include:src/../assets/style.css\ninclude:assets/gone.css\ninclude:../../outside.css\n"
            .into();
    lib.rehash();
    let mut first = symbol("sym_a", "css", "ctr_1");
    first.body = ".a {}\n".into();
    first.order_rank = 1;
    first.rehash();
    let mut second = symbol("sym_b", "css", "ctr_1");
    second.body = ".b {}\n".into();
    second.order_rank = 2;
    second.rehash();
    let unused = symbol("sym_unused", "css", "ctr_2");
    let gone = symbol("sym_gone", "css", "ctr_3").deleted();
    for sv in [lib, first, second, unused, gone] {
        snap.symbols.insert(sv.symbol_id.clone(), sv);
    }
    router
        .validate_scoped(&snap, &BTreeSet::from(["sym_lib".to_string()]))
        .unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen.get("assets/style.css"),
        Some(&(
            "text".to_string(),
            crate::adapter::VALIDATION_INPUT_KIND.to_string(),
            ".a {}\n/* -- */\n.b {}".to_string()
        )),
        "the CSS file reaches the Rust validator as its own adapter projects it: {seen:?}"
    );
    assert!(!seen.contains_key("assets/unused.css"), "{seen:?}");
    assert!(
        !seen.contains_key("assets/gone.css"),
        "a deleted file stays absent (the validator fails closed on it): {seen:?}"
    );
    assert_eq!(seen.len(), 1, "{seen:?}");
}

#[test]
fn validation_paths_never_escape_the_repo_root() {
    use crate::adapter::normalize_validation_path as norm;
    assert_eq!(
        norm("crates/x/src/../assets/a.txt").as_deref(),
        Some("crates/x/assets/a.txt")
    );
    assert_eq!(norm("./a\\b.txt").as_deref(), Some("a/b.txt"));
    assert_eq!(norm("src/../../outside.txt"), None);
    assert_eq!(norm("/etc/passwd"), None);
    assert_eq!(norm("C:/x.txt"), None);
    assert_eq!(norm(".."), None);
}

/// The router forwards every capability hook to the child owning the symbol's language (or
/// the path), so no capability is silently dropped by routing.
#[test]
fn capability_hooks_are_routed_to_the_owning_child() {
    use crate::adapter::test_support::{VocabAdapter, symbol};

    /// Parses `*.mem` in memory into one container holding `content` as one symbol.
    struct Mem;
    impl LanguageAdapter for Mem {
        fn language(&self) -> &'static str {
            "mem"
        }
        fn soundness_mode(&self) -> SoundnessMode {
            SoundnessMode::DynamicPartial
        }
        fn compute_derived_writes(
            &self,
            _: &Snapshot,
            _: &BTreeMap<SymbolId, SymbolVersion>,
        ) -> BTreeMap<SymbolId, SymbolVersion> {
            BTreeMap::new()
        }
        fn classify_compat(&self, _: &Contract, _: &Contract) -> CompatClass {
            CompatClass::Unknown
        }
        fn impacted(&self, _: &Snapshot, _: &SymbolId) -> BTreeSet<SymbolId> {
            BTreeSet::new()
        }
        fn validate_scoped(
            &self,
            _: &Snapshot,
            _: &BTreeSet<SymbolId>,
        ) -> Result<(), Vec<Diagnostic>> {
            Ok(())
        }
        fn project_container(
            &self,
            _: &Snapshot,
            _: &ContainerId,
        ) -> Result<ProjectedContainer, String> {
            Err(String::new())
        }
        fn language_for_path(&self, path: &str) -> Option<String> {
            std::path::Path::new(path)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("mem"))
                .then(|| "mem".to_string())
        }
        fn parse_in_memory(
            &self,
            path: &str,
            content: &str,
        ) -> Result<Snapshot, InMemoryParseError> {
            if content.is_empty() {
                return Err(InMemoryParseError::Failed("empty".into()));
            }
            let mut sv = symbol("", content);
            sv.language = "mem".into();
            sv.container_id = format!("ctr_{path}");
            sv.rehash();
            let mut container =
                sace_model::Container::new(sv.container_id.clone(), "mem", "file", path, false);
            container.members.push(sv.symbol_id.clone());
            container.rehash();
            Ok(Snapshot::from_maps(
                BTreeMap::from([(sv.symbol_id.clone(), sv)]),
                BTreeMap::from([(container.container_id.clone(), container)]),
            ))
        }
    }

    let router = RouterAdapter::new()
        .with("toy", Box::new(VocabAdapter::default()))
        .with("mem", Box::new(Mem));
    let public = symbol("visible", "@@check @@skip @@skip body");
    assert!(router.is_public(&public));
    assert!(router.is_test(&public));
    assert_eq!(router.skipped_test_markers(&public), 2);
    assert!(router.has_skipped_test(&public));
    assert_eq!(router.test_probe_markers(), vec!["@@check".to_string()]);
    // An unrouted language recognizes nothing.
    let mut stray = public.clone();
    stray.language = "nobody".into();
    assert!(!router.is_public(&stray));
    assert!(!router.is_test(&stray));
    assert_eq!(router.skipped_test_markers(&stray), 0);

    let parsed = router
        .parse_in_memory("a/b.mem", "x")
        .expect("routed parse");
    assert_eq!(parsed.containers.len(), 1);
    assert_eq!(parsed.symbols.len(), 1);
    let merged = RouterAdapter::merge_language_snapshots(vec![(
        "mem".into(),
        Mem.parse_in_memory("a/b.mem", "x").expect("child"),
    )])
    .expect("merge");
    assert_eq!(parsed, merged);
    assert!(matches!(
        router.parse_in_memory("a/b.mem", ""),
        Err(InMemoryParseError::Failed(e)) if e.contains("`mem` import_files failed")
    ));
    // The toy child keeps the default: the router reports it needs disk.
    let toy_router = RouterAdapter::new()
        .with("toy", Box::new(VocabAdapter::default()))
        .with_extension("toy", "toy");
    assert_eq!(
        toy_router.parse_in_memory("x.toy", "body"),
        Err(InMemoryParseError::RequiresDisk)
    );
    // A path no child owns imports nothing, exactly like `import_files`.
    let none = router.parse_in_memory("x.unknown", "body").expect("empty");
    assert!(none.containers.is_empty() && none.symbols.is_empty());
}

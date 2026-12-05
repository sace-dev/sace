use super::*;
use sace_engine::{CompatClass, MemoryStore, RouterAdapter, SoundnessMode};
use sace_model::{Contract, Diagnostic, ProjectedContainer};

/// In-process opaque passthrough adapter: one `document` symbol per file (the Day 0 shape).
/// `mangle` breaks its projection, so a promotion TO it fails the byte-exact gate.
struct Opaque {
    language: &'static str,
    mangle: bool,
}

impl LanguageAdapter for Opaque {
    fn language(&self) -> &str {
        self.language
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
        CompatClass::Identical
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
            .ok_or_else(|| format!("container `{container_id}` not found"))?;
        let mut text: String = ctr
            .members
            .iter()
            .filter_map(|m| snapshot.symbols.get(m))
            .filter(|sv| sv.alive)
            .map(|sv| sv.body.as_str())
            .collect();
        if self.mangle {
            text.push_str("\n-- mangled\n");
        }
        Ok(ProjectedContainer {
            files: BTreeMap::from([(ctr.path_meta.clone(), text)]),
            maps: BTreeMap::new(),
        })
    }
    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        let files: Vec<(String, String)> = rel_paths
            .iter()
            .map(|p| {
                fs::read_to_string(Path::new(repo_root).join(p))
                    .map(|text| (p.clone(), text))
                    .map_err(|e| e.to_string())
            })
            .collect::<Result<_, _>>()?;
        Ok(opaque_snapshot(self.language, &files))
    }
    fn link_partial_import_at(
        &self,
        _: &Snapshot,
        partial: &mut Snapshot,
        repo_root: Option<&Path>,
    ) -> Result<(), String> {
        let root = repo_root.ok_or("promotion must provide its import root")?;
        assert!(
            partial
                .containers
                .values()
                .all(|c| root.join(&c.path_meta).is_file())
        );
        Ok(())
    }
}

/// Day 0 snapshot: every `(path, body)` as one opaque `document` symbol of `language`.
pub(crate) fn opaque_snapshot(language: &str, files: &[(String, String)]) -> Snapshot {
    let mut snap = Snapshot::default();
    for (path, body) in files {
        let slug: String = path
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let cid = format!("ctr_{language}_{slug}");
        let sid = format!("sym_{language}_{slug}__document");
        let mut ctr = Container::new(cid.clone(), language, "file", path.clone(), true);
        ctr.members.push(sid.clone());
        ctr.rehash();
        let mut sv = SymbolVersion {
            symbol_id: sid.clone(),
            alive: true,
            language: language.to_string(),
            kind: "document".into(),
            display_name: path.clone(),
            namespace: path.clone(),
            container_id: cid.clone(),
            parent_id: None,
            visibility: "public".into(),
            body: body.clone(),
            doc: String::new(),
            contract: Contract::new(language, ""),
            refs: BTreeSet::new(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        sv.rehash();
        snap.containers.insert(cid, ctr);
        snap.symbols.insert(sid, sv);
    }
    snap.compute_id();
    snap
}

pub(crate) const SCHEMA: &str = "-- users and their orders\nCREATE TABLE users (\n  id INT PRIMARY KEY,\n  email TEXT NOT NULL\n);\n\nCREATE TABLE orders (\n  id INT PRIMARY KEY,\n  user_id INT REFERENCES users(id)\n);\n";

fn text_router() -> RouterAdapter {
    RouterAdapter::new().with(
        "text",
        Box::new(Opaque {
            language: "text",
            mangle: false,
        }),
    )
}

fn combined_router() -> RouterAdapter {
    text_router().with("sql", Box::new(sace_adapter_sql::SqlAdapter::new()))
}

fn sql_only() -> RouterAdapter {
    RouterAdapter::new().with("sql", Box::new(sace_adapter_sql::SqlAdapter::new()))
}

fn seeded(files: &[(&str, &str)]) -> (MemoryStore, Commit, Snapshot) {
    let files: Vec<(String, String)> = files
        .iter()
        .map(|(p, b)| ((*p).to_string(), (*b).to_string()))
        .collect();
    let snap = opaque_snapshot("text", &files);
    let mut store = MemoryStore::new();
    let snap_id = store.put_snapshot(snap.clone()).unwrap();
    let root = Commit::new(vec![], snap_id, "seed", 0, BTreeSet::new());
    let cid = store.put_commit(root.clone()).unwrap();
    store.cas_ref(PROMOTION_REF, None, cid).unwrap();
    (store, root, snap)
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir()
        .join("sace-promote-tests")
        .join(format!("{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn head(store: &MemoryStore) -> (Commit, Snapshot) {
    let commit = store
        .get_commit(&store.get_ref(PROMOTION_REF).unwrap())
        .unwrap();
    let snap = store.get_snapshot(&commit.snapshot_id).unwrap();
    (commit, snap)
}

fn sql_langs() -> BTreeSet<String> {
    BTreeSet::from(["sql".to_string()])
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the `before_write` journal hook signature of `commit_promotion`"
)]
fn no_journal(_: &Commit) -> Result<(), PromotionError> {
    Ok(())
}

#[test]
fn promotes_text_container_byte_exact_in_one_commit() {
    let (mut store, root, before) =
        seeded(&[("db/schema.sql", SCHEMA), ("notes.txt", "keep me\n")]);
    let combined = combined_router();
    let candidates = promotion_candidates(&before, &combined, &sql_langs());
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].0.path_meta, "db/schema.sql");

    let dir = scratch("ok");
    let plan = plan_promotion(head(&store), &combined, &sql_only(), &sql_langs(), &dir).unwrap();
    assert_eq!(plan.promoted.len(), 1);
    let promoted = &plan.promoted[0];
    assert_eq!(
        (
            promoted.from_language.as_str(),
            promoted.to_language.as_str()
        ),
        ("text", "sql")
    );
    assert_eq!(
        (promoted.symbols_removed, promoted.bytes),
        (1, SCHEMA.len())
    );
    assert!(plan.symbols_created() >= 2, "{plan:?}");
    // Planning writes nothing.
    assert_eq!(head(&store).0, root);

    let mut journaled = None;
    let commit = commit_promotion(
        &mut store,
        &plan,
        "promoter",
        "promote sql",
        Some(7),
        &mut |c| {
            journaled = Some(c.commit_id.clone());
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(journaled.as_deref(), Some(commit.commit_id.as_str()));
    assert_eq!(commit.parents, vec![root.commit_id.clone()]);
    assert_eq!(commit.agent_id, "promoter");
    let (now, snap) = head(&store);
    assert_eq!(now.commit_id, commit.commit_id);
    let ctr = snap
        .containers
        .values()
        .find(|c| c.path_meta == "db/schema.sql")
        .unwrap();
    assert_eq!(ctr.language, "sql");
    assert!(!snap.containers.contains_key(&promoted.old_container_id));
    let projected = combined
        .project_container(&snap, &ctr.container_id)
        .unwrap();
    assert_eq!(projected.files["db/schema.sql"], SCHEMA, "byte-exact");
    // The opaque document is tombstoned (sym_ver bumped), the untouched file is intact.
    let doc = snap
        .symbols
        .values()
        .find(|sv| sv.kind == "document" && sv.display_name == "db/schema.sql")
        .unwrap();
    assert!(!doc.alive);
    assert_eq!(doc.sym_ver, now.seq);
    let notes = snap
        .containers
        .values()
        .find(|c| c.path_meta == "notes.txt")
        .unwrap();
    assert_eq!(notes, &before.containers[&notes.container_id]);
    assert!(
        snap.symbols
            .values()
            .any(|sv| sv.alive && sv.language == "sql" && sv.display_name.contains("users"))
    );
    assert!(ref_contains(&store, PROMOTION_REF, &commit.commit_id, commit.seq).unwrap());
    assert!(!ref_contains(&store, PROMOTION_REF, "missing", commit.seq).unwrap());
    // Nothing left to promote afterwards.
    assert!(promotion_candidates(&snap, &combined, &sql_langs()).is_empty());
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn byte_mismatch_and_diagnostics_fail_closed_without_writing() {
    let (store, root, _) = seeded(&[("db/schema.sql", SCHEMA)]);
    let combined = combined_router();
    let mangler = RouterAdapter::new().with(
        "sql",
        Box::new(Opaque {
            language: "sql",
            mangle: true,
        }),
    );
    let dir = scratch("mangle");
    let err = plan_promotion(head(&store), &combined, &mangler, &sql_langs(), &dir).unwrap_err();
    let PromotionError::Failed { path, reason } = &err else {
        panic!("{err}");
    };
    assert_eq!(path, "db/schema.sql");
    assert!(reason.contains("byte-exact"), "{reason}");
    assert_eq!(err.http_status(), 422);

    let (store, _, _) = seeded(&[(
        "db/broken.sql",
        "CREATE TABLE orders (\n  id INT,\n  note TEXT DEFAULT 'unterminated\n);\n",
    )]);
    let err = plan_promotion(head(&store), &combined, &sql_only(), &sql_langs(), &dir).unwrap_err();
    let PromotionError::Failed { path, reason } = &err else {
        panic!("{err}");
    };
    assert_eq!(path, "db/broken.sql");
    assert!(reason.contains("diagnostic"), "{reason}");
    assert_eq!(head(&store).0.seq, root.seq);
    fs::remove_dir_all(&dir).unwrap();
}

/// Move `main` forward with `edit` applied to its snapshot (a concurrent commit).
fn advance(store: &mut MemoryStore, edit: impl FnOnce(&mut Snapshot)) {
    let (commit, mut snap) = head(store);
    edit(&mut snap);
    snap.compute_id();
    let snap_id = store.put_snapshot(snap).unwrap();
    let next = Commit::new(
        vec![commit.commit_id.clone()],
        snap_id,
        "other",
        commit.seq + 1,
        BTreeSet::new(),
    );
    let id = store.put_commit(next).unwrap();
    store
        .cas_ref(PROMOTION_REF, Some(&commit.commit_id), id)
        .unwrap();
}

fn edit_doc(snap: &mut Snapshot, path: &str, body: &str) {
    let sv = snap
        .symbols
        .values_mut()
        .find(|sv| sv.display_name == path)
        .unwrap();
    sv.body = body.to_string();
    sv.sym_ver += 1;
    sv.rehash();
}

#[test]
fn concurrent_main_moves_rebase_unrelated_and_conflict_on_candidates() {
    let combined = combined_router();
    let dir = scratch("mvcc");
    // Unrelated concurrent commit: the promotion rebases onto it.
    let (mut store, _, _) = seeded(&[("db/schema.sql", SCHEMA), ("notes.txt", "keep me\n")]);
    let plan = plan_promotion(head(&store), &combined, &sql_only(), &sql_langs(), &dir).unwrap();
    advance(&mut store, |s| {
        edit_doc(s, "notes.txt", "edited concurrently\n");
    });
    let moved = head(&store).0;
    let commit = commit_promotion(&mut store, &plan, "p", "m", None, &mut no_journal).unwrap();
    assert_eq!(commit.parents, vec![moved.commit_id]);
    let (_, snap) = head(&store);
    assert!(
        snap.symbols
            .values()
            .any(|sv| sv.body == "edited concurrently\n")
    );
    assert!(
        snap.containers
            .values()
            .any(|c| c.path_meta == "db/schema.sql" && c.language == "sql")
    );

    // Concurrent edit of the candidate itself: conflict, nothing written, journal untouched.
    let (mut store, _, _) = seeded(&[("db/schema.sql", SCHEMA)]);
    let plan = plan_promotion(head(&store), &combined, &sql_only(), &sql_langs(), &dir).unwrap();
    advance(&mut store, |s| edit_doc(s, "db/schema.sql", "SELECT 1;\n"));
    let moved = head(&store).0;
    let mut called = false;
    let err = commit_promotion(&mut store, &plan, "p", "m", None, &mut |_| {
        called = true;
        Ok(())
    })
    .unwrap_err();
    assert!(matches!(err, PromotionError::Conflict(_)), "{err}");
    assert!(!called, "no journal for a refused commit");
    assert_eq!(head(&store).0, moved);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn empty_plan_when_nothing_is_claimed() {
    let (store, _, _) = seeded(&[("notes.txt", "x\n")]);
    let dir = scratch("empty");
    let plan = plan_promotion(
        head(&store),
        &combined_router(),
        &sql_only(),
        &sql_langs(),
        &dir,
    )
    .unwrap();
    assert!(plan.is_empty());
    assert_eq!(plan.symbols_created(), 0);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn journal_round_trips_and_rejects_corruption() {
    let dir = scratch("journal");
    let path = journal_path(&dir, "repo");
    assert_eq!(read_journal(&path).unwrap(), None);
    let journal = PromotionJournal {
        version: JOURNAL_FORMAT_VERSION,
        repo_id: "repo".into(),
        adapters: vec![spec("sql", &["builtin"])],
        commit_id: "c1".into(),
        seq: 3,
        pins: BTreeMap::new(),
    };
    crate::registry::write_atomic(&path, &serde_json::to_vec(&journal).unwrap()).unwrap();
    assert_eq!(read_journal(&path).unwrap(), Some(journal));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    fs::write(&path, b"{torn").unwrap();
    assert!(matches!(
        read_journal(&path),
        Err(PromotionError::Registry(_))
    ));
    remove_journal(&path).unwrap();
    remove_journal(&path).unwrap();
    assert!(!path.exists());
    fs::remove_dir_all(&dir).unwrap();
}

fn spec(language: &str, argv: &[&str]) -> AdapterSpec {
    (
        language.to_string(),
        argv.iter().map(ToString::to_string).collect(),
    )
}

#[test]
fn parses_builtin_comma_and_json_specs() {
    for lang in adapter_catalog::builtin_languages() {
        assert_eq!(
            parse_adapter_spec(&format!("{lang}=builtin")).unwrap(),
            spec(lang, &["builtin"])
        );
        assert!(!is_command_adapter(&spec(lang, &["builtin"])));
    }
    assert_eq!(
        parse_adapter_spec("python=python3,-B,/x/sace_adapter_py.py").unwrap(),
        spec("python", &["python3", "-B", "/x/sace_adapter_py.py"])
    );
    assert_eq!(
        parse_adapter_spec(r#"go=["/opt/go adapter/bin","--flag=a,b"]"#).unwrap(),
        spec("go", &["/opt/go adapter/bin", "--flag=a,b"])
    );
    assert_eq!(
        parse_adapter_spec(" swift =swift-adapter").unwrap(),
        spec("swift", &["swift-adapter"])
    );
    assert!(is_command_adapter(&spec("go", &["go-adapter"])));
}

#[test]
fn rejects_malformed_specs() {
    for bad in [
        "",
        "sql",
        "=builtin",
        "sql=",
        "sql=,arg",
        "sql=[]",
        "sql=[\"\"]",
        "sql=[1,2]",
        "sql=[\"unterminated\"",
        "s ql=builtin",
        "../x=builtin",
        "-lead=prog",
        "lua=builtin",
        "sql=builtin,extra",
        "go=prog,\0arg",
    ] {
        let err = parse_adapter_spec(bad).unwrap_err();
        assert_eq!(err.http_status(), 400, "{bad:?}: {err}");
    }
    let long = format!("{}=prog", "a".repeat(MAX_LANGUAGE_LEN + 1));
    assert!(parse_adapter_spec(&long).is_err());
}

#[test]
fn spec_lists_reject_empty_duplicates_and_registered_languages() {
    let none: [&str; 0] = [];
    assert_eq!(
        parse_adapter_specs(&none).unwrap_err(),
        PromotionError::NoAdapters
    );
    assert_eq!(
        parse_adapter_specs(&["sql=builtin", "sql=other"]).unwrap_err(),
        PromotionError::DuplicateLanguage("sql".into())
    );
    let many: Vec<String> = (0..=MAX_SPECS_PER_REQUEST)
        .map(|i| format!("l{i}=prog"))
        .collect();
    assert_eq!(
        parse_adapter_specs(&many).unwrap_err(),
        PromotionError::TooManyAdapters
    );
    let new = parse_adapter_specs(&["sql=builtin", "go=go-adapter"]).unwrap();
    let existing = vec![spec("text", &["text-adapter"]), spec("go", &["x"])];
    let err = check_new_languages("r", &existing, &new).unwrap_err();
    assert_eq!(err.http_status(), 409);
    assert!(check_new_languages("r", &existing[..1], &new).is_ok());
}

#[test]
fn error_codes_map_to_http() {
    assert_eq!(PromotionError::RepoNotFound("r".into()).http_status(), 404);
    assert_eq!(PromotionError::InProgress("r".into()).code(), "conflict");
    let failed = PromotionError::failed("a.sql", "byte-exact gate");
    assert_eq!(
        (failed.http_status(), failed.code()),
        (422, "promotion_failed")
    );
    assert_eq!(PromotionError::Store("x".into()).http_status(), 500);
    let cas: PromotionError = StoreError::CasFailed {
        ref_name: "main".into(),
        expected: None,
        actual: None,
    }
    .into();
    assert_eq!(cas.http_status(), 409);
}

#[test]
fn safe_paths_and_first_difference() {
    assert!(safe_relative("db/schema.sql"));
    for bad in ["", "/etc/passwd", "../x", "a/../../b", "./a"] {
        assert!(!safe_relative(bad), "{bad}");
    }
    assert_eq!(first_difference("abc", "abc"), None);
    assert_eq!(first_difference("abc", "abd"), Some(2));
    assert_eq!(first_difference("abc", "abcd"), Some(3));
}

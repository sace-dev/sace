//! The in-process [`RustAdapter`] (#281): its AST side (parse, analyse, import, project, move
//! planning) never waits for the `cargo check` side, and every slot keeps its own dirs.

use crate::{LANGUAGE, RustAdapter, lock};
use sace_engine::{ContainerMoveRequest, LanguageAdapter, SoundnessMode};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

/// An AST call that must not wait for a held check lock finishes well within this bound.
const PROMPT: Duration = Duration::from_secs(20);

fn fixture(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace_rs_adapter_{name}_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    for (path, text) in [
        (
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "src/lib.rs",
            "pub mod bar;\n\npub fn top() -> u32 {\n    bar::f()\n}\n",
        ),
        ("src/bar.rs", "pub fn f() -> u32 {\n    1\n}\n"),
    ] {
        let file = dir.join(path);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }
    dir
}

fn repo(dir: &Path) -> String {
    dir.to_string_lossy().into_owned()
}

/// #281: while one call holds the check side (a long `cargo check`), parsing, importing,
/// analysing, projecting and move planning on the same adapter all still complete.
#[test]
fn ast_operations_never_wait_for_the_check_lock() {
    let dir = fixture("ast_unblocked");
    let adapter = RustAdapter::new(Some(&dir), None, None);
    assert_eq!(adapter.language(), LANGUAGE);
    assert_eq!(adapter.soundness_mode(), SoundnessMode::StaticSound);

    std::thread::scope(|scope| {
        let check = lock(&adapter.check);
        let (done, finished) = mpsc::channel();
        let adapter = &adapter;
        let root = repo(&dir);
        scope.spawn(move || {
            let parsed = adapter.parse_symbol("pub fn g(x: u32) -> u32 { x }");
            let snapshot = adapter.import_repo(&root);
            let outcome = parsed.and_then(|parsed| {
                let snapshot = snapshot?;
                let top = snapshot
                    .symbols
                    .values()
                    .find(|sv| sv.display_name == "top")
                    .ok_or("no `top`")?;
                let (refs, _contract) = adapter.analyze_symbol(&snapshot, top)?;
                let projected = adapter.project_container(&snapshot, &top.container_id)?;
                let plan = adapter.plan_move_containers(
                    &snapshot,
                    &[ContainerMoveRequest {
                        from_path: "src/bar.rs".into(),
                        to_path: "src/baz.rs".into(),
                    }],
                )?;
                Ok((parsed.display_name, refs.len(), projected.files.len(), plan))
            });
            let _ = done.send(outcome);
        });
        let outcome = finished
            .recv_timeout(PROMPT)
            .expect("an AST call waited for the held check lock");
        drop(check);
        let (name, refs, files, plan) = outcome.expect("AST operations succeed");
        assert_eq!(name.as_deref(), Some("g"));
        assert!(refs >= 1, "`top` calls `bar::f`");
        assert_eq!(files, 1);
        assert_eq!(plan.container_renames.len(), 1);
        assert!(
            plan.file_rewrites
                .iter()
                .any(|rewrite| rewrite.path == "src/lib.rs"),
            "{plan:?}"
        );
    });
    let _ = fs::remove_dir_all(&dir);
}

/// Each registry slot passes its own scratch and target dirs: the check side uses them, made
/// absolute, instead of the process-wide defaults.
#[test]
fn per_slot_scratch_and_target_dirs_are_kept_absolute() {
    let dir = fixture("slot_dirs");
    let adapter = RustAdapter::new(
        Some(&dir),
        Some(PathBuf::from("slot-scratch")),
        Some(dir.join("slot-target")),
    );
    let check = lock(&adapter.check);
    let scratch = check.scratch_dir.clone().expect("the slot's scratch dir");
    assert!(scratch.is_absolute(), "{}", scratch.display());
    assert!(scratch.ends_with("slot-scratch"), "{}", scratch.display());
    assert_eq!(
        check.target_dir.as_deref(),
        Some(dir.join("slot-target").as_path())
    );
    drop(check);
    let _ = fs::remove_dir_all(&dir);
}

/// #320: multi-item Rust bodies are rejected immediately at parse and analysis time with an
/// actionable hint, while single-item syntax errors remain advisory for `validate_scoped`.
#[test]
fn multi_item_body_rejected_by_parse_and_analyze_while_syntax_errors_stay_advisory() {
    let dir = fixture("multi_item_320");
    let adapter = RustAdapter::new(Some(&dir), None, None);
    let snapshot = adapter.import_repo(&repo(&dir)).unwrap();

    let parsed = adapter
        .parse_symbol("static X: u32 = 1;\npub fn f() -> u32 { X }")
        .unwrap();
    assert!(!parsed.ok);
    let err = parsed.syntax_error.expect("multi-item syntax error");
    assert_eq!(err.line, 2);
    assert!(
        err.message
            .contains("must contain exactly one top-level Rust item"),
        "{}",
        err.message
    );
    assert!(err.message.contains("create"), "{}", err.message);

    let member_ok = crate::parse_impl_member_symbol("pub fn inc(&mut self) { self.0 += 1; }");
    assert!(member_ok.ok, "{member_ok:?}");
    assert_eq!(member_ok.display_name.as_deref(), Some("inc"));
    assert_eq!(member_ok.kind.as_deref(), Some("function"));

    let member_multi = crate::parse_impl_member_symbol("fn a(&self) {}\nfn b(&self) {}");
    assert!(!member_multi.ok);
    let err = member_multi.syntax_error.expect("multi-member error");
    assert_eq!(err.line, 2);
    assert!(
        err.message
            .contains("must contain exactly one Rust impl member"),
        "{}",
        err.message
    );
    assert!(err.message.contains("parent_id"), "{}", err.message);

    let member_struct = crate::parse_impl_member_symbol("pub struct NotAnImplMember;");
    assert!(!member_struct.ok);

    let mut top = snapshot
        .symbols
        .values()
        .find(|sv| sv.display_name == "top")
        .unwrap()
        .clone();
    top.body = "static X: u32 = 1;\npub fn top() -> u32 { X }".into();
    let err = adapter
        .analyze_symbol_with_doc(&snapshot, &top)
        .expect_err("multi-item edit must fail at analysis/stage time");
    assert!(
        err.contains("must contain exactly one top-level Rust item"),
        "{err}"
    );
    assert!(err.contains("create"), "{err}");

    // Impl child edited to contain two methods is also rejected at analysis/stage time.
    let mut child = top.clone();
    child.parent_id = Some("sym_fake_impl".into());
    child.body = "pub fn a(&self) {}\npub fn b(&self) {}".into();
    let err = adapter
        .analyze_symbol_with_doc(&snapshot, &child)
        .expect_err("multi-member edit must fail at analysis/stage time");
    assert!(
        err.contains("must contain exactly one Rust impl member"),
        "{err}"
    );

    // Single-item syntax error still stays advisory (does not hard-fail analysis).
    top.body = "pub fn top( {".into();
    assert!(adapter.analyze_symbol_with_doc(&snapshot, &top).is_ok());
    let _ = fs::remove_dir_all(&dir);
}

/// #320: `normalize_impl_member_body` aligns newly created multi-line methods to the importer's
/// canonical indentation without corrupting multiline string literals.
#[test]
fn normalize_impl_member_body_preserves_literals_and_aligns_continuations() {
    assert_eq!(
        crate::normalize_impl_member_body("    pub fn one(&self) {}\n"),
        "pub fn one(&self) {}"
    );
    assert_eq!(
        crate::normalize_impl_member_body(
            "/// Doc.\npub fn inc(&mut self) {\n    self.0 += 1;\n}\n"
        ),
        "/// Doc.\n    pub fn inc(&mut self) {\n        self.0 += 1;\n    }"
    );
    assert_eq!(
        crate::normalize_impl_member_body(
            "    pub fn inc(&mut self) {\n        self.0 += 1;\n    }"
        ),
        "pub fn inc(&mut self) {\n        self.0 += 1;\n    }"
    );
    let canonical = "pub fn inc(&mut self) {\n        self.0 += 1;\n    }";
    assert_eq!(crate::normalize_impl_member_body(canonical), canonical);

    let with_multiline_str = "pub fn msg(&self) -> &'static str {\n    \"line1\nline2\"\n}";
    assert_eq!(
        crate::normalize_impl_member_body(with_multiline_str),
        "pub fn msg(&self) -> &'static str {\n        \"line1\nline2\"\n    }"
    );
}

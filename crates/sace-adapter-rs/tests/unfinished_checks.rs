//! `cargo check` never reaches the dependents of a failed crate, so an inherited compile error
//! must not excuse the code behind it.

#![allow(
    clippy::expect_used,
    reason = "integration-test helpers: a failed setup step IS a test failure"
)]

use sace_adapter_rs::RustAdapter;
use sace_engine::{LanguageAdapter, MergeEngine};
use sace_model::{Diagnostic, Snapshot, SymbolId};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    fs::create_dir_all(path.parent().expect("fixture parent")).expect("create parent dirs");
    fs::write(path, text).expect("write fixture file");
}

fn workspace() -> PathBuf {
    let root = std::env::temp_dir().join(format!("sace-rs-unfinished-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let manifest = |name: &str, deps: &str| {
        format!(
            "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
             [dependencies]\n{deps}"
        )
    };
    write(
        &root,
        "Cargo.toml",
        "[workspace]\nmembers = [\"base\", \"app\"]\nresolver = \"2\"\n",
    );
    write(&root, "base/Cargo.toml", &manifest("base", ""));
    write(
        &root,
        "base/src/lib.rs",
        "pub fn generated() -> u32 {\n    \"inherited\"\n}\n",
    );
    write(
        &root,
        "app/Cargo.toml",
        &manifest("app", "base = { path = \"../base\" }\n"),
    );
    write(&root, "app/src/lib.rs", "pub fn run() -> u32 {\n    1\n}\n");
    root
}

fn run_symbol(snapshot: &Snapshot) -> BTreeSet<SymbolId> {
    snapshot
        .live_symbols()
        .filter(|(_, symbol)| symbol.display_name == "run")
        .map(|(id, _)| id.clone())
        .collect()
}

#[test]
fn an_inherited_error_in_a_dependency_never_excuses_the_unchecked_dependent() {
    let root = workspace();
    let adapter = RustAdapter::new(Some(&root), None, None);
    let base = adapter
        .import_repo(&root.to_string_lossy())
        .expect("import workspace");
    let checked = run_symbol(&base);
    let mut head = base.clone();
    for id in &checked {
        let symbol = head.symbols.get_mut(id).expect("run symbol");
        symbol.body = symbol.body.replace('1', "\"never type-checked\"");
        symbol.rehash();
    }
    let found = adapter
        .validate_scoped(&head, &checked)
        .expect_err("the dependency does not compile");
    let left = MergeEngine::introduced_diagnostics(&adapter, &base, &checked, found);
    let _ = fs::remove_dir_all(&root);
    assert!(left.iter().any(Diagnostic::is_not_run), "{left:?}");
}

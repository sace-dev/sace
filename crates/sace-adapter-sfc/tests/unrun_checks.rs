//! A component check that did not run or finish must never be excused as inherited.

#![cfg(unix)]

use sace_adapter_sfc::SfcAdapter;
use sace_engine::{LanguageAdapter, MergeEngine};
use sace_model::{Diagnostic, Snapshot};
use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

type TestResult = Result<(), Box<dyn Error>>;

struct Repo(PathBuf);

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A repository whose project `vue-tsc` is the shell script `body`.
fn repo(label: &str, body: &str) -> Result<Repo, Box<dyn Error>> {
    let root = std::env::temp_dir().join(format!("sace-sfc-unrun-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("node_modules/.bin"))?;
    let tool = root.join("node_modules/.bin/vue-tsc");
    fs::write(&tool, format!("#!/bin/sh\n{body}\n"))?;
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755))?;
    Ok(Repo(root))
}

fn component(adapter: &SfcAdapter, root: &Path, value: &str) -> Result<Snapshot, Box<dyn Error>> {
    let text = format!(
        "<script setup lang=\"ts\">\nconst n: number = {value};\n</script>\n\
         <template><p>{{{{ n }}}}</p></template>\n"
    );
    fs::write(root.join("App.vue"), text)?;
    Ok(adapter.import_files(&root.to_string_lossy(), &["App.vue".to_owned()])?)
}

/// What a PR export would still report after excusing what the base reports too.
fn left_after_excusal(
    label: &str,
    body: &str,
    values: (&str, &str),
) -> Result<Vec<Diagnostic>, Box<dyn Error>> {
    let repo = repo(label, body)?;
    let adapter = SfcAdapter::new().with_repo_root(repo.0.clone());
    let base = component(&adapter, &repo.0, values.0)?;
    let head = component(&adapter, &repo.0, values.1)?;
    let checked: BTreeSet<_> = head.symbols.keys().cloned().collect();
    let found = adapter
        .validate_scoped(&head, &checked)
        .err()
        .unwrap_or_default();
    Ok(MergeEngine::introduced_diagnostics(
        &adapter, &base, &checked, found,
    ))
}

#[test]
fn a_checker_that_crashes_is_never_excused() -> TestResult {
    let left = left_after_excusal(
        "crash",
        "echo 'boom: cannot start checker'\nexit 3",
        ("1", "'not a number'"),
    )?;
    assert!(left.iter().any(Diagnostic::is_not_run), "{left:?}");
    Ok(())
}

#[test]
fn a_global_error_beside_an_inherited_finding_is_never_excused() -> TestResult {
    let left = left_after_excusal(
        "global",
        "echo 'App.vue(2,7): error TS7006: inherited'\n\
         echo \"error TS2688: Cannot find type definition file for 'x'.\"\nexit 2",
        ("1", "'not a number'"),
    )?;
    assert!(left.iter().any(Diagnostic::is_not_run), "{left:?}");
    Ok(())
}

#[test]
fn a_component_that_does_not_parse_is_never_excused() -> TestResult {
    let left = left_after_excusal("syntax", "exit 0", ("(", "("))?;
    assert!(
        !left.is_empty() && left.iter().all(Diagnostic::is_not_run),
        "{left:?}"
    );
    Ok(())
}

#[test]
fn an_ordinary_inherited_type_error_is_still_excused() -> TestResult {
    let left = left_after_excusal(
        "inherited",
        "echo 'App.vue(2,7): error TS7006: inherited'\nexit 2",
        ("1", "2"),
    )?;
    assert_eq!(left, Vec::new());
    Ok(())
}

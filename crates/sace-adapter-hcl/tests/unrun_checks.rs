//! A module check that did not run or finish must never be excused as inherited.

use sace_adapter_hcl::HclAdapter;
use sace_adapter_hcl::check::{ValidateHook, validate_with};
use sace_engine::{LanguageAdapter, MergeEngine, delegate_language_adapter};
use sace_model::{Diagnostic, Snapshot, SymbolId};
use std::collections::BTreeSet;
use std::error::Error;
use std::fs;

type TestResult = Result<(), Box<dyn Error>>;

/// [`HclAdapter`] with an explicit external-validator configuration, as
/// `SACE_HCL_VALIDATE=require:<binary>` selects from the environment.
struct Hooked(HclAdapter, ValidateHook);

delegate_language_adapter! {
    impl LanguageAdapter for Hooked => |this| this.0;
    fn validate_scoped(
        &self,
        snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let found = validate_with(snapshot, to_check, &self.1);
        if found.is_empty() { Ok(()) } else { Err(found) }
    }
}

fn import(label: &str, text: &str) -> Result<Snapshot, Box<dyn Error>> {
    let root = std::env::temp_dir().join(format!("sace-hcl-unrun-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root)?;
    fs::write(root.join("main.tf"), text)?;
    let imported = HclAdapter.import_files(&root.to_string_lossy(), &["main.tf".to_owned()]);
    let _ = fs::remove_dir_all(&root);
    Ok(imported?)
}

fn left_after_excusal(adapter: &Hooked, base: &Snapshot, head: &Snapshot) -> Vec<Diagnostic> {
    let checked: BTreeSet<_> = head.symbols.keys().cloned().collect();
    let found = adapter
        .validate_scoped(head, &checked)
        .err()
        .unwrap_or_default();
    MergeEngine::introduced_diagnostics(adapter, base, &checked, found)
}

fn require_missing_binary() -> ValidateHook {
    ValidateHook::from_lookup(|key| {
        (key == "SACE_HCL_VALIDATE").then(|| "require:sace-no-such-terraform".to_owned())
    })
}

#[test]
fn a_required_validator_that_cannot_run_is_never_excused() -> TestResult {
    let adapter = Hooked(HclAdapter, require_missing_binary());
    let base = import("required-base", "variable \"a\" {}\n")?;
    let head = import("required-head", "variable \"a\" {\n  type = 1\n}\n")?;
    let left = left_after_excusal(&adapter, &base, &head);
    assert!(
        left.iter().any(Diagnostic::is_not_run),
        "the same refusal on the base must not excuse the head: {left:?}"
    );
    Ok(())
}

#[test]
fn an_inherited_syntax_error_never_excuses_the_unchecked_module() -> TestResult {
    let adapter = Hooked(HclAdapter, ValidateHook::disabled());
    let broken = "output \"o\" {\n  value = (\n}\n";
    let base = import("syntax", broken)?;
    let left = left_after_excusal(&adapter, &base, &base);
    assert!(
        !left.is_empty() && left.iter().all(Diagnostic::is_not_run),
        "{left:?}"
    );
    Ok(())
}

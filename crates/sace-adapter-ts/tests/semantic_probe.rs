//! A `tsc` run that never type-checked must not be excused as an inherited diagnostic.

use sace_adapter_ts::{Checker, TsAdapter};
use sace_engine::{LanguageAdapter, MergeEngine};
use sace_model::{Diagnostic, Snapshot, SymbolId};
use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

type TestResult = Result<(), Box<dyn Error>>;

const BUILDS: &str = "export function f(): number {\n    return 1;\n}\n";
const BROKEN: &str = "export function f(): number {\n    return 'not a number';\n}\n";

struct Repo(PathBuf);

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn repo(label: &str, options: &str) -> Result<Repo, Box<dyn Error>> {
    let root = std::env::temp_dir().join(format!("sace-ts-probe-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("src"))?;
    fs::write(
        root.join("tsconfig.json"),
        format!("{{\"compilerOptions\":{{{options}}},\"include\":[\"src\"]}}\n"),
    )?;
    Ok(Repo(root))
}

fn import(adapter: &TsAdapter, root: &Path, source: &str) -> Result<Snapshot, Box<dyn Error>> {
    fs::write(root.join("src/a.ts"), source)?;
    let paths = ["tsconfig.json".to_owned(), "src/a.ts".to_owned()];
    Ok(adapter.import_files(&root.to_string_lossy(), &paths)?)
}

fn function(snapshot: &Snapshot) -> BTreeSet<SymbolId> {
    snapshot
        .symbols
        .values()
        .filter(|symbol| symbol.display_name == "f" && symbol.kind == "function")
        .map(|symbol| symbol.symbol_id.clone())
        .collect()
}

/// The diagnostics a PR export would still report for `head` against `base`.
fn excused(adapter: &TsAdapter, base: &Snapshot, head: &Snapshot) -> Vec<Diagnostic> {
    let checked = function(head);
    let found = adapter
        .validate_scoped(head, &checked)
        .err()
        .unwrap_or_default();
    MergeEngine::introduced_diagnostics(adapter, base, &checked, found)
}

fn real_tsc() -> bool {
    sace_host::command("tsc")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[test]
fn a_missing_types_package_never_hides_a_new_type_error() -> TestResult {
    if !real_tsc() {
        return Ok(());
    }
    let repo = repo(
        "types",
        "\"strict\":true,\"noEmit\":true,\"types\":[\"not-installed\"]",
    )?;
    let adapter = TsAdapter::with_repo_root(repo.0.clone()).with_checker(Checker::Tsc);
    let base = import(&adapter, &repo.0, BUILDS)?;
    let head = import(&adapter, &repo.0, BROKEN)?;
    fs::write(repo.0.join("src/a.ts"), BUILDS)?;
    let left = excused(&adapter, &base, &head);
    assert!(
        left.iter().any(Diagnostic::is_not_run),
        "TS2688 stops type checking, so the head is unchecked: {left:?}"
    );
    Ok(())
}

#[test]
fn a_real_compiler_that_type_checks_is_not_marked_unchecked() -> TestResult {
    if !real_tsc() {
        return Ok(());
    }
    let repo = repo("clean", "\"strict\":true,\"noEmit\":true,\"types\":[]")?;
    let adapter = TsAdapter::with_repo_root(repo.0.clone()).with_checker(Checker::Tsc);
    let base = import(&adapter, &repo.0, BUILDS)?;
    assert_eq!(adapter.validate_scoped(&base, &function(&base)), Ok(()));
    let head = import(&adapter, &repo.0, BROKEN)?;
    let left = excused(&adapter, &base, &head);
    assert!(
        left.iter().any(|d| d.message.contains("TS2322"))
            && !left.iter().any(Diagnostic::is_not_run),
        "{left:?}"
    );
    Ok(())
}

/// A stand-in project `tsc` printing `report`, and the planted probe's error when `probes`.
#[cfg(unix)]
fn stand_in(root: &Path, report: &str, probes: bool) -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;
    let tool = root.join("node_modules/.bin/tsc");
    fs::create_dir_all(root.join("node_modules/.bin"))?;
    let probe = if probes {
        "probe=$(grep -o '[^\"]*\\.sace-validate\\.probe\\.ts' \"$5\" | head -n 1)\n\
         echo \"$probe(1,14): error TS2322: probe\"\n"
    } else {
        ""
    };
    fs::write(&tool, format!("#!/bin/sh\n{probe}{report}\n"))?;
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn only_a_run_that_reports_the_probe_excuses_inherited_findings() -> TestResult {
    let inherited = "echo 'src/a.ts(2,5): error TS7006: inherited'\nexit 2";
    for (label, report, probes, passes) in [
        ("checked", inherited, true, true),
        (
            "global",
            "echo 'error TS2688: no types'\nexit 2",
            false,
            false,
        ),
        ("silent", "exit 0", false, false),
        // Findings that map onto no checked symbol must still fail an unchecked run.
        (
            "unmapped",
            "echo 'src/a.ts(1,1): error TS5000: x'\nexit 2",
            false,
            false,
        ),
    ] {
        let repo = repo(label, "\"strict\":true")?;
        stand_in(&repo.0, report, probes)?;
        let adapter = TsAdapter::with_repo_root(repo.0.clone()).with_checker(Checker::Tsc);
        let base = import(&adapter, &repo.0, BUILDS)?;
        let head = import(&adapter, &repo.0, BUILDS)?;
        let left = excused(&adapter, &base, &head);
        assert_eq!(left.is_empty(), passes, "{label}: {left:?}");
    }
    Ok(())
}

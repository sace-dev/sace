//! `[adapters.<lang>] checker` reaches the adapter of the repository that sets it, and no other.

#![allow(clippy::expect_used, reason = "integration test helper")]

use sace_engine::{LanguageAdapter, SoundnessMode};
use sace_server::registry::{RegistryConfig, RepoRegistry};
use sace_sgp::SystemClock;
use sace_sgp::adapter_catalog::{BuiltinAdapterSpec, Detection, Wiring, register_extra_builtin};
use sace_sgp::repo_config::{RepoConfig, SAL_CHECKERS};
use std::sync::{Arc, Mutex, PoisonError};

/// The `checker` of every adapter built since the last import.
static BUILT: Mutex<Vec<Option<String>>> = Mutex::new(Vec::new());

/// A stand-in for the bundled SAL adapter that does not know the checker `embedded`.
fn build(checker: Option<&str>) -> Option<Box<dyn LanguageAdapter>> {
    BUILT
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(checker.map(str::to_owned));
    if checker == Some("embedded") {
        return None;
    }
    Some(Box::new(sace_adapter_ts::TsAdapter::default()))
}

static SAL: BuiltinAdapterSpec = BuiltinAdapterSpec {
    language: "sal",
    extensions: &["sal"],
    detection: Detection::OnExtensions,
    builtin: Some(Wiring::RouterWithChecker(build)),
    sidecar: None,
    soundness: SoundnessMode::StaticSound,
    shared_across_workers: true,
    auxiliary_files: &[],
    project_markers: &[],
};

#[test]
fn a_repositorys_checker_setting_is_its_own() {
    register_extra_builtin(&SAL);
    let scratch = sace_host::ScratchDir::new("sace-checker-setting").expect("scratch dir");
    let mut config = RegistryConfig::new(scratch.path().join("data"));
    config.compiler.max_workers = 1;
    let registry = RepoRegistry::open(config, Arc::new(SystemClock)).expect("registry");
    let import = |name: &str, sace_toml: &str| {
        BUILT.lock().unwrap_or_else(PoisonError::into_inner).clear();
        let root = scratch.path().join(name);
        std::fs::create_dir(&root).expect("root");
        std::fs::write(root.join("sace.toml"), sace_toml).expect("sace.toml");
        let adapters = [("sal", "builtin"), ("text", "builtin:**")]
            .map(|(language, command)| (language.to_owned(), vec![command.to_owned()]));
        let outcome = registry
            .import_repo_with_adapters(name, &root, "seed", adapters.to_vec())
            .map(|_| ())
            .map_err(|error| error.to_string());
        let mut built = BUILT.lock().unwrap_or_else(PoisonError::into_inner).clone();
        built.dedup();
        (outcome, built)
    };

    let project = "[adapters.sal]\nchecker = \"project\"\n";
    assert_eq!(
        import("opted-in", project),
        (Ok(()), vec![Some("project".to_owned())])
    );
    assert_eq!(
        import("default", "[repo]\nexclude = []\n"),
        (Ok(()), vec![None])
    );
    let (refused, _) = import("unknown", &project.replace("project", "embedded"));
    let refused = refused.expect_err("the adapter refused the value");
    assert!(refused.contains("[adapters.sal] checker"), "{refused}");
}

#[test]
fn only_the_known_sal_checkers_are_accepted() {
    let parse = |checker: &str| {
        RepoConfig::parse(&format!("[adapters.sal]\nchecker = \"{checker}\"\n"))
            .map(|config| config.adapter("sal").and_then(|sal| sal.checker.clone()))
    };
    for known in SAL_CHECKERS {
        assert_eq!(parse(known), Ok(Some(known.to_owned())));
    }
    let issues = parse("/bin/sh").expect_err("a repository must not name a program");
    assert_eq!(issues[0].key, "adapters.sal.checker");
    assert!(
        issues[0]
            .message
            .contains("expected one of: embedded, project"),
        "{issues:?}"
    );
}

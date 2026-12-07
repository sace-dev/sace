use super::rules::validation_hints_default_spread;
use super::rules::{
    blocking_sleeps, global_statics, hardcoded_python, language_boundary, lean_soundness_errors,
    nested_live_symbol_scans, production_file_line_cap, production_file_size, quint_tautologies,
    raw_rest_canonicalize, sgp_deferred_staging, shell_words, single_http_client,
    single_scratch_dir, test_cache_boundary, unix_scope, unix_test_commands,
    workspace_crate_taxonomy,
};
use super::{Finding, PRODUCTION_FILE_MAX_LINES, RustSource};

fn lines<F: Fn(&RustSource) -> Vec<Finding>>(scan: F, src: &str) -> Vec<usize> {
    scan(&RustSource::parse("crates/x/src/a.rs", src))
        .iter()
        .map(|f| f.line)
        .collect()
}

#[test]
fn live_symbol_scan_ratchet_distinguishes_loop_headers_and_bodies() {
    let src = RustSource::parse(
        "crates/sace-adapter-demo/src/validate.rs",
        r#"
fn overlay(snapshot: &Snapshot) {
    for (_, symbol) in snapshot.live_symbols() {
        trace(symbol);
    }
    for (id, container) in snapshot.containers.iter().filter(|(_, c)| usable(c)) {
        // snapshot.live_symbols() in a comment is fine.
        trace("snapshot.live_symbols()");
        let bad = snapshot
            .live_symbols()
            .filter(|(_, symbol)| &symbol.container_id == id);
        trace(container);
    }
}
#[cfg(test)]
fn fixture(snapshot: &Snapshot) {
    for _ in &snapshot.containers {
        let fine = snapshot.live_symbols();
    }
}
"#,
    );
    let findings = nested_live_symbol_scans(&src);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].line, 10);
}

#[test]
fn rule_a_flags_language_heuristics_in_production_strings() {
    let planted = "fn wild(t: &str) -> bool {\n    t.starts_with(\"import . \")\n}\n\
                   fn roots() -> [&'static str; 1] { [\"src/lib.rs\"] }\n\
                   fn m(b: &str) -> bool { b.contains(\"#[proc_macro\") || b.contains(r#\"macro_rules!\"#) }\n\
                   use crate::merge3::squeeze_blank_lines;\n";
    assert_eq!(lines(language_boundary, planted), vec![2, 4, 5, 5, 6]);
    let escaped_quote = r#"fn q(c: char) -> bool { matches!(c, '\''|'"') }
fn leak() -> &'static str { "import ." }"#;
    assert_eq!(lines(language_boundary, escaped_quote), vec![2]);
}

#[test]
fn rule_a_passes_clean_code_comments_and_test_modules() {
    let clean = "//! Rust's `src/lib.rs` and Go's `import .` are adapter concerns.\n\
                 /// `macro_rules!` bodies are opaque.\n\
                 macro_rules! tools { () => {} }\n\
                 fn path() -> &'static str { \"src/main.go\" }\n\
                 fn split(a: &str, b: &str) -> String { format!(\"{a}import\", ) + \". x\" + b }\n\
                 #[cfg(test)]\nmod tests {\n    const F: &str = \"src/lib.rs\";\n    \
                 fn s() { squeeze_blank_lines(\"#[proc_macro\"); }\n}\n\
                 #[cfg(all(test, unix))]\nfn unix_only() { let _ = \"import . x\"; }\n";
    assert_eq!(lines(language_boundary, clean), Vec::<usize>::new());
}

#[test]
fn out_of_line_test_modules_are_exempt() {
    let src = RustSource::parse("crates/x/src/resolve.rs", "#[cfg(test)]\nmod tests;\n");
    assert_eq!(
        src.test_module_prefixes(),
        vec![
            "crates/x/src/resolve/tests.rs",
            "crates/x/src/resolve/tests/"
        ]
    );
    let lib = RustSource::parse("crates/x/src/lib.rs", "#[cfg(test)]\npub(crate) mod t;\n");
    assert_eq!(
        lib.test_module_prefixes(),
        vec!["crates/x/src/t.rs", "crates/x/src/t/"]
    );
}

#[test]
fn rule_b_flags_sleep_on_async_paths_and_allows_marked_spawn_blocking() {
    let planted = "async fn h() {\n    std::thread::sleep(D);\n}\n\
                   impl Drop for G {\n    fn drop(&mut self) {\n        thread::sleep(D); // sace-arch:allow-blocking\n    }\n}\n\
                   async fn unmarked() {\n    tokio::task::spawn_blocking(move || {\n        std::thread::sleep(D);\n    }).await;\n}\n";
    assert_eq!(lines(blocking_sleeps, planted), vec![2, 6, 11]);
    let clean = "async fn h() {\n    tokio::task::spawn_blocking(move || {\n        \
                 // sace-arch:allow-blocking: SQLite busy retry off the async worker\n        \
                 std::thread::sleep(D);\n    })\n    .await;\n}\n\
                 // \"std::thread::sleep\" in prose is fine\n\
                 #[cfg(test)]\nmod tests {\n    fn slow() { std::thread::sleep(D); }\n}\n";
    assert_eq!(lines(blocking_sleeps, clean), Vec::<usize>::new());
}

#[test]
fn rule_c_flags_global_once_lock_and_atomic_statics() {
    let planted = "static LAST_MIRROR_MTIME: AtomicU64 = AtomicU64::new(0);\n\
                   pub(crate) static SCRATCH_ROOT_OVERRIDE: std::sync::OnceLock<PathBuf> =\n    \
                   std::sync::OnceLock::new();\n\
                   fn f() {\n    static mut HITS: AtomicUsize = AtomicUsize::new(0);\n}\n";
    let src = RustSource::parse("crates/x/src/a.rs", planted);
    let found: Vec<(usize, String)> = global_statics(&src)
        .into_iter()
        .map(|f| (f.line, f.key))
        .collect();
    assert_eq!(
        found,
        vec![
            (1, "LAST_MIRROR_MTIME".to_string()),
            (2, "SCRATCH_ROOT_OVERRIDE".to_string()),
            (5, "HITS".to_string()),
        ]
    );
    let clean = "static NAMES: [&str; 2] = [\"a\", \"b\"];\nconst N: AtomicU64 = AtomicU64::new(0);\n\
                 fn f(x: &'static str) -> &'static str { x }\n\
                 // static CACHE: OnceLock<u8>\n\
                 #[cfg(test)]\nmod tests {\n    static NEXT: AtomicU64 = AtomicU64::new(0);\n}\n";
    assert_eq!(lines(global_statics, clean), Vec::<usize>::new());
}

#[test]
fn rule_d_flags_one_step_sims_only() {
    let planted = "check_x() {\n  sim $f \"real: rules\" real3 \"rules\" 1 1 ok\n  \
                   sim \"$f\" 'bug: x' bug \"rules\" \\\n    1 1 violation\n}\n";
    let found: Vec<usize> = quint_tautologies(planted).iter().map(|f| f.line).collect();
    assert_eq!(found, vec![2, 3]);
    let clean = "sim() {\n  local f=\"$1\"\n}\n# sim $f \"x\" m \"inv\" 1 1 ok\n\
                 sim $f \"sim6 stress\" sim6 \"a and b\" 10000 18 ok\n\
                 tlc $f \"real\" real3 \"rules\" ok\n";
    assert!(quint_tautologies(clean).is_empty());
}

#[test]
fn rule_d_scans_nested_lean_files_and_ignores_comments() {
    let repo = sace_host::ScratchDir::new("sace-rule-d").unwrap();
    let proof_dir = repo.path().join("proofs/SACE/Nested");
    std::fs::create_dir_all(&proof_dir).unwrap();
    let file = proof_dir.join("Proof.lean");
    let clean = concat!(
        "-- sorry admit axiom\n",
        "/- sorry /- axiom inner : Prop -/ admit\n",
        "   axiom outer : Prop -/\n",
        "def message := \"sorry\"\n",
        "def quote : Char := '\"'\n",
    );
    std::fs::write(&file, clean).unwrap();
    assert!(lean_soundness_errors(repo.path()).unwrap().is_empty());

    std::fs::write(
        &file,
        format!(
            "{clean}example : True := by sorry\nexample : True := by admit\naxiom foo : Prop\n"
        ),
    )
    .unwrap();
    std::fs::write(
        repo.path().join("proofs/SACE.lean"),
        "axiom rootHole : Prop\n",
    )
    .unwrap();
    let errors = lean_soundness_errors(repo.path()).unwrap();
    assert_eq!(errors.len(), 4);
    assert!(
        errors
            .iter()
            .any(|e| e.ends_with("SACE.lean:1: [D] forbidden Lean token `axiom`"))
    );
    for (line, token) in [(6, "sorry"), (7, "admit"), (8, "axiom")] {
        let suffix = format!("Proof.lean:{line}: [D] forbidden Lean token `{token}`");
        assert!(errors.iter().any(|e| e.ends_with(&suffix)), "{errors:?}");
    }
}

#[test]
fn rule_e_requires_deferred_staging_in_sgp_production_code() {
    let wired = "fn stage(e: &mut Engine, tx: u64) {\n    let _s = e.begin_deferred(tx);\n    debug_assert_eq!(e.stage_mode(), StageMode::Deferred);\n}\n";
    assert!(
        sgp_deferred_staging(&RustSource::parse("crates/sace-sgp/src/sgp.rs", wired)).is_empty()
    );

    let missing = "fn stage() {}\n";
    let missing_keys: Vec<String> =
        sgp_deferred_staging(&RustSource::parse("crates/sace-sgp/src/sgp.rs", missing))
            .into_iter()
            .map(|f| f.key)
            .collect();
    assert_eq!(missing_keys, vec!["begin_deferred", "StageMode::Deferred"]);

    let comments_and_tests_only = "// begin_deferred + StageMode::Deferred\n\
        #[cfg(test)]\nmod tests {\n    fn t(e: &mut E) { let _ = e.begin_deferred(1); let _ = StageMode::Deferred; }\n}\n";
    let fake_keys: Vec<String> = sgp_deferred_staging(&RustSource::parse(
        "crates/sace-sgp/src/sgp.rs",
        comments_and_tests_only,
    ))
    .into_iter()
    .map(|f| f.key)
    .collect();
    assert_eq!(fake_keys, vec!["begin_deferred", "StageMode::Deferred"]);
}

#[test]
fn shell_words_handles_quotes_and_escapes() {
    assert_eq!(
        shell_words("sim $f \"a b\" 'c d' e\\ f # tail"),
        vec!["sim", "$f", "a b", "c d", "e f"]
    );
}

#[test]
fn rule_f_flags_oversized_production_files_above_cap() {
    let ok = "fn a() {}
"
    .repeat(PRODUCTION_FILE_MAX_LINES);
    assert!(
        production_file_size(
            &RustSource::parse("crates/x/src/a.rs", &ok),
            PRODUCTION_FILE_MAX_LINES
        )
        .is_empty()
    );

    let too_big = "fn a() {}
"
    .repeat(PRODUCTION_FILE_MAX_LINES + 1);
    let found = production_file_size(
        &RustSource::parse("crates/x/src/a.rs", &too_big),
        PRODUCTION_FILE_MAX_LINES,
    );
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].key, "max_lines");
}

#[test]
fn rule_f_reads_the_cap_from_sace_toml_policy() {
    let repo = sace_host::ScratchDir::new("sace-rule-f").unwrap();
    let config = repo.path().join("sace.toml");
    assert_eq!(
        production_file_line_cap(repo.path()).unwrap(),
        PRODUCTION_FILE_MAX_LINES
    );
    std::fs::write(&config, "[repo]\nmax_container_lines = 1\n").unwrap();
    assert_eq!(
        production_file_line_cap(repo.path()).unwrap(),
        PRODUCTION_FILE_MAX_LINES
    );

    std::fs::write(
        &config,
        "[policy] # comment\r\nmax_container_lines = +2 # cap\r\n[other]\r\nmax_container_lines = 1\r\n",
    )
    .unwrap();
    let cap = production_file_line_cap(repo.path()).unwrap();
    assert_eq!(cap, 2);
    let source = RustSource::parse("crates/x/src/a.rs", "fn a() {}\nfn b() {}\nfn c() {}\n");
    let findings = production_file_size(&source, cap);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].line, 3);
}

#[test]
fn rule_g_flags_custom_scratch_dir_implementations_in_production_code() {
    let planted = "struct ScratchDirectory(PathBuf);
                   impl Drop for ScratchDirectory {
    fn drop(&mut self) {}
}
                   pub struct ScratchDir(PathBuf);
";
    assert_eq!(lines(single_scratch_dir, planted), vec![1, 2, 5]);

    let canonical = RustSource::parse("crates/sace-host/src/scratch.rs", planted);
    assert!(single_scratch_dir(&canonical).is_empty());

    let clean = "pub(crate) struct ScratchDir(sace_host::ScratchDir);
                 #[cfg(test)]
mod tests {
    struct Scratch(PathBuf);
    impl Drop for Scratch { fn drop(&mut self) {} }
}
";
    assert_eq!(lines(single_scratch_dir, clean), Vec::<usize>::new());
}

#[test]
fn rule_h_flags_ad_hoc_tls_and_http1_clients_outside_http_client() {
    let planted = "fn c() {
    let _ = rustls::ClientConfig::builder();
                       let _ = ClientConfig::builder_with_provider(p);
                       let _ = hyper::client::conn::http1::handshake(io);
}
";
    assert_eq!(lines(single_http_client, planted), vec![2, 3, 4]);

    let canonical = RustSource::parse("crates/sace-server/src/http_client.rs", planted);
    assert!(single_http_client(&canonical).is_empty());

    let clean = "// ClientConfig::builder in comment is fine
                 #[cfg(test)]
mod tests {
    fn t() { let _ = ClientConfig::builder(); let _ = http1::handshake(io); }
}
";
    assert_eq!(lines(single_http_client, clean), Vec::<usize>::new());
}

#[test]
fn rule_i_flags_direct_python3_calls_outside_host() {
    let source = r##"
sace_host::command("python3");
sace_host :: program_command(
    /* interpreter */ r#"python3"#, cwd);
sace_host::resolve_program("python3", env);
other::command("python3");
sace_host::python_command(None);
// sace_host::command("python3");
let sample = "sace_host::command(\"python3\")";
#[cfg(test)]
fn probe() { sace_host::command("python3"); }
"##;
    assert_eq!(lines(hardcoded_python, source), vec![2, 3, 5]);
    let host = RustSource::parse("crates/sace-host/src/program.rs", source);
    assert!(hardcoded_python(&host).is_empty());
}

#[test]
fn rule_j_flags_raw_calls_in_rest_production() {
    let source = r#"
fn canonical_repo_root(path: &Path) {
    sace_host::validate_lexical_path(path);
    sace_host::canonical_plain(path);
}
fn handler() {
    std::fs::canonicalize(path);
    fs::canonicalize(path);
    path
        .canonicalize();
    sace_host::canonical_plain(path);
    canonical_plain(path);
    canonical_repo_root(path);
    let example = "path.canonicalize()";
}
#[cfg(test)]
fn fixture() {
    path.canonicalize();
    sace_host::canonical_plain(path);
}
"#;
    let findings = |path| {
        raw_rest_canonicalize(&RustSource::parse(path, source))
            .into_iter()
            .map(|finding| finding.line)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        findings("crates/sace-server/src/rest.rs"),
        vec![7, 8, 10, 11, 12]
    );
    assert_eq!(
        findings("crates/sace-server/src/rest/upload_stream.rs"),
        vec![7, 8, 10, 11, 12]
    );
    assert!(findings("crates/sace-server/src/rest_client.rs").is_empty());
}

#[test]
fn rule_k_flags_ungated_unix_programs_even_in_tests() {
    let source = r#"
#[cfg(test)]
mod tests {
    fn probe() {
        TestRunSpec::new("cat", args);
        TestRunSpec :: new(
            "sleep", args);
    }
    #[cfg(all(test, any(unix, windows)))]
    fn either() { TestRunSpec::new("env", args); }
    #[cfg(unix)] fn gated() {} fn sibling() { TestRunSpec::new("sh", args); }
    #[cfg(all(test, unix))]
    fn unix_only() { TestRunSpec::new("sh", args); }
    mod nested {
        #![cfg(unix)]
        fn unix_only() { TestRunSpec::new("cat", args); }
    }
    fn portable() { TestRunSpec::new("cargo", args); }
}
"#;
    assert_eq!(lines(unix_test_commands, source), vec![5, 6, 10, 11]);
    let integration = "#![cfg(unix)]\nfn child() { TestRunSpec::new(\"env\", args); }";
    assert!(lines(unix_test_commands, integration).is_empty());
    let (_, modules) = unix_scope("#[cfg(unix)]\nmod unix_tests;\nmod portable;");
    assert_eq!(modules, vec!["unix_tests"]);
}

#[test]
fn rule_m_enforces_workspace_crate_taxonomy() {
    let repo = sace_host::ScratchDir::new("sace-rule-m").unwrap();
    for (dir, pkg) in [
        ("sace-sgp", "sace-sgp"),
        ("sace-adapter-go", "sace-adapter-go"),
        ("sace-store-sqlite", "sace-store-sqlite"),
    ] {
        let p = repo.path().join("crates").join(dir);
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(
            p.join("Cargo.toml"),
            format!("[package]\nname = \"{pkg}\"\n"),
        )
        .unwrap();
    }
    assert!(workspace_crate_taxonomy(repo.path()).unwrap().is_empty());

    let unregistered = repo.path().join("crates/sace-extra");
    std::fs::create_dir_all(&unregistered).unwrap();
    std::fs::write(
        unregistered.join("Cargo.toml"),
        "[package]\nname = \"sace-extra\"\n",
    )
    .unwrap();
    let mismatch = repo.path().join("crates/sace-engine");
    std::fs::create_dir_all(&mismatch).unwrap();
    std::fs::write(
        mismatch.join("Cargo.toml"),
        "[package]\nname = \"wrong-name\"\n",
    )
    .unwrap();
    let errors = workspace_crate_taxonomy(repo.path()).unwrap();
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(
        errors
            .iter()
            .any(|e| e.contains("outside the registered taxonomy"))
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("does not match directory"))
    );
}

#[test]
fn rule_n_enforces_test_cache_sidecar_and_engine_purity() {
    let sidecar_src = r##"
// Mentions `<repo>.test-cache.db` in a comment only (allowed).
fn leak(p: &std::path::Path) -> std::path::PathBuf {
    p.with_file_name("repo.test-cache.db")
}
fn raw_leak() -> &'static str {
    r#"foo.test-cache.db"#
}
#[cfg(test)]
fn fixture() {
    let _ = "repo.test-cache.db";
}
"##;
    let findings = |path: &str, src: &str| {
        test_cache_boundary(&RustSource::parse(path, src))
            .into_iter()
            .map(|f| (f.line, f.key))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        findings("crates/sace-server/src/cli/cache.rs", sidecar_src),
        vec![
            (4, ".test-cache.db".to_string()),
            (7, ".test-cache.db".to_string()),
        ]
    );
    assert!(findings("crates/sace-store-sqlite/src/test_cache.rs", sidecar_src).is_empty());

    let env_src = r#"
// SACE_TEST_CACHE_MAX_BYTES in a comment is allowed.
fn impure() -> Option<String> {
    std::env::var("SACE_TEST_CACHE_MAX_BYTES").ok()
}
const TTL_ENV: &'static str = "SACE_TEST_CACHE_TTL_SECS";
#[cfg(test)]
fn env_fixture() {
    let _ = "SACE_TEST_CACHE_MAX_ENTRIES";
}
"#;
    assert_eq!(
        findings("crates/sace-engine/src/store/test_cache.rs", env_src),
        vec![
            (4, "SACE_TEST_CACHE_".to_string()),
            (6, "SACE_TEST_CACHE_".to_string()),
        ]
    );
    assert!(findings("crates/sace-store-sqlite/src/test_cache.rs", env_src).is_empty());
    assert!(findings("crates/sace-server/src/cli/cache.rs", env_src).is_empty());
}

#[test]
fn rule_o_flags_validation_hints_default_spread() {
    let bad = r#"
fn forward(hints: ValidationHints) -> ValidationHints {
    let direct = ValidationHints {
        advisory: hints.advisory,
        ..ValidationHints::default()
    };
    let qualified = ValidationHints {
        advisory: hints.advisory,
        ..sace_engine::ValidationHints::default()
    };
    let via_default = ValidationHints {
        advisory: hints.advisory,
        ..Default::default()
    };
    // ..ValidationHints::default() in a comment is allowed.
    let _text = "..ValidationHints::default()";
    let ok = ValidationHints {
        advisory: hints.advisory,
        ..hints.clone()
    };
    let plain_default = sace_engine::ValidationHints::default();
    let _ = (direct, qualified, via_default, ok, plain_default);
    hints
}
#[cfg(test)]
fn fixture(hints: ValidationHints) -> ValidationHints {
    ValidationHints {
        advisory: hints.advisory,
        ..ValidationHints::default()
    }
}
"#;
    let flagged = |path: &str| {
        validation_hints_default_spread(&RustSource::parse(path, bad))
            .into_iter()
            .map(|f| f.line)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        flagged("crates/sace-adapter-md/src/overlay.rs"),
        vec![5, 9, 13]
    );
    assert_eq!(
        flagged("crates/sace-engine/src/router/adapter_impl.rs"),
        vec![5, 9, 13]
    );
    assert_eq!(
        flagged("crates/sace-server/src/hot_swap.rs"),
        vec![5, 9, 13]
    );
    assert!(flagged("crates/sace-engine/src/commit/baseline.rs").is_empty());
    assert!(flagged("crates/sace-server/src/cli/mod.rs").is_empty());
}

//! Adapter-level unit tests (import -> symbols, ids, contracts, projection, validation,
//! `parse_symbol`) on fixtures and on this repository's own config files.

use super::*;
use infra::Infra;
use std::fs;
use std::path::PathBuf;

/// Real config files of this repository that must import losslessly and validate cleanly.
const REPO_FILES: [&str; 35] = [
    "Cargo.toml",
    "deny.toml",
    "clippy.toml",
    "rustfmt.toml",
    "rust-toolchain.toml",
    "mutants.toml",
    ".cargo/config.toml",
    ".config/nextest.toml",
    "proofs/lakefile.toml",
    "proofs/lake-manifest.json",
    "xtask/Cargo.toml",
    "fuzz/Cargo.toml",
    "crates/sace-model/Cargo.toml",
    "crates/sace-engine/Cargo.toml",
    "crates/sace-mcp/Cargo.toml",
    "crates/sace-server/Cargo.toml",
    "crates/sace-adapter-config/Cargo.toml",
    "crates/sace-engine/clippy.toml",
    "adapters/rs/Cargo.toml",
    "adapters/ts/package.json",
    "adapters/ts/tsconfig.json",
    "adapters/php/composer.json",
    "models/package.json",
    "adapters/php/tests/fixtures/laravel-app/composer.json",
    ".github/workflows/ci.yml",
    ".github/ISSUE_TEMPLATE/bug_report.yml",
    ".github/ISSUE_TEMPLATE/feature_request.yml",
    ".github/ISSUE_TEMPLATE/config.yml",
    "models/check.sh",
    ".gitignore",
    "adapters/php/.gitignore",
    "adapters/py/.gitignore",
    "adapters/rs/.gitignore",
    "fuzz/.gitignore",
    "models/.gitignore",
];

fn fixture(name: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sace-config-unit-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    for (rel, text) in files {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    dir
}

fn projected(snap: &Snapshot, path: &str) -> String {
    let cid = &snap
        .containers
        .values()
        .find(|c| c.path_meta == path)
        .unwrap()
        .container_id;
    ConfigAdapter.project_container(snap, cid).unwrap().files[path].clone()
}

#[test]
fn repo_config_files_round_trip_and_validate_with_zero_false_positives() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let rels: Vec<String> = REPO_FILES.iter().map(ToString::to_string).collect();
    let snap = ConfigAdapter
        .import_files(root.to_str().unwrap(), &rels)
        .unwrap();
    assert_eq!(
        snap.containers.len(),
        REPO_FILES.len(),
        "every listed repo file is imported"
    );
    for rel in REPO_FILES {
        let disk = fs::read_to_string(root.join(rel)).unwrap();
        assert_eq!(projected(&snap, rel), disk, "{rel}: byte-exact projection");
        let ctr = snap
            .containers
            .values()
            .find(|c| c.path_meta == rel)
            .unwrap();
        assert!(
            ctr.members
                .iter()
                .all(|m| snap.symbols[m].kind != "document"),
            "{rel}: partitioned into symbols, not one fallback document"
        );
    }
    assert_eq!(
        ConfigAdapter.validate_scoped(
            &snap,
            &snap.live_symbols().map(|(id, _)| id.clone()).collect()
        ),
        Ok(())
    );
    let deps = snap
        .live_symbols()
        .map(|(_, sv)| sv)
        .filter(|sv| sv.display_name == "[dependencies]" || sv.display_name == "[dev-dependencies]")
        .count();
    assert!(
        deps >= 4,
        "Cargo.toml dependency tables are separate symbols ({deps})"
    );
}

#[test]
fn fixture_import_ids_kinds_contracts_and_fallbacks() {
    let pkg = "{\n  \"name\": \"demo\",\n  \"scripts\": {\n    \"build\": \"tsc\"\n  },\n  \"private\": true\n}\n";
    let cargo = "# Demo crate\n[package]\nname = \"demo\"\n\n[dependencies]\nserde = \"1\"\n\n[dev-dependencies]\nproptest = \"1\"\n";
    let ts = "{\n  // strict\n  \"compilerOptions\": { \"strict\": true, },\n}\n";
    let broken = "{\"a\": 1,, }\n";
    let dir = fixture(
        "import",
        &[
            ("package.json", pkg),
            ("Cargo.toml", cargo),
            ("tsconfig.json", ts),
            ("broken.json", broken),
            ("empty.toml", ""),
            ("package-lock.json", "{}"),
            ("notes.txt", "x"),
        ],
    );
    let snap = ConfigAdapter.import_repo(dir.to_str().unwrap()).unwrap();
    let paths: Vec<&str> = snap
        .containers
        .values()
        .map(|c| c.path_meta.as_str())
        .collect();
    assert_eq!(paths.len(), 5, "lockfile and .txt are skipped: {paths:?}");
    for (rel, text) in [
        ("package.json", pkg),
        ("Cargo.toml", cargo),
        ("tsconfig.json", ts),
        ("broken.json", broken),
        ("empty.toml", ""),
    ] {
        assert_eq!(projected(&snap, rel), text, "{rel}");
    }
    let sym = |id: &str| {
        snap.symbols
            .get(id)
            .unwrap_or_else(|| panic!("no {id}: {:?}", snap.symbols.keys()))
    };
    let id = |path: &str, tail: &str| {
        let hash = sace_model::sha256_hex(path.as_bytes());
        format!("sym_cfg_{hash}__{tail}")
    };
    let scripts = sym(&id("package.json", "scripts"));
    assert_eq!(
        (scripts.kind.as_str(), scripts.namespace.as_str()),
        ("key", "config")
    );
    assert_eq!(scripts.contract.surface, "json scripts: object");
    assert_eq!(
        sym(&id("package.json", "private")).contract.surface,
        "json private: bool"
    );
    let deps = sym(&id("Cargo.toml", "dependencies"));
    assert_eq!(deps.display_name, "[dependencies]");
    assert_eq!(deps.body, "[dependencies]\nserde = \"1\"\n\n");
    assert_eq!(deps.contract.surface, "toml dependencies: table");
    assert_eq!(sym(&id("Cargo.toml", "package")).doc, "Demo crate");
    assert_eq!(sym(&id("tsconfig.json", "compileroptions")).doc, "strict");
    assert_eq!(sym(&id("broken.json", "document")).kind, "document");
    let empty = snap
        .containers
        .values()
        .find(|c| c.path_meta == "empty.toml")
        .unwrap();
    assert!(empty.members.is_empty());
    // The broken file is reported (fail-closed); the valid ones are clean.
    let err = ConfigAdapter
        .validate_scoped(
            &snap,
            &snap.live_symbols().map(|(id, _)| id.clone()).collect(),
        )
        .unwrap_err();
    assert_eq!(err.len(), 1, "{err:?}");
    assert_eq!(err[0].symbol_id, id("broken.json", "document"));
    assert!(err[0].message.contains("`broken.json` line 1"), "{err:?}");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn parse_symbol_infers_kind_and_name_from_the_body_alone() {
    let cases = [
        (
            "[dev-dependencies]\nfoo = \"1\"\n",
            "table",
            "[dev-dependencies]",
        ),
        (
            "# comment\n[[bin]]\nname = \"x\"\n",
            "array_table",
            "[[bin]]",
        ),
        ("[ profile . \"dev\" ]\n", "table", "[profile.dev]"),
        ("[*.md]\nindent_size = 2\n", "section", "[*.md]"),
        ("  // why\n  \"build\": \"tsc\",\n", "key", "build"),
        ("\"a\\\"b\": 1\n", "key", "a\"b"),
        ("version.workspace = true\n", "key", "version.workspace"),
        ("{\n", "preamble", "(preamble)"),
        ("}\n", "epilogue", "(epilogue)"),
        ("# CI\nname: CI\n", "key", "name"),
        ("jobs:\n", "key", "jobs"),
        ("---\n", "separator", "---"),
        ("- a\n- b\n", "document", "(document)"),
        (
            "# Build\nFROM rust:1 AS builder\nRUN x\n",
            "stage",
            "builder",
        ),
        ("## Build\nbuild: deps\n\tcargo build\n", "target", "build"),
        ("# Say hi\ngreet() {\n  echo hi\n}\n", "function", "greet"),
        ("function cleanup {\n}\n", "function", "cleanup"),
        (
            "# DB\nexport DATABASE_URL=postgres://x\n",
            "key",
            "DATABASE_URL",
        ),
        ("# Rust\ntarget/\n", "section", "Rust"),
        ("node_modules/\n", "section", "node_modules/"),
        ("# only a comment\n", "section", "only a comment"),
    ];
    for (body, kind, name) in cases {
        let p = ConfigAdapter.parse_symbol(body).unwrap();
        assert!(p.ok, "{body:?}: {p:?}");
        assert_eq!(
            (p.kind.as_deref(), p.display_name.as_deref()),
            (Some(kind), Some(name)),
            "{body:?}"
        );
        assert_eq!(p.namespace.as_deref(), Some("config"));
    }
    let nested = ConfigAdapter
        .parse_symbol("  build:\n    runs-on: x\n")
        .unwrap();
    assert_eq!(
        (nested.display_name.as_deref(), nested.namespace),
        (Some("build"), None),
        "nested YAML key"
    );
    for body in ["", "\n\n", "\"open: 1\n"] {
        let p = ConfigAdapter.parse_symbol(body).unwrap();
        assert!(!p.ok && p.syntax_error.is_some(), "{body:?}: {p:?}");
    }
}

#[test]
fn language_for_path_and_formats() {
    let a = ConfigAdapter;
    for (path, fmt) in [
        ("a/b/package.json", Some(Format::Json)),
        ("x.jsonc", Some(Format::Jsonc)),
        ("tsconfig.build.json", Some(Format::Jsonc)),
        ("Cargo.toml", Some(Format::Toml)),
        (".github/workflows/ci.yml", Some(Format::Yaml)),
        ("compose.yaml", Some(Format::Yaml)),
        ("Dockerfile", Some(Format::Infra(Infra::Dockerfile))),
        ("api.Dockerfile", Some(Format::Infra(Infra::Dockerfile))),
        ("Dockerfile.dev", Some(Format::Infra(Infra::Dockerfile))),
        ("Makefile", Some(Format::Infra(Infra::Makefile))),
        ("GNUmakefile", Some(Format::Infra(Infra::Makefile))),
        ("scripts/check.sh", Some(Format::Infra(Infra::Shell))),
        ("x.bash", Some(Format::Infra(Infra::Shell))),
        (".env.example", Some(Format::Infra(Infra::Dotenv))),
        (".env", None),
        ("sub/.gitignore", Some(Format::Infra(Infra::Gitignore))),
        (".editorconfig", Some(Format::Infra(Infra::Editorconfig))),
        ("package-lock.json", None),
        ("main.rs", None),
    ] {
        assert_eq!(Format::for_path(path), fmt, "{path}");
        assert_eq!(a.language_for_path(path).is_some(), fmt.is_some(), "{path}");
    }
    assert_eq!(a.language(), LANGUAGE);
    assert!(
        a.impacted(&Snapshot::default(), &"x".to_string())
            .is_empty()
    );
}

#[test]
fn hostile_mutations_never_panic_and_always_partition_losslessly() {
    let samples: [(&str, &str); 10] = [
        (
            "a.json",
            "{\n  \"a\": [1, {\"b\": \"\\u00e9\"}],\n  // c\n  \"d\": null\n}\n",
        ),
        ("tsconfig.json", "{ /* x */ \"a\": 1, \"b\": [true,], }\n"),
        (
            "a.toml",
            "# h\nk = \"v\"\n[t]\na = [1, { b = 'c' }]\ns = \"\"\"\nx\"\"\"\n[[arr]]\nd = 1979-05-27T07:32:00Z\n",
        ),
        (
            "a.yml",
            "a: &x 1\nb:\n  - *x\n  - {c: \"d\", e: [f]}\njobs:\n  j:\n    run: |\n      echo é\n---\n- z\n",
        ),
        (
            "Dockerfile",
            "ARG A=1\nFROM a AS b\nRUN x \\\n  y\nRUN <<EOF\nz\nEOF\nFROM b\n",
        ),
        (
            "Makefile",
            "V = 1\nall: x\n\techo $(V)\nifeq (a,b)\nx:\n\ty\nendif\n",
        ),
        (
            "a.sh",
            "#!/bin/sh\nf() {\n  echo \"$(g '}')\" ${x:-y}\n  cat <<-E\n\t}\n\tE\n}\nf\n",
        ),
        (".env.example", "# c\nA=1\nexport B=\"x\ny\"\n"),
        (".editorconfig", "root = true\n[*]\nindent = 2\n"),
        (
            ".github/workflows/ci.yml",
            "on: push\njobs:\n  a:\n    needs: [b, \"c\"]\n    steps:\n      - run: |\n          npm run é && cd x\n  b:\n    needs:\n      - c\n  c:\n    needs: b\n    steps:\n    - run: >\n        pnpm t\n",
        ),
    ];
    let nasty = [
        "\"", "'", "[", "]", "{", "}", "\t", "\n", ": ", "#", "\\", "é", ",", "=", "<<EOF\n",
        "---\n", "- ", "&", "*", "|", "\r\n", "\u{feff}",
    ];
    let mut checked = 0usize;
    for (path, text) in samples {
        let format = Format::for_path(path).unwrap();
        let mut variants: Vec<String> = Vec::new();
        for (i, _) in text.char_indices() {
            variants.push(text[..i].to_string());
            variants.push(text[i..].to_string());
            let junk = nasty[i % nasty.len()];
            variants.push(format!("{}{junk}{}", &text[..i], &text[i..]));
        }
        for v in variants {
            let parts = format.parts(&v);
            let joined: String = parts.iter().map(|p| &v[p.start..p.end]).collect();
            assert_eq!(joined, v, "{path}: lossless on {v:?}");
            assert!(
                parts.windows(2).all(|w| w[0].end == w[1].start),
                "{path}: contiguous on {v:?}"
            );
            let _ = format.check(&v);
            let _ = ConfigAdapter.parse_symbol(&v);
            checked += 1;
        }
    }
    // Seeded random token soups (SplitMix64), every format.
    let tokens = [
        "a", "1", " ", "  ", "\n", "\t", "\"", "'", "[", "]", "[[", "{", "}", ":", ": ", "=", ",",
        "#", "- ", "---\n", "|", ">", "&a", "*a", "!t", "\\", "<<", "EOF", "$(", "${", ")", "`",
        "é", "日本", "FROM ", "x:", "\r", "$((", "((",
    ];
    let mut state: u64 = 0x5ace_c0f1;
    let mut next = move || {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    for (path, _) in samples {
        let format = Format::for_path(path).unwrap();
        for _ in 0..2000 {
            let len = usize::try_from(next() % 40).unwrap();
            let v: String = (0..len)
                .map(|_| {
                    tokens[usize::try_from(next() % u64::try_from(tokens.len()).unwrap()).unwrap()]
                })
                .collect();
            let parts = format.parts(&v);
            let joined: String = parts.iter().map(|p| &v[p.start..p.end]).collect();
            assert_eq!(joined, v, "{path}: lossless on {v:?}");
            let _ = format.check(&v);
            let _ = ConfigAdapter.parse_symbol(&v);
            checked += 1;
        }
    }
    assert!(checked > 10_000, "{checked}");
}

/// `(target display name @ target path, edge kind)` of every edge of the job `job` in `path`.
fn job_refs(snap: &Snapshot, path: &str, job: &str) -> BTreeSet<(String, EdgeKind)> {
    let in_path = |sv: &SymbolVersion| {
        snap.containers
            .get(&sv.container_id)
            .map(|c| c.path_meta.clone())
            .unwrap_or_default()
    };
    let sv = snap
        .live_symbols()
        .map(|(_, sv)| sv)
        .find(|sv| sv.namespace == "jobs" && sv.display_name == job && in_path(sv) == path)
        .unwrap_or_else(|| panic!("no job `{job}` in `{path}`"));
    sv.refs
        .iter()
        .map(|e| {
            let to = &snap.symbols[&e.to];
            (
                format!("{}@{}", to.display_name, in_path(to)),
                e.kind.clone(),
            )
        })
        .collect()
}

#[test]
fn repo_ci_workflow_jobs_link_needs_and_package_scripts() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let rels: Vec<String> = REPO_FILES.iter().map(ToString::to_string).collect();
    let snap = ConfigAdapter
        .import_files(root.to_str().unwrap(), &rels)
        .unwrap();
    let ci = ".github/workflows/ci.yml";
    let changes = BTreeSet::from([(format!("changes@{ci}"), EdgeKind::References)]);
    let ts_adapter_refs = BTreeSet::from([(
        "scripts@adapters/ts/package.json".to_string(),
        EdgeKind::Calls,
    )]);
    assert_eq!(job_refs(&snap, ci, "lean4"), changes);
    assert_eq!(
        job_refs(&snap, ci, "quint-prep"),
        changes,
        "`npm ci` is no script"
    );
    assert_eq!(
        job_refs(&snap, ci, "quint-shard"),
        BTreeSet::from([
            (format!("changes@{ci}"), EdgeKind::References),
            (format!("quint-prep@{ci}"), EdgeKind::References),
        ]),
        "`npm ci` is no script"
    );
    assert_eq!(
        job_refs(&snap, ci, "quint"),
        BTreeSet::from([
            (format!("changes@{ci}"), EdgeKind::References),
            (format!("quint-shard@{ci}"), EdgeKind::References),
        ])
    );
    assert_eq!(job_refs(&snap, ci, "rust-build"), changes);
    assert_eq!(
        job_refs(&snap, ci, "rust-test"),
        BTreeSet::from([
            (format!("changes@{ci}"), EdgeKind::References),
            (format!("rust-build@{ci}"), EdgeKind::References),
            (
                "scripts@adapters/ts/package.json".to_string(),
                EdgeKind::Calls,
            ),
        ])
    );
    assert_eq!(
        job_refs(&snap, ci, "rust"),
        BTreeSet::from([
            (format!("changes@{ci}"), EdgeKind::References),
            (format!("rust-lint@{ci}"), EdgeKind::References),
            (format!("rust-build@{ci}"), EdgeKind::References),
            (format!("rust-test@{ci}"), EdgeKind::References),
        ])
    );
    assert_eq!(
        job_refs(&snap, ci, "windows-check"),
        BTreeSet::from([
            (format!("changes@{ci}"), EdgeKind::References),
            (
                "scripts@adapters/ts/package.json".to_string(),
                EdgeKind::Calls,
            ),
        ])
    );
    assert_eq!(job_refs(&snap, ci, "ts-adapter"), ts_adapter_refs);
    assert!(job_refs(&snap, ci, "changes").is_empty());
    for job in [
        "rust-lint",
        "rs-adapter",
        "py-adapter",
        "php-adapter",
        "fuzz-lib",
        "macos-check",
    ] {
        assert!(job_refs(&snap, ci, job).is_empty(), "{job}");
    }
    let scripts = snap
        .live_symbols()
        .find(|(_, sv)| {
            sv.display_name == "scripts"
                && snap.containers[&sv.container_id].path_meta == "adapters/ts/package.json"
        })
        .map(|(id, _)| id.clone())
        .unwrap();
    let callers: BTreeSet<String> = ConfigAdapter
        .impacted(&snap, &scripts)
        .iter()
        .map(|id| snap.symbols[id].display_name.clone())
        .collect();
    assert_eq!(
        callers,
        BTreeSet::from([
            "rust-test".into(),
            "ts-adapter".into(),
            "windows-check".into(),
        ])
    );
}

#[test]
fn workflow_run_steps_resolve_working_directories_and_workspaces() {
    let ci = concat!(
        "on: [push]\n",
        "jobs:\n",
        "  build:\n    steps:\n      - run: npm run build && npm run nope\n",
        "  web:\n    needs: [build]\n    steps:\n",
        "      - working-directory: web\n        run: |\n          npm test\n          pnpm e2e\n",
        "  tools:\n    needs:\n      - build\n      - web\n    steps:\n",
        "      - run: cd tools && yarn fmt && yarn install\n",
        "  ws:\n    steps:\n      - run: npm test --if-present\n",
        "  prefixed:\n    defaults:\n      run:\n        working-directory: web/src\n",
        "    steps:\n      - run: npm run lint && npm --prefix ../../tools run fmt\n",
    );
    let dir = fixture(
        "gha",
        &[
            (
                "package.json",
                "{\"scripts\": {\"build\": \"tsc\", \"lint\": \"x\"}}\n",
            ),
            (
                "web/package.json",
                "{\"scripts\": {\"test\": \"t\", \"e2e\": \"e\"}}\n",
            ),
            ("tools/package.json", "{\"scripts\": {\"fmt\": \"f\"}}\n"),
            (".github/workflows/ci.yml", ci),
        ],
    );
    let snap = ConfigAdapter.import_repo(dir.to_str().unwrap()).unwrap();
    let _ = fs::remove_dir_all(dir);
    let wf = ".github/workflows/ci.yml";
    let edges = |items: &[(&str, EdgeKind)]| -> BTreeSet<(String, EdgeKind)> {
        items
            .iter()
            .map(|(t, k)| ((*t).to_string(), k.clone()))
            .collect()
    };
    let job = |name: &str| job_refs(&snap, wf, name);
    assert_eq!(
        job("build"),
        edges(&[("scripts@package.json", EdgeKind::Calls)])
    );
    assert_eq!(
        job("web"),
        edges(&[
            ("build@.github/workflows/ci.yml", EdgeKind::References),
            ("scripts@web/package.json", EdgeKind::Calls),
        ])
    );
    assert_eq!(
        job("tools"),
        edges(&[
            ("build@.github/workflows/ci.yml", EdgeKind::References),
            ("web@.github/workflows/ci.yml", EdgeKind::References),
            ("scripts@tools/package.json", EdgeKind::Calls),
        ])
    );
    // The root `package.json` has no `test`: the workspace package defining it is the target.
    assert_eq!(
        job("ws"),
        edges(&[("scripts@web/package.json", EdgeKind::Calls)])
    );
    // `web/src` has no `package.json` of its own: the nearest one (`web`) lacks `lint`.
    assert_eq!(
        job("prefixed"),
        edges(&[("scripts@tools/package.json", EdgeKind::Calls)])
    );
    let all = snap.live_symbols().map(|(id, _)| id.clone()).collect();
    assert_eq!(ConfigAdapter.validate_scoped(&snap, &all), Ok(()));
}

#[test]
fn package_scripts_join_the_analysis_slice_of_jobs_that_run_package_managers() {
    let ci = "on: push\njobs:\n  build:\n    steps:\n      - run: npm run build\n  lint:\n    steps:\n      - run: cargo clippy\n";
    let dir = fixture(
        "gha-seed",
        &[
            (".github/workflows/ci.yml", ci),
            (
                "web/package.json",
                "{\n  \"scripts\": {\n    \"build\": \"tsc\"\n  }\n}\n",
            ),
        ],
    );
    let snap = ConfigAdapter.import_repo(dir.to_str().unwrap()).unwrap();
    let _ = fs::remove_dir_all(dir);
    let sym = |name: &str| {
        snap.live_symbols()
            .map(|(_, sv)| sv)
            .find(|sv| sv.display_name == name)
            .unwrap()
    };
    let patterns = ConfigAdapter.analysis_seed_patterns(sym("build"));
    assert_eq!(patterns, ["\"scripts\":"]);
    assert!(sym("scripts").body.contains(&patterns[0]));
    assert!(ConfigAdapter.analysis_seed_patterns(sym("lint")).is_empty());
}

#[test]
fn env_definitions_provide_boundary_keys() {
    let dir = fixture(
        "env_keys",
        &[
            (
                ".env.example",
                "# Stripe\nSTRIPE_KEY=sk_test_x\nexport DATABASE_URL=postgres://x\n",
            ),
            (
                "docker-compose.yml",
                "services:\n  api:\n    image: api\n    environment:\n      - STRIPE_KEY=${STRIPE_KEY}\n      - LOG_LEVEL\n  worker:\n    environment:\n      QUEUE_URL: redis://q\n      \"REGION\": eu # quoted\n    env_file: .env\n",
            ),
            (
                ".github/workflows/ci.yml",
                "on: push\nenv: { CI_FLAG: 1, OTHER: x }\njobs:\n  test:\n    runs-on: ubuntu-latest\n    env:\n      RUST_LOG: debug\n    steps:\n      - env:\n          STEP_VAR: a\n        run: cargo test\n      - name: lint\n        env: [ LINT_X=1 ]\n        run: npm run lint\n",
            ),
            (
                "Dockerfile",
                "FROM rust AS build\nENV APP_ENV=prod PORT=8080\nenv LEGACY value\nRUN make\n",
            ),
        ],
    );
    let snap = ConfigAdapter.import_repo(dir.to_str().unwrap()).unwrap();
    let mut by_path: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for sv in snap.symbols.values() {
        let path = snap.containers[&sv.container_id].path_meta.clone();
        for f in bridges::surface_facts(&sv.contract.surface) {
            assert_eq!(f.role, Role::Provides);
            by_path.entry(path.clone()).or_default().insert(f.key);
        }
    }
    let keys = |p: &str| -> Vec<String> {
        by_path
            .get(p)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .collect()
    };
    assert_eq!(keys(".env.example"), ["env:DATABASE_URL", "env:STRIPE_KEY"]);
    assert_eq!(
        keys("docker-compose.yml"),
        [
            "env:LOG_LEVEL",
            "env:QUEUE_URL",
            "env:REGION",
            "env:STRIPE_KEY"
        ]
    );
    assert_eq!(
        keys(".github/workflows/ci.yml"),
        [
            "env:CI_FLAG",
            "env:LINT_X",
            "env:OTHER",
            "env:RUST_LOG",
            "env:STEP_VAR"
        ]
    );
    assert_eq!(
        keys("Dockerfile"),
        ["env:APP_ENV", "env:LEGACY", "env:PORT"]
    );
    // The variable's own symbol carries exactly its key, after the unchanged native surface.
    let stripe = snap
        .symbols
        .values()
        .find(|sv| sv.display_name == "STRIPE_KEY" && sv.contract.surface.starts_with("dotenv"))
        .unwrap();
    assert_eq!(
        stripe.contract.surface,
        "dotenv STRIPE_KEY: string\nprovides env:STRIPE_KEY"
    );
    // Non-env YAML and hostile shapes yield nothing (and never panic).
    assert!(env_provides(Format::Yaml, "x", "name: env:\nenvironment: prod\n").is_empty());
    for hostile in [
        "env:\n",
        "- env:\n-",
        "environment:\n  - =\n  - :\n",
        "env: {",
        "env: [,,]",
    ] {
        let _ = env_provides(Format::Yaml, "x", hostile);
    }
}

#[test]
fn standalone_import_files_honours_git_excludes_like_import_repo() {
    let root =
        std::env::temp_dir().join(format!("sace-config-ignore-parity-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    for dir in ["conf", "sub", "tmp", "node_modules/pkg"] {
        fs::create_dir_all(root.join(dir)).unwrap();
    }
    let git = sace_host::command("git")
        .args(["init", "-q"])
        .current_dir(&root)
        .status();
    assert!(git.unwrap().success());
    let files = [
        "app.json",
        "conf/keep.yaml",
        "conf/drop.yaml",
        "sub/hidden.toml",
        "sub/shown.toml",
        "excluded.json",
        "tmp/t.json",
        "node_modules/pkg/package.json",
    ];
    for file in files {
        fs::write(root.join(file), "{}\n").unwrap();
    }
    fs::write(
        root.join(".gitignore"),
        "conf/*.yaml\n!conf/keep.yaml\ntmp/\n",
    )
    .unwrap();
    fs::write(root.join("sub/.gitignore"), "hidden.toml\n").unwrap();
    fs::write(root.join(".git/info/exclude"), "excluded.json\n").unwrap();
    let repo = root.to_str().unwrap();
    let paths = |snap: &Snapshot| -> BTreeSet<String> {
        snap.containers
            .values()
            .map(|container| container.path_meta.clone())
            .collect()
    };
    let expected: BTreeSet<String> = [
        ".gitignore",
        "app.json",
        "conf/keep.yaml",
        "sub/.gitignore",
        "sub/shown.toml",
    ]
    .map(String::from)
    .into();
    let requested: Vec<String> = files
        .into_iter()
        .chain([".gitignore", "sub/.gitignore"])
        .map(String::from)
        .collect();
    assert_eq!(paths(&ConfigAdapter.import_repo(repo).unwrap()), expected);
    assert_eq!(
        paths(&ConfigAdapter.import_files(repo, &requested).unwrap()),
        expected
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn import_is_identical_across_worker_counts() {
    // Give each test process its own environment.
    const CHILD: &str = "SACE_IMPORT_DETERMINISM_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let mut files: Vec<_> = (0..11)
            .map(|i| {
                (
                    format!("settings-{i:02}.toml"),
                    "[tool]\nenabled = true\n".into(),
                )
            })
            .collect();
        files.insert(0, (
            ".github/workflows/ci.yml".into(),
            "jobs:\n  build:\n    runs-on: ubuntu-latest\n  test:\n    needs: build\n    runs-on: ubuntu-latest\n".into(),
        ));
        let loaded = sace_host::Loaded {
            files,
            ..Default::default()
        };
        let snapshot = ConfigAdapter::import_loaded(&loaded).unwrap();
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

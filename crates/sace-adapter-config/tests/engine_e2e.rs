//! `CommitEngine` integration tests for the config adapter: byte-exact import, concurrent edits
//! of different symbols of one file (`Cargo.toml` tables, `package.json` keys), fail-closed
//! rejection of invalid edits, JSON comma normalisation on delete / create, and two CI jobs /
//! two Dockerfile stages edited concurrently; GitHub Actions job `needs` validation and
//! `callers` edges across workflow jobs and `package.json` scripts.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design"
)]

use sace_adapter_config::{ConfigAdapter, LANGUAGE, json};
use sace_engine::commit::SymbolPlacement;
use sace_engine::{CommitEngine, CommitError, LanguageAdapter, MemoryStore, ObjectStore, TxId};
use sace_model::{Contract, Diagnostic, Snapshot, SymbolVersion};
use std::collections::BTreeSet;
use std::fs;

/// An in-memory SACE repository imported from fixture files through [`ConfigAdapter`].
struct Repo {
    store: MemoryStore,
    engine: CommitEngine,
    adapter: ConfigAdapter,
}

impl Repo {
    const CARGO_TOML: &'static str = "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n# Runtime dependencies.\n[dependencies]\nserde = \"1\"\n\n[dev-dependencies]\nproptest = \"1\"\n\n[lints]\nworkspace = true\n";
    const PACKAGE_JSON: &'static str = "{\n  \"name\": \"demo\",\n  \"version\": \"1.0.0\",\n  \"scripts\": {\n    \"build\": \"tsc\"\n  },\n  \"private\": true\n}\n";
    const CI_YML: &'static str = "name: CI\non:\n  push:\n    branches: [main]\njobs:\n  # Compile.\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cargo build\n\n  test:\n    runs-on: ubuntu-latest\n    steps:\n      - run: cargo test\n";
    const DOCKERFILE: &'static str = "ARG RUST=1.96\nFROM rust:${RUST} AS builder\nRUN cargo build --release\n\nFROM debian:bookworm-slim AS runtime\nCOPY --from=builder /app /app\nCMD [\"/app\"]\n";
    const FILES: [(&'static str, &'static str); 4] = [
        ("Cargo.toml", Self::CARGO_TOML),
        ("package.json", Self::PACKAGE_JSON),
        (".github/workflows/ci.yml", Self::CI_YML),
        ("Dockerfile", Self::DOCKERFILE),
    ];

    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("sace-config-e2e-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for (rel, text) in Self::FILES {
            let path = dir.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let adapter = ConfigAdapter;
        let snap = adapter.import_repo(dir.to_str().unwrap()).unwrap();
        let _ = fs::remove_dir_all(&dir);
        let (store, _) = MemoryStore::init_with_root(snap, "main");
        Self {
            store,
            engine: CommitEngine::new(4),
            adapter,
        }
    }

    fn head(&self) -> Snapshot {
        self.store.head_snapshot("main").unwrap().1
    }

    fn sym(&self, path: &str, display: &str) -> SymbolVersion {
        let head = self.head();
        head.live_symbols()
            .map(|(_, sv)| sv)
            .find(|sv| {
                sv.display_name == display
                    && head
                        .containers
                        .get(&sv.container_id)
                        .is_some_and(|c| c.path_meta == path)
            })
            .cloned()
            .unwrap_or_else(|| panic!("no symbol `{display}` in `{path}`"))
    }

    fn begin(&mut self, agent: &str) -> TxId {
        self.engine
            .begin_tx(&mut self.store, agent, "main")
            .unwrap()
    }

    /// Stage `from` -> `to` inside one symbol's body.
    fn edit(&mut self, tx: TxId, path: &str, display: &str, from: &str, to: &str) {
        let mut sv = self.sym(path, display);
        assert!(
            sv.body.contains(from),
            "`{from}` not in {display}: {}",
            sv.body
        );
        sv.body = sv.body.replacen(from, to, 1);
        sv.rehash();
        self.engine
            .stage_write(&self.store, &self.adapter, tx, sv, BTreeSet::new())
            .unwrap();
    }

    /// Stage a new symbol with `body` right before the symbol `before` of `path`.
    fn create(&mut self, tx: TxId, path: &str, before: &str, display: &str, body: &str) {
        let anchor = self.sym(path, before);
        let mut sv = SymbolVersion {
            symbol_id: format!("sym_new_{display}"),
            alive: true,
            language: LANGUAGE.into(),
            kind: "key".into(),
            display_name: display.into(),
            namespace: "config".into(),
            container_id: anchor.container_id.clone(),
            parent_id: None,
            visibility: "public".into(),
            body: body.into(),
            doc: String::new(),
            contract: Contract::new(LANGUAGE, ""),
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
        self.engine
            .stage_create_symbol_placed(
                &self.store,
                &self.adapter,
                tx,
                sv,
                None,
                &SymbolPlacement::Before(anchor.symbol_id),
            )
            .unwrap();
    }

    fn delete(&mut self, tx: TxId, path: &str, display: &str) {
        let sv = self.sym(path, display).deleted();
        self.engine
            .stage_write(&self.store, &self.adapter, tx, sv, BTreeSet::new())
            .unwrap();
    }

    fn commit(&mut self, tx: TxId) -> Result<(), Vec<Diagnostic>> {
        match self.engine.commit(&mut self.store, &self.adapter, tx) {
            Ok(_) => Ok(()),
            Err(CommitError::ValidationFailed(d)) => {
                let _ = self.engine.abort(&mut self.store, tx);
                Err(d)
            }
            Err(e) => panic!("unexpected commit error: {e}"),
        }
    }

    /// One-shot tx replacing `from` with `to` in one symbol.
    fn try_edit(
        &mut self,
        path: &str,
        display: &str,
        from: &str,
        to: &str,
    ) -> Result<(), Vec<Diagnostic>> {
        let tx = self.begin("agent");
        self.edit(tx, path, display, from, to);
        self.commit(tx)
    }

    fn projected(&self, path: &str) -> String {
        let head = self.head();
        let cid = head
            .containers
            .values()
            .find(|c| c.path_meta == path)
            .unwrap()
            .container_id
            .clone();
        self.adapter.project_container(&head, &cid).unwrap().files[path].clone()
    }
}

/// GitHub Actions fixtures and `callers` (the engine's reverse-edge query, as `sace-sgp` runs it).
impl Repo {
    const GHA_YML: &'static str = "on: push\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps:\n      - run: npm run build\n\n  test:\n    runs-on: ubuntu-latest\n    defaults:\n      run:\n        working-directory: adapters/ts\n    steps:\n      - run: npm ci && npm test\n\n  deploy:\n    needs: build\n    runs-on: ubuntu-latest\n";
    const GHA_FILES: [(&'static str, &'static str); 3] = [
        (
            "package.json",
            "{\n  \"name\": \"root\",\n  \"scripts\": {\n    \"build\": \"tsc\"\n  }\n}\n",
        ),
        (
            "adapters/ts/package.json",
            "{\n  \"name\": \"ts\",\n  \"scripts\": {\n    \"test\": \"node --test\"\n  }\n}\n",
        ),
        (".github/workflows/ci.yml", Self::GHA_YML),
    ];

    /// A repository imported from the GitHub Actions fixture files.
    fn gha(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("sace-config-e2e-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for (rel, text) in Self::GHA_FILES {
            let path = dir.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let adapter = ConfigAdapter;
        let snap = adapter.import_repo(dir.to_str().unwrap()).unwrap();
        let _ = fs::remove_dir_all(&dir);
        let (store, _) = MemoryStore::init_with_root(snap, "main");
        Self {
            store,
            engine: CommitEngine::new(4),
            adapter,
        }
    }

    /// Display names of the live symbols whose resolved edges point at `display` in `path`.
    fn callers(&self, path: &str, display: &str) -> BTreeSet<String> {
        let target = self.sym(path, display).symbol_id;
        let head = self.head();
        self.store
            .reverse_callers_in_snapshot(&head.snapshot_id, &target)
            .unwrap()
            .iter()
            .map(|id| head.symbols[id].display_name.clone())
            .collect()
    }
}

#[test]
fn import_projects_byte_exact_with_one_symbol_per_table_and_key() {
    let repo = Repo::new("import");
    for (path, text) in Repo::FILES {
        assert_eq!(
            repo.projected(path),
            text,
            "byte-exact round trip of {path}"
        );
    }
    let deps = repo.sym("Cargo.toml", "[dependencies]");
    assert_eq!(
        deps.body,
        "# Runtime dependencies.\n[dependencies]\nserde = \"1\"\n\n"
    );
    assert_eq!(deps.doc, "Runtime dependencies.");
    assert_ne!(
        deps.symbol_id,
        repo.sym("Cargo.toml", "[dev-dependencies]").symbol_id
    );
    assert_eq!(
        repo.sym("package.json", "scripts").contract.surface,
        "json scripts: object"
    );
    let head = repo.head();
    let all: BTreeSet<String> = head.live_symbols().map(|(id, _)| id.clone()).collect();
    assert_eq!(repo.adapter.validate_scoped(&head, &all), Ok(()));
}

#[test]
fn concurrent_edits_to_dependencies_and_dev_dependencies_both_land() {
    let mut repo = Repo::new("cargo");
    let t1 = repo.begin("agent-1");
    let t2 = repo.begin("agent-2");
    repo.edit(
        t1,
        "Cargo.toml",
        "[dependencies]",
        "serde = \"1\"\n",
        "serde = \"1\"\nanyhow = \"1\"\n",
    );
    repo.edit(
        t2,
        "Cargo.toml",
        "[dev-dependencies]",
        "proptest = \"1\"\n",
        "proptest = \"1\"\ninsta = \"1\"\n",
    );
    repo.commit(t1).unwrap();
    repo.commit(t2).unwrap();
    let text = repo.projected("Cargo.toml");
    assert_eq!(
        text,
        Repo::CARGO_TOML
            .replace("serde = \"1\"\n", "serde = \"1\"\nanyhow = \"1\"\n")
            .replace("proptest = \"1\"\n", "proptest = \"1\"\ninsta = \"1\"\n")
    );
    assert!(sace_adapter_config::toml::check(&text).is_empty());
}

#[test]
fn json_delete_last_and_create_member_keep_commas_valid() {
    let mut repo = Repo::new("commas");
    let tx = repo.begin("agent");
    repo.delete(tx, "package.json", "private");
    repo.commit(tx).unwrap();
    let text = repo.projected("package.json");
    assert_eq!(
        text,
        "{\n  \"name\": \"demo\",\n  \"version\": \"1.0.0\",\n  \"scripts\": {\n    \"build\": \"tsc\"\n  }\n}\n"
    );
    assert!(json::check(&text, false).is_empty(), "{text}");
    let tx = repo.begin("agent");
    repo.create(
        tx,
        "package.json",
        "(epilogue)",
        "license",
        "  \"license\": \"MIT\"\n",
    );
    repo.commit(tx).unwrap();
    let text = repo.projected("package.json");
    assert!(
        text.ends_with("  },\n  \"license\": \"MIT\"\n}\n"),
        "{text}"
    );
    assert!(json::check(&text, false).is_empty(), "{text}");
    // A second agent deleting a middle key also stays valid.
    let tx = repo.begin("agent");
    repo.delete(tx, "package.json", "version");
    repo.commit(tx).unwrap();
    assert!(json::check(&repo.projected("package.json"), false).is_empty());
}

#[test]
fn concurrent_edits_to_two_package_json_keys_both_land() {
    let mut repo = Repo::new("pkg");
    let t1 = repo.begin("agent-1");
    let t2 = repo.begin("agent-2");
    repo.edit(t1, "package.json", "version", "1.0.0", "1.1.0");
    repo.edit(
        t2,
        "package.json",
        "scripts",
        "\"build\": \"tsc\"",
        "\"build\": \"tsc -b\",\n    \"test\": \"node --test\"",
    );
    repo.commit(t1).unwrap();
    repo.commit(t2).unwrap();
    let text = repo.projected("package.json");
    assert!(
        text.contains("\"version\": \"1.1.0\",") && text.contains("\"test\": \"node --test\""),
        "{text}"
    );
    assert!(json::check(&text, false).is_empty(), "{text}");
}

#[test]
fn invalid_edits_are_rejected_with_symbol_id_and_line() {
    let mut repo = Repo::new("invalid");
    let deps = repo.sym("Cargo.toml", "[dependencies]").symbol_id;
    let err = repo
        .try_edit("Cargo.toml", "[dependencies]", "serde = \"1\"", "serde =")
        .unwrap_err();
    assert_eq!(
        (err[0].symbol_id.as_str(), err[0].line),
        (deps.as_str(), 3),
        "{err:?}"
    );
    assert!(err[0].message.contains("missing value"), "{err:?}");
    let err = repo
        .try_edit(
            "Cargo.toml",
            "[dependencies]",
            "serde = \"1\"\n",
            "serde = \"1\"\nserde = \"2\"\n",
        )
        .unwrap_err();
    assert_eq!(
        (err[0].symbol_id.as_str(), err[0].line),
        (deps.as_str(), 4),
        "{err:?}"
    );
    assert!(
        err[0]
            .message
            .contains("duplicate key `serde` (first defined on line 7)"),
        "{err:?}"
    );
    let err = repo
        .try_edit(
            "Cargo.toml",
            "[dependencies]",
            "serde = \"1\"\n",
            "serde = \"1\"\n[extra]\nx = 1\n",
        )
        .unwrap_err();
    assert_eq!(
        (err[0].symbol_id.as_str(), err[0].line),
        (deps.as_str(), 4),
        "{err:?}"
    );
    assert!(err[0].message.contains("holds another symbol"), "{err:?}");
    let err = repo
        .try_edit("package.json", "version", "\"1.0.0\"", "1.0.0")
        .unwrap_err();
    assert!(err[0].message.contains("invalid number"), "{err:?}");
    // Renaming `name` to an existing key blames the EDITED symbol, not the untouched duplicate.
    let name = repo.sym("package.json", "name").symbol_id;
    let err = repo
        .try_edit("package.json", "name", "\"name\"", "\"scripts\"")
        .unwrap_err();
    assert!(
        err.iter()
            .any(|d| d.symbol_id == name && d.message.contains("duplicate object key `scripts`")),
        "{err:?}"
    );
    for (path, text) in Repo::FILES {
        assert_eq!(
            repo.projected(path),
            text,
            "rejected edits leave {path} untouched"
        );
    }
}

#[test]
fn concurrent_edits_to_two_ci_jobs_both_land_and_jobs_can_be_added_and_removed() {
    let ci = ".github/workflows/ci.yml";
    let mut repo = Repo::new("yaml");
    let build = repo.sym(ci, "build");
    assert_eq!(
        (build.namespace.as_str(), build.contract.surface.as_str()),
        ("jobs", "yaml jobs.build: object")
    );
    assert_eq!(build.doc, "Compile.");
    let t1 = repo.begin("agent-1");
    let t2 = repo.begin("agent-2");
    repo.edit(t1, ci, "build", "cargo build", "cargo build --locked");
    repo.edit(t2, ci, "test", "cargo test", "cargo test --workspace");
    repo.commit(t1).unwrap();
    repo.commit(t2).unwrap();
    let text = repo.projected(ci);
    assert_eq!(
        text,
        Repo::CI_YML
            .replace("cargo build", "cargo build --locked")
            .replace("cargo test", "cargo test --workspace")
    );
    let tx = repo.begin("agent-3");
    repo.create(
        tx,
        ci,
        "test",
        "lint",
        "  lint:\n    runs-on: ubuntu-latest\n\n",
    );
    repo.commit(tx).unwrap();
    let tx = repo.begin("agent-3");
    repo.delete(tx, ci, "build");
    repo.commit(tx).unwrap();
    let text = repo.projected(ci);
    assert!(
        text.contains("jobs:\n  lint:\n") && !text.contains("build:"),
        "{text}"
    );
    assert!(sace_adapter_config::yaml::check(&text).is_empty(), "{text}");
}

#[test]
fn invalid_yaml_edits_are_rejected_with_symbol_id_and_line() {
    let ci = ".github/workflows/ci.yml";
    let mut repo = Repo::new("yaml-invalid");
    let build = repo.sym(ci, "build").symbol_id;
    let cases = [
        (
            "    runs-on: ubuntu-latest\n",
            "    runs-on: ubuntu-latest\n\tif: x\n",
            "tab character used for indentation",
            4,
        ),
        (
            "    runs-on: ubuntu-latest\n",
            "    runs-on: ubuntu-latest\n    runs-on: other\n",
            "duplicate mapping key `runs-on` (first defined on line 8)",
            4,
        ),
        ("    steps:\n", "   steps:\n", "bad indentation", 4),
        ("cargo build", "\"cargo build", "unclosed quoted scalar", 5),
        (
            "cargo build",
            "echo a: b",
            "mapping values are not allowed here",
            5,
        ),
        (
            "  build:\n",
            "  build:\n  test:\n",
            "duplicate mapping key `test`",
            3,
        ),
    ];
    for (from, to, needle, line) in cases {
        let err = repo.try_edit(ci, "build", from, to).unwrap_err();
        assert!(
            err.iter()
                .any(|d| d.symbol_id == build && d.message.contains(needle) && d.line == line),
            "{to:?}: {err:?}"
        );
    }
    assert_eq!(
        repo.projected(ci),
        Repo::CI_YML,
        "rejected edits leave the workflow untouched"
    );
}

#[test]
fn concurrent_edits_to_two_dockerfile_stages_both_land() {
    let mut repo = Repo::new("docker");
    assert_eq!(repo.projected("Dockerfile"), Repo::DOCKERFILE);
    assert_eq!(
        repo.sym("Dockerfile", "builder").contract.surface,
        "dockerfile builder: stage"
    );
    let t1 = repo.begin("agent-1");
    let t2 = repo.begin("agent-2");
    repo.edit(
        t1,
        "Dockerfile",
        "builder",
        "--release",
        "--release --locked",
    );
    repo.edit(t2, "Dockerfile", "runtime", "CMD", "USER app\nCMD");
    repo.commit(t1).unwrap();
    repo.commit(t2).unwrap();
    assert_eq!(
        repo.projected("Dockerfile"),
        Repo::DOCKERFILE
            .replace("--release", "--release --locked")
            .replace("CMD", "USER app\nCMD")
    );
    let err = repo
        .try_edit("Dockerfile", "runtime", "AS runtime", "AS builder")
        .unwrap_err();
    assert!(
        err.iter()
            .any(|d| d.message.contains("duplicate stage name `builder`")),
        "{err:?}"
    );
}

#[test]
fn deletes_that_would_break_a_file_are_rejected() {
    let mut repo = Repo::new("bad-deletes");
    let tx = repo.begin("agent");
    repo.delete(tx, "package.json", "(preamble)");
    let err = repo.commit(tx).unwrap_err();
    assert!(
        err[0]
            .message
            .contains("unexpected content after the top-level JSON value"),
        "{err:?}"
    );
    let tx = repo.begin("agent");
    repo.delete(tx, ".github/workflows/ci.yml", "jobs");
    let err = repo.commit(tx).unwrap_err();
    assert!(
        err[0]
            .message
            .contains("no longer re-imports to the same symbols"),
        "{err:?}"
    );
    for (path, text) in Repo::FILES {
        assert_eq!(
            repo.projected(path),
            text,
            "rejected deletes leave {path} untouched"
        );
    }
}

#[test]
fn workflow_needs_unknown_self_and_cyclic_jobs_are_rejected_at_symbol_and_line() {
    let ci = ".github/workflows/ci.yml";
    let mut repo = Repo::gha("gha-needs");
    let cases = [
        (
            "deploy",
            "needs: build",
            "needs: nonexistent_job",
            "job `deploy` needs unknown job `nonexistent_job`",
            2,
        ),
        (
            "deploy",
            "needs: build",
            "needs: [build, missing]",
            "job `deploy` needs unknown job `missing`",
            2,
        ),
        (
            "deploy",
            "needs: build\n",
            "needs:\n      - build\n      - missing\n",
            "job `deploy` needs unknown job `missing`",
            4,
        ),
        (
            "deploy",
            "needs: build",
            "needs: deploy",
            "job `deploy` needs itself",
            2,
        ),
        (
            "build",
            "  build:\n",
            "  build:\n    needs: [deploy]\n",
            "dependency cycle between jobs: `build` -> `deploy` -> `build`",
            2,
        ),
    ];
    for (job, from, to, needle, line) in cases {
        let id = repo.sym(ci, job).symbol_id;
        let err = repo.try_edit(ci, job, from, to).unwrap_err();
        assert!(
            err.iter()
                .any(|d| d.symbol_id == id && d.line == line && d.message.contains(needle)),
            "{to:?}: {err:?}"
        );
    }
    assert_eq!(
        repo.projected(ci),
        Repo::GHA_YML,
        "rejected edits leave the workflow untouched"
    );
    // A valid `needs` edit still lands.
    repo.try_edit(ci, "deploy", "needs: build", "needs: [build, test]")
        .unwrap();
}

#[test]
fn workflow_needs_and_run_steps_are_callers_edges_across_yaml_and_package_json() {
    let ci = ".github/workflows/ci.yml";
    let names =
        |items: &[&str]| -> BTreeSet<String> { items.iter().map(ToString::to_string).collect() };
    let mut repo = Repo::gha("gha-callers");
    assert_eq!(repo.callers(ci, "build"), names(&["deploy"]));
    assert_eq!(repo.callers("package.json", "scripts"), names(&["build"]));
    assert_eq!(
        repo.callers("adapters/ts/package.json", "scripts"),
        names(&["test"])
    );
    // Edges are re-extracted on every write of a job.
    repo.try_edit(ci, "deploy", "ubuntu-latest", "macos-latest")
        .unwrap();
    assert_eq!(repo.callers(ci, "build"), names(&["deploy"]));
    let tx = repo.begin("agent");
    repo.create(
        tx,
        ci,
        "deploy",
        "lint",
        "  lint:\n    needs: [build, test]\n    steps:\n      - run: npm run build\n\n",
    );
    repo.commit(tx).unwrap();
    let lint = repo.sym(ci, "lint");
    assert_eq!(repo.callers(ci, "build"), names(&["deploy", "lint"]));
    assert_eq!(repo.callers(ci, "test"), names(&["lint"]));
    assert_eq!(
        repo.callers("package.json", "scripts"),
        names(&["build", "lint"])
    );
    repo.try_edit(ci, "build", "npm run build", "npm run missing")
        .unwrap();
    assert_eq!(repo.callers("package.json", "scripts"), names(&["lint"]));
    // Deleting the `scripts` a CI job still calls is caught by the job's dangling edge.
    let tx = repo.begin("agent");
    repo.delete(tx, "package.json", "scripts");
    let err = repo.commit(tx).unwrap_err();
    assert!(
        err.iter()
            .any(|d| d.symbol_id == lint.symbol_id && d.message.contains("dangling")),
        "{err:?}"
    );
}

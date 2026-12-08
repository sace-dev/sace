use crate::runner_impact::{ImpactedTest, find_impacted_tests, is_fallback_path};
use crate::{SgpServer, export_pr_reply, to_json};
use sace_engine::slice::{changed_symbols, changed_text_containers, container_meta_eq};
use sace_engine::{LanguageAdapter, ObjectStore};
use sace_git::GitBridgeError;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Uses the same test identity and runnable filters as `find_impacted_tests`.
type AffectedTestEntry = ImpactedTest;

/// Machine-readable impact of an exported SACE commit range.
#[derive(Debug, Serialize)]
struct AffectedTestsManifest {
    schema_version: u32,
    base_commit: String,
    head_commit: String,
    changed_symbols: Vec<String>,
    changed_containers: Vec<String>,
    tests: Vec<AffectedTestEntry>,
    test_containers: Vec<String>,
    fallback_to_full_suite: bool,
    reason: Option<String>,
}

fn compute(
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    range: &sace_git::pr::PrExportRange<'_>,
) -> AffectedTestsManifest {
    let (base, head) = (range.base, range.head);
    let symbols = changed_symbols(base, head);
    let containers = changed_text_containers(base, head);
    let paths: BTreeSet<_> = containers
        .iter()
        .flat_map(|id| [base.containers.get(id), head.containers.get(id)])
        .flatten()
        .map(|container| container.path_meta.clone())
        .collect();
    let metadata_seeds = containers
        .into_iter()
        .filter(|id| {
            base.containers
                .get(id)
                .zip(head.containers.get(id))
                .is_none_or(|(old, new)| !container_meta_eq(old, new))
        })
        .collect();

    let (tests, reason) = if let Some(path) = paths.iter().find(|path| workspace_config(path)) {
        (
            Vec::new(),
            Some(format!("Workspace or test configuration changed: {path}")),
        )
    } else if symbols.iter().any(|id| {
        base.symbols.get(id).is_some_and(|symbol| symbol.alive)
            && head.symbols.get(id).is_none_or(|symbol| !symbol.alive)
    }) {
        (
            Vec::new(),
            Some("A deleted symbol may have callers outside the head graph".into()),
        )
    } else {
        match store.get_commit(range.head_commit) {
            Ok(commit) if commit.snapshot_id == head.snapshot_id => {
                match find_impacted_tests(
                    store,
                    adapter,
                    &head.snapshot_id,
                    &symbols,
                    &metadata_seeds,
                ) {
                    Ok(plan) => (plan.tests, plan.fallback_reason),
                    Err(_) => (
                        Vec::new(),
                        Some("The impacted test graph could not be read".into()),
                    ),
                }
            }
            _ => (
                Vec::new(),
                Some("The exported snapshot has no committed impact graph".into()),
            ),
        }
    };
    let test_containers: BTreeSet<_> = tests.iter().map(|test| test.path.clone()).collect();
    AffectedTestsManifest {
        schema_version: 1,
        base_commit: range.base_commit.to_owned(),
        head_commit: range.head_commit.to_owned(),
        changed_symbols: symbols.into_iter().collect(),
        changed_containers: paths.into_iter().collect(),
        tests,
        test_containers: test_containers.into_iter().collect(),
        fallback_to_full_suite: reason.is_some(),
        reason,
    }
}

fn workspace_config(path: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    is_fallback_path(path)
        || matches!(
            file,
            "sace.toml" | "rust-toolchain" | "pnpm-lock.yaml" | "pnpm-workspace.yaml" | "yarn.lock"
        )
        || [".cargo/", ".config/nextest", ".github/workflows/"]
            .iter()
            .any(|prefix| path.starts_with(prefix))
}

fn markdown(manifest: &AffectedTestsManifest) -> String {
    const MAX_DISPLAYED: usize = 15;
    let mut body = String::from("<details><summary>Affected Tests (SACE)</summary>\n\n");
    if let Some(reason) = &manifest.reason {
        let _ = writeln!(
            body,
            "Run the full suite. <code>{}</code>\n",
            html_text(reason)
        );
    } else if manifest.tests.is_empty() {
        body.push_str("No affected tests found.\n\n");
    } else {
        let _ = writeln!(
            body,
            "{} affected test symbols across {} files in this export.\n",
            manifest.tests.len(),
            manifest.test_containers.len()
        );
    }
    for test in manifest.tests.iter().take(MAX_DISPLAYED) {
        let _ = writeln!(
            body,
            "- <code>{}</code> in <code>{}</code>",
            html_text(&test.name),
            html_text(&test.path)
        );
    }
    if manifest.tests.len() > MAX_DISPLAYED {
        let _ = writeln!(
            body,
            "- {} more in the manifest",
            manifest.tests.len() - MAX_DISPLAYED
        );
    }
    body.push_str("\n</details>");
    body
}

fn html_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace(['\r', '\n'], " ")
}

fn validate_artifact_path(path: &Path) -> Result<(), String> {
    let safe_part = |part| {
        let Component::Normal(part) = part else {
            return false;
        };
        let name = part.to_string_lossy();
        !name.contains(['\\', ':', '\0'])
            && !name.ends_with(['.', ' '])
            && !name.eq_ignore_ascii_case(".git")
    };
    if path.as_os_str().is_empty() || !path.components().all(safe_part) {
        return Err("affected_tests_file must be a safe repository-relative file path".into());
    }
    Ok(())
}

fn write_manifest(
    root: &Path,
    path: Option<&Path>,
    manifest: &AffectedTestsManifest,
) -> Result<(), String> {
    let Some(path) = path else {
        return Ok(());
    };
    validate_artifact_path(path)?;
    let mut json = serde_json::to_vec_pretty(manifest).map_err(|error| error.to_string())?;
    json.push(b'\n');
    write_artifact(root, path, &json).map_err(|error| format!("affected_tests_file: {error}"))
}

// Create the file beside its destination and rename it so readers always see complete JSON.
fn write_artifact(root: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    const MANIFEST_HEADER: &[u8] = b"{\n  \"schema_version\": 1,\n  \"base_commit\": ";
    static TEMP_ID: AtomicU64 = AtomicU64::new(0);
    let root = sace_host::canonical_plain(root)?;
    let mut directory = root.clone();
    let mut parts = path.iter().peekable();
    let filename = loop {
        let part = parts
            .next()
            .ok_or_else(|| std::io::Error::other("missing filename"))?;
        if parts.peek().is_none() {
            break part;
        }
        directory.push(part);
        match fs::create_dir(&directory) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        if !fs::symlink_metadata(&directory)?.is_dir() {
            return Err(std::io::Error::other(
                "artifact parent is not a real directory",
            ));
        }
    };
    let directory = sace_host::canonical_plain(&directory)?;
    let relative = directory
        .strip_prefix(root)
        .map_err(|_| std::io::Error::other("artifact parent escapes the repository"))?;
    if !relative.as_os_str().is_empty() {
        validate_artifact_path(relative).map_err(std::io::Error::other)?;
    }
    let destination = directory.join(filename);
    let replace = match fs::symlink_metadata(&destination) {
        Ok(metadata) if metadata.is_file() => {
            let mut header = [0; MANIFEST_HEADER.len()];
            let mut existing = fs::File::open(&destination)?;
            if existing.read_exact(&mut header).is_err() || header != MANIFEST_HEADER {
                return Err(std::io::Error::other(
                    "artifact destination already exists and is not a SACE manifest",
                ));
            }
            true
        }
        Ok(_) => {
            return Err(std::io::Error::other(
                "artifact destination is not a regular file",
            ));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => false,
        Err(error) => return Err(error),
    };
    let (temp, mut file) = loop {
        let id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let temp = directory.join(format!(
            ".sace-affected-tests-{}-{id}.tmp",
            std::process::id()
        ));
        if temp == destination {
            continue;
        }
        match fs::File::create_new(&temp) {
            Ok(file) => break (temp, file),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    };
    let written = file.write_all(bytes);
    drop(file);
    let result = written.and_then(|()| {
        if replace {
            fs::rename(&temp, destination)
        } else {
            fs::hard_link(&temp, destination)
        }
    });
    if !replace || result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

pub(crate) fn export_pr_tool(
    server: &SgpServer,
    mut store: &mut dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    params: serde_json::Map<String, Value>,
    exporter: &str,
) -> Result<Value, String> {
    let has_export_dir = params
        .get("export_dir")
        .is_some_and(|value| !value.is_null());
    if has_export_dir && !server.commit_engine.caller_policy_scope().is_admin {
        return Err("export_dir writes to the server filesystem and requires Admin role".into());
    }
    let bridge = server.git_bridge_strict(store)?;
    let (root, target) = match server.repo_root() {
        Some(root) => (
            root,
            bridge
                .export_target_for_pr(root, has_export_dir)
                .map_err(|error| error.to_string())?,
        ),
        None if has_export_dir => (Path::new(""), bridge.export_target()),
        None => return Err("export_pr requires a configured repo root".into()),
    };
    SgpServer::hosted_export_pr(&mut store, adapter, root, &target, params, Some(exporter))
}

fn take_option<T: DeserializeOwned>(
    params: &mut serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<T>, String> {
    serde_json::from_value(params.remove(key).unwrap_or(Value::Null))
        .map_err(|error| format!("invalid export_pr {key}: {error}"))
}

impl SgpServer {
    /// Export a PR after checking cleanup gates on the active ref and the selected snapshot.
    ///
    /// # Errors
    ///
    /// Returns the cleanup refusal or any error from preparing and exporting the PR.
    pub fn export_pr_checked<T>(
        host: &mut impl sace_git::pr::PrExportHost,
        adapter: &dyn LanguageAdapter,
        root: &Path,
        request: &sace_git::pr::ExportPrRequest,
        target: &sace_git::pr::GitTarget,
        exporter: Option<&str>,
        prepare_metadata: impl FnOnce(
            &dyn ObjectStore,
            sace_git::pr::PrExportRange<'_>,
        ) -> Result<(T, Option<String>), GitBridgeError>,
    ) -> Result<(sace_git::pr::ExportPrReport, T), GitBridgeError> {
        let target_ref = request.target_ref.as_deref().unwrap_or("main");
        host.with_store(|store| {
            let head = store.get_ref(target_ref)?;
            crate::server_tools::git_handlers::check_export_cleanups(store, &head)
                .map_err(GitBridgeError::Invalid)
        })?;
        sace_git::pr::export_pr_with_host(
            host,
            adapter,
            root,
            request,
            target,
            exporter,
            |store, range| {
                // The export pins its own head after preflight. Check that exact commit too.
                crate::server_tools::git_handlers::check_export_cleanups(store, range.head_commit)
                    .and_then(|()| crate::cleanup::check_export_snapshot(range.head))
                    .map_err(GitBridgeError::Invalid)?;
                prepare_metadata(store, range)
            },
        )
    }

    /// Run a PR export using the server's short store phases and its Git credentials.
    pub fn hosted_export_pr(
        host: &mut impl sace_git::pr::PrExportHost,
        adapter: &dyn LanguageAdapter,
        root: &Path,
        target: &sace_git::pr::GitTarget,
        mut params: serde_json::Map<String, Value>,
        exporter: Option<&str>,
    ) -> Result<Value, String> {
        let artifact = take_option::<PathBuf>(&mut params, "affected_tests_file")?;
        let include_in_body = take_option::<bool>(&mut params, "include_affected_tests_in_body")?;
        if let Some(path) = &artifact {
            if root.as_os_str().is_empty() {
                return Err("affected_tests_file requires a configured repo root".into());
            }
            validate_artifact_path(path)?;
        }
        let request: sace_git::pr::ExportPrRequest = serde_json::from_value(Value::Object(params))
            .map_err(|error| format!("invalid export_pr arguments: {error}"))?;
        let export = (root, &request, target, exporter);
        let artifact = (artifact.as_deref(), include_in_body);
        if request.dry_run {
            // One scratch for the export and the reply: the reply reads the imported base.
            let mut isolated = sace_git::pr::DryRunHost::new(host);
            Self::export_and_reply(&mut isolated, adapter, export, artifact)
        } else {
            Self::export_and_reply(host, adapter, export, artifact)
        }
    }

    fn export_and_reply(
        host: &mut impl sace_git::pr::PrExportHost,
        adapter: &dyn LanguageAdapter,
        (root, request, target, exporter): (
            &Path,
            &sace_git::pr::ExportPrRequest,
            &sace_git::pr::GitTarget,
            Option<&str>,
        ),
        (artifact, include_in_body): (Option<&Path>, Option<bool>),
    ) -> Result<Value, String> {
        // @sace-calls export_pr_checked
        let (report, manifest) = Self::export_pr_checked(
            host,
            adapter,
            root,
            request,
            target,
            exporter,
            |store, range| {
                let manifest = compute(store, adapter, &range);
                write_manifest(root, artifact, &manifest).map_err(GitBridgeError::Invalid)?;
                let include = include_in_body
                    .unwrap_or(!manifest.tests.is_empty() || manifest.fallback_to_full_suite);
                let section = include.then(|| markdown(&manifest));
                Ok((manifest, section))
            },
        )
        .map_err(|error| error.to_string())?;
        let mut reply = host.with_store(|store| export_pr_reply(store, adapter, report))?;
        reply["affected_tests"] = to_json(manifest)?;
        Ok(reply)
    }
}

#[cfg(test)]
#[allow(clippy::panic, clippy::unwrap_used, reason = "unit test suite")]
mod tests {
    use super::compute;
    use crate::{SgpServer, ToolRequest, ToolResponse};
    use sace_adapter_md::MarkdownAdapter;
    use sace_engine::{MemoryStore, ObjectStore};
    use sace_git::pr::PrExportRange;
    use sace_model::{
        Commit, Container, Contract, DependencyEdge, EdgeKind, Snapshot, SymbolVersion,
    };
    use serde_json::{Value, json};
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::{Path, PathBuf};

    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestRepo(PathBuf);

    impl Drop for TestRepo {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn git(root: &Path, args: &[&str]) -> String {
        let output = sace_host::command("git")
            .current_dir(root)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn export_fixture() -> (TestRepo, SgpServer, MemoryStore) {
        static NEXT_REPO: AtomicU64 = AtomicU64::new(0);
        let repo = loop {
            let id = NEXT_REPO.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("sace-affected-tests-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => break TestRepo(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => panic!("cannot create export fixture: {error}"),
            }
        };
        git(&repo.0, &["init", "-q", "-b", "main"]);
        git(
            &repo.0,
            &[
                "-c",
                "user.name=SACE",
                "-c",
                "user.email=sace@example.test",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "base",
            ],
        );
        git(&repo.0, &["remote", "add", "origin", "."]);
        let (mut store, base) = MemoryStore::init_with_root(Snapshot::default(), "main");
        store
            .record_git_sha(&git(&repo.0, &["rev-parse", "HEAD"]), &base)
            .unwrap();
        let server = SgpServer::new(2, 10).with_repo_root(&repo.0);
        (repo, server, store)
    }

    fn export(server: &mut SgpServer, store: &mut MemoryStore, params: Value) -> ToolResponse {
        server.handle(
            store,
            &MarkdownAdapter::new(),
            &ToolRequest {
                session_id: "affected-tests".into(),
                tool: "export_pr".into(),
                params,
            },
        )
    }

    #[test]
    fn export_pr_reports_manifest_without_creating_an_artifact() {
        let (repo, mut server, mut store) = export_fixture();
        let response = export(&mut server, &mut store, json!({ "dry_run": true }));
        assert!(response.ok, "{}", response.result);
        assert_eq!(response.result["affected_tests"]["schema_version"], 1);
        assert_eq!(
            response.result["affected_tests"]["fallback_to_full_suite"],
            true
        );
        assert_eq!(fs::read_dir(&repo.0).unwrap().count(), 1);
    }

    #[test]
    fn export_pr_writes_the_requested_manifest_and_rejects_traversal() {
        let (repo, mut server, mut store) = export_fixture();
        let params = json!({
            "dry_run": true,
            "affected_tests_file": ".sace/affected-tests.json",
            "include_affected_tests_in_body": false,
        });
        let response = export(&mut server, &mut store, params.clone());
        assert!(response.ok, "{}", response.result);
        let path = repo.0.join(".sace/affected-tests.json");
        let first = fs::read(&path).unwrap();
        let manifest: Value = serde_json::from_slice(&first).unwrap();
        assert_eq!(manifest, response.result["affected_tests"]);
        let response = export(&mut server, &mut store, params);
        assert!(response.ok, "{}", response.result);
        assert_eq!(first, fs::read(&path).unwrap());

        fs::write(repo.0.join("package.json"), "{}").unwrap();
        let response = export(
            &mut server,
            &mut store,
            json!({ "dry_run": true, "affected_tests_file": "package.json" }),
        );
        assert!(!response.ok, "{}", response.result);
        assert_eq!(
            fs::read_to_string(repo.0.join("package.json")).unwrap(),
            "{}"
        );

        for path in [
            "../affected-tests.json",
            ".sace/../affected-tests.json",
            ".git/config",
        ] {
            let response = export(
                &mut server,
                &mut store,
                json!({ "dry_run": true, "affected_tests_file": path }),
            );
            assert!(!response.ok, "{}", response.result);
            assert!(
                response
                    .result
                    .to_string()
                    .contains("safe repository-relative")
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn export_pr_rejects_symlinked_artifact_parents() {
        let (repo, mut server, mut store) = export_fixture();
        sace_host::link_any(&repo.0.join(".git"), &repo.0.join("link")).unwrap();
        let response = export(
            &mut server,
            &mut store,
            json!({ "dry_run": true, "affected_tests_file": "link/affected-tests.json" }),
        );
        assert!(!response.ok, "{}", response.result);
        assert!(!repo.0.join(".git/affected-tests.json").exists());
    }

    fn add_symbol(snapshot: &mut Snapshot, path: &str, name: &str, body: &str, calls: &[&str]) {
        let container = snapshot
            .containers
            .entry(path.to_owned())
            .or_insert_with(|| Container::new(path, "python", "module", path, false));
        container.members.push(name.to_owned());
        container.rehash();
        let mut symbol = SymbolVersion {
            symbol_id: name.into(),
            alive: true,
            language: "python".into(),
            kind: "function".into(),
            display_name: name.into(),
            namespace: "value".into(),
            container_id: path.into(),
            parent_id: None,
            visibility: "public".into(),
            contract: Contract::new("python", name),
            body: body.into(),
            doc: String::new(),
            refs: calls
                .iter()
                .map(|name| DependencyEdge {
                    to: (*name).into(),
                    kind: EdgeKind::Calls,
                })
                .collect(),
            order_rank: 0,
            body_hash: String::new(),
            version_hash: String::new(),
            body_commit: String::new(),
            meta_commit: String::new(),
            last_commit: String::new(),
            sym_ver: 0,
            source_line: None,
        };
        symbol.rehash();
        snapshot.symbols.insert(name.into(), symbol);
        snapshot.compute_id();
    }

    fn for_snapshots(base: &Snapshot, head: &Snapshot) -> Value {
        let (mut store, base_commit) = MemoryStore::init_with_root(base.clone(), "main");
        let snapshot_id = store.put_snapshot(head.clone()).unwrap();
        let head_commit = store
            .put_commit(Commit::new(
                vec![base_commit.clone()],
                snapshot_id,
                "agent",
                1,
                BTreeSet::new(),
            ))
            .unwrap();
        let range = PrExportRange {
            base_commit: &base_commit,
            head_commit: &head_commit,
            base,
            head,
        };
        let adapter = crate::runner_impact::SidecarConventions;
        let manifest = compute(&store, &adapter, &range);
        let first = serde_json::to_string_pretty(&manifest).unwrap();
        assert_eq!(
            first,
            serde_json::to_string_pretty(&compute(&store, &adapter, &range)).unwrap()
        );
        serde_json::to_value(manifest).unwrap()
    }

    #[test]
    fn targeted_manifest_lists_reachable_tests_in_path_and_name_order() {
        let mut base = Snapshot::default();
        for (path, name, calls) in [
            ("test_z.py", "test_a", &["step"][..]),
            ("test_a.py", "test_z", &["step"][..]),
            ("test_a.py", "test_b", &["step"][..]),
            ("test_other.py", "test_other", &[][..]),
        ] {
            add_symbol(&mut base, path, name, &format!("def {name}(): pass"), calls);
        }
        add_symbol(&mut base, "steps.py", "step", "def step(): return 1", &[]);
        let mut head = base.clone();
        let edit = head.symbols.get_mut("step").unwrap();
        edit.body = "def step(): return 2".into();
        edit.rehash();
        head.compute_id();

        let manifest = for_snapshots(&base, &head);
        assert_eq!(manifest["changed_symbols"], json!(["step"]));
        assert_eq!(manifest["changed_containers"], json!(["steps.py"]));
        assert_eq!(
            manifest["test_containers"],
            json!(["test_a.py", "test_z.py"])
        );
        let names: Vec<_> = manifest["tests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["test_b", "test_z", "test_a"]);
        assert_eq!(manifest["fallback_to_full_suite"], false);
        assert!(manifest["reason"].is_null());
    }

    #[test]
    fn manifests_force_full_suite_even_for_new_or_deleted_config() {
        for path in [
            "Cargo.toml",
            "app/package.json",
            "sace.toml",
            ".cargo/config.toml",
        ] {
            let mut with_config = Snapshot::default();
            add_symbol(&mut with_config, path, "config", "setting", &[]);
            for (base, head) in [
                (Snapshot::default(), with_config.clone()),
                (with_config.clone(), Snapshot::default()),
            ] {
                let manifest = for_snapshots(&base, &head);
                assert_eq!(manifest["fallback_to_full_suite"], true);
                assert!(manifest["reason"].as_str().unwrap().contains(path));
                assert_eq!(manifest["changed_containers"], json!([path]));
            }
        }
    }
}

#[cfg(test)]
#[path = "affected_tests_doclink_tests.rs"]
mod doclink_tests;

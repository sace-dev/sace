use crate::repo_config::{CONFIG_PATH, snapshot};
use crate::test_runner::{
    DEFAULT_TIMEOUT_MS, Materialization, RunTarget, ScratchDir, TestRunReport, TestRunSpec,
    prepare_tests,
};
use crate::{SgpServer, str_param, tx_param};
use sace_adapter_text::pattern::Pattern;
use sace_engine::slice::{MemberIndex, same_record, strip_banner};
use sace_engine::{LanguageAdapter, ObjectStore, validate_container_path};
use sace_model::{Snapshot, sha256_hex};
use serde::Serialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Read as _;
use std::path::Path;

/// Result of an allowlisted generator run. Failed runs always report zero staged changes.
#[derive(Debug, Serialize)]
pub(crate) struct CodegenReport {
    ok: bool,
    name: String,
    exit_code: Option<i32>,
    duration_ms: u64,
    staged_containers: usize,
    staged_symbols: usize,
    unchanged_count: usize,
    stdout: String,
    stderr: String,
    timed_out: bool,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

impl SgpServer {
    pub(crate) fn run_codegen(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        params: &Value,
    ) -> Result<CodegenReport, String> {
        let tx_id = tx_param(params);
        let name = str_param(params, "name").ok_or("run_codegen requires a generator name")?;
        let tx = self
            .commit_engine
            .active_tx(tx_id)
            .ok_or_else(|| format!("tx not found: {tx_id}"))?;
        let config = snapshot::read_text(store, &tx.base_snapshot_id)?
            .map(|text| crate::repo_config::ParsedRepoConfig::parse(&text))
            .transpose()
            .map_err(|issues| crate::repo_config::render_issues(CONFIG_PATH, &issues))?
            .unwrap_or_default();
        let generator = config
            .codegen
            .get(name)
            .ok_or_else(|| format!("unknown codegen generator: {name}"))?;
        let patterns = generator
            .allowed_output_paths
            .iter()
            .map(|glob| Pattern::parse(glob))
            .collect::<Result<Vec<_>, _>>()?;
        let original = self
            .commit_engine
            .tx_overlay_snapshot(store, tx_id)
            .map_err(|e| e.to_string())?;
        let hashes = projection_hashes(adapter, &original)?;
        let scratch = ScratchDir::create()?;
        let workspace = scratch.path().join("workspace");
        let plan = Materialization::full(original.clone(), &BTreeSet::new());
        let spec = TestRunSpec::new(
            &generator.command,
            generator.args.clone(),
            Some(generator.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS)),
            None,
        )
        .with_default_cargo_target_dir(&scratch.path().join("target"));

        // A full snapshot projection with no host scaffold excludes linked host directories
        // and hard-linked host files. The private slot keeps the output alive until capture.
        let run = prepare_tests(store, None, RunTarget::Staged { tx_id, plan }, spec)?
            .with_workspace_slot(&workspace)
            .run(adapter)?;
        let mut report = CodegenReport::from_run(name, &run);
        if !run.passed {
            return Ok(report);
        }
        let outcome = if run.workspace_sync.is_some() {
            collect_outputs(&workspace, &hashes, &patterns).and_then(|(changed, unchanged)| {
                report.unchanged_count = unchanged;
                if changed.is_empty() {
                    return Ok((0, 0));
                }
                let root = workspace
                    .to_str()
                    .ok_or("codegen workspace path is not UTF-8")?;
                let mut imported = adapter.import_files(root, &changed)?;
                let paths: BTreeSet<_> = imported
                    .containers
                    .values()
                    .map(|container| container.path_meta.as_str())
                    .collect();
                if paths.len() != imported.containers.len()
                    || paths.into_iter().ne(changed.iter().map(String::as_str))
                {
                    return Err("an adapter did not import exactly the changed outputs".into());
                }
                let scope = config.repo.path_scope();
                for container in imported.containers.values() {
                    if !scope.admits(&container.language, &container.path_meta) {
                        return Err(format!(
                            "repository excludes codegen output {}",
                            container.path_meta
                        ));
                    }
                }
                adapter.link_partial_import_at(&original, &mut imported, Some(&workspace))?;
                self.stage_codegen(store, adapter, tx_id, &original, imported)
            })
        } else {
            Err("could not retain an isolated workspace for codegen capture".into())
        };
        match outcome {
            Ok((containers, symbols)) => {
                report.staged_containers = containers;
                report.staged_symbols = symbols;
            }
            Err(error) => {
                report.ok = false;
                report.error = Some(error);
            }
        }
        Ok(report)
    }

    fn stage_codegen(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
        original: &Snapshot,
        imported: Snapshot,
    ) -> Result<(usize, usize), String> {
        // One deferred unit (#296): the outputs are staged without a per-symbol check, then
        // admitted by the repository policy ONCE (all-or-nothing); commit validates them.
        let stage = self
            .commit_engine
            .begin_deferred(tx_id)
            .map_err(|e| e.to_string())?;
        match stage_outputs(
            &mut self.commit_engine,
            store,
            adapter,
            tx_id,
            original,
            imported,
        ) {
            Ok(staged) => {
                self.commit_engine
                    .finish_deferred(store, adapter, stage, false)
                    .map_err(|e| e.to_string())?;
                Ok(staged)
            }
            Err(error) => {
                self.commit_engine
                    .abandon_deferred(stage)
                    .map_err(|e| e.to_string())?;
                Err(error)
            }
        }
    }
}

impl CodegenReport {
    fn from_run(name: &str, run: &TestRunReport) -> Self {
        Self {
            ok: run.passed,
            name: name.to_owned(),
            exit_code: run.exit_code,
            duration_ms: run.duration_ms,
            staged_containers: 0,
            staged_symbols: 0,
            unchanged_count: 0,
            stdout: run.stdout.clone(),
            stderr: run.stderr.clone(),
            timed_out: run.timed_out,
            truncated: run.truncated,
            error: if run.timed_out {
                Some("codegen generator timed out".into())
            } else if !run.passed {
                Some("codegen generator failed".into())
            } else {
                None
            },
        }
    }
}

fn projection_hashes(
    adapter: &dyn LanguageAdapter,
    original: &Snapshot,
) -> Result<BTreeMap<String, String>, String> {
    let mut hashes = BTreeMap::new();
    let index = MemberIndex::new(original);
    for cid in original.containers.keys() {
        for (path, source) in index.project(adapter, cid)?.files {
            validate_container_path(&path).map_err(|e| e.to_string())?;
            if hashes
                .insert(path.clone(), sha256_hex(strip_banner(&source).as_bytes()))
                .is_some()
            {
                return Err(format!("multiple projections own codegen path {path}"));
            }
        }
    }
    Ok(hashes)
}

fn collect_outputs(
    workspace: &Path,
    before: &BTreeMap<String, String>,
    patterns: &[Pattern],
) -> Result<(Vec<String>, usize), String> {
    let allowed = |path: &str| {
        !path.eq_ignore_ascii_case(CONFIG_PATH)
            && !path.split('/').any(|part| {
                [".git", ".hg", ".svn"]
                    .iter()
                    .any(|protected| part.eq_ignore_ascii_case(protected))
            })
            && patterns.iter().any(|pattern| pattern.matches(path))
    };
    let file_error = |path: &Path, error: std::io::Error| {
        format!("inspect codegen output {}: {error}", path.display())
    };
    let mut dirs = vec![(workspace.to_path_buf(), String::new())];
    let mut seen = BTreeSet::new();
    let mut changed = BTreeSet::new();
    let mut unchanged = 0;
    while let Some((dir, prefix)) = dirs.pop() {
        let metadata = fs::symlink_metadata(&dir).map_err(|error| file_error(&dir, error))?;
        if !metadata.is_dir() || is_link(&metadata) {
            return Err(format!(
                "codegen replaced workspace directory {}",
                dir.display()
            ));
        }
        for entry in fs::read_dir(&dir).map_err(|error| file_error(&dir, error))? {
            let entry = entry.map_err(|error| file_error(&dir, error))?;
            let leaf = entry
                .file_name()
                .into_string()
                .map_err(|_| "non-UTF-8 codegen path")?;
            let rel = format!("{prefix}{leaf}");
            validate_container_path(&rel).map_err(|e| e.to_string())?;
            let meta = fs::symlink_metadata(entry.path())
                .map_err(|error| file_error(&entry.path(), error))?;
            if is_link(&meta) || (!meta.is_dir() && !meta.is_file()) {
                return Err(format!("codegen produced a link or special file at {rel}"));
            }
            if meta.is_dir() {
                dirs.push((entry.path(), format!("{rel}/")));
                continue;
            }
            let previous = before.get(&rel);
            let may_write = allowed(&rel);
            let digest = output_hash(&entry.path(), &meta)
                .map_err(|error| file_error(&entry.path(), error))?;
            if previous.is_some() {
                seen.insert(rel.clone());
            }
            if previous == Some(&digest) {
                unchanged += usize::from(may_write);
            } else if may_write {
                changed.insert(rel);
            } else {
                return Err(format!(
                    "codegen wrote path outside allowed_output_paths: {rel}"
                ));
            }
        }
    }
    if let Some(missing) = before.keys().find(|path| !seen.contains(*path)) {
        return Err(format!(
            "codegen removed projected path {missing}; file deletion is unsupported"
        ));
    }
    Ok((changed.into_iter().collect(), unchanged))
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        const REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn output_hash(path: &Path, metadata: &fs::Metadata) -> std::io::Result<String> {
    const MAX_OUTPUT_FILE_BYTES: u64 = 64 * 1024 * 1024;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if metadata.nlink() != 1 {
            return Err(std::io::Error::other(
                "hard-linked outputs are not supported",
            ));
        }
    }
    if metadata.len() > MAX_OUTPUT_FILE_BYTES {
        return Err(std::io::Error::other("projected file exceeds 64 MiB"));
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_OUTPUT_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_OUTPUT_FILE_BYTES {
        return Err(std::io::Error::other("projected file exceeds 64 MiB"));
    }
    Ok(sha256_hex(&bytes))
}

fn stage_outputs(
    engine: &mut sace_engine::CommitEngine,
    store: &dyn ObjectStore,
    adapter: &dyn LanguageAdapter,
    tx_id: u64,
    original: &Snapshot,
    imported: Snapshot,
) -> Result<(usize, usize), String> {
    let old_paths: BTreeMap<_, _> = original
        .containers
        .values()
        .map(|container| (container.path_meta.as_str(), container))
        .collect();
    let mut touched = BTreeSet::new();
    for (cid, container) in &imported.containers {
        if let Some(old) = old_paths.get(container.path_meta.as_str()) {
            if cid != &old.container_id
                || container.language != old.language
                || container.kind != old.kind
                || container.ordering_sensitive != old.ordering_sensitive
                || container.dep_order != old.dep_order
            {
                return Err(format!(
                    "unsupported metadata change at {}",
                    container.path_meta
                ));
            }
            if container.external_imports != old.external_imports {
                engine
                    .stage_update_container_imports(
                        store,
                        adapter,
                        tx_id,
                        cid.clone(),
                        container.external_imports.clone(),
                    )
                    .map_err(|e| e.to_string())?;
                touched.insert(cid.clone());
            }
        } else {
            engine
                .stage_create_container(store, tx_id, container.clone())
                .map_err(|e| e.to_string())?;
            touched.insert(cid.clone());
        }
    }
    let mut staged_symbols = 0;
    for (sid, old) in &original.symbols {
        if old.alive
            && imported.containers.contains_key(&old.container_id)
            && !imported.symbols.contains_key(sid)
        {
            engine
                .stage_write(store, adapter, tx_id, old.deleted(), BTreeSet::new())
                .map_err(|e| e.to_string())?;
            touched.insert(old.container_id.clone());
            staged_symbols += 1;
        }
    }
    let mut symbols: Vec<_> = imported.symbols.into_values().collect();
    symbols.sort_by_key(|symbol| (symbol.container_id.clone(), symbol.order_rank));
    for symbol in symbols {
        let cid = symbol.container_id.clone();
        if !symbol.alive || !imported.containers.contains_key(&cid) {
            return Err(format!(
                "invalid imported codegen symbol {}",
                symbol.symbol_id
            ));
        }
        if let Some(old) = original.symbols.get(&symbol.symbol_id) {
            if old.container_id != cid || old.language != symbol.language {
                return Err(format!("codegen symbol ID collision: {}", symbol.symbol_id));
            }
            if same_record(old, &symbol) {
                continue;
            }
            let order = if old.order_rank == symbol.order_rank {
                BTreeSet::new()
            } else {
                BTreeSet::from([cid.clone()])
            };
            engine
                .stage_write(store, adapter, tx_id, symbol, order)
                .map_err(|e| e.to_string())?;
        } else {
            engine
                .stage_create_symbol(store, adapter, tx_id, symbol, None)
                .map_err(|e| e.to_string())?;
        }
        touched.insert(cid);
        staged_symbols += 1;
    }
    Ok((touched.len(), staged_symbols))
}

#[cfg(test)]
mod tests {
    use crate::repo_config::{ParsedRepoConfig, RepoConfig};

    #[test]
    fn codegen_config_requires_a_scoped_allowlist_and_clamps_timeouts() {
        for config in [
            "[codegen.gen]\ncommand = 'tool'",
            "[codegen.gen]\ncommand = 'tool'\nallowed_output_paths = []",
            "[codegen.gen]\ncommand = 'tool'\nallowed_output_paths = ['**/*']",
            "[codegen.gen]\ncommand = 'tool'\nallowed_output_paths = ['out/../outside']",
            "[codegen.gen]\ncommand = ''\nallowed_output_paths = ['out/*.txt']",
        ] {
            assert!(RepoConfig::parse(config).is_err(), "{config}");
        }
        for (timeout, expected) in [("1", 1_000), ("12_000", 12_000), ("999_999", 300_000)] {
            let config = ParsedRepoConfig::parse(&format!(
                "[codegen.gen]\ncommand = 'tool'\nallowed_output_paths = ['out/*.txt']\ntimeout_ms = {timeout}"
            ))
            .unwrap();
            assert_eq!(config.codegen["gen"].timeout_ms, Some(expected));
        }
        assert!(
            RepoConfig::parse(
                "[codegen.gen]\ncommand = '../tool'\nallowed_output_paths = ['out/*.txt']"
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    mod execution {
        use crate::test_runner::ScratchDir;
        use crate::{SgpServer, ToolRequest, ToolResponse};
        use sace_adapter_config::ConfigAdapter;
        use sace_adapter_text::TextAdapter;
        use sace_engine::{LanguageAdapter, MemoryStore, RouterAdapter};
        use serde_json::{Value, json};
        use std::fs;

        struct Fixture {
            root: ScratchDir,
            server: SgpServer,
            store: MemoryStore,
            adapter: RouterAdapter,
            tx: u64,
        }

        impl Fixture {
            fn new(command: &str, arguments: &str) -> Self {
                Self::with_extra_config(command, arguments, "")
            }

            fn with_extra_config(command: &str, arguments: &str, extra: &str) -> Self {
                let root = ScratchDir::create().unwrap();
                fs::create_dir(root.path().join("generated")).unwrap();
                fs::write(root.path().join("generated/out.txt"), "before\n").unwrap();
                fs::write(root.path().join("outside.txt"), "outside\n").unwrap();
                fs::write(
                    root.path().join("sace.toml"),
                    format!("[codegen.gen]\ncommand = '{command}'\nargs = {arguments}\nallowed_output_paths = ['generated/*.txt']\n{extra}"),
                )
                .unwrap();
                let adapter = RouterAdapter::new()
                    .with("config", Box::new(ConfigAdapter::new()))
                    .with_fallback("text", Box::new(TextAdapter::new()));
                let snapshot = adapter.import_repo(&root.path().to_string_lossy()).unwrap();
                let mut fixture = Self {
                    server: SgpServer::new(3, 64).with_repo_root(root.path()),
                    store: MemoryStore::init_with_root(snapshot, "main").0,
                    adapter,
                    root,
                    tx: 0,
                };
                let response = fixture.call("begin_tx", json!({}));
                assert!(response.ok, "{}", response.result);
                fixture.tx = response.result["tx_id"].as_u64().unwrap();
                fixture
            }

            fn call(&mut self, name: &str, params: Value) -> ToolResponse {
                self.server.handle(
                    &mut self.store,
                    &self.adapter,
                    &ToolRequest {
                        session_id: "codegen-test".into(),
                        tool: name.into(),
                        params,
                    },
                )
            }

            fn run(&mut self, name: &str) -> ToolResponse {
                self.call("run_codegen", json!({"tx_id": self.tx, "name": name}))
            }

            fn assert_empty(&mut self) {
                let response = self.call("diff_tx", json!({"tx_id": self.tx}));
                assert!(response.ok, "{}", response.result);
                assert_eq!(response.result["summary"]["files_changed"], 0);
                assert_eq!(response.result["summary"]["symbols_modified"], 0);
                assert_eq!(
                    self.server
                        .commit_engine()
                        .active_tx(self.tx)
                        .unwrap()
                        .staged_len(),
                    0
                );
            }
        }

        /// #215: generated outputs are staged under the repository policy like any staged
        /// write: a scoped caller cannot regenerate a protected output; an admin can.
        #[test]
        fn codegen_outputs_are_checked_against_the_repository_policy() {
            use sace_model::CallerPolicyScope;
            let mut fixture = Fixture::with_extra_config(
                "awk",
                r#"['BEGIN { print "after" > "generated/out.txt" }']"#,
                "[policy]\nprotected_paths = ['generated/**']\n",
            );
            fixture.server.set_caller_policy_scope(CallerPolicyScope {
                agent_id: "scoped".into(),
                ..CallerPolicyScope::default()
            });
            let response = fixture.run("gen");
            assert!(!response.ok, "{}", response.result);
            assert!(
                response.result["error"]
                    .as_str()
                    .unwrap()
                    .contains("policy_denied"),
                "{}",
                response.result
            );
            fixture.assert_empty();

            fixture
                .server
                .set_caller_policy_scope(CallerPolicyScope::unrestricted_admin());
            let response = fixture.run("gen");
            assert!(response.ok, "{}", response.result);
            assert_eq!(response.result["staged_symbols"], 1);
        }

        #[test]
        fn codegen_unknown_generator_is_rejected() {
            let mut fixture = Fixture::new("awk", "['BEGIN { exit 0 }']");
            let response = fixture.run("missing");
            assert!(!response.ok);
            assert!(
                response.result["error"]
                    .as_str()
                    .unwrap()
                    .contains("unknown codegen")
            );
            fixture.assert_empty();
        }

        #[test]
        fn codegen_stages_existing_and_new_allowed_outputs_and_commits() {
            let mut fixture = Fixture::new(
                "awk",
                r#"['BEGIN { print "after" > "generated/out.txt"; print "new" > "generated/new.txt" }']"#,
            );
            let response = fixture.run("gen");
            assert!(response.ok, "{}", response.result);
            assert_eq!(response.result["staged_symbols"], 2);
            assert_eq!(response.result["staged_containers"], 2);
            assert_eq!(response.result["exit_code"], 0);
            let response = fixture.run("gen");
            assert!(response.ok, "{}", response.result);
            assert_eq!(response.result["unchanged_count"], 2);
            assert_eq!(response.result["staged_symbols"], 0);
            let response =
                fixture.call("commit", json!({"tx_id": fixture.tx, "message": "codegen"}));
            assert!(response.ok, "{}", response.result);
            for (path, expected) in [
                ("generated/out.txt", "after\n"),
                ("generated/new.txt", "new\n"),
            ] {
                let response =
                    fixture.call("read_container", json!({"path": path, "bodies": true}));
                assert!(response.ok, "{}", response.result);
                assert_eq!(response.result["files"][path], expected);
            }
            assert_eq!(
                fs::read_to_string(fixture.root.path().join("generated/out.txt")).unwrap(),
                "before\n"
            );
            assert!(!fixture.root.path().join("generated/new.txt").exists());
        }

        #[test]
        fn codegen_nonzero_exit_stages_nothing() {
            let mut fixture = Fixture::new(
                "awk",
                r#"['BEGIN { print "after" > "generated/out.txt"; exit 19 }']"#,
            );
            let response = fixture.run("gen");
            assert!(!response.ok);
            assert_eq!(response.result["exit_code"], 19);
            assert_eq!(response.result["staged_symbols"], 0);
            fixture.assert_empty();
        }

        #[test]
        fn codegen_out_of_scope_write_stages_nothing() {
            let mut fixture = Fixture::new(
                "awk",
                r#"['BEGIN { print "after" > "generated/out.txt"; print "outside changed" > "outside.txt" }']"#,
            );
            let response = fixture.run("gen");
            assert!(!response.ok);
            assert!(
                response.result["error"]
                    .as_str()
                    .unwrap()
                    .contains("outside.txt")
            );
            assert_eq!(response.result["staged_containers"], 0);
            fixture.assert_empty();
            assert_eq!(
                fs::read_to_string(fixture.root.path().join("outside.txt")).unwrap(),
                "outside\n"
            );
        }

        #[test]
        fn codegen_rejects_new_paths_outside_the_allowlist() {
            let mut fixture = Fixture::new("touch", "['unlisted.txt']");
            let response = fixture.run("gen");
            assert!(!response.ok);
            assert!(
                response.result["error"]
                    .as_str()
                    .unwrap()
                    .contains("unlisted.txt")
            );
            fixture.assert_empty();
        }

        #[test]
        fn codegen_rejects_a_symbolic_link_output() {
            let mut fixture = Fixture::new("ln", "['-s', '../outside.txt', 'generated/link.txt']");
            let response = fixture.run("gen");
            assert!(!response.ok);
            assert!(
                response.result["error"]
                    .as_str()
                    .unwrap()
                    .contains("link or special file")
            );
            fixture.assert_empty();
        }
    }
}

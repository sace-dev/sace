#[allow(clippy::expect_used)]
mod tests {
    use serde_json::{Value, json};
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::path::{Path, PathBuf};
    use std::process::{Child, ChildStdin, ChildStdout, Stdio};

    #[derive(Debug)]
    struct Sidecar {
        child: Child,
        input: Option<ChildStdin>,
        output: BufReader<ChildStdout>,
    }

    impl Sidecar {
        fn start() -> Self {
            let mut child = sace_host::command(env!("CARGO_BIN_EXE_sace-adapter-lean"))
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("start Lean adapter");
            let input = child.stdin.take().expect("stdin");
            let output = BufReader::new(child.stdout.take().expect("stdout"));
            Self {
                child,
                input: Some(input),
                output,
            }
        }

        fn call(&mut self, method: &str, params: &Value) -> Value {
            let input = self.input.as_mut().expect("open stdin");
            writeln!(
                input,
                "{}",
                json!({"id": 1, "method": method, "params": params})
            )
            .expect("write request");
            input.flush().expect("flush request");
            let mut line = String::new();
            self.output.read_line(&mut line).expect("read response");
            let response: Value = serde_json::from_str(&line).expect("JSON response");
            assert_eq!(response["ok"], true, "{response}");
            response["result"].clone()
        }
    }

    impl Drop for Sidecar {
        fn drop(&mut self) {
            drop(self.input.take());
            let _ = self.child.wait();
        }
    }

    fn proofs_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../proofs")
    }

    #[test]
    fn import_files_accepts_stdio_protocol_files_field() {
        let mut adapter = Sidecar::start();
        let root = proofs_root();
        let rel = "SACE/PinnedIndexes.lean";
        assert!(root.join(rel).is_file(), "expected proof fixture {rel}");

        let snapshot = adapter.call(
            "import_files",
            &json!({"repo_root": root, "files": [rel, "README.md"]}),
        );
        let containers = snapshot["containers"].as_object().expect("containers");
        assert_eq!(
            containers.len(),
            1,
            "expected only the requested .lean file"
        );
        let container = containers.values().next().expect("container");
        assert_eq!(container["path_meta"], rel);
        let symbols = snapshot["symbols"].as_object().expect("symbols");
        assert!(
            symbols.values().any(|symbol| symbol["kind"] == "theorem"),
            "expected imported Lean theorems from {rel}"
        );

        // Backward-compatibility fallbacks still work.
        let by_paths = adapter.call("import_files", &json!({"repo_root": root, "paths": [rel]}));
        let by_rel_paths = adapter.call(
            "import_files",
            &json!({"repo_root": root, "rel_paths": [rel]}),
        );
        assert_eq!(snapshot["snapshot_id"], by_paths["snapshot_id"]);
        assert_eq!(snapshot["snapshot_id"], by_rel_paths["snapshot_id"]);

        let full_scope = adapter.call("import_repo", &json!({"repo_root": root, "files": [rel]}));
        assert_eq!(snapshot["snapshot_id"], full_scope["snapshot_id"]);
    }

    #[test]
    fn imports_and_projects_the_sace_proof_corpus_byte_for_byte() {
        let mut adapter = Sidecar::start();
        let root = proofs_root();
        let snapshot = adapter.call("import_repo", &json!({"repo_root": root}));
        let containers = snapshot["containers"].as_object().expect("containers");
        let count_lean = |dir: &Path| {
            fs::read_dir(dir)
                .expect("proof directory")
                .filter_map(Result::ok)
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "lean"))
                .count()
        };
        let mut pending = vec![root.join("SACE")];
        let mut expected = count_lean(&root);
        while let Some(dir) = pending.pop() {
            expected += count_lean(&dir);
            pending.extend(
                fs::read_dir(dir)
                    .expect("SACE proofs")
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .filter(|path| path.is_dir()),
            );
        }
        assert!(expected >= 30);
        assert_eq!(containers.len(), expected);
        let symbols = snapshot["symbols"].as_object().expect("symbols");
        assert!(
            symbols
                .values()
                .filter(|symbol| symbol["kind"] == "theorem")
                .count()
                > 100
        );
        for (id, container) in containers {
            let path = container["path_meta"].as_str().expect("path");
            let projected = adapter.call(
                "project_container",
                &json!({"snapshot": snapshot, "container_id": id}),
            );
            assert_eq!(
                projected["files"][path].as_str().expect("source"),
                fs::read_to_string(root.join(path)).expect("proof source"),
                "{path}"
            );
        }
    }

    #[test]
    fn extracts_a_stable_theorem_contract_and_retains_reducible_bodies() {
        let mut adapter = Sidecar::start();
        let one = adapter.call(
            "parse_symbol",
            &json!({"body": "/-- proof -/\r\n@[simp] theorem test (n : Nat) : n = n := by rfl\r\n"}),
        );
        let two = adapter.call(
            "parse_symbol",
            &json!({"body": "@[simp] theorem test (n : Nat) : n = n := Eq.refl n\n"}),
        );
        assert_eq!(one["display_name"], "test");
        assert_eq!(one["doc"], "proof");
        assert_eq!(one["contract"], two["contract"]);
        let three = adapter.call(
            "parse_symbol",
            &json!({"body": "@[simp] theorem test (n : Nat) : True := by trivial\n"}),
        );
        assert_ne!(one["contract"], three["contract"]);
        let a = adapter.call("parse_symbol", &json!({"body": "abbrev value := 1\n"}));
        let b = adapter.call("parse_symbol", &json!({"body": "abbrev value := 2\n"}));
        assert_ne!(a["contract"], b["contract"]);
    }

    #[test]
    fn rejects_proof_holes_at_their_symbol_relative_line() {
        let mut adapter = Sidecar::start();
        let root = proofs_root();
        let mut snapshot = adapter.call("import_repo", &json!({"repo_root": root}));
        let (id, theorem) = snapshot["symbols"]
            .as_object_mut()
            .expect("symbols")
            .iter_mut()
            .find(|(_, sym)| sym["kind"] == "theorem")
            .expect("theorem");
        theorem["body"] = json!("theorem body : True := by\n  sorry\n");
        let id = id.clone();
        let result = adapter.call(
            "validate_scoped",
            &json!({"snapshot":snapshot, "to_check":[id]}),
        );
        assert_eq!(result["diagnostics"][0]["symbol_id"], id);
        assert_eq!(result["diagnostics"][0]["line"], 2);
    }

    #[test]
    fn lake_checks_the_projected_proof_and_maps_errors_back_to_the_symbol() {
        struct Fixture(PathBuf);

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let root =
            Fixture(std::env::temp_dir().join(format!("sace-lean-test-{}", std::process::id())));
        fs::create_dir(&root.0).expect("fixture directory");
        fs::copy(
            proofs_root().join("lean-toolchain"),
            root.0.join("lean-toolchain"),
        )
        .expect("fixture toolchain");
        fs::write(
            root.0.join("lakefile.toml"),
            "name = \"sample\"\ndefaultTargets = [\"Sample\"]\n\n[[lean_lib]]\nname = \"Sample\"\n",
        )
        .expect("fixture manifest");
        let file = root.0.join("Sample.lean");
        let original = "namespace Sample\n\ntheorem one : True := by\n  trivial\n\nend Sample\n";
        fs::write(&file, original).expect("fixture source");

        let mut adapter = Sidecar::start();
        let mut snapshot = adapter.call("import_repo", &json!({"repo_root": root.0}));
        let id = snapshot["symbols"]
            .as_object()
            .expect("symbols")
            .iter()
            .find(|(_, symbol)| symbol["kind"] == "theorem")
            .expect("theorem")
            .0
            .clone();
        let contract = snapshot["symbols"][&id]["contract"]["contract_hash"].clone();
        snapshot["symbols"][&id]["body"] =
            json!("theorem one : True := by\n  exact True.intro\n\n");
        let analyzed = adapter.call(
            "analyze_symbol",
            &json!({"snapshot": snapshot, "symbol_id": id}),
        );
        assert_eq!(analyzed["contract"]["contract_hash"], contract);
        let valid = adapter.call(
            "validate_scoped",
            &json!({"snapshot": snapshot, "to_check": [id]}),
        );
        assert_eq!(valid["diagnostics"], json!([]));

        snapshot["symbols"][&id]["body"] = json!("theorem one : True := by\n  exact 7\n\n");
        let invalid = adapter.call(
            "validate_scoped",
            &json!({"snapshot": snapshot, "to_check": [id]}),
        );
        assert_eq!(invalid["diagnostics"][0]["symbol_id"], id);
        assert_eq!(invalid["diagnostics"][0]["line"], 2);
        assert_eq!(
            fs::read_to_string(file).expect("read fixture source"),
            original
        );
    }
}

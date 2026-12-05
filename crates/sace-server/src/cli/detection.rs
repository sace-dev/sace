use sace_sgp::adapter_catalog::{self, BuiltinAdapterSpec, Detection as Trigger};
use serde_json::json;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

#[derive(Debug, serde::Serialize)]
pub(super) struct Detection {
    adapters: Vec<String>,
    missing_adapters: Vec<String>,
    project_roots: BTreeSet<PathBuf>,
}

impl Detection {
    pub(super) fn adapters(self) -> Vec<String> {
        self.adapters
    }

    pub(super) fn show_missing(&self) {
        for language in &self.missing_adapters {
            eprintln!("sace: {language} adapter unavailable, using text fallback");
        }
    }
}

pub(super) fn detect(root: &Path, home: &Path) -> super::Result<Detection> {
    let (enabled, project_roots) = tracked(root)?;
    let bin = home.join("bin");
    let mut adapters = Vec::new();
    let mut missing_adapters = Vec::new();
    for spec in enabled {
        if let Some(command) = spec.builtin_command() {
            adapters.push(format!("{}={command}", spec.language));
            continue;
        }
        if spec.sidecar.is_none() {
            continue;
        }
        if let Some(command) = sidecar_command(spec, &bin) {
            adapters.push(format!("{}={}", spec.language, json!(command)));
        } else {
            missing_adapters.push(spec.language.into());
        }
    }
    Ok(Detection {
        adapters,
        missing_adapters,
        project_roots,
    })
}

/// `(language, command)` of the CODE adapters the checkout at `root` calls for: the catalog
/// languages a tracked file's extension claims (in catalog order), run in process
/// (`builtin`) or by a packaged sidecar found in `home/bin` or on the `PATH` (skipped when
/// missing). The always-on data adapters (markdown, config, text, ...) are left out.
pub(super) fn code_adapters(root: &Path, home: &Path) -> super::Result<Vec<(String, Vec<String>)>> {
    let (enabled, _) = tracked(root)?;
    let bin = home.join("bin");
    Ok(enabled
        .into_iter()
        .filter(|spec| spec.detection == Trigger::OnExtensions)
        .filter_map(|spec| {
            let command = match spec.builtin_command() {
                Some(command) => vec![command.to_owned()],
                None => sidecar_command(spec, &bin)?
                    .iter()
                    .map(|part| part.to_string_lossy().into_owned())
                    .collect(),
            };
            Some((spec.language.to_owned(), command))
        })
        .collect())
}

/// The test suites a zero-argument `run_tests` and `sace impacted-tests` use in the checkout at
/// `root` (`sace.toml` `[tests.*]`, else auto-detected), each with whether its program can start
/// on this machine; an `{"error"}` object when `sace.toml` is invalid.
pub(super) fn test_suites(root: &Path) -> serde_json::Value {
    let layout = match crate::repo_layout::RepoLayout::for_import(root) {
        Ok(layout) => layout,
        Err(error) => return json!({ "error": error }),
    };
    let config = layout.config();
    let source = if config.is_some_and(|config| !config.tests.is_empty()) {
        "sace.toml"
    } else {
        "detected"
    };
    sace_sgp::runner_impact::discover_test_suites(root, config)
        .iter()
        .map(|suite| {
            json!({
                "name": suite.name,
                "command": suite.command,
                "cwd": suite.cwd,
                "source": source,
                "available": sace_sgp::runner_impact::suite_program_available(root, suite),
            })
        })
        .collect()
}

/// [`detect_paths`] over the files Git tracks in `root`.
fn tracked(root: &Path) -> super::Result<(Vec<&'static BuiltinAdapterSpec>, BTreeSet<PathBuf>)> {
    let output = sace_host::command("git")
        .args(["ls-files", "-z"])
        .current_dir(root)
        .output()?;
    if !output.status.success() {
        return Err("git ls-files failed while detecting adapters".into());
    }
    let paths = String::from_utf8_lossy(&output.stdout);
    Ok(detect_paths(paths.split_terminator('\0').map(Path::new)))
}

/// The command starting `spec`'s packaged sidecar: its executable, or its script under a
/// runtime, found in `bin` or on the `PATH`.
fn sidecar_command(spec: &BuiltinAdapterSpec, bin: &Path) -> Option<Vec<PathBuf>> {
    let launcher = spec.sidecar?;
    if let Some(executable) = program(bin, launcher.executable) {
        return Some(vec![executable]);
    }
    let (runtime, script) = launcher.script?;
    if !bin.join(script).is_file() {
        return None;
    }
    program(bin, runtime).map(|runtime| vec![runtime, bin.join(script)])
}

/// The catalog adapters a checkout holding `paths` needs (in catalog order: always-on
/// built-ins, then those a tracked file's extension claims) and its project roots (the
/// directories of catalog project markers, `.` for the top level).
fn detect_paths<'a>(
    paths: impl Iterator<Item = &'a Path>,
) -> (Vec<&'static BuiltinAdapterSpec>, BTreeSet<PathBuf>) {
    let mut claimed = BTreeSet::new();
    let mut project_roots = BTreeSet::new();
    for path in paths {
        if let Some(extension) = path.extension().and_then(|value| value.to_str()) {
            claimed.extend(
                adapter_catalog::CATALOG
                    .iter()
                    .filter(|spec| spec.claims_extension(extension))
                    .map(|spec| spec.language),
            );
        }
        if path
            .file_name()
            .and_then(|value| value.to_str())
            .is_some_and(adapter_catalog::is_project_marker)
            && let Some(parent) = path.parent()
        {
            project_roots.insert(if parent.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                parent.into()
            });
        }
    }
    let enabled = adapter_catalog::CATALOG
        .iter()
        .filter(|spec| match spec.detection {
            Trigger::Always => true,
            Trigger::OnExtensions => claimed.contains(spec.language),
            Trigger::Explicit => false,
        })
        .collect();
    (enabled, project_roots)
}

/// `name` in `bin`, else on `PATH`, as the absolute path it was FOUND at: never canonicalized,
/// so the stored adapter command keeps working across a `brew upgrade` (Homebrew's
/// `/opt/homebrew/bin/node` is a symlink into a versioned `Cellar` dir that cleanup deletes),
/// keeps a Volta shim's name (the shim picks the tool by the name it was invoked by), and is
/// never a verbatim `\\?\` path on Windows.
fn program(bin: &Path, name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    program_in(bin, name, &path)
}

/// [`program`] over an explicit `PATH` value.
fn program_in(bin: &Path, name: &str, path: &std::ffi::OsStr) -> Option<PathBuf> {
    let name = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    std::iter::once(bin.to_path_buf())
        .chain(std::env::split_paths(path))
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| dir.join(&name))
        .find(|path| path.is_file())
        .and_then(|path| std::path::absolute(path).ok())
}

#[cfg(test)]
mod tests {
    use super::{code_adapters, detect, test_suites};
    use std::fs;
    use std::path::Path;

    fn git_init_with_files(name: &str, files: &[(&str, &str)]) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!("sace-detect-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let init = sace_host::command("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(init.status.success());
        for &(rel, body) in files {
            let full = root.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(full, body).unwrap();
        }
        let add = sace_host::command("git")
            .args(["add", "--all"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(add.status.success());
        root
    }

    fn detect_with_empty_home(root: &Path) -> super::Detection {
        let home = root.join(".empty-sace-home");
        fs::create_dir_all(home.join("bin")).unwrap();
        detect(root, &home).unwrap()
    }

    #[test]
    fn code_adapters_are_the_detected_code_languages_without_data_adapters() {
        let root = git_init_with_files(
            "code-adapters",
            &[
                ("Cargo.toml", "[package]\nname = \"x\"\n"),
                ("src/lib.rs", "pub fn f() {}\n"),
                ("tools/x.py", "x = 1\n"),
                ("README.md", "# x\n"),
                ("fixtures/data.json", "{}\n"),
                ("spec/model.qnt", "module m {}\n"),
            ],
        );
        let home = root.join(".empty-sace-home");
        fs::create_dir_all(home.join("bin")).unwrap();
        let adapters = code_adapters(&root, &home).unwrap();
        // Quint has no built-in: its sidecar is not installed in the empty home (nor, in CI,
        // on the PATH), so it is skipped rather than failing the run.
        let languages: Vec<&str> = adapters
            .iter()
            .map(|(language, _)| language.as_str())
            .filter(|language| *language != "quint")
            .collect();
        assert_eq!(languages, ["python", "rust"]);
        assert!(
            adapters
                .iter()
                .filter(|(language, _)| language != "quint")
                .all(|(_, command)| command == &["builtin"]),
            "{adapters:?}"
        );

        let suites = test_suites(&root);
        let names: Vec<&str> = suites
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|suite| suite["name"].as_str())
            .collect();
        assert!(names.contains(&"rust"), "{suites}");
        assert!(suites[0]["available"].is_boolean(), "{suites}");
        assert_eq!(suites[0]["source"], "detected");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn enables_builtin_ts_sfc_and_python_only_when_matching_files_exist() {
        let ts_repo = git_init_with_files(
            "ts-only",
            &[
                ("src/app.ts", "export const x = 1;\n"),
                ("src/mod.mjs", "export default 1;\n"),
            ],
        );
        let ts = detect_with_empty_home(&ts_repo);
        assert!(ts.adapters.iter().any(|a| a == "typescript=builtin"));
        assert!(!ts.adapters.iter().any(|a| a == "sfc=builtin"));
        assert!(!ts.adapters.iter().any(|a| a == "python=builtin"));
        assert!(ts.missing_adapters.is_empty(), "{:?}", ts.missing_adapters);
        fs::remove_dir_all(&ts_repo).unwrap();

        let sfc_repo = git_init_with_files(
            "sfc-only",
            &[("src/App.vue", "<template><div/></template>\n")],
        );
        let sfc = detect_with_empty_home(&sfc_repo);
        assert!(sfc.adapters.iter().any(|a| a == "sfc=builtin"));
        assert!(!sfc.adapters.iter().any(|a| a == "typescript=builtin"));
        assert!(!sfc.adapters.iter().any(|a| a == "python=builtin"));
        assert!(
            sfc.missing_adapters.is_empty(),
            "{:?}",
            sfc.missing_adapters
        );
        fs::remove_dir_all(&sfc_repo).unwrap();

        let py_repo = git_init_with_files("py-only", &[("app/main.py", "x = 1\n")]);
        let py = detect_with_empty_home(&py_repo);
        assert!(py.adapters.iter().any(|a| a == "python=builtin"));
        assert!(!py.adapters.iter().any(|a| a == "typescript=builtin"));
        assert!(!py.adapters.iter().any(|a| a == "sfc=builtin"));
        assert!(py.missing_adapters.is_empty(), "{:?}", py.missing_adapters);
        fs::remove_dir_all(&py_repo).unwrap();

        let docs_repo = git_init_with_files("docs-only", &[("README.md", "# Hi\n")]);
        let docs = detect_with_empty_home(&docs_repo);
        assert!(!docs.adapters.iter().any(|a| a == "typescript=builtin"));
        assert!(!docs.adapters.iter().any(|a| a == "sfc=builtin"));
        assert!(!docs.adapters.iter().any(|a| a == "python=builtin"));
        assert!(docs.missing_adapters.is_empty());
        fs::remove_dir_all(&docs_repo).unwrap();
    }

    /// #248 / #200: every catalog extension enables exactly its catalog spec, and every
    /// built-in route detection writes is one the registry parses and wires.
    #[test]
    fn detection_is_driven_by_the_adapter_catalog() {
        use super::detect_paths;
        use crate::registry::{parse_adapter_spec, spawn_adapters_checked};
        use sace_sgp::adapter_catalog::{CATALOG, Detection};

        let always: Vec<&str> = CATALOG
            .iter()
            .filter(|spec| spec.detection == Detection::Always)
            .map(|spec| spec.language)
            .collect();
        let (none, roots) = detect_paths(std::iter::empty());
        assert_eq!(
            none.iter().map(|spec| spec.language).collect::<Vec<_>>(),
            always
        );
        assert!(roots.is_empty());
        for spec in CATALOG {
            for ext in spec.extensions {
                let file = format!("src/file.{ext}");
                let (enabled, _) = detect_paths(std::iter::once(Path::new(&file)));
                let extra: Vec<&str> = enabled
                    .iter()
                    .map(|enabled| enabled.language)
                    .filter(|language| !always.contains(language))
                    .collect();
                assert_eq!(extra, [spec.language], "{file}");
            }
            for marker in spec.project_markers {
                let file = format!("pkg/{marker}");
                let (_, roots) = detect_paths(std::iter::once(Path::new(&file)));
                assert!(roots.contains(Path::new("pkg")), "{marker}");
            }
        }
        let all_files: Vec<String> = CATALOG
            .iter()
            .flat_map(|spec| spec.extensions.iter().map(|ext| format!("a.{ext}")))
            .collect();
        let (enabled, _) = detect_paths(all_files.iter().map(Path::new));
        let routes: Vec<(String, Vec<String>)> = enabled
            .iter()
            .filter_map(|spec| {
                spec.builtin_command()
                    .map(|command| format!("{}={command}", spec.language))
            })
            .map(|raw| parse_adapter_spec(&raw).unwrap())
            .collect();
        assert!(
            routes
                .iter()
                .any(|(language, argv)| language == "text" && argv == &["builtin:**".to_owned()])
        );
        spawn_adapters_checked(&routes, None, false).unwrap();
    }

    /// #221: a PATH hit is stored as found (the Homebrew / Volta symlink), not its target.
    #[cfg(unix)]
    #[test]
    fn detected_programs_keep_the_path_entry_they_were_found_at() {
        use super::program_in;

        let root = std::env::temp_dir().join(format!("sace-detect-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let cellar = root.join("Cellar/node/23.1.0/bin");
        let bin = root.join("bin");
        fs::create_dir_all(&cellar).unwrap();
        fs::create_dir_all(&bin).unwrap();
        fs::write(cellar.join("node"), "#!/bin/sh\n").unwrap();
        sace_host::link_any(&cellar.join("node"), &bin.join("node")).unwrap();
        let path = std::env::join_paths([bin.as_path()]).unwrap();
        let found = program_in(&root.join("sace-bin"), "node", &path).unwrap();
        assert_eq!(found, bin.join("node"));
        assert!(
            fs::symlink_metadata(&found)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(program_in(&root.join("sace-bin"), "absent", &path), None);
        fs::remove_dir_all(&root).unwrap();
    }
}

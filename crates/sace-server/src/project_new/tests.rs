use super::*;

const PLACEHOLDERS: [&str; 9] = [
    "__DESC_JSON__",
    "__DESCRIPTION__",
    "__TEMPLATE__",
    "__USAGE__",
    "__TITLE__",
    "__NPM__",
    "__CRATE__",
    "__MODULE__",
    "__NAME__",
];

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "sace-project-new-{}-{tag}-{}",
        std::process::id(),
        STAGING_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    dir
}

fn request(name: &str, template: ProjectTemplate) -> NewProjectRequest {
    NewProjectRequest {
        name: name.to_string(),
        template,
        description: Some("Demo \"quoted\" \\ app".to_string()),
        init_git: false,
    }
}

fn file<'a>(files: &'a [TemplateFile], path: &str) -> &'a str {
    files
        .iter()
        .find(|f| f.path == path)
        .map_or_else(|| panic!("missing {path}"), |f| f.contents.as_str())
}

#[test]
fn template_names_round_trip_and_unknown_is_rejected() {
    for template in ProjectTemplate::ALL {
        assert_eq!(ProjectTemplate::parse(template.as_str()), Ok(template));
        let wire = serde_json::to_value(template).unwrap();
        assert_eq!(wire, serde_json::json!(template.as_str()));
    }
    assert_eq!(
        ProjectTemplate::parse("cobol"),
        Err(ProjectError::UnknownTemplate("cobol".to_string()))
    );
    assert!(ProjectTemplate::parse("Rust").is_err());
    assert_eq!(ProjectTemplate::default(), ProjectTemplate::Empty);
}

#[test]
fn every_template_is_deterministic_and_well_formed() {
    for template in ProjectTemplate::ALL {
        let description = Some("Demo \"quoted\" \\ app");
        let files = template_files(template, "My.App-1", description);
        assert_eq!(files, template_files(template, "My.App-1", description));
        assert!(
            files.windows(2).all(|w| w[0].path < w[1].path),
            "{template}"
        );
        assert!(file(&files, "README.md").starts_with("# My.App-1\n"));
        assert!(file(&files, "README.md").contains("Demo \"quoted\" \\ app"));
        for f in &files {
            assert!(!f.contents.is_empty(), "{template}: {}", f.path);
            for placeholder in PLACEHOLDERS {
                assert!(!f.contents.contains(placeholder), "{template}: {}", f.path);
            }
            assert!(!f.path.starts_with('/') && !f.path.contains(".."));
            let is_json = Path::new(f.path)
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
            if is_json {
                let parsed: serde_json::Value = serde_json::from_str(&f.contents)
                    .unwrap_or_else(|e| panic!("{template}: {} is not JSON: {e}", f.path));
                if f.path == "package.json" {
                    assert_eq!(parsed["name"], "my.app-1");
                    assert_eq!(parsed["description"], "Demo \"quoted\" \\ app");
                }
            }
        }
    }
}

#[test]
fn templates_carry_their_stack_files() {
    let paths = |template| -> Vec<&'static str> {
        template_files(template, "demo", None)
            .into_iter()
            .map(|f| f.path)
            .collect()
    };
    assert_eq!(paths(ProjectTemplate::Empty), [".gitignore", "README.md"]);
    assert!(paths(ProjectTemplate::Typescript).contains(&"src/index.ts"));
    assert!(paths(ProjectTemplate::React).contains(&"src/App.tsx"));
    assert!(paths(ProjectTemplate::Nextjs).contains(&"app/page.tsx"));
    assert!(paths(ProjectTemplate::Angular).contains(&"angular.json"));
    assert!(paths(ProjectTemplate::Rust).contains(&"Cargo.toml"));
    assert!(paths(ProjectTemplate::Python).contains(&"pyproject.toml"));
    let rust = template_files(ProjectTemplate::Rust, "9lives.x", None);
    assert!(file(&rust, "Cargo.toml").contains("name = \"app-9lives-x\""));
    assert!(file(&rust, "Cargo.toml").contains("description = \"A new Rust project.\""));
    let python = template_files(ProjectTemplate::Python, "my-app", None);
    assert!(file(&python, "pyproject.toml").contains("packages = [\"src/my_app\"]"));
    assert!(file(&python, "src/__main__.py").starts_with("from my_app import greeting"));
}

#[test]
fn names_and_descriptions_are_validated() {
    for bad in [
        "",
        ".hidden",
        "../escape",
        "a/b",
        "a b",
        "new",
        "NEW",
        "x\0y",
    ] {
        assert!(
            matches!(
                validate_project_name(bad),
                Err(ProjectError::InvalidName(_))
            ),
            "{bad:?}"
        );
    }
    for good in ["demo", "My.App-1", "a_b"] {
        assert_eq!(validate_project_name(good), Ok(()), "{good}");
    }
    let mut long = request("demo", ProjectTemplate::Empty);
    long.description = Some("x".repeat(MAX_DESCRIPTION_LEN + 1));
    assert!(matches!(
        validate_request(&long),
        Err(ProjectError::InvalidDescription(_))
    ));
    long.description = Some("two\nlines".to_string());
    assert!(matches!(
        validate_request(&long),
        Err(ProjectError::InvalidDescription(_))
    ));
}

#[test]
fn request_body_rejects_unknown_fields_and_templates() {
    let parsed: NewProjectRequest =
        serde_json::from_str(r#"{"name":"demo","template":"rust"}"#).unwrap();
    assert_eq!(parsed.template, ProjectTemplate::Rust);
    assert!(!parsed.init_git);
    let defaulted: NewProjectRequest = serde_json::from_str(r#"{"name":"demo"}"#).unwrap();
    assert_eq!(defaulted.template, ProjectTemplate::Empty);
    assert!(serde_json::from_str::<NewProjectRequest>(r#"{"name":"d","x":1}"#).is_err());
    assert!(
        serde_json::from_str::<NewProjectRequest>(r#"{"name":"d","template":"cobol"}"#).is_err()
    );
}

#[test]
fn every_template_scaffolds_without_git() {
    let dir = scratch("all");
    for template in ProjectTemplate::ALL {
        let name = format!("demo-{template}");
        let root = scaffold_project(&dir, &request(&name, template)).unwrap();
        assert_eq!(root, sace_host::canonical_plain(&dir.join(&name)).unwrap());
        assert!(!root.join(".git").exists(), "{template}: zero Git");
        for f in template_files(template, &name, Some("Demo \"quoted\" \\ app")) {
            let on_disk = fs::read_to_string(root.join(scaffold_path(template, &name, &f)))
                .unwrap_or_else(|e| panic!("{template}: {}: {e}", f.path));
            assert_eq!(on_disk, f.contents);
        }
    }
    let python = dir.join("demo-python");
    assert!(python.join("src/demo_python/__init__.py").is_file());
    assert!(python.join("tests/test_main.py").is_file());
    let leftovers: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
        .collect();
    assert!(leftovers.is_empty(), "no staging dirs remain");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn duplicates_conflict_and_failures_leave_nothing_behind() {
    let dir = scratch("dup");
    let first = request("dup", ProjectTemplate::Rust);
    scaffold_project(&dir, &first).unwrap();
    assert!(matches!(
        scaffold_project(&dir, &first),
        Err(ProjectError::AlreadyExists(_))
    ));
    assert!(matches!(
        scaffold_project(&dir, &request("../escape", ProjectTemplate::Empty)),
        Err(ProjectError::InvalidName(_))
    ));
    assert!(!dir.join("escape").exists() && !dir.parent().unwrap().join("escape").exists());
    remove_project(&dir, "dup").unwrap();
    assert!(!dir.join("dup").exists());
    remove_project(&dir, "dup").unwrap();
    assert!(remove_project(&dir, "..").is_err());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn init_git_creates_a_repository_only_when_asked() {
    let git_available = sace_host::command("git")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success());
    if !git_available {
        return;
    }
    let dir = scratch("git");
    let mut with_git = request("with-git", ProjectTemplate::Typescript);
    with_git.init_git = true;
    let root = scaffold_project(&dir, &with_git).unwrap();
    assert!(root.join(".git").is_dir());
    assert!(root.join("package.json").is_file());
    let _ = fs::remove_dir_all(&dir);
}

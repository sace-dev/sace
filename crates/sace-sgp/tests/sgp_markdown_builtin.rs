//! The real `sace-sgp` binary with `--adapter markdown=builtin` (in-process Markdown / Cursor
//! rules adapter, no sidecar) over the persistent `SQLite` store: import, search, `callers`,
//! heading renames caught through closure slices, `.mdc` frontmatter validation.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design; \
              clippy.toml's allow-*-in-tests only covers #[test]/#[cfg(test)] items"
)]

use sace_adapter_md::{MarkdownAdapter, MarkdownOverlay};
use sace_adapter_text::TextAdapter;
use sace_engine::{Clock as _, LanguageAdapter, ObjectStore as _, RouterAdapter};
use sace_sgp::adapter_catalog::{self as catalog, Wiring};
use sace_sgp::{SgpServer, ToolRequest};
use sace_store_sqlite::SqliteStore;
use serde_json::{Value, json};
use std::fs;

struct McpClient {
    server: SgpServer,
    store: SqliteStore,
    adapter: Box<dyn LanguageAdapter>,
}

impl McpClient {
    fn spawn(args: &[&str]) -> Self {
        let mut db_path: Option<String> = None;
        let mut import_dir: Option<String> = None;
        let mut cache_cap: usize = 32;
        let mut no_default_text = false;
        let mut adapters: Vec<String> = Vec::new();
        let mut i = 0;
        while i < args.len() {
            match args[i] {
                "--db" => {
                    db_path = Some(args[i + 1].to_string());
                    i += 2;
                }
                "--import" => {
                    import_dir = Some(args[i + 1].to_string());
                    i += 2;
                }
                "--cache-cap" => {
                    cache_cap = args[i + 1].parse().unwrap();
                    i += 2;
                }
                "--adapter" => {
                    adapters.push(args[i + 1].to_string());
                    i += 2;
                }
                "--no-default-text" => {
                    no_default_text = true;
                    i += 1;
                }
                other => panic!("unexpected test spawn flag: {other}"),
            }
        }
        let mut router = RouterAdapter::new();
        let mut use_markdown = false;
        let mut explicit_text = false;
        for spec in &adapters {
            let (lang, rhs) = spec.split_once('=').expect("adapter spec lang=rhs");
            if lang == "markdown" && rhs == "builtin" {
                use_markdown = true;
                continue;
            }
            if lang == sace_adapter_text::LANGUAGE && rhs.starts_with("builtin") {
                explicit_text = true;
                let text = TextAdapter::from_builtin_command(rhs, &[])
                    .unwrap_or_else(|| Err("not a built-in text route".into()))
                    .unwrap();
                router.register_fallback(lang.to_string(), Box::new(text));
                router.set_import_path_discovery(lang, sace_sgp::text_import_candidates);
                continue;
            }
            let wiring = catalog::builtin_wiring(lang)
                .unwrap_or_else(|| panic!("unsupported builtin in test: {spec}"));
            match wiring {
                Wiring::Router(ctor) => {
                    router.register(lang.to_string(), ctor());
                    router.set_import_path_discovery(lang, sace_sgp::git_import_candidates);
                }
                other => panic!("unsupported wiring in test: {other:?}"),
            }
        }
        if use_markdown {
            router.reserve_language("markdown");
        }
        if !explicit_text && !no_default_text {
            router.register_fallback(
                sace_adapter_text::LANGUAGE.to_string(),
                Box::new(
                    TextAdapter::from_builtin_command(sace_adapter_text::CATCH_ALL_BUILTIN, &[])
                        .unwrap()
                        .unwrap(),
                ),
            );
            router.set_import_path_discovery(
                sace_adapter_text::LANGUAGE,
                sace_sgp::text_import_candidates,
            );
        }
        let adapter: Box<dyn LanguageAdapter> = if use_markdown {
            Box::new(MarkdownOverlay::new(
                Box::new(router),
                MarkdownAdapter::new(),
            ))
        } else {
            Box::new(router)
        };
        let mut store =
            SqliteStore::open(db_path.as_deref().expect("--db required"), cache_cap).unwrap();
        if let Some(dir) = import_dir {
            let snap = adapter.import_repo(&dir).unwrap();
            let snap_id = store.put_snapshot(snap).unwrap();
            let root = sace_model::Commit::new(
                vec![],
                snap_id,
                "test-import",
                0,
                std::collections::BTreeSet::new(),
            )
            .with_meta(
                Some(format!("initial import of {dir}")),
                Some(sace_sgp::SystemClock.now_ms()),
            );
            let cid = store.put_commit(root).unwrap();
            store.cas_ref("main", None, cid).unwrap();
        }
        let server = SgpServer::new(8, 200);
        Self {
            server,
            store,
            adapter,
        }
    }

    fn call(&mut self, method: &str, params: &Value) -> Value {
        let msg = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let resp = self
            .server
            .handle_jsonrpc(&mut self.store, self.adapter.as_ref(), "test", &msg)
            .expect("jsonrpc reply");
        assert!(resp.get("error").is_none(), "jsonrpc error: {resp}");
        resp["result"].clone()
    }

    fn tool(&mut self, name: &str, arguments: &Value) -> Value {
        let resp = self.server.handle(
            &mut self.store,
            self.adapter.as_ref(),
            &ToolRequest {
                session_id: "test".into(),
                tool: name.into(),
                params: arguments.clone(),
            },
        );
        serde_json::to_value(resp).unwrap()
    }

    /// One tx of `(symbol_id, old, new)` replacements; returns the commit response.
    fn edit(&mut self, edits: &[(&str, &str, &str)]) -> Value {
        let tx = self.tool("begin_tx", &json!({}))["result"]["tx_id"]
            .as_u64()
            .unwrap();
        for (sid, old, new) in edits {
            let r = self.tool(
                "replace_in_symbol",
                &json!({ "tx_id": tx, "symbol_id": sid, "old": old, "new": new }),
            );
            assert_ne!(r["ok"], json!(false), "replace_in_symbol {sid}: {r}");
        }
        let res = self.tool("commit", &json!({ "tx_id": tx }));
        if res["ok"] != json!(true) {
            self.tool("abort", &json!({ "tx_id": tx }));
        }
        res
    }

    fn callers(&mut self, sid: &str) -> String {
        self.tool("callers", &json!({ "symbol_id": sid }))["result"]["callers"].to_string()
    }
}

const A_MD: &str = "# Guide\n\n## Usage\n\nSee [the API](./b.md#old-heading).\n\n## Notes\n\nLegacy [dead](./missing.md) link.\n";
const B_MD: &str = "# B\n\n## Old Heading\n\nContent.\n";
const C_MD: &str = "# C\n\n## A\n\nText a.\n";
const RULE_MDC: &str = "---\ndescription: Docs style\nglobs: \"**/*.md\"\nalwaysApply: false\n---\n\n# Docs rules\n\nKeep links relative.\n";

#[test]
fn sace_sgp_markdown_builtin_end_to_end() {
    let base = std::env::temp_dir().join(format!("sace-sgp-md-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let proj = base.join("proj");
    fs::create_dir_all(proj.join(".cursor/rules")).unwrap();
    fs::write(proj.join("a.md"), A_MD).unwrap();
    fs::write(proj.join("b.md"), B_MD).unwrap();
    fs::write(proj.join("c.md"), C_MD).unwrap();
    fs::write(proj.join(".cursor/rules/docs.mdc"), RULE_MDC).unwrap();
    let db = base.join("md.sace.db");
    let mut c = McpClient::spawn(&[
        "--db",
        db.to_str().unwrap(),
        "--import",
        proj.to_str().unwrap(),
        "--adapter",
        "markdown=builtin",
        "--cache-cap",
        "0",
    ]);
    c.call(
        "initialize",
        &json!({ "protocolVersion": "2024-11-05", "capabilities": {}, "clientInfo": { "name": "md", "version": "0" } }),
    );

    let id = |path: &str, section: &str| {
        let hash = sace_model::sha256_hex(path.as_bytes());
        format!("sym_md_{hash}__{section}")
    };
    let usage = id("a.md", "usage");
    let old = id("b.md", "old_heading");
    let c_a = id("c.md", "a");
    let fm = id(".cursor/rules/docs.mdc", "frontmatter");
    let (usage, old, c_a, fm) = (usage.as_str(), old.as_str(), c_a.as_str(), fm.as_str());
    // Sections are searchable by title, and `.mdc` rules by description.
    let hits = c.tool("search_symbols", &json!({ "query": "Old Heading" }));
    assert!(hits.to_string().contains(old), "{hits}");
    let hits = c.tool(
        "search_symbols",
        &json!({ "query": "docs style rules", "mode": "semantic" }),
    );
    assert!(hits.to_string().contains(fm), "{hits}");
    assert!(c.callers(old).contains(usage));

    // A first delta commit (the import snapshot is no longer what HEAD is), then a BRAND-NEW
    // cross-file link from c.md, whose closure slice does not contain b.md.
    let r = c.edit(&[(c_a, "Text a.", "Text a, edited.")]);
    assert_eq!(r["ok"], json!(true), "{r}");
    let r = c.edit(&[(
        c_a,
        "Text a, edited.",
        "Text a, see [B](./b.md#old-heading).",
    )]);
    assert_eq!(r["ok"], json!(true), "{r}");
    assert!(c.callers(old).contains(c_a), "new link recorded as an edge");

    // Renaming the heading while fixing only a.md is rejected through c.md's link.
    let r = c.edit(&[
        (old, "## Old Heading", "## New Heading"),
        (usage, "b.md#old-heading", "b.md#new-heading"),
    ]);
    let text = r.to_string();
    assert_eq!(r["ok"], json!(false), "{text}");
    assert!(
        text.contains(c_a) && text.contains("#old-heading"),
        "{text}"
    );
    // Fixing every caller lands.
    let r = c.edit(&[
        (old, "## Old Heading", "## New Heading"),
        (usage, "b.md#old-heading", "b.md#new-heading"),
        (c_a, "b.md#old-heading", "b.md#new-heading"),
    ]);
    assert_eq!(r["ok"], json!(true), "{r}");

    // A new broken link is rejected (baseline-delta), the legacy one is not.
    let r = c.edit(&[(usage, "See ", "See [gone](./gone.md) and ")]);
    assert_eq!(r["ok"], json!(false), "{r}");
    assert!(r.to_string().contains("newly broken link"), "{r}");
    let r = c.edit(&[(&id("a.md", "notes"), "Legacy", "Old legacy")]);
    assert_eq!(r["ok"], json!(true), "{r}");

    // Cursor rule frontmatter types are enforced.
    let r = c.edit(&[(fm, "alwaysApply: false", "alwaysApply: maybe")]);
    assert_eq!(r["ok"], json!(false), "{r}");
    assert!(r.to_string().contains("must be a boolean"), "{r}");

    drop(c);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn markdown_source_line_matches_exact_1_based_file_lines() {
    let base = std::env::temp_dir().join(format!("sace-sgp-md-lines-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let repo = base.join("repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(
        repo.join("README.md"),
        "# First\n\nIntro line.\n\n## Second\n\nBody two.\n\n## Third\n\nBody three.\n",
    )
    .unwrap();

    let mut c = McpClient::spawn(&[
        "--db",
        base.join("sace.db").to_str().unwrap(),
        "--import",
        repo.to_str().unwrap(),
        "--adapter",
        "markdown=builtin",
    ]);
    let outline = c.tool("read_container", &json!({"path": "README.md"}));
    assert_eq!(outline["ok"], json!(true), "{outline}");
    let members = outline["result"]["outline"].as_array().unwrap();
    let find_id = |needle: &str| {
        members
            .iter()
            .find(|m| m["name"].as_str().unwrap().contains(needle))
            .unwrap_or_else(|| panic!("missing `{needle}` in {members:?}"))["symbol_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let second_id = find_id("Second");
    let third_id = find_id("Third");

    let second = c.tool("read_symbol", &json!({"symbol_id": second_id}));
    assert_eq!(second["ok"], json!(true), "{second}");
    assert_eq!(second["result"]["source_line"], json!(5), "{second}");

    let third = c.tool("read_symbol", &json!({"symbol_id": third_id}));
    assert_eq!(third["ok"], json!(true), "{third}");
    assert_eq!(third["result"]["source_line"], json!(9), "{third}");

    drop(c);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn all_wave1_builtin_adapters_import_via_sace_sgp() {
    let base = std::env::temp_dir().join(format!("sace-sgp-wave1-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let repo = base.join("repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("doc.md"), "# Doc\n\nHello.\n").unwrap();
    fs::write(repo.join("app.css"), ".btn { color: red; }\n").unwrap();
    fs::write(
        repo.join("page.html"),
        "<!DOCTYPE html>\n<html><body><main id=\"app\"><p>Hi</p></main></body></html>\n",
    )
    .unwrap();
    fs::write(repo.join("settings.toml"), "[server]\nport = 8443\n").unwrap();
    fs::write(
        repo.join("schema.sql"),
        "CREATE TABLE users (id INTEGER PRIMARY KEY);\n",
    )
    .unwrap();

    let mut c = McpClient::spawn(&[
        "--db",
        base.join("sace.db").to_str().unwrap(),
        "--import",
        repo.to_str().unwrap(),
        "--adapter",
        "markdown=builtin",
        "--adapter",
        "css=builtin",
        "--adapter",
        "html=builtin",
        "--adapter",
        "config=builtin",
        "--adapter",
        "sql=builtin",
    ]);
    let res = c.tool("list_containers", &json!({}));
    assert_eq!(res["ok"], json!(true), "{res}");
    let paths: Vec<String> = res["result"]["containers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["path"].as_str().unwrap().to_string())
        .collect();
    for expected in [
        "doc.md",
        "app.css",
        "page.html",
        "settings.toml",
        "schema.sql",
    ] {
        assert!(
            paths.iter().any(|p| p == expected),
            "missing {expected} in {paths:?}"
        );
    }
    drop(c);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn polyglot_default_text_fallback_can_be_disabled_or_overridden() {
    let base = std::env::temp_dir().join(format!("sace-sgp-default-text-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let repo = base.join("repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("README.md"), "# A document\n").unwrap();
    fs::write(repo.join("spec.tla"), "---- MODULE Spec ----\r\n====").unwrap();
    fs::write(repo.join("notes.txt"), "notes\n").unwrap();

    for (database, options, spec_language, notes_language) in [
        ("default.db", &[][..], Some("text"), Some("text")),
        ("disabled.db", &["--no-default-text"][..], None, None),
        (
            "custom.db",
            &["--adapter", "text=builtin:.txt"][..],
            None,
            Some("text"),
        ),
    ] {
        let db = base.join(database);
        let mut args = vec![
            "--db",
            db.to_str().unwrap(),
            "--import",
            repo.to_str().unwrap(),
            "--adapter",
            "markdown=builtin",
        ];
        args.extend_from_slice(options);
        let mut client = McpClient::spawn(&args);
        let result = client.tool("list_containers", &json!({}));
        assert_eq!(result["ok"], json!(true), "{result}");
        let containers = result["result"]["containers"].as_array().unwrap();
        let language = |path: &str| {
            containers
                .iter()
                .find(|container| container["path"] == path)
                .and_then(|container| container["language"].as_str())
        };
        assert_eq!(language("README.md"), Some("markdown"));
        assert_eq!(language("spec.tla"), spec_language);
        assert_eq!(language("notes.txt"), notes_language);
    }
    fs::remove_dir_all(base).unwrap();
}

#[test]
fn hcl_builtin_imports_projects_and_renames_via_sace_sgp() {
    const MAIN_TF: &str = "# Inputs.\nvariable \"region\" {\n  type = string\n}\n\nprovider \"aws\" {\n  region = var.region # var.region\n}\n\noutput \"where\" {\n  value = \"in ${var.region}\"\n}\n";
    let base = std::env::temp_dir().join(format!("sace-sgp-hcl-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let repo = base.join("repo");
    fs::create_dir_all(repo.join("infra")).unwrap();
    fs::write(repo.join("infra/main.tf"), MAIN_TF).unwrap();
    fs::write(repo.join("infra/prod.tfvars"), "region = \"eu-west-1\"\n").unwrap();

    let mut c = McpClient::spawn(&[
        "--db",
        base.join("sace.db").to_str().unwrap(),
        "--import",
        repo.to_str().unwrap(),
        "--adapter",
        "hcl=builtin",
    ]);
    let full = c.tool(
        "read_container",
        &json!({"path": "infra/main.tf", "bodies": true}),
    );
    assert_eq!(full["ok"], json!(true), "{full}");
    assert!(
        full.to_string().contains("var.region # var.region"),
        "{full}"
    );

    let hits = c.tool(
        "search_symbols",
        &json!({"query": "region", "kind": "variable"}),
    );
    let sid = hits["result"]["matches"][0]["symbol_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no variable hit: {hits}"))
        .to_string();
    assert!(c.callers(&sid).contains("where"), "callers of {sid}");

    // Renaming the definition alone leaves `var.region` dangling: the HCL check rejects it.
    let r = c.edit(&[(&sid, "variable \"region\"", "variable \"aws_region\"")]);
    assert_eq!(r["ok"], json!(false), "{r}");
    assert!(
        r.to_string().contains("unresolved reference `var.region`"),
        "{r}"
    );

    let tx = c.tool("begin_tx", &json!({}))["result"]["tx_id"]
        .as_u64()
        .unwrap();
    let r = c.tool(
        "rename_symbol",
        &json!({"tx_id": tx, "symbol_id": sid, "new_name": "aws_region"}),
    );
    assert_eq!(r["ok"], json!(true), "{r}");
    let res = c.tool("commit", &json!({ "tx_id": tx }));
    assert_eq!(res["ok"], json!(true), "{res}");

    let full = c.tool(
        "read_container",
        &json!({"path": "infra/main.tf", "bodies": true}),
    );
    let text = full.to_string();
    assert!(text.contains("variable \\\"aws_region\\\""), "{text}");
    assert!(
        text.contains("region = var.aws_region # var.region"),
        "{text}"
    );
    assert!(text.contains("in ${var.aws_region}"), "{text}");

    drop(c);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn builtin_partial_imports_skip_build_directories_and_symlinks() {
    use sace_engine::LanguageAdapter;

    let base = std::env::temp_dir().join(format!("sace-partial-path-{}", std::process::id()));
    let root = base.join("repo");
    let outside = base.join("outside");
    fs::create_dir_all(root.join("build")).unwrap();
    fs::create_dir_all(&outside).unwrap();
    #[cfg(unix)]
    sace_host::link_any(&outside, &root.join("alias")).unwrap();
    let adapters: [(&dyn LanguageAdapter, &str, &str); 6] = [
        (&sace_adapter_config::ConfigAdapter::new(), "x.json", "{}\n"),
        (&sace_adapter_css::CssAdapter::new(), "x.css", ".rule {}\n"),
        (
            &sace_adapter_html::HtmlAdapter::new(),
            "x.html",
            "<p>hi</p>\n",
        ),
        (&MarkdownAdapter::new(), "x.md", "# Heading\n"),
        (&sace_adapter_sql::SqlAdapter::new(), "x.sql", "SELECT 1;\n"),
        (
            &sace_adapter_hcl::HclAdapter::new(),
            "x.tf",
            "locals { x = 1 }\n",
        ),
    ];
    for (adapter, name, text) in adapters {
        fs::write(root.join(name), text).unwrap();
        fs::write(root.join("build").join(name), text).unwrap();
        fs::write(outside.join(name), text).unwrap();
        #[cfg(unix)]
        sace_host::link_any(&outside.join(name), &root.join(format!("link-{name}"))).unwrap();
        let paths = [
            name.to_owned(),
            format!("build/{name}"),
            format!("alias/{name}"),
            format!("link-{name}"),
            format!("../outside/{name}"),
        ];
        let partial = adapter
            .import_files(root.to_str().unwrap(), &paths)
            .unwrap();
        let imported: Vec<_> = partial
            .containers
            .values()
            .map(|container| container.path_meta.as_str())
            .collect();
        assert_eq!(imported, [name], "{}", adapter.language());
    }
    fs::remove_dir_all(&base).unwrap();
}

#[test]
fn git_discovery_routes_only_visible_and_admitted_paths() {
    use sace_engine::{LanguageAdapter, RouterAdapter};
    use std::sync::Arc;

    let root = std::env::temp_dir().join(format!("sace-routed-git-{}", std::process::id()));
    fs::create_dir_all(root.join("pkg")).unwrap();
    assert!(
        sace_host::command("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .unwrap()
            .success()
    );
    for (path, body) in [
        ("pkg/.gitignore", "*.css\n!keep.css\n*.md\n!keep.md\n"),
        ("pkg/keep.md", "# Included docs\n"),
        ("pkg/hide.md", "# Ignored docs\n"),
        ("pkg/keep.css", ".keep {}\n"),
        ("pkg/hide.css", ".hide {}\n"),
        ("pkg/hide.json", "{}\n"),
        ("pkg/no-route.txt", "excluded\n"),
        ("pkg/notes.txt", "imported by fallback\n"),
    ] {
        fs::write(root.join(path), body).unwrap();
    }
    fs::write(root.join(".git/info/exclude"), "hide.json\n").unwrap();

    let mut router = RouterAdapter::new()
        .with("css", Box::new(sace_adapter_css::CssAdapter::new()))
        .with(
            "config",
            Box::new(sace_adapter_config::ConfigAdapter::new()),
        )
        .with_fallback("text", Box::new(TextAdapter::from_spec("**").unwrap()));
    router.set_path_filter(Arc::new(|_, path| path != "pkg/no-route.txt"));
    for language in ["config", "css"] {
        router.set_import_path_discovery(language, sace_sgp::git_import_candidates);
    }
    router.set_import_path_discovery("text", sace_sgp::text_import_candidates);

    router.reserve_language("markdown");
    let overlay = MarkdownOverlay::new(Box::new(router), MarkdownAdapter::new());
    let snapshot = overlay.import_repo(root.to_str().unwrap()).unwrap();
    let paths: std::collections::BTreeSet<_> = snapshot
        .containers
        .values()
        .map(|container| (container.path_meta.as_str(), container.language.as_str()))
        .collect();
    assert!(paths.contains(&("pkg/keep.css", "css")));
    assert!(paths.contains(&("pkg/notes.txt", "text")));
    assert!(paths.contains(&("pkg/keep.md", "markdown")));
    for excluded in [
        "pkg/hide.css",
        "pkg/hide.json",
        "pkg/hide.md",
        "pkg/no-route.txt",
    ] {
        assert!(paths.iter().all(|(path, _)| *path != excluded), "{paths:?}");
    }
    fs::remove_dir_all(root).unwrap();
}

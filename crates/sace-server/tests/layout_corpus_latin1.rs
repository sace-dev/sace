//! A checkout whose AGRIS-style fixture is stored as ISO-8859-1.

use sace_host::{SOURCE_ENCODINGS_PATH, ScratchDir};
use sace_server::registry::{RegistryConfig, RepoRegistry};
use sace_sgp::{SgpServer, SystemClock, ToolRequest};
use serde_json::{Value, json};
use std::{fs, path::Path, sync::Arc};

const FIXTURE: &str = "fixtures/tickets-out-agris-fil.golden.FIL";
const BODY: &[u8] = b"# caf\xe9\r\nGLI;Poids net;41\r\n";

fn git(root: &Path, args: &[&str]) -> std::io::Result<Vec<u8>> {
    let output = sace_host::command("git")
        .args(["-c", "color.ui=false"])
        .args(args)
        .current_dir(root)
        .output()?;
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}

#[test]
fn legacy_fixture_round_trips_through_import_commit_and_export() {
    let scratch = ScratchDir::new("layout-latin1").unwrap();
    let checkout = scratch.path().join("repo");
    fs::create_dir_all(checkout.join("fixtures")).unwrap();
    fs::write(
        checkout.join(SOURCE_ENCODINGS_PATH),
        format!("latin-1 {FIXTURE}\n"),
    )
    .unwrap();
    fs::write(checkout.join(FIXTURE), BODY).unwrap();
    fs::write(checkout.join(".gitattributes"), "*.FIL -text diff\n").unwrap();
    fs::write(checkout.join("fixtures/opaque.FIL"), b"\xff\0\xff").unwrap();
    git(&checkout, &["init", "-q", "--template="]).unwrap();
    git(&checkout, &["add", "--all"]).unwrap();
    git(
        &checkout,
        &[
            "-c",
            "user.name=SACE Test",
            "-c",
            "user.email=sace@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "fixture",
        ],
    )
    .unwrap();

    let registry = RepoRegistry::open(
        RegistryConfig::new(scratch.path().join("data")),
        Arc::new(SystemClock),
    )
    .unwrap();
    registry
        .import_repo_with_adapters(
            "fixture",
            &checkout,
            "seed",
            vec![("text".to_owned(), vec!["builtin:**".to_owned()])],
        )
        .unwrap();
    let repo = registry.open_or_get("fixture").unwrap();
    let mut sgp = SgpServer::new(4, 0).with_repo_root(&checkout);
    let mut tool = |tool: &str, params: Value| {
        let reply = repo.sgp().with_writer_store(|store| {
            sgp.handle(
                store,
                repo.adapter().as_ref(),
                &ToolRequest {
                    session_id: "latin1-corpus".to_owned(),
                    tool: tool.to_owned(),
                    params,
                },
            )
        });
        assert!(reply.ok, "{tool}: {}", reply.result);
        reply.result
    };
    let base = tool("head", json!({}))["commit_id"].clone();
    let outline = tool("read_container", json!({ "path": FIXTURE }));
    let symbol = outline["outline"][0]["symbol_id"].clone();
    assert!(symbol.is_string(), "{outline}");
    let before = tool("read_symbol", json!({ "symbol_id": symbol }))["symbol"]["body"].clone();
    assert_eq!(before, "# café\r\nGLI;Poids net;41\r\n");

    let check = tool(
        "run_tests",
        json!({
            "command": "git",
            "args": ["hash-object", "--no-filters", FIXTURE],
            "projection": "full",
            "no_cache": true
        }),
    );
    assert_eq!(check["passed"], true, "{check}");
    let hash = git(&checkout, &["hash-object", "--no-filters", FIXTURE]).unwrap();
    assert_eq!(check["stdout"], String::from_utf8(hash).unwrap());

    let tx = tool("begin_tx", json!({}))["tx_id"].clone();
    tool(
        "replace_in_symbol",
        json!({ "tx_id": tx, "symbol_id": symbol, "old": "# café", "new": "# café probe" }),
    );
    let preview = tool("preview_tx", json!({ "tx_id": tx }));
    assert_eq!(preview["would_commit"], true, "{preview}");
    assert_eq!(preview["diagnostics"], json!([]), "{preview}");
    tool("abort", json!({ "tx_id": tx }));

    let tx = tool("begin_tx", json!({}))["tx_id"].clone();
    tool(
        "replace_in_symbol",
        json!({ "tx_id": tx, "symbol_id": symbol, "old": "net;41", "new": "net;42" }),
    );
    tool(
        "commit",
        json!({ "tx_id": tx, "message": "Edit ticket weight" }),
    );
    let args = json!({ "out_dir": checkout, "base_ref": base, "surgical": true });
    let export = tool("export_git", args.clone());
    assert_eq!(export["files_written"], json!([FIXTURE]), "{export}");
    assert_eq!(
        fs::read(checkout.join(FIXTURE)).unwrap(),
        b"# caf\xe9\r\nGLI;Poids net;42\r\n"
    );
    let diff = git(
        &checkout,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "-U0",
            "--",
            FIXTURE,
        ],
    )
    .unwrap();
    let hunk = diff
        .split_inclusive(|byte| *byte == b'\n')
        .position(|line| line.starts_with(b"@@"))
        .unwrap();
    let tail = diff
        .split_inclusive(|byte| *byte == b'\n')
        .skip(hunk + 1)
        .flatten()
        .copied()
        .collect::<Vec<_>>();
    assert_eq!(tail, b"-GLI;Poids net;41\r\n+GLI;Poids net;42\r\n");

    let tx = tool("begin_tx", json!({}))["tx_id"].clone();
    tool(
        "replace_in_symbol",
        json!({ "tx_id": tx, "symbol_id": symbol, "old": "net;42", "new": "net;41" }),
    );
    tool(
        "commit",
        json!({ "tx_id": tx, "message": "Restore ticket weight" }),
    );
    let restored = tool("export_git", args);
    assert_eq!(restored["files_restored"], json!([FIXTURE]), "{restored}");
    assert_eq!(fs::read(checkout.join(FIXTURE)).unwrap(), BODY);
}

#[test]
fn explicit_default_text_adapter_exports_the_original_encoding() {
    use sace_engine::LanguageAdapter as _;

    let scratch = ScratchDir::new("text-latin1-full-export").unwrap();
    let checkout = scratch.path().join("repo");
    let out = scratch.path().join("export");
    fs::create_dir_all(&checkout).unwrap();
    let rules = b"latin-1 legacy.txt\n";
    fs::write(checkout.join(SOURCE_ENCODINGS_PATH), rules).unwrap();
    fs::write(checkout.join("legacy.txt"), BODY).unwrap();

    let adapter = sace_adapter_text::TextAdapter::new();
    let snapshot = adapter.import_repo(checkout.to_str().unwrap()).unwrap();
    sace_git::export_full(&adapter, &snapshot, &out, false).unwrap();
    assert_eq!(fs::read(out.join(SOURCE_ENCODINGS_PATH)).unwrap(), rules);
    assert_eq!(fs::read(out.join("legacy.txt")).unwrap(), BODY);
}

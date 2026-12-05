#![allow(clippy::unwrap_used, reason = "unit test suite")]

#[test]
fn resolves_a_project_pyright_shim() {
    use super::{ProjectBins, find_executable};
    use std::ffi::OsStr;

    let repo = sace_host::ScratchDir::new("sace-py-test").expect("scratch project");
    let bin = if cfg!(windows) { "Scripts" } else { "bin" };
    let venv = repo.path().join(".venv").join(bin);
    std::fs::create_dir_all(&venv).expect("venv bin directory");
    let name = if cfg!(windows) {
        "pyright.cmd"
    } else {
        "pyright"
    };
    let shim = venv.join(name);
    std::fs::write(&shim, "").expect("write checker shim");
    assert_eq!(
        find_executable(OsStr::new("pyright"), Some(ProjectBins::only(repo.path()))),
        Some(shim)
    );
}

#[cfg(unix)]
#[test]
fn timed_out_checker_cannot_leave_a_grandchild_running() {
    use super::{Checker, check_project};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    let scratch = sace_host::ScratchDir::new("sace-py-test").expect("scratch project");
    let script = scratch.path().join("checker");
    std::fs::write(
        &script,
        "#!/bin/sh\n(sleep 1; touch leaked) &\necho ready > started\nwait\n",
    )
    .expect("write checker");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700))
        .expect("make checker executable");
    let failure = check_project(
        &scratch,
        Checker::Pyright,
        script.as_os_str(),
        &[],
        Duration::from_millis(400),
    )
    .expect_err("checker should time out");
    assert!(failure.contains("checker timed out"), "{failure}");
    assert!(scratch.path().join("started").is_file());
    std::thread::sleep(Duration::from_secs(1));
    assert!(!scratch.path().join("leaked").exists());
}

use super::{
    Checker, FileProjection, Finding, check_config_safety, parse_mypy, parse_pyrefly,
    parse_pyright, parse_ty, write_input,
};
use sace_model::SymbolMapEntry;
use std::collections::{BTreeMap, BTreeSet};

#[test]
fn ty_parses_concise_diagnostics() {
    let findings = parse_ty(
        "pkg/bad.py:2:12: error[invalid-return] bad: return type\n\
             pkg/bad.py:4:1: warning[rule] informational\nFound 2 diagnostics\n",
    );
    assert_eq!(
        findings,
        [Finding {
            path: "pkg/bad.py".into(),
            line: 2,
            column: 11,
            utf16: false,
            message: "error[invalid-return] bad: return type".into(),
        }]
    );
    assert_eq!(
        parse_ty(r"C:\work\bad.py:42:4: error[rule] message")[0].line,
        42
    );
}

#[test]
fn pyrefly_parses_json_diagnostics() {
    let findings = parse_pyrefly(r#"{"errors":[
            {"path":"pkg/bad.py","line":2,"column":12,"description":"bad return","name":"bad-return"},
            {"path":"pkg/bad.py","line":7,"description":"warning","severity":"warn"}
        ]}"#).unwrap();
    assert_eq!(
        findings,
        [Finding {
            path: "pkg/bad.py".into(),
            line: 2,
            column: 11,
            utf16: false,
            message: "bad return".into(),
        }]
    );
    assert!(parse_pyrefly("{}").is_err());
}

#[test]
fn pyright_parses_zero_based_json_diagnostics() {
    let findings = parse_pyright(r#"{"generalDiagnostics":[
            {"file":"/tmp/bad.py","severity":"error","message":"invalid type","range":{"start":{"line":0,"character":4}}},
            {"file":"/tmp/bad.py","severity":"warning","message":"ignored"}
        ]}"#).unwrap();
    assert_eq!(
        findings,
        [Finding {
            path: "/tmp/bad.py".into(),
            line: 1,
            column: 4,
            utf16: true,
            message: "invalid type".into(),
        }]
    );
    assert!(parse_pyright(r#"{"generalDiagnostics":[{"severity":"error"}]}"#).is_err());
}

#[test]
fn mypy_parses_json_lines() {
    let findings = parse_mypy(concat!(
        r#"{"file":"pkg/bad.py","line":2,"column":11,"message":"bad return","severity":"error"}"#,
        "\n",
        r#"{"file":"pkg/bad.py","line":4,"message":"a note","severity":"note"}"#,
        "\n",
    ))
    .unwrap();
    assert_eq!(
        findings,
        [Finding {
            path: "pkg/bad.py".into(),
            line: 2,
            column: 11,
            utf16: false,
            message: "bad return".into(),
        }]
    );
    assert!(parse_mypy("unexpected text").is_err());
}

#[test]
fn checker_diagnostics_use_symbol_relative_lines_and_respect_scope() {
    let before = "import math\r\n\r\ndef first():\r\n    pass\r\n";
    let body = "def second():\r\n    return missing\r\n";
    let source = format!("{before}{body}");
    let header = before.find("def first").unwrap();
    let file = FileProjection {
        map: vec![
            SymbolMapEntry {
                start_byte: 0,
                end_byte: header,
                symbol_id: None,
                line_offset: 0,
            },
            SymbolMapEntry {
                start_byte: header,
                end_byte: before.len(),
                symbol_id: Some("first".into()),
                line_offset: 1,
            },
            SymbolMapEntry {
                start_byte: before.len(),
                end_byte: source.len(),
                symbol_id: Some("second".into()),
                line_offset: 1,
            },
        ],
        source,
        ..FileProjection::default()
    };
    let scoped = BTreeSet::from(["second"]);
    let finding = |line| Finding {
        path: "sample.py".into(),
        line,
        column: 0,
        utf16: false,
        message: "unknown name".into(),
    };
    assert!(file.checker_error(finding(3), &scoped).is_none());
    let diagnostic = file.checker_error(finding(6), &scoped).unwrap();
    assert_eq!(
        (diagnostic.symbol_id.as_str(), diagnostic.line),
        ("second", 2)
    );
}

#[test]
fn checker_mirror_rejects_unsafe_paths_and_executable_config() {
    let temp = sace_host::ScratchDir::new("sace-py-test").unwrap();
    for path in [
        "",
        "../outside.py",
        "/absolute.py",
        "nested/../../escape.py",
    ] {
        assert!(write_input(&temp, path, "pass\n").is_err(), "{path:?}");
    }
    let configs = BTreeMap::from([(
        "pyproject.toml".into(),
        r#"[tool.mypy]
"plug\u0069ns" = ["local.py"]"#
            .into(),
    )]);
    assert!(check_config_safety(Checker::Mypy, &configs).is_err());
}

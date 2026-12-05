use super::{Value, check, parse_table, partition};

#[test]
fn parse_table_decodes_nested_tables_arrays_escapes_and_rejects_invalid() {
    let doc = r#"
[tool.setuptools.package-dir]
"" = "src"

[tool.poetry]
packages = [{ include = "app", from = "lib" }]

[tool.mypy]
"plug\u0069ns" = ["local.py"]
"#;
    let table = parse_table(doc).expect("valid toml");
    let tool = table.get("tool").expect("tool table");
    assert_eq!(
        tool.get("setuptools")
            .and_then(|v| v.get("package-dir"))
            .and_then(|v| v.get(""))
            .and_then(Value::as_str),
        Some("src")
    );
    let pkgs = tool
        .get("poetry")
        .and_then(|v| v.get("packages"))
        .and_then(Value::as_array)
        .expect("poetry packages");
    assert_eq!(pkgs.len(), 1);
    assert_eq!(pkgs[0].get("from").and_then(Value::as_str), Some("lib"));
    assert!(
        tool.get("mypy")
            .and_then(Value::as_table)
            .is_some_and(|m| m.contains_key("plugins"))
    );
    assert!(parse_table("a = 1\na = 2\n").is_err());
}

fn names(text: &str) -> Vec<String> {
    partition(text)
        .unwrap()
        .into_iter()
        .map(|p| p.name)
        .collect()
}

fn assert_clean_fixed_point(name: &str, text: &str) {
    let issues = check(text);
    assert!(issues.is_empty(), "{name}: {issues:?}");
    let parts = partition(text).unwrap_or_else(|| panic!("{name} must partition"));
    let joined: String = parts.iter().map(|p| &text[p.start..p.end]).collect();
    assert_eq!(joined, text, "{name}: lossless");
    let again = partition(&joined).unwrap();
    assert_eq!(again, parts, "{name}: fixed point");
}

#[test]
fn real_repo_toml_files_are_clean_and_lossless() {
    let files: [(&str, &str); 12] = [
        ("Cargo.toml", include_str!("../../../../Cargo.toml")),
        ("deny.toml", include_str!("../../../../deny.toml")),
        (
            "proofs/lakefile.toml",
            include_str!("../../../../proofs/lakefile.toml"),
        ),
        ("clippy.toml", include_str!("../../../../clippy.toml")),
        ("rustfmt.toml", include_str!("../../../../rustfmt.toml")),
        (
            "rust-toolchain.toml",
            include_str!("../../../../rust-toolchain.toml"),
        ),
        ("mutants.toml", include_str!("../../../../mutants.toml")),
        (
            ".cargo/config.toml",
            include_str!("../../../../.cargo/config.toml"),
        ),
        (
            ".config/nextest.toml",
            include_str!("../../../../.config/nextest.toml"),
        ),
        (
            "crates/sace-engine/Cargo.toml",
            include_str!("../../../sace-engine/Cargo.toml"),
        ),
        (
            "crates/sace-adapter-config/Cargo.toml",
            include_str!("../../Cargo.toml"),
        ),
        (
            "adapters/rs/Cargo.toml",
            include_str!("../../../../adapters/rs/Cargo.toml"),
        ),
    ];
    for (name, text) in files {
        assert_clean_fixed_point(name, text);
    }
    let root = names(files[0].1);
    for want in [
        "[workspace]",
        "[workspace.package]",
        "[workspace.dependencies]",
        "[workspace.lints.rust]",
        "[workspace.lints.clippy]",
        "[profile.dev.package.\"*\"]",
    ] {
        assert!(root.iter().any(|n| n == want), "{want} in {root:?}");
    }
    let config = names(files[10].1);
    assert!(
        config.iter().any(|n| n == "[dependencies]") && config.iter().any(|n| n == "[package]"),
        "{config:?}"
    );
}

#[test]
fn sections_keys_and_comments_partition() {
    let text = "# file header\n\nname = \"x\"\n# about deps\nversion.workspace = true\narr = [\n  1, # one\n  2,\n]\n\n# Deps\n[dependencies]\nserde = { version = \"1\", features = [\"derive\"] }\n\n[dev-dependencies]\nfoo = \"1\"\n\n[[bin]]\nname = \"a\"\n[[bin]]\nname = \"b\"\n";
    assert_clean_fixed_point("sample", text);
    let parts = partition(text).unwrap();
    let shown: Vec<(&str, &str, &str)> = parts
        .iter()
        .map(|p| (p.kind, p.name.as_str(), &text[p.start..p.end]))
        .collect();
    assert_eq!(shown[0], ("preamble", "(preamble)", "# file header\n\n"));
    assert_eq!(shown[1], ("key", "name", "name = \"x\"\n"));
    assert_eq!(
        shown[2],
        (
            "key",
            "version.workspace",
            "# about deps\nversion.workspace = true\n"
        )
    );
    assert_eq!(shown[3], ("key", "arr", "arr = [\n  1, # one\n  2,\n]\n\n"));
    assert_eq!(
        shown[4],
        (
            "table",
            "[dependencies]",
            "# Deps\n[dependencies]\nserde = { version = \"1\", features = [\"derive\"] }\n\n"
        )
    );
    assert_eq!(shown[5].1, "[dev-dependencies]");
    assert_eq!(
        shown[6],
        ("array_table", "[[bin]]", "[[bin]]\nname = \"a\"\n")
    );
    assert_eq!(shown[7].1, "[[bin]]#2");
    assert_eq!(parts[3].value, "array");
    assert_eq!(parts[4].path, "dependencies");
}

#[test]
fn valid_toml_edge_cases_pass() {
    let text = concat!(
        "a.\"b c\".'d' = 1\n",
        "s1 = \"\\u00e9\\t\\\"q\\\"\"\n",
        "s2 = 'C:\\path'\n",
        "s3 = \"\"\"\nline \\\n   joined \"\"quotes\"\" \"\"\"\"\n",
        "s4 = '''\nraw ''two'' ''''\n",
        "n = [+1, -0, 0xDEAD_beef, 0o755, 0b1010, 1_000, 3.14, -1e-9, 6.02E+23, inf, -nan]\n",
        "d = [1979-05-27T07:32:00Z, 1979-05-27 00:32:00.999-07:00, 1979-05-27, 07:32:00, 1979-05-27T07:32:00]\n",
        "nested = [[1, 2], [\"a\"], [{ x = 1 }, { x = 2 }],]\n",
        "it = { a.b = 1, a.c = 2 }\n",
        "empty = {}\n",
        "[x.y.z]\n[x]\nw = 1\n[x.y]\nv = 2\n",
        "[fruit]\napple.color = \"red\"\n[fruit.apple.texture]\nsmooth = true\n",
        "[[arr]]\n[arr.sub]\nk = 1\n[[arr]]\n[arr.sub]\nk = 2\n",
    );
    assert_clean_fixed_point("edge cases", text);
}

#[test]
fn duplicates_and_redefinitions_are_rejected() {
    let cases: [(&str, &str, u32); 11] = [
        (
            "a = 1\na = 2\n",
            "duplicate key `a` (first defined on line 1)",
            2,
        ),
        ("\"a\" = 1\na = 2\n", "duplicate key `a`", 2),
        (
            "[t]\nx = 1\n[t]\ny = 2\n",
            "duplicate table `[t]` (first defined on line 1)",
            3,
        ),
        (
            "[dependencies]\nserde = \"1\"\nserde = \"2\"\n",
            "duplicate key `serde`",
            3,
        ),
        ("a.b.c = 1\n[a.b]\n", "already defined by dotted keys", 2),
        ("[a]\nb.c = 1\n[a.b]\n", "already defined by dotted keys", 3),
        ("[a.b]\n[a]\nb.c = 1\n", "would extend table", 3),
        ("[[a]]\n[a]\n", "conflicts with the array of tables", 2),
        ("[a]\n[[a]]\n", "conflicts with the table", 2),
        ("a = { b = 1 }\n[a.c]\n", "inline table", 2),
        ("x = { y = 1, y = 2 }\n", "duplicate key `y`", 1),
    ];
    for (text, needle, line) in cases {
        let issues = check(text);
        assert!(
            issues.iter().any(|i| i.message.contains(needle)),
            "{text:?}: {issues:?}"
        );
        assert_eq!(
            crate::part::line_of(text, issues[0].offset),
            line,
            "{text:?}: {issues:?}"
        );
    }
    assert!(
        check("a = 1\n[b]\na = 1\n[c.a]\n").is_empty(),
        "same names in different tables"
    );
}

#[test]
fn broken_syntax_is_rejected_with_lines() {
    let cases: [(&str, &str, u32); 21] = [
        ("[a\nx = 1\n", "invalid table header", 1),
        ("[]\n", "invalid key", 1),
        ("[a.]\n", "invalid key", 1),
        ("[[a]\n", "expected `]]`", 1),
        (
            "[a] b = 1\n",
            "expected a line break after a table header",
            1,
        ),
        ("ok = 1\na = \n", "missing value", 2),
        ("= 1\n", "invalid key", 1),
        ("a 1\n", "expected `=`", 1),
        ("a = 1 b = 2\n", "expected a line break", 1),
        ("a = \"open\n", "unterminated string", 1),
        ("a = 'open\n", "unterminated literal string", 1),
        (
            "x = 1\na = \"\"\"never\n",
            "unterminated multi-line string",
            2,
        ),
        ("a = [1, 2\nb = 3\n", "expected `,` or `]`", 2),
        ("a = [1,\n", "unclosed array", 1),
        ("a = { b = 1\n", "unclosed inline table", 1),
        ("a = { b = 1, }\n", "trailing comma in inline table", 1),
        ("a = bare\n", "invalid value", 1),
        ("a = 01\n", "invalid number", 1),
        ("a = 1__0\n", "invalid number", 1),
        ("a = 2024-13-01\n", "invalid number or date-time", 1),
        ("a = \"\\x41\"\n", "invalid escape", 1),
    ];
    for (text, needle, line) in cases {
        let issues = check(text);
        assert!(
            issues.iter().any(|i| i.message.contains(needle)),
            "{text:?}: {issues:?}"
        );
        assert_eq!(
            crate::part::line_of(text, issues[0].offset),
            line,
            "{text:?}"
        );
        assert!(partition(text).is_none(), "{text:?} must not partition");
    }
    let deep = format!("a = {}{}\n", "[".repeat(5000), "]".repeat(5000));
    assert!(check(&deep)[0].message.contains("nesting deeper"));
}

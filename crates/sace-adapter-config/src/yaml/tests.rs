use super::{check, partition};

fn shown(text: &str) -> Vec<(String, String, String)> {
    partition(text)
        .unwrap()
        .into_iter()
        .map(|p| {
            (
                format!("{}:{}", p.namespace, p.name),
                p.value.to_string(),
                text[p.start..p.end].to_string(),
            )
        })
        .collect()
}

fn assert_clean_lossless(name: &str, text: &str) -> Vec<crate::part::Part> {
    let issues = check(text);
    assert!(issues.is_empty(), "{name}: {issues:?}");
    let parts = partition(text).unwrap_or_else(|| panic!("{name} must partition"));
    let joined: String = parts.iter().map(|p| &text[p.start..p.end]).collect();
    assert_eq!(joined, text, "{name}: lossless");
    parts
}

#[test]
fn real_repo_workflows_are_clean_and_jobs_are_symbols() {
    let ci = include_str!("../../../../.github/workflows/ci.yml");
    let parts = assert_clean_lossless("ci.yml", ci);
    for f in [
        (
            "bug_report.yml",
            include_str!("../../../../.github/ISSUE_TEMPLATE/bug_report.yml"),
        ),
        (
            "feature_request.yml",
            include_str!("../../../../.github/ISSUE_TEMPLATE/feature_request.yml"),
        ),
        (
            "config.yml",
            include_str!("../../../../.github/ISSUE_TEMPLATE/config.yml"),
        ),
    ] {
        assert_clean_lossless(f.0, f.1);
    }
    let names: Vec<String> = parts
        .iter()
        .map(|p| format!("{}:{}", p.namespace, p.name))
        .collect();
    for want in [
        "config:name",
        "config:on",
        "config:jobs",
        "jobs:changes",
        "jobs:rust",
        "jobs:ts-adapter",
        "jobs:lean4",
        "jobs:quint",
    ] {
        assert!(names.iter().any(|n| n == want), "{want} in {names:?}");
    }
    let changes = parts.iter().find(|p| p.name == "changes").unwrap();
    assert!(
        ci[changes.start..changes.end].starts_with("  # Decide which path-filtered jobs"),
        "leading comment attaches to the job"
    );
    assert_eq!(
        (changes.path.as_str(), changes.value),
        ("jobs.changes", "object")
    );
}

#[test]
fn keys_nested_jobs_and_multi_documents_partition() {
    let text = "# header\n\nname: CI\non: [push]\njobs:\n  # first\n  build:\n    runs-on: x\n\n  test:\n    steps:\n      - run: |\n          echo hi\n          # not a yaml comment\n---\nkind: Service\nservices:\n  web:\n    image: nginx\n...\n--- |\n  literal doc\n---\n- a\n- b\n";
    let s = shown(text);
    let want: Vec<(&str, &str, &str)> = vec![
        ("config:(preamble)", "text", "# header\n\n"),
        ("config:name", "string", "name: CI\n"),
        ("config:on", "array", "on: [push]\n"),
        ("config:jobs", "object", "jobs:\n"),
        (
            "jobs:build",
            "object",
            "  # first\n  build:\n    runs-on: x\n\n",
        ),
        (
            "jobs:test",
            "object",
            "  test:\n    steps:\n      - run: |\n          echo hi\n          # not a yaml comment\n",
        ),
        ("doc2:---", "text", "---\n"),
        ("doc2:kind", "string", "kind: Service\n"),
        ("doc2:services", "object", "services:\n"),
        (
            "doc2.services:web",
            "object",
            "  web:\n    image: nginx\n...\n",
        ),
        ("doc3:---", "text", "--- |\n  literal doc\n"),
        ("doc4:---", "text", "---\n"),
        ("doc4:(document)", "array", "- a\n- b\n"),
    ];
    let got: Vec<(&str, &str, &str)> = s
        .iter()
        .map(|(a, b, c)| (a.as_str(), b.as_str(), c.as_str()))
        .collect();
    assert_eq!(got, want);
    assert_clean_lossless("multi", text);
}

#[test]
fn valid_yaml_constructs_pass() {
    let text = concat!(
        "base: &base\n  a: 1\n  b: [x, \"y\", {k: v}]\nderived:\n  <<: *base\n  c: *base\n",
        "list:\n- one\n- two: 2\n  three: 3\n- - nested\n  - seq\n-\n  late: item\n",
        "folded: >-\n  some\n  text\n\nkeep: |+\n  x\n\nindented: |2\n    two extra\n",
        "plain: multi\n  line plain\n  scalar\n",
        "quoted: \"esc \\t \\u00e9 \\\" \\x41\"\nsingle: 'it''s'\nmultiq: \"a\n  b\"\n",
        "url: http://example.com:8080/x\nwin: C:\\path\ntime: 12:30\n",
        "flow: {a: 1, 'b': [1, 2,], c: {d: null}}\nempty: []\nnone:\ntilde: ~\nnum: -1.5e3\nhex: 0x1F\n",
        "\"quoted key\": 1\n'single key': 2\n? not used\n",
    );
    let only_complex_key = check(text);
    assert_eq!(only_complex_key.len(), 1, "{only_complex_key:?}");
    assert!(only_complex_key[0].message.contains("complex mapping keys"));
    let text = text.replace("? not used\n", "");
    let parts = assert_clean_lossless("constructs", &text);
    let kind = |n: &str| parts.iter().find(|p| p.name == n).map(|p| p.value).unwrap();
    assert_eq!(
        (
            kind("base"),
            kind("folded"),
            kind("none"),
            kind("tilde"),
            kind("num"),
            kind("hex")
        ),
        ("object", "string", "null", "null", "number", "number")
    );
    assert_eq!(
        (kind("list"), kind("flow"), kind("url"), kind("time")),
        ("array", "object", "string", "string")
    );
}

#[test]
fn hostile_yaml_is_rejected_with_lines() {
    let cases: [(&str, &str, u32); 18] = [
        (
            "a: 1\na: 2\n",
            "duplicate mapping key `a` (first defined on line 1)",
            2,
        ),
        (
            "jobs:\n  x:\n    a: 1\n  x:\n    b: 2\n",
            "duplicate mapping key `x`",
            4,
        ),
        ("\"a\": 1\na: 2\n", "duplicate mapping key `a`", 2),
        (
            "m: {a: 1, a: 2}\n",
            "duplicate mapping key `a` in flow mapping",
            1,
        ),
        ("a:\n\tb: 1\n", "tab character used for indentation", 2),
        ("a:\n  b: 1\n c: 2\n", "bad indentation", 3),
        (
            "a:\n  b: 1\n    c: 2\n",
            "mapping values are not allowed here",
            3,
        ),
        ("a: b: c\n", "mapping values are not allowed here", 1),
        ("a: \"open\nb: 2\n", "unclosed quoted scalar", 1),
        ("a: 'open\n", "unclosed quoted scalar", 1),
        ("a: [1, 2\nb: 3\n", "unclosed flow sequence", 1),
        ("a: {x: 1\n", "unclosed flow mapping", 1),
        ("a: [1, 2}\n", "mismatched `}`", 1),
        ("a: *nope\n", "undefined alias `*nope`", 1),
        ("a: |x\n  t\n", "invalid block scalar header", 1),
        ("a: \"\\q\"\n", "invalid escape", 1),
        ("a: @x\n", "cannot start with `@`", 1),
        (
            "- a\nb: 1\n",
            "unexpected content after the document's root node",
            2,
        ),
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
    let deep = format!("a: {}{}\n", "[".repeat(5000), "]".repeat(5000));
    assert!(check(&deep)[0].message.contains("nesting deeper"));
    let mut deep_block = String::new();
    for i in 0..300 {
        deep_block.push_str(&" ".repeat(i));
        deep_block.push_str("k:\n");
    }
    assert!(check(&deep_block)[0].message.contains("nesting deeper"));
}

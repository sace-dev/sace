use super::Infra;

/// `(name, body)` of every part; asserts losslessness and no issues.
fn clean(kind: Infra, text: &str) -> Vec<(String, String)> {
    let (parts, issues) = kind.analyze(text);
    assert!(issues.is_empty(), "{kind:?}: {issues:?}");
    let joined: String = parts.iter().map(|p| &text[p.start..p.end]).collect();
    assert_eq!(joined, text, "{kind:?}: lossless");
    assert_eq!(kind.analyze(&joined).0, parts, "{kind:?}: fixed point");
    parts
        .into_iter()
        .map(|p| (p.name, text[p.start..p.end].to_string()))
        .collect()
}

fn rejects(kind: Infra, cases: &[(&str, &str, u32)]) {
    for (text, needle, line) in cases {
        let (_, issues) = kind.analyze(text);
        assert!(
            issues.iter().any(|i| i.message.contains(needle)),
            "{kind:?} {text:?}: {issues:?}"
        );
        assert_eq!(
            crate::part::line_of(text, issues[0].offset),
            *line,
            "{kind:?} {text:?}: {issues:?}"
        );
    }
}

#[test]
fn dockerfile_stages() {
    let text = "# syntax=docker/dockerfile:1\nARG RUST=1.96\n# Build stage\nFROM --platform=$BUILDPLATFORM rust:${RUST} AS builder\nWORKDIR /src\nRUN cargo build \\\n    --locked\nRUN <<EOF\necho FROM inside heredoc\nEOF\n\nfrom debian:bookworm-slim\nCOPY --from=builder /src/app /app\nCMD [\"app\"]\n";
    let parts = clean(Infra::Dockerfile, text);
    assert_eq!(
        parts[0],
        (
            "(preamble)".into(),
            "# syntax=docker/dockerfile:1\nARG RUST=1.96\n".into()
        )
    );
    assert_eq!(parts[1].0, "builder");
    assert!(parts[1].1.starts_with("# Build stage\nFROM") && parts[1].1.ends_with("EOF\n\n"));
    assert_eq!(parts[2].0, "stage1");
    assert_eq!(parts.len(), 3);
    rejects(
        Infra::Dockerfile,
        &[
            ("FROM a AS x\nFROM b AS X\n", "duplicate stage name `X`", 2),
            (
                "FROM a\nRUNN x\n",
                "unknown Dockerfile instruction `RUNN`",
                2,
            ),
            ("RUN x\nFROM a\n", "before the first FROM", 1),
            ("FROM\n", "invalid FROM", 1),
            ("FROM a b c d\n", "invalid FROM", 1),
            (
                "FROM a\nRUN <<EOF\necho\n",
                "unterminated heredoc `<<EOF`",
                2,
            ),
            ("# just a comment\nARG X=1\n", "no FROM instruction", 1),
        ],
    );
}

#[test]
fn makefile_targets() {
    let text = "# Build helpers\nCARGO ?= cargo\nFLAGS := -q\n.PHONY: build test\n\n## Build everything\nbuild:\n\t$(CARGO) build $(FLAGS)\n\ntest: build\n\t$(CARGO) test \\\n\t  --locked\nifeq ($(CI),1)\nci: test\n\techo ci\nelse\nci:\n\techo local\nendif\ndefine HELP\nnot: a rule\nendef\nbin/%.o: src/%.c ; cc -c $<\n";
    clean(
        Infra::Makefile,
        "ifndef FOO\n$(error FOO is not set)\nendif\n$(eval $(call t,x))\nall:\n\t@true\na:\n\tx\na:\n\ty\n",
    );
    let parts = clean(Infra::Makefile, text);
    let names: Vec<&str> = parts.iter().map(|p| p.0.as_str()).collect();
    assert_eq!(names, ["(preamble)", ".PHONY", "build", "test", "bin/%.o"]);
    assert_eq!(
        parts[2].1,
        "## Build everything\nbuild:\n\t$(CARGO) build $(FLAGS)\n\n"
    );
    rejects(
        Infra::Makefile,
        &[
            (
                "build:\n    cargo build\n",
                "recipe lines must start with a TAB",
                2,
            ),
            (
                "\techo hi\nall:\n",
                "recipe commences before first target",
                1,
            ),
            ("ifeq (a,b)\nx = 1\n", "unterminated conditional", 1),
            ("define X\nbody\n", "unterminated `define`", 1),
            ("endif\n", "`endif` without", 1),
            ("just words\n", "missing separator", 1),
        ],
    );
}

#[test]
fn shell_functions_and_script_chunks() {
    let text = "#!/usr/bin/env bash\nset -eu\n\n# Say hi.\ngreet() {\n  local name=\"${1:-world}\" # comment }\n  echo \"hi $(printf '%s' \"$name\") }\"\n  cat <<'EOF'\n}\nEOF\n}\n\nfunction cleanup {\n  rm -rf \"$tmp\"\n}\n\nmain () { greet; cleanup; }\n\n# Entry point.\nmain \"$@\"\nexit 0\n";
    let parts = clean(Infra::Shell, text);
    let names: Vec<&str> = parts.iter().map(|p| p.0.as_str()).collect();
    assert_eq!(
        names,
        ["(preamble)", "greet", "cleanup", "main", "(script)"]
    );
    assert!(parts[1].1.starts_with("# Say hi.\ngreet() {") && parts[1].1.ends_with("EOF\n}\n\n"));
    assert_eq!(parts[4].1, "# Entry point.\nmain \"$@\"\nexit 0\n");
    let arith = clean(
        Infra::Shell,
        "x=$((1 << 2))\n((y = x << 1))\nf() {\n  echo $(( (x + 1) << 3 ))\n}\n",
    );
    assert_eq!(
        arith.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(),
        ["(preamble)", "f"]
    );
    let real = clean(Infra::Shell, include_str!("../../../../models/check.sh"));
    for f in ["tlc", "sim", "obs"] {
        assert!(
            real.iter().any(|p| p.0 == f),
            "check.sh function {f}: {:?}",
            real.iter().map(|p| &p.0).collect::<Vec<_>>()
        );
    }
    assert!(real.iter().any(|p| p.0.starts_with("(script)")));
    rejects(
        Infra::Shell,
        &[
            ("echo \"open\n", "unterminated double quote", 1),
            ("echo 'open\n", "unterminated single quote", 1),
            ("x=$(date\n", "unterminated command substitution", 1),
            ("cat <<EOF\nbody\n", "unterminated heredoc `<<EOF`", 1),
            ("f() {\n  echo\n", "unclosed `{` block", 2),
            ("echo hi\n}\n", "unmatched `}`", 2),
        ],
    );
}

#[test]
fn dotenv_gitignore_and_editorconfig() {
    let env = "# Database\nDATABASE_URL=postgres://localhost/db\nexport API_KEY=\"multi\nline\"\nEMPTY=\n";
    let parts = clean(Infra::Dotenv, env);
    let names: Vec<&str> = parts.iter().map(|p| p.0.as_str()).collect();
    assert_eq!(names, ["DATABASE_URL", "API_KEY", "EMPTY"]);
    assert_eq!(
        parts[0].1,
        "# Database\nDATABASE_URL=postgres://localhost/db\n"
    );
    rejects(
        Infra::Dotenv,
        &[
            ("OK=1\nnot a var\n", "expected `KEY=value`", 2),
            ("1BAD=x\n", "invalid variable name", 1),
            ("A=\"open\n", "unterminated quoted value", 1),
        ],
    );
    let ignore = include_str!("../../../../.gitignore");
    let blocks = clean(Infra::Gitignore, ignore);
    assert_eq!(blocks[0].0, "Dependencies & generated caches");
    assert!(blocks.len() >= 2, "{blocks:?}");
    let ec = "root = true\n\n[*]\nindent_style = space\n\n; Makefiles need tabs\n[Makefile]\nindent_style = tab\n";
    let parts = clean(Infra::Editorconfig, ec);
    let names: Vec<&str> = parts.iter().map(|p| p.0.as_str()).collect();
    assert_eq!(names, ["(preamble)", "[*]", "[Makefile]"]);
    assert!(parts[2].1.starts_with("; Makefiles need tabs\n"));
    rejects(
        Infra::Editorconfig,
        &[
            ("[*.md\nx = 1\n", "invalid section header", 1),
            ("[*]\nnonsense\n", "expected `key = value`", 2),
        ],
    );
}

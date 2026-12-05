use super::*;

fn kinds(text: &str) -> Vec<TokKind> {
    lex(text)
        .into_iter()
        .filter(|t| !t.is_trivia())
        .map(|t| t.kind)
        .collect()
}

/// Structural invariants that must hold for ANY input.
fn check_invariants(text: &str, mode: Mode) -> Document {
    let toks = lex(text);
    let mut at = 0;
    for t in &toks {
        assert_eq!(t.start, at, "tokens must tile the input");
        assert!(t.end > t.start, "tokens are never empty");
        assert!(text.get(t.start..t.end).is_some(), "token on char boundary");
        at = t.end;
    }
    assert_eq!(at, text.len());
    let doc = parse(text, mode);
    let mut rebuilt = String::new();
    let mut at = 0;
    for seg in doc.segments() {
        assert_eq!(seg.start, at, "segments must be contiguous");
        rebuilt.push_str(seg.text(text));
        at = seg.end;
    }
    assert_eq!(rebuilt, text, "segments must reproduce the input");
    for item in &doc.items {
        assert!(item.segment.start <= item.span.start && item.span.end <= item.segment.end);
        assert!(item.start_line <= item.end_line);
    }
    for e in &doc.errors {
        assert!(e.line >= 1 && e.column >= 1);
        assert!(e.span.end <= text.len());
    }
    doc
}

fn messages(doc: &Document) -> Vec<String> {
    doc.errors.iter().map(ToString::to_string).collect()
}

const SAMPLE: &str = r#"# Main configuration
terraform {
  required_version = ">= 1.5"
  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 5.0"
    }
  }
}

provider "aws" {
  region = var.region // inline comment
}

/* multi
   line */
variable "region" {
  type    = string
  default = "us-east-1"
}

locals {
  name = "${var.prefix}-${lookup(var.m, "}", "x")}"
  tags = { Env = "prod", "Team" = "core" }
  list = [
    1,
    2.5e3,
  ]
}

data "aws_ami" "ubuntu" {
  most_recent = true
  filter {
    name   = "name"
    values = ["ubuntu-*"]
  }
}

resource "aws_instance" "web" {
  ami           = data.aws_ami.ubuntu.id
  user_data     = <<-EOT
    #!/bin/bash
    echo "${local.name}" }
  EOT
  count = length(var.x) > 0 ? 1 : 0
}

module "vpc" {
  source = "./vpc"
}

output "ip" {
  value = aws_instance.web[0].public_ip
}

moved {
  from = aws_instance.old
  to   = aws_instance.web
}

import {
  to = aws_instance.web
  id = "i-123"
}
# trailing comment
"#;

#[test]
fn sample_parses_cleanly_with_exact_lines() {
    let doc = check_invariants(SAMPLE, Mode::Terraform);
    assert!(doc.errors.is_empty(), "{:?}", messages(&doc));
    let got: Vec<(String, u32, u32)> = doc
        .items
        .iter()
        .map(|i| (i.address(), i.start_line, i.end_line))
        .collect();
    let want = [
        ("terraform", 2, 10),
        ("provider.aws", 12, 14),
        ("variable.region", 18, 21),
        ("locals", 23, 30),
        ("data.aws_ami.ubuntu", 32, 38),
        ("resource.aws_instance.web", 40, 47),
        ("module.vpc", 49, 51),
        ("output.ip", 53, 55),
        ("moved", 57, 60),
        ("import", 62, 65),
    ];
    let want: Vec<(String, u32, u32)> = want
        .iter()
        .map(|(a, s, e)| ((*a).to_string(), *s, *e))
        .collect();
    assert_eq!(got, want);
    for item in &doc.items {
        assert!(item.span.text(SAMPLE).starts_with(&item.name));
        assert!(item.span.text(SAMPLE).ends_with('}'));
    }
    // Leading comments belong to the following item's segment.
    let var = &doc.items[2];
    assert!(var.segment.text(SAMPLE).contains("/* multi"));
    assert_eq!(doc.trailing.text(SAMPLE), "# trailing comment\n");
}

#[test]
fn nested_blocks_and_attribute_values() {
    let doc = parse(SAMPLE, Mode::Terraform);
    let tf = &doc.items[0];
    let providers: Vec<&Item> = tf.blocks("required_providers").collect();
    assert_eq!(providers.len(), 1);
    let aws = providers[0].attribute("aws").unwrap();
    assert!(aws.value.unwrap().text(SAMPLE).starts_with('{'));
    assert!(aws.value.unwrap().text(SAMPLE).ends_with('}'));
    assert_eq!((aws.start_line, aws.end_line), (5, 8));

    let locals = &doc.items[3];
    let name = locals.attribute("name").unwrap();
    assert_eq!(
        name.value.unwrap().text(SAMPLE),
        r#""${var.prefix}-${lookup(var.m, "}", "x")}""#
    );
    let list = locals.attribute("list").unwrap();
    assert_eq!(
        list.value.unwrap().text(SAMPLE),
        "[\n    1,\n    2.5e3,\n  ]"
    );

    let data = &doc.items[4];
    assert_eq!(data.labels[0].value, "aws_ami");
    assert_eq!(data.labels[0].span.text(SAMPLE), "\"aws_ami\"");
    let filter = data.blocks("filter").next().unwrap();
    assert_eq!((filter.start_line, filter.end_line), (34, 37));

    let web = &doc.items[5];
    let user_data = web.attribute("user_data").unwrap();
    let v = user_data.value.unwrap().text(SAMPLE);
    assert!(v.starts_with("<<-EOT\n") && v.ends_with("EOT"));
    assert_eq!((user_data.start_line, user_data.end_line), (42, 45));
    assert!(web.attribute("count").is_some());
    let provider = &doc.items[1];
    assert_eq!(
        provider
            .attribute("region")
            .unwrap()
            .value
            .unwrap()
            .text(SAMPLE),
        "var.region"
    );
}

#[test]
fn comments_of_every_style() {
    let text = "# hash\n// slashes\n/* block\n */ a = 1 # after\nb = 2 /* x */\n";
    let doc = check_invariants(text, Mode::Vars);
    assert!(doc.errors.is_empty(), "{:?}", messages(&doc));
    assert_eq!(doc.items.len(), 2);
    assert_eq!(doc.items[0].name, "a");
    assert_eq!(doc.items[0].start_line, 4);
    assert_eq!(doc.items[0].value.unwrap().text(text), "1");
    assert_eq!(
        doc.items[0].segment.text(text),
        "# hash\n// slashes\n/* block\n */ a = 1 # after\n"
    );
    assert_eq!(doc.items[1].value.unwrap().text(text), "2");
    assert_eq!(
        kinds("a // c\nb # d\n/* e */"),
        vec![TokKind::Ident, TokKind::Ident]
    );
}

#[test]
fn template_strings_lex_as_one_token() {
    let cases = [
        r#""plain""#,
        r#""esc \" quote \\""#,
        r#""${a}""#,
        r#""${ {a = "}"}["a"] }""#,
        r#""%{ if x }yes%{ else }no%{ endif }""#,
        r#""$${not_interp} %%{nope}""#,
        "\"${a +\n b}\"",
        r#""${"nested ${"deep"}"}""#,
        r#""${a # c }
}""#,
    ];
    for case in cases {
        let toks = lex(case);
        assert_eq!(toks.len(), 1, "{case}: {toks:?}");
        assert_eq!(toks[0].kind, TokKind::Str);
        assert!(!toks[0].unclosed, "{case}");
    }
}

#[test]
fn heredocs_plain_and_indented() {
    let text = "a = <<EOF\nline ${x}\n  }\nEOF\nb = <<-EOT\n    indented\n    EOT\nc = 1\n";
    let doc = check_invariants(text, Mode::Vars);
    assert!(doc.errors.is_empty(), "{:?}", messages(&doc));
    let names: Vec<_> = doc
        .items
        .iter()
        .map(|i| (i.name.as_str(), i.start_line, i.end_line))
        .collect();
    assert_eq!(names, vec![("a", 1, 4), ("b", 5, 7), ("c", 8, 8)]);
    assert_eq!(
        doc.items[1].value.unwrap().text(text),
        "<<-EOT\n    indented\n    EOT"
    );
    // Marker text inside the body that is not alone on its line does not close it.
    let text = "a = <<EOF\nEOFX\n x EOF\nEOF\n";
    let doc = check_invariants(text, Mode::Vars);
    assert!(doc.errors.is_empty());
    assert_eq!(doc.items[0].end_line, 4);
    // CRLF line endings.
    let text = "a = <<EOF\r\nbody\r\nEOF\r\nb = 2\r\n";
    let doc = check_invariants(text, Mode::Vars);
    assert!(doc.errors.is_empty(), "{:?}", messages(&doc));
    assert_eq!(doc.items.len(), 2);
    // `<<` not followed by a marker + newline is not a heredoc.
    assert_eq!(
        kinds("a << b"),
        vec![TokKind::Ident, TokKind::Punct, TokKind::Ident]
    );
}

#[test]
fn tfvars_attributes() {
    let text = "region = \"us-east-1\"\ncounts = {\n  a = 1\n  b = [1, 2]\n}\nenabled = true\n";
    let doc = check_invariants(text, Mode::Vars);
    assert!(doc.errors.is_empty(), "{:?}", messages(&doc));
    let got: Vec<_> = doc
        .items
        .iter()
        .map(|i| (i.name.as_str(), i.start_line, i.end_line))
        .collect();
    assert_eq!(
        got,
        vec![("region", 1, 1), ("counts", 2, 5), ("enabled", 6, 6)]
    );
    assert!(doc.items.iter().all(|i| i.kind == ItemKind::Attribute));
    assert_eq!(doc.items[0].segment.text(text), "region = \"us-east-1\"\n");
}

#[test]
fn one_line_blocks_and_ident_labels() {
    let text = "variable \"x\" { default = 1 }\nlocals {}\nblock ident_label \"two\" { a = [1] }\n";
    let doc = check_invariants(text, Mode::Generic);
    assert!(doc.errors.is_empty(), "{:?}", messages(&doc));
    assert_eq!(doc.items.len(), 3);
    assert_eq!(
        doc.items[0]
            .attribute("default")
            .unwrap()
            .value
            .unwrap()
            .text(text),
        "1"
    );
    assert!(doc.items[1].body.is_empty());
    assert_eq!(doc.items[2].address(), "block.ident_label.two");
}

#[test]
fn label_decoding() {
    assert_eq!(
        decode_string(r#""a\"b\\c\n""#),
        ("a\"b\\c\n".to_string(), false)
    );
    // Built at runtime so the source holds no literal unicode-escape sequence.
    let escaped = ["\"", "\\", "u00e9", "\\", "U0001F600", "\""].concat();
    assert_eq!(decode_string(&escaped), ("é😀".to_string(), false));
    assert_eq!(decode_string(r#""$${x}""#), ("${x}".to_string(), false));
    assert!(decode_string(r#""${x}""#).1);
    assert_eq!(decode_string(r#""\uZZ""#).0, "\\uZZ");
    let doc = parse("resource \"${x}\" \"y\" {}\n", Mode::Terraform);
    assert_eq!(
        messages(&doc),
        vec!["1:10: block labels must be literal strings, not templates"]
    );
}

#[test]
fn syntax_errors_have_exact_positions() {
    let cases: &[(&str, Mode, &[&str])] = &[
        (
            "a = \"open\nb = 1\n",
            Mode::Vars,
            &["1:5: unterminated string: missing closing '\"'"],
        ),
        (
            "a = 1\n/* never\n",
            Mode::Vars,
            &["2:1: unterminated block comment: missing '*/'"],
        ),
        (
            "a = <<EOF\nbody\n",
            Mode::Vars,
            &["1:5: unterminated heredoc: missing closing marker 'EOF'"],
        ),
        (
            "resource \"a\" \"b\" {\n  x = 1\n",
            Mode::Terraform,
            &["1:18: unclosed block 'resource': missing '}'"],
        ),
        (
            "a = 1\n}\n",
            Mode::Vars,
            &["2:1: unexpected '}' with no open block"],
        ),
        (
            "foo bar\n",
            Mode::Generic,
            &["1:8: expected '{' to open block 'foo', found end of line"],
        ),
        (
            "foo\n",
            Mode::Generic,
            &["1:4: expected '=' or '{' after 'foo', found end of line"],
        ),
        (
            "a =\n",
            Mode::Vars,
            &["1:4: expected a value for attribute 'a', found end of line"],
        ),
        (
            "a = 'x'\n",
            Mode::Vars,
            &[
                "1:5: invalid character '\\'': strings use double quotes",
                "1:7: invalid character '\\'': strings use double quotes",
            ],
        ),
        (
            "a = [1, 2)\n",
            Mode::Vars,
            &["1:10: mismatched ')': '[' on line 1 is not closed by it"],
        ),
        ("a = (1\n", Mode::Vars, &["1:5: unclosed '('"]),
        (
            "a = 1)\n",
            Mode::Vars,
            &["1:6: unexpected ')' with no opening bracket"],
        ),
        (
            "a = 1 b = 2\n",
            Mode::Vars,
            &["1:7: unexpected identifier 'b': each attribute or block must end with a newline"],
        ),
        (
            "a = f(x) b\n",
            Mode::Vars,
            &["1:10: unexpected identifier 'b': each attribute or block must end with a newline"],
        ),
        (
            "a = { k = 1 } \"s\"\n",
            Mode::Vars,
            &["1:15: unexpected string: each attribute or block must end with a newline"],
        ),
        (
            "x = 1 ? : 2\n",
            Mode::Vars,
            &["1:9: expected an expression before ':'"],
        ),
        (
            "x = (1 + )\n",
            Mode::Vars,
            &["1:8: expected an expression after '+'"],
        ),
        (
            "r \"a\" { x = 1 + }\n",
            Mode::Generic,
            &["1:15: expected an expression after '+'"],
        ),
        (
            "x = [== 1, 2]\n",
            Mode::Vars,
            &["1:6: expected an expression before '=='"],
        ),
        (
            "= 1\n",
            Mode::Vars,
            &["1:1: expected an attribute or block, found '='"],
        ),
        (
            "a = 1\na = 2\n",
            Mode::Vars,
            &["2:1: duplicate attribute 'a' (first defined on line 1)"],
        ),
        (
            "x {\n}\n",
            Mode::Vars,
            &["1:1: blocks are not allowed in variable definitions files, found block 'x'"],
        ),
        (
            "resource \"only_type\" {}\n",
            Mode::Terraform,
            &["1:1: 'resource' block requires 2 labels, found 1"],
        ),
        (
            "variable {}\n",
            Mode::Terraform,
            &["1:1: 'variable' block requires 1 label, found 0"],
        ),
        ("  é = ;\n", Mode::Vars, &["1:7: invalid character \";\""]),
    ];
    for (text, mode, want) in cases {
        let doc = check_invariants(text, *mode);
        assert_eq!(messages(&doc), *want, "input {text:?}");
    }
}

#[test]
fn valid_expressions_are_not_flagged() {
    let text = r#"locals {
  a = var.x ? -1 : !var.y
  b = [for s in var.list : upper(s) if s != ""]
  c = { for k, v in var.m : k => v... }
  d = aws_instance.web[*].id
  e = var.obj.*.name
  f = merge(var.a, var.b...)
  g = { "k" : 1, k2 = 2 }
  h = (1 + 2) * 3 / 4 % 5 - -6
  i = a == b && c != d || e <= f && g >= h && i < j && k > l
  j = [1, 2,]
  k = templatefile("${path.module}/x.tpl", { a = 1 })
  l = <<-EOT
    ${a} + ? :
  EOT
}
"#;
    let doc = check_invariants(text, Mode::Generic);
    assert!(doc.errors.is_empty(), "{:?}", messages(&doc));
    assert_eq!(doc.items[0].body.len(), 12);
}

#[test]
fn recovery_keeps_later_items() {
    let text = "a = \nb = = 2\nblock {\n  ??? junk\n  ok = 1\n}\nc = 3\n";
    let doc = check_invariants(text, Mode::Generic);
    let names: Vec<_> = doc.items.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, vec!["a", "b", "block", "c"]);
    assert!(doc.items[2].attribute("ok").is_some());
    assert_eq!(doc.errors.len(), 2, "{:?}", messages(&doc));
}

#[test]
fn bom_crlf_and_unicode() {
    let text = "\u{feff}név = \"ünï\"\r\nb = 1\r\n";
    let doc = check_invariants(text, Mode::Vars);
    assert!(doc.errors.is_empty(), "{:?}", messages(&doc));
    assert_eq!(doc.items[0].name, "név");
    assert_eq!(doc.items[1].start_line, 2);
    let lines = LineIndex::new("ab\néé x");
    assert_eq!(lines.line_col("ab\néé x", 8), (2, 4));
    assert_eq!(lines.line(1_000), 2);
}

#[test]
fn mode_for_path() {
    assert_eq!(Mode::for_path("main.tf"), Some(Mode::Terraform));
    assert_eq!(Mode::for_path("env/prod.TFVARS"), Some(Mode::Vars));
    assert_eq!(Mode::for_path("build.pkr.hcl"), Some(Mode::Generic));
    assert_eq!(Mode::for_path("main.rs"), None);
    assert!(is_hcl_path("a.tf") && !is_hcl_path("a.tf.json"));
}

#[test]
fn hostile_deep_block_nesting() {
    let depth = 20_000;
    let mut text = "a {\n".repeat(depth);
    text.push_str(&"}\n".repeat(depth));
    let doc = check_invariants(&text, Mode::Generic);
    assert_eq!(doc.items.len(), 1);
    assert_eq!(
        messages(&doc),
        vec![format!(
            "{}:3: blocks nested more than {MAX_NESTING} levels deep",
            MAX_NESTING + 1
        )]
    );
    // Truncated: never closed.
    let doc = check_invariants(&"a {\n".repeat(depth), Mode::Generic);
    assert!(!doc.errors.is_empty());
}

#[test]
fn hostile_deep_brackets_and_templates() {
    let n = 100_000;
    let text = format!("a = {}{}\n", "[".repeat(n), "]".repeat(n));
    let doc = check_invariants(&text, Mode::Vars);
    assert_eq!(
        messages(&doc),
        vec![format!(
            "1:{}: expression nested more than {MAX_NESTING} levels deep",
            MAX_NESTING + 5
        )]
    );
    let ok = format!(
        "a = {}{}\n",
        "[".repeat(MAX_NESTING),
        "]".repeat(MAX_NESTING)
    );
    assert!(check_invariants(&ok, Mode::Vars).errors.is_empty());
    let text = format!("a = {}\n", "(".repeat(n));
    let doc = check_invariants(&text, Mode::Vars);
    assert_eq!(doc.errors.len(), n + 1);
    let text = format!("a = {}\n", "\"${".repeat(n));
    let doc = check_invariants(&text, Mode::Vars);
    assert!(!doc.errors.is_empty());
    let text = format!("a = \"{}{}\"\n", "${\"".repeat(n), "\"}".repeat(n));
    let doc = check_invariants(&text, Mode::Vars);
    assert!(doc.errors.is_empty(), "{:?}", &messages(&doc)[..1]);
    let text = format!("a = \"${{{}}}\"\n", "{".repeat(n));
    check_invariants(&text, Mode::Vars);
}

#[test]
fn every_truncation_of_the_sample_is_safe() {
    for (cut, _) in SAMPLE.char_indices() {
        let prefix = &SAMPLE[..cut];
        check_invariants(prefix, Mode::Terraform);
        check_invariants(prefix, Mode::Vars);
    }
}

#[test]
fn pseudo_random_inputs_never_panic() {
    const ALPHABET: &[&str] = &[
        "a", "b", "=", "{", "}", "[", "]", "(", ")", "\"", "${", "%{", "$${", "\\", "\n", " ", "#",
        "//", "/*", "*/", "<<", "<<-", "EOF", "\nEOF\n", "1", ".", ",", "'", ";", "é", "\r",
        "\u{feff}", "-", "resource", "\"x\"",
    ];
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    for _ in 0..3_000 {
        let mut text = String::new();
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let len = usize::try_from(state % 64).unwrap();
        for _ in 0..len {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let idx = usize::try_from(state % (ALPHABET.len() as u64)).unwrap();
            text.push_str(ALPHABET[idx]);
        }
        for mode in [Mode::Terraform, Mode::Vars, Mode::Generic] {
            check_invariants(&text, mode);
        }
    }
}

#[test]
fn empty_and_trivia_only_inputs() {
    for text in ["", "\n\n", "# only\n", "/* c */", "\u{feff}"] {
        let doc = check_invariants(text, Mode::Terraform);
        assert!(doc.items.is_empty());
        assert!(doc.errors.is_empty(), "{text:?}");
        assert_eq!(doc.trailing, Span::new(0, text.len()));
    }
}

#[test]
fn segments_without_trailing_newline() {
    let text = "a = 1\n\n# lead\nb = 2";
    let doc = check_invariants(text, Mode::Vars);
    assert_eq!(doc.items[0].segment.text(text), "a = 1\n");
    assert_eq!(doc.items[1].segment.text(text), "\n# lead\nb = 2");
    assert!(doc.trailing.is_empty());
}

#[test]
fn seam_partition_first_error_code_mask() {
    let text = "# lead\nvariable \"a\" {\n  default = <<EOF\n}\nEOF\n}\nb = 1 # c\n\n# tail\n";
    let chunks = partition(text);
    let parts: Vec<&str> = chunks.iter().map(|c| &text[c.start..c.end]).collect();
    assert_eq!(
        parts,
        vec![
            "# lead\nvariable \"a\" {\n  default = <<EOF\n}\nEOF\n}\n",
            "b = 1 # c\n",
            "\n# tail\n",
        ]
    );
    assert!(partition("").is_empty());
    assert_eq!(partition("\n"), vec![Chunk { start: 0, end: 1 }]);
    assert_eq!(partition("a = 1"), vec![Chunk { start: 0, end: 5 }]);

    assert_eq!(first_error(parts[0]), None);
    let err = first_error("x {\n  y = \"open\n}\n").unwrap();
    assert_eq!((err.line, err.column), (2, 7));
    assert!(err.message.contains("unterminated string"), "{err}");
    let err = first_error("x = [1,\n 2\n").unwrap();
    assert_eq!(err.line, 1);

    let mask = code_mask("a = \"#x\" # c\n/* d */b");
    let code: String = "a = \"#x\" # c\n/* d */b"
        .bytes()
        .zip(&mask)
        .filter(|(_, m)| **m)
        .map(|(b, _)| char::from(b))
        .collect();
    assert_eq!(code, "a = \"#x\" \nb");
    assert_eq!(line_of("a\nb\nc", 4), 3);
    assert_eq!(line_of("a", 99), 1);
}

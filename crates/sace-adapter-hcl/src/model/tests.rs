use super::*;
use crate::HclAdapter;
use crate::project::build_file;
use sace_engine::LanguageAdapter;

const MAIN_TF: &str = r#"# Root module of the demo stack.
terraform {
  required_version = ">= 1.6"
  required_providers {
    aws = {
      source  = "hashicorp/aws"
      version = "~> 5.0"
    }
  }
  backend "s3" {}
}

provider "aws" {
  region = var.region
}

provider "aws" {
  alias  = "west"
  region = "us-west-2"
}

# Deployment region.
// Must be a valid AWS region.
variable "region" {
  type     = string
  default  = "us-east-1"
  nullable = false
}

locals {
  name = "demo-${var.region}"
  tags = { Name = local.name } # inline comment
}

data "aws_ami" "ubuntu" {
  most_recent = true
}

resource "aws_instance" "web" {
  count         = 2
  ami           = data.aws_ami.ubuntu.id
  user_data     = <<-EOT
    #!/bin/sh
    echo "}"
  EOT
  tags          = local.tags
}

module "vpc" {
  source  = "terraform-aws-modules/vpc/aws"
  version = "5.1.0"
  cidr    = "10.0.0.0/16"
  name    = local.name
}

output "ip" {
  value     = aws_instance.web[0].public_ip
  sensitive = true
}

moved {
  from = aws_instance.old
  to   = aws_instance.web
}

import {
  to = aws_instance.web[0]
  id = "i-123"
}

moved {
  from = module.a
  to   = module.vpc
}

# trailing notes
"#;

fn build(text: &str) -> Vec<SymbolVersion> {
    build_file("infra/main.tf", text, "main_tf").1
}

fn by_name<'a>(syms: &'a [SymbolVersion], name: &str) -> &'a SymbolVersion {
    syms.iter()
        .find(|s| s.display_name == name)
        .unwrap_or_else(|| panic!("no symbol `{name}`"))
}

fn contract(body: &str) -> Contract {
    contract_of(&describe(body), body)
}

#[test]
fn display_names_are_unique_terraform_addresses() {
    let syms = build(MAIN_TF);
    let names: Vec<(&str, &str)> = syms
        .iter()
        .map(|s| (s.kind.as_str(), s.display_name.as_str()))
        .collect();
    assert_eq!(
        names,
        [
            ("terraform", "terraform"),
            ("provider", "provider.aws"),
            ("provider", "provider.aws.west"),
            ("variable", "var.region"),
            ("locals", "locals"),
            ("data", "data.aws_ami.ubuntu"),
            ("resource", "aws_instance.web"),
            ("module", "module.vpc"),
            ("output", "output.ip"),
            ("moved", "moved"),
            ("import", "import"),
            ("moved", "moved#2"),
            (TRIVIA_KIND, TRIVIA_KIND),
        ]
    );
    let keys: BTreeSet<(&str, &str)> = syms
        .iter()
        .map(|s| (s.namespace.as_str(), s.display_name.as_str()))
        .collect();
    assert_eq!(keys.len(), syms.len());
    assert_eq!(
        syms.iter().map(|s| s.body.as_str()).collect::<String>(),
        MAIN_TF
    );
    let attr = describe("# r\nregion = \"eu-west-1\"\n");
    assert_eq!(
        (attr.kind.as_str(), attr.display.as_str(), attr.line),
        (ATTRIBUTE_KIND, "region", 2)
    );
}

#[test]
fn decl_lines_and_docs_are_exact() {
    let syms = build(MAIN_TF);
    let mut line = 1;
    for s in &syms {
        let d = describe(&s.body);
        let decl = MAIN_TF.lines().nth((line + d.line - 2) as usize).unwrap();
        if s.kind != TRIVIA_KIND {
            assert!(decl.starts_with(&s.kind), "{decl:?} for {}", s.display_name);
        }
        assert_eq!(s.source_line, Some(line + d.line - 1), "{}", s.display_name);
        line += u32::try_from(s.body.matches('\n').count()).unwrap();
    }
    let region = describe(&by_name(&syms, "var.region").body);
    assert_eq!(
        region.doc,
        "Deployment region.\nMust be a valid AWS region."
    );
    assert_eq!(region.line, 4);
    assert_eq!(
        describe(&by_name(&syms, "terraform").body).doc,
        "Root module of the demo stack."
    );
    assert_eq!(by_name(&syms, "locals").doc, "");
    assert_eq!(describe("# only a note\n").line, 1);
}

#[test]
fn contracts_are_canonical() {
    let syms = build(MAIN_TF);
    let surface = |n: &str| by_name(&syms, n).contract.surface.clone();
    assert_eq!(
        surface("var.region"),
        "variable var.region\ntype: string\ndefault: \"us-east-1\"\nnullable: false\n\
             sensitive: false"
    );
    assert_eq!(surface("output.ip"), "output output.ip\nsensitive: true");
    assert_eq!(
        surface("aws_instance.web"),
        "resource aws_instance.web\naddress: aws_instance.web\nexpansion: count"
    );
    assert_eq!(
        surface("data.aws_ami.ubuntu"),
        "data data.aws_ami.ubuntu\naddress: data.aws_ami.ubuntu\nexpansion: single"
    );
    assert_eq!(
        surface("module.vpc"),
        "module module.vpc\naddress: module.vpc\nsource: \"terraform-aws-modules/vpc/aws\"\n\
             version: \"5.1.0\"\nexpansion: single\ninputs: cidr, name"
    );
    assert_eq!(
        surface("terraform"),
        "terraform terraform\nrequired_version: \">= 1.6\"\nrequired_providers: aws\n\
             backend: s3"
    );
    assert_eq!(
        surface("locals"),
        "locals locals\ndefines: local.name, local.tags"
    );
    assert_eq!(surface("provider.aws"), "provider provider.aws");
    assert_eq!(
        surface("provider.aws.west"),
        "provider provider.aws.west\nalias: west"
    );
    assert_eq!(
        surface("moved"),
        "moved moved\nfrom: aws_instance.old\nto: aws_instance.web"
    );
    assert_eq!(
        surface("import"),
        "import import\nto: aws_instance.web[0]\nid: \"i-123\""
    );
    assert_eq!(surface(TRIVIA_KIND), "trivia trivia");
    assert_eq!(contract("region = \"x\"\n").surface, "attribute region");
    assert!(syms.iter().all(|s| s.contract.language == LANGUAGE));
}

#[test]
fn contracts_ignore_layout_comments_and_bodies() {
    let a = contract("variable \"x\" {\n  type = map(object({ a = string }))\n}\n");
    let b = contract(
        "# doc\nvariable \"x\" {\n  type = map(\n    object({a=string}) # c\n  )\n  \
             description = \"d\"\n}\n\n",
    );
    assert_eq!(a, b);
    let r1 = contract("resource \"t\" \"n\" {\n  a = 1\n}\n");
    let r2 = contract("resource \"t\" \"n\" {\n  a = 2\n  b {}\n}\n");
    assert_eq!(r1, r2);
}

#[test]
fn unknown_or_malformed_blocks_keep_a_conservative_contract() {
    let c1 = contract("check \"health\" {\n  a = 1\n}\n");
    let c2 = contract("check \"health\" {\n  a = 2\n}\n");
    assert_eq!(c1.surface, "check check.health\nbody: a = 1");
    assert_eq!(classify_compat(&c1, &c2), CompatClass::Breaking);
    let broken = contract("variable \"x\" {\n  type = [\n}\n");
    assert!(broken.surface.starts_with("variable var.x\nbody: "));
    let deep = format!(
        "variable \"x\" {{\n  default = {}1{}\n}}\n",
        "[".repeat(10_000),
        "]".repeat(10_000)
    );
    assert!(
        contract(&deep)
            .surface
            .starts_with("variable var.x\nbody: ")
    );
    let template = format!(
        "locals {{\n  a = {}x{}\n}}\n",
        "\"${".repeat(5_000),
        "}\"".repeat(5_000)
    );
    assert!(
        contract(&template)
            .surface
            .starts_with("locals locals\nbody: ")
    );
}

fn var(attrs: &str) -> Contract {
    contract(&format!("variable \"v\" {{\n{attrs}\n}}\n"))
}

#[test]
fn compat_variables() {
    let base = var("type = string\ndefault = \"a\"");
    assert_eq!(classify_compat(&base, &base), CompatClass::Identical);
    for (attrs, want) in [
        ("type = number\ndefault = \"a\"", CompatClass::Breaking),
        ("type = string", CompatClass::Breaking),
        ("type = string\ndefault = \"b\"", CompatClass::Compatible),
        (
            "type = string\ndefault = \"a\"\nnullable = false",
            CompatClass::Breaking,
        ),
        (
            "type = string\ndefault = \"a\"\nsensitive = true",
            CompatClass::Breaking,
        ),
        (
            "type    = string # same\ndefault = \"a\"\ndescription = \"d\"",
            CompatClass::Identical,
        ),
    ] {
        assert_eq!(classify_compat(&base, &var(attrs)), want, "{attrs}");
    }
    let required = var("type = string");
    assert_eq!(classify_compat(&required, &base), CompatClass::Compatible);
    let strict = var("type = string\nnullable = false");
    assert_eq!(classify_compat(&strict, &required), CompatClass::Compatible);
}

#[test]
fn compat_outputs_resources_modules_locals_terraform() {
    let out = |s: &str| contract(&format!("output \"o\" {{\n  value = 1\n{s}}}\n"));
    assert_eq!(
        classify_compat(&out(""), &out("  sensitive = true\n")),
        CompatClass::Breaking
    );
    assert_eq!(
        classify_compat(&out("  sensitive = true\n"), &out("")),
        CompatClass::Compatible
    );
    let res = |s: &str| contract(&format!("resource \"t\" \"n\" {{\n{s}}}\n"));
    assert_eq!(
        classify_compat(&res(""), &res("  for_each = toset([])\n")),
        CompatClass::Breaking
    );
    let renamed = contract("resource \"t\" \"m\" {}\n");
    assert_eq!(classify_compat(&res(""), &renamed), CompatClass::Breaking);
    let module = |s: &str| contract(&format!("module \"m\" {{\n  source = \"./m\"\n{s}}}\n"));
    assert_eq!(
        classify_compat(&module(""), &module("  x = 1\n")),
        CompatClass::Compatible
    );
    assert_eq!(
        classify_compat(&module(""), &module("  version = \"2\"\n")),
        CompatClass::Breaking
    );
    let moved_src = contract("module \"m\" {\n  source = \"./n\"\n}\n");
    assert_eq!(
        classify_compat(&module(""), &moved_src),
        CompatClass::Breaking
    );
    let locals = |s: &str| contract(&format!("locals {{\n{s}}}\n"));
    assert_eq!(
        classify_compat(&locals("  a = 1\n"), &locals("  a = 1\n  b = 2\n")),
        CompatClass::Compatible
    );
    assert_eq!(
        classify_compat(&locals("  a = 1\n  b = 2\n"), &locals("  b = 2\n")),
        CompatClass::Breaking
    );
    let tf = |s: &str| {
        contract(&format!(
            "terraform {{\n  required_providers {{\n{s}  }}\n}}\n"
        ))
    };
    assert_eq!(
        classify_compat(&tf("    a = {}\n"), &tf("    a = {}\n    b = {}\n")),
        CompatClass::Compatible
    );
    assert_eq!(
        classify_compat(&tf("    a = {}\n    b = {}\n"), &tf("    b = {}\n")),
        CompatClass::Breaking
    );
    let other = Contract::new("config", "locals locals\ndefines: local.a");
    assert_eq!(
        classify_compat(&locals("  a = 1\n"), &other),
        CompatClass::Unknown
    );
}

#[test]
fn adapter_parse_symbol_and_compat_use_the_model() {
    let adapter = HclAdapter::new();
    let syms = build(MAIN_TF);
    for s in syms.iter().filter(|s| s.kind != TRIVIA_KIND) {
        let Ok(p) = adapter.parse_symbol(&s.body) else {
            panic!("parse_symbol failed for {}", s.display_name);
        };
        assert!(p.ok, "{}: {:?}", s.display_name, p.syntax_error);
        assert_eq!(p.kind.as_deref(), Some(s.kind.as_str()));
        assert_eq!(p.namespace.as_deref(), Some(s.namespace.as_str()));
        assert_eq!(p.contract.as_ref(), Some(&s.contract));
        assert_eq!(p.doc.as_deref(), Some(s.doc.as_str()));
        let base = s.display_name.split('#').next().unwrap_or_default();
        assert_eq!(p.display_name.as_deref(), Some(base));
    }
    let old = var("type = string");
    let new = var("type = number");
    assert_eq!(adapter.classify_compat(&old, &new), CompatClass::Breaking);
    assert_eq!(
        adapter.classify_compat(&old, &var("type = string\ndefault = 1")),
        CompatClass::Compatible
    );
}

#[test]
fn normalize_expr_is_canonical() {
    assert_eq!(
        normalize_expr("map( object( {a=string} ) )"),
        "map(object({a = string}))"
    );
    assert_eq!(normalize_expr("var . x  # c"), "var.x");
    assert_eq!(normalize_expr("[1 ,2]"), "[1, 2]");
    assert_eq!(normalize_expr("\"a  b\""), "\"a  b\"");
    assert_eq!(normalize_expr("\"unterminated  x"), "\"unterminated x");
}

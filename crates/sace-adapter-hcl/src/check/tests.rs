use super::hook::parse_validate_json;
use super::{
    Ref, UNRESOLVED_PREFIX, VALIDATE_ENV, VALIDATE_TIMEOUT_ENV, ValidateHook, definitions,
    is_hcl_path, is_module_path, is_override_path, lex, line_of, module_dir, parse, references,
    unresolved_in_module, validate_with,
};
use sace_model::{Container, DependencyEdge, Diagnostic, EdgeKind, Snapshot, SymbolVersion};
use std::collections::BTreeSet;

#[cfg(unix)]
#[test]
fn timed_out_validator_cannot_leave_a_plugin_running() {
    use super::hook::{run_cmd, scratch_dir};
    use std::io;
    use std::time::Duration;

    let scratch = scratch_dir().expect("scratch directory");
    let result = run_cmd(
        "sh",
        &["-c", "(sleep 1; touch leaked) & echo ready > started; wait"],
        scratch.path(),
        scratch.path(),
        400,
    );
    let started = scratch.path().join("started").is_file();
    std::thread::sleep(Duration::from_secs(1));
    let leaked = scratch.path().join("leaked").exists();
    drop(scratch);
    assert_eq!(
        result.expect_err("validator should time out").kind(),
        io::ErrorKind::TimedOut
    );
    assert!(started);
    assert!(!leaked);
}

const MAIN: &str = r#"terraform {
  required_version = ">= 1.6"
  required_providers {
aws = { source = "hashicorp/aws", version = "~> 5.0" }
  }
  backend "s3" {}
}

provider "aws" {
  region = var.region
}

provider "aws" {
  alias  = "east"
  region = "us-east-1"
}

/* Inputs. */
variable "region" {
  type    = string
  default = "us-west-2"
  validation {
condition     = can(regex("^[a-z]+-[a-z]+-[0-9]$", var.region))
error_message = "Bad region: ${var.region}."
  }
}

variable "rules" {
  type = map(object({
port = number
cidr = optional(list(string), ["0.0.0.0/0"])
  }))
  default = {}
}

locals {
  name   = "app-${var.region}" # trailing comment
  tags   = merge({ Name = local.name }, { "Env" = "prod" })
  ports  = [for k, r in var.rules : r.port if r.port > 0]
  lookup = { for k, v in var.rules : k => v.cidr... }
  doc    = <<-EOT
Region: ${var.region}
%{ for p in local.ports ~}
port ${p}
%{ endfor ~}
Literal: $${not_a_ref.value}
  EOT
  arn    = provider::aws::arn_parse("arn:aws:iam::123:role/x").account_id
  neg    = -1.5e3 * 2
}

data "aws_ami" "base" {
  most_recent = true
  owners      = ["amazon"]
}

resource "aws_security_group" "web" {
  name = local.name
  dynamic "ingress" {
for_each = var.rules
iterator = rule_item
content {
  from_port   = rule_item.value.port
  cidr_blocks = ingress.value.cidr
}
  }
}

resource "aws_instance" "web" {
  count                  = 2
  ami                    = data.aws_ami.base.id
  vpc_security_group_ids = [aws_security_group.web.id]
  provider               = aws.east
  tags                   = local.tags
  lifecycle {
ignore_changes       = [metadata_options.http_tokens, tags]
replace_triggered_by = [aws_security_group.web.id]
  }
}

module "network" {
  source    = "./modules/network"
  providers = { aws = aws.east }
  name      = local.name
}

output "ip" {
  value = aws_instance.web[0].private_ip
}

output "vpc" { value = module.network.vpc_id }

moved {
  from = aws_instance.old
  to   = aws_instance.web
}

check "health" {
  data "http" "probe" {
url = "https://${aws_instance.web[0].public_dns}"
  }
  assert {
condition     = data.http.probe.status_code == 200
error_message = "unhealthy"
  }
}
"#;

/// One snapshot: `files` are `(path, member bodies)`; ids are `s<file>_<member>`.
fn snapshot(files: &[(&str, &[&str])]) -> Snapshot {
    let mut snap = Snapshot::default();
    for (fi, (path, bodies)) in files.iter().enumerate() {
        let cid = format!("ctr_{fi}");
        let mut ctr = Container::new(cid.clone(), "hcl", "module", *path, true);
        for (mi, body) in bodies.iter().enumerate() {
            let sid = format!("s{fi}_{mi}");
            let mut sv = SymbolVersion {
                symbol_id: sid.clone(),
                alive: true,
                language: "hcl".into(),
                kind: "block".into(),
                display_name: format!("block{fi}_{mi}"),
                namespace: String::new(),
                container_id: cid.clone(),
                parent_id: None,
                visibility: "public".into(),
                body: (*body).to_string(),
                doc: String::new(),
                contract: sace_model::Contract::new("hcl", ""),
                refs: BTreeSet::new(),
                order_rank: u64::try_from(mi + 1).unwrap() * 1024,
                body_hash: String::new(),
                version_hash: String::new(),
                body_commit: String::new(),
                meta_commit: String::new(),
                last_commit: String::new(),
                sym_ver: 0,
                source_line: None,
            };
            sv.rehash();
            ctr.members.push(sid.clone());
            snap.symbols.insert(sid, sv);
        }
        ctr.rehash();
        snap.containers.insert(cid, ctr);
    }
    snap
}

fn ids(list: &[&str]) -> BTreeSet<String> {
    list.iter().map(|s| (*s).to_string()).collect()
}

fn check(snap: &Snapshot, list: &[&str]) -> Vec<Diagnostic> {
    validate_with(snap, &ids(list), &ValidateHook::disabled())
}

fn syntax_error(src: &str) -> (u32, String) {
    let p = parse(src);
    let e = p
        .errors
        .first()
        .unwrap_or_else(|| panic!("no error in {src:?}"));
    (line_of(src, e.at), e.message.clone())
}

#[test]
fn paths_and_modules() {
    assert!(is_hcl_path("infra/main.tf"));
    assert!(is_hcl_path("prod.tfvars"));
    assert!(is_hcl_path("x/main.tofu"));
    assert!(is_hcl_path("tests/a.tftest.hcl"));
    assert!(!is_hcl_path("main.tf.json"));
    assert!(!is_hcl_path(".tf"));
    assert!(is_module_path("a/b.TF"));
    assert!(!is_module_path("a/b.tfvars"));
    assert!(is_override_path("a/override.tf"));
    assert!(is_override_path("a/dns_override.tofu"));
    assert!(!is_override_path("a/overrides.tf"));
    assert_eq!(module_dir("infra/net/main.tf"), "infra/net");
    assert_eq!(module_dir("main.tf"), "");
}

#[test]
fn realistic_module_is_valid_hcl() {
    let p = parse(MAIN);
    assert!(p.errors.is_empty(), "{:?}", p.errors);
    assert!(p.lexed.interps.len() >= 6, "{}", p.lexed.interps.len());
}

#[test]
fn definitions_cover_every_addressable_block() {
    let p = parse(MAIN);
    let defs: BTreeSet<String> = definitions(MAIN, &p)
        .into_iter()
        .map(|d| d.address)
        .collect();
    for want in [
        "provider.aws",
        "provider.aws.east",
        "variable.region",
        "variable.rules",
        "local.name",
        "local.tags",
        "local.doc",
        "data.aws_ami.base",
        "resource.aws_security_group.web",
        "resource.aws_instance.web",
        "module.network",
        "output.ip",
        "output.vpc",
        "data.http.probe",
    ] {
        assert!(defs.contains(want), "missing {want}: {defs:?}");
    }
    assert!(!defs.iter().any(|d| d.starts_with("terraform")));
    let nested = definitions(MAIN, &p)
        .into_iter()
        .find(|d| d.address == "data.http.probe")
        .unwrap();
    assert!(nested.nested);
}

#[test]
fn references_skip_iterators_moved_and_non_reference_attributes() {
    let p = parse(MAIN);
    let refs: BTreeSet<String> = references(MAIN, &p)
        .into_iter()
        .map(|r| r.reference.display())
        .collect();
    for want in [
        "var.region",
        "var.rules",
        "local.name",
        "local.tags",
        "local.ports",
        "data.aws_ami.base",
        "aws_security_group.web",
        "aws_instance.web",
        "module.network",
        "data.http.probe",
    ] {
        assert!(refs.contains(want), "missing {want}: {refs:?}");
    }
    for not in [
        "aws_instance.old",
        "metadata_options.http_tokens",
        "rule_item.value",
        "ingress.value",
        "not_a_ref.value",
        "aws.east",
    ] {
        assert!(!refs.contains(not), "unexpected {not}: {refs:?}");
    }
    assert!(
        !refs
            .iter()
            .any(|r| r.starts_with("r.") || r.starts_with("v."))
    );
}

#[test]
fn syntax_errors_are_anchored_to_their_line() {
    let cases: &[(&str, u32, &str)] = &[
        ("a = \"open\nb = 1\n", 1, "unterminated string"),
        (
            "x = 1\nresource \"a\" \"b\" {\n  c = 1\n",
            2,
            "never closed",
        ),
        ("x = [1,\n  2)\n", 2, "mismatched `)`"),
        ("x = (1\n", 1, "never closed"),
        ("a = 1\nb =\n", 2, "has no value"),
        ("block {\n  a = 1\n  a = 2\n}\n", 3, "more than once"),
        ("a = 1\n}\n", 2, "unexpected `}`"),
        ("a {} b = 1\n", 1, "closing `}`"),
        ("a = 1;\n", 1, "unexpected character `;`"),
        ("a = 1 2\n", 1, "expected an operator"),
        ("\n\nbare\n", 3, "neither an attribute"),
        ("r \"x\" = 1\n", 1, "expected `=` or `{`"),
        ("x = <<EOT\nhello\n", 1, "heredoc `<<EOT` is never closed"),
        ("x = <<EOT oops\nEOT\n", 1, "malformed heredoc"),
        ("x = \"${var.a\n", 1, "interpolation is never closed"),
        ("x = \"${var.a\"\n", 1, "unterminated string"),
        ("/* open\n\na = 1\n", 1, "block comment"),
        ("res \"${x}\" {\n}\n", 1, "labels cannot contain"),
        (
            "a = \"${ (1 }\"\n",
            1,
            "`(` opened at line 1 is never closed",
        ),
        ("a = \"${ [1 ) }\"\n", 1, "mismatched `)`"),
    ];
    for (src, line, msg) in cases {
        let (got_line, got) = syntax_error(src);
        assert!(got.contains(msg), "{src:?}: {got}");
        assert_eq!(got_line, *line, "{src:?}: {got}");
    }
}

#[test]
fn valid_edge_syntax_is_accepted() {
    for src in [
        "",
        "# only a comment\n",
        "a = 1\n",
        "a = 1",
        "b { c = 1 }\n",
        "b {}\n",
        "x = {\n  a = 1\n  b = [\n    1,\n    2,\n  ]\n}\n",
        "x = a ? b : c\n",
        "x = jsonencode(<<EOT\n{\"a\": 1}\nEOT\n)\n",
        "x = \"a\\\"b${\"q\"}\"\n",
        "x = \"${~ var.a ~}\"\n",
        "x = \"%%{ not a directive } $${nor.this}\"\n",
        "x = \"héllo\"\nnaïve = 1\n",
        "x = [for s in var.l : upper(s)]\r\n",
        "x = { for k, v in var.m : k => v... if v != null }\n",
    ] {
        let p = parse(src);
        assert!(p.errors.is_empty(), "{src:?}: {:?}", p.errors);
    }
}

#[test]
fn hostile_input_never_overflows() {
    let deep_blocks = "a {\n".repeat(10_000);
    assert!(!parse(&deep_blocks).errors.is_empty());
    let deep_expr = format!("x = {}\n", "[".repeat(100_000));
    assert!(!parse(&deep_expr).errors.is_empty());
    let deep_tpl = format!("x = {}\n", "\"${".repeat(10_000));
    assert!(!parse(&deep_tpl).errors.is_empty());
    let garbage: String = (0u8..=255).map(char::from).collect();
    let _ = parse(&garbage);
    assert!(lex("x = \"\\").errors.len() == 1);
    let _ = parse("<<");
    let _ = parse("<<-\n");
    let _ = parse("x = 1e+\n");
}

#[test]
fn syntax_error_fails_commit_on_the_exact_symbol_and_line() {
    let snap = snapshot(&[(
        "infra/main.tf",
        &[
            "variable \"a\" {}\n",
            "\nresource \"null_resource\" \"x\" {\n  triggers = { a = var.a\n}\n",
        ],
    )]);
    let d = check(&snap, &["s0_1"]);
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(d[0].symbol_id, "s0_1");
    assert!(d[0].message.contains("never closed"), "{}", d[0].message);
    assert_eq!(d[0].line, 2, "{d:?}");
    assert!(check(&snap, &["s0_0"]).is_empty());
}

#[test]
fn tfvars_and_hcl_files_get_syntax_checks_only() {
    let snap = snapshot(&[
        ("env/prod.tfvars", &["region = var.missing\n", "x = [\n"]),
        (
            "tests/a.tftest.hcl",
            &["run \"r\" {\n  assert {\n    condition = output.x == run.y.z\n  }\n}\n"],
        ),
        ("README.md", &["# not hcl {{{\n"]),
    ]);
    assert!(check(&snap, &["s0_0", "s1_0", "s2_0"]).is_empty());
    let d = check(&snap, &["s0_1"]);
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].symbol_id, "s0_1");
}

#[test]
fn tfvars_keys_assigned_twice_in_one_file_fail() {
    let snap = snapshot(&[
        (
            "env/prod.tfvars",
            &[
                "region = \"a\"\n",
                "\n# again\nregion = \"b\"\n",
                "zone = 1\n",
            ],
        ),
        ("env/dev.tfvars", &["region = \"c\"\n"]),
    ]);
    let d = check(&snap, &["s0_1"]);
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!((d[0].symbol_id.as_str(), d[0].line), ("s0_1", 3));
    assert!(d[0].message.contains("`region`"), "{}", d[0].message);
    assert!(check(&snap, &["s0_2", "s1_0"]).is_empty());
}

#[test]
fn duplicate_addresses_across_files_of_one_module_fail() {
    let web = "resource \"aws_instance\" \"web\" {\n  ami = \"x\"\n}\n";
    let snap = snapshot(&[
        ("infra/a.tf", &[web, "variable \"v\" {}\n"]),
        ("infra/b.tf", &["\n# again\n", web]),
        ("other/c.tf", &[web, "variable \"v\" {}\n"]),
    ]);
    let d = check(&snap, &["s1_1"]);
    assert_eq!(d.len(), 1, "{d:?}");
    assert!(
        d[0].message
            .contains("duplicate block address `resource.aws_instance.web`")
    );
    assert!(d[0].message.contains("infra/a.tf"), "{}", d[0].message);
    assert_eq!(d[0].line, 1);
    // Another module may reuse the same addresses.
    assert!(check(&snap, &["s2_0", "s2_1"]).is_empty());
}

#[test]
fn every_duplicate_kind_is_detected() {
    let cases: &[(&str, &str)] = &[
        ("data \"aws_ami\" \"a\" {}\n", "data.aws_ami.a"),
        ("variable \"v\" {}\n", "variable.v"),
        ("output \"o\" { value = 1 }\n", "output.o"),
        ("module \"m\" { source = \"./m\" }\n", "module.m"),
        ("locals {\n  k = 1\n}\n", "local.k"),
        ("provider \"aws\" {}\n", "provider.aws"),
        ("provider \"aws\" {\n  alias = \"e\"\n}\n", "provider.aws.e"),
        (
            "ephemeral \"random_password\" \"p\" {}\n",
            "ephemeral.random_password.p",
        ),
    ];
    for (body, addr) in cases {
        let snap = snapshot(&[("m/a.tf", &[body]), ("m/b.tf", &[body])]);
        let d = check(&snap, &["s1_0"]);
        assert_eq!(d.len(), 1, "{addr}: {d:?}");
        assert!(
            d[0].message.contains(&format!("`{addr}`")),
            "{}",
            d[0].message
        );
    }
    // Distinct aliases and `terraform` blocks are not duplicates.
    let snap = snapshot(&[(
        "m/a.tf",
        &[
            "provider \"aws\" {}\n",
            "provider \"aws\" {\n  alias = \"e\"\n}\n",
            "terraform {}\n",
            "terraform {}\n",
        ],
    )]);
    assert!(check(&snap, &["s0_0", "s0_1", "s0_2", "s0_3"]).is_empty());
}

#[test]
fn duplicate_local_keys_across_locals_blocks_and_within_one_symbol() {
    let snap = snapshot(&[(
        "m/main.tf",
        &[
            "locals {\n  a = 1\n  b = 2\n}\n",
            "\nlocals {\n  b = 3\n}\n",
            "variable \"x\" {}\nvariable \"x\" {}\n",
        ],
    )]);
    let d = check(&snap, &["s0_1"]);
    assert_eq!(d.len(), 1, "{d:?}");
    assert!(d[0].message.contains("`local.b`"));
    assert_eq!(d[0].line, 3);
    let d = check(&snap, &["s0_2"]);
    assert_eq!(d.len(), 2, "{d:?}");
    assert!(
        d.iter()
            .any(|x| x.line == 2 && x.message.contains("this same symbol"))
    );
}

#[test]
fn override_files_and_tofu_shadowed_files_are_not_duplicates() {
    let body = "resource \"aws_instance\" \"web\" {}\n";
    let snap = snapshot(&[
        ("m/main.tf", &[body]),
        ("m/override.tf", &[body]),
        ("m/web_override.tf", &[body]),
        ("n/main.tf", &[body]),
        ("n/main.tofu", &[body]),
    ]);
    assert!(check(&snap, &["s0_0", "s1_0", "s2_0"]).is_empty());
    assert!(check(&snap, &["s4_0"]).is_empty());
}

#[test]
fn unresolved_references_fail_and_resolve_across_files() {
    let snap = snapshot(&[
        ("m/variables.tf", &["variable \"region\" {}\n"]),
        (
            "m/main.tf",
            &[
                "locals {\n  r = var.region\n}\n",
                "resource \"aws_instance\" \"a\" {\n  ami  = data.aws_ami.x.id\n  zone = var.zone\n  name = local.nope\n  subnet = aws_subnet.s.id\n  mod = module.net.id\n  e = ephemeral.random_password.p.result\n  ok = local.r\n}\n",
            ],
        ),
    ]);
    assert!(check(&snap, &["s1_0"]).is_empty());
    let d = check(&snap, &["s1_1"]);
    let msgs: Vec<&str> = d.iter().map(|x| x.message.as_str()).collect();
    assert_eq!(d.len(), 6, "{msgs:#?}");
    for (want, line) in [
        ("`data.aws_ami.x`", 2),
        ("`var.zone`", 3),
        ("`local.nope`", 4),
        ("`aws_subnet.s`", 5),
        ("`module.net`", 6),
        ("`ephemeral.random_password.p`", 7),
    ] {
        let hit = d.iter().find(|x| x.message.contains(want)).unwrap();
        assert_eq!(hit.line, line, "{want}");
        assert_eq!(hit.symbol_id, "s1_1");
        assert!(hit.message.contains("module `m`"), "{}", hit.message);
    }
}

#[test]
fn baseline_tolerates_recorded_refs_but_not_new_breakage() {
    let mut snap = snapshot(&[(
        "main.tf",
        &["output \"o\" {\n  value = [var.external, var.fresh]\n}\n"],
    )]);
    let sv = snap.symbols.get_mut("s0_0").unwrap();
    sv.refs.insert(DependencyEdge {
        to: format!("{UNRESOLVED_PREFIX}var.external"),
        kind: EdgeKind::Unresolved,
    });
    let d = check(&snap, &["s0_0"]);
    assert_eq!(d.len(), 1, "{d:?}");
    assert!(d[0].message.contains("`var.fresh`"));
    assert!(d[0].message.contains("module `.`"));
    let sv = snap.symbols.get_mut("s0_0").unwrap();
    sv.refs.insert(DependencyEdge {
        to: "var.fresh".into(),
        kind: EdgeKind::Unresolved,
    });
    assert!(check(&snap, &["s0_0"]).is_empty());
}

#[test]
fn deleting_a_declaration_breaks_untouched_users() {
    let mut snap = snapshot(&[
        ("m/vars.tf", &["variable \"a\" {}\n", "variable \"b\" {}\n"]),
        (
            "m/main.tf",
            &[
                "output \"x\" {\n  value = var.a\n}\n",
                "output \"y\" {\n  value = var.b\n}\n",
                "output \"z\" {\n  value = var.legacy\n}\n",
            ],
        ),
    ]);
    snap.symbols.get_mut("s0_0").unwrap().alive = false;
    let d = check(&snap, &["s0_0"]);
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(d[0].symbol_id, "s1_0");
    assert_eq!(d[0].line, 2);
    assert!(d[0].message.contains("deleted in this transaction"));
    // Re-declaring it elsewhere in the same transaction resolves it.
    let mut snap2 = snap.clone();
    snap2.symbols.get_mut("s0_1").unwrap().body = "variable \"b\" {}\nvariable \"a\" {}\n".into();
    assert!(check(&snap2, &["s0_0", "s0_1"]).is_empty());
}

#[test]
fn dependents_of_a_rewritten_symbol_are_rechecked() {
    let mut snap = snapshot(&[(
        "m/main.tf",
        &[
            "variable \"renamed\" {}\n",
            "output \"x\" {\n  value = var.a\n}\n",
        ],
    )]);
    snap.symbols
        .get_mut("s0_1")
        .unwrap()
        .refs
        .insert(DependencyEdge {
            to: "s0_0".into(),
            kind: EdgeKind::References,
        });
    let d = check(&snap, &["s0_0"]);
    assert_eq!(d.len(), 1, "{d:?}");
    assert_eq!(d[0].symbol_id, "s0_1");
    assert!(d[0].message.contains("`var.a`"));
}

#[test]
fn syntax_errors_suppress_module_checks() {
    let snap = snapshot(&[(
        "m/main.tf",
        &[
            "output \"x\" {\n  value = var.nope\n",
            "variable \"v\" {}\n",
        ],
    )]);
    let d = check(&snap, &["s0_0", "s0_1"]);
    assert_eq!(d.len(), 1, "{d:?}");
    assert!(d[0].message.starts_with("HCL syntax error"));
}

#[test]
fn unresolved_in_module_lists_import_baseline() {
    let snap = snapshot(&[(
        "m/main.tf",
        &[
            "variable \"a\" {}\n",
            "output \"x\" {\n  value = [var.a, var.b, var.b, aws_vpc.main.id]\n}\n",
        ],
    )]);
    let sv = snap.symbols.get("s0_1").unwrap();
    let got = unresolved_in_module(&snap, sv);
    assert_eq!(
        got,
        vec![
            Ref::Var("b".into()),
            Ref::Resource("aws_vpc".into(), "main".into())
        ]
    );
    assert_eq!(got[1].baseline_key(), "hcl-unresolved:aws_vpc.main");
}

#[test]
fn hook_config_parsing() {
    let env = |v: &'static str| {
        ValidateHook::from_lookup(move |k| (k == VALIDATE_ENV).then(|| v.to_string()))
    };
    assert!(!ValidateHook::from_lookup(|_| None).is_enabled());
    assert!(!env("0").is_enabled());
    assert!(!env(" off ").is_enabled());
    let auto = env("auto");
    assert_eq!(auto.binaries, vec!["tofu", "terraform"]);
    assert!(!auto.required);
    assert!(env("require").required);
    let custom = env("/opt/tf/terraform");
    assert_eq!(custom.binaries, vec!["/opt/tf/terraform"]);
    assert!(!custom.required);
    let req = env("require:tofu");
    assert_eq!(
        (req.binaries.clone(), req.required),
        (vec!["tofu".to_string()], true)
    );
    let t = ValidateHook::from_lookup(|k| (k == VALIDATE_TIMEOUT_ENV).then(|| "1500".to_string()));
    assert_eq!(t.timeout_ms, 1500);
}

#[test]
fn validate_json_errors_are_extracted() {
    let out = r#"{"format_version":"1.0","valid":false,"error_count":1,"warning_count":1,"diagnostics":[
        {"severity":"warning","summary":"w","detail":""},
        {"severity":"error","summary":"Unsupported argument","detail":"An argument named \"amix\" is not expected here.","range":{"filename":"main.tf","start":{"line":5,"column":3}}}]}"#;
    let got = parse_validate_json(out).unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].0, "Unsupported argument");
    assert_eq!(got[0].2.as_deref(), Some("main.tf"));
    assert_eq!(got[0].3, Some(5));
    assert!(parse_validate_json("Error: not json").is_none());
}

#[test]
fn hook_missing_binary_is_skipped_unless_required() {
    let snap = snapshot(&[("m/main.tf", &["variable \"a\" {}\n"])]);
    let missing = ValidateHook {
        binaries: vec!["sace-definitely-not-installed-terraform".into()],
        timeout_ms: 5_000,
        required: false,
    };
    assert!(validate_with(&snap, &ids(&["s0_0"]), &missing).is_empty());
    let required = ValidateHook {
        required: true,
        ..missing
    };
    let d = validate_with(&snap, &ids(&["s0_0"]), &required);
    assert_eq!(d.len(), 1, "{d:?}");
    assert!(d[0].message.contains("could not run"), "{}", d[0].message);
}

#[cfg(unix)]
#[test]
fn hook_maps_validator_errors_to_symbols() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("sace-hcl-fake-tf-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("terraform");
    std::fs::write(
        &bin,
        "#!/bin/sh\nif [ \"$1\" = init ]; then exit 0; fi\n[ -f main.tf ] || exit 3\nprintf '%s' '{\"valid\":false,\"diagnostics\":[{\"severity\":\"error\",\"summary\":\"Unsupported argument\",\"detail\":\"amix\",\"range\":{\"filename\":\"main.tf\",\"start\":{\"line\":4}}},{\"severity\":\"error\",\"summary\":\"Global\",\"detail\":\"\"}]}'\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let snap = snapshot(&[(
        "m/main.tf",
        &[
            "variable \"a\" {}\n\n",
            "resource \"aws_instance\" \"x\" {\n  amix = var.a\n}",
        ],
    )]);
    let hook = ValidateHook {
        binaries: vec![
            "sace-definitely-not-installed-tofu".into(),
            bin.display().to_string(),
        ],
        timeout_ms: 20_000,
        required: false,
    };
    let d = validate_with(&snap, &ids(&["s0_1"]), &hook);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(d.len(), 2, "{d:?}");
    assert_eq!(d[0].symbol_id, "s0_1");
    assert_eq!(d[0].line, 2, "{d:?}");
    assert_eq!(
        d[0].message,
        "terraform validate: Unsupported argument: amix"
    );
    assert_eq!((d[1].symbol_id.as_str(), d[1].line), ("s0_1", 1));
}

//! `CommitEngine` integration tests for the Terraform / HCL adapter: byte-exact import / export of
//! a multi-file module (`.tf` + `.tfvars`, root + child module), concurrent edits to separate
//! `variable` / `resource` / `output` blocks of ONE `.tf` file, rejection of syntax errors,
//! duplicate block addresses and undefined `var.` / `local.` references, a `rename_symbol`-style
//! rename of a variable across files, and hostile malformed HCL that must never panic.
//!
//! Symbols are located by their block header (`resource "aws_vpc" "main"`) rather than by display
//! name, so the suite pins observable behaviour, not the adapter's naming scheme.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test-crate helpers (not only #[test] fns) abort on setup failure by design"
)]

use sace_adapter_hcl::{HclAdapter, LANGUAGE};
use sace_engine::commit::SymbolPlacement;
use sace_engine::{CommitEngine, CommitError, LanguageAdapter, MemoryStore, RouterAdapter, TxId};
use sace_model::{Diagnostic, Snapshot, SymbolVersion};
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

const VERSIONS: &str = "terraform {\n  required_version = \">= 1.5.0\"\n\n  required_providers {\n    aws = {\n      source  = \"hashicorp/aws\"\n      version = \"~> 5.0\"\n    }\n  }\n}\n\nprovider \"aws\" {\n  region = \"us-east-1\"\n}\n";
const VARIABLES: &str = "# Inputs of the root module.\nvariable \"project\" {\n  type        = string\n  description = \"Project slug.\"\n}\n\nvariable \"env\" {\n  type    = string\n  default = \"dev\"\n}\n\nvariable \"vpc_cidr\" {\n  type    = string\n  default = \"10.0.0.0/16\"\n}\n\nvariable \"instance_type\" {\n  type    = string\n  default = \"t3.micro\"\n\n  validation {\n    condition     = can(regex(\"^t3\\\\.\", var.instance_type))\n    error_message = \"Only t3 instances are allowed.\"\n  }\n}\n";
const MAIN: &str = "locals {\n  name_prefix = \"${var.project}-${var.env}\"\n  common_tags = {\n    Project = var.project\n    Env     = var.env\n  }\n}\n\ndata \"aws_ami\" \"ubuntu\" {\n  most_recent = true\n  owners      = [\"099720109477\"]\n}\n\n/* The network. */\nresource \"aws_vpc\" \"main\" {\n  cidr_block = var.vpc_cidr\n  tags       = local.common_tags\n}\n\nresource \"aws_instance\" \"web\" {\n  ami           = data.aws_ami.ubuntu.id\n  instance_type = var.instance_type\n  subnet_id     = module.net.subnet_id\n  user_data     = <<-EOT\n    #!/bin/bash\n    echo \"hello ${var.env}\" > /tmp/hi # } not a brace\n  EOT\n\n  tags = merge(local.common_tags, {\n    Name = \"${local.name_prefix}-web\"\n  })\n\n  lifecycle {\n    create_before_destroy = true\n  }\n}\n\nmodule \"net\" {\n  source = \"./modules/net\"\n  vpc_id = aws_vpc.main.id\n  name   = local.name_prefix\n}\n";
const OUTPUTS: &str = "output \"vpc_id\" {\n  value = aws_vpc.main.id\n}\n\noutput \"web_ip\" {\n  value       = aws_instance.web.private_ip\n  description = \"Private IP of the web host.\"\n}\n";

const TFVARS: &str =
    "project       = \"sace\"\nenv           = \"prod\"\ninstance_type = \"t3.small\"\n";

/// Child module: `variable`, `resource` and `output` blocks share ONE file.
const NET: &str = "variable \"vpc_id\" {\n  type = string\n}\n\nvariable \"name\" {\n  type = string\n}\n\nresource \"aws_subnet\" \"this\" {\n  vpc_id     = var.vpc_id\n  cidr_block = \"10.0.1.0/24\"\n\n  tags = {\n    Name = var.name\n  }\n}\n\noutput \"subnet_id\" {\n  value = aws_subnet.this.id\n}\n";

const FILES: [(&str, &str); 6] = [
    ("infra/versions.tf", VERSIONS),
    ("infra/variables.tf", VARIABLES),
    ("infra/main.tf", MAIN),
    ("infra/outputs.tf", OUTPUTS),
    ("infra/terraform.tfvars", TFVARS),
    ("infra/modules/net/main.tf", NET),
];

fn fixture_dir(name: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!("sace-hcl-e2e-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    for (path, text) in FILES {
        let full = base.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, text).unwrap();
    }
    // Terraform's provider / module cache is never part of the module under edit.
    let cache = base.join("infra/.terraform/modules/net");
    fs::create_dir_all(&cache).unwrap();
    fs::write(cache.join("main.tf"), "resource \"x\" \"y\" {}\n").unwrap();
    base
}

fn router() -> RouterAdapter {
    RouterAdapter::new()
        .with(LANGUAGE, Box::new(HclAdapter::new()))
        .with_extension("tf", LANGUAGE)
        .with_extension("tfvars", LANGUAGE)
}

struct Repo {
    dir: PathBuf,
    store: MemoryStore,
    engine: CommitEngine,
    adapter: Box<dyn LanguageAdapter>,
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Repo {
    fn new(name: &str) -> Self {
        Self::from_dir(fixture_dir(name))
    }

    fn from_dir(dir: PathBuf) -> Self {
        let adapter: Box<dyn LanguageAdapter> = Box::new(router());
        let snap = adapter.import_repo(dir.to_str().unwrap()).unwrap();
        let (store, _) = MemoryStore::init_with_root(snap, "main");
        Self {
            dir,
            store,
            engine: CommitEngine::new(8),
            adapter,
        }
    }

    fn head(&self) -> Snapshot {
        self.store.head_snapshot("main").unwrap().1
    }

    fn head_id(&self) -> String {
        format!("{:?}", self.store.head_snapshot("main").unwrap().0)
    }

    /// The live symbol of `path` whose body declares `header` (e.g. `variable "env"`).
    fn sym(&self, path: &str, header: &str) -> SymbolVersion {
        let head = self.head();
        let hits: Vec<SymbolVersion> = head
            .live_symbols()
            .map(|(_, sv)| sv)
            .filter(|sv| {
                head.containers
                    .get(&sv.container_id)
                    .is_some_and(|c| c.path_meta == path)
                    && sv.body.lines().any(|l| l.trim_start().starts_with(header))
            })
            .cloned()
            .collect();
        assert_eq!(hits.len(), 1, "want exactly one `{header}` in `{path}`");
        hits.into_iter().next().unwrap()
    }

    fn begin(&mut self, agent: &str) -> TxId {
        self.engine
            .begin_tx(&mut self.store, agent, "main")
            .unwrap()
    }

    fn put(&mut self, tx: TxId, sv: SymbolVersion) {
        self.engine
            .stage_write(&self.store, self.adapter.as_ref(), tx, sv, BTreeSet::new())
            .unwrap();
    }

    fn stage(&mut self, tx: TxId, path: &str, header: &str, from: &str, to: &str) {
        let mut sv = self.sym(path, header);
        assert!(
            sv.body.contains(from),
            "`{from}` not in {header}: {}",
            sv.body
        );
        sv.body = sv.body.replacen(from, to, 1);
        sv.rehash();
        self.put(tx, sv);
    }

    fn create(&mut self, tx: TxId, path: &str, id: &str, body: &str) {
        let parsed = self
            .adapter
            .parse_symbol_in_language(LANGUAGE, body)
            .unwrap();
        assert!(parsed.ok, "{body}: {:?}", parsed.syntax_error);
        let head = self.head();
        let ctr = head
            .containers
            .values()
            .find(|c| c.path_meta == path)
            .unwrap();
        let mut sv = head.symbols[&ctr.members[0]].clone();
        sv.symbol_id = id.into();
        sv.kind = parsed.kind.unwrap();
        sv.display_name = parsed.display_name.unwrap();
        sv.namespace = parsed.namespace.unwrap_or_default();
        sv.body = body.into();
        sv.refs.clear();
        sv.order_rank = u64::MAX / 2;
        sv.rehash();
        self.engine
            .stage_create_symbol_placed(
                &self.store,
                self.adapter.as_ref(),
                tx,
                sv,
                None,
                &SymbolPlacement::End,
            )
            .unwrap();
    }

    fn commit(&mut self, tx: TxId) -> Result<(), Vec<Diagnostic>> {
        match self
            .engine
            .commit(&mut self.store, self.adapter.as_ref(), tx)
        {
            Ok(_) => Ok(()),
            Err(CommitError::ValidationFailed(d)) => {
                let _ = self.engine.abort(&mut self.store, tx);
                Err(d)
            }
            Err(e) => panic!("unexpected commit error: {e}"),
        }
    }

    fn edit(
        &mut self,
        path: &str,
        header: &str,
        from: &str,
        to: &str,
    ) -> Result<(), Vec<Diagnostic>> {
        let tx = self.begin("agent");
        self.stage(tx, path, header, from, to);
        self.commit(tx)
    }

    /// Like [`Repo::edit`] but asserts the commit is rejected, HEAD did not move and at least one
    /// diagnostic satisfies `pred`.
    fn reject(
        &mut self,
        path: &str,
        header: &str,
        from: &str,
        to: &str,
        pred: impl Fn(&Diagnostic) -> bool,
    ) -> Vec<Diagnostic> {
        let before = self.head_id();
        let err = self
            .edit(path, header, from, to)
            .expect_err(&format!("`{from}` -> `{to}` in {header} must be rejected"));
        assert!(err.iter().any(pred), "{err:#?}");
        assert_eq!(
            self.head_id(),
            before,
            "a rejected commit must not move HEAD"
        );
        err
    }

    fn projected(&self, path: &str) -> String {
        let head = self.head();
        let cid = head
            .containers
            .values()
            .find(|c| c.path_meta == path)
            .unwrap()
            .container_id
            .clone();
        self.adapter.project_container(&head, &cid).unwrap().files[path].clone()
    }

    fn paths(&self) -> BTreeSet<String> {
        self.head()
            .containers
            .values()
            .map(|c| c.path_meta.clone())
            .collect()
    }
}

fn mentions(d: &Diagnostic, needle: &str) -> bool {
    d.message.contains(needle)
}

#[test]
fn imports_multi_file_module_and_exports_byte_for_byte() {
    let repo = Repo::new("roundtrip");
    let want: BTreeSet<String> = FILES.iter().map(|(p, _)| (*p).to_owned()).collect();
    assert_eq!(repo.paths(), want, ".terraform/ caches must be skipped");
    for (path, text) in FILES {
        assert_eq!(
            repo.projected(path),
            text,
            "{path} must round-trip byte for byte"
        );
    }
    // Every block kind of the issue became its own symbol.
    for (path, header) in [
        ("infra/versions.tf", "terraform {"),
        ("infra/versions.tf", "provider \"aws\""),
        ("infra/variables.tf", "variable \"instance_type\""),
        ("infra/main.tf", "locals {"),
        ("infra/main.tf", "data \"aws_ami\" \"ubuntu\""),
        ("infra/main.tf", "resource \"aws_instance\" \"web\""),
        ("infra/main.tf", "module \"net\""),
        ("infra/outputs.tf", "output \"web_ip\""),
        ("infra/modules/net/main.tf", "output \"subnet_id\""),
    ] {
        let sv = repo.sym(path, header);
        assert!(!sv.contract.surface.is_empty(), "{header} has no contract");
    }
}

#[test]
fn import_links_cross_file_references_within_a_module() {
    let repo = Repo::new("refs");
    let vpc = repo.sym("infra/main.tf", "resource \"aws_vpc\" \"main\"");
    let cidr = repo.sym("infra/variables.tf", "variable \"vpc_cidr\"");
    let web = repo.sym("infra/main.tf", "resource \"aws_instance\" \"web\"");
    let out = repo.sym("infra/outputs.tf", "output \"vpc_id\"");
    let ami = repo.sym("infra/main.tf", "data \"aws_ami\" \"ubuntu\"");
    let links =
        |from: &SymbolVersion, to: &SymbolVersion| from.refs.iter().any(|e| e.to == to.symbol_id);
    assert!(links(&vpc, &cidr), "var.vpc_cidr: {:?}", vpc.refs);
    assert!(links(&out, &vpc), "aws_vpc.main.id: {:?}", out.refs);
    assert!(links(&web, &ami), "data.aws_ami.ubuntu.id: {:?}", web.refs);
    // The child module's `var.vpc_id` binds to ITS variable, not the root output of that name.
    let child_var = repo.sym("infra/modules/net/main.tf", "variable \"vpc_id\"");
    let subnet = repo.sym(
        "infra/modules/net/main.tf",
        "resource \"aws_subnet\" \"this\"",
    );
    assert!(links(&subnet, &child_var), "{:?}", subnet.refs);
    assert!(
        !links(&subnet, &out),
        "module scopes must not leak: {:?}",
        subnet.refs
    );
}

#[test]
fn concurrent_agents_edit_variable_resource_and_output_of_one_file_without_conflict() {
    let mut repo = Repo::new("concurrent");
    let path = "infra/modules/net/main.tf";
    let t1 = repo.begin("agent-variable");
    let t2 = repo.begin("agent-resource");
    let t3 = repo.begin("agent-output");
    repo.stage(
        t1,
        path,
        "variable \"name\"",
        "  type = string\n",
        "  type    = string\n  default = \"net\"\n",
    );
    repo.stage(
        t2,
        path,
        "resource \"aws_subnet\" \"this\"",
        "10.0.1.0/24",
        "10.0.2.0/24",
    );
    repo.stage(
        t3,
        path,
        "output \"subnet_id\"",
        "  value = aws_subnet.this.id\n",
        "  value       = aws_subnet.this.id\n  description = \"Subnet id.\"\n",
    );
    repo.commit(t1).unwrap();
    repo.commit(t2).unwrap();
    repo.commit(t3).unwrap();
    let expected = NET
        .replacen(
            "variable \"name\" {\n  type = string\n",
            "variable \"name\" {\n  type    = string\n  default = \"net\"\n",
            1,
        )
        .replacen("10.0.1.0/24", "10.0.2.0/24", 1)
        .replacen(
            "  value = aws_subnet.this.id\n",
            "  value       = aws_subnet.this.id\n  description = \"Subnet id.\"\n",
            1,
        );
    assert_eq!(repo.projected(path), expected);
    // Untouched siblings are still byte-exact.
    assert_eq!(repo.projected("infra/main.tf"), MAIN);
}

#[test]
fn concurrent_agents_edit_two_resources_of_root_main_without_conflict() {
    let mut repo = Repo::new("concurrent-root");
    let t1 = repo.begin("agent-1");
    let t2 = repo.begin("agent-2");
    repo.stage(
        t1,
        "infra/main.tf",
        "resource \"aws_vpc\" \"main\"",
        "  tags       = local.common_tags\n",
        "  tags       = local.common_tags\n\n  enable_dns_hostnames = true\n",
    );
    repo.stage(
        t2,
        "infra/main.tf",
        "resource \"aws_instance\" \"web\"",
        "create_before_destroy = true",
        "create_before_destroy = false",
    );
    repo.commit(t1).unwrap();
    repo.commit(t2).unwrap();
    let expected = MAIN
        .replacen(
            "  tags       = local.common_tags\n",
            "  tags       = local.common_tags\n\n  enable_dns_hostnames = true\n",
            1,
        )
        .replacen(
            "create_before_destroy = true",
            "create_before_destroy = false",
            1,
        );
    assert_eq!(repo.projected("infra/main.tf"), expected);
}

#[test]
fn syntax_errors_are_rejected_until_fixed() {
    let mut repo = Repo::new("syntax");
    let vpc_header = "resource \"aws_vpc\" \"main\"";
    let vpc = repo.sym("infra/main.tf", vpc_header).symbol_id;
    for (from, to) in [
        // Unclosed block.
        (
            "  tags       = local.common_tags\n}",
            "  tags       = local.common_tags\n",
        ),
        // Unterminated string.
        ("cidr_block = var.vpc_cidr", "cidr_block = \"10.0.0.0/16"),
        // Missing attribute value.
        ("cidr_block = var.vpc_cidr", "cidr_block ="),
        // Unbalanced brackets.
        (
            "tags       = local.common_tags",
            "tags       = [local.common_tags",
        ),
        // Stray closing brace.
        ("cidr_block = var.vpc_cidr", "cidr_block = var.vpc_cidr }"),
    ] {
        repo.reject("infra/main.tf", vpc_header, from, to, |d| {
            d.symbol_id == vpc
        });
    }
    // Unterminated heredoc in another symbol.
    let web = repo
        .sym("infra/main.tf", "resource \"aws_instance\" \"web\"")
        .symbol_id;
    repo.reject(
        "infra/main.tf",
        "resource \"aws_instance\" \"web\"",
        "  EOT\n",
        "  EOF\n",
        |d| d.symbol_id == web,
    );
    // A valid edit of the same symbol lands afterwards.
    repo.edit(
        "infra/main.tf",
        vpc_header,
        "var.vpc_cidr",
        "\"10.1.0.0/16\"",
    )
    .unwrap();
    assert_eq!(
        repo.projected("infra/main.tf"),
        MAIN.replacen(
            "cidr_block = var.vpc_cidr",
            "cidr_block = \"10.1.0.0/16\"",
            1
        )
    );
}

#[test]
fn duplicate_block_addresses_are_rejected_across_files_of_a_module() {
    let mut repo = Repo::new("dupes");
    let before = repo.head_id();
    // Same resource address in another file of the SAME module.
    let tx = repo.begin("agent");
    repo.create(
        tx,
        "infra/outputs.tf",
        "sym_dup_vpc",
        "resource \"aws_vpc\" \"main\" {\n  cidr_block = \"10.9.0.0/16\"\n}\n",
    );
    let err = repo.commit(tx).unwrap_err();
    assert!(
        err.iter()
            .any(|d| d.symbol_id == "sym_dup_vpc" && mentions(d, "main")),
        "{err:#?}"
    );
    // Duplicate variable / output names.
    for (path, id, body, needle) in [
        (
            "infra/main.tf",
            "sym_dup_var",
            "variable \"env\" {\n  type = string\n}\n",
            "env",
        ),
        (
            "infra/main.tf",
            "sym_dup_out",
            "output \"web_ip\" {\n  value = 1\n}\n",
            "web_ip",
        ),
    ] {
        let tx = repo.begin("agent");
        repo.create(tx, path, id, body);
        let err = repo.commit(tx).unwrap_err();
        assert!(err.iter().any(|d| mentions(d, needle)), "{body}: {err:#?}");
    }
    assert_eq!(repo.head_id(), before);
    // Renaming an existing block onto a taken address is a duplicate too.
    repo.reject(
        "infra/main.tf",
        "resource \"aws_instance\" \"web\"",
        "resource \"aws_instance\" \"web\"",
        "resource \"aws_vpc\" \"main\"",
        |d| !d.message.is_empty(),
    );
    // The same names in a DIFFERENT module, or in a different block namespace, are fine.
    let tx = repo.begin("agent");
    repo.create(
        tx,
        "infra/modules/net/main.tf",
        "sym_child_env",
        "variable \"env\" {\n  type    = string\n  default = \"dev\"\n}\n",
    );
    repo.create(
        tx,
        "infra/variables.tf",
        "sym_root_var_vpc_id",
        "variable \"vpc_id\" {\n  type    = string\n  default = \"\"\n}\n",
    );
    repo.commit(tx).unwrap();
}

#[test]
fn undefined_var_and_local_references_are_rejected() {
    let mut repo = Repo::new("undefined");
    let vpc_header = "resource \"aws_vpc\" \"main\"";
    let vpc = repo.sym("infra/main.tf", vpc_header).symbol_id;
    // Typo in a variable name.
    repo.reject(
        "infra/main.tf",
        vpc_header,
        "var.vpc_cidr",
        "var.vpc_cidrr",
        |d| d.symbol_id == vpc && mentions(d, "vpc_cidrr"),
    );
    // Unknown local.
    repo.reject(
        "infra/main.tf",
        vpc_header,
        "local.common_tags",
        "local.no_such_tags",
        |d| d.symbol_id == vpc && mentions(d, "no_such_tags"),
    );
    // A variable that only exists in the CHILD module is not visible from the root.
    repo.reject(
        "infra/main.tf",
        vpc_header,
        "var.vpc_cidr",
        "var.name",
        |d| d.symbol_id == vpc && mentions(d, "name"),
    );
    // References inside string templates and heredocs are checked too.
    let web_header = "resource \"aws_instance\" \"web\"";
    let web = repo.sym("infra/main.tf", web_header).symbol_id;
    repo.reject(
        "infra/main.tf",
        web_header,
        "hello ${var.env}",
        "hello ${var.stage}",
        |d| d.symbol_id == web && mentions(d, "stage"),
    );
    repo.reject(
        "infra/main.tf",
        web_header,
        "${local.name_prefix}-web",
        "${local.prefix}-web",
        |d| d.symbol_id == web && mentions(d, "prefix"),
    );
    // Deleting a variable that is still referenced breaks its referrers.
    let tx = repo.begin("agent");
    let mut dead = repo.sym("infra/variables.tf", "variable \"vpc_cidr\"");
    dead.alive = false;
    dead.rehash();
    repo.put(tx, dead);
    let err = repo.commit(tx).unwrap_err();
    assert!(err.iter().any(|d| d.symbol_id == vpc), "{err:#?}");
    // A reference to a variable that DOES exist lands.
    repo.edit("infra/main.tf", vpc_header, "var.vpc_cidr", "var.env")
        .unwrap();
    // Adding the missing variable in the same tx as its first use lands too.
    let tx = repo.begin("agent");
    repo.stage(
        tx,
        "infra/main.tf",
        vpc_header,
        "var.env",
        "var.region_cidr",
    );
    repo.create(
        tx,
        "infra/variables.tf",
        "sym_region_cidr",
        "variable \"region_cidr\" {\n  type = string\n}\n",
    );
    repo.commit(tx).unwrap();
}

/// What the SGP `rename_symbol` tool stages: the definition via `rename_symbol_body(.., true)`
/// plus every referrer via `rename_symbol_body(.., false)`, in one transaction.
#[test]
fn rename_symbol_renames_a_variable_and_every_referrer_across_files() {
    let mut repo = Repo::new("rename");
    let def = repo.sym("infra/variables.tf", "variable \"vpc_cidr\"");
    let old_name = def.display_name.clone();
    assert!(old_name.contains("vpc_cidr"), "display name `{old_name}`");
    let new_name = old_name.replacen("vpc_cidr", "network_cidr", 1);

    // Renaming through the body alone leaves `var.vpc_cidr` dangling.
    repo.reject(
        "infra/variables.tf",
        "variable \"vpc_cidr\"",
        "variable \"vpc_cidr\"",
        "variable \"network_cidr\"",
        |d| !d.message.is_empty(),
    );

    let head = repo.head();
    let callers: Vec<SymbolVersion> = head
        .live_symbols()
        .map(|(_, sv)| sv)
        .filter(|sv| sv.symbol_id != def.symbol_id && sv.refs.iter().any(|e| e.to == def.symbol_id))
        .cloned()
        .collect();
    assert!(!callers.is_empty(), "aws_vpc.main references var.vpc_cidr");

    let tx = repo.begin("renamer");
    let (body, n) = repo
        .adapter
        .rename_symbol_body(&def.language, &def.body, &old_name, &new_name, true)
        .unwrap();
    assert!(n >= 1, "definition body: {body}");
    let mut renamed = def.renamed(&new_name);
    renamed.body = body;
    renamed.rehash();
    repo.put(tx, renamed);
    for caller in callers {
        let (body, n) = repo
            .adapter
            .rename_symbol_body(&caller.language, &caller.body, &old_name, &new_name, false)
            .unwrap();
        assert!(
            n >= 1,
            "caller `{}` not rewritten: {body}",
            caller.display_name
        );
        let mut next = caller.clone();
        next.body = body;
        next.rehash();
        repo.put(tx, next);
    }
    repo.commit(tx).unwrap();

    assert_eq!(
        repo.projected("infra/variables.tf"),
        VARIABLES.replacen("variable \"vpc_cidr\"", "variable \"network_cidr\"", 1)
    );
    assert_eq!(
        repo.projected("infra/main.tf"),
        MAIN.replacen("var.vpc_cidr", "var.network_cidr", 1)
    );
    let def = repo.sym("infra/variables.tf", "variable \"network_cidr\"");
    assert!(
        repo.sym("infra/main.tf", "resource \"aws_vpc\" \"main\"")
            .refs
            .iter()
            .any(|e| e.to == def.symbol_id)
    );
}

#[test]
fn rename_symbol_body_rewrites_only_real_references() {
    let repo = Repo::new("rename-body");
    let web = repo.sym("infra/main.tf", "resource \"aws_instance\" \"web\"");
    let env = repo.sym("infra/variables.tf", "variable \"env\"");
    let new_name = env.display_name.replacen("env", "stage", 1);
    let (body, n) = repo
        .adapter
        .rename_symbol_body(LANGUAGE, &web.body, &env.display_name, &new_name, false)
        .unwrap();
    assert_eq!(n, 1, "{body}");
    assert!(body.contains("${var.stage}"), "{body}");
    // `Env` tag keys and `env` substrings of other identifiers stay untouched.
    let locals = repo.sym("infra/main.tf", "locals {");
    let (body, _) = repo
        .adapter
        .rename_symbol_body(LANGUAGE, &locals.body, &env.display_name, &new_name, false)
        .unwrap();
    assert!(body.contains("Env     = var.stage"), "{body}");
    assert!(body.contains("${var.project}-${var.stage}"), "{body}");
}

/// Malformed, adversarial or pathological HCL must be rejected (or kept opaque), never panic, and
/// never move HEAD.
#[test]
fn hostile_malformed_hcl_never_panics_and_is_rejected() {
    let deep_open = "[".repeat(10_000);
    let deep_obj = format!(
        "locals {{\n  x = {}1{}\n}}\n",
        "{a = ".repeat(2_000),
        "}".repeat(2_000)
    );
    let long_label = format!("resource \"{}\" \"x\" {{}}\n", "a".repeat(100_000));
    let hostile: Vec<String> = vec![
        String::new(),
        "{".into(),
        "}}}}".into(),
        "resource".into(),
        "resource \"aws_vpc\"".into(),
        "resource \"aws_vpc\" \"main\" {".into(),
        "variable \"x\" { default = \"unterminated }\n".into(),
        "locals {\n  a = <<EOT\nno terminator\n".into(),
        "locals {\n  a = \"${var.x\"\n}\n".into(),
        "locals {\n  a = \"${\"\n}\n".into(),
        "/* never closed".into(),
        "resource \"a\" \"b\" { x = [1, 2 }\n".into(),
        "resource \"a\" \"b\" { x = (1 + }\n".into(),
        "resource \"a\" \"b\" { x = 1 ? : 2 }\n".into(),
        "resource \"a\" \"b\" { = 1 }\n".into(),
        "resource \"a\" \"b\" { x = 1 x = 2 }\n".into(),
        "resource \"a\" \"b\" \u{0} {}\n".into(),
        "resource \"a\u{202e}\" \"b\" {\n  x = \"\u{feff}\"\n".into(),
        "\u{feff}\u{0}\u{1}\u{7f}".into(),
        "resource \"a\" \"b\" { x = \"\\uD800\" ".into(),
        format!("locals {{\n  x = {deep_open}\n}}\n"),
        deep_obj,
        long_label,
    ];
    let adapter = router();
    for body in &hostile {
        let shown: String = body.chars().take(60).collect();
        // Parsing must return (not panic / overflow the stack) and flag it as not-ok or Err.
        if let Ok(parsed) = adapter.parse_symbol_in_language(LANGUAGE, body) {
            let ok_but_valid = parsed.ok && body.len() > 50_000; // the long label IS valid HCL
            assert!(
                !parsed.ok || ok_but_valid,
                "accepted hostile body `{shown}`"
            );
        }
    }
    // Through the engine: writing any hostile body into a real symbol is rejected.
    let mut repo = Repo::new("hostile");
    let header = "resource \"aws_vpc\" \"main\"";
    let before = repo.head_id();
    for body in hostile.iter().filter(|b| b.len() < 50_000) {
        let tx = repo.begin("attacker");
        let mut sv = repo.sym("infra/main.tf", header);
        sv.body.clone_from(body);
        sv.rehash();
        let staged =
            repo.engine
                .stage_write(&repo.store, repo.adapter.as_ref(), tx, sv, BTreeSet::new());
        if staged.is_err() {
            let _ = repo.engine.abort(&mut repo.store, tx);
            continue;
        }
        let shown: String = body.chars().take(60).collect();
        assert!(
            repo.commit(tx).is_err(),
            "hostile body `{shown}` was committed"
        );
    }
    assert_eq!(repo.head_id(), before);
    assert_eq!(repo.projected("infra/main.tf"), MAIN);
}

#[test]
fn hostile_files_on_disk_import_without_panicking_and_round_trip() {
    let dir = std::env::temp_dir().join(format!(
        "sace-hcl-e2e-hostile-import-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("bad")).unwrap();
    let files: [(&str, &str); 4] = [
        ("bad/unclosed.tf", "resource \"a\" \"b\" {\n  x = 1\n"),
        ("bad/heredoc.tf", "locals {\n  a = <<EOT\nnever ends\n"),
        ("bad/garbage.tfvars", "= = =\n}}}\n\"\n"),
        ("bad/crlf.tf", "variable \"x\" {\r\n  default = 1\r\n}\r\n"),
    ];
    for (p, t) in files {
        fs::write(dir.join(p), t).unwrap();
    }
    let adapter = router();
    // Either a clean error or an import whose every file round-trips byte for byte.
    if let Ok(snap) = adapter.import_repo(dir.to_str().unwrap()) {
        for ctr in snap.containers.values() {
            let projected = adapter.project_container(&snap, &ctr.container_id).unwrap();
            let want = files.iter().find(|(p, _)| *p == ctr.path_meta).unwrap().1;
            assert_eq!(projected.files[&ctr.path_meta], want, "{}", ctr.path_meta);
        }
    }
    let _ = fs::remove_dir_all(&dir);
}

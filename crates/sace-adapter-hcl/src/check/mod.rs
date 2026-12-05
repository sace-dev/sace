//! Fail-closed commit validation for Terraform / `OpenTofu` / HCL symbols (`validate_scoped`).
//!
//! [`validate`] checks only the HCL symbols of `to_check` (and, for reference checks, the other
//! members of the Terraform modules they live in), never the whole repository:
//!
//! * **Syntax** — a pure-stdlib HCL2 native-syntax scanner (strings, `${}` / `%{}` templates,
//!   heredocs, comments, bracket matching, attribute / block structure, attributes defined twice
//!   in one body). The first error of each symbol is reported at its exact body line.
//! * **Duplicate block addresses** across every `.tf` / `.tofu` file of the same module
//!   (directory): `resource.<type>.<name>`, `data.<type>.<name>`, `ephemeral.<type>.<name>`,
//!   `variable.<name>`, `output.<name>`, `module.<name>`, `local.<name>` and un-aliased /
//!   aliased `provider` configurations. Override files (`override.tf`, `*_override.tf`) merge
//!   into their module by design and are exempt.
//! * **Unresolved references** — `var.<name>`, `local.<name>`, `data.<type>.<name>`,
//!   `ephemeral.<type>.<name>`, `module.<name>` and `<type>.<name>` resource references that no
//!   block of the module declares. References recorded at import as `Unresolved` edges (see
//!   [`UNRESOLVED_PREFIX`]) are a tolerated baseline; every newly broken reference fails. Untouched
//!   module members are re-checked when they depend on a checked symbol or reference an address
//!   whose declaration the transaction deleted.
//! * **Optional `terraform validate` / `tofu validate`** behind the opt-in [`VALIDATE_ENV`] flag.
//!   It never fails a commit because the tool is not installed unless explicitly `require`d.

mod analyze;
mod hook;
mod lex;
mod parse;
mod validate;

#[cfg(test)]
mod tests;

pub use analyze::{Def, Ref, RefSite, definitions, references};
pub use hook::ValidateHook;
pub use lex::{Lexed, SyntaxError, Tok, TokKind, lex};
pub use parse::{Attr, Block, Parsed, parse};
pub use validate::{DefSite, baseline, members, unresolved_in_module, validate, validate_with};

/// Prefix of the `Unresolved` baseline edge (`hcl-unresolved:var.region`) an importer records for
/// a reference no block of its module declares. Such a reference is accepted while the symbol keeps
/// it; an analyzer must only re-emit the edge when it was already present (import semantics
/// otherwise), so a newly broken reference always fails validation.
pub const UNRESOLVED_PREFIX: &str = "hcl-unresolved:";

/// Opt-in flag for the `terraform validate` / `tofu validate` hook: unset, `0`, `off`, `false`
/// or `no` disable it (default); `1`, `on`, `true`, `yes` or `auto` run the first of `tofu` /
/// `terraform` found on `PATH` (skipped when neither is installed); `require` does the same but
/// fails the commit when no tool can run; any other value names the binary (`require:<bin>` makes
/// it mandatory).
pub const VALIDATE_ENV: &str = "SACE_HCL_VALIDATE";

/// Timeout (milliseconds) of each hook command (`init`, then `validate`).
pub const VALIDATE_TIMEOUT_ENV: &str = "SACE_HCL_VALIDATE_TIMEOUT_MS";

/// Default [`VALIDATE_TIMEOUT_ENV`].
pub const DEFAULT_VALIDATE_TIMEOUT_MS: u64 = 120_000;

/// Deepest bracket / block / template nesting accepted (hostile-input bound).
pub const MAX_NESTING: usize = 256;

/// Roots that are never resource references (`<type>.<name>`).
const NON_RESOURCE_ROOTS: &[&str] = &[
    "var",
    "local",
    "data",
    "module",
    "ephemeral",
    "resource",
    "self",
    "count",
    "each",
    "path",
    "terraform",
    "provider",
    "output",
    "run",
];

/// Attributes whose values name resource attributes / provider configurations, not references.
const NON_REF_ATTRS: &[&str] = &["ignore_changes", "provider", "providers"];

/// Top-level blocks whose bodies name addresses that no longer (or not yet) exist.
const NON_REF_BLOCKS: &[&str] = &["moved", "removed"];

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn has_ext(path: &str, exts: &[&str]) -> bool {
    let f = file_name(path).to_ascii_lowercase();
    exts.iter()
        .any(|ext| f.len() > ext.len() && f.ends_with(ext))
}

/// Whether `path` is an HCL file this module validates (`.tf`, `.tofu`, `.tfvars`, `.hcl`;
/// JSON variants are not HCL native syntax).
pub fn is_hcl_path(path: &str) -> bool {
    has_ext(path, &[".tf", ".tofu", ".tfvars", ".hcl"])
}

/// Whether `path` is a Terraform / `OpenTofu` module configuration file (`.tf`, `.tofu`).
pub fn is_module_path(path: &str) -> bool {
    has_ext(path, &[".tf", ".tofu"])
}

/// Whether `path` is an override file (`override.tf`, `*_override.tf`, `.tofu` alike), whose
/// blocks merge into their module instead of declaring new addresses.
pub fn is_override_path(path: &str) -> bool {
    let f = file_name(path).to_ascii_lowercase();
    f.strip_suffix(".tf")
        .or_else(|| f.strip_suffix(".tofu"))
        .is_some_and(|stem| stem == "override" || stem.ends_with("_override"))
}

/// The module (directory) of `path`: everything before the last `/` (`""` at the root).
pub fn module_dir(path: &str) -> &str {
    path.rfind('/').map_or("", |i| &path[..i])
}

/// 1-based line of byte offset `at` in `src`.
pub fn line_of(src: &str, at: usize) -> u32 {
    let nl = src
        .as_bytes()
        .iter()
        .take(at)
        .filter(|b| **b == b'\n')
        .count();
    u32::try_from(nl).unwrap_or(u32::MAX - 1).saturating_add(1)
}

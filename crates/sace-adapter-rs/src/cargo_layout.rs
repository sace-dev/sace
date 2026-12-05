//! Rust and Cargo conventions shared by dependency projection and test impact analysis.

/// Cargo's library root when the manifest does not specify a path.
pub const DEFAULT_CARGO_LIB_PATH: &str = "src/lib.rs";

/// Conventional entry points to materialize when Cargo must infer a package's targets.
pub const CARGO_PACKAGE_ENTRY_POINTS: [&str; 3] =
    [DEFAULT_CARGO_LIB_PATH, "src/main.rs", "build.rs"];

/// Conservatively recognizes bodies that may define procedural macros for impact analysis.
pub fn is_proc_macro_body(body: &str) -> bool {
    body.contains("#[proc_macro")
}

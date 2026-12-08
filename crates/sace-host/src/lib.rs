//! # `sace-host` — host OS and toolchain portability
//!
//! The process and filesystem details every SACE component that starts an external tool needs,
//! in ONE place (#221), so adapters, `sace-sgp` and `sace-server` stop re-implementing them
//! without the fixes:
//!
//! - [`plain_path`] / [`canonical_plain`] / [`path_to_uri`]: no verbatim `\\?\` path is ever
//!   handed to a child process (`cmd.exe`, which runs every `.cmd` shim, silently falls back to
//!   `C:\Windows` for one), and RFC 8089 `file:` URIs handle drive letters, verbatim prefixes,
//!   and UNC paths consistently.
//! - [`link_any`]: a symlink, or on Windows without symlink privilege (os error 1314) an NTFS
//!   junction for a directory and a copy for a file.
//! - [`resolve_program`]: a project's own `node_modules/.bin` / `.venv` tools first, then
//!   `PATH`, through `PATHEXT` on Windows (`npm`, `tsc`, `pyright` are `.cmd` shims there).
//! - [`spawn_bounded`]: a non-interactive child with a deadline whose whole process tree is
//!   killed on expiry (POSIX `kill -s KILL -- -<pgid>`, Windows `taskkill /T /F`).
//! - [`command`]: the single sanctioned `std::process::Command` constructor; `Command::new` is a
//!   `disallowed-methods` entry everywhere else (#135, #237).
//! - [`WorkspaceDiscovery`]: the ONE workspace walk every adapter shares (#245, #235): Git's
//!   view of the work tree (`ls-files` / `check-ignore`) or a root-`.gitignore` walk, with
//!   symlink, nested-repository, non-UTF-8 and case-alias handling reported, never silent.
//! - [`pid_liveness`]: whether a PID is running (`/proc`, `ps -p`, `tasklist`), with an explicit
//!   `Unknown` so destructive callers fail safe.
//! - [`cut_children`] / [`place_children`]: the ONE structural child-placement scheme the Rust,
//!   TypeScript and Python adapters share (a parent body holds only its own text; each child's
//!   slot lives in its `order_rank`, relative to the parent's own members), replacing the three
//!   per-adapter marker-comment protocols.
//! - [`ScratchDir`]: the ONE cross-platform RAII scratch directory (PID + atomic counter +
//!   Unix `0o700` + short per-user Windows temp root).
//!
//! Std-only and `unsafe`-free. Unlike `sace-engine`, this crate exists to touch the host: it is
//! never a dependency of `sace-model` or `sace-engine`.

pub use path::validate_lexical_path;
pub use program::{python_command, resolve_python};

mod discovery;
mod disk;
mod link;
mod member_slots;
mod parallel;
mod path;
mod process;
mod program;
mod scratch;
mod source_aliases;
mod source_encoding;
mod spawn;
pub mod sync_memory;

pub use discovery::{
    DEFAULT_GIT_TIMEOUT, FilesystemEntry, FilesystemInventory, FilesystemKind, GitListing,
    IgnoreMatch, InventoryFile, InventoryOpenError, Listing, Loaded, PathExplanation,
    PathResolution, Rejection, RootGitignore, SnapshotPath, WorkspaceDiscovery, explain_path,
    git_check_ignore, git_ls_files, is_structural_directory, read_sace_ignore,
    resolve_filesystem_path, resolve_snapshot_path, sace_ignored_paths,
    sace_ignored_paths_with_rules, structural_directory, under_skipped_dir, workspace_path_exists,
};
pub use disk::{available_disk_bytes, parse_df_pk_available_bytes};
pub use link::{junction, link_any};
pub use member_slots::{
    Cut, MemberLayout, SLOT_RANK_FLAG, cut_children, is_slot_rank, place_children, slot_separator,
};
pub use parallel::{
    parallel_map, parallel_map_with_stack, parallel_try_map, parallel_try_map_with_limit,
    parallel_try_map_with_stack, worker_count,
};
pub use path::{
    canonical_plain, home_dir, home_dir_from, path_text_to_uri, path_to_uri, plain_path,
    strip_verbatim_drive,
};
pub use process::{PidLiveness, pid_alive, pid_liveness};
pub use program::{ProjectBins, command, find_program, program_command, resolve_program};
pub use scratch::ScratchDir;
pub use source_aliases::{
    PinnedSourceLookup, SourceAliases, pinned_source_path_exists, source_aliases,
    with_pinned_source_paths, with_source_aliases,
};
pub use source_encoding::{
    SOURCE_ENCODINGS_MAX_BYTES, SOURCE_ENCODINGS_PATH, SourceDecodeError, SourceEncodeError,
    SourceEncoding, SourceEncodings,
};
pub use spawn::{
    BoundedExit, kill_group_args, kill_tree, spawn_bounded, spawn_in_group,
    spawn_in_group_with_stdin, timeout_from_env, timeout_from_value, wait_bounded,
};

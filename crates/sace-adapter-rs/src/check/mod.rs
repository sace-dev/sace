//! `validate_scoped`: fast `syn` checks, then a real type check of the crate with the overlay
//! projected in. Every error is mapped back to `symbol_id:line` via the `SymbolMap`; anything
//! unexpected fails closed with a diagnostic.
//!
//! Engines (`SACE_RS_ENGINE`, or a per-request `engine` param):
//! - `auto` (default) / `rustc`: direct `rustc` replay of the flags captured from Cargo
//!   (`rustc_direct.rs`), re-captured through `cargo check` whenever the dependency fingerprint
//!   moves. `StaticSound`, borrowck included.
//! - `cargo`: plain `cargo check --message-format=json` (the differential oracle).
//! - `ra`: warm `rust-analyzer` (`ra_daemon.rs`). Fast incremental *type checking* only (no
//!   borrowck / const-eval / rustc-only lints): reported as `TypecheckOnly`. Every daemon fault,
//!   untrusted diagnostic or not-ready state escalates to direct `rustc`.
//! - `hybrid`: warm RA first (fast rejects), then direct `rustc` certifies every RA-clean edit, so
//!   rustc-only errors (borrowck `E0382`, …) can never slip through. `StaticSound`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
pub(crate) use validate::{BaselineScope, ValidateHints, validate_scoped_with_baseline};

mod cargo_env;
mod engines;
mod manifest;
mod mirror;
mod snapshot_mirror;
mod state;
mod validate;

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use cargo_env::cargo_bin;
pub(crate) use cargo_env::{CARGO_ENV_SCRUB, background_command, metadata, pick_root};
pub(crate) use manifest::line_u32;
pub(crate) use mirror::compiler_path;
pub(crate) use state::{CheckState, Engine, MetaCache, Validation};
use std::fs;

pub(crate) const ADAPTER_SYM: &str = "__adapter__";
pub(crate) const CRATE_SYM: &str = "__crate__";

/// The one place this sidecar reads a clock: timeouts and reported latencies only (never
/// snapshot, hash or verdict state).
#[expect(
    clippy::disallowed_methods,
    reason = "sidecar timeouts and latency reporting; no deterministic engine state"
)]
pub(crate) fn monotonic_now() -> Instant {
    Instant::now()
}

#[expect(
    clippy::disallowed_methods,
    reason = "mtime bump that forces cargo to re-run rustc for a capture"
)]
fn wall_now() -> SystemTime {
    SystemTime::now()
}

fn epoch_nanos(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}

/// Set `path`'s mtime (write handle first; a read-only mirror file still has an owner handle).
fn set_mtime(path: &Path, time: SystemTime) -> bool {
    fs::File::options()
        .write(true)
        .open(path)
        .or_else(|_| fs::File::open(path))
        .and_then(|file| file.set_modified(time))
        .is_ok()
}

/// Make the changed (rewritten or touched) mirror file `path` look changed to cargo (#284,
/// #296): its mtime must end strictly past its `previous` mtime and the `watermark` of its
/// mirror ([`CheckState::mirror_mtime_floor`]). A filesystem with 1-2 s mtime granularity, a
/// same-second rewrite or a clock step can leave it at or before either, and cargo would then
/// replay a stale verdict for new content: it is then bumped to the next whole second past the
/// later of the two. Unchanged files are never passed.
fn advance_mtime_past(path: &Path, previous: Option<SystemTime>, watermark: SystemTime) {
    let Ok(current) = fs::metadata(path).and_then(|meta| meta.modified()) else {
        return;
    };
    let floor = previous.map_or(watermark, |previous| previous.max(watermark));
    if current > floor {
        return;
    }
    let seconds = floor.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    set_mtime(
        path,
        UNIX_EPOCH + Duration::from_secs(seconds.saturating_add(1)),
    );
}

/// Where the mtime watermark of `mirror` persists across adapter restarts (#296): a sibling
/// `<mirror>.sace-mtime` file in the mirror's own scratch parent, outside every Cargo workspace.
fn mirror_watermark_path(mirror: &Path) -> PathBuf {
    let mut name = mirror
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_default();
    name.push(".sace-mtime");
    mirror.with_file_name(name)
}

/// The build-completion watermark persisted in `file` (nanoseconds since the Unix epoch);
/// `None` when it is missing or unreadable.
fn read_watermark(file: &Path) -> Option<SystemTime> {
    let nanos = fs::read_to_string(file).ok()?.trim().parse::<u64>().ok()?;
    Some(UNIX_EPOCH + Duration::from_nanos(nanos))
}

/// Persist `at` as the watermark in `file`, raising (never lowering) a newer one already there.
/// Best effort, like the last-mirror marker.
fn write_watermark(file: &Path, at: SystemTime) {
    let at = read_watermark(file).map_or(at, |persisted| persisted.max(at));
    let _ = fs::write(file, epoch_nanos(at).to_string());
}

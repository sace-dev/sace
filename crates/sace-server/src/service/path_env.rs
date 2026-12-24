//! The `PATH` a `sace service` server (and every test or validator it spawns) runs with.
//!
//! launchd and systemd user units start with a minimal `PATH` (`/usr/bin:/bin:/usr/sbin:/sbin`
//! on macOS), so a service-managed server could not find `cargo`, `rustc`, `z3`, `kotlinc` or
//! anything under `~/.cargo/bin`, `~/.sace/bin`, `/usr/local/bin` or `/opt/homebrew/bin`.
//! Install time records the installing shell's `PATH` and appends the standard user and system
//! directories it lacks, so nothing on either list is ever dropped. Windows services do not use
//! this module: its `:` separator and `/`-rooted directories are Unix-only.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// System directories every service `PATH` keeps, in lookup order.
const SYSTEM_DIRS: [&str; 7] = [
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/usr/local/sbin",
    "/usr/bin",
    "/bin",
    "/usr/sbin",
    "/sbin",
];

/// The service `PATH`: the installing shell's `current` entries first (their order kept), then
/// `sace/bin`, `home/.sace/bin`, `home/.cargo/bin` and [`SYSTEM_DIRS`] when missing. Relative,
/// empty, duplicate and non-UTF-8 or control-character entries are dropped, since a service
/// has no meaningful working directory and the unit files cannot carry them safely.
pub(super) fn service_path(current: Option<&OsStr>, home: &Path, sace: &Path) -> String {
    let mut entries: Vec<String> = Vec::new();
    let mut push = |dir: PathBuf| {
        let Some(text) = dir.to_str() else {
            return;
        };
        if dir.is_absolute()
            && !text.contains(':')
            && !text.chars().any(char::is_control)
            && !entries.iter().any(|seen| seen == text)
        {
            entries.push(text.to_owned());
        }
    };
    for dir in current.into_iter().flat_map(std::env::split_paths) {
        push(dir);
    }
    push(sace.join("bin"));
    push(home.join(".sace/bin"));
    push(home.join(".cargo/bin"));
    for dir in SYSTEM_DIRS {
        push(PathBuf::from(dir));
    }
    entries.join(":")
}

#[cfg(all(test, unix))]
mod tests {
    use super::service_path;
    use std::ffi::OsStr;
    use std::path::Path;

    #[test]
    fn keeps_the_shell_path_first_and_appends_missing_standard_dirs() {
        let path = service_path(
            Some(OsStr::new("/opt/z3/bin:/usr/bin:relative::/opt/z3/bin")),
            Path::new("/home/u"),
            Path::new("/home/u/.sace"),
        );
        assert_eq!(
            path,
            "/opt/z3/bin:/usr/bin:/home/u/.sace/bin:/home/u/.cargo/bin:/opt/homebrew/bin:\
             /usr/local/bin:/usr/local/sbin:/bin:/usr/sbin:/sbin"
        );
    }

    #[test]
    fn an_empty_or_narrow_shell_path_still_gets_every_standard_dir() {
        let path = service_path(None, Path::new("/Users/u"), Path::new("/custom/sace"));
        for dir in [
            "/custom/sace/bin",
            "/Users/u/.sace/bin",
            "/Users/u/.cargo/bin",
            "/usr/local/bin",
            "/usr/bin",
            "/bin",
        ] {
            assert!(path.split(':').any(|entry| entry == dir), "{dir} in {path}");
        }
    }

    #[test]
    fn drops_entries_unit_files_cannot_carry() {
        let path = service_path(
            Some(OsStr::new("/ok/bin:/bad\nline")),
            Path::new("/h"),
            Path::new("/h/.sace"),
        );
        assert!(path.starts_with("/ok/bin:"));
        assert!(!path.contains('\n'));
    }
}

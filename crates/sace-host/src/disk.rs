//! Cross-platform available disk space helper (unsafe-free, std-only).

use std::path::Path;
#[cfg(unix)]
use std::process::Stdio;

/// Return free bytes available to the current user on the filesystem containing `path`.
///
/// Walks up to the nearest existing ancestor directory when `path` does not yet exist, mapping
/// an empty relative parent (`""`) to `"."`. Returns `None` on platforms or environments where
/// probing fails so callers can fall back cleanly to a safe default byte budget.
#[must_use]
pub fn available_disk_bytes(path: &Path) -> Option<u64> {
    let mut cur = Some(path);
    let dir = loop {
        let candidate = cur?;
        let effective = if candidate.as_os_str().is_empty() {
            Path::new(".")
        } else {
            candidate
        };
        if effective.is_dir() {
            break effective;
        }
        if candidate.as_os_str().is_empty() {
            return None;
        }
        cur = candidate.parent();
    };
    #[cfg(unix)]
    {
        let output = crate::command("df")
            .arg("-Pk")
            .arg("--")
            .arg(dir)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        parse_df_pk_available_bytes(&String::from_utf8_lossy(&output.stdout))
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        None
    }
}

/// Parse POSIX `df -Pk` output into available bytes (4th column of the data row, 1024-byte blocks).
///
/// Scans from the trailing columns for `<1024-blocks> <Used> <Available> <Capacity%>` followed
/// by a mount point so filesystem names containing `%` tokens never confuse the parser.
#[must_use]
pub fn parse_df_pk_available_bytes(stdout: &str) -> Option<u64> {
    let mut lines = stdout.lines().filter(|line| !line.trim().is_empty());
    let _header = lines.next()?;
    let mut tokens = Vec::new();
    for line in lines {
        tokens.extend(line.split_whitespace());
    }
    if tokens.len() < 6 {
        return None;
    }
    let last_start = tokens.len() - 5;
    for idx in (1..=last_start).rev() {
        let is_capacity = tokens[idx + 3]
            .strip_suffix('%')
            .is_some_and(|digits| !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()));
        if !is_capacity {
            continue;
        }
        if tokens[idx].parse::<u64>().is_ok()
            && tokens[idx + 1].parse::<u64>().is_ok()
            && let Ok(avail_kib) = tokens[idx + 2].parse::<u64>()
        {
            return avail_kib.checked_mul(1024);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{available_disk_bytes, parse_df_pk_available_bytes};
    use std::path::Path;

    #[test]
    fn parses_standard_wrapped_and_percent_filesystem_posix_df_pk_output() {
        let std_out = "\
Filesystem     1024-blocks      Used Available Capacity Mounted on
/dev/nvme0n1p1   100000000  25000000  70000000      27% /
";
        assert_eq!(
            parse_df_pk_available_bytes(std_out),
            Some(70_000_000 * 1024)
        );

        let wrapped = "\
Filesystem 1024-blocks Used Available Capacity Mounted on
/dev/mapper/very-long-volume-group-root
  50000000 10000000 38000000 21% /mnt/my drive
";
        assert_eq!(
            parse_df_pk_available_bytes(wrapped),
            Some(38_000_000 * 1024)
        );

        let percent_fs = "\
Filesystem 1024-blocks Used Available Capacity Mounted on
//nas/pool 50% share 100000000 25000000 70000000 27% /mnt/share 99% full
";
        assert_eq!(
            parse_df_pk_available_bytes(percent_fs),
            Some(70_000_000 * 1024)
        );

        let tricky_fs = "\
Filesystem 1024-blocks Used Available Capacity Mounted on
10 20 30 50% 100000000 25000000 70000000 27% /mnt
";
        assert_eq!(
            parse_df_pk_available_bytes(tricky_fs),
            Some(70_000_000 * 1024)
        );
        assert_eq!(parse_df_pk_available_bytes(""), None);
    }

    #[cfg(unix)]
    #[test]
    fn probes_temp_bare_relative_and_leading_dash_paths_on_unix() {
        let free = available_disk_bytes(&std::env::temp_dir().join("nonexistent-child-dir"));
        assert!(free.is_some_and(|bytes| bytes > 0), "got {free:?}");
        assert!(available_disk_bytes(Path::new("/")).is_some());
        assert!(
            available_disk_bytes(Path::new("repo.sace.db")).is_some_and(|bytes| bytes > 0),
            "bare relative path should fall back to `.`"
        );
        assert!(
            available_disk_bytes(Path::new("-i/repo.sace.db")).is_some_and(|bytes| bytes > 0),
            "leading-dash path must not inject df options"
        );
    }
}

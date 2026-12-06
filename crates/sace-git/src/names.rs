//! Validated Git names (#234): the only forms in which a remote, a ref name or a revision reaches
//! `git` plumbing in this crate.
//!
//! Every value is checked once, where it enters the crate (an SGP / REST argument, a
//! `[bridges.git]` setting, `PullOptions::from`), and the plumbing helpers take the newtype, so a
//! raw caller string can never be read by `git` as an option (`--all`, `-q`, `--git-dir=...`,
//! `--upload-pack=...`). Revisions are additionally passed after `--end-of-options`.

use crate::GitBridgeError;
use std::fmt;

/// Upper bound on any name: far beyond a real ref or revision, small enough for an argv.
const MAX_LEN: usize = 1024;

/// Whether `name` is a plain Git remote / branch / ref name (#223): non-empty ASCII letters,
/// digits, `.`, `_`, `/` and `-`, never starting with `-`. Such a name can never be read by `git`
/// as an option (`--upload-pack=...`), a URL (`ext::...`, `host:path`) or a revision expression
/// (`main^{tree}`, `@{-1}`).
#[must_use]
pub fn is_plain_git_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_LEN
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._/-".contains(&b))
}

/// A configured Git remote name ([`is_plain_git_name`]): never a URL, a path or an option.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitRemote(String);

/// A plain branch / ref name ([`is_plain_git_name`], no `..`, no `.lock` suffix): never an
/// option, a refspec or a revision expression.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitRefName(String);

/// A revision (a SHA, a ref, `HEAD~2`, `v1.0`): non-empty, at most 1 KiB, no whitespace or
/// control characters, and never starting with `-`, so it can never be parsed as an option.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GitRev(String);

impl GitRemote {
    /// # Errors
    ///
    /// [`GitBridgeError::Invalid`] unless `name` is a plain Git name.
    pub fn new(name: &str) -> Result<Self, GitBridgeError> {
        if is_plain_git_name(name) {
            Ok(Self(name.to_owned()))
        } else {
            Err(GitBridgeError::Invalid(format!(
                "invalid Git remote `{}`",
                shown(name)
            )))
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl GitRefName {
    /// # Errors
    ///
    /// [`GitBridgeError::Invalid`] unless `name` is a plain Git name without `..`, `//` or a
    /// trailing `/`, `.` or `.lock`.
    pub fn new(name: &str) -> Result<Self, GitBridgeError> {
        if is_plain_git_name(name)
            && !name.contains("..")
            && !name.contains("//")
            && !name.ends_with('/')
            && !name.ends_with('.')
            && !name.to_ascii_lowercase().ends_with(".lock")
        {
            Ok(Self(name.to_owned()))
        } else {
            Err(GitBridgeError::Invalid(format!(
                "invalid Git ref name `{}`",
                shown(name)
            )))
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl GitRev {
    /// # Errors
    ///
    /// [`GitBridgeError::Invalid`] for an empty, over-long or option-like (`-x`) revision, or one
    /// holding whitespace or a control character.
    pub fn new(rev: &str) -> Result<Self, GitBridgeError> {
        if rev.is_empty()
            || rev.len() > MAX_LEN
            || rev.starts_with('-')
            || rev.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            Err(GitBridgeError::Invalid(format!(
                "invalid Git revision `{}`",
                shown(rev)
            )))
        } else {
            Ok(Self(rev.to_owned()))
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<GitRefName> for GitRev {
    fn from(name: GitRefName) -> Self {
        Self(name.0)
    }
}

impl fmt::Display for GitRemote {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for GitRefName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Display for GitRev {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// `value` for an error message: control characters escaped, at most 80 characters.
fn shown(value: &str) -> String {
    value
        .chars()
        .take(80)
        .flat_map(char::escape_debug)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{GitRefName, GitRemote, GitRev, is_plain_git_name};

    #[test]
    fn option_like_values_are_never_valid_names_or_revisions() {
        for hostile in [
            "--all",
            "-q",
            "--git-dir=/etc",
            "--upload-pack=touch /tmp/x",
            "-",
            "",
        ] {
            assert!(GitRev::new(hostile).is_err(), "{hostile}");
            assert!(GitRemote::new(hostile).is_err(), "{hostile}");
            assert!(GitRefName::new(hostile).is_err(), "{hostile}");
        }
        assert!(GitRev::new("main two").is_err());
        assert!(GitRev::new("main\0").is_err());
        assert!(GitRev::new("main\n--all").is_err());
        assert!(GitRev::new(&"a".repeat(2000)).is_err());
    }

    #[test]
    fn ordinary_names_and_revisions_are_accepted() {
        for rev in [
            "HEAD",
            "HEAD~2",
            "v1.0^{commit}",
            "origin/main",
            "0123abc",
            "a-b",
        ] {
            assert_eq!(GitRev::new(rev).unwrap().as_str(), rev);
        }
        assert!(GitRemote::new("upstream").is_ok());
        assert!(GitRefName::new("feature/x-1").is_ok());
        for bad in [
            "a..b",
            "a//b",
            "a/",
            "a.",
            "a.lock",
            "main^{tree}",
            "ext::sh",
        ] {
            assert!(GitRefName::new(bad).is_err(), "{bad}");
        }
        assert!(!is_plain_git_name("host:path"));
    }
}

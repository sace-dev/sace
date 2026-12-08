//! Preflight sliced Git source without allocating a filtered checkout.

use super::SliceIndex;
use crate::GitBridgeError;
use std::collections::BTreeSet;
use std::io::Read as _;
use std::path::Path;
use std::process::Stdio;

const CRLF_EXPANSION: u64 = 2;
const TRANSCODING_EXPANSION: u64 = 8;
const ENCODING_OVERHEAD_BYTES: u64 = 4;

impl SliceIndex {
    pub(crate) fn import_source_len(&self, rel: &str) -> Result<Option<u64>, GitBridgeError> {
        if rel
            .split('/')
            .any(|part| part.eq_ignore_ascii_case(".hg") || part.eq_ignore_ascii_case(".svn"))
        {
            return Ok(None);
        }
        let path = self.git_path(rel)?;
        let Some(entry) = self
            .entry(&path)?
            .filter(|entry| matches!(entry.mode.as_str(), "100644" | "100755"))
        else {
            return Ok(None);
        };
        let (custom_filter, transcoded) = self.checkout_conversion(&path)?;
        if custom_filter || transcoded {
            // Checkout filters can make opaque Git bytes into analyzable text. Treat the source
            // as an analysis candidate and only run its configured filter in the admitted batch.
            let bytes = self.raw_source_size(rel, &entry.oid)?;
            let estimate = if transcoded {
                bytes
                    .saturating_mul(TRANSCODING_EXPANSION)
                    .saturating_add(ENCODING_OVERHEAD_BYTES)
            } else {
                bytes.saturating_mul(CRLF_EXPANSION)
            };
            return Ok(Some(estimate));
        }

        let encoding = self.source_encodings()?.for_path(rel);
        let mut command = self.command();
        command
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .args(["cat-file", "blob", &entry.oid])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = sace_host::spawn_in_group(&mut command)?;
        let length = child
            .stdout
            .take()
            .ok_or_else(|| GitBridgeError::Io("Git source pipe is missing".into()))
            .and_then(|mut stdout| {
                let length = encoding.text_source_len(&mut stdout)?;
                if length.is_none() {
                    // Preserve read failures from Git even if the first chunk is opaque.
                    std::io::copy(&mut stdout, &mut std::io::sink())?;
                }
                Ok(length)
            });
        if length.is_err() {
            sace_host::kill_tree(&mut child);
        }
        let status = child.wait()?;
        let length = length?;
        if !status.success() {
            return Err(GitBridgeError::Git(format!(
                "cannot inspect Git source {rel} ({status})"
            )));
        }
        Ok(length.map(|bytes| bytes.saturating_mul(CRLF_EXPANSION)))
    }

    fn raw_source_size(&self, rel: &str, oid: &str) -> Result<u64, GitBridgeError> {
        let size = self.oid(&["--no-replace-objects", "cat-file", "-s", oid], None)?;
        size.parse().map_err(|error| {
            GitBridgeError::Git(format!("invalid Git blob size for {rel}: {error}"))
        })
    }

    fn checkout_conversion(&self, path: &str) -> Result<(bool, bool), GitBridgeError> {
        self.load_metadata(path, ".gitattributes")?;
        let attributes = self.run(
            &[
                "check-attr",
                "-z",
                "filter",
                "working-tree-encoding",
                "--",
                path,
            ],
            None,
        )?;
        let mut fields = attributes.split(|&byte| byte == 0);
        let (
            Some(_),
            Some(b"filter"),
            Some(filter),
            Some(_),
            Some(b"working-tree-encoding"),
            Some(encoding),
        ) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        )
        else {
            return Err(GitBridgeError::Git(format!(
                "invalid checkout attributes for {path}"
            )));
        };
        let active = |value: &[u8]| !matches!(value, b"unspecified" | b"unset");
        Ok((active(filter), active(encoding)))
    }

    /// Charge actual checkout bytes across an admitted batch before loading any sources for
    /// analysis. A custom Git filter still controls its own child-process allocation.
    pub(super) fn write_checkout_import(
        &self,
        path: &str,
        destination: &Path,
        budget_bytes: &mut u64,
    ) -> Result<(), GitBridgeError> {
        self.load_metadata(path, ".gitattributes")?;
        let mut output = std::fs::File::create(destination)?;
        let mut command = self.command();
        command
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .args(["cat-file", "--filters", &format!("{}:{path}", self.parent)])
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = sace_host::spawn_in_group(&mut command)?;
        let result = child
            .stdout
            .take()
            .ok_or_else(|| GitBridgeError::Io("Git source pipe is missing".into()))
            .and_then(|mut stdout| {
                let written = std::io::copy(&mut (&mut stdout).take(*budget_bytes), &mut output)?;
                if stdout.read(&mut [0])? != 0 {
                    return Err(GitBridgeError::Adapter(format!(
                        "source sync memory budget: checkout conversion of {path} exceeds the remaining {budget_bytes} source bytes"
                    )));
                }
                Ok(written)
            });
        if result.is_err() {
            sace_host::kill_tree(&mut child);
        }
        let status = child.wait()?;
        let written = result?;
        if !status.success() {
            return Err(GitBridgeError::Git(format!(
                "cannot materialize Git source {path} ({status})"
            )));
        }
        *budget_bytes -= written;
        Ok(())
    }

    pub(crate) fn ignored_import_paths(
        &self,
        paths: &[String],
    ) -> Result<BTreeSet<String>, GitBridgeError> {
        if paths.is_empty() {
            return Ok(BTreeSet::new());
        }
        let path = self.git_path(".saceignore")?;
        let Some(entry) = self.file_entry(&path)? else {
            return Ok(BTreeSet::new());
        };
        if !matches!(entry.mode.as_str(), "100644" | "100755") {
            return Err(GitBridgeError::Invalid(
                ".saceignore must be a regular file".into(),
            ));
        }
        let size = self.oid(&["cat-file", "-s", &entry.oid], None)?;
        if !size
            .parse::<u64>()
            .is_ok_and(|size| size <= sace_host::sync_memory::batch_limit_bytes())
        {
            return Err(GitBridgeError::Invalid(
                ".saceignore exceeds the source sync memory budget".into(),
            ));
        }
        let rules = self.run(&["cat-file", "blob", &entry.oid], None)?;
        sace_host::sace_ignored_paths_with_rules(&rules, paths).map_err(GitBridgeError::Adapter)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::SliceIndex;
    use crate::git;
    use sace_host::ScratchDir;

    #[test]
    fn preflight_accounts_for_checkout_conversion_without_running_the_filter() {
        let repo = ScratchDir::new("sace-plumbing-source").unwrap();
        let root = repo.path();
        git(root, &["init", "-q", "--template="]).unwrap();
        git(root, &["config", "user.name", "SACE test"]).unwrap();
        git(root, &["config", "user.email", "test@example.invalid"]).unwrap();
        git(root, &["config", "filter.admission-probe.clean", "cat"]).unwrap();
        git(root, &["config", "filter.admission-probe.smudge", "false"]).unwrap();
        git(root, &["config", "filter.admission-probe.required", "true"]).unwrap();
        std::fs::write(
            root.join(".gitattributes"),
            "filtered.txt filter=admission-probe\ntranscoded.txt working-tree-encoding=UTF-16LE\nplain.txt text eol=crlf\n",
        )
        .unwrap();
        std::fs::write(root.join("filtered.txt"), b"x\0").unwrap();
        std::fs::write(root.join("transcoded.txt"), b"x\0\n\0").unwrap();
        std::fs::write(root.join("plain.txt"), b"x\n").unwrap();
        git(root, &["add", "--", "."]).unwrap();
        git(root, &["commit", "-qm", "sources"]).unwrap();
        let head = git(root, &["rev-parse", "HEAD"]).unwrap();
        let index = SliceIndex::new(root, "", head.trim()).unwrap();

        assert_eq!(index.import_source_len("filtered.txt").unwrap(), Some(4));
        assert!(index.checkout_bytes("filtered.txt").is_err());
        assert_eq!(index.import_source_len("plain.txt").unwrap(), Some(4));
        assert_eq!(index.checkout_bytes("plain.txt").unwrap(), b"x\r\n");
        assert_eq!(index.import_source_len("transcoded.txt").unwrap(), Some(20));
        assert_eq!(index.checkout_bytes("transcoded.txt").unwrap(), b"x\0\n\0");

        let target = root.join("converted-scratch.txt");
        let mut budget = 3;
        index
            .write_checkout_import("plain.txt", &target, &mut budget)
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"x\r\n");
        assert_eq!(budget, 0);

        git(
            root,
            &[
                "config",
                "filter.admission-probe.smudge",
                "printf oversized",
            ],
        )
        .unwrap();
        let mut budget = 3;
        let error = index
            .write_checkout_import("filtered.txt", &target, &mut budget)
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("exceeds the remaining 3 source bytes")
        );
        assert_eq!(std::fs::metadata(&target).unwrap().len(), 3);
    }
}

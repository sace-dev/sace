//! Surgical commits built from a private index without checking out the repository.

use crate::{
    ExportSource, GitBridgeError, PlannedExportOp, PlannedWriteKind, SurgicalExportReport,
    export_changed_containers, git_command, identity_args, pr, validate_export_path,
};
use sace_engine::{LanguageAdapter, PrSlice};
use sace_host::ScratchDir;
use sace_model::Snapshot;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

#[derive(Clone)]
struct Entry {
    mode: String,
    oid: String,
}

pub(crate) struct SliceIndex {
    scratch: ScratchDir,
    git_dir: PathBuf,
    attribute_root: PathBuf,
    prefix: String,
    parent: String,
    parent_tree: String,
    tree: String,
    identity: Vec<String>,
    sign: bool,
    directories: RefCell<BTreeMap<String, BTreeMap<String, Entry>>>,
    metadata: RefCell<BTreeSet<String>>,
}

impl SliceIndex {
    pub(crate) fn new(repo: &Path, prefix: &str, parent: &str) -> Result<Self, GitBridgeError> {
        let start = phase_start();
        let git_dir = pr::git_line(repo, &["rev-parse", "--absolute-git-dir"])?;
        let parent_tree = pr::git_line(repo, &["rev-parse", &format!("{parent}^{{tree}}")])?;
        let scratch = ScratchDir::new("slice-index")?;
        let attribute_root = scratch.path().join("attributes");
        std::fs::create_dir(&attribute_root)?;
        let index = Self {
            scratch,
            attribute_root,
            git_dir: PathBuf::from(git_dir),
            prefix: prefix.to_owned(),
            parent: parent.to_owned(),
            tree: parent_tree.clone(),
            parent_tree,
            identity: identity_args(repo),
            sign: crate::git(repo, &["config", "--bool", "--get", "commit.gpgsign"])
                .is_ok_and(|value| value.trim() == "true"),
            directories: RefCell::default(),
            metadata: RefCell::default(),
        };
        if let Some(directory) = prefix.strip_suffix('/') {
            validate_export_path(directory)?;
            if index
                .entry(directory)?
                .is_none_or(|entry| entry.mode != "040000")
            {
                return Err(GitBridgeError::Invalid(
                    "registered directory is absent from the Git base tree".into(),
                ));
            }
        }
        index.run(&["read-tree", parent], None)?;
        phase("git_read_tree", start);
        Ok(index)
    }

    fn command(&self) -> Command {
        let mut command = git_command(&self.attribute_root);
        // Git reads attributes from the private index when no checkout file exists.
        command
            .args([
                "-c",
                "core.splitIndex=false",
                "-c",
                "core.sparseCheckout=false",
            ])
            .env_remove("GIT_ATTR_SOURCE")
            .env("GIT_DIR", &self.git_dir)
            .env("GIT_WORK_TREE", &self.attribute_root)
            .env("GIT_INDEX_FILE", self.scratch.path().join("index"));
        command
    }

    fn run(&self, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>, GitBridgeError> {
        let mut command = self.command();
        command.args(args);
        // Use a file for stdin so filters can emit diagnostics without filling a pipe
        // while the caller is still writing input.
        if let Some(input) = input {
            let path = self.scratch.path().join("stdin");
            std::fs::write(&path, input)?;
            command.stdin(std::fs::File::open(path)?);
        } else {
            command.stdin(Stdio::null());
        }
        let output = command.output()?;
        if !output.status.success() {
            return Err(GitBridgeError::Git(format!(
                "Git plumbing failed ({}): {}",
                output.status,
                pr::scrub_git_error(&output.stderr)
            )));
        }
        Ok(output.stdout)
    }

    fn oid(&self, args: &[&str], input: Option<&[u8]>) -> Result<String, GitBridgeError> {
        Ok(String::from_utf8(self.run(args, input)?)
            .map_err(|error| GitBridgeError::Git(error.to_string()))?
            .trim()
            .to_owned())
    }

    fn directory_entry(
        &self,
        directory: &str,
        name: &str,
    ) -> Result<Option<Entry>, GitBridgeError> {
        let mut directories = self.directories.borrow_mut();
        if !directories.contains_key(directory) {
            let tree = format!("{}:{directory}", self.parent);
            let bytes = self.run(&["ls-tree", "-z", &tree], None)?;
            let mut entries = BTreeMap::new();
            for record in bytes
                .split(|byte| *byte == 0)
                .filter(|record| !record.is_empty())
            {
                let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
                    return Err(GitBridgeError::Git("malformed Git tree entry".into()));
                };
                let (header, name) = record.split_at(tab);
                let Ok(name) = std::str::from_utf8(&name[1..]) else {
                    continue;
                };
                let header = std::str::from_utf8(header)
                    .map_err(|error| GitBridgeError::Git(error.to_string()))?;
                let mut fields = header.split(' ');
                let (Some(mode), Some(_), Some(oid)) =
                    (fields.next(), fields.next(), fields.next())
                else {
                    return Err(GitBridgeError::Git("malformed Git tree entry".into()));
                };
                entries.insert(
                    name.to_owned(),
                    Entry {
                        mode: mode.into(),
                        oid: oid.into(),
                    },
                );
            }
            directories.insert(directory.to_owned(), entries);
        }
        Ok(directories
            .get(directory)
            .and_then(|entries| entries.get(name))
            .cloned())
    }

    fn entry(&self, path: &str) -> Result<Option<Entry>, GitBridgeError> {
        validate_export_path(path)?;
        let mut directory = String::new();
        let mut parts = path.split('/').peekable();
        while let Some(name) = parts.next() {
            let Some(entry) = self.directory_entry(&directory, name)? else {
                return Ok(None);
            };
            let reason = match entry.mode.as_str() {
                "120000" => "path contains a symlink",
                "160000" => "path contains a Git submodule",
                _ if parts.peek().is_none() => return Ok(Some(entry)),
                "040000" => {
                    if !directory.is_empty() {
                        directory.push('/');
                    }
                    directory.push_str(name);
                    continue;
                }
                _ => "path has a non-directory ancestor",
            };
            return Err(GitBridgeError::Invalid(format!("export {reason}: {path}")));
        }
        Ok(None)
    }

    fn file_entry(&self, path: &str) -> Result<Option<Entry>, GitBridgeError> {
        let entry = self.entry(path)?;
        if entry.as_ref().is_some_and(|entry| entry.mode == "040000") {
            return Err(GitBridgeError::Invalid(format!(
                "export path is a directory: {path}"
            )));
        }
        Ok(entry)
    }

    fn git_path(&self, relative: &str) -> Result<String, GitBridgeError> {
        validate_export_path(relative)?;
        Ok(format!("{}{relative}", self.prefix))
    }

    fn write_metadata(&self, path: &str, bytes: &[u8]) -> Result<(), GitBridgeError> {
        let destination = self.attribute_root.join(path);
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(destination, bytes)?;
        Ok(())
    }

    /// Some Git plumbing commands do not load the index before resolving attributes.
    /// Give them only the applicable metadata files from the parent, never caller files.
    fn load_metadata(&self, path: &str, filename: &str) -> Result<(), GitBridgeError> {
        let root = std::iter::once("");
        let parents = path.match_indices('/').map(|(index, _)| &path[..=index]);
        for directory in root.chain(parents) {
            let path = format!("{directory}{filename}");
            if self.metadata.borrow().contains(&path) {
                continue;
            }
            let directory = directory.trim_end_matches('/');
            if (directory.is_empty() || self.entry(directory)?.is_some())
                && let Some(entry) = self.directory_entry(directory, filename)?
                && matches!(entry.mode.as_str(), "100644" | "100755")
            {
                let bytes = self.run(&["cat-file", "blob", &entry.oid], None)?;
                self.write_metadata(&path, &bytes)?;
            }
            self.metadata.borrow_mut().insert(path);
        }
        Ok(())
    }

    fn checkout_bytes(&self, path: &str) -> Result<Vec<u8>, GitBridgeError> {
        self.load_metadata(path, ".gitattributes")?;
        self.run(
            &["cat-file", "--filters", &format!("{}:{path}", self.parent)],
            None,
        )
    }

    fn ignored(&self, path: &str) -> Result<bool, GitBridgeError> {
        self.load_metadata(path, ".gitignore")?;
        let output = self
            .command()
            .args(["check-ignore", "--no-index", "--", path])
            .output()?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(GitBridgeError::Git(pr::scrub_git_error(&output.stderr))),
        }
    }

    fn hash(&self, path: &str, bytes: &[u8], write: bool) -> Result<String, GitBridgeError> {
        self.load_metadata(path, ".gitattributes")?;
        let path = format!("--path={path}");
        let mut args = vec!["-c", "core.safecrlf=false", "hash-object", "--stdin", &path];
        if write {
            args.push("-w");
        }
        self.oid(&args, Some(bytes))
    }

    pub(crate) fn stage(
        &mut self,
        adapter: &dyn LanguageAdapter,
        base: &Snapshot,
        slice: &PrSlice,
        only_staged: bool,
    ) -> Result<SurgicalExportReport, GitBridgeError> {
        let start = phase_start();
        for id in &slice.containers {
            for container in [base.containers.get(id), slice.snapshot.containers.get(id)]
                .into_iter()
                .flatten()
            {
                self.check_path(&container.path_meta)?;
            }
        }
        let ops = export_changed_containers(adapter, base, &slice.snapshot, None, self)?;
        phase("git_splice", start);
        let start = phase_start();
        let mut input = Vec::new();
        let zero = "0".repeat(self.parent.len());
        let mut report = SurgicalExportReport::default();
        for op in &ops {
            let (relative, bytes) = match op {
                PlannedExportOp::Write { rel, text, .. } => (rel, text.as_bytes()),
                PlannedExportOp::Remove(rel) => (rel, &[][..]),
                PlannedExportOp::SkipIdentical(_) => continue,
            };
            let path = self.git_path(relative)?;
            if matches!(
                path.rsplit('/').next(),
                Some(".gitattributes" | ".gitignore")
            ) {
                self.write_metadata(&path, bytes)?;
                self.metadata.borrow_mut().insert(path);
            }
        }
        for op in ops {
            match op {
                PlannedExportOp::Write { rel, text, kind } => {
                    let path = self.git_path(&rel)?;
                    let existing = self.file_entry(&path)?;
                    let staged = if existing.is_none() && self.ignored(&path)? {
                        false
                    } else {
                        let oid = self.hash(&path, text.as_bytes(), true)?;
                        if existing.as_ref().is_some_and(|entry| entry.oid == oid) {
                            false
                        } else {
                            let mode = existing
                                .as_ref()
                                .map_or("100644", |entry| entry.mode.as_str());
                            write!(input, "{mode} {oid}\t{path}\0")?;
                            true
                        }
                    };
                    if only_staged && !staged {
                        continue;
                    }
                    match kind {
                        PlannedWriteKind::Spliced => report.spliced.push(rel.clone()),
                        PlannedWriteKind::FullProjection => {
                            report.full_projection.push(rel.clone());
                        }
                    }
                    report.files_written.push(rel);
                }
                PlannedExportOp::Remove(rel) => {
                    let path = self.git_path(&rel)?;
                    if self.file_entry(&path)?.is_some() {
                        write!(input, "0 {zero}\t{path}\0")?;
                    } else if only_staged {
                        continue;
                    }
                    report.files_deleted.push(rel);
                }
                PlannedExportOp::SkipIdentical(rel) => report.skipped_identical.push(rel),
            }
        }
        if !input.is_empty() {
            self.run(&["update-index", "-z", "--index-info"], Some(&input))?;
            self.tree = self.oid(&["write-tree"], None)?;
        }
        std::fs::remove_dir_all(&self.attribute_root)?;
        std::fs::create_dir(&self.attribute_root)?;
        self.metadata.get_mut().clear();
        phase("git_write_tree", start);
        Ok(report)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.tree == self.parent_tree
    }

    pub(crate) fn commit(&mut self, branch: &str, message: &str) -> Result<String, GitBridgeError> {
        let start = phase_start();
        let reference = format!("refs/heads/{branch}");
        let is_symbolic = self
            .command()
            .args(["symbolic-ref", "--quiet", &reference])
            .output()?
            .status
            .success();
        let is_head = self
            .oid(&["symbolic-ref", "--quiet", "HEAD"], None)
            .is_ok_and(|head| head == reference);
        if is_symbolic || is_head {
            return Err(GitBridgeError::Invalid(format!(
                "branch `{branch}` is symbolic or checked out"
            )));
        }
        let mut args: Vec<&str> = self.identity.iter().map(String::as_str).collect();
        args.extend(["commit-tree", &self.tree, "-p", &self.parent, "-m", message]);
        if self.sign {
            args.push("-S");
        }
        let mut command = self.command();
        command.args(args);
        let sha = pr::run_bridge_command(command, "commit the Git slice")?
            .trim()
            .to_owned();
        self.run(
            &[
                "update-ref",
                "--no-deref",
                &reference,
                &sha,
                &"0".repeat(sha.len()),
            ],
            None,
        )?;
        self.parent.clone_from(&sha);
        self.parent_tree.clone_from(&self.tree);
        self.directories.get_mut().clear();
        phase("git_commit", start);
        Ok(sha)
    }

    pub(crate) fn read_template(&self, path: &str, limit: u64) -> Option<String> {
        let entry = self.file_entry(path).ok()??;
        let size = self.oid(&["cat-file", "-s", &entry.oid], None).ok()?;
        if size.parse::<u64>().ok()? > limit {
            return None;
        }
        String::from_utf8(self.run(&["cat-file", "blob", &entry.oid], None).ok()?).ok()
    }

    pub(crate) fn import_files(
        &self,
        adapter: &dyn LanguageAdapter,
        paths: &[String],
    ) -> Result<Snapshot, GitBridgeError> {
        let import = ScratchDir::new("pr-base-import")?;
        let mut files = Vec::new();
        for rel in paths {
            let path = self.git_path(rel)?;
            // The prior import skipped symlinks and submodules. Inspect the tree
            // without resolving either one on disk.
            let Some((directory, name)) = path.rsplit_once('/') else {
                if self.copy_import_file(import.path(), rel, "", &path)? {
                    files.push(rel.clone());
                }
                continue;
            };
            if self.copy_import_file(import.path(), rel, directory, name)? {
                files.push(rel.clone());
            }
        }
        if files.is_empty() {
            return Ok(Snapshot::default());
        }
        adapter
            .import_files(&import.path().to_string_lossy(), &files)
            .map_err(GitBridgeError::Adapter)
    }

    fn copy_import_file(
        &self,
        root: &Path,
        rel: &str,
        directory: &str,
        name: &str,
    ) -> Result<bool, GitBridgeError> {
        if !self
            .directory_entry(directory, name)?
            .is_some_and(|entry| matches!(entry.mode.as_str(), "100644" | "100755"))
        {
            return Ok(false);
        }
        let path = self.git_path(rel)?;
        let bytes = self.checkout_bytes(&path)?;
        let dest = root.join(rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(dest, bytes)?;
        Ok(true)
    }
}

impl ExportSource for SliceIndex {
    fn check_path(&self, path: &str) -> Result<(), GitBridgeError> {
        self.file_entry(&self.git_path(path)?)?;
        Ok(())
    }

    fn read(&self, path: &str) -> Result<Option<String>, GitBridgeError> {
        let path = self.git_path(path)?;
        if self.file_entry(&path)?.is_none() {
            return Ok(None);
        }
        let bytes = self.checkout_bytes(&path)?;
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|error| GitBridgeError::Invalid(format!("invalid UTF-8 in {path}: {error}")))
    }

    fn clean_matches(&self, path: &str, projected: &str) -> bool {
        self.git_path(path).is_ok_and(|path| {
            self.file_entry(&path).is_ok_and(|entry| {
                entry.is_some_and(|entry| {
                    self.hash(&path, projected.as_bytes(), false)
                        .is_ok_and(|oid| oid == entry.oid)
                })
            })
        })
    }

    fn in_place(&self) -> bool {
        true
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "opt-in Git export benchmark telemetry"
)]
pub(crate) fn phase_start() -> Option<Instant> {
    std::env::var_os("SACE_GIT_TIMINGS").map(|_| Instant::now())
}

pub(crate) fn phase(name: &str, start: Option<Instant>) {
    if let Some(start) = start {
        eprintln!("sace_git {name}_ms={}", start.elapsed().as_millis());
    }
}

//! Surgical commits built via incremental Git tree patching without checking out the repo.

mod source;
mod tree;

use crate::surgical::{decode_source, encode_source_ops, scoped_snapshot_for};
use crate::{
    ExportSource, GitBridgeError, PlannedExportOp, PlannedWriteKind, SurgicalExportReport,
    export_changed_containers, git_bytes, git_command, identity_args, pr, validate_export_path,
};
use sace_engine::{LanguageAdapter, PrSlice};
use sace_host::{SOURCE_ENCODINGS_MAX_BYTES, SOURCE_ENCODINGS_PATH, ScratchDir, SourceEncodings};
use sace_model::{ContainerId, Snapshot};
use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

#[derive(Clone, PartialEq, Eq)]
struct Entry {
    mode: String,
    kind: String,
    oid: String,
}

type DirectoryEntries = BTreeMap<Vec<u8>, Entry>;

enum TreeMutation {
    Upsert {
        path: String,
        mode: String,
        oid: String,
    },
    Remove {
        path: String,
    },
}

enum PreparedOp {
    Write {
        rel: String,
        path: String,
        bytes: Vec<u8>,
        kind: PlannedWriteKind,
        existing: Option<Entry>,
    },
    Remove {
        rel: String,
        path: String,
        existed: bool,
    },
    SkipIdentical(String),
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
    directories: RefCell<BTreeMap<String, DirectoryEntries>>,
    pending_dirs: BTreeMap<String, Option<DirectoryEntries>>,
    metadata: RefCell<BTreeSet<String>>,
    source_encodings: OnceCell<Result<SourceEncodings, String>>,
}

impl SliceIndex {
    pub(crate) fn new(repo: &Path, prefix: &str, parent: &str) -> Result<Self, GitBridgeError> {
        // @sace-calls stage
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
            pending_dirs: BTreeMap::new(),
            metadata: RefCell::default(),
            source_encodings: OnceCell::new(),
        };
        if let Some(directory) = prefix.strip_suffix('/') {
            validate_export_path(directory)?;
            if index.entry(directory)?.is_none_or(|e| e.mode != "040000") {
                return Err(GitBridgeError::Invalid(
                    "registered directory is absent from the Git base tree".into(),
                ));
            }
        }
        phase("git_read_tree", start);
        Ok(index)
    }

    /// Prefix of an untouched index backed by this exact Git revision.
    pub(crate) fn exact_source_prefix(&self, revision: &str) -> Option<&str> {
        (self.parent == revision && self.tree == self.parent_tree).then_some(&self.prefix)
    }

    fn command(&self) -> Command {
        let mut command = git_command(&self.attribute_root);
        // Isolate GIT_INDEX_FILE so plumbing never touches the repository index;
        // attributes and ignores are materialized under `attribute_root`.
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

    fn ls_tree(&self, tree_oid: &str) -> Result<DirectoryEntries, GitBridgeError> {
        let bytes = self.run(&["ls-tree", "-z", tree_oid], None)?;
        let mut entries = BTreeMap::new();
        for record in bytes.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            let Some(tab) = record.iter().position(|b| *b == b'\t') else {
                return Err(GitBridgeError::Git("malformed Git tree entry".into()));
            };
            let (header, name) = record.split_at(tab);
            let header = std::str::from_utf8(header)
                .map_err(|error| GitBridgeError::Git(error.to_string()))?;
            let mut fields = header.split(' ');
            let (Some(mode), Some(kind), Some(oid)) = (fields.next(), fields.next(), fields.next())
            else {
                return Err(GitBridgeError::Git("malformed Git tree entry".into()));
            };
            entries.insert(
                name[1..].to_vec(),
                Entry {
                    mode: mode.into(),
                    kind: kind.into(),
                    oid: oid.into(),
                },
            );
        }
        Ok(entries)
    }

    fn load_directory(&self, directory: &str) -> Result<bool, GitBridgeError> {
        // @sace-calls ls_tree
        if self.directories.borrow().contains_key(directory) {
            return Ok(true);
        }
        if !self.directories.borrow().contains_key("") {
            let root = self.ls_tree(&self.parent_tree)?;
            self.directories.borrow_mut().insert(String::new(), root);
        }
        if directory.is_empty() {
            return Ok(true);
        }
        let mut current = String::new();
        for part in directory.split('/') {
            let next_oid = {
                let dirs = self.directories.borrow();
                let Some(entry) = dirs.get(&current).and_then(|e| e.get(part.as_bytes())) else {
                    return Ok(false);
                };
                if entry.mode != "040000" {
                    return Ok(false);
                }
                entry.oid.clone()
            };
            if !current.is_empty() {
                current.push('/');
            }
            current.push_str(part);
            if !self.directories.borrow().contains_key(&current) {
                let entries = self.ls_tree(&next_oid)?;
                self.directories
                    .borrow_mut()
                    .insert(current.clone(), entries);
            }
        }
        Ok(true)
    }

    fn directory_entry(
        &self,
        directory: &str,
        name: &str,
    ) -> Result<Option<Entry>, GitBridgeError> {
        // @sace-calls load_directory
        if !self.load_directory(directory)? {
            return Ok(None);
        }
        Ok(self
            .directories
            .borrow()
            .get(directory)
            .and_then(|entries| entries.get(name.as_bytes()))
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
        if entry.as_ref().is_some_and(|e| e.mode == "040000") {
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

    fn ignored_paths(&self, paths: &[String]) -> Result<BTreeSet<String>, GitBridgeError> {
        if paths.is_empty() {
            return Ok(BTreeSet::new());
        }
        let mut input = Vec::new();
        for path in paths {
            self.load_metadata(path, ".gitignore")?;
            input.extend_from_slice(path.as_bytes());
            input.push(0);
        }
        let stdin_path = self.scratch.path().join("stdin");
        std::fs::write(&stdin_path, &input)?;
        let mut command = self.command();
        command
            .args(["check-ignore", "--no-index", "-z", "--stdin"])
            .stdin(std::fs::File::open(stdin_path)?);
        let output = command.output()?;
        match output.status.code() {
            Some(0) => Ok(output
                .stdout
                .split(|b| *b == 0)
                .filter(|r| !r.is_empty())
                .filter_map(|r| std::str::from_utf8(r).ok())
                .map(str::to_owned)
                .collect()),
            Some(1) => Ok(BTreeSet::new()),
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

    fn materialize_for_batch_hash(&self, path: &str, bytes: &[u8]) -> Result<bool, GitBridgeError> {
        if path.is_empty()
            || path.starts_with('"')
            || !path
                .bytes()
                .all(|b| b.is_ascii() && !matches!(b, b'\n' | b'\r' | 0 | b'"' | b'\\'))
        {
            return Ok(false);
        }
        let dest = self.attribute_root.join(path);
        if dest.is_dir() {
            return Ok(false);
        }
        let mut cursor = self.attribute_root.clone();
        let mut parts = path.split('/').peekable();
        while let Some(part) = parts.next() {
            cursor.push(part);
            if parts.peek().is_some() && cursor.is_file() {
                return Ok(false);
            }
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(dest, bytes)?;
        Ok(true)
    }

    fn hash_objects_write(
        &self,
        items: &[(&str, &[u8])],
    ) -> Result<(Vec<String>, bool), GitBridgeError> {
        // @sace-calls materialize_for_batch_hash
        if items.is_empty() {
            return Ok((Vec::new(), false));
        }
        for (path, _) in items {
            self.load_metadata(path, ".gitattributes")?;
        }
        if items.len() == 1 {
            return Ok((vec![self.hash(items[0].0, items[0].1, true)?], false));
        }
        let mut oids = vec![String::new(); items.len()];
        let mut batch_indices = Vec::new();
        let mut batch_input = String::new();
        let mut seen = BTreeSet::new();
        let mut fallback = Vec::new();
        for (index, (path, bytes)) in items.iter().enumerate() {
            if seen.insert(*path) && self.materialize_for_batch_hash(path, bytes)? {
                batch_indices.push(index);
                batch_input.push_str(path);
                batch_input.push('\n');
            } else {
                fallback.push(index);
            }
        }
        if !batch_indices.is_empty() {
            let stdout = self.run(
                &[
                    "-c",
                    "core.safecrlf=false",
                    "hash-object",
                    "-w",
                    "--stdin-paths",
                ],
                Some(batch_input.as_bytes()),
            )?;
            let text = String::from_utf8(stdout).map_err(|e| GitBridgeError::Git(e.to_string()))?;
            let parsed: Vec<&str> = text
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect();
            if parsed.len() != batch_indices.len() {
                return Err(GitBridgeError::Git(format!(
                    "git hash-object returned {} OIDs for {} paths",
                    parsed.len(),
                    batch_indices.len()
                )));
            }
            for (index, oid) in batch_indices.iter().zip(parsed) {
                oid.clone_into(&mut oids[*index]);
            }
        }
        for index in fallback {
            oids[index] = self.hash(items[index].0, items[index].1, true)?;
        }
        Ok((oids, !batch_indices.is_empty()))
    }

    fn apply_metadata_ops(&self, ops: &[PlannedExportOp<Vec<u8>>]) -> Result<bool, GitBridgeError> {
        let mut touched = false;
        for op in ops {
            let (relative, bytes) = match op {
                PlannedExportOp::Write { rel, text, .. } => (rel, text.as_slice()),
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
                touched = true;
            }
        }
        Ok(touched)
    }

    fn prepare_ops(
        &self,
        ops: Vec<PlannedExportOp<Vec<u8>>>,
    ) -> Result<(Vec<PreparedOp>, Vec<String>), GitBridgeError> {
        let mut prepared = Vec::with_capacity(ops.len());
        let mut new_paths = Vec::new();
        for op in ops {
            match op {
                PlannedExportOp::Write { rel, text, kind } => {
                    let path = self.git_path(&rel)?;
                    let existing = self.file_entry(&path)?;
                    if existing.is_none() {
                        new_paths.push(path.clone());
                    }
                    prepared.push(PreparedOp::Write {
                        rel,
                        path,
                        bytes: text,
                        kind,
                        existing,
                    });
                }
                PlannedExportOp::Remove(rel) => {
                    let path = self.git_path(&rel)?;
                    let existed = self.file_entry(&path)?.is_some();
                    prepared.push(PreparedOp::Remove { rel, path, existed });
                }
                PlannedExportOp::SkipIdentical(rel) => {
                    prepared.push(PreparedOp::SkipIdentical(rel));
                }
            }
        }
        Ok((prepared, new_paths))
    }

    pub(crate) fn stage(
        &mut self,
        adapter: &dyn LanguageAdapter,
        base: &Snapshot,
        slice: &PrSlice,
        only_staged: bool,
    ) -> Result<SurgicalExportReport, GitBridgeError> {
        // @sace-calls stage_snapshots
        // @sace-calls scoped_snapshot_for
        let scoped_base = scoped_snapshot_for(base, Some(&slice.containers));
        let scoped_target = scoped_snapshot_for(&slice.snapshot, Some(&slice.containers));
        self.stage_snapshots(
            adapter,
            &scoped_base,
            &scoped_target,
            &slice.containers,
            only_staged,
        )
    }

    pub(crate) fn stage_snapshots(
        &mut self,
        adapter: &dyn LanguageAdapter,
        base: &Snapshot,
        target: &Snapshot,
        containers: &BTreeSet<ContainerId>,
        only_staged: bool,
    ) -> Result<SurgicalExportReport, GitBridgeError> {
        // @sace-calls apply_metadata_ops
        // @sace-calls prepare_ops
        // @sace-calls ignored_paths
        // @sace-calls hash_objects_write
        // @sace-calls patch_tree
        let start = phase_start();
        for id in containers {
            for ctr in [base.containers.get(id), target.containers.get(id)]
                .into_iter()
                .flatten()
            {
                self.check_path(&ctr.path_meta)?;
            }
        }
        let ops = export_changed_containers(adapter, base, target, Some(containers), self)?;
        let ops = encode_source_ops(ops, self.source_encodings()?, self)?;
        phase("git_splice", start);
        let start = phase_start();
        let metadata_touched = self.apply_metadata_ops(&ops)?;
        let (prepared, new_paths) = self.prepare_ops(ops)?;
        let ignored = self.ignored_paths(&new_paths)?;
        let to_hash: Vec<(&str, &[u8])> = prepared
            .iter()
            .filter_map(|op| match op {
                PreparedOp::Write {
                    path,
                    bytes,
                    existing,
                    ..
                } if existing.is_some() || !ignored.contains(path) => {
                    Some((path.as_str(), bytes.as_slice()))
                }
                _ => None,
            })
            .collect();
        let (oids, wrote_temp) = self.hash_objects_write(&to_hash)?;
        let mut oid_iter = oids.into_iter();
        let mut mutations = Vec::new();
        let mut report = SurgicalExportReport::default();
        for op in prepared {
            match op {
                PreparedOp::Write {
                    rel,
                    path,
                    kind,
                    existing,
                    ..
                } => {
                    let staged = if existing.is_none() && ignored.contains(&path) {
                        false
                    } else if let Some(oid) = oid_iter.next() {
                        if existing.as_ref().is_some_and(|e| e.oid == oid) {
                            false
                        } else {
                            let mode = existing
                                .as_ref()
                                .map_or("100644", |e| e.mode.as_str())
                                .to_owned();
                            mutations.push(TreeMutation::Upsert { path, mode, oid });
                            true
                        }
                    } else {
                        false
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
                PreparedOp::Remove { rel, path, existed } => {
                    if existed {
                        mutations.push(TreeMutation::Remove { path });
                    } else if only_staged {
                        continue;
                    }
                    report.files_deleted.push(rel);
                }
                PreparedOp::SkipIdentical(rel) => report.skipped_identical.push(rel),
            }
        }
        if !mutations.is_empty() {
            self.patch_tree(&mutations)?;
            self.source_encodings.take();
        }
        if metadata_touched || wrote_temp {
            std::fs::remove_dir_all(&self.attribute_root)?;
            std::fs::create_dir(&self.attribute_root)?;
            self.metadata.get_mut().clear();
        }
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
        let dirs = self.directories.get_mut();
        for (path, entries) in std::mem::take(&mut self.pending_dirs) {
            match entries {
                Some(entries) => {
                    dirs.insert(path, entries);
                }
                None => {
                    dirs.remove(&path);
                }
            }
        }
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

    fn source_encodings(&self) -> Result<&SourceEncodings, GitBridgeError> {
        self.source_encodings
            .get_or_init(|| {
                self.load_source_encodings()
                    .map_err(|error| error.to_string())
            })
            .as_ref()
            .map_err(|error| GitBridgeError::Invalid(error.clone()))
    }

    fn load_source_encodings(&self) -> Result<SourceEncodings, GitBridgeError> {
        let bytes = self.source_encodings_bytes()?;
        SourceEncodings::from_bytes(bytes.as_deref().unwrap_or_default())
            .map_err(GitBridgeError::Invalid)
    }

    fn source_encodings_bytes(&self) -> Result<Option<Vec<u8>>, GitBridgeError> {
        let path = self.git_path(SOURCE_ENCODINGS_PATH)?;
        let Some(entry) = self.file_entry(&path)? else {
            return Ok(None);
        };
        if !matches!(entry.mode.as_str(), "100644" | "100755") {
            return Err(GitBridgeError::Invalid(format!(
                "{SOURCE_ENCODINGS_PATH} must be a regular file"
            )));
        }
        let size = self.oid(&["cat-file", "-s", &entry.oid], None)?;
        if !size
            .parse::<u64>()
            .is_ok_and(|size| size <= SOURCE_ENCODINGS_MAX_BYTES)
        {
            return Err(GitBridgeError::Invalid(format!(
                "{SOURCE_ENCODINGS_PATH} exceeds {SOURCE_ENCODINGS_MAX_BYTES} bytes"
            )));
        }
        self.run(&["cat-file", "blob", &entry.oid], None).map(Some)
    }

    pub(crate) fn import_files(
        &self,
        adapter: &dyn LanguageAdapter,
        paths: &[String],
        mut source_bytes: u64,
    ) -> Result<Snapshot, GitBridgeError> {
        let import = ScratchDir::new("pr-base-import")?;
        let mut files = Vec::new();
        let encoding_bytes = self.source_encodings_bytes()?;
        if let Some(bytes) = &encoding_bytes {
            source_bytes = source_bytes.checked_sub(bytes.len() as u64).ok_or_else(|| {
                GitBridgeError::Adapter(format!(
                    "source sync memory budget: {SOURCE_ENCODINGS_PATH} exceeds the remaining {source_bytes} source bytes"
                ))
            })?;
            std::fs::write(import.path().join(SOURCE_ENCODINGS_PATH), bytes)?;
        }
        for rel in paths {
            if rel == SOURCE_ENCODINGS_PATH {
                if encoding_bytes.is_some() {
                    files.push(rel.clone());
                }
                continue;
            }
            let path = self.git_path(rel)?;
            // The prior import skipped symlinks and submodules. Inspect the tree
            // without resolving either one on disk.
            let Some((directory, name)) = path.rsplit_once('/') else {
                if self.copy_import_file(import.path(), rel, "", &path, &mut source_bytes)? {
                    files.push(rel.clone());
                }
                continue;
            };
            if self.copy_import_file(import.path(), rel, directory, name, &mut source_bytes)? {
                files.push(rel.clone());
            }
        }
        if files.is_empty() {
            return Ok(Snapshot::default());
        }
        // Rules from the pinned base apply even when a rules file is outside the slice.
        if !files.iter().any(|path| path == ".saceignore") {
            self.copy_import_file(
                import.path(),
                ".saceignore",
                "",
                &self.git_path(".saceignore")?,
                &mut source_bytes,
            )?;
        }
        git_bytes(import.path(), &["init", "-q", "--template="])?;
        let pathspec: Vec<u8> = files
            .iter()
            .flat_map(|path| path.bytes().chain([0]))
            .collect();
        std::fs::write(import.path().join(".git/sace-import-paths"), pathspec)?;
        git_bytes(
            import.path(),
            &[
                "--literal-pathspecs",
                "add",
                "-N",
                "-f",
                "--pathspec-from-file=.git/sace-import-paths",
                "--pathspec-file-nul",
            ],
        )?;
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
        source_bytes: &mut u64,
    ) -> Result<bool, GitBridgeError> {
        if !self
            .directory_entry(directory, name)?
            .is_some_and(|entry| matches!(entry.mode.as_str(), "100644" | "100755"))
        {
            return Ok(false);
        }
        let path = self.git_path(rel)?;
        let dest = root.join(rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        self.write_checkout_import(&path, &dest, source_bytes)?;
        Ok(true)
    }
}

impl ExportSource for SliceIndex {
    fn check_path(&self, path: &str) -> Result<(), GitBridgeError> {
        self.file_entry(&self.git_path(path)?)?;
        Ok(())
    }

    fn read(&self, path: &str) -> Result<Option<String>, GitBridgeError> {
        let git_path = self.git_path(path)?;
        if self.file_entry(&git_path)?.is_none() {
            return Ok(None);
        }
        let bytes = self.checkout_bytes(&git_path)?;
        decode_source(self.source_encodings()?.for_path(path), path, bytes).map(Some)
    }

    fn clean_matches(&self, path: &str, projected: &str) -> bool {
        let Ok(policy) = self.source_encodings() else {
            return false;
        };
        let projected = match policy.for_path(path) {
            sace_host::SourceEncoding::Utf8 => std::borrow::Cow::Borrowed(projected.as_bytes()),
            encoding @ sace_host::SourceEncoding::Latin1 => {
                let Ok(bytes) = encoding.encode(projected.to_owned()) else {
                    return false;
                };
                std::borrow::Cow::Owned(bytes)
            }
        };
        self.git_path(path).is_ok_and(|path| {
            self.file_entry(&path).is_ok_and(|entry| {
                entry.is_some_and(|entry| {
                    self.hash(&path, &projected, false)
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

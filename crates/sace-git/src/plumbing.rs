//! Surgical commits built via incremental Git tree patching without checking out the repo.

use crate::surgical::scoped_snapshot_for;
use crate::{
    ExportSource, GitBridgeError, PlannedExportOp, PlannedWriteKind, SurgicalExportReport,
    export_changed_containers, git_command, identity_args, pr, validate_export_path,
};
use sace_engine::{LanguageAdapter, PrSlice};
use sace_host::ScratchDir;
use sace_model::{ContainerId, Snapshot};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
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
        text: String,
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

    fn ensure_working_dir(
        &self,
        working: &mut BTreeMap<String, DirectoryEntries>,
        directory: &str,
    ) -> Result<(), GitBridgeError> {
        // @sace-calls load_directory
        // @sace-calls ls_tree
        if !working.contains_key("") {
            let root = if let Some(pending) = self.pending_dirs.get("") {
                pending.clone().unwrap_or_default()
            } else {
                self.load_directory("")?;
                self.directories
                    .borrow()
                    .get("")
                    .cloned()
                    .unwrap_or_default()
            };
            working.insert(String::new(), root);
        }
        if directory.is_empty() {
            return Ok(());
        }
        let mut current = String::new();
        for part in directory.split('/') {
            let next = if current.is_empty() {
                part.to_owned()
            } else {
                format!("{current}/{part}")
            };
            if !working.contains_key(&next) {
                let tree_oid = working
                    .get(&current)
                    .and_then(|e| e.get(part.as_bytes()))
                    .filter(|e| e.mode == "040000")
                    .map(|e| e.oid.clone());
                let entries = if let Some(oid) = tree_oid {
                    if let Some(pending) = self.pending_dirs.get(&next) {
                        pending.clone().unwrap_or_default()
                    } else {
                        if !self.directories.borrow().contains_key(&next) {
                            let loaded = self.ls_tree(&oid)?;
                            self.directories.borrow_mut().insert(next.clone(), loaded);
                        }
                        self.directories
                            .borrow()
                            .get(&next)
                            .cloned()
                            .unwrap_or_default()
                    }
                } else {
                    BTreeMap::new()
                };
                working.insert(next.clone(), entries);
            }
            current = next;
        }
        Ok(())
    }

    fn write_tree_entries(
        buf: &mut Vec<u8>,
        entries: &DirectoryEntries,
    ) -> Result<(), GitBridgeError> {
        for (name, entry) in entries {
            write!(buf, "{} {} {}\t", entry.mode, entry.kind, entry.oid)?;
            buf.extend_from_slice(name);
            buf.push(0);
        }
        Ok(())
    }

    fn mktree_single(&self, entries: &DirectoryEntries) -> Result<String, GitBridgeError> {
        // @sace-calls write_tree_entries
        let mut buf = Vec::new();
        Self::write_tree_entries(&mut buf, entries)?;
        self.oid(&["mktree", "-z"], Some(&buf))
    }

    fn mktree_dirs(
        &self,
        dirs: &[String],
        working: &BTreeMap<String, DirectoryEntries>,
    ) -> Result<Vec<String>, GitBridgeError> {
        // @sace-calls mktree_single
        // @sace-calls write_tree_entries
        if dirs.len() == 1 {
            let entries = working
                .get(&dirs[0])
                .ok_or_else(|| GitBridgeError::Git("missing working tree directory".into()))?;
            return Ok(vec![self.mktree_single(entries)?]);
        }
        let mut buf = Vec::new();
        for dir in dirs {
            let entries = working
                .get(dir)
                .ok_or_else(|| GitBridgeError::Git("missing working tree directory".into()))?;
            Self::write_tree_entries(&mut buf, entries)?;
            buf.push(0);
        }
        let stdout = self.run(&["mktree", "--batch", "-z"], Some(&buf))?;
        let text = String::from_utf8(stdout).map_err(|e| GitBridgeError::Git(e.to_string()))?;
        let oids: Vec<String> = text
            .lines()
            .map(|l| l.trim().to_owned())
            .filter(|l| !l.is_empty())
            .collect();
        if oids.len() != dirs.len() {
            return Err(GitBridgeError::Git(format!(
                "git mktree --batch returned {} trees for {} directories",
                oids.len(),
                dirs.len()
            )));
        }
        Ok(oids)
    }

    fn patch_tree(&mut self, mutations: &[TreeMutation]) -> Result<(), GitBridgeError> {
        // @sace-calls ensure_working_dir
        // @sace-calls mktree_dirs
        // @sace-calls mktree_single
        // @sace-calls split_parent
        // @sace-calls dir_depth
        if mutations.is_empty() {
            return Ok(());
        }
        let mut working: BTreeMap<String, DirectoryEntries> = BTreeMap::new();
        for mutation in mutations {
            if let TreeMutation::Remove { path } = mutation {
                let (dir, name) = split_parent(path);
                self.ensure_working_dir(&mut working, dir)?;
                if let Some(entries) = working.get_mut(dir) {
                    entries.remove(name.as_bytes());
                }
            }
        }
        for mutation in mutations {
            if let TreeMutation::Upsert { path, mode, oid } = mutation {
                let (dir, name) = split_parent(path);
                self.ensure_working_dir(&mut working, dir)?;
                if let Some(entries) = working.get_mut(dir) {
                    entries.insert(
                        name.as_bytes().to_vec(),
                        Entry {
                            mode: mode.clone(),
                            kind: "blob".into(),
                            oid: oid.clone(),
                        },
                    );
                }
            }
        }
        let max_depth = working.keys().map(|d| dir_depth(d)).max().unwrap_or(0);
        let mut deleted = BTreeSet::new();
        for depth in (1..=max_depth).rev() {
            let (mut empty_dirs, mut non_empty) = (Vec::new(), Vec::new());
            for (dir, entries) in &working {
                if dir_depth(dir) == depth {
                    if entries.is_empty() {
                        empty_dirs.push(dir.clone());
                    } else {
                        non_empty.push(dir.clone());
                    }
                }
            }
            for dir in empty_dirs {
                let (parent, name) = split_parent(&dir);
                if let Some(pe) = working.get_mut(parent)
                    && pe.get(name.as_bytes()).is_some_and(|e| e.mode == "040000")
                {
                    pe.remove(name.as_bytes());
                }
                deleted.insert(dir);
            }
            if !non_empty.is_empty() {
                for (dir, oid) in non_empty
                    .iter()
                    .zip(self.mktree_dirs(&non_empty, &working)?)
                {
                    let (parent, name) = split_parent(dir);
                    if let Some(pe) = working.get_mut(parent) {
                        pe.insert(
                            name.as_bytes().to_vec(),
                            Entry {
                                mode: "040000".into(),
                                kind: "tree".into(),
                                oid,
                            },
                        );
                    }
                }
            }
        }
        let root = working
            .get("")
            .ok_or_else(|| GitBridgeError::Git("missing root tree directory".into()))?;
        self.tree = self.mktree_single(root)?;
        if self.tree == self.parent_tree {
            self.pending_dirs.clear();
        } else {
            for dir in &deleted {
                self.pending_dirs.insert(dir.clone(), None);
            }
            for (dir, entries) in working {
                if !deleted.contains(&dir) {
                    self.pending_dirs.insert(dir, Some(entries));
                }
            }
        }
        Ok(())
    }

    fn apply_metadata_ops(&self, ops: &[PlannedExportOp]) -> Result<bool, GitBridgeError> {
        let mut touched = false;
        for op in ops {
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
                touched = true;
            }
        }
        Ok(touched)
    }

    fn prepare_ops(
        &self,
        ops: Vec<PlannedExportOp>,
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
                        text,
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
                    prepared.push(PreparedOp::SkipIdentical(rel))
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
                    text,
                    existing,
                    ..
                } if existing.is_some() || !ignored.contains(path) => {
                    Some((path.as_str(), text.as_bytes()))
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
                            report.full_projection.push(rel.clone())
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

fn split_parent(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn dir_depth(dir: &str) -> usize {
    if dir.is_empty() {
        0
    } else {
        dir.bytes().filter(|&b| b == b'/').count() + 1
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

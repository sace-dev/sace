//! Incremental Git tree-patching and `git mktree` helpers for [`SliceIndex`].

use super::{DirectoryEntries, Entry, SliceIndex, TreeMutation};
use crate::GitBridgeError;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;

impl SliceIndex {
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

    pub(super) fn patch_tree(&mut self, mutations: &[TreeMutation]) -> Result<(), GitBridgeError> {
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

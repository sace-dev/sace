//! Batch admission for the Git sync's source parsing phase.

use crate::GitBridgeError;
use sace_host::sync_memory::{batch_limit_bytes, scope_default_batch_limit};
use sace_host::{Rejection, SourceEncodings, WorkspaceDiscovery};
use sace_model::{Container, DepOrderEntry, DependencyEdge, Snapshot, SymbolVersion};
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Component, Path};

const INITIAL_BATCH_BYTES: u64 = 2 * 1024 * 1024;
const INITIAL_WORKING_SET_FACTOR: u64 = 16;
const PER_FILE_WORKING_SET_BYTES: u64 = 16 * 1024;
const OUTPUT_COPIES: u64 = 3;

pub(super) struct WorktreeSources<'a> {
    root: &'a Path,
    eligible: BTreeSet<String>,
    excluded_by_policy: BTreeSet<String>,
    encodings: SourceEncodings,
}

impl<'a> WorktreeSources<'a> {
    pub(super) fn new(root: &'a Path, paths: &[String]) -> Result<Self, GitBridgeError> {
        let listing = WorkspaceDiscovery::new(root)
            .try_check(paths)
            .map_err(GitBridgeError::Adapter)?;
        let encodings = if listing.paths.is_empty() {
            SourceEncodings::default()
        } else {
            SourceEncodings::load(root).map_err(GitBridgeError::Adapter)?
        };
        Ok(Self {
            root,
            eligible: listing.paths.into_iter().collect(),
            excluded_by_policy: listing
                .rejected
                .into_iter()
                .filter_map(|(path, reason)| {
                    matches!(
                        reason,
                        Rejection::GitMetadata
                            | Rejection::SkippedDir
                            | Rejection::NestedRepository
                            | Rejection::SaceIgnored(_)
                            | Rejection::Ignored
                            | Rejection::StructuralDirectory(_)
                    )
                    .then_some(path)
                })
                .collect(),
            encodings,
        })
    }

    pub(super) fn excluded_by_policy(&self) -> &BTreeSet<String> {
        &self.excluded_by_policy
    }

    pub(super) fn source_len(&self, rel: &str) -> Result<Option<u64>, GitBridgeError> {
        if !self.eligible.contains(rel) {
            return Ok(None);
        }
        if file_source_len(self.root, rel)?.is_none() {
            return Ok(None);
        }
        std::fs::File::open(self.root.join(rel))
            .and_then(|file| self.encodings.for_path(rel).text_source_len(file))
            .map_err(|error| GitBridgeError::Io(format!("cannot inspect source {rel}: {error}")))
    }
}

/// Inspect an import-root-relative path without walking through a symlink.
fn file_source_len(root: &Path, rel: &str) -> Result<Option<u64>, GitBridgeError> {
    let path = Path::new(rel);
    sace_host::validate_lexical_path(path)?;
    let mut components = path.components().peekable();
    let mut current = root.to_path_buf();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return Err(GitBridgeError::Invalid(format!(
                "invalid source path: {rel}"
            )));
        };
        current.push(name);
        let metadata = match current.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                return Ok(None);
            }
            Err(error) => {
                return Err(GitBridgeError::Io(format!(
                    "cannot inspect source {rel}: {error}"
                )));
            }
        };
        if metadata.file_type().is_symlink() {
            return Ok(None);
        }
        if components.peek().is_none() {
            return Ok(metadata.is_file().then_some(metadata.len()));
        }
        if !metadata.is_dir() {
            return Ok(None);
        }
    }
    Ok(None)
}

/// Start with a small slab and grow after each successful analysis. Reserve room for results
/// retained by incremental linking and refuse before publishing if the working set cannot fit.
/// `source_len` returns `None` for paths excluded from analysis by source discovery.
pub(super) fn import_batches(
    paths: &[String],
    mut source_len: impl FnMut(&str) -> Result<Option<u64>, GitBridgeError>,
    mut import: impl FnMut(&[String], u64) -> Result<Snapshot, GitBridgeError>,
) -> Result<Snapshot, GitBridgeError> {
    let _offline = scope_default_batch_limit();
    let mut selected = Vec::new();
    let mut sizes = Vec::new();
    for path in paths {
        if let Some(size) = source_len(path)? {
            selected.push(path.clone());
            sizes.push(size);
        }
    }
    let mut planner = Planner::new(&selected);
    let mut output = Snapshot::default();
    let mut next = 0;
    while next < selected.len() {
        let end = planner.next_batch(&sizes[next..], &selected[next..])?;
        let slab = &selected[next..next + end];
        let batch = import(slab, planner.source_budget(slab)?)?;
        planner.record_batch(&batch, slab.len(), &selected[next])?;
        if next == 0 {
            output = batch;
        } else {
            append_records(&mut output.symbols, batch.symbols, "symbol")?;
            append_records(&mut output.containers, batch.containers, "container")?;
        }
        next += end;
    }
    if planner.batches > 1 {
        output.compute_id();
    }
    Ok(output)
}

fn append_records<T>(
    merged: &mut BTreeMap<String, T>,
    records: BTreeMap<String, T>,
    kind: &str,
) -> Result<(), GitBridgeError> {
    for (id, record) in records {
        match merged.entry(id) {
            Entry::Vacant(slot) => {
                slot.insert(record);
            }
            Entry::Occupied(slot) => {
                return Err(GitBridgeError::Adapter(format!(
                    "duplicate {kind} ID across source sync batches: {}",
                    slot.key()
                )));
            }
        }
    }
    Ok(())
}

struct Planner {
    target_bytes: u64,
    check_case_aliases_together: bool,
    expansion: u64,
    retained_bytes: u64,
    input_bytes: u64,
    batches: usize,
}

impl Planner {
    fn new(paths: &[String]) -> Self {
        // The adapter checks whether case-fold-equivalent paths share a physical file.
        // Keep this check intact on case-insensitive worktrees when the names collide.
        let check_case_aliases_together = paths
            .iter()
            .any(|path| path.as_bytes().iter().any(u8::is_ascii_uppercase))
            && {
                let mut folded = BTreeSet::new();
                paths
                    .iter()
                    .any(|path| !folded.insert(path.to_ascii_lowercase()))
            };
        Self {
            target_bytes: if check_case_aliases_together {
                u64::MAX
            } else {
                INITIAL_BATCH_BYTES
            },
            check_case_aliases_together,
            expansion: INITIAL_WORKING_SET_FACTOR,
            retained_bytes: 0,
            input_bytes: 0,
            batches: 0,
        }
    }
    fn next_batch(&mut self, sizes: &[u64], paths: &[String]) -> Result<usize, GitBridgeError> {
        let ceiling = batch_limit_bytes();
        let available = ceiling.saturating_sub(self.retained_bytes);
        let target = available.min(self.target_bytes);
        let mut work = 0_u64;
        self.input_bytes = 0;
        for (offset, (path, &bytes)) in paths.iter().zip(sizes).enumerate() {
            let estimated = bytes
                .saturating_mul(self.expansion)
                .saturating_add(PER_FILE_WORKING_SET_BYTES);
            if offset == 0 && estimated > available {
                return Err(budget_error(path, estimated, available));
            }
            if offset > 0 && work.saturating_add(estimated) > target {
                if self.check_case_aliases_together {
                    return Err(budget_error(
                        path,
                        work.saturating_add(estimated),
                        available,
                    ));
                }
                return Ok(offset);
            }
            work = work.saturating_add(estimated);
            self.input_bytes = self.input_bytes.saturating_add(bytes);
        }
        Ok(paths.len())
    }

    fn source_budget(&self, paths: &[String]) -> Result<u64, GitBridgeError> {
        let available = batch_limit_bytes().saturating_sub(self.retained_bytes);
        let overhead = (paths.len() as u64).saturating_mul(PER_FILE_WORKING_SET_BYTES);
        let expected = self
            .input_bytes
            .saturating_mul(self.expansion)
            .saturating_add(overhead);
        if expected > available {
            return Err(budget_error(&paths[0], expected, available));
        }
        Ok(available.saturating_sub(overhead) / self.expansion)
    }

    fn record_batch(
        &mut self,
        output: &Snapshot,
        files: usize,
        first_path: &str,
    ) -> Result<(), GitBridgeError> {
        let retained = snapshot_bytes(output).saturating_mul(OUTPUT_COPIES);
        let available = batch_limit_bytes().saturating_sub(self.retained_bytes);
        if retained > available || available == 0 {
            return Err(budget_error(first_path, retained.max(1), available));
        }
        self.retained_bytes = self.retained_bytes.saturating_add(retained);
        // Use the actual retained allocation for the next batch's expansion forecast. The
        // source-independent per-file allowance covers ordinary empty files and short metadata.
        if self.input_bytes > 0 {
            let allowance = (files as u64).saturating_mul(PER_FILE_WORKING_SET_BYTES);
            let ratio = retained
                .saturating_sub(allowance)
                .div_ceil(self.input_bytes);
            self.expansion = self.expansion.max(ratio);
        }
        self.target_bytes = self.target_bytes.saturating_mul(2).min(batch_limit_bytes());
        self.batches += 1;
        Ok(())
    }
}

fn budget_error(path: &str, wanted: u64, available: u64) -> GitBridgeError {
    GitBridgeError::Adapter(format!(
        "source sync memory budget: {path} needs approximately {wanted} bytes, with {available} available. No graph changes were published"
    ))
}

fn allocated_strings<const N: usize>(values: [&String; N]) -> u64 {
    values
        .into_iter()
        .map(|value| value.capacity() as u64)
        .sum()
}

fn entry_bytes<T>() -> u64 {
    // Allow for the inline value, map key, unused tree slots and allocator overhead.
    (size_of::<T>() as u64)
        .saturating_mul(2)
        .saturating_add(128)
}

fn snapshot_bytes(snapshot: &Snapshot) -> u64 {
    let symbol_bytes = snapshot.symbols.iter().map(|(key, symbol)| {
        entry_bytes::<SymbolVersion>()
            + allocated_strings([
                key,
                &symbol.symbol_id,
                &symbol.language,
                &symbol.kind,
                &symbol.display_name,
                &symbol.namespace,
                &symbol.container_id,
                &symbol.visibility,
                &symbol.body,
                &symbol.doc,
                &symbol.contract.contract_hash,
                &symbol.contract.language,
                &symbol.contract.surface,
                &symbol.body_hash,
                &symbol.version_hash,
                &symbol.body_commit,
                &symbol.meta_commit,
                &symbol.last_commit,
            ])
            + symbol
                .parent_id
                .as_ref()
                .map_or(0, |id| id.capacity() as u64)
            + symbol
                .refs
                .iter()
                .map(|edge| entry_bytes::<DependencyEdge>() + edge.to.capacity() as u64)
                .sum::<u64>()
    });
    let container_bytes = snapshot.containers.iter().map(|(key, container)| {
        entry_bytes::<Container>()
            + allocated_strings([
                key,
                &container.container_id,
                &container.language,
                &container.kind,
                &container.path_meta,
                &container.container_hash,
            ])
            + ((container.members.capacity() + container.external_imports.capacity())
                * size_of::<String>()) as u64
            + (container.dep_order.capacity() * size_of::<DepOrderEntry>()) as u64
            + container
                .members
                .iter()
                .chain(&container.external_imports)
                .map(|value| value.capacity() as u64)
                .sum::<u64>()
            + container
                .dep_order
                .iter()
                .map(|dep| dep.container_id.capacity() as u64)
                .sum::<u64>()
    });
    symbol_bytes
        .chain(container_bytes)
        .fold(0, u64::saturating_add)
}

#[cfg(test)]
mod tests {
    use super::{WorktreeSources, file_source_len, import_batches};
    use crate::plumbing::SliceIndex;
    use crate::{GitRev, GitSourceInventory, SyncOptions, git, sync_git_sources};
    use sace_engine::{MemoryStore, ObjectStore, RouterAdapter};
    use sace_host::{ScratchDir, sync_memory::scope_batch_limit};
    use sace_model::{Container, Snapshot};
    use std::cell::Cell;
    use std::io::Write as _;
    use std::rc::Rc;

    #[test]
    fn large_opaque_and_policy_ignored_inputs_keep_a_raw_git_revision() {
        let dir = ScratchDir::new("sace-import-opaque").unwrap();
        let root = dir.path();
        git(root, &["init", "-q", "--template="]).unwrap();
        git(root, &["config", "user.name", "SACE test"]).unwrap();
        git(root, &["config", "user.email", "test@example.invalid"]).unwrap();
        std::fs::write(root.join(".saceignore"), "/large-ignored.ts\n").unwrap();
        git(root, &["add", "--", ".saceignore"]).unwrap();
        git(root, &["commit", "-qm", "base"]).unwrap();
        let from = git(root, &["rev-parse", "HEAD"]).unwrap().trim().to_owned();
        let paths = ["large-opaque.ts".to_owned(), "large-ignored.ts".to_owned()];
        let chunk = vec![b'a'; 1024 * 1024];
        for path in &paths {
            let mut source = std::fs::File::create(root.join(path)).unwrap();
            for _ in 0..20 {
                source.write_all(&chunk).unwrap();
            }
            if path == "large-opaque.ts" {
                source.write_all(&[0]).unwrap();
            }
        }
        git(root, &["add", "-f", "--", &paths[0], &paths[1]]).unwrap();
        git(root, &["commit", "-qm", "raw source only"]).unwrap();
        let to = git(root, &["rev-parse", "HEAD"]).unwrap().trim().to_owned();
        let sources = WorktreeSources::new(root, &paths).unwrap();
        let _budget = scope_batch_limit(|| 128 * 1024 * 1024);
        import_batches(
            &paths,
            |path| sources.source_len(path),
            |_, _| panic!("opaque and ignored files must not reach the analyzer"),
        )
        .unwrap();

        let index = SliceIndex::new(root, "", &to).unwrap();
        let ignored = index.ignored_import_paths(&paths).unwrap();
        assert_eq!(ignored, [paths[1].clone()].into_iter().collect());
        assert_eq!(index.import_source_len(&paths[0]).unwrap(), None);
        for index in [None, Some(&index)] {
            let (mut store, head) = MemoryStore::init_with_root(Snapshot::default(), "main");
            store.record_git_sha(&from, &head).unwrap();
            store
                .record_git_checkout_provenance(&head, &from, "")
                .unwrap();
            let report = sync_git_sources(
                &mut store,
                &RouterAdapter::new(),
                (root, index),
                &from,
                Some(&to),
                "main",
                None,
                SyncOptions::default(),
            )
            .unwrap();
            let landed = report.commit.unwrap();
            assert_ne!(landed.commit_id, head);
            assert!(landed.written_symbols.is_empty());
            assert_eq!(store.get_ref("main").unwrap(), landed.commit_id);
            assert_eq!(store.get_git_ref_cursor("main").unwrap().unwrap().0, to);
        }
        let inventory = GitSourceInventory::read(root, &GitRev::new(&to).unwrap()).unwrap();
        for (path, size) in paths.iter().zip([20 * 1024 * 1024 + 1, 20 * 1024 * 1024]) {
            assert_eq!(
                inventory
                    .write_blob(root, path.as_bytes(), size, &mut std::io::sink())
                    .unwrap(),
                size
            );
        }
    }

    #[test]
    fn slabs_grow_and_retain_every_admitted_record() {
        let paths: Vec<String> = (0..8).map(|index| format!("{index}.ts")).collect();
        let metadata_calls = Cell::new(0);
        let mut sizes = Vec::new();
        let output = import_batches(
            &paths,
            |_| {
                metadata_calls.set(metadata_calls.get() + 1);
                Ok(Some(48 * 1024))
            },
            |paths, _| {
                sizes.push(paths.len());
                let mut snapshot = Snapshot::default();
                for path in paths {
                    let container = Container::new(path, "ts", "file", path, true);
                    snapshot.containers.insert(path.clone(), container);
                }
                Ok(snapshot)
            },
        )
        .unwrap();
        assert_eq!(sizes, vec![2, 5, 1]);
        assert_eq!(metadata_calls.get(), paths.len());
        assert_eq!(output.containers.len(), paths.len());
        assert!(!output.snapshot_id.is_empty());
    }

    #[test]
    fn case_aliases_use_one_adapter_call_even_if_the_slab_target_would_split_them() {
        let paths = ["Z.ts".into(), "something.ts".into(), "z.ts".into()];
        let mut calls = 0;
        import_batches(
            &paths,
            |_| Ok(Some(128 * 1024)),
            |batch, _| {
                calls += 1;
                assert_eq!(batch, paths);
                Ok(Snapshot::default())
            },
        )
        .unwrap();
        assert_eq!(calls, 1);
    }

    #[test]
    fn duplicate_identity_across_batches_is_visible() {
        let failure = import_batches(
            &["a.ts".into(), "b.ts".into()],
            |_| Ok(Some(128 * 1024)),
            |paths, _| {
                let mut snapshot = Snapshot::default();
                let container = Container::new("same", "ts", "file", &paths[0], true);
                snapshot.containers.insert("same".into(), container);
                Ok(snapshot)
            },
        )
        .unwrap_err();
        assert!(failure.to_string().contains("duplicate container ID"));
    }

    #[test]
    fn refuses_a_large_input_before_parsing() {
        let _scope = scope_batch_limit(|| 2 * 1024 * 1024);
        let failure = import_batches(
            &["large.ts".into()],
            |_| Ok(Some(4 * 1024 * 1024)),
            |_, _| panic!("the parser must not receive a file over budget"),
        )
        .unwrap_err();
        assert!(failure.to_string().contains("large.ts"));
        assert!(failure.to_string().contains("memory budget"));
    }

    #[test]
    fn refuses_oversized_retained_output_and_checks_live_pressure_after_parsing() {
        let budget = Rc::new(Cell::new(128 * 1024));
        let reading = Rc::clone(&budget);
        let _scope = scope_batch_limit(move || reading.get());
        let paths = &["a.ts".into()];
        let err = import_batches(
            paths,
            |_| Ok(Some(2)),
            |_, _| {
                let mut snapshot = Snapshot::default();
                let mut container = Container::new("a", "ts", "file", "a.ts", true);
                container.external_imports.push("x".repeat(128 * 1024));
                snapshot.containers.insert("a".into(), container);
                Ok(snapshot)
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("memory budget"));

        let err = import_batches(
            paths,
            |_| Ok(Some(2)),
            |_, _| {
                budget.set(0);
                Ok(Snapshot::default())
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("0 available"));
    }

    #[test]
    fn file_size_follows_normal_components_and_rejects_parent_paths() {
        let dir = ScratchDir::new("sace-import-sizing").unwrap();
        std::fs::write(dir.path().join("source.txt"), "hello").unwrap();
        assert_eq!(file_source_len(dir.path(), "source.txt").unwrap(), Some(5));
        assert_eq!(file_source_len(dir.path(), "absent.txt").unwrap(), None);
        assert!(file_source_len(dir.path(), "../outside.txt").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn preflight_ignores_regular_and_directory_link_targets() {
        let dir = ScratchDir::new("sace-import-sizing").unwrap();
        let outside = ScratchDir::new("sace-import-other").unwrap();
        let source = outside.path().join("source.txt");
        std::fs::write(&source, "hello").unwrap();
        sace_host::link_any(&source, &dir.path().join("file")).unwrap();
        sace_host::link_any(outside.path(), &dir.path().join("dir")).unwrap();
        assert_eq!(file_source_len(dir.path(), "file").unwrap(), None);
        assert_eq!(file_source_len(dir.path(), "dir/source.txt").unwrap(), None);
    }
}

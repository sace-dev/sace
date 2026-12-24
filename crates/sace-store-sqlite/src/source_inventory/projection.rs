//! Materialize an authored graph delta against the immutable source at its CAS parent.

use super::layout::{patch_lines, reads_alike};
use super::{
    SourceChange, SourceInput, SourceKind, SourceStatus,
    queries::{read_source_in, record_at},
};
use crate::SqliteStore;
use rusqlite::Connection;
use sace_engine::commit::StagedSourceWrite;
use sace_engine::slice::{MemberIndex, native_projected_segments, splice_projection};
use sace_engine::{DeltaCommit, LanguageAdapter, SplicePolicy, StoreError, TxHandle};
use sace_host::{SOURCE_ENCODINGS_MAX_BYTES, SOURCE_ENCODINGS_PATH, SourceEncodings};
use sace_model::{Container, ContainerId, ProjectedContainer, Snapshot, SymbolId, SymbolVersion};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;

impl SqliteStore {
    pub(crate) fn os_source_text_matches(
        &self,
        commit: &str,
        path: &str,
        text: &str,
    ) -> Result<bool, StoreError> {
        let conn = self.read_conn();
        super::require_revision(&conn, commit)?;
        let Some(record) = record_at(&conn, commit, path.as_bytes())? else {
            return Ok(false);
        };
        if !matches!(record.kind, SourceKind::File { .. }) || record.status != SourceStatus::Indexed
        {
            return Ok(false);
        }
        let encoding = read_encodings(&conn, commit)?.for_path(path);
        let len = encoding
            .encoded_len(text)
            .map_err(|err| cannot_publish(path, err))? as u64;
        if record.size != Some(len) {
            return Ok(false);
        }
        let bytes = encoding
            .encode(text.to_owned())
            .map_err(|err| cannot_publish(path, err))?;
        Ok(read_source_in(&conn, commit, path.as_bytes(), len)? == bytes)
    }
}

pub(super) struct Projection<'a> {
    pub(super) conn: &'a Connection,
    pub(super) commit: &'a str,
    pub(super) adapter: &'a dyn LanguageAdapter,
    pub(super) encodings: &'a SourceEncodings,
}

impl Projection<'_> {
    pub(super) fn plan(
        &self,
        delta: DeltaCommit<'_>,
        tx: &TxHandle,
        indexed_parent: &str,
        previous_writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> Result<BTreeMap<String, SourceChange>, StoreError> {
        let (candidates, base, next) =
            source_slices(self.conn, delta, tx, indexed_parent, previous_writes)?;
        self.paths(delta.parent_snapshot_id, &candidates, &base, &next, tx)
    }

    fn paths(
        &self,
        parent_snapshot: &str,
        candidates: &BTreeSet<ContainerId>,
        base: &Snapshot,
        next: &Snapshot,
        tx: &TxHandle,
    ) -> Result<BTreeMap<String, SourceChange>, StoreError> {
        let base_index = MemberIndex::new(base);
        let next_index = MemberIndex::new(next);
        let covered_paths = candidates
            .iter()
            .filter_map(|id| base.containers.get(id))
            .map(|container| container.path_meta.clone())
            .collect();
        let owners =
            SqliteStore::container_ids_for_paths_at(self.conn, parent_snapshot, &covered_paths)?;
        let mut removed = BTreeSet::new();
        let mut writes = BTreeMap::new();
        let mut explicit_seen = BTreeSet::new();
        for cid in candidates {
            let before = base.containers.get(cid);
            let after = next.containers.get(cid);
            if let Some(before) = before {
                if owners
                    .get(&before.path_meta)
                    .is_some_and(|ids| ids.iter().any(|owner| owner != cid))
                {
                    return Err(cannot_publish(
                        &before.path_meta,
                        "multiple containers own the recorded file",
                    ));
                }
                if after.is_none_or(|after| after.path_meta != before.path_meta) {
                    self.existing_file(&before.path_meta)?;
                    removed.insert(before.path_meta.clone());
                }
            }
            let Some(after) = after else { continue };
            let after_proj = next_index
                .project(self.adapter, cid)
                .map_err(|err| cannot_publish(&after.path_meta, err))?;
            let target = projected_text(&after_proj, &after.path_meta)?;
            let write = if let Some(exact) = tx.staged_source_writes.get(&after.path_meta) {
                if &exact.container_id != cid {
                    return Err(cannot_publish(
                        &after.path_meta,
                        "the staged whole-file owner changed",
                    ));
                }
                explicit_seen.insert(after.path_meta.as_str());
                self.explicit_file(after, &after_proj, before.is_some(), exact)?
            } else if let Some(before) = before {
                let base_proj = base_index
                    .project(self.adapter, cid)
                    .map_err(|err| cannot_publish(&before.path_meta, err))?;
                let prior = projected_text(&base_proj, &before.path_meta)?;
                if prior == target && before.path_meta == after.path_meta {
                    continue;
                }
                self.rewrite(
                    (&before.path_meta, &base_proj),
                    (&after.path_meta, &after_proj),
                    &after.language,
                )?
            } else {
                let bytes = self
                    .encodings
                    .for_path(&after.path_meta)
                    .encode(target.to_owned())
                    .map_err(|err| cannot_publish(&after.path_meta, err))?;
                file_input(&after.path_meta, false, bytes)?
            };
            let same_path = before.is_some_and(|before| before.path_meta == after.path_meta);
            if writes
                .insert(after.path_meta.clone(), (write, same_path))
                .is_some()
            {
                return Err(cannot_publish(
                    &after.path_meta,
                    "multiple containers project this file",
                ));
            }
        }

        if let Some(path) = tx
            .staged_source_writes
            .keys()
            .find(|path| !explicit_seen.contains(path.as_str()))
        {
            return Err(cannot_publish(
                path,
                "the staged whole-file path was moved or deleted",
            ));
        }
        let mut result = BTreeMap::new();
        for (path, (write, same_path)) in writes {
            validate_source_path(&path)?;
            if let Some(existing) = record_at(self.conn, self.commit, path.as_bytes())?
                && !removed.contains(&path)
                && !same_path
            {
                return Err(cannot_publish(
                    &path,
                    format!(
                        "destination is already {:?} in the source inventory",
                        existing.kind
                    ),
                ));
            }
            self.add_parent_directories(&path, &removed, &mut result)?;
            result.insert(path, SourceChange::Upsert(write));
        }
        for path in removed {
            validate_source_path(&path)?;
            let entry = result.entry(path.clone());
            entry.or_insert_with(|| SourceChange::Remove(path.into_bytes()));
        }
        Ok(result)
    }

    /// The bytes of a staged whole-file write, with the later edits of its transaction in them.
    fn explicit_file(
        &self,
        container: &Container,
        after: &ProjectedContainer,
        previously_indexed: bool,
        write: &StagedSourceWrite,
    ) -> Result<SourceInput, StoreError> {
        // @sace-calls edited_content
        let path = container.path_meta.as_str();
        let target = projected_text(after, path)?;
        let as_staged = sace_model::sha256_hex(target.as_bytes()) == write.projection_hash;
        let base_is_current = self.same_record(path, &write.base_commit)?;
        // Without a concurrent change of the file, only this transaction can have changed its
        // projection.
        let own_edits = write.projection.as_ref().filter(|_| base_is_current);
        let content = match own_edits {
            _ if as_staged => write.content.clone(),
            Some(before) => self.edited_content(container, (before, after), write)?,
            None => {
                return Err(cannot_publish(
                    path,
                    "the staged whole-file projection changed; stage the accepted bytes again",
                ));
            }
        };
        let executable = if previously_indexed {
            self.existing_file(path)?
        } else {
            false
        };
        if !base_is_current {
            return Err(cannot_publish(
                path,
                "the exact base file changed concurrently",
            ));
        }
        let bytes = self
            .encodings
            .for_path(path)
            .encode(content)
            .map_err(|err| cannot_publish(path, err))?;
        file_input(path, executable, bytes)
    }

    /// Whether the file at `path` is the one that `base_commit` has.
    fn same_record(&self, path: &str, base_commit: &str) -> Result<bool, StoreError> {
        if base_commit == self.commit {
            return Ok(true);
        }
        super::require_revision(self.conn, base_commit)?;
        let prior = record_at(self.conn, base_commit, path.as_bytes())?;
        Ok(prior == record_at(self.conn, self.commit, path.as_bytes())?)
    }

    /// The staged content of `write` with the change from `before`, the projection it was
    /// staged with, to `after`.
    fn edited_content(
        &self,
        container: &Container,
        (before, after): (&ProjectedContainer, &ProjectedContainer),
        write: &StagedSourceWrite,
    ) -> Result<String, StoreError> {
        let path = container.path_meta.as_str();
        if write.is_projection() {
            return projected_text(after, path).map(str::to_owned);
        }
        let language = &container.language;
        self.splice(path, path, before, after, language, &write.content)
    }

    fn existing_file(&self, path: &str) -> Result<bool, StoreError> {
        let existing = record_at(self.conn, self.commit, path.as_bytes())?
            .ok_or_else(|| cannot_publish(path, "indexed file has no prior byte revision"))?;
        if let SourceKind::File { executable } = existing.kind
            && existing.status == SourceStatus::Indexed
            && existing.blob_id.is_some()
        {
            Ok(executable)
        } else {
            Err(cannot_publish(
                path,
                "indexed file is not a captured regular source file",
            ))
        }
    }

    fn rewrite(
        &self,
        (old_path, before): (&str, &ProjectedContainer),
        (new_path, after): (&str, &ProjectedContainer),
        language: &str,
    ) -> Result<SourceInput, StoreError> {
        let executable = self.existing_file(old_path)?;
        let before_encoding = self.encodings.for_path(old_path);
        let after_encoding = self.encodings.for_path(new_path);
        let bytes = read_source_in(self.conn, self.commit, old_path.as_bytes(), u64::MAX)?;
        let text = before_encoding
            .decode(bytes)
            .map_err(|err| cannot_publish(old_path, err))?;
        if before_encoding != after_encoding {
            let round_trip = before_encoding
                .encode(text.clone())
                .map_err(|err| cannot_publish(old_path, err))?;
            if after_encoding.decode(round_trip).ok().as_deref() != Some(text.as_str()) {
                return Err(cannot_publish(
                    new_path,
                    "move changes the file's declared encoding",
                ));
            }
        }
        let prior = projected_text(before, old_path)?;
        let target = projected_text(after, new_path)?;
        let next = if prior == target {
            text
        } else {
            self.splice(old_path, new_path, before, after, language, &text)?
        };
        let encoded = after_encoding
            .encode(next)
            .map_err(|err| cannot_publish(new_path, err))?;
        file_input(new_path, executable, encoded)
    }

    fn splice(
        &self,
        old_path: &str,
        new_path: &str,
        before: &ProjectedContainer,
        after: &ProjectedContainer,
        language: &str,
        text: &str,
    ) -> Result<String, StoreError> {
        // A file that is its own projection becomes the next one, whatever changed.
        if projected_text(before, old_path)? == text {
            return projected_text(after, new_path).map(str::to_owned);
        }
        // The stored symbols can have another layout than the file. An edit of some lines leaves
        // the others as they are, if the file then reads as the edited symbols do.
        // @sace-calls patch_lines
        // @sace-calls reads_alike
        let wanted = projected_text(after, new_path)?;
        if let Some(next) = patch_lines(text, projected_text(before, old_path)?, wanted)
            && reads_alike(self.adapter, new_path, &next, wanted)
        {
            return Ok(next);
        }
        if self.adapter.splice_policy(language) != SplicePolicy::WholeProjection
            && let Some((base, target)) = native_projected_segments(before, old_path)
                .zip(native_projected_segments(after, new_path))
            && let Some(spliced) = splice_projection(text, &base, &target)
        {
            return Ok(spliced);
        }
        let before = projected_text(before, old_path)?;
        let after = projected_text(after, new_path)?;
        if before == text || after == text {
            return Ok(after.to_owned());
        }
        if match_line_endings(before, text) == text {
            return Ok(match_line_endings(after, text));
        }
        Err(cannot_publish(
            old_path,
            "the adapter projection cannot be spliced without replacing untouched source bytes",
        ))
    }

    fn add_parent_directories(
        &self,
        path: &str,
        removed: &BTreeSet<String>,
        result: &mut BTreeMap<String, SourceChange>,
    ) -> Result<(), StoreError> {
        for (i, _) in path.match_indices('/') {
            let dir = &path[..i];
            if let Some(SourceChange::Upsert(entry)) = result.get(dir)
                && entry.kind != SourceKind::Directory
            {
                return Err(cannot_publish(
                    path,
                    format!("{dir:?} is also a file in this commit"),
                ));
            }
            match record_at(self.conn, self.commit, dir.as_bytes())? {
                Some(entry)
                    if entry.kind == SourceKind::Directory
                        && entry.status == SourceStatus::Directory => {}
                existing if existing.is_none() || removed.contains(dir) => {
                    result.entry(dir.to_owned()).or_insert_with(|| {
                        SourceChange::Upsert(SourceInput {
                            path: dir.as_bytes().to_vec(),
                            kind: SourceKind::Directory,
                            size: None,
                            status: SourceStatus::Directory,
                            reason: None,
                            content: None,
                        })
                    });
                }
                _ => {
                    return Err(cannot_publish(
                        path,
                        format!("{dir:?} is not an available source directory"),
                    ));
                }
            }
        }
        Ok(())
    }
}

pub(super) fn read_encodings(
    conn: &Connection,
    commit: &str,
) -> Result<SourceEncodings, StoreError> {
    let path = SOURCE_ENCODINGS_PATH.as_bytes();
    if record_at(conn, commit, path)?.is_none() {
        return Ok(SourceEncodings::default());
    }
    let bytes = read_source_in(conn, commit, path, SOURCE_ENCODINGS_MAX_BYTES)?;
    SourceEncodings::from_bytes(&bytes).map_err(|err| cannot_publish(SOURCE_ENCODINGS_PATH, err))
}

fn validate_source_path(path: &str) -> Result<(), StoreError> {
    sace_engine::validate_container_path(path).map_err(|err| cannot_publish(path, err))?;
    if path == SOURCE_ENCODINGS_PATH {
        return Err(cannot_publish(
            path,
            "encoding policy changes require a source refresh",
        ));
    }
    Ok(())
}

fn projection_callers(
    conn: &Connection,
    snapshot: &str,
    indexed_parent: &str,
    previous_writes: &BTreeMap<SymbolId, SymbolVersion>,
    targets: &BTreeSet<SymbolId>,
) -> Result<BTreeSet<ContainerId>, StoreError> {
    if let Some(callers) =
        SqliteStore::indexed_reverse_calling_containers_at(conn, snapshot, targets)?
    {
        return Ok(callers);
    }

    // An intermediate grouped revision has no HEAD index. Its potential callers are the
    // indexed parent's callers plus symbols written by the earlier steps.
    let symbols = if let Some(index) = SqliteStore::head_idx(conn, indexed_parent)? {
        let mut callers: BTreeSet<_> = previous_writes.keys().cloned().collect();
        for target in targets {
            callers.extend(SqliteStore::head_callers(conn, &index, target)?);
        }
        SqliteStore::symbols_at(conn, snapshot, &callers)?
    } else {
        SqliteStore::load_snapshot_at(conn, snapshot)?.symbols
    };
    Ok(symbols
        .into_values()
        .filter(|symbol| {
            symbol.alive
                && (symbol
                    .parent_id
                    .as_ref()
                    .is_some_and(|id| targets.contains(id))
                    || symbol
                        .refs
                        .iter()
                        .any(|edge| edge.kind.is_resolved() && targets.contains(&edge.to)))
        })
        .map(|symbol| symbol.container_id)
        .collect())
}

fn file_input(path: &str, executable: bool, bytes: Vec<u8>) -> Result<SourceInput, StoreError> {
    if bytes.contains(&0) {
        return Err(cannot_publish(path, "edited source contains a NUL byte"));
    }
    Ok(SourceInput {
        path: path.as_bytes().to_vec(),
        kind: SourceKind::File { executable },
        size: Some(bytes.len() as u64),
        status: SourceStatus::Indexed,
        reason: None,
        content: Some(Box::new(Cursor::new(bytes))),
    })
}

fn projected_text<'a>(
    projection: &'a ProjectedContainer,
    path: &str,
) -> Result<&'a str, StoreError> {
    if projection.files.len() != 1 {
        return Err(cannot_publish(
            path,
            "the adapter produces multiple files for this container",
        ));
    }
    projection
        .files
        .get(path)
        .map(String::as_str)
        .ok_or_else(|| cannot_publish(path, "the adapter projects to a different path"))
}

fn match_line_endings(text: &str, base: &str) -> String {
    if !base.contains('\n') || !(base.contains('\r') || text.contains('\r')) {
        return text.to_owned();
    }
    let crlf = base.matches("\r\n").count();
    if base.matches('\r').count() != crlf || crlf > 0 && base.matches('\n').count() != crlf {
        return text.to_owned();
    }
    let normalized = text.replace("\r\n", "\n");
    if crlf == 0 {
        normalized
    } else {
        normalized.replace('\n', "\r\n")
    }
}

pub(super) fn cannot_publish(path: &str, error: impl std::fmt::Display) -> StoreError {
    StoreError::SourceProjection {
        path: path.to_owned(),
        reason: error.to_string(),
    }
}

fn source_slices(
    conn: &Connection,
    delta: DeltaCommit<'_>,
    tx: &TxHandle,
    indexed_parent: &str,
    previous_writes: &BTreeMap<SymbolId, SymbolVersion>,
) -> Result<(BTreeSet<ContainerId>, Snapshot, Snapshot), StoreError> {
    let snapshot = delta.parent_snapshot_id;
    let ids = delta.delta_symbols.keys().cloned().collect();
    let before_symbols = SqliteStore::symbols_at(conn, snapshot, &ids)?;
    let mut candidates: BTreeSet<ContainerId> = delta
        .delta_containers
        .keys()
        .chain(delta.deleted_containers)
        .cloned()
        .collect();
    candidates.extend(
        delta
            .delta_symbols
            .values()
            .chain(before_symbols.values())
            .map(|symbol| symbol.container_id.clone()),
    );
    candidates.extend(
        tx.staged_source_writes
            .values()
            .map(|write| write.container_id.clone()),
    );
    include_projection_dependents(
        conn,
        delta,
        &before_symbols,
        indexed_parent,
        previous_writes,
        &mut candidates,
    )?;
    let mut before = SqliteStore::container_slice_at(conn, snapshot, &candidates)?;
    let mut dependencies: BTreeSet<ContainerId> = before
        .containers
        .values()
        .chain(delta.delta_containers.values())
        .flat_map(|container| {
            container
                .dep_order
                .iter()
                .map(|dep| dep.container_id.clone())
        })
        .collect();
    let refs = before
        .symbols
        .values()
        .chain(delta.delta_symbols.values())
        .flat_map(|symbol| symbol.refs.iter().filter(|edge| edge.kind.is_resolved()))
        .map(|edge| edge.to.clone())
        .collect();
    let referenced = SqliteStore::symbols_at(conn, snapshot, &refs)?;
    dependencies.extend(
        referenced
            .values()
            .map(|symbol| symbol.container_id.clone()),
    );
    dependencies.retain(|id| !before.containers.contains_key(id));
    before
        .containers
        .extend(SqliteStore::containers_at(conn, snapshot, &dependencies)?);
    before.symbols.extend(referenced);
    let mut after = before.clone();
    after.containers.extend(delta.delta_containers.clone());
    after.symbols.extend(delta.delta_symbols.clone());
    after
        .containers
        .retain(|id, _| !delta.deleted_containers.contains(id));
    Ok((candidates, before, after))
}

fn include_projection_dependents(
    conn: &Connection,
    delta: DeltaCommit<'_>,
    before_symbols: &BTreeMap<String, SymbolVersion>,
    indexed_parent: &str,
    previous_writes: &BTreeMap<SymbolId, SymbolVersion>,
    candidates: &mut BTreeSet<ContainerId>,
) -> Result<(), StoreError> {
    let snapshot = delta.parent_snapshot_id;
    let mut relocated = delta.deleted_containers.clone();
    let container_ids = delta.delta_containers.keys().cloned().collect();
    for (id, before) in SqliteStore::containers_at(conn, snapshot, &container_ids)? {
        if delta
            .delta_containers
            .get(&id)
            .is_some_and(|after| before.path_meta != after.path_meta)
        {
            relocated.insert(id);
        }
    }
    let mut targets: BTreeSet<_> = before_symbols
        .iter()
        .filter(|(id, before)| {
            delta.delta_symbols.get(*id).is_some_and(|after| {
                before.display_name != after.display_name
                    || before.namespace != after.namespace
                    || before.container_id != after.container_id
                    || before.alive != after.alive
            })
        })
        .map(|(id, _)| id.clone())
        .collect();
    if !relocated.is_empty() {
        for id in &relocated {
            targets.extend(
                SqliteStore::container_members_at(conn, snapshot, id)?
                    .into_iter()
                    .map(|symbol| symbol.symbol_id),
            );
        }
        candidates.extend(
            SqliteStore::list_containers_at(conn, snapshot, "")?
                .into_iter()
                .filter(|container| {
                    container
                        .dep_order
                        .iter()
                        .any(|dep| relocated.contains(&dep.container_id))
                })
                .map(|container| container.container_id),
        );
    }
    if !targets.is_empty() {
        candidates.extend(projection_callers(
            conn,
            snapshot,
            indexed_parent,
            previous_writes,
            &targets,
        )?);
    }
    Ok(())
}

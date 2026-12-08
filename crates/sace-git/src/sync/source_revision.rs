use crate::{GitBridgeError, GitRev, GitSourceInventory, GitSourceMode, git_bytes};
use sace_engine::store::GitSyncLanding;
use sace_engine::{ObjectStore, StoreError};
use sace_host::SourceEncodings;
use sace_model::Commit;
use std::collections::BTreeSet;
use std::path::Path;

#[derive(Default)]
pub(super) struct LinkChanges {
    pub(super) changed: bool,
    pub(super) replacements: BTreeSet<String>,
}

pub(super) fn link_changes(
    repo: &Path,
    from: &str,
    to: Option<&str>,
    paths: &[String],
) -> Result<LinkChanges, GitBridgeError> {
    let mut result = LinkChanges::default();
    if paths.is_empty() {
        return Ok(result);
    }
    let mut args = vec!["diff", "--raw", "-z", "--relative", "--no-renames", from];
    args.extend(to);
    let changes = git_bytes(repo, &args)?;
    let mut fields = changes.split(|byte| *byte == 0);
    while let (Some(header), Some(path)) = (fields.next(), fields.next()) {
        let mut columns = header
            .strip_prefix(b":")
            .unwrap_or_default()
            .split(|byte| *byte == b' ');
        let was_link = columns.next() == Some(b"120000");
        let is_link = columns.next() == Some(b"120000");
        result.changed |= was_link || is_link;
        if is_link
            && !was_link
            && let Ok(path) = std::str::from_utf8(path)
        {
            result.replacements.insert(path.to_owned());
        }
    }
    if to.is_none() {
        result.replacements.extend(
            paths
                .iter()
                .filter(|path| {
                    repo.join(path)
                        .symlink_metadata()
                        .is_ok_and(|metadata| metadata.is_symlink())
                })
                .cloned(),
        );
        result.changed |= !result.replacements.is_empty();
    }
    Ok(result)
}

pub(super) fn encoding_changes(
    repo: &Path,
    import_root: &Path,
    from: &str,
    to: Option<&str>,
) -> Result<BTreeSet<String>, GitBridgeError> {
    let read = |sha: &str| {
        let inventory = GitSourceInventory::read(repo, &GitRev::new(sha)?)?;
        let Some(entry) = inventory
            .entries
            .get(sace_host::SOURCE_ENCODINGS_PATH.as_bytes())
        else {
            return Ok(SourceEncodings::default());
        };
        if !matches!(entry.mode, GitSourceMode::File { .. }) {
            return Err(GitBridgeError::Invalid(format!(
                "{} must be a regular file",
                sace_host::SOURCE_ENCODINGS_PATH
            )));
        }
        let bytes = entry.read_blob(repo, sace_host::SOURCE_ENCODINGS_MAX_BYTES)?;
        SourceEncodings::from_bytes(&bytes).map_err(GitBridgeError::Adapter)
    };
    let previous = read(from)?;
    let next = if let Some(sha) = to {
        read(sha)?
    } else {
        SourceEncodings::load(import_root).map_err(GitBridgeError::Adapter)?
    };
    Ok(previous
        .paths()
        .chain(next.paths())
        .filter(|path| previous.for_path(path) != next.for_path(path))
        .map(str::to_owned)
        .collect())
}

/// Give changed raw-only Git revisions an immutable source address, even when the
/// symbol graph is unchanged. The new commit intentionally shares its snapshot.
pub(super) fn commit_source_revision(
    store: &mut dyn ObjectStore,
    expected: &Commit,
    target_ref: &str,
    from_sha: &str,
    to_sha: Option<&str>,
    prefix: Option<&str>,
) -> Result<Option<Commit>, GitBridgeError> {
    let Some(sha) = to_sha else {
        return Ok(None);
    };
    if sha == from_sha
        && store
            .get_git_ref_cursor(target_ref)?
            .is_some_and(|(cursor_sha, cursor_id)| {
                cursor_sha == sha && cursor_id == expected.commit_id
            })
        && store.resolve_git_sha(sha)?.as_ref() == Some(&expected.commit_id)
    {
        match store.get_ref(target_ref) {
            Ok(head) if head == expected.commit_id => return Ok(None),
            Ok(_) | Err(StoreError::RefNotFound(_)) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let has_pinned_sources = prefix.is_some()
        || store
            .git_checkout_provenance(&expected.commit_id)?
            .is_some()
        || store.git_shas_for_commit(&expected.commit_id)?.len() == 1;
    let commit = (sha != from_sha && has_pinned_sources).then(|| {
        Commit::new(
            vec![expected.commit_id.clone()],
            expected.snapshot_id.clone(),
            format!("git-sync:{sha}"),
            expected.seq + 1,
            BTreeSet::new(),
        )
    });
    let id = if let Some(commit) = &commit {
        store.put_commit(commit.clone())?
    } else {
        expected.commit_id.clone()
    };
    let landing = GitSyncLanding::Ref {
        ref_name: target_ref,
        expected: Some(&expected.commit_id),
        commit_id: &id,
    };
    if let Some(prefix) = prefix {
        store.commit_git_sync_with_checkout(landing, sha, Some(prefix))?;
    } else {
        store.commit_git_sync(landing, sha)?;
    }
    Ok(commit)
}

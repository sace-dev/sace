//! Build the filesystem view needed by adapters that opt into indexed imports.

use crate::{
    GitBridgeError, GitRev, GitSourceInventory, GitSourceMode, git, git_command, git_ok, pr,
    validate_export_path,
};
use sace_engine::LanguageAdapter;
use sace_host::{PathResolution, SOURCE_ENCODINGS_PATH, ScratchDir, sync_memory};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};

pub(super) struct SparseCheckout {
    root: PathBuf,
    _scratch: ScratchDir,
}

impl SparseCheckout {
    pub(super) fn root(&self) -> &Path {
        &self.root
    }

    pub(super) fn prepare(
        repo: &Path,
        revision: &str,
        prefix: &str,
        changed: &[String],
        adapter: &dyn LanguageAdapter,
    ) -> Option<(Self, GitSourceInventory)> {
        let start = crate::plumbing::phase_start();
        let result = match Self::create(repo, revision, prefix, changed, adapter) {
            Ok(result) => result,
            Err(error) => {
                if start.is_some() {
                    eprintln!("sace_git sparse_sync_fallback={}", fallback_reason(&error));
                }
                return None;
            }
        };
        crate::plumbing::phase("sparse_sync_checkout", start);
        Some(result)
    }

    fn create(
        repo: &Path,
        revision: &str,
        prefix: &str,
        changed: &[String],
        adapter: &dyn LanguageAdapter,
    ) -> Result<(Self, GitSourceInventory), GitBridgeError> {
        let top = PathBuf::from(pr::git_line(repo, &["rev-parse", "--show-toplevel"])?);
        check_checkout_config(&top)?;
        let mut inventory = GitSourceInventory::read_at(repo, &GitRev::new(revision)?, "")?;
        if let Some(directory) = prefix.strip_suffix('/')
            && !inventory
                .entries
                .get(directory.as_bytes())
                .is_some_and(|entry| entry.mode == GitSourceMode::Directory)
        {
            return Err(ineligible("registered directory is absent from the pin"));
        }
        let targets = inventory.read_link_targets(repo, sync_memory::batch_limit_bytes())?;
        let selection = select(&inventory, prefix, changed, adapter, &targets)?;
        let scratch = ScratchDir::create_in(repo, ".sace-sync")?;
        let tree = scratch.path().join("tree");
        fs::create_dir(&tree)?;
        let object_format = if inventory.git_sha.len() == 64 {
            "--object-format=sha256"
        } else {
            "--object-format=sha1"
        };
        git(&tree, &["init", "-q", "--template=", object_format])?;
        if let Some(symlinks) = config_bool(repo, "core.symlinks") {
            git(
                &tree,
                &[
                    "config",
                    "core.symlinks",
                    if symlinks { "true" } else { "false" },
                ],
            )?;
        }

        let private_index = tree.join(".git/index");
        let mut read = git_command(&top);
        read.env("GIT_INDEX_FILE", &private_index).args([
            "-c",
            "core.sparseCheckout=false",
            "-c",
            "core.splitIndex=false",
            "read-tree",
            &inventory.git_sha,
        ]);
        pr::run_bridge_command(read, "read the pinned Git tree into a private index")?;

        if !selection.files.is_empty() {
            let requests = scratch.path().join("paths");
            {
                let mut input = File::create_new(&requests)?;
                for path in &selection.files {
                    input.write_all(path.as_bytes())?;
                    input.write_all(&[0])?;
                }
            }
            // A custom smudge driver can observe the checkout directory. Only the complete
            // checkout preserves that context. Git's built-in byte conversion is still used
            // below (line endings, working-tree-encoding, ident).
            if git_ok(
                &top,
                &["config", "--name-only", "--get-regexp", "^filter\\."],
            ) {
                let mut attrs = git_command(&top);
                attrs
                    .env("GIT_INDEX_FILE", &private_index)
                    .arg(format!("--attr-source={}", inventory.git_sha))
                    .args(["check-attr", "--stdin", "-z", "filter"]);
                let values = pr::run_bridge_command_with_input(
                    attrs,
                    "check pinned Git filters",
                    File::open(&requests)?.into(),
                )?;
                let mut fields = values.split_terminator('\0');
                if selection.files.iter().any(|path| {
                    fields.next() != Some(*path)
                        || fields.next() != Some("filter")
                        || fields.next() != Some("unspecified")
                }) || fields.next().is_some()
                {
                    return Err(ineligible("selected path has custom Git filters"));
                }
                if git_ok(
                    &top,
                    &[
                        "config",
                        "--name-only",
                        "--get-regexp",
                        "^filter\\.unspecified\\.",
                    ],
                ) {
                    return Err(ineligible(
                        "Git filter name conflicts with check-attr output",
                    ));
                }
            }
            let mut checkout = git_command(&top);
            checkout
                .env("GIT_INDEX_FILE", &private_index)
                .arg(format!("--attr-source={}", inventory.git_sha));
            for setting in pr::line_ending_config(repo) {
                checkout.args(["-c", &setting]);
            }
            checkout
                .args(["-c", "core.sparseCheckout=false", "checkout-index"])
                .arg(format!("--prefix={}/", tree.display()))
                .args(["--stdin", "-z"]);
            pr::run_bridge_command_with_input(
                checkout,
                "materialize pinned Git sync inputs",
                File::open(&requests)?.into(),
            )?;
        }
        for directory in selection.directories {
            fs::create_dir_all(tree.join(directory))?;
        }
        let mut bytes_left = sync_memory::batch_limit_bytes();
        for file in selection.files {
            let actual = fs::symlink_metadata(tree.join(file))?;
            bytes_left = bytes_left
                .checked_sub(actual.len())
                .ok_or_else(|| ineligible("converted inputs exceed sync memory allowance"))?;
        }
        let root = tree.join(prefix);
        fs::create_dir_all(&root)?;
        if !prefix.is_empty() {
            inventory.entries = inventory
                .entries
                .into_iter()
                .filter(|(path, _)| {
                    path.starts_with(prefix.as_bytes()) && path.len() > prefix.len()
                })
                .map(|(mut path, entry)| (path.split_off(prefix.len()), entry))
                .collect();
        }
        Ok((
            Self {
                root,
                _scratch: scratch,
            },
            inventory,
        ))
    }
}

struct Selection<'a> {
    files: Vec<&'a str>,
    directories: Vec<&'a str>,
}

fn select<'a>(
    inventory: &'a GitSourceInventory,
    prefix: &str,
    changed: &[String],
    adapter: &dyn LanguageAdapter,
    targets: &BTreeMap<Vec<u8>, Vec<u8>>,
) -> Result<Selection<'a>, GitBridgeError> {
    let links = linked_paths(inventory, targets)?;
    let mut files = Vec::new();
    let mut directories = Vec::new();
    let mut folded = BTreeSet::new();
    let mut bytes_left = sync_memory::batch_limit_bytes();
    for (path, entry) in &inventory.entries {
        let path = std::str::from_utf8(path).map_err(|_| ineligible("non-UTF-8 path"))?;
        // An omitted alias on a case-folding or Unicode-normalizing volume could change which
        // tracked file occupies a materialized path. Let a complete checkout handle such trees.
        if !path.is_ascii() || !folded.insert(path.to_ascii_lowercase()) {
            return Err(ineligible(
                "path spelling may alias on the checkout filesystem",
            ));
        }
        let direct_input = path.strip_prefix(prefix).is_some_and(|relative| {
            !relative.is_empty()
                && (changed
                    .binary_search_by(|p| p.as_str().cmp(relative))
                    .is_ok()
                    || matches!(relative, ".saceignore" | SOURCE_ENCODINGS_PATH)
                    || adapter.sparse_indexed_import_auxiliary_file(relative))
        });
        if !direct_input && !links.files.contains(path) && !within(path, &links.directories) {
            continue;
        }
        validate_export_path(path)?;
        match entry.mode {
            GitSourceMode::Directory => directories.push(path),
            GitSourceMode::File { .. } | GitSourceMode::Symlink => {
                bytes_left = bytes_left
                    .checked_sub(
                        entry
                            .size
                            .ok_or_else(|| ineligible("missing source blob"))?,
                    )
                    .ok_or_else(|| ineligible("raw inputs exceed sync memory allowance"))?;
                files.push(path);
            }
            GitSourceMode::Gitlink | GitSourceMode::Other(_) => {
                return Err(ineligible("selected mode requires a complete checkout"));
            }
        }
    }
    Ok(Selection { files, directories })
}

#[derive(Default)]
struct LinkedPaths {
    files: BTreeSet<String>,
    directories: BTreeSet<String>,
}

fn linked_paths(
    inventory: &GitSourceInventory,
    targets: &BTreeMap<Vec<u8>, Vec<u8>>,
) -> Result<LinkedPaths, GitBridgeError> {
    // Resolvers may find an auxiliary input through a directory alias with a different
    // extension or ancestor spelling. Materialize the referents as well as the links.
    let mut links = LinkedPaths::default();
    for path in targets.keys() {
        let path = std::str::from_utf8(path).map_err(|_| ineligible("non-UTF-8 symlink path"))?;
        match inventory.resolve_path(path, targets) {
            PathResolution::File(target) => {
                links.files.insert(target);
            }
            PathResolution::Directory(target) if !target.is_empty() => {
                links.directories.insert(target);
            }
            _ => {
                return Err(ineligible(
                    "symlink referent is outside or ambiguous in the pin",
                ));
            }
        }
        links.files.insert(path.to_owned());
    }
    Ok(links)
}

fn within(path: &str, directories: &BTreeSet<String>) -> bool {
    if directories.is_empty() {
        return false;
    }
    let mut candidate = path;
    loop {
        if directories.contains(candidate) {
            return true;
        }
        let Some((parent, _)) = candidate.rsplit_once('/') else {
            return false;
        };
        candidate = parent;
    }
}

fn check_checkout_config(repo: &Path) -> Result<(), GitBridgeError> {
    if ["GIT_ATTR_SOURCE", "GIT_CONFIG"]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
    {
        return Err(ineligible("Git configuration environment override"));
    }
    if [
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "HOME",
        "XDG_CONFIG_HOME",
    ]
    .iter()
    .any(|name| std::env::var_os(name).is_some_and(|path| !Path::new(&path).is_absolute()))
    {
        return Err(ineligible("relative Git configuration environment path"));
    }

    let names = git(
        repo,
        &["config", "--includes", "--null", "--name-only", "--list"],
    )?;
    // A condition can become active after detaching or changing Git directories. Git lists
    // the parent directive even when it does not read the file named by that directive.
    if names
        .split_terminator('\0')
        .any(|name| name.starts_with("includeif."))
    {
        return Err(ineligible("conditional Git configuration"));
    }
    let has_key = |key: &str| names.split_terminator('\0').any(|name| name == key);
    // Git can enable the extension from the common config before a worktree overrides its value.
    if has_key("extensions.worktreeconfig") {
        return Err(ineligible("worktree-specific Git configuration"));
    }
    if has_key("core.attributesfile") {
        let path = git(
            repo,
            &[
                "config",
                "--includes",
                "--null",
                "--type=path",
                "--get",
                "core.attributesFile",
            ],
        )?;
        if !path
            .strip_suffix('\0')
            .is_some_and(|path| Path::new(path).is_absolute())
        {
            return Err(ineligible("relative Git attributes file"));
        }
    }
    Ok(())
}

fn config_bool(repo: &Path, key: &str) -> Option<bool> {
    git(repo, &["config", "--type=bool", "--get", key])
        .ok()
        .and_then(|value| value.trim().parse().ok())
}

const INELIGIBLE_PREFIX: &str = "sparse checkout declined: ";

fn ineligible(reason: &str) -> GitBridgeError {
    GitBridgeError::Invalid(format!("{INELIGIBLE_PREFIX}{reason}"))
}

fn fallback_reason(error: &GitBridgeError) -> &str {
    match error {
        GitBridgeError::Invalid(reason) => reason
            .strip_prefix(INELIGIBLE_PREFIX)
            .unwrap_or("invalid pinned input"),
        GitBridgeError::Io(_) => "scratch file operation failed",
        GitBridgeError::Git(_) => "pinned Git command failed",
        GitBridgeError::Adapter(_) | GitBridgeError::Store(_) => "pinned input unavailable",
    }
}

#[cfg(test)]
mod tests {
    use super::{
        GitSourceInventory, GitSourceMode, ScratchDir, SparseCheckout, fallback_reason, fs, git,
        pr, select,
    };
    use sace_adapter_md::{MarkdownAdapter, MarkdownOverlay};
    use std::collections::BTreeMap;

    #[test]
    fn sparse_checkout_uses_pinned_conversion_and_keeps_selected_paths_tracked() {
        let source = ScratchDir::new("sparse-sync-test").unwrap();
        let repo = source.path();
        git(repo, &["init", "-q", "--template="]).unwrap();
        fs::write(
            repo.join(".gitattributes"),
            b"* text eol=lf\n*.md text eol=crlf\n",
        )
        .unwrap();
        let registered = repo.join("nested");
        fs::create_dir(&registered).unwrap();
        fs::write(registered.join(".saceignore"), b"skipped\n").unwrap();
        fs::write(registered.join("guide with spaces.md"), b"# Guide\n").unwrap();
        fs::write(registered.join("unrelated.dat"), b"leave this omitted\n").unwrap();
        #[cfg(unix)]
        {
            git(repo, &["config", "core.symlinks", "true"]).unwrap();
            fs::create_dir(repo.join("config")).unwrap();
            fs::write(repo.join("config/package.json"), b"{}\n").unwrap();
            sace_host::link_any(
                std::path::Path::new("../config"),
                &registered.join("config-link"),
            )
            .unwrap();
        }
        git(repo, &["add", "-A"]).unwrap();
        git(
            repo,
            &[
                "-c",
                "user.name=SACE Test",
                "-c",
                "user.email=sace-test@localhost",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "fixture",
            ],
        )
        .unwrap();
        let target = pr::git_line(repo, &["rev-parse", "HEAD"]).unwrap();
        let original_index = fs::read(repo.join(".git/index")).unwrap();
        fs::write(repo.join(".gitattributes"), b"*.md text eol=lf\n").unwrap();
        fs::write(registered.join("guide with spaces.md"), b"live edits\n").unwrap();

        let adapter = MarkdownOverlay::markdown_only(MarkdownAdapter::new());
        if git(
            repo,
            &[&format!("--attr-source={target}"), "rev-parse", "HEAD"],
        )
        .is_err()
        {
            assert!(
                SparseCheckout::prepare(
                    &registered,
                    &target,
                    "nested/",
                    &["guide with spaces.md".into()],
                    &adapter
                )
                .is_none()
            );
            return;
        }
        let (view, inventory) = SparseCheckout::create(
            &registered,
            &target,
            "nested/",
            &["guide with spaces.md".into()],
            &adapter,
        )
        .unwrap();
        assert!(
            inventory
                .entries
                .contains_key(b"guide with spaces.md".as_slice())
        );
        assert_eq!(
            fs::read(view.root().join("guide with spaces.md")).unwrap(),
            b"# Guide\r\n"
        );
        assert_eq!(
            fs::read(view.root().join(".saceignore")).unwrap(),
            b"skipped\n"
        );
        assert!(!view.root().join("unrelated.dat").exists());
        #[cfg(unix)]
        assert_eq!(
            fs::read(view.root().join("config-link/package.json")).unwrap(),
            b"{}\n"
        );
        assert_eq!(
            git(view.root(), &["ls-files", "--", "guide with spaces.md"]).unwrap(),
            "guide with spaces.md\n"
        );
        assert_eq!(fs::read(repo.join(".git/index")).unwrap(), original_index);
    }

    #[test]
    fn sparse_checkout_declines_config_that_differs_in_a_detached_checkout() {
        let source = ScratchDir::new("sparse-sync-checkout-config").unwrap();
        let repo = source.path();
        git(repo, &["init", "-q", "--template=", "-b", "registered"]).unwrap();
        fs::write(repo.join("attributes-file"), b"*.md text eol=crlf\n").unwrap();
        fs::write(repo.join("first.md"), b"# First\n").unwrap();
        fs::write(repo.join("second.md"), b"# Second\n").unwrap();
        git(repo, &["add", "-A"]).unwrap();
        git(
            repo,
            &[
                "-c",
                "user.name=SACE Test",
                "-c",
                "user.email=sace-test@localhost",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-qm",
                "fixture",
            ],
        )
        .unwrap();
        let target = pr::git_line(repo, &["rev-parse", "HEAD"]).unwrap();
        let adapter = MarkdownOverlay::markdown_only(MarkdownAdapter::new());
        let assert_declined = |reason| {
            let result = SparseCheckout::create(
                repo,
                &target,
                "",
                &["first.md".into(), "second.md".into()],
                &adapter,
            );
            assert_eq!(result.err().as_ref().map(fallback_reason), Some(reason));
        };

        git(repo, &["config", "core.attributesFile", "attributes-file"]).unwrap();
        assert_declined("relative Git attributes file");
        git(repo, &["config", "--unset", "core.attributesFile"]).unwrap();

        let attributes = repo.join("attributes-file");
        let mut command = super::git_command(repo);
        command
            .args([
                "config",
                "--file",
                ".git/conditional-config",
                "core.attributesFile",
            ])
            .arg(attributes);
        assert!(command.status().unwrap().success());
        for key in [
            "includeIf.onbranch:registered.path",
            "includeIf.onbranch:unmatched.path",
        ] {
            git(repo, &["config", key, "conditional-config"]).unwrap();
            assert_declined("conditional Git configuration");
            git(repo, &["config", "--unset", key]).unwrap();
        }

        git(repo, &["config", "extensions.worktreeConfig", "true"]).unwrap();
        fs::write(
            repo.join(".git/config.worktree"),
            b"[extensions]\n    worktreeConfig = false\n[include]\n    path = conditional-config\n",
        )
        .unwrap();
        assert_eq!(
            super::config_bool(repo, "extensions.worktreeConfig"),
            Some(false)
        );
        assert_declined("worktree-specific Git configuration");
    }

    #[test]
    fn sparse_checkout_declines_an_omitted_case_alias() {
        use crate::GitSourceEntry;
        let file = GitSourceEntry {
            mode: GitSourceMode::File { executable: false },
            oid: String::new(),
            size: Some(1),
        };
        let inventory = GitSourceInventory {
            git_sha: String::new(),
            entries: [
                (b"Same.ts".to_vec(), file.clone()),
                (b"same.ts".to_vec(), file),
            ]
            .into_iter()
            .collect(),
        };
        let adapter = MarkdownOverlay::markdown_only(MarkdownAdapter::new());
        assert!(
            select(
                &inventory,
                "",
                &["Same.ts".into()],
                &adapter,
                &BTreeMap::new()
            )
            .is_err()
        );
    }
}

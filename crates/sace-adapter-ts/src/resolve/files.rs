use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use oxc_resolver::{
    FileMetadata, FileSystem, FileSystemOs, ResolveError, ResolveOptions, ResolverGeneric,
    TsconfigDiscovery,
};
use sace_host::{PathResolution, SnapshotPath, SourceAliases, resolve_snapshot_path};

/// Resolve against the live source paths and projected configuration of one graph view.
#[derive(Clone, Default)]
pub(super) struct GraphFiles(Arc<GraphPaths>);

#[derive(Default)]
struct GraphPaths {
    root: Option<PathBuf>,
    files: BTreeSet<PathBuf>,
    directories: BTreeSet<PathBuf>,
    configs: BTreeMap<PathBuf, String>,
    aliases: Option<Arc<SourceAliases>>,
}

impl GraphFiles {
    pub(super) fn new(
        root: Option<PathBuf>,
        files: BTreeSet<PathBuf>,
        configs: BTreeMap<PathBuf, String>,
    ) -> Self {
        let aliases =
            sace_host::source_aliases().filter(|aliases| aliases.paths().next().is_some());
        let mut directories: BTreeSet<_> = files
            .iter()
            .chain(configs.keys())
            .flat_map(|file| file.ancestors().skip(1))
            .map(Path::to_path_buf)
            .collect();
        if let (Some(root), Some(aliases)) = (&root, &aliases) {
            for path in aliases.paths() {
                directories.extend(root.join(path).ancestors().skip(1).map(Path::to_path_buf));
            }
        }
        Self(Arc::new(GraphPaths {
            root,
            files,
            directories,
            configs,
            aliases,
        }))
    }

    fn virtual_metadata(&self, path: &Path) -> Option<FileMetadata> {
        if self.0.files.contains(path) || self.0.configs.contains_key(path) {
            Some(FileMetadata::new(true, false, false))
        } else if self.0.directories.contains(path) {
            Some(FileMetadata::new(false, true, false))
        } else {
            None
        }
    }

    /// Resolve only paths with a tracked alias component. A failed expansion is authoritative:
    /// consulting the checkout for that name could read different bytes or leave the pin root.
    pub(super) fn pinned_alias(&self, path: &Path) -> Option<io::Result<PathBuf>> {
        let aliases = self.0.aliases.as_ref()?;
        let root = self.0.root.as_ref()?;
        let relative = slash_path(path.strip_prefix(root).ok()?)?;
        let mut prefix = relative.as_ref();
        while aliases.target(prefix).is_none() {
            prefix = prefix.rsplit_once('/')?.0;
        }
        let result = resolve_snapshot_path(&relative, |component| {
            if let Some(target) = aliases.target(component) {
                Some(SnapshotPath::Symlink(target))
            } else {
                self.virtual_metadata(&root.join(component))
                    .map(|metadata| {
                        if metadata.is_file() {
                            SnapshotPath::File
                        } else {
                            SnapshotPath::Directory
                        }
                    })
            }
        });
        Some(match result {
            PathResolution::File(relative) | PathResolution::Directory(relative) => {
                Ok(root.join(relative))
            }
            _ => Err(io::ErrorKind::NotFound.into()),
        })
    }

    fn direct_pinned_alias(&self, path: &Path) -> bool {
        self.0.aliases.as_ref().is_some_and(|aliases| {
            self.0
                .root
                .as_ref()
                .and_then(|root| path.strip_prefix(root).ok())
                .and_then(slash_path)
                .is_some_and(|relative| aliases.target(&relative).is_some())
        })
    }

    fn disk_allowed(&self, path: &Path) -> bool {
        self.0.root.as_ref().is_some_and(|root| {
            path.strip_prefix(root).is_ok_and(|relative| {
                !relative
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
                    && (relative
                        .components()
                        .any(|part| part.as_os_str() == "node_modules")
                        || relative
                            .extension()
                            .is_some_and(|extension| extension == "json"))
            })
        })
    }
}

fn slash_path(path: &Path) -> Option<Cow<'_, str>> {
    let path = path.to_str()?;
    if cfg!(windows) && path.contains('\\') {
        Some(Cow::Owned(path.replace('\\', "/")))
    } else {
        Some(Cow::Borrowed(path))
    }
}

impl FileSystem for GraphFiles {
    fn new() -> Self {
        Self::default()
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        self.read_to_string(path).map(String::into_bytes)
    }

    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        if let Some(alias) = self.pinned_alias(path) {
            return self
                .0
                .configs
                .get(&alias?)
                .cloned()
                .ok_or_else(|| io::ErrorKind::NotFound.into());
        }
        if let Some(source) = self.0.configs.get(path) {
            Ok(source.clone())
        } else if self.disk_allowed(path) {
            FileSystemOs::read_to_string(path)
        } else {
            Err(io::ErrorKind::NotFound.into())
        }
    }

    fn metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        if let Some(alias) = self.pinned_alias(path) {
            return self
                .virtual_metadata(&alias?)
                .ok_or_else(|| io::ErrorKind::NotFound.into());
        }
        if let Some(metadata) = self.virtual_metadata(path) {
            Ok(metadata)
        } else if self.disk_allowed(path) {
            FileSystemOs::metadata(path)
        } else {
            Err(io::ErrorKind::NotFound.into())
        }
    }

    fn symlink_metadata(&self, path: &Path) -> io::Result<FileMetadata> {
        if self.direct_pinned_alias(path) {
            return Ok(FileMetadata::new(false, false, true));
        }
        if let Some(alias) = self.pinned_alias(path) {
            return self
                .virtual_metadata(&alias?)
                .ok_or_else(|| io::ErrorKind::NotFound.into());
        }
        if let Some(metadata) = self.virtual_metadata(path) {
            Ok(metadata)
        } else if self.disk_allowed(path) {
            FileSystemOs::symlink_metadata(path)
        } else {
            Err(io::ErrorKind::NotFound.into())
        }
    }

    fn read_link(&self, path: &Path) -> Result<PathBuf, ResolveError> {
        if let Some(alias) = self.pinned_alias(path) {
            return alias.map_err(ResolveError::from);
        }
        if self.disk_allowed(path) {
            FileSystemOs::read_link(path)
        } else {
            Err(io::Error::from(io::ErrorKind::NotFound).into())
        }
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        if let Some(alias) = self.pinned_alias(path) {
            return alias;
        }
        if self.virtual_metadata(path).is_some() {
            Ok(path.to_path_buf())
        } else if self.disk_allowed(path) {
            FileSystemOs::canonicalize(path)
        } else {
            Err(io::ErrorKind::NotFound.into())
        }
    }
}

pub(super) fn module_resolver(
    files: GraphFiles,
    configured_project: Option<PathBuf>,
) -> (ResolverGeneric<GraphFiles>, ResolverGeneric<GraphFiles>) {
    let discovery = configured_project.map_or(TsconfigDiscovery::Auto, |config_file| {
        TsconfigDiscovery::Manual(oxc_resolver::TsconfigOptions {
            config_file,
            references: oxc_resolver::TsconfigReferences::Auto,
        })
    });
    let type_options = ResolveOptions {
        tsconfig: Some(discovery),
        extensions: [
            ".ts", ".tsx", ".mts", ".cts", ".d.ts", ".js", ".jsx", ".mjs", ".cjs", ".json",
        ]
        .map(str::to_owned)
        .to_vec(),
        extension_alias: [
            (".js", &[".ts", ".tsx", ".d.ts", ".js"][..]),
            (".jsx", &[".tsx", ".jsx"][..]),
            (".mjs", &[".mts", ".d.mts", ".mjs"][..]),
            (".cjs", &[".cts", ".d.cts", ".cjs"][..]),
        ]
        .into_iter()
        .map(|(extension, aliases)| {
            (
                extension.to_owned(),
                aliases.iter().map(|alias| (*alias).to_owned()).collect(),
            )
        })
        .collect(),
        condition_names: ["types", "import", "node", "default"]
            .map(str::to_owned)
            .to_vec(),
        main_fields: ["types", "typings", "module", "main"]
            .map(str::to_owned)
            .to_vec(),
        node_path: false,
        ..ResolveOptions::default()
    };

    let mut value_options = type_options.clone();
    value_options.condition_names.retain(|name| name != "types");
    value_options
        .main_fields
        .retain(|name| name != "types" && name != "typings");
    value_options
        .extensions
        .sort_by_key(|name| name.starts_with(".d."));
    for (_, aliases) in &mut value_options.extension_alias {
        // For value uses, retain JavaScript implementation edges when an adjacent declaration
        // file describes the same module.
        aliases.sort_by_key(|alias| alias.starts_with(".d."));
    }
    let values = ResolverGeneric::new_with_file_system(files, value_options);
    let types = values.clone_with_options(type_options);
    (values, types)
}

#[cfg(test)]
mod tests {
    use super::{FileSystem, GraphFiles};
    use crate::TsAdapter;
    use sace_engine::LanguageAdapter;
    use sace_host::{ScratchDir, SourceAliases, with_source_aliases};
    use sace_model::{DependencyEdge, EdgeKind, Snapshot};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    #[test]
    fn links_pinned_file_and_directory_aliases_across_retargets()
    -> Result<(), Box<dyn std::error::Error>> {
        fn import(root: &Path, target: &[u8]) -> Result<Snapshot, String> {
            let aliases = SourceAliases::new(BTreeMap::from([
                ("shortcut".into(), b"links".to_vec()),
                ("links/entry.ts".into(), target.to_vec()),
                ("chain.ts".into(), b"shortcut/entry.ts".to_vec()),
            ]));
            with_source_aliases(aliases, || {
                TsAdapter::default().import_repo(&root.to_string_lossy())
            })
        }

        let workspace = ScratchDir::new("ts-pinned-aliases")?;
        let root = workspace.path();
        std::fs::create_dir(root.join("source"))?;
        std::fs::write(
            root.join("source/one.ts"),
            "export function read() { return 1; }",
        )?;
        std::fs::write(
            root.join("source/two.ts"),
            "export function read() { return 2; }",
        )?;
        std::fs::write(
            root.join("client.ts"),
            "import { read as viaDir } from './shortcut/entry';\nimport { read as viaChain } from './chain';\nexport function consume() { return viaDir() + viaChain(); }",
        )?;

        for path in ["source/one.ts", "source/two.ts"] {
            let alias_target = format!("../{path}");
            let snapshot = import(root, alias_target.as_bytes())?;
            assert_eq!(snapshot.containers.len(), 3);
            let expected = snapshot
                .symbols
                .values()
                .find(|symbol| {
                    symbol.display_name == "read"
                        && snapshot.containers[&symbol.container_id].path_meta == path
                })
                .ok_or("missing target")?;
            let consumer = snapshot
                .symbols
                .values()
                .find(|symbol| symbol.display_name == "consume")
                .ok_or("missing consumer")?;
            assert_eq!(
                consumer.refs,
                BTreeSet::from([DependencyEdge {
                    kind: EdgeKind::Calls,
                    to: expected.symbol_id.clone(),
                }])
            );
        }
        Ok(())
    }

    #[test]
    fn does_not_read_checkout_bytes_through_unresolvable_pinned_aliases()
    -> Result<(), Box<dyn std::error::Error>> {
        let workspace = ScratchDir::new("ts-pinned-alias-read")?;
        let root = workspace.path();
        let direct = root.join("tsconfig.json");
        let nested = root.join("nested/pkg.json");
        std::fs::create_dir(root.join("nested"))?;
        std::fs::write(&direct, "{}")?;
        std::fs::write(&nested, "{}")?;
        let aliases = SourceAliases::new(BTreeMap::from([
            ("tsconfig.json".into(), b"../other/tsconfig.json".to_vec()),
            ("nested".into(), b"nested".to_vec()),
        ]));
        with_source_aliases(aliases, || {
            let fs = GraphFiles::new(Some(root.into()), BTreeSet::new(), BTreeMap::new());
            assert!(fs.read_to_string(&direct).is_err());
            assert!(fs.metadata(&direct).is_err());
            assert!(fs.read_to_string(&nested).is_err());
            assert!(fs.metadata(&nested).is_err());
        });
        Ok(())
    }
}

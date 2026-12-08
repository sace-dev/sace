use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

/// File and directory existence in an immutable source revision.
pub type PinnedSourceLookup = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Snapshot-relative aliases. Targets contain the original bytes of the symlink.
#[derive(Debug, Default)]
pub struct SourceAliases {
    links: BTreeMap<String, Vec<u8>>,
}

impl SourceAliases {
    #[must_use]
    pub fn new(links: BTreeMap<String, Vec<u8>>) -> Self {
        Self { links }
    }

    #[must_use]
    pub fn into_links(self) -> BTreeMap<String, Vec<u8>> {
        self.links
    }

    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.links.keys().map(String::as_str)
    }

    #[must_use]
    pub fn target(&self, path: &str) -> Option<&[u8]> {
        self.links.get(path).map(Vec::as_slice)
    }
}

thread_local! {
    static ALIASES: RefCell<Option<Arc<SourceAliases>>> = const { RefCell::new(None) };
    static SOURCE_PATHS: RefCell<Option<PinnedSourceLookup>> = const { RefCell::new(None) };
}

/// Return the alias inventory pinned by the current import. Adapters can move this
/// immutable view into their parser workers.
#[must_use]
pub fn source_aliases() -> Option<Arc<SourceAliases>> {
    ALIASES.with(|aliases| aliases.borrow().clone())
}

/// Scope aliases to one synchronous adapter invocation.
pub fn with_source_aliases<T>(aliases: SourceAliases, import: impl FnOnce() -> T) -> T {
    struct Restore(Option<Arc<SourceAliases>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            ALIASES.with(|aliases| {
                aliases.replace(self.0.take());
            });
        }
    }
    let _restore = Restore(ALIASES.with(|active| active.replace(Some(Arc::new(aliases)))));
    import()
}

/// Check a path against the source revision pinned for this import, if there is one.
#[must_use]
pub fn pinned_source_path_exists(path: &str) -> Option<bool> {
    let lookup = SOURCE_PATHS.with(|active| active.borrow().clone())?;
    Some(lookup(path))
}

/// Share an immutable path authority with adapters during a synchronous fresh import.
pub fn with_pinned_source_paths<T>(lookup: PinnedSourceLookup, import: impl FnOnce() -> T) -> T {
    struct Restore(Option<PinnedSourceLookup>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SOURCE_PATHS.with(|active| {
                active.replace(self.0.take());
            });
        }
    }
    let _restore = Restore(SOURCE_PATHS.with(|active| active.replace(Some(lookup))));
    import()
}

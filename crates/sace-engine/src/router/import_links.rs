use super::RouterAdapter;
use sace_model::Snapshot;
use std::collections::BTreeMap;

impl RouterAdapter {
    pub(super) fn preserve_local_import_links(
        &self,
        previous: &Snapshot,
        partial: &mut Snapshot,
    ) -> Result<bool, String> {
        if previous
            .containers
            .values()
            .any(|container| container.path_meta == crate::bridges::RULES_PATH)
        {
            return Ok(false);
        }
        let mut linked = Snapshot::default();
        for (language, route) in &self.routes {
            let mut part = Self::language_view(partial, language).into_owned();
            if part.containers.is_empty() && part.symbols.is_empty() {
                continue;
            }
            let base = Self::language_view(previous, language);
            if !route.adapter.preserve_import_links(&base, &mut part)? {
                return Ok(false);
            }
            linked.containers.extend(part.containers);
            linked.symbols.extend(part.symbols);
        }
        if linked.containers.len() != partial.containers.len()
            || linked.symbols.len() != partial.symbols.len()
        {
            return Ok(false);
        }
        linked.compute_id();
        *partial = linked;
        Ok(true)
    }

    pub(super) fn import_source_files(
        &self,
        repo_root: &str,
        rel_paths: &[String],
        aliases: &BTreeMap<String, Vec<u8>>,
    ) -> Result<Snapshot, String> {
        let mut by_lang: BTreeMap<&str, Vec<String>> = BTreeMap::new();
        for p in rel_paths {
            if let Some(lang) = self.language_of_path(p) {
                by_lang.entry(lang).or_default().push(p.clone());
            }
        }
        let mut parts = Vec::new();
        for (lang, paths) in by_lang {
            let part = self
                .route(lang)?
                .import_with_source_aliases(repo_root, Some(&paths), aliases)
                .map_err(|e| format!("`{lang}` import_files failed: {e}"))?;
            parts.push((lang.to_string(), part));
        }
        Self::merge_language_snapshots(parts)
    }
}

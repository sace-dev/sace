#![allow(clippy::unwrap_used, reason = "unit test suite")]

use super::super::exec::package_root;
use super::super::{Materialization, ScaffoldCaps, ScratchDir, WarmSlot};
use super::{OverlayOpts, materialize_slot};
use sace_engine::{CompatClass, LanguageAdapter, SoundnessMode};
use sace_model::{
    ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

fn put(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(path, text).unwrap();
}

struct StubLangAdapter(&'static str);

impl LanguageAdapter for StubLangAdapter {
    fn language(&self) -> &str {
        self.0
    }

    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::StaticSound
    }

    fn compute_derived_writes(
        &self,
        _snapshot: &Snapshot,
        _writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }

    fn classify_compat(&self, _old: &Contract, _new: &Contract) -> CompatClass {
        CompatClass::Identical
    }

    fn impacted(&self, _snapshot: &Snapshot, _target: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }

    fn validate_scoped(
        &self,
        _overlay_snapshot: &Snapshot,
        _to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }

    fn project_container(
        &self,
        _snapshot: &Snapshot,
        _container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("unused in warm_slot tests".into())
    }
}

#[test]
fn loose_doc_outside_any_package_preserves_package_symlinks_in_warm_slot() {
    for with_root_manifest in [false, true] {
        let repo = ScratchDir::create().unwrap();
        let root = repo.path();
        if with_root_manifest {
            put(root, "package.json", "{}\n");
        }
        put(root, "libs/pkg-a/package.json", "{}\n");
        let mut source_paths = BTreeSet::new();
        for i in 0..20 {
            let rel = format!("libs/pkg-a/src/f{i}.ts");
            put(root, &rel, "export const x = 1;\n");
            source_paths.insert(rel);
        }
        for (rel, text) in [
            ("docs/note.md", "# note\n"),
            ("infra/main.tf", "terraform {}\n"),
            ("README.md", "# root\n"),
        ] {
            put(root, rel, text);
            source_paths.insert(rel.to_owned());
        }

        assert_eq!(package_root(root, "docs/note.md"), None);
        assert_eq!(package_root(root, "infra/main.tf"), None);
        assert_eq!(package_root(root, "README.md"), None);
        assert_eq!(
            package_root(root, "libs/pkg-a/src/f0.ts").as_deref(),
            Some("libs/pkg-a")
        );

        let mut router = sace_engine::RouterAdapter::new();
        router.register("typescript", Box::new(StubLangAdapter("typescript")));
        router.register("hcl", Box::new(sace_adapter_hcl::HclAdapter::new()));
        router.register(
            "config",
            Box::new(sace_adapter_config::ConfigAdapter::new()),
        );
        router.register_fallback(
            "text",
            Box::new(sace_adapter_text::TextAdapter::from_spec("**").unwrap()),
        );
        router.reserve_language("markdown");
        let md_adapter = sace_adapter_md::MarkdownAdapter::new().with_repo_root(root.to_path_buf());
        let overlay_adapter = sace_adapter_md::MarkdownOverlay::new(Box::new(router), md_adapter);

        let mut plan = Materialization::full(Snapshot::default(), &BTreeSet::new());
        plan.source_paths = source_paths;
        let slots = ScratchDir::create().unwrap();
        let slot = slots.path().join("slot");
        let warm = WarmSlot::default();
        let sandbox = crate::repo_config::SandboxSection::default();
        let adapter_opt: Option<&dyn LanguageAdapter> = if with_root_manifest {
            Some(&overlay_adapter)
        } else {
            None
        };
        let opts = OverlayOpts {
            caps: ScaffoldCaps::default(),
            sandbox: &sandbox,
            deps_workspace: None,
            adapter: adapter_opt,
        };
        let no_deleted = BTreeSet::new();

        // Warm up slot with 0 projected files: `libs/` must start as one symlink.
        let empty_files = BTreeMap::new();
        let cold = materialize_slot(
            &slot,
            Some(root),
            &plan,
            &empty_files,
            &no_deleted,
            opts,
            Some(&warm),
        )
        .unwrap();
        assert_eq!(cold.sync.state, "cold");
        assert!(
            fs::symlink_metadata(cold.workspace.join("libs"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "with_root_manifest={with_root_manifest}: libs must start as a symlink"
        );

        // Project loose doc / infra files: must NOT expand `libs/` into 20 cloned files.
        let doc_files = if with_root_manifest {
            BTreeMap::from([
                ("docs/note.md".to_owned(), "# updated\n".to_owned()),
                ("infra/main.tf".to_owned(), "terraform { }\n".to_owned()),
                ("README.md".to_owned(), "# updated root\n".to_owned()),
            ])
        } else {
            BTreeMap::from([("docs/note.md".to_owned(), "# updated\n".to_owned())])
        };
        let warm_run = materialize_slot(
            &slot,
            Some(root),
            &plan,
            &doc_files,
            &no_deleted,
            opts,
            Some(&warm),
        )
        .unwrap();
        assert_eq!(warm_run.sync.state, "warm");
        assert!(
            warm_run.overlay.cloned_files <= 1,
            "with_root_manifest={with_root_manifest}: expected cloned_files <= 1, got {}",
            warm_run.overlay.cloned_files
        );
        assert!(
            warm_run.sync.reused_links >= 1,
            "with_root_manifest={with_root_manifest}: expected libs symlink reused, got reused_links={}",
            warm_run.sync.reused_links
        );
        assert!(
            fs::symlink_metadata(warm_run.workspace.join("libs"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "with_root_manifest={with_root_manifest}: libs symlink must remain intact"
        );
        assert_eq!(
            fs::read_to_string(warm_run.workspace.join("docs/note.md")).unwrap(),
            "# updated\n"
        );
    }
}

#[test]
fn root_level_package_still_mirrors_src_cleanly() {
    let repo = ScratchDir::create().unwrap();
    let root = repo.path();
    put(root, "package.json", "{}\n");
    put(root, "src/index.ts", "export const x = 1;\n");
    put(root, "src/helper.ts", "export const h = 1;\n");
    put(root, "docs/readme.md", "# docs\n");

    assert_eq!(package_root(root, "src/index.ts").as_deref(), Some(""));
    assert_eq!(package_root(root, "docs/readme.md"), None);

    let mut plan = Materialization::full(Snapshot::default(), &BTreeSet::new());
    plan.source_paths = BTreeSet::from(["src/index.ts".to_owned(), "src/helper.ts".to_owned()]);
    let files = BTreeMap::from([(
        "src/index.ts".to_owned(),
        "export const x = 2;\n".to_owned(),
    )]);
    let slots = ScratchDir::create().unwrap();
    let slot = slots.path().join("slot");
    let warm = WarmSlot::default();
    let sandbox = crate::repo_config::SandboxSection::default();
    let cold = materialize_slot(
        &slot,
        Some(root),
        &plan,
        &files,
        &BTreeSet::new(),
        OverlayOpts {
            caps: ScaffoldCaps::default(),
            sandbox: &sandbox,
            deps_workspace: None,
            adapter: None,
        },
        Some(&warm),
    )
    .unwrap();
    assert!(
        fs::symlink_metadata(cold.workspace.join("src"))
            .unwrap()
            .is_dir(),
        "root-level package src/ must be mirrored as a real directory"
    );
    assert!(
        fs::symlink_metadata(cold.workspace.join("src/helper.ts"))
            .unwrap()
            .is_file(),
        "sibling src/helper.ts must be cloned as a regular file"
    );
    assert_eq!(
        fs::read_to_string(cold.workspace.join("src/index.ts")).unwrap(),
        "export const x = 2;\n"
    );
    assert!(
        fs::symlink_metadata(cold.workspace.join("docs"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "untouched docs/ must stay a symlink"
    );
}

#[test]
fn root_code_edit_keeps_nested_subpackages_symlinked() {
    let repo = ScratchDir::create().unwrap();
    let root = repo.path();
    put(root, "package.json", "{\"name\": \"root\"}\n");
    put(root, "src/index.ts", "export const x = 1;\n");
    put(root, "src/helper.ts", "export const h = 1;\n");
    put(root, "libs/sub/package.json", "{\"name\": \"@repo/sub\"}\n");
    put(root, "libs/sub/src/sub.ts", "export const s = 1;\n");

    let mut plan = Materialization::full(Snapshot::default(), &BTreeSet::new());
    plan.source_paths = BTreeSet::from([
        "src/index.ts".to_owned(),
        "src/helper.ts".to_owned(),
        "libs/sub/src/sub.ts".to_owned(),
    ]);
    let files = BTreeMap::from([(
        "src/index.ts".to_owned(),
        "export const x = 2;\n".to_owned(),
    )]);
    let slots = ScratchDir::create().unwrap();
    let slot = slots.path().join("slot");
    let warm = WarmSlot::default();
    let sandbox = crate::repo_config::SandboxSection::default();
    let cold = materialize_slot(
        &slot,
        Some(root),
        &plan,
        &files,
        &BTreeSet::new(),
        OverlayOpts {
            caps: ScaffoldCaps::default(),
            sandbox: &sandbox,
            deps_workspace: None,
            adapter: None,
        },
        Some(&warm),
    )
    .unwrap();
    assert!(
        fs::symlink_metadata(cold.workspace.join("src/helper.ts"))
            .unwrap()
            .is_file(),
        "root-owned sibling src/helper.ts must be mirrored"
    );
    assert!(
        fs::symlink_metadata(cold.workspace.join("libs"))
            .unwrap()
            .file_type()
            .is_symlink(),
        "untouched nested subpackage libs/sub must remain symlinked"
    );
}

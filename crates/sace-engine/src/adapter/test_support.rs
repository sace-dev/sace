use super::{CompatClass, LanguageAdapter, SoundnessMode};
use sace_model::{
    ContainerId, Contract, Diagnostic, ProjectedContainer, Snapshot, SymbolId, SymbolVersion,
};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone)]
pub(crate) struct VocabAdapter {
    pub(crate) public: &'static [&'static str],
    pub(crate) test_marker: &'static str,
    pub(crate) skip_marker: &'static str,
}

/// A live `toy` symbol with `visibility` and `body`.
pub(crate) fn symbol(visibility: &str, body: &str) -> SymbolVersion {
    let mut symbol = SymbolVersion {
        symbol_id: "s".into(),
        alive: true,
        language: "toy".into(),
        kind: "function".into(),
        display_name: "s".into(),
        namespace: "value".into(),
        container_id: "c".into(),
        parent_id: None,
        visibility: visibility.into(),
        body: body.into(),
        doc: String::new(),
        contract: Contract::new("toy", ""),
        refs: BTreeSet::new(),
        order_rank: 0,
        body_hash: String::new(),
        version_hash: String::new(),
        body_commit: String::new(),
        meta_commit: String::new(),
        last_commit: String::new(),
        sym_ver: 0,
        source_line: None,
    };
    symbol.rehash();
    symbol
}

impl Default for VocabAdapter {
    fn default() -> Self {
        Self {
            public: &["visible"],
            test_marker: "@@check",
            skip_marker: "@@skip",
        }
    }
}

impl LanguageAdapter for VocabAdapter {
    fn language(&self) -> &'static str {
        "toy"
    }
    fn soundness_mode(&self) -> SoundnessMode {
        SoundnessMode::DynamicPartial
    }
    fn compute_derived_writes(
        &self,
        _: &Snapshot,
        _: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        BTreeMap::new()
    }
    fn classify_compat(&self, _: &Contract, _: &Contract) -> CompatClass {
        CompatClass::Unknown
    }
    fn impacted(&self, _: &Snapshot, _: &SymbolId) -> BTreeSet<SymbolId> {
        BTreeSet::new()
    }
    fn validate_scoped(&self, _: &Snapshot, _: &BTreeSet<SymbolId>) -> Result<(), Vec<Diagnostic>> {
        Ok(())
    }
    fn project_container(
        &self,
        _: &Snapshot,
        _: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        Err("toy adapter does not project".into())
    }
    fn is_public(&self, symbol: &SymbolVersion) -> bool {
        super::visibility_is_one_of(&symbol.visibility, self.public)
    }
    fn is_test(&self, symbol: &SymbolVersion) -> bool {
        symbol.body.trim_start().starts_with(self.test_marker)
    }
    fn skipped_test_markers(&self, symbol: &SymbolVersion) -> usize {
        super::count_markers(&symbol.body, &[self.skip_marker])
    }
    fn test_probe_markers(&self) -> Vec<String> {
        vec![self.test_marker.to_string()]
    }
}

#[test]
fn helpers_are_exact_trimmed_and_case_insensitive() {
    assert!(super::visibility_is_one_of(" Visible ", &["visible"]));
    assert!(!super::visibility_is_one_of("visible(crate)", &["visible"]));
    assert!(!super::visibility_is_one_of("", &["visible"]));
    assert!(!super::visibility_is_one_of("visible", &[]));
    assert_eq!(
        super::count_markers("@@skip a @@skip b", &["@@skip", ""]),
        2
    );
    let adapter = VocabAdapter::default();
    let mut symbol = symbol("", "@@skip");
    assert!(adapter.has_skipped_test(&symbol));
    symbol.body = "plain".into();
    assert!(!adapter.has_skipped_test(&symbol));
}

struct Rejecting(VocabAdapter);

crate::delegate_language_adapter! {
    impl LanguageAdapter for Rejecting => |this| this.0;
    fn validate_scoped(
        &self,
        _: &Snapshot,
        _: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        Err(vec![Diagnostic {
            symbol_id: "s".into(),
            line: 1,
            message: "rejected".into(),
            suggestion: None,
        }])
    }
}

struct View<'a>(&'a dyn LanguageAdapter);

crate::delegate_language_adapter! {
    impl LanguageAdapter for View<'_> => |this| this.0;
}

/// A wrapper built with `delegate_language_adapter!` answers every method, defaulted ones
/// included, exactly as its inner adapter, except the methods it writes out (#296). A
/// trait method added later is forwarded too: the forwarders come from the trait's single
/// method list, so no wrapper can silently fall back to a default body.
#[test]
fn delegated_wrapper_forwards_every_method_but_its_overrides() {
    let inner = Rejecting(VocabAdapter::default());
    let view = View(&inner);
    let snapshot = Snapshot::default();
    let check = BTreeSet::from(["s".to_string()]);
    assert!(inner.0.validate_scoped(&snapshot, &check).is_ok());
    assert!(
        inner.validate_scoped(&snapshot, &check).is_err(),
        "override"
    );
    for direct_packages_only in [false, true] {
        let hints = super::ValidationHints {
            direct_packages_only,
            advisory: direct_packages_only,
            ..super::ValidationHints::default()
        };
        // `validate_scoped_with_hints` is forwarded to the VocabAdapter (which admits), not
        // routed through the trait default into the override.
        assert_eq!(
            inner.validate_scoped_with_hints(&snapshot, &check, hints.clone()),
            Ok(())
        );
        assert_eq!(
            view.validate_scoped_with_hints(&snapshot, &check, hints),
            Ok(())
        );
    }
    assert!(
        view.validate_scoped(&snapshot, &check).is_err(),
        "view forwards the override"
    );
    assert_eq!(view.language(), "toy");
    assert_eq!(view.soundness_mode(), SoundnessMode::DynamicPartial);
    assert_eq!(view.test_probe_markers(), vec!["@@check".to_string()]);
    let test = symbol("visible", "@@check @@skip");
    assert!(view.is_public(&test));
    assert!(view.is_test(&test));
    assert!(view.has_skipped_test(&test));
    assert_eq!(view.skipped_test_markers(&test), 1);
    assert!(view.project_container(&snapshot, &"c".to_string()).is_err());
}

/// The defaults encode no language: nothing is public, a test, or skipped, and nothing
/// parses in memory.
#[test]
fn defaults_recognize_nothing_and_require_disk() {
    struct Bare;
    impl LanguageAdapter for Bare {
        fn language(&self) -> &'static str {
            "bare"
        }
        fn soundness_mode(&self) -> SoundnessMode {
            SoundnessMode::DynamicPartial
        }
        fn compute_derived_writes(
            &self,
            _: &Snapshot,
            _: &BTreeMap<SymbolId, SymbolVersion>,
        ) -> BTreeMap<SymbolId, SymbolVersion> {
            BTreeMap::new()
        }
        fn classify_compat(&self, _: &Contract, _: &Contract) -> CompatClass {
            CompatClass::Unknown
        }
        fn impacted(&self, _: &Snapshot, _: &SymbolId) -> BTreeSet<SymbolId> {
            BTreeSet::new()
        }
        fn validate_scoped(
            &self,
            _: &Snapshot,
            _: &BTreeSet<SymbolId>,
        ) -> Result<(), Vec<Diagnostic>> {
            Ok(())
        }
        fn project_container(
            &self,
            _: &Snapshot,
            _: &ContainerId,
        ) -> Result<ProjectedContainer, String> {
            Err(String::new())
        }
    }
    let symbol = symbol("pub", "#[test]\n#[ignore]\nfn t() {}");
    assert!(!Bare.is_public(&symbol));
    assert!(!Bare.is_test(&symbol));
    assert_eq!(Bare.skipped_test_markers(&symbol), 0);
    assert!(Bare.test_probe_markers().is_empty());
    assert_eq!(
        Bare.parse_in_memory("a.rs", "fn a() {}"),
        Err(super::InMemoryParseError::RequiresDisk)
    );
}

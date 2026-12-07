use super::RouterAdapter;
use crate::adapter::test_support::{VocabAdapter, symbol};
use crate::adapter::{LanguageAdapter, SymbolAnalysis};
use sace_model::{Snapshot, SymbolVersion};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A child that offers a batch and counts how often it was taken.
struct BatchChild {
    inner: VocabAdapter,
    batches: Arc<AtomicUsize>,
}

crate::delegate_language_adapter! {
    impl LanguageAdapter for BatchChild => |this| this.inner;
    fn analyze_symbols_with_doc(
        &self,
        overlay: &Snapshot,
        symbols: &[&SymbolVersion],
    ) -> Option<Vec<Result<SymbolAnalysis, String>>> {
        self.batches.fetch_add(1, Ordering::Relaxed);
        Some(
            symbols
                .iter()
                .map(|symbol| self.inner.analyze_symbol_with_doc(overlay, symbol))
                .collect(),
        )
    }
}

/// The router kept the trait's `None` default, so a bulk move paid one language-view copy and
/// one child setup per symbol.
#[test]
fn a_single_language_batch_reaches_the_child_once_and_matches_one_at_a_time() {
    let batches = Arc::new(AtomicUsize::new(0));
    let child = BatchChild {
        inner: VocabAdapter::default(),
        batches: Arc::clone(&batches),
    };
    let router = RouterAdapter::new().with("toy", Box::new(child));
    let overlay = Snapshot::from_maps(BTreeMap::new(), BTreeMap::new());
    let first = symbol("pub", "fn a() {}");
    let second = symbol("pub", "fn b() {}");
    let in_one_pass = router.analyze_symbols_with_doc(&overlay, &[&first, &second]);
    let one_at_a_time: Vec<_> = [&first, &second]
        .into_iter()
        .map(|symbol| router.analyze_symbol_with_doc(&overlay, symbol))
        .collect();
    assert_eq!(in_one_pass, Some(one_at_a_time));
    assert_eq!(batches.load(Ordering::Relaxed), 1);

    let mut foreign = first.clone();
    foreign.language = "other".into();
    let mixed = router.analyze_symbols_with_doc(&overlay, &[&first, &foreign]);
    assert_eq!(
        mixed, None,
        "a mixed batch is analysed one symbol at a time"
    );
    assert_eq!(batches.load(Ordering::Relaxed), 1);
}

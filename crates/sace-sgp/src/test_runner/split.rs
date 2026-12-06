//! Pure, language-agnostic per-target batch splitting for cached test runs.
//!
//! Splits an ordered list of test targets into cache hits and cache misses while
//! enforcing `NoCachedFailure`: any lookup result with a non-zero `exit_code` is
//! strictly rejected and treated as a cache miss.

use sace_engine::{CachedTestResult, check_cacheable_test_result};

/// Partition of requested test targets into verified cache hits and misses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetSplitPlan<T> {
    /// Targets satisfied by a verified passing (`exit_code == 0`) cache entry,
    /// in their original input order.
    pub hits: Vec<(T, CachedTestResult)>,
    /// Targets that missed the cache (or whose lookup returned a non-passing entry),
    /// in their original input order.
    pub misses: Vec<T>,
}

impl<T> TargetSplitPlan<T> {
    /// Returns `true` when every requested target was served from cache
    /// (at least one hit and zero misses).
    pub fn is_full_hit(&self) -> bool {
        self.misses.is_empty() && !self.hits.is_empty()
    }
}

/// Partition `targets` into cache hits and misses using `lookup`.
///
/// - Preserves the exact relative input order within `hits` and `misses`.
/// - Strictly enforces `NoCachedFailure` via [`check_cacheable_test_result`]:
///   any lookup entry with `exit_code != 0` is rejected and placed in `misses`.
pub fn split_cached_targets<T, F>(targets: Vec<T>, mut lookup: F) -> TargetSplitPlan<T>
where
    F: FnMut(&T) -> Option<CachedTestResult>,
{
    let mut hits = Vec::new();
    let mut misses = Vec::new();

    for target in targets {
        match lookup(&target) {
            Some(entry) if check_cacheable_test_result(&entry).is_ok() => {
                hits.push((target, entry));
            }
            Some(_) | None => {
                misses.push(target);
            }
        }
    }

    TargetSplitPlan { hits, misses }
}

/// Deterministically reconstruct combined `(stdout, stderr)` from cached target
/// hits followed by the live execution output of missed targets.
pub fn merge_split_outputs(
    hits: &[(String, CachedTestResult)],
    miss_stdout: &str,
    miss_stderr: &str,
) -> (String, String) {
    let push_section = |buf: &mut String, section: &str| {
        if section.is_empty() {
            return;
        }
        if !buf.is_empty() && !buf.ends_with('\n') {
            buf.push('\n');
        }
        buf.push_str(section);
    };

    let mut stdout = String::new();
    let mut stderr = String::new();

    for (target, entry) in hits {
        push_section(&mut stdout, &format!("[cached: {target}]"));
        push_section(&mut stdout, &entry.stdout_tail);
        if !entry.stderr_tail.is_empty() {
            push_section(&mut stderr, &format!("[cached: {target}]"));
            push_section(&mut stderr, &entry.stderr_tail);
        }
    }

    push_section(&mut stdout, miss_stdout);
    push_section(&mut stderr, miss_stderr);

    (stdout, stderr)
}

#[cfg(test)]
mod tests {
    use super::{merge_split_outputs, split_cached_targets};
    use sace_engine::CachedTestResult;
    use std::collections::BTreeMap;

    fn sample_entry(exit_code: i32, stdout: &str, stderr: &str) -> CachedTestResult {
        CachedTestResult {
            exit_code,
            stdout_tail: stdout.to_owned(),
            stderr_tail: stderr.to_owned(),
            duration_ms: 42,
            created_at: 1_000,
            last_used_at: 1_000,
        }
    }

    #[test]
    fn empty_targets_returns_empty_plan_and_not_full_hit() {
        let plan =
            split_cached_targets(Vec::<String>::new(), |_| Some(sample_entry(0, "ok\n", "")));
        assert!(plan.hits.is_empty());
        assert!(plan.misses.is_empty());
        assert!(!plan.is_full_hit());
    }

    #[test]
    fn all_hits_marks_full_hit_and_preserves_order() {
        let targets = vec!["pkg-c".to_owned(), "pkg-a".to_owned(), "pkg-b".to_owned()];
        let plan = split_cached_targets(targets, |t| {
            Some(sample_entry(0, &format!("pass {t}\n"), ""))
        });
        assert!(plan.is_full_hit());
        assert!(plan.misses.is_empty());
        let hit_names: Vec<&str> = plan.hits.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(hit_names, vec!["pkg-c", "pkg-a", "pkg-b"]);
    }

    #[test]
    fn all_misses_preserves_order_and_not_full_hit() {
        let targets = vec!["t3".to_owned(), "t1".to_owned(), "t2".to_owned()];
        let plan = split_cached_targets(targets, |_| None);
        assert!(!plan.is_full_hit());
        assert!(plan.hits.is_empty());
        assert_eq!(plan.misses, vec!["t3", "t1", "t2"]);
    }

    #[test]
    fn partial_hits_preserve_input_order() {
        let mut cache = BTreeMap::new();
        cache.insert("b".to_owned(), sample_entry(0, "ok b\n", ""));
        cache.insert("d".to_owned(), sample_entry(0, "ok d\n", ""));

        let targets = vec![
            "a".to_owned(),
            "b".to_owned(),
            "c".to_owned(),
            "d".to_owned(),
            "e".to_owned(),
        ];
        let plan = split_cached_targets(targets, |t| cache.get(t).cloned());
        assert!(!plan.is_full_hit());
        let hit_names: Vec<&str> = plan.hits.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(hit_names, vec!["b", "d"]);
        assert_eq!(plan.misses, vec!["a", "c", "e"]);
    }

    #[test]
    fn rejects_nonzero_exit_code_from_lookup_as_miss() {
        let mut cache = BTreeMap::new();
        cache.insert("ok".to_owned(), sample_entry(0, "passed\n", ""));
        cache.insert("fail_pos".to_owned(), sample_entry(1, "failed\n", "err\n"));
        cache.insert("fail_neg".to_owned(), sample_entry(-1, "killed\n", ""));
        cache.insert("fail_101".to_owned(), sample_entry(101, "panic\n", ""));

        let targets = vec![
            "fail_pos".to_owned(),
            "ok".to_owned(),
            "fail_neg".to_owned(),
            "fail_101".to_owned(),
        ];
        let plan = split_cached_targets(targets, |t| cache.get(t).cloned());
        assert!(!plan.is_full_hit());
        let hit_names: Vec<&str> = plan.hits.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(hit_names, vec!["ok"]);
        assert_eq!(plan.misses, vec!["fail_pos", "fail_neg", "fail_101"]);
    }

    #[test]
    fn merge_split_outputs_reconstructs_deterministically() {
        assert_eq!(
            merge_split_outputs(&[], "miss out\n", "miss err\n"),
            ("miss out\n".to_owned(), "miss err\n".to_owned())
        );

        let hits = vec![
            (
                "alpha".to_owned(),
                sample_entry(0, "ok alpha", "warn alpha"),
            ),
            ("beta".to_owned(), sample_entry(0, "ok beta\n", "")),
        ];
        let (stdout, stderr) = merge_split_outputs(&hits, "ok gamma\n", "warn gamma\n");
        assert_eq!(
            stdout,
            "[cached: alpha]\nok alpha\n[cached: beta]\nok beta\nok gamma\n"
        );
        assert_eq!(stderr, "[cached: alpha]\nwarn alpha\nwarn gamma\n");

        let clean_hits = vec![("only".to_owned(), sample_entry(0, "ok only\n", ""))];
        let (stdout2, stderr2) = merge_split_outputs(&clean_hits, "", "");
        assert_eq!(stdout2, "[cached: only]\nok only\n");
        assert_eq!(stderr2, "");
    }
}

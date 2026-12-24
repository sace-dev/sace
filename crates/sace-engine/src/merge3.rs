//! Language-agnostic 3-way sequence merge (issue #280): `diff3` over two Myers LCS matchings,
//! std-only.
//!
//! [`merge3`] merges two edits `a` and `b` of a common `base` sequence. A region both sides left
//! as in `base` is kept; a region only one side changed takes that side; a region both sides
//! changed identically is taken once. A region both sides changed DIFFERENTLY is handed to the
//! caller's `on_conflict`, which either resolves it (`Some`) or fails the merge (`None`).
//!
//! [`merge_text`] is the line merge of symbol bodies (overlapping line edits fail), and
//! [`unordered_chunk_merge`] the `on_conflict` of order-insensitive lists (container imports and
//! dependency entries): concurrent insertions and removals are combined in a canonical order,
//! while two different rewrites of the same base entry still fail.
//!
//! Every result depends only on `(base, {a, b})`: [`merge3`] with a symmetric `on_conflict` is
//! commutative in `a` / `b` (`proofs/SACE/Merge.lean` §`ContentRankSeparation`).

/// Largest edit distance [`lcs_matching`] explores. A larger rewrite is never auto-merged (the
/// caller reports a conflict), so memory stays bounded by `O(MAX_EDIT_DISTANCE^2)`.
const MAX_EDIT_DISTANCE: usize = 2048;

/// For each index of `base`, the index of `other` it is matched with by a longest common
/// subsequence (strictly increasing over the matched entries), or `None` when the edit distance
/// exceeds [`MAX_EDIT_DISTANCE`]. Common prefixes and suffixes are matched directly.
pub fn lcs_matching<T: PartialEq>(base: &[T], other: &[T]) -> Option<Vec<Option<usize>>> {
    let mut out = vec![None; base.len()];
    let prefix = base.iter().zip(other).take_while(|(x, y)| x == y).count();
    let suffix = base[prefix..]
        .iter()
        .rev()
        .zip(other[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    for (i, slot) in out.iter_mut().enumerate().take(prefix) {
        *slot = Some(i);
    }
    let (base_end, other_end) = (base.len() - suffix, other.len() - suffix);
    for k in 0..suffix {
        if let Some(slot) = out.get_mut(base_end + k) {
            *slot = Some(other_end + k);
        }
    }
    for (bi, oi) in myers(&base[prefix..base_end], &other[prefix..other_end])? {
        if let Some(slot) = out.get_mut(prefix + bi) {
            *slot = Some(prefix + oi);
        }
    }
    Some(out)
}

/// [`lcs_matching`] from the end of both: among equal entries it can match other ones. An edit has
/// one reading only if both matchings give the same result.
pub fn lcs_matching_from_end<T: PartialEq>(base: &[T], other: &[T]) -> Option<Vec<Option<usize>>> {
    let reversed = |entries: &[T]| -> Vec<usize> { (0..entries.len()).rev().collect() };
    let entries = |entries: &'_ [T], order: Vec<usize>| -> Option<Vec<usize>> {
        // Every entry as the position of the first one equal to it.
        order
            .into_iter()
            .map(|at| {
                let entry = entries.get(at)?;
                let known = base.iter().position(|known| known == entry);
                Some(known.unwrap_or(base.len() + at))
            })
            .collect()
    };
    let matching = lcs_matching(
        &entries(base, reversed(base))?,
        &entries(other, reversed(other))?,
    )?;
    Some(
        matching
            .into_iter()
            .rev()
            .map(|at| at.map(|at| other.len() - 1 - at))
            .collect(),
    )
}

/// Myers' `O((N + M) * D)` greedy LCS: the matched `(left_index, right_index)` pairs,
/// ascending. Each round `d` stores only the `2d + 1` diagonals it can reach, so memory is
/// `O(D^2)`.
fn myers<T: PartialEq>(left: &[T], right: &[T]) -> Option<Vec<(usize, usize)>> {
    let (len_l, len_r) = (signed(left.len())?, signed(right.len())?);
    let max = len_l + len_r;
    let width = usize::try_from(2 * max + 3).ok()?;
    let offset = max + 1;
    let mut frontier = vec![0_isize; width];
    let mut trace: Vec<Vec<isize>> = Vec::new();
    let at = |row: &[isize], diag: isize| -> isize {
        usize::try_from(offset + diag)
            .ok()
            .and_then(|i| row.get(i))
            .copied()
            .unwrap_or(0)
    };
    let mut found = None;
    'rounds: for dist in 0..=max {
        if usize::try_from(dist).ok()? > MAX_EDIT_DISTANCE {
            return None;
        }
        let lo = usize::try_from(offset - dist).ok()?;
        let hi = usize::try_from(offset + dist).ok()?;
        trace.push(frontier.get(lo..=hi)?.to_vec());
        let mut diag = -dist;
        while diag <= dist {
            let down = diag == -dist
                || (diag != dist && at(&frontier, diag - 1) < at(&frontier, diag + 1));
            let mut li = if down {
                at(&frontier, diag + 1)
            } else {
                at(&frontier, diag - 1) + 1
            };
            let mut ri = li - diag;
            while li < len_l && ri < len_r && item(left, li)? == item(right, ri)? {
                li += 1;
                ri += 1;
            }
            *frontier.get_mut(usize::try_from(offset + diag).ok()?)? = li;
            if li >= len_l && ri >= len_r {
                found = Some(dist);
                break 'rounds;
            }
            diag += 2;
        }
    }
    let rounds = found?;
    let mut pairs = Vec::new();
    let (mut li, mut ri) = (len_l, len_r);
    for dist in (0..=rounds).rev() {
        let row = trace.get(usize::try_from(dist).ok()?)?;
        let get = |diag: isize| -> isize {
            usize::try_from(diag + dist)
                .ok()
                .and_then(|i| row.get(i))
                .copied()
                .unwrap_or(0)
        };
        let diag = li - ri;
        let prev_diag = if diag == -dist || (diag != dist && get(diag - 1) < get(diag + 1)) {
            diag + 1
        } else {
            diag - 1
        };
        let from_left = get(prev_diag);
        let from_right = from_left - prev_diag;
        while li > from_left && ri > from_right {
            li -= 1;
            ri -= 1;
            pairs.push((usize::try_from(li).ok()?, usize::try_from(ri).ok()?));
        }
        if dist > 0 {
            li = from_left;
            ri = from_right;
        }
    }
    pairs.reverse();
    Some(pairs)
}

fn signed(n: usize) -> Option<isize> {
    isize::try_from(n).ok()
}

fn item<T>(s: &[T], i: isize) -> Option<&T> {
    s.get(usize::try_from(i).ok()?)
}

/// 3-way merge of `left` and `right` against `base` (`diff3`). Stable regions (matched in all three)
/// are kept; between them, a chunk only one side changed takes that side, a chunk both sides
/// changed identically is taken once, and any other chunk goes to `on_conflict(base, left, right)`
/// (`None` fails the whole merge). `None` also when the edit distance is too large to diff.
pub fn merge3<T: PartialEq + Clone>(
    base: &[T],
    left: &[T],
    right: &[T],
    mut on_conflict: impl FnMut(&[T], &[T], &[T]) -> Option<Vec<T>>,
) -> Option<Vec<T>> {
    if left == right || right == base {
        return Some(left.to_vec());
    }
    if left == base {
        return Some(right.to_vec());
    }
    let to_left = lcs_matching(base, left)?;
    let to_right = lcs_matching(base, right)?;
    let matched = |at: usize| -> (Option<usize>, Option<usize>) {
        (
            to_left.get(at).copied().flatten(),
            to_right.get(at).copied().flatten(),
        )
    };
    let mut out = Vec::with_capacity(base.len().max(left.len()).max(right.len()));
    let (mut bi, mut li, mut ri) = (0, 0, 0);
    loop {
        while bi < base.len() && matched(bi) == (Some(li), Some(ri)) {
            out.push(base.get(bi)?.clone());
            bi += 1;
            li += 1;
            ri += 1;
        }
        if bi >= base.len() && li >= left.len() && ri >= right.len() {
            return Some(out);
        }
        // The next base entry matched on BOTH sides closes the unstable chunk.
        let (bi2, li2, ri2) = (bi..base.len())
            .find_map(|at| match matched(at) {
                (Some(l), Some(r)) => Some((at, l, r)),
                _ => None,
            })
            .unwrap_or((base.len(), left.len(), right.len()));
        let (chunk_b, chunk_l, chunk_r) =
            (base.get(bi..bi2)?, left.get(li..li2)?, right.get(ri..ri2)?);
        if chunk_l == chunk_b {
            out.extend_from_slice(chunk_r);
        } else if chunk_r == chunk_b || chunk_l == chunk_r {
            out.extend_from_slice(chunk_l);
        } else {
            out.extend(on_conflict(chunk_b, chunk_l, chunk_r)?);
        }
        (bi, li, ri) = (bi2, li2, ri2);
    }
}

/// Line-level 3-way merge of a text (`git merge-file` semantics without markers): `None` when
/// both sides changed overlapping lines differently. Line endings are kept exactly.
///
/// Every line is content, blank ones included (issue #296): the engine cannot tell a Markdown
/// paragraph break or a line of a multi-line string literal from layout, so two different
/// blank-line edits at one point conflict like any other overlap. Member layout that must merge
/// structurally is kept out of parent bodies by the adapters (`sace_host::cut_children` moves a
/// run's separators into the children's slot ranks).
pub fn merge_text(base: &str, a: &str, b: &str) -> Option<String> {
    let lines = |s: &str| -> Vec<String> { s.split_inclusive('\n').map(str::to_owned).collect() };
    merge3(&lines(base), &lines(a), &lines(b), |_, _, _| None).map(|v| v.concat())
}

/// `on_conflict` for order-insensitive lists (container imports, dependency entries): the
/// chunk keeps the base entries neither side removed, then each side's additions (the smaller
/// block by `key` first, never an entry twice). It fails closed whenever a base entry BOTH sides
/// removed was not replaced identically by both (issue #296): one side deleting it while the
/// other rewrote it (keeping the rewrite silently drops the deletion; dropping it silently loses
/// the edit), or both rewriting it differently (keeping both would emit e.g. two versions of one
/// `use` line). Symmetric in `a` / `b`, so [`merge3`] with it stays commutative.
pub fn unordered_chunk_merge<T: Clone + PartialEq, K: Ord>(
    key: impl Fn(&T) -> K,
) -> impl Fn(&[T], &[T], &[T]) -> Option<Vec<T>> {
    move |base, a, b| {
        let removed =
            |side: &[T]| -> Vec<T> { base.iter().filter(|x| !side.contains(x)).cloned().collect() };
        let added =
            |side: &[T]| -> Vec<T> { side.iter().filter(|x| !base.contains(x)).cloned().collect() };
        let (removed_a, removed_b) = (removed(a), removed(b));
        let (added_a, added_b) = (added(a), added(b));
        let same_additions = added_a.iter().all(|x| added_b.contains(x))
            && added_b.iter().all(|x| added_a.contains(x));
        if removed_a.iter().any(|x| removed_b.contains(x)) && !same_additions {
            return None;
        }
        let mut out: Vec<T> = base
            .iter()
            .filter(|x| !removed_a.contains(x) && !removed_b.contains(x))
            .cloned()
            .collect();
        let ka: Vec<K> = added_a.iter().map(&key).collect();
        let kb: Vec<K> = added_b.iter().map(&key).collect();
        let (first, second) = if ka <= kb {
            (added_a, added_b)
        } else {
            (added_b, added_a)
        };
        for x in first.into_iter().chain(second) {
            if !out.contains(&x) {
                out.push(x);
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(s: &str) -> Vec<&str> {
        s.split('\n').collect()
    }

    #[test]
    fn myers_matches_a_longest_common_subsequence() {
        let a: Vec<char> = "ABCABBA".chars().collect();
        let b: Vec<char> = "CBABAC".chars().collect();
        let pairs = myers(&a, &b).unwrap();
        assert_eq!(pairs.len(), 4);
        assert!(pairs.windows(2).all(|w| w[0].0 < w[1].0 && w[0].1 < w[1].1));
        assert!(pairs.iter().all(|(x, y)| a[*x] == b[*y]));
        assert_eq!(myers::<char>(&[], &[]).unwrap(), vec![]);
        assert_eq!(myers(&a, &[]).unwrap(), vec![]);
    }

    #[test]
    fn non_overlapping_edits_merge_and_commute() {
        let base = "trait T {\n    fn a();\n\n    fn b();\n}\n";
        let left = "trait T {\n    fn a();\n    fn a2();\n\n    fn b();\n}\n";
        let right = "trait T {\n    fn a();\n\n    fn b();\n    fn b2();\n}\n";
        let merged = merge_text(base, left, right).unwrap();
        assert_eq!(
            merged,
            "trait T {\n    fn a();\n    fn a2();\n\n    fn b();\n    fn b2();\n}\n"
        );
        assert_eq!(merge_text(base, right, left).unwrap(), merged);
    }

    #[test]
    fn overlapping_edits_conflict() {
        let base = "fn f() {\n    one();\n}\n";
        let left = "fn f() {\n    left();\n}\n";
        let right = "fn f() {\n    right();\n}\n";
        assert_eq!(merge_text(base, left, right), None);
        // Two different insertions at the very same point are a conflict too.
        let left = "fn f() {\n    one();\n    l();\n}\n";
        let right = "fn f() {\n    one();\n    r();\n}\n";
        assert_eq!(merge_text(base, left, right), None);
        // The same edit on both sides is taken once.
        assert_eq!(
            merge_text(base, left, left).as_deref(),
            Some(left),
            "identical edits"
        );
    }

    #[test]
    fn one_sided_and_identical_edits() {
        let base = lines("a b c");
        let edited = lines("a X c");
        assert_eq!(
            merge3(&base, &edited, &base, |_, _, _| None).unwrap(),
            edited
        );
        assert_eq!(
            merge3(&base, &base, &edited, |_, _, _| None).unwrap(),
            edited
        );
    }

    #[test]
    fn unordered_chunks_combine_canonically_and_never_duplicate() {
        let v = |xs: &[&str]| -> Vec<String> { xs.iter().map(|x| (*x).to_string()).collect() };
        let base = v(&["use a;", "use z;"]);
        let left = v(&["use a;", "use m;", "use z;"]);
        let right = v(&["use a;", "use b;", "use z;"]);
        let u = unordered_chunk_merge(String::clone);
        let lr = merge3(&base, &left, &right, &u).unwrap();
        let rl = merge3(&base, &right, &left, &u).unwrap();
        assert_eq!(lr, rl);
        assert_eq!(lr, v(&["use a;", "use b;", "use m;", "use z;"]));
        // Both sides EDIT the same import line differently: never both lines.
        let edit_l = v(&["use a::{x, y};", "use z;"]);
        let edit_r = v(&["use a::{x, w};", "use z;"]);
        assert_eq!(merge3(&base, &edit_l, &edit_r, &u), None);
        assert_eq!(merge3(&base, &edit_r, &edit_l, &u), None);
        // The same edit on both sides is taken once.
        assert_eq!(merge3(&base, &edit_l, &edit_l, &u).unwrap(), edit_l);
        // Adjacent edits of DIFFERENT lines combine; a removal next to an addition combines.
        let adj_l = v(&["use a::{x};", "use z;"]);
        let adj_r = v(&["use a;", "use z::{q};"]);
        assert_eq!(
            merge3(&base, &adj_l, &adj_r, &u).unwrap(),
            v(&["use a::{x};", "use z::{q};"])
        );
        let drop_a = v(&["use z;"]);
        let add_c = v(&["use a;", "use c;", "use z;"]);
        assert_eq!(
            merge3(&base, &drop_a, &add_c, &u).unwrap(),
            v(&["use c;", "use z;"])
        );
        assert_eq!(
            merge3(&base, &add_c, &drop_a, &u).unwrap(),
            v(&["use c;", "use z;"])
        );
    }

    /// Issue #296, failing before the fix: two different blank-line insertions at one point were
    /// both kept, silently rewriting text whose blank lines are content (a Markdown section, a
    /// multi-line string literal). They conflict now, in either order; blank-line edits away
    /// from the other side's edit still merge.
    #[test]
    fn concurrent_blank_line_edits_at_one_point_conflict() {
        let cases = [
            // Markdown: one side adds a paragraph break, the other two.
            (
                "# T\npara1\n\npara2\n",
                "# T\npara1\n\n\npara2\n",
                "# T\npara1\n\n\n\npara2\n",
            ),
            // A string literal's blank line: each side widens it differently.
            (
                "let s = \"x\n\ny\";\n",
                "let s = \"x\n\n\ny\";\n",
                "let s = \"x\n\n\n\ny\";\n",
            ),
            // Whitespace-only lines (the pre-#296 member-slot shape) are not special either.
            (
                "impl A {\n    \n    \n}\n",
                "impl A {\n    \n    \n    \n}\n",
                "impl A {\n    \n    \n    \n    \n}\n",
            ),
            // One side joins two paragraphs, the other keeps them apart.
            ("para1\n\n\npara2\n", "para1\n\npara2\n", "para1\npara2\n"),
        ];
        for (base, left, right) in cases {
            assert_eq!(merge_text(base, left, right), None, "{base:?}");
            assert_eq!(merge_text(base, right, left), None, "{base:?}");
        }
        let base = "a\n\nb\n\nc\n";
        let left = "a\n\n\nb\n\nc\n";
        let right = "a\n\nb\n\nc\nd\n";
        assert_eq!(
            merge_text(base, left, right).as_deref(),
            Some("a\n\n\nb\n\nc\nd\n")
        );
        assert_eq!(
            merge_text(base, right, left).as_deref(),
            Some("a\n\n\nb\n\nc\nd\n")
        );
    }

    /// Issue #296, failing before the fix: one side edits an import line, the other deletes it.
    /// Only the side with an addition was checked, so the merge silently kept the edit and
    /// dropped the deletion. Delete vs. modify now conflicts in either order; agreeing
    /// deletions and identical rewrites still merge.
    #[test]
    fn unordered_chunks_conflict_on_delete_vs_modify() {
        let v = |xs: &[&str]| -> Vec<String> { xs.iter().map(|x| (*x).to_string()).collect() };
        let u = unordered_chunk_merge(String::clone);
        let base = v(&["use a;", "use z;"]);
        let edited = v(&["use a::{x};", "use z;"]);
        let deleted = v(&["use z;"]);
        assert_eq!(merge3(&base, &edited, &deleted, &u), None);
        assert_eq!(merge3(&base, &deleted, &edited, &u), None);
        // Straight on the chunk too (both sides removed `use a;`, only one replaced it).
        assert_eq!(u(&base[..1], &edited[..1], &[]), None);
        assert_eq!(u(&base[..1], &[], &edited[..1]), None);
        // Deleting while the other side also adds an unrelated line in the same chunk fails
        // closed as well: the chunk cannot tell an addition from a rewrite.
        let rewritten_and_added = v(&["use b;", "use z;"]);
        assert_eq!(merge3(&base, &deleted, &rewritten_and_added, &u), None);
        // Both delete: deleted. Both rewrite identically: one rewrite.
        assert_eq!(merge3(&base, &deleted, &deleted, &u).unwrap(), deleted);
        assert_eq!(
            u(&base[..1], &edited[..1], &edited[..1]).unwrap(),
            edited[..1].to_vec()
        );
        // One side edits a line the other kept: the edit wins.
        let added = v(&["use a;", "use b;", "use z;"]);
        assert_eq!(
            merge3(&base, &edited, &added, &u).unwrap(),
            v(&["use a::{x};", "use b;", "use z;"])
        );
    }

    #[test]
    fn huge_rewrites_are_not_diffed() {
        let a: Vec<u32> = (0..5000).collect();
        let b: Vec<u32> = (5000..10000).collect();
        assert!(lcs_matching(&a, &b).is_none());
    }
}

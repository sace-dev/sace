// Generic merge preserves imported member order only when every parent agrees and that
// order still describes the merged live symbols. The canonical fallback is already sorted
// by (rank, symbol ID). A parent can be missing or differ in order, membership, ranks, or version.
module mergeLayout {
  const ALWAYS_SORT: bool
  const SKIP_MEMBERSHIP: bool

  type Layout = { present: bool, members: List[str], version: int, ranks: str -> int }

  pure val CANONICAL: Layout = {
    present: true,
    members: ["class", "trivia", "method"],
    version: 0,
    ranks: Map("class" -> 1, "trivia" -> 2, "method" -> 3),
  }
  pure val IMPORTED: Layout = { ...CANONICAL, members: ["class", "method", "trivia"] }
  pure val REMOVED: Layout = {
    ...CANONICAL,
    members: ["class", "trivia"],
    ranks: Map("class" -> 1, "trivia" -> 2),
  }
  pure val RERANKED: Layout = {
    ...IMPORTED, ranks: Map("class" -> 1, "trivia" -> 2, "method" -> 4),
  }
  pure val EDITED: Layout = { ...CANONICAL, version: 1 }
  pure val DUPLICATED: Layout = { ...CANONICAL, members: ["class", "class", "method"] }
  pure val PARENTS = Set(CANONICAL, IMPORTED, REMOVED, RERANKED, EDITED, DUPLICATED,
    { ...REMOVED, present: false, members: [], ranks: Map() })

  pure def memberIds(members: List[str]): Set[str] =
    members.foldl(Set(), (ids, member) => ids.union(Set(member)))

  pure def matchesMerged(parent: Layout, merged: Layout): bool =
    parent.present and parent.version == merged.version and
    parent.members.length() == merged.members.length() and
    parent.members.foldl(true, (fits, member) =>
      fits and merged.ranks.keys().contains(member) and
      parent.ranks.get(member) == merged.ranks.get(member))

  pure def mergeOrder(parents: List[Layout], merged: Layout): List[str] = {
    val first = parents.head()
    val agreed = parents.foldl(true, (agrees, parent) =>
      agrees and parent.members == first.members and matchesMerged(parent, merged))
    val exactMembership = memberIds(first.members) == merged.ranks.keys()
    if (agreed and (exactMembership or SKIP_MEMBERSHIP) and not(ALWAYS_SORT)) first.members
      else merged.members
  }

  var result: { parents: List[Layout], merged: Layout, order: List[str] }
  var previewed: bool

  action init = all {
    result' = { parents: [CANONICAL, CANONICAL, CANONICAL], merged: CANONICAL, order: CANONICAL.members },
    previewed' = false,
  }

  action step =
    if (previewed) all { result' = result, previewed' = previewed }
    else {
      nondet left = PARENTS.oneOf()
      nondet right = PARENTS.oneOf()
      nondet third = PARENTS.oneOf()
      nondet merged = Set(CANONICAL, EDITED, REMOVED).oneOf()
      val parents = [left, right, third]
      all {
        result' = { parents: parents, merged: merged, order: mergeOrder(parents, merged) },
        previewed' = true,
      }
    }

  // Equal ordered member lists, versions, and live rank maps imply no layout change.
  val agrees =
    memberIds(result.parents.head().members) == result.merged.ranks.keys() and
    result.parents.foldl(true, (agreed, parent) =>
      agreed and parent.present and parent.members == result.parents.head().members and
      parent.ranks == result.merged.ranks and parent.version == result.merged.version)
  val preservesImportedOrder = (previewed and agrees) implies result.order == result.parents.head().members
  val canonicalOnDisagreement = (previewed and not(agrees)) implies result.order == result.merged.members
  val preservesMembership = previewed implies (
    result.order.length() == result.merged.members.length() and
    memberIds(result.order) == result.merged.ranks.keys())
  val permutationIndependent = previewed implies result.order ==
    mergeOrder([result.parents[2], result.parents[0], result.parents[1]], result.merged)
}

module mergeLayoutReal { import mergeLayout(ALWAYS_SORT = false, SKIP_MEMBERSHIP = false).* }
module mergeLayoutAlwaysSort { import mergeLayout(ALWAYS_SORT = true, SKIP_MEMBERSHIP = false).* }
module mergeLayoutSkipMembership { import mergeLayout(ALWAYS_SORT = false, SKIP_MEMBERSHIP = true).* }

// A SQLite commit transaction publishes the graph, source delta and ref together.
// The fault models a failed source read after the transaction built graph writes.
module source_inventory_core {
  const TORN: bool
  type Attempt = { expected: int, next: int, valid: bool }
  type Store = { head: int, graphs: Set[int], sources: Set[int], pending: Set[Attempt] }
  var store: Store

  action init = store' = { head: 0, graphs: Set(), sources: Set(), pending: Set() }

  action stage(a: Attempt): bool = all {
    not(store.graphs.contains(a.next)),
    store' = store.with("pending", store.pending.union(Set(a))),
  }

  action publish(a: Attempt): bool = all {
    store.pending.contains(a),
    store' = if (a.expected == store.head and not(store.graphs.contains(a.next)))
      if (a.valid)
        { head: a.next, graphs: store.graphs.union(Set(a.next)),
          sources: store.sources.union(Set(a.next)), pending: store.pending.exclude(Set(a)) }
      else if (TORN)
        { head: a.next, graphs: store.graphs.union(Set(a.next)),
          sources: store.sources, pending: store.pending.exclude(Set(a)) }
      else store.with("pending", store.pending.exclude(Set(a)))
    else store.with("pending", store.pending.exclude(Set(a))),
  }

  action crash = store' = store.with("pending", Set())

  action step = any {
    {
      nondet id = 1.to(3).oneOf()
      nondet valid = Set(false, true).oneOf()
      stage({ expected: store.head, next: id, valid: valid })
    },
    {
      nondet a = store.pending.oneOf()
      publish(a)
    },
    crash,
  }

  val invPaired = store.graphs == store.sources and
    (store.head == 0 or store.sources.contains(store.head))
  val obsPublished = store.head == 3 and store.sources.size() == 3
}

module source_inventory_real {
  import source_inventory_core(TORN = false).*
}

module source_inventory_torn {
  import source_inventory_core(TORN = true).*
}

// Graph MVCC accepts an edit staged at an earlier revision when its own symbol
// still matches. Its byte splice must then use the current revision's other span.
module native_splice_core {
  const STALE_SOURCE: bool
  type Spans = { first: int, second: int }
  type RawFile = { spans: Spans, outside: int }
  type Edit = { id: int, base: Spans, first: bool, value: int }
  type State = {
    graph: Spans, raw: RawFile, pending: Set[Edit], committed: Set[int],
    rebased: bool
  }
  var state: State

  pure def target(spans: Spans, first: bool): int =
    if (first) spans.first else spans.second

  pure def splice(spans: Spans, edit: Edit): Spans =
    if (edit.first) spans.with("first", edit.value) else spans.with("second", edit.value)

  action init = state' = {
    graph: { first: 0, second: 0 },
    raw: { spans: { first: 0, second: 0 }, outside: 42 },
    pending: Set(), committed: Set(), rebased: false
  }

  action stage(id: int, first: bool): bool = all {
    not(state.committed.contains(id)),
    not(state.pending.exists(edit => edit.id == id)),
    state' = state.with("pending", state.pending.union(Set({
      id: id, base: state.graph, first: first, value: id
    }))),
  }

  action land(edit: Edit): bool = all {
    state.pending.contains(edit),
    state' = if (target(state.graph, edit.first) == target(edit.base, edit.first))
      {
        graph: splice(state.graph, edit),
        raw: state.raw.with("spans", splice(
          if (STALE_SOURCE) edit.base else state.raw.spans, edit)),
        pending: state.pending.exclude(Set(edit)),
        committed: state.committed.union(Set(edit.id)),
        rebased: state.rebased or state.graph != edit.base,
      }
    else state.with("pending", state.pending.exclude(Set(edit))),
  }

  action step = any {
    {
      nondet id = 1.to(3).oneOf()
      nondet first = Set(false, true).oneOf()
      stage(id, first)
    },
    {
      nondet edit = state.pending.oneOf()
      land(edit)
    },
  }

  val invNativeSplice = state.raw.spans == state.graph and state.raw.outside == 42
  val obsOrthogonal = state.rebased and state.graph.first != 0 and state.graph.second != 0
}

module native_splice_real {
  import native_splice_core(STALE_SOURCE = false).*
}

module native_splice_stale {
  import native_splice_core(STALE_SOURCE = true).*
}

// A validated group records both history positions in one transaction. Failure
// preparing the second source must discard the first graph and source too.
module source_group_core {
  const LEAK_PREFIX: bool
  type State = {
    head: int, graphs: Set[int], sources: Set[int],
    landed: Set[int], refused: Set[int],
  }
  var state: State

  pure def first(batch: int): int = 2 * batch - 1
  pure def second(batch: int): int = 2 * batch

  action init = state' = {
    head: 0, graphs: Set(), sources: Set(), landed: Set(), refused: Set(),
  }

  action publish(batch: int, expected: int, secondReadable: bool): bool = all {
    not(state.landed.contains(batch) or state.refused.contains(batch)),
    state' = if (expected == state.head and secondReadable)
      {
        head: second(batch),
        graphs: state.graphs.union(Set(first(batch), second(batch))),
        sources: state.sources.union(Set(first(batch), second(batch))),
        landed: state.landed.union(Set(batch)),
        refused: state.refused,
      }
    else if (LEAK_PREFIX and expected == state.head)
      {
        ...state,
        head: first(batch),
        graphs: state.graphs.union(Set(first(batch))),
        sources: state.sources.union(Set(first(batch))),
        refused: state.refused.union(Set(batch)),
      }
    else state.with("refused", state.refused.union(Set(batch))),
  }

  action step = {
    nondet batch = 1.to(3).oneOf()
    nondet expected = Set(0, 2, 4, 6).oneOf()
    nondet secondReadable = Set(false, true).oneOf()
    publish(batch, expected, secondReadable)
  }

  val invAtomicGroup = state.graphs == state.sources and
    (state.head == 0 or state.landed.exists(batch => state.head == second(batch))) and
    state.landed.forall(batch => state.sources.contains(first(batch))
      and state.sources.contains(second(batch))) and
    state.refused.forall(batch => not(state.sources.contains(first(batch))
      or state.sources.contains(second(batch))))
  val obsAcceptedAndRefused = state.landed.size() == 1 and state.refused.size() == 1
}

module source_group_real {
  import source_group_core(LEAK_PREFIX = false).*
}

module source_group_prefix {
  import source_group_core(LEAK_PREFIX = true).*
}

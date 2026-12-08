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

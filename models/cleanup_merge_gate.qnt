// Issue #347: compare the merged rule's strength with the target's rule.
// The remaining count is computed on the candidate using the target's rule.
module cleanup_merge_gate {
  const SKIP_CLEANUP_GATE: bool

  type Landing = { before: int, after: int, remaining: int }
  var strength: int
  var last: Landing

  action init = all {
    strength' = 2,
    last' = { before: 2, after: 2, remaining: 1 },
  }

  action step = {
    // Strength zero represents removal. Strength one is weaker than strength two.
    nondet nextStrength = Set(0, 1, 2).oneOf()
    nondet remaining = Set(0, 1).oneOf()
    val allowed = SKIP_CLEANUP_GATE or nextStrength >= strength or remaining == 0
    all {
      strength' = if (allowed) nextStrength else strength,
      last' = if (allowed) { before: strength, after: nextStrength, remaining: remaining } else last,
    }
  }

  val UnfinishedCleanupsPreserved =
    last.remaining > 0 implies last.after >= last.before
}

module cleanup_merge_real {
  import cleanup_merge_gate(SKIP_CLEANUP_GATE = false).*
}

module cleanup_merge_bug {
  import cleanup_merge_gate(SKIP_CLEANUP_GATE = true).*
}

module cleanup_boundary_scan {
  const SCAN_BOUNDARY: bool

  var withinPart: int
  var acrossParts: int

  action init = all {
    withinPart' = 0,
    acrossParts' = 0,
  }

  action step = {
    // Summarize the disjoint matches in individual parts and the ordered container.
    nondet inside = Set(0, 1, 2).oneOf()
    nondet crossing = Set(0, 1, 2).oneOf()
    all {
      withinPart' = inside,
      acrossParts' = crossing,
    }
  }

  val remaining = withinPart + (if (SCAN_BOUNDARY) acrossParts else 0)
  val CountsEachOccurrence = remaining == withinPart + acrossParts
}

module cleanup_boundary_real {
  import cleanup_boundary_scan(SCAN_BOUNDARY = true).*
}

module cleanup_boundary_bug {
  import cleanup_boundary_scan(SCAN_BOUNDARY = false).*
}

// -*- mode: Bluespec; -*-
// Issue #25: Protected-branch `propose_merge` / `approve_merge` with bound ReviewPacket.
module bound_review_merge {
  const SKIP_DIGEST_REVERIFY: bool
  const ALLOW_DIRECT_WRITE: bool
  const SKIP_ADMIN_CHECK: bool

  type ReviewPacket = {
    sealed: bool, targetHead: int, sourceHead: int, policyDigest: int,
    packetDigest: int, approved: bool
  }
  type Landing = {
    landed: bool, direct: bool, admin: bool, sealedDigest: int, liveDigest: int,
    targetOk: bool, sourceOk: bool, policyOk: bool
  }

  pure val MAX_REV: int = 2
  pure val MAX_POLICY: int = 1
  pure val EMPTY_PACKET: ReviewPacket = {
    sealed: false, targetHead: -1, sourceHead: -1, policyDigest: -1, packetDigest: -1, approved: false
  }
  pure val NO_LANDING: Landing = {
    landed: false, direct: false, admin: false, sealedDigest: -1, liveDigest: -1,
    targetOk: true, sourceOk: true, policyOk: true
  }
  pure def computeDigest(t: int, s: int, p: int): int = t * 100 + s * 10 + p

  var mainHead: int
  var sourceHead: int
  var policyDigest: int
  var packet: ReviewPacket
  var lastLanding: Landing
  var lastReject: str

  action init = all {
    mainHead' = 0, sourceHead' = 1, policyDigest' = 0,
    packet' = EMPTY_PACKET, lastLanding' = NO_LANDING, lastReject' = "none",
  }

  action proposeMerge = all {
    packet' = {
      sealed: true, targetHead: mainHead, sourceHead: sourceHead, policyDigest: policyDigest,
      packetDigest: computeDigest(mainHead, sourceHead, policyDigest), approved: false,
    },
    mainHead' = mainHead, sourceHead' = sourceHead, policyDigest' = policyDigest,
    lastLanding' = lastLanding, lastReject' = "none",
  }

  action driftSource = all {
    sourceHead < MAX_REV, sourceHead' = sourceHead + 1,
    mainHead' = mainHead, policyDigest' = policyDigest,
    packet' = packet, lastLanding' = lastLanding, lastReject' = lastReject,
  }

  action driftTarget = all {
    mainHead < MAX_REV, mainHead' = mainHead + 1,
    sourceHead' = sourceHead, policyDigest' = policyDigest,
    packet' = packet, lastLanding' = lastLanding, lastReject' = lastReject,
  }

  action driftPolicy = all {
    policyDigest < MAX_POLICY, policyDigest' = policyDigest + 1,
    mainHead' = mainHead, sourceHead' = sourceHead,
    packet' = packet, lastLanding' = lastLanding, lastReject' = lastReject,
  }

  action directWrite(isAdmin: bool): bool = all {
    mainHead < MAX_REV,
    mainHead' = if (ALLOW_DIRECT_WRITE) mainHead + 1 else mainHead,
    sourceHead' = sourceHead, policyDigest' = policyDigest, packet' = packet,
    lastLanding' = if (ALLOW_DIRECT_WRITE) {
      landed: true, direct: true, admin: isAdmin, sealedDigest: -1,
      liveDigest: computeDigest(mainHead, sourceHead, policyDigest),
      targetOk: true, sourceOk: true, policyOk: true,
    } else lastLanding,
    lastReject' = if (ALLOW_DIRECT_WRITE) "none" else "direct_write",
  }

  action approveMerge(isAdmin: bool): bool = {
    val live = computeDigest(mainHead, sourceHead, policyDigest)
    val tOk = packet.targetHead == mainHead
    val sOk = packet.sourceHead == sourceHead
    val pOk = packet.policyDigest == policyDigest
    val dOk = packet.packetDigest == live
    val adminOk = SKIP_ADMIN_CHECK or isAdmin
    val freshOk = SKIP_DIGEST_REVERIFY or (dOk and tOk and sOk and pOk)
    val ok = adminOk and freshOk
    val reason =
      if (not(adminOk)) "non_admin"
      else if (packet.approved) "replay"
      else if (not(tOk)) "head_moved"
      else if (not(sOk)) "stale_source"
      else if (not(pOk)) "stale_policy"
      else "stale_digest"
    all {
      packet.sealed, mainHead < MAX_REV,
      mainHead' = if (ok) mainHead + 1 else mainHead,
      sourceHead' = sourceHead, policyDigest' = policyDigest,
      packet' = if (ok) { ...packet, approved: true } else packet,
      lastLanding' = if (ok) {
        landed: true, direct: false, admin: isAdmin, sealedDigest: packet.packetDigest,
        liveDigest: live, targetOk: tOk, sourceOk: sOk, policyOk: pOk,
      } else lastLanding,
      lastReject' = if (ok) "none" else reason,
    }
  }

  action step = {
    nondet isAdmin = Set(false, true).oneOf()
    any {
      proposeMerge, driftSource, driftTarget, driftPolicy,
      directWrite(isAdmin), approveMerge(isAdmin),
    }
  }

  val NoDirectWriteToProtected = not(lastLanding.direct)
  val NoStaleApprovalLands =
    (lastLanding.landed and not(lastLanding.direct)) implies
      (lastLanding.sealedDigest == lastLanding.liveDigest and
       lastLanding.targetOk and lastLanding.sourceOk and lastLanding.policyOk)
  val AdminOnlyApproval =
    (lastLanding.landed and not(lastLanding.direct)) implies lastLanding.admin
  val invAll = NoDirectWriteToProtected and NoStaleApprovalLands and AdminOnlyApproval

  val obsApprovedLanded = lastLanding.landed and not(lastLanding.direct) and lastLanding.admin
  val obsRejectedDirectWrite = lastReject == "direct_write"
  val obsRejectedNonAdmin = lastReject == "non_admin"
  val obsRejectedHeadMoved = lastReject == "head_moved"
  val obsRejectedStaleSource = lastReject == "stale_source"
  val obsRejectedStalePolicy = lastReject == "stale_policy"
  val obsRejectedReplay = lastReject == "replay"
}

module bound_review_merge_real {
  import bound_review_merge(SKIP_DIGEST_REVERIFY = false, ALLOW_DIRECT_WRITE = false, SKIP_ADMIN_CHECK = false).*
}
module bound_review_merge_bug {
  import bound_review_merge(SKIP_DIGEST_REVERIFY = true, ALLOW_DIRECT_WRITE = false, SKIP_ADMIN_CHECK = false).*
}
module bound_review_merge_bug_direct_write {
  import bound_review_merge(SKIP_DIGEST_REVERIFY = false, ALLOW_DIRECT_WRITE = true, SKIP_ADMIN_CHECK = false).*
}
module bound_review_merge_bug_skip_admin {
  import bound_review_merge(SKIP_DIGEST_REVERIFY = false, ALLOW_DIRECT_WRITE = false, SKIP_ADMIN_CHECK = true).*
}

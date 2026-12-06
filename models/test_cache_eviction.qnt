// -*- mode: Bluespec; -*-
// Model 40b: Byte-budgeted LRU eviction, freshness TTL, oversized-entry protection & portable import soundness.
module test_cache_eviction {
  const BUG_SKIP_BYTE_EVICTION: bool  const BUG_SERVE_EXPIRED: bool
  const BUG_EVICT_ON_OVERSIZED: bool  const BUG_IMPORT_FAILURE: bool

  pure val MAX_BYTES = 4  pure val MAX_ENTRIES = 2  pure val TTL = 2  pure val MAX_TIME = 3
  pure val KEYS: Set[int] = Set(1, 2, 3)  pure val SIZES: Set[int] = Set(1, 3, 5)
  pure val PRUNE_BYTES: Set[int] = Set(2, 4)  pure val PRUNE_AGES: Set[int] = Set(1, 2)

  type Entry = { sz: int, lastUsed: int, passed: bool }
  type ImportItem = { key: int, sz: int, passed: bool }
  type Meta = { evictedByBytes: bool, expiredMiss: bool, oversizedSkipped: bool, importKeptWithinBudget: bool }

  pure val BUNDLES: Set[List[ImportItem]] = Set(
    [{ key: 1, sz: 3, passed: true }, { key: 2, sz: 3, passed: true }],
    [{ key: 1, sz: 1, passed: false }, { key: 2, sz: 1, passed: true }],
    [{ key: 3, sz: 5, passed: true }, { key: 1, sz: 1, passed: true }]
  )

  pure def isExpired(lastUsed: int, t: int, ttl: int): bool = (t - lastUsed) > ttl
  pure def totalBytes(c: int -> Entry): int = c.keys().fold(0, (acc, k) => acc + c.get(k).sz)
  pure def removeKey(c: int -> Entry, k: int): int -> Entry = c.keys().exclude(Set(k)).mapBy(x => c.get(x))
  pure def removeExpired(c: int -> Entry, t: int, ttl: int): int -> Entry =
    c.keys().filter(k => not(isExpired(c.get(k).lastUsed, t, ttl))).mapBy(k => c.get(k))

  pure def pickLruFrom(c: int -> Entry, candidates: Set[int]): int =
    candidates.fold(0, (best, k) =>
      if (best == 0) k
      else if (c.get(k).lastUsed < c.get(best).lastUsed) k
      else if (c.get(k).lastUsed == c.get(best).lastUsed and k < best) k
      else best
    )
  pure def lruVictim(c: int -> Entry, protectKey: int): int = {
    val others = c.keys().exclude(Set(protectKey))
    if (others.size() > 0) pickLruFrom(c, others) else pickLruFrom(c, c.keys())
  }
  pure def evictStep(c: int -> Entry, maxBytes: int, maxEntries: int, skipByteEvict: bool, protectKey: int): int -> Entry = {
    val overEntries = c.keys().size() > maxEntries
    val overBytes = not(skipByteEvict) and totalBytes(c) > maxBytes
    if ((overEntries or overBytes) and c.keys().size() > 0) removeKey(c, lruVictim(c, protectKey)) else c
  }
  pure def evictToBudget(c: int -> Entry, maxBytes: int, maxEntries: int, skipByteEvict: bool, protectKey: int): int -> Entry = {
    val c1 = evictStep(c, maxBytes, maxEntries, skipByteEvict, protectKey)
    val c2 = evictStep(c1, maxBytes, maxEntries, skipByteEvict, protectKey)
    evictStep(c2, maxBytes, maxEntries, skipByteEvict, protectKey)
  }
  pure def applyImportItem(c: int -> Entry, it: ImportItem, t: int): int -> Entry =
    if (not(it.passed) and not(BUG_IMPORT_FAILURE)) c
    else if (it.sz > MAX_BYTES) c
    else evictToBudget(
      removeExpired(c, t, TTL).put(it.key, { sz: it.sz, lastUsed: t, passed: it.passed }),
      MAX_BYTES, MAX_ENTRIES, BUG_SKIP_BYTE_EVICTION, it.key
    )
  pure def applyImportBundle(c: int -> Entry, bundle: List[ImportItem], t: int): int -> Entry =
    bundle.foldl(c, (acc, it) => applyImportItem(acc, it, t))
  pure def bundlePassingBytes(bundle: List[ImportItem]): int =
    bundle.foldl(0, (acc, it) => if (it.passed and it.sz <= MAX_BYTES) acc + it.sz else acc)

  var now: int  var cache: int -> Entry  var lastHitExpired: bool  var oversizedEvicted: bool  var meta: Meta

  action init = all {
    now' = 0, cache' = Map(), lastHitExpired' = false, oversizedEvicted' = false,
    meta' = { evictedByBytes: false, expiredMiss: false, oversizedSkipped: false, importKeptWithinBudget: false },
  }

  action Put(key: int, sz: int, passed: bool): bool =
    if (not(passed)) all {
      now' = now, cache' = cache, lastHitExpired' = lastHitExpired, oversizedEvicted' = oversizedEvicted, meta' = meta,
    } else if (sz > MAX_BYTES) {
      val nextCache = if (BUG_EVICT_ON_OVERSIZED and cache.keys().size() > 0) removeKey(cache, lruVictim(cache, 0)) else cache
      all {
        now' = now, cache' = nextCache, lastHitExpired' = lastHitExpired,
        oversizedEvicted' = (oversizedEvicted or (nextCache != cache)),
        meta' = { ...meta, oversizedSkipped: meta.oversizedSkipped or (cache.keys().size() > 0) },
      }
    } else {
      val fresh = removeExpired(cache, now, TTL)
      val inserted = fresh.put(key, { sz: sz, lastUsed: now, passed: passed })
      val nextCache = evictToBudget(inserted, MAX_BYTES, MAX_ENTRIES, BUG_SKIP_BYTE_EVICTION, key)
      val didByteEvict = not(BUG_SKIP_BYTE_EVICTION) and totalBytes(inserted) > MAX_BYTES and
        inserted.keys().size() <= MAX_ENTRIES and nextCache.keys().size() < inserted.keys().size()
      all {
        now' = now, cache' = nextCache, lastHitExpired' = lastHitExpired, oversizedEvicted' = oversizedEvicted,
        meta' = { ...meta, evictedByBytes: meta.evictedByBytes or didByteEvict },
      }
    }

  action Get(key: int): bool = all {
    cache.keys().contains(key),
    val entry = cache.get(key)
    val expired = isExpired(entry.lastUsed, now, TTL)
    val served = not(expired) or BUG_SERVE_EXPIRED
    all {
      now' = now,
      cache' = if (served) cache.put(key, { ...entry, lastUsed: now }) else cache,
      lastHitExpired' = if (served) expired else lastHitExpired,
      oversizedEvicted' = oversizedEvicted,
      meta' = { ...meta, expiredMiss: meta.expiredMiss or (expired and not(served)) },
    }
  }

  action Prune(maxBytes: int, maxAge: int): bool = all {
    cache.keys().size() > 0, now' = now,
    cache' = evictToBudget(removeExpired(cache, now, maxAge), maxBytes, MAX_ENTRIES, BUG_SKIP_BYTE_EVICTION, 0),
    lastHitExpired' = lastHitExpired, oversizedEvicted' = oversizedEvicted, meta' = meta,
  }

  action Tick: bool = all {
    now < MAX_TIME, now' = now + 1, cache' = cache,
    lastHitExpired' = lastHitExpired, oversizedEvicted' = oversizedEvicted, meta' = meta,
  }

  action ImportBundle(bundle: List[ImportItem]): bool = {
    val nextCache = applyImportBundle(cache, bundle, now)
    val keptWithinBudget = bundlePassingBytes(bundle) > MAX_BYTES and nextCache.keys().size() > 0 and
      totalBytes(nextCache) <= MAX_BYTES and nextCache.keys().size() <= MAX_ENTRIES
    all {
      now' = now, cache' = nextCache, lastHitExpired' = lastHitExpired, oversizedEvicted' = oversizedEvicted,
      meta' = { ...meta, importKeptWithinBudget: meta.importKeptWithinBudget or keptWithinBudget },
    }
  }

  action step = {
    nondet key = KEYS.oneOf()  nondet sz = SIZES.oneOf()  nondet passed = Set(false, true).oneOf()
    nondet maxBytes = PRUNE_BYTES.oneOf()  nondet maxAge = PRUNE_AGES.oneOf()  nondet bundle = BUNDLES.oneOf()
    any { Put(key, sz, passed), Get(key), Prune(maxBytes, maxAge), Tick, ImportBundle(bundle) }
  }

  val invByteBudgetBounded = totalBytes(cache) <= MAX_BYTES
  val invEntryCapBounded = cache.keys().size() <= MAX_ENTRIES
  val invNoExpiredHit = not(lastHitExpired)
  val invNoCachedFailure = cache.keys().forall(k => cache.get(k).passed)
  val invOversizedDoesNotEvict = not(oversizedEvicted)
  val invAll = and { invByteBudgetBounded, invEntryCapBounded, invNoExpiredHit, invNoCachedFailure, invOversizedDoesNotEvict }
  val obsEvictedByBytes = meta.evictedByBytes
  val obsExpiredMiss = meta.expiredMiss
  val obsOversizedSkipped = meta.oversizedSkipped
  val obsImportKeptWithinBudget = meta.importKeptWithinBudget
}

module test_cache_eviction_real { import test_cache_eviction(BUG_SKIP_BYTE_EVICTION=false, BUG_SERVE_EXPIRED=false, BUG_EVICT_ON_OVERSIZED=false, BUG_IMPORT_FAILURE=false).* }
module test_cache_eviction_bug_skip_byte_eviction { import test_cache_eviction(BUG_SKIP_BYTE_EVICTION=true, BUG_SERVE_EXPIRED=false, BUG_EVICT_ON_OVERSIZED=false, BUG_IMPORT_FAILURE=false).* }
module test_cache_eviction_bug_serve_expired { import test_cache_eviction(BUG_SKIP_BYTE_EVICTION=false, BUG_SERVE_EXPIRED=true, BUG_EVICT_ON_OVERSIZED=false, BUG_IMPORT_FAILURE=false).* }
module test_cache_eviction_bug_evict_on_oversized { import test_cache_eviction(BUG_SKIP_BYTE_EVICTION=false, BUG_SERVE_EXPIRED=false, BUG_EVICT_ON_OVERSIZED=true, BUG_IMPORT_FAILURE=false).* }
module test_cache_eviction_bug_import_failure { import test_cache_eviction(BUG_SKIP_BYTE_EVICTION=false, BUG_SERVE_EXPIRED=false, BUG_EVICT_ON_OVERSIZED=false, BUG_IMPORT_FAILURE=true).* }

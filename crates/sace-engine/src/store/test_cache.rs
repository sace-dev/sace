//! Byte-budget, freshness TTL, and management traits for the content-addressed test result cache
//! (`models/test_cache.qnt`, `proofs/SACE/TestCache.lean`, #359).

use super::{CachedTestResult, MAX_TEST_CACHE_ENTRIES, StoreError};

/// Fallback byte budget when free disk space cannot be probed (`1 GiB`).
pub const DEFAULT_TEST_CACHE_MAX_BYTES: u64 = 1024 * 1024 * 1024;

/// Minimum auto-sized byte budget (`256 MiB`).
pub const MIN_AUTO_TEST_CACHE_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum auto-sized byte budget (`10 GiB`; explicit config/env may set higher).
pub const MAX_AUTO_TEST_CACHE_BYTES: u64 = 10 * 1024 * 1024 * 1024;

/// Default freshness TTL: evict entries untouched for more than 14 days.
pub const DEFAULT_TEST_CACHE_TTL_MS: u64 = 14 * 24 * 60 * 60 * 1_000;

/// Debounce window for LRU `last_used_at` updates on cache hits (`60s`), keeping hot hits
/// pure read-only lookups with zero disk writes.
pub const TEST_CACHE_TOUCH_DEBOUNCE_MS: u64 = 60 * 1_000;

/// Per-row metadata accounting overhead in bytes for budget enforcement.
pub const TEST_CACHE_ROW_OVERHEAD_BYTES: u64 = 64;

/// Threshold distinguishing Unix epoch millisecond timestamps (>= 2001-09-09) from small
/// synthetic timestamps used in deterministic unit tests.
pub const EPOCH_MS_THRESHOLD: u64 = 1_000_000_000_000;

/// Uncompressed accounted byte footprint for a cached test row (key + tails + fixed overhead).
#[must_use]
pub fn cached_test_raw_bytes(cache_key: &str, entry: &CachedTestResult) -> u64 {
    u64::try_from(cache_key.len())
        .unwrap_or(u64::MAX)
        .saturating_add(u64::try_from(entry.stdout_tail.len()).unwrap_or(u64::MAX))
        .saturating_add(u64::try_from(entry.stderr_tail.len()).unwrap_or(u64::MAX))
        .saturating_add(TEST_CACHE_ROW_OVERHEAD_BYTES)
}

/// Byte-budget, entry-ceiling, and freshness TTL policy for the test result cache (#359).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TestCacheConfig {
    pub max_bytes: u64,
    pub max_entries: usize,
    /// Freshness TTL in milliseconds (`0` disables age-based expiry).
    pub ttl_ms: u64,
    /// Minimum age gap before updating `last_used_at` on a hit (`0` always updates).
    pub touch_debounce_ms: u64,
}

impl Default for TestCacheConfig {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_TEST_CACHE_MAX_BYTES,
            max_entries: MAX_TEST_CACHE_ENTRIES,
            ttl_ms: DEFAULT_TEST_CACHE_TTL_MS,
            touch_debounce_ms: TEST_CACHE_TOUCH_DEBOUNCE_MS,
        }
    }
}

impl TestCacheConfig {
    /// Auto-size the byte budget from available disk space:
    /// `clamp(free / 20, 256 MiB, 10 GiB)` when `free >= 256 MiB`, capped at `free / 2` when
    /// free space is below `256 MiB`, and falling back to `1 GiB` when unknown.
    #[must_use]
    pub fn auto_for_free_bytes(free_bytes: Option<u64>) -> Self {
        let max_bytes = free_bytes.map_or(DEFAULT_TEST_CACHE_MAX_BYTES, |free| {
            if free < MIN_AUTO_TEST_CACHE_BYTES {
                free / 2
            } else {
                let five_percent = free / 20;
                five_percent.clamp(MIN_AUTO_TEST_CACHE_BYTES, MAX_AUTO_TEST_CACHE_BYTES)
            }
        });
        Self {
            max_bytes,
            ..Self::default()
        }
    }

    /// Build a cache config from available disk space overlaid with optional string overrides
    /// (pure helper — host/server layers pass environment or config strings in).
    #[must_use]
    pub fn with_overrides(
        free_bytes: Option<u64>,
        max_bytes_raw: Option<&str>,
        max_entries_raw: Option<&str>,
        ttl_secs_raw: Option<&str>,
    ) -> Self {
        let mut cfg = Self::auto_for_free_bytes(free_bytes);
        if let Some(raw) = max_bytes_raw
            && let Ok(bytes) = parse_byte_size(raw)
        {
            cfg.max_bytes = bytes;
        }
        if let Some(raw) = max_entries_raw
            && let Ok(entries) = raw.trim().parse::<usize>()
        {
            cfg.max_entries = entries;
        }
        if let Some(raw) = ttl_secs_raw
            && let Ok(secs) = raw.trim().parse::<u64>()
        {
            cfg.ttl_ms = secs.saturating_mul(1_000);
        }
        cfg
    }
}

/// Live storage and freshness metrics for `sace cache stats`.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct TestCacheStats {
    pub entries: usize,
    pub stored_bytes: u64,
    pub raw_bytes: u64,
    pub max_bytes: u64,
    pub max_entries: usize,
    pub ttl_ms: u64,
    pub oldest_used_at: Option<u64>,
    pub newest_used_at: Option<u64>,
    pub db_file_bytes: u64,
}

/// Explicit named overrides for [`TestCacheStore::prune_test_cache`], preventing positional swaps
/// between `max_age_ms` and `max_bytes`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TestCachePruneOptions {
    /// Override freshness TTL in milliseconds (`Some(0)` disables TTL expiry; `None` uses config).
    pub max_age_ms: Option<u64>,
    /// Override byte budget (`None` uses config).
    pub max_bytes: Option<u64>,
}

/// Summary returned by `sace cache prune`.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub struct TestCachePruneReport {
    pub evicted_expired: usize,
    pub evicted_lru: usize,
    pub freed_bytes: u64,
    pub remaining_entries: usize,
    pub remaining_bytes: u64,
}

/// One portable entry in a test-cache export/import bundle.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TestCacheExportEntry {
    pub cache_key: String,
    pub entry: CachedTestResult,
}

/// Management operations for a store's content-addressed test result cache (#359).
pub trait TestCacheStore {
    fn test_cache_stats(&self) -> Result<TestCacheStats, StoreError>;
    fn clear_test_cache(&mut self) -> Result<usize, StoreError>;
    fn prune_test_cache(
        &mut self,
        now_ms: u64,
        options: TestCachePruneOptions,
    ) -> Result<TestCachePruneReport, StoreError>;
    fn export_test_cache_entries(&self) -> Result<Vec<TestCacheExportEntry>, StoreError>;
    fn import_test_cache_entries(
        &mut self,
        entries: &[TestCacheExportEntry],
    ) -> Result<usize, StoreError>;
}

/// Return `true` when `last_used_at` is strictly expired relative to `now_ms` and `ttl_ms`.
#[must_use]
pub const fn is_cache_entry_expired(last_used_at: u64, now_ms: u64, ttl_ms: u64) -> bool {
    ttl_ms > 0 && now_ms > last_used_at && now_ms.saturating_sub(last_used_at) > ttl_ms
}

/// Parse a byte size string like `"512M"`, `"2G"`, `"10GiB"`, `"64K"`, or plain bytes `"1048576"`.
pub fn parse_byte_size(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("byte size must not be empty".to_owned());
    }
    let split = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    let num_part = &trimmed[..split];
    let unit_part = trimmed[split..].trim().to_ascii_lowercase();
    if num_part.is_empty() {
        return Err(format!("invalid byte size `{raw}`"));
    }
    let value: u64 = num_part
        .parse()
        .map_err(|_| format!("invalid byte size `{raw}`"))?;
    let mult: u64 = match unit_part.as_str() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        "t" | "tb" | "tib" => 1024 * 1024 * 1024 * 1024,
        _ => return Err(format!("unknown byte size unit in `{raw}`")),
    };
    value
        .checked_mul(mult)
        .ok_or_else(|| format!("byte size `{raw}` overflows u64"))
}

/// Parse a human duration like `"14d"`, `"24h"`, `"30m"`, `"60s"`, or `"500ms"` into milliseconds.
pub fn parse_duration_ms(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("duration must not be empty".to_owned());
    }
    let split = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    let num_part = &trimmed[..split];
    let unit_part = trimmed[split..].trim().to_ascii_lowercase();
    if num_part.is_empty() {
        return Err(format!("invalid duration `{raw}`"));
    }
    let value: u64 = num_part
        .parse()
        .map_err(|_| format!("invalid duration `{raw}`"))?;
    let mult: u64 = match unit_part.as_str() {
        "ms" => 1,
        "" | "s" | "sec" | "secs" => 1_000,
        "m" | "min" | "mins" => 60 * 1_000,
        "h" | "hr" | "hrs" => 60 * 60 * 1_000,
        "d" | "day" | "days" => 24 * 60 * 60 * 1_000,
        "w" | "wk" | "week" | "weeks" => 7 * 24 * 60 * 60 * 1_000,
        _ => return Err(format!("unknown duration unit in `{raw}`")),
    };
    value
        .checked_mul(mult)
        .ok_or_else(|| format!("duration `{raw}` overflows u64"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_budget_clamps_five_percent_between_256m_and_10g() {
        assert_eq!(
            TestCacheConfig::auto_for_free_bytes(None).max_bytes,
            DEFAULT_TEST_CACHE_MAX_BYTES
        );
        assert_eq!(TestCacheConfig::auto_for_free_bytes(Some(0)).max_bytes, 0);
        assert_eq!(
            TestCacheConfig::auto_for_free_bytes(Some(100 * 1024 * 1024)).max_bytes,
            50 * 1024 * 1024
        );
        assert_eq!(
            TestCacheConfig::auto_for_free_bytes(Some(1024 * 1024 * 1024)).max_bytes,
            MIN_AUTO_TEST_CACHE_BYTES
        );
        assert_eq!(
            TestCacheConfig::auto_for_free_bytes(Some(40 * 1024 * 1024 * 1024)).max_bytes,
            2 * 1024 * 1024 * 1024
        );
        assert_eq!(
            TestCacheConfig::auto_for_free_bytes(Some(1000 * 1024 * 1024 * 1024)).max_bytes,
            MAX_AUTO_TEST_CACHE_BYTES
        );
    }

    #[test]
    fn parses_byte_sizes_and_durations() {
        assert_eq!(parse_byte_size("512M").unwrap(), 512 * 1024 * 1024);
        assert_eq!(parse_byte_size("10GiB").unwrap(), 10 * 1024 * 1024 * 1024);
        assert_eq!(parse_byte_size("4096").unwrap(), 4096);
        assert!(parse_byte_size("bad").is_err());

        assert_eq!(parse_duration_ms("14d").unwrap(), DEFAULT_TEST_CACHE_TTL_MS);
        assert_eq!(
            parse_duration_ms("1week").unwrap(),
            7 * 24 * 60 * 60 * 1_000
        );
        assert_eq!(
            parse_duration_ms("2weeks").unwrap(),
            14 * 24 * 60 * 60 * 1_000
        );
        assert_eq!(parse_duration_ms("2h").unwrap(), 7_200_000);
        assert_eq!(parse_duration_ms("500ms").unwrap(), 500);
        assert!(parse_duration_ms("10x").is_err());
    }
}

//! Byte-budgeted LRU cache for image shrink results (pure data structure, no image codec work)
//!
//! The budget is an accounting figure, not an exact measure of process memory: a `Resized`
//! entry is charged its base64 length plus [`ENTRY_OVERHEAD`], a `Passthrough` entry only
//! [`ENTRY_OVERHEAD`]. Keys and values are fixed-size, so actual memory stays within a constant
//! factor of the accounted budget.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use parking_lot::Mutex;

use super::{ProcessedImage, ResizeConfig};

/// Fixed per-entry accounting charge.
///
/// Covers the HashMap entry (key + (value, tick)), the BTreeMap entry (tick + key copy) and
/// amortized empty hash slots / partially filled B-tree nodes. The raw structures add up to
/// about 160 bytes on 64-bit targets; 256 leaves more than 50% headroom (checked by a test).
pub(crate) const ENTRY_OVERHEAD: usize = 256;

/// Image format as used in cache keys and values (fixed-size, no heap allocation)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ImageKind {
    Png,
    Jpeg,
    Gif,
    Webp,
}

impl ImageKind {
    /// Case-insensitive; only the four canonical names map (`"jpg"` does not)
    pub(crate) fn parse(s: &str) -> Option<ImageKind> {
        if s.eq_ignore_ascii_case("png") {
            Some(ImageKind::Png)
        } else if s.eq_ignore_ascii_case("jpeg") {
            Some(ImageKind::Jpeg)
        } else if s.eq_ignore_ascii_case("gif") {
            Some(ImageKind::Gif)
        } else if s.eq_ignore_ascii_case("webp") {
            Some(ImageKind::Webp)
        } else {
            None
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ImageKind::Png => "png",
            ImageKind::Jpeg => "jpeg",
            ImageKind::Gif => "gif",
            ImageKind::Webp => "webp",
        }
    }
}

/// Cache key: content digest + declared format + every config field that affects the output
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct CacheKey {
    pub(crate) digest: [u8; 32],
    pub(crate) format: ImageKind,
    pub(crate) cfg: ResizeConfig,
}

/// Cached result of one `maybe_shrink_image` call
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CachedOutcome {
    /// Passed through unchanged: only the final (magic-byte corrected) format is kept,
    /// the data is copied from the caller's input on a hit
    Passthrough { format: ImageKind },
    /// Re-encoded: the result is kept
    Resized {
        format: ImageKind,
        data_base64: Arc<str>,
        original_bytes: usize,
    },
}

impl CachedOutcome {
    /// Returns `None` when the output format has no `ImageKind` (not cacheable)
    pub(crate) fn from_processed(p: &ProcessedImage) -> Option<CachedOutcome> {
        let format = ImageKind::parse(&p.format)?;
        if p.was_resized {
            Some(CachedOutcome::Resized {
                format,
                data_base64: Arc::from(p.data_base64.as_str()),
                original_bytes: p.original_bytes,
            })
        } else {
            Some(CachedOutcome::Passthrough { format })
        }
    }

    /// Rebuilds the `ProcessedImage` the uncached path would have returned for `input_base64`
    pub(crate) fn to_processed(&self, input_base64: &str) -> ProcessedImage {
        match self {
            CachedOutcome::Passthrough { format } => ProcessedImage {
                format: format.as_str().to_string(),
                data_base64: input_base64.to_string(),
                was_resized: false,
                original_bytes: input_base64.len(),
                final_bytes: input_base64.len(),
            },
            CachedOutcome::Resized {
                format,
                data_base64,
                original_bytes,
            } => ProcessedImage {
                format: format.as_str().to_string(),
                data_base64: data_base64.to_string(),
                was_resized: true,
                original_bytes: *original_bytes,
                final_bytes: data_base64.len(),
            },
        }
    }

    /// Accounted size of this entry
    pub(crate) fn charge(&self) -> usize {
        match self {
            CachedOutcome::Passthrough { .. } => ENTRY_OVERHEAD,
            CachedOutcome::Resized { data_base64, .. } => data_base64.len() + ENTRY_OVERHEAD,
        }
    }
}

struct Inner {
    map: HashMap<CacheKey, (CachedOutcome, u64)>,
    order: BTreeMap<u64, CacheKey>,
    next_tick: u64,
    used_bytes: usize,
}

impl Inner {
    fn tick(&mut self) -> u64 {
        let t = self.next_tick;
        self.next_tick += 1;
        t
    }
}

/// Byte-budgeted LRU cache. The lock is held only for lookup / insertion.
pub(crate) struct ImageCache {
    max_bytes: usize,
    inner: Mutex<Inner>,
}

impl ImageCache {
    pub(crate) fn new(max_bytes: usize) -> ImageCache {
        ImageCache {
            max_bytes,
            inner: Mutex::new(Inner {
                map: HashMap::new(),
                order: BTreeMap::new(),
                next_tick: 0,
                used_bytes: 0,
            }),
        }
    }

    pub(crate) fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Looks up `key`; a hit refreshes its LRU position
    pub(crate) fn get(&self, key: &CacheKey) -> Option<CachedOutcome> {
        let mut inner = self.inner.lock();
        let old_tick = inner.map.get(key)?.1;
        let new_tick = inner.tick();
        inner.order.remove(&old_tick);
        inner.order.insert(new_tick, *key);
        let entry = inner.map.get_mut(key)?;
        entry.1 = new_tick;
        Some(entry.0.clone())
    }

    /// Inserts or replaces `key`, then evicts least recently used entries until within budget.
    /// A disabled cache (`max_bytes == 0`) or an entry larger than the budget is ignored.
    pub(crate) fn insert(&self, key: CacheKey, value: CachedOutcome) {
        let charge = value.charge();
        if self.max_bytes == 0 || charge > self.max_bytes {
            return;
        }
        let mut inner = self.inner.lock();
        if let Some((old, old_tick)) = inner.map.remove(&key) {
            inner.order.remove(&old_tick);
            inner.used_bytes -= old.charge();
        }
        let tick = inner.tick();
        inner.map.insert(key, (value, tick));
        inner.order.insert(tick, key);
        inner.used_bytes += charge;
        while inner.used_bytes > self.max_bytes {
            let Some((_, oldest)) = inner.order.pop_first() else {
                break;
            };
            if let Some((evicted, _)) = inner.map.remove(&oldest) {
                inner.used_bytes -= evicted.charge();
            }
        }
    }

    /// (map len, LRU order len, accounted bytes)
    #[cfg(test)]
    pub(crate) fn stats(&self) -> (usize, usize, usize) {
        let inner = self.inner.lock();
        (inner.map.len(), inner.order.len(), inner.used_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image_resize::{ProcessedImage, ResizeConfig};

    fn key(n: u8) -> CacheKey {
        CacheKey {
            digest: [n; 32],
            format: ImageKind::Png,
            cfg: ResizeConfig {
                enabled: true,
                max_long_side: 1568,
                max_bytes: 400_000,
                jpeg_quality: 85,
            },
        }
    }

    fn resized(len: usize) -> CachedOutcome {
        CachedOutcome::Resized {
            format: ImageKind::Jpeg,
            data_base64: Arc::from("A".repeat(len).as_str()),
            original_bytes: 999,
        }
    }

    #[test]
    fn image_kind_parse_roundtrip() {
        for s in ["png", "jpeg", "gif", "webp"] {
            assert_eq!(ImageKind::parse(s).unwrap().as_str(), s);
        }
        assert_eq!(ImageKind::parse("PNG"), Some(ImageKind::Png));
        assert_eq!(ImageKind::parse("jpg"), None);
        assert_eq!(ImageKind::parse("bmp"), None);
    }

    #[test]
    fn charge_follows_accounting_rule() {
        assert_eq!(
            CachedOutcome::Passthrough {
                format: ImageKind::Png
            }
            .charge(),
            ENTRY_OVERHEAD
        );
        assert_eq!(resized(1000).charge(), 1000 + ENTRY_OVERHEAD);
    }

    #[test]
    fn entry_overhead_covers_fixed_structures() {
        use std::mem::size_of;
        // HashMap entry (key, (value, tick)) + BTreeMap entry (tick, key), plus 50% amortization
        // (empty hash slots, partially filled B-tree nodes)
        let raw = size_of::<CacheKey>()
            + size_of::<(CachedOutcome, u64)>()
            + size_of::<u64>()
            + size_of::<CacheKey>();
        assert!(
            ENTRY_OVERHEAD >= raw + raw / 2,
            "ENTRY_OVERHEAD={ENTRY_OVERHEAD} raw={raw}"
        );
    }

    #[test]
    fn get_after_insert_hits() {
        let cache = ImageCache::new(1 << 20);
        cache.insert(key(1), resized(10));
        assert_eq!(cache.get(&key(1)), Some(resized(10)));
        assert_eq!(cache.get(&key(2)), None);
    }

    #[test]
    fn evicts_least_recently_used_first() {
        // Capacity fits exactly 3 entries of resized(100)
        let cache = ImageCache::new(3 * (100 + ENTRY_OVERHEAD));
        cache.insert(key(1), resized(100));
        cache.insert(key(2), resized(100));
        cache.insert(key(3), resized(100));
        assert!(cache.get(&key(1)).is_some()); // refresh 1, oldest becomes 2
        cache.insert(key(4), resized(100));
        assert!(cache.get(&key(2)).is_none());
        assert!(cache.get(&key(1)).is_some());
        assert!(cache.get(&key(3)).is_some());
        assert!(cache.get(&key(4)).is_some());
        assert_eq!(cache.stats(), (3, 3, 3 * (100 + ENTRY_OVERHEAD)));
    }

    #[test]
    fn oversized_entry_not_cached() {
        let cache = ImageCache::new(500);
        cache.insert(key(1), resized(1000));
        assert_eq!(cache.get(&key(1)), None);
        assert_eq!(cache.stats(), (0, 0, 0));
    }

    #[test]
    fn zero_capacity_disables_cache() {
        let cache = ImageCache::new(0);
        cache.insert(
            key(1),
            CachedOutcome::Passthrough {
                format: ImageKind::Png,
            },
        );
        assert_eq!(cache.get(&key(1)), None);
        assert_eq!(cache.stats(), (0, 0, 0));
    }

    #[test]
    fn reinsert_same_key_keeps_single_entry() {
        let cache = ImageCache::new(1 << 20);
        cache.insert(key(1), resized(100));
        cache.insert(key(1), resized(100));
        assert_eq!(cache.stats(), (1, 1, 100 + ENTRY_OVERHEAD));
    }

    #[test]
    fn concurrent_access_keeps_accounting_consistent() {
        // 8 threads each loop insert + get over key(0..32) for 200 rounds; capacity of
        // roughly 10 entries forces concurrent eviction.
        let max = 10 * (160 + ENTRY_OVERHEAD);
        let cache = std::sync::Arc::new(ImageCache::new(max));
        let handles: Vec<_> = (0..8)
            .map(|t| {
                let cache = cache.clone();
                std::thread::spawn(move || {
                    for round in 0..200usize {
                        let n = ((round + t * 7) % 32) as u8;
                        cache.insert(key(n), resized(n as usize * 10));
                        let _ = cache.get(&key(((round * 3 + t) % 32) as u8));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let (map_len, order_len, used) = cache.stats();
        assert_eq!(map_len, order_len);
        let sum: usize = (0..32u8)
            .filter_map(|n| cache.get(&key(n)))
            .map(|v| v.charge())
            .sum();
        assert_eq!(used, sum);
        assert!(used <= max);
        assert_eq!(cache.stats().0, map_len);
    }

    #[test]
    fn processed_roundtrip_passthrough() {
        let p = ProcessedImage {
            format: "jpeg".to_string(),
            data_base64: "abc".to_string(),
            was_resized: false,
            original_bytes: 3,
            final_bytes: 3,
        };
        let c = CachedOutcome::from_processed(&p).unwrap();
        assert_eq!(
            c,
            CachedOutcome::Passthrough {
                format: ImageKind::Jpeg
            }
        );
        let q = c.to_processed("abc");
        assert_eq!(q.format, p.format);
        assert_eq!(q.data_base64, p.data_base64);
        assert_eq!(q.was_resized, p.was_resized);
        assert_eq!(q.original_bytes, p.original_bytes);
        assert_eq!(q.final_bytes, p.final_bytes);
    }

    #[test]
    fn processed_roundtrip_resized() {
        let p = ProcessedImage {
            format: "jpeg".to_string(),
            data_base64: "xyz".to_string(),
            was_resized: true,
            original_bytes: 5000,
            final_bytes: 3,
        };
        let c = CachedOutcome::from_processed(&p).unwrap();
        assert!(matches!(c, CachedOutcome::Resized { .. }));
        let q = c.to_processed("some-original-image");
        assert_eq!(q.format, "jpeg");
        assert_eq!(q.data_base64, "xyz");
        assert!(q.was_resized);
        assert_eq!(q.original_bytes, 5000);
        assert_eq!(q.final_bytes, 3);
    }

    #[test]
    fn processed_unknown_format_not_cacheable() {
        let p = ProcessedImage {
            format: "tiff".to_string(),
            data_base64: "abc".to_string(),
            was_resized: false,
            original_bytes: 3,
            final_bytes: 3,
        };
        assert_eq!(CachedOutcome::from_processed(&p), None);
    }
}

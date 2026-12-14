//! Bounded LRU cache for GPU-baked conversion filter textures with active-frame pinning.

use std::collections::HashMap;
use wolf_core::render_scene::{ConversionFilterOp, TextureRef};

/// Default maximum number of cached GPU-baked filtered textures.
pub const DEFAULT_MAX_BAKED_FILTER_ENTRIES: usize = 64;
/// Default VRAM byte budget for cached GPU-baked filtered textures (64 MiB).
pub const DEFAULT_MAX_BAKED_FILTER_BYTES: usize = 64 * 1024 * 1024;

/// Cache key uniquely identifying one GPU-baked filtered texture.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BakedFilterKey {
    pub texture: TextureRef,
    pub source_revision: u64,
    pub ops: Vec<ConversionFilterOp>,
}

/// Diagnostic counters for [`BakedFilterCache`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BakedFilterCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub invalidations: u64,
}

struct BakedCacheEntry<V> {
    value: V,
    byte_size: usize,
    last_used_frame: u64,
    last_used_seq: u64,
}

/// Bounded LRU cache of GPU-baked filtered textures enforcing both entry-count and byte budgets,
/// while pinning entries touched in the active frame so no mid-frame eviction can invalidate a draw batch.
pub struct BakedFilterCache<V> {
    entries: HashMap<BakedFilterKey, BakedCacheEntry<V>>,
    max_entries: usize,
    max_bytes: usize,
    total_bytes: usize,
    access_seq: u64,
    stats: BakedFilterCacheStats,
}

impl<V> Default for BakedFilterCache<V> {
    fn default() -> Self {
        Self::new(
            DEFAULT_MAX_BAKED_FILTER_ENTRIES,
            DEFAULT_MAX_BAKED_FILTER_BYTES,
        )
    }
}

impl<V> BakedFilterCache<V> {
    /// Creates a bounded LRU cache capped at `max_entries` entries and `max_bytes` total bytes.
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            max_entries: max_entries.max(1),
            max_bytes: max_bytes.max(1),
            total_bytes: 0,
            access_seq: 0,
            stats: BakedFilterCacheStats::default(),
        }
    }

    /// Number of currently resident baked entries.
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no baked entries are resident.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Total estimated VRAM bytes occupied by resident baked textures.
    #[inline]
    pub const fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Cumulative hit/miss/eviction/invalidation counters.
    #[inline]
    pub const fn stats(&self) -> BakedFilterCacheStats {
        self.stats
    }

    /// Looks up a resident entry without mutating LRU metadata.
    #[inline]
    pub fn get(&self, key: &BakedFilterKey) -> Option<&V> {
        self.entries.get(key).map(|e| &e.value)
    }

    /// Records a cache lookup for `frame_id`, updating LRU recency on hit.
    pub fn touch_for_frame(&mut self, key: &BakedFilterKey, frame_id: u64) -> bool {
        if let Some(entry) = self.entries.get_mut(key) {
            self.access_seq = self.access_seq.wrapping_add(1);
            entry.last_used_frame = frame_id;
            entry.last_used_seq = self.access_seq;
            self.stats.hits += 1;
            true
        } else {
            self.stats.misses += 1;
            false
        }
    }

    /// Inserts a newly baked entry for `frame_id`, evicting least-recently-used entries from
    /// earlier frames (`last_used_frame < frame_id`) as needed to respect entry and byte limits.
    pub fn insert_for_frame(
        &mut self,
        key: BakedFilterKey,
        value: V,
        byte_size: usize,
        frame_id: u64,
    ) {
        if let Some(old) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.byte_size);
        }
        self.evict_for_budget(frame_id, byte_size);
        self.access_seq = self.access_seq.wrapping_add(1);
        self.total_bytes = self.total_bytes.saturating_add(byte_size);
        self.entries.insert(
            key,
            BakedCacheEntry {
                value,
                byte_size,
                last_used_frame: frame_id,
                last_used_seq: self.access_seq,
            },
        );
    }

    fn evict_for_budget(&mut self, current_frame: u64, incoming_bytes: usize) {
        while !self.entries.is_empty()
            && (self.entries.len() >= self.max_entries
                || self.total_bytes.saturating_add(incoming_bytes) > self.max_bytes)
        {
            let victim = self
                .entries
                .iter()
                .filter(|(_, e)| e.last_used_frame < current_frame)
                .min_by_key(|(_, e)| (e.last_used_frame, e.last_used_seq))
                .map(|(k, _)| k.clone());
            let Some(victim_key) = victim else {
                // Remaining entries are all pinned by `current_frame`; keep them until next frame.
                break;
            };
            if let Some(removed) = self.entries.remove(&victim_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.byte_size);
                self.stats.evictions += 1;
            }
        }
    }

    /// Invalidates every cached baked texture derived from `texture`.
    pub fn invalidate_texture(&mut self, texture: &TextureRef) {
        self.invalidate_matching(|k| k == texture);
    }

    /// Invalidates every cached baked texture whose source [`TextureRef`] matches `pred`.
    pub fn invalidate_matching(&mut self, pred: impl Fn(&TextureRef) -> bool) {
        let mut removed_bytes = 0usize;
        let mut removed_count = 0u64;
        self.entries.retain(|k, v| {
            if pred(&k.texture) {
                removed_bytes = removed_bytes.saturating_add(v.byte_size);
                removed_count += 1;
                false
            } else {
                true
            }
        });
        self.total_bytes = self.total_bytes.saturating_sub(removed_bytes);
        self.stats.invalidations += removed_count;
    }

    /// Evicts every resident entry.
    pub fn clear(&mut self) {
        let count = self.entries.len() as u64;
        self.entries.clear();
        self.total_bytes = 0;
        self.stats.invalidations += count;
    }
}

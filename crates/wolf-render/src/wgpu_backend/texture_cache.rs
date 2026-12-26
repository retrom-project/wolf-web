//! GPU ordinary texture memory budget tracker with active-frame-pinned LRU eviction.
//!
//! Keeps GPU VRAM usage strictly bounded across long gameplay sessions while guaranteeing:
//! - Active-frame textures (`last_used_frame == frame_generation`) are NEVER evicted mid-frame.
//! - Non-reconstructible runtime textures (`SolidWhite`, `ScreenCapture`, `MapCapture`, `Video`,
//!   `DynamicRgba`) are marked `unpin_evictable = false` so LRU eviction never blanks live captures.
//! - Reconstructible textures (`ImagePath`, `Gradient`, `DynamicText`) evict in strict LRU order
//!   once cold (`last_used_frame < min_pinned_frame`) and re-upload transparently on reuse.

use super::tiling::TextureTileRect;
use std::collections::BTreeMap;
use wolf_core::render_scene::TextureRef;

/// Default VRAM byte budget for ordinary GPU textures (`256 MiB`).
pub const DEFAULT_MAX_TEXTURE_CACHE_BYTES: usize = 256 * 1024 * 1024;
/// Conservative VRAM byte budget recommended for WebGL2 / constrained / mobile environments (`128 MiB`).
pub const CONSERVATIVE_MAX_TEXTURE_CACHE_BYTES: usize = 128 * 1024 * 1024;

/// Diagnostic telemetry snapshot for [`GpuTextureCache`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TextureCacheStats {
    pub resident_entries: usize,
    pub resident_bytes: usize,
    pub max_bytes: usize,
    pub hits: u64,
    pub evictions: u64,
}

/// Computes total GPU byte size summed across every tile produced by `compute_texture_tiles`.
#[inline]
pub fn compute_tiled_byte_size(tile_rects: &[TextureTileRect], bytes_per_pixel: usize) -> usize {
    let bpp = bytes_per_pixel.max(1);
    tile_rects.iter().fold(0usize, |acc, rect| {
        let tile_bytes = (rect.width.max(1) as usize)
            .saturating_mul(rect.height.max(1) as usize)
            .saturating_mul(bpp);
        acc.saturating_add(tile_bytes)
    })
}

/// Returns `true` when `key` can be safely recreated by the host after LRU eviction.
///
/// `SolidWhite`, live `ScreenCapture` / `MapCapture` snapshots, active `Video` frames, and
/// runtime `DynamicRgba` textures are non-reconstructible (`false`) and freed only when their
/// owning state releases them.
#[inline]
pub const fn texture_is_evictable(key: &TextureRef) -> bool {
    matches!(
        key,
        TextureRef::ImagePath(_) | TextureRef::Gradient(_) | TextureRef::DynamicText { .. }
    )
}

struct CachedTexture<V> {
    value: V,
    byte_size: usize,
    last_used_frame: u64,
    last_used_seq: u64,
    unpin_evictable: bool,
}

/// Bounded LRU GPU texture store with active-frame pinning and non-reconstructible protection.
pub struct GpuTextureCache<V> {
    entries: BTreeMap<TextureRef, CachedTexture<V>>,
    max_bytes: usize,
    resident_bytes: usize,
    external_bytes: usize,
    access_seq: u64,
    hits: u64,
    evictions: u64,
}

impl<V> Default for GpuTextureCache<V> {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_TEXTURE_CACHE_BYTES)
    }
}

impl<V> GpuTextureCache<V> {
    /// Creates an empty texture cache enforcing `max_bytes` (clamped `>= 1`).
    pub fn new(max_bytes: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            max_bytes: max_bytes.max(1),
            resident_bytes: 0,
            external_bytes: 0,
            access_seq: 0,
            hits: 0,
            evictions: 0,
        }
    }

    /// Updates externally accounted VRAM bytes (e.g., allocated dynamic texture atlas pages)
    /// that count toward `max_bytes` and [`TextureCacheStats::resident_bytes`].
    #[inline]
    pub fn set_external_bytes(&mut self, bytes: usize) {
        self.external_bytes = bytes;
    }

    /// Returns total resident bytes including externally accounted atlas page VRAM.
    #[inline]
    pub const fn total_resident_bytes(&self) -> usize {
        self.resident_bytes.saturating_add(self.external_bytes)
    }

    /// Updates the maximum VRAM byte budget (clamped `>= 1`).
    #[inline]
    pub fn set_max_bytes(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes.max(1);
    }

    /// Returns the configured maximum VRAM byte budget.
    #[inline]
    pub const fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    /// Returns a snapshot of resident entries, resident bytes, budget, hits, and evictions.
    #[inline]
    pub fn stats(&self) -> TextureCacheStats {
        TextureCacheStats {
            resident_entries: self.entries.len(),
            resident_bytes: self.total_resident_bytes(),
            max_bytes: self.max_bytes,
            hits: self.hits,
            evictions: self.evictions,
        }
    }

    /// Number of resident entries.
    #[inline]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no textures are resident.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns `true` when an exact key is currently resident.
    #[inline]
    pub fn contains_key(&self, key: &TextureRef) -> bool {
        self.entries.contains_key(key)
    }

    /// Looks up a resident entry without mutating LRU metadata.
    #[inline]
    pub fn get(&self, key: &TextureRef) -> Option<&V> {
        self.entries.get(key).map(|entry| &entry.value)
    }

    /// Mutably borrows a resident entry without mutating LRU metadata or tracked byte size.
    #[inline]
    pub fn get_mut(&mut self, key: &TextureRef) -> Option<&mut V> {
        self.entries.get_mut(key).map(|entry| &mut entry.value)
    }

    /// Iterates over all `(key, value)` pairs currently resident.
    pub fn iter(&self) -> impl Iterator<Item = (&TextureRef, &V)> {
        self.entries.iter().map(|(k, e)| (k, &e.value))
    }

    /// Iterates over all `(key, value, last_used_frame)` entries currently resident.
    pub fn iter_with_frame(&self) -> impl Iterator<Item = (&TextureRef, &V, u64)> {
        self.entries
            .iter()
            .map(|(k, e)| (k, &e.value, e.last_used_frame))
    }

    /// Evicts an explicit list of cold keys (e.g., during atlas page reset/compaction),
    /// deducting any tracked bytes and recording eviction counts.
    pub fn evict_keys(&mut self, keys: &[TextureRef]) -> usize {
        let mut count = 0usize;
        for key in keys {
            if let Some(removed) = self.entries.remove(key) {
                self.resident_bytes = self.resident_bytes.saturating_sub(removed.byte_size);
                self.evictions = self.evictions.saturating_add(1);
                count += 1;
            }
        }
        count
    }

    /// Collects all resident keys matching `pred`.
    pub fn keys_matching(&self, pred: impl Fn(&TextureRef) -> bool) -> Vec<TextureRef> {
        self.entries.keys().filter(|k| pred(k)).cloned().collect()
    }

    /// Inserts or replaces a texture entry, tracking its `byte_size`, `last_used_frame`,
    /// and evictability policy (`texture_is_evictable(&key)`).
    pub fn insert(
        &mut self,
        key: TextureRef,
        value: V,
        byte_size: usize,
        frame_generation: u64,
    ) -> Option<V> {
        let prev = self.entries.remove(&key).map(|old| {
            self.resident_bytes = self.resident_bytes.saturating_sub(old.byte_size);
            old.value
        });
        let unpin_evictable = texture_is_evictable(&key);
        self.access_seq = self.access_seq.wrapping_add(1);
        self.resident_bytes = self.resident_bytes.saturating_add(byte_size);
        self.entries.insert(
            key,
            CachedTexture {
                value,
                byte_size,
                last_used_frame: frame_generation,
                last_used_seq: self.access_seq,
                unpin_evictable,
            },
        );
        prev
    }

    /// Removes `key`, deducting its tracked `byte_size` from `resident_bytes`.
    pub fn remove(&mut self, key: &TextureRef) -> Option<V> {
        self.entries.remove(key).map(|removed| {
            self.resident_bytes = self.resident_bytes.saturating_sub(removed.byte_size);
            removed.value
        })
    }

    /// Retains entries for which `pred(key, value)` returns `true`, reclaiming removed bytes.
    pub fn retain(&mut self, mut pred: impl FnMut(&TextureRef, &V) -> bool) {
        let mut removed_bytes = 0usize;
        self.entries.retain(|k, entry| {
            if pred(k, &entry.value) {
                true
            } else {
                removed_bytes = removed_bytes.saturating_add(entry.byte_size);
                false
            }
        });
        self.resident_bytes = self.resident_bytes.saturating_sub(removed_bytes);
    }

    /// Marks `key` as active in `frame_generation`, updating LRU recency and hit count.
    ///
    /// Also resolves active `TextureRef::Video { picture_id, .. }` fallback keys when a newer
    /// decoded frame superseded `frame_index` in-place.
    pub fn touch_for_frame(&mut self, key: &TextureRef, frame_generation: u64) -> bool {
        if let Some(entry) = self.entries.get_mut(key) {
            self.access_seq = self.access_seq.wrapping_add(1);
            entry.last_used_frame = entry.last_used_frame.max(frame_generation);
            entry.last_used_seq = self.access_seq;
            self.hits = self.hits.saturating_add(1);
            return true;
        }
        if let TextureRef::Video { picture_id, .. } = key
            && let Some((_, entry)) = self.entries.iter_mut().find(|(k, _)| {
                matches!(k, TextureRef::Video { picture_id: pid, .. } if pid == picture_id)
            })
        {
            self.access_seq = self.access_seq.wrapping_add(1);
            entry.last_used_frame = entry.last_used_frame.max(frame_generation);
            entry.last_used_seq = self.access_seq;
            self.hits = self.hits.saturating_add(1);
            return true;
        }
        false
    }

    /// Evicts cold evictable textures (`unpin_evictable && last_used_frame < min_pinned_frame`)
    /// in strict LRU order until `resident_bytes <= max_bytes` or no eligible victims remain.
    ///
    /// Returns the evicted keys so dependent caches (e.g. `BakedFilterCache`) can invalidate them.
    pub fn evict_cold_below(&mut self, min_pinned_frame: u64) -> Vec<TextureRef> {
        let mut evicted = Vec::new();
        while self.total_resident_bytes() > self.max_bytes {
            let victim = self
                .entries
                .iter()
                .filter(|(_, entry)| {
                    entry.unpin_evictable
                        && entry.byte_size > 0
                        && entry.last_used_frame < min_pinned_frame
                })
                .min_by_key(|(_, entry)| (entry.last_used_frame, entry.last_used_seq))
                .map(|(k, _)| k.clone());
            let Some(victim_key) = victim else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim_key) {
                self.resident_bytes = self.resident_bytes.saturating_sub(removed.byte_size);
                self.evictions = self.evictions.saturating_add(1);
                evicted.push(victim_key);
            }
        }
        evicted
    }
}

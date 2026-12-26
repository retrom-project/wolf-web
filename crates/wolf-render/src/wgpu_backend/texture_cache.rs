//! GPU ordinary texture memory budget tracker with `O(log N)` active-frame-pinned LRU eviction
//! and `O(log N)` secondary video lookup index.
//!
//! Keeps GPU VRAM usage strictly bounded across long gameplay sessions while guaranteeing:
//! - Active-frame textures (`last_used_frame == frame_generation`) are NEVER evicted mid-frame.
//! - Non-reconstructible runtime textures (`SolidWhite`, `ScreenCapture`, `MapCapture`, `Video`,
//!   `DynamicRgba`) are marked `unpin_evictable = false` so LRU eviction never blanks live captures.
//! - Reconstructible standalone textures (`ImagePath`, `Gradient`, `DynamicText` with `byte_size > 0`)
//!   are indexed in `evictable_lru: BTreeSet<(u64, u64, TextureRef)>` so eviction pops cold victims
//!   from the front in `O(K log N)` (and terminates in `O(1)` when no cold entries exist).
//! - Active `TextureRef::Video` entries are indexed by `picture_id` in `video_refs` so fallback
//!   lookups, touches, and evictions avoid full-map linear scans.

use super::tiling::TextureTileRect;
use std::collections::{BTreeMap, BTreeSet};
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

#[inline]
const fn is_in_evictable_index(unpin_evictable: bool, byte_size: usize) -> bool {
    unpin_evictable && byte_size > 0
}

struct CachedTexture<V> {
    value: V,
    byte_size: usize,
    last_used_frame: u64,
    last_used_seq: u64,
    unpin_evictable: bool,
}

/// Bounded LRU GPU texture store with active-frame pinning, `O(log N)` eviction index,
/// `O(log N)` video secondary index, and non-reconstructible protection.
pub struct GpuTextureCache<V> {
    entries: BTreeMap<TextureRef, CachedTexture<V>>,
    /// Ordered secondary index of `(last_used_frame, last_used_seq, key)` containing ONLY
    /// standalone evictable entries (`unpin_evictable && byte_size > 0`).
    evictable_lru: BTreeSet<(u64, u64, TextureRef)>,
    /// Secondary index mapping video `picture_id -> active frame_index`es currently resident.
    video_refs: BTreeMap<i32, BTreeSet<u64>>,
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
            evictable_lru: BTreeSet::new(),
            video_refs: BTreeMap::new(),
            max_bytes: max_bytes.max(1),
            resident_bytes: 0,
            external_bytes: 0,
            access_seq: 0,
            hits: 0,
            evictions: 0,
        }
    }

    fn index_video_insert(&mut self, key: &TextureRef) {
        if let TextureRef::Video {
            picture_id,
            frame_index,
        } = *key
        {
            self.video_refs
                .entry(picture_id)
                .or_default()
                .insert(frame_index);
        }
    }

    fn index_video_remove(&mut self, key: &TextureRef) {
        if let TextureRef::Video {
            picture_id,
            frame_index,
        } = *key
            && let Some(frames) = self.video_refs.get_mut(&picture_id)
        {
            frames.remove(&frame_index);
            if frames.is_empty() {
                self.video_refs.remove(&picture_id);
            }
        }
    }

    fn remove_entry_internal(&mut self, key: &TextureRef) -> Option<CachedTexture<V>> {
        let removed = self.entries.remove(key)?;
        self.resident_bytes = self.resident_bytes.saturating_sub(removed.byte_size);
        if is_in_evictable_index(removed.unpin_evictable, removed.byte_size) {
            self.evictable_lru.remove(&(
                removed.last_used_frame,
                removed.last_used_seq,
                key.clone(),
            ));
        }
        self.index_video_remove(key);
        Some(removed)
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

    /// Number of standalone evictable entries currently tracked in the `O(log N)` LRU index.
    #[inline]
    pub fn evictable_lru_len(&self) -> usize {
        self.evictable_lru.len()
    }

    /// Total number of resident `TextureRef::Video` entries tracked in the secondary video index.
    pub fn video_index_len(&self) -> usize {
        self.video_refs.values().map(BTreeSet::len).sum()
    }

    /// Verifies exact consistency between `entries`, `resident_bytes`, `evictable_lru`, and
    /// `video_refs` (intended for unit/integration invariant verification).
    pub fn invariants_hold(&self) -> bool {
        let mut expected_bytes = 0usize;
        let mut expected_evictable = 0usize;
        let mut expected_videos = 0usize;
        for (key, entry) in &self.entries {
            expected_bytes = expected_bytes.saturating_add(entry.byte_size);
            if is_in_evictable_index(entry.unpin_evictable, entry.byte_size) {
                expected_evictable += 1;
                if !self.evictable_lru.contains(&(
                    entry.last_used_frame,
                    entry.last_used_seq,
                    key.clone(),
                )) {
                    return false;
                }
            }
            if let TextureRef::Video {
                picture_id,
                frame_index,
            } = *key
            {
                expected_videos += 1;
                if !self
                    .video_refs
                    .get(&picture_id)
                    .is_some_and(|frames| frames.contains(&frame_index))
                {
                    return false;
                }
            }
        }
        expected_bytes == self.resident_bytes
            && expected_evictable == self.evictable_lru.len()
            && expected_videos == self.video_index_len()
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

    /// Looks up the latest active uploaded video texture for `picture_id` in `O(log N)` time.
    pub fn get_video_for_picture(&self, picture_id: i32) -> Option<&V> {
        let frame_index = *self.video_refs.get(&picture_id)?.iter().next_back()?;
        self.get(&TextureRef::Video {
            picture_id,
            frame_index,
        })
    }

    /// Collects all resident `TextureRef::Video` keys for `picture_id` in `O(log V)` time.
    pub fn video_keys_for_picture(&self, picture_id: i32) -> Vec<TextureRef> {
        self.video_refs
            .get(&picture_id)
            .map(|frames| {
                frames
                    .iter()
                    .map(|&frame_index| TextureRef::Video {
                        picture_id,
                        frame_index,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Collects all resident `TextureRef::Video` keys across all pictures in `O(V)` time.
    pub fn all_video_keys(&self) -> Vec<TextureRef> {
        let mut keys = Vec::new();
        for (&picture_id, frames) in &self.video_refs {
            for &frame_index in frames {
                keys.push(TextureRef::Video {
                    picture_id,
                    frame_index,
                });
            }
        }
        keys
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
            if self.remove_entry_internal(key).is_some() {
                self.evictions = self.evictions.saturating_add(1);
                count += 1;
            }
        }
        count
    }

    /// Inserts or replaces a texture entry, tracking its `byte_size`, `last_used_frame`,
    /// evictability policy (`texture_is_evictable(&key)`), and secondary indices in `O(log N)`.
    pub fn insert(
        &mut self,
        key: TextureRef,
        value: V,
        byte_size: usize,
        frame_generation: u64,
    ) -> Option<V> {
        let prev = self.remove_entry_internal(&key).map(|old| old.value);
        let unpin_evictable = texture_is_evictable(&key);
        self.access_seq = self.access_seq.wrapping_add(1);
        let seq = self.access_seq;
        self.resident_bytes = self.resident_bytes.saturating_add(byte_size);
        if is_in_evictable_index(unpin_evictable, byte_size) {
            self.evictable_lru
                .insert((frame_generation, seq, key.clone()));
        }
        self.index_video_insert(&key);
        self.entries.insert(
            key,
            CachedTexture {
                value,
                byte_size,
                last_used_frame: frame_generation,
                last_used_seq: seq,
                unpin_evictable,
            },
        );
        prev
    }

    /// Removes `key`, deducting its tracked `byte_size` and updating secondary indices in `O(log N)`.
    pub fn remove(&mut self, key: &TextureRef) -> Option<V> {
        self.remove_entry_internal(key).map(|removed| removed.value)
    }

    /// Retains entries for which `pred(key, value)` returns `true`, reclaiming removed bytes and
    /// updating secondary indices cleanly.
    pub fn retain(&mut self, mut pred: impl FnMut(&TextureRef, &V) -> bool) {
        let mut removed_bytes = 0usize;
        let evictable_lru = &mut self.evictable_lru;
        let video_refs = &mut self.video_refs;
        self.entries.retain(|k, entry| {
            if pred(k, &entry.value) {
                true
            } else {
                removed_bytes = removed_bytes.saturating_add(entry.byte_size);
                if is_in_evictable_index(entry.unpin_evictable, entry.byte_size) {
                    evictable_lru.remove(&(entry.last_used_frame, entry.last_used_seq, k.clone()));
                }
                if let TextureRef::Video {
                    picture_id,
                    frame_index,
                } = *k
                    && let Some(frames) = video_refs.get_mut(&picture_id)
                {
                    frames.remove(&frame_index);
                    if frames.is_empty() {
                        video_refs.remove(&picture_id);
                    }
                }
                false
            }
        });
        self.resident_bytes = self.resident_bytes.saturating_sub(removed_bytes);
    }

    /// Marks `key` as active in `frame_generation`, updating `evictable_lru` recency and hit count
    /// in `O(log N)` time.
    ///
    /// Also resolves active `TextureRef::Video { picture_id, .. }` fallback keys via `video_refs`
    /// in `O(log N)` without scanning unrelated textures.
    pub fn touch_for_frame(&mut self, key: &TextureRef, frame_generation: u64) -> bool {
        if let Some(entry) = self.entries.get_mut(key) {
            let old_frame = entry.last_used_frame;
            let old_seq = entry.last_used_seq;
            self.access_seq = self.access_seq.wrapping_add(1);
            let new_frame = old_frame.max(frame_generation);
            let new_seq = self.access_seq;
            if is_in_evictable_index(entry.unpin_evictable, entry.byte_size) {
                self.evictable_lru
                    .remove(&(old_frame, old_seq, key.clone()));
                self.evictable_lru.insert((new_frame, new_seq, key.clone()));
            }
            entry.last_used_frame = new_frame;
            entry.last_used_seq = new_seq;
            self.hits = self.hits.saturating_add(1);
            return true;
        }
        if let TextureRef::Video { picture_id, .. } = *key
            && let Some(&frame_index) = self
                .video_refs
                .get(&picture_id)
                .and_then(|frames| frames.iter().next_back())
        {
            let resolved = TextureRef::Video {
                picture_id,
                frame_index,
            };
            if let Some(entry) = self.entries.get_mut(&resolved) {
                self.access_seq = self.access_seq.wrapping_add(1);
                entry.last_used_frame = entry.last_used_frame.max(frame_generation);
                entry.last_used_seq = self.access_seq;
                self.hits = self.hits.saturating_add(1);
                return true;
            }
        }
        false
    }

    /// Evicts cold evictable standalone textures (`unpin_evictable && byte_size > 0 &&
    /// last_used_frame < min_pinned_frame`) in strict LRU order directly from `evictable_lru` in
    /// `O(K log N)` time until `total_resident_bytes() <= max_bytes` or no cold victims remain.
    pub fn evict_cold_below(&mut self, min_pinned_frame: u64) -> Vec<TextureRef> {
        self.evict_cold_below_target(min_pinned_frame, self.max_bytes)
    }

    /// Evicts cold evictable standalone textures (`last_used_frame < min_pinned_frame`) directly
    /// from the front of `evictable_lru` in `O(K log N)` until `total_resident_bytes() <= target_max_bytes`
    /// or no cold victims remain (never evicting active-frame textures `>= min_pinned_frame`).
    pub fn evict_cold_below_target(
        &mut self,
        min_pinned_frame: u64,
        target_max_bytes: usize,
    ) -> Vec<TextureRef> {
        let mut evicted = Vec::new();
        while self.total_resident_bytes() > target_max_bytes {
            let Some((oldest_frame, _, _)) = self.evictable_lru.first() else {
                break;
            };
            if *oldest_frame >= min_pinned_frame {
                break;
            }
            let Some((_, _, victim_key)) = self.evictable_lru.pop_first() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim_key) {
                self.resident_bytes = self.resident_bytes.saturating_sub(removed.byte_size);
                self.index_video_remove(&victim_key);
                self.evictions = self.evictions.saturating_add(1);
                evicted.push(victim_key);
            }
        }
        evicted
    }
}

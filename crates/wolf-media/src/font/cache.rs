//! Bounded O(1) LRU glyph coverage cache for [`super::FontBank`].

use std::collections::HashMap;
use std::sync::Arc;

use super::FontId;

/// Default LRU glyph cache entry limit.
pub const DEFAULT_GLYPH_CACHE_ENTRIES: usize = 4096;
/// Default LRU glyph cache coverage byte budget (`8 MiB`).
pub const DEFAULT_GLYPH_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// Single rasterized glyph coverage entry stored inside the LRU cache.
#[derive(Debug, Clone)]
pub struct CachedGlyph {
    /// Coverage bitmap width in pixels (`0` for empty/whitespace glyphs).
    pub width: u32,
    /// Coverage bitmap height in pixels (`0` for empty/whitespace glyphs).
    pub height: u32,
    /// Horizontal bearing from pen origin to left pixel column.
    pub left: i32,
    /// Vertical bearing from baseline to top pixel row (negative = above baseline).
    pub top: i32,
    /// Horizontal advance width in pixels.
    pub advance: f32,
    /// Single-channel alpha coverage bytes (`0..=255`), length `width * height`.
    pub coverage: Arc<[u8]>,
}

/// Configuration for [`super::FontBank`]'s bounded LRU glyph coverage cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlyphCacheConfig {
    /// Maximum number of cached glyph entries.
    pub max_entries: usize,
    /// Maximum aggregate coverage buffer bytes retained in the cache.
    pub max_bytes: usize,
}

impl Default for GlyphCacheConfig {
    fn default() -> Self {
        Self {
            max_entries: DEFAULT_GLYPH_CACHE_ENTRIES,
            max_bytes: DEFAULT_GLYPH_CACHE_BYTES,
        }
    }
}

/// Runtime inspection counters for [`super::FontBank`]'s LRU glyph cache.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GlyphCacheStats {
    /// Current number of cached glyph entries.
    pub entries: usize,
    /// Current coverage bytes held in the cache.
    pub bytes: usize,
    /// Cumulative cache hits.
    pub hits: u64,
    /// Cumulative cache misses.
    pub misses: u64,
    /// Cumulative LRU evictions triggered by entry or byte bounds.
    pub evictions: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct GlyphCacheKey {
    pub(super) font_id: FontId,
    pub(super) glyph_id: u16,
    pub(super) size_px: u32,
}

struct LruNode {
    key: GlyphCacheKey,
    value: CachedGlyph,
    prev: Option<usize>,
    next: Option<usize>,
}

pub(super) struct GlyphLruCache {
    config: GlyphCacheConfig,
    map: HashMap<GlyphCacheKey, usize>,
    nodes: Vec<Option<LruNode>>,
    free: Vec<usize>,
    head: Option<usize>,
    tail: Option<usize>,
    bytes: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl GlyphLruCache {
    pub(super) fn new(config: GlyphCacheConfig) -> Self {
        Self {
            config,
            map: HashMap::new(),
            nodes: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
            bytes: 0,
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    pub(super) fn stats(&self) -> GlyphCacheStats {
        GlyphCacheStats {
            entries: self.map.len(),
            bytes: self.bytes,
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
        }
    }

    pub(super) fn clear(&mut self) {
        self.map.clear();
        self.nodes.clear();
        self.free.clear();
        self.head = None;
        self.tail = None;
        self.bytes = 0;
    }

    pub(super) fn get(&mut self, key: GlyphCacheKey) -> Option<CachedGlyph> {
        let Some(idx) = self.map.get(&key).copied() else {
            self.misses += 1;
            return None;
        };
        self.hits += 1;
        self.move_to_front(idx);
        self.nodes[idx].as_ref().map(|n| n.value.clone())
    }

    pub(super) fn insert(&mut self, key: GlyphCacheKey, value: CachedGlyph) {
        let item_bytes = value.coverage.len();
        if self.config.max_entries == 0 || item_bytes > self.config.max_bytes {
            return;
        }
        if let Some(&idx) = self.map.get(&key) {
            if let Some(node) = self.nodes[idx].as_mut() {
                self.bytes = self.bytes.saturating_sub(node.value.coverage.len());
                node.value = value;
                self.bytes += item_bytes;
            }
            self.move_to_front(idx);
            self.evict_until_within_budget(0, 0);
            return;
        }

        self.evict_until_within_budget(1, item_bytes);

        let idx = if let Some(slot) = self.free.pop() {
            slot
        } else {
            self.nodes.push(None);
            self.nodes.len() - 1
        };

        let old_head = self.head;
        self.nodes[idx] = Some(LruNode {
            key,
            value,
            prev: None,
            next: old_head,
        });
        if let Some(h) = old_head
            && let Some(head_node) = self.nodes[h].as_mut()
        {
            head_node.prev = Some(idx);
        }
        self.head = Some(idx);
        if self.tail.is_none() {
            self.tail = Some(idx);
        }
        self.map.insert(key, idx);
        self.bytes += item_bytes;
    }

    fn evict_until_within_budget(&mut self, incoming_entries: usize, incoming_bytes: usize) {
        while (self.map.len() + incoming_entries > self.config.max_entries
            || self.bytes + incoming_bytes > self.config.max_bytes)
            && self.tail.is_some()
        {
            self.evict_lru();
        }
    }

    fn evict_lru(&mut self) {
        let Some(tail_idx) = self.tail else {
            return;
        };
        let Some(node) = self.nodes[tail_idx].take() else {
            return;
        };
        self.tail = node.prev;
        if let Some(prev_idx) = node.prev {
            if let Some(prev_node) = self.nodes[prev_idx].as_mut() {
                prev_node.next = None;
            }
        } else {
            self.head = None;
        }
        self.map.remove(&node.key);
        self.bytes = self.bytes.saturating_sub(node.value.coverage.len());
        self.free.push(tail_idx);
        self.evictions += 1;
    }

    fn move_to_front(&mut self, idx: usize) {
        if self.head == Some(idx) {
            return;
        }
        let Some(node) = self.nodes[idx].as_ref() else {
            return;
        };
        let (prev, next) = (node.prev, node.next);
        if let Some(p) = prev
            && let Some(prev_node) = self.nodes[p].as_mut()
        {
            prev_node.next = next;
        }
        if let Some(n) = next
            && let Some(next_node) = self.nodes[n].as_mut()
        {
            next_node.prev = prev;
        }
        if self.tail == Some(idx) {
            self.tail = prev;
        }
        let old_head = self.head;
        if let Some(h) = old_head
            && let Some(head_node) = self.nodes[h].as_mut()
        {
            head_node.prev = Some(idx);
        }
        if let Some(node) = self.nodes[idx].as_mut() {
            node.prev = None;
            node.next = old_head;
        }
        self.head = Some(idx);
        if self.tail.is_none() {
            self.tail = Some(idx);
        }
    }
}

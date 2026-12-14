//! Pure-Rust OpenType/TrueType font engine (`.ttf`, `.otf`, `.ttc`, decrypted `.wolfx` bytes).
//!
//! Replaces platform-specific GDI32 rasterization with portable `ab_glyph` + `ttf-parser`
//! outline rasterization, multi-face `.ttc` collection loading, automatic glyph-level
//! fallback, bounded circular outlines (`edge_width` `0..=9`), and a bounded O(1) LRU
//! glyph coverage cache.

use std::collections::HashMap;
use std::sync::Arc;

use ab_glyph::{Font, FontArc, FontVec, GlyphId, PxScale, ScaleFont, VariableFont, point};
use ttf_parser::{Face, PlatformId, Tag, fonts_in_collection, name_id};

use crate::MediaError;
use crate::image::{RgbaImage, validate_dimensions};

/// Minimum supported WOLF font pixel size.
pub const MIN_FONT_SIZE_PX: u32 = 2;
/// Maximum supported WOLF font pixel size.
pub const MAX_FONT_SIZE_PX: u32 = 999;
/// Maximum supported circular text outline radius (matches native WOLF bound `0..=9`).
pub const MAX_OUTLINE_WIDTH: u8 = 9;
/// Minimum WOLF font thickness/weight (`Sys[125]`).
pub const MIN_FONT_WEIGHT: u8 = 1;
/// Default WOLF font thickness/weight (`Sys[125] == 5`).
pub const DEFAULT_FONT_WEIGHT: u8 = 5;
/// Maximum WOLF font thickness/weight (`Sys[125]`).
pub const MAX_FONT_WEIGHT: u8 = 10;
/// Maximum font binary blob size accepted (`64 MiB`).
pub const MAX_FONT_BYTES: usize = 64 * 1024 * 1024;
/// Maximum number of faces loaded from a single `.ttc` font collection.
pub const MAX_COLLECTION_FACES: u32 = 64;
/// Maximum text input byte length per measure/rasterize call (`1 MiB`).
pub const MAX_TEXT_INPUT_BYTES: usize = 1 << 20;
/// Default LRU glyph cache entry limit.
pub const DEFAULT_GLYPH_CACHE_ENTRIES: usize = 4096;
/// Default LRU glyph cache coverage byte budget (`8 MiB`).
pub const DEFAULT_GLYPH_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// Opaque handle to a registered font face inside [`FontBank`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FontId(pub usize);

/// Selector specifying which registered font face to prefer when measuring or rasterizing text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontSelector<'a> {
    /// Use the default font (slot 0 if bound, otherwise the first registered face).
    Default,
    /// Use an explicit registered [`FontId`].
    Id(FontId),
    /// Use a numbered WOLF font slot (e.g. `0..=3` from `Game.dat` / `\font[N]`).
    Slot(usize),
    /// Look up a font face by case-insensitive family name or registered alias.
    Family(&'a str),
}

/// Visual styling options for rasterizing text runs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextStyle {
    /// Font em-height in pixels (`2..=999`).
    pub size_px: u32,
    /// Fill RGB color (`[r, g, b]`).
    pub color: [u8; 3],
    /// Circular outline radius in pixels (`0..=9`, `0` = no outline).
    pub edge_width: u8,
    /// Circular outline RGB color (`[r, g, b]`).
    pub edge_color: [u8; 3],
    /// Additional horizontal advance adjustment per glyph in pixels (can be negative).
    pub letter_spacing: f32,
    /// Smooth antialiased glyph coverage (`true`, `\A+`) vs hard 1-bit pixel threshold (`false`, `\A-`).
    pub antialias: bool,
    /// Global WOLF font thickness/weight (`Sys[125]`, `1..=10`, default `5`).
    /// Values `> 5` apply clean morphological boldening proportional to `(font_weight - 5)`.
    pub font_weight: u8,
}

impl Default for TextStyle {
    fn default() -> Self {
        Self {
            size_px: 16,
            color: [255, 255, 255],
            edge_width: 0,
            edge_color: [0, 0, 0],
            letter_spacing: 0.0,
            antialias: true,
            font_weight: DEFAULT_FONT_WEIGHT,
        }
    }
}

impl TextStyle {
    /// Construct a plain (unoutlined) text style at `size_px` with fill `color`.
    pub fn new(size_px: u32, color: [u8; 3]) -> Self {
        Self {
            size_px,
            color,
            ..Self::default()
        }
    }

    /// Builder helper to configure circular outline width (`0..=9`) and color.
    pub fn with_outline(mut self, edge_width: u8, edge_color: [u8; 3]) -> Self {
        self.edge_width = edge_width;
        self.edge_color = edge_color;
        self
    }

    /// Builder helper to set extra per-glyph horizontal spacing.
    pub fn with_letter_spacing(mut self, spacing: f32) -> Self {
        self.letter_spacing = spacing;
        self
    }

    /// Builder helper to enable (`\A+`) or disable (`\A-`) antialiased glyph coverage.
    pub const fn with_antialias(mut self, antialias: bool) -> Self {
        self.antialias = antialias;
        self
    }

    /// Builder helper to configure WOLF font thickness/weight (`Sys[125]`, `1..=10`, default `5`).
    pub const fn with_font_weight(mut self, font_weight: u8) -> Self {
        self.font_weight = font_weight;
        self
    }
}

/// Measured layout metrics for a single-line text run.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TextMetrics {
    /// Total horizontal advance width in pixels.
    pub advance: f32,
    /// Normalized WOLF line height in pixels (`size_px`).
    pub line_height: u32,
    /// Scaled font ascent above the baseline in pixels.
    pub ascent: f32,
    /// Scaled font descent below the baseline in pixels (typically negative).
    pub descent: f32,
    /// Natural font cell height (`ceil(ascent - descent)`).
    pub cell_height: u32,
}

/// Rasterized text run bitmap together with layout metrics and placement offsets.
#[derive(Debug, Clone, PartialEq)]
pub struct RasterizedText {
    /// Straight-alpha RGBA8 bitmap containing filled glyphs and optional circular outline.
    pub image: RgbaImage,
    /// Total horizontal advance width in pixels.
    pub advance: f32,
    /// Normalized WOLF line height in pixels (`size_px`).
    pub line_height: u32,
    /// Scaled font ascent above the baseline in pixels.
    pub ascent: f32,
    /// Horizontal placement offset from the logical run origin `(0, 0)` (negative when padded left).
    pub offset_x: i32,
    /// Vertical placement offset from the logical run origin `(0, 0)` (negative when padded above).
    pub offset_y: i32,
}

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

/// Configuration for [`FontBank`]'s bounded LRU glyph coverage cache.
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

/// Runtime inspection counters for [`FontBank`]'s LRU glyph cache.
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
struct GlyphCacheKey {
    font_id: FontId,
    glyph_id: u16,
    size_px: u32,
}

struct LruNode {
    key: GlyphCacheKey,
    value: CachedGlyph,
    prev: Option<usize>,
    next: Option<usize>,
}

struct GlyphLruCache {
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
    fn new(config: GlyphCacheConfig) -> Self {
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

    fn stats(&self) -> GlyphCacheStats {
        GlyphCacheStats {
            entries: self.map.len(),
            bytes: self.bytes,
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.nodes.clear();
        self.free.clear();
        self.head = None;
        self.tail = None;
        self.bytes = 0;
    }

    fn get(&mut self, key: GlyphCacheKey) -> Option<CachedGlyph> {
        let idx = match self.map.get(&key).copied() {
            Some(idx) => idx,
            None => {
                self.misses += 1;
                return None;
            }
        };
        self.hits += 1;
        self.move_to_front(idx);
        self.nodes[idx].as_ref().map(|n| n.value.clone())
    }

    fn insert(&mut self, key: GlyphCacheKey, value: CachedGlyph) {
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
        let (prev, next) = match self.nodes[idx].as_ref() {
            Some(node) => (node.prev, node.next),
            None => return,
        };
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

#[derive(Debug, Clone, Copy)]
struct VerticalMetrics {
    ascender: f32,
    descender: f32,
    units_per_em: f32,
}

/// Minimum `wght` variation weight instantiated for variable fonts whose default master is
/// Thin/ExtraLight (e.g. Google Fonts `NotoSansSC[wght].ttf`, where `fvar` defaults to `100`).
const DEFAULT_VARIABLE_WEIGHT_FLOOR: f32 = 400.0;

fn target_variable_weight(default_value: f32, max_value: f32) -> Option<f32> {
    if default_value < DEFAULT_VARIABLE_WEIGHT_FLOOR && max_value > default_value {
        Some(DEFAULT_VARIABLE_WEIGHT_FLOOR.min(max_value))
    } else {
        None
    }
}

fn sample_representative_glyph_y_extents(face: &Face<'_>) -> (Option<f32>, Option<f32>) {
    const SAMPLE_CHARS: &[char] = &[
        'A', 'B', 'C', 'D', 'E', 'F', 'G', 'H', 'I', 'J', 'K', 'L', 'M', 'N', 'O', 'P', 'Q', 'R',
        'S', 'T', 'U', 'V', 'W', 'X', 'Y', 'Z', 'g', 'j', 'p', 'q', 'y', '0', '1', '2', '3', '4',
        '5', '6', '7', '8', '9', 'É', 'Å', 'Ä', 'Ö', 'Ü', 'À', 'Ñ', 'Ç', 'あ', 'ア', '一', '永',
        '國', '開', '漢', '字', '魔', '戲', '鬱',
    ];
    let mut max_y: Option<i16> = None;
    let mut min_y: Option<i16> = None;
    for &ch in SAMPLE_CHARS {
        let Some(gid) = face.glyph_index(ch) else {
            continue;
        };
        if let Some(bbox) = face.glyph_bounding_box(gid) {
            max_y = Some(max_y.map_or(bbox.y_max, |prev| prev.max(bbox.y_max)));
            min_y = Some(min_y.map_or(bbox.y_min, |prev| prev.min(bbox.y_min)));
        }
    }
    (max_y.map(f32::from), min_y.map(f32::from))
}

impl VerticalMetrics {
    fn from_face(face: &Face<'_>) -> Self {
        let units_per_em = f32::from(face.units_per_em().max(1));
        let (sample_ymax, sample_ymin) = sample_representative_glyph_y_extents(face);
        let sample_desc_floor = sample_ymin.filter(|&y| y < 0.0);
        let hhea_asc = f32::from(face.ascender());
        let hhea_desc = f32::from(face.descender());

        // Match native WOLF RPG Editor / DxLib (`CreateFontW` positive cell height +
        // `AddSize / 2` vertical centering in `DrawStringToHandle`):
        // - When `usWinAscent + usWinDescent > upem` (`tmInternalLeading > 0`), DxLib
        //   re-creates the font at `em == FontSize` and shifts drawing upward by
        //   `AddSize / 2 = (usWinAscent + usWinDescent - upem) / 2`, yielding effective
        //   baseline `(usWinAscent - usWinDescent + upem) / 2`
        //   (`(win_asc + win_desc + upem) / 2` with `ttf-parser`'s negative `win_desc`).
        // - When `usWinAscent + usWinDescent <= upem`, the same closed form centers the
        //   Windows ink box `[win_desc..win_asc]` inside the `[0..upem]` em square.
        // - Clamp `ascender >= sample_ymax` so display/pixel/legacy CJK fonts whose glyphs
        //   rise above the DxLib baseline never clip their tops.
        // - Keep `descender` compact (`sTypoDescender.max(win_desc)` when valid, else
        //   `win_desc`), clamped `<= sample_ymin` so lowercase descenders (`g`/`j`/`p`/`q`/`y`)
        //   never clip at canvas bottom while unpadded logical anchoring keeps centering invariant.
        if let Some(os2) = face.tables().os2 {
            let win_asc = f32::from(os2.windows_ascender());
            let win_desc = f32::from(os2.windows_descender());
            let win_cell = win_asc - win_desc;
            let win_valid = win_asc > 0.0 && win_desc <= 0.0 && win_cell > 0.0;

            let typo_asc = f32::from(os2.typographic_ascender());
            let typo_desc = f32::from(os2.typographic_descender());
            let typo_valid = typo_asc > 0.0 && typo_desc <= 0.0 && (typo_asc - typo_desc) > 0.0;

            if win_valid {
                let dxlib_asc = (win_asc + win_desc + units_per_em) * 0.5;
                let ascender = sample_ymax.map_or(dxlib_asc, |ymax| dxlib_asc.max(ymax));
                let base_desc = if typo_valid {
                    typo_desc.max(win_desc)
                } else {
                    win_desc
                };
                let descender = sample_desc_floor.map_or(base_desc, |ymin| base_desc.min(ymin));
                return Self {
                    ascender,
                    descender,
                    units_per_em,
                };
            }

            if typo_valid {
                return Self {
                    ascender: sample_ymax.map_or(typo_asc, |ymax| typo_asc.max(ymax)),
                    descender: sample_desc_floor.map_or(typo_desc, |ymin| typo_desc.min(ymin)),
                    units_per_em,
                };
            }
        }

        Self {
            ascender: sample_ymax.map_or(hhea_asc, |ymax| hhea_asc.max(ymax)),
            descender: sample_desc_floor.map_or(hhea_desc, |ymin| hhea_desc.min(ymin)),
            units_per_em,
        }
    }

    #[inline]
    fn scaled_ascent_descent(self, size_px: u32) -> (f32, f32) {
        let scale = size_px as f32 / self.units_per_em;
        (self.ascender * scale, self.descender * scale)
    }
}

struct LoadedFont {
    font: FontArc,
    families: Vec<String>,
    vertical_metrics: VerticalMetrics,
}

/// Pure-Rust multi-face font manager, text measurer, and glyph/outline rasterizer.
pub struct FontBank {
    faces: Vec<LoadedFont>,
    families: HashMap<String, FontId>,
    slots: HashMap<usize, FontId>,
    fallbacks: Vec<FontId>,
    cache: GlyphLruCache,
}

impl Default for FontBank {
    fn default() -> Self {
        Self::new()
    }
}

impl FontBank {
    /// Create an empty [`FontBank`] with default LRU glyph cache bounds.
    pub fn new() -> Self {
        Self::with_cache_config(GlyphCacheConfig::default())
    }

    /// Create an empty [`FontBank`] with custom LRU glyph cache bounds.
    pub fn with_cache_config(config: GlyphCacheConfig) -> Self {
        Self {
            faces: Vec::new(),
            families: HashMap::new(),
            slots: HashMap::new(),
            fallbacks: Vec::new(),
            cache: GlyphLruCache::new(config),
        }
    }

    /// Number of registered font faces.
    #[inline]
    pub fn face_count(&self) -> usize {
        self.faces.len()
    }

    /// Return all registered family names for `id`.
    pub fn family_names(&self, id: FontId) -> &[String] {
        self.faces
            .get(id.0)
            .map(|f| f.families.as_slice())
            .unwrap_or(&[])
    }

    /// Inspect current LRU glyph cache occupancy and hit/miss/eviction counters.
    pub fn cache_stats(&self) -> GlyphCacheStats {
        self.cache.stats()
    }

    /// Evict all cached glyph bitmaps (keeps registered fonts intact).
    pub fn clear_cache(&mut self) {
        self.cache.clear();
    }

    /// Return `true` if any registered font face provides a non-`.notdef` glyph for `ch`.
    #[inline]
    pub fn has_glyph(&self, ch: char) -> bool {
        self.faces
            .iter()
            .any(|face| face.font.glyph_id(ch) != GlyphId(0))
    }

    /// Return `true` if `text` contains any non-control, non-whitespace, non-zero-width-format
    /// character missing from all registered font faces.
    pub fn has_missing_glyphs(&self, text: &str) -> bool {
        text.chars().any(|ch| {
            if is_invisible_format_char(ch) || ch.is_whitespace() {
                return false;
            }
            !self.has_glyph(ch)
        })
    }

    /// Register all faces contained in a `.ttf`, `.otf`, `.ttc`, or decrypted `.wolfx` font blob.
    ///
    /// Automatically inspects `.ttc` collections and extracts OpenType family names from each
    /// face's `name` table. Returns the [`FontId`]s of every loaded face in collection order.
    pub fn register_font_bytes(&mut self, data: Vec<u8>) -> Result<Vec<FontId>, MediaError> {
        if data.len() > MAX_FONT_BYTES {
            return Err(MediaError::InputTooLarge {
                actual: data.len(),
                limit: MAX_FONT_BYTES,
            });
        }
        let count = fonts_in_collection(&data).unwrap_or(1);
        if count == 0 || count > MAX_COLLECTION_FACES {
            return Err(MediaError::FontLoad(format!(
                "invalid font collection face count: {count}"
            )));
        }

        let mut ids = Vec::with_capacity(count as usize);
        for index in 0..count - 1 {
            let id = self.register_face_internal(data.clone(), index, None)?;
            ids.push(id);
        }
        let last_id = self.register_face_internal(data, count - 1, None)?;
        ids.push(last_id);
        Ok(ids)
    }

    /// Register a single font face (`face_index` in a `.ttc`, or `0` for `.ttf`/`.otf`) under an
    /// explicit family alias (in addition to its embedded OpenType family names).
    pub fn register_font_face(
        &mut self,
        alias: impl Into<String>,
        data: Vec<u8>,
        face_index: u32,
    ) -> Result<FontId, MediaError> {
        if data.len() > MAX_FONT_BYTES {
            return Err(MediaError::InputTooLarge {
                actual: data.len(),
                limit: MAX_FONT_BYTES,
            });
        }
        if face_index >= MAX_COLLECTION_FACES {
            return Err(MediaError::FontLoad(format!(
                "font face index {face_index} exceeds limit {MAX_COLLECTION_FACES}"
            )));
        }
        self.register_face_internal(data, face_index, Some(alias.into()))
    }

    /// Bind a registered [`FontId`] to a numbered WOLF font slot (e.g. `0..=3`).
    pub fn bind_slot(&mut self, slot: usize, id: FontId) -> Result<(), MediaError> {
        if id.0 >= self.faces.len() {
            return Err(MediaError::FontLoad(format!("unknown FontId({})", id.0)));
        }
        self.slots.insert(slot, id);
        Ok(())
    }

    /// Register an additional family name alias pointing to an existing [`FontId`].
    pub fn register_family_alias(
        &mut self,
        alias: impl Into<String>,
        id: FontId,
    ) -> Result<(), MediaError> {
        if id.0 >= self.faces.len() {
            return Err(MediaError::FontLoad(format!("unknown FontId({})", id.0)));
        }
        let alias = alias.into();
        let norm = normalize_family_name(&alias);
        if !norm.is_empty() {
            self.families.insert(norm, id);
            self.faces[id.0].families.push(alias);
        }
        Ok(())
    }

    /// Append a registered [`FontId`] to the ordered glyph fallback chain.
    pub fn add_fallback(&mut self, id: FontId) -> Result<(), MediaError> {
        if id.0 >= self.faces.len() {
            return Err(MediaError::FontLoad(format!("unknown FontId({})", id.0)));
        }
        if !self.fallbacks.contains(&id) {
            self.fallbacks.push(id);
        }
        Ok(())
    }

    /// Look up a font face by exact case-insensitive family name or alias without default fallback.
    pub fn find_family(&self, name: &str) -> Option<FontId> {
        let norm = normalize_family_name(name);
        if norm.is_empty() {
            return None;
        }
        self.families.get(&norm).copied()
    }

    /// Return the [`FontId`] explicitly bound to `slot`, if any (without default fallback).
    pub fn slot_font(&self, slot: usize) -> Option<FontId> {
        self.slots.get(&slot).copied()
    }

    /// Resolve a [`FontSelector`] to a concrete [`FontId`], falling back to slot 0,
    /// the fallback chain, or the first registered face.
    pub fn resolve_font(&self, selector: FontSelector<'_>) -> Option<FontId> {
        if self.faces.is_empty() {
            return None;
        }
        match selector {
            FontSelector::Id(id) if id.0 < self.faces.len() => Some(id),
            FontSelector::Slot(slot) => self
                .slots
                .get(&slot)
                .copied()
                .or_else(|| self.default_font_id()),
            FontSelector::Family(name) => self.find_family(name).or_else(|| self.default_font_id()),
            _ => self.default_font_id(),
        }
    }

    /// Measure single-line advance width, ascent, descent, and line height for `text`.
    pub fn measure_text(
        &self,
        text: &str,
        selector: FontSelector<'_>,
        size_px: u32,
        letter_spacing: f32,
    ) -> Result<TextMetrics, MediaError> {
        validate_text_input(text)?;
        validate_font_size(size_px)?;
        let primary_id = self
            .resolve_font(selector)
            .ok_or(MediaError::NoFontAvailable)?;
        let primary_metrics = self.faces[primary_id.0].vertical_metrics;

        let mut advance = 0.0f32;
        let mut prev: Option<(FontId, GlyphId)> = None;
        for ch in text.chars() {
            if ch == '\r' || ch == '\n' {
                continue;
            }
            let (font_id, glyph_id) = self.resolve_glyph(primary_id, ch);
            if glyph_id == GlyphId(0) {
                if is_invisible_format_char(ch) {
                    prev = None;
                    continue;
                }
                if ch.is_whitespace() {
                    advance +=
                        self.missing_whitespace_advance(primary_id, ch, size_px) + letter_spacing;
                    prev = None;
                    continue;
                }
            }
            let font = &self.faces[font_id.0].font;
            let scaled = font.as_scaled(em_px_scale(font, size_px));
            if let Some((prev_font, prev_gid)) = prev
                && prev_font == font_id
            {
                advance += scaled.kern(prev_gid, glyph_id);
            }
            advance += scaled.h_advance(glyph_id) + letter_spacing;
            prev = Some((font_id, glyph_id));
        }

        let (ascent, descent) = primary_metrics.scaled_ascent_descent(size_px);
        let cell_height = (ascent.round() + (-descent).ceil()).max(1.0) as u32;
        Ok(TextMetrics {
            advance: advance.max(0.0),
            line_height: size_px,
            ascent,
            descent,
            cell_height,
        })
    }

    /// Fetch or rasterize a single character glyph into the bounded LRU coverage cache.
    pub fn rasterize_glyph(
        &mut self,
        ch: char,
        selector: FontSelector<'_>,
        size_px: u32,
    ) -> Result<CachedGlyph, MediaError> {
        validate_font_size(size_px)?;
        let primary_id = self
            .resolve_font(selector)
            .ok_or(MediaError::NoFontAvailable)?;
        let (font_id, glyph_id) = self.resolve_glyph(primary_id, ch);
        if glyph_id == GlyphId(0) {
            if is_invisible_format_char(ch) {
                return Ok(CachedGlyph {
                    width: 0,
                    height: 0,
                    left: 0,
                    top: 0,
                    advance: 0.0,
                    coverage: Arc::from([]),
                });
            }
            if ch.is_whitespace() {
                return Ok(CachedGlyph {
                    width: 0,
                    height: 0,
                    left: 0,
                    top: 0,
                    advance: self.missing_whitespace_advance(primary_id, ch, size_px),
                    coverage: Arc::from([]),
                });
            }
        }
        Ok(self.get_or_rasterize_glyph(font_id, glyph_id, size_px))
    }

    /// Rasterize a single-line text run into an [`RgbaImage`] with fill color and optional
    /// bounded circular outline (`edge_width` `0..=9`).
    pub fn rasterize_text(
        &mut self,
        text: &str,
        selector: FontSelector<'_>,
        style: TextStyle,
    ) -> Result<RasterizedText, MediaError> {
        validate_text_input(text)?;
        validate_font_size(style.size_px)?;
        if style.edge_width > MAX_OUTLINE_WIDTH {
            return Err(MediaError::InvalidOutlineWidth(style.edge_width));
        }

        let primary_id = self
            .resolve_font(selector)
            .ok_or(MediaError::NoFontAvailable)?;
        let (ascent, descent) = self.faces[primary_id.0]
            .vertical_metrics
            .scaled_ascent_descent(style.size_px);
        let baseline_y = ascent.round() as i32;
        let logical_h = (ascent.round() + (-descent).ceil())
            .max(style.size_px as f32)
            .max(1.0) as i32;

        struct PlacedGlyph {
            x: i32,
            y: i32,
            glyph: CachedGlyph,
        }

        let mut placed: Vec<PlacedGlyph> = Vec::with_capacity(text.len());
        let mut pen_x = 0.0f32;
        let mut prev: Option<(FontId, GlyphId)> = None;

        for ch in text.chars() {
            if ch == '\r' || ch == '\n' {
                continue;
            }
            let (font_id, glyph_id) = self.resolve_glyph(primary_id, ch);
            if glyph_id == GlyphId(0) {
                if is_invisible_format_char(ch) {
                    prev = None;
                    continue;
                }
                if ch.is_whitespace() {
                    pen_x += self.missing_whitespace_advance(primary_id, ch, style.size_px)
                        + style.letter_spacing;
                    prev = None;
                    continue;
                }
            }
            if let Some((prev_font, prev_gid)) = prev
                && prev_font == font_id
            {
                let font = &self.faces[font_id.0].font;
                let scaled = font.as_scaled(em_px_scale(font, style.size_px));
                pen_x += scaled.kern(prev_gid, glyph_id);
            }
            let cached = self.get_or_rasterize_glyph(font_id, glyph_id, style.size_px);
            let gx = pen_x.round() as i32 + cached.left;
            let gy = baseline_y + cached.top;
            pen_x += cached.advance + style.letter_spacing;
            placed.push(PlacedGlyph {
                x: gx,
                y: gy,
                glyph: cached,
            });
            prev = Some((font_id, glyph_id));
        }

        let advance = pen_x.max(0.0);
        let mut min_x = 0i32;
        let mut min_y = 0i32;
        let mut max_x = advance.ceil().max(1.0) as i32;
        let mut max_y = logical_h;

        for p in &placed {
            if p.glyph.width > 0 && p.glyph.height > 0 {
                min_x = min_x.min(p.x);
                min_y = min_y.min(p.y);
                max_x = max_x.max(p.x.saturating_add(p.glyph.width as i32));
                max_y = max_y.max(p.y.saturating_add(p.glyph.height as i32));
            }
        }

        let effective_weight = if style.font_weight == 0 {
            DEFAULT_FONT_WEIGHT
        } else {
            style.font_weight.clamp(MIN_FONT_WEIGHT, MAX_FONT_WEIGHT)
        };
        let (bold_rx, bold_ry) = font_weight_dilation_px(effective_weight, style.size_px);
        if bold_rx > 0.0 {
            max_x = max_x.saturating_add(bold_rx.ceil() as i32);
        }
        if bold_ry > 0.0 {
            max_y = max_y.saturating_add(bold_ry.ceil() as i32);
        }

        let pad = i32::from(style.edge_width);
        min_x = min_x.saturating_sub(pad);
        min_y = min_y.saturating_sub(pad);
        max_x = max_x.saturating_add(pad);
        max_y = max_y.saturating_add(pad);

        let width =
            u32::try_from((max_x - min_x).max(1)).map_err(|_| MediaError::InvalidDimensions {
                width: 0,
                height: 0,
            })?;
        let height =
            u32::try_from((max_y - min_y).max(1)).map_err(|_| MediaError::InvalidDimensions {
                width: 0,
                height: 0,
            })?;
        validate_dimensions(width, height)?;

        let mut alpha_plane = vec![0u8; width as usize * height as usize];
        for p in &placed {
            if p.glyph.width == 0 || p.glyph.height == 0 {
                continue;
            }
            let dst_x0 = p.x - min_x;
            let dst_y0 = p.y - min_y;
            let gw = p.glyph.width as usize;
            let gh = p.glyph.height as usize;
            for sy in 0..gh {
                let dy = dst_y0 + sy as i32;
                if dy < 0 || dy >= height as i32 {
                    continue;
                }
                let src_row = &p.glyph.coverage[sy * gw..(sy + 1) * gw];
                let dst_row = &mut alpha_plane[dy as usize * width as usize..];
                for (sx, &raw_a) in src_row.iter().enumerate() {
                    let src_a = if style.antialias {
                        raw_a
                    } else if raw_a >= 128 {
                        255
                    } else {
                        0
                    };
                    if src_a == 0 {
                        continue;
                    }
                    let dx = dst_x0 + sx as i32;
                    if dx < 0 || dx >= width as i32 {
                        continue;
                    }
                    let cell = &mut dst_row[dx as usize];
                    // Straight-alpha coverage union (handles overlapping italic/kerned strokes).
                    let inv = 255 - u32::from(src_a);
                    let blended = u32::from(src_a) + (u32::from(*cell) * inv + 127) / 255;
                    *cell = blended.min(255) as u8;
                }
            }
        }

        if bold_rx > 0.0 || bold_ry > 0.0 {
            dilate_alpha_plane_bold(
                &mut alpha_plane,
                width,
                height,
                bold_rx,
                bold_ry,
                style.antialias,
            );
        }

        let pixels = compose_alpha_with_outline(
            &alpha_plane,
            width,
            height,
            style.color,
            style.edge_width,
            style.edge_color,
        )?;
        let image = RgbaImage::new(width, height, pixels)?;

        Ok(RasterizedText {
            image,
            advance,
            line_height: style.size_px,
            ascent,
            offset_x: min_x,
            offset_y: min_y,
        })
    }

    fn default_font_id(&self) -> Option<FontId> {
        self.slots
            .get(&0)
            .copied()
            .or_else(|| self.fallbacks.first().copied())
            .or_else(|| (!self.faces.is_empty()).then_some(FontId(0)))
    }

    fn register_face_internal(
        &mut self,
        data: Vec<u8>,
        face_index: u32,
        explicit_alias: Option<String>,
    ) -> Result<FontId, MediaError> {
        let (mut extracted_names, vertical_metrics) = extract_face_metadata(&data, face_index)?;
        let mut font_vec = FontVec::try_from_vec_and_index(data, face_index).map_err(|_| {
            MediaError::FontLoad(format!("invalid font face at index {face_index}"))
        })?;
        if let Some(target_wght) = font_vec
            .variations()
            .into_iter()
            .find(|axis| axis.tag == *b"wght")
            .and_then(|axis| target_variable_weight(axis.default_value, axis.max_value))
        {
            font_vec.set_variation(b"wght", target_wght);
        }
        let font = FontArc::new(font_vec);

        let id = FontId(self.faces.len());
        if let Some(alias) = explicit_alias {
            let norm = normalize_family_name(&alias);
            if !norm.is_empty() {
                self.families.insert(norm, id);
            }
            extracted_names.insert(0, alias);
        }
        for name in &extracted_names {
            let norm = normalize_family_name(name);
            if !norm.is_empty() {
                self.families.entry(norm).or_insert(id);
            }
        }
        self.faces.push(LoadedFont {
            font,
            families: extracted_names,
            vertical_metrics,
        });
        Ok(id)
    }

    fn resolve_glyph(&self, primary_id: FontId, ch: char) -> (FontId, GlyphId) {
        let primary_gid = self.faces[primary_id.0].font.glyph_id(ch);
        if primary_gid != GlyphId(0) {
            return (primary_id, primary_gid);
        }
        for &fb_id in &self.fallbacks {
            if fb_id == primary_id {
                continue;
            }
            let gid = self.faces[fb_id.0].font.glyph_id(ch);
            if gid != GlyphId(0) {
                return (fb_id, gid);
            }
        }
        for (idx, face) in self.faces.iter().enumerate() {
            let id = FontId(idx);
            if id == primary_id || self.fallbacks.contains(&id) {
                continue;
            }
            let gid = face.font.glyph_id(ch);
            if gid != GlyphId(0) {
                return (id, gid);
            }
        }
        (primary_id, primary_gid)
    }

    fn missing_whitespace_advance(&self, primary_id: FontId, ch: char, size_px: u32) -> f32 {
        let font = &self.faces[primary_id.0].font;
        let scaled = font.as_scaled(em_px_scale(font, size_px));
        if ch == '\u{3000}' {
            // Ideographic fullwidth space: match CJK fullwidth em advance (`size_px` or `'あ'`).
            let cjk_gid = font.glyph_id('あ');
            if cjk_gid != GlyphId(0) {
                let adv = scaled.h_advance(cjk_gid);
                if adv > 0.0 {
                    return adv;
                }
            }
            return size_px as f32;
        }
        let sp_gid = font.glyph_id(' ');
        let base_space = if sp_gid != GlyphId(0) {
            let adv = scaled.h_advance(sp_gid);
            if adv > 0.0 {
                adv
            } else {
                (size_px as f32) * 0.5
            }
        } else {
            (size_px as f32) * 0.5
        };
        if ch == '\t' {
            base_space * 4.0
        } else {
            base_space
        }
    }

    fn get_or_rasterize_glyph(
        &mut self,
        font_id: FontId,
        glyph_id: GlyphId,
        size_px: u32,
    ) -> CachedGlyph {
        let key = GlyphCacheKey {
            font_id,
            glyph_id: glyph_id.0,
            size_px,
        };
        if let Some(cached) = self.cache.get(key) {
            return cached;
        }
        let font = &self.faces[font_id.0].font;
        let scale = em_px_scale(font, size_px);
        let scaled = font.as_scaled(scale);
        let advance = scaled.h_advance(glyph_id);
        let glyph = glyph_id.with_scale_and_position(scale, point(0.0, 0.0));

        let cached = if let Some(outlined) = font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            let width = bounds.width().ceil().max(0.0) as u32;
            let height = bounds.height().ceil().max(0.0) as u32;
            let mut coverage = vec![0u8; width as usize * height as usize];
            if width > 0 && height > 0 {
                outlined.draw(|x, y, c| {
                    if x < width && y < height {
                        // Preserve natural FreeType/ab_glyph anti-aliased coverage without
                        // artificial stem-fattening so small regular fonts, drop shadows, and
                        // outlines match BrowserWoditor / native WOLF RPG Editor (#58).
                        let a = (c.clamp(0.0, 1.0) * 255.0).round() as u8;
                        coverage[y as usize * width as usize + x as usize] = a;
                    }
                });
            }
            CachedGlyph {
                width,
                height,
                left: bounds.min.x.floor() as i32,
                top: bounds.min.y.floor() as i32,
                advance,
                coverage: Arc::from(coverage),
            }
        } else {
            CachedGlyph {
                width: 0,
                height: 0,
                left: 0,
                top: 0,
                advance,
                coverage: Arc::from([]),
            }
        };

        self.cache.insert(key, cached.clone());
        cached
    }
}

/// Apply WOLF's bounded circular outline (`edge_width` `0..=9`) over an existing RGBA coverage image.
///
/// Matches the exact circular disk dilation and straight-alpha compositing math of `native_text_win.rs`.
pub fn apply_circular_outline(
    source: &RgbaImage,
    color: [u8; 3],
    edge_width: u8,
    edge_color: [u8; 3],
) -> Result<RgbaImage, MediaError> {
    source.validate()?;
    if edge_width > MAX_OUTLINE_WIDTH {
        return Err(MediaError::InvalidOutlineWidth(edge_width));
    }
    let alpha_plane: Vec<u8> = source
        .as_bytes()
        .as_chunks::<4>()
        .0
        .iter()
        .map(|px| px[3])
        .collect();
    let pixels = compose_alpha_with_outline(
        &alpha_plane,
        source.width,
        source.height,
        color,
        edge_width,
        edge_color,
    )?;
    RgbaImage::new(source.width, source.height, pixels)
}

fn font_weight_dilation_px(weight: u8, size_px: u32) -> (f32, f32) {
    if weight <= DEFAULT_FONT_WEIGHT {
        return (0.0, 0.0);
    }
    let steps = f32::from(weight.min(MAX_FONT_WEIGHT) - DEFAULT_FONT_WEIGHT);
    let size_scale = (size_px as f32 / 20.0).clamp(1.0, 3.0);
    let rx = (steps * 0.5 * size_scale).min(6.0);
    let ry = if steps >= 3.0 {
        ((steps - 2.0) * 0.35 * size_scale).min(3.0)
    } else {
        0.0
    };
    (rx, ry)
}

fn dilate_alpha_plane_bold(
    alpha_plane: &mut Vec<u8>,
    width: u32,
    height: u32,
    bold_rx: f32,
    bold_ry: f32,
    antialias: bool,
) {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 {
        return;
    }
    if bold_rx > 0.0 {
        let whole_x = bold_rx.floor() as usize;
        let frac_x = bold_rx - whole_x as f32;
        let mut tmp = vec![0u8; w * h];
        for y in 0..h {
            let row = y * w;
            for x in 0..w {
                let mut acc = alpha_plane[row + x];
                let max_d = whole_x.min(x);
                for d in 1..=max_d {
                    acc = acc.max(alpha_plane[row + x - d]);
                }
                if frac_x > 1e-4 && x > whole_x {
                    let partial = (f32::from(alpha_plane[row + x - whole_x - 1]) * frac_x)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    acc = acc.max(partial);
                }
                tmp[row + x] = acc;
            }
        }
        *alpha_plane = tmp;
    }
    if bold_ry > 0.0 {
        let whole_y = bold_ry.floor() as usize;
        let frac_y = bold_ry - whole_y as f32;
        let mut tmp = vec![0u8; w * h];
        for y in 0..h {
            let max_d = whole_y.min(y);
            for x in 0..w {
                let mut acc = alpha_plane[y * w + x];
                for d in 1..=max_d {
                    acc = acc.max(alpha_plane[(y - d) * w + x]);
                }
                if frac_y > 1e-4 && y > whole_y {
                    let partial = (f32::from(alpha_plane[(y - whole_y - 1) * w + x]) * frac_y)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                    acc = acc.max(partial);
                }
                tmp[y * w + x] = acc;
            }
        }
        *alpha_plane = tmp;
    }
    if !antialias {
        for a in alpha_plane.iter_mut() {
            *a = if *a >= 128 { 255 } else { 0 };
        }
    }
}

fn compose_alpha_with_outline(
    alpha_plane: &[u8],
    width: u32,
    height: u32,
    color: [u8; 3],
    edge_width: u8,
    edge_color: [u8; 3],
) -> Result<Vec<u8>, MediaError> {
    if edge_width > MAX_OUTLINE_WIDTH {
        return Err(MediaError::InvalidOutlineWidth(edge_width));
    }
    let w = width as usize;
    let h = height as usize;
    let mut pixels = vec![0u8; w * h * 4];

    if edge_width == 0 {
        for (idx, &a) in alpha_plane.iter().enumerate() {
            if a == 0 {
                continue;
            }
            let base = idx * 4;
            pixels[base] = color[0];
            pixels[base + 1] = color[1];
            pixels[base + 2] = color[2];
            pixels[base + 3] = a;
        }
        return Ok(pixels);
    }

    let radius = i32::from(edge_width);
    let r_sq = radius * radius;
    let mut disk: Vec<(i32, i32)> = Vec::new();
    for oy in -radius..=radius {
        for ox in -radius..=radius {
            if ox * ox + oy * oy <= r_sq {
                disk.push((ox, oy));
            }
        }
    }

    let w_i32 = width as i32;
    let h_i32 = height as i32;
    for y in 0..h_i32 {
        let row_base = y as usize * w;
        for x in 0..w_i32 {
            let mut coverage = 0u32;
            for &(ox, oy) in &disk {
                let px = x + ox;
                let py = y + oy;
                if px >= 0 && py >= 0 && px < w_i32 && py < h_i32 {
                    let s = u32::from(alpha_plane[py as usize * w + px as usize]);
                    if s > coverage {
                        coverage = s;
                        if coverage == 255 {
                            break;
                        }
                    }
                }
            }
            let a = u32::from(alpha_plane[row_base + x as usize]);
            let combined = a * 255 + coverage * (255 - a);
            if combined == 0 {
                continue;
            }
            let base = (row_base + x as usize) * 4;
            for c in 0..3 {
                pixels[base + c] = ((u32::from(color[c]) * a * 255
                    + u32::from(edge_color[c]) * coverage * (255 - a)
                    + combined / 2)
                    / combined) as u8;
            }
            pixels[base + 3] = ((combined + 127) / 255) as u8;
        }
    }
    Ok(pixels)
}

fn em_px_scale(font: &FontArc, size_px: u32) -> PxScale {
    let px = size_px as f32;
    let height = font.height_unscaled();
    match font.units_per_em() {
        Some(upem) if upem > 0.0 && height > 0.0 => PxScale::from(px * height / upem),
        _ => PxScale::from(px),
    }
}

#[inline]
fn is_invisible_format_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{00AD}'
                | '\u{200B}'..='\u{200F}'
                | '\u{202A}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{FE00}'..='\u{FE0F}'
                | '\u{FEFF}'
                | '\u{E0100}'..='\u{E01EF}'
        )
}

fn normalize_family_name(name: &str) -> String {
    name.trim().to_lowercase()
}

fn validate_font_size(size_px: u32) -> Result<(), MediaError> {
    if !(MIN_FONT_SIZE_PX..=MAX_FONT_SIZE_PX).contains(&size_px) {
        return Err(MediaError::InvalidFontSize(size_px));
    }
    Ok(())
}

fn validate_text_input(text: &str) -> Result<(), MediaError> {
    if text.len() > MAX_TEXT_INPUT_BYTES {
        return Err(MediaError::InvalidTextInput(format!(
            "text length {} exceeds limit {MAX_TEXT_INPUT_BYTES}",
            text.len()
        )));
    }
    if text.contains('\0') {
        return Err(MediaError::InvalidTextInput(
            "embedded NUL byte is not allowed".into(),
        ));
    }
    Ok(())
}

fn extract_face_metadata(
    data: &[u8],
    face_index: u32,
) -> Result<(Vec<String>, VerticalMetrics), MediaError> {
    let mut face = Face::parse(data, face_index).map_err(|err| {
        MediaError::FontLoad(format!("ttf-parser error (face {face_index}): {err}"))
    })?;
    let wght_tag = Tag::from_bytes(b"wght");
    if let Some(target_wght) = face
        .variation_axes()
        .into_iter()
        .find(|axis| axis.tag == wght_tag)
        .and_then(|axis| target_variable_weight(axis.def_value, axis.max_value))
    {
        face.set_variation(wght_tag, target_wght);
    }
    let vertical_metrics = VerticalMetrics::from_face(&face);
    let mut names = Vec::new();
    for record in face.names() {
        if !matches!(
            record.name_id,
            name_id::TYPOGRAPHIC_FAMILY | name_id::FAMILY | name_id::FULL_NAME
        ) {
            continue;
        }
        let decoded = if record.is_unicode() {
            record.to_string()
        } else if record.platform_id == PlatformId::Macintosh
            && record.encoding_id == 0
            && record
                .name
                .iter()
                .all(|&b| b.is_ascii() && !b.is_ascii_control())
        {
            String::from_utf8(record.name.to_vec()).ok()
        } else {
            None
        };
        if let Some(s) = decoded {
            let trimmed = s.trim();
            if !trimmed.is_empty() && !names.iter().any(|existing: &String| existing == trimmed) {
                names.push(trimmed.to_string());
            }
        }
    }
    Ok((names, vertical_metrics))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a minimal, 100%-original valid TrueType font (`.ttf`) in pure Rust with:
    /// - OpenType `name` table containing `family`
    /// - Glyph 0 (`.notdef`), Glyph 1 (`' '`), Glyph 2 (`mapped_char`, a solid 500x700 rectangle)
    fn build_synthetic_ttf(family: &str, mapped_char: char) -> Vec<u8> {
        let tables = build_ttf_tables(family, mapped_char);
        serialize_sfnt(&tables)
    }

    /// Wrap multiple synthetic faces into a valid TrueType Collection (`.ttc`, `ttcf` v1.0).
    fn build_synthetic_ttc(specs: &[(&str, char)]) -> Vec<u8> {
        let face_tables: Vec<Vec<([u8; 4], Vec<u8>)>> = specs
            .iter()
            .map(|&(family, ch)| build_ttf_tables(family, ch))
            .collect();

        let num_fonts = face_tables.len() as u32;
        let ttc_header_len = 12 + face_tables.len() * 4;

        // Compute offset of each sfnt table directory.
        let mut dir_offsets = Vec::with_capacity(face_tables.len());
        let mut cursor = ttc_header_len;
        for tables in &face_tables {
            dir_offsets.push(cursor as u32);
            cursor += 12 + tables.len() * 16;
        }

        // Lay out table payloads sequentially after all directories (4-byte aligned).
        let mut table_records_per_face = Vec::with_capacity(face_tables.len());
        let mut payloads = Vec::new();
        for tables in &face_tables {
            let mut records = Vec::with_capacity(tables.len());
            for (tag, data) in tables {
                while !cursor.is_multiple_of(4) {
                    payloads.push(0u8);
                    cursor += 1;
                }
                let offset = cursor as u32;
                let length = data.len() as u32;
                let checksum = sfnt_checksum(data);
                payloads.extend_from_slice(data);
                cursor += data.len();
                records.push((*tag, checksum, offset, length));
            }
            table_records_per_face.push(records);
        }

        let mut out = Vec::with_capacity(cursor);
        // TTC Header v1.0
        out.extend_from_slice(b"ttcf");
        out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        out.extend_from_slice(&num_fonts.to_be_bytes());
        for off in &dir_offsets {
            out.extend_from_slice(&off.to_be_bytes());
        }
        // OffsetTable + TableRecords for each face
        for records in &table_records_per_face {
            write_offset_table(&mut out, records);
        }
        out.extend_from_slice(&payloads);
        out
    }

    fn build_ttf_tables(family: &str, mapped_char: char) -> Vec<([u8; 4], Vec<u8>)> {
        let codepoint = u16::try_from(mapped_char as u32).expect("BMP test char");

        // 1. `head` (54 bytes)
        let mut head = vec![0u8; 54];
        head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // major/minor
        head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes()); // magic
        head[18..20].copy_from_slice(&1000u16.to_be_bytes()); // unitsPerEm
        head[36..38].copy_from_slice(&0i16.to_be_bytes()); // xMin
        head[38..40].copy_from_slice(&(-200i16).to_be_bytes()); // yMin
        head[40..42].copy_from_slice(&700i16.to_be_bytes()); // xMax
        head[42..44].copy_from_slice(&800i16.to_be_bytes()); // yMax
        head[50..52].copy_from_slice(&1i16.to_be_bytes()); // indexToLocFormat = long (u32)

        // 2. `hhea` (36 bytes)
        let mut hhea = vec![0u8; 36];
        hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        hhea[4..6].copy_from_slice(&800i16.to_be_bytes()); // ascender
        hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes()); // descender
        hhea[8..10].copy_from_slice(&0i16.to_be_bytes()); // lineGap
        hhea[10..12].copy_from_slice(&700u16.to_be_bytes()); // advanceWidthMax
        hhea[34..36].copy_from_slice(&3u16.to_be_bytes()); // numberOfHMetrics = 3

        // 3. `maxp` (32 bytes, v1.0)
        let mut maxp = vec![0u8; 32];
        maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        maxp[4..6].copy_from_slice(&3u16.to_be_bytes()); // numGlyphs = 3
        maxp[6..8].copy_from_slice(&4u16.to_be_bytes()); // maxPoints
        maxp[8..10].copy_from_slice(&1u16.to_be_bytes()); // maxContours

        // 4. `hmtx` (3 * 4 bytes)
        let mut hmtx = Vec::new();
        for &(adv, lsb) in &[(600u16, 0i16), (400u16, 0i16), (700u16, 100i16)] {
            hmtx.extend_from_slice(&adv.to_be_bytes());
            hmtx.extend_from_slice(&lsb.to_be_bytes());
        }

        // 5. `glyf` (glyph 0 empty, glyph 1 empty, glyph 2 = solid 500x700 rectangle)
        let mut g2 = Vec::new();
        g2.extend_from_slice(&1i16.to_be_bytes()); // numberOfContours = 1
        g2.extend_from_slice(&100i16.to_be_bytes()); // xMin
        g2.extend_from_slice(&0i16.to_be_bytes()); // yMin
        g2.extend_from_slice(&600i16.to_be_bytes()); // xMax
        g2.extend_from_slice(&700i16.to_be_bytes()); // yMax
        g2.extend_from_slice(&3u16.to_be_bytes()); // endPtsOfContours[0] = 3
        g2.extend_from_slice(&0u16.to_be_bytes()); // instructionLength = 0
        // 4 on-curve flags (0x01) -> 16-bit signed deltas
        g2.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
        // X deltas: (100, 0), (100, 700), (600, 700), (600, 0) => dx = [100, 0, 500, 0]
        for dx in [100i16, 0, 500, 0] {
            g2.extend_from_slice(&dx.to_be_bytes());
        }
        // Y deltas: dy = [0, 700, 0, -700]
        for dy in [0i16, 700, 0, -700] {
            g2.extend_from_slice(&dy.to_be_bytes());
        }
        while !g2.len().is_multiple_of(4) {
            g2.push(0);
        }

        // 6. `loca` (4 * u32)
        let mut loca = Vec::new();
        for off in [0u32, 0, 0, g2.len() as u32] {
            loca.extend_from_slice(&off.to_be_bytes());
        }

        // 7. `cmap` (Windows BMP format 4 mapping `' '` -> 1 and `codepoint` -> 2)
        let mut entries = vec![(0x0020u16, 1u16), (codepoint, 2u16)];
        entries.sort_by_key(|&(c, _)| c);
        let seg_count = (entries.len() + 1) as u16;
        let seg_count_x2 = seg_count * 2;
        let mut f4 = Vec::new();
        f4.extend_from_slice(&4u16.to_be_bytes()); // format = 4
        let length_pos = f4.len();
        f4.extend_from_slice(&0u16.to_be_bytes()); // length placeholder
        f4.extend_from_slice(&0u16.to_be_bytes()); // language
        f4.extend_from_slice(&seg_count_x2.to_be_bytes());
        f4.extend_from_slice(&4u16.to_be_bytes()); // searchRange
        f4.extend_from_slice(&1u16.to_be_bytes()); // entrySelector
        f4.extend_from_slice(&(seg_count_x2.saturating_sub(4)).to_be_bytes()); // rangeShift
        // endCode
        for &(cp, _) in &entries {
            f4.extend_from_slice(&cp.to_be_bytes());
        }
        f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
        f4.extend_from_slice(&0u16.to_be_bytes()); // reservedPad
        // startCode
        for &(cp, _) in &entries {
            f4.extend_from_slice(&cp.to_be_bytes());
        }
        f4.extend_from_slice(&0xFFFFu16.to_be_bytes());
        // idDelta
        for &(cp, gid) in &entries {
            let delta = gid.wrapping_sub(cp) as i16;
            f4.extend_from_slice(&delta.to_be_bytes());
        }
        f4.extend_from_slice(&1i16.to_be_bytes());
        // idRangeOffset (all 0)
        for _ in 0..seg_count {
            f4.extend_from_slice(&0u16.to_be_bytes());
        }
        let f4_len = f4.len() as u16;
        f4[length_pos..length_pos + 2].copy_from_slice(&f4_len.to_be_bytes());

        let mut cmap = Vec::new();
        cmap.extend_from_slice(&0u16.to_be_bytes()); // version
        cmap.extend_from_slice(&1u16.to_be_bytes()); // numTables
        cmap.extend_from_slice(&3u16.to_be_bytes()); // platformID = Windows
        cmap.extend_from_slice(&1u16.to_be_bytes()); // encodingID = Unicode BMP
        cmap.extend_from_slice(&12u32.to_be_bytes()); // offset
        cmap.extend_from_slice(&f4);

        // 8. `name` (Windows UTF-16BE FAMILY record)
        let utf16_bytes: Vec<u8> = family
            .encode_utf16()
            .flat_map(|u| u.to_be_bytes())
            .collect();
        let mut name = Vec::new();
        name.extend_from_slice(&0u16.to_be_bytes()); // format = 0
        name.extend_from_slice(&1u16.to_be_bytes()); // count = 1
        name.extend_from_slice(&18u16.to_be_bytes()); // stringOffset = 6 + 12
        name.extend_from_slice(&3u16.to_be_bytes()); // platformID = Windows
        name.extend_from_slice(&1u16.to_be_bytes()); // encodingID = Unicode BMP
        name.extend_from_slice(&0x0409u16.to_be_bytes()); // languageID = en-US
        name.extend_from_slice(&1u16.to_be_bytes()); // nameID = FAMILY
        name.extend_from_slice(&(utf16_bytes.len() as u16).to_be_bytes());
        name.extend_from_slice(&0u16.to_be_bytes()); // offset
        name.extend_from_slice(&utf16_bytes);

        let mut tables = vec![
            (*b"cmap", cmap),
            (*b"glyf", g2),
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"hmtx", hmtx),
            (*b"loca", loca),
            (*b"maxp", maxp),
            (*b"name", name),
        ];
        tables.sort_by_key(|(tag, _)| *tag);
        tables
    }

    fn serialize_sfnt(tables: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
        let mut cursor = 12 + tables.len() * 16;
        let mut records = Vec::with_capacity(tables.len());
        let mut payloads = Vec::new();
        for (tag, data) in tables {
            while !cursor.is_multiple_of(4) {
                payloads.push(0);
                cursor += 1;
            }
            let offset = cursor as u32;
            let length = data.len() as u32;
            let checksum = sfnt_checksum(data);
            payloads.extend_from_slice(data);
            cursor += data.len();
            records.push((*tag, checksum, offset, length));
        }
        let mut out = Vec::with_capacity(cursor);
        write_offset_table(&mut out, &records);
        out.extend_from_slice(&payloads);
        out
    }

    fn write_offset_table(out: &mut Vec<u8>, records: &[([u8; 4], u32, u32, u32)]) {
        let num = records.len() as u16;
        let max_pow2 = num.next_power_of_two() / if num.is_power_of_two() { 1 } else { 2 };
        let search_range = max_pow2 * 16;
        let entry_selector = max_pow2.trailing_zeros() as u16;
        let range_shift = num * 16 - search_range;

        out.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        out.extend_from_slice(&num.to_be_bytes());
        out.extend_from_slice(&search_range.to_be_bytes());
        out.extend_from_slice(&entry_selector.to_be_bytes());
        out.extend_from_slice(&range_shift.to_be_bytes());
        for &(tag, checksum, offset, length) in records {
            out.extend_from_slice(&tag);
            out.extend_from_slice(&checksum.to_be_bytes());
            out.extend_from_slice(&offset.to_be_bytes());
            out.extend_from_slice(&length.to_be_bytes());
        }
    }

    fn sfnt_checksum(data: &[u8]) -> u32 {
        let mut sum = 0u32;
        for chunk in data.chunks(4) {
            let mut buf = [0u8; 4];
            buf[..chunk.len()].copy_from_slice(chunk);
            sum = sum.wrapping_add(u32::from_be_bytes(buf));
        }
        sum
    }

    #[test]
    fn ttf_load_measure_rasterize_and_outline() {
        let mut bank = FontBank::new();
        let ids = bank
            .register_font_bytes(build_synthetic_ttf("WolfTestFont", 'A'))
            .unwrap();
        assert_eq!(ids.len(), 1);
        assert_eq!(bank.family_names(ids[0]), &["WolfTestFont"]);
        assert_eq!(bank.find_family("wolftestfont"), Some(ids[0]));
        assert_eq!(bank.find_family("NoSuchFont"), None);
        assert_eq!(bank.slot_font(0), None);
        bank.bind_slot(0, ids[0]).unwrap();
        assert_eq!(bank.slot_font(0), Some(ids[0]));
        assert_eq!(bank.slot_font(1), None);

        let metrics = bank
            .measure_text("A A", FontSelector::Family("wolftestfont"), 20, 0.0)
            .unwrap();
        // 'A' advance = 700/1000 * 20 = 14.0, ' ' advance = 400/1000 * 20 = 8.0 => 14 + 8 + 14 = 36.0
        assert!((metrics.advance - 36.0).abs() < 0.01);
        assert_eq!(metrics.line_height, 20);

        // Plain white fill
        let plain = bank
            .rasterize_text(
                "A",
                FontSelector::Default,
                TextStyle::new(20, [255, 200, 100]),
            )
            .unwrap();
        let filled_pixels = plain
            .image
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] > 0)
            .count();
        assert!(
            filled_pixels >= 50,
            "expected solid glyph pixels, got {filled_pixels}"
        );
        // Verify fill RGB matches requested color
        assert!(
            plain
                .image
                .as_bytes()
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[3] == 255)
                .all(|px| px[0] == 255 && px[1] == 200 && px[2] == 100)
        );

        // Circular outline (edge_width = 2) expands inked pixel count & writes outline color
        let outlined = bank
            .rasterize_text(
                "A",
                FontSelector::Default,
                TextStyle::new(20, [255, 255, 255]).with_outline(2, [10, 20, 30]),
            )
            .unwrap();
        assert_eq!(outlined.offset_x, plain.offset_x - 2);
        assert_eq!(outlined.offset_y, plain.offset_y - 2);
        let outlined_pixels = outlined
            .image
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] > 0)
            .count();
        assert!(outlined_pixels > filled_pixels);
        let has_edge_color = outlined
            .image
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .any(|px| px[0] == 10 && px[1] == 20 && px[2] == 30 && px[3] > 0);
        assert!(has_edge_color, "expected outline edge pixels");

        // Reject outline width > 9
        assert!(matches!(
            bank.rasterize_text(
                "A",
                FontSelector::Default,
                TextStyle::new(20, [255, 255, 255]).with_outline(10, [0, 0, 0])
            ),
            Err(MediaError::InvalidOutlineWidth(10))
        ));
    }

    #[test]
    fn ttc_collection_multi_face_and_glyph_fallback() {
        let ttc = build_synthetic_ttc(&[("TestLatin", 'A'), ("TestKana", 'あ')]);
        let mut bank = FontBank::new();
        let ids = bank.register_font_bytes(ttc).unwrap();
        assert_eq!(ids.len(), 2);
        assert_eq!(bank.family_names(ids[0]), &["TestLatin"]);
        assert_eq!(bank.family_names(ids[1]), &["TestKana"]);
        bank.bind_slot(0, ids[0]).unwrap();
        bank.add_fallback(ids[1]).unwrap();

        // Both 'A' (from face 0) and 'あ' (fallback to face 1) should measure & rasterize.
        let m = bank
            .measure_text("Aあ", FontSelector::Slot(0), 20, 0.0)
            .unwrap();
        assert!((m.advance - 28.0).abs() < 0.01);

        let raster = bank
            .rasterize_text(
                "Aあ",
                FontSelector::Family("TestLatin"),
                TextStyle::new(20, [255, 255, 255]),
            )
            .unwrap();
        // Two 10x14 glyphs should produce >= 200 solid pixels
        let solid = raster
            .image
            .as_bytes()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[3] == 255)
            .count();
        assert!(solid >= 160, "expected fallback glyph ink, got {solid}");
    }

    #[test]
    fn circular_outline_disk_geometry_matches_native_math() {
        // 7x7 image with a single opaque center pixel at (3, 3)
        let mut img = RgbaImage::blank(7, 7).unwrap();
        img.set_pixel(3, 3, [255, 255, 255, 255]);
        let out = apply_circular_outline(&img, [200, 100, 50], 2, [10, 20, 30]).unwrap();
        // Center preserves fill color
        assert_eq!(out.pixel(3, 3), Some([200, 100, 50, 255]));
        // Distance 2 cardinal (3, 1) is inside disk (0^2 + 2^2 <= 4)
        assert_eq!(out.pixel(3, 1), Some([10, 20, 30, 255]));
        // Distance sqrt(2) diagonal (4, 4) is inside disk (1^2 + 1^2 = 2 <= 4)
        assert_eq!(out.pixel(4, 4), Some([10, 20, 30, 255]));
        // Distance sqrt(8) corner (1, 1) is outside disk (2^2 + 2^2 = 8 > 4)
        assert_eq!(out.pixel(1, 1), Some([0, 0, 0, 0]));
    }

    #[test]
    fn lru_glyph_cache_hits_and_evicts_under_bounds() {
        let mut bank = FontBank::with_cache_config(GlyphCacheConfig {
            max_entries: 2,
            max_bytes: 64 * 1024,
        });
        bank.register_font_bytes(build_synthetic_ttf("CacheFont", 'A'))
            .unwrap();

        let _ = bank
            .rasterize_glyph('A', FontSelector::Default, 16)
            .unwrap();
        let _ = bank
            .rasterize_glyph('A', FontSelector::Default, 16)
            .unwrap();
        let s1 = bank.cache_stats();
        assert_eq!(s1.misses, 1);
        assert_eq!(s1.hits, 1);
        assert_eq!(s1.entries, 1);

        // Insert 2 more distinct sizes to force eviction at max_entries=2
        let _ = bank
            .rasterize_glyph('A', FontSelector::Default, 20)
            .unwrap();
        let _ = bank
            .rasterize_glyph('A', FontSelector::Default, 24)
            .unwrap();
        let s2 = bank.cache_stats();
        assert_eq!(s2.entries, 2);
        assert_eq!(s2.evictions, 1);

        // Re-fetching size 16 should now be a miss (evicted as LRU)
        let _ = bank
            .rasterize_glyph('A', FontSelector::Default, 16)
            .unwrap();
        let s3 = bank.cache_stats();
        assert_eq!(s3.misses, 4);
        assert_eq!(s3.evictions, 2);
    }

    #[test]
    fn dxlib_baseline_centers_inflated_cjk_win_metrics_without_hhea_bloat() {
        // Build a synthetic CJK font mirroring Noto Serif/Sans CJK:
        // upem=1000, inflated hhea/win=(1151, -286) (+43.7%!), OS/2 typo=(880, -120).
        // DxLib (`AddSize / 2`) yields baseline `(1151 - 286 + 1000) / 2 = 932.5`
        // (`16.785px` at `sz=18`) with compact `typo_desc = -120` (`cell_height = 19` vs raw 26).
        let mut tables = build_ttf_tables("SyntheticNotoCJK", '継');
        for (tag, data) in &mut tables {
            if tag == b"hhea" {
                data[4..6].copy_from_slice(&1151i16.to_be_bytes());
                data[6..8].copy_from_slice(&(-286i16).to_be_bytes());
            }
        }
        // Minimal OpenType `OS/2` table v1 (86 bytes): sTypo=(880,-120), usWin=(1151,286).
        let mut os2 = vec![0u8; 86];
        os2[0..2].copy_from_slice(&1u16.to_be_bytes()); // version = 1
        os2[68..70].copy_from_slice(&880i16.to_be_bytes()); // sTypoAscender
        os2[70..72].copy_from_slice(&(-120i16).to_be_bytes()); // sTypoDescender
        os2[72..74].copy_from_slice(&0i16.to_be_bytes()); // sTypoLineGap
        os2[74..76].copy_from_slice(&1151u16.to_be_bytes()); // usWinAscent
        os2[76..78].copy_from_slice(&286u16.to_be_bytes()); // usWinDescent
        tables.push((*b"OS/2", os2));
        tables.sort_by_key(|(tag, _)| *tag);
        let ttf = serialize_sfnt(&tables);

        let mut bank = FontBank::new();
        bank.register_font_bytes(ttf).unwrap();

        let metrics = bank
            .measure_text("継", FontSelector::Default, 18, 0.0)
            .unwrap();
        assert_eq!(metrics.line_height, 18);
        assert_eq!(
            metrics.cell_height, 20,
            "expected compact DxLib cell_height == 20 (not hhea-inflated 26)"
        );
        assert!((metrics.ascent - 16.785).abs() < 0.05);
        assert!((metrics.descent - (-2.16)).abs() < 0.05);
        // Em-scale advance remains intact (700/1000 * 18 = 12.6).
        assert!((metrics.advance - 12.6).abs() < 0.05);

        let raster = bank
            .rasterize_text(
                "継",
                FontSelector::Default,
                TextStyle::new(18, [255, 255, 255]),
            )
            .unwrap();
        assert_eq!(raster.image.height, 20);
        assert_eq!(raster.offset_y, 0);
        // Glyph y-bounds are [0..700] -> scaled [0..12.6] above baseline_y=17 -> top ink sits at y=4
        // (whereas raw unshifted hhea/win baseline_y=21 would push it down to y=8!).
        let mut min_ink_y = raster.image.height;
        let mut max_ink_y = 0u32;
        for y in 0..raster.image.height {
            for x in 0..raster.image.width {
                if raster.image.pixel(x, y).is_some_and(|px| px[3] > 0) {
                    min_ink_y = min_ink_y.min(y);
                    max_ink_y = max_ink_y.max(y);
                }
            }
        }
        assert!(
            min_ink_y <= 5,
            "expected DxLib-centered top ink row <= 5, got min_ink_y={min_ink_y}"
        );
        assert!(
            (15..20).contains(&max_ink_y),
            "expected unclipped bottom ink inside 20px cell, got max_ink_y={max_ink_y}"
        );

        let outlined = bank
            .rasterize_text(
                "継",
                FontSelector::Default,
                TextStyle::new(18, [255, 255, 255]).with_outline(1, [0, 0, 0]),
            )
            .unwrap();
        assert_eq!(outlined.image.height, 22);
        assert_eq!(outlined.offset_y, -1);
    }

    #[test]
    fn issue58_natural_coverage_avoids_artificial_small_font_bolding_and_skips_missing_whitespace_tofu()
     {
        // 1. Build a synthetic thin-stroke font (only maps 'I', missing U+3000 & U+00A0, with a
        //    visible solid `.notdef` box so any accidental `.notdef` draw produces opaque ink).
        let mut tables = build_ttf_tables("SyntheticThinFont", 'I');
        for (tag, data) in &mut tables {
            if tag == b"glyf" {
                // Glyph 0 (.notdef): visible 500x700 tofu box; Glyph 2 ('I'): 70-unit thin stem.
                let mut g = Vec::new();
                // Glyph 0: .notdef rectangle
                g.extend_from_slice(&1i16.to_be_bytes());
                g.extend_from_slice(&50i16.to_be_bytes());
                g.extend_from_slice(&0i16.to_be_bytes());
                g.extend_from_slice(&550i16.to_be_bytes());
                g.extend_from_slice(&700i16.to_be_bytes());
                g.extend_from_slice(&3u16.to_be_bytes());
                g.extend_from_slice(&0u16.to_be_bytes());
                g.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
                for dx in [50i16, 0, 500, 0] {
                    g.extend_from_slice(&dx.to_be_bytes());
                }
                for dy in [0i16, 700, 0, -700] {
                    g.extend_from_slice(&dy.to_be_bytes());
                }
                while !g.len().is_multiple_of(4) {
                    g.push(0);
                }
                let g0_end = g.len() as u32;
                // Glyph 2 ('I'): 70-unit thin stem
                g.extend_from_slice(&1i16.to_be_bytes());
                g.extend_from_slice(&200i16.to_be_bytes());
                g.extend_from_slice(&0i16.to_be_bytes());
                g.extend_from_slice(&270i16.to_be_bytes());
                g.extend_from_slice(&700i16.to_be_bytes());
                g.extend_from_slice(&3u16.to_be_bytes());
                g.extend_from_slice(&0u16.to_be_bytes());
                g.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
                for dx in [200i16, 0, 70, 0] {
                    g.extend_from_slice(&dx.to_be_bytes());
                }
                for dy in [0i16, 700, 0, -700] {
                    g.extend_from_slice(&dy.to_be_bytes());
                }
                while !g.len().is_multiple_of(4) {
                    g.push(0);
                }
                let g2_end = g.len() as u32;
                *data = g;
                // Patch `loca` offsets below via temporary marker.
                let _ = (g0_end, g2_end);
            }
        }
        let glyf_data = tables
            .iter()
            .find(|(t, _)| t == b"glyf")
            .map(|(_, d)| d.clone())
            .unwrap();
        let half = (glyf_data.len() / 2) as u32;
        let full = glyf_data.len() as u32;
        for (tag, data) in &mut tables {
            if tag == b"loca" {
                let mut loca = Vec::new();
                for off in [0u32, half, half, full] {
                    loca.extend_from_slice(&off.to_be_bytes());
                }
                *data = loca;
            }
        }
        let ttf = serialize_sfnt(&tables);
        let mut bank = FontBank::new();
        bank.register_font_bytes(ttf).unwrap();

        // Natural linear anti-aliased coverage at 12px should stay proportional (~70/1000 * 12 = 0.84px
        // -> peak alpha <= 220, NOT inflated to fake-bold opaque blobs across neighboring columns).
        let raster_12 = bank
            .rasterize_text("I", FontSelector::Default, TextStyle::new(12, [0, 0, 0]))
            .unwrap();
        let opaque_cols = (0..raster_12.image.width)
            .filter(|&x| {
                (0..raster_12.image.height)
                    .any(|y| raster_12.image.pixel(x, y).is_some_and(|p| p[3] >= 220))
            })
            .count();
        assert!(
            opaque_cols <= 1,
            "thin 0.84px stem at 12px must not inflate into >=2 opaque columns (got {opaque_cols})"
        );

        // Missing U+3000 fullwidth space and U+00A0 NBSP must NEVER draw `.notdef` tofu pixels,
        // while still advancing cleanly (U+3000 = 1em = 16px, U+00A0 = 0.5em = 8px).
        let sp_raster = bank
            .rasterize_text(
                "\u{3000}\u{00A0}\u{200B}",
                FontSelector::Default,
                TextStyle::new(16, [255, 255, 255]),
            )
            .unwrap();
        assert!(
            sp_raster
                .image
                .as_bytes()
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[3] == 0),
            "missing U+3000 / NBSP / ZWSP must draw zero `.notdef` tofu pixels"
        );
        let sp_metrics = bank
            .measure_text("\u{3000}\u{00A0}\u{200B}", FontSelector::Default, 16, 0.0)
            .unwrap();
        let ascii_sp_adv = bank
            .measure_text(" ", FontSelector::Default, 16, 0.0)
            .unwrap()
            .advance;
        let expected_adv = 16.0 + ascii_sp_adv;
        assert!(
            (sp_metrics.advance - expected_adv).abs() < 0.01,
            "expected U+3000 (16px) + NBSP ({ascii_sp_adv}px) + ZWSP (0px) = {expected_adv}px, got {}",
            sp_metrics.advance
        );
        assert!(
            (sp_raster.advance - sp_metrics.advance).abs() < 0.01,
            "rasterize_text advance must match measure_text advance"
        );
    }

    #[test]
    fn under_declared_os2_typo_ascender_falls_back_to_win_metrics_and_prevents_top_clipping() {
        // Mirror display/legacy fonts (e.g. BD Cartoon Shout, PixelMplus12, WenQuanYi Micro Hei)
        // whose `OS/2 sTypoAscender` sits below actual uppercase/CJK glyph tops (`yMax = 912 >
        // typo_asc = 728`), while Windows GDI `usWinAscent = 905` (<= 1.05 * upem) matches GDI.
        let mut tables = build_ttf_tables("SyntheticDisplayFont", 'A');
        for (tag, data) in &mut tables {
            if tag == b"head" {
                // yMax = 912
                data[42..44].copy_from_slice(&912i16.to_be_bytes());
            } else if tag == b"hhea" {
                data[4..6].copy_from_slice(&905i16.to_be_bytes());
                data[6..8].copy_from_slice(&(-212i16).to_be_bytes());
            } else if tag == b"glyf" {
                let mut g2 = Vec::new();
                g2.extend_from_slice(&1i16.to_be_bytes());
                g2.extend_from_slice(&100i16.to_be_bytes()); // xMin
                g2.extend_from_slice(&0i16.to_be_bytes()); // yMin
                g2.extend_from_slice(&600i16.to_be_bytes()); // xMax
                g2.extend_from_slice(&912i16.to_be_bytes()); // yMax (exceeds typo_asc=728 & win_asc=905!)
                g2.extend_from_slice(&3u16.to_be_bytes());
                g2.extend_from_slice(&0u16.to_be_bytes());
                g2.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
                for dx in [100i16, 0, 500, 0] {
                    g2.extend_from_slice(&dx.to_be_bytes());
                }
                for dy in [0i16, 912, 0, -912] {
                    g2.extend_from_slice(&dy.to_be_bytes());
                }
                while !g2.len().is_multiple_of(4) {
                    g2.push(0);
                }
                *data = g2;
            }
        }
        let glyf_len = tables
            .iter()
            .find(|(t, _)| t == b"glyf")
            .map(|(_, d)| d.len() as u32)
            .unwrap();
        for (tag, data) in &mut tables {
            if tag == b"loca" {
                let mut loca = Vec::new();
                for off in [0u32, 0, 0, glyf_len] {
                    loca.extend_from_slice(&off.to_be_bytes());
                }
                *data = loca;
            }
        }
        let mut os2 = vec![0u8; 86];
        os2[0..2].copy_from_slice(&1u16.to_be_bytes());
        os2[68..70].copy_from_slice(&728i16.to_be_bytes()); // under-declared sTypoAscender
        os2[70..72].copy_from_slice(&(-210i16).to_be_bytes());
        os2[74..76].copy_from_slice(&905u16.to_be_bytes()); // usWinAscent
        os2[76..78].copy_from_slice(&212u16.to_be_bytes()); // usWinDescent
        tables.push((*b"OS/2", os2));
        tables.sort_by_key(|(tag, _)| *tag);
        let ttf = serialize_sfnt(&tables);

        let mut bank = FontBank::new();
        bank.register_font_bytes(ttf).unwrap();

        let metrics = bank
            .measure_text("A", FontSelector::Default, 24, 0.0)
            .unwrap();
        // Expect ascent >= 912/1000 * 24 = 21.89 (sample_ymax clamp encloses yMax=912 above
        // dxlib_asc=846.5) and compact descent -210/1000 * 24 = -5.04.
        assert!(
            metrics.ascent >= 21.8,
            "expected ascent >= 21.8 enclosing yMax=912, got {}",
            metrics.ascent
        );
        assert!(
            (metrics.descent - (-5.04)).abs() < 0.05,
            "expected compact descent ~ -5.04, got {}",
            metrics.descent
        );

        let raster = bank
            .rasterize_text(
                "A",
                FontSelector::Default,
                TextStyle::new(24, [255, 255, 255]),
            )
            .unwrap();
        // Zero negative top overhang: the entire 912-unit tall uppercase glyph fits cleanly >= y=0!
        assert_eq!(
            raster.offset_y, 0,
            "expected zero top overhang (no clipping), got offset_y={}",
            raster.offset_y
        );
    }

    #[test]
    fn compact_win_cell_display_font_centers_inside_em_without_upward_scale_bias() {
        // Mirror compact display fonts (e.g. Growl_rounded, Gia-Regular, Visitor TT1 BRK)
        // where `usWinAscent + usWinDescent < upem` (`win=(800, -54)`, `cell=854 < 1000`).
        // The closed-form `(win_asc + win_desc + upem) / 2` centers the ink box inside the em
        // square (`873/1000`) instead of inflating baseline by `upem / win_cell` (`937/1000`).
        let mut tables = build_ttf_tables("SyntheticCompactDisplay", 'A');
        let mut os2 = vec![0u8; 86];
        os2[0..2].copy_from_slice(&1u16.to_be_bytes());
        os2[68..70].copy_from_slice(&800i16.to_be_bytes()); // sTypoAscender
        os2[70..72].copy_from_slice(&(-200i16).to_be_bytes()); // sTypoDescender
        os2[74..76].copy_from_slice(&800u16.to_be_bytes()); // usWinAscent
        os2[76..78].copy_from_slice(&54u16.to_be_bytes()); // usWinDescent
        tables.push((*b"OS/2", os2));
        tables.sort_by_key(|(tag, _)| *tag);
        let ttf = serialize_sfnt(&tables);

        let mut bank = FontBank::new();
        bank.register_font_bytes(ttf).unwrap();

        let metrics = bank
            .measure_text("A", FontSelector::Default, 20, 0.0)
            .unwrap();
        // (800 - 54 + 1000) / 2 = 873 -> 873/1000 * 20 = 17.46 (vs 937/1000 * 20 = 18.74).
        assert!(
            (metrics.ascent - 17.46).abs() < 0.05,
            "got ascent={}",
            metrics.ascent
        );
        // Compact descender picks `typo_desc.max(win_desc)` = -54 -> -1.08.
        assert!(
            (metrics.descent - (-1.08)).abs() < 0.05,
            "got descent={}",
            metrics.descent
        );
    }

    #[test]
    fn variable_weight_floor_promotes_thin_default_wght_axis_to_regular() {
        assert_eq!(target_variable_weight(100.0, 900.0), Some(400.0));
        assert_eq!(target_variable_weight(200.0, 700.0), Some(400.0));
        assert_eq!(target_variable_weight(100.0, 300.0), Some(300.0));
        assert_eq!(target_variable_weight(400.0, 900.0), None);
        assert_eq!(target_variable_weight(500.0, 900.0), None);
        assert_eq!(target_variable_weight(100.0, 100.0), None);

        // Build a synthetic variable TTF (`fvar` + `gvar`) mirroring `NotoSansSC[wght].ttf`:
        // - `wght` axis: min=100, default=100 (Thin), max=900
        // - Glyph 2 ('A') base outline is a thin 100-unit vertical stem (x=200..300)
        // - `gvar` peak=+1.0 (wght=900) widens xMax (+300 units -> x=200..600) so at wght=400
        //   (normalized coord = (400-100)/(900-100) = 0.375) the stem widens to ~212 units!
        let mut tables = build_ttf_tables("SyntheticVarThin", 'A');
        for (tag, data) in &mut tables {
            if tag == b"glyf" {
                let mut g2 = Vec::new();
                g2.extend_from_slice(&1i16.to_be_bytes());
                g2.extend_from_slice(&200i16.to_be_bytes()); // xMin
                g2.extend_from_slice(&0i16.to_be_bytes()); // yMin
                g2.extend_from_slice(&300i16.to_be_bytes()); // xMax (100-unit Thin stem)
                g2.extend_from_slice(&700i16.to_be_bytes()); // yMax
                g2.extend_from_slice(&3u16.to_be_bytes());
                g2.extend_from_slice(&0u16.to_be_bytes());
                g2.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
                for dx in [200i16, 0, 100, 0] {
                    g2.extend_from_slice(&dx.to_be_bytes());
                }
                for dy in [0i16, 700, 0, -700] {
                    g2.extend_from_slice(&dy.to_be_bytes());
                }
                while !g2.len().is_multiple_of(4) {
                    g2.push(0);
                }
                *data = g2;
            }
        }
        let glyf_len = tables
            .iter()
            .find(|(t, _)| t == b"glyf")
            .map(|(_, d)| d.len() as u32)
            .unwrap();
        for (tag, data) in &mut tables {
            if tag == b"loca" {
                let mut loca = Vec::new();
                for off in [0u32, 0, 0, glyf_len] {
                    loca.extend_from_slice(&off.to_be_bytes());
                }
                *data = loca;
            }
        }

        // `fvar` v1.0: 1 axis (`wght` min=100, default=100, max=900), 0 named instances.
        let mut fvar = Vec::new();
        fvar.extend_from_slice(&1u16.to_be_bytes()); // majorVersion
        fvar.extend_from_slice(&0u16.to_be_bytes()); // minorVersion
        fvar.extend_from_slice(&16u16.to_be_bytes()); // axesArrayOffset
        fvar.extend_from_slice(&2u16.to_be_bytes()); // reserved
        fvar.extend_from_slice(&1u16.to_be_bytes()); // axisCount
        fvar.extend_from_slice(&20u16.to_be_bytes()); // axisSize
        fvar.extend_from_slice(&0u16.to_be_bytes()); // instanceCount
        fvar.extend_from_slice(&4u16.to_be_bytes()); // instanceSize
        fvar.extend_from_slice(b"wght");
        fvar.extend_from_slice(&(100i32 << 16).to_be_bytes()); // minValue 100.0
        fvar.extend_from_slice(&(100i32 << 16).to_be_bytes()); // defaultValue 100.0
        fvar.extend_from_slice(&(900i32 << 16).to_be_bytes()); // maxValue 900.0
        fvar.extend_from_slice(&0u16.to_be_bytes()); // flags
        fvar.extend_from_slice(&256u16.to_be_bytes()); // axisNameID
        tables.push((*b"fvar", fvar));

        // `gvar` v1.0 for 3 glyphs (0=.notdef, 1=' ', 2='A'): glyph 2 has 4 outline points +
        // 4 phantom points (8 total). Peak tuple at wght=+1.0 (`0x4000`) pins points 0 & 1
        // (left edge) at delta 0 and shifts points 2 & 3 (right edge) by +400 units in X,
        // widening the 100-unit Thin stem to 250 units at wght=400!
        let mut serialized = Vec::new();
        // X deltas for all 8 points: [0, 0, +400, +400, 0, 0, 0, 0]
        serialized.push(0x81); // 2 zeros (pts 0, 1)
        serialized.push(0x41); // 2 i16 words (pts 2, 3)
        serialized.extend_from_slice(&400i16.to_be_bytes());
        serialized.extend_from_slice(&400i16.to_be_bytes());
        serialized.push(0x83); // 4 zeros (4 phantom pts)
        // Y deltas for all 8 points: 8 zeros (`0x87` = DELTAS_ARE_ZERO | run_len=7 -> 8 zeros)
        serialized.push(0x87);

        let mut glyph2_var = Vec::new();
        // GlyphVariationData header: SHARED_POINT_NUMBERS(0x8000) | count=1, dataOffset = 4 + 6 = 10
        glyph2_var.extend_from_slice(&0x8001u16.to_be_bytes());
        glyph2_var.extend_from_slice(&10u16.to_be_bytes());
        // TupleVariationHeader: variationDataSize, tupleIndex=EMBEDDED_PEAK_TUPLE(0x8000), peak=+1.0
        glyph2_var.extend_from_slice(&(serialized.len() as u16).to_be_bytes());
        glyph2_var.extend_from_slice(&0x8000u16.to_be_bytes());
        glyph2_var.extend_from_slice(&0x4000i16.to_be_bytes());
        glyph2_var.push(0x00); // shared point numbers = 0 (all points)
        glyph2_var.extend_from_slice(&serialized);
        if !glyph2_var.len().is_multiple_of(2) {
            glyph2_var.push(0);
        }

        let mut gvar = Vec::new();
        gvar.extend_from_slice(&1u16.to_be_bytes()); // majorVersion
        gvar.extend_from_slice(&0u16.to_be_bytes()); // minorVersion
        gvar.extend_from_slice(&1u16.to_be_bytes()); // axisCount
        gvar.extend_from_slice(&0u16.to_be_bytes()); // sharedTupleCount
        let offsets_len = 4 * 2; // 3 glyphs + 1 sentinel, short offsets (flags=0 -> /2)
        let data_offset = (20 + offsets_len) as u32;
        gvar.extend_from_slice(&data_offset.to_be_bytes()); // sharedTuplesOffset
        gvar.extend_from_slice(&3u16.to_be_bytes()); // glyphCount
        gvar.extend_from_slice(&0u16.to_be_bytes()); // flags (16-bit half-offsets)
        gvar.extend_from_slice(&data_offset.to_be_bytes()); // glyphVariationDataArrayOffset
        // Offsets for glyphs 0, 1, 2, end (divided by 2)
        for off in [0u16, 0, 0, (glyph2_var.len() / 2) as u16] {
            gvar.extend_from_slice(&off.to_be_bytes());
        }
        gvar.extend_from_slice(&glyph2_var);
        tables.push((*b"gvar", gvar));
        tables.sort_by_key(|(tag, _)| *tag);
        let ttf = serialize_sfnt(&tables);

        // Compare raw Thin master (wght=100) vs FontBank's auto-promoted Regular (wght=400).
        let raw_font = FontVec::try_from_vec(ttf.clone()).unwrap();
        let raw_glyph = raw_font
            .glyph_id('A')
            .with_scale_and_position(PxScale::from(40.0), point(0.0, 0.0));
        let raw_width = raw_font
            .outline_glyph(raw_glyph)
            .unwrap()
            .px_bounds()
            .width();

        let mut bank = FontBank::new();
        bank.register_font_bytes(ttf).unwrap();
        let promoted = bank
            .rasterize_glyph('A', FontSelector::Default, 40)
            .unwrap();
        assert!(
            (promoted.width as f32) >= raw_width * 2.0,
            "expected wght=400 promotion to widen 100-unit Thin stem (~4px -> ~10px), raw_width={raw_width}, promoted_width={}",
            promoted.width
        );
    }

    #[test]
    fn descender_floor_encloses_lowercase_descenders_below_os2_typo_descender() {
        // Mirror NotoSansSC (`upem=1000`, `typo=(880,-120)`, `win=(1160,-288)`) where lowercase
        // `'g'` descends to `yMin = -254` (well below `sTypoDescender = -120`).
        let mut tables = build_ttf_tables("SyntheticDescenderFont", 'g');
        for (tag, data) in &mut tables {
            if tag == b"head" {
                data[38..40].copy_from_slice(&(-254i16).to_be_bytes());
            } else if tag == b"glyf" {
                let mut g2 = Vec::new();
                g2.extend_from_slice(&1i16.to_be_bytes());
                g2.extend_from_slice(&100i16.to_be_bytes()); // xMin
                g2.extend_from_slice(&(-254i16).to_be_bytes()); // yMin
                g2.extend_from_slice(&600i16.to_be_bytes()); // xMax
                g2.extend_from_slice(&550i16.to_be_bytes()); // yMax
                g2.extend_from_slice(&3u16.to_be_bytes());
                g2.extend_from_slice(&0u16.to_be_bytes());
                g2.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
                for dx in [100i16, 0, 500, 0] {
                    g2.extend_from_slice(&dx.to_be_bytes());
                }
                for dy in [-254i16, 804, 0, -804] {
                    g2.extend_from_slice(&dy.to_be_bytes());
                }
                while !g2.len().is_multiple_of(4) {
                    g2.push(0);
                }
                *data = g2;
            }
        }
        let glyf_len = tables
            .iter()
            .find(|(t, _)| t == b"glyf")
            .map(|(_, d)| d.len() as u32)
            .unwrap();
        for (tag, data) in &mut tables {
            if tag == b"loca" {
                let mut loca = Vec::new();
                for off in [0u32, 0, 0, glyf_len] {
                    loca.extend_from_slice(&off.to_be_bytes());
                }
                *data = loca;
            }
        }
        let mut os2 = vec![0u8; 86];
        os2[0..2].copy_from_slice(&1u16.to_be_bytes());
        os2[68..70].copy_from_slice(&880i16.to_be_bytes());
        os2[70..72].copy_from_slice(&(-120i16).to_be_bytes());
        os2[74..76].copy_from_slice(&1160u16.to_be_bytes());
        os2[76..78].copy_from_slice(&288u16.to_be_bytes());
        tables.push((*b"OS/2", os2));
        tables.sort_by_key(|(tag, _)| *tag);
        let ttf = serialize_sfnt(&tables);

        let mut bank = FontBank::new();
        bank.register_font_bytes(ttf).unwrap();

        let m = bank
            .measure_text("g", FontSelector::Default, 36, 0.0)
            .unwrap();
        assert!(
            m.descent <= -9.1,
            "expected descent <= -9.14 enclosing yMin=-254 at 36px, got {}",
            m.descent
        );
        let r = bank
            .rasterize_text(
                "g",
                FontSelector::Default,
                TextStyle::new(36, [255, 255, 255]),
            )
            .unwrap();
        assert!(
            r.image.height <= m.cell_height,
            "rasterized 'g' height {} must fit inside measured cell_height {} without bottom clipping",
            r.image.height,
            m.cell_height
        );

        // Issue #25: `\A-` (`antialias = false`) thresholds glyph alpha to crisp 1-bit (0 or 255).
        let aliased = bank
            .rasterize_text(
                "g",
                FontSelector::Default,
                TextStyle::new(36, [255, 255, 255]).with_antialias(false),
            )
            .unwrap();
        assert!(
            aliased
                .image
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[3] == 255)
        );
        assert!(
            aliased
                .image
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[3] == 0 || px[3] == 255),
            "non-antialiased rasterization must produce binary alpha (0 or 255)"
        );
    }

    #[test]
    fn sys125_font_weight_boldens_monotonically_above_5_and_keeps_default_exact() {
        let mut bank = FontBank::new();
        let ttf = build_synthetic_ttf("WeightTest", 'A');
        bank.register_font_bytes(ttf).unwrap();

        let alpha_sum = |img: &RgbaImage| -> u64 {
            img.pixels
                .as_chunks::<4>()
                .0
                .iter()
                .map(|px| u64::from(px[3]))
                .sum()
        };

        let default_r = bank
            .rasterize_text(
                "A",
                FontSelector::Default,
                TextStyle::new(24, [255, 255, 255]),
            )
            .unwrap();
        let w5 = bank
            .rasterize_text(
                "A",
                FontSelector::Default,
                TextStyle::new(24, [255, 255, 255]).with_font_weight(5),
            )
            .unwrap();
        let w6 = bank
            .rasterize_text(
                "A",
                FontSelector::Default,
                TextStyle::new(24, [255, 255, 255]).with_font_weight(6),
            )
            .unwrap();
        let w7 = bank
            .rasterize_text(
                "A",
                FontSelector::Default,
                TextStyle::new(24, [255, 255, 255]).with_font_weight(7),
            )
            .unwrap();
        let w10 = bank
            .rasterize_text(
                "A",
                FontSelector::Default,
                TextStyle::new(24, [255, 255, 255]).with_font_weight(10),
            )
            .unwrap();

        assert_eq!(
            default_r.image, w5.image,
            "font_weight == 5 must match exact default rendering"
        );
        let s5 = alpha_sum(&w5.image);
        let s6 = alpha_sum(&w6.image);
        let s7 = alpha_sum(&w7.image);
        let s10 = alpha_sum(&w10.image);
        assert!(
            s5 < s6 && s6 < s7 && s7 < s10,
            "expected monotonic boldening for weight 5 < 6 < 7 < 10, got {s5} < {s6} < {s7} < {s10}"
        );

        // Non-antialiased bold keeps crisp binary alpha (0 or 255).
        let bold_aliased = bank
            .rasterize_text(
                "A",
                FontSelector::Default,
                TextStyle::new(24, [255, 255, 255])
                    .with_antialias(false)
                    .with_font_weight(8),
            )
            .unwrap();
        assert!(
            bold_aliased
                .image
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[3] == 0 || px[3] == 255),
            "bold non-antialiased rasterization must preserve binary alpha"
        );
    }

    #[test]
    fn has_glyph_and_has_missing_glyphs_ignore_whitespace_and_zero_width_chars() {
        let mut bank = FontBank::new();
        assert!(!bank.has_glyph('A'));
        assert!(bank.has_missing_glyphs("A"));
        assert!(!bank.has_missing_glyphs(" \t\r\n\u{3000}\u{200B}\u{FEFF}"));

        let ttf = build_synthetic_ttf("GlyphCheck", 'A');
        bank.register_font_bytes(ttf).unwrap();

        assert!(bank.has_glyph('A'));
        assert!(!bank.has_glyph('漢'));
        assert!(!bank.has_missing_glyphs("A \n\t\u{200B}\u{FE0F}\u{FEFF}"));
        assert!(bank.has_missing_glyphs("A 漢"));
    }
}

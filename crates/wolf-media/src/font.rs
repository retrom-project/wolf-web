//! Pure-Rust OpenType/TrueType font engine (`.ttf`, `.otf`, `.ttc`, decrypted `.wolfx` bytes).
//!
//! Replaces platform-specific GDI32 rasterization with portable `ab_glyph` + `ttf-parser`
//! outline rasterization, multi-face `.ttc` collection loading, automatic glyph-level
//! fallback, bounded circular outlines (`edge_width` `0..=9`), and a bounded O(1) LRU
//! glyph coverage cache.

mod cache;
mod metrics;
mod raster;
mod retain;
mod sc_priority;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use ab_glyph::{Font, FontRef, GlyphId, ScaleFont, VariableFont, point};
use self_cell::self_cell;
use ttf_parser::fonts_in_collection;

use crate::MediaError;
use crate::image::RgbaImage;

pub use cache::{
    CachedGlyph, DEFAULT_GLYPH_CACHE_BYTES, DEFAULT_GLYPH_CACHE_ENTRIES, GlyphCacheConfig,
    GlyphCacheStats,
};
use cache::{GlyphCacheKey, GlyphLruCache};
pub use metrics::is_placeholder_notdef_font;
use metrics::{
    VerticalMetrics, em_px_scale, extract_face_metadata, is_invisible_format_char,
    normalize_family_name, target_variable_weight, validate_font_size, validate_text_input,
};
pub use raster::apply_circular_outline;
use raster::{PlacedGlyph, compose_placed_glyphs};
use sc_priority::assess_loaded_sc_face;
pub use sc_priority::{
    CjkFontRegion, SC_CORE_COVERAGE_PROBE, SC_EXTENDED_COVERAGE_PROBE, ScFontAssessment,
    assess_sc_font_bytes, is_cjk_sc_priority_char,
};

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

type FontRefDependent<'a> = FontRef<'a>;

self_cell! {
    struct SharedFontFace {
        owner: Arc<Vec<u8>>,
        #[covariant]
        dependent: FontRefDependent,
    }
}

struct LoadedFont {
    font: SharedFontFace,
    families: Vec<String>,
    vertical_metrics: VerticalMetrics,
    sc_assessment: ScFontAssessment,
    /// Per-glyph cached outline visibility (`0 = unknown`, `1 = empty`, `2 = visible`) so
    /// repeated `measure_text`/`rasterize_text` calls skip re-parsing TTF/CFF outlines.
    outline_visible: Vec<AtomicU8>,
}

impl LoadedFont {
    #[inline]
    fn font_ref(&self) -> &FontRef<'_> {
        self.font.borrow_dependent()
    }

    #[inline]
    fn visible_glyph_id(&self, ch: char) -> Option<GlyphId> {
        let font = self.font_ref();
        let gid = font.glyph_id(ch);
        if gid == GlyphId(0) {
            return None;
        }
        if is_invisible_format_char(ch) || ch.is_whitespace() {
            return Some(gid);
        }
        if let Some(slot) = self.outline_visible.get(usize::from(gid.0)) {
            match slot.load(Ordering::Relaxed) {
                2 => return Some(gid),
                1 => return None,
                _ => {
                    let visible = font.outline(gid).is_some();
                    slot.store(if visible { 2 } else { 1 }, Ordering::Relaxed);
                    return visible.then_some(gid);
                }
            }
        }
        font.outline(gid).is_some().then_some(gid)
    }
}

/// Pure-Rust multi-face font manager, text measurer, and glyph/outline rasterizer.
pub struct FontBank {
    faces: Vec<LoadedFont>,
    families: HashMap<String, FontId>,
    slots: HashMap<usize, FontId>,
    fallbacks: Vec<FontId>,
    system_fallback: Option<FontId>,
    sc_font_priority: bool,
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
            system_fallback: None,
            sc_font_priority: false,
            cache: GlyphLruCache::new(config),
        }
    }

    /// Enables or disables Simplified Chinese CJK glyph priority routing.
    ///
    /// When enabled and the selected primary font fails [`ScFontAssessment::is_acceptable_sc`],
    /// CJK ideographs and CJK punctuation resolve first from the highest-ranked SC font (such as
    /// the preloaded `NotoSansSC` fallback) while preserving the game font for ASCII/custom symbols.
    pub fn set_sc_font_priority(&mut self, enabled: bool) {
        if self.sc_font_priority != enabled {
            self.sc_font_priority = enabled;
            self.cache.clear();
        }
    }

    /// Returns `true` when Simplified Chinese CJK glyph priority routing is enabled.
    #[inline]
    pub const fn sc_font_priority(&self) -> bool {
        self.sc_font_priority
    }

    /// Returns the graded Simplified Chinese assessment for a registered [`FontId`].
    pub fn face_sc_assessment(&self, id: FontId) -> Option<ScFontAssessment> {
        self.faces.get(id.0).map(|f| f.sc_assessment)
    }

    /// Returns `true` when `id` passes the Simplified Chinese core coverage probe and is not
    /// tagged as a non-SC CJK region.
    pub fn face_supports_sc(&self, id: FontId) -> bool {
        self.face_sc_assessment(id)
            .is_some_and(ScFontAssessment::is_acceptable_sc)
    }

    /// Number of registered font faces.
    #[inline]
    pub fn face_count(&self) -> usize {
        self.faces.len()
    }

    /// Return all registered family names for `id`.
    pub fn family_names(&self, id: FontId) -> &[String] {
        self.faces.get(id.0).map_or(&[], |f| f.families.as_slice())
    }

    /// Inspect current LRU glyph cache occupancy and hit/miss/eviction counters.
    pub fn cache_stats(&self) -> GlyphCacheStats {
        self.cache.stats()
    }

    /// Evict all cached glyph bitmaps (keeps registered fonts intact).
    pub fn clear_cache(&mut self) {
        self.cache.clear();
    }

    /// Return `true` if any registered font face provides a visible (non-`.notdef`,
    /// non-empty-outline) glyph for `ch`.
    #[inline]
    pub fn has_glyph(&self, ch: char) -> bool {
        self.faces
            .iter()
            .any(|face| face.visible_glyph_id(ch).is_some())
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

        let shared: Arc<Vec<u8>> = Arc::new(data);
        let mut ids = Vec::with_capacity(count as usize);
        for index in 0..count {
            let id = self.register_face_internal(Arc::clone(&shared), index, None)?;
            ids.push(id);
        }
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
        self.register_face_internal(Arc::new(data), face_index, Some(alias.into()))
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

    /// Register a fallback family name alias (such as a bundled font's file name or stem)
    /// without overwriting an already-registered embedded OpenType family name.
    pub fn register_family_alias_if_absent(
        &mut self,
        alias: impl Into<String>,
        id: FontId,
    ) -> Result<bool, MediaError> {
        if id.0 >= self.faces.len() {
            return Err(MediaError::FontLoad(format!("unknown FontId({})", id.0)));
        }
        let alias = alias.into();
        let norm = normalize_family_name(&alias);
        if norm.is_empty() || self.families.contains_key(&norm) {
            return Ok(false);
        }
        self.families.insert(norm, id);
        self.faces[id.0].families.push(alias);
        Ok(true)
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

    /// Designate the host/OS default fallback font used when an explicit secondary WOLF font slot
    /// (`\font[N]` with `N >= 1`) is unbound (matching DxLib `CreateFontToHandle("", ...)`).
    pub fn set_system_fallback(&mut self, id: FontId) -> Result<(), MediaError> {
        if id.0 >= self.faces.len() {
            return Err(MediaError::FontLoad(format!("unknown FontId({})", id.0)));
        }
        self.system_fallback = Some(id);
        Ok(())
    }

    /// Return the designated host/OS default fallback font, if any.
    pub fn system_fallback_font(&self) -> Option<FontId> {
        self.system_fallback
    }

    /// Look up a font face by exact case-insensitive family name or alias without default fallback.
    ///
    /// Also resolves WOLF `Game.dat` / `SysS[62..67]` font references written as file names or
    /// relative paths (e.g. `"Mgen+ 1pp regular.ttf"` or `"Font/MyFont.otf.wolfx"`) by checking
    /// the stripped basename and extensionless stem when exact family lookup misses.
    pub fn find_family(&self, name: &str) -> Option<FontId> {
        let norm = normalize_family_name(name);
        if norm.is_empty() {
            return None;
        }
        if let Some(&id) = self.families.get(&norm) {
            return Some(id);
        }
        let base = norm.rsplit(['/', '\\']).next().unwrap_or(&norm).trim();
        let without_wolfx = base.strip_suffix(".wolfx").unwrap_or(base).trim();
        if !without_wolfx.is_empty()
            && without_wolfx != norm
            && let Some(&id) = self.families.get(without_wolfx)
        {
            return Some(id);
        }
        for ext in [".ttf", ".otf", ".ttc"] {
            if let Some(stem) = without_wolfx.strip_suffix(ext) {
                let stem = stem.trim();
                if !stem.is_empty()
                    && let Some(&id) = self.families.get(stem)
                {
                    return Some(id);
                }
            }
        }
        None
    }

    /// Return the [`FontId`] explicitly bound to `slot`, if any (without default fallback).
    pub fn slot_font(&self, slot: usize) -> Option<FontId> {
        self.slots.get(&slot).copied()
    }

    /// Resolve a [`FontSelector`] to a concrete [`FontId`].
    ///
    /// - `Slot(0)` falls back to [`Self::default_font_id`].
    /// - Unbound secondary slots (`Slot(N)` for `N >= 1`, e.g. `\font[1]` when `Game.dat`
    ///   `fallback_fonts[0]` is empty) resolve to the OS/host fallback font rather than slot 0,
    ///   matching DxLib `CreateFontToHandle("", ...)` behavior.
    pub fn resolve_font(&self, selector: FontSelector<'_>) -> Option<FontId> {
        if self.faces.is_empty() {
            return None;
        }
        match selector {
            FontSelector::Id(id) if id.0 < self.faces.len() => Some(id),
            FontSelector::Slot(slot) => self.slots.get(&slot).copied().or_else(|| {
                if slot > 0 {
                    self.system_fallback_font_id()
                        .or_else(|| self.default_font_id())
                } else {
                    self.default_font_id()
                }
            }),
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
            let face = &self.faces[font_id.0];
            let font = face.font_ref();
            let scaled = font.as_scaled(em_px_scale(
                font,
                size_px,
                face.vertical_metrics.dxlib_em_ratio(),
            ));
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
                let face = &self.faces[font_id.0];
                let font = face.font_ref();
                let scaled = font.as_scaled(em_px_scale(
                    font,
                    style.size_px,
                    face.vertical_metrics.dxlib_em_ratio(),
                ));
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

        compose_placed_glyphs(&placed, pen_x.max(0.0), ascent, logical_h, style)
    }

    fn system_fallback_font_id(&self) -> Option<FontId> {
        if let Some(id) = self.system_fallback {
            return Some(id);
        }
        // Prefer the first fallback face not bound to any game font slot (e.g. CLI `--font` OS
        // Gothic appended after VFS-autoloaded game fonts), else any fallback distinct from slot 0.
        let slot0 = self.slots.get(&0).copied();
        self.fallbacks
            .iter()
            .copied()
            .find(|id| !self.slots.values().any(|bound| bound == id))
            .or_else(|| self.fallbacks.iter().copied().find(|id| Some(*id) != slot0))
            .or_else(|| self.fallbacks.first().copied())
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
        data: Arc<Vec<u8>>,
        face_index: u32,
        explicit_alias: Option<String>,
    ) -> Result<FontId, MediaError> {
        let (mut extracted_names, vertical_metrics) =
            extract_face_metadata(data.as_slice(), face_index)?;
        let font = SharedFontFace::try_new(data, |bytes| {
            let mut font_ref = FontRef::try_from_slice_and_index(bytes.as_slice(), face_index)
                .map_err(|_| {
                    MediaError::FontLoad(format!("invalid font face at index {face_index}"))
                })?;
            if let Some(target_wght) = font_ref
                .variations()
                .into_iter()
                .find(|axis| axis.tag == *b"wght")
                .and_then(|axis| target_variable_weight(axis.default_value, axis.max_value))
            {
                font_ref.set_variation(b"wght", target_wght);
            }
            Ok(font_ref)
        })?;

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
        let sc_assessment = assess_loaded_sc_face(
            font.borrow_owner().as_slice(),
            face_index,
            font.borrow_dependent(),
        );
        let glyph_count = font.borrow_dependent().glyph_count().min(65_536);
        let outline_visible = (0..glyph_count).map(|_| AtomicU8::new(0)).collect();
        self.faces.push(LoadedFont {
            font,
            families: extracted_names,
            vertical_metrics,
            sc_assessment,
            outline_visible,
        });
        Ok(id)
    }

    #[cfg(test)]
    pub(crate) fn face_backing_arc(&self, id: FontId) -> Option<&Arc<Vec<u8>>> {
        self.faces.get(id.0).map(|f| f.font.borrow_owner())
    }

    /// Resolves the concrete `(FontId, GlyphId)` used for `ch` given `primary_id`.
    #[cfg(test)]
    pub(crate) fn resolve_glyph_for_test(&self, primary_id: FontId, ch: char) -> (FontId, GlyphId) {
        self.resolve_glyph(primary_id, ch)
    }

    fn preferred_sc_font_id(&self, primary_id: FontId) -> Option<FontId> {
        let mut best: Option<((u8, usize, bool), FontId)> = None;
        for (idx, face) in self.faces.iter().enumerate() {
            let id = FontId(idx);
            if let Some((tier, ext)) = face.sc_assessment.sc_rank() {
                let is_sys = self.system_fallback == Some(id);
                let key = (tier, ext, is_sys);
                if best.is_none_or(|(best_key, _)| key > best_key) {
                    best = Some((key, id));
                }
            }
        }
        if let Some((_, id)) = best {
            return Some(id);
        }
        self.system_fallback.filter(|&fb| {
            fb != primary_id
                && !matches!(
                    self.faces[fb.0].sc_assessment.region,
                    CjkFontRegion::NonScCjk
                )
        })
    }

    fn resolve_glyph(&self, primary_id: FontId, ch: char) -> (FontId, GlyphId) {
        if self.sc_font_priority
            && is_cjk_sc_priority_char(ch)
            && !self.faces[primary_id.0].sc_assessment.is_acceptable_sc()
            && let Some(sc_id) = self.preferred_sc_font_id(primary_id)
            && let Some(gid) = self.faces[sc_id.0].visible_glyph_id(ch)
        {
            return (sc_id, gid);
        }
        if let Some(primary_gid) = self.faces[primary_id.0].visible_glyph_id(ch) {
            return (primary_id, primary_gid);
        }
        for &fb_id in &self.fallbacks {
            if fb_id == primary_id {
                continue;
            }
            if let Some(gid) = self.faces[fb_id.0].visible_glyph_id(ch) {
                return (fb_id, gid);
            }
        }
        for (idx, face) in self.faces.iter().enumerate() {
            let id = FontId(idx);
            if id == primary_id || self.fallbacks.contains(&id) {
                continue;
            }
            if let Some(gid) = face.visible_glyph_id(ch) {
                return (id, gid);
            }
        }
        let primary_gid = self.faces[primary_id.0].font_ref().glyph_id(ch);
        (primary_id, primary_gid)
    }

    fn missing_whitespace_advance(&self, primary_id: FontId, ch: char, size_px: u32) -> f32 {
        let face = &self.faces[primary_id.0];
        let font = face.font_ref();
        let scaled = font.as_scaled(em_px_scale(
            font,
            size_px,
            face.vertical_metrics.dxlib_em_ratio(),
        ));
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
        let face = &self.faces[font_id.0];
        let font = face.font_ref();
        let scale = em_px_scale(font, size_px, face.vertical_metrics.dxlib_em_ratio());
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

/// Returns `Some(gid)` when `font` maps `ch` to a non-`.notdef` glyph that can actually render.
///
/// Some regional fonts (e.g. Japanese fonts generated from CJK templates) include `cmap` entries
/// for non-JIS kanji pointing to empty zero-outline `glyf` slots (`glyf_bytes == 0`). For visible
/// characters, skipping empty outlines lets glyph resolution fall through to CJK fallback fonts
/// instead of drawing blank gaps.
#[inline]
fn face_visible_glyph_id(font: &impl Font, ch: char) -> Option<GlyphId> {
    let gid = font.glyph_id(ch);
    if gid == GlyphId(0) {
        return None;
    }
    if !is_invisible_format_char(ch) && !ch.is_whitespace() && font.outline(gid).is_none() {
        return None;
    }
    Some(gid)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod slot_fallback_tests;

#[cfg(test)]
mod ttc_sharing_tests;

#[cfg(test)]
mod sc_priority_tests;

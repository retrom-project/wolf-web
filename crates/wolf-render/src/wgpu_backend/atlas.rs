//! Dynamic shelf-packed GPU texture atlas for high-frequency small primitives (`<= 128×128`).
//!
//! Packs eligible small, non-repeating `ClampToEdge` textures (`ImagePath`, `DynamicText`,
//! `Gradient`) into bounded `2048×2048` `Rgba8Unorm` atlas pages (default max `4` pages = `64 MiB`)
//! with a `1px` clamped edge extrusion gutter around every slot so `Linear` sampling and rotation
//! never bleed across neighboring entries.
//!
//! Consecutive quads sampling different textures packed onto the same atlas page with compatible
//! blend/filter/mask/clip state merge into a single instanced GPU draw call via affine UV mapping.
//! Cold pages (`last_used_frame < frame_generation`) are reset or GPU-compacted cleanly at frame
//! boundaries (never mid-frame).

use super::WgpuCompositor;
use super::pipelines::{
    CompositorLayouts, EncodeContext, GpuTextureEntry, GpuTextureTile, create_texture_bind_groups,
};
use super::tiling::TextureTileRect;
use wolf_core::render_scene::{TextureRef, UvRect};

/// Default square dimension in pixels for each atlas page (`2048×2048` = `16 MiB` RGBA8).
pub const DEFAULT_ATLAS_PAGE_SIZE: u32 = 2048;
/// Default maximum number of concurrently allocated atlas pages (`4 × 16 MiB = 64 MiB`).
pub const DEFAULT_MAX_ATLAS_PAGES: usize = 4;
/// Strict maximum texture width and height eligible for dynamic atlas admission (`128×128`).
pub const ATLAS_MAX_TEXTURE_DIM: u32 = 128;
/// Clamped border extrusion gutter in pixels on each side of every packed atlas slot (`1px`).
pub const ATLAS_GUTTER_PX: u32 = 1;

/// Maximum height slack allowed when reusing an existing shelf row so tiny glyphs do not waste
/// tall shelves.
const MAX_SHELF_HEIGHT_SLACK: u32 = 32;

/// Diagnostic telemetry snapshot for [`ShelfTextureAtlas`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TextureAtlasStats {
    pub enabled: bool,
    pub page_size: u32,
    pub max_pages: usize,
    pub allocated_pages: usize,
    pub resident_bytes: usize,
    pub packed_entries: usize,
    pub used_area_px: u64,
    pub total_area_px: u64,
    pub page_resets: u64,
    pub last_compaction_peak_bytes: usize,
    pub last_frame_batches: usize,
    pub last_frame_atlas_batches: usize,
    pub last_frame_atlas_instances: u32,
}

impl TextureAtlasStats {
    /// Fraction of allocated atlas texels currently occupied by live packed slots (`0.0..=1.0`).
    #[inline]
    pub fn utilization(&self) -> f64 {
        if self.total_area_px == 0 {
            0.0
        } else {
            (self.used_area_px as f64 / self.total_area_px as f64).clamp(0.0, 1.0)
        }
    }
}

/// Immutable placement metadata describing one texture packed inside an atlas page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtlasPlacement {
    pub page_index: usize,
    /// Inner content origin X inside the page (offset by `+ATLAS_GUTTER_PX` from padded cell X).
    pub content_x: u32,
    /// Inner content origin Y inside the page (offset by `+ATLAS_GUTTER_PX` from padded cell Y).
    pub content_y: u32,
    pub width: u32,
    pub height: u32,
    pub page_size: u32,
}

impl AtlasPlacement {
    /// Padded cell origin X including the `1px` left clamped gutter.
    #[inline]
    pub const fn padded_x(self) -> u32 {
        self.content_x.saturating_sub(ATLAS_GUTTER_PX)
    }

    /// Padded cell origin Y including the `1px` top clamped gutter.
    #[inline]
    pub const fn padded_y(self) -> u32 {
        self.content_y.saturating_sub(ATLAS_GUTTER_PX)
    }

    /// Padded cell width including left and right `1px` clamped gutters.
    #[inline]
    pub const fn padded_width(self) -> u32 {
        self.width.saturating_add(ATLAS_GUTTER_PX * 2)
    }

    /// Padded cell height including top and bottom `1px` clamped gutters.
    #[inline]
    pub const fn padded_height(self) -> u32 {
        self.height.saturating_add(ATLAS_GUTTER_PX * 2)
    }

    /// Padded cell area in texels including the `1px` clamped gutters on all sides.
    #[inline]
    pub const fn padded_area_px(self) -> u64 {
        (self.padded_width() as u64).saturating_mul(self.padded_height() as u64)
    }

    /// Affine-maps local normalized `uv` (`[0, 1]`) into this slot's atlas page normalized rect.
    #[inline]
    pub fn map_uv(self, uv: UvRect) -> [f32; 4] {
        let inv = 1.0 / f64::from(self.page_size.max(1));
        let cx = f64::from(self.content_x);
        let cy = f64::from(self.content_y);
        let w = f64::from(self.width);
        let h = f64::from(self.height);
        [
            ((cx + f64::from(uv.u_min) * w) * inv) as f32,
            ((cy + f64::from(uv.v_min) * h) * inv) as f32,
            ((cx + f64::from(uv.u_max) * w) * inv) as f32,
            ((cy + f64::from(uv.v_max) * h) * inv) as f32,
        ]
    }
}

/// Returns `true` when `key` and dimensions `[width, height]` satisfy strict atlas admission rules.
///
/// Admits ONLY small (`1..=128` on both axes), reconstructible, non-repeating textures
/// (`ImagePath`, `DynamicText`, `Gradient`). Never admits `SolidWhite`, `Video`, `ScreenCapture`,
/// `MapCapture`, `DynamicRgba`, or oversized textures.
#[inline]
pub const fn texture_is_atlas_eligible(key: &TextureRef, width: u32, height: u32) -> bool {
    if width == 0 || height == 0 || width > ATLAS_MAX_TEXTURE_DIM || height > ATLAS_MAX_TEXTURE_DIM
    {
        return false;
    }
    matches!(
        key,
        TextureRef::ImagePath(_) | TextureRef::DynamicText { .. } | TextureRef::Gradient(_)
    )
}

/// Returns `true` when `uv` stays inside `[0, 1] × [0, 1]` (including mirrored UVs where
/// `u_min > u_max`), guaranteeing exact equivalence with standalone `ClampToEdge` sampling
/// under the `1px` extruded atlas gutter.
#[inline]
pub fn uv_within_unit_bounds(uv: UvRect) -> bool {
    const EPS: f32 = 1e-5;
    uv.u_min >= -EPS
        && uv.u_max >= -EPS
        && uv.u_min <= 1.0 + EPS
        && uv.u_max <= 1.0 + EPS
        && uv.v_min >= -EPS
        && uv.v_max >= -EPS
        && uv.v_min <= 1.0 + EPS
        && uv.v_max <= 1.0 + EPS
}

/// Builds a `(width + 2) × (height + 2)` RGBA8 image with a `1px` clamped border extrusion
/// around all four edges and corners so bilinear filtering at `[0, 1]` boundaries matches
/// standalone `AddressMode::ClampToEdge` with zero neighbor bleeding.
pub(super) fn build_extruded_rgba(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    let w = width.max(1) as usize;
    let h = height.max(1) as usize;
    let pw = w + (ATLAS_GUTTER_PX as usize) * 2;
    let ph = h + (ATLAS_GUTTER_PX as usize) * 2;
    let mut out = vec![0u8; pw.saturating_mul(ph).saturating_mul(4)];
    let src_row_bytes = w.saturating_mul(4);
    let dst_row_bytes = pw.saturating_mul(4);

    let read_px = |sx: usize, sy: usize| -> [u8; 4] {
        let idx = sy.saturating_mul(w).saturating_add(sx).saturating_mul(4);
        if idx + 4 <= rgba.len() {
            [rgba[idx], rgba[idx + 1], rgba[idx + 2], rgba[idx + 3]]
        } else {
            [0, 0, 0, 0]
        }
    };

    for dy in 0..ph {
        let sy = dy.saturating_sub(1).min(h - 1);
        let dst_row_start = dy * dst_row_bytes;

        // Left gutter / corner pixel (clamped to x = 0).
        let left = read_px(0, sy);
        out[dst_row_start..dst_row_start + 4].copy_from_slice(&left);

        // Interior row (exact 1:1 texel copy).
        let src_start = sy * src_row_bytes;
        let dst_interior = dst_row_start + 4;
        if src_start + src_row_bytes <= rgba.len() {
            out[dst_interior..dst_interior + src_row_bytes]
                .copy_from_slice(&rgba[src_start..src_start + src_row_bytes]);
        } else {
            for sx in 0..w {
                let px = read_px(sx, sy);
                let off = dst_interior + sx * 4;
                out[off..off + 4].copy_from_slice(&px);
            }
        }

        // Right gutter / corner pixel (clamped to x = w - 1).
        let right = read_px(w - 1, sy);
        let right_off = dst_row_start + (w + 1) * 4;
        out[right_off..right_off + 4].copy_from_slice(&right);
    }
    out
}

#[derive(Debug, Clone, Copy)]
struct ShelfRow {
    y: u32,
    height: u32,
    cursor_x: u32,
}

#[derive(Debug, Clone)]
pub(super) struct ShelfPacker {
    page_size: u32,
    shelves: Vec<ShelfRow>,
    next_shelf_y: u32,
}

impl ShelfPacker {
    pub(super) fn new(page_size: u32) -> Self {
        Self {
            page_size: page_size.max(1),
            shelves: Vec::new(),
            next_shelf_y: 0,
        }
    }

    pub(super) fn clear(&mut self) {
        self.shelves.clear();
        self.next_shelf_y = 0;
    }

    pub(super) fn is_empty(&self) -> bool {
        self.shelves.is_empty()
    }

    /// Allocates a padded `(width + 2) × (height + 2)` cell and returns its inner content origin
    /// `(content_x, content_y)`.
    pub(super) fn allocate(&mut self, width: u32, height: u32) -> Option<(u32, u32)> {
        let pw = width.saturating_add(ATLAS_GUTTER_PX * 2);
        let ph = height.saturating_add(ATLAS_GUTTER_PX * 2);
        if pw > self.page_size || ph > self.page_size {
            return None;
        }

        // Best-fit existing shelf with tight height slack so small glyphs stay densely packed.
        let best_idx = self
            .shelves
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                s.height >= ph
                    && s.height - ph <= MAX_SHELF_HEIGHT_SLACK
                    && s.cursor_x.saturating_add(pw) <= self.page_size
            })
            .min_by_key(|(_, s)| s.height - ph)
            .map(|(i, _)| i);

        if let Some(idx) = best_idx {
            let shelf = &mut self.shelves[idx];
            let px = shelf.cursor_x;
            let py = shelf.y;
            shelf.cursor_x += pw;
            return Some((px + ATLAS_GUTTER_PX, py + ATLAS_GUTTER_PX));
        }

        // Open a new shelf row if vertical room remains.
        if self.next_shelf_y.saturating_add(ph) <= self.page_size {
            let py = self.next_shelf_y;
            self.shelves.push(ShelfRow {
                y: py,
                height: ph,
                cursor_x: pw,
            });
            self.next_shelf_y += ph;
            return Some((ATLAS_GUTTER_PX, py + ATLAS_GUTTER_PX));
        }

        // Fallback: relax height slack across existing shelves before giving up on this page.
        let fallback_idx = self
            .shelves
            .iter()
            .enumerate()
            .filter(|(_, s)| s.height >= ph && s.cursor_x.saturating_add(pw) <= self.page_size)
            .min_by_key(|(_, s)| s.height - ph)
            .map(|(i, _)| i)?;
        let shelf = &mut self.shelves[fallback_idx];
        let px = shelf.cursor_x;
        let py = shelf.y;
        shelf.cursor_x += pw;
        Some((px + ATLAS_GUTTER_PX, py + ATLAS_GUTTER_PX))
    }
}

pub(super) struct AtlasPage {
    pub(super) size: u32,
    pub(super) texture: wgpu::Texture,
    pub(super) _view: wgpu::TextureView,
    pub(super) bind_group: wgpu::BindGroup,
    pub(super) linear_bind_group: wgpu::BindGroup,
    pub(super) packer: ShelfPacker,
    pub(super) live_slots: usize,
    pub(super) allocated_slots: usize,
    pub(super) used_area_px: u64,
}

impl AtlasPage {
    pub(super) fn new(device: &wgpu::Device, layouts: &CompositorLayouts, size: u32) -> Self {
        let size = size.max(1);
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("wolf dynamic texture atlas page"),
            size: wgpu::Extent3d {
                width: size,
                height: size,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let (bind_group, linear_bind_group) = create_texture_bind_groups(
            device,
            layouts,
            &view,
            "wolf atlas page nearest bind group",
            "wolf atlas page linear bind group",
        );
        Self {
            size,
            texture,
            _view: view,
            bind_group,
            linear_bind_group,
            packer: ShelfPacker::new(size),
            live_slots: 0,
            allocated_slots: 0,
            used_area_px: 0,
        }
    }

    #[inline]
    pub(super) fn byte_size(&self) -> usize {
        (self.size as usize)
            .saturating_mul(self.size as usize)
            .saturating_mul(4)
    }

    #[inline]
    pub(super) const fn total_area_px(&self) -> u64 {
        (self.size as u64).saturating_mul(self.size as u64)
    }

    #[inline]
    pub(super) const fn has_dead_slots(&self) -> bool {
        self.allocated_slots > self.live_slots
    }
}

/// Manages bounded `2048×2048` shelf-packed GPU atlas pages with frame-boundary cold reclamation.
pub(super) struct ShelfTextureAtlas {
    enabled: bool,
    page_size: u32,
    max_pages: usize,
    pages: Vec<Option<AtlasPage>>,
    needs_compaction: bool,
    page_resets: u64,
    last_compaction_peak_bytes: usize,
    last_frame_batches: usize,
    last_frame_atlas_batches: usize,
    last_frame_atlas_instances: u32,
}

impl Default for ShelfTextureAtlas {
    fn default() -> Self {
        Self::new(DEFAULT_ATLAS_PAGE_SIZE, DEFAULT_MAX_ATLAS_PAGES)
    }
}

impl ShelfTextureAtlas {
    pub(super) fn new(page_size: u32, max_pages: usize) -> Self {
        Self {
            enabled: true,
            page_size: page_size.max(ATLAS_MAX_TEXTURE_DIM + ATLAS_GUTTER_PX * 2),
            max_pages,
            pages: Vec::new(),
            needs_compaction: false,
            page_resets: 0,
            last_compaction_peak_bytes: 0,
            last_frame_batches: 0,
            last_frame_atlas_batches: 0,
            last_frame_atlas_instances: 0,
        }
    }

    #[inline]
    pub(super) const fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub(super) fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub(super) fn set_max_pages(&mut self, max_pages: usize) {
        self.max_pages = max_pages;
    }

    #[inline]
    pub(super) fn effective_page_size(&self, device_max_dim: u32) -> u32 {
        let min_page = ATLAS_MAX_TEXTURE_DIM + ATLAS_GUTTER_PX * 2;
        self.page_size.min(device_max_dim.max(min_page))
    }

    #[inline]
    pub(super) fn effective_max_pages(
        &self,
        max_texture_cache_bytes: usize,
        page_bytes: usize,
    ) -> usize {
        if !self.enabled || page_bytes == 0 || self.max_pages == 0 {
            return 0;
        }
        self.max_pages.min(max_texture_cache_bytes / page_bytes)
    }

    #[inline]
    pub(super) fn allocated_pages(&self) -> usize {
        self.pages.iter().filter(|p| p.is_some()).count()
    }

    #[inline]
    pub(super) fn resident_bytes(&self) -> usize {
        self.pages
            .iter()
            .filter_map(|p| p.as_ref())
            .fold(0usize, |acc, p| acc.saturating_add(p.byte_size()))
    }

    #[inline]
    pub(super) fn packed_entries(&self) -> usize {
        self.pages
            .iter()
            .filter_map(|p| p.as_ref())
            .fold(0usize, |acc, p| acc.saturating_add(p.live_slots))
    }

    #[inline]
    pub(super) fn page(&self, index: usize) -> Option<&AtlasPage> {
        self.pages.get(index).and_then(|p| p.as_ref())
    }

    #[inline]
    pub(super) fn page_mut(&mut self, index: usize) -> Option<&mut AtlasPage> {
        self.pages.get_mut(index).and_then(|p| p.as_mut())
    }

    #[inline]
    pub(super) fn page_slots_len(&self) -> usize {
        self.pages.len()
    }

    #[inline]
    pub(super) const fn needs_compaction(&self) -> bool {
        self.needs_compaction
    }

    #[inline]
    pub(super) fn clear_needs_compaction(&mut self) {
        self.needs_compaction = false;
    }

    pub(super) fn mark_slot_freed(&mut self, placement: AtlasPlacement) {
        if let Some(page) = self.page_mut(placement.page_index) {
            page.live_slots = page.live_slots.saturating_sub(1);
            page.used_area_px = page.used_area_px.saturating_sub(placement.padded_area_px());
        }
    }

    pub(super) fn reset_page_in_place(&mut self, page_index: usize) {
        if let Some(page) = self.page_mut(page_index) {
            page.packer.clear();
            page.live_slots = 0;
            page.allocated_slots = 0;
            page.used_area_px = 0;
            self.page_resets = self.page_resets.saturating_add(1);
        }
    }

    pub(super) fn drop_page(&mut self, page_index: usize) {
        if let Some(slot) = self.pages.get_mut(page_index)
            && slot.take().is_some()
        {
            self.page_resets = self.page_resets.saturating_add(1);
        }
    }

    pub(super) fn clear_all_pages(&mut self) {
        let mut dropped = 0u64;
        for slot in &mut self.pages {
            if slot.take().is_some() {
                dropped = dropped.saturating_add(1);
            }
        }
        self.pages.clear();
        self.needs_compaction = false;
        self.page_resets = self.page_resets.saturating_add(dropped);
    }

    pub(super) fn replace_page(&mut self, page_index: usize, new_page: AtlasPage) {
        if let Some(slot) = self.pages.get_mut(page_index) {
            *slot = Some(new_page);
            self.page_resets = self.page_resets.saturating_add(1);
        }
    }

    pub(super) fn begin_frame_batch_metrics(&mut self) {
        self.last_frame_batches = 0;
        self.last_frame_atlas_batches = 0;
        self.last_frame_atlas_instances = 0;
    }

    pub(super) fn record_batch_metrics(
        &mut self,
        total: usize,
        atlas_batches: usize,
        atlas_instances: u32,
    ) {
        self.last_frame_batches = self.last_frame_batches.saturating_add(total);
        self.last_frame_atlas_batches = self.last_frame_atlas_batches.saturating_add(atlas_batches);
        self.last_frame_atlas_instances = self
            .last_frame_atlas_instances
            .saturating_add(atlas_instances);
    }

    pub(super) fn record_compaction_peak_bytes(&mut self, peak_bytes: usize) {
        self.last_compaction_peak_bytes = peak_bytes;
    }

    pub(super) fn stats(&self) -> TextureAtlasStats {
        let mut used_area_px = 0u64;
        let mut total_area_px = 0u64;
        for page in self.pages.iter().flatten() {
            used_area_px = used_area_px.saturating_add(page.used_area_px);
            total_area_px = total_area_px.saturating_add(page.total_area_px());
        }
        TextureAtlasStats {
            enabled: self.enabled,
            page_size: self.page_size,
            max_pages: self.max_pages,
            allocated_pages: self.allocated_pages(),
            resident_bytes: self.resident_bytes(),
            packed_entries: self.packed_entries(),
            used_area_px,
            total_area_px,
            page_resets: self.page_resets,
            last_compaction_peak_bytes: self.last_compaction_peak_bytes,
            last_frame_batches: self.last_frame_batches,
            last_frame_atlas_batches: self.last_frame_atlas_batches,
            last_frame_atlas_instances: self.last_frame_atlas_instances,
        }
    }

    /// Attempts to pack and upload an eligible small texture (`<= 128×128`) into an atlas page
    /// with a `1px` clamped gutter. Invokes `on_before_new_page(page_bytes)` immediately before
    /// allocating a fresh GPU page so callers can pre-evict cold standalone headroom. Returns
    /// `None` (and marks `needs_compaction` when full) if disabled, budget-constrained, or all
    /// `max_pages` pages are full so callers fall back cleanly to standalone upload mid-frame.
    pub(super) fn try_pack_and_upload(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        layouts: &CompositorLayouts,
        max_texture_cache_bytes: usize,
        dims: [u32; 2],
        rgba: &[u8],
        mut on_before_new_page: impl FnMut(usize),
    ) -> Option<AtlasPlacement> {
        let [width, height] = dims;
        if !self.enabled {
            return None;
        }
        let max_dim = device.limits().max_texture_dimension_2d.max(1);
        let page_size = self.effective_page_size(max_dim);
        let page_bytes = (page_size as usize)
            .saturating_mul(page_size as usize)
            .saturating_mul(4);
        let max_allowed_pages = self.effective_max_pages(max_texture_cache_bytes, page_bytes);
        if max_allowed_pages == 0 {
            return None;
        }

        // 1. Try existing allocated pages in order.
        let mut chosen: Option<(usize, u32, u32)> = None;
        for (idx, slot) in self.pages.iter_mut().enumerate() {
            if let Some(page) = slot.as_mut()
                && let Some((cx, cy)) = page.packer.allocate(width, height)
            {
                chosen = Some((idx, cx, cy));
                break;
            }
        }

        // 2. Lazily allocate a new page when below `max_allowed_pages`, pre-evicting cold
        //    standalone textures first so peak VRAM avoids a transient `+page_bytes` spike.
        if chosen.is_none() && self.allocated_pages() < max_allowed_pages {
            on_before_new_page(page_bytes);
            let mut new_page = AtlasPage::new(device, layouts, page_size);
            if let Some((cx, cy)) = new_page.packer.allocate(width, height) {
                let page_idx = if let Some(free_idx) = self.pages.iter().position(Option::is_none) {
                    self.pages[free_idx] = Some(new_page);
                    free_idx
                } else {
                    self.pages.push(Some(new_page));
                    self.pages.len() - 1
                };
                chosen = Some((page_idx, cx, cy));
            }
        }

        let Some((page_index, content_x, content_y)) = chosen else {
            self.needs_compaction = true;
            return None;
        };

        let placement = AtlasPlacement {
            page_index,
            content_x,
            content_y,
            width,
            height,
            page_size,
        };
        let extruded = build_extruded_rgba(rgba, width, height);
        let pw = placement.padded_width();
        let ph = placement.padded_height();
        if let Some(page) = self.page_mut(page_index) {
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &page.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: placement.padded_x(),
                        y: placement.padded_y(),
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                &extruded,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(pw * 4),
                    rows_per_image: Some(ph),
                },
                wgpu::Extent3d {
                    width: pw,
                    height: ph,
                    depth_or_array_layers: 1,
                },
            );
            page.live_slots = page.live_slots.saturating_add(1);
            page.allocated_slots = page.allocated_slots.saturating_add(1);
            page.used_area_px = page.used_area_px.saturating_add(placement.padded_area_px());
        }
        Some(placement)
    }
}

impl WgpuCompositor {
    fn evict_atlas_keys(&mut self, keys: &[TextureRef]) {
        if keys.is_empty() {
            return;
        }
        self.textures.evict_keys(keys);
        for key in keys {
            self.baked_filters.invalidate_texture(key);
        }
    }

    /// Promotes an atlas-backed texture to a standalone GPU texture via zero-readback GPU copy.
    ///
    /// Used when a small texture is bound as a full-screen `TransitionKind::Mask` or sampled with
    /// out-of-unit UVs relying on hardware `ClampToEdge` beyond `[0, 1]`.
    pub(super) fn promote_atlas_texture_to_standalone(
        &mut self,
        ctx: &mut EncodeContext<'_>,
        key: &TextureRef,
    ) {
        let Some((placement, width, height, revision)) = self
            .textures
            .get(key)
            .and_then(|e| e.atlas.map(|p| (p, e.width, e.height, e.revision)))
        else {
            return;
        };
        let Some(page) = self.atlas.page(placement.page_index) else {
            return;
        };
        let w = placement.width.max(1);
        let h = placement.height.max(1);
        let texture = ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("wolf atlas promoted standalone texture"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        ctx.encoder.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &page.texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: placement.content_x,
                    y: placement.content_y,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let (bind_group, linear_bind_group) = create_texture_bind_groups(
            ctx.device,
            &self.layouts,
            &view,
            "wolf promoted texture bind group",
            "wolf promoted texture linear bind group",
        );
        let rect = TextureTileRect {
            x: 0,
            y: 0,
            width: w,
            height: h,
        };
        let byte_size = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        let pin_frame = self.frame_generation;
        self.atlas.mark_slot_freed(placement);
        self.textures.insert(
            key.clone(),
            GpuTextureEntry {
                width,
                height,
                byte_size,
                revision,
                tile_rects: vec![rect],
                tiles: vec![GpuTextureTile {
                    rect,
                    _texture: texture,
                    view,
                    bind_group,
                    linear_bind_group,
                }],
                atlas: None,
            },
            byte_size,
            pin_frame,
        );
    }

    /// Reclaims completely cold atlas pages (`active_count == 0`) without requiring a command
    /// encoder — resetting shelves in place when under budget or dropping pages to reclaim VRAM.
    pub(super) fn reclaim_cold_atlas_pages_without_encoder(&mut self, min_pinned_frame: u64) {
        let page_count = self.atlas.page_slots_len();
        for p in 0..page_count {
            let Some((page_bytes, packer_non_empty, live_slots)) = self
                .atlas
                .page(p)
                .map(|page| (page.byte_size(), !page.packer.is_empty(), page.live_slots))
            else {
                continue;
            };

            let mut active_count = 0usize;
            let mut cold_keys = Vec::new();
            for (key, entry, last_used_frame) in self.textures.iter_with_frame() {
                if entry.atlas.is_some_and(|pl| pl.page_index == p) {
                    if last_used_frame < min_pinned_frame {
                        cold_keys.push(key.clone());
                    } else {
                        active_count += 1;
                    }
                }
            }
            if active_count > 0 {
                continue;
            }

            let over_budget = self.textures.total_resident_bytes() > self.textures.max_bytes();
            let max_allowed = self
                .atlas
                .effective_max_pages(self.textures.max_bytes(), page_bytes);
            let over_page_cap = self.atlas.allocated_pages() > max_allowed;
            let at_page_cap = self.atlas.allocated_pages() >= max_allowed;

            if over_budget || over_page_cap {
                self.evict_atlas_keys(&cold_keys);
                self.atlas.drop_page(p);
                self.textures
                    .set_external_bytes(self.atlas.resident_bytes());
            } else if (!cold_keys.is_empty() && (self.atlas.needs_compaction() || at_page_cap))
                || (packer_non_empty && live_slots == 0)
            {
                self.evict_atlas_keys(&cold_keys);
                self.atlas.reset_page_in_place(p);
            }
        }
    }

    /// Frame-boundary atlas reclamation: resets/drops 100%-cold pages first, then GPU-compacts
    /// mixed cold+active pages via `copy_texture_to_texture` when the atlas hit its page cap.
    pub(super) fn reclaim_cold_atlas_pages(
        &mut self,
        ctx: &mut EncodeContext<'_>,
        min_pinned_frame: u64,
    ) {
        self.reclaim_cold_atlas_pages_without_encoder(min_pinned_frame);
        if self.atlas.needs_compaction() {
            let page_count = self.atlas.page_slots_len();
            for p in 0..page_count {
                self.compact_atlas_page(ctx, p, min_pinned_frame);
            }
            self.atlas.clear_needs_compaction();
        }
        self.textures
            .set_external_bytes(self.atlas.resident_bytes());
    }

    fn compact_atlas_page(
        &mut self,
        ctx: &mut EncodeContext<'_>,
        page_index: usize,
        min_pinned_frame: u64,
    ) {
        let Some((page_size, has_dead_slots)) = self
            .atlas
            .page(page_index)
            .map(|page| (page.size, page.has_dead_slots()))
        else {
            return;
        };

        let mut cold_keys = Vec::new();
        let mut active_entries: Vec<(TextureRef, AtlasPlacement)> = Vec::new();
        for (key, entry, last_used_frame) in self.textures.iter_with_frame() {
            if let Some(pl) = entry.atlas
                && pl.page_index == page_index
            {
                if last_used_frame < min_pinned_frame {
                    cold_keys.push(key.clone());
                } else {
                    active_entries.push((key.clone(), pl));
                }
            }
        }
        if cold_keys.is_empty() && !has_dead_slots {
            return;
        }
        if active_entries.is_empty() {
            self.evict_atlas_keys(&cold_keys);
            self.atlas.reset_page_in_place(page_index);
            return;
        }

        // Sort active slots tallest-first (Shelf FFDH) and dry-run pack on CPU BEFORE allocating
        // the temporary `16 MiB` destination GPU page.
        active_entries.sort_by(|a, b| {
            b.1.height
                .cmp(&a.1.height)
                .then_with(|| b.1.width.cmp(&a.1.width))
        });

        let mut planned_packer = ShelfPacker::new(page_size);
        let mut repacked: Vec<(TextureRef, AtlasPlacement, AtlasPlacement)> =
            Vec::with_capacity(active_entries.len());
        for (key, old_pl) in active_entries {
            let Some((new_cx, new_cy)) = planned_packer.allocate(old_pl.width, old_pl.height)
            else {
                return;
            };
            let new_pl = AtlasPlacement {
                page_index,
                content_x: new_cx,
                content_y: new_cy,
                width: old_pl.width,
                height: old_pl.height,
                page_size,
            };
            repacked.push((key, old_pl, new_pl));
        }

        // Proactively evict cold standalone textures (`last_used_frame < min_pinned_frame`) to
        // free `page_bytes` (`16 MiB`) of headroom BEFORE allocating the temporary compaction page
        // so peak VRAM avoids a transient `+16 MiB` overshoot spike on constrained mobile budgets.
        let page_bytes = (page_size as usize)
            .saturating_mul(page_size as usize)
            .saturating_mul(4);
        let target_before_alloc = self.textures.max_bytes().saturating_sub(page_bytes);
        if self.textures.total_resident_bytes() > target_before_alloc {
            let evicted = self
                .textures
                .evict_cold_below_target(min_pinned_frame, target_before_alloc);
            for key in evicted {
                self.baked_filters.invalidate_texture(&key);
            }
        }
        let peak_bytes = self
            .textures
            .total_resident_bytes()
            .saturating_add(page_bytes);
        self.atlas.record_compaction_peak_bytes(peak_bytes);

        let mut new_page = AtlasPage::new(ctx.device, &self.layouts, page_size);
        new_page.packer = planned_packer;

        let Some(old_page) = self.atlas.page(page_index) else {
            return;
        };
        for (_, old_pl, new_pl) in &repacked {
            ctx.encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &old_page.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: old_pl.padded_x(),
                        y: old_pl.padded_y(),
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyTextureInfo {
                    texture: &new_page.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: new_pl.padded_x(),
                        y: new_pl.padded_y(),
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width: old_pl.padded_width(),
                    height: old_pl.padded_height(),
                    depth_or_array_layers: 1,
                },
            );
        }

        new_page.live_slots = repacked.len();
        new_page.allocated_slots = repacked.len();
        new_page.used_area_px = repacked.iter().fold(0u64, |acc, (_, _, pl)| {
            acc.saturating_add(pl.padded_area_px())
        });
        self.evict_atlas_keys(&cold_keys);
        self.atlas.replace_page(page_index, new_page);
        for (key, _, new_pl) in repacked {
            if let Some(entry) = self.textures.get_mut(&key) {
                entry.atlas = Some(new_pl);
            }
        }
    }
}

//! GPU 2D instanced compositor built on `wgpu` (WebGPU / WebGL2 on `wasm32`, Vulkan / DX12 / Metal on native).
//!
//! Consumes pure-data [`RenderScene`] draw lists from `wolf-core` and executes:
//! - Instanced arbitrary 4-corner / rotated / mirrored quads (`quad.wgsl`)
//! - Exact `Normal` / `Add` / `Sub` / alpha-aware `Multiply` hardware blend states
//! - Two-pass DxLib negative + positive RGB tinting preserving painter's order
//! - Screen mask clipping (`R8Unorm` / `Rgba8Unorm` mask texture)
//! - Post-processing passes (`post.wgsl`): screen tone between map & UI pictures, screen flash,
//!   scene zoom + screen shake, fade transitions, and IDA-verified `tr_ink` mask transitions
//!   (`saturate((mask + offset) * 4)`).

use crate::RenderError;
use crate::filter::gaussian_weights;
use crate::software::SoftwareTexture;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::num::NonZeroU64;
use wgpu::util::DeviceExt;
use wolf_core::render_scene::{
    BlendMode, ConversionFilterOp, DrawQuad, DynamicRgbaImage, GradientSpec, PictureFilter,
    QuadFilter, QuadGeometry, RenderScene, ScreenMaskOp, TextureRef, TransitionKind, UvRect,
};

/// WGSL source for the instanced 2D quad compositor.
pub const QUAD_WGSL: &str = include_str!("quad.wgsl");

/// WGSL source for full-screen tone/flash/zoom/transition post-processing.
pub const POST_WGSL: &str = include_str!("post.wgsl");

/// Per-scene uniform buffer uploaded to `@group(0) @binding(0)` in `quad.wgsl`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct SceneUniforms {
    pub viewport: [f32; 2],
    pub camera: [f32; 2],
    pub shake: [f32; 2],
    pub flags: u32,
    pub _pad: u32,
}

/// Per-quad instance buffer element matching `QuadInstance` in `quad.wgsl` (80 bytes).
///
/// Per-picture conversion filters (`290[pic]` `0x150..0x180`, `0x1A0`) are pre-baked into
/// cached GPU textures by [`WgpuCompositor`], keeping quad instances compact and allowing
/// filtered unmasked `Normal` quads to execute on `fs_normal_fast` (1 texture fetch/pixel).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct QuadInstance {
    pub c0: [f32; 2],
    pub c1: [f32; 2],
    pub c2: [f32; 2],
    pub c3: [f32; 2],
    pub uv_rect: [f32; 4],
    pub neg_tint_opacity: [f32; 4],
    pub pos_tint_mask: [f32; 4],
}

impl QuadInstance {
    /// Converts a [`DrawQuad`] into GPU instance vertex data.
    pub fn from_draw_quad(quad: &DrawQuad) -> Self {
        Self::from_draw_quad_geometry(quad, quad.geometry)
    }

    /// Converts a [`DrawQuad`] with an already-transformed [`QuadGeometry`] into GPU instance data.
    pub fn from_draw_quad_geometry(quad: &DrawQuad, geometry: QuadGeometry) -> Self {
        let corners = geometry.to_corners(quad.rotation);
        let neg = quad.negative_tint_factors();
        let pos = quad.positive_tint_factors();
        Self {
            c0: corners[0],
            c1: corners[1],
            c2: corners[2],
            c3: corners[3],
            uv_rect: quad.uv.as_array(),
            neg_tint_opacity: [neg[0], neg[1], neg[2], f32::from(quad.opacity) / 255.0],
            pos_tint_mask: [pos[0], pos[1], pos[2], if quad.masked { 1.0 } else { 0.0 }],
        }
    }
}

/// Packs IDA-verified GamePro `8F6B20` normalized Gaussian weights (`0..16`) into four `vec4<f32>` chunks.
fn pack_gaussian_weights(radius: u8) -> (usize, [[f32; 4]; 4]) {
    let (count, w) = gaussian_weights(radius);
    let packed = [
        [w[0], w[1], w[2], w[3]],
        [w[4], w[5], w[6], w[7]],
        [w[8], w[9], w[10], w[11]],
        [w[12], w[13], w[14], w[15]],
    ];
    (count, packed)
}

/// Full-screen post-processing & GPU filter baking uniform buffer matching `PostUniforms` in `post.wgsl` (144 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct PostUniforms {
    pub tone_rgb: [f32; 4],
    pub flash_rgba: [f32; 4],
    /// Transition: `[opacity, tr_ink_offset, black_backdrop, 0.0]`
    /// Separable 1D blur: `[tap_count, texel_scale, axis_x, axis_y]`
    pub params: [f32; 4],
    /// For `fs_filter_color` Level mode (`hsb[3] == 4.0`): normalized `[min, max, after_min, after_max]`.
    pub zoom_shake: [f32; 4],
    /// `[hue_deg, sat_delta, light_delta, mode]` (`0=off, 1=rel HSB, 2=abs HSB, 3=invert, 4=level`).
    pub hsb: [f32; 4],
    /// Precomputed GamePro `8F6B20` normalized Gaussian weights (`0..16`).
    pub blur_weights: [[f32; 4]; 4],
}

impl PostUniforms {
    /// Zeroed identity uniforms.
    pub const ZERO: Self = Self {
        tone_rgb: [0.0; 4],
        flash_rgba: [0.0; 4],
        params: [0.0; 4],
        zoom_shake: [0.0; 4],
        hsb: [0.0; 4],
        blur_weights: [[0.0; 4]; 4],
    };

    /// Uniforms for a 1-tap `fs_filter_color` HSB pass (`hue_lock == false`: relative, `true`: colorize).
    pub fn filter_hsb(hsb: [f32; 3], hue_lock: bool) -> Self {
        Self {
            hsb: [hsb[0], hsb[1], hsb[2], if hue_lock { 2.0 } else { 1.0 }],
            ..Self::ZERO
        }
    }

    /// Uniforms for a 1-tap `fs_filter_color` Color Invert (`0x180`) pass.
    pub const fn filter_invert() -> Self {
        Self {
            hsb: [0.0, 0.0, 0.0, 3.0],
            ..Self::ZERO
        }
    }

    /// Uniforms for a 1-tap `fs_filter_color` Level Correction (`0x1A0`) pass.
    pub fn filter_level(level: [u8; 4]) -> Self {
        Self {
            zoom_shake: [
                f32::from(level[0]) / 255.0,
                f32::from(level[1]) / 255.0,
                f32::from(level[2]) / 255.0,
                f32::from(level[3]) / 255.0,
            ],
            hsb: [0.0, 0.0, 0.0, 4.0],
            ..Self::ZERO
        }
    }

    /// Uniforms for a separable 1D Gaussian blur pass (`axis = [1.0, 0.0]` for H, `[0.0, 1.0]` for V).
    pub fn blur_1d(radius: u8, texel_scale: u32, axis: [f32; 2]) -> Self {
        Self::blur_1d_with_hsb(radius, texel_scale, axis, [0.0; 3], 0.0)
    }

    /// Uniforms for a separable 1D Gaussian blur pass combined with an optional trailing HSB transform.
    pub fn blur_1d_with_hsb(
        radius: u8,
        texel_scale: u32,
        axis: [f32; 2],
        hsb: [f32; 3],
        hsb_mode: f32,
    ) -> Self {
        let (tap_count, blur_weights) = if radius > 0 {
            pack_gaussian_weights(radius)
        } else {
            (0, [[0.0; 4]; 4])
        };
        Self {
            params: [
                tap_count as f32,
                texel_scale.clamp(1, 4) as f32,
                axis[0],
                axis[1],
            ],
            hsb: [hsb[0], hsb[1], hsb[2], hsb_mode],
            blur_weights,
            ..Self::ZERO
        }
    }
}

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

/// Pipeline selector for a batched draw call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuadPipelineKind {
    Normal,
    Add,
    Sub,
    Multiply,
    PositiveTint,
}

impl From<BlendMode> for QuadPipelineKind {
    fn from(mode: BlendMode) -> Self {
        match mode {
            BlendMode::Normal => Self::Normal,
            BlendMode::Add => Self::Add,
            BlendMode::Sub => Self::Sub,
            BlendMode::Multiply => Self::Multiply,
        }
    }
}

/// Pixel-space sub-rectangle of one GPU texture tile backing a logical texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureTileRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Computes the grid of GPU texture tiles needed to store a `width × height` image under a
/// `max_dim` (`device.limits().max_texture_dimension_2d`) per-axis texture limit.
///
/// Images within `max_dim × max_dim` produce a single tile `[0, 0, width, height]` with zero
/// tiling overhead. Oversized strips (e.g., `320×14640` tilesets or `12800×960` spritesheets)
/// split into non-overlapping tiles covering the full logical image at 1:1 texel fidelity.
pub fn compute_texture_tiles(width: u32, height: u32, max_dim: u32) -> Vec<TextureTileRect> {
    let w = width.max(1);
    let h = height.max(1);
    let limit = max_dim.max(1);
    let cols = w.div_ceil(limit);
    let rows = h.div_ceil(limit);
    let mut tiles = Vec::with_capacity((cols as usize).saturating_mul(rows as usize));
    for ty in 0..rows {
        let y = ty * limit;
        let th = (h - y).min(limit);
        for tx in 0..cols {
            let x = tx * limit;
            let tw = (w - x).min(limit);
            tiles.push(TextureTileRect {
                x,
                y,
                width: tw,
                height: th,
            });
        }
    }
    tiles
}

fn extract_tile_rgba(rgba: &[u8], full_w: u32, tile: TextureTileRect) -> Vec<u8> {
    let tw = tile.width as usize;
    let th = tile.height as usize;
    let mut out = vec![0u8; tw.saturating_mul(th).saturating_mul(4)];
    let src_stride = (full_w as usize).saturating_mul(4);
    let row_bytes = tw.saturating_mul(4);
    let x_off = (tile.x as usize).saturating_mul(4);
    for row in 0..th {
        let src_start = (tile.y as usize + row)
            .saturating_mul(src_stride)
            .saturating_add(x_off);
        let src_end = src_start.saturating_add(row_bytes);
        if src_end <= rgba.len() {
            let dst_start = row * row_bytes;
            out[dst_start..dst_start + row_bytes].copy_from_slice(&rgba[src_start..src_end]);
        }
    }
    out
}

fn clip_axis_to_tile(
    p0: f64,
    p1: f64,
    tile_start: f64,
    tile_end: f64,
    logical_dim: f64,
) -> Option<(f64, f64, f32, f32)> {
    let tile_span = tile_end - tile_start;
    if tile_span <= 0.0 {
        return None;
    }
    let delta = p1 - p0;
    if delta.abs() <= 1e-9 {
        // Point-sample UV: match the single tile owning `p0` clamped to `[0, logical_dim]`.
        let clamped = p0.clamp(0.0, logical_dim);
        let is_last = tile_end >= logical_dim;
        if clamped >= tile_start && (clamped < tile_end || (is_last && clamped <= tile_end)) {
            let u = ((p0 - tile_start) / tile_span) as f32;
            return Some((0.0, 1.0, u, u));
        }
        return None;
    }
    // Extend outer edges on boundary tiles so out-of-range UVs preserve ClampToEdge semantics
    // without clipping destination quad geometry.
    let p_min = p0.min(p1);
    let p_max = p0.max(p1);
    let edge_min = if tile_start <= 0.0 {
        p_min.min(0.0)
    } else {
        tile_start
    };
    let edge_max = if tile_end >= logical_dim {
        p_max.max(logical_dim)
    } else {
        tile_end
    };
    let lo = p_min.max(edge_min);
    let hi = p_max.min(edge_max);
    if hi <= lo + 1e-6 {
        return None;
    }
    if delta > 0.0 {
        let s0 = ((lo - p0) / delta).clamp(0.0, 1.0);
        let s1 = ((hi - p0) / delta).clamp(0.0, 1.0);
        let u0 = ((lo - tile_start) / tile_span) as f32;
        let u1 = ((hi - tile_start) / tile_span) as f32;
        Some((s0, s1, u0, u1))
    } else {
        let span = -delta;
        let s0 = ((p0 - hi) / span).clamp(0.0, 1.0);
        let s1 = ((p0 - lo) / span).clamp(0.0, 1.0);
        let u0 = ((hi - tile_start) / tile_span) as f32;
        let u1 = ((lo - tile_start) / tile_span) as f32;
        Some((s0, s1, u0, u1))
    }
}

fn bilerp_quad(corners: [[f32; 2]; 4], s: f64, t: f64) -> [f32; 2] {
    let top_x =
        f64::from(corners[0][0]) + (f64::from(corners[1][0]) - f64::from(corners[0][0])) * s;
    let top_y =
        f64::from(corners[0][1]) + (f64::from(corners[1][1]) - f64::from(corners[0][1])) * s;
    let bot_x =
        f64::from(corners[3][0]) + (f64::from(corners[2][0]) - f64::from(corners[3][0])) * s;
    let bot_y =
        f64::from(corners[3][1]) + (f64::from(corners[2][1]) - f64::from(corners[3][1])) * s;
    [
        (top_x + (bot_x - top_x) * t) as f32,
        (top_y + (bot_y - top_y) * t) as f32,
    ]
}

/// Splits a quad (`corners = [TL, TR, BR, BL]`, `uv` in logical normalized space) across all
/// intersecting GPU tiles of a virtual tiled texture, remapping each piece to tile-local UVs
/// and bilinearly interpolated destination corners.
pub fn split_quad_across_tiles(
    corners: [[f32; 2]; 4],
    uv: UvRect,
    logical_dims: [u32; 2],
    tiles: &[TextureTileRect],
) -> Vec<(usize, [[f32; 2]; 4], UvRect)> {
    if tiles.len() <= 1 {
        return vec![(0, corners, uv)];
    }
    let lw = f64::from(logical_dims[0].max(1));
    let lh = f64::from(logical_dims[1].max(1));
    let pu0 = f64::from(uv.u_min) * lw;
    let pu1 = f64::from(uv.u_max) * lw;
    let pv0 = f64::from(uv.v_min) * lh;
    let pv1 = f64::from(uv.v_max) * lh;

    let mut out = Vec::new();
    for (tile_idx, tile) in tiles.iter().enumerate() {
        let tx0 = f64::from(tile.x);
        let tx1 = f64::from(tile.x + tile.width);
        let ty0 = f64::from(tile.y);
        let ty1 = f64::from(tile.y + tile.height);
        let Some((s0, s1, lu0, lu1)) = clip_axis_to_tile(pu0, pu1, tx0, tx1, lw) else {
            continue;
        };
        let Some((t0, t1, lv0, lv1)) = clip_axis_to_tile(pv0, pv1, ty0, ty1, lh) else {
            continue;
        };
        let sub_corners = [
            bilerp_quad(corners, s0, t0),
            bilerp_quad(corners, s1, t0),
            bilerp_quad(corners, s1, t1),
            bilerp_quad(corners, s0, t1),
        ];
        out.push((
            tile_idx,
            sub_corners,
            UvRect {
                u_min: lu0,
                v_min: lv0,
                u_max: lu1,
                v_max: lv1,
            },
        ));
    }
    out
}

/// Single planned instanced GPU draw batch preserving strict painter's order.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedBatch {
    pub texture: TextureRef,
    /// When `Some`, this batch samples its GPU-baked filtered texture from [`BakedFilterCache`]
    /// instead of the raw source texture.
    pub baked_key: Option<BakedFilterKey>,
    /// Tile index inside [`GpuTextureEntry::tiles`] (`0` for all non-tiled textures).
    pub tile_index: usize,
    pub pipeline: QuadPipelineKind,
    pub instance_start: u32,
    pub instance_count: u32,
    /// `true` when sampling a strictly downscaled full-UV high-res picture with bilinear filtering
    /// (keeping pixel-art tiles, sprites, 9-slice/atlas sub-rects, and 1:1 / upscaled art crisp `Nearest`).
    pub linear_filter: bool,
    /// `true` when this `Normal` batch has no screen-masking so it can execute on the lightweight
    /// `fs_normal_fast` pipeline (1 texture fetch, no `discard`, no `mask_tex` fetch — including
    /// pre-baked filtered pictures!).
    pub fast_shader: bool,
}

/// Flattens an ordered slice of [`DrawQuad`]s into GPU [`QuadInstance`]s and [`PlannedBatch`]es.
///
/// Consecutive quads without positive RGB tint sharing `(texture, baked_key, blend)` are merged
/// into a single instanced draw call. Any quad with positive RGB tint emits its Pass-1 draw
/// followed immediately by its Pass-2 additive tint draw so overlapping sprites obey exact DxLib order.
pub fn plan_draw_batches(quads: &[DrawQuad]) -> (Vec<QuadInstance>, Vec<PlannedBatch>) {
    plan_draw_batches_with_filters(quads, &BTreeMap::new())
}

/// Flattens [`DrawQuad`]s into [`QuadInstance`]s and [`PlannedBatch`]es, resolving legacy
/// [`QuadFilter`] entries into [`PlannedBatch::baked_key`].
pub fn plan_draw_batches_with_filters(
    quads: &[DrawQuad],
    picture_filters: &BTreeMap<i32, QuadFilter>,
) -> (Vec<QuadInstance>, Vec<PlannedBatch>) {
    plan_draw_batches_with_filters_and_locks(quads, picture_filters, &BTreeSet::new())
}

/// Flattens [`DrawQuad`]s into [`QuadInstance`]s and [`PlannedBatch`]es, honoring both
/// `picture_filters` and DxLib `HueType=1` `picture_hsb_hue_lock` flags.
pub fn plan_draw_batches_with_filters_and_locks(
    quads: &[DrawQuad],
    picture_filters: &BTreeMap<i32, QuadFilter>,
    picture_hsb_hue_lock: &BTreeSet<i32>,
) -> (Vec<QuadInstance>, Vec<PlannedBatch>) {
    let empty_conv = BTreeMap::new();
    let empty_invert = BTreeSet::new();
    let empty_level = BTreeMap::new();
    let opts = BatchPlanOptions {
        picture_conversion_filters: &empty_conv,
        picture_filters,
        picture_hsb_hue_lock,
        picture_invert: &empty_invert,
        picture_level: &empty_level,
        render_scale: 1,
        smooth_scaling: false,
        map_smooth_zoom: false,
        map_zoomed: false,
    };
    plan_draw_batches_full(quads, &opts, |_| None)
}

/// Flattens all quads of a [`RenderScene`] into [`QuadInstance`]s and [`PlannedBatch`]es,
/// honoring ordered `picture_conversion_filters` (plus legacy HSB/blur/hue-lock/invert/level
/// fallbacks), `smooth_scaling` (`cfg[18]`/`Sys[140]`), and `map_smooth_zoom` (`Sys[122]`).
pub fn plan_draw_batches_for_scene(scene: &RenderScene) -> (Vec<QuadInstance>, Vec<PlannedBatch>) {
    let opts = BatchPlanOptions::from_scene(scene);
    plan_draw_batches_full(&scene.quads, &opts, |_| None)
}

struct BatchPlanOptions<'a> {
    picture_conversion_filters: &'a BTreeMap<i32, PictureFilter>,
    picture_filters: &'a BTreeMap<i32, QuadFilter>,
    picture_hsb_hue_lock: &'a BTreeSet<i32>,
    picture_invert: &'a BTreeSet<i32>,
    picture_level: &'a BTreeMap<i32, [u8; 4]>,
    render_scale: u32,
    smooth_scaling: bool,
    map_smooth_zoom: bool,
    map_zoomed: bool,
}

impl<'a> BatchPlanOptions<'a> {
    fn from_scene(scene: &'a RenderScene) -> Self {
        Self {
            picture_conversion_filters: &scene.picture_conversion_filters,
            picture_filters: &scene.picture_filters,
            picture_hsb_hue_lock: &scene.picture_hsb_hue_lock,
            picture_invert: &scene.picture_invert,
            picture_level: &scene.picture_level,
            render_scale: scene.effective_render_scale(),
            smooth_scaling: scene.smooth_scaling,
            map_smooth_zoom: scene.map_smooth_zoom,
            map_zoomed: scene
                .scene_zoom
                .is_some_and(|z| (z.scale_percent - 100.0).abs() > 1e-3),
        }
    }

    fn picture_conversion_ops(&self, picture_id: i32) -> Cow<'a, [ConversionFilterOp]> {
        if let Some(pf) = self.picture_conversion_filters.get(&picture_id) {
            return Cow::Borrowed(pf.ops.as_slice());
        }
        let hue_lock = !self.picture_hsb_hue_lock.is_empty()
            && self.picture_hsb_hue_lock.contains(&picture_id);
        let filter = if self.picture_filters.is_empty() {
            None
        } else {
            self.picture_filters.get(&picture_id).copied()
        };
        let level = if self.picture_level.is_empty() {
            None
        } else {
            self.picture_level.get(&picture_id).copied()
        };
        let invert = !self.picture_invert.is_empty() && self.picture_invert.contains(&picture_id);
        if !hue_lock && filter.is_none() && level.is_none() && !invert {
            return Cow::Borrowed(&[]);
        }
        let synthesized = PictureFilter::from_legacy(filter, hue_lock, level, invert);
        if synthesized.is_empty() {
            Cow::Borrowed(&[])
        } else {
            Cow::Owned(synthesized.ops)
        }
    }
}

#[cfg(test)]
fn should_use_linear_filter(quad: &DrawQuad, tex_dims: [u32; 2], render_scale: u32) -> bool {
    should_use_linear_filter_geom(quad, quad.geometry, tex_dims, render_scale)
}

fn should_use_linear_filter_geom(
    quad: &DrawQuad,
    geometry: QuadGeometry,
    tex_dims: [u32; 2],
    render_scale: u32,
) -> bool {
    if !matches!(quad.texture, TextureRef::ImagePath(_))
        || quad.layer.picture_id().is_none()
        || quad.uv != UvRect::FULL
    {
        return false;
    }
    let scale = render_scale.clamp(1, 4) as f32;
    let (dst_w, dst_h) = match geometry {
        QuadGeometry::Rect { width, height, .. } => (width.abs() * scale, height.abs() * scale),
        QuadGeometry::FreeCorners(c) => {
            let w = ((c[1][0] - c[0][0]).hypot(c[1][1] - c[0][1])) * scale;
            let h = ((c[3][0] - c[0][0]).hypot(c[3][1] - c[0][1])) * scale;
            (w, h)
        }
    };
    dst_w + 0.5 < tex_dims[0] as f32 || dst_h + 0.5 < tex_dims[1] as f32
}

fn plan_draw_batches_full<'a>(
    quads: &[DrawQuad],
    opts: &BatchPlanOptions<'_>,
    tex_info: impl Fn(&TextureRef) -> Option<([u32; 2], &'a [TextureTileRect], u64)>,
) -> (Vec<QuadInstance>, Vec<PlannedBatch>) {
    let mut instances = Vec::with_capacity(quads.len());
    let refs: Vec<(&DrawQuad, QuadGeometry)> = quads.iter().map(|q| (q, q.geometry)).collect();
    let batches = plan_draw_batches_refs_into(&refs, opts, tex_info, &mut instances);
    (instances, batches)
}

fn plan_draw_batches_refs_into<'a>(
    quads: &[(&DrawQuad, QuadGeometry)],
    opts: &BatchPlanOptions<'_>,
    tex_info: impl Fn(&TextureRef) -> Option<([u32; 2], &'a [TextureTileRect], u64)>,
    instances: &mut Vec<QuadInstance>,
) -> Vec<PlannedBatch> {
    instances.reserve(quads.len());
    let mut batches: Vec<PlannedBatch> = Vec::new();

    for &(quad, geometry) in quads {
        if quad.opacity == 0 {
            continue;
        }
        let pic_id = quad.layer.picture_id();
        let info = tex_info(&quad.texture);
        let ops = pic_id.map_or(Cow::Borrowed(&[][..]), |id| opts.picture_conversion_ops(id));
        let baked_key = if ops.is_empty() {
            None
        } else {
            Some(BakedFilterKey {
                texture: quad.texture.clone(),
                source_revision: info.map_or(0, |(_, _, rev)| rev),
                ops: ops.into_owned(),
            })
        };
        let linear_filter = if (quad.layer.is_map_pass() && opts.map_zoomed && opts.map_smooth_zoom)
            || (pic_id.is_some() && opts.smooth_scaling)
        {
            !matches!(quad.texture, TextureRef::SolidWhite)
        } else {
            info.is_some_and(|(dims, _, _)| {
                should_use_linear_filter_geom(quad, geometry, dims, opts.render_scale)
            })
        };
        let base_inst = QuadInstance::from_draw_quad_geometry(quad, geometry);
        let pass1 = QuadPipelineKind::from(quad.blend);
        // Conversion filters are pre-baked into cached textures, so unmasked Normal filtered quads
        // execute on `fs_normal_fast` (1 texture fetch/pixel, Early-Z preserved)!
        let fast_shader = pass1 == QuadPipelineKind::Normal && !quad.masked;
        let has_pos_tint = quad.has_positive_tint();

        let mut push_piece = |tile_index: usize, inst: QuadInstance| {
            let idx = instances.len() as u32;
            instances.push(inst);
            if has_pos_tint {
                batches.push(PlannedBatch {
                    texture: quad.texture.clone(),
                    baked_key: baked_key.clone(),
                    tile_index,
                    pipeline: pass1,
                    instance_start: idx,
                    instance_count: 1,
                    linear_filter,
                    fast_shader,
                });
                batches.push(PlannedBatch {
                    texture: quad.texture.clone(),
                    baked_key: baked_key.clone(),
                    tile_index,
                    pipeline: QuadPipelineKind::PositiveTint,
                    instance_start: idx,
                    instance_count: 1,
                    linear_filter,
                    fast_shader: false,
                });
            } else if let Some(last) = batches.last_mut().filter(|b| {
                b.pipeline == pass1
                    && b.texture == quad.texture
                    && b.baked_key == baked_key
                    && b.tile_index == tile_index
                    && b.linear_filter == linear_filter
                    && b.fast_shader == fast_shader
                    && b.instance_start + b.instance_count == idx
            }) {
                last.instance_count += 1;
            } else {
                batches.push(PlannedBatch {
                    texture: quad.texture.clone(),
                    baked_key: baked_key.clone(),
                    tile_index,
                    pipeline: pass1,
                    instance_start: idx,
                    instance_count: 1,
                    linear_filter,
                    fast_shader,
                });
            }
        };

        if let Some((dims, tiles, _)) = info
            && tiles.len() > 1
        {
            let corners = [base_inst.c0, base_inst.c1, base_inst.c2, base_inst.c3];
            for (tile_index, sub_corners, sub_uv) in
                split_quad_across_tiles(corners, quad.uv, dims, tiles)
            {
                let mut piece = base_inst;
                piece.c0 = sub_corners[0];
                piece.c1 = sub_corners[1];
                piece.c2 = sub_corners[2];
                piece.c3 = sub_corners[3];
                piece.uv_rect = sub_uv.as_array();
                push_piece(tile_index, piece);
            }
        } else {
            push_piece(0, base_inst);
        }
    }

    batches
}

struct GpuTextureTile {
    rect: TextureTileRect,
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    bind_group: wgpu::BindGroup,
    linear_bind_group: wgpu::BindGroup,
}

struct GpuTextureEntry {
    width: u32,
    height: u32,
    revision: u64,
    tile_rects: Vec<TextureTileRect>,
    tiles: Vec<GpuTextureTile>,
}

struct RenderTarget {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
}

/// Complete `wgpu` 2D compositor for `wolf-core` [`RenderScene`] frames.
pub struct WgpuCompositor {
    target_format: wgpu::TextureFormat,
    viewport: [u32; 2],

    // Layouts & samplers
    scene_bind_group_layout: wgpu::BindGroupLayout,
    texture_bind_group_layout: wgpu::BindGroupLayout,
    post_bind_group_layout: wgpu::BindGroupLayout,
    nearest_sampler: wgpu::Sampler,
    linear_sampler: wgpu::Sampler,

    // Quad pipelines
    normal_fast_pipeline: wgpu::RenderPipeline,
    normal_pipeline: wgpu::RenderPipeline,
    add_pipeline: wgpu::RenderPipeline,
    sub_pipeline: wgpu::RenderPipeline,
    multiply_pipeline: wgpu::RenderPipeline,
    positive_tint_pipeline: wgpu::RenderPipeline,
    mask_and_pipeline: wgpu::RenderPipeline,
    mask_or_pipeline: wgpu::RenderPipeline,

    // Post-processing & filter-baking pipelines
    screen_tone_pipeline: wgpu::RenderPipeline,
    screen_flash_pipeline: wgpu::RenderPipeline,
    screen_blur_pipeline: wgpu::RenderPipeline,
    screen_hsb_pipeline: wgpu::RenderPipeline,
    zoom_blit_pipeline: wgpu::RenderPipeline,
    transition_fade_pipeline: wgpu::RenderPipeline,
    transition_mask_pipeline: wgpu::RenderPipeline,
    bake_color_pipeline: wgpu::RenderPipeline,
    bake_blur_pipeline: wgpu::RenderPipeline,

    // Persistent GPU resources
    scene_uniform_buffer: wgpu::Buffer,
    instance_buffer: wgpu::Buffer,
    instance_capacity: usize,
    post_uniform_buffers: Vec<wgpu::Buffer>,
    mask_texture: wgpu::Texture,
    mask_view: wgpu::TextureView,
    _dummy_mask_texture: wgpu::Texture,
    scene_bind_group: wgpu::BindGroup,
    mask_pass_scene_bind_group: wgpu::BindGroup,
    offscreen_a: RenderTarget,
    offscreen_b: RenderTarget,
    map_target: RenderTarget,
    /// Lazily allocated scratch render target for separable H-blur on `map_target` (`290[map] 0xD2`).
    map_blur_target: Option<RenderTarget>,
    /// Tracks which offscreen render target (`offscreen_a` vs `offscreen_b`) holds the most
    /// recently encoded complete scene prior to transition overlay, for `capture_current_offscreen`.
    last_active_is_a: bool,
    /// `true` when `offscreen_a`/`offscreen_b` holds the most recently encoded scene; `false`
    /// after direct-to-surface fast-path frames until materialized via [`Self::encode_scene_offscreen_only`].
    offscreen_holds_last_scene: bool,

    // Texture cache, baked conversion filter cache & screen mask tracking
    textures: BTreeMap<TextureRef, GpuTextureEntry>,
    next_texture_revision: u64,
    frame_serial: u64,
    baked_filters: BakedFilterCache<GpuTextureEntry>,
    dynamic_hashes: BTreeMap<u64, (u32, u32, u64)>,
    last_mask_ops: Vec<ScreenMaskOp>,
}

impl WgpuCompositor {
    /// Initializes all `wgpu` pipelines and offscreen render targets for `viewport`.
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        target_format: wgpu::TextureFormat,
        viewport: [u32; 2],
    ) -> Self {
        let viewport = [viewport[0].max(1), viewport[1].max(1)];

        let quad_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("wolf quad compositor"),
            source: wgpu::ShaderSource::Wgsl(QUAD_WGSL.into()),
        });
        let post_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("wolf post compositor"),
            source: wgpu::ShaderSource::Wgsl(POST_WGSL.into()),
        });

        let nearest_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("wolf nearest sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        let linear_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("wolf linear sampler"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let scene_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("wolf scene uniforms & mask"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::VERTEX | wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: NonZeroU64::new(
                                std::mem::size_of::<SceneUniforms>() as u64
                            ),
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });

        let texture_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("wolf quad texture"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });

        let post_bind_group_layout =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("wolf post bind group"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: NonZeroU64::new(
                                std::mem::size_of::<PostUniforms>() as u64
                            ),
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 3,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 4,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                ],
            });

        let quad_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("wolf quad pipeline layout"),
            bind_group_layouts: &[
                Some(&scene_bind_group_layout),
                Some(&texture_bind_group_layout),
            ],
            immediate_size: 0,
        });

        let post_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("wolf post pipeline layout"),
            bind_group_layouts: &[Some(&post_bind_group_layout)],
            immediate_size: 0,
        });

        // Porter-Duff alpha accumulation: keeps dst_a == 1.0 on opaque targets while building
        // exact premultiplied coverage on transparent targets such as `map_target`.
        let accumulate_alpha = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
            operation: wgpu::BlendOperation::Add,
        };
        let keep_alpha = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::Zero,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Add,
        };

        let normal_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::SrcAlpha,
                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: accumulate_alpha,
        };
        let add_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: accumulate_alpha,
        };
        let sub_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::ReverseSubtract,
            },
            alpha: accumulate_alpha,
        };
        let multiply_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::Dst,
                dst_factor: wgpu::BlendFactor::Zero,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: keep_alpha,
        };
        let positive_tint_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: keep_alpha,
        };

        let normal_fast_pipeline = create_quad_pipeline(
            device,
            &quad_layout,
            &quad_shader,
            "fs_normal_fast",
            target_format,
            normal_blend,
            "wolf quad normal fast",
        );
        let normal_pipeline = create_quad_pipeline(
            device,
            &quad_layout,
            &quad_shader,
            "fs_normal",
            target_format,
            normal_blend,
            "wolf quad normal",
        );
        let add_pipeline = create_quad_pipeline(
            device,
            &quad_layout,
            &quad_shader,
            "fs_add_sub",
            target_format,
            add_blend,
            "wolf quad add",
        );
        let sub_pipeline = create_quad_pipeline(
            device,
            &quad_layout,
            &quad_shader,
            "fs_add_sub",
            target_format,
            sub_blend,
            "wolf quad sub",
        );
        let multiply_pipeline = create_quad_pipeline(
            device,
            &quad_layout,
            &quad_shader,
            "fs_multiply",
            target_format,
            multiply_blend,
            "wolf quad multiply",
        );
        let positive_tint_pipeline = create_quad_pipeline(
            device,
            &quad_layout,
            &quad_shader,
            "fs_positive_tint",
            target_format,
            positive_tint_blend,
            "wolf quad positive tint",
        );
        let mask_and_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Min,
            },
            alpha: keep_alpha,
        };
        let mask_or_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::One,
                operation: wgpu::BlendOperation::Max,
            },
            alpha: keep_alpha,
        };
        let mask_and_pipeline = create_quad_pipeline(
            device,
            &quad_layout,
            &quad_shader,
            "fs_mask_blue",
            wgpu::TextureFormat::Rgba8Unorm,
            mask_and_blend,
            "wolf mask and",
        );
        let mask_or_pipeline = create_quad_pipeline(
            device,
            &quad_layout,
            &quad_shader,
            "fs_mask_blue",
            wgpu::TextureFormat::Rgba8Unorm,
            mask_or_blend,
            "wolf mask or",
        );

        let screen_tone_pipeline = create_post_pipeline(
            device,
            &post_layout,
            &post_shader,
            "fs_screen_tone",
            target_format,
            None,
            "wolf post screen tone",
        );
        let screen_flash_pipeline = create_post_pipeline(
            device,
            &post_layout,
            &post_shader,
            "fs_screen_flash",
            target_format,
            None,
            "wolf post screen flash",
        );
        let screen_blur_pipeline = create_post_pipeline(
            device,
            &post_layout,
            &post_shader,
            "fs_blur_1d",
            target_format,
            None,
            "wolf post separable blur",
        );
        let screen_hsb_pipeline = create_post_pipeline(
            device,
            &post_layout,
            &post_shader,
            "fs_screen_hsb",
            target_format,
            None,
            "wolf post screen hsb",
        );
        // `map_target` accumulates premultiplied RGB + coverage alpha; composite with premultiplied alpha.
        let zoom_blit_pipeline = create_post_pipeline(
            device,
            &post_layout,
            &post_shader,
            "fs_zoom_blit",
            target_format,
            Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
            "wolf post zoom blit",
        );
        let transition_fade_pipeline = create_post_pipeline(
            device,
            &post_layout,
            &post_shader,
            "fs_transition_fade",
            target_format,
            None,
            "wolf post transition fade",
        );
        let transition_mask_pipeline = create_post_pipeline(
            device,
            &post_layout,
            &post_shader,
            "fs_transition_mask",
            target_format,
            None,
            "wolf post transition mask",
        );
        let bake_color_pipeline = create_post_pipeline(
            device,
            &post_layout,
            &post_shader,
            "fs_filter_color",
            wgpu::TextureFormat::Rgba8Unorm,
            None,
            "wolf bake filter color",
        );
        let bake_blur_pipeline = create_post_pipeline(
            device,
            &post_layout,
            &post_shader,
            "fs_blur_1d",
            wgpu::TextureFormat::Rgba8Unorm,
            None,
            "wolf bake filter blur 1d",
        );

        let scene_uniform_buffer = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("wolf scene uniforms"),
            contents: bytemuck::bytes_of(&SceneUniforms {
                viewport: [viewport[0] as f32, viewport[1] as f32],
                camera: [0.0, 0.0],
                shake: [0.0, 0.0],
                flags: 0,
                _pad: 0,
            }),
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        });

        let (mask_texture, mask_view) = create_mask_texture(device, queue, viewport);
        let (dummy_mask_texture, dummy_mask_view) = create_mask_texture(device, queue, [1, 1]);
        let scene_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("wolf scene bind group"),
            layout: &scene_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: scene_uniform_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&mask_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&nearest_sampler),
                },
            ],
        });
        // Separate bind group referencing a 1x1 dummy mask so GPU passes writing into `mask_view`
        // never alias `@group(0) @binding(1)`.
        let mask_pass_scene_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("wolf mask pass scene bind group"),
            layout: &scene_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: scene_uniform_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&dummy_mask_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&nearest_sampler),
                },
            ],
        });

        let offscreen_a = create_render_target(device, target_format, viewport, "wolf offscreen A");
        let offscreen_b = create_render_target(device, target_format, viewport, "wolf offscreen B");
        let map_target = create_render_target(device, target_format, viewport, "wolf map target");

        const INITIAL_INSTANCE_CAPACITY: usize = 256;
        let instance_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("wolf quad instance buffer"),
            size: (INITIAL_INSTANCE_CAPACITY * std::mem::size_of::<QuadInstance>()) as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let post_uniform_buffers = (0..4).map(|_| create_post_uniform_buffer(device)).collect();

        let mut compositor = Self {
            target_format,
            viewport,
            scene_bind_group_layout,
            texture_bind_group_layout,
            post_bind_group_layout,
            nearest_sampler,
            linear_sampler,
            normal_fast_pipeline,
            normal_pipeline,
            add_pipeline,
            sub_pipeline,
            multiply_pipeline,
            positive_tint_pipeline,
            mask_and_pipeline,
            mask_or_pipeline,
            screen_tone_pipeline,
            screen_flash_pipeline,
            screen_blur_pipeline,
            screen_hsb_pipeline,
            zoom_blit_pipeline,
            transition_fade_pipeline,
            transition_mask_pipeline,
            bake_color_pipeline,
            bake_blur_pipeline,
            scene_uniform_buffer,
            instance_buffer,
            instance_capacity: INITIAL_INSTANCE_CAPACITY,
            post_uniform_buffers,
            mask_texture,
            mask_view,
            _dummy_mask_texture: dummy_mask_texture,
            scene_bind_group,
            mask_pass_scene_bind_group,
            offscreen_a,
            offscreen_b,
            map_target,
            map_blur_target: None,
            last_active_is_a: true,
            offscreen_holds_last_scene: false,
            textures: BTreeMap::new(),
            next_texture_revision: 1,
            frame_serial: 0,
            baked_filters: BakedFilterCache::default(),
            dynamic_hashes: BTreeMap::new(),
            last_mask_ops: Vec::new(),
        };
        compositor.upload_rgba_texture(device, queue, TextureRef::SolidWhite, 1, 1, &[255; 4]);
        compositor
    }

    /// Resizes offscreen render targets and screen mask when the logical viewport changes.
    pub fn resize(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, viewport: [u32; 2]) {
        let viewport = [viewport[0].max(1), viewport[1].max(1)];
        if viewport == self.viewport {
            return;
        }
        self.viewport = viewport;
        let (mask_texture, mask_view) = create_mask_texture(device, queue, viewport);
        self.mask_texture = mask_texture;
        self.mask_view = mask_view;
        self.scene_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("wolf scene bind group"),
            layout: &self.scene_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.scene_uniform_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&self.mask_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.nearest_sampler),
                },
            ],
        });
        self.offscreen_a =
            create_render_target(device, self.target_format, viewport, "wolf offscreen A");
        self.offscreen_b =
            create_render_target(device, self.target_format, viewport, "wolf offscreen B");
        self.map_target =
            create_render_target(device, self.target_format, viewport, "wolf map target");
        self.map_blur_target = None;
        self.last_active_is_a = true;
        self.offscreen_holds_last_scene = false;
        self.last_mask_ops.clear();
    }

    /// Returns diagnostic statistics for the GPU-baked conversion filter LRU cache.
    #[inline]
    pub const fn baked_filter_stats(&self) -> BakedFilterCacheStats {
        self.baked_filters.stats()
    }

    /// Clears all cached GPU-baked filtered textures.
    pub fn clear_baked_filters(&mut self) {
        self.baked_filters.clear();
    }

    fn allocate_texture_revision(&mut self) -> u64 {
        let rev = self.next_texture_revision;
        self.next_texture_revision = self.next_texture_revision.wrapping_add(1).max(1);
        rev
    }

    /// Returns `true` when `offscreen_a`/`offscreen_b` holds the most recently encoded scene
    /// (so `capture_current_offscreen` can copy directly without re-encoding).
    #[inline]
    pub const fn offscreen_holds_last_scene(&self) -> bool {
        self.offscreen_holds_last_scene
    }

    /// Uploads or replaces an RGBA8 texture associated with `key`.
    ///
    /// Automatically splits textures whose width or height exceeds `device.limits().max_texture_dimension_2d`
    /// into virtual GPU texture tiles (e.g., `320×14640` tilesets or `12800×960` spritesheets) while
    /// preserving exact 1:1 texels and zero overhead on normal-sized textures.
    pub fn upload_rgba_texture(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        key: TextureRef,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) {
        let w = width.max(1);
        let h = height.max(1);
        let max_dim = device.limits().max_texture_dimension_2d.max(1);
        let tile_rects = compute_texture_tiles(w, h, max_dim);
        let single_exact = tile_rects.len() == 1
            && rgba.len() == (w as usize).saturating_mul(h as usize).saturating_mul(4);

        // Reuse the existing GPU texture in-place for per-frame video updates when dimensions
        // match, and always evict superseded `frame_index` entries for the same `picture_id` so
        // streaming video playback never leaks VRAM.
        if let TextureRef::Video { picture_id, .. } = key {
            let old_keys: Vec<TextureRef> = self
                .textures
                .keys()
                .filter(|k| matches!(k, TextureRef::Video { picture_id: pid, .. } if *pid == picture_id))
                .cloned()
                .collect();
            let mut reusable: Option<GpuTextureEntry> = None;
            for old_key in old_keys {
                if let Some(entry) = self.textures.remove(&old_key)
                    && reusable.is_none()
                    && single_exact
                    && entry.width == width
                    && entry.height == height
                    && entry.tiles.len() == 1
                    && entry.tiles[0].rect.width == w
                    && entry.tiles[0].rect.height == h
                {
                    reusable = Some(entry);
                }
            }
            if let Some(mut existing) = reusable {
                queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: &existing.tiles[0]._texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    rgba,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(w * 4),
                        rows_per_image: Some(h),
                    },
                    wgpu::Extent3d {
                        width: w,
                        height: h,
                        depth_or_array_layers: 1,
                    },
                );
                existing.revision = self.allocate_texture_revision();
                self.baked_filters.invalidate_texture(&key);
                self.textures.insert(key, existing);
                return;
            }
        }

        let mut tiles = Vec::with_capacity(tile_rects.len());
        for &rect in &tile_rects {
            let owned;
            let tile_bytes: &[u8] = if single_exact {
                rgba
            } else {
                owned = extract_tile_rgba(rgba, w, rect);
                &owned
            };
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some("wolf 2d texture"),
                size: wgpu::Extent3d {
                    width: rect.width,
                    height: rect.height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                tile_bytes,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(rect.width * 4),
                    rows_per_image: Some(rect.height),
                },
                wgpu::Extent3d {
                    width: rect.width,
                    height: rect.height,
                    depth_or_array_layers: 1,
                },
            );
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("wolf texture bind group"),
                layout: &self.texture_bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.nearest_sampler),
                    },
                ],
            });
            let linear_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("wolf texture linear bind group"),
                layout: &self.texture_bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.linear_sampler),
                    },
                ],
            });
            tiles.push(GpuTextureTile {
                rect,
                _texture: texture,
                view,
                bind_group,
                linear_bind_group,
            });
        }
        let revision = self.allocate_texture_revision();
        self.baked_filters.invalidate_texture(&key);
        self.textures.insert(
            key,
            GpuTextureEntry {
                width,
                height,
                revision,
                tile_rects,
                tiles,
            },
        );
    }

    /// Evicts any cached GPU video texture belonging to `picture_id`.
    pub fn remove_video_texture(&mut self, picture_id: i32) {
        self.textures.retain(
            |k, _| !matches!(k, TextureRef::Video { picture_id: pid, .. } if *pid == picture_id),
        );
        self.baked_filters.invalidate_matching(
            |k| matches!(k, TextureRef::Video { picture_id: pid, .. } if *pid == picture_id),
        );
    }

    /// Evicts all cached GPU video textures (e.g., on `ReturnToTitle`).
    pub fn clear_video_textures(&mut self) {
        self.textures
            .retain(|k, _| !matches!(k, TextureRef::Video { .. }));
        self.baked_filters
            .invalidate_matching(|k| matches!(k, TextureRef::Video { .. }));
    }

    /// Synchronizes `TextureRef::DynamicRgba` GPU textures with `dynamic_images`:
    /// uploads new or modified dynamic images and evicts stale IDs no longer referenced.
    pub fn sync_dynamic_images(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        dynamic_images: &BTreeMap<u64, DynamicRgbaImage>,
    ) -> Result<(), RenderError> {
        self.textures.retain(|k, _| {
            !matches!(k, TextureRef::DynamicRgba { image_id } if !dynamic_images.contains_key(image_id))
        });
        self.baked_filters.invalidate_matching(|k| {
            matches!(k, TextureRef::DynamicRgba { image_id } if !dynamic_images.contains_key(image_id))
        });
        self.dynamic_hashes
            .retain(|image_id, _| dynamic_images.contains_key(image_id));
        for (&image_id, img) in dynamic_images {
            let expected = (img.width as usize)
                .checked_mul(img.height as usize)
                .and_then(|n| n.checked_mul(4))
                .ok_or_else(|| {
                    RenderError::InvalidDimensions("dynamic image size overflow".into())
                })?;
            if img.width == 0 || img.height == 0 || img.rgba.len() != expected {
                return Err(RenderError::InvalidDimensions(format!(
                    "dynamic image {image_id} expected {expected} bytes for {}x{}, got {}",
                    img.width,
                    img.height,
                    img.rgba.len()
                )));
            }
            let hash = fnv1a_hash_bytes(&img.rgba);
            let sig = (img.width, img.height, hash);
            let key = TextureRef::DynamicRgba { image_id };
            if self.textures.contains_key(&key) && self.dynamic_hashes.get(&image_id) == Some(&sig)
            {
                continue;
            }
            self.upload_rgba_texture(device, queue, key, img.width, img.height, &img.rgba);
            self.dynamic_hashes.insert(image_id, sig);
        }
        Ok(())
    }

    /// Evicts all cached `TextureRef::DynamicRgba` GPU textures (e.g., on reset / `ReturnToTitle`).
    pub fn clear_dynamic_rgba_textures(&mut self) {
        self.textures
            .retain(|k, _| !matches!(k, TextureRef::DynamicRgba { .. }));
        self.baked_filters
            .invalidate_matching(|k| matches!(k, TextureRef::DynamicRgba { .. }));
        self.dynamic_hashes.clear();
    }

    /// Generates and caches a GPU texture for a WOLF `<GRADX/Y>` specification on demand.
    pub fn ensure_gradient_texture(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        spec: &GradientSpec,
    ) -> Result<(), RenderError> {
        let key = TextureRef::Gradient(*spec);
        if self.textures.contains_key(&key) {
            return Ok(());
        }
        let tex = SoftwareTexture::from_gradient(spec)?;
        self.upload_rgba_texture(device, queue, key, tex.width, tex.height, &tex.rgba);
        Ok(())
    }

    /// Uploads a raw `width * height` single-byte screen mask (`0` = drawable, `255` = clipped).
    pub fn upload_screen_mask(
        &mut self,
        queue: &wgpu::Queue,
        mask_r8: &[u8],
    ) -> Result<(), RenderError> {
        let expected = self.viewport[0] as usize * self.viewport[1] as usize;
        if mask_r8.len() != expected {
            return Err(RenderError::InvalidDimensions(format!(
                "screen mask expected {expected} bytes, got {}",
                mask_r8.len()
            )));
        }
        let mut rgba = vec![0u8; expected * 4];
        for (dst, &m) in rgba.as_chunks_mut::<4>().0.iter_mut().zip(mask_r8.iter()) {
            dst[0] = m;
            dst[3] = 255;
        }
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.mask_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(self.viewport[0] * 4),
                rows_per_image: Some(self.viewport[1]),
            },
            wgpu::Extent3d {
                width: self.viewport[0],
                height: self.viewport[1],
                depth_or_array_layers: 1,
            },
        );
        Ok(())
    }

    /// Captures the current rendered offscreen scene into `TextureRef::ScreenCapture { capture_id }`.
    pub fn capture_current_offscreen(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        capture_id: u64,
    ) {
        self.capture_current_offscreen_as(
            device,
            encoder,
            TextureRef::ScreenCapture { capture_id },
        );
    }

    /// Captures the current rendered offscreen map-only scene into `TextureRef::MapCapture { capture_id }`.
    ///
    /// Clears `offscreen_holds_last_scene` since the offscreen target now holds a map-only snapshot
    /// rather than the full pre-transition frame.
    pub fn capture_current_offscreen_map(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        capture_id: u64,
    ) {
        self.capture_current_offscreen_as(device, encoder, TextureRef::MapCapture { capture_id });
        self.offscreen_holds_last_scene = false;
    }

    fn capture_current_offscreen_as(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        key: TextureRef,
    ) {
        let [w, h] = self.viewport;
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("wolf screen capture"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.target_format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let src_texture = if self.last_active_is_a {
            &self.offscreen_a.texture
        } else {
            &self.offscreen_b.texture
        };
        encoder.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo {
                texture: src_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyTextureInfo {
                texture: &tex,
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
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("wolf capture bind group"),
            layout: &self.texture_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.nearest_sampler),
                },
            ],
        });
        let linear_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("wolf capture linear bind group"),
            layout: &self.texture_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.linear_sampler),
                },
            ],
        });
        let rect = TextureTileRect {
            x: 0,
            y: 0,
            width: w,
            height: h,
        };
        let revision = self.allocate_texture_revision();
        self.baked_filters.invalidate_texture(&key);
        self.textures.insert(
            key,
            GpuTextureEntry {
                width: w,
                height: h,
                revision,
                tile_rects: vec![rect],
                tiles: vec![GpuTextureTile {
                    rect,
                    _texture: tex,
                    view,
                    bind_group,
                    linear_bind_group,
                }],
            },
        );
    }

    /// Resolves `key` from `textures`, falling back to the active uploaded frame for
    /// `TextureRef::Video { picture_id, .. }` when a newer decoded frame superseded `frame_index`
    /// in-place before `last_scene` / `<SCREENSHOT>` re-materialized (`時空王国クロナドミノ` P0).
    fn lookup_texture_in<'a>(
        textures: &'a BTreeMap<TextureRef, GpuTextureEntry>,
        key: &TextureRef,
    ) -> Option<&'a GpuTextureEntry> {
        if let Some(entry) = textures.get(key) {
            return Some(entry);
        }
        if let TextureRef::Video { picture_id, .. } = key {
            return textures.iter().find_map(|(k, v)| match k {
                TextureRef::Video {
                    picture_id: pid, ..
                } if pid == picture_id => Some(v),
                _ => None,
            });
        }
        None
    }

    fn lookup_texture(&self, key: &TextureRef) -> Option<&GpuTextureEntry> {
        Self::lookup_texture_in(&self.textures, key)
    }

    /// Returns cached texture dimensions if uploaded.
    pub fn texture_dimensions(&self, key: &TextureRef) -> Option<[u32; 2]> {
        self.lookup_texture(key).map(|t| [t.width, t.height])
    }

    /// Encodes a complete [`RenderScene`] onto `output_view`.
    ///
    /// Uses a single-pass direct-to-surface fast path whenever no full-screen post-processing
    /// (map filter, tone, flash, HSB/blur, transition) is active, and eliminates redundant
    /// identity copy passes on post-processed frames.
    pub fn encode_scene(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        output_view: &wgpu::TextureView,
        scene: &RenderScene,
    ) -> Result<(), RenderError> {
        self.encode_scene_impl(device, queue, encoder, Some(output_view), scene)
    }

    /// Encodes `scene` strictly into the compositor's offscreen targets (`offscreen_a`/`offscreen_b`)
    /// so [`Self::capture_current_offscreen`] can snapshot it cleanly after a direct-to-surface frame.
    pub fn encode_scene_offscreen_only(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        scene: &RenderScene,
    ) -> Result<(), RenderError> {
        self.encode_scene_impl(device, queue, encoder, None, scene)
    }

    fn ensure_instance_buffer(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        instances: &[QuadInstance],
    ) {
        if instances.is_empty() {
            return;
        }
        if instances.len() > self.instance_capacity {
            let new_cap = instances.len().next_power_of_two().max(256);
            self.instance_buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("wolf quad instance buffer"),
                size: (new_cap * std::mem::size_of::<QuadInstance>()) as u64,
                usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.instance_capacity = new_cap;
        }
        queue.write_buffer(&self.instance_buffer, 0, bytemuck::cast_slice(instances));
    }

    fn write_post_uniform(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        slot: usize,
        uniforms: &PostUniforms,
    ) {
        write_post_uniform_buf(
            &mut self.post_uniform_buffers,
            device,
            queue,
            slot,
            uniforms,
        );
    }

    /// Ensures every filtered picture quad referenced by `scene` has an up-to-date GPU-baked
    /// texture in `self.baked_filters`, baking ordered `Vec<ConversionFilterOp>` stacks ONCE
    /// on cache miss (1-tap color passes + separable 2-pass 1D Gaussian blur).
    fn prepare_baked_filters(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        scene: &RenderScene,
        post_slot: &mut usize,
    ) -> Result<(), RenderError> {
        if scene.picture_conversion_filters.is_empty()
            && scene.picture_filters.is_empty()
            && scene.picture_hsb_hue_lock.is_empty()
            && scene.picture_invert.is_empty()
            && scene.picture_level.is_empty()
        {
            return Ok(());
        }

        let frame_id = self.frame_serial;
        let mut to_bake: Vec<BakedFilterKey> = Vec::new();
        for quad in &scene.quads {
            if quad.opacity == 0 {
                continue;
            }
            let ops = scene.quad_conversion_ops(quad);
            if ops.is_empty() {
                continue;
            }
            let Some(src_entry) = self.lookup_texture(&quad.texture) else {
                return Err(RenderError::MissingTexture(format!("{:?}", quad.texture)));
            };
            let key = BakedFilterKey {
                texture: quad.texture.clone(),
                source_revision: src_entry.revision,
                ops: ops.into_owned(),
            };
            if self.baked_filters.touch_for_frame(&key, frame_id) {
                continue;
            }
            if !to_bake.contains(&key) {
                to_bake.push(key);
            }
        }

        for key in to_bake {
            let (baked_entry, byte_size) =
                self.bake_filtered_texture(device, queue, encoder, &key, post_slot)?;
            self.baked_filters
                .insert_for_frame(key, baked_entry, byte_size, frame_id);
        }
        Ok(())
    }

    fn bake_filtered_texture(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        key: &BakedFilterKey,
        post_slot: &mut usize,
    ) -> Result<(GpuTextureEntry, usize), RenderError> {
        let Some(src_entry) = Self::lookup_texture_in(&self.textures, &key.texture) else {
            return Err(RenderError::MissingTexture(format!("{:?}", key.texture)));
        };
        let width = src_entry.width;
        let height = src_entry.height;
        let tile_rects = src_entry.tile_rects.clone();
        let num_passes: usize = key
            .ops
            .iter()
            .map(|op| if op.is_blur() { 2 } else { 1 })
            .sum();
        debug_assert!(num_passes > 0);

        let mut baked_tiles = Vec::with_capacity(src_entry.tiles.len());
        let mut total_bytes = 0usize;
        for src_tile in &src_entry.tiles {
            let tw = src_tile.rect.width.max(1);
            let th = src_tile.rect.height.max(1);
            total_bytes = total_bytes
                .saturating_add((tw as usize).saturating_mul(th as usize).saturating_mul(4));

            let target_a = create_baked_render_target(device, tw, th, "wolf baked filter target A");
            let target_b = if num_passes >= 2 {
                Some(create_baked_render_target(
                    device,
                    tw,
                    th,
                    "wolf baked filter target B",
                ))
            } else {
                None
            };
            // Parity guarantees the final pass always lands in `target_a`.
            let mut dst_is_a = (num_passes % 2) == 1;
            let mut first_pass = true;

            for &op in &key.ops {
                match op.normalized() {
                    ConversionFilterOp::HsbRelative {
                        hue_deg,
                        sat_delta,
                        bright_delta,
                    } => {
                        let uniforms = PostUniforms::filter_hsb(
                            [hue_deg as f32, sat_delta as f32, bright_delta as f32],
                            false,
                        );
                        let slot = *post_slot;
                        *post_slot += 1;
                        write_post_uniform_buf(
                            &mut self.post_uniform_buffers,
                            device,
                            queue,
                            slot,
                            &uniforms,
                        );
                        let src_view = if first_pass {
                            &src_tile.view
                        } else if dst_is_a {
                            &target_b.as_ref().unwrap().view
                        } else {
                            &target_a.view
                        };
                        let dst_view = if dst_is_a {
                            &target_a.view
                        } else {
                            &target_b.as_ref().unwrap().view
                        };
                        record_post_pass_raw(
                            device,
                            encoder,
                            &self.post_bind_group_layout,
                            &self.bake_color_pipeline,
                            &self.post_uniform_buffers[slot],
                            src_view,
                            src_view,
                            &self.mask_view,
                            &self.nearest_sampler,
                            dst_view,
                            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        );
                        first_pass = false;
                        dst_is_a = !dst_is_a;
                    }
                    ConversionFilterOp::HsbAbsolute {
                        hue_deg,
                        sat_delta,
                        bright_delta,
                    } => {
                        let uniforms = PostUniforms::filter_hsb(
                            [hue_deg as f32, sat_delta as f32, bright_delta as f32],
                            true,
                        );
                        let slot = *post_slot;
                        *post_slot += 1;
                        write_post_uniform_buf(
                            &mut self.post_uniform_buffers,
                            device,
                            queue,
                            slot,
                            &uniforms,
                        );
                        let src_view = if first_pass {
                            &src_tile.view
                        } else if dst_is_a {
                            &target_b.as_ref().unwrap().view
                        } else {
                            &target_a.view
                        };
                        let dst_view = if dst_is_a {
                            &target_a.view
                        } else {
                            &target_b.as_ref().unwrap().view
                        };
                        record_post_pass_raw(
                            device,
                            encoder,
                            &self.post_bind_group_layout,
                            &self.bake_color_pipeline,
                            &self.post_uniform_buffers[slot],
                            src_view,
                            src_view,
                            &self.mask_view,
                            &self.nearest_sampler,
                            dst_view,
                            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        );
                        first_pass = false;
                        dst_is_a = !dst_is_a;
                    }
                    ConversionFilterOp::Invert => {
                        let uniforms = PostUniforms::filter_invert();
                        let slot = *post_slot;
                        *post_slot += 1;
                        write_post_uniform_buf(
                            &mut self.post_uniform_buffers,
                            device,
                            queue,
                            slot,
                            &uniforms,
                        );
                        let src_view = if first_pass {
                            &src_tile.view
                        } else if dst_is_a {
                            &target_b.as_ref().unwrap().view
                        } else {
                            &target_a.view
                        };
                        let dst_view = if dst_is_a {
                            &target_a.view
                        } else {
                            &target_b.as_ref().unwrap().view
                        };
                        record_post_pass_raw(
                            device,
                            encoder,
                            &self.post_bind_group_layout,
                            &self.bake_color_pipeline,
                            &self.post_uniform_buffers[slot],
                            src_view,
                            src_view,
                            &self.mask_view,
                            &self.nearest_sampler,
                            dst_view,
                            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        );
                        first_pass = false;
                        dst_is_a = !dst_is_a;
                    }
                    ConversionFilterOp::Level {
                        min,
                        max,
                        after_min,
                        after_max,
                    } => {
                        let uniforms = PostUniforms::filter_level([min, max, after_min, after_max]);
                        let slot = *post_slot;
                        *post_slot += 1;
                        write_post_uniform_buf(
                            &mut self.post_uniform_buffers,
                            device,
                            queue,
                            slot,
                            &uniforms,
                        );
                        let src_view = if first_pass {
                            &src_tile.view
                        } else if dst_is_a {
                            &target_b.as_ref().unwrap().view
                        } else {
                            &target_a.view
                        };
                        let dst_view = if dst_is_a {
                            &target_a.view
                        } else {
                            &target_b.as_ref().unwrap().view
                        };
                        record_post_pass_raw(
                            device,
                            encoder,
                            &self.post_bind_group_layout,
                            &self.bake_color_pipeline,
                            &self.post_uniform_buffers[slot],
                            src_view,
                            src_view,
                            &self.mask_view,
                            &self.nearest_sampler,
                            dst_view,
                            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        );
                        first_pass = false;
                        dst_is_a = !dst_is_a;
                    }
                    ConversionFilterOp::GaussianBlur { radius } if radius > 0 => {
                        // Separable 2-pass 1D Gaussian blur: Horizontal pass -> Vertical pass.
                        for axis in [[1.0_f32, 0.0], [0.0, 1.0]] {
                            let uniforms = PostUniforms::blur_1d(radius, 1, axis);
                            let slot = *post_slot;
                            *post_slot += 1;
                            write_post_uniform_buf(
                                &mut self.post_uniform_buffers,
                                device,
                                queue,
                                slot,
                                &uniforms,
                            );
                            let src_view = if first_pass {
                                &src_tile.view
                            } else if dst_is_a {
                                &target_b.as_ref().unwrap().view
                            } else {
                                &target_a.view
                            };
                            let dst_view = if dst_is_a {
                                &target_a.view
                            } else {
                                &target_b.as_ref().unwrap().view
                            };
                            record_post_pass_raw(
                                device,
                                encoder,
                                &self.post_bind_group_layout,
                                &self.bake_blur_pipeline,
                                &self.post_uniform_buffers[slot],
                                src_view,
                                src_view,
                                &self.mask_view,
                                &self.linear_sampler,
                                dst_view,
                                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                            );
                            first_pass = false;
                            dst_is_a = !dst_is_a;
                        }
                    }
                    ConversionFilterOp::GaussianBlur { .. } => {}
                }
            }

            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("wolf baked filter bind group"),
                layout: &self.texture_bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&target_a.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.nearest_sampler),
                    },
                ],
            });
            let linear_bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("wolf baked filter linear bind group"),
                layout: &self.texture_bind_group_layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&target_a.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(&self.linear_sampler),
                    },
                ],
            });
            baked_tiles.push(GpuTextureTile {
                rect: src_tile.rect,
                _texture: target_a.texture,
                view: target_a.view,
                bind_group,
                linear_bind_group,
            });
        }

        Ok((
            GpuTextureEntry {
                width,
                height,
                revision: key.source_revision,
                tile_rects,
                tiles: baked_tiles,
            },
            total_bytes,
        ))
    }

    fn plan_batches_into(
        &self,
        quads: &[(&DrawQuad, QuadGeometry)],
        scene: &RenderScene,
        all_instances: &mut Vec<QuadInstance>,
    ) -> Result<Vec<PlannedBatch>, RenderError> {
        let opts = BatchPlanOptions::from_scene(scene);
        let batches = plan_draw_batches_refs_into(
            quads,
            &opts,
            |key| {
                self.lookup_texture(key)
                    .map(|t| ([t.width, t.height], t.tile_rects.as_slice(), t.revision))
            },
            all_instances,
        );
        for batch in &batches {
            if self.lookup_texture(&batch.texture).is_none() {
                return Err(RenderError::MissingTexture(format!("{:?}", batch.texture)));
            }
        }
        Ok(batches)
    }

    fn encode_scene_impl(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        output_view: Option<&wgpu::TextureView>,
        scene: &RenderScene,
    ) -> Result<(), RenderError> {
        let render_scale = scene.effective_render_scale();
        let logical_w = scene.viewport[0].max(1) as f32;
        let logical_h = scene.viewport[1].max(1) as f32;
        self.resize(device, queue, scene.backing_dimensions());

        // Ensure procedural gradients and dynamic RGBA images exist on the GPU.
        for quad in &scene.quads {
            if let TextureRef::Gradient(spec) = &quad.texture {
                self.ensure_gradient_texture(device, queue, spec)?;
            }
        }
        if !scene.dynamic_images.is_empty() || !self.dynamic_hashes.is_empty() {
            self.sync_dynamic_images(device, queue, &scene.dynamic_images)?;
        }

        // Bake any uncached ordered `290[pic]` conversion filter stacks ONCE on GPU before
        // drawing quads so filtered pictures hit the 1-tap `fs_normal_fast` path every frame.
        self.frame_serial = self.frame_serial.wrapping_add(1).max(1);
        let mut post_slot = 0usize;
        self.prepare_baked_filters(device, queue, encoder, scene, &mut post_slot)?;

        queue.write_buffer(
            &self.scene_uniform_buffer,
            0,
            bytemuck::bytes_of(&SceneUniforms {
                viewport: [logical_w, logical_h],
                camera: scene.camera,
                shake: scene.screen_shake,
                flags: 0,
                _pad: 0,
            }),
        );

        // Update GPU screen mask buffer whenever `screen_mask_ops` changes (including `AndImage`/`OrImage`).
        if scene.screen_mask_ops != self.last_mask_ops {
            self.encode_screen_mask_ops(device, queue, encoder, &scene.screen_mask_ops)?;
        }

        // Partition quad references into exact WOLF painter's order (`GamePro.exe` `0x47a590`,
        // `0x4c10d0..0x4c12c3`) without cloning `DrawQuad` or `TextureRef::ImagePath` strings.
        let mut parallax_quads: Vec<(&DrawQuad, QuadGeometry)> = Vec::new();
        let mut bg_quads: Vec<(&DrawQuad, QuadGeometry)> = Vec::new();
        let mut floor_tile_quads: Vec<(&DrawQuad, QuadGeometry)> = Vec::new();
        let mut floor_pic_quads: Vec<(&DrawQuad, QuadGeometry)> = Vec::new();
        let mut upper_map_quads: Vec<(&DrawQuad, QuadGeometry)> = Vec::new();
        let mut pre_tone_quads: Vec<(&DrawQuad, QuadGeometry)> = Vec::new();
        let mut post_tone_quads: Vec<(&DrawQuad, QuadGeometry)> = Vec::new();
        for quad in &scene.quads {
            match quad.layer {
                wolf_core::render_scene::RenderLayer::MapParallax => {
                    if let Some(geom) = crate::transform_map_geometry(
                        quad.geometry,
                        scene.scene_zoom,
                        scene.screen_shake,
                    ) {
                        parallax_quads.push((quad, geom));
                    }
                }
                wolf_core::render_scene::RenderLayer::BackgroundPicture(_) => {
                    bg_quads.push((quad, quad.geometry));
                }
                wolf_core::render_scene::RenderLayer::MapTilePriority0 => {
                    if let Some(geom) = crate::transform_map_geometry(
                        quad.geometry,
                        scene.scene_zoom,
                        scene.screen_shake,
                    ) {
                        floor_tile_quads.push((quad, geom));
                    }
                }
                wolf_core::render_scene::RenderLayer::MapFloorPicture(_) => {
                    floor_pic_quads.push((quad, quad.geometry));
                }
                layer if layer.is_map_pass() => {
                    if let Some(geom) = crate::transform_map_geometry(
                        quad.geometry,
                        scene.scene_zoom,
                        scene.screen_shake,
                    ) {
                        upper_map_quads.push((quad, geom));
                    }
                }
                layer if layer.affected_by_screen_tone() => {
                    pre_tone_quads.push((quad, quad.geometry));
                }
                _ => {
                    post_tone_quads.push((quad, quad.geometry));
                }
            }
        }

        let has_map_hsb = scene.has_map_hsb_filter();
        let has_map_blur = scene.has_map_blur_filter();
        let has_map_filter = has_map_hsb || has_map_blur;
        let has_tone =
            scene.screen_tone[0] != 0 || scene.screen_tone[1] != 0 || scene.screen_tone[2] != 0;
        let has_flash = scene.screen_flash.is_some_and(|f| f.alpha > 0);
        let has_screen_hsb = scene.has_screen_hsb_filter();
        let has_screen_blur = scene.has_screen_blur_filter();
        let has_screen_filter = has_screen_hsb || has_screen_blur;
        let has_transition = output_view.is_some() && scene.transition.is_some();

        let clear = wgpu::Color {
            r: f64::from(scene.clear_color[0]),
            g: f64::from(scene.clear_color[1]),
            b: f64::from(scene.clear_color[2]),
            a: f64::from(scene.clear_color[3]),
        };

        // Fast path A (95%+ of gameplay frames): no map/screen post-processing or transition.
        // Render all quads directly into `output_view` in ONE single render pass (zero FBO
        // switches, zero post passes, zero buffer/bind-group allocations).
        if let Some(out_view) = output_view
            && !has_map_filter
            && !has_tone
            && !has_flash
            && !has_screen_filter
            && !has_transition
        {
            let total_quads = parallax_quads.len()
                + bg_quads.len()
                + floor_tile_quads.len()
                + floor_pic_quads.len()
                + upper_map_quads.len()
                + pre_tone_quads.len()
                + post_tone_quads.len();
            let mut combined = Vec::with_capacity(total_quads);
            combined.extend(parallax_quads);
            combined.extend(bg_quads);
            combined.extend(floor_tile_quads);
            combined.extend(floor_pic_quads);
            combined.extend(upper_map_quads);
            combined.extend(pre_tone_quads);
            combined.extend(post_tone_quads);
            let mut all_instances = Vec::with_capacity(combined.len());
            let batches = self.plan_batches_into(&combined, scene, &mut all_instances)?;
            self.ensure_instance_buffer(device, queue, &all_instances);
            self.record_quad_pass(encoder, out_view, Some(clear), &batches);
            self.offscreen_holds_last_scene = false;
            return Ok(());
        }

        // Plan all quad passes upfront into ONE shared `all_instances` upload so the persistent
        // vertex buffer is written at most once per frame with non-overlapping per-pass offsets.
        let mut all_instances = Vec::with_capacity(scene.quads.len());

        let coalesce_post_into_stage1 = !has_tone;
        let stage1_direct_to_output = output_view.is_some()
            && !has_tone
            && !has_flash
            && !has_screen_filter
            && !has_transition;

        type PlannedMapSegments = Vec<(bool, Vec<PlannedBatch>)>;
        let (planned_map_segments, planned_stage1_combined): (
            Option<PlannedMapSegments>,
            Option<Vec<PlannedBatch>>,
        ) = if has_map_filter {
            let mut segments: Vec<(bool, Vec<(&DrawQuad, QuadGeometry)>)> = Vec::with_capacity(7);
            let mut raw_segs = vec![
                (true, parallax_quads),
                (false, bg_quads),
                (true, floor_tile_quads),
                (false, floor_pic_quads),
                (true, upper_map_quads),
                (false, pre_tone_quads),
            ];
            if coalesce_post_into_stage1 {
                raw_segs.push((false, std::mem::take(&mut post_tone_quads)));
            }
            for (is_map, quads) in raw_segs {
                if quads.is_empty() {
                    continue;
                }
                if let Some((prev_is_map, prev_quads)) = segments.last_mut()
                    && *prev_is_map == is_map
                {
                    prev_quads.extend(quads);
                } else {
                    segments.push((is_map, quads));
                }
            }
            let mut planned = Vec::with_capacity(segments.len());
            for (is_map, seg_quads) in segments {
                let batches = self.plan_batches_into(&seg_quads, scene, &mut all_instances)?;
                planned.push((is_map, batches));
            }
            (Some(planned), None)
        } else {
            let mut combined = parallax_quads;
            combined.extend(bg_quads);
            combined.extend(floor_tile_quads);
            combined.extend(floor_pic_quads);
            combined.extend(upper_map_quads);
            combined.extend(pre_tone_quads);
            if coalesce_post_into_stage1 {
                combined.extend(std::mem::take(&mut post_tone_quads));
            }
            let batches = self.plan_batches_into(&combined, scene, &mut all_instances)?;
            (None, Some(batches))
        };

        let planned_post_tone: Vec<PlannedBatch> = if !post_tone_quads.is_empty() {
            self.plan_batches_into(&post_tone_quads, scene, &mut all_instances)?
        } else {
            Vec::new()
        };

        // Upload all instances for every quad pass in one write.
        self.ensure_instance_buffer(device, queue, &all_instances);

        // Stage 1: render map + pre-tone (+ coalesced post-tone when `!has_tone`).
        if let Some(segments) = planned_map_segments {
            let map_hsb_mode = if !has_map_hsb {
                0.0
            } else if scene.map_hsb_hue_lock {
                2.0
            } else {
                1.0
            };
            let has_any_map_seg = segments.iter().any(|(is_map, _)| *is_map);
            let map_h_slot = if has_any_map_seg && has_map_blur {
                if self.map_blur_target.is_none() {
                    self.map_blur_target = Some(create_render_target(
                        device,
                        self.target_format,
                        self.viewport,
                        "wolf map blur target",
                    ));
                }
                let slot = post_slot;
                let h_uniforms =
                    PostUniforms::blur_1d(scene.map_blur_radius, render_scale, [1.0, 0.0]);
                self.write_post_uniform(device, queue, slot, &h_uniforms);
                post_slot += 1;
                Some(slot)
            } else {
                None
            };
            let map_v_slot = if has_any_map_seg {
                let slot = post_slot;
                let v_uniforms = PostUniforms::blur_1d_with_hsb(
                    if has_map_blur {
                        scene.map_blur_radius
                    } else {
                        0
                    },
                    render_scale,
                    [0.0, 1.0],
                    scene.map_hsb_filter,
                    map_hsb_mode,
                );
                self.write_post_uniform(device, queue, slot, &v_uniforms);
                post_slot += 1;
                slot
            } else {
                0
            };
            let stage1_target = if stage1_direct_to_output {
                output_view.unwrap()
            } else {
                &self.offscreen_a.view
            };
            let mut target_cleared = false;
            for (is_map, seg_batches) in segments {
                if is_map {
                    self.record_quad_pass(
                        encoder,
                        &self.map_target.view,
                        Some(wgpu::Color::TRANSPARENT),
                        &seg_batches,
                    );
                    let load_op = if target_cleared {
                        wgpu::LoadOp::Load
                    } else {
                        target_cleared = true;
                        wgpu::LoadOp::Clear(clear)
                    };
                    if let (Some(h_slot), Some(blur_target)) =
                        (map_h_slot, self.map_blur_target.as_ref())
                    {
                        // Separable 2-pass 1D Gaussian blur: H-pass `map_target -> map_blur_target`,
                        // then V-pass + optional HSB + premul composite `map_blur_target -> stage1_target`.
                        self.record_post_pass_with_sampler(
                            device,
                            encoder,
                            &self.screen_blur_pipeline,
                            &self.post_uniform_buffers[h_slot],
                            &self.map_target.view,
                            &self.map_target.view,
                            &self.mask_view,
                            &self.linear_sampler,
                            &blur_target.view,
                            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        );
                        self.record_post_pass_with_sampler(
                            device,
                            encoder,
                            &self.zoom_blit_pipeline,
                            &self.post_uniform_buffers[map_v_slot],
                            &blur_target.view,
                            &blur_target.view,
                            &self.mask_view,
                            &self.linear_sampler,
                            stage1_target,
                            load_op,
                        );
                    } else {
                        self.record_post_pass(
                            device,
                            encoder,
                            &self.zoom_blit_pipeline,
                            &self.post_uniform_buffers[map_v_slot],
                            &self.map_target.view,
                            &self.map_target.view,
                            &self.mask_view,
                            stage1_target,
                            load_op,
                        );
                    }
                } else {
                    let clear_opt = (!target_cleared).then_some(clear);
                    target_cleared = true;
                    self.record_quad_pass(encoder, stage1_target, clear_opt, &seg_batches);
                }
            }
            if !target_cleared {
                self.record_quad_pass(encoder, stage1_target, Some(clear), &[]);
            }
            if stage1_direct_to_output {
                self.offscreen_holds_last_scene = false;
                return Ok(());
            }
        } else if let Some(batches) = planned_stage1_combined {
            self.record_quad_pass(encoder, &self.offscreen_a.view, Some(clear), &batches);
        }

        // Stage 2: screen tone (between pre-tone & post-tone UI pictures).
        let mut active_is_a = true;
        if has_tone {
            let tone_uniforms = PostUniforms {
                tone_rgb: [
                    f32::from(scene.screen_tone[0]) / 255.0,
                    f32::from(scene.screen_tone[1]) / 255.0,
                    f32::from(scene.screen_tone[2]) / 255.0,
                    0.0,
                ],
                ..PostUniforms::ZERO
            };
            let slot = post_slot;
            self.write_post_uniform(device, queue, slot, &tone_uniforms);
            post_slot += 1;

            if let Some(out_view) = output_view
                && !has_flash
                && !has_screen_filter
                && !has_transition
            {
                // Write screen tone directly to `output_view`, then overlay post-tone UI quads
                // directly on top (eliminating an entire offscreen target + final copy pass).
                self.record_post_pass(
                    device,
                    encoder,
                    &self.screen_tone_pipeline,
                    &self.post_uniform_buffers[slot],
                    &self.offscreen_a.view,
                    &self.offscreen_a.view,
                    &self.mask_view,
                    out_view,
                    wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                );
                if !planned_post_tone.is_empty() {
                    self.record_quad_pass(encoder, out_view, None, &planned_post_tone);
                }
                self.offscreen_holds_last_scene = false;
                return Ok(());
            }

            self.record_post_pass(
                device,
                encoder,
                &self.screen_tone_pipeline,
                &self.post_uniform_buffers[slot],
                &self.offscreen_a.view,
                &self.offscreen_a.view,
                &self.mask_view,
                &self.offscreen_b.view,
                wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            );
            active_is_a = false;
        }

        // Stage 3: post-tone UI pictures (`id >= 0`, when `has_tone` rendered to offscreen).
        if !planned_post_tone.is_empty() {
            let target_view = if active_is_a {
                &self.offscreen_a.view
            } else {
                &self.offscreen_b.view
            };
            self.record_quad_pass(encoder, target_view, None, &planned_post_tone);
        }

        // Stage 4: screen flash.
        if let Some(flash) = scene.screen_flash.filter(|_| has_flash) {
            let flash_uniforms = PostUniforms {
                flash_rgba: [
                    f32::from(flash.rgb[0]) / 255.0,
                    f32::from(flash.rgb[1]) / 255.0,
                    f32::from(flash.rgb[2]) / 255.0,
                    f32::from(flash.alpha) / 255.0,
                ],
                ..PostUniforms::ZERO
            };
            let slot = post_slot;
            self.write_post_uniform(device, queue, slot, &flash_uniforms);
            post_slot += 1;

            if let Some(out_view) = output_view
                && !has_screen_filter
                && !has_transition
            {
                let src = if active_is_a {
                    &self.offscreen_a.view
                } else {
                    &self.offscreen_b.view
                };
                self.record_post_pass(
                    device,
                    encoder,
                    &self.screen_flash_pipeline,
                    &self.post_uniform_buffers[slot],
                    src,
                    src,
                    &self.mask_view,
                    out_view,
                    wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                );
                self.offscreen_holds_last_scene = false;
                return Ok(());
            }

            let (src, dst) = if active_is_a {
                (&self.offscreen_a.view, &self.offscreen_b.view)
            } else {
                (&self.offscreen_b.view, &self.offscreen_a.view)
            };
            self.record_post_pass(
                device,
                encoder,
                &self.screen_flash_pipeline,
                &self.post_uniform_buffers[slot],
                src,
                src,
                &self.mask_view,
                dst,
                wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            );
            active_is_a = !active_is_a;
        }

        // Stage 5: full-screen HSB (`290` `0x102`/`0x112`) and/or separable 2-pass blur (`290` `0x122`).
        if has_screen_filter {
            let screen_hsb_mode = if !has_screen_hsb {
                0.0
            } else if scene.screen_hsb_hue_lock {
                2.0
            } else {
                1.0
            };
            if has_screen_blur {
                let h_slot = post_slot;
                let h_uniforms =
                    PostUniforms::blur_1d(scene.screen_blur_radius, render_scale, [1.0, 0.0]);
                self.write_post_uniform(device, queue, h_slot, &h_uniforms);
                post_slot += 1;

                let v_slot = post_slot;
                let v_uniforms = PostUniforms::blur_1d_with_hsb(
                    scene.screen_blur_radius,
                    render_scale,
                    [0.0, 1.0],
                    scene.screen_hsb_filter,
                    screen_hsb_mode,
                );
                self.write_post_uniform(device, queue, v_slot, &v_uniforms);
                post_slot += 1;

                let (src, scratch) = if active_is_a {
                    (&self.offscreen_a.view, &self.offscreen_b.view)
                } else {
                    (&self.offscreen_b.view, &self.offscreen_a.view)
                };
                // Pass 1 (H-blur): src -> scratch
                self.record_post_pass_with_sampler(
                    device,
                    encoder,
                    &self.screen_blur_pipeline,
                    &self.post_uniform_buffers[h_slot],
                    src,
                    src,
                    &self.mask_view,
                    &self.linear_sampler,
                    scratch,
                    wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                );
                if let Some(out_view) = output_view
                    && !has_transition
                {
                    // Pass 2 (V-blur + optional HSB): scratch -> output_view directly
                    self.record_post_pass_with_sampler(
                        device,
                        encoder,
                        &self.screen_hsb_pipeline,
                        &self.post_uniform_buffers[v_slot],
                        scratch,
                        scratch,
                        &self.mask_view,
                        &self.linear_sampler,
                        out_view,
                        wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    );
                    self.offscreen_holds_last_scene = false;
                    return Ok(());
                }
                // Pass 2 (V-blur + optional HSB): scratch -> src (`active_is_a` unchanged)
                self.record_post_pass_with_sampler(
                    device,
                    encoder,
                    &self.screen_hsb_pipeline,
                    &self.post_uniform_buffers[v_slot],
                    scratch,
                    scratch,
                    &self.mask_view,
                    &self.linear_sampler,
                    src,
                    wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                );
            } else {
                let hsb_uniforms = PostUniforms::blur_1d_with_hsb(
                    0,
                    render_scale,
                    [0.0, 0.0],
                    scene.screen_hsb_filter,
                    screen_hsb_mode,
                );
                let slot = post_slot;
                self.write_post_uniform(device, queue, slot, &hsb_uniforms);
                post_slot += 1;

                if let Some(out_view) = output_view
                    && !has_transition
                {
                    let src = if active_is_a {
                        &self.offscreen_a.view
                    } else {
                        &self.offscreen_b.view
                    };
                    self.record_post_pass(
                        device,
                        encoder,
                        &self.screen_hsb_pipeline,
                        &self.post_uniform_buffers[slot],
                        src,
                        src,
                        &self.mask_view,
                        out_view,
                        wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    );
                    self.offscreen_holds_last_scene = false;
                    return Ok(());
                }

                let (src, dst) = if active_is_a {
                    (&self.offscreen_a.view, &self.offscreen_b.view)
                } else {
                    (&self.offscreen_b.view, &self.offscreen_a.view)
                };
                self.record_post_pass(
                    device,
                    encoder,
                    &self.screen_hsb_pipeline,
                    &self.post_uniform_buffers[slot],
                    src,
                    src,
                    &self.mask_view,
                    dst,
                    wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                );
                active_is_a = !active_is_a;
            }
        }

        // Pre-transition composite is now materialized in `offscreen_a`/`offscreen_b`.
        self.last_active_is_a = active_is_a;
        self.offscreen_holds_last_scene = true;

        let Some(out_view) = output_view else {
            return Ok(());
        };

        if let Some(tr) = scene.transition.as_ref().filter(|_| has_transition) {
            if !self.textures.contains_key(&tr.captured) {
                return Err(RenderError::MissingTexture(format!("{:?}", tr.captured)));
            }
            if let TransitionKind::Mask { texture } = &tr.kind
                && !self.textures.contains_key(texture)
            {
                return Err(RenderError::MissingTexture(format!("{texture:?}")));
            }
            let tr_uniforms = PostUniforms {
                params: [
                    f32::from(tr.opacity) / 255.0,
                    tr.ink_offset,
                    if tr.black_backdrop { 1.0 } else { 0.0 },
                    1.0,
                ],
                ..PostUniforms::ZERO
            };
            let slot = post_slot;
            self.write_post_uniform(device, queue, slot, &tr_uniforms);
            let final_src = if active_is_a {
                &self.offscreen_a.view
            } else {
                &self.offscreen_b.view
            };
            let captured = &self.textures[&tr.captured];
            let (pipeline, mask_view) = match &tr.kind {
                TransitionKind::Fade => (&self.transition_fade_pipeline, &self.mask_view),
                TransitionKind::Mask { texture } => (
                    &self.transition_mask_pipeline,
                    &self.textures[texture].tiles[0].view,
                ),
            };
            self.record_post_pass(
                device,
                encoder,
                pipeline,
                &self.post_uniform_buffers[slot],
                final_src,
                &captured.tiles[0].view,
                mask_view,
                out_view,
                wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            );
        } else {
            let id_uniforms = PostUniforms::ZERO;
            let slot = post_slot;
            self.write_post_uniform(device, queue, slot, &id_uniforms);
            let final_src = if active_is_a {
                &self.offscreen_a.view
            } else {
                &self.offscreen_b.view
            };
            self.record_post_pass(
                device,
                encoder,
                &self.screen_tone_pipeline,
                &self.post_uniform_buffers[slot],
                final_src,
                final_src,
                &self.mask_view,
                out_view,
                wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            );
        }

        Ok(())
    }

    fn encode_screen_mask_ops(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        ops: &[ScreenMaskOp],
    ) -> Result<(), RenderError> {
        if ops
            .iter()
            .all(|op| matches!(op, ScreenMaskOp::Clear | ScreenMaskOp::Fill))
        {
            let mut next_mask = vec![0u8; self.viewport[0] as usize * self.viewport[1] as usize];
            for op in ops {
                match op {
                    ScreenMaskOp::Clear => next_mask.fill(0),
                    ScreenMaskOp::Fill => next_mask.fill(255),
                    _ => {}
                }
            }
            self.upload_screen_mask(queue, &next_mask)?;
            self.last_mask_ops = ops.to_vec();
            return Ok(());
        }

        // Only run GPU mask composition once every referenced mask image is uploaded.
        for op in ops {
            if let ScreenMaskOp::AndImage { texture, .. } | ScreenMaskOp::OrImage { texture, .. } =
                op
                && self.lookup_texture(texture).is_none()
            {
                return Ok(());
            }
        }

        // Reset mask to 0 (drawable), then replay ops in exact order onto `self.mask_view`.
        let mut initial_clear = Some(wgpu::Color {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        });
        for op in ops {
            match op {
                ScreenMaskOp::Clear => {
                    initial_clear = Some(wgpu::Color {
                        r: 0.0,
                        g: 0.0,
                        b: 0.0,
                        a: 1.0,
                    });
                }
                ScreenMaskOp::Fill => {
                    initial_clear = Some(wgpu::Color::WHITE);
                }
                ScreenMaskOp::AndImage {
                    texture,
                    x,
                    y,
                    centered,
                }
                | ScreenMaskOp::OrImage {
                    texture,
                    x,
                    y,
                    centered,
                } => {
                    let Some(tex) = self.lookup_texture(texture) else {
                        continue;
                    };
                    let ox = f64::from(*x)
                        - if *centered {
                            f64::from(tex.width / 2)
                        } else {
                            0.0
                        };
                    let oy = f64::from(*y)
                        - if *centered {
                            f64::from(tex.height / 2)
                        } else {
                            0.0
                        };
                    let pipeline = if matches!(op, ScreenMaskOp::AndImage { .. }) {
                        &self.mask_and_pipeline
                    } else {
                        &self.mask_or_pipeline
                    };
                    for tile in &tex.tiles {
                        let corners = QuadGeometry::Rect {
                            x: (ox + f64::from(tile.rect.x)) as f32,
                            y: (oy + f64::from(tile.rect.y)) as f32,
                            width: tile.rect.width as f32,
                            height: tile.rect.height as f32,
                        }
                        .to_corners(0.0);
                        let inst = QuadInstance {
                            c0: corners[0],
                            c1: corners[1],
                            c2: corners[2],
                            c3: corners[3],
                            uv_rect: UvRect::FULL.as_array(),
                            neg_tint_opacity: [1.0, 1.0, 1.0, 1.0],
                            pos_tint_mask: [0.0, 0.0, 0.0, 0.0],
                        };
                        let buf = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
                            label: Some("wolf mask quad instance"),
                            contents: bytemuck::bytes_of(&inst),
                            usage: wgpu::BufferUsages::VERTEX,
                        });
                        let load = match initial_clear.take() {
                            Some(c) => wgpu::LoadOp::Clear(c),
                            None => wgpu::LoadOp::Load,
                        };
                        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("wolf screen mask pass"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view: &self.mask_view,
                                depth_slice: None,
                                resolve_target: None,
                                ops: wgpu::Operations {
                                    load,
                                    store: wgpu::StoreOp::Store,
                                },
                            })],
                            depth_stencil_attachment: None,
                            timestamp_writes: None,
                            occlusion_query_set: None,
                            multiview_mask: None,
                        });
                        pass.set_pipeline(pipeline);
                        pass.set_bind_group(0, &self.mask_pass_scene_bind_group, &[]);
                        pass.set_bind_group(1, &tile.bind_group, &[]);
                        pass.set_vertex_buffer(0, buf.slice(..));
                        pass.draw(0..6, 0..1);
                    }
                }
            }
        }
        if let Some(c) = initial_clear {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("wolf screen mask clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.mask_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(c),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        }
        self.last_mask_ops = ops.to_vec();
        Ok(())
    }

    fn record_quad_pass(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target_view: &wgpu::TextureView,
        clear: Option<wgpu::Color>,
        batches: &[PlannedBatch],
    ) {
        let load = match clear {
            Some(c) => wgpu::LoadOp::Clear(c),
            None => wgpu::LoadOp::Load,
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("wolf quad pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target_view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        });

        if !batches.is_empty() {
            pass.set_bind_group(0, &self.scene_bind_group, &[]);
            pass.set_vertex_buffer(0, self.instance_buffer.slice(..));
            let mut last_pipeline: Option<(QuadPipelineKind, bool)> = None;
            for batch in batches {
                let pipe_key = (batch.pipeline, batch.fast_shader);
                if last_pipeline != Some(pipe_key) {
                    let pipeline = match batch.pipeline {
                        QuadPipelineKind::Normal if batch.fast_shader => &self.normal_fast_pipeline,
                        QuadPipelineKind::Normal => &self.normal_pipeline,
                        QuadPipelineKind::Add => &self.add_pipeline,
                        QuadPipelineKind::Sub => &self.sub_pipeline,
                        QuadPipelineKind::Multiply => &self.multiply_pipeline,
                        QuadPipelineKind::PositiveTint => &self.positive_tint_pipeline,
                    };
                    pass.set_pipeline(pipeline);
                    last_pipeline = Some(pipe_key);
                }
                let Some(entry) = batch
                    .baked_key
                    .as_ref()
                    .and_then(|bk| self.baked_filters.get(bk))
                    .or_else(|| self.lookup_texture(&batch.texture))
                else {
                    continue;
                };
                let tile = &entry.tiles[batch.tile_index];
                let tex_bg = if batch.linear_filter {
                    &tile.linear_bind_group
                } else {
                    &tile.bind_group
                };
                pass.set_bind_group(1, tex_bg, &[]);
                pass.draw(
                    0..6,
                    batch.instance_start..batch.instance_start + batch.instance_count,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_post_pass(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        pipeline: &wgpu::RenderPipeline,
        uniform_buf: &wgpu::Buffer,
        primary_view: &wgpu::TextureView,
        secondary_view: &wgpu::TextureView,
        mask_view: &wgpu::TextureView,
        output_view: &wgpu::TextureView,
        load: wgpu::LoadOp<wgpu::Color>,
    ) {
        self.record_post_pass_with_sampler(
            device,
            encoder,
            pipeline,
            uniform_buf,
            primary_view,
            secondary_view,
            mask_view,
            &self.nearest_sampler,
            output_view,
            load,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn record_post_pass_with_sampler(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        pipeline: &wgpu::RenderPipeline,
        uniform_buf: &wgpu::Buffer,
        primary_view: &wgpu::TextureView,
        secondary_view: &wgpu::TextureView,
        mask_view: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
        output_view: &wgpu::TextureView,
        load: wgpu::LoadOp<wgpu::Color>,
    ) {
        record_post_pass_raw(
            device,
            encoder,
            &self.post_bind_group_layout,
            pipeline,
            uniform_buf,
            primary_view,
            secondary_view,
            mask_view,
            sampler,
            output_view,
            load,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn record_post_pass_raw(
    device: &wgpu::Device,
    encoder: &mut wgpu::CommandEncoder,
    layout: &wgpu::BindGroupLayout,
    pipeline: &wgpu::RenderPipeline,
    uniform_buf: &wgpu::Buffer,
    primary_view: &wgpu::TextureView,
    secondary_view: &wgpu::TextureView,
    mask_view: &wgpu::TextureView,
    sampler: &wgpu::Sampler,
    output_view: &wgpu::TextureView,
    load: wgpu::LoadOp<wgpu::Color>,
) {
    let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("wolf post pass bind group"),
        layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: uniform_buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(primary_view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(secondary_view),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::TextureView(mask_view),
            },
            wgpu::BindGroupEntry {
                binding: 4,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
        ],
    });
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        label: Some("wolf post pass"),
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: output_view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu::Operations {
                load,
                store: wgpu::StoreOp::Store,
            },
        })],
        depth_stencil_attachment: None,
        timestamp_writes: None,
        occlusion_query_set: None,
        multiview_mask: None,
    });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, &bg, &[]);
    pass.draw(0..3, 0..1);
}

fn write_post_uniform_buf(
    buffers: &mut Vec<wgpu::Buffer>,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    slot: usize,
    uniforms: &PostUniforms,
) {
    while buffers.len() <= slot {
        buffers.push(create_post_uniform_buffer(device));
    }
    queue.write_buffer(&buffers[slot], 0, bytemuck::bytes_of(uniforms));
}

fn create_baked_render_target(
    device: &wgpu::Device,
    width: u32,
    height: u32,
    label: &str,
) -> RenderTarget {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: width.max(1),
            height: height.max(1),
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    RenderTarget { texture, view }
}

fn create_post_uniform_buffer(device: &wgpu::Device) -> wgpu::Buffer {
    device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("wolf post pass uniforms"),
        size: std::mem::size_of::<PostUniforms>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn fnv1a_hash_bytes(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn create_quad_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    fs_entry: &str,
    format: wgpu::TextureFormat,
    blend: wgpu::BlendState,
    label: &str,
) -> wgpu::RenderPipeline {
    let attributes = wgpu::vertex_attr_array![
        0 => Float32x2,
        1 => Float32x2,
        2 => Float32x2,
        3 => Float32x2,
        4 => Float32x4,
        5 => Float32x4,
        6 => Float32x4,
    ];
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: std::mem::size_of::<QuadInstance>() as u64,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &attributes,
            })],
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            cull_mode: None,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(fs_entry),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(blend),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn create_post_pipeline(
    device: &wgpu::Device,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    fs_entry: &str,
    format: wgpu::TextureFormat,
    blend: Option<wgpu::BlendState>,
    label: &str,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_fullscreen"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleList,
            cull_mode: None,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some(fs_entry),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn create_render_target(
    device: &wgpu::Device,
    format: wgpu::TextureFormat,
    viewport: [u32; 2],
    label: &str,
) -> RenderTarget {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: viewport[0],
            height: viewport[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    RenderTarget { texture, view }
}

fn create_mask_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    viewport: [u32; 2],
) -> (wgpu::Texture, wgpu::TextureView) {
    let texture = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("wolf screen mask"),
        size: wgpu::Extent3d {
            width: viewport[0],
            height: viewport[1],
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let zero = vec![0u8; viewport[0] as usize * viewport[1] as usize * 4];
    queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &zero,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(viewport[0] * 4),
            rows_per_image: Some(viewport[1]),
        },
        wgpu::Extent3d {
            width: viewport[0],
            height: viewport[1],
            depth_or_array_layers: 1,
        },
    );
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    (texture, view)
}

#[cfg(test)]
mod tests;

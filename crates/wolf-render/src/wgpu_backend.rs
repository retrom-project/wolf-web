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

use crate::software::SoftwareTexture;
use crate::RenderError;
use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use wgpu::util::DeviceExt;
use wolf_core::render_scene::{
    BlendMode, DrawQuad, DynamicRgbaImage, GradientSpec, QuadFilter, QuadGeometry, RenderScene,
    ScreenMaskOp, TextureRef, TransitionKind, UvRect,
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

/// Per-quad instance buffer element matching `QuadInstance` in `quad.wgsl`.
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
    /// `[hue_deg (-180..=180), sat_delta (-255..=255), light_delta (-255..=255), packed_flags]`
    /// where `packed_flags = blur_radius(0..=16) | (hue_lock ? 32 : 0) | (invert ? 64 : 0) | (has_level ? 128 : 0)`.
    pub filter_hsb_blur: [f32; 4],
    /// Normalized `[min, max, after_min, after_max]` in `0.0..=1.0` for `290[pic] 0x1A0` Level Correction.
    pub filter_level: [f32; 4],
}

impl QuadInstance {
    /// Neutral `filter_level` (`[0, 255, 0, 255]` normalized).
    pub const NEUTRAL_LEVEL: [f32; 4] = [0.0, 1.0, 0.0, 1.0];

    /// Converts a [`DrawQuad`] into GPU instance vertex data (neutral filter).
    pub fn from_draw_quad(quad: &DrawQuad) -> Self {
        Self::from_draw_quad_filtered(quad, None)
    }

    /// Converts a [`DrawQuad`] and optional [`QuadFilter`] into GPU instance vertex data (`HueType=0`).
    pub fn from_draw_quad_filtered(quad: &DrawQuad, filter: Option<QuadFilter>) -> Self {
        Self::from_draw_quad_filtered_mode(quad, filter, false)
    }

    /// Converts a [`DrawQuad`], optional [`QuadFilter`], and DxLib `hue_lock` (`HueType=1`) flag
    /// into GPU instance vertex data (packs `hue_lock` as `+32.0` in `filter_hsb_blur[3]`).
    pub fn from_draw_quad_filtered_mode(
        quad: &DrawQuad,
        filter: Option<QuadFilter>,
        hue_lock: bool,
    ) -> Self {
        Self::from_draw_quad_geometry(quad, quad.geometry, filter, hue_lock)
    }

    /// Variant of [`Self::from_draw_quad_filtered_mode`] using an already-transformed
    /// [`QuadGeometry`] without cloning [`DrawQuad`].
    pub fn from_draw_quad_geometry(
        quad: &DrawQuad,
        geometry: QuadGeometry,
        filter: Option<QuadFilter>,
        hue_lock: bool,
    ) -> Self {
        Self::from_draw_quad_full(quad, geometry, filter, hue_lock, None, false)
    }

    /// Full variant packing HSB, blur, `HueType=1` lock (`+32`), `290[pic] 0x180` invert (`+64`),
    /// and `290[pic] 0x1A0` level correction (`+128` + normalized `filter_level`).
    pub fn from_draw_quad_full(
        quad: &DrawQuad,
        geometry: QuadGeometry,
        filter: Option<QuadFilter>,
        hue_lock: bool,
        level: Option<[u8; 4]>,
        invert: bool,
    ) -> Self {
        let corners = geometry.to_corners(quad.rotation);
        let neg = quad.negative_tint_factors();
        let pos = quad.positive_tint_factors();
        let active_level = level.filter(|&l| l != [0, 255, 0, 255]);
        let mut flags = 0u32;
        let (h, s, b) = match filter {
            Some(f) if hue_lock || !f.is_neutral() => {
                flags |= u32::from(f.blur_radius.min(16));
                (f.hsb[0], f.hsb[1], f.hsb[2])
            }
            _ => (0.0, 0.0, 0.0),
        };
        if hue_lock {
            flags |= 32;
        }
        if invert {
            flags |= 64;
        }
        let filter_level = match active_level {
            Some(l) => {
                flags |= 128;
                [
                    f32::from(l[0]) / 255.0,
                    f32::from(l[1]) / 255.0,
                    f32::from(l[2]) / 255.0,
                    f32::from(l[3]) / 255.0,
                ]
            }
            None => Self::NEUTRAL_LEVEL,
        };
        Self {
            c0: corners[0],
            c1: corners[1],
            c2: corners[2],
            c3: corners[3],
            uv_rect: quad.uv.as_array(),
            neg_tint_opacity: [neg[0], neg[1], neg[2], f32::from(quad.opacity) / 255.0],
            pos_tint_mask: [pos[0], pos[1], pos[2], if quad.masked { 1.0 } else { 0.0 }],
            filter_hsb_blur: [h, s, b, flags as f32],
            filter_level,
        }
    }
}

/// Full-screen post-processing uniform buffer matching `PostUniforms` in `post.wgsl`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct PostUniforms {
    pub tone_rgb: [f32; 4],
    pub flash_rgba: [f32; 4],
    /// `[opacity, tr_ink_offset, black_backdrop, zoom_factor]`
    pub params: [f32; 4],
    /// `[zoom_center_u, zoom_center_v, shake_u, shake_v]`
    pub zoom_shake: [f32; 4],
    /// `[hue_deg, sat_delta, light_delta, active_flag]`
    pub hsb: [f32; 4],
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
    let top_x = f64::from(corners[0][0]) + (f64::from(corners[1][0]) - f64::from(corners[0][0])) * s;
    let top_y = f64::from(corners[0][1]) + (f64::from(corners[1][1]) - f64::from(corners[0][1])) * s;
    let bot_x = f64::from(corners[3][0]) + (f64::from(corners[2][0]) - f64::from(corners[3][0])) * s;
    let bot_y = f64::from(corners[3][1]) + (f64::from(corners[2][1]) - f64::from(corners[3][1])) * s;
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
    /// Tile index inside [`GpuTextureEntry::tiles`] (`0` for all non-tiled textures).
    pub tile_index: usize,
    pub pipeline: QuadPipelineKind,
    pub instance_start: u32,
    pub instance_count: u32,
    /// `true` when sampling a strictly downscaled full-UV high-res picture with bilinear filtering
    /// (keeping pixel-art tiles, sprites, 9-slice/atlas sub-rects, and 1:1 / upscaled art crisp `Nearest`).
    pub linear_filter: bool,
    /// `true` when this `Normal` batch has no screen-masking and no HSB/blur filter so it can
    /// execute on the lightweight `fs_normal_fast` pipeline (no `discard`, no `mask_tex` fetch).
    pub fast_shader: bool,
}

/// Flattens an ordered slice of [`DrawQuad`]s into GPU [`QuadInstance`]s and [`PlannedBatch`]es.
///
/// Consecutive quads without positive RGB tint sharing `(texture, blend)` are merged into a
/// single instanced draw call. Any quad with positive RGB tint emits its Pass-1 draw followed
/// immediately by its Pass-2 additive tint draw so overlapping sprites obey exact DxLib order.
pub fn plan_draw_batches(quads: &[DrawQuad]) -> (Vec<QuadInstance>, Vec<PlannedBatch>) {
    plan_draw_batches_with_filters(quads, &BTreeMap::new())
}

/// Flattens [`DrawQuad`]s into [`QuadInstance`]s and [`PlannedBatch`]es, populating per-instance
/// [`QuadFilter`] HSB/blur parameters from `picture_filters` (`RenderScene::picture_filters`).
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
    let empty_invert = BTreeSet::new();
    let empty_level = BTreeMap::new();
    let opts = BatchPlanOptions {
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
/// honoring HSB, blur, hue-lock, color invert (`0x180`), level correction (`0x1A0`),
/// `smooth_scaling` (`cfg[18]`/`Sys[140]`), and `map_smooth_zoom` (`Sys[122]`).
pub fn plan_draw_batches_for_scene(scene: &RenderScene) -> (Vec<QuadInstance>, Vec<PlannedBatch>) {
    let opts = BatchPlanOptions::from_scene(scene);
    plan_draw_batches_full(&scene.quads, &opts, |_| None)
}

struct BatchPlanOptions<'a> {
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
    tex_info: impl Fn(&TextureRef) -> Option<([u32; 2], &'a [TextureTileRect])>,
) -> (Vec<QuadInstance>, Vec<PlannedBatch>) {
    let mut instances = Vec::with_capacity(quads.len());
    let refs: Vec<(&DrawQuad, QuadGeometry)> = quads.iter().map(|q| (q, q.geometry)).collect();
    let batches = plan_draw_batches_refs_into(&refs, opts, tex_info, &mut instances);
    (instances, batches)
}

fn plan_draw_batches_refs_into<'a>(
    quads: &[(&DrawQuad, QuadGeometry)],
    opts: &BatchPlanOptions<'_>,
    tex_info: impl Fn(&TextureRef) -> Option<([u32; 2], &'a [TextureTileRect])>,
    instances: &mut Vec<QuadInstance>,
) -> Vec<PlannedBatch> {
    instances.reserve(quads.len());
    let mut batches: Vec<PlannedBatch> = Vec::new();

    for &(quad, geometry) in quads {
        if quad.opacity == 0 {
            continue;
        }
        let pic_id = quad.layer.picture_id();
        let hue_lock = pic_id.is_some_and(|id| opts.picture_hsb_hue_lock.contains(&id));
        let filter = pic_id
            .and_then(|id| opts.picture_filters.get(&id).copied())
            .filter(|f| hue_lock || !f.is_neutral());
        let invert = pic_id.is_some_and(|id| opts.picture_invert.contains(&id));
        let level = pic_id
            .and_then(|id| opts.picture_level.get(&id).copied())
            .filter(|&l| l != [0, 255, 0, 255]);
        let info = tex_info(&quad.texture);
        let linear_filter = if (quad.layer.is_map_pass() && opts.map_zoomed && opts.map_smooth_zoom)
            || (pic_id.is_some() && opts.smooth_scaling)
        {
            !matches!(quad.texture, TextureRef::SolidWhite)
        } else {
            info.is_some_and(|(dims, _)| {
                should_use_linear_filter_geom(quad, geometry, dims, opts.render_scale)
            })
        };
        let base_inst =
            QuadInstance::from_draw_quad_full(quad, geometry, filter, hue_lock, level, invert);
        let pass1 = QuadPipelineKind::from(quad.blend);
        let fast_shader = pass1 == QuadPipelineKind::Normal
            && !quad.masked
            && filter.is_none()
            && !hue_lock
            && !invert
            && level.is_none();
        let has_pos_tint = quad.has_positive_tint();

        let mut push_piece = |tile_index: usize, inst: QuadInstance| {
            let idx = instances.len() as u32;
            instances.push(inst);
            if has_pos_tint {
                batches.push(PlannedBatch {
                    texture: quad.texture.clone(),
                    tile_index,
                    pipeline: pass1,
                    instance_start: idx,
                    instance_count: 1,
                    linear_filter,
                    fast_shader,
                });
                batches.push(PlannedBatch {
                    texture: quad.texture.clone(),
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
                    && b.tile_index == tile_index
                    && b.linear_filter == linear_filter
                    && b.fast_shader == fast_shader
                    && b.instance_start + b.instance_count == idx
            }) {
                last.instance_count += 1;
            } else {
                batches.push(PlannedBatch {
                    texture: quad.texture.clone(),
                    tile_index,
                    pipeline: pass1,
                    instance_start: idx,
                    instance_count: 1,
                    linear_filter,
                    fast_shader,
                });
            }
        };

        if let Some((dims, tiles)) = info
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

    // Post-processing pipelines
    screen_tone_pipeline: wgpu::RenderPipeline,
    screen_flash_pipeline: wgpu::RenderPipeline,
    screen_hsb_pipeline: wgpu::RenderPipeline,
    zoom_blit_pipeline: wgpu::RenderPipeline,
    transition_fade_pipeline: wgpu::RenderPipeline,
    transition_mask_pipeline: wgpu::RenderPipeline,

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
    /// Tracks which offscreen render target (`offscreen_a` vs `offscreen_b`) holds the most
    /// recently encoded complete scene prior to transition overlay, for `capture_current_offscreen`.
    last_active_is_a: bool,
    /// `true` when `offscreen_a`/`offscreen_b` holds the most recently encoded scene; `false`
    /// after direct-to-surface fast-path frames until materialized via [`Self::encode_scene_offscreen_only`].
    offscreen_holds_last_scene: bool,

    // Texture cache & screen mask tracking
    textures: BTreeMap<TextureRef, GpuTextureEntry>,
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
                                std::mem::size_of::<SceneUniforms>() as u64,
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
                                std::mem::size_of::<PostUniforms>() as u64,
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
        let post_uniform_buffers = (0..4)
            .map(|_| create_post_uniform_buffer(device))
            .collect();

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
            screen_hsb_pipeline,
            zoom_blit_pipeline,
            transition_fade_pipeline,
            transition_mask_pipeline,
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
            last_active_is_a: true,
            offscreen_holds_last_scene: false,
            textures: BTreeMap::new(),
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
        self.last_active_is_a = true;
        self.offscreen_holds_last_scene = false;
        self.last_mask_ops.clear();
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
            if let Some(existing) = reusable {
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
        self.textures.insert(
            key,
            GpuTextureEntry {
                width,
                height,
                tile_rects,
                tiles,
            },
        );
    }

    /// Evicts any cached GPU video texture belonging to `picture_id`.
    pub fn remove_video_texture(&mut self, picture_id: i32) {
        self.textures
            .retain(|k, _| !matches!(k, TextureRef::Video { picture_id: pid, .. } if *pid == picture_id));
    }

    /// Evicts all cached GPU video textures (e.g., on `ReturnToTitle`).
    pub fn clear_video_textures(&mut self) {
        self.textures
            .retain(|k, _| !matches!(k, TextureRef::Video { .. }));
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
        self.dynamic_hashes
            .retain(|image_id, _| dynamic_images.contains_key(image_id));
        for (&image_id, img) in dynamic_images {
            let expected = (img.width as usize)
                .checked_mul(img.height as usize)
                .and_then(|n| n.checked_mul(4))
                .ok_or_else(|| RenderError::InvalidDimensions("dynamic image size overflow".into()))?;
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
    pub fn upload_screen_mask(&mut self, queue: &wgpu::Queue, mask_r8: &[u8]) -> Result<(), RenderError> {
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
        self.textures.insert(
            key,
            GpuTextureEntry {
                width: w,
                height: h,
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

    /// Returns cached texture dimensions if uploaded.
    pub fn texture_dimensions(&self, key: &TextureRef) -> Option<[u32; 2]> {
        self.textures.get(key).map(|t| [t.width, t.height])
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
        while self.post_uniform_buffers.len() <= slot {
            self.post_uniform_buffers
                .push(create_post_uniform_buffer(device));
        }
        queue.write_buffer(
            &self.post_uniform_buffers[slot],
            0,
            bytemuck::bytes_of(uniforms),
        );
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
                self.textures
                    .get(key)
                    .map(|t| ([t.width, t.height], t.tile_rects.as_slice()))
            },
            all_instances,
        );
        for batch in &batches {
            if !self.textures.contains_key(&batch.texture) {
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
        let has_tone = scene.screen_tone[0] != 0
            || scene.screen_tone[1] != 0
            || scene.screen_tone[2] != 0;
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
        let mut post_slot = 0usize;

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
            let map_post_uniforms = PostUniforms {
                tone_rgb: [0.0; 4],
                flash_rgba: [0.0; 4],
                params: [
                    f32::from(scene.map_blur_radius.min(16)),
                    render_scale as f32,
                    0.0,
                    1.0,
                ],
                zoom_shake: [0.0; 4],
                hsb: [
                    scene.map_hsb_filter[0],
                    scene.map_hsb_filter[1],
                    scene.map_hsb_filter[2],
                    map_hsb_mode,
                ],
            };
            let map_uniform_slot = post_slot;
            if segments.iter().any(|(is_map, _)| *is_map) {
                self.write_post_uniform(device, queue, map_uniform_slot, &map_post_uniforms);
                post_slot += 1;
            }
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
                    self.record_post_pass(
                        device,
                        encoder,
                        &self.zoom_blit_pipeline,
                        &self.post_uniform_buffers[map_uniform_slot],
                        &self.map_target.view,
                        &self.map_target.view,
                        &self.mask_view,
                        stage1_target,
                        load_op,
                    );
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
                flash_rgba: [0.0; 4],
                params: [0.0, 0.0, 0.0, 1.0],
                zoom_shake: [0.0; 4],
                hsb: [0.0; 4],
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
                tone_rgb: [0.0; 4],
                flash_rgba: [
                    f32::from(flash.rgb[0]) / 255.0,
                    f32::from(flash.rgb[1]) / 255.0,
                    f32::from(flash.rgb[2]) / 255.0,
                    f32::from(flash.alpha) / 255.0,
                ],
                params: [0.0, 0.0, 0.0, 1.0],
                zoom_shake: [0.0; 4],
                hsb: [0.0; 4],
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

        // Stage 5: full-screen HSB (`290` `0x102`/`0x112`) and/or blur (`290` `0x122`).
        if has_screen_filter {
            let screen_hsb_mode = if !has_screen_hsb {
                0.0
            } else if scene.screen_hsb_hue_lock {
                2.0
            } else {
                1.0
            };
            let hsb_uniforms = PostUniforms {
                tone_rgb: [0.0; 4],
                flash_rgba: [0.0; 4],
                params: [
                    f32::from(scene.screen_blur_radius.min(16)),
                    render_scale as f32,
                    0.0,
                    1.0,
                ],
                zoom_shake: [0.0; 4],
                hsb: [
                    scene.screen_hsb_filter[0],
                    scene.screen_hsb_filter[1],
                    scene.screen_hsb_filter[2],
                    screen_hsb_mode,
                ],
            };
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
                tone_rgb: [0.0; 4],
                flash_rgba: [0.0; 4],
                params: [
                    f32::from(tr.opacity) / 255.0,
                    tr.ink_offset,
                    if tr.black_backdrop { 1.0 } else { 0.0 },
                    1.0,
                ],
                zoom_shake: [0.0; 4],
                hsb: [0.0; 4],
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
            let id_uniforms = PostUniforms {
                tone_rgb: [0.0; 4],
                flash_rgba: [0.0; 4],
                params: [0.0, 0.0, 0.0, 1.0],
                zoom_shake: [0.0; 4],
                hsb: [0.0; 4],
            };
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
                && !self.textures.contains_key(texture)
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
                    let tex = &self.textures[texture];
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
                            filter_hsb_blur: [0.0; 4],
                            filter_level: QuadInstance::NEUTRAL_LEVEL,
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
                let tile = &self.textures[&batch.texture].tiles[batch.tile_index];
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
        let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("wolf post pass bind group"),
            layout: &self.post_bind_group_layout,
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
                    resource: wgpu::BindingResource::Sampler(&self.nearest_sampler),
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
        7 => Float32x4,
        8 => Float32x4,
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
mod tests {
    use super::*;
    use wolf_core::render_scene::{QuadGeometry, RenderLayer, UvRect};

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn wgsl_shaders_validate_with_strict_portable_naga_capabilities() {
        for (name, source) in [("quad.wgsl", QUAD_WGSL), ("post.wgsl", POST_WGSL)] {
            let module = naga::front::wgsl::parse_str(source)
                .unwrap_or_else(|e| panic!("failed to parse {name}: {e}"));
            naga::valid::Validator::new(
                naga::valid::ValidationFlags::all(),
                naga::valid::Capabilities::empty(),
            )
            .validate(&module)
            .unwrap_or_else(|e| panic!("failed to validate {name}: {e}"));
        }
        assert_eq!(std::mem::size_of::<SceneUniforms>(), 32);
        assert_eq!(std::mem::size_of::<QuadInstance>(), 112);
        assert_eq!(std::mem::size_of::<PostUniforms>(), 80);
    }

    #[test]
    fn draw_batch_planner_merges_plain_quads_and_splits_two_pass_positive_tint() {
        let make = |tex: &str, blend: BlendMode, tint: [i16; 3]| DrawQuad {
            layer: RenderLayer::MapPicture(1),
            texture: TextureRef::ImagePath(tex.into()),
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 10.0,
                height: 10.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: tint,
            blend,
            masked: false,
        };
        let quads = vec![
            make("a.png", BlendMode::Normal, [0, 0, 0]),
            make("a.png", BlendMode::Normal, [-40, 0, 0]),
            make("a.png", BlendMode::Multiply, [50, -20, 0]),
            make("a.png", BlendMode::Normal, [0, 0, 0]),
        ];
        let (instances, batches) = plan_draw_batches(&quads);
        assert_eq!(instances.len(), 4);
        assert_eq!(batches.len(), 4);
        assert_eq!(batches[0].pipeline, QuadPipelineKind::Normal);
        assert_eq!((batches[0].instance_start, batches[0].instance_count), (0, 2));
        // Positive-tinted Multiply quad emits Pass 1 Multiply then Pass 2 PositiveTint
        assert_eq!(batches[1].pipeline, QuadPipelineKind::Multiply);
        assert_eq!((batches[1].instance_start, batches[1].instance_count), (2, 1));
        assert_eq!(batches[2].pipeline, QuadPipelineKind::PositiveTint);
        assert_eq!((batches[2].instance_start, batches[2].instance_count), (2, 1));
        assert_eq!(batches[3].pipeline, QuadPipelineKind::Normal);
        assert_eq!((batches[3].instance_start, batches[3].instance_count), (3, 1));
    }

    #[test]
    fn plan_draw_batches_with_filters_populates_instance_hsb_and_blur() {
        let mut filters = BTreeMap::new();
        filters.insert(
            65_000,
            QuadFilter {
                hsb: [-50.0, -255.0, -100.0],
                blur_radius: 5,
            },
        );
        let quads = vec![
            DrawQuad {
                layer: RenderLayer::MapPicture(65_000),
                texture: TextureRef::ImagePath("portrait.png".into()),
                uv: UvRect::FULL,
                geometry: QuadGeometry::Rect {
                    x: 0.0,
                    y: 0.0,
                    width: 64.0,
                    height: 64.0,
                },
                rotation: 0.0,
                opacity: 255,
                rgb_tint: [0, 0, 0],
                blend: BlendMode::Normal,
                masked: false,
            },
            DrawQuad {
                layer: RenderLayer::MapPicture(65_001),
                texture: TextureRef::ImagePath("portrait.png".into()),
                uv: UvRect::FULL,
                geometry: QuadGeometry::Rect {
                    x: 64.0,
                    y: 0.0,
                    width: 64.0,
                    height: 64.0,
                },
                rotation: 0.0,
                opacity: 255,
                rgb_tint: [0, 0, 0],
                blend: BlendMode::Normal,
                masked: false,
            },
        ];
        let (instances, batches) = plan_draw_batches_with_filters(&quads, &filters);
        assert_eq!(instances.len(), 2);
        // Filtered quad routes to full `fs_normal`, plain quad routes to `fs_normal_fast`.
        assert_eq!(batches.len(), 2);
        assert!(!batches[0].fast_shader);
        assert!(batches[1].fast_shader);
        assert_eq!(instances[0].filter_hsb_blur, [-50.0, -255.0, -100.0, 5.0]);
        assert_eq!(instances[1].filter_hsb_blur, [0.0, 0.0, 0.0, 0.0]);

        // HueType=1 (`hue_lock`) packs +32.0 into `filter_hsb_blur[3]` and stays active even at `[0,0,0]`!
        let mut locks = BTreeSet::new();
        locks.insert(65_000);
        locks.insert(65_001);
        let (locked_instances, locked_batches) =
            plan_draw_batches_with_filters_and_locks(&quads, &filters, &locks);
        assert_eq!(locked_batches.len(), 1);
        assert!(!locked_batches[0].fast_shader);
        assert_eq!(locked_instances[0].filter_hsb_blur, [-50.0, -255.0, -100.0, 37.0]);
        assert_eq!(locked_instances[1].filter_hsb_blur, [0.0, 0.0, 0.0, 32.0]);
    }

    #[test]
    fn linear_filter_selects_only_strictly_downscaled_full_uv_pictures() {
        let make_quad = |layer: RenderLayer, tex: TextureRef, uv: UvRect, w: f32, h: f32| DrawQuad {
            layer,
            texture: tex,
            uv,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: w,
                height: h,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        };
        let img = TextureRef::ImagePath("Picture/still.png".into());
        // 1. 640x480 Title.jpg drawn into 320x240 logical at render_scale=2 -> 640x480 physical (1:1 -> Nearest!)
        assert!(!should_use_linear_filter(
            &make_quad(RenderLayer::UiPicture(1), img.clone(), UvRect::FULL, 320.0, 240.0),
            [640, 480],
            2,
        ));
        // 2. 2000x1500 CG drawn into 320x240 logical at render_scale=2 -> 640x480 physical (downscaled -> Linear!)
        assert!(should_use_linear_filter(
            &make_quad(RenderLayer::UiPicture(1), img.clone(), UvRect::FULL, 320.0, 240.0),
            [2000, 1500],
            2,
        ));
        // 3. Sub-rect UV (sprite sheet / 9-slice) -> ALWAYS Nearest even when downscaled!
        assert!(!should_use_linear_filter(
            &make_quad(
                RenderLayer::UiPicture(1),
                img.clone(),
                UvRect { u_min: 0.0, v_min: 0.0, u_max: 0.5, v_max: 1.0 },
                100.0,
                100.0,
            ),
            [2000, 1500],
            2,
        ));
        // 4. Map tile / actor -> ALWAYS Nearest!
        assert!(!should_use_linear_filter(
            &make_quad(RenderLayer::MapTilePriority0, img, UvRect::FULL, 16.0, 16.0),
            [256, 256],
            2,
        ));
        // 5. DynamicText -> ALWAYS Nearest (1:1 at render_scale)!
        assert!(!should_use_linear_filter(
            &make_quad(
                RenderLayer::UiPicture(2),
                TextureRef::DynamicText { picture_id: 2, revision: 1 },
                UvRect::FULL,
                100.0,
                20.0,
            ),
            [200, 40],
            2,
        ));
    }

    #[test]
    fn wave9_virtual_tiled_texture_splits_oversized_strips_and_remaps_quads_seamlessly() {
        // 1. Single-tile fast path for normal textures
        assert_eq!(
            compute_texture_tiles(1024, 768, 4096),
            vec![TextureTileRect {
                x: 0,
                y: 0,
                width: 1024,
                height: 768
            }]
        );

        // 2. Vertical tileset (`320×14640` @ `8192` WebGPU/WebGL2 limit -> 2 tiles)
        let tall_tiles = compute_texture_tiles(320, 14_640, 8192);
        assert_eq!(
            tall_tiles,
            vec![
                TextureTileRect {
                    x: 0,
                    y: 0,
                    width: 320,
                    height: 8192
                },
                TextureTileRect {
                    x: 0,
                    y: 8192,
                    width: 320,
                    height: 6448
                },
            ]
        );
        // Tile purely in bottom half (`y=12000..12032`) maps exclusively to tile 1 with exact local V!
        let bottom_tile_uv = UvRect {
            u_min: 0.0,
            v_min: 12_000.0 / 14_640.0,
            u_max: 32.0 / 320.0,
            v_max: 12_032.0 / 14_640.0,
        };
        let corners = QuadGeometry::Rect {
            x: 64.0,
            y: 96.0,
            width: 32.0,
            height: 32.0,
        }
        .to_corners(0.0);
        let pieces = split_quad_across_tiles(corners, bottom_tile_uv, [320, 14_640], &tall_tiles);
        assert_eq!(pieces.len(), 1);
        assert_eq!(pieces[0].0, 1);
        assert_eq!(pieces[0].1, corners);
        assert!((pieces[0].2.v_min - (12_000.0 - 8192.0) / 6448.0).abs() < 1e-5);
        assert!((pieces[0].2.v_max - (12_032.0 - 8192.0) / 6448.0).abs() < 1e-5);

        // 3. Horizontal strip (`12800×960` @ `8192` -> 2 tiles) straddling `x=8192` seamlessly!
        let wide_tiles = compute_texture_tiles(12_800, 960, 8192);
        assert_eq!(
            wide_tiles,
            vec![
                TextureTileRect {
                    x: 0,
                    y: 0,
                    width: 8192,
                    height: 960
                },
                TextureTileRect {
                    x: 8192,
                    y: 0,
                    width: 4608,
                    height: 960
                },
            ]
        );
        let straddle_uv = UvRect {
            u_min: 8000.0 / 12_800.0,
            v_min: 0.0,
            u_max: 8400.0 / 12_800.0,
            v_max: 1.0,
        };
        let straddle_corners = QuadGeometry::Rect {
            x: 100.0,
            y: 20.0,
            width: 400.0,
            height: 96.0,
        }
        .to_corners(0.0);
        let wide_pieces =
            split_quad_across_tiles(straddle_corners, straddle_uv, [12_800, 960], &wide_tiles);
        assert_eq!(wide_pieces.len(), 2);
        // Piece 0 covers `x=[100..292]` (192 px on tile 0), Piece 1 covers `x=[292..500]` (208 px on tile 1).
        assert_eq!(wide_pieces[0].0, 0);
        assert!((wide_pieces[0].1[0][0] - 100.0).abs() < 1e-3);
        assert!((wide_pieces[0].1[1][0] - 292.0).abs() < 1e-3);
        assert!((wide_pieces[0].2.u_max - 1.0).abs() < 1e-5);
        assert_eq!(wide_pieces[1].0, 1);
        assert!((wide_pieces[1].1[0][0] - 292.0).abs() < 1e-3);
        assert!((wide_pieces[1].1[1][0] - 500.0).abs() < 1e-3);
        assert!(wide_pieces[1].2.u_min.abs() < 1e-5);

        // 4. 2D grid (`5760×3840` @ `4096` -> 2×1 tiles) with mirrored UVs (`u_min > u_max`) & batch planning
        let cg_tiles = compute_texture_tiles(5760, 3840, 4096);
        assert_eq!(cg_tiles.len(), 2);
        let mirrored_quad = DrawQuad {
            layer: RenderLayer::UiPicture(1),
            texture: TextureRef::ImagePath("Picture/oversized.png".into()),
            uv: UvRect {
                u_min: 1.0,
                v_min: 0.0,
                u_max: 0.0,
                v_max: 1.0,
            },
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 576.0,
                height: 384.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        };
        let empty_filters = BTreeMap::new();
        let empty_locks = BTreeSet::new();
        let empty_invert = BTreeSet::new();
        let empty_level = BTreeMap::new();
        let opts = BatchPlanOptions {
            picture_filters: &empty_filters,
            picture_hsb_hue_lock: &empty_locks,
            picture_invert: &empty_invert,
            picture_level: &empty_level,
            render_scale: 1,
            smooth_scaling: false,
            map_smooth_zoom: false,
            map_zoomed: false,
        };
        let (insts, batches) = plan_draw_batches_full(
            &[mirrored_quad],
            &opts,
            |_| Some(([5760, 3840], cg_tiles.as_slice())),
        );
        assert_eq!(insts.len(), 2);
        assert_eq!(batches.len(), 2);
        // Mirrored: tile 0 `[0..4096]` appears on the RIGHT (`x=166.4..576.0`) with flipped U `1.0 -> 0.0`,
        // tile 1 `[4096..5760]` appears on the LEFT (`x=0.0..166.4`) with flipped U `1.0 -> 0.0`!
        let b0 = batches.iter().find(|b| b.tile_index == 0).unwrap();
        let b1 = batches.iter().find(|b| b.tile_index == 1).unwrap();
        let i0 = insts[b0.instance_start as usize];
        let i1 = insts[b1.instance_start as usize];
        assert!((i1.c0[0] - 0.0).abs() < 1e-3);
        assert!((i1.c1[0] - 166.4).abs() < 1e-2);
        assert!((i1.uv_rect[0] - 1.0).abs() < 1e-5);
        assert!(i1.uv_rect[2].abs() < 1e-5);
        assert!((i0.c0[0] - 166.4).abs() < 1e-2);
        assert!((i0.c1[0] - 576.0).abs() < 1e-2);
        assert!((i0.uv_rect[0] - 1.0).abs() < 1e-5);
        assert!(i0.uv_rect[2].abs() < 1e-5);

        // 5. Pixel extraction copies exact tile sub-rectangle without bleeding rows.
        let mut src = vec![0u8; 6 * 4 * 4];
        for y in 0..4u8 {
            for x in 0..6u8 {
                let idx = (usize::from(y) * 6 + usize::from(x)) * 4;
                src[idx..idx + 4].copy_from_slice(&[x, y, 42, 255]);
            }
        }
        let tile = TextureTileRect {
            x: 4,
            y: 2,
            width: 2,
            height: 2,
        };
        let extracted = extract_tile_rgba(&src, 6, tile);
        assert_eq!(
            extracted,
            vec![
                4, 2, 42, 255, 5, 2, 42, 255, // row y=2, x=4..6
                4, 3, 42, 255, 5, 3, 42, 255, // row y=3, x=4..6
            ]
        );
    }

    #[test]
    fn issue23_fast_shader_flag_separates_plain_normal_quads_from_masked_or_filtered() {
        let base = DrawQuad {
            layer: wolf_core::render_scene::RenderLayer::UiPicture(1),
            texture: TextureRef::SolidWhite,
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 32.0,
                height: 32.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        };
        let mut masked_q = base.clone();
        masked_q.masked = true;
        let mut filtered_q = base.clone();
        filtered_q.layer = wolf_core::render_scene::RenderLayer::UiPicture(2);
        let mut add_q = base.clone();
        add_q.blend = BlendMode::Add;

        let mut filters = BTreeMap::new();
        filters.insert(
            2,
            QuadFilter {
                hsb: [45.0, 0.0, 0.0],
                blur_radius: 0,
            },
        );
        let (_, batches) = plan_draw_batches_with_filters(
            &[base.clone(), base, masked_q, filtered_q, add_q],
            &filters,
        );
        assert_eq!(batches.len(), 3);
        assert_eq!(batches[0].pipeline, QuadPipelineKind::Normal);
        assert_eq!(batches[0].instance_count, 2);
        assert!(batches[0].fast_shader, "unmasked unfiltered Normal merges into fast shader");
        assert_eq!(batches[1].pipeline, QuadPipelineKind::Normal);
        assert_eq!(batches[1].instance_count, 2);
        assert!(!batches[1].fast_shader, "masked & filtered Normal quads share full fs_normal");
        assert_eq!(batches[2].pipeline, QuadPipelineKind::Add);
        assert!(!batches[2].fast_shader);
    }

    #[test]
    fn phase2_wgpu_batch_planner_packs_level_invert_and_smooth_sampling() {
        let mk_quad = |layer: RenderLayer, tex: TextureRef| DrawQuad {
            layer,
            texture: tex,
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 0.0,
                y: 0.0,
                width: 32.0,
                height: 32.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        };
        let img = TextureRef::ImagePath("sprite.png".into());
        let mut scene = RenderScene::new(64, 64);
        scene.quads = vec![
            mk_quad(RenderLayer::UiPicture(1), img.clone()), // invert only
            mk_quad(RenderLayer::UiPicture(2), img.clone()), // level only
            mk_quad(RenderLayer::UiPicture(3), img.clone()), // HSB + hue_lock + blur(5) + invert + level
            mk_quad(RenderLayer::UiPicture(4), img.clone()), // neutral level -> fast_shader
            mk_quad(RenderLayer::UiPicture(5), TextureRef::SolidWhite), // SolidWhite never linear
            mk_quad(RenderLayer::MapTilePriority0, img), // map tile
        ];
        scene.picture_invert.insert(1);
        scene.picture_level.insert(2, [51, 204, 0, 255]);
        scene.picture_filters.insert(
            3,
            QuadFilter {
                hsb: [30.0, 10.0, -20.0],
                blur_radius: 5,
            },
        );
        scene.picture_hsb_hue_lock.insert(3);
        scene.picture_invert.insert(3);
        scene.picture_level.insert(3, [16, 240, 32, 224]);
        scene.picture_level.insert(4, [0, 255, 0, 255]); // neutral!
        scene.smooth_scaling = true;
        scene.map_smooth_zoom = true;
        scene.scene_zoom = Some(wolf_core::render_scene::SceneZoom {
            center: [32.0, 32.0],
            scale_percent: 150.0,
        });

        let (instances, batches) = plan_draw_batches_for_scene(&scene);
        assert_eq!(instances.len(), 6);
        // Pic 1: invert bit (+64), full shader, linear_filter=true
        assert_eq!(instances[0].filter_hsb_blur[3], 64.0);
        assert_eq!(instances[0].filter_level, QuadInstance::NEUTRAL_LEVEL);
        // Pic 2: level bit (+128), normalized level [0.2, 0.8, 0.0, 1.0]
        assert_eq!(instances[1].filter_hsb_blur[3], 128.0);
        assert!((instances[1].filter_level[0] - 51.0 / 255.0).abs() < 1e-5);
        assert!((instances[1].filter_level[1] - 204.0 / 255.0).abs() < 1e-5);
        // Pic 3: blur(5) + hue_lock(32) + invert(64) + level(128) = 229.0
        assert_eq!(instances[2].filter_hsb_blur, [30.0, 10.0, -20.0, 229.0]);
        assert!((instances[2].filter_level[0] - 16.0 / 255.0).abs() < 1e-5);
        assert!((instances[2].filter_level[3] - 224.0 / 255.0).abs() < 1e-5);
        // Pic 4: neutral level -> stays on fast_shader (`filter_hsb_blur[3] == 0`)
        assert_eq!(instances[3].filter_hsb_blur[3], 0.0);

        let batch_for = |inst_idx: u32| {
            batches
                .iter()
                .find(|b| inst_idx >= b.instance_start && inst_idx < b.instance_start + b.instance_count)
                .unwrap()
        };
        assert!(!batch_for(0).fast_shader && batch_for(0).linear_filter);
        assert!(!batch_for(1).fast_shader && batch_for(1).linear_filter);
        assert!(!batch_for(2).fast_shader && batch_for(2).linear_filter);
        assert!(batch_for(3).fast_shader && batch_for(3).linear_filter);
        assert!(batch_for(4).fast_shader && !batch_for(4).linear_filter);
        assert!(batch_for(5).fast_shader && batch_for(5).linear_filter);

        // When unzoomed & smooth_scaling=false, both picture and map stay nearest (`linear_filter = false`).
        scene.smooth_scaling = false;
        scene.scene_zoom = None;
        let (_, crisp_batches) = plan_draw_batches_for_scene(&scene);
        assert!(crisp_batches.iter().all(|b| !b.linear_filter));
    }
}

//! Painter's-order instanced draw batch planner for [`super::WgpuCompositor`].

use super::atlas::AtlasPlacement;
use super::filter_cache::BakedFilterKey;
use super::tiling::{TextureTileRect, split_quad_across_tiles};
use super::uniforms::QuadInstance;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use wolf_core::render_scene::{
    BlendMode, ConversionFilterOp, DrawQuad, PictureFilter, QuadFilter, QuadGeometry, RenderScene,
    TextureRef,
};

pub(super) type TextureBatchInfo<'a> =
    ([u32; 2], &'a [TextureTileRect], u64, Option<AtlasPlacement>);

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

/// Single planned instanced GPU draw batch preserving strict painter's order.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedBatch {
    pub texture: TextureRef,
    /// When `Some`, this batch samples its GPU-baked filtered texture from [`super::BakedFilterCache`]
    /// instead of the raw source texture.
    pub baked_key: Option<BakedFilterKey>,
    /// When `Some`, this batch binds dynamic texture atlas page `page_index` instead of a
    /// standalone texture, allowing consecutive distinct small textures on the same page to
    /// merge into a single instanced draw call.
    pub atlas_page: Option<usize>,
    /// Tile index inside [`super::pipelines::GpuTextureEntry::tiles`] (`0` for all non-tiled textures).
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
    /// Optional backing-pixel scissor rect `[x, y, width, height]` (`#106` map zoom letterbox).
    pub clip_rect: Option<[u32; 4]>,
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
        map_clip_rect: None,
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

pub(super) struct BatchPlanOptions<'a> {
    pub(super) picture_conversion_filters: &'a BTreeMap<i32, PictureFilter>,
    pub(super) picture_filters: &'a BTreeMap<i32, QuadFilter>,
    pub(super) picture_hsb_hue_lock: &'a BTreeSet<i32>,
    pub(super) picture_invert: &'a BTreeSet<i32>,
    pub(super) picture_level: &'a BTreeMap<i32, [u8; 4]>,
    pub(super) render_scale: u32,
    pub(super) smooth_scaling: bool,
    pub(super) map_smooth_zoom: bool,
    pub(super) map_zoomed: bool,
    pub(super) map_clip_rect: Option<[u32; 4]>,
}

impl<'a> BatchPlanOptions<'a> {
    pub(super) fn from_scene(scene: &'a RenderScene) -> Self {
        let [bw, bh] = scene.backing_dimensions();
        let sf = scene.effective_render_scale() as f32;
        let map_clip_rect =
            crate::map_zoom_clip_rect(scene.viewport, scene.scene_zoom, scene.screen_shake).map(
                |[x0, y0, x1, y1]| {
                    let l = (x0 * sf).round().clamp(0.0, bw as f32) as u32;
                    let t = (y0 * sf).round().clamp(0.0, bh as f32) as u32;
                    let r = (x1 * sf).round().clamp(0.0, bw as f32) as u32;
                    let b = (y1 * sf).round().clamp(0.0, bh as f32) as u32;
                    [l, t, r.saturating_sub(l), b.saturating_sub(t)]
                },
            );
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
            map_clip_rect,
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
pub(super) fn should_use_linear_filter(
    quad: &DrawQuad,
    tex_dims: [u32; 2],
    render_scale: u32,
) -> bool {
    crate::should_use_linear_filter_for_downscaled_picture(
        quad,
        quad.geometry,
        tex_dims,
        render_scale,
    )
}

pub(super) fn plan_draw_batches_full<'a>(
    quads: &[DrawQuad],
    opts: &BatchPlanOptions<'_>,
    tex_info: impl Fn(&TextureRef) -> Option<TextureBatchInfo<'a>>,
) -> (Vec<QuadInstance>, Vec<PlannedBatch>) {
    let mut instances = Vec::with_capacity(quads.len());
    let refs: Vec<(&DrawQuad, QuadGeometry)> = quads.iter().map(|q| (q, q.geometry)).collect();
    let batches = plan_draw_batches_refs_into(&refs, opts, tex_info, &mut instances);
    (instances, batches)
}

pub(super) fn plan_draw_batches_refs_into<'a>(
    quads: &[(&DrawQuad, QuadGeometry)],
    opts: &BatchPlanOptions<'_>,
    tex_info: impl Fn(&TextureRef) -> Option<TextureBatchInfo<'a>>,
    instances: &mut Vec<QuadInstance>,
) -> Vec<PlannedBatch> {
    instances.reserve(quads.len());
    let mut batches: Vec<PlannedBatch> = Vec::new();

    for &(quad, geometry) in quads {
        if quad.opacity == 0 {
            continue;
        }
        let clip_rect = if quad.layer.is_map_pass() {
            opts.map_clip_rect
        } else {
            None
        };
        if clip_rect.is_some_and(|[_, _, cw, ch]| cw == 0 || ch == 0) {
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
                source_revision: info.map_or(0, |(_, _, rev, _)| rev),
                ops: ops.into_owned(),
            })
        };
        let atlas_placement = if baked_key.is_none() {
            info.and_then(|(_, _, _, atlas)| atlas)
        } else {
            None
        };
        let atlas_page = atlas_placement.map(|p| p.page_index);
        let linear_filter = crate::quad_uses_linear_filter(
            quad,
            geometry,
            info.map(|(dims, _, _, _)| dims),
            opts.render_scale,
            opts.smooth_scaling,
            opts.map_smooth_zoom,
            opts.map_zoomed,
        );
        let mut base_inst = QuadInstance::from_draw_quad_geometry(quad, geometry);
        if let Some(placement) = atlas_placement {
            base_inst.uv_rect = placement.map_uv(quad.uv);
        }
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
                    atlas_page,
                    tile_index,
                    pipeline: pass1,
                    instance_start: idx,
                    instance_count: 1,
                    linear_filter,
                    fast_shader,
                    clip_rect,
                });
                batches.push(PlannedBatch {
                    texture: quad.texture.clone(),
                    baked_key: baked_key.clone(),
                    atlas_page,
                    tile_index,
                    pipeline: QuadPipelineKind::PositiveTint,
                    instance_start: idx,
                    instance_count: 1,
                    linear_filter,
                    fast_shader: false,
                    clip_rect,
                });
            } else if let Some(last) = batches.last_mut().filter(|b| {
                let same_binding = if let Some(page) = atlas_page {
                    b.atlas_page == Some(page) && b.baked_key.is_none()
                } else {
                    b.atlas_page.is_none()
                        && b.texture == quad.texture
                        && b.baked_key == baked_key
                        && b.tile_index == tile_index
                };
                same_binding
                    && b.pipeline == pass1
                    && b.linear_filter == linear_filter
                    && b.fast_shader == fast_shader
                    && b.clip_rect == clip_rect
                    && b.instance_start + b.instance_count == idx
            }) {
                last.instance_count += 1;
            } else {
                batches.push(PlannedBatch {
                    texture: quad.texture.clone(),
                    baked_key: baked_key.clone(),
                    atlas_page,
                    tile_index,
                    pipeline: pass1,
                    instance_start: idx,
                    instance_count: 1,
                    linear_filter,
                    fast_shader,
                    clip_rect,
                });
            }
        };

        if let Some((dims, tiles, _, None)) = info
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

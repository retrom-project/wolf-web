//! Deterministic headless software [`RenderScene`] rasterizer for unit & snapshot tests.
//!
//! Implements IDA-verified byte-space DxLib two-pass RGB tinting, Normal/Add/Sub/Multiply
//! blending, screen tone/flash, screen mask clipping, rotated/mirrored/free-corner quads,
//! and `tr_ink` mask transitions so CPU tests verify exact mathematical expectations.

mod effects;
mod rasterize;
mod surface;

pub use effects::{
    apply_hsb_surface, apply_hsb_surface_mode, apply_screen_flash, apply_screen_tone,
    build_screen_mask, build_screen_mask_scaled, tinted_channel,
};
pub use surface::{SoftwareSurface, SoftwareTexture, SoftwareTextureStore};

use crate::RenderError;
use crate::filter::{apply_hsb_rgb_f32_mode, apply_hsb_rgba_slice_mode, blur_rgba_region_scaled};
use effects::apply_transition;
use rasterize::{BakedFilterCache, RasterStyle, rasterize_axis_aligned, rasterize_quad};
use std::borrow::Cow;
use std::sync::Mutex;
use wolf_core::render_scene::{DrawQuad, QuadGeometry, RenderLayer, RenderScene, TextureRef};

/// Headless deterministic software renderer for [`RenderScene`].
///
/// Serves as the pixel-exact CPU test oracle, `screen_pixel_rgb` / software snapshot backend,
/// and GPU-unavailable fallback; steady-state browser playback uses the `wgpu` GPU compositor.
#[derive(Debug, Default)]
pub struct SoftwareRenderer {
    baked_filter_cache: Mutex<BakedFilterCache>,
    map_buffer_scratch: Mutex<Option<SoftwareSurface>>,
}

impl Clone for SoftwareRenderer {
    fn clone(&self) -> Self {
        Self::new()
    }
}

impl SoftwareRenderer {
    pub fn new() -> Self {
        Self {
            baked_filter_cache: Mutex::new(BakedFilterCache::default()),
            map_buffer_scratch: Mutex::new(None),
        }
    }

    /// Clears all cached CPU-baked conversion filter textures (e.g., on same-session VFS remount).
    pub fn clear_baked_filters(&mut self) {
        let mut guard = self
            .baked_filter_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.clear();
    }

    #[cfg(test)]
    fn baked_filter_cache_stats(&self) -> (u64, u64, usize) {
        let guard = self
            .baked_filter_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.stats()
    }

    /// Rasterizes a complete [`RenderScene`] into a newly allocated deterministic RGBA8 [`SoftwareSurface`].
    pub fn render_scene(
        &self,
        scene: &RenderScene,
        store: &SoftwareTextureStore,
    ) -> Result<SoftwareSurface, RenderError> {
        let [w, h] = scene.backing_dimensions();
        let mut target = SoftwareSurface {
            width: w,
            height: h,
            rgba: Vec::new(),
        };
        self.render_scene_into(scene, store, &mut target)?;
        Ok(target)
    }

    /// Rasterizes a complete [`RenderScene`] into an existing [`SoftwareSurface`], reusing its
    /// RGBA backing allocation and internal map-filter scratch buffer across frames.
    pub fn render_scene_into(
        &self,
        scene: &RenderScene,
        store: &SoftwareTextureStore,
        target: &mut SoftwareSurface,
    ) -> Result<(), RenderError> {
        let scale = scene.effective_render_scale();
        let [w, h] = scene.backing_dimensions();
        let clear = scene
            .clear_color
            .map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u8);
        target.reset(w, h, clear)?;
        let screen_mask = build_screen_mask_scaled(w, h, scale, &scene.screen_mask_ops, store)?;

        // `scene_zoom` and `screen_shake` transform map-pass quad geometry directly and clip map
        // output to the zoomed `[0..vw, 0..vh]` viewport rect (`#106`) so `zoom < 100%` letterboxes
        // with black borders matching native WOLF / Browser Woditor. Allocate/reuse `map_buffer`
        // only when map HSB or blur filters are active.
        let map_clip_px =
            crate::map_zoom_clip_rect(scene.viewport, scene.scene_zoom, scene.screen_shake).map(
                |[x0, y0, x1, y1]| {
                    let sf = scale as f32;
                    [
                        (x0 * sf).round().clamp(0.0, w as f32) as i32,
                        (y0 * sf).round().clamp(0.0, h as f32) as i32,
                        (x1 * sf).round().clamp(0.0, w as f32) as i32,
                        (y1 * sf).round().clamp(0.0, h as f32) as i32,
                    ]
                },
            );
        let has_map_filter = scene.has_map_hsb_filter() || scene.has_map_blur_filter();
        let mut map_buffer = if has_map_filter {
            let mut reusable = self
                .map_buffer_scratch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .unwrap_or(SoftwareSurface {
                    width: 0,
                    height: 0,
                    rgba: Vec::new(),
                });
            reusable.reset(w, h, [0, 0, 0, 0])?;
            Some(reusable)
        } else {
            None
        };
        let mut map_buffer_dirty = false;
        let mut map_flushed = false;
        let mut tone_applied = false;

        for quad in &scene.quads {
            if quad.opacity == 0 {
                continue;
            }
            let is_interleaved_map_pic = matches!(
                quad.layer,
                RenderLayer::BackgroundPicture(_)
                    | RenderLayer::MapFloorPicture(_)
                    | RenderLayer::MapAttachedPicture(_)
            );
            if is_interleaved_map_pic
                && map_buffer_dirty
                && let Some(map_surf) = map_buffer.as_mut()
            {
                blit_map_surface(target, map_surf, scene);
                map_surf.rgba.fill(0);
                map_buffer_dirty = false;
            }
            if !quad.layer.is_map_pass() && !map_flushed && !is_interleaved_map_pic {
                if let Some(map_surf) = map_buffer.as_mut()
                    && map_buffer_dirty
                {
                    blit_map_surface(target, map_surf, scene);
                }
                map_buffer_dirty = false;
                map_flushed = true;
            }
            if !quad.layer.affected_by_screen_tone() && !tone_applied {
                if let Some(map_surf) = map_buffer.as_mut()
                    && map_buffer_dirty
                {
                    blit_map_surface(target, map_surf, scene);
                }
                map_buffer_dirty = false;
                map_flushed = true;
                apply_screen_tone(target, scene.screen_tone);
                tone_applied = true;
            }

            let effective_quad: Cow<'_, DrawQuad> = if quad.layer.is_map_pass() {
                let Some(q) = crate::transform_map_quad(quad, scene.scene_zoom, scene.screen_shake)
                else {
                    continue;
                };
                Cow::Owned(q)
            } else {
                Cow::Borrowed(quad)
            };
            let tex = resolve_scene_texture(store, scene, &effective_quad.texture)?;
            let mask_ref = if effective_quad.masked {
                screen_mask.as_deref()
            } else {
                None
            };
            let filter_ops = scene.quad_conversion_ops(&effective_quad);
            let bilinear =
                quad_uses_bilinear(scene, &effective_quad, [tex.width, tex.height], scale);
            let scaled_quad = scale_quad_geometry(effective_quad, scale);
            let mut style = RasterStyle::for_quad(&scaled_quad, mask_ref, &filter_ops, bilinear);
            if quad.layer.is_map_pass() {
                style.clip_rect = map_clip_px;
            }
            if quad.layer.is_map_pass()
                && !map_flushed
                && let Some(map_surf) = map_buffer.as_mut()
            {
                rasterize_quad(
                    map_surf,
                    &tex,
                    &scaled_quad,
                    &style,
                    Some(&self.baked_filter_cache),
                );
                map_buffer_dirty = true;
                continue;
            }
            rasterize_quad(
                target,
                &tex,
                &scaled_quad,
                &style,
                Some(&self.baked_filter_cache),
            );
        }

        if let Some(map_surf) = map_buffer.take() {
            if map_buffer_dirty {
                blit_map_surface(target, &map_surf, scene);
            }
            *self
                .map_buffer_scratch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(map_surf);
        }
        apply_post_effects(target, scene, store, scale, tone_applied)?;

        Ok(())
    }
}

fn scale_quad_geometry(quad: Cow<'_, DrawQuad>, scale: u32) -> Cow<'_, DrawQuad> {
    if scale == 1 {
        return quad;
    }
    let scale_f = scale as f32;
    let mut q = quad.into_owned();
    q.geometry = match q.geometry {
        QuadGeometry::Rect {
            x,
            y,
            width,
            height,
        } => QuadGeometry::Rect {
            x: x * scale_f,
            y: y * scale_f,
            width: width * scale_f,
            height: height * scale_f,
        },
        QuadGeometry::FreeCorners(corners) => {
            QuadGeometry::FreeCorners(corners.map(|[cx, cy]| [cx * scale_f, cy * scale_f]))
        }
    };
    Cow::Owned(q)
}

fn apply_post_effects(
    target: &mut SoftwareSurface,
    scene: &RenderScene,
    store: &SoftwareTextureStore,
    scale: u32,
    tone_applied: bool,
) -> Result<(), RenderError> {
    if !tone_applied {
        apply_screen_tone(target, scene.screen_tone);
    }
    if let Some(flash) = scene.screen_flash {
        apply_screen_flash(target, flash);
    }
    if scene.has_screen_blur_filter() {
        let (_, _, blurred) = blur_rgba_region_scaled(
            target.width,
            target.height,
            &target.rgba,
            [0, 0, target.width, target.height],
            scene.screen_blur_radius,
            scale,
        );
        target.rgba = blurred;
    }
    if scene.has_screen_hsb_filter() {
        apply_hsb_surface_mode(target, scene.screen_hsb_filter, scene.screen_hsb_hue_lock);
    }
    if let Some(transition) = &scene.transition {
        apply_transition(target, transition, store)?;
    }
    Ok(())
}

fn blit_map_surface(target: &mut SoftwareSurface, map: &SoftwareSurface, scene: &RenderScene) {
    let scale = scene.effective_render_scale();
    if map.width == 0 || map.height == 0 {
        return;
    }
    if scene.has_map_blur_filter() {
        // Match GPU `map_target` -> `fs_blur_1d` -> `fs_zoom_blit`:
        // 1. Convert straight RGBA in `map` to premultiplied RGBA so transparent letterbox borders
        //    and translucent map sprites weight correctly during Gaussian blur.
        let mut premul = map.rgba.clone();
        for px in premul.as_chunks_mut::<4>().0 {
            let a = u32::from(px[3]);
            if a == 0 {
                px[0] = 0;
                px[1] = 0;
                px[2] = 0;
            } else if a < 255 {
                px[0] = ((u32::from(px[0]) * a + 127) / 255) as u8;
                px[1] = ((u32::from(px[1]) * a + 127) / 255) as u8;
                px[2] = ((u32::from(px[2]) * a + 127) / 255) as u8;
            }
        }
        // 2. Separable 2-pass Gaussian blur on premultiplied RGBA.
        let (_, _, mut blurred) = blur_rgba_region_scaled(
            map.width,
            map.height,
            &premul,
            [0, 0, map.width, map.height],
            scene.map_blur_radius,
            scale,
        );
        // 3. Optional map HSB on unpremultiplied RGB, then re-premultiply (matching `fs_zoom_blit`).
        if scene.has_map_hsb_filter() {
            for px in blurred.as_chunks_mut::<4>().0 {
                let a_u8 = px[3];
                if a_u8 == 0 {
                    continue;
                }
                let a = f32::from(a_u8) / 255.0;
                let unpremul = [
                    (f32::from(px[0]) / 255.0 / a).clamp(0.0, 1.0),
                    (f32::from(px[1]) / 255.0 / a).clamp(0.0, 1.0),
                    (f32::from(px[2]) / 255.0 / a).clamp(0.0, 1.0),
                ];
                let filtered =
                    apply_hsb_rgb_f32_mode(unpremul, scene.map_hsb_filter, scene.map_hsb_hue_lock);
                px[0] = (filtered[0] * a * 255.0).round().clamp(0.0, 255.0) as u8;
                px[1] = (filtered[1] * a * 255.0).round().clamp(0.0, 255.0) as u8;
                px[2] = (filtered[2] * a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
        // 4. Composite premultiplied RGBA onto `target` (`PREMULTIPLIED_ALPHA_BLENDING`:
        //    `out = src_premul + dst * (1 - src_a)`), avoiding double-premultiplication.
        for (dst, src) in target
            .rgba
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(blurred.as_chunks::<4>().0.iter())
        {
            let a = u32::from(src[3]);
            if a == 0 {
                continue;
            }
            if a == 255 {
                dst.copy_from_slice(src);
            } else {
                let inv_a = 255 - a;
                for c in 0..3 {
                    let blended = u32::from(src[c]) + (u32::from(dst[c]) * inv_a + 127) / 255;
                    dst[c] = blended.min(255) as u8;
                }
                let out_a = a + (u32::from(dst[3]) * inv_a + 127) / 255;
                dst[3] = out_a.min(255) as u8;
            }
        }
        return;
    }

    let mut map_tex = map.to_texture();
    if scene.has_map_hsb_filter() {
        apply_hsb_rgba_slice_mode(
            &mut map_tex.rgba,
            scene.map_hsb_filter,
            scene.map_hsb_hue_lock,
        );
    }
    let style = RasterStyle::plain(255);
    rasterize_axis_aligned(
        target,
        &map_tex,
        [0, 0, map.width, map.height],
        [0, 0, map.width as i32, map.height as i32],
        &style,
    );
}

fn resolve_scene_texture<'a>(
    store: &'a SoftwareTextureStore,
    scene: &RenderScene,
    key: &TextureRef,
) -> Result<Cow<'a, SoftwareTexture>, RenderError> {
    match store.resolve(key) {
        Ok(tex) => Ok(tex),
        Err(RenderError::MissingTexture(_)) => {
            if let TextureRef::DynamicRgba { image_id } = key
                && let Some(img) = scene.dynamic_images.get(image_id)
            {
                return Ok(Cow::Owned(SoftwareTexture::new(
                    img.width,
                    img.height,
                    img.rgba.clone(),
                )?));
            }
            Err(RenderError::MissingTexture(format!("{key:?}")))
        }
        Err(err) => Err(err),
    }
}

fn quad_uses_bilinear(
    scene: &RenderScene,
    quad: &DrawQuad,
    tex_dims: [u32; 2],
    render_scale: u32,
) -> bool {
    let map_zoomed = scene
        .scene_zoom
        .is_some_and(|z| (z.scale_percent - 100.0).abs() > 1e-3);
    crate::quad_uses_linear_filter(
        quad,
        quad.geometry,
        Some(tex_dims),
        render_scale,
        scene.smooth_scaling,
        scene.map_smooth_zoom,
        map_zoomed,
    )
}

#[cfg(test)]
mod tests;

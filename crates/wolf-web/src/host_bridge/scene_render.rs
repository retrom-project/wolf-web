//! Scene texture population, screen/map capture replay, software screenshot rendering,
//! and video texture eviction.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use wolf_core::host::{
    Diagnostic, DiagnosticSeverity, ExecutionMode, HostError, push_diagnostic_dedup_deque,
};
use wolf_core::render_scene::{
    DynamicRgbaImage, RenderScene, ScreenMaskOp, TextureRef, TransitionKind,
};
use wolf_media::{FontBank, decode_image};
use wolf_render::software::{SoftwareSurface, SoftwareTexture};
use wolf_vfs::WolfVfs;

use super::assets::StagedRawImageCache;
use super::text_raster::{
    TextOverlayRasterCtx, collect_overlay_anime_steps, rasterize_dynamic_text_overlay,
};
use super::{MAX_RETAINED_CAPTURE_SCENES, MAX_RETAINED_DIAGNOSTICS, WebHostBridge};
use crate::error::WebHostError;
use crate::renderer::{RenderBackendKind, SoftwareTarget, WebRenderer};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum CaptureKey {
    Screen(u64),
    Map(u64),
}

pub(super) fn collect_capture_replay_order(
    scene: &RenderScene,
    captured_scenes: &BTreeMap<u64, RenderScene>,
    captured_map_scenes: &BTreeMap<u64, RenderScene>,
    visited: &mut BTreeSet<CaptureKey>,
    order: &mut Vec<CaptureKey>,
) {
    for capture_id in scene.collect_screen_capture_ids() {
        let key = CaptureKey::Screen(capture_id);
        if !visited.insert(key) {
            continue;
        }
        if let Some(prev_scene) = captured_scenes.get(&capture_id) {
            collect_capture_replay_order(
                prev_scene,
                captured_scenes,
                captured_map_scenes,
                visited,
                order,
            );
            order.push(key);
        }
    }
    for capture_id in scene.collect_map_capture_ids() {
        let key = CaptureKey::Map(capture_id);
        if !visited.insert(key) {
            continue;
        }
        if let Some(prev_scene) = captured_map_scenes.get(&capture_id) {
            collect_capture_replay_order(
                prev_scene,
                captured_scenes,
                captured_map_scenes,
                visited,
                order,
            );
            order.push(key);
        }
    }
}

pub(super) trait TextureUploadTarget {
    fn has_tex(&self, key: &TextureRef) -> bool;
    fn upload_tex(
        &mut self,
        key: TextureRef,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), WebHostError>;
    fn capture_screen(&mut self, capture_id: u64) -> Result<(), WebHostError>;
    fn sync_dynamic_images(
        &mut self,
        dynamic_images: &BTreeMap<u64, DynamicRgbaImage>,
    ) -> Result<(), WebHostError>;
    fn sync_font_weight(&mut self, font_weight: u8);
}

impl TextureUploadTarget for WebRenderer {
    fn has_tex(&self, key: &TextureRef) -> bool {
        self.has_texture(key)
    }

    fn upload_tex(
        &mut self,
        key: TextureRef,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), WebHostError> {
        self.upload_rgba_texture(key, width, height, rgba)
    }

    fn capture_screen(&mut self, capture_id: u64) -> Result<(), WebHostError> {
        WebRenderer::capture_screen(self, capture_id)
    }

    fn sync_dynamic_images(
        &mut self,
        dynamic_images: &BTreeMap<u64, DynamicRgbaImage>,
    ) -> Result<(), WebHostError> {
        WebRenderer::sync_dynamic_images(self, dynamic_images)
    }

    fn sync_font_weight(&mut self, font_weight: u8) {
        WebRenderer::sync_font_weight(self, font_weight);
    }
}

impl TextureUploadTarget for SoftwareTarget {
    fn has_tex(&self, key: &TextureRef) -> bool {
        self.has_texture(key)
    }

    fn upload_tex(
        &mut self,
        key: TextureRef,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), WebHostError> {
        self.upload_rgba_texture(key, width, height, rgba)
    }

    fn capture_screen(&mut self, capture_id: u64) -> Result<(), WebHostError> {
        SoftwareTarget::capture_screen(self, capture_id)
    }

    fn sync_dynamic_images(
        &mut self,
        dynamic_images: &BTreeMap<u64, DynamicRgbaImage>,
    ) -> Result<(), WebHostError> {
        SoftwareTarget::sync_dynamic_images(self, dynamic_images)
    }

    fn sync_font_weight(&mut self, font_weight: u8) {
        SoftwareTarget::sync_font_weight(self, font_weight);
    }
}

pub(super) struct SceneTextureContext<'a> {
    pub vfs: Option<&'a WolfVfs>,
    pub font_bank: &'a mut FontBank,
    pub image_dim_cache: &'a mut HashMap<String, [u32; 2]>,
    pub staged_raw_images: &'a mut StagedRawImageCache,
    pub mode: ExecutionMode,
    pub diagnostics: &'a mut VecDeque<Diagnostic>,
    pub text_cache_out: Option<&'a mut BTreeMap<(i32, u64), SoftwareTexture>>,
    pub glyph_fallback_needed: Option<&'a mut bool>,
    pub anime_tick: u64,
    pub animated_text_steps: Option<&'a mut BTreeMap<(i32, u64), Vec<u64>>>,
}

#[derive(Default)]
struct MissingSceneTextures {
    missing_paths: Vec<String>,
    capture_ids: Vec<u64>,
    missing_map_captures: Vec<u64>,
    missing_dynamic_rgba: Vec<u64>,
    video_keys: Vec<TextureRef>,
}

fn collect_missing_scene_textures<T: TextureUploadTarget>(
    scene: &RenderScene,
    target: &T,
) -> MissingSceneTextures {
    let mut out = MissingSceneTextures::default();
    let mut collect_tex = |tex: &TextureRef| match tex {
        TextureRef::ImagePath(path) => {
            if !target.has_tex(tex) && !out.missing_paths.iter().any(|p| p == path) {
                out.missing_paths.push(path.clone());
            }
        }
        TextureRef::ScreenCapture { capture_id } => {
            if !out.capture_ids.contains(capture_id) {
                out.capture_ids.push(*capture_id);
            }
        }
        TextureRef::MapCapture { capture_id } => {
            if !target.has_tex(tex) && !out.missing_map_captures.contains(capture_id) {
                out.missing_map_captures.push(*capture_id);
            }
        }
        TextureRef::DynamicRgba { image_id } => {
            if !target.has_tex(tex) && !out.missing_dynamic_rgba.contains(image_id) {
                out.missing_dynamic_rgba.push(*image_id);
            }
        }
        TextureRef::Video { .. } => {
            if !target.has_tex(tex) && !out.video_keys.contains(tex) {
                out.video_keys.push(tex.clone());
            }
        }
        TextureRef::SolidWhite | TextureRef::Gradient(_) | TextureRef::DynamicText { .. } => {}
    };

    for quad in &scene.quads {
        collect_tex(&quad.texture);
    }
    if let Some(transition) = &scene.transition {
        collect_tex(&transition.captured);
        if let TransitionKind::Mask { texture } = &transition.kind {
            collect_tex(texture);
        }
    }
    for op in &scene.screen_mask_ops {
        match op {
            ScreenMaskOp::AndImage { texture, .. } | ScreenMaskOp::OrImage { texture, .. } => {
                collect_tex(texture);
            }
            ScreenMaskOp::Clear | ScreenMaskOp::Fill => {}
        }
    }
    out
}

fn upload_missing_dynamic_rgba<T: TextureUploadTarget>(
    missing_ids: Vec<u64>,
    target: &mut T,
    mode: ExecutionMode,
    diagnostics: &mut VecDeque<Diagnostic>,
) -> Result<(), WebHostError> {
    for image_id in missing_ids {
        match mode {
            ExecutionMode::Strict => {
                return Err(WebHostError::Render(
                    wolf_render::RenderError::MissingTexture(format!(
                        "DynamicRgba {{ image_id: {image_id} }}"
                    )),
                ));
            }
            ExecutionMode::Compat => {
                push_diagnostic_dedup_deque(
                    diagnostics,
                    Diagnostic::new(
                        DiagnosticSeverity::Warning,
                        "missing_dynamic_rgba_image",
                        format!("missing DynamicRgba image_id={image_id}"),
                        None,
                    ),
                    MAX_RETAINED_DIAGNOSTICS,
                );
                target.upload_tex(TextureRef::DynamicRgba { image_id }, 1, 1, &[0, 0, 0, 0])?;
            }
        }
    }
    Ok(())
}

fn upload_missing_image_paths<T: TextureUploadTarget>(
    missing_paths: Vec<String>,
    target: &mut T,
    ctx: &mut SceneTextureContext<'_>,
) -> Result<(), WebHostError> {
    for path in missing_paths {
        let key = path.to_ascii_lowercase();
        let decode_result = if let Some(staged) = ctx.staged_raw_images.take(&key) {
            decode_image(&staged).map_err(WebHostError::from)
        } else {
            ctx.vfs
                .ok_or_else(|| WebHostError::Host(HostError::NotFound(path.clone())))
                .and_then(|v| Ok(v.read_wolfx(&path, &[])?))
                .and_then(|raw| Ok(decode_image(&raw)?))
        };
        match decode_result {
            Ok(img) => {
                ctx.image_dim_cache.insert(key, [img.width, img.height]);
                target.upload_tex(
                    TextureRef::ImagePath(path),
                    img.width,
                    img.height,
                    img.as_bytes(),
                )?;
            }
            Err(err) => match ctx.mode {
                ExecutionMode::Strict => return Err(err),
                ExecutionMode::Compat => {
                    push_diagnostic_dedup_deque(
                        ctx.diagnostics,
                        Diagnostic::new(
                            DiagnosticSeverity::Warning,
                            "missing_or_invalid_texture",
                            format!("{path}: {err}"),
                            None,
                        ),
                        MAX_RETAINED_DIAGNOSTICS,
                    );
                    target.upload_tex(TextureRef::ImagePath(path), 1, 1, &[0, 0, 0, 0])?;
                }
            },
        }
    }
    Ok(())
}

fn populate_scene_text_overlays<T: TextureUploadTarget>(
    scene: &RenderScene,
    target: &mut T,
    ctx: &mut SceneTextureContext<'_>,
) -> Result<(), WebHostError> {
    // Rasterize structured `DynamicTextOverlay` entries (both `150` variant-2 text pictures and
    // built-in `101`/`102` overlays) with real `FontBank` spans, colors, outlines, `Sys[125]`
    // font weight, and inline images.
    let render_scale = scene.effective_render_scale();
    let font_weight = scene.font_weight;
    for overlay in &scene.text_overlays {
        let key = TextureRef::DynamicText {
            picture_id: overlay.picture_id,
            revision: overlay.revision,
        };
        let overlay_key = (overlay.picture_id, overlay.revision);
        let anime_steps = collect_overlay_anime_steps(overlay, ctx.anime_tick);
        if target.has_tex(&key) {
            match (&anime_steps, ctx.animated_text_steps.as_deref()) {
                (None, _) => continue,
                (Some(steps), Some(cache)) if cache.get(&overlay_key) == Some(steps) => continue,
                _ => {}
            }
        }
        let mut raster_ctx = TextOverlayRasterCtx {
            vfs: ctx.vfs,
            font_bank: ctx.font_bank,
            render_scale,
            font_weight,
            mode: ctx.mode,
            diagnostics: ctx.diagnostics,
            glyph_fallback_needed: ctx.glyph_fallback_needed.as_deref_mut(),
            anime_tick: ctx.anime_tick,
        };
        let img = rasterize_dynamic_text_overlay(overlay, &mut raster_ctx)?;
        target.upload_tex(key, img.width, img.height, img.as_bytes())?;
        if let (Some(steps), Some(cache)) = (anime_steps, ctx.animated_text_steps.as_deref_mut()) {
            cache.insert(overlay_key, steps);
        }
        if let Some(cache) = ctx.text_cache_out.as_deref_mut()
            && let Ok(tex) = SoftwareTexture::new(img.width, img.height, img.pixels)
        {
            cache.insert(overlay_key, tex);
        }
    }
    Ok(())
}

pub(super) fn populate_scene_textures<T: TextureUploadTarget>(
    scene: &RenderScene,
    target: &mut T,
    ctx: &mut SceneTextureContext<'_>,
) -> Result<(), WebHostError> {
    target.sync_font_weight(scene.font_weight);
    if let Err(err) = target.sync_dynamic_images(&scene.dynamic_images) {
        match ctx.mode {
            ExecutionMode::Strict => return Err(err),
            ExecutionMode::Compat => {
                push_diagnostic_dedup_deque(
                    ctx.diagnostics,
                    Diagnostic::new(
                        DiagnosticSeverity::Warning,
                        "invalid_dynamic_rgba_image",
                        err.to_string(),
                        None,
                    ),
                    MAX_RETAINED_DIAGNOSTICS,
                );
            }
        }
    }

    let missing = collect_missing_scene_textures(scene, target);
    for capture_id in missing.capture_ids {
        target.capture_screen(capture_id)?;
    }
    for capture_id in missing.missing_map_captures {
        target.upload_tex(TextureRef::MapCapture { capture_id }, 1, 1, &[0, 0, 0, 255])?;
    }
    upload_missing_dynamic_rgba(
        missing.missing_dynamic_rgba,
        target,
        ctx.mode,
        ctx.diagnostics,
    )?;
    for video_key in missing.video_keys {
        target.upload_tex(video_key, 1, 1, &[0, 0, 0, 0])?;
    }
    upload_missing_image_paths(missing.missing_paths, target, ctx)?;
    populate_scene_text_overlays(scene, target, ctx)?;
    Ok(())
}

fn upload_cached_videos_to<T: TextureUploadTarget>(
    target: &mut T,
    scene: &RenderScene,
    cache: &BTreeMap<i32, SoftwareTexture>,
) {
    for quad in &scene.quads {
        if let TextureRef::Video { picture_id, .. } = &quad.texture
            && !target.has_tex(&quad.texture)
            && let Some(tex) = cache.get(picture_id)
        {
            let _ = target.upload_tex(quad.texture.clone(), tex.width, tex.height, &tex.rgba);
        }
    }
}

fn upload_cached_videos(
    sw: &mut SoftwareTarget,
    scene: &RenderScene,
    cache: &BTreeMap<i32, SoftwareTexture>,
) {
    upload_cached_videos_to(sw, scene, cache);
}

impl WebHostBridge {
    #[inline]
    fn inline_anime_tick(&self) -> u64 {
        self.engine.as_ref().map_or(self.frames, |e| e.tick_count)
    }

    /// Ensure all `TextureRef::ImagePath` textures, dynamic RGBA images, transition masks,
    /// and `DynamicTextOverlay`s referenced by `scene` are decoded/rasterized and uploaded to
    /// the active renderer.
    pub fn prepare_scene_textures(&mut self, scene: &RenderScene) -> Result<(), WebHostError> {
        self.renderer.pin_scene_textures(scene);
        let anime_tick = self.inline_anime_tick();
        let gpu_cache = if self.renderer.backend_kind() != RenderBackendKind::Software2d {
            Some(&mut self.gpu_text_textures)
        } else {
            None
        };
        let glyph_fallback_needed =
            (!self.fallback_font_registered).then_some(&mut self.glyph_fallback_needed);
        let mut ctx = SceneTextureContext {
            vfs: self.assets.vfs.as_ref(),
            font_bank: &mut self.font_bank,
            image_dim_cache: &mut self.assets.image_dim_cache,
            staged_raw_images: &mut self.assets.staged_raw_images,
            mode: ExecutionMode::Strict,
            diagnostics: &mut self.diagnostics,
            text_cache_out: gpu_cache,
            glyph_fallback_needed,
            anime_tick,
            animated_text_steps: Some(&mut self.animated_text_steps),
        };
        populate_scene_textures(scene, &mut self.renderer, &mut ctx)
    }

    /// Prepare referenced textures and render `scene` onto the active backend.
    pub fn render_scene(&mut self, scene: RenderScene) -> Result<(), WebHostError> {
        self.render_scene_with_mode(scene, ExecutionMode::Strict)
    }

    fn poll_renderer_recovery(&mut self) -> bool {
        let mut gpu_diags = Vec::new();
        let rehydrated = self.renderer.poll_recovery(&mut gpu_diags);
        if rehydrated {
            self.device_recovery_count = self.device_recovery_count.saturating_add(1);
        }
        for diag in gpu_diags {
            push_diagnostic_dedup_deque(&mut self.diagnostics, diag, MAX_RETAINED_DIAGNOSTICS);
        }
        rehydrated
    }

    fn rehydrate_recovered_renderer(
        &mut self,
        scene: &RenderScene,
        mode: ExecutionMode,
    ) -> Result<(), WebHostError> {
        // 1. Replay any transitive frozen `ScreenCapture` / `MapCapture` backdrops onto the
        //    freshly rebuilt or fallback renderer so zero layers go black on the first frame.
        let mut visited_captures = BTreeSet::new();
        let mut replay_order = Vec::new();
        collect_capture_replay_order(
            scene,
            &self.captured_scenes,
            &self.captured_map_scenes,
            &mut visited_captures,
            &mut replay_order,
        );
        let anime_tick = self.inline_anime_tick();
        for cap_key in replay_order {
            match cap_key {
                CaptureKey::Screen(capture_id) => {
                    if let Some(prev_scene) = self.captured_scenes.get(&capture_id).cloned() {
                        upload_cached_videos_to(
                            &mut self.renderer,
                            &prev_scene,
                            &self.gpu_video_textures,
                        );
                        let mut ctx = SceneTextureContext {
                            vfs: self.assets.vfs.as_ref(),
                            font_bank: &mut self.font_bank,
                            image_dim_cache: &mut self.assets.image_dim_cache,
                            staged_raw_images: &mut self.assets.staged_raw_images,
                            mode,
                            diagnostics: &mut self.diagnostics,
                            text_cache_out: None,
                            glyph_fallback_needed: None,
                            anime_tick,
                            animated_text_steps: None,
                        };
                        populate_scene_textures(&prev_scene, &mut self.renderer, &mut ctx)?;
                        self.renderer.materialize_offscreen_scene(&prev_scene)?;
                        self.renderer.capture_screen(capture_id)?;
                    }
                }
                CaptureKey::Map(capture_id) => {
                    if let Some(map_scene) = self.captured_map_scenes.get(&capture_id).cloned() {
                        upload_cached_videos_to(
                            &mut self.renderer,
                            &map_scene,
                            &self.gpu_video_textures,
                        );
                        let mut ctx = SceneTextureContext {
                            vfs: self.assets.vfs.as_ref(),
                            font_bank: &mut self.font_bank,
                            image_dim_cache: &mut self.assets.image_dim_cache,
                            staged_raw_images: &mut self.assets.staged_raw_images,
                            mode,
                            diagnostics: &mut self.diagnostics,
                            text_cache_out: None,
                            glyph_fallback_needed: None,
                            anime_tick,
                            animated_text_steps: None,
                        };
                        populate_scene_textures(&map_scene, &mut self.renderer, &mut ctx)?;
                        self.renderer.capture_map_scene(capture_id, &map_scene)?;
                    }
                }
            }
        }
        // 2. Re-push active cached decoded video frames for `scene` (`DynamicRgba`, static images,
        //    and dynamic text overlays are uploaded immediately below by `populate_scene_textures`).
        upload_cached_videos_to(&mut self.renderer, scene, &self.gpu_video_textures);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn seed_video_texture_for_test(
        &mut self,
        picture_id: i32,
        frame_index: u64,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), WebHostError> {
        self.renderer.upload_rgba_texture(
            TextureRef::Video {
                picture_id,
                frame_index,
            },
            width,
            height,
            rgba,
        )?;
        self.gpu_video_textures.insert(
            picture_id,
            SoftwareTexture {
                width,
                height,
                rgba: rgba.to_vec(),
            },
        );
        Ok(())
    }

    fn populate_and_render_active_scene(
        &mut self,
        scene: &RenderScene,
        mode: ExecutionMode,
    ) -> Result<(), WebHostError> {
        self.renderer.pin_scene_textures(scene);
        let anime_tick = self.inline_anime_tick();
        let is_gpu = self.renderer.backend_kind() != RenderBackendKind::Software2d;
        let gpu_cache = is_gpu.then_some(&mut self.gpu_text_textures);
        let glyph_fallback_needed =
            (!self.fallback_font_registered).then_some(&mut self.glyph_fallback_needed);
        let mut ctx = SceneTextureContext {
            vfs: self.assets.vfs.as_ref(),
            font_bank: &mut self.font_bank,
            image_dim_cache: &mut self.assets.image_dim_cache,
            staged_raw_images: &mut self.assets.staged_raw_images,
            mode,
            diagnostics: &mut self.diagnostics,
            text_cache_out: gpu_cache,
            glyph_fallback_needed,
            anime_tick,
            animated_text_steps: Some(&mut self.animated_text_steps),
        };
        populate_scene_textures(scene, &mut self.renderer, &mut ctx)?;
        self.prune_inactive_text_caches(scene, is_gpu);

        // Release the prior frame's shared surface handle before software rendering so
        // `SoftwareTarget::render_scene` sees `Arc::strong_count == 1` and reuses the RGBA
        // framebuffer allocation in place across frames.
        self.assets.set_pixel_surface(None, 1);
        self.renderer.render_scene(scene)
    }

    fn populate_aux_scene_textures(
        &mut self,
        aux_scene: &RenderScene,
        mode: ExecutionMode,
    ) -> Result<(), WebHostError> {
        self.renderer.pin_scene_textures(aux_scene);
        upload_cached_videos_to(&mut self.renderer, aux_scene, &self.gpu_video_textures);
        let anime_tick = self.inline_anime_tick();
        let mut ctx = SceneTextureContext {
            vfs: self.assets.vfs.as_ref(),
            font_bank: &mut self.font_bank,
            image_dim_cache: &mut self.assets.image_dim_cache,
            staged_raw_images: &mut self.assets.staged_raw_images,
            mode,
            diagnostics: &mut self.diagnostics,
            text_cache_out: None,
            glyph_fallback_needed: None,
            anime_tick,
            animated_text_steps: None,
        };
        populate_scene_textures(aux_scene, &mut self.renderer, &mut ctx)
    }

    fn capture_pending_scene_snapshots(
        &mut self,
        screen_capture_ids: &[u64],
        map_capture_ids: &[u64],
        need_gpu_offscreen: bool,
        mode: ExecutionMode,
    ) -> Result<(), WebHostError> {
        if !screen_capture_ids.is_empty() {
            if self.has_rendered_frame
                && need_gpu_offscreen
                && self.renderer.needs_offscreen_for_capture()
            {
                let prev = self.last_scene.clone();
                self.populate_aux_scene_textures(&prev, mode)?;
                self.renderer.materialize_offscreen_scene(&prev)?;
            }
            for &capture_id in screen_capture_ids {
                self.renderer.capture_screen(capture_id)?;
            }
        }
        for &capture_id in map_capture_ids {
            if !self
                .renderer
                .has_texture(&TextureRef::MapCapture { capture_id })
                && let Some(map_scene) = self.captured_map_scenes.get(&capture_id).cloned()
            {
                self.populate_aux_scene_textures(&map_scene, mode)?;
                self.renderer.capture_map_scene(capture_id, &map_scene)?;
            }
        }
        Ok(())
    }

    pub(super) fn render_scene_with_mode(
        &mut self,
        scene: RenderScene,
        mode: ExecutionMode,
    ) -> Result<(), WebHostError> {
        let rehydrated = self.poll_renderer_recovery();

        // 1. Record any newly referenced `<SCREENSHOT>` / `<MAP_SCREENSHOT>` scenes BEFORE
        //    either the async-recovery early return or texture eviction so `self.last_scene`'s
        //    exact pre-capture state is preserved even when a menu/transition starts mid-recovery
        //    or when a capture picture begins at `opacity == 0` / `delay > 0`.
        let screen_capture_ids = scene.collect_screen_capture_ids();
        let mut need_gpu_offscreen = false;
        for &capture_id in &screen_capture_ids {
            if !self.captured_scenes.contains_key(&capture_id) {
                let snap = if self.has_rendered_frame {
                    need_gpu_offscreen = true;
                    self.last_scene.clone()
                } else {
                    let mut blank = RenderScene::new(scene.viewport[0], scene.viewport[1]);
                    blank.render_scale = scene.effective_render_scale();
                    blank
                };
                self.captured_scenes.insert(capture_id, snap);
                while self.captured_scenes.len() > MAX_RETAINED_CAPTURE_SCENES {
                    let _ = self.captured_scenes.pop_first();
                }
            }
        }
        let map_capture_ids = scene.collect_map_capture_ids();
        for &capture_id in &map_capture_ids {
            if !self.captured_map_scenes.contains_key(&capture_id) {
                let map_scene = if self.has_rendered_frame {
                    self.last_scene.map_only_clone()
                } else {
                    scene.map_only_clone_without_capture(capture_id)
                };
                self.captured_map_scenes.insert(capture_id, map_scene);
                while self.captured_map_scenes.len() > MAX_RETAINED_CAPTURE_SCENES {
                    let _ = self.captured_map_scenes.pop_first();
                }
            }
        }

        if self.renderer.is_recovering() {
            // Device-lost async recovery is in flight: skip GPU submit without blocking VM ticks
            // or audio playback while keeping `last_scene`, live viewport, and capture history
            // current for lossless first-frame rehydration.
            self.renderer.resize(scene.backing_dimensions());
            self.viewport = scene.viewport;
            self.render_scale = scene.effective_render_scale();
            self.last_scene = scene;
            self.has_rendered_frame = true;
            self.frames = self.frames.saturating_add(1);
            return Ok(());
        }

        if rehydrated {
            self.rehydrate_recovered_renderer(&scene, mode)?;
        } else {
            self.capture_pending_scene_snapshots(
                &screen_capture_ids,
                &map_capture_ids,
                need_gpu_offscreen,
                mode,
            )?;
        }

        // 2. Pin active-frame textures, populate static/dynamic/text assets, and render.
        self.populate_and_render_active_scene(&scene, mode)?;
        if self.poll_renderer_recovery() {
            // Immediate synchronous fallback/rebuild triggered during `render_scene`: rehydrate
            // captures, cached videos, and scene textures immediately so zero frames go black.
            self.rehydrate_recovered_renderer(&scene, mode)?;
            self.populate_and_render_active_scene(&scene, mode)?;
        }
        let render_scale = scene.effective_render_scale();
        self.assets
            .set_pixel_surface(self.renderer.last_software_surface_arc(), render_scale);
        self.viewport = scene.viewport;
        self.render_scale = render_scale;
        self.last_scene = scene;
        self.has_rendered_frame = true;
        self.frames = self.frames.saturating_add(1);
        Ok(())
    }

    fn prune_inactive_text_caches(&mut self, scene: &RenderScene, is_gpu: bool) {
        if (!is_gpu || self.gpu_text_textures.is_empty()) && self.animated_text_steps.is_empty() {
            return;
        }
        let mut active_text_keys: BTreeSet<(i32, u64)> = scene
            .text_overlays
            .iter()
            .map(|o| (o.picture_id, o.revision))
            .collect();
        for prev in self
            .captured_scenes
            .values()
            .chain(self.captured_map_scenes.values())
        {
            for o in &prev.text_overlays {
                active_text_keys.insert((o.picture_id, o.revision));
            }
        }
        if is_gpu {
            self.gpu_text_textures
                .retain(|k, _| active_text_keys.contains(k));
        }
        self.animated_text_steps
            .retain(|k, _| active_text_keys.contains(k));
    }

    /// Re-render the most recent scene (e.g., idle presentation tick).
    pub fn present_current_scene(&mut self) -> Result<(), WebHostError> {
        let scene = self.last_scene.clone();
        self.render_scene(scene)
    }

    /// Capture the current scene as PNG bytes (works on both software and GPU backends).
    pub fn screenshot_png(&mut self) -> Result<Vec<u8>, WebHostError> {
        let expected = self.last_scene.backing_dimensions();
        if let Some(surface) = self.renderer.last_software_surface()
            && [surface.width, surface.height] == expected
        {
            return WebRenderer::encode_surface_png(surface);
        }
        let surface = self.render_scene_software_copy()?;
        WebRenderer::encode_surface_png(&surface)
    }

    /// Capture the current scene as JPEG bytes (for WOLF screenshot opcode `1000`).
    pub fn screenshot_jpeg(&mut self, quality: u8) -> Result<Vec<u8>, WebHostError> {
        let expected = self.last_scene.backing_dimensions();
        if let Some(surface) = self.renderer.last_software_surface()
            && [surface.width, surface.height] == expected
        {
            return WebRenderer::encode_surface_jpeg(surface, quality);
        }
        let surface = self.render_scene_software_copy()?;
        WebRenderer::encode_surface_jpeg(&surface, quality)
    }

    pub(super) fn render_scene_software_copy(&mut self) -> Result<SoftwareSurface, WebHostError> {
        let scene = self.last_scene.clone();
        let mode = self
            .engine
            .as_ref()
            .map_or(ExecutionMode::Strict, |e| e.config.execution_mode);
        let mut sw = SoftwareTarget::new();
        let mut scratch_diagnostics = VecDeque::new();

        // Replay any transitive `ScreenCapture` and `MapCapture` backdrops captured on prior frames
        // so GPU screenshots preserve frozen `<SCREENSHOT>` and `<MAP_SCREENSHOT>` layers faithfully.
        let mut visited_captures = BTreeSet::new();
        let mut replay_order = Vec::new();
        collect_capture_replay_order(
            &scene,
            &self.captured_scenes,
            &self.captured_map_scenes,
            &mut visited_captures,
            &mut replay_order,
        );
        let anime_tick = self.inline_anime_tick();
        for cap_key in replay_order {
            match cap_key {
                CaptureKey::Screen(capture_id) => {
                    if let Some(prev_scene) = self.captured_scenes.get(&capture_id).cloned() {
                        upload_cached_videos(&mut sw, &prev_scene, &self.gpu_video_textures);
                        let mut ctx = SceneTextureContext {
                            vfs: self.assets.vfs.as_ref(),
                            font_bank: &mut self.font_bank,
                            image_dim_cache: &mut self.assets.image_dim_cache,
                            staged_raw_images: &mut self.assets.staged_raw_images,
                            mode,
                            diagnostics: &mut scratch_diagnostics,
                            text_cache_out: None,
                            glyph_fallback_needed: None,
                            anime_tick,
                            animated_text_steps: None,
                        };
                        populate_scene_textures(&prev_scene, &mut sw, &mut ctx)?;
                        sw.render_scene(&prev_scene)?;
                        sw.capture_screen(capture_id)?;
                    }
                }
                CaptureKey::Map(capture_id) => {
                    if let Some(map_scene) = self.captured_map_scenes.get(&capture_id).cloned() {
                        upload_cached_videos(&mut sw, &map_scene, &self.gpu_video_textures);
                        let mut ctx = SceneTextureContext {
                            vfs: self.assets.vfs.as_ref(),
                            font_bank: &mut self.font_bank,
                            image_dim_cache: &mut self.assets.image_dim_cache,
                            staged_raw_images: &mut self.assets.staged_raw_images,
                            mode,
                            diagnostics: &mut scratch_diagnostics,
                            text_cache_out: None,
                            glyph_fallback_needed: None,
                            anime_tick,
                            animated_text_steps: None,
                        };
                        populate_scene_textures(&map_scene, &mut sw, &mut ctx)?;
                        sw.capture_map_scene(capture_id, &map_scene)?;
                    }
                }
            }
        }

        upload_cached_videos(&mut sw, &scene, &self.gpu_video_textures);
        let mut ctx = SceneTextureContext {
            vfs: self.assets.vfs.as_ref(),
            font_bank: &mut self.font_bank,
            image_dim_cache: &mut self.assets.image_dim_cache,
            staged_raw_images: &mut self.assets.staged_raw_images,
            mode,
            diagnostics: &mut scratch_diagnostics,
            text_cache_out: None,
            glyph_fallback_needed: None,
            anime_tick,
            animated_text_steps: None,
        };
        populate_scene_textures(&scene, &mut sw, &mut ctx)?;
        Ok(sw.render_scene(&scene)?.clone())
    }

    /// Evicts renderer video textures for closed video pictures after frame capture completes,
    /// retaining CPU shadow copies still referenced by frozen `<SCREENSHOT>` / `<MAP_SCREENSHOT>`
    /// scenes so subsequent software save-thumbnail renders still have those frames.
    pub(super) fn evict_closed_video_textures(&mut self, closed_video_ids: &BTreeSet<i32>) {
        for &pid in closed_video_ids {
            self.renderer.remove_video_texture(pid);
        }
        if !self.gpu_video_textures.is_empty() {
            let mut retained_video_ids: BTreeSet<i32> = BTreeSet::new();
            for prev in self
                .captured_scenes
                .values()
                .chain(self.captured_map_scenes.values())
            {
                for q in &prev.quads {
                    if let TextureRef::Video { picture_id, .. } = q.texture {
                        retained_video_ids.insert(picture_id);
                    }
                }
            }
            for pid in closed_video_ids {
                if !retained_video_ids.contains(pid) {
                    self.gpu_video_textures.remove(pid);
                }
            }
        }
    }
}

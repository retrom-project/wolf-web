//! CPU [`SoftwareRenderer`] render target (headless on native, `OffscreenCanvas` 2D on `wasm32`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use wolf_core::render_scene::{DynamicRgbaImage, RenderScene, TextureRef};
use wolf_render::software::{
    SoftwareRenderer, SoftwareSurface, SoftwareTexture, SoftwareTextureStore,
};

use super::sample_surface_pixel_rgb;
use crate::error::WebHostError;

/// CPU [`SoftwareRenderer`] target, optionally bound to a Worker `OffscreenCanvas` 2D context on `wasm32`.
pub struct SoftwareTarget {
    renderer: SoftwareRenderer,
    textures: SoftwareTextureStore,
    captured_ids: BTreeSet<u64>,
    captured_map_ids: BTreeSet<u64>,
    live_dynamic_text: BTreeSet<(i32, u64)>,
    last_font_weight: u8,
    last_surface: Option<Arc<SoftwareSurface>>,
    #[cfg(target_arch = "wasm32")]
    canvas_2d: Option<(
        web_sys::OffscreenCanvas,
        web_sys::OffscreenCanvasRenderingContext2d,
    )>,
}

impl Default for SoftwareTarget {
    fn default() -> Self {
        Self::new()
    }
}

impl SoftwareTarget {
    /// Create a headless software render target (usable on native & `wasm32`).
    pub fn new() -> Self {
        Self {
            renderer: SoftwareRenderer::new(),
            textures: SoftwareTextureStore::new(),
            captured_ids: BTreeSet::new(),
            captured_map_ids: BTreeSet::new(),
            live_dynamic_text: BTreeSet::new(),
            last_font_weight: 5,
            last_surface: None,
            #[cfg(target_arch = "wasm32")]
            canvas_2d: None,
        }
    }

    /// Create a software render target presenting RGBA frames to a Worker `OffscreenCanvas` 2D context.
    #[cfg(target_arch = "wasm32")]
    pub fn with_offscreen_canvas(
        canvas: web_sys::OffscreenCanvas,
        viewport: [u32; 2],
    ) -> Result<Self, WebHostError> {
        use wasm_bindgen::JsCast;
        canvas.set_width(viewport[0].max(1));
        canvas.set_height(viewport[1].max(1));
        let raw = canvas
            .get_context("2d")
            .map_err(|err| WebHostError::Gpu(format!("OffscreenCanvas 2D context error: {err:?}")))?
            .ok_or_else(|| WebHostError::Gpu("OffscreenCanvas 2D context returned null".into()))?;
        let ctx = raw
            .dyn_into::<web_sys::OffscreenCanvasRenderingContext2d>()
            .map_err(|_| WebHostError::Gpu("failed to cast OffscreenCanvas 2D context".into()))?;
        Ok(Self {
            renderer: SoftwareRenderer::new(),
            textures: SoftwareTextureStore::new(),
            captured_ids: BTreeSet::new(),
            captured_map_ids: BTreeSet::new(),
            live_dynamic_text: BTreeSet::new(),
            last_font_weight: 5,
            last_surface: None,
            canvas_2d: Some((canvas, ctx)),
        })
    }

    /// Upload or replace an RGBA8 texture in the software texture store.
    pub fn upload_rgba_texture(
        &mut self,
        key: TextureRef,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), WebHostError> {
        let tex = SoftwareTexture::new(width, height, rgba.to_vec())?;
        match key {
            TextureRef::DynamicText {
                picture_id,
                revision,
            } => {
                self.live_dynamic_text.insert((picture_id, revision));
            }
            TextureRef::ScreenCapture { capture_id } => {
                self.captured_ids.insert(capture_id);
            }
            TextureRef::MapCapture { capture_id } => {
                self.captured_map_ids.insert(capture_id);
            }
            _ => {}
        }
        self.textures.insert(key, tex);
        Ok(())
    }

    /// Synchronizes `TextureRef::DynamicRgba` entries with `dynamic_images` and evicts stale IDs.
    pub fn sync_dynamic_images(
        &mut self,
        dynamic_images: &BTreeMap<u64, DynamicRgbaImage>,
    ) -> Result<(), WebHostError> {
        self.textures.sync_dynamic_images(dynamic_images)?;
        Ok(())
    }

    /// Invalidates cached `DynamicText` entries when `Sys[125]` `font_weight` changes.
    pub fn sync_font_weight(&mut self, font_weight: u8) {
        if self.last_font_weight != font_weight {
            self.last_font_weight = font_weight;
            self.live_dynamic_text.clear();
        }
    }

    /// Invalidates cached `DynamicText` entries (e.g. after dynamically loading a fallback font)
    /// without discarding static image assets or screen captures.
    pub fn invalidate_dynamic_text(&mut self) {
        self.live_dynamic_text.clear();
    }

    /// Check whether `key` is already cached in the software texture store.
    pub fn has_texture(&self, key: &TextureRef) -> bool {
        match key {
            TextureRef::DynamicText {
                picture_id,
                revision,
            } if !self.live_dynamic_text.contains(&(*picture_id, *revision)) => {
                return false;
            }
            TextureRef::ScreenCapture { capture_id } if !self.captured_ids.contains(capture_id) => {
                return false;
            }
            TextureRef::MapCapture { capture_id }
                if !self.captured_map_ids.contains(capture_id) =>
            {
                return false;
            }
            _ => {}
        }
        self.textures.resolve(key).is_ok()
    }

    /// Freeze the most recently rendered framebuffer under `TextureRef::ScreenCapture { capture_id }`.
    ///
    /// Subsequent calls with the same `capture_id` are no-ops until [`Self::reset_captures`] is
    /// called so multi-tick screen transitions preserve the original pre-transition frame.
    /// Falls back to an opaque 1×1 black texture when invoked before any frame has rendered.
    pub fn capture_screen(&mut self, capture_id: u64) -> Result<(), WebHostError> {
        if !self.captured_ids.insert(capture_id) {
            return Ok(());
        }
        let tex = match &self.last_surface {
            Some(surface) => surface.to_texture(),
            None => SoftwareTexture::solid(1, 1, [0, 0, 0, 255])?,
        };
        self.textures.insert_capture(capture_id, tex);
        Ok(())
    }

    /// Render a map-only scene (`RenderScene::map_only_clone`) and freeze it under
    /// `TextureRef::MapCapture { capture_id }` for `<MAP_SCREENSHOT>`.
    ///
    /// Subsequent calls with the same `capture_id` are no-ops until [`Self::reset_captures`].
    pub fn capture_map_scene(
        &mut self,
        capture_id: u64,
        map_scene: &RenderScene,
    ) -> Result<(), WebHostError> {
        if !self.captured_map_ids.insert(capture_id) {
            return Ok(());
        }
        let surface = self.renderer.render_scene(map_scene, &self.textures)?;
        self.textures
            .insert_map_capture(capture_id, surface.to_texture());
        Ok(())
    }

    /// Clear tracked screen/map capture IDs, dynamic text cache validity, dynamic RGBA images,
    /// video frames, and cached prior framebuffer (e.g., on `boot_engine` or `ReturnToTitle`).
    ///
    /// Preserves static `ImagePath` textures so intra-mount reboots reuse already decoded assets.
    pub fn reset_captures(&mut self) {
        self.captured_ids.clear();
        self.captured_map_ids.clear();
        self.live_dynamic_text.clear();
        self.textures.clear_captures();
        self.textures.clear_videos();
        self.textures.clear_dynamic_rgba();
        self.last_surface = None;
    }

    /// Evict all cached textures (including static `ImagePath` assets and baked conversion
    /// filters) and capture state so a same-session VFS remount never serves stale pixels.
    pub fn reset_for_remount(&mut self) {
        self.captured_ids.clear();
        self.captured_map_ids.clear();
        self.live_dynamic_text.clear();
        self.textures.clear();
        self.renderer.clear_baked_filters();
        self.last_surface = None;
    }

    /// Remove any cached software video texture for `picture_id`.
    pub fn remove_video_texture(&mut self, picture_id: i32) {
        self.textures.remove_video(picture_id);
    }

    /// Synchronize the bound `OffscreenCanvas` dimensions on `wasm32`.
    #[cfg(target_arch = "wasm32")]
    pub(super) fn resize(&mut self, viewport: [u32; 2]) {
        if let Some((canvas, _)) = &self.canvas_2d {
            let w = viewport[0].max(1);
            let h = viewport[1].max(1);
            if canvas.width() != w {
                canvas.set_width(w);
            }
            if canvas.height() != h {
                canvas.set_height(h);
            }
        }
    }

    /// Render `scene` and (when bound on `wasm32`) blit the resulting RGBA frame to `OffscreenCanvas` 2D.
    ///
    /// Reuses the previous [`SoftwareSurface`] RGBA allocation in place whenever no external
    /// handle (e.g. `last_surface_arc`) still shares ownership of the prior frame.
    pub fn render_scene(&mut self, scene: &RenderScene) -> Result<&SoftwareSurface, WebHostError> {
        let reused = if let Some(reusable) = self.last_surface.as_mut().and_then(Arc::get_mut) {
            self.renderer
                .render_scene_into(scene, &self.textures, reusable)?;
            true
        } else {
            false
        };
        let surface: &SoftwareSurface = if reused {
            self.last_surface
                .as_deref()
                .ok_or_else(|| WebHostError::Gpu("software surface missing after reuse".into()))?
        } else {
            let surface = self.renderer.render_scene(scene, &self.textures)?;
            self.last_surface.insert(Arc::new(surface))
        };
        #[cfg(target_arch = "wasm32")]
        if let Some((canvas, ctx)) = &self.canvas_2d {
            if canvas.width() != surface.width {
                canvas.set_width(surface.width);
            }
            if canvas.height() != surface.height {
                canvas.set_height(surface.height);
            }
            let clamped = wasm_bindgen::Clamped(surface.rgba.as_slice());
            let image_data = web_sys::ImageData::new_with_u8_clamped_array_and_sh(
                clamped,
                surface.width,
                surface.height,
            )
            .map_err(|err| WebHostError::Gpu(format!("ImageData allocation failed: {err:?}")))?;
            ctx.put_image_data(&image_data, 0.0, 0.0)
                .map_err(|err| WebHostError::Gpu(format!("putImageData failed: {err:?}")))?;
        }
        Ok(surface)
    }

    /// Access the most recently rendered RGBA framebuffer, if any.
    pub fn last_surface(&self) -> Option<&SoftwareSurface> {
        self.last_surface.as_deref()
    }

    /// Clone a lightweight shared handle to the most recently rendered RGBA framebuffer.
    pub fn last_surface_arc(&self) -> Option<Arc<SoftwareSurface>> {
        self.last_surface.clone()
    }

    /// Sample `[r, g, b]` at logical viewport coordinates `(x, y)` scaled by `render_scale`.
    pub fn screen_pixel_rgb(&self, x: i32, y: i32, render_scale: u32) -> Option<[u8; 3]> {
        let surface = self.last_surface.as_deref()?;
        sample_surface_pixel_rgb(surface, x, y, render_scale)
    }
}

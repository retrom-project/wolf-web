//! WebGPU -> WebGL2 -> OffscreenCanvas 2D / CPU software rendering backend selector
//! for `wolf-web`, consuming [`wolf_core::render_scene::RenderScene`] draw lists.

mod software;
#[cfg(target_arch = "wasm32")]
mod wgpu_target;

use std::collections::BTreeMap;
use std::sync::Arc;

use wolf_core::render_scene::{DynamicRgbaImage, RenderScene, TextureRef};
use wolf_media::{RgbaImage, encode_jpeg, encode_png};
use wolf_render::software::SoftwareSurface;

pub use software::SoftwareTarget;
#[cfg(target_arch = "wasm32")]
pub use wgpu_target::WgpuCanvasTarget;

use crate::error::WebHostError;

/// Active rendering backend selected for a browser or headless session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RenderBackendKind {
    /// Browser WebGPU via `wgpu` (`WgpuCompositor`).
    WebGpu,
    /// Browser WebGL2 via `wgpu` GL backend (`WgpuCompositor`).
    WebGl2,
    /// Worker-side deterministic CPU `SoftwareRenderer` presented to `OffscreenCanvas` 2D (or headless buffer).
    Software2d,
}

impl RenderBackendKind {
    /// Canonical lowercase backend identifier exposed to JS host & diagnostics.
    #[inline]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WebGpu => "webgpu",
            Self::WebGl2 => "webgl2",
            Self::Software2d => "software2d",
        }
    }
}

/// Requested rendering backend preference passed from host config.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RendererPreference {
    /// Automatically negotiate `WebGpu -> WebGl2 -> Software2d`.
    #[default]
    Auto,
    /// Prefer WebGPU first, falling back to WebGL2 then Software2d.
    WebGpu,
    /// Start at WebGL2, falling back to Software2d.
    WebGl2,
    /// Force deterministic CPU Software2d rendering.
    Software2d,
}

impl RendererPreference {
    /// Parse a host config string (`"auto"`, `"webgpu"`, `"webgl2"`, `"webgl"`, `"software2d"`, `"software"`).
    pub fn parse(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "webgpu" => Self::WebGpu,
            "webgl2" | "webgl" => Self::WebGl2,
            "software2d" | "software" | "2d" => Self::Software2d,
            _ => Self::Auto,
        }
    }

    /// Ordered fallback chain attempted when attaching a canvas.
    pub const fn fallback_order(self) -> &'static [RenderBackendKind] {
        match self {
            Self::Auto | Self::WebGpu => &[
                RenderBackendKind::WebGpu,
                RenderBackendKind::WebGl2,
                RenderBackendKind::Software2d,
            ],
            Self::WebGl2 => &[RenderBackendKind::WebGl2, RenderBackendKind::Software2d],
            Self::Software2d => &[RenderBackendKind::Software2d],
        }
    }
}

/// Samples `[r, g, b]` from a rendered [`SoftwareSurface`] at logical viewport coordinates `(x, y)`
/// scaled by `render_scale`, returning `None` if `(x, y)` is out of bounds.
pub(crate) fn sample_surface_pixel_rgb(
    surface: &SoftwareSurface,
    x: i32,
    y: i32,
    render_scale: u32,
) -> Option<[u8; 3]> {
    if x < 0 || y < 0 {
        return None;
    }
    let scale = i64::from(render_scale.clamp(1, 4));
    let px = i64::from(x).checked_mul(scale)?;
    let py = i64::from(y).checked_mul(scale)?;
    if px < 0 || py < 0 || px >= i64::from(surface.width) || py >= i64::from(surface.height) {
        return None;
    }
    let p = surface.pixel(px as u32, py as u32);
    Some([p[0], p[1], p[2]])
}

/// Active renderer owned by [`crate::WebHostBridge`]: GPU (`WgpuCompositor` via WebGPU/WebGL2)
/// or deterministic CPU `SoftwareRenderer` (with `OffscreenCanvas` 2D presentation on `wasm32`).
pub enum WebRenderer {
    #[cfg(target_arch = "wasm32")]
    Gpu(Box<WgpuCanvasTarget>),
    Software(SoftwareTarget),
}

impl Default for WebRenderer {
    fn default() -> Self {
        Self::new_software()
    }
}

impl WebRenderer {
    /// Construct a pure CPU software renderer (used on native tests and headless rendering).
    pub fn new_software() -> Self {
        Self::Software(SoftwareTarget::new())
    }

    /// Negotiate and initialize the best available browser backend following
    /// `WebGPU -> WebGL2 -> OffscreenCanvas 2D / SoftwareRenderer` fallback order.
    #[cfg(target_arch = "wasm32")]
    pub async fn attach_offscreen_canvas(
        canvas: web_sys::OffscreenCanvas,
        viewport: [u32; 2],
        preference: RendererPreference,
    ) -> Result<Self, WebHostError> {
        let mut errors = Vec::new();
        for &candidate in preference.fallback_order() {
            match candidate {
                RenderBackendKind::WebGpu | RenderBackendKind::WebGl2 => {
                    match WgpuCanvasTarget::try_init(canvas.clone(), candidate, viewport).await {
                        Ok(target) => return Ok(Self::Gpu(Box::new(target))),
                        Err(err) => errors.push(format!("{}: {err}", candidate.as_str())),
                    }
                }
                RenderBackendKind::Software2d => {
                    match SoftwareTarget::with_offscreen_canvas(canvas.clone(), viewport) {
                        Ok(target) => return Ok(Self::Software(target)),
                        Err(err) => errors.push(format!("{}: {err}", candidate.as_str())),
                    }
                }
            }
        }
        Err(WebHostError::Gpu(format!(
            "all rendering backends failed: {}",
            errors.join("; ")
        )))
    }

    /// Active backend kind (`WebGpu`, `WebGl2`, or `Software2d`).
    pub fn backend_kind(&self) -> RenderBackendKind {
        match self {
            #[cfg(target_arch = "wasm32")]
            Self::Gpu(gpu) => gpu.kind,
            Self::Software(_) => RenderBackendKind::Software2d,
        }
    }

    /// Upload or replace an RGBA8 texture on the active renderer.
    pub fn upload_rgba_texture(
        &mut self,
        key: TextureRef,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<(), WebHostError> {
        match self {
            #[cfg(target_arch = "wasm32")]
            Self::Gpu(gpu) => {
                gpu.upload_rgba_texture(key, width, height, rgba);
                Ok(())
            }
            Self::Software(sw) => sw.upload_rgba_texture(key, width, height, rgba),
        }
    }

    /// Return `true` if `key` is already uploaded to the active renderer.
    pub fn has_texture(&self, key: &TextureRef) -> bool {
        match self {
            #[cfg(target_arch = "wasm32")]
            Self::Gpu(gpu) => gpu.has_texture(key),
            Self::Software(sw) => sw.has_texture(key),
        }
    }

    /// Synchronize `TextureRef::DynamicRgba` entries with `dynamic_images` and evict stale IDs.
    pub fn sync_dynamic_images(
        &mut self,
        dynamic_images: &BTreeMap<u64, DynamicRgbaImage>,
    ) -> Result<(), WebHostError> {
        match self {
            #[cfg(target_arch = "wasm32")]
            Self::Gpu(gpu) => gpu.sync_dynamic_images(dynamic_images),
            Self::Software(sw) => sw.sync_dynamic_images(dynamic_images),
        }
    }

    /// Invalidates cached `DynamicText` entries when `Sys[125]` `font_weight` changes.
    pub fn sync_font_weight(&mut self, font_weight: u8) {
        match self {
            #[cfg(target_arch = "wasm32")]
            Self::Gpu(gpu) => gpu.sync_font_weight(font_weight),
            Self::Software(sw) => sw.sync_font_weight(font_weight),
        }
    }

    /// Invalidates cached `DynamicText` entries (e.g. after dynamically loading a fallback font)
    /// so active text pictures and UI overlays re-rasterize cleanly on the next frame.
    pub fn invalidate_dynamic_text(&mut self) {
        match self {
            #[cfg(target_arch = "wasm32")]
            Self::Gpu(gpu) => gpu.invalidate_dynamic_text(),
            Self::Software(sw) => sw.invalidate_dynamic_text(),
        }
    }

    /// Remove any cached video frame texture for `picture_id`.
    pub fn remove_video_texture(&mut self, picture_id: i32) {
        match self {
            #[cfg(target_arch = "wasm32")]
            Self::Gpu(gpu) => gpu.remove_video_texture(picture_id),
            Self::Software(sw) => sw.remove_video_texture(picture_id),
        }
    }

    /// Returns `true` when the active GPU renderer took a direct-to-surface fast path on the
    /// prior frame and therefore needs [`Self::materialize_offscreen_scene`] before `capture_screen`.
    pub fn needs_offscreen_for_capture(&self) -> bool {
        match self {
            #[cfg(target_arch = "wasm32")]
            Self::Gpu(gpu) => gpu.needs_offscreen_for_capture(),
            Self::Software(_) => false,
        }
    }

    /// Re-encodes `scene` into the compositor's offscreen target so a subsequent `capture_screen`
    /// freezes the exact prior frame even after a direct-to-surface single-pass frame.
    pub fn materialize_offscreen_scene(&mut self, scene: &RenderScene) -> Result<(), WebHostError> {
        match self {
            #[cfg(target_arch = "wasm32")]
            Self::Gpu(gpu) => gpu.materialize_offscreen_scene(scene),
            Self::Software(_) => {
                let _ = scene;
                Ok(())
            }
        }
    }

    /// Freeze the previously rendered framebuffer under `TextureRef::ScreenCapture { capture_id }`.
    ///
    /// Already-captured IDs are preserved untouched across subsequent ticks until
    /// [`Self::reset_captures`] is called. Falls back to an opaque 1×1 black texture when invoked
    /// before any frame has rendered.
    pub fn capture_screen(&mut self, capture_id: u64) -> Result<(), WebHostError> {
        match self {
            #[cfg(target_arch = "wasm32")]
            Self::Gpu(gpu) => {
                gpu.capture_screen(capture_id);
                Ok(())
            }
            Self::Software(sw) => sw.capture_screen(capture_id),
        }
    }

    /// Freeze a map-only snapshot (`RenderScene::map_only_clone`) under
    /// `TextureRef::MapCapture { capture_id }` for `<MAP_SCREENSHOT>`.
    pub fn capture_map_scene(
        &mut self,
        capture_id: u64,
        map_scene: &RenderScene,
    ) -> Result<(), WebHostError> {
        match self {
            #[cfg(target_arch = "wasm32")]
            Self::Gpu(gpu) => gpu.capture_map_scene(capture_id, map_scene),
            Self::Software(sw) => sw.capture_map_scene(capture_id, map_scene),
        }
    }

    /// Clear tracked screen capture IDs and prior-frame state (called on VFS remount/reset).
    pub fn reset_captures(&mut self) {
        match self {
            #[cfg(target_arch = "wasm32")]
            Self::Gpu(gpu) => gpu.reset_captures(),
            Self::Software(sw) => sw.reset_captures(),
        }
    }

    /// Render a [`RenderScene`] draw list to the active GPU surface or software framebuffer.
    pub fn render_scene(&mut self, scene: &RenderScene) -> Result<(), WebHostError> {
        match self {
            #[cfg(target_arch = "wasm32")]
            Self::Gpu(gpu) => gpu.render_scene(scene),
            Self::Software(sw) => {
                sw.render_scene(scene)?;
                Ok(())
            }
        }
    }

    /// Access the most recent CPU framebuffer when running on the software backend.
    pub fn last_software_surface(&self) -> Option<&SoftwareSurface> {
        match self {
            #[cfg(target_arch = "wasm32")]
            Self::Gpu(_) => None,
            Self::Software(sw) => sw.last_surface(),
        }
    }

    /// Clone a lightweight shared handle to the most recent CPU framebuffer on software backend.
    pub fn last_software_surface_arc(&self) -> Option<Arc<SoftwareSurface>> {
        match self {
            #[cfg(target_arch = "wasm32")]
            Self::Gpu(_) => None,
            Self::Software(sw) => sw.last_surface_arc(),
        }
    }

    /// Sample `[r, g, b]` directly from the software framebuffer at `(x * render_scale, y * render_scale)`.
    pub fn screen_pixel_rgb(&self, x: i32, y: i32, render_scale: u32) -> Option<[u8; 3]> {
        match self {
            #[cfg(target_arch = "wasm32")]
            Self::Gpu(_) => None,
            Self::Software(sw) => sw.screen_pixel_rgb(x, y, render_scale),
        }
    }

    /// Encode a [`SoftwareSurface`] as PNG bytes via `wolf-media`.
    pub fn encode_surface_png(surface: &SoftwareSurface) -> Result<Vec<u8>, WebHostError> {
        let img = RgbaImage::new(surface.width, surface.height, surface.rgba.clone())?;
        Ok(encode_png(&img)?)
    }

    /// Encode a [`SoftwareSurface`] as JPEG bytes via `wolf-media` (`quality` clamped `1..=100`).
    pub fn encode_surface_jpeg(
        surface: &SoftwareSurface,
        quality: u8,
    ) -> Result<Vec<u8>, WebHostError> {
        let img = RgbaImage::new(surface.width, surface.height, surface.rgba.clone())?;
        Ok(encode_jpeg(&img, quality)?)
    }
}

#[cfg(test)]
mod tests;

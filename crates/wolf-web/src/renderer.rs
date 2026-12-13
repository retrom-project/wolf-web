//! WebGPU -> WebGL2 -> OffscreenCanvas 2D / CPU software rendering backend selector
//! for `wolf-web`, consuming [`wolf_core::render_scene::RenderScene`] draw lists.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use wolf_core::render_scene::{DynamicRgbaImage, RenderScene, TextureRef};
use wolf_media::{RgbaImage, encode_jpeg, encode_png};
use wolf_render::software::{
    SoftwareRenderer, SoftwareSurface, SoftwareTexture, SoftwareTextureStore,
};

use crate::error::WebHostError;

/// Active rendering backend selected for a browser or headless session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RenderBackendKind {
    /// Browser WebGPU via `wgpu` (`WgpuCompositor`).
    WebGpu,
    /// Browser WebGL2 via `wgpu` GL backend (`WgpuCompositor`).
    WebGl2,
    /// Worker-side deterministic CPU [`SoftwareRenderer`] presented to `OffscreenCanvas` 2D (or headless buffer).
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
            .ok_or_else(|| {
                WebHostError::Gpu("OffscreenCanvas 2D context returned null".into())
            })?;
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
            } => {
                if !self.live_dynamic_text.contains(&(*picture_id, *revision)) {
                    return false;
                }
            }
            TextureRef::ScreenCapture { capture_id } => {
                if !self.captured_ids.contains(capture_id) {
                    return false;
                }
            }
            TextureRef::MapCapture { capture_id } => {
                if !self.captured_map_ids.contains(capture_id) {
                    return false;
                }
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
    /// video frames, and cached prior framebuffer (e.g., on remount or `ReturnToTitle` reboot).
    pub fn reset_captures(&mut self) {
        self.captured_ids.clear();
        self.captured_map_ids.clear();
        self.live_dynamic_text.clear();
        self.textures.clear_videos();
        self.textures.clear_dynamic_rgba();
        self.last_surface = None;
    }

    /// Remove any cached software video texture for `picture_id`.
    pub fn remove_video_texture(&mut self, picture_id: i32) {
        self.textures.remove_video(picture_id);
    }

    /// Render `scene` and (when bound on `wasm32`) blit the resulting RGBA frame to `OffscreenCanvas` 2D.
    pub fn render_scene(&mut self, scene: &RenderScene) -> Result<&SoftwareSurface, WebHostError> {
        let surface = self.renderer.render_scene(scene, &self.textures)?;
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
        self.last_surface = Some(Arc::new(surface));
        Ok(self.last_surface.as_deref().expect("surface just stored"))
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

#[cfg(target_arch = "wasm32")]
pub struct WgpuCanvasTarget {
    kind: RenderBackendKind,
    instance: wgpu::Instance,
    adapter: wgpu::Adapter,
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    canvas: web_sys::OffscreenCanvas,
    compositor: wolf_render::wgpu_backend::WgpuCompositor,
    captured_ids: BTreeSet<u64>,
    captured_map_ids: BTreeSet<u64>,
    live_dynamic_text: BTreeSet<(i32, u64)>,
    last_font_weight: u8,
    has_rendered_frame: bool,
}

#[cfg(target_arch = "wasm32")]
impl WgpuCanvasTarget {
    async fn try_init(
        canvas: web_sys::OffscreenCanvas,
        kind: RenderBackendKind,
        viewport: [u32; 2],
    ) -> Result<Self, WebHostError> {
        let backends = match kind {
            RenderBackendKind::WebGpu => wgpu::Backends::BROWSER_WEBGPU,
            RenderBackendKind::WebGl2 => wgpu::Backends::GL,
            RenderBackendKind::Software2d => {
                return Err(WebHostError::Gpu("Software2d is not a wgpu backend".into()));
            }
        };
        let width = viewport[0].max(1);
        let height = viewport[1].max(1);
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });

        // Probe adapter/device/surface/first-frame support on a throwaway 1x1 `OffscreenCanvas`
        // BEFORE calling `create_surface` on the real `canvas`, because HTML
        // `OffscreenCanvas.getContext(...)` permanently locks a canvas to the first context type
        // requested. Probing WebGPU end-to-end (including configure + get_current_texture + empty
        // frame submit) ensures broken/unsupported WebGPU drivers cleanly fall back to WebGL2 ->
        // OffscreenCanvas 2D without poisoning the real canvas.
        let (surface, adapter, device, queue) = if kind == RenderBackendKind::WebGpu {
            let (adapter, device, queue) = {
                let probe_canvas = web_sys::OffscreenCanvas::new(1, 1).map_err(|err| {
                    WebHostError::Gpu(format!("WebGPU probe OffscreenCanvas failed: {err:?}"))
                })?;
                let probe_surface = instance
                    .create_surface(wgpu::SurfaceTarget::OffscreenCanvas(probe_canvas))
                    .map_err(|err| {
                        WebHostError::Gpu(format!("WebGPU probe surface creation failed: {err}"))
                    })?;
                let probe_adapter = instance
                    .request_adapter(&wgpu::RequestAdapterOptions {
                        power_preference: wgpu::PowerPreference::HighPerformance,
                        compatible_surface: Some(&probe_surface),
                        force_fallback_adapter: false,
                        ..Default::default()
                    })
                    .await
                    .map_err(|err| {
                        WebHostError::Gpu(format!("WebGPU probe adapter unavailable: {err}"))
                    })?;
                let probe_caps = probe_surface.get_capabilities(&probe_adapter);
                let probe_fmt = probe_caps
                    .formats
                    .iter()
                    .copied()
                    .find(|f| {
                        matches!(
                            f,
                            wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm
                        )
                    })
                    .or_else(|| probe_caps.formats.first().copied())
                    .ok_or_else(|| {
                        WebHostError::Gpu(
                            "WebGPU probe surface reported zero supported formats".into(),
                        )
                    })?;
                let probe_alpha = probe_caps
                    .alpha_modes
                    .first()
                    .copied()
                    .unwrap_or(wgpu::CompositeAlphaMode::Opaque);
                let (probe_device, probe_queue) = probe_adapter
                    .request_device(&wgpu::DeviceDescriptor {
                        label: Some("wolf-web gpu device"),
                        required_features: wgpu::Features::empty(),
                        required_limits: wgpu::Limits::default()
                            .using_resolution(probe_adapter.limits()),
                        ..Default::default()
                    })
                    .await
                    .map_err(|err| {
                        WebHostError::Gpu(format!("WebGPU probe request_device failed: {err}"))
                    })?;
                probe_surface.configure(
                    &probe_device,
                    &wgpu::SurfaceConfiguration {
                        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                        format: probe_fmt,
                        color_space: wgpu::SurfaceColorSpace::Auto,
                        width: 1,
                        height: 1,
                        present_mode: wgpu::PresentMode::Fifo,
                        desired_maximum_frame_latency: 2,
                        alpha_mode: probe_alpha,
                        view_formats: vec![],
                    },
                );
                let probe_frame = match probe_surface.get_current_texture() {
                    wgpu::CurrentSurfaceTexture::Success(tex)
                    | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
                    other => {
                        return Err(WebHostError::Gpu(format!(
                            "WebGPU probe surface texture acquisition failed: {other:?}"
                        )));
                    }
                };
                let probe_view = probe_frame
                    .texture
                    .create_view(&wgpu::TextureViewDescriptor::default());
                let mut probe_compositor = wolf_render::wgpu_backend::WgpuCompositor::new(
                    &probe_device,
                    &probe_queue,
                    probe_fmt,
                    [1, 1],
                );
                let mut probe_encoder =
                    probe_device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("wolf-web webgpu probe encoder"),
                    });
                probe_compositor.encode_scene(
                    &probe_device,
                    &probe_queue,
                    &mut probe_encoder,
                    &probe_view,
                    &RenderScene::new(1, 1),
                )?;
                probe_queue.submit(std::iter::once(probe_encoder.finish()));
                probe_queue.present(probe_frame);
                (probe_adapter, probe_device, probe_queue)
            };

            canvas.set_width(width);
            canvas.set_height(height);
            let surface = instance
                .create_surface(wgpu::SurfaceTarget::OffscreenCanvas(canvas.clone()))
                .map_err(|err| WebHostError::Gpu(format!("WebGPU surface creation failed: {err}")))?;
            (surface, adapter, device, queue)
        } else {
            // Probe WebGL2 adapter + device creation on a throwaway 1x1 OffscreenCanvas first.
            {
                let probe_canvas = web_sys::OffscreenCanvas::new(1, 1).map_err(|err| {
                    WebHostError::Gpu(format!("WebGL2 probe OffscreenCanvas failed: {err:?}"))
                })?;
                let probe_surface = instance
                    .create_surface(wgpu::SurfaceTarget::OffscreenCanvas(probe_canvas))
                    .map_err(|err| {
                        WebHostError::Gpu(format!("WebGL2 probe surface creation failed: {err}"))
                    })?;
                let probe_adapter = instance
                    .request_adapter(&wgpu::RequestAdapterOptions {
                        power_preference: wgpu::PowerPreference::HighPerformance,
                        compatible_surface: Some(&probe_surface),
                        force_fallback_adapter: false,
                        ..Default::default()
                    })
                    .await
                    .map_err(|err| {
                        WebHostError::Gpu(format!("WebGL2 probe adapter unavailable: {err}"))
                    })?;
                let probe_limits = wgpu::Limits::downlevel_webgl2_defaults()
                    .using_resolution(probe_adapter.limits());
                let (_probe_device, _probe_queue) = probe_adapter
                    .request_device(&wgpu::DeviceDescriptor {
                        label: Some("wolf-web webgl2 probe device"),
                        required_features: wgpu::Features::empty(),
                        required_limits: probe_limits,
                        ..Default::default()
                    })
                    .await
                    .map_err(|err| {
                        WebHostError::Gpu(format!("WebGL2 probe device unavailable: {err}"))
                    })?;
            }

            canvas.set_width(width);
            canvas.set_height(height);
            let surface = instance
                .create_surface(wgpu::SurfaceTarget::OffscreenCanvas(canvas.clone()))
                .map_err(|err| WebHostError::Gpu(format!("WebGL2 surface creation failed: {err}")))?;
            let adapter = instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: Some(&surface),
                    force_fallback_adapter: false,
                    ..Default::default()
                })
                .await
                .map_err(|err| WebHostError::Gpu(format!("WebGL2 adapter unavailable: {err}")))?;
            let limits =
                wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits());
            let (device, queue) = adapter
                .request_device(&wgpu::DeviceDescriptor {
                    label: Some("wolf-web webgl2 device"),
                    required_features: wgpu::Features::empty(),
                    required_limits: limits,
                    ..Default::default()
                })
                .await
                .map_err(|err| WebHostError::Gpu(format!("WebGL2 request_device failed: {err}")))?;
            (surface, adapter, device, queue)
        };

        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| matches!(f, wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm))
            .or_else(|| caps.formats.first().copied())
            .ok_or_else(|| WebHostError::Gpu("surface reported zero supported formats".into()))?;
        let alpha_mode = caps
            .alpha_modes
            .first()
            .copied()
            .unwrap_or(wgpu::CompositeAlphaMode::Opaque);
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width,
            height,
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode,
            view_formats: vec![],
        };
        surface.configure(&device, &config);

        let compositor =
            wolf_render::wgpu_backend::WgpuCompositor::new(&device, &queue, format, [width, height]);

        Ok(Self {
            kind,
            instance,
            adapter,
            device,
            queue,
            surface,
            config,
            canvas,
            compositor,
            captured_ids: BTreeSet::new(),
            captured_map_ids: BTreeSet::new(),
            live_dynamic_text: BTreeSet::new(),
            last_font_weight: 5,
            has_rendered_frame: false,
        })
    }

    fn upload_rgba_texture(&mut self, key: TextureRef, width: u32, height: u32, rgba: &[u8]) {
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
        self.compositor
            .upload_rgba_texture(&self.device, &self.queue, key, width, height, rgba);
    }

    fn sync_dynamic_images(
        &mut self,
        dynamic_images: &BTreeMap<u64, DynamicRgbaImage>,
    ) -> Result<(), WebHostError> {
        self.compositor
            .sync_dynamic_images(&self.device, &self.queue, dynamic_images)?;
        Ok(())
    }

    fn sync_font_weight(&mut self, font_weight: u8) {
        if self.last_font_weight != font_weight {
            self.last_font_weight = font_weight;
            self.live_dynamic_text.clear();
        }
    }

    fn invalidate_dynamic_text(&mut self) {
        self.live_dynamic_text.clear();
    }

    fn has_texture(&self, key: &TextureRef) -> bool {
        match key {
            TextureRef::DynamicText {
                picture_id,
                revision,
            } => {
                if !self.live_dynamic_text.contains(&(*picture_id, *revision)) {
                    return false;
                }
            }
            TextureRef::ScreenCapture { capture_id } => {
                if !self.captured_ids.contains(capture_id) {
                    return false;
                }
            }
            TextureRef::MapCapture { capture_id } => {
                if !self.captured_map_ids.contains(capture_id) {
                    return false;
                }
            }
            _ => {}
        }
        self.compositor.texture_dimensions(key).is_some()
    }

    fn needs_offscreen_for_capture(&self) -> bool {
        self.has_rendered_frame && !self.compositor.offscreen_holds_last_scene()
    }

    fn materialize_offscreen_scene(&mut self, scene: &RenderScene) -> Result<(), WebHostError> {
        self.ensure_viewport(scene.backing_dimensions());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("wolf-web offscreen materialize encoder"),
            });
        self.compositor.encode_scene_offscreen_only(
            &self.device,
            &self.queue,
            &mut encoder,
            scene,
        )?;
        self.queue.submit(std::iter::once(encoder.finish()));
        Ok(())
    }

    fn capture_screen(&mut self, capture_id: u64) {
        if !self.captured_ids.insert(capture_id) {
            return;
        }
        if !self.has_rendered_frame {
            self.upload_rgba_texture(
                TextureRef::ScreenCapture { capture_id },
                1,
                1,
                &[0, 0, 0, 255],
            );
            return;
        }
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("wolf-web screen capture encoder"),
            });
        self.compositor
            .capture_current_offscreen(&self.device, &mut encoder, capture_id);
        self.queue.submit(std::iter::once(encoder.finish()));
    }

    fn capture_map_scene(
        &mut self,
        capture_id: u64,
        map_scene: &RenderScene,
    ) -> Result<(), WebHostError> {
        if !self.captured_map_ids.insert(capture_id) {
            return Ok(());
        }
        self.ensure_viewport(map_scene.backing_dimensions());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("wolf-web map capture encoder"),
            });
        self.compositor.encode_scene_offscreen_only(
            &self.device,
            &self.queue,
            &mut encoder,
            map_scene,
        )?;
        self.compositor
            .capture_current_offscreen_map(&self.device, &mut encoder, capture_id);
        self.queue.submit(std::iter::once(encoder.finish()));
        Ok(())
    }

    fn reset_captures(&mut self) {
        self.captured_ids.clear();
        self.captured_map_ids.clear();
        self.live_dynamic_text.clear();
        self.compositor.clear_video_textures();
        self.compositor.clear_dynamic_rgba_textures();
        self.has_rendered_frame = false;
    }

    fn remove_video_texture(&mut self, picture_id: i32) {
        self.compositor.remove_video_texture(picture_id);
    }

    fn ensure_viewport(&mut self, viewport: [u32; 2]) {
        let w = viewport[0].max(1);
        let h = viewport[1].max(1);
        if self.config.width != w || self.config.height != h {
            self.canvas.set_width(w);
            self.canvas.set_height(h);
            self.config.width = w;
            self.config.height = h;
            self.surface.configure(&self.device, &self.config);
            self.compositor.resize(&self.device, &self.queue, [w, h]);
        }
    }

    fn render_scene(&mut self, scene: &RenderScene) -> Result<(), WebHostError> {
        self.ensure_viewport(scene.backing_dimensions());
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(tex)
            | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => tex,
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&self.device, &self.config);
                return Ok(());
            }
            wgpu::CurrentSurfaceTexture::Lost => {
                let surface = self
                    .instance
                    .create_surface(wgpu::SurfaceTarget::OffscreenCanvas(self.canvas.clone()))
                    .map_err(|err| {
                        WebHostError::Gpu(format!("surface recreation failed: {err}"))
                    })?;
                let _ = self.adapter.get_info();
                surface.configure(&self.device, &self.config);
                self.surface = surface;
                return Ok(());
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => {
                return Ok(());
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                return Err(WebHostError::Gpu("wgpu surface validation error".into()));
            }
        };

        let view = frame
            .texture
            .create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("wolf-web scene encoder"),
            });
        self.compositor.encode_scene(
            &self.device,
            &self.queue,
            &mut encoder,
            &view,
            scene,
        )?;
        self.queue.submit(std::iter::once(encoder.finish()));
        self.has_rendered_frame = true;
        self.queue.present(frame);
        Ok(())
    }
}

/// Active renderer owned by [`crate::WebHostBridge`]: GPU (`WgpuCompositor` via WebGPU/WebGL2)
/// or deterministic CPU [`SoftwareRenderer`] (with `OffscreenCanvas` 2D presentation on `wasm32`).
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
mod tests {
    use super::*;
    use wolf_core::render_scene::{BlendMode, DrawQuad, QuadGeometry, RenderLayer, UvRect};

    #[test]
    fn fallback_order_matches_webgpu_webgl2_software2d_policy() {
        assert_eq!(
            RendererPreference::Auto.fallback_order(),
            &[
                RenderBackendKind::WebGpu,
                RenderBackendKind::WebGl2,
                RenderBackendKind::Software2d,
            ]
        );
        assert_eq!(
            RendererPreference::parse("webgl2").fallback_order(),
            &[RenderBackendKind::WebGl2, RenderBackendKind::Software2d]
        );
        assert_eq!(
            RendererPreference::parse("software2d").fallback_order(),
            &[RenderBackendKind::Software2d]
        );
    }

    #[test]
    fn software_renderer_renders_scene_and_encodes_png_and_jpeg() {
        let mut renderer = WebRenderer::new_software();
        assert_eq!(renderer.backend_kind(), RenderBackendKind::Software2d);

        let key = TextureRef::ImagePath("Picture/test.png".into());
        renderer
            .upload_rgba_texture(key.clone(), 2, 2, &[255, 0, 0, 255].repeat(4))
            .unwrap();
        assert!(renderer.has_texture(&key));

        let mut scene = RenderScene::new(8, 8);
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(100_001),
            texture: key,
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 2.0,
                y: 2.0,
                width: 4.0,
                height: 4.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        renderer.render_scene(&scene).unwrap();

        let surface = renderer.last_software_surface().unwrap();
        assert_eq!(surface.pixel(0, 0), [0, 0, 0, 255]);
        assert_eq!(surface.pixel(3, 3), [255, 0, 0, 255]);

        let png = WebRenderer::encode_surface_png(surface).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        let decoded = wolf_media::decode_image(&png).unwrap();
        assert_eq!(decoded.dimensions(), (8, 8));
        assert_eq!(decoded.pixel(3, 3), Some([255, 0, 0, 255]));

        let jpg = WebRenderer::encode_surface_jpeg(surface, 90).unwrap();
        assert!(jpg.starts_with(&[0xFF, 0xD8]));
    }

    #[test]
    fn software_renderer_supersamples_2x_backing_dimensions() {
        let mut renderer = WebRenderer::new_software();
        let key = TextureRef::ImagePath("Picture/hi.png".into());
        renderer
            .upload_rgba_texture(key.clone(), 4, 4, &[20, 200, 90, 255].repeat(16))
            .unwrap();

        let mut scene = RenderScene::new(8, 8);
        scene.render_scale = 2;
        scene.quads.push(DrawQuad {
            layer: RenderLayer::UiPicture(100_001),
            texture: key,
            uv: UvRect::FULL,
            geometry: QuadGeometry::Rect {
                x: 2.0,
                y: 2.0,
                width: 4.0,
                height: 4.0,
            },
            rotation: 0.0,
            opacity: 255,
            rgb_tint: [0, 0, 0],
            blend: BlendMode::Normal,
            masked: false,
        });
        renderer.render_scene(&scene).unwrap();

        let surface = renderer.last_software_surface().unwrap();
        assert_eq!((surface.width, surface.height), (16, 16));
        assert_eq!(surface.pixel(0, 0), [0, 0, 0, 255]);
        assert_eq!(surface.pixel(4, 4), [20, 200, 90, 255]);
        assert_eq!(surface.pixel(11, 11), [20, 200, 90, 255]);

        let png = WebRenderer::encode_surface_png(surface).unwrap();
        let decoded = wolf_media::decode_image(&png).unwrap();
        assert_eq!(decoded.dimensions(), (16, 16));
    }

    #[test]
    fn reset_captures_invalidates_dynamic_text_keys_without_evicting_static_images() {
        let mut renderer = WebRenderer::new_software();
        let img_key = TextureRef::ImagePath("Picture/bg.png".into());
        let txt_key = TextureRef::DynamicText {
            picture_id: 1,
            revision: 1,
        };
        renderer
            .upload_rgba_texture(img_key.clone(), 2, 2, &[10, 20, 30, 255].repeat(4))
            .unwrap();
        renderer
            .upload_rgba_texture(txt_key.clone(), 2, 2, &[255, 0, 0, 255].repeat(4))
            .unwrap();
        assert!(renderer.has_texture(&img_key));
        assert!(renderer.has_texture(&txt_key));

        // Resetting (e.g. on ReturnToTitle) must invalidate DynamicText revisions so rebooted
        // revision=1 text re-rasterizes, while static image assets stay cached.
        renderer.reset_captures();
        assert!(renderer.has_texture(&img_key));
        assert!(!renderer.has_texture(&txt_key));

        renderer
            .upload_rgba_texture(txt_key.clone(), 2, 2, &[0, 255, 0, 255].repeat(4))
            .unwrap();
        assert!(renderer.has_texture(&txt_key));

        // Dynamic fallback font invalidation evicts DynamicText without touching static images or captures.
        renderer.capture_screen(1).unwrap();
        let cap_key = TextureRef::ScreenCapture { capture_id: 1 };
        assert!(renderer.has_texture(&cap_key));
        renderer.invalidate_dynamic_text();
        assert!(renderer.has_texture(&img_key));
        assert!(renderer.has_texture(&cap_key));
        assert!(!renderer.has_texture(&txt_key));
    }
}

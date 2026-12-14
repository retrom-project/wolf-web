//! Browser WebGPU / WebGL2 `wgpu` canvas render target (`wasm32` only).

use std::collections::{BTreeMap, BTreeSet};

use wolf_core::render_scene::{DynamicRgbaImage, RenderScene, TextureRef};

use super::RenderBackendKind;
use crate::error::WebHostError;

pub struct WgpuCanvasTarget {
    pub(super) kind: RenderBackendKind,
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

fn select_surface_format(
    caps: &wgpu::SurfaceCapabilities,
    error_context: &str,
) -> Result<wgpu::TextureFormat, WebHostError> {
    caps.formats
        .iter()
        .copied()
        .find(|f| {
            matches!(
                f,
                wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm
            )
        })
        .or_else(|| caps.formats.first().copied())
        .ok_or_else(|| WebHostError::Gpu(error_context.into()))
}

fn make_surface_config(
    format: wgpu::TextureFormat,
    alpha_mode: wgpu::CompositeAlphaMode,
    width: u32,
    height: u32,
) -> wgpu::SurfaceConfiguration {
    wgpu::SurfaceConfiguration {
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        format,
        color_space: wgpu::SurfaceColorSpace::Auto,
        width,
        height,
        present_mode: wgpu::PresentMode::Fifo,
        desired_maximum_frame_latency: 2,
        alpha_mode,
        view_formats: vec![],
    }
}

/// Probe WebGPU adapter/device/surface/first-frame support on a throwaway 1×1 `OffscreenCanvas`
/// before touching the real canvas, because HTML `OffscreenCanvas.getContext(...)` permanently
/// locks a canvas to the first context type requested.
async fn probe_webgpu_device(
    instance: &wgpu::Instance,
) -> Result<(wgpu::Adapter, wgpu::Device, wgpu::Queue), WebHostError> {
    let probe_canvas = web_sys::OffscreenCanvas::new(1, 1).map_err(|err| {
        WebHostError::Gpu(format!("WebGPU probe OffscreenCanvas failed: {err:?}"))
    })?;
    let probe_surface = instance
        .create_surface(wgpu::SurfaceTarget::OffscreenCanvas(probe_canvas))
        .map_err(|err| WebHostError::Gpu(format!("WebGPU probe surface creation failed: {err}")))?;
    let probe_adapter = instance
        .request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&probe_surface),
            force_fallback_adapter: false,
            ..Default::default()
        })
        .await
        .map_err(|err| WebHostError::Gpu(format!("WebGPU probe adapter unavailable: {err}")))?;
    let probe_caps = probe_surface.get_capabilities(&probe_adapter);
    let probe_fmt = select_surface_format(
        &probe_caps,
        "WebGPU probe surface reported zero supported formats",
    )?;
    let probe_alpha = probe_caps
        .alpha_modes
        .first()
        .copied()
        .unwrap_or(wgpu::CompositeAlphaMode::Opaque);
    let (probe_device, probe_queue) = probe_adapter
        .request_device(&wgpu::DeviceDescriptor {
            label: Some("wolf-web gpu device"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default().using_resolution(probe_adapter.limits()),
            ..Default::default()
        })
        .await
        .map_err(|err| WebHostError::Gpu(format!("WebGPU probe request_device failed: {err}")))?;
    probe_surface.configure(
        &probe_device,
        &make_surface_config(probe_fmt, probe_alpha, 1, 1),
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
    let mut probe_encoder = probe_device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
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
    Ok((probe_adapter, probe_device, probe_queue))
}

async fn init_webgpu_surface(
    instance: &wgpu::Instance,
    canvas: &web_sys::OffscreenCanvas,
    width: u32,
    height: u32,
) -> Result<
    (
        wgpu::Surface<'static>,
        wgpu::Adapter,
        wgpu::Device,
        wgpu::Queue,
    ),
    WebHostError,
> {
    let (adapter, device, queue) = probe_webgpu_device(instance).await?;
    canvas.set_width(width);
    canvas.set_height(height);
    let surface = instance
        .create_surface(wgpu::SurfaceTarget::OffscreenCanvas(canvas.clone()))
        .map_err(|err| WebHostError::Gpu(format!("WebGPU surface creation failed: {err}")))?;
    Ok((surface, adapter, device, queue))
}

/// Probe WebGL2 adapter + device creation on a throwaway 1×1 `OffscreenCanvas` first.
async fn probe_webgl2_device(instance: &wgpu::Instance) -> Result<(), WebHostError> {
    let probe_canvas = web_sys::OffscreenCanvas::new(1, 1).map_err(|err| {
        WebHostError::Gpu(format!("WebGL2 probe OffscreenCanvas failed: {err:?}"))
    })?;
    let probe_surface = instance
        .create_surface(wgpu::SurfaceTarget::OffscreenCanvas(probe_canvas))
        .map_err(|err| WebHostError::Gpu(format!("WebGL2 probe surface creation failed: {err}")))?;
    let probe_adapter = instance
        .request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&probe_surface),
            force_fallback_adapter: false,
            ..Default::default()
        })
        .await
        .map_err(|err| WebHostError::Gpu(format!("WebGL2 probe adapter unavailable: {err}")))?;
    let probe_limits =
        wgpu::Limits::downlevel_webgl2_defaults().using_resolution(probe_adapter.limits());
    let (_probe_device, _probe_queue) = probe_adapter
        .request_device(&wgpu::DeviceDescriptor {
            label: Some("wolf-web webgl2 probe device"),
            required_features: wgpu::Features::empty(),
            required_limits: probe_limits,
            ..Default::default()
        })
        .await
        .map_err(|err| WebHostError::Gpu(format!("WebGL2 probe device unavailable: {err}")))?;
    Ok(())
}

async fn init_webgl2_surface(
    instance: &wgpu::Instance,
    canvas: &web_sys::OffscreenCanvas,
    width: u32,
    height: u32,
) -> Result<
    (
        wgpu::Surface<'static>,
        wgpu::Adapter,
        wgpu::Device,
        wgpu::Queue,
    ),
    WebHostError,
> {
    probe_webgl2_device(instance).await?;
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
    let limits = wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits());
    let (device, queue) = adapter
        .request_device(&wgpu::DeviceDescriptor {
            label: Some("wolf-web webgl2 device"),
            required_features: wgpu::Features::empty(),
            required_limits: limits,
            ..Default::default()
        })
        .await
        .map_err(|err| WebHostError::Gpu(format!("WebGL2 request_device failed: {err}")))?;
    Ok((surface, adapter, device, queue))
}

impl WgpuCanvasTarget {
    pub(super) async fn try_init(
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

        let (surface, adapter, device, queue) = if kind == RenderBackendKind::WebGpu {
            init_webgpu_surface(&instance, &canvas, width, height).await?
        } else {
            init_webgl2_surface(&instance, &canvas, width, height).await?
        };

        let caps = surface.get_capabilities(&adapter);
        let format = select_surface_format(&caps, "surface reported zero supported formats")?;
        let alpha_mode = caps
            .alpha_modes
            .first()
            .copied()
            .unwrap_or(wgpu::CompositeAlphaMode::Opaque);
        let config = make_surface_config(format, alpha_mode, width, height);
        surface.configure(&device, &config);

        let compositor = wolf_render::wgpu_backend::WgpuCompositor::new(
            &device,
            &queue,
            format,
            [width, height],
        );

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

    pub(super) fn upload_rgba_texture(
        &mut self,
        key: TextureRef,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) {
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

    pub(super) fn sync_dynamic_images(
        &mut self,
        dynamic_images: &BTreeMap<u64, DynamicRgbaImage>,
    ) -> Result<(), WebHostError> {
        self.compositor
            .sync_dynamic_images(&self.device, &self.queue, dynamic_images)?;
        Ok(())
    }

    pub(super) fn sync_font_weight(&mut self, font_weight: u8) {
        if self.last_font_weight != font_weight {
            self.last_font_weight = font_weight;
            self.live_dynamic_text.clear();
        }
    }

    pub(super) fn invalidate_dynamic_text(&mut self) {
        self.live_dynamic_text.clear();
    }

    pub(super) fn has_texture(&self, key: &TextureRef) -> bool {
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
        self.compositor.texture_dimensions(key).is_some()
    }

    pub(super) fn needs_offscreen_for_capture(&self) -> bool {
        self.has_rendered_frame && !self.compositor.offscreen_holds_last_scene()
    }

    pub(super) fn materialize_offscreen_scene(
        &mut self,
        scene: &RenderScene,
    ) -> Result<(), WebHostError> {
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

    pub(super) fn capture_screen(&mut self, capture_id: u64) {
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

    pub(super) fn capture_map_scene(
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

    pub(super) fn reset_captures(&mut self) {
        self.captured_ids.clear();
        self.captured_map_ids.clear();
        self.live_dynamic_text.clear();
        self.compositor.clear_video_textures();
        self.compositor.clear_dynamic_rgba_textures();
        self.has_rendered_frame = false;
    }

    pub(super) fn remove_video_texture(&mut self, picture_id: i32) {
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

    pub(super) fn render_scene(&mut self, scene: &RenderScene) -> Result<(), WebHostError> {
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
        self.compositor
            .encode_scene(&self.device, &self.queue, &mut encoder, &view, scene)?;
        self.queue.submit(std::iter::once(encoder.finish()));
        self.has_rendered_frame = true;
        self.queue.present(frame);
        Ok(())
    }
}
